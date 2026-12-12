//! Defence-in-depth secret scrubbing for every MCP / Admin API response.
//!
//! DTOs are built without secrets in the first place (credentials only live
//! in the vault and `SecretString` serializes as `[REDACTED]`). This pass is a
//! second wall, applied to every response body:
//!
//! 1. **Keys.** Any object key that contains (case-insensitively) `token`,
//!    `secret`, `key`, `password`, `passwd`, `authorization`, `cookie`,
//!    `credential` or `session_id` is treated as sensitive, except well-known
//!    non-secret metadata (`*_hint`, `*_id`, `*_at`, counters, ...). A
//!    sensitive key's string values are replaced; a list of objects under such
//!    a key (e.g. `keys: [{id, name, key_hint}]`) is walked instead.
//! 2. **Values.** Every string anywhere is scanned for credential-shaped
//!    substrings (`sk-...`, `Bearer ...`, JWTs, `refresh_token=...`) which are
//!    replaced in place. This also scrubs upstream error bodies surfaced by
//!    `errors_recent`.

use pill_router_core::REDACTED;
use serde_json::Value;

const SENSITIVE_PARTS: [&str; 9] = [
    "token",
    "secret",
    "key",
    "password",
    "passwd",
    "authorization",
    "cookie",
    "credential",
    "session_id",
];

/// Suffixes of keys that describe a secret without being one.
const SAFE_SUFFIXES: [&str; 16] = [
    "_hint", "_id", "_ids", "_at", "_count", "_kind", "_set", "_source", "_scope", "_type",
    "_mode", "_name", "_enabled", "_tokens", "_format", "_url",
];

/// Exact keys that look sensitive but are not.
const SAFE_EXACT: [&str; 16] = [
    // Quota bucket identifier (`five_hour`, `seven_day`, ...).
    "key",
    // Plan tier identifier (`claude_code:max_20x`).
    "tier_key",
    "bucket_key",
    "bucket_keys",
    "sig_key",
    "meta_key",
    "keys",
    "tokens",
    "token_hint",
    "key_hint",
    "mcp_accept_api_keys",
    "mcp_open_admin",
    "portal_password_set",
    "max_tokens",
    "fingerprint",
    "api_key_id",
];

pub fn is_sensitive_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    if SAFE_EXACT.contains(&k.as_str()) || SAFE_SUFFIXES.iter().any(|s| k.ends_with(s)) {
        return false;
    }
    SENSITIVE_PARTS.iter().any(|s| k.contains(s))
}

/// Scrub a JSON value in place.
pub fn redact(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_sensitive_key(k) {
                    scrub_sensitive(v);
                } else {
                    redact(v);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact),
        Value::String(s) => {
            if let Some(clean) = scrub_text(s) {
                *s = clean;
            }
        }
        _ => {}
    }
}

/// Value under a sensitive key: strings go, records are walked.
fn scrub_sensitive(v: &mut Value) {
    match v {
        Value::String(s) if s != REDACTED && !s.is_empty() => *s = REDACTED.to_string(),
        Value::Array(items) => {
            for it in items.iter_mut() {
                if it.is_object() {
                    redact(it);
                } else {
                    scrub_sensitive(it);
                }
            }
        }
        Value::Object(map) => map.values_mut().for_each(scrub_sensitive),
        _ => {}
    }
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '+' | '/' | '=')
}

