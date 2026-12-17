import { useState, type ReactNode } from "react"
import { Collapsible, CollapsiblePanel, CollapsibleTrigger } from "@ui-sdk/react/collapsible"
import type { Account, AccountCapacity, AccountHealth, AccountState, HealthState, Provider, ProviderCapacity } from "../api/types"
import {
  STATE_TONE,
  STATE_WORD,
  backAt,
  glyphOf,
  healthCap,
  isExcluded,
  isResting,
  isStale,
  laneSegments,
  poolQuotaKnown,
  poolSegments,
  priorityTag,
  providerDomId,
  providerLabel,
  scopeDivergence,
  shortFill,
  wallSections,
  weekFill,
  type BarFill,
} from "../lib/capacity"
import { HEALTH_STATE_WORD, ago, healthLabel, pct, plural, providerName } from "../lib/format"
import { Icon } from "./Icon"
import { Button, Seg } from "./ui"

// ------------------------------------------------------------------ bars

/**
 * One capacity bar. Solid ink is spendable now, the hatched outline is quota that exists but is out of reach,
 * the track is spent. With nothing spendable there is no solid element at all.
 */
export function CapBar({ fill, size, label }: { fill: BarFill; size: "now" | "week"; label?: string }) {
  const solid = Math.max(0, Math.min(100, fill.solid))
  const hatched = Math.max(0, Math.min(100 - solid, fill.hatched))
  return (
    <span className={`cap cap-${size}`} role={label ? "img" : undefined} aria-label={label} aria-hidden={label ? undefined : true}>
      {solid > 0 ? <i className="cap-s" style={{ width: `${solid}%` }} /> : null}
      {hatched > 0 ? <i className="cap-h" style={{ left: `${solid}%`, width: `${hatched}%` }} /> : null}
    </span>
  )
}

function fillLabel(what: string, f: BarFill): string {
  const parts = [`${pct(f.solid)} usable`]
  if (f.hatched >= 0.5) parts.push(`${pct(f.hatched)} trapped`)
  return `${what}: ${parts.join(", ")}`
}

/**
 * Both pool strips of a provider: one segment per enabled account, sized by plan weight, so account N lines up
 * across both. A lane draws only the accounts that report quota for it, read for it, as its pool figures count them.
 */
export function PoolStrips({ accounts, provider, activeGroup, group }: { accounts: AccountCapacity[]; provider: Provider; activeGroup?: string | null; group?: string | null }) {
  const segs = group ? laneSegments(accounts, { provider, group }) : poolSegments(accounts, activeGroup)
  if (segs.length === 0) return null
  const weeklyOnly = segs.every((s) => s.account.short_left_pct == null)
  const strip = (kind: "now" | "week") => (
    <div className={`strip-seg strip-${kind}`} aria-hidden="true">
      {segs.map((s) => (
        <span key={s.account.account_id} className="seg" style={{ flexGrow: s.share }} data-account={s.account.account_id}>
          <CapBar fill={kind === "now" ? s.now : s.week} size={kind} />
        </span>
      ))}
    </div>
  )
  return (
    <div className="pool" role="group" aria-label={`${providerLabel({ provider, active_group: activeGroup, group }, true)} pool by account`}>
      {weeklyOnly ? null : (
        <div className="pool-row">
          <span className="pool-k">Now</span>
          {strip("now")}
        </div>
      )}
      <div className="pool-row">
        <span className="pool-k">Week</span>
        {strip("week")}
      </div>
    </div>
  )
}

// ------------------------------------------------------------------ state

/**
 * The state word of an account. An excluded account reads `⊘ Excluded` and a resting one `⊘ Resting`, both in the
 * muted ink, never Signal (the health chip carries why it is excluded).
 */
