import { useEffect, useMemo, useState } from "react"
import { Dialog, DialogBackdrop, DialogClose, DialogContent, DialogTitle, DialogTrigger } from "@ui-sdk/react/dialog"
import { Field, FieldDescription, FieldLabel } from "@ui-sdk/react/field"
import { Input } from "@ui-sdk/react/input"
import { Toggle } from "@ui-sdk/react/toggle"
import { ApiError, del, errorMessage, isDemo, post, put } from "../api/client"
import type { Account, ApiProvider, ModelRoute, Provider, RouteTestReport, RouteTier, Strategy } from "../api/types"
import { Icon } from "../components/Icon"
import { Bar, BlockError, Button, Confirm, Empty, Loading, Pick, ReloadNotice, Seg, Stamp, notifyOk, run } from "../components/ui"
import {
  PROVIDERS,
  STRATEGIES,
  clamp,
  isLive,
  pct,
  providerName,
  skipReason,
  statusLabel,
  strategyName,
  targetName,
  usd,
} from "../lib/format"
import { invalidate, useResource } from "../lib/resource"
import { navigate, useQuery } from "../lib/router"
import { useRoutes } from "../lib/routes"

type TierKind = Provider | "api"

const weeklyLeft = (a: Account) => {
  const b = a.buckets.find((x) => x.key === "seven_day") ?? a.buckets.find((x) => x.key.startsWith("family_seven_day")) ?? a.buckets[0]
  return b ? clamp(100 - b.used_pct) : null
}

function tierTitle(t: RouteTier): string {
  return t.target.kind === "subscription_pool" ? providerName[t.target.provider] : "Custom APIs"
}

function strategyItems(t: RouteTier) {
  const apiOnly: Strategy[] = ["strict_priority", "weighted_lb", "lowest_latency_ewma", "lowest_cost"]
  const list = t.target.kind === "api_provider_pool" ? (["optimal_default", ...apiOnly] as Strategy[]) : STRATEGIES
  return list.map((s) => ({ value: s, label: strategyName[s] }))
}

/** Whether `p`'s breaker for the upstream model behind route `model` refuses requests now. */
export function modelBreakerOpen(p: ApiProvider | undefined, model: string): boolean {
  const upstream = p?.model_aliases?.[model] ?? model
  const b = p?.health?.model_breakers?.find((x) => x.model === upstream)
  return !!b && (b.breaker === "open" || (b.breaker === "half_open" && b.probe_in_flight))
}

function TierMembers({ tier, model, accounts, providers }: { tier: RouteTier; model: string; accounts: Account[]; providers: ApiProvider[] }) {
  if (tier.target.kind === "subscription_pool") {
    const target = tier.target
    const members = accounts.filter((a) => a.provider === target.provider && (target.accounts.length === 0 || target.accounts.includes(a.id)))
    if (members.length === 0) return <div className="m off">No {providerName[target.provider]} accounts yet</div>
    return (
      <>
        {members.map((a) => {
          const left = weeklyLeft(a)
          const off = !isLive(a) || left === null
          return (
            <div key={a.id} className={off ? "m off" : "m"}>
              <span>{a.label}</span>
              {off ? <span /> : <Bar value={left} low={left < 20} />}
              <span className="r">{off ? statusLabel(a) : `${pct(left)} left`}</span>
            </div>
          )
        })}
      </>
    )
  }
  const ids = tier.target.providers
  if (ids.length === 0) return <div className="m off">No providers in this tier</div>
  return (
    <>
      {ids.map((id) => {
        const p = providers.find((x) => x.id === id)
        const h = p?.health
        const breakerOpen = modelBreakerOpen(p, model)
        const off = !p || h?.available === false || breakerOpen
        const status = !p
          ? "Missing"
          : h?.available === false && h.skip_reason
            ? skipReason(h.skip_reason)
            : breakerOpen
              ? "Breaker open"
              : usd(h?.spend_today_usd ?? 0)
        return (
          <div key={id} className={off ? "m off" : "m"}>
            <span>{p?.name || id}</span>
            <span className="mu">{p?.daily_cap_usd != null ? `${usd(p.daily_cap_usd, 0)} daily cap` : "No cap"}</span>
            <span className="r">{status}</span>
          </div>
        )
      })}
    </>
  )
}

/**
 * "All accounts" follows the pool as accounts come and go; "Specific accounts" pins a list. The
 * choice is explicit, so unpicking the last account never quietly widens the tier to every account.
 */
