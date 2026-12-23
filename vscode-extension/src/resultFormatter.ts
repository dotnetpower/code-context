import type { JsonValue } from './types.js';

const MAX_INLINE_CHARS = 7_400;

export function estimateNativeSessionFillRatio(deliveredBytes: number, toolCalls: number): number {
  const safeBytes = Number.isFinite(deliveredBytes) && deliveredBytes > 0 ? deliveredBytes : 0;
  const safeCalls = Number.isFinite(toolCalls) && toolCalls > 0 ? Math.floor(toolCalls) : 0;
  const sourceTokens = Math.floor(safeBytes / 4);
  const estTokens = safeCalls === 0 ? sourceTokens : 16_000 + sourceTokens + safeCalls * 1_500;
  return Math.min(1, Math.max(0, estTokens / 180_000));
}

export function dynamicNativeInlineBudget(deliveredBytes: number, toolCalls: number): number {
  const fill = estimateNativeSessionFillRatio(deliveredBytes, toolCalls);
  if (fill >= 0.85) {
    return 3_600;
  }
  if (fill >= 0.65) {
    return 5_400;
  }
  return MAX_INLINE_CHARS;
}

export function buildNativeSessionBudgetNudge(
  deliveredBytes: number,
  toolCalls: number,
  lastNudgeCall: number,
): string | undefined {
  const fill = estimateNativeSessionFillRatio(deliveredBytes, toolCalls);
  if (fill < 0.78 && toolCalls < 45) {
    return undefined;
  }
  if (lastNudgeCall > 0 && toolCalls - lastNudgeCall < 25) {
    return undefined;
  }
  return `SESSION_BUDGET: fill~${Math.round(fill * 100)}%, calls=${toolCalls} — consider \`cctx journal record\` + compact before 200K cliff`;
}

export function utf8ByteLength(text: string): number {
  return Buffer.byteLength(text, 'utf8');
}

function utf8Bytes(text: string): number {
  return utf8ByteLength(text);
}

export function formatToolResult(
  operation: string,
  value: JsonValue,
  maxInlineChars = MAX_INLINE_CHARS,
): string {
  const inlineBudget = Math.min(
    MAX_INLINE_CHARS,
    Math.max(2_400, Number.isFinite(maxInlineChars) ? Math.floor(maxInlineChars) : MAX_INLINE_CHARS),
  );
  switch (operation) {
    case 'code_files': {
      const result = recordValue(value, 'file result');
      const paths = arrayValue(result.paths, 'file paths').map((path) =>
        stringValue(path, 'file path'),
      );
      const total = integerValue(result.total_matches, 'total_matches');
      let truncated = booleanValue(result.truncated, 'truncated');
      const freshnessLine =
        result.freshness !== undefined
          ? formatFreshness(result.freshness, total === 0)
          : undefined;
      const kept: string[] = [];
      let used = 64 + (freshnessLine ? utf8Bytes(freshnessLine) + 1 : 0);
      for (const p of paths) {
        const pBytes = utf8Bytes(p);
        if (kept.length > 0 && used + pBytes + 1 > inlineBudget - 120) {
          truncated = true;
          break;
        }
        kept.push(p);
        used += pBytes + 1;
      }
      const lines = [`files=${total} truncated=${truncated}`];
      if (freshnessLine !== undefined) {
        lines.push(freshnessLine);
      }
      lines.push(...kept);
      if (kept.length < paths.length) {
        lines.push(
          `... [${paths.length - kept.length} more path(s) omitted to stay inline (<8KiB); narrow glob/paths or set limit]`,
        );
      }
      return lines.join('\n');
    }

    case 'code_grep':
      return formatSearch(value, true, inlineBudget);
    case 'code_context':
      return formatContext(value, inlineBudget);
    case 'code_read':
      if (typeof value === 'object' && value !== null && !Array.isArray(value)) {
        const result=recordValue(value,'read page');
        const header = `page=true complete=${booleanValue(result.complete,'complete')}\n`
          + `${stringValue(result.notice,'page notice')}\n`;
        const footer = `\nnext_ranges=${JSON.stringify(arrayValue(result.next_ranges,'next ranges'))}`;
        const budget = Math.max(1_500, inlineBudget - utf8Bytes(header) - utf8Bytes(footer));
        return `${header}${formatSnippets(requiredValue(result,'snippets','read page'), budget)}${footer}`;
      }
      return formatSnippets(value, inlineBudget);
    case 'code_status':
      return formatCompactStatusJson(value);
    case 'code_workspaces':
      return formatCompactWorkspacesJson(value);
    default:
      return JSON.stringify(value);
  }
}

