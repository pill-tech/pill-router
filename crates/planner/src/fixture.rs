//! A deterministic planner fixture of a large mixed fleet, for performance and
//! golden-output tests (feature `fixture`; never in a release build).
//!
//! [`fleet`] builds 124 accounts: 95 Claude Code (Pro, Max 5x and Max 20x,
//! each with a Fable lane), 5 Codex (one disabled) and 24 Antigravity (11
//! Ultra, 13 Workspace seats, one disabled). Claude accounts carry Fable
//! launch resets and some full resets, Codex accounts week restarts; the
//! last 30 days hold hourly usage rollups per account and model, and every
//! account has a calibration history. A simple linear congruential
//! generator keeps it identical across runs and machines.

use chrono::{DateTime, Duration, Utc};

use pill_router_core::config::AccountConfig;
use pill_router_core::grants::{BankedGrant, GrantClears, GrantScope};
use pill_router_core::provider::SubscriptionProvider;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::usage::UsageRollup;

use crate::calibration::{CalibrationSample, WindowKind, tier_key};
use crate::types::PlannerInput;

/// Fixed clock of the fixture.
pub fn fixture_now() -> DateTime<Utc> {
    "2026-12-21T20:00:00Z".parse().expect("valid time")
}

/// The fixture's account mix.
#[derive(Debug, Clone, Copy)]
pub struct FleetShape {
    pub claude: usize,
    pub codex: usize,
    pub antigravity_ultra: usize,
    pub antigravity_workspace: usize,
    /// Days of hourly usage rollups.
    pub usage_days: i64,
    /// Calibration history readings per account and window.
    pub history_per_window: usize,
}

impl Default for FleetShape {
    /// A large mixed fleet: 95 + 5 + 11 + 13 = 124 accounts.
    fn default() -> Self {
        Self {
            claude: 95,
            codex: 5,
            antigravity_ultra: 11,
            antigravity_workspace: 13,
            usage_days: 30,
            history_per_window: 24,
        }
    }
}

/// Deterministic pseudo-random numbers (64-bit LCG, top bits).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    /// Uniform in `[0, 1)`.
    fn unit(&mut self) -> f64 {
        (self.next() % 1_000_000) as f64 / 1_000_000.0
    }

    /// Uniform in `lo..hi` (integers).
    fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + (self.next() % (hi - lo).max(1) as u64) as i64
    }
}

