//! Zero-PII prompt-cache diagnostics for committed responses.
//!
//! Every committed `/v1/*` model-inference reply carries `x-pill-router-*`
//! headers that
//! say which cache lane served it, why the route kept or left the session's
//! account, and whether the outbound cacheable prefix still matches the one
//! the session last sent on the same lane kind (see [`PrefixLaneKey`]). Every value is a closed enum or a short keyed
//! digest (HMAC under a vault-derived subkey): no prompt text, account id,
//! API key or session value ever appears in a header, the log line or the
//! in-memory tracker.
//!
//! `x-pill-private` replies carry none of these cache headers: no prefix
//! digest is computed, no tracker entry is read or written, and no ring
//! entry or correlation log line is recorded. The speed headers are the one
//! exception (see [`CommitDiag::apply_headers`]): they say nothing about the
//! prompt or the session, and a caller needs them to bill a reply at the
//! speed it actually ran at.

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use lru::LruCache;
use parking_lot::Mutex;
use pill_router_core::routing::{AffinityDecision, MODEL_UNSUPPORTED, OrgBoard, SessionKeySource};
use pill_router_core::{ApiDialect, DiagnosticHasher, Vault};
use serde_json::Value;
use std::num::NonZeroUsize;

use crate::canonical::CanonicalRequest;

pub const HEADER_CACHE_COHORT: &str = "x-pill-router-cache-cohort";
pub const HEADER_ROUTE_SWITCH_REASON: &str = "x-pill-router-route-switch-reason";
pub const HEADER_TRANSPORT: &str = "x-pill-router-transport";
pub const HEADER_PREFIX_HASH: &str = "x-pill-router-prefix-hash";
pub const HEADER_BREAKPOINT_HASHES: &str = "x-pill-router-breakpoint-hashes";
pub const HEADER_PREV_PREFIX_MATCH: &str = "x-pill-router-prev-prefix-match";

/// Sessions whose last committed prefix is remembered.
pub const CACHE_PREFIX_TRACKER_CAPACITY: usize = 4096;
/// Anthropic honours at most this many explicit `cache_control` breakpoints.
pub const MAX_EXPLICIT_BREAKPOINTS: usize = 4;

const COHORT_DOMAIN: &str = "cache_cohort:v1";
const ORG_COHORT_DOMAIN: &str = "org_cohort:v1";
const PREFIX_DOMAIN: &str = "prefix:v1";
const BREAKPOINT_DOMAIN: &str = "breakpoint:v1";
const CACHE_CONTROL: &str = "cache_control";

/// How the committed reply reached its upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransportKind {
    HttpOauth,
    Acp,
    Api,
}

impl TransportKind {
    pub const ALL: [TransportKind; 3] = [Self::HttpOauth, Self::Acp, Self::Api];

    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::HttpOauth => "http_oauth",
            Self::Acp => "acp",
            Self::Api => "api",
        }
    }
}

/// Why the committed target is (or is not) the session's sticky one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RouteSwitchReason {
    StickyHit,
    StickyWaitHit,
    NewBinding,
    NoSession,
    ColdRotation,
    FailoverHardLock,
    FailoverTransientLock,
    FailoverExhausted,
    FailoverBusy,
    FailoverAttemptError,
    FailoverTransportFallback,
    FailoverRemoved,
    /// The sticky target cannot take the request's media (the target that
    /// serves binds the session as usual).
    FailoverMediaUnsupported,
}

impl RouteSwitchReason {
    pub const ALL: [RouteSwitchReason; 13] = [
        Self::StickyHit,
        Self::StickyWaitHit,
        Self::NewBinding,
        Self::NoSession,
        Self::ColdRotation,
        Self::FailoverHardLock,
        Self::FailoverTransientLock,
        Self::FailoverExhausted,
        Self::FailoverBusy,
        Self::FailoverAttemptError,
        Self::FailoverTransportFallback,
        Self::FailoverRemoved,
        Self::FailoverMediaUnsupported,
    ];

    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::StickyHit => "sticky_hit",
            Self::StickyWaitHit => "sticky_wait_hit",
            Self::NewBinding => "new_binding",
            Self::NoSession => "no_session",
            Self::ColdRotation => "cold_rotation",
            Self::FailoverHardLock => "failover_hard_lock",
            Self::FailoverTransientLock => "failover_transient_lock",
            Self::FailoverExhausted => "failover_exhausted",
            Self::FailoverBusy => "failover_busy",
            Self::FailoverAttemptError => "failover_attempt_error",
            Self::FailoverTransportFallback => "failover_transport_fallback",
            Self::FailoverRemoved => "failover_removed",
            Self::FailoverMediaUnsupported => "failover_media_unsupported",
        }
    }
}

/// How this turn's outbound prefix compares with the session's last one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrevPrefixMatch {
    /// The prefix up to last turn's final breakpoint (or the static prefix
    /// when it had none) is byte-identical.
    Hit,
    /// It changed.
    Mutated,
    /// This turn is too short to reach last turn's final breakpoint.
    Shrunk,
    /// Nothing to compare with: no session, or its first committed turn.
    None,
}

impl PrevPrefixMatch {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Mutated => "mutated",
            Self::Shrunk => "shrunk",
            Self::None => "none",
        }
    }
}

/// `snake_case` name of a session key's source, for the correlation log.
pub const fn session_source_str(s: SessionKeySource) -> &'static str {
    s.as_str()
}

/// `c1_<16 hex>`: keyed digest of the lane the reply was served from.
/// `lane_key` is `acct:<id>` for a subscription account or
/// `api:<provider>:<key id>` for an API provider key; only its digest leaves.
pub fn cache_cohort(vault: &Vault, transport: TransportKind, lane_key: &str) -> String {
    let d = vault.diagnostic_hmac(
        COHORT_DOMAIN,
        &[transport.as_str().as_bytes(), lane_key.as_bytes()],
    );
    format!("c1_{}", hex::encode(&d[..8]))
}

/// `o1_<12 hex>`: keyed digest of the provider organization that served the
/// reply, so log lines can tell same-organization moves (shared prompt
/// cache) from cross-organization ones without naming the organization.
pub fn org_cohort(vault: &Vault, org_ref: &str) -> String {
    let d = vault.diagnostic_hmac(ORG_COHORT_DOMAIN, &[org_ref.as_bytes()]);
    format!("o1_{}", hex::encode(&d[..6]))
}

/// The `org_cohort` a committed reply logs: none for a private request or
/// an account whose organization is unknown (blank counts as unknown).
pub fn commit_org_cohort(vault: &Vault, private: bool, org_ref: Option<&str>) -> Option<String> {
    if private {
        return None;
    }
    org_ref
        .map(str::trim)
        .filter(|o| !o.is_empty())
        .map(|o| org_cohort(vault, o))
}

