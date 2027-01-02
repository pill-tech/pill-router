import { useLayoutEffect, useRef, useState } from "react"
import type { Account, AccountCapacity, ApiProvider, ModelRoute, OverviewResponse, PoolCapacitySnapshot, ResetsResponse } from "../api/types"
import { isDemo } from "../api/client"
import { AccountDrawer } from "../components/AccountDrawer"
import { ActivityLog } from "../components/ActivityLog"
import { AccountList, EstChip, ProviderHead, plansName, type RowAction } from "../components/Capacity"
import { BlockError, Empty, ReloadNotice, Skel, Stamp } from "../components/ui"
import { modelBreakerOpen, routesServedBy } from "../lib/breakers"
import { backAt, isExcluded, isResting, laneAccounts, laneOfModel, leadSentence, poolOfSeat, poolQuotaKnown, providerDomId, providerKey, providerLabel, snapshotOf, stripUnlock } from "../lib/capacity"
import { HEALTH_REASON_WORD, accountName, healthReason, hours, loginEndsText, pct, plural, providerShort, ratioPct, usd, when } from "../lib/format"
import { domainKey, drainedDomains, isHealthAttention, type DomainDrain } from "../lib/health"
import { focusRecommendation, scheduledAt } from "../lib/resets"
import { useNow, useResource } from "../lib/resource"
import { Link, navigate } from "../lib/router"

/** Plain-English banner line for an API provider's credit warning. */
export function creditBanner(p: ApiProvider): string | null {
  const w = p.health?.credit_warning
  if (!w) return null
  const name = p.name || p.id
  return w.kind === "exhausted" ? `${name} is out of credit` : `${name} is low on credit`
}

/**
 * A custom API counts as up when it is enabled, not refused provider-wide, and serves at least one
 * of its routes (an API no route uses yet counts as up).
 */
export function isProviderUp(p: ApiProvider, routes: ModelRoute[]): boolean {
  if (!p.enabled || p.health?.available === false) return false
  const served = routesServedBy(p, routes)
  return served.length === 0 || served.some((r) => !modelBreakerOpen(p, r.model))
}

export interface Alert {
  key: string
  rank: number
  text: string
  detail?: string
  mono?: boolean
  to: string
  action: string
  primary?: boolean
  /** The accounts still work: a warning in ink, as in the activity log, never Signal. */
  warn?: boolean
}

/** `tenant-a.example · AI Ultra · 2 accounts`: a drained Workspace domain as one line. */
export function domainLine(d: Pick<DomainDrain, "domain" | "plan_tier" | "count">): string {
  return [d.domain, plansName(d.plan_tier) || null, plural(d.count, "account")].filter(Boolean).join(" · ")
}

/**
 * At most `max` alerts, most urgent first: out-of-credit APIs, accounts that need a sign-in, accounts to
 * verify, low credit, drained Workspace domains and broken accounts, Claude logins that end soon (they still work), locked accounts,
 * then suspect accounts.
 * Several accounts in the same state share one alert; a drained domain is one alert, never one per seat.
 * Health alerts come from the `account_health` and `tenant_drain` items only, never from a bare count. A seat is left
 * to its domain's alert only while it is one of that domain's drained seats; an excluded account is never "locked".
 */
