import {
  PLAN_NOT_INCLUDED,
  deriveAccountCapacity,
  deriveProviderCapacity,
  isExcluded,
  isResting,
  isWorkspacePlan,
  laneAccounts,
  laneOfFamily,
  laneOfModel,
  lanesOf,
  priorityOf,
  providerKey,
  runwayFor,
  tierWeight,
} from "../lib/capacity"
import { PROVIDERS, capSkip, daySpan, healthReason, httpOauthAllowed, laneName, loginEndsSoon, providerName } from "../lib/format"
import { runwayLabel, sortRunway } from "../lib/runway"
import { ApiError, networkError } from "./errors"
import type {
  Account,
  AccountCapacity,
  AccountHealth,
  AccountHealthSummary,
  Attention,
  DrainedDomain,
  EstimatedPool,
  HealthProbe,
  HealthState,
  ProbeResult,
  ActivityEvent,
  ActivityEventKind,
  ActivityEventsPage,
  AccountGrant,
  AccountSwimlane,
  ActiveWildcard,
  ApiKeyRecord,
  ApiProvider,
  ApiProviderDiscovery,
  DirectoryModel,
  ModelDetails,
  ModelDirectory,
  ModelSourceChange,
  ModelSourceList,
  SourceModel,
  SourceState,
  AuthSettings,
  CatalogRefreshSummary,
  CatalogStatus,
  ConsumeMode,
  DetailedForecast,
  ErrorEvent,
  ForecastUnlock,
  HourOutcome,
  HourPoint,
  LaneState,
  LoginEnds,
  McpTokenRecord,
  DiscoveredSourceKind,
  ModelGroupCapacity,
  ModelListEntry,
  ModelRoute,
  PlanDetails,
  PoolCapacitySnapshot,
  Pricing,
  ProviderModel,
  ProviderModelsResponse,
  PreviewSkip,
  PreviewTarget,
  Provider,
  QuotaBucket,
  Recommendation,
  Redemption,
  ResetPolicy,
  RoutePreview,
  RouteSource,
  RouteTestReport,
  RoutingPriority,
  ResetPreview,
  Runway,
  SeriesMoney,
  SigninProviderStatus,
  SwimlaneEvent,
  SwimlaneSegment,
  Usage24h,
  UsageGroup,
  UsageSeries,
  UsageSeriesPoint,
  UsageTotals,
  WasteRisk,
  WhatIfDelta,
} from "./types"

const H = 3_600_000
const NOW = Date.now()
const at = (h: number) => new Date(NOW + h * H).toISOString()
const WEEKDAY = new Intl.DateTimeFormat("en-GB", { weekday: "long" })
const SHORT = new Intl.DateTimeFormat("en-GB", { weekday: "short", hour: "2-digit", minute: "2-digit", hour12: false })

const bucket = (key: string, used: number, inH: number, extra: Partial<QuotaBucket> = {}): QuotaBucket => ({
  key,
  used_pct: used,
  resets_at: at(inH),
  allowance_of_weekly: null,
  independent: false,
  eligible: true,
  ineligible_reason: null,
  ...extra,
})

interface Seed {
  id: string
  provider: Provider
  label: string
  plan: string
  buckets?: QuotaBucket[]
  signin?: boolean
  verify?: boolean
  http?: boolean
  /** Hours since the last quota poll (negative). Defaults to six minutes ago. */
  checkedH?: number
  /** Hours until a transient lock ends. */
  lockH?: number
  /** Hours until a hard lock (out of quota) ends. */
  hardLockH?: number
  priority?: RoutingPriority
  planDetails?: PlanDetails
  /** Days since a Claude Code sign-in, whose end is then estimated. By default Anthropic gave a date weeks away. */
  signedInDaysAgo?: number
}

const fam = (used: { cg5: number; cg7: number; g5: number; g7: number }, h: { cg5: number; cg7: number; g5: number; g7: number }) => [
  bucket("family_five_hour:claude_gpt", used.cg5, h.cg5),
  bucket("family_seven_day:claude_gpt", used.cg7, h.cg7),
  bucket("family_five_hour:gemini", used.g5, h.g5),
  bucket("family_seven_day:gemini", used.g7, h.g7),
]

/** A large Antigravity fleet (14 accounts) with every Wall state in it. */
const AG_FLEET: Seed[] = Array.from({ length: 14 }, (_, i): Seed => {
  const n = i + 3
  const id = `ag-ultra-${n}`
  const label = `Antigravity Ultra #${n}`
  const k = i % 7
  const hours = { cg5: 1.2 + (i % 4) * 0.9, cg7: 30 + i * 9, g5: 2 + (i % 3), g7: 50 + i * 7 }
  // Mostly ready, with accounts waiting on 5h, week spent, needing sign-in (two), one cooling down and one out of quota.
  if (n === 9 || n === 15) return { id, provider: "antigravity", label, plan: "ultra", signin: true }
  if (n === 12) return { id, provider: "antigravity", label, plan: "ultra", lockH: 0.6, buckets: fam({ cg5: 30, cg7: 45, g5: 20, g7: 40 }, hours) }
  // Out of quota while the last poll still reads under 100%, so only the hard lock holds it back.
  if (n === 13) return { id, provider: "antigravity", label, plan: "ultra", hardLockH: 6, buckets: fam({ cg5: 85, cg7: 60, g5: 70, g7: 55 }, hours) }
  // Set to rest: healthy windows, all of it out of reach.
  if (n === 6) return { id, provider: "antigravity", label, plan: "ultra", priority: "rest", buckets: fam({ cg5: 10, cg7: 30, g5: 5, g7: 25 }, hours) }
  if (k === 2) return { id, provider: "antigravity", label, plan: "ultra", buckets: fam({ cg5: 100, cg7: 40 + i, g5: 100, g7: 30 }, hours) }
  if (k === 4) return { id, provider: "antigravity", label, plan: "ultra", buckets: fam({ cg5: 20, cg7: 100, g5: 10, g7: 100 }, hours) }
  return { id, provider: "antigravity", label, plan: "ultra", buckets: fam({ cg5: 15 + i * 4, cg7: 25 + i * 3, g5: 5 + i * 2, g7: 20 + i * 2 }, hours) }
})

const SEEDS: Seed[] = [
  { id: "cc-max-1", provider: "claude_code", label: "Claude Max #1", plan: "max_20x", signedInDaysAgo: 23, buckets: [bucket("five_hour", 34, 2.17), bucket("seven_day", 72, 117), bucket("scoped_weekly:fable", 80, 117, { allowance_of_weekly: 0.5 })] },
  // Low: a nearly spent week, used first to finish it off.
  { id: "cc-max-2", provider: "claude_code", label: "Claude Max #2", plan: "max_20x", priority: "use_first", buckets: [bucket("five_hour", 58, 3.67), bucket("seven_day", 96, 40), bucket("scoped_weekly:fable", 97, 40, { allowance_of_weekly: 0.5 })] },
  // Stale: last polled 40 minutes ago. Saved for last.
  { id: "cc-max-3", provider: "claude_code", label: "Claude Max #3", plan: "max_20x", priority: "save_for_last", http: true, checkedH: -0.67, signedInDaysAgo: 22, buckets: [bucket("five_hour", 12, 4.83), bucket("seven_day", 49, 141), bucket("scoped_weekly:fable", 66, 141, { allowance_of_weekly: 0.5 })] },
  { id: "cc-max-4", provider: "claude_code", label: "Claude Max #4", plan: "max_20x", signin: true },
  // Scoped divergence: the Opus weekly is spent while the general week and Sonnet are healthy.
  { id: "cc-max-5", provider: "claude_code", label: "Claude Max #5", plan: "max_20x", signedInDaysAgo: 21, buckets: [bucket("five_hour", 64, 1.08), bucket("seven_day", 35, 160), bucket("scoped_weekly:omelette", 100, 61, { allowance_of_weekly: 0.5 }), bucket("scoped_weekly:sonnet", 40, 160, { allowance_of_weekly: 0.5 }), bucket("scoped_weekly:fable", 75, 160, { allowance_of_weekly: 0.5 })] },
  // Trapped capacity: a full 5h window over half a week, next to a spent week. Nothing on Codex is usable now.
  { id: "codex-pro-1", provider: "codex", label: "OpenAI Pro #1", plan: "pro", buckets: [bucket("five_hour", 100, 2.33), bucket("seven_day", 50, 139)] },
  { id: "codex-pro-2", provider: "codex", label: "OpenAI Pro #2", plan: "pro", buckets: [bucket("five_hour", 0, 4.5), bucket("seven_day", 100, 30)] },
  { id: "ag-ultra-1", provider: "antigravity", label: "Antigravity Ultra #1", plan: "ultra", buckets: [bucket("family_seven_day:gemini", 48, 130), bucket("family_five_hour:claude_gpt", 60, 2.67), bucket("family_seven_day:claude_gpt", 35, 96), bucket("family_five_hour:gemini", 4, 4.9)] },
  { id: "ag-ultra-2", provider: "antigravity", label: "Antigravity Ultra #2", plan: "ultra", verify: true },
  // Google Workspace: Google reports no Gemini quota for it, and its plan has no third-party models.
  {
    id: "ag-team-1",
    provider: "antigravity",
    label: "Antigravity Team #1",
    plan: "ws-gemini-teams-premium-tier",
    planDetails: {
      workspace_user: true,
      quota_override: { label: "Managed by your admin", description: "Your Workspace admin sets how much Gemini your team can use." },
      credits: [{ credit_type: "GOOGLE_ONE_AI", amount: 1250, minimum_for_usage: 50 }],
    },
  },
  ...AG_FLEET,
  // Weekly-only allowance.
  { id: "muse-1", provider: "muse", label: "Muse #1", plan: "standard", buckets: [bucket("seven_day", 24, 98)] },
  { id: "grok-1", provider: "grok", label: "Grok #1", plan: "SuperGrok", buckets: [bucket("seven_day", 38, 74)] },
]

// ---------------------------------------------------------------- account health

/** `[health] enforce` in the demo: routing leaves broken accounts out and ranks suspect ones last. */
const HEALTH_ENFORCED = true
/** Two Ultra seats on one Workspace domain that stopped serving together. */
const DRAIN_DOMAIN = "tenant-a.example"

const drainProbe = (h: number): HealthProbe => ({
  at: at(h),
  ok: false,
  error_class: "tos_suspended",
  error: "Gemini is turned off for this organization",
  latency_ms: 610,
  model: "gemini-4-neon",
  trigger: "auto",
})

/** Accounts that are not simply healthy, and the Workspace domains of those that have one. */
const HEALTH_SEEDS: Record<string, Partial<AccountHealth>> = {
  "ag-ultra-10": {
    state: "broken",
    reason: "TENANT_DRAIN",
    since: at(-5),
    domain: DRAIN_DOMAIN,
    evidence: { failed: 14, succeeded: 0, window_attempts: 14, window_succeeded: 0 },
    last_success_at: at(-5.4),
    last_probe: drainProbe(-1),
    next_probe_at: at(1.5),
  },
  "ag-ultra-11": {
    state: "broken",
    reason: "TENANT_DRAIN",
    since: at(-4.8),
    domain: DRAIN_DOMAIN,
    evidence: { failed: 9, succeeded: 0, window_attempts: 9, window_succeeded: 0 },
    last_success_at: at(-5.2),
    last_probe: drainProbe(-0.9),
    next_probe_at: at(1.6),
  },
  // Polled, paid and enabled, yet no request has ever gone through: its test turn runs out of quota.
  "ag-ultra-8": {
    state: "broken",
    reason: "NEVER_SERVED",
    since: at(-30),
    evidence: { failed: 12, succeeded: 0, window_attempts: 12, window_succeeded: 0 },
    last_success_at: null,
    last_probe: { at: at(-2), ok: false, error_class: "quota", error: "Resource has been exhausted (check quota)", latency_ms: 840, model: "gemini-4-neon", trigger: "auto" },
    next_probe_at: at(4),
  },
  // No traffic yet to tell either way; a test turn settles it.
  "muse-1": {
    state: "unverified",
    reason: null,
    since: at(-72),
    evidence: { failed: 0, succeeded: 0, window_attempts: 0, window_succeeded: 0 },
    last_success_at: null,
  },
  "ag-team-1": { domain: "tenant-b.example" },
}

/** The router's health reading for a demo account: healthy unless seeded otherwise. */
function seedHealth(s: Seed): AccountHealth {
  const base: AccountHealth = {
    state: "healthy",
    reason: null,
    since: at(-24 * 9),
    enforced: HEALTH_ENFORCED,
    excluded: false,
    domain: null,
    evidence: { failed: 0, succeeded: 186, window_attempts: 40, window_succeeded: 40 },
    last_success_at: s.signin ? at(-30) : at(-0.4),
    last_probe: null,
    next_probe_at: null,
    probe_supported: true,
    auto_probe: s.provider === "antigravity",
    probing: false,
  }
  const h = { ...base, ...HEALTH_SEEDS[s.id], ...(healthScenario ? HEALTH_QA_SEEDS[s.id] : undefined) }
  return { ...h, excluded: h.state === "broken" && h.enforced }
}

/** A just-added account: nothing served yet to judge it by. */
function newAccountHealth(provider: Provider): AccountHealth {
  return {
    state: "unverified",
    reason: null,
    since: new Date().toISOString(),
    enforced: HEALTH_ENFORCED,
    excluded: false,
    domain: null,
    evidence: { failed: 0, succeeded: 0, window_attempts: 0, window_succeeded: 0 },
    last_success_at: null,
    last_probe: null,
    next_probe_at: null,
    probe_supported: true,
    auto_probe: provider === "antigravity",
    probing: false,
  }
}

/** While health is enforced the router serves healthy accounts first, then unverified, then suspect ones (before priority bands). */
function healthRank(h: AccountHealth | null | undefined): number {
  if (!h || !h.enforced) return 0
  return h.state === "suspect" ? 2 : h.state === "unverified" ? 1 : 0
}

/** The router's 409 while a test turn on the account is already running. */
const PROBE_RUNNING = "A test turn on this account is already running"

/** Workspace domains whose enabled seats are all out together, as the router groups them: by domain alone, whatever the plans. */
function drainedOf(accounts: Account[]): Array<DrainedDomain & { provider: Provider }> {
  const by = new Map<string, Account[]>()
  for (const a of accounts) {
    const h = a.account_health
    const domain = h?.domain
    if (!a.enabled || !h || h.state !== "broken" || h.reason !== "TENANT_DRAIN" || !domain) continue
    const key = domain.toLowerCase()
    by.set(key, [...(by.get(key) ?? []), a])
  }
  return [...by.values()].map((list) => ({
    domain: list[0]!.account_health!.domain!,
    provider: list[0]!.provider,
    plan_tier: [...new Set(list.map((a) => a.plan_tier))].join(", "),
    accounts: list.map((a) => a.id),
    since: list.map((a) => a.account_health!.since).sort()[0]!,
  }))
}

/** The `account_health` alert items: enabled suspect or broken accounts outside a drained domain that need no sign-in or verification. */
function healthFlags(accounts: Account[], drained: Array<{ accounts: string[] }>): Account[] {
  const inDrain = new Set(drained.flatMap((d) => d.accounts))
  return accounts.filter((a) => {
    const st = a.account_health?.state
    return a.enabled && !a.needs_signin && !a.validation_required && (st === "suspect" || st === "broken") && !inDrain.has(a.id)
  })
}

function healthSummary(accounts: Account[]): AccountHealthSummary {
  const drained = drainedOf(accounts)
  const counts: Record<HealthState, number> = { healthy: 0, unverified: 0, suspect: 0, broken: 0 }
  for (const a of accounts) if (a.account_health) counts[a.account_health.state]++
  return {
    counts,
    // Only accounts the alerts name: each flagged account, and each seat of a drained domain.
    attention: healthFlags(accounts, drained).length + drained.reduce((n, d) => n + d.accounts.length, 0),
    enforced: HEALTH_ENFORCED,
    drained_domains: drained.map(({ provider: _p, ...d }) => d),
  }
}

/**
 * `POST /api/accounts/{id}/probe`: one test turn. The never-served seat still runs out of quota and the drained
 * domain's seats are still refused; the rest pass. A pass makes the account healthy; a failure on an account that
 * never served makes it broken, and on one that has served only records the test turn.
 */
function probeAccount(a: Account): ProbeResult {
  const h = a.account_health ?? newAccountHealth(a.provider)
  if (!h.probe_supported) throw new ApiError(501, "not_implemented", `${providerName[a.provider]} has no test turn`)
  if (h.probing) throw new ApiError(409, "conflict", PROBE_RUNNING)
  const now = new Date().toISOString()
  const failing = h.reason === "NEVER_SERVED" || h.reason === "PROBE_FAILED" || h.reason === "TENANT_DRAIN"
  const probe: HealthProbe = failing
    ? h.reason === "TENANT_DRAIN"
      ? { ...drainProbe(0), at: now, trigger: "manual" }
      : { at: now, ok: false, error_class: "quota", error: "Resource has been exhausted (check quota)", latency_ms: 790, model: "gemini-4-neon", trigger: "manual" }
    : { at: now, ok: true, error_class: null, error: null, latency_ms: 1180, model: a.provider === "antigravity" ? "gemini-4-neon" : a.provider === "codex" ? "gpt-6-astra" : "claude-sonnet-5-5", trigger: "manual" }
  let next: AccountHealth
  if (probe.ok) {
    next = { ...h, state: "healthy", reason: null, excluded: false, last_probe: probe, last_success_at: now, next_probe_at: null, since: h.state === "healthy" ? h.since : now }
  } else if (h.last_success_at === null) {
    const changed = h.state !== "broken" || h.reason !== "PROBE_FAILED"
    next = { ...h, state: "broken", reason: "PROBE_FAILED", excluded: h.enforced, last_probe: probe, since: changed ? now : h.since }
  } else {
    next = { ...h, last_probe: probe }
  }
  if (next.state !== h.state || next.reason !== h.reason) {
    const ok = next.state === "healthy"
    recordEvent({
      kind: "account_health",
      severity: ok ? "info" : "error",
      provider: a.provider,
      account_id: a.id,
      summary: ok ? `${a.label}: healthy again` : `${a.label}: broken (Test turn failed)`,
      detail: { state: next.state, reason: next.reason, previous_state: h.state, previous_reason: h.reason },
    })
  }
  a.account_health = next
  return { ok: probe.ok, error_class: probe.error_class, error: probe.error, latency_ms: probe.latency_ms, model: probe.model, at: probe.at, account_health: next }
}

interface GrantSeed {
  grant: AccountGrant
  accountId: string
  provider: Provider
  rec: Omit<Recommendation, "grant_id" | "account_id" | "provider" | "label" | "effective_mode" | "expires_at">
}

const CLAUDE_DRY_H = 91.2
const CLAUDE_GAIN_H = 19
const CODEX_GAIN_H = 11
const CLAUDE_REFILL_AFTER_DRY = 117

const GRANTS: GrantSeed[] = [
  {
    accountId: "cc-max-1",
    provider: "claude_code",
    grant: { id: "g-cc1-weekly", label: "Weekly reset", scope: { type: "all_models" }, clears: ["five_hour", "seven_day"], restarts_week: false, requires_limit: false, expires_at: at(240), usable_now: true, resets_left: 1, expiring_soon: false, effective_mode: "auto" },
    rec: {
      action: { type: "schedule_at", at: at(CLAUDE_DRY_H - 0.2) },
      scheduled_at: at(CLAUDE_DRY_H - 0.2),
      hours_gained: CLAUDE_GAIN_H,
      api_usd_saved: 210,
      forfeited_refill_usd: 0,
      net_value_usd: 210,
      trigger: "shortfall_rescue",
      reason: `Claude runs dry ${Math.round(CLAUDE_REFILL_AFTER_DRY - CLAUDE_DRY_H)}h before ${WEEKDAY.format(new Date(NOW + CLAUDE_REFILL_AFTER_DRY * H))}'s refill`,
    },
  },
  {
    accountId: "codex-pro-1",
    provider: "codex",
    grant: { id: "g-codex1-restart", label: "Week restart", scope: { type: "all_models" }, clears: ["five_hour", "seven_day"], restarts_week: true, requires_limit: true, expires_at: at(480), usable_now: true, resets_left: 2, expiring_soon: false, effective_mode: "auto" },
    rec: {
      action: { type: "spend_now" },
      scheduled_at: at(0),
      hours_gained: CODEX_GAIN_H,
      api_usd_saved: 95,
      forfeited_refill_usd: 18,
      net_value_usd: 77,
      trigger: "shortfall_rescue",
      reason: "Codex has nothing usable now; paid API covers it until the 5h window refills",
    },
  },
  {
    accountId: "cc-max-5",
    provider: "claude_code",
    grant: { id: "g-cc5-fable", label: "Fable reset", scope: { type: "scoped", value: "fable" }, clears: ["scoped_weekly"], restarts_week: false, gives_back_weekly: true, requires_limit: false, expires_at: at(57.5), usable_now: true, resets_left: 1, expiring_soon: false, effective_mode: "hold" },
    rec: {
      action: { type: "harvest" },
      scheduled_at: at(54),
      hours_gained: 6,
      api_usd_saved: 48,
      forfeited_refill_usd: 0,
      net_value_usd: 48,
      trigger: "expiry_harvest",
      reason: `Expires ${SHORT.format(new Date(NOW + 57.5 * H))} if unused`,
    },
  },
]

interface ProviderSeed {
  id: string
  name: string
  dialect: ApiProvider["dialect"]
  base_url: string
  daily: number | null
  monthly: number | null
  today: number
  month: number
  /** Upstream models whose breaker is open (the provider itself stays available). */
  openModels?: string[]
  failures?: number
  ttft: number
  aliases: Record<string, string>
  hint: string
  discovery?: ApiProviderDiscovery
}

