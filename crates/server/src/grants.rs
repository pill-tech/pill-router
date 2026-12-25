//! Antigravity OAuth token grants (data plane).
//!
//! `POST /v1/grants/antigravity` leases a short-lived Google OAuth access
//! token of one pooled Antigravity account, so a remote caller can run the
//! official Antigravity ACP server itself (`oauth-personal`) and talk to
//! Google directly. Only the access token and non-secret metadata ever leave
//! the router: the refresh token and the OAuth client secret stay in the
//! vault and the account home.
//!
//! `POST /v1/grants/antigravity/feedback` reports how a leased token fared
//! (`rate_limited`, `quota_exhausted`, `unauthorized`, `validation_required`,
//! `invalid_argument`, `ok`), so the next grant rotates away from a limited
//! account. An `invalid_argument` outcome (Google's `400 INVALID_ARGUMENT`)
//! locks nothing on its own: only once distinct sessions report it on the
//! same account and model within a few minutes does that pair cool down
//! briefly (see [`InvalidArgumentTracker`]); it never marks quota spent.
//! Such reports must name the `model` and carry the caller's stable
//! per-thread `session` to be counted correctly: without a session they fall
//! back, best effort, to the leased token (shared by every session on the
//! account's current token). A `quota_exhausted` outcome, or a `reason`
//! carrying Antigravity's "Usage Limit Reached" banner, hard-locks the
//! account until the reported reset (at most 7 days) and marks the model's
//! quota window spent. A
//! `validation_required` outcome, or a `reason` carrying Antigravity's
//! "Verify your account to continue." banner, flags the account
//! `validation_required` (as a quota poll does) until it is verified; links
//! in a `reason` are kept without their query strings (sign-in tokens).
//!
//! Every issued token is remembered (as a digest, never in plaintext) in a
//! bounded in-memory [`LeaseLedger`] and as a `lease` row of the usage study
//! ledger.
//!
//! Every outcome but the record-only `usage` changes an account's state, so
//! it acts only with proof that this caller leased this account: the report
//! names an `access_token` leased to the caller (its API key, or none while
//! the data plane is open) for that account, still valid or expired within
//! `LEASE_GRACE_SECS`. The in-memory ledger, which knows every caller a
//! token went out to, proves it, else the stored `lease` row does, so leases
//! handed out before a restart (or an upgrade in place) keep reporting. A
//! grant whose row could not be stored still goes out, with a warning: its
//! reports act until a restart, and all but `usage` are refused after it.
//! Without proof the answer is 403: nothing changes and no ledger row is
//! written. `usage` needs no token; one naming a token the in-memory ledger
//! knows must still come from a caller it was leased to.
//!
//! Every lease also remembers a non-reversible, in-memory stamp of the
//! Google account its token came from ([`CredentialStamp`]: the account's
//! sign-in identity when known, else its grant). Feedback naming a token
//! leased from a different Google account than the one the account id now
//! holds (removed and re-added, or signed in again, as someone else), or
//! from a credential since removed, is kept only when it is a record-only
//! `usage` report. Any other outcome (`ok` included, which would lift the
//! new sign-in's verification flag) is answered `locked: false`, writes no
//! ledger row and changes nothing. With a known identity, signing the same
//! Google account in again, or a renewal that rotates the refresh token,
//! keeps its leases' reports landing; without one, both count as another
//! sign-in. A lease proven only by its stored row (a restart in between) has
//! no stamp to compare: its reports act.
//!
//! The feedback response's `locked` is true while any lock holds the account,
//! or the account for the reported `model`, whatever the outcome reported and
//! whichever feedback installed it: an `ok` from a session that is still
//! running during a cooldown answers `locked: true` too.
//!
//! Every grant carries the account's Cloud Code `project_id`, which callers
//! need to run Antigravity: the stored one (account home token file, else
//! the account meta), else one discovered with the account's own token
//! (`loadCodeAssist`, then `onboardUser`) and persisted. An account without
//! one is never handed out: it is skipped (and locked for a sign-in when
//! Cloud Code has no project for it), and the next account is tried.
//!
//! Both routes sit behind the data-plane gate (`api_gate`, which also
//! enforces each API key's expiry, monthly cap and per-minute rate limit) and
//! the subscription refusal ([`crate::guard::subscription_refusal`]). A
//! model-restricted API key must name an allowed model that an Antigravity
//! tier serves.

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Extension, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use pill_router_acp::antigravity_project::sync_stored_project;
use pill_router_acp::credentials::load_vault_credential;
use pill_router_acp::harness::ANTIGRAVITY_TOKEN_FILE;
use pill_router_acp::pollers::{
    GRANT_PROJECT_DEADLINE, ProjectDiscovery, ProjectLookup, antigravity_cloud_code_enabled,
};
use pill_router_acp::{AcpError, HarnessManager, account_home};
use pill_router_core::OutboundClient;
use pill_router_core::catalog::{RouteSource, effort_base};
use pill_router_core::config::AccountConfig;
use pill_router_core::events::{
    ActivityEventKind, ActivitySeverity, NewActivityEvent, is_duplicate_hard_lock,
    set_account_status_noting_signin, summary_model_paused, summary_quota_lock,
    summary_repeated_failures, summary_signin_lock,
};
use pill_router_core::quota::{AccountQuota, Eligibility, PLAN_NOT_INCLUDED, is_plan_not_included};
use pill_router_core::routing::{
    LockChange, LockKind, LockObserver, ModelPoolRouter, PlannedTierKind, QuotaLock, SessionKey,
    SessionKeySource, TRANSIENT_ESCALATION_THRESHOLD, TierTarget, account_key, account_model_key,
};
use pill_router_core::usage_study::{
    INTERVAL_FUTURE_SKEW_SECS, LEDGER_FIELD_MAX, LEDGER_TEXT_MAX, LedgerKind, NewLedgerEntry,
    ReportedUsage, SOURCE_GRANT, lease_id, quoted_error_field, sanitize_text, session_digest,
};
use pill_router_core::{
    CallerIdentity, ConfigStore, CoreResult, Database, OAuthCredential, REDACTED, RouterConfig,
    SubscriptionProvider, Vault,
};
use pill_router_proxy::engine::{Router503, tag_router_503};

use crate::auth::AuthState;

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;

/// Body limit of both grant routes.
pub const GRANT_BODY_LIMIT: usize = 64 * 1024;
/// Token endpoint reported when the account home names none.
pub const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
/// A granted access token is valid for at least this long (the default and
/// the floor of a request's `min_validity_secs`).
pub const MIN_GRANT_VALIDITY_SECS: i64 = 120;
/// Ceiling of a request's `min_validity_secs`.
pub const MAX_GRANT_VALIDITY_SECS: i64 = 1800;
/// Grants renew an access token once it expires within this long, so a
/// caller renewing its lease every few minutes gets a fresh token at once.
pub const GRANT_REFRESH_SKEW_SECS: i64 = 900;
/// Renewal horizon beyond a request's `min_validity_secs`.
const RENEW_HEADROOM_SECS: i64 = 120;
/// Longest `model`, `session`, `account_id` or excluded account id accepted.
pub const MAX_FIELD_BYTES: usize = 256;
/// Most leases the ledger remembers, over all tokens and callers (oldest
/// expiry evicted first).
pub const LEASE_LEDGER_CAP: usize = 4096;
/// A lease is remembered this long past its token's expiry (late feedback).
const LEASE_GRACE_SECS: i64 = 600;
/// How far back a stored `lease` row is looked up. Google's access tokens
/// live an hour (half a day at most), so an older row is past its expiry and
/// grace; this keeps the lookup to a day of one account's rows.
const LEASE_LOOKBACK_SECS: i64 = 24 * 3600;
/// Lock on an account whose token could not be made fresh.
const TOKEN_UNAVAILABLE_LOCK_SECS: i64 = 60;
/// `rate_limited` feedback without `retry_after_secs`.
const DEFAULT_RATE_LIMIT_SECS: u64 = 60;
/// Longest lock a `rate_limited` feedback may install.
const MAX_RATE_LIMIT_SECS: u64 = 24 * 3600;
/// Quota-exhaustion feedback with no known reset (the hard-lock default).
const DEFAULT_QUOTA_EXHAUSTED_SECS: u64 = 3600;
/// Longest lock quota-exhaustion feedback may install (a weekly window).
const MAX_QUOTA_RESET_SECS: u64 = 7 * 24 * 3600;
/// Distinct sessions that must report `invalid_argument` on one (account,
/// model) inside [`INVALID_ARGUMENT_WINDOW_SECS`] before that pair cools down.
pub const INVALID_ARGUMENT_SESSIONS: usize = 2;
/// How far back `invalid_argument` reports count toward a cooldown.
pub const INVALID_ARGUMENT_WINDOW_SECS: i64 = 600;
/// The first cooldown of an (account, model) pair; each further one within
/// [`INVALID_ARGUMENT_STRIKE_MEMORY_SECS`] of the last doubles it, up to
/// [`INVALID_ARGUMENT_MAX_COOLDOWN_SECS`].
pub const INVALID_ARGUMENT_COOLDOWN_SECS: i64 = 600;
/// Longest cooldown repeated `invalid_argument` reports may install.
pub const INVALID_ARGUMENT_MAX_COOLDOWN_SECS: i64 = 3600;
/// How long a cooldown is remembered for doubling the next one.
pub const INVALID_ARGUMENT_STRIKE_MEMORY_SECS: i64 = 2 * 3600;
/// Most (account, model) pairs the tracker remembers.
const INVALID_ARGUMENT_TRACKER_CAP: usize = 1024;
/// Affinity namespace of grants requested without a model.
const DEFAULT_AFFINITY_MODEL: &str = "antigravity";

/// Lock reasons installed by the grant broker that do not mean the account is
/// rate limited (they surface as 503, not 429).
const REASON_NEEDS_SIGNIN: &str = "grant:needs_signin";
// Lock reason of an account Cloud Code has no project for (a sign-in lock).
use pill_router_acp::antigravity_project::LOCK_REASON_NO_PROJECT as REASON_NO_PROJECT;
/// How long grants skip an account whose project could not be resolved for
/// now (grant-local: the account's harness routing is not affected). A
/// stored project or a new credential (a sign-in) ends it early.
pub const PROJECT_RETRY_SECS: i64 = 90;
const REASON_TOKEN_UNAVAILABLE: &str = "grant:token_unavailable";
const REASON_UNAUTHORIZED: &str = "grant:unauthorized";
/// Lock reason of `rate_limited` feedback.
const REASON_RATE_LIMITED: &str = "grant:rate_limited";
/// Lock reason of an (account, model) pair cooling down after repeated
/// `invalid_argument` feedback (transient: never a quota statement).
const REASON_INVALID_ARGUMENT: &str = "grant:invalid_argument";
// Lock reason of quota-exhaustion feedback (a rate limit: grants answer 429).
// Shared with the quota poller, which may clear it once a poll shows headroom.
use pill_router_acp::pollers::LOCK_REASON_GRANT_QUOTA_EXHAUSTED as REASON_QUOTA_EXHAUSTED;

/// Who an access token was leased to.
#[derive(Debug, Clone, PartialEq)]
pub struct LeaseRecord {
    pub account_id: String,
    /// API key of the caller (`None` when the data plane is open).
    pub api_key_id: Option<String>,
    pub expires_at: DateTime<Utc>,
    /// Whose credential the token was issued from: feedback on it is only
    /// acted on while the account still holds that Google account's.
    pub credential: CredentialStamp,
}

impl LeaseRecord {
    /// Whether this is a lease of `account_id` to `api_key_id`.
    fn is_of(&self, account_id: &str, api_key_id: Option<&str>) -> bool {
        self.account_id == account_id && self.api_key_id.as_deref() == api_key_id
    }
}

/// A non-reversible, in-memory fingerprint of the Google account a lease
/// was issued from: its sign-in identity (`account_ref`, the OIDC email,
/// else `sub`, which sign-in also uses to tell a re-sign-in of the same
/// account apart) when the credential names one, else its grant
/// ([`grant_fingerprint`], which changes with every new sign-in and with a
/// rotated refresh token). Never logged, stored or returned: its `Debug`
/// shows nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CredentialStamp(u64);

impl CredentialStamp {
    pub fn of(cred: &OAuthCredential) -> Self {
        match cred.account_ref.as_deref().filter(|r| !r.is_empty()) {
            Some(identity) => {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                // Tagged, so an identity never hashes like a grant.
                ("account_ref", identity).hash(&mut h);
                Self(h.finish())
            }
            None => Self(grant_fingerprint(cred)),
        }
    }
}

impl std::fmt::Debug for CredentialStamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CredentialStamp(..)")
    }
}

/// Bounded in-memory map `sha256(access_token) -> leases`, one per caller
/// (account and API key) the token went out to. Plaintext tokens are never
/// stored. Expired leases (past a grace period) are pruned lazily; at
/// capacity, counted over all leases, the one expiring first is evicted.
#[derive(Debug)]
pub struct LeaseLedger {
    cap: usize,
    /// Never holds an empty list.
    leases: HashMap<[u8; 32], Vec<LeaseRecord>>,
}

/// What [`LeaseLedger::lookup`] knows of a token.
#[derive(Debug, Clone, PartialEq)]
pub enum LeaseMatch {
    /// Leased to the caller asking, for the account it names.
    Held(LeaseRecord),
    /// Known only as leased to other callers or for other accounts, with the
    /// stamp of the credential it came from.
    Others(CredentialStamp),
    /// Not known here.
    Unknown,
}

impl LeaseLedger {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            leases: HashMap::new(),
        }
    }

    /// A shared ledger with the default capacity.
    pub fn shared() -> Arc<Mutex<LeaseLedger>> {
        Arc::new(Mutex::new(Self::new(LEASE_LEDGER_CAP)))
    }

    fn digest(token: &str) -> [u8; 32] {
        Sha256::digest(token.as_bytes()).into()
    }

    fn prune(&mut self, now: DateTime<Utc>) {
        // Not `expires_at + grace`: the expiry is the provider's, and the sum
        // can be out of range.
        let cutoff = now - Duration::seconds(LEASE_GRACE_SECS);
        self.leases.retain(|_, held| {
            held.retain(|r| r.expires_at > cutoff);
            !held.is_empty()
        });
    }

    /// Forget the lease expiring first.
    fn evict(&mut self) {
        let first = self
            .leases
            .iter()
            .flat_map(|(k, held)| {
                held.iter()
                    .enumerate()
                    .map(move |(i, r)| (r.expires_at, *k, i))
            })
            .min();
        if let Some((_, key, i)) = first
            && let Some(held) = self.leases.get_mut(&key)
        {
            held.swap_remove(i);
            if held.is_empty() {
                self.leases.remove(&key);
            }
        }
    }

    /// Remember that `token` was leased as `lease`, next to its leases to
    /// other callers; the same caller's earlier lease of it is replaced.
    pub fn record(&mut self, token: &str, lease: LeaseRecord, now: DateTime<Utc>) {
        self.prune(now);
        let key = Self::digest(token);
        if let Some(own) = self.leases.get_mut(&key).and_then(|held| {
            held.iter_mut()
                .find(|r| r.is_of(&lease.account_id, lease.api_key_id.as_deref()))
        }) {
            *own = lease;
            return;
        }
        if self.len() >= self.cap {
            self.evict();
        }
        self.leases.entry(key).or_default().push(lease);
    }

    /// The live lease of `token` on `account_id` to `api_key_id`, or whether
    /// it is known as leased otherwise.
    pub fn lookup(
        &mut self,
        token: &str,
        account_id: &str,
        api_key_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> LeaseMatch {
        self.prune(now);
        let Some(held) = self.leases.get(&Self::digest(token)) else {
            return LeaseMatch::Unknown;
        };
        match held.iter().find(|r| r.is_of(account_id, api_key_id)) {
            Some(own) => LeaseMatch::Held(own.clone()),
            // Any of them would do: a token comes from one sign-in.
            None => held
                .last()
                .map_or(LeaseMatch::Unknown, |r| LeaseMatch::Others(r.credential)),
        }
    }

    /// Leases remembered, over all tokens.
    pub fn len(&self) -> usize {
        self.leases.values().map(Vec::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.leases.is_empty()
    }
}

/// Everything the grant routes need.
#[derive(Clone)]
pub struct GrantState {
    pub config: ConfigStore,
    pub db: Database,
    pub vault: Arc<Vault>,
    pub pool: Arc<ModelPoolRouter>,
    pub harness: Arc<HarnessManager>,
    pub auth: AuthState,
    pub leases: Arc<Mutex<LeaseLedger>>,
    /// Cloud Code project discovery (`loadCodeAssist` / `onboardUser`).
    pub http: OutboundClient,
    /// Accounts whose project could not be resolved for now (see
    /// [`PROJECT_RETRY_SECS`]).
    pub project_retry: Arc<Mutex<ProjectRetry>>,
    /// Recent `invalid_argument` feedback per (account, model).
    pub invalid_argument: Arc<Mutex<InvalidArgumentTracker>>,
    /// Rate limits the feedback rejection and repeated-report log lines.
    pub feedback_log: Arc<Mutex<FeedbackLog>>,
}

/// Window of the feedback log lines: one line per (API key, account,
/// status) per window for rejections, one per (API key, account) for
/// repeated reports.
pub const FEEDBACK_LOG_WINDOW_SECS: i64 = 60;
/// Most windows kept; past it, a key's new accounts share one overflow
/// window per line kind (status). A line admitted there logs the request's
/// own account (or `-`) with `overflow=true`; only the flush line of that
/// window shows `account="*"`.
const FEEDBACK_LOG_KEYS: usize = 1024;
/// Most repeated `report_id`s remembered (oldest forgotten first).
const FEEDBACK_LOG_REPEATS: usize = 4096;

/// The account a feedback log window counts under.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum LogAccount {
    /// The request named none (or could not be read, or was refused
    /// before it was read).
    Unknown,
    /// The request's account id, scrubbed.
    Named(String),
    /// New accounts of a key once [`FEEDBACK_LOG_KEYS`] windows are kept.
    Overflow,
}

impl LogAccount {
    fn label(&self) -> &str {
        match self {
            Self::Unknown => "-",
            Self::Named(a) => a,
            Self::Overflow => "*",
        }
    }
}

/// Which feedback log line a window limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum LogLine {
    /// `feedback rejected`, per answer status.
    Rejected(u16),
    /// `repeated feedback report_id ignored`.
    RepeatedReport,
    /// `feedback: could not read the lease ledger`.
    LeaseLookup,
}

/// (API key id, account, line) of a feedback log window.
type LogKey = (Option<String>, LogAccount, LogLine);

/// What [`FeedbackLog::admit`] decided.
#[derive(Debug, PartialEq)]
struct LogVerdict {
    /// The key it was counted under (the overflow key past the cap).
    key: LogKey,
    /// `Some(n)`: log it, with `n` lines of its key suppressed since that
    /// key's last line; `None`: suppressed.
    log: Option<u64>,
    /// Ended windows of other keys that suppressed lines, with counts.
    flushed: Vec<(LogKey, u64)>,
}

/// Rate limits for the feedback log lines.
///
/// Suppressed counts are reported with the next line of their key, or,
/// once their window has ended, flushed when the next line of any key is
/// admitted: a count left when feedback stops waits for the next one (and
/// is lost on restart). That is enough for diagnosis.
#[derive(Debug, Default)]
pub struct FeedbackLog {
    /// Window start and suppressed count of each key.
    windows: HashMap<LogKey, (DateTime<Utc>, u64)>,
    /// (account, report_id) whose repeat was already logged.
    repeats: HashSet<(String, String)>,
    repeat_order: std::collections::VecDeque<(String, String)>,
}

