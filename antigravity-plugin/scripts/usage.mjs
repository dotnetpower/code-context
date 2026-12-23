import { execFile } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { createServer } from 'node:http';
import { mkdir, readFile, readdir, realpath, rename, stat, writeFile } from 'node:fs/promises';
import { homedir } from 'node:os';
import { extname, isAbsolute, join, relative, resolve, sep } from 'node:path';
import { promisify } from 'node:util';

const execFileAsync = promisify(execFile);

export const textExtensions = new Set([
  '.rs', '.py', '.pyi', '.ts', '.tsx', '.js', '.jsx', '.mjs', '.cjs', '.json', '.jsonc', '.toml',
  '.md', '.mdx', '.rst', '.txt', '.yaml', '.yml', '.html', '.css', '.scss', '.sh', '.bash', '.zsh', '.sql',
  '.go', '.java', '.kt', '.swift', '.dart', '.cs', '.c', '.cpp', '.cc', '.h', '.hpp', '.xml', '.vue', '.svelte',
  '.tf', '.tfvars', '.hcl', '.proto', '.graphql', '.gql', '.prisma', '.rb', '.php', '.zig', '.ini', '.cfg',
]);
const knownTextBasenames = new Set([
  'Makefile', 'GNUmakefile', 'Dockerfile', 'Containerfile', 'Justfile', 'Caddyfile', 'BUILD', 'WORKSPACE', 'Brewfile',
]);
function isTextSourcePath(p) {
  if (typeof p !== 'string' || !p) return false;
  const base = p.split('/').pop()?.split('\\').pop() || '';
  return knownTextBasenames.has(base) || textExtensions.has(extname(base).toLowerCase());
}
const numericFields = [
  'calls', 'failures', 'cacheMisses', 'inlineTruncations', 'rawResponseBytes', 'responseBytes', 'totalMs',
  'baselineCalls', 'baselineBytes', 'baselineResponseBytes', 'baselineUnavailable',
  'uniqueFilesMeasured', 'repeatFileReads',
];
const toolNames = new Set([
  'code_context', 'code_read', 'code_files', 'code_grep',
  'code_sync', 'code_status', 'code_workspaces',
]);
const SHELL_SEARCH_RE = /(?:^|&&|\|\||;)\s*(?:env\s+)?(?:grep|egrep|fgrep|rg|ripgrep|find|fd)\b/;
const NON_SOURCE_PATH_RE = /\/(?:\.gemini|\.copilot|\.claude|\.vscode|\.git|\.agents|\.user_uploaded|browser_sandbox|browser_evidence)\/|^\/tmp\//;
const STEP_TS_RE = /Created At:\s*([^\n]+)\nCompleted At:\s*([^\n]+)/;
const HOST_OFFLOAD_RE = /^(?:Created At:[^\n]+\nCompleted At:[^\n]+\n)?The tool's output was truncated due to being too long\./;
const VALID_WINDOWS = new Set([1, 6, 8, 24]);
const CLI_CACHE_TTL_MS = 5_000;

function finiteOpt(value) {
  if (value === null || value === undefined || value === '') return null;
  const n = Number(value);
  return Number.isFinite(n) ? n : null;
}

function roundOpt(value, decimals = 1) {
  const n = finiteOpt(value);
  if (n === null) return null;
  const factor = 10 ** decimals;
  return Math.round(n * factor) / factor;
}

function modelRatesPerTokenAic(model = '') {
  const lower = String(model).toLowerCase();
  if (lower.includes('gemini')) {
    if (lower.includes('flash')) return { input: 50e-6, cacheRead: 5e-6, output: 200e-6 };
    if (lower.includes('neon')) return { input: 300e-6, cacheRead: 15e-6, output: 1500e-6 };
    if (lower.includes('hydrogen')) return { input: 150e-6, cacheRead: 7.5e-6, output: 750e-6 };
    return { input: 200e-6, cacheRead: 10e-6, output: 1000e-6 };
  }
  if (lower.includes('opus')) return { input: 500e-6, cacheRead: 50e-6, output: 2500e-6 };
  if (lower.includes('sonnet')) return { input: 300e-6, cacheRead: 30e-6, output: 1500e-6 };
  if (lower.includes('haiku')) return { input: 100e-6, cacheRead: 10e-6, output: 500e-6 };
  return { input: 200e-6, cacheRead: 10e-6, output: 1000e-6 };
}

