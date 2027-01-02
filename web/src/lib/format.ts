import type { Account, AccountHealth, Dialect, HealthReason, HealthState, LoginEnds, ProbeErrorClass, Provider, Strategy } from "../api/types"

export const PROVIDERS: Provider[] = ["claude_code", "codex", "antigravity", "muse", "grok"]

export const providerName: Record<Provider, string> = {
  claude_code: "Claude Code",
  codex: "Codex",
  antigravity: "Antigravity",
  muse: "Muse",
  grok: "Grok",
}

export const providerShort: Record<Provider, string> = {
  claude_code: "Claude",
  codex: "Codex",
  antigravity: "Antigravity",
  muse: "Muse",
  grok: "Grok",
}

/** What each Antigravity model lane is called: Gemini, and the Claude and GPT models it also serves. */
const LANE_NAMES: Record<string, string> = { gemini: "Gemini", claude_gpt: "Third-party models" }

/**
 * A provider, or one of its model lanes: `Antigravity (Gemini)`, `Antigravity (Third-party models)`. `short` uses
 * the short provider name (`Claude` for Claude Code).
 */
export function laneName(provider: Provider, group?: string | null, short = false): string {
  const name = (short ? providerShort : providerName)[provider] ?? provider
  if (!group) return name
  const lane = provider === "antigravity" && Object.hasOwn(LANE_NAMES, group) ? LANE_NAMES[group] : undefined
  return `${name} (${lane ?? scopeName(group)})`
}

/** The providers whose accounts may connect without the app. Never Antigravity or Muse. */
export const httpOauthAllowed = (p: Provider) => p === "claude_code" || p === "codex" || p === "grok"

export const dialectName: Record<Dialect, string> = {
  openai_chat: "OpenAI Chat",
  openai_responses: "OpenAI Responses",
  anthropic_messages: "Anthropic",
  gemini_native: "Gemini",
}

export const strategyName: Record<Strategy, string> = {
  optimal_default: "Optimal default",
  soonest_7d_reset: "Soonest 7d reset",
  soonest_5h_reset: "Soonest 5h reset",
  family_soonest_reset: "Family soonest reset",
  most_remaining: "Most remaining",
  least_active_sessions: "Least active sessions",
  strict_priority: "Strict priority",
  weighted_lb: "Weighted",
  lowest_latency_ewma: "Lowest latency",
  lowest_cost: "Lowest cost",
}

export const STRATEGIES = Object.keys(strategyName) as Strategy[]

const SCOPE_NAMES = new Map<string, string>([
  ["fable", "Fable"],
  ["omelette", "Opus"],
  ["claude_gpt", "Third-party models"],
  ["gemini_argon", "Gemini Argon"],
  ["gemini", "Gemini"],
])

/**
 * Codenames some scoped weekly windows go by, as the model family each caps.
 * Mirrors `SCOPED_WEEKLY_CODENAMES` in `crates/core/src/quota.rs` (with the
 * `omelette` entry in `SCOPE_NAMES`): change both together.
 */
const SCOPE_CODENAMES: [RegExp, string][] = [[/\bomelette\b/gi, "opus"]]

export function scopeName(s: string): string {
  const trimmed = s.trim()
  const known = SCOPE_NAMES.get(trimmed.toLowerCase())
  if (known) return known
  let out = trimmed.replace(/[_-]+/g, " ")
  for (const [codename, family] of SCOPE_CODENAMES) out = out.replace(codename, family)
  return out.replace(/^\w/, (c) => c.toUpperCase())
}

export function bucketLabel(key: string, provider?: Provider): string {
  const [kind, scope] = key.split(":")
  switch (kind) {
    case "five_hour":
      return "5 hour"
    case "seven_day":
      return provider === "muse" ? "Allowance" : "Weekly"
    case "scoped_weekly":
      return `${scopeName(scope ?? "")} weekly`
    case "family_five_hour":
      return `${scopeName(scope ?? "")} 5h`
    case "family_seven_day":
      return `${scopeName(scope ?? "")} weekly`
    case "spend_cap":
      return provider === "grok" ? "Monthly" : "Spend cap"
    default:
      return key
  }
}

