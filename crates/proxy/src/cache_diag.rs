//! Bounded in-memory ring of recent cache diagnostics, for joining client
//! transcripts (which record the reply's `id`, not HTTP headers)
//! with the router's cache lane, route reason and prefix digests.
//!
//! Every entry carries what the `x-pill-router-*` headers and the
//! `pill_router::cache_diag` log line carry, plus token counts: closed enums,
//! keyed digests, counters and the client-visible message id. Never prompt text,
//! account ids or labels, credentials or session keys. Nothing is persisted:
//! the ring lives and dies with the process. `x-pill-private` replies and
//! failed-over attempts are never recorded.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};

/// Entries held; the oldest is dropped first.
pub const CACHE_DIAG_RING_CAP: usize = 8192;
/// Most message ids one lookup may name.
pub const MAX_LOOKUP_MESSAGE_IDS: usize = 256;
/// Longest message id recorded or looked up.
pub const MAX_MESSAGE_ID_LEN: usize = 128;
/// Entries a lookup returns when it names no limit.
pub const DEFAULT_LOOKUP_LIMIT: usize = 200;
/// Most entries one lookup returns.
pub const MAX_LOOKUP_LIMIT: usize = 1000;

/// One served reply's cache diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CacheDiagEntry {
    /// The message id the client received (`msg_...`, `chatcmpl-...`,
    /// `resp_...`): the upstream's on passthrough, else the one the router's
    /// translation wrote.
    pub message_id: Option<String>,
    /// When the reply finished, in Unix epoch milliseconds.
    pub at_ms: i64,
    pub model: String,
    pub cache_cohort: String,
    pub route_switch_reason: String,
    pub transport: String,
    /// `passthrough`, `translated` or `acp`.
    pub mode: String,
    pub prefix_hash: Option<String>,
    pub breakpoint_hashes: Option<String>,
    pub prev_prefix_match: String,
    pub sanitizer_modified: bool,
    /// `acp_session_id`, `header`, `body` or `none`.
    pub session_source: String,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_write_5m_tokens: u64,
    pub cache_write_1h_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub ttft_ms: u64,
    pub wait_ms: u64,
}

/// A client-visible message id worth recording: non-empty, at most
/// [`MAX_MESSAGE_ID_LEN`] bytes of printable ASCII. Anything else is
/// dropped rather than truncated, so a recorded id always matches the
/// client's transcript exactly.
pub fn valid_message_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_MESSAGE_ID_LEN && id.bytes().all(|b| b.is_ascii_graphic())
}

/// A validated lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheDiagQuery {
    message_ids: HashSet<String>,
    since_ms: Option<i64>,
    limit: usize,
}

impl CacheDiagQuery {
    /// `message_ids` are trimmed, emptied ones dropped and duplicates folded.
    /// More than [`MAX_LOOKUP_MESSAGE_IDS`] distinct ids, or one longer than
    /// [`MAX_MESSAGE_ID_LEN`], is refused. `limit` defaults to
    /// [`DEFAULT_LOOKUP_LIMIT`] and is clamped to `1..=MAX_LOOKUP_LIMIT`.
    pub fn new<I, S>(
        message_ids: I,
        since_ms: Option<i64>,
        limit: Option<usize>,
    ) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut ids = HashSet::new();
        for id in message_ids {
            let id = id.as_ref().trim();
            if id.is_empty() {
                continue;
            }
            if id.len() > MAX_MESSAGE_ID_LEN {
                return Err(format!(
                    "a message id is longer than {MAX_MESSAGE_ID_LEN} bytes"
                ));
            }
            ids.insert(id.to_string());
            if ids.len() > MAX_LOOKUP_MESSAGE_IDS {
                return Err(format!(
                    "at most {MAX_LOOKUP_MESSAGE_IDS} message ids per lookup"
                ));
            }
        }
        Ok(Self {
            message_ids: ids,
            since_ms,
            limit: limit
                .unwrap_or(DEFAULT_LOOKUP_LIMIT)
                .clamp(1, MAX_LOOKUP_LIMIT),
        })
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    fn matches(&self, e: &CacheDiagEntry) -> bool {
        if self.since_ms.is_some_and(|s| e.at_ms < s) {
            return false;
        }
        self.message_ids.is_empty()
            || e.message_id
                .as_deref()
                .is_some_and(|id| self.message_ids.contains(id))
    }
}

/// A lookup's answer: matching entries, newest first, and the ring's state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CacheDiagLookup {
    pub entries: Vec<CacheDiagEntry>,
    pub buffer_capacity: usize,
    pub buffered: usize,
    /// `at_ms` of the oldest entry held; `None` when the ring is empty.
    pub oldest_at_ms: Option<i64>,
}

/// The ring itself (see the module docs).
pub struct CacheDiagRing {
    cap: usize,
    entries: Mutex<VecDeque<CacheDiagEntry>>,
}

impl Default for CacheDiagRing {
    fn default() -> Self {
        Self::with_capacity(CACHE_DIAG_RING_CAP)
    }
}

impl std::fmt::Debug for CacheDiagRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheDiagRing")
            .field("cap", &self.cap)
            .field("len", &self.len())
            .finish()
    }
}

impl CacheDiagRing {
    pub fn with_capacity(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            cap,
            entries: Mutex::new(VecDeque::with_capacity(cap.min(1024))),
        }
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Append, dropping the oldest entries past the capacity.
    pub fn push(&self, entry: CacheDiagEntry) {
        let mut g = self.entries.lock();
        while g.len() >= self.cap {
            g.pop_front();
        }
        g.push_back(entry);
    }

