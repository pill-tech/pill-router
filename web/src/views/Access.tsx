import { useState } from "react"
import { Dialog, DialogBackdrop, DialogClose, DialogContent, DialogTitle, DialogTrigger } from "@ui-sdk/react/dialog"
import { Field, FieldDescription, FieldLabel } from "@ui-sdk/react/field"
import { Input } from "@ui-sdk/react/input"
import { PasswordInput, PasswordInputControl, PasswordInputToggle } from "@ui-sdk/react/password-input"
import { del, errorMessage, isDemo, post, put, requireSignIn } from "../api/client"
import type { ApiKeyRecord, AuthSettings, AuthSettingsBody, McpTokenRecord } from "../api/types"
import { Icon } from "../components/Icon"
import { BlockError, Button, Confirm, CopyButton, Empty, Loading, ReloadNotice, SecretOnce, Seg, Skel, SwitchRow, notifyOk, run } from "../components/ui"
import { ago, dayMonth, usd } from "../lib/format"
import { invalidate, useNow, useResource } from "../lib/resource"

type Expiry = "never" | "30" | "90"
const EXPIRY_ITEMS: Array<{ value: Expiry; label: string }> = [
  { value: "never", label: "Never" },
  { value: "30", label: "30 days" },
  { value: "90", label: "90 days" },
]
const expiresAt = (e: Expiry) => (e === "never" ? null : new Date(Date.now() + Number(e) * 86_400_000).toISOString())

export const PASSWORD_CHANGED = "Password updated. Sign in again."
export const SIGNIN_ENABLED = "Sign-in is on. Sign in to continue."

function saveSettings(body: AuthSettingsBody, ok?: string) {
  return run(async () => {
    await put<AuthSettings>("/api/auth/settings", body)
    // Turning sign-in on leaves this browser without a session; go straight to the sign-in screen.
    if (body.portal === "password") requireSignIn(SIGNIN_ENABLED)
    else invalidate()
    return true
  }, body.portal === "password" ? undefined : ok)
}

/** Current UTC month as the router writes it, `YYYY-MM`. */
export function utcMonth(now: number): string {
  const d = new Date(now)
  return `${d.getUTCFullYear()}-${String(d.getUTCMonth() + 1).padStart(2, "0")}`
}

/** A key's spend counts only for the month it was recorded in; a new month starts at zero. */
export function spentThisMonth(k: Pick<ApiKeyRecord, "spent_month" | "spent_usd">, now: number): number {
  return k.spent_month === utcMonth(now) ? k.spent_usd : 0
}

/** What open or protected means for MCP, given the portal's own gate. */
export function mcpState(s: AuthSettings): string {
  if (s.mcp !== "none") return "Protected"
  if (s.portal === "password") return s.mcp_open_admin ? "Open (admin)" : "Open (read-only)"
  return "Open"
}

