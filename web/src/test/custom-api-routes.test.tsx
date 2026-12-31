import { cleanup, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import { ApiError } from "../api/errors"
import type { ApiProvider, ModelRoute, ProviderModel, ProviderModelsResponse } from "../api/types"
import { filterModels, listReason } from "../lib/modelSources"
import { ProviderRow } from "../views/Accounts"
import { Routes, upstreamBody, upstreamOf } from "../views/Routes"
import { stubFetchWithDemo, undoAtEnd, type Call } from "./fetch-demo"

const toastMock = vi.hoisted(() => Object.assign(vi.fn(), { error: vi.fn(), warning: vi.fn(), info: vi.fn(), success: vi.fn() }))
vi.mock("@ui-sdk/react/toast", async (orig) => ({ ...(await orig<object>()), toast: toastMock }))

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

/** Open New route from a `/routes?new=1&provider=<id>` link (nothing in the portal makes one now). */
async function openFromAccounts(provider: string | null = "openrouter") {
  window.history.replaceState(null, "", provider ? `/routes?new=1&provider=${provider}` : "/routes?new=1")
  render(<Routes />)
  return screen.findByRole("dialog")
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

describe("why a list couldn't be read", () => {
  test("the router's reason becomes a few plain words", () => {
    expect(listReason("credential was rejected")).toBe("Key rejected")
    expect(listReason("timed out after 15s")).toBe("Timed out")
    expect(listReason("could not connect")).toBe("Couldn't connect")
    expect(listReason("upstream returned HTTP 500")).toBe("HTTP 500")
    expect(listReason("model discovery is off (`[catalog] enabled = false`)")).toBe("Model discovery is off")
    expect(listReason("the answer was not a list")).toBe("The answer was not a list")
    expect(listReason(undefined)).toBe("")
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
    undoAtEnd(() => demoFetch("DELETE", "/api/models/demo-flash"))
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
  })
})

describe("Accounts: an API's model count", () => {
  test("is a value that leads to its routes; a router that doesn't say shows none; nothing about models is set here", async () => {
    const p = (await providersNow()).find((x) => x.id === "openrouter")!
    const one = render(<ProviderRow p={p} models={12} onEdit={() => {}} />)
    expect(screen.getByText("12 models")).toHaveAttribute("href", "/routes?api=openrouter")
    for (const name of [/^Add models/, /^Refresh/]) expect(screen.queryByRole("button", { name })).toBeNull()
    expect(screen.queryByText("Discovery")).toBeNull()
    one.unmount()
    const single = render(<ProviderRow p={p} models={1} onEdit={() => {}} />)
    expect(screen.getByText("1 model")).toBeInTheDocument()
    single.unmount()
    render(<ProviderRow p={p} onEdit={() => {}} />)
    expect(screen.queryByText(/models?$/)).toBeNull()
  })
})

describe("New route with custom APIs", () => {
  test("a typed short name maps to a different upstream model at the linked API", async () => {
    undoAtEnd(() => demoFetch("DELETE", "/api/models/deepseek-v4.1-flash"))
    undoAtEnd(async () => {
      const or = (await providersNow()).find((p) => p.id === "openrouter")!
      await demoFetch("PUT", "/api/providers/openrouter", { ...or, model_aliases: { "claude-opus-5-5": "anthropic/claude-opus-5.5" } })
    })
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openFromAccounts()
    await waitFor(() => expect(window.location.search).toBe(""))
    expect(within(dlg).getByRole("button", { name: "OpenRouter" })).toHaveAttribute("aria-pressed", "true")
    await user.type(within(dlg).getByLabelText("Model name"), "deepseek-v4.1-flash")
    const upstream = within(dlg).getByLabelText("Upstream model") as HTMLInputElement
    expect(upstream.placeholder).toBe("deepseek-v4.1-flash")
    await user.type(upstream, FLASH)
    await user.click(within(dlg).getByRole("button", { name: "Create" }))
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Route created", undefined))
    const put = puts()[0]!
    expect(put.url).toBe("/api/models/deepseek-v4.1-flash")
    expect(put.body).toEqual({
      tiers: [{ name: null, strategy: "strict_priority", target: { kind: "api_provider_pool", providers: ["openrouter"] } }],
      aliases: [],
      provider_upstream_models: { openrouter: FLASH },
    })
    expect((await providersNow()).find((p) => p.id === "openrouter")!.model_aliases["deepseek-v4.1-flash"]).toBe(FLASH)
  })

  test("Create waits for a custom API; a typed name without picking leaves upstream models alone", async () => {
    undoAtEnd(() => demoFetch("DELETE", "/api/models/hand-typed-1"))
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openFromAccounts()
    await user.type(within(dlg).getByLabelText("Model name"), "hand-typed-1")
    const create = within(dlg).getByRole("button", { name: "Create" })
    expect(create).toBeEnabled()
    await user.click(within(dlg).getByRole("button", { name: "OpenRouter" }))
    expect(create).toBeDisabled()
    await user.click(within(dlg).getByRole("button", { name: "Anthropic API" }))
    await user.click(within(dlg).getByRole("button", { name: "OpenRouter" }))
    expect(create).toBeEnabled()
    // Two APIs: one upstream field each.
    expect(within(dlg).getByLabelText("Upstream model · Anthropic API")).toBeInTheDocument()
    expect(within(dlg).getByLabelText("Upstream model · OpenRouter")).toBeInTheDocument()
    await user.click(create)
    await waitFor(() => expect(puts()).toHaveLength(1))
    expect(puts()[0]!.body).toEqual({
      tiers: [{ name: null, strategy: "strict_priority", target: { kind: "api_provider_pool", providers: ["anthropic-api", "openrouter"] } }],
      aliases: [],
    })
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

describe("editing a route in place", () => {
  test("aliases and one API's upstream model save together; untouched APIs are left out", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Routes />)
    await screen.findByRole("list", { name: "Tiers for claude-opus-5-5" })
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
    await screen.findByRole("list", { name: "Tiers for claude-sonnet-5-5" })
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
