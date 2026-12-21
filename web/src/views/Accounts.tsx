import { Fragment, type KeyboardEvent, useEffect, useMemo, useRef, useState } from "react"
import { Dialog, DialogBackdrop, DialogClose, DialogContent, DialogDescription, DialogTitle } from "@ui-sdk/react/dialog"
import { Field, FieldDescription, FieldLabel } from "@ui-sdk/react/field"
import { Input } from "@ui-sdk/react/input"
import { NumberInput, NumberInputControl, NumberInputGroup } from "@ui-sdk/react/number-input"
import { PasswordInput, PasswordInputControl, PasswordInputToggle } from "@ui-sdk/react/password-input"
import { Textarea } from "@ui-sdk/react/textarea"
import { ApiError, del, errorMessage, isDemo, patch, post, put } from "../api/client"
import type {
  Account,
  AccountCapacity,
  ApiProvider,
  Dialect,
  EstimatedPool,
  Provider,
  ProviderBody,
  SigninComplete,
  SigninProviderStatus,
  SigninProviders,
  SigninStart,
  SigninStartBody,
  OverviewResponse,
  PoolCapacitySnapshot,
  Pricing,
  ProviderCapacity,
  Runway,
} from "../api/types"
import { AccountDrawer } from "../components/AccountDrawer"
import { AddModelsDialog } from "../components/AddModelsDialog"
import { AccountList, ProviderHead, plansName, type RowAction } from "../components/Capacity"
import { Icon } from "../components/Icon"
import { BlockError, Button, Confirm, CopyButton, Empty, Loading, Pick, ReloadNotice, Seg, Stamp, SwitchRow, notifyOk } from "../components/ui"
import { capacityFor, deriveProviderCapacity, inProviderLane, laneAccounts, lanesOf, poolOfSeat, providerDomId, providerKey, providerLabel, runwayFor, withHealth, type Lane } from "../lib/capacity"
import { refreshCatalog, splitList } from "../lib/catalog"
import { compileGlob, globText, patternProblem } from "../lib/providerModels"
import { HEALTH_REASON_WORD, PROVIDERS, capParts, capSkip, dialectName, pausedTitle, plural, providerName, statusLabel, usd, when } from "../lib/format"
import { domainKey, drainedDomains, type DomainDrain } from "../lib/health"
import { invalidate, useNow, useResource } from "../lib/resource"
import { navigate, useQuery } from "../lib/router"

// ------------------------------------------------------------------ sign-in

interface SigninSeed {
  provider: Provider
  label: string
  /** Set when signing in again to an account that already exists. */
  accountId?: string
}

export function signinBody(seed: { provider: Provider; label: string; accountId?: string }): SigninStartBody {
  const body: SigninStartBody = { provider: seed.provider, label: seed.label.trim() }
  if (seed.accountId) body.account_id = seed.accountId
  return body
}

/** `PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_SECRET` -> `client_secret`. */
export function configKey(envVar: string): string {
  const m = /_OAUTH_([A-Z_]+)$/.exec(envVar)
  return (m?.[1] ?? envVar).toLowerCase()
}

/** What an unconfigured provider needs before sign-in can work. */
export function SigninSetup({ status }: { status: SigninProviderStatus }) {
  const keys = status.missing.map(configKey)
  return (
    <div className="setup" role="note" aria-label={`${providerName[status.provider]} sign-in setup`}>
      <p className="setup-lead">{providerName[status.provider]} needs an OAuth client</p>
      {status.missing.map((v) => (
        <div className="code" key={v}>
          <span translate="no">{v}</span>
          <CopyButton text={v} what={v} />
        </div>
      ))}
      {status.config_section ? (
        <p className="setup-alt">
          Restart after setting, or add <code translate="no">{keys.join(", ")}</code> to <code translate="no">[{status.config_section}]</code> in config.toml.
        </p>
      ) : null}
    </div>
  )
}

