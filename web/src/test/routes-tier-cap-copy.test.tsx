import { cleanup, render } from "@testing-library/react"
import { afterEach, describe, expect, test } from "vitest"
import type { Account, ApiProvider, ProviderHealth, RouteTier } from "../api/types"
import { capParts, capText } from "../lib/format"
import { TierMembers } from "../views/Routes"

afterEach(cleanup)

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

type Caps = Pick<ApiProvider, "daily_cap_usd" | "monthly_cap_usd">

/** An API with these caps; skipped for `skip_reason` when one is given. */
const provider = (caps: Caps, skip_reason: string | null = null): ApiProvider => ({
  id: "usdc",
  name: "Prepaid API",
  dialect: "openai_chat",
  base_url: "https://api.example.com/v1",
  enabled: true,
  headers: {},
  model_aliases: {},
  weight: 1,
  priority: 0,
  keys: [],
  ...caps,
  health: health({ ...caps, available: skip_reason === null, skip_reason }),
})

const tier: RouteTier = { strategy: "optimal_default", target: { kind: "api_provider_pool", providers: ["usdc"] } }

const subTier: RouteTier = { strategy: "optimal_default", target: { kind: "subscription_pool", provider: "claude_code", accounts: [] } }

/** A live Claude Code account with 60% of its week left. */
const liveAccount: Account = {
  id: "a1",
  provider: "claude_code",
  label: "Alpha",
  plan_tier: "pro",
  enabled: true,
  http_oauth_enabled: false,
  http_oauth_supported: true,
  status: "active",
  needs_signin: false,
  validation_required: false,
  expiring_soon: false,
  last_error: null,
  last_checked_at: null,
  credential_expires_at: null,
  buckets: [{ key: "seven_day", used_pct: 40, resets_at: null, eligible: true, ineligible_reason: null }],
  lock: null,
  active_sessions: 0,
  grants: [],
}

function memberRow(p: ApiProvider) {
  const { container } = render(<TierMembers tier={tier} model="model-a" accounts={[]} providers={[p]} />)
  const row = container.querySelector(".m")!
  return { row, status: row.querySelector(".r")!, cap: row.querySelector(".mu")! }
}

describe("Routes tier rows: the cap cell names daily, monthly, both or none", () => {
  test.each([
    ["daily only", { daily_cap_usd: 20, monthly_cap_usd: null }, "$20 daily cap"],
    ["monthly only", { daily_cap_usd: null, monthly_cap_usd: 150 }, "$150 monthly cap"],
    ["both", { daily_cap_usd: 20, monthly_cap_usd: 150 }, "$20 daily · $150 monthly"],
    ["both, with cents", { daily_cap_usd: 0.3, monthly_cap_usd: 1500.5 }, "$0.30 daily · $1,500.50 monthly"],
    ["neither", { daily_cap_usd: null, monthly_cap_usd: null }, "No cap"],
  ] as const)("%s at %o reads %s", (_, caps, text) => {
    const { row, cap } = memberRow(provider(caps))
    expect(row).toHaveClass("m", "m-api")
    expect(row).not.toHaveClass("off")
    expect(cap.textContent).toBe(text)
  })

  test("a monthly-only cap never reads No cap", () => {
    expect(memberRow(provider({ daily_cap_usd: null, monthly_cap_usd: 150 })).row.textContent).not.toContain("No cap")
  })

  test("a $0 monthly cap reads $0 monthly cap beside Paused", () => {
    const { row, status, cap } = memberRow(provider({ daily_cap_usd: null, monthly_cap_usd: 0 }, "MONTHLY_SPEND_CAP"))
    expect(cap.textContent).toBe("$0 monthly cap")
    expect(status.textContent).toBe("Paused")
    expect(status).toHaveAttribute("title", "Monthly cap $0")
    expect(row).toHaveClass("m", "m-api", "off")
    expect(row.querySelector(".tag-crit, .dot, [class*='signal']")).toBeNull()
  })

  test("a reached monthly cap reads its amount beside Monthly cap reached", () => {
    const { status, cap } = memberRow(provider({ daily_cap_usd: null, monthly_cap_usd: 150 }, "MONTHLY_SPEND_CAP"))
    expect(cap.textContent).toBe("$150 monthly cap")
    expect(status.textContent).toBe("Monthly cap reached")
  })

  test("a provider the tier names but the config lacks reads No cap beside Missing", () => {
    const { container } = render(<TierMembers tier={tier} model="model-a" accounts={[]} providers={[]} />)
    const row = container.querySelector(".m")!
    expect(row.querySelector(".mu")!.textContent).toBe("No cap")
    expect(row.querySelector(".r")!.textContent).toBe("Missing")
  })

  test("subscription rows keep the plain .m grid", () => {
    const { container } = render(<TierMembers tier={subTier} model="model-a" accounts={[liveAccount]} providers={[]} />)
    const rows = container.querySelectorAll(".m")
    expect(rows).toHaveLength(1)
    const row = rows[0]!
    expect(row).toHaveClass("m")
    expect(row).not.toHaveClass("m-api")
    expect(row).not.toHaveClass("off")
    expect(row.querySelector(".bar")).not.toBeNull()
    expect(row.querySelector(".r")!.textContent).toBe("60% left")
  })

  test("a subscription tier with no accounts keeps the plain .m placeholder", () => {
    const { container } = render(<TierMembers tier={subTier} model="model-a" accounts={[]} providers={[]} />)
    expect(container.querySelector(".m-api")).toBeNull()
    expect(container.querySelector(".m")!.textContent).toBe("No Claude Code accounts yet")
  })
})

