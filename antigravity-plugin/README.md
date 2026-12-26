# Code Context for Antigravity

A thin Antigravity plugin for the existing local `cctx shared-mcp` backend.
It bundles MCP configuration (`CCTX_CLIENT_PROFILE=antigravity`), a concise
retrieval rule, lightweight `hooks.json` lifecycle hooks (session prewarm and
high-confidence adoption guard), and a local usage dashboard.

## Prerequisites

- Install the [cctx backend](../README.md#install) separately.
- Install Node.js 20+; `node` must be on the PATH inherited by Antigravity.
  The adapter uses only Node built-ins; no `npm install` is required.
- Make `cctx` (`cctx.exe` on Windows) available on the PATH inherited by
  Antigravity. Check `cctx ping` in that environment. To use an absolute backend
  path, add `"env": {"CCTX_BINARY": "/absolute/path/to/cctx"}` to the `cctx`
  server entry in [mcp_config.json](mcp_config.json) before installation.
- Run the backend in the same filesystem environment as the project.
  A Windows Antigravity process cannot directly execute a WSL Linux binary
  or use Linux paths as native Windows paths. Use native `cctx.exe` for native
  Windows projects; this plugin does not set up a Windows/WSL bridge.
- Trust the workspace and approve tool access through Antigravity's normal
  permission controls. The plugin does not grant permissions automatically.

## Install

From the repository root, with the Antigravity CLI installed:

```sh
# Recommended: resolves absolute node & cctx paths automatically (pass --build to rebuild cctx)
./scripts/install-antigravity-plugin.sh --build

# Or with the Antigravity CLI when node and cctx are already on its inherited PATH:
agy plugin validate --strict ./antigravity-plugin
agy plugin install ./antigravity-plugin
agy plugin list
```

In the standalone Antigravity IDE without the CLI, copy this directory to
either `.agents/plugins/code-context/` in your project or
`~/.gemini/config/plugins/code-context/` for all projects. Copy the plugin
directory, not the entire repository. On Windows, `~` means your user profile.
Review loaded components in the agent panel's **Customizations** dropdown.

Reload the host or start a new conversation after installing. Avoid adding
the same backend manually as well, which would expose duplicate tool sets.

## Tool loading

The three frequently used tools (`code_context`, `code_read`, `code_files`)
use Antigravity's `eager: true` setting. Their schemas appear in the model's
native tool declarations, avoiding a separate schema-file read and
`call_mcp_tool` wrapper. Execution still uses local stdio MCP; this is not a
replacement of Antigravity's built-in tools.

Antigravity namespaces the bundled server as `code-context_cctx`. The
remaining backend tools (`code_grep`, `code_status`, `code_sync`,
`code_workspaces`) retain the default lazy loading. Eager schemas cost tokens
each turn; remove an individual `eager` entry before installation if you prefer
lazy loading. The [retrieval rule](rules/code-context.md) encourages tool
selection, but does not guarantee that the model will select cctx on every
turn.

The plugin has no install hooks, automatic downloads, or hosted endpoint.
It reuses the backend's shared daemon, trust checks, and exclusions. Local
stdio plugins are not carried over to Antigravity Remote Agents.

## Usage dashboard

Run `/cctx-usage`, or ask "Show my Code Context usage dashboard." The
`code_usage_dashboard` tool returns a clickable local browser URL. This also
works in Antigravity IDE, which does not render MCP Apps. Keep its MCP
connection running; the browser reports an error if that connection closes.

The dashboard combines observed MCP plugin calls (including inline truncation
rate and whole-file-baseline estimates) with local 24h Antigravity transcript
telemetry (`input_tokens`, `cache_read_tokens`, `output_tokens`, prompt-cache
hit rate, and `cctx` source adoption vs `read_file`/shell search). Token counts
reflect local transcripts, not provider invoice billing. `cctx usage --hours 24`
also ingests Antigravity transcripts alongside other supported clients.

Estimates compare the sizes of distinct returned text files with delivered
tool content, using 4 UTF-8 bytes per token. This is a **whole-file-read
baseline**, not measured Antigravity billing or a claim about its alternative
behavior. Negative deltas are preserved. Other tools and unmeasurable results
do not receive invented savings. Provider input/output tokens, prompt-cache
savings, avoided turns, and billed dollar savings remain **unavailable**.

Only calls through this adapter are counted, starting at installation.
Aggregate counters, not source text, search patterns, or file paths, are saved
as private session JSON files in Antigravity's `PLUGIN_DATA` directory.
When run outside a plugin host, the fallback is
`~/.gemini/antigravity/code-context-usage/`. The loopback-only read-only server
uses an unguessable URL, same-origin checks, and no external assets.
`cctx usage` remains a separate report for its supported client logs.

Run adapter tests from this directory with `npm test`. The plugin ships plain
JavaScript and HTML: `npm run build` runs syntax checks and the test suite,
without generating a compiled bundle.

## Verify

Ask Antigravity to use Code Context to find a known file and inspect a
symbol in your trusted project, passing its absolute path as `root`.
Confirm a call to this plugin's `code_files` or `code_context` tool rather
than treating installation or catalog discovery alone as adoption.

If the process cannot start, check the executable path and inherited PATH.
For `CACHE_MISS`, continue that lookup with permitted host tools; do not
poll or use `code_sync` as a readiness loop. A denied workspace or excluded
file must not be accessed through a different tool to bypass the denial.

## Tuning & opt-out environment flags

- `CCTX_CLIENT_PROFILE=antigravity` (default): enables slim schemas, `10.8 KiB` raw JSON inline budget (compacts below the `9.6 KiB` plain-text wire cap), `code_context` default `radius=15`, and shared-process conversation isolation.
- `CCTX_INLINE_BUDGET_BYTES`: override inline byte budget (`2400..24576`).
- `CCTX_COMPACT_WIRE=0`: disable plain-text wire compaction in `scripts/mcp.mjs`.
- `CCTX_HOOK_MODE=off`: disable all `PreToolUse` and `PreInvocation` hook actions.
- `CCTX_HANDOFF_NUDGE=0`: disable `180K/250K/350K` `PreInvocation` journal handoff nudges.
- `CCTX_AUTO_OUTLINE=0`: disable automatic first-read `outline: true` rewrite on wide (`1..>=220`) `code_read` calls.
- `CCTX_AUTO_REGISTER=0`: disable automatic registration of opened local git repositories on `SessionStart`.

## References

- [Antigravity plugins](https://antigravity.google/docs/plugins/)
- [Plugin authoring](https://antigravity.google/docs/build-plugins/)
- [MCP configuration and eager loading](https://antigravity.google/docs/mcp/)
- [cctx CLI and MCP reference](../docs/REFERENCE.md)