export function buildSavingsFromCli(cliJson, windowHours) {
  const ts = cliJson?.token_summary;
  if (!ts || typeof ts !== 'object') return null;
  const usedAic = Number(ts.used_aic ?? 0);
  const savedAic = Number(ts.saved_aic ?? 0);
  const usedUsd = finiteOpt(ts.used_usd_0001) ?? (usedAic * 0.001);
  const savedUsd = finiteOpt(ts.saved_usd_0001) ?? (savedAic * 0.001);
  const withoutCctxUsd = usedUsd + savedUsd;
  const savingsPct = finiteOpt(ts.cost_savings_percent)
    ?? (withoutCctxUsd > 0 ? (savedUsd / withoutCctxUsd) * 100 : 0);
  const rawModels = Array.isArray(cliJson.model_usage) ? cliJson.model_usage : [];
  const models = rawModels
    .map((m) => {
      const lookupCalls = Number(m.lookup_calls ?? 0);
      return {
        model: String(m.display_name || m.model || 'unknown'),
        sessions: Number(m.sessions ?? 0),
        turns: Number(m.turns ?? 0),
        lookupCalls,
        cctxCalls: Number(m.cctx_calls ?? 0),
        cacheHitPct: roundOpt(m.prompt_cache_hit_percent, 1),
        adoptionPct: lookupCalls > 0 ? roundOpt(m.cctx_adoption_percent, 1) : null,
        usedUsd: finiteOpt(m.used_usd_0001) ?? (Number(m.used_aic ?? 0) * 0.001),
        savedUsd: finiteOpt(m.saved_usd_0001) ?? (Number(m.saved_aic ?? 0) * 0.001),
        timeSavedSecs: Number(m.saved_secs ?? 0),
        medianTurnMs: roundOpt(m.median_turn_ms, 0),
      };
    })
    .sort((a, b) => b.usedUsd - a.usedUsd);
  const rawAdvisories = Array.isArray(cliJson?.insights?.advisories) ? cliJson.insights.advisories : [];
  const advisories = rawAdvisories
    .filter((a) => a && typeof a.message === 'string' && a.code !== 'model_efficiency' && a.code !== 'subagent_formula_unpatched')
    .slice(0, 6)
    .map((a) => ({ code: String(a.code || 'info'), message: a.message }));
  return {
    source: 'cctx_cli',
    windowHours,
    usedUsd: Math.round(usedUsd * 10000) / 10000,
    savedUsd: Math.round(savedUsd * 10000) / 10000,
    withoutCctxUsd: Math.round(withoutCctxUsd * 10000) / 10000,
    savingsPct: Math.round(savingsPct * 10) / 10,
    usedAic: Math.round(usedAic * 10) / 10,
    savedAic: Math.round(savedAic * 10) / 10,
    tokensAvoided: Math.round(Number(ts.estimated_total_tokens_saved ?? 0)),
    smallerPayloadsTokens: Math.round(Number(ts.direct_tokens_saved ?? 0)),
    cacheRereadTokens: Math.round(Number(ts.compounded_history_tokens_saved ?? 0)),
    cacheRereadMultiplier: Math.round(Number(ts.effective_cache_reread_multiplier ?? 0) * 10) / 10,
    avoidedTurnTokens: Math.round(Number(ts.estimated_turn_tokens_saved ?? 0)),
    bpeFormulaTokens: Math.round(Number(ts.bpe_formula_tokens_saved ?? 0)),
    avoidedTurns: Math.round(Number(ts.turn_compression_calls ?? 0)),
    effectiveAvoidedTurns: Math.round(Number(ts.effective_avoided_turns ?? 0) * 10) / 10,
    timeSavedSecs: Math.round(Number(ts.estimated_time_saved_secs ?? 0) * 10) / 10,
    turnTimeSavedSecs: Math.round(Number(ts.avoided_turn_time_saved_secs ?? 0) * 10) / 10,
    prefillTimeSavedSecs: Math.round(Number(ts.prefill_time_saved_secs ?? 0) * 10) / 10,
    ioTimeSavedSecs: Math.round(Number(ts.lookup_io_time_saved_secs ?? 0) * 10) / 10,
    warmHitPct: roundOpt(ts.cctx_warm_cache_hit_percent, 1),
    adoptionPct: roundOpt(ts.cctx_selection_percent, 1),
    cctxCalls: finiteOpt(ts.cctx_lookup_calls),
    builtinSourceCalls: finiteOpt(ts.builtin_source_calls),
    shellSourceCalls: finiteOpt(ts.shell_lookup_bypass_calls),
    excludedPreEditCalls: finiteOpt(ts.excluded_pre_edit_views) ?? 0,
    excludedNonSourceCalls: finiteOpt(ts.excluded_non_source_calls) ?? 0,
    hookBlockedFallbacks: finiteOpt(ts.hook_blocked_fallbacks) ?? 0,
    advisories,
    models,
  };
}

