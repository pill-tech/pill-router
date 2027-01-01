//! The dynamic model catalog: models discovered from providers, wildcard
//! routes for models nobody configured yet, and the precedence between them.
//!
//! Resolution order for a requested model:
//!
//! 1. **Explicit** `[[models]]` (canonical name, then alias). Always wins.
//! 2. **Discovered** models seen within `catalog.stale_ttl_secs`. A model a
//!    subscription account discovered routes to subscription tiers only; a
//!    paid API provider is never attached behind it. When a built-in
//!    wildcard gives the name to a provider that did not list it (another
//!    harness listing a foreign family's model), that owner stays the first
//!    tier and the discovering providers follow. Otherwise opt-in API
//!    providers (`discovery.enabled`, `include` / `exclude` applied live)
//!    serve it.
//! 3. **Wildcards**, at request time only (never listed): custom
//!    `catalog.wildcards` in order, then the built-in provider rules. A model
//!    an upstream definitively does not know is held in a bounded negative
//!    cache so repeat requests fail fast without reaching the upstream.
//!
//! A name in `catalog.removed_models` has neither a discovered route nor a
//! wildcard one; only an explicit route or alias serves it.
//!
//! Discovered models live in storage (`discovered_models`) and in memory
//! here; they are never written to the config file. Each row records how it
//! was learned ([`DiscoveredOrigin`]): a poll replaces only the source's
//! earlier poll rows, a passive capture only adds or refreshes passive
//! rows, and where both exist for one source and model the poll's metadata
//! wins.

use chrono::{DateTime, Duration, Utc};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::config::{RouterConfig, WildcardRoute};
use crate::error::CoreResult;
use crate::provider::SubscriptionProvider;
use crate::routing::{ModelRoute, RouteTier, RoutingStrategy, TierTarget};
use crate::storage::Database;

/// Most models the negative cache holds at once.
pub const NEGATIVE_CACHE_CAPACITY: usize = 2048;

/// Longest glob pattern accepted in the config.
pub const MAX_PATTERN_LEN: usize = 128;

/// Longest model name a wildcard route accepts. Longer names (and names
/// outside [`wildcard_model_name_ok`]'s charset) never match a wildcard.
pub const MAX_WILDCARD_MODEL_LEN: usize = 128;

/// `*`-only glob match, ASCII case-insensitive. Iterative with a single
/// backtrack point, so it runs in `O(pattern * text)` at worst and can never
/// blow up on hostile input (no regex, no recursion).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    glob_match_with(pattern, text, false)
}

/// [`glob_match`], but bytes must match exactly (ASCII case-sensitive).
pub fn glob_match_case_sensitive(pattern: &str, text: &str) -> bool {
    glob_match_with(pattern, text, true)
}

fn glob_match_with(pattern: &str, text: &str, case_sensitive: bool) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let eq = |a: u8, b: u8| {
        if case_sensitive {
            a == b
        } else {
            a.eq_ignore_ascii_case(&b)
        }
    };
    let (mut pi, mut ti) = (0usize, 0usize);
    // Position after the last `*` seen, and where in `t` it started matching.
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            pi += 1;
            star = Some((pi, ti));
        } else if pi < p.len() && eq(p[pi], t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            // Let the last `*` swallow one more byte and retry from there.
            pi = sp;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

/// Who discovered a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveredSourceKind {
    /// A subscription account (`source_id` is the account id).
    Subscription,
    /// A custom API provider (`source_id` is the provider id).
    ApiProvider,
}

impl DiscoveredSourceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Subscription => "subscription",
            Self::ApiProvider => "api_provider",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "subscription" => Some(Self::Subscription),
            "api_provider" => Some(Self::ApiProvider),
            _ => None,
        }
    }
}

/// How a row was learned. A source can hold both kinds of row for one
/// model; they never overwrite each other.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveredOrigin {
    /// A full model list the router asked the source for (a poll). A new
    /// poll replaces the source's earlier poll rows as a whole, and its
    /// metadata wins over passive rows of the same model.
    #[default]
    Poll,
    /// Models a harness offered in passing (ACP `session/new`). Only ever
    /// added or refreshed, never removed by a poll; they age out with the
    /// stale TTL.
    Passive,
}

impl DiscoveredOrigin {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Poll => "poll",
            Self::Passive => "passive",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "poll" => Some(Self::Poll),
            "passive" => Some(Self::Passive),
            _ => None,
        }
    }
}

/// One model one source listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub source_kind: DiscoveredSourceKind,
    pub source_id: String,
    /// How the row was learned (poll rows and passive rows are kept apart).
    #[serde(default)]
    pub origin: DiscoveredOrigin,
    pub model_id: String,
    pub display_name: Option<String>,
    pub image_generation: bool,
    /// Reasoning efforts the source advertises for this model, normalized
    /// by [`normalize_efforts`] (empty: none advertised).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    /// The source's default effort; always one of `efforts` when both are set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    /// Speed tiers the source advertises for this model, normalized by
    /// [`normalize_speeds`] (empty: unknown, never "standard only").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speeds: Vec<SpeedTier>,
    /// The tier the source applies when none is asked for (a canonical
    /// speed); always one of `speeds` when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_speed: Option<String>,
    /// Context window the source advertises for this model, in tokens
    /// (`None`: it named none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
}

/// One model as a provider lists it, before it becomes a stored row.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiscoveredEntry {
    pub model_id: String,
    pub display_name: Option<String>,
    pub image_generation: bool,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
    /// Speed tiers (see [`DiscoveredModel::speeds`]); empty: unknown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speeds: Vec<SpeedTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_speed: Option<String>,
    /// Context window in tokens (see [`DiscoveredModel::context_window`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

impl DiscoveredEntry {
    pub fn new(model_id: impl Into<String>) -> Self {
        Self {
            model_id: model_id.into(),
            ..Self::default()
        }
    }

    /// The stored (poll) row for `source_id`, with efforts and speeds
    /// normalized and the display name cleaned by [`clean_display_name`].
    pub fn into_row(
        self,
        kind: DiscoveredSourceKind,
        source_id: &str,
        now: DateTime<Utc>,
    ) -> DiscoveredModel {
        let (efforts, default_effort) =
            normalize_effort_pair(self.efforts, self.default_effort.as_deref());
        let (speeds, default_speed) =
            normalize_speed_pair(self.speeds, self.default_speed.as_deref());
        DiscoveredModel {
            source_kind: kind,
            source_id: source_id.to_string(),
            origin: DiscoveredOrigin::Poll,
            model_id: self.model_id,
            display_name: clean_display_name(self.display_name),
            image_generation: self.image_generation,
            efforts,
            default_effort,
            speeds,
            default_speed,
            context_window: self.context_window.filter(|w| context_window_ok(*w)),
            first_seen_at: now,
            last_seen_at: now,
        }
    }
}

/// Whether a context window a provider lists is one a route may carry
/// (1 to [`crate::config::MAX_CONTEXT_WINDOW`] tokens).
fn context_window_ok(tokens: u64) -> bool {
    (1..=crate::config::MAX_CONTEXT_WINDOW).contains(&tokens)
}

/// Longest display name kept from a provider listing, in characters.
pub const MAX_DISPLAY_NAME_CHARS: usize = 128;

/// A provider's display name made safe to store and show: control and
/// invisible formatting characters (bidi overrides, zero-width marks)
/// dropped, whitespace trimmed, at most [`MAX_DISPLAY_NAME_CHARS`]
/// characters. Blank: `None`.
pub fn clean_display_name(raw: Option<String>) -> Option<String> {
    let raw = raw?;
    let kept: String = raw
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{00AD}'
                        | '\u{061C}'
                        | '\u{180E}'
                        | '\u{200B}'..='\u{200F}'
                        | '\u{2028}'
                        | '\u{2029}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2060}'..='\u{2069}'
                        | '\u{FEFF}'
                        | '\u{E0000}'..='\u{E007F}'
                )
        })
        .collect();
    let capped: String = kept.trim().chars().take(MAX_DISPLAY_NAME_CHARS).collect();
    let capped = capped.trim_end();
    (!capped.is_empty()).then(|| capped.to_string())
}

/// Longest model id accepted from a provider listing.
pub const MAX_DISCOVERED_MODEL_LEN: usize = 256;

/// Most models one source may list per poll (the rest are dropped).
pub const MAX_MODELS_PER_SOURCE: usize = 4096;

/// A model id a provider listing may add: 1-256 bytes of printable ASCII
/// with no whitespace, and no `..`. Ids reach upstream URL paths (escaped)
/// and harness commands, so anything stranger is dropped.
pub fn discovered_model_id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_DISCOVERED_MODEL_LEN
        && !id.contains("..")
        && id.bytes().all(|b| b.is_ascii_graphic())
        && !id
            .bytes()
            .any(|b| matches!(b, b'?' | b'#' | b'%' | b'\\' | b'"'))
}

/// Whether a harness-offered (passive) model id from `provider` may be
/// stored. Claude Code's model picker (what `claude-agent-acp` advertises in
/// `session/new`) offers short aliases (`opus`, `sonnet`, `opus[1m]`,
/// `opusplan`, ...) next to full ids. They are not models of their own, and
/// its HTTP model poll is authoritative for what the account serves, so only
/// full `claude-*` ids (ASCII case-insensitive) are kept for it. Every other
/// provider keeps everything it offers. Learned-exclusion lifting still
/// reads the unfiltered offer: a tier may name an alias as its harness model.
pub fn passive_model_id_ok(provider: SubscriptionProvider, id: &str) -> bool {
    match provider {
        SubscriptionProvider::ClaudeCode => id
            .as_bytes()
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"claude-")),
        SubscriptionProvider::Codex
        | SubscriptionProvider::Antigravity
        | SubscriptionProvider::Muse
        | SubscriptionProvider::Grok => true,
    }
}

/// Canonical effort order, lowest first. Other names a provider advertises
/// follow in ASCII order.
pub const CANONICAL_EFFORTS: [&str; 9] = [
    "none",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];

/// Effort suffixes a model name may carry (`<base>-<effort>`, the
/// Antigravity variant form).
pub const EFFORT_SUFFIXES: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];

/// `model` without a trailing `-<effort>` suffix (one of
/// [`EFFORT_SUFFIXES`], stripped once; case-sensitive).
pub fn effort_base(model: &str) -> &str {
    EFFORT_SUFFIXES
        .iter()
        .find_map(|e| {
            model
                .strip_suffix(e)
                .and_then(|m| m.strip_suffix('-'))
                .filter(|m| !m.is_empty())
        })
        .unwrap_or(model)
}

/// `model`'s base model, lowercase: without an effort as a `/<effort>`
/// suffix (one entry per effort, one of [`CANONICAL_EFFORTS`]) or a
/// `-<effort>` suffix (the Antigravity variant form, see [`effort_base`]).
pub fn model_base(model: &str) -> String {
    let id = model.trim().to_ascii_lowercase();
    let id = match id.rsplit_once('/') {
        Some((m, e)) if !m.is_empty() && CANONICAL_EFFORTS.contains(&e) => m,
        _ => id.as_str(),
    };
    effort_base(id).to_string()
}

/// Whether a model list (`listed`) offers `model`: the same id (ignoring
/// case and surrounding blanks), or the same [`model_base`], so either side
/// may carry an effort as a `/<effort>` or `-<effort>` suffix: a list
/// naming the bare `gemini-4-neon` offers `gemini-4-neon-low`, and one
/// naming `gpt-x` (efforts folded apart) offers `gpt-x/high`. Aliases a
/// harness accepts without listing them are not resolved.
pub fn lists_model<'a>(listed: impl IntoIterator<Item = &'a str>, model: &str) -> bool {
    let base = model_base(model);
    let model = model.trim();
    listed.into_iter().any(|a| {
        let a = a.trim();
        a.eq_ignore_ascii_case(model) || model_base(a) == base
    })
}

/// Canonical speed (service tier) order, slowest first. A provider's own
/// tier names map onto these; anything else is dropped.
pub const CANONICAL_SPEEDS: [&str; 4] = ["flex", "standard", "fast", "ultrafast"];

/// The stored [`SpeedTier::wire`] sentinel for a source's standard tier:
/// standard is what the upstream applies when no tier is asked for, so
/// this value is never sent (see [`SpeedTier::request_value`]).
pub const SPEED_WIRE_DEFAULT: &str = "default";

/// One speed tier a source offers for a model: the canonical
/// [`CANONICAL_SPEEDS`] name and the stored value for it.
///
/// `wire` is the upstream's own request value for the tier (Codex sends
/// `priority` for `fast`, for one), except [`SPEED_WIRE_DEFAULT`], the
/// sentinel for standard, which is never sent: a request for that tier
/// omits the tier field (`service_tier`) altogether. Read the value to send
/// through [`Self::request_value`], never from `wire` directly.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SpeedTier {
    pub speed: String,
    pub wire: String,
}

impl SpeedTier {
    pub fn new(speed: impl Into<String>, wire: impl Into<String>) -> Self {
        Self {
            speed: speed.into(),
            wire: wire.into(),
        }
    }

    /// The value to send upstream for this tier: `None` for the
    /// [`SPEED_WIRE_DEFAULT`] sentinel (omit the tier field from the
    /// request), else `Some(wire)`.
    pub fn request_value(&self) -> Option<&str> {
        (self.wire != SPEED_WIRE_DEFAULT).then_some(self.wire.as_str())
    }
}

fn speed_rank(t: &str) -> Option<usize> {
    CANONICAL_SPEEDS.iter().position(|c| *c == t)
}

/// Lowercase and trim each tier, drop those whose speed is not canonical
/// or whose wire value fails [`effort_token_ok`], keep the first tier of
/// each speed, and sort slowest to fastest.
pub fn normalize_speeds(raw: impl IntoIterator<Item = SpeedTier>) -> Vec<SpeedTier> {
    let mut out: Vec<SpeedTier> = Vec::new();
    for t in raw {
        let speed = t.speed.trim().to_ascii_lowercase();
        let wire = t.wire.trim().to_ascii_lowercase();
        if speed_rank(&speed).is_none()
            || !effort_token_ok(&wire)
            || out.iter().any(|o| o.speed == speed)
        {
            continue;
        }
        out.push(SpeedTier { speed, wire });
    }
    out.sort_by_key(|t| speed_rank(&t.speed));
    out
}

