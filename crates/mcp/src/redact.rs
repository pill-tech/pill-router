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
//!
//! The scrubbing itself lives in [`pill_router_core::secret`], shared with
//! the activity event log (scrubbed before it is written).

use serde_json::Value;

pub use pill_router_core::secret::{is_sensitive_key, scrub_text};

/// Scrub a JSON value in place.
pub fn redact(value: &mut Value) {
    pill_router_core::secret::redact_json(value);
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::REDACTED;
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
