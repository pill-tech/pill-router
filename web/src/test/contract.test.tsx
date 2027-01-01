import { cleanup, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { Account, ApiKeyRecord, AuthSettings, Redemption, SigninProviders } from "../api/types"
import { Access, mcpState, spentThisMonth, utcMonth } from "../views/Access"
import { Accounts, PROVIDER_ID, configKey, providerSlug, signinBody } from "../views/Accounts"
import { Resets, policyScope } from "../views/Resets"
import { deleteRoute } from "../views/Routes"
import { openGroups, openWallGroups, reply, showList, stubFetchWithDemo, undoAtEnd, type Call } from "./fetch-demo"

const toastMock = vi.hoisted(() => {
  const fn = Object.assign(vi.fn(), { error: vi.fn(), warning: vi.fn(), info: vi.fn(), success: vi.fn() })
  return fn
})
vi.mock("@ui-sdk/react/toast", async (orig) => ({ ...(await orig<object>()), toast: toastMock }))

let calls: Call[]
beforeEach(() => {
  window.history.replaceState(null, "", "/")
  vi.clearAllMocks()
})
afterEach(() => vi.unstubAllGlobals())

// Shaped like the router's `RedemptionRecord` from `POST /api/resets/{id}/spend`.
const redemption = (status: Redemption["status"], detail: string): { redemption: Redemption } => ({
  redemption: {
    request_id: "rdm-0b9f2c41",
    grant_id: "g-cc1-weekly",
    account_id: "cc-max-1",
    status,
    detail,
    attempts: 1,
    trigger: "manual",
    created_at: "2026-12-04T09:12:00Z",
    updated_at: "2026-12-04T09:12:01Z",
  },
})

function planRow(title: string): HTMLElement {
  return screen.getByText(title).closest(".row") as HTMLElement
}

async function spendFirstGrant() {
  const user = userEvent.setup()
  render(<Resets />)
  await openGroups()
  await screen.findByText("Weekly reset · Claude Max #1")
  await user.click(within(planRow("Weekly reset · Claude Max #1")).getByRole("button", { name: /^Use reset/ }))
  const dlg = await screen.findByRole("alertdialog")
  await user.click(within(dlg).getByRole("button", { name: "Use reset" }))
}

describe("Use reset", () => {
  test("redeemed is the only success", async () => {
    calls = stubFetchWithDemo({ "POST /api/resets/g-cc1-weekly/spend": redemption("redeemed", "reset") })
    await spendFirstGrant()
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Reset spent", { description: "Limit cleared" }))
    expect(toastMock.error).not.toHaveBeenCalled()
  })

  test("rejected says why in plain words, as an error", async () => {
    calls = stubFetchWithDemo({ "POST /api/resets/g-cc1-weekly/spend": redemption("rejected", "nothing_to_reset") })
    await spendFirstGrant()
    await waitFor(() => expect(toastMock.error).toHaveBeenCalledWith("Reset not spent", { description: "Limit not reached" }))
    expect(toastMock).not.toHaveBeenCalledWith("Reset spent", expect.anything())
  })

  test("a reset that was never sent says so, without the router's own note", async () => {
    const unsent = redemption("rejected", "not sent: no token").redemption
    calls = stubFetchWithDemo({ "POST /api/resets/g-cc1-weekly/spend": { redemption: { ...unsent, not_sent: true, earlier_try_at: null } } })
    await spendFirstGrant()
    await waitFor(() => expect(toastMock.warning).toHaveBeenCalledWith("Reset not sent", { description: "Nothing was used" }))
    // Nothing was lost, so it is no error.
    expect(toastMock.error).not.toHaveBeenCalled()
  })

  test("a reset not sent for want of a sign-in says so", async () => {
    const unsent = redemption("rejected", "not sent: no token").redemption
    calls = stubFetchWithDemo({
      "POST /api/resets/g-cc1-weekly/spend": { redemption: { ...unsent, not_sent: true, earlier_try_at: null, sign_in_needed: true } },
    })
    await spendFirstGrant()
    await waitFor(() =>
      expect(toastMock.warning).toHaveBeenCalledWith("Reset not sent", { description: "Account sign-in needed" }),
    )
    expect(toastMock.error).not.toHaveBeenCalled()
  })

  test("ambiguous asks to retry after the next poll", async () => {
    calls = stubFetchWithDemo({ "POST /api/resets/g-cc1-weekly/spend": redemption("ambiguous", "upstream timed out") })
    await spendFirstGrant()
    await waitFor(() => expect(toastMock.warning).toHaveBeenCalledWith("Checking with provider", { description: "Safe to retry after the next poll" }))
  })

  test("in_flight and a 409 conflict both say a spend is already running", async () => {
    calls = stubFetchWithDemo({ "POST /api/resets/g-cc1-weekly/spend": redemption("in_flight", "") })
    await spendFirstGrant()
    await waitFor(() => expect(toastMock.info).toHaveBeenCalledWith("Spend already in progress", undefined))

    vi.clearAllMocks()
    cleanup()
    vi.unstubAllGlobals()
    calls = stubFetchWithDemo({
      "POST /api/resets/g-cc1-weekly/spend": reply(409, { error: { type: "conflict", message: "redemption already running" } }),
    })
    await spendFirstGrant()
    await waitFor(() => expect(toastMock.info).toHaveBeenCalledWith("Spend already in progress", undefined))
  })

  test("is disabled on hold or when the grant isn't usable now", async () => {
    const list = structuredClone((await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")).accounts)
    list.find((a) => a.id === "codex-pro-1")!.grants[0]!.usable_now = false
    calls = stubFetchWithDemo({ "GET /api/accounts": { accounts: list } })
    render(<Resets />)
    await openGroups()
    await screen.findByText("Fable reset · Claude Max #5")
    expect(screen.getByRole("button", { name: "Use reset: Fable reset on Claude Max #5" })).toBeDisabled()
    expect(screen.getByRole("button", { name: "Use reset: Week restart on OpenAI Pro #1" })).toBeDisabled()
    expect(screen.getByRole("button", { name: "Use reset: Weekly reset on Claude Max #1" })).toBeEnabled()
  })

  test("pending and in-flight history rows are neutral, only rejected is critical", async () => {
    const base = await demoFetch<Record<string, unknown>>("GET", "/api/resets")
    const recent = (["in_flight", "pending", "ambiguous", "rejected"] as const).map((status, i) => ({
      ...redemption(status, `detail ${status}`).redemption,
      request_id: `rdm-${i}`,
    }))
    calls = stubFetchWithDemo({ "GET /api/resets": { ...base, recent_redemptions: recent } })
    render(<Resets />)
    for (const [text, cls] of [
      ["In progress", "tag-line"],
      ["Queued", "tag-line"],
      ["Checking", "tag-line"],
      ["Rejected", "tag-crit"],
    ]) {
      const tag = await screen.findByText(text!)
      expect(tag).toHaveClass(cls!)
      if (cls !== "tag-crit") expect(tag).not.toHaveClass("tag-crit")
    }
  })

  test("history tells an unsent reset from one the provider turned down", async () => {
    const base = await demoFetch<Record<string, unknown>>("GET", "/api/resets")
    const minsAgo = (m: number) => new Date(Date.now() - m * 60_000).toISOString()
    const [started, earlier] = [minsAgo(14), minsAgo(12)]
    const row = (id: string, status: Redemption["status"], detail: string, more: Partial<Redemption>): Redemption => ({
      ...redemption(status, detail).redemption,
      request_id: id,
      ...more,
    })
    const recent = [
      row("rdm-1", "rejected", "nothing_to_reset", { not_sent: false, earlier_try_at: null }),
      row("rdm-2", "rejected", "not sent: no token", { not_sent: true, earlier_try_at: null }),
      row("rdm-3", "ambiguous", `[earlier try ended ${earlier}] not sent: no token`, { not_sent: true, earlier_try_at: earlier, trigger: "auto" }),
      row("rdm-4", "redeemed", "reset", { not_sent: false, earlier_try_at: null }),
      // An older router sends neither field.
      row("rdm-5", "rejected", "no_credit", {}),
      row("rdm-6", "rejected", "HTTP 503: upstream down", {}),
      row("rdm-7", "in_flight", "", {}),
      row("rdm-8", "rejected", "not sent: no token", { not_sent: true, earlier_try_at: null, sign_in_needed: true }),
    ].map((r) => ({ ...r, created_at: started }))
    calls = stubFetchWithDemo({ "GET /api/resets": { ...base, recent_redemptions: recent } })
    render(<Resets />)
    const sec = (await screen.findByRole("heading", { name: "Recent" })).closest("section")!
    await within(sec).findAllByText("Not sent")
    const rows = [...sec.querySelectorAll<HTMLElement>(".row.hist")]
    // One time per row, and only the tag of a spent reset says it was spent.
    expect(rows.map((r) => [r.querySelector(".tag")!.textContent, r.querySelector(".sub")!.textContent])).toEqual([
      ["Rejected", "Limit not reached · By hand · 14m ago"],
      ["Not sent", "Nothing was used · By hand · 14m ago"],
      ["Checking", "No clear answer yet · Auto · 14m ago"],
      ["Spent", "Limit cleared · By hand · 14m ago"],
      ["Rejected", "No banked reset left · By hand · 14m ago"],
      ["Rejected", "Provider error 503 · By hand · 14m ago"],
      ["In progress", "By hand · 14m ago"],
      ["Not sent", "Account sign-in needed · By hand · 14m ago"],
    ])
    expect(rows.map((r) => r.querySelector(".tag")!.classList.contains("tag-crit"))).toEqual([true, false, false, false, true, true, false, false])
    expect(sec.textContent).not.toMatch(/\[|not sent:|_|g-cc1-weekly|upstream down/)
  })
})

describe("Reset policy", () => {
  test("a provider policy posts { provider, mode } and shows as the grant's source", async () => {
    undoAtEnd(() => demoFetch("POST", "/api/resets/policy", { provider: "claude_code", mode: "inherit" }))
    const user = userEvent.setup()
    calls = stubFetchWithDemo()
    render(<Resets />)
    await openGroups()
    const group = await screen.findByRole("radiogroup", { name: "Policy for Claude Code" })
    await user.click(within(group).getByRole("radio", { name: "Suggest" }))
    await waitFor(() =>
      expect(calls.find((c) => c.url === "/api/resets/policy" && c.method === "POST")?.body).toEqual({ provider: "claude_code", mode: "suggest_only" })
    )
    await waitFor(() => expect(within(planRow("Weekly reset · Claude Max #1")).getByText("Suggest · Claude")).toBeInTheDocument())
    await user.click(within(group).getByRole("radio", { name: "Default" }))
    await waitFor(() => expect(calls.some((c) => (c.body as { mode?: string } | undefined)?.mode === "inherit" && (c.body as { provider?: string }).provider === "claude_code")).toBe(true))
  })

  test("a grant can go back to Default (inherit)", async () => {
    const user = userEvent.setup()
    calls = stubFetchWithDemo()
    render(<Resets />)
    await openGroups()
    const group = await screen.findByRole("radiogroup", { name: "Policy for Fable reset on Claude Max #5" })
    expect(within(group).getByRole("radio", { name: "Hold" })).toBeChecked()
    await user.click(within(group).getByRole("radio", { name: "Default" }))
    await waitFor(() =>
      expect(calls.some((c) => c.url === "/api/resets/policy" && JSON.stringify(c.body) === JSON.stringify({ grant_id: "g-cc5-fable", mode: "inherit" }))).toBe(true)
    )
    await waitFor(() => expect(within(planRow("Fable reset · Claude Max #5")).getByText("Auto · default")).toBeInTheDocument())
  })

  test("scope follows the router's resolution order", () => {
    const p = { auto_consume_enabled: true, per_provider: { codex: "hold" as const }, per_grant: { g1: "suggest_only" as const, g2: "hold" as const } }
    expect(policyScope(p, "claude_code", "g1")).toBe("grant")
    expect(policyScope(p, "claude_code", "g3")).toBe("global")
    expect(policyScope(p, "codex", "g3")).toBe("provider")
    expect(policyScope(p, "codex", "g1")).toBe("grant")
    expect(policyScope({ ...p, auto_consume_enabled: false }, "claude_code", "g1")).toBe("global")
    expect(policyScope({ ...p, auto_consume_enabled: false }, "claude_code", "g2")).toBe("grant")
  })
})

describe("Re-sign-in", () => {
  test("an existing account signs in again in place, with account_id", async () => {
    const user = userEvent.setup()
    calls = stubFetchWithDemo()
    render(<Accounts />)
    await showList("Claude Code")
    await screen.findByText("Claude Max #4")
    const before = calls.length
    await user.click(screen.getByRole("button", { name: "Sign in Claude Max #4" }))
    const dlg = await screen.findByRole("dialog")
    await user.click(within(dlg).getByRole("button", { name: "Continue" }))
    await waitFor(() => expect(calls.some((c) => c.url === "/api/accounts/signin/start")).toBe(true))
    expect(calls.slice(before).find((c) => c.url === "/api/accounts/signin/start")!.body).toEqual({
      provider: "claude_code",
      label: "Claude Max #4",
      account_id: "cc-max-4",
    })
    await user.type(await within(dlg).findByLabelText("Address or code you land on"), "https://example.test/cb?code=abc")
    await user.click(within(dlg).getByRole("button", { name: "Finish" }))
    await waitFor(() => expect(screen.queryByRole("button", { name: "Sign in Claude Max #4" })).toBeNull())
    const after = await demoFetch<{ accounts: Array<{ id: string; needs_signin: boolean }> }>("GET", "/api/accounts")
    expect(after.accounts.filter((a) => a.id.startsWith("cc-") || a.id.startsWith("claude-"))).toHaveLength(5)
    expect(after.accounts.find((a) => a.id === "cc-max-4")!.needs_signin).toBe(false)
  })

  test("the overview's sign-in link opens re-sign-in for that account", async () => {
    calls = stubFetchWithDemo()
    window.history.replaceState(null, "", "/accounts?signin=cc-max-4")
    render(<Accounts />)
    const dlg = await screen.findByRole("dialog")
    expect(within(dlg).getByRole("heading")).toHaveTextContent("Sign in to Claude Max #4")
    await userEvent.setup().click(within(dlg).getByRole("button", { name: "Continue" }))
    await waitFor(() =>
      expect(calls.find((c) => c.url === "/api/accounts/signin/start")?.body).toEqual({ provider: "claude_code", label: "Claude Max #4", account_id: "cc-max-4" })
    )
  })

  test("adding a new account leaves account_id out", () => {
    expect(signinBody({ provider: "codex", label: " Pro #3 " })).toEqual({ provider: "codex", label: "Pro #3" })
    expect("account_id" in signinBody({ provider: "codex", label: "x" })).toBe(false)
  })
})

describe("Sign-in readiness", () => {
  test("GET /api/accounts/signin/providers reports readiness without secrets", async () => {
    const r = await demoFetch<SigninProviders>("GET", "/api/accounts/signin/providers")
    expect(r.providers.map((p) => p.provider)).toEqual(["claude_code", "codex", "antigravity", "muse", "grok"])
    const ag = r.providers.find((p) => p.provider === "antigravity")!
    expect(ag).toMatchObject({
      kind: "oauth_url",
      ready: false,
      missing: ["PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_ID", "PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_SECRET"],
      config_section: "signin.antigravity",
    })
    expect(r.providers.find((p) => p.provider === "claude_code")).toMatchObject({ ready: true, missing: [] })
    expect(r.providers.find((p) => p.provider === "muse")).toMatchObject({ kind: "device_code", ready: true })
    expect(r.providers.find((p) => p.provider === "grok")).toMatchObject({ kind: "device_code", ready: true })
    await expect(demoFetch("POST", "/api/accounts/signin/start", { provider: "antigravity", label: "x" })).rejects.toThrow(/OAuth client/)
  })

  test("config keys come from the env var names", () => {
    expect(configKey("PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_SECRET")).toBe("client_secret")
    expect(configKey("PILL_ROUTER_CLAUDE_CODE_OAUTH_CLIENT_ID")).toBe("client_id")
  })

  test("a ready provider signs in with no setup notice", async () => {
    const user = userEvent.setup()
    calls = stubFetchWithDemo()
    render(<Accounts />)
    await openWallGroups()
    await screen.findByText("Claude Max #4")
    await waitFor(() => expect(calls.some((c) => c.url === "/api/accounts/signin/providers")).toBe(true))
    await user.click(screen.getByRole("button", { name: "Add account" }))
    const dlg = await screen.findByRole("dialog")
    expect(within(dlg).queryByRole("note")).toBeNull()
    const go = within(dlg).getByRole("button", { name: "Continue" })
    expect(go).toBeEnabled()
    await user.click(go)
    await waitFor(() => expect(calls.some((c) => c.url === "/api/accounts/signin/start")).toBe(true))
  })

  test("an unconfigured provider shows what to set and blocks Continue", async () => {
    const user = userEvent.setup()
    calls = stubFetchWithDemo()
    render(<Accounts />)
    await openWallGroups()
    await screen.findByText("Claude Max #4")
    await waitFor(() => expect(calls.some((c) => c.url === "/api/accounts/signin/providers")).toBe(true))
    await user.click(screen.getByRole("button", { name: "Add account" }))
    const dlg = await screen.findByRole("dialog")
    await user.click(within(dlg).getByRole("radio", { name: "Antigravity" }))
    const note = await within(dlg).findByRole("note", { name: "Antigravity sign-in setup" })
    expect(note).toHaveTextContent("Antigravity needs an OAuth client")
    expect(note).toHaveTextContent("PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_ID")
    expect(note).toHaveTextContent("PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_SECRET")
    expect(note).toHaveTextContent("client_id, client_secret")
    expect(note).toHaveTextContent("[signin.antigravity]")
    expect(within(dlg).getByRole("button", { name: "Continue" })).toBeDisabled()
    expect(calls.some((c) => c.url === "/api/accounts/signin/start")).toBe(false)

    // Back to a ready provider: the notice goes and Continue works again.
    await user.click(within(dlg).getByRole("radio", { name: "Codex" }))
    expect(within(dlg).queryByRole("note")).toBeNull()
    expect(within(dlg).getByRole("button", { name: "Continue" })).toBeEnabled()
  })

  test("once configured, Antigravity signs in like the others", async () => {
    const user = userEvent.setup()
    const ready: SigninProviders = {
      providers: (["claude_code", "codex", "antigravity"] as const).map((provider) => ({
        provider,
        kind: "oauth_url" as const,
        ready: true,
        missing: [],
        env_vars: [],
        config_section: `signin.${provider}`,
        hint: null,
      })),
    }
    calls = stubFetchWithDemo({
      "GET /api/accounts/signin/providers": ready,
      "POST /api/accounts/signin/start": {
        flow_id: "flow-1",
        provider: "antigravity",
        kind: "oauth_url",
        auth_url: "https://accounts.example.test/auth",
        user_code: null,
        expires_at: "2026-12-04T10:00:00Z",
        instructions: "Sign in, then paste the page address you land on.",
      },
    })
    render(<Accounts />)
    await openWallGroups()
    await screen.findByText("Claude Max #4")
    await waitFor(() => expect(calls.some((c) => c.url === "/api/accounts/signin/providers")).toBe(true))
    await user.click(screen.getByRole("button", { name: "Add account" }))
    const dlg = await screen.findByRole("dialog")
    await user.click(within(dlg).getByRole("radio", { name: "Antigravity" }))
    expect(within(dlg).queryByRole("note")).toBeNull()
    await user.click(within(dlg).getByRole("button", { name: "Continue" }))
    await waitFor(() => expect(calls.find((c) => c.url === "/api/accounts/signin/start")?.body).toMatchObject({ provider: "antigravity" }))
  })
})

describe("Custom API caps", () => {
  test("clearing a cap sends an explicit null", async () => {
    const user = userEvent.setup()
    calls = stubFetchWithDemo()
    render(<Accounts />)
    await screen.findByText("Anthropic API")
    await user.click(screen.getByRole("button", { name: "Edit Anthropic API" }))
    const dlg = await screen.findByRole("dialog")
    await user.clear(within(dlg).getByLabelText("Daily cap, USD"))
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PUT" && c.url === "/api/providers/anthropic-api")).toBe(true))
    const body = calls.find((c) => c.method === "PUT")!.body as Record<string, unknown>
    expect("daily_cap_usd" in body).toBe(true)
    expect(body.daily_cap_usd).toBeNull()
    expect(body.monthly_cap_usd).toBe(600)
  })

  test("the demo clears on null and keeps a cap that is left out", async () => {
    const base = { name: "OpenAI API", dialect: "openai_responses", base_url: "https://api.openai.com/v1", api_keys: [], model_aliases: {} }
    await demoFetch("PUT", "/api/providers/openai-api", { ...base, daily_cap_usd: null })
    const list = await demoFetch<{ providers: Array<{ id: string; daily_cap_usd: number | null; monthly_cap_usd: number | null }> }>("GET", "/api/providers")
    const p = list.providers.find((x) => x.id === "openai-api")!
    expect(p.daily_cap_usd).toBeNull()
    expect(p.monthly_cap_usd).toBe(400)
  })

  test("provider ids follow the router's pattern", () => {
    expect(PROVIDER_ID.test("anthropic-api")).toBe(true)
    expect(PROVIDER_ID.test("a_b-9")).toBe(true)
    expect(PROVIDER_ID.test("-lead")).toBe(false)
    expect(PROVIDER_ID.test("Upper")).toBe(false)
    expect(PROVIDER_ID.test("x".repeat(65))).toBe(false)
    expect(providerSlug("My API!")).toBe("my-api")
    expect(providerSlug("y".repeat(80)).length).toBe(64)
    expect(PROVIDER_ID.test(providerSlug("  --Fancy Name  "))).toBe(true)
  })
})

describe("Access", () => {
  const settings: AuthSettings = {
    api: "api_keys",
    portal: "password",
    mcp: "none",
    mcp_accept_api_keys: false,
    mcp_open_admin: false,
    portal_password_set: true,
  }

  test("open MCP behind a portal password reads as read-only, with an admin opt-in", async () => {
    const user = userEvent.setup()
    calls = stubFetchWithDemo({ "GET /api/auth/settings": settings, "PUT /api/auth/settings": { ...settings, mcp_open_admin: true } })
    render(<Access />)
    const gate = await screen.findByRole("region", { name: "MCP" })
    expect(within(gate).getByText("Open (read-only)")).toBeInTheDocument()
    await user.click(within(gate).getByRole("switch", { name: "Admin tools when open" }))
    await waitFor(() => expect(calls.find((c) => c.method === "PUT")?.body).toEqual({ mcp_open_admin: true }))
    expect(mcpState({ ...settings, mcp_open_admin: true })).toBe("Open (admin)")
    expect(mcpState({ ...settings, portal: "none" })).toBe("Open")
    expect(mcpState({ ...settings, mcp: "bearer_tokens" })).toBe("Protected")
  })

  test("Sign out everywhere posts logout-all", async () => {
    const user = userEvent.setup()
    calls = stubFetchWithDemo({ "GET /api/auth/settings": settings, "POST /api/auth/logout-all": { authenticated: false, all_sessions_ended: true } })
    render(<Access />)
    await user.click(await screen.findByRole("button", { name: "Sign out everywhere" }))
    const dlg = await screen.findByRole("alertdialog")
    await user.click(within(dlg).getByRole("button", { name: "End all sessions" }))
    await waitFor(() => expect(calls.some((c) => c.method === "POST" && c.url === "/api/auth/logout-all")).toBe(true))
  })

  test("requiring MCP tokens with none warns like API keys do", async () => {
    calls = stubFetchWithDemo({
      "GET /api/auth/settings": { ...settings, portal: "none", mcp: "bearer_tokens" },
      "GET /api/auth/mcp-tokens": { tokens: [] },
    })
    render(<Access />)
    const gate = await screen.findByRole("region", { name: "MCP" })
    expect(await within(gate).findByText("No tokens yet; every agent is refused")).toBeInTheDocument()
  })

  describe("MCP tokens with API keys accepted", () => {
    const key = (over: Partial<ApiKeyRecord>): ApiKeyRecord => ({
      id: "k1",
      name: "ci",
      key_hint: "pr_…1234",
      allowed_models: [],
      rate_limit_rpm: null,
      monthly_cap_usd: null,
      spent_month: "2026-12",
      spent_usd: 0,
      expires_at: null,
      created_at: "2026-12-01T00:00:00Z",
      ...over,
    })
    const mcpGate = async (keys: ApiKeyRecord[]) => {
      calls = stubFetchWithDemo({
        "GET /api/auth/settings": { ...settings, portal: "none", mcp: "bearer_tokens", mcp_accept_api_keys: true },
        "GET /api/auth/mcp-tokens": { tokens: [] },
        "GET /api/auth/keys": { keys },
      })
      render(<Access />)
      // Keys loaded: the MCP hint below reflects them, not an empty list.
      const plane = await screen.findByRole("region", { name: "Data plane" })
      await within(plane).findByText(`${keys.length} key${keys.length === 1 ? "" : "s"}`)
      return screen.getByRole("region", { name: "MCP" })
    }

    test("model-restricted keys are not accepted", async () => {
      const gate = await mcpGate([key({ allowed_models: ["claude-opus-5-5"] })])
      expect(await within(gate).findByText("No tokens yet; every agent is refused")).toBeInTheDocument()
    })

    test("an expired key is not accepted", async () => {
      const gate = await mcpGate([key({ expires_at: "2020-01-01T00:00:00Z" })])
      expect(await within(gate).findByText("No tokens yet; every agent is refused")).toBeInTheDocument()
    })

    test("an unrestricted, unexpired key is accepted", async () => {
      const gate = await mcpGate([
        key({ id: "k0", allowed_models: ["claude-opus-5-5"] }),
        key({ expires_at: new Date(Date.now() + 86_400_000).toISOString() }),
      ])
      expect(await within(gate).findByText("0 tokens")).toBeInTheDocument()
      expect(within(gate).queryByText("No tokens yet; every agent is refused")).toBeNull()
    })
  })

  test("a key's spend from last month shows as zero", () => {
    const now = Date.parse("2026-12-04T10:00:00Z")
    expect(utcMonth(now)).toBe("2026-12")
    expect(spentThisMonth({ spent_month: "2026-11", spent_usd: 42.5 }, now)).toBe(0)
    expect(spentThisMonth({ spent_month: "2026-12", spent_usd: 6.4 }, now)).toBe(6.4)
    expect(utcMonth(Date.parse("2026-12-31T23:30:00-05:00"))).toBe("2027-01")
  })
})

describe("Delete route", () => {
  test("200 deletes, 404 counts as already gone, 405 surfaces", async () => {
    calls = stubFetchWithDemo()
    await expect(deleteRoute("gemini-4-neon")).resolves.toBe(false)
    await expect(deleteRoute("gemini-4-neon")).resolves.toBe(true)
    vi.unstubAllGlobals()
    stubFetchWithDemo({ "DELETE /api/models/x": reply(405, null) })
    await expect(deleteRoute("x")).rejects.toMatchObject({ status: 405 })
  })
})
