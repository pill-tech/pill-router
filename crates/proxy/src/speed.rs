//! Speed tiers on the data plane.
//!
//! A client asks for a speed in its own wire's field: OpenAI chat and
//! responses `service_tier` (`priority` reads as `fast`, `default` as
//! `standard`, and the canonical names are taken as they are), Anthropic
//! `speed`. Anything else there (`auto`, an unknown token, another type)
//! is no speed request at all, and the body is left exactly as sent.
//!
//! A requested speed is canonical ([`CANONICAL_SPEEDS`]) from then on. Each
//! attempt maps it onto its upstream's own field:
//!
//! - Codex HTTP OAuth: the tier the account's catalog row lists, sent
//!   through [`SpeedTier::request_value`] (standard omits `service_tier`).
//!   A speed the row does not list runs at standard. With no row, the
//!   OpenAI defaults below apply.
//! - OpenAI chat and responses: `service_tier` (`flex`, `priority` for
//!   fast; standard omits it). Ultrafast has no OpenAI value and runs at
//!   standard.
//! - Anthropic: `speed: "fast"` plus the `fast-mode-2026-02-01` beta
//!   (still accepted by the models that no longer need it); standard omits
//!   `speed`. Flex and ultrafast run at standard.
//! - Gemini and harness (ACP) targets carry no speed: standard.
//!
//! The router never picks a speed of its own: with no speed requested, no
//! speed field is added or changed, and a requested standard is sent as no
//! field at all.

use pill_router_core::ApiDialect;
use pill_router_core::catalog::{CANONICAL_SPEEDS, SpeedTier};
use serde_json::{Value, json};

/// Reply header: the speed a reply actually ran at (only when the request
/// asked for one).
pub const HEADER_SPEED: &str = "x-pill-router-speed";
/// `x-pill-router-route-switch-reason` value when a reply ran at another
/// speed than the one requested.
pub const SPEED_DOWNGRADED: &str = "speed_downgraded";
/// The Anthropic beta that enables `speed: "fast"` on research-preview
/// models; models out of preview accept it too.
pub const ANTHROPIC_FAST_MODE_BETA: &str = "fast-mode-2026-02-01";
/// The canonical standard speed.
pub const STANDARD: &str = "standard";

/// Anthropic models with fast mode generally available (Claude API, 2026-12):
/// these ids and their dated snapshots (`<id>-<digits>`).
pub const ANTHROPIC_FAST_MODE_MODELS: [&str; 3] =
    ["claude-fable-5-2", "claude-mythos-5-2", "claude-opus-5-5"];

/// Whether `model` is one of [`ANTHROPIC_FAST_MODE_MODELS`] (or a dated
/// snapshot of one).
pub fn anthropic_fast_mode(model: &str) -> bool {
    ANTHROPIC_FAST_MODE_MODELS.iter().any(|m| {
        model == *m
            || model
                .strip_prefix(m)
                .and_then(|r| r.strip_prefix('-'))
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn canonical(t: &str) -> Option<&'static str> {
    CANONICAL_SPEEDS.iter().copied().find(|c| *c == t)
}

/// Rank of a canonical speed, slowest first.
pub fn rank(speed: &str) -> Option<usize> {
    CANONICAL_SPEEDS.iter().position(|c| *c == speed)
}

/// The canonical speed an OpenAI `service_tier` value names, if any.
pub fn speed_of_service_tier(v: &str) -> Option<&'static str> {
    match v.trim().to_ascii_lowercase().as_str() {
        "priority" => Some("fast"),
        "default" => Some(STANDARD),
        other => canonical(other),
    }
}

/// The speed field of a `dialect` body, if it has one.
fn speed_field(dialect: ApiDialect) -> Option<&'static str> {
    match dialect {
        ApiDialect::OpenaiChat | ApiDialect::OpenaiResponses => Some("service_tier"),
        ApiDialect::AnthropicMessages => Some("speed"),
        ApiDialect::GeminiNative => None,
    }
}

