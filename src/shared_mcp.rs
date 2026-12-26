use crate::daemon::{self, Request};
use crate::mcp::MAX_MESSAGE;
use crate::{Result, invalid};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum McpClientProfile {
    Default,
    Antigravity,
    /// Claude Code (`CCTX_CLIENT_PROFILE=claude-code`): Default budgets/compaction, but compact
    /// Claude-only instructions and tool descriptions (no VS Code / native-dispatch guidance).
    ClaudeCode,
}

fn current_client_profile() -> McpClientProfile {
    match std::env::var("CCTX_CLIENT_PROFILE") {
        Ok(val) if val.trim().eq_ignore_ascii_case("antigravity") => McpClientProfile::Antigravity,
        Ok(val) if matches!(val.trim().to_ascii_lowercase().as_str(), "claude-code" | "claude") => {
            McpClientProfile::ClaudeCode
        }
        _ => McpClientProfile::Default,
    }
}

fn env_inline_budget_override() -> Option<usize> {
    std::env::var("CCTX_INLINE_BUDGET_BYTES")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .map(|n| n.clamp(2_400, crate::inline_budget::MAX_CLIENT_INLINE_BUDGET))
}

/// `CCTX_MCP_ALWAYS_LOAD_CORE=1` marks the 4 core tools `_meta["anthropic/alwaysLoad"]` (Claude Code plugin).
fn env_always_load_core() -> bool {
    std::env::var("CCTX_MCP_ALWAYS_LOAD_CORE").is_ok_and(|v| v.trim() == "1")
}

/// Line/KiB guidance advertised in the Default-profile `code_read` description, scaled from
/// `CCTX_INLINE_BUDGET_BYTES` so larger-budget clients batch wider reads instead of paging.
fn default_read_limits() -> (usize, usize) {
    read_limits_for_budget(env_inline_budget_override())
}

fn read_limits_for_budget(budget: Option<usize>) -> (usize, usize) {
    match budget {
        Some(budget) if budget > crate::inline_budget::INLINE_BUDGET => {
            let lines = (budget * 150 / crate::inline_budget::INLINE_BUDGET) / 50 * 50;
            (lines.max(150), budget / 1024)
        }
        _ => (150, 8),
    }
}

fn antigravity_inline_budget() -> usize {
    env_inline_budget_override().unwrap_or(crate::inline_budget::ANTIGRAVITY_INLINE_BUDGET)
}

fn claude_code_instructions(root: Option<&std::path::Path>) -> String {
    let root_binding = root
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<abs_root>".to_string());
    let (read_lines, read_kib) = default_read_limits();
    format!(
        "CCTX (root={root_binding}): saved source => code_context (symbol+context, 1 call > Grep+Read; patterns<=8) | code_read (batched ranges <={read_lines}L,<{read_kib}KiB; outline=true then symbol) | code_grep (regex=true for a|b) | code_files (glob) before Read/Grep/Glob/bash grep|cat|sed. Results are watcher snapshots: verify fresh edits by reading, code_sync before absence claims. Batch independent lookups in 1 message. CACHE_MISS => 1 host read, resume next turn (no code_sync/poll). Excluded/ignored/.github/.vscode/tmp => host tools."
    )
}

/// Claude Code result compaction (applied after inline-budget fitting, so it only ever shrinks):
/// drops the routine `freshness` boilerplate (its advice lives once in the server instructions)
/// groups per-match `path` keys, which were ~25% of a typical `code_grep` result, and renders source
/// snippets as plain text, since JSON quoting/escaping was ~30% of `code_read` output.
fn claude_compact_result(name: &Value, text: String) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(&text) else {
        return text;
    };
    let has_snippets = matches!(name.as_str(), Some("code_read" | "code_context"));
    if has_snippets && let Some(plain) = value.as_array().and_then(|items| claude_plain_snippets(items)) {
        return plain;
    }
    let Some(obj) = value.as_object_mut() else {
        return text;
    };
    let mut changed = false;
    if let Some(fresh) = obj.get("freshness") {
        let routine = fresh["basis"] == "watcher_snapshot"
            && fresh["full_disk_verified"] == false
            && fresh.get("inventory_capped_files").is_none()
            && matches!(
                fresh["notice"].as_str(),
                Some("ok" | "Verify edits w/ live disk read; code_sync before absence.")
                    | Some("Verify recent edits with code_read or a host policy-aware live disk read; use code_sync before claiming absence.")
            );
        if routine {
            obj.remove("freshness");
            changed = true;
        } else if let Some(notice) = fresh.get("notice").cloned() {
            obj.insert("freshness".into(), json!({"notice": notice}));
            changed = true;
        }
    }
    let group = |matches: &Value, with_text: bool| -> Option<Value> {
        let items = matches.as_array()?;
        let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
        for item in items {
            let m = item.as_object()?;
            let path = m.get("path")?.as_str()?;
            let line = m.get("line")?.clone();
            let expected = if with_text { 3 } else { 2 };
            if m.len() != expected {
                return None; // unknown extra fields: keep the original shape
            }
            let hit = if with_text {
                json!([line, m.get("text")?.clone()])
            } else {
                line
            };
            match groups.last_mut() {
                Some((p, hits)) if p == path => hits.push(hit),
                _ => groups.push((path.to_owned(), vec![hit])),
            }
        }
        let key = if with_text { "hits" } else { "lines" };
        Some(Value::Array(
            groups.into_iter().map(|(path, hits)| json!({"path": path, key: hits})).collect(),
        ))
    };
    match name.as_str() {
        Some("code_grep") => {
            if let Some(grouped) = obj.get("matches").and_then(|m| group(m, true)) {
                obj.insert("matches".into(), grouped);
                changed = true;
            }
        }
        Some("code_context") => {
            if let Some(grouped) = obj
                .get("search")
                .and_then(|s| s.get("matches"))
                .and_then(|m| group(m, false))
            {
                obj["search"]["matches"] = grouped;
                changed = true;
            }
        }
        _ => {}
    }
    if has_snippets
        && let Some(plain) = value["snippets"].as_array().and_then(|items| claude_plain_snippets(items))
        && let Some(obj) = value.as_object_mut()
    {
        obj.remove("snippets");
        // Search matches, paging and budget notices stay as one JSON line ahead of the snippets.
        return if obj.is_empty() { plain } else { format!("{value}\n{plain}") };
    }
    if !changed {
        return text;
    }
    serde_json::to_string(&value).unwrap_or(text)
}

/// Renders `{path,start,end,sha256,lines[,notice]}` items as `=== path:start-end sha=…` headers, each
/// followed by its raw source lines. Any other shape returns `None` so the caller keeps the JSON.
fn claude_plain_snippets(items: &[Value]) -> Option<String> {
    use std::fmt::Write as _;
    if items.is_empty() {
        return None;
    }
    let mut out = String::new();
    for item in items {
        let item = item.as_object()?;
        if item
            .keys()
            .any(|k| !matches!(k.as_str(), "path" | "start" | "end" | "sha256" | "lines" | "notice"))
        {
            return None;
        }
        let path = item.get("path")?.as_str()?;
        let start = item.get("start")?.as_u64()?;
        let end = item.get("end")?.as_u64()?;
        let sha = item.get("sha256")?.as_str()?;
        write!(out, "=== {path}:{start}-{end} sha={sha}").ok()?;
        if let Some(notice) = item.get("notice") {
            write!(out, " | {}", notice.as_str()?.replace('\n', " ")).ok()?;
        }
        out.push('\n');
        for line in item.get("lines")?.as_array()? {
            let line = line.as_str().filter(|l| !l.contains('\n'))?;
            out.push_str(line);
            out.push('\n');
        }
    }
    Some(out)
}

fn antigravity_instructions(root: Option<&std::path::Path>) -> String {
    let root_binding = root
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<abs_root>".to_string());
    format!(
        "Code Context (root={root_binding}): pass explicit absolute root. Eager tools: code_context (defs/callers/context in 1 call, patterns<=8, regex=true for a|b, default radius=15), code_read (outline=true then symbol=\"...\" or batched ranges <=150L), code_files (glob). On CACHE_MISS do 1 host read, resume cctx next turn."
    )
}

pub fn tools() -> Value {
    match current_client_profile() {
        McpClientProfile::Antigravity => {
            static AGY_TOOLS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
            AGY_TOOLS
                .get_or_init(|| build_tools_for_profile(McpClientProfile::Antigravity))
                .clone()
        }
        McpClientProfile::ClaudeCode => {
            static CLAUDE_TOOLS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
            CLAUDE_TOOLS
                .get_or_init(|| build_tools_for_profile(McpClientProfile::ClaudeCode))
                .clone()
        }
        McpClientProfile::Default => {
            static TOOLS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
            TOOLS
                .get_or_init(|| build_tools_for_profile(McpClientProfile::Default))
                .clone()
        }
    }
}

fn build_tools_for_profile(profile: McpClientProfile) -> Value {
    let mut tools = crate::mcp::tools();
    let items = tools["tools"]
        .as_array_mut()
        .expect("static tool schema is an array");
    let (read_lines, read_kib) = default_read_limits();
    let read_prefix = format!(
        "Read ranges, md headings, or outline=true (~98% tok save; <={read_lines}L,<{read_kib}KiB)."
    );
    let always_load_core = env_always_load_core();
    for tool in items.iter_mut() {
        let is_agy = profile == McpClientProfile::Antigravity;
        if always_load_core
            && matches!(
                tool["name"].as_str(),
                Some("code_context" | "code_read" | "code_grep" | "code_files")
            )
        {
            // Claude Code: keep the core tools out of ToolSearch deferral (saves Turn-0 round trips).
            tool["_meta"] = json!({"anthropic/alwaysLoad": true});
        }
        tool["inputSchema"]["properties"]["root"] = if is_agy {
            json!({"type":"string","description":"Abs root."})
        } else {
            json!({"type":"string","description":"Explicit absolute root."})
        };
        if tool["name"] != "code_read" && tool["name"] != "code_files" {
            tool["inputSchema"]["properties"]["paths"] = json!({"type":"array","maxItems":64,"items":{"type":"string"},"description": if is_agy { "Rel paths." } else { "Relative path prefixes." }});
            tool["inputSchema"]["properties"]["glob"] = json!({"type":"string"});
            tool["inputSchema"]["properties"]["max_matches_per_file"] = json!({"type":"integer","minimum":1,"maximum":64,"description": if is_agy { "Cap/file." } else { "Per-file cap." }});
        }
        let is_files = tool["name"] == "code_files";
        if is_agy && let Some(props) = tool["inputSchema"]["properties"].as_object_mut() {
            if let Some(pat) = props.get_mut("pattern").and_then(Value::as_object_mut) {
                pat.insert("description".into(), json!("Literal (regex=true for a|b)."));
            }
            if is_files
                && let Some(g) = props.get_mut("glob").and_then(Value::as_object_mut)
            {
                g.insert("description".into(), json!("Glob (e.g. *.rs)."));
            }
        }
        if tool["name"] == "code_read" {
            tool["inputSchema"]["properties"]["page"] = json!({"type":"boolean","default":false,
                "description": if is_agy { "Page via next_ranges.".to_owned() } else { format!("Paginate >{read_lines}L via next_ranges.") }});
            tool["inputSchema"]["properties"]["split_ranges"] =
                json!({"type":"boolean","default":true});
            tool["inputSchema"]["properties"]["outline"] = json!({"type":"boolean","default":false,
                "description": if is_agy { "Outline map (~98% save)." } else { "Symbol/heading outline + lines (~98% tok save)." }});
            tool["inputSchema"]["properties"]["compress"] = json!({"type":"boolean","default":false,
                "description": if is_agy { "Collapse blank/dup lines." } else { "Collapse duplicate/blank lines." }});
            tool["inputSchema"]["properties"]["symbol"] = json!({"type":"string",
                "description": if is_agy { "Jump to symbol/heading in ranges[0].path." } else { "Jump directly to one symbol/heading block in ranges[0].path." }});
        }
        if tool["name"] == "code_context" {
            tool["inputSchema"]["properties"]["patterns"] = json!({"type":"array","maxItems":8,"items":{"type":"string"},
                "description": if is_agy { "Extra patterns (<=8)." } else { "Up to 8 extra patterns merged in 1 call." }});
            if is_agy {
                tool["inputSchema"]["properties"]["radius"]["default"] = json!(15);
            }
        }
        tool["description"] = match profile {
            McpClientProfile::Antigravity => match tool["name"].as_str() {
                Some("code_files") => json!("Find files by glob (no content). Pass root."),
                Some("code_grep") => json!("Search lines (regex=true for a|b). Pass root + max_matches_per_file."),
                Some("code_context") => json!("Defs/callers/context in 1 call (default radius=15, patterns<=8). Prefer over grep+read_file."),
                _ => json!("Read batched ranges, symbol block (symbol), or outline (outline=true, ~98% save)."),
            },
            McpClientProfile::Default | McpClientProfile::ClaudeCode => {
                let prefix = match tool["name"].as_str() {
                    Some("code_files") => "Find files by name/glob (!content).",
                    Some("code_grep") => "Search lines (literal; Set regex=true for a|b).",
                    Some("code_context") => "Symbol defs/callers/context in 1 call (patterns:[..]<=8; Set regex=true for a|b).",
                    _ => read_prefix.as_str(),
                };
                if profile == McpClientProfile::ClaudeCode {
                    json!(format!("{prefix} CACHE_MISS=>1 host read."))
                } else {
                    json!(format!(
                        "{prefix} MCP first (backend MCP tools avoid native extension-host dispatch); Editor Chat (!MCP)=>cctxNative*; CACHE_MISS=>1 host read. Do not duplicate a pending native call."
                    ))
                }
            }
        };
    }
    for (name, description) in [
        (
            "code_status",
            "Show index state, cache misses & memory without loading source.",
        ),
        (
            "code_sync",
            "Explicit full-source sync barrier for exhaustive absence claims only.",
        ),
    ] {
        items.push(json!({"name":name,"description":description,
            "inputSchema":{"type":"object","properties":{"root":{"type":"string","description":"Explicit absolute root."}},"additionalProperties":false},
            "annotations":{"readOnlyHint":name=="code_status","destructiveHint":false,"openWorldHint":false}}));
    }
    items.push(json!({"name":"code_workspaces","description":"List registered roots, scopes & globs.",
        "inputSchema":{"type":"object","properties":{},"additionalProperties":false},
        "annotations":{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false}}));
    tools
}

pub fn dispatch(request: Value) -> Option<Value> {
    let mut default_root = None;
    let mut client = None;
    let mut pending_traces = std::collections::VecDeque::new();
    dispatch_with_root(
        request,
        &mut default_root,
        &mut client,
        false,
        &mut pending_traces,
    )
}

/// Parses `"OVERLAP_READ: lines S..E already read"` from a snippet notice.
fn parse_overlap_span(notice: &str) -> Option<(u64, u64)> {
    let rest = notice.split("OVERLAP_READ: lines ").nth(1)?;
    let span = rest.split_whitespace().next()?;
    let (s, e) = span.split_once("..")?;
    Some((s.parse::<u64>().ok()?, e.parse::<u64>().ok()?))
}

