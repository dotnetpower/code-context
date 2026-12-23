---
trigger: always_on
---

# Code Context

For saved workspace source, use `code-context_cctx` FIRST (always pass absolute `root`), batching independent lookups in parallel:
- **Search + context in 1 turn**: use `code_context` (`patterns<=8`, default `radius: 15`) instead of separate grep + read turns. Use `code_files` for path globs.
- **Large files**: start with `code_read(outline=true)` then jump directly via `symbol="..."` or small ranges (`<=150L` total across all `ranges` per call so Antigravity's 10 KiB MCP cap never trims tail ranges). **Never slice one large file 3+ times with `code_read`** — after outlining, use 1 bounded `read_file` call (`<=400L`) when continuous review is genuinely needed.
- **Hidden / non-source paths**: `.github/`, `.vscode/`, `.gemini/`, `/tmp/`, media/binaries, or excluded paths are not indexed — use permitted host `read_file` directly.
- **Shell hygiene & long threads**: prefer `git --stat`, `cctx probe`, or `| head`. When a context checkpoint fires (>=120K tokens), finish the current step cleanly, snapshot state via `cctx --root <abs_root> journal record`, and end your reply with a 1-line `/compact` recommendation.
- **Usage**: call `code_usage_dashboard` (`{}`) or `cctx usage`. On `CACHE_MISS`, do 1 bounded host lookup and resume cctx next turn.
