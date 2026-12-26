import assert from 'node:assert/strict';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { evaluatePreInvocation, evaluatePreToolUse, warmWorkspaceRoots } from '../scripts/hooks.mjs';

test('PreToolUse denies unbounded large registered source read_file but allows bounded slices and host paths', async (t) => {
  const root = await mkdtemp(join(tmpdir(), 'cctx-hooks-test-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  await mkdir(join(root, 'src'), { recursive: true });
  await mkdir(join(root, 'data'), { recursive: true });
  const bigFile = join(root, 'src', 'big.rs');
  const smallFile = join(root, 'src', 'small.rs');
  const excludedFile = join(root, 'data', 'dump.json');
  await writeFile(bigFile, 'fn line() {}\n'.repeat(2000));
  await writeFile(smallFile, 'fn small() {}\n');
  await writeFile(excludedFile, '{"x":1}\n'.repeat(3000));

  const specs = [{ root, excludes: ['data/**'] }];

  const denied = evaluatePreToolUse({
    toolCall: { name: 'read_file', args: { Path: bigFile } },
  }, { specs, env: {} });
  assert.equal(denied.decision, 'deny');
  assert.match(denied.reason, /code_read/);

  // Focused bounded slice (<=400 lines) is allowed for genuine continuous review without multi-turn pagination.
  assert.deepEqual(evaluatePreToolUse({
    toolCall: { name: 'read_file', args: { Path: bigFile, StartLine: 1, EndLine: 300 } },
  }, { specs, env: {} }), {});

  // Half-bounded read (StartLine without EndLine) on a large file is also redirected.
  const halfBounded = evaluatePreToolUse({
    toolCall: { name: 'read_file', args: { Path: bigFile, StartLine: 1 } },
  }, { specs, env: {} });
  assert.equal(halfBounded.decision, 'deny');

  // Giant bounded slice (>200 lines, e.g. 1..800 dump) is redirected to cctx.
  const wideDenied = evaluatePreToolUse({
    toolCall: { name: 'read_file', args: { Path: bigFile, StartLine: 1, EndLine: 800 } },
  }, { specs, env: {} });
  assert.equal(wideDenied.decision, 'deny');
  assert.match(wideDenied.reason, /Wide read_file slice/);

  // Small file is allowed.
  assert.deepEqual(evaluatePreToolUse({
    toolCall: { name: 'read_file', args: { Path: smallFile } },
  }, { specs, env: {} }), {});

  // Excluded directory is allowed.
  assert.deepEqual(evaluatePreToolUse({
    toolCall: { name: 'read_file', args: { Path: excludedFile } },
  }, { specs, env: {} }), {});

  // Opt-out via CCTX_HOOK_MODE=off disables guard.
  assert.deepEqual(evaluatePreToolUse({
    toolCall: { name: 'read_file', args: { Path: bigFile } },
  }, { specs, env: { CCTX_HOOK_MODE: 'off' } }), {});
});

test('PreToolUse redirects bare shell grep/rg/find inside registered workspace while allowing builds and host escapes', () => {
  const specs = [{ root: '/workspace/proj', excludes: [] }];

  const grepDeny = evaluatePreToolUse({
    cwd: '/workspace/proj',
    toolCall: { name: 'run_command', args: { CommandLine: 'rg "MyStruct" src/' } },
  }, { specs, env: {} });
  assert.equal(grepDeny.decision, 'deny');
  assert.match(grepDeny.reason, /code_context/);

  const findDeny = evaluatePreToolUse({
    cwd: '/workspace/proj',
    toolCall: { name: 'run_command', args: { CommandLine: 'find src -name "*.rs"' } },
  }, { specs, env: {} });
  assert.equal(findDeny.decision, 'deny');
  assert.match(findDeny.reason, /code_files/);

  // Piped grep, chained cd && rg, and bare cat/sed -n on source files are also redirected.
  assert.equal(evaluatePreToolUse({
    cwd: '/workspace/proj',
    toolCall: { name: 'run_command', args: { CommandLine: 'cd /workspace/proj && grep -n foo src/lib.rs | head -n 40' } },
  }, { specs, env: {} }).decision, 'deny');
  assert.equal(evaluatePreToolUse({
    cwd: '/workspace/proj',
    toolCall: { name: 'run_command', args: { CommandLine: 'cat src/main.rs' } },
  }, { specs, env: {} }).decision, 'deny');
  assert.equal(evaluatePreToolUse({
    cwd: '/workspace/proj',
    toolCall: { name: 'run_command', args: { CommandLine: "sed -n '1,120p' src/main.rs" } },
  }, { specs, env: {} }).decision, 'deny');

  // Non-search commands and escape hatch are allowed.
  assert.deepEqual(evaluatePreToolUse({
    cwd: '/workspace/proj',
    toolCall: { name: 'run_command', args: { CommandLine: 'cargo test --locked' } },
  }, { specs, env: {} }), {});
  assert.deepEqual(evaluatePreToolUse({
    cwd: '/workspace/proj',
    toolCall: { name: 'run_command', args: { CommandLine: 'grep -rn foo src/ # host-read' } },
  }, { specs, env: {} }), {});
  assert.deepEqual(evaluatePreToolUse({
    cwd: '/workspace/proj',
    toolCall: { name: 'run_command', args: { CommandLine: 'grep -i err /home/u/.gemini/antigravity/log/cli.log' } },
  }, { specs, env: {} }), {});
});

test('SessionStart sends code_warm_hint over daemon Unix socket for registered workspaces', { skip: process.platform === 'win32' }, async (t) => {
  const stateDir = await mkdtemp(join(tmpdir(), 'cctx-warm-'));
  t.after(() => rm(stateDir, { recursive: true, force: true }));
  const sockPath = join(stateDir, 'daemon.sock');
  const received = [];
  const server = createServer((socket) => {
    let buf = '';
    socket.setEncoding('utf8');
    socket.on('data', (chunk) => { buf += chunk; });
    socket.on('end', () => {
      if (buf.trim()) received.push(JSON.parse(buf.trim()));
    });
  });
  await new Promise((resolveListen) => server.listen(sockPath, resolveListen));
  t.after(() => server.close());

  const specs = [{ root: '/workspace/proj' }];
  const sent = await warmWorkspaceRoots(['/workspace/proj/sub', '/other/unregistered'], { stateDir, specs });
  assert.equal(sent, 1);
  // Wait briefly for server socket end event
  await new Promise((r) => setTimeout(r, 30));
  assert.equal(received.length, 1);
  assert.equal(received[0].name, 'code_warm_hint');
  assert.equal(received[0].root, '/workspace/proj');
});

test('PreInvocation emits debounced 180K/250K/350K compact checkpoints with user_markdown only on invocationNum=0 and resets after compact', async (t) => {
  const dir = await mkdtemp(join(tmpdir(), 'cctx-handoff-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const transcriptPath = join(dir, 'transcript.jsonl');
  const artifactDirectoryPath = join(dir, 'artifacts');

  // Below 180K -> no-op
  await writeFile(transcriptPath, `${JSON.stringify({ type: 'PLANNER_RESPONSE', input_tokens: 10000, cache_read_tokens: 115000 })}\n`);
  assert.deepEqual(evaluatePreInvocation({
    conversationId: 'conv-1', invocationNum: 0, transcriptPath, artifactDirectoryPath, workspacePaths: ['/proj'],
  }, { env: {} }), {});

  // Crosses 180K on invocationNum=1 (mid-turn tool loop) -> skipped
  await writeFile(transcriptPath, `${JSON.stringify({ type: 'PLANNER_RESPONSE', input_tokens: 15000, cache_read_tokens: 170000 })}\n`);
  assert.deepEqual(evaluatePreInvocation({
    conversationId: 'conv-1', invocationNum: 1, transcriptPath, artifactDirectoryPath, workspacePaths: ['/proj'],
  }, { env: {} }), {});

  // Crosses 180K on invocationNum=0 -> emits 1-shot systemMessage + user_markdown banner
  const nudge1 = evaluatePreInvocation({
    conversationId: 'conv-1', invocationNum: 0, transcriptPath, artifactDirectoryPath, workspacePaths: ['/proj'],
  }, { env: {} });
  assert.equal(nudge1.injectSteps?.length, 1);
  assert.match(nudge1.injectSteps[0].systemMessage.systemMessage, /~185K tokens.*journal record/);
  assert.match(nudge1.injectSteps[0].systemMessage.metadata.user_markdown, /\/compact/);

  // Same 180K bucket next turn -> debounced (no duplicate spam)
  assert.deepEqual(evaluatePreInvocation({
    conversationId: 'conv-1', invocationNum: 0, transcriptPath, artifactDirectoryPath, workspacePaths: ['/proj'],
  }, { env: {} }), {});

  // Crosses 250K bucket -> emits high milestone once
  await writeFile(transcriptPath, `${JSON.stringify({ type: 'PLANNER_RESPONSE', input_tokens: 20000, cache_read_tokens: 240000 })}\n`);
  const nudge2 = evaluatePreInvocation({
    conversationId: 'conv-1', invocationNum: 0, transcriptPath, artifactDirectoryPath, workspacePaths: ['/proj'],
  }, { env: {} });
  assert.equal(nudge2.injectSteps?.length, 1);
  assert.match(nudge2.injectSteps[0].systemMessage.systemMessage, /~260K tokens, high/);
  assert.match(nudge2.injectSteps[0].systemMessage.metadata.user_markdown, /~260K tokens/);

  // Crosses 350K bucket -> emits critical milestone once
  await writeFile(transcriptPath, `${JSON.stringify({ type: 'PLANNER_RESPONSE', input_tokens: 30000, cache_read_tokens: 330000 })}\n`);
  const nudge3 = evaluatePreInvocation({
    conversationId: 'conv-1', invocationNum: 0, transcriptPath, artifactDirectoryPath, workspacePaths: ['/proj'],
  }, { env: {} });
  assert.equal(nudge3.injectSteps?.length, 1);
  assert.match(nudge3.injectSteps[0].systemMessage.systemMessage, /~360K tokens, critical/);

  // After /compact drops below 120K, state resets so a future 180K crossing fires again
  await writeFile(transcriptPath, `${JSON.stringify({ type: 'PLANNER_RESPONSE', input_tokens: 5000, cache_read_tokens: 80000 })}\n`);
  assert.deepEqual(evaluatePreInvocation({
    conversationId: 'conv-1', invocationNum: 0, transcriptPath, artifactDirectoryPath, workspacePaths: ['/proj'],
  }, { env: {} }), {});
  await writeFile(transcriptPath, `${JSON.stringify({ type: 'PLANNER_RESPONSE', input_tokens: 15000, cache_read_tokens: 170000 })}\n`);
  const nudgeAfterReset = evaluatePreInvocation({
    conversationId: 'conv-1', invocationNum: 0, transcriptPath, artifactDirectoryPath, workspacePaths: ['/proj'],
  }, { env: {} });
  assert.equal(nudgeAfterReset.injectSteps?.length, 1);
});

test('PreToolUse auto-outlines first wide blind code_read (1..>=350) once per file per conversation', async (t) => {
  const dir = await mkdtemp(join(tmpdir(), 'cctx-auto-outline-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const payload = {
    conversationId: 'conv-outline',
    artifactDirectoryPath: dir,
    toolCall: {
      name: 'mcp_code-context_cctx_code_read',
      args: { root: '/proj', ranges: [{ path: 'src/huge.rs', start: 1, end: 500 }] },
    },
  };
  const specs = [{ root: '/proj' }];

  // First wide blind read -> overwrites to outline: true in-place (zero extra turns).
  const first = evaluatePreToolUse(payload, { specs, env: {} });
  assert.deepEqual(first, { decision: 'allow', overwrite: { outline: true } });

  // Second read of same file in same conversation -> passes through untouched.
  const second = evaluatePreToolUse(payload, { specs, env: {} });
  assert.deepEqual(second, {});

  // Opt-out via CCTX_AUTO_OUTLINE=0 passes through untouched.
  const optOut = evaluatePreToolUse({
    ...payload,
    conversationId: 'conv-other',
  }, { specs, env: { CCTX_AUTO_OUTLINE: '0' } });
  assert.deepEqual(optOut, {});
});
