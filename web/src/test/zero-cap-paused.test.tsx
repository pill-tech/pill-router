import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { createAgent } from "@ui-sdk/react/agent"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiProvider, ProviderHealth } from "../api/types"
import { Accounts, ProviderRow } from "../views/Accounts"
import { stubFetchWithDemo, type Call } from "./fetch-demo"

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

const CAPS = [
  { label: "Daily cap, USD", key: "daily_cap_usd" },
  { label: "Monthly cap, USD", key: "monthly_cap_usd" },
] as const

describe("$0 cap means paused", () => {
  let calls: Call[]
  const lastPut = () => calls.filter((c) => c.method === "PUT" && c.url === "/api/providers/anthropic-api").at(-1)!.body as Record<string, unknown>
  const base = { name: "Anthropic API", dialect: "anthropic_messages", base_url: "https://api.anthropic.com", api_keys: [], model_aliases: {} }
  const seed = (fields: Record<string, unknown>) => demoFetch("PUT", "/api/providers/anthropic-api", { ...base, ...fields })

  beforeEach(async () => {
    await seed({ daily_cap_usd: null, monthly_cap_usd: null })
  })

  async function openEdit() {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Accounts />)
    await screen.findByText("Anthropic API")
    await user.click(screen.getByRole("button", { name: "Edit Anthropic API" }))
    return { user, dlg: await screen.findByRole("dialog") }
  }

  async function save(user: ReturnType<typeof userEvent.setup>, dlg: HTMLElement) {
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true))
    return lastPut()
  }

  /** The text of the elements the field's aria-describedby points at. */
  const describedBy = (field: HTMLElement) =>
    (field.getAttribute("aria-describedby") ?? "")
      .split(/\s+/)
      .filter(Boolean)
      .map((id) => document.getElementById(id)?.textContent ?? "")

  const STEP_KEYS = ["{ArrowUp}", "{ArrowDown}", "{PageUp}", "{PageDown}", "{Alt>}{ArrowUp}{/Alt}", "{Alt>}{ArrowDown}{/Alt}", "{Shift>}{ArrowUp}{/Shift}"]

  test.each(CAPS.flatMap((c) => STEP_KEYS.map((k) => [c.label, c.key, k] as const)))("empty %s: %s… %s does nothing, so no cap is saved", async (label, key, keys) => {
    const { user, dlg } = await openEdit()
    const field = within(dlg).getByLabelText(label) as HTMLInputElement
    expect(field.value).toBe("")
    await user.click(field)
    await user.keyboard(keys)
    expect(field.value).toBe("")
    expect(within(dlg).queryByText("Paused")).toBeNull()
    const body = await save(user, dlg)
    expect(body[key]).toBeNull()
    expect(body.daily_cap_usd).toBeNull()
    expect(body.monthly_cap_usd).toBeNull()
  })

  test.each(CAPS)("a filled $label still steps and clamps at 0, which shows Paused", async ({ label, key }) => {
    await seed({ [key]: 5 })
    const { user, dlg } = await openEdit()
    const field = within(dlg).getByLabelText(label) as HTMLInputElement
    expect(field.value).toBe("5")
    await user.click(field)
    await user.keyboard("{ArrowDown}")
    expect(field.value).toBe("4.99")
    await user.keyboard("{ArrowUp}{ArrowUp}")
    expect(field.value).toBe("5.01")
    expect(within(dlg).queryByText("Paused")).toBeNull()
    await user.keyboard("{PageDown}")
    expect(field.value).toBe("4.91")
    const body = await save(user, dlg)
    expect(body[key]).toBe(4.91)
  })

  test.each(CAPS)("stepping $label down from 0.01 reaches 0 and shows Paused", async ({ label, key }) => {
    await seed({ [key]: 0.01 })
    const { user, dlg } = await openEdit()
    const field = within(dlg).getByLabelText(label) as HTMLInputElement
    expect(field.value).toBe("0.01")
    await user.click(field)
    await user.keyboard("{ArrowDown}")
    expect(field.value).toBe("0")
    await user.keyboard("{ArrowDown}{PageDown}")
    expect(field.value).toBe("0")
    expect(within(dlg).getByText("Paused")).toHaveClass("tag", "tag-mu")
    expect(describedBy(field)).toContain("Paused")
    const body = await save(user, dlg)
    expect(body[key]).toBe(0)
  })

  test.each(CAPS)("a typed 0 in $label is kept and shows Paused, tied to that field", async ({ label, key }) => {
    const { user, dlg } = await openEdit()
    const field = within(dlg).getByLabelText(label) as HTMLInputElement
    const other = within(dlg).getByLabelText(CAPS.find((c) => c.label !== label)!.label)
    await user.click(field)
    await user.keyboard("0")
    const tag = within(dlg).getByText("Paused")
    expect(tag).toHaveClass("tag", "tag-mu")
    expect(tag.closest('[data-slot="field"]')).toBe(field.closest('[data-slot="field"]'))
    expect(describedBy(field)).toContain("Paused")
    expect(describedBy(other)).not.toContain("Paused")
    const body = await save(user, dlg)
    expect(body[key]).toBe(0)
  })

  test("clearing a $0 cap drops Paused, and the empty field stops stepping again", async () => {
    await seed({ daily_cap_usd: 0 })
    const { user, dlg } = await openEdit()
    const field = within(dlg).getByLabelText("Daily cap, USD") as HTMLInputElement
    expect(field.value).toBe("0")
    expect(within(dlg).getByText("Paused")).toBeInTheDocument()
    await user.clear(field)
    expect(within(dlg).queryByText("Paused")).toBeNull()
    await user.keyboard("{ArrowUp}{ArrowDown}")
    expect(field.value).toBe("")
    const body = await save(user, dlg)
    expect(body.daily_cap_usd).toBeNull()
  })

  test.each(CAPS)("once $label has a value, the arrows step it again", async ({ label, key }) => {
    const { user, dlg } = await openEdit()
    const field = within(dlg).getByLabelText(label) as HTMLInputElement
    await user.click(field)
    await user.keyboard("{ArrowDown}")
    expect(field.value).toBe("")
    await user.keyboard("5{ArrowDown}")
    expect(field.value).toBe("4.99")
    const body = await save(user, dlg)
    expect(body[key]).toBe(4.99)
  })

  test("an arrow during an IME composition is left to the input method", async () => {
    const { dlg } = await openEdit()
    const field = within(dlg).getByLabelText("Daily cap, USD") as HTMLInputElement
    const composing = new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true, isComposing: true })
    fireEvent(field, composing)
    expect(composing.defaultPrevented).toBe(false)
    expect(field.value).toBe("")
    const plain = new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true })
    fireEvent(field, plain)
    expect(plain.defaultPrevented).toBe(true)
    expect(field.value).toBe("")
  })
})