function formatCompactStatusJson(value: JsonValue): string {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    return JSON.stringify(value);
  }
  const clone: Record<string, JsonValue> = { ...value };
  if (typeof clone.coverage === 'object' && clone.coverage !== null && !Array.isArray(clone.coverage)) {
    const cov = { ...clone.coverage };
    if (Array.isArray(cov.globs) && cov.globs.length > 12) {
      cov.globs_count = cov.globs.length;
      cov.globs = cov.globs.slice(0, 8);
    }
    clone.coverage = cov;
  }
  if (typeof clone.performance === 'object' && clone.performance !== null && !Array.isArray(clone.performance)) {
    const perf = { ...clone.performance };
    const isLoaded = clone.index_state === 'loaded';
    for (const key of ['recent_requests', 'recent_clients', 'recent_background', 'evictions']) {
      const keepRecent = isLoaded && key !== 'recent_requests' ? 2 : 3;
      const arr = perf[key];
      if (Array.isArray(arr)) {
        const sliced = arr.length > keepRecent ? arr.slice(-keepRecent) : arr;
        if (arr.length > keepRecent) {
          perf[`${key}_total`] = arr.length;
        }
        if (key === 'recent_clients') {
          perf[key] = sliced.map((entry) => {
            if (typeof entry === 'object' && entry !== null && !Array.isArray(entry)) {
              const clientCopy = { ...entry };
              delete clientCopy.host_memory;
              return clientCopy;
            }
            return entry;
          });
        } else {
          perf[key] = sliced;
        }
      }
    }
    clone.performance = perf;
  }
  let serialized = JSON.stringify(clone);
  if (utf8Bytes(serialized) > MAX_INLINE_CHARS) {
    delete clone.performance;
    clone.inline_notice = 'status trimmed to stay inline (<8KiB)';
    serialized = JSON.stringify(clone);
  }
  return serialized;
}

function formatCompactWorkspacesJson(value: JsonValue): string {
  if (!Array.isArray(value) || value.length <= 2) {
    return JSON.stringify(value);
  }
  const manyWorkspaces = value.length > 8;
  const compacted = value.map((item) => {
    if (typeof item === 'object' && item !== null && !Array.isArray(item)) {
      const copy: Record<string, JsonValue> = { ...item };
      delete copy.policy;
      if (Array.isArray(copy.globs) && copy.globs.length > 8) {
        copy.globs_count = copy.globs.length;
        if (manyWorkspaces && typeof copy.managed_parent === 'string') {
          delete copy.globs;
          delete copy.default_excludes;
          delete copy.prewarm;
          delete copy.allow_worktrees;
          if (Array.isArray(copy.excludes) && copy.excludes.length === 0) {
            delete copy.excludes;
          }
        } else {
          copy.globs = copy.globs.slice(0, 6);
        }
      }
      return copy;
    }
    return item;
  });
  let serialized = JSON.stringify(compacted);
  let entries: JsonValue[] = compacted;
  if (utf8Bytes(serialized) > MAX_INLINE_CHARS) {
    entries = compacted.map((item) => {
      if (typeof item === 'object' && item !== null && !Array.isArray(item)) {
        const slim: Record<string, JsonValue> = { ...item };
        delete slim.policy;
        delete slim.default_excludes;
        delete slim.prewarm;
        delete slim.allow_worktrees;
        if (slim.managed_parent === null) {
          delete slim.managed_parent;
        }
        if (Array.isArray(slim.excludes)) {
          if (slim.excludes.length === 0) {
            delete slim.excludes;
          } else if (typeof slim.managed_parent === 'string') {
            slim.excludes_count = slim.excludes.length;
            delete slim.excludes;
          }
        }
        if (Array.isArray(slim.globs)) {
          if (typeof slim.globs_count !== 'number') {
            slim.globs_count = slim.globs.length;
          }
          delete slim.globs;
        }
        return slim;
      }
      return item;
    });
    serialized = JSON.stringify(entries);
  }
  if (utf8Bytes(serialized) > MAX_INLINE_CHARS) {
    const kept: JsonValue[] = [];
    let used = 160;
    for (const entry of entries) {
      const itemBytes = utf8Bytes(JSON.stringify(entry)) + 1;
      if (kept.length > 0 && used + itemBytes > MAX_INLINE_CHARS) {
        break;
      }
      kept.push(entry);
      used += itemBytes;
    }
    serialized = JSON.stringify({
      workspaces: kept,
      total_workspaces: entries.length,
      omitted: entries.length - kept.length,
      truncated: kept.length < entries.length,
      inline_notice: 'workspaces trimmed to stay inline (<8KiB)',
    });
  }
  return serialized;
}

