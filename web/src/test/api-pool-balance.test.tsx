import { cleanup, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiProvider, Pricing, RouteTier } from "../api/types"
import { STRATEGIES, strategyName } from "../lib/format"
import { Accounts, NO_PRICING, PRIORITY_MAX, PRIORITY_MIN, WEIGHT_MAX, balanceBody, balanceOf } from "../views/Accounts"
import { strategyItems } from "../views/Routes"
import { stubFetchWithDemo, type Call } from "./fetch-demo"

const JARGON = /\b(ACP|SSE|SQLite|TOML|PKCE|CSRF|SSRF|mutex)\b/
const TYPE_NAMES = /\b(i32|u32|integer|expected)\b/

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

  test("priority and weight stay inside the router's limits", () => {
    expect(balanceBody(null, { ...balanceOf(null), priority: 3_000_000_000 })).toEqual({ priority: PRIORITY_MAX })
    expect(balanceBody(null, { ...balanceOf(null), priority: -3_000_000_000 })).toEqual({ priority: PRIORITY_MIN })
    expect(balanceBody(null, { ...balanceOf(null), weight: 5_000_000_000 })).toEqual({ weight: WEIGHT_MAX })
    expect(balanceBody(null, { ...balanceOf(null), priority: PRIORITY_MIN, weight: WEIGHT_MAX })).toEqual({ priority: -2147483648, weight: 4294967295 })
  })

  test("prices are kept to six decimals, with no drift", () => {
    const body = balanceBody(null, { ...balanceOf(null), input: 0.07500000000000001, output: 0.00025 })
    expect(body.pricing?.input_per_mtok).toBe(0.075)
    expect(body.pricing?.output_per_mtok).toBe(0.00025)
    // A saved price finer than six decimals isn't resent when left alone.
    const fine = { id: "x", weight: 1, priority: 0, pricing: { ...NO_PRICING, input_per_mtok: 0.00000025 } } as unknown as ApiProvider
    expect(balanceBody(fine, balanceOf(fine))).toEqual({})
  })
})