export function buildFallbackSavings(antigravity, totals, windowHours) {
  let usedAic = 0;
  const models = [];
  for (const [modelName, stats] of Object.entries(antigravity?.models || {})) {
    const r = modelRatesPerTokenAic(modelName);
    const mUsedAic = stats.inputTokens * r.input + stats.cacheReadTokens * r.cacheRead + stats.outputTokens * r.output;
    usedAic += mUsedAic;
    const promptTotal = stats.inputTokens + stats.cacheReadTokens;
    models.push({
      model: modelName,
      sessions: stats.sessions || 0,
      turns: stats.turns || 0,
      cacheHitPct: promptTotal > 0 ? Math.round((stats.cacheReadTokens / promptTotal) * 1000) / 10 : null,
      adoptionPct: null,
      usedUsd: Math.round(mUsedAic * 0.001 * 10000) / 10000,
      savedUsd: 0,
      timeSavedSecs: 0,
      medianTurnMs: null,
    });
  }
  const cctxCalls = antigravity?.cctxCalls || 0;
  const avoidedTurns = Math.round((antigravity?.cctxContextCalls || 0) + (antigravity?.cctxReadCalls || 0) * 0.35);
  const directSaved = totals?.baselineCalls
    ? Math.max(0, Math.trunc((totals.baselineBytes - totals.baselineResponseBytes) / 4))
    : cctxCalls * 1500;
  const avgTurnAic = antigravity?.turns > 0 ? usedAic / antigravity.turns : 4.2;
  const avgTurnTokens = antigravity?.avgTokensPerTurn || 120_000;
  const rereadMult = 20;
  const cacheRereadTokens = directSaved * rereadMult;
  const avoidedTurnTokens = Math.round(avoidedTurns * avgTurnTokens);
  const tokensAvoided = directSaved + cacheRereadTokens + avoidedTurnTokens;
  const payloadSavedAic = (directSaved * 150e-6) + (cacheRereadTokens * 15e-6);
  const turnSavedAic = avoidedTurns * avgTurnAic;
  const savedAic = cctxCalls > 0 ? payloadSavedAic + turnSavedAic : 0;
  const usedUsd = usedAic * 0.001;
  const savedUsd = savedAic * 0.001;
  const withoutCctxUsd = usedUsd + savedUsd;
  const savingsPct = withoutCctxUsd > 0 ? (savedUsd / withoutCctxUsd) * 100 : 0;
  const turnTimeSavedSecs = avoidedTurns * 4.5;
  const prefillTimeSavedSecs = (directSaved + cacheRereadTokens) / 200_000;
  const ioTimeSavedSecs = cctxCalls * 0.08;
  const timeSavedSecs = cctxCalls > 0 ? (turnTimeSavedSecs + prefillTimeSavedSecs + ioTimeSavedSecs) : 0;
  models.sort((a, b) => b.usedUsd - a.usedUsd);
  return {
    source: 'transcript_fallback',
    windowHours,
    usedUsd: Math.round(usedUsd * 10000) / 10000,
    savedUsd: Math.round(savedUsd * 10000) / 10000,
    withoutCctxUsd: Math.round(withoutCctxUsd * 10000) / 10000,
    savingsPct: Math.round(savingsPct * 10) / 10,
    usedAic: Math.round(usedAic * 10) / 10,
    savedAic: Math.round(savedAic * 10) / 10,
    tokensAvoided: Math.round(tokensAvoided),
    smallerPayloadsTokens: Math.round(directSaved),
    cacheRereadTokens: Math.round(cacheRereadTokens),
    cacheRereadMultiplier: rereadMult,
    avoidedTurnTokens: Math.round(avoidedTurnTokens),
    bpeFormulaTokens: 0,
    avoidedTurns,
    effectiveAvoidedTurns: avoidedTurns,
    timeSavedSecs: Math.round(timeSavedSecs * 10) / 10,
    turnTimeSavedSecs: Math.round(turnTimeSavedSecs * 10) / 10,
    prefillTimeSavedSecs: Math.round(prefillTimeSavedSecs * 10) / 10,
    ioTimeSavedSecs: Math.round(ioTimeSavedSecs * 10) / 10,
    warmHitPct: null,
    adoptionPct: antigravity?.adoptionPct ?? null,
    cctxCalls: antigravity?.cctxCalls ?? 0,
    builtinSourceCalls: antigravity?.sourceReadFileCalls ?? 0,
    shellSourceCalls: antigravity?.shellSearchCalls ?? 0,
    excludedPreEditCalls: 0,
    excludedNonSourceCalls: 0,
    hookBlockedFallbacks: 0,
    advisories: [],
    models,
  };
}

