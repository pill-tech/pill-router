import { Drawer, DrawerBackdrop, DrawerClose, DrawerContent, DrawerDescription, DrawerTitle } from "@ui-sdk/react/drawer"
import { Toggle } from "@ui-sdk/react/toggle"
import { del, patch, post } from "../api/client"
import type { Account, AccountCapacity, PlanDetails, QuotaBucket, RoutingPriority, UsageResponse, UsageSeries, UsageTotals } from "../api/types"
import { PLAN_NOT_INCLUDED, PRIORITY_WORD, isResting, isStale, shortFill, weekFill, type BarFill } from "../lib/capacity"
import { ago, bucketLabel, clamp, compact, compareBuckets, httpOauthAllowed, pct, plural, ratioPct, scopeName, skipReason, until, when } from "../lib/format"
import { resetEffect, spendReset } from "../lib/resets"
import { invalidate, useResource } from "../lib/resource"
import { ActivityLog } from "./ActivityLog"
import { CapBar, StateMark, planName } from "./Capacity"
import { Button, Confirm, SwitchRow, notifyOk, run } from "./ui"

const GATED = new Set(["disabled", "needs_signin", "locked"])

/** Solid and hatched share of one quota bucket, in the same grammar as the rows. */
export function bucketFill(b: QuotaBucket, cap: AccountCapacity | undefined, now: number): BarFill {
  const expired = b.resets_at ? Date.parse(b.resets_at) <= now : false
  const left = expired ? 100 : clamp(100 - b.used_pct)
  // A gate or a rest keeps every window out of reach: hollow, never solid.
  if (!cap || GATED.has(cap.state) || isResting(cap)) return { solid: 0, hatched: left }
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
export function plainError(msg: string): string {
  const m = msg.trim()
  if (m === "VALIDATION_REQUIRED") return "Needs verification with the provider"
  if (/^[A-Z_]+(:[A-Za-z0-9_:.-]+)?$/.test(m)) return skipReason(m)
  return m
}

function tokensOf(u: UsageTotals): number {
  return u.input_tokens + u.output_tokens + u.reasoning_tokens + u.cache_read_tokens + u.cache_write_tokens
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

export function AccountDrawer({
  account,
  cap,
  now,
  onClose,
  onSignin,
  onRename,
}: {
  account: Account | null
  cap: AccountCapacity | undefined
  now: number
  onClose: () => void
  onSignin: (a: Account) => void
  onRename: (a: Account) => void
}) {
  const open = account !== null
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
                <StateMark state={cap.state} low={cap.low} resting={isResting(cap)} />
                {cap.unlock_at && Date.parse(cap.unlock_at) > now && !isResting(cap) ? <span className="mu num">back in {until(cap.unlock_at, now)}</span> : null}
              </div>
            ) : null}

            <section className="drw-sec" aria-label="Quota">
              <h3>Quota</h3>
              {buckets.length === 0 ? (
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
                        {b.eligible === false ? (b.ineligible_reason && b.ineligible_reason !== "VALIDATION_REQUIRED" ? skipReason(b.ineligible_reason) : "Needs verification") : b.resets_at ? `resets in ${until(b.resets_at, now)}` : "no reset date"}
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
                <div key={`ml-${l.model}`}>
                  <dt>Model locked</dt>
                  <dd>
                    <span className="mono" translate="no">
                      {l.model}
                    </span>{" "}
                    <span className="num mu">for {until(l.until, now)}</span>
                  </dd>
                </div>
              ))}
              {a.last_error ? (
                <div>
                  <dt>Last error</dt>
                  <dd className="err-txt">{plainError(a.last_error)}</dd>
                </div>
              ) : null}
            </dl>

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