export function parseWorkspacesProbeCount(value: JsonValue): number {
  if (Array.isArray(value)) {
    return value.length;
  }
  if (typeof value === 'object' && value !== null) {
    const workspaces = value.workspaces;
    if (Array.isArray(workspaces)) {
      if (value.total_workspaces === undefined) {
        return workspaces.length;
      }
      if (
        typeof value.total_workspaces === 'number' &&
        Number.isSafeInteger(value.total_workspaces) &&
        value.total_workspaces >= workspaces.length
      ) {
        return value.total_workspaces;
      }
    }
  }
  throw new Error(
    'Native workspace probe returned neither a workspace array nor a valid inline-trimmed workspace summary.',
  );
}

export function validateDaemonStatus(value: JsonValue): void {
  const status = recordValue(value, 'daemon status');
  const capabilities = recordValue(status.capabilities, 'daemon capabilities; update the daemon and reconnect at a safe boundary');
  if (integerValue(capabilities.schema, 'capability schema') < 3 ||
      capabilities.code_files !== true || capabilities.context_radius_max !== 100 ||
      capabilities.authorized_worktrees !== true || capabilities.read_pages !== true ||
      capabilities.request_tracing !== true || capabilities.trace_clock !== 'unix_ms' ||
      capabilities.source_cache !== 'nonblocking_root_cache') {
    throw new Error('Code Context daemon capabilities are outdated; update it and reconnect tools at a safe boundary.');
  }
}

export function compressLineNumbers(nums: readonly number[]): string {
  if (nums.length <= 2) {
    return nums.join(',');
  }
  const parts: string[] = [];
  let i = 0;
  while (i < nums.length) {
    const start = nums[i]!;
    let end = start;
    let j = i + 1;
    while (j < nums.length && nums[j] === end + 1) {
      end = nums[j]!;
      j += 1;
    }
    if (j - i >= 3) {
      parts.push(`${start}-${end}`);
      i = j;
    } else {
      parts.push(String(start));
      i += 1;
    }
  }
  return parts.join(',');
}

