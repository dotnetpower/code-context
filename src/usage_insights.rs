//! Failure, offload, built-in fallback and cost-guard analysis for `cctx usage`.

use crate::diagnostics::usage_display::{Style, UsageDisplay};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Sessions longer than this re-read a large cached prefix on every turn.
pub const LONG_SESSION_TURNS: usize = 150;
const SPEND_CONCENTRATION_SHARE: f64 = 0.25;
const REASONING_SHARE_ALERT: f64 = 0.30;
const OFFLOAD_RATE_ALERT: f64 = 0.05;
const CACHE_MISS_RATE_ALERT: f64 = 0.02;
const MIN_MODEL_TURNS: usize = 20;
const MIN_WORKSPACE_LOOKUPS: usize = 20;
const LOW_ADOPTION_PERCENT: f64 = 60.0;
const MIN_SEQUENTIAL_SLICES: usize = 10;
const SEQUENTIAL_SLICE_SHARE_ALERT: f64 = 0.10;

/// Calls slower than this are treated as stalled for stall and host-delay analysis.
pub const SLOW_CALL_MS: f64 = 5_000.0;
/// Slow calls from different sessions that finish within this window share one stall.
const STALL_WINDOW_SECS: f64 = 1.5;
const HOST_DELAY_ALERT_MS: f64 = 2_000.0;

#[derive(Clone, Debug, Default)]
pub struct CallFacts {
    pub session: String,
    pub completed_at: Option<f64>,
    /// Time outside the extension and daemon (host dispatch), known only when the result carries trace timing.
    pub host_delay_ms: Option<f64>,
    pub workspace: String,
    pub tool: String,
    /// `native`, `mcp`, `builtin_search_read`, `shell_search_read` or `other`.
    pub group: &'static str,
    pub success: Option<bool>,
    pub offloaded: bool,
    pub error_detail: &'static str,
    pub duration_ms: Option<f64>,
    pub trace_total_ms: Option<f64>,
    pub payload_tokens: u64,
    pub eligible_lookup: bool,
    pub sequential_slice: bool,
    pub unregistered_root: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SessionFacts {
    pub id: String,
    pub workspace: String,
    pub turns: usize,
    pub used_aic: f64,
}

#[derive(Clone, Debug, Default)]
pub struct ModelFacts {
    pub name: String,
    pub turns: usize,
    pub lookups: usize,
    pub cctx_calls: usize,
    pub context_calls: usize,
    pub shell_bypass_calls: usize,
    pub used_aic: f64,
    pub saved_aic: f64,
    pub cold_turns: usize,
    pub cold_excess_aic: f64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub read_bash_calls: usize,
    pub fast_prefix_break_turns: usize,
    pub fast_prefix_break_aic: f64,
    pub async_wake_turns: usize,
    pub async_wake_cold_turns: usize,
    pub async_wake_cold_aic: f64,
    pub gt200k_turns: usize,
    pub api_endpoint: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct CacheLifecycleFacts {
    pub config_bust_turns: usize,
    pub config_bust_aic: f64,
    pub tool_search_bust_turns: usize,
    pub tool_search_bust_aic: f64,
    pub volatile_prefix_updates: usize,
    pub instruction_update_bust_turns: usize,
    pub instruction_update_bust_aic: f64,
    pub same_model_reapply_bust_turns: usize,
    pub same_model_reapply_bust_aic: f64,
    pub subagents_bpe_unpatched: bool,
    pub instruction_savable_tokens: usize,
    pub instruction_volatile_files: usize,
    pub ttl_5m_subagent_turns: usize,
    pub ttl_claude_5m_main_turns: usize,
    pub ttl_claude_5m_main_write_tokens: u64,
    pub ttl_claude_5m_main_aic: f64,
    pub ttl_gemini_short_turns: usize,
    pub ttl_gemini_short_aic: f64,
    pub ttl_long_main_turns: usize,
    pub premature_compactions: usize,
    pub premature_compaction_write_tokens: u64,
    pub subagent_short_cold_spawns: usize,
    pub subagent_cold_write_tokens: u64,
    pub hook_calls: usize,
    pub hook_slow_calls: usize,
    pub hook_p95_ms: f64,
    pub hook_total_ms: f64,
}

#[derive(Clone, Debug)]
pub struct Advisory {
    pub code: &'static str,
    pub message: String,
}

impl Advisory {
    pub(crate) fn compact_hint(&self) -> (u8, &str) {
        match self.code {
            "native_stall" => (0, "Shared stall detected; check cctx doctor and machine load."),
            "client_disconnected" => (
                1,
                "Native client disconnected; prefer direct code-context-code_* MCP in Agent Host/SDK sessions and keep Windows profiles synced.",
            ),
            "mid_session_config_cache_bust" => (
                2,
                "Avoid mid-session reasoningEffort or model switches; delegate or start a new session to preserve prompt cache.",
            ),
            "mid_session_tool_search_cache_bust" => (
                1,
                "Mid-session tool_search_tool calls mutated the declared tool schema and broke prompt cache; load deferred tools once on Turn 0-2 (<45K).",
            ),
            "volatile_prefix_pollution" => (
                2,
                "Volatile ISO timestamps or UUIDs detected in instruction.update prefix payloads; keep static instruction prefixes deterministic.",
            ),
            "instruction_update_cache_bust" => (
                2,
                "Mid-session instruction.update / deferred-tool schema mutations broke prompt cache; load deferred tools on Turn 0-2 (<50K) and keep instruction prefix stable.",
            ),
            "same_model_reapply_cache_bust" => (
                2,
                "Repeated same-model session.model_change events broke prompt cache; disable redundant model/effort re-selection hooks inside active threads.",
            ),
            "subagent_formula_unpatched" => (
                4,
                "Subagent YAML definitions are unpatched after VS Code update (Formula coverage <100%); run `python3 scripts/configure_subagents.py --style formula`.",
            ),
            "instruction_surface_drift" => (
                4,
                "Active instruction Markdown files have lossless prefix bloat or volatile timestamps/UUIDs; run `cctx prompt optimize-instructions <path>`.",
            ),
            "claude_5m_cache_write_cliff" => (
                2,
                "Claude 5m main-session cache_write cliff hit (25x cache_read cost); avoid >4m idle gaps and checkpoint via cctx journal.",
            ),
            "gemini_short_ttl_cliff" => (
                2,
                "Gemini 4 ~2m implicit-cache TTL cliff hit; avoid read_bash polling & >=60s blocking waits, compact near 160K-180K tok / 55-60 turns via cctx journal.",
            ),
            "read_bash_poll_storm" => (
                2,
                "Excessive read_bash polling burns full-context turns and breaks ~2m TTL; end turn to await automatic completion notification.",
            ),
            "stateless_fast_prefix_break" => (
                2,
                "Frequent <30s stateless /chat/completions cache breaks (incl. async system.notification wakes & >200K bleed); keep <60s cmds in sync bash, compact at 160K-180K tok, or route long loops to ws:/responses models (e.g. MAI Code 2).",
            ),
            "async_notification_cache_break" => (
                2,
                "Async system.notification wake-ups break stateless HTTP prompt caches (~18% cold rebuild); keep <60s shell commands in sync bash and reserve mode=async for >=90s builds only.",
            ),
            "cold_cache_spike" | "ttl_cache_expiry" => (
                2,
                "Reduce cold-cache costs; compact long sessions and avoid 2m/5m/1h idle TTL gaps.",
            ),
            "premature_compaction" => (
                3,
                "Avoid habitual /compact; record decisions with cctx journal and /clear when switching tasks.",
            ),
            "host_dispatch_delay" => (4, "Host dispatch is slow; check the extension host or use MCP."),
            "hook_overhead" => (
                4,
                "Extension hook latency is high; fast-path bypass read-only CCTX lookups in onPreToolUse/onPostToolUse.",
            ),
            "unregistered_workspace" => (5, "Register missing workspaces before source lookups."),
            "cache_miss_rate" => (6, "Frequent cache misses; check root admission and memory limits."),
            "shell_lookup_bypass" | "model_shell_bypass" => (
                7,
                "Replace shell rg/grep/sed/cat source lookups with code_context, code_grep, or code_read.",
            ),
            "low_adoption_workspace" | "model_without_cctx" => {
                (7, "Prefer cctx for source lookups; check loaded instructions.")
            }
            "sequential_slicing" => (8, "Avoid sequential reads; request relevant ranges in one call."),
            "low_context_share" | "model_low_context_share" => (9, "Use cctxNativeContext / code_context to combine source search and reading in 1 turn."),
            "subagent_cold_cache" => (
                10,
                "Avoid spawning cold-cache subagents for log filtering; use pctx log / pctx batch.",
            ),
            "offload_rate" | "other_tool_offload" => {
                (11, "Reduce output offloads; narrow queries and response sizes.")
            }
            "long_session" => (12, "Compact long sessions to reduce repeated context costs."),
            "claude_autocompact_window" => (
                1,
                "Claude turns run past 200K context; set `/autocompact 200k` so cache re-reads stay small.",
            ),
            "spend_concentration" => (13, "Review the highest-spend session for repeated work."),
            "reasoning_share" => (14, "Review reasoning effort for routine tasks."),
            "model_efficiency" => (15, "Review per-model efficiency and warm-cache costs in --details."),
            _ => (16, &self.message),
        }
    }
}

#[derive(Debug, Default)]
pub struct ToolStat {
    pub calls: usize,
    pub failures: usize,
    pub offloads: usize,
    pub payload_tokens: u64,
    pub durations: Vec<f64>,
    pub trace_durations: Vec<f64>,
    pub causes: BTreeMap<&'static str, usize>,
}

#[derive(Debug, Default)]
pub struct FallbackStat {
    pub calls: usize,
    pub payload_tokens: u64,
}

#[derive(Debug, Default)]
pub struct WorkspaceStat {
    pub cctx: usize,
    pub builtin: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Stall {
    pub ended_at: f64,
    pub calls: usize,
    pub sessions: usize,
    pub max_ms: f64,
}

/// Finds slow CCTX calls from several sessions that all finish at the same instant,
/// which points to a shared host or daemon stall rather than slow individual lookups.
pub fn detect_stalls(calls: &[CallFacts]) -> Vec<Stall> {
    let mut slow: Vec<(f64, f64, &str)> = calls
        .iter()
        .filter(|c| matches!(c.group, "native" | "mcp"))
        .filter_map(|c| match (c.completed_at, c.duration_ms) {
            (Some(end), Some(ms)) if ms >= SLOW_CALL_MS => Some((end, ms, c.session.as_str())),
            _ => None,
        })
        .collect();
    slow.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut stalls = Vec::new();
    let mut index = 0;
    while index < slow.len() {
        let first = slow[index].0;
        let mut end = index;
        while end < slow.len() && slow[end].0 - first <= STALL_WINDOW_SECS {
            end += 1;
        }
        let group = &slow[index..end];
        let sessions: std::collections::BTreeSet<&str> = group.iter().map(|g| g.2).collect();
        if sessions.len() >= 2 {
            stalls.push(Stall {
                ended_at: group[group.len() - 1].0,
                calls: group.len(),
                sessions: sessions.len(),
                max_ms: group.iter().map(|g| g.1).fold(0.0, f64::max),
            });
        }
        index = end;
    }
    stalls
}

fn utc_clock(unix_secs: f64) -> String {
    let day = (unix_secs.max(0.0) as u64) % 86_400;
    format!("{:02}:{:02}:{:02} UTC", day / 3600, day % 3600 / 60, day % 60)
}

#[derive(Debug, Default)]
pub struct Insights {
    pub stalls: Vec<Stall>,
    pub tools: BTreeMap<String, ToolStat>,
    pub fallbacks: BTreeMap<String, FallbackStat>,
    pub workspaces: BTreeMap<String, WorkspaceStat>,
    pub advisories: Vec<Advisory>,
}

/// CCTX tool that should replace a built-in search/read tool.
pub fn cctx_replacement(tool: &str) -> &'static str {
    let lowered = tool.to_ascii_lowercase();
    if lowered == "bash"
        || lowered == "exec_command"
        || lowered == "shell"
        || lowered == "local_shell"
        || lowered == "run_in_terminal"
        || lowered == "shell_command"
        || lowered.starts_with("shell:")
    {
        "code_context / code_grep / code_read"
    } else if lowered.contains("usages") {
        "cctxNativeContext"
    } else if lowered.contains("glob")
        || lowered.contains("file_search")
        || lowered.contains("findfiles")
        || lowered.contains("find_by_name")
        || lowered.contains("list_dir")
    {
        "cctxNativeFiles"
    } else if lowered.contains("read") || lowered == "view" {
        "cctxNativeRead"
    } else {
        "cctxNativeGrep"
    }
}

pub fn percentile(sorted: &[f64], quantile: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() as f64 * quantile).ceil() as usize).saturating_sub(1);
    Some(sorted[idx.min(sorted.len() - 1)])
}

