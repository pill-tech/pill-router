export type Provider = "claude_code" | "codex" | "antigravity" | "muse"
export type Dialect = "openai_chat" | "openai_responses" | "anthropic_messages" | "gemini_native"
export type Strategy =
  | "optimal_default"
  | "soonest_7d_reset"
  | "soonest_5h_reset"
  | "family_soonest_reset"
  | "most_remaining"
  | "least_active_sessions"
  | "strict_priority"
  | "weighted_lb"
  | "lowest_latency_ewma"
  | "lowest_cost"
export type ConsumeMode = "inherit" | "auto" | "suggest_only" | "hold"
export type EffectiveConsume = "auto" | "suggest_only" | "hold"
export type Iso = string

export interface QuotaBucket {
  key: string
  used_pct: number
  resets_at: Iso | null
  allowance_of_weekly?: number | null
  independent?: boolean
  eligible?: boolean
  ineligible_reason?: string | null
}

export interface QuotaLock {
  kind: "transient" | "hard"
  rejected_at: Iso
  until: Iso
  reason: string
}

/** A lock on one model of an account, such as a model its plan does not include. */
export interface ModelQuotaLock extends QuotaLock {
  model: string
}

export type GrantScope = { type: "all_models" } | { type: "scoped"; value: string }

export interface AccountGrant {
  id: string
  label: string
  scope: GrantScope
  clears: Array<"five_hour" | "seven_day" | "scoped_weekly">
  restarts_week: boolean
  /** A scoped reset that also refunds that model's share of the 5-hour and weekly limits. */
  gives_back_weekly?: boolean
  requires_limit: boolean
  expires_at: Iso | null
  usable_now: boolean
  resets_left: number
  expiring_soon: boolean
  effective_mode: EffectiveConsume
}

export interface Account {
  id: string
  provider: Provider
  label: string
  plan_tier: string
  enabled: boolean
  http_oauth_enabled: boolean
  http_oauth_supported: boolean
  status: string
  needs_signin: boolean
  validation_required: boolean
  expiring_soon: boolean
  last_error: string | null
  last_checked_at: Iso | null
  credential_expires_at: Iso | null
  buckets: QuotaBucket[]
  lock: QuotaLock | null
  model_locks?: ModelQuotaLock[]
  active_sessions: number
  grants: AccountGrant[]
}

export interface Runway {
  provider: Provider
  days_runway: number
  runs_dry_at: Iso | null
  days_runway_with_resets: number
  runs_dry_at_with_resets: Iso | null
  hours_gained: number
  api_usd_saved: number
  reason: string
  /** False when no usage is forecast; `days_runway` is then not a countdown. Missing on older routers. */
  has_demand?: boolean
  /** Length of the planning horizon in days. Missing on older routers. */
  horizon_days?: number
}

export type AccountAttention = { kind: "needs_signin" | "validation_required" | "locked"; account_id: string; provider: Provider }

/** One API provider model whose upstream reported a credit problem. */
export type CreditAttention = {
  kind: "low_credit" | "credit_exhausted"
  provider_id: string
  provider_name: string
  model: string
  message: string
  at: Iso
}

export type Attention =
  | AccountAttention
  | { kind: "grant_expiring"; grant_id: string; account_id: string; expires_at: Iso }
  | CreditAttention

export interface ModelPool {
  model: string
  subscription_accounts_available: number
  pooled_remaining_pct: number
  api_fallback_providers: number
}

export interface QuotasSummary {
  headline: string
  runway: Runway[]
  models: ModelPool[]
  cache_hit_rate_24h: number
  attention: Attention[]
  auto_consume_enabled: boolean
  planner_summary: string
}

export interface OverviewResponse {
  summary: QuotasSummary
  accounts: Account[]
}

export interface ForecastPoint {
  t: Iso
  without_resets: number
  with_resets: number
  api_spill_usd_without: number
  api_spill_usd_with: number
}

export interface ValueBreakdown {
  avoided_api_fallback_usd: number
  recovered_working_hours: number
  recovered_hours_value_usd: number
  forfeited_natural_refill_usd: number
  unused_grant_opportunity_cost: number
  net_value_usd: number
}

export interface ForecastResponse {
  horizon_hours: number
  runway: Runway[]
  series: Partial<Record<Provider, ForecastPoint[]>>
  value: ValueBreakdown
}

