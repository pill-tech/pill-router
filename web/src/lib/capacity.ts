import type {
  Account,
  AccountCapacity,
  AccountState,
  FamilyCapacity,
  OverviewResponse,
  PoolCapacitySnapshot,
  Provider,
  ProviderCapacity,
  QuotaBucket,
  RoutingPriority,
  Runway,
  ScopedCapCapacity,
  StateCounts,
} from "../api/types"
import { PROVIDERS, clamp, clock, pct, providerShort, scopeName, when } from "./format"
import { runwayLabel, runwayState } from "./runway"

/** A snapshot older than this reads as stale. */
export const STALE_MS = 15 * 60_000
/** Mirrors `LOW_USABLE_PCT` in the planner. */
export const LOW_USABLE_PCT = 5

const round1 = (n: number) => Math.round(n * 10) / 10
/** True when `pct()` would print 0%, so a "0% usable" reading never sits beside a nonzero runway. */
export const showsZero = (n: number) => Math.round(n) <= 0

// ------------------------------------------------------------------ state words

export type Glyph = "●" | "◐" | "○" | "⊘"
export type StateTone = "ready" | "waiting" | "spent" | "blocked"

export const STATE_TONE: Record<AccountState, StateTone> = {
  ready: "ready",
  waiting_5h: "waiting",
  week_spent: "spent",
  group_spent: "spent",
  needs_signin: "blocked",
  locked: "blocked",
  disabled: "blocked",
}

export const TONE_GLYPH: Record<StateTone, Glyph> = { ready: "●", waiting: "◐", spent: "○", blocked: "⊘" }

export const STATE_WORD: Record<AccountState, string> = {
  ready: "Ready",
  waiting_5h: "Waiting on 5h",
  week_spent: "Week spent",
  group_spent: "Group spent",
  needs_signin: "Needs sign-in",
  locked: "Locked",
  disabled: "Disabled",
}

export const glyphOf = (s: AccountState): Glyph => TONE_GLYPH[STATE_TONE[s]]

/** States a gate holds an account in: they win over the operator's priority. */
const GATED: ReadonlySet<AccountState> = new Set(["disabled", "needs_signin", "locked"])

/** The account's routing priority; older routers send none (`normal`). */
export const priorityOf = (x: { routing_priority?: RoutingPriority | null }): RoutingPriority => x.routing_priority ?? "normal"

/**
 * Resting: set to rest by its operator and not held back by a gate (disabled, sign-in, lock), as the router
 * counts it. Read from the priority or the `rest` binding, never from `state`, which keeps its quota reading.
 */
export function isResting(a: Pick<AccountCapacity, "state" | "binding" | "routing_priority">): boolean {
  if (GATED.has(a.state)) return false
  return priorityOf(a) === "rest" || a.binding === "rest"
}

/** Plain words for each priority. */
export const PRIORITY_WORD: Record<RoutingPriority, string> = {
  use_first: "Use first",
  normal: "Normal",
  save_for_last: "Save for last",
  rest: "Rest",
}

/** The quiet tag a row carries for a non-normal priority (resting reads in the state column instead). */
export function priorityTag(a: Pick<AccountCapacity, "routing_priority">): string | null {
  const p = priorityOf(a)
  return p === "use_first" || p === "save_for_last" ? PRIORITY_WORD[p] : null
}

/** True when the account's last poll is older than 15 minutes. */
export function isStale(updatedAt: string | null | undefined, now: number): boolean {
  if (!updatedAt) return false
  return now - Date.parse(updatedAt) > STALE_MS
}

/** Why one model group is out on an account: its week is gone, its 5h window is full, or the provider holds it back. */
export type ScopeOut = "spent" | "waiting" | "unavailable"

export function scopeOut(a: AccountCapacity, scope: string): ScopeOut {
  const cap = a.scoped_caps.find((c) => c.scope === scope)
  const fam = a.families.find((f) => f.family === scope)
  if ((cap && cap.left_pct <= 0) || (fam && fam.week_left_pct != null && fam.week_left_pct <= 0)) return "spent"
  const reason = fam?.ineligible_reason ?? cap?.ineligible_reason ?? null
  if (reason?.startsWith("EXHAUSTED:5h") || (fam && fam.short_left_pct != null && fam.short_left_pct <= 0 && (!reason || reason.startsWith("EXHAUSTED")))) return "waiting"
  return "unavailable"
}

