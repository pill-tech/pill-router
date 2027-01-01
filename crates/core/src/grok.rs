//! What both ways to a Grok plan share: the account's own CLI (ACP), and the
//! opt-in direct connection to the plan endpoint that CLI uses.
//!
//! - [`token`] reads the access token out of the CLI's sign-in file. The
//!   router stores that file whole, refresh token included, so nothing else
//!   in it may ever travel: a request gets this one field or none at all;
//! - [`refusal`] reads what xAI says when it refuses a request;
//! - [`pick_effort`] finds the effort a model takes for the one asked for.
//!
//! The CLI alone renews the sign-in. The router asks it to, then reads the
//! file again.

use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use serde_json::Value;
use std::collections::HashMap;

use crate::secret::SecretString;

/// The only issuer whose tokens go to xAI's plan endpoint.
pub const ISSUER: &str = "https://auth.x.ai";

/// The oldest CLI version the router works with, and the version a direct
/// request names while the account's own CLI has not said its.
pub const MIN_VERSION: [u64; 3] = [1, 0, 122];

/// The access token of a CLI's sign-in file.
#[derive(Debug, Clone)]
pub struct Token {
    pub key: SecretString,
    /// `None`: the file does not say. The token counts as valid until xAI
    /// refuses it.
    pub expires_at: Option<DateTime<Utc>>,
}

impl Token {
    /// Whether the token is known to have ended by `at`.
    pub fn ends_by(&self, at: DateTime<Utc>) -> bool {
        self.expires_at.is_some_and(|e| e <= at)
    }
}

/// Why a sign-in file gives no token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoToken {
    /// It holds no sign-in: the CLI empties it once its refresh token is
    /// refused.
    SignedOut,
    /// It cannot be read, or what it holds is not for xAI's plan endpoint.
    /// Says nothing about the sign-in.
    Unusable(&'static str),
}

impl std::fmt::Display for NoToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoToken::SignedOut => f.write_str("the Grok CLI is signed out"),
            NoToken::Unusable(why) => write!(f, "no usable Grok token: {why}"),
        }
    }
}

/// The access token in `file`, the text of the CLI's `auth.json`: one entry
/// per `{issuer}::{client id}`. Fails closed: an API key (billed apart from
/// the plan), another issuer, two candidates or anything that is no plain
/// token gives none.
pub fn token(file: &str) -> Result<Token, NoToken> {
    let Ok(Value::Object(entries)) = serde_json::from_str(file) else {
        return Err(NoToken::Unusable("its sign-in file cannot be read"));
    };
    let text = |e: &Value, k: &str| {
        let t = e.get(k).and_then(Value::as_str).map(str::trim);
        t.filter(|t| !t.is_empty()).map(str::to_string)
    };
    let mut sign_ins = entries
        .iter()
        .filter(|(_, e)| text(e, "key").is_some())
        .filter(|(_, e)| text(e, "auth_mode").as_deref() != Some("api_key"))
        .peekable();
    if sign_ins.peek().is_none() {
        return Err(NoToken::SignedOut);
    }
    let mut ours = sign_ins.filter(|(scope, e)| {
        let named = e.get("oidc_issuer").filter(|i| !i.is_null());
        scope.split_once("::").is_some_and(|(i, _)| i == ISSUER)
            && named.is_none_or(|i| i.as_str() == Some(ISSUER))
    });
    let (_, entry) = ours
        .next()
        .ok_or(NoToken::Unusable("it is from another issuer"))?;
    if ours.next().is_some() {
        return Err(NoToken::Unusable("there is more than one sign-in"));
    }
    let key = text(entry, "key").unwrap_or_default();
    if !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(NoToken::Unusable("it is not a plain token"));
    }
    Ok(Token {
        key: SecretString::new(key),
        expires_at: text(entry, "expires_at")
            .and_then(|t| DateTime::parse_from_rfc3339(&t).ok())
            .map(|t| t.with_timezone(&Utc)),
    })
}

