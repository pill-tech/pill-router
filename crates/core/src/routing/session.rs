//! Multi-signal session key extraction and the sticky session table.

use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

/// Where a session key came from (highest priority first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKeySource {
    AcpSessionId,
    Header,
    Body,
}

impl SessionKeySource {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::AcpSessionId => "acp_session_id",
            Self::Header => "header",
            Self::Body => "body",
        }
    }

    /// The stored text back; `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        [Self::AcpSessionId, Self::Header, Self::Body]
            .into_iter()
            .find(|v| v.as_str() == s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionKey {
    pub value: String,
    pub source: SessionKeySource,
    /// Header or body field the key was read from.
    pub field: String,
}

/// Session headers checked in priority order.
pub const SESSION_HEADERS: [&str; 9] = [
    "x-session-id",
    "x-opencode-session",
    "x-claude-code-session-id",
    "x-pill-thread-id",
    "x-thread-id",
    "x-anthropic-session-id",
    "x-session-affinity",
    "session-id",
    "session_id",
];

/// Body fields checked in priority order (`metadata.user_id` is a nested path).
pub const SESSION_BODY_FIELDS: [&str; 4] = [
    "prompt_cache_key",
    "session_id",
    "conversation_id",
    "metadata.user_id",
];

/// Extract the strongest available session signal.
///
/// Only per-conversation signals are used: a shared API key or bearer token is
/// never a session key (it would pin unrelated threads to one account).
pub fn extract_session_key<H>(
    acp_session_id: Option<&str>,
    header: H,
    body: Option<&Value>,
) -> Option<SessionKey>
where
    H: Fn(&str) -> Option<String>,
{
    if let Some(id) = acp_session_id.filter(|s| !s.trim().is_empty()) {
        return Some(SessionKey {
            value: id.to_string(),
            source: SessionKeySource::AcpSessionId,
            field: "sessionId".into(),
        });
    }
    for name in SESSION_HEADERS {
        if let Some(v) = header(name).filter(|v| !v.trim().is_empty()) {
            return Some(SessionKey {
                value: v.trim().to_string(),
                source: SessionKeySource::Header,
                field: name.to_string(),
            });
        }
    }
    let body = body?;
    for path in SESSION_BODY_FIELDS {
        let mut cur = body;
        let mut found = true;
        for seg in path.split('.') {
            match cur.get(seg) {
                Some(v) => cur = v,
                None => {
                    found = false;
                    break;
                }
            }
        }
        if !found {
            continue;
        }
        let v = if path == "metadata.user_id" {
            match normalize_user_id(cur) {
                Some(v) => v,
                None => continue,
            }
        } else {
            match cur {
                Value::String(s) if !s.trim().is_empty() => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            }
        };
        return Some(SessionKey {
            value: v,
            source: SessionKeySource::Body,
            field: path.to_string(),
        });
    }
    None
}

/// The stable per-conversation part of a `metadata.user_id`.
///
/// Claude Code sends either a JSON object (`{"device_id", "account_uuid",
/// "session_id"}`), the same object serialized as a string, or the legacy
/// `user_<hash>_account_<uuid>_session_<uuid>` string. Only the session id is
/// kept, so the key stays stable when the account part appears or changes
/// mid-conversation. The legacy suffix is only taken from strings of that
/// exact shape (so `alice_session_1` and `bob_session_1` stay distinct).
/// Anything else falls back to the trimmed raw value.
fn normalize_user_id(v: &Value) -> Option<String> {
    fn from_object(o: &serde_json::Map<String, Value>) -> Option<String> {
        ["session_id", "conversation_id"].iter().find_map(|k| {
            o.get(*k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
    }
    match v {
        Value::Object(o) => from_object(o),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                return None;
            }
            if s.starts_with('{')
                && let Ok(Value::Object(o)) = serde_json::from_str::<Value>(s)
                && let Some(id) = from_object(&o)
            {
                return Some(id);
            }
            let legacy = s.starts_with("user_") && s.contains("_account_");
            if legacy && let Some((_, suffix)) = s.rsplit_once("_session_") {
                let suffix = suffix.trim();
                if !suffix.is_empty() {
                    return Some(suffix.to_string());
                }
            }
            Some(s.to_string())
        }
        _ => None,
    }
}

/// SHA-256 hex of a raw session value. Bindings are only ever stored (in
/// memory and on disk) under this hash, never under the raw value.
pub fn session_hash(session: &str) -> String {
    hex::encode(Sha256::digest(session.as_bytes()))
}

/// A live binding: where the session is pinned and when it was last used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingInfo {
    pub target: String,
    pub last_used: DateTime<Utc>,
}

/// A binding change to mirror into persistent storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AffinityChange {
    Upsert {
        model: String,
        session_hash: String,
        target: String,
        last_used: DateTime<Utc>,
    },
    Remove {
        model: String,
        session_hash: String,
    },
}

