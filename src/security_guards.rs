//! Pure-Rust security & boundary guard kernels for `code-context`.
//!
//! Provides SSRF IPv4/IPv6/CGNAT/metadata classification, HTTP URL/redirect guards,
//! SVG/XML entity & XXE detection, image pixel bomb & ZIP compression-ratio guards,
//! archive path traversal / Windows device-name filtering, Unicode BIDI sanitization,
//! JSON nesting depth checks, sensitive-key detection, and shell limit clamping.
#![deny(clippy::all)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[inline]
#[must_use]
pub fn normalize_identifier_lower(raw: &str) -> String {
    raw.trim().to_lowercase()
}

#[inline]
#[must_use]
pub fn clamp_timeout_secs(secs: u64, min_secs: u64, max_secs: u64) -> u64 {
    if min_secs <= max_secs {
        secs.clamp(min_secs, max_secs)
    } else {
        secs.clamp(max_secs, min_secs)
    }
}

#[inline]
#[must_use]
pub fn remaining_depth_budget(max_depth: u64, current_depth: u64) -> u64 {
    max_depth.saturating_sub(current_depth)
}

/// Returns `true` if `ip` is non-public (loopback, RFC1918 private, CGNAT `100.64/10`,
/// link-local/cloud metadata `169.254/16`, unspecified, broadcast, multicast, benchmark/doc,
/// or IPv6 ULA/link-local/IPv4-mapped private).
#[must_use]
pub fn is_blocked_ssrf_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ssrf_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ssrf_ipv6(v6),
    }
}

#[inline]
#[must_use]
pub fn is_blocked_ssrf_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_unspecified()
        || (a == 100 && (64..=127).contains(&b)) // RFC 6598 CGNAT 100.64.0.0/10
        || a == 0 // 0.0.0.0/8 "this network"
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 192 && b == 0 && c == 2) // TEST-NET-1
        || (a == 198 && (b == 18 || b == 19)) // Benchmarking 198.18.0.0/15
        || (a == 198 && b == 51 && c == 100) // TEST-NET-2
        || (a == 203 && b == 0 && c == 113) // TEST-NET-3
        || a >= 240 // Reserved / Future use
}

#[inline]
#[must_use]
pub fn is_blocked_ssrf_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return is_blocked_ssrf_ipv4(mapped);
    }
    let segs = v6.segments();
    // IPv4-compatible IPv6 (::a.b.c.d)
    if segs[0] == 0
        && segs[1] == 0
        && segs[2] == 0
        && segs[3] == 0
        && segs[4] == 0
        && segs[5] == 0
        && !(segs[6] == 0 && (segs[7] == 0 || segs[7] == 1))
    {
        let v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        if is_blocked_ssrf_ipv4(v4) {
            return true;
        }
    }
    // 6to4 (2002::/16) embeds IPv4 in segs[1..=2]
    if segs[0] == 0x2002 {
        return true;
    }
    let first = segs[0];
    v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        || (first & 0xfe00) == 0xfc00 // fc00::/7 Unique Local Address (ULA)
        || (first & 0xffc0) == 0xfe80 // fe80::/10 Link-Local
        || (first & 0xffc0) == 0xfec0 // fec0::/10 deprecated Site-Local
        || (segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0) // Discard-Only 100::/64
        || (segs[0] == 0x0064 && segs[1] == 0xff9b) // NAT64 64:ff9b::/96 & 64:ff9b:1::/48
        || (segs[0] == 0x2001 && segs[1] == 0) // Teredo 2001:0000::/32
        || (segs[0] == 0x2001 && segs[1] == 0x0002 && segs[2] == 0) // Benchmarking 2001:2::/48
        || (segs[0] == 0x2001 && segs[1] == 0x0db8) // Documentation 2001:db8::/32
}

