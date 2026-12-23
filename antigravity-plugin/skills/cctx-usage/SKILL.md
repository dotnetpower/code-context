---
name: cctx-usage
description: Show the local Code Context usage dashboard and Antigravity token, cache-hit, and adoption metrics when the user asks about cctx token savings, tool usage, failures, or latency in Antigravity.
---

Call this plugin's `code_usage_dashboard` tool with `{}` and present its
clickable dashboard URL along with the returned 24h Antigravity summary
(source adoption %, prompt cache hit %, turns). The MCP connection must stay
running while viewing the dashboard.

You can also run `cctx usage --hours 24` for a full cross-harness terminal
report including Antigravity transcripts. Clarify that transcript token totals
and whole-file-read baselines are local measurements/estimates, not provider
invoice billing.