function SubscriptionMembers({
  index,
  accounts,
  selected,
  onChange,
}: {
  index: number
  accounts: Account[]
  selected: string[]
  onChange: (ids: string[]) => void
}) {
  // Specific always holds at least one account, so the mode follows the list itself.
  const specific = selected.length > 0
  return (
    <>
      <Seg
        label={`Accounts in tier ${index + 1}`}
        size="sm"
        value={specific ? "specific" : "all"}
        onChange={(v) => {
          // An empty list means "all" to the router, so Specific starts with every account picked.
          onChange(v === "all" ? [] : selected.length ? selected : accounts.map((a) => a.id))
        }}
        items={[
          { value: "all", label: "All accounts" },
          { value: "specific", label: "Specific accounts", disabled: accounts.length === 0 },
        ]}
      />
      {specific
        ? accounts.map((a) => (
            <Toggle
              key={a.id}
              pressed={selected.includes(a.id)}
              disabled={selected.length === 1 && selected[0] === a.id}
              onPressedChange={(p) => onChange(p ? [...selected, a.id] : selected.filter((x) => x !== a.id))}
            >
              {a.label}
            </Toggle>
          ))
        : null}
    </>
  )
}

function TierEditor({
  tier,
  index,
  accounts,
  providers,
  onChange,
  onRemove,
}: {
  tier: RouteTier
  index: number
  accounts: Account[]
  providers: ApiProvider[]
  onChange: (t: RouteTier) => void
  onRemove: () => void
}) {
  const title = tierTitle(tier)
  const target = tier.target
  return (
    <>
      <div className="hd">
        <b>{title}</b>
        <Pick
          label={`Strategy for tier ${index + 1}`}
          size="sm"
          value={tier.strategy}
          items={strategyItems(tier)}
          onChange={(v) => onChange({ ...tier, strategy: v as Strategy })}
        />
        <span className="end">
          <Button className="btn btn-sm btn-ghost" aria-label={`Remove tier ${index + 1}`} onClick={onRemove}>
            Remove
          </Button>
        </span>
      </div>
      <div className="pills" role="group" aria-label={`Members of tier ${index + 1}`}>
        {target.kind === "subscription_pool" ? (
          <SubscriptionMembers
            index={index}
            accounts={accounts.filter((a) => a.provider === target.provider)}
            selected={target.accounts}
            onChange={(ids) => onChange({ ...tier, target: { ...target, accounts: ids } })}
          />
        ) : (
          providers.map((p) => (
            <Toggle
              key={p.id}
              pressed={target.providers.includes(p.id)}
              onPressedChange={(on) =>
                onChange({
                  ...tier,
                  target: { ...target, providers: on ? [...target.providers, p.id] : target.providers.filter((x) => x !== p.id) },
                })
              }
            >
              {p.name}
            </Toggle>
          ))
        )}
      </div>
    </>
  )
}

/**
 * `DELETE /api/models/{model}`. Resolves `true` when the route was already gone (404); a router
 * without the endpoint (405) and any other failure reject, so the dialog shows why.
 */
export async function deleteRoute(model: string): Promise<boolean> {
  try {
    await del<{ deleted: boolean; model: string }>(`/api/models/${encodeURIComponent(model)}`)
    return false
  } catch (e) {
    if (e instanceof ApiError && e.status === 404) return true
    throw e
  }
}

function newTier(kind: TierKind): RouteTier {
  return kind === "api"
    ? { name: null, strategy: "strict_priority", target: { kind: "api_provider_pool", providers: [] } }
    : { name: null, strategy: "optimal_default", target: { kind: "subscription_pool", provider: kind, accounts: [] } }
}

const TIER_KINDS = [...PROVIDERS.map((p) => ({ value: p as string, label: providerName[p] })), { value: "api", label: "Custom APIs" }]

function NewRoute({ existing, onCreated }: { existing: string[]; onCreated: (name: string) => void }) {
  const [name, setName] = useState("")
  const [aliases, setAliases] = useState("")
  const [first, setFirst] = useState<string>("claude_code")
  const [error, setError] = useState<string | null>(null)
  const [open, setOpen] = useState(false)
  const clean = name.trim()
  return (
    <Dialog
      open={open}
      onOpenChange={(o) => {
        setOpen(o)
        if (o) {
          setName("")
          setAliases("")
          setError(null)
        }
      }}
    >
      <DialogTrigger className="btn btn-line">
        <Icon name="plus" size="sm" />
        New route
      </DialogTrigger>
      <DialogBackdrop />
      <DialogContent>
        <div className="dlg-head">
          <div>
            <DialogTitle>New route</DialogTitle>
          </div>
        </div>
        <form className="form" onSubmit={(e) => e.preventDefault()}>
          <Field invalid={!!error}>
            <FieldLabel>Model name</FieldLabel>
            <Input className="mono" value={name} onValueChange={(v) => setName(v)} placeholder="claude-opus-5-5…" autoComplete="off" spellCheck={false} />
          </Field>
          <Field>
            <FieldLabel>Aliases</FieldLabel>
            <Input className="mono" value={aliases} onValueChange={(v) => setAliases(v)} placeholder="opus, opus-latest…" autoComplete="off" spellCheck={false} />
            <FieldDescription>Comma separated</FieldDescription>
          </Field>
          <Pick label="First tier" showLabel value={first} items={TIER_KINDS} onChange={setFirst} />
          {error ? (
            <p className="inline-err" role="alert">
              {error}
            </p>
          ) : null}
          <div className="dlg-actions">
            <Button
              type="submit"
              className="btn btn-inv"
              disabled={!clean}
              onClick={async () => {
                if (existing.includes(clean)) {
                  setError("A route with that name already exists")
                  return
                }
                try {
                  await put(`/api/models/${encodeURIComponent(clean)}`, {
                    tiers: [newTier(first as TierKind)],
                    aliases: aliases.split(",").map((s) => s.trim()).filter(Boolean),
                  })
                  invalidate()
                  setOpen(false)
                  notifyOk("Route created")
                  onCreated(clean)
                } catch (e) {
                  setError(errorMessage(e))
                }
              }}
            >
              Create
            </Button>
            <DialogClose className="btn btn-ghost">Cancel</DialogClose>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  )
}