export function overviewAlerts(ov: OverviewResponse, snapshot: PoolCapacitySnapshot, apis: ApiProvider[], max = 3): { shown: Alert[]; more: number } {
  const out: Alert[] = []
  const name = (id: string) => accountName(id, ov.accounts)
  for (const p of apis) {
    const w = p.health?.credit_warning
    if (!w) continue
    out.push({ key: `credit-${p.id}`, rank: w.kind === "exhausted" ? 0 : 3, text: creditBanner(p)!, detail: w.model, mono: true, to: "/accounts", action: "Open accounts" })
  }
  const flags = ov.summary.attention
  const signin = flags.filter((a) => a.kind === "needs_signin").map((a) => (a as { account_id: string }).account_id)
  const verify = flags.filter((a) => a.kind === "validation_required").map((a) => (a as { account_id: string }).account_id)
  if (signin.length === 1) out.push({ key: "signin", rank: 1, text: `${name(signin[0]!)} needs sign-in`, to: `/accounts?signin=${encodeURIComponent(signin[0]!)}`, action: "Sign in", primary: true })
  else if (signin.length > 1) out.push({ key: "signin", rank: 1, text: `${signin.length} accounts need sign-in`, to: "/accounts", action: "Open accounts" })
  if (verify.length === 1) out.push({ key: "verify", rank: 2, text: `${name(verify[0]!)} needs verification`, to: "/accounts", action: "Open accounts" })
  else if (verify.length > 1) out.push({ key: "verify", rank: 2, text: `${verify.length} accounts need verification`, to: "/accounts", action: "Open accounts" })
  const ending = flags.find((a) => a.kind === "logins_ending")
  if (ending && ending.accounts.length > 0) {
    const [id, ...rest] = ending.accounts
    const alert = { key: "logins", rank: 3.7, detail: loginEndsText(ending), warn: true }
    if (rest.length === 0) out.push({ ...alert, text: `${name(id!)} login ends soon`, to: `/accounts?signin=${encodeURIComponent(id!)}`, action: "Sign in again" })
    else out.push({ ...alert, text: `${ending.accounts.length} Claude logins end soon`, to: "/accounts", action: "Open accounts" })
  }
  // A drained domain is one alert, and its drained seats get none of their own. A seat whose domain recovered keeps
  // its own alert, even while it names that domain.
  const drained = drainedDomains(ov.summary)
  const inDrain = new Set(drained.flatMap((d) => d.accounts))
  for (const d of drained) out.push({ key: `drain-${domainKey(d.domain)}`, rank: 3.5, text: HEALTH_REASON_WORD.TENANT_DRAIN, detail: domainLine(d), to: "/accounts", action: "Open accounts" })
  // An account that needs a sign-in or a verification already has that alert.
  const gated = new Set([...signin, ...verify])
  const health = flags
    .filter(isHealthAttention)
    .filter((a) => !inDrain.has(a.account_id) && !gated.has(a.account_id))
  const broken = health.filter((a) => a.state === "broken").length
  if (health.length === 1) {
    const h = health[0]!
    out.push({ key: "health", rank: h.state === "broken" ? 3.5 : 4.5, text: `${name(h.account_id)} is ${h.state}`, detail: healthReason(h.reason) ?? undefined, to: "/accounts", action: "Open accounts" })
  } else if (health.length > 1) {
    const detail = [broken ? `${broken} broken` : null, health.length - broken ? `${health.length - broken} suspect` : null].filter(Boolean).join(" · ")
    out.push({ key: "health", rank: broken ? 3.5 : 4.5, text: `${health.length} accounts are unhealthy`, detail, to: "/accounts", action: "Open accounts" })
  }
  // An excluded account can still hold a lock, which is not why it serves nothing.
  const excluded = new Set(ov.accounts.filter((a) => a.account_health?.excluded === true || !!a.direct_problem).map((a) => a.id))
  const locked = snapshot.accounts.filter((a) => a.state === "locked" && !isExcluded(a) && !excluded.has(a.account_id))
  if (locked.length === 1) out.push({ key: "locked", rank: 4, text: `${locked[0]!.label} is locked`, to: "/accounts", action: "Open accounts" })
  else if (locked.length > 1) out.push({ key: "locked", rank: 4, text: `${locked.length} accounts are locked`, to: "/accounts", action: "Open accounts" })
  out.sort((a, b) => a.rank - b.rank)
  return { shown: out.slice(0, max), more: Math.max(0, out.length - max) }
}

/** The one action for an account row: sign in, use a ready reset, or open its details. */
export function rowAction(cap: AccountCapacity, account: Account | undefined, onOpen: (id: string) => void): RowAction {
  const name = cap.label || cap.account_id
  if (cap.state === "needs_signin")
    return { label: "Sign in", aria: `Sign in ${name}`, primary: true, onClick: () => navigate(`/accounts?signin=${encodeURIComponent(cap.account_id)}`) }
  const ready = account?.grants.some((g) => g.usable_now && g.effective_mode !== "hold")
  // A resting or excluded account takes no requests: a reset on it buys nothing until it is back in rotation.
  if (ready && !isResting(cap) && !isExcluded(cap) && (cap.state === "waiting_5h" || cap.state === "week_spent" || cap.state === "group_spent" || cap.low))
    return { label: "Use reset", aria: `Use reset on ${name}`, onClick: () => navigate("/forecast") }
  return { label: "Details", aria: `Details for ${name}`, onClick: () => onOpen(cap.account_id) }
}