/// The canonical speed the client asked for in its own wire's field;
/// `None` when it asked for none it could name.
pub fn requested_speed(client: ApiDialect, body: &Value) -> Option<&'static str> {
    let raw = body.get(speed_field(client)?)?.as_str()?;
    match client {
        ApiDialect::AnthropicMessages => canonical(&raw.trim().to_ascii_lowercase()),
        _ => speed_of_service_tier(raw),
    }
}

/// What one attempt sends for a requested speed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeedPick {
    /// The canonical speed the attempt runs at.
    pub used: &'static str,
    /// The value for the upstream's speed field; `None` leaves the field out.
    pub wire: Option<String>,
}

impl SpeedPick {
    fn standard() -> Self {
        Self {
            used: STANDARD,
            wire: None,
        }
    }
}

/// The upstream value for `speed` on `dialect` with no catalog data:
/// `None` when the dialect cannot carry it, `Some(None)` to leave the field
/// out (standard), else `Some(Some(value))`.
fn default_wire(dialect: ApiDialect, speed: &str) -> Option<Option<&'static str>> {
    if speed == STANDARD {
        return Some(None);
    }
    match (dialect, speed) {
        (ApiDialect::OpenaiChat | ApiDialect::OpenaiResponses, "flex") => Some(Some("flex")),
        (ApiDialect::OpenaiChat | ApiDialect::OpenaiResponses, "fast") => Some(Some("priority")),
        (ApiDialect::AnthropicMessages, "fast") => Some(Some("fast")),
        _ => None,
    }
}

/// What an attempt on an upstream of `dialect` (`None`: a harness) sends
/// for `requested`. `tiers`: the serving account's own catalog tiers, when
/// it lists any; a speed they do not list runs at standard.
pub fn pick(
    requested: &'static str,
    dialect: Option<ApiDialect>,
    tiers: Option<&[SpeedTier]>,
) -> SpeedPick {
    let Some(dialect) = dialect else {
        return SpeedPick::standard();
    };
    if requested == STANDARD {
        return SpeedPick::standard();
    }
    if let Some(tiers) = tiers.filter(|t| !t.is_empty()) {
        return match tiers.iter().find(|t| t.speed == requested) {
            Some(t) => match t.request_value() {
                Some(w) => SpeedPick {
                    used: requested,
                    wire: Some(w.to_string()),
                },
                None => SpeedPick::standard(),
            },
            None => SpeedPick::standard(),
        };
    }
    match default_wire(dialect, requested) {
        Some(Some(w)) => SpeedPick {
            used: requested,
            wire: Some(w.to_string()),
        },
        _ => SpeedPick::standard(),
    }
}

/// Set `dialect`'s speed field in `body` to `wire`, or remove it when
/// `wire` is `None`. Only that one field is touched (Anthropic's own
/// `service_tier`, a capacity setting, is never changed).
pub fn set_speed_field(body: &mut Value, dialect: ApiDialect, wire: Option<&str>) {
    let (Some(field), Some(o)) = (speed_field(dialect), body.as_object_mut()) else {
        return;
    };
    match wire {
        Some(w) => {
            o.insert(field.into(), json!(w));
        }
        None => {
            o.remove(field);
        }
    }
}

/// Whether an attempt on `dialect` sending `wire` needs the Anthropic fast
/// mode beta.
pub fn needs_fast_beta(dialect: ApiDialect, wire: Option<&str>) -> bool {
    dialect == ApiDialect::AnthropicMessages && wire == Some("fast")
}

/// `betas` (a comma-separated `anthropic-beta` value) with
/// [`ANTHROPIC_FAST_MODE_BETA`] added once.
pub fn with_fast_beta(betas: Option<&str>) -> String {
    let betas = betas.map(str::trim).filter(|b| !b.is_empty());
    match betas {
        Some(b)
            if b.split(',')
                .any(|t| t.trim().eq_ignore_ascii_case(ANTHROPIC_FAST_MODE_BETA)) =>
        {
            b.to_string()
        }
        Some(b) => format!("{b},{ANTHROPIC_FAST_MODE_BETA}"),
        None => ANTHROPIC_FAST_MODE_BETA.to_string(),
    }
}

