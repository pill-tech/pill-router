export type Provider = "claude_code" | "codex" | "antigravity" | "muse" | "grok"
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

/** `POST /api/accounts/{id}/model-locks/clear`: whether a lock was cleared, and the account as it now stands. */
export interface ModelLockClear {
  cleared: boolean
  model: string
  account: Account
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

/** When a Claude Code login ends: at some moment of this range. Only signing in again starts another. */
export interface LoginEnds {
  earliest: Iso
  latest: Iso
  /** Counted from the sign-in: Anthropic gave no date. */
  estimated: boolean
}

/** How eagerly the router draws on an account. `rest` takes no requests at all. */
export type RoutingPriority = "use_first" | "normal" | "save_for_last" | "rest"

export interface Account {
  id: string
  provider: Provider
  label: string
  plan_tier: string
  /** True while a just-signed-in Workspace account's plan is still being read. */
  plan_tier_pending?: boolean
  /** The signed-in account's email, when the provider shares it. */
  email?: string | null
  enabled: boolean
  /** Missing on routers older than routing priorities (reads as `normal`). */
  routing_priority?: RoutingPriority
  http_oauth_enabled: boolean
  http_oauth_supported: boolean
  status: string
  needs_signin: boolean
  validation_required: boolean
  expiring_soon: boolean
  last_error: string | null
  /** Why a Grok account connected straight to xAI serves nothing: it then counts as excluded. Missing on older routers. */
  direct_problem?: "cli_too_old" | "bad_sign_in_file" | null
  last_checked_at: Iso | null
  credential_expires_at: Iso | null
  /** Null on an account that needs a sign-in, and for every provider but Claude Code. Missing on older routers. */
  login_ends?: LoginEnds | null
  buckets: QuotaBucket[]
  lock: QuotaLock | null
  model_locks?: ModelQuotaLock[]
  active_sessions: number
  grants: AccountGrant[]
  /** What Google says about an Antigravity plan beyond its quota windows. Missing on older routers. */
  plan_details?: PlanDetails | null
  /** Whether the account actually serves. Missing on routers older than account health. */
  account_health?: AccountHealth | null
}

// ------------------------------------------------------------------ account health

export type HealthState = "healthy" | "unverified" | "suspect" | "broken"
export type HealthReason = "NEVER_SERVED" | "PERSISTENT_FAILURE" | "TENANT_DRAIN" | "AUTH" | "SIGNIN" | "PROBE_FAILED"
export type ProbeErrorClass = "quota" | "auth" | "permission" | "tos_suspended" | "model_disabled" | "unknown"
export type ProbeTrigger = "auto" | "recheck" | "manual"

export interface HealthEvidence {
  failed: number
  succeeded: number
  window_attempts: number
  window_succeeded: number
}

/** One test turn the router sent through an account. */
export interface HealthProbe {
  at: Iso
  ok: boolean
  error_class: ProbeErrorClass | null
  error: string | null
  latency_ms: number
  model: string | null
  trigger: ProbeTrigger | null
}

export interface AccountHealth {
  state: HealthState
  reason: HealthReason | null
  since: Iso
  /** Whether routing acts on the state (`[health] enforce`). */
  enforced: boolean
  /** Broken and enforced: the account takes no traffic. */
  excluded: boolean
  /** The Google Workspace domain, when it has one. */
  domain: string | null
  evidence: HealthEvidence | null
  last_success_at: Iso | null
  last_probe: HealthProbe | null
  /** When the router tests the account next; null when it does not test it automatically. */
  next_probe_at: Iso | null
  /** False when the provider has no test turn (`POST /api/accounts/{id}/probe` answers 501). */
  probe_supported: boolean
  /** Whether the router tests the account on its own (by default only Antigravity accounts). */
  auto_probe: boolean
  /** A test turn on the account is running now. */
  probing: boolean
}

/** `POST /api/accounts/{id}/probe`. */
export interface ProbeResult {
  ok: boolean
  error_class: ProbeErrorClass | null
  error: string | null
  latency_ms: number
  model: string | null
  at: Iso
  account_health: AccountHealth
}

/** A Workspace domain whose every seat stopped serving at once. */
export interface DrainedDomain {
  domain: string
  /** One plan, or several joined with ", ". */
  plan_tier: string
  accounts: string[]
  since: Iso
}

/** `summary.account_health` on `GET /api/overview`. */
export interface AccountHealthSummary {
  counts: Record<HealthState, number>
  /** Enabled accounts the flags name (suspect or broken); accounts needing sign-in or verification are left out. */
  attention: number
  enforced: boolean
  drained_domains: DrainedDomain[]
}

/** Display-only plan details an Antigravity poll reads (every field optional). */
export interface PlanDetails {
  workspace_user?: boolean
  quota_override?: { label?: string; description?: string }
  credits?: Array<{ credit_type?: string; amount?: number; minimum_for_usage?: number }>
  model_availability?: Record<string, { state?: string; explanation?: string }>
  banked_resets?: Array<{ label?: string; expires_at?: Iso; claimable?: boolean; ineligible_reason?: string; remaining?: number; bucket_ids?: string[] }>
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
  /** The model lane this runway is for (`gemini` or `claude_gpt` on Antigravity); missing for single-lane providers. */
  group?: string | null
  /** An estimated Workspace Team seat serves in this lane: the runway rests partly on estimates. Missing reads as false. */
  estimated?: boolean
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

/**
 * An enabled account that is suspect or broken, outside any domain drained right now. A seat that keeps its
 * `TENANT_DRAIN` reason after its domain recovered comes as one of these, with its `domain`.
 */
export type HealthAttention = {
  kind: "account_health"
  account_id: string
  provider: Provider
  state: "suspect" | "broken"
  reason: HealthReason | null
  since: Iso
  domain?: string
}

/** One Workspace domain whose seats are all drained right now, in place of one alert per seat. */
export type TenantDrainAttention = {
  kind: "tenant_drain"
  domain: string
  provider: Provider
  plan_tier: string
  /** The domain's seats (account ids). */
  accounts: string[]
  reason: "TENANT_DRAIN"
  since: Iso
}

/** All enabled accounts whose Claude Code login ends soon, as one item. They still work, so no count includes them. */
export type LoginsEndingAttention = LoginEnds & { kind: "logins_ending"; provider: Provider; accounts: string[] }

export type Attention =
  | AccountAttention
  | { kind: "grant_expiring"; grant_id: string; account_id: string; expires_at: Iso }
  | CreditAttention
  | HealthAttention
  | TenantDrainAttention
  | LoginsEndingAttention

export interface ModelPool {
  model: string
  subscription_accounts_available: number
  /** Tier-weighted share the model can draw now, 0..100 (skipped accounts count as 0; unmetered ones are left out). */
  pooled_remaining_pct: number
  /** Accounts serving the model unmetered (a Gemini model on a polled, signed-in Workspace plan), left out of the pooled share. Always 0 on a third-party model. */
  unmetered_accounts?: number
  /** False when every account behind the model was left out of the pooled share (unmetered, or not polled yet): the pooled share is no reading. */
  quota_known?: boolean
  /** Estimated Workspace Team seats count in the pooled share at their estimate. Missing reads as false. */
  quota_estimated?: boolean
  estimated_accounts?: number
  api_fallback_providers: number
  ready_accounts?: number
  waiting_accounts?: number
  next_account_id?: string | null
  next_account_label?: string | null
}

/** Last-24h totals in `summary.usage_24h`. Token fields are missing on routers that only send the money totals. */
export interface Usage24h {
  requests: number
  input_tokens?: number
  output_tokens?: number
  reasoning_tokens?: number
  cache_read_tokens?: number
  cache_write_tokens?: number
  api_equiv_usd: number
  actual_api_usd: number
  saved_vs_api_usd: number
  cache_hit_rate: number
}

export interface QuotasSummary {
  headline: string
  runway: Runway[]
  models: ModelPool[]
  cache_hit_rate_24h: number
  attention: Attention[]
  auto_consume_enabled: boolean
  planner_summary: string
  /** Missing on routers older than the capacity snapshot. */
  usage_24h?: Usage24h
  /** Missing on routers older than account health. */
  account_health?: AccountHealthSummary | null
}

// ------------------------------------------------------------------ capacity (all percentages are 0..100)

export type AccountState = "disabled" | "needs_signin" | "locked" | "week_spent" | "group_spent" | "waiting_5h" | "ready"
export type CalibrationSource = "measured" | "borrowed" | "nominal"

export interface ScopedCapCapacity {
  scope: string
  left_pct: number
  resets_at: Iso | null
  independent: boolean
  eligible: boolean
  ineligible_reason: string | null
}

export interface FamilyCapacity {
  family: string
  short_left_pct: number | null
  short_resets_at: Iso | null
  week_left_pct: number | null
  week_resets_at: Iso | null
  usable_now_pct: number
  trapped_week_pct: number
  eligible: boolean
  ineligible_reason: string | null
  /** Its windows are estimated (a Workspace Team seat's Gemini family). Missing reads as false. */
  estimated?: boolean
}

export interface AccountCapacity {
  account_id: string
  label: string
  provider: Provider
  plan_tier: string
  enabled: boolean
  tier_weight: number
  calibrated: boolean
  calibration_source: CalibrationSource
  /** Real quota only: an estimate never counts. */
  quota_known: boolean
  /** Only estimated windows back its figures (a Workspace Team seat). Missing reads as false. */
  quota_estimated?: boolean
  state: AccountState
  low: boolean
  /** Window bounding `usable_now_pct`: `five_hour`, `seven_day`, `spend_cap`, `lock`, or null. */
  binding: string | null
  short_left_pct: number | null
  short_resets_at: Iso | null
  week_left_pct: number | null
  week_resets_at: Iso | null
  /** Spendable now: bounded by every window. */
  usable_now_pct: number
  /** Weekly share left that a full 5h window (or a gate) keeps out of reach now. */
  trapped_week_pct: number
  unlock_at: Iso | null
  unlock_adds_pct: number
  /** 0-based place in the router's serving order: 0 is the next account to serve; null when not serving. */
  route_rank: number | null
  /** The operator's priority. Missing on older routers (reads as `normal`). A resting account serves nothing. */
  routing_priority?: RoutingPriority
  /**
   * Broken and left out of routing by account health, or with a `direct_problem`: serves nothing (`binding` "excluded", usable 0, its room
   * trapped, never low, never the next unlock). Missing on older routers; the portal also reads `account_health`.
   */
  excluded?: boolean
  scoped_caps: ScopedCapCapacity[]
  families: FamilyCapacity[]
  exhausted_scopes: string[]
  updated_at: Iso | null
}

export interface StateCounts {
  total: number
  enabled: number
  ready: number
  low: number
  waiting_5h: number
  week_spent: number
  group_spent: number
  locked: number
  needs_signin: number
  disabled: number
  /** Accounts set to rest (and not disabled, needing sign-in or locked), counted here instead of under their quota state. */
  resting?: number
  /** Excluded accounts (see `AccountCapacity.excluded`), counted here instead of under locked, resting or their quota state. */
  excluded?: number
}

export interface NextUnlock {
  at: Iso
  account_id: string
  account_label: string
  kind: AccountState
  adds_account_pct: number
  adds_pool_pct: number
  /** The unlocking account's figures are estimated (a Workspace Team seat). Missing reads as false. */
  estimated?: boolean
}

export interface ModelGroupCapacity {
  provider: Provider
  group: string
  accounts: number
  ready_accounts: number
  exhausted_accounts: number
  usable_now_pct: number
  week_left_pct: number
  next_reset_at: Iso | null
  /** Some account's windows in this group are estimated (a Workspace Team seat). Missing reads as false. */
  estimated?: boolean
}

export interface ProviderCapacity {
  provider: Provider
  total_weight: number
  usable_now_pct: number
  week_left_pct: number
  trapped_week_pct: number
  counts: StateCounts
  next_unlock: NextUnlock | null
  calibrated: boolean
  calibration_source: CalibrationSource
  dry_at: Iso | null
  dry_at_with_resets: Iso | null
  days_runway: number | null
  days_runway_with_resets: number | null
  has_demand: boolean
  model_groups: ModelGroupCapacity[]
  /** The one model group carrying (nearly) all of a multi-family provider's demand; its figures follow that group. */
  active_group?: string | null
  /**
   * The model lane this entry covers: Antigravity comes as two entries, `gemini` and `claude_gpt`, each pooled over
   * its own accounts. Missing for single-lane providers and on older routers.
   */
  group?: string | null
  /** Enabled accounts in the lane that were polled but report no quota for it. Missing reads as 0. */
  unmetered_accounts?: number
  /** False when no enabled account in the lane reports quota for it. Missing reads as true. */
  quota_known?: boolean
  /** Enabled accounts whose figures here are estimated; counted in the figures, never as unmetered. Missing reads as 0. */
  estimated_accounts?: number
  /** Some estimated account contributes to the figures. Missing reads as false. */
  quota_estimated?: boolean
}

/** One window of an estimated Workspace Team pool. */
export interface EstimatedWindow {
  budget_tokens: number
  used_tokens: number
  remaining_pct: number
  started_at: Iso | null
  resets_at: Iso | null
  /** A running lock says the window is out: 0% left. */
  limited: boolean
  /** More used than the estimate, with no lock: 0% left. */
  over_budget: boolean
  exhausts_at: Iso | null
  anchor: "lock" | "rolling"
}

/** One Workspace domain's estimated Team quota pool. */
export interface EstimatedPool {
  domain: string
  profile: string
  seats: string[]
  active_seats: number
  /** Length of the short window, in hours. */
  short_window_hours: number
  short: EstimatedWindow | null
  week: EstimatedWindow | null
  burn_tokens_per_hour: number
  usd_per_mtok: number | null
}

export interface PoolCapacitySnapshot {
  generated_at: Iso
  providers: ProviderCapacity[]
  accounts: AccountCapacity[]
  /** Estimated Workspace Team pools, when estimates are configured. */
  estimates?: EstimatedPool[] | null
}

/** One target of a route preview: a subscription account or a paid API. */
export type PreviewTarget =
  | {
      target: string
      kind: "subscription"
      account_id: string
      label: string
      provider: Provider | null
      state: AccountState | null
      usable_now_pct: number | null
      week_left_pct: number | null
      low: boolean
    }
  | { target: string; kind: "api" | "other"; provider_id: string; label: string }

export interface PreviewSkip {
  target: string
  kind: "subscription" | "api" | "other"
  id: string
  label: string
  /** Router skip code, e.g. `EXHAUSTED:five_hour`. */
  reason: string
  plain_reason: string
  resets_at: Iso | null
}

/** `GET /api/route/preview?model=&session=`; also each entry of `next_up`. */
export interface RoutePreview {
  model: string
  resolved: string
  session: string | null
  ok: boolean
  error: string | null
  next: PreviewTarget | null
  alternates: PreviewTarget[]
  fallback_count: number
  skipped: PreviewSkip[]
  /** Only on `next_up` entries. */
  requests_24h?: number
}

export interface OverviewResponse {
  summary: QuotasSummary
  accounts: Account[]
  /** Missing (or null) on routers older than the capacity snapshot. */
  capacity?: PoolCapacitySnapshot | null
  next_up?: RoutePreview[] | null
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

export type HourOutcome = "covered" | "tight" | "paid_api" | "outage" | "idle"

/** One simulated hour. Keeps the legacy `ForecastPoint` fields. */
export interface HourPoint extends ForecastPoint {
  usable_pct_without: number
  usable_pct_with: number
  demand_usd: number
  served_usd_without: number
  served_usd_with: number
  unmet_usd_without: number
  unmet_usd_with: number
  outcome_without: HourOutcome
  outcome_with: HourOutcome
  ready_count_without: number
  ready_count_with: number
  waiting_5h_count_without: number
  waiting_5h_count_with: number
  spent_count_without: number
  spent_count_with: number
}

export type LaneState = "ready" | "waiting_5h" | "week_spent" | "inactive" | "locked"
export type ForecastEventKind = "reset_5h" | "reset_7d" | "grant_redeem" | "grant_expire" | "exhaust_5h" | "exhaust_7d"

export interface SwimlaneSegment {
  start_t: Iso
  end_t: Iso
  state: LaneState
  start_usable_pct: number
  end_usable_pct: number
  week_left_pct: number
}

export interface SwimlaneEvent {
  at: Iso
  kind: ForecastEventKind
  group: string | null
  adds_pct: number
  wasted_pct: number
  wasted_usd: number
  calibrated: boolean
  /** About a month, not a week (see `AccountSwimlane`). */
  monthly?: boolean
}

export interface AccountSwimlane {
  account_id: string
  account_label: string
  provider: Provider
  tier_weight: number
  calibrated: boolean
  segments: SwimlaneSegment[]
  events: SwimlaneEvent[]
  /** The model lane this swimlane is for: an Antigravity account appears once per lane it belongs to. */
  group?: string | null
  /** Its windows here are estimated (a Workspace Team seat). */
  estimated?: boolean
  /** Its plan is metered by the month: `reset_7d`, `exhaust_7d` and `week_spent` are about a month. */
  monthly?: boolean
}

export interface ForecastUnlock {
  at: Iso
  provider: Provider
  account_id: string
  account_label: string
  kind: ForecastEventKind
  group: string | null
  adds_account_pct: number
  adds_pool_pct: number
  wasted_pct: number
  wasted_usd: number
  calibrated: boolean
  /** About a month, not a week (see `AccountSwimlane`). */
  monthly?: boolean
}

export interface WasteRisk {
  account_id: string
  account_label: string
  provider: Provider
  group: string | null
  resets_at: Iso
  predicted_unused_pct: number
  predicted_unused_usd: number
  calibrated: boolean
}

export interface ApiProviderSpend {
  id: string
  name: string
  daily_cap_usd: number | null
  monthly_cap_usd: number | null
  spent_24h_usd: number
  spent_30d_usd: number
  /** Since UTC midnight: the window the daily cap is enforced on. */
  spent_today_usd: number
  /** Since the 1st of the UTC month: the window the monthly cap is enforced on. */
  spent_month_usd: number
}

export interface PaidApiForecast {
  api_fallback_available: boolean
  first_spill_at_without: Iso | null
  first_spill_at_with: Iso | null
  total_spill_usd_without: number
  total_spill_usd_with: number
  saved_usd: number
  providers: ApiProviderSpend[]
}

export interface TierCalibration {
  tier_key: string
  kind: "five_hour" | "seven_day"
  usd_per_window: number
  source: CalibrationSource
  accounts: number
}

/**
 * `GET /api/forecast?horizon_hours=&provider=&group=[&demand_multiplier=&offline_accounts=&preview_grant_id=]`.
 * `provider` may name a lane (`antigravity:gemini`), the same as `provider=antigravity&group=gemini`.
 */
export interface DetailedForecast {
  generated_at: Iso
  horizon_hours: number
  provider: Provider | null
  group: string | null
  runway: Runway[]
  value: ValueBreakdown
  /** Blended per provider; for a lane-filtered request, that lane's series. */
  series: Partial<Record<Provider, HourPoint[]>>
  /** Per model lane, keyed `antigravity:gemini` / `antigravity:claude_gpt`. Only on unfiltered requests of newer routers. */
  lane_series?: Record<string, HourPoint[]>
  swimlanes: AccountSwimlane[]
  unlocks: ForecastUnlock[]
  waste_risks: WasteRisk[]
  paid_api: PaidApiForecast
  model_groups: ModelGroupCapacity[]
  calibration: TierCalibration[]
  /** Present only when a what-if was asked for. */
  what_if?: ForecastWhatIf
  /** Estimated Workspace Team quota backs some seat of this forecast. */
  estimates_applied?: boolean
}

/** What a what-if changes. Runway hours are counted from now to the first hour subscriptions fall short (null: never). */
export interface WhatIfDelta {
  runway_before_hours: number | null
  runway_after_hours: number | null
  /** Hours short of capacity before minus after, over the whole horizon (positive: more hours covered). */
  hours_gained: number
  paid_api_before_usd: number
  paid_api_after_usd: number
  /** After minus before: negative is money saved. */
  paid_api_delta_usd: number
  summary: string
}

/** The what-if a forecast was run with. Without a previewed reset the change is measured against the live forecast. */
export interface ForecastWhatIf {
  demand_multiplier: number
  offline_accounts: string[]
  preview_grant_id: string | null
  delta: WhatIfDelta
}

/** `POST /api/resets/{id}/spend?dry_run=1`: what using a banked reset now would do. Nothing is spent. */
export interface ResetPreview {
  dry_run: true
  grant_id: string
  account_id: string
  provider: Provider
  label: string
  redeemable_now: boolean
  on_hold: boolean
  runway_before_hours: number | null
  runway_after_hours: number | null
  hours_gained: number
  paid_api_before_usd: number
  paid_api_after_usd: number
  paid_api_delta_usd: number
  recovered_usd: number
  weekly_giveback_usd: number
  forfeited_refill_usd: number
  summary: string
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
  /** The last try cannot have used the reset. Older routers leave this and the two fields below out. */
  not_sent?: boolean
  /**
   * The time of an earlier try that may have gone through, when the last one says nothing about it: that one was
   * never sent, or the provider refused it without judging the reset.
   */
  earlier_try_at?: Iso | null
  /** The last try failed because the account must sign in again. Left out means no. */
  sign_in_needed?: boolean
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
  | { kind: "subscription_pool"; provider: Provider; accounts: string[]; harness_model?: string | null }
  | { kind: "api_provider_pool"; providers: string[] }

export interface RouteTier {
  name?: string | null
  strategy: Strategy
  target: TierTarget
}

/** Where discovered models came from: subscription accounts or API providers. */
export type DiscoveredSourceKind = "subscription" | "api_provider"

/** Where a resolved route came from. `sources` are account ids or API provider ids. */
export type RouteSource =
  | { kind: "explicit" }
  | { kind: "discovered"; source_kind: DiscoveredSourceKind; sources: string[] }
  | { kind: "wildcard"; pattern: string; builtin: boolean }

export interface ModelRoute {
  model: string
  aliases: string[]
  image_generation: boolean
  tiers: RouteTier[]
  /** Missing on routers older than model discovery. */
  efforts?: string[]
  default_effort?: string | null
  /** Set by hand or from models.dev; missing when unset. */
  display_name?: string | null
  context_window?: number | null
  input_modalities?: Modality[] | null
  source?: RouteSource
  /** Explicit routes only; missing on older routers. */
  unlisted_harness_models?: UnlistedHarnessModel[]
}

/**
 * A tier of an explicit route asking its accounts for a model that none of them lists (fresh lists only;
 * tiers with no fresh list are left out). A warning only: the route keeps routing as set.
 */
export interface UnlistedHarnessModel {
  model: string
  /** 0-based tier index. */
  tier: number
  provider: Provider
  harness_model: string
  /** Accounts with a fresh model list. */
  checked: number
  /** Enabled accounts in the tier. */
  members: number
}

export interface ModelListEntry {
  model: string
  aliases: string[]
  image_generation: boolean
  tiers: number
  health: { available: boolean; targets: number; first?: string | null; reason?: string }
  /** Missing on routers older than model discovery (every route is then explicit). */
  source?: "explicit" | "discovered" | "wildcard"
  discovered_from?: { kind: DiscoveredSourceKind; sources: string[] }
  /** The custom APIs its tiers use, each once. Missing on older routers. */
  api_providers?: string[]
  /** The subscription providers its tiers use, each once. Missing on older routers. */
  subscriptions?: Provider[]
}

/** A wildcard rule in force. Wildcards route at request time and are never listed as models. */
export interface ActiveWildcard {
  pattern: string
  builtin: boolean
  /** The provider of a built-in rule. */
  provider?: Provider | null
  image_generation: boolean
}

export interface CatalogStatus {
  enabled: boolean
  wildcard_enabled: boolean
  poll_interval_secs: number
  stale_ttl_secs: number
  last_refresh_at: Iso | null
  discovered_count: number
}

/** `GET /api/models`. `wildcards` and `catalog` are missing on routers older than model discovery. */
export interface ModelsListResponse {
  models: ModelListEntry[]
  wildcards?: ActiveWildcard[]
  catalog?: CatalogStatus
}

/** `POST /api/models/refresh`: ids, counts and plain error words only. */
export interface CatalogRefreshSummary {
  enabled: boolean
  refreshed_sources: Array<{ source_kind: DiscoveredSourceKind; source_id: string; models: number }>
  discovered_models: number
  pruned: number
  last_refresh_at: Iso | null
  errors: Array<{ source_kind: DiscoveredSourceKind; source_id: string; message: string }>
  /** Sources whose models only arrive on their own (never asked over the network). */
  passive_sources?: Array<{ source_kind: DiscoveredSourceKind; source_id: string; provider: Provider }>
}

/** Body of `POST /api/models/refresh`: empty refreshes every source. */
export interface CatalogRefreshBody {
  source_kind?: DiscoveredSourceKind
  source_id?: string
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
 * Body of `POST /api/providers` and `PUT /api/providers/{id}`. POST adds only (409 `conflict` if the ID is saved);
 * PUT adds or updates, like the `api_provider_upsert` tool. A cap set to `null` clears it; a cap left out keeps its
 * saved value.
 */
export interface ProviderBody {
  id: string
  name: string
  dialect: Dialect
  base_url: string
  api_keys: string[]
  /** Left out, the saved upstream names stay; they are edited on each route. */
  model_aliases?: Record<string, string>
  daily_cap_usd?: number | null
  monthly_cap_usd?: number | null
  /** Left out, the saved weight stays. At least 1. */
  weight?: number
  /** Left out, the saved priority stays. Lower goes first. */
  priority?: number
  /** Replaces every saved price; left out, they all stay. */
  pricing?: Pricing
  /** Left out, the saved discovery settings stay. */
  discovery?: ApiProviderDiscovery
}

/** USD prices of one API provider, per million tokens (and per image). */
export interface Pricing {
  input_per_mtok: number
  output_per_mtok: number
  cache_read_per_mtok: number
  cache_write_per_mtok: number
  per_image: number
}

/** Opt-in model discovery for one API provider. Empty `include` lets every model through. */
export interface ApiProviderDiscovery {
  enabled: boolean
  include?: string[]
  exclude?: string[]
  models_path?: string | null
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
  /** Missing on routers older than the portal's price fields. */
  pricing?: Pricing
  keys: Array<{ id: string; hint: string }>
  health?: ProviderHealth
  /** Missing on routers older than model discovery. */
  discovery?: ApiProviderDiscovery
}

/** One model a custom API lists right now (`GET /api/providers/{id}/models`). */
export interface ProviderModel {
  id: string
  display_name?: string
  image_generation: boolean
  efforts?: string[]
  default_effort?: string | null
}

export interface ProviderModelsResponse {
  provider_id: string
  /** Sorted by id, each id once. */
  models: ProviderModel[]
  /** Reused from the last few minutes rather than asked again. */
  cached: boolean
  fetched_at: string
  /** The list held more models than the router returns. */
  truncated?: boolean
}

/** What a model takes as input. `file` is a file of a kind the router doesn't know. */
export type Modality = "text" | "image" | "pdf" | "audio" | "video" | "file"

/** What a source may do with a model name: remove it, add it, or leave it to the route that has it. */
export type SourceState = "added" | "available" | "elsewhere"

/** One model of a source, with the state the router gives it. */
export interface SourceModel {
  id: string
  display_name?: string
  image_generation: boolean
  efforts?: string[]
  default_effort?: string | null
  context_window?: number
  input_modalities?: Modality[]
  /** On the source's own list. */
  listed: boolean
  state: SourceState
  /** The route that has the name. */
  route?: string
}

/** `GET /api/model-sources/{kind}/{id}/models`: a list that can't be read still answers with what is routed. */
export interface ModelSourceList {
  list: { status: "ok" | "failed" | "none"; message?: string }
  fetched_at?: Iso
  cached: boolean
  truncated: boolean
  /** How many models the source lists; more than `models` holds when `truncated`. */
  total?: number
  models: SourceModel[]
}

/** What can be said about a custom API's model as it is added; a remove answers with them, to add it back whole. */
export interface ModelDetails {
  display_name?: string
  context_window?: number
  input_modalities?: Modality[]
  efforts?: string[]
  default_effort?: string
  image_generation?: boolean
}

/** Answer of `POST /api/model-sources/{kind}/{id}/add` and `/remove`. */
export interface ModelSourceChange {
  model: SourceModel
  /** A remove of a model that had its own route. */
  details?: ModelDetails
}

/** One models.dev model, with its state at the API asked for. */
export type DirectoryModel = Omit<SourceModel, "listed" | "default_effort">

/** `GET /api/model-directory`. `exact`: the ids are this API's own. */
export interface ModelDirectory {
  status: "ok" | "off" | "unreachable"
  exact: boolean
  fetched_at?: Iso
  models: DirectoryModel[]
}

/** `PUT /api/models/{model}` body. */
export interface ModelRouteSetBody {
  tiers: RouteTier[]
  aliases?: string[]
  image_generation?: boolean
  efforts?: string[] | null
  default_effort?: string | null
  /** Left out: unchanged; `null` clears. */
  display_name?: string | null
  context_window?: number | null
  input_modalities?: Modality[] | null
  /** Per custom API, the model it is asked for under this route's name; `null` sends the name as it is. Left out: unchanged. */
  provider_upstream_models?: Record<string, string | null>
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
  /** Where the route came from. Missing on routers older than model discovery. */
  source?: RouteSource | null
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
  /** New accounts only; left out, Claude Code starts on HTTP OAuth and the rest on their app's own connection. */
  http_oauth_enabled?: boolean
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
  result: {
    account_id: string
    provider: Provider
    status: string
    plan_tier: string | null
    plan_tier_pending?: boolean
    email?: string | null
    probe_error: string | null
  }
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

export type UsageGroup = "target" | "model" | "provider"

export interface SeriesMoney {
  requests: number
  api_equiv_usd: number
  actual_api_usd: number
}

export interface UsageSeriesPoint extends SeriesMoney {
  t: Iso
  cache_hit_rate: number
  /** Per series key (`series_keys[*].key`). */
  values: Record<string, SeriesMoney>
}

/** `GET /api/usage/series?hours=&group=`: zero-filled hourly (up to 7 days) or daily buckets. */
export interface UsageSeries {
  hours: number
  bucket_kind: "hour" | "day"
  group: UsageGroup
  start_at: Iso
  end_at: Iso
  totals: Usage24h
  series_keys: Array<SeriesMoney & { key: string; label: string }>
  points: UsageSeriesPoint[]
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

// ------------------------------------------------------------------ activity events

export type ActivityEventKind = "account_switch" | "quota_lock" | "reset_redeemed" | "paid_api_spill" | "signin_alert" | "account_control" | "account_health"
export type ActivitySeverity = "info" | "warn" | "error"

/** One entry of the plain-English activity log. `detail` is for machines and is never shown. */
export interface ActivityEvent {
  id: number
  ts: Iso
  kind: ActivityEventKind
  severity: ActivitySeverity
  /** A subscription provider (`claude_code`) or, for paid API spill, an API provider id. */
  provider?: string
  account_id?: string
  model?: string
  target?: string
  summary: string
  detail?: unknown
}

/** `GET /api/events?limit=&kind=&account_id=&provider=&since=&before_id=`, newest first. */
export interface ActivityEventsPage {
  events: ActivityEvent[]
  has_more: boolean
  next_before_id: number | null
}
