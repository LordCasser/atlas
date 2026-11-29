//! Pure in-process 3-tier candidate discovery & `TokenBloom` pre-filter engine.
//!
//! Replaces all external `rg` subprocess invocations with a deterministic,
//! zero-external-binary pipeline:
//! - **L0**: Path/stem identifier similarity ranking (no disk I/O)
//! - **L2**: Persisted 256-byte dual-mode `TokenBloom` bitmap (`TOK` + 3-gram `TRI`)
//!   stored in `file_inventory.token_bloom`, guaranteeing zero false negatives
//! - **L1**: `Rayon` + `memchr::memmem` / `aho-corasick` parallel raw-byte scan
//!   with legacy encoding fallback (`workspace::decode_source`) and same-line
//!   declaration / import / call classification scoring.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use aho_corasick::{AhoCorasick, AhoCorasickBuilder};
use anyhow::Result;
use db::{DiscoveredFile, FileInventoryScanRow, Store, TokenBloomUpdate};
use extraction::CancelCheck;
use filesync::discovery::{DiscoveryConfig, discover_files_with_metadata_bounded};
use memchr::{memchr, memrchr};
use rayon::prelude::*;
use types::FileId;

/// Fixed byte length of a serialized `TokenBloom` (2048 bits).
pub const TOKEN_BLOOM_BYTES: usize = 256;
const TOKEN_BLOOM_WORDS: usize = 32;
const TOKEN_BLOOM_BITS_MASK: u64 = 2047;
const BLOOM_HASH_COUNT: u64 = 4;

/// Maximum file size scanned during in-process candidate discovery (4 MiB).
const MAX_SCAN_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum inventory rows loaded in a single candidate scan.
const MAX_INVENTORY_SCAN_FILES: usize = 100_000;
/// Chunk size for Rayon parallel scanning so cancellation/deadlines stay responsive.
const SCAN_CHUNK_SIZE: usize = 128;

// ---------------------------------------------------------------------------
// TokenBloom — 256-byte dual-mode (exact token + 3-gram) Bloom filter
// ---------------------------------------------------------------------------

/// Compact 256-byte (2048-bit) dual-mode Bloom filter for zero-false-negative
/// file pre-filtering.
///
/// For every identifier token in a source file (ASCII case-folded):
/// - Inserts a `TOK` fingerprint (`k = 4` bits) for exact-token & 1–2 char lookup.
/// - For tokens of length `>= 3`, inserts `TRI` fingerprints (`k = 4` bits each)
///   for every contiguous 3-byte window to accelerate prefix & substring search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TokenBloom {
    words: [u64; TOKEN_BLOOM_WORDS],
}

impl TokenBloom {
    /// Construct an empty bitmap.
    pub fn new() -> Self {
        Self {
            words: [0u64; TOKEN_BLOOM_WORDS],
        }
    }