/// What an account shows while xAI takes no direct request from the version of
/// its CLI.
pub const CLI_TOO_OLD: &str = "xAI refused this Grok CLI version: update the Grok CLI";

/// The CLI version each account's harness last reported, and the one xAI last
/// refused a direct request for (in memory).
#[derive(Debug, Default)]
pub struct CliVersions {
    map: RwLock<HashMap<String, String>>,
    refused: RwLock<HashMap<String, String>>,
}

impl CliVersions {
    /// Note what `account_id`'s CLI reported. Anything that is no version is
    /// dropped: the value goes into a request header.
    pub fn set(&self, account_id: &str, version: &str) {
        let v = version.trim();
        let ok = v.len() <= 32
            && v.starts_with(|c: char| c.is_ascii_digit())
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'));
        if ok {
            self.map.write().insert(account_id.into(), v.into());
        }
    }

    /// The version to name for `account_id`: what its CLI reported, else
    /// [`MIN_VERSION`].
    pub fn get(&self, account_id: &str) -> String {
        let reported = self.map.read().get(account_id).cloned();
        reported.unwrap_or_else(|| MIN_VERSION.map(|n| n.to_string()).join("."))
    }

    /// xAI refused a direct request of `account_id` for naming `version`.
    pub fn refused(&self, account_id: &str, version: &str) {
        let mut refused = self.refused.write();
        refused.insert(account_id.into(), version.into());
    }

    /// xAI took a direct request of `account_id`.
    pub fn accepted(&self, account_id: &str) {
        if self.refused.read().contains_key(account_id) {
            self.refused.write().remove(account_id);
        }
    }

    /// Whether xAI refused the version `account_id` has now, and has taken no
    /// direct request of it since.
    pub fn too_old(&self, account_id: &str) -> bool {
        let refused = self.refused.read().get(account_id).cloned();
        refused.is_some_and(|v| v == self.get(account_id))
    }

    /// Forget an account that was removed.
    pub fn remove(&self, account_id: &str) {
        self.map.write().remove(account_id);
        self.refused.write().remove(account_id);
    }
}

/// What a refusal by xAI is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal<'a> {
    /// The sign-in (401).
    SignIn,
    /// The plan is used up.
    Spent,
    /// A short pause between requests.
    Short,
    /// The model asked for is not in the account's plan.
    Model,
    /// What the prompt asks for: xAI's own sentence.
    Prompt(&'a str),
    /// Anything else.
    Other,
}

/// What `text`, xAI's words with their code in front (`code: words`), is
/// about. `status`: the HTTP status, when known; `limited`: it is known to be
/// a limit; `more`: xAI said more than `text`.
pub fn refusal(text: &str, status: Option<u16>, limited: bool, more: bool) -> Refusal<'_> {
    match status {
        Some(402) => Refusal::Spent,
        _ if limited || status == Some(429) => match plan_spent(text, status) {
            true => Refusal::Spent,
            false => Refusal::Short,
        },
        Some(401) => Refusal::SignIn,
        // It may name the model it keeps from answering.
        Some(403)
            if plan_spent(text, status) && !needs_plan_for_model(&text.to_ascii_lowercase()) =>
        {
            Refusal::Spent
        }
        _ if refuses_model(text, status) => Refusal::Model,
        _ => refused_request(text, status)
            .filter(|_| !more)
            .map_or(Refusal::Other, Refusal::Prompt),
    }
}

/// xAI's words in an HTTP error body, and its code: `{"code": "...",
/// "error": "..."}`, or the nested OpenAI shape. A body of any other shape is
/// all words.
pub fn error_words(body: &str) -> (Option<String>, String) {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return (None, body.trim().to_string());
    };
    let nested = v.get("error").filter(|e| e.is_object());
    let of = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let code = nested
        .and_then(|e| of(e, "code").or_else(|| of(e, "type")))
        .or_else(|| of(&v, "code"));
    let words = nested
        .and_then(|e| of(e, "message"))
        .or_else(|| of(&v, "error"))
        .or_else(|| of(&v, "message"))
        .unwrap_or_else(|| body.trim().to_string());
    (code.filter(|c| !c.is_empty()), words)
}

