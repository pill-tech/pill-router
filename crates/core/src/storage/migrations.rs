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
];

pub fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    migrate_to(conn, i64::MAX)
}

/// Apply pending migrations up to and including `target`.
pub(crate) fn migrate_to(conn: &Connection, target: i64) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
    )?;
    let current: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |r| r.get(0),
    )?;
    for (version, sql) in MIGRATIONS {
        if *version > current && *version <= target {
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