describe("Routes tier rows: a healthy API's status names today's spend", () => {
  const live = (spend: number): ApiProvider => {
    const p = provider({ daily_cap_usd: 40, monthly_cap_usd: 600 })
    return { ...p, health: { ...p.health!, spend_today_usd: spend } }
  }

  test.each([
    [15.4, "$15.40 today"],
    [0, "$0.00 today"],
    [1500.4, "$1,500 today"],
  ] as const)("%s spent reads %s", (spend, text) => {
    const { row, status } = memberRow(live(spend))
    expect(row).not.toHaveClass("off")
    expect(status.textContent).toBe(text)
  })

  test.each([
    ["DAILY_SPEND_CAP", { daily_cap_usd: 0, monthly_cap_usd: null }, "Paused"],
    ["DAILY_SPEND_CAP", { daily_cap_usd: 20, monthly_cap_usd: null }, "Daily cap reached"],
    ["MONTHLY_SPEND_CAP", { daily_cap_usd: null, monthly_cap_usd: 150 }, "Monthly cap reached"],
  ] as const)("a %s skip at %o still reads %s", (code, caps, text) => {
    expect(memberRow(provider(caps, code)).status.textContent).toBe(text)
  })

  test("an open model breaker still reads Breaker open", () => {
    const p = provider({ daily_cap_usd: 20, monthly_cap_usd: null })
    const open = { ...p, health: { ...p.health!, model_breakers: [{ model: "model-a", breaker: "open" as const, open_until: null, consecutive_failures: 3, probe_in_flight: false }] } }
    expect(memberRow(open).status.textContent).toBe("Breaker open")
  })

  test("a provider the config lacks still reads Missing", () => {
    const { container } = render(<TierMembers tier={tier} model="model-a" accounts={[]} providers={[]} />)
    expect(container.querySelector(".r")!.textContent).toBe("Missing")
  })
})

