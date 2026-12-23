//! Keeps MCP tool responses inside the host's inline output budget.
//!
//! Hosts offload tool output above ~8 KiB to a temporary file, which costs an extra
//! read turn. Trimming tails server-side with an explicit continuation hint avoids that.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// Matches the Native formatter budget (`MAX_INLINE_CHARS`), safely below 8 KiB.
pub const INLINE_BUDGET: usize = 7_400;

/// Reserves 1 byte (`INLINE_BUDGET - 1`) so MCP can append a trailing newline before `CCTX_TRACE`.
pub const TARGET_BUDGET: usize = INLINE_BUDGET - 1;

/// Upper bound for large-context MCP clients (e.g. Antigravity) that explicitly request a wider inline budget.
pub const MAX_CLIENT_INLINE_BUDGET: usize = 24_576;

/// Default JSON inline budget for Antigravity sessions (`12,800 B` raw JSON):
/// `antigravity-plugin/scripts/format.mjs` compacts JSON into plain text (-20..35% smaller)
/// and enforces a hard `9,600 B` wire ceiling safely below Antigravity's `10,240 B` offload wall,
/// preventing premature JSON truncation while keeping host offloads at zero.
pub const ANTIGRAVITY_INLINE_BUDGET: usize = 12_800;

const NOTICE: &str = "inline budget (<8KiB): tail omitted; narrow paths/glob/limit or use next_ranges.";

/// Zero-allocation byte counter implementing `fmt::Write` for float formatting lengths.
struct LenWriter(usize);
impl std::fmt::Write for LenWriter {
    #[inline]
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0 += s.len();
        Ok(())
    }
}

/// Exact UTF-8 JSON-encoded byte length of `s` (including enclosing quotes and escapes) without allocating.
#[inline]
fn json_string_len(s: &str) -> usize {
    let mut len = s.len() + 2;
    for &b in s.as_bytes() {
        match b {
            b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => len += 1,
            0x00..=0x1f => len += 5, // \u00XX
            _ => {}
        }
    }
    len
}

/// Exact JSON-encoded byte length of a `serde_json::Value` without heap allocation.
pub(crate) fn json_value_len(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                if u == 0 {
                    1
                } else {
                    (u.ilog10() as usize) + 1
                }
            } else if let Some(i) = n.as_i64() {
                let abs = i.unsigned_abs();
                let digits = if abs == 0 { 1 } else { (abs.ilog10() as usize) + 1 };
                digits + usize::from(i < 0)
            } else {
                let mut w = LenWriter(0);
                let _ = write!(&mut w, "{n}");
                w.0
            }
        }
        Value::String(s) => json_string_len(s),
        Value::Array(items) => {
            if items.is_empty() {
                2
            } else {
                2 + (items.len() - 1) + items.iter().map(json_value_len).sum::<usize>()
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                2
            } else {
                2 + (map.len() - 1)
                    + map
                        .iter()
                        .map(|(k, v)| json_string_len(k) + 1 + json_value_len(v))
                        .sum::<usize>()
            }
        }
    }
}

#[inline]
fn item_cost(item: &Value) -> usize {
    json_value_len(item) + 1
}

/// Drops tail items of `items` until `excess` bytes are removed; keeps at least one item.
/// Returns `(dropped_in_original_order, bytes_removed)`.
fn trim_tail(items: &mut Vec<Value>, excess: usize) -> (Vec<Value>, usize) {
    let mut dropped = Vec::new();
    let mut removed = 0usize;
    while removed < excess && items.len() > 1 {
        let Some(item) = items.pop() else {
            break;
        };
        removed += item_cost(&item);
        dropped.push(item);
    }
    dropped.reverse();
    (dropped, removed)
}

fn trim_matches(data: &mut Value, pointer: &str, excess: usize) -> usize {
    let Some(items) = data.pointer_mut(pointer).and_then(Value::as_array_mut) else {
        return excess;
    };
    let (dropped, removed) = trim_tail(items, excess);
    if !dropped.is_empty() {
        let top_dirs = if pointer == "/paths" {
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            for item in &dropped {
                if let Some(path) = item.as_str() {
                    let dir = path.split('/').next().unwrap_or(path);
                    *counts.entry(dir).or_default() += 1;
                }
            }
            let mut ranked: Vec<(&str, usize)> = counts.into_iter().collect();
            ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            ranked.truncate(5);
            let entries: Vec<Value> = ranked
                .into_iter()
                .map(|(dir, count)| json!({"dir": dir, "omitted": count}))
                .collect();
            (!entries.is_empty()).then_some(Value::Array(entries))
        } else {
            None
        };
        let parent = pointer.rsplit_once('/').map_or("", |(parent, _)| parent);
        if let Some(object) = data.pointer_mut(parent).and_then(Value::as_object_mut) {
            let prev_omitted = object
                .get("omitted")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            object.insert("truncated".into(), json!(true));
            object.insert("omitted".into(), json!(prev_omitted + dropped.len()));
            if let Some(dirs) = top_dirs {
                object.entry("top_dirs").or_insert(dirs);
            }
        }
    }
    excess.saturating_sub(removed)
}

