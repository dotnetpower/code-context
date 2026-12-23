use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use super::codex::{MAX_JSONL_LINE_BYTES, read_bounded_jsonl_line};
use super::rates::{TokenRates, rates_for_openai_or_generic};

const MAX_ANTIGRAVITY_TRANSCRIPTS: usize = 512;

#[derive(Clone)]
pub(crate) struct AntigravityTurnParsed {
    pub ts: f64,
    pub session: String,
    pub agent_id: String,
    pub model: String,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub duration_ms: f64,
    pub rates: TokenRates,
    pub est_nano_aiu: u64,
}

#[derive(Clone)]
pub(crate) struct AntigravityToolCallParsed {
    pub session: String,
    pub agent_id: String,
    pub call_id: String,
    pub tool: String,
    pub args: Value,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub started_at: f64,
    pub completed_at: Option<f64>,
    pub success: Option<bool>,
    pub output_text: Option<String>,
}

#[derive(Default)]
pub(crate) struct AntigravityIngestResult {
    pub turns: Vec<AntigravityTurnParsed>,
    pub calls: Vec<AntigravityToolCallParsed>,
    pub session_cwds: Vec<(String, String)>,
    pub active_sessions: Vec<String>,
}

/// Normalizes Antigravity compact-transcript argument objects where field values are often
/// serialized as JSON strings (e.g. `"Path": "\"/abs/file\""` or `"ranges": "[{...}]"`).
pub(crate) fn normalize_tool_args(raw: Option<&Value>) -> Value {
    let Some(val) = raw else {
        return Value::Object(Map::new());
    };
    let Some(obj) = val.as_object() else {
        return val.clone();
    };
    let mut out = Map::with_capacity(obj.len());
    for (k, v) in obj {
        let decoded = match v.as_str() {
            Some(s) => {
                let trimmed = s.trim();
                if (trimmed.starts_with('"') && trimmed.ends_with('"'))
                    || (trimmed.starts_with('[') && trimmed.ends_with(']'))
                    || (trimmed.starts_with('{') && trimmed.ends_with('}'))
                {
                    serde_json::from_str::<Value>(trimmed).unwrap_or_else(|_| v.clone())
                } else {
                    v.clone()
                }
            }
            None => v.clone(),
        };
        out.insert(k.clone(), decoded);
    }
    Value::Object(out)
}

fn parse_created_at_ts(event: &Value, parse_ts: fn(&Value) -> Option<f64>) -> Option<f64> {
    if let Some(ts) = parse_ts(event) {
        return Some(ts);
    }
    let raw = event.get("created_at")?.as_str()?;
    let synthetic = serde_json::json!({ "timestamp": raw });
    parse_ts(&synthetic)
}

fn parse_step_content_timestamps(
    content: &str,
    parse_ts: fn(&Value) -> Option<f64>,
) -> (Option<f64>, Option<f64>) {
    let mut created_at = None;
    let mut completed_at = None;
    for line in content.lines().take(6) {
        if let Some(rest) = line.strip_prefix("Created At:") {
            let synthetic = serde_json::json!({ "timestamp": rest.trim() });
            created_at = parse_ts(&synthetic);
        } else if let Some(rest) = line.strip_prefix("Completed At:") {
            let synthetic = serde_json::json!({ "timestamp": rest.trim() });
            completed_at = parse_ts(&synthetic);
        }
        if created_at.is_some() && completed_at.is_some() {
            break;
        }
    }
    (created_at, completed_at)
}

fn infer_root_from_args(args: &Value) -> Option<String> {
    if let Some(root) = args.get("root").and_then(Value::as_str)
        && root.starts_with('/')
    {
        return Some(root.to_owned());
    }
    None
}

