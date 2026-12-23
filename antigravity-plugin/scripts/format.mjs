function formatNotice(notice) {
  if (typeof notice !== 'string' || !notice.trim()) return null;
  if (notice.startsWith('EOF: total_lines=')) return null;
  return `! ${notice}`;
}

function formatSnippet(snippet) {
  const path = snippet.path ?? 'unknown';
  const lines = Array.isArray(snippet.lines) ? snippet.lines : [];
  const start = Number.isInteger(snippet.start) ? snippet.start : 1;
  const end = Number.isInteger(snippet.end) ? snippet.end : start + Math.max(lines.length - 1, 0);
  const out = [`=== ${path}:${start}-${end} ===`];
  for (const line of lines) {
    out.push(String(line));
  }
  const notice = formatNotice(snippet.notice);
  if (notice) out.push(notice);
  return out.join('\n');
}

function formatNextRanges(ranges) {
  if (!Array.isArray(ranges) || ranges.length === 0) return null;
  const items = ranges
    .filter((r) => r && typeof r.path === 'string')
    .map((r) => `${r.path}:${r.start ?? 1}-${r.end ?? ''}`);
  return items.length ? `next_ranges: ${items.join(', ')}` : null;
}

/**
 * Losslessly groups file paths that share a common directory prefix when >= 2 files
 * belong to the same non-root directory (e.g. `src/probe/: mod.rs, log_probe.rs`),
 * saving ~35-60% tokens on deep directory trees while keeping singleton paths flat.
 */
export function compactFilePaths(paths) {
  if (!Array.isArray(paths) || paths.length === 0) return [];
  const groups = new Map();
  const order = [];
  for (const raw of paths) {
    if (typeof raw !== 'string' || !raw) continue;
    const slash = raw.lastIndexOf('/');
    const dir = slash > 0 ? raw.slice(0, slash) : '';
    const base = slash > 0 ? raw.slice(slash + 1) : raw;
    if (!groups.has(dir)) {
      groups.set(dir, []);
      order.push(dir);
    }
    groups.get(dir).push({ raw, base });
  }
  const out = [];
  for (const dir of order) {
    const items = groups.get(dir);
    const hasComma = items.some((item) => item.base.includes(','));
    if (dir && items.length >= 2 && !hasComma) {
      out.push(`${dir}/: ${items.map((item) => item.base).join(', ')}`);
    } else {
      for (const item of items) {
        out.push(item.raw);
      }
    }
  }
  return out;
}

/**
 * Converts verbose JSON payloads from `cctx shared-mcp` into compact, LLM-native plain text
 * without JSON string escaping (`\"`, `\\`, `","`), redundant `sha256` hashes, boilerplate
 * `freshness` objects, or `CCTX_TRACE` text footers.
 *
 * Returns `{ changed, content }` where `content` is the updated MCP content array.
 */