const KIND_ORDER = ["five_hour", "seven_day", "scoped_weekly", "family", "spend_cap"]
const FAMILY_ORDER = ["claude_gpt", "gemini_argon", "gemini"]

const kindGroup = (kind: string) => (kind.startsWith("family_") ? "family" : kind)
const rank = (list: string[], v: string) => {
  const i = list.indexOf(v)
  return i < 0 ? list.length : i
}

/** Rank of a bucket kind; families share one rank (see `compareBuckets`). */
export function bucketOrder(key: string): number {
  return rank(KIND_ORDER, kindGroup(key.split(":")[0] ?? ""))
}

/**
 * Display order of bucket keys: by kind, Antigravity families together
 * (known families first, then by name), each family's 5h window before its
 * weekly one.
 */
export function compareBuckets(a: string, b: string): number {
  const [ka = "", sa = ""] = a.split(":")
  const [kb = "", sb = ""] = b.split(":")
  return (
    bucketOrder(a) - bucketOrder(b) ||
    rank(FAMILY_ORDER, sa) - rank(FAMILY_ORDER, sb) ||
    sa.localeCompare(sb) ||
    Number(ka === "family_seven_day") - Number(kb === "family_seven_day") ||
    a.localeCompare(b)
  )
}

export const clamp = (n: number, lo = 0, hi = 100) => Math.min(hi, Math.max(lo, n))
export const pct = (n: number) => `${Math.round(n)}%`
export const ratioPct = (r: number) => `${Math.round(r * 100)}%`

export function usd(n: number, digits?: number): string {
  const d = digits ?? (Math.abs(n) >= 100 ? 0 : 2)
  return `$${n.toLocaleString("en-US", { minimumFractionDigits: d, maximumFractionDigits: d })}`
}

/**
 * A spend cap, judged on its whole cents: a cap that rounds to whole dollars prints "$20", any other cap prints its
 * cents ("$0.30"). A non-zero cap under half a cent prints "$0.00", so a live cap never reads "$0"; `-0` prints "$0".
 */
export function capUsd(n: number): string {
  const c = Math.round(n * 100)
  return usd(n || 0, c % 100 === 0 && (c !== 0 || n === 0) ? 0 : 2)
}

/**
 * A cap cell's tokens, daily, monthly, both or none: `null` is no cap; `0` is a cap. Both caps give two tokens
 * (`["$40 daily", "$600 monthly"]`), so a narrow cell can break between them and never inside one.
 */
export function capParts(p: Pick<CapFields, "daily_cap_usd" | "monthly_cap_usd"> | undefined): string[] {
  const d = p?.daily_cap_usd ?? null
  const m = p?.monthly_cap_usd ?? null
  if (d !== null && m !== null) return [`${capUsd(d)} daily`, `${capUsd(m)} monthly`]
  if (d !== null) return [`${capUsd(d)} daily cap`]
  if (m !== null) return [`${capUsd(m)} monthly cap`]
  return ["No cap"]
}

/** A cap cell on one line (Routes tier rows): `capParts` joined with " · ". */
export function capText(p: Pick<CapFields, "daily_cap_usd" | "monthly_cap_usd"> | undefined): string {
  return capParts(p).join(" · ")
}

export function compact(n: number): string {
  if (n >= 1e9) return `${(n / 1e9).toFixed(1)}B`
  if (n >= 1e6) return `${(n / 1e6).toFixed(1)}M`
  if (n >= 1e4) return `${(n / 1e3).toFixed(0)}k`
  if (n >= 1e3) return `${(n / 1e3).toFixed(1)}k`
  return String(Math.round(n))
}

export function days(n: number): string {
  return `${n.toFixed(1)} days`
}

export function hours(n: number): string {
  if (Math.abs(n) >= 48) return `${(n / 24).toFixed(1)}d`
  return `${Math.round(n)}h`
}

export function until(iso: string | null | undefined, now: number): string {
  if (!iso) return "—"
  const mins = Math.round((Date.parse(iso) - now) / 60000)
  if (mins <= 0) return "now"
  if (mins < 60) return `${mins}m`
  if (mins < 24 * 60) {
    const h = Math.floor(mins / 60)
    const m = mins % 60
    return m ? `${h}h ${String(m).padStart(2, "0")}m` : `${h}h`
  }
  const d = Math.floor(mins / 1440)
  const h = Math.round((mins % 1440) / 60)
  return h ? `${d}d ${h}h` : `${d}d`
}

