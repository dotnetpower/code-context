---
name: cctx-usage
description: Show Code Context (cctx) token savings, cache-hit rates, tool adoption, failures, and latency for Claude Code sessions. Use when the user asks "how many tokens did cctx save", "cctx usage", "cache hit rate", or about Code Context tool usage.
---

Run `cctx usage --hours 24` (add `--json` for structured output) and summarize
the Claude Code rows: turns, prompt cache hit %, 5m vs 1h cache writes, source
tool adoption %, and estimated savings. Widen the window with `--hours 168` if
the user asks about the week.

Clarify that transcript token totals and whole-file-read baselines are local
measurements and estimates from `~/.claude/projects/*.jsonl`, not provider
invoice billing.
