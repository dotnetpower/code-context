use serde_json::Value;

#[derive(Clone, Copy, Debug)]
pub(crate) struct TokenRates {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
}

impl Default for TokenRates {
    fn default() -> Self {
        Self {
            input: 200.0e-6,
            cache_read: 10.0e-6,
            cache_write: 0.0,
            output: 1000.0e-6,
        }
    }
}

pub(crate) fn cold_prefix_rate(cache_write_tokens: u64, rates: TokenRates) -> f64 {
    if cache_write_tokens > 0 && rates.cache_write > 0.0 {
        rates.cache_write
    } else {
        rates.input
    }
}

pub(crate) fn extract_token_rates(usage: &Value, model: Option<&str>) -> TokenRates {
    let mut rates = model
        .filter(|m| !m.is_empty() && *m != "unknown" && *m != "-")
        .map(|m| rates_for_openai_or_generic(m, 0, 0))
        .unwrap_or_default();
    if let Some(details) = usage
        .get("copilotUsage")
        .and_then(|cu| cu.get("tokenDetails"))
        .and_then(Value::as_array)
    {
        for item in details {
            let batch = item
                .get("batchSize")
                .and_then(Value::as_f64)
                .unwrap_or(1_000_000.0);
            let cost_nano = item.get("costPerBatch").and_then(Value::as_f64).unwrap_or(0.0);
            if !batch.is_finite() || batch <= 0.0 || !cost_nano.is_finite() || cost_nano < 0.0 {
                continue;
            }
            let rate = (cost_nano / 1_000_000_000.0) / batch;
            if !rate.is_finite() || rate < 0.0 {
                continue;
            }
            match item.get("tokenType").and_then(Value::as_str) {
                Some("input") => rates.input = rate,
                Some("cache_read") => rates.cache_read = rate,
                Some("cache_write") => rates.cache_write = rate,
                Some("output") => rates.output = rate,
                _ => {}
            }
        }
    }
    rates
}

/// Computes Claude generation-aware rates and weights `ephemeral_1h` (2.0x) vs `ephemeral_5m` (1.25x) cache writes.
pub(crate) fn rates_for_claude_turn(
    model: &str,
    cw_total: u64,
    cw_5m: u64,
    cw_1h: u64,
    is_subagent: bool,
    prompt_tokens: u64,
) -> TokenRates {
    let lower = model.to_ascii_lowercase().replace('.', "-");
    let has = |id: &str| lower.contains(id);
    let (base_in, base_cr, base_out) = if lower.contains("opus-4-1")
        || lower.contains("opus-4-0")
        || lower.contains("opus-4-2025")
        || lower.contains("claude-3-opus")
    {
        (1500.0e-6, 150.0e-6, 7500.0e-6)
    } else if has("opus-5-5") || has("opus-5-6") {
        (400.0e-6, 20.0e-6, 2000.0e-6)
    } else if has("opus") {
        (500.0e-6, 50.0e-6, 2500.0e-6)
    } else if has("fable") || has("mythos") {
        if has("-5-2") {
            (800.0e-6, 20.0e-6, 4000.0e-6)
        } else if has("-5-1") {
            (1000.0e-6, 25.0e-6, 5000.0e-6)
        } else {
            (1000.0e-6, 100.0e-6, 5000.0e-6)
        }
    } else if has("haiku-5-5") {
        // Haiku 5.5 bills the whole request at 5x once the prompt (cache included) passes 100K.
        if prompt_tokens > 100_000 {
            (50.0e-6, 5.0e-6, 250.0e-6)
        } else {
            (10.0e-6, 1.0e-6, 50.0e-6)
        }
    } else if has("haiku") {
        (100.0e-6, 10.0e-6, 500.0e-6)
    } else if has("sonnet-5-5") || has("sonnet-5-6") || has("claude-5") {
        // Verified Copilot/Claude 5.x Sonnet tier: 0.05x cache_read, 1.25x/2.0x cache_write.
        (200.0e-6, 10.0e-6, 1000.0e-6)
    } else if has("sonnet-5") {
        (200.0e-6, 20.0e-6, 1000.0e-6)
    } else {
        (300.0e-6, 30.0e-6, 1500.0e-6)
    };

    let rate_5m = base_in * 1.25;
    let rate_1h = base_in * 2.0;
    let cache_write = if cw_5m > 0 || cw_1h > 0 {
        let accounted = cw_5m.saturating_add(cw_1h);
        let remainder = cw_total.saturating_sub(accounted);
        let rem_rate = if is_subagent { rate_5m } else { rate_1h };
        let denom = cw_total.max(accounted) as f64;
        if denom > 0.0 {
            ((cw_5m as f64) * rate_5m + (cw_1h as f64) * rate_1h + (remainder as f64) * rem_rate)
                / denom
        } else if cw_1h > 0 {
            rate_1h
        } else {
            rate_5m
        }
    } else {
        rate_5m
    };

    TokenRates {
        input: base_in,
        cache_read: base_cr,
        cache_write,
        output: base_out,
    }
}

