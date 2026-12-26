//! Ultra-fast (`<3ms`) native Rust lifecycle hook handler for Antigravity (`cctx hook <event>`).
//!
//! Replaces per-call Node.js cold spawns (~50ms) with native fail-open handlers for:
//! - `session-start`: auto-register local git workspaces & send nonblocking `code_warm_hint`.
//! - `pre-invocation`: debounced 180K/250K/350K `cctx journal` + `/compact` checkpoint (`invocationNum == 0`) with inline `user_markdown` banner.
//! - `pre-tool-use`: in-place `outline: true` rewrite on wide blind `code_read` (1..>=220),
//!   zero-turn `overwrite` clamping on Antigravity wide/exploratory `read_file` slices,
//!   plus high-confidence adoption guard for giant `read_file` dumps and bare/large shell source reads.
//!
//! Claude Code payloads (`hook_event_name`) are auto-detected and adapted by [`claude_code`].

mod claude_code;

use clap::Subcommand;
use crate::diagnostics::shell_lookup::worktree_relative;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const LARGE_WHOLE_READ_BYTES: u64 = 12 * 1024;
const MAX_ALLOWED_READ_LINES: i64 = 400;
const ANTIGRAVITY_READ_SLICE_TOLERANCE: i64 = 410;
const MAX_UNOUTLINED_TOP_READ_LINES: i64 = 120;
const ANTIGRAVITY_UNOUTLINED_TOP_CAP: i64 = 150;
const AUTO_OUTLINE_MIN_LINES: i64 = 220;
const HANDOFF_BUCKETS: [u64; 3] = [180_000, 250_000, 350_000];
const HANDOFF_RESET_BELOW: u64 = 120_000;
const TRANSCRIPT_TAIL_BYTES: u64 = 256 * 1024;

const SKIP_SEGMENTS: &[&str] = &[
    "/.gemini/",
    "/.copilot/",
    "/.claude/",
    "/.github/",
    "/.vscode/",
    "/.git/",
];

const TEXT_EXTENSIONS: &[&str] = &[
    "rs", "py", "pyi", "ts", "tsx", "js", "jsx", "mjs", "cjs", "json", "jsonc", "toml", "md",
    "mdx", "rst", "txt", "yaml", "yml", "html", "css", "scss", "sh", "bash", "zsh", "sql", "go",
    "java", "kt", "swift", "dart", "cs", "c", "cpp", "cc", "h", "hpp", "xml", "vue", "svelte",
    "tf", "tfvars", "hcl", "proto", "graphql", "gql", "prisma", "rb", "php", "zig", "ini", "cfg",
];

const KNOWN_TEXT_BASENAMES: &[&str] = &[
    "Makefile",
    "GNUmakefile",
    "Dockerfile",
    "Containerfile",
    "Justfile",
    "Caddyfile",
    "BUILD",
    "WORKSPACE",
    "Brewfile",
];

/// Escape comment honored only when the read targets are not indexed source (see `host_read_targets_indexed`).
const HOST_READ_MARKER: &str = "# host-read";

const ALLOW_CMD_MARKERS: &[&str] = &[
    "CCTX_ALLOW_HOST_READ",
    "git ",
    "cargo ",
    "npm ",
    "pytest",
    "python",
    "node ",
    "curl ",
    "diff ",
    "make ",
    "docker ",
    "kubectl ",
    "az ",
    "gh ",
    "<<",
];

#[derive(Subcommand, Debug, Clone)]
pub enum HookEvent {
    /// Warm registered workspaces and auto-register trusted local git roots on session startup.
    SessionStart,
    /// Emit debounced 180K/250K/350K context compact & journal checkpoints on invocationNum == 0
    /// (Claude Code: wire to `UserPromptSubmit`; 250K only).
    #[command(alias = "user-prompt-submit")]
    PreInvocation,
    /// Auto-outline wide blind code_read calls and guard wasteful read_file / shell source lookups.
    PreToolUse,
}

fn is_text_extension(path: &Path) -> bool {
    if let Some(name) = path.file_name().and_then(|n| n.to_str())
        && (KNOWN_TEXT_BASENAMES.contains(&name)
            // `Dockerfile.distroless`, `Makefile.ci`, `api.Dockerfile` variants.
            || KNOWN_TEXT_BASENAMES.iter().any(|base| {
                name.strip_prefix(base).is_some_and(|rest| rest.starts_with('.'))
                    || name.strip_suffix(base).is_some_and(|rest| rest.ends_with('.'))
            }))
    {
        return true;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            let lower = ext.to_ascii_lowercase();
            TEXT_EXTENSIONS.contains(&lower.as_str())
        })
}

/// `# host-read` is meant for ignored/excluded files; agents also appended it to plain indexed
/// source reads (`sed -n 1,100p src/app.ts # host-read`), bypassing code_read. Returns the first
/// existing, non-ignored text file target under the root; any doubt (no git, ignored) => None.
fn host_read_targets_indexed(cmd: &str, cwd: &Path, spec: &crate::catalog::Spec) -> Option<String> {
    let mut base = cwd.to_path_buf();
    let mut targets = Vec::new();
    for seg in cmd
        .split('\n')
        .flat_map(|line| line.split("&&"))
        .flat_map(|part| part.split(';'))
    {
        let code = seg.split(" #").next().unwrap_or(seg).trim();
        let (bin, tokens) = first_bin_and_tokens(code);
        if bin == "cd" {
            if let Some(dir) = tokens.get(1) {
                let dir = Path::new(dir.trim_matches(|c| c == '\'' || c == '"'));
                base = if dir.is_absolute() { dir.to_path_buf() } else { base.join(dir) };
            }
            continue;
        }
        let first_stage = code.split('|').next().unwrap_or(code);
        let (bin, tokens) = first_bin_and_tokens(first_stage);
        if !matches!(bin, "cat" | "head" | "tail" | "sed" | "nl") {
            continue;
        }
        for tok in tokens.iter().skip(1).filter(|t| !t.starts_with('-')) {
            let path = base.join(tok.trim_matches(|c| c == '\'' || c == '"'));
            if is_text_extension(&path) && path.is_file() && path.starts_with(&spec.root) {
                let rel = path.strip_prefix(&spec.root).ok()?.to_path_buf();
                if !is_excluded_by_prefix(&rel, spec) && !has_skip_segment(&format!("/{}", rel.display())) {
                    targets.push(rel);
                }
            }
        }
    }
    let first = targets.first()?.display().to_string();
    none_git_ignored(&spec.root, &targets).then_some(first)
}