function TestRoute({ model, accounts, providers }: { model: string; accounts: Account[]; providers: ApiProvider[] }) {
  const [session, setSession] = useState("")
  const [report, setReport] = useState<RouteTestReport | null>(null)
  const [error, setError] = useState<string | null>(null)
  useEffect(() => {
    setReport(null)
    setError(null)
  }, [model])
  const name = (k: string) => targetName(k, accounts, providers)
  const aff = report?.affinity
  return (
    <section className="sec" aria-labelledby="test-h">
      <div className="sec-h">
        <h2 id="test-h">Test route</h2>
      </div>
      <form
        className="ctrl-row"
        onSubmit={(e) => {
          e.preventDefault()
        }}
      >
        <Field>
          <FieldLabel className="sr-only">Session key</FieldLabel>
          <Input className="mono" value={session} onValueChange={(v) => setSession(v)} placeholder="Session key…" aria-label="Session key" autoComplete="off" spellCheck={false} style={{ width: 260 }} />
        </Field>
        <Button
          type="submit"
          className="btn btn-inv"
          onClick={async () => {
            setError(null)
            try {
              setReport(await post<RouteTestReport>("/api/route/test", { model, session: session.trim() || null }))
            } catch (e) {
              setError(errorMessage(e))
            }
          }}
        >
          <Icon name="play" size="sm" />
          Test route
        </Button>
      </form>
      {error ? (
        <p className="inline-err" role="alert">
          {error}
        </p>
      ) : null}
      {report ? (
        <div className="result" aria-live="polite">
          <p className="pick">
            {report.selected ? (
              <>
                <span className="hit">{name(report.selected)}</span> would serve <span className="mono" translate="no">{report.model}</span>
              </>
            ) : (
              <>No target can serve this now{report.error ? `: ${report.error}` : ""}</>
            )}
          </p>
          <dl className="kv">
            <dt>Fallback</dt>
            <dd>
              {report.chain.length > 1 ? (
                <ol className="chain">
                  {report.chain.slice(1).map((k) => (
                    <li key={k}>{name(k)}</li>
                  ))}
                </ol>
              ) : (
                <span className="mu">None</span>
              )}
            </dd>
            <dt>Session</dt>
            <dd>
              {!aff || aff.decision === "none"
                ? "No session key"
                : aff.decision === "new_binding"
                  ? "New; it sticks to the first target that answers"
                  : aff.decision === "hit"
                    ? `Sticks to ${name(aff.target)}`
                    : aff.decision === "wait_then_use"
                      ? `Waits ${Math.round(aff.wait_ms / 100) / 10}s for ${name(aff.target)} to keep its cache`
                      : aff.decision === "cold_rotation"
                        ? `Moves from ${name(aff.from)} to ${name(aff.to)} (cache gone cold)`
                        : `Moved off ${name(aff.from)}: ${aff.reason}`}
            </dd>
            {report.skipped.length > 0 ? (
              <>
                <dt>Skipped</dt>
                <dd>
                  {report.skipped.map(([k, r]) => (
                    <div key={k}>
                      {name(k)} <span className="mu">· {skipReason(r)}</span>
                    </div>
                  ))}
                </dd>
              </>
            ) : null}
          </dl>
        </div>
      ) : null}
    </section>
  )
}

