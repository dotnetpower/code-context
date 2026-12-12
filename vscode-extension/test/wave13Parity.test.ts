import assert from 'node:assert/strict';
import test from 'node:test';

import { buildReadArguments } from '../src/rootResolver.js';
import { UsageSummary } from '../src/usage.js';

void test('buildReadArguments forwards trimmed symbol, outline, and compress flags cleanly', () => {
  const symRead = buildReadArguments({
    path: 'src/watched.rs',
    start: 1,
    end: 1,
    symbol: '  query_cache_totals  ',
    outline: false,
    compress: true,
  });
  assert.equal(symRead.symbol, 'query_cache_totals');
  assert.equal(symRead.compress, true);
  assert.equal(symRead.outline, undefined);

  const blankSym = buildReadArguments({
    path: 'src/watched.rs',
    start: 1,
    end: 10,
    symbol: '   ',
    outline: true,
  });
  assert.equal(blankSym.symbol, undefined);
  assert.equal(blankSym.outline, true);
});

void test('UsageTracker aggregates daemon_admission.query_cache_totals into hover tooltip QC metric', async () => {
  const usage = new UsageSummary();
  usage.setBackendQuery(() =>
    Promise.resolve({
      hours: 24,
      sessions: 4,
      daemon: {
        ready: true,
        index_state: 'ready',
        cache: { state: 'ready', hits: 100, misses: 1 },
        daemon_admission: {
          loaded_roots: 3,
          estimated_bytes: 20 * 1024 * 1024,
          query_cache_totals: { hits: 75, misses: 25, partial_retains: 9 },
        },
        registry_admission: { registered_roots: 6 },
      },
      token_summary: {
        total_turns: 40,
        input_tokens: 1_000_000,
        cache_read_tokens: 950_000,
        output_tokens: 5_000,
        used_aic: 20.0,
        saved_aic: 15.0,
        estimated_total_tokens_saved: 500_000,
        cctx_selection_percent: 98.0,
        cctx_warm_cache_hit_percent: 99.5,
        cost_savings_percent: 42.9,
      },
      model_usage: [],
      insights: { tools: {}, workspaces: {}, advisories: [] },
    }),
  );
  await usage.refreshSessionTelemetryAsync(undefined, 1_700_000_005_000, true);
  const md = usage.markdownTooltip();
  assert.match(md, /QC `75\.0%`/);
});
