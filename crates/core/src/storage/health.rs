//! Account health storage: `account_health` (schema v8). See
//! [`crate::account_health`] for what the rows mean.

use chrono::{DateTime, NaiveDate, Utc};
use rusqlite::{OptionalExtension, Row, params};

use super::Database;
use crate::account_health::{EvidenceCounts, HealthReason, HealthRecord, HealthState, ProbeResult};
use crate::error::CoreResult;
use crate::usage_study::{parse_ts_text, ts_text};

const COLS: &str = "account_id, state, reason, since, updated_at, epoch_at, last_success_at, \
     enabled, domain, evidence, last_probe, probe_due_at, probe_step, probe_day, probe_day_count, \
     reported_state, reported_reason, reported_at, probe_misses";

fn opt_ts(v: Option<String>) -> Option<DateTime<Utc>> {
    v.as_deref().and_then(parse_ts_text)
}

fn health_row(r: &Row<'_>) -> rusqlite::Result<HealthRecord> {
    let now = Utc::now();
    let reported_state: Option<String> = r.get(15)?;
    let reported_reason: Option<String> = r.get(16)?;
    Ok(HealthRecord {
        account_id: r.get(0)?,
        state: HealthState::parse(&r.get::<_, String>(1)?).unwrap_or_default(),
        reason: r
            .get::<_, Option<String>>(2)?
            .as_deref()
            .and_then(HealthReason::parse),
        since: parse_ts_text(&r.get::<_, String>(3)?).unwrap_or(now),
        updated_at: parse_ts_text(&r.get::<_, String>(4)?).unwrap_or(now),
        epoch_at: opt_ts(r.get(5)?),
        last_success_at: opt_ts(r.get(6)?),
        enabled: r.get::<_, i64>(7)? != 0,
        domain: r.get(8)?,
        evidence: r
            .get::<_, Option<String>>(9)?
            .and_then(|s| serde_json::from_str::<EvidenceCounts>(&s).ok()),
        last_probe: r
            .get::<_, Option<String>>(10)?
            .and_then(|s| serde_json::from_str::<ProbeResult>(&s).ok()),
        probe_due_at: opt_ts(r.get(11)?),
        probe_step: r.get::<_, i64>(12)?.clamp(0, i64::from(u32::MAX)) as u32,
        probe_day: r
            .get::<_, Option<String>>(13)?
            .and_then(|d| NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok()),
        probe_day_count: r.get::<_, i64>(14)?.clamp(0, i64::from(u32::MAX)) as u32,
        reported: reported_state
            .as_deref()
            .and_then(HealthState::parse)
            .map(|s| (s, reported_reason.as_deref().and_then(HealthReason::parse))),
        reported_at: opt_ts(r.get(17)?),
        probe_misses: r.get::<_, i64>(18)?.clamp(0, i64::from(u32::MAX)) as u32,
    })
}

impl Database {
    /// One account's health record, if it has one.
    pub fn account_health(&self, account_id: &str) -> CoreResult<Option<HealthRecord>> {
        self.with(|c| {
            c.query_row(
                &format!("SELECT {COLS} FROM account_health WHERE account_id = ?1"),
                params![account_id],
                health_row,
            )
            .optional()
        })
    }

