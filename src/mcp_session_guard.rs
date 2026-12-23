//! Per-MCP-session budget tracking, cross-turn `code_context` snippet deduplication,
//! safe boilerplate elision, reread-loop detection, and rate-limited context-cliff nudges.

use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const SESSION_SNIPPET_DEDUP_CAPACITY: usize = 128;
const SESSION_SNIPPET_DEDUP_TTL: Duration = Duration::from_secs(300);
const SESSION_SNIPPET_ESCAPE_TTL: Duration = Duration::from_secs(60);
const SESSION_IDLE_RESET_TTL: Duration = Duration::from_secs(300);
const SESSION_BUDGET_NUDGE_INTERVAL: u32 = 25;

/// Returns `true` for prose/markup/config documents where comment-header or import-block
/// elision could falsely strip headings (`# ...`) or prose lines (`use ...` / `from ...`).
pub(crate) fn is_non_code_doc_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [
        ".md", ".mdx", ".txt", ".rst", ".adoc", ".toml", ".yaml", ".yml", ".json", ".csv",
        ".ini", ".cfg",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

/// Per-MCP-session cumulative delivered bytes, cross-turn `code_context` dedup state, and reread state.
pub(crate) struct SessionBudgetTracker {
    pub(crate) delivered_bytes: u64,
    last_read_path: String,
    consecutive_same_file_reads: u32,
    pub(crate) tool_calls: u32,
    pub(crate) last_compaction_nudge_call: u32,
    pub(crate) last_activity: Instant,
    context_snippets: VecDeque<(u64, Instant)>,
    recent_elided_snippets: VecDeque<(u64, Instant)>,
    ttl_dedup_hits: u64,
    ttl_dedup_total: u64,
}

impl SessionBudgetTracker {
    pub(crate) fn new() -> Self {
        Self {
            delivered_bytes: 0,
            last_read_path: String::new(),
            consecutive_same_file_reads: 0,
            tool_calls: 0,
            last_compaction_nudge_call: 0,
            last_activity: Instant::now(),
            context_snippets: VecDeque::with_capacity(SESSION_SNIPPET_DEDUP_CAPACITY),
            recent_elided_snippets: VecDeque::with_capacity(SESSION_SNIPPET_DEDUP_CAPACITY),
            ttl_dedup_hits: 0,
            ttl_dedup_total: 0,
        }
    }

    pub(crate) fn reset(&mut self, now: Instant) {
        self.delivered_bytes = 0;
        self.last_read_path.clear();
        self.consecutive_same_file_reads = 0;
        self.tool_calls = 0;
        self.last_compaction_nudge_call = 0;
        self.last_activity = now;
        self.context_snippets.clear();
        self.recent_elided_snippets.clear();
        self.ttl_dedup_hits = 0;
        self.ttl_dedup_total = 0;
    }

    /// Resets accumulated session pressure after an idle boundary (>= 5 min) so new threads
    /// or post-compaction work sharing a long-lived `shared-mcp` stdio process start fresh.
    pub(crate) fn touch_and_decay_if_idle(&mut self, now: Instant) -> bool {
        if now.saturating_duration_since(self.last_activity) >= SESSION_IDLE_RESET_TTL {
            self.reset(now);
            return true;
        }
        self.last_activity = now;
        false
    }

    pub(crate) fn ttl_reuse_ratio(&self) -> f64 {
        if self.ttl_dedup_total == 0 {
            0.0
        } else {
            self.ttl_dedup_hits as f64 / self.ttl_dedup_total as f64
        }
    }

    fn evict_expired_context_snippets(&mut self, now: Instant) {
        while let Some((_, ts)) = self.context_snippets.front() {
            if now.saturating_duration_since(*ts) > SESSION_SNIPPET_DEDUP_TTL {
                self.context_snippets.pop_front();
            } else {
                break;
            }
        }
        while let Some((_, ts)) = self.recent_elided_snippets.front() {
            if now.saturating_duration_since(*ts) > SESSION_SNIPPET_ESCAPE_TTL {
                self.recent_elided_snippets.pop_front();
            } else {
                break;
            }
        }
    }

    /// Commits a delivered snippet hash to the back of `context_snippets`, preserving monotonic
    /// FIFO timestamp ordering for `pop_front()` TTL eviction and clearing any consumed escape entry.
    pub(crate) fn commit_context_snippet_hash(&mut self, h: u64, now: Instant) {
        self.evict_expired_context_snippets(now);
        if let Some(pos) = self
            .recent_elided_snippets
            .iter()
            .position(|(eh, _)| *eh == h)
        {
            self.recent_elided_snippets.remove(pos);
        }
        if let Some(cpos) = self.context_snippets.iter().position(|(eh, _)| *eh == h) {
            self.context_snippets.remove(cpos);
        }
        if self.context_snippets.len() >= SESSION_SNIPPET_DEDUP_CAPACITY {
            self.context_snippets.pop_front();
        }
        self.context_snippets.push_back((h, now));
    }

    /// Checks whether a `code_context` snippet should be elided without prematurely committing
    /// unseen/escape-hatch hashes before `fit_inline_value_owned_with_budget` decides which snippets
    /// are actually delivered (vs. deferred into `next_ranges`).
    pub(crate) fn check_context_snippet_pending(
        &mut self,
        key: &str,
        now: Instant,
    ) -> (bool, Option<u64>) {
        self.evict_expired_context_snippets(now);
        let h = crate::snippet_dedup::snippet_exact_hash64(key);
        self.ttl_dedup_total = self.ttl_dedup_total.saturating_add(1);
        // One-shot escape hatch: if the caller repeats an elided snippet within 60s
        // (e.g., right after host context compaction), serve full lines once and refresh TTL
        // only once the snippet is actually delivered intact.
        if self
            .recent_elided_snippets
            .iter()
            .any(|(eh, _)| *eh == h)
        {
            return (false, Some(h));
        }
        let seen_within_ttl = self.context_snippets.iter().any(|(eh, _)| *eh == h);
        if seen_within_ttl {
            self.ttl_dedup_hits = self.ttl_dedup_hits.saturating_add(1);
            if let Some(pos) = self
                .recent_elided_snippets
                .iter()
                .position(|(eh, _)| *eh == h)
            {
                self.recent_elided_snippets.remove(pos);
            }
            if self.recent_elided_snippets.len() >= SESSION_SNIPPET_DEDUP_CAPACITY {
                self.recent_elided_snippets.pop_front();
            }
            self.recent_elided_snippets.push_back((h, now));
            return (true, None);
        }
        (false, Some(h))
    }

    #[cfg(test)]
    pub(crate) fn record_context_snippet(&mut self, key: &str, now: Instant) -> bool {
        let (elided, pending) = self.check_context_snippet_pending(key, now);
        if let Some(h) = pending {
            self.commit_context_snippet_hash(h, now);
        }
        elided
    }

    pub(crate) fn should_nudge_now(&self) -> bool {
        crate::session_budget::should_trigger_compaction(
            estimated_session_tokens(self.delivered_bytes, self.tool_calls),
            180_000,
            self.tool_calls,
        ) && (self.last_compaction_nudge_call == 0
            || self
                .tool_calls
                .saturating_sub(self.last_compaction_nudge_call)
                >= SESSION_BUDGET_NUDGE_INTERVAL)
    }
}

pub(crate) fn session_budget_tracker() -> &'static Mutex<SessionBudgetTracker> {
    static TRACKER: OnceLock<Mutex<SessionBudgetTracker>> = OnceLock::new();
    TRACKER.get_or_init(|| Mutex::new(SessionBudgetTracker::new()))
}

