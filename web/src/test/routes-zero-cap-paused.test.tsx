import { cleanup, render, screen, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, describe, expect, test, vi } from "vitest"
import type { ApiProvider, ProviderHealth, RouteTestReport, RouteTier } from "../api/types"
import { capSkip } from "../lib/format"
import { Routes, TierMembers } from "../views/Routes"
import { stubFetchWithDemo } from "./fetch-demo"

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
  window.history.replaceState(null, "", "/")
})

const health = (over: Partial<ProviderHealth> = {}): ProviderHealth => ({
  id: "usdc",
  name: "Prepaid API",
  dialect: "openai_chat",
  enabled: true,
  breaker: "closed",
  open_until: null,
  consecutive_failures: 0,
  ewma_ttft_ms: null,
  in_flight: 0,
  spend_today_usd: 0,
  spend_month_usd: 0,
  daily_cap_usd: null,
  monthly_cap_usd: null,
  key_count: 1,
  key_hints: [],
  available: true,
  skip_reason: null,
  ...over,
})

const provider = (over: Partial<ApiProvider> = {}): ApiProvider => ({
  id: "usdc",
  name: "Prepaid API",
  dialect: "openai_chat",
  base_url: "https://api.example.com/v1",
  enabled: true,
  headers: {},
  model_aliases: {},
  daily_cap_usd: null,
  monthly_cap_usd: null,
  weight: 1,
  priority: 0,
  keys: [],
  ...over,
})

/** An API that the router skips for `skip_reason`, with these caps. */
const skipped = (skip_reason: string, caps: Partial<ApiProvider>, over: Partial<ApiProvider> = {}) =>
  provider({ ...caps, ...over, health: health({ ...caps, available: false, skip_reason }) })

const tier: RouteTier = { strategy: "optimal_default", target: { kind: "api_provider_pool", providers: ["usdc"] } }

function memberRow(p: ApiProvider) {
  const { container } = render(<TierMembers tier={tier} model="model-a" accounts={[]} providers={[p]} />)
  const row = container.querySelector(".m")!
  return { row, status: row.querySelector(".r")!, cap: row.querySelector(".mu")! }
}

describe("Routes tier rows: a $0 cap reads Paused", () => {
  test.each([
    ["DAILY_SPEND_CAP", { daily_cap_usd: 0 }, "Daily cap $0", "$0 daily cap"],
    // The $0 cap never rolls over, so it wins even when the other cap is the one reached.
    ["DAILY_SPEND_CAP", { daily_cap_usd: 20, monthly_cap_usd: 0 }, "Monthly cap $0", "$20 daily cap"],
    ["MONTHLY_SPEND_CAP", { daily_cap_usd: 0, monthly_cap_usd: 50 }, "Daily cap $0", "$0 daily cap"],
    ["DAILY_SPEND_CAP", { daily_cap_usd: 0, monthly_cap_usd: 0 }, "Daily cap $0 · Monthly cap $0", "$0 daily cap"],
  ] as const)("a %s skip at %o shows Paused, muted, titled %s", (code, caps, title, capText) => {
    const { row, status, cap } = memberRow(skipped(code, caps))
    expect(row).toHaveClass("m", "off")
    expect(status.textContent).toBe("Paused")
    expect(status).toHaveAttribute("title", title)
    expect(row.querySelector(".tag-crit, .dot, [class*='signal']")).toBeNull()
    expect(cap.textContent).toBe(capText)
    expect(row.textContent).not.toContain("cap reached")
  })

  test("a reached $5 cap still reads Daily cap reached, untitled", () => {
    const { row, status } = memberRow(skipped("DAILY_SPEND_CAP", { daily_cap_usd: 5 }))
    expect(row).toHaveClass("off")
    expect(status.textContent).toBe("Daily cap reached")
    expect(status).not.toHaveAttribute("title")
  })

  test("a reached non-zero monthly cap still reads Monthly cap reached", () => {
    expect(memberRow(skipped("MONTHLY_SPEND_CAP", { daily_cap_usd: 5, monthly_cap_usd: 50 })).status.textContent).toBe("Monthly cap reached")
  })

  test("a disabled API with a $0 cap reads Disabled", () => {
    const { status } = memberRow(skipped("DISABLED", { daily_cap_usd: 0 }, { enabled: false }))
    expect(status.textContent).toBe("Disabled")
    expect(status).not.toHaveAttribute("title")
  })

  test("a live API shows today's spend, untitled", () => {
    const { row, status } = memberRow(provider({ daily_cap_usd: 5, health: health({ daily_cap_usd: 5, spend_today_usd: 1.5 }) }))
    expect(row).not.toHaveClass("off")
    expect(status.textContent).toBe("$1.50")
    expect(status).not.toHaveAttribute("title")
  })
})