describe("an agent can't set a cap where there is none", () => {
  let approve = false
  const agent = createAgent({ allow: (step) => !step.confirm || approve })
  const base = { name: "Anthropic API", dialect: "anthropic_messages", base_url: "https://api.anthropic.com", api_keys: [], model_aliases: {} }

  beforeEach(async () => {
    approve = false
    await demoFetch("PUT", "/api/providers/anthropic-api", { ...base, daily_cap_usd: null, monthly_cap_usd: null })
  })

  async function openEdit() {
    const calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Accounts />)
    await screen.findByText("Anthropic API")
    await user.click(screen.getByRole("button", { name: "Edit Anthropic API" }))
    return { user, dlg: await screen.findByRole("dialog"), calls }
  }
  const entry = (label: string) => agent.snapshot().find((e) => !e.offPage && e.label === label)

  test.each(CAPS)("empty $label: an agent's increment and decrement need the person", async ({ label }) => {
    const { dlg, calls } = await openEdit()
    const field = within(dlg).getByLabelText(label) as HTMLInputElement
    expect(field.value).toBe("")
    expect(entry(label)?.confirm, `${label} has no confirm`).toBeTruthy()
    for (const action of ["decrement", "increment"]) {
      const r = await agent.act({ steps: [{ ref: label, action }] })
      expect(r.ok, `${action} went through`).toBe(false)
      expect(field.value).toBe("")
    }
    expect(within(dlg).queryByText("Paused")).toBeNull()
    expect(calls.some((c) => c.method === "PUT")).toBe(false)
  })

  test.each(CAPS)("once $label has a value, an agent steps it without asking", async ({ label }) => {
    const { user, dlg } = await openEdit()
    const field = within(dlg).getByLabelText(label) as HTMLInputElement
    await user.click(field)
    await user.keyboard("5")
    expect(entry(label)?.confirm).toBeUndefined()
    const r = await agent.act({ steps: [{ ref: label, action: "decrement" }] })
    expect(r.ok, r.error?.message).toBe(true)
    await waitFor(() => expect(field.value).toBe("4.99"))
  })
})