export function StateMark({ state, low, resting, excluded }: { state: AccountState; low?: boolean; resting?: boolean; excluded?: boolean }) {
  if (excluded)
    return (
      <span className="st st-rest">
        <span className="st-g" aria-hidden="true">
          ⊘
        </span>
        Excluded
      </span>
    )
  if (resting)
    return (
      <span className="st st-rest">
        <span className="st-g" aria-hidden="true">
          ⊘
        </span>
        Resting
      </span>
    )
  const tone = STATE_TONE[state]
  return (
    <span className={state === "needs_signin" ? `st st-${tone} st-crit` : `st st-${tone}`}>
      <span className="st-g" aria-hidden="true">
        {glyphOf(state)}
      </span>
      {STATE_WORD[state]}
      {low && state === "ready" ? <span className="st-q">Low</span> : null}
    </span>
  )
}

// ------------------------------------------------------------------ health

/** Broken takes the critical chip, Suspect the ink outline, Unverified the quiet one. */
export const HEALTH_TAG: Record<HealthState, string> = {
  broken: "tag tag-crit",
  suspect: "tag tag-line",
  unverified: "tag tag-mu",
  healthy: "tag tag-mu",
}

/** `Broken · Never served` as one chip. Nothing for a healthy account. */
export function HealthChip({ health, reason = true }: { health: AccountHealth | null | undefined; reason?: boolean }) {
  if (!health || health.state === "healthy") return null
  const text = reason ? healthLabel(health) : HEALTH_STATE_WORD[health.state]
  return <span className={`${HEALTH_TAG[health.state] ?? "tag tag-mu"} a-health`}>{text}</span>
}

// ------------------------------------------------------------------ account rows

export interface RowAction {
  label: string
  /** Accessible name when rows share the same visible text. */
  aria?: string
  onClick: () => void
  primary?: boolean
}

export interface AccountRowProps {
  cap: AccountCapacity
  account?: Account
  now: number
  isNext?: boolean
  onOpen: (id: string) => void
  action?: RowAction | null
}

/** One account as a flat 4-column ledger row: who, twin bars, state, one action. */
export function AccountRow({ cap: raw, account, now, isNext, onOpen, action }: AccountRowProps) {
  // Excluded by account health whichever of the capacity and the account says so: nothing usable, never Ready.
  const cap = healthCap(raw, account)
  const name = account ? account.label || account.id : cap.label || cap.account_id
  const short = shortFill(cap)
  const week = weekFill(cap)
  const stale = isStale(cap.updated_at, now)
  const back = backAt(cap.unlock_at, now)
  const split = scopeDivergence(cap)
  const excluded = isExcluded(cap)
  const resting = isResting(cap)
  const tone = excluded ? "excluded" : resting ? "resting" : STATE_TONE[cap.state]
  const plan = planName(cap.plan_tier || account?.plan_tier, account?.plan_tier_pending === true)
  const prio = priorityTag(cap)
  // An account routing leaves out never carries Next, whatever its quota says.
  const left = excluded || account?.account_health?.excluded === true
  return (
    <div className={stale ? "arow2 is-stale" : "arow2"} data-account={cap.account_id}>
      <div className="a-id">
        <button type="button" className="a-open" onClick={() => onOpen(cap.account_id)} aria-label={`${name} details`}>
          <b>{name}</b>
        </button>
        <span className="a-tags">
          {plan ? <span className="a-plan">{plan}</span> : null}
          {isNext && !resting && !left ? <span className="tag tag-line a-next">Next</span> : null}
          {prio ? <span className="tag tag-mu a-prio">{prio}</span> : null}
          <HealthChip health={account?.account_health} />
        </span>
      </div>
      <div className="a-bars">
        {short ? (
          <span className="a-bar">
            <span className="a-k">5h</span>
            <CapBar fill={short} size="now" label={fillLabel(`${name} 5 hour`, short)} />
            <span className="a-v num">{cap.short_left_pct == null ? "—" : pct(cap.short_left_pct)}</span>
          </span>
        ) : null}
        <span className="a-bar">
          <span className="a-k">Week</span>
          <CapBar fill={week} size="week" label={cap.quota_known ? fillLabel(`${name} week`, week) : `${name} week: ${cap.updated_at ? "quota not reported" : "not checked yet"}`} />
          <span className="a-v num">{!cap.quota_known ? "—" : cap.week_left_pct == null ? pct(cap.usable_now_pct) : pct(cap.week_left_pct)}</span>
        </span>
      </div>
      <div className="a-st">
        <StateMark state={cap.state} low={cap.low} resting={resting} excluded={excluded} />
        {back && tone !== "ready" && !resting && !excluded ? <span className="a-sub num">back {back}</span> : null}
        {split ? <span className="a-sub">{split}</span> : null}
        {!cap.quota_known && (tone !== "blocked" || (cap.state === "locked" && !!cap.updated_at)) ? <span className="a-sub">{cap.updated_at ? "Quota not reported" : "Not checked yet"}</span> : null}
        {stale ? <span className="a-sub a-stale">Checked {ago(cap.updated_at, now)}</span> : null}
      </div>
      <div className="a-act">
        {action ? (
          <Button className={action.primary ? "btn btn-sm btn-inv" : "btn btn-sm"} aria-label={action.aria} onClick={action.onClick}>
            {action.label}
          </Button>
        ) : null}
      </div>
    </div>
  )
}