pub(crate) fn reset_session_budget_tracker() {
    let mut guard = session_budget_tracker()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.reset(Instant::now());
}

/// Surfaces an explicit `inline_notice` whenever adaptive `max_matches_per_file` capping
/// was injected so callers are never silently missing per-file matches with `truncated: false`.
pub(crate) fn annotate_adaptive_match_cap_notice(parsed: &mut Value, cap: usize) -> bool {
    let Some(obj) = parsed.as_object_mut() else {
        return false;
    };
    let matches_arr = obj
        .get("matches")
        .and_then(Value::as_array)
        .or_else(|| {
            obj.get("search")
                .and_then(|s| s.get("matches"))
                .and_then(Value::as_array)
        });
    let mut per_file_counts: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::new();
    let hit_cap = matches_arr.is_some_and(|arr| {
        arr.iter().any(|m| {
            let Some(p) = m.get("path").and_then(Value::as_str) else {
                return false;
            };
            let c = per_file_counts.entry(p).or_insert(0);
            *c += 1;
            *c >= cap
        })
    });
    if !hit_cap {
        return false;
    }
    let tip = format!(
        "ADAPTIVE_MATCH_CAP: max_matches_per_file={cap} applied under session budget pressure; pass explicit max_matches_per_file to see all matches"
    );
    let already = obj
        .get("inline_notice")
        .and_then(Value::as_str)
        .is_some_and(|s| s.contains("ADAPTIVE_MATCH_CAP:"));
    if already {
        return false;
    }
    match obj
        .get("inline_notice")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        Some(existing) => {
            obj.insert(
                "inline_notice".into(),
                Value::String(format!("{existing} | {tip}")),
            );
        }
        None => {
            obj.insert("inline_notice".into(), Value::String(tip));
        }
    }
    true
}

/// Estimates total session context tokens from cumulative MCP payload bytes plus non-MCP turn
/// overhead (base system prefix ~16K tokens + ~1.5K tokens per tool call for reasoning, prose,
/// edits, and other tool outputs). When `tool_calls == 0`, returns pure `delivered_bytes / 4`.
pub(crate) fn estimated_session_tokens(delivered_bytes: u64, tool_calls: u32) -> u64 {
    let source_tokens = delivered_bytes / 4;
    if tool_calls == 0 {
        source_tokens
    } else {
        16_000u64
            .saturating_add(source_tokens)
            .saturating_add(u64::from(tool_calls).saturating_mul(1_500))
    }
}

#[cfg(test)]
pub(crate) fn session_context_fill_ratio(delivered_bytes: u64) -> f64 {
    session_context_fill_ratio_with_calls(delivered_bytes, 0)
}

pub(crate) fn session_context_fill_ratio_with_calls(
    delivered_bytes: u64,
    tool_calls: u32,
) -> f64 {
    let est_tokens = estimated_session_tokens(delivered_bytes, tool_calls);
    crate::session_budget::context_window_fill_ratio(est_tokens, 180_000)
}