/// [`commit_org_cohort`] for the lane a reply was served from: a
/// subscription seat (`acct:<id>`) logs its organization's cohort; an API
/// target (`api:...`) has none.
pub fn target_org_cohort(
    vault: &Vault,
    orgs: &OrgBoard,
    private: bool,
    target_key: &str,
) -> Option<String> {
    let org = target_key.strip_prefix("acct:").and_then(|id| orgs.get(id));
    commit_org_cohort(vault, private, org.as_deref())
}

/// Reason class of a router `AffinityDecision::Failover` skip reason.
pub fn failover_reason(reason: &str) -> RouteSwitchReason {
    if reason.starts_with("LOCKED:Hard")
        || reason.starts_with(MODEL_UNSUPPORTED)
        || reason == pill_router_core::quota::PLAN_NOT_INCLUDED
    {
        RouteSwitchReason::FailoverHardLock
    } else if reason.starts_with("LOCKED:Transient") {
        RouteSwitchReason::FailoverTransientLock
    } else if reason.starts_with("EXHAUSTED")
        || reason.starts_with("INELIGIBLE")
        || reason.starts_with("CIRCUIT_OPEN")
    {
        RouteSwitchReason::FailoverExhausted
    } else if reason == pill_router_core::quota::DISABLED
        || reason == pill_router_core::routing::UNKNOWN_TARGET
        || reason == "target no longer in route"
    {
        RouteSwitchReason::FailoverRemoved
    } else {
        RouteSwitchReason::FailoverAttemptError
    }
}

/// The reason for a reply committed on `committed` (a target key).
///
/// `transport_fallback`: the sticky account served through its harness after
/// its HTTP OAuth transport was refused. `waited_ms`: time this request spent
/// waiting out the sticky account's short locks. `sticky_fail`: why the
/// sticky lead failed during this request, when it did.
pub fn route_switch_reason(
    decision: &AffinityDecision,
    committed: &str,
    transport_fallback: bool,
    waited_ms: u64,
    sticky_fail: Option<RouteSwitchReason>,
) -> RouteSwitchReason {
    match decision {
        AffinityDecision::None => RouteSwitchReason::NoSession,
        AffinityDecision::NewBinding => RouteSwitchReason::NewBinding,
        AffinityDecision::ColdRotation { from, .. } => {
            if committed == from {
                RouteSwitchReason::StickyHit
            } else {
                RouteSwitchReason::ColdRotation
            }
        }
        AffinityDecision::Failover { reason, .. } => failover_reason(reason),
        AffinityDecision::Hit { target } | AffinityDecision::WaitThenUse { target, .. } => {
            if committed == target {
                if transport_fallback {
                    RouteSwitchReason::FailoverTransportFallback
                } else if waited_ms > 0 {
                    RouteSwitchReason::StickyWaitHit
                } else {
                    RouteSwitchReason::StickyHit
                }
            } else {
                sticky_fail.unwrap_or(RouteSwitchReason::FailoverAttemptError)
            }
        }
    }
}

// ------------------------------------------------------------ prefix state

/// Where a cache breakpoint sits, in Anthropic's cache order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BreakpointLoc {
    Tool(usize),
    System(usize),
    /// `block_idx` is `None` for string content.
    Message {
        msg_idx: usize,
        block_idx: Option<usize>,
    },
}

impl BreakpointLoc {
    fn label(&self) -> String {
        match self {
            Self::Tool(_) => "t".into(),
            Self::System(_) => "s".into(),
            Self::Message { msg_idx, .. } => format!("m{msg_idx}"),
        }
    }
}

/// A breakpoint's location and the first 6 bytes of the keyed cumulative
/// digest of everything up to and including its block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackedBreakpoint {
    pub loc: BreakpointLoc,
    pub digest: [u8; 6],
}

/// What is remembered of a session's last committed turn: fixed-size digests
/// and indices only, never prompt text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrevPrefixState {
    pub static_prefix: [u8; 8],
    pub last_bp: Option<TrackedBreakpoint>,
}

/// The kind of lane an outbound prefix was built for. Its cache only warms
/// for the same transport, wire dialect and upstream model, so a session's
/// prefix is compared only with what it last sent on the same lane kind.
/// Accounts of one transport and the keys of one API provider share it, so
/// a failover or key rotation still compares the client's prompt.
/// Holds no account id, key or prompt text.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PrefixLaneKey {
    pub transport: TransportKind,
    /// `None` for a harness (ACP) request.
    pub dialect: Option<ApiDialect>,
    pub upstream_model: String,
}

impl PrefixLaneKey {
    pub fn new(
        transport: TransportKind,
        dialect: Option<ApiDialect>,
        upstream_model: impl Into<String>,
    ) -> Self {
        Self {
            transport,
            dialect,
            upstream_model: upstream_model.into(),
        }
    }
}

type TrackerKey = (String, String, PrefixLaneKey);

/// Bounded in-memory map
/// `(canonical model, session hash, lane kind) -> PrevPrefixState`.
/// Written only when a reply commits; never for `x-pill-private` requests.
pub struct CachePrefixTracker {
    entries: Mutex<LruCache<TrackerKey, PrevPrefixState>>,
}

impl Default for CachePrefixTracker {
    fn default() -> Self {
        Self::with_capacity(CACHE_PREFIX_TRACKER_CAPACITY)
    }
}

impl std::fmt::Debug for CachePrefixTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachePrefixTracker")
            .field("len", &self.len())
            .finish()
    }
}

impl CachePrefixTracker {
    pub fn with_capacity(cap: usize) -> Self {
        let cap = NonZeroUsize::new(cap.max(1)).expect("non-zero capacity");
        Self {
            entries: Mutex::new(LruCache::new(cap)),
        }
    }

    /// The session's last committed state on `lane`, without refreshing its
    /// recency.
    pub fn get(
        &self,
        model: &str,
        session_hash: &str,
        lane: &PrefixLaneKey,
    ) -> Option<PrevPrefixState> {
        self.entries
            .lock()
            .peek(&(model.to_string(), session_hash.to_string(), lane.clone()))
            .copied()
    }

    pub fn record(
        &self,
        model: &str,
        session_hash: &str,
        lane: &PrefixLaneKey,
        state: PrevPrefixState,
    ) {
        self.entries.lock().put(
            (model.to_string(), session_hash.to_string(), lane.clone()),
            state,
        );
    }

    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One attempt's outbound prefix analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixDiag {
    pub prefix: [u8; 8],
    /// `b1:<loc>:<ttl>:<12 hex>` entries, in cache order.
    pub breakpoints: Vec<String>,
    pub last_bp: Option<TrackedBreakpoint>,
    pub prev_match: PrevPrefixMatch,
}

