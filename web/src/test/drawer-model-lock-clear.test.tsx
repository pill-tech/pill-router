import { render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { Account, ModelQuotaLock } from "../api/types"
import { Accounts } from "../views/Accounts"
import { openWallGroups, stubFetchWithDemo } from "./fetch-demo"

afterEach(() => vi.unstubAllGlobals())

const soon = (h: number) => new Date(Date.now() + h * 3_600_000).toISOString()

const excluded: ModelQuotaLock = {
  model: "model-excluded-x",
  kind: "hard",
  rejected_at: soon(-1),
  until: soon(23),
  reason: "model not available for this account",
}
const cooling: ModelQuotaLock = {
  model: "model-cooling-y",
  kind: "transient",
  rejected_at: soon(-0.01),
  until: soon(0.05),
  reason: "529",
}

test("the drawer clears a model lock by hand and leaves a transient lock alone", async () => {
  const { accounts } = await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
  const withLocks = (locks: ModelQuotaLock[]) => accounts.map((a) => (a.id === "ag-team-1" ? { ...a, model_locks: locks } : a))
  const overrides: Record<string, unknown> = { "GET /api/accounts": { accounts: withLocks([excluded, cooling]) } }
  const calls = stubFetchWithDemo(overrides)
  render(<Accounts />)
  await openWallGroups()
  const user = userEvent.setup()
  await user.click((await screen.findAllByRole("button", { name: "Antigravity Team #1 details" }))[0]!)
  const drawer = await screen.findByRole("dialog", { name: "Antigravity Team #1" })
  expect(within(drawer).getByText("model-excluded-x")).toBeInTheDocument()
  expect(within(drawer).getByText("model-cooling-y")).toBeInTheDocument()
  // A transient (overload) lock on a model ends on its own: no button for it.
  expect(within(drawer).queryByRole("button", { name: "Clear the lock on model-cooling-y for Antigravity Team #1" })).not.toBeInTheDocument()

  const after = withLocks([cooling])
  overrides["POST /api/accounts/ag-team-1/model-locks/clear"] = { cleared: true, model: "model-excluded-x", account: after.find((a) => a.id === "ag-team-1") }
  overrides["GET /api/accounts"] = { accounts: after }
  await user.click(within(drawer).getByRole("button", { name: "Clear the lock on model-excluded-x for Antigravity Team #1" }))

  const call = calls.find((c) => c.method === "POST" && c.url === "/api/accounts/ag-team-1/model-locks/clear")
  expect(call?.body).toEqual({ model: "model-excluded-x" })
  await waitFor(() => expect(within(drawer).queryByText("model-excluded-x")).not.toBeInTheDocument())
  expect(within(drawer).getByText("model-cooling-y")).toBeInTheDocument()
})

test("the demo answers a clear like the router", async () => {
  // No demo account starts with a model lock: a clear is a no-op.
  const miss = await demoFetch<{ cleared: boolean; model: string }>("POST", "/api/accounts/ag-team-1/model-locks/clear", { model: " model-excluded-x " })
  expect(miss).toMatchObject({ cleared: false, model: "model-excluded-x" })
  await expect(demoFetch("POST", "/api/accounts/ag-team-1/model-locks/clear", { model: " " })).rejects.toMatchObject({ status: 400 })
  await expect(demoFetch("POST", "/api/accounts/nope/model-locks/clear", { model: "m" })).rejects.toMatchObject({ status: 404 })
})
