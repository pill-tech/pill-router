import { cleanup, render, screen, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiKeyRecord, ApiProvider, DetailedForecast, RouteTier } from "../api/types"
import { capUsd } from "../lib/format"
import { Access } from "../views/Access"
import { Accounts, ProviderRow } from "../views/Accounts"
import { Forecast } from "../views/Forecast"
import { TierMembers } from "../views/Routes"
import { Usage } from "../views/Usage"
import { stubFetchWithDemo, undoAtEnd } from "./fetch-demo"

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

/** Each cap and how it prints: cents under a dollar, whole dollars as before, $0 unchanged. */
const CASES = [
  [0.3, "$0.30"],
  [0.5, "$0.50"],
  [20, "$20"],
  [0, "$0"],
] as const

describe("capUsd", () => {
  test.each(CASES)("%s prints %s", (cap, text) => {
    expect(capUsd(cap)).toBe(text)
  })

  test.each([
    [0.01, "$0.01"],
    [0.49, "$0.49"],
    [12.5, "$12.50"],
    [150.25, "$150.25"],
    [1500, "$1,500"],
    [0.001, "$0.00"],
    [0.1 + 0.2, "$0.30"],
    [19.999999, "$20"],
    [20.000000000000004, "$20"],
    [0.999, "$1"],
    [-0, "$0"],
    [0.005, "$0.01"],
  ])("%s prints %s", (cap, text) => {
    expect(capUsd(cap)).toBe(text)
  })
})

async function apiWith(cap: number): Promise<ApiProvider> {
  const { providers } = await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")
  const tmpl = providers[0]!
  const health = { ...tmpl.health!, skip_reason: null, spend_today_usd: 5, spend_month_usd: 40 }
  return { ...tmpl, id: "capped", name: "Capped API", enabled: true, health, daily_cap_usd: cap, monthly_cap_usd: cap }
}

describe("Usage › API spend prints the cap with its cents", () => {
  test.each(CASES)("a %s cap reads %s, today and this month", async (cap, text) => {
    stubFetchWithDemo({ "GET /api/providers": { providers: [await apiWith(cap)] } })
    render(<Usage />)
    const row = (await screen.findByText("Capped API")).closest(".cap-row") as HTMLElement
    const fig = row.querySelector(".r.fig")!
    expect(fig).toHaveTextContent(`$5.00 of ${text}$40.00 of ${text} this month`)
    if (cap === 0) expect(within(row).getByText("Paused")).toBeInTheDocument()
    else expect(within(row).queryByText("Paused")).toBeNull()
  })
})

describe("Forecast › Paid API prints the cap with its cents", () => {
  test.each(CASES)("a %s cap reads %s in each cell", async (cap, text) => {
    const base = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=168")
    const providers = [{ id: "capped", name: "Capped API", daily_cap_usd: cap, monthly_cap_usd: cap, spent_24h_usd: 6, spent_30d_usd: 60, spent_today_usd: 5, spent_month_usd: 40 }]
    stubFetchWithDemo({ "GET /api/forecast": { ...base, paid_api: { ...base.paid_api, providers } } })
    const user = userEvent.setup()
    render(<Forecast />)
    await user.click(await screen.findByRole("tab", { name: "Paid API" }))
    const row = (await screen.findByText("Capped API")).closest(".paid-row") as HTMLElement
    const [today, month] = Array.from(row.querySelectorAll<HTMLElement>(".paid-bar"))
    expect(today!.querySelector(".num")!.textContent).toBe(`$5.00 of ${text}`)
    expect(month!.querySelector(".num")!.textContent).toBe(`$40.00 of ${text}`)
    expect(within(row).queryAllByText("Paused")).toHaveLength(cap === 0 ? 2 : 0)
  })
})

describe("Accounts › API row prints the cap with its cents", () => {
  test.each(CASES)("a %s daily and monthly cap reads %s daily and monthly", async (cap, text) => {
    const { container } = render(<ProviderRow p={await apiWith(cap)} onEdit={() => {}} />)
    expect(container.querySelector(".c2.fig span")!.textContent).toBe(`${text} daily · ${text} monthly`)
    expect(within(container).queryAllByText("Paused").length > 0).toBe(cap === 0)
  })
})

describe("Accounts › drawer keeps the cap's cents", () => {
  const base = { name: "Anthropic API", dialect: "anthropic_messages", base_url: "https://api.anthropic.com", api_keys: [], model_aliases: {} }

  test.each(CASES)("a %s cap fills both fields with it, unrounded", async (cap) => {
    undoAtEnd(() => demoFetch("PUT", "/api/providers/anthropic-api", { ...base, daily_cap_usd: null, monthly_cap_usd: null }))
    await demoFetch("PUT", "/api/providers/anthropic-api", { ...base, daily_cap_usd: cap, monthly_cap_usd: cap })
    stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Accounts />)
    await screen.findByText("Anthropic API")
    await user.click(screen.getByRole("button", { name: "Edit Anthropic API" }))
    const dlg = await screen.findByRole("dialog")
    for (const label of ["Daily cap, USD", "Monthly cap, USD"]) {
      expect((within(dlg).getByLabelText(label) as HTMLInputElement).value).toBe(String(cap))
    }
    expect(within(dlg).queryAllByText("Paused")).toHaveLength(cap === 0 ? 2 : 0)
  })
})

describe("Routes › tier rows print the cap with its cents", () => {
  const tier: RouteTier = { strategy: "optimal_default", target: { kind: "api_provider_pool", providers: ["capped"] } }

  test.each(CASES)("a %s daily and monthly cap reads %s on each", async (cap, text) => {
    const { container } = render(<TierMembers tier={tier} model="model-a" accounts={[]} providers={[await apiWith(cap)]} />)
    expect(container.querySelector(".m .mu")!.textContent).toBe(`${text} daily · ${text} monthly`)
  })
})

describe("Access › API key row prints its monthly cap with its cents", () => {
  test.each(CASES)("a %s cap reads of %s", async (cap, text) => {
    const now = new Date().toISOString()
    const key: ApiKeyRecord = {
      id: "k1",
      name: "Capped key",
      key_hint: "pr_…abcd",
      allowed_models: [],
      rate_limit_rpm: null,
      monthly_cap_usd: cap,
      spent_month: now.slice(0, 7),
      spent_usd: 0.12,
      expires_at: null,
      created_at: now,
    }
    stubFetchWithDemo({ "GET /api/auth/keys": { keys: [key] } })
    render(<Access />)
    const row = (await screen.findByText("Capped key")).closest(".key-row") as HTMLElement
    expect(row.querySelector(".opt.num")!.textContent).toBe(`$0.12 of ${text}`)
  })
})
