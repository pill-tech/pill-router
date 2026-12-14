import { cleanup, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import { ApiError } from "../api/errors"
import type { ApiProvider, ModelRoute, ProviderModel, ProviderModelsResponse } from "../api/types"
import { PICKER_LIMIT, failureWords, filterModels } from "../components/ModelPicker"
import { ProviderRow } from "../views/Accounts"
import { Routes, upstreamBody, upstreamOf } from "../views/Routes"
import { reply, stubFetchWithDemo, type Call } from "./fetch-demo"

const toastMock = vi.hoisted(() => Object.assign(vi.fn(), { error: vi.fn(), warning: vi.fn(), info: vi.fn(), success: vi.fn() }))
vi.mock("@ui-sdk/react/toast", async (orig) => ({ ...(await orig<object>()), toast: toastMock }))

const JARGON = /\b(ACP|SSE|SQLite|TOML|PKCE|CSRF|SSRF|mutex)\b/
const FLASH = "deepseek/deepseek-v4.1-flash-1214"

let calls: Call[]
beforeEach(() => {
  vi.clearAllMocks()
  window.history.replaceState(null, "", "/routes")
})
afterEach(() => {
  vi.unstubAllGlobals()
  window.history.replaceState(null, "", "/")
})

const providersNow = async () => (await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")).providers
const puts = () => calls.filter((c) => c.method === "PUT" && c.url.startsWith("/api/models/"))
const modelLists = () => calls.filter((c) => c.method === "GET" && /^\/api\/providers\/[^/]+\/models/.test(c.url))

/** Open New route from Accounts' "Add model" link for `provider`. */
async function openFromAccounts(provider: string | null = "openrouter") {
  window.history.replaceState(null, "", provider ? `/routes?new=1&provider=${provider}` : "/routes?new=1")
  render(<Routes />)
  return screen.findByRole("dialog", undefined, { timeout: 5000 })
}

describe("model search", () => {
  const list: ProviderModel[] = [
    { id: FLASH, display_name: "DeepSeek V4.1 Flash", image_generation: false },
    { id: "anthropic/claude-opus-5.5", display_name: "Claude Opus 5.5", image_generation: false },
    { id: "qwen/qwen-4-coder", image_generation: false },
  ]
  test("every word must match the id or the name, ignoring case", () => {
    expect(filterModels(list, "")).toHaveLength(3)
    expect(filterModels(list, "  ")).toHaveLength(3)
    expect(filterModels(list, "FLASH 1214").map((m) => m.id)).toEqual([FLASH])
    expect(filterModels(list, "claude opus").map((m) => m.id)).toEqual(["anthropic/claude-opus-5.5"])
    expect(filterModels(list, "coder qwen/").map((m) => m.id)).toEqual(["qwen/qwen-4-coder"])
    expect(filterModels(list, "opus flash")).toEqual([])
  })

  test("upstream helpers: differing names only, touched APIs only, blank sends the name", () => {
    const p = { model_aliases: { "claude-opus-5-5": "anthropic/claude-opus-5.5", same: "same" } } as unknown as ApiProvider
    expect(upstreamOf(p, "claude-opus-5-5")).toBe("anthropic/claude-opus-5.5")
    expect(upstreamOf(p, "same")).toBeNull()
    expect(upstreamOf(p, "other")).toBeNull()
    expect(upstreamOf(undefined, "x")).toBeNull()
    expect(upstreamBody(["a", "b"], {})).toBeUndefined()
    expect(upstreamBody(["a", "b"], { a: " x/y ", c: "z" })).toEqual({ a: "x/y" })
    expect(upstreamBody(["a"], { a: "  " })).toEqual({ a: null })
  })
})

describe("prototype keys", () => {
  test("a route or API named like an Object method never reads the prototype", () => {
    const p = { model_aliases: { real: "up/real" } } as unknown as ApiProvider
    for (const k of ["constructor", "toString", "valueOf", "hasOwnProperty", "__proto__"]) {
      expect(upstreamOf(p, k)).toBeNull()
      expect(upstreamBody([k], {})).toBeUndefined()
    }
    expect(upstreamOf(p, "real")).toBe("up/real")
    // An own key with such a name still works.
    const own = JSON.parse('{"__proto__": "x/y", "constructor": "a/b"}') as Record<string, string>
    expect(JSON.stringify(upstreamBody(["__proto__", "constructor"], own))).toBe('{"__proto__":"x/y","constructor":"a/b"}')
  })
})

describe("failure words", () => {
  test("the router's plain reason becomes a short sentence", () => {
    const e = (msg: string, status = 502) => new ApiError(status, "upstream_error", msg)
    expect(failureWords(e("could not list the models of `or`: credential was rejected"))).toBe("Its key was rejected.")
    expect(failureWords(e("could not list the models of `or`: timed out after 15s"))).toBe("Timed out loading models.")
    expect(failureWords(e("could not list the models of `or`: could not connect"))).toBe("Couldn't reach the API.")
    expect(failureWords(e("could not list the models of `or`: upstream returned HTTP 404"))).toBe("Couldn't load its models.")
    expect(failureWords(new ApiError(0, "network", "Can't reach the router"))).toBe("Can't reach the router.")
    expect(failureWords("weird")).toBe("Couldn't load its models.")
  })
})

describe("demo model lists", () => {
  test("lists, caches, refreshes and refuses like the router", async () => {
    const first = await demoFetch<ProviderModelsResponse>("GET", "/api/providers/openrouter/models?refresh=1")
    expect(first.models.length).toBeGreaterThan(400)
    expect(first.cached).toBe(false)
    const ids = first.models.map((m) => m.id)
    expect(ids).toEqual([...ids].sort((a, b) => a.localeCompare(b)))
    expect(ids).toContain(FLASH)
    expect((await demoFetch<ProviderModelsResponse>("GET", "/api/providers/openrouter/models")).cached).toBe(true)
    expect((await demoFetch<ProviderModelsResponse>("GET", "/api/providers/openrouter/models?refresh=true")).cached).toBe(false)
    await expect(demoFetch("GET", "/api/providers/nope/models")).rejects.toMatchObject({ status: 404 })
    await expect(demoFetch("GET", "/api/providers/openrouter/models?refresh=maybe")).rejects.toMatchObject({ status: 400 })
  })

  test("upstream models land with the route; an unknown API or an empty tier changes nothing", async () => {
    const tiers = [{ name: null, strategy: "strict_priority", target: { kind: "api_provider_pool", providers: ["openrouter"] } }]
    await expect(demoFetch("PUT", "/api/models/demo-ghost", { tiers, provider_upstream_models: { openrouter: "x/y", ghost: "x/y" } })).rejects.toBeInstanceOf(ApiError)
    expect((await providersNow()).find((p) => p.id === "openrouter")!.model_aliases["demo-ghost"]).toBeUndefined()
    await expect(demoFetch("GET", "/api/models/demo-ghost")).rejects.toMatchObject({ status: 404 })
    await expect(
      demoFetch("PUT", "/api/models/demo-empty", { tiers: [{ ...tiers[0], target: { kind: "api_provider_pool", providers: [] } }] })
    ).rejects.toMatchObject({ status: 400 })

    const r = await demoFetch<ModelRoute & { provider_upstream_models: Record<string, string | null> }>("PUT", "/api/models/demo-flash", {
      tiers,
      provider_upstream_models: { openrouter: FLASH },
    })
    expect(r.provider_upstream_models).toEqual({ openrouter: FLASH })
    expect((await providersNow()).find((p) => p.id === "openrouter")!.model_aliases["demo-flash"]).toBe(FLASH)
    await demoFetch("PUT", "/api/models/demo-flash", { tiers, provider_upstream_models: { openrouter: "demo-flash" } })
    expect((await providersNow()).find((p) => p.id === "openrouter")!.model_aliases["demo-flash"]).toBeUndefined()
    await demoFetch("DELETE", "/api/models/demo-flash")
  })
})

describe("Accounts: Add model", () => {
  test("an enabled custom API opens New route on it; a disabled one has no button", async () => {
    const p = (await providersNow()).find((x) => x.id === "openrouter")!
    const user = userEvent.setup()
    const on = render(<ProviderRow p={p} onEdit={() => {}} />)
    await user.click(screen.getByRole("button", { name: "Add model from OpenRouter" }))
    expect(window.location.pathname).toBe("/routes")
    expect(new URLSearchParams(window.location.search).get("new")).toBe("1")
    expect(new URLSearchParams(window.location.search).get("provider")).toBe("openrouter")
    on.unmount()
    render(<ProviderRow p={{ ...p, enabled: false }} onEdit={() => {}} />)
    expect(screen.queryByRole("button", { name: /^Add model/ })).toBeNull()
  })
})

describe("New route with custom APIs", () => {
  test("opens on the linked API, browses its models and maps a short name to the picked one", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openFromAccounts()
    await waitFor(() => expect(window.location.search).toBe(""))
    expect(within(dlg).getByRole("button", { name: "OpenRouter" })).toHaveAttribute("aria-pressed", "true")
    expect(within(dlg).getByRole("button", { name: "Anthropic API" })).toHaveAttribute("aria-pressed", "false")

    // A long list shows a bounded window.
    const list = await within(dlg).findByRole("list", { name: "OpenRouter models" }, { timeout: 5000 })
    expect(within(list).getAllByRole("listitem")).toHaveLength(PICKER_LIMIT)
    expect(within(dlg).getByText(/^Showing 80 of 4\d\d\. Type to narrow\.$/)).toBeInTheDocument()
    expect(modelLists().map((c) => c.url)).toEqual(["/api/providers/openrouter/models"])

    await user.type(within(dlg).getByLabelText("Search OpenRouter models"), "flash 1214")
    expect(within(dlg).getByText("1 match")).toBeInTheDocument()
    await user.click(within(list).getByRole("button", { name: /deepseek\/deepseek-v4\.1-flash-1214/ }))
    const name = within(dlg).getByLabelText("Model name") as HTMLInputElement
    const upstream = within(dlg).getByLabelText("Upstream model") as HTMLInputElement
    expect(name.value).toBe(FLASH)
    expect(upstream.value).toBe(FLASH)
    expect(within(list).getByRole("button", { name: /deepseek\/deepseek-v4\.1-flash-1214/ })).toHaveAttribute("aria-pressed", "true")

    // A shorter client name keeps asking OpenRouter for the picked model.
    await user.clear(name)
    await user.type(name, "deepseek-v4.1-flash")
    expect(upstream.value).toBe(FLASH)
    expect(upstream.placeholder).toBe("deepseek-v4.1-flash")
    await user.click(within(dlg).getByRole("button", { name: "Create" }))
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Route created", undefined))

    const put = puts()[0]!
    expect(put.url).toBe("/api/models/deepseek-v4.1-flash")
    expect(put.body).toEqual({
      tiers: [{ name: null, strategy: "strict_priority", target: { kind: "api_provider_pool", providers: ["openrouter"] } }],
      aliases: [],
      image_generation: false,
      provider_upstream_models: { openrouter: FLASH },
    })
    expect((await providersNow()).find((p) => p.id === "openrouter")!.model_aliases["deepseek-v4.1-flash"]).toBe(FLASH)

    // The new route shows where it goes upstream.
    await screen.findByRole("list", { name: "Tiers for deepseek-v4.1-flash" }, { timeout: 5000 })
    await waitFor(() => expect(document.querySelector(".m-up")?.textContent).toContain(FLASH))
    await demoFetch("DELETE", "/api/models/deepseek-v4.1-flash")
    await demoFetch("PUT", "/api/providers/openrouter", { ...(await providersNow()).find((p) => p.id === "openrouter")!, model_aliases: { "claude-opus-5-5": "anthropic/claude-opus-5.5" } })
  })

  test("keeping the slashed name sends it escaped, and a picked model's efforts come along", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openFromAccounts()
    const list = await within(dlg).findByRole("list", { name: "OpenRouter models" }, { timeout: 5000 })
    await user.type(within(dlg).getByLabelText("Search OpenRouter models"), "v4.1 pro")
    await user.click(within(list).getByRole("button", { name: /deepseek\/deepseek-v4\.1-pro/ }))
    await user.click(within(dlg).getByRole("button", { name: "Create" }))
    await waitFor(() => expect(puts()).toHaveLength(1))
    const put = puts()[0]!
    expect(put.url).toBe("/api/models/deepseek%2Fdeepseek-v4.1-pro")
    expect(put.body).toMatchObject({
      efforts: ["low", "medium", "high"],
      default_effort: "medium",
      image_generation: false,
      provider_upstream_models: { openrouter: "deepseek/deepseek-v4.1-pro" },
    })
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Route created", undefined))
    // Asking for itself stores no mapping.
    expect((await providersNow()).find((p) => p.id === "openrouter")!.model_aliases["deepseek/deepseek-v4.1-pro"]).toBeUndefined()
    await demoFetch("DELETE", "/api/models/deepseek%2Fdeepseek-v4.1-pro")
  })

  test("Create waits for a custom API; a typed name without picking leaves upstream models alone", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openFromAccounts()
    await user.type(within(dlg).getByLabelText("Model name"), "hand-typed-1")
    const create = within(dlg).getByRole("button", { name: "Create" })
    expect(create).toBeEnabled()
    await user.click(within(dlg).getByRole("button", { name: "OpenRouter" }))
    expect(create).toBeDisabled()
    expect(within(dlg).queryByRole("list", { name: "OpenRouter models" })).toBeNull()
    await user.click(within(dlg).getByRole("button", { name: "Anthropic API" }))
    await user.click(within(dlg).getByRole("button", { name: "OpenRouter" }))
    expect(create).toBeEnabled()
    // Two APIs: one upstream field each, and a choice of whose list to browse.
    expect(within(dlg).getByLabelText("Upstream model · Anthropic API")).toBeInTheDocument()
    expect(within(dlg).getByLabelText("Upstream model · OpenRouter")).toBeInTheDocument()
    await user.click(create)
    await waitFor(() => expect(puts()).toHaveLength(1))
    expect(puts()[0]!.body).toEqual({
      tiers: [{ name: null, strategy: "strict_priority", target: { kind: "api_provider_pool", providers: ["anthropic-api", "openrouter"] } }],
      aliases: [],
    })
    await demoFetch("DELETE", "/api/models/hand-typed-1")
  })

  test("an older router or a failing API leaves manual entry working, with a plain note", async () => {
    calls = stubFetchWithDemo({ "GET /api/providers/openrouter/models": reply(404, { error: { type: "not_found", message: "no route" } }) })
    const user = userEvent.setup()
    const old = await openFromAccounts()
    expect(await within(old).findByText("This router can't list models yet. Type the model name above.", undefined, { timeout: 5000 })).toBeInTheDocument()
    await user.type(within(old).getByLabelText("Model name"), "typed-by-hand")
    expect(within(old).getByRole("button", { name: "Create" })).toBeEnabled()
    expect(old.textContent).not.toMatch(JARGON)
    cleanup()
    vi.unstubAllGlobals()

    calls = stubFetchWithDemo({
      "GET /api/providers/openrouter/models": reply(502, { error: { type: "upstream_error", message: "could not list the models of `openrouter`: credential was rejected" } }),
    })
    const dlg = await openFromAccounts()
    expect(await within(dlg).findByText("Its key was rejected. Type the model name above, or refresh.", undefined, { timeout: 5000 })).toBeInTheDocument()
    expect(dlg.textContent).not.toMatch(JARGON)
    await user.click(within(dlg).getByRole("button", { name: "Refresh models from OpenRouter" }))
    await waitFor(() => expect(modelLists().map((c) => c.url)).toContain("/api/providers/openrouter/models?refresh=1"))
    await user.type(within(dlg).getByLabelText("Model name"), "still-works")
    expect(within(dlg).getByRole("button", { name: "Create" })).toBeEnabled()
  })

  test("a single enabled API is picked for you; none at all points to Accounts", async () => {
    const or = (await providersNow()).find((p) => p.id === "openrouter")!
    const off = { ...(await providersNow()).find((p) => p.id === "openai-api")!, enabled: false }
    calls = stubFetchWithDemo({ "GET /api/providers": { providers: [off, or] } })
    const one = await openFromAccounts(null)
    expect(within(one).getByRole("button", { name: "OpenRouter" })).toHaveAttribute("aria-pressed", "true")
    expect(within(one).getByRole("button", { name: "OpenAI API" })).toHaveAttribute("aria-pressed", "false")
    cleanup()
    vi.unstubAllGlobals()

    calls = stubFetchWithDemo({ "GET /api/providers": { providers: [] } })
    const user = userEvent.setup()
    const none = await openFromAccounts("openrouter")
    expect(within(none).getByText("No custom APIs yet.")).toBeInTheDocument()
    expect(within(none).getByRole("link", { name: "Add one in Accounts" })).toHaveAttribute("href", "/accounts")
    await user.type(within(none).getByLabelText("Model name"), "nowhere")
    expect(within(none).getByRole("button", { name: "Create" })).toBeDisabled()
  })
})

