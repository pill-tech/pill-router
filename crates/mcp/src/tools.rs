//! MCP tool catalog (SPEC §7): names, descriptions, input schemas, scopes.

use serde_json::{Value, json};

use pill_router_core::usage::ERROR_ROLLUP_MAX_HOURS;

#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    /// Requires the `admin` scope when MCP auth is enabled.
    pub admin: bool,
    pub schema: fn() -> Value,
}

impl ToolDef {
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": (self.schema)(),
            "annotations": {
                "readOnlyHint": !self.admin,
                "destructiveHint": matches!(self.name, "account_remove" | "api_provider_delete" | "model_route_delete" | "reset_spend"),
            }
        })
    }
}

fn empty() -> Value {
    json!({"type": "object", "properties": {}, "additionalProperties": false})
}

fn provider_names() -> Vec<String> {
    pill_router_core::SubscriptionProvider::ALL
        .iter()
        .map(|p| p.as_str().to_string())
        .collect()
}

fn provider_enum() -> Value {
    json!({"type": "string", "enum": provider_names()})
}

/// [`provider_enum`] plus each Antigravity lane shown as its own provider
/// (`antigravity:gemini`, `antigravity:claude_gpt`), next to `antigravity`.
fn forecast_provider_enum() -> Value {
    let ag = pill_router_core::SubscriptionProvider::Antigravity.as_str();
    let mut names = Vec::new();
    for p in provider_names() {
        let lanes = p == ag;
        names.push(p);
        if lanes {
            names.extend(
                pill_router_core::quota::ANTIGRAVITY_LANES
                    .iter()
                    .map(|l| format!("{ag}:{l}")),
            );
        }
    }
    json!({
        "type": "string",
        "enum": names,
        "description": "A provider, or one Antigravity lane (antigravity:gemini, antigravity:claude_gpt) as its own provider."
    })
}

fn strategy_enum() -> Value {
    json!({"type": "string", "enum": [
        "optimal_default", "soonest_7d_reset", "soonest_5h_reset", "family_soonest_reset", "most_remaining",
        "least_active_sessions", "strict_priority", "weighted_lb", "lowest_latency_ewma", "lowest_cost"
    ]})
}

fn tier_schema() -> Value {
    json!({
        "type": "object",
        "required": ["target"],
        "properties": {
            "name": {"type": "string"},
            "strategy": strategy_enum(),
            "target": {"oneOf": [
                {"type": "object", "required": ["kind", "provider"], "properties": {
                    "kind": {"const": "subscription_pool"},
                    "provider": provider_enum(),
                    "accounts": {"type": "array", "items": {"type": "string"}}
                }},
                {"type": "object", "required": ["kind", "providers"], "properties": {
                    "kind": {"const": "api_provider_pool"},
                    "providers": {"type": "array", "items": {"type": "string"}, "minItems": 1}
                }}
            ]}
        }
    })
}