const PROVIDER_SEEDS: ProviderSeed[] = [
  { id: "anthropic-api", name: "Anthropic API", dialect: "anthropic_messages", base_url: "https://api.anthropic.com", daily: 40, monthly: 600, today: 15.4, month: 182.6, ttft: 640, aliases: {}, hint: "sk-…7Q2a" },
  { id: "aws-bedrock", name: "AWS Bedrock", dialect: "anthropic_messages", base_url: "https://bedrock-runtime.us-east-1.amazonaws.com", daily: 25, monthly: 300, today: 0, month: 4.1, ttft: 910, aliases: { "claude-opus-5-5": "anthropic.claude-opus-5-5-v1" }, hint: "AKIA…X3PD" },
  { id: "google-vertex", name: "Google Vertex", dialect: "anthropic_messages", base_url: "https://us-east5-aiplatform.googleapis.com", daily: 25, monthly: 300, today: 0, month: 0, ttft: 880, aliases: {}, hint: "ya29…f81c" },
  { id: "openrouter", name: "OpenRouter", dialect: "openai_chat", base_url: "https://openrouter.ai/api/v1", daily: null, monthly: null, today: 0, month: 2.3, ttft: 720, aliases: { "claude-opus-5-5": "anthropic/claude-opus-5.5" }, hint: "sk-or…91be", discovery: { enabled: true, include: ["deepseek-*", "qwen-*"] } },
  { id: "openai-api", name: "OpenAI API", dialect: "openai_responses", base_url: "https://api.openai.com/v1", daily: 30, monthly: 400, today: 8.75, month: 96.2, ttft: 530, aliases: {}, hint: "sk-…m4Lw" },
  { id: "azure-openai", name: "Azure OpenAI", dialect: "openai_chat", base_url: "https://router-east.openai.azure.com", daily: 20, monthly: 200, today: 1.2, month: 18.9, openModels: ["gpt-6-astra-prod"], failures: 5, ttft: 1210, aliases: { "gpt-6-astra": "gpt-6-astra-prod" }, hint: "8f2c…d09e" },
  { id: "gemini-api", name: "Gemini API", dialect: "gemini_native", base_url: "https://generativelanguage.googleapis.com", daily: 20, monthly: 150, today: 0, month: 0, ttft: 470, aliases: {}, hint: "AIza…Qe7k" },
]

const sub = (provider: Provider, accounts: string[] = []) => ({ kind: "subscription_pool" as const, provider, accounts })
const apis = (...providers: string[]) => ({ kind: "api_provider_pool" as const, providers })

const ROUTES: ModelRoute[] = [
  { model: "claude-opus-5-5", aliases: ["opus"], image_generation: false, tiers: [
    { name: null, strategy: "soonest_7d_reset", target: sub("claude_code") },
    { name: null, strategy: "family_soonest_reset", target: sub("antigravity") },
    { name: null, strategy: "strict_priority", target: apis("anthropic-api", "aws-bedrock", "google-vertex", "openrouter") },
  ] },
  { model: "claude-sonnet-5-5", aliases: ["sonnet"], image_generation: false, tiers: [
    { name: null, strategy: "soonest_7d_reset", target: sub("claude_code") },
    { name: null, strategy: "strict_priority", target: apis("anthropic-api", "aws-bedrock") },
  ] },
  { model: "gpt-6-astra", aliases: [], image_generation: false, efforts: ["low", "medium", "high"], default_effort: "medium", tiers: [
    { name: null, strategy: "soonest_7d_reset", target: sub("codex") },
    { name: null, strategy: "lowest_cost", target: apis("openai-api", "azure-openai") },
  ] },
  { model: "gpt-6-astra-mini", aliases: [], image_generation: false, tiers: [
    { name: null, strategy: "lowest_cost", target: apis("azure-openai", "openai-api") },
  ] },
  { model: "gemini-4-neon", aliases: [], image_generation: false, tiers: [
    { name: null, strategy: "family_soonest_reset", target: sub("antigravity") },
    { name: null, strategy: "strict_priority", target: apis("gemini-api") },
  ] },
]

/** A model a source listed on its own: never in the config, shadowed by an explicit route of the same name. */
interface DiscoveredSeed {
  route: ModelRoute
  source_kind: DiscoveredSourceKind
  sources: string[]
}

const DISCOVERED: DiscoveredSeed[] = [
  {
    route: { model: "gpt-6.3-astra", aliases: [], image_generation: false, efforts: [], default_effort: null, tiers: [
      { name: null, strategy: "optimal_default", target: sub("codex") },
    ] },
    source_kind: "subscription",
    sources: ["codex-pro-1", "codex-pro-2"],
  },
  {
    route: { model: "deepseek-v4", aliases: [], image_generation: false, efforts: [], default_effort: null, tiers: [
      { name: null, strategy: "strict_priority", target: apis("openrouter") },
    ] },
    source_kind: "api_provider",
    sources: ["openrouter"],
  },
]

/** What each subscription's accounts list, explicit routes included. */
const SUBSCRIPTION_MODELS: Record<Provider, Array<[id: string, name: string, efforts?: string[]]>> = {
  claude_code: [
    ["claude-fable-5-2", "Claude Fable 5.2", ["low", "medium", "high", "xhigh", "max"]],
    ["claude-haiku-5-5", "Claude Haiku 5.5"],
    ["claude-opus-5-5", "Claude Opus 5.5", ["low", "medium", "high", "xhigh"]],
    ["claude-opus-5-6", "Claude Opus 5.6", ["low", "medium", "high", "xhigh", "max"]],
    ["claude-sonnet-5-5", "Claude Sonnet 5.5", ["low", "medium", "high"]],
  ],
  codex: [
    ["gpt-6-astra", "GPT-6 Astra", ["low", "medium", "high"]],
    ["gpt-6-astra-mini", "GPT-6 Astra mini"],
    ["gpt-6.1-sol", "GPT-6.1 Sol", ["low", "medium", "high", "xhigh"]],
    ["gpt-6.1-terra", "GPT-6.1 Terra", ["low", "medium", "high"]],
    ["gpt-6.3-astra", "GPT-6.3 Astra"],
    ["gpt-6.3-codex", "GPT-6.3 Codex", ["low", "medium", "high"]],
  ],
  antigravity: [
    ["claude-opus-5-5", "Claude Opus 5.5"],
    ["claude-sonnet-5-5", "Claude Sonnet 5.5"],
    ["gemini-4-hybrid", "Gemini 4 Hybrid"],
    ["gemini-4-neon", "Gemini 4 Neon"],
    ["gemini-4-neon-lite", "Gemini 4 Neon Lite"],
    ["gemini-nano-banana-3", "Nano Banana 3"],
  ],
  muse: [
    ["muse-large", "Muse Large"],
    ["muse-spark", "Muse Spark"],
  ],
  grok: [
    ["grok-4.6", "Grok 4.6", ["low", "medium", "high", "xhigh"]],
    ["grok-4.7", "Grok 4.7", ["low", "medium", "high", "xhigh"]],
  ],
}

/** Everything else the subscriptions list is discovered too, and starts out removed, so there is something to add. */
const REMOVED: string[] = []
for (const provider of PROVIDERS) {
  for (const [id, , efforts = []] of SUBSCRIPTION_MODELS[provider]) {
    if (ROUTES.some((r) => r.model === id) || DISCOVERED.some((d) => d.route.model === id)) continue
    REMOVED.push(id)
    DISCOVERED.push({
      route: { model: id, aliases: [], image_generation: /-image|banana/.test(id), efforts, default_effort: null, tiers: [{ name: null, strategy: "optimal_default", target: sub(provider) }] },
      source_kind: "subscription",
      sources: SEEDS.filter((a) => a.provider === provider).map((a) => a.id),
    })
  }
}

/** A custom `[[catalog.wildcards]]` rule with its own tiers. */
interface CustomWildcard {
  pattern: string
  image_generation: boolean
  tiers: ModelRoute["tiers"]
}

const CUSTOM_WILDCARDS: CustomWildcard[] = [{ pattern: "qwen-*", image_generation: false, tiers: [{ name: null, strategy: "strict_priority", target: apis("openrouter") }] }]

const BUILTIN_WILDCARDS: Array<{ pattern: string; provider: Provider }> = [
  { pattern: "gpt-*", provider: "codex" },
  { pattern: "o1*", provider: "codex" },
  { pattern: "o3*", provider: "codex" },
  { pattern: "o4*", provider: "codex" },
  { pattern: "codex-*", provider: "codex" },
  { pattern: "claude-*", provider: "claude_code" },
  { pattern: "gemini-*", provider: "antigravity" },
  { pattern: "muse-*", provider: "muse" },
  { pattern: "grok-*", provider: "grok" },
]

/** Models each subscription source lists on a refresh (its whole list, explicit routes included; Antigravity through its probe). Muse stays passive. */
const LISTED: Partial<Record<Provider, number>> = {
  codex: SUBSCRIPTION_MODELS.codex.length,
  claude_code: SUBSCRIPTION_MODELS.claude_code.length,
  antigravity: SUBSCRIPTION_MODELS.antigravity.length,
  grok: SUBSCRIPTION_MODELS.grok.length,
}

interface ModelUsageSeed {
  model: string
  tokensM: number
  hit: number
  requests: number
  equiv: number
  paid: number
  targets: Record<string, number>
}

const USAGE: ModelUsageSeed[] = [
  { model: "claude-opus-5-5", tokensM: 21.4, hit: 0.91, requests: 1842, equiv: 412.8, paid: 12.3, targets: { "acct:cc-max-1": 452, "acct:cc-max-2": 520, "acct:cc-max-3": 250, "acct:cc-max-5": 454, "acct:ag-ultra-1": 129, "api:anthropic-api": 37 } },
  { model: "gpt-6-astra", tokensM: 9.1, hit: 0.805, requests: 1210, equiv: 96.4, paid: 9.95, targets: { "acct:codex-pro-1": 610, "acct:codex-pro-2": 455, "api:openai-api": 121, "api:azure-openai": 24 } },
  { model: "claude-sonnet-5-5", tokensM: 8.2, hit: 0.88, requests: 964, equiv: 88.1, paid: 3.1, targets: { "acct:cc-max-1": 188, "acct:cc-max-2": 211, "acct:cc-max-3": 340, "acct:cc-max-5": 186, "api:anthropic-api": 39 } },
  { model: "gemini-4-neon", tokensM: 2.5, hit: 0.72, requests: 318, equiv: 12.4, paid: 0, targets: { "acct:ag-ultra-1": 318 } },
]

/**
 * The Workspace QA scenario, `?demo=workspace` (`?demo=1` keeps the default fleet as it is): every Antigravity account
 * on a Google Workspace plan, so the Gemini lane is all unmetered (no quota known, no third-party lane), while every
 * other provider keeps room. Unmetered accounts serve no forecast Gemini, so Antigravity (Gemini) runs dry first and
 * leads the forecast: the default "All providers" chart shows that lane only.
 */
function workspaceScenarioSeed(s: Seed): Seed {
  if (s.provider === "antigravity") {
    const marker = bucket("family_seven_day:claude_gpt", 100, 0, { resets_at: null, eligible: false, ineligible_reason: PLAN_NOT_INCLUDED })
    return { id: s.id, provider: s.provider, label: s.label, plan: "ws-gemini-teams-premium-tier", buckets: [marker], planDetails: s.planDetails }
  }
  return { ...s, lockH: undefined, hardLockH: undefined, buckets: s.buckets?.map((b) => ({ ...b, used_pct: Math.min(b.used_pct, 40) })) }
}

const workspaceScenario = typeof window !== "undefined" && new URLSearchParams(window.location.search).get("demo") === "workspace"

/**
 * The estimated Team quota QA scenario, `?demo=estimates`: the default fleet plus three Workspace Team domains whose
 * Gemini is estimated from the example config's placeholder budgets (`team-default`, 100M a short window, 1B a
 * week). `example.com` is weekly-limited (a running weekly lock, out until it ends); `example.org` has an open short
 * window that runs out before it resets; `example.net` used more than its short-window estimate with no lock
 * (`over_budget`, the drawer's "Used more than estimated").
 */
const estimatesScenario = typeof window !== "undefined" && new URLSearchParams(window.location.search).get("demo") === "estimates"

/** The `?demo=estimates` domain pools, as the router reports them in `capacity.estimates`. */
export function demoEstimatePools(): EstimatedPool[] {
  return [
    {
      domain: "example.com",
      profile: "team-default",
      seats: ["ag-team-a1", "ag-team-a2"],
      active_seats: 2,
      short_window_hours: 5,
      short: { budget_tokens: 100_000_000, used_tokens: 20_000_000, remaining_pct: 80, started_at: at(-1), resets_at: at(4), limited: false, over_budget: false, exhausts_at: null, anchor: "rolling" },
      week: { budget_tokens: 1_000_000_000, used_tokens: 1_000_000_000, remaining_pct: 0, started_at: null, resets_at: at(52), limited: true, over_budget: false, exhausts_at: null, anchor: "lock" },
      burn_tokens_per_hour: 3_500_000,
      usd_per_mtok: 0.42,
    },
    {
      domain: "example.org",
      profile: "team-default",
      seats: ["ag-team-b1", "ag-team-b2", "ag-team-b3"],
      active_seats: 3,
      short_window_hours: 5,
      short: { budget_tokens: 100_000_000, used_tokens: 38_000_000, remaining_pct: 62, started_at: at(-2), resets_at: at(3), limited: false, over_budget: false, exhausts_at: at(2), anchor: "rolling" },
      week: { budget_tokens: 1_000_000_000, used_tokens: 690_000_000, remaining_pct: 31, started_at: at(-110), resets_at: at(58), limited: false, over_budget: false, exhausts_at: at(10), anchor: "lock" },
      burn_tokens_per_hour: 31_000_000,
      usd_per_mtok: 0.42,
    },
    {
      domain: "example.net",
      profile: "team-default",
      seats: ["ag-team-c1"],
      active_seats: 1,
      short_window_hours: 5,
      short: { budget_tokens: 100_000_000, used_tokens: 112_000_000, remaining_pct: 0, started_at: at(-3), resets_at: at(2), limited: false, over_budget: true, exhausts_at: null, anchor: "rolling" },
      week: { budget_tokens: 1_000_000_000, used_tokens: 412_000_000, remaining_pct: 58.8, started_at: at(-78), resets_at: at(90), limited: false, over_budget: false, exhausts_at: at(65), anchor: "rolling" },
      burn_tokens_per_hour: 9_000_000,
      usd_per_mtok: 0.42,
    },
  ]
}

/** `?demo=estimates` seats: unmetered Workspace Team accounts whose figures come from their pool. */
const ESTIMATE_SEEDS: Seed[] = [
  { id: "ag-team-a1", provider: "antigravity", label: "Team example.com #1", plan: "ws-gemini-teams-premium-tier" },
  { id: "ag-team-a2", provider: "antigravity", label: "Team example.com #2", plan: "ws-gemini-teams-premium-tier" },
  { id: "ag-team-b1", provider: "antigravity", label: "Team example.org #1", plan: "ws-gemini-teams-premium-tier" },
  { id: "ag-team-b2", provider: "antigravity", label: "Team example.org #2", plan: "ws-gemini-teams-premium-tier" },
  { id: "ag-team-b3", provider: "antigravity", label: "Team example.org #3", plan: "ws-gemini-teams-premium-tier" },
  { id: "ag-team-c1", provider: "antigravity", label: "Team example.net #1", plan: "ws-gemini-teams-premium-tier" },
]

/**
 * An estimated seat's capacity: read from its pool's estimated Gemini windows as the router evaluates them, quota
 * never known, `quota_estimated` set.
 */
function estimatedCap(a: Account, pool: EstimatedPool): AccountCapacity {
  const est: QuotaBucket[] = []
  const left = (h: string | null) => (h ? (Date.parse(h) - NOW) / H : 0)
  if (pool.short) est.push(bucket("family_five_hour:gemini", 100 - pool.short.remaining_pct, left(pool.short.resets_at)))
  if (pool.week) est.push(bucket("family_seven_day:gemini", 100 - pool.week.remaining_pct, left(pool.week.resets_at)))
  const c = deriveAccountCapacity({ ...a, buckets: [...a.buckets, ...est] }, NOW)
  return { ...c, quota_known: false, quota_estimated: true, families: c.families.map((f) => (f.family === "gemini" ? { ...f, estimated: true } : f)) }
}

/**
 * The account-health QA scenario, `?demo=health` (`?demo=1` keeps the default fleet as it is): the default demo plus
 * a suspect account (ranked last, still routable, its bars as they are), an account whose test turn runs for about
 * 3 s before it passes (`probing` meanwhile, a second one answers 409), and one whose test turn never reaches the router.
 */
const healthScenario = typeof window !== "undefined" && new URLSearchParams(window.location.search).get("demo") === "health"

/** The `?demo=health` accounts: suspect, the slow test turn, and the test turn that never reaches the router. */
export const HEALTH_QA = { suspect: "ag-ultra-4", slow: "codex-pro-1", unreachable: "cc-max-5" } as const

/** How long the slow test turn runs, in ms (tests shorten it). */
export const SLOW_PROBE = { ms: 3000 }

/** Labels QA can find the two accounts by: nothing else on their rows tells them apart. */
const HEALTH_QA_LABELS: Record<string, string> = {
  [HEALTH_QA.slow]: "OpenAI Pro #1 · Slow test turn",
  [HEALTH_QA.unreachable]: "Claude Max #5 · Test turn fails",
}

const HEALTH_QA_SEEDS: Record<string, Partial<AccountHealth>> = {
  // Never served, and its last test turns timed out: ranked last, still routable.
  [HEALTH_QA.suspect]: {
    state: "suspect",
    reason: "PROBE_FAILED",
    since: at(-3),
    evidence: { failed: 2, succeeded: 0, window_attempts: 2, window_succeeded: 0 },
    last_success_at: null,
    last_probe: { at: at(-3), ok: false, error_class: "unknown", error: "probe timed out after 90s", latency_ms: 90_000, model: "gemini-4-neon", trigger: "auto" },
    next_probe_at: at(2),
  },
  // No traffic yet to tell either way: its slow test turn passes and makes it healthy.
  [HEALTH_QA.slow]: {
    state: "unverified",
    reason: null,
    since: at(-6),
    evidence: { failed: 0, succeeded: 0, window_attempts: 0, window_succeeded: 0 },
    last_success_at: null,
  },
}

function healthScenarioSeed(s: Seed): Seed {
  const label = HEALTH_QA_LABELS[s.id]
  return label ? { ...s, label } : s
}

/**
 * The Grok connection QA scenario, `?demo=grok` (`?demo=1` keeps the default fleet as it is): the default demo plus
 * Grok accounts connected straight to xAI, one of them working, one whose CLI xAI finds too old and one whose
 * sign-in file can't be used, and a long-named one whose switch never saves. Saving the switch takes about 1.5 s.
 */
const grokScenario = typeof window !== "undefined" && new URLSearchParams(window.location.search).get("demo") === "grok"

/** The `?demo=grok` accounts. `off` is the default fleet's own. */
export const GROK_QA = { off: "grok-1", on: "grok-2", oldCli: "grok-3", badFile: "grok-4", unsaved: "grok-5" } as const

/** How long saving the switch takes in `?demo=grok`, in ms (tests shorten it). */
export const SLOW_SWITCH = { ms: 1500 }

const GROK_QA_SEEDS: Seed[] = [
  { id: GROK_QA.on, provider: "grok", label: "Grok #2", plan: "SuperGrok", http: true, buckets: [bucket("seven_day", 12, 120)] },
  { id: GROK_QA.oldCli, provider: "grok", label: "Grok #3", plan: "SuperGrok", http: true, buckets: [bucket("seven_day", 45, 60)] },
  { id: GROK_QA.badFile, provider: "grok", label: "Grok #4", plan: "SuperGrok", http: true, buckets: [bucket("seven_day", 20, 90)] },
  { id: GROK_QA.unsaved, provider: "grok", label: "Grok plan shared by the research and evaluation team · Save fails", plan: "SuperGrok", buckets: [bucket("seven_day", 5, 150)] },
]

/** Why the router skips them, in its own words. */
const GROK_QA_ERRORS: Record<string, Pick<Account, "direct_problem" | "last_error">> = {
  [GROK_QA.oldCli]: { direct_problem: "cli_too_old", last_error: "xAI refused this Grok CLI version: update the Grok CLI" },
  [GROK_QA.badFile]: { direct_problem: "bad_sign_in_file", last_error: "no usable Grok token: its sign-in file cannot be read" },
}

/** As the router shows it: the reason stands only while the account is on and connected directly. */
function grokConnection(a: Account): Account {
  const why = GROK_QA_ERRORS[a.id]
  return grokScenario && why && a.enabled && a.http_oauth_enabled ? { ...a, status: "error", ...why } : a
}

// ---------------------------------------------------------------- mutable state

const state = {
  accounts: [...SEEDS, ...(estimatesScenario ? ESTIMATE_SEEDS : grokScenario ? GROK_QA_SEEDS : [])].map((s) => seedAccount(workspaceScenario ? workspaceScenarioSeed(s) : healthScenario ? healthScenarioSeed(s) : s)),
  providers: PROVIDER_SEEDS.map(seedProvider),
  routes: structuredClone(ROUTES),
  discovered: structuredClone(DISCOVERED),
  /** Names taken off the list by hand: no discovery and no wildcard serves them. */
  removed: new Set(REMOVED),
  customWildcards: structuredClone(CUSTOM_WILDCARDS),
  catalog: { enabled: true, wildcard_enabled: true, poll_interval_secs: 900, stale_ttl_secs: 604_800, last_refresh_at: at(-0.4) as string | null },
  autoConsume: true,
  perProvider: {} as Partial<Record<Provider, ConsumeMode>>,
  perGrant: { "g-cc5-fable": "hold" } as Record<string, ConsumeMode>,
  redemptions: [
    { request_id: "rdm-5c1e", grant_id: "g-cc3-weekly", account_id: "cc-max-3", status: "redeemed", detail: "reset", attempts: 1, trigger: "auto", created_at: at(-52), updated_at: at(-52) },
    { request_id: "rdm-4a90", grant_id: "g-codex2-restart", account_id: "codex-pro-2", status: "redeemed", detail: "reset", attempts: 1, trigger: "manual", created_at: at(-131), updated_at: at(-131) },
  ] as Redemption[],
  auth: { api: "api_keys", portal: "none", mcp: "bearer_tokens", mcp_accept_api_keys: false, mcp_open_admin: false, portal_password_set: true } as AuthSettings,
  signedIn: false,
  keys: [
    { id: "key-laptop", name: "Laptop", key_hint: "pr_…7f3a", allowed_models: [], rate_limit_rpm: null, monthly_cap_usd: null, spent_month: monthKey(), spent_usd: 0, expires_at: null, created_at: at(-24 * 41) },
    { id: "key-ci", name: "CI runner", key_hint: "pr_…c21d", allowed_models: ["claude-sonnet-5-5"], rate_limit_rpm: 60, monthly_cap_usd: 50, spent_month: monthKey(), spent_usd: 6.4, expires_at: at(24 * 60), created_at: at(-24 * 12) },
  ] as ApiKeyRecord[],
  tokens: [
    { id: "mcp-ops", name: "Ops agent", token_hint: "prm_…0b7e", scope: "admin", expires_at: null, created_at: at(-24 * 20) },
    { id: "mcp-dash", name: "Dashboard", token_hint: "prm_…e4a2", scope: "read_only", expires_at: at(24 * 30), created_at: at(-24 * 3) },
  ] as McpTokenRecord[],
  flows: new Map<string, { provider: Provider; label: string; accountId?: string; http: boolean }>(),
  events: [] as ActivityEvent[],
  /** Model lists asked for the picker, reused for a few minutes like the router does. */
  previews: new Map<string, { at: number; base: string; value: ProviderModelsResponse }>(),
}