/**
 * `Opus spent · Sonnet ready`: only when some model group is out on this account. A group whose week is gone is
 * "spent"; one behind a full 5h window is "waiting" (its week is intact); one the provider holds back with weekly
 * room left is "unavailable".
 */
export function scopeDivergence(a: AccountCapacity): string | null {
  if (a.exhausted_scopes.length === 0) return null
  const exhausted = new Set(a.exhausted_scopes)
  const named = (why: ScopeOut) => [...new Set(a.exhausted_scopes.filter((s) => scopeOut(a, s) === why).map(scopeName))]
  const spentNames = named("spent")
  const waitNames = named("waiting").filter((n) => !spentNames.includes(n))
  const outNames = named("unavailable").filter((n) => !spentNames.includes(n) && !waitNames.includes(n))
  const open = [
    ...a.scoped_caps.filter((c) => !exhausted.has(c.scope) && c.eligible).map((c) => c.scope),
    ...a.families.filter((f) => !exhausted.has(f.family) && f.eligible && (f.week_left_pct ?? 100) > 0).map((f) => f.family),
  ].map(scopeName)
  const head = [
    spentNames.length ? `${spentNames.join(", ")} spent` : null,
    waitNames.length ? `${waitNames.join(", ")} waiting` : null,
    outNames.length ? `${outNames.join(", ")} unavailable` : null,
  ]
    .filter(Boolean)
    .join(" · ")
  const rest = [...new Set(open)]
  // Every group out is no divergence: the state already says so. A resting account serves no group now.
  if (a.state !== "ready" || isResting(a)) return rest.length ? head : null
  return rest.length ? `${head} · ${rest.join(", ")} ready` : `${head} · others ready`
}

/** When the account comes back, as a short time: `14:20` today, `Tue 09:00` later. */
export function backAt(iso: string | null | undefined, now: number): string | null {
  if (!iso) return null
  const t = Date.parse(iso)
  if (t <= now) return null
  const sameDay = new Date(t).toDateString() === new Date(now).toDateString()
  return sameDay ? clock(iso) : when(iso, now)
}

// ------------------------------------------------------------------ capacity grammar

/** Solid (spendable now) and hatched (there, but out of reach now) shares of one bar, 0..100. */
export interface BarFill {
  solid: number
  hatched: number
}

const NO_FILL: BarFill = { solid: 0, hatched: 0 }

/** The 5h bar: what the 5h window holds, solid only where it can be spent now. Null for weekly-only accounts. */
export function shortFill(a: AccountCapacity): BarFill | null {
  if (a.short_left_pct == null) return null
  if (!a.quota_known) return NO_FILL
  const left = clamp(a.short_left_pct)
  // A resting account serves nothing: no solid ink, whatever its windows hold.
  const solid = isResting(a) ? 0 : Math.min(left, clamp(a.usable_now_pct))
  return { solid, hatched: Math.max(0, left - solid) }
}

/**
 * The week bar: solid is spendable now, hatched is weekly room a full 5h window or a gate traps. An account
 * never polled draws no ink: the router reports it as fully usable, but nothing is known yet.
 */
export function weekFill(a: AccountCapacity): BarFill {
  if (!a.quota_known) return NO_FILL
  if (isResting(a)) {
    // Its weekly room is all out of reach: hollow, never solid.
    const room = clamp(a.week_left_pct ?? a.trapped_week_pct)
    return { solid: 0, hatched: room }
  }
  const solid = clamp(a.usable_now_pct)
  const week = a.week_left_pct == null ? solid + a.trapped_week_pct : a.week_left_pct
  return { solid, hatched: Math.max(0, Math.min(clamp(a.trapped_week_pct), clamp(week) - solid)) }
}

export interface Segment {
  account: AccountCapacity
  /** Share of the strip, 0..1, from `tier_weight / total_weight`. */
  share: number
  now: BarFill
  week: BarFill
}