export type RecommendationAction =
  | { type: "wait" }
  | { type: "spend_now" }
  | { type: "schedule_at"; at: Iso }
  | { type: "harvest" }
  | { type: "hold" }

export interface Recommendation {
  grant_id: string
  account_id: string
  provider: Provider
  label: string
  action: RecommendationAction
  effective_mode: EffectiveConsume
  scheduled_at: Iso | null
  expires_at: Iso | null
  hours_gained: number
  api_usd_saved: number
  forfeited_refill_usd: number
  net_value_usd: number
  trigger: "shortfall_rescue" | "expiry_harvest" | "none"
  reason: string
}

export type RedemptionStatus = "pending" | "in_flight" | "redeemed" | "rejected" | "ambiguous"

export interface Redemption {
  request_id: string
  grant_id: string
  account_id: string
  status: RedemptionStatus
  detail: string
  attempts: number
  trigger: string
  created_at: Iso
  updated_at: Iso
}

export interface ResetPlan {
  generated_at: Iso
  horizon_hours: number
  recommendations: Recommendation[]
  runway: Runway[]
  value: ValueBreakdown
  summary: string
}

export interface ResetPolicy {
  auto_consume_enabled: boolean
  per_provider: Partial<Record<Provider, ConsumeMode>>
  per_grant: Record<string, ConsumeMode>
}

/** Body of `POST /api/resets/policy`: the global switch, or one `mode` for a provider or a grant. */
export type ResetPolicyBody =
  | { auto_consume_enabled: boolean }
  | { provider: Provider; mode: ConsumeMode }
  | { grant_id: string; mode: ConsumeMode }

export interface ResetsResponse {
  auto_consume_enabled: boolean
  plan: ResetPlan
  recent_redemptions: Redemption[]
  /** Newer routers return the stored overrides; older ones only `auto_consume_enabled`. */
  policy?: ResetPolicy
}

export interface SpendResponse {
  redemption: Redemption
}

export type TierTarget =
  | { kind: "subscription_pool"; provider: Provider; accounts: string[] }
  | { kind: "api_provider_pool"; providers: string[] }

export interface RouteTier {
  name?: string | null
  strategy: Strategy
  target: TierTarget
}

export interface ModelRoute {
  model: string
  aliases: string[]
  image_generation: boolean
  tiers: RouteTier[]
}

export interface ModelListEntry {
  model: string
  aliases: string[]
  image_generation: boolean
  tiers: number
  health: { available: boolean; targets: number; first?: string | null; reason?: string }
}

export type BreakerState = "closed" | "open" | "half_open"

/** Breaker of one upstream model on a provider that has failed recently. */
export interface ModelBreakerHealth {
  model: string
  breaker: BreakerState
  open_until: Iso | null
  consecutive_failures: number
  probe_in_flight: boolean
}

/**
 * Latest credit problem an API provider's upstream reported. `low_credit`: credit is left but too
 * little for some requests (the provider stays available). `exhausted`: none left for `model`.
 */
export interface CreditWarning {
  kind: "low_credit" | "exhausted"
  model: string
  at: Iso
  message: string
  upstream_status?: number
}

/**
 * `available` / `skip_reason` are provider-wide (disabled, spend caps). Breakers are per upstream
 * model in `model_breakers`; `breaker`, `open_until` and `consecutive_failures` summarise the worst.
 */
export interface ProviderHealth {
  id: string
  name: string
  dialect: string
  enabled: boolean
  breaker: BreakerState
  open_until: Iso | null
  consecutive_failures: number
  ewma_ttft_ms: number | null
  in_flight: number
  spend_today_usd: number
  spend_month_usd: number
  daily_cap_usd: number | null
  monthly_cap_usd: number | null
  key_count: number
  key_hints: string[]
  available: boolean
  skip_reason: string | null
  model_breakers?: ModelBreakerHealth[]
  credit_warning?: CreditWarning | null
}

/**
 * Body of `POST /api/providers` and `PUT /api/providers/{id}`. A cap set to `null` clears it;
 * a cap left out keeps its saved value.
 */
export interface ProviderBody {
  id: string
  name: string
  dialect: Dialect
  base_url: string
  api_keys: string[]
  model_aliases: Record<string, string>
  daily_cap_usd?: number | null
  monthly_cap_usd?: number | null
}

