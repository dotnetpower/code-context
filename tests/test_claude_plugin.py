"""Contract tests for the Claude Code plugin package (claude-plugin/ + root marketplace)."""

from __future__ import annotations

import json
import re
import shlex
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PLUGIN = ROOT / "claude-plugin"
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
            argv = [t for t in shlex.split(hook["command"]) if "=" not in t.split("/")[0]]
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

    def test_readme_links_resolve(self) -> None:
        readme = (PLUGIN / "README.md").read_text(encoding="utf-8")
        self.assertLessEqual(len(readme.splitlines()), 100)
        for target in re.findall(r"\]\(([^)#\s]+)\)", readme):
            if not target.startswith(("http://", "https://")):
                self.assertTrue((PLUGIN / target).exists(), target)


if __name__ == "__main__":
    unittest.main()