const isGeminiFamily = (f: string) => f === "gemini" || f === "gemini_argon"

/**
 * Whether a polled Antigravity account reporting the families `reported` provably has no quota for `family`.
 * Mirrors the router's `antigravity_family_missing`: nothing is missing before the first poll, flagship Gemini
 * (`gemini_argon`) draws on a reported `gemini` window, and Gemini is never missing on an account that reports
 * no Gemini window at all (a quota summary that hid the group says nothing about it).
 */
export function familyMissing(reported: string[], family: string): boolean {
  const rep = reported.map((r) => r.toLowerCase())
  const fam = family.toLowerCase()
  if (rep.length === 0 || rep.includes(fam)) return false
  if (fam === "gemini_argon" && rep.includes("gemini")) return false
  if (isGeminiFamily(fam) && !rep.some(isGeminiFamily)) return false
  return true
}

/** Whether `a` is a polled Antigravity account with no quota for `group` at all. */
function lacksGroup(a: AccountCapacity, group: string): boolean {
  return a.provider === "antigravity" && familyMissing(a.families.map((f) => f.family), group)
}

/**
 * An account read for one model group (Antigravity family): that family's windows and usable share, as the
 * provider figures read it when the group carries the demand (flagship Gemini read from `gemini` when the account
 * reports no `gemini_argon` window). A disabled, signed-out, locked or resting account keeps nothing usable. An
 * account that provably lacks the group has nothing for it; one that merely does not report it stays as it is.
 */
export function groupView(a: AccountCapacity, group: string): AccountCapacity {
  const g = group.toLowerCase()
  const reported = a.families.map((x) => x.family.toLowerCase())
  const key = g === "gemini_argon" && !reported.includes(g) ? "gemini" : g
  const f = a.families.find((x) => x.family.toLowerCase() === key)
  if (!f) {
    if (!lacksGroup(a, g)) return a
    return { ...a, short_left_pct: null, short_resets_at: null, week_left_pct: 0, week_resets_at: null, usable_now_pct: 0, trapped_week_pct: 0 }
  }
  const gated = isResting(a) || a.state === "disabled" || a.state === "needs_signin" || a.state === "locked"
  const usable = gated ? 0 : clamp(f.usable_now_pct)
  return {
    ...a,
    short_left_pct: f.short_left_pct,
    short_resets_at: f.short_resets_at,
    week_left_pct: f.week_left_pct,
    week_resets_at: f.week_resets_at,
    usable_now_pct: usable,
    trapped_week_pct: gated ? clamp(f.week_left_pct ?? f.trapped_week_pct) : clamp(f.trapped_week_pct),
  }
}

/**
 * Segments of a provider's pool strips: every enabled account, sized by plan weight, in the same order for both
 * strips. With an active group, each account is read for that group ({@link groupView}), and an account that
 * provably lacks it (a Workspace plan under Claude + GPT demand) is left out, as the router's pool figures leave it.
 */
export function poolSegments(accounts: AccountCapacity[], activeGroup?: string | null): Segment[] {
  const on = accounts
    .filter((a) => a.enabled && !(activeGroup && lacksGroup(a, activeGroup)))
    .map((a) => (activeGroup ? groupView(a, activeGroup) : a))
  const total = on.reduce((s, a) => s + a.tier_weight, 0)
  if (total <= 0) return []
  return on.map((a) => ({
    account: a,
    share: a.tier_weight / total,
    now: shortFill(a) ?? (!a.quota_known ? NO_FILL : isResting(a) ? { solid: 0, hatched: clamp(a.week_left_pct ?? a.trapped_week_pct) } : { solid: clamp(a.usable_now_pct), hatched: 0 }),
    week: weekFill(a),
  }))
}

// ------------------------------------------------------------------ client-side capacity (older routers, demo)

const future = (iso: string | null | undefined, now: number) => (iso && Date.parse(iso) > now ? iso : null)

function readBucket(b: QuotaBucket | undefined, now: number): { left: number | null; resets: string | null } {
  if (!b) return { left: null, resets: null }
  const resets = b.resets_at
  if (resets && Date.parse(resets) <= now) return { left: 100, resets: null }
  return { left: clamp(100 - b.used_pct), resets }
}