/// False when any target is ignored, and on any doubt (not a repo, no git), so callers fail open.
fn none_git_ignored(root: &Path, targets: &[PathBuf]) -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        // Not `-q`: it rejects more than one path.
        .args(["check-ignore", "--"])
        .args(targets)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        // 1 = none ignored (all indexed); 0 = some ignored; 128 = not a repo / error.
        .is_ok_and(|s| s.code() == Some(1))
}

fn has_skip_segment(s: &str) -> bool {
    SKIP_SEGMENTS.iter().any(|seg| s.contains(seg))
}

fn match_registered_spec<'a>(
    target: &Path,
    specs: &'a [crate::catalog::Spec],
) -> Option<&'a crate::catalog::Spec> {
    if !target.is_absolute() {
        return None;
    }
    specs
        .iter()
        .filter(|spec| target.starts_with(&spec.root))
        .max_by_key(|spec| spec.root.as_os_str().len())
}

fn is_excluded_by_prefix(rel: &Path, spec: &crate::catalog::Spec) -> bool {
    let norm = rel.to_string_lossy().replace('\\', "/");
    if norm.is_empty() {
        return false;
    }
    spec.excludes.iter().any(|pattern| {
        let prefix = pattern
            .trim_end_matches("/**")
            .trim_end_matches("/*")
            .trim_end_matches('/');
        !prefix.is_empty() && (norm == prefix || norm.starts_with(&format!("{prefix}/")))
    })
}

fn first_bin_and_tokens(segment: &str) -> (&str, Vec<&str>) {
    let tokens: Vec<&str> = segment.split_whitespace().collect();
    let mut i = 0usize;
    while i < tokens.len()
        && tokens[i].contains('=')
        && tokens[i]
            .split_once('=')
            .is_some_and(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
    {
        i += 1;
    }
    if tokens.get(i).copied() == Some("env") {
        i += 1;
    }
    let bin = tokens
        .get(i)
        .and_then(|t| t.rsplit('/').next())
        .unwrap_or("");
    (bin, tokens[i..].to_vec())
}

enum ShellBypass {
    Search(String),
    Files(String),
    Read(String),
}

fn strip_harmless_stderr_redirects(cmd: &str) -> String {
    cmd.replace("2>/dev/null", "")
        .replace("2>&1", "")
        .replace("1>/dev/null", "")
}

fn classify_single_pipeline(segment: &str) -> Option<ShellBypass> {
    let pipe_parts: Vec<&str> = segment
        .split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if pipe_parts.is_empty() {
        return None;
    }
    for tail in &pipe_parts[1..] {
        let (bin, _) = first_bin_and_tokens(tail);
        if !matches!(
            bin,
            "head" | "tail" | "wc" | "sort" | "uniq" | "cut" | "nl" | "tr" | "sed"
                | "grep" | "egrep" | "rg" | "awk"
        ) {
            return None;
        }
    }
    let (bin, tokens) = first_bin_and_tokens(pipe_parts[0]);
    if matches!(bin, "grep" | "egrep" | "fgrep" | "rg" | "ripgrep") {
        return Some(ShellBypass::Search(bin.to_owned()));
    }
    if matches!(bin, "find" | "fd") {
        return Some(ShellBypass::Files(bin.to_owned()));
    }
    if matches!(bin, "cat" | "head" | "tail" | "sed") {
        if bin == "sed" && !tokens.iter().any(|t| *t == "-n" || t.starts_with("-n")) {
            return None;
        }
        let targets_source = tokens.iter().skip(1).any(|tok| {
            !tok.starts_with('-')
                && is_text_extension(Path::new(tok.trim_matches(|c| c == '\'' || c == '"')))
        });
        if targets_source {
            return Some(ShellBypass::Read(bin.to_owned()));
        }
    }
    None
}

fn classify_shell_bypass(cmd: &str) -> Option<ShellBypass> {
    let cleaned = strip_harmless_stderr_redirects(cmd);
    if cleaned.contains('>') {
        return None;
    }
    let mut first_bypass: Option<ShellBypass> = None;
    for seg in cleaned
        .split('\n')
        .flat_map(|line| line.split("&&"))
        .flat_map(|part| part.split("||"))
        .flat_map(|part| part.split(';'))
    {
        let trimmed = seg.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (bin, _) = first_bin_and_tokens(trimmed);
        if matches!(bin, "cd" | "pwd" | "true" | "echo" | "printf") {
            continue;
        }
        let bypass = classify_single_pipeline(trimmed)?;
        if first_bypass.is_none() {
            first_bypass = Some(bypass);
        }
    }
    first_bypass
}

fn load_json_map(path: &Path) -> Map<String, Value> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save_json_map(path: &Path, map: &Map<String, Value>) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(serialized) = serde_json::to_string(map)
        && let Ok(mut file) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
    {
        let _ = file.write_all(serialized.as_bytes());
    }
}

