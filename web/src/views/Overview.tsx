import { Collapsible, CollapsiblePanel, CollapsibleTrigger } from "@ui-sdk/react/collapsible"
import type { Account, AccountAttention, ApiProvider, Attention, ModelRoute, OverviewResponse, Provider, UsageResponse } from "../api/types"
import { isDemo } from "../api/client"
import { Icon } from "../components/Icon"
import { Bar, BlockError, Empty, ReloadNotice, Skel, Stamp } from "../components/ui"
import {
  PROVIDERS,
  bucketLabel,
  compareBuckets,
  clamp,
  isLive,
  pct,
  providerName,
  providerShort,
  ratioPct,
  statusLabel,
  until,
} from "../lib/format"
import { modelBreakerOpen, routesServedBy } from "../lib/breakers"
import { runwayLabel, runwayState, sortRunway } from "../lib/runway"
import { useNow, useResource } from "../lib/resource"
import { Link } from "../lib/router"
import { useRoutes } from "../lib/routes"

interface Pooled {
  key: string
  remaining: number
  resetsAt: string | null
}

export function pooledBuckets(accounts: Account[]): Pooled[] {
  const live = accounts.filter(isLive)
  const keys = [...new Set(live.flatMap((a) => a.buckets.map((b) => b.key)))].sort(compareBuckets)
  return keys.map((key) => {
    const bs = live.flatMap((a) => a.buckets.filter((b) => b.key === key))
    const used = bs.reduce((s, b) => s + b.used_pct, 0) / bs.length
    const resets = bs.map((b) => b.resets_at).filter((x): x is string => !!x).sort()
    return { key, remaining: clamp(100 - used), resetsAt: resets[0] ?? null }
  })
}

function burnShare(provider: Provider, routes: Record<string, ModelRoute>, usage: UsageResponse | undefined) {
  if (!usage) return []
  const models = Object.values(routes)
    .filter((r) => r.tiers.some((t) => t.target.kind === "subscription_pool" && t.target.provider === provider))
    .map((r) => r.model)
  const rows = models.map((m) => ({ model: m, v: usage.by_model[m]?.api_equiv_usd ?? 0 })).filter((r) => r.v > 0)
  const total = rows.reduce((s, r) => s + r.v, 0)
  return rows.sort((a, b) => b.v - a.v).map((r) => ({ model: r.model, share: r.v / total }))
}

function ProviderGroup({
  provider,
  accounts,
  routes,
  usage,
  now,
}: {
  provider: Provider
  accounts: Account[]
  routes: Record<string, ModelRoute>
  usage: UsageResponse | undefined
  now: number
}) {
  const live = accounts.filter(isLive)
  const pooled = pooledBuckets(accounts)
  const burn = burnShare(provider, routes, usage)
  return (
    <section className="group" aria-labelledby={`g-${provider}`}>
      <div className="group-h">
        <h3 id={`g-${provider}`}>{providerName[provider]}</h3>
        <span className="mu num">
          {live.length} of {accounts.length}
        </span>
      </div>
      {pooled.length === 0 ? (
        <div className="lrow">
          <span className="n mu">No live quota</span>
          <span className="v mu">—</span>
        </div>
      ) : (
        pooled.map((b) => (
          <div className="lrow" key={b.key}>
            <span className="n">
              {bucketLabel(b.key, provider)}
              <span>resets in {until(b.resetsAt, now)}</span>
            </span>
            <span className="v">{pct(b.remaining)} left</span>
            <Bar value={b.remaining} low={b.remaining < 20} />
          </div>
        ))
      )}
      {burn.length > 0 ? (
        <div className="burn">
          <span>Burn</span>
          {burn.map((r) => (
            <span key={r.model}>
              <span className="mono" translate="no">{r.model}</span> <b>{ratioPct(r.share)}</b>
            </span>
          ))}
        </div>
      ) : null}
      <Collapsible>
        <CollapsibleTrigger aria-label={`${providerName[provider]} accounts`}>
          Accounts
          <Icon name="down" size="sm" />
        </CollapsibleTrigger>
        <CollapsiblePanel className="acct-rows">
          {accounts.map((a) => {
            const off = !isLive(a)
            return (
              <div className={off ? "arow off" : "arow"} key={a.id}>
                <span>{a.label}</span>
                {off ? (
                  <span>{statusLabel(a)}</span>
                ) : (
                  <span className="figs">
                    {[...a.buckets]
                      .sort((x, y) => compareBuckets(x.key, y.key))
                      .map((b) => (
                        <span key={b.key}>
                          {bucketLabel(b.key, provider)} <b>{pct(clamp(100 - b.used_pct))}</b>
                        </span>
                      ))}
                  </span>
                )}
              </div>
            )
          })}
        </CollapsiblePanel>
      </Collapsible>
    </section>
  )
}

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