function formatSearch(value: JsonValue, includeFreshness = true, maxChars = MAX_INLINE_CHARS): string {
  const search = recordValue(value, 'search result');
  const matches = arrayValue(search.matches, 'search matches');
  const total = integerValue(search.total_matches, 'total_matches');
  let truncated = booleanValue(search.truncated, 'truncated');
  const bodyLines: string[] = [];
  let previousPath: string | undefined;
  let pendingLines: number[] = [];
  const flushPending = (): void => {
    if (previousPath !== undefined && pendingLines.length > 0) {
      bodyLines.push(`${previousPath}:${compressLineNumbers(pendingLines)}`);
      pendingLines = [];
    }
  };
  for (const [index, match] of matches.entries()) {
    const item = recordValue(match, `search match ${index}`);
    const path = stringValue(item.path, `search match ${index} path`);
    const line = integerValue(item.line, `search match ${index} line`, 1);
    if (item.text === undefined) {
      if (previousPath === path) {
        pendingLines.push(line);
      } else {
        flushPending();
        previousPath = path;
        pendingLines = [line];
      }
    } else {
      flushPending();
      const rawText = stringValue(item.text, `search match ${index} text`);
      const preview = rawText.length > 512 ? `${rawText.slice(0, 512)}...` : rawText;
      const text = ` ${preview}`;
      if (previousPath === path) {
        bodyLines.push(`:${line}${text}`);
      } else {
        bodyLines.push(`${path}:${line}${text}`);
        previousPath = path;
      }
    }
  }
  flushPending();
  const freshnessLine =
    includeFreshness && search.freshness !== undefined
      ? formatFreshness(search.freshness, total === 0)
      : undefined;
  const kept: string[] = [];
  let used = 64 + (freshnessLine ? utf8Bytes(freshnessLine) + 1 : 0);
  for (const line of bodyLines) {
    const lineBytes = utf8Bytes(line);
    if (kept.length > 0 && used + lineBytes + 1 > maxChars - 120) {
      truncated = true;
      break;
    }
    kept.push(line);
    used += lineBytes + 1;
  }
  const lines = [`matches=${total} truncated=${truncated}`];
  if (freshnessLine !== undefined) {
    lines.push(freshnessLine);
  }
  lines.push(...kept);
  if (kept.length < bodyLines.length) {
    lines.push(
      `... [${bodyLines.length - kept.length} more match line(s) omitted to stay inline (<8KiB); set max_matches_per_file or narrow paths]`,
    );
  }
  return lines.join('\n');
}

function formatContext(value: JsonValue, maxChars = MAX_INLINE_CHARS): string {
  const context = recordValue(value, 'context result');
  const searchVal = requiredValue(context, 'search', 'context result');
  const searchRec = recordValue(searchVal, 'search result');
  const total = integerValue(searchRec.total_matches, 'total_matches');
  const searchCap = Math.min(2_400, Math.max(1_000, Math.floor(maxChars * 0.35)));
  const search = formatSearch(searchVal, context.freshness === undefined, searchCap);
  const freshLine = context.freshness === undefined ? undefined : formatFreshness(context.freshness, total === 0);
  const notice = freshLine === undefined ? '' : `\n${freshLine}`;
  const snippetBudget = Math.max(1_500, maxChars - utf8Bytes(search) - utf8Bytes(notice) - 2);
  const snippets = formatSnippets(requiredValue(context, 'snippets', 'context result'), snippetBudget);
  return `${search}${notice}\n\n${snippets}`;
}

function formatFreshness(value: JsonValue, zeroMatches = false): string | undefined {
  const freshness = recordValue(value, 'search freshness');
  const basis = stringValue(freshness.basis, 'freshness basis');
  const check = stringValue(freshness.returned_file_check, 'returned_file_check');
  const verified = booleanValue(freshness.full_disk_verified, 'full_disk_verified');
  const notice = stringValue(freshness.notice, 'freshness notice');
  if (!zeroMatches && basis === 'watcher_snapshot' && !verified) {
    return undefined;
  }
  return zeroMatches
    ? `NOTICE freshness=${basis} returned_file_check=${check} full_disk_verified=${verified}: ${notice}`
    : `NOTICE freshness=${basis} returned_file_check=${check} full_disk_verified=${verified}`;
}