fn read_last_prompt_tokens(transcript_path: &Path) -> Option<u64> {
    if !transcript_path.is_absolute() {
        return None;
    }
    let mut file = File::open(transcript_path).ok()?;
    let size = file.metadata().ok()?.len();
    if size == 0 {
        return None;
    }
    let read_len = size.min(TRANSCRIPT_TAIL_BYTES);
    file.seek(SeekFrom::Start(size - read_len)).ok()?;
    let mut buf = vec![0u8; read_len as usize];
    file.read_exact(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.contains("\"compact_boundary\"")
            && serde_json::from_str::<Value>(trimmed)
                .is_ok_and(|v| v.get("subtype").and_then(Value::as_str) == Some("compact_boundary"))
        {
            // Claude Code: newest event is a /compact boundary, so pre-compact usage is stale.
            return None;
        }
        if trimmed.contains("\"usage\"")
            && let Some(total) = claude_main_thread_prompt_tokens(trimmed)
        {
            return Some(total);
        }
        if !trimmed.contains("\"PLANNER_RESPONSE\"") {
            continue;
        }
        if let Ok(obj) = serde_json::from_str::<Value>(trimmed)
            && obj.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE")
        {
            let in_tok = obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
            let cache_tok = obj
                .get("cache_read_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let total = in_tok.saturating_add(cache_tok);
            if total > 0 {
                return Some(total);
            }
        }
    }
    None
}

/// Claude Code transcript line: `{"type":"assistant","message":{"usage":{...}}}` on the main thread.
fn claude_main_thread_prompt_tokens(line: &str) -> Option<u64> {
    let obj = serde_json::from_str::<Value>(line).ok()?;
    if obj.get("type").and_then(Value::as_str) != Some("assistant")
        || obj.get("isSidechain").and_then(Value::as_bool).unwrap_or(false)
    {
        return None;
    }
    let usage = obj.get("message")?.get("usage")?;
    let field = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
    let total = field("input_tokens")
        .saturating_add(field("cache_creation_input_tokens"))
        .saturating_add(field("cache_read_input_tokens"));
    (total > 0).then_some(total)
}

pub fn evaluate_pre_invocation(payload: &Value) -> Value {
    if std::env::var("CCTX_HOOK_MODE")
        .is_ok_and(|v| v.trim().eq_ignore_ascii_case("off"))
        || std::env::var("CCTX_HANDOFF_NUDGE").is_ok_and(|v| v.trim() == "0")
    {
        return json!({});
    }
    if payload
        .get("invocationNum")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        != 0
    {
        return json!({});
    }
    let Some(transcript_path) = payload
        .get("transcriptPath")
        .and_then(Value::as_str)
        .map(PathBuf::from)
    else {
        return json!({});
    };
    let Some(prompt_tokens) = read_last_prompt_tokens(&transcript_path) else {
        return json!({});
    };

    let conv_id = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let state_path = payload
        .get("artifactDirectoryPath")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join("scratch").join(".cctx_handoff_state.json"));

    let mut state = state_path
        .as_deref()
        .map(load_json_map)
        .unwrap_or_default();

    if prompt_tokens < HANDOFF_RESET_BELOW {
        if state.remove(conv_id).is_some()
            && let Some(sp) = state_path.as_deref()
        {
            save_json_map(sp, &state);
        }
        return json!({});
    }

    let first_bucket = payload["handoffFromTokens"].as_u64().unwrap_or(0);
    let mut bucket = 0u64;
    for threshold in HANDOFF_BUCKETS {
        if prompt_tokens >= threshold && threshold >= first_bucket {
            bucket = threshold;
        }
    }
    let prev_bucket = state.get(conv_id).and_then(Value::as_u64).unwrap_or(0);
    if bucket == 0 || prev_bucket >= bucket {
        return json!({});
    }

    state.insert(conv_id.to_owned(), json!(bucket));
    if let Some(sp) = state_path.as_deref() {
        save_json_map(sp, &state);
    }

    let ws_root = payload
        .get("workspacePaths")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
        .or_else(|| payload.get("cwd").and_then(Value::as_str))
        .unwrap_or("<abs_root>");
    let approx_k = (prompt_tokens + 500) / 1000;
    let (system_msg, user_banner) = match bucket {
        b if b >= 350_000 => (
            format!(
                "Context checkpoint (~{approx_k}K tokens, critical): avoid starting new broad exploration; wrap up the current step, run `cctx --root {ws_root} journal record -s \"<done; next>\"`, and end your reply by clearly recommending `/compact` now."
            ),
            format!(
                "> 🚨 **Context ~{approx_k}K tokens** — 컨텍스트가 매우 큽니다. 이번 응답 완료 즉시 `/compact`를 실행하거나 새 대화로 이어가세요."
            ),
        ),
        b if b >= 250_000 => (
            format!(
                "Context checkpoint (~{approx_k}K tokens, high): once the current step finishes, record concise progress via `cctx --root {ws_root} journal record -s \"<done; next>\"` and end your reply with a 1-line `/compact` recommendation before starting new work."
            ),
            format!(
                "> ⚠️ **Context ~{approx_k}K tokens** — 긴 스레드에서는 캐시 재읽기/재구축 비용이 커집니다. 이번 응답 완료 후 `/compact` 실행을 권장합니다."
            ),
        ),
        _ => (
            format!(
                "Context checkpoint (~{approx_k}K tokens): finish the current task normally; at a natural stopping point, snapshot key state via `cctx --root {ws_root} journal record -s \"<done; next>\"` and add a 1-line `/compact` suggestion at the end of your reply."
            ),
            format!(
                "> 💡 **Context ~{approx_k}K tokens** — 현재 작업이 마무리되면 `/compact`를 실행하면 캐시 재읽기 비용을 줄일 수 있습니다."
            ),
        ),
    };
    json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": system_msg,
                    "metadata": {
                        "user_markdown": user_banner
                    }
                }
            }
        ]
    })
}

fn outlined_state_path(payload: &Value) -> Option<PathBuf> {
    payload
        .get("artifactDirectoryPath")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join("scratch").join(".cctx_outlined_files.json"))
}

fn outline_tracking_key(payload: &Value, root: &str, rel_path: &str) -> String {
    let conv_id = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let norm_root = root.trim_end_matches('/');
    let norm_rel = rel_path.trim_start_matches("./").trim_start_matches('/');
    format!("{conv_id}::{norm_root}::{norm_rel}")
}

fn record_outlined_keys(payload: &Value, root: &str, rel_paths: &[&str]) {
    if rel_paths.is_empty() {
        return;
    }
    let Some(sp) = outlined_state_path(payload) else {
        return;
    };
    let mut seen = load_json_map(&sp);
    let mut changed = false;
    for rel_path in rel_paths {
        if rel_path.is_empty() {
            continue;
        }
        let key = outline_tracking_key(payload, root, rel_path);
        if !seen.contains_key(&key) {
            seen.insert(key, json!(true));
            changed = true;
        }
    }
    if !changed {
        return;
    }
    while seen.len() > 256 {
        if let Some(first_key) = seen.keys().next().cloned() {
            seen.remove(&first_key);
        } else {
            break;
        }
    }
    save_json_map(&sp, &seen);
}

