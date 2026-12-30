//! The large mixed fleet ([`pill_router_planner::fixture`]): golden
//! planner output (any speed-up must leave it byte-identical) and, run
//! explicitly in release, per-phase timings.
//!
//! A small fleet and a small edge-case fleet ([`edge`]: several resets left,
//! hard and model locks, health exclusions, resting accounts, a pool dry at
//! hour 0, suggest-only and hold policies) run in the normal suite; the full
//! 124-account fleet and the timings run explicitly in release:
//! `cargo test --release -p pill-router-planner --test fleet_perf --
//! --ignored --nocapture`. `PILL_GOLDEN_WRITE=1` rewrites the golden
//! fingerprints in `tests/golden/` from the current code.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use chrono::Duration;
use pill_router_core::SubscriptionProvider;
use pill_router_core::grants::{ConsumeMode, EffectiveConsume, GrantScope};
use pill_router_core::quota::{BucketKind, QuotaBucket};
use pill_router_core::routing::RoutingPriority;
use pill_router_planner::fixture::{
    FleetShape, fixture_now, fleet, fleet_accounts, fleet_history, fleet_with,
};
use pill_router_planner::*;

mod common;

/// 64-bit FNV-1a: a dependency-free fingerprint of the output bytes.
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// A fleet small enough for an unoptimized test build.
fn small() -> FleetShape {
    FleetShape {
        claude: 14,
        codex: 2,
        antigravity_ultra: 2,
        antigravity_workspace: 3,
        usage_days: 10,
        history_per_window: 8,
    }
}

/// A change made to a fixture's input before it is planned.
type Tweak = fn(&mut PlannerInput);

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;

/// No change: the fleet as built.
fn plain(_: &mut PlannerInput) {}

/// The small edge-case fleet: 3 Codex accounts (one disabled), so its pool
/// can run dry, and an Antigravity mix with model locks.
fn edge_shape() -> FleetShape {
    FleetShape {
        claude: 10,
        codex: 3,
        antigravity_ultra: 3,
        antigravity_workspace: 2,
        usage_days: 7,
        history_per_window: 6,
    }
}

/// The planner paths the large fleet never takes:
/// - grants with several resets left (later uses after a gap);
/// - a hard account lock, model locks (one the plan excludes), a health
///   exclusion and routing priorities (rest, use first, save for last);
/// - the Codex pool dry at hour 0 (both enabled accounts drained, no paid
///   fallback), so its week restarts are live rescues;
/// - suggest-only and hold policies, per provider and per grant.
fn edge(i: &mut PlannerInput) {
    let now = i.now;
    for g in &mut i.grants {
        match g.id.as_str() {
            "cc-000:reset" => {
                g.resets_left = 3;
                g.expires_at = Some(now + Duration::hours(240));
            }
            "codex-00:credit-0" | "cc-005:launch-fable" => g.resets_left = 2,
            _ => {}
        }
    }
    for q in &mut i.quotas {
        if q.provider != SubscriptionProvider::Codex {
            continue;
        }
        for b in &mut q.buckets {
            let reset = match b.key.kind {
                BucketKind::FiveHour => now + Duration::hours(3),
                BucketKind::SevenDay => now + Duration::hours(120),
                _ => continue,
            };
            *b = QuotaBucket::new(b.key.clone(), 100.0, Some(reset));
        }
    }
    i.api_fallback_available = false;
    i.active_locks
        .insert("cc-001".into(), now + Duration::hours(30));
    i.active_model_locks
        .entry("ag-01".into())
        .or_default()
        .insert(
            "claude-opus-5-5".into(),
            ModelLock {
                until: now + Duration::hours(10),
                plan_excluded: false,
            },
        );
    i.active_model_locks
        .entry("ag-02".into())
        .or_default()
        .insert(
            "claude-opus-5-5".into(),
            ModelLock {
                until: now + Duration::hours(720),
                plan_excluded: true,
            },
        );
    i.health_excluded.insert("cc-002".into());
    i.routing_priorities
        .insert("cc-003".into(), RoutingPriority::Rest);
    i.routing_priorities
        .insert("cc-004".into(), RoutingPriority::UseFirst);
    i.routing_priorities
        .insert("cc-006".into(), RoutingPriority::SaveForLast);
    i.policy
        .per_provider
        .insert(SubscriptionProvider::Antigravity, ConsumeMode::SuggestOnly);
    i.policy
        .per_grant
        .insert("cc-007:launch-fable".into(), ConsumeMode::Hold);
    i.policy
        .per_grant
        .insert("cc-008:launch-fable".into(), ConsumeMode::SuggestOnly);
    i.policy
        .per_grant
        .insert("codex-01:credit-1".into(), ConsumeMode::Hold);
}