/// Parses an IP literal string (optionally bracketed `[::1]` or zone-stripped) and classifies SSRF risk.
/// Empty or unparseable strings fail closed (`true`).
#[must_use]
pub fn is_blocked_ssrf_ip_str(raw: &str) -> bool {
    let trimmed = raw.trim().trim_start_matches('[').trim_end_matches(']');
    let without_zone = trimmed.split('%').next().unwrap_or("");
    if without_zone.is_empty() {
        return true;
    }
    match without_zone.parse::<IpAddr>() {
        Ok(ip) => is_blocked_ssrf_ip(ip),
        Err(_) => true,
    }
}

/// Validates that a URL uses only `http://` or `https://`, has a non-empty host,
/// contains no whitespace/control/NUL characters, and embeds no `user:pass@` authority.
#[must_use]
pub fn validate_http_url_safe(url: &str) -> bool {
    if url.is_empty()
        || url.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || url.chars().any(|c| matches!(c as u32, 0x80..=0x9f))
    {
        return false;
    }
    let lower = normalize_identifier_lower(url);
    let rest = if let Some(r) = lower.strip_prefix("https://") {
        r
    } else if let Some(r) = lower.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    !(authority.is_empty()
        || authority.contains('@')
        || authority.contains('\\')
        || authority.starts_with(':'))
}

/// Returns `true` when `Authorization` / `Cookie` headers must be stripped on HTTP redirect.
#[inline]
#[must_use]
pub fn should_strip_auth_on_redirect(
    from_scheme: &str,
    from_host: &str,
    to_scheme: &str,
    to_host: &str,
    redirect_hop: u32,
    max_hops: u32,
) -> bool {
    if redirect_hop >= max_hops {
        return true;
    }
    let fs = normalize_identifier_lower(from_scheme);
    let ts = normalize_identifier_lower(to_scheme);
    let fh = normalize_identifier_lower(from_host);
    let th = normalize_identifier_lower(to_host);
    fh != th || (fs == "https" && ts != "https")
}

/// Scans SVG/XML markup for XXE (`<!ENTITY`, `<!DOCTYPE`), inline scripts, event handlers, or `file://` hrefs.
#[must_use]
pub fn detect_svg_security_threat(svg_text: &str) -> bool {
    let lower = svg_text.to_ascii_lowercase();
    let compact: String = lower.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    lower.contains("<!entity")
        || lower.contains("<!doctype")
        || lower.contains("<script")
        || lower.contains("<foreignobject")
        || lower.contains("<iframe")
        || lower.contains("<embed")
        || lower.contains("<object")
        || compact.contains("javascript:")
        || compact.contains("data:text/html")
        || compact.contains("data:image/svg")
        || compact.contains("onload=")
        || compact.contains("onerror=")
        || compact.contains("onclick=")
        || compact.contains("onmouseover=")
        || compact.contains("onfocus=")
        || compact.contains("onbegin=")
        || compact.contains("onanimationstart=")
        || compact.contains("ontoggle=")
        || compact.contains("file://")
}

/// Overflow-safe image decompression/pixel bomb detector.
#[inline]
#[must_use]
pub fn is_image_pixel_bomb(width: u32, height: u32, max_dim: u32, max_pixels: u64) -> bool {
    if width == 0 || height == 0 || width > max_dim || height > max_dim {
        return true;
    }
    u64::from(width)
        .checked_mul(u64::from(height))
        .is_none_or(|pixels| pixels > max_pixels)
}