/// Computes OpenAI / Codex / multi-model fallback rates including 2026 GPT-5.6+ (1.25x/2.5x write)
/// and GPT-6.1 Sol/Terra (0.05x read, 1.25x/2.5x write) pricing tiers.
pub(crate) fn rates_for_openai_or_generic(model: &str, cw_total: u64, cw_12h: u64) -> TokenRates {
    let lower = model.to_ascii_lowercase();
    if ["claude", "opus", "sonnet", "haiku", "fable", "mythos"].iter().any(|k| lower.contains(k)) {
        return rates_for_claude_turn(model, cw_total, cw_total, 0, false, 0);
    }
    if lower.contains("gpt-6") {
        let base_in = 200.0e-6;
        let cw_30m = base_in * 1.25;
        let cw_long = base_in * 2.5;
        let cw = weighted_write_rate(cw_total, cw_12h, cw_30m, cw_long);
        return TokenRates {
            input: base_in,
            cache_read: 10.0e-6, // 0.05x (95% discount on GPT-6.1 Sol/Terra)
            cache_write: cw,
            output: 1000.0e-6,
        };
    }
    if lower.starts_with("gpt-5.6") || lower.contains("gpt-5.6-") || lower.starts_with("gpt-5.7") {
        let base_in = if lower.contains("mini") || lower.contains("nano") || lower.contains("fast") {
            60.0e-6
        } else {
            250.0e-6
        };
        let cw_30m = base_in * 1.25;
        let cw_long = base_in * 2.5;
        let cw = weighted_write_rate(cw_total, cw_12h, cw_30m, cw_long);
        return TokenRates {
            input: base_in,
            cache_read: base_in * 0.10,
            cache_write: cw,
            output: base_in * 5.0,
        };
    }
    if lower.contains("codex-mini") || lower.contains("gpt-5-mini") || lower.contains("gpt-5-nano") {
        return TokenRates {
            input: 50.0e-6,
            cache_read: 5.0e-6,
            cache_write: 0.0,
            output: 200.0e-6,
        };
    }
    if lower.contains("gpt-5") || lower.contains("codex") {
        return TokenRates {
            input: 250.0e-6,
            cache_read: 25.0e-6, // 0.10x (90% discount)
            cache_write: 0.0,
            output: 1000.0e-6,
        };
    }
    if lower.contains("gpt-4.1") || lower.starts_with("o3") || lower.starts_with("o4-mini") {
        return TokenRates {
            input: 200.0e-6,
            cache_read: 50.0e-6, // 0.25x (75% discount)
            cache_write: 0.0,
            output: 800.0e-6,
        };
    }
    if lower.contains("gpt-4o") || lower.starts_with("o1") {
        return TokenRates {
            input: 250.0e-6,
            cache_read: 125.0e-6, // 0.50x (50% discount)
            cache_write: 0.0,
            output: 1000.0e-6,
        };
    }
    if lower.contains("gemini") {
        if lower.contains("flash") {
            return TokenRates {
                input: 50.0e-6,
                cache_read: 5.0e-6,
                cache_write: 0.0,
                output: 200.0e-6,
            };
        }
        if lower.contains("neon") {
            return TokenRates {
                input: 300.0e-6,
                cache_read: 15.0e-6, // 0.05x (95% implicit cache discount)
                cache_write: 0.0,
                output: 1500.0e-6,
            };
        }
        if lower.contains("hydrogen") {
            return TokenRates {
                input: 150.0e-6,
                cache_read: 7.5e-6, // 0.05x
                cache_write: 0.0,
                output: 750.0e-6,
            };
        }
        if lower.contains("carbon") || lower.contains("argon") || lower.contains("gemini-4") {
            return TokenRates {
                input: 200.0e-6,
                cache_read: 10.0e-6, // 0.05x
                cache_write: 0.0,
                output: 1000.0e-6,
            };
        }
    }
    TokenRates::default()
}