pub fn evaluate_pre_tool_use(payload: &Value, specs: &[crate::catalog::Spec]) -> Value {
    if std::env::var("CCTX_HOOK_MODE").is_ok_and(|v| v.trim().eq_ignore_ascii_case("off")) {
        return json!({});
    }
    let Some(tool_call) = payload.get("toolCall") else {
        return json!({});
    };
    let Some(tool_name) = tool_call.get("name").and_then(Value::as_str) else {
        return json!({});
    };
    let args = tool_call.get("args").and_then(Value::as_object);

    if tool_name == "mcp_code-context_cctx_code_context" {
        if let Some(args) = args {
            let root = args.get("root").and_then(Value::as_str).unwrap_or("");
            if let Some(paths_arr) = args.get("paths").and_then(Value::as_array) {
                let files: Vec<&str> = paths_arr
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|p| !p.is_empty() && is_text_extension(Path::new(p)))
                    .collect();
                record_outlined_keys(payload, root, &files);
            }
        }
        return json!({});
    }

    if tool_name == "mcp_code-context_cctx_code_read" {
        let Some(args) = args else {
            return json!({});
        };
        let root = args.get("root").and_then(Value::as_str).unwrap_or("");
        let ranges = args.get("ranges").and_then(Value::as_array);
        let is_outline = args.get("outline").and_then(Value::as_bool).unwrap_or(false);
        let has_symbol = args
            .get("symbol")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let is_page = args.get("page").and_then(Value::as_bool).unwrap_or(false);
        let is_compress = args.get("compress").and_then(Value::as_bool).unwrap_or(false);

        // Record files inspected via code_read so subsequent bounded read_file calls
        // on those same files are never falsely treated as un-outlined.
        if let Some(ranges_arr) = ranges {
            let paths: Vec<&str> = ranges_arr
                .iter()
                .filter_map(|r| r.get("path").and_then(Value::as_str))
                .filter(|p| !p.is_empty())
                .collect();
            if is_outline || has_symbol || is_page || is_compress {
                record_outlined_keys(payload, root, &paths);
                return json!({});
            }
            if std::env::var("CCTX_AUTO_OUTLINE").is_ok_and(|v| v.trim() == "0") {
                record_outlined_keys(payload, root, &paths);
                return json!({});
            }
            if ranges_arr.len() != 1 {
                record_outlined_keys(payload, root, &paths);
                return json!({});
            }
            let r = &ranges_arr[0];
            let start = r.get("start").and_then(Value::as_i64).unwrap_or(0);
            let end = r.get("end").and_then(Value::as_i64).unwrap_or(0);
            let rel_path = r.get("path").and_then(Value::as_str).unwrap_or("");
            if rel_path.is_empty() || start != 1 || (end - start + 1) < AUTO_OUTLINE_MIN_LINES {
                record_outlined_keys(payload, root, &paths);
                return json!({});
            }
            let key = outline_tracking_key(payload, root, rel_path);
            if let Some(sp) = outlined_state_path(payload) {
                let seen = load_json_map(&sp);
                if seen.contains_key(&key) {
                    return json!({});
                }
                record_outlined_keys(payload, root, &[rel_path]);
            }
            return json!({
                "decision": "allow",
                "overwrite": { "outline": true }
            });
        }
        return json!({});
    }

    if specs.is_empty() {
        return json!({});
    }

    if tool_name == "read_file" {
        let Some(args) = args else {
            return json!({});
        };
        let Some(target_str) = args
            .get("Path")
            .or_else(|| args.get("path"))
            .and_then(Value::as_str)
        else {
            return json!({});
        };
        let target_path = Path::new(target_str);
        if !target_path.is_absolute()
            || has_skip_segment(worktree_relative(target_str))
            || !is_text_extension(target_path)
        {
            return json!({});
        }
        let Some(spec) = match_registered_spec(target_path, specs) else {
            return json!({});
        };
        let rel = target_path.strip_prefix(&spec.root).unwrap_or(target_path);
        // `/.claude/` in `rel` means a worktree that is not registered itself: fail open.
        if is_excluded_by_prefix(rel, spec) || has_skip_segment(&format!("/{}", rel.display())) {
            return json!({});
        }
        let has_end = args.get("EndLine").is_some_and(|v| !v.is_null());
        let has_byte_offset = args.get("ByteOffset").is_some_and(|v| !v.is_null());
        let meta_size = fs::metadata(target_path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len());
        if has_end || has_byte_offset {
            if let Some(end_line) = args.get("EndLine").and_then(Value::as_i64) {
                let start_line = args
                    .get("StartLine")
                    .and_then(Value::as_i64)
                    .filter(|n| *n >= 1)
                    .unwrap_or(1);
                let span = end_line - start_line + 1;
                let root_str = spec.root.to_string_lossy();
                let rel_str = rel.to_string_lossy();
                let is_claude = payload.get("claudeCode").and_then(Value::as_bool).unwrap_or(false);
                if is_claude {
                    if span > MAX_ALLOWED_READ_LINES {
                        return json!({
                            "decision": "deny",
                            "reason": format!(
                                "Wide read_file slice ({span} lines > {MAX_ALLOWED_READ_LINES}) on registered source {rel_str}. Use mcp_code-context_cctx_code_read(root={root_str:?}, ranges=[{{\"path\":{rel_str:?},\"start\":1,\"end\":150}}], outline=true) or mcp_code-context_cctx_code_context instead — or narrow StartLine/EndLine to <={MAX_ALLOWED_READ_LINES} lines."
                            )
                        });
                    }
                    // Exploratory top-of-file reads (StartLine=1, >=120 lines) on large (>12 KiB) un-outlined files
                    // should start with `code_read(outline=true)` or `code_context`; mid-file pre-edit slices stay allowed.
                    if start_line == 1
                        && span >= MAX_UNOUTLINED_TOP_READ_LINES
                        && meta_size.is_some_and(|sz| sz > LARGE_WHOLE_READ_BYTES)
                    {
                        let key = outline_tracking_key(payload, &root_str, &rel_str);
                        let already_outlined = outlined_state_path(payload)
                            .is_some_and(|sp| load_json_map(&sp).contains_key(&key));
                        if !already_outlined {
                            return json!({
                                "decision": "deny",
                                "reason": format!(
                                    "Exploratory top-of-file read_file (1..{end_line}) on large registered source {rel_str} ({} KiB). Start with mcp_code-context_cctx_code_read(root={root_str:?}, ranges=[{{\"path\":{rel_str:?},\"start\":1,\"end\":150}}], outline=true) or mcp_code-context_cctx_code_context first.",
                                    meta_size.unwrap_or(0).div_ceil(1024)
                                )
                            });
                        }
                    }
                } else {
                    // Antigravity supports zero-turn `overwrite` merging: clamp wide slices and
                    // un-outlined exploratory top-of-file reads in-place instead of denying a turn.
                    if span > ANTIGRAVITY_READ_SLICE_TOLERANCE {
                        return json!({
                            "decision": "allow",
                            "overwrite": { "EndLine": start_line + MAX_ALLOWED_READ_LINES - 1 }
                        });
                    }
                    if start_line == 1
                        && end_line > ANTIGRAVITY_UNOUTLINED_TOP_CAP
                        && meta_size.is_some_and(|sz| sz > LARGE_WHOLE_READ_BYTES)
                    {
                        let key = outline_tracking_key(payload, &root_str, &rel_str);
                        let already_outlined = outlined_state_path(payload)
                            .is_some_and(|sp| load_json_map(&sp).contains_key(&key));
                        if !already_outlined {
                            return json!({
                                "decision": "allow",
                                "overwrite": { "EndLine": ANTIGRAVITY_UNOUTLINED_TOP_CAP }
                            });
                        }
                    }
                }
            }
            return json!({});
        }
        let Some(size) = meta_size else {
            return json!({});
        };
        if size <= LARGE_WHOLE_READ_BYTES {
            return json!({});
        }
        let root_str = spec.root.to_string_lossy();
        let rel_str = rel.to_string_lossy();
        return json!({
            "decision": "deny",
            "reason": format!(
                "Large registered source file ({} KiB) requested without EndLine. Use mcp_code-context_cctx_code_read(root={root_str:?}, ranges=[{{\"path\":{rel_str:?},\"start\":1,\"end\":150}}], outline=true) or mcp_code-context_cctx_code_context first — or pass StartLine/EndLine for a targeted slice.",
                size.div_ceil(1024)
            )
        });
    }

    if tool_name == "run_command" {
        let Some(args) = args else {
            return json!({});
        };
        let cmd = args
            .get("CommandLine")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if cmd.is_empty()
            || ALLOW_CMD_MARKERS.iter().any(|m| cmd.contains(m))
            || has_skip_segment(cmd)
            || cmd.contains("/tmp/")
        {
            return json!({});
        }
        let host_read = cmd.contains(HOST_READ_MARKER);
        let Some(bypass) = classify_shell_bypass(cmd) else {
            return json!({});
        };
        let ws_root = payload
            .get("cwd")
            .and_then(Value::as_str)
            .or_else(|| {
                payload
                    .get("workspacePaths")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
            });
        let Some(spec) = ws_root.and_then(|w| match_registered_spec(Path::new(w), specs)) else {
            return json!({});
        };
        // Skip if command references an absolute path outside registered workspaces.
        for tok in cmd.split_whitespace() {
            let clean = tok.trim_matches(|c| c == '\'' || c == '"' || c == ';');
            if clean.starts_with('/') && match_registered_spec(Path::new(clean), specs).is_none() {
                return json!({});
            }
        }
        let root_str = spec.root.to_string_lossy();
        if host_read {
            let cwd = ws_root.map(Path::new).unwrap_or(&spec.root);
            let Some(indexed) = host_read_targets_indexed(cmd, cwd, spec) else {
                return json!({});
            };
            return json!({
                "decision": "deny",
                "reason": format!(
                    "'# host-read' is only for ignored/excluded files; {indexed} is indexed source. Use mcp_code-context_cctx_code_read(root={root_str:?}, ranges=[{{\"path\":{indexed:?},\"start\":1,\"end\":150}}]) (or a bounded read_file with StartLine/EndLine after CACHE_MISS)."
                )
            });
        }
        let (bin, suggested) = match bypass {
            ShellBypass::Files(b) => (
                b,
                format!("mcp_code-context_cctx_code_files(root={root_str:?}, glob=...)"),
            ),
            ShellBypass::Read(b) => (
                b,
                format!("mcp_code-context_cctx_code_read(root={root_str:?}, ranges=[...], outline=true)"),
            ),
            ShellBypass::Search(b) => (
                b,
                format!("mcp_code-context_cctx_code_context(root={root_str:?}, pattern=...)"),
            ),
        };
        return json!({
            "decision": "deny",
            "reason": format!(
                "Shell {bin} source lookup inside registered workspace {root_str}. Use {suggested} to save context tokens (after CACHE_MISS, use a bounded read_file with StartLine/EndLine; '# host-read' is only for ignored/excluded files)."
            )
        });
    }

    json!({})
}

