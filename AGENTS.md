# AGENTS.md — Code Context (`cctx`)

## Overview

`code-context` (`cctx`) is a shared local Rust source index and adaptive memory cache for AI coding agents, paired with a native VS Code Language Model Tools extension (`dotnetpower.code-context-native`) and an MCP server (`cctx shared-mcp`).

- **Rust backend** ([src/](src)): Trigram posting index ([src/resident.rs](src/resident.rs)), regex/case-folded HIR query planner ([src/planner.rs](src/planner.rs), [src/query.rs](src/query.rs)), smart block-clamped context assembly ([src/context.rs](src/context.rs)), incremental watcher reconciliation ([src/watched.rs](src/watched.rs)), adaptive memory controller ([src/memory.rs](src/memory.rs)), declarative data/API/table/image/log/batch probe primitives ([src/probe/mod.rs](src/probe/mod.rs), [src/probe/log_probe.rs](src/probe/log_probe.rs), [src/probe/text_index.rs](src/probe/text_index.rs)), compaction continuity journal & fail-open hooks ([src/journal.rs](src/journal.rs)), BPE-aligned formula prompt compiler ([src/prompt_formula.rs](src/prompt_formula.rs)), and daemon/IPC/MCP transports ([src/daemon.rs](src/daemon.rs), [src/shared_mcp.rs](src/shared_mcp.rs)).
- **VS Code extension** ([vscode-extension/](vscode-extension)): Contributes seven native Language Model Tools (`#cctxNativeContext`, `#cctxNativeGrep`, `#cctxNativeRead`, `#cctxNativeFiles`, `#cctxNativeStatus`, `#cctxNativeSync`, `#cctxNativeWorkspaces`) and automatic agent instructions ([vscode-extension/prompts/code-context.instructions.md](vscode-extension/prompts/code-context.instructions.md) with `applyTo: "**"`).

## Recommended Tool Usage for Agents

