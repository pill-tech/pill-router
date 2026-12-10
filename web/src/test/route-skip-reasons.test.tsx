import { render, screen } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, expect, test, vi } from "vitest"
import type { RouteTestReport } from "../api/types"
import { Routes } from "../views/Routes"
import { stubFetchWithDemo } from "./fetch-demo"

const refusal = "MODEL_UNSUPPORTED:plan does not include this model (model_not_in_accessible_catalog)"

const report: RouteTestReport = {
  model: "claude-opus-5-5",
  session: "s-1",
  ok: true,
  error: null,
  affinity: { decision: "failover", from: "acct:cc-max-1", reason: refusal },
  chain: ["acct:cc-max-3"],
  selected: "acct:cc-max-3",
  plan: null,
  api_tiers: [],
  skipped: [["acct:cc-max-2", refusal]],
}

beforeEach(() => {
  stubFetchWithDemo({ "POST /api/route/test": report })
  window.history.replaceState(null, "", "/routes?model=claude-opus-5-5")
})

afterEach(() => {
  vi.unstubAllGlobals()
  window.history.replaceState(null, "", "/")
})

test("a plan refusal reads in plain English in the route test", async () => {
  const user = userEvent.setup()
  render(<Routes />)
  const run = await screen.findByRole("button", { name: "Test route" }, { timeout: 5000 })
  await user.click(run)
  await screen.findByText("Moved off Claude Max #1: Plan doesn't include this model")
  const skipped = await screen.findByText("· Plan doesn't include this model")
  expect(skipped.parentElement?.textContent).toContain("Claude Max #2")
  expect(document.body.textContent).not.toContain("MODEL_UNSUPPORTED")
  expect(document.body.textContent).not.toContain("model_not_in_accessible_catalog")
})