fn short(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn ratio(part: usize, whole: usize) -> f64 {
    if whole == 0 { 0.0 } else { part as f64 / whole as f64 }
}

pub fn analyze(
    calls: &[CallFacts],
    sessions: &[SessionFacts],
    models: &[ModelFacts],
    total_output_tokens: u64,
    total_reasoning_tokens: u64,
) -> Insights {
    analyze_with_lifecycle(
        calls,
        sessions,
        models,
        total_output_tokens,
        total_reasoning_tokens,
        &CacheLifecycleFacts::default(),
    )
}

pub fn analyze_with_lifecycle(
    calls: &[CallFacts],
    sessions: &[SessionFacts],
    models: &[ModelFacts],
    total_output_tokens: u64,
    total_reasoning_tokens: u64,
    lifecycle: &CacheLifecycleFacts,
) -> Insights {
    let mut insights = Insights::default();
    for call in calls {
        match call.group {
            "native" | "mcp" => {
                let stat = insights.tools.entry(call.tool.clone()).or_default();
                stat.calls += 1;
                stat.payload_tokens += call.payload_tokens;
                stat.offloads += usize::from(call.offloaded);
                if call.success == Some(false) {
                    stat.failures += 1;
                    *stat.causes.entry(call.error_detail).or_default() += 1;
                }
                if let Some(ms) = call.duration_ms {
                    stat.durations.push(ms);
                }
                if let Some(tms) = call.trace_total_ms {
                    stat.trace_durations.push(tms);
                }
                if call.eligible_lookup {
                    insights.workspaces.entry(call.workspace.clone()).or_default().cctx += 1;
                }
            }
            "builtin_search_read" | "shell_search_read" if call.eligible_lookup => {
                let label = if call.group == "shell_search_read" && !call.tool.starts_with("shell:") {
                    format!("shell:{}", call.tool)
                } else {
                    call.tool.clone()
                };
                let stat = insights.fallbacks.entry(label).or_default();
                stat.calls += 1;
                stat.payload_tokens += call.payload_tokens;
                insights.workspaces.entry(call.workspace.clone()).or_default().builtin += 1;
            }
            _ => {}
        }
    }
    for stat in insights.tools.values_mut() {
        stat.durations.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        stat.trace_durations
            .sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    }
    insights.stalls = detect_stalls(calls);
    insights.advisories = advisories(
        &insights,
        calls,
        sessions,
        models,
        total_output_tokens,
        total_reasoning_tokens,
        lifecycle,
    );
    insights
}

const CLAUDE_GT200K_MIN_TURNS: usize = 20;
const CLAUDE_GT200K_SHARE: f64 = 0.25;

fn advisories(
    insights: &Insights,
    calls: &[CallFacts],
    sessions: &[SessionFacts],
    models: &[ModelFacts],
    total_output_tokens: u64,
    total_reasoning_tokens: u64,
    lifecycle: &CacheLifecycleFacts,
) -> Vec<Advisory> {
    let mut out = Vec::new();
    let total_aic: f64 = sessions.iter().map(|s| s.used_aic).sum();

    let mut long: Vec<&SessionFacts> = sessions
        .iter()
        .filter(|s| {
            s.turns >= LONG_SESSION_TURNS
                || crate::prompt_cache_plan::should_handoff_long_session(
                    s.turns.min(u32::MAX as usize) as u32,
                    0,
                )
        })
        .collect();
    long.sort_by(|a, b| b.used_aic.total_cmp(&a.used_aic));
    if !long.is_empty() {
        let listed = long
            .iter()
            .take(3)
            .map(|s| format!("{} ({}, {} turns, ${:.2})", short(&s.id, 12), s.workspace, s.turns, s.used_aic * 0.001))
            .collect::<Vec<_>>()
            .join("; ");
        let rest = long.len().saturating_sub(3);
        out.push(Advisory {
            code: "long_session",
            message: format!(
                "{} sessions exceed {LONG_SESSION_TURNS} turns, top by spend: {listed}{}. Compact or start a fresh session near that size to cut cached-prefix re-reads.",
                long.len(),
                if rest > 0 { format!(" (+{rest} more)") } else { String::new() }
            ),
        });
    }
    if let Some(top) = sessions.iter().max_by(|a, b| a.used_aic.total_cmp(&b.used_aic))
        && total_aic > 0.0
        && top.used_aic / total_aic >= SPEND_CONCENTRATION_SHARE
    {
        out.push(Advisory {
            code: "spend_concentration",
            message: format!(
                "Session {} ({}) holds {:.0}% of spend: split long investigations into delegated explore tasks.",
                short(&top.id, 12),
                top.workspace,
                100.0 * top.used_aic / total_aic
            ),
        });
    }
    for model in models.iter().filter(|m| m.turns >= MIN_MODEL_TURNS && m.cctx_calls == 0 && m.lookups > 0) {
        let lower = model.name.to_ascii_lowercase();
        let claude_fix = if lower.contains("claude") || lower.contains("sonnet") || lower.contains("opus") {
            " Claude fix: run `python3 scripts/install_claude_profile.py` (installs the `cctx prompt --target claude-copilot` Turn-0 tool-load gate + shell-swap profile)."
        } else {
            ""
        };
        out.push(Advisory {
            code: "model_without_cctx",
            message: format!(
                "{} ran {} turns with {} built-in source lookups and 0 CCTX calls: if its sessions do find the tools via tool_search, this is instruction drift toward view/rg, otherwise check tool exposure and instruction loading.{claude_fix}",
                model.name, model.turns, model.lookups
            ),
        });
    }
    for model in models.iter().filter(|m| m.used_aic > 0.0) {
        let adopt_label = if model.lookups == 0 {
            "no source lookups".to_string()
        } else {
            format!("adoption {:.1}%", 100.0 * ratio(model.cctx_calls, model.lookups))
        };
        let warm_adj_note = if model.cold_excess_aic >= 20.0
            && model.cold_excess_aic >= model.used_aic * 0.20
        {
            let warm_used = (model.used_aic - model.cold_excess_aic).max(0.1);
            let warm_pct = 100.0 * model.saved_aic / (warm_used + model.saved_aic);
            format!(
                "; warm-adjusted {warm_pct:.1}% excl. {:.0} AIC cold-cache misses",
                model.cold_excess_aic
            )
        } else {
            String::new()
        };
        out.push(Advisory {
            code: "model_efficiency",
            message: format!(
                "{}: saved {:.1}% of spend ({:.1} saved vs {:.1} spent AIC, {adopt_label}{warm_adj_note}).",
                model.name,
                100.0 * model.saved_aic / (model.used_aic + model.saved_aic),
                model.saved_aic,
                model.used_aic,
            ),
        });
        if model.cctx_calls >= 30 && model.context_calls * 100 < model.cctx_calls * 15 {
            out.push(Advisory {
                code: "model_low_context_share",
                message: format!(
                    "{} used code_context on only {}/{} ({:.1}%) CCTX calls: prefer 1-turn code_context over code_grep->code_read chains to cut cache_write and round trips.",
                    model.name,
                    model.context_calls,
                    model.cctx_calls,
                    100.0 * ratio(model.context_calls, model.cctx_calls),
                ),
            });
        }
        if model.lookups >= 30 && model.shell_bypass_calls * 100 >= model.lookups * 35 {
            out.push(Advisory {
                code: "model_shell_bypass",
                message: format!(
                    "{} bypassed CCTX via shell (cd && sed -n/grep/cat) on {}/{} ({:.1}%) eligible lookups: discover all 4 CCTX tools via 2-name tool_search_tool pairs on turn 0 and keep bash for builds/tests/git.",
                    model.name,
                    model.shell_bypass_calls,
                    model.lookups,
                    100.0 * ratio(model.shell_bypass_calls, model.lookups),
                ),
            });
        }
        if model.cold_turns >= 3
            && model.cold_excess_aic >= 25.0
            && model.cold_excess_aic >= model.used_aic * 0.20
        {
            let lower_name = model.name.to_ascii_lowercase();
            let ttl_hint = if lower_name.contains("gemini") {
                "~2m implicit-cache TTL cliff (avoid >90s blocking task/shell waits and compact near 250K tok via `cctx journal`)"
            } else if lower_name.contains("claude") || lower_name.contains("sonnet") || lower_name.contains("opus") {
                "5m ephemeral cache_write TTL cliff (25x cache_read cost; avoid >4m idle gaps and checkpoint via `cctx journal`)"
            } else {
                "5m implicit-cache TTL expiry"
            };
            out.push(Advisory {
                code: "cold_cache_spike",
                message: format!(
                    "{} had {} large-context cold-cache turns (<50% hit), adding ~{:.1} AIC (${:.2}, {:.0}% of model spend): delegate/compact near 160K-180K tok and use #tctxNativeRun before >60s shell waits to avoid {ttl_hint}.",
                    model.name,
                    model.cold_turns,
                    model.cold_excess_aic,
                    model.cold_excess_aic * 0.001,
                    100.0 * model.cold_excess_aic / model.used_aic,
                ),
            });
        }
        if model.turns >= 50
            && model.read_bash_calls >= 20
            && model.read_bash_calls * 100 >= model.turns * 8
        {
            out.push(Advisory {
                code: "read_bash_poll_storm",
                message: format!(
                    "{} issued {} read_bash polls across {} turns ({:.1}% of turns): stop polling read_bash (especially delay>=60s or delay=0 loops); end turn to await automatic completion notification.",
                    model.name,
                    model.read_bash_calls,
                    model.turns,
                    100.0 * ratio(model.read_bash_calls, model.turns),
                ),
            });
        }
        // Claude Code on 1M models defaults to `auto` (~367K compaction), so every turn re-reads a
        // 200K-400K prefix; cache reads then dominate spend and tool-output savings look small.
        let lower_name = model.name.to_ascii_lowercase();
        let is_claude = ["claude", "opus", "sonnet", "fable", "haiku"].iter().any(|k| lower_name.contains(k));
        if is_claude
            && model.gt200k_turns >= CLAUDE_GT200K_MIN_TURNS
            && ratio(model.gt200k_turns, model.turns) >= CLAUDE_GT200K_SHARE
        {
            let model_id = model.name.split_whitespace().next().unwrap_or(&model.name);
            out.push(Advisory {
                code: "claude_autocompact_window",
                message: format!(
                    "{} ran {}/{} turns ({:.0}%) above 200K context, so cached-prefix re-reads dominate its spend: run `/autocompact 200k` (or set `modelSettings.\"{model_id}\".autoCompactWindow = 200000` in ~/.claude/settings.json); `cctx journal` hooks carry decisions across the extra compactions.",
                    model.name,
                    model.gt200k_turns,
                    model.turns,
                    100.0 * ratio(model.gt200k_turns, model.turns),
                ),
            });
        }
        if model.fast_prefix_break_turns >= 5 && model.fast_prefix_break_aic >= 20.0 {
            let ep = model.api_endpoint.as_deref().unwrap_or("stateless HTTP");
            out.push(Advisory {
                code: "stateless_fast_prefix_break",
                message: format!(
                    "{} ({ep}) suffered {} fast (<30s gap) prefix cache breaks costing ~{:.1} AIC (${:.2}, >200K turns={}/{}): compact near 160K-180K tok via `cctx journal` or route long build/refactor sessions to stateful `ws:/responses` models (e.g. MAI Code 2).",
                    model.name,
                    model.fast_prefix_break_turns,
                    model.fast_prefix_break_aic,
                    model.fast_prefix_break_aic * 0.001,
                    model.gt200k_turns,
                    model.turns,
                ),
            });
        }
        if model.async_wake_cold_turns >= 5 && model.async_wake_cold_aic >= 20.0 {
            out.push(Advisory {
                code: "async_notification_cache_break",
                message: format!(
                    "{} suffered {}/{} ({:.1}%) cold-cache rebuilds right after async `system.notification` wakes (+{:.1} AIC / ${:.2}): keep <60s commands in `bash(mode=\"sync\")` and reserve `mode=\"async\"` for >=90s heavy builds only.",
                    model.name,
                    model.async_wake_cold_turns,
                    model.async_wake_turns.max(model.async_wake_cold_turns),
                    100.0 * ratio(model.async_wake_cold_turns, model.async_wake_turns.max(model.async_wake_cold_turns)),
                    model.async_wake_cold_aic,
                    model.async_wake_cold_aic * 0.001,
                ),
            });
        }
    }
    for (workspace, stat) in &insights.workspaces {
        let lookups = stat.cctx + stat.builtin;
        let adoption = 100.0 * ratio(stat.cctx, lookups);
        let adoption_lb95 = 100.0 * crate::telemetry_math::wilson_lb95(stat.cctx as u64, lookups as u64);
        if lookups >= MIN_WORKSPACE_LOOKUPS && adoption < LOW_ADOPTION_PERCENT {
            out.push(Advisory {
                code: "low_adoption_workspace",
                message: format!(
                    "Workspace {workspace} adoption {adoption:.1}% (LB95 {adoption_lb95:.1}%, {}/{lookups}): check root registration, exclusions and instruction loading.",
                    stat.cctx
                ),
            });
        }
    }
    let mut unreg_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for call in calls.iter().filter(|c| {
        matches!(c.group, "builtin_search_read" | "shell_search_read") && c.eligible_lookup
    }) {
        if let Some(ref root) = call.unregistered_root {
            *unreg_counts.entry(root.as_str()).or_default() += 1;
        }
    }
    for (root, count) in unreg_counts {
        if count >= 5 {
            out.push(Advisory {
                code: "unregistered_workspace",
                message: format!(
                    "Unregistered repo {root} had {count} built-in source lookups: run `cctx --root {root} --allow-root-scope register` to index it."
                ),
            });
        }
    }
    let mcp_calls: usize = calls.iter().filter(|c| c.group == "mcp").count();
    let mcp_offloads: usize = calls.iter().filter(|c| c.group == "mcp" && c.offloaded).count();
    if mcp_calls > 0 && ratio(mcp_offloads, mcp_calls) >= OFFLOAD_RATE_ALERT {
        out.push(Advisory {
            code: "offload_rate",
            message: format!(
                "{mcp_offloads}/{mcp_calls} MCP responses exceeded the inline budget: lower limit/radius or set max_matches_per_file."
            ),
        });
    }
    let other_offloads = calls.iter().filter(|c| c.group == "other" && c.offloaded).count();
    if other_offloads > 0 {
        out.push(Advisory {
            code: "other_tool_offload",
            message: format!(
                "{other_offloads} non-CCTX tool outputs were offloaded: bound shell/git output (head, --stat, jq) before it reaches the model."
            ),
        });
    }
    let cctx_total = calls.iter().filter(|c| matches!(c.group, "native" | "mcp")).count();
    let misses = calls.iter().filter(|c| matches!(c.error_detail, "cache_miss" | "cache_load_failed")).count();
    if cctx_total > 0 && ratio(misses, cctx_total) >= CACHE_MISS_RATE_ALERT {
        out.push(Advisory {
            code: "cache_miss_rate",
            message: format!(
                "{misses}/{cctx_total} CCTX calls hit a cold cache: keep active roots warm and avoid sibling-worktree churn."
            ),
        });
    }
    for stall in insights.stalls.iter().take(3) {
        out.push(Advisory {
            code: "native_stall",
            message: format!(
                "{} slow CCTX calls from {} sessions all finished at {} (longest {:.0}s): a shared host or daemon stall, not slow lookups. Check machine load, the extension host and `cctx doctor`; agents should fall back to MCP/CLI after {:.0}s.",
                stall.calls,
                stall.sessions,
                utc_clock(stall.ended_at),
                stall.max_ms / 1000.0,
                SLOW_CALL_MS / 1000.0
            ),
        });
    }
    if insights.stalls.len() > 3 {
        out.push(Advisory {
            code: "native_stall",
            message: format!("{} more stalls not listed.", insights.stalls.len() - 3),
        });
    }
    let timed_calls: Vec<(&str, f64)> = calls
        .iter()
        .filter_map(|c| c.host_delay_ms.map(|ms| (c.group, ms)))
        .collect();
    let slow_timed: Vec<(&str, f64)> = timed_calls
        .iter()
        .copied()
        .filter(|(_, ms)| *ms >= HOST_DELAY_ALERT_MS)
        .collect();
    if !slow_timed.is_empty() {
        let has_native = slow_timed.iter().any(|(g, _)| *g == "native");
        let has_mcp = slow_timed.iter().any(|(g, _)| *g == "mcp");
        let surface_label = match (has_native, has_mcp) {
            (true, false) => "native",
            (false, true) => "MCP",
            _ => "native/MCP",
        };
        let bottleneck_hint = if has_native && !has_mcp {
            "VS Code host dispatch is the bottleneck"
        } else {
            "host dispatch or synchronous extension hooks are the bottleneck"
        };
        out.push(Advisory {
            code: "host_dispatch_delay",
            message: format!(
                "{}/{} timed {surface_label} calls spent over {:.0}s outside the extension and daemon (max {:.1}s): {bottleneck_hint}.",
                slow_timed.len(),
                timed_calls.len(),
                HOST_DELAY_ALERT_MS / 1000.0,
                slow_timed.iter().map(|(_, ms)| *ms).fold(0.0, f64::max) / 1000.0
            ),
        });
    }
    if lifecycle.hook_slow_calls >= 20
        || (lifecycle.hook_calls >= 50 && lifecycle.hook_p95_ms >= 200.0)
    {
        out.push(Advisory {
            code: "hook_overhead",
            message: format!(
                "Extension hook overhead detected: {} hooks ran ({} >=200ms, P95 {:.0}ms, total {:.1}s); fast-path bypass read-only CCTX lookups in onPreToolUse/onPostToolUse to keep tool latency low.",
                lifecycle.hook_calls,
                lifecycle.hook_slow_calls,
                lifecycle.hook_p95_ms,
                lifecycle.hook_total_ms / 1000.0,
            ),
        });
    }
    let disconnects = calls.iter().filter(|c| c.error_detail == "client_disconnected").count();
    if disconnects > 0 {
        out.push(Advisory {
            code: "client_disconnected",
            message: format!(
                "{disconnects} native calls failed on client disconnect or another-client dispatch stall: prefer direct code-context-code_* backend MCP in Agent Host / Copilot SDK / background sessions so Reload Window never stalls or fails client dispatch, and keep Windows profiles synced (`install-vscode-extension.sh`) for Editor Chat."
            ),
        });
    }
    let is_cctx_read = |tool: &str| {
        tool.ends_with("code_read") || tool.ends_with("NativeRead") || tool.ends_with("codeRead")
    };
    let is_cctx_context = |tool: &str| {
        tool.ends_with("code_context")
            || tool.ends_with("NativeContext")
            || tool.ends_with("codeContext")
    };
    let read_calls = calls
        .iter()
        .filter(|c| is_cctx_read(c.tool.as_str()))
        .count();
    let seq_slices = calls.iter().filter(|c| c.sequential_slice).count();
    let read_denom = read_calls.max(seq_slices);
    if seq_slices >= MIN_SEQUENTIAL_SLICES && ratio(seq_slices, read_denom) >= SEQUENTIAL_SLICE_SHARE_ALERT {
        out.push(Advisory {
            code: "sequential_slicing",
            message: format!(
                "{seq_slices}/{read_denom} ({:.1}%) CCTX reads triggered SEQUENTIAL_SLICE (0 avoided-turn credit): jump via #cctxNativeContext, around_line+radius, or batch multiple ranges in 1 call.",
                100.0 * ratio(seq_slices, read_denom)
            ),
        });
    }
    let context_calls = calls
        .iter()
        .filter(|c| is_cctx_context(c.tool.as_str()))
        .count();
    if cctx_total >= 25 && context_calls * 20 < cctx_total {
        out.push(Advisory {
            code: "low_context_share",
            message: format!(
                "Only {context_calls}/{cctx_total} ({:.1}%) CCTX calls used code_context: prefer #cctxNativeContext / code_context (1-call symbol + surrounding lines) over Grep->Read chains or sequential 150-line file slicing.",
                100.0 * ratio(context_calls, cctx_total)
            ),
        });
    } else {
        for (workspace, stat) in &insights.workspaces {
            if stat.cctx >= 25 {
                let ws_ctx = calls
                    .iter()
                    .filter(|c| &c.workspace == workspace && is_cctx_context(c.tool.as_str()))
                    .count();
                if ws_ctx * 20 < stat.cctx {
                    out.push(Advisory {
                        code: "low_context_share",
                        message: format!(
                            "Workspace {workspace} used code_context on only {ws_ctx}/{} ({:.1}%) CCTX calls: prefer #cctxNativeContext / code_context over Grep->Read chains or sequential 150-line file slicing.",
                            stat.cctx,
                            100.0 * ratio(ws_ctx, stat.cctx)
                        ),
                    });
                }
            }
        }
    }
    let shell_lookups: Vec<&CallFacts> = calls
        .iter()
        .filter(|c| c.group == "shell_search_read" && c.eligible_lookup)
        .collect();
    if shell_lookups.len() >= 3 {
        let shell_tok: u64 = shell_lookups.iter().map(|c| c.payload_tokens).sum();
        out.push(Advisory {
            code: "shell_lookup_bypass",
            message: format!(
                "{} eligible source lookups bypassed CCTX via shell commands (~{} payload tok): replace Bash/exec_command rg/grep/sed -n/cat/find with code_context, code_grep, or code_read.",
                shell_lookups.len(),
                shell_tok
            ),
        });
    }
    if lifecycle.config_bust_turns > 0 {
        out.push(Advisory {
            code: "mid_session_config_cache_bust",
            message: format!(
                "{} large-context turns dropped prompt cache (<50% hit) immediately after a mid-session reasoningEffort or model change (+~{:.1} AIC / ${:.2}): keep model and effort stable inside long threads or delegate via subagents.",
                lifecycle.config_bust_turns,
                lifecycle.config_bust_aic,
                lifecycle.config_bust_aic * 0.001,
            ),
        });
    }
    if lifecycle.tool_search_bust_turns >= 2 {
        out.push(Advisory {
            code: "mid_session_tool_search_cache_bust",
            message: format!(
                "{} large-context turns dropped prompt cache (<50% hit) immediately after mid-session `tool_search_tool` schema expansion (+~{:.1} AIC / ${:.2}): load all needed deferred tools once on Turn 0-2 (<45K) and avoid mid-session tool_search calls.",
                lifecycle.tool_search_bust_turns,
                lifecycle.tool_search_bust_aic,
                lifecycle.tool_search_bust_aic * 0.001,
            ),
        });
    }
    if lifecycle.volatile_prefix_updates >= 2 {
        out.push(Advisory {
            code: "volatile_prefix_pollution",
            message: format!(
                "{} `instruction.update` payloads contained volatile ISO timestamps or UUIDs (via `prompt_cache_plan`): strip dynamic timestamps/IDs from persistent instruction updates to protect prompt cache stability.",
                lifecycle.volatile_prefix_updates,
            ),
        });
    }
    if lifecycle.same_model_reapply_bust_turns >= 2 {
        out.push(Advisory {
            code: "same_model_reapply_cache_bust",
            message: format!(
                "{} large-context turns dropped prompt cache (<50% hit) right after a redundant same-model `session.model_change` event (+~{:.1} AIC / ${:.2}): prevent client/automation loops from re-applying the active model or effort mid-thread.",
                lifecycle.same_model_reapply_bust_turns,
                lifecycle.same_model_reapply_bust_aic,
                lifecycle.same_model_reapply_bust_aic * 0.001,
            ),
        });
    }
    if lifecycle.instruction_update_bust_turns >= 2 {
        out.push(Advisory {
            code: "instruction_update_cache_bust",
            message: format!(
                "{} mid/large-context turns (>=30K tok, <70% hit) dropped prompt cache immediately after mid-session `instruction.update` / deferred-tool schema changes (+~{:.1} AIC / ${:.2}): load deferred tools on Turn 0-2 (<45K) and avoid mutating the system prefix mid-session.",
                lifecycle.instruction_update_bust_turns,
                lifecycle.instruction_update_bust_aic,
                lifecycle.instruction_update_bust_aic * 0.001,
            ),
        });
    }
    if lifecycle.subagents_bpe_unpatched {
        out.push(Advisory {
            code: "subagent_formula_unpatched",
            message: "Subagent YAML definitions are unpatched (Formula coverage <100%, likely reset by a VS Code server upgrade): run `python3 scripts/configure_subagents.py --style formula` to restore subagent CCTX adoption and token savings.".into(),
        });
    }
    if lifecycle.instruction_savable_tokens >= 150 || lifecycle.instruction_volatile_files > 0 {
        out.push(Advisory {
            code: "instruction_surface_drift",
            message: format!(
                "Active instruction files have ~{} lossless savable tokens/turn ({} file(s) with volatile timestamps/UUIDs): run `cctx prompt optimize-instructions <path>` to trim standing prefix bloat and keep prompt cache stable.",
                lifecycle.instruction_savable_tokens,
                lifecycle.instruction_volatile_files,
            ),
        });
    }
    if lifecycle.ttl_claude_5m_main_turns >= 2 {
        out.push(Advisory {
            code: "claude_5m_cache_write_cliff",
            message: format!(
                "Claude 5m main-session cache_write cliff: {} turns (5m..30m gap) rewrote ~{} cache-write tok (+~{:.1} AIC / ${:.2} at 1.25x = 25x cache_read); avoid >4m idle gaps mid-task, replace bash sed/grep with 1-turn code_context, and snapshot with `cctx journal` before breaks.",
                lifecycle.ttl_claude_5m_main_turns,
                lifecycle.ttl_claude_5m_main_write_tokens,
                lifecycle.ttl_claude_5m_main_aic,
                lifecycle.ttl_claude_5m_main_aic * 0.001,
            ),
        });
    }
    if lifecycle.ttl_gemini_short_turns >= 2 {
        out.push(Advisory {
            code: "gemini_short_ttl_cliff",
            message: format!(
                "Gemini 4 ~2m implicit-cache TTL cliff: {} main-session turns (2m..30m gap) rebuilt cold prefixes (+~{:.1} AIC / ${:.2}); avoid >90s blocking waits (run async subagents/tests via `tctx`, batch reads in 1 call, and reset near 250K tok with `cctx journal`).",
                lifecycle.ttl_gemini_short_turns,
                lifecycle.ttl_gemini_short_aic,
                lifecycle.ttl_gemini_short_aic * 0.001,
            ),
        });
    }
    if lifecycle.ttl_5m_subagent_turns + lifecycle.ttl_long_main_turns >= 2 {
        out.push(Advisory {
            code: "ttl_cache_expiry",
            message: format!(
                "Idle TTL cache expirations detected: {} subagent turns (>5m gap) and {} main-session turns (>30m/1h gap) rebuilt cold prefixes; batch subagent work within 5m and record state with `cctx journal` before long breaks.",
                lifecycle.ttl_5m_subagent_turns,
                lifecycle.ttl_long_main_turns,
            ),
        });
    }
    if lifecycle.premature_compactions > 0 {
        out.push(Advisory {
            code: "premature_compaction",
            message: format!(
                "{} compactions ran with <5 follow-up turns or repeated within <30 turns (~{} cache-write tok rebuilt at 1.25x-2.0x): avoid habitual `/compact`; use `cctx journal record` + `/clear` when switching to unrelated work.",
                lifecycle.premature_compactions,
                lifecycle.premature_compaction_write_tokens,
            ),
        });
    }
    if lifecycle.subagent_short_cold_spawns >= 2 {
        out.push(Advisory {
            code: "subagent_cold_cache",
            message: format!(
                "{} short subagent runs (<=4 turns) wrote ~{} fresh cache tokens on separate 5m caches: use `pctx batch` + `pctx log` in the main session for log/JSON filtering instead of spawning subagents.",
                lifecycle.subagent_short_cold_spawns,
                lifecycle.subagent_cold_write_tokens,
            ),
        });
    }
    let thinking = total_output_tokens + total_reasoning_tokens;
    if thinking > 0 && total_reasoning_tokens as f64 / thinking as f64 >= REASONING_SHARE_ALERT {
        out.push(Advisory {
            code: "reasoning_share",
            message: format!(
                "Reasoning is {:.0}% of generated tokens: delegate simple lookups to low-effort subagents.",
                100.0 * total_reasoning_tokens as f64 / thinking as f64
            ),
        });
    }
    out
}

fn canonical_cctx_operation(tool: &str) -> Option<&'static str> {
    let lower = tool.trim().to_ascii_lowercase();
    if lower.ends_with("code_context")
        || lower.ends_with("cctxnativecontext")
        || lower.ends_with("_codecontext")
    {
        Some("code_context")
    } else if lower.ends_with("code_read")
        || lower.ends_with("cctxnativeread")
        || lower.ends_with("_coderead")
    {
        Some("code_read")
    } else if lower.ends_with("code_grep")
        || lower.ends_with("cctxnativegrep")
        || lower.ends_with("_codegrep")
    {
        Some("code_grep")
    } else if lower.ends_with("code_files")
        || lower.ends_with("cctxnativefiles")
        || lower.ends_with("_codefiles")
    {
        Some("code_files")
    } else if lower.ends_with("code_workspaces")
        || lower.ends_with("cctxnativeworkspaces")
        || lower.ends_with("_codeworkspaces")
    {
        Some("code_workspaces")
    } else if lower.ends_with("code_status")
        || lower.ends_with("cctxnativestatus")
        || lower.ends_with("_codestatus")
    {
        Some("code_status")
    } else if lower.ends_with("code_sync")
        || lower.ends_with("cctxnativesync")
        || lower.ends_with("_codesync")
    {
        Some("code_sync")
    } else {
        None
    }
}

