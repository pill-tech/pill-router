import { useEffect, useState } from "react"
import { Collapsible, CollapsiblePanel, CollapsibleTrigger } from "@ui-sdk/react/collapsible"
import { Dialog, DialogBackdrop, DialogClose, DialogContent, DialogDescription, DialogTitle } from "@ui-sdk/react/dialog"
import { Field, FieldDescription, FieldLabel } from "@ui-sdk/react/field"
import { Input } from "@ui-sdk/react/input"
import { NumberInput, NumberInputControl, NumberInputGroup } from "@ui-sdk/react/number-input"
import { PasswordInput, PasswordInputControl, PasswordInputToggle } from "@ui-sdk/react/password-input"
import { Textarea } from "@ui-sdk/react/textarea"
import { del, errorMessage, isDemo, patch, post, put } from "../api/client"
import type {
  Account,
  ApiProvider,
  Dialect,
  Provider,
  ProviderBody,
  SigninComplete,
  SigninProviderStatus,
  SigninProviders,
  SigninStart,
  SigninStartBody,
  UsageResponse,
  UsageTotals,
} from "../api/types"
import { Icon } from "../components/Icon"
import { Bar, BlockError, Button, Confirm, CopyButton, Empty, Loading, Pick, ReloadNotice, Seg, Stamp, SwitchRow, notifyOk, run } from "../components/ui"
import {
  PROVIDERS,
  ago,
  bucketLabel,
  compareBuckets,
  clamp,
  compact,
  dialectName,
  httpOauthAllowed,
  pct,
  plural,
  providerName,
  ratioPct,
  scopeName,
  skipReason,
  statusLabel,
  until,
  usd,
  when,
} from "../lib/format"
import { invalidate, useNow, useResource } from "../lib/resource"
import { navigate, useQuery } from "../lib/router"
import { pooledBuckets } from "./Overview"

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

function tokensOf(u: UsageTotals): number {
  return u.input_tokens + u.output_tokens + u.reasoning_tokens + u.cache_read_tokens + u.cache_write_tokens
}

function bucketNote(eligible: boolean | undefined, reason: string | null | undefined, resetsAt: string | null, now: number): string {
  if (eligible === false) return !reason || reason === "VALIDATION_REQUIRED" ? "Verify" : reason
  return `resets in ${until(resetsAt, now)}`
}

function usageLine(usage: UsageTotals | undefined, usageFailed: boolean): string {
  if (usage && usage.requests > 0)
    return [
      plural(usage.requests, "request"),
      `${compact(tokensOf(usage))} tokens`,
      usage.cache_read_tokens > 0 ? `${ratioPct(usage.cache_hit_rate)} cached` : null,
    ]
      .filter(Boolean)
      .join(" · ")
  return usageFailed ? "Usage unavailable" : "No requests"
}

function AccountUsage({ a, usage, usageFailed, now }: { a: Account; usage: UsageTotals | undefined; usageFailed: boolean; now: number }) {
  const buckets = [...a.buckets].sort((x, y) => compareBuckets(x.key, y.key))
  return (
    <div className="use">
      <div className="use-q">
        {buckets.length === 0 ? (
          <div className="lrow">
            <span className="n mu">No live quota</span>
          </div>
        ) : (
          buckets.map((b) => {
            const left = clamp(100 - b.used_pct)
            return (
              <div className="lrow" key={b.key}>
                <span className="n">
                  {bucketLabel(b.key, a.provider)}
                  <span>{bucketNote(b.eligible, b.ineligible_reason, b.resets_at, now)}</span>
                </span>
                <span className="v">{pct(left)} left</span>
                <Bar value={left} low={left < 20} />
              </div>
            )
          })
        )}
      </div>
      <dl className="use-kv">
        <div>
          <dt>24h</dt>
          <dd className="num">{usageLine(usage, usageFailed)}</dd>
        </div>
        {a.grants.length > 0 ? (
          <div>
            <dt>Resets</dt>
            <dd>
              {a.grants.map((g) => (
                <span className="ln" key={g.id}>
                  {g.label || "Reset"}
                  {g.scope.type === "scoped" ? ` · ${scopeName(g.scope.value)}` : ""}
                  {g.resets_left > 1 ? ` ×${g.resets_left}` : ""}
                  {g.expires_at ? ` · expires ${when(g.expires_at, now)}` : ""}
                  {g.usable_now ? "" : " · not ready"}
                </span>
              ))}
            </dd>
          </div>
        ) : null}
        {a.lock ? (
          <div>
            <dt>{a.lock.kind === "hard" ? "Out of quota" : "Cooling down"}</dt>
            <dd>
              <span className="num">{until(a.lock.until, now)}</span>
              {a.lock.reason ? <span className="ln mu">{a.lock.reason}</span> : null}
            </dd>
          </div>
        ) : null}
        {a.last_error ? (
          <div>
            <dt>Last error</dt>
            <dd className="err-txt">{a.last_error}</dd>
          </div>
        ) : null}
      </dl>
    </div>
  )
}

