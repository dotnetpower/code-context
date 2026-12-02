//! Pure-Rust symbol ranking, span merging & diversity scoring kernels for `code-context`.
//!
//! Provides deterministic tie-break hashing, overlapping/adjacent line-span merging,
//! symbol-definition vs comment/import priority scoring, Okapi BM25 & RRF scorers,
//! path-relevance weighting, whole-word identifier boundary matching, and per-file diversity caps.
#![deny(clippy::all)]

#[inline]
#[must_use]
pub fn ranking_tie_hash64(key: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in key.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[inline]
#[must_use]
pub fn clamp_relevance_score(score: f64, lo: f64, hi: f64) -> f64 {
    let (a, b) = (
        if lo.is_finite() { lo } else { 0.0 },
        if hi.is_finite() { hi } else { 1.0 },
    );
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    if score.is_finite() {
        score.clamp(lo, hi)
    } else {
        lo
    }
}

#[inline]
#[must_use]
pub fn remaining_match_budget(cap: u64, used: u64) -> u64 {
    cap.saturating_sub(used)
}

/// Normalizes and merges overlapping or adjacent 1-based `(start, end)` line spans
/// separated by at most `max_gap` lines to avoid redundant snippet headers and duplicate lines.
#[must_use]
pub fn merge_adjacent_line_spans(spans: &[(usize, usize)], max_gap: usize) -> Vec<(usize, usize)> {
    if spans.is_empty() {
        return Vec::new();
    }
    let mut normalized: Vec<(usize, usize)> = spans
        .iter()
        .filter_map(|&(s, e)| {
            if s == 0 && e == 0 {
                return None;
            }
            let lo = s.max(1).min(e.max(1));
            let hi = s.max(e).max(1);
            Some((lo, hi))
        })
        .collect();
    if normalized.is_empty() {
        return Vec::new();
    }
    normalized.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(normalized.len());
    let mut cur = normalized[0];
    for (s, e) in normalized.into_iter().skip(1) {
        if s <= cur.1.saturating_add(max_gap).saturating_add(1) {
            cur.1 = cur.1.max(e);
        } else {
            merged.push(cur);
            cur = (s, e);
        }
    }
    merged.push(cur);
    merged
}

/// Scores a matched source line by symbol definition likelihood (higher = definition, lower = comment/import).
#[must_use]
pub fn score_definition_line(line: &str) -> f64 {
    let t = line.trim();
    if t.is_empty() {
        return 0.0;
    }
    if t.starts_with("//") || t.starts_with('#') || t.starts_with("/*") || t.starts_with('*') {
        return 10.0;
    }
    if t.starts_with("use ") || t.starts_with("import ") || t.starts_with("from ") {
        return 20.0;
    }
    let is_def = t.starts_with("pub fn ")
        || t.starts_with("pub(crate) fn ")
        || t.starts_with("pub async fn ")
        || t.starts_with("async fn ")
        || t.starts_with("fn ")
        || t.starts_with("pub struct ")
        || t.starts_with("struct ")
        || t.starts_with("pub enum ")
        || t.starts_with("enum ")
        || t.starts_with("pub trait ")
        || t.starts_with("trait ")
        || t.starts_with("impl ")
        || t.starts_with("impl<")
        || t.starts_with("export function ")
        || t.starts_with("export async function ")
        || t.starts_with("export class ")
        || t.starts_with("export interface ")
        || t.starts_with("export type ")
        || t.starts_with("function ")
        || t.starts_with("class ")
        || t.starts_with("def ")
        || t.starts_with("async def ")
        || t.starts_with("func ");
    if is_def {
        clamp_relevance_score(95.0, 0.0, 100.0)
    } else {
        clamp_relevance_score(50.0, 0.0, 100.0)
    }
}

/// Computes NaN-safe Okapi BM25 single-term contribution (`k1=1.2, b=0.75`).
#[inline]
#[must_use]
pub fn bm25_term_score(tf: f64, doc_len: f64, avg_doc_len: f64, df: u64, total_docs: u64) -> f64 {
    if !tf.is_finite() || tf <= 0.0 || !doc_len.is_finite() || !avg_doc_len.is_finite() || avg_doc_len <= 0.0 || total_docs == 0 {
        return 0.0;
    }
    let n = total_docs as f64;
    let d = df.min(total_docs) as f64;
    let idf = (((n - d + 0.5) / (d + 0.5)) + 1.0).ln().max(0.0);
    let k1 = 1.2_f64;
    let b = 0.75_f64;
    let denom = tf + k1 * (1.0 - b + b * (doc_len.max(0.0) / avg_doc_len));
    if denom <= 0.0 {
        return 0.0;
    }
    clamp_relevance_score(idf * (tf * (k1 + 1.0)) / denom, 0.0, 1_000.0)
}

/// Reciprocal Rank Fusion contribution (`1.0 / (k + rank)`), 1-based rank.
#[inline]
#[must_use]
pub fn rrf_rank_score(rank_1based: usize, k: f64) -> f64 {
    let safe_k = if k.is_finite() && k > 0.0 { k } else { 60.0 };
    let r = rank_1based.max(1) as f64;
    clamp_relevance_score(1.0 / (safe_k + r), 0.0, 1.0)
}

/// Path relevance multiplier demoting tests, fixtures, generated outputs, and docs relative to core source.
#[must_use]
pub fn path_relevance_weight(path: &str) -> f64 {
    let lower = path.to_ascii_lowercase();
    if lower.contains("/fixtures/")
        || lower.starts_with("fixtures/")
        || lower.contains("/testdata/")
        || lower.contains("__generated__")
    {
        return 0.45;
    }
    if lower.contains("/tests/")
        || lower.starts_with("tests/")
        || lower.contains(".test.")
        || lower.contains(".spec.")
        || lower.ends_with("_test.rs")
        || lower.ends_with("_test.go")
    {
        return 0.7;
    }
    if lower.starts_with("src/") || lower.contains("/src/") {
        return 1.15;
    }
    1.0
}

#[inline]
#[must_use]
fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Zero-allocation check whether `needle` occurs at an ASCII identifier boundary inside `haystack`.
#[must_use]
pub fn has_whole_word_match(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    for pos in memchr::memmem::find_iter(hb, nb) {
        let left_ok = pos == 0 || !is_ident_byte(hb[pos - 1]);
        let right_idx = pos + nb.len();
        let right_ok = right_idx == hb.len() || !is_ident_byte(hb[right_idx]);
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

/// Estimates non-whitespace information density of snippet lines in `0.0..=1.0`.
#[must_use]
pub fn snippet_token_density(lines: &[String]) -> f64 {
    let mut total_bytes = 0usize;
    let mut non_ws_bytes = 0usize;
    for line in lines {
        total_bytes = total_bytes.saturating_add(line.len());
        non_ws_bytes = non_ws_bytes.saturating_add(
            line.bytes().filter(|b| !b.is_ascii_whitespace()).count(),
        );
    }
    if total_bytes == 0 {
        return 0.0;
    }
    clamp_relevance_score(non_ws_bytes as f64 / total_bytes as f64, 0.0, 1.0)
}

/// Selects up to `cap` indices from scored candidates prioritizing highest score while preserving
/// at least the first and last match anchor when `cap >= 3`.
#[must_use]
pub fn select_diverse_match_indices(scores: &[f64], cap: usize) -> Vec<usize> {
    if cap == 0 || scores.is_empty() {
        return Vec::new();
    }
    if scores.len() <= cap {
        return (0..scores.len()).collect();
    }
    let mut chosen = Vec::with_capacity(cap);
    if cap >= 3 {
        chosen.push(0);
        chosen.push(scores.len() - 1);
    }
    let mut ranked: Vec<(usize, f64)> = scores
        .iter()
        .enumerate()
        .filter(|(idx, _)| !chosen.contains(idx))
        .map(|(idx, &s)| (idx, clamp_relevance_score(s, 0.0, 1_000.0)))
        .collect();
    ranked.sort_unstable_by(|a, b| {
        b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0))
    });
    for (idx, _) in ranked {
        if remaining_match_budget(cap as u64, chosen.len() as u64) == 0 {
            break;
        }
        chosen.push(idx);
    }
    chosen.sort_unstable();
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_ne!(ranking_tie_hash64("a"), ranking_tie_hash64("b"));
        assert_eq!(clamp_relevance_score(f64::NAN, 0.0, 100.0), 0.0);
        assert_eq!(clamp_relevance_score(250.0, 0.0, 100.0), 100.0);
        assert_eq!(remaining_match_budget(6, 2), 4);
        assert_eq!(remaining_match_budget(6, 9), 0);

        assert_eq!(
            merge_adjacent_line_spans(&[(10, 15), (16, 20), (30, 32), (12, 14)], 1),
            vec![(10, 20), (30, 32)]
        );
        assert!(score_definition_line("pub fn run() {}") > score_definition_line("// pub fn run()"));
        assert!(bm25_term_score(3.0, 100.0, 100.0, 5, 1000) > bm25_term_score(1.0, 100.0, 100.0, 500, 1000));
        assert!(rrf_rank_score(1, 60.0) > rrf_rank_score(5, 60.0));
        assert!(path_relevance_weight("src/main.rs") > path_relevance_weight("tests/main_test.rs"));
        assert!(has_whole_word_match("let foo = bar(foo);", "foo"));
        assert!(!has_whole_word_match("let foobar = 1;", "foo"));
        assert_eq!(select_diverse_match_indices(&[10.0, 95.0, 20.0, 90.0, 15.0], 3), vec![0, 1, 4]);
    }
}
