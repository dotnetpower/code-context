//! Pure-Rust token compression, deduplication & cost-efficiency kernels for `code-context`.
//!
//! Provides FNV-1a 64-bit payload fingerprinting, consecutive duplicate log folding (`xN`),
//! sorted line-number range compression, directory prefix factoring, common-indent analysis,
//! sparse JSON pruning, fenced-code-safe blank-line collapsing, stack-trace frame folding,
//! UTF-8 token-budget truncation, boilerplate HTML comment stripping, and NaN-safe cost math.
#![deny(clippy::all)]

use serde_json::Value;
use std::collections::HashSet;

#[inline]
#[must_use]
pub fn payload_fnv1a64(text: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in text.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[inline]
#[must_use]
pub fn clamp_finite_ratio(value: f64, lo: f64, hi: f64) -> f64 {
    let (a, b) = (
        if lo.is_finite() { lo } else { 0.0 },
        if hi.is_finite() { hi } else { 1.0 },
    );
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    if value.is_finite() {
        value.clamp(lo, hi)
    } else {
        lo
    }
}

#[inline]
#[must_use]
pub fn saved_tokens_delta(raw_tokens: u64, compressed_tokens: u64) -> u64 {
    raw_tokens.saturating_sub(compressed_tokens)
}

/// Collapses runs of identical consecutive log lines into a single line annotated with `[xN]`.
#[must_use]
pub fn collapse_consecutive_duplicate_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev: Option<&str> = None;
    let mut run_count = 0usize;
    let flush = |out: &mut String, line: &str, count: usize| {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
        if count > 1 {
            out.push_str(&format!("  [x{count}]"));
        }
    };
    for line in input.split('\n') {
        if prev == Some(line) && !line.trim().is_empty() {
            run_count += 1;
        } else {
            if let Some(p) = prev {
                flush(&mut out, p, run_count);
            }
            prev = Some(line);
            run_count = 1;
        }
    }
    if let Some(p) = prev {
        flush(&mut out, p, run_count);
    }
    out
}

/// Compresses sorted positive line numbers into compact ranges (e.g. `[1,2,3,7,8,12]` -> `"1-3,7-8,12"`).
#[must_use]
pub fn compress_sorted_line_numbers(lines: &[usize]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(lines.len() * 3);
    let mut i = 0usize;
    while i < lines.len() {
        let start = lines[i];
        let mut end = start;
        while i + 1 < lines.len() && (lines[i + 1] == end || lines[i + 1] == end + 1) {
            end = lines[i + 1];
            i += 1;
        }
        if !out.is_empty() {
            out.push(',');
        }
        if end > start {
            out.push_str(&format!("{start}-{end}"));
        } else {
            out.push_str(&start.to_string());
        }
        i += 1;
    }
    out
}

/// Computes the longest common `/` directory prefix across 2+ paths for token-saving factoring.
#[must_use]
pub fn common_dir_prefix<'a>(paths: &[&'a str]) -> &'a str {
    if paths.len() < 2 {
        return "";
    }
    let first = paths[0];
    let mut prefix_len = first.rfind('/').map_or(0, |i| i + 1);
    if prefix_len == 0 {
        return "";
    }
    for &p in &paths[1..] {
        let candidate = &first[..prefix_len];
        if p.starts_with(candidate) {
            continue;
        }
        let common_bytes = candidate
            .bytes()
            .zip(p.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        prefix_len = first[..common_bytes].rfind('/').map_or(0, |i| i + 1);
        if prefix_len == 0 {
            return "";
        }
    }
    &first[..prefix_len]
}

/// Measures common leading space indentation across non-empty snippet lines and estimates saved chars.
#[must_use]
pub fn measure_common_indent(lines: &[String]) -> (usize, usize) {
    let mut min_indent = usize::MAX;
    let mut non_empty = 0usize;
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        non_empty += 1;
        let spaces = line.bytes().take_while(|&b| b == b' ').count();
        min_indent = min_indent.min(spaces);
        if min_indent == 0 {
            return (0, 0);
        }
    }
    if non_empty == 0 || min_indent == usize::MAX {
        (0, 0)
    } else {
        (min_indent, min_indent.saturating_mul(non_empty))
    }
}