// ---------------------------------------------------------------- custom API model lists (picker)

const PREVIEW_TTL_MS = 5 * 60_000

const pm = (id: string, display_name?: string, extra: Partial<ProviderModel> = {}): ProviderModel => ({
  id,
  ...(display_name ? { display_name } : {}),
  image_generation: /imagen|banana|-image/i.test(id),
  ...extra,
})

/** An OpenRouter-sized list (400+ models, slashed ids), so the picker's search and window get exercised. */
function openRouterModels(): ProviderModel[] {
  const featured = [
    pm("deepseek/deepseek-v4.1-flash-1214", "DeepSeek V4.1 Flash"),
    pm("deepseek/deepseek-v4.1-pro", "DeepSeek V4.1 Pro", { efforts: ["low", "medium", "high"], default_effort: "medium" }),
    pm("anthropic/claude-opus-5.5", "Claude Opus 5.5", { efforts: ["low", "medium", "high", "xhigh"], default_effort: "high" }),
    pm("anthropic/claude-sonnet-5.5", "Claude Sonnet 5.5"),
    pm("google/gemini-nano-banana-3", "Nano Banana 3"),
    pm("qwen/qwen-4-coder", "Qwen 4 Coder"),
    pm("qwen/qwen4-max", "Qwen4 Max"),
    pm("z-ai/glm-5.4", "GLM-5.4"),
    pm("moonshotai/kimi-k3.1-pro", "Kimi K3.1 Pro"),
    pm("minimax/minimax-m4", "MiniMax M4"),
    pm("openai/gpt-6.3-astra", "GPT-6.3 Astra", { efforts: ["low", "medium", "high"], default_effort: "medium" }),
  ]
  const vendors: Array<[string, string]> = [
    ["meta-llama", "Llama"],
    ["mistralai", "Mistral"],
    ["x-ai", "Grok"],
    ["moonshotai", "Kimi"],
    ["cohere", "Command"],
    ["nvidia", "Nemotron"],
    ["microsoft", "Phi"],
    ["amazon", "Nova"],
    ["perplexity", "Sonar"],
    ["ai21", "Jamba"],
    ["nousresearch", "Hermes"],
    ["z-ai", "GLM"],
    ["minimax", "MiniMax"],
    ["baidu", "Ernie"],
    ["tencent", "Hunyuan"],
    ["inflection", "Pi"],
    ["liquid", "LFM"],
    ["ibm-granite", "Granite"],
    ["thudm", "CogView"],
    ["bytedance", "Seed"],
  ]
  const versions = ["4", "4.5", "5"]
  const sizes: Array<[string, string]> = [
    ["mini", "Mini"],
    ["small", "Small"],
    ["medium", "Medium"],
    ["large", "Large"],
    ["instruct", "Instruct"],
    ["vision", "Vision"],
    ["free", "(free)"],
  ]
  const rest: ProviderModel[] = []
  for (const [slug, family] of vendors) {
    const base = family.toLowerCase().replace(/[^a-z0-9]+/g, "-")
    for (const v of versions) for (const [size, label] of sizes) rest.push(pm(`${slug}/${base}-${v}-${size}`, `${family} ${v} ${label}`))
  }
  return [...featured, ...rest].sort((a, b) => a.id.localeCompare(b.id))
}

const PROVIDER_MODELS: Record<string, () => ProviderModel[]> = {
  openrouter: openRouterModels,
  "anthropic-api": () => [pm("claude-fable-5-2", "Claude Fable 5.2"), pm("claude-haiku-5", "Claude Haiku 5"), pm("claude-opus-5-5", "Claude Opus 5.5"), pm("claude-sonnet-5-5", "Claude Sonnet 5.5")],
  "openai-api": () => [
    pm("gpt-6-astra", "GPT-6 Astra", { efforts: ["low", "medium", "high"], default_effort: "medium" }),
    pm("gpt-6-image", "GPT-6 Image"),
    pm("gpt-6.3-astra", "GPT-6.3 Astra", { efforts: ["low", "medium", "high", "xhigh"], default_effort: "medium" }),
  ],
  "azure-openai": () => [pm("gpt-6-astra-prod"), pm("gpt-6-mini-prod")],
  "gemini-api": () => [pm("gemini-4-hybrid", "Gemini 4 Hybrid"), pm("gemini-4-neon", "Gemini 4 Neon"), pm("gemini-nano-banana-3", "Nano Banana 3")],
}

/** APIs whose list can't be read: one is refused, one has no list. */
const LIST_FAILS: Record<string, string> = { "aws-bedrock": "credential was rejected", "google-vertex": "upstream returned HTTP 404" }

/** `GET /api/providers/{id}/models`: the same answer shape, cache and plain errors as the router. */
function providerModels(id: string, refresh: boolean): ProviderModelsResponse {
  const p = state.providers.find((x) => x.id === id)
  if (!p) throw notFound(`api provider \`${id}\``)
  const why = p.keys.length === 0 ? "credential was rejected" : LIST_FAILS[id]
  if (why) throw new ApiError(502, "upstream_error", `could not list the models of \`${id}\`: ${why}`)
  const prev = state.previews.get(id)
  if (!refresh && prev && prev.base === p.base_url && Date.now() - prev.at < PREVIEW_TTL_MS) return { ...prev.value, cached: true }
  const models = (PROVIDER_MODELS[id] ?? (() => []))()
  const value: ProviderModelsResponse = { provider_id: id, models, cached: false, fetched_at: new Date().toISOString() }
  state.previews.set(id, { at: Date.now(), base: p.base_url, value })
  return value
}

// ---------------------------------------------------------------- activity events

type EventSeed = Omit<ActivityEvent, "id" | "ts"> & { h: number }

/** Plain-English history spanning every kind, oldest first, worded like the router's own summaries. */
const EVENT_SEEDS: EventSeed[] = [
  { h: -70, kind: "signin_alert", severity: "info", provider: "antigravity", account_id: "ag-ultra-1", summary: "Antigravity Ultra #1 is signed in and ready" },
  { h: -60, kind: "account_control", severity: "info", provider: "claude_code", account_id: "cc-max-3", summary: "Claude Max #3 set to Save for last", detail: { change: "routing_priority", from: "normal", to: "save_for_last" } },
  { h: -52, kind: "reset_redeemed", severity: "info", provider: "claude_code", account_id: "cc-max-3", summary: "Used a banked reset on Claude Max #3 automatically" },
  { h: -44, kind: "account_health", severity: "info", provider: "claude_code", account_id: "cc-max-1", summary: "Claude Max #1: healthy again", detail: { state: "healthy", reason: null, previous_state: "suspect", previous_reason: "PROBE_FAILED" } },
  { h: -40, kind: "account_switch", severity: "info", provider: "claude_code", account_id: "cc-max-1", model: "claude-opus-5-5", summary: "Switched claude-opus-5-5 from Claude Max #2 to Claude Max #1" },
  { h: -36, kind: "quota_lock", severity: "warn", provider: "codex", account_id: "codex-pro-2", model: "gpt-6-astra", summary: "OpenAI Pro #2 reached its limit for gpt-6-astra; paused until 09:00 UTC" },
  { h: -30, kind: "paid_api_spill", severity: "warn", provider: "openai-api", model: "gpt-6-astra", target: "api:openai-api", summary: "No subscription account could serve gpt-6-astra, so paid API OpenAI API took over" },
  { h: -29.9, kind: "account_health", severity: "error", provider: "antigravity", account_id: "ag-ultra-8", summary: "Antigravity Ultra #8: broken (Never served)", detail: { state: "broken", reason: "NEVER_SERVED", previous_state: "unverified", previous_reason: null } },
  { h: -26, kind: "account_control", severity: "info", provider: "antigravity", account_id: "ag-ultra-6", summary: "Antigravity Ultra #6 is resting and takes no requests", detail: { change: "routing_priority", from: "normal", to: "rest" } },
  { h: -22, kind: "account_switch", severity: "info", provider: "antigravity", account_id: "ag-ultra-3", model: "gemini-4-neon", summary: "Switched gemini-4-neon from Antigravity Ultra #6 to Antigravity Ultra #3" },
  { h: -20, kind: "signin_alert", severity: "warn", provider: "antigravity", account_id: "ag-ultra-9", summary: "Antigravity Ultra #9 needs to be signed in again" },
  { h: -18, kind: "account_control", severity: "info", provider: "claude_code", account_id: "cc-max-2", summary: "Claude Max #2 set to Use first", detail: { change: "routing_priority", from: "normal", to: "use_first" } },
  { h: -16, kind: "account_switch", severity: "info", provider: "claude_code", account_id: "cc-max-5", model: "claude-sonnet-5-5", summary: "Switched claude-sonnet-5-5 from Claude Max #1 to Claude Max #5" },
  { h: -14, kind: "quota_lock", severity: "warn", provider: "antigravity", account_id: "ag-ultra-13", model: "gemini-4-neon", summary: "Antigravity Ultra #13 reached its limit for gemini-4-neon; paused for now" },
  { h: -12, kind: "reset_redeemed", severity: "error", provider: "codex", account_id: "codex-pro-1", summary: "A banked reset on OpenAI Pro #1 was turned down by the provider" },
  { h: -10, kind: "signin_alert", severity: "warn", provider: "antigravity", account_id: "ag-ultra-15", summary: "Antigravity Ultra #15 needs to be signed in again" },
  { h: -8, kind: "account_switch", severity: "info", provider: "codex", account_id: "codex-pro-1", model: "gpt-6-astra", summary: "Switched gpt-6-astra from OpenAI Pro #2 to OpenAI Pro #1" },
  { h: -7, kind: "paid_api_spill", severity: "warn", provider: "anthropic-api", model: "claude-opus-5-5", target: "api:anthropic-api", summary: "No subscription account could serve claude-opus-5-5, so paid API Anthropic API took over" },
  { h: -6, kind: "signin_alert", severity: "warn", provider: "claude_code", account_id: "cc-max-4", summary: "Claude Max #4 needs to be signed in again" },
  { h: -5.5, kind: "signin_alert", severity: "warn", provider: "claude_code", summary: `3 Claude logins end ${daySpan(at(24 * 4), at(24 * 9))} (estimated)`, detail: { accounts: ["cc-max-1", "cc-max-3", "cc-max-5"], login_ends: { earliest: at(24 * 4), latest: at(24 * 9), estimated: true } } },
  { h: -5, kind: "quota_lock", severity: "warn", provider: "codex", account_id: "codex-pro-1", model: "gpt-6-astra", summary: "OpenAI Pro #1 reached its limit for gpt-6-astra; paused for now" },
  { h: -5, kind: "account_health", severity: "error", provider: "antigravity", account_id: "ag-ultra-10", summary: "Antigravity Ultra #10: broken (Whole domain out)", detail: { state: "broken", reason: "TENANT_DRAIN", previous_state: "healthy", previous_reason: null, domain: DRAIN_DOMAIN } },
  { h: -4.8, kind: "account_health", severity: "error", provider: "antigravity", account_id: "ag-ultra-11", summary: "Antigravity Ultra #11: broken (Whole domain out)", detail: { state: "broken", reason: "TENANT_DRAIN", previous_state: "healthy", previous_reason: null, domain: DRAIN_DOMAIN } },
  { h: -4, kind: "account_switch", severity: "info", provider: "claude_code", account_id: "cc-max-2", model: "claude-opus-5-5", summary: "Switched claude-opus-5-5 from Claude Max #1 to Claude Max #2" },
  { h: -3, kind: "signin_alert", severity: "warn", provider: "antigravity", account_id: "ag-ultra-2", summary: "Antigravity Ultra #2 needs to be verified with its provider before it can serve again" },
  { h: -2.5, kind: "account_switch", severity: "info", provider: "antigravity", account_id: "ag-ultra-1", model: "gemini-4-neon", summary: "Switched gemini-4-neon from Antigravity Ultra #4 to Antigravity Ultra #1" },
  { h: -2, kind: "paid_api_spill", severity: "warn", provider: "openai-api", model: "gpt-6-astra", target: "api:openai-api", summary: "No subscription account could serve gpt-6-astra, so paid API OpenAI API took over" },
  { h: -1.2, kind: "quota_lock", severity: "warn", provider: "antigravity", account_id: "ag-ultra-12", model: "gemini-4-neon", summary: "Antigravity Ultra #12 kept failing for gemini-4-neon; paused for a few minutes" },
  { h: -0.5, kind: "account_switch", severity: "info", provider: "claude_code", account_id: "cc-max-1", model: "claude-sonnet-5-5", summary: "Switched claude-sonnet-5-5 from Claude Max #2 to Claude Max #1" },
  { h: -0.2, kind: "account_switch", severity: "info", provider: "codex", account_id: "codex-pro-1", model: "gpt-6-astra", summary: "Switched gpt-6-astra from OpenAI Pro #1 to OpenAI Pro #2" },
]

state.events = EVENT_SEEDS.map(({ h, ...e }, i) => ({ ...e, id: i + 1, ts: at(h) }))

/** Appends an event as the router records one: next id, now. */
function recordEvent(e: Omit<ActivityEvent, "id" | "ts">) {
  const id = (state.events[state.events.length - 1]?.id ?? 0) + 1
  state.events.push({ ...e, id, ts: new Date().toISOString() })
}

const EVENT_KINDS: ActivityEventKind[] = ["account_switch", "quota_lock", "reset_redeemed", "paid_api_spill", "signin_alert", "account_control", "account_health"]
const PRIORITIES: RoutingPriority[] = ["use_first", "normal", "save_for_last", "rest"]
const PRIORITY_LABEL: Record<RoutingPriority, string> = { use_first: "Use first", normal: "Normal", save_for_last: "Save for last", rest: "Rest" }
const BAND: Record<RoutingPriority, number> = { use_first: 0, normal: 1, save_for_last: 2, rest: 3 }

/** `GET /api/events`: newest first, filtered, paged by id like the router. */
function eventsPage(q: URLSearchParams): ActivityEventsPage {
  const rawLimit = q.get("limit")
  const limit = rawLimit == null ? 50 : Number(rawLimit)
  if (!Number.isInteger(limit)) throw invalid("argument `limit`: expected a whole number")
  const n = Math.max(1, Math.min(200, limit))
  const kind = q.get("kind")
  if (kind && !EVENT_KINDS.includes(kind as ActivityEventKind)) throw invalid(`\`kind\` must be one of ${EVENT_KINDS.join(", ")}`)
  const before = q.get("before_id")
  const beforeId = before == null ? null : Number(before)
  if (beforeId !== null && !Number.isInteger(beforeId)) throw invalid("argument `before_id`: expected a whole number")
  const since = q.get("since")
  const sinceMs = since ? Date.parse(since) : null
  if (since && Number.isNaN(sinceMs)) throw invalid("argument `since`: expected an RFC 3339 time")
  const match = [...state.events]
    .reverse()
    .filter(
      (e) =>
        (!kind || e.kind === kind) &&
        (!q.get("account_id") || e.account_id === q.get("account_id")) &&
        (!q.get("provider") || e.provider === q.get("provider")) &&
        (beforeId === null || e.id < beforeId) &&
        (sinceMs === null || Date.parse(e.ts) >= sinceMs!),
    )
  const events = match.slice(0, n)
  const has_more = match.length > n
  return { events, has_more, next_before_id: has_more ? events[events.length - 1]!.id : null }
}

if (typeof window !== "undefined") {
  const q = new URLSearchParams(window.location.search)
  if (q.get("signin") === "1") state.auth.portal = "password"
}

function monthKey() {
  const d = new Date(NOW)
  return `${d.getUTCFullYear()}-${String(d.getUTCMonth() + 1).padStart(2, "0")}`
}

/** When a Claude Code login ends, as the router reads it: the date Anthropic gave, or 27 to 30 days after the sign-in. */
function demoLoginEnds(s: Pick<Seed, "provider" | "signin" | "signedInDaysAgo">): LoginEnds | null {
  if (s.provider !== "claude_code" || s.signin) return null
  const ago = s.signedInDaysAgo
  return ago === undefined ? { earliest: at(24 * 23), latest: at(24 * 26), estimated: false } : { earliest: at(24 * (27 - ago)), latest: at(24 * (30 - ago)), estimated: true }
}

/** The one alert item for every enabled account whose login ends soon. */
function loginsEnding(accounts: Account[]): Attention[] {
  const soon = accounts.filter((a) => a.enabled && loginEndsSoon(a.login_ends, Date.now()))
  const ends = soon.map((a) => a.login_ends!)
  if (!ends.length) return []
  return [
    {
      kind: "logins_ending",
      provider: "claude_code",
      accounts: soon.map((a) => a.id),
      earliest: ends.map((e) => e.earliest).sort()[0]!,
      latest: ends.map((e) => e.latest).sort().at(-1)!,
      estimated: ends.some((e) => e.estimated),
    },
  ]
}

function seedAccount(s: Seed): Account {
  const grants = GRANTS.filter((g) => g.accountId === s.id).map((g) => ({ ...g.grant }))
  return {
    id: s.id,
    provider: s.provider,
    label: s.label,
    plan_tier: s.plan,
    enabled: true,
    routing_priority: s.priority ?? "normal",
    http_oauth_enabled: !!s.http,
    http_oauth_supported: httpOauthAllowed(s.provider),
    status: s.signin ? "needs_signin" : s.verify ? "validation_required" : "active",
    needs_signin: !!s.signin,
    validation_required: !!s.verify,
    expiring_soon: grants.some((g) => g.expiring_soon),
    last_error: s.signin ? "Refresh token was revoked" : s.verify ? "VALIDATION_REQUIRED" : null,
    last_checked_at: at(s.checkedH ?? -0.1),
    credential_expires_at: s.signin ? at(-30) : at(24 * 20),
    login_ends: demoLoginEnds(s),
    buckets: s.buckets ?? [],
    lock: s.hardLockH
      ? { kind: "hard", rejected_at: at(-0.3), until: at(s.hardLockH), reason: "Quota exhausted" }
      : s.lockH
        ? { kind: "transient", rejected_at: at(-0.2), until: at(s.lockH), reason: "Rate limited; cooling down" }
        : null,
    active_sessions: s.buckets ? (s.provider === "claude_code" ? 3 : 1) : 0,
    grants,
    ...(s.planDetails ? { plan_details: s.planDetails } : {}),
    account_health: seedHealth(s),
  }
}

function seedProvider(p: ProviderSeed): ApiProvider {
  return {
    id: p.id,
    name: p.name,
    dialect: p.dialect,
    base_url: p.base_url,
    enabled: true,
    headers: {},
    model_aliases: p.aliases,
    daily_cap_usd: p.daily,
    monthly_cap_usd: p.monthly,
    weight: 1,
    priority: 0,
    pricing: { input_per_mtok: 0, output_per_mtok: 0, cache_read_per_mtok: 0, cache_write_per_mtok: 0, per_image: 0 },
    keys: [{ id: `${p.id}-k1`, hint: p.hint }],
    discovery: p.discovery ?? { enabled: false },
    health: {
      id: p.id,
      name: p.name,
      dialect: p.dialect,
      enabled: true,
      breaker: p.openModels?.length ? "open" : "closed",
      open_until: p.openModels?.length ? at(0.15) : null,
      consecutive_failures: p.failures ?? 0,
      ewma_ttft_ms: p.ttft,
      in_flight: 0,
      spend_today_usd: p.today,
      spend_month_usd: p.month,
      daily_cap_usd: p.daily,
      monthly_cap_usd: p.monthly,
      key_count: 1,
      key_hints: [p.hint],
      available: true,
      skip_reason: null,
      model_breakers: (p.openModels ?? []).map((model) => ({
        model,
        breaker: "open" as const,
        open_until: at(0.15),
        consecutive_failures: p.failures ?? 0,
        probe_in_flight: false,
      })),
    },
  }
}

// ---------------------------------------------------------------- capacity and forecast simulation

const shape = (t: number) => {
  const h = new Date(t).getHours()
  return h >= 9 && h < 23 ? 1.35 : 0.45
}
const AVG_SHAPE = (14 * 1.35 + 10 * 0.45) / 24
const floorHour = (t: number) => Math.floor(t / H) * H

/** Dollars at API prices one plan-weight unit holds per week, by provider. */
const USD_WEEK: Record<Provider, number> = { claude_code: 30, codex: 90, antigravity: 25, muse: 40, grok: 40 }
/** Share of the week a full 5h window holds: a quarter for Antigravity, like the router. */
const FIVE_SHARE: Record<Provider, number> = { claude_code: 0.18, codex: 0.18, antigravity: 0.25, muse: 0.18, grok: 0.18 }
/** Providers whose tiers are measured from use; the rest are estimated from the plan. */
const MEASURED = new Set<Provider>(["claude_code", "codex"])

