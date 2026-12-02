//! Pure-Rust incremental diff budgeting, hunk coalescing & priority kernels for `code-context`.
//!
//! Provides inline diff byte budgeting, adaptive context radius scaling, hunk fingerprinting,
//! overlapping hunk merging, source-vs-lockfile diff prioritization, delta token savings
//! estimation, and `<8 KiB` review batch partitioning.
#![deny(clippy::all)]

use std::collections::HashSet;

#[inline]
#[must_use]
pub fn remaining_diff_bytes(max_bytes: u64, used_bytes: u64) -> u64 {
    max_bytes.saturating_sub(used_bytes)
}

#[inline]
#[must_use]
pub fn clamp_diff_radius(radius: u64, min_radius: u64, max_radius: u64) -> u64 {
    if min_radius <= max_radius {
        radius.clamp(min_radius, max_radius)
    } else {
        radius.clamp(max_radius, min_radius)
    }
}

#[inline]
#[must_use]
pub fn hunk_fingerprint64(hunk_text: &str) -> u64 {
    crate::cache_governance::root_key_fingerprint64(hunk_text)
}

/// Scales diff context radius inversely with edit density so dense diffs stay compact inline.
#[inline]
#[must_use]
pub fn adaptive_context_radius(changed_hunks: usize, min_radius: u64, max_radius: u64) -> u64 {
    let raw = match changed_hunks {
        0..=2 => max_radius,
        3..=6 => (max_radius / 2).max(min_radius),
        7..=16 => (max_radius / 3).max(min_radius),
        _ => min_radius,
    };
    clamp_diff_radius(raw, min_radius, max_radius)
}

/// Merges overlapping or nearby 1-based `(start, end)` diff hunks within `context_lines * 2`.
#[must_use]
pub fn merge_diff_hunks(hunks: &[(usize, usize)], context_lines: usize) -> Vec<(usize, usize)> {
    crate::ranking_kernels::merge_adjacent_line_spans(hunks, context_lines.saturating_mul(2))
}

/// Classifies file diff priority tier: `0` core source, `1` config/docs, `2` tests, `3` lock/generated.
#[must_use]
pub fn diff_file_priority_tier(path: &str) -> u8 {
    let lower = path.to_ascii_lowercase();
    if is_lock_or_generated_diff_path(&lower) {
        return 3;
    }
    if lower.starts_with("tests/")
        || lower.contains("/tests/")
        || lower.contains(".test.")
        || lower.contains(".spec.")
        || lower.ends_with("_test.rs")
        || lower.ends_with("_test.go")
    {
        return 2;
    }
    if lower.ends_with(".md")
        || lower.ends_with(".toml")
        || lower.ends_with(".yaml")
        || lower.ends_with(".yml")
        || lower.ends_with(".json")
    {
        return 1;
    }
    0
}

/// Returns `true` for lockfiles, minified bundles, or generated outputs best summarized as stats only.
#[must_use]
pub fn is_lock_or_generated_diff_path(path_lower: &str) -> bool {
    path_lower.ends_with("cargo.lock")
        || path_lower.ends_with("package-lock.json")
        || path_lower.ends_with("pnpm-lock.yaml")
        || path_lower.ends_with("yarn.lock")
        || path_lower.ends_with("bun.lock")
        || path_lower.ends_with(".min.js")
        || path_lower.ends_with(".min.css")
        || path_lower.contains("__generated__")
}

/// Computes changed-line ratio (`changed / total`) in `0.0..=1.0` safely.
#[inline]
#[must_use]
pub fn changed_line_ratio(changed_lines: usize, total_lines: usize) -> f64 {
    if total_lines == 0 {
        return 0.0;
    }
    (changed_lines.min(total_lines) as f64 / total_lines as f64).clamp(0.0, 1.0)
}

/// Estimates tokens saved by sending targeted diff hunks instead of re-reading full files.
#[inline]
#[must_use]
pub fn estimate_delta_tokens_saved(full_file_bytes: u64, diff_hunk_bytes: u64) -> u64 {
    let saved_bytes = remaining_diff_bytes(full_file_bytes, diff_hunk_bytes);
    saved_bytes / 4
}

/// Partitions `(file_idx, diff_bytes)` items into batches each bounded by `batch_budget_bytes`.
#[must_use]
pub fn partition_diff_review_batches(
    items: &[(usize, u64)],
    batch_budget_bytes: u64,
) -> Vec<Vec<usize>> {
    if items.is_empty() {
        return Vec::new();
    }
    let budget = batch_budget_bytes.max(512);
    let mut batches: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    let mut used = 0u64;
    for &(idx, bytes) in items {
        if !cur.is_empty() && remaining_diff_bytes(budget, used) < bytes {
            batches.push(std::mem::take(&mut cur));
            used = 0;
        }
        cur.push(idx);
        used = used.saturating_add(bytes);
    }
    if !cur.is_empty() {
        batches.push(cur);
    }
    batches
}

/// Detects binary or single-line minified diff hunks that should degrade to stat-only summaries.
#[must_use]
pub fn is_minified_or_binary_hunk(hunk_text: &str) -> bool {
    if hunk_text.as_bytes().contains(&0) {
        return true;
    }
    hunk_text.lines().any(|l| l.len() > 2_048)
}

/// Formats compact diff stat line (e.g. `"+42 -11"`).
#[must_use]
pub fn format_compact_diff_stat(added: usize, removed: usize) -> String {
    format!("+{added} -{removed}")
}

/// Deduplicates hunk strings by FNV-1a fingerprint preserving first-seen order.
#[must_use]
pub fn dedup_hunk_texts<'a>(hunks: &[&'a str]) -> Vec<&'a str> {
    let mut seen: HashSet<u64> = HashSet::with_capacity(hunks.len());
    let mut out = Vec::with_capacity(hunks.len());
    for &h in hunks {
        if seen.insert(hunk_fingerprint64(h)) {
            out.push(h);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_eq!(remaining_diff_bytes(7400, 0), 7400);
        assert_eq!(remaining_diff_bytes(7400, 3400), 4000);
        assert_eq!(remaining_diff_bytes(7400, 9000), 0);
        assert_eq!(clamp_diff_radius(0, 2, 20), 2);
        assert_eq!(clamp_diff_radius(99, 2, 20), 20);
        assert_ne!(hunk_fingerprint64("+fn a()"), hunk_fingerprint64("-fn a()"));

        assert_eq!(adaptive_context_radius(1, 2, 12), 12);
        assert_eq!(adaptive_context_radius(30, 2, 12), 2);
        assert_eq!(merge_diff_hunks(&[(10, 12), (15, 18), (40, 42)], 2), vec![(10, 18), (40, 42)]);
        assert_eq!(diff_file_priority_tier("src/main.rs"), 0);
        assert_eq!(diff_file_priority_tier("Cargo.toml"), 1);
        assert_eq!(diff_file_priority_tier("tests/a.rs"), 2);
        assert_eq!(diff_file_priority_tier("Cargo.lock"), 3);
        assert_eq!(estimate_delta_tokens_saved(40_000, 4_000), 9_000);
        assert_eq!(partition_diff_review_batches(&[(0, 4000), (1, 4000), (2, 2000)], 7400), vec![vec![0], vec![1, 2]]);
        assert!(is_minified_or_binary_hunk(&"x".repeat(3000)));
        assert_eq!(format_compact_diff_stat(42, 11), "+42 -11");
        assert_eq!(dedup_hunk_texts(&["+a", "+b", "+a"]), vec!["+a", "+b"]);
    }
}
