import { useCallback, useEffect, useMemo, useState } from "react"
import { Dialog, DialogBackdrop, DialogClose, DialogContent, DialogTitle, DialogTrigger } from "@ui-sdk/react/dialog"
import { Field, FieldDescription, FieldLabel } from "@ui-sdk/react/field"
import { Input } from "@ui-sdk/react/input"
import { Toggle } from "@ui-sdk/react/toggle"
import { ApiError, del, errorMessage, isDemo, post, put } from "../api/client"
import type {
  Account,
  ActiveWildcard,
  ApiProvider,
  CatalogStatus,
  ModelListEntry,
  ModelRoute,
  ModelRouteSetBody,
  Provider,
  ProviderModel,
  RouteSource,
  RouteTestReport,
  RouteTier,
  Strategy,
  UnlistedHarnessModel,
} from "../api/types"
import { Icon } from "../components/Icon"
import { AddModelsDialog, type AddOutcome, type ModelPick } from "../components/AddModelsDialog"
import { Bar, BlockError, Button, Confirm, Empty, Loading, Pick, ReloadNotice, Seg, Stamp, notifyOk, run } from "../components/ui"
import { refreshCatalog, sourceLabels, splitList } from "../lib/catalog"
import {
  PROVIDERS,
  STRATEGIES,
  ago,
  capSkip,
  capText,
  clamp,
  isLive,
  pct,
  plural,
  providerName,
  skipReason,
  statusLabel,
  strategyName,
  targetName,
  usd,
} from "../lib/format"
import { modelBreakerOpen } from "../lib/breakers"
import { invalidate, useNow, useResource } from "../lib/resource"
import { Link, navigate, useQuery } from "../lib/router"
import { useRoute, useRoutes } from "../lib/routes"

type TierKind = Provider | "api"

const weeklyLeft = (a: Account) => {
  const b = a.buckets.find((x) => x.key === "seven_day") ?? a.buckets.find((x) => x.key.startsWith("family_seven_day")) ?? a.buckets[0]
  return b ? clamp(100 - b.used_pct) : null
}

function tierTitle(t: RouteTier): string {
  return t.target.kind === "subscription_pool" ? providerName[t.target.provider] : "Custom APIs"
}

/** Strategies a tier offers; a Custom APIs tier offers the ones its pool can order by, in the router's order. */
export function strategyItems(t: RouteTier) {
  const apiOnly: Strategy[] = ["least_active_sessions", "strict_priority", "weighted_lb", "lowest_latency_ewma", "lowest_cost"]
  const list = t.target.kind === "api_provider_pool" ? (["optimal_default", ...apiOnly] as Strategy[]) : STRATEGIES
  return list.map((s) => ({ value: s, label: strategyName[s] }))
}

/** The model `p` is asked for under `model`, when it differs from the name. */
export function upstreamOf(p: ApiProvider | undefined, model: string): string | null {
  const map = p?.model_aliases
  // Own keys only: a route named `constructor` or `__proto__` must not read the prototype.
  const raw = map && Object.hasOwn(map, model) ? map[model] : undefined
  const up = typeof raw === "string" ? raw.trim() : ""
  return up && up !== model ? up : null
}

/** A typed upstream value for `id`, ignoring prototype keys. */
const typedUpstream = (values: Record<string, string>, id: string): string | undefined =>
  Object.hasOwn(values, id) && typeof values[id] === "string" ? values[id] : undefined

/** Each picked custom API's upstream model, trimmed; blank sends the route's name as it is. */
export function upstreamBody(ids: string[], upstream: Record<string, string>): Record<string, string | null> | undefined {
  const touched = ids.filter((id) => typedUpstream(upstream, id) !== undefined)
  if (touched.length === 0) return undefined
  return Object.fromEntries(touched.map((id) => [id, typedUpstream(upstream, id)!.trim() || null]))
}

/** A Custom APIs tier with no API picked: the router refuses it. */
export const emptyApiTier = (t: RouteTier) => t.target.kind === "api_provider_pool" && t.target.providers.length === 0

export function TierMembers({ tier, model, accounts, providers }: { tier: RouteTier; model: string; accounts: Account[]; providers: ApiProvider[] }) {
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
        const skip = p && h?.available === false && h.skip_reason ? capSkip(p, h.skip_reason) : null
        const spend = !!p && !skip && !breakerOpen
        const status = !p ? "Missing" : skip ? skip.text : breakerOpen ? "Breaker open" : `${usd(h?.spend_today_usd ?? 0)} today`
        const up = upstreamOf(p, model)
        return (
          <div key={id} className={off ? "m m-api off" : "m m-api"}>
            <span className="m-name">
              {p?.name || id}
              {up ? (
                <span className="m-up mono" translate="no" title={`Asks ${p?.name || id} for ${up}`}>
                  <span aria-hidden="true">→ </span>
                  <span className="sr-only">asks for </span>
                  {up}
                </span>
              ) : null}
            </span>
            <span className="mu">{capText(p)}</span>
            <span className={spend ? "r spend" : "r"} title={skip?.title}>
              {status}
            </span>
          </div>
        )
      })}
    </>
  )
}