    /// Deserialize from a 256-byte little-endian slice.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != TOKEN_BLOOM_BYTES {
            return None;
        }
        let mut words = [0u64; TOKEN_BLOOM_WORDS];
        for (idx, chunk) in bytes.as_chunks::<8>().0.iter().enumerate() {
            words[idx] = u64::from_le_bytes(*chunk);
        }
        Some(Self { words })
    }

    /// Serialize to a 256-byte little-endian array.
    pub fn to_bytes(&self) -> [u8; TOKEN_BLOOM_BYTES] {
        let mut out = [0u8; TOKEN_BLOOM_BYTES];
        for (idx, word) in self.words.iter().enumerate() {
            out[idx * 8..(idx + 1) * 8].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    /// Build a `TokenBloom` directly from raw source bytes.
    ///
    /// Fast path: valid UTF-8 is scanned in-place with zero allocation.
    /// Legacy encodings (GBK, Windows-1252, etc.) fall back to
    /// `workspace::decode_source` so non-UTF-8 files never suffer false negatives.
    pub fn from_source_bytes(raw: &[u8]) -> Self {
        if std::str::from_utf8(raw).is_ok() {
            Self::from_utf8_bytes(raw)
        } else {
            let decoded = workspace::decode_source(raw);
            Self::from_utf8_bytes(decoded.text.as_bytes())
        }
    }

    /// Build a `TokenBloom` from already-validated UTF-8 bytes.
    pub fn from_utf8_bytes(bytes: &[u8]) -> Self {
        let mut bloom = Self::new();
        let mut stack_buf = [0u8; 128];
        let mut heap_buf = Vec::new();
        let mut i = 0usize;
        let len = bytes.len();

        while i < len {
            while i < len && !is_ident_byte(bytes[i]) {
                i += 1;
            }
            let start = i;
            while i < len && is_ident_byte(bytes[i]) {
                i += 1;
            }
            let tok_len = i - start;
            if tok_len == 0 {
                continue;
            }
            let raw_tok = &bytes[start..i];
            if tok_len <= stack_buf.len() {
                for (dst, &src) in stack_buf[..tok_len].iter_mut().zip(raw_tok.iter()) {
                    *dst = src.to_ascii_lowercase();
                }
                bloom.insert_lower_token(&stack_buf[..tok_len]);
            } else {
                heap_buf.clear();
                heap_buf.extend(raw_tok.iter().map(|b| b.to_ascii_lowercase()));
                bloom.insert_lower_token(&heap_buf);
            }
        }

        bloom
    }

    #[inline]
    fn insert_lower_token(&mut self, lower: &[u8]) {
        self.set_hash(b'T', lower);
        if lower.len() >= 3 {
            for win in lower.windows(3) {
                self.set_hash(b'G', win);
            }
        }
    }

    #[inline]
    fn set_hash(&mut self, domain: u8, data: &[u8]) {
        let (h1, h2) = bloom_hash_pair(domain, data);
        for i in 0..BLOOM_HASH_COUNT {
            let bit = (h1.wrapping_add(i.wrapping_mul(h2))) & TOKEN_BLOOM_BITS_MASK;
            let word = (bit >> 6) as usize;
            let mask = 1u64 << (bit & 63);
            self.words[word] |= mask;
        }
    }

    #[inline]
    fn test_hash(&self, domain: u8, data: &[u8]) -> bool {
        let (h1, h2) = bloom_hash_pair(domain, data);
        for i in 0..BLOOM_HASH_COUNT {
            let bit = (h1.wrapping_add(i.wrapping_mul(h2))) & TOKEN_BLOOM_BITS_MASK;
            let word = (bit >> 6) as usize;
            let mask = 1u64 << (bit & 63);
            if (self.words[word] & mask) == 0 {
                return false;
            }
        }
        true
    }

    /// Sound membership test for an exact ASCII-lowercased identifier token.
    pub fn may_contain_exact_token(&self, lower_token: &[u8]) -> bool {
        if lower_token.is_empty() {
            return true;
        }
        if !self.test_hash(b'T', lower_token) {
            return false;
        }
        if lower_token.len() >= 3 {
            for win in lower_token.windows(3) {
                if !self.test_hash(b'G', win) {
                    return false;
                }
            }
        }
        true
    }

    /// Sound membership test for an ASCII-lowercased substring inside an identifier.
    ///
    /// Substrings shorter than 3 bytes cannot be rejected by trigrams, so they
    /// conservatively return `true` (preserving zero false negatives).
    pub fn may_contain_substring(&self, lower_sub: &[u8]) -> bool {
        if lower_sub.len() < 3 {
            return true;
        }
        for win in lower_sub.windows(3) {
            if !self.test_hash(b'G', win) {
                return false;
            }
        }
        true
    }

    /// Check whether a file with `rel_path` may match `query` segments.
    ///
    /// Any query segment already present (ASCII case-insensitively) in `rel_path`
    /// is treated as satisfied so qualified names like `mod_name::target` are not
    /// wrongly rejected when `mod_name` comes from the file path.
    pub fn may_contain_query_segments(
        &self,
        segments: &[String],
        rel_path: &str,
        exact_word: bool,
    ) -> bool {
        let path_lower = rel_path.to_ascii_lowercase();
        for seg in segments {
            if path_lower.contains(seg.as_str()) {
                continue;
            }
            let ok = if exact_word {
                self.may_contain_exact_token(seg.as_bytes())
            } else {
                self.may_contain_substring(seg.as_bytes())
            };
            if !ok {
                return false;
            }
        }
        true
    }
}

/// Precompiled bitmask probe for testing a fixed query directly against raw
/// 256-byte persisted `TokenBloom` bytes without copying or re-hashing per file.
struct CompiledBloomProbe {
    /// Non-zero `(word_idx, required_mask)` pairs ordered by highest bit density
    /// first so non-matching files reject on the very first `u64` check.
    word_masks: Vec<(usize, u64)>,
}

impl CompiledBloomProbe {
    fn from_exact_token(lower_token: &[u8]) -> Self {
        let mut bloom = TokenBloom::new();
        if !lower_token.is_empty() {
            bloom.set_hash(b'T', lower_token);
            if lower_token.len() >= 3 {
                for win in lower_token.windows(3) {
                    bloom.set_hash(b'G', win);
                }
            }
        }
        Self::from_bloom(&bloom)
    }

    fn from_substring(lower_sub: &[u8]) -> Self {
        let mut bloom = TokenBloom::new();
        if lower_sub.len() >= 3 {
            for win in lower_sub.windows(3) {
                bloom.set_hash(b'G', win);
            }
        }
        Self::from_bloom(&bloom)
    }

    fn from_bloom(bloom: &TokenBloom) -> Self {
        let mut word_masks: Vec<(usize, u64)> = bloom
            .words
            .iter()
            .enumerate()
            .filter_map(|(idx, &w)| (w != 0).then_some((idx, w)))
            .collect();
        word_masks.sort_by_key(|a| std::cmp::Reverse(a.1.count_ones()));
        Self { word_masks }
    }

    #[inline]
    fn matches_raw_bytes(&self, raw: &[u8; TOKEN_BLOOM_BYTES]) -> bool {
        for &(word_idx, mask) in &self.word_masks {
            let offset = word_idx * 8;
            let word = u64::from_le_bytes([
                raw[offset],
                raw[offset + 1],
                raw[offset + 2],
                raw[offset + 3],
                raw[offset + 4],
                raw[offset + 5],
                raw[offset + 6],
                raw[offset + 7],
            ]);
            if (word & mask) != mask {
                return false;
            }
        }
        true
    }
}

/// Zero-allocation ASCII case-insensitive substring check (`lower_needle` must
/// already be ASCII-lowercased).
#[inline]
fn contains_ascii_icase(haystack: &[u8], lower_needle: &[u8]) -> bool {
    if lower_needle.is_empty() {
        return true;
    }
    if lower_needle.len() > haystack.len() {
        return false;
    }
    let first = lower_needle[0];
    let limit = haystack.len() - lower_needle.len();
    for i in 0..=limit {
        if haystack[i].to_ascii_lowercase() == first
            && haystack[i..i + lower_needle.len()]
                .iter()
                .zip(lower_needle.iter())
                .all(|(h, n)| h.to_ascii_lowercase() == *n)
        {
            return true;
        }
    }
    false
}

#[inline]
fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || !b.is_ascii()
}