/// Truncates a string to at most `max_bytes` on a UTF-8 char boundary.
#[inline]
fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Moves overflowing snippets (and surplus lines of a lone snippet) into `next_ranges`.
fn trim_snippets(data: &mut Value, excess: usize) -> usize {
    let Some(items) = data.get_mut("snippets").and_then(Value::as_array_mut) else {
        return excess;
    };
    let (mut dropped, mut removed) = trim_tail(items, excess);
    if removed < excess
        && let Some(last) = items.last_mut()
    {
        let original_end = last.get("end").and_then(Value::as_u64);
        let start = last.get("start").and_then(Value::as_u64).unwrap_or(1);
        let mut popped = 0u64;
        if let Some(lines) = last.get_mut("lines").and_then(Value::as_array_mut) {
            let mut need = excess - removed;
            while need > 0 && lines.len() > 1 {
                // Never pop an interior elision or run-collapse marker; stop tail trimming before it so line numbers stay exact.
                if lines
                    .last()
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.starts_with("... [") || (s.ends_with(']') && s.contains("  [x")))
                {
                    break;
                }
                let Some(line) = lines.pop() else {
                    break;
                };
                let cost = line.as_str().map_or(2, |s| json_string_len(s) + 1);
                need = need.saturating_sub(cost);
                removed += cost;
                popped += 1;
            }
            // If a lone/remaining minified line still overflows <8KiB, truncate it safely in-place.
            if need > 0 {
                const SUFFIX: &str = "... [line truncated to stay inline (<8KiB)]";
                for entry in lines.iter_mut().rev() {
                    if need == 0 {
                        break;
                    }
                    if let Some(raw) = entry.as_str()
                        && !raw.starts_with("... [")
                        && raw.len() > SUFFIX.len() + 128
                    {
                        let old_cost = json_string_len(raw);
                        let target_raw = raw
                            .len()
                            .saturating_sub(need + SUFFIX.len() + 32)
                            .max(128);
                        let cut = floor_char_boundary(raw, target_raw);
                        let truncated = format!("{}{SUFFIX}", &raw[..cut]);
                        let new_cost = json_string_len(&truncated);
                        if new_cost < old_cost {
                            let saved = old_cost - new_cost;
                            *entry = Value::String(truncated);
                            need = need.saturating_sub(saved);
                            removed += saved;
                        }
                    }
                }
            }
        }
        if popped > 0
            && let Some(orig_end) = original_end
            && orig_end >= start + popped
        {
            let kept_end = orig_end - popped;
            last["end"] = json!(kept_end);
            if let Some(path) = last.get("path").cloned() {
                dropped.push(json!({"path": path, "start": kept_end + 1, "end": orig_end}));
            }
        }
    }
    let next: Vec<Value> = dropped
        .iter()
        .filter_map(|s| Some(json!({"path": s.get("path")?, "start": s.get("start")?, "end": s.get("end")?})))
        .collect();
    if !next.is_empty()
        && let Some(object) = data.as_object_mut()
    {
        let mut merged = next;
        if let Some(existing) = object.get("next_ranges").and_then(Value::as_array) {
            for item in existing {
                if let (Some(last), Some(cur_path), Some(cur_start), Some(cur_end)) = (
                    merged.last_mut(),
                    item.get("path").and_then(Value::as_str),
                    item.get("start").and_then(Value::as_u64),
                    item.get("end").and_then(Value::as_u64),
                ) && last.get("path").and_then(Value::as_str) == Some(cur_path)
                    && last.get("end").and_then(Value::as_u64) == Some(cur_start.saturating_sub(1))
                {
                    last["end"] = json!(cur_end);
                } else {
                    merged.push(item.clone());
                }
            }
        }
        object.insert("next_ranges".into(), Value::Array(merged));
        object.insert("complete".into(), json!(false));
        object.insert("truncated".into(), json!(true));
    }
    excess.saturating_sub(removed)
}