type BindingKey = (String, String);

#[derive(Debug, Default)]
struct Inner {
    map: HashMap<BindingKey, BindingInfo>,
    /// Keys changed since the last [`AffinityTable::take_changes`] (only
    /// tracked once persistence is enabled).
    dirty: HashSet<BindingKey>,
    persist: bool,
}

impl Inner {
    fn mark(&mut self, key: &BindingKey) {
        if self.persist {
            self.dirty.insert(key.clone());
        }
    }
}

/// Sticky `(model, session) -> target` bindings with idle expiry.
///
/// Sessions are keyed by [`session_hash`]; raw session values are never kept.
#[derive(Debug, Default)]
pub struct AffinityTable {
    inner: Mutex<Inner>,
}

fn key(model: &str, session: &str) -> BindingKey {
    (model.to_string(), session_hash(session))
}

impl AffinityTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// The bound target, dropping the binding when it has been idle past `ttl`.
    pub fn get(
        &self,
        model: &str,
        session: &str,
        now: DateTime<Utc>,
        ttl: Duration,
    ) -> Option<String> {
        self.get_binding(model, session, now, ttl).map(|b| b.target)
    }

    /// Like [`AffinityTable::get`] but never mutates (expired bindings stay
    /// until the next real lookup or prune).
    pub fn peek(
        &self,
        model: &str,
        session: &str,
        now: DateTime<Utc>,
        ttl: Duration,
    ) -> Option<String> {
        self.peek_binding(model, session, now, ttl)
            .map(|b| b.target)
    }

    /// The binding with its last use, dropping it when idle past `ttl`.
    pub fn get_binding(
        &self,
        model: &str,
        session: &str,
        now: DateTime<Utc>,
        ttl: Duration,
    ) -> Option<BindingInfo> {
        let mut g = self.inner.lock();
        let k = key(model, session);
        match g.map.get(&k) {
            Some(b) if now - b.last_used <= ttl => Some(b.clone()),
            Some(_) => {
                g.map.remove(&k);
                g.mark(&k);
                None
            }
            None => None,
        }
    }

    /// Side-effect-free [`AffinityTable::get_binding`].
    pub fn peek_binding(
        &self,
        model: &str,
        session: &str,
        now: DateTime<Utc>,
        ttl: Duration,
    ) -> Option<BindingInfo> {
        self.inner
            .lock()
            .map
            .get(&key(model, session))
            .filter(|b| now - b.last_used <= ttl)
            .cloned()
    }

    /// Slide `last_used` forward without changing the target. Returns `false`
    /// when there is no binding. Never moves `last_used` backwards.
    pub fn touch(&self, model: &str, session: &str, now: DateTime<Utc>) -> bool {
        let mut g = self.inner.lock();
        let k = key(model, session);
        match g.map.get_mut(&k) {
            Some(b) => {
                if now > b.last_used {
                    b.last_used = now;
                    g.mark(&k);
                }
                true
            }
            None => false,
        }
    }

    pub fn bind(&self, model: &str, session: &str, target: &str, now: DateTime<Utc>) {
        let mut g = self.inner.lock();
        let k = key(model, session);
        g.map.insert(
            k.clone(),
            BindingInfo {
                target: target.to_string(),
                last_used: now,
            },
        );
        g.mark(&k);
    }

    pub fn unbind(&self, model: &str, session: &str) {
        let mut g = self.inner.lock();
        let k = key(model, session);
        if g.map.remove(&k).is_some() {
            g.mark(&k);
        }
    }

    /// Remove the binding only while it still points at `expected_target`, so
    /// a failure on an old target never drops a session that a concurrent
    /// request has already rebound elsewhere. Returns whether it was removed.
    pub fn unbind_if_target(&self, model: &str, session: &str, expected_target: &str) -> bool {
        let mut g = self.inner.lock();
        let k = key(model, session);
        if g.map.get(&k).is_some_and(|b| b.target == expected_target) {
            g.map.remove(&k);
            g.mark(&k);
            return true;
        }
        false
    }

    /// Re-install a persisted binding (already hashed) after a restart. Never
    /// replaces a binding that is newer, and is not reported as a change.
    pub fn restore(&self, model: &str, session_hash: &str, target: &str, last_used: DateTime<Utc>) {
        let mut g = self.inner.lock();
        let k = (model.to_string(), session_hash.to_string());
        let newer = g.map.get(&k).is_some_and(|b| b.last_used >= last_used);
        if !newer {
            g.map.insert(
                k,
                BindingInfo {
                    target: target.to_string(),
                    last_used,
                },
            );
        }
    }

    /// Start recording changes for [`AffinityTable::take_changes`].
    pub fn enable_persistence(&self) {
        self.inner.lock().persist = true;
    }

    /// Whether [`AffinityTable::take_changes`] has any to give.
    pub fn has_changes(&self) -> bool {
        !self.inner.lock().dirty.is_empty()
    }

    /// Drain the changes since the last call, coalesced per binding.
    pub fn take_changes(&self) -> Vec<AffinityChange> {
        let mut g = self.inner.lock();
        let dirty = std::mem::take(&mut g.dirty);
        let mut out: Vec<AffinityChange> = dirty
            .into_iter()
            .map(
                |(model, session_hash)| match g.map.get(&(model.clone(), session_hash.clone())) {
                    Some(b) => AffinityChange::Upsert {
                        model,
                        session_hash,
                        target: b.target.clone(),
                        last_used: b.last_used,
                    },
                    None => AffinityChange::Remove {
                        model,
                        session_hash,
                    },
                },
            )
            .collect();
        out.sort_by(|a, b| change_key(a).cmp(&change_key(b)));
        out
    }

    /// Put changes from a failed flush back, so the next flush writes them.
    /// The next flush reads each binding's state at that time, so an update
    /// made since the failed flush wins over the one that failed.
    pub fn requeue(&self, changes: &[AffinityChange]) {
        let mut g = self.inner.lock();
        for c in changes {
            let (model, session_hash) = change_key(c);
            let k = (model.to_string(), session_hash.to_string());
            g.mark(&k);
        }
    }

    /// Warm sessions per target: distinct sessions (across every model)
    /// whose binding was used within `warm_ttl` of `now`. Read-only: expired
    /// bindings are neither dropped nor reported as changes.
    pub fn warm_target_counts(
        &self,
        now: DateTime<Utc>,
        warm_ttl: Duration,
    ) -> HashMap<String, usize> {
        let g = self.inner.lock();
        let mut sessions: HashMap<&str, HashSet<&str>> = HashMap::new();
        for ((_, session_hash), b) in &g.map {
            if (now - b.last_used).max(Duration::zero()) <= warm_ttl {
                sessions
                    .entry(b.target.as_str())
                    .or_default()
                    .insert(session_hash.as_str());
            }
        }
        sessions
            .into_iter()
            .map(|(t, s)| (t.to_string(), s.len()))
            .collect()
    }

    /// Drop bindings idle past `ttl`. Storage is pruned separately by age.
    pub fn prune(&self, now: DateTime<Utc>, ttl: Duration) -> usize {
        let mut g = self.inner.lock();
        let before = g.map.len();
        g.map.retain(|_, b| now - b.last_used <= ttl);
        before - g.map.len()
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn change_key(c: &AffinityChange) -> (&str, &str) {
    match c {
        AffinityChange::Upsert {
            model,
            session_hash,
            ..
        }
        | AffinityChange::Remove {
            model,
            session_hash,
        } => (model, session_hash),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn priority_order() {
        let headers = |n: &str| match n {
            "x-opencode-session" => Some("oc-1".to_string()),
            "x-session-affinity" => Some("aff".to_string()),
            _ => None,
        };
        let body = json!({"prompt_cache_key": "pck", "metadata": {"user_id": "u"}});
        let k = extract_session_key(Some("acp-1"), headers, Some(&body)).unwrap();
        assert_eq!(k.source, SessionKeySource::AcpSessionId);
        let k = extract_session_key(None, headers, Some(&body)).unwrap();
        assert_eq!(
            (k.value.as_str(), k.field.as_str()),
            ("oc-1", "x-opencode-session")
        );
        let k = extract_session_key(None, |_| None, Some(&body)).unwrap();
        assert_eq!(k.value, "pck");
        let body2 = json!({"metadata": {"user_id": "user-42"}});
        let k = extract_session_key(None, |_| None, Some(&body2)).unwrap();
        assert_eq!(
            (k.value.as_str(), k.field.as_str()),
            ("user-42", "metadata.user_id")
        );
        assert!(extract_session_key(None, |_| None, Some(&json!({}))).is_none());
        let body3 = json!({"conversation_id": "c-9", "session_id": ""});
        assert_eq!(
            extract_session_key(None, |_| None, Some(&body3))
                .unwrap()
                .value,
            "c-9"
        );
    }

    #[test]
    fn affinity_ttl() {
        let t = AffinityTable::new();
        let now = Utc::now();
        t.bind("m", "s", "acct-1", now);
        assert_eq!(
            t.get("m", "s", now, Duration::seconds(10)).as_deref(),
            Some("acct-1")
        );
        assert!(
            t.get("other-model", "s", now, Duration::seconds(10))
                .is_none()
        );
        assert!(
            t.get("m", "s", now + Duration::seconds(11), Duration::seconds(10))
                .is_none()
        );
        assert!(t.is_empty());
    }

    #[test]
    fn new_headers_follow_existing_priority() {
        let all = |n: &str| Some(format!("v-{n}"));
        let k = extract_session_key(None, all, None).unwrap();
        assert_eq!(k.field, "x-session-id");
        for (i, name) in SESSION_HEADERS.iter().enumerate() {
            let only_from = |n: &str| SESSION_HEADERS[i..].contains(&n).then(|| format!("v-{n}"));
            let k = extract_session_key(None, only_from, None).unwrap();
            assert_eq!(k.field, *name);
            assert_eq!(k.value, format!("v-{name}"));
            assert_eq!(k.source, SessionKeySource::Header);
        }
        // Codex's underscore spelling is a session key, after `session-id`.
        let codex = |n: &str| (n == "session_id").then(|| "cx-1".to_string());
        let k = extract_session_key(None, codex, None).unwrap();
        assert_eq!((k.value.as_str(), k.field.as_str()), ("cx-1", "session_id"));
        let both = |n: &str| match n {
            "session-id" => Some("dash".to_string()),
            "session_id" => Some("under".to_string()),
            _ => None,
        };
        assert_eq!(
            extract_session_key(None, both, None).unwrap().field,
            "session-id"
        );
        let thread = |n: &str| (n == "x-pill-thread-id").then(|| " thr-1 ".to_string());
        assert_eq!(
            extract_session_key(None, thread, None).unwrap().value,
            "thr-1"
        );
        // A bare `authorization` / `x-api-key` header is never a session key.
        let creds = |n: &str| {
            matches!(n, "authorization" | "x-api-key").then(|| "Bearer sk-shared".to_string())
        };
        assert!(extract_session_key(None, creds, Some(&json!({}))).is_none());
    }

    #[test]
    fn claude_code_user_id_formats_normalize_to_the_session_id() {
        let sid = "0b7e2f0c-6a1d-4c55-9f3e-2b1c0d9e8f71";
        let legacy_a = format!("user_abc123_account__session_{sid}");
        let legacy_b =
            format!("user_abc123_account_1f2e3d4c-0000-4000-8000-000000000001_session_{sid}");
        let json_str_a =
            json!({"device_id": "dev-1", "account_uuid": "", "session_id": sid}).to_string();
        let json_str_b =
            json!({"device_id": "dev-1", "account_uuid": "acct-uuid-2", "session_id": sid})
                .to_string();
        for user_id in [
            json!(legacy_a),
            json!(legacy_b),
            json!(json_str_a),
            json!(json_str_b),
            json!({"device_id": "dev-1", "account_uuid": "acct-uuid-3", "session_id": sid}),
            json!({"conversation_id": sid}),
        ] {
            let body = json!({"metadata": {"user_id": user_id}});
            let k = extract_session_key(None, |_| None, Some(&body)).unwrap();
            assert_eq!(k.value, sid, "user_id {user_id}");
            assert_eq!(k.field, "metadata.user_id");
            assert_eq!(k.source, SessionKeySource::Body);
        }
        // Without a session part the trimmed raw value is used.
        let body = json!({"metadata": {"user_id": "  user_abc_account_xyz "}});
        assert_eq!(
            extract_session_key(None, |_| None, Some(&body))
                .unwrap()
                .value,
            "user_abc_account_xyz"
        );
        // A JSON string without `session_id` falls back to the raw string.
        let raw = json!({"device_id": "d"}).to_string();
        let body = json!({"metadata": {"user_id": raw.clone()}});
        assert_eq!(
            extract_session_key(None, |_| None, Some(&body))
                .unwrap()
                .value,
            raw
        );
        // Empty or unusable values are skipped.
        for bad in [
            json!(""),
            json!("   "),
            json!({}),
            json!({"session_id": ""}),
            json!(null),
            json!(["x"]),
        ] {
            let body = json!({"metadata": {"user_id": bad}});
            assert!(extract_session_key(None, |_| None, Some(&body)).is_none());
        }
        // A trailing `_session_` with nothing after it keeps the raw value.
        let body = json!({"metadata": {"user_id": "user_x_account_y_session_"}});
        assert_eq!(
            extract_session_key(None, |_| None, Some(&body))
                .unwrap()
                .value,
            "user_x_account_y_session_"
        );
    }

    #[test]
    fn only_the_claude_code_legacy_shape_is_cut_to_its_session_part() {
        let key = |user_id: &str| {
            extract_session_key(
                None,
                |_| None,
                Some(&json!({"metadata": {"user_id": user_id}})),
            )
            .unwrap()
            .value
        };
        // unrelated ids sharing a `_session_` suffix never collide
        assert_eq!(key("alice_session_1"), "alice_session_1");
        assert_eq!(key("bob_session_1"), "bob_session_1");
        assert_ne!(key("alice_session_1"), key("bob_session_1"));
        // `user_` prefix without `_account_` is not the legacy shape
        assert_eq!(key("user_abc_session_9"), "user_abc_session_9");
        // the legacy shape still reduces to the session id
        assert_eq!(key("user_abc_account_x_session_9"), "9");
    }

    #[test]
    fn requeued_changes_are_written_again_with_the_latest_state() {
        let t = AffinityTable::new();
        let now = Utc::now();
        t.enable_persistence();
        t.bind("m", "s1", "acct:a", now);
        t.bind("m", "s2", "acct:a", now);
        t.unbind("m", "s2");
        let failed = t.take_changes();
        assert_eq!(failed.len(), 2);
        assert!(t.take_changes().is_empty());
        // s1 moves while the failed batch is waiting
        t.bind("m", "s1", "acct:b", now + Duration::seconds(1));
        t.requeue(&failed);
        let again = t.take_changes();
        assert_eq!(again.len(), 2);
        assert!(again.contains(&AffinityChange::Upsert {
            model: "m".into(),
            session_hash: session_hash("s1"),
            target: "acct:b".into(),
            last_used: now + Duration::seconds(1),
        }));
        assert!(again.contains(&AffinityChange::Remove {
            model: "m".into(),
            session_hash: session_hash("s2"),
        }));
    }

    #[test]
    fn bindings_are_keyed_by_hash_and_slide_on_touch() {
        let t = AffinityTable::new();
        let now = Utc::now();
        let ttl = Duration::seconds(60);
        t.bind("m", "raw-session", "acct:a", now);
        assert!(!format!("{t:?}").contains("raw-session"));
        assert_eq!(session_hash("raw-session").len(), 64);
        assert!(t.touch("m", "raw-session", now + Duration::seconds(50)));
        // Without the touch this would have expired at +70s.
        let b = t
            .get_binding("m", "raw-session", now + Duration::seconds(70), ttl)
            .unwrap();
        assert_eq!(b.target, "acct:a");
        assert_eq!(b.last_used, now + Duration::seconds(50));
        // touch never moves backwards and never creates a binding
        assert!(t.touch("m", "raw-session", now));
        assert_eq!(
            t.peek_binding("m", "raw-session", now + Duration::seconds(50), ttl)
                .unwrap()
                .last_used,
            now + Duration::seconds(50)
        );
        assert!(!t.touch("m", "other", now));
        assert_eq!(t.len(), 1);
        // peek never drops an expired binding; get does
        let late = now + Duration::seconds(500);
        assert!(t.peek_binding("m", "raw-session", late, ttl).is_none());
        assert_eq!(t.len(), 1);
        assert!(t.get_binding("m", "raw-session", late, ttl).is_none());
        assert!(t.is_empty());
    }

    #[test]
    fn warm_target_counts_are_distinct_sessions_and_read_only() {
        let t = AffinityTable::new();
        let now = Utc::now();
        let warm = Duration::seconds(600);
        t.enable_persistence();
        // One session bound under two models counts once per target.
        t.bind("m1", "s1", "acct:a", now);
        t.bind("m2", "s1", "acct:a", now - Duration::seconds(30));
        t.bind("m1", "s2", "acct:a", now - Duration::seconds(600));
        t.bind("m1", "s3", "acct:b", now);
        // Idle past the warm window: not counted, and not dropped.
        t.bind("m1", "s4", "acct:b", now - Duration::seconds(601));
        // Last used in the future (clock skew) still counts as warm.
        t.bind("m1", "s5", "api:p", now + Duration::seconds(5));
        let _ = t.take_changes();
        let counts = t.warm_target_counts(now, warm);
        assert_eq!(counts.get("acct:a"), Some(&2));
        assert_eq!(counts.get("acct:b"), Some(&1));
        assert_eq!(counts.get("api:p"), Some(&1));
        assert_eq!(counts.len(), 3);
        assert_eq!(t.len(), 6);
        assert!(t.take_changes().is_empty());
        assert!(
            AffinityTable::new()
                .warm_target_counts(now, warm)
                .is_empty()
        );
    }

    #[test]
    fn changes_are_tracked_only_when_persisting_and_restore_is_silent() {
        let t = AffinityTable::new();
        let now = Utc::now();
        t.bind("m", "s1", "acct:a", now);
        assert!(t.take_changes().is_empty());
        t.enable_persistence();
        t.bind("m", "s1", "acct:b", now);
        t.touch("m", "s1", now + Duration::seconds(1));
        t.bind("m", "s2", "acct:a", now);
        t.unbind("m", "s2");
        let changes = t.take_changes();
        assert_eq!(changes.len(), 2);
        assert!(changes.contains(&AffinityChange::Upsert {
            model: "m".into(),
            session_hash: session_hash("s1"),
            target: "acct:b".into(),
            last_used: now + Duration::seconds(1),
        }));
        assert!(changes.contains(&AffinityChange::Remove {
            model: "m".into(),
            session_hash: session_hash("s2"),
        }));
        assert!(t.take_changes().is_empty());
        // restore installs by hash, keeps newer bindings and reports nothing
        t.restore("m", &session_hash("s3"), "acct:c", now);
        t.restore(
            "m",
            &session_hash("s1"),
            "acct:z",
            now - Duration::seconds(5),
        );
        assert!(t.take_changes().is_empty());
        let ttl = Duration::hours(1);
        assert_eq!(t.peek("m", "s3", now, ttl).as_deref(), Some("acct:c"));
        assert_eq!(t.peek("m", "s1", now, ttl).as_deref(), Some("acct:b"));
    }
    #[test]
    fn unbind_if_target_only_drops_the_matching_binding() {
        let t = AffinityTable::new();
        let now = Utc::now();
        let ttl = Duration::hours(1);
        t.enable_persistence();
        t.bind("m", "s", "acct:a", now);
        let _ = t.take_changes();
        // Rebound elsewhere: a failure on the old target keeps the new binding.
        t.bind("m", "s", "acct:b", now);
        let _ = t.take_changes();
        assert!(!t.unbind_if_target("m", "s", "acct:a"));
        assert_eq!(t.peek("m", "s", now, ttl).as_deref(), Some("acct:b"));
        assert!(t.take_changes().is_empty());
        // Still bound to the failing target: removed and reported.
        assert!(t.unbind_if_target("m", "s", "acct:b"));
        assert!(t.peek("m", "s", now, ttl).is_none());
        assert_eq!(
            t.take_changes(),
            vec![AffinityChange::Remove {
                model: "m".into(),
                session_hash: session_hash("s"),
            }]
        );
        // No binding at all.
        assert!(!t.unbind_if_target("m", "s", "acct:b"));
        assert!(!t.unbind_if_target("other", "s", "acct:b"));
    }
}