fn weighted_write_rate(cw_total: u64, cw_12h: u64, short_rate: f64, long_rate: f64) -> f64 {
    if cw_12h == 0 {
        return short_rate;
    }
    let total = cw_total.max(cw_12h);
    let short_tok = total.saturating_sub(cw_12h);
    ((short_tok as f64) * short_rate + (cw_12h as f64) * long_rate) / (total as f64)
}

/// Legacy GitHub Copilot monthly Premium Request model multiplier (for Pro 300 / Pro+ 1500 plans).
pub(crate) fn premium_request_multiplier(model: &str) -> f64 {
    let lower = model.to_ascii_lowercase();
    if lower == "gpt-4.1"
        || lower == "gpt-4o"
        || lower == "gpt-5-mini"
        || lower.starts_with("mai-code-1-flash")
        || lower.starts_with("mai-code-1.1-flash")
        || lower.starts_with("mai-code-2-flash")
    {
        return 0.0;
    }
    if lower.contains("opus") {
        return 3.0;
    }
    if lower.contains("haiku")
        || lower.contains("flash")
        || lower.contains("o4-mini")
        || lower.contains("codex-mini")
    {
        return 0.33;
    }
    1.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_4_family_rates_match_verified_billing_tiers() {
        let neon = rates_for_openai_or_generic("gemini-4-neon", 0, 0);
        assert!((neon.input - 300.0e-6).abs() < 1e-12);
        assert!((neon.cache_read - 15.0e-6).abs() < 1e-12);
        assert_eq!(neon.cache_write, 0.0);
        assert!((neon.output - 1500.0e-6).abs() < 1e-12);

        let carbon = rates_for_openai_or_generic("gemini-4-carbon", 0, 0);
        assert!((carbon.input - 200.0e-6).abs() < 1e-12);
        assert!((carbon.cache_read - 10.0e-6).abs() < 1e-12);
        assert!((carbon.output - 1000.0e-6).abs() < 1e-12);

        let hydrogen = rates_for_openai_or_generic("gemini-4-hydrogen", 0, 0);
        assert!((hydrogen.input - 150.0e-6).abs() < 1e-12);
        assert!((hydrogen.cache_read - 7.5e-6).abs() < 1e-12);
        assert!((hydrogen.output - 750.0e-6).abs() < 1e-12);

        let flash = rates_for_openai_or_generic("gemini-3.8-flash", 0, 0);
        assert!((flash.input - 50.0e-6).abs() < 1e-12);

        let s55 = rates_for_claude_turn("claude-sonnet-5.5", 10_000, 10_000, 0, false, 10_000);
        assert!((s55.input - 200.0e-6).abs() < 1e-12);
        assert!((s55.cache_read - 10.0e-6).abs() < 1e-12);
        assert!((s55.cache_write - 250.0e-6).abs() < 1e-12);
        assert!((s55.output - 1000.0e-6).abs() < 1e-12);

        // List prices per MTok (input, 5m write, cache read, output), at 100 AIC per dollar.
        for (model, prompt, usd) in [
            ("claude-opus-5-6", 0, [4.0, 5.0, 0.20, 20.0]),
            ("claude-opus-5-5", 0, [4.0, 5.0, 0.20, 20.0]),
            ("claude-opus-4-7", 0, [5.0, 6.25, 0.50, 25.0]),
            ("claude-opus-4-1", 0, [15.0, 18.75, 1.50, 75.0]),
            ("claude-fable-5-2", 0, [8.0, 10.0, 0.20, 40.0]),
            ("claude-fable-5-1", 0, [10.0, 12.5, 0.25, 50.0]),
            ("claude-sonnet-5-6", 0, [2.0, 2.5, 0.10, 10.0]),
            ("claude-sonnet-5", 0, [2.0, 2.5, 0.20, 10.0]),
            ("claude-sonnet-4-6", 0, [3.0, 3.75, 0.30, 15.0]),
            ("claude-haiku-5-5", 100_000, [0.10, 0.125, 0.01, 0.50]),
            ("claude-haiku-5-5", 100_001, [0.50, 0.625, 0.05, 2.50]),
            ("claude-haiku-4-5-20251001", 0, [1.0, 1.25, 0.10, 5.0]),
        ] {
            let r = rates_for_claude_turn(model, 1, 1, 0, false, prompt);
            for (got, want) in [r.input, r.cache_write, r.cache_read, r.output].into_iter().zip(usd) {
                assert!((got * 1e4 - want).abs() < 1e-9, "{model}: {} != {want}", got * 1e4);
            }
        }
    }
}