describe("Routes tier rows: only the spend label is held to one line", () => {
  const open = (): ApiProvider => {
    const p = provider({ daily_cap_usd: 20, monthly_cap_usd: null })
    return { ...p, health: { ...p.health!, model_breakers: [{ model: "model-a", breaker: "open" as const, open_until: null, consecutive_failures: 3, probe_in_flight: false }] } }
  }

  test("a healthy API's spend status carries the spend class", () => {
    const { status } = memberRow(provider({ daily_cap_usd: 100, monthly_cap_usd: 1000 }))
    expect(status.textContent).toBe("$0.00 today")
    expect(status).toHaveClass("r", "spend")
  })

  test.each([
    ["Monthly cap reached", () => provider({ daily_cap_usd: 100, monthly_cap_usd: 1000 }, "MONTHLY_SPEND_CAP")],
    ["Daily cap reached", () => provider({ daily_cap_usd: 20, monthly_cap_usd: null }, "DAILY_SPEND_CAP")],
    ["Paused", () => provider({ daily_cap_usd: 0, monthly_cap_usd: null }, "DAILY_SPEND_CAP")],
    ["Breaker open", open],
  ] as const)("%s wraps like main: no spend class", (text, make) => {
    const { status } = memberRow(make())
    expect(status.textContent).toBe(text)
    expect(status).toHaveClass("r")
    expect(status).not.toHaveClass("spend")
  })

  test("Missing wraps like main: no spend class", () => {
    const { container } = render(<TierMembers tier={tier} model="model-a" accounts={[]} providers={[]} />)
    const status = container.querySelector(".m .r")!
    expect(status.textContent).toBe("Missing")
    expect(status).not.toHaveClass("spend")
  })
})

describe("capParts", () => {
  test.each([
    [{ daily_cap_usd: 40, monthly_cap_usd: 600 }, ["$40 daily", "$600 monthly"]],
    [{ daily_cap_usd: 20, monthly_cap_usd: null }, ["$20 daily cap"]],
    [{ daily_cap_usd: null, monthly_cap_usd: 150 }, ["$150 monthly cap"]],
    [{ daily_cap_usd: null, monthly_cap_usd: null }, ["No cap"]],
    [{ daily_cap_usd: 0, monthly_cap_usd: null }, ["$0 daily cap"]],
    [{ daily_cap_usd: null, monthly_cap_usd: 0 }, ["$0 monthly cap"]],
    [{ daily_cap_usd: 20, monthly_cap_usd: 0 }, ["$20 daily", "$0 monthly"]],
    [{ daily_cap_usd: 0.3, monthly_cap_usd: 1500.5 }, ["$0.30 daily", "$1,500.50 monthly"]],
  ] as const)("%o splits into %o, joined by capText", (caps, parts) => {
    expect(capParts(caps)).toEqual(parts)
    expect(capText(caps)).toBe(parts.join(" · "))
  })

  test("a missing provider is one No cap token", () => {
    expect(capParts(undefined)).toEqual(["No cap"])
  })
})

describe("capText", () => {
  test.each([
    [{ daily_cap_usd: 20, monthly_cap_usd: null }, "$20 daily cap"],
    [{ daily_cap_usd: null, monthly_cap_usd: 150 }, "$150 monthly cap"],
    [{ daily_cap_usd: 20, monthly_cap_usd: 150 }, "$20 daily · $150 monthly"],
    [{ daily_cap_usd: null, monthly_cap_usd: null }, "No cap"],
    [{ daily_cap_usd: 0, monthly_cap_usd: null }, "$0 daily cap"],
    [{ daily_cap_usd: null, monthly_cap_usd: 0 }, "$0 monthly cap"],
    [{ daily_cap_usd: 20, monthly_cap_usd: 0 }, "$20 daily · $0 monthly"],
    [{ daily_cap_usd: 0, monthly_cap_usd: 0 }, "$0 daily · $0 monthly"],
    [{ daily_cap_usd: -0, monthly_cap_usd: null }, "$0 daily cap"],
    [{ daily_cap_usd: null, monthly_cap_usd: -0 }, "$0 monthly cap"],
    [{ daily_cap_usd: 0.3, monthly_cap_usd: 1500.5 }, "$0.30 daily · $1,500.50 monthly"],
    [{ daily_cap_usd: 1500.5, monthly_cap_usd: 1500.5 }, "$1,500.50 daily · $1,500.50 monthly"],
  ] as const)("%o reads %s", (caps, text) => {
    expect(capText(caps)).toBe(text)
  })

  test("a missing provider reads No cap", () => {
    expect(capText(undefined)).toBe("No cap")
  })
})