/// Fast deterministic 2-independent 64-bit hash pair (FNV-1a + SplitMix64).
#[inline]
fn bloom_hash_pair(domain: u8, data: &[u8]) -> (u64, u64) {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325 ^ u64::from(domain);
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4 ^ (u64::from(domain).wrapping_mul(0x9e37_79b9));
    for &b in data {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.wrapping_mul(0x517c_c1b7_2722_0a95) ^ u64::from(b);
    }
    let m1 = splitmix64(h1);
    let m2 = splitmix64(h2) | 1;
    (m1, m2)
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Split a raw query string (e.g. `pkg::Foo::bar` or `handleRequest`) into
/// deduplicated, ASCII-lowercased identifier segments.
pub fn extract_query_segments(query: &str) -> Vec<String> {
    let bytes = query.as_bytes();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && !is_ident_byte(bytes[i]) {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && is_ident_byte(bytes[i]) {
            i += 1;
        }
        if i > start {
            let seg = query[start..i].to_ascii_lowercase();
            if seen.insert(seg.clone()) {
                out.push(seg);
            }
        }
    }
    out
}

/// Extract the terminal identifier segment for symbol definition/reference lookup.
///
/// Example: `Foo::bar` → `"bar"`, `pkg.MyStruct` → `"MyStruct"`.
pub fn terminal_identifier(query: &str) -> &str {
    let trimmed = query.trim();
    let bytes = trimmed.as_bytes();
    let mut end = bytes.len();
    while end > 0 && !is_ident_byte(bytes[end - 1]) {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    if start < end {
        &trimmed[start..end]
    } else {
        trimmed
    }
}

// ---------------------------------------------------------------------------
// 3-tier in-process candidate scanner (L0 path + L2 bloom + L1 SIMD)
// ---------------------------------------------------------------------------

/// Scanning objective controlling scoring, word-boundary checks, and early stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateScanMode {
    /// Locate likely symbol definition files (declaration lines ranked highest).
    Definitions,
    /// Locate files referencing or calling the symbol (call sites ranked highest).
    References,
    /// Exhaustive zero-false-negative substring pre-filter across all files in scope.
    ExhaustiveSubstring,
}

/// Request parameters for [`scan_candidates`].
pub struct CandidateScanRequest<'a> {
    pub query: &'a str,
    pub scope: Option<&'a str>,
    pub language: Option<&'a str>,
    /// Optional project-relative path of the seed symbol's file. Used in
    /// `References` / `Definitions` mode to prioritize same-directory and
    /// same-subsystem files ahead of unrelated subtrees before Tier 1
    /// `TokenBloom` backfill completes on huge repositories.
    pub preferred_path: Option<&'a str>,
    pub mode: CandidateScanMode,
    pub max_candidates: usize,
    pub timeout: Duration,
    pub cancel: Option<&'a dyn CancelCheck>,
    /// When `true` and `file_inventory` is empty in `scope`, run bounded
    /// pure-Rust discovery and persist the discovered rows in one batch tx.
    pub seed_inventory_if_empty: bool,
}

/// Ranked candidate hit returned by [`scan_candidates`].
#[derive(Debug, Clone)]
pub struct CandidateHit {
    pub file_id: FileId,
    pub path: String,
    pub score: i32,
}

/// Complete output of [`scan_candidates`].
#[derive(Debug, Clone)]
pub struct CandidateScanOutput {
    pub hits: Vec<CandidateHit>,
    /// Total matching candidate count before `max_candidates` truncation.
    pub total_matched: usize,
    /// `true` iff every file in scope was either safely eliminated by a fresh
    /// `TokenBloom` or fully scanned without hitting timeout/cancel/size skip
    /// or disk read errors.
    pub exhaustive: bool,
    /// Number of files eliminated by persisted `TokenBloom` with zero disk I/O.
    pub bloom_pruned: usize,
    /// Number of files read and scanned in L1.
    pub files_scanned: usize,
    /// Inventory files that failed `std::fs::read` during L1 scanning (e.g.
    /// deleted or unreadable on disk). Non-empty implies `exhaustive == false`.
    pub unreadable_file_ids: Vec<FileId>,
    /// Number of files skipped because their size exceeded `MAX_SCAN_FILE_BYTES`.
    /// Non-zero implies `exhaustive == false`.
    pub oversized_skipped: usize,
}

