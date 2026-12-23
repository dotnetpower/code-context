#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PLUGIN_SRC="${REPO_ROOT}/antigravity-plugin"
PLUGIN_DEST="${ANTIGRAVITY_PLUGIN_DEST:-${HOME}/.gemini/config/plugins/code-context}"
BUILD_BINARY=0
RESTART_DAEMON=1

for arg in "$@"; do
  case "$arg" in
    --build) BUILD_BINARY=1 ;;
    --no-restart) RESTART_DAEMON=0 ;;
    -h|--help)
      echo "Usage: $0 [--build] [--no-restart]"
      echo "  --build       Build release cctx binary and install to ~/.local/bin/cctx"
      echo "  --no-restart  Skip restarting the background cctx daemon"
      exit 0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      exit 2
      ;;
  esac
done

NODE_BIN="$(command -v node || true)"
if [[ -z "${NODE_BIN}" ]]; then
  echo "Error: node (20+) not found on PATH." >&2
  exit 1
fi

if [[ "${BUILD_BINARY}" -eq 1 ]]; then
  echo "Building release cctx binary..."
  (cd "${REPO_ROOT}" && cargo build --release --locked)
  mkdir -p "${HOME}/.local/bin"
  install -m 0755 "${REPO_ROOT}/target/release/cctx" "${HOME}/.local/bin/cctx"
fi

CCTX_BIN="${CCTX_BINARY:-$(command -v cctx || true)}"
if [[ -z "${CCTX_BIN}" && -x "${HOME}/.local/bin/cctx" ]]; then
  CCTX_BIN="${HOME}/.local/bin/cctx"
fi
if [[ -z "${CCTX_BIN}" && -x "${HOME}/.cargo/bin/cctx" ]]; then
  CCTX_BIN="${HOME}/.cargo/bin/cctx"
fi
if [[ -z "${CCTX_BIN}" ]]; then
  echo "Error: cctx binary not found. Pass --build or install cctx first." >&2
  exit 1
fi

echo "Using node: ${NODE_BIN}"
echo "Using cctx: ${CCTX_BIN}"

mkdir -p "$(dirname "${PLUGIN_DEST}")"
rm -rf "${PLUGIN_DEST}"
cp -R "${PLUGIN_SRC}" "${PLUGIN_DEST}"

# Resolve absolute node and cctx paths into the installed mcp_config.json and hooks.json
# so Antigravity works reliably even when nvm or ~/.local/bin is not on its inherited PATH.
"${NODE_BIN}" -e '
const fs = require("node:fs");
const path = require("node:path");
const dest = process.argv[1];
const nodeBin = process.argv[2];
const cctxBin = process.argv[3];

const mcpPath = path.join(dest, "mcp_config.json");
const mcp = JSON.parse(fs.readFileSync(mcpPath, "utf8"));
mcp.mcpServers.cctx.command = nodeBin;
mcp.mcpServers.cctx.env = {
  ...(mcp.mcpServers.cctx.env || {}),
  CCTX_BINARY: cctxBin,
  CCTX_CLIENT_PROFILE: "antigravity",
};
fs.writeFileSync(mcpPath, JSON.stringify(mcp, null, 2) + "\n");

const hooksPath = path.join(dest, "hooks.json");
if (fs.existsSync(hooksPath)) {
  const hooks = JSON.parse(fs.readFileSync(hooksPath, "utf8"));
  const patchList = (arr) => {
    for (const item of arr || []) {
      if (typeof item.command === "string") {
        if (item.command.startsWith("node ")) {
          item.command = JSON.stringify(nodeBin) + item.command.slice(4);
        } else if (item.command.startsWith("cctx ")) {
          item.command = JSON.stringify(cctxBin) + item.command.slice(4);
        }
      }
      if (Array.isArray(item.hooks)) patchList(item.hooks);
    }
  };
  for (const spec of Object.values(hooks)) {
    for (const ev of ["SessionStart", "PreToolUse", "PostToolUse", "PreInvocation", "PostInvocation", "Stop"]) {
      if (Array.isArray(spec[ev])) patchList(spec[ev]);
    }
  }
  fs.writeFileSync(hooksPath, JSON.stringify(hooks, null, 2) + "\n");
}
' "${PLUGIN_DEST}" "${NODE_BIN}" "${CCTX_BIN}"

if [[ "${RESTART_DAEMON}" -eq 1 && "${BUILD_BINARY}" -eq 1 ]]; then
  echo "Restarting cctx daemon to pick up updated binary..."
  if command -v systemctl >/dev/null 2>&1 && systemctl --user is-active --quiet code-context.service 2>/dev/null; then
    systemctl --user restart code-context.service
  else
    pkill -f 'cctx daemon' 2>/dev/null || true
    sleep 0.3
    "${CCTX_BIN}" ping >/dev/null 2>&1 || true
  fi
fi

echo "Running installed plugin unit tests..."
(cd "${PLUGIN_DEST}" && "${NODE_BIN}" --test test/*.test.mjs)

echo "Verifying Antigravity MCP handshake..."
printf '%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"installer","version":"0.3.0"}}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' \
  | CCTX_BINARY="${CCTX_BIN}" CCTX_CLIENT_PROFILE=antigravity "${NODE_BIN}" "${PLUGIN_DEST}/scripts/mcp.mjs" \
  | "${NODE_BIN}" -e '
const fs = require("node:fs");
const lines = fs.readFileSync(0, "utf8").trim().split("\n").map((l) => JSON.parse(l));
const init = lines.find((m) => m.id === 1);
const list = lines.find((m) => m.id === 2);
if (!init?.result?.instructions || init.result.instructions.includes("cctxNative")) {
  throw new Error("Expected slim Antigravity instructions without cctxNative");
}
const names = (list?.result?.tools || []).map((t) => t.name);
if (!names.includes("code_context") || !names.includes("code_usage_dashboard")) {
  throw new Error("Missing expected MCP tools: " + JSON.stringify(names));
}
console.log("Verified MCP handshake: " + names.length + " tools, instructions=" + init.result.instructions.length + "B");
'

echo "Verifying native cctx hook..."
printf '%s\n' '{"toolCall":{"name":"mcp_code-context_cctx_code_read","args":{"root":"/proj","ranges":[{"path":"src/big.rs","start":1,"end":400}]}}}' \
  | "${CCTX_BIN}" hook pre-tool-use \
  | "${NODE_BIN}" -e '
const fs = require("node:fs");
const out = JSON.parse(fs.readFileSync(0, "utf8").trim());
if (out.decision !== "allow" || out.overwrite?.outline !== true) {
  throw new Error("Unexpected hook output: " + JSON.stringify(out));
}
console.log("Verified native Rust cctx hook: auto-outline overwrite OK");
'

echo "Installed Antigravity plugin to ${PLUGIN_DEST}"
