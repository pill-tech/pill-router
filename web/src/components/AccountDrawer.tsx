import { useRef, useState } from "react"
import { Drawer, DrawerBackdrop, DrawerClose, DrawerContent, DrawerDescription, DrawerTitle } from "@ui-sdk/react/drawer"
import { Toggle } from "@ui-sdk/react/toggle"
import { ApiError, del, errorMessage, patch, post } from "../api/client"
import type {
  EstimatedPool,
  Account,
  AccountCapacity,
  AccountHealth,
  HealthProbe,
  ModelLockClear,
  ModelQuotaLock,
  PlanDetails,
  ProbeResult,
  Provider,
  QuotaBucket,
  RoutingPriority,
  UsageResponse,
  UsageSeries,
  UsageTotals,
} from "../api/types"
import { PLAN_NOT_INCLUDED, PRIORITY_WORD, healthCap, isExcluded, isResting, isStale, planWindow, servesNothing, shortFill, weekFill, type BarFill } from "../lib/capacity"
import {
  HEALTH_STATE_WORD,
  ago,
  bucketLabel,
  clamp,
  compact,
  compareBuckets,
  directProblem,
  healthReason,
  httpOauthAllowed,
  latency,
  loginEndsSoon,
  loginEndsText,
  pct,
  plural,
  probeError,
  ratioPct,
  scopeName,
  skipReason,
  until,
  when,
} from "../lib/format"
import { resetEffect, spendReset } from "../lib/resets"
import { invalidate, useResource } from "../lib/resource"
import { ActivityLog } from "./ActivityLog"
import { CapBar, EstChip, HealthChip, StateMark, planName } from "./Capacity"
import { Button, Confirm, SwitchRow, notifyOk, run } from "./ui"

const GATED = new Set(["disabled", "needs_signin", "locked"])

/** Solid and hatched share of one quota bucket, in the same grammar as the rows. */
export function bucketFill(b: QuotaBucket, cap: AccountCapacity | undefined, now: number): BarFill {
  const expired = b.resets_at ? Date.parse(b.resets_at) <= now : false
  const left = expired ? 100 : clamp(100 - b.used_pct)
  // A gate, a rest or an exclusion keeps every window out of reach: hollow, never solid.
  if (!cap || GATED.has(cap.state) || servesNothing(cap)) return { solid: 0, hatched: left }
  const [kind, scope = ""] = b.key.split(":")
  if (kind === "five_hour") return shortFill(cap) ?? { solid: 0, hatched: left }
  if (kind === "seven_day") return weekFill(cap)
  if (kind === "family_five_hour" || kind === "family_seven_day") {
    const f = cap.families.find((x) => x.family === scope)
    const usable = f && f.eligible ? f.usable_now_pct : 0
    const solid = Math.min(left, usable)
    return { solid, hatched: Math.max(0, left - solid) }
  }
  const open = b.eligible !== false && !cap.exhausted_scopes.includes(scope)
  const solid = open ? Math.min(left, cap.usable_now_pct) : 0
  return { solid, hatched: Math.max(0, left - solid) }
}

/** A last error in plain words: bare router codes are translated, anything else is shown as sent. */
export function plainError(msg: string, provider?: Provider): string {
  const m = msg.trim()
  if (m === "VALIDATION_REQUIRED") return "Needs verification with the provider"
  if (/^[A-Z_]+(:[A-Za-z0-9_:.-]+)?$/.test(m)) return skipReason(m, provider)
  return m
}

/** Reasoning is left out: the output count already includes it. */
function tokensOf(u: UsageTotals): number {
  return u.input_tokens + u.output_tokens + u.cache_read_tokens + u.cache_write_tokens
}

export function usageLine(usage: UsageTotals | undefined, failed: boolean): string {
  if (usage && usage.requests > 0)
    return [plural(usage.requests, "request"), `${compact(tokensOf(usage))} tokens`, usage.cache_read_tokens > 0 ? `${ratioPct(usage.cache_hit_rate)} cached` : null]
      .filter(Boolean)
      .join(" · ")
  return failed ? "Usage unavailable" : "No requests"
}

