//! `/api/overview`, `/api/quotas` and `/api/resets` latency on the
//! 124-account fleet ([`pill_router_planner::fixture`]), in release, run
//! explicitly:
//! `cargo test --release -p pill-router --test overview_timing -- --ignored --nocapture`.
//! A config write (a new revision) makes the next request plan afresh, so
//! the test reads the same on a build without the shared pass.

mod common;

use chrono::Utc;
use std::time::Instant;

use common::*;
use pill_router_core::usage::UsageRecord;
use pill_router_planner::fixture::{FleetShape, fleet_accounts, fleet_history, fleet_usage};

/// Load the fleet as of now: accounts, quotas, grants, 30 days of usage and
/// calibration history.
fn load_fleet(h: &Harness) {
    let now = Utc::now();
    let shape = FleetShape::default();
    let accounts = fleet_accounts(shape, 7, now);
    let usage = fleet_usage(&accounts, shape.usage_days, 7, now);
    h.services
        .config
        .update(|c| {
            c.accounts = accounts.iter().map(|a| a.config.clone()).collect();
            Ok(())
        })
        .unwrap();
    for a in &accounts {
        h.services.pool.quotas().upsert(a.quota.clone());
        h.services.db.save_grants(&a.config.id, &a.grants).unwrap();
    }
    for r in &usage {
        h.services
            .db
            .record_usage(&UsageRecord {
                ts: r.hour,
                model: r.model.clone(),
                target: r.target.clone(),
                requests: r.requests,
                input_tokens: r.input_tokens,
                output_tokens: r.output_tokens,
                api_equiv_usd: r.api_equiv_usd,
                ..Default::default()
            })
            .unwrap();
    }
    h.services
        .control
        .calibration
        .record(fleet_history(&accounts, shape.history_per_window, now));
}

/// A new config revision: the next read plans afresh.
fn touch_config(h: &Harness) {
    h.services.config.update(|_| Ok(())).unwrap();
}

/// One request on its own task (as the server runs each connection),
/// timed from send to the whole body.
async fn timed(h: &Harness, uri: &str) -> f64 {
    let app = h.app.clone();
    let uri = uri.to_string();
    tokio::spawn(async move {
        let t = Instant::now();
        let r = send(&app, get(&uri, &[])).await;
        assert_eq!(r.status, 200, "{uri}: {}", r.text);
        t.elapsed().as_secs_f64() * 1000.0
    })
    .await
    .unwrap()
}

fn p95(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[((v.len() as f64 * 0.95).ceil() as usize).clamp(1, v.len()) - 1]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "timing; run explicitly in release"]
async fn fleet_overview_latency() {
    // Per-phase debug timings, where the build logs them.
    let _ = tracing_subscriber::fmt()
        .with_env_filter("pill_router::timing=debug")
        .with_test_writer()
        .try_init();
    let h = harness().await;
    let t = Instant::now();
    load_fleet(&h);
    println!("fleet_load_ms={:.0}", t.elapsed().as_secs_f64() * 1000.0);
    for uri in ["/api/overview", "/api/quotas", "/api/resets"] {
        touch_config(&h);
        let cold = timed(&h, uri).await;
        let mut warm = Vec::new();
        for _ in 0..20 {
            warm.push(timed(&h, uri).await);
        }
        let max = warm.iter().copied().fold(0.0, f64::max);
        println!(
            "endpoint_timing uri={uri} cold_ms={cold:.0} warm_p95_ms={:.1} warm_max_ms={max:.1}",
            p95(warm.clone())
        );
    }
    for label in ["cold", "warm"] {
        if label == "cold" {
            touch_config(&h);
        }
        let all: Vec<f64> =
            futures::future::join_all((0..8).map(|_| timed(&h, "/api/overview"))).await;
        let max = all.iter().copied().fold(0.0, f64::max);
        println!(
            "concurrent_timing kind={label} n=8 max_ms={max:.0} all_ms={:?}",
            all.iter().map(|x| x.round()).collect::<Vec<_>>()
        );
    }
    // The portal's Overview loads `/api/overview` and `/api/resets`
    // together: two cold passes side by side (view and planning input),
    // sharing the search thread budget.
    for label in ["cold", "warm"] {
        if label == "cold" {
            touch_config(&h);
        }
        let (overview, resets) =
            futures::future::join(timed(&h, "/api/overview"), timed(&h, "/api/resets")).await;
        println!(
            "pair_timing kind={label} overview_ms={overview:.0} resets_ms={resets:.0} max_ms={:.0}",
            overview.max(resets)
        );
    }
}