/// Normalized `(speeds, default_speed)`: the default is lowercased and
/// trimmed, and kept only when it names one of `speeds` (with no speeds
/// known there is no default either).
pub fn normalize_speed_pair(
    speeds: impl IntoIterator<Item = SpeedTier>,
    default_speed: Option<&str>,
) -> (Vec<SpeedTier>, Option<String>) {
    let speeds = normalize_speeds(speeds);
    let default_speed = default_speed
        .map(|d| d.trim().to_ascii_lowercase())
        .filter(|d| speeds.iter().any(|t| t.speed == *d));
    (speeds, default_speed)
}

/// The speeds an account's ACP harness offered for one route, read from
/// the `speed` session config option of its last session there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessSpeeds {
    /// Canonical speeds, slowest first (standard included).
    pub speeds: Vec<String>,
    /// The speed the session started at, when the option named one.
    pub default_speed: Option<String>,
}

/// How long a harness that turned a speed off mid-session is taken not to
/// run it (see [`HarnessSpeedBoard::refuse`]).
pub const HARNESS_SPEED_REFUSAL_SECS: i64 = 30 * 60;

/// What each account's ACP harness offers as a session speed option, per
/// route model. Recorded at every harness session bind (in memory only):
/// a route is listed with harness speeds only once a session has shown
/// the option, and a session without it removes the entry. Only harnesses
/// the router sets a speed on (`codex-acp`, `claude-agent-acp`) record an
/// offer, and only from options read for the routed model.
///
/// It also keeps, per (account, route), a time-limited note that the
/// harness does not run a speed: set when a session's speed option turned
/// slower on its own after the router set it (Claude Code refusing fast
/// mode: credits off, out of credits). Until it expires, that speed and
/// every faster one count as not offered ([`HarnessSpeedBoard::offered`])
/// and are not asked for ([`HarnessSpeedBoard::refused`]).
#[derive(Debug, Default)]
pub struct HarnessSpeedBoard {
    map: RwLock<HashMap<(String, String), HarnessSpeeds>>,
    refusals: RwLock<HashMap<(String, String), SpeedRefusal>>,
}

/// A harness's noted refusal for one (account, route): the slowest speed
/// it refused, and until when the note holds.
type SpeedRefusal = (String, DateTime<Utc>);

impl HarnessSpeedBoard {
    pub fn new() -> Self {
        Self::default()
    }

    /// What `account_id`'s harness last offered for `model`.
    pub fn get(&self, account_id: &str, model: &str) -> Option<HarnessSpeeds> {
        self.map
            .read()
            .get(&(account_id.to_string(), model.to_string()))
            .cloned()
    }

    /// Record a session's offer: `None` (or no speed beyond standard)
    /// removes the entry.
    pub fn record(&self, account_id: &str, model: &str, offer: Option<HarnessSpeeds>) {
        let key = (account_id.to_string(), model.to_string());
        match offer.filter(|o| o.speeds.iter().any(|s| s != "standard")) {
            Some(o) => {
                self.map.write().insert(key, o);
            }
            None => {
                self.map.write().remove(&key);
            }
        }
    }

    /// What `account_id`'s harness offers for `model` at `now`: its last
    /// offer without the speeds it is noted not to run (`None` when no
    /// speed beyond standard is left). A default that was dropped becomes
    /// `standard`.
    pub fn offered(
        &self,
        account_id: &str,
        model: &str,
        now: DateTime<Utc>,
    ) -> Option<HarnessSpeeds> {
        let mut h = self.get(account_id, model)?;
        h.speeds
            .retain(|s| s == "standard" || !self.refused(account_id, model, s, now));
        if !h.speeds.iter().any(|s| s != "standard") {
            return None;
        }
        if h.default_speed
            .as_ref()
            .is_some_and(|d| !h.speeds.contains(d))
        {
            h.default_speed = Some("standard".to_string());
        }
        Some(h)
    }

    /// Note that `account_id`'s harness does not run `speed` (nor anything
    /// faster) for `model` until `until`. A note already holding a slower
    /// speed keeps it; standard (or a non-canonical name) is never noted.
    pub fn refuse(&self, account_id: &str, model: &str, speed: &str, until: DateTime<Utc>) {
        let Some(rank) = speed_rank(speed).filter(|r| Some(*r) > speed_rank("standard")) else {
            return;
        };
        let key = (account_id.to_string(), model.to_string());
        let mut g = self.refusals.write();
        let speed = match g.get(&key) {
            Some((s, _)) if speed_rank(s).is_some_and(|r| r < rank) => s.clone(),
            _ => speed.to_string(),
        };
        g.insert(key, (speed, until));
    }

    /// Whether `account_id`'s harness is noted not to run `speed` for
    /// `model` at `now` (an expired note is dropped).
    pub fn refused(&self, account_id: &str, model: &str, speed: &str, now: DateTime<Utc>) -> bool {
        let key = (account_id.to_string(), model.to_string());
        let note = self.refusals.read().get(&key).cloned();
        match note {
            Some((_, until)) if until <= now => {
                let mut g = self.refusals.write();
                if g.get(&key).is_some_and(|(_, u)| *u <= now) {
                    g.remove(&key);
                }
                false
            }
            Some((s, _)) => matches!(
                (speed_rank(speed), speed_rank(&s)),
                (Some(asked), Some(noted)) if asked >= noted
            ),
            None => false,
        }
    }
}

/// Longest effort name accepted.
pub const MAX_EFFORT_LEN: usize = 32;

/// An effort name: 1-32 bytes of `[a-z0-9_-]`.
pub fn effort_token_ok(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= MAX_EFFORT_LEN
        && t.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn effort_rank(t: &str) -> (usize, &str) {
    let rank = CANONICAL_EFFORTS
        .iter()
        .position(|c| *c == t)
        .unwrap_or(CANONICAL_EFFORTS.len());
    (rank, t)
}

/// Lowercase and trim each name, drop invalid ones (see
/// [`effort_token_ok`]) and duplicates, and sort: canonical names low to
/// high, then any others in ASCII order.
pub fn normalize_efforts(raw: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = raw
        .into_iter()
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| effort_token_ok(e))
        .collect();
    out.sort_by(|a, b| effort_rank(a).cmp(&effort_rank(b)));
    out.dedup();
    out
}

/// Normalized `(efforts, default_effort)`: the default is lowercased and
/// trimmed, and dropped when it is invalid or (with `efforts` non-empty) not
/// one of them, so a present default always names a listed effort.
pub fn normalize_effort_pair(
    efforts: impl IntoIterator<Item = String>,
    default_effort: Option<&str>,
) -> (Vec<String>, Option<String>) {
    let efforts = normalize_efforts(efforts);
    let default_effort = default_effort
        .map(|d| d.trim().to_ascii_lowercase())
        .filter(|d| effort_token_ok(d))
        .filter(|d| efforts.is_empty() || efforts.contains(d));
    (efforts, default_effort)
}

/// `text` (ASCII-lowercased) with every non-empty name in `ids` replaced,
/// case-insensitively, by a neutral marker. Longer names go first, so a
/// name holding a shorter one is masked whole.
///
/// Model names a client picks (a wildcard-routed `claude-quota`, the
/// harness or upstream model derived from it) may contain limit phrases; an
/// error that merely echoes such a name must not read as a limit.
pub fn mask_model_ids(text: &str, ids: &[&str]) -> String {
    let mut t = text.to_ascii_lowercase();
    let mut ids: Vec<String> = ids
        .iter()
        .filter(|i| !i.is_empty())
        .map(|i| i.to_ascii_lowercase())
        .collect();
    ids.sort_by_key(|i| std::cmp::Reverse(i.len()));
    for id in ids {
        t = t.replace(&id, "<model>");
    }
    t
}

/// Where a resolved route came from.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum RouteSource {
    /// A `[[models]]` entry.
    #[default]
    Explicit,
    /// Synthesized from discovered models. `sources` are account ids
    /// (`subscription`) or API provider ids (`api_provider`). Operator
    /// surfaces only: never part of a data-plane response.
    Discovered {
        source_kind: DiscoveredSourceKind,
        sources: Vec<String>,
    },
    /// Matched a wildcard route at request time.
    Wildcard { pattern: String, builtin: bool },
}

impl RouteSource {
    /// `explicit`, `discovered` or `wildcard`.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Discovered { .. } => "discovered",
            Self::Wildcard { .. } => "wildcard",
        }
    }

    pub fn is_wildcard(&self) -> bool {
        matches!(self, Self::Wildcard { .. })
    }
}

/// A route and where it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedRoute {
    pub route: ModelRoute,
    pub source: RouteSource,
}

/// A built-in wildcard rule: unconfigured models matching `pattern` go to
/// `provider`'s accounts (when it has an enabled one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinWildcard {
    pub pattern: &'static str,
    pub provider: SubscriptionProvider,
}

pub const BUILTIN_WILDCARDS: &[BuiltinWildcard] = &[
    BuiltinWildcard {
        pattern: "gpt-*",
        provider: SubscriptionProvider::Codex,
    },
    BuiltinWildcard {
        pattern: "o1*",
        provider: SubscriptionProvider::Codex,
    },
    BuiltinWildcard {
        pattern: "o3*",
        provider: SubscriptionProvider::Codex,
    },
    BuiltinWildcard {
        pattern: "o4*",
        provider: SubscriptionProvider::Codex,
    },
    BuiltinWildcard {
        pattern: "codex-*",
        provider: SubscriptionProvider::Codex,
    },
    BuiltinWildcard {
        pattern: "claude-*",
        provider: SubscriptionProvider::ClaudeCode,
    },
    BuiltinWildcard {
        pattern: "gemini-*",
        provider: SubscriptionProvider::Antigravity,
    },
    BuiltinWildcard {
        pattern: "muse-*",
        provider: SubscriptionProvider::Muse,
    },
    BuiltinWildcard {
        pattern: "grok-*",
        provider: SubscriptionProvider::Grok,
    },
];

impl BuiltinWildcard {
    /// Whether this rule routes `model` (pattern match minus exclusions:
    /// Gemini image models never go to Antigravity chat accounts).
    ///
    /// The prefix match is case-sensitive: `Claude-Opus-5-5` must not slip
    /// past an explicit `claude-opus-5-5` route onto a wildcard. The image
    /// exclusions stay case-insensitive.
    pub fn matches(&self, model: &str) -> bool {
        if !glob_match_case_sensitive(self.pattern, model) {
            return false;
        }
        if self.provider == SubscriptionProvider::Antigravity {
            let m = model.to_ascii_lowercase();
            if ["imagen", "banana", "-image"].iter().any(|x| m.contains(x)) {
                return false;
            }
        }
        true
    }
}

/// A wildcard rule currently in force (for operator listings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActiveWildcard {
    pub pattern: String,
    pub builtin: bool,
    /// The provider of a built-in rule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<SubscriptionProvider>,
    pub image_generation: bool,
}

/// Models an upstream definitively does not know, each until it expires.
/// Bounded: at capacity, expired entries go first, then the one expiring
/// soonest.
#[derive(Debug)]
pub struct NegativeModelCache {
    cap: usize,
    entries: HashMap<String, DateTime<Utc>>,
}

