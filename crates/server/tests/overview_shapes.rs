//! The portal contract of `/api/overview`, `/api/quotas` and `/api/resets`:
//! every field path the snapshot lists is still there (new optional fields
//! may join). `PILL_SHAPE_WRITE=1` rewrites the snapshot from the current
//! code.

mod common;

use chrono::{Duration, Utc};
use serde_json::{Value, json};
use std::collections::BTreeSet;

use common::*;
use pill_router_core::SubscriptionProvider;
use pill_router_core::quota::{AccountQuota, BucketKey, BucketKind, QuotaBucket};
use pill_router_core::usage::UsageRecord;

/// Every field path of `v`: object keys joined by `.`, array items as `[]`.
fn paths(v: &Value, prefix: &str, out: &mut BTreeSet<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                let p = format!("{prefix}.{k}");
                out.insert(p.clone());
                paths(x, &p, out);
            }
        }
        Value::Array(items) => {
            for x in items {
                paths(x, &format!("{prefix}[]"), out);
            }
        }
        _ => {}
    }
}

/// A harness with a drained week, two days of demand and a banked reset, so
/// every section of the three responses has content.
async fn seeded() -> Harness {
    let h = harness().await;
    let now = Utc::now();
    let mut q = AccountQuota::new("cc-1", SubscriptionProvider::ClaudeCode, now);
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::FiveHour),
        40.0,
        Some(now + Duration::hours(2)),
    ));
    q.upsert_bucket(QuotaBucket::new(
        BucketKey::new(BucketKind::SevenDay),
        96.0,
        Some(now + Duration::hours(100)),
    ));
    h.services.pool.quotas().upsert(q);
    for hours_ago in 1..=48 {
        h.services
            .control
            .ledger
            .record(&UsageRecord {
                ts: now - Duration::hours(hours_ago),
                model: "claude-opus-5-5".into(),
                target: "acct:cc-1".into(),
                requests: 1,
                api_equiv_usd: 2.0,
                ..Default::default()
            })
            .unwrap();
    }
    let grant: pill_router_core::grants::BankedGrant = serde_json::from_value(json!({
        "id": "g-1", "account_id": "cc-1", "provider": "claude_code", "label": "Weekly reset",
        "scope": {"type": "all_models"}, "clears": ["five_hour", "seven_day"],
        "expires_at": (now + Duration::hours(30)).to_rfc3339(),
    }))
    .unwrap();
    h.services.db.save_grants("cc-1", &[grant]).unwrap();
    h
}

#[tokio::test]
async fn overview_quotas_and_resets_keep_every_field() {
    let h = seeded().await;
    let mut got = BTreeSet::new();
    for uri in ["/api/overview", "/api/quotas", "/api/resets"] {
        let r = send(&h.app, get(uri, &[])).await;
        assert_eq!(r.status, 200, "{uri}: {}", r.text);
        paths(&r.body, uri, &mut got);
    }
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/snapshots/overview_shapes.txt"
    );
    let text: String = got.iter().map(|p| format!("{p}\n")).collect();
    if std::env::var_os("PILL_SHAPE_WRITE").is_some() {
        std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        return;
    }
    let want = std::fs::read_to_string(path).expect("shape snapshot");
    let missing: Vec<&str> = want.lines().filter(|p| !got.contains(*p)).collect();
    assert!(missing.is_empty(), "fields gone: {missing:#?}");
}