/// Injects an adaptive `max_matches_per_file` cap on `code_grep`/`code_context` when session
/// context fill reaches 55%+ and the caller did not specify an explicit per-file cap.
#[cfg(test)]
pub(crate) fn maybe_inject_adaptive_match_cap(
    name: &str,
    arguments: &mut Map<String, Value>,
    delivered_bytes: u64,
) -> Option<usize> {
    maybe_inject_adaptive_match_cap_with_calls(name, arguments, delivered_bytes, 0)
}

pub(crate) fn maybe_inject_adaptive_match_cap_with_calls(
    name: &str,
    arguments: &mut Map<String, Value>,
    delivered_bytes: u64,
    tool_calls: u32,
) -> Option<usize> {
    if !matches!(name, "code_grep" | "code_context")
        || arguments.contains_key("max_matches_per_file")
    {
        return None;
    }
    let fill_ratio = session_context_fill_ratio_with_calls(delivered_bytes, tool_calls);
    if fill_ratio < 0.55 {
        return None;
    }
    let cap = crate::session_budget::adaptive_max_matches_per_file(fill_ratio);
    arguments.insert("max_matches_per_file".into(), json!(cap));
    Some(cap)
}

/// Elides verbose license headers (`start == 1`) and long consecutive import blocks (`> 8L`)
/// inside wide, over-budget code-file `code_read` snippets (skips docs/config and targeted header reads `end <= 80`).
pub(crate) fn elide_over_budget_read_boilerplate(
    path: &str,
    start_line: u64,
    end_line: u64,
    lines: &mut Vec<Value>,
) -> bool {
    let orig_len = lines.len();
    if orig_len < 16 || end_line <= 80 || is_non_code_doc_path(path) {
        return false;
    }
    let raw_strings: Vec<String> = lines
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if raw_strings.len() != orig_len
        || raw_strings.iter().any(|l| l.starts_with("... ["))
    {
        return false;
    }
    let after_license = if start_line == 1 {
        crate::snippet_dedup::elide_license_header(&raw_strings)
    } else {
        raw_strings
    };
    let after_imports = crate::snippet_dedup::elide_long_import_block(&after_license);
    if after_imports.len() < orig_len {
        *lines = after_imports.into_iter().map(Value::String).collect();
        return true;
    }
    false
}

pub(crate) fn note_reread_loop_with_tracker(
    tracker: &mut SessionBudgetTracker,
    name: &str,
    parsed: &mut Value,
    target_budget: usize,
) -> bool {
    if name != "code_read" {
        return false;
    }
    let len_before = crate::inline_budget::json_value_len(parsed);
    let snippets_opt = if parsed.is_array() {
        parsed.as_array_mut()
    } else {
        parsed.get_mut("snippets").and_then(Value::as_array_mut)
    };
    let Some(snippets) = snippets_opt else {
        return false;
    };
    if snippets.len() != 1 {
        return false;
    }
    let Some(obj) = snippets[0].as_object_mut() else {
        return false;
    };
    let already_outline = obj
        .get("notice")
        .and_then(Value::as_str)
        .is_some_and(|n| n.contains("OUTLINE_MODE") || n.contains("REREAD_LOOP"));
    if already_outline {
        return false;
    }
    let Some(path) = obj.get("path").and_then(Value::as_str).map(str::to_owned) else {
        return false;
    };
    if tracker.last_read_path == path {
        tracker.consecutive_same_file_reads = tracker.consecutive_same_file_reads.saturating_add(1);
    } else {
        tracker.last_read_path = path;
        tracker.consecutive_same_file_reads = 1;
    }
    let streak = tracker.consecutive_same_file_reads;
    if !crate::session_budget::is_reread_loop(streak, 3) {
        return false;
    }
    const LOOP_TIP: &str =
        "REREAD_LOOP: same file read repeatedly; use outline=true, symbol=\"...\", or batch ranges.";
    // Never push an under-budget response over `target_budget` solely to attach a reread tip.
    if len_before <= target_budget
        && len_before.saturating_add(LOOP_TIP.len() + 24) > target_budget
    {
        return false;
    }
    match obj.get("notice").and_then(Value::as_str).map(str::to_owned) {
        Some(existing) => {
            obj.insert(
                "notice".into(),
                Value::String(format!("{existing} | {LOOP_TIP}")),
            );
        }
        None => {
            obj.insert("notice".into(), Value::String(LOOP_TIP.into()));
        }
    }
    true
}

#[derive(Debug, Clone)]
pub(crate) struct PendingContextSnippet {
    pub(crate) path: String,
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) short_sha: String,
    pub(crate) orig_lines: usize,
    pub(crate) hash64: u64,
}

/// Commits only `PendingContextSnippet` entries that survived `fit_inline_value_owned_with_budget`
/// intact (neither dropped into `next_ranges` nor line-truncated). When `delivered_json` is `None`,
/// no inline trimming occurred and all pending entries are committed directly.
pub(crate) fn commit_delivered_context_snippets(
    tracker: &mut SessionBudgetTracker,
    pending: &[PendingContextSnippet],
    delivered_json: Option<&str>,
    now: Instant,
) {
    if pending.is_empty() {
        return;
    }
    let Some(raw) = delivered_json else {
        for p in pending {
            tracker.commit_context_snippet_hash(p.hash64, now);
        }
        return;
    };
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    let Some(snippets) = val.get("snippets").and_then(Value::as_array) else {
        return;
    };
    for p in pending {
        let delivered_intact = snippets.iter().any(|s| {
            s.get("path").and_then(Value::as_str) == Some(p.path.as_str())
                && s.get("start").and_then(Value::as_u64) == Some(p.start)
                && s.get("end").and_then(Value::as_u64) == Some(p.end)
                && s.get("sha256")
                    .and_then(Value::as_str)
                    .is_some_and(|sha| sha.starts_with(p.short_sha.as_str()))
                && s.get("lines")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.len() == p.orig_lines)
        });
        if delivered_intact {
            tracker.commit_context_snippet_hash(p.hash64, now);
        }
    }
}

