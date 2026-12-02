import type { ClientTrace } from './daemonClient.js';
import type { JsonValue } from './types.js';
import type { Outcome } from './usage.js';

export type LogLevel = 'info' | 'warn' | 'error';

const MAX_SINGLE_LINE_CHARS = 4_096;
const MAX_LOG_DETAIL_DEPTH = 12;

function isUnsafeLogChar(code: number): boolean {
  return (
    code < 32 ||
    code === 127 ||
    code === 0x061c ||
    code === 0x200e ||
    code === 0x200f ||
    (code >= 0x202a && code <= 0x202e) ||
    (code >= 0x2066 && code <= 0x2069)
  );
}

export function singleLine(value: string): string {
  const truncated = value.length > MAX_SINGLE_LINE_CHARS;
  const bounded = truncated ? value.slice(0, MAX_SINGLE_LINE_CHARS) : value;
  let firstControl = -1;
  for (let index = 0; index < bounded.length; index += 1) {
    if (isUnsafeLogChar(bounded.charCodeAt(index))) {
      firstControl = index;
      break;
    }
  }
  if (firstControl < 0) {
    return truncated ? `${bounded}...` : bounded;
  }
  let out = bounded.slice(0, firstControl);
  let last = firstControl;
  for (let index = firstControl; index < bounded.length; index += 1) {
    const code = bounded.charCodeAt(index);
    if (isUnsafeLogChar(code)) {
      if (index > last) {
        out += bounded.slice(last, index);
      }
      out += code === 10 ? '\\n' : code === 13 ? '\\r' : code === 9 ? '\\t' : '?';
      last = index + 1;
    }
  }
  if (last < bounded.length) {
    out += bounded.slice(last);
  }
  return truncated ? `${out}...` : out;
}

/** Native calls slower than this get a warn log and an in-band transport hint. */
export const SLOW_CALL_MS = 5_000;

export function slowCallNotice(trace: ClientTrace): string | undefined {
  if (!(trace.total_ms >= SLOW_CALL_MS)) { return undefined; }
  const daemon = trace.daemon;
  const daemonMs = typeof daemon === 'object' && daemon !== null && !Array.isArray(daemon)
    && typeof daemon.execute_ms === 'number' ? ` daemon=${Math.round(daemon.execute_ms)}ms` : '';
  const root = typeof trace.root === 'string' ? ` --root ${singleLine(trace.root)}` : '';
  return `CCTX_SLOW ${typeof trace.operation === 'string' ? trace.operation : 'call'} took ${(trace.total_ms / 1000).toFixed(1)}s `
    + `(prepare=${Math.round(trace.prepare_ms)}ms queue=${Math.round(trace.queue_ms)}ms ipc=${Math.round(trace.ipc_ms)}ms${daemonMs}). `
    + `If native calls keep stalling, use code-context-code_* MCP tools or \`cctx --backend shared${root}\`; do not poll or repeat this call.`;
}

export function outcomeLevel(outcome: Outcome): LogLevel {
  if (outcome === 'system_error') { return 'error'; }
  return outcome === 'policy_denied' || outcome === 'invalid_request' ? 'warn' : 'info';
}

export function formatTrace(trace: ClientTrace, reason?: string): string {
  const milliseconds = (value: number): string => `${value.toFixed(3)}ms`;
  const parts = [
    `${typeof trace.operation === 'string' ? trace.operation : 'unknown operation'} ${typeof trace.outcome === 'string' ? trace.outcome : trace.success ? 'success' : 'system_error'}`,
    `total=${milliseconds(trace.total_ms)}`,
    `prepare=${milliseconds(trace.prepare_ms)}`,
    `queue=${milliseconds(trace.queue_ms)}`,
    `ipc=${milliseconds(trace.ipc_ms)}`,
    `format=${milliseconds(trace.serialize_ms)}`,
  ];
  const daemon = trace.daemon;
  if (typeof daemon === 'object' && daemon !== null && !Array.isArray(daemon)) {
    if (typeof daemon.execute_ms === 'number') {
      parts.push(`daemon=${milliseconds(daemon.execute_ms)}`);
    }
    if (typeof daemon.daemon_request_id === 'number') {
      parts.push(`request=${daemon.daemon_request_id}`);
    }
  }
  parts.push(`root=${singleLine(typeof trace.root === 'string' ? trace.root : '-')}`,
    `trace=${singleLine(trace.trace_id)}`);
  if (reason) { parts.push(`reason=${singleLine(reason)}`); }
  return parts.join(' ');
}

export function formatLogDetails(title: string, value: JsonValue): string {
  const lines = [singleLine(title)];
  let omitted = false;
  const visit = (path: string, entry: JsonValue, depth: number): void => {
    if (lines.length >= 256) { omitted = true; return; }
    if (depth > MAX_LOG_DETAIL_DEPTH) {
      lines.push(`${path}: <max depth reached>`);
      return;
    }
    if (Array.isArray(entry)) {
      lines.push(`${path}: ${entry.length} item(s)`);
      entry.forEach((item, index) => { visit(`${path}[${index}]`, item, depth + 1); });
    } else if (typeof entry === 'object' && entry !== null) {
      const fields = Object.entries(entry);
      if (fields.length === 0) { lines.push(`${path}: (empty)`); }
      for (const [key, item] of fields) { visit(path ? `${path}.${singleLine(key)}` : singleLine(key), item, depth + 1); }
    } else {
      lines.push(`${path}: ${entry === null ? 'not available' : singleLine(String(entry))}`);
    }
  };
  visit('', value, 0);
  if (omitted) { lines.push('Additional fields omitted from this log view (256-line limit); use code_status for the complete structured result.'); }
  return lines.join('\n');
}