/// Execute the 3-tier pure-Rust candidate scan against `store` + `project_root`.
pub fn scan_candidates(
    store: &Store,
    project_root: &Path,
    req: &CandidateScanRequest<'_>,
) -> Result<CandidateScanOutput> {
    let trimmed = req.query.trim();
    if trimmed.is_empty() || req.max_candidates == 0 {
        return Ok(CandidateScanOutput {
            hits: Vec::new(),
            total_matched: 0,
            exhaustive: true,
            bloom_pruned: 0,
            files_scanned: 0,
            unreadable_file_ids: Vec::new(),
            oversized_skipped: 0,
        });
    }

    let deadline = Instant::now() + req.timeout;
    let scope_str = req.scope.unwrap_or("");

    enum InventorySource {
        Snapshot(Arc<Vec<FileInventoryScanRow>>),
        Owned(Vec<FileInventoryScanRow>),
    }

    impl InventorySource {
        fn as_slice(&self) -> &[FileInventoryScanRow] {
            match self {
                Self::Snapshot(s) => s.as_slice(),
                Self::Owned(v) => v.as_slice(),
            }
        }
    }

    // Step 1: Load scope inventory from the generation-validated in-memory
    // snapshot cache when scanning the whole repo or when a complete cache is
    // already warm; otherwise query SQLite for the narrow scope (or seed via
    // pure-Rust `ignore` if empty).
    let (mut source, mut inventory_complete, mut from_global_snapshot) = if scope_str.is_empty() {
        let (snap, complete) =
            store.get_cached_inventory_scan_snapshot(MAX_INVENTORY_SCAN_FILES)?;
        (InventorySource::Snapshot(snap), complete, true)
    } else if let Some((snap, true)) =
        store.try_get_cached_inventory_scan_snapshot(MAX_INVENTORY_SCAN_FILES)
    {
        (InventorySource::Snapshot(snap), true, true)
    } else {
        let rows = store.list_file_inventory_for_scan_in_scope(
            scope_str,
            req.language,
            MAX_INVENTORY_SCAN_FILES,
        )?;
        let complete = rows.len() < MAX_INVENTORY_SCAN_FILES;
        (InventorySource::Owned(rows), complete, false)
    };

    let scope_bounds = if scope_str.is_empty() {
        None
    } else {
        Store::inventory_scope_bounds(scope_str)
    };

    fn slice_for_scope<'a>(
        all: &'a [FileInventoryScanRow],
        scope_bounds: Option<&(String, String, String)>,
        use_bounds: bool,
    ) -> (&'a [FileInventoryScanRow], &'a [FileInventoryScanRow]) {
        if !use_bounds {
            return (all, &[]);
        }
        let Some((normalized, lower, upper)) = scope_bounds else {
            return (all, &[]);
        };
        let exact = match all.binary_search_by(|r| r.path.as_str().cmp(normalized.as_str())) {
            Ok(idx) => &all[idx..=idx],
            Err(_) => &[],
        };
        let start = all.partition_point(|r| r.path.as_str() < lower.as_str());
        let end = all.partition_point(|r| r.path.as_str() < upper.as_str());
        (exact, &all[start..end])
    }

    let has_matching_rows = {
        let (s1, s2) = slice_for_scope(
            source.as_slice(),
            scope_bounds.as_ref(),
            from_global_snapshot,
        );
        s1.iter().chain(s2.iter()).any(|row| {
            !from_global_snapshot || req.language.is_none_or(|lang| row.language == lang)
        })
    };

    if !has_matching_rows && req.seed_inventory_if_empty {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(CandidateScanOutput {
                hits: Vec::new(),
                total_matched: 0,
                exhaustive: false,
                bloom_pruned: 0,
                files_scanned: 0,
                unreadable_file_ids: Vec::new(),
                oversized_skipped: 0,
            });
        }
        // Cap on-demand discovery time so cold non-exhaustive scans on huge
        // roots leave budget for actual byte scanning.
        let discover_cap = if req.mode == CandidateScanMode::ExhaustiveSubstring {
            remaining
        } else {
            remaining.min(Duration::from_millis(600))
        };
        let max_discover = if req.mode == CandidateScanMode::ExhaustiveSubstring {
            MAX_INVENTORY_SCAN_FILES
        } else {
            20_000
        };
        let (entries, complete) = discover_files_with_metadata_bounded(
            project_root,
            req.scope,
            &DiscoveryConfig::default(),
            max_discover,
            discover_cap,
        )?;
        inventory_complete = complete;
        let discovered: Vec<DiscoveredFile> = entries
            .into_iter()
            .filter_map(|entry| {
                let rel = entry.path.to_string_lossy().replace('\\', "/");
                if rel.is_empty() {
                    return None;
                }
                if let Some(lang) = req.language
                    && entry.language.as_str() != lang
                {
                    return None;
                }
                let file_id = FileId::generate(&rel);
                Some(DiscoveredFile {
                    file_id,
                    path: rel,
                    language: entry.language,
                    mtime: entry.mtime,
                    size: entry.size,
                    inode: entry.inode,
                    dev: entry.dev,
                })
            })
            .collect();
        if !discovered.is_empty() {
            let _ = store.insert_file_inventory_batch(&discovered);
            let rows = discovered
                .into_iter()
                .map(|d| FileInventoryScanRow {
                    file_id: d.file_id,
                    path: d.path,
                    language: d.language.as_str().to_string(),
                    mtime: d.mtime,
                    size: d.size,
                    token_bloom: None,
                    bloom_mtime: None,
                    bloom_size: None,
                })
                .collect();
            source = InventorySource::Owned(rows);
            from_global_snapshot = false;
        }
    }

    let (slice_exact, slice_children) = slice_for_scope(
        source.as_slice(),
        scope_bounds.as_ref(),
        from_global_snapshot,
    );
    let total_rows = slice_exact.len() + slice_children.len();
    if total_rows == 0 {
        return Ok(CandidateScanOutput {
            hits: Vec::new(),
            total_matched: 0,
            exhaustive: inventory_complete,
            bloom_pruned: 0,
            files_scanned: 0,
            unreadable_file_ids: Vec::new(),
            oversized_skipped: 0,
        });
    }

    // Prepare query matchers and precompile TokenBloom bitmask probes ONCE so
    // per-file filtering over 64k+ rows does zero hashing, zero 256-byte copies,
    // and zero path String allocations.
    let segments = extract_query_segments(trimmed);
    let term_ident = terminal_identifier(trimmed);
    let term_ident_lower = term_ident.to_ascii_lowercase();
    let exact_word = !matches!(req.mode, CandidateScanMode::ExhaustiveSubstring);
    let compiled_exact_probe =
        exact_word.then(|| CompiledBloomProbe::from_exact_token(term_ident_lower.as_bytes()));
    let compiled_segment_probes: Vec<(&[u8], CompiledBloomProbe)> = if exact_word {
        Vec::new()
    } else {
        segments
            .iter()
            .map(|seg| {
                (
                    seg.as_bytes(),
                    CompiledBloomProbe::from_substring(seg.as_bytes()),
                )
            })
            .collect()
    };

    // Step 2: L0 path + proximity scoring + L2 persisted TokenBloom pruning
    // (borrowed directly from the cached snapshot — zero row/BLOB cloning).
    let mut bloom_pruned = 0usize;
    let mut candidates_to_scan: Vec<(i32, &FileInventoryScanRow)> = Vec::new();
    let preferred_dir = req
        .preferred_path
        .and_then(|p| p.rsplit_once('/').map(|(d, _)| d));
    let preferred_top = req
        .preferred_path
        .and_then(|p| p.split('/').next())
        .filter(|s| !s.is_empty());

    for row in slice_exact.iter().chain(slice_children.iter()) {
        if from_global_snapshot
            && let Some(lang) = req.language
            && row.language != lang
        {
            continue;
        }
        let mut bloom_verified = false;
        if row.has_fresh_bloom()
            && let Some(raw) = row.token_bloom.as_ref()
        {
            let maybe = if let Some(ref exact_probe) = compiled_exact_probe {
                // For Definitions/References, the terminal identifier MUST exist in the file.
                exact_probe.matches_raw_bytes(raw)
            } else {
                let path_bytes = row.path.as_bytes();
                compiled_segment_probes.iter().all(|(seg_bytes, probe)| {
                    probe.matches_raw_bytes(raw) || contains_ascii_icase(path_bytes, seg_bytes)
                })
            };
            if !maybe {
                bloom_pruned += 1;
                continue;
            }
            bloom_verified = true;
        }
        let mut l0_score = score_path_l0(&row.path, &term_ident_lower, req.mode);
        if bloom_verified {
            // Files that explicitly survived TokenBloom filtering are high-value
            // hits and should be scanned ahead of unindexed cold files.
            l0_score += 120;
        }
        if let Some(pdir) = preferred_dir
            && row.path.rsplit_once('/').is_some_and(|(d, _)| d == pdir)
        {
            l0_score += 240;
        } else if let Some(ptop) = preferred_top
            && row.path.split('/').next() == Some(ptop)
        {
            l0_score += 100;
        }
        candidates_to_scan.push((l0_score, row));
    }

    // In Definitions and References modes, scan L0/proximity/bloom-verified
    // files first so tight timeouts on huge repositories (e.g. Linux kernel)
    // discover same-subsystem callers/definitions immediately even before
    // background Tier 1 TokenBloom backfill finishes.
    if matches!(
        req.mode,
        CandidateScanMode::Definitions | CandidateScanMode::References
    ) {
        candidates_to_scan.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.path.cmp(&b.1.path)));
    }

    // Build SIMD / Aho-Corasick matchers once before Rayon fan-out.
    let exact_matcher: Option<AhoCorasick> = if exact_word {
        AhoCorasickBuilder::new()
            .ascii_case_insensitive(false)
            .build([term_ident])
            .ok()
    } else {
        None
    };
    let ci_matcher: Option<AhoCorasick> = if !segments.is_empty() {
        AhoCorasickBuilder::new()
            .ascii_case_insensitive(true)
            .build(&segments)
            .ok()
    } else {
        None
    };

    // Step 3: L1 chunked Rayon parallel byte scan + opportunistic TokenBloom backfill.
    let mut all_hits: Vec<CandidateHit> = Vec::new();
    let mut bloom_updates: Vec<TokenBloomUpdate> = Vec::new();
    let mut unreadable_file_ids: Vec<FileId> = Vec::new();
    let mut files_scanned = 0usize;
    let mut interrupted = false;
    let oversized_skipped = AtomicUsize::new(0);
    let scan_mode = req.mode;

    for chunk in candidates_to_scan.chunks(SCAN_CHUNK_SIZE) {
        if Instant::now() >= deadline || req.cancel.is_some_and(CancelCheck::is_cancelled) {
            interrupted = true;
            break;
        }

        let chunk_results: Vec<(
            Option<CandidateHit>,
            Option<TokenBloomUpdate>,
            Option<FileId>,
        )> = chunk
            .par_iter()
            .map(|(l0_score, row)| {
                let abs_path = project_root.join(&row.path);
                let meta_len = row.size.max(0) as u64;
                if meta_len > MAX_SCAN_FILE_BYTES {
                    oversized_skipped.fetch_add(1, Ordering::Relaxed);
                    return (None, None, None);
                }
                let raw = match std::fs::read(&abs_path) {
                    Ok(bytes) => bytes,
                    Err(_) => return (None, None, Some(row.file_id)),
                };
                if raw.len() as u64 > MAX_SCAN_FILE_BYTES {
                    oversized_skipped.fetch_add(1, Ordering::Relaxed);
                    return (None, None, None);
                }

                // Zero-copy UTF-8 fast path; decode legacy encodings (GBK/Win1252) on fallback.
                let decoded_owned: std::borrow::Cow<'_, [u8]> = if std::str::from_utf8(&raw).is_ok()
                {
                    std::borrow::Cow::Borrowed(&raw)
                } else {
                    std::borrow::Cow::Owned(workspace::decode_source(&raw).text.into_bytes())
                };
                let text_bytes: &[u8] = decoded_owned.as_ref();

                // Opportunistically compute TokenBloom when missing or stale.
                let bloom_update = if !row.has_fresh_bloom() {
                    let bloom = TokenBloom::from_utf8_bytes(text_bytes);
                    Some(TokenBloomUpdate {
                        file_id: row.file_id,
                        mtime: row.mtime,
                        size: row.size,
                        bloom: bloom.to_bytes(),
                    })
                } else {
                    None
                };

                let hit = match scan_mode {
                    CandidateScanMode::ExhaustiveSubstring => {
                        if matches_all_segments_ci(
                            text_bytes,
                            &row.path,
                            &segments,
                            ci_matcher.as_ref(),
                        ) {
                            Some(CandidateHit {
                                file_id: row.file_id,
                                path: row.path.clone(),
                                score: *l0_score + 10,
                            })
                        } else {
                            None
                        }
                    }
                    CandidateScanMode::Definitions | CandidateScanMode::References => {
                        score_exact_word_file(
                            text_bytes,
                            term_ident.as_bytes(),
                            exact_matcher.as_ref(),
                            scan_mode,
                        )
                        .map(|content_score| CandidateHit {
                            file_id: row.file_id,
                            path: row.path.clone(),
                            score: *l0_score + content_score,
                        })
                    }
                };

                (hit, bloom_update, None)
            })
            .collect();

        files_scanned += chunk.len();
        for (hit, bloom_update, unreadable) in chunk_results {
            if let Some(h) = hit {
                all_hits.push(h);
            }
            if let Some(u) = bloom_update {
                bloom_updates.push(u);
            }
            if let Some(fid) = unreadable {
                unreadable_file_ids.push(fid);
            }
        }
    }

    // Best-effort single-tx persistence of opportunistically computed blooms.
    if !bloom_updates.is_empty() {
        let _ = store.update_file_token_blooms_batch(&bloom_updates);
    }

    // Resolve canonical FileId from `files` table ONLY for the top returned hits
    // (avoids O(N) canonicalize calls across thousands of non-matching files).
    all_hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
    let total_matched = all_hits.len();
    all_hits.truncate(req.max_candidates);
    for hit in &mut all_hits {
        if let Ok(Some(canonical)) = store.resolve_file_id(project_root, &hit.path) {
            hit.file_id = canonical;
        }
    }
    let mut seen = HashSet::with_capacity(all_hits.len());
    all_hits.retain(|h| seen.insert(h.file_id));

    let oversized_count = oversized_skipped.load(Ordering::Relaxed);
    let exhaustive = inventory_complete
        && !interrupted
        && oversized_count == 0
        && unreadable_file_ids.is_empty();

    Ok(CandidateScanOutput {
        hits: all_hits,
        total_matched,
        exhaustive,
        bloom_pruned,
        files_scanned,
        unreadable_file_ids,
        oversized_skipped: oversized_count,
    })
}