pub const TOOLS: &[ToolDef] = &[
    ToolDef {
        name: "accounts_list",
        description: "List subscription accounts with status, needs_signin, validation_required, expiring grants and live quota buckets.",
        admin: false,
        schema: empty,
    },
    ToolDef {
        name: "accounts_signin_providers",
        description: "Sign-in readiness per provider: whether its OAuth client is configured, and the environment variables or config.toml [signin.<provider>] section still to set. Never returns secrets.",
        admin: false,
        schema: empty,
    },
    ToolDef {
        name: "account_signin_start",
        description: "Begin a remote sign-in (OAuth URL or device code) for a subscription provider. Pass account_id to re-sign an existing account in place.",
        admin: true,
        schema: || {
            json!({"type": "object", "required": ["provider"], "properties": {
                "provider": provider_enum(),
                "label": {"type": "string", "maxLength": 128, "description": "Label for a new account (trimmed; no control characters; unique per provider, ignoring case). Blank uses the generated account id; ignored when re-signing."},
                "account_id": {"type": "string", "description": "Existing account of the same provider to re-sign instead of adding a new one."},
                "http_oauth_enabled": {"type": "boolean", "description": "Whether the new account runs over HTTP OAuth. Left out: on for claude_code, off for every other provider. Refused with account_id (a re-sign keeps the account's setting) and when true for antigravity or muse. For grok, on sends its /v1 chats straight to xAI with the plan's token, which xAI has not said apps like this one may do: it could limit or suspend the account."}
            }})
        },
    },
    ToolDef {
        name: "account_signin_complete",
        description: "Complete a remote sign-in with the callback URL or code. Stores credentials in the encrypted vault.",
        admin: true,
        schema: || {
            json!({"type": "object", "required": ["flow_id"], "properties": {
                "flow_id": {"type": "string"},
                "input": {"type": "string", "description": "Callback URL or authorization code (omit for device flows)."}
            }})
        },
    },
    ToolDef {
        name: "account_health_check",
        description: "Run a live quota/auth probe on one account (or all accounts when account_id is omitted).",
        admin: true,
        schema: || json!({"type": "object", "properties": {"account_id": {"type": "string"}}}),
    },
    ToolDef {
        name: "account_probe",
        description: "Run one isolated validation turn on an account (disabled accounts too): a throwaway session outside the pool that never touches grants, affinity, locks, usage or demand. Returns {ok, error_class, error, latency_ms, model} and updates the account's health. Without `model` it tries the plan's models the session offers, moving on after a model rejection (at most 3).",
        admin: true,
        schema: || {
            json!({"type": "object", "required": ["account_id"], "properties": {
                "account_id": {"type": "string"},
                "model": {"type": "string", "description": "Run exactly this model, no fallback: a route serving the account (name or alias), a model id it serves (its routes or its own model list) or a name a wildcard routes to its provider, one its plan includes; anything else is refused."}
            }})
        },
    },
    ToolDef {
        name: "account_toggle",
        description: "Rename an account, enable/disable it, set its routing priority, or toggle opt-in http_oauth_enabled (rejected for Antigravity and Muse). Pass any combination; status and credentials are kept. For grok, on sends its /v1 chats straight to xAI with the plan's token, which xAI has not said apps like this one may do: it could limit or suspend the account.",
        admin: true,
        schema: || {
            json!({"type": "object", "required": ["account_id"], "properties": {
                "account_id": {"type": "string"},
                "label": {"type": "string", "maxLength": 128, "description": "New display label (trimmed; no control characters; unique per provider, ignoring case)."},
                "enabled": {"type": "boolean"},
                "http_oauth_enabled": {"type": "boolean"},
                "routing_priority": {"type": "string", "enum": ["use_first", "normal", "save_for_last", "rest"], "description": "use_first: served before normal accounts of its tier; save_for_last: only after them; rest: takes no requests (sessions on it move to another account)."}
            }})
        },
    },
    ToolDef {
        name: "account_model_lock_clear",
        description: "Clear the lock on one model of an account (as accounts_list model_locks[].model names it), such as a learned model exclusion, so the router tries that model on that account again. Never touches the account-wide lock or a transient (overload) lock on that model. Returns {cleared, model, account}; cleared is false when that model held no lock to clear.",
        admin: true,
        schema: || {
            json!({"type": "object", "required": ["account_id", "model"], "properties": {
                "account_id": {"type": "string"},
                "model": {"type": "string", "minLength": 1, "maxLength": 256, "description": "The locked model, exactly as model_locks[].model shows it."}
            }})
        },
    },
    ToolDef {
        name: "account_remove",
        description: "Remove an account and wipe its vault entry.",
        admin: true,
        schema: || json!({"type": "object", "required": ["account_id"], "properties": {"account_id": {"type": "string"}}}),
    },
    ToolDef {
        name: "quotas_summary",
        description: "Plain-English runway, pooled capacity across all models and providers, cache hit rate and attention flags. With Workspace Team estimates configured, estimated seats count at their estimate, marked `quota_estimated` / `estimated_accounts`, and `capacity.estimates` lists each domain pool; `quota_known` stays real quota only.",
        admin: false,
        schema: empty,
    },
    ToolDef {
        name: "quotas_forecast",
        description: "Hourly projection with and without smart resets: usable capacity, hourly outcome (covered, tight, paid_api, outage, idle), per-account swimlanes, upcoming unlocks, weekly quota at risk of expiring unused and paid-API spill. With Workspace Team estimates configured, runways and swimlanes resting on them carry `estimated` and the forecast `estimates_applied`. What-if (read-only): demand_multiplier, offline_accounts and preview_grant_id add `what_if` with the change in plain English.",
        admin: false,
        schema: || {
            json!({"type": "object", "properties": {
                "horizon_hours": {"type": "integer", "minimum": 1, "maximum": 720, "description": "Exact horizon in hours (e.g. 24, 48, 168, 336); wins over days."},
                "days": {"type": "integer", "minimum": 1, "maximum": 30},
                "provider": forecast_provider_enum(),
                "group": {"type": "string", "description": "Model group: a scoped weekly allowance (e.g. opus) or an Antigravity family (e.g. gemini)."},
                "demand_multiplier": {"type": "number", "minimum": 0.25, "maximum": 4.0, "description": "What-if: scale forecast demand (e.g. 1.5 for 50% more work)."},
                "offline_accounts": {"type": "array", "items": {"type": "string"}, "description": "What-if: account ids to simulate as offline."},
                "preview_grant_id": {"type": "string", "description": "What-if: a banked reset to simulate as used now."}
            }})
        },
    },
    ToolDef {
        name: "resets_plan",
        description: "Banked-reset plan: recommendations, explanations and routing hints.",
        admin: false,
        schema: empty,
    },
    ToolDef {
        name: "reset_spend",
        description: "Redeem a banked reset grant now (idempotent request_id; never double-spends). With dry_run, only preview what using it now would change; nothing is spent.",
        admin: true,
        schema: || json!({"type": "object", "required": ["grant_id"], "properties": {"grant_id": {"type": "string"}, "dry_run": {"type": "boolean", "default": false, "description": "Preview only: no spend, no lock, nothing stored."}}}),
    },
    ToolDef {
        name: "reset_policy_set",
        description: "Toggle global auto-consume or set a per-provider / per-grant override (inherit | auto | suggest_only | hold).",
        admin: true,
        schema: || {
            json!({"type": "object", "properties": {
                "auto_consume_enabled": {"type": "boolean"},
                "provider": provider_enum(),
                "grant_id": {"type": "string"},
                "mode": {"type": "string", "enum": ["inherit", "auto", "suggest_only", "hold"]}
            }})
        },
    },
    ToolDef {
        name: "models_list",
        description: "List explicit and discovered models with their source and effective health, plus the wildcard rules in force.",
        admin: false,
        schema: empty,
    },
    ToolDef {
        name: "models_catalog_refresh",
        description: "Ask providers for their model lists now (every enabled subscription account and every API provider with discovery on, or one source). Returns what was refreshed and per-source errors; secrets are never included.",
        admin: true,
        schema: || {
            json!({"type": "object", "properties": {
                "source_kind": {"type": "string", "enum": ["subscription", "api_provider"]},
                "source_id": {"type": "string"}
            }})
        },
    },
    ToolDef {
        name: "model_route_get",
        description: "Inspect the ordered tiers and strategies of one canonical model.",
        admin: false,
        schema: || json!({"type": "object", "required": ["model"], "properties": {"model": {"type": "string"}}}),
    },
    ToolDef {
        name: "model_route_set",
        description: "Create or replace a canonical model route (ordered tiers and per-tier strategy). Omitted `efforts` / `default_effort` and `speeds` / `default_speed` keep the route's current values; `null` or `[]` clears them. `display_name`, `context_window` (tokens) and `input_modalities` (text is implied; unset: text and images) work the same: omitted keeps, `null` clears. `speeds` are canonical speed tiers (`flex`, `standard`, `fast`, `ultrafast`); `[\"standard\"]` marks a route known to run at standard only. Optional `provider_upstream_models` sets, in the same write, the upstream model each named API provider sends for this route (`null`, blank or the route's own name removes the mapping); providers left out keep theirs.",
        admin: true,
        schema: || {
            json!({"type": "object", "required": ["model", "tiers"], "properties": {
                "model": {"type": "string"},
                "aliases": {"type": "array", "items": {"type": "string"}},
                "image_generation": {"type": "boolean"},
                "display_name": {"type": ["string", "null"], "minLength": 1, "maxLength": 128},
                "context_window": {"type": ["integer", "null"], "minimum": 1, "maximum": 100_000_000},
                "input_modalities": {"type": ["array", "null"], "items": {"type": "string", "enum": ["text", "image", "pdf", "audio", "video", "file"]}},
                "efforts": {"type": ["array", "null"], "items": {"type": "string", "pattern": "^[a-z0-9_-]{1,32}$"}},
                "default_effort": {"type": ["string", "null"], "pattern": "^[a-z0-9_-]{1,32}$"},
                "speeds": {"type": ["array", "null"], "items": {"type": "string", "enum": ["flex", "standard", "fast", "ultrafast"]}},
                "default_speed": {"type": ["string", "null"], "enum": ["flex", "standard", "fast", "ultrafast", null]},
                "provider_upstream_models": {"type": "object", "additionalProperties": {"type": ["string", "null"]}},
                "tiers": {"type": "array", "minItems": 1, "items": tier_schema()}
            }})
        },
    },
    ToolDef {
        name: "model_route_delete",
        description: "Delete a canonical model route.",
        admin: true,
        schema: || json!({"type": "object", "required": ["model"], "properties": {"model": {"type": "string"}}}),
    },
    ToolDef {
        name: "api_provider_list",
        description: "List custom API providers with dialect, aliases, caps, health and key hints (never the keys).",
        admin: false,
        schema: empty,
    },
    ToolDef {
        name: "api_provider_upsert",
        description: "Create or update a custom API provider. New api_keys are sealed in the vault and never returned.",
        admin: true,
        schema: || {
            json!({"type": "object", "required": ["id", "dialect", "base_url"], "properties": {
                "id": {"type": "string"},
                "name": {"type": "string"},
                "dialect": {"type": "string", "enum": ["openai_chat", "openai_responses", "anthropic_messages", "gemini_native"]},
                "base_url": {"type": "string"},
                "api_keys": {"type": "array", "items": {"type": "string"}},
                "headers": {"type": "object", "additionalProperties": {"type": "string"}},
                "model_aliases": {"type": "object", "additionalProperties": {"type": "string"}},
                "transforms": {"type": "object"},
                "daily_cap_usd": {"type": ["number", "null"]},
                "monthly_cap_usd": {"type": ["number", "null"]},
                "weight": {"type": "integer", "minimum": 1},
                "priority": {"type": "integer"},
                "pricing": {"type": "object"},
                "enabled": {"type": "boolean"},
                "discovery": {"type": "object", "properties": {
                    "enabled": {"type": "boolean"},
                    "include": {"type": "array", "items": {"type": "string"}},
                    "exclude": {"type": "array", "items": {"type": "string"}},
                    "models_path": {"type": ["string", "null"]}
                }}
            }})
        },
    },
    ToolDef {
        name: "api_provider_models",
        description: "List the models one API provider offers right now (from its model list, with the provider's own key), for picking a model to route. Works whether or not the provider's discovery is on and never adds the models to the catalog. Answers are reused for 5 minutes unless `refresh` is true. Returns `{provider_id, models: [{id, display_name?, image_generation, efforts?, default_effort?}], cached, fetched_at, truncated?}` (`truncated` is set when the list held more than 5000 models); secrets are never included.",
        admin: true,
        schema: || {
            json!({"type": "object", "required": ["id"], "properties": {
                "id": {"type": "string"},
                "refresh": {"type": "boolean"}
            }})
        },
    },
    ToolDef {
        name: "api_provider_delete",
        description: "Delete a custom API provider and its stored keys. Reports the model routes (`routes_updated`) and wildcard rules (`wildcards_updated`, `wildcards_removed`) it was taken out of.",
        admin: true,
        schema: || json!({"type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}}),
    },
    ToolDef {
        name: "route_test",
        description: "Dry-run routing: exact tier/account selected, affinity match and fallback chain.",
        admin: false,
        schema: || {
            json!({"type": "object", "required": ["model"], "properties": {
                "model": {"type": "string"},
                "session": {"type": "string"}
            }})
        },
    },
    ToolDef {
        name: "route_preview",
        description: "Which account or API provider serves a model next, up to 3 alternates behind it, and why every other target is skipped, in plain English with reset times. Read-only.",
        admin: false,
        schema: || {
            json!({"type": "object", "required": ["model"], "properties": {
                "model": {"type": "string"},
                "session": {"type": "string"}
            }})
        },
    },
    ToolDef {
        name: "usage_series",
        description: "Zero-filled usage time series (hourly up to 168 hours, daily beyond) grouped by target, model or provider: top 8 plus other, with totals, cache hit rate and savings against paid API prices.",
        admin: false,
        schema: || {
            json!({"type": "object", "properties": {
                "hours": {"type": "integer", "minimum": 1, "maximum": 720},
                "group": {"type": "string", "enum": ["target", "model", "provider"]}
            }})
        },
    },
    ToolDef {
        name: "usage_stats",
        description: "Per-model internal burn, cache-hit rates, subscription value vs paid API spend.",
        admin: false,
        schema: || json!({"type": "object", "properties": {"hours": {"type": "integer", "minimum": 1, "maximum": 720}}}),
    },
    ToolDef {
        name: "errors_recent",
        description: "Recent failures with upstream vs local provenance, each with its client family (codex-cli, claude-code, sdk, other; unknown with no request) and session key source. With rollup_hours, also failure counts per UTC hour and {client, model, kind}.",
        admin: false,
        schema: || {
            json!({"type": "object", "properties": {
                "limit": {"type": "integer", "minimum": 1, "maximum": 500},
                "rollup_hours": {"type": "integer", "minimum": 1, "maximum": ERROR_ROLLUP_MAX_HOURS, "description": "Add `rollup`: hourly counts over this many hours, the current one included."}
            }})
        },
    },
    ToolDef {
        name: "events_recent",
        description: "Plain-English activity log, newest first: account switches, accounts paused at their limit, banked resets used, paid-API spill, sign-in alerts and operator changes. Page with before_id (the previous page's next_before_id).",
        admin: false,
        schema: || {
            json!({"type": "object", "properties": {
                "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "Default 50."},
                "kind": {"type": "string", "enum": ["account_switch", "quota_lock", "reset_redeemed", "paid_api_spill", "signin_alert", "account_control"]},
                "account_id": {"type": "string"},
                "provider": provider_enum(),
                "since": {"type": "string", "format": "date-time", "description": "Only events at or after this time (RFC 3339)."},
                "before_id": {"type": "integer", "minimum": 1, "description": "Only events older than this event id."}
            }})
        },
    },
    ToolDef {
        name: "diagnostics_cache_recent",
        description: "Recent served replies' prompt-cache diagnostics (cache lane, route switch reason, prefix digests, cache read/write tokens with the 5m/1h split), newest first, looked up by the message id the client received and/or time. Held in memory only; private requests are never recorded.",
        admin: false,
        schema: || {
            json!({"type": "object", "properties": {
                "message_ids": {"type": "array", "maxItems": 256,
                                "items": {"type": "string", "maxLength": 128}},
                "since_ms": {"type": "integer"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000}
            }, "additionalProperties": false})
        },
    },
];

pub fn find(name: &str) -> Option<&'static ToolDef> {
    TOOLS.iter().find(|t| t.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forecast_providers_extend_the_provider_enum_with_antigravity_lanes() {
        let base = provider_enum()["enum"].clone();
        let forecast = forecast_provider_enum()["enum"].clone();
        let base: Vec<&str> = base
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let forecast: Vec<&str> = forecast
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            base,
            ["claude_code", "codex", "antigravity", "muse", "grok"]
        );
        assert_eq!(
            forecast,
            [
                "claude_code",
                "codex",
                "antigravity",
                "antigravity:gemini",
                "antigravity:claude_gpt",
                "muse",
                "grok"
            ]
        );
    }
}