/** Plan names Google reports as internal ids, in the words its plans are sold under. */
const PLAN_NAMES: Record<string, string> = {
  ws_gemini_teams_premium_tier: "Team Premium",
  ws_gemini_teams_premium: "Team Premium",
  ws_gemini_teams_standard_tier: "Team Standard",
  ws_gemini_teams_standard: "Team Standard",
  g1_ultra_tier: "AI Ultra",
  g1_ultra: "AI Ultra",
  ai_ultra: "AI Ultra",
  ultra: "AI Ultra",
  g1_pro_tier: "AI Pro",
  g1_pro: "AI Pro",
  free_tier: "Free",
  free: "Free",
  standard_tier: "Standard",
}

/** Whether a plan reads as no paid plan (blank or free). */
function isFreePlan(tier: string): boolean {
  const t = tier.trim().toLowerCase().replace(/-/g, "_")
  return t === "" || t === "free" || t === "free_tier"
}

/** `max_20x` -> `Max 20x`, `ws-gemini-teams-premium-tier` -> `Team Premium`; `Pending` while a new plan is still being read. */
export function planName(tier: string | null | undefined, pending = false): string {
  const t = (tier ?? "").trim()
  if (pending && isFreePlan(t)) return "Pending"
  if (!t) return ""
  const key = t.toLowerCase().replace(/-/g, "_")
  if (Object.hasOwn(PLAN_NAMES, key)) return PLAN_NAMES[key]!
  return t
    .replace(/[_-]+/g, " ")
    .replace(/\b(\d+)\s*x\b/gi, "$1x")
    .replace(/^\w/, (c) => c.toUpperCase())
}

/** Display names for one plan or several joined with ", " (a drained domain's seats), each once. */
export function plansName(tiers: string | null | undefined): string {
  const names = (tiers ?? "").split(",").map((t) => planName(t))
  return [...new Set(names.filter(Boolean))].join(", ")
}

export interface AccountListProps {
  provider: Provider
  /** The pool's display name, when it is not the provider's (an Antigravity lane). */
  name?: string
  caps: AccountCapacity[]
  accounts?: Map<string, Account>
  now: number
  nextId?: string | null
  onOpen: (id: string) => void
  actionFor: (cap: AccountCapacity) => RowAction | null
}