/** Mirrors the planner's `nominal_tier_weight`. */
export function tierWeight(tier: string): number {
  const t = tier.trim().toLowerCase().replace(/-/g, "_")
  const known: Record<string, number> = {
    free: 0.2,
    free_tier: 0.2,
    "": 1,
    pro: 1,
    plus: 1,
    standard: 1,
    individual: 1,
    g1_pro_tier: 1,
    g1_pro: 1,
    ws_gemini_teams_standard_tier: 1,
    ws_gemini_teams_standard: 1,
    team: 1.5,
    business: 2,
    enterprise: 2,
    max_5x: 5,
    max5x: 5,
    max: 5,
    promax: 5,
    pro_max: 5,
    max_20x: 20,
    max20x: 20,
    ultra: 10,
    g1_ultra_tier: 10,
    g1_ultra: 10,
    ai_ultra: 10,
    ws_gemini_teams_premium_tier: 10,
    ws_gemini_teams_premium: 10,
  }
  if (Object.hasOwn(known, t)) return known[t]!
  const n = Number(t.replace(/x$/, "").split("_").pop())
  return Number.isFinite(n) && n > 0 ? n : 1
}

/**
 * Truthful capacity of one account from its buckets, like the router's snapshot: usable now is bounded by
 * every window (never an average), and weekly room behind a full 5h window counts as trapped.
 */