/// Recursively strips null, empty-array, and empty-object optional fields from a JSON sample
/// to maximize inline token density.
pub fn prune_sparse_json_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for v in map.values_mut() {
                prune_sparse_json_fields(v);
            }
            map.retain(|_, v| {
                !matches!(v, Value::Null)
                    && !matches!(v, Value::Array(a) if a.is_empty())
                    && !matches!(v, Value::Object(o) if o.is_empty())
            });
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                prune_sparse_json_fields(item);
            }
        }
        _ => {}
    }
}

/// Collapses runs of >1 consecutive blank lines into a single blank line while preserving fenced code blocks.
#[must_use]
pub fn collapse_excess_blank_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_fence = false;
    let mut blank_run = 0usize;
    let mut first = true;
    for line in input.split('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
        }
        if !in_fence && trimmed.is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        if !first {
            out.push('\n');
        }
        first = false;
        out.push_str(line);
    }
    out
}

/// Folds long repetitive stack-trace blocks (`at ...` / `  File "..."`) beyond `keep_head + keep_tail`.
#[must_use]
pub fn fold_repetitive_stack_frames(input: &str, keep_head: usize, keep_tail: usize) -> String {
    let lines: Vec<&str> = input.split('\n').collect();
    let is_frame = |l: &str| {
        let t = l.trim_start();
        t.starts_with("at ") || t.starts_with("File \"") || (t.starts_with('#') && t.contains("0x"))
    };
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let push_line = |buf: &mut String, s: &str| {
        if !buf.is_empty() {
            buf.push('\n');
        }
        buf.push_str(s);
    };
    while i < lines.len() {
        if !is_frame(lines[i]) {
            push_line(&mut out, lines[i]);
            i += 1;
            continue;
        }
        let start = i;
        while i < lines.len() && is_frame(lines[i]) {
            i += 1;
        }
        let span = i - start;
        if span > keep_head.saturating_add(keep_tail).saturating_add(2) {
            for &l in &lines[start..start + keep_head] {
                push_line(&mut out, l);
            }
            let omitted = span - keep_head - keep_tail;
            push_line(&mut out, &format!("  ... [{omitted} stack frames omitted] ..."));
            for &l in &lines[i - keep_tail..i] {
                push_line(&mut out, l);
            }
        } else {
            for &l in &lines[start..i] {
                push_line(&mut out, l);
            }
        }
    }
    out
}

/// Truncates `text` safely on a UTF-8 character boundary to at most `max_bytes`.
#[must_use]
pub fn truncate_utf8_to_budget(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    const ELLIPSIS: &str = "...";
    if max_bytes <= ELLIPSIS.len() {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_owned();
    }
    let mut end = max_bytes - ELLIPSIS.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ELLIPSIS}", &text[..end])
}

/// Strips single-line and multi-line HTML comments (`<!-- ... -->`) outside fenced code blocks.
#[must_use]
pub fn strip_html_comments_outside_fences(input: &str) -> String {
    if !input.contains("<!--") {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut in_fence = false;
    let mut in_comment = false;
    let mut first = true;
    for line in input.split('\n') {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            if !first {
                out.push('\n');
            }
            first = false;
            out.push_str(line);
            continue;
        }
        if in_fence {
            if !first {
                out.push('\n');
            }
            first = false;
            out.push_str(line);
            continue;
        }
        let mut rest = line;
        let mut clean = String::new();
        while !rest.is_empty() {
            if in_comment {
                if let Some(end_idx) = rest.find("-->") {
                    in_comment = false;
                    rest = &rest[end_idx + 3..];
                } else {
                    rest = "";
                }
            } else if let Some(start_idx) = rest.find("<!--") {
                clean.push_str(&rest[..start_idx]);
                in_comment = true;
                rest = &rest[start_idx + 4..];
            } else {
                clean.push_str(rest);
                rest = "";
            }
        }
        if !in_comment || !clean.trim().is_empty() {
            if !first {
                out.push('\n');
            }
            first = false;
            out.push_str(&clean);
        }
    }
    out
}

