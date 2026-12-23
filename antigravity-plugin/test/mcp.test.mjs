import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import test from 'node:test';

const bridge = new URL('../scripts/mcp.mjs', import.meta.url).href;
const pluginRoot = fileURLToPath(new URL('../', import.meta.url));
const config = JSON.parse(await readFile(new URL('../mcp_config.json', import.meta.url), 'utf8')).mcpServers.cctx;
const harness = `import {runBridge} from ${JSON.stringify(bridge)};
runBridge({executable: process.execPath, backendArgs: [process.argv[1]], directory: process.argv[2], transcriptsRoot: null})
.catch(error => { console.error(error.message); process.exitCode = 1; });`;
const fakeBackend = `
const {createInterface} = require('node:readline');
(async () => {
for await (const line of createInterface({input: process.stdin})) {
  const request = JSON.parse(line);
  if (request.id === undefined) continue;
  let result;
  if (request.method === 'initialize') result = {serverInfo: {name: 'code-context', profile: process.env.CCTX_CLIENT_PROFILE || ''}, capabilities: {tools: {}}};
  else if (request.method === 'tools/list') result = {tools: [
    {name: 'code_read'}, {name: 'code_grep'}
  ]};
  else if (request.params.name === 'code_read') result = {isError: false, content: [{
    type: 'text', text: JSON.stringify([{path: 'sample.rs', lines: ['pub fn example() {}']}])
  }]};
  else result = {isError: true, content: [{type: 'text', text: 'CACHE_MISS: queued'}]};
  console.log(JSON.stringify({jsonrpc: '2.0', id: request.id, result}));
}
})();`;

async function setup(t) {
  const root = await mkdtemp(join(tmpdir(), 'cctx-mcp-test-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  const backend = join(root, 'fake.cjs');
  await writeFile(backend, fakeBackend);
  await writeFile(join(root, 'shared-mcp'), fakeBackend);
  await writeFile(join(root, 'sample.rs'), 'pub fn example() {}\n'.repeat(1000));
  return { root, backend, directory: join(root, 'data') };
}

function start(t, { backend, directory, root, configured = false }) {
  const command = configured ? config.command : process.execPath;
  const args = configured
    ? config.args.map((arg) => arg.replaceAll('${PLUGIN_ROOT}', pluginRoot))
    : ['--input-type=module', '-e', harness, backend, directory];
  const child = spawn(command, args, {
    stdio: ['pipe', 'pipe', 'pipe'],
    cwd: root,
    env: { ...process.env, ...(config.env || {}), CCTX_BINARY: process.execPath, PLUGIN_DATA: directory },
  });
  t.after(() => child.kill());
  let errors = '';
  child.stderr.setEncoding('utf8').on('data', (text) => { errors += text; });
  const received = new Map();
  const waiting = new Map();
  const exited = once(child, 'close');
  createInterface({ input: child.stdout }).on('line', (line) => {
    const response = JSON.parse(line);
    received.set(response.id, response);
    waiting.get(response.id)?.(response);
    waiting.delete(response.id);
  });
  return {
    child,
    send(message, newline = true) {
      child.stdin.write(JSON.stringify(message) + (newline ? '\n' : ''));
      return new Promise((resolveResp) => {
        if (received.has(message.id)) resolveResp(received.get(message.id));
        else waiting.set(message.id, resolveResp);
      });
    },
    async close() {
      child.stdin.end();
      const [code] = await exited;
      assert.equal(code, 0, errors);
    },
    exited,
    errors: () => errors,
  };
}

test('stdio adapter passes Antigravity profile, preserves RPC IDs, records calls and exposes live dashboard', { timeout: 15000 }, async (t) => {
  const fixture = { ...await setup(t), configured: true };
  const client = start(t, fixture);
  const initialized = await client.send({ jsonrpc: '2.0', id: 1, method: 'initialize', params: {} });
  assert.equal(initialized.result.serverInfo.name, 'code-context');
  assert.equal(initialized.result.serverInfo.profile, 'antigravity');
  const listed = await client.send({ jsonrpc: '2.0', id: '1', method: 'tools/list' });
  assert.deepEqual(listed.result.tools.map((tool) => tool.name), ['code_read', 'code_grep', 'code_usage_dashboard']);
  const read = await client.send({ jsonrpc: '2.0', id: 2, method: 'tools/call',
    params: { name: 'code_read', arguments: { root: fixture.root } } });
  assert.equal(read.result.isError, false);
  assert.match(read.result.content[0].text, /^=== sample\.rs:1-1 ===\npub fn example\(\) \{\}$/);
  await client.send({ jsonrpc: '2.0', id: 3, method: 'tools/call',
    params: { name: 'code_grep', arguments: { root: fixture.root } } });
  const dashboard = await client.send({ jsonrpc: '2.0', id: 4, method: 'tools/call',
    params: { name: 'code_usage_dashboard' } });
  const { url, usage } = dashboard.result.structuredContent;
  assert.equal(usage.totals.calls, 2);
  assert.equal(usage.totals.baselineCalls, 1);
  assert.equal(usage.totals.cacheMisses, 1);
  assert.ok(usage.totals.rawResponseBytes > usage.totals.responseBytes);
  assert.ok(usage.estimatedTokensAvoided > 0);
  assert.match(dashboard.result.content[0].text, /Open Code Context usage:/);
  const live = await (await fetch(new URL('api/usage', url))).json();
  assert.equal(live.totals.calls, 2);
  const invalid = await client.send({ jsonrpc: '2.0', id: 5, method: 'tools/call',
    params: { name: 'code_usage_dashboard', arguments: { root: fixture.root } } });
  assert.ok(invalid.error);
  await client.close();
  await assert.rejects(fetch(url));
  const restarted = start(t, fixture);
  const second = await restarted.send({ jsonrpc: '2.0', id: 6, method: 'tools/call',
    params: { name: 'code_usage_dashboard', arguments: {} } });
  // Default dashboard report aggregates persisted sessions (`all`) so history survives reconnects.
  assert.equal(second.result.structuredContent.usage.totals.calls, 2);
  const current = await (await fetch(new URL('api/usage?scope=current', second.result.structuredContent.url))).json();
  assert.equal(current.totals.calls, 0);
  await restarted.close();
});

test('flushes an unterminated final request at EOF and fails explicitly for an unavailable backend', { timeout: 15000 }, async (t) => {
  const fixture = await setup(t);
  const client = start(t, fixture);
  const result = client.send({ jsonrpc: '2.0', id: 1, method: 'tools/list' }, false);
  await client.close();
  assert.equal((await result).result.tools.at(-1).name, 'code_usage_dashboard');
  const broken = start(t, { ...fixture, backend: join(fixture.root, 'does-not-exist.mjs') });
  broken.child.stdin.end();
  const [code] = await broken.exited;
  assert.notEqual(code, 0);
  assert.match(broken.errors(), /MODULE_NOT_FOUND|Cannot find module|backend exited/);
});
