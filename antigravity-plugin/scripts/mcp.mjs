import { spawn } from 'node:child_process';
import { accessSync, constants } from 'node:fs';
import { homedir } from 'node:os';
import { isAbsolute, join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { compactToolResult } from './format.mjs';
import { UsageStore, createDashboard } from './usage.mjs';

const dashboardTool = {
  name: 'code_usage_dashboard',
  description: 'Get the local Antigravity Code Context usage dashboard URL. Shows observed MCP calls, truncation rate, and real Antigravity transcript token, cache-hit, and adoption metrics.',
  inputSchema: { type: 'object', properties: {}, additionalProperties: false },
  annotations: { readOnlyHint: true, destructiveHint: false, openWorldHint: false },
};

function isExecutable(candidate) {
  try {
    accessSync(candidate, process.platform === 'win32' ? constants.F_OK : constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

export function resolveCctxBinary(explicit = process.env.CCTX_BINARY) {
  if (explicit && explicit.trim()) {
    return explicit.trim();
  }
  const binary = process.platform === 'win32' ? 'cctx.exe' : 'cctx';
  const pathEntries = (process.env.PATH || '').split(process.platform === 'win32' ? ';' : ':').filter(Boolean);
  for (const dir of pathEntries) {
    const candidate = join(dir, binary);
    if (isExecutable(candidate)) {
      return candidate;
    }
  }
  const home = homedir();
  const fallbacks = process.platform === 'win32'
    ? [
        join(home, '.cargo', 'bin', binary),
        join(home, '.local', 'bin', binary),
      ]
    : [
        join(home, '.local', 'bin', binary),
        join(home, '.cargo', 'bin', binary),
        join('/usr/local/bin', binary),
      ];
  for (const candidate of fallbacks) {
    if (isAbsolute(candidate) && isExecutable(candidate)) {
      return candidate;
    }
  }
  return binary;
}

function jsonLines(stream, receive, fail, end = () => {}) {
  let buffer = '';
  stream.setEncoding('utf8');
  const deliver = (line) => {
    if (line.trim()) {
      receive(JSON.parse(line));
    }
  };
  stream.on('data', (chunk) => {
    try {
      buffer += chunk;
      let endIdx;
      while ((endIdx = buffer.indexOf('\n')) !== -1) {
        if (endIdx > 8 * 1024 * 1024) {
          throw new Error('MCP message exceeds 8 MiB');
        }
        deliver(buffer.slice(0, endIdx));
        buffer = buffer.slice(endIdx + 1);
      }
      if (buffer.length > 8 * 1024 * 1024) {
        throw new Error('MCP message exceeds 8 MiB');
      }
    } catch (error) {
      fail(error);
    }
  });
  stream.on('end', () => {
    try {
      deliver(buffer);
      end();
    } catch (error) {
      fail(error);
    }
  });
  stream.on('error', fail);
}

export async function runBridge({
  executable = resolveCctxBinary(),
  backendArgs = ['shared-mcp'],
  directory = process.env.PLUGIN_DATA || join(homedir(), '.gemini', 'antigravity', 'code-context-usage'),
  transcriptsRoot,
} = {}) {
  const store = new UsageStore(directory, undefined, { transcriptsRoot, executable });
  await store.initialize();
  let queued = Promise.resolve();
  const dashboard = await createDashboard(store, () => queued);
  const childEnv = {
    ...process.env,
    CCTX_CLIENT_PROFILE: process.env.CCTX_CLIENT_PROFILE || 'antigravity',
  };
  const child = spawn(executable, backendArgs, {
    stdio: ['pipe', 'pipe', 'inherit'],
    windowsHide: true,
    env: childEnv,
  });
  const pending = new Map();
  const ownCalls = new Set();
  let inputEnded = false;
  let failure;
  const send = (message) => {
    if (!process.stdout.write(`${JSON.stringify(message)}\n`)) {
      child.stdout.pause();
      process.stdout.once('drain', () => child.stdout.resume());
    }
  };
  const fail = (error) => {
    failure ??= error;
    child.kill();
  };
  const rpcError = (id, message) => send({ jsonrpc: '2.0', id, error: { code: -32602, message } });
  const exited = new Promise((resolveExit) => {
    child.once('error', (error) => { failure = error; resolveExit(1); });
    child.once('close', (code) => resolveExit(code ?? 1));
  });
  child.stdin.on('error', fail);
  process.stdout.on('error', fail);
  jsonLines(process.stdin, (message) => {
    if (message.method === 'tools/call' && message.params?.name === dashboardTool.name) {
      const args = message.params.arguments === undefined ? {} : message.params.arguments;
      if (!args || typeof args !== 'object' || Array.isArray(args) || Object.keys(args).length) {
        rpcError(message.id, 'Dashboard arguments must be an empty object');
        return;
      }
      const task = queued.then(async () => {
        const usage = await store.report('all', 8);
        const agy = usage.antigravity;
        const sav = usage.savings;
        const fmtSecs = (secs) => {
          const s = Math.max(0, Math.round(Number(secs || 0)));
          const h = Math.floor(s / 3600);
          const m = Math.floor((s % 3600) / 60);
          const r = s % 60;
          if (h > 0) return `${h}h ${m}m`;
          if (m > 0) return `${m}m ${r}s`;
          return `${r}s`;
        };
        const costPart = sav && (sav.savedUsd > 0 || sav.usedUsd > 0)
          ? `Est. cost saved: $${sav.savedUsd.toFixed(2)} (${sav.savingsPct.toFixed(1)}% less; ~$${sav.withoutCctxUsd.toFixed(2)} -> $${sav.usedUsd.toFixed(2)}) · Time saved: ~${fmtSecs(sav.timeSavedSecs)}`
          : null;
        const adoptPct = sav?.adoptionPct ?? agy?.adoptionPct ?? null;
        const summaryLine = agy && agy.turns > 0
          ? `Antigravity 8h: ${adoptPct !== null ? `${adoptPct}% source adoption` : 'adoption n/a'} · ${agy.cacheHitPct !== null ? `${agy.cacheHitPct}% prompt cache hit` : 'cache n/a'} · ${agy.turns} turns.`
          : 'No Antigravity transcript turns recorded in the last 8h yet.';
        const lines = [
          `Open Code Context usage: ${dashboard.url}`,
          ...(costPart ? [costPart] : []),
          summaryLine,
          'Savings are modeled estimates (@ $0.001/AIC) from local Antigravity logs, not invoice billing.',
        ];
        send({ jsonrpc: '2.0', id: message.id, result: {
          content: [{ type: 'text', text: lines.join('\n') }],
          structuredContent: { url: dashboard.url, usage },
        } });
      }).catch((error) => rpcError(message.id, error.message));
      ownCalls.add(task);
      void task.finally(() => ownCalls.delete(task));
      return;
    }
    if (message.id !== undefined && message.method) {
      const key = JSON.stringify(message.id);
      if (pending.has(key) || pending.size >= 128) {
        rpcError(message.id, 'Duplicate request ID or too many pending requests');
        return;
      }
      pending.set(key, { request: message, started: performance.now() });
    }
    if (!child.stdin.write(`${JSON.stringify(message)}\n`)) {
      process.stdin.pause();
      child.stdin.once('drain', () => process.stdin.resume());
    }
  }, fail, () => {
    inputEnded = true;
    child.stdin.end();
  });
  jsonLines(child.stdout, (message) => {
    const key = JSON.stringify(message.id);
    const call = message.method ? undefined : pending.get(key);
    if (call) {
      pending.delete(key);
      if (call.request.method === 'tools/list' && Array.isArray(message.result?.tools)) {
        message.result.tools.push(dashboardTool);
      }
      if (call.request.method === 'tools/call') {
        const elapsed = performance.now() - call.started;
        const toolName = call.request.params?.name;
        const rawMessage = message;
        const compactEnabled = process.env.CCTX_COMPACT_WIRE !== '0';
        const compacted = compactEnabled
          ? compactToolResult(toolName, message.result)
          : { changed: false, content: message.result?.content ?? [] };
        const deliveredBytes = Buffer.byteLength(JSON.stringify(compacted.content));
        queued = queued.then(() => store.record(call.request, rawMessage, elapsed, deliveredBytes)).catch((error) => {
          store.error = error;
          console.error(`CCTX_USAGE collection failed: ${error.message}`);
        });
        if (compacted.changed && message.result) {
          message = { ...message, result: { ...message.result, content: compacted.content } };
        }
      }
    }
    send(message);
  }, fail);
  try {
    const code = await exited;
    await queued;
    await Promise.all(ownCalls);
    if (failure || code !== 0 || !inputEnded || pending.size) {
      for (const { request } of pending.values()) {
        send({ jsonrpc: '2.0', id: request.id, error: { code: -32603, message: 'cctx backend exited before replying' } });
      }
      throw failure ?? new Error(`cctx backend exited unexpectedly (code ${code})`);
    }
  } finally {
    process.stdin.pause();
    if (child.exitCode === null) {
      child.kill();
    }
    await dashboard.close();
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  runBridge().catch((error) => {
    console.error(`CCTX_MCP error: ${error.message}`);
    process.exitCode = 1;
  });
}