/** Like the router: a Workspace Antigravity account carries a `claude_gpt` marker its plan does not include. */
function withPlanMarker(c: AccountCapacity): AccountCapacity {
  if (c.provider !== "antigravity" || !isWorkspacePlan(c.plan_tier) || c.families.some((f) => f.family === "claude_gpt")) return c
  const marker = { family: "claude_gpt", short_left_pct: null, short_resets_at: null, week_left_pct: null, week_resets_at: null, usable_now_pct: 0, trapped_week_pct: 0, eligible: false, ineligible_reason: PLAN_NOT_INCLUDED }
  return { ...c, families: [...c.families, marker], exhausted_scopes: [...c.exhausted_scopes, "claude_gpt"] }
}

/** Families an account reports quota for (never a plan-not-included marker). */
const quotaFamilies = (c: AccountCapacity) => c.families.filter((f) => f.ineligible_reason !== PLAN_NOT_INCLUDED)

/** Capacity of every account as the router would report it, with calibration and route order. */
function demoCaps(): AccountCapacity[] {
  const views = accountsView()
  const health = new Map(views.map((a) => [a.id, a.account_health]))
  const pools = estimatesScenario ? demoEstimatePools() : []
  const caps = views.map((a) => {
    const pool = pools.find((p) => p.seats.includes(a.id))
    const c = withPlanMarker(pool ? estimatedCap(a, pool) : deriveAccountCapacity(a, NOW))
    const measured = MEASURED.has(a.provider)
    return { ...c, calibrated: measured, calibration_source: measured ? ("measured" as const) : ("nominal" as const) }
  })
  for (const p of PROVIDERS) {
    // Health first (excluded accounts serve nothing, unverified and suspect ones come last), then priority bands
    // (resting accounts serve nothing), then the soonest weekly reset.
    const ready = caps
      .filter((c) => c.provider === p && c.state === "ready" && !isResting(c) && !isExcluded(c))
      .sort(
        (x, y) =>
          healthRank(health.get(x.account_id)) - healthRank(health.get(y.account_id)) ||
          BAND[priorityOf(x)] - BAND[priorityOf(y)] ||
          Date.parse(x.week_resets_at ?? at(999)) - Date.parse(y.week_resets_at ?? at(999)),
      )
    ready.forEach((c, i) => (c.route_rank = i)) // 0 = next to serve, as the router ranks
  }
  return caps
}

/** Average daily dollars each provider's subscriptions (or one Antigravity lane) serve, from the usage seeds. */
function dailyUsd(p: Provider, lane: string | null = null): number {
  let total = 0
  for (const u of USAGE) {
    if (lane && laneOfModel(u.model) !== lane) continue
    for (const [target, req] of Object.entries(u.targets)) {
      if (!target.startsWith("acct:")) continue
      const acct = state.accounts.find((a) => a.id === target.slice(5))
      if (acct?.provider === p) total += (u.equiv * req) / u.requests
    }
  }
  return total
}

const apiFallback = (p: Provider) =>
  state.routes.some((r) => r.tiers.some((t) => t.target.kind === "subscription_pool" && t.target.provider === p) && r.tiers.some((t) => t.target.kind === "api_provider_pool" && t.target.providers.length > 0))

interface SimAcct {
  cap: AccountCapacity
  s: number | null
  w: number | null
  sr: number | null
  wr: number | null
  lockUntil: number | null
  active: boolean
}

interface SimHour {
  t: number
  usable: number
  week: number
  demand: number
  served: number
  unmet: number
  ready: number
  waiting: number
  spent: number
  lanes: Array<{ state: LaneState; usable: number; week: number }>
}

interface SimRun {
  hours: SimHour[]
  accts: SimAcct[]
  events: Array<SwimlaneEvent & { account: string; before: number; after: number }>
}

const ms = (iso: string | null | undefined) => (iso ? Date.parse(iso) : null)

function usableOf(a: SimAcct, t: number): number {
  if (!a.active || (a.lockUntil && t < a.lockUntil)) return 0
  return Math.max(0, Math.min(a.s ?? 100, a.w ?? 100))
}

function laneOf(a: SimAcct, t: number): LaneState {
  if (!a.active) return "inactive"
  // A hard lock wins over the windows, as in the router's forecast. Transient locks never get here.
  if (a.lockUntil && t < a.lockUntil) return "locked"
  if ((a.w ?? 100) <= 0) return "week_spent"
  if ((a.s ?? 100) <= 0) return "waiting_5h"
  return "ready"
}

/** A what-if: demand scaled, accounts taken offline, one banked reset used at once in place of the plan's. */
interface SimOpts {
  mult?: number
  offline?: ReadonlySet<string>
  preview?: string | null
}

/** Hour-by-hour run of one provider's pool (or one Antigravity lane) against forecast demand, with or without planned resets. */
function simulate(p: Provider, horizon: number, withResets: boolean, caps: AccountCapacity[], o: SimOpts = {}, lane: string | null = null): SimRun {
  const accts: SimAcct[] = laneAccounts(caps, { provider: p, group: lane })
    .filter((c) => c.enabled)
    .map((c) => {
      // Only hard locks reach the hourly simulation, as in the router; a transient lock stays in the snapshot. An
      // excluded account serves nothing, like a resting one: none of its resets is an unlock of the pool.
      const acct = state.accounts.find((x) => x.id === c.account_id)
      const lock = acct?.lock
      return {
        cap: c,
        s: c.short_left_pct,
        w: c.week_left_pct ?? (c.quota_known ? 100 : null),
        sr: ms(c.short_resets_at),
        wr: ms(c.week_resets_at),
        lockUntil: lock?.kind === "hard" ? ms(lock.until) : null,
        // Resting, excluded and offline accounts serve nothing, as in the router's forecast.
        active: c.quota_known && c.state !== "needs_signin" && c.state !== "disabled" && !isResting(c) && !isExcluded(c) && !o.offline?.has(c.account_id),
      }
    })
  const total = accts.reduce((x, a) => x + a.cap.tier_weight, 0)
  const previewed = o.preview ? GRANTS.find((x) => x.grant.id === o.preview) : undefined
  const grants = o.preview
    ? previewed && previewed.provider === p
      ? [{ t: NOW, account: previewed.accountId, restarts: previewed.grant.restarts_week }]
      : []
    : withResets
    ? recommendations().flatMap((r) => {
        const t = r.provider === p && r.effective_mode !== "hold" && r.action.type !== "hold" ? (r.action.type === "spend_now" ? NOW : ms(r.scheduled_at)) : null
        const g = GRANTS.find((x) => x.grant.id === r.grant_id)?.grant
        return t !== null && g ? [{ t, account: r.account_id, restarts: g.restarts_week }] : []
      })
    : []
  const rate = (dailyUsd(p, lane) / 24 / AVG_SHAPE) * (o.mult ?? 1)
  const t0 = floorHour(NOW)
  const hours: SimHour[] = []
  const events: SimRun["events"] = []
  for (let h = 0; h < horizon; h++) {
    const t = t0 + h * H
    const end = t + H
    for (const a of accts) {
      const before = usableOf(a, t)
      const usd = a.cap.tier_weight * USD_WEEK[p]
      const push = (kind: SwimlaneEvent["kind"], at: number, wasted = 0) =>
        events.push({ at: new Date(at).toISOString(), kind, group: null, adds_pct: Math.max(0, usableOf(a, t) - before), wasted_pct: wasted, wasted_usd: (wasted / 100) * usd, calibrated: a.cap.calibrated, account: a.cap.account_id, before, after: usableOf(a, t) })
      if (a.sr !== null && a.sr < end && a.s !== null) {
        const at = Math.max(a.sr, t)
        a.s = 100
        a.sr = null
        if (a.active) push("reset_5h", at)
      }
      if (a.wr !== null && a.wr < end && a.w !== null) {
        const at = Math.max(a.wr, t)
        const left = a.w
        a.w = 100
        a.wr = a.wr + 168 * H
        if (a.active) push("reset_7d", at, left)
      }
      for (const g of grants) {
        if (g.account === a.cap.account_id && g.t >= t && g.t < end) {
          a.w = 100
          if (a.s !== null) a.s = 100
          if (g.restarts) a.wr = g.t + 168 * H
          if (a.active) push("grant_redeem", g.t)
        }
      }
    }
    const lanes = accts.map((a) => ({ state: laneOf(a, t), usable: usableOf(a, t), week: a.w ?? 100 }))
    const usable = total > 0 ? accts.reduce((x, a) => x + a.cap.tier_weight * usableOf(a, t), 0) / total : 0
    const week = total > 0 ? accts.reduce((x, a) => x + a.cap.tier_weight * (a.active ? (a.w ?? 100) : 0), 0) / total : 0
    const demand = rate * shape(t)
    let left = demand
    for (const a of [...accts].sort((x, y) => (x.wr ?? Infinity) - (y.wr ?? Infinity))) {
      if (left <= 0) break
      const u = usableOf(a, t)
      if (u <= 0) continue
      const wk = a.cap.tier_weight * USD_WEEK[p]
      const five = wk * FIVE_SHARE[p]
      const room = Math.min(a.s === null ? Infinity : (a.s / 100) * five, a.w === null ? Infinity : (a.w / 100) * wk)
      const take = Math.min(left, room)
      if (take <= 0) continue
      left -= take
      if (a.s !== null) {
        a.s = Math.max(0, a.s - (take / five) * 100)
        if (a.sr === null) a.sr = t + 5 * H
        if (a.s <= 0.0001) events.push({ at: new Date(t + H / 2).toISOString(), kind: "exhaust_5h", group: null, adds_pct: 0, wasted_pct: 0, wasted_usd: 0, calibrated: a.cap.calibrated, account: a.cap.account_id, before: u, after: 0 })
      }
      if (a.w !== null) {
        a.w = Math.max(0, a.w - (take / wk) * 100)
        if (a.wr === null) a.wr = t + 168 * H
        if (a.w <= 0.0001) events.push({ at: new Date(t + H / 2).toISOString(), kind: "exhaust_7d", group: null, adds_pct: 0, wasted_pct: 0, wasted_usd: 0, calibrated: a.cap.calibrated, account: a.cap.account_id, before: u, after: 0 })
      }
    }
    hours.push({
      t,
      usable,
      week,
      demand,
      served: demand - Math.max(0, left),
      unmet: Math.max(0, left),
      ready: lanes.filter((l) => l.state === "ready").length,
      waiting: lanes.filter((l) => l.state === "waiting_5h").length,
      spent: lanes.filter((l) => l.state === "week_spent").length,
      lanes,
    })
  }
  return { hours, accts, events }
}

const r2 = (n: number) => Math.round(n * 100) / 100
const r1 = (n: number) => Math.round(n * 10) / 10

function outcome(h: SimHour, p: Provider): HourOutcome {
  if (h.demand <= 0) return "idle"
  if (h.unmet > 0.01) return apiFallback(p) ? "paid_api" : "outage"
  return h.usable < 15 ? "tight" : "covered"
}

function hourPoints(p: Provider, without: SimRun, withR: SimRun): HourPoint[] {
  return without.hours.map((a, i) => {
    const b = withR.hours[i]!
    return {
      t: new Date(a.t).toISOString(),
      without_resets: r2(a.week),
      with_resets: r2(b.week),
      api_spill_usd_without: r2(a.unmet),
      api_spill_usd_with: r2(b.unmet),
      usable_pct_without: r1(a.usable),
      usable_pct_with: r1(b.usable),
      demand_usd: r2(a.demand),
      served_usd_without: r2(a.served),
      served_usd_with: r2(b.served),
      unmet_usd_without: r2(a.unmet),
      unmet_usd_with: r2(b.unmet),
      outcome_without: outcome(a, p),
      outcome_with: outcome(b, p),
      ready_count_without: a.ready,
      ready_count_with: b.ready,
      waiting_5h_count_without: a.waiting,
      waiting_5h_count_with: b.waiting,
      spent_count_without: a.spent,
      spent_count_with: b.spent,
    }
  })
}

function swimlanes(run: SimRun, lane: string | null = null): AccountSwimlane[] {
  return run.accts.map((a, ai) => {
    const segments: SwimlaneSegment[] = []
    run.hours.forEach((h) => {
      const l = h.lanes[ai]!
      const last = segments[segments.length - 1]
      const endT = new Date(h.t + H).toISOString()
      if (last && last.state === l.state) {
        last.end_t = endT
        last.end_usable_pct = r1(l.usable)
        last.week_left_pct = r1(l.week)
      } else segments.push({ start_t: new Date(h.t).toISOString(), end_t: endT, state: l.state, start_usable_pct: r1(l.usable), end_usable_pct: r1(l.usable), week_left_pct: r1(l.week) })
    })
    return {
      account_id: a.cap.account_id,
      account_label: a.cap.label,
      provider: a.cap.provider,
      tier_weight: a.cap.tier_weight,
      calibrated: a.cap.calibrated,
      segments,
      events: run.events.filter((e) => e.account === a.cap.account_id).map(({ account: _a, before: _b, after: _c, ...e }) => e),
      ...(lane ? { group: lane } : {}),
    }
  })
}

/** Runway of each provider (each Antigravity lane) over the planning horizon, from the same simulation the chart draws. */
function runway(): Runway[] {
  const caps = demoCaps()
  return PROVIDERS.filter((p) => state.accounts.some((a) => a.provider === p)).flatMap((p) => lanesOf(p, caps).map((l) => {
    const lane = l.group ?? null
    const horizon = HORIZON_DAYS * 24
    const wo = simulate(p, horizon, false, caps, {}, lane)
    const wi = simulate(p, horizon, true, caps, {}, lane)
    const dry = (run: SimRun) => run.hours.find((h) => h.unmet > 0.01)?.t ?? null
    const d0 = dry(wo)
    const d1 = dry(wi)
    const days = (t: number | null) => (t === null ? HORIZON_DAYS : r1(Math.max(0, t - NOW) / (24 * H)))
    const spill = (run: SimRun) => run.hours.reduce((x, h) => x + h.unmet, 0)
    const hasDemand = wo.hours.some((h) => h.demand > 0)
    const gained = d0 === null ? 0 : Math.max(0, ((d1 ?? NOW + horizon * H) - d0) / H)
    return {
      provider: p,
      days_runway: days(d0),
      runs_dry_at: d0 === null ? null : new Date(d0).toISOString(),
      days_runway_with_resets: days(d1),
      runs_dry_at_with_resets: d1 === null ? null : new Date(d1).toISOString(),
      hours_gained: Math.round(gained),
      api_usd_saved: Math.round(Math.max(0, spill(wo) - spill(wi))),
      reason: !hasDemand ? "No recent usage" : d0 === null ? "Covers the whole forecast" : "Runs dry before the next natural refill",
      has_demand: hasDemand,
      horizon_days: HORIZON_DAYS,
      ...(lane ? { group: lane } : {}),
      // Estimated Team seats serve in the Gemini lane.
      ...(estimatesScenario && p === "antigravity" && lane !== "claude_gpt" ? { estimated: true } : {}),
    }
  }))
}

/** Model groups with their own limits: Claude's scoped weeklies and Antigravity's families. */
function modelGroups(caps: AccountCapacity[], provider?: Provider | null): ModelGroupCapacity[] {
  const out: ModelGroupCapacity[] = []
  for (const p of PROVIDERS) {
    if (provider && p !== provider) continue
    const mine = caps.filter((c) => c.provider === p && c.enabled)
    const names = [...new Set(mine.flatMap((c) => [...c.scoped_caps.map((x) => x.scope), ...quotaFamilies(c).map((f) => f.family)]))]
    for (const g of names) {
      const members = mine.filter((c) => c.scoped_caps.some((x) => x.scope === g) || quotaFamilies(c).some((f) => f.family === g))
      const total = members.reduce((x, c) => x + c.tier_weight, 0)
      const share = (c: AccountCapacity) => {
        const sc = c.scoped_caps.find((x) => x.scope === g)
        const f = c.families.find((x) => x.family === g)
        const week = sc ? sc.left_pct : (f?.week_left_pct ?? 0)
        const usable = c.state === "ready" && !isExcluded(c) ? (sc ? (sc.eligible ? Math.min(c.usable_now_pct, sc.left_pct) : 0) : f && f.eligible ? f.usable_now_pct : 0) : 0
        const resets = sc ? sc.resets_at : (f?.week_resets_at ?? null)
        return { week: c.state === "needs_signin" ? 0 : week, usable, resets }
      }
      const rows = members.map((c) => ({ c, ...share(c) }))
      out.push({
        provider: p,
        group: g,
        accounts: members.length,
        ready_accounts: rows.filter((r) => r.usable > 0).length,
        exhausted_accounts: rows.filter((r) => r.week <= 0).length,
        usable_now_pct: total > 0 ? r1(rows.reduce((x, r) => x + r.c.tier_weight * r.usable, 0) / total) : 0,
        week_left_pct: total > 0 ? r1(rows.reduce((x, r) => x + r.c.tier_weight * r.week, 0) / total) : 0,
        next_reset_at: rows.map((r) => r.resets).filter((x): x is string => !!x).sort()[0] ?? null,
        ...(members.some((c) => c.families.some((f) => f.family === g && f.estimated)) ? { estimated: true } : {}),
      })
    }
  }
  return out
}

function inGroup(c: AccountCapacity | undefined, group: string | null): boolean {
  if (!group) return true
  return !!c && (c.scoped_caps.some((x) => x.scope === group) || quotaFamilies(c).some((f) => f.family === group))
}

/** Runway and paid-API figures of two runs, worded like the router's what-if delta. */
function deltaOf(before: SimRun[], after: SimRun[], api: boolean[]): Omit<WhatIfDelta, "summary"> & { summary: string } {
  const first = (runs: SimRun[]) => {
    const hs = runs.map((r) => r.hours.findIndex((h) => h.unmet > 0.01)).filter((i) => i >= 0)
    return hs.length ? Math.min(...hs) : null
  }
  const dry = (runs: SimRun[]) => {
    const n = Math.max(0, ...runs.map((r) => r.hours.length))
    let c = 0
    for (let i = 0; i < n; i++) if (runs.some((r) => (r.hours[i]?.unmet ?? 0) > 0.01)) c++
    return c
  }
  const paid = (runs: SimRun[]) => runs.reduce((x, r, i) => x + (api[i] ? r.hours.reduce((y, h) => y + h.unmet, 0) : 0), 0)
  const hasApi = api.some(Boolean)
  const gained = dry(before) - dry(after)
  const pb = hasApi ? r2(paid(before)) : 0
  const pa = hasApi ? r2(paid(after)) : 0
  const pd = hasApi ? r2(pa - pb) : 0
  const spanOf = (h: number) => {
    const n = Math.round(Math.abs(h))
    const d = Math.floor(n / 24)
    const r = n % 24
    return d === 0 ? `${r}h` : r === 0 ? `${d}d` : `${d}d ${r}h`
  }
  const g = Math.round(gained)
  const parts = [g >= 1 ? `+${spanOf(g)} runway` : g <= -1 ? `\u2212${spanOf(g)} runway` : "Same runway"]
  if (hasApi) {
    const d = Math.round(pd)
    parts.push(d <= -1 ? `\u2212$${-d} paid API` : d >= 1 ? `+$${d} paid API` : "same paid API")
  }
  return {
    runway_before_hours: first(before),
    runway_after_hours: first(after),
    hours_gained: gained,
    paid_api_before_usd: pb,
    paid_api_after_usd: pa,
    paid_api_delta_usd: pd,
    summary: parts.join(" \u00b7 "),
  }
}