    /// Matching entries, newest first, at most `q.limit()` of them.
    pub fn lookup(&self, q: &CacheDiagQuery) -> CacheDiagLookup {
        let g = self.entries.lock();
        CacheDiagLookup {
            entries: g
                .iter()
                .rev()
                .filter(|e| q.matches(e))
                .take(q.limit)
                .cloned()
                .collect(),
            buffer_capacity: self.cap,
            buffered: g.len(),
            oldest_at_ms: g.front().map(|e| e.at_ms),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: Option<&str>, at_ms: i64) -> CacheDiagEntry {
        CacheDiagEntry {
            message_id: id.map(str::to_string),
            at_ms,
            model: "claude-opus-5-5".into(),
            cache_cohort: "c1_0011223344556677".into(),
            route_switch_reason: "sticky_hit".into(),
            transport: "http_oauth".into(),
            mode: "passthrough".into(),
            prefix_hash: Some("p1_0011223344556677".into()),
            breakpoint_hashes: None,
            prev_prefix_match: "hit".into(),
            sanitizer_modified: false,
            session_source: "header".into(),
            cache_read_tokens: 1,
            cache_write_tokens: 2,
            cache_write_5m_tokens: 0,
            cache_write_1h_tokens: 2,
            input_tokens: 3,
            output_tokens: 4,
            ttft_ms: 5,
            wait_ms: 0,
        }
    }

    fn q(ids: &[&str], since: Option<i64>, limit: Option<usize>) -> CacheDiagQuery {
        CacheDiagQuery::new(ids.iter().copied(), since, limit).unwrap()
    }

    #[test]
    fn the_ring_is_bounded_and_drops_the_oldest() {
        let r = CacheDiagRing::default();
        assert_eq!(r.capacity(), CACHE_DIAG_RING_CAP);
        for i in 0..(CACHE_DIAG_RING_CAP as i64 + 10) {
            r.push(entry(Some(&format!("msg_{i}")), i));
        }
        assert_eq!(r.len(), CACHE_DIAG_RING_CAP);
        let all = r.lookup(&q(&[], None, Some(MAX_LOOKUP_LIMIT)));
        assert_eq!(all.buffered, CACHE_DIAG_RING_CAP);
        assert_eq!(all.buffer_capacity, CACHE_DIAG_RING_CAP);
        assert_eq!(all.oldest_at_ms, Some(10));
        assert!(r.lookup(&q(&["msg_9"], None, None)).entries.is_empty());
        assert_eq!(r.lookup(&q(&["msg_10"], None, None)).entries.len(), 1);
    }

    #[test]
    fn lookups_filter_order_and_limit() {
        let r = CacheDiagRing::with_capacity(16);
        assert_eq!(r.lookup(&q(&[], None, None)).oldest_at_ms, None);
        for (id, at) in [
            (Some("msg_a"), 100),
            (None, 200),
            (Some("msg_b"), 300),
            (Some("msg_a"), 400),
        ] {
            r.push(entry(id, at));
        }
        // Newest first.
        let at = |l: CacheDiagLookup| l.entries.iter().map(|e| e.at_ms).collect::<Vec<_>>();
        assert_eq!(at(r.lookup(&q(&[], None, None))), [400, 300, 200, 100]);
        // By message id (trimmed, deduplicated, empties ignored).
        assert_eq!(
            at(r.lookup(&q(&[" msg_a ", "msg_a", ""], None, None))),
            [400, 100]
        );
        assert_eq!(
            at(r.lookup(&q(&["msg_a", "msg_b"], None, None))),
            [400, 300, 100]
        );
        assert!(r.lookup(&q(&["msg_zzz"], None, None)).entries.is_empty());
        // `since_ms` is inclusive, alone or with ids.
        assert_eq!(at(r.lookup(&q(&[], Some(300), None))), [400, 300]);
        assert_eq!(at(r.lookup(&q(&["msg_a"], Some(101), None))), [400]);
        // Limits clamp to 1..=1000 and keep the newest.
        assert_eq!(at(r.lookup(&q(&[], None, Some(2)))), [400, 300]);
        assert_eq!(at(r.lookup(&q(&[], None, Some(0)))), [400]);
        assert_eq!(q(&[], None, None).limit(), DEFAULT_LOOKUP_LIMIT);
        assert_eq!(q(&[], None, Some(99_999)).limit(), MAX_LOOKUP_LIMIT);
    }

    #[test]
    fn oversized_lookups_are_refused() {
        let ids: Vec<String> = (0..=MAX_LOOKUP_MESSAGE_IDS)
            .map(|i| format!("msg_{i}"))
            .collect();
        assert!(CacheDiagQuery::new(&ids, None, None).is_err());
        assert!(CacheDiagQuery::new(&ids[..MAX_LOOKUP_MESSAGE_IDS], None, None).is_ok());
        // Duplicates count once.
        let dup = vec!["msg_1"; 1000];
        assert!(CacheDiagQuery::new(dup, None, None).is_ok());
        let long = "m".repeat(MAX_MESSAGE_ID_LEN + 1);
        assert!(CacheDiagQuery::new([long.as_str()], None, None).is_err());
    }

    #[test]
    fn only_clean_bounded_message_ids_are_recorded() {
        assert!(valid_message_id("msg_01ABC"));
        assert!(valid_message_id("chatcmpl-123"));
        assert!(!valid_message_id(""));
        assert!(!valid_message_id("msg with space"));
        assert!(!valid_message_id(&"m".repeat(MAX_MESSAGE_ID_LEN + 1)));
        assert!(valid_message_id(&"m".repeat(MAX_MESSAGE_ID_LEN)));
    }
}