describe("Paused tag in the API row", () => {
  const provider = (over: Partial<ApiProvider> = {}): ApiProvider => ({
    id: "usdc",
    name: "Prepaid API",
    dialect: "openai_chat",
    base_url: "https://example.invalid/v1",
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
  const row = (p: ApiProvider) => render(<ProviderRow p={p} onEdit={() => {}} />).container

  test.each([
    [{ daily_cap_usd: 0 }, "Daily cap $0"],
    [{ monthly_cap_usd: 0 }, "Monthly cap $0"],
    [{ daily_cap_usd: 0, monthly_cap_usd: 0 }, "Daily cap $0 · Monthly cap $0"],
    [{ daily_cap_usd: 0, monthly_cap_usd: 50 }, "Daily cap $0"],
  ])("%o shows Paused titled %s", (caps, title) => {
    const c3 = row(provider(caps)).querySelector(".c3")!
    const tag = within(c3 as HTMLElement).getByText("Paused")
    expect(tag).toHaveClass("tag", "tag-mu")
    expect(tag).toHaveAttribute("title", title)
  })

  test.each([{}, { daily_cap_usd: 5 }, { monthly_cap_usd: 0.01 }, { daily_cap_usd: 40, monthly_cap_usd: 600 }])("%o shows no Paused tag", (caps) => {
    const container = row(provider(caps))
    expect(within(container).queryByText("Paused")).toBeNull()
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
  const tags = (p: ApiProvider) => [...row(p).querySelectorAll(".c3 .tag")]
  const onlyPaused = (p: ApiProvider, title: string) => {
    const c3 = row(p).querySelector(".c3")!
    const t = [...c3.querySelectorAll(".tag")]
    expect(t.map((x) => x.textContent)).toEqual(["Paused"])
    expect(t[0]).toHaveClass("tag", "tag-mu")
    expect(t[0]).toHaveAttribute("title", title)
    expect(c3.querySelector(".tag-crit")).toBeNull()
  }

  test.each([
    ["DAILY_SPEND_CAP", { daily_cap_usd: 0 }, "Daily cap $0"],
    ["MONTHLY_SPEND_CAP", { monthly_cap_usd: 0 }, "Monthly cap $0"],
    // The $0 cap never rolls over, so it wins even when the other cap is the one reached.
    ["MONTHLY_SPEND_CAP", { daily_cap_usd: 0, monthly_cap_usd: 50 }, "Daily cap $0"],
    ["DAILY_SPEND_CAP", { daily_cap_usd: 20, monthly_cap_usd: 0 }, "Monthly cap $0"],
  ] as const)("a %s skip at %o shows one muted Paused tag, not cap reached", (skip_reason, caps, title) => {
    onlyPaused(provider({ ...caps, health: health({ ...caps, available: false, skip_reason }) }), title)
  })

  test("a $0 cap on a healthy API shows one Paused tag", () => {
    onlyPaused(provider({ daily_cap_usd: 0, health: health({ daily_cap_usd: 0 }) }), "Daily cap $0")
  })

  test("a reached cap above $0 is still critical, with no Paused tag", () => {
    const t = tags(provider({ daily_cap_usd: 5, health: health({ daily_cap_usd: 5, available: false, skip_reason: "DAILY_SPEND_CAP" }) }))
    expect(t.map((x) => x.textContent)).toEqual(["Daily cap reached"])
    expect(t[0]).toHaveClass("tag-crit")
  })

  test("a disabled API reads Disabled, not Paused", () => {
    const p = provider({ enabled: false, daily_cap_usd: 0, health: health({ enabled: false, daily_cap_usd: 0, available: false, skip_reason: "DISABLED" }) })
    expect(tags(p).map((x) => x.textContent)).toEqual(["Disabled"])
  })

  test("a breaker or degraded models keep their tag, with Paused beside it", () => {
    const open = tags(provider({ daily_cap_usd: 0, health: health({ breaker: "open", available: false, skip_reason: "BREAKER_OPEN" }) }))
    expect(open.map((x) => x.textContent)).toEqual(["Breaker open", "Paused"])
    expect(open[0]).toHaveClass("tag-crit")
    const models = tags(
      provider({
        monthly_cap_usd: 0,
        health: health({ model_breakers: [{ model: "model-a", breaker: "open", open_until: null, consecutive_failures: 3, probe_in_flight: false }] }),
      }),
    )
    expect(models.map((x) => x.textContent)).toEqual(["1 model open", "Paused"])
  })

  test("the credit warning stays beside Paused", () => {
    const p = provider({ daily_cap_usd: 0, health: health({ available: false, skip_reason: "DAILY_SPEND_CAP", credit_warning: { kind: "low_credit", model: "model-a", at: "2026-12-17T00:00:00Z", message: "Low balance" } }) })
    expect(tags(p).map((x) => x.textContent)).toEqual(["Paused", "Low credit"])
  })

  test("the demo marks a $0 cap as reached, and the row reads Paused", async () => {
    const base = { name: "Anthropic API", dialect: "anthropic_messages", base_url: "https://api.anthropic.com", api_keys: [], model_aliases: {} }
    const saved = (await demoFetch("PUT", "/api/providers/anthropic-api", { ...base, daily_cap_usd: 0, monthly_cap_usd: null })) as ApiProvider
    expect(saved.health?.skip_reason).toBe("DAILY_SPEND_CAP")
    try {
      stubFetchWithDemo()
      render(<Accounts />)
      const name = await screen.findByText("Anthropic API")
      const r = name.closest(".row") as HTMLElement
      expect(within(r).getByText("Paused")).toHaveClass("tag-mu")
      expect(within(r).queryByText("Daily cap reached")).toBeNull()
    } finally {
      const back = (await demoFetch("PUT", "/api/providers/anthropic-api", { ...base, daily_cap_usd: null, monthly_cap_usd: null })) as ApiProvider
      expect(back.health?.skip_reason).toBeNull()
    }
  })

  test("the spend figure is unchanged at a $0 cap", () => {
    const c2 = row(provider({ daily_cap_usd: 0 })).querySelector(".c2")!
    expect(c2.textContent).toContain("of $0 today")
  })
})
