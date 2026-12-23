import { posix } from 'node:path';
import { randomBytes } from 'node:crypto';

import * as vscode from 'vscode';

import { TracedRequestError, type ClientTrace, type DaemonClient } from './daemonClient.js';
import {
  buildNativeSessionBudgetNudge,
  dynamicNativeInlineBudget,
  formatToolResult,
  utf8ByteLength,
} from './resultFormatter.js';
import { formatTrace, outcomeLevel, singleLine, slowCallNotice } from './logFormatter.js';
import {
  agentHostPartsToPath,
  buildContextArguments,
  buildFilesArguments,
  buildReadArguments,
  buildSearchArguments,
  type CopilotContextInput as ContextInput,
  type CopilotFilesInput as FilesInput,
  type CopilotReadInput as ReadInput,
  type CopilotRootInput as RootInput,
  type CopilotSearchInput as SearchInput,
  extractLineRangeFromPath,
  extractRawRootInput,
  normalizeGlobPattern,
  normalizeRelativeTargetPath,
  normalizeUriOrPath,
  normalizeWorkspaceSpecRoot,
  resolveRegisteredRootAfterRefresh,
  resolveWslRoot,
  RootResolutionError,
  unwrapMarkdownLinkAndQuotes,
  wslCandidateToLinuxPath,
} from './rootResolver.js';
import type { DaemonRequest, JsonValue, WorkspaceSpec } from './types.js';
import { classifyOutcome, type UsageEvent } from './usage.js';

const REGISTRY_CACHE_MS = 120_000;
const STICKY_ROOT_TTL_MS = 3_600_000;
export const NATIVE_TOOL_NAMES = [
  'code-context-native_codeFiles',
  'code-context-native_codeGrep',
  'code-context-native_codeContext',
  'code-context-native_codeRead',
  'code-context-native_codeStatus',
  'code-context-native_codeSync',
  'code-context-native_codeWorkspaces',
] as const;

export {
  extractLineRangeFromPath,
  normalizeGlobPattern,
  normalizeRelativeTargetPath,
};

type EmptyInput = Record<string, never>;

interface ToolDefinition<T> {
  name: string;
  operation: string;
  invocationMessage(input: T): string;
  needsRoot: boolean;
  arguments(input: T, root?: string | null): Record<string, JsonValue>;
}

class WorkspaceRegistry {
  private cached: WorkspaceSpec[] | undefined;
  private cachedAt = 0;
  private inFlight: Promise<WorkspaceSpec[]> | undefined;

  public constructor(private readonly client: DaemonClient) {}

  public async list(
    token: vscode.CancellationToken,
    refresh = false,
  ): Promise<WorkspaceSpec[]> {
    if (token.isCancellationRequested) {
      throw new Error('Code Context native tool request was cancelled.');
    }
    if (!refresh && this.cached && Date.now() - this.cachedAt < REGISTRY_CACHE_MS) {
      return this.cached;
    }
    if (this.inFlight) {
      return this.inFlight;
    }
    const sharedCancel: vscode.CancellationToken = {
      isCancellationRequested: false,
      onCancellationRequested: () => ({ dispose(): void {} }),
    };
    const pending = (async (): Promise<WorkspaceSpec[]> => {
      const result = await this.client.request<unknown>(
        request(null, 'code_workspaces', {}),
        sharedCancel,
      );
      return this.seed(result);
    })().finally(() => {
      this.inFlight = undefined;
    });
    this.inFlight = pending;
    return pending;
  }

  public seed(result: unknown): WorkspaceSpec[] {
    if (!Array.isArray(result)) {
      throw new Error('Code Context daemon returned an invalid workspace registry.');
    }
    const usesWsl = this.client.usesWslBridge;
    const workspaces = result.map((entry) => parseWorkspaceSpec(entry, usesWsl));
    this.cached = workspaces;
    this.cachedAt = Date.now();
    return workspaces;
  }

  public invalidate(): void {
    this.cached = undefined;
    this.cachedAt = 0;
  }

  public peek(): WorkspaceSpec[] | undefined {
    return this.cached;
  }
}

