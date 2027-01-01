//! Redacted secret wrapper.
//!
//! [`SecretString`] never reveals its contents through `Debug`, `Display` or
//! `Serialize`. The plaintext is only reachable through [`SecretString::expose`],
//! which makes every read site explicit and greppable. Memory is zeroized on drop.
//!
//! This module also holds the value-level credential scrubbing shared by
//! every surface that stores or returns free text ([`scrub_text`],
//! [`redact_json`]): MCP and Admin API responses, and the activity event log
//! (scrubbed before it is written).

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::fmt;
use zeroize::Zeroize;

/// Marker emitted in place of any secret value.
pub const REDACTED: &str = "[REDACTED]";

/// A secret string that is redacted everywhere except [`SecretString::expose`].
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the plaintext. Call sites must never log or serialize the result.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// A short, non-reversible hint (last 4 chars) suitable for UI display.
    pub fn hint(&self) -> String {
        let chars: Vec<char> = self.0.chars().collect();
        if chars.len() <= 8 {
            return "••••".to_string();
        }
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("••••{tail}")
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl Serialize for SecretString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(REDACTED)
    }
}

/// Secrets may be *accepted* from config files and write APIs, never emitted.
impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(Self(value))
    }
}

// ---------------------------------------------------------------- scrubbing