function SigninDialog({ seed, readiness, onClose }: { seed: SigninSeed | null; readiness: SigninProviderStatus[]; onClose: () => void }) {
  const [provider, setProvider] = useState<Provider>("claude_code")
  const [label, setLabel] = useState("")
  const [flow, setFlow] = useState<SigninStart | null>(null)
  const [input, setInput] = useState("")
  const [error, setError] = useState<string | null>(null)

  useEffect(() => {
    if (seed) {
      setProvider(seed.provider)
      setLabel(seed.label)
      setFlow(null)
      setInput("")
      setError(null)
    }
  }, [seed])

  const device = flow?.kind === "device_code"
  // Unknown readiness (still loading, older router) never blocks sign-in.
  const blocked = readiness.find((r) => r.provider === provider && !r.ready) ?? null

  return (
    <Dialog
      open={seed !== null}
      onOpenChange={(o) => {
        if (!o) onClose()
      }}
    >
      <DialogBackdrop />
      <DialogContent>
        <div className="dlg-head">
          <div>
            <DialogTitle>{flow ? `Sign in to ${providerName[flow.provider]}` : seed?.accountId ? `Sign in to ${seed.label}` : "Add account"}</DialogTitle>
            {flow ? <DialogDescription>{flow.instructions}</DialogDescription> : null}
          </div>
        </div>

        {!flow ? (
          <form className="form" onSubmit={(e) => e.preventDefault()}>
            {seed?.accountId ? null : (
              <>
                <div className="form" style={{ gap: 6 }}>
                  <span className="lbl" id="prov-lbl">
                    Provider
                  </span>
                  <Seg
                    label="Provider"
                    value={provider}
                    onChange={setProvider}
                    items={PROVIDERS.map((p) => ({ value: p, label: providerName[p] }))}
                  />
                </div>
                <Field>
                  <FieldLabel>Label</FieldLabel>
                  <Input value={label} onValueChange={(v) => setLabel(v)} placeholder={`${providerName[provider]} #1…`} autoComplete="off" />
                </Field>
              </>
            )}
            {blocked ? <SigninSetup status={blocked} /> : null}
            {error ? (
              <p className="inline-err" role="alert">
                {error}
              </p>
            ) : null}
            <div className="dlg-actions">
              <Button
                type="submit"
                className="btn btn-inv"
                disabled={!!blocked}
                onClick={async () => {
                  setError(null)
                  try {
                    setFlow(await post<SigninStart>("/api/accounts/signin/start", signinBody({ provider, label, accountId: seed?.accountId })))
                  } catch (e) {
                    setError(errorMessage(e))
                  }
                }}
              >
                Continue
              </Button>
              <DialogClose className="btn btn-ghost">Cancel</DialogClose>
            </div>
          </form>
        ) : (
          <form className="form" onSubmit={(e) => e.preventDefault()}>
            <div className="form" style={{ gap: 6 }}>
              <span className="lbl">{device ? "Open this page" : "Sign-in link"}</span>
              <div className="code">
                <span>{flow.auth_url}</span>
                <a className="btn btn-sm" href={flow.auth_url} target="_blank" rel="noreferrer noopener">
                  <Icon name="external" size="sm" />
                  Open
                </a>
                <CopyButton text={flow.auth_url} what="sign-in link" />
              </div>
            </div>
            {flow.user_code ? (
              <div className="form" style={{ gap: 6 }}>
                <span className="lbl">Code</span>
                <div className="code big">
                  <span>{flow.user_code}</span>
                  <CopyButton text={flow.user_code} what="code" />
                </div>
              </div>
            ) : null}
            {!device ? (
              <Field>
                <FieldLabel>Address or code you land on</FieldLabel>
                <Input
                  className="mono"
                  value={input}
                  onValueChange={(v) => setInput(v)}
                  placeholder="https://…?code=…"
                  data-agent-secret
                  autoComplete="off"
                  spellCheck={false}
                />
              </Field>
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
                disabled={!device && !input.trim()}
                onClick={async () => {
                  setError(null)
                  try {
                    const r = await post<SigninComplete>("/api/accounts/signin/complete", { flow_id: flow.flow_id, input: input.trim() })
                    invalidate()
                    const name = r.account?.label || r.result.account_id
                    notifyOk(seed?.accountId ? `${name} signed in` : `${name} added`, r.result.probe_error ?? undefined)
                    onClose()
                  } catch (e) {
                    setError(errorMessage(e))
                  }
                }}
              >
                {device ? "I've signed in" : "Finish"}
              </Button>
              <Button className="btn btn-ghost" onClick={() => setFlow(null)}>
                Back
              </Button>
            </div>
          </form>
        )}
      </DialogContent>
    </Dialog>
  )
}

// ------------------------------------------------------------------ accounts

/** Matches the router's limit on account labels. */
export const LABEL_MAX = 128

function RenameDialog({ account, onClose }: { account: Account | null; onClose: () => void }) {
  const [label, setLabel] = useState("")
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)

  useEffect(() => {
    if (account) {
      setLabel(account.label || account.id)
      setError(null)
      setBusy(false)
    }
  }, [account])

  const next = label.trim()
  const canSave = !!account && !!next && next !== account.label && !busy

  const save = async () => {
    if (!account || !canSave) return
    setError(null)
    setBusy(true)
    try {
      const r = await patch<Account>(`/api/accounts/${encodeURIComponent(account.id)}`, { label: next })
      invalidate()
      notifyOk(`Renamed to ${r.label || next}`)
      onClose()
    } catch (e) {
      setError(errorMessage(e))
      setBusy(false)
    }
  }

  return (
    <Dialog
      open={account !== null}
      onOpenChange={(o) => {
        if (!o) onClose()
      }}
    >
      <DialogBackdrop />
      <DialogContent>
        <div className="dlg-head">
          <div>
            <DialogTitle>Rename {account?.label || account?.id}</DialogTitle>
          </div>
        </div>
        <form
          className="form"
          onSubmit={(e) => {
            e.preventDefault()
            void save()
          }}
        >
          <Field invalid={!!error}>
            <FieldLabel>Label</FieldLabel>
            <Input
              value={label}
              onValueChange={(v) => setLabel(v)}
              maxLength={LABEL_MAX}
              autoComplete="off"
              spellCheck={false}
              onFocus={(e) => e.currentTarget.select()}
            />
          </Field>
          {error ? (
            <p className="inline-err" role="alert">
              {error}
            </p>
          ) : null}
          <div className="dlg-actions">
            <Button type="submit" className="btn btn-inv" disabled={!canSave}>
              Save
            </Button>
            <DialogClose className="btn btn-ghost">Cancel</DialogClose>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  )
}

/** `39 accounts`, or `39 · 2 issues` when some are not serving. */
export function groupSummary(accounts: Account[]): string {
  const issues = accounts.filter((a) => statusLabel(a) !== "Active").length
  return issues ? `${accounts.length} · ${plural(issues, "issue")}` : plural(accounts.length, "account")
}

/**
 * The collapsed provider header's alert, when enabled accounts need action:
 * `1 needs sign-in`, `2 to verify`, or `3 need action` for a mix.
 */
export function criticalBadge(accounts: Account[]): string | null {
  const on = accounts.filter((a) => a.enabled)
  const signin = on.filter((a) => a.needs_signin).length
  const verify = on.filter((a) => !a.needs_signin && a.validation_required).length
  if (signin && verify) return `${signin + verify} need action`
  if (signin) return `${signin} ${signin === 1 ? "needs" : "need"} sign-in`
  if (verify) return `${verify} to verify`
  return null
}

/** Known providers in their usual order, then any others the router reports. */
export function providerGroups(accounts: Account[]): Provider[] {
  const known = PROVIDERS.filter((p) => accounts.some((a) => a.provider === p))
  const extra = [...new Set(accounts.map((a) => a.provider))].filter((p) => !PROVIDERS.includes(p))
  return [...known, ...extra]
}

/** The one action on an account row in Accounts: sign in when it needs it, otherwise its details. */
export function accountsRowAction(cap: AccountCapacity, account: Account | undefined, onSignin: (a: Account) => void, onOpen: (id: string) => void): RowAction {
  const name = account ? account.label || account.id : cap.label || cap.account_id
  if (account?.needs_signin) return { label: "Sign in", aria: `Sign in ${name}`, primary: true, onClick: () => onSignin(account) }
  return { label: "Details", aria: `Details for ${name}`, onClick: () => onOpen(cap.account_id) }
}

/** One pool's accounts: a provider, or one Antigravity lane with its rows read on that lane's quota alone. */
function SubscriptionGroup({
  provider,
  accounts,
  caps,
  pool,
  now,
  onSignin,
  onOpen,
  teamPools,
}: {
  provider: Provider
  accounts: Account[]
  /** The pool's rows, already read for it. */
  caps: AccountCapacity[]
  pool: ProviderCapacity
  now: number
  /** Estimated Team pools, shown under the Gemini lane. */
  teamPools?: readonly EstimatedPool[] | null
  onSignin: (a: Account) => void
  onOpen: (id: string) => void
}) {
  const alert = criticalBadge(accounts)
  const byId = new Map(accounts.map((a) => [a.id, a]))
  return (
    <section className="pblock" aria-labelledby={providerDomId(pool)}>
      <ProviderHead
        cap={pool}
        accounts={caps}
        end={alert ? <span className="tag tag-crit">{alert}</span> : null}
        pools={teamPools}
        now={now}
      />
      <AccountList
        provider={provider}
        name={pool.group ? providerLabel(pool, true) : undefined}
        caps={caps}
        accounts={byId}
        now={now}
        onOpen={onOpen}
        actionFor={(c) => accountsRowAction(c, byId.get(c.account_id), onSignin, onOpen)}
        pools={teamPools}
      />
    </section>
  )
}

/**
 * The pools a provider is shown as on Accounts: the router's own while its snapshot lists the provider, otherwise
 * worked out here (Antigravity split into its Gemini and third-party lanes).
 */
export function accountPools(provider: Provider, caps: AccountCapacity[], snapshot: PoolCapacitySnapshot | null | undefined, runway: Runway[] = []): Lane[] {
  const fromRouter = (snapshot?.providers ?? []).filter((x) => x.provider === provider)
  return fromRouter.length > 0 ? fromRouter.map((x) => ({ provider, group: x.group ?? null })) : lanesOf(provider, caps, runway)
}

/**
 * One line for a Workspace domain whose seats all stopped serving: domain · plan · seats · since. It stands in for
 * an alert per seat; the rows keep their own state chip.
 */
export function DomainNotice({ d, now }: { d: DomainDrain; now: number }) {
  const plan = plansName(d.plan_tier)
  return (
    <div className="attn" role="note" aria-label={`${HEALTH_REASON_WORD.TENANT_DRAIN}: ${d.domain}`}>
      <span className="msg">
        <span className="dot dot-sig" aria-hidden="true" />
        {HEALTH_REASON_WORD.TENANT_DRAIN}
        <span className="mu num">
          <span className="mono" translate="no">
            {d.domain}
          </span>
          {[plan || null, plural(d.count, "account"), `since ${when(d.since, now)}`]
            .filter(Boolean)
            .map((t) => ` · ${t}`)
            .join("")}
        </span>
      </span>
    </div>
  )
}

// ------------------------------------------------------------------ API providers

const DIALECTS: Dialect[] = ["openai_chat", "openai_responses", "anthropic_messages", "gemini_native"]

function parseAliases(text: string): Record<string, string> {
  const out: Record<string, string> = {}
  for (const line of text.split("\n")) {
    const [k, v] = line.split("=").map((s) => s.trim())
    if (k && v) out[k] = v
  }
  return out
}

export const PROVIDER_ID = /^[a-z0-9][a-z0-9_-]{0,63}$/

export function providerSlug(s: string): string {
  return s
    .toLowerCase()
    .trim()
    .replace(/[^a-z0-9_]+/g, "-")
    .replace(/^[-_]+|-+$/g, "")
    .slice(0, 64)
    .replace(/-+$/, "")
}

/** Prices a provider has before any are set. */
export const NO_PRICING: Pricing = { input_per_mtok: 0, output_per_mtok: 0, cache_read_per_mtok: 0, cache_write_per_mtok: 0, per_image: 0 }

/** The router's limits: priority is a signed 32-bit whole number, weight an unsigned one of at least 1. */
export const PRIORITY_MIN = -2147483648
export const PRIORITY_MAX = 2147483647
export const WEIGHT_MIN = 1
export const WEIGHT_MAX = 4294967295
/** Prices are kept to millionths of a dollar per 1M tokens. */
const PRICE_DIGITS = 6
const PRICE_STEP = 0.000001
const PRICE_FORMAT: Intl.NumberFormatOptions = { maximumFractionDigits: PRICE_DIGITS }

const PRICE_LARGE_STEP = 0.01

/**
 * Home/End move the caret, as in any text field. The number input would otherwise set the value to its min/max
 * (`@ui-sdk/core` number-input-api.js:246-252); a prevented keydown skips that (`@ui-sdk/react` use-primitive.js:388-390).
 */
function caretHomeEnd(event: KeyboardEvent<HTMLInputElement>) {
  if (event.nativeEvent.isComposing) return
  if ((event.key !== "Home" && event.key !== "End") || event.ctrlKey || event.metaKey || event.altKey) return
  event.preventDefault()
  const input = event.currentTarget
  const to = event.key === "Home" ? 0 : input.value.length
  if (!event.shiftKey) {
    input.setSelectionRange(to, to)
    return
  }
  const start = input.selectionStart ?? to
  const end = input.selectionEnd ?? to
  const anchor = input.selectionDirection === "backward" ? end : start
  input.setSelectionRange(Math.min(anchor, to), Math.max(anchor, to), to < anchor ? "backward" : "forward")
}

/** Keys the number input steps by; it leaves Ctrl/Meta and Alt+PageUp/PageDown alone (`@ui-sdk/core` number-input-api.js:235-244). */
function stepKey(event: KeyboardEvent<HTMLInputElement>) {
  if (event.ctrlKey || event.metaKey) return false
  if (event.key === "ArrowUp" || event.key === "ArrowDown") return true
  return (event.key === "PageUp" || event.key === "PageDown") && !event.altKey
}

/**
 * Keys in a cap field: Home/End move the caret, and an empty one ("No cap") doesn't step, since stepping starts from 0
 * (`@ui-sdk/core` number-input-api.js:144) and a $0 cap pauses the API. The wheel only steps when `wheel` is set
 * (number-input-api.js:48, 261), and the field has no step buttons or scrub area. An agent's step or set goes through
 * the agent bridge instead, where the field's `data-agent-confirm` asks the person (see CapField).
 */
function capKeyDown(empty: boolean) {
  return (event: KeyboardEvent<HTMLInputElement>) => {
    caretHomeEnd(event)
    if (empty && !event.nativeEvent.isComposing && stepKey(event)) event.preventDefault()
  }
}

/**
 * A spending cap: empty is no cap, $0 pauses the API. The input is always `data-agent-confirm`, so any agent change
 * needs the person at the screen: clearing a cap or raising it loosens the spend guard, and from empty an agent's
 * `increment`/`decrement` steps from 0 (number-input-api.js:144, 167-176). The bridge reads the mark before each step
 * and can't see the value it would set, so the mark doesn't depend on the value. The person's own typing never asks.
 */
function CapField({
  label,
  agentNote,
  value,
  onChange,
}: {
  label: string
  /** What an agent asks the person before changing this cap. */
  agentNote: string
  value: number | null
  onChange: (v: number | null) => void
}) {
  const empty = value === null
  return (
    <Field>
      <FieldLabel>{label}</FieldLabel>
      <NumberInput value={value} onValueChange={(v) => onChange(v)} min={0} step={0.01}>
        <NumberInputGroup>
          <NumberInputControl
            placeholder="No cap"
            onKeyDown={capKeyDown(empty)}
            data-agent-confirm={agentNote}
          />
        </NumberInputGroup>
      </NumberInput>
      {value === 0 ? (
        <FieldDescription className="field-tags">
          <span className="tag tag-mu">Paused</span>
        </FieldDescription>
      ) : null}
    </Field>
  )
}

/** The drawer's load-balancing fields; an empty one means the router's default. */
export interface Balance {
  priority: number | null
  weight: number | null
  input: number | null
  output: number | null
}

export function balanceOf(p: ApiProvider | null): Balance {
  return { priority: p?.priority ?? null, weight: p?.weight ?? null, input: p?.pricing?.input_per_mtok ?? null, output: p?.pricing?.output_per_mtok ?? null }
}

/**
 * The load-balancing fields to save: only those that differ from `saved`, so a save that leaves them alone keeps the
 * router's values. A changed price keeps the other saved prices.
 */
export function balanceBody(saved: ApiProvider | null, b: Balance): Pick<ProviderBody, "priority" | "weight" | "pricing"> {
  const out: Pick<ProviderBody, "priority" | "weight" | "pricing"> = {}
  const num = (v: number | null) => (v != null && Number.isFinite(v) ? v : null)
  const whole = (v: number | null, fallback: number, min: number, max: number) => Math.min(max, Math.max(min, Math.trunc(num(v) ?? fallback)))
  const price = (v: number | null | undefined) => Number(Math.max(0, num(v ?? null) ?? 0).toFixed(PRICE_DIGITS))
  const priority = whole(b.priority, 0, PRIORITY_MIN, PRIORITY_MAX)
  if (priority !== (saved?.priority ?? 0)) out.priority = priority
  const weight = whole(b.weight, 1, WEIGHT_MIN, WEIGHT_MAX)
  if (weight !== (saved?.weight ?? 1)) out.weight = weight
  const prices = { ...NO_PRICING, ...saved?.pricing }
  const input = price(b.input)
  const output = price(b.output)
  if (input !== price(prices.input_per_mtok) || output !== price(prices.output_per_mtok)) out.pricing = { ...prices, input_per_mtok: input, output_per_mtok: output }
  return out
}

function ProviderDialog({
  editing,
  open,
  onClose,
  takenIds,
}: {
  editing: ApiProvider | null
  open: boolean
  onClose: () => void
  /**
   * IDs already saved, so Add refuses them up front (the router refuses them too, with a 409). Undefined means the
   * list hasn't loaded (still loading, or the load failed), so no ID can be checked and Add stays off until it's in.
   */
  takenIds: readonly string[] | undefined
}) {
  const [id, setId] = useState("")
  const [name, setName] = useState("")
  const [dialect, setDialect] = useState<Dialect>("openai_chat")
  const [baseUrl, setBaseUrl] = useState("")
  const [key, setKey] = useState("")
  const [aliases, setAliases] = useState("")
  const [daily, setDaily] = useState<number | null>(null)
  const [monthly, setMonthly] = useState<number | null>(null)
  const [balance, setBalance] = useState<Balance>(() => balanceOf(null))
  const [discover, setDiscover] = useState(false)
  const [include, setInclude] = useState("")
  const [exclude, setExclude] = useState("")
  const [modelsPath, setModelsPath] = useState("")
  const [choosing, setChoosing] = useState(false)
  const [error, setError] = useState<string | null>(null)
  // An ID the router said is saved (409) though the list here didn't have it yet.
  const [serverTaken, setServerTaken] = useState<string | null>(null)
  const idInput = useRef<HTMLInputElement>(null)
  // After a 409 the Add button turns off, so move focus to the ID: once the
  // "already exists" line has rendered, its aria-describedby is read out.
  useEffect(() => {
    if (serverTaken) idInput.current?.focus()
  }, [serverTaken])

  useEffect(() => {
    if (!open) return
    setId(editing?.id ?? "")
    setName(editing?.name ?? "")
    setDialect(editing?.dialect ?? "openai_chat")
    setBaseUrl(editing?.base_url ?? "")
    setKey("")
    setAliases(
      Object.entries(editing?.model_aliases ?? {})
        .map(([k, v]) => `${k} = ${v}`)
        .join("\n")
    )
    setDaily(editing?.daily_cap_usd ?? null)
    setMonthly(editing?.monthly_cap_usd ?? null)
    setBalance(balanceOf(editing))
    setDiscover(editing?.discovery?.enabled ?? false)
    setInclude((editing?.discovery?.include ?? []).join(", "))
    setExclude((editing?.discovery?.exclude ?? []).join(", "))
    setModelsPath(editing?.discovery?.models_path ?? "")
    setChoosing(false)
    setError(null)
    setServerTaken(null)
  }, [open, editing])

  const includeList = useMemo(() => splitList(include), [include])
  const excludeList = useMemo(() => splitList(exclude), [exclude])
  const discoveryStatus = useMemo(() => includeStatus(includeList, excludeList), [includeList, excludeList])
  const chooseFrom = useMemo(() => (editing ? [editing] : []), [editing])
  const finalId = editing ? editing.id : id.trim() || providerSlug(name)
  const idsUnknown = !editing && takenIds === undefined
  const idError =
    editing || !finalId
      ? null
      : !PROVIDER_ID.test(finalId)
        ? "Lowercase letters, digits, - and _; up to 64, starting with a letter or digit"
        : takenIds?.includes(finalId) || serverTaken === finalId
          ? "An API with this ID already exists"
          : null

  return (
    <Dialog
      open={open}
      onOpenChange={(o) => {
        if (!o) onClose()
      }}
    >
      <DialogBackdrop />
      <DialogContent className="dlg-wide">
        <div className="dlg-head">
          <div>
            <DialogTitle>{editing ? `Edit ${editing.name || editing.id}` : "Add API"}</DialogTitle>
          </div>
        </div>
        <form className="form" onSubmit={(e) => e.preventDefault()}>
          <div className="form-row">
            <Field>
              <FieldLabel>Name</FieldLabel>
              <Input value={name} onValueChange={(v) => setName(v)} placeholder="Anthropic API…" autoComplete="off" />
            </Field>
            {editing ? (
              <Field>
                <FieldLabel>ID</FieldLabel>
                <Input className="mono" value={editing.id} readOnly />
              </Field>
            ) : (
              <Field invalid={!!idError}>
                <FieldLabel>ID</FieldLabel>
                <Input
                  ref={idInput}
                  className="mono"
                  value={id}
                  onValueChange={(v) => setId(v.slice(0, 64))}
                  maxLength={64}
                  pattern="[a-z0-9][a-z0-9_\-]{0,63}"
                  placeholder={`${providerSlug(name) || "anthropic-api"}…`}
                  autoComplete="off"
                  spellCheck={false}
                />
                {idError ? (
                  <FieldDescription>{idError}</FieldDescription>
                ) : idsUnknown ? (
                  <FieldDescription>Can't check this ID until the custom APIs load</FieldDescription>
                ) : null}
              </Field>
            )}
          </div>
          <div className="form-row">
            <Pick label="Dialect" showLabel value={dialect} items={DIALECTS.map((d) => ({ value: d, label: dialectName[d] }))} onChange={(v) => setDialect(v as Dialect)} />
            <Field>
              <FieldLabel>Base URL</FieldLabel>
              {/* This URL gets the key typed in this form, and in Edit this API's saved keys too, so an agent's change
                  asks the person. */}
              <Input
                className="mono"
                type="url"
                value={baseUrl}
                onValueChange={(v) => setBaseUrl(v)}
                placeholder="https://api.openai.com/v1…"
                autoComplete="off"
                spellCheck={false}
                data-agent-confirm="Changes where this API's keys are sent"
              />
            </Field>
          </div>
          <Field>
            <FieldLabel>{editing ? "Add a key" : "API key"}</FieldLabel>
            <PasswordInput value={key} onValueChange={(v) => setKey(v)} autoComplete="off">
              <PasswordInputControl className="mono" placeholder={editing?.keys.length ? `Saved: ${editing.keys.map((k) => k.hint).join(", ")}` : ""} />
              <PasswordInputToggle aria-label="Show key">Show</PasswordInputToggle>
            </PasswordInput>
          </Field>
          <Field>
            <FieldLabel>Model aliases</FieldLabel>
            <Textarea value={aliases} onValueChange={(v: string) => setAliases(v)} placeholder="claude-opus-5-5 = anthropic/claude-opus-5.5…" spellCheck={false} />
            <FieldDescription>One per line: route model = upstream model</FieldDescription>
          </Field>
          <div className="form-row">
            <CapField label="Daily cap, USD" agentNote="Changes the daily spending cap" value={daily} onChange={setDaily} />
            <CapField label="Monthly cap, USD" agentNote="Changes the monthly spending cap" value={monthly} onChange={setMonthly} />
          </div>
          <div className="form-row">
            <Field>
              <FieldLabel>Priority</FieldLabel>
              <NumberInput value={balance.priority} onValueChange={(v) => setBalance((b) => ({ ...b, priority: v }))} min={PRIORITY_MIN} max={PRIORITY_MAX} step={1}>
                <NumberInputGroup>
                  <NumberInputControl placeholder="0" onKeyDown={caretHomeEnd} />
                </NumberInputGroup>
              </NumberInput>
              <FieldDescription>Lower goes first</FieldDescription>
            </Field>
            <Field>
              <FieldLabel>Weight</FieldLabel>
              <NumberInput value={balance.weight} onValueChange={(v) => setBalance((b) => ({ ...b, weight: v }))} min={WEIGHT_MIN} max={WEIGHT_MAX} step={1}>
                <NumberInputGroup>
                  <NumberInputControl placeholder="1" onKeyDown={caretHomeEnd} />
                </NumberInputGroup>
              </NumberInput>
            </Field>
          </div>
          {/* Spend is worked out from these prices, so a lower price lets more through every cap: an agent's change
              asks the person, the same as a cap's. */}
          <div className="form-row">
            <Field>
              <FieldLabel>Input price, USD per 1M tokens</FieldLabel>
              <NumberInput value={balance.input} onValueChange={(v) => setBalance((b) => ({ ...b, input: v }))} min={0} step={PRICE_STEP} largeStep={PRICE_LARGE_STEP} format={PRICE_FORMAT}>
                <NumberInputGroup>
                  <NumberInputControl placeholder="0" onKeyDown={caretHomeEnd} data-agent-confirm="Changes the input price" />
                </NumberInputGroup>
              </NumberInput>
            </Field>
            <Field>
              <FieldLabel>Output price, USD per 1M tokens</FieldLabel>
              <NumberInput value={balance.output} onValueChange={(v) => setBalance((b) => ({ ...b, output: v }))} min={0} step={PRICE_STEP} largeStep={PRICE_LARGE_STEP} format={PRICE_FORMAT}>
                <NumberInputGroup>
                  <NumberInputControl placeholder="0" onKeyDown={caretHomeEnd} data-agent-confirm="Changes the output price" />
                </NumberInputGroup>
              </NumberInput>
            </Field>
          </div>
          <SwitchRow label="Discover models automatically" checked={discover} onChange={setDiscover} />
          {discover ? (
            <>
              <div className="form-row">
                <Field>
                  <FieldLabel>Include patterns</FieldLabel>
                  <Input className="mono" value={include} onValueChange={(v) => setInclude(v)} placeholder="All models" autoComplete="off" spellCheck={false} />
                  <FieldDescription>Comma separated, like gpt-*</FieldDescription>
                </Field>
                <Field>
                  <FieldLabel>Exclude patterns</FieldLabel>
                  <Input className="mono" value={exclude} onValueChange={(v) => setExclude(v)} placeholder="None" autoComplete="off" spellCheck={false} />
                </Field>
              </div>
              {editing ? (
                <>
                  <div className="form-acts">
                    <Button className="btn btn-sm btn-line" onClick={() => setChoosing(true)}>
                      Choose models
                    </Button>
                  </div>
                  <AddModelsDialog
                    open={choosing}
                    onOpenChange={setChoosing}
                    title={`Choose ${editing.name || editing.id} models`}
                    providers={chooseFrom}
                    unavailable={discoveryStatus}
                    note={includeList.length === 0 ? "Every model is discovered now. Picking limits discovery to your picks." : null}
                    actionLabel={(n) => (n > 0 ? `Include ${n.toLocaleString()} ${n === 1 ? "model" : "models"}` : "Include models")}
                    onAdd={(picks) => {
                      setInclude((cur) => appendPatterns(cur, picks.map((p) => p.model.id)))
                      return { failed: [] }
                    }}
                  />
                </>
              ) : null}
              <Field>
                <FieldLabel>Models path</FieldLabel>
                <Input className="mono" value={modelsPath} onValueChange={(v) => setModelsPath(v)} placeholder="Default" autoComplete="off" spellCheck={false} />
              </Field>
            </>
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
              disabled={!finalId || !!idError || idsUnknown || !baseUrl.trim() || (!editing && !key.trim())}
              onClick={async () => {
                setError(null)
                // Edit sends an emptied cap as null so the router clears it. Add leaves an empty cap out.
                const body: ProviderBody = {
                  id: finalId,
                  name: name.trim() || finalId,
                  dialect,
                  base_url: baseUrl.trim(),
                  api_keys: key.trim() ? [key.trim()] : [],
                  model_aliases: parseAliases(aliases),
                  ...(editing || daily != null ? { daily_cap_usd: daily } : {}),
                  ...(editing || monthly != null ? { monthly_cap_usd: monthly } : {}),
                  ...balanceBody(editing, balance),
                  // Always sent, so turning discovery off is saved too.
                  discovery: { enabled: discover, include: splitList(include), exclude: splitList(exclude), models_path: modelsPath.trim() || null },
                }
                try {
                  if (editing) await put(`/api/providers/${encodeURIComponent(editing.id)}`, body)
                  else await post("/api/providers", body)
                  setKey("")
                  invalidate()
                  notifyOk(editing ? "API saved" : "API added")
                  onClose()
                } catch (e) {
                  if (!editing && e instanceof ApiError && e.status === 409) {
                    // Saved since the list loaded: show it on the ID, keep everything typed, reload the list.
                    setServerTaken(finalId)
                    invalidate()
                    return
                  }
                  setError(errorMessage(e))
                }
              }}
            >
              {editing ? "Save" : "Add API"}
            </Button>
            <DialogClose className="btn btn-ghost">Cancel</DialogClose>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  )
}

const modelsWord = (n: number) => (n === 1 ? "1 model" : `${n} models`)

/**
 * The API row's status tag. A $0 cap is Paused: it stands in for "cap reached" (a $0 cap is always reached and never
 * rolls over, even when the other cap is the one that tripped) and for Healthy or no health yet. Live health on an
 * enabled API at a $0 cap always carries a spend-cap skip (pool.rs `peek_provider_available` checks caps right after
 * Disabled), so Paused stands in for breaker and model tags too. Disabled keeps its own tag. Only health without a
 * spend-cap skip keeps another tag and gets Paused beside it from the row: test fixtures with a breaker or degraded
 * models, and the demo's keyless APIs (`NO_KEYS`).
 */
export function breakerLabel(p: ApiProvider): { text: string; crit: boolean; title?: string; models?: string[]; paused?: boolean } {
  const h = p.health
  if (!p.enabled) return { text: "Disabled", crit: false }
  const pausedBy = pausedTitle(p)
  const paused = pausedBy ? { text: "Paused", crit: false, title: pausedBy, paused: true } : null
  if (!h) return paused ?? { text: "—", crit: false }
  if (h.skip_reason && h.skip_reason !== "BREAKER_OPEN") {
    const skip = capSkip(p, h.skip_reason)
    if (skip.paused && paused) return paused
    return { text: skip.text, crit: true }
  }
  const models = h.model_breakers ?? []
  if (models.length > 0) {
    const open = models.filter((b) => b.breaker === "open").map((b) => b.model)
    if (open.length > 0) return { text: `${modelsWord(open.length)} open`, crit: true, title: open.join(", "), models: open }
    const probing = models.filter((b) => b.breaker === "half_open").map((b) => b.model)
    if (probing.length > 0) return { text: `${modelsWord(probing.length)} probing`, crit: false, title: probing.join(", "), models: probing }
    return paused ?? { text: "Healthy", crit: false }
  }
  if (h.breaker === "open") return { text: "Breaker open", crit: true }
  if (h.breaker === "half_open") return { text: "Probing", crit: false }
  return paused ?? { text: "Healthy", crit: false }
}

const SHOWN_MODELS = 2

function DegradedModels({ models, providerName }: { models: string[]; providerName: string }) {
  const [expanded, setExpanded] = useState(false)
  const rest = models.length - SHOWN_MODELS
  const shown = rest > 0 && !expanded ? models.slice(0, SHOWN_MODELS) : models
  return (
    <span className="mb-models">
      <span className="mono" translate="no">
        {shown.join(", ")}
      </span>
      {rest > 0 ? (
        <>
          {" "}
          <Button
            type="button"
            className="mb-more"
            aria-expanded={expanded}
            aria-label={
              expanded
                ? `Show less for ${providerName}`
                : `+${rest} more ${rest === 1 ? "model" : "models"} on ${providerName}`
            }
            onClick={() => setExpanded((v) => !v)}
          >
            {expanded ? "Show less" : `+${rest} more`}
          </Button>
        </>
      ) : null}
    </span>
  )
}

/**
 * How discovery treats a model id under these patterns, matched as the router matches them: "Excluded", "Included"
 * (only when Include lists something; empty means everything), an id that can't be a pattern, or null when picking it
 * would add it.
 */
export function includeStatus(include: readonly string[], exclude: readonly string[]) {
  const inc = include.map(compileGlob)
  const exc = exclude.map(compileGlob)
  return (_: ApiProvider, id: string): string | null => {
    const t = globText(id)
    if (exc.some((m) => m(t))) return "Excluded"
    if (inc.some((m) => m(t))) return "Included"
    return patternProblem(id, t)
  }
}

/** The Include list with `ids` added at its end, each once, comma separated as the field reads. */
export function appendPatterns(current: string, ids: readonly string[]): string {
  const list = splitList(current)
  for (const id of ids) if (!list.includes(id)) list.push(id)
  return list.join(", ")
}

/** Hover text for the Discovery tag: the include and exclude patterns, when set. */
export function discoveryTitle(p: ApiProvider): string | undefined {
  const inc = p.discovery?.include ?? []
  const exc = p.discovery?.exclude ?? []
  const parts = [inc.length ? `Includes ${inc.join(", ")}` : "", exc.length ? `Excludes ${exc.join(", ")}` : ""].filter(Boolean)
  return parts.length ? parts.join("; ") : undefined
}

export function ProviderRow({ p, onEdit }: { p: ApiProvider; onEdit: (p: ApiProvider) => void }) {
  const b = breakerLabel(p)
  // Beside a tag that isn't Paused itself; never on a disabled API. Live $0-cap health always carries a spend-cap skip
  // (see breakerLabel), so this only shows on health without one: fixtures and the demo's keyless APIs.
  const paused = p.enabled && !b.paused ? pausedTitle(p) : undefined
  const h = p.health
  const name = p.name || p.id
  const [refreshing, setRefreshing] = useState(false)
  return (
    <div className="row prov">
      <div className="t">
        <b>{p.name || p.id}</b>
        <span className="sub">
          {dialectName[p.dialect]} · <span className="mono" translate="no">{p.base_url}</span>
        </span>
      </div>
      <div className="c2 fig">
        {`${usd(h?.spend_today_usd ?? 0)} today`}
        <span>
          {capParts(p).map((t, i, all) => (
            <Fragment key={i}>
              {i > 0 ? " " : null}
              <span className="cap-tok">{i < all.length - 1 ? `${t} ·` : t}</span>
            </Fragment>
          ))}
        </span>
      </div>
      <div className="c3">
        <span className={b.crit ? "tag tag-crit" : "tag tag-mu"} title={b.title}>
          {b.text}
        </span>
        {b.models && b.models.length > 0 ? <DegradedModels models={b.models} providerName={p.name || p.id} /> : null}
        {paused ? (
          <span className="tag tag-mu" title={paused}>
            Paused
          </span>
        ) : null}
        {h?.credit_warning ? (
          <span className="tag tag-crit" title={h.credit_warning.message}>
            {h.credit_warning.kind === "exhausted" ? "Out of credit" : "Low credit"}
          </span>
        ) : null}
        {p.discovery?.enabled ? (
          <span className="tag tag-mu" title={discoveryTitle(p)}>
            Discovery
          </span>
        ) : null}
      </div>
      <div className="acts">
        <Button className="btn btn-sm" aria-label={`Edit ${p.name || p.id}`} onClick={() => onEdit(p)}>
          Edit
        </Button>
        <Confirm
          trigger="Delete"
          triggerClass="btn btn-sm btn-ghost"
          title={`Delete ${p.name || p.id}?`}
          description="Its keys are wiped and it leaves every route."
          confirmLabel="Delete"
          onConfirm={async () => {
            await del(`/api/providers/${encodeURIComponent(p.id)}`)
            invalidate()
            notifyOk(`${p.name || p.id} deleted`)
          }}
        />
        {/* After Edit and Delete, so they keep their place when the actions wrap. */}
        {p.enabled ? (
          <Button
            className="btn btn-sm btn-ghost"
            aria-label={`Add models from ${name}`}
            onClick={() => navigate(`/routes?add=1&provider=${encodeURIComponent(p.id)}`)}
          >
            Add models
          </Button>
        ) : null}
        {p.enabled && p.discovery?.enabled ? (
          <Button
            className="btn btn-sm btn-ghost"
            aria-label={`Refresh models for ${name}`}
            disabled={refreshing}
            onClick={async () => {
              setRefreshing(true)
              try {
                await refreshCatalog({ source_kind: "api_provider", source_id: p.id })
              } finally {
                setRefreshing(false)
              }
            }}
          >
            Refresh
          </Button>
        ) : null}
      </div>
    </div>
  )
}

// ------------------------------------------------------------------ view

export function Accounts() {
  const now = useNow()
  const q = useQuery()
  const accounts = useResource<{ accounts: Account[] }>("/api/accounts")
  const overview = useResource<OverviewResponse>("/api/overview")
  const providers = useResource<{ providers: ApiProvider[] }>("/api/providers")
  const signinProviders = useResource<SigninProviders>("/api/accounts/signin/providers")
  const [signin, setSignin] = useState<SigninSeed | null>(null)
  const [renaming, setRenaming] = useState<Account | null>(null)
  const [openId, setOpenId] = useState<string | null>(null)
  const [provDialog, setProvDialog] = useState<{ open: boolean; editing: ApiProvider | null }>({ open: false, editing: null })
  const list = accounts.data?.accounts ?? []

  const signinParam = q.get("signin")
  const renameParam = q.get("rename")
  const addParam = q.get("add")
  useEffect(() => {
    if (signinParam && accounts.data) {
      const a = accounts.data.accounts.find((x) => x.id === signinParam)
      if (a) setSignin({ provider: a.provider, label: a.label, accountId: a.id })
      navigate("/accounts", { replace: true })
    } else if (renameParam && accounts.data) {
      const a = accounts.data.accounts.find((x) => x.id === renameParam)
      if (a) setRenaming(a)
      navigate("/accounts", { replace: true })
    } else if (addParam) {
      setSignin({ provider: "claude_code", label: "" })
      navigate("/accounts", { replace: true })
    }
  }, [signinParam, renameParam, addParam, accounts.data])

  // Readiness can change with a config reload: refresh it whenever the dialog opens.
  const signinOpen = signin !== null
  const reloadSigninProviders = signinProviders.reload
  useEffect(() => {
    if (signinOpen) reloadSigninProviders()
  }, [signinOpen, reloadSigninProviders])

  // Another tab, an agent or a config reload can add an API: refresh the list whenever the API dialog opens, so Add
  // checks the ID against what's saved now.
  const provOpen = provDialog.open
  const reloadProviders = providers.reload
  useEffect(() => {
    if (provOpen) reloadProviders()
  }, [provOpen, reloadProviders])

  const groups = providerGroups(list)
  // The router's snapshot, with the accounts' own health applied (an excluded account never reads as ready or locked).
  const routerSnapshot = overview.data?.capacity ?? null
  const snapshot = routerSnapshot ? withHealth(routerSnapshot, list) : null
  const caps = capacityFor(list, snapshot, now)
  const startSignin = (x: Account) => setSignin({ provider: x.provider, label: x.label, accountId: x.id })
  const opened = openId ? (list.find((a) => a.id === openId) ?? null) : null
  const drained = drainedDomains(overview.data?.summary)

  return (
    <>
      <div className="tbar">
        <h1>Accounts</h1>
        {isDemo ? <span className="demo-flag">Demo</span> : null}
        <Stamp at={accounts.updatedAt} />
      </div>

      <ReloadNotice resources={[accounts, providers]} />

      <section aria-labelledby="subs-h">
        <div className="sec-h">
          <h2 id="subs-h">Subscriptions</h2>
          <Button className="btn btn-inv" onClick={() => setSignin({ provider: "claude_code", label: "" })}>
            <Icon name="plus" size="sm" />
            Add account
          </Button>
        </div>
        {accounts.error && !accounts.data ? (
          <BlockError error={accounts.error} what="accounts" onRetry={accounts.reload} />
        ) : !accounts.data ? (
          <Loading label="Loading accounts" />
        ) : list.length === 0 ? (
          <Empty>No subscription accounts yet.</Empty>
        ) : (
          <>
            {drained.map((d) => (
              <DomainNotice key={domainKey(d.domain)} d={d} now={now} />
            ))}
            <div className="pblocks">
              {groups.flatMap((p) => {
                const mine = list.filter((a) => a.provider === p)
                const mineCaps = mine.map((a) => caps.get(a.id)!)
                const runways = overview.data?.summary.runway ?? []
                // The router's pool figures hold while every row is the router's own; otherwise work them out from the rows.
                const routerOwn = mine.every((a) => snapshot?.accounts.includes(caps.get(a.id)!))
                return accountPools(p, mineCaps, snapshot, runways).map((lane) => {
                  const members = mine.filter((a) => inProviderLane(caps.get(a.id)!, lane))
                  if (lane.group && members.length === 0) return null
                  const routerPool = routerOwn ? snapshot?.providers.find((x) => providerKey(x) === providerKey(lane)) : undefined
                  const pool = routerPool ?? deriveProviderCapacity(p, mineCaps, runwayFor(runways, lane), lane.group)
                  return (
                    <SubscriptionGroup
                      key={providerKey(lane)}
                      provider={p}
                      accounts={members}
                      caps={laneAccounts(mineCaps, lane)}
                      pool={pool}
                      teamPools={snapshot?.estimates}
                      now={now}
                      onSignin={startSignin}
                      onOpen={setOpenId}
                    />
                  )
                })
              })}
            </div>
          </>
        )}
      </section>

      <section className="sec" aria-labelledby="apis-h">
        <div className="sec-h">
          <h2 id="apis-h">Custom APIs</h2>
          <Button className="btn" onClick={() => setProvDialog({ open: true, editing: null })}>
            <Icon name="plus" size="sm" />
            Add API
          </Button>
        </div>
        {providers.error && !providers.data ? (
          <BlockError error={providers.error} what="custom APIs" onRetry={providers.reload} />
        ) : !providers.data ? (
          <Loading label="Loading custom APIs" />
        ) : providers.data.providers.length === 0 ? (
          <Empty>No custom APIs. Add one to use as a paid fallback tier.</Empty>
        ) : (
          <div className="rows">
            <div className="row head prov" aria-hidden="true">
              <span>API</span>
              <span>Spend</span>
              <span>Health</span>
              <span />
            </div>
            {providers.data.providers.map((p) => (
              <ProviderRow key={p.id} p={p} onEdit={(x) => setProvDialog({ open: true, editing: x })} />
            ))}
          </div>
        )}
      </section>

      <AccountDrawer account={opened} cap={opened ? caps.get(opened.id) : undefined} pool={opened ? poolOfSeat(snapshot?.estimates, opened.id) : null} now={now} onClose={() => setOpenId(null)} onSignin={startSignin} onRename={setRenaming} />
      <SigninDialog seed={signin} readiness={signinProviders.data?.providers ?? []} onClose={() => setSignin(null)} />
      <RenameDialog account={renaming} onClose={() => setRenaming(null)} />
      <ProviderDialog
        open={provDialog.open}
        editing={provDialog.editing}
        takenIds={providers.data?.providers.map((p) => p.id)}
        onClose={() => setProvDialog({ open: false, editing: null })}
      />
    </>
  )
}