function emptyOperation() {
  return Object.fromEntries(numericFields.map((key) => [key, 0]));
}

function unquoteArg(value) {
  if (typeof value !== 'string') return '';
  const trimmed = value.trim();
  if (trimmed.startsWith('"') && trimmed.endsWith('"')) {
    try {
      const parsed = JSON.parse(trimmed);
      return typeof parsed === 'string' ? parsed : trimmed;
    } catch {
      return trimmed.slice(1, -1);
    }
  }
  return trimmed;
}

function median(values) {
  if (!values.length) return null;
  const sorted = [...values].sort((a, b) => a - b);
  return Math.round(sorted[Math.floor(sorted.length / 2)]);
}

function parseStepWallMs(content) {
  const m = STEP_TS_RE.exec(content);
  if (!m) return null;
  const t1 = Date.parse(m[1].trim());
  const t2 = Date.parse(m[2].trim());
  if (Number.isFinite(t1) && Number.isFinite(t2) && t2 >= t1) {
    return t2 - t1;
  }
  return null;
}

async function baselineFiles(request, result) {
  if (!['code_context', 'code_read'].includes(request.params.name)) {
    return null;
  }
  const text = result.content?.find((item) => item.type === 'text')?.text;
  const payload = JSON.parse(text);
  const snippets = Array.isArray(payload) ? payload : payload.snippets;
  if (!Array.isArray(snippets) || snippets.length === 0 || snippets.length > 64) {
    return null;
  }
  const root = request.params.arguments?.root;
  if (typeof root !== 'string' || !isAbsolute(root)) {
    return null;
  }
  const canonicalRoot = await realpath(root);
  const paths = [...new Set(snippets.map((snippet) => snippet.path))];
  const files = [];
  for (const path of paths) {
    if (typeof path !== 'string' || isAbsolute(path) || !isTextSourcePath(path)) {
      return null;
    }
    const canonicalPath = await realpath(resolve(canonicalRoot, path));
    const within = relative(canonicalRoot, canonicalPath);
    if (within === '..' || within.startsWith(`..${sep}`) || isAbsolute(within)) {
      return null;
    }
    const info = await stat(canonicalPath);
    if (!info.isFile()) {
      return null;
    }
    // Hash path in memory only (never persisted) so each distinct file's size is counted at most once per session.
    const key = createHash('sha256').update(canonicalPath).digest('hex').slice(0, 16);
    files.push({ key, size: info.size });
  }
  return files;
}

function validateSession(value) {
  if (value?.version !== 1 || typeof value.id !== 'string'
      || !Number.isFinite(value.startedAt) || !Number.isFinite(value.updatedAt)
      || !value.operations || typeof value.operations !== 'object'
      || Array.isArray(value.operations) || Object.keys(value.operations).length > 32) {
    throw new Error('Invalid usage session');
  }
  for (const operation of Object.values(value.operations)) {
    for (const key of numericFields) {
      if (['inlineTruncations', 'uniqueFilesMeasured', 'repeatFileReads'].includes(key) && operation?.[key] === undefined) {
        operation[key] = 0;
        continue;
      }
      if (key === 'rawResponseBytes' && operation?.[key] === undefined) {
        operation[key] = Number.isFinite(operation?.responseBytes) ? operation.responseBytes : 0;
        continue;
      }
      if (!Number.isFinite(operation?.[key]) || operation[key] < 0) {
        throw new Error(`Invalid usage field: ${key}`);
      }
    }
  }
  return value;
}

