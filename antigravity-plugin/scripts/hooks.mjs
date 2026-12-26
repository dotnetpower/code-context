import { spawn } from 'node:child_process';
import { closeSync, existsSync, mkdirSync, openSync, readFileSync, readSync, statSync, writeFileSync } from 'node:fs';
import { createConnection } from 'node:net';
import { homedir } from 'node:os';
import { dirname, extname, isAbsolute, join, relative, resolve, sep } from 'node:path';
import { pathToFileURL } from 'node:url';
import { resolveCctxBinary } from './mcp.mjs';
import { textExtensions } from './usage.mjs';

const LARGE_WHOLE_READ_BYTES = 16 * 1024;
const MAX_ALLOWED_READ_LINES = 400;
const AUTO_OUTLINE_MIN_LINES = 220;
const HANDOFF_BUCKETS = [180_000, 250_000, 350_000];
const HANDOFF_RESET_BELOW = 120_000;
const TRANSCRIPT_TAIL_BYTES = 256 * 1024;
const SKIP_SEGMENTS = ['/.gemini/', '/.copilot/', '/.claude/', '/.github/', '/.vscode/', '/.git/'];
const BARE_SEARCH_BINS = new Set(['grep', 'egrep', 'fgrep', 'rg', 'ripgrep', 'find', 'fd']);
const BARE_READ_BINS = new Set(['cat', 'head', 'sed']);
const HARMLESS_LEAD_BINS = new Set(['cd', 'pwd', 'true']);
const HARMLESS_PIPE_BINS = new Set(['head', 'tail', 'wc', 'sort', 'uniq', 'cut', 'nl', 'tr', 'sed']);
const ALLOW_CMD_MARKERS = [
  'CCTX_ALLOW_HOST_READ',
  '# host-read',
  'git ',
  'cargo ',
  'npm ',
  'pytest',
  'python',
  'node ',
  'curl ',
  'diff ',
  'make ',
  'docker ',
  'kubectl ',
  'az ',
  'gh ',
  '>',
  '<<',
];

export function cctxStateDir(env = process.env) {
  if (env.CCTX_HOME && isAbsolute(env.CCTX_HOME)) {
    return env.CCTX_HOME;
  }
  const home = env.HOME || homedir();
  if (process.platform === 'win32') {
    const base = env.LOCALAPPDATA || join(env.USERPROFILE || home, 'AppData', 'Local');
    return join(base, 'code-context');
  }
  return join(home, '.local', 'state', 'code-context');
}

export function loadRegisteredSpecs(stateDir = cctxStateDir()) {
  try {
    const raw = readFileSync(join(stateDir, 'workspaces.json'), 'utf8');
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed.filter((s) => typeof s?.root === 'string' && isAbsolute(s.root)) : [];
  } catch {
    return [];
  }
}

export function matchRegisteredSpec(targetPath, specs) {
  if (typeof targetPath !== 'string' || !isAbsolute(targetPath)) {
    return null;
  }
  const resolved = resolve(targetPath);
  let best = null;
  for (const spec of specs) {
    const root = resolve(spec.root);
    const rel = relative(root, resolved);
    if (rel === '' || (!rel.startsWith('..') && !isAbsolute(rel))) {
      if (!best || root.length > resolve(best.root).length) {
        best = spec;
      }
    }
  }
  return best;
}

function isExcludedByPrefix(relPath, spec) {
  if (!relPath) return false;
  const norm = relPath.split(sep).join('/');
  for (const pattern of spec.excludes || []) {
    if (typeof pattern !== 'string') continue;
    const prefix = pattern.replace(/\/\*\*$/, '').replace(/\/\*$/, '');
    if (prefix && (norm === prefix || norm.startsWith(`${prefix}/`))) {
      return true;
    }
  }
  return false;
}

function firstBin(segment) {
  const tokens = segment.trim().split(/\s+/).filter(Boolean);
  let i = 0;
  while (i < tokens.length && /^[A-Za-z_][A-Za-z0-9_]*=/.test(tokens[i])) i += 1;
  if (tokens[i] === 'env') i += 1;
  return { bin: tokens[i]?.split('/').pop() || '', tokens: tokens.slice(i) };
}