export function Overview() {
  const now = useNow()
  const ov = useResource<OverviewResponse>("/api/overview")
  const usage = useResource<UsageResponse>("/api/usage?hours=24")
  const providers = useResource<{ providers: ApiProvider[] }>("/api/providers")
  const { routes } = useRoutes()

  const data = ov.data
  const accounts = data?.accounts ?? []
  const runway = sortRunway(data?.summary.runway ?? [])
  const lead = runway[0]
  const others = runway.slice(1)
  const flagged = (data?.summary.attention ?? []).filter(
    (a: Attention): a is AccountAttention => a.kind === "needs_signin" || a.kind === "validation_required",
  )
  const groups = PROVIDERS.filter((p) => accounts.some((a) => a.provider === p))
  const apis = providers.data?.providers ?? []
  const routeList = Object.values(routes)
  const apisUp = apis.filter((p) => isProviderUp(p, routeList)).length
  const credit = apis.filter((p) => p.health?.credit_warning)

  return (
    <>
      <div className="tbar">
        <h1>Overview</h1>
        {isDemo ? <span className="demo-flag">Demo</span> : null}
        <Stamp at={ov.updatedAt} loading={ov.loading && !!data} />
      </div>

      <ReloadNotice resources={[ov, usage, providers]} />

      {ov.error && !data ? (
        <BlockError error={ov.error} what="the overview" onRetry={ov.reload} />
      ) : !data ? (
        <div className="answer" role="status" aria-label="Loading overview">
          <Skel w="min(420px, 80%)" h={40} />
          <Skel w={240} h={24} />
        </div>
      ) : (
        <>
          <div className="answer">
            <h2 className="lead">
              {lead && runwayState(lead) === "idle" ? (
                <span className="rest">No usage yet</span>
              ) : lead ? (
                <>
                  <span className="hit">{runwayLabel(lead)}</span>{" "}
                  <span className="rest">
                    of {providerShort[lead.provider]}
                    {runwayState(lead) === "depletes" ? " left" : ""}
                  </span>
                </>
              ) : (
                <span className="rest">No subscription accounts yet</span>
              )}
            </h2>
            {others.length > 0 ? (
              <p className="also">
                {others.map((r) => (
                  <span key={r.provider}>
                    {providerShort[r.provider]} <b>{runwayLabel(r) ?? "—"}</b>
                  </span>
                ))}
              </p>
            ) : null}
          </div>

          <div className="strip">
            <div>
              <span className="lbl">Cache hit, 24h</span>
              <span className="v">{usage.data && usage.data.overall.requests === 0 ? "—" : ratioPct(data.summary.cache_hit_rate_24h)}</span>
            </div>
            <div>
              <span className="lbl">Accounts live</span>
              <span className="v">
                {accounts.filter(isLive).length} of {accounts.length}
              </span>
            </div>
            <div>
              <span className="lbl">Custom APIs up</span>
              <span className="v">{providers.data ? `${apisUp} of ${apis.length}` : "—"}</span>
            </div>
            <div>
              <span className="lbl">Auto-consume</span>
              <span className="v">{data.summary.auto_consume_enabled ? "On" : "Off"}</span>
            </div>
          </div>

          {flagged.map((f) => {
            const acct = accounts.find((a) => a.id === f.account_id)
            const name = acct?.label || f.account_id
            return (
              <div className="attn" key={`${f.kind}-${f.account_id}`} role="alert">
                <span className="msg">
                  <span className="dot dot-sig" />
                  {f.kind === "needs_signin" ? `${name} needs sign-in` : `${name} needs verification`}
                </span>
                {f.kind === "needs_signin" ? (
                  <Link className="btn btn-inv btn-sm" to={`/accounts?signin=${encodeURIComponent(f.account_id)}`}>
                    Sign in
                  </Link>
                ) : (
                  <Link className="btn btn-sm" to="/accounts">
                    Open accounts
                  </Link>
                )}
              </div>
            )
          })}

          {credit.map((p) => (
            <div className="attn" key={`credit-${p.id}`} role="alert">
              <span className="msg">
                <span className="dot dot-sig" />
                {creditBanner(p)}
                <span className="mu mono" translate="no">
                  {p.health?.credit_warning?.model}
                </span>
              </span>
              <Link className="btn btn-sm" to="/accounts">
                Open accounts
              </Link>
            </div>
          ))}

          {groups.length === 0 ? (
            <Empty
              action={
                <Link className="btn btn-inv btn-sm" to="/accounts?add=1">
                  Add account
                </Link>
              }
            />
          ) : (
            <div className="ledger">
              {groups.map((p) => (
                <ProviderGroup
                  key={p}
                  provider={p}
                  accounts={accounts.filter((a) => a.provider === p)}
                  routes={routes}
                  usage={usage.data}
                  now={now}
                />
              ))}
            </div>
          )}
        </>
      )}
    </>
  )
}