export function deriveAccountCapacity(a: Account, now: number, routeRank: number | null = null): AccountCapacity {
  const general = (kind: string) => a.buckets.find((b) => b.key === kind)
  const fams = new Map<string, { five?: QuotaBucket; week?: QuotaBucket }>()
  for (const b of a.buckets) {
    const [kind, scope = ""] = b.key.split(":")
    if (kind === "family_five_hour" || kind === "family_seven_day") {
      const f = fams.get(scope) ?? {}
      if (kind === "family_five_hour") f.five = b
      else f.week = b
      fams.set(scope, f)
    }
  }
  const families: FamilyCapacity[] = [...fams.entries()].map(([family, f]) => {
    const s = readBucket(f.five, now)
    const w = readBucket(f.week, now)
    const usable = Math.min(s.left ?? 100, w.left ?? 100)
    const flagged = [f.five, f.week].find((b) => b && b.eligible === false)
    return {
      family,
      short_left_pct: s.left,
      short_resets_at: s.resets,
      week_left_pct: w.left,
      week_resets_at: w.resets,
      usable_now_pct: round1(usable),
      trapped_week_pct: round1(w.left == null ? 0 : Math.max(0, w.left - usable)),
      eligible: !flagged,
      ineligible_reason: flagged ? (flagged.ineligible_reason ?? "INELIGIBLE") : null,
    }
  })
  const scoped_caps: ScopedCapCapacity[] = a.buckets
    .filter((b) => b.key.startsWith("scoped_weekly:"))
    .map((b) => {
      const r = readBucket(b, now)
      const exhausted = (r.left ?? 100) <= 0
      return {
        scope: b.key.slice("scoped_weekly:".length),
        left_pct: round1(r.left ?? 100),
        resets_at: r.resets,
        independent: !!b.independent,
        eligible: b.eligible !== false && !exhausted,
        ineligible_reason: b.eligible === false ? (b.ineligible_reason ?? "INELIGIBLE") : exhausted ? "EXHAUSTED" : null,
      }
    })
  const exhausted_scopes = [
    ...scoped_caps.filter((c) => !c.eligible).map((c) => c.scope),
    ...families.filter((f) => !f.eligible || (f.week_left_pct ?? 100) <= 0).map((f) => f.family),
  ]

  let shortLeft: number | null
  let shortResets: string | null
  let weekLeft: number | null
  let weekResets: string | null
  let usable: number
  let state: AccountState = "ready"
  let unlockAt: string | null = null
  let unlockAdds = 0
  let binding: string | null = null
  if (families.length > 0) {
    const mean = (xs: Array<number | null>) => {
      const v = xs.filter((x): x is number => x != null)
      return v.length ? v.reduce((s, x) => s + x, 0) / v.length : null
    }
    const soonest = (xs: Array<string | null>) => xs.filter((x): x is string => !!x).sort()[0] ?? null
    shortLeft = mean(families.map((f) => f.short_left_pct))
    weekLeft = mean(families.map((f) => f.week_left_pct))
    shortResets = soonest(families.map((f) => f.short_resets_at))
    weekResets = soonest(families.map((f) => f.week_resets_at))
    usable = families.reduce((s, f) => s + (f.eligible ? f.usable_now_pct : 0), 0) / families.length
    // The window bounding the tightest family, named as the router names it (families in name order, the 5h
    // window only when it holds less than the week): a weekly-only family is bound by its week.
    const familyUsable = (f: FamilyCapacity) => (f.eligible ? f.usable_now_pct : 0)
    const tightest = [...families]
      .sort((x, y) => (x.family < y.family ? -1 : x.family > y.family ? 1 : 0))
      .reduce<FamilyCapacity | null>((t, f) => (t && familyUsable(t) <= familyUsable(f) ? t : f), null)
    if (tightest) {
      const five = (tightest.short_left_pct ?? 100) < (tightest.week_left_pct ?? 100)
      binding = `${five ? "family_five_hour" : "family_seven_day"}:${tightest.family}`
    }
    const room = (f: FamilyCapacity) => (f.week_left_pct ?? 100) > 0
    if (families.every((f) => !room(f))) {
      state = "week_spent"
      unlockAt = weekResets
      unlockAdds = (100 * families.filter((f) => f.week_resets_at === weekResets).length) / families.length
    } else if (families.every((f) => !f.eligible || !room(f)) && families.some((f) => !f.eligible && room(f))) {
      state = "group_spent"
    } else if (families.every((f) => f.usable_now_pct <= 0 || !f.eligible)) {
      state = "waiting_5h"
      const next = families.filter((f) => f.eligible && room(f) && f.short_resets_at).sort((x, y) => Date.parse(x.short_resets_at!) - Date.parse(y.short_resets_at!))[0]
      if (next) {
        unlockAt = next.short_resets_at
        unlockAdds = (next.week_left_pct ?? 100) / families.length
      }
    }
  } else {
    const s = readBucket(general("five_hour"), now)
    const w = readBucket(general("seven_day"), now)
    const sp = readBucket(general("spend_cap"), now)
    shortLeft = s.left
    shortResets = s.resets
    weekLeft = w.left
    weekResets = w.resets
    usable = Math.min(s.left ?? 100, w.left ?? 100, sp.left ?? 100)
    binding = s.left == null && w.left == null ? null : s.left != null && (w.left == null || s.left < w.left) ? "five_hour" : "seven_day"
    if (sp.left != null && sp.left < Math.min(s.left ?? 100, w.left ?? 100)) binding = "spend_cap"
    if ((w.left ?? 100) <= 0 || (sp.left ?? 100) <= 0) {
      state = "week_spent"
      unlockAt = (w.left ?? 100) <= 0 ? w.resets : sp.resets
      unlockAdds = 100
    } else if ((s.left ?? 100) <= 0) {
      state = "waiting_5h"
      unlockAt = s.resets
      unlockAdds = Math.min(100, w.left ?? 100, sp.left ?? 100)
    }
  }
  let trapped = weekLeft == null ? 0 : Math.max(0, weekLeft - usable)

  const lockUntil = a.lock && Date.parse(a.lock.until) > now ? a.lock.until : null
  const gate: AccountState | null = !a.enabled ? "disabled" : a.needs_signin || a.validation_required ? "needs_signin" : lockUntil ? "locked" : null
  if (gate) {
    if (gate === "locked") {
      binding = "lock"
      unlockAt = lockUntil
      unlockAdds = usable
    } else {
      binding = null
      unlockAt = null
      unlockAdds = 0
    }
    state = gate
    trapped = a.enabled ? (weekLeft ?? 0) : 0
    usable = 0
  }
  // Set to rest (and no gate wins): serves nothing now, its weekly room is trapped, it never unlocks on its own.
  const resting = !gate && (a.routing_priority ?? "normal") === "rest"
  if (resting) {
    usable = 0
    trapped = weekLeft ?? 0
    binding = "rest"
    unlockAt = null
    unlockAdds = 0
  }
  const quotaKnown = a.buckets.length > 0
  if (!quotaKnown && !gate) {
    usable = 0
    trapped = 0
  }
  const u = round1(clamp(usable))
  const unlock = future(unlockAt, now)
  return {
    account_id: a.id,
    label: a.label.trim() || a.id,
    provider: a.provider,
    plan_tier: a.plan_tier.trim(),
    enabled: a.enabled,
    tier_weight: tierWeight(a.plan_tier),
    calibrated: false,
    calibration_source: "nominal",
    quota_known: quotaKnown,
    state,
    low: !resting && state === "ready" && quotaKnown && u > 0 && u <= LOW_USABLE_PCT,
    binding,
    short_left_pct: shortLeft == null ? null : round1(shortLeft),
    short_resets_at: shortResets,
    week_left_pct: weekLeft == null ? null : round1(weekLeft),
    week_resets_at: weekResets,
    usable_now_pct: u,
    trapped_week_pct: round1(clamp(trapped)),
    unlock_at: unlock,
    unlock_adds_pct: unlock ? round1(clamp(unlockAdds)) : 0,
    route_rank: resting ? null : routeRank,
    routing_priority: a.routing_priority ?? "normal",
    scoped_caps,
    families,
    exhausted_scopes,
    updated_at: a.last_checked_at,
  }
}