export function Overview() {
  const now = useNow()
  const ov = useResource<OverviewResponse>("/api/overview")
  const providers = useResource<{ providers: ApiProvider[] }>("/api/providers")
  const resets = useResource<ResetsResponse>("/api/resets")
  const [openId, setOpenId] = useState<string | null>(null)

  const data = ov.data
  const accounts = data?.accounts ?? []
  const snapshot = data ? snapshotOf(data, now) : null
  const lead = snapshot && data ? leadSentence(snapshot, data.summary.runway, now) : null
  const apis = providers.data?.providers ?? []
  const [allAlerts, setAllAlerts] = useState(false)
  // Expanding adds alerts above the toggle; keep the focused toggle on screen on a phone.
  const alertsToggle = useRef<HTMLButtonElement>(null)
  useLayoutEffect(() => {
    if (allAlerts) alertsToggle.current?.scrollIntoView({ block: "nearest" })
  }, [allAlerts])
  const alerts = data && snapshot ? overviewAlerts(data, snapshot, apis, allAlerts ? Number.POSITIVE_INFINITY : 3) : { shown: [], more: 0 }
  // Plan weights are not comparable across vendors, so the stat follows the headline's provider, never an average.
  const leadCap = lead?.provider ?? null
  // Beside "<lead> usable now": the lead's own unlock while it has nothing usable, and any other provider's named.
  const unlock = snapshot ? stripUnlock(snapshot, leadCap, now) : null
  const u24 = data?.summary.usage_24h
  const cacheRate = u24?.cache_hit_rate ?? data?.summary.cache_hit_rate_24h ?? 0
  const focus = focusRecommendation(resets.data?.plan.recommendations ?? [])
  const byId = new Map(accounts.map((a) => [a.id, a]))
  const opened = openId ? (byId.get(openId) ?? null) : null

  return (
    <>
      <div className="tbar">
        <h1>Overview</h1>
        {isDemo ? <span className="demo-flag">Demo</span> : null}
        <Stamp at={ov.updatedAt} loading={ov.loading && !!data} />
      </div>

      <ReloadNotice resources={[ov, providers, resets]} />

      {ov.error && !data ? (
        <BlockError error={ov.error} what="the overview" onRetry={ov.reload} />
      ) : !data || !snapshot ? (
        <div className="answer" role="status" aria-label="Loading overview">
          <Skel w="min(420px, 80%)" h={40} />
          <Skel w={240} h={24} />
        </div>
      ) : (
        <>
          <div className="answer">
            <h2 className="lead">
              {lead ? (
                <>
                  <span className="hit">{lead.hit}</span>
                  {lead.provider.quota_estimated && poolQuotaKnown(lead.provider) ? <EstChip /> : null} <span className="rest">{lead.rest}</span>
                </>
              ) : (
                <span className="rest">No subscription accounts yet</span>
              )}
            </h2>
            {lead && lead.others.length > 0 ? (
              <p className="also">
                {lead.others.map((o) => (
                  <span key={o.label}>
                    {o.label} <b>{o.text}</b>
                    {o.estimated ? <EstChip /> : null}
                  </span>
                ))}
              </p>
            ) : null}
          </div>

          <div className="strip">
            <div>
              <span className="lbl">{leadCap ? `${providerLabel(leadCap)} usable now` : "Usable now"}</span>
              <span className="v">
                {leadCap && poolQuotaKnown(leadCap) ? pct(leadCap.usable_now_pct) : "—"}
                {leadCap?.quota_estimated && poolQuotaKnown(leadCap) ? <EstChip /> : null}
              </span>
              {leadCap && poolQuotaKnown(leadCap) && leadCap.trapped_week_pct > 0 ? <span className="sub">{pct(leadCap.trapped_week_pct)} trapped this week</span> : null}
            </div>
            <div>
              <span className="lbl">{unlock && leadCap && !unlock.other ? `${providerLabel(leadCap)} next unlock` : "Next unlock"}</span>
              <span className="v">
                {unlock ? backAt(unlock.at, now) : "None soon"}
                {unlock?.estimated ? <EstChip /> : null}
              </span>
              {unlock ? (
                <span className="sub">
                  {unlock.other ? `${providerLabel(snapshot.providers.find((p) => providerKey(p) === unlock.key) ?? { provider: unlock.provider, group: unlock.group })} · ` : ""}
                  {unlock.account_label}
                  {unlock.adds_pool_pct > 0 ? ` · +${pct(unlock.adds_pool_pct)} pool` : ""}
                </span>
              ) : null}
            </div>
            <div>
              <span className="lbl">Paid API, 24h</span>
              <span className="v">{usd(u24?.actual_api_usd ?? 0)}</span>
              {u24 && u24.saved_vs_api_usd > 0 ? <span className="sub">{usd(u24.saved_vs_api_usd)} saved</span> : null}
            </div>
            <div>
              <span className="lbl">Cache hit, 24h</span>
              <span className="v">{u24 && u24.requests === 0 ? "—" : ratioPct(cacheRate)}</span>
              {u24 && u24.requests > 0 ? <span className="sub">{plural(u24.requests, "request")}</span> : null}
            </div>
          </div>

          {alerts.shown.map((a) => {
            const said = (
              <>
                {a.text}
                {a.detail ? (
                  <span className={a.mono ? "mu mono" : "mu"} translate={a.mono ? "no" : undefined}>
                    {a.detail}
                  </span>
                ) : null}
              </>
            )
            return (
              <div className="attn" key={a.key} role="alert">
                <span className="msg">
                  <span className={a.warn ? "dot" : "dot dot-sig"} />
                  {a.warn ? <span className="msg-warn">{said}</span> : said}
                </span>
                <Link className={a.primary ? "btn btn-inv btn-sm" : "btn btn-sm"} to={a.to}>
                  {a.action}
                </Link>
              </div>
            )
          })}
          {alerts.more > 0 || allAlerts ? (
            <p className="attn-more mu">
              <button ref={alertsToggle} type="button" className="btn btn-sm" aria-expanded={allAlerts} onClick={() => setAllAlerts((v) => !v)}>
                {allAlerts ? "Show fewer alerts" : `Show ${plural(alerts.more, "more alert")}`}
              </button>
            </p>
          ) : null}

          {focus ? (
            <section className="advisor" aria-label="Reset advice">
              <div className="adv-t">
                <span className="lbl">Reset advice</span>
                <b>
                  {focus.action.type === "spend_now" ? "Use" : "Plan to use"} {focus.label} on {accountName(focus.account_id, accounts)}
                  {focus.action.type === "spend_now" ? " now" : scheduledAt(focus) ? ` ${when(scheduledAt(focus), now)}` : ""}
                </b>
                <span className="sub">
                  {[focus.reason, focus.hours_gained > 0 ? `+${hours(focus.hours_gained)} of ${providerShort[focus.provider] ?? focus.provider}` : null].filter(Boolean).join(" · ")}
                </span>
              </div>
              <Link className="btn btn-sm" to="/forecast">
                Open forecast
              </Link>
            </section>
          ) : null}

          {snapshot.providers.length === 0 ? (
            <Empty
              action={
                <Link className="btn btn-inv btn-sm" to="/accounts?add=1">
                  Add account
                </Link>
              }
            />
          ) : (
            <div className="pblocks">
              {snapshot.providers.map((p) => {
                // Each Antigravity lane is a pool of its own: its accounts, read on its families alone.
                const caps = laneAccounts(snapshot.accounts, p)
                if (caps.length === 0) return null
                // The next account for the first model this pool serves (a Gemini model for the Gemini lane). The router may
                // still try an excluded account first: the one behind it is next.
                const out = new Set(caps.filter(isExcluded).map((c) => c.account_id))
                const first = (data.next_up ?? []).find(
                  (n) => n.next?.kind === "subscription" && n.next.provider === p.provider && (!p.group || laneOfModel(n.resolved || n.model) === p.group),
                )
                const nextId =
                  [first?.next, ...(first?.alternates ?? [])]
                    .map((t) => (t?.kind === "subscription" && t.provider === p.provider ? t.account_id : null))
                    .find((id) => id && !out.has(id)) ?? null
                return (
                  <section className="pblock" key={providerKey(p)} aria-labelledby={providerDomId(p)}>
                    <ProviderHead cap={p} accounts={caps} pools={snapshot.estimates} now={now} />
                    <AccountList
                      provider={p.provider}
                      name={p.group ? providerLabel(p, true) : undefined}
                      caps={caps}
                      accounts={byId}
                      now={now}
                      nextId={nextId}
                      onOpen={setOpenId}
                      actionFor={(c) => rowAction(c, byId.get(c.account_id), setOpenId)}
                      pools={snapshot.estimates}
                    />
                  </section>
                )
              })}
            </div>
          )}

          <section className="sec" aria-labelledby="act-h">
            <div className="sec-h">
              <h2 id="act-h">Recent activity</h2>
            </div>
            <ActivityLog now={now} limit={15} filters label="Recent activity" />
          </section>
        </>
      )}

      <AccountDrawer
        account={opened}
        cap={opened ? snapshot?.accounts.find((c) => c.account_id === opened.id) : undefined}
        pool={opened ? poolOfSeat(snapshot?.estimates, opened.id) : null}
        now={now}
        onClose={() => setOpenId(null)}
        onSignin={(a) => navigate(`/accounts?signin=${encodeURIComponent(a.id)}`)}
        onRename={(a) => navigate(`/accounts?rename=${encodeURIComponent(a.id)}`)}
      />
    </>
  )
}