/// L0 path/stem relevance score (pure string math, zero disk I/O).
fn score_path_l0(rel_path: &str, term_lower: &str, mode: CandidateScanMode) -> i32 {
    if term_lower.is_empty() {
        return 0;
    }
    let path_lower = rel_path.to_ascii_lowercase();
    let stem = Path::new(&path_lower)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let stem_compact = stem.replace(['_', '-'], "");
    let term_compact = term_lower.replace(['_', '-'], "");

    let mut score = 0i32;
    if stem == term_lower || (!term_compact.is_empty() && stem_compact == term_compact) {
        score += 120;
    } else if stem.contains(term_lower)
        || (!term_compact.is_empty() && stem_compact.contains(&term_compact))
    {
        score += 60;
    } else if path_lower.contains(term_lower) {
        score += 25;
    }

    if mode == CandidateScanMode::Definitions
        && (path_lower.contains("/test")
            || path_lower.contains("_test.")
            || path_lower.contains(".test.")
            || path_lower.contains(".spec.")
            || path_lower.starts_with("tests/")
            || path_lower.contains("/fixtures/")
            || path_lower.contains("/mocks/"))
    {
        score -= 25;
    }
    score
}

fn matches_all_segments_ci(
    text_bytes: &[u8],
    rel_path: &str,
    segments: &[String],
    ac: Option<&AhoCorasick>,
) -> bool {
    if segments.is_empty() {
        return false;
    }
    let path_lower = rel_path.to_ascii_lowercase();
    let mut satisfied = vec![false; segments.len()];
    let mut remaining = 0usize;
    for (idx, seg) in segments.iter().enumerate() {
        if path_lower.contains(seg.as_str()) {
            satisfied[idx] = true;
        } else {
            remaining += 1;
        }
    }
    if remaining == 0 {
        return true;
    }

    if let Some(ac) = ac {
        for mat in ac.find_overlapping_iter(text_bytes) {
            let pid = mat.pattern().as_usize();
            if !satisfied[pid] {
                satisfied[pid] = true;
                remaining -= 1;
                if remaining == 0 {
                    return true;
                }
            }
        }
        false
    } else {
        let lower_text = String::from_utf8_lossy(text_bytes).to_ascii_lowercase();
        segments
            .iter()
            .enumerate()
            .all(|(idx, seg)| satisfied[idx] || lower_text.contains(seg.as_str()))
    }
}