export async function summarizeAntigravityTranscripts(
  geminiRoot = join(homedir(), '.gemini'),
  windowHours = 24,
) {
  const cutoffMs = Date.now() - windowHours * 3600 * 1000;
  const summary = {
    windowHours,
    sessions: 0,
    turns: 0,
    inputTokens: 0,
    cacheReadTokens: 0,
    outputTokens: 0,
    cacheHitPct: null,
    avgTokensPerTurn: null,
    maxPromptTokens: 0,
    cctxCalls: 0,
    cctxContextCalls: 0,
    cctxReadCalls: 0,
    sourceReadFileCalls: 0,
    shellSearchCalls: 0,
    adoptionPct: null,
    truncationCount: 0,
    truncationPct: null,
    hostOffloads: 0,
    grepThenReadSplits: 0,
    multiReadFiles: 0,
    cctxMedianWallMs: null,
    readFileMedianWallMs: null,
    shellMedianWallMs: null,
    cacheMissRebuilds: 0,
    cacheMissRebuildTokens: 0,
    highContextTurns: 0,
    highContextCacheTokens: 0,
    highContextCachePct: null,
    models: {},
  };
  if (!geminiRoot) {
    return summary;
  }
  const transcripts = [];
  for (const product of ['antigravity', 'antigravity-ide', 'antigravity-cli']) {
    const brainDir = join(geminiRoot, product, 'brain');
    let entries;
    try {
      entries = await readdir(brainDir, { withFileTypes: true });
    } catch {
      continue;
    }
    for (const entry of entries) {
      if (!entry.isDirectory() || entry.name === 'tempmediaStorage') continue;
      const filePath = join(brainDir, entry.name, '.system_generated', 'logs', 'transcript.jsonl');
      try {
        const info = await stat(filePath);
        if (info.isFile() && info.mtimeMs >= cutoffMs - 60_000) {
          transcripts.push({ filePath, mtimeMs: info.mtimeMs });
        }
      } catch {
        // Ignore missing transcripts
      }
    }
  }
  transcripts.sort((a, b) => b.mtimeMs - a.mtimeMs);
  const cctxWall = [];
  const readWall = [];
  const shellWall = [];

  for (const { filePath } of transcripts.slice(0, 128)) {
    let raw;
    try {
      raw = await readFile(filePath, 'utf8');
    } catch {
      continue;
    }
    let sessionHadActivity = false;
    let isBrowserSession = false;
    let sessionSourceReadFiles = 0;
    let prevTotalPrompt = 0;
    let prevWasGrep = false;
    const stepTool = new Map();
    const sessionReadCounts = new Map();
    const sessionModels = new Set();

    for (const line of raw.split('\n')) {
      if (!line.trim()) continue;
      let event;
      try {
        event = JSON.parse(line);
      } catch {
        continue;
      }
      const tsMs = event.created_at ? Date.parse(event.created_at) : NaN;
      if (Number.isFinite(tsMs) && tsMs < cutoffMs) continue;
      if (event.type === 'PLANNER_RESPONSE') {
        sessionHadActivity = true;
        summary.turns += 1;
        const inTok = Number(event.input_tokens || 0);
        const cacheTok = Number(event.cache_read_tokens || 0);
        const outTok = Number(event.output_tokens || 0);
        const totalPrompt = inTok + cacheTok;
        summary.inputTokens += inTok;
        summary.cacheReadTokens += cacheTok;
        summary.outputTokens += outTok;
        if (totalPrompt > summary.maxPromptTokens) {
          summary.maxPromptTokens = totalPrompt;
        }
        if (totalPrompt > 100_000) {
          summary.highContextTurns += 1;
          summary.highContextCacheTokens += cacheTok;
        }
        const isCompactionReset = prevTotalPrompt > 60_000 && totalPrompt < prevTotalPrompt * 0.65;
        if (!isCompactionReset && prevTotalPrompt > 30_000 && totalPrompt > 30_000 && inTok > totalPrompt * 0.5) {
          summary.cacheMissRebuilds += 1;
          summary.cacheMissRebuildTokens += inTok;
        }
        prevTotalPrompt = totalPrompt;

        const model = typeof event.model === 'string' && event.model ? event.model : 'unknown';
        const m = summary.models[model] ??= { sessions: 0, turns: 0, inputTokens: 0, cacheReadTokens: 0, outputTokens: 0 };
        if (!sessionModels.has(model)) {
          sessionModels.add(model);
          m.sessions += 1;
        }
        m.turns += 1;
        m.inputTokens += inTok;
        m.cacheReadTokens += cacheTok;
        m.outputTokens += outTok;

        const toolCalls = event.tool_calls || [];
        const names = toolCalls.map((tc) => tc?.name || '');
        if (prevWasGrep && names.some((n) => n.endsWith('code_read'))) {
          summary.grepThenReadSplits += 1;
        }
        prevWasGrep = names.some((n) => n.endsWith('code_grep')) && !names.some((n) => n.endsWith('code_context'));

        const stepIdx = Number(event.step_index || 0);
        for (let i = 0; i < toolCalls.length; i += 1) {
          const tc = toolCalls[i];
          const name = tc?.name || '';
          const args = tc?.args || {};
          stepTool.set(stepIdx + 1 + i, name);
          if (name === 'webview_browser') {
            isBrowserSession = true;
          } else if (name.startsWith('mcp_code-context_') || name.startsWith('code-context-')) {
            summary.cctxCalls += 1;
            if (name.endsWith('code_context')) {
              summary.cctxContextCalls += 1;
            }
            if (name.endsWith('code_read')) {
              summary.cctxReadCalls += 1;
              let ranges = args.ranges;
              if (typeof ranges === 'string') {
                try { ranges = JSON.parse(ranges); } catch { ranges = []; }
              }
              if (Array.isArray(ranges)) {
                for (const r of ranges) {
                  if (r && typeof r.path === 'string') {
                    sessionReadCounts.set(r.path, (sessionReadCounts.get(r.path) || 0) + 1);
                  }
                }
              }
            }
          } else if (name === 'read_file') {
            const p = unquoteArg(args.Path || args.path);
            if (p && !NON_SOURCE_PATH_RE.test(p) && isTextSourcePath(p)) {
              sessionSourceReadFiles += 1;
            }
          } else if (name === 'run_command') {
            const cmd = unquoteArg(args.CommandLine || args.command);
            if (cmd && SHELL_SEARCH_RE.test(cmd) && !NON_SOURCE_PATH_RE.test(cmd)) {
              summary.shellSearchCalls += 1;
            }
          }
        }
      } else if (event.type === 'GENERIC' && typeof event.content === 'string') {
        const toolName = stepTool.get(Number(event.step_index || 0)) || '';
        const wallMs = parseStepWallMs(event.content);
        if (wallMs !== null) {
          if (toolName.startsWith('mcp_code-context_') || toolName.startsWith('code-context-')) {
            cctxWall.push(wallMs);
          } else if (toolName === 'read_file') {
            readWall.push(wallMs);
          } else if (toolName === 'run_command') {
            shellWall.push(wallMs);
          }
        }
        if (event.content.includes('inline budget (<')) {
          summary.truncationCount += 1;
        }
        if ((toolName.startsWith('mcp_code-context_') || toolName.startsWith('code-context-'))
            && HOST_OFFLOAD_RE.test(event.content)) {
          summary.hostOffloads += 1;
        }
      }
    }
    if (sessionHadActivity) {
      summary.sessions += 1;
      if (!isBrowserSession) {
        summary.sourceReadFileCalls += sessionSourceReadFiles;
      }
      for (const count of sessionReadCounts.values()) {
        if (count >= 3) summary.multiReadFiles += 1;
      }
    }
  }

  const totalPrompt = summary.inputTokens + summary.cacheReadTokens;
  if (totalPrompt > 0) {
    summary.cacheHitPct = Math.round((summary.cacheReadTokens / totalPrompt) * 1000) / 10;
  }
  if (summary.turns > 0) {
    summary.avgTokensPerTurn = Math.round((totalPrompt + summary.outputTokens) / summary.turns);
  }
  const sourceTotal = summary.cctxCalls + summary.sourceReadFileCalls + summary.shellSearchCalls;
  if (sourceTotal > 0) {
    summary.adoptionPct = Math.round((summary.cctxCalls / sourceTotal) * 1000) / 10;
  }
  if (summary.cctxCalls > 0) {
    summary.truncationPct = Math.round((summary.truncationCount / summary.cctxCalls) * 1000) / 10;
  }
  if (summary.cacheReadTokens > 0) {
    summary.highContextCachePct = Math.round((summary.highContextCacheTokens / summary.cacheReadTokens) * 1000) / 10;
  }
  summary.cctxMedianWallMs = median(cctxWall);
  summary.readFileMedianWallMs = median(readWall);
  summary.shellMedianWallMs = median(shellWall);
  return summary;
}