describe("Custom API drawer saves", () => {
  let calls: Call[]
  const lastPut = () => calls.filter((c) => c.method === "PUT" && c.url === "/api/providers/anthropic-api").at(-1)!.body as Record<string, unknown>
  const savedProvider = async () =>
    (await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")).providers.find((p) => p.id === "anthropic-api")!

  const base = { name: "Anthropic API", dialect: "anthropic_messages", base_url: "https://api.anthropic.com", api_keys: [], model_aliases: {} }
  const seed = (fields: Record<string, unknown>) => demoFetch("PUT", "/api/providers/anthropic-api", { ...base, ...fields })

  // Each test starts from the same saved provider, so any one passes run alone.
  beforeEach(async () => {
    await seed({ weight: 3, priority: 5, daily_cap_usd: 40, monthly_cap_usd: 600, pricing: { input_per_mtok: 3, output_per_mtok: 15, cache_read_per_mtok: 0.3 } })
  })

  async function openEdit() {
    const user = userEvent.setup()
    render(<Accounts />)
    await screen.findByText("Anthropic API")
    await user.click(screen.getByRole("button", { name: "Edit Anthropic API" }))
    return { user, dlg: await screen.findByRole("dialog") }
  }

  test("saving untouched keeps weight, priority and prices", async () => {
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

  test("a typed fraction-of-a-cent price saves exactly", async () => {
    calls = stubFetchWithDemo()
    const { user, dlg } = await openEdit()
    const input = within(dlg).getByLabelText("Input price, USD per 1M tokens") as HTMLInputElement
    const output = within(dlg).getByLabelText("Output price, USD per 1M tokens") as HTMLInputElement
    await user.clear(input)
    await user.type(input, "0.075")
    await user.clear(output)
    await user.type(output, "0.00025")
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true))
    const pricing = lastPut().pricing as Pricing
    expect(pricing.input_per_mtok).toBe(0.075)
    expect(pricing.output_per_mtok).toBe(0.00025)
    expect(pricing.cache_read_per_mtok).toBe(0.3)
    expect((await savedProvider()).pricing?.input_per_mtok).toBe(0.075)
  })

  test("a config-set price under a cent shows in full and isn't resent", async () => {
    await seed({ pricing: { input_per_mtok: 0.00025, output_per_mtok: 0.075 } })
    calls = stubFetchWithDemo()
    const { user, dlg } = await openEdit()
    expect((within(dlg).getByLabelText("Input price, USD per 1M tokens") as HTMLInputElement).value).toBe("0.00025")
    expect((within(dlg).getByLabelText("Output price, USD per 1M tokens") as HTMLInputElement).value).toBe("0.075")
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true))
    expect("pricing" in lastPut()).toBe(false)
    expect((await savedProvider()).pricing?.input_per_mtok).toBe(0.00025)
  })

  test("out-of-range priority and weight are held to the router's limits", async () => {
    calls = stubFetchWithDemo()
    const { user, dlg } = await openEdit()
    await user.clear(within(dlg).getByLabelText("Priority"))
    await user.type(within(dlg).getByLabelText("Priority"), "3000000000")
    await user.clear(within(dlg).getByLabelText("Weight"))
    await user.type(within(dlg).getByLabelText("Weight"), "5000000000")
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true))
    const body = lastPut()
    expect(body.priority).toBe(PRIORITY_MAX)
    expect(body.weight).toBe(WEIGHT_MAX)
  })

  const FIELDS = [
    "Priority",
    "Weight",
    "Input price, USD per 1M tokens",
    "Output price, USD per 1M tokens",
    // An empty cap would otherwise become $0, and the router skips a provider at its cap.
    "Daily cap, USD",
    "Monthly cap, USD",
  ]

  test.each(FIELDS)("Home and End in %s move the caret and leave the value alone", async (label) => {
    calls = stubFetchWithDemo()
    const { user, dlg } = await openEdit()
    const field = within(dlg).getByLabelText(label) as HTMLInputElement
    const before = field.value
    await user.click(field)
    await user.keyboard("{Home}")
    expect(field.value).toBe(before)
    expect([field.selectionStart, field.selectionEnd]).toEqual([0, 0])
    await user.keyboard("{End}")
    expect(field.value).toBe(before)
    expect([field.selectionStart, field.selectionEnd]).toEqual([before.length, before.length])
    await user.keyboard("{Shift>}{Home}{/Shift}")
    expect(field.value).toBe(before)
    expect([field.selectionStart, field.selectionEnd]).toEqual([0, before.length])
    await user.keyboard("{Shift>}{End}{/Shift}")
    expect(field.value).toBe(before)
    expect([field.selectionStart, field.selectionEnd]).toEqual([before.length, before.length])
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true))
    const body = lastPut()
    for (const k of ["priority", "weight", "pricing"]) expect(k in body, k).toBe(false)
  })

  test.each(["Daily cap, USD", "Monthly cap, USD"])("Home and End in an empty %s keep it empty, so no cap is saved", async (label) => {
    await seed({ daily_cap_usd: null, monthly_cap_usd: null })
    calls = stubFetchWithDemo()
    const { user, dlg } = await openEdit()
    const field = within(dlg).getByLabelText(label) as HTMLInputElement
    expect(field.value).toBe("")
    await user.click(field)
    await user.keyboard("{Home}{End}{Shift>}{Home}{End}{/Shift}")
    expect(field.value).toBe("")
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true))
    const body = lastPut()
    expect(body.daily_cap_usd).toBeNull()
    expect(body.monthly_cap_usd).toBeNull()
    const p = await savedProvider()
    expect(p.daily_cap_usd ?? null).toBeNull()
    expect(p.monthly_cap_usd ?? null).toBeNull()
  })

  test("Shift+Arrow steps a price by a cent; a plain arrow by a millionth", async () => {
    calls = stubFetchWithDemo()
    const { user, dlg } = await openEdit()
    const input = within(dlg).getByLabelText("Input price, USD per 1M tokens") as HTMLInputElement
    const output = within(dlg).getByLabelText("Output price, USD per 1M tokens") as HTMLInputElement
    await user.click(input)
    await user.keyboard("{Shift>}{ArrowUp}{/Shift}")
    expect(input.value).toBe("3.01")
    await user.click(output)
    await user.keyboard("{ArrowUp}")
    expect(output.value).toBe("15.000001")
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true))
    const pricing = lastPut().pricing as Pricing
    expect(pricing.input_per_mtok).toBe(3.01)
    expect(pricing.output_per_mtok).toBe(15.000001)
  })

  test("the demo refuses a weight outside 1 to 4,294,967,295 in plain English", async () => {
    for (const weight of [0, 1.5, 4294967296]) {
      const err = await seed({ weight }).then(
        () => null,
        (e: unknown) => e as Error,
      )
      expect(err, String(weight)).toBeInstanceOf(Error)
      expect(err!.message).toBe("Weight must be a whole number from 1 to 4,294,967,295")
      expect(err!.message).not.toMatch(JARGON)
      expect(err!.message).not.toMatch(TYPE_NAMES)
    }
    await expect(seed({ weight: 1 })).resolves.toBeDefined()
  })

  test("the demo refuses out-of-range priority and weight in plain English", async () => {
    for (const fields of [{ priority: 2147483648 }, { priority: -2147483649 }, { priority: 1.5 }, { weight: 4294967296 }]) {
      const err = await seed(fields).then(
        () => null,
        (e: unknown) => e as Error,
      )
      expect(err, JSON.stringify(fields)).toBeInstanceOf(Error)
      expect(err!.message).not.toMatch(TYPE_NAMES)
      expect(err!.message).not.toMatch(JARGON)
    }
    await expect(seed({ priority: PRIORITY_MIN, weight: WEIGHT_MAX })).resolves.toBeDefined()
    await expect(seed({ priority: PRIORITY_MAX })).resolves.toBeDefined()
  })
})