/// Fast SIMD byte check: true if `text` contains a 64-char `"sha256"` value (with optional JSON whitespace).
fn has_full_sha256_field(text: &str) -> bool {
    const KEY: &[u8] = b"\"sha256\"";
    let bytes = text.as_bytes();
    for pos in memchr::memmem::find_iter(bytes, KEY) {
        let mut idx = pos + KEY.len();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx < bytes.len() && bytes[idx] == b':' {
            idx += 1;
            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            if idx < bytes.len() && bytes[idx] == b'"' {
                let val_start = idx + 1;
                if let Some(end_rel) = memchr::memchr(b'"', &bytes[val_start..])
                    && end_rel == 64
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Trims unbounded diagnostic history arrays in MCP `code_status` responses while keeping
/// the most recent entries and all contract fields intact (~60-70% smaller wire payload).
fn compact_code_status_value(value: &mut Value) {
    const MAX_RECENT_HISTORY: usize = 8;
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    if let Some(perf) = obj.get_mut("performance").and_then(Value::as_object_mut) {
        for key in [
            "recent_requests",
            "recent_clients",
            "recent_background",
            "evictions",
        ] {
            if let Some(arr) = perf.get_mut(key).and_then(Value::as_array_mut)
                && arr.len() > MAX_RECENT_HISTORY
            {
                let drop_n = arr.len() - MAX_RECENT_HISTORY;
                arr.drain(0..drop_n);
            }
        }
        perf.remove("timing_contract");
    }
    if let Some(cache) = obj.get_mut("cache").and_then(Value::as_object_mut) {
        cache.remove("cold_lookup");
    }
}

/// Mutates snippet payloads in-place (short SHA, exact/subset/partial overlap elision, sequential outline).
/// Returns `true` if any field was modified.
fn compact_snippets_value(parsed: &mut Value) -> bool {
    let mut modified = false;
    let snippets_opt = if parsed.is_array() {
        parsed.as_array_mut()
    } else {
        parsed.get_mut("snippets").and_then(Value::as_array_mut)
    };
    if let Some(snippets) = snippets_opt {
        let mut seen_hashes = std::collections::HashSet::new();
        for item in snippets.iter_mut() {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            if let Some((fp, line_count)) = obj
                .get("lines")
                .and_then(Value::as_array)
                .filter(|lines| lines.len() >= 6)
                .map(|lines| {
                    let joined: String = lines
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n");
                    (crate::snippet_dedup::snippet_exact_hash64(&joined), lines.len())
                })
                && !seen_hashes.insert(fp)
                && !obj.contains_key("notice")
            {
                obj.insert(
                    "notice".into(),
                    json!("DUPLICATE_SNIPPET: identical content already included in this response"),
                );
                if line_count >= 8
                    && let Some(mlines) = obj.get_mut("lines").and_then(Value::as_array_mut)
                {
                    let keep = 2usize;
                    let omitted = mlines.len().saturating_sub(keep * 2);
                    if omitted > 0 {
                        let tail: Vec<Value> = mlines.split_off(mlines.len() - keep);
                        mlines.truncate(keep);
                        mlines.push(json!(format!(
                            "... [{omitted} identical lines omitted — duplicate snippet in this response] ..."
                        )));
                        mlines.extend(tail);
                    }
                }
                modified = true;
            }
            let full_sha = obj
                .get("sha256")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let short_sha = if full_sha.len() == 64 {
                let s = full_sha[..12].to_string();
                obj.insert("sha256".into(), json!(s));
                modified = true;
                s
            } else {
                full_sha
            };
            let Some(notice) = obj.get("notice").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            let start = obj.get("start").and_then(Value::as_u64).unwrap_or(1);
            let end = obj.get("end").and_then(Value::as_u64).unwrap_or(start);
            if let Some(lines) = obj.get_mut("lines").and_then(Value::as_array_mut)
                && let Some((ov_s, ov_e)) = parse_overlap_span(&notice)
                && ov_e >= ov_s
                && end >= start
            {
                let ov_len = ov_e.saturating_sub(ov_s).saturating_add(1) as usize;
                let expected_span = end.saturating_sub(start).saturating_add(1) as usize;
                if ov_s == start && ov_e == end && lines.len() >= 6 {
                    let keep = if lines.len() >= 30 {
                        2
                    } else if lines.len() >= 12 {
                        3
                    } else {
                        2
                    };
                    if lines.len() > keep * 2
                        && let (Some(om_s), Some(om_e)) = (
                            start.checked_add(keep as u64),
                            end.checked_sub(keep as u64),
                        )
                    {
                        let omitted = lines.len() - keep * 2;
                        let tail: Vec<Value> = lines.split_off(lines.len() - keep);
                        lines.truncate(keep);
                        lines.push(json!(format!(
                            "... [{omitted} unchanged lines ({om_s}..{om_e}) omitted on exact duplicate read; sha256={short_sha} unchanged — reuse prior context] ..."
                        )));
                        lines.extend(tail);
                        modified = true;
                    }
                } else if ov_len >= 8
                    && ov_s >= start
                    && ov_e <= end
                    && lines.len() == expected_span
                {
                    let rel_start = (ov_s - start) as usize;
                    let rel_end = (ov_e - start) as usize;
                    let cut_start = rel_start.saturating_add(2);
                    let cut_end = rel_end.saturating_sub(2);
                    if cut_end < lines.len()
                        && cut_end >= cut_start
                        && (cut_end - cut_start + 1) >= 4
                    {
                        let omitted = cut_end - cut_start + 1;
                        let marker = json!(format!(
                            "... [{omitted} unchanged lines ({}..{}) already read; sha256={short_sha} unchanged — reuse prior context] ...",
                            start.saturating_add(cut_start as u64),
                            start.saturating_add(cut_end as u64)
                        ));
                        lines.splice(cut_start..=cut_end, std::iter::once(marker));
                        modified = true;
                    }
                }
            }
        }
    }
    modified
}

/// Lightweight whitespace/duplicate-line compaction applied ONLY when a `code_read`
/// payload still exceeds the `<8KiB` inline budget, avoiding destructive tail truncation
/// and follow-up pagination turns while keeping normal `<8KiB` reads byte-for-byte untouched.
fn compact_over_budget_read_snippets(parsed: &mut Value) -> bool {
    let snippets_opt = if parsed.is_array() {
        parsed.as_array_mut()
    } else {
        parsed.get_mut("snippets").and_then(Value::as_array_mut)
    };
    let Some(snippets) = snippets_opt else {
        return false;
    };
    let mut modified = false;
    for item in snippets.iter_mut() {
        let path_owned = item
            .as_object()
            .and_then(|o| o.get("path"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let start_line = item
            .as_object()
            .and_then(|o| o.get("start"))
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let end_line = item
            .as_object()
            .and_then(|o| o.get("end"))
            .and_then(Value::as_u64)
            .unwrap_or(start_line);
        let already_elided = item
            .as_object()
            .and_then(|o| o.get("notice"))
            .and_then(Value::as_str)
            .is_some_and(|n| {
                n.contains("OVERLAP_READ")
                    || n.contains("DUPLICATE_SNIPPET")
                    || n.contains("SESSION_DEDUP_SNIPPET")
            });
        let Some(lines) = item
            .as_object_mut()
            .and_then(|o| o.get_mut("lines"))
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        let expected_span = end_line.saturating_sub(start_line).saturating_add(1) as usize;
        if !already_elided
            && lines.len() == expected_span
            && crate::mcp_session_guard::elide_over_budget_read_boilerplate(
                &path_owned,
                start_line,
                end_line,
                lines,
            )
        {
            modified = true;
        }
        let orig_len = lines.len();
        let orig_bytes: usize = lines.iter().filter_map(Value::as_str).map(str::len).sum();
        let collapse_dups = orig_len >= 16;
        let mut out: Vec<Value> = Vec::with_capacity(orig_len);
        let mut prev_blank = false;
        let mut run_line: Option<String> = None;
        let mut run_count: usize = 0;

        let flush_run = |out: &mut Vec<Value>, run_line: &mut Option<String>, run_count: &mut usize| {
            if let Some(prev) = run_line.take() {
                if *run_count >= 4 && prev.trim().len() >= 24 {
                    out.push(json!(format!("{prev}  [x{}]", *run_count)));
                } else {
                    for _ in 0..*run_count {
                        out.push(json!(prev));
                    }
                }
                *run_count = 0;
            }
        };

        for val in lines.iter() {
            let Some(raw) = val.as_str() else {
                flush_run(&mut out, &mut run_line, &mut run_count);
                prev_blank = false;
                out.push(val.clone());
                continue;
            };
            let trimmed = raw.trim_end();
            if trimmed.is_empty() {
                flush_run(&mut out, &mut run_line, &mut run_count);
                if !prev_blank {
                    out.push(json!(""));
                    prev_blank = true;
                }
                continue;
            }
            prev_blank = false;
            if collapse_dups {
                if run_line.as_deref() == Some(trimmed) {
                    run_count += 1;
                } else {
                    flush_run(&mut out, &mut run_line, &mut run_count);
                    run_line = Some(trimmed.to_owned());
                    run_count = 1;
                }
            } else {
                out.push(json!(trimmed));
            }
        }
        flush_run(&mut out, &mut run_line, &mut run_count);

        let new_bytes: usize = out.iter().filter_map(Value::as_str).map(str::len).sum();
        let compacted_here = out.len() < orig_len || new_bytes < orig_bytes;
        if compacted_here {
            *lines = out;
            modified = true;
        }
        const WIDE_TIP: &str = "TIP: >150L read compacted; use outline=true (~98% tok save), symbol=\"...\", or compress=true.";
        if compacted_here
            && orig_len > 150
            && new_bytes.saturating_add(WIDE_TIP.len() + 24) < orig_bytes
            && let Some(obj) = item.as_object_mut()
        {
            match obj.get("notice").and_then(Value::as_str).map(str::to_owned) {
                Some(ref existing) if existing.contains("outline=true") => {}
                Some(existing) => {
                    let merged = format!("{existing} | {WIDE_TIP}");
                    obj.insert("notice".into(), Value::String(merged));
                    modified = true;
                }
                None => {
                    obj.insert("notice".into(), Value::String(WIDE_TIP.into()));
                    modified = true;
                }
            }
        }
    }
    modified
}

/// Attaches a rate-limited `SESSION_BUDGET` nudge onto an already-fitted JSON response
/// without ever exceeding `target_budget` or losing the nudge to pagination.
fn maybe_attach_post_fit_nudge(
    tracker: &mut crate::mcp_session_guard::SessionBudgetTracker,
    fitted: String,
    target_budget: usize,
) -> String {
    if !tracker.should_nudge_now() || fitted.len().saturating_add(160) > target_budget {
        return fitted;
    }
    let Ok(mut val) = serde_json::from_str::<Value>(&fitted) else {
        return fitted;
    };
    if crate::mcp_session_guard::apply_session_budget_nudge(tracker, &mut val)
        && let Ok(serialized) = serde_json::to_string(&val)
        && serialized.len() <= target_budget
    {
        return serialized;
    }
    fitted
}

/// Fused compaction + dynamic inline budget enforcement directly on an already-parsed `Value` (zero double-parse, zero clone).
fn compact_and_fit_inline_value(
    name: &str,
    root: Option<&str>,
    mut parsed: Value,
    adaptive_match_cap: Option<usize>,
) -> Result<String> {
    if current_client_profile() == McpClientProfile::Antigravity {
        // Antigravity shares one long-lived `shared-mcp` stdio process across independent conversations
        // on large-context models, so skip process-global session throttling and cross-conversation snippet elision.
        let target_budget = antigravity_inline_budget();
        if matches!(name, "code_read" | "code_context") {
            let _ = compact_snippets_value(&mut parsed);
        }
        if name == "code_read" && crate::inline_budget::json_value_len(&parsed) > target_budget {
            let mut candidate = parsed.clone();
            if compact_over_budget_read_snippets(&mut candidate)
                && crate::inline_budget::json_value_len(&candidate) <= target_budget
            {
                parsed = candidate;
            }
        }
        let out = if crate::inline_budget::is_inline_managed_tool(name)
            && crate::inline_budget::json_value_len(&parsed) > target_budget
        {
            match crate::inline_budget::fit_inline_value_owned_with_budget(
                name,
                root,
                parsed,
                target_budget,
            ) {
                Ok(fitted) => fitted,
                Err(original) => serde_json::to_string(&original)?,
            }
        } else {
            serde_json::to_string(&parsed)?
        };
        return Ok(out);
    }
    let now = Instant::now();
    let (delivered_so_far, calls_so_far) = {
        let mut guard = crate::mcp_session_guard::session_budget_tracker()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.touch_and_decay_if_idle(now);
        guard.tool_calls = guard.tool_calls.saturating_add(1);
        (guard.delivered_bytes, guard.tool_calls)
    };
    let fill_ratio = crate::mcp_session_guard::session_context_fill_ratio_with_calls(
        delivered_so_far,
        calls_so_far,
    );
    let target_budget = env_inline_budget_override().unwrap_or_else(|| {
        (crate::session_budget::dynamic_tool_inline_budget(fill_ratio) as usize)
            .min(crate::inline_budget::TARGET_BUDGET)
    });
    if matches!(name, "code_read" | "code_context") {
        let _ = compact_snippets_value(&mut parsed);
    }
    if let Some(cap) = adaptive_match_cap {
        let _ = crate::mcp_session_guard::annotate_adaptive_match_cap_notice(&mut parsed, cap);
    }
    let pending_context_commits = {
        let mut guard = crate::mcp_session_guard::session_budget_tracker()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let pending = if name == "code_context" {
            crate::mcp_session_guard::apply_session_context_dedup_staged(
                &mut guard,
                name,
                &mut parsed,
                now,
            )
            .1
        } else {
            Vec::new()
        };
        let _ = crate::mcp_session_guard::note_reread_loop_with_tracker(
            &mut guard,
            name,
            &mut parsed,
            target_budget,
        );
        pending
    };
    if name == "code_read" && crate::inline_budget::json_value_len(&parsed) > target_budget {
        let mut candidate = parsed.clone();
        if compact_over_budget_read_snippets(&mut candidate)
            && crate::inline_budget::json_value_len(&candidate) <= target_budget
        {
            parsed = candidate;
        }
    }
    let mut trimmed_by_fit = false;
    let out = if crate::inline_budget::is_inline_managed_tool(name)
        && crate::inline_budget::json_value_len(&parsed) > target_budget
    {
        match crate::inline_budget::fit_inline_value_owned_with_budget(
            name,
            root,
            parsed,
            target_budget,
        ) {
            Ok(fitted) => {
                trimmed_by_fit = true;
                fitted
            }
            Err(original) => serde_json::to_string(&original)?,
        }
    } else {
        serde_json::to_string(&parsed)?
    };
    let out = {
        let mut guard = crate::mcp_session_guard::session_budget_tracker()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::mcp_session_guard::commit_delivered_context_snippets(
            &mut guard,
            &pending_context_commits,
            if trimmed_by_fit { Some(out.as_str()) } else { None },
            now,
        );
        let final_out = maybe_attach_post_fit_nudge(&mut guard, out, target_budget);
        guard.delivered_bytes = guard.delivered_bytes.saturating_add(final_out.len() as u64);
        final_out
    };
    Ok(out)
}

/// Fused single-pass snippet compaction + `<8KiB` inline budget enforcement (stateless default budget).
pub(crate) fn compact_and_fit_inline(name: &str, root: Option<&str>, text: String) -> String {
    compact_and_fit_inline_with_tracker(
        name,
        root,
        text,
        crate::inline_budget::TARGET_BUDGET,
        None,
        None,
    )
}

/// Live stdio MCP entry point: applies dynamic session budget tightening, cross-turn `code_context`
/// dedup & boilerplate elision, reread-loop detection, and rate-limited compaction nudges.
fn compact_and_fit_inline_session(
    name: &str,
    root: Option<&str>,
    text: String,
    adaptive_match_cap: Option<usize>,
) -> String {
    if current_client_profile() == McpClientProfile::Antigravity {
        return compact_and_fit_inline_with_tracker(
            name,
            root,
            text,
            antigravity_inline_budget(),
            None,
            None,
        );
    }
    let now = Instant::now();
    let mut guard = crate::mcp_session_guard::session_budget_tracker()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.touch_and_decay_if_idle(now);
    guard.tool_calls = guard.tool_calls.saturating_add(1);
    let fill_ratio = crate::mcp_session_guard::session_context_fill_ratio_with_calls(
        guard.delivered_bytes,
        guard.tool_calls,
    );
    let target_budget = env_inline_budget_override().unwrap_or_else(|| {
        (crate::session_budget::dynamic_tool_inline_budget(fill_ratio) as usize)
            .min(crate::inline_budget::TARGET_BUDGET)
    });
    let out = compact_and_fit_inline_with_tracker(
        name,
        root,
        text,
        target_budget,
        Some(&mut guard),
        adaptive_match_cap,
    );
    guard.delivered_bytes = guard.delivered_bytes.saturating_add(out.len() as u64);
    out
}

fn compact_and_fit_inline_with_tracker(
    name: &str,
    root: Option<&str>,
    text: String,
    target_budget: usize,
    mut tracker: Option<&mut crate::mcp_session_guard::SessionBudgetTracker>,
    adaptive_match_cap: Option<usize>,
) -> String {
    let has_notice_key = text.contains("\"notice\":") || text.contains("\"notice\" :");
    let has_multi_snippets =
        text.len() >= 256 && text.match_indices("\"lines\":").nth(1).is_some();
    let needs_snippet_pass = matches!(name, "code_read" | "code_context")
        && ((has_notice_key
            && (text.contains("OVERLAP_READ:") || text.contains("SEQUENTIAL_SLICE")))
            || has_full_sha256_field(&text)
            || has_multi_snippets);
    let needs_reread_pass = tracker.is_some() && name == "code_read";
    let needs_context_dedup_pass = tracker.is_some() && name == "code_context";
    let needs_cap_notice_pass = adaptive_match_cap.is_some();
    let needs_nudge_pass = tracker
        .as_deref()
        .is_some_and(crate::mcp_session_guard::SessionBudgetTracker::should_nudge_now);
    let over_budget = text.len() > target_budget
        && crate::inline_budget::is_inline_managed_tool(name);
    if !needs_snippet_pass
        && !needs_reread_pass
        && !needs_context_dedup_pass
        && !needs_cap_notice_pass
        && !needs_nudge_pass
        && !over_budget
    {
        return text;
    }
    let Ok(mut parsed) = serde_json::from_str::<Value>(&text) else {
        return text;
    };
    let mut compacted = if needs_snippet_pass {
        compact_snippets_value(&mut parsed)
    } else {
        false
    };
    if let Some(cap) = adaptive_match_cap
        && crate::mcp_session_guard::annotate_adaptive_match_cap_notice(&mut parsed, cap)
    {
        compacted = true;
    }
    let dedup_now = Instant::now();
    let pending_context_commits = if needs_context_dedup_pass
        && let Some(t) = tracker.as_deref_mut()
    {
        let (changed, pending) = crate::mcp_session_guard::apply_session_context_dedup_staged(
            t,
            name,
            &mut parsed,
            dedup_now,
        );
        if changed {
            compacted = true;
        }
        pending
    } else {
        Vec::new()
    };
    if needs_reread_pass
        && let Some(t) = tracker.as_deref_mut()
        && crate::mcp_session_guard::note_reread_loop_with_tracker(
            t,
            name,
            &mut parsed,
            target_budget,
        )
    {
        compacted = true;
    }
    if name == "code_read" && crate::inline_budget::json_value_len(&parsed) > target_budget {
        let mut candidate = parsed.clone();
        if compact_over_budget_read_snippets(&mut candidate)
            && crate::inline_budget::json_value_len(&candidate) <= target_budget
        {
            parsed = candidate;
            compacted = true;
        }
    }
    let mut trimmed_by_fit = false;
    let fitted_out = if crate::inline_budget::is_inline_managed_tool(name)
        && crate::inline_budget::json_value_len(&parsed) > target_budget
    {
        match crate::inline_budget::fit_inline_value_owned_with_budget(
            name,
            root,
            parsed,
            target_budget,
        ) {
            Ok(fitted) if fitted.len() < text.len() || compacted => {
                trimmed_by_fit = true;
                fitted
            }
            Ok(_) => text,
            Err(original) => {
                if compacted {
                    serde_json::to_string(&original).unwrap_or(text)
                } else {
                    text
                }
            }
        }
    } else if compacted {
        serde_json::to_string(&parsed).unwrap_or(text)
    } else {
        text
    };
    if let Some(t) = tracker {
        crate::mcp_session_guard::commit_delivered_context_snippets(
            t,
            &pending_context_commits,
            if trimmed_by_fit {
                Some(fitted_out.as_str())
            } else {
                None
            },
            dedup_now,
        );
        maybe_attach_post_fit_nudge(t, fitted_out, target_budget)
    } else {
        fitted_out
    }
}

fn mcp_caller_id() -> u64 {
    static CALLER_ID: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CALLER_ID.get_or_init(|| {
        if let Some(inherited) = std::env::var("CCTX_MCP_CALLER_ID")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&id| id != 0)
        {
            return inherited;
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1_u64, |d| d.as_nanos() as u64);
        let pid = u64::from(std::process::id());
        let mixed = nanos.rotate_left(17) ^ (pid.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        (mixed & ((1_u64 << 53) - 1)).max(1)
    })
}

fn flush_pending_traces(
    client: &mut daemon::Client,
    pending_traces: &mut std::collections::VecDeque<Value>,
) {
    while let Some(trace) = pending_traces.pop_front() {
        if let Err(error) = client.call(&Request {
            root: None,
            name: "code_trace".into(),
            arguments: trace,
            compact: true,
        }) {
            eprintln!("CCTX_TRACE_REPORT_FAILED: {error}");
        }
    }
}

fn flush_pending_traces_opt(
    client: Option<&mut daemon::Client>,
    pending_traces: &mut std::collections::VecDeque<Value>,
) {
    match client {
        Some(client) => flush_pending_traces(client, pending_traces),
        None => pending_traces.clear(),
    }
}

fn clean_target_candidate(raw: &str) -> &str {
    let mut s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('`') && s.ends_with('`'))
            || (s.starts_with('"') && s.ends_with('"'))
            || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s = s[1..s.len() - 1].trim();
    }
    if s.starts_with('[')
        && let Some((_, rest)) = s.split_once("](")
        && let Some(target) = rest.strip_suffix(')')
    {
        s = target.trim();
        if s.starts_with('<') && s.ends_with('>') && s.len() >= 2 {
            s = s[1..s.len() - 1].trim();
        }
    }
    if let Some(rest) = s.strip_prefix("file://") {
        s = rest;
    } else if let Some(scheme_end) = s.find("://")
        && matches!(
            &s[..scheme_end],
            "vscode-remote"
                | "vscode-file"
                | "vscode-userdata"
                | "vscode-insiders"
                | "cursor"
                | "windsurf"
                | "vscodium"
                | "git"
        )
        && let Some(slash) = s[scheme_end + 3..].find('/')
    {
        s = &s[scheme_end + 3 + slash..];
    }
    if let Some((base, _)) = s.rsplit_once('#') {
        s = base;
    } else if let Some((base, suffix)) = s.split_once(':')
        && !suffix.is_empty()
        && suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'-' || b == b':')
    {
        s = base;
    }
    s
}

fn percent_decode_utf8(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_owned();
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn decode_mcp_root_candidate(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut path_part = if let Some(rest) = trimmed.strip_prefix("file://localhost") {
        percent_decode_utf8(rest)
    } else if let Some(rest) = trimmed.strip_prefix("file:///") {
        format!("/{}", percent_decode_utf8(rest))
    } else if let Some(_rest) = trimmed.strip_prefix("file://") {
        #[cfg(windows)]
        {
            format!("\\\\{}", percent_decode_utf8(_rest).replace('/', "\\"))
        }
        #[cfg(not(windows))]
        {
            return None;
        }
    } else if let Some(scheme_end) = trimmed.find("://") {
        let scheme = &trimmed[..scheme_end];
        if matches!(
            scheme,
            "vscode-remote"
                | "vscode-agent-host"
                | "vscode-file"
                | "vscode-insiders"
                | "cursor"
                | "windsurf"
                | "vscodium"
        ) {
            let after_scheme = &trimmed[scheme_end + 3..];
            let slash = after_scheme.find('/')?;
            let with_query = &after_scheme[slash..];
            let without_query = with_query.split(['?', '#']).next().unwrap_or(with_query);
            percent_decode_utf8(without_query)
        } else {
            return None;
        }
    } else {
        trimmed.to_owned()
    };
    #[cfg(unix)]
    {
        let bytes = path_part.as_bytes();
        if bytes.len() >= 4
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
            && (bytes[3] == b'/' || bytes[3] == b'\\')
        {
            let drive = (bytes[1] as char).to_ascii_lowercase();
            let mnt_drive = format!("/mnt/{drive}");
            if std::path::Path::new(&mnt_drive).is_dir() {
                let tail = path_part[3..].replace('\\', "/");
                path_part = format!("{mnt_drive}{tail}");
            }
        } else if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\')
        {
            let drive = (bytes[0] as char).to_ascii_lowercase();
            let mnt_drive = format!("/mnt/{drive}");
            if std::path::Path::new(&mnt_drive).is_dir() {
                let tail = path_part[2..].replace('\\', "/");
                path_part = format!("{mnt_drive}{tail}");
            }
        }
    }
    #[cfg(windows)]
    {
        let bytes = path_part.as_bytes();
        if bytes.len() >= 4
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
            && (bytes[3] == b'/' || bytes[3] == b'\\')
        {
            path_part.remove(0);
        }
    }
    let candidate = PathBuf::from(&path_part);
    if !candidate.is_absolute() {
        return None;
    }
    Some(
        crate::catalog::canonicalize(&candidate)
            .unwrap_or_else(|_| clean_lexical_absolute_path(&candidate)),
    )
}

fn find_git_root_upwards(path: &std::path::Path) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut cur = Some(path);
    for _ in 0..8 {
        let Some(dir) = cur else {
            break;
        };
        if dir.parent().is_none() || home.as_deref() == Some(dir) {
            break;
        }
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

fn normalize_workspace_root_candidate(
    path: &std::path::Path,
    specs: &[crate::catalog::Spec],
) -> Option<PathBuf> {
    let matched_spec = specs
        .iter()
        .filter(|spec| path.starts_with(&spec.root))
        .max_by_key(|spec| spec.root.components().count());
    let git_root = find_git_root_upwards(path);
    if let Some(spec) = matched_spec {
        if let Some(ref git) = git_root
            && git.starts_with(&spec.root)
            && git != &spec.root
            && spec.allow_worktrees
        {
            return Some(git.clone());
        }
        return Some(spec.root.clone());
    }
    git_root
}

fn infer_root_from_arguments(
    arguments: &serde_json::Map<String, Value>,
    default_root: Option<&PathBuf>,
) -> Option<PathBuf> {
    let mut raw_candidates: Vec<&str> = Vec::new();
    if let Some(paths) = arguments.get("paths").and_then(Value::as_array) {
        raw_candidates.extend(paths.iter().filter_map(Value::as_str));
    }
    if let Some(ranges) = arguments.get("ranges").and_then(Value::as_array) {
        raw_candidates.extend(
            ranges
                .iter()
                .filter_map(|r| r.get("path").and_then(Value::as_str)),
        );
    }
    if let Some(glob_str) = arguments.get("glob").and_then(Value::as_str) {
        let trimmed = glob_str.trim();
        if !trimmed.is_empty() {
            if let Some(wild_pos) = trimmed.find(['*', '?', '[', '{']) {
                if let Some(slash) = trimmed[..wild_pos].rfind('/')
                    && slash > 0
                {
                    let prefix = &trimmed[..slash];
                    if prefix != "." {
                        raw_candidates.push(prefix);
                    }
                }
            } else {
                raw_candidates.push(trimmed);
            }
        }
    }
    if raw_candidates.is_empty() {
        return None;
    }
    let specs = crate::catalog::load().ok()?;
    for raw in &raw_candidates {
        let cleaned = clean_target_candidate(raw);
        if cleaned.starts_with('/') {
            let target = std::path::Path::new(cleaned);
            let matched_spec_root = specs
                .iter()
                .filter(|spec| target.starts_with(&spec.root))
                .max_by_key(|spec| spec.root.components().count())
                .map(|spec| spec.root.clone());
            if let Some(def) = default_root
                && let Some(norm_def) = normalize_workspace_root_candidate(def, &specs)
                && target.starts_with(&norm_def)
                && norm_def.join(".git").exists()
                && matched_spec_root
                    .as_ref()
                    .is_none_or(|sr| norm_def.components().count() > sr.components().count())
            {
                return Some(norm_def);
            }
            if let Some(root) = matched_spec_root {
                return Some(root);
            }
        }
    }
    if let Some(def) = default_root
        && let Some(norm_def) = normalize_workspace_root_candidate(def, &specs)
    {
        return Some(norm_def);
    }
    if !specs.is_empty() {
        for raw in &raw_candidates {
            let mut cleaned = clean_target_candidate(raw).trim_start_matches("./");
            if let Some(rest) = cleaned
                .strip_prefix("a/")
                .or_else(|| cleaned.strip_prefix("b/"))
                && !rest.is_empty()
            {
                cleaned = rest;
            }
            if cleaned.is_empty() || cleaned.starts_with('/') || cleaned.starts_with("..") {
                continue;
            }
            if let Some((first_seg, rest_rel)) = cleaned.split_once('/')
                && !first_seg.is_empty()
                && !rest_rel.is_empty()
            {
                let by_basename: Vec<_> = specs
                    .iter()
                    .filter(|spec| {
                        spec.root.file_name().and_then(|n| n.to_str()) == Some(first_seg)
                            && spec.root.join(rest_rel).exists()
                    })
                    .collect();
                if by_basename.len() == 1 {
                    return Some(by_basename[0].root.clone());
                }
            }
            let matching: Vec<_> = specs
                .iter()
                .filter(|spec| spec.root.join(cleaned).exists())
                .collect();
            if matching.len() == 1 {
                return Some(matching[0].root.clone());
            }
        }
    }
    None
}

fn take_first_alias(
    arguments: &mut serde_json::Map<String, Value>,
    aliases: &[&str],
) -> Option<Value> {
    let mut chosen = None;
    for &alias in aliases {
        if let Some(val) = arguments.remove(alias)
            && chosen.is_none()
            && !val.is_null()
        {
            chosen = Some(val);
        }
    }
    chosen
}

fn parse_diagnostic_or_inline_range(raw: &str) -> (String, Option<u64>, Option<u64>) {
    let mut trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("-->") {
        trimmed = rest.trim();
    }
    if (trimmed.starts_with("https://github.com/") || trimmed.starts_with("https://gitlab.com/"))
        && let Some((_, after_blob)) = trimmed.split_once("/blob/")
        && let Some((_, repo_rel)) = after_blob.split_once('/')
        && !repo_rel.is_empty()
    {
        trimmed = repo_rel;
    }
    if let Some(rest) = trimmed.strip_prefix("File \"")
        && let Some((file_part, after_quote)) = rest.split_once('"')
    {
        let mut parsed_line = None;
        if let Some((_, line_part)) = after_quote.split_once("line ") {
            let digits: String = line_part
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(n) = digits.parse::<u64>()
                && n > 0
            {
                parsed_line = Some(n);
            }
        }
        return (
            file_part.to_owned(),
            parsed_line,
            parsed_line.map(|n| n + 40),
        );
    }
    if let Some((base, frag)) = trimmed.rsplit_once('#')
        && !base.is_empty()
        && let Some(line_spec) = frag.strip_prefix('L').or_else(|| {
            frag.as_bytes()
                .first()
                .is_some_and(u8::is_ascii_digit)
                .then_some(frag)
        })
    {
        let (start_part, end_part) = line_spec.split_once('-').unwrap_or((line_spec, ""));
        let start_digits: String = start_part
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(s) = start_digits.parse::<u64>()
            && s > 0
        {
            let end_clean = end_part.strip_prefix('L').unwrap_or(end_part);
            let end_digits: String = end_clean
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            let e = end_digits.parse::<u64>().ok().filter(|&n| n >= s).unwrap_or(s + 40);
            return (base.to_owned(), Some(s), Some(e));
        }
    }
    if let Some((base, suffix)) = trimmed.split_once(':')
        && base.len() > 1
        && !base.contains("://")
        && suffix.as_bytes().first().is_some_and(u8::is_ascii_digit)
    {
        let numeric_prefix = suffix.split_whitespace().next().unwrap_or(suffix);
        let (first_seg, rest_dash) = numeric_prefix.split_once('-').unwrap_or((numeric_prefix, ""));
        let start_str = first_seg.split(':').next().unwrap_or("");
        if let Ok(s) = start_str.parse::<u64>()
            && s > 0
        {
            let end_str = rest_dash.split(':').next().unwrap_or("");
            let e = end_str.parse::<u64>().ok().filter(|&n| n >= s).unwrap_or(s + 40);
            return (base.to_owned(), Some(s), Some(e));
        }
    }
    (trimmed.to_owned(), None, None)
}

fn value_as_i64_coerced(val: &Value) -> Option<i64> {
    val.as_i64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn value_as_u64_coerced(val: &Value) -> Option<u64> {
    val.as_u64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn value_as_bool_coerced(val: &Value) -> Option<bool> {
    val.as_bool().or_else(|| match val.as_str()?.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    })
}

fn clean_lexical_absolute_path(path: &std::path::Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn sanitize_object_keys(map: &mut serde_json::Map<String, Value>) {
    let dirty_keys: Vec<String> = map
        .keys()
        .filter(|k| {
            let trimmed = k.trim_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'');
            !trimmed.is_empty() && trimmed != k.as_str()
        })
        .cloned()
        .collect();
    for dirty in dirty_keys {
        if let Some(val) = map.remove(&dirty) {
            let clean = dirty
                .trim_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                .to_owned();
            if !map.contains_key(&clean) {
                map.insert(clean, val);
            }
        }
    }
}

fn normalize_single_range_map(
    map: &mut serde_json::Map<String, Value>,
    default_span: u64,
) {
    sanitize_object_keys(map);
    if !map.contains_key("path")
        && let Some(path) = take_first_alias(
            map,
            &[
                "filePath",
                "file_path",
                "filepath",
                "relative_path",
                "relativePath",
                "target_file",
                "targetFile",
                "uri",
                "file",
                "target",
            ],
        )
    {
        map.insert("path".into(), path);
    }
    let mut extracted_start = None;
    let mut extracted_end = None;
    if let Some(raw_path) = map.get("path").and_then(Value::as_str) {
        let (clean_path, es, ee) = parse_diagnostic_or_inline_range(raw_path);
        extracted_start = es;
        extracted_end = ee;
        if es.is_some() && clean_path != raw_path {
            map.insert("path".into(), Value::String(clean_path));
        }
    }
    let explicit_start = map.remove("start").or_else(|| {
        take_first_alias(
            map,
            &[
                "start_line",
                "startLine",
                "start_line_number",
                "startLineNumber",
                "from_line",
                "fromLine",
                "offset",
            ],
        )
    });
    let line_alias = take_first_alias(map, &["line", "line_number", "lineNumber"]);
    let center_alias = take_first_alias(
        map,
        &["around_line", "aroundLine", "center_line", "centerLine"],
    );
    let radius_alias = take_first_alias(
        map,
        &["radius", "context_lines", "contextLines", "context"],
    )
    .and_then(|v| value_as_u64_coerced(&v));
    let mut end = map.remove("end").or_else(|| {
        take_first_alias(
            map,
            &[
                "end_line",
                "endLine",
                "end_line_number",
                "endLineNumber",
                "to_line",
                "toLine",
            ],
        )
    });
    let count_span = take_first_alias(map, &["numLines", "lineCount", "limit"])
        .and_then(|v| value_as_u64_coerced(&v))
        .filter(|&n| n > 0);
    let mut start = explicit_start;
    if let Some(Value::Array(vr)) = take_first_alias(map, &["view_range", "line_range", "lineRange", "lines"])
        && vr.len() == 2
    {
        start = start.or_else(|| vr.first().cloned());
        end = end.or_else(|| vr.get(1).cloned());
    }
    if start.is_none()
        && end.is_none()
        && let Some(center) = center_alias
            .as_ref()
            .or(line_alias.as_ref())
            .and_then(value_as_i64_coerced)
            .filter(|&n| n > 0)
            .map(|n| n as u64)
        && (center_alias.is_some() || radius_alias.is_some())
    {
        let r = radius_alias.unwrap_or(20);
        let s = center.saturating_sub(r).max(1);
        let e = center.saturating_add(r);
        map.insert("start".into(), json!(s));
        map.insert("end".into(), json!(e));
        return;
    }
    start = start.or(line_alias).or(center_alias);
    let raw_s = start.as_ref().and_then(value_as_i64_coerced);
    let raw_e = end.as_ref().and_then(value_as_i64_coerced);
    let mut s = match raw_s {
        Some(n) if n > 0 => n as u64,
        Some(0) => 1,
        _ => extracted_start.unwrap_or(1),
    };
    let mut e = match raw_e {
        Some(-1) => s + 499,
        Some(n) if n > 0 => n as u64,
        _ => count_span
            .map(|c| s + c - 1)
            .or(extracted_end)
            .unwrap_or(s + default_span),
    };
    if s == e + 1 && e >= 20 {
        e = s + default_span;
    } else if s > e && e >= 1 {
        std::mem::swap(&mut s, &mut e);
    }
    map.insert("start".into(), json!(s));
    map.insert("end".into(), json!(e));
}

fn map_grep_type_to_glob(raw: &str) -> Option<String> {
    let lower = raw.trim().trim_start_matches('.').to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let mapped = match lower.as_str() {
        "rs" | "rust" => "*.rs",
        "py" | "python" => "*.py",
        "ts" | "typescript" => "*.{ts,tsx}",
        "tsx" => "*.tsx",
        "js" | "javascript" => "*.{js,jsx}",
        "jsx" => "*.jsx",
        "go" | "golang" => "*.go",
        "java" => "*.java",
        "c" => "*.{c,h}",
        "cpp" | "cxx" | "cc" | "hpp" => "*.{cpp,cc,cxx,h,hpp}",
        "cs" | "csharp" => "*.cs",
        "rb" | "ruby" => "*.rb",
        "md" | "markdown" => "*.md",
        "json" => "*.json",
        "toml" => "*.toml",
        "yaml" | "yml" => "*.{yaml,yml}",
        "sh" | "bash" | "zsh" => "*.sh",
        "sql" => "*.sql",
        "html" | "htm" => "*.html",
        "css" => "*.css",
        "scss" => "*.scss",
        "vue" => "*.vue",
        "svelte" => "*.svelte",
        other if other.bytes().all(|b| b.is_ascii_alphanumeric()) && other.len() <= 12 => {
            return Some(format!("*.{other}"));
        }
        _ => return None,
    };
    Some(mapped.to_owned())
}

/// Normalizes common LLM/Claude argument aliases in-place and returns the effective tool name
/// (e.g. promotes `code_grep` with a positive `radius`/`-C`/`context_lines` to `code_context`).
pub(crate) fn normalize_mcp_argument_aliases<'a>(
    name: &'a str,
    arguments: &mut serde_json::Map<String, Value>,
) -> &'a str {
    let mut effective_name = name;
    sanitize_object_keys(arguments);
    // Strip benign host-injected metadata keys (e.g. Antigravity `toolSummary` forwarded via `call_mcp_tool`)
    // so strict `deny_unknown_fields` deserialization never rejects valid calls.
    for host_meta in ["toolSummary", "tool_summary"] {
        arguments.remove(host_meta);
    }
    // Strip null or empty-string optional parameters commonly emitted by LLMs
    for optional_key in [
        "root",
        "glob",
        "paths",
        "patterns",
        "max_matches_per_file",
        "regex",
        "ignore_case",
        "limit",
        "radius",
        "page",
        "split_ranges",
        "outline",
        "compress",
        "symbol",
    ] {
        if let Some(val) = arguments.get(optional_key)
            && (val.is_null()
                || (matches!(optional_key, "root" | "glob" | "symbol")
                    && val.as_str().is_some_and(|s| s.trim().is_empty()))
                || (optional_key == "patterns"
                    && val.as_array().is_some_and(Vec::is_empty)))
        {
            arguments.remove(optional_key);
        }
    }
    if let Some(raw_glob) = arguments.get("glob").and_then(Value::as_str).map(str::to_owned) {
        let unquoted = crate::query_rewrite::strip_wrapping_quotes(&raw_glob);
        let rewritten = crate::query_rewrite::rewrite_bare_ext_to_glob(unquoted);
        if rewritten != raw_glob && !rewritten.is_empty() {
            arguments.insert("glob".into(), Value::String(rewritten));
        }
    }
    if !arguments.contains_key("root")
        && let Some(root_alias) = take_first_alias(
            arguments,
            &[
                "workspaceRoot",
                "workspace_root",
                "cwd",
                "projectRoot",
                "project_root",
                "repoRoot",
                "repo_root",
            ],
        )
        && root_alias.as_str().is_some_and(|s| !s.trim().is_empty())
    {
        arguments.insert("root".into(), root_alias);
    } else {
        for k in [
            "workspaceRoot",
            "workspace_root",
            "cwd",
            "projectRoot",
            "project_root",
            "repoRoot",
            "repo_root",
        ] {
            arguments.remove(k);
        }
    }
    if matches!(name, "code_grep" | "code_context") {
        let alias_val = take_first_alias(
            arguments,
            &[
                "query",
                "symbol",
                "symbol_name",
                "symbolName",
                "search",
                "search_query",
                "searchQuery",
                "regex_pattern",
                "regexPattern",
                "text",
                "needle",
            ],
        );
        if !arguments.contains_key("pattern")
            && let Some(val) = alias_val
        {
            arguments.insert("pattern".into(), val);
        }
        let regex_alias = take_first_alias(arguments, &["isRegexp", "is_regex", "useRegex", "regexp"]);
        let fixed_alias = take_first_alias(arguments, &["fixed_strings", "fixedStrings", "literal"]);
        if !arguments.contains_key("regex") {
            if let Some(val) = regex_alias {
                arguments.insert("regex".into(), val);
            } else if let Some(b) = fixed_alias.as_ref().and_then(value_as_bool_coerced) {
                arguments.insert("regex".into(), Value::Bool(!b));
            }
        }
        if let Some(b) = arguments.get("regex").and_then(value_as_bool_coerced) {
            arguments.insert("regex".into(), Value::Bool(b));
        }
        let ci_alias = take_first_alias(arguments, &["caseInsensitive", "case_insensitive", "-i"]);
        let cs_alias = arguments.remove("isCaseSensitive");
        if !arguments.contains_key("ignore_case") {
            if let Some(val) = ci_alias {
                arguments.insert("ignore_case".into(), val);
            } else if let Some(cs) = cs_alias.as_ref().and_then(value_as_bool_coerced) {
                arguments.insert("ignore_case".into(), Value::Bool(!cs));
            }
        }
        if let Some(b) = arguments.get("ignore_case").and_then(value_as_bool_coerced) {
            arguments.insert("ignore_case".into(), Value::Bool(b));
        }
        let max_per_file = arguments.remove("maxMatchesPerFile");
        if !arguments.contains_key("max_matches_per_file")
            && let Some(val) = max_per_file
            && !val.is_null()
        {
            arguments.insert("max_matches_per_file".into(), val);
        }
        if let Some(n) = arguments.get("max_matches_per_file").and_then(value_as_i64_coerced) {
            arguments.insert("max_matches_per_file".into(), json!(n.clamp(1, 64)));
        }
        // Claude built-in Grep compatibility: absorb `output_mode`, `type`, `-n`, `multiline`, `case_sensitive`
        // so Claude never abandons CCTX for `bash sed/grep` after a `deny_unknown_fields` error.
        if let Some(cs) = arguments.remove("case_sensitive").or_else(|| arguments.remove("caseSensitive"))
            && !arguments.contains_key("ignore_case")
            && let Some(b) = value_as_bool_coerced(&cs)
        {
            arguments.insert("ignore_case".into(), Value::Bool(!b));
        }
        if let Some(mode_val) = take_first_alias(arguments, &["output_mode", "outputMode"])
            && let Some(mode) = mode_val.as_str()
        {
            match mode.trim().to_ascii_lowercase().as_str() {
                "files_with_matches" | "files" if !arguments.contains_key("max_matches_per_file") => {
                    arguments.insert("max_matches_per_file".into(), json!(1));
                }
                "count" if !arguments.contains_key("limit") => {
                    arguments.insert("limit".into(), json!(20));
                }
                _ => {}
            }
        }
        if let Some(type_val) = take_first_alias(arguments, &["type", "file_type", "fileType"])
            && !arguments.contains_key("glob")
            && let Some(raw_type) = type_val.as_str()
            && let Some(mapped) = map_grep_type_to_glob(raw_type)
        {
            arguments.insert("glob".into(), Value::String(mapped));
        }
        for benign in [
            "-n",
            "line_numbers",
            "lineNumbers",
            "show_line_numbers",
            "showLineNumbers",
            "multiline",
        ] {
            arguments.remove(benign);
        }
        // Auto-promote `code_grep(..., radius > 0 | -C > 0 | context_lines > 0)` to `code_context`
        // so Claude gets 1-turn surrounding context instead of a hard `unknown field radius` failure.
        let radius_alias = take_first_alias(
            arguments,
            &[
                "contextLines",
                "context_lines",
                "context",
                "before_context",
                "after_context",
                "-C",
                "-A",
                "-B",
            ],
        );
        if !arguments.contains_key("radius")
            && let Some(val) = radius_alias
        {
            arguments.insert("radius".into(), val);
        }
        if effective_name == "code_grep" {
            if let Some(r) = arguments.get("radius").and_then(value_as_i64_coerced) {
                if r > 0 {
                    arguments.insert("radius".into(), json!(r.clamp(1, 100)));
                    effective_name = "code_context";
                } else {
                    arguments.remove("radius");
                }
            } else {
                arguments.remove("radius");
            }
        } else if effective_name == "code_context"
            && let Some(r) = arguments.get("radius").and_then(value_as_i64_coerced)
        {
            arguments.insert("radius".into(), json!(r.clamp(0, 100)));
        }
    }
    if matches!(effective_name, "code_files" | "code_grep" | "code_context") {
        let limit_alias =
            take_first_alias(arguments, &["maxResults", "max_results", "head_limit"]);
        if !arguments.contains_key("limit")
            && let Some(val) = limit_alias
        {
            arguments.insert("limit".into(), val);
        }
        if let Some(lim) = arguments.get("limit").and_then(value_as_i64_coerced)
            && lim > 0
        {
            let max_lim = if effective_name == "code_context" { 64 } else { 1000 };
            arguments.insert("limit".into(), json!(lim.clamp(1, max_lim)));
        }
        let glob_alias_keys: &[&str] = if effective_name == "code_context" {
            &[
                "includePattern",
                "include_pattern",
                "filePattern",
                "file_pattern",
                "glob_pattern",
                "globPattern",
                "file_glob",
                "fileGlob",
                "include_glob",
                "includeGlob",
                "include",
                "filter",
                "globs",
            ]
        } else {
            &[
                "includePattern",
                "include_pattern",
                "filePattern",
                "file_pattern",
                "glob_pattern",
                "globPattern",
                "file_glob",
                "fileGlob",
                "include_glob",
                "includeGlob",
                "include",
                "filter",
                "globs",
                "patterns",
            ]
        };
        let glob_alias = take_first_alias(arguments, glob_alias_keys);
        if !arguments.contains_key("glob")
            && let Some(val) = glob_alias
            && (val.as_str().is_some_and(|s| !s.trim().is_empty()) || val.is_array())
        {
            arguments.insert("glob".into(), val);
        }
        if let Some(Value::Array(glob_arr)) = arguments.get("glob").cloned() {
            let parts: Vec<String> = glob_arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if parts.len() == 1 {
                arguments.insert("glob".into(), Value::String(parts[0].clone()));
            } else if parts.len() > 1 {
                arguments.insert("glob".into(), Value::String(format!("{{{}}}", parts.join(","))));
            } else {
                arguments.remove("glob");
            }
        }
    }
    if name == "code_files"
        && !arguments.contains_key("glob")
        && let Some(pattern) = take_first_alias(arguments, &["pattern", "query", "search"])
    {
        arguments.insert("glob".into(), pattern);
    }
    if matches!(name, "code_files" | "code_grep" | "code_context")
        && let Some(raw_glob) = arguments.get("glob").and_then(Value::as_str).map(str::to_owned)
    {
        let mut cleaned_glob = raw_glob.trim().to_owned();
        while cleaned_glob.starts_with("./") && cleaned_glob.len() > 2 {
            cleaned_glob = cleaned_glob[2..].to_owned();
        }
        if !cleaned_glob.contains('{') && cleaned_glob.contains(',') {
            let parts: Vec<&str> = cleaned_glob
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if parts.len() >= 2
                && parts
                    .iter()
                    .all(|p| p.starts_with("*.") || p.starts_with("**/*."))
            {
                let exts: Vec<&str> = parts
                    .iter()
                    .map(|p| p.trim_start_matches("**/").trim_start_matches("*."))
                    .collect();
                cleaned_glob = format!("*.{{{}}}", exts.join(","));
            }
        }
        if cleaned_glob.starts_with('.')
            && cleaned_glob.len() > 1
            && cleaned_glob[1..]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            cleaned_glob = format!("*{cleaned_glob}");
        }
        if cleaned_glob != raw_glob {
            arguments.insert("glob".into(), Value::String(cleaned_glob));
        }
    }
    if matches!(name, "code_files" | "code_grep" | "code_context") {
        let single_path = take_first_alias(
            arguments,
            &[
                "path",
                "file_path",
                "filePath",
                "filepath",
                "relative_path",
                "relativePath",
                "target_file",
                "targetFile",
                "dir",
                "directory",
                "folder",
            ],
        );
        if !arguments.contains_key("paths")
            && let Some(single_path) = single_path
        {
            if single_path.is_string() {
                arguments.insert("paths".into(), Value::Array(vec![single_path]));
            } else if single_path.is_array() {
                arguments.insert("paths".into(), single_path);
            }
        }
    }
    if matches!(name, "code_files" | "code_grep" | "code_context")
        && let Some(Value::Array(paths_arr)) = arguments.get_mut("paths")
    {
        let mut cleaned_paths = Vec::with_capacity(paths_arr.len());
        let mut extracted_glob: Option<String> = None;
        for item in paths_arr.drain(..) {
            if let Some(raw_str) = item.as_str() {
                let trimmed = raw_str.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed.contains(['*', '?', '[', '{']) {
                    if let Some(wild_pos) = trimmed.find(['*', '?', '[', '{'])
                        && let Some(slash) = trimmed[..wild_pos].rfind('/')
                        && slash > 0
                    {
                        let prefix = &trimmed[..slash];
                        if prefix != "." {
                            cleaned_paths.push(Value::String(prefix.to_owned()));
                        }
                    }
                    if extracted_glob.is_none() {
                        extracted_glob = Some(trimmed.to_owned());
                    }
                } else if trimmed.contains(',') && !trimmed.contains('{') {
                    for part in trimmed.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        cleaned_paths.push(Value::String(part.to_owned()));
                    }
                } else {
                    cleaned_paths.push(Value::String(trimmed.to_owned()));
                }
            } else {
                cleaned_paths.push(item);
            }
        }
        if cleaned_paths.len() > 1 {
            let non_hidden: Vec<Value> = cleaned_paths
                .iter()
                .filter(|v| {
                    v.as_str().is_none_or(|p| {
                        !std::path::Path::new(p)
                            .components()
                            .any(|c| c.as_os_str().to_str().is_some_and(|s| s.starts_with('.') && s != "."))
                    })
                })
                .cloned()
                .collect();
            if !non_hidden.is_empty() && non_hidden.len() < cleaned_paths.len() {
                cleaned_paths = non_hidden;
            }
        }
        *paths_arr = cleaned_paths;
        if !arguments.contains_key("glob")
            && let Some(g) = extracted_glob
        {
            arguments.insert("glob".into(), Value::String(g));
        }
    }
    if name == "code_read" {
        if let Some(split_alias) = arguments.remove("splitRanges")
            && !arguments.contains_key("split_ranges")
            && !split_alias.is_null()
        {
            arguments.insert("split_ranges".into(), split_alias);
        }
        if let Some(b) = arguments.get("split_ranges").and_then(value_as_bool_coerced) {
            arguments.insert("split_ranges".into(), Value::Bool(b));
        }
        if let Some(b) = arguments.get("page").and_then(value_as_bool_coerced) {
            arguments.insert("page".into(), Value::Bool(b));
        }
        if !arguments.contains_key("paths")
            && let Some(paths_alias) =
                take_first_alias(arguments, &["files", "targets", "file_paths", "filePaths"])
        {
            arguments.insert("paths".into(), paths_alias);
        }
        if arguments.get("ranges").is_some_and(Value::is_array) {
            // Support Claude's shorthand: top-level `path` shared across `ranges`, or sticky `path`
            // from an earlier range item (e.g. `[{path:"a.rs",start:1,end:40},{start:405,end:440}]`).
            let top_level_path = take_first_alias(
                arguments,
                &[
                    "path",
                    "filePath",
                    "file_path",
                    "filepath",
                    "relative_path",
                    "relativePath",
                    "target_file",
                    "targetFile",
                    "uri",
                    "file",
                    "target",
                ],
            )
            .and_then(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned));
            for stray in ["view_range", "start", "end", "offset", "limit"] {
                arguments.remove(stray);
            }
            if let Some(Value::Array(ranges)) = arguments.get_mut("ranges") {
                let default_span = if ranges.len() > 1 { 79 } else { 119 };
                let mut sticky_path = top_level_path;
                for range in ranges.iter_mut() {
                    if let Some(map) = range.as_object_mut() {
                        normalize_single_range_map(map, default_span);
                        if let Some(p) = map
                            .get("path")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            sticky_path = Some(p.to_owned());
                        } else if let Some(ref fallback_path) = sticky_path {
                            map.insert("path".into(), Value::String(fallback_path.clone()));
                        }
                    }
                }
            }
        } else if let Some(Value::Array(paths)) = arguments.remove("paths") {
            let default_span = if paths.len() > 1 { 79 } else { 119 };
            let mut template = serde_json::Map::new();
            for key in [
                "start",
                "end",
                "start_line",
                "end_line",
                "startLine",
                "endLine",
                "start_line_number",
                "end_line_number",
                "startLineNumber",
                "endLineNumber",
                "from_line",
                "to_line",
                "fromLine",
                "toLine",
                "line",
                "line_number",
                "lineNumber",
                "around_line",
                "aroundLine",
                "center_line",
                "centerLine",
                "radius",
                "context_lines",
                "contextLines",
                "context",
                "offset",
                "numLines",
                "lineCount",
                "limit",
                "view_range",
            ] {
                if let Some(v) = arguments.remove(key) {
                    template.insert(key.into(), v);
                }
            }
            let built: Vec<Value> = paths
                .into_iter()
                .filter_map(|p| p.as_str().map(str::to_owned))
                .filter(|p| !p.trim().is_empty())
                .map(|path| {
                    let mut m = template.clone();
                    m.insert("path".into(), Value::String(path));
                    normalize_single_range_map(&mut m, default_span);
                    Value::Object(m)
                })
                .collect();
            arguments.insert("ranges".into(), Value::Array(built));
        } else if let Some(path) = take_first_alias(
            arguments,
            &[
                "path",
                "filePath",
                "file_path",
                "filepath",
                "relative_path",
                "relativePath",
                "target_file",
                "targetFile",
                "uri",
                "file",
                "target",
            ],
        ) && path.is_string()
        {
            let mut single = serde_json::Map::new();
            single.insert("path".into(), path);
            for key in [
                "start",
                "end",
                "start_line",
                "end_line",
                "startLine",
                "endLine",
                "start_line_number",
                "end_line_number",
                "startLineNumber",
                "endLineNumber",
                "from_line",
                "to_line",
                "fromLine",
                "toLine",
                "line",
                "line_number",
                "lineNumber",
                "around_line",
                "aroundLine",
                "center_line",
                "centerLine",
                "radius",
                "context_lines",
                "contextLines",
                "context",
                "offset",
                "numLines",
                "lineCount",
                "limit",
                "view_range",
            ] {
                if let Some(v) = arguments.remove(key) {
                    single.insert(key.into(), v);
                }
            }
            normalize_single_range_map(&mut single, 119);
            arguments.insert("ranges".into(), Value::Array(vec![Value::Object(single)]));
        } else if let Some(raw_root) = arguments.get("root").and_then(Value::as_str)
            && let cleaned_root = clean_target_candidate(raw_root)
            && cleaned_root.starts_with('/')
            && let Ok(specs) = crate::catalog::load()
        {
            let target = std::path::Path::new(cleaned_root);
            if let Some(spec) = specs
                .iter()
                .filter(|spec| target.starts_with(&spec.root) && target != spec.root)
                .max_by_key(|spec| spec.root.components().count())
                && let Ok(rel) = target.strip_prefix(&spec.root)
                && let Some(rel_str) = rel.to_str()
                && !rel_str.is_empty()
                && (target.is_file()
                    || raw_root.contains('#')
                    || raw_root.contains(':')
                    || arguments.keys().any(|k| {
                        matches!(
                            k.as_str(),
                            "start"
                                | "end"
                                | "start_line"
                                | "end_line"
                                | "startLine"
                                | "endLine"
                                | "line"
                                | "around_line"
                                | "view_range"
                        )
                    }))
            {
                let mut single = serde_json::Map::new();
                let rebuilt_path = if let Some((_, frag)) = raw_root.rsplit_once('#') {
                    format!("{rel_str}#{frag}")
                } else if let Some((_, suffix)) = raw_root.split_once(':')
                    && suffix.as_bytes().first().is_some_and(u8::is_ascii_digit)
                {
                    format!("{rel_str}:{suffix}")
                } else {
                    rel_str.to_owned()
                };
                single.insert("path".into(), Value::String(rebuilt_path));
                for key in [
                    "start",
                    "end",
                    "start_line",
                    "end_line",
                    "startLine",
                    "endLine",
                    "start_line_number",
                    "end_line_number",
                    "startLineNumber",
                    "endLineNumber",
                    "from_line",
                    "to_line",
                    "fromLine",
                    "toLine",
                    "line",
                    "line_number",
                    "lineNumber",
                    "around_line",
                    "aroundLine",
                    "center_line",
                    "centerLine",
                    "radius",
                    "context_lines",
                    "contextLines",
                    "context",
                    "offset",
                    "numLines",
                    "lineCount",
                    "limit",
                    "view_range",
                ] {
                    if let Some(v) = arguments.remove(key) {
                        single.insert(key.into(), v);
                    }
                }
                normalize_single_range_map(&mut single, 119);
                arguments.insert(
                    "root".into(),
                    Value::String(spec.root.to_string_lossy().into_owned()),
                );
                arguments.insert("ranges".into(), Value::Array(vec![Value::Object(single)]));
            }
        }
        if let Some(Value::Array(ranges_arr)) = arguments.get_mut("ranges")
            && ranges_arr.len() > 1
        {
            let mut deduped: Vec<Value> = Vec::with_capacity(ranges_arr.len());
            for item in ranges_arr.drain(..) {
                let is_dup = deduped.iter().any(|existing| {
                    existing.get("path") == item.get("path")
                        && existing.get("start").and_then(Value::as_u64).is_some_and(|es| {
                            item.get("start").and_then(Value::as_u64).is_some_and(|s| es <= s)
                        })
                        && existing.get("end").and_then(Value::as_u64).is_some_and(|ee| {
                            item.get("end").and_then(Value::as_u64).is_some_and(|e| ee >= e)
                        })
                });
                if !is_dup {
                    deduped.push(item);
                }
            }
            deduped.truncate(64);
            *ranges_arr = deduped;
        }
    }
    effective_name
}

