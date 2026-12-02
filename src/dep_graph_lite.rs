//! Pure-Rust lightweight multi-language dependency graph, cycle & blast-radius kernels for `code-context`.
//!
//! Extracts local Rust/TS/JS/Python imports without full AST parsing, resolves relative paths,
//! detects directed dependency cycles via iterative DFS, computes hop-bounded BFS blast radii,
//! scores reverse-importer hub centrality, and recommends related test files.
#![deny(clippy::all)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[inline]
#[must_use]
pub fn clamp_blast_hops(hops: u64, min_hops: u64, max_hops: u64) -> u64 {
    if min_hops <= max_hops {
        hops.clamp(min_hops, max_hops)
    } else {
        hops.clamp(max_hops, min_hops)
    }
}

#[inline]
#[must_use]
pub fn remaining_graph_nodes(max_nodes: u64, visited: u64) -> u64 {
    max_nodes.saturating_sub(visited)
}

#[inline]
#[must_use]
pub fn dep_node_hash64(node_path: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in node_path.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Extracts local module specifiers from Rust (`crate::...`, `mod ...`), TS/JS (`from './...'`, `require('./...')`),
/// and Python (`from .foo import ...`) source text without an external parser.
#[must_use]
pub fn extract_local_imports(source: &str, ext: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    match ext {
        "rs" => {
            for line in source.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("use crate::") {
                    if let Some(seg) = rest.split([':', ';', '{', ' ']).next()
                        && !seg.is_empty()
                    {
                        out.insert(format!("crate::{seg}"));
                    }
                } else if let Some(rest) = t.strip_prefix("mod ").or_else(|| t.strip_prefix("pub mod "))
                    && let Some(seg) = rest.split([';', '{', ' ']).next()
                    && !seg.is_empty()
                {
                    out.insert(format!("mod::{seg}"));
                }
            }
        }
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
            for line in source.lines() {
                let t = line.trim();
                for marker in ["from '", "from \"", "require('", "require(\""] {
                    if let Some(idx) = t.find(marker) {
                        let quote = marker.as_bytes()[marker.len() - 1] as char;
                        let after = &t[idx + marker.len()..];
                        if let Some(end) = after.find(quote) {
                            let spec = &after[..end];
                            if spec.starts_with("./") || spec.starts_with("../") {
                                out.insert(spec.to_owned());
                            }
                        }
                    }
                }
            }
        }
        "py" => {
            for line in source.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("from .")
                    && let Some(mod_part) = rest.split_whitespace().next()
                {
                    out.insert(format!(".{mod_part}"));
                }
            }
        }
        _ => {}
    }
    out.into_iter().collect()
}