/// MCP responses are bare objects (`code_files`/`code_grep`/`code_context`/paged reads) or,
/// for a plain `code_read`, a bare array of snippets. Arrays become the documented paged
/// shape so the continuation can be reported.
fn paged_from_snippets(snippets: Vec<Value>, root: Option<&str>) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("snippets".into(), Value::Array(snippets));
    object.insert("complete".into(), json!(true));
    object.insert("page".into(), json!(true));
    if let Some(root) = root {
        object.insert("root".into(), json!(root));
    }
    Value::Object(object)
}

fn trim_status_value(data: &mut Value, budget: usize) -> bool {
    let Some(obj) = data.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    if let Some(cov) = obj.get_mut("coverage").and_then(Value::as_object_mut)
        && let Some(globs) = cov.get_mut("globs").and_then(Value::as_array_mut)
        && globs.len() > 8
    {
        let total = globs.len();
        globs.truncate(8);
        cov.insert("globs_count".into(), json!(total));
        changed = true;
    }
    if let Some(perf) = obj.get_mut("performance").and_then(Value::as_object_mut) {
        for key in ["recent_requests", "recent_clients", "recent_background", "evictions"] {
            if let Some(arr) = perf.get_mut(key).and_then(Value::as_array_mut)
                && arr.len() > 2
            {
                let total = arr.len();
                let keep_from = total - 2;
                arr.drain(..keep_from);
                perf.insert(format!("{key}_total"), json!(total));
                changed = true;
            }
        }
    }
    if json_value_len(data) > budget {
        for heavy in ["performance", "recent_requests", "recent_clients", "recent_background"] {
            let removed = data
                .as_object_mut()
                .is_some_and(|obj| obj.remove(heavy).is_some());
            if removed {
                changed = true;
                if json_value_len(data) <= budget {
                    break;
                }
            }
        }
    }
    changed
}

fn trim_workspaces_value(data: &mut Value, budget: usize) -> bool {
    let mut changed = false;
    if let Some(arr) = data.as_array_mut() {
        for item in arr.iter_mut() {
            if let Some(obj) = item.as_object_mut() {
                if obj.remove("policy").is_some() {
                    changed = true;
                }
                if let Some(globs) = obj.get_mut("globs").and_then(Value::as_array_mut)
                    && globs.len() > 6
                {
                    let total = globs.len();
                    globs.truncate(6);
                    obj.insert("globs_count".into(), json!(total));
                    changed = true;
                }
                if obj.remove("default_excludes").is_some() {
                    changed = true;
                }
            }
        }
        let mut total_len = if arr.is_empty() {
            2
        } else {
            2 + (arr.len() - 1) + arr.iter().map(json_value_len).sum::<usize>()
        };
        if total_len > budget {
            let total = arr.len();
            let cap = budget.saturating_sub(140);
            while arr.len() > 1 && total_len > cap {
                if let Some(popped) = arr.pop() {
                    total_len = total_len.saturating_sub(json_value_len(&popped) + 1);
                    changed = true;
                }
            }
            if arr.len() < total {
                let omitted = total - arr.len();
                let kept = std::mem::take(arr);
                *data = json!({
                    "workspaces": kept,
                    "total_workspaces": total,
                    "omitted": omitted,
                    "truncated": true,
                    "inline_notice": NOTICE,
                });
                changed = true;
            }
        }
    }
    changed
}

fn trim_value(name: &str, data: &mut Value, excess: usize) -> usize {
    match name {
        "code_files" => trim_matches(data, "/paths", excess),
        "code_grep" => trim_matches(data, "/matches", excess),
        "code_read" => trim_snippets(data, excess),
        _ => {
            let left = trim_snippets(data, excess);
            if left > 0 { trim_matches(data, "/search/matches", left) } else { left }
        }
    }
}

pub(crate) fn is_inline_managed_tool(name: &str) -> bool {
    matches!(
        name,
        "code_files" | "code_grep" | "code_context" | "code_read" | "code_status" | "code_workspaces"
    )
}

/// Trims an already-parsed `Value` in-place to fit `TARGET_BUDGET` without cloning the tree.
/// Returns `Ok(serialized)` when within budget or trimmed, or `Err(original)` when untouched/unsupported.
pub(crate) fn fit_inline_value_owned(
    name: &str,
    root: Option<&str>,
    parsed: Value,
) -> std::result::Result<String, Value> {
    fit_inline_value_owned_with_budget(name, root, parsed, TARGET_BUDGET)
}