fn dispatch_with_root(
    request: Value,
    default_root: &mut Option<PathBuf>,
    client: &mut Option<daemon::Client>,
    allow_connect: bool,
    pending_traces: &mut std::collections::VecDeque<Value>,
) -> Option<Value> {
    if let Value::Array(batch) = request {
        if !crate::ipc_framing::is_valid_jsonrpc_batch_len(batch.len()) {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {"code": -32600, "message": "invalid JSON-RPC batch length"}
            }));
        }
        let mut responses = Vec::with_capacity(batch.len());
        for item in batch {
            if let Some(resp) =
                dispatch_with_root(item, default_root, client, allow_connect, pending_traces)
            {
                responses.push(resp);
            }
        }
        return (!responses.is_empty()).then_some(Value::Array(responses));
    }
    if !crate::ipc_framing::validate_jsonrpc_envelope(&request) {
        return Some(
            json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid JSON-RPC request"}}),
        );
    }
    let id = request.get("id")?.clone();
    if !(id.is_null() || id.is_string() || id.is_i64() || id.is_u64()) {
        return Some(
            json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"request ID must be a string or integer"}}),
        );
    }
    let method = request["method"].as_str()?;
    if !crate::ipc_framing::is_safe_rpc_method(method) {
        return Some(
            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32600,"message":"invalid RPC method"}}),
        );
    }
    let result = match method {
        "initialize" => {
            crate::mcp_session_guard::reset_session_budget_tracker();
            let params = &request["params"];
            let requested_version = params["protocolVersion"].as_str().unwrap_or("");
            let supported_versions = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
            let protocol_version = if supported_versions.contains(&requested_version) {
                requested_version
            } else {
                "2025-06-18"
            };
            let specs = crate::catalog::load().unwrap_or_default();
            let mut init_roots: Vec<PathBuf> = Vec::with_capacity(4);
            for key in ["workspaceFolders", "roots"] {
                if let Some(items) = params[key].as_array() {
                    for item in items {
                        if let Some(raw) = item["uri"]
                            .as_str()
                            .or_else(|| item["path"].as_str())
                            .or_else(|| item.as_str())
                            && let Some(decoded) = decode_mcp_root_candidate(raw)
                            && !init_roots.contains(&decoded)
                        {
                            init_roots.push(decoded);
                        }
                    }
                }
            }
            for key in ["rootUri", "rootPath"] {
                if let Some(raw) = params[key].as_str()
                    && let Some(decoded) = decode_mcp_root_candidate(raw)
                    && !init_roots.contains(&decoded)
                {
                    init_roots.push(decoded);
                }
            }
            if let Some(explicit_root) = init_roots
                .iter()
                .find_map(|cand| normalize_workspace_root_candidate(cand, &specs))
            {
                *default_root = Some(explicit_root);
            }
            let mut warm_candidates: Vec<PathBuf> = Vec::with_capacity(2);
            for cand in &init_roots {
                if let Some(norm) = normalize_workspace_root_candidate(cand, &specs)
                    && !warm_candidates.contains(&norm)
                {
                    warm_candidates.push(norm);
                    if warm_candidates.len() >= 2 {
                        break;
                    }
                }
            }
            if warm_candidates.len() < 2
                && let Some(def) = default_root.as_ref()
                && let Some(norm_def) = normalize_workspace_root_candidate(def, &specs)
                && !warm_candidates.contains(&norm_def)
            {
                warm_candidates.push(norm_def);
            }
            if !warm_candidates.is_empty() && allow_connect {
                let _ = std::thread::Builder::new()
                    .name("cctx-mcp-warm".into())
                    .stack_size(128 * 1024)
                    .spawn(move || {
                        for candidate in warm_candidates {
                            let _ = daemon::send_warm_hint_nonblocking(candidate);
                        }
                    });
            }
            let instruction_root = default_root
                .as_deref()
                .and_then(|def| normalize_workspace_root_candidate(def, &specs));
            let instructions = match current_client_profile() {
                McpClientProfile::Antigravity => {
                    antigravity_instructions(instruction_root.as_deref())
                }
                McpClientProfile::ClaudeCode => {
                    claude_code_instructions(instruction_root.as_deref())
                }
                McpClientProfile::Default => crate::prompt_formula::render(
                    crate::prompt_formula::PromptStyle::from_env().unwrap_or_default(),
                    crate::prompt_formula::PromptTarget::Mcp,
                    instruction_root.as_deref(),
                ),
            };
            Ok(
                json!({"protocolVersion":protocol_version,"capabilities":{"tools":{"listChanged":false}},
                "serverInfo":{"name":"code-context","version":env!("CARGO_PKG_VERSION")},
                "instructions": instructions}),
            )
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools()),
        "tools/call" => {
            let started = Instant::now();
            if client.is_none() && allow_connect {
                *client = daemon::Client::connect_or_start_traced().ok();
            }
            let mut trace = client.as_ref().filter(|c| c.supports_tracing()).map(|_| json!({
                "trace_id":daemon::new_trace_id(),"origin":"mcp",
                "started_unix_ms":daemon::trace_unix_ms(),"completed_unix_ms":null,
                "operation":request["params"]["name"],"root":request["params"]["arguments"]["root"],
                "queue_ms":0.0,"prepare_ms":0.0,"ipc_ms":0.0,"available":true,
                "serialize_ms":0.0,"write_ms":0.0,"total_ms":0.0,"success":false,
                "daemon":null,
            }));
            let outcome = tool_call(
                &request["params"],
                default_root.as_ref(),
                client,
                allow_connect,
                &mut trace,
                pending_traces,
            );
            if let Some(trace) = trace.as_mut() {
                trace["prepare_ms"] = json!(
                    (started.elapsed().as_secs_f64() * 1000.0
                        - trace["ipc_ms"].as_f64().expect("trace IPC time"))
                    .max(0.0)
                );
            }
            let formatting = Instant::now();
            let claude_profile = current_client_profile() == McpClientProfile::ClaudeCode;
            let outcome = if claude_profile {
                outcome.map(|text| claude_compact_result(&request["params"]["name"], text))
            } else {
                outcome
            };
            let mut result = match outcome {
                Ok(mut text) => {
                    if trace.is_some() && !text.is_empty() && !text.ends_with('\n') {
                        text.push('\n');
                    }
                    json!({"content":[{"type":"text","text":text}],"isError":false})
                }
                Err(error) => {
                    let mut text = error.to_string();
                    if trace.is_some() && !text.is_empty() && !text.ends_with('\n') {
                        text.push('\n');
                    }
                    json!({"content":[{"type":"text","text":text}],"isError":true})
                }
            };
            if let Some(mut trace) = trace {
                trace["serialize_ms"] = json!(formatting.elapsed().as_secs_f64() * 1000.0);
                trace["total_ms"] = json!(started.elapsed().as_secs_f64() * 1000.0);
                trace["completed_unix_ms"] = json!(daemon::trace_unix_ms());
                trace["success"] = json!(result["isError"] == false);
                let total_ms = (trace["total_ms"].as_f64().unwrap_or(0.0) * 100.0).round() / 100.0;
                // `cctx usage` only parses `total_ms`; Claude Code keeps the tool name/isError itself.
                let compact_footer = if claude_profile {
                    json!({"total_ms": total_ms})
                } else {
                    json!({
                        "trace_id": trace["trace_id"],
                        "operation": trace["operation"],
                        "success": trace["success"],
                        "total_ms": total_ms,
                    })
                };
                result["content"]
                    .as_array_mut()
                    .expect("tool content")
                    .push(json!({
                        "type":"text","text":format!("CCTX_TRACE {compact_footer}")
                    }));
                result["_meta"] = json!({"cctx_trace":trace});
            }
            Ok(result)
        }
        _ => Err((-32601, "unknown method")),
    };
    Some(match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err((code, message)) => {
            json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
        }
    })
}