impl PrefixDiag {
    /// `p1_<16 hex>`.
    pub fn prefix_hash(&self) -> String {
        format!("p1_{}", hex::encode(self.prefix))
    }

    /// The breakpoint header value, when the body has any breakpoint.
    pub fn breakpoint_header(&self) -> Option<String> {
        (!self.breakpoints.is_empty()).then(|| self.breakpoints.join(","))
    }

    /// What the tracker keeps once this attempt commits.
    pub fn state(&self) -> PrevPrefixState {
        PrevPrefixState {
            static_prefix: self.prefix,
            last_bp: self.last_bp,
        }
    }
}

/// Analyse an outbound JSON body in `dialect` (after sanitizing,
/// normalization and translation), against the session's last state.
pub fn analyze_json(
    vault: &Vault,
    dialect: ApiDialect,
    upstream_model: &str,
    anthropic_beta: Option<&str>,
    body: &Value,
    prev: Option<&PrevPrefixState>,
) -> PrefixDiag {
    let mut h = vault.diagnostic_hasher(PREFIX_DOMAIN);
    h.update_part(dialect.as_str().as_bytes());
    h.update_part(upstream_model.as_bytes());
    match dialect {
        ApiDialect::AnthropicMessages => {
            h.update_part(anthropic_beta.unwrap_or("").as_bytes());
            h.update_part(&json_part(body.get("thinking")));
            absorb_list(&mut h, b"tools", body.get("tools"));
            absorb_list(&mut h, b"system", body.get("system"));
        }
        ApiDialect::OpenaiResponses => {
            h.update_part(&json_part(body.get("reasoning")));
            absorb_list(&mut h, b"tools", body.get("tools"));
            absorb_list(&mut h, b"instructions", body.get("instructions"));
        }
        ApiDialect::OpenaiChat => {
            absorb_list(&mut h, b"tools", body.get("tools"));
            let lead: Vec<&Value> = body
                .get("messages")
                .and_then(Value::as_array)
                .map(|ms| {
                    ms.iter()
                        .take_while(|m| {
                            matches!(
                                m.get("role").and_then(Value::as_str),
                                Some("system" | "developer")
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            h.update_part(b"system");
            h.update_part(&(lead.len() as u64).to_be_bytes());
            for m in lead {
                h.update_part(&stripped_bytes(m));
            }
        }
        ApiDialect::GeminiNative => {
            absorb_list(&mut h, b"tools", body.get("tools"));
            absorb_list(&mut h, b"systemInstruction", body.get("systemInstruction"));
        }
    }
    let prefix = first8(&h);
    if dialect != ApiDialect::AnthropicMessages {
        return PrefixDiag {
            prefix,
            breakpoints: Vec::new(),
            last_bp: None,
            prev_match: static_match(prev, prefix),
        };
    }
    let walk = walk_anthropic(vault, upstream_model, anthropic_beta, body, prev);
    let prev_match = match prev {
        None => PrevPrefixMatch::None,
        Some(PrevPrefixState {
            last_bp: Some(bp), ..
        }) => match walk.captured {
            Some(d) if d == bp.digest => PrevPrefixMatch::Hit,
            Some(_) => PrevPrefixMatch::Mutated,
            None if anthropic_reaches(body, bp.loc) => PrevPrefixMatch::Mutated,
            None => PrevPrefixMatch::Shrunk,
        },
        Some(p) => static_match(Some(p), prefix),
    };
    PrefixDiag {
        prefix,
        breakpoints: walk.breakpoints,
        last_bp: walk.last,
        prev_match,
    }
}

/// Analyse a harness (ACP) request: its static prefix is the model, system
/// prompt and tools. Harness turns carry no breakpoints.
pub fn analyze_canonical(
    vault: &Vault,
    upstream_model: &str,
    req: &CanonicalRequest,
    prev: Option<&PrevPrefixState>,
) -> PrefixDiag {
    let mut h = vault.diagnostic_hasher(PREFIX_DOMAIN);
    h.update_part(b"acp");
    h.update_part(upstream_model.as_bytes());
    h.update_part(req.system.as_deref().unwrap_or("").as_bytes());
    h.update_part(&serde_json::to_vec(&req.tools).unwrap_or_default());
    let prefix = first8(&h);
    PrefixDiag {
        prefix,
        breakpoints: Vec::new(),
        last_bp: None,
        prev_match: static_match(prev, prefix),
    }
}

fn static_match(prev: Option<&PrevPrefixState>, prefix: [u8; 8]) -> PrevPrefixMatch {
    match prev {
        None => PrevPrefixMatch::None,
        Some(p) if p.static_prefix == prefix => PrevPrefixMatch::Hit,
        Some(_) => PrevPrefixMatch::Mutated,
    }
}

fn first8(h: &DiagnosticHasher) -> [u8; 8] {
    let mut out = [0u8; 8];
    out.copy_from_slice(&h.finalize_bytes()[..8]);
    out
}

fn first6(h: &DiagnosticHasher) -> [u8; 6] {
    let mut out = [0u8; 6];
    out.copy_from_slice(&h.finalize_bytes()[..6]);
    out
}

fn json_part(v: Option<&Value>) -> Vec<u8> {
    v.map(|v| serde_json::to_vec(v).unwrap_or_default())
        .unwrap_or_default()
}

/// Absorb `v` under `tag`: an array item by item (each without its
/// `cache_control`), anything else whole.
fn absorb_list(h: &mut DiagnosticHasher, tag: &[u8], v: Option<&Value>) {
    h.update_part(tag);
    match v {
        None | Some(Value::Null) => h.update_part(b"none"),
        Some(Value::Array(items)) => {
            h.update_part(&(items.len() as u64).to_be_bytes());
            for it in items {
                h.update_part(&stripped_bytes(it));
            }
        }
        Some(other) => {
            h.update_part(b"value");
            h.update_part(&stripped_bytes(other));
        }
    }
}

/// Compact JSON of `v`, without a top-level `cache_control` key: moving a
/// breakpoint marker alone never changes a block's digest.
fn stripped_bytes(v: &Value) -> Vec<u8> {
    let Some(o) = v.as_object().filter(|o| o.contains_key(CACHE_CONTROL)) else {
        return serde_json::to_vec(v).unwrap_or_default();
    };
    let mut out = Vec::with_capacity(64);
    out.push(b'{');
    let mut first = true;
    for (k, val) in o.iter().filter(|(k, _)| k.as_str() != CACHE_CONTROL) {
        if !first {
            out.push(b',');
        }
        first = false;
        // Writing JSON into a Vec cannot fail.
        let _ = serde_json::to_writer(&mut out, k);
        out.push(b':');
        let _ = serde_json::to_writer(&mut out, val);
    }
    out.push(b'}');
    out
}

/// The TTL label of a `cache_control` marker.
fn ttl_label(cc: &Value) -> &'static str {
    match cc.get("ttl").and_then(Value::as_str) {
        None | Some("5m") => "5m",
        Some("1h") => "1h",
        Some(_) => "other",
    }
}

struct Walk {
    h: DiagnosticHasher,
    target: Option<BreakpointLoc>,
    captured: Option<[u8; 6]>,
    breakpoints: Vec<String>,
    last: Option<TrackedBreakpoint>,
    explicit: usize,
}

impl Walk {
    /// Absorb one cacheable unit at `loc`; `cc` is its `cache_control`.
    /// A digest is only finalized at a breakpoint or at last turn's one, so
    /// the whole walk stays one O(N) pass.
    fn unit(&mut self, loc: BreakpointLoc, bytes: &[u8], cc: Option<&Value>) {
        self.h.update_part(bytes);
        let bp = cc
            .filter(|c| c.is_object())
            .filter(|_| self.explicit < MAX_EXPLICIT_BREAKPOINTS);
        let is_target = self.target == Some(loc);
        if bp.is_none() && !is_target {
            return;
        }
        let d = first6(&self.h);
        if is_target {
            self.captured = Some(d);
        }
        if let Some(cc) = bp {
            self.explicit += 1;
            self.breakpoints.push(format!(
                "b1:{}:{}:{}",
                loc.label(),
                ttl_label(cc),
                hex::encode(d)
            ));
            self.last = Some(TrackedBreakpoint { loc, digest: d });
        }
    }
}

/// One pass over an Anthropic body in cache order (tools, system, messages).
fn walk_anthropic(
    vault: &Vault,
    upstream_model: &str,
    anthropic_beta: Option<&str>,
    body: &Value,
    prev: Option<&PrevPrefixState>,
) -> Walk {
    let mut h = vault.diagnostic_hasher(BREAKPOINT_DOMAIN);
    h.update_part(upstream_model.as_bytes());
    h.update_part(anthropic_beta.unwrap_or("").as_bytes());
    h.update_part(&json_part(body.get("thinking")));
    let mut w = Walk {
        h,
        target: prev.and_then(|p| p.last_bp).map(|bp| bp.loc),
        captured: None,
        breakpoints: Vec::new(),
        last: None,
        explicit: 0,
    };
    w.h.update_part(b"tools");
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        for (i, t) in tools.iter().enumerate() {
            w.unit(
                BreakpointLoc::Tool(i),
                &stripped_bytes(t),
                t.get(CACHE_CONTROL),
            );
        }
    }
    w.h.update_part(b"system");
    match body.get("system") {
        Some(Value::String(s)) => w.unit(BreakpointLoc::System(0), s.as_bytes(), None),
        Some(Value::Array(blocks)) => {
            for (i, b) in blocks.iter().enumerate() {
                w.unit(
                    BreakpointLoc::System(i),
                    &stripped_bytes(b),
                    b.get(CACHE_CONTROL),
                );
            }
        }
        _ => {}
    }
    w.h.update_part(b"messages");
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        for (mi, m) in msgs.iter().enumerate() {
            w.h.update_part(
                m.get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .as_bytes(),
            );
            let whole = BreakpointLoc::Message {
                msg_idx: mi,
                block_idx: None,
            };
            match m.get("content") {
                Some(Value::String(s)) => w.unit(whole, s.as_bytes(), m.get(CACHE_CONTROL)),
                Some(Value::Array(blocks)) => {
                    for (bi, b) in blocks.iter().enumerate() {
                        w.unit(
                            BreakpointLoc::Message {
                                msg_idx: mi,
                                block_idx: Some(bi),
                            },
                            &stripped_bytes(b),
                            b.get(CACHE_CONTROL),
                        );
                    }
                }
                other => w.unit(whole, &json_part(other), m.get(CACHE_CONTROL)),
            }
        }
    }
    if let Some(cc) = body.get(CACHE_CONTROL).filter(|c| c.is_object()) {
        w.breakpoints.push(format!(
            "b1:auto:{}:{}",
            ttl_label(cc),
            hex::encode(first6(&w.h))
        ));
    }
    w
}

/// Whether `body` is long enough to hold a block at `loc` (whatever its shape).
fn anthropic_reaches(body: &Value, loc: BreakpointLoc) -> bool {
    let len = |v: Option<&Value>| v.and_then(Value::as_array).map_or(0, Vec::len);
    match loc {
        BreakpointLoc::Tool(i) => len(body.get("tools")) > i,
        BreakpointLoc::System(i) => match body.get("system") {
            Some(Value::String(_)) => i == 0,
            v => len(v) > i,
        },
        BreakpointLoc::Message { msg_idx, block_idx } => {
            let Some(m) = body
                .get("messages")
                .and_then(Value::as_array)
                .and_then(|ms| ms.get(msg_idx))
            else {
                return false;
            };
            match (block_idx, m.get("content")) {
                (None, _) => true,
                (Some(_), Some(Value::String(_))) => true,
                (Some(b), c) => len(c) > b,
            }
        }
    }
}

// ------------------------------------------------------------ commit diag

/// Everything one committed reply reports (headers and the correlation log).
#[derive(Debug, Clone)]
pub struct CommitDiag {
    pub private: bool,
    pub cache_cohort: String,
    /// [`org_cohort`] of the serving account's organization: log line only
    /// (never a header or ring entry). `None` when unknown or private.
    pub org_cohort: Option<String>,
    pub route_switch_reason: RouteSwitchReason,
    pub transport: TransportKind,
    /// `passthrough`, `translated` or `acp`.
    pub mode: &'static str,
    pub prefix_hash: Option<String>,
    pub breakpoint_hashes: Option<String>,
    pub prev_prefix_match: Option<PrevPrefixMatch>,
    pub sanitizer_modified: bool,
    pub session_source: Option<&'static str>,
    pub ttft_ms: u64,
    pub wait_ms: u64,
    /// The canonical speed the client asked for, if any.
    pub speed_requested: Option<&'static str>,
    /// The speed the reply ran at (set whenever one was requested).
    pub speed_used: Option<&'static str>,
    /// The upstream refused the replayed thinking (its conversation prefix
    /// changed) and the reply came from the one recovery retry
    /// ([`THINKING_REPLAY_REJECTED`](crate::thinking::THINKING_REPLAY_REJECTED)).
    pub thinking_replay_recovered: bool,
}

impl CommitDiag {
    /// The reply ran slower than the speed requested
    /// ([`downgraded`](crate::speed::downgraded)).
    pub fn speed_downgraded(&self) -> bool {
        self.speed_requested.is_some_and(|r| {
            self.speed_used
                .is_some_and(|u| crate::speed::downgraded(r, u))
        })
    }

    /// Set the `x-pill-router-*` headers. A private request gets only the
    /// speed ones: [`HEADER_SPEED`](crate::speed::HEADER_SPEED) whenever a
    /// speed was requested, and a route switch reason of
    /// [`SPEED_DOWNGRADED`](crate::speed::SPEED_DOWNGRADED) when the reply
    /// ran slower (it replaces the usual reason). Likewise, a reply that came
    /// from the recovery retry after refused thinking says
    /// [`THINKING_REPLAY_REJECTED`](crate::thinking::THINKING_REPLAY_REJECTED),
    /// private or not (a speed downgrade wins when both happened). A private
    /// reply never carries a cache reason.
    pub fn apply_headers(&self, headers: &mut HeaderMap) {
        let mut set = |name: &'static str, value: &str| {
            if let Ok(v) = HeaderValue::from_str(value) {
                headers.insert(HeaderName::from_static(name), v);
            }
        };
        if self.speed_requested.is_some() {
            set(
                crate::speed::HEADER_SPEED,
                self.speed_used.unwrap_or(crate::speed::STANDARD),
            );
        }
        let downgraded = self.speed_downgraded();
        let switched = downgraded || self.thinking_replay_recovered;
        if downgraded {
            set(HEADER_ROUTE_SWITCH_REASON, crate::speed::SPEED_DOWNGRADED);
        } else if self.thinking_replay_recovered {
            set(
                HEADER_ROUTE_SWITCH_REASON,
                crate::thinking::THINKING_REPLAY_REJECTED,
            );
        }
        if self.private {
            return;
        }
        set(HEADER_CACHE_COHORT, &self.cache_cohort);
        if !switched {
            set(
                HEADER_ROUTE_SWITCH_REASON,
                self.route_switch_reason.as_str(),
            );
        }
        set(HEADER_TRANSPORT, self.transport.as_str());
        if let Some(p) = &self.prefix_hash {
            set(HEADER_PREFIX_HASH, p);
        }
        if let Some(b) = &self.breakpoint_hashes {
            set(HEADER_BREAKPOINT_HASHES, b);
        }
        if let Some(m) = self.prev_prefix_match {
            set(HEADER_PREV_PREFIX_MATCH, m.as_str());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::MasterKey;
    use serde_json::json;

    fn vault() -> Vault {
        Vault::new(MasterKey::generate())
    }

    const M: &str = "claude-opus-5-5";

    fn analyze(v: &Vault, body: &Value, prev: Option<&PrevPrefixState>) -> PrefixDiag {
        analyze_json(v, ApiDialect::AnthropicMessages, M, None, body, prev)
    }

    /// A Claude Code style body with `n` user/assistant messages, its
    /// rolling breakpoint on the last message.
    fn turn(system: &str, n: usize) -> Value {
        let msgs: Vec<Value> = (0..n)
            .map(|i| {
                let role = if i % 2 == 0 { "user" } else { "assistant" };
                let mut block = json!({"type": "text", "text": format!("turn {i}")});
                if i + 1 == n {
                    block["cache_control"] = json!({"type": "ephemeral"});
                }
                json!({"role": role, "content": [block]})
            })
            .collect();
        json!({
            "model": M,
            "max_tokens": 64,
            "tools": [{"name": "read", "input_schema": {"type": "object"},
                       "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
            "system": [{"type": "text", "text": system,
                        "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
            "messages": msgs,
        })
    }

    #[test]
    fn cohorts_are_stable_and_separate_lanes() {
        let v = vault();
        let lanes = [
            (TransportKind::HttpOauth, "acct:a"),
            (TransportKind::Acp, "acct:a"),
            (TransportKind::HttpOauth, "acct:b"),
            (TransportKind::Api, "api:p:k1"),
            (TransportKind::Api, "api:p:k2"),
        ];
        let cohorts: Vec<String> = lanes.iter().map(|(t, l)| cache_cohort(&v, *t, l)).collect();
        for (i, c) in cohorts.iter().enumerate() {
            assert!(c.starts_with("c1_") && c.len() == 3 + 16, "{c}");
            assert!(c[3..].bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!(c, &cache_cohort(&v, lanes[i].0, lanes[i].1), "stable");
            assert!(!c.contains("acct") && !c.contains("k1"));
            for other in &cohorts[i + 1..] {
                assert_ne!(c, other);
            }
        }
        // Another install (master key) cannot link the same lane.
        assert_ne!(
            cohorts[0],
            cache_cohort(&vault(), TransportKind::HttpOauth, "acct:a")
        );
    }

    #[test]
    fn a_sliding_breakpoint_is_a_hit_and_changes_are_caught() {
        let v = vault();
        // Turn 1: breakpoint on m2.
        let t1 = analyze(&v, &turn("be brief", 3), None);
        assert_eq!(t1.prev_match, PrevPrefixMatch::None);
        assert_eq!(
            t1.last_bp.map(|b| b.loc),
            Some(BreakpointLoc::Message {
                msg_idx: 2,
                block_idx: Some(0)
            })
        );
        let prev = t1.state();
        // Turn 2: the marker moved from m2 to m4; m2 itself is unchanged.
        let t2 = analyze(&v, &turn("be brief", 5), Some(&prev));
        assert_eq!(t2.prev_match, PrevPrefixMatch::Hit);
        assert_eq!(t1.prefix, t2.prefix, "static prefix unchanged");
        // The tool and system breakpoints keep their digests across turns.
        assert_eq!(t1.breakpoints[..2], t2.breakpoints[..2]);
        assert!(t2.breakpoints[2].starts_with("b1:m4:5m:"));
        // An earlier message changed: mutated.
        let mut edited = turn("be brief", 5);
        edited["messages"][1]["content"][0]["text"] = json!("rewritten");
        let t3 = analyze(&v, &edited, Some(&prev));
        assert_eq!(t3.prev_match, PrevPrefixMatch::Mutated);
        // The system prompt changed: mutated, and a new static prefix.
        let t4 = analyze(&v, &turn("be verbose", 5), Some(&prev));
        assert_eq!(t4.prev_match, PrevPrefixMatch::Mutated);
        assert_ne!(t4.prefix, t1.prefix);
        // Truncated below m2: shrunk.
        let t5 = analyze(&v, &turn("be brief", 2), Some(&prev));
        assert_eq!(t5.prev_match, PrevPrefixMatch::Shrunk);
        // m2 still exists but is now a string: mutated, not shrunk.
        let mut reshaped = turn("be brief", 5);
        reshaped["messages"][2]["content"] = json!("turn 2");
        let t6 = analyze(&v, &reshaped, Some(&prev));
        assert_eq!(t6.prev_match, PrevPrefixMatch::Mutated);
    }

    #[test]
    fn breakpoints_are_capped_labelled_and_carry_their_ttl() {
        let v = vault();
        let mut body = turn("sys", 1);
        body["messages"] = json!([
            {"role": "user", "content": [
                {"type": "text", "text": "a", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "b", "cache_control": {"type": "ephemeral", "ttl": "5m"}},
                {"type": "text", "text": "c", "cache_control": {"type": "ephemeral", "ttl": "2h"}},
            ]},
        ]);
        body["cache_control"] = json!({"type": "ephemeral", "ttl": "1h"});
        let d = analyze(&v, &body, None);
        // tools (1h) + system (1h) + 2 of the 3 message markers, then auto.
        assert_eq!(d.breakpoints.len(), MAX_EXPLICIT_BREAKPOINTS + 1);
        let shape: Vec<String> = d
            .breakpoints
            .iter()
            .map(|b| b.rsplit_once(':').unwrap().0.to_string())
            .collect();
        assert_eq!(
            shape,
            ["b1:t:1h", "b1:s:1h", "b1:m0:5m", "b1:m0:5m", "b1:auto:1h"]
        );
        for b in &d.breakpoints {
            let hexpart = b.rsplit(':').next().unwrap();
            assert_eq!(hexpart.len(), 12);
            assert!(hexpart.bytes().all(|c| c.is_ascii_hexdigit()));
        }
        assert_eq!(
            d.last_bp.map(|b| b.loc),
            Some(BreakpointLoc::Message {
                msg_idx: 0,
                block_idx: Some(1)
            })
        );
        // The unknown TTL is labelled `other` when it fits under the cap.
        body["tools"][0]
            .as_object_mut()
            .unwrap()
            .remove("cache_control");
        let d = analyze(&v, &body, None);
        assert!(d.breakpoints.iter().any(|b| b.starts_with("b1:m0:other:")));
        // No markers at all: no breakpoint header, static-prefix compare.
        let plain = json!({"model": M, "system": "s",
                           "messages": [{"role": "user", "content": "hi"}]});
        let d = analyze(&v, &plain, None);
        assert_eq!(d.breakpoint_header(), None);
        assert_eq!(d.last_bp, None);
        let again = analyze(&v, &plain, Some(&d.state()));
        assert_eq!(again.prev_match, PrevPrefixMatch::Hit);
    }

    #[test]
    fn tracker_state_holds_no_text_and_is_bounded() {
        let v = vault();
        let secret = "SECRET-PROMPT-TEXT-0123";
        let d = analyze(&v, &turn(secret, 3), None);
        let s = d.state();
        let dbg = format!("{s:?} {d:?}");
        assert!(!dbg.contains(secret));
        assert!(!dbg.contains("turn"));
        // Fixed-size: digests and indices only.
        assert!(std::mem::size_of::<PrevPrefixState>() <= 64);
        let lane = PrefixLaneKey::new(
            TransportKind::HttpOauth,
            Some(ApiDialect::AnthropicMessages),
            M,
        );
        let t = CachePrefixTracker::with_capacity(2);
        t.record(M, "h1", &lane, s);
        t.record(M, "h2", &lane, s);
        t.record(M, "h3", &lane, s);
        assert_eq!(t.len(), 2);
        assert_eq!(t.get(M, "h1", &lane), None);
        assert_eq!(t.get(M, "h3", &lane), Some(s));
        assert_eq!(t.get("other-model", "h3", &lane), None);
        // Each lane kind has its own slot.
        for other in [
            PrefixLaneKey::new(TransportKind::Acp, None, M),
            PrefixLaneKey::new(TransportKind::Api, Some(ApiDialect::AnthropicMessages), M),
            PrefixLaneKey::new(TransportKind::HttpOauth, Some(ApiDialect::OpenaiChat), M),
            PrefixLaneKey::new(
                TransportKind::HttpOauth,
                Some(ApiDialect::AnthropicMessages),
                "claude-other",
            ),
        ] {
            assert_eq!(t.get(M, "h3", &other), None, "{other:?}");
        }
        assert_eq!(
            CachePrefixTracker::default().entries.lock().cap().get(),
            CACHE_PREFIX_TRACKER_CAPACITY
        );
    }

    #[test]
    fn the_prefix_is_keyed_and_per_dialect() {
        let v = vault();
        let body = json!({"model": M, "instructions": "x", "tools": [],
                          "messages": [{"role": "system", "content": "x"}],
                          "system": "x", "systemInstruction": {"parts": [{"text": "x"}]}});
        let mut seen = Vec::new();
        for d in [
            ApiDialect::AnthropicMessages,
            ApiDialect::OpenaiResponses,
            ApiDialect::OpenaiChat,
            ApiDialect::GeminiNative,
        ] {
            let a = analyze_json(&v, d, M, None, &body, None);
            assert!(a.prefix_hash().starts_with("p1_") && a.prefix_hash().len() == 19);
            assert!(!seen.contains(&a.prefix), "{d:?}");
            seen.push(a.prefix);
        }
        // Chat: only the leading system/developer messages are static.
        let chat = |lead: &str, tail: &str| {
            json!({"messages": [{"role": "system", "content": lead},
                                {"role": "user", "content": tail}]})
        };
        let a = analyze_json(&v, ApiDialect::OpenaiChat, M, None, &chat("s", "1"), None);
        let b = analyze_json(&v, ApiDialect::OpenaiChat, M, None, &chat("s", "2"), None);
        let c = analyze_json(&v, ApiDialect::OpenaiChat, M, None, &chat("t", "1"), None);
        assert_eq!(a.prefix, b.prefix);
        assert_ne!(a.prefix, c.prefix);
        // The anthropic-beta header is part of the Anthropic prefix.
        let x = analyze_json(
            &v,
            ApiDialect::AnthropicMessages,
            M,
            Some("b1"),
            &body,
            None,
        );
        let y = analyze_json(
            &v,
            ApiDialect::AnthropicMessages,
            M,
            Some("b2"),
            &body,
            None,
        );
        assert_ne!(x.prefix, y.prefix);
        // Harness requests hash their system prompt and tools.
        let mut req = CanonicalRequest {
            system: Some("sys".into()),
            ..Default::default()
        };
        let p1 = analyze_canonical(&v, M, &req, None);
        assert_eq!(
            analyze_canonical(&v, M, &req, Some(&p1.state())).prev_match,
            PrevPrefixMatch::Hit
        );
        req.system = Some("other".into());
        assert_eq!(
            analyze_canonical(&v, M, &req, Some(&p1.state())).prev_match,
            PrevPrefixMatch::Mutated
        );
    }

    /// `(decision, committed key, transport fallback, waited ms, sticky
    /// failure, expected reason)`.
    type Case<'a> = (
        AffinityDecision,
        &'a str,
        bool,
        u64,
        Option<RouteSwitchReason>,
        RouteSwitchReason,
    );

    #[test]
    fn route_switch_reasons_cover_every_variant() {
        use RouteSwitchReason as R;
        let hit = AffinityDecision::Hit {
            target: "acct:a".into(),
        };
        let wait = AffinityDecision::WaitThenUse {
            target: "acct:a".into(),
            wait_ms: 500,
        };
        let cold = AffinityDecision::ColdRotation {
            from: "acct:a".into(),
            to: "acct:b".into(),
            idle_secs: 900,
        };
        let failover = |reason: &str| AffinityDecision::Failover {
            from: "acct:a".into(),
            reason: reason.into(),
        };
        let cases: Vec<Case<'_>> = vec![
            (hit.clone(), "acct:a", false, 0, None, R::StickyHit),
            (wait.clone(), "acct:a", false, 500, None, R::StickyWaitHit),
            (hit.clone(), "acct:a", false, 20, None, R::StickyWaitHit),
            (
                AffinityDecision::NewBinding,
                "acct:a",
                false,
                0,
                None,
                R::NewBinding,
            ),
            (
                AffinityDecision::None,
                "acct:a",
                false,
                0,
                None,
                R::NoSession,
            ),
            (cold.clone(), "acct:b", false, 0, None, R::ColdRotation),
            (cold, "acct:a", false, 0, None, R::StickyHit),
            (
                failover("LOCKED:Hard:429 quota"),
                "acct:b",
                false,
                0,
                None,
                R::FailoverHardLock,
            ),
            (
                failover("MODEL_UNSUPPORTED:not on plan"),
                "acct:b",
                false,
                0,
                None,
                R::FailoverHardLock,
            ),
            (
                failover("LOCKED:Transient:529"),
                "acct:b",
                false,
                0,
                None,
                R::FailoverTransientLock,
            ),
            (
                failover("EXHAUSTED:five_hour"),
                "acct:b",
                false,
                0,
                None,
                R::FailoverExhausted,
            ),
            (
                failover("INELIGIBLE:x"),
                "acct:b",
                false,
                0,
                None,
                R::FailoverExhausted,
            ),
            (
                failover("CIRCUIT_OPEN"),
                "acct:b",
                false,
                0,
                None,
                R::FailoverExhausted,
            ),
            (
                failover("DISABLED"),
                "acct:b",
                false,
                0,
                None,
                R::FailoverRemoved,
            ),
            (
                failover("UNKNOWN"),
                "acct:b",
                false,
                0,
                None,
                R::FailoverRemoved,
            ),
            (
                failover("target no longer in route"),
                "acct:b",
                false,
                0,
                None,
                R::FailoverRemoved,
            ),
            (
                failover("something else"),
                "acct:b",
                false,
                0,
                None,
                R::FailoverAttemptError,
            ),
            (
                hit.clone(),
                "acct:a",
                true,
                0,
                None,
                R::FailoverTransportFallback,
            ),
            (
                wait.clone(),
                "acct:a",
                true,
                500,
                None,
                R::FailoverTransportFallback,
            ),
            (
                hit.clone(),
                "acct:b",
                false,
                0,
                Some(R::FailoverBusy),
                R::FailoverBusy,
            ),
            (
                wait.clone(),
                "acct:b",
                false,
                0,
                Some(R::FailoverTransientLock),
                R::FailoverTransientLock,
            ),
            (
                hit.clone(),
                "acct:b",
                false,
                0,
                Some(R::FailoverExhausted),
                R::FailoverExhausted,
            ),
            (
                hit.clone(),
                "acct:b",
                false,
                0,
                Some(R::FailoverHardLock),
                R::FailoverHardLock,
            ),
            (
                hit.clone(),
                "acct:b",
                false,
                0,
                Some(R::FailoverMediaUnsupported),
                R::FailoverMediaUnsupported,
            ),
            (hit, "acct:b", false, 0, None, R::FailoverAttemptError),
        ];
        let mut covered = std::collections::HashSet::new();
        for (d, committed, fallback, waited, fail, want) in cases {
            let got = route_switch_reason(&d, committed, fallback, waited, fail);
            assert_eq!(got, want, "{d:?} committed={committed}");
            covered.insert(got);
        }
        assert_eq!(covered.len(), R::ALL.len(), "every variant is reachable");
        let names: std::collections::HashSet<&str> = R::ALL.iter().map(R::as_str).collect();
        assert_eq!(names.len(), 13);
        for n in names {
            assert!(
                n.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{n}"
            );
        }
        assert_eq!(
            TransportKind::ALL.map(|t| t.as_str()),
            ["http_oauth", "acp", "api"]
        );
    }

    #[test]
    fn org_cohorts_are_stable_keyed_and_never_leak_the_org() {
        let v = vault();
        let org = "00000000-1111-2222-3333-444444444444";
        let c = org_cohort(&v, org);
        assert!(c.starts_with("o1_") && c.len() == 3 + 12, "{c}");
        assert!(c[3..].bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(c, org_cohort(&v, org), "stable");
        assert!(!c.contains(org) && !c.contains('-'));
        assert_ne!(c, org_cohort(&v, "another-org"));
        // Domain-separated: the same framed bytes under the cache cohort
        // domain give another digest.
        let other_domain = v.diagnostic_hmac(COHORT_DOMAIN, &[org.as_bytes()]);
        assert_ne!(c[3..], hex::encode(&other_domain[..6]));
        let same_domain = v.diagnostic_hmac(ORG_COHORT_DOMAIN, &[org.as_bytes()]);
        assert_eq!(c[3..], hex::encode(&same_domain[..6]));
        // Another install (master key) cannot link the same organization.
        assert_ne!(c, org_cohort(&vault(), org));

        // What a committed reply logs: redacted when private or unknown.
        assert_eq!(commit_org_cohort(&v, false, Some(org)), Some(c.clone()));
        assert_eq!(commit_org_cohort(&v, false, Some(" ")), None);
        assert_eq!(commit_org_cohort(&v, false, None), None);
        assert_eq!(commit_org_cohort(&v, true, Some(org)), None);

        // By served lane: subscription seats only.
        let orgs = OrgBoard::new();
        orgs.set("a", org);
        orgs.set("p", "org-of-a-provider-id");
        assert_eq!(
            target_org_cohort(&v, &orgs, false, "acct:a"),
            Some(c.clone())
        );
        assert_eq!(target_org_cohort(&v, &orgs, true, "acct:a"), None);
        assert_eq!(target_org_cohort(&v, &orgs, false, "acct:unknown"), None);
        assert_eq!(target_org_cohort(&v, &orgs, false, "api:p"), None);
        assert_eq!(target_org_cohort(&v, &orgs, false, "p"), None);
    }

    #[test]
    fn private_diagnostics_set_no_headers() {
        let d = CommitDiag {
            private: true,
            cache_cohort: "c1_0011223344556677".into(),
            org_cohort: Some("o1_001122334455".into()),
            route_switch_reason: RouteSwitchReason::StickyHit,
            transport: TransportKind::HttpOauth,
            mode: "passthrough",
            prefix_hash: Some("p1_0011223344556677".into()),
            breakpoint_hashes: Some("b1:m0:5m:001122334455".into()),
            prev_prefix_match: Some(PrevPrefixMatch::Hit),
            sanitizer_modified: false,
            session_source: Some("header"),
            ttft_ms: 1,
            wait_ms: 0,
            speed_requested: None,
            speed_used: None,
            thinking_replay_recovered: false,
        };
        let mut h = HeaderMap::new();
        d.apply_headers(&mut h);
        assert!(h.is_empty(), "{h:?}");
        let mut h = HeaderMap::new();
        CommitDiag {
            private: false,
            ..d
        }
        .apply_headers(&mut h);
        // The organization cohort never becomes a header.
        assert_eq!(h.len(), 6);
        assert!(
            h.values().all(|v| !v.as_bytes().starts_with(b"o1_")),
            "{h:?}"
        );
        assert_eq!(h[HEADER_ROUTE_SWITCH_REASON], "sticky_hit");
        assert_eq!(h[HEADER_TRANSPORT], "http_oauth");
        assert_eq!(h[HEADER_PREV_PREFIX_MATCH], "hit");
    }

    #[test]
    fn speed_headers_report_the_speed_used_even_when_private() {
        use crate::speed::{HEADER_SPEED, SPEED_DOWNGRADED};
        let base = CommitDiag {
            private: false,
            cache_cohort: "c1_0011223344556677".into(),
            org_cohort: None,
            route_switch_reason: RouteSwitchReason::NewBinding,
            transport: TransportKind::Api,
            mode: "translated",
            prefix_hash: None,
            breakpoint_hashes: None,
            prev_prefix_match: None,
            sanitizer_modified: false,
            session_source: None,
            ttft_ms: 1,
            wait_ms: 0,
            speed_requested: None,
            speed_used: None,
            thinking_replay_recovered: false,
        };
        let headers = |d: &CommitDiag| {
            let mut h = HeaderMap::new();
            d.apply_headers(&mut h);
            h
        };
        // No speed asked for: no speed header, the usual reason.
        let h = headers(&base);
        assert!(h.get(HEADER_SPEED).is_none());
        assert_eq!(h[HEADER_ROUTE_SWITCH_REASON], "new_binding");
        // Served as asked.
        let kept = CommitDiag {
            speed_requested: Some("fast"),
            speed_used: Some("fast"),
            ..base.clone()
        };
        assert!(!kept.speed_downgraded());
        let h = headers(&kept);
        assert_eq!(h[HEADER_SPEED], "fast");
        assert_eq!(h[HEADER_ROUTE_SWITCH_REASON], "new_binding");
        // Ran at standard: the reason says so.
        let down = CommitDiag {
            speed_requested: Some("fast"),
            speed_used: Some("standard"),
            ..base.clone()
        };
        assert!(down.speed_downgraded());
        let h = headers(&down);
        assert_eq!(h[HEADER_SPEED], "standard");
        assert_eq!(h[HEADER_ROUTE_SWITCH_REASON], SPEED_DOWNGRADED);
        assert_eq!(h[HEADER_CACHE_COHORT], "c1_0011223344556677");
        // Private: the speed headers only.
        let h = headers(&CommitDiag {
            private: true,
            ..down.clone()
        });
        assert_eq!(h.len(), 2, "{h:?}");
        assert_eq!(h[HEADER_SPEED], "standard");
        assert_eq!(h[HEADER_ROUTE_SWITCH_REASON], SPEED_DOWNGRADED);
        let h = headers(&CommitDiag {
            private: true,
            ..kept
        });
        assert_eq!(h.len(), 1, "{h:?}");
        assert_eq!(h[HEADER_SPEED], "fast");
        // Faster or sideways is no downgrade: the cache reason stays, and a
        // private reply gets the speed header alone (never a cache reason).
        for (requested, used) in [("standard", "fast"), ("flex", "standard")] {
            let moved = CommitDiag {
                speed_requested: Some(requested),
                speed_used: Some(used),
                ..base.clone()
            };
            assert!(!moved.speed_downgraded());
            let h = headers(&moved);
            assert_eq!(h[HEADER_SPEED], used);
            assert_eq!(h[HEADER_ROUTE_SWITCH_REASON], "new_binding");
            let h = headers(&CommitDiag {
                private: true,
                ..moved
            });
            assert_eq!(h.len(), 1, "{h:?}");
            assert!(h.get(HEADER_ROUTE_SWITCH_REASON).is_none());
        }
        // A reply from the refused-thinking recovery retry says so, private
        // or not; a speed downgrade wins.
        use crate::thinking::THINKING_REPLAY_REJECTED;
        let recovered = CommitDiag {
            thinking_replay_recovered: true,
            ..base.clone()
        };
        let h = headers(&recovered);
        assert_eq!(h[HEADER_ROUTE_SWITCH_REASON], THINKING_REPLAY_REJECTED);
        assert_eq!(h[HEADER_CACHE_COHORT], "c1_0011223344556677");
        let h = headers(&CommitDiag {
            private: true,
            ..recovered.clone()
        });
        assert_eq!(h.len(), 1, "{h:?}");
        assert_eq!(h[HEADER_ROUTE_SWITCH_REASON], THINKING_REPLAY_REJECTED);
        let h = headers(&CommitDiag {
            thinking_replay_recovered: true,
            ..down
        });
        assert_eq!(h[HEADER_ROUTE_SWITCH_REASON], SPEED_DOWNGRADED);
    }
}
