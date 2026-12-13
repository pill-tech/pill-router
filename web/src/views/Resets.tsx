import { useState } from "react"
import { Collapsible, CollapsiblePanel, CollapsibleTrigger } from "@ui-sdk/react/collapsible"
import { toast } from "@ui-sdk/react/toast"
import { ApiError, isDemo, post } from "../api/client"
import type {
  Account,
  AccountGrant,
  ConsumeMode,
  EffectiveConsume,
  ForecastResponse,
  Provider,
  Recommendation,
  Redemption,
  RedemptionStatus,
  ResetPolicy,
  ResetPolicyBody,
  ResetsResponse,
  SpendResponse,
} from "../api/types"
import { Icon } from "../components/Icon"
import { RunwayChart } from "../components/RunwayChart"
import { BlockError, Confirm, Empty, Loading, Pick, ReloadNotice, Seg, Skel, Stamp, SwitchRow, notifyInfo, notifyOk, notifyWarn, run } from "../components/ui"
import { accountName, ago, hours, plural, providerName, providerShort, scopeName, usd, when } from "../lib/format"
import { invalidate, useNow, useResource } from "../lib/resource"
import { runwayLabel, runwayState, sortRunway } from "../lib/runway"
import { providerGroups } from "./Accounts"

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
 * A scoped reset that keeps the reset date also refunds that model's share of
 * the shared limits, unless the provider says it does not.
 */
export function givesBackWeekly(g: AccountGrant): boolean {
  if (g.scope.type !== "scoped" || g.restarts_week) return false
  return g.gives_back_weekly ?? (g.clears.includes("scoped_weekly") && !g.clears.includes("seven_day"))
}

function scheduledAt(r: Recommendation | undefined): string | null {
  return r?.scheduled_at ?? (r?.action.type === "schedule_at" ? r.action.at : null)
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

/** Tells the person what the router actually did with a spend; only `redeemed` is a success. */
export function reportSpend(r: Redemption) {
  switch (r.status) {
    case "redeemed":
      notifyOk("Reset spent", r.detail || undefined)
      return
    case "rejected":
      toast.error("Reset not spent", { description: r.detail || "The provider refused it" })
      return
    case "ambiguous":
      notifyWarn("Checking with provider", "Safe to retry after the next poll")
      return
    default:
      notifyInfo("Spend already in progress")
  }
}

async function spend(grantId: string) {
  try {
    const r = await post<SpendResponse>(`/api/resets/${encodeURIComponent(grantId)}/spend`)
    reportSpend(r.redemption)
  } catch (e) {
    if (e instanceof ApiError && e.status === 409) notifyInfo("Spend already in progress")
    else throw e
  } finally {
    invalidate()
  }
}

function PlanRow({
  row,
  now,
  autoConsume,
  policy,
  setPolicy,
}: {
  row: GrantRow
  now: number
  autoConsume: boolean
  policy: ResetPolicy | null
  setPolicy: (b: ResetPolicyBody) => void
}) {
  const { grant: g, account: a, rec } = row
  const scheduled = scheduledAt(rec)
  const expSoon = !!g.expires_at && Date.parse(g.expires_at) - now < 48 * 3_600_000
  const mode = g.effective_mode
  const givesBack = givesBackWeekly(g)
  const scope =
    g.scope.type === "all_models"
      ? "All models"
      : `${scopeName(g.scope.value)}${givesBack ? " + weekly refund" : " only"}`
  const source = policy ? policyScope(policy, a.provider, g.id) : null
  const sourceName = source === "provider" ? (providerShort[a.provider] ?? a.provider) : source === "global" ? "default" : null
  const pinned = policy ? (policy.per_grant[g.id] ?? "inherit") : null
  const blocked = mode === "hold" || !g.usable_now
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
          {g.expires_at ? (
            <span className={expSoon ? "tag tag-crit" : "tag tag-mu"}>Expires {when(g.expires_at, now)}</span>
          ) : null}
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
        <Confirm
          trigger="Spend now"
          title={`Spend ${g.label} on ${a.label}?`}
          description={
            g.restarts_week
              ? "Clears the limit now and restarts this account's week; its upcoming natural refill is forfeited."
              : givesBack && g.scope.type === "scoped"
                ? `Clears ${scopeName(g.scope.value)} usage and restores its share of your 5-hour and weekly limits. The account keeps its reset date.`
                : "Clears the limit now. The account keeps its reset date."
          }
          confirmLabel="Spend now"
          agentNote={`Redeems banked reset ${g.label} on ${a.label}`}
          disabled={blocked}
          triggerLabel={`Spend now: ${g.label} on ${a.label}`}
          onConfirm={() => spend(g.id)}
        />
        <Seg
          label={`Policy for ${g.label} on ${a.label}`}
          size="sm"
          value={pinned}
          onChange={(m) => setPolicy({ grant_id: g.id, mode: m })}
          items={POLICY_ITEMS(autoConsume)}
        />
      </div>
    </div>
  )
}