fn tool_call(
    params: &Value,
    default_root: Option<&PathBuf>,
    client: &mut Option<daemon::Client>,
    allow_connect: bool,
    trace: &mut Option<Value>,
    pending_traces: &mut std::collections::VecDeque<Value>,
) -> Result<String> {
    let prepare_started = Instant::now();
    let name = params["name"]
        .as_str()
        .ok_or_else(|| invalid("tool name required"))?;
    if ![
        "code_files",
        "code_grep",
        "code_read",
        "code_context",
        "code_status",
        "code_sync",
        "code_workspaces",
    ]
    .contains(&name)
    {
        return Err(invalid("unknown tool").into());
    }
    let mut arguments = params["arguments"]
        .as_object()
        .ok_or_else(|| invalid("arguments must be an object"))?
        .clone();
    let name = normalize_mcp_argument_aliases(name, &mut arguments);
    if let Some(trace) = trace.as_mut() {
        trace["operation"] = json!(name);
    }
    let root = arguments
        .remove("root")
        .map(serde_json::from_value::<PathBuf>)
        .transpose()?
        .map(|p| {
            if p.is_absolute() {
                clean_lexical_absolute_path(&p)
            } else {
                p
            }
        });
    if root.as_ref().is_some_and(|path| !path.is_absolute()) {
        return Err(invalid("root must be absolute when provided").into());
    }
    if name == "code_workspaces" && (!arguments.is_empty() || root.is_some()) {
        return Err(invalid("code_workspaces takes empty arguments").into());
    }
    let root = if name == "code_workspaces" {
        None
    } else {
        let mut resolved = match root {
            Some(explicit_root) => {
                if !explicit_root.exists()
                    && let Some(inferred) = infer_root_from_arguments(&arguments, None)
                {
                    inferred
                } else {
                    explicit_root
                }
            }
            None => infer_root_from_arguments(&arguments, default_root)
                .or_else(|| default_root.cloned())
                .ok_or_else(|| invalid("current directory is not inside a registered workspace"))?,
        };
        if std::fs::metadata(&resolved).is_ok_and(|m| m.is_file()) {
            let canonical_file =
                crate::catalog::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
            let matched_spec = crate::catalog::load()
                .ok()
                .and_then(|specs| {
                    specs
                        .into_iter()
                        .filter(|s| canonical_file.starts_with(&s.root))
                        .max_by_key(|s| s.root.components().count())
                });
            if let Some(spec) = matched_spec
                && let Ok(rel) = canonical_file.strip_prefix(&spec.root)
            {
                let rel_str = rel.to_string_lossy().into_owned();
                if name == "code_read" && !arguments.contains_key("ranges") {
                    arguments.insert(
                        "ranges".into(),
                        json!([{"path": rel_str, "start": 1, "end": 120}]),
                    );
                } else if matches!(name, "code_grep" | "code_context")
                    && !arguments.contains_key("paths")
                {
                    arguments.insert("paths".into(), json!([rel_str]));
                }
                resolved = spec.root;
            } else {
                return Err(invalid(format!(
                    "UNREGISTERED_FILE_ROOT root={}: root must be a registered workspace directory, not a standalone file outside registered workspaces. Use a permitted host read/view tool directly without retrying CCTX.",
                    resolved.display()
                ))
                .into());
            }
        } else {
            let lossy = resolved.to_string_lossy();
            let is_host_scratch = [
                "/.copilot/",
                "/.claude/",
                "/.gemini/",
                "/.vscode/",
                "/.vscode-server/",
            ]
            .iter()
            .any(|seg| lossy.contains(seg) || lossy.ends_with(seg.trim_end_matches('/')));
            if is_host_scratch {
                let is_registered = crate::catalog::load()
                    .ok()
                    .is_some_and(|specs| specs.iter().any(|s| resolved.starts_with(&s.root)));
                if !is_registered {
                    return Err(invalid(format!(
                        "UNREGISTERED_SCRATCH_ROOT root={}: agent session-state/instructions/config directories are outside registered source workspaces. Use permitted host view/grep/glob tools directly; do not retry with CCTX.",
                        resolved.display()
                    ))
                    .into());
                }
            }
        }
        Some(resolved)
    };
    if arguments.contains_key(daemon::TRACE_ARGUMENT)
        || arguments.contains_key(daemon::PREV_TRACE_ARGUMENT)
        || arguments.contains_key(daemon::CALLER_ARGUMENT)
        || arguments.contains_key(daemon::INLINE_BUDGET_ARGUMENT)
    {
        return Err(invalid("reserved internal trace argument").into());
    }
    if !pending_traces.is_empty() {
        let items: Vec<Value> = pending_traces.drain(..).collect();
        arguments.insert(daemon::PREV_TRACE_ARGUMENT.into(), Value::Array(items));
    }
    if client.is_none() && allow_connect {
        *client = Some(daemon::Client::connect_or_start_traced()?);
    }
    let profile = current_client_profile();
    if profile == McpClientProfile::Antigravity
        && name == "code_context"
        && !arguments.contains_key("radius")
    {
        arguments.insert("radius".into(), json!(15));
    }
    let (adaptive_match_cap, inline_budget_hint_value) = if profile == McpClientProfile::Antigravity
    {
        (None, antigravity_inline_budget())
    } else {
        let (session_delivered, session_calls) = if allow_connect {
            let mut guard = crate::mcp_session_guard::session_budget_tracker()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.touch_and_decay_if_idle(Instant::now());
            (guard.delivered_bytes, guard.tool_calls)
        } else {
            (0, 0)
        };
        let cap = if allow_connect {
            crate::mcp_session_guard::maybe_inject_adaptive_match_cap_with_calls(
                name,
                &mut arguments,
                session_delivered,
                session_calls,
            )
        } else {
            None
        };
        let hint = env_inline_budget_override().unwrap_or_else(|| {
            (crate::session_budget::dynamic_tool_inline_budget(
                crate::mcp_session_guard::session_context_fill_ratio_with_calls(
                    session_delivered,
                    session_calls.saturating_add(1),
                ),
            ) as usize)
                .min(crate::inline_budget::TARGET_BUDGET)
        });
        (cap, hint)
    };
    let sync_client_capability_args =
        |args: &mut serde_json::Map<String, Value>, active: &daemon::Client| {
            if active.supports_caller_session()
                && matches!(name, "code_files" | "code_grep" | "code_read" | "code_context")
            {
                args.insert(daemon::CALLER_ARGUMENT.into(), json!(mcp_caller_id()));
            } else {
                args.remove(daemon::CALLER_ARGUMENT);
            }
            if active.supports_inline_budget_hint() && matches!(name, "code_read" | "code_context")
            {
                args.insert(
                    daemon::INLINE_BUDGET_ARGUMENT.into(),
                    json!(inline_budget_hint_value),
                );
            } else {
                args.remove(daemon::INLINE_BUDGET_ARGUMENT);
            }
        };
    if let Some(active) = client.as_ref() {
        sync_client_capability_args(&mut arguments, active);
    }
    if let Some(trace) = trace.as_mut() {
        trace["root"] = json!(root);
        arguments.insert(daemon::TRACE_ARGUMENT.into(), trace["trace_id"].clone());
        trace["prepare_ms"] = json!(prepare_started.elapsed().as_secs_f64() * 1000.0);
    }
    let root_text = root.as_ref().map(|path| path.to_string_lossy().into_owned());
    let mut request = Request {
        root,
        name: name.into(),
        arguments: Value::Object(arguments),
        compact: true,
    };
    let ipc_started = Instant::now();
    if let Some(active_client) = client.as_mut() {
        let raw_result = match active_client.call_raw(&request) {
            Ok(bytes) => Ok(bytes),
            Err(error) if daemon::is_application_error(error.as_ref()) => Err(error),
            Err(first) => {
                *active_client = daemon::Client::connect_or_start_traced().map_err(|reconnect| {
                    invalid(format!(
                        "daemon request failed ({first}); reconnect failed ({reconnect})"
                    ))
                })?;
                if let Some(obj) = request.arguments.as_object_mut() {
                    sync_client_capability_args(obj, active_client);
                }
                active_client.call_raw(&request)
            }
        };
        if let Some(trace) = trace.as_mut() {
            trace["ipc_ms"] = json!(ipc_started.elapsed().as_secs_f64() * 1000.0);
        }
        let raw_bytes = raw_result?;
        let text = if let Some(trace) = trace.as_mut() {
            let expected_id = trace["trace_id"].as_str().expect("generated trace ID");
            let (raw_value, daemon_trace) = daemon::unwrap_trace_raw(&raw_bytes, expected_id)?;
            trace["daemon"] = daemon_trace;
            raw_value.get().to_owned()
        } else {
            String::from_utf8(raw_bytes)?
        };
        if name == "code_status" {
            let mut value: Value = serde_json::from_str(&text)?;
            return finalize_code_status_response(&mut value);
        }
        return Ok(compact_and_fit_inline_session(
            name,
            root_text.as_deref(),
            text,
            adaptive_match_cap,
        ));
    }
    let mut value = daemon::request(&request)?;
    if name == "code_status" {
        return finalize_code_status_response(&mut value);
    }
    if !allow_connect {
        return Ok(compact_and_fit_inline(
            name,
            root_text.as_deref(),
            serde_json::to_string(&value)?,
        ));
    }
    compact_and_fit_inline_value(name, root_text.as_deref(), value, adaptive_match_cap)
}