/** Counts per state, as the router counts them: a resting account counts under `resting`, not its quota state. */
export function stateCounts(accounts: AccountCapacity[]): StateCounts {
  const c: StateCounts = { total: 0, enabled: 0, ready: 0, low: 0, waiting_5h: 0, week_spent: 0, group_spent: 0, locked: 0, needs_signin: 0, disabled: 0, resting: 0 }
  for (const a of accounts) {
    c.total++
    if (a.enabled) c.enabled++
    if (a.low) c.low++
    if (isResting(a)) c.resting = (c.resting ?? 0) + 1
    else c[a.state]++
  }
  return c
}

/** Tier-weighted pool of one provider, as the router computes it. */
export function deriveProviderCapacity(provider: Provider, accounts: AccountCapacity[], runway?: Runway): ProviderCapacity {
  const mine = accounts.filter((a) => a.provider === provider)
  const on = mine.filter((a) => a.enabled)
  const total = on.reduce((s, a) => s + a.tier_weight, 0)
  const usable = total > 0 ? on.reduce((s, a) => s + a.tier_weight * a.usable_now_pct, 0) / total : 0
  const week = total > 0 ? on.reduce((s, a) => s + a.tier_weight * (a.week_left_pct ?? a.usable_now_pct), 0) / total : 0
  const next = on
    .filter((a) => a.unlock_at && a.unlock_adds_pct > 0)
    .sort((x, y) => Date.parse(x.unlock_at!) - Date.parse(y.unlock_at!))[0]
  return {
    provider,
    total_weight: total,
    usable_now_pct: round1(usable),
    week_left_pct: round1(week),
    trapped_week_pct: round1(Math.max(0, week - usable)),
    counts: stateCounts(mine),
    next_unlock: next
      ? {
          at: next.unlock_at!,
          account_id: next.account_id,
          account_label: next.label,
          kind: next.state,
          adds_account_pct: next.unlock_adds_pct,
          adds_pool_pct: total > 0 ? round1((next.unlock_adds_pct * next.tier_weight) / total) : 0,
        }
      : null,
    calibrated: on.length > 0 && on.every((a) => a.calibrated),
    calibration_source: on.every((a) => a.calibration_source === "measured") && on.length > 0 ? "measured" : "nominal",
    dry_at: runway?.runs_dry_at ?? null,
    dry_at_with_resets: runway?.runs_dry_at_with_resets ?? null,
    days_runway: runway ? runway.days_runway : null,
    days_runway_with_resets: runway ? runway.days_runway_with_resets : null,
    has_demand: runway?.has_demand ?? false,
    model_groups: [],
  }
}