export class NativeToolBridge implements vscode.Disposable {
  private readonly registry: WorkspaceRegistry;
  private readonly disposables: vscode.Disposable[] = [];
  private lastResolvedRoot: { root: string; at: number } | undefined;
  private readonly invocationCallers = new WeakMap<object, number>();
  private readonly callerSessions = new Map<
    number,
    { deliveredBytes: number; toolCalls: number; lastActivity: number; lastNudgeCall: number }
  >();
  private nextCallerId = Math.floor(Math.random() * 1_000_000) * 1024 + 1;

  public constructor(
    private readonly client: DaemonClient,
    private readonly output: vscode.LogOutputChannel,
    private readonly registerMissingRoot?: (path: string) => Promise<void>,
    private readonly onUsage?: (event: UsageEvent) => void,
    private readonly onPayload?: (operation: string, deliveredChars: number) => void,
  ) {
    this.registry = new WorkspaceRegistry(client);
  }

  public callerIdForToken(invocationToken: unknown): number {
    if (typeof invocationToken === 'object' && invocationToken !== null) {
      const existing = this.invocationCallers.get(invocationToken);
      if (existing !== undefined) {
        return existing;
      }
      const assigned = this.nextCallerId;
      this.nextCallerId += 1;
      this.invocationCallers.set(invocationToken, assigned);
      return assigned;
    }
    const ephemeral = this.nextCallerId;
    this.nextCallerId += 1;
    return ephemeral;
  }

  public isPersistentCallerToken(invocationToken: unknown): boolean {
    return typeof invocationToken === 'object' && invocationToken !== null;
  }

  public currentSessionBudget(callerId: number, trackSession = true): number {
    if (!trackSession) {
      return dynamicNativeInlineBudget(0, 1);
    }
    const state = this.touchCallerSession(callerId);
    return dynamicNativeInlineBudget(state.deliveredBytes, state.toolCalls + 1);
  }

  public recordCallerDelivery(
    callerId: number,
    deliveredBytes: number,
    trackSession = true,
  ): string | undefined {
    if (!trackSession) {
      return undefined;
    }
    const state = this.touchCallerSession(callerId);
    state.toolCalls += 1;
    state.deliveredBytes += Math.max(0, deliveredBytes);
    const nudge = buildNativeSessionBudgetNudge(
      state.deliveredBytes,
      state.toolCalls,
      state.lastNudgeCall,
    );
    if (nudge) {
      state.lastNudgeCall = state.toolCalls;
    }
    return nudge;
  }

  private touchCallerSession(callerId: number): {
    deliveredBytes: number;
    toolCalls: number;
    lastActivity: number;
    lastNudgeCall: number;
  } {
    const now = Date.now();
    const existing = this.callerSessions.get(callerId);
    if (existing) {
      if (now - existing.lastActivity >= 300_000) {
        existing.deliveredBytes = 0;
        existing.toolCalls = 0;
        existing.lastNudgeCall = 0;
      }
      existing.lastActivity = now;
      this.callerSessions.delete(callerId);
      this.callerSessions.set(callerId, existing);
      return existing;
    }
    if (this.callerSessions.size >= 64) {
      for (const [key, entry] of this.callerSessions.entries()) {
        if (now - entry.lastActivity >= 300_000) {
          this.callerSessions.delete(key);
        }
      }
      if (this.callerSessions.size >= 64) {
        const oldestKey = this.callerSessions.keys().next().value;
        if (oldestKey !== undefined) {
          this.callerSessions.delete(oldestKey);
        }
      }
    }
    const created = { deliveredBytes: 0, toolCalls: 0, lastActivity: now, lastNudgeCall: 0 };
    this.callerSessions.set(callerId, created);
    return created;
  }

  public register(): void {
    const definitions: Array<ToolDefinition<object>> = [
      filesDefinition,
      searchDefinition,
      contextDefinition,
      readDefinition,
      statusDefinition,
      syncDefinition,
      workspacesDefinition,
    ];
    for (const definition of definitions) {
      const disposable = vscode.lm.registerTool(
        definition.name,
        new NativeTool(definition, this),
      );
      this.disposables.push(disposable);
    }
  }

  public async invoke<T>(
    definition: ToolDefinition<T>,
    input: T,
    token: vscode.CancellationToken,
  ): Promise<JsonValue> {
    const result = await this.invokeTraced(definition, input, token);
    this.recordTrace(result.trace, token);
    return result.value;
  }