/// Detects XML billion-laughs / entity expansion bombs (`<!ENTITY` declarations or excessive `&ref;` count).
#[must_use]
pub fn detect_xml_entity_bomb(xml_text: &str, max_entities: usize) -> bool {
    if xml_text.to_ascii_lowercase().contains("<!entity") {
        return true;
    }
    let bytes = xml_text.as_bytes();
    let mut entity_count = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let mut j = i + 1;
            while j < bytes.len() && j < i + 32 && bytes[j] != b';' && bytes[j] != b'&' && !bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b';' && j > i + 1 {
                entity_count += 1;
                if entity_count > max_entities {
                    return true;
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    false
}

/// Overflow- and zero-division-safe ZIP entry compression ratio & max-size guard.
#[inline]
#[must_use]
pub fn is_zip_bomb_ratio(
    compressed_bytes: u64,
    uncompressed_bytes: u64,
    max_entry_bytes: u64,
    max_ratio: u64,
) -> bool {
    if uncompressed_bytes > max_entry_bytes {
        return true;
    }
    if compressed_bytes == 0 {
        return uncompressed_bytes > 4_096;
    }
    uncompressed_bytes / compressed_bytes > max_ratio
}

/// Returns `true` if a path component stem matches a Windows reserved device name.
#[must_use]
pub fn is_windows_reserved_device_name(segment: &str) -> bool {
    let cleaned = segment.trim_end_matches([' ', '.']);
    let stem = cleaned.split('.').next().unwrap_or(cleaned).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Validates an archive entry path against ZIP-slip (`..`), absolute paths, NUL bytes,
/// backslashes, drive prefixes, and Windows reserved device names.
#[must_use]
pub fn is_safe_archive_entry_path(path: &str) -> bool {
    if path.is_empty()
        || path.starts_with(['/', '\\'])
        || path.contains(['\0', '\\', ':'])
    {
        return false;
    }
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || is_windows_reserved_device_name(seg) {
            return false;
        }
    }
    true
}

#[inline]
#[must_use]
fn is_bidi_trojan_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// Returns `true` if `text` contains any Unicode BIDI Trojan-Source control characters.
#[inline]
#[must_use]
pub fn contains_bidi_control(text: &str) -> bool {
    !text.is_ascii() && text.chars().any(is_bidi_trojan_char)
}

/// Strips Unicode BIDI Trojan-Source control characters; zero-copy scan when ASCII.
#[must_use]
pub fn strip_bidi_controls(text: &str) -> String {
    if !contains_bidi_control(text) {
        return text.to_owned();
    }
    text.chars().filter(|&ch| !is_bidi_trojan_char(ch)).collect()
}

/// Scans raw JSON text outside string literals to detect nesting depth beyond `max_depth`.
#[must_use]
pub fn exceeds_json_depth_limit(raw_json: &str, max_depth: usize) -> bool {
    let mut depth = 0u64;
    let max_d = max_depth as u64;
    let mut in_string = false;
    let mut escaped = false;
    for &b in raw_json.as_bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth = depth.saturating_add(1);
                if remaining_depth_budget(max_d, depth) == 0 && depth > max_d {
                    return true;
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    false
}

/// Case-insensitive sensitive environment/header key classifier.
#[must_use]
pub fn is_sensitive_env_key(key: &str) -> bool {
    let lower = normalize_identifier_lower(key);
    lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("auth")
        || lower.contains("cookie")
        || lower.contains("private")
        || lower.contains("dsn")
        || lower.contains("credential")
        || lower.contains("bearer")
}

/// Clamps shell command timeout and capture byte ceiling safely.
#[inline]
#[must_use]
pub fn clamp_shell_limits(
    timeout_secs: u64,
    max_timeout_secs: u64,
    capture_bytes: usize,
    max_capture_bytes: usize,
) -> (u64, usize) {
    let t = clamp_timeout_secs(timeout_secs, 1, max_timeout_secs.max(1));
    let cap_hi = max_capture_bytes.max(1024);
    let c = capture_bytes.clamp(1024, cap_hi);
    (t, c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        let _ = remaining_depth_budget(10_u64, 0_u64);
        assert_eq!(normalize_identifier_lower("  Example.COM  "), "example.com");
        assert_eq!(clamp_timeout_secs(0, 1, 60), 1);
        assert_eq!(clamp_timeout_secs(999, 1, 60), 60);
        assert_eq!(remaining_depth_budget(32, 8), 24);
        assert_eq!(remaining_depth_budget(32, 40), 0);

        assert!(is_blocked_ssrf_ip_str("127.0.0.1"));
        assert!(is_blocked_ssrf_ip_str("100.64.0.1"));
        assert!(is_blocked_ssrf_ip_str("169.254.169.254"));
        assert!(is_blocked_ssrf_ip_str("::ffff:127.0.0.1"));
        assert!(is_blocked_ssrf_ip_str("fc00::1"));
        assert!(is_blocked_ssrf_ip_str("[fe80::1%eth0]"));
        assert!(!is_blocked_ssrf_ip_str("1.1.1.1"));
        assert!(!is_blocked_ssrf_ip_str("8.8.8.8"));
        assert!(!is_blocked_ssrf_ip_str("2606:4700:4700::1111"));

        assert!(validate_http_url_safe("https://example.com/v1/items"));
        assert!(!validate_http_url_safe("file:///etc/passwd"));
        assert!(!validate_http_url_safe("https://user:pass@example.com/"));
        assert!(should_strip_auth_on_redirect("https", "a.com", "https", "b.com", 1, 5));
        assert!(should_strip_auth_on_redirect("https", "a.com", "http", "a.com", 1, 5));
        assert!(!should_strip_auth_on_redirect("https", "a.com", "https", "a.com", 1, 5));

        assert!(detect_svg_security_threat("<svg><script>alert(1)</script></svg>"));
        assert!(detect_svg_security_threat("<!ENTITY lol \"x\">"));
        assert!(!detect_svg_security_threat("<svg viewBox=\"0 0 10 10\"><rect/></svg>"));
        assert!(is_image_pixel_bomb(100_000, 100_000, 32_768, 64_000_000));
        assert!(!is_image_pixel_bomb(1920, 1080, 32_768, 64_000_000));
        assert!(detect_xml_entity_bomb("<!ENTITY a \"lol\">", 16));
        assert!(is_zip_bomb_ratio(100, 50_000, 8_000_000, 200));
        assert!(!is_zip_bomb_ratio(1_000, 5_000, 8_000_000, 200));
        assert!(is_safe_archive_entry_path("word/document.xml"));
        assert!(!is_safe_archive_entry_path("../evil.txt"));
        assert!(!is_safe_archive_entry_path("dir/CON.txt"));
        assert!(!is_safe_archive_entry_path("a\0b"));
        assert_eq!(strip_bidi_controls("a\u{202E}b\u{2066}c"), "abc");
        assert!(exceeds_json_depth_limit("[[[[[[1]]]]]]", 4));
        assert!(!exceeds_json_depth_limit("{\"a\":\"[[[[[[\"}", 4));
        assert!(is_sensitive_env_key("ANTHROPIC_API_KEY"));
        assert!(!is_sensitive_env_key("CARGO_TARGET_DIR"));
        assert_eq!(clamp_shell_limits(0, 60, 10, 1_048_576), (1, 1024));
        assert!(is_blocked_ssrf_ip_str("2002:7f00:0001::1"));
        assert!(is_blocked_ssrf_ip_str("2001:0000:4136:e378:8000:63bf:3fff:fdd2"));
        assert!(is_blocked_ssrf_ip_str("100::1"));
        assert!(is_blocked_ssrf_ip_str("::127.0.0.1"));
        assert!(detect_svg_security_threat("<svg><foreignObject><iframe src='x'/></foreignObject></svg>"));
        assert!(detect_svg_security_threat("<svg onload = 'alert(1)'/>"));
        assert!(!validate_http_url_safe("https://evil.com\\127.0.0.1/"));
        assert!(!validate_http_url_safe("https://:443/"));
        assert!(is_windows_reserved_device_name("CON .txt"));
        assert!(is_windows_reserved_device_name("AUX."));
    }
}
