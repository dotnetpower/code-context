//! Pure-Rust IPC framing, JSON-RPC 2.0 validation & rate-limiting kernels for `code-context`.
//!
//! Provides length-prefixed frame validation, header decoding, magic prefix checks,
//! JSON-RPC 2.0 envelope & batch bounds, unknown-operation metric cardinality capping,
//! fixed-state token-bucket burst limiting, and Slowloris idle deadline checks.
#![deny(clippy::all)]

use serde_json::Value;

pub const FRAMED_JSON_MAGIC: &[u8] = b"CCTXJ1\n";
pub const NATIVE_BRIDGE_READY: &[u8] = b"CCTXN1\n";
pub const MAX_JSONRPC_BATCH: usize = 32;

#[inline]
#[must_use]
pub fn remaining_frame_budget(max_frame: u64, used_bytes: u64) -> u64 {
    max_frame.saturating_sub(used_bytes)
}

#[inline]
#[must_use]
pub fn clamp_batch_limit(count: u64, min_batch: u64, max_batch: u64) -> u64 {
    if min_batch <= max_batch {
        count.clamp(min_batch, max_batch)
    } else {
        count.clamp(max_batch, min_batch)
    }
}

#[inline]
#[must_use]
pub fn normalize_rpc_method(method: &str) -> String {
    method.trim().to_lowercase()
}

/// Validates that an IPC frame payload length is non-zero and strictly within `max_bytes`.
#[inline]
#[must_use]
pub fn validate_frame_length(frame_bytes: usize, max_bytes: usize) -> bool {
    frame_bytes > 0 && frame_bytes <= max_bytes
}

/// Decodes a 4-byte big-endian framed length prefix and verifies it fits within `max_bytes`.
#[inline]
#[must_use]
pub fn decode_be_frame_len(header: &[u8], max_bytes: usize) -> Option<usize> {
    if header.len() < 4 {
        return None;
    }
    let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    validate_frame_length(len, max_bytes).then_some(len)
}

/// Verifies known protocol framing magic prefixes (`CCTXJ1\n` or `CCTXN1\n`).
#[inline]
#[must_use]
pub fn is_valid_frame_magic(prefix: &[u8]) -> bool {
    prefix == FRAMED_JSON_MAGIC || prefix == NATIVE_BRIDGE_READY
}

/// Validates a JSON-RPC 2.0 request object (`jsonrpc == "2.0"`, non-empty safe `method`).
#[must_use]
pub fn validate_jsonrpc_envelope(req: &Value) -> bool {
    let Some(obj) = req.as_object() else {
        return false;
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return false;
    }
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return false;
    };
    is_safe_rpc_method(method)
}

/// Returns `true` iff an RPC method name is non-empty, `<= 128` bytes, and free of control/NUL chars.
#[inline]
#[must_use]
pub fn is_safe_rpc_method(method: &str) -> bool {
    !method.is_empty()
        && method.len() <= 128
        && !method.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

/// Validates JSON-RPC batch cardinality (`1..=MAX_JSONRPC_BATCH`).
#[inline]
#[must_use]
pub fn is_valid_jsonrpc_batch_len(len: usize) -> bool {
    len > 0 && len <= clamp_batch_limit(len as u64, 1, MAX_JSONRPC_BATCH as u64) as usize
        && len <= MAX_JSONRPC_BATCH
}

/// Normalizes RPC operation names for metric buckets to prevent unbounded cardinality OOM.
#[must_use]
pub fn normalize_metric_op_name(raw_op: &str) -> &'static str {
    match normalize_rpc_method(raw_op).as_str() {
        "ping" => "ping",
        "code_files" => "code_files",
        "code_grep" => "code_grep",
        "code_context" => "code_context",
        "code_read" => "code_read",
        "code_status" => "code_status",
        "code_sync" => "code_sync",
        "code_workspaces" => "code_workspaces",
        "code_trace" => "code_trace",
        "code_usage" => "code_usage",
        "code_warm_hint" => "code_warm_hint",
        "code_bpe_status" => "code_bpe_status",
        "code_bpe_build" => "code_bpe_build",
        "code_bpe_audit" => "code_bpe_audit",
        "code_daemon_summary" => "code_daemon_summary",
        "code_prepare" => "code_prepare",
        "code_refresh" => "code_refresh",
        _ => "unknown_other",
    }
}