pub(crate) fn ingest_antigravity_home(
    state_home: &Path,
    cutoff: f64,
    now: f64,
    parse_ts: fn(&Value) -> Option<f64>,
) -> AntigravityIngestResult {
    let mut out = AntigravityIngestResult::default();
    let gemini_dir = state_home.join(".gemini");
    if !gemini_dir.is_dir() {
        return out;
    }

    let mut candidates: Vec<(PathBuf, String, f64)> = Vec::new();
    for product in ["antigravity", "antigravity-ide", "antigravity-cli"] {
        let brain_dir = gemini_dir.join(product).join("brain");
        let Ok(entries) = std::fs::read_dir(&brain_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(cid) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if cid == "tempmediaStorage" {
                continue;
            }
            let transcript = path
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            let Ok(meta) = std::fs::symlink_metadata(&transcript) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            if mtime < cutoff - 60.0 {
                continue;
            }
            candidates.push((transcript, format!("agy:{cid}"), mtime));
        }
    }

    candidates.sort_by(|a, b| b.2.total_cmp(&a.2));
    candidates.truncate(MAX_ANTIGRAVITY_TRANSCRIPTS);

    for (transcript_path, session_id, _) in candidates {
        let Ok(file) = std::fs::File::open(&transcript_path) else {
            continue;
        };
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        let mut session_active = false;
        let mut is_browser_subagent = false;
        let mut inferred_cwd: Option<String> = None;
        // expected_step -> (call_idx, Option<(turn_idx, planner_ts)>)
        let mut pending_by_step: BTreeMap<u64, (usize, Option<(usize, f64)>)> = BTreeMap::new();
        let session_turns_start = out.turns.len();
        let session_calls_start = out.calls.len();

        while let Ok(Some(within_cap)) =
            read_bounded_jsonl_line(&mut reader, &mut line, MAX_JSONL_LINE_BYTES)
        {
            if !within_cap || line.trim().is_empty() {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(ts) = parse_created_at_ts(&event, parse_ts) else {
                continue;
            };
            if ts < cutoff || ts > now + 300.0 {
                continue;
            }
            let ev_type = event.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "PLANNER_RESPONSE" => {
                    session_active = true;
                    let model = event
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or("gemini-4-neon-high")
                        .to_owned();
                    let uncached_in = event
                        .get("input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let cache_read = event
                        .get("cache_read_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let out_tok = event
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let total_in = uncached_in.saturating_add(cache_read);
                    let mut this_turn_idx = None;
                    if total_in > 0 || out_tok > 0 {
                        let rates = rates_for_openai_or_generic(&model, 0, 0);
                        let est_aic = (uncached_in as f64) * rates.input
                            + (cache_read as f64) * rates.cache_read
                            + (out_tok as f64) * rates.output;
                        this_turn_idx = Some(out.turns.len());
                        out.turns.push(AntigravityTurnParsed {
                            ts,
                            session: session_id.clone(),
                            agent_id: "main".to_owned(),
                            model: model.clone(),
                            input_tokens: total_in,
                            cache_read_tokens: cache_read,
                            output_tokens: out_tok,
                            duration_ms: 0.0,
                            rates,
                            est_nano_aiu: (est_aic * 1_000_000_000.0).round() as u64,
                        });
                    }

                    let planner_step = event
                        .get("step_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if let Some(tool_calls) = event.get("tool_calls").and_then(Value::as_array) {
                        for (idx, tc) in tool_calls.iter().enumerate() {
                            let Some(tool_name) = tc.get("name").and_then(Value::as_str) else {
                                continue;
                            };
                            if tool_name == "webview_browser" {
                                is_browser_subagent = true;
                            }
                            let args = normalize_tool_args(tc.get("args"));
                            if inferred_cwd.is_none() {
                                inferred_cwd = infer_root_from_args(&args);
                            }
                            let expected_step = planner_step.saturating_add(1 + idx as u64);
                            let call_idx = out.calls.len();
                            out.calls.push(AntigravityToolCallParsed {
                                session: session_id.clone(),
                                agent_id: "main".to_owned(),
                                call_id: format!("step_{expected_step}"),
                                tool: tool_name.to_owned(),
                                args,
                                cwd: inferred_cwd.clone(),
                                model: Some(model.clone()),
                                started_at: ts,
                                completed_at: None,
                                success: None,
                                output_text: None,
                            });
                            let turn_ref = this_turn_idx.map(|ti| (ti, ts));
                            pending_by_step.insert(expected_step, (call_idx, turn_ref));
                        }
                    }
                }
                "GENERIC" => {
                    if let Some(step_idx) = event.get("step_index").and_then(Value::as_u64)
                        && let Some((call_idx, turn_ref)) = pending_by_step.remove(&step_idx)
                        && let Some(call) = out.calls.get_mut(call_idx)
                    {
                        let status = event.get("status").and_then(Value::as_str).unwrap_or("");
                        call.success = Some(!status.eq_ignore_ascii_case("ERROR"));
                        if let Some(content) = event.get("content").and_then(Value::as_str) {
                            let (c_start, c_end) =
                                parse_step_content_timestamps(content, parse_ts);
                            if let (Some(cs), Some(ce)) = (c_start, c_end)
                                && ce >= cs
                            {
                                call.started_at = cs;
                                call.completed_at = Some(ce);
                                if let Some((ti, planner_ts)) = turn_ref
                                    && let Some(turn) = out.turns.get_mut(ti)
                                    && turn.duration_ms <= 0.0
                                    && cs > planner_ts
                                {
                                    let dur_ms = (cs - planner_ts) * 1000.0;
                                    if (500.0..=30_000.0).contains(&dur_ms) {
                                        turn.duration_ms = dur_ms;
                                    }
                                }
                            } else {
                                call.completed_at = Some(ts);
                            }
                            call.output_text = Some(content.to_owned());
                        } else {
                            call.completed_at = Some(ts);
                        }
                    }
                }
                _ => {}
            }
        }

        if session_active {
            if is_browser_subagent {
                for turn in &mut out.turns[session_turns_start..] {
                    turn.agent_id = "subagent:browser".to_owned();
                }
                for call in &mut out.calls[session_calls_start..] {
                    call.agent_id = "subagent:browser".to_owned();
                }
            }
            out.active_sessions.push(session_id.clone());
            if let Some(cwd) = inferred_cwd {
                out.session_cwds.push((session_id, cwd.clone()));
                for call in &mut out.calls[session_calls_start..] {
                    if call.cwd.is_none() {
                        call.cwd = Some(cwd.clone());
                    }
                }
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_quoted_compact_transcript_args() {
        let raw = serde_json::json!({
            "Path": "\"/home/user/proj/src/lib.rs\"",
            "CommandLine": "\"grep -rn foo src/\"",
            "ranges": "[{\"path\":\"src/lib.rs\",\"start\":1,\"end\":50}]",
            "limit": 20
        });
        let norm = normalize_tool_args(Some(&raw));
        assert_eq!(norm["Path"], "/home/user/proj/src/lib.rs");
        assert_eq!(norm["CommandLine"], "grep -rn foo src/");
        assert!(norm["ranges"].is_array());
        assert_eq!(norm["limit"], 20);
    }

    #[test]
    fn ingests_antigravity_transcript_turns_and_tool_calls() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let log_dir = tmp
            .path()
            .join(".gemini/antigravity/brain/conv-abc/.system_generated/logs");
        std::fs::create_dir_all(&log_dir).expect("mkdir");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_secs_f64();
        let ts_iso = "2026-12-21T15:00:00Z";
        let transcript = format!(
            "{}\n{}\n{}\n",
            serde_json::json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "created_at": ts_iso,
                "model": "gemini-4-neon-high",
                "input_tokens": 5000,
                "cache_read_tokens": 20000,
                "output_tokens": 300,
                "tool_calls": [
                    {"name": "mcp_code-context_cctx_code_context", "args": {"root": "\"/proj\"", "pattern": "\"foo\""}},
                    {"name": "run_command", "args": {"CommandLine": "\"rg bar src/\""}}
                ]
            }),
            serde_json::json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": ts_iso,
                "content": "CCTX_TRACE {\"total_ms\":1.5}"
            }),
            serde_json::json!({
                "step_index": 3,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": ts_iso,
                "content": "src/a.rs:1:bar"
            }),
        );
        std::fs::write(log_dir.join("transcript.jsonl"), transcript).expect("write");
        let res = ingest_antigravity_home(tmp.path(), 0.0, now + 86_400.0 * 365.0, |_| {
            Some(1_797_865_200.0)
        });
        assert_eq!(res.active_sessions, vec!["agy:conv-abc"]);
        assert_eq!(res.turns.len(), 1);
        assert_eq!(res.turns[0].input_tokens, 25_000);
        assert_eq!(res.turns[0].cache_read_tokens, 20_000);
        assert_eq!(res.turns[0].output_tokens, 300);
        assert_eq!(res.calls.len(), 2);
        assert_eq!(res.calls[0].tool, "mcp_code-context_cctx_code_context");
        assert_eq!(res.calls[0].success, Some(true));
        assert_eq!(res.calls[0].cwd.as_deref(), Some("/proj"));
        assert_eq!(res.calls[1].tool, "run_command");
        assert_eq!(res.calls[1].args["CommandLine"], "rg bar src/");
    }

    #[test]
    fn parses_step_wall_clock_turn_duration_and_tags_browser_subagent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let log_dir = tmp
            .path()
            .join(".gemini/antigravity/brain/conv-browser/.system_generated/logs");
        std::fs::create_dir_all(&log_dir).expect("mkdir");
        let transcript = format!(
            "{}\n{}\n",
            serde_json::json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-12-23T13:02:28Z",
                "model": "gemini-4-hydrogen-tiered-high",
                "input_tokens": 2000,
                "cache_read_tokens": 18000,
                "output_tokens": 200,
                "tool_calls": [
                    {"name": "webview_browser", "args": {"action": "\"open\""}}
                ]
            }),
            serde_json::json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-23T13:02:34Z",
                "content": "Created At: 2026-12-23T22:02:34+09:00\nCompleted At: 2026-12-23T22:02:36+09:00\nOK"
            }),
        );
        std::fs::write(log_dir.join("transcript.jsonl"), transcript).expect("write");
        let res = ingest_antigravity_home(tmp.path(), 0.0, 2_000_000_000.0, |ev| {
            let s = ev.get("timestamp")?.as_str()?;
            match s {
                "2026-12-23T13:02:28Z" => Some(1_798_030_948.0),
                "2026-12-23T13:02:34Z" | "2026-12-23T22:02:34+09:00" => Some(1_798_030_954.0),
                "2026-12-23T22:02:36+09:00" => Some(1_798_030_956.0),
                _ => None,
            }
        });
        assert_eq!(res.turns.len(), 1);
        assert_eq!(res.turns[0].agent_id, "subagent:browser");
        assert!((res.turns[0].duration_ms - 6000.0).abs() < 1e-6);
        assert_eq!(res.calls.len(), 1);
        assert_eq!(res.calls[0].agent_id, "subagent:browser");
        assert!((res.calls[0].started_at - 1_798_030_954.0).abs() < 1e-6);
        assert!((res.calls[0].completed_at.unwrap() - 1_798_030_956.0).abs() < 1e-6);
    }
}