/// Whether a refusal means the plan is used up: not a short pause between
/// requests (status 429), nor something the plan never had (403).
fn plan_spent(text: &str, status: Option<u16>) -> bool {
    let t = text.to_ascii_lowercase().replace('_', " ");
    // With a 403 these may as well say how to get what the plan lacks.
    let alone = ["credits", "quota"];
    status != Some(403) && alone.iter().any(|p| t.contains(p))
        || [
            "usage limit",
            "usage pool",
            "included usage",
            "weekly limit",
            "monthly limit",
            "spending limit",
            "hit your limit",
            "reached your limit",
            "out of usage",
            "out of credits",
            // The code of a used-up free allowance, whatever follows it.
            "free-usage-exhausted",
        ]
        .iter()
        .any(|p| t.contains(p))
}

/// Whether `text` (lowercase) says a model it names takes a subscription:
/// "The model 'x' requires a Grok subscription." Without a name it is about
/// the account.
fn needs_plan_for_model(text: &str) -> bool {
    text.split_once("model ").is_some_and(|(_, named)| {
        named.starts_with(['\'', '"', '`'])
            && named
                .split_once(" requires a")
                .is_some_and(|(_, what)| what.contains("subscription"))
    })
}

/// Whether a refusal is about the model asked for, not the account.
fn refuses_model(text: &str, status: Option<u16>) -> bool {
    let t = text.to_ascii_lowercase();
    // The CLI may pass this one on without its status (403).
    if matches!(status, None | Some(403)) && needs_plan_for_model(&t) {
        return true;
    }
    matches!(status, Some(400 | 403 | 404))
        && t.contains("model")
        && [
            "access",
            "exist",
            "not found",
            "not available",
            "not include",
            "not enabled",
            "not supported",
            "unsupported",
            "beta",
        ]
        .iter()
        .any(|p| t.contains(p))
}

/// What xAI says when it refuses what a prompt asks for, without its code:
/// "permission-denied: I'm sorry, I can't help with that request." (403).
/// An account that may not do something gets the same code and status, so
/// only this sentence counts, and only with nothing beside it.
fn refused_request(text: &str, status: Option<u16>) -> Option<&str> {
    if status != Some(403) {
        return None;
    }
    let said = match text.split_once(':') {
        Some((code, said))
            if !code.contains(char::is_whitespace)
                && code.to_ascii_lowercase().contains("permission") =>
        {
            said
        }
        _ => text,
    };
    let t = said.to_ascii_lowercase().replace('\u{2019}', "'");
    let mut t = t.trim().trim_end_matches(['.', '!']);
    for sorry in ["i'm sorry", "i am sorry", "sorry"] {
        if let Some(rest) = t.strip_prefix(sorry) {
            t = rest.trim_start_matches([',', '.', ' ']);
            t = t.strip_prefix("but ").unwrap_or(t);
            break;
        }
    }
    let (_, what) = ["i can't ", "i cannot ", "i can not ", "i'm unable to "]
        .iter()
        .find_map(|no| Some((no, t.strip_prefix(no)?)))?;
    let (_, what) = ["help with ", "assist with "]
        .iter()
        .find_map(|verb| Some((verb, what.strip_prefix(verb)?)))?;
    [
        "that",
        "this",
        "that request",
        "this request",
        "your request",
    ]
    .contains(&what)
    .then(|| said.trim())
}