export function compactToolResult(toolName, result) {
  if (!result || result.isError || !Array.isArray(result.content) || result.content.length === 0) {
    return { changed: false, content: result?.content ?? [] };
  }
  if (!['code_read', 'code_context', 'code_grep', 'code_files'].includes(toolName)) {
    return { changed: false, content: result.content };
  }
  const firstText = result.content.find((item) => item?.type === 'text' && typeof item.text === 'string');
  if (!firstText) {
    return { changed: false, content: result.content };
  }

  let data;
  try {
    data = JSON.parse(firstText.text);
  } catch {
    return { changed: false, content: result.content };
  }

  let formatted = null;

  if (toolName === 'code_files' && data && typeof data === 'object' && Array.isArray(data.paths)) {
    const out = compactFilePaths(data.paths);
    if (data.truncated) {
      out.push(`... (${data.total_matches ?? data.paths.length} total, truncated)`);
    }
    if (data.inline_notice) out.push(`! ${data.inline_notice}`);
    if (data.freshness?.notice && data.freshness.notice !== 'ok'
        && !data.freshness.notice.startsWith('Verify edits w/')) {
      out.push(`! ${data.freshness.notice}`);
    }
    formatted = out.join('\n') || '(0 matching files)';
  } else if (toolName === 'code_grep' && data && typeof data === 'object' && Array.isArray(data.matches)) {
    const byFile = new Map();
    for (const match of data.matches) {
      if (!match || typeof match.path !== 'string') continue;
      let list = byFile.get(match.path);
      if (!list) {
        list = [];
        byFile.set(match.path, list);
      }
      list.push(`${match.line ?? '?'}: ${match.text ?? ''}`);
    }
    const out = [];
    for (const [path, items] of byFile.entries()) {
      out.push(`=== ${path} ===`);
      out.push(...items);
    }
    if (data.truncated) {
      out.push(`... (${data.total_matches ?? data.matches.length} total, truncated)`);
    }
    if (data.inline_notice) out.push(`! ${data.inline_notice}`);
    formatted = out.join('\n') || '(0 matches)';
  } else if (Array.isArray(data) && (data.length === 0 || (data[0] && typeof data[0] === 'object' && 'lines' in data[0]))) {
    formatted = data.length ? data.map(formatSnippet).join('\n') : '(empty)';
  } else if (data && typeof data === 'object' && Array.isArray(data.snippets)) {
    const out = [];
    if (data.inline_notice) out.push(`! ${data.inline_notice}`);
    const covered = data.snippets.map((s) => ({
      path: s.path,
      start: Number.isInteger(s.start) ? s.start : 1,
      end: Number.isInteger(s.end) ? s.end : (Number.isInteger(s.start) ? s.start : 1) + Math.max((s.lines?.length ?? 1) - 1, 0),
    }));
    for (const snippet of data.snippets) {
      out.push(formatSnippet(snippet));
    }
    if (Array.isArray(data.search?.matches) && data.search.matches.length) {
      const uncovered = data.search.matches.filter((m) =>
        m && typeof m.path === 'string' && !covered.some((c) => c.path === m.path && m.line >= c.start && m.line <= c.end));
      if (uncovered.length) {
        out.push(`other_matches: ${uncovered.map((m) => `${m.path}:${m.line}`).join(', ')}`);
      }
    }
    if (data.search?.truncated) {
      out.push(`... (${data.search.total_matches ?? data.search.matches?.length ?? 0} total matches, truncated)`);
    }
    const nextRanges = formatNextRanges(data.next_ranges);
    if (nextRanges) out.push(nextRanges);
    formatted = out.join('\n') || '(0 matches)';
  }

  if (formatted === null) {
    return { changed: false, content: result.content };
  }

  // Hard ceiling safely below Antigravity's ~10 KiB (10,240 B) MCP offload threshold
  // so the host never chops out the middle of a response and offloads it to disk.
  const MAX_SAFE_WIRE_BYTES = 9_600;
  if (Buffer.byteLength(formatted, 'utf8') > MAX_SAFE_WIRE_BYTES) {
    const lines = formatted.split('\n');
    const baseSuffix = '\n! wire cap (<9.6KiB): tail trimmed to avoid host offload; keep total <=150L/call, use symbol="...", or 1 bounded read_file (<=400L) after outline.';
    const maxSuffixBytes = Buffer.byteLength(baseSuffix, 'utf8') + 180;
    const limit = MAX_SAFE_WIRE_BYTES - maxSuffixBytes;
    const kept = [];
    let used = 0;
    let cutIdx = lines.length;
    for (let i = 0; i < lines.length; i += 1) {
      const line = lines[i];
      const add = Buffer.byteLength(line, 'utf8') + (kept.length ? 1 : 0);
      if (used + add > limit) {
        cutIdx = i;
        break;
      }
      kept.push(line);
      used += add;
    }
    const omittedHeaders = [];
    for (let i = cutIdx; i < lines.length; i += 1) {
      const m = /^=== ([^=]+?) ===$/.exec(lines[i]);
      if (m) omittedHeaders.push(m[1].trim());
    }
    let suffix = baseSuffix;
    if (omittedHeaders.length > 0) {
      const shown = omittedHeaders.slice(0, 3).join(', ');
      const extra = omittedHeaders.length > 3 ? ` (+${omittedHeaders.length - 3})` : '';
      const candidate = `\n! wire cap (<9.6KiB): omitted [${shown}${extra}]; keep total <=150L/call, use symbol="...", or 1 bounded read_file (<=400L) after outline.`;
      if (Buffer.byteLength(kept.join('\n'), 'utf8') + Buffer.byteLength(candidate, 'utf8') <= MAX_SAFE_WIRE_BYTES) {
        suffix = candidate;
      }
    }
    formatted = `${kept.join('\n')}${suffix}`;
  }

  const nonText = result.content.filter((item) => item?.type !== 'text');
  const nextContent = [{ type: 'text', text: formatted }, ...nonText];
  return { changed: true, content: nextContent };
}
