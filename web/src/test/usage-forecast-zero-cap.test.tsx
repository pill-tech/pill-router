import { cleanup, render, screen, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiProvider, DetailedForecast } from "../api/types"
import { Forecast } from "../views/Forecast"
import { Usage } from "../views/Usage"
import { stubFetchWithDemo } from "./fetch-demo"

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

type Caps = { daily_cap_usd: number | null; monthly_cap_usd: number | null }

/** Three APIs: no cap, a $0 cap and a $20/$400 cap, each with some spend today. */
async function threeProviders(zero: Caps): Promise<ApiProvider[]> {
  const { providers } = await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")
  const tmpl = providers[0]!
  const health = { ...tmpl.health!, skip_reason: null, spend_today_usd: 5, spend_month_usd: 40 }
  const make = (id: string, name: string, caps: Caps): ApiProvider => ({ ...tmpl, id, name, enabled: true, health, ...caps })
  return [make("none", "No Cap API", { daily_cap_usd: null, monthly_cap_usd: null }), make("zero", "Zero Cap API", zero), make("some", "Capped API", { daily_cap_usd: 20, monthly_cap_usd: 400 })]
}

describe("Usage: API spend with a $0 cap", () => {
  async function rowsFor(zero: Caps) {
    stubFetchWithDemo({ "GET /api/providers": { providers: await threeProviders(zero) } })
    render(<Usage />)
    const row = async (name: string) => (await screen.findByText(name)).closest(".cap-row") as HTMLElement
    return { none: await row("No Cap API"), zero: await row("Zero Cap API"), some: await row("Capped API") }
  }

  test("null reads No daily cap, $0 reads Paused with no bar, >$0 draws the bar", async () => {
    const r = await rowsFor({ daily_cap_usd: 0, monthly_cap_usd: null })

    expect(within(r.none).getByText("No daily cap")).toBeInTheDocument()
    expect(within(r.none).queryByText("Paused")).toBeNull()

    const tag = within(r.zero).getByText("Paused")
    expect(tag).toHaveClass("tag", "tag-mu")
    expect(tag).toHaveAttribute("title", "Daily cap $0")
    expect(within(r.zero).queryByText("No daily cap")).toBeNull()
    expect(r.zero.querySelector(".bar")).toBeNull()
    expect(r.zero).toHaveTextContent("$5.00 of $0")

    expect(within(r.some).queryByText("Paused")).toBeNull()
    expect(within(r.some).queryByText("No daily cap")).toBeNull()
    expect(within(r.some).getByLabelText("25% of daily cap")).toBeInTheDocument()
  })

  test("a $0 monthly cap with no daily cap reads Paused, not No daily cap", async () => {
    const r = await rowsFor({ daily_cap_usd: null, monthly_cap_usd: 0 })
    const tag = within(r.zero).getByText("Paused")
    expect(tag).toHaveAttribute("title", "Monthly cap $0")
    expect(within(r.zero).queryByText("No daily cap")).toBeNull()
    expect(r.zero).toHaveTextContent("$40.00 of $0 this month")
  })

  test("a $0 monthly cap beside a non-zero daily cap reads Paused in place of the daily bar", async () => {
    const r = await rowsFor({ daily_cap_usd: 20, monthly_cap_usd: 0 })
    expect(within(r.zero).getByText("Paused")).toHaveAttribute("title", "Monthly cap $0")
    expect(within(r.zero).queryByLabelText(/of daily cap/)).toBeNull()
  })

  test("both caps at $0 name both in the hover text", async () => {
    const r = await rowsFor({ daily_cap_usd: 0, monthly_cap_usd: 0 })
    expect(within(r.zero).getAllByText("Paused")).toHaveLength(1)
    expect(within(r.zero).getByText("Paused")).toHaveAttribute("title", "Daily cap $0 · Monthly cap $0")
  })
})