function AccountRow({
  a,
  now,
  usage,
  usageFailed,
  onSignin,
  onRename,
}: {
  a: Account
  now: number
  usage: UsageTotals | undefined
  usageFailed: boolean
  onSignin: (a: Account) => void
  onRename: (a: Account) => void
}) {
  const name = a.label || a.id
  const status = statusLabel(a)
  const critical = a.enabled && (a.needs_signin || a.validation_required)
  const toggle = (body: Record<string, boolean>, ok: string) =>
    run(async () => {
      await patch(`/api/accounts/${encodeURIComponent(a.id)}`, body)
      invalidate()
    }, ok)
  return (
    <Collapsible className="acct-item">
      <div className="row acct">
        <div className="t">
          <CollapsibleTrigger className="disc">
            <Icon name="down" size="sm" />
            <span className="disc-t">
              <span className="nm">
                <b>{name}</b>
                {a.plan_tier ? <span className="tag tag-mu">{a.plan_tier}</span> : null}
              </span>
              {a.last_checked_at ? <span className="sub">Checked {ago(a.last_checked_at, now)}</span> : null}
            </span>
          </CollapsibleTrigger>
        </div>
        <div className="c2">
          <span className={critical ? "tag tag-crit" : status === "Active" ? "tag tag-mu" : "tag tag-line"}>{status}</span>
        </div>
        <div className="c3 mode">
          {httpOauthAllowed(a.provider) && a.http_oauth_supported ? (
            <SwitchRow
              label={`HTTP OAuth for ${name}`}
              checked={a.http_oauth_enabled}
              agentConfirm={`Switches ${name} between HTTP OAuth and ACP`}
              onChange={(v) => toggle({ http_oauth_enabled: v }, v ? "HTTP OAuth on" : "Back to ACP")}
            >
              <span>{a.http_oauth_enabled ? "HTTP OAuth" : "ACP"}</span>
            </SwitchRow>
          ) : (
            <span className="tag tag-mu">ACP only</span>
          )}
        </div>
        <div className="acts">
          {a.needs_signin ? (
            <Button className="btn btn-sm btn-inv" onClick={() => onSignin(a)}>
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
          <Button className="btn btn-sm" aria-label={`Rename ${name}`} onClick={() => onRename(a)}>
            Rename
          </Button>
          <SwitchRow label={`Enable ${name}`} checked={a.enabled} onChange={(v) => toggle({ enabled: v }, v ? `${name} enabled` : `${name} disabled`)}>
            {a.enabled ? "On" : "Off"}
          </SwitchRow>
          <Confirm
            trigger="Remove"
            triggerClass="btn btn-sm btn-ghost"
            triggerLabel={`Remove ${name}`}
            title={`Remove ${name}?`}
            description="Its tokens are wiped from the vault and it leaves every route."
            confirmLabel="Remove"
            onConfirm={async () => {
              await del(`/api/accounts/${encodeURIComponent(a.id)}`)
              invalidate()
              notifyOk(`${name} removed`)
            }}
          />
        </div>
      </div>
      <CollapsiblePanel>
        <AccountUsage a={a} usage={usage} usageFailed={usageFailed} now={now} />
      </CollapsiblePanel>
    </Collapsible>
  )
}

function ProviderAccounts({
  provider,
  accounts,
  usage,
  usageFailed,
  now,
  onSignin,
  onRename,
}: {
  provider: Provider
  accounts: Account[]
  usage: UsageResponse | undefined
  usageFailed: boolean
  now: number
  onSignin: (a: Account) => void
  onRename: (a: Account) => void
}) {
  const pooled = pooledBuckets(accounts)
  const alert = criticalBadge(accounts)
  // Every group starts collapsed; an alert stays visible on the header.
  return (
    <Collapsible className="pgroup">
      <h3 className="pgroup-h">
        <CollapsibleTrigger className="disc">
          <Icon name="down" size="sm" />
          <span className="nm">{providerName[provider] ?? provider}</span>
          <span className="mu num">{groupSummary(accounts)}</span>
          {alert ? <span className="tag tag-crit">{alert}</span> : null}
          {pooled.length > 0 ? (
            <span className="figs num">
              {pooled.map((b) => (
                <span key={b.key}>
                  {bucketLabel(b.key, provider)} <b>{pct(b.remaining)}</b>
                </span>
              ))}
            </span>
          ) : null}
        </CollapsibleTrigger>
      </h3>
      <CollapsiblePanel className="rows">
        {accounts.map((a) => (
          <AccountRow
            key={a.id}
            a={a}
            now={now}
            usage={usage?.by_target[`acct:${a.id}`]}
            usageFailed={usageFailed}
            onSignin={onSignin}
            onRename={onRename}
          />
        ))}
      </CollapsiblePanel>
    </Collapsible>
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

function ProviderDialog({ editing, open, onClose }: { editing: ApiProvider | null; open: boolean; onClose: () => void }) {
  const [id, setId] = useState("")
  const [name, setName] = useState("")
  const [dialect, setDialect] = useState<Dialect>("openai_chat")
  const [baseUrl, setBaseUrl] = useState("")
  const [key, setKey] = useState("")
  const [aliases, setAliases] = useState("")
  const [daily, setDaily] = useState<number | null>(null)
  const [monthly, setMonthly] = useState<number | null>(null)
  const [error, setError] = useState<string | null>(null)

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
    setError(null)
  }, [open, editing])

  const finalId = editing ? editing.id : id.trim() || providerSlug(name)
  const idError = !editing && finalId && !PROVIDER_ID.test(finalId) ? "Lowercase letters, digits, - and _; up to 64, starting with a letter or digit" : null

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
                  className="mono"
                  value={id}
                  onValueChange={(v) => setId(v.slice(0, 64))}
                  maxLength={64}
                  pattern="[a-z0-9][a-z0-9_\-]{0,63}"
                  placeholder={`${providerSlug(name) || "anthropic-api"}…`}
                  autoComplete="off"
                  spellCheck={false}
                />
                {idError ? <FieldDescription>{idError}</FieldDescription> : null}
              </Field>
            )}
          </div>
          <div className="form-row">
            <Pick label="Dialect" showLabel value={dialect} items={DIALECTS.map((d) => ({ value: d, label: dialectName[d] }))} onChange={(v) => setDialect(v as Dialect)} />
            <Field>
              <FieldLabel>Base URL</FieldLabel>
              <Input className="mono" type="url" value={baseUrl} onValueChange={(v) => setBaseUrl(v)} placeholder="https://api.openai.com/v1…" autoComplete="off" spellCheck={false} />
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
            <Field>
              <FieldLabel>Daily cap, USD</FieldLabel>
              <NumberInput value={daily} onValueChange={(v) => setDaily(v)} min={0} step={0.01}>
                <NumberInputGroup>
                  <NumberInputControl placeholder="No cap" />
                </NumberInputGroup>
              </NumberInput>
            </Field>
            <Field>
              <FieldLabel>Monthly cap, USD</FieldLabel>
              <NumberInput value={monthly} onValueChange={(v) => setMonthly(v)} min={0} step={0.01}>
                <NumberInputGroup>
                  <NumberInputControl placeholder="No cap" />
                </NumberInputGroup>
              </NumberInput>
            </Field>
          </div>
          {error ? (
            <p className="inline-err" role="alert">
              {error}
            </p>
          ) : null}
          <div className="dlg-actions">
            <Button
              type="submit"
              className="btn btn-inv"
              disabled={!finalId || !!idError || !baseUrl.trim() || (!editing && !key.trim())}
              onClick={async () => {
                setError(null)
                // An emptied cap is sent as null so the router clears it.
                const body: ProviderBody = {
                  id: finalId,
                  name: name.trim() || finalId,
                  dialect,
                  base_url: baseUrl.trim(),
                  api_keys: key.trim() ? [key.trim()] : [],
                  model_aliases: parseAliases(aliases),
                  daily_cap_usd: daily ?? null,
                  monthly_cap_usd: monthly ?? null,
                }
                try {
                  if (editing) await put(`/api/providers/${encodeURIComponent(editing.id)}`, body)
                  else await post("/api/providers", body)
                  setKey("")
                  invalidate()
                  notifyOk(editing ? "API saved" : "API added")
                  onClose()
                } catch (e) {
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

export function breakerLabel(p: ApiProvider): { text: string; crit: boolean; title?: string; models?: string[] } {
  const h = p.health
  if (!p.enabled) return { text: "Disabled", crit: false }
  if (!h) return { text: "—", crit: false }
  if (h.skip_reason && h.skip_reason !== "BREAKER_OPEN") return { text: skipReason(h.skip_reason), crit: true }
  const models = h.model_breakers ?? []
  if (models.length > 0) {
    const open = models.filter((b) => b.breaker === "open").map((b) => b.model)
    if (open.length > 0) return { text: `${modelsWord(open.length)} open`, crit: true, title: open.join(", "), models: open }
    const probing = models.filter((b) => b.breaker === "half_open").map((b) => b.model)
    if (probing.length > 0) return { text: `${modelsWord(probing.length)} probing`, crit: false, title: probing.join(", "), models: probing }
    return { text: "Healthy", crit: false }
  }
  if (h.breaker === "open") return { text: "Breaker open", crit: true }
  if (h.breaker === "half_open") return { text: "Probing", crit: false }
  return { text: "Healthy", crit: false }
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

export function ProviderRow({ p, onEdit }: { p: ApiProvider; onEdit: (p: ApiProvider) => void }) {
  const b = breakerLabel(p)
  const h = p.health
  return (
    <div className="row prov">
      <div className="t">
        <b>{p.name || p.id}</b>
        <span className="sub">
          {dialectName[p.dialect]} · <span className="mono" translate="no">{p.base_url}</span>
        </span>
      </div>
      <div className="c2 fig">
        {usd(h?.spend_today_usd ?? 0)}
        <span>{p.daily_cap_usd != null ? `of ${usd(p.daily_cap_usd, 0)} today` : "today, no cap"}</span>
      </div>
      <div className="c3">
        <span className={b.crit ? "tag tag-crit" : "tag tag-mu"} title={b.title}>
          {b.text}
        </span>
        {b.models && b.models.length > 0 ? <DegradedModels models={b.models} providerName={p.name || p.id} /> : null}
        {h?.credit_warning ? (
          <span className="tag tag-crit" title={h.credit_warning.message}>
            {h.credit_warning.kind === "exhausted" ? "Out of credit" : "Low credit"}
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
      </div>
    </div>
  )
}

// ------------------------------------------------------------------ view

export function Accounts() {
  const now = useNow()
  const q = useQuery()
  const accounts = useResource<{ accounts: Account[] }>("/api/accounts")
  const providers = useResource<{ providers: ApiProvider[] }>("/api/providers")
  const signinProviders = useResource<SigninProviders>("/api/accounts/signin/providers")
  const usage = useResource<UsageResponse>("/api/usage?hours=24")
  const [signin, setSignin] = useState<SigninSeed | null>(null)
  const [renaming, setRenaming] = useState<Account | null>(null)
  const [provDialog, setProvDialog] = useState<{ open: boolean; editing: ApiProvider | null }>({ open: false, editing: null })
  const list = accounts.data?.accounts ?? []

  const signinParam = q.get("signin")
  const addParam = q.get("add")
  useEffect(() => {
    if (signinParam && accounts.data) {
      const a = accounts.data.accounts.find((x) => x.id === signinParam)
      if (a) setSignin({ provider: a.provider, label: a.label, accountId: a.id })
      navigate("/accounts", { replace: true })
    } else if (addParam) {
      setSignin({ provider: "claude_code", label: "" })
      navigate("/accounts", { replace: true })
    }
  }, [signinParam, addParam, accounts.data])

  // Readiness can change with a config reload: refresh it whenever the dialog opens.
  const signinOpen = signin !== null
  const reloadSigninProviders = signinProviders.reload
  useEffect(() => {
    if (signinOpen) reloadSigninProviders()
  }, [signinOpen, reloadSigninProviders])

  const groups = providerGroups(list)
  const usageFailed = !!usage.error && !usage.data

  return (
    <>
      <div className="tbar">
        <h1>Accounts</h1>
        {isDemo ? <span className="demo-flag">Demo</span> : null}
        <Stamp at={accounts.updatedAt} />
      </div>

      <ReloadNotice resources={[accounts, providers, usage]} />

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
          <div className="pgroups">
            {groups.map((p) => (
              <ProviderAccounts
                key={p}
                provider={p}
                accounts={list.filter((a) => a.provider === p)}
                usage={usage.data}
                usageFailed={usageFailed}
                now={now}
                onSignin={(x) => setSignin({ provider: x.provider, label: x.label, accountId: x.id })}
                onRename={setRenaming}
              />
            ))}
          </div>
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

      <SigninDialog seed={signin} readiness={signinProviders.data?.providers ?? []} onClose={() => setSignin(null)} />
      <RenameDialog account={renaming} onClose={() => setRenaming(null)} />
      <ProviderDialog open={provDialog.open} editing={provDialog.editing} onClose={() => setProvDialog({ open: false, editing: null })} />
    </>
  )
}
