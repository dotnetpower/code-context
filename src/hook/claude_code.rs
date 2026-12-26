//! Claude Code adapter for `cctx hook <event>`.
//!
//! Claude Code hook payloads (`hook_event_name`, `session_id`, `transcript_path`, `cwd`,
//! `tool_name`, `tool_input`) are normalized into the Antigravity-shaped payload consumed by
//! the shared evaluators in [`super`], and their responses are translated back into Claude Code
//! `hookSpecificOutput` JSON. Wiring (`~/.claude/settings.json` or a plugin `hooks/hooks.json`):
//!
//! - `SessionStart` -> `cctx hook session-start`
//! - `UserPromptSubmit` -> `cctx hook pre-invocation` (alias `user-prompt-submit`)
//! - `PreToolUse` (matcher `Read|Bash|mcp__.*code_read`) -> `cctx hook pre-tool-use`

use super::HookEvent;
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};

const ANTIGRAVITY_MCP_PREFIX: &str = "mcp_code-context_cctx_";
const DEFAULT_CLAUDE_MCP_PREFIX: &str = "mcp__code-context__";
/// No `/compact` advice below this: cache reads cost 1/40 of 1h cache writes on Opus 5.6, and each
/// compaction rewrites the prefix and is followed by re-reading, so early ones cost more than they save.
const HANDOFF_FROM_TOKENS: u64 = 250_000;

/// True when the hook payload comes from Claude Code rather than Antigravity.
pub(super) fn is_claude_payload(payload: &Value) -> bool {
    payload.get("hook_event_name").is_some_and(Value::is_string) && payload.get("toolCall").is_none()
}

/// Claude Code MCP tool names are `mcp__<server>__<tool>` (plugin servers: `mcp__plugin_<p>_<server>__<tool>`).
fn is_cctx_mcp_tool(name: &str, tool: &str) -> bool {
    name.starts_with("mcp__")
        && name
            .strip_suffix(tool)
            .is_some_and(|prefix| prefix.ends_with("__") && (prefix.contains("code-context") || prefix.contains("cctx")))
}

fn claude_mcp_prefix(tool_name: &str) -> String {
    if is_cctx_mcp_tool(tool_name, "code_read") {
        return tool_name.trim_end_matches("code_read").to_owned();
    }
    std::env::var("CCTX_CLAUDE_MCP_PREFIX")
        .ok()
        .map(|p| p.trim().to_owned())
        .filter(|p| p.starts_with("mcp__") && p.ends_with("__"))
        .unwrap_or_else(|| DEFAULT_CLAUDE_MCP_PREFIX.to_owned())
}

fn state_dir() -> Option<PathBuf> {
    crate::catalog::state_dir()
        .ok()
        .map(|d| d.join("hooks").join("claude-code"))
        .filter(|p| p.is_absolute())
}

