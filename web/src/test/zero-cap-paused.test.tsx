import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { createAgent } from "@ui-sdk/react/agent"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiProvider, ProviderHealth } from "../api/types"
import { portalAgent } from "../lib/agent"
import { Accounts, ProviderRow } from "../views/Accounts"
import { stubFetchWithDemo, undoAtEnd, type Call } from "./fetch-demo"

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

describe("an agent's change to a cap needs the person", () => {
  let approve = false
  const agent = createAgent({ allow: (step) => !step.confirm || approve })
  const base = { name: "Anthropic API", dialect: "anthropic_messages", base_url: "https://api.anthropic.com", api_keys: [], model_aliases: {} }
  const seed = (fields: Record<string, unknown>) => demoFetch("PUT", "/api/providers/anthropic-api", { ...base, daily_cap_usd: null, monthly_cap_usd: null, ...fields })

  beforeEach(async () => {
    approve = false
    await seed({})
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
  const puts = (calls: Call[]) => calls.filter((c) => c.method === "PUT")
  async function save(user: ReturnType<typeof userEvent.setup>, dlg: HTMLElement, calls: Call[]) {
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(puts(calls).length).toBe(1))
    return puts(calls)[0]!.body as Record<string, unknown>
  }

  const noteOf = (key: string) => `Changes the ${key === "daily_cap_usd" ? "daily" : "monthly"} spending cap`

  test.each(CAPS)("empty $label: an agent's increment and decrement need the person", async ({ label, key }) => {
    const { dlg, calls } = await openEdit()
    const field = within(dlg).getByLabelText(label) as HTMLInputElement
    expect(field.value).toBe("")
    expect(entry(label)?.confirm, `${label} has no confirm`).toBeTruthy()
    for (const action of ["decrement", "increment"]) {
      const r = await agent.act({ steps: [{ ref: label, action }] })
      expect(r.ok, `${action} went through`).toBe(false)
      expect(r.error?.message).toContain(noteOf(key))
      expect(field.value).toBe("")
    }
    expect(within(dlg).queryByText("Paused")).toBeNull()
    expect(calls.some((c) => c.method === "PUT")).toBe(false)
  })

  test.each(CAPS)("filled $label asks the person, naming the change", async ({ label, key }) => {
    await seed({ [key]: 5 })
    const { dlg } = await openEdit()
    expect((within(dlg).getByLabelText(label) as HTMLInputElement).value).toBe("5")
    expect(entry(label)?.confirm).toBe(noteOf(key))
  })

  // Clearing a cap (no limit) or raising it loosens the spend guard.
  const LOOSEN: { name: string; step: { action: string; args?: unknown[] }; shown: string }[] = [
    { name: "clear", step: { action: "setValue", args: [null] }, shown: "" },
    { name: "increment", step: { action: "increment" }, shown: "5.01" },
    { name: "raise", step: { action: "setValue", args: [50] }, shown: "50" },
  ]
  const LOOSEN_CASES = CAPS.flatMap((c) => LOOSEN.map((l) => ({ ...c, ...l })))

  test.each(LOOSEN_CASES)("filled $label: an agent's $name is refused without the person, and Save keeps the cap", async ({ label, key, step }) => {
    await seed({ [key]: 5 })
    const { user, dlg, calls } = await openEdit()
    const field = within(dlg).getByLabelText(label) as HTMLInputElement
    const r = await agent.act({ steps: [{ ref: label, ...step }] })
    expect(r.ok, `${step.action} went through`).toBe(false)
    expect(r.error?.message).toContain(noteOf(key))
    expect(field.value).toBe("5")
    expect(puts(calls)).toHaveLength(0)
    const body = await save(user, dlg, calls)
    expect(body[key]).toBe(5)
  })

  test.each(LOOSEN_CASES)("filled $label: with the person's yes, an agent's $name applies", async ({ label, key, step, shown }) => {
    await seed({ [key]: 5 })
    approve = true
    const { user, dlg, calls } = await openEdit()
    const field = within(dlg).getByLabelText(label) as HTMLInputElement
    const r = await agent.act({ steps: [{ ref: label, ...step }] })
    expect(r.ok, r.error?.message).toBe(true)
    await waitFor(() => expect(field.value).toBe(shown))
    const body = await save(user, dlg, calls)
    expect(body[key]).toBe(shown === "" ? null : Number(shown))
  })

  test("the person's own typing never asks, and a typed cap still asks an agent", async () => {
    const confirm = vi.fn(() => false)
    vi.stubGlobal("confirm", confirm)
    const { user, dlg, calls } = await openEdit()
    const field = within(dlg).getByLabelText("Daily cap, USD") as HTMLInputElement
    await user.click(field)
    await user.keyboard("5{ArrowUp}")
    expect(field.value).toBe("5.01")
    expect(confirm).not.toHaveBeenCalled()
    expect(entry("Daily cap, USD")?.confirm).toBe("Changes the daily spending cap")
    const r = await agent.act({ steps: [{ ref: "Daily cap, USD", action: "decrement" }] })
    expect(r.ok).toBe(false)
    expect(r.error?.message).toContain("Changes the daily spending cap")
    expect(field.value).toBe("5.01")
    const body = await save(user, dlg, calls)
    expect(body.daily_cap_usd).toBe(5.01)
  })

  test("the portal's own bridge asks the person in their words, and a no changes nothing", async () => {
    const confirm = vi.fn(() => false)
    vi.stubGlobal("confirm", confirm)
    await seed({ daily_cap_usd: 5 })
    const { user, dlg, calls } = await openEdit()
    const field = within(dlg).getByLabelText("Daily cap, USD") as HTMLInputElement
    const r = await portalAgent().act({ steps: [{ ref: "Daily cap, USD", action: "decrement" }] })
    expect(confirm).toHaveBeenCalledWith("An agent wants to: Changes the daily spending cap. Allow?")
    expect(r.ok).toBe(false)
    expect(r.error?.message).toContain("Changes the daily spending cap")
    expect(field.value).toBe("5")
    expect(puts(calls)).toHaveLength(0)
    const body = await save(user, dlg, calls)
    expect(body.daily_cap_usd).toBe(5)
  })

  test("an agent can't clear a saved cap by adding an API with its ID", async () => {
    // Even with the person's yes for the Base URL, the saved ID keeps Add off.
    approve = true
    await seed({ daily_cap_usd: 5 })
    const calls = stubFetchWithDemo()
    render(<Accounts />)
    await screen.findByText("Anthropic API")
    const filled = await agent.act({
      steps: [
        { ref: "Add API", action: "press" },
        { ref: "Name", action: "setValue", args: ["Anthropic API"] },
        { ref: "Base URL", action: "setValue", args: ["x"] },
        { ref: "API key", action: "setValue", args: ["x"] },
      ],
    })
    expect(filled.ok, filled.error?.message).toBe(true)
    const dlg = await screen.findByRole("dialog")
    expect(within(dlg).getByText("An API with this ID already exists")).toBeInTheDocument()
    expect(within(dlg).getByRole("button", { name: "Add API" })).toBeDisabled()
    const r = await agent.act({ steps: [{ ref: "dialog", action: "press", args: ["Add API"] }] })
    expect(r.ok).toBe(false)
    expect(r.error?.message).toContain("is disabled now")
    expect(calls.some((c) => c.method === "POST" && c.url === "/api/providers")).toBe(false)
    const saved = (await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")).providers.find((p) => p.id === "anthropic-api")!
    expect(saved.daily_cap_usd).toBe(5)
  })
})

describe("Add API never replaces a saved API", () => {
  async function openAdd() {
    const calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Accounts />)
    await screen.findByText("Anthropic API")
    await user.click(screen.getByRole("button", { name: "Add API" }))
    const dlg = await screen.findByRole("dialog")
    await user.type(within(dlg).getByLabelText("Base URL"), "https://api.example.invalid/v1")
    await user.type(within(dlg).getByLabelText("API key"), "x")
    return { user, dlg, calls }
  }
  const posts = (calls: Call[]) => calls.filter((c) => c.method === "POST" && c.url === "/api/providers")

  test("a new API with empty caps sends no cap fields", async () => {
    undoAtEnd(() => demoFetch("DELETE", "/api/providers/fresh-api"))
    const { user, dlg, calls } = await openAdd()
    await user.type(within(dlg).getByLabelText("Name"), "Fresh API")
    await user.click(within(dlg).getByRole("button", { name: "Add API" }))
    await waitFor(() => expect(posts(calls)).toHaveLength(1))
    const body = posts(calls)[0]!.body as Record<string, unknown>
    expect(body.id).toBe("fresh-api")
    expect("daily_cap_usd" in body).toBe(false)
    expect("monthly_cap_usd" in body).toBe(false)
  })

  test("a cap typed while adding is sent, and only that one", async () => {
    undoAtEnd(() => demoFetch("DELETE", "/api/providers/capped-api"))
    const { user, dlg, calls } = await openAdd()
    await user.type(within(dlg).getByLabelText("Name"), "Capped API")
    await user.type(within(dlg).getByLabelText("Monthly cap, USD"), "50")
    await user.click(within(dlg).getByRole("button", { name: "Add API" }))
    await waitFor(() => expect(posts(calls)).toHaveLength(1))
    const body = posts(calls)[0]!.body as Record<string, unknown>
    expect(body.monthly_cap_usd).toBe(50)
    expect("daily_cap_usd" in body).toBe(false)
  })

  test("typing an ID that's taken shows why and blocks Add", async () => {
    const { user, dlg, calls } = await openAdd()
    const submit = within(dlg).getByRole("button", { name: "Add API" })
    await user.type(within(dlg).getByLabelText("ID"), "anthropic-api")
    expect(within(dlg).getByText("An API with this ID already exists")).toBeInTheDocument()
    expect(submit).toBeDisabled()
    await user.click(submit)
    expect(posts(calls)).toHaveLength(0)
    await user.type(within(dlg).getByLabelText("ID"), "-2")
    expect(within(dlg).queryByText("An API with this ID already exists")).toBeNull()
    expect(submit).toBeEnabled()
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

  test("live $0-cap health carries a spend-cap skip, so Paused stands in for a breaker or degraded models", () => {
    const skip = { available: false, skip_reason: "DAILY_SPEND_CAP" } as const
    onlyPaused(provider({ daily_cap_usd: 0, health: health({ daily_cap_usd: 0, breaker: "open", ...skip }) }), "Daily cap $0")
    const model_breakers = [{ model: "model-a", breaker: "open" as const, open_until: null, consecutive_failures: 3, probe_in_flight: false }]
    onlyPaused(provider({ daily_cap_usd: 0, health: health({ daily_cap_usd: 0, model_breakers, ...skip }) }), "Daily cap $0")
  })

  test("on health without a spend-cap skip (fixtures, not live), a breaker or degraded models keep their tag, with Paused beside it", () => {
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
    expect(c2.querySelector("span")!.textContent).toBe("$0 daily cap")
  })
})
