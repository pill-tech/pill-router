//! Multi-signal session key extraction and the sticky session table.

use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

/// Where a session key came from (highest priority first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKeySource {
    AcpSessionId,
    Header,
    Body,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionKey {
    pub value: String,
    pub source: SessionKeySource,
    /// Header or body field the key was read from.
    pub field: String,
}

/// Session headers checked in priority order.
pub const SESSION_HEADERS: [&str; 4] = [
    "x-session-id",
    "x-opencode-session",
    "x-claude-code-session-id",
    "x-session-affinity",
];

/// Body fields checked in priority order (`metadata.user_id` is a nested path).
pub const SESSION_BODY_FIELDS: [&str; 4] = [
    "prompt_cache_key",
    "session_id",
    "conversation_id",
    "metadata.user_id",
];

/// Extract the strongest available session signal.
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
        let v = match cur {
            Value::String(s) if !s.trim().is_empty() => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        return Some(SessionKey {
            value: v,
            source: SessionKeySource::Body,
            field: path.to_string(),
        });
    }
    None
}

#[derive(Debug, Clone)]
struct Binding {
    target: String,
    last_used: DateTime<Utc>,
}

/// Sticky `(model, session) -> target` bindings with idle expiry.
#[derive(Debug, Default)]
pub struct AffinityTable {
    map: Mutex<HashMap<(String, String), Binding>>,
}

impl AffinityTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(
        &self,
        model: &str,
        session: &str,
        now: DateTime<Utc>,
        ttl: Duration,
    ) -> Option<String> {
        let mut g = self.map.lock();
        let key = (model.to_string(), session.to_string());
        match g.get(&key) {
            Some(b) if now - b.last_used <= ttl => Some(b.target.clone()),
            Some(_) => {
                g.remove(&key);
                None
            }
            None => None,
        }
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
        let g = self.map.lock();
        g.get(&(model.to_string(), session.to_string()))
            .filter(|b| now - b.last_used <= ttl)
            .map(|b| b.target.clone())
    }

    pub fn bind(&self, model: &str, session: &str, target: &str, now: DateTime<Utc>) {
        self.map.lock().insert(
            (model.to_string(), session.to_string()),
            Binding {
                target: target.to_string(),
                last_used: now,
            },
        );
    }

    pub fn unbind(&self, model: &str, session: &str) {
        self.map
            .lock()
            .remove(&(model.to_string(), session.to_string()));
    }

    pub fn prune(&self, now: DateTime<Utc>, ttl: Duration) -> usize {
        let mut g = self.map.lock();
        let before = g.len();
        g.retain(|_, b| now - b.last_used <= ttl);
        before - g.len()
    }

    pub fn len(&self) -> usize {
        self.map.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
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
}
