import { useEffect, useLayoutEffect, useRef, useState } from "react"
import { Collapsible, CollapsiblePanel, CollapsibleTrigger } from "@ui-sdk/react/collapsible"
import { Tabs, TabsList, TabsPanel, TabsTab } from "@ui-sdk/react/tabs"
import { Toggle } from "@ui-sdk/react/toggle"
import { errorMessage, get, isDemo, post } from "../api/client"
import type {
  Account,
  AccountCapacity,
  AccountGrant,
  AccountSwimlane,
  ConsumeMode,
  DetailedForecast,
  EffectiveConsume,
  ForecastUnlock,
  HourPoint,
  ModelGroupCapacity,
  Provider,
  Recommendation,
  Redemption,
  RedemptionStatus,
  ResetPolicy,
  ResetPolicyBody,
  ResetPreview,
  ResetsResponse,
  Runway,
  WhatIfDelta,
} from "../api/types"
import { CapBar, EstChip } from "../components/Capacity"
import { EVENT_WORD, ForecastChart, Swimlanes, type ChartCompare, type ChartMark } from "../components/ForecastChart"
import { Icon } from "../components/Icon"
import { Bar, BlockError, Button, Confirm, Empty, Loading, Pick, ReloadNotice, Seg, Skel, Stamp, SwitchRow, notifyError, run } from "../components/ui"
import {
  deriveAccountCapacity,
  inProviderLane,
  laneOfFamily,
  lanesOf,
  parseProviderKey,
  providerKey,
  providerLabel,
  type Lane,
} from "../lib/capacity"
import { accountName, ago, capUsd, hours, laneName, pausedTitle, pct, plural, providerName, providerShort, scopeName, usd, when } from "../lib/format"
import { givesBackWeekly, redemptionNote, reportSpend, resetEffect, resetOutlook, scheduledAt, spendReset } from "../lib/resets"
import { invalidate, useNow, useResource } from "../lib/resource"
import { runwayLabel, runwayState, sortRunway } from "../lib/runway"
import { providerGroups } from "./Accounts"

export { givesBackWeekly, reportSpend }

interface GrantRow {
  grant: AccountGrant
  account: Account
  rec: Recommendation | undefined
}

function whenNote(r: Recommendation | undefined, provider: Provider): string {
  if (!r) return "Not planned"
  if (r.effective_mode === "hold" || r.action.type === "hold") return "On hold"
  if (r.action.type === "spend_now") return "Due now"
  if (r.trigger === "shortfall_rescue") return `When ${providerShort[provider] ?? provider} runs dry`
  if (r.trigger === "expiry_harvest") return "Before it expires"
  if (r.action.type === "wait") return "Waiting"
  return ""
}

/**
 * When a recommendation will spend its reset, or null when it is not
 * planned (no time, or on hold). The chart marks and the group summary both
 * use this, so they never disagree. The plan's own mode wins over the
 * grant's (`fallbackMode`), which only applies without one.
 */
export function plannedAt(r: Recommendation | undefined, fallbackMode?: EffectiveConsume): string | null {
  const at = scheduledAt(r)
  if (!at || !r) return null
  const mode = r.effective_mode ?? fallbackMode
  return mode === "hold" || r.action.type === "hold" ? null : at
}

/** `3 resets · 1 scheduled`, or `· 2 ready` when none is scheduled. */
export function resetSummary(rows: GrantRow[]): string {
  const scheduled = rows.filter((r) => plannedAt(r.rec, r.grant.effective_mode)).length
  const ready = rows.filter((r) => r.grant.usable_now).length
  const tail = scheduled ? `${scheduled} scheduled` : ready ? `${ready} ready` : null
  return [plural(rows.length, "reset"), tail].filter(Boolean).join(" · ")
}

export type PolicyScope = "grant" | "provider" | "global"

/** Where a grant's effective mode comes from, following the router's resolution order. */
export function policyScope(policy: ResetPolicy, provider: Provider, grantId: string): PolicyScope {
  const grant = policy.per_grant[grantId] ?? "inherit"
  const prov = policy.per_provider[provider] ?? "inherit"
  if (grant === "hold") return "grant"
  if (grant === "inherit" && prov === "hold") return "provider"
  if (!policy.auto_consume_enabled) return "global"
  if (grant !== "inherit") return "grant"
  if (prov !== "inherit") return "provider"
  return "global"
}

/** `~$12 est.` only for a measured tier; an estimated tier shows no dollars at all. */
export function wasteDollars(w: { calibrated: boolean; predicted_unused_usd: number }): string | null {
  return w.calibrated && w.predicted_unused_usd > 0 ? `~${usd(w.predicted_unused_usd, 0)} est.` : null
}

/** Horizon choices, in hours. */
export const HORIZONS = [
  { value: "24", label: "24h" },
  { value: "48", label: "48h" },
  { value: "168", label: "7d" },
  { value: "336", label: "14d" },
] as const
type Horizon = (typeof HORIZONS)[number]["value"]

/** A what-if on the forecast: scaled demand, accounts taken offline, a banked reset previewed at once. */
export interface WhatIf {
  demand: Demand
  offline: string[]
  preview: string | null
}

/** Demand choices: the forecast as is, half again, and double. */
export const DEMANDS = [
  { value: "1", label: "Normal" },
  { value: "1.5", label: "1.5×" },
  { value: "2", label: "2×" },
] as const
export type Demand = (typeof DEMANDS)[number]["value"]

export const NO_WHAT_IF: WhatIf = { demand: "1", offline: [], preview: null }

export const whatIfActive = (w: WhatIf): boolean => w.demand !== "1" || w.offline.length > 0 || w.preview !== null

/**
 * The forecast request. `provider` is a provider or a lane (`antigravity:gemini`, sent as is); a model group picked
 * within a lane is sent as the provider and that group, which the router reads the same way.
 */
export function forecastPath(horizon: string, provider: string, group: string, w: WhatIf = NO_WHAT_IF): string {
  const q = new URLSearchParams({ horizon_hours: horizon })
  if (provider !== "all") {
    const pick = parseProviderKey(provider)
    q.set("provider", pick.group && group !== "all" ? pick.provider : provider)
  }
  if (group !== "all") q.set("group", group)
  if (w.demand !== "1") q.set("demand_multiplier", w.demand)
  if (w.offline.length > 0) q.set("offline_accounts", [...w.offline].sort().join(","))
  if (w.preview) q.set("preview_grant_id", w.preview)
  return `/api/forecast?${q.toString()}`
}