  public async invokeTraced<T>(
    definition: ToolDefinition<T>,
    input: T,
    token: vscode.CancellationToken,
    options?: { skipPayloadMeasure?: boolean; callerId?: number; inlineBudget?: number },
  ): Promise<{ value: JsonValue; trace: ClientTrace }> {
    ensureTrustedWorkspace();
    const started = performance.now();
    const startedUnixMs = Date.now();
    const traceId = randomBytes(6).toString('base64url');
    let root: string | null = null;
    try {
      const explicit = normalizeExplicitRootInput(
        extractRawRootInput(input as RootInput),
        this.client.usesWslBridge,
        this.client.wslDistribution ?? '',
      );
      root = definition.needsRoot
        ? await this.resolveRoot(
            explicit,
            token,
            true,
            extractInputPathCandidates(
              input,
              this.client.usesWslBridge,
              this.client.wslDistribution ?? '',
            ),
            extractRelativePathTargets(input),
          )
        : null;
      if (root) {
        this.lastResolvedRoot = { root, at: Date.now() };
      }
      const preparedArgs = definition.arguments(input, root);
      const result = await this.client.requestTraced<JsonValue>(
        request(root, definition.operation, preparedArgs),
        token,
        traceId,
        performance.now() - started,
        options?.callerId,
        options?.inlineBudget,
      );
      if (definition.operation === 'code_workspaces' && Array.isArray(result.value)) {
        try {
          this.registry.seed(result.value);
        } catch {
          // Best-effort cache seeding; validation happens when registry is consumed.
        }
      }
      result.trace.total_ms = performance.now() - started;
      result.trace.started_unix_ms = startedUnixMs;
      result.trace.completed_unix_ms = Date.now();
      result.trace.outcome = 'success';
      const rangesArg = preparedArgs.ranges;
      const turnCompressed =
        definition.operation === 'code_context' ||
        (definition.operation === 'code_read' &&
          Array.isArray(rangesArg) &&
          (rangesArg.length > 1 ||
            rangesArg.some(
              (r) => typeof r === 'object' && r !== null && !Array.isArray(r) && typeof r.path === 'string' && r.path.includes('#'),
            )));
      this.onUsage?.({
        operation: definition.operation,
        root,
        totalMs: result.trace.total_ms,
        deliveredChars: options?.skipPayloadMeasure ? 0 : JSON.stringify(result.value).length,
        turnCompressed,
        startedAt: startedUnixMs,
        isCommand: definition.name.startsWith('command_'),
      });
      if (definition.operation === 'code_sync') {
        this.registry.invalidate();
      }
      return result;
    } catch (error: unknown) {
      const message = error instanceof Error ? error.message : String(error);
      const elapsed = performance.now() - started;
      this.onUsage?.({
        operation: definition.operation,
        root,
        error: message,
        totalMs: elapsed,
        startedAt: startedUnixMs,
        isCommand: definition.name.startsWith('command_'),
      });
      const trace: ClientTrace = error instanceof TracedRequestError ? error.trace : {
        trace_id: traceId, origin: 'native', operation: definition.operation,
        root: root ?? (definition.needsRoot ? extractRawRootInput(input as RootInput) ?? null : null),
        queue_ms: 0, prepare_ms: elapsed, ipc_ms: 0, serialize_ms: 0, write_ms: 0,
        total_ms: elapsed, success: false, available: false, daemon: null,
        started_unix_ms: startedUnixMs, completed_unix_ms: Date.now(),
      };
      trace.outcome = classifyOutcome(message);
      trace.started_unix_ms = startedUnixMs;
      trace.completed_unix_ms = Date.now();
      this.recordTrace(trace, token, message);
      throw new Error(message.includes(`[cctx_trace=${traceId}]`)
        ? message : `${message} [cctx_trace=${traceId}]`, { cause: error });
    }
  }

