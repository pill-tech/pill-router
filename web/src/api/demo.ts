import { providerName } from "../lib/format"
import { runwayLabel, sortRunway } from "../lib/runway"
import { ApiError } from "./errors"
import type {
  Account,
  AccountGrant,
  ApiKeyRecord,
  ApiProvider,
  AuthSettings,
  ConsumeMode,
  ErrorEvent,
  ForecastPoint,
  McpTokenRecord,
  ModelRoute,
  Provider,
  QuotaBucket,
  Recommendation,
  Redemption,
  ResetPolicy,
  RouteTestReport,
  Runway,
  SigninProviderStatus,
  UsageTotals,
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
}

const SEEDS: Seed[] = [
  { id: "cc-max-1", provider: "claude_code", label: "Claude Max #1", plan: "max_20x", buckets: [bucket("five_hour", 34, 2.17), bucket("seven_day", 72, 117), bucket("scoped_weekly:fable", 80, 117, { allowance_of_weekly: 0.5 })] },
  { id: "cc-max-2", provider: "claude_code", label: "Claude Max #2", plan: "max_20x", buckets: [bucket("five_hour", 58, 3.67), bucket("seven_day", 88, 40), bucket("scoped_weekly:fable", 91, 40, { allowance_of_weekly: 0.5 })] },
  { id: "cc-max-3", provider: "claude_code", label: "Claude Max #3", plan: "max_20x", http: true, buckets: [bucket("five_hour", 12, 4.83), bucket("seven_day", 49, 141), bucket("scoped_weekly:fable", 66, 141, { allowance_of_weekly: 0.5 })] },
  { id: "cc-max-4", provider: "claude_code", label: "Claude Max #4", plan: "max_20x", signin: true },
  { id: "cc-max-5", provider: "claude_code", label: "Claude Max #5", plan: "max_20x", buckets: [bucket("five_hour", 64, 1.08), bucket("seven_day", 35, 160), bucket("scoped_weekly:fable", 75, 160, { allowance_of_weekly: 0.5 })] },
  { id: "codex-pro-1", provider: "codex", label: "OpenAI Pro #1", plan: "pro", buckets: [bucket("five_hour", 22, 3.33), bucket("seven_day", 63, 139)] },
  { id: "codex-pro-2", provider: "codex", label: "OpenAI Pro #2", plan: "pro", buckets: [bucket("five_hour", 14, 4.5), bucket("seven_day", 47, 150)] },
  { id: "ag-ultra-1", provider: "antigravity", label: "Antigravity Ultra #1", plan: "ultra", buckets: [bucket("family_seven_day:gemini", 48, 130), bucket("family_five_hour:claude_gpt", 60, 2.67), bucket("family_seven_day:claude_gpt", 35, 96), bucket("family_five_hour:gemini", 4, 4.9)] },
  { id: "ag-ultra-2", provider: "antigravity", label: "Antigravity Ultra #2", plan: "ultra", verify: true },
  { id: "muse-1", provider: "muse", label: "Muse #1", plan: "standard", buckets: [bucket("seven_day", 24, 98)] },
]

interface GrantSeed {
  grant: AccountGrant
  accountId: string
  provider: Provider
  rec: Omit<Recommendation, "grant_id" | "account_id" | "provider" | "label" | "effective_mode" | "expires_at">
}

const CLAUDE_DRY_H = 91.2
const CLAUDE_GAIN_H = 19
const CODEX_DRY_H = 124.8
const CODEX_GAIN_H = 11
const CLAUDE_REFILL_AFTER_DRY = 117
const CODEX_REFILL_AFTER_DRY = 139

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
    grant: { id: "g-codex1-restart", label: "Week restart", scope: { type: "all_models" }, clears: ["five_hour", "seven_day"], restarts_week: true, requires_limit: true, expires_at: at(480), usable_now: false, resets_left: 2, expiring_soon: false, effective_mode: "auto" },
    rec: {
      action: { type: "schedule_at", at: at(CODEX_DRY_H) },
      scheduled_at: at(CODEX_DRY_H),
      hours_gained: CODEX_GAIN_H,
      api_usd_saved: 95,
      forfeited_refill_usd: 18,
      net_value_usd: 77,
      trigger: "shortfall_rescue",
      reason: `${WEEKDAY.format(new Date(NOW + CODEX_REFILL_AFTER_DRY * H))}'s refill is ${Math.round(CODEX_REFILL_AFTER_DRY - CODEX_DRY_H)}h later, so little is lost`,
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
}