/// The calibrated fleet input, as the control plane builds it: the shared
/// history holds `fleet_history` and `augment` adds it.
fn calibrated(shape: FleetShape, tweak: Tweak, horizon_days: u32) -> PlannerInput {
    let mut i = fleet_with(shape, 7);
    tweak(&mut i);
    i.config.horizon_days = horizon_days;
    let shared = SharedCalibration::new(32);
    shared.record(fleet_history(
        &fleet_accounts(shape, 7, fixture_now()),
        shape.history_per_window,
        fixture_now(),
    ));
    let now = i.now;
    shared.augment(&mut i, now);
    i
}

/// Every planner output the views read, as JSON text: the reset plan, the
/// capacity snapshot built from it and the 7-day detailed forecast.
fn outputs(shape: FleetShape, tweak: Tweak) -> Vec<(&'static str, String)> {
    let input = calibrated(shape, tweak, 14);
    let run = plan_run(&input);
    let capacity = compute_capacity_with_demand(
        &input,
        &run.calibration,
        &run.plan.runway,
        &input.active_locks,
        &BTreeMap::new(),
        &input.routing_priorities,
        &run.world.demand.family_shares(),
    );
    let mut f_input = calibrated(shape, tweak, 7);
    f_input.horizon_hours = Some(7 * 24);
    let forecast = build_detailed_forecast(&f_input, &[], &ForecastOptions::default());
    // The forecast the control plane builds from a shared pass is the same.
    let from_run = build_detailed_forecast_from_run(
        &f_input,
        &plan_run(&f_input),
        &[],
        &ForecastOptions::default(),
    );
    assert_eq!(
        serde_json::to_string(&from_run).unwrap(),
        serde_json::to_string(&forecast).unwrap(),
        "a forecast from a shared pass differs"
    );
    vec![
        ("plan", serde_json::to_string(&run.plan).unwrap()),
        ("capacity", serde_json::to_string(&capacity).unwrap()),
        ("forecast", serde_json::to_string(&forecast).unwrap()),
    ]
}

fn fingerprint(shape: FleetShape, tweak: Tweak) -> String {
    lines(&outputs(shape, tweak))
}

