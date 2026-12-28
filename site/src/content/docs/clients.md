---
title: "Code Context in Claude Code, Antigravity & VS Code"
description: "Set up Code Context (cctx) in Claude Code, Google Antigravity, and VS Code: install, first prompt, and how to check token savings in each client."
category: setup
verified: 2026-12-28
sidebar:
  order: 3
---

Claude Code, Google Antigravity, and VS Code each connect to the same local `cctx` daemon, so an index warmed in one client is warm in the others. [Install the backend](../installation/#1-install-the-rust-backend-cctx) once, then set up the clients you use.

| | Claude Code | Antigravity | VS Code |
|---|---|---|---|
| **Connects through** | Plugin: MCP server and hooks | Plugin: MCP server, rule, and hooks | Extension: native Language Model Tools |
| **Main lookup tool** | `code_context` | `code_context` | `#cctxNativeContext` |
| **Also needs** | `cctx` on `PATH` | Node.js 20+ | VS Code 1.140+ |
| **Check usage** | `/code-context:cctx-usage` | `/cctx-usage` | `CCTX` in the status bar |

`cctx usage` in a terminal reports all three together.

---

## Claude Code

### Install

```sh
claude plugin marketplace add dotnetpower/code-context
claude plugin install code-context@code-context
```

Start a new session afterwards. If `cctx` is not on `PATH`, the session opens with a note that says so and the plugin stays idle.

### Basic use

Open a Git repository and ask as usual. The plugin registers the repository, tells Claude to prefer the `code_*` tools, and redirects large `Read` and shell `grep` lookups to them:

```text
Find where plan_query is defined and explain how it narrows candidates.
```

A `code_context` call in the transcript means it is working. The first lookup in a new repository can return `CACHE_MISS`: Claude uses its own search once while the index loads.

### Check usage

Run the skill, or ask "How many tokens did cctx save?":

```text
/code-context:cctx-usage
```

Where the client can draw in the conversation, such as the desktop app, you get a chart of the last 7 days. Elsewhere Claude summarizes the last 24 hours as text.

All settings, including how unused MCP servers are switched off, are in the [Claude Code plugin guide](https://github.com/dotnetpower/code-context/blob/main/claude-plugin/README.md).

---

## Antigravity

### Install

```sh
git clone https://github.com/dotnetpower/code-context.git
./code-context/scripts/install-antigravity-plugin.sh
```

The script copies the plugin to `~/.gemini/config/plugins/code-context/` and fills in the paths of `node` and `cctx`. Start a new conversation afterwards. Antigravity must run in the same environment as the project: a Windows Antigravity needs `cctx.exe`, not a `cctx` inside WSL.

### Basic use

Trust the workspace, then name Code Context in your first prompt:

```text
Use Code Context to find the planner files and show me plan_query.
```

Approve the tool when Antigravity asks. A `code_context` or `code_files` call confirms the setup. Later prompts do not need to name it: the plugin's rule tells the agent to prefer these tools.

### Check usage

Run the skill, or ask "Show my Code Context usage dashboard":

```text
/cctx-usage
```

It returns a link to a local dashboard and a 24-hour summary: tool calls, prompt-cache hit rate, and how often the agent chose `cctx` for source lookups. The page works while the conversation's MCP connection is open.

More options are in the [Antigravity plugin guide](https://github.com/dotnetpower/code-context/blob/main/antigravity-plugin/README.md).

---

## VS Code

### Install

```sh
code --install-extension dotnetpower.code-context-native
```

Open a trusted project and run **Code Context: Getting Started** from the Command Palette.

### Basic use

Ask in Chat. Copilot can pick the tools by itself, and you can also name them:

```text
Use #cctxNativeFiles to find *planner* files, then #cctxNativeContext to inspect plan_query.
```

The [Quickstart](../quickstart/) walks through this lookup step by step.

### Check usage

- **Status bar:** hover over the `CCTX` item for savings, warm hit rate, and latency.
- **Dashboard:** click the item, or run **Code Context: Show Full Dashboard** from the Command Palette.

---

## All clients in one report

`cctx usage` reads the local session logs of every supported client:

```sh
cctx usage --hours 24              # compact summary
cctx usage --window 7d --details   # a week, with every statistic
cctx usage --hours 24 --json       # for scripts
```

| Line | Meaning |
|---|---|
| **Saved** | Estimated cost avoided, compared with the same work without `cctx` |
| **Warm hits** | Share of lookups answered from memory instead of `CACHE_MISS` |
| **Source adoption** | Share of source lookups that went to `cctx` instead of the client's own search and read tools |

The figures are local estimates, not a provider bill. If source adoption is low, check that the plugin or extension is enabled in that client and start a new session. See the [example report](../quickstart/#5-inspect-live-token--cost-savings-cctx-usage).