const COUNT = new Intl.NumberFormat("en-US", { maximumFractionDigits: 2 })

/** Credit balances Google reports for a plan, one line each: kind, amount, and a minimum the balance is under. */
export function creditLines(d: PlanDetails | null | undefined): Array<{ label: string; value: string }> {
  return (d?.credits ?? [])
    .filter((c) => typeof c.amount === "number")
    .map((c) => {
      const amount = c.amount as number
      const min = c.minimum_for_usage
      const under = typeof min === "number" && amount < min ? ` · under the ${COUNT.format(min)} needed to use them` : ""
      return { label: c.credit_type === "GOOGLE_ONE_AI" ? "AI credits" : "Credits", value: `${COUNT.format(amount)}${under}` }
    })
}

const PRIORITIES: RoutingPriority[] = ["use_first", "normal", "save_for_last", "rest"]

/** The toast after a priority change, in plain words. */
export function priorityToast(name: string, p: RoutingPriority): string {
  switch (p) {
    case "use_first":
      return `${name} is used first`
    case "save_for_last":
      return `${name} is saved for last`
    case "rest":
      return `${name} is resting`
    case "normal":
      return `${name} is back to normal`
  }
}

/** How a priority change reaches traffic, as the router applies it. */
export const PRIORITY_NOTE = "Applies to new sessions. Running sessions stay on their account until they end or fail over; Rest moves them now."

// ------------------------------------------------------------------ health

/** How routing treats the account's health: null for a healthy account routing leaves alone. */
export function healthRouting(h: Pick<AccountHealth, "state" | "enforced" | "excluded">): string | null {
  if (h.excluded) return "Excluded"
  if (h.state === "healthy") return null
  if (!h.enforced) return "Flag only"
  if (h.state === "suspect" || h.state === "unverified") return "Ranked last"
  return null
}

