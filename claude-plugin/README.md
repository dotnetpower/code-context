# Code Context for Claude Code

Claude Code plugin that connects the shared Code Context (`cctx`) Rust daemon to Claude Code
through MCP and lifecycle hooks. No VS Code extension is required.

## What it adds

| Component | File | Effect |
|---|---|---|
| MCP server | [.mcp.json](.mcp.json) | `cctx shared-mcp` exposes `code_context`, `code_read`, `code_grep`, `code_files` as `mcp__plugin_code-context_code-context__*`; the 4 core tools load upfront (`anthropic/alwaysLoad`, ~1.3K tokens, no ToolSearch round trips) with a 20 KiB inline budget (one ~400-line read instead of 2-3 pages); `CCTX_CLIENT_PROFILE=claude-code` trims instructions, groups grep paths, drops routine freshness and returns source as plain text under a `=== path:start-end sha=...` header (reads are ~9% fewer tokens than the JSON form) |
| `SessionStart` | [hooks/hooks.json](hooks/hooks.json) | Warms (and auto-registers) the git root, injects [rules/code-context.md](rules/code-context.md) unless a `CLAUDE.md` already mentions `code_context`, resumes the compaction journal, switches off MCP servers the project never uses ([details](#unused-mcp-servers)) |
| `UserPromptSubmit` | [hooks/hooks.json](hooks/hooks.json) | One-time 250K context checkpoint with a `/compact` banner; switches an MCP server back on when the prompt needs it |
| `PreToolUse` | [hooks/hooks.json](hooks/hooks.json) | Denies unbounded `Read` of large (>12 KiB) registered source and Bash `grep`/`rg`/`find`/`cat`/`sed -n` lookups with a cctx suggestion; stops the first Bash command per root, session and subagent that prints >12 KiB of indexed source, linked worktrees included, and gives the matching `code_read`; rewrites the first wide `code_read` to `outline=true` |
| `PreCompact` | [hooks/hooks.json](hooks/hooks.json) | Records a `<=2 KiB` journal snapshot before compaction |
| Output style | [output-styles/token-budget.md](output-styles/token-budget.md) | Adds short lookup, waiting and answer rules to the system prompt of the main conversation and keeps the default coding instructions. It applies while the plugin is enabled, instead of an `outputStyle` you chose |
| Skill | [skills/cctx-usage/SKILL.md](skills/cctx-usage/SKILL.md) | Draws the 7-day savings in the conversation, in Korean or English by the `language` setting, else the language of the chat; text where nothing can be drawn |

All hooks are fail-open and take a few milliseconds each. Two exceptions: the first session in a project
reads its transcripts (at most 1.2 s per start), and a prompt that switches a server back on waits 1.5 s.

## Unused MCP servers

Every connected MCP server adds its tool names to each request. `SessionStart` counts calls per server in the
project's own transcripts and switches a server off when it was offered for 7+ days in 10+ sessions without a call.

- **How:** a `mcp__<server>` entry under `permissions.deny` in the project's `.claude/settings.local.json`. Claude Code
  applies it to running sessions and keeps the prompt cache. Server instructions stay in the context.
- **Back on:** a prompt that names the server or asks for what it does (English and Korean) removes the entry before
  the request is sent. Without a call the server can go off again after a day; `on` keeps it for 14 days. The model
  is also told which servers are off and how to switch them on.
- **Worktrees and subfolders:** Claude Code applies the main checkout's file there too, so an entry in it covers them; a
  prompt or `on` in a worktree removes it from both. `undo` only covers the folder it runs for.
- **Never touched:** Code Context, the app's own `ccd_*` and similar servers, servers named in your `allow` or `ask`
  rules, and any entry you wrote. If you delete an entry that cctx added, the server stays on.

```sh
cctx --root /path/to/project mcp-servers status        # calls, sessions, days and state per server
cctx --root /path/to/project mcp-servers off <server>  # or: on <server>, apply
cctx --root /path/to/project mcp-servers undo          # remove all cctx entries and pause here
```

## Install

**1. Install `cctx`** on Linux or WSL (x86_64, aarch64), with `ripgrep` and `$HOME/.local/bin` on `PATH`. Run it again to upgrade:

```sh
curl -fsSL https://github.com/dotnetpower/code-context/releases/latest/download/install-cctx.sh | sh
```

**2. Add the plugin** and start a new session:

```sh
claude plugin marketplace add dotnetpower/code-context
claude plugin install code-context@code-context
```

Update it with `claude plugin update code-context@code-context`. Without `cctx` on `PATH` the hooks do nothing, and each
session starts with a note that says so. On Windows, [build `cctx.exe`](../README.md#install).

From a clone, `scripts/install-claude-plugin.sh` installs the local copy (`--build` also builds `cctx`; `--allow-tools`
allows the plugin MCP tools in `~/.claude/settings.json`).

If you previously added `cctx shared-mcp` as a user-level server (`claude mcp add code-context ...`),
remove it (`claude mcp remove code-context`) to avoid duplicate tools.

## Tuning

| Variable | Effect |
|---|---|
| `CCTX_HOOK_MODE=off` | Disable all `cctx hook` guards |
| `CCTX_AUTO_OUTLINE=0` | Keep wide `code_read` calls as requested |
| `CCTX_HANDOFF_NUDGE=0` | Disable context checkpoints |
| `CCTX_CLAUDE_RULES=0` | Do not inject session rules |
| `CCTX_MCP_AUTO=recommend` / `off` | Only name unused MCP servers / leave them alone |
| `CCTX_AUTO_REGISTER=0` | Do not auto-register git roots on session start |

Leave `CLAUDE_CODE_AUTO_COMPACT_WINDOW` unset, or set it to about `"360000"` under `env` in
`~/.claude/settings.json`. Lower values cost more: each compaction rewrites the prefix at the cache-write
price and is followed by re-reading, while cache reads are cheap. Replaying one busy night of Opus 5.6
sessions, compacting near 330K tokens came out about 8% cheaper than near 217K.

Escape a single Bash command from the guard by appending `# host-read`.