impl FeedbackLog {
    pub fn shared() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self::default()))
    }

    fn admit(&mut self, key: LogKey, now: DateTime<Utc>) -> LogVerdict {
        let window = Duration::seconds(FEEDBACK_LOG_WINDOW_SECS);
        let mut flushed = Vec::new();
        self.windows.retain(|k, (start, n)| {
            let live = now - *start < window;
            if !live && *n > 0 && *k != key {
                flushed.push((k.clone(), *n));
            }
            live || *k == key
        });
        flushed.sort();
        let key = if self.windows.len() >= FEEDBACK_LOG_KEYS && !self.windows.contains_key(&key) {
            (key.0, LogAccount::Overflow, key.2)
        } else {
            key
        };
        let log = match self.windows.get_mut(&key) {
            Some((start, n)) if now - *start < window => {
                *n += 1;
                None
            }
            Some(entry) => Some(std::mem::replace(entry, (now, 0)).1),
            None => {
                self.windows.insert(key.clone(), (now, 0));
                Some(0)
            }
        };
        LogVerdict { key, log, flushed }
    }

    /// Whether this is the first repeat of `report_id` on `account` seen.
    fn first_repeat(&mut self, account: &str, report_id: &str) -> bool {
        let id = (account.to_string(), report_id.to_string());
        if !self.repeats.insert(id.clone()) {
            return false;
        }
        self.repeat_order.push_back(id);
        if self.repeat_order.len() > FEEDBACK_LOG_REPEATS
            && let Some(old) = self.repeat_order.pop_front()
        {
            self.repeats.remove(&old);
        }
        true
    }
}

/// Admit a feedback log line under `key`: log the suppressed counts of
/// ended windows, and return `Some(suppressed)` when the line itself is to
/// be logged (with the key it counted under).
fn admit_feedback_line(
    log: &Mutex<FeedbackLog>,
    key: LogKey,
    now: DateTime<Utc>,
) -> Option<(LogKey, u64)> {
    let verdict = log.lock().admit(key, now);
    for ((key_id, account, line), n) in &verdict.flushed {
        let (account, api_key_id) = (account.label(), key_id.as_deref().unwrap_or("-"));
        match line {
            LogLine::Rejected(status) => tracing::info!(
                status,
                account,
                api_key_id,
                suppressed = n,
                "feedback rejections suppressed"
            ),
            LogLine::RepeatedReport => tracing::info!(
                account,
                api_key_id,
                suppressed = n,
                "repeated feedback report_ids suppressed"
            ),
            LogLine::LeaseLookup => tracing::warn!(
                account,
                api_key_id,
                suppressed = n,
                "failed lease ledger reads suppressed"
            ),
        }
    }
    verdict.log.map(|n| (verdict.key, n))
}

/// Recent `invalid_argument` feedback of one (account, model) pair.
#[derive(Debug, Default)]
struct InvalidArgumentEntry {
    /// (when, session fingerprint) of the latest report of each distinct
    /// fingerprint inside the window: a fingerprint reporting again replaces
    /// its earlier report, so this never holds more than
    /// [`INVALID_ARGUMENT_SESSIONS`] entries.
    reports: Vec<(DateTime<Utc>, String)>,
    /// Cooldowns installed in a row (each within the strike memory of the
    /// last), and when the last one was installed.
    strikes: u32,
    last_cooldown: Option<DateTime<Utc>>,
    /// When the cooldown last installed ends. Reports before then are
    /// dropped: they come from sessions leased on the account before the
    /// pause, and must not escalate the same incident. The whole entry is
    /// forgotten when the pair's still-running lock is cleared (a sign-in,
    /// the account's removal, or a clean turn on the pair), or, once the
    /// cooldown has ended, by a sign-in or removal through `PrefixCleared`;
    /// see [`InvalidArgumentLockObserver`].
    cooling_until: Option<DateTime<Utc>>,
}

/// Counts `invalid_argument` feedback per (account, model) so a single
/// `400 INVALID_ARGUMENT` never locks anything, while one that keeps coming
/// back from unrelated sessions on the same account (Google answering an
/// account near the end of its allocation with a 400 instead of a 429) moves
/// new grants elsewhere for a while.
///
/// Reports are told apart by `session`, which callers must send for correct
/// counting: one session retrying then counts once. Without one, reports fall
/// back (best effort) to the digest of the leased token, which every session
/// sharing the account's current token has in common and which changes when
/// the token rotates.
///
/// While a cooldown runs, further reports on that pair are dropped (no
/// escalation inside one incident); only reports after it ends count toward
/// the next, doubled one. Clearing the pair's lock while its pause still
/// runs (a sign-in, the account's removal, or a clean turn on the pair,
/// taken as proof the pair works) forgets the pair at once: its reports,
/// cooldown and strikes, so the next burst starts over at the first step.
/// Once the pause has run out, only a sign-in or the account's removal
/// forgets it; a clean turn then keeps the strikes, so the next burst inside
/// the strike memory still doubles ([`InvalidArgumentLockObserver`]).
/// Memory is bounded: at most [`INVALID_ARGUMENT_SESSIONS`] reports per pair
/// and `INVALID_ARGUMENT_TRACKER_CAP` pairs.
#[derive(Debug, Default)]
pub struct InvalidArgumentTracker {
    entries: HashMap<(String, String), InvalidArgumentEntry>,
}

impl InvalidArgumentTracker {
    pub fn shared() -> Arc<Mutex<InvalidArgumentTracker>> {
        Arc::new(Mutex::new(Self::default()))
    }

    /// Record a report of `session` on (`account_id`, `model`) at `now`.
    /// Returns the cooldown to install when this report completes
    /// [`INVALID_ARGUMENT_SESSIONS`] distinct sessions inside the window
    /// (the counted reports are then spent), else `None`. A report while the
    /// pair's last cooldown still runs is dropped and returns `None`.
    pub fn record(
        &mut self,
        account_id: &str,
        model: &str,
        session: &str,
        now: DateTime<Utc>,
    ) -> Option<Duration> {
        let window = Duration::seconds(INVALID_ARGUMENT_WINDOW_SECS);
        let memory = Duration::seconds(INVALID_ARGUMENT_STRIKE_MEMORY_SECS);
        self.entries.retain(|_, e| {
            e.reports.retain(|(t, _)| *t + window > now);
            !e.reports.is_empty() || e.last_cooldown.is_some_and(|t| t + memory > now)
        });
        let key = (account_id.to_string(), model.to_string());
        if !self.entries.contains_key(&key) && self.entries.len() >= INVALID_ARGUMENT_TRACKER_CAP {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, e)| {
                    e.reports
                        .iter()
                        .map(|(t, _)| *t)
                        .chain(e.last_cooldown)
                        .max()
                })
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                self.entries.remove(&k);
            }
        }
        let e = self.entries.entry(key).or_default();
        if e.cooling_until.is_some_and(|u| now < u) {
            return None;
        }
        match e.reports.iter_mut().find(|(_, s)| s == session) {
            Some(r) => r.0 = now,
            None => e.reports.push((now, session.to_string())),
        }
        if e.reports.len() < INVALID_ARGUMENT_SESSIONS {
            return None;
        }
        e.reports.clear();
        let repeat = e.last_cooldown.is_some_and(|t| t + memory > now);
        e.strikes = if repeat {
            e.strikes.saturating_add(1)
        } else {
            1
        };
        e.last_cooldown = Some(now);
        let secs = INVALID_ARGUMENT_COOLDOWN_SECS
            .saturating_mul(1i64 << (e.strikes - 1).min(16))
            .min(INVALID_ARGUMENT_MAX_COOLDOWN_SECS);
        let d = Duration::seconds(secs);
        e.cooling_until = Some(now + d);
        Some(d)
    }

    /// `lock` (still running: the observer skips one that has run out) was
    /// just cleared off lock key `target`: forget the pair whose per-model
    /// key (`acct:{id}:{model}`) it is, unless that pair's last
    /// cooldown was counted after the lock was installed (a cooldown being
    /// installed while the clear ran: its own lock is not the one cleared).
    pub fn lock_cleared(&mut self, target: &str, lock: &QuotaLock) {
        self.entries.retain(|(account, model), e| {
            account_model_key(account, model) != target
                || e.last_cooldown.is_some_and(|c| c > lock.rejected_at)
        });
    }

    /// Every lock key starting with `prefix` was just cleared (such as all
    /// of one account's, `acct:{id}:`): forget each pair under it, whether
    /// it holds reports only or a cooldown that has ended, so an account
    /// signed in again or re-added under the same id starts clean. A pair
    /// still cooling down at `now` is kept: its lock was cleared (and the
    /// pair forgotten) by [`Self::lock_cleared`] first, so one still here is
    /// a cooldown installed while the clear ran.
    pub fn forget_prefix(&mut self, prefix: &str, now: DateTime<Utc>) {
        self.entries.retain(|(account, model), e| {
            !account_model_key(account, model).starts_with(prefix)
                || e.cooling_until.is_some_and(|u| now < u)
        });
    }
}

/// Keeps an [`InvalidArgumentTracker`] in step with the lock table: a pair is
/// forgotten the moment its still-running lock is cleared, or a prefix over
/// its account is (see
/// [`InvalidArgumentTracker::lock_cleared`] and
/// [`InvalidArgumentTracker::forget_prefix`]). Installs are ignored: the
/// tracker installs its own pauses.
///
/// Deadlock-free: the table calls observers only after releasing its own
/// locks, and this takes only the tracker's mutex, never calling back into
/// the table while holding it. The feedback path ([`count_invalid_argument`])
/// takes the tracker and the table one after the other, never one inside
/// the other, so no thread ever waits on one while holding the other. Only
/// clears take the tracker here: an install returns before touching it.
pub struct InvalidArgumentLockObserver {
    tracker: Arc<Mutex<InvalidArgumentTracker>>,
    clock: pill_router_core::SharedClock,
}

impl InvalidArgumentLockObserver {
    pub fn new(
        tracker: Arc<Mutex<InvalidArgumentTracker>>,
        clock: pill_router_core::SharedClock,
    ) -> Self {
        Self { tracker, clock }
    }
}

impl LockObserver for InvalidArgumentLockObserver {
    fn on_change(&self, change: LockChange<'_>) {
        match change {
            LockChange::Installed { .. } => {}
            // Per-model keys (`acct:{id}:{model}`) only: an account-wide key
            // (`acct:{id}`; account ids never hold a `:`) never names a
            // pair, and the tracker holds nothing for other keys. A lock that
            // has already run out is ignored (as `LedgerLockRecorder` does):
            // a clean turn after the pause ended (which takes the spent lock
            // off the table) keeps the pair's strikes, so the next burst still
            // escalates. A sign-in or removal forgets ended cooldowns through
            // `PrefixCleared`.
            LockChange::Cleared { target, lock } => {
                if lock.until > self.clock.now()
                    && target
                        .strip_prefix("acct:")
                        .is_some_and(|rest| rest.contains(':'))
                {
                    self.tracker.lock().lock_cleared(target, lock);
                }
            }
            LockChange::PrefixCleared { prefix } => {
                if prefix.starts_with("acct:") {
                    let now = self.clock.now();
                    self.tracker.lock().forget_prefix(prefix, now);
                }
            }
        }
    }
}

/// Per account: until when grants skip project discovery, and a fingerprint
/// of the credential it failed with (a new sign-in ends the wait).
#[derive(Debug, Default)]
pub struct ProjectRetry {
    until: HashMap<String, (DateTime<Utc>, u64)>,
}

impl ProjectRetry {
    pub fn shared() -> Arc<Mutex<ProjectRetry>> {
        Arc::new(Mutex::new(Self::default()))
    }

    fn waiting(&mut self, account_id: &str, fingerprint: u64, now: DateTime<Utc>) -> bool {
        match self.until.get(account_id) {
            Some((t, fp)) if *t > now && *fp == fingerprint => true,
            Some(_) => {
                self.until.remove(account_id);
                false
            }
            None => false,
        }
    }

    fn start(&mut self, account_id: &str, fingerprint: u64, now: DateTime<Utc>) {
        self.until.retain(|_, (t, _)| *t > now);
        self.until.insert(
            account_id.to_string(),
            (now + Duration::seconds(PROJECT_RETRY_SECS), fingerprint),
        );
    }

    fn clear(&mut self, account_id: &str) {
        self.until.remove(account_id);
    }
}

/// A non-reversible fingerprint of the credential's grant (its refresh
/// token, else its access token): changes with a new sign-in.
fn grant_fingerprint(cred: &OAuthCredential) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    cred.refresh_token
        .as_ref()
        .map_or(cred.access_token.expose(), |r| r.expose())
        .hash(&mut h);
    h.finish()
}

/// The two grant routes (mounted on the data plane, behind `api_gate`).
pub fn router(state: GrantState) -> Router {
    Router::new()
        .route("/v1/grants/antigravity", post(grant))
        .route(FEEDBACK_PATH, post(feedback))
        .layer(axum::extract::DefaultBodyLimit::max(GRANT_BODY_LIMIT))
        .with_state(state)
}

fn json_error(status: StatusCode, kind: &str, message: &str) -> Response {
    let mut r = (
        status,
        axum::Json(json!({"error": {"type": kind, "message": message}})),
    )
        .into_response();
    r.extensions_mut().insert(Rejection {
        kind: kind.to_string(),
        message: message.to_string(),
    });
    r
}

/// The error a [`json_error`] answer (or an `api_gate` refusal) carries,
/// kept on the response (never sent) so the feedback rejection log can
/// name it.
#[derive(Debug, Clone)]
pub(crate) struct Rejection {
    pub kind: String,
    pub message: String,
}

fn no_store(mut r: Response) -> Response {
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// Parse a JSON object body (an empty body reads as `{}`).
fn parse_object<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Response> {
    let v: Value = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(body).map_err(|_| {
            json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "request body must be a JSON object",
            )
        })?
    };
    if !v.is_object() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "request body must be a JSON object",
        ));
    }
    serde_json::from_value(v).map_err(|e| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            &format!("invalid request: {e}"),
        )
    })
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// A trimmed optional field of at most [`MAX_FIELD_BYTES`] (else 400).
fn bounded(name: &str, v: Option<String>) -> Result<Option<String>, Response> {
    let v = non_empty(v);
    if v.as_ref().is_some_and(|s| s.len() > MAX_FIELD_BYTES) {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            &format!("`{name}` is longer than {MAX_FIELD_BYTES} bytes"),
        ));
    }
    Ok(v)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GrantRequest {
    model: Option<String>,
    session: Option<String>,
    /// `null` reads as empty.
    exclude_accounts: Option<Vec<String>>,
    /// Minimum remaining lifetime of the granted token, clamped to
    /// [`MIN_GRANT_VALIDITY_SECS`]..=[`MAX_GRANT_VALIDITY_SECS`].
    min_validity_secs: Option<u64>,
    /// Optional caller node name (usage study only; a non-string is ignored).
    node: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FeedbackRequest {
    account_id: Option<String>,
    outcome: Option<String>,
    /// The model the token was used for; `invalid_argument` without one does
    /// not count.
    model: Option<String>,
    /// The caller's stable per-thread session (the one its grants use for
    /// affinity). Required for `invalid_argument` to count correctly; see
    /// [`InvalidArgumentTracker`].
    session: Option<String>,
    retry_after_secs: Option<u64>,
    reason: Option<String>,
    access_token: Option<String>,
    // Usage study fields (SPEC.md "Grant feedback usage contract"). All
    // optional and read leniently: a malformed one is dropped, never a 400,
    // so a feedback report always lands its outcome.
    /// `{input, output, cache_read, cache_write, requests}`.
    usage: Option<Value>,
    /// Unix milliseconds: the report interval `usage` covers.
    interval_start: Option<Value>,
    interval_end: Option<Value>,
    /// Google's raw error fields, as the lessee received them.
    #[serde(rename = "quotaResetDelay")]
    quota_reset_delay: Option<Value>,
    #[serde(rename = "quotaResetTimeStamp")]
    quota_reset_timestamp: Option<Value>,
    /// Error text (kept to its first 300 characters).
    message: Option<Value>,
    node: Option<Value>,
    /// The reporter's idempotency key (1..=64 printable characters).
    report_id: Option<Value>,
}

/// The usage-study fields of a feedback report, read leniently.
#[derive(Debug, Default, Clone, PartialEq)]
struct StudyFields {
    usage: Option<ReportedUsage>,
    interval_start: Option<DateTime<Utc>>,
    interval_end: Option<DateTime<Utc>>,
    quota_reset_delay: Option<String>,
    quota_reset_timestamp: Option<String>,
    message: Option<String>,
    node: Option<String>,
    report_id: Option<String>,
}

/// The record-only feedback outcome (SPEC.md §1): the report is written to
/// the usage study ledger and changes nothing else.
const OUTCOME_USAGE: &str = "usage";
/// Longest `report_id` accepted.
const MAX_REPORT_ID_CHARS: usize = 64;
/// A report interval may start at most this long ago.
const INTERVAL_MAX_AGE_DAYS: i64 = 7;

/// A JSON string as is, a number or other value as compact JSON; `None` for
/// null or an empty string.
fn raw_text(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Null => None,
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        other => Some(other.to_string()),
    }
}

/// An integer in `0..=i64::MAX`: a JSON integer, or a string of plain
/// ASCII decimal digits once surrounding whitespace is trimmed (no sign);
/// anything else is malformed and dropped.
fn count_of(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => {
            let s = s.trim();
            (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                .then(|| s.parse::<u64>().ok())
                .flatten()
        }
        _ => None,
    }
    .filter(|n| i64::try_from(*n).is_ok())
}

/// Unix milliseconds as a time.
fn millis_of(v: Option<&Value>) -> Option<DateTime<Utc>> {
    let ms = match v? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }?;
    DateTime::from_timestamp_millis(ms).filter(|_| ms >= 0)
}

/// The feedback `usage` object (SPEC.md §1): each of `input`, `output`,
/// `cache_read`, `cache_write`, `reasoning`, `requests` that is a valid
/// count; unknown keys are ignored. `None` when it is absent, not an object,
/// or names none of them.
fn reported_usage(v: Option<&Value>) -> Option<ReportedUsage> {
    let o = v?.as_object()?;
    let u = ReportedUsage {
        input: count_of(o.get("input")),
        output: count_of(o.get("output")),
        cache_read: count_of(o.get("cache_read")),
        cache_write: count_of(o.get("cache_write")),
        reasoning: count_of(o.get("reasoning")),
        requests: count_of(o.get("requests")),
    };
    (!u.is_empty()).then_some(u)
}

/// A `report_id` of 1..=[`MAX_REPORT_ID_CHARS`] printable characters.
fn report_id_of(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?.trim();
    (!s.is_empty()
        && s.chars().count() <= MAX_REPORT_ID_CHARS
        && s.chars().all(|c| !c.is_control()))
    .then(|| s.to_string())
}

/// The report interval, when it is plausible: start <= end, end at most
/// [`INTERVAL_FUTURE_SKEW_SECS`] ahead of `now`, start at most
/// [`INTERVAL_MAX_AGE_DAYS`] ago. Anything else (seconds sent as
/// milliseconds, a swapped pair) is dropped whole.
fn report_interval(
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
    let latest = now + Duration::seconds(INTERVAL_FUTURE_SKEW_SECS);
    let earliest = now - Duration::days(INTERVAL_MAX_AGE_DAYS);
    let ok = |t: DateTime<Utc>| t >= earliest && t <= latest;
    match (start, end) {
        (Some(a), Some(b)) if a <= b && ok(a) && ok(b) => (Some(a), Some(b)),
        (Some(a), None) if ok(a) => (Some(a), None),
        (None, Some(b)) if ok(b) => (None, Some(b)),
        _ => (None, None),
    }
}

