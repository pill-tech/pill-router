import { cleanup, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiProvider, Pricing, RouteTier } from "../api/types"
import { STRATEGIES, strategyName } from "../lib/format"
import { Accounts, NO_PRICING, balanceBody, balanceOf } from "../views/Accounts"
import { strategyItems } from "../views/Routes"
import { stubFetchWithDemo, type Call } from "./fetch-demo"

const JARGON = /\b(ACP|SSE|SQLite|TOML|PKCE|CSRF|SSRF|mutex)\b/

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

describe("Custom APIs tier strategy picker", () => {
  const apiTier: RouteTier = { name: null, strategy: "strict_priority", target: { kind: "api_provider_pool", providers: ["openrouter"] } }
  const subTier: RouteTier = { name: null, strategy: "optimal_default", target: { kind: "subscription_pool", provider: "claude_code", accounts: [] } }

  test("offers every strategy an API pool orders by, in the router's order", () => {
    expect(strategyItems(apiTier)).toEqual([
      { value: "optimal_default", label: "Optimal default" },
      { value: "least_active_sessions", label: "Least active sessions" },
      { value: "strict_priority", label: "Strict priority" },
      { value: "weighted_lb", label: "Weighted" },
      { value: "lowest_latency_ewma", label: "Lowest latency" },
      { value: "lowest_cost", label: "Lowest cost" },
    ])
    const order = strategyItems(apiTier).map((i) => STRATEGIES.indexOf(i.value))
    expect(order).toEqual([...order].sort((a, b) => a - b))
  })

  test("subscription tiers still offer every strategy", () => {
    expect(strategyItems(subTier).map((i) => i.value)).toEqual(STRATEGIES)
    for (const s of STRATEGIES) expect(strategyName[s]).not.toMatch(JARGON)
  })
})

describe("Custom API load balancing fields", () => {
  const priced: Pricing = { input_per_mtok: 3, output_per_mtok: 15, cache_read_per_mtok: 0.3, cache_write_per_mtok: 3.75, per_image: 0.04 }
  const saved = { id: "x", weight: 4, priority: 2, pricing: priced } as unknown as ApiProvider

  test("an untouched form sends nothing, so saved values stay", () => {
    expect(balanceBody(saved, balanceOf(saved))).toEqual({})
    expect(balanceBody(null, balanceOf(null))).toEqual({})
    // A router that doesn't report prices yet: empty means unchanged.
    const old = { id: "x", weight: 1, priority: 0 } as unknown as ApiProvider
    expect(balanceBody(old, balanceOf(old))).toEqual({})
  })

  test("only changed fields are sent", () => {
    expect(balanceBody(saved, { ...balanceOf(saved), priority: -1 })).toEqual({ priority: -1 })
    expect(balanceBody(saved, { ...balanceOf(saved), weight: 9 })).toEqual({ weight: 9 })
  })

  test("a changed price keeps the other saved prices", () => {
    expect(balanceBody(saved, { ...balanceOf(saved), output: 12 })).toEqual({ pricing: { ...priced, output_per_mtok: 12 } })
    expect(balanceBody(null, { ...balanceOf(null), input: 1.5 })).toEqual({ pricing: { ...NO_PRICING, input_per_mtok: 1.5 } })
  })

  test("an emptied field goes back to its default", () => {
    expect(balanceBody(saved, { priority: null, weight: null, input: null, output: null })).toEqual({
      priority: 0,
      weight: 1,
      pricing: { ...priced, input_per_mtok: 0, output_per_mtok: 0 },
    })
  })

  test("weight stays at least 1 and whole numbers stay whole", () => {
    expect(balanceBody(null, { ...balanceOf(null), weight: 0 })).toEqual({})
    expect(balanceBody(null, { ...balanceOf(null), weight: 2.7, priority: 1.9 })).toEqual({ weight: 2, priority: 1 })
    expect(balanceBody(null, { ...balanceOf(null), input: -4 })).toEqual({})
  })
})

describe("Custom API drawer saves", () => {
  let calls: Call[]
  const lastPut = () => calls.filter((c) => c.method === "PUT" && c.url === "/api/providers/anthropic-api").at(-1)!.body as Record<string, unknown>
  const savedProvider = async () =>
    (await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")).providers.find((p) => p.id === "anthropic-api")!

  async function openEdit() {
    const user = userEvent.setup()
    render(<Accounts />)
    await screen.findByText("Anthropic API")
    await user.click(screen.getByRole("button", { name: "Edit Anthropic API" }))
    return { user, dlg: await screen.findByRole("dialog") }
  }

  test("saving untouched keeps weight, priority and prices", async () => {
    const base = { name: "Anthropic API", dialect: "anthropic_messages", base_url: "https://api.anthropic.com", api_keys: [], model_aliases: {} }
    await demoFetch("PUT", "/api/providers/anthropic-api", { ...base, weight: 3, priority: 5, pricing: { input_per_mtok: 3, output_per_mtok: 15, cache_read_per_mtok: 0.3 } })
    calls = stubFetchWithDemo()
    const { user, dlg } = await openEdit()
    expect((within(dlg).getByLabelText("Priority") as HTMLInputElement).value).toBe("5")
    expect((within(dlg).getByLabelText("Weight") as HTMLInputElement).value).toBe("3")
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true))
    const body = lastPut()
    expect("weight" in body).toBe(false)
    expect("priority" in body).toBe(false)
    expect("pricing" in body).toBe(false)
    const p = await savedProvider()
    expect(p.weight).toBe(3)
    expect(p.priority).toBe(5)
    expect(p.pricing).toMatchObject({ input_per_mtok: 3, output_per_mtok: 15, cache_read_per_mtok: 0.3 })
  })

  test("changing priority and a price sends just those, keeping the other prices", async () => {
    calls = stubFetchWithDemo()
    const { user, dlg } = await openEdit()
    await user.clear(within(dlg).getByLabelText("Priority"))
    await user.type(within(dlg).getByLabelText("Priority"), "1")
    await user.clear(within(dlg).getByLabelText("Output price, USD per 1M tokens"))
    await user.type(within(dlg).getByLabelText("Output price, USD per 1M tokens"), "12")
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true))
    const body = lastPut()
    expect(body.priority).toBe(1)
    expect("weight" in body).toBe(false)
    expect(body.pricing).toEqual({ input_per_mtok: 3, output_per_mtok: 12, cache_read_per_mtok: 0.3, cache_write_per_mtok: 0, per_image: 0 })
    const p = await savedProvider()
    expect(p.priority).toBe(1)
    expect(p.weight).toBe(3)
  })

  test("the drawer's new labels are plain English", async () => {
    calls = stubFetchWithDemo()
    const { dlg } = await openEdit()
    for (const label of ["Priority", "Weight", "Input price, USD per 1M tokens", "Output price, USD per 1M tokens"]) {
      expect(within(dlg).getByLabelText(label)).toBeTruthy()
      expect(label).not.toMatch(JARGON)
    }
  })

  test("the demo refuses a zero weight like the router", async () => {
    const base = { name: "Anthropic API", dialect: "anthropic_messages", base_url: "https://api.anthropic.com", api_keys: [], model_aliases: {} }
    await expect(demoFetch("PUT", "/api/providers/anthropic-api", { ...base, weight: 0 })).rejects.toThrow(/weight must be > 0/)
  })
})
