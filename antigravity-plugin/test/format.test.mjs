import assert from 'node:assert/strict';
import test from 'node:test';
import { compactToolResult } from '../scripts/format.mjs';

test('compacts code_read JSON into verbatim plain text and strips CCTX_TRACE text footer', () => {
  const raw = {
    isError: false,
    content: [
      {
        type: 'text',
        text: JSON.stringify([
          {
            path: 'src/lib.rs',
            start: 10,
            end: 12,
            sha256: 'deadbeef1234',
            lines: ['pub fn hello() {', '    println!("world");', '}'],
            notice: 'EOF: total_lines=12 (no lines beyond 12)',
          },
        ]),
      },
      { type: 'text', text: 'CCTX_TRACE {"operation":"code_read","success":true,"total_ms":0.42}' },
    ],
  };
  const out = compactToolResult('code_read', raw);
  assert.equal(out.changed, true);
  assert.equal(out.content.length, 1);
  assert.equal(
    out.content[0].text,
    '=== src/lib.rs:10-12 ===\npub fn hello() {\n    println!("world");\n}',
  );
  assert.ok(!out.content[0].text.includes('CCTX_TRACE'));
  assert.ok(!out.content[0].text.includes('deadbeef1234'));
});

test('groups code_grep matches by file and preserves truncation notice', () => {
  const raw = {
    isError: false,
    content: [{
      type: 'text',
      text: JSON.stringify({
        matches: [
          { path: 'src/a.rs', line: 5, text: 'fn alpha() {}' },
          { path: 'src/a.rs', line: 12, text: 'fn alpha2() {}' },
          { path: 'src/b.rs', line: 3, text: 'alpha();' },
        ],
        total_matches: 10,
        truncated: true,
        freshness: { basis: 'watcher_snapshot', notice: 'ok' },
      }),
    }],
  };
  const out = compactToolResult('code_grep', raw);
  assert.equal(out.changed, true);
  assert.equal(
    out.content[0].text,
    '=== src/a.rs ===\n5: fn alpha() {}\n12: fn alpha2() {}\n=== src/b.rs ===\n3: alpha();\n... (10 total, truncated)',
  );
});

test('compacts code_files with common-directory grouping and preserves code_context next_ranges', () => {
  const filesOut = compactToolResult('code_files', {
    isError: false,
    content: [{
      type: 'text',
      text: JSON.stringify({
        paths: [
          'Cargo.toml',
          'src/probe/mod.rs',
          'src/probe/log_probe.rs',
          'src/solo/only.rs',
          'docs/a,b.md',
          'docs/c.md',
        ],
        total_matches: 6,
        truncated: false,
      }),
    }],
  });
  assert.equal(filesOut.changed, true);
  assert.equal(
    filesOut.content[0].text,
    'Cargo.toml\nsrc/probe/: mod.rs, log_probe.rs\nsrc/solo/only.rs\ndocs/a,b.md\ndocs/c.md',
  );

  const ctxOut = compactToolResult('code_context', {
    isError: false,
    content: [{
      type: 'text',
      text: JSON.stringify({
        inline_notice: 'inline budget (<20KiB): tail omitted',
        search: { matches: [{ path: 'src/a.rs', line: 1 }, { path: 'src/c.rs', line: 42 }] },
        snippets: [{ path: 'src/a.rs', start: 1, end: 2, lines: ['a', 'b'] }],
        next_ranges: [{ path: 'src/b.rs', start: 10, end: 40 }],
      }),
    }],
  });
  assert.equal(ctxOut.changed, true);
  assert.match(ctxOut.content[0].text, /^! inline budget/);
  assert.match(ctxOut.content[0].text, /other_matches: src\/c\.rs:42/);
  assert.match(ctxOut.content[0].text, /next_ranges: src\/b\.rs:10-40$/);
});

test('passes errors and non-source tools through untouched', () => {
  const errRes = { isError: true, content: [{ type: 'text', text: 'CACHE_MISS' }] };
  assert.equal(compactToolResult('code_read', errRes).changed, false);
  const statusRes = { isError: false, content: [{ type: 'text', text: '{"ready":true}' }] };
  assert.equal(compactToolResult('code_status', statusRes).changed, false);
});

test('caps oversized multi-range code_read below 9.6 KiB and lists omitted ranges', () => {
  const bigLines = Array.from({ length: 120 }, (_, i) => `const line_${i} = ${JSON.stringify('x'.repeat(80))};`);
  const res = compactToolResult('code_read', {
    isError: false,
    content: [{
      type: 'text',
      text: JSON.stringify([
        { path: 'src/a.js', start: 1, end: 120, lines: bigLines },
        { path: 'src/b.js', start: 1, end: 50, lines: ['export const b = 1;'] },
      ]),
    }],
  });
  assert.equal(res.changed, true);
  const text = res.content[0].text;
  assert.ok(Buffer.byteLength(text, 'utf8') <= 9_600);
  assert.match(text, /omitted \[src\/b\.js:1-50\]/);
  assert.match(text, /next_ranges: src\/a\.js:\d+-120, src\/b\.js:1-50/);
});

test('wire cap preserves exact continuation line, other_matches, and upstream next_ranges on code_context', () => {
  const bigLines = Array.from({ length: 130 }, (_, i) => `const row_${i} = ${JSON.stringify('y'.repeat(80))};`);
  const res = compactToolResult('code_context', {
    isError: false,
    content: [{
      type: 'text',
      text: JSON.stringify({
        search: { matches: [{ path: 'src/a.js', line: 10 }, { path: 'src/c.js', line: 99 }] },
        snippets: [{ path: 'src/a.js', start: 10, end: 139, lines: bigLines }],
        next_ranges: [{ path: 'src/d.js', start: 1, end: 40 }],
      }),
    }],
  });
  assert.equal(res.changed, true);
  const text = res.content[0].text;
  assert.ok(Buffer.byteLength(text, 'utf8') <= 9_600);
  assert.match(text, /other_matches: src\/c\.js:99/);
  const match = text.match(/next_ranges: src\/a\.js:(\d+)-139, src\/d\.js:1-40/);
  assert.ok(match, `expected exact next_ranges in:\n${text.slice(-300)}`);
  const resumeLine = Number(match[1]);
  assert.ok(resumeLine > 10 && resumeLine <= 139, `unexpected resumeLine=${resumeLine}`);
  // Confirm zero overlap: line right before resumeLine must be present, resumeLine itself must not.
  assert.ok(text.includes(`const row_${resumeLine - 10 - 1} =`));
  assert.ok(!text.includes(`const row_${resumeLine - 10} =`));
});