/// Key parts that mark a JSON object key as sensitive (case-insensitive).
pub const SENSITIVE_PARTS: [&str; 9] = [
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
pub const SAFE_SUFFIXES: [&str; 16] = [
    "_hint", "_id", "_ids", "_at", "_count", "_kind", "_set", "_source", "_scope", "_type",
    "_mode", "_name", "_enabled", "_tokens", "_format", "_url",
];

/// Exact keys that look sensitive but are not.
pub const SAFE_EXACT: [&str; 16] = [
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

/// Whether a JSON object key names a secret (see [`SENSITIVE_PARTS`]),
/// excluding well-known non-secret metadata ([`SAFE_EXACT`], [`SAFE_SUFFIXES`]).
pub fn is_sensitive_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    if SAFE_EXACT.contains(&k.as_str()) || SAFE_SUFFIXES.iter().any(|s| k.ends_with(s)) {
        return false;
    }
    SENSITIVE_PARTS.iter().any(|s| k.contains(s))
}

/// Scrub a JSON value in place: string values under sensitive keys are
/// replaced with [`REDACTED`] (records under them are walked), and every
/// other string is passed through [`scrub_text`].
pub fn redact_json(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_sensitive_key(k) {
                    scrub_sensitive(v);
                } else {
                    redact_json(v);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact_json),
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
                    redact_json(it);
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

/// [`scrub_text`], returning the input unchanged when nothing matched.
pub fn scrub_str(s: &str) -> String {
    scrub_text(s).unwrap_or_else(|| s.to_string())
}

/// Replace credential-shaped substrings (`sk-...`, `Bearer ...`, JWTs,
/// `refresh_token=...`). Returns `None` when nothing changed.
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

/// Fewest characters of a secret that count as it where the text breaks off.
const CUT_SECRET_MIN: usize = 8;

/// `text` with every copy of `secret` replaced by [`REDACTED`]: also one
/// written with JSON escapes (`\/`, `\u002f`), which a body that does not parse
/// still has, and one the end of the text cuts off.
pub fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let (mut copied, mut i) = (0, 0);
    while i < text.len() {
        match secret_at(&text.as_bytes()[i..], secret.as_bytes()) {
            // It starts and ends with whole characters of `secret` or of an
            // escape, so both ends are character boundaries.
            Some(len) => {
                out.push_str(&text[copied..i]);
                out.push_str(REDACTED);
                i += len;
                copied = i;
            }
            None => i += 1,
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// How many bytes of `text` are `secret`, read from its start.
fn secret_at(text: &[u8], secret: &[u8]) -> Option<usize> {
    let mut at = 0;
    for (n, want) in secret.iter().enumerate() {
        let rest = &text[at..];
        if rest.first() == Some(want) {
            at += 1;
            continue;
        }
        // Escaped, perhaps more than once. Bounded: each byte is looked at a
        // few times at most.
        let slashes = rest.iter().take(8).take_while(|b| **b == b'\\').count();
        let escaped = &rest[slashes..];
        let cut = escaped.is_empty() || escaped[0] == b'u' && escaped.len() < 5;
        if cut && (slashes > 0 || rest.is_empty()) {
            return (n >= CUT_SECRET_MIN).then_some(text.len());
        }
        let hex = escaped.strip_prefix(b"u").and_then(|h| {
            let hex = std::str::from_utf8(h.get(..4)?).ok()?;
            u8::from_str_radix(hex, 16).ok()
        });
        let (byte, len) = hex.map_or((escaped[0], 1), |b| (b, 5));
        if slashes == 0 || byte != *want {
            return None;
        }
        at += slashes + len;
    }
    Some(at)
}

/// `text` with what every `data:` link holds cut out (`data:[redacted]`): an
/// upstream may quote the image it refuses.
pub fn redact_data_urls(text: &str) -> String {
    const SCHEME: &str = "data:";
    // Byte offsets in `lower` index `text` too.
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len().min(4096));
    let mut i = 0;
    while let Some(off) = lower[i..].find(SCHEME) {
        let at = i + off;
        let held = at + SCHEME.len();
        let end = text[held..]
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`' | ')'))
            .map_or(text.len(), |e| held + e);
        // Not the end of another word, nor a field of an event stream.
        let before = &text[..at];
        let whole =
            !before.ends_with(|c: char| c.is_alphanumeric() || c == '_') || ends_in_escape(before);
        out.push_str(&text[i..held]);
        if whole && end > held {
            out.push_str("[redacted]");
            i = end;
        } else {
            i = held;
        }
    }
    out.push_str(&text[i..]);
    out
}

/// Whether `text` ends in a JSON escape (`\n`, `\u000a`), as the raw text of a
/// body that does not parse may, also one escaped again (`\\n`).
fn ends_in_escape(text: &str) -> bool {
    let short = text.strip_suffix(['n', 'r', 't', 'b', 'f']);
    let (head, hex) = text.split_at_checked(text.len().wrapping_sub(4)).unzip();
    let code = hex
        .filter(|h: &&str| h.bytes().all(|b| b.is_ascii_hexdigit()))
        .and(head)
        .and_then(|h: &str| h.strip_suffix('u'));
    [short, code]
        .into_iter()
        .flatten()
        .any(|before| before.ends_with('\\'))
}

/// `text` with the query string and fragment of every `http(s)://` link cut
/// off (replaced by `?[redacted]`) and any bare `plt=` value masked, so
/// one-time sign-in tokens never reach a lock reason, log or stored error.
pub fn redact_url_queries(text: &str) -> String {
    // Lowercased once: ASCII lowercasing keeps every byte offset, so offsets
    // found in `lower` index `text` too.
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(start) = next_link(&lower, i) {
        out.push_str(&text[i..start]);
        let end = text[start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`'))
            .map_or(text.len(), |e| start + e);
        let url = &text[start..end];
        match url.find(['?', '#']) {
            Some(q) => {
                out.push_str(&url[..q]);
                out.push_str("?[redacted]");
            }
            None => out.push_str(url),
        }
        i = end;
    }
    out.push_str(&text[i..]);
    mask_bare_plt(&out)
}

/// Byte offset of the next `http://` or `https://` in `lower` at or after
/// `from`. One forward scan: the text is never searched twice.
fn next_link(lower: &str, from: usize) -> Option<usize> {
    let mut i = from;
    while let Some(off) = lower[i..].find("http") {
        let at = i + off;
        let after = &lower[at + "http".len()..];
        if after.starts_with("://") || after.starts_with("s://") {
            return Some(at);
        }
        i = at + "http".len();
    }
    None
}

/// Mask the value of every `plt=` parameter outside a link (see
/// [`redact_url_queries`]).
fn mask_bare_plt(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(off) = lower[i..].find("plt=") {
        let at = i + off + "plt=".len();
        out.push_str(&text[i..at]);
        let end = text[at..]
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '&' | '"' | '\'' | ',' | ';' | ')' | ']' | '>')
            })
            .map_or(text.len(), |e| at + e);
        if end > at {
            out.push_str("[redacted]");
        }
        i = end;
    }
    out.push_str(&text[i..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_cut_out_however_it_is_written() {
        let secret = "at-1/ab+u=Zz0123456789";
        let cut = |t: &str| redact_secret(t, secret);
        for copy in [
            secret.to_string(),
            secret.replace('/', "\\/"),
            secret.replace('/', "\\\\\\/"),
            secret.replace('/', "\\u002f").replace('=', "\\u003D"),
            secret.replace('u', "\\u0075"),
            secret.replace('a', "\\\\u0061"),
        ] {
            let text = format!("Bearer {copy} was refused, \"{copy}\"é{copy}");
            let want = format!("Bearer {REDACTED} was refused, \"{REDACTED}\"é{REDACTED}");
            assert_eq!(cut(&text), want, "{copy}");
        }
        // Cut off by the end of the text, also within an escape.
        assert_eq!(cut("no at-1/ab+u"), format!("no {REDACTED}"));
        assert_eq!(cut("no at-1/ab+u\\u00"), format!("no {REDACTED}"));
        // Anything else stays.
        for text in [
            "",
            "at-1/",
            "at-1/ab+u=zz0123456789",
            "é\\",
            "\\u00",
            "at-1/ab \\x",
        ] {
            assert_eq!(cut(text), text);
        }
        assert_eq!(redact_secret("as it is", ""), "as it is");
    }

    #[test]
    fn what_a_data_link_holds_is_cut_out() {
        for (text, want) in [
            (
                "bad image data:image/png;base64,iVBORw0KGgo= at 1",
                "bad image data:[redacted] at 1",
            ),
            (
                "{\"url\":\"DATA:image\\/png;base64,iVBO\",\"x\":1}",
                "{\"url\":\"DATA:[redacted]\",\"x\":1}",
            ),
            ("(data:,a) 'data:b'", "(data:[redacted]) 'data:[redacted]'"),
            ("cut data:image/png;base64,iVB", "cut data:[redacted]"),
            ("metadata:x and data: x", "metadata:x and data: x"),
            ("no:\\ndata:image/png;base64,iVB", "no:\\ndata:[redacted]"),
            ("no:\\\\\\rdata:,a", "no:\\\\\\rdata:[redacted]"),
            (
                "\\tdata:,a \\bdata:,b",
                "\\tdata:[redacted] \\bdata:[redacted]",
            ),
            ("\\fdata:,a", "\\fdata:[redacted]"),
            (
                "no:\\u000Adata:,a \\\\u2028data:,b",
                "no:\\u000Adata:[redacted] \\\\u2028data:[redacted]",
            ),
            // Letters that are no escape: another word.
            ("ndata:x u000adata:x", "ndata:x u000adata:x"),
            ("\\xdata:x \\nmetadata:x", "\\xdata:x \\nmetadata:x"),
            ("\\u00adata:x é000adata:x", "\\u00adata:x é000adata:x"),
            ("no link é", "no link é"),
        ] {
            assert_eq!(redact_data_urls(text), want);
        }
    }

    #[test]
    fn debug_display_and_json_are_redacted() {
        let s = SecretString::new("sk-live-very-secret-value");
        assert_eq!(format!("{s:?}"), REDACTED);
        assert_eq!(format!("{s}"), REDACTED);
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(json, format!("\"{REDACTED}\""));
        assert!(!json.contains("very-secret"));
        assert_eq!(s.expose(), "sk-live-very-secret-value");
        assert_eq!(s.hint(), "••••alue");
    }

    #[test]
    fn nested_struct_debug_is_redacted() {
        #[derive(Debug, Serialize)]
        struct Holder {
            name: &'static str,
            token: SecretString,
        }
        let h = Holder {
            name: "x",
            token: "tok-123456789".into(),
        };
        assert!(!format!("{h:?}").contains("tok-123456789"));
        assert!(!serde_json::to_string(&h).unwrap().contains("tok-123456789"));
    }

    #[test]
    fn scrub_text_and_redact_json_match_the_mcp_contract() {
        assert_eq!(scrub_text("nothing here"), None);
        let s =
            scrub_str("auth Bearer abcdefghijklmnop123 and sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUV");
        assert!(!s.contains("abcdefghijklmnop123"), "{s}");
        assert!(!s.contains("ABCDEFGHIJKLMNOPQRSTUV"), "{s}");
        let mut v = serde_json::json!({
            "refresh_token": "rt",
            "grant_id": "g-1",
            "note": "refresh_token=rt-1234567890abcdef",
        });
        redact_json(&mut v);
        assert_eq!(v["refresh_token"], REDACTED);
        assert_eq!(v["grant_id"], "g-1");
        assert!(!v["note"].as_str().unwrap().contains("rt-1234567890abcdef"));
        assert!(is_sensitive_key("X-Api-Key"));
        assert!(!is_sensitive_key("account_id"));
    }
}