/** `5h`, `3d`, `2d 4h`: a whole number of hours, as the router words spans. */
export function span(h: number): string {
  const n = Math.round(Math.abs(h))
  const d = Math.floor(n / 24)
  const r = n % 24
  return d === 0 ? `${r}h` : r === 0 ? `${d}d` : `${d}d ${r}h`
}

/** When subscriptions first fall short, from now: `in 2d 4h`, `now`, or `not within 7d`. */
export function firstShort(h: number | null, horizonLabel: string): string {
  if (h == null) return `not within ${horizonLabel}`
  return h < 1 ? "now" : `in ${span(h)}`
}

/** Covered hours gained (`+5h`), lost (`−5h`) or unchanged. */
export function coveredDelta(h: number): string {
  const r = Math.round(h)
  return r >= 1 ? `+${span(r)}` : r <= -1 ? `\u2212${span(r)}` : "No change"
}

/** Paid-API change: `−$38`, `+$12` or `No change`. */
export function paidDelta(usdDelta: number): string {
  const r = Math.round(usdDelta)
  return r <= -1 ? `\u2212${usd(-r, 0)}` : r >= 1 ? `+${usd(r, 0)}` : "No change"
}

/**
 * The figures behind a what-if or a reset preview. "First short hour" is when subscriptions first fail to cover
 * demand; "Covered hours" counts every hour across the horizon, so the two can move differently.
 */
function DeltaFigures({ d, horizonLabel }: { d: Pick<WhatIfDelta, "runway_before_hours" | "runway_after_hours" | "hours_gained" | "paid_api_before_usd" | "paid_api_after_usd" | "paid_api_delta_usd">; horizonLabel: string }) {
  const paid = d.paid_api_before_usd > 0 || d.paid_api_after_usd > 0
  return (
    <dl className="wi-kv num">
      <div>
        <dt>First short hour</dt>
        <dd>
          {d.runway_before_hours === d.runway_after_hours ? (
            <>Same, {firstShort(d.runway_after_hours, horizonLabel)}</>
          ) : (
            <>
              {firstShort(d.runway_before_hours, horizonLabel)} → {firstShort(d.runway_after_hours, horizonLabel)}
            </>
          )}
        </dd>
      </div>
      <div>
        <dt>Covered hours</dt>
        <dd>
          {coveredDelta(d.hours_gained)}
          <span className="mu">across the next {horizonLabel}</span>
        </dd>
      </div>
      {paid ? (
        <div>
          <dt>Paid API</dt>
          <dd>
            {usd(d.paid_api_before_usd, 0)} → {usd(d.paid_api_after_usd, 0)}
            <span className="mu">{paidDelta(d.paid_api_delta_usd)}</span>
          </dd>
        </div>
      ) : null}
    </dl>
  )
}

/** `+10h covered · −$38 paid API`: covered hours always; paid API only where some is spent before or after. */
export function coveredHeadline(d: Pick<WhatIfDelta, "hours_gained" | "paid_api_before_usd" | "paid_api_after_usd" | "paid_api_delta_usd">): string {
  const h = Math.round(d.hours_gained)
  const parts = [h >= 1 ? `+${span(h)} covered` : h <= -1 ? `\u2212${span(h)} covered` : "Same covered hours"]
  if (d.paid_api_before_usd > 0 || d.paid_api_after_usd > 0) {
    const p = Math.round(d.paid_api_delta_usd)
    parts.push(p <= -1 ? `\u2212${usd(-p, 0)} paid API` : p >= 1 ? `+${usd(p, 0)} paid API` : "same paid API")
  }
  return parts.join(" \u00b7 ")
}

const USING_NOW = "Using it now:"
const HOLD_NOTE = ". It is on hold, so it will not be used until its policy changes"

/**
 * The preview's headline. A reset that would apply now is worded from its figures, in covered hours (the router's
 * own line calls them runway, which "First short hour" means here). Any other summary is the router's own
 * sentence (not usable now, a resting or signed-out account, a missing account), shown as sent.
 */
export function previewHeadline(pv: ResetPreview): string {
  if (!pv.redeemable_now || !pv.summary.startsWith(USING_NOW)) return pv.summary
  return `${USING_NOW} ${coveredHeadline(pv)}${pv.on_hold ? HOLD_NOTE : ""}`
}

/**
 * Whether this router previews a reset without spending it. Older routers ignore `dry_run` and spend the grant,
 * so every preview is preceded by a read-only forecast: what-if and the dry run shipped together, and an older
 * router answers a what-if with no `what_if`. Never remembered: an open tab outlives an upgrade or a rollback.
 */
async function canDryRun(grantId: string): Promise<boolean> {
  const q = new URLSearchParams({ horizon_hours: "1", preview_grant_id: grantId })
  const fc = await get<DetailedForecast>(`/api/forecast?${q.toString()}`)
  return fc?.what_if != null
}

/** The router can't preview a reset without spending it. */
export class PreviewUnsupported extends Error {
  constructor() {
    super("Previewing a reset needs a newer router.")
    this.name = "PreviewUnsupported"
  }
}

/**
 * `POST /api/resets/{id}/spend?dry_run=1`: read-only, nothing is spent. Never sent unless a read-only forecast
 * just showed the router knows dry runs; a reply that isn't a dry run is an error, never a preview.
 */
export async function previewReset(grantId: string): Promise<ResetPreview> {
  if (!(await canDryRun(grantId))) throw new PreviewUnsupported()
  const res = await post<ResetPreview>(`/api/resets/${encodeURIComponent(grantId)}/spend?dry_run=1`)
  if (!res || res.dry_run !== true) {
    // Whatever happened is the router's to report: refresh so Recent shows it.
    invalidate()
    throw new Error("The router didn't answer with a preview. Check Recent in case the reset was used.")
  }
  return res
}

/** Whether a model group belongs to a provider choice: `all`, a provider, or a lane (its families only). */
function inPick(g: Pick<ModelGroupCapacity, "provider" | "group">, provider: string): boolean {
  if (provider === "all") return true
  const pick = parseProviderKey(provider)
  return g.provider === pick.provider && (!pick.group || laneOfFamily(g.provider, g.group) === pick.group)
}

/** Groups the catalog lists for a provider choice (`all` for every provider, or a lane), each once. */
export function groupsFor(catalog: ModelGroupCapacity[], provider: string): string[] {
  return [...new Set(catalog.filter((g) => inPick(g, provider)).map((g) => g.group))]
}