/// Applies safe boilerplate elision (`license` + long `import` blocks) and cross-turn TTL+sha256
/// exact deduplication to `code_context` snippets, returning pending hashes to commit only after
/// inline budget fitting confirms delivery.
pub(crate) fn apply_session_context_dedup_staged(
    tracker: &mut SessionBudgetTracker,
    name: &str,
    parsed: &mut Value,
    now: Instant,
) -> (bool, Vec<PendingContextSnippet>) {
    if name != "code_context" {
        return (false, Vec::new());
    }
    let mut matched_lines_by_path: std::collections::HashMap<String, Vec<u64>> =
        std::collections::HashMap::new();
    if let Some(matches) = parsed
        .get("search")
        .and_then(|s| s.get("matches"))
        .and_then(Value::as_array)
    {
        for m in matches {
            if let (Some(p), Some(ln)) = (
                m.get("path").and_then(Value::as_str),
                m.get("line").and_then(Value::as_u64),
            ) {
                matched_lines_by_path
                    .entry(p.to_owned())
                    .or_default()
                    .push(ln);
            }
        }
    }
    let Some(snippets) = parsed.get_mut("snippets").and_then(Value::as_array_mut) else {
        return (false, Vec::new());
    };
    let mut modified = false;
    let mut pending: Vec<PendingContextSnippet> = Vec::new();
    for item in snippets.iter_mut() {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let start = obj.get("start").and_then(Value::as_u64).unwrap_or(1);
        let end = obj.get("end").and_then(Value::as_u64).unwrap_or(start);
        let short_sha = obj
            .get("sha256")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let existing_notice = obj
            .get("notice")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let already_elided = existing_notice.contains("DUPLICATE_SNIPPET")
            || existing_notice.contains("SESSION_DEDUP_SNIPPET")
            || existing_notice.contains("OVERLAP_READ");
        let is_doc_file = is_non_code_doc_path(&path);
        let path_matches = matched_lines_by_path.get(&path);

        if let Some(lines) = obj.get_mut("lines").and_then(Value::as_array_mut) {
            let expected_span = end.saturating_sub(start).saturating_add(1) as usize;
            if !already_elided && !is_doc_file && lines.len() == expected_span && lines.len() >= 12 {
                let raw_strings: Vec<String> = lines
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                if raw_strings.len() == lines.len() {
                    let match_in_license = path_matches.is_some_and(|lns| {
                        lns.iter().any(|&ln| ln >= start && ln < start.saturating_add(40))
                    });
                    let after_license = if start == 1 && !match_in_license {
                        crate::snippet_dedup::elide_license_header(&raw_strings)
                    } else {
                        raw_strings.clone()
                    };
                    let match_on_import = path_matches.is_some_and(|lns| {
                        lns.iter().any(|&ln| {
                            ln >= start
                                && (ln - start) < raw_strings.len() as u64
                                && {
                                    let t = raw_strings[(ln - start) as usize].trim();
                                    t.starts_with("use ")
                                        || t.starts_with("import ")
                                        || t.starts_with("from ")
                                }
                        })
                    });
                    let after_imports = if match_on_import {
                        after_license
                    } else {
                        crate::snippet_dedup::elide_long_import_block(&after_license)
                    };
                    if after_imports.len() < lines.len() {
                        *lines = after_imports.into_iter().map(Value::String).collect();
                        modified = true;
                    }
                }
            }
            if !already_elided && !short_sha.is_empty() && lines.len() >= 10 {
                let mut focus_lines: Vec<u64> = path_matches
                    .map(|lns| {
                        lns.iter()
                            .copied()
                            .filter(|&ln| ln >= start && ln <= end)
                            .collect()
                    })
                    .unwrap_or_default();
                focus_lines.sort_unstable();
                focus_lines.dedup();
                let focus_sig = focus_lines
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                let joined: String = lines
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n");
                let dedup_key =
                    format!("{path}\0{start}\0{end}\0{short_sha}\0{focus_sig}\0{joined}");
                let (should_elide, pending_hash) =
                    tracker.check_context_snippet_pending(&dedup_key, now);
                if let Some(h) = pending_hash {
                    pending.push(PendingContextSnippet {
                        path: path.clone(),
                        start,
                        end,
                        short_sha: short_sha.clone(),
                        orig_lines: lines.len(),
                        hash64: h,
                    });
                }
                if should_elide {
                    let keep = 2usize;
                    let orig_count = lines.len();
                    let exact_span = orig_count == expected_span;
                    let mut keep_mask = vec![false; orig_count];
                    for flag in keep_mask.iter_mut().take(keep.min(orig_count)) {
                        *flag = true;
                    }
                    for flag in keep_mask
                        .iter_mut()
                        .skip(orig_count.saturating_sub(keep))
                    {
                        *flag = true;
                    }
                    // Always preserve every matched focus line (+/- 1 line) verbatim so
                    // cross-turn dedup never strips the match the caller searched for.
                    if exact_span {
                        for &ln in &focus_lines {
                            if ln >= start && ln <= end {
                                let rel = (ln - start) as usize;
                                let lo = rel.saturating_sub(1);
                                let hi = (rel + 1).min(orig_count - 1);
                                for flag in &mut keep_mask[lo..=hi] {
                                    *flag = true;
                                }
                            }
                        }
                    } else if !focus_lines.is_empty() {
                        // Line indices shifted due to earlier boilerplate elision: skip stubbing
                        // rather than risking deletion of matched lines.
                        keep_mask.fill(true);
                    }
                    let mut rebuilt: Vec<Value> = Vec::with_capacity(orig_count);
                    let mut omitted_any = false;
                    let mut idx = 0usize;
                    while idx < orig_count {
                        if keep_mask[idx] {
                            rebuilt.push(lines[idx].clone());
                            idx += 1;
                            continue;
                        }
                        let gap_start = idx;
                        while idx < orig_count && !keep_mask[idx] {
                            idx += 1;
                        }
                        let gap_len = idx - gap_start;
                        if gap_len >= 3 {
                            let span_label = if exact_span {
                                format!(
                                    "({}..{})",
                                    start.saturating_add(gap_start as u64),
                                    start.saturating_add((idx - 1) as u64)
                                )
                            } else {
                                format!("within {start}..{end}")
                            };
                            rebuilt.push(json!(format!(
                                "... [{gap_len} unchanged lines {span_label} already delivered earlier in this session; sha256={short_sha} — reuse prior context] ..."
                            )));
                            omitted_any = true;
                        } else {
                            for line in &lines[gap_start..idx] {
                                rebuilt.push(line.clone());
                            }
                        }
                    }
                    if omitted_any {
                        *lines = rebuilt;
                        let tip = "SESSION_DEDUP_SNIPPET: identical code_context block already delivered in this session (retry once for full lines)";
                        let merged = if existing_notice.is_empty() {
                            tip.to_owned()
                        } else {
                            format!("{existing_notice} | {tip}")
                        };
                        obj.insert("notice".into(), Value::String(merged));
                        modified = true;
                    }
                }
            }
        }
    }
    (modified, pending)
}