export function Resets() {
  const now = useNow()
  const [days, setDays] = useState<"7" | "14">("7")
  const [scenario, setScenario] = useState<"with" | "without">("with")
  const [picked, setPicked] = useState<Provider | null>(null)
  const resets = useResource<ResetsResponse>("/api/resets")
  const forecast = useResource<ForecastResponse>(`/api/forecast?days=${days}`)
  const accounts = useResource<{ accounts: Account[] }>("/api/accounts")
  // Newer routers return the stored overrides with the plan; otherwise use what the last change returned.
  const [lastPolicy, setLastPolicy] = useState<ResetPolicy | null>(null)
  const policy = resets.data?.policy ?? lastPolicy
  const setPolicy = (body: ResetPolicyBody, ok?: string) =>
    void run(async () => {
      const r = await post<{ policy: ResetPolicy }>("/api/resets/policy", body)
      if (r?.policy) setLastPolicy(r.policy)
      invalidate()
    }, ok)

  const plan = resets.data?.plan
  const runway = sortRunway(plan?.runway ?? forecast.data?.runway ?? [])
  const leadProvider = picked ?? runway[0]?.provider ?? null
  const lead = runway.find((r) => r.provider === leadProvider)
  const series = leadProvider ? forecast.data?.series[leadProvider] : undefined
  const autoConsume = resets.data?.auto_consume_enabled ?? true
  const accts = accounts.data?.accounts ?? []

  const recs = plan?.recommendations ?? []
  const rows: GrantRow[] = accts
    .flatMap((a) => a.grants.map((g) => ({ grant: g, account: a, rec: recs.find((r) => r.grant_id === g.id) })))
    .sort((x, y) => {
      const tx = x.rec?.scheduled_at ? Date.parse(x.rec.scheduled_at) : Infinity
      const ty = y.rec?.scheduled_at ? Date.parse(y.rec.scheduled_at) : Infinity
      return tx - ty
    })
  const marks = leadProvider
    ? recs
        .filter((r) => r.provider === leadProvider)
        .flatMap((r) => {
          const t = plannedAt(r)
          return t ? [{ t, label: `Reset · ${accountName(r.account_id, accts)}` }] : []
        })
    : []
  const shown = scenario === "without" ? [] : marks
  // Known providers first, then any others the router reports (as on Accounts).
  const grantProviders = providerGroups(accts.filter((a) => a.grants.length > 0))
  const providersWithSeries = (Object.keys(forecast.data?.series ?? {}) as Provider[]).filter((p) => (forecast.data?.series[p]?.length ?? 0) > 0)

  return (
    <>
      <div className="tbar">
        <h1>Resets</h1>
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
                  <span className="hit">{runwayLabel(lead, true)}</span>{" "}
                  <span className="rest">with smart resets</span>
                </>
              ) : (
                <>
                  <span className="hit">{runwayLabel(lead)}</span>{" "}
                  <span className="rest">
                    of {providerShort[lead.provider]}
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
                <span>No reset needed</span>
              )}
            </p>
          ) : null}
        </div>
      )}

      <section className="sec" aria-labelledby="fc-h" style={{ marginTop: 8 }}>
        <div className="sec-h">
          <h2 id="fc-h">{leadProvider ? `${providerShort[leadProvider]}, next ${days} days` : `Next ${days} days`}</h2>
          <div className="end">
            {providersWithSeries.length > 1 ? (
              <Pick
                label="Provider"
                size="sm"
                value={leadProvider}
                onChange={(v) => setPicked(v as Provider)}
                items={providersWithSeries.map((p) => ({ value: p, label: providerName[p] }))}
              />
            ) : null}
            <span className="hide-phone">
            <Seg
              label="Horizon"
              size="sm"
              value={days}
              onChange={setDays}
              items={[
                { value: "7", label: "7 days" },
                { value: "14", label: "14 days" },
              ]}
            />
            </span>
            <Seg
              label="Scenario"
              size="sm"
              value={scenario}
              onChange={setScenario}
              items={[
                { value: "without", label: "Without resets" },
                { value: "with", label: "With resets" },
              ]}
            />
          </div>
        </div>
        {forecast.error && !forecast.data ? (
          <BlockError error={forecast.error} what="the forecast" onRetry={forecast.reload} />
        ) : !forecast.data ? (
          <div role="status" aria-label="Loading forecast">
            <Skel w="100%" h={240} />
          </div>
        ) : !series || series.length === 0 ? (
          <Empty>No usage history yet. The forecast appears after the first requests.</Empty>
        ) : (
          <RunwayChart
            points={series}
            scenario={scenario}
            horizonHours={forecast.data.horizon_hours}
            marks={shown}
            now={now}
            title={`${providerName[leadProvider!]} weekly capacity left over the next ${days} days, ${scenario === "with" ? "with smart resets" : "without resets"}`}
          />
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
                      <PlanRow key={r.grant.id} row={r} now={now} autoConsume={autoConsume} policy={policy} setPolicy={setPolicy} />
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
                    {r.detail || r.grant_id} · {r.trigger === "manual" ? "Spent by hand" : "Auto"} · {ago(r.created_at, now)}
                  </span>
                </span>
                <span className={(STATUS_TAG[r.status] ?? STATUS_TAG.pending).cls}>{(STATUS_TAG[r.status] ?? STATUS_TAG.pending).text}</span>
              </div>
            ))}
          </div>
        )}
      </section>
    </>
  )
}
