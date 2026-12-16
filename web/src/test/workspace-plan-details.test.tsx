import { render, screen, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { Account } from "../api/types"
import { creditLines } from "../components/AccountDrawer"
import { Accounts } from "../views/Accounts"
import { openWallGroups, stubFetchWithDemo } from "./fetch-demo"

afterEach(() => vi.unstubAllGlobals())

async function openDrawer(name: string) {
  render(<Accounts />)
  await openWallGroups()
  const user = userEvent.setup()
  await user.click((await screen.findAllByRole("button", { name: `${name} details` }))[0]!)
  return screen.findByRole("dialog", { name })
}

test("the drawer shows how a Workspace plan's quota is set and its credits", async () => {
  stubFetchWithDemo({})
  const drawer = await openDrawer("Antigravity Team #1")
  expect(within(drawer).getByText("Managed by your admin")).toBeInTheDocument()
  expect(within(drawer).getByText("Your Workspace admin sets how much Gemini your team can use.")).toBeInTheDocument()
  expect(within(drawer).getByText("AI credits")).toBeInTheDocument()
  expect(within(drawer).getByText("1,250")).toBeInTheDocument()
})

test("an Ultra drawer is unchanged: no plan note and no credits", async () => {
  stubFetchWithDemo({})
  const drawer = await openDrawer("Antigravity Ultra #1")
  expect(within(drawer).queryByText("AI credits")).not.toBeInTheDocument()
  expect(within(drawer).queryByText("Managed by your admin")).not.toBeInTheDocument()
})

test("a router without plan details shows neither", async () => {
  const { accounts } = await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
  const patched = accounts.map((a) => (a.id === "ag-team-1" ? { ...a, plan_details: undefined } : a))
  stubFetchWithDemo({ "GET /api/accounts": { accounts: patched } })
  const drawer = await openDrawer("Antigravity Team #1")
  expect(within(drawer).queryByText("AI credits")).not.toBeInTheDocument()
  expect(within(drawer).queryByText("Managed by your admin")).not.toBeInTheDocument()
})

test("credit lines name the kind, format the amount and flag a balance under its minimum", () => {
  expect(creditLines(null)).toEqual([])
  expect(
    creditLines({
      credits: [
        { credit_type: "GOOGLE_ONE_AI", amount: 1250, minimum_for_usage: 50 },
        { credit_type: "OTHER", amount: 20, minimum_for_usage: 50 },
        { credit_type: "GOOGLE_ONE_AI" },
      ],
    }),
  ).toEqual([
    { label: "AI credits", value: "1,250" },
    { label: "Credits", value: "20 · under the 50 needed to use them" },
  ])
})