/// The effort to set for a request that asks for `asked`, from the ones the
/// model offers: that one, else the nearest known one (the higher of two).
/// `None`: nothing to set.
pub fn pick_effort<'a>(offered: &[&'a str], asked: &str) -> Option<&'a str> {
    use crate::catalog::CANONICAL_EFFORTS;
    let asked = asked.trim();
    if let Some(e) = offered.iter().find(|e| e.eq_ignore_ascii_case(asked)) {
        return Some(e);
    }
    let rank = |e: &str| {
        CANONICAL_EFFORTS
            .iter()
            .position(|c| c.eq_ignore_ascii_case(e))
    };
    let want = rank(asked)?;
    offered
        .iter()
        .filter_map(|e| Some((rank(e)?, *e)))
        .min_by_key(|(r, _)| (r.abs_diff(want), std::cmp::Reverse(*r)))
        .map(|(_, e)| e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file(scope: &str, fields: Value) -> String {
        let mut e = json!({"key": "at-1", "auth_mode": "oidc", "refresh_token": "rt-1",
            "oidc_issuer": ISSUER, "expires_at": "2027-01-01T14:25:00.123456789Z"});
        for (k, v) in fields.as_object().unwrap() {
            e[k] = v.clone();
        }
        json!({scope: e}).to_string()
    }

    #[test]
    fn a_token_is_the_one_field_and_never_the_file() {
        let t = token(&file("https://auth.x.ai::c", json!({}))).unwrap();
        assert_eq!(t.key.expose(), "at-1");
        assert_eq!(t.expires_at.unwrap().timestamp(), 1_798_813_500);
        assert!(!format!("{t:?}").contains("at-1"));
        // Without an end, or without the issuer said twice, it still counts.
        let bare = json!({"expires_at": null, "oidc_issuer": null});
        let t = token(&file("https://auth.x.ai::c", bare)).unwrap();
        assert!(t.expires_at.is_none() && !t.ends_by(Utc::now()));
        // An API key beside the sign-in is not a second one.
        let mut two: Value =
            serde_json::from_str(&file("https://auth.x.ai::c", json!({}))).unwrap();
        two["xai::api_key"] = json!({"key": "xai-1", "auth_mode": "api_key"});
        assert_eq!(token(&two.to_string()).unwrap().key.expose(), "at-1");
    }

    #[test]
    fn anything_but_one_plan_sign_in_of_xai_gives_no_token() {
        for signed_out in [
            "{}".to_string(),
            json!({"xai::api_key": {"key": "xai-1", "auth_mode": "api_key"}}).to_string(),
            file("https://auth.x.ai::c", json!({"key": " "})),
            file("https://auth.x.ai::c", json!({"auth_mode": "api_key"})),
        ] {
            assert_eq!(token(&signed_out).unwrap_err(), NoToken::SignedOut);
        }
        let mut two: Value =
            serde_json::from_str(&file("https://auth.x.ai::c", json!({}))).unwrap();
        two["https://auth.x.ai::d"] = two["https://auth.x.ai::c"].clone();
        for unusable in [
            String::new(),
            "{\"https://auth.x.ai::c\": {\"key\": \"at".to_string(),
            "[]".to_string(),
            file("https://auth.x.ai.example.test::c", json!({})),
            file("https://auth.example.test::c", json!({})),
            file("http://auth.x.ai::c", json!({})),
            file("https://auth.x.ai/::c", json!({})),
            file("https://auth.x.ai", json!({})),
            file(
                "https://auth.x.ai::c",
                json!({"oidc_issuer": "https://auth.example.test"}),
            ),
            file("https://auth.x.ai::c", json!({"oidc_issuer": 1})),
            file("https://auth.x.ai::c", json!({"key": "at 1"})),
            file("https://auth.x.ai::c", json!({"key": "at\r\nx: y"})),
            two.to_string(),
        ] {
            let e = token(&unusable).unwrap_err();
            assert!(matches!(e, NoToken::Unusable(_)), "{unusable}: {e}");
            assert!(!e.to_string().contains("at"), "{e}");
        }
    }

    #[test]
    fn a_version_is_what_the_cli_said_if_it_is_one() {
        let v = CliVersions::default();
        assert_eq!(v.get("g"), "1.0.122");
        v.set("g", " 1.0.124-alpha.1 ");
        assert_eq!(v.get("g"), "1.0.124-alpha.1");
        for bad in ["", "next", "1.0\r\nx: y", "1.0 beta", &"1".repeat(33)] {
            v.set("g", bad);
            assert_eq!(v.get("g"), "1.0.124-alpha.1", "{bad:?}");
        }
        assert_eq!(v.get("h"), "1.0.122");
    }

    #[test]
    fn a_refused_version_counts_until_another_or_until_a_request_works() {
        let v = CliVersions::default();
        v.set("g", "1.0.122");
        assert!(!v.too_old("g"));
        v.refused("g", "1.0.122");
        assert!(v.too_old("g") && !v.too_old("h"));
        // The same version again says nothing new, another one does.
        v.set("g", "1.0.122");
        assert!(v.too_old("g"));
        v.set("g", "1.0.123");
        assert!(!v.too_old("g"));
        v.refused("g", "1.0.123");
        v.accepted("g");
        assert!(!v.too_old("g"));
        v.refused("g", "1.0.123");
        v.remove("g");
        assert!(!v.too_old("g"));
        assert_eq!(v.get("g"), "1.0.122");
        v.set("g", "1.0.123");
        assert!(!v.too_old("g"));
    }

    #[test]
    fn error_bodies_read_in_both_shapes() {
        let of = |b: Value| error_words(&b.to_string());
        let some = |c: &str, w: &str| (Some(c.to_string()), w.to_string());
        assert_eq!(
            of(json!({"code": "permission-denied", "error": "No."})),
            some("permission-denied", "No.")
        );
        assert_eq!(
            of(json!({"error": {"message": "No.", "type": "t", "code": "c"}})),
            some("c", "No.")
        );
        assert_eq!(
            of(json!({"error": {"message": "No.", "type": "t", "code": null}})),
            some("t", "No.")
        );
        assert_eq!(error_words(" <html> "), (None, "<html>".to_string()));
        assert_eq!(of(json!({"x": 1})), (None, "{\"x\":1}".to_string()));
    }

    #[test]
    fn refusals_are_told_apart() {
        let sorry = "I'm sorry, I can't help with that request.";
        for (text, status, want) in [
            ("anything", 402, Refusal::Spent),
            ("out of included usage", 429, Refusal::Spent),
            (
                "subscription:free-usage-exhausted: Later.",
                429,
                Refusal::Spent,
            ),
            ("slow down", 429, Refusal::Short),
            ("bad token", 401, Refusal::SignIn),
            ("You have hit your limit", 403, Refusal::Spent),
            ("Add credits to use images", 403, Refusal::Other),
            (
                "The model 'g' requires a Grok subscription.",
                403,
                Refusal::Model,
            ),
            ("The model g does not exist", 404, Refusal::Model),
            (sorry, 403, Refusal::Prompt(sorry)),
            (sorry, 400, Refusal::Other),
            ("No such region", 403, Refusal::Other),
            ("broken", 500, Refusal::Other),
        ] {
            assert_eq!(refusal(text, Some(status), false, false), want, "{text}");
        }
        assert_eq!(refusal(sorry, Some(403), false, true), Refusal::Other);
        assert_eq!(refusal("wait", None, true, false), Refusal::Short);
        // Its code in front, in any case; nothing else in front.
        for code in [
            "permission-denied",
            "Permission-Denied",
            "PERMISSION_DENIED",
        ] {
            let text = format!("{code}: {sorry}");
            let said = refusal(&text, Some(403), false, false);
            assert_eq!(said, Refusal::Prompt(sorry), "{code}");
        }
        for front in ["invalid-argument", "Your account lacks permission"] {
            let text = format!("{front}: {sorry}");
            let said = refusal(&text, Some(403), false, false);
            assert_eq!(said, Refusal::Other, "{front}");
        }
    }

    #[test]
    fn an_effort_not_offered_takes_the_nearest() {
        let offered = ["low", "medium", "high"];
        assert_eq!(pick_effort(&offered, "HIGH"), Some("high"));
        assert_eq!(pick_effort(&offered, "max"), Some("high"));
        assert_eq!(pick_effort(&offered, "none"), Some("low"));
        assert_eq!(pick_effort(&["low", "high"], "medium"), Some("high"));
        assert_eq!(pick_effort(&offered, "turbo"), None);
        assert_eq!(pick_effort(&[], "low"), None);
    }
}
