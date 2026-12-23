#!/usr/bin/env bash
# Install the Code Context Claude Code plugin from this repository's marketplace.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MARKETPLACE="code-context"
PLUGIN="code-context@${MARKETPLACE}"
TOOL_RULE="mcp__plugin_code-context_code-context__*"
BUILD_BINARY=0
ALLOW_TOOLS=0
UNINSTALL=0

for arg in "$@"; do
  case "$arg" in
    --build) BUILD_BINARY=1 ;;
    --allow-tools) ALLOW_TOOLS=1 ;;
    --uninstall) UNINSTALL=1 ;;
    -h|--help)
      echo "Usage: $0 [--build] [--allow-tools] [--uninstall]"
      echo "  --build        Build release cctx and install it to ~/.local/bin/cctx"
      echo "  --allow-tools  Add ${TOOL_RULE} to permissions.allow in ~/.claude/settings.json"
      echo "  --uninstall    Uninstall the plugin and remove the marketplace"
      exit 0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      exit 2
      ;;
  esac
done

if ! command -v claude >/dev/null 2>&1; then
  echo "Error: claude (Claude Code CLI) not found on PATH." >&2
  exit 1
fi

if [[ "${UNINSTALL}" -eq 1 ]]; then
  claude plugin uninstall "${PLUGIN}" || true
  claude plugin marketplace remove "${MARKETPLACE}" || true
  exit 0
fi

if [[ "${BUILD_BINARY}" -eq 1 ]]; then
  echo "Building release cctx binary..."
  (cd "${REPO_ROOT}" && cargo build --release --locked)
  mkdir -p "${HOME}/.local/bin"
  install -m 0755 "${REPO_ROOT}/target/release/cctx" "${HOME}/.local/bin/cctx"
fi

if ! command -v cctx >/dev/null 2>&1; then
  echo "Warning: cctx is not on PATH; the plugin's MCP server and hooks call 'cctx' directly." >&2
  echo "         Add \$HOME/.local/bin to PATH or rerun with --build." >&2
fi

claude plugin validate "${REPO_ROOT}/claude-plugin"
claude plugin validate "${REPO_ROOT}"
claude plugin marketplace add "${REPO_ROOT}" || claude plugin marketplace update "${MARKETPLACE}"
claude plugin install "${PLUGIN}"

if [[ "${ALLOW_TOOLS}" -eq 1 ]]; then
  python3 - "${HOME}/.claude/settings.json" "${TOOL_RULE}" <<'PY'
import json, os, sys
path, rule = sys.argv[1], sys.argv[2]
data = {}
if os.path.exists(path):
    with open(path, encoding="utf-8") as fh:
        data = json.load(fh)
allow = data.setdefault("permissions", {}).setdefault("allow", [])
if rule in allow:
    print(f"{path}: {rule} already allowed")
else:
    allow.append(rule)
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump(data, fh, indent=2)
        fh.write("\n")
    os.replace(tmp, path)
    print(f"{path}: allowed {rule}")
PY
fi

if claude mcp get code-context >/dev/null 2>&1; then
  echo "Note: a separate 'code-context' MCP server is also configured; remove it with"
  echo "      'claude mcp remove code-context' to avoid duplicate tools."
fi
echo "Installed ${PLUGIN}. Start a new Claude Code session (or run /reload-plugins)."