/** A tier asking its accounts for a model none of them offers. A warning only: the route still routes as set. */
export function UnlistedNote({ unlisted }: { unlisted: UnlistedHarnessModel }) {
  return (
    <div className="tier-warn" role="note">
      <span className="tag tag-line">
        <span className="dot" aria-hidden="true" />
        Not offered
      </span>
      <span className="mono" translate="no">
        {unlisted.harness_model}
      </span>
      <span>
        {unlisted.checked} of {plural(unlisted.members, "account")} checked
      </span>
    </div>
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
  model,
  accounts,
  providers,
  upstream,
  shownBefore,
  onUpstream,
  onChange,
  onRemove,
}: {
  tier: RouteTier
  index: number
  model: string
  accounts: Account[]
  providers: ApiProvider[]
  upstream: Record<string, string>
  /** Custom APIs an earlier tier already shows an upstream field for. */
  shownBefore: string[]
  onUpstream: (id: string, v: string) => void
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
      {target.kind === "api_provider_pool" && target.providers.length === 0 ? (
        <p className="tier-hint" role="status">
          Pick at least one custom API
        </p>
      ) : null}
      {target.kind === "api_provider_pool" ? (
        <UpstreamFields
          ids={target.providers.filter((id) => !shownBefore.includes(id))}
          providers={providers}
          model={model}
          values={upstream}
          labelFor={(p) => `Upstream model · ${p.name || p.id}`}
          onChange={onUpstream}
        />
      ) : null}
    </>
  )
}