export function ago(iso: string | null | undefined, now: number): string {
  if (!iso) return "—"
  const mins = Math.round((now - Date.parse(iso)) / 60000)
  if (mins < 1) return "just now"
  if (mins < 60) return `${mins}m ago`
  if (mins < 1440) return `${Math.floor(mins / 60)}h ago`
  return `${Math.floor(mins / 1440)}d ago`
}

const WEEKDAY = new Intl.DateTimeFormat("en-GB", { weekday: "short" })
const HHMM = new Intl.DateTimeFormat("en-GB", { hour: "2-digit", minute: "2-digit", hour12: false })
const DAYMONTH = new Intl.DateTimeFormat("en-GB", { day: "numeric", month: "short" })
const DAYMONTHYEAR = new Intl.DateTimeFormat("en-GB", { day: "numeric", month: "short", year: "numeric" })

export function clock(iso: string | Date): string {
  return HHMM.format(typeof iso === "string" ? new Date(iso) : iso)
}

export function when(iso: string | null | undefined, now: number): string {
  if (!iso) return "—"
  const d = new Date(iso)
  const diffDays = (d.getTime() - now) / 86_400_000
  if (Math.abs(diffDays) < 6.5) return `${WEEKDAY.format(d)} ${HHMM.format(d)}`
  return `${DAYMONTH.format(d)} ${HHMM.format(d)}`
}

export function weekday(d: Date): string {
  return WEEKDAY.format(d)
}

export function dayMonth(iso: string | null | undefined): string {
  if (!iso) return "—"
  return DAYMONTH.format(new Date(iso))
}

/** `9–12 Jan`, `30 Dec – 2 Jan`, or one day. Twelve months apart or more, both years: `5 Jan 2026 – 12 Jan 2027`. */
export function daySpan(from: string, to: string): string {
  const [a, b] = [new Date(from), new Date(to)]
  const months = (b.getFullYear() - a.getFullYear()) * 12 + b.getMonth() - a.getMonth()
  const last = DAYMONTH.format(b)
  if (months === 0) return a.getDate() === b.getDate() ? last : `${a.getDate()}–${last}`
  return months < 12 ? `${DAYMONTH.format(a)} – ${last}` : `${DAYMONTHYEAR.format(a)} – ${DAYMONTHYEAR.format(b)}`
}

/** `9–12 Jan · estimated` */
export function loginEndsText(e: LoginEnds): string {
  return e.estimated ? `${daySpan(e.earliest, e.latest)} · estimated` : daySpan(e.earliest, e.latest)
}

/** Whether it is time to sign in again: a week before the soonest the login may end, as the router counts it. */
export function loginEndsSoon(e: LoginEnds | null | undefined, now: number): boolean {
  return !!e && Date.parse(e.earliest) - now <= 7 * 86_400_000
}

export function accountName(id: string, accounts: Account[] | undefined): string {
  return accounts?.find((a) => a.id === id)?.label || id
}

export function targetName(
  key: string,
  accounts: Account[] | undefined,
  providers: Array<{ id: string; name: string }> | undefined
): string {
  if (key.startsWith("acct:")) return accountName(key.slice(5), accounts)
  if (key.startsWith("api:")) {
    const id = key.slice(4)
    return providers?.find((p) => p.id === id)?.name || id
  }
  return key
}

export function statusLabel(a: Account): string {
  if (!a.enabled) return "Disabled"
  if (a.needs_signin) return "Needs sign-in"
  if (a.validation_required) return "Verify"
  if (a.lock) return a.lock.kind === "hard" ? "Out of quota" : "Cooling down"
  if (a.status === "error") return "Error"
  if (a.status === "pending") return "Pending"
  return "Active"
}

/**
 * Why a Grok account connected straight to xAI gets no requests, which its own checks don't show (they ask its CLI):
 * short for its row, in full for its drawer. Null when nothing is wrong.
 */