/// One `(path, first line, last line)` per file section that a plain `cat`/`nl`/`head`/`tail`/`sed -n`
/// statement prints, with its size in bytes. Statements that filter, redirect or cannot be sized
/// without running the shell yield nothing.
fn printed_sections(statement: &str, base: &Path) -> Vec<(PathBuf, usize, usize, usize)> {
    use crate::diagnostics::shell_lookup::{split_shell, tokenize_shell_words};
    let stages = split_shell(statement, true);
    let Some((first, rest)) = stages.split_first() else {
        return Vec::new();
    };
    if !rest.iter().all(|s| matches!(s.trim(), "cat" | "nl" | "nl -ba" | "cat -n")) {
        return Vec::new();
    }
    let words = tokenize_shell_words(first);
    let Some((bin, args)) = words.split_first() else {
        return Vec::new();
    };
    if args.iter().any(|a| a.contains('>')) {
        return Vec::new();
    }
    let mut operands: Vec<&str> = Vec::new();
    let mut count: Option<usize> = None;
    let mut quiet = false;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match (bin.as_str(), arg) {
            (_, "#") => break,
            ("head" | "tail", "-n") => count = args.next().and_then(|n| n.parse().ok()),
            ("head" | "tail", _) if arg.starts_with('-') => {
                let Ok(n) = arg.trim_start_matches("-n").trim_start_matches('-').parse() else {
                    return Vec::new();
                };
                count = Some(n);
            }
            ("sed", "-n") => quiet = true,
            ("sed", _) if arg.starts_with('-') => return Vec::new(),
            _ if arg.starts_with('-') => {}
            _ => operands.push(arg),
        }
    }
    // (first, last) line pairs; `usize::MAX` is the end of the file.
    let mut spans: Vec<(usize, usize)> = Vec::new();
    match bin.as_str() {
        "cat" | "nl" => spans.push((1, usize::MAX)),
        "head" => spans.push((1, count.unwrap_or(10))),
        "tail" => {}
        "sed" if quiet && operands.len() > 1 => {
            for part in operands.remove(0).split(';').map(str::trim).filter(|p| !p.is_empty()) {
                let Some(range) = part.strip_suffix('p') else {
                    return Vec::new();
                };
                let (a, b) = range.split_once(',').unwrap_or((range, range));
                let last = if b == "$" { Ok(usize::MAX) } else { b.parse() };
                let (Ok(a), Ok(b)) = (a.parse::<usize>(), last) else {
                    return Vec::new();
                };
                spans.push((a.max(1), b));
            }
        }
        _ => return Vec::new(),
    }
    let mut out = Vec::new();
    for operand in operands {
        let path = base.join(operand);
        if !is_text_extension(&path)
            || !fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= 4 * 1024 * 1024)
        {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let sizes: Vec<usize> = bytes.split_inclusive(|b| *b == b'\n').map(<[u8]>::len).collect();
        let tail = [(sizes.len().saturating_sub(count.unwrap_or(10)) + 1, usize::MAX)];
        for &(a, b) in if bin == "tail" { &tail[..] } else { &spans[..] } {
            let b = b.min(sizes.len());
            if a <= b {
                out.push((path.clone(), a, b, sizes[a - 1..b].iter().sum()));
            }
        }
    }
    out
}