fn session_id(payload: &Value) -> String {
    payload
        .get("session_id")
        .and_then(Value::as_str)
        .map(|s| {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .take(128)
                .collect::<String>()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".to_owned())
}

/// Map Claude Code `Read` arguments (`file_path`, 1-based `offset`, `limit`) onto `read_file`.
fn map_read_args(input: &Map<String, Value>) -> Value {
    let mut args = Map::new();
    if let Some(path) = input.get("file_path").and_then(Value::as_str) {
        args.insert("Path".into(), json!(path));
    }
    let offset = input.get("offset").and_then(Value::as_i64).filter(|n| *n >= 1);
    if let Some(start) = offset {
        args.insert("StartLine".into(), json!(start));
    }
    if let Some(limit) = input.get("limit").and_then(Value::as_i64).filter(|n| *n >= 1) {
        let start = offset.unwrap_or(1);
        args.insert("StartLine".into(), json!(start));
        args.insert("EndLine".into(), json!(start + limit - 1));
    }
    Value::Object(args)
}

fn normalize(payload: &Value) -> Value {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let mut out = json!({
        "claudeCode": true,
        "conversationId": session_id(payload),
        "invocationNum": 0,
        "handoffFromTokens": HANDOFF_FROM_TOKENS,
    });
    let obj = out.as_object_mut().expect("object literal");
    if !cwd.is_empty() {
        obj.insert("cwd".into(), json!(cwd));
        obj.insert("workspacePaths".into(), json!([cwd]));
    }
    if let Some(agent) = payload.get("agent_id").and_then(Value::as_str) {
        obj.insert("agentId".into(), json!(agent));
    }
    if let Some(tp) = payload.get("transcript_path").and_then(Value::as_str) {
        obj.insert("transcriptPath".into(), json!(tp));
    }
    if let Some(dir) = state_dir() {
        obj.insert("artifactDirectoryPath".into(), json!(dir));
    }
    if let Some(tool_name) = payload.get("tool_name").and_then(Value::as_str) {
        let empty = Map::new();
        let input = payload
            .get("tool_input")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let (name, args) = match tool_name {
            "Read" => ("read_file".to_owned(), map_read_args(input)),
            "Bash" => (
                "run_command".to_owned(),
                json!({ "CommandLine": input.get("command").cloned().unwrap_or(Value::Null) }),
            ),
            n if is_cctx_mcp_tool(n, "code_read") => (
                format!("{ANTIGRAVITY_MCP_PREFIX}code_read"),
                Value::Object(input.clone()),
            ),
            n => (n.to_owned(), Value::Object(input.clone())),
        };
        obj.insert("toolCall".into(), json!({ "name": name, "args": args }));
    }
    out
}

/// Rewrite Antigravity tool/argument names in guidance text into Claude Code vocabulary.
fn translate_reason(reason: &str, mcp_prefix: &str) -> String {
    reason
        .replace(ANTIGRAVITY_MCP_PREFIX, mcp_prefix)
        .replace("read_file", "Read")
        .replace("StartLine/EndLine", "offset/limit")
        .replace("without EndLine", "without limit")
        .replace("'# host-read'", "a trailing '# host-read' comment")
}

fn event_name(payload: &Value, fallback: &str) -> String {
    payload
        .get("hook_event_name")
        .and_then(Value::as_str)
        .unwrap_or(fallback)
        .to_owned()
}

fn translate_pre_tool_use(payload: &Value, response: &Value) -> Value {
    let Some(decision) = response.get("decision").and_then(Value::as_str) else {
        return json!({});
    };
    let tool_name = payload.get("tool_name").and_then(Value::as_str).unwrap_or("");
    let prefix = claude_mcp_prefix(tool_name);
    let hook_event = event_name(payload, "PreToolUse");
    match decision {
        "deny" => {
            let reason = response.get("reason").and_then(Value::as_str).unwrap_or("");
            json!({
                "hookSpecificOutput": {
                    "hookEventName": hook_event,
                    "permissionDecision": "deny",
                    "permissionDecisionReason": translate_reason(reason, &prefix)
                }
            })
        }
        "allow" => {
            let Some(overwrite) = response.get("overwrite").and_then(Value::as_object) else {
                return json!({});
            };
            // `updatedInput` replaces the whole tool input, so merge onto the original arguments.
            let mut updated = payload
                .get("tool_input")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (k, v) in overwrite {
                updated.insert(k.clone(), v.clone());
            }
            json!({
                "hookSpecificOutput": {
                    "hookEventName": hook_event,
                    "permissionDecision": "allow",
                    "permissionDecisionReason": "cctx: first wide code_read on this file rewritten to outline=true; follow up with symbol=... or narrow ranges.",
                    "updatedInput": Value::Object(updated)
                }
            })
        }
        _ => json!({}),
    }
}

fn translate_pre_invocation(payload: &Value, response: &Value) -> Value {
    let step = &response["injectSteps"][0]["systemMessage"];
    let Some(context) = step.get("systemMessage").and_then(Value::as_str) else {
        return json!({});
    };
    let mut out = json!({
        "hookSpecificOutput": {
            "hookEventName": event_name(payload, "UserPromptSubmit"),
            "additionalContext": context
        }
    });
    if let Some(banner) = step["metadata"].get("user_markdown").and_then(Value::as_str) {
        out["systemMessage"] = json!(banner.trim_start_matches("> "));
    }
    out
}

const MAX_RULES_BYTES: u64 = 8 * 1024;

/// CLAUDE.md files Claude Code already loads; if one mentions `code_context`, rules are not re-injected.
fn claude_md_candidates(cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        out.push(home.join(".claude").join("CLAUDE.md"));
    }
    out.push(cwd.join("CLAUDE.md"));
    out.push(cwd.join(".claude").join("CLAUDE.md"));
    out.push(cwd.join("CLAUDE.local.md"));
    out
}

/// Render the plugin's always-on rules (`{{mcp}}` / `{{root}}` placeholders) for `additionalContext`.
fn session_rules(rules_file: &Path, mcp_prefix: &str, root: &Path, already_loaded: &[PathBuf]) -> Option<String> {
    if already_loaded
        .iter()
        .any(|p| fs::read_to_string(p).is_ok_and(|s| s.contains("code_context")))
    {
        return None;
    }
    if fs::metadata(rules_file).ok()?.len() > MAX_RULES_BYTES {
        return None;
    }
    let text = fs::read_to_string(rules_file).ok()?;
    let body = match text.strip_prefix("---") {
        // Drop optional YAML frontmatter.
        Some(rest) => rest.split_once("\n---").map_or(text.as_str(), |(_, b)| b),
        None => text.as_str(),
    };
    let rendered = body
        .trim()
        .replace("{{mcp}}", mcp_prefix)
        .replace("{{root}}", &root.to_string_lossy());
    (!rendered.is_empty()).then_some(rendered)
}

fn session_start(payload: &Value, normalized: &Value) -> Value {
    let roots = super::warm_session_roots(normalized);
    if std::env::var("CCTX_CLAUDE_RULES").is_ok_and(|v| v.trim() == "0") {
        return json!({});
    }
    let (Some(root), Some(rules_file), Some(cwd)) = (
        roots.iter().next(),
        std::env::var_os("CCTX_CLAUDE_RULES_FILE").map(PathBuf::from),
        payload.get("cwd").and_then(Value::as_str).map(PathBuf::from),
    ) else {
        return json!({});
    };
    match session_rules(&rules_file, &claude_mcp_prefix(""), root, &claude_md_candidates(&cwd)) {
        Some(rules) => json!({
            "hookSpecificOutput": {
                "hookEventName": event_name(payload, "SessionStart"),
                "additionalContext": rules
            }
        }),
        None => json!({}),
    }
}

/// Append an MCP server note to a hook response, after any text already there.
fn add_note(mut out: Value, hook_event: &str, note: crate::mcp_servers::HookNote) -> Value {
    let join = |old: &Value, new: String| match old.as_str() {
        Some(old) => json!(format!("{old}\n{new}")),
        None => json!(new),
    };
    if let Some(context) = note.context {
        out["hookSpecificOutput"]["hookEventName"] = json!(hook_event);
        let merged = join(&out["hookSpecificOutput"]["additionalContext"], context);
        out["hookSpecificOutput"]["additionalContext"] = merged;
    }
    if let Some(message) = note.message {
        out["systemMessage"] = join(&out["systemMessage"], message);
    }
    out
}

pub(super) fn handle(event: &HookEvent, payload: &Value) -> Value {
    let normalized = normalize(payload);
    match event {
        HookEvent::SessionStart => add_note(
            session_start(payload, &normalized),
            &event_name(payload, "SessionStart"),
            crate::mcp_servers::on_session_start(payload),
        ),
        HookEvent::PreInvocation => add_note(
            translate_pre_invocation(payload, &super::evaluate_pre_invocation(&normalized)),
            &event_name(payload, "UserPromptSubmit"),
            crate::mcp_servers::on_prompt(payload),
        ),
        HookEvent::PreToolUse => {
            let specs = crate::catalog::load().unwrap_or_default();
            pre_tool_use(payload, &normalized, &specs)
        }
    }
}

fn pre_tool_use(payload: &Value, normalized: &Value, specs: &[crate::catalog::Spec]) -> Value {
    let mut response = super::evaluate_pre_tool_use(normalized, specs);
    if response.get("decision").is_none() && payload["tool_name"] == "Bash" {
        response = super::evaluate_large_shell_read(normalized, specs);
    }
    translate_pre_tool_use(payload, &response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Spec;
    use crate::policy::MemoryPolicy;

    #[test]
    fn session_rules_render_placeholders_and_skip_when_claude_md_has_cctx() {
        let tmp = tempfile::tempdir().unwrap();
        let rules = tmp.path().join("rules.md");
        fs::write(&rules, "---\ntrigger: always_on\n---\n\nUse {{mcp}}code_context(root={{root}}).\n").unwrap();
        let md = tmp.path().join("CLAUDE.md");
        let out = session_rules(&rules, "mcp__plugin_x_y__", Path::new("/proj"), std::slice::from_ref(&md));
        assert_eq!(out.as_deref(), Some("Use mcp__plugin_x_y__code_context(root=/proj)."));
        fs::write(&md, "prefer mcp__code-context__code_context").unwrap();
        assert_eq!(session_rules(&rules, "p", Path::new("/proj"), &[md]), None);
        assert_eq!(session_rules(&tmp.path().join("missing.md"), "p", Path::new("/p"), &[]), None);
    }

    #[test]
    fn mcp_server_notes_are_added_after_existing_text() {
        let note = || crate::mcp_servers::HookNote { context: Some("off: x".into()), message: Some("m".into()) };
        let out = add_note(json!({}), "SessionStart", note());
        assert_eq!(out, json!({"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"off: x"},"systemMessage":"m"}));
        let out = add_note(out, "SessionStart", note());
        assert_eq!(out["hookSpecificOutput"]["additionalContext"], "off: x\noff: x");
        assert_eq!(add_note(json!({}), "SessionStart", Default::default()), json!({}));
    }

    fn spec(root: &Path) -> Spec {
        Spec {
            root: root.to_path_buf(),
            scopes: vec![".".into()],
            globs: vec!["*.rs".into()],
            excludes: vec![],
            default_excludes: true,
            allow_worktrees: true,
            managed_parent: None,
            prewarm: false,
            policy: MemoryPolicy::default(),
        }
    }

    /// Same as [`handle`] but with injected specs and an isolated state directory.
    fn run_hook(event: &HookEvent, payload: &Value, specs: &[Spec], state: &Path) -> Value {
        let mut normalized = normalize(payload);
        normalized["artifactDirectoryPath"] = json!(state);
        match event {
            HookEvent::SessionStart => json!({}),
            HookEvent::PreInvocation => {
                translate_pre_invocation(payload, &super::super::evaluate_pre_invocation(&normalized))
            }
            HookEvent::PreToolUse => pre_tool_use(payload, &normalized, specs),
        }
    }

    #[test]
    fn auto_outlines_wide_code_read_with_merged_updated_input() {
        let state = tempfile::tempdir().unwrap();
        let payload = json!({
            "hook_event_name": "PreToolUse",
            "session_id": "s1",
            "cwd": "/proj",
            "tool_name": "mcp__code-context__code_read",
            "tool_input": {"root": "/proj", "ranges": [{"path": "src/big.rs", "start": 1, "end": 400}]}
        });
        let first = run_hook(&HookEvent::PreToolUse, &payload, &[], state.path());
        let out = &first["hookSpecificOutput"];
        assert_eq!(out["hookEventName"], "PreToolUse");
        assert_eq!(out["permissionDecision"], "allow");
        assert_eq!(out["updatedInput"]["outline"], true);
        assert_eq!(out["updatedInput"]["root"], "/proj");
        assert_eq!(out["updatedInput"]["ranges"][0]["end"], 400);
        // Second wide read of the same file in the same session passes through untouched.
        assert_eq!(run_hook(&HookEvent::PreToolUse, &payload, &[], state.path()), json!({}));
    }

    #[test]
    fn guards_large_unbounded_read_and_allows_bounded_slices() {
        let ws = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        fs::create_dir_all(ws.path().join("src")).unwrap();
        let big = ws.path().join("src/huge.rs");
        fs::write(&big, "fn x() {}\n".repeat(2500)).unwrap();
        let specs = vec![spec(ws.path())];
        let read = |input: Value| {
            run_hook(
                &HookEvent::PreToolUse,
                &json!({"hook_event_name": "PreToolUse", "session_id": "s2", "cwd": ws.path(),
                        "tool_name": "Read", "tool_input": input}),
                &specs,
                state.path(),
            )
        };
        let denied = read(json!({"file_path": big}));
        let out = &denied["hookSpecificOutput"];
        assert_eq!(out["permissionDecision"], "deny");
        let reason = out["permissionDecisionReason"].as_str().unwrap();
        assert!(reason.contains("mcp__code-context__code_read"), "{reason}");
        assert!(reason.contains("offset/limit"), "{reason}");
        assert!(!reason.contains("mcp_code-context_cctx_"), "{reason}");

        assert_eq!(read(json!({"file_path": big, "offset": 100, "limit": 200})), json!({}));
        assert_eq!(
            read(json!({"file_path": big, "offset": 1, "limit": 900}))["hookSpecificOutput"]["permissionDecision"],
            "deny"
        );
        // Non-registered paths are never touched.
        assert_eq!(read(json!({"file_path": "/elsewhere/huge.rs"})), json!({}));
    }

    #[test]
    fn guards_bash_source_search_but_not_builds() {
        let state = tempfile::tempdir().unwrap();
        let specs = vec![spec(Path::new("/workspace/proj"))];
        let bash = |cmd: &str| {
            run_hook(
                &HookEvent::PreToolUse,
                &json!({"hook_event_name": "PreToolUse", "session_id": "s3", "cwd": "/workspace/proj",
                        "tool_name": "Bash", "tool_input": {"command": cmd, "description": "x"}}),
                &specs,
                state.path(),
            )
        };
        let rg = bash("rg -n foo src/ | head -20");
        assert_eq!(rg["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(
            rg["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap()
                .contains("mcp__code-context__code_context")
        );
        assert_eq!(bash("cargo test --locked"), json!({}));
        assert_eq!(bash("rg foo src/ # host-read"), json!({}));
    }

    #[test]
    fn host_read_escape_only_covers_ignored_files_and_dockerfile_variants_are_source() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        let git_ok = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["init", "-q"])
            .status()
            .is_ok_and(|s| s.success());
        if !git_ok {
            return;
        }
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/app.ts"), "export const a = 1;\n").unwrap();
        std::fs::write(root.join("src/gen.ts"), "// generated\n").unwrap();
        std::fs::write(root.join("Dockerfile.distroless"), "FROM scratch\n").unwrap();
        std::fs::write(root.join(".gitignore"), "src/gen.ts\n").unwrap();
        let state = tempfile::tempdir().unwrap();
        let specs = vec![spec(root)];
        let cwd = root.to_string_lossy().into_owned();
        let bash = |cmd: &str| {
            run_hook(
                &HookEvent::PreToolUse,
                &json!({"hook_event_name": "PreToolUse", "session_id": "s4", "cwd": cwd,
                        "tool_name": "Bash", "tool_input": {"command": cmd}}),
                &specs,
                state.path(),
            )
        };
        let decision = |v: &Value| v["hookSpecificOutput"]["permissionDecision"].as_str().map(str::to_owned);

        let abused = bash("sed -n '1,100p' src/app.ts # host-read");
        assert_eq!(decision(&abused).as_deref(), Some("deny"), "{abused}");
        let reason = abused["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap();
        assert!(reason.contains("src/app.ts is indexed source") && reason.contains("offset/limit"), "{reason}");
        assert_eq!(
            decision(&bash("cd src; cat app.ts | head -5 # host-read")).as_deref(),
            Some("deny")
        );
        // Ignored files keep the escape hatch.
        assert_eq!(bash("sed -n 1,20p src/gen.ts # host-read"), json!({}));
        // `Dockerfile.*` variants are source reads now (used to slip past as unknown extensions).
        assert_eq!(decision(&bash("sed -n 1,40p Dockerfile.distroless")).as_deref(), Some("deny"));
        assert_eq!(decision(&bash("tail -n 30 src/app.ts")).as_deref(), Some("deny"));
        assert_eq!(decision(&bash("sed -n 1,80p src/app.ts | grep -n export")).as_deref(), Some("deny"));
        assert_eq!(bash("git log --oneline | grep fix | head"), json!({}));
        assert_eq!(bash("ps aux | grep vite"), json!({}));
    }

    #[test]
    fn large_worktree_and_mixed_shell_reads_are_redirected_once_per_agent() {
        let repo = tempfile::tempdir().unwrap();
        let main = repo.path();
        let tree = main.join(".claude/worktrees/fix-a");
        let git_ok = std::process::Command::new("git").arg("init").arg("-q").arg(&tree).status();
        if !git_ok.is_ok_and(|s| s.success()) {
            return;
        }
        std::fs::create_dir_all(tree.join("src")).unwrap();
        let line = "let value = compute(1);\n";
        std::fs::write(tree.join("src/big.rs"), line.repeat(1000)).unwrap();
        std::fs::write(tree.join("src/gen.rs"), line.repeat(1000)).unwrap();
        std::fs::write(tree.join(".gitignore"), "src/gen.rs\n").unwrap();
        let run = |cmd: &str, agent: Option<&str>, specs: &[Spec], state: &Path| {
            let mut payload = json!({"hook_event_name": "PreToolUse", "session_id": "s5", "cwd": main,
                "tool_name": "Bash", "tool_input": {"command": cmd}});
            if let Some(a) = agent {
                payload["agent_id"] = json!(a);
            }
            run_hook(&HookEvent::PreToolUse, &payload, specs, state)
        };
        let specs = vec![spec(main), spec(&tree)];
        let cd = format!("cd {} && ", tree.display());
        let state = tempfile::tempdir().unwrap();
        // Small, filtered, redirected, ignored-file and unregistered-worktree reads all pass.
        for cmd in [
            "sed -n 1,40p src/big.rs",
            "sed -n 1,900p src/big.rs | grep value",
            "sed -n 1,900p src/big.rs > out.txt",
            "sed -n '/compute/,/x/p' src/big.rs",
            "cat src/gen.rs",
        ] {
            assert_eq!(run(&format!("{cd}{cmd}"), None, &specs, state.path()), json!({}), "{cmd}");
        }
        assert_eq!(run(&format!("{cd}cat src/big.rs"), None, &[spec(main)], state.path()), json!({}));

        let big = format!("{cd}git status -s; sed -n '1,300p;400,700p' src/big.rs");
        let denied = run(&big, None, &specs, state.path());
        let reason = denied["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap_or_default();
        assert!(reason.contains("mcp__code-context__code_read(root=") && reason.contains("fix-a\""), "{reason}");
        assert!(reason.contains("\"start\":400,\"end\":700") && !reason.contains("outline"), "{reason}");
        // Once per root and agent: the same session is not stopped again, a new subagent is.
        assert_eq!(run(&big, None, &specs, state.path()), json!({}));
        let sub = run(&format!("cat {}", tree.join("src/big.rs").display()), Some("a1"), &specs, state.path());
        assert!(sub.to_string().contains("outline=true"), "{sub}");

        // Unbounded `Read` in a registered worktree follows the same rule as any registered root.
        let read = |specs: &[Spec]| {
            run_hook(
                &HookEvent::PreToolUse,
                &json!({"hook_event_name": "PreToolUse", "session_id": "s5", "cwd": main,
                    "tool_name": "Read", "tool_input": {"file_path": tree.join("src/big.rs")}}),
                specs,
                state.path(),
            )
        };
        assert_eq!(read(&specs)["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(read(&[spec(main)]), json!({}));
    }

    #[test]
    fn user_prompt_submit_checkpoint_reads_claude_transcript_usage() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let transcript = tmp.path().join("t.jsonl");
        let assistant = |tokens: u64, sidechain: bool| {
            json!({"type": "assistant", "isSidechain": sidechain, "message": {"usage": {
                "input_tokens": 5, "cache_creation_input_tokens": 1000, "cache_read_input_tokens": tokens}}})
            .to_string()
        };
        let payload = json!({"hook_event_name": "UserPromptSubmit", "session_id": "s4", "cwd": "/proj",
                             "transcript_path": transcript, "prompt": "hi"});
        // Compacting this early costs more than it saves on Claude Code.
        fs::write(&transcript, format!("{}\n", assistant(200_000, false))).unwrap();
        assert_eq!(run_hook(&HookEvent::PreInvocation, &payload, &[], &state), json!({}));
        // Latest main-thread usage (~261K) wins over a later small sidechain entry.
        fs::write(
            &transcript,
            format!("{}\n{}\n{}\n", assistant(10_000, false), assistant(260_000, false), assistant(50, true)),
        )
        .unwrap();
        let fired = run_hook(&HookEvent::PreInvocation, &payload, &[], &state);
        assert_eq!(fired["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
        let ctx = fired["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(ctx.contains("~261K tokens") && ctx.contains("cctx --root /proj journal record"), "{ctx}");
        assert!(fired["systemMessage"].as_str().unwrap().contains("/compact"));
        // Debounced within the same bucket.
        assert_eq!(run_hook(&HookEvent::PreInvocation, &payload, &[], &state), json!({}));

        // After /compact the boundary marker suppresses stale pre-compact usage.
        let mut t = fs::read_to_string(&transcript).unwrap();
        t.push_str(&json!({"type": "system", "subtype": "compact_boundary"}).to_string());
        t.push('\n');
        fs::write(&transcript, t).unwrap();
        let fresh = json!({"hook_event_name": "UserPromptSubmit", "session_id": "s5", "cwd": "/proj",
                           "transcript_path": transcript});
        assert_eq!(run_hook(&HookEvent::PreInvocation, &fresh, &[], &state), json!({}));
    }

    #[test]
    fn detects_claude_payloads_and_mcp_tool_names() {
        assert!(is_claude_payload(&json!({"hook_event_name": "PreToolUse"})));
        assert!(!is_claude_payload(&json!({"toolCall": {"name": "read_file"}})));
        assert!(is_cctx_mcp_tool("mcp__code-context__code_read", "code_read"));
        assert!(is_cctx_mcp_tool("mcp__plugin_cctx_code-context__code_read", "code_read"));
        assert!(!is_cctx_mcp_tool("mcp__other__code_read", "code_read"));
        assert!(!is_cctx_mcp_tool("Read", "code_read"));
    }

    #[test]
    fn maps_read_offset_limit_to_inclusive_line_range() {
        let args = map_read_args(
            json!({"file_path": "/p/a.rs", "offset": 100, "limit": 50})
                .as_object()
                .unwrap(),
        );
        assert_eq!(args, json!({"Path": "/p/a.rs", "StartLine": 100, "EndLine": 149}));
        let limit_only = map_read_args(json!({"file_path": "/p/a.rs", "limit": 10}).as_object().unwrap());
        assert_eq!(limit_only["StartLine"], 1);
        assert_eq!(limit_only["EndLine"], 10);
        let bare = map_read_args(json!({"file_path": "/p/a.rs"}).as_object().unwrap());
        assert_eq!(bare, json!({"Path": "/p/a.rs"}));
    }

    #[test]
    fn translates_reason_vocabulary() {
        let text = translate_reason(
            "Use mcp_code-context_cctx_code_read(...) instead of read_file — or pass StartLine/EndLine.",
            "mcp__code-context__",
        );
        assert_eq!(
            text,
            "Use mcp__code-context__code_read(...) instead of Read — or pass offset/limit."
        );
    }
}