export function directProblem(a: Account): { short: string; full: string } | null {
  switch (a.direct_problem) {
    case "cli_too_old":
      return { short: "Grok CLI too old", full: "xAI refuses this version of the Grok CLI. Update it on the router's computer." }
    case "bad_sign_in_file":
      return { short: "Bad sign-in file", full: "The router can't use this account's sign-in file. Turn HTTP OAuth off, or remove the account and add it again." }
    default:
      return null
  }
}

export function remainingOf(a: Account, keyPrefix: string): number | null {
  const b = a.buckets.find((x) => x.key === keyPrefix || x.key.startsWith(`${keyPrefix}:`))
  return b ? clamp(100 - b.used_pct) : null
}

export function isLive(a: Account): boolean {
  return a.enabled && !a.needs_signin && !a.validation_required
}

export function plural(n: number, one: string, many = `${one}s`): string {
  return `${n} ${n === 1 ? one : many}`
}

/** `code` is `PREFIX` or `PREFIX:detail`; returns the detail ("" when bare), or null for another code. */
function codeDetail(code: string, prefix: string): string | null {
  if (code === prefix) return ""
  return code.startsWith(`${prefix}:`) ? code.slice(prefix.length + 1) : null
}

/**
 * Detail of an `INELIGIBLE:` code: a bucket key, or a bare quota family the
 * account reports no window for at all (`claude_gpt` on a Google Workspace
 * Antigravity plan).
 */
function ineligibleLabel(detail: string, provider?: Provider): string {
  // A plan without flagship Gemini lacks Gemini, in the words the plans use.
  if (detail.toLowerCase() === "gemini_argon") return "Gemini"
  const label = bucketLabel(detail, provider)
  return label === detail && !detail.includes(":") ? scopeName(detail) : label
}

export const HEALTH_STATE_WORD: Record<HealthState, string> = {
  healthy: "Healthy",
  unverified: "Unverified",
  suspect: "Suspect",
  broken: "Broken",
}

export const HEALTH_REASON_WORD: Record<HealthReason, string> = {
  NEVER_SERVED: "Never served",
  PERSISTENT_FAILURE: "Stopped serving",
  TENANT_DRAIN: "Whole domain out",
  AUTH: "Needs verification",
  SIGNIN: "Needs sign-in",
  PROBE_FAILED: "Test turn failed",
}

export const PROBE_ERROR_WORD: Record<ProbeErrorClass, string> = {
  quota: "Out of quota",
  auth: "Sign-in problem",
  permission: "No permission",
  tos_suspended: "Suspended",
  model_disabled: "Model unavailable",
  unknown: "Other error",
}

/** Error ledger kinds (`/api/errors`) in plain words. */
export const ERROR_KIND_WORD: Record<string, string> = {
  session_limit: "Session limit",
  all_targets_failed: "All targets failed",
  no_capacity: "No capacity",
  quota_exhausted: "Out of quota",
  credit_exhausted: "Out of credit",
  rate_limit: "Rate limited",
  rate_limited: "Rate limited",
  empty_completion: "Empty reply",
  model_unsupported: "Model unsupported",
  unknown_model: "Unknown model",
  server_error: "Server error",
  overloaded: "Overloaded",
  transient: "Temporary failure",
}

/** An error kind in plain words; a kind this portal doesn't know yet reads as sentence-case words, never raw. */
export function errorKind(kind: string): string {
  const k = kind.trim().toLowerCase()
  const word = Object.hasOwn(ERROR_KIND_WORD, k) ? ERROR_KIND_WORD[k] : undefined
  if (word) return word
  return k.replace(/_/g, " ").replace(/^\w/, (x) => x.toUpperCase())
}

/** A health reason in plain words; a code this portal doesn't know yet is never shown raw. */
export function healthReason(code: string | null | undefined): string | null {
  if (!code) return null
  const c = code.trim().toUpperCase()
  if (Object.hasOwn(HEALTH_REASON_WORD, c)) return HEALTH_REASON_WORD[c as HealthReason]
  return c.replace(/_/g, " ").toLowerCase().replace(/^\w/, (x) => x.toUpperCase())
}