describe("picker keyboard and layout", () => {
  test("Model name and Upstream model come before the list, so the notes point the right way", async () => {
    stubFetchWithDemo()
    const dlg = await openFromAccounts()
    const search = await within(dlg).findByLabelText("Search OpenRouter models", undefined, { timeout: 5000 })
    const before = (a: Element, b: Element) => !!(a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING)
    expect(before(within(dlg).getByLabelText("Model name"), search)).toBe(true)
    expect(before(within(dlg).getByLabelText("Upstream model"), search)).toBe(true)
    expect(before(search, within(dlg).getByLabelText("Aliases"))).toBe(true)
  })

  test("Enter in the search never creates the route", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openFromAccounts()
    const list = await within(dlg).findByRole("list", { name: "OpenRouter models" }, { timeout: 5000 })
    const search = within(dlg).getByLabelText("Search OpenRouter models")
    await user.type(search, "flash 1214")
    await user.click(within(list).getByRole("button", { name: /deepseek\/deepseek-v4\.1-flash-1214/ }))
    expect(within(dlg).getByRole("button", { name: "Create" })).toBeEnabled()
    await user.clear(search)
    await user.type(search, "pro{Enter}")
    await new Promise((r) => setTimeout(r, 300))
    expect(puts()).toHaveLength(0)
    expect(toastMock).not.toHaveBeenCalled()
    expect(screen.getByRole("dialog")).toBe(dlg)
  })

  test("the list is one tab stop; arrows, Home and End move inside it", async () => {
    stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openFromAccounts()
    const list = await within(dlg).findByRole("list", { name: "OpenRouter models" }, { timeout: 5000 })
    const rows = () => within(list).getAllByRole("button")
    expect(rows().filter((b) => b.tabIndex === 0)).toHaveLength(1)
    await user.click(within(dlg).getByLabelText("Search OpenRouter models"))
    await user.tab()
    expect(document.activeElement).toBe(within(dlg).getByRole("button", { name: "Refresh models from OpenRouter" }))
    await user.tab()
    expect(document.activeElement).toBe(rows()[0])
    await user.keyboard("{ArrowDown}{ArrowDown}")
    expect(document.activeElement).toBe(rows()[2])
    await user.keyboard("{ArrowUp}")
    expect(document.activeElement).toBe(rows()[1])
    await user.keyboard("{End}")
    expect(document.activeElement).toBe(rows()[PICKER_LIMIT - 1])
    await user.keyboard("{Home}")
    expect(document.activeElement).toBe(rows()[0])
    await user.keyboard("{ArrowUp}")
    expect(document.activeElement).toBe(rows()[0])
    // One Tab leaves the list for the next field.
    await user.keyboard("{ArrowDown}")
    await user.tab()
    expect(document.activeElement).toBe(within(dlg).getByLabelText("Aliases"))
    await user.tab({ shift: true })
    expect(document.activeElement).toBe(rows()[1])
  })

  test("Refresh applies once, to the API it was pressed on", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openFromAccounts()
    await within(dlg).findByRole("list", { name: "OpenRouter models" }, { timeout: 5000 })
    await user.click(within(dlg).getByRole("button", { name: "Anthropic API" }))
    await user.click(within(dlg).getByRole("button", { name: "Refresh models from OpenRouter" }))
    await waitFor(() => expect(modelLists().map((c) => c.url)).toContain("/api/providers/openrouter/models?refresh=1"))
    await within(dlg).findByRole("list", { name: "OpenRouter models" }, { timeout: 5000 })
    // Unpicking OpenRouter browses the next API, from its cache as usual.
    await user.click(within(dlg).getByRole("button", { name: "OpenRouter" }))
    await within(dlg).findByRole("list", { name: "Anthropic API models" }, { timeout: 5000 })
    expect(modelLists().map((c) => c.url).filter((u) => u.startsWith("/api/providers/anthropic-api/"))).toEqual(["/api/providers/anthropic-api/models"])
    // Back on OpenRouter: no second forced refresh.
    await user.click(within(dlg).getByRole("button", { name: "OpenRouter" }))
    await user.click(within(dlg).getByRole("button", { name: "Anthropic API" }))
    await within(dlg).findByRole("list", { name: "OpenRouter models" }, { timeout: 5000 })
    expect(modelLists().filter((c) => c.url.includes("refresh=1"))).toHaveLength(1)
  })
})