function CreateDialog({
  kind,
  onCreated,
}: {
  kind: "key" | "token"
  onCreated: (secret: string) => void
}) {
  const [open, setOpen] = useState(false)
  const [name, setName] = useState("")
  const [expiry, setExpiry] = useState<Expiry>("never")
  const [scope, setScope] = useState<"read_only" | "admin">("read_only")
  const [error, setError] = useState<string | null>(null)
  const noun = kind === "key" ? "API key" : "MCP token"
  return (
    <Dialog
      open={open}
      onOpenChange={(o) => {
        setOpen(o)
        if (o) {
          setName("")
          setExpiry("never")
          setScope("read_only")
          setError(null)
        }
      }}
    >
      <DialogTrigger className="btn">
        <Icon name="plus" size="sm" />
        New {kind === "key" ? "key" : "token"}
      </DialogTrigger>
      <DialogBackdrop />
      <DialogContent>
        <div className="dlg-head">
          <div>
            <DialogTitle>New {noun}</DialogTitle>
          </div>
        </div>
        <form className="form" onSubmit={(e) => e.preventDefault()}>
          <Field>
            <FieldLabel>Name</FieldLabel>
            <Input value={name} onValueChange={(v) => setName(v)} placeholder={kind === "key" ? "Laptop…" : "Ops agent…"} autoComplete="off" />
          </Field>
          {kind === "token" ? (
            <div className="form" style={{ gap: 6 }}>
              <span className="lbl">Scope</span>
              <Seg
                label="Scope"
                value={scope}
                onChange={setScope}
                items={[
                  { value: "read_only", label: "Read only" },
                  { value: "admin", label: "Admin" },
                ]}
              />
            </div>
          ) : null}
          <div className="form" style={{ gap: 6 }}>
            <span className="lbl">Expires</span>
            <Seg label="Expires" value={expiry} onChange={setExpiry} items={EXPIRY_ITEMS} />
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
              disabled={!name.trim()}
              onClick={async () => {
                setError(null)
                try {
                  const r =
                    kind === "key"
                      ? await post<{ secret_once: string }>("/api/auth/keys", { name: name.trim(), expires_at: expiresAt(expiry) })
                      : await post<{ secret_once: string }>("/api/auth/mcp-tokens", { name: name.trim(), scope, expires_at: expiresAt(expiry) })
                  setOpen(false)
                  invalidate()
                  onCreated(r.secret_once)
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

function PasswordDialog({ set, portalOn }: { set: boolean; portalOn: boolean }) {
  const [open, setOpen] = useState(false)
  const [pw, setPw] = useState("")
  const [error, setError] = useState<string | null>(null)
  return (
    <Dialog
      open={open}
      onOpenChange={(o) => {
        setOpen(o)
        if (o) {
          setPw("")
          setError(null)
        }
      }}
    >
      <DialogTrigger className="btn btn-sm btn-line">{set ? "Change password" : "Set password"}</DialogTrigger>
      <DialogBackdrop />
      <DialogContent>
        <div className="dlg-head">
          <div>
            <DialogTitle>{set ? "Change password" : "Set password"}</DialogTitle>
          </div>
        </div>
        <form className="form" onSubmit={(e) => e.preventDefault()}>
          <Field invalid={!!error}>
            <FieldLabel>{set ? "New password" : "Password"}</FieldLabel>
            <PasswordInput value={pw} onValueChange={(v) => setPw(v)} autoComplete="new-password">
              <PasswordInputControl />
              <PasswordInputToggle aria-label="Show password">Show</PasswordInputToggle>
            </PasswordInput>
            <FieldDescription>At least 8 characters</FieldDescription>
          </Field>
          {error ? (
            <p className="inline-err" role="alert">
              {error}
            </p>
          ) : null}
          <div className="dlg-actions">
            <Button
              type="submit"
              className="btn btn-inv"
              disabled={pw.length < 8}
              onClick={async () => {
                setError(null)
                try {
                  await put("/api/auth/settings", { password: pw })
                  setOpen(false)
                  // A new password ends every session, this one included.
                  if (portalOn) requireSignIn(PASSWORD_CHANGED)
                  else {
                    invalidate()
                    notifyOk(set ? "Password changed" : "Password set")
                  }
                } catch (e) {
                  setError(errorMessage(e))
                }
              }}
            >
              Save
            </Button>
            <DialogClose className="btn btn-ghost">Cancel</DialogClose>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  )
}

function Gate({
  title,
  paths,
  protectedNow,
  state,
  children,
}: {
  title: string
  paths: string[]
  protectedNow: boolean
  state?: string
  children: React.ReactNode
}) {
  return (
    <section className="gate" aria-label={title}>
      <div>
        <h3>{title}</h3>
        <span className="path">{paths.join("  ")}</span>
      </div>
      <span className="state">{state ?? (protectedNow ? "Protected" : "Open")}</span>
      <div className="foot">{children}</div>
    </section>
  )
}

export function Access() {
  const now = useNow()
  const settings = useResource<AuthSettings>("/api/auth/settings")
  const keys = useResource<{ keys: ApiKeyRecord[] }>("/api/auth/keys")
  const tokens = useResource<{ tokens: McpTokenRecord[] }>("/api/auth/mcp-tokens")
  const [secret, setSecret] = useState<{ value: string; title: string } | null>(null)
  const s = settings.data
  const origin = typeof window === "undefined" ? "http://127.0.0.1:8317" : window.location.origin
  const protectedCount = s ? [s.api !== "none", s.portal !== "none", s.mcp !== "none"].filter(Boolean).length : 0
  const tokenCount = tokens.data?.tokens.length
  const keysAccepted = !!s?.mcp_accept_api_keys && (keys.data?.keys.length ?? 0) > 0
  const mcpTokenNote =
    s?.mcp === "bearer_tokens" && tokenCount !== undefined
      ? tokenCount === 0 && !keysAccepted
        ? "No tokens yet; every agent is refused"
        : `${tokenCount} token${tokenCount === 1 ? "" : "s"}`
      : "\u00a0"

  const httpSnippet = JSON.stringify(
    {
      mcpServers: {
        "pill-router": {
          type: "http",
          url: `${origin}/mcp`,
          ...(s?.mcp === "bearer_tokens" ? { headers: { Authorization: "Bearer <MCP token>" } } : {}),
        },
      },
    },
    null,
    2
  )
  const stdioSnippet = JSON.stringify(
    {
      mcpServers: {
        "pill-router": {
          command: "pill-router",
          args: ["mcp-stdio", "--url", origin],
          ...(s?.mcp === "bearer_tokens" ? { env: { PILL_ROUTER_MCP_TOKEN: "<MCP token>" } } : {}),
        },
      },
    },
    null,
    2
  )

  return (
    <>
      <div className="tbar">
        <h1>Access</h1>
        {isDemo ? <span className="demo-flag">Demo</span> : null}
      </div>

      <ReloadNotice resources={[settings, keys, tokens]} />

      {settings.error && !s ? (
        <BlockError error={settings.error} what="access settings" onRetry={settings.reload} />
      ) : !s ? (
        <div className="answer" role="status" aria-label="Loading access settings">
          <Skel w="min(360px, 70%)" h={40} />
        </div>
      ) : (
        <>
          <div className="answer">
            <h2 className="lead">
              <span className="hit">{protectedCount} of 3</span> <span className="rest">surfaces protected</span>
            </h2>
          </div>

          <div className="gates">
            <Gate title="Data plane" paths={["/v1/*", "/acp"]} protectedNow={s.api !== "none"}>
              <SwitchRow
                label="Require API keys"
                agentConfirm="Changes whether the data plane needs API keys"
                checked={s.api === "api_keys"}
                onChange={(v) => saveSettings({ api: v ? "api_keys" : "none" }, v ? "API keys required" : "Data plane open")}
              />
              <span className="mu">
                {keys.data ? (keys.data.keys.length === 0 && s.api === "api_keys" ? "No keys yet; every client is refused" : `${keys.data.keys.length} key${keys.data.keys.length === 1 ? "" : "s"}`) : "\u00a0"}
              </span>
            </Gate>
            <Gate title="Web portal" paths={["/api/*"]} protectedNow={s.portal !== "none"}>
              <SwitchRow
                label="Require password"
                agentConfirm="Changes whether the web portal needs a password"
                checked={s.portal === "password"}
                disabled={!s.portal_password_set && s.portal === "none"}
                onChange={(v) => saveSettings({ portal: v ? "password" : "none" }, v ? "Password required" : "Portal open")}
              />
              <PasswordDialog set={s.portal_password_set} portalOn={s.portal === "password"} />
              {s.portal === "password" ? (
                <Confirm
                  trigger="Sign out everywhere"
                  triggerClass="btn btn-sm btn-ghost"
                  title="Sign out everywhere?"
                  description="Every browser, this one included, has to sign in again."
                  confirmLabel="End all sessions"
                  agentNote="Ends every portal session"
                  onConfirm={async () => {
                    await post("/api/auth/logout-all")
                    requireSignIn("Signed out everywhere.")
                  }}
                />
              ) : null}
            </Gate>
            <Gate title="MCP" paths={["/mcp"]} protectedNow={s.mcp !== "none"} state={mcpState(s)}>
              <SwitchRow
                label="Require tokens"
                agentConfirm="Changes whether MCP needs tokens"
                checked={s.mcp === "bearer_tokens"}
                onChange={(v) => saveSettings({ mcp: v ? "bearer_tokens" : "none" }, v ? "MCP tokens required" : "MCP open")}
              />
              {s.mcp === "none" && s.portal === "password" ? (
                <SwitchRow
                  label="Admin tools when open"
                  agentConfirm="Changes whether open MCP has admin tools"
                  checked={s.mcp_open_admin}
                  onChange={(v) => saveSettings({ mcp_open_admin: v }, v ? "Open MCP has admin tools" : "Open MCP is read-only")}
                />
              ) : (
                <SwitchRow
                  label="Accept API keys"
                  checked={s.mcp_accept_api_keys}
                  disabled={s.mcp === "none"}
                  onChange={(v) => saveSettings({ mcp_accept_api_keys: v })}
                />
              )}
              <span className="mu">{mcpTokenNote}</span>
            </Gate>
          </div>
        </>
      )}

      <section className="sec" aria-labelledby="keys-h">
        <div className="sec-h">
          <h2 id="keys-h">API keys</h2>
          <CreateDialog kind="key" onCreated={(v) => setSecret({ value: v, title: "API key created" })} />
        </div>
        {keys.error && !keys.data ? (
          <BlockError error={keys.error} what="API keys" onRetry={keys.reload} />
        ) : !keys.data ? (
          <Loading label="Loading API keys" />
        ) : keys.data.keys.length === 0 ? (
          <Empty>No API keys.</Empty>
        ) : (
          <div className="rows">
            {keys.data.keys.map((k) => (
              <div className="row key-row" key={k.id}>
                <span className="t">
                  <b>{k.name}</b>
                  <span className="sub">
                    <span className="mono">{k.key_hint}</span> · created {ago(k.created_at, now)}
                  </span>
                </span>
                <span className="opt mu">{k.allowed_models.length ? `${k.allowed_models.length} model${k.allowed_models.length > 1 ? "s" : ""}` : "All models"}</span>
                <span className="opt mu num">{k.monthly_cap_usd != null ? `${usd(spentThisMonth(k, now))} of ${usd(k.monthly_cap_usd, 0)}` : k.expires_at ? `Expires ${dayMonth(k.expires_at)}` : "No expiry"}</span>
                <span className="acts">
                  <Confirm
                    trigger="Revoke"
                    triggerClass="btn btn-sm btn-ghost"
                    title={`Revoke ${k.name}?`}
                    description="Clients using it are refused at once."
                    confirmLabel="Revoke"
                    onConfirm={async () => {
                      await del(`/api/auth/keys/${encodeURIComponent(k.id)}`)
                      invalidate()
                      notifyOk(`${k.name} revoked`)
                    }}
                  />
                </span>
              </div>
            ))}
          </div>
        )}
      </section>

      <section className="sec" aria-labelledby="tokens-h">
        <div className="sec-h">
          <h2 id="tokens-h">MCP tokens</h2>
          <CreateDialog kind="token" onCreated={(v) => setSecret({ value: v, title: "MCP token created" })} />
        </div>
        {tokens.error && !tokens.data ? (
          <BlockError error={tokens.error} what="MCP tokens" onRetry={tokens.reload} />
        ) : !tokens.data ? (
          <Loading label="Loading MCP tokens" />
        ) : tokens.data.tokens.length === 0 ? (
          <Empty>No MCP tokens.</Empty>
        ) : (
          <div className="rows">
            {tokens.data.tokens.map((t) => (
              <div className="row key-row" key={t.id}>
                <span className="t">
                  <b>{t.name}</b>
                  <span className="sub">
                    <span className="mono">{t.token_hint}</span> · created {ago(t.created_at, now)}
                  </span>
                </span>
                <span className="opt">
                  <span className={t.scope === "admin" ? "tag tag-line" : "tag tag-mu"}>{t.scope === "admin" ? "Admin" : "Read only"}</span>
                </span>
                <span className="opt mu">{t.expires_at ? `Expires ${dayMonth(t.expires_at)}` : "No expiry"}</span>
                <span className="acts">
                  <Confirm
                    trigger="Revoke"
                    triggerClass="btn btn-sm btn-ghost"
                    title={`Revoke ${t.name}?`}
                    description="Agents using it lose access at once."
                    confirmLabel="Revoke"
                    onConfirm={async () => {
                      await del(`/api/auth/mcp-tokens/${encodeURIComponent(t.id)}`)
                      invalidate()
                      notifyOk(`${t.name} revoked`)
                    }}
                  />
                </span>
              </div>
            ))}
          </div>
        )}
      </section>

      <section className="sec" aria-labelledby="cfg-h">
        <div className="sec-h">
          <h2 id="cfg-h">MCP client config</h2>
        </div>
        <div className="form" style={{ gap: 20 }}>
          <div className="form" style={{ gap: 8 }}>
            <span className="lbl">Streamable HTTP</span>
            <div className="snippet-wrap">
              <pre className="snippet" translate="no">{httpSnippet}</pre>
              <CopyButton text={httpSnippet} what="HTTP config" />
            </div>
          </div>
          <div className="form" style={{ gap: 8 }}>
            <span className="lbl">Local stdio</span>
            <div className="snippet-wrap">
              <pre className="snippet" translate="no">{stdioSnippet}</pre>
              <CopyButton text={stdioSnippet} what="stdio config" />
            </div>
          </div>
        </div>
      </section>

      <SecretOnce secret={secret?.value ?? null} title={secret?.title ?? ""} onClose={() => setSecret(null)} />
    </>
  )
}
