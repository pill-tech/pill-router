//! Explicit routes asking a subscription pool for a harness model that no
//! member account lists.
//!
//! An explicit `[[models]]` route is operator intent, so it is never hidden,
//! dropped or rerouted here. This only finds the tiers worth a warning: a
//! `subscription_pool` tier with a `harness_model` that none of its enabled
//! member accounts lists in its fresh discovered rows (seen within
//! `catalog.stale_ttl_secs`, the same window routing uses).
//!
//! A listed id counts when it names the same model the way routing and the
//! probe read it ([`lists_model`]): case aside, and with or without an
//! effort as a `/<effort>` or `-<effort>` suffix. Other aliases a harness
//! accepts without listing them are not resolved, so a tier asking for one
//! may warn although it routes (Claude Code's short names are the exception,
//! see below).
//!
//! Silence is the answer when nothing can be concluded: with the model
//! catalog off (`catalog.enabled = false`) nothing is checked, and a tier
//! whose members have no fresh listing at all (never polled, rows gone
//! stale) is not reported, because "not listed" would be a guess. Nor is a
//! tier whose `harness_model` fails
//! [`passive_model_id_ok`](crate::catalog::passive_model_id_ok) for its
//! provider (a Claude Code alias such as `opus`): such ids are never stored,
//! so they can never be listed. The first counts as unchecked, the second as
//! an alias. The cost: a misspelt non-`claude-*` Claude Code harness model
//! goes unflagged.

use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

use crate::catalog::{
    DiscoveredModel, DiscoveredSourceKind, lists_model, passive_model_id_ok, stale_cutoff,
};
use crate::config::RouterConfig;
use crate::provider::SubscriptionProvider;
use crate::routing::TierTarget;

/// One explicit route tier whose harness model no member account lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnlistedHarnessModel {
    /// The route's canonical model name.
    pub model: String,
    /// The tier's position in the route, 0-based.
    pub tier: usize,
    pub provider: SubscriptionProvider,
    pub harness_model: String,
    /// Enabled member accounts with a fresh model list (none lists it).
    pub checked: usize,
    /// Enabled member accounts in the tier.
    pub members: usize,
}

/// What [`check_harness_models`] found across the explicit routes'
/// `subscription_pool` tiers that set a `harness_model`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HarnessModelCheck {
    /// Checked tiers whose harness model no fresh list offers.
    pub unlisted: Vec<UnlistedHarnessModel>,
    /// Tiers with at least one enabled member holding a fresh list
    /// (`unlisted` included).
    pub checked: usize,
    /// Tiers none of whose enabled members holds a fresh list: nothing to
    /// conclude, so never in `unlisted`.
    pub unchecked: usize,
    /// Tiers whose harness model can never be listed, fresh list or not
    /// ([`passive_model_id_ok`] fails, e.g. a Claude Code alias such as
    /// `opus`): never in `unlisted`, and not counted in `unchecked`.
    pub aliases: usize,
}

