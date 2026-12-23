//! Pure-Rust cross-turn snippet deduplication, SimHash64 & boilerplate elision kernels for `code-context`.
//!
//! Computes exact FNV-1a and locality-sensitive 64-bit SimHash fingerprints, detects near-duplicate
//! snippets via Hamming distance, elides verbose license/import boilerplate blocks, and tracks
//! previously delivered snippets in a bounded O(1) ring buffer.
#![deny(clippy::all)]

use std::collections::VecDeque;

#[inline]
#[must_use]
pub fn snippet_exact_hash64(content: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in content.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[inline]
#[must_use]
pub fn clamp_hamming_threshold(dist: u64, min_d: u64, max_d: u64) -> u64 {
    if min_d <= max_d {
        dist.clamp(min_d, max_d)
    } else {
        dist.clamp(max_d, min_d)
    }
}

#[inline]
#[must_use]
pub fn remaining_ring_slots(capacity: u64, used: u64) -> u64 {
    capacity.saturating_sub(used)
}

/// Computes a 64-bit token SimHash fingerprint for near-duplicate snippet detection.
#[must_use]
pub fn simhash64(text: &str) -> u64 {
    let mut weights = [0i32; 64];
    for tok in text.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|t| t.len() >= 2) {
        let h = snippet_exact_hash64(tok);
        for (bit, w) in weights.iter_mut().enumerate() {
            if (h >> bit) & 1 == 1 {
                *w += 1;
            } else {
                *w -= 1;
            }
        }
    }
    let mut fp = 0u64;
    for (bit, &w) in weights.iter().enumerate() {
        if w > 0 {
            fp |= 1u64 << bit;
        }
    }
    fp
}

/// Computes Hamming distance (`0..=64`) between two 64-bit fingerprints.
#[inline]
#[must_use]
pub fn hamming_distance64(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Returns `true` if two snippets are near-duplicates within `max_hamming` (clamped `0..=16`).
#[inline]
#[must_use]
pub fn is_near_duplicate_snippet(a: &str, b: &str, max_hamming: u64) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let limit = clamp_hamming_threshold(max_hamming, 0, 16) as u32;
    hamming_distance64(simhash64(a), simhash64(b)) <= limit
}

/// Elides leading multi-line license/copyright comment headers (>= 5 lines) into a single concise marker.
#[must_use]
pub fn elide_license_header(lines: &[String]) -> Vec<String> {
    if lines.len() < 8 {
        return lines.to_vec();
    }
    let mut header_end = 0usize;
    let mut saw_license_kw = false;
    for (idx, line) in lines.iter().enumerate().take(40) {
        let t = line.trim();
        // Never consume shebangs (`#!`) or Rust doc comments (`//!`, `///`).
        if t.starts_with("#!") || t.starts_with("//!") || t.starts_with("///") {
            break;
        }
        if t.is_empty() {
            if saw_license_kw {
                break;
            }
            header_end = idx + 1;
            continue;
        }
        let is_hash_comment = t.starts_with('#')
            && !t.starts_with("#[")
            && ![
                "#include", "#define", "#pragma", "#if", "#ifdef", "#ifndef", "#elif", "#else",
                "#endif", "#undef", "#error",
            ]
            .iter()
            .any(|kw| {
                t.strip_prefix(kw)
                    .is_some_and(|rest| rest.is_empty() || !rest.as_bytes()[0].is_ascii_alphanumeric())
            });
        let is_comment = t.starts_with("//")
            || is_hash_comment
            || t.starts_with("/*")
            || t.starts_with('*')
            || t.starts_with("*/");
        if !is_comment {
            break;
        }
        let low = t.to_ascii_lowercase();
        if low.contains("copyright") || low.contains("license") || low.contains("spdx-") || low.contains("apache") {
            saw_license_kw = true;
        }
        header_end = idx + 1;
    }
    if saw_license_kw && header_end >= 5 {
        let mut out = Vec::with_capacity(lines.len() - header_end + 1);
        out.push(format!("... [{header_end} license header lines omitted] ..."));
        out.extend_from_slice(&lines[header_end..]);
        out
    } else {
        lines.to_vec()
    }
}

/// Elides long consecutive import blocks (> 8 lines) keeping first 2 and last 1 import lines.
#[must_use]
pub fn elide_long_import_block(lines: &[String]) -> Vec<String> {
    let is_import = |l: &str| {
        let t = l.trim();
        t.starts_with("use ") || t.starts_with("import ") || t.starts_with("from ")
    };
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        if !is_import(&lines[i]) {
            out.push(lines[i].clone());
            i += 1;
            continue;
        }
        let start = i;
        while i < lines.len() && is_import(&lines[i]) {
            i += 1;
        }
        let span = i - start;
        if span > 8 {
            out.push(lines[start].clone());
            out.push(lines[start + 1].clone());
            out.push(format!("... [{} import lines omitted] ...", span - 3));
            out.push(lines[i - 1].clone());
        } else {
            out.extend_from_slice(&lines[start..i]);
        }
    }
    out
}

/// Fixed-capacity ring tracking previously delivered snippet hashes to detect cross-turn repeats.
#[derive(Clone, Debug)]
pub struct DeliveredSnippetRing {
    capacity: usize,
    hashes: VecDeque<u64>,
    hits: u64,
    total: u64,
}

impl DeliveredSnippetRing {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            hashes: VecDeque::with_capacity(cap),
            hits: 0,
            total: 0,
        }
    }

    /// Records `content` and returns `true` if an identical snippet was already delivered earlier.
    pub fn record_and_check_dup(&mut self, content: &str) -> bool {
        self.total = self.total.saturating_add(1);
        let h = snippet_exact_hash64(content);
        if self.hashes.contains(&h) {
            self.hits = self.hits.saturating_add(1);
            return true;
        }
        if remaining_ring_slots(self.capacity as u64, self.hashes.len() as u64) == 0 {
            self.hashes.pop_front();
        }
        self.hashes.push_back(h);
        false
    }

    #[must_use]
    pub fn reuse_ratio(&self) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        (self.hits as f64 / self.total as f64).clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_ne!(snippet_exact_hash64("fn a()"), snippet_exact_hash64("fn b()"));
        assert_eq!(clamp_hamming_threshold(64, 0, 16), 16);
        assert_eq!(remaining_ring_slots(128, 0), 128);

        let s1 = "pub fn compute_score(alpha: f64, beta: f64, gamma: f64) -> f64 { alpha + beta + gamma }";
        let s2 = "pub fn compute_score(alpha: f64, beta: f64, gamma: f64) -> f64 { alpha + beta + gamma + 1.0 }";
        assert!(is_near_duplicate_snippet(s1, s2, 12));

        let lic: Vec<String> = vec![
            "// Copyright 2026 Example".into(),
            "// Licensed under MIT".into(),
            "// Line 3".into(),
            "// Line 4".into(),
            "// Line 5".into(),
            "pub fn main() {}".into(),
            "fn a() {}".into(),
            "fn b() {}".into(),
        ];
        let elided = elide_license_header(&lic);
        assert!(elided[0].contains("5 license header lines omitted"));

        let mut imports: Vec<String> = (0..10).map(|i| format!("use crate::mod_{i};")).collect();
        imports.push("fn run() {}".into());
        let elided_imp = elide_long_import_block(&imports);
        assert_eq!(elided_imp.len(), 5);

        let mut ring = DeliveredSnippetRing::new(2);
        assert!(!ring.record_and_check_dup("snippet_a"));
        assert!(ring.record_and_check_dup("snippet_a"));
        assert!((ring.reuse_ratio() - 0.5).abs() < 1e-9);
    }
}