function detailedForecast(horizon: number, provider: Provider | null, group: string | null, w: SimOpts | null = null): DetailedForecast {
  const caps = demoCaps()
  // An Antigravity lane asked for by name (`antigravity:gemini`, or the provider with the lane as its group) is
  // simulated on that lane's accounts alone, read on its families; it narrows nothing by family.
  const laneReq = provider === "antigravity" && (group === "gemini" || group === "claude_gpt") ? group : null
  const famGroup = laneReq ? null : group
  // Like the router: a group narrows the simulated pool to the accounts reporting it. Without a provider only
  // providers with such an account are charted; a provider asked for by name is charted even with none (0%).
  const inPool = caps.filter((c) => inGroup(c, famGroup))
  // Like the router, an Antigravity pool of only unmetered (Workspace) accounts is still forecast: its demand is real.
  const unmetered = (c: AccountCapacity) => c.provider === "antigravity" && c.enabled && !c.quota_known && !!c.updated_at && c.state !== "needs_signin"
  const providers = PROVIDERS.filter((p) => (!provider || p === provider) && caps.some((c) => c.provider === p && (c.quota_known || unmetered(c))) && (!famGroup || !!provider || inPool.some((c) => c.provider === p && c.enabled)))
  // What is simulated: each provider, Antigravity as its lanes on an unfiltered request.
  const units = providers.flatMap((p): Array<{ p: Provider; lane: string | null }> =>
    laneReq ? [{ p, lane: laneReq }] : !provider && !group && p === "antigravity" ? lanesOf(p, caps).map((l) => ({ p, lane: l.group ?? null })) : [{ p, lane: null }],
  )
  const series: DetailedForecast["series"] = {}
  const laneSeries: Record<string, HourPoint[]> = {}
  const lanes: AccountSwimlane[] = []
  const unlocks: ForecastUnlock[] = []
  const waste: WasteRisk[] = []
  let first0: number | null = null
  let first1: number | null = null
  let spill0 = 0
  let spill1 = 0
  const wiBefore: SimRun[] = []
  const wiAfter: SimRun[] = []
  const wiApi: boolean[] = []
  const byId = new Map(caps.map((c) => [c.account_id, c]))
  for (const { p, lane } of units) {
    // A what-if: one pass with no planned resets. With a previewed reset, against the same what-if without it;
    // without one, against the live forecast, and both chart lines are the what-if.
    const base = w ? simulate(p, horizon, false, inPool, { ...w, preview: null }, lane) : null
    const wo = w ? base! : simulate(p, horizon, false, inPool, {}, lane)
    const wi = w ? (w.preview ? simulate(p, horizon, false, inPool, w, lane) : base!) : simulate(p, horizon, true, inPool, {}, lane)
    if (w) {
      wiBefore.push(w.preview ? base! : simulate(p, horizon, false, inPool, {}, lane))
      wiAfter.push(wi)
      wiApi.push(apiFallback(p))
    }
    const points = hourPoints(p, wo, wi)
    if (lane && !laneReq) laneSeries[providerKey({ provider: p, group: lane })] = points
    else series[p] = points
    const total = wi.accts.reduce((x, a) => x + a.cap.tier_weight, 0)
    lanes.push(...swimlanes(wi, lane).filter((l) => inGroup(byId.get(l.account_id), famGroup)))
    for (const e of wi.events) {
      const c = byId.get(e.account)
      if (!c || !inGroup(c, famGroup)) continue
      if ((e.kind === "reset_5h" || e.kind === "reset_7d" || e.kind === "grant_redeem") && e.adds_pct > 0) {
        unlocks.push({
          at: e.at,
          provider: p,
          account_id: c.account_id,
          account_label: c.label,
          kind: e.kind,
          group: lane,
          adds_account_pct: r1(e.adds_pct),
          adds_pool_pct: total > 0 ? r1((e.adds_pct * c.tier_weight) / total) : 0,
          wasted_pct: r1(e.wasted_pct),
          wasted_usd: r2(e.wasted_usd),
          calibrated: c.calibrated,
        })
      }
      if (e.kind === "reset_7d" && e.wasted_pct >= 1) {
        waste.push({ account_id: c.account_id, account_label: c.label, provider: p, group: lane, resets_at: e.at, predicted_unused_pct: r1(e.wasted_pct), predicted_unused_usd: r2(e.wasted_usd), calibrated: c.calibrated })
      }
    }
  }
  for (const p of providers) {
    // The blended provider line stays beside its lanes, for older portals.
    if (!series[p]) {
      const bo = w ? simulate(p, horizon, false, inPool, { ...w, preview: null }) : simulate(p, horizon, false, inPool)
      const bi = w ? (w.preview ? simulate(p, horizon, false, inPool, w) : bo) : simulate(p, horizon, true, inPool)
      series[p] = hourPoints(p, bo, bi)
    }
    // Paid API spill counts provider-wide, as the router does.
    const sw = simulate(p, horizon, false, caps, w ? { ...w, preview: null } : {})
    const sb = w ? simulate(p, horizon, false, caps, w) : simulate(p, horizon, true, caps)
    const f0 = sw.hours.find((h) => h.unmet > 0.01)?.t ?? null
    const f1 = sb.hours.find((h) => h.unmet > 0.01)?.t ?? null
    if (f0 !== null && (first0 === null || f0 < first0)) first0 = f0
    if (f1 !== null && (first1 === null || f1 < first1)) first1 = f1
    spill0 += sw.hours.reduce((x, h) => x + h.unmet, 0)
    spill1 += sb.hours.reduce((x, h) => x + h.unmet, 0)
  }
  unlocks.sort((x, y) => Date.parse(x.at) - Date.parse(y.at))
  waste.sort((x, y) => Date.parse(x.resets_at) - Date.parse(y.resets_at))
  const iso = (t: number | null) => (t === null ? null : new Date(t).toISOString())
  return {
    generated_at: at(0),
    horizon_hours: horizon,
    provider,
    group,
    runway: runway().filter((r) => !provider || (r.provider === provider && (!laneReq || r.group === laneReq))),
    value: VALUE,
    series,
    ...(Object.keys(laneSeries).length > 0 ? { lane_series: laneSeries } : {}),
    swimlanes: estimatesScenario ? lanes.map((l) => (demoEstimatePools().some((p) => p.seats.includes(l.account_id)) ? { ...l, estimated: true } : l)) : lanes,
    ...(estimatesScenario ? { estimates_applied: true } : {}),
    unlocks,
    waste_risks: waste,
    paid_api: {
      api_fallback_available: providers.some(apiFallback),
      first_spill_at_without: iso(first0),
      first_spill_at_with: iso(first1),
      total_spill_usd_without: r2(spill0),
      total_spill_usd_with: r2(spill1),
      saved_usd: r2(Math.max(0, spill0 - spill1)),
      providers: state.providers
        .filter((x) => x.enabled)
        .map((x) => ({
          id: x.id,
          name: x.name,
          daily_cap_usd: x.daily_cap_usd,
          monthly_cap_usd: x.monthly_cap_usd,
          spent_24h_usd: x.health?.spend_today_usd ?? 0,
          spent_30d_usd: x.health?.spend_month_usd ?? 0,
          spent_today_usd: x.health?.spend_today_usd ?? 0,
          spent_month_usd: x.health?.spend_month_usd ?? 0,
        })),
    },
    model_groups: modelGroups(caps, provider).filter((g) => (laneReq ? laneOfFamily(g.provider, g.group) === laneReq : !group || g.group === group)),
    calibration: [
      { tier_key: "claude_code:max_20x", kind: "seven_day", usd_per_window: 20 * USD_WEEK.claude_code, source: "measured", accounts: 4 },
      { tier_key: "codex:pro", kind: "seven_day", usd_per_window: USD_WEEK.codex, source: "measured", accounts: 2 },
      { tier_key: "antigravity:ultra", kind: "seven_day", usd_per_window: 10 * USD_WEEK.antigravity, source: "nominal", accounts: 0 },
      { tier_key: "muse:standard", kind: "seven_day", usd_per_window: USD_WEEK.muse, source: "nominal", accounts: 0 },
      { tier_key: "grok:SuperGrok", kind: "seven_day", usd_per_window: USD_WEEK.grok, source: "nominal", accounts: 0 },
    ],
    ...(w
      ? {
          what_if: {
            demand_multiplier: w.mult ?? 1,
            offline_accounts: [...(w.offline ?? [])].sort(),
            preview_grant_id: w.preview ?? null,
            delta: deltaOf(wiBefore, wiAfter, wiApi),
          },
        }
      : {}),
  }
}

/** `POST /api/resets/{id}/spend?dry_run=1`: the same grant used now, against not using it. Nothing changes. */
function resetPreview(id: string): ResetPreview {
  const acct = state.accounts.find((a) => a.grants.some((g) => g.id === id))
  if (!acct) throw notFound(`grant \`${id}\``)
  const g = acct.grants.find((x) => x.id === id)!
  const caps = demoCaps()
  const horizon = HORIZON_DAYS * 24
  const before = simulate(acct.provider, horizon, false, caps)
  const after = simulate(acct.provider, horizon, false, caps, { preview: id })
  const d = deltaOf([before], [after], [apiFallback(acct.provider)])
  const onHold = effectiveMode({ id }, acct.provider) === "hold"
  // Like the router: an account that is off or signed out says so before rest does.
  const off = !acct.enabled || acct.needs_signin
  const resting = !off && (acct.routing_priority ?? "normal") === "rest"
  const usd = USD_WEEK[acct.provider] * tierWeight(acct.plan_tier)
  const week = acct.buckets.find((b) => b.key === "seven_day")
  const recovered = r2(((week?.used_pct ?? 50) / 100) * usd)
  // Worded like the router: "Using it now: …" with the hold note and no closing stop; an inactive account's own
  // sentence ends with one.
  let summary = off
    ? "This account is turned off or needs sign-in: using this reset refills it, but nothing draws on it until it is active again"
    : resting
      ? "This account is set to rest: using this reset refills it, but nothing draws on it until it is back in rotation"
      : `Using it now: ${d.summary}`
  if (onHold) summary += ". It is on hold, so it will not be used until its policy changes"
  if (off || resting) summary += "."
  // A grant that can't be used now gets the router's own sentence, with no hold note.
  if (!g.usable_now)
    summary = g.requires_limit ? "This reset only works once the account reaches its limit, and it has not yet." : "This reset cannot be used right now (paused, expired, cooling down or used up)."
  return {
    dry_run: true,
    grant_id: id,
    account_id: acct.id,
    provider: acct.provider,
    label: g.label,
    redeemable_now: g.usable_now,
    on_hold: onHold,
    runway_before_hours: d.runway_before_hours,
    runway_after_hours: d.runway_after_hours,
    hours_gained: d.hours_gained,
    paid_api_before_usd: d.paid_api_before_usd,
    paid_api_after_usd: d.paid_api_after_usd,
    paid_api_delta_usd: d.paid_api_delta_usd,
    recovered_usd: recovered,
    weekly_giveback_usd: g.gives_back_weekly ? r2(usd * 0.1) : 0,
    forfeited_refill_usd: g.restarts_week ? r2(usd * 0.15) : 0,
    summary,
  }
}

const VALUE = { avoided_api_fallback_usd: 305, recovered_working_hours: 30, recovered_hours_value_usd: 0, forfeited_natural_refill_usd: 18, unused_grant_opportunity_cost: 0, net_value_usd: 287 }

// ---------------------------------------------------------------- derived views

// Same order as the router: Hold anywhere wins, then the global switch, then grant over provider.
function effectiveMode(g: { id: string }, provider: Provider): AccountGrant["effective_mode"] {
  const grant = state.perGrant[g.id] ?? "inherit"
  const prov = state.perProvider[provider] ?? "inherit"
  if (grant === "hold" || (grant === "inherit" && prov === "hold")) return "hold"
  if (!state.autoConsume) return "suggest_only"
  const m = grant !== "inherit" ? grant : prov
  return m === "suggest_only" ? "suggest_only" : m === "hold" ? "hold" : "auto"
}

function policyView(): ResetPolicy {
  return { auto_consume_enabled: state.autoConsume, per_provider: { ...state.perProvider }, per_grant: { ...state.perGrant } }
}

const PROVIDER_ID = /^[a-z0-9][a-z0-9_-]{0,63}$/

function accountsView(): Account[] {
  return state.accounts.map(grokConnection).map((a) => ({
    ...a,
    grants: a.grants.map((g) => ({ ...g, effective_mode: effectiveMode(g, a.provider) })),
  }))
}

/** Planning horizon of the demo plan, in days. */
const HORIZON_DAYS = 14

/** Headline runway parts, worded like the router's: soonest-dry first, then "14+ days", then no usage. */
function runwayParts(rw: Runway[]): string[] {
  const parts: string[] = []
  const idle: string[] = []
  for (const x of sortRunway(rw)) {
    const label = runwayLabel(x)
    if (label) parts.push(`${label} ${laneName(x.provider, x.group)}`)
    else idle.push(laneName(x.provider, x.group))
  }
  if (idle.length) parts.push(`No recent usage: ${idle.join(", ")}`)
  return parts
}

function recommendations(): Recommendation[] {
  return GRANTS.filter((g) => state.accounts.some((a) => a.id === g.accountId && a.grants.some((x) => x.id === g.grant.id))).map((g) => {
    const mode = effectiveMode(g.grant, g.provider)
    return {
      ...g.rec,
      action: mode === "hold" ? { type: "hold" } : g.rec.action,
      grant_id: g.grant.id,
      account_id: g.accountId,
      provider: g.provider,
      label: g.grant.label,
      effective_mode: mode,
      expires_at: g.grant.expires_at,
    }
  })
}

function summary() {
  const accounts = accountsView()
  const drained = drainedOf(accounts)
  // A seat of a drained domain is named by the domain's one alert, and an account needing a sign-in or a
  // verification by that alert: neither gets a health alert of its own.
  const flagged = new Set(healthFlags(accounts, drained).map((a) => a.id))
  const attention: Attention[] = accounts.flatMap((a) => {
    if (!a.enabled) return []
    const out: Attention[] = []
    if (a.needs_signin) out.push({ kind: "needs_signin" as const, account_id: a.id, provider: a.provider })
    if (a.validation_required) out.push({ kind: "validation_required" as const, account_id: a.id, provider: a.provider })
    const h = a.account_health
    const st = h?.state
    if (h && (st === "suspect" || st === "broken") && flagged.has(a.id))
      out.push({ kind: "account_health" as const, account_id: a.id, provider: a.provider, state: st, reason: h.reason, since: h.since, ...(h.domain ? { domain: h.domain } : {}) })
    return out
  })
  attention.push(...loginsEnding(accounts))
  for (const d of drained)
    attention.push({ kind: "tenant_drain", domain: d.domain, provider: d.provider, plan_tier: d.plan_tier, accounts: [...d.accounts], reason: "TENANT_DRAIN", since: d.since })
  const rw = runway()
  const parts = runwayParts(rw)
  parts.push(`${Math.round(cacheHit() * 100)}% cache hit`)
  const needs = attention.filter((a) => a.kind === "needs_signin").length
  if (needs) parts.push(`${needs} account${needs === 1 ? "" : "s"} need${needs === 1 ? "s" : ""} sign-in`)
  const caps = demoCaps()
  return {
    headline: parts.join(" · "),
    runway: rw,
    models: state.routes.map((m) => modelPool(m, caps)),
    cache_hit_rate_24h: cacheHit(),
    attention,
    auto_consume_enabled: state.autoConsume,
    planner_summary: "Two resets planned this week; one Fable grant on hold",
    usage_24h: usage24h(),
    account_health: healthSummary(accounts),
  }
}

/**
 * Truthful per-model pool, as the router's `model_capacity` reads it: ready members of its subscription tiers,
 * weighted by plan; skipped members count as 0. On a third-party model an Antigravity account whose plan excludes
 * those models (Workspace, or marked not included) is not a member at all. An Antigravity account with no quota known
 * is left out of the weight; on a Gemini model the polled, signed-in ones among them count as unmetered.
 */
function modelPool(m: ModelRoute, caps: AccountCapacity[]) {
  const lane = laneOfModel(m.model)
  const excluded = (c: AccountCapacity) =>
    c.provider === "antigravity" &&
    lane === "claude_gpt" &&
    (isWorkspacePlan(c.plan_tier) || c.families.some((f) => f.ineligible_reason === PLAN_NOT_INCLUDED && laneOfFamily("antigravity", f.family) === "claude_gpt"))
  const members = caps.filter((c) =>
    c.enabled &&
    !excluded(c) &&
    m.tiers.some((t) => t.target.kind === "subscription_pool" && t.target.provider === c.provider && (t.target.accounts.length === 0 || t.target.accounts.includes(c.account_id))),
  )
  const leftOut = (c: AccountCapacity) => c.provider === "antigravity" && !c.quota_known
  const metered = members.filter((c) => !leftOut(c))
  const total = metered.reduce((x, c) => x + c.tier_weight, 0)
  const ready = members.filter((c) => c.state === "ready" && !isExcluded(c))
  const next = preview(m.model, caps).next
  return {
    model: m.model,
    subscription_accounts_available: ready.length,
    pooled_remaining_pct: total > 0 ? Math.round((metered.filter((c) => c.state === "ready").reduce((x, c) => x + c.tier_weight * c.usable_now_pct, 0) / total) * 10) / 10 : 0,
    unmetered_accounts: lane === "gemini" ? members.filter((c) => leftOut(c) && !!c.updated_at && c.state !== "needs_signin").length : 0,
    quota_known: members.length === 0 || metered.length > 0,
    api_fallback_providers: m.tiers.filter((t) => t.target.kind === "api_provider_pool").reduce((x, t) => x + (t.target.kind === "api_provider_pool" ? t.target.providers.length : 0), 0),
    ready_accounts: ready.length,
    waiting_accounts: members.filter((c) => c.state === "waiting_5h" && !isResting(c) && !isExcluded(c)).length,
    next_account_id: next?.kind === "subscription" ? next.account_id : null,
    next_account_label: next?.kind === "subscription" ? next.label : null,
  }
}

function usage24h(hours = 24): Usage24h {
  const u = usage(hours)
  const all = Object.values(u.by_model)
  const sum = (f: (t: UsageTotals) => number) => all.reduce((x, t) => x + f(t), 0)
  const equiv = r2(sum((t) => t.api_equiv_usd))
  const paid = r2(sum((t) => t.actual_api_usd))
  return {
    requests: sum((t) => t.requests),
    input_tokens: sum((t) => t.input_tokens),
    output_tokens: sum((t) => t.output_tokens),
    reasoning_tokens: sum((t) => t.reasoning_tokens),
    cache_read_tokens: sum((t) => t.cache_read_tokens),
    cache_write_tokens: sum((t) => t.cache_write_tokens),
    api_equiv_usd: equiv,
    actual_api_usd: paid,
    saved_vs_api_usd: r2(Math.max(0, equiv - paid)),
    cache_hit_rate: u.overall.cache_hit_rate,
  }
}

/** The router's capacity snapshot, worked out from the demo accounts. */
function snapshot(): PoolCapacitySnapshot {
  const caps = demoCaps()
  const rw = runway()
  const groups = modelGroups(caps)
  // Antigravity as its two lanes, each pooled over its own accounts and read on its own families.
  const providers = PROVIDERS.filter((p) => caps.some((c) => c.provider === p)).flatMap((p) =>
    lanesOf(p, caps, rw).map((l) => ({
      ...deriveProviderCapacity(p, caps, runwayFor(rw, l), l.group),
      model_groups: groups.filter((g) => g.provider === p && (!l.group || laneOfFamily(p, g.group) === l.group)),
    })),
  )
  return { generated_at: at(0), providers, accounts: caps, ...(estimatesScenario ? { estimates: demoEstimatePools() } : {}) }
}

// ---------------------------------------------------------------- route preview

const SPEND_CAP_CODES = new Set(["DAILY_SPEND_CAP", "MONTHLY_SPEND_CAP"])

/** Mirrors the router's `plain_skip_reason`. */
function plainSkip(code: string): string {
  const upper = code.toUpperCase()
  const [head = "", ...rest] = upper.split(":")
  const tail = rest.join(":")
  switch (head) {
    case "DISABLED":
      return "Disabled"
    case "NEEDS_SIGNIN":
    case "VALIDATION_REQUIRED":
      return "Needs sign-in"
    case "LOCKED":
      return "Temporarily locked"
    case "BREAKER_OPEN":
      return "Circuit open"
    case "DAILY_SPEND_CAP":
    case "MONTHLY_SPEND_CAP":
      return "Spend cap reached"
    case "NO_KEYS":
      return "No API key"
    case "RESTING":
      return "Resting"
    case "BROKEN":
      return tail ? `Broken · ${healthReason(tail)}` : "Broken"
    case "MODEL_UNSUPPORTED":
    case "PLAN_NOT_INCLUDED":
      return "Model not on this plan"
    case "EXHAUSTED":
      if (tail.startsWith("FIVE_HOUR") || tail.startsWith("FAMILY_FIVE_HOUR")) return "5h window full"
      if (tail.startsWith("SEVEN_DAY") || tail.startsWith("FAMILY_SEVEN_DAY")) return "Weekly cap spent"
      if (tail.startsWith("SCOPED_WEEKLY")) return "Model weekly cap spent"
      return "Out of quota"
    default:
      return upper.startsWith("INELIGIBLE") ? "Not available right now" : "Unavailable"
  }
}

/**
 * Like the router (`pool.rs` `cap_resets_at`): a reached spend cap's skip waits for the later roll-over (next UTC
 * midnight, the 1st of next month) of the caps its recorded spend has reached; null for any other skip.
 */
export function capResetsAt(p: ApiProvider | undefined, code: string, now = Date.now()): string | null {
  const h = p?.health
  if (!p || !h || !SPEND_CAP_CODES.has(code)) return null
  const d = new Date(now)
  const day = p.daily_cap_usd != null && h.spend_today_usd >= p.daily_cap_usd ? Date.UTC(d.getUTCFullYear(), d.getUTCMonth(), d.getUTCDate() + 1) : null
  const month = p.monthly_cap_usd != null && h.spend_month_usd >= p.monthly_cap_usd ? Date.UTC(d.getUTCFullYear(), d.getUTCMonth() + 1, 1) : null
  const named = code === "DAILY_SPEND_CAP" ? day : month
  return named === null ? null : new Date(Math.max(day ?? 0, month ?? 0)).toISOString()
}

/**
 * Like the router (`RetryAt` in `route_preview`): when a subscription account skipped for spent quota or a lock serves
 * `model` again. Its spent 5h, weekly, spend-cap and own-family windows must be fresh (the latest reset; unknown if one
 * has none) and its lock run out. A window the plan doesn't serve never comes back. Scoped weekly windows are left out:
 * the demo never skips an account for one.
 */
export function accountRetryAt(a: Pick<Account, "buckets" | "lock"> | undefined, model: string, now: number, fallback: string | null): string | null {
  if (!a) return fallback
  const lane = laneOfModel(model)
  const windows = a.buckets.filter((b) => {
    const [kind = "", scope] = b.key.split(":")
    return kind.startsWith("family_") ? scope === lane : kind === "five_hour" || kind === "seven_day" || kind === "spend_cap"
  })
  if (windows.some((b) => b.eligible === false)) return null
  const lock = a.lock && Date.parse(a.lock.until) > now ? Date.parse(a.lock.until) : null
  const spent = windows.filter((b) => b.used_pct >= 100 && !(b.resets_at && Date.parse(b.resets_at) <= now))
  if (spent.length === 0) return lock !== null ? new Date(lock).toISOString() : fallback
  const resets = spent.map((b) => (b.resets_at ? Date.parse(b.resets_at) : null))
  if (resets.some((r) => r === null)) return null
  return new Date(Math.max(lock ?? 0, ...(resets as number[]))).toISOString()
}