  public recordTrace(trace: ClientTrace, token: vscode.CancellationToken, reason?: string): void {
    const outcome = trace.success ? 'success' : classifyOutcome(reason ?? 'Unknown native request failure');
    const level = outcomeLevel(outcome);
    this.output[level === 'info' && slowCallNotice(trace) ? 'warn' : level](formatTrace(trace, reason));
    if (trace.available !== true) {
      return;
    }
    void this.client.request(request(null, 'code_trace', trace), token).catch((error: unknown) => {
      this.output.warn(`CCTX_TRACE_REPORT_FAILED trace=${trace.trace_id}: ${singleLine(String(error))}`);
    });
  }

  public recordFormattedPayload(operation: string, deliveredChars: number): void {
    this.onPayload?.(operation, deliveredChars);
  }

  public async listWorkspaces(token: vscode.CancellationToken): Promise<WorkspaceSpec[]> {
    ensureTrustedWorkspace();
    return this.registry.list(token, true);
  }

  public async resolveRoot(
    explicit: string | undefined,
    token: vscode.CancellationToken,
    allowPreparation = true,
    extraCandidates: readonly string[] = [],
    relativeTargets: readonly string[] = [],
  ): Promise<string> {
    ensureTrustedWorkspace();
    const wslDistro = this.client.wslDistribution ?? '';
    const normalizedExplicit = normalizeExplicitRootInput(explicit, this.client.usesWslBridge, wslDistro);
    if (
      this.client.usesWslBridge &&
      normalizedExplicit !== undefined &&
      (normalizedExplicit.startsWith('/') || /[\\:]/u.test(normalizedExplicit))
    ) {
      let knownWorkspaces = this.registry.peek() ?? [];
      if (
        knownWorkspaces.length === 0 &&
        /\.[a-zA-Z0-9]{1,10}(?:[#:]|$)/u.test(posix.basename(normalizedExplicit))
      ) {
        try {
          knownWorkspaces = await this.registry.list(token);
        } catch {
          knownWorkspaces = [];
        }
      }
      // The daemon remains authoritative for registration and access policy.
      return resolveWslRoot(knownWorkspaces, normalizedExplicit, [], [], wslDistro);
    }
    const stickyCandidate =
      allowPreparation &&
      normalizedExplicit === undefined &&
      this.lastResolvedRoot &&
      Date.now() - this.lastResolvedRoot.at < STICKY_ROOT_TTL_MS
        ? [this.lastResolvedRoot.root]
        : [];
    const candidates = [
      ...workspaceCandidates(this.client.usesWslBridge, wslDistro),
      ...extraCandidates,
      ...stickyCandidate,
    ];
    const workspaces = await this.registry.list(token);
    if (this.client.usesWslBridge) {
      try {
        return resolveWslRoot(workspaces, normalizedExplicit, candidates, relativeTargets, wslDistro);
      } catch (error: unknown) {
        if (error instanceof RootResolutionError && stickyCandidate[0]) {
          const stickyLinux = wslCandidateToLinuxPath(stickyCandidate[0], wslDistro);
          if (stickyLinux) {
            return stickyLinux;
          }
        }
        throw error;
      }
    }
    return resolveRegisteredRootAfterRefresh(
      workspaces,
      () => this.registry.list(token, true),
      normalizedExplicit,
      candidates,
      allowPreparation ? this.registerMissingRoot : undefined,
      relativeTargets,
    );
  }

  public get usesWslBridge(): boolean { return this.client.usesWslBridge; }

  public prioritizeOpenWslRoots(workspaces: readonly WorkspaceSpec[]): string[] {
    const roots = workspaces.map((workspace) => workspace.root);
    if (!this.client.usesWslBridge || roots.length <= 1) {
      return roots;
    }
    const wslDistro = this.client.wslDistribution ?? '';
    const candidates = workspaceCandidates(true, wslDistro);
    let matched: string | undefined;
    try {
      if (candidates.length > 0) {
        matched = resolveWslRoot(workspaces, undefined, candidates, [], wslDistro);
      }
    } catch {
      matched = undefined;
    }
    if (!matched || !roots.includes(matched)) {
      return roots;
    }
    return [matched, ...roots.filter((r) => r !== matched)];
  }

  public dispose(): void {
    for (const disposable of this.disposables) {
      disposable.dispose();
    }
    this.disposables.length = 0;
  }

  public invalidateRegistry(): void {
    this.registry.invalidate();
  }
}

class NativeTool<T> implements vscode.LanguageModelTool<T> {
  public constructor(
    private readonly definition: ToolDefinition<T>,
    private readonly bridge: NativeToolBridge,
  ) {}

  public async invoke(
    options: vscode.LanguageModelToolInvocationOptions<T>,
    token: vscode.CancellationToken,
  ): Promise<vscode.LanguageModelToolResult> {
    const trackSession = this.bridge.isPersistentCallerToken(options.toolInvocationToken);
    const callerId = this.bridge.callerIdForToken(options.toolInvocationToken);
    const inlineBudget = this.bridge.currentSessionBudget(callerId, trackSession);
    const result = await this.bridge.invokeTraced(
      this.definition,
      options.input,
      token,
      {
        skipPayloadMeasure: true,
        callerId,
        inlineBudget,
      },
    );
    const started = performance.now();
    const text = formatToolResult(this.definition.operation, result.value, inlineBudget);
    const sessionNudge = this.bridge.recordCallerDelivery(
      callerId,
      utf8ByteLength(text),
      trackSession,
    );
    result.trace.serialize_ms = performance.now() - started;
    result.trace.total_ms += result.trace.serialize_ms;
    result.trace.completed_unix_ms = Date.now();
    this.bridge.recordFormattedPayload(this.definition.operation, text.length);
    this.bridge.recordTrace(result.trace, token);
    // Timing lets `cctx usage` separate host dispatch delay from extension and daemon time.
    const compactTrace = {
      trace_id: result.trace.trace_id,
      operation: result.trace.operation,
      outcome: result.trace.outcome,
      started_unix_ms: result.trace.started_unix_ms,
      total_ms: Math.round(result.trace.total_ms),
    };
    const parts = [
      new vscode.LanguageModelTextPart(text),
      new vscode.LanguageModelTextPart(`CCTX_TRACE ${JSON.stringify(compactTrace)}`),
    ];
    if (sessionNudge) {
      parts.push(new vscode.LanguageModelTextPart(`NOTICE ${sessionNudge}`));
    }
    const slow = slowCallNotice(result.trace);
    if (slow) {
      parts.push(new vscode.LanguageModelTextPart(slow));
    }
    return new vscode.LanguageModelToolResult(parts);
  }

  public prepareInvocation(
    options: vscode.LanguageModelToolInvocationPrepareOptions<T>,
    _token: vscode.CancellationToken,
  ): vscode.ProviderResult<vscode.PreparedToolInvocation> {
    void _token;
    return {
      invocationMessage: this.definition.invocationMessage(options.input),
    };
  }
}

const searchDefinition: ToolDefinition<SearchInput> = {
  name: 'code-context-native_codeGrep',
  operation: 'code_grep',
  needsRoot: true,
  invocationMessage: (input) =>
    `Searching indexed source${input.regex ?? input.isRegexp ? ' (regex)' : ''} for "${input.pattern ?? input.query ?? input.symbol ?? ''}"${rootSuffix(extractRawRootInput(input))}`,
  arguments: (input, root) => buildSearchArguments(input, root, 1000),
};

const filesDefinition: ToolDefinition<FilesInput> = {
  name: 'code-context-native_codeFiles',
  operation: 'code_files',
  needsRoot: true,
  invocationMessage: (input) =>
    `Finding indexed files matching "${input.glob ?? input.includePattern ?? input.filePattern ?? input.pattern ?? '*'}"${rootSuffix(extractRawRootInput(input))}`,
  arguments: (input, root) => buildFilesArguments(input, root),
};

const contextDefinition: ToolDefinition<ContextInput> = {
  name: 'code-context-native_codeContext',
  operation: 'code_context',
  needsRoot: true,
  invocationMessage: (input) =>
    `Searching indexed source with context${input.regex ?? input.isRegexp ? ' (regex)' : ''} for "${input.pattern ?? input.query ?? input.symbol ?? ''}"${rootSuffix(extractRawRootInput(input))}`,
  arguments: (input, root) => buildContextArguments(input, root),
};

const readDefinition: ToolDefinition<ReadInput> = {
  name: 'code-context-native_codeRead',
  operation: 'code_read',
  needsRoot: true,
  invocationMessage: (input) => {
    const count = Array.isArray(input.ranges)
      ? input.ranges.length
      : Array.isArray(input.paths)
        ? input.paths.length
        : 1;
    return `Reading ${count} indexed source range(s)${rootSuffix(extractRawRootInput(input))}`;
  },
  arguments: (input, root) => buildReadArguments(input, root),
};

const statusDefinition: ToolDefinition<RootInput> = {
  name: 'code-context-native_codeStatus',
  operation: 'code_status',
  needsRoot: true,
  invocationMessage: () => 'Reading Code Context index status',
  arguments: () => ({}),
};

const syncDefinition: ToolDefinition<RootInput> = {
  name: 'code-context-native_codeSync',
  operation: 'code_sync',
  needsRoot: true,
  invocationMessage: () => 'Synchronizing saved source with the Code Context index',
  arguments: () => ({}),
};

const workspacesDefinition: ToolDefinition<EmptyInput> = {
  name: 'code-context-native_codeWorkspaces',
  operation: 'code_workspaces',
  needsRoot: false,
  invocationMessage: () => 'Listing registered Code Context workspaces',
  arguments: () => ({}),
};

function rootSuffix(root: string | undefined): string {
  if (!root || typeof root !== 'string') {
    return '';
  }
  const clean = root.replaceAll('\\', '/').replace(/\/+$/u, '');
  const name = posix.basename(clean);
  return name ? ` in ${name}` : '';
}

function isWslQualifiedInput(raw: string): boolean {
  const cleaned = unwrapMarkdownLinkAndQuotes(raw);
  return (
    /^vscode-agent-host:\/\//iu.test(cleaned) ||
    /^vscode-remote:\/\/wsl\+/iu.test(cleaned) ||
    /^(?:\\\\|\/\/)(?:wsl\.localhost|wsl\$)[\\/]/iu.test(cleaned) ||
    /^file:\/\/(?:wsl\.localhost|wsl\$)\//iu.test(cleaned)
  );
}

function normalizeExplicitRootInput(
  rawRoot: string | undefined,
  usesWslBridge: boolean,
  wslDistribution = '',
): string | undefined {
  if (rawRoot === undefined || rawRoot.trim().length === 0) {
    return undefined;
  }
  if (usesWslBridge) {
    const wslLinux = wslCandidateToLinuxPath(rawRoot, wslDistribution);
    if (wslLinux) {
      return wslLinux;
    }
    if (isWslQualifiedInput(rawRoot)) {
      throw new RootResolutionError(
        `WSL Code Context root URI does not match configured WSL distribution${wslDistribution ? ` (${wslDistribution})` : ''}.`,
      );
    }
  }
  const normalized = normalizeUriOrPath(rawRoot);
  if (usesWslBridge) {
    return wslCandidateToLinuxPath(normalized, wslDistribution) ?? normalized;
  }
  return normalized;
}

function collectRawInputPaths(
  input: unknown,
  usesWslBridge = false,
  wslDistribution = '',
): string[] {
  if (!isRecord(input)) {
    return [];
  }
  const acceptAndExtract = (val: string): string | undefined => {
    const unwrapped = unwrapMarkdownLinkAndQuotes(val);
    if (usesWslBridge && isWslQualifiedInput(unwrapped)) {
      const baseUri = unwrapped.replace(
        /(?:#L?\d+(?:C\d+)?(?:-L?\d+(?:C\d+)?)?|#[a-zA-Z0-9_.\-\p{L}]+|:\d+(?::\d+)?(?:-\d+(?::\d+)?)?)$/u,
        '',
      );
      if (!wslCandidateToLinuxPath(baseUri, wslDistribution)) {
        throw new RootResolutionError(
          `WSL Code Context path URI does not match configured WSL distribution${wslDistribution ? ` (${wslDistribution})` : ''}.`,
        );
      }
    }
    return extractLineRangeFromPath(val).path;
  };
  const raw: string[] = [];
  for (const key of [
    'path',
    'filePath',
    'file_path',
    'filepath',
    'relative_path',
    'relativePath',
    'target_file',
    'targetFile',
    'uri',
    'file',
    'target',
    'dir',
    'directory',
    'folder',
  ] as const) {
    const val = input[key];
    if (typeof val === 'string' && val.trim().length > 0) {
      const extracted = acceptAndExtract(val);
      if (extracted) { raw.push(extracted); }
    }
  }
  if (typeof input.paths === 'string' && input.paths.trim().length > 0) {
    const extracted = acceptAndExtract(input.paths);
    if (extracted) { raw.push(extracted); }
  } else if (Array.isArray(input.paths)) {
    for (const item of input.paths) {
      if (typeof item === 'string' && item.trim().length > 0) {
        const extracted = acceptAndExtract(item);
        if (extracted) { raw.push(extracted); }
      }
    }
  }
  if (Array.isArray(input.ranges)) {
    for (const range of input.ranges) {
      if (isRecord(range)) {
        for (const key of [
          'path',
          'filePath',
          'file_path',
          'filepath',
          'relative_path',
          'relativePath',
          'target_file',
          'targetFile',
          'uri',
          'file',
          'target',
        ] as const) {
          const rangePath = range[key];
          if (typeof rangePath === 'string' && rangePath.trim().length > 0) {
            const extracted = acceptAndExtract(rangePath);
            if (extracted) { raw.push(extracted); }
            break;
          }
        }
      }
    }
  }
  if (typeof input.glob === 'string' && input.glob.trim().length > 0) {
    const globVal = input.glob.trim();
    const wildIdx = globVal.search(/[*?[\]{}]/u);
    if (wildIdx === -1) {
      const extracted = acceptAndExtract(globVal);
      if (extracted) { raw.push(extracted); }
    } else if (wildIdx > 0) {
      const beforeWild = globVal.slice(0, wildIdx);
      const lastSlash = beforeWild.lastIndexOf('/');
      if (lastSlash > 0) {
        const prefix = beforeWild.slice(0, lastSlash);
        if (prefix && prefix !== '.') {
          raw.push(prefix);
        }
      }
    }
  }
  return raw;
}

function extractInputPathCandidates(
  input: unknown,
  usesWslBridge = false,
  wslDistribution = '',
): string[] {
  return collectRawInputPaths(input, usesWslBridge, wslDistribution).filter(
    (item) =>
      (item.startsWith('/') && !item.startsWith('//') && item.indexOf('/', 1) > 1) ||
      /^\\\\(?:wsl\.localhost|wsl\$)\\/iu.test(item) ||
      /^[a-zA-Z]:[\\/]/u.test(item),
  );
}

function extractRelativePathTargets(input: unknown): string[] {
  return collectRawInputPaths(input).filter(
    (item) =>
      item.length > 0 &&
      !item.startsWith('/') &&
      !item.startsWith('\\') &&
      !/^[a-zA-Z]:/u.test(item),
  );
}

function request(
  root: string | null,
  name: string,
  argumentsValue: Record<string, JsonValue>,
): DaemonRequest {
  return {
    root,
    name,
    arguments: argumentsValue,
    compact: true,
  };
}

function parseWorkspaceSpec(value: unknown, usesWslBridge = false): WorkspaceSpec {
  if (!isRecord(value) || typeof value.root !== 'string') {
    throw new Error('Code Context workspace registry contains an invalid root.');
  }
  if (!stringArray(value.scopes) || !stringArray(value.globs)) {
    throw new Error(`Code Context workspace ${value.root} has invalid scopes or globs.`);
  }
  const spec: WorkspaceSpec = {
    root: normalizeWorkspaceSpecRoot(value.root, usesWslBridge),
    scopes: value.scopes,
    globs: value.globs,
  };
  if (stringArray(value.excludes)) {
    spec.excludes = value.excludes;
  }
  if (typeof value.default_excludes === 'boolean') {
    spec.default_excludes = value.default_excludes;
  }
  if (typeof value.prewarm === 'boolean') {
    spec.prewarm = value.prewarm;
  }
  if (typeof value.allow_worktrees === 'boolean') {
    spec.allow_worktrees = value.allow_worktrees;
  }
  if (typeof value.managed_parent === 'string') {
    spec.managed_parent = normalizeWorkspaceSpecRoot(value.managed_parent, usesWslBridge);
  } else if (value.managed_parent === null) {
    spec.managed_parent = null;
  }
  return spec;
}

function pushUriCandidate(
  candidates: string[],
  seen: Set<string>,
  uri: vscode.Uri | undefined,
  usesWslBridge: boolean,
  wslDistribution: string,
): void {
  if (!uri) {
    return;
  }
  if (uri.scheme === 'vscode-agent-host') {
    const agentPath = agentHostPartsToPath(
      uri.authority,
      uri.path,
      uri.query,
      usesWslBridge,
      wslDistribution,
    );
    if (agentPath && !seen.has(agentPath)) {
      seen.add(agentPath);
      candidates.push(agentPath);
    }
    return;
  }
  if (uri.scheme !== 'file' && uri.scheme !== 'vscode-remote') {
    return;
  }
  if (uri.scheme === 'vscode-remote' && typeof uri.path === 'string' && uri.path.startsWith('/')) {
    if (usesWslBridge) {
      const authority = typeof uri.authority === 'string' ? uri.authority : '';
      if (!authority.toLowerCase().startsWith('wsl+')) {
        return;
      }
      const expected = wslDistribution.trim().toLowerCase();
      if (expected.length > 0) {
        let distro = authority.slice(4);
        try {
          distro = decodeURIComponent(distro);
        } catch {
          // Keep raw authority suffix on malformed percent encoding.
        }
        if (distro.toLowerCase() !== expected) {
          return;
        }
      }
    }
    if (!seen.has(uri.path)) {
      seen.add(uri.path);
      candidates.push(uri.path);
    }
    return;
  }
  if (typeof uri.fsPath === 'string' && uri.fsPath.length > 0 && !seen.has(uri.fsPath)) {
    if (usesWslBridge) {
      const wslLinux = wslCandidateToLinuxPath(uri.fsPath, wslDistribution);
      if (wslLinux && !seen.has(wslLinux)) {
        seen.add(wslLinux);
        candidates.push(wslLinux);
      }
      return;
    }
    seen.add(uri.fsPath);
    candidates.push(uri.fsPath);
  }
}

function extractTabUri(tab: unknown): vscode.Uri | undefined {
  if (!isRecord(tab) || !isRecord(tab.input)) {
    return undefined;
  }
  const input = tab.input;
  if (isRecord(input.uri) && typeof input.uri.scheme === 'string') {
    return input.uri as unknown as vscode.Uri;
  }
  if (isRecord(input.modified) && typeof input.modified.scheme === 'string') {
    return input.modified as unknown as vscode.Uri;
  }
  return undefined;
}

function workspaceCandidates(usesWslBridge: boolean, wslDistribution: string): string[] {
  const candidates: string[] = [];
  const seen = new Set<string>();
  pushUriCandidate(
    candidates,
    seen,
    vscode.window.activeTextEditor?.document.uri,
    usesWslBridge,
    wslDistribution,
  );
  for (const editor of vscode.window.visibleTextEditors ?? []) {
    pushUriCandidate(candidates, seen, editor.document?.uri, usesWslBridge, wslDistribution);
  }
  const tabGroups: vscode.TabGroups | undefined = vscode.window.tabGroups;
  if (tabGroups?.activeTabGroup?.activeTab) {
    pushUriCandidate(
      candidates,
      seen,
      extractTabUri(tabGroups.activeTabGroup.activeTab),
      usesWslBridge,
      wslDistribution,
    );
  }
  for (const group of tabGroups?.all ?? []) {
    if (group.activeTab) {
      pushUriCandidate(
        candidates,
        seen,
        extractTabUri(group.activeTab),
        usesWslBridge,
        wslDistribution,
      );
    }
  }
  for (const folder of vscode.workspace.workspaceFolders ?? []) {
    pushUriCandidate(candidates, seen, folder.uri, usesWslBridge, wslDistribution);
  }
  for (const doc of vscode.workspace.textDocuments ?? []) {
    pushUriCandidate(candidates, seen, doc.uri, usesWslBridge, wslDistribution);
  }
  return candidates;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function stringArray(value: unknown): value is string[] {
  return Array.isArray(value) && value.every((item) => typeof item === 'string');
}

function ensureTrustedWorkspace(): void {
  if (!vscode.workspace.isTrusted) {
    throw new Error(
      'Code Context native tools are disabled until this workspace is trusted.',
    );
  }
}
