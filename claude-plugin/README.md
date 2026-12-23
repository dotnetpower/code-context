# Code Context for Claude Code

Claude Code plugin that connects the shared Code Context (`cctx`) Rust daemon to Claude Code
through MCP and lifecycle hooks. No VS Code extension is required.

## What it adds

| Component | File | Effect |
|---|---|---|
| MCP server | [.mcp.json](.mcp.json) | `cctx shared-mcp` exposes `code_context`, `code_read`, `code_grep`, `code_files` as `mcp__plugin_code-context_code-context__*`; the 4 core tools load upfront (`anthropic/alwaysLoad`, ~1.3K tokens, no ToolSearch round trips) with a 20 KiB inline budget (one ~400-line read instead of 2-3 pages); `CCTX_CLIENT_PROFILE=claude-code` trims instructions, grouped grep paths and routine freshness (~10-40% smaller results) |
| `SessionStart` | [hooks/hooks.json](hooks/hooks.json) | Warms (and auto-registers) the git root, injects [rules/code-context.md](rules/code-context.md) unless a `CLAUDE.md` already mentions `code_context`, resumes the compaction journal |
| `UserPromptSubmit` | [hooks/hooks.json](hooks/hooks.json) | One-time 120K/180K/250K context checkpoints with a `/compact` banner |
| `PreToolUse` | [hooks/hooks.json](hooks/hooks.json) | Denies unbounded `Read` of large (>12 KiB) registered source and Bash `grep`/`rg`/`find`/`cat`/`sed -n` lookups with a cctx suggestion; rewrites the first wide `code_read` to `outline=true` |
| `PreCompact` | [hooks/hooks.json](hooks/hooks.json) | Records a `<=2 KiB` journal snapshot before compaction |
| Skill | [skills/cctx-usage/SKILL.md](skills/cctx-usage/SKILL.md) | Summarizes `cctx usage` token and cache metrics |

All hooks are fail-open and take a few milliseconds each.

## Install

Requires `cctx` on `PATH` (for example `$HOME/.local/bin/cctx`).

```sh
scripts/install-claude-plugin.sh            # add marketplace + install plugin
scripts/install-claude-plugin.sh --build    # also build and install cctx
scripts/install-claude-plugin.sh --allow-tools   # also allow the plugin MCP tools in ~/.claude/settings.json
```

Or manually, from the repository root:

```sh
claude plugin marketplace add /path/to/code-context
claude plugin install code-context@code-context
```

If you previously added `cctx shared-mcp` as a user-level server (`claude mcp add code-context ...`),
remove it (`claude mcp remove code-context`) to avoid duplicate tools.

## Tuning

| Variable | Effect |
|---|---|
| `CCTX_HOOK_MODE=off` | Disable all `cctx hook` guards |
| `CCTX_AUTO_OUTLINE=0` | Keep wide `code_read` calls as requested |
| `CCTX_HANDOFF_NUDGE=0` | Disable context checkpoints |
| `CCTX_CLAUDE_RULES=0` | Do not inject session rules |
| `CCTX_AUTO_REGISTER=0` | Do not auto-register git roots on session start |

Escape a single Bash command from the guard by appending `# host-read`.