export class UsageStore {
  constructor(directory, warn = (message) => console.error(message), options = {}) {
    this.directory = directory;
    this.warn = warn;
    this.transcriptsRoot = options.transcriptsRoot !== undefined
      ? options.transcriptsRoot
      : join(homedir(), '.gemini');
    this.executable = typeof options.executable === 'string' && options.executable
      ? options.executable
      : null;
    this.cctxUsageRunner = typeof options.cctxUsageRunner === 'function'
      ? options.cctxUsageRunner
      : null;
    this.cliCache = new Map();
    const now = Date.now();
    this.session = { version: 1, id: randomUUID(), startedAt: now, updatedAt: now, operations: {} };
    this.filename = `${now}-${this.session.id}.json`;
    this.seenBaselineFiles = new Set();
    this.persisted = false;
    this.error = null;
  }

  async initialize() {
    await mkdir(this.directory, { recursive: true, mode: 0o700 });
  }

  async save() {
    const target = join(this.directory, this.filename);
    await writeFile(`${target}.tmp`, JSON.stringify(this.session), { mode: 0o600 });
    await rename(`${target}.tmp`, target);
    this.persisted = true;
  }

  async record(request, response, totalMs, deliveredBytesOverride = null) {
    const name = toolNames.has(request.params.name) ? request.params.name : 'other';
    const operation = this.session.operations[name] ??= emptyOperation();
    const result = response.result;
    const content = result?.content ?? [];
    const text = content.filter((item) => item.type === 'text').map((item) => item.text).join('\n');
    const failed = Boolean(response.error || result?.isError);
    const cacheMiss = failed && /\bCACHE_MISS\b/.test(text);
    const truncated = !failed && text.includes('inline budget (<');
    const rawBytes = Buffer.byteLength(JSON.stringify(content));
    const bytes = Number.isFinite(deliveredBytesOverride) && deliveredBytesOverride >= 0
      ? deliveredBytesOverride
      : rawBytes;
    operation.calls += 1;
    operation.failures += Number(failed && !cacheMiss);
    operation.cacheMisses += Number(cacheMiss);
    operation.inlineTruncations += Number(truncated);
    operation.rawResponseBytes += rawBytes;
    operation.responseBytes += bytes;
    operation.totalMs += totalMs;
    if (!failed && !cacheMiss && ['code_context', 'code_read'].includes(name)) {
      try {
        const files = await baselineFiles(request, result);
        if (files === null) {
          operation.baselineUnavailable += 1;
        } else {
          // Honest unique-file net baseline: each distinct file's full size is credited at most once
          // per session, while every repeat slice still adds to `baselineResponseBytes`.
          let incrementalBaseline = 0;
          let repeatHits = 0;
          for (const file of files) {
            if (this.seenBaselineFiles.has(file.key)) {
              repeatHits += 1;
            } else {
              this.seenBaselineFiles.add(file.key);
              incrementalBaseline += file.size;
              operation.uniqueFilesMeasured += 1;
            }
          }
          operation.repeatFileReads += repeatHits;
          operation.baselineCalls += 1;
          operation.baselineBytes += incrementalBaseline;
          operation.baselineResponseBytes += bytes;
        }
      } catch (error) {
        operation.baselineUnavailable += 1;
        this.warn(`CCTX_USAGE baseline unavailable (${error.code ?? error.name})`);
      }
    }
    this.session.updatedAt = Date.now();
    await this.save();
  }