fn finalize_code_status_response(value: &mut Value) -> Result<String> {
    let object = value
        .as_object_mut()
        .ok_or_else(|| invalid("daemon status is not an object"))?;
    let client_caps = crate::diagnostics::capabilities()?;
    let compact_client = if object.get("capabilities") == Some(&client_caps) {
        json!({
            "executable_sha256": client_caps["executable_sha256"],
            "package_version": client_caps["package_version"],
            "same_as_daemon": true,
        })
    } else {
        client_caps
    };
    object.insert("mcp_client".into(), compact_client);
    compact_code_status_value(value);
    Ok(serde_json::to_string(value)?)
}

pub fn serve_stdio() -> Result<()> {
    #[cfg(unix)]
    {
        struct RawStdin;
        impl std::io::Read for RawStdin {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                loop {
                    let rc = unsafe {
                        libc::read(
                            libc::STDIN_FILENO,
                            buf.as_mut_ptr().cast::<libc::c_void>(),
                            buf.len(),
                        )
                    };
                    if rc >= 0 {
                        return Ok(rc as usize);
                    }
                    let err = std::io::Error::last_os_error();
                    if err.kind() != std::io::ErrorKind::Interrupted {
                        return Err(err);
                    }
                }
            }
        }
        let reader = std::io::BufReader::new(RawStdin);
        serve_inner(reader, std::io::stdout().lock(), Some(|r| r.buffer().is_empty()))
    }
    #[cfg(not(unix))]
    {
        serve(std::io::stdin().lock(), std::io::stdout().lock())
    }
}