/// One line per part: its name, fingerprint and length.
fn lines(parts: &[(&'static str, String)]) -> String {
    parts
        .iter()
        .map(|(part, json)| format!("{part} {:016x} {}\n", fnv(json.as_bytes()), json.len()))
        .collect()
}

/// `v` with every number rounded to a millionth: sums over all providers
/// carry Antigravity's rounding noise into the others' differences.
fn rounded(v: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match v {
        Value::Number(n) if n.is_f64() => {
            let r = (n.as_f64().unwrap() * 1e6).round() / 1e6;
            // `-0.0` prints apart from `0.0`.
            Value::from(if r == 0.0 { 0.0 } else { r })
        }
        Value::Array(a) => Value::Array(a.into_iter().map(rounded).collect()),
        Value::Object(m) => Value::Object(m.into_iter().map(|(k, x)| (k, rounded(x))).collect()),
        v => v,
    }
}

/// What the planner says of Claude Code and Codex alone, with Antigravity
/// accounts in the pool: window sizes, the reset plan, the just-in-time
/// picks, runways and the hourly forecast. When only Antigravity's own sizes
/// change, no size, reset decision, pick or runway here moves. The reported
/// `hours_gained` and `net_value_usd` of a reset can: an hour counts as
/// recovered only when no provider is out.
fn without_antigravity(shape: FleetShape, tweak: Tweak) -> Vec<(&'static str, String)> {
    let input = calibrated(shape, tweak, 14);
    assert!(input.accounts.iter().any(|a| a.provider == AG));
    claude_and_codex(&input, calibrated(shape, tweak, 7), false)
}

/// The parts of [`without_antigravity`], planned from `input` and forecast
/// for 7 days from `f_input`. `decisions_only` leaves out the two figures of
/// a reset that count every provider's hours.
fn claude_and_codex(
    input: &PlannerInput,
    mut f_input: PlannerInput,
    decisions_only: bool,
) -> Vec<(&'static str, String)> {
    let ours: BTreeSet<&str> = input
        .accounts
        .iter()
        .filter(|a| a.provider != AG)
        .map(|a| a.id.as_str())
        .collect();
    let run = plan_run(input);
    let plan = &run.plan;
    let sizes: Vec<_> = plan
        .calibration
        .iter()
        .filter(|c| !c.tier_key.starts_with("antigravity:"))
        .collect();
    assert!(!sizes.is_empty());
    let caps: Vec<_> = run
        .world
        .accounts
        .iter()
        .filter(|a| a.provider != AG)
        .collect();
    let resets: Vec<_> = plan
        .recommendations
        .iter()
        .filter(|r| r.provider != AG)
        .cloned()
        .map(|mut r| {
            if decisions_only {
                (r.hours_gained, r.net_value_usd) = (0.0, 0.0);
            }
            r
        })
        .collect();
    let hints: Vec<_> = plan
        .routing_hints
        .iter()
        .filter(|h| ours.contains(h.account_id.as_str()))
        .collect();
    let due: Vec<_> = plan
        .due_now
        .iter()
        .filter(|d| ours.contains(d.account_id.as_str()))
        .collect();
    // `order` counts every provider's redemptions of the hour.
    let picks: Vec<_> = run
        .redemptions
        .iter()
        .filter(|r| r.pool.provider != AG)
        .map(|r| {
            let grant = &run.world.grants[r.grant_index].grant.id;
            let flags = (r.weekly, r.out_now, r.due);
            let suggested = (r.needs_suggested, r.needs_automatic);
            (grant, r.hour, &r.pool, r.refills_at, flags, suggested)
        })
        .collect();
    let runway: Vec<_> = plan.runway.iter().filter(|r| r.provider != AG).collect();

    f_input.horizon_hours = Some(7 * 24);
    let f = build_detailed_forecast(&f_input, &[], &ForecastOptions::default());
    let series: Vec<_> = f.series.iter().filter(|(p, _)| **p != AG).collect();
    let lanes: Vec<_> = f.swimlanes.iter().filter(|s| s.provider != AG).collect();
    assert!(!series.is_empty() && !lanes.is_empty());

    fn text(v: impl serde::Serialize) -> String {
        rounded(serde_json::to_value(v).unwrap()).to_string()
    }
    vec![
        ("sizes", text((sizes, caps))),
        ("resets", text((resets, hints))),
        ("picks", text((due, picks))),
        ("runway", text((runway, series, lanes))),
    ]
}

fn fingerprint_without_antigravity(shape: FleetShape, tweak: Tweak) -> String {
    lines(&without_antigravity(shape, tweak))
}

/// Compares (or with `PILL_GOLDEN_WRITE` writes) `tests/golden/{name}`:
/// planned twice, the output is the same.
fn check_golden(name: &str, shape: FleetShape, tweak: Tweak) {
    check_golden_of(name, shape, tweak, fingerprint);
}

/// [`check_golden`] of the fingerprint `fingerprint` takes.
fn check_golden_of(
    name: &str,
    shape: FleetShape,
    tweak: Tweak,
    fingerprint: fn(FleetShape, Tweak) -> String,
) {
    let path = format!("{}/tests/golden/{name}", env!("CARGO_MANIFEST_DIR"));
    let got = fingerprint(shape, tweak);
    if std::env::var_os("PILL_GOLDEN_WRITE").is_some() {
        std::fs::create_dir_all(std::path::Path::new(&path).parent().unwrap()).unwrap();
        std::fs::write(&path, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path).expect("golden file");
    assert_eq!(got, want, "planner output changed for fixture {name}");
    assert_eq!(
        fingerprint(shape, tweak),
        want,
        "planner output for fixture {name} differs between two passes"
    );
}

#[test]
fn small_fleet_planner_output_matches_the_golden_fingerprint() {
    check_golden("fleet_small.fnv", small(), plain);
}

#[test]
#[ignore = "full fleet; run explicitly in release"]
fn full_fleet_planner_output_matches_the_golden_fingerprint() {
    check_golden("fleet_full.fnv", FleetShape::default(), plain);
}

#[test]
fn edge_fleet_planner_output_matches_the_golden_fingerprint() {
    check_golden("fleet_edge.fnv", edge_shape(), edge);
}

/// Claude Code and Codex plan as they did before Antigravity's window sizes
/// were last changed ([`without_antigravity`]): their sizes, reset decisions,
/// picks and runways do not follow Antigravity's. Only a reset's reported
/// `hours_gained` and `net_value_usd` can, so a golden that moves in those
/// two alone is no fault.
#[test]
fn claude_and_codex_never_move_with_antigravity_sizes() {
    let check = |name, shape, tweak| {
        check_golden_of(name, shape, tweak, fingerprint_without_antigravity);
    };
    check("claude_codex_small.fnv", small(), plain as Tweak);
    check("claude_codex_edge.fnv", edge_shape(), edge);
    check("claude_codex_dry.fnv", edge_shape(), dry);
}

#[test]
#[ignore = "full fleet; run explicitly in release"]
fn claude_and_codex_of_the_full_fleet_never_move_with_antigravity_sizes() {
    check_golden_of(
        "claude_codex_full.fnv",
        FleetShape::default(),
        plain,
        fingerprint_without_antigravity,
    );
}

/// The small fleets as the router plans them, with Antigravity's recorded
/// value left out, so it has no readings: `readings` are the only tiers with
/// a history. `antigravity: false` takes its accounts out of the pool, with
/// their quotas, resets and usage rows, so that nothing of them is left (rows
/// kept would add no demand to Claude Code either: their value is 0 by then).
fn unread_antigravity(
    shape: FleetShape,
    tweak: Tweak,
    readings: &[&str],
    horizon_days: u32,
    antigravity: bool,
) -> PlannerInput {
    let mut i = fleet_with(shape, 7);
    tweak(&mut i);
    i.config.horizon_days = horizon_days;
    let mut history = fleet_history(
        &fleet_accounts(shape, 7, fixture_now()),
        shape.history_per_window,
        fixture_now(),
    );
    history.retain(|s| readings.contains(&s.tier_key.as_str()));
    i.calibration_samples = history;
    i.leave_out_antigravity_value();
    if !antigravity {
        let gone = |target: &str| {
            let id = target.strip_prefix("acct:");
            let account = i.accounts.iter().find(|a| Some(a.id.as_str()) == id);
            account.is_some_and(|a| a.provider == AG)
        };
        let usage = i.usage.iter().filter(|r| !gone(&r.target)).cloned();
        i.usage = usage.collect();
        i.accounts.retain(|a| a.provider != AG);
        i.quotas.retain(|q| q.provider != AG);
        i.grants.retain(|g| g.provider != AG);
    }
    i
}

/// Antigravity accounts without readings (sized by a borrowed or a nominal
/// week) change nothing of what Claude Code and Codex decide, whether those
/// are measured, borrow or are nominal themselves.
#[test]
fn claude_and_codex_pick_alike_with_and_without_unread_antigravity_accounts() {
    use CalibrationSource::{Borrowed, Measured, Nominal};
    let all = [
        "claude_code:pro",
        "claude_code:max_5x",
        "claude_code:max_20x",
        "codex:pro",
    ];
    // The tiers with readings; the source of Codex's sizes, and Antigravity's.
    let cases = [
        (&all[..], Measured, Borrowed),
        (&all[1..2], Borrowed, Borrowed),
        (&all[..0], Nominal, Nominal),
    ];
    let fleets = [
        (small(), plain as Tweak),
        (edge_shape(), edge),
        (edge_shape(), dry),
    ];
    let mut picked = 0;
    for (readings, codex, antigravity) in cases {
        for (n, (shape, tweak)) in fleets.into_iter().enumerate() {
            let input = |days, ag| unread_antigravity(shape, tweak, readings, days, ag);
            let (with, without) = (input(14, true), input(14, false));
            assert!(without.accounts.len() < with.accounts.len());
            let run = plan_run(&with);
            for (provider, want) in [("codex:", codex), ("antigravity:", antigravity)] {
                let tiers = run.plan.calibration.iter();
                let mut tiers = tiers
                    .filter(|c| c.tier_key.starts_with(provider))
                    .peekable();
                assert!(tiers.peek().is_some());
                assert!(tiers.all(|c| c.source == want), "{provider} {want:?}");
            }
            let ours = run.redemptions.iter().filter(|r| r.pool.provider != AG);
            picked += ours.count();
            let with = claude_and_codex(&with, input(7, true), true);
            let without = claude_and_codex(&without, input(7, false), true);
            for ((part, a), (_, b)) in with.iter().zip(&without) {
                assert!(a == b, "{part} of fleet {n}, Codex {codex:?}:\n{a}\n{b}");
            }
        }
    }
    assert!(picked > 0);
}

/// An explicit `horizon_hours` overrides `horizon_days`: a pass planned
/// for the configured horizon (the control plane's view pass) and one
/// planned with another `horizon_days` but the same `horizon_hours` (the
/// forecast's legacy `days`) give the same plan and forecast, so the
/// control plane serves such a forecast from the view pass.
#[test]
fn explicit_horizon_hours_plans_like_the_configured_horizon() {
    for (shape, tweak) in [(small(), plain as Tweak), (edge_shape(), edge as Tweak)] {
        let configured = calibrated(shape, tweak, 14);
        let mut explicit = calibrated(shape, tweak, 7);
        explicit.horizon_hours = Some(14 * 24);
        let (a, b) = (plan_run(&configured), plan_run(&explicit));
        assert_eq!(
            serde_json::to_string(&a.plan).unwrap(),
            serde_json::to_string(&b.plan).unwrap(),
            "plan differs"
        );
        let opts = ForecastOptions::default();
        assert_eq!(
            serde_json::to_string(&build_detailed_forecast_from_run(
                &configured,
                &a,
                &[],
                &opts
            ))
            .unwrap(),
            serde_json::to_string(&build_detailed_forecast_from_run(&explicit, &b, &[], &opts))
                .unwrap(),
            "forecast differs"
        );
    }
}

/// The edge fleet takes the paths it is there for (so its golden covers
/// them): a live rescue in the dry Codex pool, a grant with later uses,
/// and every policy.
#[test]
fn edge_fleet_reaches_its_planner_paths() {
    let input = calibrated(edge_shape(), edge, 14);
    let run = plan_run(&input);
    let recs = &run.plan.recommendations;
    for r in recs {
        println!(
            "edge_rec {} {:?} {:?} at={:?} later={} trigger={:?}",
            r.grant_id,
            r.action,
            r.effective_mode,
            r.scheduled_at,
            r.later_uses.len(),
            r.trigger
        );
    }
    let codex_now = recs.iter().any(|r| {
        r.provider == SubscriptionProvider::Codex
            && matches!(r.action, RecommendationAction::SpendNow)
    });
    assert!(codex_now, "no live rescue in the dry Codex pool");
    assert!(
        recs.iter().any(|r| !r.later_uses.is_empty()),
        "no grant with later uses"
    );
    for mode in [
        EffectiveConsume::Auto,
        EffectiveConsume::SuggestOnly,
        EffectiveConsume::Hold,
    ] {
        assert!(
            recs.iter().any(|r| r.effective_mode == mode),
            "no grant under {mode:?}"
        );
    }
}

/// Every account at its limits, and every third reset only suggested: each
/// pool is out, and what is sent and what is only suggested mix.
fn dry(i: &mut PlannerInput) {
    let now = i.now;
    for (n, q) in i.quotas.iter_mut().enumerate() {
        for b in &mut q.buckets {
            let back = now + Duration::hours(3 + n as i64 % 150);
            *b = QuotaBucket::new(b.key.clone(), 100.0, Some(back));
        }
    }
    for g in i.grants.iter().step_by(3) {
        let only = ConsumeMode::SuggestOnly;
        i.policy.per_grant.insert(g.id.clone(), only);
    }
}

/// [`dry`], but full resets are only suggested and the others give nothing
/// back to the week: none of those is worth sending by itself.
fn only_suggestions_help(i: &mut PlannerInput) {
    dry(i);
    i.policy.per_grant.clear();
    for g in &mut i.grants {
        if g.scope == GrantScope::AllModels {
            let only = ConsumeMode::SuggestOnly;
            i.policy.per_grant.insert(g.id.clone(), only);
        }
        g.gives_back_weekly = false;
    }
}

/// What a pass sends is what its plan shows as used now, and worth it.
#[test]
fn what_is_due_is_what_the_plan_shows_on_every_fleet() {
    let full = FleetShape::default();
    let fleets: [(FleetShape, Tweak); 9] = [
        (small(), plain),
        (small(), dry),
        (small(), only_suggestions_help),
        (edge_shape(), edge),
        (edge_shape(), dry),
        (edge_shape(), only_suggestions_help),
        (full, plain),
        (full, dry),
        (full, only_suggestions_help),
    ];
    for (shape, tweak) in fleets {
        common::plan(&calibrated(shape, tweak, 1));
    }
}

#[test]
fn fleet_fixture_has_the_large_mixed_shape() {
    let i = fleet();
    assert_eq!(i.accounts.len(), 124);
    assert_eq!(i.accounts.iter().filter(|a| !a.enabled).count(), 2);
    assert!(i.grants.len() > 80, "{}", i.grants.len());
    assert!(i.usage.len() > 50_000, "{}", i.usage.len());
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// Per-phase wall time of one planner pass over the fleet, from the public
/// pieces `plan_run` is made of.
#[test]
#[ignore = "timing; run explicitly in release"]
fn fleet_planner_phase_timings() {
    for days in [7u32, 14] {
        let t = Instant::now();
        let mut i = fleet();
        i.config.horizon_days = days;
        let fixture_ms = ms(t);
        let shared = SharedCalibration::new(32);
        shared.record(fleet_history(
            &fleet_accounts(FleetShape::default(), 7, fixture_now()),
            24,
            fixture_now(),
        ));
        let t = Instant::now();
        let now = i.now;
        shared.augment(&mut i, now);
        let augment_ms = ms(t);

        let t = Instant::now();
        let (world, _calibration) = build_world(&i);
        let world_ms = ms(t);
        let t = Instant::now();
        let baseline = world.simulate(&world.empty_schedule(), true);
        let baseline_ms = ms(t);
        drop(baseline);
        let t = Instant::now();
        let plain = world.simulate(&world.empty_schedule(), false);
        let plain_ms = ms(t);
        drop(plain);
        let t = Instant::now();
        let policy = JitPolicy::new(&world, &i.policy);
        let (_, redemptions) = world.simulate_jit(&policy, false);
        let jit_ms = ms(t);
        let t = Instant::now();
        let run = plan_run(&i);
        let plan_run_ms = ms(t);
        let t = Instant::now();
        let _ = compute_capacity_with_demand(
            &i,
            &run.calibration,
            &run.plan.runway,
            &i.active_locks,
            &BTreeMap::new(),
            &i.routing_priorities,
            &run.world.demand.family_shares(),
        );
        let capacity_ms = ms(t);
        println!(
            "fleet_timing days={days} accounts={} grants={} usage_rows={} samples={} \
             fixture_ms={fixture_ms:.1} augment_ms={augment_ms:.1} build_world_ms={world_ms:.1} \
             baseline_traced_ms={baseline_ms:.1} simulate_plain_ms={plain_ms:.1} \
             jit_ms={jit_ms:.1} redemptions={} plan_run_ms={plan_run_ms:.1} \
             capacity_ms={capacity_ms:.1}",
            i.accounts.len(),
            i.grants.len(),
            i.usage.len(),
            i.calibration_samples.len(),
            redemptions.len(),
        );
    }
}