impl NegativeModelCache {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            entries: HashMap::new(),
        }
    }

    /// Whether `model` is refused at `now` (an expired entry is dropped).
    pub fn contains(&mut self, model: &str, now: DateTime<Utc>) -> bool {
        match self.entries.get(model) {
            Some(until) if *until > now => true,
            Some(_) => {
                self.entries.remove(model);
                false
            }
            None => false,
        }
    }

    pub fn insert(&mut self, model: &str, until: DateTime<Utc>, now: DateTime<Utc>) {
        if until <= now {
            return;
        }
        if !self.entries.contains_key(model) && self.entries.len() >= self.cap {
            self.entries.retain(|_, u| *u > now);
            if self.entries.len() >= self.cap
                && let Some(k) = self
                    .entries
                    .iter()
                    .min_by(|a, b| a.1.cmp(b.1).then_with(|| a.0.cmp(b.0)))
                    .map(|(k, _)| k.clone())
            {
                self.entries.remove(&k);
            }
        }
        self.entries.insert(model.to_string(), until);
    }

    pub fn remove(&mut self, model: &str) -> bool {
        self.entries.remove(model).is_some()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// `(source kind, source id, origin)`: in this order, a source's poll row
/// sorts right before its passive row.
type SourceKey = (DiscoveredSourceKind, String, DiscoveredOrigin);

/// The in-memory catalog shared by every request (see the module docs).
#[derive(Debug)]
pub struct ModelCatalog {
    /// `model_id -> (source kind, source id, origin) -> row`.
    discovered: RwLock<BTreeMap<String, BTreeMap<SourceKey, DiscoveredModel>>>,
    negative: Mutex<NegativeModelCache>,
    /// Held across each storage write and the matching in-memory update, so
    /// concurrent writers (a poll, a passive capture, a prune, a removed
    /// source) apply in the same order to both and never leave them apart.
    store: Mutex<()>,
}

impl Default for ModelCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl ModelCatalog {
    pub fn new() -> Self {
        Self::with_negative_capacity(NEGATIVE_CACHE_CAPACITY)
    }

    pub fn with_negative_capacity(cap: usize) -> Self {
        Self {
            discovered: RwLock::new(BTreeMap::new()),
            negative: Mutex::new(NegativeModelCache::new(cap)),
            store: Mutex::new(()),
        }
    }

    // ------------------------------------------------------------ discovered models

    /// Insert or refresh rows (an existing row keeps its `first_seen_at`).
    /// A newly discovered model leaves the negative cache.
    pub fn upsert_models(&self, models: impl IntoIterator<Item = DiscoveredModel>) {
        self.upsert_models_with(models, false);
    }

    /// [`Self::upsert_models`]; with `keep_efforts`, a row bringing no
    /// efforts keeps the existing row's efforts and default, and one
    /// bringing no speeds keeps its speeds and default speed.
    fn upsert_models_with(
        &self,
        models: impl IntoIterator<Item = DiscoveredModel>,
        keep_efforts: bool,
    ) {
        let mut ids = BTreeSet::new();
        {
            let mut g = self.discovered.write();
            for mut m in models {
                if m.model_id.is_empty() || m.source_id.is_empty() {
                    continue;
                }
                let key = (m.source_kind, m.source_id.clone(), m.origin);
                let rows = g.entry(m.model_id.clone()).or_default();
                if let Some(old) = rows.get(&key) {
                    m.first_seen_at = m.first_seen_at.min(old.first_seen_at);
                    if keep_efforts && m.efforts.is_empty() {
                        m.efforts = old.efforts.clone();
                        m.default_effort = old.default_effort.clone();
                    }
                    if keep_efforts && m.speeds.is_empty() {
                        m.speeds = old.speeds.clone();
                        m.default_speed = old.default_speed.clone();
                    }
                    if keep_efforts {
                        m.context_window = m.context_window.or(old.context_window);
                    }
                }
                ids.insert(m.model_id.clone());
                rows.insert(key, m);
            }
        }
        let mut neg = self.negative.lock();
        for id in &ids {
            neg.remove(id);
        }
    }

    /// Replace everything one source's polls listed with `models` (poll
    /// rows only: the source's passive rows stay).
    pub fn replace_source(
        &self,
        kind: DiscoveredSourceKind,
        source_id: &str,
        models: impl IntoIterator<Item = DiscoveredModel>,
    ) {
        let models: Vec<DiscoveredModel> = models
            .into_iter()
            .filter(|m| {
                m.source_kind == kind
                    && m.source_id == source_id
                    && m.origin == DiscoveredOrigin::Poll
            })
            .collect();
        {
            let keep: BTreeSet<&str> = models.iter().map(|m| m.model_id.as_str()).collect();
            let key = (kind, source_id.to_string(), DiscoveredOrigin::Poll);
            let mut g = self.discovered.write();
            for (id, rows) in g.iter_mut() {
                if !keep.contains(id.as_str()) {
                    rows.remove(&key);
                }
            }
            g.retain(|_, rows| !rows.is_empty());
        }
        self.upsert_models(models);
    }

    /// Forget one source's models (poll and passive rows). Returns how
    /// many rows went.
    pub fn remove_source(&self, kind: DiscoveredSourceKind, source_id: &str) -> usize {
        let mut g = self.discovered.write();
        let mut n = 0;
        for rows in g.values_mut() {
            let before = rows.len();
            rows.retain(|(k, id, _), _| !(*k == kind && id == source_id));
            n += before - rows.len();
        }
        g.retain(|_, rows| !rows.is_empty());
        n
    }

    /// Forget rows last seen before `cutoff`. Returns how many went.
    pub fn prune(&self, cutoff: DateTime<Utc>) -> usize {
        let mut g = self.discovered.write();
        let mut n = 0;
        for rows in g.values_mut() {
            let before = rows.len();
            rows.retain(|_, m| m.last_seen_at >= cutoff);
            n += before - rows.len();
        }
        g.retain(|_, rows| !rows.is_empty());
        n
    }

    /// Every row, by model then source.
    pub fn discovered(&self) -> Vec<DiscoveredModel> {
        self.discovered
            .read()
            .values()
            .flat_map(|rows| rows.values().cloned())
            .collect()
    }

    // ------------------------------------------------------------ negative cache

    /// Whether `model` is in the negative cache at `now`.
    pub fn is_negative(&self, model: &str, now: DateTime<Utc>) -> bool {
        self.negative.lock().contains(model, now)
    }

    /// Refuse `model` for `ttl_secs` (`0`: not at all).
    pub fn record_negative(&self, model: &str, now: DateTime<Utc>, ttl_secs: u64) {
        if ttl_secs == 0 || model.is_empty() {
            return;
        }
        let ttl = Duration::seconds(
            i64::try_from(ttl_secs)
                .unwrap_or(i64::MAX)
                .min(86_400 * 365),
        );
        self.negative.lock().insert(model, now + ttl, now);
    }

    /// Drop `model` from the negative cache.
    pub fn evict_negative(&self, model: &str) -> bool {
        self.negative.lock().remove(model)
    }

    pub fn negative_len(&self) -> usize {
        self.negative.lock().len()
    }

    // ------------------------------------------------------------ resolution

    /// Resolve `model` by the catalog precedence (see the module docs).
    pub fn resolve(
        &self,
        cfg: &RouterConfig,
        model: &str,
        now: DateTime<Utc>,
    ) -> Option<ResolvedRoute> {
        self.resolve_listed(cfg, model, now)
            .or_else(|| self.resolve_wildcard(cfg, model, now))
    }

    /// Resolve `model` to an explicit or discovered route only (the routes
    /// model listings may show). Never a wildcard.
    pub fn resolve_listed(
        &self,
        cfg: &RouterConfig,
        model: &str,
        now: DateTime<Utc>,
    ) -> Option<ResolvedRoute> {
        if let Some(r) = cfg.route(model) {
            return Some(ResolvedRoute {
                route: r.clone(),
                source: RouteSource::Explicit,
            });
        }
        let g = self.discovered.read();
        discovered_route(cfg, model, g.get(model)?, now)
    }

    /// The route discovery would give `model` if no explicit route were named
    /// `model`. `None` when it would give none, or when another explicit
    /// route has the name as an alias and so would get it first.
    pub fn discovered_under(
        &self,
        cfg: &RouterConfig,
        model: &str,
        now: DateTime<Utc>,
    ) -> Option<ResolvedRoute> {
        if cfg.another_routes_alias(model) {
            return None;
        }
        let g = self.discovered.read();
        discovered_route(cfg, model, g.get(model)?, now)
    }

    /// Explicit routes in config order, then active discovered routes that
    /// no explicit name or alias shadows, by model id. Never wildcards.
    pub fn effective_models(&self, cfg: &RouterConfig, now: DateTime<Utc>) -> Vec<ResolvedRoute> {
        let mut out: Vec<ResolvedRoute> = cfg
            .models
            .iter()
            .map(|m| ResolvedRoute {
                route: m.clone(),
                source: RouteSource::Explicit,
            })
            .collect();
        if !cfg.catalog.enabled {
            return out;
        }
        let g = self.discovered.read();
        for (id, rows) in g.iter() {
            if cfg.route(id).is_some() {
                continue;
            }
            if let Some(r) = discovered_route(cfg, id, rows, now) {
                out.push(r);
            }
        }
        out
    }

    /// The wildcard route for `model`, if one applies and the model is not
    /// in the negative cache.
    pub fn resolve_wildcard(
        &self,
        cfg: &RouterConfig,
        model: &str,
        now: DateTime<Utc>,
    ) -> Option<ResolvedRoute> {
        if !cfg.catalog.enabled || !wildcard_model_name_ok(model) || cfg.catalog.is_removed(model) {
            return None;
        }
        if self.is_negative(model, now) {
            return None;
        }
        if let Some(w) = cfg
            .catalog
            .wildcards
            .iter()
            .find(|w| glob_match(&w.pattern, model))
        {
            return Some(custom_wildcard_route(w, model));
        }
        if !cfg.catalog.wildcard_enabled {
            return None;
        }
        let b = BUILTIN_WILDCARDS
            .iter()
            .find(|b| b.matches(model) && has_enabled_account(cfg, b.provider))?;
        Some(ResolvedRoute {
            route: ModelRoute {
                model: model.to_string(),
                aliases: Vec::new(),
                display_name: None,
                context_window: None,
                image_generation: false,
                efforts: Vec::new(),
                default_effort: None,
                speeds: Vec::new(),
                default_speed: None,
                input_modalities: None,
                tiers: vec![subscription_tier(b.provider, model)],
            },
            source: RouteSource::Wildcard {
                pattern: b.pattern.to_string(),
                builtin: true,
            },
        })
    }

    /// Wildcard rules currently in force: custom ones, then the built-in
    /// rules whose provider has an enabled account.
    pub fn active_wildcards(&self, cfg: &RouterConfig) -> Vec<ActiveWildcard> {
        if !cfg.catalog.enabled {
            return Vec::new();
        }
        let mut out: Vec<ActiveWildcard> = cfg
            .catalog
            .wildcards
            .iter()
            .map(|w| ActiveWildcard {
                pattern: w.pattern.clone(),
                builtin: false,
                provider: None,
                image_generation: w.image_generation,
            })
            .collect();
        if cfg.catalog.wildcard_enabled {
            out.extend(
                BUILTIN_WILDCARDS
                    .iter()
                    .filter(|b| has_enabled_account(cfg, b.provider))
                    .map(|b| ActiveWildcard {
                        pattern: b.pattern.to_string(),
                        builtin: true,
                        provider: Some(b.provider),
                        image_generation: false,
                    }),
            );
        }
        out
    }

    // ------------------------------------------------------------ storage

    /// Record what `source_id` lists now: persisted first (so a failed write
    /// changes nothing), then served. Rows it no longer lists keep routing
    /// until they go stale.
    pub fn record_discovery(
        &self,
        db: &Database,
        kind: DiscoveredSourceKind,
        source_id: &str,
        models: &[(String, Option<String>, bool)],
        now: DateTime<Utc>,
    ) -> CoreResult<usize> {
        let rows: Vec<DiscoveredModel> = models
            .iter()
            .filter(|(id, _, _)| !id.is_empty())
            .map(|(id, name, image)| {
                DiscoveredEntry {
                    model_id: id.clone(),
                    display_name: name.clone(),
                    image_generation: *image,
                    ..DiscoveredEntry::default()
                }
                .into_row(kind, source_id, now)
            })
            .collect();
        let _store = self.store.lock();
        db.upsert_discovered_models(&rows)?;
        let n = rows.len();
        self.upsert_models(rows);
        Ok(n)
    }

    /// Replace the poll rows of `source_id` with `entries` (a full, fresh
    /// listing from a poll): persisted first in one transaction (so a failed
    /// write changes nothing), then served. Poll rows the source no longer
    /// lists go at once; its passive rows stay. Newly listed models leave
    /// the negative cache. Invalid and duplicate ids are dropped first (the
    /// first entry of an id wins); a listing left with no usable id changes
    /// nothing and returns `0`, so a garbled answer never wipes a source.
    pub fn replace_discovery(
        &self,
        db: &Database,
        kind: DiscoveredSourceKind,
        source_id: &str,
        entries: Vec<DiscoveredEntry>,
        now: DateTime<Utc>,
    ) -> CoreResult<usize> {
        let rows = entry_rows(kind, source_id, DiscoveredOrigin::Poll, entries, now);
        if rows.is_empty() {
            return Ok(0);
        }
        let _store = self.store.lock();
        db.replace_discovered_source(kind, source_id, &rows)?;
        let n = rows.len();
        self.replace_source(kind, source_id, rows);
        Ok(n)
    }

    /// Add or refresh the passive rows of `source_id` (models a harness
    /// offered in `session/new`): persisted first, then served. Never
    /// touches the source's poll rows, and rows it did not list keep
    /// routing until stale. An entry with no efforts keeps the efforts and
    /// default its row already has: most writers read the efforts of the
    /// session's current model only (a quota poll's probe, a routed
    /// `session/new`), and must not clear what a catalog probe read for the
    /// others. So a model that stops advertising efforts keeps its last
    /// ones for as long as it is offered: every passive write refreshes the
    /// row's `last_seen_at`, so it only goes stale (and its efforts with it)
    /// once no writer offers the model any more.
    pub fn upsert_discovery(
        &self,
        db: &Database,
        kind: DiscoveredSourceKind,
        source_id: &str,
        entries: Vec<DiscoveredEntry>,
        now: DateTime<Utc>,
    ) -> CoreResult<usize> {
        let rows = entry_rows(kind, source_id, DiscoveredOrigin::Passive, entries, now);
        if rows.is_empty() {
            return Ok(0);
        }
        let _store = self.store.lock();
        db.upsert_discovered_models_keeping_efforts(&rows)?;
        let n = rows.len();
        self.upsert_models_with(rows, true);
        Ok(n)
    }

    /// Delete rows last seen before `cutoff` from storage and memory.
    /// Returns how many stored rows went.
    pub fn prune_stored(&self, db: &Database, cutoff: DateTime<Utc>) -> CoreResult<usize> {
        let _store = self.store.lock();
        let n = db.prune_discovered_models(cutoff)?;
        self.prune(cutoff);
        Ok(n)
    }

    /// Forget everything one source listed (poll and passive rows), in
    /// storage and memory. Returns how many stored rows went.
    pub fn forget_source(
        &self,
        db: &Database,
        kind: DiscoveredSourceKind,
        source_id: &str,
    ) -> CoreResult<usize> {
        let _store = self.store.lock();
        let n = db.delete_discovered_source(kind, source_id)?;
        self.remove_source(kind, source_id);
        Ok(n)
    }

    /// Forget the stored passive rows of configured Claude Code accounts
    /// whose id fails [`passive_model_id_ok`] (picker aliases recorded
    /// before the filter existed), in storage and memory. Poll rows, API
    /// provider rows, other providers' rows and rows of accounts no longer
    /// configured are untouched. Idempotent. Returns how many stored rows
    /// went.
    pub fn prune_passive_aliases(&self, cfg: &RouterConfig, db: &Database) -> CoreResult<usize> {
        let _store = self.store.lock();
        let doomed: Vec<(String, String)> = db
            .list_discovered_models()?
            .into_iter()
            .filter(|r| {
                r.source_kind == DiscoveredSourceKind::Subscription
                    && r.origin == DiscoveredOrigin::Passive
                    && cfg.account(&r.source_id).is_some_and(|a| {
                        a.provider == SubscriptionProvider::ClaudeCode
                            && !passive_model_id_ok(a.provider, &r.model_id)
                    })
            })
            .map(|r| (r.source_id, r.model_id))
            .collect();
        if doomed.is_empty() {
            return Ok(0);
        }
        let n = db.delete_discovered_rows(
            DiscoveredSourceKind::Subscription,
            DiscoveredOrigin::Passive,
            &doomed,
        )?;
        let mut g = self.discovered.write();
        for (source_id, model_id) in &doomed {
            if let Some(rows) = g.get_mut(model_id) {
                rows.remove(&(
                    DiscoveredSourceKind::Subscription,
                    source_id.clone(),
                    DiscoveredOrigin::Passive,
                ));
                if rows.is_empty() {
                    g.remove(model_id);
                }
            }
        }
        Ok(n)
    }

    /// Effort metadata for a model listed under any of `ids` (its own id,
    /// plus the harness or upstream ids its route selects), from fresh rows
    /// of enabled sources. Subscription rows win over API provider rows,
    /// like routing does: API rows only count when no subscription row
    /// advertises efforts. Returns the union of efforts (normalized) and the
    /// first default (in `ids` order, then source order) that is in it.
    pub fn discovered_efforts(
        &self,
        cfg: &RouterConfig,
        ids: &[&str],
        now: DateTime<Utc>,
    ) -> (Vec<String>, Option<String>) {
        if !cfg.catalog.enabled {
            return (Vec::new(), None);
        }
        let cutoff = stale_cutoff(cfg, now);
        let g = self.discovered.read();
        let mut sub: Vec<DiscoveredModel> = Vec::new();
        let mut api: Vec<DiscoveredModel> = Vec::new();
        let mut seen_ids = BTreeSet::new();
        for id in ids {
            if id.is_empty() || !seen_ids.insert(*id) {
                continue;
            }
            let Some(rows) = g.get(*id) else { continue };
            for r in merged_rows(rows, cutoff) {
                match r.source_kind {
                    DiscoveredSourceKind::Subscription if subscription_row_serves(cfg, &r) => {
                        sub.push(r)
                    }
                    DiscoveredSourceKind::ApiProvider
                        if cfg.api_provider(&r.source_id).is_some_and(|p| {
                            p.enabled && p.discovery.enabled && p.discovery.accepts(&r.model_id)
                        }) =>
                    {
                        api.push(r)
                    }
                    _ => {}
                }
            }
        }
        let pick = if sub.iter().any(|r| !r.efforts.is_empty()) {
            sub
        } else {
            api
        };
        let efforts = normalize_efforts(pick.iter().flat_map(|r| r.efforts.iter().cloned()));
        if efforts.is_empty() {
            return (efforts, None);
        }
        let default_effort = pick
            .iter()
            .filter_map(|r| r.default_effort.as_ref())
            .find(|d| efforts.contains(d))
            .cloned();
        (efforts, default_effort)
    }

    /// The smallest context window the subscription accounts `accounts` list
    /// for `model` (the id their harness is asked for), from fresh rows.
    /// `None`: none of them names one.
    pub fn discovered_context_window(
        &self,
        cfg: &RouterConfig,
        accounts: &[&str],
        model: &str,
        now: DateTime<Utc>,
    ) -> Option<u64> {
        if !cfg.catalog.enabled {
            return None;
        }
        let cutoff = stale_cutoff(cfg, now);
        let g = self.discovered.read();
        merged_rows(g.get(model)?, cutoff)
            .into_iter()
            .filter(|r| {
                r.source_kind == DiscoveredSourceKind::Subscription
                    && accounts.contains(&r.source_id.as_str())
                    && subscription_row_serves(cfg, r)
            })
            .filter_map(|r| r.context_window)
            .min()
    }

    /// The speed tiers subscription account `account_id` advertises for a
    /// model listed under any of `ids` (the route id, as the account is sent
    /// it): the first fresh row of that account, in `ids` order, that lists
    /// speeds, with its default. `None` when the catalog is off
    /// or no fresh row of the account lists any (unknown, never "standard
    /// only").
    pub fn account_speeds(
        &self,
        cfg: &RouterConfig,
        account_id: &str,
        ids: &[&str],
        now: DateTime<Utc>,
    ) -> Option<(Vec<SpeedTier>, Option<String>)> {
        if !cfg.catalog.enabled {
            return None;
        }
        let cutoff = stale_cutoff(cfg, now);
        let g = self.discovered.read();
        ids.iter()
            .filter(|id| !id.is_empty())
            .filter_map(|id| g.get(*id))
            .flat_map(|rows| merged_rows(rows, cutoff))
            .find(|r| {
                r.source_kind == DiscoveredSourceKind::Subscription
                    && r.source_id == account_id
                    && !r.speeds.is_empty()
            })
            .map(|r| (r.speeds, r.default_speed))
    }

    /// The efforts subscription account `account_id` lists for `model`, the id
    /// it is asked for, from its freshest row with any. `None`: not known (the
    /// catalog is off, or no fresh row of the account lists any).
    pub fn account_efforts(
        &self,
        cfg: &RouterConfig,
        account_id: &str,
        model: &str,
        now: DateTime<Utc>,
    ) -> Option<Vec<String>> {
        if !cfg.catalog.enabled {
            return None;
        }
        let g = self.discovered.read();
        merged_rows(g.get(model)?, stale_cutoff(cfg, now))
            .into_iter()
            .find(|r| {
                r.source_kind == DiscoveredSourceKind::Subscription
                    && r.source_id == account_id
                    && !r.efforts.is_empty()
            })
            .map(|r| r.efforts)
    }

    /// What the sources `wanted` accepts listed, by model id, from their
    /// fresh rows: each id once, with the first display name, the union of
    /// the efforts and the first default among them, and when a row was last
    /// seen. Removed models are included. Empty while the catalog is off.
    pub fn listed_by(
        &self,
        cfg: &RouterConfig,
        now: DateTime<Utc>,
        wanted: impl Fn(DiscoveredSourceKind, &str) -> bool,
    ) -> BTreeMap<String, (DiscoveredEntry, DateTime<Utc>)> {
        let mut out = BTreeMap::new();
        if !cfg.catalog.enabled {
            return out;
        }
        let cutoff = stale_cutoff(cfg, now);
        let g = self.discovered.read();
        for (id, rows) in g.iter() {
            let mut merged: Option<(DiscoveredEntry, DateTime<Utc>)> = None;
            for r in merged_rows(rows, cutoff) {
                if !wanted(r.source_kind, &r.source_id) {
                    continue;
                }
                let (e, seen) = merged
                    .get_or_insert_with(|| (DiscoveredEntry::new(id.clone()), r.last_seen_at));
                *seen = (*seen).max(r.last_seen_at);
                e.image_generation |= r.image_generation;
                e.display_name = e.display_name.take().or(r.display_name);
                e.default_effort = e.default_effort.take().or(r.default_effort);
                e.context_window = smaller(e.context_window, r.context_window);
                e.efforts.extend(r.efforts);
            }
            if let Some((mut e, seen)) = merged {
                (e.efforts, e.default_effort) =
                    normalize_effort_pair(e.efforts, e.default_effort.as_deref());
                out.insert(id.clone(), (e, seen));
            }
        }
        out
    }

    /// How many distinct models are discovered (any freshness).
    pub fn discovered_model_count(&self) -> usize {
        self.discovered.read().len()
    }
}

/// Rows for a listing: ids failing [`discovered_model_id_ok`] and repeats
/// (the first entry of an id wins) dropped, at most
/// [`MAX_MODELS_PER_SOURCE`].
fn entry_rows(
    kind: DiscoveredSourceKind,
    source_id: &str,
    origin: DiscoveredOrigin,
    entries: Vec<DiscoveredEntry>,
    now: DateTime<Utc>,
) -> Vec<DiscoveredModel> {
    let mut seen = BTreeSet::new();
    entries
        .into_iter()
        .filter(|e| discovered_model_id_ok(&e.model_id) && seen.insert(e.model_id.clone()))
        .take(MAX_MODELS_PER_SOURCE)
        .map(|e| DiscoveredModel {
            origin,
            ..e.into_row(kind, source_id, now)
        })
        .collect()
}

/// One model's fresh rows, one per source. Where a source has both a poll
/// row and a passive row, the poll row wins: the passive row only fills
/// what the poll left empty (efforts with their default, speeds with
/// theirs, a display name, a context window),
/// and keeps the source fresh while the poll row has gone stale.
fn merged_rows(
    rows: &BTreeMap<SourceKey, DiscoveredModel>,
    cutoff: DateTime<Utc>,
) -> Vec<DiscoveredModel> {
    let mut out: Vec<DiscoveredModel> = Vec::new();
    // Keys sort by (kind, source, origin), so a source's poll row comes
    // right before its passive row.
    for r in rows.values().filter(|r| r.last_seen_at >= cutoff) {
        match out.last_mut() {
            Some(m) if m.source_kind == r.source_kind && m.source_id == r.source_id => {
                if m.efforts.is_empty() && !r.efforts.is_empty() {
                    m.efforts = r.efforts.clone();
                    m.default_effort = r.default_effort.clone();
                }
                if m.speeds.is_empty() && !r.speeds.is_empty() {
                    m.speeds = r.speeds.clone();
                    m.default_speed = r.default_speed.clone();
                }
                if m.display_name.is_none() {
                    m.display_name = r.display_name.clone();
                }
                m.context_window = m.context_window.or(r.context_window);
                m.first_seen_at = m.first_seen_at.min(r.first_seen_at);
                m.last_seen_at = m.last_seen_at.max(r.last_seen_at);
            }
            _ => out.push(r.clone()),
        }
    }
    out
}

/// Whether a subscription row may serve: its account is configured and its
/// provider has at least one enabled account. The discovering account
/// itself may since have been disabled: the model is still a subscription
/// model, so subscription wins over a paid API (M6).
fn subscription_row_serves(cfg: &RouterConfig, r: &DiscoveredModel) -> bool {
    cfg.account(&r.source_id)
        .is_some_and(|a| has_enabled_account(cfg, a.provider))
}

/// Prune stale rows and Claude Code picker aliases
/// ([`ModelCatalog::prune_passive_aliases`]) from storage and load the rest
/// into `catalog`. Returns how many rows were loaded. A failed alias prune
/// is logged and the restore goes on.
pub fn restore_catalog(
    cfg: &RouterConfig,
    db: &Database,
    catalog: &ModelCatalog,
    now: DateTime<Utc>,
) -> CoreResult<usize> {
    let cutoff = stale_cutoff(cfg, now);
    db.prune_discovered_models(cutoff)?;
    // A cleanup failure never blocks the restore: the aliases stay stored
    // (nothing serves them that full ids do not) until the next start.
    match catalog.prune_passive_aliases(cfg, db) {
        Ok(0) => {}
        Ok(removed) => tracing::info!(removed, "removed stored Claude Code model aliases"),
        Err(e) => tracing::warn!(error = %e, "could not remove stored Claude Code model aliases"),
    }
    let rows = db.list_discovered_models()?;
    let n = rows.len();
    catalog.upsert_models(rows);
    catalog.prune(cutoff);
    Ok(n)
}

/// Rows last seen before this are stale.
pub fn stale_cutoff(cfg: &RouterConfig, now: DateTime<Utc>) -> DateTime<Utc> {
    let secs = i64::try_from(cfg.catalog.stale_ttl_secs)
        .unwrap_or(i64::MAX)
        .min(86_400 * 3650);
    now - Duration::seconds(secs)
}

/// A name a wildcard may route: 1-128 bytes of `[A-Za-z0-9._:@+-]` and no
/// `..`. The name is client-chosen and reaches upstream URL paths and
/// harness commands, so nothing that could alter a path, query or fragment
/// (`/ ? # % \`, whitespace, control bytes) is allowed.
pub fn wildcard_model_name_ok(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= MAX_WILDCARD_MODEL_LEN
        && !model.contains("..")
        && model.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'@' | b'+' | b'-')
        })
}