/** The provider picker: every provider, each Antigravity lane as a provider of its own (`antigravity:gemini`). */
export function providerChoices(accounts: Account[], caps: AccountCapacity[]): Array<{ value: string; label: string }> {
  return [
    { value: "all", label: "All providers" },
    ...providerGroups(accounts).flatMap((p) => lanesOf(p, caps).map((l) => ({ value: providerKey(l), label: providerLabel(l, true) }))),
  ]
}

/** A lane's own name echoed back as the reply's group: the whole lane, not a model group within it. */
const isLaneGroup = (provider: Provider, group: string | null | undefined) => provider === "antigravity" && (group === "gemini" || group === "claude_gpt")

/**
 * The pool a forecast reply charts. A filtered reply charts what it was asked for (a group within an Antigravity lane
 * charts that lane). With every provider, the pool that runs dry first among those with a series, each Antigravity
 * lane on its own series: never the blended Antigravity line while the router sends lanes.
 */
export function chartPool(fc: Pick<DetailedForecast, "provider" | "group" | "runway" | "series" | "lane_series">): Lane | null {
  if (fc.provider) return { provider: fc.provider, group: laneOfFamily(fc.provider, fc.group) }
  // Lane series only come with an unfiltered reply; a model group charts its own series.
  const lanes = fc.group ? {} : (fc.lane_series ?? {})
  const laned = new Set(Object.keys(lanes).map((k) => parseProviderKey(k).provider))
  const has = (k: string) => {
    const l = parseProviderKey(k)
    return l.group ? (lanes[k]?.length ?? 0) > 0 : !laned.has(l.provider) && (fc.series[l.provider]?.length ?? 0) > 0
  }
  const first = sortRunway(fc.runway).map(providerKey).find(has) ?? Object.keys(lanes).find(has) ?? (Object.keys(fc.series) as Provider[]).find(has)
  return first ? parseProviderKey(first) : null
}

/** The hourly series of the pool a reply charts. */
export function chartPoints(fc: Pick<DetailedForecast, "provider" | "group" | "series" | "lane_series">, pool: Lane | null): HourPoint[] {
  if (!pool) return []
  if (pool.group && !fc.provider && !fc.group) return fc.lane_series?.[providerKey(pool)] ?? []
  return fc.series[pool.provider] ?? []
}

/**
 * The runways the lead reads: the reset plan's, except where the live forecast (unfiltered, no what-if) has the same
 * pool resting on estimated Team quota, which the reset plan never counts; that pool's runway is the forecast's.
 */
export function withEstimatedRunway(runway: Runway[], fc: Pick<DetailedForecast, "runway" | "provider" | "group" | "what_if" | "estimates_applied"> | null | undefined): Runway[] {
  if (!fc?.estimates_applied || fc.what_if || fc.provider || fc.group) return runway
  return runway.map((r) => fc.runway.find((x) => x.estimated && x.provider === r.provider && (x.group ?? null) === (r.group ?? null)) ?? r)
}

/** Whether the charted pool rests partly on estimated Team quota. */
export function chartEstimated(fc: Pick<DetailedForecast, "runway" | "estimates_applied">, pool: Lane | null): boolean {
  if (!fc.estimates_applied) return false
  return fc.runway.some((r) => r.estimated && (!pool || (r.provider === pool.provider && (!pool.group || (r.group ?? pool.group) === pool.group))))
}

/** The swimlanes under the chart: only the charted pool's accounts, and on a lane each account's swimlane for that lane. */
export function chartSwimlanes(swimlanes: AccountSwimlane[], pool: Lane | null): AccountSwimlane[] {
  if (!pool) return swimlanes
  return swimlanes.filter((l) => l.provider === pool.provider && (!pool.group || (l.group ?? pool.group) === pool.group))
}

/** Whether an event of `provider` (on a family or lane `group`) belongs to the charted pool. */
export function inChartPool(pool: Lane | null, provider: Provider, group: string | null): boolean {
  if (!pool) return true
  return provider === pool.provider && (!pool.group || !group || (laneOfFamily(provider, group) ?? group) === pool.group)
}

/**
 * Folds an unfiltered forecast reply into the group catalog. A reply for one provider replaces only that
 * provider's groups; a reply narrowed to a group says nothing about the others, so it leaves the catalog alone.
 */
export function mergeCatalog(prev: ModelGroupCapacity[], fc: { provider: Provider | null; group: string | null; model_groups: ModelGroupCapacity[] }): ModelGroupCapacity[] {
  if (fc.group != null) return prev
  return fc.provider == null ? fc.model_groups : [...prev.filter((g) => g.provider !== fc.provider), ...fc.model_groups]
}

/** The group to keep after a provider change: the same one while that provider still reports it, else all models. */
export function groupAfterProvider(catalog: ModelGroupCapacity[], provider: string, group: string): string {
  return group !== "all" && groupsFor(catalog, provider).includes(group) ? group : "all"
}

const horizonLabel = (h: number) => HORIZONS.find((x) => Number(x.value) === h)?.label ?? hours(h)

const MODE_NAME: Record<EffectiveConsume, string> = { auto: "Auto", suggest_only: "Suggest", hold: "Hold" }

const POLICY_ITEMS = (autoConsume: boolean) => [
  { value: "inherit" as ConsumeMode, label: "Default" },
  { value: "auto" as ConsumeMode, label: "Auto", disabled: !autoConsume },
  { value: "suggest_only" as ConsumeMode, label: "Suggest" },
  { value: "hold" as ConsumeMode, label: "Hold" },
]

const STATUS_TAG: Record<RedemptionStatus, { text: string; cls: string }> = {
  redeemed: { text: "Spent", cls: "tag tag-mu" },
  rejected: { text: "Rejected", cls: "tag tag-crit" },
  ambiguous: { text: "Checking", cls: "tag tag-line" },
  in_flight: { text: "In progress", cls: "tag tag-line" },
  pending: { text: "Queued", cls: "tag tag-line" },
}

function RedemptionTag({ r }: { r: Redemption }) {
  const t = r.not_sent && r.status === "rejected" ? { text: "Not sent", cls: "tag tag-line" } : (STATUS_TAG[r.status] ?? STATUS_TAG.pending)
  return <span className={t.cls}>{t.text}</span>
}