  async fetchCliUsage(windowHours) {
    const cached = this.cliCache.get(windowHours);
    if (cached && (Date.now() - cached.at) < CLI_CACHE_TTL_MS) {
      return cached.data;
    }
    let raw = null;
    if (this.cctxUsageRunner) {
      try {
        raw = await this.cctxUsageRunner(windowHours);
      } catch {
        raw = null;
      }
    } else if (
      this.executable
      && this.executable !== process.execPath
      && this.transcriptsRoot === join(homedir(), '.gemini')
    ) {
      try {
        const { stdout } = await execFileAsync(
          this.executable,
          ['usage', '--hours', String(windowHours), '--json'],
          { timeout: 4000, maxBuffer: 4 * 1024 * 1024, windowsHide: true },
        );
        raw = JSON.parse(stdout);
      } catch {
        raw = null;
      }
    }
    if (raw && typeof raw === 'object') {
      this.cliCache.set(windowHours, { at: Date.now(), data: raw });
    }
    return raw;
  }

  async report(scope = 'current', windowHours = 24) {
    if (this.error) {
      throw new Error(`Usage collection failed: ${this.error.message}`);
    }
    let sessions = [this.session];
    const warnings = [];
    if (scope === 'all') {
      const files = (await readdir(this.directory)).filter((name) => /^\d+-[\da-f-]+\.json$/.test(name)).sort();
      if (files.length > 512) {
        warnings.push('Only the latest 512 recorded sessions are included.');
      }
      sessions = [];
      for (const name of files.slice(-512)) {
        try {
          const parsed = validateSession(JSON.parse(await readFile(join(this.directory, name), 'utf8')));
          if (Object.keys(parsed.operations).length > 0) {
            sessions.push(parsed);
          }
        } catch (error) {
          warnings.push(`A recorded session could not be loaded (${error.code ?? error.name}).`);
        }
      }
      if (!this.persisted && Object.keys(this.session.operations).length === 0 && sessions.length === 0) {
        sessions.push(this.session);
      }
    }
    const operations = Object.create(null);
    for (const session of sessions) {
      for (const [name, values] of Object.entries(session.operations)) {
        const total = operations[name] ??= emptyOperation();
        for (const key of numericFields) {
          total[key] += values[key] ?? 0;
        }
      }
    }
    const totals = emptyOperation();
    for (const operation of Object.values(operations)) {
      for (const key of numericFields) {
        totals[key] += operation[key];
      }
    }
    const [antigravity, cliUsage] = await Promise.all([
      summarizeAntigravityTranscripts(this.transcriptsRoot, windowHours),
      this.fetchCliUsage(windowHours),
    ]);
    const savings = buildSavingsFromCli(cliUsage, windowHours)
      ?? buildFallbackSavings(antigravity, totals, windowHours);
    const wireSavedBytes = Math.max(0, totals.rawResponseBytes - totals.responseBytes);
    const wireCompactionPct = totals.rawResponseBytes > 0
      ? Math.round((wireSavedBytes / totals.rawResponseBytes) * 1000) / 10
      : 0;
    return {
      scope, sessions: sessions.length, updatedAt: Date.now(), totals, operations, warnings,
      estimatedTokensAvoided: totals.baselineCalls
        ? Math.trunc((totals.baselineBytes - totals.baselineResponseBytes) / 4) : null,
      wireTokensSaved: Math.trunc(wireSavedBytes / 4),
      wireCompactionPct,
      providerInputTokens: antigravity.turns > 0 ? antigravity.inputTokens : null,
      providerOutputTokens: antigravity.turns > 0 ? antigravity.outputTokens : null,
      providerCacheReadTokens: antigravity.turns > 0 ? antigravity.cacheReadTokens : null,
      billedSavings: null,
      savings,
      antigravity,
    };
  }
}

