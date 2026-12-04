import { useState } from "react"
import { isDemo } from "../api/client"
import type { Account, ApiProvider, ErrorsResponse, UsageResponse } from "../api/types"
import { Bar, BlockError, Empty, Loading, ReloadNotice, Seg, Skel, Stamp } from "../components/ui"
import { compact, ratioPct, targetName, usd, when } from "../lib/format"
import { useNow, useResource } from "../lib/resource"

type Window = "24" | "168" | "720"

const WINDOW_LABEL: Record<Window, string> = { "24": "24h", "168": "7 days", "720": "30 days" }

export function Usage() {
  const now = useNow()
  const [win, setWin] = useState<Window>("24")
  const usage = useResource<UsageResponse>(`/api/usage?hours=${win}`)
  const errors = useResource<ErrorsResponse>("/api/errors?limit=50")
  const providers = useResource<{ providers: ApiProvider[] }>("/api/providers")
  const accounts = useResource<{ accounts: Account[] }>("/api/accounts")
  const u = usage.data
  const accts = accounts.data?.accounts
  const provs = providers.data?.providers
  const models = Object.entries(u?.by_model ?? {}).sort((a, b) => b[1].requests - a[1].requests)
  const targets = Object.entries(u?.by_target ?? {}).sort((a, b) => b[1].requests - a[1].requests)
  const capped = (provs ?? []).filter((p) => p.daily_cap_usd != null || p.monthly_cap_usd != null || (p.health?.spend_today_usd ?? 0) > 0)

  return (
    <>
      <div className="tbar">
        <h1>Usage</h1>
        {isDemo ? <span className="demo-flag">Demo</span> : null}
        <Seg
          label="Window"
          size="sm"
          value={win}
          onChange={setWin}
          items={(Object.keys(WINDOW_LABEL) as Window[]).map((w) => ({ value: w, label: WINDOW_LABEL[w] }))}
        />
      </div>

      <ReloadNotice resources={[usage, errors, providers, accounts]} />

      {usage.error && !u ? (
        <BlockError error={usage.error} what="usage" onRetry={usage.reload} />
      ) : !u ? (
        <div className="answer" role="status" aria-label="Loading usage">
          <Skel w="min(320px, 70%)" h={40} />
          <Skel w={280} h={24} />
        </div>
      ) : (
        <div className="answer">
          <h2 className="lead">
            {u.overall.requests > 0 ? (
              <>
                <span className="hit">{ratioPct(u.overall.cache_hit_rate)}</span> <span className="rest">cache hit</span>
              </>
            ) : (
              <span className="rest">No requests in the last {WINDOW_LABEL[win]}</span>
            )}
          </h2>
          <p className="also">
            <span>
              <b>{u.overall.requests.toLocaleString("en-US")}</b> requests
            </span>
            <span>
              <b>{usd(u.overall.subscription_value_usd)}</b> subscription value
            </span>
            <span>
              <b>{usd(u.overall.paid_api_usd)}</b> paid API
            </span>
          </p>
        </div>
      )}

      <section className="sec" aria-labelledby="models-h" style={{ marginTop: 8 }}>
        <div className="sec-h">
          <h2 id="models-h">By model</h2>
          <Stamp at={usage.updatedAt} loading={usage.loading && !!u} />
        </div>
        {!u ? (
          usage.error ? null : <Loading label="Loading models" />
        ) : models.length === 0 ? (
          <Empty>No requests in this window.</Empty>
        ) : (
          <div className="rows">
            <div className="row head usage-row" aria-hidden="true">
              <span>Model</span>
              <span className="r opt2">Requests</span>
              <span className="r">Cached</span>
              <span className="r opt">Uncached</span>
              <span className="r">Cache hit</span>
            </div>
            {models.map(([m, t]) => (
              <div className="row usage-row" key={m}>
                <span className="t">
                  <b className="mono" translate="no">{m}</b>
                  <span className="sub">
                    {usd(t.api_equiv_usd)} value{t.actual_api_usd > 0 ? ` · ${usd(t.actual_api_usd)} paid` : ""}
                  </span>
                </span>
                <span className="r num opt2">{t.requests.toLocaleString("en-US")}</span>
                <span className="r num">{compact(t.cache_read_tokens)}</span>
                <span className="r num opt">{compact(t.input_tokens + t.cache_write_tokens)}</span>
                <span className="hitcell">
                  <Bar value={t.cache_hit_rate * 100} />
                  <span className="r num fig">{ratioPct(t.cache_hit_rate)}</span>
                </span>
              </div>
            ))}
          </div>
        )}
      </section>

      <section className="sec" aria-labelledby="spend-h">
        <div className="sec-h">
          <h2 id="spend-h">API spend</h2>
        </div>
        {providers.error && !provs ? (
          <BlockError error={providers.error} what="API spend" onRetry={providers.reload} />
        ) : !provs ? (
          <Loading label="Loading API spend" />
        ) : capped.length === 0 ? (
          <Empty>No custom APIs with spend or caps.</Empty>
        ) : (
          <div className="rows">
            {capped.map((p) => {
              const today = p.health?.spend_today_usd ?? 0
              const month = p.health?.spend_month_usd ?? 0
              const ratio = p.daily_cap_usd ? (today / p.daily_cap_usd) * 100 : 0
              return (
                <div className="row cap-row" key={p.id}>
                  <span className="t">
                    <b>{p.name || p.id}</b>
                  </span>
                  <span className="bar-cell">{p.daily_cap_usd ? <Bar value={ratio} low={ratio >= 80} label={`${Math.round(ratio)}% of daily cap`} /> : <span className="mu">No daily cap</span>}</span>
                  <span className="r fig">
                    {usd(today)}
                    {p.daily_cap_usd != null ? ` of ${usd(p.daily_cap_usd, 0)}` : ""}
                    <span>
                      {usd(month)}
                      {p.monthly_cap_usd != null ? ` of ${usd(p.monthly_cap_usd, 0)}` : ""} this month
                    </span>
                  </span>
                </div>
              )
            })}
          </div>
        )}
      </section>

      <section className="sec" aria-labelledby="targets-h">
        <div className="sec-h">
          <h2 id="targets-h">By account and API</h2>
        </div>
        {!u ? null : targets.length === 0 ? (
          <Empty>No requests in this window.</Empty>
        ) : (
          <div className="rows">
            <div className="row head target-row" aria-hidden="true">
              <span>Target</span>
              <span className="r">Requests</span>
              <span className="r">Hit</span>
              <span className="r opt2">Value</span>
            </div>
            {targets.map(([k, t]) => (
              <div className="row target-row" key={k}>
                <span className="t">
                  <b>{targetName(k, accts, provs)}</b>
                  <span className="sub">{k.startsWith("api:") ? "Custom API" : "Subscription"}</span>
                </span>
                <span className="r num">{t.requests.toLocaleString("en-US")}</span>
                <span className="r num">{ratioPct(t.cache_hit_rate)}</span>
                <span className="r num opt2">{usd(k.startsWith("api:") ? t.actual_api_usd : t.api_equiv_usd)}</span>
              </div>
            ))}
          </div>
        )}
      </section>

      <section className="sec" aria-labelledby="errors-h">
        <div className="sec-h">
          <h2 id="errors-h">Recent errors</h2>
          {errors.data ? (
            <span className="stamp">
              {errors.data.counts.upstream} upstream · {errors.data.counts.local} local
            </span>
          ) : null}
        </div>
        {errors.error && !errors.data ? (
          <BlockError error={errors.error} what="errors" onRetry={errors.reload} />
        ) : !errors.data ? (
          <Loading label="Loading errors" />
        ) : errors.data.errors.length === 0 ? (
          <Empty>No errors.</Empty>
        ) : (
          <div className="rows">
            {errors.data.errors.map((e, i) => (
              <div className="row err-row" key={`${e.ts}-${i}`}>
                <span className="num mu">{when(e.ts, now)}</span>
                <span className="opt">
                  <span className={e.provenance === "upstream" ? "tag tag-line" : "tag tag-mu"}>{e.provenance === "upstream" ? "Upstream" : "Local"}</span>
                </span>
                <span className="t">
                  <b>{e.message}</b>
                  <span className="sub">
                    {[e.model, e.target ? targetName(e.target, accts, provs) : null, e.kind].filter(Boolean).join(" · ")}
                  </span>
                </span>
                <span className="r num mu">{e.status ?? "—"}</span>
              </div>
            ))}
          </div>
        )}
      </section>
    </>
  )
}