pub fn serve<R: BufRead>(input: R, output: impl Write) -> Result<()> {
    serve_inner::<R>(input, output, None)
}

#[cfg(unix)]
struct SelfExecWatch {
    disk_exe: PathBuf,
    self_dev: u64,
    self_ino: u64,
    last_check: Instant,
    disabled: bool,
}

#[cfg(unix)]
impl SelfExecWatch {
    fn capture() -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        if std::env::var_os("CCTX_DISABLE_MCP_REEXEC").is_some() {
            return None;
        }
        let link = std::fs::read_link("/proc/self/exe").ok()?;
        let cleaned = PathBuf::from(
            link.to_string_lossy()
                .trim_end_matches(" (deleted)")
                .to_owned(),
        );
        if !cleaned.is_absolute() {
            return None;
        }
        let self_meta = std::fs::metadata("/proc/self/exe").ok()?;
        Some(Self {
            disk_exe: cleaned,
            self_dev: self_meta.dev(),
            self_ino: self_meta.ino(),
            last_check: Instant::now(),
            disabled: false,
        })
    }

    fn maybe_reexec(
        &mut self,
        default_root: Option<&PathBuf>,
        client: Option<&mut daemon::Client>,
        pending_traces: &mut std::collections::VecDeque<Value>,
        output: &mut impl Write,
    ) {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::os::unix::process::CommandExt;
        if self.disabled || self.last_check.elapsed() < std::time::Duration::from_secs(2) {
            return;
        }
        self.last_check = Instant::now();
        let Ok(disk_meta) = std::fs::metadata(&self.disk_exe) else {
            return;
        };
        if !disk_meta.is_file()
            || disk_meta.permissions().mode() & 0o111 == 0
            || (disk_meta.dev() == self.self_dev && disk_meta.ino() == self.self_ino)
        {
            return;
        }
        flush_pending_traces_opt(client, pending_traces);
        let _ = output.flush();
        let mut cmd = std::process::Command::new(&self.disk_exe);
        cmd.arg("shared-mcp")
            .env("CCTX_MCP_CALLER_ID", mcp_caller_id().to_string());
        if let Some(root) = default_root {
            cmd.env("CCTX_MCP_DEFAULT_ROOT", root);
        }
        let _ = cmd.exec();
        self.disabled = true;
    }
}