function preview(model: string, caps: AccountCapacity[], session?: string): RoutePreview {
  const report = routeTest(model, session)
  const byId = new Map(caps.map((c) => [c.account_id, c]))
  const skipped: PreviewSkip[] = []
  const chain: string[] = []
  const skip = (key: string, code: string, resets: string | null) => {
    if (skipped.some((x) => x.target === key)) return
    const api = key.startsWith("api:")
    const id = key.slice(api ? 4 : 5)
    const prov = api ? state.providers.find((p) => p.id === id) : undefined
    const label = api ? (prov?.name ?? id) : (byId.get(id)?.label ?? id)
    // A $0 cap is always reached: the router reads that API's spend-cap or lock skip as Paused, with no reset time.
    const paused = !!prov && capSkip(prov, code).paused
    skipped.push({ target: key, kind: api ? "api" : "subscription", id, label, reason: code, plain_reason: paused ? "Paused" : plainSkip(code), resets_at: paused ? null : resets })
  }
  const retryAt = (c: AccountCapacity) => accountRetryAt(state.accounts.find((x) => x.id === c.account_id), report.model, NOW, c.unlock_at)
  for (const key of report.chain) {
    if (!key.startsWith("acct:")) {
      chain.push(key)
      continue
    }
    const c = byId.get(key.slice(5))
    if (c && isResting(c)) skip(key, "RESTING", null)
    else if (!c || c.state === "ready") chain.push(key)
    else if (c.state === "waiting_5h") skip(key, "EXHAUSTED:five_hour", retryAt(c))
    else if (c.state === "week_spent") skip(key, "EXHAUSTED:seven_day", retryAt(c))
    else if (c.state === "group_spent") skip(key, "EXHAUSTED:scoped_weekly", retryAt(c))
    else if (c.state === "locked") {
      const lock = state.accounts.find((x) => x.id === c.account_id)?.lock
      skip(key, lock?.kind === "hard" ? `LOCKED:Hard:${lock.reason}` : "LOCKED:Transient", retryAt(c))
    }
    else skip(key, c.state === "disabled" ? "DISABLED" : "NEEDS_SIGNIN", null)
  }
  // The planner's other skips (switched off, needs sign-in, resting, broken, not on the plan) wait on no clock.
  for (const [key, code] of report.skipped) skip(key, code, null)
  // Like the router, pool skips sit in each API tier under the bare id, not in `skipped`; a reached cap is dated.
  for (const t of report.api_tiers) for (const [id, code] of t.pool_skipped) skip(`api:${id}`, code, capResetsAt(state.providers.find((p) => p.id === id), code))
  const view = (key: string): PreviewTarget => {
    if (key.startsWith("api:")) {
      const id = key.slice(4)
      return { target: key, kind: "api", provider_id: id, label: state.providers.find((p) => p.id === id)?.name ?? id }
    }
    const c = byId.get(key.slice(5))
    return {
      target: key,
      kind: "subscription",
      account_id: key.slice(5),
      label: c?.label ?? key.slice(5),
      provider: c?.provider ?? null,
      state: c?.state ?? null,
      usable_now_pct: c?.usable_now_pct ?? null,
      week_left_pct: c?.week_left_pct ?? null,
      low: !!c?.low,
    }
  }
  return {
    model,
    resolved: report.model,
    session: session ?? null,
    ok: chain.length > 0,
    error: chain.length ? null : (report.error ?? "no capacity on any tier"),
    next: chain[0] ? view(chain[0]) : null,
    alternates: chain.slice(1, 4).map(view),
    fallback_count: Math.max(0, chain.length - 1),
    skipped,
  }
}

/** `next_up`: the three most requested models and who serves each next. */
function nextUp(caps: AccountCapacity[]): RoutePreview[] {
  return [...USAGE]
    .sort((a, b) => b.requests - a.requests)
    .filter((u) => state.routes.some((r) => r.model === u.model))
    .slice(0, 3)
    .map((u) => ({ ...preview(u.model, caps), requests_24h: u.requests }))
}

// ---------------------------------------------------------------- usage series

const SERIES_TOP = 8

function seriesKey(group: UsageGroup, model: string, target: string): string {
  if (group === "model") return model
  if (group === "provider") {
    if (target.startsWith("api:")) return target
    return state.accounts.find((a) => `acct:${a.id}` === target)?.provider ?? "unknown"
  }
  return target
}

function seriesLabel(group: UsageGroup, key: string): string {
  if (key === "other") return "Other"
  if (group === "model") return key
  if (key.startsWith("api:")) return state.providers.find((p) => p.id === key.slice(4))?.name ?? key.slice(4)
  if (key.startsWith("acct:")) return state.accounts.find((a) => a.id === key.slice(5))?.label || key.slice(5)
  return providerName[key as Provider] ?? key
}

function usageSeries(hours: number, group: UsageGroup): UsageSeries {
  const hourly = hours <= 168
  const step = hourly ? H : 24 * H
  const count = hourly ? hours : Math.ceil(hours / 24)
  const start = hourly
    ? floorHour(NOW) - (hours - 1) * H
    : (() => {
        const d = new Date(NOW)
        d.setUTCHours(0, 0, 0, 0)
        return d.getTime() - (count - 1) * 24 * H
      })()
  const scale = hours <= 24 ? 1 : hours <= 168 ? 6.4 : 26.5
  // Share of the window's demand that falls in each bucket.
  const weights = Array.from({ length: count }, (_, i) => (hourly ? shape(start + i * step) : 1 + 0.25 * Math.sin(i)))
  const wsum = weights.reduce((x, w) => x + w, 0)
  const totalsBy = new Map<string, SeriesMoney>()
  const cells: Array<Map<string, SeriesMoney>> = weights.map(() => new Map())
  for (const u of USAGE) {
    const apiReqs = Object.entries(u.targets).filter(([k]) => k.startsWith("api:")).reduce((x, [, r]) => x + r, 0)
    for (const [target, req] of Object.entries(u.targets)) {
      const share = (req / u.requests) * scale
      const key = seriesKey(group, u.model, target)
      const equiv = target.startsWith("api:") ? ((u.paid * req) / apiReqs) * scale : u.equiv * share
      const paid = target.startsWith("api:") ? equiv : 0
      const requests = Math.round(u.requests * share)
      weights.forEach((w, i) => {
        const cell = cells[i]!.get(key) ?? { requests: 0, api_equiv_usd: 0, actual_api_usd: 0 }
        cell.requests += Math.round((requests * w) / wsum)
        cell.api_equiv_usd += (equiv * w) / wsum
        cell.actual_api_usd += (paid * w) / wsum
        cells[i]!.set(key, cell)
      })
    }
  }
  for (const cell of cells) {
    for (const [k, v] of cell) {
      const t = totalsBy.get(k) ?? { requests: 0, api_equiv_usd: 0, actual_api_usd: 0 }
      t.requests += v.requests
      t.api_equiv_usd += v.api_equiv_usd
      t.actual_api_usd += v.actual_api_usd
      totalsBy.set(k, t)
    }
  }
  const ranked = [...totalsBy.entries()].sort((a, b) => b[1].api_equiv_usd - a[1].api_equiv_usd || b[1].requests - a[1].requests)
  const top = ranked.slice(0, SERIES_TOP).map(([k]) => k)
  const keys = ranked.length > SERIES_TOP ? [...top, "other"] : top
  const fold = (m: Map<string, SeriesMoney>): Record<string, SeriesMoney> => {
    const out: Record<string, SeriesMoney> = {}
    for (const k of keys) out[k] = { requests: 0, api_equiv_usd: 0, actual_api_usd: 0 }
    for (const [k, v] of m) {
      const o = out[top.includes(k) ? k : "other"]!
      o.requests += v.requests
      o.api_equiv_usd += v.api_equiv_usd
      o.actual_api_usd += v.actual_api_usd
    }
    for (const k of keys) {
      out[k]!.api_equiv_usd = r2(out[k]!.api_equiv_usd)
      out[k]!.actual_api_usd = r2(out[k]!.actual_api_usd)
    }
    return out
  }
  const hit = cacheHit()
  const points: UsageSeriesPoint[] = cells.map((m, i) => {
    const values = fold(m)
    const all = Object.values(values)
    const requests = all.reduce((x, v) => x + v.requests, 0)
    return {
      t: new Date(start + i * step).toISOString(),
      requests,
      api_equiv_usd: r2(all.reduce((x, v) => x + v.api_equiv_usd, 0)),
      actual_api_usd: r2(all.reduce((x, v) => x + v.actual_api_usd, 0)),
      cache_hit_rate: requests > 0 ? Math.max(0, Math.min(1, hit + 0.06 * Math.sin(i / 3))) : 0,
      values,
    }
  })
  const series_keys = keys.map((k) => {
    const v = k === "other" ? ranked.slice(SERIES_TOP).reduce((x, [, t]) => ({ requests: x.requests + t.requests, api_equiv_usd: x.api_equiv_usd + t.api_equiv_usd, actual_api_usd: x.actual_api_usd + t.actual_api_usd }), { requests: 0, api_equiv_usd: 0, actual_api_usd: 0 }) : totalsBy.get(k)!
    return { key: k, label: seriesLabel(group, k), requests: v.requests, api_equiv_usd: r2(v.api_equiv_usd), actual_api_usd: r2(v.actual_api_usd) }
  })
  const equiv = r2(points.reduce((x, p) => x + p.api_equiv_usd, 0))
  const paid = r2(points.reduce((x, p) => x + p.actual_api_usd, 0))
  const tokens = usage24h(hours)
  return {
    hours,
    bucket_kind: hourly ? "hour" : "day",
    group,
    start_at: new Date(start).toISOString(),
    end_at: new Date(start + count * step).toISOString(),
    totals: { ...tokens, requests: points.reduce((x, p) => x + p.requests, 0), api_equiv_usd: equiv, actual_api_usd: paid, saved_vs_api_usd: r2(Math.max(0, equiv - paid)) },
    series_keys,
    points,
  }
}

function totals(seed: ModelUsageSeed, share = 1): UsageTotals {
  const D = seed.tokensM * 1e6 * share
  const read = D * seed.hit
  const write = D * 0.02
  return {
    requests: Math.round(seed.requests * share),
    input_tokens: Math.round(D - read - write),
    output_tokens: Math.round(D * 0.06),
    reasoning_tokens: Math.round(D * 0.03),
    cache_read_tokens: Math.round(read),
    cache_write_tokens: Math.round(write),
    cache_hit_rate: seed.hit,
    api_equiv_usd: +(seed.equiv * share).toFixed(2),
    actual_api_usd: 0,
  }
}

function cacheHit(): number {
  const D = USAGE.reduce((a, u) => a + u.tokensM, 0)
  return USAGE.reduce((a, u) => a + u.tokensM * u.hit, 0) / D
}

function usage(hours: number) {
  const scale = hours <= 24 ? 1 : hours <= 168 ? 6.4 : 26.5
  const by_model: Record<string, UsageTotals> = {}
  const by_target: Record<string, UsageTotals> = {}
  for (const u of USAGE) {
    const t = totals(u, scale)
    t.actual_api_usd = +(u.paid * scale).toFixed(2)
    by_model[u.model] = t
    for (const [target, req] of Object.entries(u.targets)) {
      const share = (req / u.requests) * scale
      const tt = totals(u, share)
      if (target.startsWith("api:")) {
        const apiReqs = Object.entries(u.targets).filter(([k]) => k.startsWith("api:"))
        const apiTotal = apiReqs.reduce((a, [, r]) => a + r, 0)
        tt.actual_api_usd = +((u.paid * req) / apiTotal * scale).toFixed(2)
        tt.api_equiv_usd = tt.actual_api_usd
      }
      const prev = by_target[target]
      if (!prev) by_target[target] = tt
      else {
        const total = prev.requests + tt.requests
        by_target[target] = {
          requests: total,
          input_tokens: prev.input_tokens + tt.input_tokens,
          output_tokens: prev.output_tokens + tt.output_tokens,
          reasoning_tokens: prev.reasoning_tokens + tt.reasoning_tokens,
          cache_read_tokens: prev.cache_read_tokens + tt.cache_read_tokens,
          cache_write_tokens: prev.cache_write_tokens + tt.cache_write_tokens,
          cache_hit_rate: (prev.cache_read_tokens + tt.cache_read_tokens) / (prev.input_tokens + tt.input_tokens + prev.cache_read_tokens + tt.cache_read_tokens + prev.cache_write_tokens + tt.cache_write_tokens),
          api_equiv_usd: +(prev.api_equiv_usd + tt.api_equiv_usd).toFixed(2),
          actual_api_usd: +(prev.actual_api_usd + tt.actual_api_usd).toFixed(2),
        }
      }
    }
  }
  const subscription_value_usd = +Object.entries(by_target).filter(([k]) => k.startsWith("acct:")).reduce((a, [, t]) => a + t.api_equiv_usd, 0).toFixed(2)
  const paid = +Object.values(by_model).reduce((a, t) => a + t.actual_api_usd, 0).toFixed(2)
  return {
    window_hours: hours,
    overall: { requests: Object.values(by_model).reduce((a, t) => a + t.requests, 0), cache_hit_rate: cacheHit(), subscription_value_usd, paid_api_usd: paid },
    by_model,
    by_target,
  }
}

const ERRORS: ErrorEvent[] = [
  { ts: at(-0.3), provenance: "upstream", model: "gpt-6-astra", target: "api:azure-openai", status: 500, kind: "server_error", message: "Upstream returned 500 Internal Server Error" },
  { ts: at(-0.35), provenance: "upstream", model: "gpt-6-astra", target: "api:azure-openai", status: 500, kind: "server_error", message: "Upstream returned 500 Internal Server Error" },
  { ts: at(-1.2), provenance: "upstream", model: "claude-opus-5-5", target: "acct:cc-max-2", status: 429, kind: "rate_limit", message: "5-hour limit reached; failed over to Claude Max #3" },
  { ts: at(-2.6), provenance: "upstream", model: "claude-opus-5-5", target: "api:anthropic-api", status: 529, kind: "overloaded", message: "Overloaded; retried after 2s" },
  { ts: at(-4.4), provenance: "local", model: "gemini-4-neon", target: null, status: 503, kind: "session_limit", message: "Every account is at its session limit" },
  { ts: at(-5.1), provenance: "local", model: "gemini-4-neon", target: "acct:ag-ultra-2", status: null, kind: "validation_required", message: "Account needs verification; skipped" },
  { ts: at(-9.8), provenance: "local", model: "claude-sonnet-5-5", target: null, status: 400, kind: "invalid_request", message: "Unknown model alias `sonet`" },
]

// ---------------------------------------------------------------- model catalog

/** Case-sensitive glob with `*` only, like the router's wildcard and discovery patterns. */
function glob(pattern: string, name: string): boolean {
  const re = pattern.split("*").map((part) => part.replace(/[.+?^${}()|[\]\\]/g, "\\$&")).join(".*")
  return new RegExp(`^${re}$`).test(name)
}

function acceptsModel(d: ApiProviderDiscovery | undefined, model: string): boolean {
  if (!d?.enabled) return false
  const inc = d.include ?? []
  const exc = d.exclude ?? []
  return (inc.length === 0 || inc.some((g) => glob(g, model))) && !exc.some((g) => glob(g, model))
}

function explicitRoute(name: string): ModelRoute | undefined {
  return state.routes.find((r) => r.model === name) ?? state.routes.find((r) => r.aliases.includes(name))
}

/** Discovered models that route now: not shadowed by an explicit route, API rows filtered live by their provider's settings. */
function liveDiscovered(): DiscoveredSeed[] {
  if (!state.catalog.enabled) return []
  return state.discovered.filter((d) => {
    if (explicitRoute(d.route.model) || state.removed.has(d.route.model)) return false
    if (d.source_kind === "subscription") return true
    return d.sources.some((id) => {
      const p = state.providers.find((x) => x.id === id)
      return !!p && p.enabled && acceptsModel(p.discovery, d.route.model)
    })
  })
}

function activeWildcards(): ActiveWildcard[] {
  if (!state.catalog.enabled) return []
  const out: ActiveWildcard[] = state.customWildcards.map((w) => ({ pattern: w.pattern, builtin: false, image_generation: w.image_generation }))
  if (state.catalog.wildcard_enabled) {
    for (const b of BUILTIN_WILDCARDS) {
      if (state.accounts.some((a) => a.provider === b.provider && a.enabled)) out.push({ pattern: b.pattern, builtin: true, provider: b.provider, image_generation: false })
    }
  }
  return out
}

function catalogStatus(): CatalogStatus {
  return { ...state.catalog, discovered_count: state.discovered.filter((d) => !state.removed.has(d.route.model)).length }
}

const WILDCARD_NAME = /^[A-Za-z0-9._:@+-]+$/

/** Explicit (name, then alias) > discovered > wildcard, as the router resolves a name. */
function resolveRoute(name: string): { route: ModelRoute; source: RouteSource } | null {
  const e = explicitRoute(name)
  if (e) return { route: e, source: { kind: "explicit" } }
  const d = liveDiscovered().find((x) => x.route.model === name)
  if (d) return { route: d.route, source: { kind: "discovered", source_kind: d.source_kind, sources: d.sources } }
  if (state.removed.has(name) || !WILDCARD_NAME.test(name) || name.includes("..")) return null
  const w = activeWildcards().find((x) => glob(x.pattern, name))
  if (!w) return null
  const tiers = w.builtin
    ? [{ name: null, strategy: "optimal_default" as const, target: sub(w.provider!) }]
    : structuredClone(state.customWildcards.find((c) => c.pattern === w.pattern)!.tiers)
  return { route: { model: name, aliases: [], image_generation: w.image_generation, efforts: [], default_effort: null, tiers }, source: { kind: "wildcard", pattern: w.pattern, builtin: w.builtin } }
}

/** The APIs and subscription providers a route's tiers use, each once. */
function usedBy(r: ModelRoute): Pick<ModelListEntry, "api_providers" | "subscriptions"> {
  const targets = r.tiers.map((t) => t.target)
  return {
    api_providers: [...new Set(targets.flatMap((t) => (t.kind === "api_provider_pool" ? t.providers : [])))],
    subscriptions: [...new Set(targets.flatMap((t) => (t.kind === "subscription_pool" ? [t.provider] : [])))],
  }
}

function modelsList(): ModelListEntry[] {
  const entry = (r: ModelRoute, source: "explicit" | "discovered"): ModelListEntry => {
    const t = routeTest(r.model)
    return { model: r.model, aliases: r.aliases, image_generation: r.image_generation, tiers: r.tiers.length, source, health: { available: t.ok, targets: t.chain.length, first: t.chain[0] ?? null }, ...usedBy(r) }
  }
  return [
    ...state.routes.map((r) => entry(r, "explicit")),
    ...liveDiscovered().map((d) => ({ ...entry(d.route, "discovered"), discovered_from: { kind: d.source_kind, sources: d.sources } })),
  ]
}

function refreshCatalog(b: Record<string, unknown>): CatalogRefreshSummary {
  const kind = b.source_kind as DiscoveredSourceKind | undefined
  const id = b.source_id as string | undefined
  if (kind !== undefined && kind !== "subscription" && kind !== "api_provider") {
    throw invalid(`argument \`source_kind\`: expected \`subscription\` or \`api_provider\`, got \`${String(kind)}\``)
  }
  if (id !== undefined) {
    const acct = kind !== "api_provider" ? state.accounts.find((a) => a.id === id) : undefined
    const prov = kind !== "subscription" ? state.providers.find((p) => p.id === id) : undefined
    if (!acct && !prov) throw new ApiError(404, "not_found", `unknown model source \`${id}\``)
    if (!acct && prov && !prov.discovery?.enabled) throw invalid(`api provider \`${id}\` does not have discovery enabled`)
  }
  const summary: CatalogRefreshSummary = { enabled: state.catalog.enabled, refreshed_sources: [], discovered_models: 0, pruned: 0, last_refresh_at: state.catalog.last_refresh_at, errors: [] }
  if (!state.catalog.enabled) return summary
  const wants = (k: DiscoveredSourceKind, sid: string) => (!kind || kind === k) && (!id || id === sid)
  const passive: NonNullable<CatalogRefreshSummary["passive_sources"]> = []
  for (const a of state.accounts.filter((x) => x.enabled && wants("subscription", x.id))) {
    const listed = LISTED[a.provider]
    if (listed === undefined) passive.push({ source_kind: "subscription", source_id: a.id, provider: a.provider })
    else summary.refreshed_sources.push({ source_kind: "subscription", source_id: a.id, models: listed })
  }
  for (const p of state.providers.filter((x) => x.enabled && x.discovery?.enabled && wants("api_provider", x.id))) {
    const models = state.discovered.filter((d) => d.source_kind === "api_provider" && d.sources.includes(p.id) && acceptsModel(p.discovery, d.route.model)).length
    summary.refreshed_sources.push({ source_kind: "api_provider", source_id: p.id, models })
  }
  summary.discovered_models = summary.refreshed_sources.reduce((n, r) => n + r.models, 0)
  state.catalog.last_refresh_at = new Date().toISOString()
  summary.last_refresh_at = state.catalog.last_refresh_at
  if (passive.length) summary.passive_sources = passive
  return summary
}

const EFFORT = /^[a-z0-9_-]{1,32}$/

// ---------------------------------------------------------------- model sources (Add models)

interface DemoSource {
  kind: DiscoveredSourceKind
  id: string
}

function sourceOf(kind: string, id: string): DemoSource {
  const known = kind === "api_provider" ? state.providers.some((p) => p.id === id) : kind === "subscription" && state.accounts.some((a) => a.enabled && a.provider === id)
  if (!known) throw notFound(`model source \`${kind}/${id}\``)
  return { kind: kind as DiscoveredSourceKind, id }
}

/** As the router decides it: routed plainly from this source, free, or some other route's. */
function sourceState(s: DemoSource, model: string): { state: SourceState; route?: ModelRoute; explicit?: boolean } {
  const api = s.kind === "api_provider" ? state.providers.find((p) => p.id === s.id) : undefined
  const uses = (r: ModelRoute) => r.tiers.some((t) => (t.target.kind === "api_provider_pool" ? !!api && t.target.providers.includes(s.id) : !api && t.target.provider === s.id))
  const upstream = (name: string) => api?.model_aliases[name] ?? name
  const e = explicitRoute(model)
  if (e) {
    const [tier, ...more] = e.tiers
    const plain =
      !!api && e.model === model && !!tier && more.length === 0 && !tier.name && tier.strategy === "strict_priority" && tier.target.kind === "api_provider_pool" && tier.target.providers.length === 1 && uses(e) && e.aliases.length === 0 && upstream(model) === model
    return { state: plain ? "added" : "elsewhere", route: e, explicit: true }
  }
  const d = liveDiscovered().find((x) => x.route.model === model)
  if (d) return { state: uses(d.route) && upstream(model) === model ? "added" : "elsewhere", route: d.route }
  const mapped = api && [...state.routes, ...liveDiscovered().map((x) => x.route)].find((r) => uses(r) && upstream(r.model) === model)
  return mapped ? { state: "elsewhere", route: mapped } : { state: "available" }
}