/// The subscription provider a built-in wildcard would route `model` to
/// right now, if any: the same rule [`ModelCatalog::resolve_wildcard`]
/// applies (catalog and built-in wildcards on, a safe name, no custom
/// wildcard claiming it, the provider has an enabled account).
fn builtin_owner(cfg: &RouterConfig, model: &str) -> Option<SubscriptionProvider> {
    if !cfg.catalog.enabled || !cfg.catalog.wildcard_enabled || !wildcard_model_name_ok(model) {
        return None;
    }
    if cfg
        .catalog
        .wildcards
        .iter()
        .any(|w| glob_match(&w.pattern, model))
    {
        return None;
    }
    BUILTIN_WILDCARDS
        .iter()
        .find(|b| b.matches(model) && has_enabled_account(cfg, b.provider))
        .map(|b| b.provider)
}

fn has_enabled_account(cfg: &RouterConfig, provider: SubscriptionProvider) -> bool {
    cfg.accounts
        .iter()
        .any(|a| a.enabled && a.provider == provider)
}

fn subscription_tier(provider: SubscriptionProvider, model: &str) -> RouteTier {
    RouteTier {
        name: None,
        strategy: RoutingStrategy::OptimalDefault,
        target: TierTarget::SubscriptionPool {
            provider,
            accounts: Vec::new(),
            harness_model: Some(model.to_string()),
        },
    }
}

fn custom_wildcard_route(w: &WildcardRoute, model: &str) -> ResolvedRoute {
    let mut tiers = w.tiers.clone();
    for t in &mut tiers {
        if let TierTarget::SubscriptionPool { harness_model, .. } = &mut t.target
            && harness_model.is_none()
        {
            *harness_model = Some(model.to_string());
        }
    }
    ResolvedRoute {
        route: ModelRoute {
            model: model.to_string(),
            aliases: Vec::new(),
            display_name: None,
            context_window: None,
            image_generation: w.image_generation,
            efforts: Vec::new(),
            default_effort: None,
            speeds: Vec::new(),
            default_speed: None,
            input_modalities: None,
            tiers,
        },
        source: RouteSource::Wildcard {
            pattern: w.pattern.clone(),
            builtin: false,
        },
    }
}

/// The smaller of two known context windows: what every source can take.
fn smaller(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    a.into_iter().chain(b).min()
}