describe("editing a route in place", () => {
  test("aliases and one API's upstream model save together; untouched APIs are left out", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Routes />)
    await screen.findByRole("list", { name: "Tiers for claude-opus-5-5" }, { timeout: 5000 })
    // Read-only rows show where a differing upstream name goes.
    await waitFor(() => expect([...document.querySelectorAll(".m-up")].map((e) => e.textContent)).toEqual([
      "→ asks for anthropic.claude-opus-5-5-v1",
      "→ asks for anthropic/claude-opus-5.5",
    ]))

    await user.click(screen.getByRole("button", { name: "Edit" }))
    const aliases = screen.getByLabelText("Aliases") as HTMLInputElement
    expect(aliases.value).toBe("opus")
    await user.clear(aliases)
    await user.type(aliases, "opus, opus-latest")
    expect((screen.getByLabelText("Upstream model · AWS Bedrock") as HTMLInputElement).value).toBe("anthropic.claude-opus-5-5-v1")
    expect((screen.getByLabelText("Upstream model · Anthropic API") as HTMLInputElement).placeholder).toBe("claude-opus-5-5")
    const or = screen.getByLabelText("Upstream model · OpenRouter") as HTMLInputElement
    expect(or.value).toBe("anthropic/claude-opus-5.5")
    await user.clear(or)
    await user.type(or, "anthropic/claude-opus-5.5-0105")
    await user.click(screen.getByRole("button", { name: "Save" }))
    await waitFor(() => expect(puts()).toHaveLength(1))
    const body = puts()[0]!.body as Record<string, unknown>
    expect(body.aliases).toEqual(["opus", "opus-latest"])
    expect(body.provider_upstream_models).toEqual({ openrouter: "anthropic/claude-opus-5.5-0105" })
    expect("efforts" in body).toBe(false)
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Route saved", undefined))
    expect((await providersNow()).find((p) => p.id === "openrouter")!.model_aliases["claude-opus-5-5"]).toBe("anthropic/claude-opus-5.5-0105")
  })

  test("a Custom APIs tier with no API cannot be saved", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    window.history.replaceState(null, "", "/routes?model=claude-sonnet-5-5")
    render(<Routes />)
    await screen.findByRole("list", { name: "Tiers for claude-sonnet-5-5" }, { timeout: 5000 })
    await user.click(screen.getByRole("button", { name: "Edit" }))
    const group = screen.getByRole("group", { name: "Members of tier 2" })
    await user.click(within(group).getByRole("button", { name: "Anthropic API" }))
    expect(screen.getByRole("button", { name: "Save" })).toBeEnabled()
    await user.click(within(group).getByRole("button", { name: "AWS Bedrock" }))
    expect(screen.getByRole("button", { name: "Save" })).toBeDisabled()
    expect(screen.getByText("Pick at least one custom API")).toHaveAttribute("role", "status")
    expect(screen.queryByLabelText(/^Upstream model/)).toBeNull()
    await user.click(within(group).getByRole("button", { name: "AWS Bedrock" }))
    expect(screen.getByRole("button", { name: "Save" })).toBeEnabled()
  })
})