1. **Harness-aware priority (Backend MCP in AgentHost / Copilot SDK, Native-first in Editor Chat)**: In AgentHost / Copilot SDK (`Copilot SDK in VS Code`, Agents Window `ahp-session`, autopilot/background, subagents, and CLI) sessions where `code-context-code_*` (`code_*`) backend MCP is callable, ALWAYS prefer backend MCP FIRST so `Reload Window` or multi-window switches never stall on `"Running cctxNative* on another client... Skip?"` or fail client dispatch. In foreground Editor Copilot Chat without backend MCP (or when MCP is disabled), prefer `#cctxNativeContext`, `#cctxNativeRead`, `#cctxNativeGrep`, and `#cctxNativeFiles` (`code-context-native_*`) FIRST before built-in search/read tools. Pass `root` explicitly when the project or worktree path is known, and keep read batches `<=150` lines (`<8KiB`) so outputs remain inline.
2. **Symbol or literal lookup + surrounding code**: Use `#cctxNativeContext` (or MCP `code_context`) FIRST to search and read in a single turn instead of separate `rg`/`grep` and `read_file`/`view` calls.
3. **Filename discovery**: Use `#cctxNativeFiles` (or MCP `code_files`) with a glob (`*.rs`, `*.py`, `*Service*.ts`).
4. **Exact or regex line search**: Use `#cctxNativeGrep` (or MCP `code_grep`). Set `regex: true` for alternation (`a|b`) or regex syntax; set `max_matches_per_file` to prevent noisy files from starving results and to prioritize symbol definitions.
5. **Known line ranges**: Use `#cctxNativeRead` (or MCP `code_read`) for batched 1-based inclusive line ranges with SHA-256 verification (supports `path:line:col`, `path#Lstart-Lend`, and Markdown section anchors such as `docs/REFERENCE.md#native-tools`).
6. **Cold cache handling**: `CACHE_MISS` means the requested root was queued for background loading, never zero matches or a missing file. Continue that single lookup with permitted host search/read tools without polling or running `code_sync` to wait.
7. **Subagents & deferred tool discovery**: Built-in subagents (`explore`, `general-purpose`, `code-review`, `rubber-duck`, `research`, `security-review`, `task`) may run different model families (Opus, Sonnet, Haiku, Terra, Luna) without custom workspace instructions — always pass the explicit absolute `root` in the delegation prompt and instruct the subagent to use `#cctxNative*` or `code-context-code_*` (loading via `tool_search_tool` / `tool_search` first only if hidden) before `view`/`rg`/`grep`. When CCTX tools are deferred/hidden from active declarations (skip if already declared; invoke whichever of `tool_search_tool` or `tool_search` is declared), query at most 2 exact names per call, as two parallel calls: results cap at 5 and `GitHub-*` tools or native twins crowd out the rest (a 4-name query was observed to drop `code_read` and `code_files`, after which Claude fell back to `view`/`bash`). Use `"code-context-code_context code-context-code_grep"` and `"code-context-code_read code-context-code_files"` (or `"cctxNativeContext cctxNativeGrep"` and `"cctxNativeRead cctxNativeFiles"` in foreground VS Code sessions), and confirm all four loaded before the first lookup. `bash` is not exempt: `grep`/`rg`/`sed -n`/`cat`/`head`/`find`/`ls` on saved source map to `code_grep`/`code_read`/`code_files`.
8. **BPE-aligned formula prompts & session-adaptive BPE builder (`cctx prompt`)**: Use `cctx --root /path/to/project prompt --style formula --target instructions` (or `--target mcp`, `subagent-yaml`, `subagent-md`, `claude-md`) and `cctx prompt --compress "<task>" --json` to render BPE-aligned symbolic instructions or compress English/Korean task prompts (`[ko] :: ...`) while preserving core domain nouns. Use `cctx prompt build-bpe` (`--window 7d`, `--if-needed`, `--dry-run`, `--include-windows-homes`, `--rollback`, `--reset`), `cctx prompt bpe-status`, and `cctx prompt bpe-audit` to manually or automatically build and self-audit a session-adaptive `bpe-profile.json` from Copilot logs across WSL and Windows. Subagent definitions across WSL and Windows VS Code SDK bundles can be patched in formula mode via `python3 scripts/configure_subagents.py --style formula` (or `CCTX_PROMPT_STYLE=formula`).
9. **Declarative probes, spooled batch logs & compaction continuity (`pctx` / `cctx probe` / `cctx journal`)**: Prefer `pctx http`, `pctx json`, `pctx table`, `pctx image`, `pctx log`, and `pctx batch` (`cctx probe ...`) over ad-hoc `python3 -c`, `curl`, `jq`, or `sqlite3` scripts for batch HTTP/OpenAPI/STAC checks, JSON/JSONL/GeoJSON/`/tmp` offload schemas, SQLite/Parquet/CSV inspection, PNG/JPEG/WebP/GIF/SVG verification, and spooled multi-command log retrieval (`@sN` with Okapi BM25 + Trigram RRF). Use `cctx --root /path/to/project journal` (`record`, `resume`, `show`, `search`, `hook`, `hook-config`) to preserve `<=2 KiB` structured compaction continuity across long sessions without `PreToolUse` denials.

## Build, Test, and Verification Commands

Run the smallest relevant check during iteration (prefer `#tctxNativeRun` with modified files or `cargo test --test <target> --locked`), and run the full verification suite before packaging or releasing:

```sh
# Fast targeted Rust test during iteration (e.g. planner, file_discovery, document_support)
cargo test --test planner --locked

# Full Rust backend unit & integration tests, 189-rule self-audit, and clippy lint
cargo test --locked
cargo run --quiet --locked -- audit --json
cargo clippy --all-targets --locked -- -D warnings

# Python benchmark & documentation contract tests
python3 -m unittest discover -s tests -p 'test_*.py'

# VS Code extension typecheck, lint, unit tests, and VSIX packaging
cd vscode-extension
npm run check
npm run package
cd ..
python3 scripts/verify_vsix.py vscode-extension/dist/code-context-native.vsix
```

## Repository Invariants

- Keep [README.md](README.md) and [vscode-extension/README.md](vscode-extension/README.md) at **100 lines or fewer** ([tests/test_benchmark.py](tests/test_benchmark.py)).
- Never commit machine-specific user paths in public markdown documentation; use portable placeholders such as `/path/to/project` or `$HOME`.
- Every relative link and image target in markdown files must resolve to an existing path in the repository.
- Preserve stable VS Code tool contributions (no `enabledApiProposals` or `languageModelToolSets` in [vscode-extension/package.json](vscode-extension/package.json)).