impl Insights {
    pub fn to_json(&self) -> Value {
        self.to_json_bounded(false)
    }

    pub fn to_json_bounded(&self, compact_bounds: bool) -> Value {
        let trunc_label = |s: &str| -> String {
            if compact_bounds && s.len() > 256 {
                let mut end = 256;
                while !s.is_char_boundary(end) {
                    end -= 1;
                }
                format!("{}…", &s[..end])
            } else {
                s.to_owned()
            }
        };
        let tool_limit = if compact_bounds { 64 } else { usize::MAX };
        let mut sorted_tools: Vec<(&String, &ToolStat)> = self.tools.iter().collect();
        if compact_bounds {
            sorted_tools.sort_by_key(|(_, s)| std::cmp::Reverse(s.calls));
        }
        let tools: Vec<Value> = sorted_tools
            .into_iter()
            .take(tool_limit)
            .map(|(tool, s)| {
                json!({
                    "tool": trunc_label(tool),
                    "calls": s.calls,
                    "failures": s.failures,
                    "failure_causes": s.causes,
                    "offloads": s.offloads,
                    "median_ms": percentile(&s.durations, 0.5),
                    "p95_ms": percentile(&s.durations, 0.95),
                    "p99_ms": percentile(&s.durations, 0.99),
                    "trace_median_ms": percentile(&s.trace_durations, 0.5),
                    "trace_p95_ms": percentile(&s.trace_durations, 0.95),
                    "avg_payload_tokens": if s.calls == 0 { 0 } else { s.payload_tokens / s.calls as u64 },
                })
            })
            .collect();

        // Pool raw duration samples per canonical CCTX operation so medians & P95s across
        // MCP (`code-context-code_*`) and Native (`cctxNative*`) aliases are mathematically exact.
        let mut op_buckets: BTreeMap<&'static str, ToolStat> = BTreeMap::new();
        let mut pooled_source_trace: Vec<f64> = Vec::new();
        let mut pooled_source_wall: Vec<f64> = Vec::new();
        for (tool, s) in &self.tools {
            let Some(op) = canonical_cctx_operation(tool) else {
                continue;
            };
            let b = op_buckets.entry(op).or_default();
            b.calls += s.calls;
            b.failures += s.failures;
            b.offloads += s.offloads;
            b.payload_tokens += s.payload_tokens;
            b.durations.extend_from_slice(&s.durations);
            b.trace_durations.extend_from_slice(&s.trace_durations);
            for (&cause, &cnt) in &s.causes {
                *b.causes.entry(cause).or_default() += cnt;
            }
            if matches!(op, "code_context" | "code_read" | "code_grep" | "code_files") {
                pooled_source_trace.extend_from_slice(&s.trace_durations);
                pooled_source_wall.extend_from_slice(&s.durations);
            }
        }
        pooled_source_trace.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        pooled_source_wall.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mut cctx_operations: Vec<Value> = op_buckets
            .into_iter()
            .map(|(op, mut b)| {
                b.durations
                    .sort_by(|a, c| a.partial_cmp(c).unwrap_or(std::cmp::Ordering::Equal));
                b.trace_durations
                    .sort_by(|a, c| a.partial_cmp(c).unwrap_or(std::cmp::Ordering::Equal));
                let med = percentile(&b.trace_durations, 0.5).or_else(|| percentile(&b.durations, 0.5));
                let p95 = percentile(&b.trace_durations, 0.95).or_else(|| percentile(&b.durations, 0.95));
                json!({
                    "operation": op,
                    "calls": b.calls,
                    "failures": b.failures,
                    "failure_causes": b.causes,
                    "offloads": b.offloads,
                    "median_ms": med,
                    "p95_ms": p95,
                    "wall_median_ms": percentile(&b.durations, 0.5),
                    "wall_p95_ms": percentile(&b.durations, 0.95),
                    "avg_payload_tokens": if b.calls == 0 { 0 } else { b.payload_tokens / b.calls as u64 },
                })
            })
            .collect();
        cctx_operations.sort_by_key(|v| std::cmp::Reverse(v["calls"].as_u64().unwrap_or(0)));
        let source_median_ms = percentile(&pooled_source_trace, 0.5)
            .or_else(|| percentile(&pooled_source_wall, 0.5));
        let source_p95_ms = percentile(&pooled_source_trace, 0.95)
            .or_else(|| percentile(&pooled_source_wall, 0.95));

        let fb_limit = if compact_bounds { 32 } else { usize::MAX };
        let ws_limit = if compact_bounds { 32 } else { usize::MAX };
        let stall_limit = if compact_bounds { 16 } else { usize::MAX };
        let adv_limit = if compact_bounds { 16 } else { usize::MAX };
        let fallbacks: Vec<Value> = self
            .fallbacks
            .iter()
            .take(fb_limit)
            .map(|(tool, s)| {
                json!({
                    "tool": trunc_label(tool),
                    "calls": s.calls,
                    "avg_payload_tokens": if s.calls == 0 { 0 } else { s.payload_tokens / s.calls as u64 },
                    "replace_with": cctx_replacement(tool),
                })
            })
            .collect();
        let workspaces: Vec<Value> = self
            .workspaces
            .iter()
            .take(ws_limit)
            .map(|(workspace, s)| {
                json!({
                    "workspace": trunc_label(workspace),
                    "cctx": s.cctx,
                    "builtin": s.builtin,
                    "adoption_percent": 100.0 * ratio(s.cctx, s.cctx + s.builtin),
                })
            })
            .collect();
        json!({
            "tool_reliability": tools,
            "cctx_operations": cctx_operations,
            "cctx_source_median_ms": source_median_ms,
            "cctx_source_p95_ms": source_p95_ms,
            "builtin_fallbacks": fallbacks,
            "workspace_adoption": workspaces,
            "stalls": self.stalls.iter().take(stall_limit).map(|s| json!({
                "ended_at_unix": s.ended_at, "calls": s.calls, "sessions": s.sessions, "max_ms": s.max_ms,
            })).collect::<Vec<_>>(),
            "advisories": self.advisories.iter().take(adv_limit).map(|a| json!({"code": a.code, "message": trunc_label(&a.message)})).collect::<Vec<_>>(),
        })
    }

