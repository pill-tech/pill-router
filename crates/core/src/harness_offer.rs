//! Explicit routes asking a subscription pool for a harness model that no
//! member account lists.
//!
//! An explicit `[[models]]` route is operator intent, so it is never hidden,
//! dropped or rerouted here. This only finds the tiers worth a warning: a
//! `subscription_pool` tier with a `harness_model` that none of its enabled
//! member accounts lists in its fresh discovered rows (seen within
//! `catalog.stale_ttl_secs`, the same window routing uses).
//!
//! Silence is the answer when nothing can be concluded: a tier whose
//! members have no fresh listing at all (never polled, discovery off, rows
//! gone stale) is not reported, because "not listed" would be a guess.

use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

use crate::catalog::{DiscoveredModel, DiscoveredSourceKind, stale_cutoff};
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

/// Every explicit route tier in `cfg` whose `harness_model` no enabled
/// member account lists in its fresh rows of `rows` (any origin, poll or
/// passive). Tiers whose members have no fresh rows at all are left out.
/// Only explicit routes are checked: discovered routes come from listings
/// and wildcard routes are built per request.
pub fn unlisted_harness_models<'a>(
    cfg: &RouterConfig,
    rows: impl IntoIterator<Item = &'a DiscoveredModel>,
    now: DateTime<Utc>,
) -> Vec<UnlistedHarnessModel> {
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
    let mut out = Vec::new();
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
            if lists.is_empty() || lists.iter().any(|m| m.contains(harness_model.as_str())) {
                continue;
            }
            out.push(UnlistedHarnessModel {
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
            target = { kind = "subscription_pool", provider = "claude_code", harness_model = "opus-x" }
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "codex", harness_model = "gpt-y" }
            "#,
        )
        .unwrap();
        let rows = [row("cc-1", "opus-x", t0()), row("cx-1", "gpt-z", t0())];
        let got = unlisted_harness_models(&c, &rows, t0());
        assert_eq!(got.len(), 1);
        assert_eq!(
            (got[0].tier, got[0].provider, got[0].harness_model.as_str()),
            (1, SubscriptionProvider::Codex, "gpt-y")
        );
    }
}