function PlanRow({
  row,
  now,
  autoConsume,
  policy,
  setPolicy,
  onChart,
  setOnChart,
  horizonLabel,
  invalidation,
  invalidationRef,
  onSpend,
}: {
  row: GrantRow
  now: number
  autoConsume: boolean
  policy: ResetPolicy | null
  setPolicy: (b: ResetPolicyBody) => void
  /** This grant is previewed on the chart. */
  onChart: boolean
  setOnChart: (on: boolean) => void
  horizonLabel: string
  /** Bumped by the view on every policy change and every reset spent: any open or loading preview is stale. */
  invalidation: number
  /** The same count, bumped at once, before React renders: a reply in flight checks it the moment it lands. */
  invalidationRef: { readonly current: number }
  onSpend: (grantId: string) => Promise<unknown>
}) {
  const { grant: g, account: a, rec } = row
  const scheduled = scheduledAt(rec)
  const expSoon = !!g.expires_at && Date.parse(g.expires_at) - now < 48 * 3_600_000
  const mode = g.effective_mode
  const scope = g.scope.type === "all_models" ? "All models" : `${scopeName(g.scope.value)}${givesBackWeekly(g) ? " + weekly share" : " only"}`
  const source = policy ? policyScope(policy, a.provider, g.id) : null
  const sourceName = source === "provider" ? (providerShort[a.provider] ?? a.provider) : source === "global" ? "default" : null
  const pinned = policy ? (policy.per_grant[g.id] ?? "inherit") : null
  const blocked = mode === "hold" || !g.usable_now
  const [pv, setPv] = useState<ResetPreview | null>(null)
  const [unsupported, setUnsupported] = useState(false)
  const [busy, setBusy] = useState(false)
  // Bumped on every open and close: a reply that lands after the preview was closed (a policy change) is dropped.
  const gen = useRef(0)
  const closePreview = () => {
    gen.current++
    setPv(null)
    setUnsupported(false)
    setBusy(false)
    if (onChart) setOnChart(false)
  }
  // A preview is read under one policy and one grant state. When the view invalidates previews (any policy change
  // or a reset spent) or a reload changes this grant's mode or readiness, close it. Layout effect: it runs in the
  // same commit as the change, and never on mount.
  const seen = useRef({ invalidation, mode: g.effective_mode, usable: g.usable_now })
  useLayoutEffect(() => {
    const s = seen.current
    if (s.invalidation === invalidation && s.mode === g.effective_mode && s.usable === g.usable_now) return
    seen.current = { invalidation, mode: g.effective_mode, usable: g.usable_now }
    closePreview()
    // Not a dependency: closePreview is new each render and only reads onChart, which the view clears itself.
  }, [invalidation, g.effective_mode, g.usable_now])
  const togglePreview = async () => {
    if (pv || unsupported) return closePreview()
    const mine = ++gen.current
    const asOf = invalidationRef.current
    // Both counts are refs, so a reply landing before the next render is already dropped.
    const current = () => gen.current === mine && invalidationRef.current === asOf
    setBusy(true)
    try {
      const res = await previewReset(g.id)
      if (current()) setPv(res)
    } catch (e) {
      if (e instanceof PreviewUnsupported) {
        if (current()) setUnsupported(true)
      } else {
        // Still said when stale: a reply that isn't a preview may mean the reset was used.
        notifyError(e, "Couldn't preview this reset")
      }
    } finally {
      if (current()) setBusy(false)
    }
  }
  const open = !!pv || unsupported
  const name = `${g.label} on ${a.label}`
  return (
    <div className="row plan">
      <div className="when">
        {scheduled ? when(scheduled, now) : "—"}
        <span>{whenNote(rec, a.provider)}</span>
      </div>
      <div className="t what">
        <b>
          {g.label} · {a.label}
        </b>
        {rec?.reason ? <span className="sub">{rec.reason}</span> : null}
        <div className="tags">
          {g.scope.type === "scoped" ? <span className="tag tag-mu">{scope}</span> : null}
          <span className="tag tag-mu">{g.restarts_week ? "Restarts the week" : "Keeps reset date"}</span>
          {g.expires_at ? <span className={expSoon ? "tag tag-crit" : "tag tag-mu"}>Expires {when(g.expires_at, now)}</span> : null}
          <span className="tag tag-line">
            {MODE_NAME[mode]}
            {sourceName ? ` · ${sourceName}` : ""}
          </span>
        </div>
      </div>
      <div className="gain">
        {rec && rec.hours_gained > 0 ? `+${hours(rec.hours_gained)}` : "—"}
        {g.scope.type === "scoped" && rec && rec.hours_gained > 0 ? ` ${scopeName(g.scope.value)}` : ""}
        <span>{rec && rec.api_usd_saved > 0 ? `~${usd(rec.api_usd_saved, 0)}` : ""}</span>
      </div>
      <div className="acts">
        <Button className="btn btn-sm btn-line" aria-label={open ? `Hide preview: ${name}` : `Preview reset: ${name}`} aria-expanded={open} disabled={busy} onClick={() => void togglePreview()}>
          {open ? "Hide preview" : "Preview reset"}
        </Button>
        <Confirm
          trigger="Use reset"
          title={`Use ${g.label} on ${a.label}?`}
          description={resetEffect(g)}
          confirmLabel="Use reset"
          agentNote={`Redeems banked reset ${g.label} on ${a.label}`}
          disabled={blocked}
          triggerLabel={`Use reset: ${g.label} on ${a.label}`}
          onConfirm={() => onSpend(g.id)}
        />
        <Seg
          label={`Policy for ${g.label} on ${a.label}`}
          size="sm"
          value={pinned}
          onChange={(m) => {
            // A preview read under the old policy (its hold note and figures) no longer holds.
            closePreview()
            setPolicy({ grant_id: g.id, mode: m })
          }}
          items={POLICY_ITEMS(autoConsume)}
        />
      </div>
      {unsupported ? (
        <div className="pv-out" role="region" aria-label={`Preview: ${name}`}>
          <span className="mu">Previewing a reset needs a newer router.</span>
        </div>
      ) : pv ? (
        <div className="pv-out" role="region" aria-label={`Preview: ${name}`}>
          <b>{previewHeadline(pv)}</b>
          {pv.on_hold || !pv.redeemable_now ? (
            <span className="tags">
              {pv.on_hold ? <span className="tag tag-mu">On hold</span> : null}
              {!pv.redeemable_now ? <span className="tag tag-mu">Can't be used right now</span> : null}
            </span>
          ) : null}
          <DeltaFigures d={pv} horizonLabel={horizonLabel} />
          <Toggle pressed={onChart} onPressedChange={(p) => setOnChart(p)} aria-label={`Show on chart: ${name}`}>
            Show on chart
          </Toggle>
        </div>
      ) : null}
    </div>
  )
}

function UnlockRow({ u, now }: { u: ForecastUnlock; now: number }) {
  return (
    <div className="row unl-row">
      <span className="num when">{when(u.at, now)}</span>
      <span className="t">
        <b>{u.account_label}</b>
        <span className="sub">
          {EVENT_WORD[u.kind]}
          {u.group ? ` · ${scopeName(u.group)}` : ""}
        </span>
      </span>
      <span className="r num fig">
        +{pct(u.adds_account_pct)}
        <span>+{pct(u.adds_pool_pct)} pool</span>
      </span>
    </div>
  )
}

/** Chronological list of what comes back, for the phone in place of swimlanes. */
function NextUnlocks({ unlocks, now }: { unlocks: ForecastUnlock[]; now: number }) {
  const list = unlocks.filter((u) => u.adds_account_pct > 0).slice(0, 8)
  if (list.length === 0) return <Empty>Nothing unlocks in this window.</Empty>
  return (
    <div className="rows">
      {list.map((u) => (
        <UnlockRow key={`${u.account_id}-${u.at}-${u.kind}-${u.group ?? ""}`} u={u} now={now} />
      ))}
    </div>
  )
}

function SpendBar({ spent, cap, what }: { spent: number; cap: number | null; what: "daily" | "monthly" }) {
  if (cap == null) return <span className="mu">{usd(spent)} · no cap</span>
  const ratio = cap > 0 ? (spent / cap) * 100 : 0
  // A $0 cap is always reached: no bar to fill. Each cell names only its own cap.
  const paused = pausedTitle(what === "daily" ? { daily_cap_usd: cap, monthly_cap_usd: null } : { daily_cap_usd: null, monthly_cap_usd: cap })
  return (
    <span className="spend">
      {paused ? (
        <span className="tag tag-mu" title={paused}>
          Paused
        </span>
      ) : (
        <Bar value={ratio} low={ratio >= 80} label={`${Math.round(ratio)}% of ${what} cap`} />
      )}
      <span className="num">
        {usd(spent)} of {capUsd(cap)}
      </span>
    </span>
  )
}

function ForecastTabs({ data, groups, now, onGroup }: { data: DetailedForecast; groups: ModelGroupCapacity[]; now: number; onGroup: (g: ModelGroupCapacity) => void }) {
  const [tab, setTab] = useState("unlocks")
  const p = data.paid_api
  return (
    <Tabs className="ftabs" value={tab} onValueChange={(v) => v && setTab(String(v))}>
      <TabsList aria-label="Forecast details">
        <TabsTab value="unlocks">Unlocks</TabsTab>
        <TabsTab value="waste">Waste risk</TabsTab>
        <TabsTab value="paid">Paid API</TabsTab>
        <TabsTab value="groups">Model groups</TabsTab>
      </TabsList>
      <TabsPanel value="unlocks">
        {data.unlocks.length === 0 ? (
          <Empty>Nothing unlocks in this window.</Empty>
        ) : (
          <div className="rows">
            {data.unlocks.map((u) => (
              <UnlockRow key={`${u.account_id}-${u.at}-${u.kind}-${u.group ?? ""}`} u={u} now={now} />
            ))}
          </div>
        )}
      </TabsPanel>
      <TabsPanel value="waste">
        {data.waste_risks.length === 0 ? (
          <Empty>No quota is set to go unused.</Empty>
        ) : (
          <div className="rows">
            {data.waste_risks.map((w) => {
              const dollars = wasteDollars(w)
              return (
                <div className="row waste-row" key={`${w.account_id}-${w.resets_at}-${w.group ?? ""}`}>
                  <span className="t">
                    <b>{w.account_label}</b>
                    <span className="sub">
                      Resets {when(w.resets_at, now)}
                      {w.group ? ` · ${scopeName(w.group)}` : ""}
                      {w.calibrated ? "" : " · estimated"}
                    </span>
                  </span>
                  <span className="r num fig">
                    {pct(w.predicted_unused_pct)} unused
                    {dollars ? <span>{dollars}</span> : null}
                  </span>
                </div>
              )
            })}
          </div>
        )}
      </TabsPanel>
      <TabsPanel value="paid">
        <dl className="paid-kv num">
          <div>
            <dt>First paid hour</dt>
            <dd>
              {p.first_spill_at_with ? when(p.first_spill_at_with, now) : "None"}
              <span className="mu">without resets {p.first_spill_at_without ? when(p.first_spill_at_without, now) : "none"}</span>
            </dd>
          </div>
          <div>
            <dt>Paid API spend</dt>
            <dd>
              {usd(p.total_spill_usd_with)}
              <span className="mu">without resets {usd(p.total_spill_usd_without)}</span>
            </dd>
          </div>
          <div>
            <dt>Saved by resets</dt>
            <dd>{usd(p.saved_usd)}</dd>
          </div>
        </dl>
        {!p.api_fallback_available ? <p className="mu paid-none">No paid API is set up as a fallback.</p> : null}
        {p.providers.length > 0 ? (
          <div className="rows">
            {p.providers.map((x) => (
              <div className="row paid-row" key={x.id}>
                <span className="t">
                  <b>{x.name || x.id}</b>
                  <span className="sub num">
                    {usd(x.spent_24h_usd)} last 24h · {usd(x.spent_30d_usd)} last 30 days
                  </span>
                </span>
                <span className="paid-bar">
                  <span className="lbl">Today (UTC)</span>
                  <SpendBar spent={x.spent_today_usd} cap={x.daily_cap_usd} what="daily" />
                </span>
                <span className="paid-bar">
                  <span className="lbl">This month (UTC)</span>
                  <SpendBar spent={x.spent_month_usd} cap={x.monthly_cap_usd} what="monthly" />
                </span>
              </div>
            ))}
          </div>
        ) : null}
      </TabsPanel>
      <TabsPanel value="groups">
        {groups.length === 0 ? (
          <Empty>No model groups with their own limits.</Empty>
        ) : (
          <div className="mgroups">
            {groups.map((g) => (
              <button
                type="button"
                className="mgroup"
                key={`${g.provider}-${g.group}`}
                aria-pressed={data.group === g.group && (data.provider == null || data.provider === g.provider)}
                onClick={() => onGroup(g)}
                aria-label={`Chart ${scopeName(g.group)} on ${providerName[g.provider] ?? g.provider}`}
              >
                <span className="mg-h">
                  <b>{scopeName(g.group)}</b>
                  <span className="mu">{providerShort[g.provider] ?? g.provider}</span>
                </span>
                <span className="mg-v num">
                  {pct(g.usable_now_pct)}
                  {g.estimated ? <EstChip /> : null}
                </span>
                <CapBar fill={{ solid: g.usable_now_pct, hatched: Math.max(0, g.week_left_pct - g.usable_now_pct) }} size="week" />
                <span className="sub num">
                  {g.week_left_pct > g.usable_now_pct ? `${pct(g.week_left_pct - g.usable_now_pct)} trapped · ` : ""}
                  {g.ready_accounts} of {g.accounts} ready
                  {g.next_reset_at ? ` · resets ${when(g.next_reset_at, now)}` : ""}
                </span>
              </button>
            ))}
          </div>
        )}
      </TabsPanel>
    </Tabs>
  )
}

export function Forecast() {
  const now = useNow()
  const [horizon, setHorizon] = useState<Horizon>("168")
  const [provider, setProvider] = useState<string>("all")
  const [group, setGroup] = useState<string>("all")
  // Model groups from the last reply with no group filter: a reply narrowed to a group lists only that group.
  const [catalog, setCatalog] = useState<ModelGroupCapacity[]>([])
  const [whatIf, setWhatIf] = useState<WhatIf>(NO_WHAT_IF)
  const resets = useResource<ResetsResponse>("/api/resets")
  // A newer selection replaces the request in flight; its reply is dropped.
  const forecast = useResource<DetailedForecast>(forecastPath(horizon, provider, group, whatIf))
  const accounts = useResource<{ accounts: Account[] }>("/api/accounts")
  // Newer routers return the stored overrides with the plan; otherwise use what the last change returned.
  const [lastPolicy, setLastPolicy] = useState<ResetPolicy | null>(null)
  const policy = resets.data?.policy ?? lastPolicy
  // Every reset preview was read under the current policy and banked resets. Any change to either (global
  // Auto-consume, a provider's or a grant's policy, a reset spent) makes them stale: rows close their previews and
  // drop replies still in flight, and the chart stops showing one. Demand and offline accounts stay.
  const [invalidation, setInvalidation] = useState(0)
  const invalidationRef = useRef(0)
  const invalidatePreviews = () => {
    setInvalidation(++invalidationRef.current)
    setWhatIf((w) => (w.preview ? { ...w, preview: null } : w))
  }
  const spend = (grantId: string) => {
    invalidatePreviews()
    return spendReset(grantId)
  }
  const setPolicy = (body: ResetPolicyBody, ok?: string) => {
    invalidatePreviews()
    void run(async () => {
      const r = await post<{ policy: ResetPolicy }>("/api/resets/policy", body)
      if (r?.policy) setLastPolicy(r.policy)
      invalidate()
    }, ok)
  }

  const plan = resets.data?.plan
  const fc = forecast.data
  useEffect(() => {
    if (fc) setCatalog((prev) => mergeCatalog(prev, fc))
  }, [fc])
  const accts = accounts.data?.accounts ?? []
  // Each account read as the router reads it, to place it in its Antigravity lanes.
  const acctCaps = accts.map((a) => deriveAccountCapacity(a, now))
  const capOf = new Map(acctCaps.map((c) => [c.account_id, c]))
  /** Whether an account is in a provider choice: every account for `all`, a lane's own accounts for a lane. */
  const accountIn = (a: Account, choice: string) => {
    if (choice === "all") return true
    const pick = parseProviderKey(choice)
    const c = capOf.get(a.id)
    return a.provider === pick.provider && (!pick.group || !c || inProviderLane(c, pick))
  }
  // A group stays picked only while the new provider still reports it; offline accounts only in that pool.
  const pickProvider = (p: string) => {
    setProvider(p)
    setGroup(groupAfterProvider(catalog, p, group))
    if (p !== "all") setWhatIf((w) => ({ ...w, offline: w.offline.filter((id) => accts.some((a) => a.id === id && accountIn(a, p))) }))
  }
  /** The pool a reset on this account charts in: its grant's lane when it has one, else the account's first pool. */
  const poolFor = (r: GrantRow): string => {
    const lane = r.grant.scope.type === "scoped" ? laneOfFamily(r.account.provider, r.grant.scope.value) : null
    const pools = lanesOf(r.account.provider, acctCaps).filter((l) => !l.group || accountIn(r.account, providerKey(l)))
    return providerKey(pools.find((l) => l.group === lane) ?? pools[0] ?? { provider: r.account.provider })
  }
  const toggleOffline = (id: string, off: boolean) => setWhatIf((w) => ({ ...w, offline: off ? [...new Set([...w.offline, id])] : w.offline.filter((x) => x !== id) }))
  // A previewed reset charts its own provider.
  const chartGrant = (r: GrantRow, on: boolean) => {
    setWhatIf((w) => ({ ...w, preview: on ? r.grant.id : w.preview === r.grant.id ? null : w.preview }))
    if (on && (provider === "all" || !accountIn(r.account, provider))) pickProvider(poolFor(r))
  }
  // A group card is one provider's group: chart exactly that, in its Antigravity lane.
  const pickGroupCard = (g: ModelGroupCapacity) => {
    const lane = laneOfFamily(g.provider, g.group)
    setProvider(lane ? providerKey({ provider: g.provider, group: lane }) : g.provider)
    setGroup(g.group)
  }
  const runway = sortRunway(withEstimatedRunway(plan?.runway ?? fc?.runway ?? [], fc))
  const lead = runway[0]
  // Everything under the chart heading follows the reply on screen, not the selection still loading.
  const pool = fc ? chartPool(fc) : null
  const chartProvider: Provider | null = pool?.provider ?? null
  const chartLane = pool?.group ?? null
  const points = fc ? chartPoints(fc, pool) : []
  // Only the charted pool's accounts: on a lane, each account's swimlane for that lane.
  const lanes = chartSwimlanes(fc?.swimlanes ?? [], pool)
  const inChart = (provider: Provider, group: string | null) => inChartPool(pool, provider, group)
  const autoConsume = resets.data?.auto_consume_enabled ?? true

  const recs = plan?.recommendations ?? []
  const rows: GrantRow[] = accts
    .flatMap((a) => a.grants.map((g) => ({ grant: g, account: a, rec: recs.find((r) => r.grant_id === g.id) })))
    .sort((x, y) => {
      const tx = x.rec?.scheduled_at ? Date.parse(x.rec.scheduled_at) : Infinity
      const ty = y.rec?.scheduled_at ? Date.parse(y.rec.scheduled_at) : Infinity
      return tx - ty
    })
  const wiOn = whatIfActive(whatIf)
  const wi = fc?.what_if ?? null
  // A what-if charts no planned resets: only the previewed one, used at once, and with none there is one line.
  const previewRow = whatIf.preview ? accts.flatMap((a) => a.grants.filter((g) => g.id === whatIf.preview).map((g) => ({ g, a })))[0] : undefined
  // The dashed line is "without this reset" only on the previewed reset's own provider.
  const compare: ChartCompare = !wiOn ? "resets" : whatIf.preview && (!previewRow || previewRow.a.provider === chartProvider) ? "preview" : "none"
  const marks: ChartMark[] = wiOn
    ? previewRow && points[0] && (!chartProvider || previewRow.a.provider === chartProvider)
      ? [{ t: points[0].t, label: `Preview · ${previewRow.g.label} on ${previewRow.a.label}` }]
      : []
    : chartProvider
    ? recs
        .filter((r) => r.provider === chartProvider)
        .flatMap((r) => {
          const t = plannedAt(r)
          return t ? [{ t, label: `Reset · ${accountName(r.account_id, accts)}` }] : []
        })
    : []
  const grantProviders = providerGroups(accts.filter((a) => a.grants.length > 0))
  const providerItems = providerChoices(accts, acctCaps)
  // Cards offer every group of the picked provider: one in the other Antigravity lane switches to that lane.
  const groupCards = catalog.filter((g) => provider === "all" || g.provider === parseProviderKey(provider).provider)
  const groupItems = [{ value: "all", label: "All models" }, ...[...new Set([...groupsFor(catalog, provider), ...(group !== "all" ? [group] : [])])].map((g) => ({ value: g, label: scopeName(g) }))]
  const hLabel = fc ? horizonLabel(fc.horizon_hours) : HORIZONS.find((h) => h.value === horizon)!.label
  // A model group within the charted pool; a lane's own name is the pool itself.
  const shownGroup = fc?.group && !(fc.provider && isLaneGroup(fc.provider, fc.group)) ? fc.group : null
  const poolName = chartProvider ? laneName(chartProvider, chartLane) : null
  const poolShort = chartProvider ? laneName(chartProvider, chartLane, true) : null
  // The router still charts a provider for a group none of its accounts report: that line is 0% by construction.
  // With every provider and no account reporting the group, nothing is charted at all: the same empty state.
  const groupUnreported =
    !!fc && shownGroup != null && ((!!chartProvider && !fc.model_groups.some((g) => g.provider === chartProvider && g.group === shownGroup)) || points.length === 0)
  const offlineChoices = accts.filter((a) => a.enabled && accountIn(a, provider))

  return (
    <>
      <div className="tbar">
        <h1>Forecast</h1>
        {isDemo ? <span className="demo-flag">Demo</span> : null}
        <SwitchRow
          label="Auto-consume"
          checked={autoConsume}
          disabled={!resets.data}
          onChange={(v) => setPolicy({ auto_consume_enabled: v }, v ? "Auto-consume on" : "Auto-consume off")}
        >
          <span>Auto-consume {autoConsume ? "on" : "off"}</span>
        </SwitchRow>
      </div>

      <ReloadNotice resources={[resets, forecast, accounts]} />

      {resets.error && !resets.data ? (
        <BlockError error={resets.error} what="the reset plan" onRetry={resets.reload} />
      ) : !resets.data ? (
        <div className="answer" role="status" aria-label="Loading reset plan">
          <Skel w="min(420px, 80%)" h={40} />
          <Skel w={180} h={24} />
        </div>
      ) : (
        <div className="answer">
          <h2 className="lead">
            {lead ? (
              runwayState(lead) === "idle" ? (
                <span className="rest">No usage yet</span>
              ) : lead.hours_gained > 0 ? (
                <>
                  <span className="hit">{runwayLabel(lead, true)}</span>
                  {lead.estimated ? <EstChip /> : null} <span className="rest">with smart resets</span>
                </>
              ) : (
                <>
                  <span className="hit">{runwayLabel(lead)}</span>
                  {lead.estimated ? <EstChip /> : null}{" "}
                  <span className="rest">
                    of {laneName(lead.provider, lead.group, true)}
                    {runwayState(lead) === "depletes" ? " left" : ""}
                  </span>
                </>
              )
            ) : (
              <span className="rest">No forecast yet</span>
            )}
          </h2>
          {lead ? (
            <p className="also">
              {lead.hours_gained > 0 ? (
                <span>
                  <b>+{hours(lead.hours_gained)}</b> on {runwayLabel(lead)}
                </span>
              ) : (
                <span>{{ due: "Reset due now", planned: "Reset planned", none: "No reset needed" }[resetOutlook(recs.filter((r) => r.provider === lead.provider))]}</span>
              )}
            </p>
          ) : null}
        </div>
      )}

      <section className="sec" aria-labelledby="fc-h" style={{ marginTop: 8 }}>
        <div className="sec-h">
          <h2 id="fc-h">{poolShort ? `${poolShort}${shownGroup ? ` ${scopeName(shownGroup)}` : ""}, next ${hLabel}` : `Next ${hLabel}`}</h2>
          <Stamp at={forecast.updatedAt} loading={forecast.loading && !!fc} />
        </div>
        <div className="ctrl-row">
          <Seg label="Horizon" size="sm" value={horizon} onChange={setHorizon} items={HORIZONS.map((h) => ({ value: h.value, label: h.label }))} />
          <Pick label="Provider" size="sm" value={provider} onChange={pickProvider} items={providerItems} />
          <Pick label="Model group" size="sm" value={group} onChange={setGroup} items={groupItems} />
        </div>
        <div className="whatif" role="group" aria-label="What if">
          <div className="wi-row">
            <span className="wi-k" aria-hidden="true">
              Demand
            </span>
            <Seg label="Demand" size="sm" value={whatIf.demand} onChange={(d) => setWhatIf((w) => ({ ...w, demand: d }))} items={DEMANDS.map((d) => ({ value: d.value, label: d.label }))} />
          </div>
          {offlineChoices.length > 0 ? (
            <Collapsible className="whatif-offline">
              <CollapsibleTrigger className="disc wi-disc">
                <Icon name="down" size="sm" />
                <span className="nm">Take accounts offline</span>
                {whatIf.offline.length > 0 ? <span className="mu num">{whatIf.offline.length} off</span> : null}
              </CollapsibleTrigger>
              <CollapsiblePanel>
                <div className="chips" role="group" aria-label="Accounts to take offline">
                  {offlineChoices.map((a) => (
                    <Toggle key={a.id} pressed={whatIf.offline.includes(a.id)} onPressedChange={(p) => toggleOffline(a.id, p)}>
                      {a.label || a.id}
                    </Toggle>
                  ))}
                </div>
              </CollapsiblePanel>
            </Collapsible>
          ) : null}
          {wiOn ? (
            <section className="wi-panel" aria-label="What-if result">
              {forecast.error && !forecast.loading ? (
                // A failed what-if leaves the previous reply on screen: never show its figures as this one's.
                <span className="wi-err" role="alert">
                  This what-if couldn't run. {errorMessage(forecast.error)}
                </span>
              ) : wi ? (
                <>
                  <span className="wi-sum num">{coveredHeadline(wi.delta)}</span>
                  <span className="wi-basis mu">{wi.preview_grant_id != null && (wi.demand_multiplier !== 1 || wi.offline_accounts.length > 0) ? "Compared with the same what-if without this reset" : "Compared with the live forecast"}</span>
                  <DeltaFigures d={wi.delta} horizonLabel={hLabel} />
                </>
              ) : fc && !forecast.loading ? (
                <span className="mu">This router can't run a what-if yet.</span>
              ) : (
                <Skel w={220} h={20} />
              )}
              <Button className="btn btn-sm" onClick={() => setWhatIf(NO_WHAT_IF)}>
                Reset what-if
              </Button>
            </section>
          ) : null}
        </div>
        {forecast.error && !fc ? (
          <BlockError error={forecast.error} what="the forecast" onRetry={forecast.reload} />
        ) : !fc ? (
          <div role="status" aria-label="Loading forecast">
            <Skel w="100%" h={240} />
          </div>
        ) : groupUnreported ? (
          <Empty
            action={
              <Button className="btn btn-sm" onClick={() => setGroup("all")}>
                All models
              </Button>
            }
          >
            {poolName ? `No ${poolName} account has a ${scopeName(shownGroup!)} limit.` : `No account has a ${scopeName(shownGroup!)} limit.`}
          </Empty>
        ) : points.length === 0 ? (
          <Empty>No usage history yet. The forecast appears after the first requests.</Empty>
        ) : (
          <>
            <ForecastChart
              points={points}
              horizonHours={fc.horizon_hours}
              marks={marks}
              now={now}
              compare={compare}
              title={`${poolName ?? ""}${shownGroup ? ` ${scopeName(shownGroup)}` : ""} usable capacity over the next ${hLabel}${chartEstimated(fc, pool) ? " (estimated)" : ""}`}
              estimated={chartEstimated(fc, pool)}
            />
            {lanes.length > 0 ? (
              <div className="hide-phone">
                <Swimlanes lanes={lanes} points={points} horizonHours={fc.horizon_hours} now={now} />
              </div>
            ) : null}
            <div className="show-phone">
              <h3 className="sub-h">Next unlocks</h3>
              <NextUnlocks unlocks={fc.unlocks.filter((u) => inChart(u.provider, u.group))} now={now} />
            </div>
            <ForecastTabs data={fc} groups={groupCards} now={now} onGroup={pickGroupCard} />
          </>
        )}
      </section>

      <section className="sec" aria-labelledby="plan-h">
        <div className="sec-h">
          <h2 id="plan-h">Banked resets</h2>
          {plan && plan.value.net_value_usd > 0 ? <span className="stamp">Net value ~{usd(plan.value.net_value_usd, 0)}</span> : null}
        </div>
        {accounts.error && !accounts.data ? (
          <BlockError error={accounts.error} what="grants" onRetry={accounts.reload} />
        ) : !accounts.data || !resets.data ? (
          <Loading label="Loading grants" />
        ) : rows.length === 0 ? (
          <Empty>No banked resets on any account.</Empty>
        ) : (
          <div className="pgroups">
            {grantProviders.map((p) => {
              const mine = rows.filter((r) => r.account.provider === p)
              return (
                <Collapsible className="pgroup" key={p}>
                  <h3 className="pgroup-h">
                    <CollapsibleTrigger className="disc">
                      <Icon name="down" size="sm" />
                      <span className="nm">{providerName[p] ?? p}</span>
                      <span className="mu num">{resetSummary(mine)}</span>
                    </CollapsibleTrigger>
                  </h3>
                  <CollapsiblePanel className="rows">
                    {mine.map((r) => (
                      <PlanRow
                        key={r.grant.id}
                        row={r}
                        now={now}
                        autoConsume={autoConsume}
                        policy={policy}
                        setPolicy={setPolicy}
                        onChart={whatIf.preview === r.grant.id}
                        setOnChart={(on) => chartGrant(r, on)}
                        horizonLabel={plan ? horizonLabel(plan.horizon_hours) : hLabel}
                        invalidation={invalidation}
                        invalidationRef={invalidationRef}
                        onSpend={spend}
                      />
                    ))}
                  </CollapsiblePanel>
                </Collapsible>
              )
            })}
          </div>
        )}
      </section>

      {grantProviders.length > 0 ? (
        <section className="sec" aria-labelledby="prov-pol-h">
          <div className="sec-h">
            <h2 id="prov-pol-h">By provider</h2>
          </div>
          <div className="rows">
            {grantProviders.map((p) => (
              <div className="row pol" key={p}>
                <span className="t">
                  <b>{providerName[p] ?? p}</b>
                </span>
                <span className="acts">
                  <Seg
                    label={`Policy for ${providerName[p] ?? p}`}
                    size="sm"
                    value={policy ? (policy.per_provider[p] ?? "inherit") : null}
                    onChange={(m) => setPolicy({ provider: p, mode: m })}
                    items={POLICY_ITEMS(autoConsume)}
                  />
                </span>
              </div>
            ))}
          </div>
        </section>
      ) : null}

      <section className="sec" aria-labelledby="hist-h">
        <div className="sec-h">
          <h2 id="hist-h">Recent</h2>
          <Stamp at={resets.updatedAt} />
        </div>
        {!resets.data ? null : resets.data.recent_redemptions.length === 0 ? (
          <Empty>No resets spent yet.</Empty>
        ) : (
          <div className="rows">
            {resets.data.recent_redemptions.map((r) => (
              <div className="row hist" key={r.request_id}>
                <span className="num">{when(r.created_at, now)}</span>
                <span className="t">
                  <b>{accountName(r.account_id, accts)}</b>
                  <span className="sub">
                    {[redemptionNote(r), r.trigger === "manual" ? "By hand" : "Auto", ago(r.created_at, now)].filter(Boolean).join(" · ")}
                  </span>
                </span>
                <RedemptionTag r={r} />
              </div>
            ))}
          </div>
        )}
      </section>
    </>
  )
}