fn study_fields(req: &FeedbackRequest, now: DateTime<Utc>) -> StudyFields {
    let (start, end) = report_interval(
        millis_of(req.interval_start.as_ref()),
        millis_of(req.interval_end.as_ref()),
        now,
    );
    let message = raw_text(req.message.as_ref());
    // Sent as fields, else quoted in the reason or message text.
    let quoted = |key: &str| {
        [req.reason.as_deref(), message.as_deref()]
            .into_iter()
            .flatten()
            .find_map(|t| quoted_error_field(t, key))
    };
    StudyFields {
        usage: reported_usage(req.usage.as_ref()),
        interval_start: start,
        interval_end: end,
        quota_reset_delay: raw_text(req.quota_reset_delay.as_ref())
            .or_else(|| quoted("quotaResetDelay")),
        quota_reset_timestamp: raw_text(req.quota_reset_timestamp.as_ref())
            .or_else(|| quoted("quotaResetTimeStamp")),
        message,
        node: req
            .node
            .as_ref()
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string),
        report_id: report_id_of(req.report_id.as_ref()),
    }
}

/// Whether `account_id` no longer holds a credential of the Google account
/// `stamp` was taken from: another account's, or none. A vault read that
/// fails counts as not replaced, so the report is acted on as it would have
/// been without a stamp.
fn credential_replaced(s: &GrantState, account_id: &str, stamp: CredentialStamp) -> bool {
    match load_vault_credential(&s.db, &s.vault, AG, account_id) {
        Ok(Some(cred)) => CredentialStamp::of(&cred) != stamp,
        Ok(None) => true,
        Err(e) => {
            tracing::warn!(account = %account_id, error = %e, "feedback: could not read the account's credential");
            false
        }
    }
}

/// Whether the stored ledger shows that `token` was leased to `api_key_id`
/// (`None`: the open data plane) for `account_id`, under the same expiry and
/// grace as [`LeaseLedger::lookup`].
fn lease_on_record(
    s: &GrantState,
    account_id: &str,
    token: &str,
    api_key_id: Option<&str>,
    now: DateTime<Utc>,
) -> CoreResult<bool> {
    s.db.lease_on_record(
        account_id,
        &lease_id(token),
        api_key_id,
        now - Duration::seconds(LEASE_LOOKBACK_SECS),
        now - Duration::seconds(LEASE_GRACE_SECS),
    )
}

/// The feedback answer's `locked`: the account, or this account for the
/// reported route model, is locked now.
fn feedback_locked(
    s: &GrantState,
    cfg: &RouterConfig,
    account_id: &str,
    model: Option<&str>,
) -> bool {
    let now = s.pool.now();
    s.pool.locks().get(&account_key(account_id), now).is_some()
        || antigravity_route(cfg, model).is_some_and(|r| {
            s.pool
                .locks()
                .get(&account_model_key(account_id, &r.model), now)
                .is_some()
        })
}

/// Append a usage study row; a failure is logged, never returned. `false`
/// only when the row repeats a `report_id` already recorded.
fn ledger_write(s: &GrantState, e: &NewLedgerEntry) -> bool {
    match s.db.insert_ledger_entry(e) {
        Ok(id) => id.is_some(),
        Err(err) => {
            tracing::warn!(account = %e.account_id, error = %err, "usage study: lease ledger row not written");
            true
        }
    }
}

/// The caller identity `api_gate` always attaches; absent means the route
/// was mounted without the gate, so fail closed.
fn caller_of(c: Option<Extension<CallerIdentity>>) -> Result<CallerIdentity, Response> {
    c.map(|Extension(c)| c).ok_or_else(|| {
        json_error(
            StatusCode::FORBIDDEN,
            "permission_error",
            "no caller identity on this request",
        )
    })
}

fn model_not_allowed(message: &str) -> Response {
    json_error(StatusCode::FORBIDDEN, "model_not_allowed", message)
}

/// Model admission shared by both routes: a model-restricted API key must
/// name a model it allows that resolves to an Antigravity chat route (a
/// leased token is good for any Antigravity model, so a key without an
/// Antigravity chat model must never obtain one).
fn admit_caller(
    cfg: &RouterConfig,
    caller: &CallerIdentity,
    model: Option<&str>,
) -> Result<(), Response> {
    admit_allowlist(caller, model)?;
    let Some(m) = model.filter(|_| !caller.allowed_models.is_empty()) else {
        return Ok(());
    };
    if antigravity_route(cfg, Some(m)).is_none() {
        if cfg.route(m).is_some_and(|r| r.image_generation) {
            return Err(model_not_allowed(&format!(
                "model `{m}` is an image model; Antigravity grants are for chat models"
            )));
        }
        return Err(model_not_allowed(&format!(
            "model `{m}` is not served by Antigravity accounts"
        )));
    }
    Ok(())
}

/// The allowlist half of [`admit_caller`], on the requested name alone and
/// before any route resolution: a model-restricted key must name a model it
/// allows. Runs first on both routes, so a refused key never resolves a
/// route or copies the config.
fn admit_allowlist(caller: &CallerIdentity, model: Option<&str>) -> Result<(), Response> {
    if caller.allowed_models.is_empty() {
        return Ok(());
    }
    let Some(m) = model else {
        return Err(model_not_allowed(
            "this API key is restricted to specific models: name an allowed Antigravity model",
        ));
    };
    if !caller.allows(m) {
        return Err(model_not_allowed(&format!(
            "model `{m}` is not allowed for this API key"
        )));
    }
    Ok(())
}

/// `cfg` with the catalog's routes folded into `models`, so grant
/// admission, account scoping and verdicts see discovered models, and a
/// wildcard route for `model` when nothing else (its own route or an effort
/// sibling) serves it on Antigravity. Only for this request: the live config
/// is never changed. Unchanged (no copy) when the catalog adds nothing.
fn catalog_view(
    pool: &ModelPoolRouter,
    cfg: Arc<RouterConfig>,
    model: Option<&str>,
) -> Arc<RouterConfig> {
    let extra: Vec<pill_router_core::routing::ModelRoute> = pool
        .effective_models(&cfg)
        .into_iter()
        .filter(|r| r.source != RouteSource::Explicit)
        .map(|r| r.route)
        .collect();
    let mut view = if extra.is_empty() {
        cfg
    } else {
        let mut v = (*cfg).clone();
        v.models.extend(extra);
        Arc::new(v)
    };
    if let Some(m) = model
        && antigravity_route(&view, Some(m)).is_none()
        && let Some(w) = pool
            .resolve_route(&view, m)
            .filter(|r| r.source.is_wildcard())
    {
        Arc::make_mut(&mut view).models.push(w.route);
    }
    view
}

/// Whether `route` is a chat route with a subscription tier served by
/// Antigravity accounts. Image routes never count: a leased token is good for
/// every Antigravity chat model, so a key allowed only an image route must
/// not obtain one (`GET /v1/capabilities` applies the same rule).
fn serves_antigravity(route: &pill_router_core::routing::ModelRoute) -> bool {
    !route.image_generation
        && route.tiers.iter().any(
            |t| matches!(&t.target, TierTarget::SubscriptionPool { provider, .. } if *provider == AG),
        )
}

/// The route serving `model` on Antigravity accounts: its own route (name or
/// alias), else the first configured Antigravity route of the same base
/// model at another effort (`gemini-4-neon-xhigh` or `gemini-4-neon` resolve
/// to a configured `gemini-4-neon-high`). Effort is a request setting, not a
/// different quota, so siblings draw from the same buckets. Admission still
/// checks the requested name against a restricted key first.
fn antigravity_route<'a>(
    cfg: &'a RouterConfig,
    model: Option<&str>,
) -> Option<&'a pill_router_core::routing::ModelRoute> {
    let model = model?;
    if let Some(route) = cfg.route(model) {
        return serves_antigravity(route).then_some(route);
    }
    let base = effort_base(model);
    let named = |r: &&pill_router_core::routing::ModelRoute, f: &dyn Fn(&str) -> bool| {
        serves_antigravity(r) && (f(r.model.as_str()) || r.aliases.iter().any(|a| f(a.as_str())))
    };
    // The base model's own route first, then the first sibling effort.
    cfg.models
        .iter()
        .find(|r| named(r, &|n| n == base))
        .or_else(|| {
            cfg.models
                .iter()
                .find(|r| named(r, &|n| effort_base(n) == base))
        })
}

/// Models of the configured routes Antigravity accounts serve.
fn antigravity_models(cfg: &RouterConfig) -> Vec<&str> {
    cfg.models
        .iter()
        .filter(|r| serves_antigravity(r))
        .map(|r| r.model.as_str())
        .collect()
}

/// Models of the configured routes whose Antigravity tier serves
/// `account_id` (a tier without an account list serves them all). An
/// account no route names gets every Antigravity route model.
fn served_models<'a>(cfg: &'a RouterConfig, account_id: &str) -> Vec<&'a str> {
    let serves = |r: &pill_router_core::routing::ModelRoute| {
        !r.image_generation
            && r.tiers.iter().any(|t| {
                matches!(&t.target, TierTarget::SubscriptionPool { provider, accounts, .. }
                if *provider == AG
                    && (accounts.is_empty() || accounts.iter().any(|a| a == account_id)))
            })
    };
    let own: Vec<&str> = cfg
        .models
        .iter()
        .filter(|r| serves(r))
        .map(|r| r.model.as_str())
        .collect();
    if own.is_empty() {
        antigravity_models(cfg)
    } else {
        own
    }
}

/// The affinity namespace of a grant (and of its feedback).
fn affinity_model(cfg: &RouterConfig, model: Option<&str>) -> String {
    match (antigravity_route(cfg, model), model) {
        (Some(route), _) => route.model.clone(),
        (None, Some(m)) => m.to_string(),
        (None, None) => DEFAULT_AFFINITY_MODEL.to_string(),
    }
}

fn session_key(value: &str) -> SessionKey {
    SessionKey {
        value: value.to_string(),
        source: SessionKeySource::Body,
        field: "session".into(),
    }
}

fn is_antigravity(cfg: &RouterConfig, id: &str) -> Option<AccountConfig> {
    cfg.account(id).filter(|a| a.provider == AG).cloned()
}

/// The Antigravity accounts a grant for `model` may draw from (enabled only):
/// the route's Antigravity tiers, else every Antigravity account.
fn scope_accounts(cfg: &RouterConfig, model: Option<&str>) -> Vec<AccountConfig> {
    let mut out: Vec<AccountConfig> = Vec::new();
    let mut push = |a: &AccountConfig| {
        if a.provider == AG && a.enabled && !out.iter().any(|o| o.id == a.id) {
            out.push(a.clone());
        }
    };
    match antigravity_route(cfg, model) {
        Some(route) => {
            for t in &route.tiers {
                if let TierTarget::SubscriptionPool {
                    provider, accounts, ..
                } = &t.target
                {
                    if *provider != AG {
                        continue;
                    }
                    if accounts.is_empty() {
                        cfg.accounts.iter().for_each(&mut push);
                    } else {
                        accounts
                            .iter()
                            .filter_map(|id| cfg.account(id))
                            .for_each(&mut push);
                    }
                }
            }
        }
        None => cfg.accounts.iter().for_each(&mut push),
    }
    out
}

/// Quota verdict of one account for a grant.
struct QuotaVerdict {
    eligible: bool,
    /// Ineligible because a quota window is used up (a rate limit, not a
    /// sign-in or validation problem).
    exhausted: bool,
    remaining_pct: f64,
    /// When capacity returns, if exhausted and known.
    available_at: Option<DateTime<Utc>>,
    /// The account provably has no quota for a family the request needs
    /// (a Google Workspace plan without `claude_gpt`): ineligible for that
    /// model, or ranked after accounts that cover every served family.
    lacks_family: bool,
}

/// When every exhausted bucket in `keys` has reset (`None` if any is unknown).
fn exhausted_until(
    q: &AccountQuota,
    keys: &[pill_router_core::quota::BucketKey],
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let mut until: Option<DateTime<Utc>> = None;
    for k in keys {
        let Some(b) = q.bucket(k) else { continue };
        if b.exhausted_at(now) {
            let r = b.resets_at.filter(|r| *r > now)?;
            until = Some(until.map_or(r, |u| u.max(r)));
        }
    }
    until
}

fn model_verdict(q: &AccountQuota, model: &str, now: DateTime<Utc>) -> QuotaVerdict {
    let e: Eligibility = q.eligibility(model, now);
    let exhausted = !e.eligible
        && !q.needs_signin
        && !q.validation_required
        && e.reason
            .as_deref()
            .is_some_and(|r| r.starts_with("EXHAUSTED"));
    QuotaVerdict {
        eligible: e.eligible,
        exhausted,
        remaining_pct: e.remaining_pct,
        available_at: exhausted
            .then(|| exhausted_until(q, &e.buckets, now))
            .flatten(),
        lacks_family: !e.eligible
            && (q.missing_family(model).is_some()
                || e.reason.as_deref() == Some(PLAN_NOT_INCLUDED)),
    }
}

/// Whether `model` draws from an Antigravity Gemini family (`gemini`,
/// `gemini_argon`).
fn is_gemini_model(model: &str) -> bool {
    pill_router_core::quota::antigravity_lane_of(&pill_router_core::provider::antigravity_family(
        model,
    )) == Some(pill_router_core::quota::ANTIGRAVITY_GEMINI)
}

/// Model-independent verdict over the families Antigravity routes serve on
/// this account (`served`, its route models), among those metered here. A
/// family no route serves (e.g. an unused, never-drained `claude_gpt`) must
/// never make an account whose served family is spent look healthy. The
/// account is eligible while any served family has room, ranked by its
/// tightest one (a spent family counts as none), so accounts with room in
/// every served family come first. A served family this polled account does
/// not meter at all (a Google Workspace plan reporting only a weekly `gemini`
/// window has no `claude_gpt` quota) counts as spent: the account stays
/// leasable for its other served families, and is ineligible when it serves
/// none of them. With no served model metered here and none of a family the
/// account lacks, every family (bucket scope) counts.
fn overall_verdict(q: &AccountQuota, served: &[&str], now: DateTime<Utc>) -> QuotaVerdict {
    if q.needs_signin || q.validation_required {
        return QuotaVerdict {
            eligible: false,
            exhausted: false,
            remaining_pct: 0.0,
            available_at: None,
            lacks_family: false,
        };
    }
    if q.buckets.is_empty() {
        return QuotaVerdict {
            eligible: true,
            exhausted: false,
            remaining_pct: 100.0,
            available_at: None,
            lacks_family: false,
        };
    }
    let mut seen: Vec<Vec<pill_router_core::quota::BucketKey>> = Vec::new();
    let mut verdicts: Vec<QuotaVerdict> = Vec::new();
    // Some served model's family has no window on this account at all, or
    // is not on its plan.
    let mut missing = false;
    // A plan whose quota summary says what it excludes (a Workspace plan's
    // third-party models) meters nothing else it reports no window for:
    // Gemini there is unmetered, served without a window to read.
    let authoritative = q.buckets.iter().any(is_plan_not_included);
    let mut unmetered = false;
    for m in served {
        let mut keys = q.buckets_for(m);
        if keys.is_empty() {
            match q.missing_family(m) {
                Some(_) => missing = true,
                // Only Gemini is unmetered on such a plan: a served model of
                // no known family never vouches for the account.
                None => unmetered |= authoritative && is_gemini_model(m),
            }
            continue;
        }
        let v = model_verdict(q, m, now);
        if !v.eligible && v.lacks_family {
            missing = true;
            continue;
        }
        keys.sort();
        if seen.contains(&keys) {
            continue;
        }
        seen.push(keys);
        verdicts.push(v);
    }
    if unmetered {
        verdicts.push(QuotaVerdict {
            eligible: true,
            exhausted: false,
            remaining_pct: 100.0,
            available_at: None,
            lacks_family: false,
        });
    }
    if verdicts.is_empty() {
        // Never lease through a family no served route draws from.
        if missing {
            return QuotaVerdict {
                eligible: false,
                exhausted: false,
                remaining_pct: 0.0,
                available_at: None,
                lacks_family: true,
            };
        }
        // Nothing served is metered here and the plan's summary only names
        // what it excludes: what it serves (Gemini) is unmetered.
        if authoritative {
            return QuotaVerdict {
                eligible: true,
                exhausted: false,
                remaining_pct: 100.0,
                available_at: None,
                lacks_family: false,
            };
        }
        return scope_verdict(q, now);
    }
    // Ranked by the tightest served family it meters; one it lacks ranks it
    // after every account covering them all (`lacks_family`), still in
    // order of that room among its kind.
    let tightest = verdicts
        .iter()
        .map(|v| if v.eligible { v.remaining_pct } else { 0.0 })
        .fold(100.0_f64, f64::min);
    let mut v = best_of(verdicts);
    if v.eligible {
        v.remaining_pct = tightest;
    }
    v.lacks_family = missing;
    v
}

/// The best of several family verdicts: eligible with the most room when any
/// is; else exhausted (available at the soonest reset, unknown when any
/// exhausted one's is) when any is, else ineligible.
fn best_of(verdicts: Vec<QuotaVerdict>) -> QuotaVerdict {
    let best = verdicts
        .iter()
        .filter(|v| v.eligible)
        .map(|v| v.remaining_pct)
        .fold(None, |b: Option<f64>, r| Some(b.map_or(r, |b| b.max(r))));
    if let Some(rem) = best {
        return QuotaVerdict {
            eligible: true,
            exhausted: false,
            remaining_pct: rem,
            available_at: None,
            lacks_family: false,
        };
    }
    let exhausted: Vec<&QuotaVerdict> = verdicts.iter().filter(|v| v.exhausted).collect();
    let available_at = if exhausted.iter().any(|v| v.available_at.is_none()) {
        None
    } else {
        exhausted.iter().filter_map(|v| v.available_at).min()
    };
    QuotaVerdict {
        eligible: false,
        exhausted: !exhausted.is_empty(),
        remaining_pct: 0.0,
        available_at,
        lacks_family: false,
    }
}

/// Verdict over every metered family (bucket scope): eligible while any
/// still has every one of its windows open.
fn scope_verdict(q: &AccountQuota, now: DateTime<Utc>) -> QuotaVerdict {
    let mut scopes: Vec<Option<String>> = Vec::new();
    for b in &q.buckets {
        if !scopes.contains(&b.key.scope) {
            scopes.push(b.key.scope.clone());
        }
    }
    let mut verdicts = Vec::new();
    for scope in scopes {
        let group: Vec<_> = q.buckets.iter().filter(|b| b.key.scope == scope).collect();
        if group.iter().any(|b| !b.eligible) {
            continue;
        }
        if group.iter().any(|b| b.exhausted_at(now)) {
            let keys: Vec<_> = group.iter().map(|b| b.key.clone()).collect();
            verdicts.push(QuotaVerdict {
                eligible: false,
                exhausted: true,
                remaining_pct: 0.0,
                available_at: exhausted_until(q, &keys, now),
                lacks_family: false,
            });
            continue;
        }
        let rem = group
            .iter()
            .map(|b| b.remaining_at(now))
            .fold(100.0_f64, f64::min);
        verdicts.push(QuotaVerdict {
            eligible: true,
            exhausted: false,
            remaining_pct: rem,
            available_at: None,
            lacks_family: false,
        });
    }
    best_of(verdicts)
}

fn verdict(
    pool: &ModelPoolRouter,
    cfg: &RouterConfig,
    id: &str,
    model: Option<&str>,
    now: DateTime<Utc>,
) -> QuotaVerdict {
    // A Workspace plan refuses third-party models even before its first
    // poll, as the router does.
    let q = pool.quotas().get(id);
    let q = match cfg.account(id) {
        Some(a) => pill_router_core::quota::with_plan_exclusions(a, q, now),
        None => q,
    };
    match q {
        Some(q) => match model {
            Some(m) => model_verdict(&q, m, now),
            None => overall_verdict(&q, &served_models(cfg, id), now),
        },
        None => QuotaVerdict {
            eligible: true,
            exhausted: false,
            remaining_pct: 100.0,
            available_at: None,
            lacks_family: false,
        },
    }
}