/** A provider's accounts: grouped by state (Wall, every group collapsed) or flat rows (List). */
export function AccountList({ provider, name: poolName, caps, accounts, now, nextId, onOpen, actionFor }: AccountListProps) {
  const [mode, setMode] = useState<"wall" | "list">("wall")
  const row = (c: AccountCapacity) => (
    <AccountRow
      key={c.account_id}
      cap={c}
      account={accounts?.get(c.account_id)}
      now={now}
      isNext={nextId ? c.account_id === nextId : c.route_rank === 0}
      onOpen={onOpen}
      action={actionFor(c)}
    />
  )
  const name = poolName ?? providerName[provider] ?? provider
  return (
    <div className="alist">
      <div className="alist-ctl">
        <Seg
          label={`${name} layout`}
          size="sm"
          value={mode}
          onChange={setMode}
          items={[
            { value: "wall", label: "Wall" },
            { value: "list", label: "List" },
          ]}
        />
      </div>
      {mode === "wall" ? (
        <div className="wall">
          {wallSections(caps, now).map((s) => (
            <WallGroup key={s.key} title={s.title} count={s.accounts.length} soonest={s.soonest ? backAt(s.soonest, now) : null} defaultOpen={s.open} label={`${name} ${s.title}`}>
              {s.accounts.map(row)}
            </WallGroup>
          ))}
        </div>
      ) : (
        <div className="arows">{caps.map(row)}</div>
      )}
    </div>
  )
}

function WallGroup({
  title,
  count,
  soonest,
  defaultOpen,
  label,
  children,
}: {
  title: string
  count: number
  soonest: string | null
  defaultOpen: boolean
  label: string
  children: ReactNode
}) {
  return (
    <Collapsible className="wgroup" defaultOpen={defaultOpen}>
      <h4 className="wgroup-h">
        <CollapsibleTrigger className="disc" aria-label={`${label}, ${plural(count, "account")}${soonest ? `, first back ${soonest}` : ""}`}>
          <Icon name="down" size="sm" />
          <span className="nm">{title}</span>
          <span className="mu num">{count}</span>
          {soonest ? <span className="mu num wgroup-soon">first back {soonest}</span> : null}
        </CollapsibleTrigger>
      </h4>
      <CollapsiblePanel className="arows">{children}</CollapsiblePanel>
    </Collapsible>
  )
}

// ------------------------------------------------------------------ provider block

function countsLine(p: ProviderCapacity): string {
  const c = p.counts
  const parts = [`${c.ready} ready`]
  if (c.waiting_5h) parts.push(`${c.waiting_5h} waiting`)
  if (c.week_spent + c.group_spent) parts.push(`${c.week_spent + c.group_spent} spent`)
  if (c.resting) parts.push(`${c.resting} resting`)
  if (c.excluded) parts.push(`${c.excluded} excluded`)
  if (c.needs_signin + c.locked) parts.push(`${c.needs_signin + c.locked} blocked`)
  if (c.disabled) parts.push(`${c.disabled} disabled`)
  if (p.unmetered_accounts) parts.push(`${p.unmetered_accounts} unmetered`)
  return parts.join(" · ")
}

/**
 * Provider header: truthful pool figures, state counts and both aligned pool strips (read for the lane, or the active
 * group on older routers). A lane with no quota reported shows no figures.
 */
export function ProviderHead({ cap, accounts, headingLevel = 3, end }: { cap: ProviderCapacity; accounts: AccountCapacity[]; headingLevel?: 2 | 3; end?: ReactNode }) {
  const H = headingLevel === 2 ? "h2" : "h3"
  const known = poolQuotaKnown(cap)
  return (
    <div className="phead">
      <div className="phead-t">
        <H id={providerDomId(cap)}>{providerLabel(cap, true)}</H>
        <span className="mu num">{countsLine(cap)}</span>
        {end ? <span className="phead-end">{end}</span> : null}
      </div>
      <dl className="phead-figs num">
        <div>
          <dt>Usable now</dt>
          <dd>{known ? pct(cap.usable_now_pct) : "—"}</dd>
        </div>
        <div>
          <dt>Week left</dt>
          <dd>{known ? pct(cap.week_left_pct) : "—"}</dd>
        </div>
        {known && cap.trapped_week_pct > 0 ? (
          <div>
            <dt>Trapped</dt>
            <dd>{pct(cap.trapped_week_pct)}</dd>
          </div>
        ) : null}
      </dl>
      <PoolStrips accounts={accounts} provider={cap.provider} activeGroup={cap.active_group} group={cap.group} />
    </div>
  )
}
