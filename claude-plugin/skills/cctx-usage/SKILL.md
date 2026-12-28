---
name: cctx-usage
description: Show Code Context (cctx) token savings, cache-hit rates, tool adoption, failures, and latency for Claude Code sessions, as a chart in the conversation (Korean or English). Use when the user asks "how many tokens did cctx save", "cctx usage", "cache hit rate", "cctx 절감액", or about Code Context tool usage.
---

**Savings view.** When a tool that draws HTML in the conversation is available
(`show_widget`), and the user did not ask for text or for one specific number:

1. Run `python3 "${CLAUDE_SKILL_DIR}/widget.py" --chat-lang <ko|en>` (about 10
   seconds), together with the drawing tool's own setup call if it has one.
   `--chat-lang` is the language you are replying in. Add `--lang <ko|en>`
   only if the user asks for a language now, and `--days <2-14>` for a period
   other than 7 days.
2. The first output line is `lang=ko` or `lang=en`. Pass everything after it to
   the drawing tool unchanged, as its HTML code. Do not translate or restyle it.
3. Reply in that language: the savings, their percentage and one thing worth
   noticing. Do not repeat the other numbers.

The language is Claude Code's `language` setting; when it is not set, the
language of the conversation. Any language other than Korean gives English.

**Text view.** Without a drawing tool, or when the script exits with an error,
run `cctx usage --hours 24` (`--hours 168` for the week, `--json` for structured
output) and summarize the Claude Code rows in the same language: turns, prompt
cache hit %, 5m vs 1h cache writes, source tool adoption %, and estimated
savings. Answer questions about failures or latency from `--details`.

Say once that the figures are local estimates from `~/.claude/projects/*.jsonl`
at API list price, not provider invoice billing.