/// Computes NaN-safe savings ratio in `0.0..=1.0`.
#[inline]
#[must_use]
pub fn savings_ratio(raw_tokens: u64, compressed_tokens: u64) -> f64 {
    if raw_tokens == 0 {
        return 0.0;
    }
    let saved = saved_tokens_delta(raw_tokens, compressed_tokens);
    clamp_finite_ratio(saved as f64 / raw_tokens as f64, 0.0, 1.0)
}

/// Scores cache hit efficiency in `0.0..=1.0` with NaN/zero-division protection.
#[inline]
#[must_use]
pub fn cache_hit_efficiency(cache_read_tokens: u64, total_input_tokens: u64) -> f64 {
    if total_input_tokens == 0 {
        return 0.0;
    }
    clamp_finite_ratio(cache_read_tokens as f64 / total_input_tokens as f64, 0.0, 1.0)
}

/// Measures unique-line information density ratio in `0.0..=1.0`.
#[must_use]
pub fn unique_line_density(text: &str) -> f64 {
    let mut total = 0usize;
    let mut seen: HashSet<u64> = HashSet::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        total += 1;
        seen.insert(payload_fnv1a64(t));
    }
    if total == 0 {
        return 1.0;
    }
    clamp_finite_ratio(seen.len() as f64 / total as f64, 0.0, 1.0)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TokenDeltaReceipt {
    pub raw_tokens: u64,
    pub compressed_tokens: u64,
    pub saved_tokens: u64,
    pub savings_pct: f64,
    pub payload_fingerprint: u64,
}

#[must_use]
pub fn build_token_delta_receipt(raw_tokens: u64, compressed_tokens: u64, payload: &str) -> TokenDeltaReceipt {
    let saved_tokens = saved_tokens_delta(raw_tokens, compressed_tokens);
    let savings_pct = (savings_ratio(raw_tokens, compressed_tokens) * 1000.0).round() / 10.0;
    TokenDeltaReceipt {
        raw_tokens,
        compressed_tokens,
        saved_tokens,
        savings_pct,
        payload_fingerprint: payload_fnv1a64(payload),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_module_invariants() {
        assert_ne!(payload_fnv1a64("a"), payload_fnv1a64("b"));
        assert!(payload_fnv1a64("hello") != payload_fnv1a64("world") && payload_fnv1a64("hello") == payload_fnv1a64("hello"));
        assert_eq!(clamp_finite_ratio(f64::NAN, 0.0, 1.0), 0.0);
        assert_eq!(clamp_finite_ratio(2.5, 0.0, 1.0), 1.0);
        assert_eq!(saved_tokens_delta(1000, 600), 400);
        assert_eq!(saved_tokens_delta(100, 500), 0);

        assert_eq!(
            collapse_consecutive_duplicate_lines("err\nerr\nerr\nok"),
            "err  [x3]\nok"
        );
        assert_eq!(compress_sorted_line_numbers(&[1, 2, 3, 7, 8, 12]), "1-3,7-8,12");
        assert_eq!(
            common_dir_prefix(&["src/probe/a.rs", "src/probe/b.rs", "src/probe/sub/c.rs"]),
            "src/probe/"
        );
        assert_eq!(
            measure_common_indent(&["    fn a()".into(), "      x".into(), "".into()]),
            (4, 8)
        );
        let mut v = json!({"a": 1, "b": null, "c": [], "d": {}, "nested": {"x": null, "y": "ok"}});
        prune_sparse_json_fields(&mut v);
        assert_eq!(v, json!({"a": 1, "nested": {"y": "ok"}}));
        assert_eq!(collapse_excess_blank_lines("a\n\n\n\nb"), "a\n\nb");
        assert_eq!(truncate_utf8_to_budget("한글테스트", 9), "한글...");
        assert_eq!(strip_html_comments_outside_fences("hi<!-- note -->!"), "hi!");
        let rec = build_token_delta_receipt(1000, 600, "compact");
        assert_eq!(rec.saved_tokens, 400);
        assert!((rec.savings_pct - 40.0).abs() < 1e-6);
    }
}