/** `Broken · Never served`; null for a healthy account (nothing to flag). */
export function healthLabel(h: Pick<AccountHealth, "state" | "reason"> | null | undefined): string | null {
  if (!h || h.state === "healthy") return null
  const word = HEALTH_STATE_WORD[h.state] ?? h.state
  const reason = healthReason(h.reason)
  return reason ? `${word} · ${reason}` : word
}

/** A probe's failure class in plain words. */
export function probeError(c: ProbeErrorClass | null | undefined): string {
  return (c && PROBE_ERROR_WORD[c]) || PROBE_ERROR_WORD.unknown
}

/** `1.2 s`, `850 ms`. */
export function latency(ms: number): string {
  return ms >= 1000 ? `${(ms / 1000).toFixed(1)} s` : `${Math.round(ms)} ms`
}

/** The spend-cap fields a $0 cap reads from: an API provider, or one in a route tier or route test. */
type CapFields = { enabled: boolean; daily_cap_usd: number | null; monthly_cap_usd: number | null }

const SPEND_CAP_SKIPS = new Set(["DAILY_SPEND_CAP", "MONTHLY_SPEND_CAP"])

/** Hover text for the Paused tag: the caps at $0, or nothing when none is. */
export function pausedTitle(p: Pick<CapFields, "daily_cap_usd" | "monthly_cap_usd">): string | undefined {
  const caps = [p.daily_cap_usd === 0 ? "Daily cap $0" : "", p.monthly_cap_usd === 0 ? "Monthly cap $0" : ""].filter(Boolean)
  return caps.length ? caps.join(" · ") : undefined
}

/**
 * A $0 cap is always reached and never rolls over, so its spend-cap skip reads Paused, with the caps at $0 as hover
 * text, even when the other cap is the one that tripped. So does a router lock from before the pause (`LOCKED*`), as
 * the router's `route_preview` reads it. Any other skip, a reached non-zero cap or a disabled API keeps `skipReason`.
 */
export function capSkip(p: CapFields | undefined, code: string, provider?: Provider): { text: string; title?: string; paused: boolean } {
  const held = SPEND_CAP_SKIPS.has(code) || code.startsWith("LOCKED")
  const title = p?.enabled && held ? pausedTitle(p) : undefined
  return title ? { text: "Paused", title, paused: true } : { text: skipReason(code, provider), paused: false }
}

/** A skip code in plain words. `provider` is the skipped account's: it names its windows (a Grok `spend_cap` is its month). */
export function skipReason(code: string, provider?: Provider): string {
  // Lock details can hold raw upstream bodies: never shown here.
  // An account the router found broken: `BROKEN:NEVER_SERVED` -> `Broken · Never served`.
  const broken = codeDetail(code, "BROKEN")
  if (broken !== null) return broken ? `Broken · ${healthReason(broken.split(":")[0])}` : "Broken"
  // One wording for a model the plan leaves out, however the router says so.
  if (codeDetail(code, "MODEL_UNSUPPORTED") !== null || codeDetail(code, "PLAN_NOT_INCLUDED") !== null) return "Model not on this plan"
  if (codeDetail(code, "LOCKED:Hard") !== null) return "Out of quota"
  if (codeDetail(code, "LOCKED:Transient") !== null) return "Cooling down"
  const exhausted = codeDetail(code, "EXHAUSTED")
  if (exhausted !== null) return exhausted ? `Out of quota (${bucketLabel(exhausted, provider)})` : "Out of quota"
  const ineligible = codeDetail(code, "INELIGIBLE")
  if (ineligible !== null) return ineligible ? `Not eligible (${ineligibleLabel(ineligible, provider)})` : "Not eligible"
  const map: Record<string, string> = {
    DISABLED: "Disabled",
    BREAKER_OPEN: "Breaker open",
    DAILY_SPEND_CAP: "Daily cap reached",
    MONTHLY_SPEND_CAP: "Monthly cap reached",
    NO_KEYS: "No keys",
    NEEDS_SIGNIN: "Needs sign-in",
    RESTING: "Resting",
    VALIDATION_REQUIRED: "Needs verification",
    UNKNOWN: "Not configured",
  }
  return map[code] ?? code.replace(/_/g, " ").toLowerCase().replace(/^\w/, (c) => c.toUpperCase())
}