function formatSnippets(value: JsonValue, maxChars = MAX_INLINE_CHARS): string {
  const snippets = arrayValue(value, 'snippets');
  const validated: Array<{
    path: string;
    start: number;
    end: number;
    sha: string;
    notice?: string;
    rawLines: readonly JsonValue[];
    label: string;
  }> = [];
  for (const [index, snippet] of snippets.entries()) {
    const label = `snippet ${index}`;
    const item = recordValue(snippet, label);
    const path = stringValue(item.path, `${label} path`);
    const start = integerValue(item.start, `${label} start`, 1);
    const end = integerValue(item.end, `${label} end`, start);
    const sha = stringValue(item.sha256, `${label} sha256`);
    const notice = typeof item.notice === 'string' && item.notice.length > 0 ? item.notice : undefined;
    const rawLines = arrayValue(item.lines, `${label} lines`);
    if (rawLines.length !== end - start + 1) {
      throw new Error(
        `Invalid Code Context ${label}: expected ${end - start + 1} lines, received ${rawLines.length}.`,
      );
    }
    for (let lineIndex = 0; lineIndex < rawLines.length; lineIndex += 1) {
      if (typeof rawLines[lineIndex] !== 'string') {
        stringValue(rawLines[lineIndex], `${label} line ${lineIndex}`);
      }
    }
    validated.push({ path, start, end, sha, ...(notice ? { notice } : {}), rawLines, label });
  }
  if (validated.length === 0) {
    return 'snippets=0';
  }
  const formatLine = (rawLine: string, lineNum: number): string => {
    const boundedLine =
      rawLine.length > 2048 ? `${rawLine.slice(0, 2048)}... [truncated]` : rawLine;
    return `${lineNum}: ${boundedLine}`;
  };
  const output: string[] = [];
  const nextRanges: Array<{ path: string; start: number; end: number }> = [];
  let previousPath: string | undefined;
  let previousSha: string | undefined;
  let used = 0;
  const charLimit = Math.max(512, maxChars - 180);
  for (let i = 0; i < validated.length; i += 1) {
    const item = validated[i]!;
    const sameFileHeader = previousPath === item.path && previousSha === item.sha;
    const baseHeaderLen = utf8Bytes(item.path) + (sameFileHeader ? 16 : 88);
    const firstRaw = item.rawLines[0] as string | undefined;
    const firstLen = firstRaw !== undefined ? Math.min(utf8Bytes(firstRaw), 2064) + 8 : 0;
    if (output.length > 0 && used + baseHeaderLen + firstLen > charLimit) {
      for (let rest = i; rest < validated.length; rest += 1) {
        const rem = validated[rest]!;
        nextRanges.push({ path: rem.path, start: rem.start, end: rem.end });
      }
      break;
    }
    const displaySha = item.sha.length === 64 ? item.sha.slice(0, 12) : item.sha;
    // Pre-compute overlap elision BEFORE the charLimit budget loop so elided lines
    // do not consume inline budget or prematurely push unread lines into next_ranges.
    let elideStart = -1;
    let elideEnd = -1;
    let elideMarker: string | undefined;
    const overlapMatch = item.notice?.match(/OVERLAP_READ: lines (\d+)\.\.(\d+) already read/);
    if (overlapMatch) {
      const ovStart = Number(overlapMatch[1]);
      const ovEnd = Number(overlapMatch[2]);
      const ovLen = ovEnd - ovStart + 1;
      const totalLen = item.rawLines.length;
      if (ovStart === item.start && ovEnd === item.end && totalLen >= 6) {
        const keep = totalLen >= 30 ? 4 : totalLen >= 12 ? 3 : 2;
        if (totalLen > keep * 2) {
          elideStart = keep;
          elideEnd = totalLen - keep - 1;
          elideMarker = `... [${totalLen - keep * 2} unchanged lines (${item.start + keep}..${item.end - keep}) omitted on exact duplicate read; sha256=${displaySha} unchanged — reuse context] ...`;
        }
      } else if (
        ovLen >= 8 &&
        ovStart >= item.start &&
        ovEnd <= item.end &&
        totalLen === item.end - item.start + 1
      ) {
        const cutStart = ovStart - item.start + 2;
        const cutEnd = ovEnd - item.start - 2;
        if (cutEnd < totalLen && cutEnd >= cutStart && cutEnd - cutStart + 1 >= 4) {
          const omitted = cutEnd - cutStart + 1;
          elideStart = cutStart;
          elideEnd = cutEnd;
          elideMarker = `... [${omitted} unchanged lines (${item.start + cutStart}..${item.start + cutEnd}) already read; sha256=${displaySha} unchanged — reuse context] ...`;
        }
      }
    }
    const keptLines: string[] = [];
    let snippetChars = baseHeaderLen;
    let actualEnd = item.start - 1;
    for (let k = 0; k < item.rawLines.length; k += 1) {
      if (elideMarker !== undefined && k >= elideStart && k <= elideEnd) {
        if (k === elideStart) {
          const markerBytes = utf8Bytes(elideMarker);
          if ((output.length > 0 || keptLines.length > 0) && used + snippetChars + markerBytes + 1 > charLimit) {
            break;
          }
          snippetChars += markerBytes + 1;
          keptLines.push(elideMarker);
        }
        actualEnd = item.start + k;
        continue;
      }
      const formatted = formatLine(item.rawLines[k] as string, item.start + k);
      const formattedBytes = utf8Bytes(formatted);
      if (
        (output.length > 0 || keptLines.length > 0) &&
        used + snippetChars + formattedBytes + 1 > charLimit
      ) {
        break;
      }
      snippetChars += formattedBytes + 1;
      keptLines.push(formatted);
      actualEnd = item.start + k;
    }
    if (keptLines.length === 0 && item.rawLines.length > 0) {
      keptLines.push(formatLine(item.rawLines[0] as string, item.start));
      actualEnd = item.start;
    }
    const header = sameFileHeader
      ? `--- ${item.path}:${item.start}-${actualEnd}`
      : `--- ${item.path}:${item.start}-${actualEnd} sha256=${displaySha}`;
    previousPath = item.path;
    previousSha = item.sha;
    output.push(header);
    used += utf8Bytes(header) + 1;
    if (item.notice !== undefined) {
      const noticeLine = `NOTICE ${item.notice}`;
      output.push(noticeLine);
      used += utf8Bytes(noticeLine) + 1;
    }
    for (const line of keptLines) {
      output.push(line);
      used += utf8Bytes(line) + 1;
    }
    if (actualEnd < item.end) {
      nextRanges.push({ path: item.path, start: actualEnd + 1, end: item.end });
      for (let rest = i + 1; rest < validated.length; rest += 1) {
        const rem = validated[rest]!;
        nextRanges.push({ path: rem.path, start: rem.start, end: rem.end });
      }
      break;
    }
  }
  if (nextRanges.length > 0) {
    output.push(
      `... [inline budget reached (<8KiB); next_ranges=${JSON.stringify(nextRanges.slice(0, 8))}]`,
    );
  }
  return output.join('\n');
}