/// Every explicit route tier in `cfg` whose `harness_model` no enabled
/// member account lists in its fresh rows of `rows` (any origin, poll or
/// passive), plus how many such tiers could and could not be checked.
/// Everything is zero with the model catalog off. Only explicit routes are
/// checked: discovered routes come from listings and wildcard routes are
/// built per request.
pub fn check_harness_models<'a>(
    cfg: &RouterConfig,
    rows: impl IntoIterator<Item = &'a DiscoveredModel>,
    now: DateTime<Utc>,
) -> HarnessModelCheck {
    let mut out = HarnessModelCheck::default();
    if !cfg.catalog.enabled {
        return out;
    }
    let cutoff = stale_cutoff(cfg, now);
    let mut listed: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for r in rows {
        if r.source_kind == DiscoveredSourceKind::Subscription && r.last_seen_at >= cutoff {
            listed
                .entry(r.source_id.as_str())
                .or_default()
                .insert(r.model_id.as_str());
        }
    }
    for route in &cfg.models {
        for (tier, t) in route.tiers.iter().enumerate() {
            let TierTarget::SubscriptionPool {
                provider,
                accounts,
                harness_model: Some(harness_model),
            } = &t.target
            else {
                continue;
            };
            // An id the provider's passive capture never stores (a Claude
            // Code picker alias such as `opus`) cannot show up in any list,
            // so "not listed" would be a false warning: nothing to conclude.
            if !passive_model_id_ok(*provider, harness_model) {
                out.aliases += 1;
                continue;
            }
            let members: Vec<&str> = cfg
                .accounts
                .iter()
                .filter(|a| {
                    a.enabled
                        && a.provider == *provider
                        && (accounts.is_empty() || accounts.iter().any(|id| id == &a.id))
                })
                .map(|a| a.id.as_str())
                .collect();
            let lists: Vec<&BTreeSet<&str>> =
                members.iter().filter_map(|id| listed.get(id)).collect();
            if lists.is_empty() {
                out.unchecked += 1;
                continue;
            }
            out.checked += 1;
            if lists
                .iter()
                .any(|m| lists_model(m.iter().copied(), harness_model))
            {
                continue;
            }
            out.unlisted.push(UnlistedHarnessModel {
                model: route.model.clone(),
                tier,
                provider: *provider,
                harness_model: harness_model.clone(),
                checked: lists.len(),
                members: members.len(),
            });
        }
    }
    out
}