/// Add the fast mode beta to the `anthropic-beta` header of `headers`
/// (adding the header when missing).
pub fn add_fast_beta_header(headers: &mut Vec<(String, String)>) {
    match headers
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
    {
        Some((_, v)) => *v = with_fast_beta(Some(v)),
        None => headers.push(("anthropic-beta".into(), with_fast_beta(None))),
    }
}

/// Whether an upstream error text is about the speed tier: the only 400s
/// that get the one retry at standard.
pub fn names_speed(error_text: &str) -> bool {
    let t = error_text.to_ascii_lowercase();
    [
        "service_tier",
        "service tier",
        "speed",
        "fast mode",
        "fast-mode",
        "fast_mode",
        "priority",
        "flex",
        "ultrafast",
    ]
    .iter()
    .any(|k| t.contains(k))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::catalog::SPEED_WIRE_DEFAULT;

    #[test]
    fn requested_speed_reads_each_wire_field() {
        let chat = ApiDialect::OpenaiChat;
        let resp = ApiDialect::OpenaiResponses;
        let anth = ApiDialect::AnthropicMessages;
        for (d, body, want) in [
            (chat, json!({"service_tier": "priority"}), Some("fast")),
            (resp, json!({"service_tier": "fast"}), Some("fast")),
            (resp, json!({"service_tier": "Default"}), Some("standard")),
            (resp, json!({"service_tier": "standard"}), Some("standard")),
            (resp, json!({"service_tier": "flex"}), Some("flex")),
            (
                resp,
                json!({"service_tier": "ultrafast"}),
                Some("ultrafast"),
            ),
            (resp, json!({"service_tier": "auto"}), None),
            (resp, json!({"service_tier": 3}), None),
            (resp, json!({"speed": "fast"}), None),
            (anth, json!({"speed": "fast"}), Some("fast")),
            (anth, json!({"speed": "standard"}), Some("standard")),
            // Anthropic's `service_tier` is a capacity setting, not a speed.
            (anth, json!({"service_tier": "priority"}), None),
            (anth, json!({"speed": "priority"}), None),
            (
                ApiDialect::GeminiNative,
                json!({"service_tier": "priority"}),
                None,
            ),
            (resp, json!({}), None),
        ] {
            assert_eq!(requested_speed(d, &body), want, "{d:?} {body}");
        }
    }

    #[test]
    fn pick_maps_each_upstream_and_never_sends_standard() {
        let resp = Some(ApiDialect::OpenaiResponses);
        let anth = Some(ApiDialect::AnthropicMessages);
        let p = |r, d, t: Option<&[SpeedTier]>| {
            let s = pick(r, d, t);
            (s.used, s.wire)
        };
        assert_eq!(p("fast", resp, None), ("fast", Some("priority".into())));
        assert_eq!(p("flex", resp, None), ("flex", Some("flex".into())));
        assert_eq!(p("ultrafast", resp, None), ("standard", None));
        assert_eq!(p("standard", resp, None), ("standard", None));
        assert_eq!(p("fast", anth, None), ("fast", Some("fast".into())));
        assert_eq!(p("flex", anth, None), ("standard", None));
        assert_eq!(
            p("fast", Some(ApiDialect::GeminiNative), None),
            ("standard", None)
        );
        assert_eq!(p("fast", None, None), ("standard", None));
        // A catalog's own tiers decide, through `request_value`.
        let tiers = [
            SpeedTier::new("standard", SPEED_WIRE_DEFAULT),
            SpeedTier::new("fast", "priority"),
            SpeedTier::new("ultrafast", "ultrafast"),
        ];
        assert_eq!(
            p("ultrafast", resp, Some(&tiers)),
            ("ultrafast", Some("ultrafast".into()))
        );
        assert_eq!(
            p("fast", resp, Some(&tiers)),
            ("fast", Some("priority".into()))
        );
        assert_eq!(p("flex", resp, Some(&tiers)), ("standard", None));
        // A tier whose wire is the sentinel is never sent.
        let odd = [SpeedTier::new("fast", SPEED_WIRE_DEFAULT)];
        assert_eq!(p("fast", resp, Some(&odd)), ("standard", None));
        // An empty list is unknown: the defaults apply.
        assert_eq!(
            p("fast", resp, Some(&[])),
            ("fast", Some("priority".into()))
        );
    }

    #[test]
    fn set_speed_field_touches_only_the_dialects_field() {
        let mut b = json!({"service_tier": "priority", "speed": "fast"});
        set_speed_field(&mut b, ApiDialect::OpenaiResponses, None);
        assert_eq!(b, json!({"speed": "fast"}));
        set_speed_field(&mut b, ApiDialect::AnthropicMessages, None);
        assert_eq!(b, json!({}));
        set_speed_field(&mut b, ApiDialect::OpenaiChat, Some("flex"));
        assert_eq!(b, json!({"service_tier": "flex"}));
        let mut a = json!({"service_tier": "auto"});
        set_speed_field(&mut a, ApiDialect::AnthropicMessages, Some("fast"));
        assert_eq!(a, json!({"service_tier": "auto", "speed": "fast"}));
        let mut g = json!({"x": 1});
        set_speed_field(&mut g, ApiDialect::GeminiNative, Some("fast"));
        assert_eq!(g, json!({"x": 1}));
    }

    #[test]
    fn fast_beta_is_added_once() {
        assert_eq!(with_fast_beta(None), ANTHROPIC_FAST_MODE_BETA);
        assert_eq!(with_fast_beta(Some("  ")), ANTHROPIC_FAST_MODE_BETA);
        assert_eq!(
            with_fast_beta(Some("oauth-2025-04-20")),
            format!("oauth-2025-04-20,{ANTHROPIC_FAST_MODE_BETA}")
        );
        let both = format!("a, {ANTHROPIC_FAST_MODE_BETA}");
        assert_eq!(with_fast_beta(Some(&both)), both);
        let mut h = vec![("Anthropic-Beta".to_string(), "x".to_string())];
        add_fast_beta_header(&mut h);
        add_fast_beta_header(&mut h);
        assert_eq!(
            h,
            vec![(
                "Anthropic-Beta".into(),
                format!("x,{ANTHROPIC_FAST_MODE_BETA}")
            )]
        );
        let mut none: Vec<(String, String)> = Vec::new();
        add_fast_beta_header(&mut none);
        assert_eq!(none[0].1, ANTHROPIC_FAST_MODE_BETA);
        assert!(needs_fast_beta(ApiDialect::AnthropicMessages, Some("fast")));
        assert!(!needs_fast_beta(ApiDialect::AnthropicMessages, None));
        assert!(!needs_fast_beta(ApiDialect::OpenaiResponses, Some("fast")));
    }

    #[test]
    fn fast_mode_models_and_speed_errors() {
        assert!(anthropic_fast_mode("claude-opus-5-5"));
        assert!(anthropic_fast_mode("claude-fable-5-2-20261109"));
        assert!(!anthropic_fast_mode("claude-opus-5-5-x"));
        assert!(!anthropic_fast_mode("claude-opus-5"));
        assert!(!anthropic_fast_mode("claude-opus-5-50"));
        assert!(names_speed(
            r#"{"error":{"message":"Unsupported service_tier: priority"}}"#
        ));
        assert!(names_speed("fast mode is not available for this model"));
        assert!(!names_speed(
            r#"{"error":{"message":"max_tokens too large"}}"#
        ));
        assert_eq!(speed_of_service_tier("PRIORITY"), Some("fast"));
        assert_eq!(speed_of_service_tier("auto"), None);
        assert_eq!(rank("fast"), Some(2));
    }
}
