import { cleanup, render, screen, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiProvider, ProviderHealth, RoutePreview, RouteTestReport, RouteTier } from "../api/types"
import { capSkip } from "../lib/format"
import { Routes, TierMembers, routeSkips, sessionText } from "../views/Routes"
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

describe("routeSkips", () => {
  const base = { skipped: [] as Array<[string, string]>, api_tiers: [] as RouteTestReport["api_tiers"] }
  const apiTier = (pool_skipped: Array<[string, string]>) => ({ tier_index: 1, strategy: "optimal_default" as const, order: [], pool_skipped })

  test("lists the planner's skips, then each API pool's skips keyed api:<id>", () => {
    const r = { ...base, skipped: [["acct:a", "DISABLED"]] as Array<[string, string]>, api_tiers: [apiTier([["zero", "DAILY_SPEND_CAP"]]), apiTier([["five", "BREAKER_OPEN"]])] }
    expect(routeSkips(r)).toEqual([
      ["acct:a", "DISABLED"],
      ["api:zero", "DAILY_SPEND_CAP"],
      ["api:five", "BREAKER_OPEN"],
    ])
  })

  test("a target skipped twice is listed once, first reason wins", () => {
    const r = { ...base, skipped: [["api:zero", "LOCKED:Transient"]] as Array<[string, string]>, api_tiers: [apiTier([["zero", "DAILY_SPEND_CAP"]]), apiTier([["zero", "MONTHLY_SPEND_CAP"]])] }
    expect(routeSkips(r)).toEqual([["api:zero", "LOCKED:Transient"]])
  })
})

describe("Routes test: Skipped reads Paused for a $0-cap API", () => {
  const providers = [
    skipped("DAILY_SPEND_CAP", { daily_cap_usd: 0 }, { id: "zero", name: "Zero API" }),
    skipped("DAILY_SPEND_CAP", { daily_cap_usd: 5 }, { id: "five", name: "Five API" }),
  ]
  // The router's shape: the planner's skips in `skipped`, spend-cap skips in the API tier's `pool_skipped` under the bare id.
  const report: RouteTestReport = {
    model: "claude-opus-5-5",
    session: null,
    ok: true,
    error: null,
    affinity: { decision: "none" },
    chain: ["acct:cc-max-3"],
    selected: "acct:cc-max-3",
    plan: null,
    skipped: [["acct:cc-max-2", "DISABLED"]],
    api_tiers: [
      {
        tier_index: 1,
        strategy: "optimal_default",
        order: [],
        pool_skipped: [
          ["zero", "DAILY_SPEND_CAP"],
          ["five", "DAILY_SPEND_CAP"],
          ["gone", "MONTHLY_SPEND_CAP"],
        ],
      },
    ],
  }

  test("a $0-cap API reads Paused; a $5 cap and a removed API keep cap reached", async () => {
    stubFetchWithDemo({ "POST /api/route/test": report, "GET /api/providers": { providers } })
    window.history.replaceState(null, "", "/routes?model=claude-opus-5-5")
    const user = userEvent.setup()
    render(<Routes />)
    await user.click(await screen.findByRole("button", { name: "Test route" }, { timeout: 5000 }))
    const list = within((await screen.findByText("Skipped", { selector: "dt" })).nextElementSibling as HTMLElement)
    const reason = (who: string) => list.getByText(who, { exact: false }).querySelector(".mu")!
    expect(list.getAllByText(/·/).map((el) => el.parentElement!.textContent)).toEqual([
      "Claude Max #2 · Disabled",
      "Zero API · Paused",
      "Five API · Daily cap reached",
      "gone · Monthly cap reached",
    ])
    expect(reason("Zero API")).toHaveAttribute("title", "Daily cap $0")
    expect(reason("Five API")).not.toHaveAttribute("title")
    // An API the router lists but the portal no longer knows keeps the router's wording under its bare id.
    expect(reason("gone")).not.toHaveAttribute("title")
  })
})