/// The tiers of [`check_harness_models`] worth a warning: a fresh list
/// exists among the tier's enabled members, and none of them offers its
/// `harness_model`. Empty with the model catalog off.
pub fn unlisted_harness_models<'a>(
    cfg: &RouterConfig,
    rows: impl IntoIterator<Item = &'a DiscoveredModel>,
    now: DateTime<Utc>,
) -> Vec<UnlistedHarnessModel> {
    check_harness_models(cfg, rows, now).unlisted
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn cfg() -> RouterConfig {
        RouterConfig::parse(
            r#"
            [catalog]
            stale_ttl_secs = 3600

            [[accounts]]
            id = "ag-1"
            provider = "antigravity"
            [[accounts]]
            id = "ag-2"
            provider = "antigravity"
            [[accounts]]
            id = "ag-off"
            provider = "antigravity"
            enabled = false
            [[accounts]]
            id = "cc-1"
            provider = "claude_code"

            [[models]]
            model = "flash-high"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "antigravity", harness_model = "gemini-flash-high" }

            [[models]]
            model = "opus"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code" }

            [[models]]
            model = "pinned"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "antigravity", accounts = ["ag-2"], harness_model = "gemini-pro" }
            "#,
        )
        .unwrap()
    }

    fn row(src: &str, model: &str, at: DateTime<Utc>) -> DiscoveredModel {
        DiscoveredModel {
            source_kind: DiscoveredSourceKind::Subscription,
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

    fn stale() -> DateTime<Utc> {
        t0() - Duration::seconds(3600 + 60)
    }

    #[test]
    fn a_member_listing_the_harness_model_is_no_warning() {
        let rows = [
            row("ag-1", "gemini-pro", t0()),
            row("ag-2", "gemini-flash-high", t0()),
            row("ag-2", "gemini-pro", t0()),
        ];
        assert!(unlisted_harness_models(&cfg(), &rows, t0()).is_empty());
    }

    #[test]
    fn no_member_listing_it_warns_with_route_tier_and_pool() {
        let rows = [
            row("ag-1", "gemini-pro", t0()),
            // A fresh list that leaves it out, and one that only had it
            // before going stale: still not listed.
            row("ag-2", "gemini-pro", t0()),
            row("ag-2", "gemini-flash-high", stale()),
        ];
        let got = unlisted_harness_models(&cfg(), &rows, t0());
        assert_eq!(
            got,
            vec![UnlistedHarnessModel {
                model: "flash-high".into(),
                tier: 0,
                provider: SubscriptionProvider::Antigravity,
                harness_model: "gemini-flash-high".into(),
                checked: 2,
                members: 2,
            }]
        );
    }

    #[test]
    fn stale_or_absent_lists_for_every_member_stay_silent() {
        assert!(unlisted_harness_models(&cfg(), &[], t0()).is_empty());
        let rows = [
            row("ag-1", "gemini-pro", stale()),
            row("ag-2", "x", stale()),
        ];
        assert!(unlisted_harness_models(&cfg(), &rows, t0()).is_empty());
    }

    #[test]
    fn members_without_a_fresh_list_count_as_unchecked() {
        let rows = [row("ag-1", "gemini-pro", t0())];
        let got = unlisted_harness_models(&cfg(), &rows, t0());
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].checked, got[0].members), (1, 2));
    }

    #[test]
    fn only_the_tiers_own_enabled_members_count() {
        // A disabled account or one outside a pinned tier listing the model
        // does not make it listed; a pinned tier with no fresh list of its
        // own stays silent.
        let rows = [
            row("ag-off", "gemini-flash-high", t0()),
            row("ag-1", "gemini-pro", t0()),
            row("cc-1", "gemini-flash-high", t0()),
        ];
        let got = unlisted_harness_models(&cfg(), &rows, t0());
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].model, "flash-high");
        assert_eq!(got[0].members, 2);

        let rows = [row("ag-2", "gemini-flash-high", t0())];
        let got = unlisted_harness_models(&cfg(), &rows, t0());
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].model.as_str(), got[0].checked), ("pinned", 1));
    }

    #[test]
    fn tiers_without_a_harness_model_or_off_a_subscription_pool_are_skipped() {
        let c = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "cc-1"
            provider = "claude_code"
            [[api_providers]]
            id = "paid"
            dialect = "openai_chat"
            base_url = "https://a.example.invalid/v1"

            [[models]]
            model = "opus"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code" }
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["paid"] }
            "#,
        )
        .unwrap();
        let mut api = row("paid", "other", t0());
        api.source_kind = DiscoveredSourceKind::ApiProvider;
        let rows = [row("cc-1", "something-else", t0()), api];
        assert!(unlisted_harness_models(&c, &rows, t0()).is_empty());
    }

    #[test]
    fn a_claude_code_alias_harness_model_counts_as_an_alias_never_unlisted() {
        let c = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "cc-1"
            provider = "claude_code"

            [[models]]
            model = "opus"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code", harness_model = "opus" }

            [[models]]
            model = "typo"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code", harness_model = "claude-nonexistent-9" }
            "#,
        )
        .unwrap();
        // Only full ids are stored for Claude Code, so `opus` can never be
        // listed: no warning, and it counts as an alias, not as unchecked
        // (the list is fresh). A full id nobody lists is still flagged.
        let rows = [
            row("cc-1", "claude-opus-5-5", t0()),
            row("cc-1", "claude-sonnet-5-6", t0()),
        ];
        let got = check_harness_models(&c, &rows, t0());
        assert_eq!(
            (got.checked, got.unchecked, got.aliases),
            (1, 0, 1),
            "{got:?}"
        );
        assert_eq!(got.unlisted.len(), 1, "{got:?}");
        assert_eq!(
            (
                got.unlisted[0].model.as_str(),
                got.unlisted[0].harness_model.as_str()
            ),
            ("typo", "claude-nonexistent-9")
        );

        // With no fresh list, the full id is unchecked and the alias is still
        // an alias.
        let got = check_harness_models(&c, &[], t0());
        assert_eq!(
            (got.checked, got.unchecked, got.aliases),
            (0, 1, 1),
            "{got:?}"
        );
        assert!(got.unlisted.is_empty(), "{got:?}");
    }

    #[test]
    fn later_tiers_report_their_own_index() {
        let c = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "cc-1"
            provider = "claude_code"
            [[accounts]]
            id = "cx-1"
            provider = "codex"

            [[models]]
            model = "mixed"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code", harness_model = "claude-opus-x" }
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "codex", harness_model = "gpt-y" }
            "#,
        )
        .unwrap();
        let rows = [
            row("cc-1", "claude-opus-x", t0()),
            row("cx-1", "gpt-z", t0()),
        ];
        let got = unlisted_harness_models(&c, &rows, t0());
        assert_eq!(got.len(), 1);
        assert_eq!(
            (got[0].tier, got[0].provider, got[0].harness_model.as_str()),
            (1, SubscriptionProvider::Codex, "gpt-y")
        );
    }

    #[test]
    fn effort_forms_and_case_count_as_listed() {
        let c = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "cx-1"
            provider = "codex"
            [[accounts]]
            id = "ag-1"
            provider = "antigravity"

            [[models]]
            model = "codex-high"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "codex", harness_model = "gpt-x/high" }

            [[models]]
            model = "neon-high"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "antigravity", harness_model = "gemini-4-neon-high" }

            [[models]]
            model = "carbon"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "antigravity", harness_model = "Gemini-4-Carbon" }

            [[models]]
            model = "lite"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "antigravity", harness_model = "gemini-4-lite" }
            "#,
        )
        .unwrap();
        // Codex efforts are folded apart before storage (`gpt-x` plus its
        // efforts); Antigravity lists a variant of the base; case differs.
        let rows = [
            row("cx-1", "gpt-x", t0()),
            row("ag-1", "gemini-4-neon-low", t0()),
            row("ag-1", "gemini-4-carbon", t0()),
            row("ag-1", "gemini-4-litehigh", t0()),
        ];
        let got = unlisted_harness_models(&c, &rows, t0());
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].model, "lite");

        // The other way round: a listed `/effort` id or `-effort` variant
        // offers the bare harness model.
        let c = RouterConfig::parse(
            r#"
            [[accounts]]
            id = "cx-1"
            provider = "codex"
            [[accounts]]
            id = "ag-1"
            provider = "antigravity"

            [[models]]
            model = "codex"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "codex", harness_model = "gpt-x" }

            [[models]]
            model = "neon"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "antigravity", harness_model = "gemini-4-neon" }
            "#,
        )
        .unwrap();
        let rows = [
            row("cx-1", "GPT-X/medium", t0()),
            row("ag-1", "gemini-4-neon-xhigh", t0()),
        ];
        assert!(unlisted_harness_models(&c, &rows, t0()).is_empty());
    }

    #[test]
    fn the_catalog_off_checks_nothing() {
        let mut c = cfg();
        c.catalog.enabled = false;
        let rows = [row("ag-1", "gemini-pro", t0()), row("ag-2", "x", t0())];
        assert!(unlisted_harness_models(&c, &rows, t0()).is_empty());
        assert_eq!(
            check_harness_models(&c, &rows, t0()),
            HarnessModelCheck::default()
        );
    }

    #[test]
    fn a_list_seen_exactly_at_the_cutoff_is_fresh() {
        let at = t0() - Duration::seconds(3600);
        let rows = [row("ag-1", "gemini-pro", at)];
        let got = unlisted_harness_models(&cfg(), &rows, t0());
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].model.as_str(), got[0].checked), ("flash-high", 1));

        let rows = [row("ag-1", "gemini-pro", at - Duration::seconds(1))];
        assert!(unlisted_harness_models(&cfg(), &rows, t0()).is_empty());
    }

    #[test]
    fn tiers_are_counted_checked_or_unchecked() {
        // Two tiers set a harness model: `flash-high` (ag-1, ag-2) and
        // `pinned` (ag-2 only).
        let got = check_harness_models(&cfg(), &[], t0());
        assert_eq!((got.checked, got.unchecked), (0, 2));
        assert!(got.unlisted.is_empty());

        let rows = [row("ag-1", "gemini-flash-high", t0())];
        let got = check_harness_models(&cfg(), &rows, t0());
        assert_eq!((got.checked, got.unchecked), (1, 1));
        assert!(got.unlisted.is_empty());

        let rows = [row("ag-2", "gemini-pro", t0())];
        let got = check_harness_models(&cfg(), &rows, t0());
        assert_eq!((got.checked, got.unchecked), (2, 0));
        assert_eq!(got.unlisted.len(), 1);
        assert_eq!(got.unlisted[0].model, "flash-high");
    }
}