#[cfg(unix)]
fn stdin_has_pending_bytes() -> bool {
    let mut avail: libc::c_int = 0;
    let rc = unsafe { libc::ioctl(libc::STDIN_FILENO, libc::FIONREAD, &mut avail) };
    rc == 0 && avail > 0
}

fn serve_inner<R: BufRead>(
    input: R,
    mut output: impl Write,
    _is_buffer_empty: Option<fn(&R) -> bool>,
) -> Result<()> {
    let mut input = input;
    let mut default_root = match std::env::var_os("CCTX_MCP_DEFAULT_ROOT") {
        Some(inherited) => {
            let path = PathBuf::from(inherited);
            Some(crate::catalog::canonicalize(&path).unwrap_or(path))
        }
        None => std::env::current_dir()
            .ok()
            .map(|cwd| crate::catalog::canonicalize(&cwd).unwrap_or(cwd)),
    };
    let mut client: Option<daemon::Client> = None;
    let mut pending_traces: std::collections::VecDeque<Value> =
        std::collections::VecDeque::with_capacity(64);
    let trace_stderr = std::env::var_os("CCTX_TRACE_STDERR").is_some();
    #[cfg(unix)]
    let mut reexec_watch = if _is_buffer_empty.is_some() {
        SelfExecWatch::capture()
    } else {
        None
    };
    let mut bytes = Vec::with_capacity(512);
    let mut out_buf = Vec::with_capacity(4096);
    loop {
        #[cfg(unix)]
        if let (Some(watch), Some(is_empty)) = (reexec_watch.as_mut(), _is_buffer_empty)
            && is_empty(&input)
        {
            let mut ready_input = false;
            loop {
                let mut pfd = libc::pollfd {
                    fd: libc::STDIN_FILENO,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
                if rc >= 0 {
                    ready_input = (pfd.revents & libc::POLLIN) != 0
                        && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) == 0
                        && stdin_has_pending_bytes();
                    break;
                }
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break;
                }
            }
            if ready_input {
                watch.maybe_reexec(
                    default_root.as_ref(),
                    client.as_mut(),
                    &mut pending_traces,
                    &mut output,
                );
            }
        }
        let framing = match crate::mcp::read_mcp_frame(
            &mut input,
            &mut bytes,
            MAX_MESSAGE,
            "MCP input exceeds 1 MiB",
        ) {
            Ok(Some(framing)) => framing,
            Ok(None) => {
                flush_pending_traces_opt(client.as_mut(), &mut pending_traces);
                return Ok(());
            }
            Err(error) => {
                flush_pending_traces_opt(client.as_mut(), &mut pending_traces);
                return Err(error);
            }
        };
        let started = Instant::now();
        let response = match serde_json::from_slice(&bytes) {
            Ok(value) => dispatch_with_root(
                value,
                &mut default_root,
                &mut client,
                true,
                &mut pending_traces,
            ),
            Err(error) => Some(
                json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":error.to_string()}}),
            ),
        };
        if let Some(response) = response {
            let ser_started = Instant::now();
            crate::mcp::encode_mcp_frame(framing, &response, &mut out_buf)?;
            let serialize_ms = ser_started.elapsed().as_secs_f64() * 1000.0;
            let write_started = Instant::now();
            output.write_all(&out_buf)?;
            output.flush()?;
            let write_ms = write_started.elapsed().as_secs_f64() * 1000.0;
            if let Some(mut trace) = response["result"]["_meta"].get("cctx_trace").cloned() {
                trace["serialize_ms"] = json!(
                    trace["serialize_ms"]
                        .as_f64()
                        .expect("trace serialization time")
                        + serialize_ms
                );
                trace["write_ms"] = json!(write_ms);
                trace["total_ms"] = json!(started.elapsed().as_secs_f64() * 1000.0);
                trace["completed_unix_ms"] = json!(daemon::trace_unix_ms());
                if trace_stderr {
                    eprintln!("CCTX_CLIENT_TRACE {trace}");
                }
                if pending_traces.len() >= 64 {
                    pending_traces.pop_front();
                }
                pending_traces.push_back(trace);
            }
            #[cfg(unix)]
            if let (Some(watch), Some(is_empty)) = (reexec_watch.as_mut(), _is_buffer_empty)
                && is_empty(&input)
                && stdin_has_pending_bytes()
            {
                watch.maybe_reexec(
                    default_root.as_ref(),
                    client.as_mut(),
                    &mut pending_traces,
                    &mut output,
                );
            }
        }
    }
}

#[cfg(test)]
mod compact_tests {
    use super::*;

    #[test]
    fn read_limits_scale_with_inline_budget_override() {
        assert_eq!(read_limits_for_budget(None), (150, 8));
        assert_eq!(read_limits_for_budget(Some(4_000)), (150, 8));
        assert_eq!(read_limits_for_budget(Some(20_480)), (400, 20));
        assert_eq!(read_limits_for_budget(Some(crate::inline_budget::MAX_CLIENT_INLINE_BUDGET)), (450, 24));
    }

    #[test]
    fn claude_compaction_groups_matches_and_drops_routine_freshness() {
        let fresh = json!({"basis":"watcher_snapshot","generation":3,"returned_file_check":"metadata","full_disk_verified":false,"notice":"ok"});
        let grep = json!({"matches":[
            {"path":"a.rs","line":1,"text":"x"},{"path":"a.rs","line":4,"text":"y"},{"path":"b.rs","line":2,"text":"z"}],
            "total_matches":3,"truncated":false,"freshness":fresh}).to_string();
        let out: Value = serde_json::from_str(&claude_compact_result(&json!("code_grep"), grep.clone())).unwrap();
        assert_eq!(out["matches"], json!([{"path":"a.rs","hits":[[1,"x"],[4,"y"]]},{"path":"b.rs","hits":[[2,"z"]]}]));
        assert!(out.get("freshness").is_none());
        assert_eq!(out["total_matches"], 3);
        assert!(claude_compact_result(&json!("code_grep"), grep.clone()).len() < grep.len());

        let ctx = json!({"search":{"matches":[{"path":"a.rs","line":60},{"path":"a.rs","line":70}],"total_matches":2},
            "snippets":[],"freshness":{"basis":"watcher_snapshot","full_disk_verified":false,"inventory_capped_files":4,"notice":"capped"}}).to_string();
        let out: Value = serde_json::from_str(&claude_compact_result(&json!("code_context"), ctx)).unwrap();
        assert_eq!(out["search"]["matches"], json!([{"path":"a.rs","lines":[60,70]}]));
        assert_eq!(out["freshness"], json!({"notice":"capped"}), "non-routine notices survive");

        // Source snippets become plain text, with the range, hash and notice kept in the header.
        let read = json!([
            {"path":"a.rs","start":7,"end":8,"sha256":"abc123","lines":["let s = \"x\\n\";","\tok"]},
            {"path":"b.rs","start":1,"end":1,"sha256":"def456","lines":[""],"notice":"EOF: total_lines=1"},
        ]);
        let plain = "=== a.rs:7-8 sha=abc123\nlet s = \"x\\n\";\n\tok\n=== b.rs:1-1 sha=def456 | EOF: total_lines=1\n\n";
        assert_eq!(claude_compact_result(&json!("code_read"), read.to_string()), plain);
        let paged = json!({"snippets":read,"complete":false,"next_ranges":[{"path":"b.rs","start":2,"end":9}]}).to_string();
        let out = claude_compact_result(&json!("code_read"), paged);
        let (meta, body) = out.split_once('\n').unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(meta).unwrap(),
            json!({"complete":false,"next_ranges":[{"path":"b.rs","start":2,"end":9}]})
        );
        assert_eq!(body, plain);
        let extra = json!([{"path":"a.rs","start":1,"end":1,"sha256":"a","lines":["x"],"symbol":"f"}]).to_string();
        assert_eq!(claude_compact_result(&json!("code_read"), extra.clone()), extra, "unknown fields keep JSON");