/// Returns `true` if a connection has exceeded the Slowloris idle deadline.
#[inline]
#[must_use]
pub fn is_idle_expired(last_activity_ms: u64, now_ms: u64, max_idle_ms: u64) -> bool {
    now_ms.saturating_sub(last_activity_ms) >= max_idle_ms
}

/// Returns `true` if consecutive protocol errors warrant closing the connection.
#[inline]
#[must_use]
pub fn should_close_on_protocol_errors(consecutive_errors: u32, max_errors: u32) -> bool {
    consecutive_errors >= max_errors.max(1)
}

/// Fixed-state O(1) integer token bucket rate limiter for IPC burst protection.
#[derive(Clone, Debug)]
pub struct TokenBucket {
    capacity: u64,
    tokens: u64,
    refill_per_sec: u64,
    last_refill_ms: u64,
}

impl TokenBucket {
    #[must_use]
    pub const fn new(capacity: u64, refill_per_sec: u64, now_ms: u64) -> Self {
        let cap = if capacity == 0 { 1 } else { capacity };
        Self {
            capacity: cap,
            tokens: cap,
            refill_per_sec,
            last_refill_ms: now_ms,
        }
    }

    pub fn try_acquire(&mut self, cost: u64, now_ms: u64) -> bool {
        let elapsed_ms = now_ms.saturating_sub(self.last_refill_ms);
        if elapsed_ms > 0 && self.refill_per_sec > 0 {
            let added = elapsed_ms.saturating_mul(self.refill_per_sec) / 1_000;
            if added > 0 {
                self.tokens = self.tokens.saturating_add(added).min(self.capacity);
                self.last_refill_ms = now_ms;
            }
        }
        if cost <= self.tokens {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }

    #[must_use]
    pub fn available(&self) -> u64 {
        self.tokens
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_module_invariants() {
        assert_eq!(remaining_frame_budget(1024, 256), 768);
        assert_eq!(remaining_frame_budget(1024, 2048), 0);
        assert_eq!(clamp_batch_limit(0, 1, 64), 1);
        assert_eq!(clamp_batch_limit(999, 1, 64), 64);
        assert_eq!(normalize_rpc_method("  Tools/Call  "), "tools/call");

        assert!(validate_frame_length(512, 1024));
        assert!(!validate_frame_length(0, 1024));
        assert!(!validate_frame_length(2048, 1024));
        assert_eq!(decode_be_frame_len(&[0, 0, 1, 0], 1024), Some(256));
        assert_eq!(decode_be_frame_len(&[0, 1, 0, 0], 1024), None);
        assert!(is_valid_frame_magic(FRAMED_JSON_MAGIC));
        assert!(!is_valid_frame_magic(b"HTTP/1.1\n"));
        assert!(validate_jsonrpc_envelope(&json!({"jsonrpc": "2.0", "method": "tools/call"})));
        assert!(!validate_jsonrpc_envelope(&json!({"jsonrpc": "1.0", "method": "tools/call"})));
        assert!(!validate_jsonrpc_envelope(&json!({"jsonrpc": "2.0", "method": "bad\nmethod"})));
        assert_eq!(normalize_metric_op_name("code_grep"), "code_grep");
        assert_eq!(normalize_metric_op_name("random_unbounded_op_12345"), "unknown_other");
        assert!(is_idle_expired(1000, 6000, 5000));
        assert!(should_close_on_protocol_errors(5, 5));

        let mut tb = TokenBucket::new(3, 2, 1000);
        assert!(tb.try_acquire(2, 1000));
        assert!(tb.try_acquire(1, 1000));
        assert!(!tb.try_acquire(1, 1000));
        assert!(tb.try_acquire(1, 2000));
    }
}