/** One "Upstream model" field per picked custom API: what it is asked for under this route's name. */
function UpstreamFields({
  ids,
  providers,
  model,
  values,
  labelFor,
  onChange,
}: {
  ids: string[]
  providers: ApiProvider[]
  model: string
  values: Record<string, string>
  labelFor: (p: ApiProvider, count: number) => string
  onChange: (id: string, v: string) => void
}) {
  const picked = ids.map((id) => providers.find((p) => p.id === id)).filter((p): p is ApiProvider => !!p)
  if (picked.length === 0) return null
  return (
    <div className="upstreams">
      {picked.map((p) => (
        <Field key={p.id}>
          <FieldLabel>{labelFor(p, picked.length)}</FieldLabel>
          <Input
            className="mono"
            value={typedUpstream(values, p.id) ?? upstreamOf(p, model) ?? ""}
            onValueChange={(v) => onChange(p.id, v)}
            placeholder={model.trim() || "Same as model name"}
            autoComplete="off"
            spellCheck={false}
            translate="no"
          />
        </Field>
      ))}
    </div>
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

/** What opens the New route dialog from outside: a `/routes?new=1&provider=<id>` link (Accounts now opens Add models). */
export interface NewRouteSeed {
  provider: string | null
}

/** The route a picked model should start with: its image flag, and its efforts when it lists any. */
function pickedExtras(m: ProviderModel | null): { image_generation?: boolean; efforts?: string[]; default_effort?: string | null } {
  if (!m) return {}
  const efforts = m.efforts ?? []
  return {
    image_generation: m.image_generation,
    ...(efforts.length ? { efforts, default_effort: m.default_effort && efforts.includes(m.default_effort) ? m.default_effort : null } : {}),
  }
}

/**
 * Every name a client can already call: each listed route (custom or discovered) and its aliases. `PUT` replaces a
 * route whole, so adding one of these would overwrite it, or move a discovered model's traffic to a paid API.
 */
export function routedNames(models: readonly ModelListEntry[]): string[] {
  return models.flatMap((m) => [m.model, ...(m.aliases ?? [])])
}

/**
 * The aliases a client can already call (a route's name or another route's alias), each once. The router keeps the
 * existing route for them, so as a new route's aliases they would do nothing.
 */
export function routedAliases(aliases: readonly string[], routed: ReadonlySet<string>): string[] {
  return [...new Set(aliases.filter((a) => routed.has(a)))]
}

/** A model already routed here: by any routed name, or as some route's upstream model at this custom API. */
export function routeTaken(names: readonly string[]) {
  const routed = new Set(names)
  const upstreams = new WeakMap<ApiProvider, Set<string>>()
  const upstreamOfApi = (p: ApiProvider) => {
    let set = upstreams.get(p)
    if (!set) {
      set = new Set(Object.values(p.model_aliases ?? {}))
      upstreams.set(p, set)
    }
    return set
  }
  return (p: ApiProvider, id: string) => routed.has(id) || upstreamOfApi(p).has(id)
}

/**
 * One route per picked model, named by its exact id and served by every custom API it was picked from, in pick
 * order. Built as New route builds one: a Custom APIs tier, the model asked for by that id, and the first pick's extras.
 */
export function routeBatch(picks: readonly ModelPick[]): Array<{ model: string; body: ModelRouteSetBody }> {
  const byModel = new Map<string, ModelPick[]>()
  for (const p of picks) {
    const same = byModel.get(p.model.id) ?? []
    if (!same.some((x) => x.provider.id === p.provider.id)) same.push(p)
    byModel.set(p.model.id, same)
  }
  return [...byModel].map(([model, same]) => {
    const ids = same.map((p) => p.provider.id)
    const tier = newTier("api")
    if (tier.target.kind === "api_provider_pool") tier.target.providers = ids
    const body: ModelRouteSetBody = { tiers: [tier], aliases: [], ...pickedExtras(same[0]!.model) }
    const mapped = upstreamBody(ids, Object.fromEntries(ids.map((id) => [id, model])))
    if (mapped) body.provider_upstream_models = mapped
    return { model, body }
  })
}

/**
 * `PUT /api/models/{model}` for each route in turn, telling `progress` how many are done. A failure never stops the
 * rest; each reads in plain words.
 */
export async function addRoutes(
  picks: readonly ModelPick[],
  send: (model: string, body: ModelRouteSetBody) => Promise<unknown> = (model, body) => put(`/api/models/${encodeURIComponent(model)}`, body),
  progress: (done: number, total: number) => void = () => {}
): Promise<{ created: string[] } & AddOutcome> {
  const created: string[] = []
  const failed: AddOutcome["failed"] = []
  const batch = routeBatch(picks)
  for (const [i, { model, body }] of batch.entries()) {
    progress(i, batch.length)
    try {
      await send(model, body)
      created.push(model)
    } catch (e) {
      failed.push({ model, message: errorMessage(e) })
    }
  }
  progress(batch.length, batch.length)
  return { created, failed }
}

function NewRoute({
  existing,
  routed,
  providers,
  seed,
  onSeedUsed,
  onCreated,
}: {
  existing: string[]
  /** Every name a client can already call (routes, discovered models, aliases): a new route must not replace one. */
  routed: ReadonlySet<string>
  providers: ApiProvider[]
  seed: NewRouteSeed | null
  onSeedUsed: () => void
  onCreated: (name: string) => void
}) {
  const [name, setName] = useState("")
  const [aliases, setAliases] = useState("")
  const [aliasError, setAliasError] = useState<string | null>(null)
  const [first, setFirst] = useState<string>("claude_code")
  const [chosen, setChosen] = useState<string[]>([])
  // Once the person picks or unpicks an API, the dialog stops choosing for them.
  const [chosenTouched, setChosenTouched] = useState(false)
  const [upstream, setUpstream] = useState<Record<string, string>>({})
  const [error, setError] = useState<string | null>(null)
  const [open, setOpen] = useState(false)
  const clean = name.trim()
  const api = first === "api"
  const enabled = providers.filter((p) => p.enabled)
  // A single enabled API is the obvious choice.
  const ids = api && !chosenTouched && chosen.length === 0 && enabled.length === 1 ? [enabled[0]!.id] : chosen
  const selected = ids.map((id) => providers.find((p) => p.id === id)).filter((p): p is ApiProvider => !!p)

  const reset = (s: NewRouteSeed | null) => {
    const known = s?.provider && providers.some((p) => p.id === s.provider) ? s.provider : null
    setName("")
    setAliases("")
    setAliasError(null)
    setFirst(s ? "api" : "claude_code")
    setChosen(known ? [known] : [])
    setChosenTouched(!!known)
    setUpstream({})
    setError(null)
  }

  useEffect(() => {
    if (!seed) return
    reset(seed)
    setOpen(true)
    onSeedUsed()
    // Opens once per seed; the caller only seeds once the providers it reads have loaded.
  }, [seed])

  const toggle = (id: string, on: boolean) => {
    setChosenTouched(true)
    setChosen(on ? [...ids.filter((x) => x !== id), id] : ids.filter((x) => x !== id))
  }
  const blocked = !clean || (api && selected.length === 0)

  return (
    <Dialog
      open={open}
      onOpenChange={(o) => {
        setOpen(o)
        if (o) reset(null)
      }}
    >
      <DialogTrigger className="btn btn-line">
        <Icon name="plus" size="sm" />
        New route
      </DialogTrigger>
      <DialogBackdrop />
      <DialogContent className={api ? "dlg-wide" : undefined}>
        <div className="dlg-head">
          <div>
            <DialogTitle>New route</DialogTitle>
          </div>
        </div>
        <form className="form" onSubmit={(e) => e.preventDefault()}>
          <Pick label="First tier" showLabel value={first} items={TIER_KINDS} onChange={setFirst} />
          {api ? (
            providers.length === 0 ? (
              <div className="nr-none">
                <p className="mu">No custom APIs yet.</p>
                <Link className="btn btn-sm" to="/accounts">
                  Add one in Accounts
                </Link>
              </div>
            ) : (
              <div className="nr-apis">
                <span className="lbl" id="nr-apis-l">
                  Custom APIs
                </span>
                <div className="pills" role="group" aria-labelledby="nr-apis-l">
                  {providers.map((p) => (
                    <Toggle key={p.id} pressed={ids.includes(p.id)} onPressedChange={(on) => toggle(p.id, on)}>
                      {p.name || p.id}
                    </Toggle>
                  ))}
                </div>
              </div>
            )
          ) : null}
          <Field invalid={!!error}>
            <FieldLabel>Model name</FieldLabel>
            <Input
              className="mono"
              value={name}
              onValueChange={(v) => {
                setName(v)
                setError(null)
              }}
              placeholder={api ? "deepseek-v4.1-flash…" : "claude-opus-5-5…"}
              autoComplete="off"
              spellCheck={false}
              translate="no"
            />
          </Field>
          {api ? (
            <UpstreamFields
              ids={ids}
              providers={providers}
              model={clean}
              values={upstream}
              labelFor={(p, count) => (count > 1 ? `Upstream model · ${p.name || p.id}` : "Upstream model")}
              onChange={(id, v) => setUpstream((u) => ({ ...u, [id]: v }))}
            />
          ) : null}
          <Field invalid={!!aliasError}>
            <FieldLabel>Aliases</FieldLabel>
            <Input
              className="mono"
              value={aliases}
              onValueChange={(v) => {
                setAliases(v)
                setAliasError(null)
              }}
              placeholder="opus, opus-latest…"
              autoComplete="off"
              spellCheck={false}
            />
            <FieldDescription>Comma separated</FieldDescription>
          </Field>
          {aliasError ? (
            <p className="inline-err" role="alert">
              {aliasError}
            </p>
          ) : null}
          {error ? (
            <p className="inline-err" role="alert">
              {error}
            </p>
          ) : null}
          <div className="dlg-actions">
            <Button
              type="submit"
              className="btn btn-inv"
              disabled={blocked}
              onClick={async () => {
                if (blocked) return
                if (existing.includes(clean)) {
                  setError("A route with that name already exists")
                  return
                }
                if (routed.has(clean)) {
                  setError("That name is already routed")
                  return
                }
                const takenAliases = routedAliases(splitList(aliases), routed)
                if (takenAliases.length) {
                  setAliasError(`Already routed: ${takenAliases.join(", ")}`)
                  return
                }
                const tier = newTier(first as TierKind)
                if (tier.target.kind === "api_provider_pool") tier.target.providers = selected.map((p) => p.id)
                const body: ModelRouteSetBody = { tiers: [tier], aliases: splitList(aliases) }
                const mapped = api ? upstreamBody(selected.map((p) => p.id), upstream) : undefined
                if (mapped) body.provider_upstream_models = mapped
                try {
                  await put(`/api/models/${encodeURIComponent(clean)}`, body)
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

/** Where a route came from, in plain words: a custom route, discovered models or a wildcard. */
export function sourceText(source: RouteSource, accounts: Account[], providers: ApiProvider[]): string {
  if (source.kind === "explicit") return "Custom route"
  if (source.kind === "discovered") {
    const from = sourceLabels(source.source_kind, source.sources, accounts, providers)
    return from.length ? `Discovered · ${from.join(", ")}` : "Discovered"
  }
  return `Wildcard · ${source.pattern} · ${source.builtin ? "built-in" : "custom"}`
}

/** The Source row: the wildcard pattern is config, so it reads in mono. */
function SourceValue({ source, accounts, providers }: { source: RouteSource; accounts: Account[]; providers: ApiProvider[] }) {
  if (source.kind !== "wildcard") return <>{sourceText(source, accounts, providers)}</>
  return (
    <>
      Wildcard ·{" "}
      <span className="mono" translate="no">
        {source.pattern}
      </span>{" "}
      · {source.builtin ? "built-in" : "custom"}
    </>
  )
}

/**
 * Every skip a route test reports: the planner's, then each API pool's (spend caps, open breakers), keyed `api:<id>`.
 * A target skipped in more than one place is listed once, first reason wins (as the MCP route preview lists them).
 */
export function routeSkips(report: Pick<RouteTestReport, "skipped" | "api_tiers">): Array<[string, string]> {
  const seen = new Set<string>()
  const pool = report.api_tiers.flatMap((t) => t.pool_skipped.map(([id, r]): [string, string] => [`api:${id}`, r]))
  return [...report.skipped, ...pool].filter(([k]) => !seen.has(k) && !!seen.add(k))
}

function TestRoute({ model, accounts, providers }: { model: string | null; accounts: Account[]; providers: ApiProvider[] }) {
  const [target, setTarget] = useState(model ?? "")
  const [session, setSession] = useState("")
  const [report, setReport] = useState<RouteTestReport | null>(null)
  const [error, setError] = useState<string | null>(null)
  useEffect(() => {
    setTarget(model ?? "")
    setReport(null)
    setError(null)
  }, [model])
  const name = (k: string) => targetName(k, accounts, providers)
  /** Why a target was skipped: an API's $0-cap skip reads Paused. */
  const skipOf = (k: string, code: string) => capSkip(k.startsWith("api:") ? providers.find((p) => p.id === k.slice(4)) : undefined, code)
  const asked = target.trim()
  const aff = report?.affinity
  const skips = report ? routeSkips(report) : []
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
          <FieldLabel className="sr-only">Model</FieldLabel>
          <Input
            className="mono"
            value={target}
            onValueChange={(v) => {
              setTarget(v)
              setReport(null)
            }}
            placeholder="Model name…"
            aria-label="Model"
            autoComplete="off"
            spellCheck={false}
            translate="no"
            style={{ width: 260 }}
          />
        </Field>
        <Field>
          <FieldLabel className="sr-only">Session key</FieldLabel>
          <Input className="mono" value={session} onValueChange={(v) => setSession(v)} placeholder="Session key…" aria-label="Session key" autoComplete="off" spellCheck={false} style={{ width: 260 }} />
        </Field>
        <Button
          type="submit"
          className="btn btn-inv"
          disabled={!asked}
          onClick={async () => {
            setError(null)
            try {
              setReport(await post<RouteTestReport>("/api/route/test", { model: asked, session: session.trim() || null }))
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
            {report.source ? (
              <>
                <dt>Source</dt>
                <dd>
                  <SourceValue source={report.source} accounts={accounts} providers={providers} />
                </dd>
              </>
            ) : null}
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
                        : `Moved off ${name(aff.from)}: ${skipReason(aff.reason)}`}
            </dd>
            {skips.length > 0 ? (
              <>
                <dt>Skipped</dt>
                <dd>
                  {skips.map(([k, r]) => {
                    const skip = skipOf(k, r)
                    return (
                      <div key={k}>
                        {name(k)}{" "}
                        <span className="mu" title={skip.title}>
                          · {skip.text}
                        </span>
                      </div>
                    )
                  })}
                </dd>
              </>
            ) : null}
          </dl>
        </div>
      ) : null}
    </section>
  )
}

type SourceFilter = "all" | "explicit" | "discovered"

const SOURCE_FILTERS: Array<{ value: SourceFilter; label: string }> = [
  { value: "all", label: "All" },
  { value: "explicit", label: "Custom" },
  { value: "discovered", label: "Discovered" },
]

/** Older routers send no `source`: every route they list is explicit. */
const entrySource = (m: ModelListEntry): "explicit" | "discovered" => (m.source === "discovered" ? "discovered" : "explicit")

/** Quiet facts under the picker: where a discovered or wildcard route came from, or a custom route's aliases and efforts. */
function RouteMeta({ route, accounts, providers }: { route: ModelRoute; accounts: Account[]; providers: ApiProvider[] }) {
  const src = route.source
  if (src?.kind === "wildcard") {
    return (
      <div className="route-meta">
        <span className="tag tag-mu">Wildcard</span>
        <span className="mono" translate="no">
          {src.pattern}
        </span>
      </div>
    )
  }
  if (src?.kind === "discovered") {
    const from = sourceLabels(src.source_kind, src.sources, accounts, providers)
    return (
      <div className="route-meta">
        <span className="tag tag-mu">Discovered</span>
        {from.length ? <span>From {from.join(", ")}</span> : null}
      </div>
    )
  }
  const efforts = route.efforts ?? []
  if (route.aliases.length === 0 && efforts.length === 0 && !route.default_effort) return null
  return (
    <div className="route-meta">
      {route.aliases.length ? (
        <span>
          Aliases{" "}
          <span className="mono" translate="no">
            {route.aliases.join(", ")}
          </span>
        </span>
      ) : null}
      {efforts.length ? (
        <span>
          Efforts{" "}
          <span className="mono" translate="no">
            {efforts.join(", ")}
          </span>
        </span>
      ) : null}
      {route.default_effort ? (
        <span>
          Default{" "}
          <span className="mono" translate="no">
            {route.default_effort}
          </span>
        </span>
      ) : null}
    </div>
  )
}

/**
 * Efforts for a route being edited. `null` text means untouched: the save leaves that key out so the
 * router keeps what it has; an emptied field clears it.
 */
function EffortsEditor({
  route,
  efforts,
  defaultEffort,
  onEfforts,
  onDefault,
}: {
  route: ModelRoute
  efforts: string | null
  defaultEffort: string | null
  onEfforts: (v: string) => void
  onDefault: (v: string) => void
}) {
  return (
    <div className="form-row route-efforts">
      <Field>
        <FieldLabel>Reasoning efforts</FieldLabel>
        <Input
          className="mono"
          value={efforts ?? (route.efforts ?? []).join(", ")}
          onValueChange={(v) => onEfforts(v)}
          placeholder="low, medium, high…"
          autoComplete="off"
          spellCheck={false}
        />
        <FieldDescription>Comma separated</FieldDescription>
      </Field>
      <Field>
        <FieldLabel>Default effort</FieldLabel>
        <Input
          className="mono"
          value={defaultEffort ?? route.default_effort ?? ""}
          onValueChange={(v) => onDefault(v)}
          placeholder="None"
          autoComplete="off"
          spellCheck={false}
        />
      </Field>
    </div>
  )
}

function Wildcards({ wildcards, catalog }: { wildcards: ActiveWildcard[]; catalog: CatalogStatus | undefined }) {
  const now = useNow()
  const meta = !catalog
    ? null
    : catalog.enabled
      ? `Auto-discovery on · ${catalog.last_refresh_at ? `Refreshed ${ago(catalog.last_refresh_at, now)}` : "Not refreshed yet"}`
      : "Auto-discovery off"
  const off = !!catalog && (!catalog.enabled || !catalog.wildcard_enabled)
  return (
    <section className="sec" aria-labelledby="wild-h">
      <div className="sec-h">
        <h2 id="wild-h">Wildcard fallbacks</h2>
        {meta ? <span className="mu">{meta}</span> : null}
      </div>
      {wildcards.length === 0 ? (
        <Empty>{off ? "Wildcard fallbacks are off" : "No wildcard fallbacks in force"}</Empty>
      ) : (
        <div className="rows" role="list" aria-label="Wildcard fallbacks">
          {wildcards.map((w, i) => (
            <div className="row wild" role="listitem" key={`${w.builtin ? "b" : "c"}:${w.pattern}:${i}`}>
              <span className="mono" translate="no">
                {w.pattern}
              </span>
              <span>{w.provider ? providerName[w.provider] : "Custom tiers"}</span>
              <span className="tags">
                <span className="tag tag-mu">{w.builtin ? "Built-in" : "Custom"}</span>
                {w.image_generation ? <span className="tag tag-mu">Image</span> : null}
              </span>
            </div>
          ))}
        </div>
      )}
    </section>
  )
}

export function Routes() {
  const q = useQuery()
  const list = useRoutes()
  const accounts = useResource<{ accounts: Account[] }>("/api/accounts")
  const providers = useResource<{ providers: ApiProvider[] }>("/api/providers")
  const models = useMemo(() => list.data?.models ?? [], [list.data])
  const [filter, setFilter] = useState<SourceFilter>("all")
  const filtering = models.some((m) => entrySource(m) === "explicit") && models.some((m) => entrySource(m) === "discovered")
  const visible = useMemo(
    () => (filtering && filter !== "all" ? models.filter((m) => entrySource(m) === filter) : models),
    [models, filtering, filter]
  )
  const [selected, setSelected] = useState<string | null>(q.get("model"))
  // A filter that hides the selected model falls back to the first one it shows.
  const model = selected && visible.some((m) => m.model === selected) ? selected : (visible[0]?.model ?? null)
  const picked = useRoute(model, list.updatedAt)
  const route: ModelRoute | undefined = picked.route
  const [draft, setDraft] = useState<RouteTier[] | null>(null)
  const [effortsText, setEffortsText] = useState<string | null>(null)
  const [defaultText, setDefaultText] = useState<string | null>(null)
  const [aliasesText, setAliasesText] = useState<string | null>(null)
  // Upstream models typed in this edit, by custom API; the rest are left as they are.
  const [upstreamDraft, setUpstreamDraft] = useState<Record<string, string>>({})
  const [addKind, setAddKind] = useState<string>("api")
  const [newSeed, setNewSeed] = useState<NewRouteSeed | null>(null)
  // Add models: open, and the custom APIs it starts on (null: every enabled one).
  const [adding, setAdding] = useState<{ providers: string[] | null } | null>(null)
  const [refreshing, setRefreshing] = useState(false)
  const accts = accounts.data?.accounts ?? []
  const provs = providers.data?.providers ?? []
  const tiers = draft ?? route?.tiers ?? []
  const editing = draft !== null
  // Discovered and wildcard routes are not in the config yet: they can be pinned, not deleted.
  const unpinned = route?.source?.kind === "discovered" || route?.source?.kind === "wildcard"
  const options = useMemo(() => visible.map((m) => ({ value: m.model, label: m.model })), [visible])

  const stopEditing = () => {
    setDraft(null)
    setEffortsText(null)
    setDefaultText(null)
    setAliasesText(null)
    setUpstreamDraft({})
  }
  // A `?new=1&provider=<id>` link opens New route on that API, then drops the params.
  const newParam = q.get("new")
  const providerParam = q.get("provider")
  const providersReady = providers.data !== undefined || providers.error !== undefined
  useEffect(() => {
    if (newParam !== "1" || !providersReady) return
    setNewSeed({ provider: providerParam })
    navigate("/routes", { replace: true })
  }, [newParam, providerParam, providersReady])
  // Accounts' "Add models" lands on `?add=1&provider=<id>`: open Add models on that API, then drop the params.
  const addParam = q.get("add")
  // It waits for the routes too: until they're in, nothing can tell which models are already routed.
  const routesReady = list.data !== undefined || list.error !== undefined
  useEffect(() => {
    if (addParam !== "1" || !providersReady || !routesReady) return
    setAdding({ providers: providerParam ? [providerParam] : null })
    navigate("/routes", { replace: true })
  }, [addParam, providerParam, providersReady, routesReady])
  const explicit = useMemo(() => models.filter((m) => entrySource(m) === "explicit").map((m) => m.model), [models])
  const enabledApis = useMemo(() => provs.filter((p) => p.enabled), [provs])
  const routedList = useMemo(() => routedNames(models), [models])
  const routedSet = useMemo(() => new Set(routedList), [routedList])
  const taken = useMemo(() => routeTaken(routedList), [routedList])
  const routed = useCallback((p: ApiProvider, id: string) => (taken(p, id) ? "Routed" : null), [taken])
  useEffect(stopEditing, [model])
  useEffect(() => {
    if (!editing) return
    const warn = (e: BeforeUnloadEvent) => e.preventDefault()
    window.addEventListener("beforeunload", warn)
    return () => window.removeEventListener("beforeunload", warn)
  }, [editing])

  const pick = (v: string) => {
    setSelected(v)
    navigate(`/routes?model=${encodeURIComponent(v)}`, { replace: true })
  }
  // A pinned or new route is custom: show every source so a Discovered filter can't hide it.
  const keepInView = (v: string) => {
    setFilter("all")
    pick(v)
  }

  return (
    <>
      <div className="tbar">
        <h1>Routes</h1>
        {isDemo ? <span className="demo-flag">Demo</span> : null}
        <Stamp at={list.updatedAt} />
        <Button
          className="btn btn-line"
          disabled={refreshing}
          onClick={async () => {
            setRefreshing(true)
            try {
              await refreshCatalog({})
            } finally {
              setRefreshing(false)
            }
          }}
        >
          <Icon name="refresh" size="sm" />
          Refresh catalog
        </Button>
      </div>

      <ReloadNotice resources={[list, accounts, providers]} />

      <AddModelsDialog
        open={adding !== null}
        onOpenChange={(o) => {
          if (!o) setAdding(null)
        }}
        title="Add models"
        providers={enabledApis}
        initial={adding?.providers}
        unavailable={routed}
        blocked={list.data ? null : "Couldn't load your routes, so nothing can be added yet."}
        onAdd={async (picks, progress) => {
          const { created, failed } = await addRoutes(picks, undefined, progress)
          if (created.length > 0) {
            invalidate()
            notifyOk(created.length === 1 ? "Route created" : `${created.length} routes created`)
            keepInView(created[0]!)
          }
          return { failed }
        }}
      />

      {list.error && !list.data ? (
        <BlockError error={list.error} what="routes" onRetry={list.reload} />
      ) : !list.data ? (
        <Loading label="Loading routes" />
      ) : (
        <>
          <div className="ctrl-row">
            {filtering ? <Seg label="Route source" value={filter} items={SOURCE_FILTERS} onChange={setFilter} /> : null}
            {visible.length > 0 ? <Pick label="Model" mono value={model} items={options} onChange={pick} /> : null}
            {route && !editing ? (
              <Button className="btn" onClick={() => setDraft(structuredClone(route.tiers))}>
                {unpinned ? "Pin route" : "Edit"}
              </Button>
            ) : null}
            {enabledApis.length > 0 ? (
              <Button className="btn btn-line" onClick={() => setAdding({ providers: null })}>
                <Icon name="plus" size="sm" />
                Add models
              </Button>
            ) : null}
            <NewRoute
              existing={explicit}
              routed={routedSet}
              providers={provs}
              seed={newSeed}
              onSeedUsed={() => setNewSeed(null)}
              onCreated={keepInView}
            />
          </div>

          {route ? <RouteMeta route={route} accounts={accts} providers={provs} /> : null}

          {models.length === 0 ? (
            <Empty>No routes yet. Create one to give clients a model name.</Empty>
          ) : picked.error && !route ? (
            <BlockError error={picked.error} what="this route" onRetry={invalidate} />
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
                          model={route.model}
                          accounts={accts}
                          providers={provs}
                          upstream={upstreamDraft}
                          shownBefore={tiers.slice(0, i).flatMap((x) => (x.target.kind === "api_provider_pool" ? x.target.providers : []))}
                          onUpstream={(id, v) => setUpstreamDraft((u) => ({ ...u, [id]: v }))}
                          onChange={(nt) => setDraft(tiers.map((x, j) => (j === i ? nt : x)))}
                          onRemove={() => setDraft(tiers.filter((_, j) => j !== i))}
                        />
                      ) : (
                        <>
                          <div className="hd">
                            <b>{tierTitle(t)}</b>
                            <span className="mu">{strategyName[t.strategy]}</span>
                          </div>
                          {(route.unlisted_harness_models ?? [])
                            .filter((u) => u.tier === i)
                            .map((u) => (
                              <UnlistedNote key={u.harness_model} unlisted={u} />
                            ))}
                        </>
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
                <>
                  <Field className="route-aliases">
                    <FieldLabel>Aliases</FieldLabel>
                    <Input
                      className="mono"
                      value={aliasesText ?? route.aliases.join(", ")}
                      onValueChange={(v) => setAliasesText(v)}
                      placeholder="opus, opus-latest…"
                      autoComplete="off"
                      spellCheck={false}
                      translate="no"
                    />
                    <FieldDescription>Comma separated</FieldDescription>
                  </Field>
                  <EffortsEditor
                    route={route}
                    efforts={effortsText}
                    defaultEffort={defaultText}
                    onEfforts={setEffortsText}
                    onDefault={setDefaultText}
                  />
                  <div className="ctrl-row" style={{ marginTop: 8 }}>
                    <Pick label="Tier to add" value={addKind} items={TIER_KINDS} onChange={setAddKind} />
                    <Button className="btn" onClick={() => setDraft([...tiers, newTier(addKind as TierKind)])}>
                      <Icon name="plus" size="sm" />
                      Add tier
                    </Button>
                    <span style={{ flex: "1 1 auto" }} />
                    <Button
                      className="btn btn-inv"
                      disabled={tiers.length === 0 || tiers.some(emptyApiTier)}
                      onClick={() =>
                        run(
                          async () => {
                            // Untouched efforts and upstream models are left out so the router keeps them; emptied ones clear.
                            const body: ModelRouteSetBody = {
                              tiers,
                              aliases: aliasesText !== null ? splitList(aliasesText) : route.aliases,
                              image_generation: route.image_generation,
                              ...(effortsText !== null ? { efforts: splitList(effortsText) } : {}),
                              ...(defaultText !== null ? { default_effort: defaultText.trim() || null } : {}),
                            }
                            const inTiers = tiers.flatMap((x) => (x.target.kind === "api_provider_pool" ? x.target.providers : []))
                            const mapped = upstreamBody([...new Set(inTiers)], upstreamDraft)
                            if (mapped) body.provider_upstream_models = mapped
                            await put(`/api/models/${encodeURIComponent(route.model)}`, body)
                            stopEditing()
                            if (unpinned) keepInView(route.model)
                            invalidate()
                          },
                          unpinned ? "Route pinned" : "Route saved"
                        )
                      }
                    >
                      Save
                    </Button>
                    <Button className="btn btn-ghost" onClick={stopEditing}>
                      Cancel
                    </Button>
                    {unpinned ? null : (
                      <Confirm
                        trigger="Delete route"
                        triggerClass="btn btn-danger"
                        title={`Delete ${route.model}?`}
                        description="Removes this custom route. Clients calling the name may start getting errors."
                        confirmLabel="Delete route"
                        onConfirm={async () => {
                          const gone = await deleteRoute(route.model)
                          stopEditing()
                          setSelected(null)
                          invalidate()
                          notifyOk(gone ? "Route was already deleted" : "Route deleted")
                        }}
                      />
                    )}
                  </div>
                </>
              ) : null}
            </>
          )}

          <TestRoute model={model} accounts={accts} providers={provs} />

          {list.data.wildcards !== undefined || list.data.catalog !== undefined ? (
            <Wildcards wildcards={list.data.wildcards ?? []} catalog={list.data.catalog} />
          ) : null}
        </>
      )}
    </>
  )
}