/** What the source says of a model, under what its own route sets. */
function sourceModel(s: DemoSource, model: string, listed: ProviderModel | undefined): SourceModel {
  const { state: now, route, explicit } = sourceState(s, model)
  const own = explicit && route?.model === model ? route : undefined
  const efforts = own?.efforts?.length ? own.efforts : listed?.efforts
  const default_effort = own?.default_effort ?? (own?.efforts?.length ? undefined : listed?.default_effort)
  const display_name = own?.display_name ?? listed?.display_name
  return {
    id: model,
    image_generation: own?.image_generation ?? listed?.image_generation ?? pm(model).image_generation,
    listed: !!listed,
    state: now,
    ...(display_name ? { display_name } : {}),
    ...(efforts?.length ? { efforts } : {}),
    ...(default_effort ? { default_effort } : {}),
    ...(own?.context_window ? { context_window: own.context_window } : {}),
    ...(own?.input_modalities ? { input_modalities: own.input_modalities } : {}),
    ...(route ? { route: route.model } : {}),
  }
}

/** The source's own list: its models, or why there are none. */
function sourceListing(s: DemoSource, refresh: boolean): { list: ModelSourceList["list"]; models: ProviderModel[]; fetched_at?: string; cached: boolean } {
  if (s.kind === "subscription") {
    const models = SUBSCRIPTION_MODELS[s.id as Provider].map(([id, name, efforts]) => pm(id, name, efforts ? { efforts } : {}))
    return { list: { status: "ok" }, models, fetched_at: state.catalog.last_refresh_at ?? undefined, cached: true }
  }
  try {
    const r = providerModels(s.id, refresh)
    return { list: { status: "ok" }, models: r.models, fetched_at: r.fetched_at, cached: r.cached }
  } catch (e) {
    const message = (e as Error).message.split(": ").pop()!
    return { list: message.endsWith("404") ? { status: "none" } : { status: "failed", message }, models: [], cached: false }
  }
}

function sourceModels(s: DemoSource, refresh: boolean): ModelSourceList {
  if (s.kind === "subscription" && refresh) throw invalid("a subscription's models are refreshed with POST /api/models/refresh")
  const { models, ...said } = sourceListing(s, refresh)
  const ids = new Set(models.map((m) => m.id))
  const routed = s.kind === "subscription" ? [] : [...state.routes, ...liveDiscovered().map((d) => d.route)].map((r) => r.model).filter((m) => !ids.has(m) && sourceState(s, m).state === "added")
  const all = [...models.map((m) => sourceModel(s, m.id, m)), ...routed.map((m) => sourceModel(s, m, undefined))]
  return { ...said, truncated: false, ...(said.list.status === "ok" ? { total: models.length } : {}), models: all.sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0)) }
}

function changeSource(s: DemoSource, verb: "add" | "remove", b: Record<string, unknown>): ModelSourceChange {
  const model = typeof b.model === "string" ? b.model : ""
  if (!model || model.trim() !== model || model.length > 256) throw invalid("`model` must be 1-256 characters with no control characters and no leading or trailing whitespace")
  const details = (b.details ?? null) as ModelDetails | null
  if (s.kind === "subscription" && details) throw invalid("`details` can only be set on a custom API's model")
  const listed = sourceListing(s, false).models.find((m) => m.id === model)
  if (verb === "add" && s.kind === "subscription" && !listed) throw invalid(`no enabled ${s.id} account lists \`${model}\``)
  const was = sourceState(s, model)
  if (was.state !== (verb === "add" ? "available" : "added")) {
    const why = was.state === "available" ? `\`${model}\` is not added` : was.state === "added" ? `\`${model}\` is already added` : `route \`${was.route!.model}\` already has \`${model}\``
    throw new ApiError(409, "conflict", why, { state: was.state, ...(was.route ? { route: was.route.model } : {}) })
  }
  const api = s.kind === "api_provider" ? state.providers.find((p) => p.id === s.id)! : undefined
  let gone: ModelDetails | undefined
  if (verb === "add") {
    state.removed.delete(model)
    if (api) delete api.model_aliases[model]
    if (api && (details || sourceState(s, model).state !== "added")) {
      const said: ModelDetails = details ?? { efforts: listed?.efforts, default_effort: listed?.default_effort ?? undefined, image_generation: listed?.image_generation ?? pm(model).image_generation }
      state.routes.push({
        model,
        aliases: [],
        image_generation: said.image_generation ?? false,
        efforts: said.efforts ?? [],
        default_effort: said.default_effort ?? null,
        ...(said.display_name ? { display_name: said.display_name } : {}),
        ...(said.context_window ? { context_window: said.context_window } : {}),
        ...(said.input_modalities ? { input_modalities: said.input_modalities } : {}),
        tiers: [{ name: null, strategy: "strict_priority", target: apis(s.id) }],
      })
    }
  } else {
    const i = state.routes.findIndex((r) => r.model === model)
    if (i >= 0) {
      const [r] = state.routes.splice(i, 1)
      if (api) delete api.model_aliases[model]
      gone = {
        ...(r!.display_name ? { display_name: r!.display_name } : {}),
        ...(r!.context_window ? { context_window: r!.context_window } : {}),
        ...(r!.input_modalities ? { input_modalities: r!.input_modalities } : {}),
        ...(r!.efforts?.length ? { efforts: r!.efforts } : {}),
        ...(r!.default_effort ? { default_effort: r!.default_effort } : {}),
        image_generation: r!.image_generation,
      }
    }
    state.removed.add(model)
  }
  return { model: sourceModel(s, model, listed), ...(gone ? { details: gone } : {}) }
}

type DirectorySeed = Omit<DirectoryModel, "state" | "route">

/** A small models.dev: ids as OpenRouter names them, which makes OpenRouter the one API they are exact for. */
const DIRECTORY: DirectorySeed[] = [
  { id: "acme/atlas-2", display_name: "Atlas 2", image_generation: false, context_window: 400_000, input_modalities: ["text", "image", "pdf"], efforts: ["low", "medium", "high"] },
  { id: "acme/atlas-2-mini", display_name: "Atlas 2 mini", image_generation: false, context_window: 128_000, input_modalities: ["text"] },
  { id: "acme/atlas-2-omni", display_name: "Atlas 2 Omni", image_generation: false, context_window: 1_050_000, input_modalities: ["text", "image", "pdf", "audio", "video"] },
  { id: "anthropic/claude-opus-5.6", display_name: "Claude Opus 5.6", image_generation: false, context_window: 1_000_000, input_modalities: ["text", "image", "pdf"], efforts: ["low", "medium", "high", "xhigh", "max"] },
  { id: "anthropic/claude-haiku-5.5", display_name: "Claude Haiku 5.5", image_generation: false, context_window: 200_000, input_modalities: ["text", "image", "pdf"] },
]

function modelDirectory(q: URLSearchParams): ModelDirectory {
  const provider = q.get("provider") ?? ""
  if (!state.providers.some((p) => p.id === provider)) throw notFound(`api provider \`${provider}\``)
  const text = q.get("q")?.trim()
  const id = q.get("id")?.trim()
  if (text === undefined ? !id : id !== undefined || text.length < 2 || text.length > 200) throw invalid(text === undefined ? "pass `q` or `id`" : "`q` must be 2-200 characters")
  const words = (text ?? "").toLowerCase().split(/\s+/)
  const found = DIRECTORY.filter((m) => (id ? m.id === id : words.every((w) => `${m.id} ${m.display_name}`.toLowerCase().includes(w))))
  const s: DemoSource = { kind: "api_provider", id: provider }
  return {
    status: "ok",
    exact: provider === "openrouter",
    fetched_at: at(-2),
    models: found.map((m) => {
      const now = sourceState(s, m.id)
      return { ...m, state: now.state, ...(now.route ? { route: now.route.model } : {}) }
    }),
  }
}

// ---------------------------------------------------------------- route test

function routeTest(model: string, session?: string): RouteTestReport {
  const resolved = resolveRoute(model)
  const route = resolved?.route
  const accounts = accountsView()
  if (!route) {
    return { model, session: session ?? null, ok: false, error: `model \`${model}\` not found`, source: null, affinity: null, chain: [], selected: null, plan: null, api_tiers: [], skipped: [] }
  }
  const chain: string[] = []
  const skipped: Array<[string, string]> = []
  const tiers = []
  const api_tiers = []
  for (const [i, t] of route.tiers.entries()) {
    if (t.target.kind === "subscription_pool") {
      const pool = t.target
      const members = accounts.filter((a) => a.provider === pool.provider && (pool.accounts.length === 0 || pool.accounts.includes(a.id)))
      const tierSkipped: Array<[string, string]> = []
      const cands = []
      for (const a of members) {
        if (!a.enabled) tierSkipped.push([`acct:${a.id}`, "DISABLED"])
        else if (a.needs_signin) tierSkipped.push([`acct:${a.id}`, "NEEDS_SIGNIN"])
        else if (a.validation_required) tierSkipped.push([`acct:${a.id}`, "VALIDATION_REQUIRED"])
        else if (priorityOf(a) === "rest") tierSkipped.push([`acct:${a.id}`, "RESTING"])
        // An account the router found broken takes no traffic while health is enforced.
        else if (a.account_health?.excluded) tierSkipped.push([`acct:${a.id}`, a.account_health?.reason ? `BROKEN:${a.account_health?.reason}` : "BROKEN"])
        // A Workspace plan has no third-party models: the router skips it for them.
        else if (a.provider === "antigravity" && isWorkspacePlan(a.plan_tier) && laneOfModel(route.model) === "claude_gpt") tierSkipped.push([`acct:${a.id}`, "PLAN_NOT_INCLUDED"])
        else {
          const weekly = a.buckets.find((b) => b.key === "seven_day" || b.key.startsWith("family_seven_day")) ?? a.buckets[0]
          cands.push({ a, rem: 100 - (weekly?.used_pct ?? 0), resetsAt: Date.parse(weekly?.resets_at ?? at(999)) })
        }
      }
      // Priority bands first, the tier's strategy within each band.
      cands.sort(
        (x, y) =>
          healthRank(x.a.account_health) - healthRank(y.a.account_health) ||
          BAND[priorityOf(x.a)] - BAND[priorityOf(y.a)] ||
          (t.strategy === "most_remaining" ? y.rem - x.rem : x.resetsAt - y.resetsAt),
      )
      chain.push(...cands.map((c) => `acct:${c.a.id}`))
      skipped.push(...tierSkipped)
      tiers.push({
        tier_index: i,
        strategy: t.strategy,
        provider: pool.provider,
        candidates: cands.map((c) => ({
          account_id: c.a.id,
          provider: c.a.provider,
          wait_ms: null,
          remaining_pct: c.rem,
          hint_weight: 1,
          reason: priorityOf(c.a) === "use_first" ? "eligible; use first" : priorityOf(c.a) === "save_for_last" ? "eligible; save for last" : "eligible",
        })),
        skipped: tierSkipped,
      })
    } else {
      const order: string[] = []
      const pool_skipped: Array<[string, string]> = []
      for (const id of t.target.providers) {
        const p = state.providers.find((x) => x.id === id)
        const upstream = p?.model_aliases[route.model] ?? route.model
        const open = p?.health?.model_breakers?.some((b) => b.model === upstream && (b.breaker === "open" || (b.breaker === "half_open" && b.probe_in_flight)))
        if (p?.health?.skip_reason) pool_skipped.push([id, p.health.skip_reason])
        else if (open) pool_skipped.push([id, "BREAKER_OPEN"])
        else order.push(id)
      }
      chain.push(...order.map((id) => `api:${id}`))
      api_tiers.push({ tier_index: i, strategy: t.strategy, order, pool_skipped })
      tiers.push({ tier_index: i, strategy: t.strategy, providers: t.target.providers, skipped: [] })
    }
  }
  return {
    model: route.model,
    session: session ?? null,
    ok: chain.length > 0,
    error: chain.length ? null : "no capacity on any tier",
    source: resolved.source,
    affinity: session ? { decision: "new_binding" } : { decision: "none" },
    chain,
    selected: chain[0] ?? null,
    plan: { tiers },
    api_tiers,
    skipped,
  }
}

// ---------------------------------------------------------------- router

const delay = (ms: number) => new Promise((r) => setTimeout(r, ms))
const rid = () => Math.random().toString(36).slice(2, 10)
/** Like a fresh router: Claude Code and Codex ship public clients; Antigravity needs a Google OAuth client. */
function signinProviders(): SigninProviderStatus[] {
  const oauth = (provider: Provider, missing: string[], vars: string[]): SigninProviderStatus => ({
    provider,
    kind: "oauth_url",
    ready: missing.length === 0,
    missing,
    env_vars: vars,
    config_section: `signin.${provider}`,
    hint: missing.length ? `Set ${missing.join(" and ")} (restart required) or add them to [signin.${provider}] in config.toml and reload.` : null,
  })
  const ag = ["PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_ID", "PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_SECRET"]
  return [
    oauth("claude_code", [], ["PILL_ROUTER_CLAUDE_CODE_OAUTH_CLIENT_ID"]),
    oauth("codex", [], ["PILL_ROUTER_CODEX_OAUTH_CLIENT_ID"]),
    oauth("antigravity", ag, ag),
    { provider: "muse", kind: "device_code", ready: true, missing: [], env_vars: [], config_section: null, hint: null },
    { provider: "grok", kind: "device_code", ready: true, missing: [], env_vars: [], config_section: null, hint: null },
  ]
}

const notFound = (what: string) => new ApiError(404, "not_found", `${what} not found`)
const invalid = (msg: string) => new ApiError(400, "invalid_request", msg)

export async function demoFetch<T>(method: string, rawPath: string, body?: unknown): Promise<T> {
  await delay(140)
  const url = new URL(rawPath, "http://demo.local")
  const path = url.pathname
  const b = (body ?? {}) as Record<string, unknown>
  const seg = path.split("/").filter(Boolean)
  // `?demo=health`: one test turn never reaches the router, another runs for a few seconds.
  if (method === "POST" && seg.length === 4 && seg[0] === "api" && seg[1] === "accounts" && seg[3] === "probe") countProbeCall(seg[2] ?? "")
  if (healthScenario && method === "POST" && seg.length === 4 && seg[0] === "api" && seg[1] === "accounts" && seg[3] === "probe") {
    if (seg[2] === HEALTH_QA.unreachable) throw networkError()
    if (seg[2] === HEALTH_QA.slow) return structuredClone(await slowProbe(HEALTH_QA.slow)) as T
  }
  // `?demo=grok`: saving the switch takes a moment, and for one account it never reaches the router.
  if (grokScenario && method === "PATCH" && seg[1] === "accounts" && typeof b.http_oauth_enabled === "boolean") {
    await delay(SLOW_SWITCH.ms)
    if (seg[2] === GROK_QA.unsaved) throw networkError()
  }
  const result = handle(method, path, seg, url.searchParams, b)
  return structuredClone(result) as T
}

/**
 * Demo QA aid: how many `POST /api/accounts/{id}/probe` requests the page sent, per account id, including ones the
 * demo refused or that never reached it. Readable in the browser as `window.__pillDemoProbeCalls`, so QA can check
 * the double-fire guard (one click, one request).
 */
export const PROBE_CALLS: Record<string, number> = {}

function countProbeCall(id: string): void {
  PROBE_CALLS[id] = (PROBE_CALLS[id] ?? 0) + 1
  ;(globalThis as { __pillDemoProbeCalls?: Record<string, number> }).__pillDemoProbeCalls = PROBE_CALLS
}

/** `?demo=health`: the slow test turn. `probing` while it runs (a second one answers 409), then it passes. */
async function slowProbe(id: string): Promise<ProbeResult> {
  const a = state.accounts.find((x) => x.id === id)
  if (!a) throw notFound(`account \`${id}\``)
  const h = a.account_health ?? newAccountHealth(a.provider)
  if (h.probing) throw new ApiError(409, "conflict", PROBE_RUNNING)
  a.account_health = { ...h, probing: true }
  try {
    await delay(SLOW_PROBE.ms)
  } finally {
    if (a.account_health) a.account_health = { ...a.account_health, probing: false }
  }
  return probeAccount(a)
}