/// The route discovered rows synthesize for `model`, or `None` when no
/// active row from an enabled source may serve it, or the name was removed
/// from the shared list (`catalog.removed_models`).
fn discovered_route(
    cfg: &RouterConfig,
    model: &str,
    rows: &BTreeMap<SourceKey, DiscoveredModel>,
    now: DateTime<Utc>,
) -> Option<ResolvedRoute> {
    if !cfg.catalog.enabled || cfg.catalog.is_removed(model) {
        return None;
    }
    let cutoff = stale_cutoff(cfg, now);
    let active = merged_rows(rows, cutoff);

    // Subscription accounts first: their discovery wins outright.
    let mut by_provider: BTreeMap<SubscriptionProvider, Vec<String>> = BTreeMap::new();
    let mut sub_image = false;
    let mut sub_window = None;
    for r in active
        .iter()
        .filter(|r| r.source_kind == DiscoveredSourceKind::Subscription)
    {
        // The discovering account may since have been disabled: the model
        // still belongs to the provider, so while that provider has any
        // enabled account, subscription wins over a paid API (M6).
        if let Some(a) = cfg
            .account(&r.source_id)
            .filter(|a| has_enabled_account(cfg, a.provider))
        {
            by_provider
                .entry(a.provider)
                .or_default()
                .push(a.id.clone());
            sub_image |= r.image_generation;
            sub_window = smaller(sub_window, r.context_window);
        }
    }
    if !by_provider.is_empty() {
        // The provider a built-in wildcard gives this name to keeps it
        // first: another provider listing a foreign family's model (an
        // Antigravity list naming `claude-*`) must not take it from its
        // owner. The owner stays first whether or not it listed the name;
        // the other discovering providers follow as fallbacks.
        let owner = builtin_owner(cfg, model);
        let tiers = owner
            .into_iter()
            .chain(
                SubscriptionProvider::ALL
                    .iter()
                    .copied()
                    .filter(|p| Some(*p) != owner && by_provider.contains_key(p)),
            )
            .map(|p| subscription_tier(p, model))
            .collect();
        let mut sources: Vec<String> = by_provider.into_values().flatten().collect();
        sources.sort();
        sources.dedup();
        return Some(ResolvedRoute {
            route: ModelRoute {
                model: model.to_string(),
                aliases: Vec::new(),
                display_name: None,
                context_window: sub_window,
                image_generation: sub_image,
                efforts: Vec::new(),
                default_effort: None,
                speeds: Vec::new(),
                default_speed: None,
                input_modalities: None,
                tiers,
            },
            source: RouteSource::Discovered {
                source_kind: DiscoveredSourceKind::Subscription,
                sources,
            },
        });
    }

    // Opt-in API providers, by (priority, config order).
    let mut api: Vec<(i32, usize, String, bool)> = Vec::new();
    for (idx, p) in cfg.api_providers.iter().enumerate() {
        if !(p.enabled && p.discovery.enabled && p.discovery.accepts(model)) {
            continue;
        }
        let row = active
            .iter()
            .find(|r| r.source_kind == DiscoveredSourceKind::ApiProvider && r.source_id == p.id);
        if let Some(r) = row {
            api.push((p.priority, idx, p.id.clone(), r.image_generation));
        }
    }
    if api.is_empty() {
        return None;
    }
    api.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let image_generation = api.iter().any(|a| a.3);
    let providers: Vec<String> = api.into_iter().map(|a| a.2).collect();
    Some(ResolvedRoute {
        route: ModelRoute {
            model: model.to_string(),
            aliases: Vec::new(),
            display_name: None,
            context_window: None,
            image_generation,
            efforts: Vec::new(),
            default_effort: None,
            speeds: Vec::new(),
            default_speed: None,
            input_modalities: None,
            tiers: vec![RouteTier {
                name: None,
                strategy: RoutingStrategy::OptimalDefault,
                target: TierTarget::ApiProviderPool {
                    providers: providers.clone(),
                },
            }],
        },
        source: RouteSource::Discovered {
            source_kind: DiscoveredSourceKind::ApiProvider,
            sources: providers,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_removed_name_has_no_route_but_an_explicit_one() {
        let mut c = cfg();
        c.catalog.wildcards = vec![WildcardRoute {
            pattern: "house-*".into(),
            image_generation: false,
            tiers: vec![subscription_tier(SubscriptionProvider::Codex, "x")],
        }];
        let cat = ModelCatalog::new();
        let row = |k, s: &str, m: &str| DiscoveredEntry::new(m).into_row(k, s, t0());
        cat.upsert_models([
            row(DiscoveredSourceKind::Subscription, "cx-1", "gpt-9"),
            row(DiscoveredSourceKind::ApiProvider, "paid-a", "llama-9"),
            row(DiscoveredSourceKind::Subscription, "cc-1", "opus"),
        ]);
        // Discovered twice over, a built-in and a custom wildcard name.
        let names = ["gpt-9", "llama-9", "claude-unseen", "house-1"];
        for m in names {
            assert!(cat.resolve(&c, m, t0()).is_some(), "{m}");
        }
        let explicit = ["claude-opus-5-5", "opus"];
        c.catalog.removed_models = names
            .iter()
            .chain(&explicit)
            .map(|m| m.to_string())
            .collect();
        for m in names {
            assert!(cat.resolve_listed(&c, m, t0()).is_none(), "{m}");
            assert!(cat.resolve_wildcard(&c, m, t0()).is_none(), "{m}");
            assert!(cat.resolve(&c, m, t0()).is_none(), "{m}");
        }
        let listed = cat.effective_models(&c, t0());
        assert_eq!(listed.len(), 1);
        for m in explicit {
            let r = cat.resolve(&c, m, t0()).unwrap();
            assert_eq!(r.route.model, "claude-opus-5-5", "{m}");
        }
        // Exact names only.
        assert!(cat.resolve(&c, "house-10", t0()).is_some());
        assert!(cat.resolve(&c, "gpt-9-mini", t0()).is_some());
        // What a source listed still says so.
        let by = cat.listed_by(&c, t0(), |k, id| {
            k == DiscoveredSourceKind::Subscription && id == "cx-1"
        });
        assert_eq!(by.keys().collect::<Vec<_>>(), ["gpt-9"]);
    }

    #[test]
    fn effort_suffixes_are_stripped_once() {
        assert_eq!(effort_base("gemini-4-neon-xhigh"), "gemini-4-neon");
        assert_eq!(effort_base("gemini-4-neon-high"), "gemini-4-neon");
        assert_eq!(effort_base("ag/gemini-4-neon-minimal"), "ag/gemini-4-neon");
        assert_eq!(effort_base("gemini-4-neon"), "gemini-4-neon");
        assert_eq!(effort_base("high"), "high");
        assert_eq!(effort_base("gemini-4-neonhigh"), "gemini-4-neonhigh");
    }

    #[test]
    fn model_base_drops_either_effort_form_and_case() {
        assert_eq!(model_base(" GPT-X/High "), "gpt-x");
        assert_eq!(model_base("gemini-4-neon-xhigh"), "gemini-4-neon");
        assert_eq!(model_base("gpt-x/persistent"), "gpt-x");
        assert_eq!(model_base("org/model"), "org/model");
        assert_eq!(model_base("/high"), "/high");
        assert!(lists_model(["gpt-x"], "gpt-x/high"));
        assert!(lists_model(["gemini-4-neon-low"], "Gemini-4-Neon"));
        assert!(!lists_model(["gemini-4-neon"], "gemini-4-neonhigh"));
        assert!(!lists_model(std::iter::empty(), "gpt-x"));
    }

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn cfg() -> RouterConfig {
        RouterConfig::parse(
            r#"
            [[accounts]]
            id = "cc-1"
            provider = "claude_code"
            [[accounts]]
            id = "cx-1"
            provider = "codex"
            [[accounts]]
            id = "ag-1"
            provider = "antigravity"
            [[accounts]]
            id = "mu-off"
            provider = "muse"
            enabled = false

            [[api_providers]]
            id = "paid-b"
            dialect = "openai_chat"
            base_url = "https://b.example.invalid/v1"
            priority = 5
            [api_providers.discovery]
            enabled = true

            [[api_providers]]
            id = "paid-a"
            dialect = "openai_chat"
            base_url = "https://a.example.invalid/v1"
            priority = 1
            [api_providers.discovery]
            enabled = true
            exclude = ["*-preview"]

            [[api_providers]]
            id = "paid-off"
            dialect = "openai_chat"
            base_url = "https://c.example.invalid/v1"

            [[models]]
            model = "claude-opus-5-5"
            aliases = ["opus"]
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code" }
            "#,
        )
        .unwrap()
    }

    fn row(
        kind: DiscoveredSourceKind,
        src: &str,
        model: &str,
        at: DateTime<Utc>,
    ) -> DiscoveredModel {
        DiscoveredModel {
            source_kind: kind,
            source_id: src.into(),
            origin: Default::default(),
            model_id: model.into(),
            display_name: None,
            image_generation: false,
            efforts: Vec::new(),
            default_effort: None,
            speeds: Vec::new(),
            default_speed: None,
            context_window: None,
            first_seen_at: at,
            last_seen_at: at,
        }
    }

    use DiscoveredSourceKind::{ApiProvider as Api, Subscription as Sub};

    #[test]
    fn glob_matches_stars_case_insensitively_and_stays_linear() {
        for (p, t) in [
            ("gpt-*", "gpt-6"),
            ("gpt-*", "GPT-6.1-codex"),
            ("*", ""),
            ("*", "anything"),
            ("a*b*c", "aXXbYYc"),
            ("*-preview", "model-preview"),
            ("o1*", "o1"),
            ("exact", "EXACT"),
            ("**a", "a"),
        ] {
            assert!(glob_match(p, t), "{p} !~ {t}");
        }
        for (p, t) in [
            ("gpt-*", "gpt"),
            ("gpt-*", "xgpt-6"),
            ("a*b*c", "aXXbYY"),
            ("exact", "exact2"),
            ("", "x"),
            ("o1*", "o"),
        ] {
            assert!(!glob_match(p, t), "{p} ~ {t}");
        }
        // Pathological input that is exponential for naive backtracking.
        let pat = "*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*b";
        let text = "a".repeat(5000);
        let start = std::time::Instant::now();
        assert!(!glob_match(pat, &text));
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn explicit_routes_win_over_discovery_and_wildcards() {
        let c = cfg();
        let cat = ModelCatalog::new();
        cat.upsert_models([
            row(Api, "paid-a", "claude-opus-5-5", t0()),
            row(Api, "paid-a", "opus", t0()),
        ]);
        for name in ["claude-opus-5-5", "opus"] {
            let r = cat.resolve(&c, name, t0()).unwrap();
            assert_eq!(r.source, RouteSource::Explicit, "{name}");
            assert_eq!(r.route.model, "claude-opus-5-5");
        }
        let names: Vec<_> = cat
            .effective_models(&c, t0())
            .into_iter()
            .map(|r| r.route.model)
            .collect();
        assert_eq!(names, vec!["claude-opus-5-5"]);
    }

    #[test]
    fn subscription_discovery_wins_and_never_attaches_paid_api() {
        let c = cfg();
        let cat = ModelCatalog::new();
        cat.upsert_models([
            row(Api, "paid-a", "gpt-7", t0()),
            row(Sub, "cx-1", "gpt-7", t0()),
        ]);
        let r = cat.resolve(&c, "gpt-7", t0()).unwrap();
        assert_eq!(
            r.source,
            RouteSource::Discovered {
                source_kind: Sub,
                sources: vec!["cx-1".into()]
            }
        );
        assert_eq!(r.route.tiers.len(), 1);
        assert!(matches!(
            &r.route.tiers[0].target,
            TierTarget::SubscriptionPool { provider: SubscriptionProvider::Codex, accounts, harness_model: Some(h) }
                if accounts.is_empty() && h == "gpt-7"
        ));
        assert!(
            !r.route
                .tiers
                .iter()
                .any(|t| matches!(t.target, TierTarget::ApiProviderPool { .. }))
        );
    }

    #[test]
    fn subscription_tiers_follow_provider_priority_and_skip_disabled_accounts() {
        let mut c = cfg();
        let cat = ModelCatalog::new();
        cat.upsert_models([
            row(Sub, "ag-1", "shared", t0()),
            row(Sub, "cc-1", "shared", t0()),
            row(Sub, "mu-off", "muse-only", t0()),
            row(Sub, "gone", "ghost", t0()),
        ]);
        let r = cat.resolve(&c, "shared", t0()).unwrap();
        let providers: Vec<_> = r
            .route
            .tiers
            .iter()
            .map(|t| match &t.target {
                TierTarget::SubscriptionPool { provider, .. } => *provider,
                _ => panic!("api tier"),
            })
            .collect();
        assert_eq!(
            providers,
            vec![
                SubscriptionProvider::ClaudeCode,
                SubscriptionProvider::Antigravity
            ]
        );
        // A disabled or unknown account's discovery routes nothing.
        assert!(cat.resolve(&c, "ghost", t0()).is_none());
        assert!(cat.resolve_listed(&c, "muse-only", t0()).is_none());
        // Disabling the account takes the model away live.
        c.accounts.iter_mut().for_each(|a| a.enabled = false);
        assert!(cat.resolve_listed(&c, "shared", t0()).is_none());
    }

    #[test]
    fn api_discovery_is_opt_in_ordered_and_filtered_live() {
        let mut c = cfg();
        let cat = ModelCatalog::new();
        cat.upsert_models([
            row(Api, "paid-b", "llama-9", t0()),
            row(Api, "paid-a", "llama-9", t0()),
            row(Api, "paid-off", "llama-9", t0()),
            row(Api, "paid-off", "only-off", t0()),
            row(Api, "paid-a", "x-preview", t0()),
        ]);
        let r = cat.resolve(&c, "llama-9", t0()).unwrap();
        assert_eq!(
            r.route.tiers[0].target,
            TierTarget::ApiProviderPool {
                providers: vec!["paid-a".into(), "paid-b".into()]
            }
        );
        // `discovery.enabled = false` (the default) never routes.
        assert!(cat.resolve(&c, "only-off", t0()).is_none());
        // `exclude` applies.
        assert!(cat.resolve(&c, "x-preview", t0()).is_none());
        // Include / exclude and enabled apply live on the next config.
        c.api_providers[1].discovery.include = vec!["mistral-*".into()];
        let r = cat.resolve(&c, "llama-9", t0()).unwrap();
        assert_eq!(
            r.route.tiers[0].target,
            TierTarget::ApiProviderPool {
                providers: vec!["paid-b".into()]
            }
        );
        c.api_providers[0].discovery.enabled = false;
        assert!(cat.resolve_listed(&c, "llama-9", t0()).is_none());
        c.api_providers[0].discovery.enabled = true;
        c.api_providers[0].enabled = false;
        assert!(cat.resolve_listed(&c, "llama-9", t0()).is_none());
    }

    #[test]
    fn stale_models_age_out_and_catalog_switch_turns_everything_off() {
        let mut c = cfg();
        c.catalog.stale_ttl_secs = 3600;
        let cat = ModelCatalog::new();
        cat.upsert_models([row(Api, "paid-a", "llama-9", t0())]);
        assert!(
            cat.resolve(&c, "llama-9", t0() + Duration::minutes(59))
                .is_some()
        );
        assert!(
            cat.resolve(&c, "llama-9", t0() + Duration::minutes(61))
                .is_none()
        );
        assert_eq!(cat.effective_models(&c, t0() + Duration::hours(2)).len(), 1);
        assert_eq!(cat.prune(t0() + Duration::seconds(1)), 1);
        assert!(cat.discovered().is_empty());

        cat.upsert_models([row(Api, "paid-a", "llama-9", t0())]);
        c.catalog.enabled = false;
        assert!(cat.resolve(&c, "llama-9", t0()).is_none());
        assert!(cat.resolve(&c, "gpt-9", t0()).is_none());
        assert_eq!(cat.effective_models(&c, t0()).len(), 1);
        assert!(cat.active_wildcards(&c).is_empty());
    }

    #[test]
    fn builtin_wildcards_need_an_enabled_account_and_skip_image_models() {
        let c = cfg();
        let cat = ModelCatalog::new();
        for (model, provider) in [
            ("gpt-7", SubscriptionProvider::Codex),
            ("o3-pro", SubscriptionProvider::Codex),
            ("o4-mini", SubscriptionProvider::Codex),
            ("o1", SubscriptionProvider::Codex),
            ("codex-max", SubscriptionProvider::Codex),
            ("claude-fable-6", SubscriptionProvider::ClaudeCode),
            ("gemini-5-pro", SubscriptionProvider::Antigravity),
        ] {
            let r = cat.resolve(&c, model, t0()).unwrap();
            assert!(r.source.is_wildcard(), "{model}");
            assert_eq!(r.route.model, model);
            assert_eq!(
                r.route.tiers[0].target,
                TierTarget::SubscriptionPool {
                    provider,
                    accounts: Vec::new(),
                    harness_model: Some(model.into()),
                },
                "{model}"
            );
        }
        // Muse has only a disabled account.
        assert!(cat.resolve(&c, "muse-2", t0()).is_none());
        for img in [
            "gemini-imagen-4",
            "gemini-nano-banana-3",
            "gemini-4-flash-image",
        ] {
            assert!(cat.resolve(&c, img, t0()).is_none(), "{img}");
        }
        for bad in ["", "gpt- 7", "gpt-\n", &format!("gpt-{}", "x".repeat(200))] {
            assert!(cat.resolve(&c, bad, t0()).is_none(), "{bad:?}");
        }
        assert!(cat.resolve(&c, "llama-9", t0()).is_none());
        let mut off = cfg();
        off.catalog.wildcard_enabled = false;
        assert!(cat.resolve(&off, "gpt-7", t0()).is_none());
        // Wildcards are never part of a listing.
        assert!(
            cat.effective_models(&c, t0())
                .iter()
                .all(|r| !r.source.is_wildcard())
        );
        assert!(cat.resolve_listed(&c, "gpt-7", t0()).is_none());
    }

    #[test]
    fn wildcard_names_are_restricted_to_a_safe_charset() {
        let mut c = cfg();
        c.catalog.wildcards = vec![WildcardRoute {
            pattern: "x-*".into(),
            image_generation: false,
            tiers: vec![RouteTier {
                name: None,
                strategy: RoutingStrategy::OptimalDefault,
                target: TierTarget::ApiProviderPool {
                    providers: vec!["paid-a".into()],
                },
            }],
        }];
        c.validate().unwrap();
        let cat = ModelCatalog::new();
        for ok in [
            "gemini-5-pro",
            "gpt-7.1",
            "claude-opus-5@20261201",
            "gpt-7:ft+org_1",
            "x-a.b_c:d@e+f-g",
        ] {
            assert!(wildcard_model_name_ok(ok), "{ok}");
            assert!(cat.resolve(&c, ok, t0()).is_some(), "{ok}");
        }
        for bad in [
            "gemini-x/../../v1beta/cachedContents?",
            "gemini-x/y",
            "gemini-x?alt=sse",
            "gemini-x#frag",
            "gemini-x%2F..",
            "gemini-x\\y",
            "gemini-x..y",
            "x-..",
            "x-a/b",
            "x-a?b",
            "x-a#b",
            "x-a%41",
            "x-a b",
            "x-a\u{7f}",
            "x-\u{e9}",
        ] {
            assert!(!wildcard_model_name_ok(bad), "{bad:?}");
            assert!(cat.resolve(&c, bad, t0()).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn builtin_wildcard_prefixes_are_case_sensitive() {
        let c = cfg();
        let cat = ModelCatalog::new();
        for odd in [
            "Claude-Opus-5-5",
            "CLAUDE-x",
            "GPT-7",
            "Gpt-7",
            "O3-pro",
            "Gemini-5-pro",
            "Codex-max",
        ] {
            assert!(cat.resolve(&c, odd, t0()).is_none(), "{odd}");
        }
        // Image exclusions stay case-insensitive.
        assert!(cat.resolve(&c, "gemini-IMAGEN-4", t0()).is_none());
        assert!(cat.resolve(&c, "gemini-4-flash-Image", t0()).is_none());
        // Custom wildcards and discovery globs keep matching case-insensitively.
        assert!(glob_match("GPT-*", "gpt-7"));
        assert!(!glob_match_case_sensitive("GPT-*", "gpt-7"));
        assert!(glob_match_case_sensitive("gpt-*", "gpt-7"));
    }

    #[test]
    fn custom_wildcards_beat_builtins_and_fill_harness_model() {
        let mut c = cfg();
        c.catalog.wildcards = vec![WildcardRoute {
            pattern: "gpt-*-mini".into(),
            image_generation: false,
            tiers: vec![
                RouteTier {
                    name: None,
                    strategy: RoutingStrategy::StrictPriority,
                    target: TierTarget::SubscriptionPool {
                        provider: SubscriptionProvider::Codex,
                        accounts: vec!["cx-1".into()],
                        harness_model: None,
                    },
                },
                RouteTier {
                    name: None,
                    strategy: RoutingStrategy::OptimalDefault,
                    target: TierTarget::ApiProviderPool {
                        providers: vec!["paid-a".into()],
                    },
                },
            ],
        }];
        c.validate().unwrap();
        let cat = ModelCatalog::new();
        let r = cat.resolve(&c, "gpt-7-mini", t0()).unwrap();
        assert_eq!(
            r.source,
            RouteSource::Wildcard {
                pattern: "gpt-*-mini".into(),
                builtin: false
            }
        );
        assert_eq!(r.route.tiers.len(), 2);
        assert!(matches!(
            &r.route.tiers[0].target,
            TierTarget::SubscriptionPool { harness_model: Some(h), .. } if h == "gpt-7-mini"
        ));
        let r = cat.resolve(&c, "gpt-7", t0()).unwrap();
        assert_eq!(
            r.source,
            RouteSource::Wildcard {
                pattern: "gpt-*".into(),
                builtin: true
            }
        );
        let active = cat.active_wildcards(&c);
        assert_eq!(active[0].pattern, "gpt-*-mini");
        assert!(!active[0].builtin);
        assert!(active.iter().all(|w| w.pattern != "muse-*"));
    }

    #[test]
    fn negative_cache_blocks_wildcards_only_and_discovery_evicts() {
        let c = cfg();
        let cat = ModelCatalog::new();
        cat.record_negative("gpt-nope", t0(), 300);
        assert!(cat.resolve(&c, "gpt-nope", t0()).is_none());
        assert!(
            cat.resolve(&c, "gpt-nope", t0() + Duration::seconds(301))
                .is_some()
        );
        // TTL 0 records nothing.
        cat.record_negative("gpt-zero", t0(), 0);
        assert!(!cat.is_negative("gpt-zero", t0()));
        // Explicit routes ignore the negative cache.
        cat.record_negative("opus", t0(), 300);
        assert!(cat.resolve(&c, "opus", t0()).is_some());
        // Discovery evicts.
        cat.record_negative("gpt-new", t0(), 300);
        assert!(cat.is_negative("gpt-new", t0()));
        cat.replace_source(Sub, "cx-1", [row(Sub, "cx-1", "gpt-new", t0())]);
        assert!(!cat.is_negative("gpt-new", t0()));
        assert!(matches!(
            cat.resolve(&c, "gpt-new", t0()).unwrap().source,
            RouteSource::Discovered { .. }
        ));
        assert!(cat.evict_negative("opus"));
        assert!(!cat.evict_negative("opus"));
    }

    #[test]
    fn negative_cache_is_bounded() {
        let mut n = NegativeModelCache::new(3);
        n.insert("a", t0() + Duration::seconds(10), t0());
        n.insert("b", t0() + Duration::seconds(30), t0());
        n.insert("c", t0() + Duration::seconds(20), t0());
        n.insert("d", t0() + Duration::seconds(40), t0());
        assert_eq!(n.len(), 3);
        // The soonest-expiring entry went.
        assert!(!n.contains("a", t0()));
        assert!(n.contains("d", t0()));
        // Expired entries go first.
        n.insert(
            "e",
            t0() + Duration::seconds(100),
            t0() + Duration::seconds(25),
        );
        assert_eq!(n.len(), 3);
        assert!(!n.contains("c", t0() + Duration::seconds(25)));
        let cat = ModelCatalog::new();
        for i in 0..(NEGATIVE_CACHE_CAPACITY + 50) {
            cat.record_negative(&format!("gpt-{i}"), t0(), 300);
        }
        assert_eq!(cat.negative_len(), NEGATIVE_CACHE_CAPACITY);
    }

    #[test]
    fn replace_source_drops_unlisted_rows_and_keeps_first_seen() {
        let c = cfg();
        let cat = ModelCatalog::new();
        cat.replace_source(
            Api,
            "paid-a",
            [
                row(Api, "paid-a", "m1", t0()),
                row(Api, "paid-a", "m2", t0()),
            ],
        );
        cat.upsert_models([row(Api, "paid-b", "m2", t0())]);
        let later = t0() + Duration::minutes(5);
        cat.replace_source(Api, "paid-a", [row(Api, "paid-a", "m2", later)]);
        let rows = cat.discovered();
        assert_eq!(rows.len(), 2);
        let a = rows.iter().find(|r| r.source_id == "paid-a").unwrap();
        assert_eq!((a.first_seen_at, a.last_seen_at), (t0(), later));
        assert!(cat.resolve_listed(&c, "m1", later).is_none());
        assert_eq!(cat.remove_source(Api, "paid-b"), 1);
        assert_eq!(cat.discovered().len(), 1);
    }

    #[test]
    fn route_source_serializes_with_a_kind_tag() {
        let v = serde_json::to_value(RouteSource::Wildcard {
            pattern: "gpt-*".into(),
            builtin: true,
        })
        .unwrap();
        assert_eq!(v["kind"], "wildcard");
        let back: RouteSource = serde_json::from_value(v).unwrap();
        assert!(back.is_wildcard());
        assert_eq!(
            serde_json::to_value(RouteSource::Explicit).unwrap()["kind"],
            "explicit"
        );
    }

    #[test]
    fn restore_prunes_stale_rows_and_never_touches_the_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        let c = cfg();
        std::fs::write(&path, c.to_toml().unwrap()).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        let db = Database::open_in_memory().unwrap();
        let cat = ModelCatalog::new();
        cat.record_discovery(
            &db,
            Api,
            "paid-a",
            &[("llama-9".into(), Some("Llama 9".into()), false)],
            t0(),
        )
        .unwrap();
        cat.record_discovery(
            &db,
            Api,
            "paid-a",
            &[("old".into(), None, false)],
            t0() - Duration::days(3),
        )
        .unwrap();
        let fresh = ModelCatalog::new();
        let n = restore_catalog(&c, &db, &fresh, t0()).unwrap();
        assert_eq!(n, 1);
        let rows = fresh.discovered();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].display_name.as_deref(), Some("Llama 9"));
        assert!(fresh.resolve(&c, "llama-9", t0()).is_some());
        assert_eq!(db.list_discovered_models().unwrap().len(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn speeds_normalize_to_canonical_order_keeping_wire_values() {
        let t = SpeedTier::new;
        let raw = vec![
            t(" Fast ", " Priority "),
            t("standard", "default"),
            t("warp", "warp"),
            t("fast", "fast"),
            t("flex", "bad wire!"),
            t("flex", "flex"),
            t("ultrafast", ""),
            t("", "x"),
        ];
        assert_eq!(
            normalize_speeds(raw.clone()),
            vec![
                t("flex", "flex"),
                t("standard", "default"),
                t("fast", "priority"),
            ],
            "non-canonical speeds and bad wire values dropped; the first tier of a speed wins"
        );
        assert_eq!(
            CANONICAL_SPEEDS,
            ["flex", "standard", "fast", "ultrafast"],
            "slowest first"
        );
        let (speeds, def) = normalize_speed_pair(raw.clone(), Some(" FAST "));
        assert_eq!(speeds.len(), 3);
        assert_eq!(def.as_deref(), Some("fast"));
        assert_eq!(normalize_speed_pair(raw, Some("ultrafast")).1, None);
        assert_eq!(
            normalize_speed_pair(Vec::new(), Some("standard")),
            (Vec::new(), None),
            "with no speeds known there is no default (unknown, not standard)"
        );
        let row = DiscoveredEntry {
            speeds: vec![t("fast", "priority"), t("standard", "default")],
            default_speed: Some("Standard".into()),
            ..DiscoveredEntry::new("gpt-9")
        }
        .into_row(DiscoveredSourceKind::Subscription, "cx-1", t0());
        assert_eq!(
            row.speeds,
            vec![t("standard", "default"), t("fast", "priority")]
        );
        assert_eq!(row.default_speed.as_deref(), Some("standard"));
    }

    #[test]
    fn speed_request_value_omits_the_default_sentinel() {
        assert_eq!(SPEED_WIRE_DEFAULT, "default");
        assert_eq!(
            SpeedTier::new("standard", SPEED_WIRE_DEFAULT).request_value(),
            None,
            "standard is never sent: the request omits service_tier"
        );
        assert_eq!(
            SpeedTier::new("fast", "priority").request_value(),
            Some("priority")
        );
        assert_eq!(SpeedTier::new("flex", "flex").request_value(), Some("flex"));
    }

    #[test]
    fn a_passive_row_never_clears_polled_speeds() {
        let cat = ModelCatalog::new();
        let polled = DiscoveredEntry {
            speeds: vec![
                SpeedTier::new("standard", "default"),
                SpeedTier::new("fast", "priority"),
            ],
            default_speed: Some("standard".into()),
            ..DiscoveredEntry::new("gpt-9")
        }
        .into_row(DiscoveredSourceKind::Subscription, "cx-1", t0());
        cat.upsert_models([polled.clone()]);
        // A refresh of the same row bringing no speeds keeps them.
        cat.upsert_models_with(
            [DiscoveredModel {
                speeds: Vec::new(),
                default_speed: None,
                ..polled.clone()
            }],
            true,
        );
        let g = cat.discovered.read();
        let rows: Vec<&DiscoveredModel> = g["gpt-9"].values().collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].speeds, polled.speeds);
        assert_eq!(rows[0].default_speed.as_deref(), Some("standard"));
        drop(g);
        // A passive row of the same source (passive rows never list speeds)
        // leaves the poll's speeds on the merged row.
        cat.upsert_models([DiscoveredModel {
            origin: DiscoveredOrigin::Passive,
            speeds: Vec::new(),
            default_speed: None,
            ..polled.clone()
        }]);
        let merged = merged_rows(&cat.discovered.read()["gpt-9"], t0() - Duration::seconds(1));
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].speeds, polled.speeds);
    }

    #[test]
    fn efforts_normalize_to_canonical_order_then_ascii() {
        let raw = [
            " High ",
            "low",
            "zeta",
            "MAX",
            "medium",
            "low",
            "alpha",
            "",
            "bad effort",
            "x".repeat(33).as_str(),
            "persistent",
            "none",
            "xhigh",
            "minimal",
            "ultra",
        ]
        .map(String::from);
        assert_eq!(
            normalize_efforts(raw),
            vec![
                "none",
                "minimal",
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent",
                "alpha",
                "zeta"
            ]
        );
        assert_eq!(
            normalize_effort_pair([String::from("low"), String::from("high")], Some(" HIGH ")),
            (
                vec!["low".to_string(), "high".to_string()],
                Some("high".to_string())
            )
        );
        assert_eq!(
            normalize_effort_pair([String::from("low")], Some("max")).1,
            None,
            "a default outside the efforts is dropped"
        );
        assert_eq!(
            normalize_effort_pair(Vec::<String>::new(), Some("max"))
                .1
                .as_deref(),
            Some("max"),
            "a lone default is kept"
        );
        assert!(effort_token_ok("x_1-y"));
        assert!(!effort_token_ok("X"));
        assert!(!effort_token_ok(""));
    }

    #[test]
    fn disabled_discovering_account_still_wins_while_its_provider_has_another() {
        // M6: the account that listed the model was disabled later, but its
        // provider still has an enabled account: subscription wins over the
        // paid API that lists the same model.
        let c = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "cx-off"
            provider = "codex"
            enabled = false
            [[accounts]]
            id = "cx-on"
            provider = "codex"

            [[api_providers]]
            id = "paid"
            dialect = "openai_chat"
            base_url = "https://p.example.invalid/v1"
            [api_providers.discovery]
            enabled = true
            "#,
        )
        .unwrap();
        let cat = ModelCatalog::new();
        cat.upsert_models([
            row(Sub, "cx-off", "gpt-9", t0()),
            row(Api, "paid", "gpt-9", t0()),
        ]);
        let r = cat.resolve(&c, "gpt-9", t0()).unwrap();
        assert!(
            matches!(
                &r.source,
                RouteSource::Discovered {
                    source_kind: DiscoveredSourceKind::Subscription,
                    ..
                }
            ),
            "{r:?}"
        );
        assert!(r.route.tiers.iter().all(|t| matches!(
            t.target,
            TierTarget::SubscriptionPool {
                provider: SubscriptionProvider::Codex,
                ..
            }
        )));
        // With no enabled Codex account left, the paid API serves it.
        let mut off = c.clone();
        off.accounts.iter_mut().for_each(|a| a.enabled = false);
        let r = cat.resolve(&off, "gpt-9", t0()).unwrap();
        assert!(matches!(
            &r.source,
            RouteSource::Discovered {
                source_kind: DiscoveredSourceKind::ApiProvider,
                ..
            }
        ));
    }

    fn effort_row(
        kind: DiscoveredSourceKind,
        src: &str,
        model: &str,
        efforts: &[&str],
        def: Option<&str>,
    ) -> DiscoveredModel {
        DiscoveredModel {
            efforts: efforts.iter().map(|e| e.to_string()).collect(),
            default_effort: def.map(str::to_string),
            speeds: Vec::new(),
            default_speed: None,
            ..row(kind, src, model, t0())
        }
    }

    #[test]
    fn discovered_efforts_prefer_subscriptions_and_union_their_lists() {
        let c = cfg();
        let cat = ModelCatalog::new();
        cat.upsert_models([
            effort_row(Sub, "cx-1", "gpt-9", &["low", "high"], Some("high")),
            effort_row(Sub, "cc-1", "gpt-9", &["medium", "xhigh"], Some("medium")),
            effort_row(Api, "paid-a", "gpt-9", &["minimal", "max"], Some("max")),
            effort_row(Api, "paid-a", "llama-9", &["low", "medium"], Some("medium")),
            effort_row(Sub, "mu-off", "muse-9", &["high"], Some("high")),
            effort_row(Api, "paid-off", "off-9", &["low"], None),
        ]);
        let (e, d) = cat.discovered_efforts(&c, &["gpt-9"], t0());
        assert_eq!(e, vec!["low", "medium", "high", "xhigh"]);
        assert_eq!(
            d.as_deref(),
            Some("medium"),
            "first default by source order (cc-1)"
        );
        // API rows count when no subscription row advertises efforts.
        let (e, d) = cat.discovered_efforts(&c, &["llama-9"], t0());
        assert_eq!(e, vec!["low", "medium"]);
        assert_eq!(d.as_deref(), Some("medium"));
        // Alternate ids (harness / upstream) are searched too, once each.
        let (e, _) = cat.discovered_efforts(&c, &["nope", "llama-9", "llama-9"], t0());
        assert_eq!(e, vec!["low", "medium"]);
        // Sources that may not serve (a Muse provider with no enabled account,
        // a provider without discovery) and stale rows are ignored.
        assert!(cat.discovered_efforts(&c, &["muse-9"], t0()).0.is_empty());
        assert!(cat.discovered_efforts(&c, &["off-9"], t0()).0.is_empty());
        let late = t0() + Duration::days(30);
        assert!(cat.discovered_efforts(&c, &["gpt-9"], late).0.is_empty());
        let mut off = c.clone();
        off.catalog.enabled = false;
        assert!(cat.discovered_efforts(&off, &["gpt-9"], t0()).0.is_empty());
    }

    #[test]
    fn replace_discovery_persists_drops_unlisted_and_evicts_negatives() {
        let c = cfg();
        let db = Database::open_in_memory().unwrap();
        let cat = ModelCatalog::new();
        let entry = |id: &str| DiscoveredEntry::new(id);
        cat.replace_discovery(&db, Sub, "cx-1", vec![entry("gpt-a"), entry("gpt-b")], t0())
            .unwrap();
        cat.record_negative("gpt-c", t0(), 300);
        assert!(cat.is_negative("gpt-c", t0()));
        let n = cat
            .replace_discovery(
                &db,
                Sub,
                "cx-1",
                vec![
                    DiscoveredEntry {
                        efforts: vec!["HIGH".into(), "low".into()],
                        default_effort: Some("Low".into()),
                        speeds: Vec::new(),
                        default_speed: None,
                        ..entry("gpt-a")
                    },
                    entry("gpt-c"),
                    entry("gpt-c"),
                    entry(""),
                    entry("bad id"),
                    entry("../x"),
                ],
                t0(),
            )
            .unwrap();
        assert_eq!(n, 2, "empty, repeated and disallowed ids are dropped");
        assert!(
            !cat.is_negative("gpt-c", t0()),
            "a listed model leaves the negative cache"
        );
        let mem: Vec<_> = cat.discovered().into_iter().map(|r| r.model_id).collect();
        assert_eq!(mem, vec!["gpt-a", "gpt-c"]);
        let stored = db.list_discovered_models().unwrap();
        assert_eq!(stored.len(), 2);
        let a = stored.iter().find(|r| r.model_id == "gpt-a").unwrap();
        assert_eq!(a.efforts, vec!["low", "high"]);
        assert_eq!(a.default_effort.as_deref(), Some("low"));
        assert!(cat.resolve(&c, "gpt-c", t0()).is_some());
        assert!(cat.resolve_listed(&c, "gpt-b", t0()).is_none());
        // Passive upserts add without removing.
        cat.upsert_discovery(&db, Sub, "cx-1", vec![entry("gpt-d")], t0())
            .unwrap();
        assert_eq!(db.list_discovered_models().unwrap().len(), 3);
        assert_eq!(cat.discovered_model_count(), 3);
    }

    #[test]
    fn discovered_ids_are_bounded_to_a_safe_charset() {
        for ok in ["gpt-9", "openai/gpt-9", "models/gemini-9:latest", "a@b+c"] {
            assert!(discovered_model_id_ok(ok), "{ok}");
        }
        let long = "m".repeat(MAX_DISCOVERED_MODEL_LEN + 1);
        for bad in [
            "",
            "a b",
            "a\tb",
            "a?b",
            "a#b",
            "a%2fb",
            "../x",
            "a\\b",
            "\"q\"",
            long.as_str(),
            "modèle",
        ] {
            assert!(!discovered_model_id_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn shared_mask_hides_names_longest_first() {
        assert_eq!(
            mask_model_ids(
                "Model GPT-Quota-Max not found; gpt-quota",
                &["gpt-quota", "gpt-quota-max"]
            ),
            "model <model> not found; <model>"
        );
        assert_eq!(mask_model_ids("x", &[""]), "x");
    }

    fn passive(row: DiscoveredModel) -> DiscoveredModel {
        DiscoveredModel {
            origin: DiscoveredOrigin::Passive,
            ..row
        }
    }

    fn tier_providers(r: &ResolvedRoute) -> Vec<SubscriptionProvider> {
        r.route
            .tiers
            .iter()
            .map(|t| match &t.target {
                TierTarget::SubscriptionPool { provider, .. } => *provider,
                _ => panic!("api tier"),
            })
            .collect()
    }

    #[test]
    fn claude_code_passive_ids_must_be_full_claude_ids() {
        use SubscriptionProvider::{Antigravity, ClaudeCode, Codex, Muse};
        for id in [
            "opus",
            "Sonnet",
            "haiku",
            "fable",
            "opus[1m]",
            "sonnet[1m]",
            "opusplan",
            "claude",
            "Claude",
            "claude_opus",
            "xclaude-opus",
            "",
        ] {
            assert!(!passive_model_id_ok(ClaudeCode, id), "{id}");
        }
        for id in [
            "claude-opus-5-5",
            "claude-sonnet-5-5/high",
            "Claude-Haiku-5-5",
            "CLAUDE-fable-5-2",
        ] {
            assert!(passive_model_id_ok(ClaudeCode, id), "{id}");
        }
        for (p, id) in [
            (Codex, "gpt-9-codex"),
            (Codex, "opus"),
            (Antigravity, "gemini-4-neon"),
            (Antigravity, "sonnet"),
            (Muse, "muse-1"),
        ] {
            assert!(passive_model_id_ok(p, id), "{p:?} {id}");
        }
    }

    #[test]
    fn restore_drops_stored_claude_code_passive_aliases_only() {
        let c = cfg();
        let db = Database::open_in_memory().unwrap();
        let now = t0() + Duration::minutes(1);
        db.upsert_discovered_models(&[
            passive(row(Sub, "cc-1", "opus", t0())),
            passive(row(Sub, "cc-1", "opus[1m]", t0())),
            passive(row(Sub, "cc-1", "claude-opus-5-5", t0())),
            // The same alias as a poll row, another provider's passive row,
            // an API provider's row and a row of an account no longer
            // configured all stay.
            row(Sub, "cc-1", "sonnet", t0()),
            passive(row(Sub, "cx-1", "opus", t0())),
            passive(row(Api, "paid-a", "haiku", t0())),
            passive(row(Sub, "cc-gone", "haiku", t0())),
        ])
        .unwrap();
        let keys = |rows: Vec<DiscoveredModel>| {
            let mut k: Vec<(String, String, &'static str)> = rows
                .into_iter()
                .map(|r| (r.source_id, r.model_id, r.origin.as_str()))
                .collect();
            k.sort();
            k
        };
        let want = vec![
            ("cc-1".to_string(), "claude-opus-5-5".to_string(), "passive"),
            ("cc-1".into(), "sonnet".into(), "poll"),
            ("cc-gone".into(), "haiku".into(), "passive"),
            ("cx-1".into(), "opus".into(), "passive"),
            ("paid-a".into(), "haiku".into(), "passive"),
        ];
        let cat = ModelCatalog::new();
        assert_eq!(restore_catalog(&c, &db, &cat, now).unwrap(), 5);
        assert_eq!(keys(db.list_discovered_models().unwrap()), want);
        assert_eq!(keys(cat.discovered()), want);
        // Idempotent, and it also clears rows already in memory.
        cat.upsert_models([passive(row(Sub, "cc-1", "haiku", t0()))]);
        db.upsert_discovered_models(&[passive(row(Sub, "cc-1", "haiku", t0()))])
            .unwrap();
        assert_eq!(cat.prune_passive_aliases(&c, &db).unwrap(), 1);
        assert_eq!(cat.prune_passive_aliases(&c, &db).unwrap(), 0);
        assert_eq!(keys(db.list_discovered_models().unwrap()), want);
        assert_eq!(keys(cat.discovered()), want);
    }

    #[test]
    fn a_failed_alias_prune_never_blocks_the_restore() {
        let c = cfg();
        let db = Database::open_in_memory().unwrap();
        let now = t0() + Duration::minutes(1);
        db.upsert_discovered_models(&[
            passive(row(Sub, "cc-1", "opus", t0())),
            passive(row(Sub, "cc-1", "claude-opus-5-5", t0())),
            row(Sub, "cx-1", "gpt-9-codex", t0()),
        ])
        .unwrap();
        // Every delete from the table fails, as a locked database would.
        db.with(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER no_delete BEFORE DELETE ON discovered_models \
                 BEGIN SELECT RAISE(ABORT, 'database is locked'); END;",
            )
        })
        .unwrap();
        let cat = ModelCatalog::new();
        assert!(cat.prune_passive_aliases(&c, &db).is_err());
        // The restore still loads every stored row; the alias stays until a
        // later start removes it.
        assert_eq!(restore_catalog(&c, &db, &cat, now).unwrap(), 3);
        assert_eq!(cat.discovered().len(), 3);
    }

    #[test]
    fn poll_metadata_wins_over_passive_capture_and_polls_keep_passive_rows() {
        let c = cfg();
        let db = Database::open_in_memory().unwrap();
        let cat = ModelCatalog::new();
        let poll = |cat: &ModelCatalog| {
            cat.replace_discovery(
                &db,
                Sub,
                "cx-1",
                vec![DiscoveredEntry {
                    model_id: "gpt-9-codex".into(),
                    display_name: Some("GPT-9 Codex".into()),
                    efforts: ["low", "medium", "high", "xhigh"].map(String::from).into(),
                    default_effort: Some("medium".into()),
                    speeds: Vec::new(),
                    default_speed: None,
                    ..DiscoveredEntry::default()
                }],
                t0(),
            )
            .unwrap()
        };
        assert_eq!(poll(&cat), 1);
        // The next session/new offers a subset of efforts, no default, no
        // name, plus an id the poll never lists.
        let offered = vec![
            DiscoveredEntry {
                model_id: "gpt-9-codex".into(),
                efforts: ["low", "medium", "high"].map(String::from).into(),
                ..DiscoveredEntry::default()
            },
            DiscoveredEntry {
                model_id: "gpt-9-codex-alias".into(),
                efforts: vec!["high".into()],
                ..DiscoveredEntry::default()
            },
        ];
        assert_eq!(
            cat.upsert_discovery(&db, Sub, "cx-1", offered, t0())
                .unwrap(),
            2
        );
        let want = (
            ["low", "medium", "high", "xhigh"]
                .map(String::from)
                .to_vec(),
            Some("medium".to_string()),
        );
        assert_eq!(cat.discovered_efforts(&c, &["gpt-9-codex"], t0()), want);
        // Passive-only metadata still counts where the poll has none.
        assert_eq!(
            cat.discovered_efforts(&c, &["gpt-9-codex-alias"], t0()),
            (vec!["high".to_string()], None)
        );
        // A later poll that does not list the alias keeps it routing.
        assert_eq!(poll(&cat), 1);
        assert!(cat.resolve_listed(&c, "gpt-9-codex-alias", t0()).is_some());
        assert_eq!(cat.discovered_efforts(&c, &["gpt-9-codex"], t0()), want);
        // One route per model, one source per account (not per origin).
        let r = cat.resolve_listed(&c, "gpt-9-codex", t0()).unwrap();
        assert_eq!(
            r.source,
            RouteSource::Discovered {
                source_kind: Sub,
                sources: vec!["cx-1".into()]
            }
        );
        assert_eq!(r.route.tiers.len(), 1);
        // Storage holds the same rows; a restart restores both origins.
        let stored = db.list_discovered_models().unwrap();
        assert_eq!(stored.len(), 3, "{stored:?}");
        let restored = ModelCatalog::new();
        restore_catalog(&c, &db, &restored, t0()).unwrap();
        assert_eq!(restored.discovered().len(), 3);
        assert_eq!(
            restored.discovered_efforts(&c, &["gpt-9-codex"], t0()),
            want
        );
        // Forgetting the source drops both origins everywhere.
        assert_eq!(cat.forget_source(&db, Sub, "cx-1").unwrap(), 3);
        assert!(cat.discovered().is_empty());
        assert!(db.list_discovered_models().unwrap().is_empty());
    }

    #[test]
    fn a_stale_poll_row_yields_to_a_fresh_passive_one() {
        let c = cfg();
        let cat = ModelCatalog::new();
        let old = t0() - Duration::seconds(c.catalog.stale_ttl_secs as i64 + 60);
        cat.upsert_models([
            effort_row(Sub, "cx-1", "gpt-9", &["low", "high"], Some("high")),
            passive(row(Sub, "cx-1", "gpt-9", t0())),
        ]);
        // Make the poll row stale.
        cat.upsert_models([DiscoveredModel {
            first_seen_at: old,
            last_seen_at: old,
            ..effort_row(Sub, "cx-1", "gpt-9", &["low", "high"], Some("high"))
        }]);
        assert!(cat.resolve_listed(&c, "gpt-9", t0()).is_some());
        assert_eq!(
            cat.discovered_efforts(&c, &["gpt-9"], t0()),
            (Vec::new(), None),
            "stale poll metadata is not served"
        );
    }

    #[test]
    fn listings_with_no_usable_id_change_nothing() {
        let db = Database::open_in_memory().unwrap();
        let cat = ModelCatalog::new();
        cat.replace_discovery(
            &db,
            Api,
            "paid-a",
            vec![DiscoveredEntry::new("llama-9")],
            t0(),
        )
        .unwrap();
        for garbage in [
            vec![],
            vec![DiscoveredEntry::new("bad id"), DiscoveredEntry::new("../x")],
        ] {
            assert_eq!(
                cat.replace_discovery(&db, Api, "paid-a", garbage.clone(), t0())
                    .unwrap(),
                0
            );
            assert_eq!(
                cat.upsert_discovery(&db, Api, "paid-a", garbage, t0())
                    .unwrap(),
                0
            );
        }
        assert_eq!(cat.discovered().len(), 1);
        assert_eq!(db.list_discovered_models().unwrap().len(), 1);
    }

    #[test]
    fn builtin_wildcard_owner_stays_first_when_another_harness_lists_its_family() {
        let mut c = cfg();
        let cat = ModelCatalog::new();
        // Antigravity's list names an undated Claude id and a GPT id that
        // Claude Code's and Codex's own lists do not.
        cat.upsert_models([
            row(Sub, "ag-1", "claude-opus-9", t0()),
            row(Sub, "ag-1", "gpt-9-sol", t0()),
            row(Sub, "ag-1", "gemini-9-pro", t0()),
            row(Sub, "ag-1", "claude-both", t0()),
            row(Sub, "cc-1", "claude-both", t0()),
        ]);
        let claude = cat.resolve(&c, "claude-opus-9", t0()).unwrap();
        assert_eq!(
            tier_providers(&claude),
            vec![
                SubscriptionProvider::ClaudeCode,
                SubscriptionProvider::Antigravity
            ]
        );
        assert!(claude.route.tiers.iter().all(|t| matches!(
            &t.target,
            TierTarget::SubscriptionPool { harness_model: Some(h), .. } if h == "claude-opus-9"
        )));
        assert_eq!(
            claude.source,
            RouteSource::Discovered {
                source_kind: Sub,
                sources: vec!["ag-1".into()]
            }
        );
        assert_eq!(
            tier_providers(&cat.resolve(&c, "gpt-9-sol", t0()).unwrap()),
            vec![
                SubscriptionProvider::Codex,
                SubscriptionProvider::Antigravity
            ]
        );
        // Its own family, or the owner listing it too: unchanged.
        assert_eq!(
            tier_providers(&cat.resolve(&c, "gemini-9-pro", t0()).unwrap()),
            vec![SubscriptionProvider::Antigravity]
        );
        assert_eq!(
            tier_providers(&cat.resolve(&c, "claude-both", t0()).unwrap()),
            vec![
                SubscriptionProvider::ClaudeCode,
                SubscriptionProvider::Antigravity
            ]
        );
        // A custom wildcard claiming the name, built-in wildcards off, or
        // no enabled owner account: the discovering provider alone.
        let mut custom = c.clone();
        custom.catalog.wildcards.push(
            toml::from_str(
                "pattern = \"claude-opus-*\"\n[[tiers]]\ntarget = { kind = \"subscription_pool\", provider = \"antigravity\" }",
            )
            .unwrap(),
        );
        assert_eq!(
            tier_providers(&cat.resolve(&custom, "claude-opus-9", t0()).unwrap()),
            vec![SubscriptionProvider::Antigravity]
        );
        c.catalog.wildcard_enabled = false;
        assert_eq!(
            tier_providers(&cat.resolve(&c, "claude-opus-9", t0()).unwrap()),
            vec![SubscriptionProvider::Antigravity]
        );
        c.catalog.wildcard_enabled = true;
        for a in c.accounts.iter_mut().filter(|a| a.id == "cc-1") {
            a.enabled = false;
        }
        assert_eq!(
            tier_providers(&cat.resolve(&c, "claude-opus-9", t0()).unwrap()),
            vec![SubscriptionProvider::Antigravity]
        );
    }

    #[test]
    fn builtin_owner_is_first_even_when_it_lists_the_model_too() {
        let mut c = cfg();
        for a in c.accounts.iter_mut().filter(|a| a.id == "mu-off") {
            a.enabled = true;
        }
        let cat = ModelCatalog::new();
        // `ALL` order would put Codex before Antigravity and Antigravity
        // before Muse; the built-in owner of the family leads instead.
        cat.upsert_models([
            row(Sub, "cx-1", "gemini-9-pro", t0()),
            row(Sub, "ag-1", "gemini-9-pro", t0()),
            row(Sub, "ag-1", "muse-9", t0()),
            row(Sub, "mu-off", "muse-9", t0()),
        ]);
        assert_eq!(
            tier_providers(&cat.resolve(&c, "gemini-9-pro", t0()).unwrap()),
            vec![
                SubscriptionProvider::Antigravity,
                SubscriptionProvider::Codex
            ]
        );
        assert_eq!(
            tier_providers(&cat.resolve(&c, "muse-9", t0()).unwrap()),
            vec![
                SubscriptionProvider::Muse,
                SubscriptionProvider::Antigravity
            ]
        );
    }

    #[test]
    fn display_names_are_trimmed_stripped_and_capped() {
        assert_eq!(clean_display_name(None), None);
        assert_eq!(clean_display_name(Some("  \t ".into())), None);
        assert_eq!(
            clean_display_name(Some(" GPT\u{0}-9\n Codex \u{202E}\u{200B}".into())).as_deref(),
            Some("GPT-9 Codex")
        );
        assert_eq!(
            clean_display_name(Some(
                "Gem\u{00AD}ini\u{061C} 9\u{180E}\u{2028}\u{2029} Pro\u{E0001}\u{E0041}\u{E007F}"
                    .into()
            ))
            .as_deref(),
            Some("Gemini 9 Pro")
        );
        let long = "é".repeat(MAX_DISPLAY_NAME_CHARS + 50);
        let capped = clean_display_name(Some(long)).unwrap();
        assert_eq!(capped.chars().count(), MAX_DISPLAY_NAME_CHARS);
        let row = DiscoveredEntry {
            model_id: "m".into(),
            display_name: Some("\u{1b}[31mRed\u{1b}[0m".into()),
            ..DiscoveredEntry::default()
        }
        .into_row(Api, "paid-a", t0());
        assert_eq!(row.display_name.as_deref(), Some("[31mRed[0m"));
        assert_eq!(row.origin, DiscoveredOrigin::Poll);
    }

    #[test]
    fn harness_speed_refusals_hide_a_speed_until_they_expire() {
        let b = HarnessSpeedBoard::new();
        let now = Utc::now();
        let offer = |speeds: &[&str], d: &str| HarnessSpeeds {
            speeds: speeds.iter().map(|s| s.to_string()).collect(),
            default_speed: Some(d.to_string()),
        };
        b.record("cc", "m", Some(offer(&["standard", "fast"], "fast")));
        assert_eq!(
            b.offered("cc", "m", now),
            Some(offer(&["standard", "fast"], "fast"))
        );
        // Standard and unknown names are never noted.
        b.refuse("cc", "m", "standard", now + Duration::minutes(5));
        b.refuse("cc", "m", "turbo", now + Duration::minutes(5));
        assert!(!b.refused("cc", "m", "fast", now));
        b.refuse("cc", "m", "fast", now + Duration::minutes(5));
        assert!(b.refused("cc", "m", "fast", now));
        assert!(
            b.refused("cc", "m", "ultrafast", now),
            "faster is refused too"
        );
        assert!(!b.refused("cc", "m", "standard", now));
        assert!(!b.refused("cc", "m", "flex", now));
        assert!(!b.refused("cc", "other", "fast", now), "per route");
        assert!(!b.refused("cx", "m", "fast", now), "per account");
        // Nothing beyond standard is left: no offer.
        assert_eq!(b.offered("cc", "m", now), None);
        // A faster refusal keeps the slower note.
        b.refuse("cc", "m", "ultrafast", now + Duration::minutes(10));
        assert!(b.refused("cc", "m", "fast", now));
        // Expired: offered again, and the note is gone.
        let later = now + Duration::minutes(11);
        assert!(!b.refused("cc", "m", "fast", later));
        assert_eq!(
            b.offered("cc", "m", later),
            Some(offer(&["standard", "fast"], "fast"))
        );
        // A dropped default reads standard.
        b.record(
            "cx",
            "m",
            Some(offer(&["standard", "fast", "ultrafast"], "ultrafast")),
        );
        b.refuse("cx", "m", "ultrafast", now + Duration::minutes(5));
        assert_eq!(
            b.offered("cx", "m", now),
            Some(offer(&["standard", "fast"], "standard"))
        );
    }
}
