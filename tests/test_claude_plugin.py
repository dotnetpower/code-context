"""Contract tests for the Claude Code plugin package (claude-plugin/ + root marketplace)."""

from __future__ import annotations

import importlib.util
import json
import re
import shlex
import subprocess
import tempfile
import unittest
from datetime import datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PLUGIN = ROOT / "claude-plugin"
USAGE_SKILL = PLUGIN / "skills" / "cctx-usage"
HOOK_EVENTS = {"session-start", "pre-invocation", "user-prompt-submit", "pre-tool-use"}
MCP_PREFIX = "mcp__plugin_code-context_code-context__"


def load(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def hook_commands(hooks: dict):
    for event, groups in hooks["hooks"].items():
        for group in groups:
            for hook in group["hooks"]:
                yield event, group.get("matcher"), hook


class ClaudePluginContract(unittest.TestCase):
    def test_manifest_and_marketplace_agree(self) -> None:
        manifest = load(PLUGIN / ".claude-plugin" / "plugin.json")
        market = load(ROOT / ".claude-plugin" / "marketplace.json")
        entry = next(p for p in market["plugins"] if p["name"] == manifest["name"])
        self.assertEqual((ROOT / entry["source"]).resolve(), PLUGIN)
        self.assertRegex(manifest["version"], r"^\d+\.\d+\.\d+$")

    def test_mcp_server_name_matches_hook_prefix(self) -> None:
        manifest = load(PLUGIN / ".claude-plugin" / "plugin.json")
        servers = load(PLUGIN / ".mcp.json")["mcpServers"]
        self.assertEqual(servers["code-context"]["args"], ["shared-mcp"])
        env = servers["code-context"]["env"]
        self.assertEqual(env["CCTX_MCP_ALWAYS_LOAD_CORE"], "1")
        self.assertEqual(env["CCTX_CLIENT_PROFILE"], "claude-code")
        # Claude Code keeps MCP text inline up to 25K tokens / 50K chars; stay well under it.
        self.assertTrue(7_400 < int(env["CCTX_INLINE_BUDGET_BYTES"]) <= 24_576)
        expected = f"mcp__plugin_{manifest['name']}_code-context__"
        self.assertEqual(expected, MCP_PREFIX)

    def test_hook_commands_call_known_cctx_subcommands(self) -> None:
        seen = set()
        for event, _, hook in hook_commands(load(PLUGIN / "hooks" / "hooks.json")):
            self.assertEqual(hook["type"], "command")
            self.assertLessEqual(hook["timeout"], 10)
            # Someone who has the plugin but not the binary must not get an error on every prompt.
            guard, command = hook["command"].rsplit("; ", 1)
            self.assertTrue(guard.startswith("command -v cctx >/dev/null || "), hook["command"])
            argv = [t for t in shlex.split(command) if "=" not in t.split("/")[0]]
            self.assertEqual(argv[0], "cctx", hook["command"])
            if argv[1] == "hook":
                self.assertIn(argv[2], HOOK_EVENTS)
                seen.add((event, argv[2]))
            else:
                self.assertEqual(argv[1:], ["journal", "hook", "--agent", "claude-code"])
            for prefix in re.findall(r"CCTX_CLAUDE_MCP_PREFIX=(\S+)", hook["command"]):
                self.assertEqual(prefix, MCP_PREFIX)
        self.assertTrue(
            {("SessionStart", "session-start"), ("UserPromptSubmit", "user-prompt-submit"),
             ("PreToolUse", "pre-tool-use")} <= seen
        )

    def test_hooks_without_cctx_say_so_once_and_succeed(self) -> None:
        messages = []
        for event, _, hook in hook_commands(load(PLUGIN / "hooks" / "hooks.json")):
            run = subprocess.run(["/bin/sh", "-c", hook["command"]], env={"PATH": "/nonexistent"},
                                 capture_output=True, text=True, check=True)
            self.assertEqual(run.stderr, "")
            if run.stdout:
                messages.append((event, json.loads(run.stdout)["systemMessage"]))
        self.assertEqual([event for event, _ in messages], ["SessionStart"])
        self.assertIn("claude-plugin#install", messages[0][1])

    def test_pre_tool_use_matcher_covers_guarded_tools_only(self) -> None:
        matchers = [m for e, m, _ in hook_commands(load(PLUGIN / "hooks" / "hooks.json")) if e == "PreToolUse"]
        self.assertEqual(len(matchers), 1)
        pattern = re.compile(rf"^(?:{matchers[0]})$")
        for name in ("Read", "Bash", f"{MCP_PREFIX}code_read", "mcp__code-context__code_read"):
            self.assertTrue(pattern.match(name), name)
        for name in ("Edit", "Write", "Grep", f"{MCP_PREFIX}code_context"):
            self.assertFalse(pattern.match(name), name)

    def test_rules_use_placeholders_and_stay_small(self) -> None:
        rules = (PLUGIN / "rules" / "code-context.md").read_text(encoding="utf-8")
        self.assertIn("{{mcp}}code_context", rules)
        self.assertIn("{{root}}", rules)
        self.assertNotIn("mcp__", rules)
        self.assertLess(len(rules.encode()), 8 * 1024)

    def test_output_style_keeps_default_instructions(self) -> None:
        style = (PLUGIN / "output-styles" / "token-budget.md").read_text(encoding="utf-8")
        _, front, body = style.split("---\n", 2)
        self.assertIn("keep-coding-instructions: true\n", front)
        self.assertIn("force-for-plugin: true\n", front)
        self.assertIn("never override correctness", body)
        # It is part of every request, so it has to stay short.
        self.assertLess(len(body.encode()), 2 * 1024)

    def test_usage_skill_runs_the_bundled_script(self) -> None:
        skill = (USAGE_SKILL / "SKILL.md").read_text(encoding="utf-8")
        self.assertIn('python3 "${CLAUDE_SKILL_DIR}/widget.py" --chat-lang', skill)
        self.assertTrue((USAGE_SKILL / "widget.py").is_file())

    def test_readme_links_resolve(self) -> None:
        readme = (PLUGIN / "README.md").read_text(encoding="utf-8")
        self.assertLessEqual(len(readme.splitlines()), 100)
        for target in re.findall(r"\]\(([^)#\s]+)\)", readme):
            if not target.startswith(("http://", "https://")):
                self.assertTrue((PLUGIN / target).exists(), target)


class UsageWidget(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        spec = importlib.util.spec_from_file_location("cctx_usage_widget", USAGE_SKILL / "widget.py")
        cls.widget = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.widget)

    @staticmethod
    def totals(*pairs: tuple[float | None, float | None]) -> list[dict]:
        return [
            {
                "claude_code_used_usd_list": used, "claude_code_saved_usd_list": saved, "cctx_lookup_calls": 1234,
                "cctx_warm_cache_hit_percent": 98.76, "cctx_selection_percent": 70.0,
                "avoided_turn_saved_aic": 70.0, "payload_saved_aic": 29.0, "bpe_formula_saved_aic": 1.0,
            }
            for used, saved in pairs
        ]

    def test_language_order_is_request_setting_chat(self) -> None:
        pick = self.widget.pick_language
        self.assertEqual(pick("en", "ko", "ko"), "en")
        self.assertEqual(pick(None, "ko", "en"), "ko")
        self.assertEqual(pick(None, None, "ko"), "ko")
        self.assertEqual(pick(None, None, None), "en")
        for name in ("korean", "Korean", "한국어", "ko", "ko-KR", "ko_KR.UTF-8"):
            self.assertEqual(self.widget.language_of(name), "ko", name)
        for name in ("english", "en-US", "japanese", "konkani"):
            self.assertEqual(self.widget.language_of(name), "en", name)
        for name in (None, "", "  ", 7):
            self.assertIsNone(self.widget.language_of(name))

    def test_language_setting_follows_settings_precedence(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            project, config = Path(folder, "project"), Path(folder, "config")
            (project / ".claude").mkdir(parents=True)
            config.mkdir()
            find = lambda: self.widget.language_setting(project, config)  # noqa: E731
            self.assertIsNone(find())
            (config / "settings.json").write_text('{"language": "korean"}', encoding="utf-8")
            self.assertEqual(find(), "ko")
            (project / ".claude" / "settings.json").write_text('{"language": "english"}', encoding="utf-8")
            self.assertEqual(find(), "en")
            (project / ".claude" / "settings.local.json").write_text('{"language": "한국어"}', encoding="utf-8")
            self.assertEqual(find(), "ko")
            for broken in ("{not json", "[]", '{"permissions": {}}'):
                (project / ".claude" / "settings.local.json").write_text(broken, encoding="utf-8")
                self.assertEqual(find(), "en", broken)

    def test_both_languages_fill_every_field(self) -> None:
        self.assertEqual(*(set(texts) for texts in self.widget.TEXT.values()))
        now = datetime(2026, 1, 3, 9, 30)
        totals = self.totals((100.0, 20.0), (250.0, 50.0), (1_250.0, 250.0))
        korean, english = (self.widget.render(totals, now, lang) for lang in ("ko", "en"))
        for html in (korean, english):
            self.assertNotRegex(html, r"@[a-z_]+@|\{[a-z]+\}")
            self.assertIn("$1,500", html)
            self.assertIn("16.7%", html)
            # Windows overlap, so each day is the difference; the oldest day comes first.
            self.assertIn('"dates":["12/31","1/1","1/2"],"used":[1000,150,100],"saved":[200,30,20]', html)
        self.assertIn("최근 3일 절감 추정액", korean)
        self.assertRegex(korean, "청구액이 아닙니다")
        self.assertIn("Estimated savings, last 3 days", english)
        self.assertIn("not a bill", english)
        self.assertNotRegex(english, "[가-힣]")

    def test_nothing_to_draw_is_an_error(self) -> None:
        for pair in ((0.0, 0.0), (None, None)):
            with self.assertRaises(ValueError):
                self.widget.render(self.totals(pair, pair), datetime(2026, 1, 3), "ko")


if __name__ == "__main__":
    unittest.main()