/// Resolves a relative POSIX specifier (`./b`, `../shared/c`) against a workspace-relative `base_file`.
#[must_use]
pub fn resolve_relative_specifier(base_file: &str, spec: &str) -> Option<String> {
    if !spec.starts_with("./") && !spec.starts_with("../") {
        return None;
    }
    let mut parts: Vec<&str> = base_file.split('/').collect();
    if !parts.is_empty() {
        parts.pop(); // drop filename
    }
    for seg in spec.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Detects whether a directed adjacency list contains any cycle using iterative 3-color DFS.
#[must_use]
pub fn has_dependency_cycle(edges: &BTreeMap<String, Vec<String>>) -> bool {
    // 0 = unvisited, 1 = visiting, 2 = done
    let mut state: BTreeMap<&str, u8> = BTreeMap::new();
    for start in edges.keys() {
        if state.get(start.as_str()).copied().unwrap_or(0) != 0 {
            continue;
        }
        let mut stack: Vec<(&str, usize)> = vec![(start.as_str(), 0)];
        state.insert(start.as_str(), 1);
        while let Some((node, idx)) = stack.pop() {
            let neighbors = edges.get(node).map(Vec::as_slice).unwrap_or(&[]);
            if idx < neighbors.len() {
                stack.push((node, idx + 1));
                let next = neighbors[idx].as_str();
                match state.get(next).copied().unwrap_or(0) {
                    1 => return true,
                    0 => {
                        state.insert(next, 1);
                        stack.push((next, 0));
                    }
                    _ => {}
                }
            } else {
                state.insert(node, 2);
            }
        }
    }
    false
}

/// Computes bounded BFS blast radius (`1..=3` hops, `<= max_nodes`) along reverse-dependency edges.
#[must_use]
pub fn bounded_blast_radius(
    reverse_edges: &BTreeMap<String, Vec<String>>,
    changed_files: &[&str],
    max_hops: u64,
    max_nodes: usize,
) -> Vec<String> {
    let hops = clamp_blast_hops(max_hops, 1, 3);
    let node_cap = max_nodes.max(1) as u64;
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<(String, u64)> = VecDeque::new();
    for &f in changed_files {
        if visited.insert(f.to_owned()) {
            queue.push_back((f.to_owned(), 0));
        }
    }
    let mut impacted: Vec<String> = Vec::new();
    while let Some((cur, depth)) = queue.pop_front() {
        if depth >= hops || remaining_graph_nodes(node_cap, impacted.len() as u64) == 0 {
            continue;
        }
        if let Some(importers) = reverse_edges.get(&cur) {
            for imp in importers {
                if remaining_graph_nodes(node_cap, impacted.len() as u64) == 0 {
                    break;
                }
                if visited.insert(imp.clone()) {
                    impacted.push(imp.clone());
                    queue.push_back((imp.clone(), depth + 1));
                }
            }
        }
    }
    impacted.sort_unstable();
    impacted
}

/// Ranks top `limit` hub files by reverse-importer in-degree count.
#[must_use]
pub fn top_hub_files(reverse_edges: &BTreeMap<String, Vec<String>>, limit: usize) -> Vec<(String, usize)> {
    let mut ranked: Vec<(String, usize)> = reverse_edges
        .iter()
        .map(|(k, v)| (k.clone(), v.len()))
        .collect();
    ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(limit);
    ranked
}

/// Recommends candidate test file paths matching the stem of a modified source file.
#[must_use]
pub fn related_test_candidates<'a>(source_file: &str, all_files: &[&'a str]) -> Vec<&'a str> {
    let file_name = source_file.rsplit('/').next().unwrap_or(source_file);
    let stem = file_name.split('.').next().unwrap_or("");
    if stem.len() < 2 {
        return Vec::new();
    }
    let stem_lower = stem.to_ascii_lowercase();
    let mut hits: Vec<&'a str> = all_files
        .iter()
        .copied()
        .filter(|&p| {
            let pl = p.to_ascii_lowercase();
            let is_test = pl.starts_with("tests/")
                || pl.contains("/tests/")
                || pl.contains("/test/")
                || pl.contains(".test.")
                || pl.contains(".spec.")
                || pl.ends_with("_test.rs")
                || pl.ends_with("_test.go");
            is_test && pl.contains(&stem_lower)
        })
        .collect();
    hits.sort_unstable();
    hits.dedup();
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_eq!(clamp_blast_hops(0, 1, 3), 1);
        assert_eq!(clamp_blast_hops(10, 1, 3), 3);
        assert_eq!(remaining_graph_nodes(500, 0), 500);
        assert_eq!(remaining_graph_nodes(500, 200), 300);
        assert_ne!(dep_node_hash64("src/a.rs"), dep_node_hash64("src/b.rs"));

        let rs_imps = extract_local_imports("use crate::policy::MemoryPolicy;\npub mod query;\n", "rs");
        assert_eq!(rs_imps, vec!["crate::policy", "mod::query"]);
        let ts_imps = extract_local_imports("import { x } from './util';\nimport React from 'react';", "ts");
        assert_eq!(ts_imps, vec!["./util"]);
        assert_eq!(resolve_relative_specifier("src/sub/a.ts", "../shared/b"), Some("src/shared/b".to_string()));

        let mut cyc = BTreeMap::new();
        cyc.insert("a".into(), vec!["b".into()]);
        cyc.insert("b".into(), vec!["a".into()]);
        assert!(has_dependency_cycle(&cyc));

        let mut rev = BTreeMap::new();
        rev.insert("a.rs".into(), vec!["b.rs".into()]);
        rev.insert("b.rs".into(), vec!["c.rs".into()]);
        assert_eq!(bounded_blast_radius(&rev, &["a.rs"], 2, 16), vec!["b.rs", "c.rs"]);
        assert_eq!(
            related_test_candidates("src/planner.rs", &["tests/planner.rs", "src/planner.rs", "tests/other.rs"]),
            vec!["tests/planner.rs"]
        );
    }
}