        // Unknown match fields and non-JSON text pass through untouched.
        let odd = json!({"matches":[{"path":"a.rs","line":1,"text":"x","column":3}]}).to_string();
        assert_eq!(claude_compact_result(&json!("code_grep"), odd.clone()), odd);
        assert_eq!(claude_compact_result(&json!("code_read"), "CACHE_MISS: queued".into()), "CACHE_MISS: queued");
    }

    #[test]
    fn normalizes_and_strips_host_tool_summary_metadata() {
        let mut args = serde_json::Map::from_iter([
            ("root".to_string(), json!("/repo")),
            ("toolSummary".to_string(), json!("Read main.rs")),
            ("tool_summary".to_string(), json!("Read main.rs")),
            (
                "ranges".to_string(),
                json!([{"path": "src/main.rs", "start": 1, "end": 10}]),
            ),
        ]);
        let effective = normalize_mcp_argument_aliases("code_read", &mut args);
        assert_eq!(effective, "code_read");
        assert!(!args.contains_key("toolSummary"));
        assert!(!args.contains_key("tool_summary"));
        assert_eq!(args.get("root"), Some(&json!("/repo")));
    }

    #[test]
    fn claude_code_profile_is_compact_and_host_neutral() {
        let instr = claude_code_instructions(Some(std::path::Path::new("/repo")));
        assert!(instr.contains("root=/repo") && instr.contains("CACHE_MISS"));
        assert!(instr.len() < 600, "claude-code instructions grew: {}", instr.len());
        let default_tools = build_tools_for_profile(McpClientProfile::Default);
        let claude_tools = build_tools_for_profile(McpClientProfile::ClaudeCode);
        let (d, c) = (default_tools["tools"].as_array().unwrap(), claude_tools["tools"].as_array().unwrap());
        assert_eq!(d.len(), c.len());
        for (d, c) in d.iter().zip(c) {
            assert_eq!(d["name"], c["name"]);
            assert_eq!(d["inputSchema"], c["inputSchema"], "schemas must stay identical");
            let desc = c["description"].as_str().unwrap();
            assert!(!desc.contains("cctxNative") && !desc.contains("Editor Chat"), "{desc}");
            assert!(desc.len() <= d["description"].as_str().unwrap().len());
        }
    }

    #[test]
    fn compact_and_fit_elides_medium_subset_and_partial_overlaps_before_budget_trim() {
        // 1. Medium 16-line full-subset overlap (lines 40..55 already read in 1..150) is elided.
        let subset_lines: Vec<String> = (40..=55).map(|i| format!("let v_{i} = {i};")).collect();
        let subset_json = serde_json::to_string(&json!([{
            "path": "src/a.rs",
            "start": 40,
            "end": 55,
            "sha256": "abcdef012345",
            "notice": "OVERLAP_READ: lines 40..55 already read in 1..150 (sha256 unchanged); reuse context",
            "lines": subset_lines,
        }]))
        .unwrap();
        let out_subset = compact_and_fit_inline("code_read", None, subset_json);
        assert!(out_subset.contains("10 unchanged lines (43..52) omitted on exact duplicate read"));
        assert!(!out_subset.contains("let v_48 = 48;"));
        assert!(out_subset.contains("let v_40 = 40;"));
        assert!(out_subset.contains("let v_55 = 55;"));

        // 2. Partial heavy overlap (80..200 where 80..150 was already read): interior 82..148 collapses
        // BEFORE inline budget trimming so 100% of unread tail 151..200 fits inline in one turn!
        let partial_lines: Vec<String> = (80..=200)
            .map(|i| format!("fn line_{i}() {{ let payload = \"{}\"; }}", "x".repeat(48)))
            .collect();
        let partial_json = serde_json::to_string(&json!([{
            "path": "src/big.rs",
            "start": 80,
            "end": 200,
            "sha256": "abcdef012345",
            "notice": "OVERLAP_READ: lines 80..150 already read in 1..150 (sha256 unchanged); reuse context",
            "lines": partial_lines,
        }]))
        .unwrap();
        assert!(partial_json.len() > crate::inline_budget::TARGET_BUDGET);
        let out_partial = compact_and_fit_inline("code_read", None, partial_json);
        assert!(out_partial.len() <= crate::inline_budget::TARGET_BUDGET, "len={}", out_partial.len());
        assert!(out_partial.contains("67 unchanged lines (82..148) already read"));
        assert!(out_partial.contains("fn line_80()"));
        assert!(out_partial.contains("fn line_81()"));
        assert!(out_partial.contains("fn line_149()"));
        assert!(out_partial.contains("fn line_151()"));
        assert!(out_partial.contains("fn line_200()"));
        assert!(!out_partial.contains("fn line_120()"));
    }

    #[test]
    fn fast_path_skips_parse_for_small_short_sha_snippets() {
        let small = serde_json::to_string(&json!([{
            "path": "src/ok.rs",
            "start": 1,
            "end": 2,
            "sha256": "abcdef012345",
            "lines": ["a", "b"],
        }]))
        .unwrap();
        assert!(!has_full_sha256_field(&small));
        assert_eq!(compact_and_fit_inline("code_read", None, small.clone()), small);

        // Multi-snippet <8KiB short-SHA payload must still run DUPLICATE_SNIPPET deduplication.
        let dup_lines: Vec<String> = (1..=10)
            .map(|i| format!("let shared_row_{i} = \"repeated_payload_value_{i}\";"))
            .collect();
        let multi = serde_json::to_string(&json!([
            {
                "path": "src/a.rs",
                "start": 1,
                "end": 10,
                "sha256": "abcdef012345",
                "lines": dup_lines,
            },
            {
                "path": "src/b.rs",
                "start": 1,
                "end": 10,
                "sha256": "fedcba543210",
                "lines": dup_lines,
            }
        ]))
        .unwrap();
        assert!(multi.len() < crate::inline_budget::TARGET_BUDGET);
        let compacted = compact_and_fit_inline("code_read", None, multi);
        assert!(compacted.contains("DUPLICATE_SNIPPET:"), "{compacted}");
        assert!(compacted.contains("6 identical lines omitted"), "{compacted}");
    }

    #[test]
    fn compact_over_budget_read_avoids_inline_truncation() {
        let mut lines: Vec<String> = Vec::new();
        for i in 1..=80 {
            lines.push(format!(
                "fn step_{i}() {{ let val = {i}; }}                                        "
            ));
            lines.push("      ".into());
            lines.push("      ".into());
        }
        for _ in 0..4 {
            lines.push("        }".into());
        }
        for _ in 0..60 {
            lines.push("    // repeated separator comment line for budget compression test".into());
        }
        let payload = serde_json::to_string(&json!([{
            "path": "src/sample.rs",
            "start": 1,
            "end": lines.len(),
            "sha256": "abcdef012345",
            "lines": lines,
        }]))
        .unwrap();
        assert!(payload.len() > crate::inline_budget::TARGET_BUDGET);
        let out = compact_and_fit_inline("code_read", None, payload);
        assert!(
            out.len() <= crate::inline_budget::TARGET_BUDGET,
            "expected compacted read to fit inline without truncation, len={}",
            out.len()
        );
        assert!(!out.contains("\"truncated\":true"), "{out}");
        assert!(out.contains("fn step_80()"), "{out}");
        assert!(out.contains("[x60]"), "{out}");
        assert!(!out.contains("}  [x4]"), "short closing braces must stay verbatim: {out}");
    }

    #[test]
    fn compact_snippets_preserves_inline_whitespace_and_compacts_code_status_tail() {
        let payload = serde_json::to_string(&json!([{
            "path": "src/ws.rs",
            "start": 1,
            "end": 2,
            "sha256": "abcdef012345",
            "lines": ["    let x = 1;    ", "    let y = 2;\t\t"],
        }]))
        .unwrap();
        let out = compact_and_fit_inline("code_read", None, payload);
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed[0]["lines"][0], "    let x = 1;    ");
        assert_eq!(parsed[0]["lines"][1], "    let y = 2;\t\t");

        let mut status = json!({
            "cache": {"hits": 10, "cold_lookup": "verbose text"},
            "performance": {
                "timing_contract": "verbose timing contract",
                "recent_requests": (0..20).map(|i| json!({"id": i})).collect::<Vec<_>>(),
                "recent_clients": (0..15).map(|i| json!({"trace_id": format!("t_{i}")})).collect::<Vec<_>>(),
            }
        });
        compact_code_status_value(&mut status);
        let reqs = status["performance"]["recent_requests"].as_array().unwrap();
        assert_eq!(reqs.len(), 8);
        assert_eq!(reqs[0]["id"], 12);
        assert_eq!(reqs[7]["id"], 19);
        assert!(status["performance"].get("timing_contract").is_none());
        assert!(status["cache"].get("cold_lookup").is_none());
    }

    #[test]
    fn dynamic_session_budget_tightens_under_pressure_and_flags_reread_loop() {
        assert_eq!(
            crate::session_budget::dynamic_tool_inline_budget(
                crate::mcp_session_guard::session_context_fill_ratio(0)
            ),
            7_400
        );
        assert_eq!(
            crate::session_budget::dynamic_tool_inline_budget(
                crate::mcp_session_guard::session_context_fill_ratio(500_000)
            ),
            5_400
        );
        assert_eq!(
            crate::session_budget::dynamic_tool_inline_budget(
                crate::mcp_session_guard::session_context_fill_ratio(650_000)
            ),
            3_600
        );
        let big_lines: Vec<String> = (1..=90)
            .map(|i| format!("fn step_{i}() {{ let val = \"{}\"; }}", "x".repeat(60)))
            .collect();
        let val = json!([{
            "path": "src/tight.rs",
            "start": 1,
            "end": 90,
            "sha256": "abcdef012345",
            "lines": big_lines,
        }]);
        let tight = crate::inline_budget::fit_inline_value_owned_with_budget(
            "code_read",
            None,
            val.clone(),
            3_600,
        )
        .expect("must fit tight 3600B budget");
        assert!(tight.len() <= 3_600, "len={}", tight.len());

        // Live stdio path respects caller target_budget and flags reread loops on 3rd consecutive read
        // using an isolated tracker (zero parallel test global-state race).
        let tight_stdio = compact_and_fit_inline_with_tracker(
            "code_read",
            None,
            serde_json::to_string(&val).unwrap(),
            3_600,
            None,
            None,
        );
        assert!(tight_stdio.len() <= 3_600, "stdio len={}", tight_stdio.len());
        let mut isolated = crate::mcp_session_guard::SessionBudgetTracker::new();
        let small_read = serde_json::to_string(&json!([{
            "path": "src/reread_loop_test.rs",
            "start": 1,
            "end": 2,
            "sha256": "abcdef012345",
            "lines": ["fn a() {}", "fn b() {}"],
        }]))
        .unwrap();
        let _ = compact_and_fit_inline_with_tracker(
            "code_read",
            None,
            small_read.clone(),
            7_399,
            Some(&mut isolated),
            None,
        );
        let _ = compact_and_fit_inline_with_tracker(
            "code_read",
            None,
            small_read.clone(),
            7_399,
            Some(&mut isolated),
            None,
        );
        let third = compact_and_fit_inline_with_tracker(
            "code_read",
            None,
            small_read,
            7_399,
            Some(&mut isolated),
            None,
        );
        assert!(third.contains("REREAD_LOOP:"), "expected REREAD_LOOP on 3rd read: {third}");

        // Over-budget multi-snippet read must not burn SESSION_BUDGET cooldown when paginated.
        let mut nudge_tracker = crate::mcp_session_guard::SessionBudgetTracker::new();
        nudge_tracker.delivered_bytes = 600_000;
        nudge_tracker.tool_calls = 50;
        let big_out = compact_and_fit_inline_with_tracker(
            "code_read",
            None,
            serde_json::to_string(&val).unwrap(),
            3_600,
            Some(&mut nudge_tracker),
            None,
        );
        assert!(big_out.len() <= 3_600, "big_out len={}", big_out.len());
        if big_out.contains("SESSION_BUDGET:") {
            assert_eq!(nudge_tracker.last_compaction_nudge_call, 50);
        } else {
            assert_eq!(nudge_tracker.last_compaction_nudge_call, 0);
        }
    }

    #[test]
    fn session_dedup_does_not_commit_code_context_snippets_dropped_into_next_ranges() {
        let make_lines = |tag: &str| -> Vec<String> {
            (1..=35)
                .map(|i| format!("    let {tag}_line_{i:02} = \"padding_content_for_inline_budget_test_0123456789\";"))
                .collect()
        };
        let multi_ctx = json!({
            "search": {
                "matches": [
                    {"path": "a.rs", "line": 10},
                    {"path": "b.rs", "line": 10},
                    {"path": "c.rs", "line": 10}
                ],
                "total_matches": 3,
                "truncated": false
            },
            "snippets": [
                {"path": "a.rs", "start": 1, "end": 35, "sha256": "aaaaaaaaaaaa", "lines": make_lines("a")},
                {"path": "b.rs", "start": 1, "end": 35, "sha256": "bbbbbbbbbbbb", "lines": make_lines("b")},
                {"path": "c.rs", "start": 1, "end": 35, "sha256": "cccccccccccc", "lines": make_lines("c")}
            ]
        });
        let mut tracker = crate::mcp_session_guard::SessionBudgetTracker::new();
        let call1 = compact_and_fit_inline_with_tracker(
            "code_context",
            None,
            serde_json::to_string(&multi_ctx).unwrap(),
            3_600,
            Some(&mut tracker),
            None,
        );
        let v1: Value = serde_json::from_str(&call1).unwrap();
        assert!(
            v1["next_ranges"].as_array().is_some_and(|arr| !arr.is_empty()),
            "expected tail snippets deferred to next_ranges: {v1}"
        );
        // Follow-up query targeting c.rs (which was dropped into next_ranges) must receive full
        // lines with NO SESSION_DEDUP_SNIPPET elision.
        let c_only = json!({
            "search": {"matches": [{"path": "c.rs", "line": 10}], "total_matches": 1, "truncated": false},
            "snippets": [
                {"path": "c.rs", "start": 1, "end": 35, "sha256": "cccccccccccc", "lines": make_lines("c")}
            ]
        });
        let call2 = compact_and_fit_inline_with_tracker(
            "code_context",
            None,
            serde_json::to_string(&c_only).unwrap(),
            7_399,
            Some(&mut tracker),
            None,
        );
        assert!(
            !call2.contains("SESSION_DEDUP_SNIPPET"),
            "undelivered c.rs snippet must not be elided on first real delivery: {call2}"
        );
        // Repeating c.rs AFTER real intact delivery SHOULD elide non-focus lines.
        let call3 = compact_and_fit_inline_with_tracker(
            "code_context",
            None,
            serde_json::to_string(&c_only).unwrap(),
            7_399,
            Some(&mut tracker),
            None,
        );
        assert!(
            call3.contains("SESSION_DEDUP_SNIPPET"),
            "already-delivered c.rs snippet should elide on repeat: {call3}"
        );
    }
}