function recordValue(
  value: JsonValue | undefined,
  label: string,
): { [key: string]: JsonValue } {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    throw new Error(`Invalid Code Context ${label}: expected an object.`);
  }
  return value;
}

function arrayValue(value: JsonValue | undefined, label: string): JsonValue[] {
  if (!Array.isArray(value)) {
    throw new Error(`Invalid Code Context ${label}: expected an array.`);
  }
  return value;
}

function requiredValue(
  value: { [key: string]: JsonValue },
  key: string,
  label: string,
): JsonValue {
  if (!(key in value)) {
    throw new Error(`Invalid Code Context ${label}: missing ${key}.`);
  }
  return value[key] as JsonValue;
}

function stringValue(value: JsonValue | undefined, label: string): string {
  if (typeof value !== 'string') {
    throw new Error(`Invalid Code Context ${label}: expected a string.`);
  }
  return value;
}

function integerValue(value: JsonValue | undefined, label: string, minimum = 0): number {
  if (typeof value !== 'number' || !Number.isSafeInteger(value) || value < minimum) {
    throw new Error(
      `Invalid Code Context ${label}: expected an integer greater than or equal to ${minimum}.`,
    );
  }
  return value;
}

function booleanValue(value: JsonValue | undefined, label: string): boolean {
  if (typeof value !== 'boolean') {
    throw new Error(`Invalid Code Context ${label}: expected a boolean.`);
  }
  return value;
}