describe("capSkip", () => {
  test("only an enabled API's spend-cap skip with a $0 cap is Paused", () => {
    expect(capSkip(provider({ daily_cap_usd: 0 }), "MONTHLY_SPEND_CAP")).toEqual({ text: "Paused", title: "Daily cap $0", paused: true })
    expect(capSkip(provider({ daily_cap_usd: 0 }), "BREAKER_OPEN")).toEqual({ text: "Breaker open", paused: false })
    expect(capSkip(provider({ daily_cap_usd: 0, enabled: false }), "DAILY_SPEND_CAP")).toEqual({ text: "Daily cap reached", paused: false })
    expect(capSkip(provider({ daily_cap_usd: 5 }), "DAILY_SPEND_CAP")).toEqual({ text: "Daily cap reached", paused: false })
    expect(capSkip(undefined, "DAILY_SPEND_CAP")).toEqual({ text: "Daily cap reached", paused: false })
  })
})

describe("Routes test: Moved off and Skipped read Paused for a $0-cap API", () => {
  const providers = [
    skipped("DAILY_SPEND_CAP", { daily_cap_usd: 0 }, { id: "zero", name: "Zero API" }),
    skipped("DAILY_SPEND_CAP", { daily_cap_usd: 5 }, { id: "five", name: "Five API" }),
    skipped("MONTHLY_SPEND_CAP", { daily_cap_usd: 20, monthly_cap_usd: 0 }, { id: "month", name: "Month API" }),
  ]
  const report: RouteTestReport = {
    model: "claude-opus-5-5",
    session: "s-1",
    ok: true,
    error: null,
    affinity: { decision: "failover", from: "api:month", reason: "MONTHLY_SPEND_CAP" },
    chain: ["acct:cc-max-3"],
    selected: "acct:cc-max-3",
    plan: null,
    api_tiers: [],
    skipped: [
      ["api:zero", "DAILY_SPEND_CAP"],
      ["api:five", "DAILY_SPEND_CAP"],
      ["acct:cc-max-2", "DAILY_SPEND_CAP"],
    ],
  }

  test("a $0-cap API reads Paused; a $5 cap and an account keep cap reached", async () => {
    stubFetchWithDemo({ "POST /api/route/test": report, "GET /api/providers": { providers } })
    window.history.replaceState(null, "", "/routes?model=claude-opus-5-5")
    const user = userEvent.setup()
    render(<Routes />)
    await user.click(await screen.findByRole("button", { name: "Test route" }, { timeout: 5000 }))
    await screen.findByText("Moved off Month API: Paused")
    const list = within((await screen.findByText("Skipped", { selector: "dt" })).nextElementSibling as HTMLElement)
    const reason = (who: string) => list.getByText(who, { exact: false }).querySelector(".mu")!
    expect(reason("Zero API").textContent).toBe("· Paused")
    expect(reason("Zero API")).toHaveAttribute("title", "Daily cap $0")
    expect(reason("Five API").textContent).toBe("· Daily cap reached")
    expect(reason("Five API")).not.toHaveAttribute("title")
    // An account key never resolves to an API, so it keeps the router's wording.
    expect(reason("Claude Max #2").textContent).toBe("· Daily cap reached")
  })
})
