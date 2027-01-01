//! Forward-only schema migrations.

use rusqlite::Connection;

const MIGRATIONS: &[(i64, &str)] = &[
    (
        1,
        r#"
CREATE TABLE accounts (
    id TEXT PRIMARY KEY,
    provider TEXT NOT NULL,
    label TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'pending',
    credential_ct BLOB,
    credential_expires_at TEXT,
    last_error TEXT,
    last_checked_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE api_providers (
    id TEXT PRIMARY KEY,
    dialect TEXT NOT NULL,
    base_url TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE api_provider_keys (
    id TEXT PRIMARY KEY,
    provider_id TEXT NOT NULL,
    key_ct BLOB NOT NULL,
    key_hint TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    position INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    UNIQUE(provider_id, fingerprint)
);
CREATE INDEX idx_api_provider_keys_provider ON api_provider_keys(provider_id);

CREATE TABLE model_routes (
    model TEXT PRIMARY KEY,
    route_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE quota_buckets (
    account_id TEXT NOT NULL,
    bucket_key TEXT NOT NULL,
    used_pct REAL NOT NULL,
    resets_at TEXT,
    allowance_of_weekly REAL,
    independent INTEGER NOT NULL DEFAULT 0,
    eligible INTEGER NOT NULL DEFAULT 1,
    ineligible_reason TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (account_id, bucket_key)
);

CREATE TABLE banked_grants (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL,
    provider TEXT NOT NULL,
    grant_json TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX idx_banked_grants_account ON banked_grants(account_id);

CREATE TABLE usage_rollups (
    hour TEXT NOT NULL,
    model TEXT NOT NULL,
    target TEXT NOT NULL,
    requests INTEGER NOT NULL DEFAULT 0,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    api_equiv_usd REAL NOT NULL DEFAULT 0,
    actual_api_usd REAL NOT NULL DEFAULT 0,
    bucket_delta_pct REAL NOT NULL DEFAULT 0,
    PRIMARY KEY (hour, model, target)
);

CREATE TABLE thought_signatures (
    family TEXT NOT NULL,
    sig_key TEXT NOT NULL,
    signature TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (family, sig_key)
);

CREATE TABLE redemptions (
    request_id TEXT PRIMARY KEY,
    grant_id TEXT NOT NULL,
    account_id TEXT NOT NULL,
    status TEXT NOT NULL,
    detail TEXT NOT NULL DEFAULT '',
    attempts INTEGER NOT NULL DEFAULT 0,
    trigger TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX idx_redemptions_grant ON redemptions(grant_id);

CREATE TABLE api_keys (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    key_hash TEXT NOT NULL UNIQUE,
    key_hint TEXT NOT NULL,
    allowed_models TEXT NOT NULL DEFAULT '[]',
    rate_limit_rpm INTEGER,
    monthly_cap_usd REAL,
    spent_month TEXT NOT NULL DEFAULT '',
    spent_usd REAL NOT NULL DEFAULT 0,
    expires_at TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE mcp_tokens (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    token_hint TEXT NOT NULL,
    scope TEXT NOT NULL,
    expires_at TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE portal_auth (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    password_hash TEXT,
    session_secret_ct BLOB,
    updated_at TEXT NOT NULL
);

CREATE TABLE reset_policies (
    scope TEXT PRIMARY KEY,
    mode TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE error_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts TEXT NOT NULL,
    provenance TEXT NOT NULL,
    model TEXT,
    target TEXT,
    status INTEGER,
    kind TEXT NOT NULL,
    message TEXT NOT NULL
);
CREATE INDEX idx_error_events_ts ON error_events(ts);
"#,
    ),
    (
        2,
        r#"
-- At most one open (pending / in-flight / ambiguous) redemption per grant.
-- Older builds could race two open rows for the same grant; keep the newest
-- and close the rest as superseded before enforcing the invariant.
UPDATE redemptions
   SET status = 'rejected',
       detail = 'superseded duplicate open redemption (schema v2)'
 WHERE status IN ('pending', 'in_flight', 'ambiguous')
   AND rowid NOT IN (
       SELECT MAX(rowid) FROM redemptions
        WHERE status IN ('pending', 'in_flight', 'ambiguous')
        GROUP BY grant_id
   );
CREATE UNIQUE INDEX IF NOT EXISTS idx_redemptions_open_grant
    ON redemptions(grant_id) WHERE status IN ('pending', 'in_flight', 'ambiguous');

-- Portal session epoch: embedded in every session token; bumping it
-- (password change, logout-all) invalidates every outstanding session.
ALTER TABLE portal_auth ADD COLUMN session_epoch INTEGER NOT NULL DEFAULT 0;

-- Non-secret per-account cache (e.g. provider organization ids).
CREATE TABLE account_meta (
    account_id TEXT NOT NULL,
    meta_key TEXT NOT NULL,
    meta_value TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (account_id, meta_key)
);
"#,
    ),
    (
        3,
        r#"
-- Sticky session bindings, restored after a restart. `session_hash` is the
-- SHA-256 hex of the session key: raw session, user or device ids are never
-- stored. `last_used_at` is fixed-width RFC 3339 UTC so it sorts as text.
CREATE TABLE session_affinity (
    model TEXT NOT NULL,
    session_hash TEXT NOT NULL,
    target TEXT NOT NULL,
    last_used_at TEXT NOT NULL,
    PRIMARY KEY (model, session_hash)
);
CREATE INDEX idx_session_affinity_last_used ON session_affinity(last_used_at);
"#,
    ),
    (
        4,
        r#"
-- Models providers listed (the dynamic model catalog). Never written to the
-- config file. Timestamps are fixed-width RFC 3339 UTC so they sort as text.
CREATE TABLE discovered_models (
    source_kind TEXT NOT NULL,
    source_id TEXT NOT NULL,
    model_id TEXT NOT NULL,
    display_name TEXT,
    image_generation INTEGER NOT NULL DEFAULT 0,
    first_seen_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL,
    PRIMARY KEY (source_kind, source_id, model_id)
);
CREATE INDEX idx_discovered_models_model ON discovered_models(model_id);
CREATE INDEX idx_discovered_models_last_seen ON discovered_models(last_seen_at);
"#,
    ),
    (
        5,
        r#"
-- How a row was learned (`poll`: a model list the router asked for,
-- replaced as a whole; `passive`: models a harness offered in passing,
-- only added or refreshed), part of the key so the two never overwrite
-- each other. Reasoning efforts a source advertises for a model (JSON
-- array of names) and its default effort; NULL: none advertised. Existing
-- rows came from polls.
CREATE TABLE discovered_models_v5 (
    source_kind TEXT NOT NULL,
    source_id TEXT NOT NULL,
    origin TEXT NOT NULL DEFAULT 'poll',
    model_id TEXT NOT NULL,
    display_name TEXT,
    image_generation INTEGER NOT NULL DEFAULT 0,
    first_seen_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL,
    efforts_json TEXT,
    default_effort TEXT,
    PRIMARY KEY (source_kind, source_id, origin, model_id)
);
INSERT INTO discovered_models_v5(source_kind, source_id, origin, model_id, display_name, image_generation, first_seen_at, last_seen_at)
    SELECT source_kind, source_id, 'poll', model_id, display_name, image_generation, first_seen_at, last_seen_at
    FROM discovered_models;
DROP TABLE discovered_models;
ALTER TABLE discovered_models_v5 RENAME TO discovered_models;
CREATE INDEX idx_discovered_models_model ON discovered_models(model_id);
CREATE INDEX idx_discovered_models_last_seen ON discovered_models(last_seen_at);
"#,
    ),
    (
        6,
        r#"
-- Operator routing priority per account (`use_first`, `save_for_last`,
-- `rest`). Sparse: an account at `normal` has no row.
CREATE TABLE account_routing_priorities (
    account_id TEXT PRIMARY KEY,
    priority TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

-- The plain-English activity event log. Text columns are scrubbed of
-- credential-shaped values before insert; `ts` is fixed-width RFC 3339 UTC
-- so it sorts as text. Only the newest rows are kept.
CREATE TABLE activity_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts TEXT NOT NULL,
    kind TEXT NOT NULL,
    severity TEXT NOT NULL,
    provider TEXT,
    account_id TEXT,
    model TEXT,
    target TEXT,
    summary TEXT NOT NULL,
    detail_json TEXT
);
CREATE INDEX idx_activity_events_ts ON activity_events(ts);
CREATE INDEX idx_activity_events_kind_ts ON activity_events(kind, ts);
CREATE INDEX idx_activity_events_account_ts ON activity_events(account_id, ts);
"#,
    ),
    // `lease_ledger` below is more than a study record: its `lease` rows also
    // prove whose lease grant feedback is about after a restart
    // (`Database::lease_on_record`), so keep it after the study ends.
    (
        7,
        r#"
-- Usage study (see `crate::usage_study`). Both tables are append-only and
-- are compacted, aged out after 60 days and capped in rows. Nothing joins
-- them on a hot path, but account health (`crate::account_health`, schema
-- v8) reads `lease_ledger` every minute: keep the ledger after the study
-- ends, and revert it only with health turned off. `ts` is fixed-width
-- RFC 3339 UTC so it sorts as text. Rows carry account ids only: never a
-- token, email or Cloud Code project id. Reverted by `USAGE_STUDY_DOWN`.
--
-- One quota reading per account, per poll, per window, written only when it
-- changed or as an hourly heartbeat. `source`: `summary` (the provider's
-- quota windows as the poller read them), `per_model` (one model's own
-- window, e.g. Cloud Code `retrieveUserQuota`) or `probe` (windows a harness
-- probe reported). `bucket`: a bucket key (`family_five_hour:gemini`) or,
-- for `per_model`, the model id.
CREATE TABLE quota_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts TEXT NOT NULL,
    account_id TEXT NOT NULL,
    provider TEXT NOT NULL,
    plan_tier TEXT,
    source TEXT NOT NULL,
    bucket TEXT NOT NULL,
    used_pct REAL,
    remaining_fraction REAL,
    remaining_amount INTEGER,
    token_type TEXT,
    resets_at TEXT,
    eligible INTEGER NOT NULL DEFAULT 1,
    heartbeat INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_quota_history_series ON quota_history(account_id, source, bucket, id);
CREATE INDEX idx_quota_history_account_ts ON quota_history(account_id, ts);
CREATE INDEX idx_quota_history_ts ON quota_history(ts);

-- Grant leases and everything that happened to them: `kind` is `lease` (a
-- token went out), `feedback` (the lessee reported back, with any token
-- usage), `limit` (a quota limit began: grant feedback or a data-plane turn
-- that found the account not yet hard locked), `lock` / `unlock` (the router locked or released the account
-- or one of its models). `lease_id` is a one-way digest, never the token.
CREATE TABLE lease_ledger (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts TEXT NOT NULL,
    kind TEXT NOT NULL,
    source TEXT NOT NULL,
    account_id TEXT NOT NULL,
    lease_id TEXT,
    model TEXT,
    session TEXT,
    node TEXT,
    expires_at TEXT,
    outcome TEXT,
    retry_after_secs INTEGER,
    reason TEXT,
    quota_reset_delay TEXT,
    quota_reset_timestamp TEXT,
    message TEXT,
    lock_kind TEXT,
    lock_until TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    reasoning_tokens INTEGER,
    requests INTEGER,
    interval_start TEXT,
    interval_end TEXT,
    -- When the row's tokens count: `interval_start`, else `ts`.
    attributed_at TEXT NOT NULL,
    api_key_id TEXT,
    report_id TEXT,
    lease_known INTEGER
);
CREATE INDEX idx_lease_ledger_account_ts ON lease_ledger(account_id, ts);
CREATE INDEX idx_lease_ledger_ts ON lease_ledger(ts);
CREATE INDEX idx_lease_ledger_attributed ON lease_ledger(attributed_at);
-- A reporter's `report_id` counts once per account (retries are dropped).
CREATE UNIQUE INDEX idx_lease_ledger_report ON lease_ledger(account_id, report_id)
    WHERE report_id IS NOT NULL;
-- The last limit of an account and model (`Database::limit_open`).
CREATE INDEX idx_lease_ledger_limits ON lease_ledger(account_id, model, id)
    WHERE kind = 'limit';
"#,
    ),
    (
        8,
        r#"
-- Account health (see `crate::account_health`): one row per account. Holds
-- reason codes, counts, a Workspace domain and the last probe's scrubbed,
-- capped error text; never a token or an email address.
CREATE TABLE account_health (
    account_id TEXT PRIMARY KEY,
    state TEXT NOT NULL,
    reason TEXT,
    since TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    epoch_at TEXT,
    last_success_at TEXT,
    enabled INTEGER NOT NULL DEFAULT 1,
    domain TEXT,
    evidence TEXT,
    last_probe TEXT,
    probe_due_at TEXT,
    probe_step INTEGER NOT NULL DEFAULT 0,
    probe_misses INTEGER NOT NULL DEFAULT 0,
    probe_day TEXT,
    probe_day_count INTEGER NOT NULL DEFAULT 0,
    reported_state TEXT,
    reported_reason TEXT,
    reported_at TEXT
);
"#,
    ),
    (
        9,
        r#"
-- Error ledger caller (see `crate::caller`): the client family of the
-- request that failed (`codex-cli`, `claude-code`, `sdk`, `other`, or
-- `unknown` with no request in scope) and where its session key came from
-- (`acp_session_id`, `header`, `body`; NULL with none). Closed enums only:
-- never a User-Agent, session id, email or address. Rows written before
-- this version keep both NULL. The hourly rollup filters on `ts` (its
-- existing index) and groups a bounded window, so no new index.
ALTER TABLE error_events ADD COLUMN client TEXT;
ALTER TABLE error_events ADD COLUMN session_source TEXT;
"#,
    ),
    (
        10,
        r#"
-- Error kinds are snake_case. HTTP-upstream quota rejections were written as
-- the lowercased Debug name `quotaexhausted`, while the harness and backend
-- paths write `quota_exhausted`, so one cause grouped as two kinds.
UPDATE error_events SET kind = 'quota_exhausted' WHERE kind = 'quotaexhausted';
"#,
    ),
    (
        11,
        r#"
-- Speed tiers a source advertises for a model (JSON array of
-- `{speed, wire}`: the canonical speed and the upstream's own request value
-- for it, or `default`, the stored sentinel for standard that is never sent)
-- and the tier it applies by default; NULL: none advertised (unknown).
ALTER TABLE discovered_models ADD COLUMN speeds_json TEXT;
ALTER TABLE discovered_models ADD COLUMN default_speed TEXT;
"#,
    ),
    (
        12,
        r#"
-- Portal sessions signed out before they expired. `id_hash` is the SHA-256
-- hex of the session's random id, never the id itself; `expires_at` is the
-- session's own expiry (Unix seconds), after which the row is pruned.
CREATE TABLE portal_signed_out (
    id_hash TEXT PRIMARY KEY,
    expires_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX idx_portal_signed_out_expires ON portal_signed_out(expires_at);
-- Counts the rows ever added above. It sits beside the session epoch, which
-- every session check reads, so a process notices a sign-out another one
-- stored (the old process of a hot swap still answers open connections).
ALTER TABLE portal_auth ADD COLUMN signed_out_rev INTEGER NOT NULL DEFAULT 0;
"#,
    ),
    (
        13,
        r#"
-- Context window a source advertises for a model, in tokens; NULL: none.
ALTER TABLE discovered_models ADD COLUMN context_window INTEGER;
-- For the prune by age, which runs every minute and else reads every row.
CREATE INDEX idx_thought_signatures_created ON thought_signatures(created_at);
"#,
    ),
];

/// Schema version that added the usage study tables.
pub(crate) const USAGE_STUDY_VERSION: i64 = 7;

/// Undo [`USAGE_STUDY_VERSION`]: no other table references the two, so
/// dropping them (and the version row) restores the earlier schema exactly;
/// the next start re-creates them empty. Account health reads
/// `lease_ledger`, so its evidence restarts empty too, and its `lease` rows
/// prove whose lease grant feedback is about, so feedback on leases from
/// before a restart is refused, except `usage`.
pub(crate) const USAGE_STUDY_DOWN: &str = r#"
DROP TABLE IF EXISTS quota_history;
DROP TABLE IF EXISTS lease_ledger;
DELETE FROM schema_migrations WHERE version = 7;
"#;

/// Every schema version this binary can apply, in order.
pub(crate) fn versions() -> impl Iterator<Item = i64> {
    MIGRATIONS.iter().map(|(v, _)| *v)
}

pub fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    migrate_to(conn, i64::MAX)
}

/// Apply pending migrations up to and including `target`.
pub(crate) fn migrate_to(conn: &Connection, target: i64) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
    )?;
    // Every migration whose version row is missing, in order (not only those
    // above the highest applied: a self-contained migration reverted on its
    // own, like the usage study, is applied again).
    let applied: std::collections::BTreeSet<i64> = {
        let mut st = conn.prepare("SELECT version FROM schema_migrations")?;
        let rows = st.query_map([], |r| r.get::<_, i64>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (version, sql) in MIGRATIONS {
        if !applied.contains(version) && *version <= target {
            conn.execute_batch("BEGIN IMMEDIATE;")?;
            let applied = conn.execute_batch(sql).and_then(|_| {
                conn.execute(
                    "INSERT INTO schema_migrations(version, applied_at) VALUES (?1, ?2)",
                    rusqlite::params![version, chrono::Utc::now().to_rfc3339()],
                )
            });
            match applied {
                Ok(_) => conn.execute_batch("COMMIT;")?,
                Err(e) => {
                    let _ = conn.execute_batch("ROLLBACK;");
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}