export function deriveSnapshot(accounts: Account[], runway: Runway[], now: number): PoolCapacitySnapshot {
  const caps = accounts.map((a) => deriveAccountCapacity(a, now))
  const providers = providerOrder(caps.map((a) => a.provider)).map((p) =>
    deriveProviderCapacity(
      p,
      caps,
      runway.find((r) => r.provider === p),
    ),
  )
  return { generated_at: new Date(now).toISOString(), providers, accounts: caps }
}

/** Known providers in their usual order, then any others. */
export function providerOrder(list: Provider[]): Provider[] {
  const known = PROVIDERS.filter((p) => list.includes(p))
  return [...known, ...[...new Set(list)].filter((p) => !PROVIDERS.includes(p))]
}

/** The router's snapshot when it sends one, else the same numbers worked out here from the accounts. */
export function snapshotOf(ov: OverviewResponse, now: number): PoolCapacitySnapshot {
  if (ov.capacity && Array.isArray(ov.capacity.accounts)) return ov.capacity
  return deriveSnapshot(ov.accounts, ov.summary.runway, now)
}

/** The gate an account's own flags put it behind, if any. */
function gateOf(a: Account): AccountState | null {
  if (!a.enabled) return "disabled"
  if (a.needs_signin || a.validation_required) return "needs_signin"
  return null
}

/**
 * Capacity of each account: the snapshot's entry while it agrees with the account's own flags (a sign-in or
 * a switch can land before the next snapshot), otherwise one worked out from the account.
 */
export function capacityFor(accounts: Account[], snapshot: PoolCapacitySnapshot | null | undefined, now: number): Map<string, AccountCapacity> {
  const out = new Map<string, AccountCapacity>()
  for (const a of accounts) {
    const c = snapshot?.accounts.find((x) => x.account_id === a.id)
    const gate = gateOf(a)
    // A priority change lands before the next snapshot too.
    const samePriority = !c || a.routing_priority === undefined || priorityOf(c) === a.routing_priority
    const agrees = c && samePriority && c.enabled === a.enabled && (gate === null ? c.state !== "disabled" && c.state !== "needs_signin" : c.state === gate)
    out.set(a.id, agrees ? c : deriveAccountCapacity(a, now))
  }
  return out
}

// ------------------------------------------------------------------ wall mode

export type WallKey = "ready" | "waiting" | "spent" | "resting" | "blocked" | "disabled"

export interface WallSection {
  key: WallKey
  title: string
  accounts: AccountCapacity[]
  /** Soonest time an account in this section comes back. */
  soonest: string | null
  /** Every section starts collapsed, showing only its title, count and soonest return. */
  open: boolean
}

const WALL_TITLE: Record<WallKey, string> = {
  ready: "Ready",
  waiting: "Waiting",
  spent: "Week spent",
  resting: "Resting",
  blocked: "Needs sign-in or locked",
  disabled: "Disabled",
}

export function wallSections(accounts: AccountCapacity[], now: number): WallSection[] {
  // Disabled accounts are switched off, not failing: they get their own group, never "Needs sign-in or locked".
  // Resting accounts never sit under Ready: they take no requests.
  const keyOf = (a: AccountCapacity): WallKey => (a.state === "disabled" ? "disabled" : isResting(a) ? "resting" : STATE_TONE[a.state])
  return (["ready", "waiting", "spent", "resting", "blocked", "disabled"] as WallKey[])
    .map((key) => {
      const list = accounts.filter((a) => keyOf(a) === key)
      // A disabled account stays off until someone turns it on: it never comes back on a timer.
      const soon =
        key === "disabled"
          ? null
          : (list
              .map((a) => a.unlock_at)
              .filter((t): t is string => !!t && Date.parse(t) > now)
              .sort()[0] ?? null)
      return { key, title: WALL_TITLE[key], accounts: list, soonest: soon, open: false }
    })
    .filter((s) => s.accounts.length > 0)
}

// ------------------------------------------------------------------ headline

export interface Lead {
  /** The provider the headline is about. */
  provider: ProviderCapacity
  /** The figure in Signal. */
  hit: string
  rest: string
  /** Secondary per-provider figures under the headline, each with its display label. */
  others: Array<{ provider: Provider; label: string; text: string }>
}