    /// Every stored health record, by account id.
    pub fn list_account_health(&self) -> CoreResult<Vec<HealthRecord>> {
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {COLS} FROM account_health ORDER BY account_id"
            ))?;
            let rows = st.query_map([], health_row)?;
            rows.collect()
        })
    }

    /// Insert or replace one account's health record. The probe error is
    /// stored as the record holds it (already scrubbed and capped).
    pub fn put_account_health(&self, h: &HealthRecord) -> CoreResult<()> {
        let evidence = h
            .evidence
            .as_ref()
            .and_then(|e| serde_json::to_string(e).ok());
        let probe = h
            .last_probe
            .as_ref()
            .and_then(|p| serde_json::to_string(p).ok());
        self.with(|c| {
            c.execute(
                &format!(
                    "INSERT OR REPLACE INTO account_health({COLS})
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)"
                ),
                params![
                    h.account_id,
                    h.state.as_str(),
                    h.reason.map(|r| r.as_str()),
                    ts_text(h.since),
                    ts_text(h.updated_at),
                    h.epoch_at.map(ts_text),
                    h.last_success_at.map(ts_text),
                    i64::from(h.enabled),
                    h.domain,
                    evidence,
                    probe,
                    h.probe_due_at.map(ts_text),
                    i64::from(h.probe_step),
                    h.probe_day.map(|d| d.format("%Y-%m-%d").to_string()),
                    i64::from(h.probe_day_count),
                    h.reported.map(|(s, _)| s.as_str()),
                    h.reported.and_then(|(_, r)| r.map(|r| r.as_str())),
                    h.reported_at.map(ts_text),
                    i64::from(h.probe_misses),
                ],
            )
        })?;
        Ok(())
    }

    /// Start a new health epoch for the account at `now` (sign-in or
    /// re-enable): `unverified`, with a validation probe due at once.
    pub fn start_health_epoch(&self, account_id: &str, now: DateTime<Utc>) -> CoreResult<()> {
        let mut h = self
            .account_health(account_id)?
            .unwrap_or_else(|| HealthRecord::new(account_id, now));
        h.start_epoch(now);
        h.enabled = true;
        self.put_account_health(&h)
    }

    pub fn delete_account_health(&self, account_id: &str) -> CoreResult<()> {
        self.with(|c| {
            c.execute(
                "DELETE FROM account_health WHERE account_id = ?1",
                params![account_id],
            )
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account_health::ProbeErrorClass;
    use chrono::Duration;

    #[test]
    fn records_round_trip_and_epochs_start_unverified() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        assert!(db.account_health("a").unwrap().is_none());
        let mut h = HealthRecord::new("a", now);
        h.set_state(HealthState::Broken, Some(HealthReason::TenantDrain), now);
        h.domain = Some("drained.example".into());
        h.evidence = Some(EvidenceCounts {
            failed: 12,
            ..Default::default()
        });
        h.last_probe = Some(ProbeResult::failed(
            now,
            "QUOTA_EXHAUSTED",
            42,
            Some("m".into()),
        ));
        h.probe_due_at = Some(now + Duration::hours(5));
        h.probe_step = 2;
        h.count_probe(now);
        h.reported = Some((HealthState::Broken, Some(HealthReason::TenantDrain)));
        h.reported_at = Some(now);
        db.put_account_health(&h).unwrap();
        let got = db.account_health("a").unwrap().unwrap();
        assert_eq!(got.state, HealthState::Broken);
        assert_eq!(got.reason, Some(HealthReason::TenantDrain));
        assert_eq!(got.domain.as_deref(), Some("drained.example"));
        assert_eq!(got.evidence.unwrap().failed, 12);
        let p = got.last_probe.unwrap();
        assert_eq!(p.error_class, Some(ProbeErrorClass::Quota));
        assert_eq!(p.latency_ms, 42);
        assert_eq!(got.probe_step, 2);
        assert_eq!(got.probe_day_count, 1);
        assert_eq!(got.reported, h.reported);
        assert!(got.probe_due_at.is_some());

        db.start_health_epoch("a", now).unwrap();
        let got = db.account_health("a").unwrap().unwrap();
        assert_eq!((got.state, got.reason), (HealthState::Unverified, None));
        assert_eq!(got.probe_step, 0);
        assert!(got.probe_due_at.is_some() && got.epoch_at.is_some());
        assert_eq!(db.list_account_health().unwrap().len(), 1);
        db.delete_account_health("a").unwrap();
        assert!(db.list_account_health().unwrap().is_empty());
    }
}