/// Trims an already-parsed `Value` in-place to fit a caller-selected `budget` (clamped to `2400..=MAX_CLIENT_INLINE_BUDGET`).
pub(crate) fn fit_inline_value_owned_with_budget(
    name: &str,
    root: Option<&str>,
    parsed: Value,
    budget: usize,
) -> std::result::Result<String, Value> {
    if !is_inline_managed_tool(name) {
        return Err(parsed);
    }
    let effective_budget = budget.clamp(2_400, MAX_CLIENT_INLINE_BUDGET);
    let initial_len = json_value_len(&parsed);
    if initial_len <= effective_budget {
        return serde_json::to_string(&parsed).map_err(|_| parsed);
    }
    let notice_text: std::borrow::Cow<'static, str> = if effective_budget <= TARGET_BUDGET {
        std::borrow::Cow::Borrowed(NOTICE)
    } else {
        std::borrow::Cow::Owned(format!(
            "inline budget (<{}KiB): tail omitted; narrow paths/glob/limit or use next_ranges.",
            effective_budget.div_ceil(1024)
        ))
    };
    let merge_inline_notice = |object: &mut serde_json::Map<String, Value>| {
        match object
            .get("inline_notice")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            Some(existing) if existing.contains(notice_text.as_ref()) => {}
            Some(existing) => {
                object.insert(
                    "inline_notice".into(),
                    json!(format!("{existing} | {notice_text}")),
                );
            }
            None => {
                object.insert("inline_notice".into(), json!(notice_text.as_ref()));
            }
        }
    };
    if name == "code_status" {
        let mut value = parsed;
        if trim_status_value(&mut value, effective_budget) {
            if let Some(object) = value.as_object_mut() {
                merge_inline_notice(object);
            }
            return serde_json::to_string(&value).map_err(|_| value);
        }
        return Err(value);
    }
    if name == "code_workspaces" {
        let mut value = parsed;
        if trim_workspaces_value(&mut value, effective_budget) {
            return serde_json::to_string(&value).map_err(|_| value);
        }
        return Err(value);
    }
    let mut value = match parsed {
        Value::Array(snippets) if name == "code_read" => paged_from_snippets(snippets, root),
        Value::Object(_) => parsed,
        other => return Err(other),
    };
    let mut need = json_value_len(&value).saturating_sub(effective_budget) + NOTICE.len() + 96;
    let mut trimmed_any = false;
    for _ in 0..5 {
        let left = trim_value(name, &mut value, need);
        if left == need {
            break;
        }
        trimmed_any = true;
        if let Some(object) = value.as_object_mut() {
            merge_inline_notice(object);
        }
        let current_len = json_value_len(&value);
        if current_len <= effective_budget {
            break;
        }
        need = current_len - effective_budget + 16;
    }
    if !trimmed_any {
        return Err(value);
    }
    serde_json::to_string(&value).map_err(|_| value)
}

/// Trims an already-parsed `Value` in-place to fit `TARGET_BUDGET` without cloning the tree.
/// Returns `Some(serialized)` if trimming occurred or serialization succeeded within budget,
/// or `None` if the value could not be trimmed safely.
pub(crate) fn fit_inline_value(name: &str, root: Option<&str>, parsed: Value) -> Option<String> {
    fit_inline_value_owned(name, root, parsed).ok()
}