const PROVIDER_SEEDS: ProviderSeed[] = [
  { id: "anthropic-api", name: "Anthropic API", dialect: "anthropic_messages", base_url: "https://api.anthropic.com", daily: 40, monthly: 600, today: 15.4, month: 182.6, ttft: 640, aliases: {}, hint: "sk-…7Q2a" },
  { id: "aws-bedrock", name: "AWS Bedrock", dialect: "anthropic_messages", base_url: "https://bedrock-runtime.us-east-1.amazonaws.com", daily: 25, monthly: 300, today: 0, month: 4.1, ttft: 910, aliases: { "claude-opus-5-5": "anthropic.claude-opus-5-5-v1" }, hint: "AKIA…X3PD" },
  { id: "google-vertex", name: "Google Vertex", dialect: "anthropic_messages", base_url: "https://us-east5-aiplatform.googleapis.com", daily: 25, monthly: 300, today: 0, month: 0, ttft: 880, aliases: {}, hint: "ya29…f81c" },
  { id: "openrouter", name: "OpenRouter", dialect: "openai_chat", base_url: "https://openrouter.ai/api/v1", daily: null, monthly: null, today: 0, month: 2.3, ttft: 720, aliases: { "claude-opus-5-5": "anthropic/claude-opus-5.5" }, hint: "sk-or…91be" },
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
  { model: "gpt-6-astra", aliases: [], image_generation: false, tiers: [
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

// ---------------------------------------------------------------- mutable state

const state = {
  accounts: SEEDS.map(seedAccount),
  providers: PROVIDER_SEEDS.map(seedProvider),
  routes: structuredClone(ROUTES),
  autoConsume: true,
  perProvider: {} as Partial<Record<Provider, ConsumeMode>>,
  perGrant: { "g-cc5-fable": "hold" } as Record<string, ConsumeMode>,
  redemptions: [
    { request_id: "rdm-5c1e", grant_id: "g-cc3-weekly", account_id: "cc-max-3", status: "redeemed", detail: "Weekly limit cleared", attempts: 1, trigger: "auto", created_at: at(-52), updated_at: at(-52) },
    { request_id: "rdm-4a90", grant_id: "g-codex2-restart", account_id: "codex-pro-2", status: "redeemed", detail: "Week restarted", attempts: 1, trigger: "manual", created_at: at(-131), updated_at: at(-131) },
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
  flows: new Map<string, { provider: Provider; label: string; accountId?: string }>(),
}

if (typeof window !== "undefined") {
  const q = new URLSearchParams(window.location.search)
  if (q.get("signin") === "1") state.auth.portal = "password"
}

function monthKey() {
  const d = new Date(NOW)
  return `${d.getUTCFullYear()}-${String(d.getUTCMonth() + 1).padStart(2, "0")}`
}

function seedAccount(s: Seed): Account {
  const grants = GRANTS.filter((g) => g.accountId === s.id).map((g) => ({ ...g.grant }))
  return {
    id: s.id,
    provider: s.provider,
    label: s.label,
    plan_tier: s.plan,
    enabled: true,
    http_oauth_enabled: !!s.http,
    http_oauth_supported: s.provider === "claude_code" || s.provider === "codex",
    status: s.signin ? "needs_signin" : s.verify ? "validation_required" : "active",
    needs_signin: !!s.signin,
    validation_required: !!s.verify,
    expiring_soon: grants.some((g) => g.expiring_soon),
    last_error: s.signin ? "Refresh token was revoked" : s.verify ? "VALIDATION_REQUIRED" : null,
    last_checked_at: at(-0.1),
    credential_expires_at: s.signin ? at(-30) : at(24 * 20),
    buckets: s.buckets ?? [],
    lock: null,
    active_sessions: s.buckets ? (s.provider === "claude_code" ? 3 : 1) : 0,
    grants,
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
    keys: [{ id: `${p.id}-k1`, hint: p.hint }],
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

// ---------------------------------------------------------------- forecast simulation

const shape = (tH: number) => {
  const h = (new Date(NOW + tH * H).getHours() + 24) % 24
  return h >= 9 && h < 23 ? 1.35 : 0.45
}

interface SimSpec {
  start: number
  refills: number[]
  refillAdd: number
  dryH: number | null
  gainH: number
}

function simulate(spec: SimSpec, k: number, horizon: number, extra?: { at: number; add: number }) {
  const pts: Array<[number, number]> = []
  let L = spec.start
  const refills: number[] = []
  for (const r of spec.refills) for (let t = r; t <= horizon; t += 168) refills.push(+t.toFixed(1))
  for (let i = 0; i <= horizon * 5; i++) {
    const t = +(i * 0.2).toFixed(1)
    if (refills.some((r) => Math.abs(r - t) < 0.1)) L = Math.min(100, L + spec.refillAdd)
    if (extra && Math.abs(extra.at - t) < 0.1) L = Math.min(100, L + extra.add)
    pts.push([t, L])
    L = Math.max(0, L - k * shape(t) * 0.2)
  }
  return pts
}

const firstZero = (pts: Array<[number, number]>, from = 0) => pts.find(([t, v]) => t > from && v <= 0.0001)?.[0] ?? null

function solve(fn: (x: number) => number | null, target: number, lo = 0.01, hi = 5) {
  for (let i = 0; i < 50; i++) {
    const m = (lo + hi) / 2
    const z = fn(m)
    if (z === null || z > target) lo = m
    else hi = m
  }
  return (lo + hi) / 2
}

const avg = (xs: number[]) => xs.reduce((a, b) => a + b, 0) / xs.length

function specFor(p: Provider): SimSpec {
  const live = state.accounts.filter((a) => a.provider === p && a.buckets.length && a.enabled)
  const weekly = (a: Account) => a.buckets.find((b) => b.key === "seven_day" || b.key.startsWith("family_seven_day")) ?? a.buckets[0]
  const used = live.map((a) => weekly(a)?.used_pct ?? 0)
  const refills = live.map((a) => (Date.parse(weekly(a)?.resets_at ?? at(168)) - NOW) / H).map((x) => +x.toFixed(1))
  const start = used.length ? 100 - avg(used) : 0
  const refillAdd = live.length ? 100 / live.length : 0
  if (p === "claude_code") return { start, refills, refillAdd, dryH: CLAUDE_DRY_H, gainH: CLAUDE_GAIN_H }
  if (p === "codex") return { start, refills, refillAdd, dryH: CODEX_DRY_H, gainH: CODEX_GAIN_H }
  if (p === "antigravity") return { start, refills, refillAdd, dryH: 153.6, gainH: 0 }
  return { start, refills, refillAdd, dryH: null, gainH: 0 }
}

function forecastFor(p: Provider, horizon: number): ForecastPoint[] {
  const spec = specFor(p)
  const k = spec.dryH ? solve((x) => firstZero(simulate(spec, x, Math.max(horizon, 170))), spec.dryH) : 0.35
  const without = simulate(spec, k, horizon)
  let withR = without
  if (spec.dryH && spec.gainH) {
    const resetAt = +(spec.dryH - 0.2).toFixed(1)
    let lo = 0
    let hi = 100
    for (let i = 0; i < 50; i++) {
      const m = (lo + hi) / 2
      const z = firstZero(simulate(spec, k, Math.max(horizon, 170), { at: resetAt, add: m }), resetAt)
      if (z === null || z > spec.dryH + spec.gainH) hi = m
      else lo = m
    }
    withR = simulate(spec, k, horizon, { at: resetAt, add: (lo + hi) / 2 })
  }
  const out: ForecastPoint[] = []
  for (let i = 0; i < without.length; i += 1) {
    const [t, v] = without[i]!
    const w = withR[i]![1]
    const keep = i % 5 === 0 || Math.abs((without[i + 1]?.[1] ?? v) - v) > 3 || Math.abs((withR[i + 1]?.[1] ?? w) - w) > 3 || Math.abs((without[i - 1]?.[1] ?? v) - v) > 3 || Math.abs((withR[i - 1]?.[1] ?? w) - w) > 3
    if (!keep) continue
    out.push({ t: at(t), without_resets: +v.toFixed(2), with_resets: +w.toFixed(2), api_spill_usd_without: v <= 0 ? 2.3 : 0, api_spill_usd_with: w <= 0 ? 2.3 : 0 })
  }
  return out
}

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
  return state.accounts.map((a) => ({
    ...a,
    grants: a.grants.map((g) => ({ ...g, effective_mode: effectiveMode(g, a.provider) })),
  }))
}

/** Planning horizon of the demo plan, in days. */
const HORIZON_DAYS = 14

function runway(): Runway[] {
  const r = (provider: Provider, d: number, gain: number, saved: number, reason: string): Runway => {
    const withResets = Math.min(HORIZON_DAYS, +(d + gain / 24).toFixed(1))
    return {
      provider,
      days_runway: Math.min(HORIZON_DAYS, d),
      runs_dry_at: d >= HORIZON_DAYS ? null : at(d * 24),
      days_runway_with_resets: withResets,
      runs_dry_at_with_resets: withResets >= HORIZON_DAYS ? null : at(d * 24 + gain),
      hours_gained: gain,
      api_usd_saved: saved,
      reason,
      has_demand: true,
      horizon_days: HORIZON_DAYS,
    }
  }
  const has = (p: Provider) => state.accounts.some((a) => a.provider === p && a.buckets.length)
  return [
    has("claude_code") && r("claude_code", CLAUDE_DRY_H / 24, CLAUDE_GAIN_H, 210, "Weekly pool runs dry before the next natural refill"),
    has("codex") && r("codex", CODEX_DRY_H / 24, CODEX_GAIN_H, 95, "Weekly pool runs dry a few hours before refill"),
    has("antigravity") && r("antigravity", 153.6 / 24, 0, 0, "Family pool runs dry before the next refill"),
    has("muse") && r("muse", HORIZON_DAYS, 0, 0, "Allowance outlasts the forecast"),
  ].filter(Boolean) as Runway[]
}

/** Headline runway parts, worded like the router's: soonest-dry first, then "14+ days", then no usage. */
function runwayParts(rw: Runway[]): string[] {
  const parts: string[] = []
  const idle: string[] = []
  for (const x of sortRunway(rw)) {
    const label = runwayLabel(x)
    if (label) parts.push(`${label} ${providerName[x.provider]}`)
    else idle.push(providerName[x.provider])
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
  const attention = accounts.flatMap((a) => {
    if (!a.enabled) return []
    const out = []
    if (a.needs_signin) out.push({ kind: "needs_signin" as const, account_id: a.id, provider: a.provider })
    if (a.validation_required) out.push({ kind: "validation_required" as const, account_id: a.id, provider: a.provider })
    return out
  })
  const rw = runway()
  const parts = runwayParts(rw)
  parts.push(`${Math.round(cacheHit() * 100)}% cache hit`)
  const needs = attention.filter((a) => a.kind === "needs_signin").length
  if (needs) parts.push(`${needs} account${needs === 1 ? "" : "s"} need${needs === 1 ? "s" : ""} sign-in`)
  return {
    headline: parts.join(" · "),
    runway: rw,
    models: state.routes.map((m) => ({ model: m.model, subscription_accounts_available: 0, pooled_remaining_pct: 0, api_fallback_providers: 0 })),
    cache_hit_rate_24h: cacheHit(),
    attention,
    auto_consume_enabled: state.autoConsume,
    planner_summary: "Two resets planned this week; one Fable grant on hold",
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
  { ts: at(-5.1), provenance: "local", model: "gemini-4-neon", target: "acct:ag-ultra-2", status: null, kind: "validation_required", message: "Account needs verification; skipped" },
  { ts: at(-9.8), provenance: "local", model: "claude-sonnet-5-5", target: null, status: 400, kind: "invalid_request", message: "Unknown model alias `sonet`" },
]

// ---------------------------------------------------------------- route test

function routeTest(model: string, session?: string): RouteTestReport {
  const route = state.routes.find((r) => r.model === model || r.aliases.includes(model))
  const accounts = accountsView()
  if (!route) {
    return { model, session: session ?? null, ok: false, error: `model \`${model}\` not found`, affinity: null, chain: [], selected: null, plan: null, api_tiers: [], skipped: [] }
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
        else {
          const weekly = a.buckets.find((b) => b.key === "seven_day" || b.key.startsWith("family_seven_day")) ?? a.buckets[0]
          cands.push({ a, rem: 100 - (weekly?.used_pct ?? 0), resetsAt: Date.parse(weekly?.resets_at ?? at(999)) })
        }
      }
      cands.sort((x, y) => (t.strategy === "most_remaining" ? y.rem - x.rem : x.resetsAt - y.resetsAt))
      chain.push(...cands.map((c) => `acct:${c.a.id}`))
      skipped.push(...tierSkipped)
      tiers.push({
        tier_index: i,
        strategy: t.strategy,
        provider: pool.provider,
        candidates: cands.map((c) => ({ account_id: c.a.id, provider: c.a.provider, wait_ms: null, remaining_pct: c.rem, hint_weight: 1, reason: "eligible" })),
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
      skipped.push(...pool_skipped.map(([id, r]) => [`api:${id}`, r] as [string, string]))
      api_tiers.push({ tier_index: i, strategy: t.strategy, order, pool_skipped })
      tiers.push({ tier_index: i, strategy: t.strategy, providers: t.target.providers, skipped: [] })
    }
  }
  return {
    model: route.model,
    session: session ?? null,
    ok: chain.length > 0,
    error: chain.length ? null : "no capacity on any tier",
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
  const result = handle(method, path, seg, url.searchParams, b)
  return structuredClone(result) as T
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
  if (path === "/api/overview") return { summary: summary(), accounts: accountsView() }
  if (path === "/api/accounts" && method === "GET") return { accounts: accountsView() }
  if (path === "/api/forecast") {
    const d = Math.min(30, Math.max(1, Number(q.get("days") ?? 7)))
    const horizon = d * 24
    const series: Partial<Record<Provider, ForecastPoint[]>> = {}
    for (const p of ["claude_code", "codex", "antigravity", "muse"] as Provider[]) {
      if (state.accounts.some((a) => a.provider === p && a.buckets.length)) series[p] = forecastFor(p, horizon)
    }
    return { horizon_hours: horizon, runway: runway(), series, value: { avoided_api_fallback_usd: 305, recovered_working_hours: 30, recovered_hours_value_usd: 0, forfeited_natural_refill_usd: 18, unused_grant_opportunity_cost: 0, net_value_usd: 287 } }
  }
  if (path === "/api/resets" && method === "GET") {
    return {
      auto_consume_enabled: state.autoConsume,
      plan: { generated_at: at(-0.05), horizon_hours: 168, recommendations: recommendations(), runway: runway(), value: { avoided_api_fallback_usd: 305, recovered_working_hours: 30, recovered_hours_value_usd: 0, forfeited_natural_refill_usd: 18, unused_grant_opportunity_cost: 0, net_value_usd: 287 }, summary: "" },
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
    const id = seg[2]!
    const acct = state.accounts.find((a) => a.grants.some((g) => g.id === id))
    if (!acct) throw notFound(`grant \`${id}\``)
    if (effectiveMode({ id }, acct.provider) === "hold") throw invalid(`grant \`${id}\` is on hold; change its policy first`)
    const g = acct.grants.find((x) => x.id === id)!
    if (!g.usable_now) throw invalid(`grant \`${id}\` cannot be redeemed now (paused, expired, cooling down or used)`)
    acct.grants = acct.grants.filter((x) => x.id !== id)
    for (const bk of acct.buckets) if (g.clears.some((c) => bk.key.startsWith(c))) bk.used_pct = 0
    const rec: Redemption = { request_id: `rdm-${rid().slice(0, 4)}`, grant_id: id, account_id: acct.id, status: "redeemed", detail: `${g.label} applied`, attempts: 1, trigger: "manual", created_at: at(0), updated_at: at(0) }
    state.redemptions.unshift(rec)
    return { redemption: rec }
  }
  if (path === "/api/models" && method === "GET") {
    return {
      models: state.routes.map((m) => {
        const r = routeTest(m.model)
        return { model: m.model, aliases: m.aliases, image_generation: m.image_generation, tiers: m.tiers.length, health: { available: r.ok, targets: r.chain.length, first: r.chain[0] ?? null } }
      }),
    }
  }
  if (seg[1] === "models" && seg[2]) {
    const name = decodeURIComponent(seg[2])
    if (method === "GET") {
      const r = state.routes.find((m) => m.model === name)
      if (!r) throw notFound(`model \`${name}\``)
      return r
    }
    if (method === "PUT") {
      const tiers = b.tiers as ModelRoute["tiers"] | undefined
      if (!Array.isArray(tiers)) throw invalid("missing argument `tiers`")
      const route: ModelRoute = { model: name, aliases: (b.aliases as string[]) ?? [], image_generation: !!b.image_generation, tiers }
      const i = state.routes.findIndex((m) => m.model === name)
      if (i >= 0) state.routes[i] = route
      else state.routes.push(route)
      return route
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
    if (accountId) {
      const existing = state.accounts.find((a) => a.id === accountId)
      if (!existing) throw notFound(`account \`${accountId}\``)
      if (existing.provider !== provider) throw invalid(`account \`${accountId}\` is not a ${provider} account`)
    }
    const flow_id = `flow-${rid()}`
    state.flows.set(flow_id, { provider, label: String(b.label ?? ""), accountId })
    const device = provider === "codex" || provider === "muse"
    return {
      flow_id,
      provider,
      kind: device ? "device_code" : "oauth_url",
      auth_url: {
        claude_code: `https://claude.com/cai/oauth/authorize?code=true&client_id=pill-router&state=${flow_id}`,
        codex: "https://auth.openai.com/codex/device",
        antigravity: `https://accounts.google.com/o/oauth2/v2/auth?client_id=pill-router&state=${flow_id}`,
        muse: `${typeof window === "undefined" ? "http://127.0.0.1:8317" : window.location.origin}/demo/device`,
      }[provider],
      user_code: device ? "WDJB-MJHT" : null,
      expires_at: at(0.25),
      instructions: device ? "Open the link and enter the code." : "Sign in, then paste the page address you land on.",
    }
  }
  if (path === "/api/accounts/signin/complete") {
    const flow = state.flows.get(String(b.flow_id ?? ""))
    if (!flow) throw notFound("sign-in flow")
    if (!String(b.input ?? "").trim() && flow.provider !== "codex" && flow.provider !== "muse") throw invalid("Paste the address or code from the sign-in page")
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
      a.last_checked_at = at(0)
      if (!a.buckets.length) a.buckets = a.provider === "muse" ? [bucket("seven_day", 0, 168)] : [bucket("five_hour", 0, 5), bucket("seven_day", 0, 168)]
      return { result: { account_id: a.id, provider: a.provider, status: a.status, plan_tier: a.plan_tier, probe_error: null }, account: a }
    }
    const label = flow.label || `${flow.provider} account`
    const id = `${flow.provider.replace("_code", "")}-${label.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "")}-${rid().slice(0, 3)}`
    const acct = seedAccount({ id, provider: flow.provider, label, plan: "pro", buckets: flow.provider === "muse" ? [bucket("seven_day", 0, 168)] : [bucket("five_hour", 0, 5), bucket("seven_day", 0, 168)] })
    state.accounts.push(acct)
    return { result: { account_id: id, provider: flow.provider, status: "active", plan_tier: "pro", probe_error: null }, account: acct }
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
      if (label === undefined && typeof b.enabled !== "boolean" && typeof b.http_oauth_enabled !== "boolean") {
        throw invalid("pass `label`, `enabled` and/or `http_oauth_enabled`")
      }
      if (typeof b.http_oauth_enabled === "boolean") {
        if (!a.http_oauth_supported) throw new ApiError(422, "compliance_violation", `${a.provider} is ACP-only`)
        a.http_oauth_enabled = b.http_oauth_enabled
      }
      if (label !== undefined) a.label = label
      if (typeof b.enabled === "boolean") {
        a.enabled = b.enabled
        a.status = b.enabled ? (a.needs_signin ? "needs_signin" : a.validation_required ? "validation_required" : "active") : "disabled"
      }
      return a
    }
    if (method === "DELETE") {
      state.accounts = state.accounts.filter((x) => x.id !== a.id)
      return { removed: a.id, vault_entry_wiped: true }
    }
  }
  if (path === "/api/providers" && method === "GET") return { providers: state.providers }
  if (seg[1] === "providers" && (method === "POST" || method === "PUT")) {
    const id = String(seg[2] ?? b.id ?? "").trim()
    if (!id) throw invalid("missing field `id`")
    if (!PROVIDER_ID.test(id)) throw invalid("provider id must match ^[a-z0-9][a-z0-9_-]{0,63}$")
    if (!b.base_url) throw invalid("missing field `base_url`")
    let p = state.providers.find((x) => x.id === id)
    if (!p) {
      p = seedProvider({ id, name: String(b.name ?? id), dialect: b.dialect as ApiProvider["dialect"], base_url: String(b.base_url), daily: null, monthly: null, today: 0, month: 0, ttft: 0, aliases: {}, hint: "" })
      p.keys = []
      p.health!.key_count = 0
      p.health!.key_hints = []
      p.health!.ewma_ttft_ms = null
      state.providers.push(p)
    }
    if (b.name !== undefined) p.name = String(b.name)
    p.dialect = b.dialect as ApiProvider["dialect"]
    p.base_url = String(b.base_url)
    if (b.model_aliases) p.model_aliases = b.model_aliases as Record<string, string>
    if ("daily_cap_usd" in b) p.daily_cap_usd = b.daily_cap_usd as number | null
    if ("monthly_cap_usd" in b) p.monthly_cap_usd = b.monthly_cap_usd as number | null
    for (const k of (b.api_keys as string[] | undefined) ?? []) {
      const hint = `${k.slice(0, 3)}…${k.slice(-4)}`
      p.keys.push({ id: `${id}-k${p.keys.length + 1}`, hint })
    }
    const prev = p.health!.skip_reason
    const skip = p.keys.length === 0 ? "NO_KEYS" : prev === "NO_KEYS" ? null : prev
    p.health = { ...p.health!, name: p.name, dialect: p.dialect, daily_cap_usd: p.daily_cap_usd, monthly_cap_usd: p.monthly_cap_usd, key_count: p.keys.length, key_hints: p.keys.map((k) => k.hint), available: !skip, skip_reason: skip }
    return p
  }
  if (seg[1] === "providers" && seg[2] && method === "DELETE") {
    const id = seg[2]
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
