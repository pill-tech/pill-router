import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiProvider } from "../api/types"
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

  test.each(CAPS)("a filled $label still steps and clamps at $0, which shows Paused", async ({ label, key }) => {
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

  test.each(CAPS)("stepping $label down from $0.01 reaches $0 and shows Paused", async ({ label, key }) => {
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

  test.each(CAPS)("a typed $0 in $label is kept and shows Paused, tied to that field", async ({ label, key }) => {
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

  test("the spend figure is unchanged at a $0 cap", () => {
    const c2 = row(provider({ daily_cap_usd: 0 })).querySelector(".c2")!
    expect(c2.textContent).toContain("of $0 today")
  })
})