export interface ApiProvider {
  id: string
  name: string
  dialect: Dialect
  base_url: string
  enabled: boolean
  headers: Record<string, string>
  model_aliases: Record<string, string>
  daily_cap_usd: number | null
  monthly_cap_usd: number | null
  weight: number
  priority: number
  keys: Array<{ id: string; hint: string }>
  health?: ProviderHealth
}

export type AffinityDecision =
  | { decision: "none" }
  | { decision: "new_binding" }
  | { decision: "hit"; target: string }
  | { decision: "wait_then_use"; target: string; wait_ms: number }
  | { decision: "failover"; from: string; reason: string }
  | { decision: "cold_rotation"; from: string; to: string; idle_secs: number }

export interface PlannedTier {
  tier_index: number | null
  strategy: Strategy
  provider?: Provider
  candidates?: Array<{ account_id: string; provider: Provider; wait_ms: number | null; remaining_pct: number; hint_weight: number; reason: string }>
  providers?: string[]
  skipped: Array<[string, string]>
}

export interface RouteTestReport {
  model: string
  session: string | null
  ok: boolean
  error: string | null
  affinity: AffinityDecision | null
  chain: string[]
  selected: string | null
  plan: { tiers: PlannedTier[] } | null
  api_tiers: Array<{ tier_index: number | null; strategy: Strategy; order: string[]; pool_skipped: Array<[string, string]> }>
  skipped: Array<[string, string]>
}

/** `account_id` re-authenticates that account in place; omit it to add a new one. */
export interface SigninStartBody {
  provider: Provider
  label: string
  account_id?: string
}

export interface SigninStart {
  flow_id: string
  provider: Provider
  kind: "oauth_url" | "device_code"
  auth_url: string
  user_code: string | null
  expires_at: Iso
  instructions: string
}

/** `GET /api/accounts/signin/providers`: non-secret sign-in readiness. */
export interface SigninProviderStatus {
  provider: Provider
  kind: "oauth_url" | "device_code"
  ready: boolean
  /** Environment variables still to set. */
  missing: string[]
  env_vars: string[]
  /** `config.toml` section, e.g. `signin.antigravity`. */
  config_section: string | null
  hint: string | null
}

export interface SigninProviders {
  providers: SigninProviderStatus[]
}

export interface SigninComplete {
  result: { account_id: string; provider: Provider; status: string; plan_tier: string | null; probe_error: string | null }
  account: Account | null
}

export interface UsageTotals {
  requests: number
  input_tokens: number
  output_tokens: number
  reasoning_tokens: number
  cache_read_tokens: number
  cache_write_tokens: number
  cache_hit_rate: number
  api_equiv_usd: number
  actual_api_usd: number
}

export interface UsageResponse {
  window_hours: number
  overall: { requests: number; cache_hit_rate: number; subscription_value_usd: number; paid_api_usd: number }
  by_model: Record<string, UsageTotals>
  by_target: Record<string, UsageTotals>
}

export interface ErrorEvent {
  ts: Iso
  provenance: "upstream" | "local"
  model: string | null
  target: string | null
  status: number | null
  kind: string
  message: string
}

export interface ErrorsResponse {
  errors: ErrorEvent[]
  counts: { upstream: number; local: number }
}

export interface AuthStatus {
  portal_auth: "none" | "password"
  authenticated: boolean
}

export interface AuthSettings {
  api: "none" | "api_keys"
  portal: "none" | "password"
  mcp: "none" | "bearer_tokens"
  mcp_accept_api_keys: boolean
  /** Open MCP (`mcp: "none"`) gets admin tools while the portal needs a password. Off means read-only. */
  mcp_open_admin: boolean
  portal_password_set: boolean
}

export type AuthSettingsBody = Partial<Omit<AuthSettings, "portal_password_set">> & { password?: string }

export interface ApiKeyRecord {
  id: string
  name: string
  key_hint: string
  allowed_models: string[]
  rate_limit_rpm: number | null
  monthly_cap_usd: number | null
  spent_month: string
  spent_usd: number
  expires_at: Iso | null
  created_at: Iso
}

export interface McpTokenRecord {
  id: string
  name: string
  token_hint: string
  scope: "read_only" | "admin"
  expires_at: Iso | null
  created_at: Iso
}