/// Scan `text_bytes` for word-boundary occurrences of `needle` and compute the
/// best content score across matched lines (distinguishing definitions, calls,
/// imports, and plain references in one pass).
fn score_exact_word_file(
    text_bytes: &[u8],
    needle: &[u8],
    ac: Option<&AhoCorasick>,
    mode: CandidateScanMode,
) -> Option<i32> {
    if needle.is_empty() {
        return None;
    }

    let mut best_score: Option<i32> = None;
    let mut matches_checked = 0usize;
    const MAX_MATCHES_PER_FILE: usize = 32;

    let mut evaluate_match = |start: usize, end: usize| -> bool {
        if !is_word_boundary(text_bytes, start, end) {
            return true;
        }
        let line_score = classify_match_line(text_bytes, start, end, mode);
        best_score = Some(best_score.map_or(line_score, |prev| prev.max(line_score)));
        matches_checked += 1;
        // Stop early once we found a strong definition hit in Definitions mode
        // or checked enough occurrences in the file.
        if mode == CandidateScanMode::Definitions && line_score >= 200 {
            return false;
        }
        matches_checked < MAX_MATCHES_PER_FILE
    };

    if let Some(ac) = ac {
        for mat in ac.find_iter(text_bytes) {
            if !evaluate_match(mat.start(), mat.end()) {
                break;
            }
        }
    } else {
        let finder = memchr::memmem::Finder::new(needle);
        let mut offset = 0usize;
        while let Some(rel) = finder.find(&text_bytes[offset..]) {
            let start = offset + rel;
            let end = start + needle.len();
            if !evaluate_match(start, end) {
                break;
            }
            offset = end;
        }
    }

    best_score
}

#[inline]
fn is_word_boundary(bytes: &[u8], start: usize, end: usize) -> bool {
    let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
    let right_ok = end >= bytes.len() || !is_ident_byte(bytes[end]);
    left_ok && right_ok
}