describe("demo matches the router for a $0-cap API", () => {
  const base = { name: "Anthropic API", dialect: "anthropic_messages", base_url: "https://api.anthropic.com", api_keys: [], model_aliases: {} }
  const seed = (caps: Partial<ApiProvider>) => demoFetch("PUT", "/api/providers/anthropic-api", { ...base, daily_cap_usd: 40, monthly_cap_usd: 600, ...caps })
  afterEach(() => seed({}))

  test("route test keeps pool skips in the API tier, never in skipped", async () => {
    await seed({ daily_cap_usd: 0 })
    const r = await demoFetch<RouteTestReport>("POST", "/api/route/test", { model: "claude-opus-5-5" })
    expect(r.skipped.filter(([k]) => k.startsWith("api:"))).toEqual([])
    expect(r.api_tiers.flatMap((t) => t.pool_skipped)).toContainEqual(["anthropic-api", "DAILY_SPEND_CAP"])
  })

  test.each([
    [{ daily_cap_usd: 0 }, "Paused"],
    [{ monthly_cap_usd: 0 }, "Paused"],
    [{ daily_cap_usd: 10 }, "Spend cap reached"],
  ] as const)("route preview at %o reads %s", async (caps, plain) => {
    await seed(caps)
    const pv = await demoFetch<RoutePreview>("GET", "/api/route/preview?model=claude-opus-5-5")
    expect(pv.skipped.find((x) => x.target === "api:anthropic-api")).toMatchObject({ kind: "api", reason: expect.stringMatching(/_SPEND_CAP$/), plain_reason: plain, resets_at: null })
  })
})

describe("Routes test: a session stuck to a $0-cap API moves off it", () => {
  const providers = [skipped("MONTHLY_SPEND_CAP", { monthly_cap_usd: 0 }, { id: "zero", name: "Zero API" }), provider({ id: "next", name: "Next API" })]
  const report = (affinity: RouteTestReport["affinity"]): RouteTestReport => ({
    model: "claude-opus-5-5",
    session: "s1",
    ok: true,
    error: null,
    affinity,
    chain: ["api:next"],
    selected: "api:next",
    plan: null,
    skipped: [],
    api_tiers: [
      { tier_index: 0, strategy: "optimal_default", order: [], pool_skipped: [["zero", "MONTHLY_SPEND_CAP"]] },
      { tier_index: 1, strategy: "optimal_default", order: ["next"], pool_skipped: [] },
    ],
  })

  test.each([
    // The router's answer: it moves off the API the pool skips.
    ["the router moves off it", { decision: "failover", from: "api:zero", reason: "MONTHLY_SPEND_CAP" }],
    // An older router still says hit: the Skipped list wins.
    ["an older router says hit", { decision: "hit", target: "api:zero" }],
  ] as const)("%s: Session reads Moved off Zero API: Paused", async (_, affinity) => {
    stubFetchWithDemo({ "POST /api/route/test": report(affinity), "GET /api/providers": { providers } })
    window.history.replaceState(null, "", "/routes?model=claude-opus-5-5")
    const user = userEvent.setup()
    render(<Routes />)
    await user.type(await screen.findByRole("textbox", { name: "Session key" }, { timeout: 5000 }), "s1")
    await user.click(screen.getByRole("button", { name: "Test route" }))
    const session = (await screen.findByText("Session", { selector: "dt" })).nextElementSibling!
    expect(session.textContent).toBe("Moved off Zero API: Paused")
    expect(session.textContent).not.toContain("Sticks to")
    const list = (await screen.findByText("Skipped", { selector: "dt" })).nextElementSibling!
    expect(list.textContent).toBe("Zero API · Paused")
  })
})

describe("sessionText", () => {
  const name = (k: string) => k.replace(/^(api|acct):/, "")
  const text = (_: string, code: string) => (code === "MONTHLY_SPEND_CAP" ? "Paused" : code)

  test("never says Sticks to a target the test lists as skipped", () => {
    expect(sessionText({ decision: "hit", target: "api:zero" }, [["api:zero", "MONTHLY_SPEND_CAP"]], name, text)).toBe("Moved off zero: Paused")
    expect(sessionText({ decision: "hit", target: "api:next" }, [["api:zero", "MONTHLY_SPEND_CAP"]], name, text)).toBe("Sticks to next")
  })

  test("a move off reads its skip reason", () => {
    expect(sessionText({ decision: "failover", from: "api:zero", reason: "MONTHLY_SPEND_CAP" }, [], name, text)).toBe("Moved off zero: Paused")
    expect(sessionText({ decision: "failover", from: "acct:a", reason: "DISABLED" }, [], name, text)).toBe("Moved off a: DISABLED")
  })

  test("other decisions keep their wording", () => {
    expect(sessionText(null, [], name, text)).toBe("No session key")
    expect(sessionText({ decision: "none" }, [], name, text)).toBe("No session key")
    expect(sessionText({ decision: "new_binding" }, [], name, text)).toBe("New; it sticks to the first target that answers")
    expect(sessionText({ decision: "wait_then_use", target: "acct:a", wait_ms: 1250 }, [], name, text)).toBe("Waits 1.3s for a to keep its cache")
    expect(sessionText({ decision: "cold_rotation", from: "acct:a", to: "acct:b", idle_secs: 900 }, [], name, text)).toBe("Moves from a to b (cache gone cold)")
  })
})