/// Returns `text` unchanged when it fits or cannot be safely trimmed.
/// Reserves 1 byte (`INLINE_BUDGET - 1`) so MCP can append a trailing newline before `CCTX_TRACE`.
pub fn fit_inline(name: &str, root: Option<&str>, text: String) -> String {
    if text.len() <= TARGET_BUDGET || !is_inline_managed_tool(name) {
        return text;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return text;
    };
    match fit_inline_value(name, root, parsed) {
        Some(out) if out.len() < text.len() => out,
        _ => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: Value) -> String {
        serde_json::to_string(&value).unwrap()
    }

    fn snippet(path: &str, start: u64, end: u64, width: usize) -> Value {
        json!({"path": path, "start": start, "end": end, "sha256": "h",
            "lines": vec!["a".repeat(width); (end - start + 1) as usize]})
    }

    #[test]
    fn small_and_unknown_responses_are_untouched() {
        let small = text(json!({"matches": [{"line": 1}]}));
        assert_eq!(fit_inline("code_grep", None, small.clone()), small);
        let big = "x".repeat(INLINE_BUDGET * 2);
        assert_eq!(fit_inline("code_status", None, big.clone()), big);
        assert_eq!(fit_inline("code_grep", None, big.clone()), big);
        let big_scalar = text(json!("y".repeat(INLINE_BUDGET * 2)));
        assert_eq!(fit_inline("code_read", None, big_scalar.clone()), big_scalar);
    }

    #[test]
    fn grep_matches_are_trimmed_with_notice() {
        let matches: Vec<Value> = (0..400).map(|i| json!({"line": i, "path": "src/a.rs", "text": "let value = compute();"})).collect();
        let out = fit_inline("code_grep", None, text(json!({"matches": matches, "total_matches": 400, "truncated": false, "freshness": {"basis": "x"}})));
        assert!(out.len() <= INLINE_BUDGET, "{}", out.len());
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["truncated"], true);
        assert!(value["omitted"].as_u64().unwrap() > 0);
        assert_eq!(value["total_matches"], 400);
        assert_eq!(value["freshness"]["basis"], "x");
        assert!(value["inline_notice"].is_string());
        assert_eq!(value["matches"][0]["line"], 0);
    }

    #[test]
    fn files_paths_are_trimmed() {
        let paths: Vec<String> = (0..600).map(|i| format!("src/module_{i}/file.rs")).collect();
        let out = fit_inline("code_files", None, text(json!({"paths": paths, "total_matches": 600, "truncated": false})));
        assert!(out.len() <= INLINE_BUDGET, "{}", out.len());
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["truncated"], true);
        assert_eq!(value["paths"][0], "src/module_0/file.rs");
    }

    #[test]
    fn plain_read_array_becomes_a_paged_shape_with_next_ranges() {
        let snippets: Vec<Value> = (0..6).map(|i| snippet(&format!("f{i}.rs"), 1, 20, 80)).collect();
        let out = fit_inline("code_read", Some("/r"), text(Value::Array(snippets)));
        assert!(out.len() <= INLINE_BUDGET, "{}", out.len());
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["complete"], false);
        assert_eq!(value["page"], true);
        assert_eq!(value["root"], "/r");
        let kept = value["snippets"].as_array().unwrap().len();
        let next = value["next_ranges"].as_array().unwrap().len();
        assert_eq!(kept + next, 6);
        assert_eq!(value["next_ranges"][0]["start"], 1);
        assert!(value["inline_notice"].is_string());
    }

    #[test]
    fn fitting_plain_read_array_keeps_its_original_shape() {
        let small = text(Value::Array(vec![snippet("a.rs", 1, 3, 10)]));
        assert_eq!(fit_inline("code_read", None, small.clone()), small);
    }

    #[test]
    fn paged_read_overflow_becomes_next_ranges() {
        let snippets: Vec<Value> = (0..6).map(|i| snippet(&format!("f{i}.rs"), 1, 20, 80)).collect();
        let out = fit_inline("code_read", None, text(json!({"snippets": snippets, "complete": true, "page": true, "next_ranges": []})));
        assert!(out.len() <= INLINE_BUDGET, "{}", out.len());
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["complete"], false);
        assert_eq!(value["snippets"].as_array().unwrap().len() + value["next_ranges"].as_array().unwrap().len(), 6);
    }

    #[test]
    fn lone_oversized_snippet_is_split_with_continuation() {
        let out = fit_inline("code_read", None, text(Value::Array(vec![snippet("big.rs", 1, 200, 100)])));
        assert!(out.len() <= INLINE_BUDGET, "{}", out.len());
        let value: Value = serde_json::from_str(&out).unwrap();
        let end = value["snippets"][0]["end"].as_u64().unwrap();
        let lines = value["snippets"][0]["lines"].as_array().unwrap().len() as u64;
        assert_eq!(end, lines);
        assert_eq!(value["next_ranges"][0]["start"].as_u64().unwrap(), end + 1);
        assert_eq!(value["next_ranges"][0]["end"], 200);
    }

    #[test]
    fn context_trims_snippets_before_search_matches() {
        let snippets: Vec<Value> = (0..30).map(|i| snippet("a.rs", i * 10 + 1, i * 10 + 10, 60)).collect();
        let out = fit_inline("code_context", None, text(json!({"search": {"matches": [{"line": 1}]}, "snippets": snippets})));
        assert!(out.len() <= INLINE_BUDGET, "{}", out.len());
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["search"]["matches"][0]["line"], 1);
        assert!(!value["next_ranges"].as_array().unwrap().is_empty());
    }

    #[test]
    fn json_value_len_matches_serde_json_exact_bytes() {
        let samples = [
            json!(null),
            json!(true),
            json!(false),
            json!(0),
            json!(123456),
            json!(-98765),
            json!("plain \"quoted\" \\slash\n\t\x01한글"),
            json!({"a": [1, 2, "x\"y"], "b": {"nested": true}}),
        ];
        for sample in samples {
            assert_eq!(
                json_value_len(&sample),
                serde_json::to_string(&sample).unwrap().len(),
                "mismatch for {sample}"
            );
        }
    }
}