/// One account's static description.
pub struct FixtureAccount {
    pub config: AccountConfig,
    pub quota: AccountQuota,
    pub grants: Vec<BankedGrant>,
    /// Models it serves and their mean USD per active hour.
    pub models: Vec<(&'static str, f64)>,
}

fn account(id: String, provider: SubscriptionProvider, tier: &str, enabled: bool) -> AccountConfig {
    AccountConfig {
        label: format!("{id} label"),
        id,
        provider,
        enabled,
        http_oauth_enabled: false,
        plan_tier: tier.into(),
        priority: 0,
        weight: 1,
    }
}

fn bucket(
    kind: BucketKind,
    scope: Option<&str>,
    used: f64,
    reset_at: DateTime<Utc>,
) -> QuotaBucket {
    let key = match scope {
        Some(s) => BucketKey::scoped(kind, s),
        None => BucketKey::new(kind),
    };
    QuotaBucket::new(key, used, Some(reset_at))
}

fn grant(id: String, account: &str, provider: SubscriptionProvider) -> BankedGrant {
    BankedGrant {
        id,
        account_id: account.into(),
        provider,
        label: "reset".into(),
        scope: GrantScope::AllModels,
        clears: vec![GrantClears::FiveHour, GrantClears::SevenDay],
        gives_back_weekly: false,
        restarts_week: false,
        requires_limit: false,
        starts_at: None,
        expires_at: None,
        cooldown_until: None,
        usable_now: true,
        paused: false,
        unavailable_reason: None,
        resets_left: 1,
    }
}

/// The accounts of `shape` as of `now`, deterministic for `seed`.
pub fn fleet_accounts(shape: FleetShape, seed: u64, now: DateTime<Utc>) -> Vec<FixtureAccount> {
    let mut rng = Lcg(seed);
    let mut out = Vec::new();
    let cc = SubscriptionProvider::ClaudeCode;
    for i in 0..shape.claude {
        let id = format!("cc-{i:03}");
        let tier = ["pro", "max_5x", "max_20x", "max_20x"][i % 4];
        let mut q = AccountQuota::new(id.clone(), cc, now);
        let week_used = (rng.unit() * 110.0).min(100.0);
        let week_reset = now + Duration::hours(rng.range(2, 167));
        q.upsert_bucket(bucket(
            BucketKind::FiveHour,
            None,
            (rng.unit() * 120.0).min(100.0),
            now + Duration::minutes(rng.range(10, 299)),
        ));
        q.upsert_bucket(bucket(BucketKind::SevenDay, None, week_used, week_reset));
        let mut fable = bucket(
            BucketKind::ScopedWeekly,
            Some("fable"),
            (rng.unit() * 110.0).min(100.0),
            week_reset,
        );
        fable.allowance_of_weekly = Some(0.5);
        q.upsert_bucket(fable);
        let mut grants = Vec::new();
        // Most accounts hold their Fable launch reset.
        if i % 5 != 4 {
            let mut g = grant(format!("{id}:launch-fable"), &id, cc);
            g.label = "New model launch: one Fable reset".into();
            g.scope = GrantScope::Scoped("fable".into());
            g.clears = vec![GrantClears::FiveHour, GrantClears::ScopedWeekly];
            g.gives_back_weekly = true;
            if i % 7 == 0 {
                g.expires_at = Some(now + Duration::hours(rng.range(30, 300)));
            }
            grants.push(g);
        }
        // Some hold a full reset too.
        if i % 6 == 0 {
            let mut g = grant(format!("{id}:reset"), &id, cc);
            g.expires_at = Some(now + Duration::hours(rng.range(48, 600)));
            grants.push(g);
        }
        out.push(FixtureAccount {
            config: account(id, cc, tier, true),
            quota: q,
            grants,
            models: vec![
                ("claude-opus-5-5", 1.2 + rng.unit() * 2.0),
                ("claude-sonnet-5-6", 0.3 + rng.unit()),
                ("claude-fable-5-2", 0.5 + rng.unit() * 1.5),
            ],
        });
    }
    let cx = SubscriptionProvider::Codex;
    for i in 0..shape.codex {
        let id = format!("codex-{i:02}");
        let mut q = AccountQuota::new(id.clone(), cx, now);
        q.upsert_bucket(bucket(
            BucketKind::FiveHour,
            None,
            rng.unit() * 100.0,
            now + Duration::minutes(rng.range(10, 299)),
        ));
        q.upsert_bucket(bucket(
            BucketKind::SevenDay,
            None,
            rng.unit() * 100.0,
            now + Duration::hours(rng.range(2, 167)),
        ));
        let mut grants = Vec::new();
        for n in 0..2 {
            let mut g = grant(format!("{id}:credit-{n}"), &id, cx);
            g.restarts_week = true;
            grants.push(g);
        }
        out.push(FixtureAccount {
            config: account(id, cx, "pro", i + 1 != shape.codex),
            quota: q,
            grants,
            models: vec![("gpt-6.1-terra", 1.0 + rng.unit() * 2.0)],
        });
    }
    let ag = SubscriptionProvider::Antigravity;
    let ag_total = shape.antigravity_ultra + shape.antigravity_workspace;
    for i in 0..ag_total {
        let id = format!("ag-{i:02}");
        let ultra = i < shape.antigravity_ultra;
        let tier = if ultra {
            "g1-ultra-tier"
        } else {
            "ws-gemini-teams-premium-tier"
        };
        let mut q = AccountQuota::new(id.clone(), ag, now);
        let mut models = vec![("gemini-3-flash", 0.4 + rng.unit())];
        for (scope, on) in [("gemini", true), ("claude_gpt", ultra)] {
            if !on {
                q.buckets
                    .push(pill_router_core::quota::plan_not_included_marker(scope));
                continue;
            }
            q.upsert_bucket(bucket(
                BucketKind::FamilyFiveHour,
                Some(scope),
                rng.unit() * 100.0,
                now + Duration::minutes(rng.range(10, 299)),
            ));
            q.upsert_bucket(bucket(
                BucketKind::FamilySevenDay,
                Some(scope),
                rng.unit() * 100.0,
                now + Duration::hours(rng.range(2, 167)),
            ));
        }
        if ultra {
            models.push(("claude-opus-5-5", 0.5 + rng.unit()));
        }
        let mut grants = Vec::new();
        if ultra && i % 3 == 0 {
            let mut g = grant(format!("{id}:reset"), &id, ag);
            g.scope = GrantScope::Scoped("claude_gpt".into());
            g.clears = vec![GrantClears::FiveHour, GrantClears::SevenDay];
            grants.push(g);
        }
        out.push(FixtureAccount {
            config: account(id, ag, tier, i + 1 != ag_total),
            quota: q,
            grants,
            models,
        });
    }
    out
}

/// Hourly rollups over the `days` before `now`: each account is busy in
/// about 40% of hours (more by day), with each model's use around its mean.
pub fn fleet_usage(
    accounts: &[FixtureAccount],
    days: i64,
    seed: u64,
    now: DateTime<Utc>,
) -> Vec<UsageRollup> {
    let mut rng = Lcg(seed ^ 0x9e37_79b9);
    let mut out = Vec::new();
    for h in 1..=days * 24 {
        let hour = now - Duration::hours(h);
        let busy = if (8..20).contains(&((24 - h % 24) % 24)) {
            0.6
        } else {
            0.2
        };
        for a in accounts.iter().filter(|a| a.config.enabled) {
            if rng.unit() > busy {
                continue;
            }
            for (model, mean) in &a.models {
                if rng.unit() < 0.3 {
                    continue;
                }
                let usd = mean * (0.5 + rng.unit());
                out.push(UsageRollup {
                    hour,
                    model: (*model).into(),
                    target: format!("acct:{}", a.config.id),
                    requests: 1 + rng.range(0, 40) as u64,
                    input_tokens: 100_000,
                    output_tokens: 4_000,
                    api_equiv_usd: usd,
                    ..UsageRollup::default()
                });
            }
        }
    }
    out
}

/// Calibration history: `per_window` readings per account and window over
/// the last minutes before `now`, rising through the current window.
pub fn fleet_history(
    accounts: &[FixtureAccount],
    per_window: usize,
    now: DateTime<Utc>,
) -> Vec<CalibrationSample> {
    let mut out = Vec::new();
    for a in accounts {
        for b in &a.quota.buckets {
            let kind = match b.key.kind {
                BucketKind::FiveHour | BucketKind::FamilyFiveHour => WindowKind::FiveHour,
                BucketKind::SevenDay | BucketKind::FamilySevenDay => WindowKind::SevenDay,
                _ => continue,
            };
            let span = b.key.kind.window_hours();
            let Some(reset) = b.resets_at else { continue };
            let opened = reset - Duration::hours(span);
            for n in 0..per_window {
                let frac = 0.1 + 0.8 * (n as f64 + 1.0) / per_window as f64;
                out.push(CalibrationSample {
                    account_id: a.config.id.clone(),
                    tier_key: tier_key(a.config.provider, &a.config.plan_tier),
                    kind,
                    scope: b.key.scope.clone(),
                    spent_usd: 400.0 * frac,
                    utilization_frac: frac,
                    observed_at: now - Duration::minutes(10 * (per_window - n) as i64),
                    window_opened: Some(opened),
                });
            }
        }
    }
    out
}

/// The large mixed fleet's planner input (no calibration history; see
/// [`fleet_history`]).
pub fn fleet() -> PlannerInput {
    fleet_with(FleetShape::default(), 7)
}

/// [`fleet`] for another shape or seed.
pub fn fleet_with(shape: FleetShape, seed: u64) -> PlannerInput {
    let now = fixture_now();
    let accounts = fleet_accounts(shape, seed, now);
    let mut i = PlannerInput::new(now);
    i.usage = fleet_usage(&accounts, shape.usage_days, seed, now);
    for a in accounts {
        i.accounts.push(a.config);
        i.quotas.push(a.quota);
        i.grants.extend(a.grants);
    }
    i
}
