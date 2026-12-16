import { render, screen, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { Account } from "../api/types"
import { PLAN_NOT_INCLUDED } from "../lib/capacity"
import { Accounts } from "../views/Accounts"
import { openWallGroups, stubFetchWithDemo } from "./fetch-demo"

afterEach(() => vi.unstubAllGlobals())

test("the drawer shows a family the plan leaves out only as not on this plan", async () => {
  // Like the router: an unmetered Workspace account carries the third-party marker.
  const { accounts } = await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
  const marker = {
    key: "family_seven_day:claude_gpt",
    used_pct: 100,
    resets_at: null,
    allowance_of_weekly: null,
    independent: false,
    eligible: false,
    ineligible_reason: PLAN_NOT_INCLUDED,
  }
  const patched = accounts.map((a) => (a.id === "ag-team-1" ? { ...a, buckets: [marker] } : a))
  stubFetchWithDemo({ "GET /api/accounts": { accounts: patched } })
  render(<Accounts />)
  await openWallGroups()
  const user = userEvent.setup()
  await user.click((await screen.findAllByRole("button", { name: "Antigravity Team #1 details" }))[0]!)
  const drawer = await screen.findByRole("dialog", { name: "Antigravity Team #1" })
  expect(within(drawer).getByText("Third-party models")).toBeInTheDocument()
  expect(within(drawer).getByText("Model not on this plan")).toBeInTheDocument()
  expect(within(drawer).queryByText("0% left")).not.toBeInTheDocument()
  expect(within(drawer).queryByText("Third-party models weekly")).not.toBeInTheDocument()
})

test("the drawer shows Google's plan note and credit balance", async () => {
  stubFetchWithDemo({})
  render(<Accounts />)
  await openWallGroups()
  const user = userEvent.setup()
  await user.click((await screen.findAllByRole("button", { name: "Antigravity Team #1 details" }))[0]!)
  const drawer = await screen.findByRole("dialog", { name: "Antigravity Team #1" })
  const plan = within(drawer).getByRole("region", { name: "Plan" })
  expect(within(plan).getByText("Admin-managed quota")).toBeInTheDocument()
  expect(within(plan).getByText("Your Workspace admin sets how much Gemini this plan can use.")).toBeInTheDocument()
  expect(within(plan).getByText("AI credits")).toBeInTheDocument()
  expect(within(plan).getByText("1,000 left")).toBeInTheDocument()
  expect(within(plan).queryByText(/Needs/)).not.toBeInTheDocument()
})

test("an account without plan notes has no Plan section", async () => {
  stubFetchWithDemo({})
  render(<Accounts />)
  await openWallGroups()
  const user = userEvent.setup()
  await user.click((await screen.findAllByRole("button", { name: "Antigravity Ultra #1 details" }))[0]!)
  const drawer = await screen.findByRole("dialog", { name: "Antigravity Ultra #1" })
  expect(within(drawer).queryByRole("region", { name: "Plan" })).not.toBeInTheDocument()
})