/** "Claude", or "Antigravity (Gemini)" when one model group carries the provider's demand. */
export function providerLabel(p: Pick<ProviderCapacity, "provider" | "active_group">): string {
  const name = providerShort[p.provider] ?? p.provider
  return p.active_group ? `${name} (${scopeName(p.active_group)})` : name
}

function runwayTail(r: Runway | undefined): string {
  if (!r) return ""
  switch (runwayState(r)) {
    case "depletes":
      return `, ${runwayLabel(r)} left`
    case "covers":
      return `, covers ${runwayLabel(r)}`
    case "idle":
      return ", no recent usage"
  }
}

function providerFigure(p: ProviderCapacity, runway: Runway | undefined, now: number): string {
  if (showsZero(p.usable_now_pct)) {
    const back = p.next_unlock ? backAt(p.next_unlock.at, now) : null
    return back ? `0% until ${back}` : "0% usable"
  }
  const r = runway ? runwayLabel(runway) : null
  return r ? `${pct(p.usable_now_pct)} · ${r}` : pct(p.usable_now_pct)
}

/**
 * The overview's one-line answer. A provider with nothing spendable leads with `0% Claude usable until 14:20`
 * (never an average); otherwise the provider that runs dry first leads with what is usable now and its runway.
 */
export function leadSentence(snapshot: PoolCapacitySnapshot, runway: Runway[], now: number): Lead | null {
  const live = snapshot.providers.filter((p) => p.counts.enabled > 0)
  if (live.length === 0) return null
  const zero = live.filter((p) => showsZero(p.usable_now_pct))
  const rw = (p: Provider) => runway.find((r) => r.provider === p)
  let lead: ProviderCapacity
  let hit: string
  let rest: string
  if (zero.length > 0) {
    // The biggest pool with nothing spendable leads.
    lead = [...zero].sort((a, b) => b.total_weight - a.total_weight)[0]!
    hit = "0%"
    const back = lead.next_unlock ? backAt(lead.next_unlock.at, now) : null
    rest = back ? `${providerLabel(lead)} usable until ${back}` : `${providerLabel(lead)} usable, nothing unlocks soon`
  } else {
    const order = (p: ProviderCapacity) => {
      const r = rw(p.provider)
      if (!r) return [2, 0] as const
      const s = runwayState(r)
      return [s === "depletes" ? 0 : s === "covers" ? 1 : 2, r.days_runway] as const
    }
    lead = [...live].sort((a, b) => {
      const [sa, da] = order(a)
      const [sb, db] = order(b)
      return sa - sb || da - db || a.usable_now_pct - b.usable_now_pct
    })[0]!
    hit = pct(lead.usable_now_pct)
    rest = `of ${providerLabel(lead)} usable now${runwayTail(rw(lead.provider))}`
  }
  const others = live.filter((p) => p !== lead).map((p) => ({ provider: p.provider, label: providerLabel(p), text: providerFigure(p, rw(p.provider), now) }))
  return { provider: lead, hit, rest, others }
}

export function soonestUnlock(snapshot: PoolCapacitySnapshot, now: number) {
  return (
    snapshot.providers
      .flatMap((p) => (p.next_unlock && Date.parse(p.next_unlock.at) > now ? [{ ...p.next_unlock, provider: p.provider }] : []))
      .sort((a, b) => Date.parse(a.at) - Date.parse(b.at))[0] ?? null
  )
}

/**
 * The unlock the overview's strip shows beside the lead's "usable now": the lead provider's own next unlock while
 * it has nothing usable (that is the answer to "when can I work again"), else the soonest across providers.
 * `other` is true when the unlock belongs to another provider than the lead, so its scope must be named.
 */
export function stripUnlock(snapshot: PoolCapacitySnapshot, lead: ProviderCapacity | null, now: number) {
  const own = lead?.next_unlock && Date.parse(lead.next_unlock.at) > now ? { ...lead.next_unlock, provider: lead.provider } : null
  const u = lead && showsZero(lead.usable_now_pct) && own ? own : soonestUnlock(snapshot, now)
  return u ? { ...u, other: !!lead && u.provider !== lead.provider } : null
}