function classifyShellBypass(cmd) {
  // Split sequential segments (`&&`, `;`), skipping harmless `cd`/`pwd` setup commands.
  const seqSegments = cmd.split(/&&|;/).map((s) => s.trim()).filter(Boolean);
  const effective = [];
  for (const seg of seqSegments) {
    const { bin } = firstBin(seg);
    if (HARMLESS_LEAD_BINS.has(bin)) continue;
    effective.push(seg);
  }
  if (effective.length !== 1) return null;

  // Allow simple read-only pipelines like `grep ... | head -n 40`.
  const pipeParts = effective[0].split('|').map((s) => s.trim()).filter(Boolean);
  if (pipeParts.length === 0) return null;
  for (const tail of pipeParts.slice(1)) {
    const { bin } = firstBin(tail);
    if (!HARMLESS_PIPE_BINS.has(bin)) return null;
  }

  const primary = firstBin(pipeParts[0]);
  if (BARE_SEARCH_BINS.has(primary.bin)) {
    return { kind: primary.bin === 'find' || primary.bin === 'fd' ? 'files' : 'search', bin: primary.bin };
  }
  if (BARE_READ_BINS.has(primary.bin)) {
    if (primary.bin === 'sed' && !primary.tokens.some((t) => t === '-n' || t.startsWith('-n'))) {
      return null;
    }
    // Only flag cat/head/sed -n if at least one token looks like a text source file path.
    const targetsSource = primary.tokens.slice(1).some((tok) => {
      if (tok.startsWith('-')) return false;
      const clean = tok.replace(/^['"]|['"]$/g, '');
      return textExtensions.has(extname(clean).toLowerCase());
    });
    if (targetsSource) {
      return { kind: 'read', bin: primary.bin };
    }
  }
  return null;
}

export function evaluatePreToolUse(payload, { specs = loadRegisteredSpecs(), env = process.env } = {}) {
  if ((env.CCTX_HOOK_MODE || '').trim().toLowerCase() === 'off') {
    return {};
  }
  const toolCall = payload?.toolCall;
  const toolName = toolCall?.name;
  const args = toolCall?.args || {};
  if (!toolName || !specs.length) {
    return {};
  }

  if (toolName === 'mcp_code-context_cctx_code_read') {
    const ranges = Array.isArray(args.ranges) ? args.ranges : [];
    const root = typeof args.root === 'string' ? args.root.replace(/\/+$/, '') : '';
    const convId = typeof payload?.conversationId === 'string' && payload.conversationId
      ? payload.conversationId
      : 'default';
    const statePath = typeof payload?.artifactDirectoryPath === 'string' && isAbsolute(payload.artifactDirectoryPath)
      ? join(payload.artifactDirectoryPath, 'scratch', '.cctx_outlined_files.json')
      : null;
    const recordOutlined = (relPaths) => {
      if (!statePath || !relPaths.length) return;
      let seen = {};
      try { seen = JSON.parse(readFileSync(statePath, 'utf8')) || {}; } catch { seen = {}; }
      let changed = false;
      for (const rp of relPaths) {
        const norm = rp.replace(/^\.\//, '').replace(/^\/+/, '');
        if (!norm) continue;
        const k = `${convId}::${root}::${norm}`;
        if (!seen[k]) { seen[k] = Date.now(); changed = true; }
      }
      if (!changed) return;
      const entries = Object.entries(seen);
      if (entries.length > 256) seen = Object.fromEntries(entries.slice(-256));
      try {
        mkdirSync(dirname(statePath), { recursive: true, mode: 0o700 });
        writeFileSync(statePath, JSON.stringify(seen), { mode: 0o600 });
      } catch { /* fail open */ }
    };
    if (args.outline || args.symbol) {
      recordOutlined(ranges.map((r) => (typeof r?.path === 'string' ? r.path : '')).filter(Boolean));
    }
    if ((env.CCTX_AUTO_OUTLINE || '').trim() === '0') {
      return {};
    }
    if (args.outline || args.symbol || args.page || args.compress) {
      return {};
    }
    if (ranges.length !== 1) {
      return {};
    }
    const r = ranges[0];
    const start = Number(r?.start);
    const end = Number(r?.end);
    const relPath = typeof r?.path === 'string' ? r.path : '';
    if (!relPath || !Number.isFinite(start) || !Number.isFinite(end)
        || start !== 1 || (end - start + 1) < AUTO_OUTLINE_MIN_LINES) {
      return {};
    }
    const normRel = relPath.replace(/^\.\//, '').replace(/^\/+/, '');
    const key = `${convId}::${root}::${normRel}`;
    if (statePath) {
      let seen = {};
      try { seen = JSON.parse(readFileSync(statePath, 'utf8')) || {}; } catch { seen = {}; }
      if (seen[key]) {
        return {};
      }
      recordOutlined([relPath]);
    }
    return {
      decision: 'allow',
      overwrite: { outline: true },
    };
  }

  if (toolName === 'read_file') {
    const targetPath = args.Path ?? args.path;
    if (typeof targetPath !== 'string' || !isAbsolute(targetPath)) {
      return {};
    }
    if (SKIP_SEGMENTS.some((seg) => targetPath.includes(seg))) {
      return {};
    }
    if (!textExtensions.has(extname(targetPath).toLowerCase())) {
      return {};
    }
    const spec = matchRegisteredSpec(targetPath, specs);
    if (!spec) {
      return {};
    }
    const rel = relative(resolve(spec.root), resolve(targetPath));
    if (isExcludedByPrefix(rel, spec)) {
      return {};
    }

    const startLine = Number(args.StartLine);
    const endLine = Number(args.EndLine);
    const hasEndBound = args.EndLine !== undefined;
    const hasByteOffset = args.ByteOffset !== undefined;
    if (hasEndBound || hasByteOffset) {
      // Allow focused slices (<= 200 lines) for pre-edit checks or CACHE_MISS fallbacks;
      // redirect giant bounded dumps like StartLine=1..EndLine=800 to cctx.
      const effectiveStart = Number.isFinite(startLine) && startLine >= 1 ? startLine : 1;
      if (Number.isFinite(endLine) && (endLine - effectiveStart + 1) > MAX_ALLOWED_READ_LINES) {
        return {
          decision: 'deny',
          reason: `Wide read_file slice (${endLine - effectiveStart + 1} lines > ${MAX_ALLOWED_READ_LINES}) on registered source ${rel}. Use mcp_code-context_cctx_code_read(root=${JSON.stringify(spec.root)}, ranges=[{path:${JSON.stringify(rel)},start:1,end:150}], outline=true) or mcp_code-context_cctx_code_context instead, or narrow StartLine/EndLine to <=${MAX_ALLOWED_READ_LINES} lines.`,
        };
      }
      return {};
    }

    let size = 0;
    try {
      const info = statSync(targetPath);
      if (!info.isFile()) return {};
      size = info.size;
    } catch {
      return {};
    }
    if (size <= LARGE_WHOLE_READ_BYTES) {
      return {};
    }
    return {
      decision: 'deny',
      reason: `Registered workspace source file (${Math.ceil(size / 1024)} KiB) requested without line bounds. Use mcp_code-context_cctx_code_read(root=${JSON.stringify(spec.root)}, ranges=[{path:${JSON.stringify(rel)},start:1,end:150}], outline=true) or mcp_code-context_cctx_code_context instead — or pass StartLine/EndLine (<=200 lines) for a targeted slice.`,
    };
  }

  if (toolName === 'run_command') {
    const cmd = typeof args.CommandLine === 'string' ? args.CommandLine.trim() : '';
    if (!cmd || cmd.includes('\n')) {
      return {};
    }
    if (ALLOW_CMD_MARKERS.some((marker) => cmd.includes(marker))) {
      return {};
    }
    if (SKIP_SEGMENTS.some((seg) => cmd.includes(seg)) || cmd.includes('/tmp/')) {
      return {};
    }
    const bypass = classifyShellBypass(cmd);
    if (!bypass) {
      return {};
    }
    const workspaceRoot = payload.cwd || (Array.isArray(payload.workspacePaths) ? payload.workspacePaths[0] : null);
    const spec = matchRegisteredSpec(workspaceRoot, specs);
    if (!spec) {
      return {};
    }
    const absPaths = cmd.match(/(?:^|\s)(\/[^\s'"|;&]+)/g) || [];
    for (const raw of absPaths) {
      const p = raw.trim();
      if (!matchRegisteredSpec(p, specs)) {
        return {};
      }
    }
    const suggested = bypass.kind === 'files'
      ? `mcp_code-context_cctx_code_files(root=${JSON.stringify(spec.root)}, glob=...)`
      : bypass.kind === 'read'
        ? `mcp_code-context_cctx_code_read(root=${JSON.stringify(spec.root)}, ranges=[...], outline=true)`
        : `mcp_code-context_cctx_code_context(root=${JSON.stringify(spec.root)}, pattern=...) or mcp_code-context_cctx_code_grep`;
    return {
      decision: 'deny',
      reason: `Shell ${bypass.bin} source lookup inside registered workspace ${spec.root}. Use ${suggested} to save context tokens (or add '# host-read' if host access is required for excluded files).`,
    };
  }

  return {};
}

function readLastPromptTokens(transcriptPath) {
  if (typeof transcriptPath !== 'string' || !isAbsolute(transcriptPath)) return null;
  let fd;
  try {
    const info = statSync(transcriptPath);
    if (!info.isFile() || info.size === 0) return null;
    const readLen = Math.min(info.size, TRANSCRIPT_TAIL_BYTES);
    const buf = Buffer.allocUnsafe(readLen);
    fd = openSync(transcriptPath, 'r');
    readSync(fd, buf, 0, readLen, info.size - readLen);
    const lines = buf.toString('utf8').split('\n');
    for (let i = lines.length - 1; i >= 0; i -= 1) {
      const line = lines[i].trim();
      if (!line || !line.includes('"PLANNER_RESPONSE"')) continue;
      try {
        const obj = JSON.parse(line);
        if (obj.type === 'PLANNER_RESPONSE') {
          const total = Number(obj.input_tokens || 0) + Number(obj.cache_read_tokens || 0);
          if (Number.isFinite(total) && total > 0) return total;
        }
      } catch {
        // Ignore partial leading line in tail chunk
      }
    }
  } catch {
    return null;
  } finally {
    if (fd !== undefined) {
      try { closeSync(fd); } catch {}
    }
  }
  return null;
}

export function evaluatePreInvocation(payload, { env = process.env } = {}) {
  if ((env.CCTX_HOOK_MODE || '').trim().toLowerCase() === 'off') return {};
  if ((env.CCTX_HANDOFF_NUDGE || '').trim() === '0') return {};
  // Gate turn-level notices strictly on invocationNum === 0 to avoid per-tool-call spam.
  if (Number(payload?.invocationNum ?? 0) !== 0) return {};

  const promptTokens = readLastPromptTokens(payload?.transcriptPath);
  if (!promptTokens) return {};

  const convId = typeof payload?.conversationId === 'string' && payload.conversationId
    ? payload.conversationId
    : 'default';
  const statePath = typeof payload?.artifactDirectoryPath === 'string' && isAbsolute(payload.artifactDirectoryPath)
    ? join(payload.artifactDirectoryPath, 'scratch', '.cctx_handoff_state.json')
    : null;

  let state = {};
  if (statePath) {
    try {
      state = JSON.parse(readFileSync(statePath, 'utf8')) || {};
    } catch {
      state = {};
    }
  }

  const saveState = (next) => {
    if (!statePath) return;
    try {
      mkdirSync(dirname(statePath), { recursive: true, mode: 0o700 });
      writeFileSync(statePath, JSON.stringify(next), { mode: 0o600 });
    } catch {
      // Fail open on state write errors
    }
  };

  if (promptTokens < HANDOFF_RESET_BELOW) {
    if (state[convId]) {
      delete state[convId];
      saveState(state);
    }
    return {};
  }

  let bucket = 0;
  for (const threshold of HANDOFF_BUCKETS) {
    if (promptTokens >= threshold) bucket = threshold;
  }
  if (!bucket || Number(state[convId] || 0) >= bucket) {
    return {};
  }

  state[convId] = bucket;
  saveState(state);

  const wsRoot = Array.isArray(payload?.workspacePaths) && payload.workspacePaths[0]
    ? payload.workspacePaths[0]
    : (payload?.cwd || '<abs_root>');
  const approxK = Math.round(promptTokens / 1000);
  let systemMsg;
  let userBanner;
  if (bucket >= 350_000) {
    systemMsg = `Context checkpoint (~${approxK}K tokens, critical): avoid starting new broad exploration; wrap up the current step, run \`cctx --root ${wsRoot} journal record\`, and end your reply by clearly recommending \`/compact\` now.`;
    userBanner = `> 🚨 **Context ~${approxK}K tokens** — 컨텍스트가 매우 큽니다. 이번 응답 완료 즉시 \`/compact\`를 실행하거나 새 대화로 이어가세요.`;
  } else if (bucket >= 250_000) {
    systemMsg = `Context checkpoint (~${approxK}K tokens, high): once the current step finishes, record concise progress via \`cctx --root ${wsRoot} journal record\` and end your reply with a 1-line \`/compact\` recommendation before starting new work.`;
    userBanner = `> ⚠️ **Context ~${approxK}K tokens** — 긴 스레드에서는 캐시 재읽기/재구축 비용이 커집니다. 이번 응답 완료 후 \`/compact\` 실행을 권장합니다.`;
  } else {
    systemMsg = `Context checkpoint (~${approxK}K tokens): finish the current task normally; at a natural stopping point, snapshot key state via \`cctx --root ${wsRoot} journal record\` and add a 1-line \`/compact\` suggestion at the end of your reply.`;
    userBanner = `> 💡 **Context ~${approxK}K tokens** — 현재 작업이 마무리되면 \`/compact\`를 실행하면 캐시 재읽기 비용을 줄일 수 있습니다.`;
  }
  return {
    injectSteps: [
      {
        systemMessage: {
          systemMessage: systemMsg,
          metadata: {
            user_markdown: userBanner,
          },
        },
      },
    ],
  };
}

export function isEligibleForAutoRegister(workspacePath, env = process.env) {
  if ((env.CCTX_AUTO_REGISTER || '').trim() === '0') return false;
  if (typeof workspacePath !== 'string' || !isAbsolute(workspacePath)) return false;
  const resolved = resolve(workspacePath);
  const home = resolve(env.HOME || homedir());
  if (resolved === '/' || resolved === home) return false;
  if (resolved.startsWith('/tmp/') || SKIP_SEGMENTS.some((seg) => resolved.includes(seg))) return false;
  return existsSync(join(resolved, '.git'));
}

export async function warmWorkspaceRoots(
  workspacePaths,
  { stateDir = cctxStateDir(), specs = loadRegisteredSpecs(stateDir), env = process.env, registerBinary = null } = {},
) {
  if (process.platform === 'win32' || !Array.isArray(workspacePaths) || !workspacePaths.length) {
    return 0;
  }
  const roots = new Set();
  for (const ws of workspacePaths) {
    const spec = matchRegisteredSpec(ws, specs);
    if (spec) {
      roots.add(spec.root);
    } else if (isEligibleForAutoRegister(ws, env)) {
      // Auto-register trusted local git workspaces opened in Antigravity so new projects get immediate cctx coverage.
      const bin = registerBinary || resolveCctxBinary(env.CCTX_BINARY);
      try {
        const child = spawn(bin, ['--root', resolve(ws), 'register'], {
          stdio: 'ignore',
          detached: true,
          windowsHide: true,
          env,
        });
        child.unref();
      } catch {
        // Fail open if binary cannot be spawned
      }
      roots.add(resolve(ws));
    }
  }
  if (!roots.size) {
    return 0;
  }
  const sockPath = join(stateDir, 'daemon.sock');
  let sent = 0;
  await Promise.all([...roots].slice(0, 4).map((root) => new Promise((done) => {
    const socket = createConnection(sockPath);
    const timer = setTimeout(() => {
      socket.destroy();
      done();
    }, 300);
    socket.once('connect', () => {
      const payload = JSON.stringify({ root, name: 'code_warm_hint', arguments: {}, compact: true });
      socket.end(`${payload}\n`, () => {
        sent += 1;
        clearTimeout(timer);
        done();
      });
    });
    socket.once('error', () => {
      clearTimeout(timer);
      done();
    });
  })));
  return sent;
}

async function readStdin() {
  const chunks = [];
  for await (const chunk of process.stdin) {
    chunks.push(chunk);
  }
  return Buffer.concat(chunks).toString('utf8');
}

async function main() {
  const mode = process.argv[2];
  let payload = {};
  try {
    const raw = await readStdin();
    if (raw.trim()) {
      payload = JSON.parse(raw);
    }
  } catch {
    process.stdout.write('{}\n');
    return;
  }
  try {
    if (mode === 'session-start') {
      await warmWorkspaceRoots(payload.workspacePaths || (payload.cwd ? [payload.cwd] : []));
      process.stdout.write('{}\n');
      return;
    }
    if (mode === 'pre-invocation') {
      const result = evaluatePreInvocation(payload);
      process.stdout.write(`${JSON.stringify(result)}\n`);
      return;
    }
    if (mode === 'pre-tool-use') {
      const result = evaluatePreToolUse(payload);
      process.stdout.write(`${JSON.stringify(result)}\n`);
      return;
    }
  } catch {
    // Always fail open so hook issues never break user workflows.
  }
  process.stdout.write('{}\n');
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  main().catch(() => {
    process.stdout.write('{}\n');
  });
}
