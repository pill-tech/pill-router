//! The large mixed fleet ([`pill_router_planner::fixture`]): golden
//! planner output (any speed-up must leave it byte-identical) and, run
//! explicitly in release, per-phase timings.
//!
//! A small fleet runs in the normal suite; the full 124-account fleet and
//! the timings run explicitly in release:
//! `cargo test --release -p pill-router-planner --test fleet_perf --
//! --ignored --nocapture`. `PILL_GOLDEN_WRITE=1` rewrites the golden
//! fingerprints in `tests/golden/` from the current code.

use std::collections::BTreeMap;
use std::time::Instant;

use pill_router_core::grants::EffectiveConsume;
use pill_router_planner::fixture::{FleetShape, fleet, fleet_accounts, fleet_history, fleet_with};
use pill_router_planner::optimizer::{Objective, beam_search, candidate_hours};
use pill_router_planner::*;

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

/// The calibrated fleet input, as the control plane builds it: the shared
/// history holds `fleet_history` and `augment` adds it.
fn calibrated(shape: FleetShape, horizon_days: u32) -> PlannerInput {
    let mut i = fleet_with(shape, 7);
    i.config.horizon_days = horizon_days;
    let shared = SharedCalibration::new(32);
    shared.record(fleet_history(
        &fleet_accounts(shape, 7),
        shape.history_per_window,
    ));
    let now = i.now;
    shared.augment(&mut i, now);
    i
}

/// Every planner output the views read, as JSON text: the reset plan, the
/// capacity snapshot built from it and the 7-day detailed forecast.
fn outputs(shape: FleetShape) -> Vec<(&'static str, String)> {
    let input = calibrated(shape, 14);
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
    let mut f_input = calibrated(shape, 7);
    f_input.horizon_hours = Some(7 * 24);
    let forecast = build_detailed_forecast(&f_input, &[], &ForecastOptions::default());
    vec![
        ("plan", serde_json::to_string(&run.plan).unwrap()),
        ("capacity", serde_json::to_string(&capacity).unwrap()),
        ("forecast", serde_json::to_string(&forecast).unwrap()),
    ]
}

/// Compares (or with `PILL_GOLDEN_WRITE` writes) `tests/golden/{name}`.
fn check_golden(name: &str, shape: FleetShape) {
    let path = format!("{}/tests/golden/{name}", env!("CARGO_MANIFEST_DIR"));
    let got: String = outputs(shape)
        .iter()
        .map(|(part, json)| format!("{part} {:016x} {}\n", fnv(json.as_bytes()), json.len()))
        .collect();
    if std::env::var_os("PILL_GOLDEN_WRITE").is_some() {
        std::fs::create_dir_all(std::path::Path::new(&path).parent().unwrap()).unwrap();
        std::fs::write(&path, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path).expect("golden file");
    assert_eq!(got, want, "planner output changed for fixture {name}");
}

#[test]
fn small_fleet_planner_output_matches_the_golden_fingerprint() {
    check_golden("fleet_small.fnv", small());
}

#[test]
#[ignore = "full fleet; run explicitly in release"]
fn full_fleet_planner_output_matches_the_golden_fingerprint() {
    check_golden("fleet_full.fnv", FleetShape::default());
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
        shared.record(fleet_history(&fleet_accounts(FleetShape::default(), 7), 24));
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
        let t = Instant::now();
        let plain = world.simulate(&world.empty_schedule(), false);
        let plain_ms = ms(t);
        drop(plain);
        let obj = Objective::new(&world, &baseline, &i.config);
        let t = Instant::now();
        let candidates: Vec<Vec<usize>> = (0..world.grants.len())
            .map(|gi| candidate_hours(&world, &baseline, &obj, gi, &i.config))
            .collect();
        let candidates_ms = ms(t);
        let modes: Vec<EffectiveConsume> = world
            .grants
            .iter()
            .map(|g| i.policy.effective(g.grant.provider, &g.grant.id))
            .collect();
        let auto: Vec<bool> = modes.iter().map(|m| *m == EffectiveConsume::Auto).collect();
        let suggest: Vec<bool> = modes
            .iter()
            .map(|m| *m == EffectiveConsume::SuggestOnly)
            .collect();
        let t = Instant::now();
        let (auto_best, _) = beam_search(
            &world,
            &obj,
            &candidates,
            &auto,
            i.config.beam_width,
            None,
            &i.config,
        );
        let beam_auto_ms = ms(t);
        let t = Instant::now();
        let _ = beam_search(
            &world,
            &obj,
            &candidates,
            &suggest,
            i.config.beam_width,
            Some(auto_best),
            &i.config,
        );
        let beam_suggest_ms = ms(t);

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
             candidates_ms={candidates_ms:.1} beam_auto_ms={beam_auto_ms:.1} \
             beam_suggest_ms={beam_suggest_ms:.1} plan_run_ms={plan_run_ms:.1} \
             capacity_ms={capacity_ms:.1}",
            i.accounts.len(),
            i.grants.len(),
            i.usage.len(),
            i.calibration_samples.len(),
        );
    }
}
