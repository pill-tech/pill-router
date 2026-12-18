import { cleanup, render } from "@testing-library/react"
import { afterEach, describe, expect, test } from "vitest"
import type { ApiProvider, ProviderHealth } from "../api/types"
import { capText } from "../lib/format"
import { ProviderRow } from "../views/Accounts"

afterEach(cleanup)

type Caps = Pick<ApiProvider, "daily_cap_usd" | "monthly_cap_usd">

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

/** An API with these caps; `spend` today gives it live health, left out it has none yet. */
const provider = (caps: Caps, spend?: number): ApiProvider => ({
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
  ...(spend === undefined ? {} : { health: health({ ...caps, spend_today_usd: spend }) }),
})

function spendCell(p: ApiProvider) {
  const { container } = render(<ProviderRow p={p} onEdit={() => {}} />)
  const c2 = container.querySelector<HTMLElement>(".c2.fig")!
  const cap = c2.querySelector<HTMLElement>(":scope > span")!
  return { container, c2, cap, line1: c2.firstChild!.textContent }
}

const LINE2 = [
  [{ daily_cap_usd: 20, monthly_cap_usd: null }, "$20 daily cap"],
  [{ daily_cap_usd: null, monthly_cap_usd: 150 }, "$150 monthly cap"],
  [{ daily_cap_usd: 40, monthly_cap_usd: 600 }, "$40 daily · $600 monthly"],
  [{ daily_cap_usd: null, monthly_cap_usd: null }, "No cap"],
  [{ daily_cap_usd: 0, monthly_cap_usd: null }, "$0 daily cap"],
  [{ daily_cap_usd: null, monthly_cap_usd: 0 }, "$0 monthly cap"],
  [{ daily_cap_usd: 20, monthly_cap_usd: 0 }, "$20 daily · $0 monthly"],
  [{ daily_cap_usd: 0.3, monthly_cap_usd: 1500.5 }, "$0.30 daily · $1,500.50 monthly"],
] as const

describe("Accounts › API row Spend cell: today's spend over the caps", () => {
  test.each(LINE2)("%o reads %s under today's spend", (caps, text) => {
    const { cap, line1 } = spendCell(provider(caps, 15.4))
    expect(line1).toBe("$15.40 today")
    expect(cap.textContent).toBe(text)
    expect(cap.textContent).toBe(capText(caps))
  })

  test("no health yet reads $0.00 today", () => {
    expect(spendCell(provider({ daily_cap_usd: 20, monthly_cap_usd: null })).line1).toBe("$0.00 today")
  })

  test("a monthly-only cap no longer reads no cap", () => {
    const { c2 } = spendCell(provider({ daily_cap_usd: null, monthly_cap_usd: 150 }, 4.2))
    expect(c2.textContent).not.toMatch(/no cap/i)
    expect(c2.textContent).toBe("$4.20 today$150 monthly cap")
  })

  test.each([
    [{ daily_cap_usd: 0, monthly_cap_usd: null }, "$0 daily cap"],
    [{ daily_cap_usd: null, monthly_cap_usd: 0 }, "$0 monthly cap"],
    [{ daily_cap_usd: 20, monthly_cap_usd: 0 }, "$20 daily · $0 monthly"],
  ] as const)("%o keeps one muted Paused tag beside %s", (caps, text) => {
    const { container, cap } = spendCell(provider(caps))
    expect(cap.textContent).toBe(text)
    const tags = [...container.querySelectorAll(".c3 .tag")]
    expect(tags.map((t) => t.textContent)).toEqual(["Paused"])
    expect(tags[0]).toHaveClass("tag", "tag-mu")
    expect(container.querySelector(".tag-crit, .dot, [class*='signal']")).toBeNull()
  })

  test("both caps render two nowrap tokens, the separator ending the first", () => {
    const caps = { daily_cap_usd: 40, monthly_cap_usd: 600 }
    const { cap } = spendCell(provider(caps, 15.4))
    const toks = [...cap.querySelectorAll(".cap-tok")]
    expect(toks.map((t) => t.textContent)).toEqual(["$40 daily ·", "$600 monthly"])
    expect(cap.textContent).toBe(capText(caps))
  })

  test.each(LINE2.filter(([c]) => c.daily_cap_usd === null || c.monthly_cap_usd === null))("%o renders one token", (caps, text) => {
    const toks = [...spendCell(provider(caps)).cap.querySelectorAll(".cap-tok")]
    expect(toks.map((t) => t.textContent)).toEqual([text])
  })
})