export async function createDashboard(store, flush = async () => {}) {
  const template = await readFile(new URL('../dashboard.html', import.meta.url), 'utf8');
  const prefix = `/${randomUUID()}/`;
  let origin;
  const server = createServer(async (request, response) => {
    const headers = {
      'Cache-Control': 'no-store', 'X-Content-Type-Options': 'nosniff',
      'Referrer-Policy': 'no-referrer',
    };
    const reply = (status, type, body, extra = {}) => {
      response.writeHead(status, { ...headers, 'Content-Type': type, ...extra });
      response.end(body);
    };
    if (request.headers.host !== new URL(origin).host
        || (request.headers.origin && request.headers.origin !== origin)) {
      return reply(403, 'text/plain', 'Forbidden');
    }
    if (request.method !== 'GET') {
      return reply(405, 'text/plain', 'Read-only dashboard', { Allow: 'GET' });
    }
    const url = new URL(request.url, origin);
    try {
      if (url.pathname === prefix) {
        const nonce = randomUUID();
        return reply(200, 'text/html; charset=utf-8', template.replaceAll('__NONCE__', nonce), {
          'Content-Security-Policy': `default-src 'none'; script-src 'nonce-${nonce}'; style-src 'nonce-${nonce}'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'`,
        });
      }
      if (url.pathname === `${prefix}api/usage`) {
        const scope = url.searchParams.get('scope') ?? 'current';
        if (!['current', 'all'].includes(scope)) {
          return reply(400, 'application/json', JSON.stringify({ error: 'Invalid usage scope' }));
        }
        const rawWindow = url.searchParams.get('window');
        const windowHours = rawWindow === null ? 24 : Number(rawWindow);
        if (!VALID_WINDOWS.has(windowHours)) {
          return reply(400, 'application/json', JSON.stringify({ error: 'Invalid transcript window (use 1, 6, 8, or 24)' }));
        }
        await flush();
        return reply(200, 'application/json', JSON.stringify(await store.report(scope, windowHours)));
      }
      reply(404, 'text/plain', 'Not found');
    } catch (error) {
      store.warn(`CCTX_USAGE dashboard error: ${error.message}`);
      reply(500, 'application/json', JSON.stringify({ error: error.message }));
    }
  });
  server.headersTimeout = 5000;
  server.requestTimeout = 5000;
  server.maxHeadersCount = 32;
  await new Promise((resolveListen, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolveListen);
  });
  origin = `http://127.0.0.1:${server.address().port}`;
  return {
    url: `${origin}${prefix}`,
    close: () => new Promise((resolveClose, reject) => {
      server.close((error) => error ? reject(error) : resolveClose());
      server.closeAllConnections();
    }),
  };
}