export function Routes() {
  const q = useQuery()
  const { list, routes, error } = useRoutes()
  const accounts = useResource<{ accounts: Account[] }>("/api/accounts")
  const providers = useResource<{ providers: ApiProvider[] }>("/api/providers")
  const models = list.data?.models ?? []
  const [selected, setSelected] = useState<string | null>(q.get("model"))
  const model = selected && models.some((m) => m.model === selected) ? selected : (models[0]?.model ?? null)
  const route: ModelRoute | undefined = model ? routes[model] : undefined
  const [draft, setDraft] = useState<RouteTier[] | null>(null)
  const [addKind, setAddKind] = useState<string>("api")
  const accts = accounts.data?.accounts ?? []
  const provs = providers.data?.providers ?? []
  const tiers = draft ?? route?.tiers ?? []
  const editing = draft !== null
  const options = useMemo(() => models.map((m) => ({ value: m.model, label: m.model })), [models])

  useEffect(() => setDraft(null), [model])
  useEffect(() => {
    if (!editing) return
    const warn = (e: BeforeUnloadEvent) => e.preventDefault()
    window.addEventListener("beforeunload", warn)
    return () => window.removeEventListener("beforeunload", warn)
  }, [editing])

  return (
    <>
      <div className="tbar">
        <h1>Routes</h1>
        {isDemo ? <span className="demo-flag">Demo</span> : null}
        <Stamp at={list.updatedAt} />
      </div>

      <ReloadNotice resources={[list, accounts, providers]} />

      {error && !list.data ? (
        <BlockError error={error} what="routes" onRetry={list.reload} />
      ) : !list.data ? (
        <Loading label="Loading routes" />
      ) : (
        <>
          <div className="ctrl-row">
            {models.length > 0 ? (
              <Pick
                label="Model"
                mono
                value={model}
                items={options}
                onChange={(v) => {
                  setSelected(v)
                  navigate(`/routes?model=${encodeURIComponent(v)}`, { replace: true })
                }}
              />
            ) : null}
            {route && !editing ? (
              <Button className="btn" onClick={() => setDraft(structuredClone(route.tiers))}>
                Edit
              </Button>
            ) : null}
            <NewRoute
              existing={models.map((m) => m.model)}
              onCreated={(n) => {
                setSelected(n)
                navigate(`/routes?model=${encodeURIComponent(n)}`, { replace: true })
              }}
            />
          </div>

          {models.length === 0 ? (
            <Empty>No routes yet. Create one to give clients a model name.</Empty>
          ) : !route ? (
            <Loading label="Loading route" />
          ) : (
            <>
              <ol className="steps" aria-label={`Tiers for ${route.model}`}>
                {tiers.map((t, i) => (
                  <li className="step" key={`${i}-${t.target.kind}`}>
                    <span className="k" aria-hidden="true">
                      {i + 1}
                    </span>
                    <div className="body">
                      {editing ? (
                        <TierEditor
                          tier={t}
                          index={i}
                          accounts={accts}
                          providers={provs}
                          onChange={(nt) => setDraft(tiers.map((x, j) => (j === i ? nt : x)))}
                          onRemove={() => setDraft(tiers.filter((_, j) => j !== i))}
                        />
                      ) : (
                        <div className="hd">
                          <b>{tierTitle(t)}</b>
                          <span className="mu">{strategyName[t.strategy]}</span>
                        </div>
                      )}
                      <div className="mrows">
                        <TierMembers tier={t} model={route.model} accounts={accts} providers={provs} />
                      </div>
                    </div>
                  </li>
                ))}
              </ol>
              {tiers.length === 0 ? <Empty>No tiers. Add one so this model can be served.</Empty> : null}

              {editing ? (
                <div className="ctrl-row" style={{ marginTop: 8 }}>
                  <Pick label="Tier to add" value={addKind} items={TIER_KINDS} onChange={setAddKind} />
                  <Button className="btn" onClick={() => setDraft([...tiers, newTier(addKind as TierKind)])}>
                    <Icon name="plus" size="sm" />
                    Add tier
                  </Button>
                  <span style={{ flex: "1 1 auto" }} />
                  <Button
                    className="btn btn-inv"
                    disabled={tiers.length === 0}
                    onClick={() =>
                      run(async () => {
                        await put(`/api/models/${encodeURIComponent(route.model)}`, {
                          tiers,
                          aliases: route.aliases,
                          image_generation: route.image_generation,
                        })
                        setDraft(null)
                        invalidate()
                      }, "Route saved")
                    }
                  >
                    Save
                  </Button>
                  <Button className="btn btn-ghost" onClick={() => setDraft(null)}>
                    Cancel
                  </Button>
                  <Confirm
                    trigger="Delete route"
                    triggerClass="btn btn-danger"
                    title={`Delete ${route.model}?`}
                    description="Clients calling this name start getting errors."
                    confirmLabel="Delete route"
                    onConfirm={async () => {
                      const gone = await deleteRoute(route.model)
                      setDraft(null)
                      setSelected(null)
                      invalidate()
                      notifyOk(gone ? "Route was already deleted" : "Route deleted")
                    }}
                  />
                </div>
              ) : null}

              {model ? <TestRoute model={model} accounts={accts} providers={provs} /> : null}
            </>
          )}
        </>
      )}
    </>
  )
}
