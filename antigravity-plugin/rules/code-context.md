---
trigger: always_on
---

# Code Context

For saved workspace source, use `code-context_cctx` FIRST (always pass absolute `root`), batching independent lookups in parallel:
- **Search + context in 1 turn**: use eager `code_context` (`patterns<=8`, `regex: true` for `a|b`, `max_matches_per_file: 5`, default `radius: 15`) instead of lazy `code_grep` + `read_file`. Use eager `code_files` for path globs.
- **Large files**: start with `code_read(outline=true)`, then jump via `symbol="..."` or small batched ranges (`<=150L` total per call so wire output stays under `9.6 KiB`). Do not re-read already-seen spans; after outlining, use 1 bounded `read_file` call (`<=400L`) only when continuous review is genuinely needed.
- **Hidden / non-source paths**: `.github/`, `.vscode/`, `.gemini/`, `/tmp/`, media/binaries, or excluded paths are not indexed — use permitted host `read_file` directly.
- **Shell hygiene & long threads**: prefer `git --stat`, `cctx probe`, or `| head`, and never poll background commands/subagents (they notify automatically). When a context checkpoint fires (>=180K tokens), finish the current step cleanly, snapshot state via `cctx --root <abs_root> journal record`, and end your reply with a 1-line `/compact` recommendation.
- **Usage**: call `code_usage_dashboard` (`{}`) or `cctx usage`. On `CACHE_MISS`, do 1 bounded host lookup and resume cctx next turn.