/// Lock reasons the grant broker installs for problems other than a rate
/// limit (sign-in, unusable token, rejected token).
fn broker_non_rate_limit(reason: &str) -> bool {
    [
        REASON_NEEDS_SIGNIN,
        REASON_TOKEN_UNAVAILABLE,
        REASON_UNAUTHORIZED,
    ]
    .iter()
    .any(|p| reason.starts_with(p))
}

fn status_blocked(db: &Database, id: &str) -> bool {
    db.get_account(id)
        .ok()
        .flatten()
        .is_some_and(|r| matches!(r.status.as_str(), "needs_signin" | "disabled"))
}

/// Whether `id` is out for a reason other than a rate limit: its stored
/// status (`needs_signin`, `disabled`) or its quota flags (`needs_signin`,
/// e.g. set with the proxy's hard auth lock, or `validation_required`).
/// Hard locks alone do not say this: quota exhaustion installs them too.
fn signin_blocked(s: &GrantState, id: &str) -> bool {
    status_blocked(&s.db, id)
        || s.pool
            .quotas()
            .get(id)
            .is_some_and(|q| q.needs_signin || q.validation_required)
}

/// Candidate accounts in the order to try them.
fn candidates(
    s: &GrantState,
    cfg: &RouterConfig,
    model: Option<&str>,
    session: Option<&str>,
    excluded: &HashSet<String>,
) -> Vec<AccountConfig> {
    let mut out: Vec<AccountConfig> = Vec::new();
    let mut push = |a: AccountConfig| {
        if !excluded.contains(&a.id) && !out.iter().any(|o| o.id == a.id) {
            out.push(a);
        }
    };

    if let Some(route) = antigravity_route(cfg, model) {
        let sess = session.map(session_key);
        // Planned on the resolved route, so an effort variant without its
        // own route plans like its configured sibling. `NoCapacity`: every
        // Antigravity account of the route is locked or ineligible
        // (classified afterwards).
        if let Ok(plan) = s.pool.plan(cfg, &route.model, sess.as_ref()) {
            for tier in &plan.tiers {
                if let PlannedTierKind::Subscription {
                    provider,
                    candidates,
                } = &tier.kind
                {
                    if *provider != AG {
                        continue;
                    }
                    for c in candidates {
                        // A sticky account inside a short lock: a grant cannot
                        // wait, so it is not handed out.
                        if c.wait_ms.is_some_and(|w| w > 0) {
                            continue;
                        }
                        if status_blocked(&s.db, &c.account_id) {
                            continue;
                        }
                        if let Some(a) = is_antigravity(cfg, &c.account_id) {
                            push(a);
                        }
                    }
                }
            }
        }
        return out;
    }

    let now = s.pool.now();
    // (account, health rank * 4 + routing band, lacks a served family,
    // remaining quota %, config order)
    let mut scored: Vec<(AccountConfig, u8, bool, f64, usize)> = Vec::new();
    for (order, a) in scope_accounts(cfg, None).into_iter().enumerate() {
        if excluded.contains(&a.id) || status_blocked(&s.db, &a.id) {
            continue;
        }
        // A resting account takes no traffic: it is never leased, and a
        // session bound to it unbinds below.
        let priority = s.pool.priorities().get(&a.id);
        if priority.is_rest() {
            continue;
        }
        // Broken (health enforced): never leased, as with a hard lock.
        if s.pool.health().excluded(&a.id).is_some() {
            continue;
        }
        if s.pool.locks().get(&account_key(&a.id), now).is_some() {
            continue;
        }
        let v = verdict(&s.pool, cfg, &a.id, model, now);
        if !v.eligible {
            continue;
        }
        // Healthy first, then unverified, then suspect; bands inside each.
        let rank = s.pool.health().rank(&a.id).min(2) * 4 + priority.band();
        scored.push((a, rank, v.lacks_family, v.remaining_pct, order));
    }
    scored.sort_by(|(a, ba, la, ra, oa), (b, bb, lb, rb, ob)| {
        ba.cmp(bb)
            .then(la.cmp(lb))
            .then(rb.partial_cmp(ra).unwrap_or(std::cmp::Ordering::Equal))
            .then(a.priority.cmp(&b.priority))
            .then(oa.cmp(ob))
    });
    if let Some(sess) = session {
        let aff = affinity_model(cfg, model);
        let ttl = Duration::seconds(cfg.affinity.session_ttl_secs as i64);
        if let Some(target) = s.pool.affinity().get(&aff, sess, now, ttl) {
            match scored
                .iter()
                .position(|(a, ..)| account_key(&a.id) == target)
            {
                Some(pos) => {
                    let lead = scored.remove(pos);
                    scored.insert(0, lead);
                }
                None => s.pool.affinity().unbind(&aff, sess),
            }
        }
    }
    for (a, ..) in scored {
        push(a);
    }
    out
}

/// Non-secret fields of the account home's `acp_token.json`.
struct TokenFileMeta {
    token_uri: Option<String>,
    scopes: Option<Vec<String>>,
}

fn token_file_meta(s: &GrantState, account_id: &str) -> TokenFileMeta {
    let path = account_home(s.harness.data_dir(), AG, account_id).join(ANTIGRAVITY_TOKEN_FILE);
    let v: Value = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    let str_field = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let scopes = match v.get("scopes") {
        Some(Value::Array(a)) => Some(
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>(),
        ),
        Some(Value::String(s)) => Some(s.split_whitespace().map(str::to_string).collect()),
        _ => None,
    }
    .filter(|v| !v.is_empty());
    TokenFileMeta {
        token_uri: str_field("token_uri"),
        scopes,
    }
}

/// Why an account's Cloud Code project could not be resolved for a grant.
/// Each carries the plain-English reason the account shows.
enum ProjectRefusal {
    /// Google has no project for the account.
    NeedsSignin(String),
    /// Google wants the account verified first.
    ValidationRequired(String),
    /// Unknown for now (network, server, onboarding still running, Cloud Code
    /// calls turned off, or a recent failure being waited out).
    Unresolved(String),
}

/// The account's Cloud Code project: the stored one (token file, else the
/// account meta, copied into the token file), else, while Cloud Code calls
/// are allowed and no recent failure is being waited out, one discovered
/// with the account's fresh token (single-flight per account, on its own
/// task so a disconnect never loses it, persisted in both places), waited
/// on for at most [`GRANT_PROJECT_DEADLINE`].
async fn grant_project(
    s: &GrantState,
    account_id: &str,
    cred: &OAuthCredential,
) -> Result<String, ProjectRefusal> {
    let home = account_home(s.harness.data_dir(), AG, account_id);
    if let Some(p) = sync_stored_project(&s.db, &home, account_id).await {
        s.project_retry.lock().clear(account_id);
        return Ok(p);
    }
    let unresolved =
        |l: &ProjectLookup| ProjectRefusal::Unresolved(l.problem().unwrap_or_default());
    if !antigravity_cloud_code_enabled(&s.config) {
        return Err(unresolved(&ProjectLookup::Disabled));
    }
    let fingerprint = grant_fingerprint(cred);
    if s.project_retry
        .lock()
        .waiting(account_id, fingerprint, s.pool.now())
    {
        return Err(unresolved(&ProjectLookup::Failed(
            "a recent attempt failed".into(),
        )));
    }
    let lookup = ProjectDiscovery::new(
        s.http.clone(),
        s.config.clone(),
        Some(s.db.clone()),
        s.harness.data_dir(),
        GRANT_PROJECT_DEADLINE,
    )
    .ensure(account_id, cred.access_token.expose())
    .await;
    if !matches!(lookup, ProjectLookup::Found(_)) {
        tracing::warn!(account = %account_id, detail = %lookup.detail(), "Antigravity grant: no Cloud Code project");
    }
    let problem = lookup.problem().unwrap_or_default();
    match lookup {
        ProjectLookup::Found(p) => Ok(p),
        ProjectLookup::Missing(_) => Err(ProjectRefusal::NeedsSignin(problem)),
        ProjectLookup::ValidationRequired => Err(ProjectRefusal::ValidationRequired(problem)),
        ProjectLookup::Disabled => Err(ProjectRefusal::Unresolved(problem)),
        ProjectLookup::Unauthorized | ProjectLookup::Pending(_) | ProjectLookup::Failed(_) => {
            s.project_retry
                .lock()
                .start(account_id, fingerprint, s.pool.now());
            Err(ProjectRefusal::Unresolved(problem))
        }
    }
}

/// Seconds until `t` for `Retry-After` (at least 1).
fn retry_after_secs(t: DateTime<Utc>, now: DateTime<Utc>) -> i64 {
    let ms = (t - now).num_milliseconds().max(0);
    ((ms + 999) / 1000).max(1)
}

fn lock_needs_signin(s: &GrantState, account_id: &str, model: Option<&str>, reason: &str) {
    lock_reporting(
        s,
        GrantLock {
            account_id,
            model,
            kind: LockKind::Hard,
            retry_after: None,
            until: None,
            reason,
            sign_in: true,
        },
    );
}

fn lock_transient(s: &GrantState, account_id: &str, model: Option<&str>, reason: &str) {
    lock_reporting(
        s,
        GrantLock {
            account_id,
            model,
            kind: LockKind::Transient,
            retry_after: Some(Duration::seconds(TOKEN_UNAVAILABLE_LOCK_SECS)),
            until: None,
            reason,
            sign_in: false,
        },
    );
}

/// A lock on an Antigravity account's own key (see [`lock_reporting`]).
struct GrantLock<'a> {
    account_id: &'a str,
    /// The model the grant or its feedback named, if any.
    model: Option<&'a str>,
    kind: LockKind,
    retry_after: Option<Duration>,
    until: Option<DateTime<Utc>>,
    reason: &'a str,
    /// The account needs sign-in (paused, not at a limit).
    sign_in: bool,
}

/// Serialises [`lock_reporting`]'s read, lock and re-read, so concurrent
/// grant requests or feedback on one account report its lock once.
static LOCK_EVENTS: Mutex<()> = parking_lot::const_mutex(());

/// Lock the account as [`ModelPoolRouter::observe_rejection`] does and
/// record a `quota_lock` activity event when the lock is news: a hard lock
/// not already in place for about as long (see [`is_duplicate_hard_lock`];
/// whoever installed that one reported it), or a run of transient failures
/// just reaching [`TRANSIENT_ESCALATION_THRESHOLD`]. Its detail carries the
/// same `why` as the proxy's and the harness router's: `limit`,
/// `repeated_failures` or `sign_in`.
fn lock_reporting(s: &GrantState, l: GrantLock<'_>) {
    let key = account_key(l.account_id);
    let news = {
        let _serial = LOCK_EVENTS.lock();
        let now = s.pool.now();
        let locks = s.pool.locks();
        let prior = locks.get(&key, now);
        let streak_before = locks.transient_streak(&key);
        s.pool
            .observe_rejection(&key, l.kind, l.retry_after, l.until, l.reason);
        match l.kind {
            LockKind::Hard => locks
                .get(&key, now)
                .filter(|a| a.kind == LockKind::Hard)
                .filter(|a| {
                    prior.as_ref().is_none_or(|p| {
                        p.kind != LockKind::Hard || !is_duplicate_hard_lock(p.until, a.until)
                    })
                })
                .map(|a| Some(a.until)),
            LockKind::Transient => (streak_before < TRANSIENT_ESCALATION_THRESHOLD
                && locks.transient_streak(&key) >= TRANSIENT_ESCALATION_THRESHOLD)
                .then_some(None),
        }
    };
    let Some(until) = news else {
        return;
    };
    let now = s.pool.now();
    let cfg = s.config.current();
    let label = cfg
        .account(l.account_id)
        .map(|a| a.label.trim().to_string())
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| l.account_id.to_string());
    let model = l.model.unwrap_or("all models");
    let (summary, why) = match l.kind {
        LockKind::Transient => (
            summary_repeated_failures(&label, model),
            "repeated_failures",
        ),
        LockKind::Hard if l.sign_in => (summary_signin_lock(&label, model, until, now), "sign_in"),
        LockKind::Hard => (summary_quota_lock(&label, model, until, now), "limit"),
    };
    let mut ev = NewActivityEvent::new(
        ActivityEventKind::QuotaLock,
        ActivitySeverity::Warn,
        summary,
    )
    .at(now)
    .account(l.account_id)
    .detail(json!({ "why": why, "until": until }));
    if let Some(m) = l.model {
        ev = ev.model(m);
    }
    if let Some(a) = cfg.account(l.account_id) {
        ev = ev.provider(a.provider.as_str());
    }
    pill_router_core::events::record(&s.db, ev);
}

/// Count one `invalid_argument` report on an (account, model) pair and,
/// when it completes the pair, cool the pair down with [`pause_model`]:
/// returns the cooldown installed, if any. Quota is left as it is.
///
/// The tracker is released before the pause is installed: the count marks
/// the pair cooling under the tracker, so a report racing the fire is
/// dropped, and a clear racing it keeps the new cooldown (see
/// [`InvalidArgumentTracker::lock_cleared`]). Lock order: tracker, then
/// lock table, and never both at once (see [`InvalidArgumentLockObserver`]).
/// The caller reports the pause with [`report_model_paused`] once this has
/// returned.
fn count_invalid_argument(
    tracker: &Mutex<InvalidArgumentTracker>,
    pool: &ModelPoolRouter,
    account_id: &str,
    model: &str,
    session: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> Option<Duration> {
    let d = tracker.lock().record(account_id, model, session, now)?;
    pause_model(pool, account_id, model, now + d, reason);
    Some(d)
}

/// Record the `quota_lock` activity event (`repeated_failures`) of a pair
/// [`count_invalid_argument`] just paused until `until`: once per cooldown,
/// as the tracker fires once per cooldown.
fn report_model_paused(s: &GrantState, account_id: &str, model: &str, until: DateTime<Utc>) {
    let now = s.pool.now();
    let cfg = s.config.current();
    let label = cfg
        .account(account_id)
        .map(|a| a.label.trim().to_string())
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| account_id.to_string());
    let mut ev = NewActivityEvent::new(
        ActivityEventKind::QuotaLock,
        ActivitySeverity::Warn,
        summary_model_paused(&label, model, until, now),
    )
    .at(now)
    .account(account_id)
    .model(model)
    .detail(json!({ "why": "repeated_failures", "until": until }));
    if let Some(a) = cfg.account(account_id) {
        ev = ev.provider(a.provider.as_str());
    }
    pill_router_core::events::record(&s.db, ev);
}

/// The transient lock behind [`count_invalid_argument`]: on the (account,
/// model) pair only, ending at `until` on its own.
fn pause_model(
    pool: &ModelPoolRouter,
    account_id: &str,
    model: &str,
    until: DateTime<Utc>,
    reason: &str,
) {
    pool.observe_rejection(
        &account_model_key(account_id, model),
        LockKind::Transient,
        None,
        Some(until),
        reason,
    );
}