/** A provider's error text, when it reads as words: raw bodies (JSON, markup) are never shown, long ones are cut. */
function probeErrorText(e: string | null | undefined): string | null {
  const t = e?.trim()
  if (!t || /^[{[<]/.test(t)) return null
  const plain = plainError(t)
  return plain.length > 140 ? `${plain.slice(0, 139).trimEnd()}…` : plain
}

/** `Passed · 1.2 s`, or `Failed · Out of quota · <the provider's words>`. */
export function probeLine(p: Pick<HealthProbe, "ok" | "error_class" | "error" | "latency_ms">): string {
  if (p.ok) return `Passed · ${latency(p.latency_ms)}`
  const kind = probeError(p.error_class)
  const err = probeErrorText(p.error)
  return ["Failed", kind, err && err.toLowerCase() !== kind.toLowerCase() ? err : null].filter(Boolean).join(" · ")
}

/** `12 failed · 0 served`. */
export function attemptsLine(e: AccountHealth["evidence"]): string | null {
  if (!e) return null
  if (e.failed === 0 && e.succeeded === 0) return "None yet"
  return `${e.failed} failed · ${e.succeeded} served`
}

const PROBE_UNSUPPORTED = "This provider has no test turn"
const PROBE_CONFLICT = "A test turn can't run on this account now"

/** Why a test turn did not run: a 501 in plain words, a 409 in the router's own words. */
export function probeFailure(e: unknown): string {
  if (e instanceof ApiError && e.status === 501) return PROBE_UNSUPPORTED
  if (e instanceof ApiError && e.status === 409) return e.message.trim() || PROBE_CONFLICT
  return errorMessage(e)
}

/** Whether the account serves, as labelled rows, and a test turn on demand when the provider has one. */
function HealthSection({ account, now }: { account: Account; now: number }) {
  const [probe, setProbe] = useState<ProbeResult | null>(null)
  const [busy, setBusy] = useState(false)
  // Set at once on a click, before the button re-renders disabled: a second click never sends a second test turn.
  const inFlight = useRef(false)
  const [error, setError] = useState<string | null>(null)
  const base = account.account_health
  if (!base) return null
  const name = account.label || account.id
  // A test turn just run stands until the refreshed account carries it (or a newer one).
  const seen = base.last_probe ? Date.parse(base.last_probe.at) : Number.NEGATIVE_INFINITY
  const fresh = probe && Date.parse(probe.at) > seen ? probe : null
  const h = fresh ? fresh.account_health : base
  const last: HealthProbe | null = fresh
    ? { at: fresh.at, ok: fresh.ok, error_class: fresh.error_class, error: fresh.error, latency_ms: fresh.latency_ms, model: fresh.model, trigger: "manual" }
    : h.last_probe
  const routing = healthRouting(h)
  const attempts = attemptsLine(h.evidence)
  const reason = healthReason(h.reason)
  // Only an account the router tests on its own has a next test time.
  const next = h.next_probe_at ? until(h.next_probe_at, now) : null
  // A test turn already running (this one, or one the router started) keeps the button pending.
  const pending = busy || h.probing === true

  const runProbe = async () => {
    if (inFlight.current) return
    inFlight.current = true
    setBusy(true)
    setError(null)
    try {
      const r = await post<ProbeResult>(`/api/accounts/${encodeURIComponent(account.id)}/probe`, {})
      setProbe(r)
      invalidate()
    } catch (e) {
      setError(probeFailure(e))
    } finally {
      inFlight.current = false
      setBusy(false)
    }
  }

  return (
    <section className="drw-sec drw-health" aria-labelledby="drw-health-h">
      <h3 id="drw-health-h">Health</h3>
      <dl className="drw-kv">
        <div>
          <dt>State</dt>
          <dd>{h.state === "healthy" ? HEALTH_STATE_WORD.healthy : <HealthChip health={h} reason={false} />}</dd>
        </div>
        {reason ? (
          <div>
            <dt>Reason</dt>
            <dd>{reason}</dd>
          </div>
        ) : null}
        <div>
          <dt>Since</dt>
          <dd className="num">{when(h.since, now)}</dd>
        </div>
        <div>
          <dt>Last served</dt>
          <dd className="num">{h.last_success_at ? ago(h.last_success_at, now) : "Never"}</dd>
        </div>
        {attempts ? (
          <div>
            <dt>Attempts</dt>
            <dd className="num">{attempts}</dd>
          </div>
        ) : null}
        {h.domain ? (
          <div>
            <dt>Domain</dt>
            <dd>
              <span className="mono" translate="no">
                {h.domain}
              </span>
            </dd>
          </div>
        ) : null}
        {routing ? (
          <div>
            <dt>Routing</dt>
            <dd>{routing}</dd>
          </div>
        ) : null}
        <div>
          <dt>Last test turn</dt>
          <dd className="num" aria-live="polite">
            {last ? (
              <>
                {probeLine(last)}
                {last.model ? (
                  <>
                    {" · "}
                    <span className="mono" translate="no">
                      {last.model}
                    </span>
                  </>
                ) : null}
                {" · "}
                <time className="mu" dateTime={last.at} title={when(last.at, now)}>
                  {ago(last.at, now)}
                </time>
              </>
            ) : (
              "None yet"
            )}
          </dd>
        </div>
        {next ? (
          <div>
            <dt>Next test</dt>
            <dd className="num">{next === "now" ? "Due now" : `in ${next}`}</dd>
          </div>
        ) : null}
      </dl>
      {h.probe_supported ? (
        <div className="drw-btns drw-health-acts">
          <Button className="btn btn-sm" aria-label={`Run test turn on ${name}`} disabled={pending} onClick={() => void runProbe()}>
            {pending ? "Testing" : "Run test turn"}
          </Button>
        </div>
      ) : null}
      {error ? (
        <p className="inline-err" role="alert">
          {error}
        </p>
      ) : null}
    </section>
  )
}

/** One locked model of the account; a lock that only lifts on its own schedule can be cleared by hand. */
function ModelLockRow({ account, lock, now }: { account: Account; lock: ModelQuotaLock; now: number }) {
  const [busy, setBusy] = useState(false)
  // Set at once on a click, before the button re-renders disabled: a second click never sends a second clear.
  const inFlight = useRef(false)
  const name = account.label || account.id
  const clear = async () => {
    if (inFlight.current) return
    inFlight.current = true
    setBusy(true)
    try {
      const r = await run(() => post<ModelLockClear>(`/api/accounts/${encodeURIComponent(account.id)}/model-locks/clear`, { model: lock.model }))
      if (r?.cleared) notifyOk(`${name} can try ${lock.model} again`)
      if (r) invalidate()
    } finally {
      inFlight.current = false
      setBusy(false)
    }
  }
  return (
    <div>
      <dt>Model locked</dt>
      <dd className="drw-ml">
        <span>
          <span className="mono" translate="no">
            {lock.model}
          </span>{" "}
          <span className="num mu">for {until(lock.until, now)}</span>
        </span>
        {lock.kind === "hard" ? (
          <Button className="btn btn-sm" aria-label={`Clear the lock on ${lock.model} for ${name}`} disabled={busy} onClick={() => void clear()}>
            Clear
          </Button>
        ) : null}
      </dd>
    </div>
  )
}

function Sparkline({ values, label }: { values: number[]; label: string }) {
  const max = Math.max(...values, 0)
  if (values.length < 2 || max <= 0) return null
  const W = 160
  const H = 28
  const pts = values.map((v, i) => `${((i / (values.length - 1)) * W).toFixed(1)},${(H - 2 - (v / max) * (H - 4)).toFixed(1)}`).join(" ")
  return (
    <svg className="spark" viewBox={`0 0 ${W} ${H}`} role="img" aria-label={label} preserveAspectRatio="none">
      <polyline points={pts} />
    </svg>
  )
}

/** An estimated seat's Gemini windows, read from its Team pool: each bar tagged `est.`. */
function EstimatedBars({ pool, cap, now }: { pool: EstimatedPool; cap: AccountCapacity; now: number }) {
  const rows = [
    { key: "short", label: "Gemini short window", w: pool.short, fill: shortFill(cap), size: "now" as const },
    { key: "week", label: "Gemini week", w: pool.week, fill: weekFill(cap), size: "week" as const },
  ]
  const over = [pool.short, pool.week].some((w) => w?.over_budget)
  return (
    <>
      {rows.map((r) =>
        r.w ? (
          <div className="drw-bucket" key={r.key}>
            <span className="n">
              {r.label} <EstChip />
            </span>
            <span className="v num">{r.w.limited ? "Out" : `${pct(r.w.remaining_pct)} left`}</span>
            <CapBar fill={r.fill ?? { solid: 0, hatched: 0 }} size={r.size} label={`${r.label} (estimated): ${r.w.limited ? "out" : `${pct(r.w.remaining_pct)} left`}`} />
            <span className="sub num">{r.w.resets_at && Date.parse(r.w.resets_at) > now ? `resets in ${until(r.w.resets_at, now)}` : "no reset date"}</span>
          </div>
        ) : null,
      )}
      {over ? (
        <div className="drw-bucket">
          <span className="n">Used more than estimated</span>
        </div>
      ) : null}
    </>
  )
}

export function AccountDrawer({
  account,
  cap: raw,
  pool,
  now,
  onClose,
  onSignin,
  onRename,
}: {
  account: Account | null
  cap: AccountCapacity | undefined
  /** The estimated Team pool the account draws on, when it has estimated windows. */
  pool?: EstimatedPool | null
  now: number
  onClose: () => void
  onSignin: (a: Account) => void
  onRename: (a: Account) => void
}) {
  const open = account !== null
  // Excluded whichever of the capacity and the account says so: the header never reads Ready.
  const cap = raw ? healthCap(raw, account) : undefined
  const usage = useResource<UsageResponse>(open ? "/api/usage?hours=24" : null)
  const series = useResource<UsageSeries>(open ? "/api/usage/series?hours=24&group=target" : null)
  const a = account
  const name = a ? a.label || a.id : ""
  const email = a?.email?.trim() || null
  const key = a ? `acct:${a.id}` : ""
  const totals = a ? usage.data?.by_target[key] : undefined
  const spark = a && series.data ? series.data.points.map((p) => p.values[key]?.requests ?? 0) : []
  const buckets = a ? [...a.buckets].sort((x, y) => compareBuckets(x.key, y.key)) : []
  // One timestamp for both the reading and its staleness.
  const polled = cap?.updated_at ?? a?.last_checked_at ?? null
  const stale = isStale(polled, now)
  // Google's own words on how this plan's quota is set (e.g. by a Workspace admin).
  const override = a?.plan_details?.quota_override
  const quotaNote = override && (override.label?.trim() || override.description?.trim()) ? { label: override.label?.trim(), description: override.description?.trim() } : null
  const credits = creditLines(a?.plan_details)
  const toggle = (body: Record<string, boolean>, ok: string) =>
    run(async () => {
      await patch(`/api/accounts/${encodeURIComponent(a!.id)}`, body)
      invalidate()
    }, ok)

  return (
    <Drawer
      side="right"
      open={open}
      onOpenChange={(o) => {
        if (!o) onClose()
      }}
    >
      <DrawerBackdrop />
      <DrawerContent className="acct-drawer">
        {a ? (
          <>
            <div className="drw-head">
              <div>
                <DrawerTitle>{name}</DrawerTitle>
                <DrawerDescription>
                  {[planName(a.plan_tier, a.plan_tier_pending === true), cap ? null : "No live quota"].filter(Boolean).join(" · ") || "Account"}
                </DrawerDescription>
                {email && email !== name ? <p className="drw-email mu">{email}</p> : null}
              </div>
              <DrawerClose className="btn btn-sm btn-ghost">Close</DrawerClose>
            </div>
            {cap ? (
              <div className="drw-state">
                <StateMark state={cap.state} low={cap.low} resting={isResting(cap)} excluded={isExcluded(cap)} win={planWindow(cap)} />
                {cap.unlock_at && Date.parse(cap.unlock_at) > now && !servesNothing(cap) ? <span className="mu num">back in {until(cap.unlock_at, now)}</span> : null}
              </div>
            ) : null}

            <section className="drw-sec" aria-label="Quota">
              <h3>Quota</h3>
              {cap?.quota_estimated && pool ? <EstimatedBars pool={pool} cap={cap} now={now} /> : null}
              {buckets.length === 0 && cap?.quota_estimated && pool ? null : buckets.length === 0 ? (
                <p className="mu">No live quota</p>
              ) : (
                buckets.map((b) => {
                  const kind = b.key.split(":")[0] ?? ""
                  if (b.eligible === false && b.ineligible_reason === PLAN_NOT_INCLUDED) {
                    // A family the plan leaves out is no quota: no share, no bar, only why.
                    const scope = b.key.split(":")[1]
                    return (
                      <div className="drw-bucket" key={b.key}>
                        <span className="n">{scope ? scopeName(scope) : bucketLabel(b.key, a.provider)}</span>
                        <span className="sub">{skipReason(PLAN_NOT_INCLUDED)}</span>
                      </div>
                    )
                  }
                  const f = bucketFill(b, cap, now)
                  const expired = b.resets_at ? Date.parse(b.resets_at) <= now : false
                  const left = expired ? 100 : clamp(100 - b.used_pct)
                  const lbl = bucketLabel(b.key, a.provider)
                  return (
                    <div className="drw-bucket" key={b.key}>
                      <span className="n">{lbl}</span>
                      <span className="v num">{pct(left)} left</span>
                      <CapBar fill={f} size={kind.endsWith("five_hour") ? "now" : "week"} label={`${lbl}: ${pct(f.solid)} usable now`} />
                      <span className="sub num">
                        {b.eligible === false ? (b.ineligible_reason && b.ineligible_reason !== "VALIDATION_REQUIRED" ? skipReason(b.ineligible_reason, a.provider) : "Needs verification") : b.resets_at ? `resets in ${until(b.resets_at, now)}` : "no reset date"}
                      </span>
                    </div>
                  )
                })
              )}
              {quotaNote ? (
                <div className="drw-bucket drw-plan-note">
                  <span className="n">{quotaNote.label || quotaNote.description}</span>
                  {quotaNote.label && quotaNote.description ? <span className="sub">{quotaNote.description}</span> : null}
                </div>
              ) : null}
            </section>

            <dl className="drw-kv">
              <div>
                <dt>Last poll</dt>
                <dd className={stale ? "a-stale" : undefined}>{polled ? ago(polled, now) : "Never"}{stale ? " · stale" : ""}</dd>
              </div>
              <div>
                <dt>Capacity</dt>
                <dd>{cap?.calibrated ? "Measured from use" : "Estimated from plan"}</dd>
              </div>
              {credits.map((c, i) => (
                <div key={`cr-${i}`}>
                  <dt>{c.label}</dt>
                  <dd className="num">{c.value}</dd>
                </div>
              ))}
              {a.login_ends ? (
                <div>
                  <dt>Login ends</dt>
                  <dd className="num">{loginEndsText(a.login_ends)}</dd>
                </div>
              ) : null}
              <div>
                <dt>24h</dt>
                <dd className="num">
                  {usageLine(totals, !!usage.error && !usage.data)}
                  <Sparkline values={spark} label={`${name} requests per hour, last 24 hours`} />
                </dd>
              </div>
              {a.lock ? (
                <div>
                  <dt>{a.lock.kind === "hard" ? "Out of quota" : "Cooling down"}</dt>
                  <dd className="num">for {until(a.lock.until, now)}</dd>
                </div>
              ) : null}
              {(a.model_locks ?? []).map((l) => (
                <ModelLockRow key={`ml-${l.model}`} account={a} lock={l} now={now} />
              ))}
              {a.last_error ? (
                <div>
                  <dt>Last error</dt>
                  <dd className="err-txt">{directProblem(a)?.full ?? plainError(a.last_error, a.provider)}</dd>
                </div>
              ) : null}
            </dl>

            {a.account_health ? <HealthSection key={a.id} account={a} now={now} /> : null}

            {a.routing_priority !== undefined ? (
              <section className="drw-sec drw-prio" aria-labelledby="drw-prio-h">
                <h3 id="drw-prio-h">Routing priority</h3>
                {/* Pills, not a radio group: arrow keys never change it; a click, Space or Enter does, so no
                    stray key reroutes traffic (or sends running sessions away with Rest). They wrap on a narrow phone. */}
                <div className="chips" role="group" aria-label={`Routing priority for ${name}`}>
                  {PRIORITIES.map((p) => (
                    <Toggle
                      key={p}
                      pressed={a.routing_priority === p}
                      onPressedChange={(on) => {
                        if (!on || p === a.routing_priority) return
                        void run(async () => {
                          await patch(`/api/accounts/${encodeURIComponent(a.id)}`, { routing_priority: p })
                          invalidate()
                        }, priorityToast(name, p))
                      }}
                    >
                      {PRIORITY_WORD[p]}
                    </Toggle>
                  ))}
                </div>
                <p className="note">{PRIORITY_NOTE}</p>
              </section>
            ) : null}

            {a.grants.length > 0 ? (
              <section className="drw-sec" aria-label="Banked resets">
                <h3>Banked resets</h3>
                {a.grants.map((g) => {
                  const blocked = g.effective_mode === "hold" || !g.usable_now
                  return (
                    <div className="drw-grant" key={g.id}>
                      <span className="t">
                        <b>
                          {g.label || "Reset"}
                          {g.scope.type === "scoped" ? ` · ${scopeName(g.scope.value)}` : ""}
                          {g.resets_left > 1 ? ` ×${g.resets_left}` : ""}
                        </b>
                        <span className="sub">
                          {[g.usable_now ? "Ready" : "Not ready", g.effective_mode === "hold" ? "On hold" : g.effective_mode === "auto" ? "Auto" : "Suggest", g.expires_at ? `expires ${when(g.expires_at, now)}` : null].filter(Boolean).join(" · ")}
                        </span>
                      </span>
                      <Confirm
                        trigger="Use reset"
                        triggerLabel={`Use reset: ${g.label} on ${name}`}
                        title={`Use ${g.label} on ${name}?`}
                        description={resetEffect(g)}
                        confirmLabel="Use reset"
                        agentNote={`Redeems banked reset ${g.label} on ${name}`}
                        disabled={blocked}
                        onConfirm={() => spendReset(g.id)}
                      />
                    </div>
                  )
                })}
              </section>
            ) : null}

            <section className="drw-sec" aria-labelledby="drw-act-h">
              <h3 id="drw-act-h">Activity</h3>
              <ActivityLog now={now} limit={10} accountId={a.id} label={`Activity on ${name}`} />
            </section>

            <section className="drw-sec drw-acts" aria-label="Account actions">
              <h3>Actions</h3>
              <div className="drw-btns">
                {a.needs_signin ? (
                  <Button className="btn btn-sm btn-inv" aria-label={`Sign in ${name}`} onClick={() => {
                      onClose()
                      onSignin(a)
                    }}>
                    Sign in
                  </Button>
                ) : loginEndsSoon(a.login_ends, now) ? (
                  <Button className="btn btn-sm" aria-label={`Sign in again to ${name}`} onClick={() => {
                      onClose()
                      onSignin(a)
                    }}>
                    Sign in again
                  </Button>
                ) : null}
                <Button
                  className="btn btn-sm"
                  aria-label={`Check ${name}`}
                  onClick={() =>
                    run(async () => {
                      await post(`/api/accounts/${encodeURIComponent(a.id)}/health`)
                      invalidate()
                    }, `${name} checked`)
                  }
                >
                  Check
                </Button>
                <Button
                  className="btn btn-sm"
                  aria-label={`Rename ${name}`}
                  onClick={() => {
                    onClose()
                    onRename(a)
                  }}
                >
                  Rename
                </Button>
                <Confirm
                  trigger="Remove"
                  triggerClass="btn btn-sm btn-ghost"
                  triggerLabel={`Remove ${name}`}
                  title={`Remove ${name}?`}
                  description="Its sign-in is wiped and it leaves every route."
                  confirmLabel="Remove"
                  onConfirm={async () => {
                    await del(`/api/accounts/${encodeURIComponent(a.id)}`)
                    invalidate()
                    notifyOk(`${name} removed`)
                    onClose()
                  }}
                />
              </div>
              <SwitchRow label={`Enable ${name}`} checked={a.enabled} onChange={(v) => toggle({ enabled: v }, v ? `${name} enabled` : `${name} disabled`)}>
                {a.enabled ? "Enabled" : "Disabled"}
              </SwitchRow>
              {httpOauthAllowed(a.provider) && a.http_oauth_supported ? (
                <SwitchRow
                  label={`HTTP OAuth for ${name}`}
                  checked={a.http_oauth_enabled}
                  agentConfirm={`Switches ${name} between HTTP OAuth and the app connection`}
                  confirmOn={
                    a.provider === "grok"
                      ? {
                          title: `Connect ${name} straight to xAI?`,
                          description: "Coding apps can then use their tools with this plan. xAI hasn't said this is allowed, and could limit or suspend the account.",
                          confirmLabel: "Connect",
                          agentNote: `Connects ${name} straight to xAI`,
                          onConfirm: async () => {
                            await patch(`/api/accounts/${encodeURIComponent(a.id)}`, { http_oauth_enabled: true })
                            invalidate()
                            notifyOk("HTTP OAuth on")
                          },
                        }
                      : undefined
                  }
                  onChange={(v) => toggle({ http_oauth_enabled: v }, v ? "HTTP OAuth on" : "Back to the app connection")}
                >
                  <span>{a.http_oauth_enabled ? "HTTP OAuth" : "Through the app"}</span>
                </SwitchRow>
              ) : (
                <span className="tag tag-mu">App connection only</span>
              )}
            </section>
          </>
        ) : null}
      </DrawerContent>
    </Drawer>
  )
}
