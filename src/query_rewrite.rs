//! Pure-Rust query repair, glob normalization & ReDoS complexity guard kernels for `code-context`.
//!
//! Detects pathological nested-quantifier ReDoS patterns, estimates regex complexity cost,
//! repairs common LLM query/glob mistakes (wrapping quotes, Windows backslashes, bare `.ext`),
//! detects literal-eligible patterns and unbalanced brackets, and deduplicates path prefixes.
#![deny(clippy::all)]

use std::collections::BTreeSet;

#[inline]
#[must_use]
pub fn normalize_query_token_lower(raw: &str) -> String {
    raw.trim().to_lowercase()
}

#[inline]
#[must_use]
pub fn clamp_regex_complexity_budget(cost: u64, min_cost: u64, max_cost: u64) -> u64 {
    if min_cost <= max_cost {
        cost.clamp(min_cost, max_cost)
    } else {
        cost.clamp(max_cost, min_cost)
    }
}

#[inline]
#[must_use]
pub fn remaining_alternation_budget(max_branches: u64, used_branches: u64) -> u64 {
    max_branches.saturating_sub(used_branches)
}

/// Static linear-time detector for catastrophic nested quantifiers such as `(a+)+`, `(.*)*`, `(\w+)*`.
#[must_use]
pub fn has_redos_nested_quantifier(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut group_has_quant: Vec<bool> = Vec::new();
    let mut in_class = false;
    let mut escaped = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if in_class {
            if b == b']' {
                in_class = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'[' => in_class = true,
            b'(' => group_has_quant.push(false),
            b')' => {
                if let Some(inner_had_quant) = group_has_quant.pop() {
                    let next = bytes.get(i + 1).copied();
                    let outer_is_quant = matches!(next, Some(b'+' | b'*' | b'{'));
                    if inner_had_quant && outer_is_quant {
                        return true;
                    }
                    if let Some(parent) = group_has_quant.last_mut()
                        && (inner_had_quant || outer_is_quant)
                    {
                        *parent = true;
                    }
                }
            }
            b'+' | b'*' | b'{' => {
                if let Some(cur) = group_has_quant.last_mut() {
                    *cur = true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Estimates bounded regex compilation/matching complexity cost in `1..=10_000`.
#[must_use]
pub fn estimate_regex_complexity(pattern: &str) -> u64 {
    let mut cost = pattern.len() as u64;
    let mut escaped = false;
    for b in pattern.bytes() {
        if escaped {
            escaped = false;
            continue;
        }
        match b {
            b'\\' => escaped = true,
            b'|' => cost = cost.saturating_add(12),
            b'*' | b'+' => cost = cost.saturating_add(15),
            b'{' => cost = cost.saturating_add(20),
            b'[' => cost = cost.saturating_add(8),
            _ => {}
        }
    }
    if has_redos_nested_quantifier(pattern) {
        cost = cost.saturating_add(5_000);
    }
    clamp_regex_complexity_budget(cost, 1, 10_000)
}

/// Strips accidental balanced outer quotes or backticks (e.g. `` `foo` `` -> `foo`) when inner is non-empty.
#[must_use]
pub fn strip_wrapping_quotes(raw: &str) -> &str {
    let t = raw.trim();
    if t.len() >= 2 {
        let bytes = t.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if first == last && matches!(first, b'"' | b'\'' | b'`') {
            return &t[1..t.len() - 1];
        }
    }
    t
}

/// Normalizes Windows backslashes and leading `./` segments in path/glob inputs.
#[must_use]
pub fn normalize_glob_slashes(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_owned();
    }
    s
}

/// Rewrites bare extension queries like `.rs` or `.tsx` into valid wildcard globs (`*.rs`, `*.tsx`).
#[must_use]
pub fn rewrite_bare_ext_to_glob(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(ext) = trimmed.strip_prefix('.')
        && !ext.is_empty()
        && ext.len() <= 16
        && ext.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return format!("*.{ext}");
    }
    trimmed.to_owned()
}

/// Returns `true` if a pattern contains no unescaped regex metacharacters and can run on literal fast-path.
#[must_use]
pub fn is_literal_only_pattern(pattern: &str) -> bool {
    !pattern.bytes().any(|b| {
        matches!(
            b,
            b'.' | b'+' | b'*' | b'?' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'^' | b'$' | b'|' | b'\\'
        )
    })
}

/// Returns `true` when a literal pattern is too short (<3 bytes) to benefit from trigram posting lookup.
#[inline]
#[must_use]
pub fn should_bypass_trigram_short_literal(pattern: &str) -> bool {
    pattern.len() < 3
}

/// Counts top-level alternation (`|`) branches outside character classes and nested groups.
#[must_use]
pub fn count_top_level_alternations(pattern: &str) -> u64 {
    let mut branches = 1u64;
    let mut depth = 0usize;
    let mut in_class = false;
    let mut escaped = false;
    for b in pattern.bytes() {
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            continue;
        }
        if in_class {
            if b == b']' {
                in_class = false;
            }
            continue;
        }
        match b {
            b'[' => in_class = true,
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b'|' if depth == 0 => branches = branches.saturating_add(1),
            _ => {}
        }
    }
    branches
}

/// Checks whether regex parentheses and character-class brackets are balanced outside escapes.
#[must_use]
pub fn has_balanced_regex_delimiters(pattern: &str) -> bool {
    let mut parens = 0i32;
    let mut in_class = false;
    let mut escaped = false;
    for b in pattern.bytes() {
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            continue;
        }
        if in_class {
            if b == b']' {
                in_class = false;
            }
            continue;
        }
        match b {
            b'[' => in_class = true,
            b'(' => parens += 1,
            b')' => {
                parens -= 1;
                if parens < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    !in_class && parens == 0 && !escaped
}

/// Deduplicates and canonicalizes relative path prefixes.
#[must_use]
pub fn canonicalize_path_prefixes(paths: &[String]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for p in paths {
        let clean = normalize_glob_slashes(p);
        let trimmed = clean.trim_end_matches('/');
        if !trimmed.is_empty() {
            set.insert(trimmed.to_owned());
        }
    }
    set.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_eq!(normalize_query_token_lower("  *.RS  "), "*.rs");
        assert_eq!(clamp_regex_complexity_budget(0, 10, 1000), 10);
        assert_eq!(clamp_regex_complexity_budget(9999, 10, 1000), 1000);
        assert_eq!(remaining_alternation_budget(64, 16), 48);

        assert!(has_redos_nested_quantifier("(a+)+"));
        assert!(has_redos_nested_quantifier("([a-z]+)*"));
        assert!(!has_redos_nested_quantifier("fn\\s+[a-z_]+"));
        assert!(estimate_regex_complexity("(a+)+") >= 5_000);
        assert_eq!(strip_wrapping_quotes("`my_symbol`"), "my_symbol");
        assert_eq!(normalize_glob_slashes("./src\\probe\\mod.rs"), "src/probe/mod.rs");
        assert_eq!(rewrite_bare_ext_to_glob(".rs"), "*.rs");
        assert!(is_literal_only_pattern("hello_world"));
        assert!(!is_literal_only_pattern("foo|bar"));
        assert!(should_bypass_trigram_short_literal("fn"));
        assert_eq!(count_top_level_alternations("a|b|(c|d)|e"), 4);
        assert!(has_balanced_regex_delimiters("fn (a|b)[0-9]+"));
        assert!(!has_balanced_regex_delimiters("fn (a|b"));
        assert_eq!(
            canonicalize_path_prefixes(&["./src/".into(), "src\\".into(), "tests".into()]),
            vec!["src".to_string(), "tests".to_string()]
        );
    }
}
