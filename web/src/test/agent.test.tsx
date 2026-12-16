import { render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { createAgent } from "@ui-sdk/react/agent"
import { afterEach, beforeEach, expect, test, vi } from "vitest"
import type { AuthSettings } from "../api/types"
import { SecretOnce } from "../components/ui"
import { portalAgent } from "../lib/agent"
import { Access } from "../views/Access"
import { Accounts } from "../views/Accounts"
import { Resets } from "../views/Resets"
import { openGroups, openWallGroups, stubFetchWithDemo, type Call } from "./fetch-demo"

let approve = false
const agent = createAgent({ allow: (step) => !step.confirm || approve })
let calls: Call[]

beforeEach(() => {
  calls = stubFetchWithDemo()
})
afterEach(() => vi.unstubAllGlobals())

test("an agent can find and change every reset control", async () => {
  render(<Resets />)
  await openGroups()
  await screen.findByText("Fable reset · Claude Max #5")
  // `more` and `closed` are the snapshot's own summaries (components left out, closed tabs), not controls.
  const entries = agent.snapshot().filter((e) => !e.offPage && e.component !== "more" && e.component !== "closed")
  for (const e of entries) expect(e.label, `${e.component} ${e.ref} has no name`).toBeTruthy()
  const labels = entries.map((e) => e.label)
  for (const l of ["Auto-consume", "Horizon", "Provider", "Model group", "Policy for Fable reset on Claude Max #5"]) {
    expect(labels, `${l} is missing`).toContain(l)
  }
  const r = await agent.act({
    steps: [
      { ref: "Horizon", action: "setValue", args: ["24h"] },
      { ref: "Policy for Fable reset on Claude Max #5", action: "setValue", args: ["Suggest"] },
    ],
  })
  expect(r.ok, r.error?.message).toBe(true)
  await vi.waitFor(() =>
    expect(calls.some((c) => c.url === "/api/resets/policy" && (c.body as { mode?: string }).mode === "suggest_only")).toBe(true)
  )
  expect(calls.some((c) => c.url.startsWith("/api/forecast?horizon_hours=24"))).toBe(true)
})

test("spending a reset needs the person's approval", async () => {
  render(<Resets />)
  await openGroups()
  await screen.findByText("Fable reset · Claude Max #5")
  const spend = agent.snapshot().find((e) => !e.offPage && e.label === "Use reset: Weekly reset on Claude Max #1")
  expect(spend, "Use reset is missing from the snapshot").toBeTruthy()
  const step = { steps: [{ ref: spend!.ref, action: "press", args: ["Use reset"] }] }

  approve = false
  const refused = await agent.act(step)
  expect(refused.ok).toBe(false)
  expect(calls.some((c) => c.url.includes("/spend"))).toBe(false)

  approve = true
  await agent.act(step)
  await vi.waitFor(() => expect(calls.some((c) => c.method === "POST" && c.url.includes("/spend"))).toBe(true))
})

test("a one-time secret stays out of the agent's snapshot", async () => {
  const secret = "pr_test_secret_once_999"
  render(<SecretOnce secret={secret} title="New API key" onClose={() => {}} />)
  expect(await screen.findByTestId("secret-once")).toHaveTextContent(secret)
  const snap = portalAgent().snapshot()
  expect(JSON.stringify(snap), "the open dialog's text is missing from the snapshot").toContain("Shown once")
  expect(JSON.stringify(snap)).not.toContain(secret)
  expect(JSON.stringify(portalAgent().snapshot())).not.toContain("secret_once_999")
})

test("an OAuth callback code typed into sign-in stays out of the agent's snapshot", async () => {
  const user = userEvent.setup()
  window.history.replaceState(null, "", "/accounts?signin=cc-max-4")
  render(<Accounts />)
  const dlg = await screen.findByRole("dialog")
  await user.click(within(dlg).getByRole("button", { name: "Continue" }))
  const code = "oauth_code_sentinel_4242"
  await user.type(await within(dlg).findByLabelText("Address or code you land on"), `https://example.test/cb?code=${code}`)
  const snap = JSON.stringify(portalAgent().snapshot())
  expect(snap).toContain("Address or code you land on")
  expect(snap).not.toContain(code)
  window.history.replaceState(null, "", "/")
})

test("an agent can't change access switches without the person", async () => {
  const settings: AuthSettings = {
    api: "api_keys",
    portal: "password",
    mcp: "none",
    mcp_accept_api_keys: false,
    mcp_open_admin: false,
    portal_password_set: true,
  }
  calls = stubFetchWithDemo({ "GET /api/auth/settings": settings, "PUT /api/auth/settings": settings })
  render(<Access />)
  await screen.findByRole("region", { name: "MCP" })
  const entries = agent.snapshot().filter((e) => !e.offPage)
  for (const label of ["Require API keys", "Require password", "Require tokens", "Admin tools when open"]) {
    const e = entries.find((x) => x.label === label)
    expect(e, `${label} is missing`).toBeTruthy()
    expect(e!.confirm, `${label} has no confirm`).toBeTruthy()
  }
  approve = false
  const refused = await agent.act({ steps: [{ ref: "Require API keys", action: "setChecked", args: [false] }] })
  expect(refused.ok).toBe(false)
  const refusedAdmin = await agent.act({ steps: [{ ref: "Admin tools when open", action: "setChecked", args: [true] }] })
  expect(refusedAdmin.ok).toBe(false)
  expect(calls.some((c) => c.method === "PUT")).toBe(false)

  approve = true
  await agent.act({ steps: [{ ref: "Require API keys", action: "setChecked", args: [false] }] })
  await waitFor(() => expect(calls.find((c) => c.method === "PUT")?.body).toEqual({ api: "none" }))
  approve = false
})

test("the HTTP OAuth switch needs the person", async () => {
  window.history.replaceState(null, "", "/accounts")
  render(<Accounts />)
  await openWallGroups()
  await userEvent.setup().click(await screen.findByRole("button", { name: "Claude Max #1 details" }))
  await screen.findByRole("switch", { name: "HTTP OAuth for Claude Max #1" })
  const e = agent.snapshot().find((x) => !x.offPage && x.label === "HTTP OAuth for Claude Max #1")
  expect(e?.confirm).toBeTruthy()
  approve = false
  const r = await agent.act({ steps: [{ ref: e!.ref, action: "setChecked", args: [true] }] })
  expect(r.ok).toBe(false)
  expect(calls.some((c) => c.method === "PATCH")).toBe(false)
})