describe("Forecast: Paid API with a $0 cap", () => {
  async function paidRows(zero: Caps) {
    const base = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=168")
    const spend = (id: string, name: string, caps: Caps) => ({ id, name, ...caps, spent_24h_usd: 6, spent_30d_usd: 60, spent_today_usd: 5, spent_month_usd: 40 })
    const providers = [spend("none", "No Cap API", { daily_cap_usd: null, monthly_cap_usd: null }), spend("zero", "Zero Cap API", zero), spend("some", "Capped API", { daily_cap_usd: 20, monthly_cap_usd: 400 })]
    stubFetchWithDemo({ "GET /api/forecast": { ...base, paid_api: { ...base.paid_api, providers } } })
    const user = userEvent.setup()
    render(<Forecast />)
    await user.click(await screen.findByRole("tab", { name: "Paid API" }))
    const row = async (name: string) => (await screen.findByText(name)).closest(".paid-row") as HTMLElement
    /** The row's [Today, This month] cells. */
    const cells = (r: HTMLElement): [HTMLElement, HTMLElement] => {
      const [today, month] = Array.from(r.querySelectorAll<HTMLElement>(".paid-bar"))
      expect(today).toBeDefined()
      expect(month).toBeDefined()
      return [today!, month!]
    }
    return { none: cells(await row("No Cap API")), zero: cells(await row("Zero Cap API")), some: cells(await row("Capped API")) }
  }

  test("null reads no cap, $0 reads Paused in place of an empty bar, >$0 draws the bar", async () => {
    const r = await paidRows({ daily_cap_usd: 0, monthly_cap_usd: null })

    expect(r.none[0]).toHaveTextContent("$5.00 · no cap")
    expect(within(r.none[0]).queryByText("Paused")).toBeNull()

    const [today, month] = r.zero
    const tag = within(today).getByText("Paused")
    expect(tag).toHaveClass("tag", "tag-mu")
    expect(tag).toHaveAttribute("title", "Daily cap $0")
    expect(within(today).queryByLabelText(/of daily cap/)).toBeNull()
    expect(today.querySelector(".bar")).toBeNull()
    expect(today).toHaveTextContent("$5.00 of $0")
    // The other, unset cap keeps its own reading.
    expect(month).toHaveTextContent("$40.00 · no cap")
    expect(within(month).queryByText("Paused")).toBeNull()

    expect(within(r.some[0]).queryByText("Paused")).toBeNull()
    expect(within(r.some[0]).getByLabelText("25% of daily cap")).toBeInTheDocument()
    expect(within(r.some[1]).getByLabelText("10% of monthly cap")).toBeInTheDocument()
  })

  test("a $0 monthly cap reads Paused in the month cell; a non-zero daily cap keeps its bar", async () => {
    const r = await paidRows({ daily_cap_usd: 20, monthly_cap_usd: 0 })
    const [today, month] = r.zero
    expect(within(month).getByText("Paused")).toHaveAttribute("title", "Monthly cap $0")
    expect(within(month).queryByLabelText(/of monthly cap/)).toBeNull()
    expect(month).toHaveTextContent("$40.00 of $0")
    expect(within(today).getByLabelText("25% of daily cap")).toBeInTheDocument()
  })

  test("a $0 monthly cap with no daily cap reads Paused in the month cell; the day cell reads no cap", async () => {
    const r = await paidRows({ daily_cap_usd: null, monthly_cap_usd: 0 })
    const [today, month] = r.zero
    expect(within(month).getByText("Paused")).toHaveAttribute("title", "Monthly cap $0")
    expect(month.querySelector(".bar")).toBeNull()
    expect(month).toHaveTextContent("$40.00 of $0")
    expect(today).toHaveTextContent("$5.00 · no cap")
    expect(within(today).queryByText("Paused")).toBeNull()
  })

  test("both caps at $0 read Paused once per cell, each titled with its own cap", async () => {
    const r = await paidRows({ daily_cap_usd: 0, monthly_cap_usd: 0 })
    const [today, month] = r.zero
    expect(within(today).getAllByText("Paused")).toHaveLength(1)
    expect(within(month).getAllByText("Paused")).toHaveLength(1)
    expect(within(today).getByText("Paused")).toHaveAttribute("title", "Daily cap $0")
    expect(within(month).getByText("Paused")).toHaveAttribute("title", "Monthly cap $0")
    expect(today.querySelector(".bar")).toBeNull()
    expect(month.querySelector(".bar")).toBeNull()
  })
})