fn classify_match_line(bytes: &[u8], start: usize, end: usize, mode: CandidateScanMode) -> i32 {
    let line_start = memrchr(b'\n', &bytes[..start]).map_or(0, |p| p + 1);
    let line_end = memchr(b'\n', &bytes[end..]).map_or(bytes.len(), |p| end + p);
    let prefix = std::str::from_utf8(&bytes[line_start..start])
        .unwrap_or("")
        .trim();
    let suffix = std::str::from_utf8(&bytes[end..line_end])
        .unwrap_or("")
        .trim_start();

    // Pure comment lines carry lowest priority.
    if prefix.starts_with("//")
        || prefix.starts_with('#')
            && !prefix.starts_with("#define")
            && !prefix.starts_with("#include")
        || prefix.starts_with('*')
        || prefix.starts_with("/*")
    {
        return 1;
    }

    // Import / include / use lines.
    if is_import_prefix(prefix) {
        return match mode {
            CandidateScanMode::Definitions => -40,
            CandidateScanMode::References => 15,
            CandidateScanMode::ExhaustiveSubstring => 10,
        };
    }

    let is_call_syntax = suffix.starts_with('(')
        || suffix.starts_with("::<")
        || (suffix.starts_with('<') && suffix.contains(">("));
    let is_decl_line = is_declaration_line(prefix, suffix, is_call_syntax);

    match mode {
        CandidateScanMode::Definitions => {
            if is_decl_line {
                220
            } else if is_call_syntax {
                60
            } else {
                25
            }
        }
        CandidateScanMode::References => {
            if is_call_syntax && !is_decl_line {
                120
            } else if is_decl_line {
                40
            } else {
                50
            }
        }
        CandidateScanMode::ExhaustiveSubstring => 10,
    }
}

fn is_import_prefix(prefix: &str) -> bool {
    prefix.starts_with("import ")
        || prefix.starts_with("from ")
        || prefix.starts_with("use ")
        || prefix.starts_with("pub use ")
        || prefix.starts_with("#include")
        || prefix.contains("require(")
}

