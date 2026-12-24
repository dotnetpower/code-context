---
trigger: session_start
---

# Code Context (cctx) — root={{root}}

For saved source under `{{root}}`, use the `{{mcp}}*` MCP tools FIRST (pass `root` = `{{root}}`); they load upfront (no ToolSearch needed). Batch independent lookups in one message.
- **Search + surrounding code in 1 turn**: `{{mcp}}code_context` (`patterns` <= 8, `radius` 15-50) instead of Grep then Read.
- **Large files**: `{{mcp}}code_read(outline=true)`, then `symbol="..."` or batched ranges (<=400 lines / 20 KiB per call; avoid paging the same file in small slices). Before `Edit`, a bounded `Read` (`offset`/`limit` <= 400 lines) is fine.
- **Globs**: `{{mcp}}code_files`; **regex/alternation**: `{{mcp}}code_grep(regex=true, max_matches_per_file=...)`.
- **Shell**: no `grep`/`rg`/`find`/`cat`/`sed -n` on saved source; Bash is for build/test/git. Append `# host-read` when host access is genuinely required.
- **Not indexed** (`.github/`, `.vscode/`, `.claude/`, `/tmp/`, binaries, excluded paths): use Read/Grep directly. On `CACHE_MISS`, do 1 host lookup and resume cctx next turn.
- **Subagents**: for read-only work (search, audit, verify, no edits) pass `model: "sonnet"` to `Agent`; leave `model` out for work that edits code.
- **Long sessions**: when a context checkpoint fires, run `cctx --root {{root}} journal record -s "<done; next>"` and suggest `/compact`.