/// Large shell reads of indexed source that `evaluate_pre_tool_use` lets through because the command
/// names a `.claude/worktrees/` checkout or also runs `git`, `cargo`, … A denial costs a turn, so this
/// fires only from `LARGE_WHOLE_READ_BYTES` up and once per root for each session and subagent.
fn evaluate_large_shell_read(payload: &Value, specs: &[crate::catalog::Spec]) -> Value {
    use crate::diagnostics::shell_lookup::{split_shell, tokenize_shell_words};
    let off = std::env::var("CCTX_HOOK_MODE").is_ok_and(|v| v.trim().eq_ignore_ascii_case("off"));
    let cmd = payload["toolCall"]["args"]["CommandLine"].as_str().unwrap_or("");
    let (Some(cwd), Some(state)) = (payload["cwd"].as_str(), outlined_state_path(payload)) else {
        return json!({});
    };
    if off || cmd.is_empty() || cmd.contains("<<") || cmd.contains("CCTX_ALLOW_HOST_READ") {
        return json!({});
    }
    let mut base = PathBuf::from(cwd);
    let mut found: Option<&crate::catalog::Spec> = None;
    let mut sections: Vec<(PathBuf, usize, usize)> = Vec::new();
    let mut total = 0usize;
    for statement in split_shell(cmd, false) {
        let words = tokenize_shell_words(statement);
        if words.first().is_some_and(|w| w == "cd") {
            if let Some(dir) = words.get(1) {
                base = base.join(dir);
            }
            continue;
        }
        for (path, start, end, bytes) in printed_sections(statement, &base) {
            let Some(spec) = match_registered_spec(&path, specs) else {
                continue;
            };
            let rel = path.strip_prefix(&spec.root).unwrap_or(&path).to_path_buf();
            if found.is_some_and(|f| f.root != spec.root)
                || rel.components().any(|c| c == std::path::Component::ParentDir)
                || is_excluded_by_prefix(&rel, spec)
                || has_skip_segment(&format!("/{}", rel.display()))
            {
                continue;
            }
            found = Some(spec);
            total += bytes;
            sections.push((rel, start, end));
        }
    }
    let Some(spec) = found.filter(|_| total as u64 >= LARGE_WHOLE_READ_BYTES) else {
        return json!({});
    };
    let agent = payload["agentId"].as_str().unwrap_or("main");
    let key = outline_tracking_key(payload, &spec.root.to_string_lossy(), &format!("#shell-read:{agent}"));
    let mut seen = load_json_map(&state);
    if seen.contains_key(&key) {
        return json!({});
    }
    let paths: Vec<PathBuf> = sections.iter().map(|(rel, ..)| rel.clone()).collect();
    if !none_git_ignored(&spec.root, &paths) {
        return json!({});
    }
    seen.insert(key, json!(true));
    save_json_map(&state, &seen);

    let wide = sections.iter().any(|(_, start, end)| end - start >= MAX_ALLOWED_READ_LINES as usize);
    let ranges: Vec<String> = sections
        .iter()
        .take(8)
        .map(|(rel, start, end)| {
            format!("{{\"path\":{:?},\"start\":{start},\"end\":{end}}}", rel.to_string_lossy())
        })
        .collect();
    json!({
        "decision": "deny",
        "reason": format!(
            "This command prints ~{} KiB of indexed source through the shell; none of it ran. Use mcp_code-context_cctx_code_read(root={:?}, ranges=[{}]{}) for the source and run any other parts on their own (after CACHE_MISS, use a bounded read_file with StartLine/EndLine).",
            total.div_ceil(1024),
            spec.root.to_string_lossy(),
            ranges.join(","),
            if wide { ", outline=true" } else { "" },
        )
    })
}