fn is_declaration_line(prefix: &str, suffix: &str, is_call_syntax: bool) -> bool {
    // Explicit declaration keywords immediately preceding the identifier.
    const DECL_KEYWORDS: &[&str] = &[
        "fn",
        "def",
        "func",
        "function",
        "class",
        "struct",
        "enum",
        "trait",
        "interface",
        "type",
        "const",
        "static",
        "let",
        "var",
        "val",
        "protocol",
        "record",
        "namespace",
        "mod",
        "module",
        "object",
        "actor",
        "macro_rules!",
        "#define",
    ];
    let last_word = prefix
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '!' && c != '#')
        .rfind(|w| !w.is_empty());

    if let Some(kw) = last_word
        && DECL_KEYWORDS.contains(&kw)
    {
        return true;
    }

    // Export / visibility + assignment: `export const Foo = ...`, `Foo = ...`
    if (prefix.starts_with("export ") || prefix.starts_with("pub "))
        && (suffix.starts_with('=')
            || suffix.starts_with(':')
            || suffix.starts_with('{')
            || suffix.starts_with('<'))
    {
        return true;
    }

    // Method/function definition in C/C++/Java/C#/TS/JS: non-control prefix + `name(...) {`
    if is_call_syntax && (suffix.contains('{') || suffix.contains("->") || suffix.contains("):")) {
        let control = matches!(
            last_word,
            Some("if" | "while" | "for" | "switch" | "return" | "await" | "yield" | "throw")
        );
        if !control && !prefix.ends_with('.') && !prefix.ends_with("->") && !prefix.ends_with("::")
        {
            return true;
        }
    }

    false
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use encoding_rs::{GBK, WINDOWS_1252};
    use types::Language;

    fn test_store() -> Store {
        let store = Store::open_in_memory().unwrap();
        store.init_schema().unwrap();
        store
    }

    #[test]
    fn token_bloom_roundtrip_and_zero_false_negatives() {
        let src = b"
            pub struct PaymentProcessor { amount: u64 }
            pub fn process_payment(x: i32, a: i32) -> i32 { a + x }
            const AB: usize = 1;
        ";
        let bloom = TokenBloom::from_source_bytes(src);
        let bytes = bloom.to_bytes();
        assert_eq!(bytes.len(), TOKEN_BLOOM_BYTES);
        let restored = TokenBloom::from_bytes(&bytes).expect("valid 256B bloom");
        assert_eq!(bloom, restored);

        // Exact tokens (case-folded) including 1-2 char short identifiers
        assert!(restored.may_contain_exact_token(b"paymentprocessor"));
        assert!(restored.may_contain_exact_token(b"process_payment"));
        assert!(restored.may_contain_exact_token(b"ab"));
        assert!(restored.may_contain_exact_token(b"x"));

        // Substrings (>= 3 chars) via trigrams
        assert!(restored.may_contain_substring(b"pay"));
        assert!(restored.may_contain_substring(b"processor"));
        assert!(restored.may_contain_substring(b"cess_pay"));

        // Short substrings (< 3 chars) conservatively allowed (0 false negatives)
        assert!(restored.may_contain_substring(b"zz"));
        assert!(restored.may_contain_substring(b"q"));

        // Qualified name segments with path component match
        let segs = extract_query_segments("billing::PaymentProcessor");
        assert!(restored.may_contain_query_segments(&segs, "src/billing/mod.rs", false));

        // Unrelated long token should be rejected
        assert!(!restored.may_contain_substring(b"nonexistent_completely_different_symbol"));
    }

    #[test]
    fn token_bloom_decodes_gbk_and_windows1252_with_zero_false_negatives() {
        let utf8_gbk = "\
# 这是中文注释：用于触发 chardetng 识别 GBK 编码\n\
# 更多中文说明确保字节分布稳定\n\
def 计算总和(a, b):\n\
    return a + b\n";
        let (gbk_bytes, _, _) = GBK.encode(utf8_gbk);
        let bloom = TokenBloom::from_source_bytes(&gbk_bytes);
        assert!(bloom.may_contain_exact_token("计算总和".as_bytes()));
        assert!(bloom.may_contain_substring("计算".as_bytes()));

        let utf8_win1252 = "// café résumé naïve année hôtel façade\nfn parse_resume() {}\n";
        let (win_bytes, _, _) = WINDOWS_1252.encode(utf8_win1252);
        let bloom_win = TokenBloom::from_source_bytes(&win_bytes);
        assert!(bloom_win.may_contain_exact_token(b"parse_resume"));
        assert!(bloom_win.may_contain_substring(b"resume"));
    }

    #[test]
    fn scanner_ranks_definition_above_importers_and_supports_non_callable_types() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        std::fs::write(
            root.path().join("src/a_consumer.rs"),
            "use crate::models::OrderBook;\nfn run(b: OrderBook) {}\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("src/models.rs"),
            "pub struct OrderBook { pub depth: usize }\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("src/unrelated.rs"),
            "pub fn something_else() {}\n",
        )
        .unwrap();

        let store = test_store();
        let out = scan_candidates(
            &store,
            root.path(),
            &CandidateScanRequest {
                query: "OrderBook",
                scope: None,
                language: None,
                preferred_path: None,
                mode: CandidateScanMode::Definitions,
                max_candidates: 10,
                timeout: Duration::from_secs(2),
                cancel: None,
                seed_inventory_if_empty: true,
            },
        )
        .unwrap();

        assert!(out.exhaustive);
        assert_eq!(out.hits.len(), 2);
        assert_eq!(
            out.hits[0].path, "src/models.rs",
            "definition file must rank above consumer file: {:?}",
            out.hits
        );

        // Second scan should prune unrelated.rs via persisted TokenBloom (zero disk read!)
        let out2 = scan_candidates(
            &store,
            root.path(),
            &CandidateScanRequest {
                query: "OrderBook",
                scope: None,
                language: None,
                preferred_path: None,
                mode: CandidateScanMode::Definitions,
                max_candidates: 10,
                timeout: Duration::from_secs(2),
                cancel: None,
                seed_inventory_if_empty: false,
            },
        )
        .unwrap();
        assert_eq!(out2.bloom_pruned, 1);
        assert_eq!(out2.files_scanned, 2);
        assert_eq!(out2.hits[0].path, "src/models.rs");
    }

    #[test]
    fn scanner_invalidates_stale_bloom_when_mtime_changes() {
        let root = tempfile::tempdir().unwrap();
        let file_path = root.path().join("src/dynamic.rs");
        std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
        std::fs::write(&file_path, "pub fn old_symbol() {}\n").unwrap();

        let store = test_store();
        let fid = FileId::generate("src/dynamic.rs");
        store
            .insert_file_inventory(&DiscoveredFile {
                file_id: fid,
                path: "src/dynamic.rs".into(),
                language: Language::Rust,
                mtime: 100,
                size: 23,
                inode: 1,
                dev: 1,
            })
            .unwrap();
        let old_bloom = TokenBloom::from_source_bytes(b"pub fn old_symbol() {}\n");
        store
            .update_file_token_blooms_batch(&[TokenBloomUpdate {
                file_id: fid,
                mtime: 100,
                size: 23,
                bloom: old_bloom.to_bytes(),
            }])
            .unwrap();

        // File modified on disk and inventory updated with new (mtime, size)
        std::fs::write(&file_path, "pub fn brand_new_symbol() {}\n").unwrap();
        store
            .insert_file_inventory(&DiscoveredFile {
                file_id: fid,
                path: "src/dynamic.rs".into(),
                language: Language::Rust,
                mtime: 200,
                size: 29,
                inode: 1,
                dev: 1,
            })
            .unwrap();

        let out = scan_candidates(
            &store,
            root.path(),
            &CandidateScanRequest {
                query: "brand_new_symbol",
                scope: None,
                language: None,
                preferred_path: None,
                mode: CandidateScanMode::ExhaustiveSubstring,
                max_candidates: 10,
                timeout: Duration::from_secs(2),
                cancel: None,
                seed_inventory_if_empty: false,
            },
        )
        .unwrap();
        assert_eq!(out.bloom_pruned, 0);
        assert_eq!(out.hits.len(), 1);
        assert_eq!(out.hits[0].path, "src/dynamic.rs");
    }

    #[test]
    fn references_mode_prioritizes_same_directory_over_alphabetically_earlier_trees() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("arch")).unwrap();
        std::fs::create_dir_all(root.path().join("io_uring")).unwrap();
        std::fs::write(
            root.path().join("arch/early.c"),
            "int other(void) { return io_submit_sqes(0, 1); }\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("io_uring/sqpoll.c"),
            "int sq_run(void) { return io_submit_sqes(0, 2); }\n",
        )
        .unwrap();

        let store = test_store();
        let out = scan_candidates(
            &store,
            root.path(),
            &CandidateScanRequest {
                query: "io_submit_sqes",
                scope: None,
                language: None,
                preferred_path: Some("io_uring/io_uring.c"),
                mode: CandidateScanMode::References,
                max_candidates: 10,
                timeout: Duration::from_secs(2),
                cancel: None,
                seed_inventory_if_empty: true,
            },
        )
        .unwrap();

        assert_eq!(out.hits.len(), 2);
        assert_eq!(
            out.hits[0].path, "io_uring/sqpoll.c",
            "same-directory caller must rank ahead of alphabetically earlier arch/ file: {:?}",
            out.hits
        );
    }

    #[test]
    fn compiled_bloom_probe_matches_token_bloom_identically() {
        let bloom = TokenBloom::from_utf8_bytes(b"int io_submit_sqes(struct io_ring_ctx *ctx) {}");
        let raw = bloom.to_bytes();

        for tok in [
            "io_submit_sqes",
            "submit",
            "sq",
            "io_ring_ctx",
            "zzz_missing_symbol_999",
        ] {
            let exact_probe = CompiledBloomProbe::from_exact_token(tok.as_bytes());
            assert_eq!(
                exact_probe.matches_raw_bytes(&raw),
                bloom.may_contain_exact_token(tok.as_bytes()),
                "exact mismatch for {tok}"
            );

            let sub_probe = CompiledBloomProbe::from_substring(tok.as_bytes());
            assert_eq!(
                sub_probe.matches_raw_bytes(&raw),
                bloom.may_contain_substring(tok.as_bytes()),
                "substring mismatch for {tok}"
            );
        }

        assert!(contains_ascii_icase(b"io_uring/Io_Uring.c", b"io_uring"));
        assert!(!contains_ascii_icase(b"mm/slub.c", b"io_uring"));
    }
}
