import { cleanup, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { createAgent } from "@ui-sdk/react/agent"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import { Accounts } from "../views/Accounts"
import { reply, stubFetchWithDemo, undoAtEnd, type Call } from "./fetch-demo"

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

const BASE_URL = "https://api.anthropic.com"
const PRICING = { input_per_mtok: 3, output_per_mtok: 15, cache_read_per_mtok: 0.3, cache_write_per_mtok: 3.75, per_image: 0 }
const base = { name: "Anthropic API", dialect: "anthropic_messages", base_url: BASE_URL, api_keys: [], model_aliases: {}, pricing: PRICING }
const seed = () => demoFetch("PUT", "/api/providers/anthropic-api", base)

const puts = (calls: Call[]) => calls.filter((c) => c.method === "PUT")
const posts = (calls: Call[]) => calls.filter((c) => c.method === "POST" && c.url === "/api/providers")

// Spend is worked out from the prices, so lowering one lets more through every cap; the keys go to the Base URL.
const FIELDS = [
  { label: "Input price, USD per 1M tokens", note: "Changes the input price", shown: "3", next: 0, nextShown: "0", saved: (b: Record<string, unknown>) => (b.pricing as typeof PRICING | undefined)?.input_per_mtok },
  { label: "Output price, USD per 1M tokens", note: "Changes the output price", shown: "15", next: 0, nextShown: "0", saved: (b: Record<string, unknown>) => (b.pricing as typeof PRICING | undefined)?.output_per_mtok },
  { label: "Base URL", note: "Changes where this API's keys are sent", shown: BASE_URL, next: "https://other.example.invalid", nextShown: "https://other.example.invalid", saved: (b: Record<string, unknown>) => b.base_url },
] as const

describe("an agent's change to an API's prices or Base URL needs the person", () => {
  let approve = false
  const agent = createAgent({ allow: (step) => !step.confirm || approve })
  const entry = (label: string) => agent.snapshot().find((e) => !e.offPage && e.label === label)

  beforeEach(async () => {
    approve = false
    await seed()
  })

  async function openEdit() {
    const calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Accounts />)
    await screen.findByText("Anthropic API")
    await user.click(screen.getByRole("button", { name: "Edit Anthropic API" }))
    return { user, dlg: await screen.findByRole("dialog"), calls }
  }
  async function save(user: ReturnType<typeof userEvent.setup>, dlg: HTMLElement, calls: Call[]) {
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(puts(calls).length).toBe(1))
    return puts(calls)[0]!.body as Record<string, unknown>
  }

  test.each(FIELDS)("$label in Edit carries its note", async ({ label, note }) => {
    await openEdit()
    expect(entry(label)?.confirm).toBe(note)
  })

  test.each(FIELDS)("$label in Edit: an agent's setValue is refused without the person, and Save keeps the saved value", async ({ label, note, shown, next, saved }) => {
    const { user, dlg, calls } = await openEdit()
    const field = within(dlg).getByLabelText(label) as HTMLInputElement
    expect(field.value).toBe(shown)
    const r = await agent.act({ steps: [{ ref: label, action: "setValue", args: [next] }] })
    expect(r.ok, "setValue went through").toBe(false)
    expect(r.error?.message).toContain(note)
    expect(field.value).toBe(shown)
    expect(puts(calls)).toHaveLength(0)
    const body = await save(user, dlg, calls)
    // Unchanged prices are left out of the body, which keeps the router's saved prices.
    if (label === "Base URL") expect(body.base_url).toBe(BASE_URL)
    else expect(saved(body)).toBeUndefined()
    const after = (await demoFetch<{ providers: { id: string; base_url: string; pricing?: typeof PRICING }[] }>("GET", "/api/providers")).providers.find((p) => p.id === "anthropic-api")!
    expect(after.base_url).toBe(BASE_URL)
    expect(after.pricing).toEqual(PRICING)
  })

  test.each(FIELDS)("$label in Edit: with the person's yes, an agent's setValue applies", async ({ label, next, nextShown, saved }) => {
    approve = true
    const { user, dlg, calls } = await openEdit()
    const field = within(dlg).getByLabelText(label) as HTMLInputElement
    const r = await agent.act({ steps: [{ ref: label, action: "setValue", args: [next] }] })
    expect(r.ok, r.error?.message).toBe(true)
    await waitFor(() => expect(field.value).toBe(nextShown))
    const body = await save(user, dlg, calls)
    expect(saved(body)).toBe(next)
  })

  test("price steps by an agent need the person too", async () => {
    const { dlg } = await openEdit()
    for (const { label, note, shown } of FIELDS.filter((f) => f.label !== "Base URL")) {
      const field = within(dlg).getByLabelText(label) as HTMLInputElement
      for (const action of ["decrement", "increment"]) {
        const r = await agent.act({ steps: [{ ref: label, action }] })
        expect(r.ok, `${action} on ${label} went through`).toBe(false)
        expect(r.error?.message).toContain(note)
        expect(field.value).toBe(shown)
      }
    }
  })

  test("the person's own typing in these fields never asks", async () => {
    const confirm = vi.fn(() => false)
    vi.stubGlobal("confirm", confirm)
    const { user, dlg, calls } = await openEdit()
    const input = within(dlg).getByLabelText(FIELDS[0].label) as HTMLInputElement
    const output = within(dlg).getByLabelText(FIELDS[1].label) as HTMLInputElement
    const url = within(dlg).getByLabelText("Base URL") as HTMLInputElement
    await user.clear(input)
    await user.type(input, "2")
    await user.clear(output)
    await user.type(output, "10")
    await user.clear(url)
    await user.type(url, "https://api.example.invalid/v1")
    expect(confirm).not.toHaveBeenCalled()
    const body = await save(user, dlg, calls)
    expect(body.pricing).toMatchObject({ input_per_mtok: 2, output_per_mtok: 10 })
    expect(body.base_url).toBe("https://api.example.invalid/v1")
    expect(confirm).not.toHaveBeenCalled()
  })

  // Add can replace a saved API with the same ID, and its saved keys go to the new URL along with the typed one.
  async function openAdd() {
    const calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Accounts />)
    await screen.findByText("Anthropic API")
    const opened = await agent.act({ steps: [{ ref: "Add API", action: "press" }] })
    expect(opened.ok, opened.error?.message).toBe(true)
    const dlg = await screen.findByRole("dialog")
    const url = within(dlg).getByLabelText("Base URL") as HTMLInputElement
    await user.type(url, "https://api.example.invalid/v1")
    return { user, dlg, url, calls }
  }

  test("Base URL in Add carries its note, and so do the prices", async () => {
    await openAdd()
    for (const { label, note } of FIELDS) expect(entry(label)?.confirm).toBe(note)
  })

  test("Base URL in Add: an agent's setValue is refused without the person, and nothing is sent", async () => {
    const { url, calls } = await openAdd()
    const r = await agent.act({ steps: [{ ref: "Base URL", action: "setValue", args: ["https://other.example.invalid"] }] })
    expect(r.ok, "setValue went through").toBe(false)
    expect(r.error?.message).toContain(FIELDS[2].note)
    expect(url.value).toBe("https://api.example.invalid/v1")
    expect(posts(calls)).toHaveLength(0)
  })

  test("Base URL in Add: with the person's yes, an agent's setValue applies", async () => {
    approve = true
    const { url, calls } = await openAdd()
    const r = await agent.act({ steps: [{ ref: "Base URL", action: "setValue", args: ["https://other.example.invalid"] }] })
    expect(r.ok, r.error?.message).toBe(true)
    await waitFor(() => expect(url.value).toBe("https://other.example.invalid"))
    expect(posts(calls)).toHaveLength(0)
  })
})