    pub fn render(&self) -> Vec<String> {
        let mut out = Vec::new();
        let display = UsageDisplay::terminal();
        let ms = |v: Option<f64>| v.map_or_else(|| "-".into(), |m| format!("{m:.0}ms"));

        let mut tool_rows: Vec<(&String, &ToolStat)> = self.tools.iter().collect();
        tool_rows.sort_by_key(|row| std::cmp::Reverse(row.1.calls));
        let rows: Vec<Vec<String>> = tool_rows
            .into_iter()
            .map(|(tool, s)| {
                let mut causes: Vec<(&&str, &usize)> = s.causes.iter().collect();
                causes.sort_by(|a, b| b.1.cmp(a.1));
                let cause_text = causes
                    .iter()
                    .take(3)
                    .map(|(name, n)| format!("{name}×{n}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                vec![
                    tool.clone(),
                    s.calls.to_string(),
                    s.failures.to_string(),
                    if cause_text.is_empty() { "-".into() } else { cause_text },
                    s.offloads.to_string(),
                    ms(percentile(&s.durations, 0.5)),
                    ms(percentile(&s.durations, 0.95)),
                    ms(percentile(&s.durations, 0.99)),
                    format!("{} tok", if s.calls == 0 { 0 } else { s.payload_tokens / s.calls as u64 }),
                ]
            })
            .collect();
        out.push(String::new());
        out.push(display.cards(
            "4. CCTX TOOL RELIABILITY, FAILURE CAUSES & TAIL LATENCY",
            &["Tool", "Calls", "Fail", "Top Causes", "Offload", "Median", "P95", "P99", "Avg Payload"],
            &rows,
        ));

        let mut fb: Vec<(&String, &FallbackStat)> = self.fallbacks.iter().collect();
        fb.sort_by_key(|row| std::cmp::Reverse(row.1.calls));
        let rows: Vec<Vec<String>> = fb
            .into_iter()
            .map(|(tool, s)| {
                vec![
                    tool.clone(),
                    s.calls.to_string(),
                    format!("{} tok", if s.calls == 0 { 0 } else { s.payload_tokens / s.calls as u64 }),
                    cctx_replacement(tool).into(),
                ]
            })
            .collect();
        out.push(String::new());
        out.push(display.cards(
            "5. BUILT-IN FALLBACKS TO REPLACE (eligible source lookups only)",
            &["Built-in Tool", "Calls", "Avg Payload", "Use Instead"],
            &rows,
        ));

        let mut ws: Vec<(&String, &WorkspaceStat)> = self.workspaces.iter().filter(|(_, s)| s.builtin > 0).collect();
        ws.sort_by_key(|row| std::cmp::Reverse(row.1.builtin));
        let rows: Vec<Vec<String>> = ws
            .into_iter()
            .take(8)
            .map(|(workspace, s)| {
                vec![
                    workspace.clone(),
                    s.cctx.to_string(),
                    s.builtin.to_string(),
                    format!("{:.1}%", 100.0 * ratio(s.cctx, s.cctx + s.builtin)),
                ]
            })
            .collect();
        out.push(String::new());
        out.push(display.cards(
            "6. WORKSPACES WITH THE MOST BUILT-IN FALLBACKS (Top 8)",
            &["Workspace", "CCTX", "Built-in", "Adoption"],
            &rows,
        ));

        out.push(String::new());
        out.push(display.section("7. OPTIMIZATION ADVISORIES", Style::Advisory));
        if self.advisories.is_empty() {
            out.push(display.text("No long sessions, offload spikes or adoption gaps detected.", Style::Muted));
        }
        for (index, advisory) in self.advisories.iter().enumerate() {
            out.push(String::new());
            out.push(display.text(&format!("{:02} / {}", index + 1, advisory.code), Style::Advisory));
            out.push(display.text(&format!("  {}", advisory.message), Style::Normal));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(tool: &str, group: &'static str) -> CallFacts {
        CallFacts {
            workspace: "w".into(),
            tool: tool.into(),
            group,
            success: Some(true),
            eligible_lookup: true,
            ..CallFacts::default()
        }
    }

    #[test]
    fn replacement_maps_builtin_tools_to_native_equivalents() {
        assert_eq!(cctx_replacement("rg"), "cctxNativeGrep");
        assert_eq!(cctx_replacement("grep_search"), "cctxNativeGrep");
        assert_eq!(cctx_replacement("glob"), "cctxNativeFiles");
        assert_eq!(cctx_replacement("view"), "cctxNativeRead");
        assert_eq!(cctx_replacement("read_file"), "cctxNativeRead");
        assert_eq!(cctx_replacement("usages"), "cctxNativeContext");
    }

    fn slow(session: &str, end: f64, ms: f64) -> CallFacts {
        CallFacts {
            session: session.into(),
            completed_at: Some(end),
            duration_ms: Some(ms),
            ..call("cctxNativeRead", "native")
        }
    }

    #[test]
    fn simultaneous_slow_calls_across_sessions_form_one_stall() {
        let calls = vec![
            slow("a", 1000.0, 77_000.0),
            slow("b", 1000.2, 60_000.0),
            slow("c", 1000.4, 34_000.0),
            slow("a", 1000.4, 17_000.0),
            slow("d", 5000.0, 9_000.0),
            slow("a", 8000.0, 9_000.0),
            slow("a", 8000.1, 9_500.0),
            slow("e", 9000.0, 100.0),
        ];
        let stalls = detect_stalls(&calls);
        assert_eq!(stalls, vec![Stall { ended_at: 1000.4, calls: 4, sessions: 3, max_ms: 77_000.0 }]);
        let insights = analyze(&calls, &[], &[], 0, 0);
        let advisory = insights.advisories.iter().find(|a| a.code == "native_stall").expect("stall advisory");
        assert!(advisory.message.contains("4 slow CCTX calls from 3 sessions"), "{}", advisory.message);
        assert!(insights.to_json()["stalls"][0]["max_ms"] == 77_000.0);
    }

    #[test]
    fn models_without_source_lookups_are_not_flagged_for_missing_cctx() {
        let models = vec![ModelFacts { name: "Quiet".into(), turns: 100, lookups: 0, cctx_calls: 0, ..ModelFacts::default() }];
        let insights = analyze(&[], &[], &models, 0, 0);
        assert!(insights.advisories.iter().all(|a| a.code != "model_without_cctx"));
    }

    #[test]
    fn host_delay_beyond_threshold_is_reported() {
        let mut delayed = call("cctxNativeRead", "native");
        delayed.host_delay_ms = Some(60_000.0);
        let mut quick = call("cctxNativeRead", "native");
        quick.host_delay_ms = Some(40.0);
        let insights = analyze(&[delayed, quick], &[], &[], 0, 0);
        let advisory = insights.advisories.iter().find(|a| a.code == "host_dispatch_delay").expect("host delay advisory");
        assert!(advisory.message.starts_with("1/2 timed native calls"), "{}", advisory.message);

        let mut mcp_delayed = call("code-context-code_read", "mcp");
        mcp_delayed.host_delay_ms = Some(3_500.0);
        let mcp_insights = analyze(&[mcp_delayed], &[], &[], 0, 0);
        let mcp_adv = mcp_insights.advisories.iter().find(|a| a.code == "host_dispatch_delay").expect("mcp delay advisory");
        assert!(mcp_adv.message.starts_with("1/1 timed MCP calls"), "{}", mcp_adv.message);
    }

    #[test]
    fn hook_overhead_advisory_reports_slow_extension_hooks() {
        let lifecycle = CacheLifecycleFacts {
            hook_calls: 120,
            hook_slow_calls: 25,
            hook_p95_ms: 410.0,
            hook_total_ms: 18_500.0,
            ..Default::default()
        };
        let insights = analyze_with_lifecycle(&[], &[], &[], 0, 0, &lifecycle);
        let adv = insights
            .advisories
            .iter()
            .find(|a| a.code == "hook_overhead")
            .expect("hook_overhead advisory");
        assert!(adv.message.contains("120 hooks ran"), "{}", adv.message);
        assert!(adv.message.contains("P95 410ms"), "{}", adv.message);
    }

    #[test]
    fn percentile_handles_empty_and_tail() {
        assert_eq!(percentile(&[], 0.5), None);
        let values: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile(&values, 0.95), Some(95.0));
        assert_eq!(percentile(&values, 0.99), Some(99.0));
    }

    #[test]
    fn analysis_reports_failures_fallbacks_and_advisories() {
        let mut failed = call("cctxNativeGrep", "native");
        failed.success = Some(false);
        failed.error_detail = "client_disconnected";
        let mut offloaded = call("code_grep", "mcp");
        offloaded.offloaded = true;
        let mut calls = vec![failed, offloaded];
        calls.extend((0..25).map(|_| call("rg", "builtin_search_read")));
        let sessions = vec![SessionFacts { id: "abcdef0123456789".into(), workspace: "w".into(), turns: 200, used_aic: 100.0 }];
        let models = vec![ModelFacts { name: "M".into(), turns: 30, lookups: 27, cctx_calls: 0, used_aic: 10.0, saved_aic: 1.0, ..ModelFacts::default() }];
        let insights = analyze(&calls, &sessions, &models, 100, 100);
        assert_eq!(insights.tools["cctxNativeGrep"].causes["client_disconnected"], 1);
        assert_eq!(insights.fallbacks["rg"].calls, 25);
        let codes: Vec<&str> = insights.advisories.iter().map(|a| a.code).collect();
        for expected in [
            "long_session",
            "spend_concentration",
            "model_without_cctx",
            "low_adoption_workspace",
            "offload_rate",
            "client_disconnected",
            "reasoning_share",
        ] {
            assert!(codes.contains(&expected), "missing {expected}: {codes:?}");
        }
        let text = insights.render().join("\n");
        assert!(text.contains("cctxNativeGrep") && text.contains("OPTIMIZATION ADVISORIES"));
        assert_eq!(insights.to_json()["builtin_fallbacks"][0]["replace_with"], "cctxNativeGrep");
    }

    #[test]
    fn sequential_slicing_advisory_triggers_above_threshold() {
        let mut sliced = call("cctxNativeRead", "native");
        sliced.sequential_slice = true;
        let mut calls: Vec<CallFacts> = (0..12).map(|_| sliced.clone()).collect();
        calls.extend((0..20).map(|_| call("cctxNativeRead", "native")));
        let insights = analyze(&calls, &[], &[], 0, 0);
        let adv = insights
            .advisories
            .iter()
            .find(|a| a.code == "sequential_slicing")
            .expect("sequential_slicing advisory");
        assert!(adv.message.contains("12/32 (37.5%)"), "{}", adv.message);
    }

    #[test]
    fn gemini_short_ttl_cliff_and_cold_cache_advisories_reflect_two_minute_ttl() {
        let models = vec![ModelFacts {
            name: "Gemini 4 Neon (high)".into(),
            turns: 100,
            lookups: 80,
            cctx_calls: 72,
            used_aic: 200.0,
            saved_aic: 80.0,
            cold_turns: 12,
            cold_excess_aic: 90.0,
            ..ModelFacts::default()
        }];
        let lifecycle = CacheLifecycleFacts {
            ttl_gemini_short_turns: 9,
            ttl_gemini_short_aic: 75.5,
            ..CacheLifecycleFacts::default()
        };
        let insights = analyze_with_lifecycle(&[], &[], &models, 0, 0, &lifecycle);
        let cliff = insights
            .advisories
            .iter()
            .find(|a| a.code == "gemini_short_ttl_cliff")
            .expect("gemini_short_ttl_cliff advisory");
        assert!(cliff.message.contains("9 main-session turns"), "{}", cliff.message);
        assert!(cliff.message.contains("75.5 AIC"), "{}", cliff.message);
        let spike = insights
            .advisories
            .iter()
            .find(|a| a.code == "cold_cache_spike")
            .expect("cold_cache_spike advisory");
        assert!(spike.message.contains("~2m implicit-cache TTL cliff"), "{}", spike.message);
    }

    #[test]
    fn claude_long_context_suggests_autocompact_window_only_for_claude() {
        let claude = ModelFacts {
            name: "claude-opus-5-5 (claude-agent)".into(),
            turns: 150,
            gt200k_turns: 90,
            used_aic: 500.0,
            ..ModelFacts::default()
        };
        let gemini = ModelFacts { name: "gemini-4-neon-high (antigravity)".into(), ..claude.clone() };
        let short = ModelFacts { gt200k_turns: 10, ..claude.clone() };
        let run = |m: ModelFacts| analyze_with_lifecycle(&[], &[], &[m], 0, 0, &CacheLifecycleFacts::default());
        let hit = run(claude);
        let adv = hit.advisories.iter().find(|a| a.code == "claude_autocompact_window").expect("advisory");
        assert!(adv.message.contains("90/150") && adv.message.contains("/autocompact 200k"), "{}", adv.message);
        assert!(adv.message.contains("modelSettings.\"claude-opus-5-5\".autoCompactWindow"), "{}", adv.message);
        assert!(!run(gemini).advisories.iter().any(|a| a.code == "claude_autocompact_window"));
        assert!(!run(short).advisories.iter().any(|a| a.code == "claude_autocompact_window"));
    }

    #[test]
    fn gemini_read_bash_poll_storm_and_stateless_fast_prefix_break_advisories_fire() {
        let models = vec![ModelFacts {
            name: "Gemini 4 Neon (high)".into(),
            turns: 200,
            lookups: 100,
            cctx_calls: 96,
            used_aic: 250.0,
            saved_aic: 90.0,
            read_bash_calls: 30,
            fast_prefix_break_turns: 8,
            fast_prefix_break_aic: 45.0,
            async_wake_turns: 40,
            async_wake_cold_turns: 8,
            async_wake_cold_aic: 62.0,
            gt200k_turns: 160,
            api_endpoint: Some("/chat/completions".into()),
            ..ModelFacts::default()
        }];
        let insights = analyze_with_lifecycle(&[], &[], &models, 0, 0, &CacheLifecycleFacts::default());
        assert!(insights.advisories.iter().any(|a| a.code == "read_bash_poll_storm"));
        assert!(insights
            .advisories
            .iter()
            .any(|a| a.code == "stateless_fast_prefix_break" && a.message.contains("/chat/completions")));
        assert!(insights
            .advisories
            .iter()
            .any(|a| a.code == "async_notification_cache_break" && a.message.contains("8/40")));
    }

    #[test]
    fn instruction_update_same_model_and_subagent_unpatched_advisories_fire() {
        let lifecycle = CacheLifecycleFacts {
            tool_search_bust_turns: 5,
            tool_search_bust_aic: 120.0,
            volatile_prefix_updates: 3,
            instruction_update_bust_turns: 4,
            instruction_update_bust_aic: 85.0,
            same_model_reapply_bust_turns: 3,
            same_model_reapply_bust_aic: 62.5,
            subagents_bpe_unpatched: true,
            instruction_savable_tokens: 210,
            instruction_volatile_files: 1,
            ..CacheLifecycleFacts::default()
        };
        let insights = analyze_with_lifecycle(&[], &[], &[], 0, 0, &lifecycle);
        assert!(insights
            .advisories
            .iter()
            .any(|a| a.code == "mid_session_tool_search_cache_bust" && a.message.contains("120.0 AIC")));
        assert!(insights
            .advisories
            .iter()
            .any(|a| a.code == "volatile_prefix_pollution" && a.message.contains("3 `instruction.update`")));
        assert!(insights
            .advisories
            .iter()
            .any(|a| a.code == "instruction_update_cache_bust" && a.message.contains("85.0 AIC")));
        assert!(insights
            .advisories
            .iter()
            .any(|a| a.code == "same_model_reapply_cache_bust" && a.message.contains("62.5 AIC")));
        assert!(insights
            .advisories
            .iter()
            .any(|a| a.code == "subagent_formula_unpatched" && a.message.contains("configure_subagents.py")));
        assert!(insights
            .advisories
            .iter()
            .any(|a| a.code == "instruction_surface_drift" && a.message.contains("210 lossless")));
    }
}