fn is_eligible_for_auto_register(ws: &Path) -> bool {
    if std::env::var("CCTX_AUTO_REGISTER").is_ok_and(|v| v.trim() == "0") {
        return false;
    }
    if !ws.is_absolute() || ws == Path::new("/") {
        return false;
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && ws == home
    {
        return false;
    }
    let lossy = ws.to_string_lossy();
    if lossy.starts_with("/tmp/") || has_skip_segment(&lossy) {
        return false;
    }
    ws.join(".git").exists()
}

pub fn handle_session_start(payload: &Value) -> Value {
    warm_session_roots(payload);
    json!({})
}

/// Warm registered roots (auto-registering trusted local git roots) and return the roots touched.
fn warm_session_roots(payload: &Value) -> BTreeSet<PathBuf> {
    let specs = crate::catalog::load().unwrap_or_default();
    let mut roots: BTreeSet<PathBuf> = BTreeSet::new();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(arr) = payload.get("workspacePaths").and_then(Value::as_array) {
        for v in arr {
            if let Some(s) = v.as_str() {
                candidates.push(PathBuf::from(s));
            }
        }
    }
    if candidates.is_empty()
        && let Some(cwd) = payload.get("cwd").and_then(Value::as_str)
    {
        candidates.push(PathBuf::from(cwd));
    }
    for ws in candidates {
        if let Some(spec) = match_registered_spec(&ws, &specs) {
            roots.insert(spec.root.clone());
        } else if is_eligible_for_auto_register(&ws) {
            if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe)
                    .args(["--root", &ws.to_string_lossy(), "register"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
            roots.insert(ws);
        }
    }
    for root in roots.iter().take(4) {
        let _ = crate::daemon::send_warm_hint_nonblocking(root.clone());
    }
    roots
}

pub fn run(event: &HookEvent) -> String {
    let mut input = String::new();
    let _ = std::io::stdin().take(2 * 1024 * 1024).read_to_string(&mut input);
    let payload: Value = if input.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&input).unwrap_or_else(|_| json!({}))
    };
    if claude_code::is_claude_payload(&payload) {
        return claude_code::handle(event, &payload).to_string();
    }
    let response = match event {
        HookEvent::SessionStart => handle_session_start(&payload),
        HookEvent::PreInvocation => evaluate_pre_invocation(&payload),
        HookEvent::PreToolUse => {
            let specs = crate::catalog::load().unwrap_or_default();
            let resp = evaluate_pre_tool_use(&payload, &specs);
            if resp == json!({})
                && payload["toolCall"]["name"].as_str() == Some("run_command")
            {
                evaluate_large_shell_read(&payload, &specs)
            } else {
                resp
            }
        }
    };
    response.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Spec;
    use crate::policy::MemoryPolicy;

    fn test_spec(root: PathBuf) -> Spec {
        Spec {
            root,
            scopes: vec![".".into()],
            globs: vec!["*.rs".into()],
            excludes: vec!["data/**".into()],
            default_excludes: true,
            allow_worktrees: true,
            managed_parent: None,
            prewarm: false,
            policy: MemoryPolicy::default(),
        }
    }

    #[test]
    fn auto_outlines_first_wide_code_read_then_passes_through() {
        let tmp = tempfile::tempdir().unwrap();
        let payload = json!({
            "conversationId": "c1",
            "artifactDirectoryPath": tmp.path(),
            "toolCall": {
                "name": "mcp_code-context_cctx_code_read",
                "args": { "root": "/proj", "ranges": [{ "path": "src/big.rs", "start": 1, "end": 400 }] }
            }
        });
        let first = evaluate_pre_tool_use(&payload, &[]);
        assert_eq!(first["decision"], "allow");
        assert_eq!(first["overwrite"]["outline"], true);

        let second = evaluate_pre_tool_use(&payload, &[]);
        assert_eq!(second, json!({}));
    }

    #[test]
    fn guards_large_unbounded_read_file_and_allows_focused_slices() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let big = src.join("huge.rs");
        fs::write(&big, "fn x() {}\n".repeat(2500)).unwrap();
        let specs = vec![test_spec(tmp.path().to_path_buf())];

        // Unbounded large file -> denied
        let denied = evaluate_pre_tool_use(
            &json!({"toolCall": {"name": "read_file", "args": {"Path": big}}}),
            &specs,
        );
        assert_eq!(denied["decision"], "deny");

        // Half-bounded StartLine without EndLine -> denied
        let half = evaluate_pre_tool_use(
            &json!({"toolCall": {"name": "read_file", "args": {"Path": big, "StartLine": 1}}}),
            &specs,
        );
        assert_eq!(half["decision"], "deny");

        // Mid-file bounded slice (StartLine > 1, <=400) -> allowed for pre-edit checks
        let ok = evaluate_pre_tool_use(
            &json!({"toolCall": {"name": "read_file", "args": {"Path": big, "StartLine": 100, "EndLine": 300}}}),
            &specs,
        );
        assert_eq!(ok, json!({}));

        // Off-by-one 401-line slice (400..800, within ANTIGRAVITY_READ_SLICE_TOLERANCE=410) -> allowed in Antigravity
        let tol = evaluate_pre_tool_use(
            &json!({"toolCall": {"name": "read_file", "args": {"Path": big, "StartLine": 400, "EndLine": 800}}}),
            &specs,
        );
        assert_eq!(tol, json!({}));

        // Exploratory top-of-file read (1..180) on large un-outlined file -> zero-turn clamp to EndLine=150 in Antigravity
        let top_read = evaluate_pre_tool_use(
            &json!({"toolCall": {"name": "read_file", "args": {"Path": big, "StartLine": 1, "EndLine": 180}}}),
            &specs,
        );
        assert_eq!(top_read, json!({"decision": "allow", "overwrite": {"EndLine": 150}}));

        // 800-line bounded dump (>410) -> zero-turn clamp to 400 lines (EndLine=400) in Antigravity
        let wide = evaluate_pre_tool_use(
            &json!({"toolCall": {"name": "read_file", "args": {"Path": big, "StartLine": 1, "EndLine": 800}}}),
            &specs,
        );
        assert_eq!(wide, json!({"decision": "allow", "overwrite": {"EndLine": 400}}));

        // Claude Code payloads keep strict deny semantics for wide and un-outlined top reads.
        let cc_top = evaluate_pre_tool_use(
            &json!({"claudeCode": true, "toolCall": {"name": "read_file", "args": {"Path": big, "StartLine": 1, "EndLine": 180}}}),
            &specs,
        );
        assert_eq!(cc_top["decision"], "deny");
        let cc_wide = evaluate_pre_tool_use(
            &json!({"claudeCode": true, "toolCall": {"name": "read_file", "args": {"Path": big, "StartLine": 1, "EndLine": 800}}}),
            &specs,
        );
        assert_eq!(cc_wide["decision"], "deny");

        // After explicit batch code_read(outline=true), top-of-file read_file (1..300) is ALLOWED!
        let art = tempfile::tempdir().unwrap();
        let outline_call = json!({
            "conversationId": "c-out",
            "artifactDirectoryPath": art.path(),
            "toolCall": {
                "name": "mcp_code-context_cctx_code_read",
                "args": {
                    "root": tmp.path(),
                    "outline": true,
                    "ranges": [{ "path": "src/huge.rs", "start": 1, "end": 1 }]
                }
            }
        });
        assert_eq!(evaluate_pre_tool_use(&outline_call, &specs), json!({}));
        let post_outline_read = evaluate_pre_tool_use(
            &json!({
                "conversationId": "c-out",
                "artifactDirectoryPath": art.path(),
                "toolCall": {"name": "read_file", "args": {"Path": big, "StartLine": 1, "EndLine": 300}}
            }),
            &specs,
        );
        assert_eq!(post_outline_read, json!({}));

        // After bounded code_read or code_context(paths=[file]), top-of-file read_file (1..300) is also ALLOWED.
        let ctx_call = json!({
            "conversationId": "c-ctx",
            "artifactDirectoryPath": art.path(),
            "toolCall": {
                "name": "mcp_code-context_cctx_code_context",
                "args": {
                    "root": tmp.path(),
                    "pattern": "fn x",
                    "paths": ["src/huge.rs"]
                }
            }
        });
        assert_eq!(evaluate_pre_tool_use(&ctx_call, &specs), json!({}));
        let post_ctx_read = evaluate_pre_tool_use(
            &json!({
                "conversationId": "c-ctx",
                "artifactDirectoryPath": art.path(),
                "toolCall": {"name": "read_file", "args": {"Path": big, "StartLine": 1, "EndLine": 300}}
            }),
            &specs,
        );
        assert_eq!(post_ctx_read, json!({}));

        let bounded_read_call = json!({
            "conversationId": "c-bread",
            "artifactDirectoryPath": art.path(),
            "toolCall": {
                "name": "mcp_code-context_cctx_code_read",
                "args": {
                    "root": tmp.path(),
                    "ranges": [{ "path": "src/huge.rs", "start": 50, "end": 120 }]
                }
            }
        });
        assert_eq!(evaluate_pre_tool_use(&bounded_read_call, &specs), json!({}));
        let post_bread = evaluate_pre_tool_use(
            &json!({
                "conversationId": "c-bread",
                "artifactDirectoryPath": art.path(),
                "toolCall": {"name": "read_file", "args": {"Path": big, "StartLine": 1, "EndLine": 300}}
            }),
            &specs,
        );
        assert_eq!(post_bread, json!({}));
    }

    #[test]
    fn guards_shell_source_search_and_allows_builds_and_escapes() {
        let specs = vec![test_spec(PathBuf::from("/workspace/proj"))];
        let rg = evaluate_pre_tool_use(
            &json!({"cwd": "/workspace/proj", "toolCall": {"name": "run_command", "args": {"CommandLine": "cd /workspace/proj && rg foo src/ | head -n 30"}}}),
            &specs,
        );
        assert_eq!(rg["decision"], "deny");

        // Chained grep with echo, || true, 2>&1, and multiline blocks are all caught!
        let chained = evaluate_pre_tool_use(
            &json!({"cwd": "/workspace/proj", "toolCall": {"name": "run_command", "args": {"CommandLine": "grep -rn foo src/ 2>&1 || true\necho \"---\"\ngrep -rn bar docs/ 2>/dev/null || true"}}}),
            &specs,
        );
        assert_eq!(chained["decision"], "deny");

        // Actual file write redirection (`> out.txt`) is NOT blocked.
        let redir = evaluate_pre_tool_use(
            &json!({"cwd": "/workspace/proj", "toolCall": {"name": "run_command", "args": {"CommandLine": "grep foo src/ > out.txt"}}}),
            &specs,
        );
        assert_eq!(redir, json!({}));

        let cargo = evaluate_pre_tool_use(
            &json!({"cwd": "/workspace/proj", "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test --locked"}}}),
            &specs,
        );
        assert_eq!(cargo, json!({}));
    }

    #[test]
    fn pre_invocation_debounces_180k_250k_350k_with_user_banner_and_resets_after_compact() {
        let tmp = tempfile::tempdir().unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        let artifacts = tmp.path().join("artifacts");

        // Below 180K (e.g. 125K) -> no-op (avoid premature compaction nudges)
        fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type": "PLANNER_RESPONSE", "input_tokens": 10000, "cache_read_tokens": 115000})
            ),
        )
        .unwrap();
        assert_eq!(
            evaluate_pre_invocation(&json!({
                "conversationId": "conv-a",
                "invocationNum": 0,
                "transcriptPath": transcript,
                "artifactDirectoryPath": artifacts,
                "workspacePaths": ["/proj"]
            })),
            json!({})
        );

        // 180K tier fires once with user_markdown banner
        fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type": "PLANNER_RESPONSE", "input_tokens": 15000, "cache_read_tokens": 170000})
            ),
        )
        .unwrap();

        let tier1 = evaluate_pre_invocation(&json!({
            "conversationId": "conv-a",
            "invocationNum": 0,
            "transcriptPath": transcript,
            "artifactDirectoryPath": artifacts,
            "workspacePaths": ["/proj"]
        }));
        assert_eq!(tier1["injectSteps"].as_array().map(Vec::len), Some(1));
        assert!(
            tier1["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap()
                .contains("~185K tokens")
        );
        assert!(
            tier1["injectSteps"][0]["systemMessage"]["metadata"]["user_markdown"]
                .as_str()
                .unwrap()
                .contains("/compact")
        );

        let dup = evaluate_pre_invocation(&json!({
            "conversationId": "conv-a",
            "invocationNum": 0,
            "transcriptPath": transcript,
            "artifactDirectoryPath": artifacts,
            "workspacePaths": ["/proj"]
        }));
        assert_eq!(dup, json!({}));

        // 250K tier fires once (high)
        fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type": "PLANNER_RESPONSE", "input_tokens": 20000, "cache_read_tokens": 240000})
            ),
        )
        .unwrap();
        let tier2 = evaluate_pre_invocation(&json!({
            "conversationId": "conv-a",
            "invocationNum": 0,
            "transcriptPath": transcript,
            "artifactDirectoryPath": artifacts,
            "workspacePaths": ["/proj"]
        }));
        assert!(
            tier2["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap()
                .contains("high")
        );

        // 350K tier fires once (critical)
        fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type": "PLANNER_RESPONSE", "input_tokens": 30000, "cache_read_tokens": 330000})
            ),
        )
        .unwrap();
        let tier3 = evaluate_pre_invocation(&json!({
            "conversationId": "conv-a",
            "invocationNum": 0,
            "transcriptPath": transcript,
            "artifactDirectoryPath": artifacts,
            "workspacePaths": ["/proj"]
        }));
        assert!(
            tier3["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap()
                .contains("critical")
        );

        // Drop below 120K resets bucket so a future 180K crossing fires again
        fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type": "PLANNER_RESPONSE", "input_tokens": 5000, "cache_read_tokens": 80000})
            ),
        )
        .unwrap();
        assert_eq!(
            evaluate_pre_invocation(&json!({
                "conversationId": "conv-a",
                "invocationNum": 0,
                "transcriptPath": transcript,
                "artifactDirectoryPath": artifacts,
                "workspacePaths": ["/proj"]
            })),
            json!({})
        );

        fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type": "PLANNER_RESPONSE", "input_tokens": 15000, "cache_read_tokens": 170000})
            ),
        )
        .unwrap();
        let after_reset = evaluate_pre_invocation(&json!({
            "conversationId": "conv-a",
            "invocationNum": 0,
            "transcriptPath": transcript,
            "artifactDirectoryPath": artifacts,
            "workspacePaths": ["/proj"]
        }));
        assert_eq!(after_reset["injectSteps"].as_array().map(Vec::len), Some(1));
    }
}