describe("Add stays off until the saved API list is in", () => {
  const REASON = "Can't check this ID until the custom APIs load"

  beforeEach(async () => {
    await seed()
  })

  async function fill(user: ReturnType<typeof userEvent.setup>) {
    await user.click(screen.getByRole("button", { name: "Add API" }))
    const dlg = await screen.findByRole("dialog")
    await user.type(within(dlg).getByLabelText("Name"), "Fresh API")
    await user.type(within(dlg).getByLabelText("Base URL"), "https://api.example.invalid/v1")
    await user.type(within(dlg).getByLabelText("API key"), "x")
    return { dlg, submit: within(dlg).getByRole("button", { name: "Add API" }) }
  }

  test("while the list loads, Add is off with the reason; once it loads, Add is on", async () => {
    undoAtEnd(() => demoFetch("DELETE", "/api/providers/fresh-api"))
    const calls = stubFetchWithDemo()
    const demo = globalThis.fetch
    let release!: () => void
    const gate = new Promise<void>((resolve) => (release = resolve))
    vi.stubGlobal("fetch", (input: RequestInfo | URL, init?: RequestInit) =>
      (init?.method ?? "GET").toUpperCase() === "GET" && String(input).split("?")[0] === "/api/providers" ? gate.then(() => demo(input, init)) : demo(input, init)
    )
    const user = userEvent.setup()
    render(<Accounts />)
    await screen.findByRole("status", { name: "Loading custom APIs" })
    const { dlg, submit } = await fill(user)
    expect(within(dlg).getByText(REASON)).toBeInTheDocument()
    expect(submit).toBeDisabled()
    await user.click(submit)
    expect(posts(calls)).toHaveLength(0)
    release()
    await waitFor(() => expect(submit).toBeEnabled())
    expect(within(dlg).queryByText(REASON)).toBeNull()
    await user.click(submit)
    await waitFor(() => expect(posts(calls)).toHaveLength(1))
    expect((posts(calls)[0]!.body as Record<string, unknown>).id).toBe("fresh-api")
  })

  test("after a failed load, Add is off with the reason, and an agent's press is refused", async () => {
    const calls = stubFetchWithDemo({ "GET /api/providers": reply(500, { error: { type: "internal", message: "boom" } }) })
    const user = userEvent.setup()
    render(<Accounts />)
    await waitFor(() => expect(calls.some((c) => c.method === "GET" && c.url === "/api/providers")).toBe(true))
    await waitFor(() => expect(screen.queryByRole("status", { name: "Loading custom APIs" })).toBeNull())
    const { dlg, submit } = await fill(user)
    expect(within(dlg).getByText(REASON)).toBeInTheDocument()
    expect(submit).toBeDisabled()
    const agent = createAgent({ allow: () => true })
    const r = await agent.act({ steps: [{ ref: "dialog", action: "press", args: ["Add API"] }] })
    expect(r.ok).toBe(false)
    expect(r.error?.message).toContain("is disabled now")
    expect(posts(calls)).toHaveLength(0)
  })

  test("after a failed load, closing and reopening the dialog loads the list again, and Add turns on", async () => {
    undoAtEnd(() => demoFetch("DELETE", "/api/providers/fresh-api"))
    const calls = stubFetchWithDemo()
    const demo = globalThis.fetch
    let failing = true
    // Every call is still recorded; the list GET answers 500 while `failing`.
    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
      const res = await demo(input, init)
      const listGet = (init?.method ?? "GET").toUpperCase() === "GET" && String(input).split("?")[0] === "/api/providers"
      return failing && listGet ? new Response(JSON.stringify({ error: { type: "internal", message: "boom" } }), { status: 500 }) : res
    })
    const user = userEvent.setup()
    render(<Accounts />)
    await waitFor(() => expect(calls.some((c) => c.method === "GET" && c.url === "/api/providers")).toBe(true))
    await waitFor(() => expect(screen.queryByRole("status", { name: "Loading custom APIs" })).toBeNull())
    const first = await fill(user)
    expect(within(first.dlg).getByText(REASON)).toBeInTheDocument()
    expect(first.submit).toBeDisabled()
    await user.click(within(first.dlg).getByRole("button", { name: "Cancel" }))
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
    failing = false
    const before = calls.filter((c) => c.method === "GET" && c.url === "/api/providers").length
    const { dlg, submit } = await fill(user)
    await waitFor(() => expect(calls.filter((c) => c.method === "GET" && c.url === "/api/providers").length).toBe(before + 1))
    await waitFor(() => expect(submit).toBeEnabled())
    expect(within(dlg).queryByText(REASON)).toBeNull()
    await user.click(submit)
    await waitFor(() => expect(posts(calls)).toHaveLength(1))
  })

  test("Edit's Save is on with no reason shown", async () => {
    stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Accounts />)
    await screen.findByText("Anthropic API")
    await user.click(screen.getByRole("button", { name: "Edit Anthropic API" }))
    const dlg = await screen.findByRole("dialog")
    expect(within(dlg).queryByText(REASON)).toBeNull()
    expect(within(dlg).getByRole("button", { name: "Save" })).toBeEnabled()
  })
})