/// The first 8 bytes of a digest, in hex (a fingerprint, never the token).
fn hex_prefix(d: &[u8; 32]) -> String {
    d[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// `POST /v1/grants/antigravity`.
async fn grant(
    State(s): State<GrantState>,
    caller: Option<Extension<CallerIdentity>>,
    body: Bytes,
) -> Response {
    if let Some(msg) = crate::guard::subscription_refusal(&s.auth) {
        return json_error(StatusCode::FORBIDDEN, "permission_error", &msg);
    }
    let caller = match caller_of(caller) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let req: GrantRequest = match parse_object(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let node = req
        .node
        .as_ref()
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string);
    let (model, session) = match (bounded("model", req.model), bounded("session", req.session)) {
        (Ok(m), Ok(s)) => (m, s),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    let mut excluded: HashSet<String> = HashSet::new();
    for a in req.exclude_accounts.unwrap_or_default() {
        match bounded("exclude_accounts", Some(a)) {
            Ok(Some(a)) => {
                excluded.insert(a);
            }
            Ok(None) => {}
            Err(r) => return r,
        }
    }
    if let Err(r) = admit_allowlist(&caller, model.as_deref()) {
        return r;
    }
    let cfg = catalog_view(&s.pool, s.config.current(), model.as_deref());
    if let Err(r) = admit_caller(&cfg, &caller, model.as_deref()) {
        return r;
    }
    let min_validity = req.min_validity_secs.map_or(MIN_GRANT_VALIDITY_SECS, |v| {
        i64::try_from(v)
            .unwrap_or(i64::MAX)
            .clamp(MIN_GRANT_VALIDITY_SECS, MAX_GRANT_VALIDITY_SECS)
    });
    let skew = GRANT_REFRESH_SKEW_SECS.max(min_validity + RENEW_HEADROOM_SECS);

    let tried = candidates(&s, &cfg, model.as_deref(), session.as_deref(), &excluded);
    // Some account was skipped only because its Cloud Code project is unknown.
    let mut no_project = false;
    for acct in &tried {
        let key = account_key(&acct.id);
        let cred = match s.harness.antigravity_token_with_skew(&acct.id, skew).await {
            Ok(Some(c)) => c,
            Ok(None) => continue,
            Err(AcpError::NeedsSignin { .. }) => {
                tracing::warn!(account = %acct.id, "Antigravity grant: account needs sign-in");
                lock_needs_signin(&s, &acct.id, model.as_deref(), REASON_NEEDS_SIGNIN);
                continue;
            }
            Err(e) => {
                tracing::warn!(account = %acct.id, error = %e, "Antigravity grant: token unavailable");
                continue;
            }
        };
        if cred.access_token.expose().is_empty() {
            continue;
        }
        // No known expiry: renew once so the grant carries a real one.
        let cred = if cred.expires_at.is_none() {
            let current = cred.access_token.expose().to_string();
            match s
                .harness
                .antigravity_token_rejected(&acct.id, &current)
                .await
            {
                Ok(Some(c)) => c,
                Ok(None) => continue,
                Err(AcpError::NeedsSignin { .. }) => {
                    lock_needs_signin(&s, &acct.id, model.as_deref(), REASON_NEEDS_SIGNIN);
                    continue;
                }
                Err(e) => {
                    tracing::warn!(account = %acct.id, error = %e, "Antigravity grant: token unavailable");
                    continue;
                }
            }
        } else {
            cred
        };
        let access = cred.access_token.expose();
        let now = s.pool.now();
        let fresh_until = now + Duration::seconds(min_validity);
        let expires_at = match cred.expires_at {
            Some(t) if !access.is_empty() && t > fresh_until => t,
            _ if cred.expires_at.is_none() || cred.refresh_token.is_none() => {
                // Nothing the router can renew (no refresh token, no expiry,
                // no known client): skip it for this grant only, without a
                // router-wide lock that would also stop the account's harness.
                tracing::warn!(account = %acct.id, "Antigravity grant: token cannot be renewed here; trying the next account");
                continue;
            }
            _ => {
                // Renewal failed softly (network, token endpoint): never hand
                // out a token about to expire.
                tracing::warn!(account = %acct.id, "Antigravity grant: no fresh access token; trying the next account");
                lock_transient(&s, &acct.id, model.as_deref(), REASON_TOKEN_UNAVAILABLE);
                continue;
            }
        };
        // Callers cannot run Antigravity without the account's Cloud Code
        // project: a grant never goes out without one.
        let project_id = match grant_project(&s, &acct.id, &cred).await {
            Ok(p) => p,
            Err(ProjectRefusal::NeedsSignin(why)) => {
                // Lifted by a poll that finds the project, or a sign-in.
                lock_needs_signin(&s, &acct.id, model.as_deref(), REASON_NO_PROJECT);
                let _ = set_account_status_noting_signin(
                    &s.db,
                    &acct.id,
                    "needs_signin",
                    Some(&why),
                    s.pool.now(),
                );
                no_project = true;
                continue;
            }
            Err(ProjectRefusal::ValidationRequired(why)) => {
                // As a poll flags it: the account is out until it is verified.
                let now = s.pool.now();
                s.pool.quotas().update(&acct.id, AG, now, |q| {
                    q.validation_required = true;
                    q.updated_at = now;
                });
                let _ = set_account_status_noting_signin(
                    &s.db,
                    &acct.id,
                    "validation_required",
                    Some(&why),
                    now,
                );
                no_project = true;
                continue;
            }
            Err(ProjectRefusal::Unresolved(why)) => {
                tracing::warn!(account = %acct.id, %why, "Antigravity grant: Cloud Code project unknown; trying the next account");
                no_project = true;
                continue;
            }
        };

        if let Some(sess) = session.as_deref() {
            let aff = affinity_model(&cfg, model.as_deref());
            s.pool.bind(&aff, &session_key(sess), &key);
        }
        s.leases.lock().record(
            access,
            LeaseRecord {
                account_id: acct.id.clone(),
                api_key_id: caller.api_key_id.clone(),
                expires_at,
                credential: CredentialStamp::of(&cred),
            },
            now,
        );
        {
            let mut e = NewLedgerEntry::new(now, LedgerKind::Lease, SOURCE_GRANT, &acct.id);
            e.lease_id = Some(lease_id(access));
            e.model = model.clone();
            e.session = session.as_deref().map(session_digest);
            e.node = node.clone();
            e.expires_at = Some(expires_at);
            e.api_key_id = caller.api_key_id.clone();
            // The row also proves the lease after a restart; the grant goes
            // out without it all the same.
            if let Err(err) = s.db.insert_ledger_entry(&e) {
                tracing::warn!(
                    account = %acct.id,
                    api_key_id = caller.api_key_id.as_deref().unwrap_or("-"),
                    error = %err,
                    "Antigravity grant: lease not stored; this caller's reports on it, except `usage`, will be refused after a restart"
                );
            }
        }
        let meta = token_file_meta(&s, &acct.id);
        let mut out = Map::new();
        out.insert("account_id".into(), json!(acct.id));
        let label = if acct.label.trim().is_empty() {
            acct.id.clone()
        } else {
            acct.label.clone()
        };
        out.insert("account_label".into(), json!(label));
        let plan_tier = Some(acct.plan_tier.trim().to_string())
            .filter(|p| !p.is_empty())
            .or_else(|| cred.plan_tier.clone().filter(|p| !p.trim().is_empty()));
        if let Some(p) = plan_tier {
            out.insert("plan_tier".into(), json!(p));
        }
        out.insert("access_token".into(), json!(access));
        out.insert("token_type".into(), json!("Bearer"));
        out.insert(
            "expires_at".into(),
            json!(expires_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        );
        out.insert("expires_at_ms".into(), json!(expires_at.timestamp_millis()));
        out.insert(
            "token_uri".into(),
            json!(meta.token_uri.as_deref().unwrap_or(DEFAULT_TOKEN_URI)),
        );
        if let Some(scopes) = cred
            .scopes
            .clone()
            .filter(|v| !v.is_empty())
            .or(meta.scopes)
        {
            out.insert("scopes".into(), json!(scopes));
        }
        out.insert("project_id".into(), json!(project_id));
        tracing::info!(account = %acct.id, "granted an Antigravity access token");
        return no_store((StatusCode::OK, axum::Json(Value::Object(out))).into_response());
    }

    // Nothing granted: rate limited (429) or no usable account (503).
    let now = s.pool.now();
    let scope: Vec<AccountConfig> = scope_accounts(&cfg, model.as_deref())
        .into_iter()
        .filter(|a| !excluded.contains(&a.id))
        .collect();
    let verdict_model = antigravity_route(&cfg, model.as_deref())
        .map(|r| r.model.clone())
        .or(model.clone());
    let mut limited = false;
    let mut soonest: Option<DateTime<Utc>> = None;
    // The soonest end of a cooldown on the requested model (repeated
    // `invalid_argument` feedback) of an account nothing else holds back:
    // not a rate limit, but worth a retry hint.
    let mut cooling: Option<DateTime<Utc>> = None;
    // Every account in scope provably lacks the family the request needs.
    let family_gap = !scope.is_empty()
        && scope
            .iter()
            .all(|a| verdict(&s.pool, &cfg, &a.id, verdict_model.as_deref(), now).lacks_family);
    for a in &scope {
        // A resting account is out by choice, not rate limited.
        if signin_blocked(&s, &a.id) || s.pool.priorities().get(&a.id).is_rest() {
            continue;
        }
        let cooldown = verdict_model.as_deref().and_then(|m| {
            s.pool
                .locks()
                .get(&account_model_key(&a.id, m), now)
                .filter(|l| l.reason.starts_with(REASON_INVALID_ARGUMENT))
                .map(|l| l.until)
        });
        let mut account_limited = false;
        let mut until = None;
        if let Some(lock) = s.pool.locks().get(&account_key(&a.id), now) {
            if broker_non_rate_limit(&lock.reason) {
                continue;
            }
            account_limited = true;
            until = Some(lock.until);
        } else {
            let v = verdict(&s.pool, &cfg, &a.id, verdict_model.as_deref(), now);
            if v.exhausted {
                account_limited = true;
                until = v.available_at;
            } else if !v.eligible {
                // Not on its plan, or not for this family: the account can't
                // serve the model even once its cooldown ends, so it gives
                // no hint.
                continue;
            }
        }
        if account_limited {
            // The account is free for this model only once both its own
            // limit and the cooldown have ended: a cooldown never undercuts
            // the account's own lock.
            limited = true;
            until = until.map(|t| cooldown.map_or(t, |c| t.max(c)));
        } else if let Some(c) = cooldown {
            cooling = Some(cooling.map_or(c, |x| x.min(c)));
        }
        if let Some(t) = until {
            soonest = Some(soonest.map_or(t, |x| x.min(t)));
        }
    }
    if limited {
        // A cooldown on an account nothing else holds back that ends sooner
        // is the better hint.
        soonest = soonest.into_iter().chain(cooling).min();
        let mut r = json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "every eligible Antigravity account is rate limited or out of quota",
        );
        if let Some(t) = soonest
            && let Ok(v) = HeaderValue::from_str(&retry_after_secs(t, now).to_string())
        {
            r.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return r;
    }
    if let Some(t) = cooling {
        let mut r = json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_eligible_account",
            "every eligible Antigravity account is paused for this model after repeated rejections",
        );
        tag_router_503(&mut r, Router503::NoCapacity);
        if let Ok(v) = HeaderValue::from_str(&retry_after_secs(t, now).to_string()) {
            r.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return r;
    }
    let msg = if scope.is_empty() {
        "no enabled Antigravity account is configured for this request"
    } else if family_gap {
        "no Antigravity account in scope is eligible for this model family"
    } else if no_project {
        "no Antigravity account could provide a fresh access token with a known project"
    } else {
        "no Antigravity account could provide a fresh access token"
    };
    let mut r = json_error(StatusCode::SERVICE_UNAVAILABLE, "no_eligible_account", msg);
    tag_router_503(&mut r, Router503::NoCapacity);
    r
}

/// Renew after the provider rejected `rejected`: `Ok` when the account now
/// holds a different token fresh for at least the minimum grant validity,
/// else the lock the account deserves.
async fn renew_after_rejection(
    s: &GrantState,
    account_id: &str,
    rejected: &str,
) -> Result<(), LockKind> {
    match s
        .harness
        .antigravity_token_rejected(account_id, rejected)
        .await
    {
        Ok(Some(c)) => {
            let fresh_until = s.pool.now() + Duration::seconds(MIN_GRANT_VALIDITY_SECS);
            let access = c.access_token.expose();
            let fresh = access != rejected
                && !access.is_empty()
                && c.expires_at.is_some_and(|t| t > fresh_until);
            if fresh {
                Ok(())
            } else {
                Err(LockKind::Transient)
            }
        }
        Ok(None) => Err(LockKind::Transient),
        Err(AcpError::NeedsSignin { .. }) => Err(LockKind::Hard),
        Err(e) => {
            tracing::warn!(account = %account_id, error = %e, "Antigravity grant: renewal after rejection failed");
            Err(LockKind::Transient)
        }
    }
}

/// For quota feedback that names no model: a configured Antigravity route
/// model standing for the one family the routes draw from on `account_id`.
/// `None` when they draw from several (the spent one is unknown, and marking
/// a healthy family could pin it until a far reset: the hard lock covers the
/// account instead) or from none the account reports.
fn sole_served_family_model(
    s: &GrantState,
    cfg: &RouterConfig,
    account_id: &str,
) -> Option<String> {
    let q = s.pool.quotas().get(account_id)?;
    sole_family_model(&q, &served_models(cfg, account_id))
}

/// The model of `served` standing for the one family they draw from on `q`
/// (see [`sole_served_family_model`]). A family the plan excludes
/// ([`PLAN_NOT_INCLUDED`]) is skipped: a request never drained it.
fn sole_family_model(q: &AccountQuota, served: &[&str]) -> Option<String> {
    let mut pick: Option<(&str, Vec<Option<String>>)> = None;
    for &m in served {
        let keys = q.buckets_for(m);
        let excluded = keys.iter().any(|k| {
            q.buckets
                .iter()
                .any(|b| &b.key == k && is_plan_not_included(b))
        });
        if keys.is_empty() || excluded {
            continue;
        }
        let mut scopes: Vec<Option<String>> = keys.into_iter().map(|k| k.scope).collect();
        scopes.sort();
        scopes.dedup();
        match &pick {
            None => pick = Some((m, scopes)),
            Some((_, seen)) if *seen == scopes => {}
            Some(_) => return None,
        }
    }
    pick.map(|(m, _)| m.to_string())
}

/// The feedback route's path.
pub const FEEDBACK_PATH: &str = "/v1/grants/antigravity/feedback";

/// `POST /v1/grants/antigravity/feedback`: [`feedback_answer`], with every
/// 4xx answer logged ([`log_feedback_rejection`]) and marked
/// [`FeedbackLogged`] so [`feedback_edge_log`] leaves it alone. A body that
/// could not be read (413 over [`GRANT_BODY_LIMIT`], or 400 for a broken or
/// aborted body, logged with `error_type="-"`) is answered as the extractor
/// would, logged here so the line names the caller's key.
async fn feedback(
    State(s): State<GrantState>,
    caller: Option<Extension<CallerIdentity>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let api_key_id = caller.as_ref().and_then(|c| c.0.api_key_id.clone());
    let body = match body {
        Ok(b) => b,
        Err(rejection) => {
            let mut r = rejection.into_response();
            if r.status().is_client_error() {
                emit_unread(&s.feedback_log, s.pool.now(), &r, api_key_id.as_deref());
                r.extensions_mut().insert(FeedbackLogged);
            }
            return r;
        }
    };
    let mut r = feedback_answer(s.clone(), caller, body.clone()).await;
    if r.status().is_client_error() {
        log_feedback_rejection(&s, api_key_id.as_deref(), &body, &r);
        r.extensions_mut().insert(FeedbackLogged);
    }
    r
}

/// Marks a feedback answer whose rejection [`feedback`] already logged.
#[derive(Debug, Clone, Copy)]
struct FeedbackLogged;

/// Free text as the feedback log keeps it: `token` (the request's own
/// `access_token`, of any shape) replaced first, as defence in depth, then
/// [`sanitize_text`] (credential-shaped values, Google tokens, emails,
/// project ids), cut to `max` characters.
fn log_text(t: &str, token: Option<&str>, max: usize) -> Option<String> {
    let t = match token.filter(|k| k.len() >= 3) {
        Some(k) => t.replace(k, REDACTED),
        None => t.to_string(),
    };
    sanitize_text(&t, max)
}

/// The fields of one `feedback rejected` line; `None` is logged as `-`.
struct RejectedLine<'a> {
    status: u16,
    error_type: Option<&'a str>,
    /// The scrubbed account named by the request.
    account: Option<String>,
    api_key_id: Option<&'a str>,
    outcome: Option<String>,
    usage_present: Option<bool>,
    report_id_present: Option<bool>,
    /// `report_id`'s length in characters, or `non_string`.
    report_id_len: Option<String>,
    /// The answer's error message, scrubbed.
    error: Option<String>,
}

/// Log `l` at `info`, at most once per (API key, account, status) per
/// [`FEEDBACK_LOG_WINDOW_SECS`]. Caller-influenced text (account, outcome,
/// error, error type) is logged as quoted, escaped strings.
fn emit_rejected(log: &Mutex<FeedbackLog>, now: DateTime<Utc>, l: RejectedLine<'_>) {
    let account = l
        .account
        .clone()
        .map_or(LogAccount::Unknown, LogAccount::Named);
    let key = (
        l.api_key_id.map(str::to_string),
        account,
        LogLine::Rejected(l.status),
    );
    let Some(((_, counted, _), suppressed)) = admit_feedback_line(log, key, now) else {
        return;
    };
    let flag = |b: Option<bool>| match b {
        Some(true) => "true",
        Some(false) => "false",
        None => "-",
    };
    tracing::info!(
        status = l.status,
        error_type = l.error_type.unwrap_or("-"),
        account = l.account.as_deref().unwrap_or("-"),
        api_key_id = l.api_key_id.unwrap_or("-"),
        outcome = l.outcome.as_deref().unwrap_or("-"),
        usage_present = %flag(l.usage_present),
        report_id_present = %flag(l.report_id_present),
        report_id_len = %l.report_id_len.as_deref().unwrap_or("-"),
        error = l.error.as_deref().unwrap_or("-"),
        overflow = counted == LogAccount::Overflow,
        suppressed,
        "feedback rejected"
    );
}

/// Log a feedback 4xx answer of the handler ([`emit_rejected`]). The
/// request is read leniently for context; no token and no raw body is
/// logged, and free text goes through [`log_text`].
fn log_feedback_rejection(s: &GrantState, api_key_id: Option<&str>, body: &[u8], r: &Response) {
    let req: Option<Map<String, Value>> =
        serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|v| match v {
                Value::Object(o) => Some(o),
                _ => None,
            });
    let read = req.is_some();
    let field = |k: &str| req.as_ref().and_then(|o| o.get(k)).filter(|v| !v.is_null());
    let text = |k: &str| {
        field(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
    };
    let token = text("access_token");
    let rejection = r.extensions().get::<Rejection>();
    emit_rejected(
        &s.feedback_log,
        s.pool.now(),
        RejectedLine {
            status: r.status().as_u16(),
            error_type: rejection.map(|e| e.kind.as_str()),
            account: text("account_id").and_then(|a| log_text(a, token, LEDGER_FIELD_MAX)),
            api_key_id,
            outcome: text("outcome").and_then(|o| log_text(o, token, LEDGER_FIELD_MAX)),
            usage_present: read.then(|| field("usage").is_some()),
            report_id_present: read.then(|| field("report_id").is_some()),
            report_id_len: field("report_id").map(|v| match v {
                Value::String(id) => id.chars().count().to_string(),
                _ => "non_string".to_string(),
            }),
            error: rejection.and_then(|e| log_text(&e.message, token, LEDGER_TEXT_MAX)),
        },
    );
}

/// What [`feedback_edge_log`] needs.
#[derive(Clone)]
pub struct FeedbackEdge {
    pub log: Arc<Mutex<FeedbackLog>>,
    pub pool: Arc<ModelPoolRouter>,
}

/// Layer on the data plane, outside `api_gate` and the body limits: a 4xx
/// answer to `POST` [`FEEDBACK_PATH`] that the handler did not produce or
/// mark (a refused key, a key over its rate limit or monthly cap) gets the
/// same rate-limited `feedback rejected` line ([`emit_unread`]). The body is
/// never read. An unreadable body (413) is logged by [`feedback`] itself,
/// with the caller's key.
pub async fn feedback_edge_log(
    State(e): State<FeedbackEdge>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let ours = req.method() == axum::http::Method::POST && req.uri().path() == FEEDBACK_PATH;
    let r = next.run(req).await;
    if ours && r.status().is_client_error() && r.extensions().get::<FeedbackLogged>().is_none() {
        let key = r.extensions().get::<RejectedKey>().map(|k| k.0.as_str());
        emit_unread(&e.log, e.pool.now(), &r, key);
    }
    r
}

/// [`emit_rejected`] for a 4xx answer given without reading the request
/// body: its error type and message come from the [`Rejection`] it carries
/// (else [`edge_error_type`] and `-`), and every request field is `-`.
fn emit_unread(
    log: &Mutex<FeedbackLog>,
    now: DateTime<Utc>,
    r: &Response,
    api_key_id: Option<&str>,
) {
    let rejection = r.extensions().get::<Rejection>();
    let status = r.status();
    emit_rejected(
        log,
        now,
        RejectedLine {
            status: status.as_u16(),
            error_type: Some(
                rejection.map_or_else(|| edge_error_type(status), |x| x.kind.as_str()),
            ),
            account: None,
            api_key_id,
            outcome: None,
            usage_present: None,
            report_id_present: None,
            report_id_len: None,
            error: rejection.and_then(|x| log_text(&x.message, None, LEDGER_TEXT_MAX)),
        },
    );
}

/// The error type of a 4xx no [`Rejection`] names (axum's own answers).
fn edge_error_type(status: StatusCode) -> &'static str {
    match status {
        StatusCode::PAYLOAD_TOO_LARGE => "request_too_large",
        StatusCode::UNAUTHORIZED => "authentication_error",
        StatusCode::TOO_MANY_REQUESTS => "rate_limit_error",
        StatusCode::UNSUPPORTED_MEDIA_TYPE => "unsupported_media_type",
        _ => "-",
    }
}

/// The API key a gate answer refused (for the feedback rejection log).
#[derive(Debug, Clone)]
pub(crate) struct RejectedKey(pub String);

/// The feedback answer of [`feedback`].
async fn feedback_answer(
    s: GrantState,
    caller: Option<Extension<CallerIdentity>>,
    body: Bytes,
) -> Response {
    if let Some(msg) = crate::guard::subscription_refusal(&s.auth) {
        return json_error(StatusCode::FORBIDDEN, "permission_error", &msg);
    }
    let caller = match caller_of(caller) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let req: FeedbackRequest = match parse_object(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let study = study_fields(&req, s.pool.now());
    let retry_after_secs = req.retry_after_secs;
    let (account_id, model, session) = match (
        bounded("account_id", req.account_id),
        bounded("model", req.model),
        bounded("session", req.session),
    ) {
        (Ok(a), Ok(m), Ok(s)) => (a, m, s),
        (Err(r), _, _) | (_, Err(r), _) | (_, _, Err(r)) => return r,
    };
    let Some(account_id) = account_id else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`account_id` is required",
        );
    };
    // A body with `usage` (any value but null) and no outcome is a
    // record-only usage report, even when none of its counts is valid.
    let sent_usage = req.usage.as_ref().is_some_and(|u| !u.is_null());
    let outcome = non_empty(req.outcome)
        .or_else(|| sent_usage.then(|| OUTCOME_USAGE.to_string()))
        .unwrap_or_default();
    if !matches!(
        outcome.as_str(),
        "rate_limited"
            | "quota_exhausted"
            | "unauthorized"
            | "validation_required"
            | "invalid_argument"
            | "ok"
            | OUTCOME_USAGE
    ) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`outcome` must be one of `rate_limited`, `quota_exhausted`, `unauthorized`, `validation_required`, `invalid_argument`, `ok`, `usage`",
        );
    }
    let record_only = outcome == OUTCOME_USAGE;
    if let Err(r) = admit_allowlist(&caller, model.as_deref()) {
        return r;
    }
    let cfg = catalog_view(&s.pool, s.config.current(), model.as_deref());
    if let Err(r) = admit_caller(&cfg, &caller, model.as_deref()) {
        return r;
    }
    // Feedback naming a leased token must come from a lessee of it, for its
    // account, and only such feedback may change anything.
    let access_token = non_empty(req.access_token);
    let now = s.pool.now();
    let key_id = caller.api_key_id.as_deref();
    let known = access_token.as_deref().map_or(LeaseMatch::Unknown, |t| {
        s.leases.lock().lookup(t, &account_id, key_id, now)
    });
    let mut proven = matches!(known, LeaseMatch::Held(_));
    let others_only = matches!(known, LeaseMatch::Others(_));
    // The in-memory ledger starts empty and is bounded: the stored one also
    // knows the leases from before a restart and the evicted ones. A `usage`
    // report on a token unknown here (pruned after expiry, or a restart)
    // needs no proof: it changes nothing, so it is kept under the account
    // and the reporting key.
    if !proven
        && (others_only || !record_only)
        && let Some(token) = access_token.as_deref()
    {
        proven = match lease_on_record(&s, &account_id, token, key_id, now) {
            Ok(found) => found,
            Err(e) => {
                // The account is only what the caller sent: scrubbed.
                let account = log_text(&account_id, Some(token), LEDGER_FIELD_MAX);
                let key = (
                    caller.api_key_id.clone(),
                    account
                        .clone()
                        .map_or(LogAccount::Unknown, LogAccount::Named),
                    LogLine::LeaseLookup,
                );
                if let Some((_, suppressed)) = admit_feedback_line(&s.feedback_log, key, now) {
                    tracing::warn!(
                        account = account.as_deref().unwrap_or("-"),
                        api_key_id = key_id.unwrap_or("-"),
                        error = %e,
                        suppressed,
                        "feedback: could not read the lease ledger"
                    );
                }
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "api_error",
                    "lease lookup failed",
                );
            }
        };
    }
    if !proven && others_only {
        return json_error(
            StatusCode::FORBIDDEN,
            "permission_error",
            "this access token was not leased to this caller for this account",
        );
    }
    if !proven && !record_only {
        return json_error(
            StatusCode::FORBIDDEN,
            "permission_error",
            "this outcome needs the `access_token` of a lease of this account to this caller",
        );
    }
    if is_antigravity(&cfg, &account_id).is_none() {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "unknown Antigravity account",
        );
    }
    // A token leased from another Google account than the one this id now
    // holds (removed and re-added, or signed in again, as someone else)
    // says nothing about the account now: only record-only `usage` lands.
    // Even `ok` does not, as it would lift the new sign-in's verification
    // flag. The answer is the same whatever the account's state.
    let stamp = match known {
        LeaseMatch::Held(l) => Some(l.credential),
        LeaseMatch::Others(stamp) => Some(stamp),
        LeaseMatch::Unknown => None,
    };
    if outcome != OUTCOME_USAGE
        && stamp.is_some_and(|stamp| credential_replaced(&s, &account_id, stamp))
    {
        tracing::debug!(account = %account_id, "feedback on another sign-in's token ignored");
        return (
            StatusCode::OK,
            axum::Json(json!({"ok": true, "account_id": account_id, "locked": false})),
        )
            .into_response();
    }
    let key = account_key(&account_id);
    // The report is recorded before it acts, so a retried `report_id` is
    // recognised and changes nothing the second time.
    let fresh = {
        let mut e = NewLedgerEntry::new(
            s.pool.now(),
            LedgerKind::Feedback,
            SOURCE_GRANT,
            &account_id,
        );
        e.lease_id = access_token.as_deref().map(lease_id);
        e.lease_known = access_token.as_ref().map(|_| proven);
        e.api_key_id = caller.api_key_id.clone();
        e.model = model.clone();
        e.session = session.as_deref().map(session_digest);
        e.outcome = Some(outcome.clone());
        e.retry_after_secs = retry_after_secs;
        e.reason = non_empty(req.reason.clone());
        e.node = study.node.clone();
        e.usage = study.usage;
        e.interval_start = study.interval_start;
        e.interval_end = study.interval_end;
        e.quota_reset_delay = study.quota_reset_delay.clone();
        e.quota_reset_timestamp = study.quota_reset_timestamp.clone();
        e.message = study.message.clone();
        e.report_id = study.report_id.clone();
        ledger_write(&s, &e)
    };
    if record_only || !fresh {
        // Once per (account, report_id), and at most once per (API key,
        // account) per window.
        if !fresh
            && let Some(id) = study.report_id.as_deref()
            && s.feedback_log.lock().first_repeat(&account_id, id)
        {
            let key = (
                caller.api_key_id.clone(),
                LogAccount::Named(account_id.clone()),
                LogLine::RepeatedReport,
            );
            if let Some((_, suppressed)) = admit_feedback_line(&s.feedback_log, key, s.pool.now()) {
                tracing::info!(
                    account = %account_id,
                    api_key_id = caller.api_key_id.as_deref().unwrap_or("-"),
                    outcome = %outcome,
                    report_id = log_text(id, None, MAX_REPORT_ID_CHARS).as_deref().unwrap_or("-"),
                    suppressed,
                    "repeated feedback report_id ignored"
                );
            }
        }
        let locked = feedback_locked(&s, &cfg, &account_id, model.as_deref());
        return (
            StatusCode::OK,
            axum::Json(json!({"ok": true, "account_id": account_id, "locked": locked})),
        )
            .into_response();
    }
    let aff = affinity_model(&cfg, model.as_deref());
    let ttl = Duration::seconds(cfg.affinity.session_ttl_secs as i64);
    // Drop the session's binding when it points at this account.
    let unbind = || {
        if let Some(sess) = session.as_deref()
            && s.pool
                .affinity()
                .peek(&aff, sess, s.pool.now(), ttl)
                .as_deref()
                == Some(&key)
        {
            s.pool.affinity().unbind(&aff, sess);
        }
    };
    // The full reason is read for a harness banner and its reset time; only
    // a bounded prefix, with every link's query string (one-time sign-in
    // tokens) cut off, is kept in a lock or status.
    let raw_reason = non_empty(req.reason);
    let detail = raw_reason
        .as_deref()
        .map(|r| {
            pill_router_acp::protocol::redact_url_queries(r)
                .chars()
                .take(200)
                .collect::<String>()
        })
        .unwrap_or_default();
    // Antigravity's verification banner means the same, whatever outcome
    // the lessee filed it under.
    let validation_banner = raw_reason
        .as_deref()
        .is_some_and(pill_router_acp::protocol::is_harness_validation_banner);
    let validation = outcome == "validation_required" || (outcome != "ok" && validation_banner);
    let reason = |prefix: &str| {
        if detail.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix}: {detail}")
        }
    };

    match outcome.as_str() {
        _ if validation => {
            // As a poll or a grant's project lookup flags it: the account is
            // out of every grant and route until it is verified.
            let now = s.pool.now();
            let summary = pill_router_acp::protocol::HARNESS_VALIDATION_SUMMARY;
            let safe_reason = if detail.is_empty() || validation_banner {
                summary.to_string()
            } else {
                format!("{summary}: {detail}")
            };
            // Latched: a quota poll, which cannot see this challenge, never
            // lifts it (see `pill_router_acp::validation`).
            if let Err(e) = pill_router_acp::validation::latch_validation_required(
                &s.pool,
                &s.db,
                &account_id,
                AG,
                &safe_reason,
                now,
            ) {
                tracing::warn!(account = %account_id, error = %e, "could not store validation_required status");
            }
            unbind();
            tracing::info!(
                account = %account_id,
                outcome = %outcome,
                "Antigravity grant reported account verification required"
            );
        }
        "rate_limited" | "quota_exhausted" => {
            let now = s.pool.now();
            let is_banner = raw_reason
                .as_deref()
                .is_some_and(pill_router_acp::protocol::is_harness_quota_banner);
            let is_quota = outcome == "quota_exhausted" || is_banner;
            let parsed_reset = raw_reason
                .as_deref()
                .and_then(|r| pill_router_acp::protocol::parse_harness_quota_reset(r, now))
                .filter(|r| *r > now);
            let max_secs = if is_quota {
                MAX_QUOTA_RESET_SECS
            } else {
                MAX_RATE_LIMIT_SECS
            };
            let secs = match (req.retry_after_secs, parsed_reset) {
                (Some(v), _) => v.clamp(1, max_secs),
                (None, Some(reset)) => {
                    ((reset - now).num_seconds().max(1) as u64).clamp(1, max_secs)
                }
                (None, None) if is_quota => DEFAULT_QUOTA_EXHAUSTED_SECS,
                (None, None) => DEFAULT_RATE_LIMIT_SECS,
            };
            let lock_until = now + Duration::seconds(secs as i64);
            // One `limit` row per limit and model, not per report: none
            // while this account and model's last limit is still open and
            // the account still hard-locked (a dead seat is reported over
            // and over). A lock healed early lets the next limit count.
            let already_limited = is_quota
                && s.pool
                    .locks()
                    .get(&key, now)
                    .is_some_and(|l| l.kind == LockKind::Hard && !broker_non_rate_limit(&l.reason))
                && s.db
                    .limit_open(&account_id, model.as_deref(), now)
                    .unwrap_or(false);
            if is_quota {
                lock_reporting(
                    &s,
                    GrantLock {
                        account_id: &account_id,
                        model: model.as_deref(),
                        kind: LockKind::Hard,
                        retry_after: None,
                        until: Some(lock_until),
                        reason: &reason(REASON_QUOTA_EXHAUSTED),
                        sign_in: false,
                    },
                );
                let verdict_model = antigravity_route(&cfg, model.as_deref())
                    .map(|r| r.model.clone())
                    .or(model.clone())
                    .or_else(|| sole_served_family_model(&s, &cfg, &account_id));
                if let Some(m) = verdict_model {
                    // Only the provider's own reset text dates the window; an
                    // explicit retry hint sets the lock, never an earlier reset.
                    let window_reset =
                        parsed_reset.map(|r| r.min(now + Duration::seconds(max_secs as i64)));
                    s.pool.quotas().mark_model_exhausted(
                        &account_id,
                        &m,
                        now,
                        window_reset,
                        Some(lock_until),
                    );
                }
                let mut e = NewLedgerEntry::new(now, LedgerKind::Limit, SOURCE_GRANT, &account_id);
                e.api_key_id = caller.api_key_id.clone();
                e.lease_id = access_token.as_deref().map(lease_id);
                e.model = model.clone();
                e.session = session.as_deref().map(session_digest);
                e.node = study.node.clone();
                e.outcome = Some(outcome.clone());
                e.retry_after_secs = retry_after_secs;
                e.reason = raw_reason.clone();
                e.quota_reset_delay = study.quota_reset_delay.clone();
                e.quota_reset_timestamp = study.quota_reset_timestamp.clone();
                e.message = study.message.clone();
                e.lock_kind = Some("hard".into());
                e.lock_until = Some(lock_until);
                if !already_limited {
                    ledger_write(&s, &e);
                }
            } else {
                lock_reporting(
                    &s,
                    GrantLock {
                        account_id: &account_id,
                        model: model.as_deref(),
                        kind: LockKind::Transient,
                        retry_after: Some(Duration::seconds(secs as i64)),
                        until: None,
                        reason: &reason(REASON_RATE_LIMITED),
                        sign_in: false,
                    },
                );
            }
            unbind();
            tracing::info!(
                account = %account_id,
                outcome = %outcome,
                quota = is_quota,
                retry_after_secs = secs,
                "Antigravity grant reported limited"
            );
        }
        "invalid_argument" => {
            // Counted per (account, route model): one report, or one session
            // retrying, never locks; distinct sessions inside the window cool
            // the pair down. Never a quota statement. Without a route there
            // is no pair to cool down, so the report does not count. Without
            // a session, reports are told apart by their leased token.
            let route_model = antigravity_route(&cfg, model.as_deref()).map(|r| r.model.clone());
            let fingerprint = session
                .as_deref()
                .map(|s| format!("session:{s}"))
                .or_else(|| {
                    access_token.as_deref().map(|t| {
                        let d = LeaseLedger::digest(t);
                        format!("lease:{}", hex_prefix(&d))
                    })
                });
            let now = s.pool.now();
            let cooldown = match (route_model.as_deref(), fingerprint.as_deref()) {
                (Some(m), Some(fp)) => count_invalid_argument(
                    &s.invalid_argument,
                    &s.pool,
                    &account_id,
                    m,
                    fp,
                    &reason(REASON_INVALID_ARGUMENT),
                    now,
                ),
                _ => None,
            };
            if let (Some(m), Some(d)) = (route_model.as_deref(), cooldown) {
                // Reported with the tracker released (see
                // `count_invalid_argument`).
                report_model_paused(&s, &account_id, m, now + d);
                unbind();
                tracing::info!(
                    account = %account_id,
                    model = %m,
                    cooldown_secs = d.num_seconds(),
                    "Antigravity grant: repeated invalid-argument rejections; model paused on this account"
                );
            } else {
                tracing::debug!(account = %account_id, "Antigravity grant reported an invalid argument");
            }
        }
        "unauthorized" => {
            // Always sent: the token is what proved the lease.
            let rejected = access_token.as_deref().unwrap_or_default();
            match renew_after_rejection(&s, &account_id, rejected).await {
                Ok(()) => {
                    tracing::info!(account = %account_id, "renewed a rejected Antigravity grant token");
                }
                Err(LockKind::Hard) => {
                    lock_needs_signin(
                        &s,
                        &account_id,
                        model.as_deref(),
                        &reason(REASON_NEEDS_SIGNIN),
                    );
                    unbind();
                }
                Err(LockKind::Transient) => {
                    lock_transient(
                        &s,
                        &account_id,
                        model.as_deref(),
                        &reason(REASON_UNAUTHORIZED),
                    );
                    unbind();
                }
            }
        }
        _ => {
            // The account served the lessee: a flagged account is routable
            // again at once (the next evaluation reads the `ok` row).
            s.pool.health().heal(&account_id);
            // A verification latch is lifted only once it has settled: an
            // earlier `ok` may be about a token used before the challenge.
            let settled = s.pool.now()
                - Duration::seconds(pill_router_acp::validation::VALIDATION_LATCH_SETTLE_SECS);
            match pill_router_acp::validation::clear_validation_latch_set_by(
                Some(&s.pool),
                &s.db,
                &account_id,
                settled,
            ) {
                Ok(true) => {
                    tracing::info!(account = %account_id, "Antigravity grant reported healthy; verification latch lifted");
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(account = %account_id, error = %e, "could not lift the verification latch");
                }
            }
            // Healthy: keep the session's binding warm.
            if let Some(sess) = session.as_deref()
                && s.pool
                    .affinity()
                    .peek(&aff, sess, s.pool.now(), ttl)
                    .as_deref()
                    == Some(&key)
            {
                s.pool.bind(&aff, &session_key(sess), &key);
            }
        }
    }
    let locked = feedback_locked(&s, &cfg, &account_id, model.as_deref());
    let mut body = json!({"ok": true, "account_id": account_id, "locked": locked});
    if validation {
        body["validation_required"] = json!(true);
    }
    (StatusCode::OK, axum::Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::quota::{BucketKey, BucketKind, QuotaBucket};

    fn rk(key: &str, account: &str, status: u16) -> LogKey {
        (
            Some(key.into()),
            LogAccount::Named(account.into()),
            LogLine::Rejected(status),
        )
    }

    #[test]
    fn feedback_rejections_log_once_per_key_account_status_per_minute() {
        let mut log = FeedbackLog::default();
        let t0 = Utc::now();
        let at = |s: i64| t0 + Duration::seconds(s);
        let a400 = rk("k1", "ag-a", 400);
        assert_eq!(log.admit(a400.clone(), t0).log, Some(0));
        // Inside the minute: suppressed, while other keys, accounts,
        // statuses and line kinds each get their own line.
        assert_eq!(log.admit(a400.clone(), at(1)).log, None);
        assert_eq!(log.admit(a400.clone(), at(59)).log, None);
        assert_eq!(log.admit(rk("k1", "ag-a", 403), at(2)).log, Some(0));
        assert_eq!(log.admit(rk("k1", "ag-b", 400), at(2)).log, Some(0));
        let repeat = (
            Some("k1".into()),
            LogAccount::Named("ag-a".into()),
            LogLine::RepeatedReport,
        );
        assert_eq!(log.admit(repeat.clone(), at(2)).log, Some(0));
        assert_eq!(log.admit(repeat.clone(), at(3)).log, None);
        assert_eq!(log.admit(rk("k2", "ag-a", 400), at(2)).log, Some(0));
        assert_eq!(log.admit(rk("k2", "ag-a", 400), at(3)).log, None);
        // A minute on, the next line carries the suppressed count; other
        // keys' ended windows are flushed with theirs.
        let v = log.admit(a400.clone(), at(62));
        assert_eq!(v.log, Some(2));
        assert_eq!(v.flushed, vec![(repeat, 1), (rk("k2", "ag-a", 400), 1)]);
        assert_eq!(log.admit(a400.clone(), at(63)).log, None);
        // Windows without suppressions end silently.
        assert!(log.windows.len() == 1 && log.windows.contains_key(&a400));
    }

    #[test]
    fn feedback_rejection_windows_are_bounded() {
        let mut log = FeedbackLog::default();
        let now = Utc::now();
        for i in 0..FEEDBACK_LOG_KEYS {
            let v = log.admit(rk("k1", &format!("ag-{i}"), 400), now);
            assert_eq!(v.log, Some(0));
        }
        // Past the cap, every new (key, account) shares one window per
        // status: one that named no account (`Unknown`) included.
        let overflow = (
            Some("k1".to_string()),
            LogAccount::Overflow,
            LogLine::Rejected(400),
        );
        let v = log.admit(rk("k1", "ag-new-1", 400), now);
        assert_eq!((v.key, v.log), (overflow.clone(), Some(0)));
        let v = log.admit(rk("k1", "ag-new-2", 400), now);
        assert_eq!((v.key, v.log), (overflow.clone(), None));
        let unknown = (
            Some("k1".to_string()),
            LogAccount::Unknown,
            LogLine::Rejected(400),
        );
        let v = log.admit(unknown, now);
        assert_eq!((v.key, v.log), (overflow, None));
        assert_eq!(log.windows.len(), FEEDBACK_LOG_KEYS + 1);
        assert_eq!(LogAccount::Overflow.label(), "*");
        assert_eq!(LogAccount::Unknown.label(), "-");
    }

    #[test]
    fn log_text_drops_tokens_of_any_shape() {
        // A Google token sent anywhere but `access_token` is still caught.
        let google = "ya29.a0AfB_byC1d2E3f4G5h6I7j8K9l0MnOpQrStUv";
        let t = log_text(&format!("invalid type: string \"{google}\""), None, 300).unwrap();
        assert!(!t.contains("a0AfB_byC1d2E3f4G5h6I7j8K9l0MnOpQrStUv"), "{t}");
        // The request's own token goes whatever its shape.
        let own = "opaque-lease-token-1234";
        let t = log_text(&format!("got {own} here"), Some(own), 300).unwrap();
        assert_eq!(t, "got [REDACTED] here");
        // Bearer values, keys and emails too.
        let t = log_text(
            "Bearer abcdefghijklmnop0123 pr-abcdefghij0123456789 a@b.co",
            None,
            300,
        )
        .unwrap();
        for secret in ["abcdefghijklmnop0123", "pr-abcdefghij0123456789", "a@b.co"] {
            assert!(!t.contains(secret), "{secret}: {t}");
        }
    }

    #[test]
    fn a_repeated_report_id_is_logged_once() {
        let mut log = FeedbackLog::default();
        assert!(log.first_repeat("ag-a", "r1"));
        assert!(!log.first_repeat("ag-a", "r1"));
        assert!(log.first_repeat("ag-b", "r1"));
        for i in 0..FEEDBACK_LOG_REPEATS {
            log.first_repeat("ag-c", &format!("r{i}"));
        }
        assert_eq!(log.repeats.len(), FEEDBACK_LOG_REPEATS);
        // The oldest is forgotten once the memory is full.
        assert!(log.first_repeat("ag-a", "r1"));
    }

    fn quota(buckets: Vec<QuotaBucket>) -> AccountQuota {
        let mut q = AccountQuota::new("ag", AG, Utc::now());
        q.buckets = buckets;
        q
    }

    #[test]
    fn allowlist_admission_needs_no_route() {
        let open = CallerIdentity::default();
        let narrow = CallerIdentity {
            api_key_id: Some("k".into()),
            allowed_models: vec!["gemini-allowed".into()],
            private: false,
        };
        assert!(admit_allowlist(&open, None).is_ok());
        assert!(admit_allowlist(&open, Some("gemini-anything")).is_ok());
        assert!(admit_allowlist(&narrow, Some("gemini-allowed")).is_ok());
        for refused in [None, Some("gemini-other"), Some("Gemini-Allowed")] {
            let r = admit_allowlist(&narrow, refused).unwrap_err();
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "{refused:?}");
        }
    }

    #[test]
    fn overall_verdict_is_eligible_while_any_family_has_room() {
        let now = Utc::now();
        let reset = now + Duration::hours(2);
        let q = quota(vec![
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
                100.0,
                Some(reset),
            ),
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, "claude"),
                40.0,
                Some(reset),
            ),
        ]);
        let v = overall_verdict(&q, &[], now);
        assert!(v.eligible);
        assert!((v.remaining_pct - 60.0).abs() < 1e-6);
    }

    #[test]
    fn overall_verdict_reports_the_soonest_family_reset_when_exhausted() {
        let now = Utc::now();
        let soon = now + Duration::minutes(30);
        let late = now + Duration::hours(5);
        let q = quota(vec![
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
                100.0,
                Some(late),
            ),
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, "claude"),
                100.0,
                Some(soon),
            ),
        ]);
        let v = overall_verdict(&q, &[], now);
        assert!(!v.eligible);
        assert!(v.exhausted);
        assert_eq!(v.available_at, Some(soon));
    }

    fn ag_family(gemini_used: f64, gemini_reset: DateTime<Utc>) -> AccountQuota {
        quota(vec![
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
                gemini_used,
                Some(gemini_reset),
            ),
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
                10.0,
                None,
            ),
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, "claude_gpt"),
                0.0,
                None,
            ),
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilySevenDay, "claude_gpt"),
                0.0,
                None,
            ),
        ])
    }

    #[test]
    fn unserved_family_never_masks_a_spent_served_family() {
        let now = Utc::now();
        let reset = now + Duration::minutes(51);
        let served = ["gemini-4-neon-high", "gemini-4-neon-low"];
        let spent = ag_family(100.0, reset);
        // Without routes every family counts: the idle `claude_gpt` masks it.
        assert!(overall_verdict(&spent, &[], now).eligible);
        let v = overall_verdict(&spent, &served, now);
        assert!(!v.eligible);
        assert!(v.exhausted);
        assert_eq!(v.available_at, Some(reset));
        assert_eq!(v.remaining_pct, 0.0);

        let half = ag_family(50.0, reset);
        let v = overall_verdict(&half, &served, now);
        assert!(v.eligible);
        assert!((v.remaining_pct - 50.0).abs() < 1e-6, "{}", v.remaining_pct);
    }

    #[test]
    fn served_families_keep_the_best_and_the_soonest_reset() {
        let now = Utc::now();
        let soon = now + Duration::minutes(20);
        let late = now + Duration::hours(4);
        let mut q = ag_family(100.0, late);
        let served = ["gemini-4-neon-high", "claude-opus-5-5"];
        // `claude_gpt` is served too: its room counts.
        assert!(overall_verdict(&q, &served, now).eligible);
        for b in q.buckets.iter_mut() {
            if b.key.scope.as_deref() == Some("claude_gpt")
                && b.key.kind == BucketKind::FamilyFiveHour
            {
                b.used_pct = 100.0;
                b.resets_at = Some(soon);
            }
        }
        let v = overall_verdict(&q, &served, now);
        assert!(!v.eligible && v.exhausted);
        assert_eq!(v.available_at, Some(soon));
        // An exhausted served family with no known reset: unknown.
        for b in q.buckets.iter_mut() {
            b.resets_at = None;
        }
        let v = overall_verdict(&q, &served, now);
        assert!(!v.eligible && v.exhausted);
        assert_eq!(v.available_at, None);
    }

    #[test]
    fn served_models_of_no_known_family_fall_back_to_every_family() {
        let now = Utc::now();
        let q = quota(vec![QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, "claude_gpt"),
            20.0,
            None,
        )]);
        let v = overall_verdict(&q, &["mystery-model"], now);
        assert!(v.eligible);
        assert!((v.remaining_pct - 80.0).abs() < 1e-6);
    }

    #[test]
    fn served_family_the_account_lacks_is_never_leased_through_another() {
        let now = Utc::now();
        // A Workspace plan: Gemini only, routes serving Claude only.
        let q = quota(vec![QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
            20.0,
            None,
        )]);
        let v = overall_verdict(&q, &["claude-opus-5-5"], now);
        assert!(!v.eligible);
        assert!(!v.exhausted);
        assert!(v.lacks_family);
        assert_eq!(v.remaining_pct, 0.0);
        assert_eq!(v.available_at, None);
    }

    #[test]
    fn a_summary_that_hid_gemini_never_makes_gemini_routes_ineligible() {
        let now = Utc::now();
        // Only `claude_gpt` reported: Google hid the Gemini group, which
        // says nothing about the account's Gemini quota.
        let q = quota(vec![QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilyFiveHour, "claude_gpt"),
            20.0,
            None,
        )]);
        let v = overall_verdict(&q, &["gemini-4-neon-high"], now);
        assert!(v.eligible);
        assert!(!v.lacks_family);
        let v = model_verdict(&q, "gemini-4-neon-high", now);
        assert!(v.eligible);
        assert!(!v.lacks_family);
    }

    /// An unmetered Workspace plan (the quota summary reports Gemini with no
    /// bucket and third-party models outside the plan): Gemini leases,
    /// Claude and GPT never do, also for a model-less grant.
    #[test]
    fn unmetered_workspace_plan_serves_gemini_and_refuses_claude_gpt() {
        let now = Utc::now();
        let q = quota(vec![pill_router_core::quota::plan_not_included_marker(
            "claude_gpt",
        )]);
        let v = model_verdict(&q, "gemini-4-neon-high", now);
        assert!(v.eligible);
        assert!(!v.lacks_family);
        for m in ["claude-opus-5-5", "gpt-6"] {
            let v = model_verdict(&q, m, now);
            assert!(!v.eligible, "{m}");
            assert!(!v.exhausted, "{m}: never a rate limit");
            assert!(v.lacks_family, "{m}");
        }
        // Model-less grants: Gemini routes keep the account leasable (ranked
        // after accounts covering every served family when Claude is served
        // too); Claude-only routes never lease it.
        let v = overall_verdict(&q, &["gemini-4-neon-high"], now);
        assert!(v.eligible && !v.lacks_family);
        let v = overall_verdict(&q, &["gemini-4-neon-high", "claude-opus-5-5"], now);
        assert!(v.eligible);
        assert!(v.lacks_family);
        let v = overall_verdict(&q, &["claude-opus-5-5"], now);
        assert!(!v.eligible && !v.exhausted && v.lacks_family);
        let v = overall_verdict(&q, &[], now);
        assert!(
            v.eligible && !v.lacks_family,
            "no served model: Gemini is unmetered"
        );
    }

    #[test]
    fn only_gemini_is_unmetered_next_to_a_plan_exclusion() {
        let now = Utc::now();
        let soon = now + Duration::hours(3);
        // A plan exclusion next to a metered, spent Gemini week.
        let q = quota(vec![
            pill_router_core::quota::plan_not_included_marker("claude_gpt"),
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
                100.0,
                Some(soon),
            ),
        ]);
        // A served model of no known family never makes the spent account
        // look leasable.
        let v = overall_verdict(&q, &["gemini-4-hydrogen-high", "mystery-model"], now);
        assert!(!v.eligible, "a spent Gemini week stays spent");
        assert!(v.exhausted);
        assert_eq!(v.available_at, Some(soon));
        // Without metered Gemini, a Gemini model is still served unmetered.
        let unmetered = quota(vec![pill_router_core::quota::plan_not_included_marker(
            "claude_gpt",
        )]);
        let v = overall_verdict(
            &unmetered,
            &["gemini-4-hydrogen-high", "mystery-model"],
            now,
        );
        assert!(v.eligible && !v.lacks_family);
    }

    #[test]
    fn an_unpolled_workspace_account_is_refused_third_party_models() {
        let cfg = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "ws"
            provider = "antigravity"
            plan_tier = "ws-gemini-teams-premium-tier"
            [[accounts]]
            id = "ultra"
            provider = "antigravity"
            plan_tier = "g1-ultra-tier"
            "#,
        )
        .unwrap();
        let now = Utc::now();
        // No poll yet for either account.
        let pool =
            ModelPoolRouter::new(std::sync::Arc::new(pill_router_core::ManualClock::new(now)));
        for m in ["claude-opus-5-5", "gpt-6"] {
            let v = verdict(&pool, &cfg, "ws", Some(m), now);
            assert!(!v.eligible, "{m}");
            assert!(!v.exhausted, "{m}: never a rate limit");
            assert!(v.lacks_family, "{m}");
            assert!(verdict(&pool, &cfg, "ultra", Some(m), now).eligible, "{m}");
        }
        let v = verdict(&pool, &cfg, "ws", Some("gemini-4-neon-high"), now);
        assert!(v.eligible && !v.lacks_family);
    }

    #[test]
    fn model_less_feedback_never_picks_a_family_the_plan_excludes() {
        let marker = pill_router_core::quota::plan_not_included_marker("claude_gpt");
        // Unmetered Workspace: the only bucketed family is the excluded one.
        let q = quota(vec![marker.clone()]);
        assert_eq!(
            sole_family_model(&q, &["claude-opus-5-5", "gemini-4-hydrogen-high"]),
            None
        );
        // A metered Gemini family next to it is the one a request drained.
        let q = quota(vec![
            marker,
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
                40.0,
                None,
            ),
        ]);
        assert_eq!(
            sole_family_model(&q, &["claude-opus-5-5", "gemini-4-hydrogen-high"]).as_deref(),
            Some("gemini-4-hydrogen-high")
        );
    }

    /// A Google Workspace Antigravity account: one weekly `gemini` window,
    /// no `claude_gpt` family at all.
    fn workspace(gemini_used: f64) -> AccountQuota {
        quota(vec![QuotaBucket::new(
            BucketKey::scoped(BucketKind::FamilySevenDay, "gemini"),
            gemini_used,
            Some(Utc::now() + Duration::days(4)),
        )])
    }

    #[test]
    fn workspace_account_serves_gemini_but_never_claude_gpt() {
        let now = Utc::now();
        let q = workspace(30.0);
        // Per model: Gemini leases, Claude and GPT are ineligible (not a
        // rate limit).
        let v = model_verdict(&q, "gemini-4-neon-high", now);
        assert!(v.eligible);
        assert!((v.remaining_pct - 70.0).abs() < 1e-6);
        for m in ["claude-opus-5-5", "gpt-6"] {
            let v = model_verdict(&q, m, now);
            assert!(!v.eligible, "{m}");
            assert!(!v.exhausted, "{m}");
            assert!(v.lacks_family, "{m}");
            assert_eq!(v.remaining_pct, 0.0);
        }
        // Routes serving only Claude: never leased through `gemini`.
        let v = overall_verdict(&q, &["claude-opus-5-5"], now);
        assert!(!v.eligible);
        assert!(!v.exhausted);
        assert!(v.lacks_family);
        assert_eq!(v.available_at, None);
        // Mixed routes: Gemini stays leasable, ranked after accounts that
        // cover every served family, by its Gemini room among its kind.
        let v = overall_verdict(&q, &["claude-opus-5-5", "gemini-4-neon-high"], now);
        assert!(v.eligible);
        assert!(v.lacks_family);
        assert!((v.remaining_pct - 70.0).abs() < 1e-6);
        let fuller = overall_verdict(
            &workspace(10.0),
            &["claude-opus-5-5", "gemini-4-neon-high"],
            now,
        );
        assert!(fuller.remaining_pct > v.remaining_pct);
        // Gemini-only routes rank by the weekly window's room.
        let v = overall_verdict(&q, &["gemini-4-neon-high"], now);
        assert!(v.eligible);
        assert!((v.remaining_pct - 70.0).abs() < 1e-6);
        // A spent week is a rate limit with a known reset.
        let spent = workspace(100.0);
        let v = overall_verdict(&spent, &["claude-opus-5-5", "gemini-4-neon-high"], now);
        assert!(!v.eligible);
        assert!(v.exhausted);
        assert!(v.available_at.is_some());
        // Unpolled accounts stay leasable.
        let v = overall_verdict(&quota(Vec::new()), &["claude-opus-5-5"], now);
        assert!(v.eligible);
    }

    #[test]
    fn needs_signin_is_not_a_rate_limit() {
        let mut q = quota(Vec::new());
        q.needs_signin = true;
        let v = overall_verdict(&q, &[], Utc::now());
        assert!(!v.eligible);
        assert!(!v.exhausted);
    }

    #[test]
    fn broker_lock_reasons_are_not_rate_limits() {
        assert!(broker_non_rate_limit(REASON_NEEDS_SIGNIN));
        assert!(broker_non_rate_limit(REASON_TOKEN_UNAVAILABLE));
        assert!(broker_non_rate_limit(&format!("{REASON_UNAUTHORIZED}: x")));
        assert!(!broker_non_rate_limit(&format!(
            "{REASON_RATE_LIMITED}: quota"
        )));
        assert!(!broker_non_rate_limit("harness quota exhausted"));
        assert!(!broker_non_rate_limit(&format!(
            "{REASON_QUOTA_EXHAUSTED}: Usage Limit Reached"
        )));
    }

    /// Estimated Team quota keeps its own copy of the broker's non-limit
    /// reasons: every one of them, and nothing else the broker installs,
    /// stays out of a pool's anchors.
    #[test]
    fn broker_non_limit_locks_never_anchor_team_estimates() {
        use pill_router_core::team_estimate::is_quota_limit_reason;
        for r in [
            REASON_NEEDS_SIGNIN.to_string(),
            REASON_NO_PROJECT.to_string(),
            REASON_TOKEN_UNAVAILABLE.to_string(),
            format!("{REASON_UNAUTHORIZED}: x"),
        ] {
            assert!(broker_non_rate_limit(&r), "{r}");
            assert!(!is_quota_limit_reason(&r), "{r}");
        }
        for r in [
            format!("{REASON_RATE_LIMITED}: quota"),
            format!("{REASON_QUOTA_EXHAUSTED}: Usage Limit Reached"),
        ] {
            assert!(!broker_non_rate_limit(&r), "{r}");
            assert!(is_quota_limit_reason(&r), "{r}");
        }
    }

    #[test]
    fn retry_after_rounds_up_to_whole_seconds() {
        let now = Utc::now();
        assert_eq!(retry_after_secs(now + Duration::milliseconds(1500), now), 2);
        assert_eq!(retry_after_secs(now - Duration::seconds(5), now), 1);
    }

    fn lease(account: &str, key: Option<&str>, expires_at: DateTime<Utc>) -> LeaseRecord {
        LeaseRecord {
            account_id: account.into(),
            api_key_id: key.map(str::to_string),
            expires_at,
            credential: CredentialStamp(0),
        }
    }

    #[test]
    fn a_lease_ending_at_the_last_time_there_is_does_not_break_the_ledger() {
        let now = Utc::now();
        let mut l = LeaseLedger::new(8);
        let last = DateTime::<Utc>::MAX_UTC;
        l.record("tok-1", lease("ag-a", Some("k1"), last), now);
        l.record(
            "tok-2",
            lease("ag-b", Some("k1"), now + Duration::hours(1)),
            now,
        );
        assert!(held(&mut l, "tok-1", "ag-a", Some("k1"), now));
        assert!(held(&mut l, "tok-2", "ag-b", Some("k1"), now));
    }

    #[test]
    fn ledger_stores_digests_and_prunes_after_grace() {
        let now = Utc::now();
        let mut l = LeaseLedger::new(8);
        l.record(
            "tok-1",
            lease("ag-a", Some("k1"), now + Duration::hours(1)),
            now,
        );
        assert_eq!(
            l.lookup("tok-1", "ag-a", Some("k1"), now),
            LeaseMatch::Held(lease("ag-a", Some("k1"), now + Duration::hours(1)))
        );
        assert_eq!(
            l.lookup("tok-2", "ag-a", Some("k1"), now),
            LeaseMatch::Unknown
        );
        // Plaintext tokens are never kept.
        assert!(!format!("{l:?}").contains("tok-1"));
        // Remembered through the grace period after expiry, then pruned.
        let later = now + Duration::hours(1) + Duration::seconds(LEASE_GRACE_SECS - 1);
        assert!(held(&mut l, "tok-1", "ag-a", Some("k1"), later));
        let gone = now + Duration::hours(1) + Duration::seconds(LEASE_GRACE_SECS + 1);
        assert_eq!(
            l.lookup("tok-1", "ag-a", Some("k1"), gone),
            LeaseMatch::Unknown
        );
        assert!(l.is_empty());
    }

    fn held(
        l: &mut LeaseLedger,
        token: &str,
        account: &str,
        key: Option<&str>,
        now: DateTime<Utc>,
    ) -> bool {
        matches!(l.lookup(token, account, key, now), LeaseMatch::Held(_))
    }

    #[test]
    fn ledger_is_bounded_and_evicts_the_first_to_expire() {
        let now = Utc::now();
        let mut l = LeaseLedger::new(3);
        for (i, mins) in [(0, 30), (1, 10), (2, 50)] {
            l.record(
                &format!("t{i}"),
                lease("ag", None, now + Duration::minutes(mins)),
                now,
            );
        }
        l.record("t3", lease("ag", None, now + Duration::minutes(40)), now);
        assert_eq!(l.len(), 3);
        assert!(
            !held(&mut l, "t1", "ag", None, now),
            "soonest expiry evicted"
        );
        for t in ["t0", "t2", "t3"] {
            assert!(held(&mut l, t, "ag", None, now), "{t}");
        }
        // Re-recording an existing lease never evicts another.
        l.record("t3", lease("ag", None, now + Duration::minutes(45)), now);
        assert_eq!(l.len(), 3);
        assert!(held(&mut l, "t0", "ag", None, now));
    }

    #[test]
    fn ledger_keeps_every_caller_of_a_token_within_one_bound() {
        let now = Utc::now();
        let mut l = LeaseLedger::new(3);
        let stamped = |key: Option<&str>, mins: i64, stamp: u64| LeaseRecord {
            credential: CredentialStamp(stamp),
            ..lease("ag", key, now + Duration::minutes(mins))
        };
        l.record("shared", stamped(Some("k1"), 10, 1), now);
        l.record("shared", stamped(Some("k2"), 20, 2), now);
        l.record("shared", stamped(None, 30, 3), now);
        // Each caller finds its own lease, with its own stamp.
        for (key, mins, stamp) in [(Some("k1"), 10, 1), (Some("k2"), 20, 2), (None, 30, 3)] {
            assert_eq!(
                l.lookup("shared", "ag", key, now),
                LeaseMatch::Held(stamped(key, mins, stamp)),
                "{key:?}"
            );
        }
        // Another caller, or the same for another account, does not.
        for (account, key) in [("ag", Some("k3")), ("ag-2", Some("k1"))] {
            assert!(
                matches!(l.lookup("shared", account, key, now), LeaseMatch::Others(_)),
                "{account} {key:?}"
            );
        }
        // The same caller again updates its lease and evicts nothing.
        l.record("shared", stamped(Some("k1"), 40, 4), now);
        assert_eq!(l.len(), 3);
        assert_eq!(
            l.lookup("shared", "ag", Some("k1"), now),
            LeaseMatch::Held(stamped(Some("k1"), 40, 4))
        );
        // The bound counts leases, not tokens: the first to expire goes, and
        // the token's other callers stay.
        l.record("other", stamped(Some("k1"), 50, 5), now);
        assert_eq!(l.len(), 3);
        assert!(!held(&mut l, "shared", "ag", Some("k2"), now));
        assert!(held(&mut l, "shared", "ag", Some("k1"), now));
        assert!(held(&mut l, "shared", "ag", None, now));
        // Its last lease gone, the token is unknown.
        let later = now + Duration::minutes(40) + Duration::seconds(LEASE_GRACE_SECS + 1);
        assert_eq!(l.lookup("shared", "ag", None, later), LeaseMatch::Unknown);
        assert_eq!(l.len(), 1);
    }

    fn at(now: DateTime<Utc>, secs: i64) -> DateTime<Utc> {
        now + Duration::seconds(secs)
    }

    #[test]
    fn one_invalid_argument_or_one_session_retrying_never_cools_down() {
        let now = Utc::now();
        let mut t = InvalidArgumentTracker::default();
        assert_eq!(t.record("a", "m", "session:1", now), None);
        // The same session failing again (a retry) still counts once.
        assert_eq!(t.record("a", "m", "session:1", at(now, 40)), None);
        assert_eq!(t.record("a", "m", "session:1", at(now, 90)), None);
        // Another account, or another model, is a different pair.
        assert_eq!(t.record("b", "m", "session:2", at(now, 100)), None);
        assert_eq!(t.record("a", "m2", "session:2", at(now, 100)), None);
    }

    #[test]
    fn distinct_sessions_inside_the_window_cool_the_pair_down() {
        let now = Utc::now();
        let mut t = InvalidArgumentTracker::default();
        assert_eq!(t.record("a", "m", "session:1", now), None);
        assert_eq!(
            t.record("a", "m", "session:2", at(now, 120)),
            Some(Duration::seconds(INVALID_ARGUMENT_COOLDOWN_SECS))
        );
        // The counted reports are spent: the next one starts over.
        assert_eq!(t.record("a", "m", "session:3", at(now, 130)), None);
    }

    #[test]
    fn reports_outside_the_window_do_not_add_up() {
        let now = Utc::now();
        let mut t = InvalidArgumentTracker::default();
        assert_eq!(t.record("a", "m", "session:1", now), None);
        let late = at(now, INVALID_ARGUMENT_WINDOW_SECS + 1);
        assert_eq!(t.record("a", "m", "session:2", late), None);
    }

    #[test]
    fn repeated_cooldowns_double_up_to_the_cap_then_reset_after_quiet() {
        let now = Utc::now();
        let mut t = InvalidArgumentTracker::default();
        let fire = |t: &mut InvalidArgumentTracker, base: i64| {
            assert_eq!(t.record("a", "m", "session:x", at(now, base)), None);
            t.record("a", "m", "session:y", at(now, base + 1))
        };
        let secs = |d: Option<Duration>| d.map(|d| d.num_seconds());
        assert_eq!(secs(fire(&mut t, 0)), Some(600));
        assert_eq!(secs(fire(&mut t, 700)), Some(1200));
        assert_eq!(secs(fire(&mut t, 2000)), Some(2400));
        assert_eq!(secs(fire(&mut t, 4500)), Some(3600));
        assert_eq!(secs(fire(&mut t, 8200)), Some(3600));
        // Quiet for longer than the strike memory: back to the first step.
        let quiet = 8201 + INVALID_ARGUMENT_STRIKE_MEMORY_SECS + 1;
        assert_eq!(secs(fire(&mut t, quiet)), Some(600));
    }

    #[test]
    fn reports_during_a_cooldown_never_escalate_it() {
        let now = Utc::now();
        let mut t = InvalidArgumentTracker::default();
        assert_eq!(t.record("a", "m", "session:1", now), None);
        assert_eq!(
            t.record("a", "m", "session:2", at(now, 1)),
            Some(Duration::seconds(INVALID_ARGUMENT_COOLDOWN_SECS))
        );
        // Sessions leased on the account before the pause report during it:
        // dropped, not counted toward the next cooldown.
        for (i, sess) in ["session:3", "session:4", "session:5", "session:6"]
            .into_iter()
            .enumerate()
        {
            assert_eq!(t.record("a", "m", sess, at(now, 10 + i as i64)), None);
        }
        let key = ("a".to_string(), "m".to_string());
        assert!(t.entries[&key].reports.is_empty());
        assert_eq!(t.entries[&key].strikes, 1);
        // Once it has ended, two distinct reports install the next, doubled
        // one.
        let end = 1 + INVALID_ARGUMENT_COOLDOWN_SECS;
        assert_eq!(t.record("a", "m", "session:3", at(now, end)), None);
        assert_eq!(
            t.record("a", "m", "session:4", at(now, end + 1)),
            Some(Duration::seconds(2 * INVALID_ARGUMENT_COOLDOWN_SECS))
        );
    }

    /// A pool whose lock table keeps `tracker` in step, as `app` wires it.
    fn observed_pool(
        now: DateTime<Utc>,
    ) -> (
        Arc<pill_router_core::ManualClock>,
        ModelPoolRouter,
        Arc<Mutex<InvalidArgumentTracker>>,
    ) {
        let clock = Arc::new(pill_router_core::ManualClock::new(now));
        let pool = ModelPoolRouter::new(clock.clone());
        let tracker = InvalidArgumentTracker::shared();
        pool.locks()
            .add_observer(Arc::new(InvalidArgumentLockObserver::new(
                tracker.clone(),
                clock.clone(),
            )));
        (clock, pool, tracker)
    }

    /// Two distinct sessions reporting at `now`: the cooldown installed.
    fn burst(
        tracker: &Mutex<InvalidArgumentTracker>,
        pool: &ModelPoolRouter,
        account: &str,
        model: &str,
    ) -> Option<i64> {
        let now = pool.now();
        let count = |sess: &str| {
            count_invalid_argument(
                tracker,
                pool,
                account,
                model,
                sess,
                REASON_INVALID_ARGUMENT,
                now,
            )
        };
        assert_eq!(count("session:x"), None);
        count("session:y").map(|d| d.num_seconds())
    }

    #[test]
    fn a_re_sign_in_mid_pause_then_quiet_then_a_burst_starts_at_the_base() {
        let now = Utc::now();
        let (clock, pool, tracker) = observed_pool(now);
        assert_eq!(burst(&tracker, &pool, "a", "m"), Some(600));
        // A sign-in mid-pause clears the account's per-model locks (as
        // `SigninManager` does): the pair is forgotten at once.
        clock.advance(Duration::seconds(100));
        pool.locks().clear_prefix(&format!("{}:", account_key("a")));
        assert!(tracker.lock().entries.is_empty());
        // Quiet past where the old pause would have ended, well inside the
        // strike memory: the next burst starts over at the base cooldown,
        // not the doubled one.
        clock.advance(Duration::seconds(600));
        assert_eq!(
            burst(&tracker, &pool, "a", "m"),
            Some(INVALID_ARGUMENT_COOLDOWN_SECS)
        );
        // Without a clear the strike is remembered: the next one doubles.
        clock.advance(Duration::seconds(700));
        assert_eq!(
            burst(&tracker, &pool, "a", "m"),
            Some(2 * INVALID_ARGUMENT_COOLDOWN_SECS)
        );
    }

    #[test]
    fn clearing_one_pair_lock_forgets_only_that_pair() {
        let now = Utc::now();
        let (_clock, pool, tracker) = observed_pool(now);
        assert_eq!(burst(&tracker, &pool, "a", "m"), Some(600));
        assert_eq!(burst(&tracker, &pool, "a", "n"), Some(600));
        assert_eq!(burst(&tracker, &pool, "b", "m"), Some(600));
        // The account-wide key names no pair.
        pool.observe_rejection(&account_key("a"), LockKind::Hard, None, None, "x");
        pool.locks().clear(&account_key("a"));
        assert_eq!(tracker.lock().entries.len(), 3);
        pool.locks().clear(&account_model_key("a", "m"));
        let g = tracker.lock();
        let mut left: Vec<_> = g.entries.keys().cloned().collect();
        left.sort();
        let pair = |a: &str, m: &str| (a.to_string(), m.to_string());
        assert_eq!(left, [pair("a", "n"), pair("b", "m")]);
    }

    #[test]
    fn a_clean_turn_after_the_pause_ended_keeps_the_strikes() {
        let now = Utc::now();
        let (clock, pool, tracker) = observed_pool(now);
        assert_eq!(
            burst(&tracker, &pool, "a", "m"),
            Some(INVALID_ARGUMENT_COOLDOWN_SECS)
        );
        // The pause runs out; a clean turn on the pair then takes the spent
        // lock off the table (as the proxy engine does on success).
        clock.advance(Duration::seconds(INVALID_ARGUMENT_COOLDOWN_SECS + 100));
        assert!(pool.observe_success(&account_model_key("a", "m"), pool.now()));
        assert_eq!(
            tracker.lock().entries[&("a".to_string(), "m".to_string())].strikes,
            1
        );
        // The next burst, inside the strike memory, still doubles.
        clock.advance(Duration::seconds(100));
        assert_eq!(
            burst(&tracker, &pool, "a", "m"),
            Some(2 * INVALID_ARGUMENT_COOLDOWN_SECS)
        );
    }

    #[test]
    fn a_clean_turn_during_a_live_pause_resets_the_strikes() {
        let now = Utc::now();
        let (clock, pool, tracker) = observed_pool(now);
        assert_eq!(
            burst(&tracker, &pool, "a", "m"),
            Some(INVALID_ARGUMENT_COOLDOWN_SECS)
        );
        // A clean turn while the pause still runs lifts it: proof the pair
        // works, so its strikes are forgotten with it.
        clock.advance(Duration::seconds(100));
        assert!(pool.observe_success(&account_model_key("a", "m"), pool.now()));
        assert!(
            pool.locks()
                .get(&account_model_key("a", "m"), pool.now())
                .is_none()
        );
        assert!(tracker.lock().entries.is_empty());
        // The next burst, past where the pause would have ended and well
        // inside the strike memory, starts over at the base cooldown.
        clock.advance(Duration::seconds(INVALID_ARGUMENT_COOLDOWN_SECS));
        assert_eq!(
            burst(&tracker, &pool, "a", "m"),
            Some(INVALID_ARGUMENT_COOLDOWN_SECS)
        );
    }

    #[test]
    fn a_prefix_clear_forgets_reports_and_ended_cooldowns_too() {
        let now = Utc::now();
        let (clock, pool, tracker) = observed_pool(now);
        // m: a cooldown that has ended (its lock ran out but is still in the
        // table). n: one report and no lock at all. b: another account.
        assert_eq!(burst(&tracker, &pool, "a", "m"), Some(600));
        clock.advance(Duration::seconds(700));
        let at = pool.now();
        assert_eq!(
            count_invalid_argument(
                &tracker,
                &pool,
                "a",
                "n",
                "session:x",
                REASON_INVALID_ARGUMENT,
                at
            ),
            None
        );
        assert_eq!(
            count_invalid_argument(
                &tracker,
                &pool,
                "b",
                "n",
                "session:x",
                REASON_INVALID_ARGUMENT,
                at
            ),
            None
        );
        assert_eq!(tracker.lock().entries.len(), 3);
        // Removing `a` (or signing it in again) forgets both of its pairs.
        pool.locks().clear_prefix(&format!("{}:", account_key("a")));
        let g = tracker.lock();
        let left: Vec<_> = g.entries.keys().cloned().collect();
        assert_eq!(left, [("b".to_string(), "n".to_string())]);
    }

    #[test]
    fn a_clear_racing_a_fire_keeps_the_new_cooldown() {
        let now = Utc::now();
        let mut t = InvalidArgumentTracker::default();
        assert_eq!(t.record("a", "m", "session:x", at(now, 0)), None);
        assert_eq!(
            t.record("a", "m", "session:y", at(now, 10)),
            Some(Duration::seconds(INVALID_ARGUMENT_COOLDOWN_SECS))
        );
        let key = ("a".to_string(), "m".to_string());
        // A clear removing an older lock on the pair (installed before this
        // cooldown was counted) leaves the pair, as does a prefix clear
        // while the cooldown runs: its own lock is still to come.
        let older = QuotaLock {
            kind: LockKind::Hard,
            rejected_at: at(now, 5),
            until: at(now, 3600),
            reason: "plan".into(),
        };
        t.lock_cleared(&account_model_key("a", "m"), &older);
        t.forget_prefix("acct:a:", at(now, 11));
        assert_eq!(t.entries[&key].strikes, 1);
        // Its own lock (installed at or after the count) going forgets it.
        let own = QuotaLock {
            rejected_at: at(now, 10),
            ..older
        };
        t.lock_cleared(&account_model_key("a", "m"), &own);
        assert!(t.entries.is_empty());
    }

    #[test]
    fn concurrent_feedback_and_prefix_clears_never_deadlock() {
        let (_clock, pool, tracker) = observed_pool(Utc::now());
        let pool = Arc::new(pool);
        let (tx, rx) = std::sync::mpsc::channel();
        // Detached threads, so a deadlock fails the test instead of hanging it.
        for w in 0..4 {
            let (tx, pool, tracker) = (tx.clone(), pool.clone(), tracker.clone());
            std::thread::spawn(move || {
                for i in 0..500 {
                    let sess = format!("session:{w}:{i}");
                    count_invalid_argument(
                        &tracker,
                        &pool,
                        "a",
                        "m",
                        &sess,
                        REASON_INVALID_ARGUMENT,
                        pool.now(),
                    );
                }
                tx.send(()).unwrap();
            });
        }
        for _ in 0..2 {
            let (tx, pool) = (tx.clone(), pool.clone());
            std::thread::spawn(move || {
                for _ in 0..500 {
                    pool.locks().clear_prefix("acct:a:");
                    pool.locks().clear(&account_model_key("a", "m"));
                }
                tx.send(()).unwrap();
            });
        }
        for _ in 0..6 {
            rx.recv_timeout(std::time::Duration::from_secs(60))
                .expect("a worker is stuck: deadlock");
        }
    }

    #[test]
    fn the_stamp_follows_the_google_account_when_it_is_known() {
        let cred = |refresh: &str, identity: Option<&str>| OAuthCredential {
            access_token: "a".into(),
            refresh_token: Some(refresh.into()),
            account_ref: identity.map(str::to_string),
            ..Default::default()
        };
        let stamp = |r: &str, i: Option<&str>| CredentialStamp::of(&cred(r, i));
        // Same Google account, new grant (a re-sign-in or a rotation): same.
        assert_eq!(stamp("r1", Some("x@e")), stamp("r2", Some("x@e")));
        // Another Google account, even on the same grant: different.
        assert_ne!(stamp("r1", Some("x@e")), stamp("r1", Some("y@e")));
        // No identity: the grant decides.
        assert_eq!(stamp("r1", None), stamp("r1", Some("")));
        assert_ne!(stamp("r1", None), stamp("r2", None));
        // An identity never stamps like a grant with the same text.
        assert_ne!(stamp("x@e", None), stamp("r1", Some("x@e")));
        assert_eq!(format!("{:?}", stamp("r1", None)), "CredentialStamp(..)");
    }

    #[test]
    fn one_session_repeating_keeps_one_report() {
        let now = Utc::now();
        let mut t = InvalidArgumentTracker::default();
        for i in 0..500 {
            assert_eq!(t.record("a", "m", "session:1", at(now, i / 2)), None);
        }
        let key = ("a".to_string(), "m".to_string());
        assert_eq!(t.entries[&key].reports.len(), 1);
        // The repeat replaced the earlier report: the window runs from the
        // latest one (at 249 s), not the first.
        let last = 249;
        assert_eq!(
            t.record(
                "a",
                "m",
                "session:2",
                at(now, last + INVALID_ARGUMENT_WINDOW_SECS - 1)
            ),
            Some(Duration::seconds(INVALID_ARGUMENT_COOLDOWN_SECS))
        );
        assert!(t.entries[&key].reports.len() <= INVALID_ARGUMENT_SESSIONS);
    }

    #[test]
    fn the_tracker_stays_bounded() {
        let now = Utc::now();
        let mut t = InvalidArgumentTracker::default();
        for i in 0..(INVALID_ARGUMENT_TRACKER_CAP + 50) {
            t.record(&format!("a{i}"), "m", "session:1", at(now, i as i64 % 60));
        }
        assert!(t.entries.len() <= INVALID_ARGUMENT_TRACKER_CAP);
    }

    #[test]
    fn a_model_pause_moves_the_model_elsewhere_and_heals_on_expiry() {
        let cfg = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "a"
            provider = "antigravity"
            [[accounts]]
            id = "b"
            provider = "antigravity"
            [[accounts]]
            id = "cc"
            provider = "claude_code"

            [[models]]
            model = "gemini-4-neon-high"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "antigravity" }

            [[models]]
            model = "gemini-4-argon-high"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "antigravity" }
            "#,
        )
        .unwrap();
        let now = Utc::now();
        let clock = std::sync::Arc::new(pill_router_core::ManualClock::new(now));
        let pool = ModelPoolRouter::new(clock.clone());
        let ready = |pool: &ModelPoolRouter, model: &str| -> Vec<String> {
            let plan = pool.plan(&cfg, model, None).unwrap();
            plan.tiers
                .iter()
                .flat_map(|t| match &t.kind {
                    PlannedTierKind::Subscription { candidates, .. } => candidates
                        .iter()
                        .filter(|c| c.wait_ms.is_none_or(|w| w == 0))
                        .map(|c| c.account_id.clone())
                        .collect::<Vec<_>>(),
                    _ => Vec::new(),
                })
                .collect()
        };
        assert_eq!(
            ready(&pool, "gemini-4-neon-high")
                .first()
                .map(String::as_str),
            Some("a")
        );

        let until = now + Duration::seconds(INVALID_ARGUMENT_COOLDOWN_SECS);
        pause_model(
            &pool,
            "a",
            "gemini-4-neon-high",
            until,
            REASON_INVALID_ARGUMENT,
        );
        assert_eq!(ready(&pool, "gemini-4-neon-high"), vec!["b".to_string()]);
        // The account keeps serving its other models, and is not locked.
        assert_eq!(
            ready(&pool, "gemini-4-argon-high")
                .first()
                .map(String::as_str),
            Some("a")
        );
        assert!(pool.locks().get(&account_key("a"), now).is_none());
        // Never a quota statement.
        assert!(pool.quotas().get("a").is_none());

        clock.advance(Duration::seconds(INVALID_ARGUMENT_COOLDOWN_SECS + 1));
        assert_eq!(
            ready(&pool, "gemini-4-neon-high")
                .first()
                .map(String::as_str),
            Some("a")
        );
    }
}
