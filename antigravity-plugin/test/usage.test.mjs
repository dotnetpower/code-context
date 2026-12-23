import assert from 'node:assert/strict';
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from 'node:fs/promises';
import { get } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { UsageStore, createDashboard, summarizeAntigravityTranscripts } from '../scripts/usage.mjs';

async function setup(t, options = { transcriptsRoot: null }) {
  const root = await mkdtemp(join(tmpdir(), 'cctx-usage-test-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  const store = new UsageStore(join(root, 'metrics'), () => {}, options);
  await store.initialize();
  return { root, store };
}

function request(root, name = 'code_read') {
  return { params: { name, arguments: { root, pattern: 'PRIVATE_QUERY' } } };
}

function response(path, lines = ['CACHE_MISS can appear in normal source']) {
  return { result: { isError: false, content: [{ type: 'text', text: JSON.stringify([
    { path, start: 1, end: 1, lines },
  ]) }] } };
}

test('measures a whole-file baseline without storing source or queries, and persists lazily', async (t) => {
  const { root, store } = await setup(t);
  assert.deepEqual(await readdir(store.directory), []);
  const source = 'private source text\n'.repeat(1000);
  await writeFile(join(root, 'sample.rs'), source);
  await store.record(request(root), response('sample.rs'), 12);
  const report = await store.report();
  assert.equal(report.totals.calls, 1);
  assert.equal(report.totals.cacheMisses, 0);
  assert.equal(report.totals.inlineTruncations, 0);
  assert.equal(report.totals.baselineBytes, Buffer.byteLength(source));
  assert.equal(report.totals.baselineCalls, 1);
  assert.equal(report.estimatedTokensAvoided,
    Math.trunc((Buffer.byteLength(source) - report.totals.responseBytes) / 4));
  assert.equal(report.providerInputTokens, null);
  assert.equal(report.providerOutputTokens, null);
  assert.equal(report.billedSavings, null);
  const persisted = await readFile(join(store.directory, store.filename), 'utf8');
  for (const secret of [root, 'sample.rs', source, 'PRIVATE_QUERY', 'CACHE_MISS can appear']) {
    assert.ok(!persisted.includes(secret), secret);
  }
  // Unique-file net baseline: reading the SAME file a second time does NOT double-count baselineBytes.
  await store.record(request(root), response('sample.rs'), 10);
  const afterRepeat = await store.report();
  assert.equal(afterRepeat.totals.baselineCalls, 2);
  assert.equal(afterRepeat.totals.baselineBytes, Buffer.byteLength(source));
  assert.equal(afterRepeat.totals.uniqueFilesMeasured, 1);
  assert.equal(afterRepeat.totals.repeatFileReads, 1);
  assert.ok(afterRepeat.estimatedTokensAvoided < report.estimatedTokensAvoided);
});

test('preserves negative deltas, tracks truncations, and filters empty sessions in history', async (t) => {
  const { root, store } = await setup(t);
  await writeFile(join(root, 'tiny.rs'), 'x');
  await store.record(request(root), response('tiny.rs'), 1);
  await store.record(request(root, 'code_read'), {
    result: {
      isError: false,
      content: [{
        type: 'text',
        text: JSON.stringify({
          inline_notice: 'inline budget (<20KiB): tail omitted; narrow paths/glob/limit or use next_ranges.',
          snippets: [{ path: 'tiny.rs', start: 1, end: 1, lines: ['x'] }],
        }),
      }],
    },
  }, 2);
  await store.record(request(root, 'code_context'), {
    result: { isError: true, content: [{ type: 'text', text: 'CACHE_MISS: queued' }] },
  }, 2);
  await store.record(request(root, 'code_grep'), {
    result: { isError: true, content: [{ type: 'text', text: 'Denied' }] },
  }, 3);
  await store.record(request(root, '__proto__'), {
    error: { code: -32601, message: 'Unknown method' },
  }, 4);
  const report = await store.report();
  assert.ok(report.estimatedTokensAvoided < 0);
  assert.equal(report.totals.calls, 5);
  assert.equal(report.totals.inlineTruncations, 1);
  assert.equal(report.totals.failures, 2);
  assert.equal(report.totals.cacheMisses, 1);
  assert.equal(report.totals.baselineCalls, 2);
  assert.equal(report.operations.other.calls, 1);
  // Write a legacy empty 0-call session file and verify it is excluded from active session count.
  await writeFile(join(store.directory, '1-00000000-0000-0000-0000-000000000000.json'), JSON.stringify({
    version: 1, id: 'empty', startedAt: 1, updatedAt: 1, operations: {},
  }));
  const fresh = new UsageStore(store.directory, () => {}, { transcriptsRoot: null });
  await fresh.initialize();
  assert.equal((await fresh.report()).estimatedTokensAvoided, null);
  const all = await fresh.report('all');
  assert.equal(all.sessions, 1);
  assert.equal(all.estimatedTokensAvoided, report.estimatedTokensAvoided);
  assert.equal(all.totals.calls, 5);
});

test('does not measure escaped paths, unsupported files or empty results', async (t) => {
  const { root, store } = await setup(t);
  await writeFile(join(root, 'binary.docx'), 'not text');
  for (const path of ['../outside.rs', 'binary.docx']) {
    await store.record(request(root), response(path), 1);
  }
  await store.record(request(root), { result: {
    isError: false, content: [{ type: 'text', text: '[]' }],
  } }, 1);
  const report = await store.report();
  assert.equal(report.estimatedTokensAvoided, null);
  assert.equal(report.totals.baselineUnavailable, 3);
});

test('summarizes local Antigravity transcripts for real tokens, cache hit, and adoption', async (t) => {
  const root = await mkdtemp(join(tmpdir(), 'cctx-agy-transcript-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  const logDir = join(root, 'antigravity', 'brain', 'conv-1', '.system_generated', 'logs');
  await mkdir(logDir, { recursive: true });
  const nowIso = new Date().toISOString();
  const lines = [
    JSON.stringify({
      step_index: 1,
      type: 'PLANNER_RESPONSE',
      created_at: nowIso,
      model: 'gemini-4-neon-high',
      input_tokens: 10000,
      cache_read_tokens: 40000,
      output_tokens: 500,
      tool_calls: [
        { name: 'mcp_code-context_cctx_code_grep', args: { root: '"/proj"' } },
        { name: 'mcp_code-context_cctx_code_read', args: { root: '"/proj"', ranges: '[{"path":"src/app.rs","start":1,"end":50}]' } },
        { name: 'read_file', args: { Path: '"/proj/src/app.rs"' } },
        { name: 'read_file', args: { Path: '"/home/u/.gemini/antigravity/brain/x/shot.png"' } },
        { name: 'run_command', args: { CommandLine: '"grep -rn foo src/"' } },
      ],
    }),
    JSON.stringify({
      step_index: 2,
      type: 'GENERIC',
      created_at: nowIso,
      content: 'Created At: 2026-12-22T01:00:00+09:00\nCompleted At: 2026-12-22T01:00:01+09:00\n{"inline_notice":"inline budget (<10KiB): tail omitted"}',
    }),
    JSON.stringify({
      step_index: 3,
      type: 'GENERIC',
      created_at: nowIso,
      content: 'Created At: 2026-12-22T01:00:00+09:00\nCompleted At: 2026-12-22T01:00:02+09:00\nThe tool\'s output was truncated due to being too long.',
    }),
    JSON.stringify({
      step_index: 7,
      type: 'PLANNER_RESPONSE',
      created_at: nowIso,
      model: 'gemini-4-neon-high',
      input_tokens: 120000,
      cache_read_tokens: 0,
      output_tokens: 200,
      tool_calls: [
        { name: 'mcp_code-context_cctx_code_read', args: { root: '"/proj"', ranges: '[{"path":"src/app.rs","start":51,"end":100}]' } },
        { name: 'mcp_code-context_cctx_code_read', args: { root: '"/proj"', ranges: '[{"path":"src/app.rs","start":101,"end":150}]' } },
      ],
    }),
  ];
  await writeFile(join(logDir, 'transcript.jsonl'), `${lines.join('\n')}\n`);
  const agy = await summarizeAntigravityTranscripts(root, 24);
  assert.equal(agy.sessions, 1);
  assert.equal(agy.turns, 2);
  assert.equal(agy.inputTokens, 130000);
  assert.equal(agy.cacheReadTokens, 40000);
  assert.equal(agy.outputTokens, 700);
  assert.equal(agy.cacheHitPct, 23.5);
  assert.equal(agy.cacheMissRebuilds, 1);
  assert.equal(agy.cacheMissRebuildTokens, 120000);
  assert.equal(agy.highContextTurns, 1);
  assert.equal(agy.cctxCalls, 4);
  assert.equal(agy.sourceReadFileCalls, 1);
  assert.equal(agy.shellSearchCalls, 1);
  assert.equal(agy.adoptionPct, 66.7);
  assert.equal(agy.truncationCount, 1);
  assert.equal(agy.truncationPct, 25);
  assert.equal(agy.hostOffloads, 1);
  assert.equal(agy.grepThenReadSplits, 1);
  assert.equal(agy.multiReadFiles, 1);
  assert.equal(agy.cctxMedianWallMs, 2000);
  assert.equal(agy.maxPromptTokens, 120000);
});

test('dashboard serves live metrics, rejects foreign origins and surfaces corrupt history and collector failures', async (t) => {
  const { root, store } = await setup(t);
  const dashboard = await createDashboard(store);
  t.after(() => dashboard.close());
  const html = await fetch(dashboard.url);
  assert.match(html.headers.get('content-security-policy'), /default-src 'none'/);
  assert.ok(!(await html.text()).includes('__NONCE__'));
  const endpoint = new URL('api/usage', dashboard.url);
  let report = await (await fetch(endpoint)).json();
  assert.equal(report.totals.calls, 0);
  assert.equal(report.estimatedTokensAvoided, null);
  await store.record(request(root, 'code_files'), { result: {
    isError: false, content: [{ type: 'text', text: '{"paths":[]}' }],
  } }, 8);
  report = await (await fetch(endpoint)).json();
  assert.equal(report.totals.calls, 1);
  assert.equal((await fetch(endpoint, { headers: { Origin: 'https://other.invalid' } })).status, 403);
  const foreignHostStatus = await new Promise((resolveStatus, reject) => {
    get(endpoint, { headers: { Host: 'other.invalid' } }, (res) => {
      res.resume();
      resolveStatus(res.statusCode);
    }).on('error', reject);
  });
  assert.equal(foreignHostStatus, 403);
  assert.equal((await fetch(endpoint, { method: 'POST' })).status, 405);
  assert.equal((await fetch(new URL('/api/usage', endpoint))).status, 404);
  assert.equal((await fetch(`${endpoint}?scope=invalid`)).status, 400);
  assert.equal((await fetch(`${endpoint}?scope=all&window=99`)).status, 400);
  const win1 = await (await fetch(`${endpoint}?scope=all&window=1`)).json();
  assert.equal(win1.antigravity.windowHours, 1);
  const win8 = await (await fetch(`${endpoint}?scope=all&window=8`)).json();
  assert.equal(win8.antigravity.windowHours, 8);
  assert.equal(win8.savings.windowHours, 8);
  await writeFile(join(store.directory, '1-deadbeef.json'), '{broken');
  const history = await (await fetch(`${endpoint}?scope=all`)).json();
  assert.equal(history.warnings.length, 1);
  assert.equal(history.totals.calls, 1);
  store.error = new Error('disk full');
  const failure = await fetch(endpoint);
  assert.equal(failure.status, 500);
  assert.match((await failure.json()).error, /disk full/);
});

test('usage store maps cctx usage CLI cost & time savings and excludes browser subagents from adoption', async (t) => {
  const root = await mkdtemp(join(tmpdir(), 'cctx-savings-test-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  const browserLogDir = join(root, 'antigravity', 'brain', 'conv-browser', '.system_generated', 'logs');
  await mkdir(browserLogDir, { recursive: true });
  const nowIso = new Date().toISOString();
  await writeFile(join(browserLogDir, 'transcript.jsonl'), `${JSON.stringify({
    step_index: 1,
    type: 'PLANNER_RESPONSE',
    created_at: nowIso,
    model: 'gemini-4-hydrogen-tiered-high',
    input_tokens: 1000,
    cache_read_tokens: 9000,
    output_tokens: 100,
    tool_calls: [
      { name: 'webview_browser', args: { action: '"open"' } },
      { name: 'read_file', args: { Path: '"/home/u/proj/notes.md"' } },
    ],
  })}\n`);
  const agy = await summarizeAntigravityTranscripts(root, 8);
  assert.equal(agy.sessions, 1);
  assert.equal(agy.sourceReadFileCalls, 0);

  const store = new UsageStore(join(root, 'usage-data'), () => {}, {
    transcriptsRoot: root,
    cctxUsageRunner: async () => ({
      token_summary: {
        used_aic: 16180.0,
        used_usd_0001: 16.18,
        saved_aic: 9730.0,
        saved_usd_0001: 9.73,
        cost_savings_percent: 37.6,
        direct_tokens_saved: 2_320_000,
        compounded_history_tokens_saved: 93_110_000,
        effective_cache_reread_multiplier: 40.1,
        estimated_turn_tokens_saved: 201_770_000,
        bpe_formula_tokens_saved: 3_030_000,
        estimated_total_tokens_saved: 300_230_000,
        turn_compression_calls: 1292,
        effective_avoided_turns: 940.1,
        estimated_time_saved_secs: 4740.0,
        avoided_turn_time_saved_secs: 4080.0,
        prefill_time_saved_secs: 492.0,
        lookup_io_time_saved_secs: 168.0,
        cctx_warm_cache_hit_percent: 99.9,
        cctx_selection_percent: 82.4,
        cctx_lookup_calls: 1600,
        builtin_source_calls: 320,
        shell_lookup_bypass_calls: 22,
        excluded_pre_edit_views: 49,
        hook_blocked_fallbacks: 118,
      },
      insights: {
        advisories: [
          { code: 'long_session', message: 'Compact long sessions near 150 turns.' },
          { code: 'model_efficiency', message: 'Filtered out from advisory list.' },
        ],
      },
      model_usage: [
        {
          display_name: 'gemini-4-neon-high',
          sessions: 26,
          turns: 2617,
          lookup_calls: 1942,
          cctx_calls: 1600,
          prompt_cache_hit_percent: 96.8,
          cctx_adoption_percent: 83.2,
          used_usd_0001: 15.09,
          saved_usd_0001: 9.59,
          saved_secs: 4680.0,
          median_turn_ms: 4200,
        },
        {
          display_name: 'gemini-4-hydrogen-tiered-high',
          sessions: 13,
          turns: 341,
          lookup_calls: 0,
          cctx_calls: 0,
          prompt_cache_hit_percent: 88.5,
          cctx_adoption_percent: null,
          used_usd_0001: 0.96,
          saved_usd_0001: 0.01,
          saved_secs: 1.7,
          median_turn_ms: null,
        },
      ],
    }),
  });
  await store.initialize();
  const report = await store.report('all', 8);
  assert.equal(report.savings.source, 'cctx_cli');
  assert.equal(report.savings.savedUsd, 9.73);
  assert.equal(report.savings.usedUsd, 16.18);
  assert.equal(report.savings.withoutCctxUsd, 25.91);
  assert.equal(report.savings.savingsPct, 37.6);
  assert.equal(report.savings.timeSavedSecs, 4740);
  assert.equal(report.savings.turnTimeSavedSecs, 4080);
  assert.equal(report.savings.prefillTimeSavedSecs, 492);
  assert.equal(report.savings.ioTimeSavedSecs, 168);
  assert.equal(report.savings.adoptionPct, 82.4);
  assert.equal(report.savings.cctxCalls, 1600);
  assert.equal(report.savings.builtinSourceCalls, 320);
  assert.equal(report.savings.shellSourceCalls, 22);
  assert.equal(report.savings.excludedPreEditCalls, 49);
  assert.equal(report.savings.hookBlockedFallbacks, 118);
  assert.equal(report.savings.advisories.length, 1);
  assert.equal(report.savings.advisories[0].code, 'long_session');
  assert.equal(report.savings.models.length, 2);
  assert.equal(report.savings.models[0].savedUsd, 9.59);
  assert.equal(report.savings.models[0].timeSavedSecs, 4680);
  assert.equal(report.savings.models[1].adoptionPct, null);
  assert.equal(report.savings.models[1].medianTurnMs, null);
});