/// Immediate-commit wrapper for tests/callers that do not perform post-dedup inline trimming.
#[cfg(test)]
pub(crate) fn apply_session_context_dedup_and_boilerplate(
    tracker: &mut SessionBudgetTracker,
    name: &str,
    parsed: &mut Value,
    now: Instant,
) -> bool {
    let (modified, pending) = apply_session_context_dedup_staged(tracker, name, parsed, now);
    commit_delivered_context_snippets(tracker, &pending, None, now);
    modified
}

/// Emits a concise, rate-limited 1-line `SESSION_BUDGET` nudge on JSON object responses and
/// top-level `code_read` snippet arrays when cumulative volume or call count crosses threshold.
pub(crate) fn apply_session_budget_nudge(
    tracker: &mut SessionBudgetTracker,
    parsed: &mut Value,
) -> bool {
    if !tracker.should_nudge_now() {
        return false;
    }
    let fill = session_context_fill_ratio_with_calls(tracker.delivered_bytes, tracker.tool_calls);
    let waste = tracker.ttl_reuse_ratio();
    let grade = crate::session_budget::session_efficiency_grade(1.0, 1.0 - (fill * 0.2), waste);
    let tip = format!(
        "SESSION_BUDGET: fill~{}%, calls={}, grade={} — consider `cctx journal record` + compact before 200K cliff",
        (fill * 100.0).round() as u32,
        tracker.tool_calls,
        grade
    );
    if let Some(obj) = parsed.as_object_mut() {
        let already = obj
            .get("inline_notice")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("SESSION_BUDGET:"));
        if already {
            return false;
        }
        tracker.last_compaction_nudge_call = tracker.tool_calls;
        match obj
            .get("inline_notice")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            Some(existing) => {
                obj.insert(
                    "inline_notice".into(),
                    Value::String(format!("{existing} | {tip}")),
                );
            }
            None => {
                obj.insert("inline_notice".into(), Value::String(tip));
            }
        }
        return true;
    }
    if let Some(last_obj) = parsed
        .as_array_mut()
        .and_then(|arr| arr.last_mut())
        .and_then(Value::as_object_mut)
    {
        let already = last_obj
            .get("notice")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("SESSION_BUDGET:"));
        if already {
            return false;
        }
        tracker.last_compaction_nudge_call = tracker.tool_calls;
        match last_obj
            .get("notice")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            Some(existing) => {
                last_obj.insert(
                    "notice".into(),
                    Value::String(format!("{existing} | {tip}")),
                );
            }
            None => {
                last_obj.insert("notice".into(), Value::String(tip));
            }
        }
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_context_dedup_boilerplate_and_budget_nudge_behave_safely() {
        let mut tracker = SessionBudgetTracker::new();
        let now = Instant::now();
        let mut ctx_lines = vec![
            "// Copyright 2026 Example Corp".to_string(),
            "// Licensed under the Apache License, Version 2.0".to_string(),
            "// SPDX-License-Identifier: Apache-2.0".to_string(),
            "// Line 4 of license comment".to_string(),
            "// Line 5 of license comment".to_string(),
        ];
        for i in 1..=10 {
            ctx_lines.push(format!("use crate::mod_{i}::Item{i};"));
        }
        for i in 1..=10 {
            ctx_lines.push(format!("pub fn work_{i}() -> usize {{ {i} }}"));
        }
        let mut first = json!({
            "search": {"matches": [], "total_matches": 1, "truncated": false},
            "snippets": [{
                "path": "src/demo.rs",
                "start": 1,
                "end": 25,
                "sha256": "aaa111222333",
                "lines": ctx_lines,
            }]
        });
        assert!(apply_session_context_dedup_and_boilerplate(
            &mut tracker,
            "code_context",
            &mut first,
            now
        ));
        let first_lines = first["snippets"][0]["lines"].as_array().unwrap();
        assert!(
            first_lines
                .iter()
                .any(|l| l.as_str().is_some_and(|s| s.contains("license header lines omitted"))),
            "expected license header elision: {first_lines:?}"
        );
        assert!(
            first_lines
                .iter()
                .any(|l| l.as_str().is_some_and(|s| s.contains("import lines omitted"))),
            "expected long import elision: {first_lines:?}"
        );

        // Second identical code_context within TTL is cross-turn stubbed.
        let mut second = json!({
            "search": {"matches": [], "total_matches": 1, "truncated": false},
            "snippets": [{
                "path": "src/demo.rs",
                "start": 1,
                "end": 25,
                "sha256": "aaa111222333",
                "lines": ctx_lines,
            }]
        });
        assert!(apply_session_context_dedup_and_boilerplate(
            &mut tracker,
            "code_context",
            &mut second,
            now + Duration::from_secs(30)
        ));
        assert!(
            second["snippets"][0]["notice"]
                .as_str()
                .is_some_and(|s| s.contains("SESSION_DEDUP_SNIPPET")),
            "expected cross-turn dedup notice: {second}"
        );

        // Different sha256 (file edited) is NOT falsely deduped.
        let mut edited = json!({
            "search": {"matches": [], "total_matches": 1, "truncated": false},
            "snippets": [{
                "path": "src/demo.rs",
                "start": 1,
                "end": 25,
                "sha256": "bbb444555666",
                "lines": ctx_lines,
            }]
        });
        let _ = apply_session_context_dedup_and_boilerplate(
            &mut tracker,
            "code_context",
            &mut edited,
            now + Duration::from_secs(35),
        );
        assert!(
            edited["snippets"][0].get("notice").is_none(),
            "modified sha256 must not be deduped: {edited}"
        );

        // Matched import line must NOT be elided by boilerplate compaction.
        let mut import_match = json!({
            "search": {"matches": [{"path": "src/demo.rs", "line": 8}], "total_matches": 1, "truncated": false},
            "snippets": [{
                "path": "src/demo.rs",
                "start": 1,
                "end": 25,
                "sha256": "ccc777888999",
                "lines": ctx_lines,
            }]
        });
        let _ = apply_session_context_dedup_and_boilerplate(
            &mut tracker,
            "code_context",
            &mut import_match,
            now + Duration::from_secs(37),
        );
        let kept_lines = import_match["snippets"][0]["lines"].as_array().unwrap();
        assert!(
            kept_lines
                .iter()
                .any(|l| l.as_str() == Some("use crate::mod_3::Item3;")),
            "matched import line must stay verbatim: {kept_lines:?}"
        );

        // code_read is NEVER cross-turn stubbed by session context dedup.
        let mut read_payload = json!({
            "snippets": [{
                "path": "src/demo.rs",
                "start": 1,
                "end": 25,
                "sha256": "aaa111222333",
                "lines": ctx_lines,
            }]
        });
        assert!(!apply_session_context_dedup_and_boilerplate(
            &mut tracker,
            "code_read",
            &mut read_payload,
            now + Duration::from_secs(40),
        ));

        // Adaptive max_matches_per_file activates at >=55% fill without overriding explicit caller caps.
        let mut args = Map::new();
        assert_eq!(maybe_inject_adaptive_match_cap("code_grep", &mut args, 100_000), None);
        assert_eq!(maybe_inject_adaptive_match_cap("code_grep", &mut args, 450_000), Some(4));
        assert_eq!(args.get("max_matches_per_file").and_then(Value::as_u64), Some(4));
        let mut explicit = Map::new();
        explicit.insert("max_matches_per_file".into(), json!(12));
        assert_eq!(maybe_inject_adaptive_match_cap("code_context", &mut explicit, 650_000), None);
        assert_eq!(explicit.get("max_matches_per_file").and_then(Value::as_u64), Some(12));

        // Rate-limited SESSION_BUDGET compaction nudge fires once and respects 25-call cooldown.
        tracker.delivered_bytes = 600_000;
        tracker.tool_calls = 46;
        let mut resp1 = json!({"paths": ["src/a.rs"], "total_matches": 1});
        assert!(apply_session_budget_nudge(&mut tracker, &mut resp1));
        assert!(resp1["inline_notice"]
            .as_str()
            .is_some_and(|s| s.contains("SESSION_BUDGET:")));

        tracker.tool_calls = 55;
        let mut resp2 = json!({"paths": ["src/a.rs"], "total_matches": 1});
        assert!(!apply_session_budget_nudge(&mut tracker, &mut resp2));

        tracker.tool_calls = 71;
        let mut resp3 = json!({"paths": ["src/a.rs"], "total_matches": 1});
        assert!(apply_session_budget_nudge(&mut tracker, &mut resp3));
        assert!(resp3["inline_notice"]
            .as_str()
            .is_some_and(|s| s.contains("SESSION_BUDGET:")));

        // Top-level code_read snippet array also receives SESSION_BUDGET nudge after cooldown.
        tracker.tool_calls = 96;
        let mut read_arr = json!([{
            "path": "src/a.rs",
            "start": 1,
            "end": 2,
            "lines": ["fn a() {}", "fn b() {}"]
        }]);
        assert!(apply_session_budget_nudge(&mut tracker, &mut read_arr));
        assert!(read_arr[0]["notice"]
            .as_str()
            .is_some_and(|s| s.contains("SESSION_BUDGET:")));

        // Non-code Markdown docs and narrow header reads (end <= 80) are never boilerplate-elided.
        let mut md_lines: Vec<Value> = vec![
            json!("# Apache License Overview"),
            json!("# Copyright Notice"),
            json!("# Section 1"),
            json!("# Section 2"),
            json!("# Section 3"),
            json!("use this guide to configure pipelines"),
            json!("use the CLI flags below"),
            json!("use default settings first"),
            json!("use explicit roots"),
            json!("use bounded ranges"),
            json!("use compact mode"),
            json!("use formula style"),
            json!("use verified tests"),
            json!("use inline budgets"),
            json!("use strict checks"),
            json!("done"),
        ];
        assert!(!elide_over_budget_read_boilerplate("README.md", 1, 120, &mut md_lines));
        let mut rust_header = vec![json!("// Copyright 2026"); 6];
        rust_header.extend((0..12).map(|i| json!(format!("use crate::m{i}::T{i};"))));
        assert!(!elide_over_budget_read_boilerplate("src/lib.rs", 1, 50, &mut rust_header));
        assert!(elide_over_budget_read_boilerplate("src/lib.rs", 1, 120, &mut rust_header));

        // 3rd identical code_context within 60s triggers the one-shot escape hatch and returns full lines.
        let mut third_escape = json!({
            "search": {"matches": [], "total_matches": 1, "truncated": false},
            "snippets": [{
                "path": "src/demo.rs",
                "start": 1,
                "end": 25,
                "sha256": "aaa111222333",
                "lines": ctx_lines,
            }]
        });
        let _ = apply_session_context_dedup_and_boilerplate(
            &mut tracker,
            "code_context",
            &mut third_escape,
            now + Duration::from_secs(32),
        );
        assert!(
            third_escape["snippets"][0]
                .get("notice")
                .and_then(Value::as_str)
                .is_none_or(|s| !s.contains("SESSION_DEDUP_SNIPPET")),
            "immediate retry must escape SESSION_DEDUP_SNIPPET: {third_escape}"
        );

        // Matched focus line inside middle of snippet MUST remain verbatim even when deduped.
        let mut focus_tracker = SessionBudgetTracker::new();
        let focus_body: Vec<Value> = (1..=25)
            .map(|i| json!(format!("pub fn target_line_{i}() -> usize {{ {i} }}")))
            .collect();
        let make_focus = || {
            json!({
                "search": {"matches": [{"path": "src/focus.rs", "line": 12}], "total_matches": 1, "truncated": false},
                "snippets": [{
                    "path": "src/focus.rs",
                    "start": 1,
                    "end": 25,
                    "sha256": "fff000111222",
                    "lines": focus_body.clone(),
                }]
            })
        };
        let mut f1 = make_focus();
        let _ = apply_session_context_dedup_and_boilerplate(&mut focus_tracker, "code_context", &mut f1, now);
        let mut f2 = make_focus();
        assert!(apply_session_context_dedup_and_boilerplate(
            &mut focus_tracker,
            "code_context",
            &mut f2,
            now + Duration::from_secs(10),
        ));
        let f2_lines = f2["snippets"][0]["lines"].as_array().unwrap();
        assert!(
            f2_lines.iter().any(|v| v.as_str() == Some("pub fn target_line_12() -> usize { 12 }")),
            "focus line 12 must survive SESSION_DEDUP_SNIPPET: {f2_lines:?}"
        );

        // Idle gap >= 5 minutes resets cumulative delivered_bytes and tool_calls.
        let mut idle_tracker = SessionBudgetTracker::new();
        idle_tracker.delivered_bytes = 600_000;
        idle_tracker.tool_calls = 80;
        idle_tracker.last_activity = now;
        assert!(!idle_tracker.touch_and_decay_if_idle(now + Duration::from_secs(60)));
        assert_eq!(idle_tracker.delivered_bytes, 600_000);
        assert!(idle_tracker.touch_and_decay_if_idle(now + Duration::from_secs(361)));
        assert_eq!(idle_tracker.delivered_bytes, 0);
        assert_eq!(idle_tracker.tool_calls, 0);

        // Adaptive match cap notice surfaces visibly whenever any file hit the injected cap.
        let mut capped_resp = json!({
            "matches": [
                {"path": "src/a.rs", "line": 1},
                {"path": "src/a.rs", "line": 2},
                {"path": "src/a.rs", "line": 3},
                {"path": "src/a.rs", "line": 4},
            ],
            "total_matches": 4,
            "truncated": false
        });
        assert!(annotate_adaptive_match_cap_notice(&mut capped_resp, 4));
        assert!(capped_resp["inline_notice"]
            .as_str()
            .is_some_and(|s| s.contains("ADAPTIVE_MATCH_CAP:")));

        // Already-elided snippet lines are never re-processed by elide_over_budget_read_boilerplate.
        let mut pre_elided = vec![json!("... [10 unchanged lines omitted] ..."); 18];
        assert!(!elide_over_budget_read_boilerplate("src/lib.rs", 1, 120, &mut pre_elided));

        // Different query match line inside same clamped block must NOT be stubbed by cross-turn dedup.
        let mut fresh_tracker = SessionBudgetTracker::new();
        let body: Vec<Value> = (1..=16).map(|i| json!(format!("fn line_{i}() {{}}"))).collect();
        let mut q1 = json!({
            "search": {"matches": [{"path": "src/same.rs", "line": 4}], "total_matches": 1, "truncated": false},
            "snippets": [{"path": "src/same.rs", "start": 1, "end": 16, "sha256": "111222333444", "lines": body.clone()}]
        });
        assert!(!apply_session_context_dedup_and_boilerplate(&mut fresh_tracker, "code_context", &mut q1, now));
        let mut q2_diff_focus = json!({
            "search": {"matches": [{"path": "src/same.rs", "line": 12}], "total_matches": 1, "truncated": false},
            "snippets": [{"path": "src/same.rs", "start": 1, "end": 16, "sha256": "111222333444", "lines": body}]
        });
        assert!(!apply_session_context_dedup_and_boilerplate(
            &mut fresh_tracker,
            "code_context",
            &mut q2_diff_focus,
            now + Duration::from_secs(10)
        ));
    }

    #[test]
    fn over_budget_read_compaction_preserves_exact_pagination_line_offsets() {
        let mut lines: Vec<String> = Vec::new();
        for i in 1..=220 {
            if i % 10 == 0 || i % 10 == 1 {
                lines.push(String::new());
            } else {
                lines.push(format!(
                    "fn exact_line_{i}() {{ let payload = \"{}\"; }}",
                    "k".repeat(90)
                ));
            }
        }
        let payload = serde_json::to_string(&json!([{
            "path": "src/exact_read.rs",
            "start": 1,
            "end": 220,
            "sha256": "abcdef012345",
            "lines": lines,
        }]))
        .unwrap();
        let out = crate::shared_mcp::compact_and_fit_inline("code_read", None, payload);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(out.len() <= crate::inline_budget::INLINE_BUDGET, "len={}", out.len());
        let end = v["snippets"][0]["end"].as_u64().unwrap();
        let next_start = v["next_ranges"][0]["start"].as_u64().unwrap();
        let next_end = v["next_ranges"][0]["end"].as_u64().unwrap();
        let last_line = v["snippets"][0]["lines"]
            .as_array()
            .and_then(|a| a.last())
            .and_then(Value::as_str)
            .unwrap();
        assert!(end > 10);
        assert_eq!(end + 1, next_start);
        assert_eq!(next_end, 220);
        if end.is_multiple_of(10) || end % 10 == 1 {
            assert!(last_line.is_empty(), "end={end} expected blank, got {last_line:?}");
        } else {
            assert!(
                last_line.starts_with(&format!("fn exact_line_{end}()")),
                "end={end} misaligned with {last_line:?}"
            );
        }
    }

    #[test]
    fn escape_hatch_preserves_fifo_ttl_ordering_for_older_entries() {
        let mut tracker = SessionBudgetTracker::new();
        let t0 = Instant::now();
        assert!(!tracker.record_context_snippet("snip_a", t0));
        let t1 = t0 + Duration::from_secs(10);
        assert!(!tracker.record_context_snippet("snip_b", t1));
        // Trigger dedup then 60s escape hatch on snip_a at t2 = t0 + 50s:
        // snip_a must move to the back so snip_b (at t1) still evicts once t1 + 300s passes.
        let t2 = t0 + Duration::from_secs(50);
        assert!(tracker.record_context_snippet("snip_a", t2));
        assert!(!tracker.record_context_snippet("snip_a", t2 + Duration::from_secs(5)));

        // At t0 + 320s: snip_b (age 310s > 300s) must be expired and NOT deduped,
        // while refreshed snip_a (age 265s <= 300s) is still cached.
        let t3 = t0 + Duration::from_secs(320);
        assert!(
            !tracker.record_context_snippet("snip_b", t3),
            "older snip_b must expire once past 300s TTL even after snip_a refreshed"
        );
        assert!(
            tracker.record_context_snippet("snip_a", t3),
            "refreshed snip_a should remain active within its refreshed 300s TTL"
        );
    }

    #[test]
    fn fill_ratio_with_calls_tightens_before_200k_cliff() {
        assert_eq!(session_context_fill_ratio_with_calls(0, 0), 0.0);
        let early = session_context_fill_ratio_with_calls(80_000, 20);
        assert_eq!(crate::session_budget::dynamic_tool_inline_budget(early), 7_400);
        let mid = session_context_fill_ratio_with_calls(180_000, 48);
        assert_eq!(crate::session_budget::dynamic_tool_inline_budget(mid), 5_400);
        let mut args = Map::new();
        assert_eq!(
            maybe_inject_adaptive_match_cap_with_calls("code_grep", &mut args, 180_000, 48),
            Some(4)
        );
        let high = session_context_fill_ratio_with_calls(250_000, 65);
        assert_eq!(crate::session_budget::dynamic_tool_inline_budget(high), 3_600);
        let mut high_args = Map::new();
        assert_eq!(
            maybe_inject_adaptive_match_cap_with_calls("code_context", &mut high_args, 250_000, 65),
            Some(2)
        );
    }
}