function handle(method: string, path: string, seg: string[], q: URLSearchParams, b: Record<string, unknown>): unknown {
  if (path === "/api/auth/status") {
    return { portal_auth: state.auth.portal, authenticated: state.auth.portal === "none" || state.signedIn }
  }
  if (path === "/api/auth/login" && method === "POST") {
    const pw = String(b.password ?? "")
    if (pw.length < 4) throw new ApiError(401, "authentication_error", "wrong password")
    state.signedIn = true
    return { authenticated: true, expires_at: at(24 * 7) }
  }
  if (state.auth.portal === "password" && !state.signedIn) {
    throw new ApiError(401, "authentication_error", "sign in required")
  }
  if (path === "/api/auth/logout") {
    state.signedIn = false
    return { authenticated: false }
  }
  if (path === "/api/auth/logout-all" && method === "POST") {
    state.signedIn = false
    return { authenticated: false, all_sessions_ended: true }
  }
  if (path === "/api/overview") {
    const caps = demoCaps()
    return { capacity: snapshot(), next_up: nextUp(caps), summary: summary(), accounts: accountsView() }
  }
  if (path === "/api/route/preview") {
    const model = q.get("model") ?? ""
    if (!state.routes.some((r) => r.model === model || r.aliases.includes(model))) throw notFound(`model \`${model}\``)
    return preview(model, demoCaps(), q.get("session") ?? undefined)
  }
  if (path === "/api/usage/series") {
    const hours = Math.max(1, Math.min(720, Number(q.get("hours") ?? 168)))
    const group = (q.get("group") ?? "target") as UsageGroup
    if (!["target", "model", "provider"].includes(group)) throw invalid(`argument \`group\`: expected \`target\`, \`model\` or \`provider\`, got \`${group}\``)
    return usageSeries(hours, group)
  }
  if (path === "/api/accounts" && method === "GET") return { accounts: accountsView() }
  if (path === "/api/events" && method === "GET") return eventsPage(q)
  if (path === "/api/forecast") {
    const hh = q.get("horizon_hours")
    const horizon = hh ? Math.max(1, Math.min(720, Number(hh))) : Math.min(30, Math.max(1, Number(q.get("days") ?? 7))) * 24
    // `antigravity:gemini` names a lane: the same as the provider with the lane as its group.
    const [pv = "", lanePart] = (q.get("provider") ?? "").split(":")
    const provider = (pv as Provider) || null
    if (provider && !PROVIDERS.includes(provider)) throw invalid(`unknown provider \`${provider}\``)
    if (lanePart !== undefined && (provider !== "antigravity" || (lanePart !== "gemini" && lanePart !== "claude_gpt"))) throw invalid(`unknown provider \`${q.get("provider")}\``)
    const dm = q.get("demand_multiplier")
    const mult = dm == null || dm === "" ? 1 : Number(dm)
    if (!Number.isFinite(mult) || mult < 0.25 || mult > 4) throw invalid("`demand_multiplier` must be between 0.25 and 4")
    const offline = new Set((q.get("offline_accounts") ?? "").split(",").map((x) => x.trim()).filter(Boolean))
    for (const id of offline) if (!state.accounts.some((a) => a.id === id)) throw notFound(`account \`${id}\``)
    const pg = q.get("preview_grant_id") || null
    if (pg && !state.accounts.some((a) => a.grants.some((g) => g.id === pg))) throw notFound(`grant \`${pg}\``)
    const what = mult !== 1 || offline.size > 0 || pg !== null ? { mult, offline, preview: pg } : null
    return detailedForecast(horizon, provider, lanePart ?? (q.get("group") || null), what)
  }
  if (path === "/api/resets" && method === "GET") {
    return {
      auto_consume_enabled: state.autoConsume,
      plan: { generated_at: at(-0.05), horizon_hours: HORIZON_DAYS * 24, recommendations: recommendations(), runway: runway(), value: VALUE, summary: "" },
      recent_redemptions: state.redemptions,
      policy: policyView(),
    }
  }
  if (path === "/api/resets/policy") {
    const mode = b.mode as ConsumeMode | undefined
    if (typeof b.auto_consume_enabled !== "boolean" && mode === undefined) throw invalid("pass `auto_consume_enabled` and/or `mode`")
    if (mode !== undefined && b.provider === undefined && b.grant_id === undefined) throw invalid("`mode` needs `provider` or `grant_id`")
    if (b.provider !== undefined && b.grant_id !== undefined) throw invalid("set `provider` or `grant_id`, not both")
    if (typeof b.auto_consume_enabled === "boolean") state.autoConsume = b.auto_consume_enabled
    if (mode !== undefined && typeof b.provider === "string") {
      const p = b.provider as Provider
      if (mode === "inherit") delete state.perProvider[p]
      else state.perProvider[p] = mode
    }
    if (mode !== undefined && typeof b.grant_id === "string") {
      if (mode === "inherit") delete state.perGrant[b.grant_id]
      else state.perGrant[b.grant_id] = mode
    }
    return { policy: policyView() }
  }
  if (seg[1] === "resets" && seg[3] === "spend" && method === "POST") {
    const id = decodeURIComponent(seg[2]!)
    const dry = q.get("dry_run")
    if (dry === "1" || dry === "true") return resetPreview(id)
    const acct = state.accounts.find((a) => a.grants.some((g) => g.id === id))
    if (!acct) throw notFound(`grant \`${id}\``)
    if (effectiveMode({ id }, acct.provider) === "hold") throw invalid(`grant \`${id}\` is on hold; change its policy first`)
    const g = acct.grants.find((x) => x.id === id)!
    if (!g.usable_now) throw invalid(`grant \`${id}\` cannot be redeemed now (paused, expired, cooling down or used)`)
    acct.grants = acct.grants.filter((x) => x.id !== id)
    for (const bk of acct.buckets) if (g.clears.some((c) => bk.key.startsWith(c))) bk.used_pct = 0
    const rec: Redemption = { request_id: `rdm-${rid().slice(0, 4)}`, grant_id: id, account_id: acct.id, status: "redeemed", detail: "reset", attempts: 1, trigger: "manual", created_at: at(0), updated_at: at(0) }
    state.redemptions.unshift(rec)
    recordEvent({ kind: "reset_redeemed", severity: "info", provider: acct.provider, account_id: acct.id, summary: `Used a banked reset on ${acct.label}` })
    return { redemption: rec }
  }
  if (path === "/api/models" && method === "GET") {
    return { models: modelsList(), wildcards: activeWildcards(), catalog: catalogStatus() }
  }
  if (path === "/api/models/refresh") {
    if (method !== "POST") throw new ApiError(405, "unsupported", "method not allowed")
    return refreshCatalog(b)
  }
  if (seg[1] === "models" && seg[2]) {
    const name = decodeURIComponent(seg[2])
    if (method === "GET") {
      const r = resolveRoute(name)
      if (!r) throw notFound(`model \`${name}\``)
      return { ...r.route, source: r.source }
    }
    if (method === "PUT") {
      const tiers = b.tiers as ModelRoute["tiers"] | undefined
      if (!Array.isArray(tiers)) throw invalid("missing argument `tiers`")
      // Like the router: a left-out effort key keeps the explicit route's value (a promoted
      // discovered route has none yet); `null` or `[]` clears it.
      const existing = state.routes.find((m) => m.model === name)
      const effortsGiven = "efforts" in b
      const efforts = effortsGiven ? ((b.efforts as string[] | null) ?? []) : (existing?.efforts ?? [])
      // A kept default stays only while it still fits the efforts.
      const kept = existing?.default_effort ?? null
      const keptFits = kept !== null && (effortsGiven ? efforts.includes(kept) : efforts.length === 0 || efforts.includes(kept))
      const default_effort = "default_effort" in b ? ((b.default_effort as string | null) ?? null) : keptFits ? kept : null
      const bad = efforts.find((e) => !EFFORT.test(e))
      if (bad !== undefined) throw invalid(`effort \`${bad}\` must be 1-32 characters of a-z, 0-9, _ and -`)
      if (new Set(efforts).size !== efforts.length) throw invalid("efforts must not repeat")
      if (default_effort !== null && efforts.length > 0 && !efforts.includes(default_effort)) throw invalid(`default effort \`${default_effort}\` is not one of the efforts`)
      // Like the router: a Custom APIs tier names at least one API.
      if (tiers.some((t) => t.target.kind === "api_provider_pool" && t.target.providers.length === 0)) throw invalid(`model \`${name}\` has an empty api provider tier`)
      // Upstream models land in the same write: an unknown API fails it before anything changes.
      const ups = b.provider_upstream_models as Record<string, string | null> | null | undefined
      for (const id of Object.keys(ups ?? {})) {
        if (!state.providers.some((p) => p.id === id)) throw invalid(`\`provider_upstream_models\` names unknown api provider \`${id}\``)
      }
      // Left out keeps, `null` clears.
      const keep = <K extends "display_name" | "context_window" | "input_modalities">(k: K): Pick<ModelRoute, K> => {
        const v = k in b ? (b[k] as ModelRoute[K]) : existing?.[k]
        return (v == null ? {} : { [k]: v }) as Pick<ModelRoute, K>
      }
      const route: ModelRoute = { model: name, aliases: (b.aliases as string[]) ?? [], image_generation: !!b.image_generation, efforts, default_effort, ...keep("display_name"), ...keep("context_window"), ...keep("input_modalities"), tiers }
      state.removed.delete(name)
      const i = state.routes.findIndex((m) => m.model === name)
      if (i >= 0) state.routes[i] = route
      else state.routes.push(route)
      if (!ups) return route
      const applied: Record<string, string | null> = {}
      for (const [id, v] of Object.entries(ups)) {
        const p = state.providers.find((x) => x.id === id)!
        const up = (v ?? "").trim()
        if (!up || up === name) delete p.model_aliases[name]
        else p.model_aliases[name] = up
        applied[id] = p.model_aliases[name] ?? null
      }
      return { ...route, provider_upstream_models: applied }
    }
    if (method === "DELETE") {
      const i = state.routes.findIndex((m) => m.model === name)
      if (i < 0) throw notFound(`model \`${name}\``)
      state.routes.splice(i, 1)
      return { deleted: true, model: name }
    }
  }
  if (path === "/api/route/test") return routeTest(String(b.model ?? ""), b.session ? String(b.session) : undefined)
  if (path === "/api/accounts/signin/providers" && method === "GET") return { providers: signinProviders() }
  if (path === "/api/accounts/signin/start") {
    const provider = b.provider as Provider
    if (!provider) throw invalid("missing argument `provider`")
    const readiness = signinProviders().find((p) => p.provider === provider)
    if (readiness && !readiness.ready) throw invalid(`${provider} sign-in needs an OAuth client: set ${readiness.missing.join(" and ")} or [${readiness.config_section}]`)
    const accountId = typeof b.account_id === "string" ? b.account_id : undefined
    // As the router: a new Claude Code account starts on HTTP OAuth unless the caller says no.
    const httpChoice = typeof b.http_oauth_enabled === "boolean" ? b.http_oauth_enabled : undefined
    if (accountId && httpChoice !== undefined) throw invalid("http_oauth_enabled applies only to a new account")
    const http = httpChoice ?? provider === "claude_code"
    if (http && !httpOauthAllowed(provider)) throw new ApiError(422, "compliance_violation", `${provider} is ACP-only`)
    if (accountId) {
      const existing = state.accounts.find((a) => a.id === accountId)
      if (!existing) throw notFound(`account \`${accountId}\``)
      if (existing.provider !== provider) throw invalid(`account \`${accountId}\` is not a ${provider} account`)
    }
    const flow_id = `flow-${rid()}`
    state.flows.set(flow_id, { provider, label: String(b.label ?? ""), accountId, http })
    const device = provider === "codex" || provider === "muse" || provider === "grok"
    return {
      flow_id,
      provider,
      kind: device ? "device_code" : "oauth_url",
      auth_url: {
        claude_code: `https://claude.com/cai/oauth/authorize?code=true&client_id=pill-router&state=${flow_id}`,
        codex: "https://auth.openai.com/codex/device",
        antigravity: `https://accounts.google.com/o/oauth2/v2/auth?client_id=pill-router&state=${flow_id}`,
        muse: `${typeof window === "undefined" ? "http://127.0.0.1:8317" : window.location.origin}/demo/device`,
        grok: "https://accounts.x.ai/oauth2/device?user_code=WDJB-MJHT",
      }[provider],
      user_code: device ? "WDJB-MJHT" : null,
      expires_at: at(0.25),
      instructions: device ? "Open the link and enter the code." : "Sign in, then paste the page address you land on.",
    }
  }
  if (path === "/api/accounts/signin/complete") {
    const flow = state.flows.get(String(b.flow_id ?? ""))
    if (!flow) throw notFound("sign-in flow")
    if (!String(b.input ?? "").trim() && flow.provider !== "codex" && flow.provider !== "muse" && flow.provider !== "grok") throw invalid("Paste the address or code from the sign-in page")
    state.flows.delete(String(b.flow_id))
    if (flow.accountId) {
      // Re-authentication replaces the vault credential of the same account; no new account appears.
      const a = state.accounts.find((x) => x.id === flow.accountId)
      if (!a) throw notFound(`account \`${flow.accountId}\``)
      a.needs_signin = false
      a.validation_required = false
      a.last_error = null
      a.status = a.enabled ? "active" : "disabled"
      a.credential_expires_at = at(24 * 20)
      a.login_ends = demoLoginEnds({ provider: a.provider })
      a.last_checked_at = at(0)
      if (!a.buckets.length) a.buckets = a.provider === "muse" || a.provider === "grok" ? [bucket("seven_day", 0, 168)] : [bucket("five_hour", 0, 5), bucket("seven_day", 0, 168)]
      return { result: { account_id: a.id, provider: a.provider, status: a.status, plan_tier: a.plan_tier, probe_error: null }, account: a }
    }
    const label = flow.label || `${flow.provider} account`
    const id = `${flow.provider.replace("_code", "")}-${label.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "")}-${rid().slice(0, 3)}`
    const acct = seedAccount({ id, provider: flow.provider, label, plan: "pro", http: flow.http, buckets: flow.provider === "muse" || flow.provider === "grok" ? [bucket("seven_day", 0, 168)] : [bucket("five_hour", 0, 5), bucket("seven_day", 0, 168)] })
    acct.account_health = newAccountHealth(flow.provider)
    state.accounts.push(acct)
    return { result: { account_id: id, provider: flow.provider, status: "active", plan_tier: "pro", probe_error: null }, account: acct }
  }
  if (seg[1] === "accounts" && seg[2] && seg[3] === "model-locks" && seg[4] === "clear") {
    if (method !== "POST") throw new ApiError(405, "unsupported", "method not allowed")
    const a = state.accounts.find((x) => x.id === seg[2])
    if (!a) throw notFound(`account \`${seg[2]}\``)
    const model = typeof b.model === "string" ? b.model.trim() : ""
    if (!model || [...model].length > 256 || /[\u0000-\u001f\u007f-\u009f]/.test(model)) throw invalid("model is not a valid model id (1-256 printable characters)")
    const lock = (a.model_locks ?? []).find((l) => l.model === model && l.kind === "hard")
    if (lock) {
      a.model_locks = (a.model_locks ?? []).filter((l) => l !== lock)
      recordEvent({
        kind: "account_control",
        severity: "info",
        provider: a.provider,
        account_id: a.id,
        summary: `${a.label} can try ${model} again`,
        detail: { change: "model_lock_cleared", model, reason: lock.reason },
      })
    }
    return { cleared: !!lock, model, account: a }
  }
  if (seg[1] === "accounts" && seg[2] && seg[3] === "probe") {
    if (method !== "POST") throw new ApiError(405, "unsupported", "method not allowed")
    const a = state.accounts.find((x) => x.id === seg[2])
    if (!a) throw notFound(`account \`${seg[2]}\``)
    return probeAccount(a)
  }
  if (seg[1] === "accounts" && seg[2] && seg[3] === "health") {
    const a = state.accounts.find((x) => x.id === seg[2])
    if (!a) throw notFound(`account \`${seg[2]}\``)
    a.last_checked_at = at(0)
    return { accounts: [{ account_id: a.id, provider: a.provider, status: a.status, needs_signin: a.needs_signin, validation_required: a.validation_required, buckets: a.buckets, grants: a.grants.length, plan_tier: a.plan_tier, error: a.last_error, checked_at: at(0) }] }
  }
  if (seg[1] === "accounts" && seg[2] && !seg[3]) {
    const a = state.accounts.find((x) => x.id === seg[2])
    if (!a) throw notFound(`account \`${seg[2]}\``)
    if (method === "PATCH") {
      let label: string | undefined
      if (b.label !== undefined && b.label !== null) {
        if (typeof b.label !== "string") throw invalid("argument `label`: expected a string")
        label = b.label.trim()
        if (!label) throw invalid("`label` cannot be empty")
        if (/[\u0000-\u001f\u007f-\u009f]/.test(label)) throw invalid("`label` cannot contain control characters")
        if ([...label].length > 128) throw invalid("`label` is longer than 128 characters")
      }
      let priority: RoutingPriority | undefined
      if (b.routing_priority !== undefined && b.routing_priority !== null) {
        const p = String(b.routing_priority).trim().toLowerCase() as RoutingPriority
        if (!PRIORITIES.includes(p)) throw invalid(`\`routing_priority\` must be one of ${PRIORITIES.join(", ")}`)
        priority = p
      }
      if (label === undefined && typeof b.enabled !== "boolean" && typeof b.http_oauth_enabled !== "boolean" && priority === undefined) {
        throw invalid("pass `label`, `enabled`, `http_oauth_enabled` and/or `routing_priority`")
      }
      if (typeof b.http_oauth_enabled === "boolean") {
        if (!a.http_oauth_supported) throw new ApiError(422, "compliance_violation", `${a.provider} is ACP-only`)
        a.http_oauth_enabled = b.http_oauth_enabled
      }
      if (label !== undefined) a.label = label
      if (typeof b.enabled === "boolean" && b.enabled !== a.enabled) {
        a.enabled = b.enabled
        a.status = b.enabled ? (a.needs_signin ? "needs_signin" : a.validation_required ? "validation_required" : "active") : "disabled"
        recordEvent({ kind: "account_control", severity: "info", provider: a.provider, account_id: a.id, summary: `${a.label} turned ${b.enabled ? "on" : "off"}` })
      }
      if (priority !== undefined && priority !== priorityOf(a)) {
        const from = priorityOf(a)
        a.routing_priority = priority
        recordEvent({
          kind: "account_control",
          severity: "info",
          provider: a.provider,
          account_id: a.id,
          summary: priority === "rest" ? `${a.label} is resting and takes no requests` : `${a.label} set to ${PRIORITY_LABEL[priority]}`,
          detail: { change: "routing_priority", from, to: priority },
        })
      }
      return a
    }
    if (method === "DELETE") {
      state.accounts = state.accounts.filter((x) => x.id !== a.id)
      return { removed: a.id, vault_entry_wiped: true }
    }
  }
  if (path === "/api/providers" && method === "GET") return { providers: state.providers }
  if (seg[1] === "providers" && seg[2] && seg[3] === "models") {
    if (method !== "GET") throw new ApiError(405, "unsupported", "method not allowed")
    const r = q.get("refresh")
    if (r !== null && !["", "0", "false", "1", "true"].includes(r)) throw invalid("`refresh` must be 1, true, 0 or false")
    return providerModels(decodeURIComponent(seg[2]), r === "1" || r === "true")
  }
  if (seg[1] === "model-sources" && seg[2] && seg[3]) {
    const s = sourceOf(seg[2], decodeURIComponent(seg[3]))
    if (seg[4] === "models" && method === "GET") return sourceModels(s, ["1", "true"].includes(q.get("refresh") ?? ""))
    if ((seg[4] === "add" || seg[4] === "remove") && method === "POST") return changeSource(s, seg[4], b)
  }
  if (path === "/api/model-directory" && method === "GET") return modelDirectory(q)
  if (seg[1] === "providers" && seg[2] && seg[3] === "discovery" && method === "POST") {
    const p = state.providers.find((x) => x.id === decodeURIComponent(seg[2]!))
    if (!p) throw notFound(`api provider \`${seg[2]}\``)
    if (typeof b.enabled !== "boolean") throw invalid("missing argument `enabled`")
    p.discovery = { ...p.discovery, enabled: b.enabled }
    return p
  }
  if (seg[1] === "providers" && (method === "POST" || method === "PUT")) {
    const id = String(seg[2] ?? b.id ?? "").trim()
    if (!id) throw invalid("missing field `id`")
    if (!PROVIDER_ID.test(id)) throw invalid("provider id must match ^[a-z0-9][a-z0-9_-]{0,63}$")
    if (!b.base_url) throw invalid("missing field `base_url`")
    if (b.weight !== undefined && !(Number.isInteger(b.weight) && (b.weight as number) >= 1 && (b.weight as number) <= 4294967295)) {
      throw invalid("Weight must be a whole number from 1 to 4,294,967,295")
    }
    if (b.priority !== undefined && !(Number.isInteger(b.priority) && (b.priority as number) >= -2147483648 && (b.priority as number) <= 2147483647)) {
      throw invalid("Priority must be a whole number from -2,147,483,648 to 2,147,483,647")
    }
    let p = state.providers.find((x) => x.id === id)
    // Like the router: POST adds only; PUT adds or updates.
    if (p && method === "POST") throw new ApiError(409, "conflict", `api provider \`${id}\` already exists; change it with PUT /api/providers/${id}`)
    if (!p) {
      p = seedProvider({ id, name: String(b.name ?? id), dialect: b.dialect as ApiProvider["dialect"], base_url: String(b.base_url), daily: null, monthly: null, today: 0, month: 0, ttft: 0, aliases: {}, hint: "" })
      p.keys = []
      p.health!.key_count = 0
      p.health!.key_hints = []
      p.health!.ewma_ttft_ms = null
      state.providers.push(p)
    }
    state.previews.delete(id)
    if (b.name !== undefined) p.name = String(b.name)
    p.dialect = b.dialect as ApiProvider["dialect"]
    p.base_url = String(b.base_url)
    if (b.model_aliases) p.model_aliases = b.model_aliases as Record<string, string>
    if (b.discovery && typeof b.discovery === "object") {
      // Stored like the router: empty lists and a blank path are left out.
      const d = b.discovery as ApiProviderDiscovery
      p.discovery = {
        enabled: !!d.enabled,
        ...(d.include?.length ? { include: [...d.include] } : {}),
        ...(d.exclude?.length ? { exclude: [...d.exclude] } : {}),
        ...(d.models_path ? { models_path: d.models_path } : {}),
      }
    }
    if ("daily_cap_usd" in b) p.daily_cap_usd = b.daily_cap_usd as number | null
    if ("monthly_cap_usd" in b) p.monthly_cap_usd = b.monthly_cap_usd as number | null
    // Like the router: left out keeps the saved value; `pricing` replaces every price.
    if (b.weight !== undefined) p.weight = b.weight as number
    if (b.priority !== undefined) p.priority = b.priority as number
    if (b.pricing && typeof b.pricing === "object") p.pricing = { input_per_mtok: 0, output_per_mtok: 0, cache_read_per_mtok: 0, cache_write_per_mtok: 0, per_image: 0, ...(b.pricing as Partial<Pricing>) }
    for (const k of (b.api_keys as string[] | undefined) ?? []) {
      const hint = `${k.slice(0, 3)}…${k.slice(-4)}`
      p.keys.push({ id: `${id}-k${p.keys.length + 1}`, hint })
    }
    // Like the router (pool.rs peek_provider_available): a cap at or under the spend is reached, so a $0 cap always is.
    const h = p.health!
    const capSkip =
      p.daily_cap_usd != null && h.spend_today_usd >= p.daily_cap_usd
        ? "DAILY_SPEND_CAP"
        : p.monthly_cap_usd != null && h.spend_month_usd >= p.monthly_cap_usd
          ? "MONTHLY_SPEND_CAP"
          : null
    const prev = h.skip_reason === "NO_KEYS" || h.skip_reason === "DAILY_SPEND_CAP" || h.skip_reason === "MONTHLY_SPEND_CAP" ? null : h.skip_reason
    const skip = p.keys.length === 0 ? "NO_KEYS" : (capSkip ?? prev)
    p.health = { ...p.health!, name: p.name, dialect: p.dialect, daily_cap_usd: p.daily_cap_usd, monthly_cap_usd: p.monthly_cap_usd, key_count: p.keys.length, key_hints: p.keys.map((k) => k.hint), available: !skip, skip_reason: skip }
    return p
  }
  if (seg[1] === "providers" && seg[2] && method === "DELETE") {
    const id = seg[2]
    state.previews.delete(id)
    state.providers = state.providers.filter((p) => p.id !== id)
    const routes_updated: string[] = []
    for (const r of state.routes) {
      for (const t of r.tiers) {
        if (t.target.kind === "api_provider_pool" && t.target.providers.includes(id)) {
          t.target.providers = t.target.providers.filter((x) => x !== id)
          routes_updated.push(r.model)
        }
      }
      r.tiers = r.tiers.filter((t) => t.target.kind !== "api_provider_pool" || t.target.providers.length > 0)
    }
    return { deleted: id, routes_updated }
  }
  if (path === "/api/usage") return usage(Number(q.get("hours") ?? 24))
  if (path === "/api/errors") return { errors: ERRORS, counts: { upstream: ERRORS.filter((e) => e.provenance === "upstream").length, local: ERRORS.filter((e) => e.provenance === "local").length } }
  if (path === "/api/auth/settings") {
    if (method === "PUT") {
      if (typeof b.password === "string") {
        if (b.password.length < 8) throw invalid("password must be at least 8 characters")
        state.auth.portal_password_set = true
        // A new password ends every existing session.
        state.signedIn = false
      }
      if (b.portal === "password" && !state.auth.portal_password_set) throw invalid("set a password before enabling portal sign-in")
      const wasOpen = state.auth.portal === "none"
      for (const k of ["api", "portal", "mcp", "mcp_accept_api_keys", "mcp_open_admin"] as const) {
        if (b[k] !== undefined) (state.auth as unknown as Record<string, unknown>)[k] = b[k]
      }
      // An open portal hands out no session, so turning sign-in on leaves this browser signed out.
      if (b.portal === "password" && wasOpen) state.signedIn = false
    }
    return state.auth
  }
  if (path === "/api/auth/keys") {
    if (method === "POST") {
      if (!String(b.name ?? "").trim()) throw invalid("name is required")
      const secret = `pr_${rid()}${rid()}${rid()}`
      const rec: ApiKeyRecord = { id: `key-${rid()}`, name: String(b.name), key_hint: `pr_…${secret.slice(-4)}`, allowed_models: [], rate_limit_rpm: null, monthly_cap_usd: null, spent_month: monthKey(), spent_usd: 0, expires_at: (b.expires_at as string) ?? null, created_at: at(0) }
      state.keys.push(rec)
      return { key: rec, secret_once: secret }
    }
    return { keys: state.keys }
  }
  if (seg[1] === "auth" && seg[2] === "keys" && seg[3] && method === "DELETE") {
    state.keys = state.keys.filter((k) => k.id !== seg[3])
    return { deleted: seg[3] }
  }
  if (path === "/api/auth/mcp-tokens") {
    if (method === "POST") {
      if (!String(b.name ?? "").trim()) throw invalid("name is required")
      const secret = `prm_${rid()}${rid()}${rid()}`
      const rec: McpTokenRecord = { id: `mcp-${rid()}`, name: String(b.name), token_hint: `prm_…${secret.slice(-4)}`, scope: (b.scope as McpTokenRecord["scope"]) ?? "read_only", expires_at: (b.expires_at as string) ?? null, created_at: at(0) }
      state.tokens.push(rec)
      return { token: rec, secret_once: secret }
    }
    return { tokens: state.tokens }
  }
  if (seg[1] === "auth" && seg[2] === "mcp-tokens" && seg[3] && method === "DELETE") {
    state.tokens = state.tokens.filter((k) => k.id !== seg[3])
    return { deleted: seg[3] }
  }
  throw new ApiError(404, "not_found", "unknown admin endpoint")
}
