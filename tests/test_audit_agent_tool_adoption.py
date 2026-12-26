import importlib.util
import json
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).parents[1] / "scripts" / "audit_agent_tool_adoption.py"
SPEC = importlib.util.spec_from_file_location("audit_agent_tool_adoption", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(MODULE)


def event(timestamp, channel, action):
    return json.dumps(
        {
            "_ahpLog": {"ts": timestamp},
            "params": {"channel": channel, "action": action},
        }
    )


class AdoptionAuditTests(unittest.TestCase):
    def test_claude_plugin_tools_count_as_cctx(self):
        for tool in ("code_context", "code_grep", "code_read", "code_files"):
            self.assertEqual(MODULE.classify(f"mcp__plugin_code-context_code-context__{tool}"), "mcp")

    def test_expected_cache_misses_are_separate_from_empty_results_and_actual_load_failures(self):
        calls = [
            {"tool": "code-context-code_read", "success": False,
             "error": {"message": "MCP server 'code-context': CACHE_MISS root=/repo state=loading"}},
            {"tool": "cctxNativeContext", "success": False,
             "error": "CACHE_LOAD_FAILED root=/repo: source exceeds configured limit"},
            {"tool": "cctxNativeRead", "success": False, "error": "access denied"},
            {"tool": "code-context-code_read", "success": True, "useful": True,
             "error": "CACHE_MISS root=source-text-is-not-an-error"},
            {"tool": "view", "success": False, "error": "CACHE_MISS root=not-cctx"},
        ]
        counts = MODULE.outcome_counts(calls)
        self.assertEqual(counts["expected_cache_misses"], 1)
        self.assertEqual(counts["cache_load_failures"], 1)
        self.assertEqual(counts["useful_results"], 1)
        self.assertEqual(counts["empty_results"], 0)
        self.assertEqual(sum(call["success"] is False for call in calls), 4)

    def test_filters_by_event_time_scopes_call_ids_and_handles_reordered_files(self):
        now = 1_800_000_000.0
        recent = "2027-01-15T08:00:00+00:00"
        stale = "2027-01-14T00:00:00+00:00"
        with tempfile.TemporaryDirectory() as directory:
            trace = Path(directory) / "trace.jsonl"
            trace.write_text(
                "\n".join(
                    [
                        event(
                            stale,
                            "ahp-chat:stale",
                            {
                                "type": "chat/toolCallStart",
                                "toolCallId": "same",
                                "toolName": "rg",
                            },
                        ),
                        event(
                            recent,
                            "ahp-chat:first",
                            {
                                "type": "chat/toolCallComplete",
                                "toolCallId": "same",
                                "result": {"success": True},
                            },
                        ),
                        event(
                            recent,
                            "ahp-chat:first",
                            {
                                "type": "chat/toolCallStart",
                                "toolCallId": "same",
                                "toolName": "code-context-code_context",
                            },
                        ),
                        event(
                            recent,
                            "ahp-chat:second",
                            {
                                "type": "chat/toolCallStart",
                                "toolCallId": "same",
                                "toolName": "view",
                            },
                        ),
                        event(
                            recent,
                            "ahp-chat:second",
                            {
                                "type": "chat/toolCallComplete",
                                "toolCallId": "same",
                                "result": {"success": False, "error": "denied"},
                            },
                        ),
                        event(
                            recent,
                            "ahp-chat:incomplete",
                            {
                                "type": "chat/toolCallStart",
                                "toolCallId": "missing-success",
                                "toolName": "code-context-code_read",
                            },
                        ),
                        event(
                            recent,
                            "ahp-chat:incomplete",
                            {
                                "type": "chat/toolCallComplete",
                                "toolCallId": "missing-success",
                                "result": {},
                            },
                        ),
                    ]
                )
            )
            report = MODULE.build_report([trace], hours=24, now=now)
        self.assertEqual(report["schema"], 5)
        self.assertEqual(report["chats_with_events"], 3)
        self.assertEqual(report["tool_calls"], 3)
        self.assertEqual(
            report["groups"]["mcp"]["code-context-code_context"]["successes"], 1
        )
        self.assertEqual(
            report["groups"]["mcp"]["code-context-code_read"]["incomplete"], 1
        )
        self.assertEqual(
            report["groups"]["builtin_search_read"]["view"]["failures"], 1
        )
        self.assertNotIn("rg", report["groups"]["builtin_search_read"])
        self.assertEqual(report["group_totals"]["mcp"]["sessions"], 2)
        self.assertEqual(report["group_totals"]["mcp"]["successes"], 1)

    def test_rejects_non_positive_hours(self):
        with self.assertRaisesRegex(Exception, "greater than zero"):
            MODULE.positive_hours("0")

    def test_results_distinguish_success_from_empty_and_unknown(self):
        for payload, expected in [
            ({"total_matches": 0}, False),
            ({"search": {"total_matches": 2}}, True),
            ({"content": [{"type": "text", "text": '{"paths":["a.rs"],"total_matches":1}'}]}, True),
            ({"content": "matches=0 truncated=false"}, False),
            ({"content": "files=2 truncated=true\na.rs"}, True),
            ({"content": '[{"lines":["source"]}]'}, True),
            ({"content": '{"paths":["a.rs"],"total_matches":1}\nCCTX_TRACE {"trace_id":"t1","operation":"code_files","success":true}'}, True),
            ({"content": "page=true complete=false\nExplicit read page\n--- a.rs:1-10 sha256=" + "a" * 64 + "\n1: ok\nnext_ranges=[]"}, True),
            ({"content": "Output too large to read at once (14.2 KB). Saved to: /tmp/out.txt\n\nPreview (first 500 chars):\n--- src/a.rs:1-50 sha256=" + "b" * 64 + "\n1: fn main() {}"}, True),
            ({"content": "omitted"}, None),
            ({"success": True}, None),
            ({"total_matches": True}, None),
        ]:
            with self.subTest(payload=payload):
                self.assertIs(MODULE.result_usefulness(payload), expected)

    def test_session_events_measure_actual_calls_and_nonempty_results(self):
        with tempfile.TemporaryDirectory() as directory:
            trace = Path(directory) / "events.jsonl"
            records = []
            for number, (tool, payload) in enumerate([
                ("cctxNativeContext", '{"search":{"total_matches":0}}'),
                ("code-context-code_files", '{"paths":["a.rs"],"total_matches":1}'),
                ("cctxNativeRead", "omitted"),
                ("view", "text"),
                ("tool_search_tool", "catalog"),
                ("code-context-code_workspaces", "[]"),
            ]):
                records.extend([
                    {"type": "tool.execution_start", "timestamp": "2027-01-15T08:00:00Z",
                     "data": {"toolName": tool, "toolCallId": str(number)}},
                    {"type": "tool.execution_complete", "timestamp": "2027-01-15T08:00:01Z",
                     "data": {"toolCallId": str(number), "success": True,
                              "result": {"content": payload}}},
                ])
            trace.write_text("\n".join(map(json.dumps, records)))
            report = MODULE.build_report([trace], 24, now=1_800_000_010)
        self.assertEqual(report["lookup_adoption"], {
            "lookup_calls": 4, "code_context_calls": 3, "selection_percent": 75.0,
            "useful_results": 1, "empty_results": 1, "unmeasured_successes": 1,
            "expected_cache_misses": 0, "cache_load_failures": 0,
        })
        self.assertFalse(report["catalog_exposure"]["verified"])
        self.assertEqual(report["group_totals"]["mcp"]["empty_results"], 0)

    def test_eligibility_never_counts_legitimate_fallback_or_unknown_as_eligible(self):
        now = 1_800_000_010
        coverage = {
            "generated_at_unix": now,
            "roots": [{"registration": {"root": "/repo", "scopes": ["src"], "globs": ["*.ts"]},
                       "files": ["src/a.ts"]}],
        }
        fixtures = [
            ("view", {"path": "/repo/src/a.ts"}, "eligible"),
            ("cctxNativeRead", {"ranges": [{"path": "src/a.ts"}]}, "eligible"),
            ("view", {"path": "/repo/README.md"}, "legitimate_fallback"),
            ("view", {"path": "/repo/.github/test.ts"}, "legitimate_fallback"),
            ("view", {"path": "/tmp/output.txt"}, "legitimate_fallback"),
            ("view", {"path": "/tmp/output.txt"}, "legitimate_fallback"),
            ("view", {"path": "/tmp/1793-copilot-tool-output-abc.txt"}, "legitimate_fallback"),
            ("view", {"path": "/repo.worktrees/one/src/a.ts"}, "legitimate_fallback"),
            ("rg", {"paths": "/repo/src"}, "unknown"),
            ("grep", {"path": "/repo/src"}, "unknown"),
            ("bash", {"command": "rg needle src"}, "unknown"),
            ("view", {"path": "relative.ts"}, "legitimate_fallback"),
            ("view", {"path": "/repo/../private.ts"}, "unknown"),
        ]
        for tool, arguments, expected in fixtures:
            with self.subTest(tool=tool, arguments=arguments):
                verdict = MODULE.request_eligibility(tool, arguments, "/repo", coverage, now)
                self.assertEqual(verdict["classification"], expected)
        stale = {**coverage, "generated_at_unix": now - 601}
        self.assertEqual(MODULE.request_eligibility("view", {"path": "/repo/src/a.ts"},
                         "/repo", stale, now)["classification"], "unknown")
        preparable = {**coverage, "preparation_candidates": {"roots": [
            {"root": "/repo.worktrees/one", "parent": "/repo"},
        ]}}
        verdict = MODULE.request_eligibility("view", {"path": "/repo.worktrees/one/src/a.ts"},
                                             "/repo", preparable, now)
        self.assertEqual(verdict, {"classification": "unknown",
                                  "reason": "authorized_worktree_requires_preparation"})
        incomplete = {**coverage, "preparation_candidates": {"roots": [], "truncated": True}}
        verdict = MODULE.request_eligibility("view", {"path": "/unseen/worktree/a.ts"},
                                             "/repo", incomplete, now)
        self.assertEqual(verdict["classification"], "unknown")

    def test_first_twenty_eligible_calls_are_scoped_per_session(self):
        calls = []
        for index in range(25):
            calls.append({
                "tool": "cctxNativeRead" if index < 18 else "view",
                "eligibility": {"classification": "eligible", "reason": "admitted_file"},
                "started_at": index, "success": True, "useful": True,
            })
        calls.append({"tool": "view", "eligibility": {"classification": "legitimate_fallback", "reason": "hidden"},
                      "started_at": -1, "success": True})
        sample = MODULE.session_adoption(calls, 20)["first_eligible_sample"]
        self.assertEqual(sample["selection_percent"], 90)
        self.assertEqual(sample["count"], 20)
        self.assertEqual(sample["avoidable_builtin_calls"], 2)

    def test_channel_less_calls_are_isolated_by_trace_file(self):
        now = 1_800_000_000.0
        timestamp = "2027-01-15T08:00:00+00:00"
        with tempfile.TemporaryDirectory() as directory:
            paths = []
            for index, tool in enumerate(("code-context-code_grep", "view")):
                trace = Path(directory) / f"trace-{index}.jsonl"
                trace.write_text(
                    "\n".join(
                        [
                            event(
                                timestamp,
                                "",
                                {
                                    "type": "chat/toolCallStart",
                                    "toolCallId": "same",
                                    "toolName": tool,
                                },
                            ),
                            event(
                                timestamp,
                                "",
                                {
                                    "type": "chat/toolCallComplete",
                                    "toolCallId": "same",
                                    "result": {"success": True},
                                },
                            ),
                        ]
                    )
                )
                paths.append(trace)
            report = MODULE.build_report(paths, hours=24, now=now)
        self.assertEqual(report["tool_calls"], 2)
        self.assertEqual(report["group_totals"]["mcp"]["calls"], 1)
        self.assertEqual(report["group_totals"]["builtin_search_read"]["calls"], 1)

    def test_malformed_event_envelopes_are_ignored(self):
        self.assertIsNone(MODULE.event_timestamp({"_ahpLog": "invalid"}))

    def test_atomic_write_replaces_complete_report(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "report.json"
            output.write_text("old")
            MODULE.atomic_write(output, '{"schema": 2}')
            self.assertEqual(output.read_text(), '{"schema": 2}')

    def test_classifies_vscode_copilot_native_mcp_and_builtin_tools(self):
        self.assertEqual(MODULE.classify("cctxNativeContext"), "native")
        self.assertEqual(MODULE.classify("code-context-native_codeRead"), "native")
        self.assertEqual(MODULE.classify("code-context-code_grep"), "mcp")
        self.assertEqual(MODULE.classify("code_context"), "mcp")
        for web in ("web_search", "web_fetch", "tool_search_tool"):
            self.assertEqual(MODULE.classify(web), "other")
        for builtin in (
            "copilot_findFiles",
            "copilot_findTextInFiles",
            "copilot_readFile",
            "read_file",
            "grep_search",
            "find_by_name",
        ):
            self.assertEqual(MODULE.classify(builtin), "builtin_search_read", builtin)

    def test_request_eligibility_supports_multi_agent_aliases_and_anchor_suffixes(self):
        coverage = {
            "generated_at_unix": 1000.0,
            "roots": [
                {
                    "registration": {"root": "/repo", "scopes": ["."], "globs": ["*.md", "*.rs"]},
                    "files": ["docs/guide.md", "src/query.rs"],
                }
            ],
        }
        res_anchor = MODULE.request_eligibility(
            "cctxNativeRead",
            {"workspace_root": "/repo", "file_path": "docs/guide.md#install-setup"},
            None,
            coverage,
            1005.0,
        )
        self.assertEqual(res_anchor["classification"], "eligible")
        res_line = MODULE.request_eligibility(
            "read_file",
            {"projectRoot": "/repo", "filepath": "src/query.rs:120:5"},
            None,
            coverage,
            1005.0,
        )
        self.assertEqual(res_line["classification"], "eligible")

    def test_model_usage_token_summary_and_pretty_dashboard_rendering(self):
        with tempfile.TemporaryDirectory() as directory:
            sess_dir = Path(directory) / "sess-abc"
            sess_dir.mkdir(parents=True)
            trace = sess_dir / "events.jsonl"
            records = [
                {
                    "type": "session.start",
                    "timestamp": "2027-01-15T07:59:59Z",
                    "data": {"context": {"cwd": "/home/dev/code-context"}},
                },
                {
                    "type": "session.usage_record",
                    "timestamp": "2027-01-15T08:00:00Z",
                    "data": {
                        "usage": {
                            "model": "gemini-4-argon",
                            "modelDisplayName": "Gemini 4 Argon",
                            "reasoningEffort": "high",
                            "inputTokens": 80_000,
                            "cacheReadTokens": 76_000,
                            "outputTokens": 500,
                            "reasoningTokens": 300,
                            "duration": 6400,
                            "timeToFirstTokenMs": 1200,
                        }
                    },
                },
                {
                    "type": "tool.execution_start",
                    "timestamp": "2027-01-15T08:00:01Z",
                    "data": {
                        "toolName": "cctxNativeContext",
                        "toolCallId": "c1",
                        "model": "gemini-4-argon",
                        "arguments": {"pattern": "Resident"},
                    },
                },
                {
                    "type": "tool.execution_complete",
                    "timestamp": "2027-01-15T08:00:02Z",
                    "data": {
                        "toolCallId": "c1",
                        "model": "gemini-4-argon",
                        "success": True,
                        "result": {"content": "--- src/resident.rs:1-10\n1: pub struct Resident {}"},
                    },
                },
            ]
            trace.write_text("\n".join(map(json.dumps, records)))
            report = MODULE.build_report([trace], 24, now=1_800_000_010)
            self.assertIn("gemini-4-argon", report["model_usage"])
            m = report["model_usage"]["gemini-4-argon"]
            self.assertEqual(m["display_name"], "Gemini 4 Argon")
            self.assertEqual(m["turns"], 1)
            self.assertEqual(m["input_tokens"], 80_000)
            self.assertEqual(m["prompt_cache_hit_percent"], 95.0)
            self.assertEqual(m["cctx_calls"], 1)
            self.assertEqual(m["cctx_cache_hit_percent"], 100.0)
            self.assertEqual(m["turn_compression_calls"], 1)
            self.assertGreater(report["token_summary"]["estimated_total_tokens_saved"], 1500)
            pretty = MODULE.format_pretty_report(report)
            self.assertIn("Gemini 4 Argon (high)", pretty)
            self.assertIn("code-context", pretty)
            self.assertIn("100.0%", pretty)

    def test_subagent_usage_isolation_and_configure_subagents_idempotence(self):
        with tempfile.TemporaryDirectory() as directory:
            sess_dir = Path(directory) / "sess-sub"
            sess_dir.mkdir(parents=True)
            trace = sess_dir / "events.jsonl"
            records = [
                {
                    "type": "session.start",
                    "timestamp": "2027-01-15T07:59:59Z",
                    "data": {"context": {"cwd": "/home/dev/code-context"}},
                },
                {
                    "type": "session.usage_record",
                    "timestamp": "2027-01-15T08:00:00Z",
                    "data": {
                        "usage": {
                            "model": "gpt-6.1-sol",
                            "modelDisplayName": "GPT-6.1 Sol",
                            "reasoningEffort": "high",
                            "inputTokens": 50_000,
                            "cacheReadTokens": 48_000,
                            "outputTokens": 400,
                        }
                    },
                },
                {
                    "type": "subagent.started",
                    "timestamp": "2027-01-15T08:00:01Z",
                    "agentId": "sub-1",
                    "data": {
                        "toolCallId": "tc-task-1",
                        "agentName": "explore",
                        "model": "gpt-5.6-luna",
                    },
                },
                {
                    "type": "session.usage_record",
                    "timestamp": "2027-01-15T08:00:02Z",
                    "agentId": "sub-1",
                    "data": {
                        "usage": {
                            "model": "gpt-5.6-luna",
                            "modelDisplayName": "GPT-5.6 Luna",
                            "initiator": "sub-agent",
                            "interactionType": "conversation-subagent",
                            "inputTokens": 10_000,
                            "cacheReadTokens": 8_000,
                            "outputTokens": 100,
                        }
                    },
                },
                {
                    "type": "tool.execution_start",
                    "timestamp": "2027-01-15T08:00:03Z",
                    "agentId": "sub-1",
                    "data": {
                        "toolName": "cctxNativeContext",
                        "toolCallId": "sub-c1",
                        "parentToolCallId": "tc-task-1",
                        "arguments": {"pattern": "Planner"},
                    },
                },
                {
                    "type": "tool.execution_complete",
                    "timestamp": "2027-01-15T08:00:04Z",
                    "agentId": "sub-1",
                    "data": {
                        "toolCallId": "sub-c1",
                        "success": True,
                        "result": {"content": "--- src/planner.rs:1-5\n1: pub struct Planner;"},
                    },
                },
                {
                    "type": "tool.execution_start",
                    "timestamp": "2027-01-15T08:00:05Z",
                    "data": {
                        "toolName": "cctxNativeRead",
                        "toolCallId": "main-c1",
                        "arguments": {"ranges": [{"path": "src/lib.rs", "start": 1, "end": 10}]},
                    },
                },
                {
                    "type": "tool.execution_complete",
                    "timestamp": "2027-01-15T08:00:06Z",
                    "data": {
                        "toolCallId": "main-c1",
                        "success": True,
                        "result": {"content": "--- src/lib.rs:1-10\n1: pub mod planner;"},
                    },
                },
            ]
            trace.write_text("\n".join(map(json.dumps, records)))
            report = MODULE.build_report([trace], 24, now=1_800_000_010)
            self.assertEqual(report["model_usage"]["gpt-6.1-sol"]["cctx_calls"], 1)
            self.assertEqual(report["model_usage"]["gpt-5.6-luna"]["cctx_calls"], 1)
            self.assertEqual(report["subagent_usage"]["main"]["cctx_calls"], 1)
            self.assertEqual(report["subagent_usage"]["explore"]["cctx_calls"], 1)
            self.assertEqual(report["subagent_usage"]["explore"]["cctx_adoption_percent"], 100.0)
            pretty = MODULE.format_pretty_report(report)
            self.assertIn("subagent:explore", pretty)

            cfg_script = Path(__file__).parents[1] / "scripts" / "configure_subagents.py"
            cfg_spec = importlib.util.spec_from_file_location("configure_subagents", cfg_script)
            cfg_mod = importlib.util.module_from_spec(cfg_spec)
            assert cfg_spec.loader is not None
            cfg_spec.loader.exec_module(cfg_mod)

            defs_dir = Path(directory) / "definitions"
            defs_dir.mkdir(parents=True)
            explore_yaml = defs_dir / "explore.agent.yaml"
            explore_yaml.write_text(
                "name: explore\ntools:\n  - grep\n  - lsp\nprompt: |\n  You are an exploration agent.\n",
                encoding="utf-8",
            )
            first = cfg_mod.configure_all(Path(directory), [defs_dir])
            self.assertEqual(first["patched_yaml"], 1)
            patched_text = explore_yaml.read_text(encoding="utf-8")
            self.assertIn("cctxNativeContext", patched_text)
            self.assertIn("code-context-code_context", patched_text)
            self.assertIn("tctxNativeRun", patched_text)
            self.assertIn("[cctx-subagent-instructions]", patched_text)
            self.assertIn("CCTX & TCTX Formula Rules", patched_text)
            second = cfg_mod.configure_all(Path(directory), [defs_dir])
            self.assertEqual(second["patched_yaml"], 0)
            switched = cfg_mod.configure_all(Path(directory), [defs_dir], style="prose")
            self.assertEqual(switched["patched_yaml"], 1)
            prose_text = explore_yaml.read_text(encoding="utf-8")
            self.assertIn("MANDATORY FIRST PATH", prose_text)
            self.assertLess(len(patched_text), len(prose_text))
            self.assertIn("tool_search_diagnostics", report)
            self.assertIn("subagent_cctx_failure_breakdown", report)

    def test_skipped_from_another_client_is_classified_as_client_disconnected(self):
        with tempfile.TemporaryDirectory() as directory:
            sess_dir = Path(directory) / "sess-skip"
            sess_dir.mkdir(parents=True)
            trace = sess_dir / "events.jsonl"
            records = [
                {
                    "type": "tool.execution_start",
                    "timestamp": "2027-01-15T08:00:01Z",
                    "data": {
                        "toolName": "cctxNativeRead",
                        "toolCallId": "skip-1",
                        "arguments": {"ranges": [{"path": "src/lib.rs", "start": 1, "end": 10}]},
                    },
                },
                {
                    "type": "tool.execution_complete",
                    "timestamp": "2027-01-15T08:00:02Z",
                    "data": {
                        "toolCallId": "skip-1",
                        "success": False,
                        "error": {"message": "cctxNativeRead was skipped from another client", "code": "cancelled"},
                    },
                },
                {
                    "type": "tool.execution_start",
                    "timestamp": "2027-01-15T08:00:03Z",
                    "data": {
                        "toolName": "cctxNativeFiles",
                        "toolCallId": "adv-1",
                        "arguments": {"glob": "*.rs"},
                    },
                },
                {
                    "type": "tool.execution_complete",
                    "timestamp": "2027-01-15T08:00:04Z",
                    "data": {
                        "toolCallId": "adv-1",
                        "success": False,
                        "error": {
                            "message": "No client with the advertised tool definition was connected to run cctxNativeFiles",
                            "code": "client_unavailable",
                        },
                    },
                },
            ]
            trace.write_text("\n".join(map(json.dumps, records)))
            report = MODULE.build_report([trace], 24, now=1_800_000_010)
            self.assertEqual(report["cctx_failure_breakdown"].get("client_disconnected"), 2)

    def test_trace_savings_respect_token_details_compaction_and_sequential_slice(self):
        with tempfile.TemporaryDirectory() as directory:
            sess_dir = Path(directory) / "sess-rates"
            sess_dir.mkdir(parents=True)
            trace = sess_dir / "events.jsonl"
            sol_details = [
                {"batchSize": 1_000_000, "costPerBatch": 800_000_000_000, "tokenType": "input"},
                {"batchSize": 1_000_000, "costPerBatch": 80_000_000_000, "tokenType": "cache_read"},
                {"batchSize": 1_000_000, "costPerBatch": 1_000_000_000_000, "tokenType": "cache_write"},
                {"batchSize": 1_000_000, "costPerBatch": 3_000_000_000_000, "tokenType": "output"},
            ]
            records = [
                {
                    "type": "tool.execution_start",
                    "timestamp": "2027-01-15T08:00:01Z",
                    "data": {"toolName": "cctxNativeContext", "toolCallId": "c1", "model": "gpt-5.6-sol", "arguments": {"pattern": "Engine"}},
                },
                {
                    "type": "tool.execution_complete",
                    "timestamp": "2027-01-15T08:00:02Z",
                    "data": {"toolCallId": "c1", "model": "gpt-5.6-sol", "success": True, "result": {"content": "matches=1\n1: struct Engine;"}},
                },
                {
                    "type": "session.usage_record",
                    "timestamp": "2027-01-15T08:00:03Z",
                    "data": {"usage": {
                        "model": "gpt-5.6-sol",
                        "modelDisplayName": "GPT-5.6 Sol",
                        "inputTokens": 300_000,
                        "cacheReadTokens": 280_000,
                        "cacheWriteTokens": 20_000,
                        "outputTokens": 1_000,
                        "copilotUsage": {"totalNanoAiu": 45_400_000_000, "tokenDetails": sol_details},
                    }},
                },
                {
                    "type": "session.usage_record",
                    "timestamp": "2027-01-15T08:00:04Z",
                    "data": {"usage": {
                        "model": "gpt-5.6-sol",
                        "modelDisplayName": "GPT-5.6 Sol",
                        "inputTokens": 310_000,
                        "cacheReadTokens": 300_000,
                        "cacheWriteTokens": 10_000,
                        "outputTokens": 1_000,
                        "copilotUsage": {"totalNanoAiu": 37_000_000_000, "tokenDetails": sol_details},
                    }},
                },
                {
                    "type": "session.usage_record",
                    "timestamp": "2027-01-15T08:00:05Z",
                    "data": {"usage": {
                        "model": "gpt-5.6-sol",
                        "modelDisplayName": "GPT-5.6 Sol",
                        "inputTokens": 80_000,
                        "cacheReadTokens": 75_000,
                        "cacheWriteTokens": 5_000,
                        "outputTokens": 500,
                        "copilotUsage": {"totalNanoAiu": 12_500_000_000, "tokenDetails": sol_details},
                    }},
                },
                {
                    "type": "tool.execution_start",
                    "timestamp": "2027-01-15T08:00:06Z",
                    "data": {"toolName": "cctxNativeRead", "toolCallId": "c2", "model": "gpt-5.6-sol", "arguments": {"ranges": [{"path": "a.rs", "start": 151, "end": 300}]}},
                },
                {
                    "type": "tool.execution_complete",
                    "timestamp": "2027-01-15T08:00:07Z",
                    "data": {"toolCallId": "c2", "model": "gpt-5.6-sol", "success": True, "result": {"content": "NOTICE SEQUENTIAL_SLICE #2 (151..300 of 500)\n151: fn a() {}"}},
                },
            ]
            trace.write_text("\n".join(map(json.dumps, records)))
            report = MODULE.build_report([trace], 24, now=1_800_000_010)
            ts = report["token_summary"]
            self.assertEqual(ts["compounded_history_tokens_saved"], 1600)
            self.assertGreater(ts["saved_aic"], 30.0)

    def test_configure_windows_profile_syncs_settings_and_profile_extensions(self):
        import importlib.util
        import sqlite3

        script_path = Path(__file__).resolve().parents[1] / "scripts" / "configure_windows_profile.py"
        spec = importlib.util.spec_from_file_location("configure_windows_profile", script_path)
        win_mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(win_mod)

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            user_data = root / "AppData/Roaming/Code/User"
            global_storage = user_data / "globalStorage"
            prof_dir = user_data / "profiles/-77098b13"
            win_ext = root / ".vscode/extensions"
            wsl_src = root / "wsl_src/dotnetpower.code-context-native-0.25.9"
            for d in (global_storage, prof_dir, win_ext, wsl_src / "out", wsl_src / "prompts"):
                d.mkdir(parents=True, exist_ok=True)
            (wsl_src / "package.json").write_text('{"version":"0.25.9"}\n', encoding="utf-8")

            with sqlite3.connect(global_storage / "state.vscdb") as con:
                con.execute("CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value BLOB)")
                con.execute(
                    "INSERT INTO ItemTable VALUES ('associatedRemoteProfiles', ?)",
                    (json.dumps({"wsl+Ubuntu-22.04": ["-77098b13"]}),),
                )
            (global_storage / "storage.json").write_text(
                json.dumps(
                    {
                        "userDataProfiles": [
                            {"location": "builtin/agents", "name": "Agents"},
                            {"location": "-77098b13", "name": "CustomWSL"},
                        ]
                    }
                ),
                encoding="utf-8",
            )
            (user_data / "settings.json").write_text(
                json.dumps({"remote.extensionKind": {"moonchoi.code-context-native": ["ui"]}}),
                encoding="utf-8",
            )
            (prof_dir / "settings.json").write_text("{}", encoding="utf-8")

            stale_dir = win_ext / "dotnetpower.code-context-native-0.14.0"
            stale_dir.mkdir(parents=True)
            stale_entry = [
                {
                    "identifier": {"id": "dotnetpower.code-context-native"},
                    "version": "0.14.0",
                    "relativeLocation": "dotnetpower.code-context-native-0.14.0",
                    "location": {"path": "/c:/Users/dev/.vscode/extensions/dotnetpower.code-context-native-0.14.0"},
                }
            ]
            (win_ext / "extensions.json").write_text(json.dumps(stale_entry), encoding="utf-8")
            (prof_dir / "extensions.json").write_text(json.dumps(stale_entry), encoding="utf-8")

            ids, names = win_mod.discover_associated_profiles(user_data, "Ubuntu-22.04")
            self.assertEqual(ids, ["-77098b13"])
            self.assertEqual(names, ["CustomWSL"])

            self.assertTrue(win_mod.configure_settings(user_data / "settings.json", "Ubuntu-22.04", "/bin/cctx"))
            self.assertTrue(win_mod.configure_settings(prof_dir / "settings.json", "Ubuntu-22.04", "/bin/cctx"))
            for sp in (user_data / "settings.json", prof_dir / "settings.json"):
                parsed = json.loads(sp.read_text(encoding="utf-8"))
                self.assertEqual(parsed["remote.extensionKind"]["dotnetpower.code-context-native"], ["ui"])
                self.assertNotIn("moonchoi.code-context-native", parsed["remote.extensionKind"])
                self.assertEqual(parsed["codeContextNative.wslDistribution"], "Ubuntu-22.04")
                self.assertEqual(parsed["codeContextNative.wslExecutablePath"], "/bin/cctx")

            stats = win_mod.sync_extension_directories(win_ext, user_data, wsl_src, "0.25.9")
            self.assertEqual(stats["copied"], 1)
            self.assertEqual(stats["removed_stale"], 1)
            self.assertEqual(stats["manifests_updated"], 2)
            self.assertFalse(stale_dir.exists())
            self.assertTrue((win_ext / "dotnetpower.code-context-native-0.25.9").is_dir())
            prof_entries = json.loads((prof_dir / "extensions.json").read_text(encoding="utf-8"))
            self.assertEqual(prof_entries[0]["version"], "0.25.9")
            self.assertEqual(prof_entries[0]["relativeLocation"], "dotnetpower.code-context-native-0.25.9")

            # JSONC settings with property-like comments, trailing commas, and inline comments must preserve comments untouched
            jsonc_settings = user_data / "jsonc-settings.json"
            jsonc_settings.write_text(
                '{\n'
                '    // Example: "codeContextNative.wslDistribution": "DO_NOT_TOUCH"\n'
                '    "remote.extensionKind": {\n'
                '        "other.ext": ["workspace"], // keep comment\n'
                '    },\n'
                '}\n',
                encoding="utf-8",
            )
            self.assertTrue(win_mod.configure_settings(jsonc_settings, "Ubuntu-22.04", "/bin/cctx"))
            raw_after = jsonc_settings.read_text(encoding="utf-8")
            self.assertIn('// Example: "codeContextNative.wslDistribution": "DO_NOT_TOUCH"', raw_after)
            self.assertIn("// keep comment", raw_after)
            parsed_jsonc = win_mod.load_jsonc(jsonc_settings)
            self.assertEqual(parsed_jsonc["codeContextNative.wslDistribution"], "Ubuntu-22.04")
            self.assertEqual(parsed_jsonc["remote.extensionKind"]["dotnetpower.code-context-native"], ["ui"])

    def test_shell_source_lookup_detection_codex_mcp_and_five_metric_ab_summary(self):
        self.assertTrue(MODULE.is_shell_source_lookup("Bash", {"command": "rg Planner src"}))
        self.assertTrue(MODULE.is_shell_source_lookup("exec_command", {"cmd": "sed -n '1,60p' src/lib.rs"}))
        self.assertFalse(MODULE.is_shell_source_lookup("Bash", {"command": "cargo test --locked"}))
        self.assertFalse(MODULE.is_shell_source_lookup("Bash", {"command": "cat /tmp/out.log"}))
        self.assertFalse(MODULE.is_shell_source_lookup("Bash", {"command": "cat .github/workflows/ci.yml"}))
        self.assertFalse(MODULE.is_shell_source_lookup("Bash", {"command": "find src -name '*.bak' | xargs rm -f"}))
        self.assertTrue(MODULE.is_shell_source_lookup("Bash", {"command": "find src -name '*.rs' | xargs rg fn"}))
        self.assertFalse(MODULE.is_shell_source_lookup("Bash", {"command": "bash -c 'rg foo src' && rm -rf 'bar'"}))
        self.assertFalse(MODULE.is_shell_source_lookup("Bash", {"command": "rg foo src > out.txt"}))

        cfg_script = Path(__file__).parents[1] / "scripts" / "configure_subagents.py"
        cfg_spec = importlib.util.spec_from_file_location("configure_subagents", cfg_script)
        cfg_mod = importlib.util.module_from_spec(cfg_spec)
        assert cfg_spec.loader is not None
        cfg_spec.loader.exec_module(cfg_mod)
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            (home / ".codex" / "agents").mkdir(parents=True)
            (home / ".codex" / "agents" / "reviewer.md").write_text("# Reviewer\n", encoding="utf-8")
            win_exe = Path(r"C:\Users\dev\.local\bin\cctx.exe")
            self.assertTrue(cfg_mod.configure_codex_mcp(home, executable=win_exe))
            toml_body = (home / ".codex" / "config.toml").read_text(encoding="utf-8")
            self.assertIn(r'command = "C:\\Users\\dev\\.local\\bin\\cctx.exe"', toml_body)
            res = cfg_mod.configure_all(home, style="formula", codex_mcp=True)
            self.assertEqual(res["patched_md"], 1)
            self.assertFalse(res["codex_mcp_configured"])

        ab_script = Path(__file__).parents[1] / "scripts" / "agent_ab.py"
        ab_spec = importlib.util.spec_from_file_location("agent_ab", ab_script)
        ab_mod = importlib.util.module_from_spec(ab_spec)
        assert ab_spec.loader is not None
        ab_spec.loader.exec_module(ab_mod)
        five = ab_mod.summarize_five_metrics([
            {
                "arm": "mcp",
                "fresh_and_cache_write_tokens": 12_000,
                "cache_read_tokens": 88_000,
                "output_and_reasoning_tokens": 900,
                "wall_seconds": 14.5,
                "total_nano_aiu": 3_500_000_000,
                "score": {"all_correct": True},
            }
        ])
        self.assertEqual(five["mcp"]["pass_rate_percent"], 100.0)
        self.assertEqual(five["mcp"]["fresh_and_cache_write_tokens_mean"], 12_000.0)
        self.assertEqual(five["mcp"]["cache_read_tokens_mean"], 88_000.0)


if __name__ == "__main__":
    unittest.main()
