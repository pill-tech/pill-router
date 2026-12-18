import { cleanup, render, screen, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, describe, expect, test, vi } from "vitest"
import { accountRetryAt, breakerResetsAt, capResetsAt, demoFetch } from "../api/demo"
import type { Account, ApiProvider, ModelBreakerHealth, ProviderHealth, QuotaBucket, RoutePreview, RouteTestReport, RouteTier } from "../api/types"
import { capSkip } from "../lib/format"
import { Routes, TierMembers, routeSkips } from "../views/Routes"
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
  test("only an enabled API's spend-cap or lock skip with a $0 cap is Paused", () => {
    expect(capSkip(provider({ daily_cap_usd: 0 }), "MONTHLY_SPEND_CAP")).toEqual({ text: "Paused", title: "Daily cap $0", paused: true })
    expect(capSkip(provider({ daily_cap_usd: 0 }), "BREAKER_OPEN")).toEqual({ text: "Breaker open", paused: false })
    expect(capSkip(provider({ daily_cap_usd: 0, enabled: false }), "DAILY_SPEND_CAP")).toEqual({ text: "Daily cap reached", paused: false })
    expect(capSkip(provider({ daily_cap_usd: 5 }), "DAILY_SPEND_CAP")).toEqual({ text: "Daily cap reached", paused: false })
    expect(capSkip(undefined, "DAILY_SPEND_CAP")).toEqual({ text: "Daily cap reached", paused: false })
  })

  test("a router lock from before the pause reads Paused on an enabled $0-cap API, as route_preview does", () => {
    expect(capSkip(provider({ daily_cap_usd: 0 }), "LOCKED:Hard:Quota exhausted")).toEqual({ text: "Paused", title: "Daily cap $0", paused: true })
    expect(capSkip(provider({ monthly_cap_usd: 0 }), "LOCKED:Transient")).toEqual({ text: "Paused", title: "Monthly cap $0", paused: true })
    expect(capSkip(provider({ daily_cap_usd: 5 }), "LOCKED:Hard:Quota exhausted")).toEqual({ text: "Out of quota", paused: false })
    expect(capSkip(provider({ daily_cap_usd: 5 }), "LOCKED:Transient")).toEqual({ text: "Cooling down", paused: false })
    expect(capSkip(provider({ daily_cap_usd: 0, enabled: false }), "LOCKED:Transient")).toEqual({ text: "Cooling down", paused: false })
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

describe("Routes test: a $0-cap API under an older router lock reads Paused", () => {
  const providers = [
    provider({ id: "zero", name: "Zero API", daily_cap_usd: 0 }),
    provider({ id: "five", name: "Five API", daily_cap_usd: 5 }),
    provider({ id: "ten", name: "Ten API", monthly_cap_usd: 10 }),
  ]
  // The router lists a locked API in `skipped` under `api:<id>`.
  const report: RouteTestReport = {
    model: "claude-opus-5-5",
    session: null,
    ok: true,
    error: null,
    affinity: { decision: "none" },
    chain: ["acct:cc-max-3"],
    selected: "acct:cc-max-3",
    plan: null,
    skipped: [
      ["api:zero", "LOCKED:Hard:Quota exhausted"],
      ["api:five", "LOCKED:Transient"],
      ["api:ten", "LOCKED:Hard:Quota exhausted"],
    ],
    api_tiers: [],
  }

  test("Paused for the $0 cap, the lock's own words otherwise", async () => {
    stubFetchWithDemo({ "POST /api/route/test": report, "GET /api/providers": { providers } })
    window.history.replaceState(null, "", "/routes?model=claude-opus-5-5")
    const user = userEvent.setup()
    render(<Routes />)
    await user.click(await screen.findByRole("button", { name: "Test route" }, { timeout: 5000 }))
    const list = within((await screen.findByText("Skipped", { selector: "dt" })).nextElementSibling as HTMLElement)
    expect(list.getAllByText(/·/).map((el) => el.parentElement!.textContent)).toEqual(["Zero API · Paused", "Five API · Cooling down", "Ten API · Out of quota"])
    expect(list.getByText("Zero API", { exact: false }).querySelector(".mu")).toHaveAttribute("title", "Daily cap $0")
    expect(list.getByText("Five API", { exact: false }).querySelector(".mu")).not.toHaveAttribute("title")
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

  // Mid-month, as in the router's `tests/dashboard.rs`. The seeded API has spent $15.40 today and $182.60 this month.
  const now = "2027-02-14T10:00:00Z"
  const midnight = "2027-02-15T00:00:00.000Z"
  const firstOfMonth = "2027-03-01T00:00:00.000Z"
  afterEach(() => {
    vi.useRealTimers()
  })

  test.each([
    // A $0 cap never rolls over: Paused, with no reset time, even with a non-zero cap reached too.
    [{ daily_cap_usd: 0 }, "DAILY_SPEND_CAP", "Paused", null],
    [{ monthly_cap_usd: 0 }, "MONTHLY_SPEND_CAP", "Paused", null],
    [{ daily_cap_usd: 0, monthly_cap_usd: 100 }, "DAILY_SPEND_CAP", "Paused", null],
    // A reached non-zero cap is dated like the router: the later roll-over of the caps reached.
    [{ daily_cap_usd: 10 }, "DAILY_SPEND_CAP", "Spend cap reached", midnight],
    [{ monthly_cap_usd: 100 }, "MONTHLY_SPEND_CAP", "Spend cap reached", firstOfMonth],
    [{ daily_cap_usd: 10, monthly_cap_usd: 100 }, "DAILY_SPEND_CAP", "Spend cap reached", firstOfMonth],
  ] as const)("route preview at %o skips for %s, reads %s, resets at %s", async (caps, reason, plain, resets) => {
    vi.useFakeTimers({ toFake: ["Date"] })
    vi.setSystemTime(new Date(now))
    await seed(caps)
    const pv = await demoFetch<RoutePreview>("GET", "/api/route/preview?model=claude-opus-5-5")
    expect(pv.skipped.find((x) => x.target === "api:anthropic-api")).toMatchObject({ kind: "api", reason, plain_reason: plain, resets_at: resets })
  })

  test("a cap reset is dated only for a reached cap, from the current day", () => {
    const p = (caps: Partial<ApiProvider>, today: number, month: number) => provider({ ...caps, health: health({ ...caps, spend_today_usd: today, spend_month_usd: month }) })
    const t = Date.parse("2026-12-31T22:30:00Z")
    // New Year's Eve: both caps roll over at midnight.
    expect(capResetsAt(p({ daily_cap_usd: 5, monthly_cap_usd: 5 }, 5, 5), "DAILY_SPEND_CAP", t)).toBe("2027-01-01T00:00:00.000Z")
    expect(capResetsAt(p({ daily_cap_usd: 5, monthly_cap_usd: 5 }, 5, 5), "MONTHLY_SPEND_CAP", t)).toBe("2027-01-01T00:00:00.000Z")
    // A named cap the recorded spend hasn't reached, a cap that isn't set, or another skip: no time.
    expect(capResetsAt(p({ daily_cap_usd: 5, monthly_cap_usd: 50 }, 2, 60), "DAILY_SPEND_CAP", t)).toBeNull()
    expect(capResetsAt(p({ daily_cap_usd: 5 }, 5, 60), "MONTHLY_SPEND_CAP", t)).toBeNull()
    expect(capResetsAt(p({ daily_cap_usd: 5 }, 5, 5), "BREAKER_OPEN", t)).toBeNull()
    expect(capResetsAt(undefined, "DAILY_SPEND_CAP", t)).toBeNull()
  })
})

describe("demo dates a skipped account like the router", () => {
  const now = Date.parse("2027-02-14T10:00:00Z")
  const iso = (h: number) => new Date(now + h * 3_600_000).toISOString()
  const b = (key: string, used: number, inH: number | null, over: Partial<QuotaBucket> = {}): QuotaBucket => ({
    key,
    used_pct: used,
    resets_at: inH === null ? null : iso(inH),
    allowance_of_weekly: null,
    independent: false,
    eligible: true,
    ineligible_reason: null,
    ...over,
  })
  const lock = (inH: number): Account["lock"] => ({ kind: "hard", rejected_at: iso(-1), until: iso(inH), reason: "Quota exhausted" })
  const acct = (buckets: QuotaBucket[], l: Account["lock"] = null) => ({ buckets, lock: l })

  test("the latest reset of every spent window", () => {
    expect(accountRetryAt(acct([b("five_hour", 100, 2), b("seven_day", 40, 90)]), "gpt-6-astra", now, null)).toBe(iso(2))
    expect(accountRetryAt(acct([b("five_hour", 100, 2), b("seven_day", 100, 90)]), "gpt-6-astra", now, null)).toBe(iso(90))
    expect(accountRetryAt(acct([b("seven_day", 100, 30), b("spend_cap", 100, 200)]), "gpt-6-astra", now, null)).toBe(iso(200))
  })

  test("a lock outlasting the reset wins; a lock alone dates by its end", () => {
    expect(accountRetryAt(acct([b("five_hour", 100, 2), b("seven_day", 40, 90)], lock(3)), "gpt-6-astra", now, null)).toBe(iso(3))
    expect(accountRetryAt(acct([b("five_hour", 100, 4)], lock(3)), "gpt-6-astra", now, null)).toBe(iso(4))
    expect(accountRetryAt(acct([b("five_hour", 20, 4)], lock(3)), "gpt-6-astra", now, null)).toBe(iso(3))
  })

  test("only the model's own family counts on a family account", () => {
    const fam = [b("family_five_hour:gemini", 100, 1), b("family_seven_day:gemini", 100, 50), b("family_five_hour:claude_gpt", 100, 3), b("family_seven_day:claude_gpt", 40, 90)]
    expect(accountRetryAt(acct(fam), "gemini-3-pro", now, null)).toBe(iso(50))
    expect(accountRetryAt(acct(fam), "claude-opus-5-5", now, null)).toBe(iso(3))
  })

  test("no time when a spent window has no reset, or the plan doesn't serve the model", () => {
    expect(accountRetryAt(acct([b("five_hour", 100, 2), b("seven_day", 100, null)], lock(3)), "gpt-6-astra", now, iso(2))).toBeNull()
    expect(accountRetryAt(acct([b("family_seven_day:gemini", 100, 50, { eligible: false, ineligible_reason: "INELIGIBLE:GEMINI" })]), "gemini-3-pro", now, iso(50))).toBeNull()
  })

  test("a window whose reset has passed is fresh again", () => {
    expect(accountRetryAt(acct([b("five_hour", 100, -1), b("seven_day", 100, 30)]), "gpt-6-astra", now, null)).toBe(iso(30))
  })

  test("route preview dates a spent family window by its own reset", async () => {
    const { accounts } = await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
    const reset = (id: string, key: string) => accounts.find((a) => a.id === id)?.buckets.find((x) => x.key === key)?.resets_at ?? null
    const pv = await demoFetch<RoutePreview>("GET", "/api/route/preview?model=gemini-4-neon")
    const skipAt = (id: string) => pv.skipped.find((x) => x.target === `acct:${id}`)?.resets_at ?? null
    for (const [id, key] of [["ag-ultra-5", "family_five_hour:gemini"], ["ag-ultra-7", "family_seven_day:gemini"]] as const) {
      expect(reset(id, key)).not.toBeNull()
      expect(Date.parse(skipAt(id) ?? "")).toBe(Date.parse(reset(id, key)!))
    }
  })
})

describe("demo dates an open API breaker like the router", () => {
  const now = Date.parse("2027-02-14T10:00:00Z")
  const iso = (h: number) => new Date(now + h * 3_600_000).toISOString()
  const mb = (over: Partial<ModelBreakerHealth> = {}): ModelBreakerHealth => ({ model: "astra-prod", breaker: "open", open_until: iso(0.25), consecutive_failures: 5, probe_in_flight: false, ...over })
  const p = (b: ModelBreakerHealth, caps: Partial<ApiProvider> = {}) =>
    provider({ ...caps, model_aliases: { astra: "astra-prod" }, health: health({ ...caps, breaker: b.breaker, open_until: b.open_until, model_breakers: [b] }) })

  test("an open breaker on the route's upstream model is dated by its end", () => {
    expect(breakerResetsAt(p(mb()), "astra", "BREAKER_OPEN", now)).toBe(iso(0.25))
    // The breaker is per upstream model: the upstream name matches too, another model's breaker never does.
    expect(breakerResetsAt(p(mb()), "astra-prod", "BREAKER_OPEN", now)).toBe(iso(0.25))
    expect(breakerResetsAt(p(mb({ model: "other" })), "astra", "BREAKER_OPEN", now)).toBeNull()
  })

  test("no time for a half-open, already-due or endless breaker, or another skip", () => {
    expect(breakerResetsAt(p(mb({ breaker: "half_open", probe_in_flight: true })), "astra", "BREAKER_OPEN", now)).toBeNull()
    expect(breakerResetsAt(p(mb({ open_until: iso(-0.1) })), "astra", "BREAKER_OPEN", now)).toBeNull()
    expect(breakerResetsAt(p(mb({ open_until: null })), "astra", "BREAKER_OPEN", now)).toBeNull()
    expect(breakerResetsAt(p(mb()), "astra", "DAILY_SPEND_CAP", now)).toBeNull()
    expect(breakerResetsAt(undefined, "astra", "BREAKER_OPEN", now)).toBeNull()
  })

  // The seeded Azure OpenAI API has an open breaker on gpt-6-astra-prod, the upstream of gpt-6-astra.
  const base = { name: "Azure OpenAI", dialect: "openai_chat", base_url: "https://router-east.openai.azure.com", api_keys: [], model_aliases: { "gpt-6-astra": "gpt-6-astra-prod" } }
  const seed = (caps: Partial<ApiProvider>) => demoFetch("PUT", "/api/providers/azure-openai", { ...base, daily_cap_usd: 20, monthly_cap_usd: 200, ...caps })
  afterEach(() => seed({}))

  test("route preview dates the seeded Circuit open skip at the breaker's open_until", async () => {
    const { providers } = await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")
    const until = providers.find((x) => x.id === "azure-openai")?.health?.model_breakers?.find((b) => b.model === "gpt-6-astra-prod")?.open_until
    expect(until).toBeTruthy()
    const pv = await demoFetch<RoutePreview>("GET", "/api/route/preview?model=gpt-6-astra")
    expect(pv.skipped.find((x) => x.target === "api:azure-openai")).toMatchObject({ kind: "api", reason: "BREAKER_OPEN", plain_reason: "Circuit open", resets_at: until })
    // next_up shares the preview builder.
    const ov = await demoFetch<{ next_up: RoutePreview[] }>("GET", "/api/overview")
    expect(ov.next_up.find((n) => n.model === "gpt-6-astra")!.skipped.find((x) => x.target === "api:azure-openai")?.resets_at).toBe(until)
  })

  test("a $0 cap is checked before the breaker: Paused, with no reset time", async () => {
    await seed({ daily_cap_usd: 0 })
    const pv = await demoFetch<RoutePreview>("GET", "/api/route/preview?model=gpt-6-astra")
    expect(pv.skipped.find((x) => x.target === "api:azure-openai")).toMatchObject({ kind: "api", reason: "DAILY_SPEND_CAP", plain_reason: "Paused", resets_at: null })
  })
})