/// Replace credential-shaped substrings. Returns `None` when nothing changed.
pub fn scrub_text(s: &str) -> Option<String> {
    let chars: Vec<char> = s.chars().collect();
    let lower: Vec<char> = s.to_ascii_lowercase().chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let mut changed = false;
    let starts = |i: usize, pat: &str| {
        let p: Vec<char> = pat.chars().collect();
        lower.len() >= i + p.len() && lower[i..i + p.len()] == p[..]
    };
    let boundary = |i: usize| i == 0 || !is_token_char(chars[i - 1]);
    let run_end = |from: usize| {
        let mut j = from;
        while j < chars.len() && is_token_char(chars[j]) {
            j += 1;
        }
        j
    };
    while i < chars.len() {
        // `Bearer <token>` / `Basic <token>`
        let mut matched = false;
        for scheme in ["bearer ", "basic "] {
            if boundary(i) && starts(i, scheme) {
                let tok_start = i + scheme.len();
                let end = run_end(tok_start);
                if end - tok_start >= 8 {
                    out.extend(&chars[i..tok_start]);
                    out.push_str(REDACTED);
                    i = end;
                    changed = true;
                    matched = true;
                }
                break;
            }
        }
        if matched {
            continue;
        }
        // key=value / "key":"value" forms for well-known credential params.
        for param in [
            "access_token",
            "refresh_token",
            "id_token",
            "api_key",
            "client_secret",
            "password",
        ] {
            if boundary(i) && starts(i, param) {
                let mut j = i + param.len();
                // skip `"`, `:`, `=`, whitespace
                while j < chars.len() && matches!(chars[j], '"' | '\'' | ':' | '=' | ' ') {
                    j += 1;
                }
                let end = run_end(j);
                if j > i + param.len() && end - j >= 4 {
                    out.extend(&chars[i..j]);
                    out.push_str(REDACTED);
                    i = end;
                    changed = true;
                    matched = true;
                }
                break;
            }
        }
        if matched {
            continue;
        }
        // Prefixed secrets: `sk-...`, `sk_...`, `sk-ant-...`, `pr-...` router keys.
        if boundary(i) && (starts(i, "sk-") || starts(i, "sk_") || starts(i, "pr-")) {
            let end = run_end(i);
            if end - i >= 20 {
                out.push_str(REDACTED);
                i = end;
                changed = true;
                continue;
            }
        }
        // JWT: three base64url segments starting with `eyJ`.
        if boundary(i) && chars[i..].starts_with(&['e', 'y', 'J']) {
            let end = run_end(i);
            let seg: String = chars[i..end].iter().collect();
            if seg.split('.').count() >= 3 && seg.len() >= 30 {
                out.push_str(REDACTED);
                i = end;
                changed = true;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    changed.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scrubs_nested_sensitive_keys() {
        let mut v = json!({
            "id": "a",
            "access_token": "at",
            "nested": [{"api_keys": ["k1", "k2"], "label": "ok"}],
            "session_token": {"x": "y"},
            "token_hint": "••••abcd"
        });
        redact(&mut v);
        let s = v.to_string();
        for bad in ["\"at\"", "k1", "k2", "\"y\""] {
            assert!(!s.contains(bad), "{bad} leaked: {s}");
        }
        assert!(s.contains("••••abcd"));
        assert!(s.contains("\"label\":\"ok\""));
    }

    #[test]
    fn case_insensitive_substring_keys() {
        let mut v = json!({
            "X-Api-Key": "abc",
            "Authorization": "whatever",
            "upstreamCookie": "c=1",
            "OAuthCredentials": {"a": "b"},
            "clientSecretValue": "s",
            "myPassword": "p",
            "bucket_key": "five_hour",
            "tier_key": "claude_code:max_20x",
            "key_hint": "••••1234",
            "api_key_id": "key_1",
            "keys": [{"id": "key_1", "name": "ci", "key_hint": "••••9999"}],
            "input_tokens": 12
        });
        redact(&mut v);
        assert_eq!(v["X-Api-Key"], REDACTED);
        assert_eq!(v["Authorization"], REDACTED);
        assert_eq!(v["upstreamCookie"], REDACTED);
        assert_eq!(v["OAuthCredentials"]["a"], REDACTED);
        assert_eq!(v["clientSecretValue"], REDACTED);
        assert_eq!(v["myPassword"], REDACTED);
        assert_eq!(v["bucket_key"], "five_hour");
        assert_eq!(v["tier_key"], "claude_code:max_20x");
        assert_eq!(v["key_hint"], "••••1234");
        assert_eq!(v["api_key_id"], "key_1");
        assert_eq!(v["keys"][0]["name"], "ci");
        assert_eq!(v["input_tokens"], 12);
    }

    #[test]
    fn scrubs_secret_shaped_values_anywhere() {
        let mut v = json!({
            "message": "upstream 401: {\"error\":\"bad key sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUV\"} sent Authorization: Bearer abcdefghijklmnop123",
            "detail": ["refresh_token=rt-1234567890abcdef&x=1", "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlLXZhbHVl"],
            "plain": "nothing secret here; skip-this and pr-12"
        });
        redact(&mut v);
        let s = v.to_string();
        for bad in [
            "sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUV",
            "abcdefghijklmnop123",
            "rt-1234567890abcdef",
            "eyJhbGciOiJIUzI1NiJ9",
        ] {
            assert!(!s.contains(bad), "{bad} leaked: {s}");
        }
        assert!(s.contains("Bearer [REDACTED]") || s.contains(REDACTED));
        assert_eq!(v["plain"], "nothing secret here; skip-this and pr-12");
    }
}
