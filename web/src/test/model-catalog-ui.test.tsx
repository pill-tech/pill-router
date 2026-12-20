import { act, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiProvider, CatalogRefreshSummary, ModelRoute, ModelsListResponse, RouteTestReport } from "../api/types"
import { refreshCatalog } from "../lib/catalog"
import { Accounts, ProviderRow, discoveryTitle } from "../views/Accounts"
import { Routes } from "../views/Routes"
import { reply, stubFetchWithDemo, type Call } from "./fetch-demo"

const toastMock = vi.hoisted(() => Object.assign(vi.fn(), { error: vi.fn(), warning: vi.fn(), info: vi.fn(), success: vi.fn() }))
vi.mock("@ui-sdk/react/toast", async (orig) => ({ ...(await orig<object>()), toast: toastMock }))

const JARGON = /\b(ACP|SSE|SQLite|TOML|PKCE|mutex)\b/

let calls: Call[]
beforeEach(() => {
  vi.clearAllMocks()
  window.history.replaceState(null, "", "/routes")
})
afterEach(() => {
  vi.unstubAllGlobals()
  window.history.replaceState(null, "", "/")
})

/** A copy of `o` without `keys`, like a router that predates them. */
const without = <T extends object>(o: T, keys: string[]) => Object.fromEntries(Object.entries(o).filter(([k]) => !keys.includes(k)))

/** Route GETs (`/api/models/{model}`), not the list or the refresh. */
const routeGets = () => calls.filter((c) => c.method === "GET" && /^\/api\/models\/(?!refresh$)/.test(c.url))
const tiersOf = (model: string) => screen.findByRole("list", { name: `Tiers for ${model}` }, { timeout: 5000 })

const summary = (over: Partial<CatalogRefreshSummary> = {}): CatalogRefreshSummary => ({
  enabled: true,
  refreshed_sources: [{ source_kind: "subscription", source_id: "codex-pro-1", models: 6 }],
  discovered_models: 6,
  pruned: 0,
  last_refresh_at: "2026-12-13T09:00:00Z",
  errors: [],
  ...over,
})

describe("route fetching", () => {
  test("only the selected route is fetched, never one request per model", async () => {
    calls = stubFetchWithDemo()
    render(<Routes />)
    await tiersOf("claude-opus-5-5")
    await act(async () => {})
    const list = await demoFetch<ModelsListResponse>("GET", "/api/models")
    expect(list.models.length).toBeGreaterThan(5)
    expect(routeGets().map((c) => c.url)).toEqual(["/api/models/claude-opus-5-5"])
  })

  test("a slow reply for the previous model never replaces the one now selected", async () => {
    const gate: { release?: () => void } = {}
    calls = stubFetchWithDemo()
    const demo = globalThis.fetch as unknown as (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        if (String(input) === "/api/models/claude-opus-5-5") {
          await new Promise<void>((r) => (gate.release = r))
          if (init?.signal?.aborted) throw new DOMException("aborted", "AbortError")
        }
        return demo(input, init)
      })
    )
    const user = userEvent.setup()
    render(<Routes />)
    await screen.findByRole("radiogroup", { name: "Route source" }, { timeout: 5000 })
    await user.click(screen.getByRole("radio", { name: "Discovered" }))
    await tiersOf("gpt-6.3-astra")
    await act(async () => gate.release?.())
    await act(async () => {})
    expect(screen.getByRole("list", { name: "Tiers for gpt-6.3-astra" })).toBeInTheDocument()
    expect(screen.queryByRole("list", { name: "Tiers for claude-opus-5-5" })).toBeNull()
  })
})

describe("source filter", () => {
  test("All, Custom and Discovered narrow the picker and keep a visible model selected", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Routes />)
    const filter = await screen.findByRole("radiogroup", { name: "Route source" }, { timeout: 5000 })
    expect(within(filter).getAllByRole("radio").map((r) => r.textContent)).toEqual(["All", "Custom", "Discovered"])
    await tiersOf("claude-opus-5-5")
    await user.click(within(filter).getByRole("radio", { name: "Discovered" }))
    await tiersOf("gpt-6.3-astra")
    await user.click(within(filter).getByRole("radio", { name: "Custom" }))
    await tiersOf("claude-opus-5-5")
  })

  test("an older router (no source, wildcards or catalog) gets no filter and no wildcard section", async () => {
    const old = await demoFetch<ModelsListResponse>("GET", "/api/models")
    const models = old.models.filter((m) => m.source === "explicit").map((m) => without(m, ["source", "discovered_from"]))
    const bare = without(await demoFetch<ModelRoute>("GET", "/api/models/claude-opus-5-5"), ["source", "efforts", "default_effort"])
    calls = stubFetchWithDemo({ "GET /api/models": { models }, "GET /api/models/claude-opus-5-5": bare })
    render(<Routes />)
    await tiersOf("claude-opus-5-5")
    expect(screen.queryByRole("radiogroup", { name: "Route source" })).toBeNull()
    expect(screen.getByRole("button", { name: "Edit" })).toBeInTheDocument()
    expect(screen.queryByRole("heading", { name: "Wildcard fallbacks" })).toBeNull()
    expect(screen.getByRole("button", { name: "Refresh catalog" })).toBeInTheDocument()
  })
})

describe("discovered routes", () => {
  test("show where they came from, pin with their tiers, and never offer Delete", async () => {
    calls = stubFetchWithDemo()
    window.history.replaceState(null, "", "/routes?model=gpt-6.3-astra")
    const user = userEvent.setup()
    render(<Routes />)
    await tiersOf("gpt-6.3-astra")
    const meta = document.querySelector(".route-meta")!
    expect(within(meta as HTMLElement).getByText("Discovered")).toHaveClass("tag", "tag-mu")
    expect(meta.textContent).toContain("From OpenAI Pro #1, OpenAI Pro #2")
    expect(screen.queryByRole("button", { name: "Edit" })).toBeNull()

    await user.click(screen.getByRole("button", { name: "Pin route" }))
    expect(screen.queryByRole("button", { name: "Delete route" })).toBeNull()
    await user.click(screen.getByRole("button", { name: "Save" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true))
    const put = calls.find((c) => c.method === "PUT")!
    expect(put.url).toBe("/api/models/gpt-6.3-astra")
    const body = put.body as Record<string, unknown>
    expect(body).toMatchObject({ aliases: [], image_generation: false, tiers: [{ strategy: "optimal_default", target: { kind: "subscription_pool", provider: "codex", accounts: [] } }] })
    // Untouched efforts are left out so the router decides; nothing is wiped by accident.
    expect("efforts" in body).toBe(false)
    expect("default_effort" in body).toBe(false)
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Route pinned", undefined))

    // Pinned: an explicit route now, so it can be edited and deleted.
    const edit = await screen.findByRole("button", { name: "Edit" }, { timeout: 5000 })
    expect((await demoFetch<ModelRoute>("GET", "/api/models/gpt-6.3-astra")).source).toEqual({ kind: "explicit" })
    await user.click(edit)
    await user.click(screen.getByRole("button", { name: "Delete route" }))
    const dlg = await screen.findByRole("alertdialog")
    expect(dlg.textContent).toContain("Removes this custom route")
    await user.click(within(dlg).getByRole("button", { name: "Delete route" }))
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Route deleted", undefined))
    // Deleting the pin hands the name back to the discovered model.
    const back = await demoFetch<ModelRoute>("GET", "/api/models/gpt-6.3-astra")
    expect(back.source).toMatchObject({ kind: "discovered", source_kind: "subscription" })
  })

  test("pinning under the Discovered filter keeps the pinned model in view", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Routes />)
    const filter = await screen.findByRole("radiogroup", { name: "Route source" }, { timeout: 5000 })
    await user.click(within(filter).getByRole("radio", { name: "Discovered" }))
    // No ?model=: the filter shows the first discovered model by fallback.
    await tiersOf("gpt-6.3-astra")
    await user.click(screen.getByRole("button", { name: "Pin route" }))
    // The demo matches the router: a discovered route carries no efforts of its own.
    expect((screen.getByLabelText("Reasoning efforts") as HTMLInputElement).value).toBe("")
    expect((screen.getByLabelText("Default effort") as HTMLInputElement).value).toBe("")
    await user.click(screen.getByRole("button", { name: "Save" }))
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Route pinned", undefined))
    await screen.findByRole("button", { name: "Edit" }, { timeout: 5000 })
    expect(screen.getByRole("list", { name: "Tiers for gpt-6.3-astra" })).toBeInTheDocument()
    expect(within(filter).getByRole("radio", { name: "All" })).toBeChecked()
    expect(window.location.search).toBe("?model=gpt-6.3-astra")
    await demoFetch("DELETE", "/api/models/gpt-6.3-astra")
  })

  test("creating a route under the Discovered filter shows the new route", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Routes />)
    const filter = await screen.findByRole("radiogroup", { name: "Route source" }, { timeout: 5000 })
    await user.click(within(filter).getByRole("radio", { name: "Discovered" }))
    await tiersOf("gpt-6.3-astra")
    await user.click(screen.getByRole("button", { name: "New route" }))
    const dlg = await screen.findByRole("dialog")
    await user.type(within(dlg).getByLabelText("Model name"), "kimi-k3")
    await user.click(within(dlg).getByRole("button", { name: "Create" }))
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Route created", undefined))
    await tiersOf("kimi-k3")
    expect(within(filter).getByRole("radio", { name: "All" })).toBeChecked()
    expect(window.location.search).toBe("?model=kimi-k3")
    await demoFetch("DELETE", "/api/models/kimi-k3")
  })

  test("a listed model that now resolves by wildcard can be pinned, not deleted", async () => {
    const r = await demoFetch<ModelRoute>("GET", "/api/models/claude-opus-5-5")
    const wild: ModelRoute = { ...r, aliases: [], efforts: [], default_effort: null, source: { kind: "wildcard", pattern: "claude-*", builtin: true } }
    calls = stubFetchWithDemo({ "GET /api/models/claude-opus-5-5": wild })
    const user = userEvent.setup()
    render(<Routes />)
    await tiersOf("claude-opus-5-5")
    const meta = document.querySelector(".route-meta") as HTMLElement
    expect(within(meta).getByText("Wildcard")).toHaveClass("tag", "tag-mu")
    expect(within(meta).getByText("claude-*")).toHaveClass("mono")
    expect(screen.queryByRole("button", { name: "Edit" })).toBeNull()
    await user.click(screen.getByRole("button", { name: "Pin route" }))
    expect(screen.queryByRole("button", { name: "Delete route" })).toBeNull()
  })

  test("Retry after a route fails to load reloads the list too", async () => {
    calls = stubFetchWithDemo({ "GET /api/models/claude-opus-5-5": reply(404, { error: { type: "not_found", message: "model not found" } }) })
    const user = userEvent.setup()
    render(<Routes />)
    const alert = await screen.findByText(/Couldn't load this route/, undefined, { timeout: 5000 })
    const lists = () => calls.filter((c) => c.method === "GET" && c.url === "/api/models").length
    const before = lists()
    await user.click(within(alert.closest(".err") as HTMLElement).getByRole("button", { name: "Retry" }))
    // A route deleted in another tab: a reloaded list drops it instead of retrying the same 404.
    await waitFor(() => expect(lists()).toBeGreaterThan(before))
  })

  test("New route refuses a name that already has a route", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Routes />)
    await tiersOf("claude-opus-5-5")
    await user.click(screen.getByRole("button", { name: "New route" }))
    const dlg = await screen.findByRole("dialog")
    await user.type(within(dlg).getByLabelText("Model name"), "claude-opus-5-5")
    await user.click(within(dlg).getByRole("button", { name: "Create" }))
    expect(await within(dlg).findByRole("alert")).toHaveTextContent("A route with that name already exists")
    expect(calls.some((c) => c.method === "PUT")).toBe(false)
  })

  test("New route refuses an alias or a discovered name too: creating it would replace what clients call", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Routes />)
    await tiersOf("claude-opus-5-5")
    const list = await demoFetch<ModelsListResponse>("GET", "/api/models")
    const discovered = list.models.find((m) => m.source === "discovered")!.model
    await user.click(screen.getByRole("button", { name: "New route" }))
    const dlg = await screen.findByRole("dialog")
    const name = within(dlg).getByLabelText("Model name")
    for (const taken of ["opus", discovered]) {
      await user.clear(name)
      await user.type(name, taken)
      await user.click(within(dlg).getByRole("button", { name: "Create" }))
      expect(await within(dlg).findByRole("alert")).toHaveTextContent("That name is already routed")
    }
    expect(calls.some((c) => c.method === "PUT")).toBe(false)
  })

  test("New route refuses an alias a client can already call, naming it", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Routes />)
    await tiersOf("claude-opus-5-5")
    await user.click(screen.getByRole("button", { name: "New route" }))
    const dlg = await screen.findByRole("dialog")
    await user.type(within(dlg).getByLabelText("Model name"), "kimi-k3")
    const aliases = within(dlg).getByLabelText("Aliases")
    await user.type(aliases, "kimi, opus, claude-opus-5-5")
    await user.click(within(dlg).getByRole("button", { name: "Create" }))
    expect(await within(dlg).findByRole("alert")).toHaveTextContent("Already routed: opus, claude-opus-5-5")
    expect(calls.some((c) => c.method === "PUT")).toBe(false)
    // Editing the aliases clears it; free ones create the route.
    await user.clear(aliases)
    expect(within(dlg).queryByRole("alert")).toBeNull()
    await user.type(aliases, "kimi")
    await user.click(within(dlg).getByRole("button", { name: "Create" }))
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Route created", undefined))
    const put = calls.find((c) => c.method === "PUT")!
    expect(put.url).toBe("/api/models/kimi-k3")
    await demoFetch("DELETE", "/api/models/kimi-k3")
  })
})

describe("efforts", () => {
  test("only edited effort keys are sent; an emptied field clears", async () => {
    calls = stubFetchWithDemo()
    window.history.replaceState(null, "", "/routes?model=gpt-6-astra")
    const user = userEvent.setup()
    render(<Routes />)
    await tiersOf("gpt-6-astra")
    const meta = document.querySelector(".route-meta")!
    expect(meta.textContent).toContain("Efforts low, medium, high")
    expect(meta.textContent).toContain("Default medium")

    await user.click(screen.getByRole("button", { name: "Edit" }))
    const efforts = screen.getByLabelText("Reasoning efforts") as HTMLInputElement
    expect(efforts.value).toBe("low, medium, high")
    expect((screen.getByLabelText("Default effort") as HTMLInputElement).value).toBe("medium")
    await user.clear(efforts)
    await user.type(efforts, "medium, high")
    await user.click(screen.getByRole("button", { name: "Save" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true))
    const first = calls.find((c) => c.method === "PUT")!.body as Record<string, unknown>
    expect(first.efforts).toEqual(["medium", "high"])
    expect("default_effort" in first).toBe(false)
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Route saved", undefined))

    await user.click(await screen.findByRole("button", { name: "Edit" }))
    await user.clear(screen.getByLabelText("Reasoning efforts"))
    await user.clear(screen.getByLabelText("Default effort"))
    await user.click(screen.getByRole("button", { name: "Save" }))
    await waitFor(() => expect(calls.filter((c) => c.method === "PUT").length).toBe(2))
    const second = calls.filter((c) => c.method === "PUT")[1]!.body as Record<string, unknown>
    expect(second.efforts).toEqual([])
    expect(second.default_effort).toBeNull()

    // Put the demo back for the rest of the file.
    await demoFetch("PUT", "/api/models/gpt-6-astra", { tiers: second.tiers, aliases: [], efforts: ["low", "medium", "high"], default_effort: "medium" })
  })

  test("the demo keeps left-out efforts like the router, and clears on null", async () => {
    const r = await demoFetch<ModelRoute>("GET", "/api/models/gpt-6-astra")
    const kept = await demoFetch<ModelRoute>("PUT", "/api/models/gpt-6-astra", { tiers: r.tiers, aliases: r.aliases })
    expect(kept.efforts).toEqual(["low", "medium", "high"])
    expect(kept.default_effort).toBe("medium")
    const narrowed = await demoFetch<ModelRoute>("PUT", "/api/models/gpt-6-astra", { tiers: r.tiers, aliases: r.aliases, efforts: ["high"] })
    expect(narrowed.default_effort).toBeNull()
    const cleared = await demoFetch<ModelRoute>("PUT", "/api/models/gpt-6-astra", { tiers: r.tiers, aliases: r.aliases, efforts: null })
    expect(cleared.efforts).toEqual([])
    await expect(demoFetch("PUT", "/api/models/gpt-6-astra", { tiers: r.tiers, efforts: ["low"], default_effort: "max" })).rejects.toMatchObject({ status: 400 })
    await demoFetch("PUT", "/api/models/gpt-6-astra", { tiers: r.tiers, aliases: r.aliases, efforts: ["low", "medium", "high"], default_effort: "medium" })
    // A discovered-only model has nothing in the config to delete.
    await expect(demoFetch("DELETE", "/api/models/deepseek-v4")).rejects.toMatchObject({ status: 404 })
  })
})

describe("Refresh catalog", () => {
  test("refreshes every source and says how many models came back", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Routes />)
    await tiersOf("claude-opus-5-5")
    await user.click(screen.getByRole("button", { name: "Refresh catalog" }))
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Catalog refreshed", { description: expect.stringMatching(/^\d+ models from \d+ sources$/) }))
    const post = calls.find((c) => c.method === "POST" && c.url === "/api/models/refresh")!
    expect(post.body).toEqual({})
    // The list reloads afterwards.
    await waitFor(() => expect(calls.filter((c) => c.method === "GET" && c.url === "/api/models").length).toBeGreaterThan(1))
  })

  test("partial errors, total failure, discovery off and an older router each get their own toast", async () => {
    const timedOut = { source_kind: "api_provider" as const, source_id: "openrouter", message: "request timed out" }
    stubFetchWithDemo({ "POST /api/models/refresh": summary({ errors: [timedOut] }) })
    await refreshCatalog()
    expect(toastMock.warning).toHaveBeenCalledWith("Catalog refreshed with errors", { description: "1 source failed: request timed out" })

    stubFetchWithDemo({ "POST /api/models/refresh": summary({ refreshed_sources: [], discovered_models: 0, errors: [{ ...timedOut, message: "could not connect" }] }) })
    await refreshCatalog()
    expect(toastMock.warning).toHaveBeenCalledWith("Catalog refresh failed", { description: "could not connect" })

    stubFetchWithDemo({ "POST /api/models/refresh": summary({ enabled: false, refreshed_sources: [], discovered_models: 0 }) })
    await refreshCatalog()
    expect(toastMock.info).toHaveBeenCalledWith("Model discovery is off", undefined)

    stubFetchWithDemo({ "POST /api/models/refresh": reply(405, null) })
    await expect(refreshCatalog()).resolves.toBeNull()
    expect(toastMock.error).toHaveBeenCalledWith("Catalog refresh failed", { description: "This router version doesn't support that yet" })
  })

  test("the demo refreshes one source, and refuses unknown or opted-out ones", async () => {
    const one = await demoFetch<CatalogRefreshSummary>("POST", "/api/models/refresh", { source_kind: "api_provider", source_id: "openrouter" })
    expect(one.refreshed_sources).toEqual([{ source_kind: "api_provider", source_id: "openrouter", models: 1 }])
    const all = await demoFetch<CatalogRefreshSummary>("POST", "/api/models/refresh", {})
    // Antigravity accounts are listed through their probe; Muse stays passive.
    expect(all.passive_sources?.some((p) => p.provider === "antigravity")).toBe(false)
    expect(all.passive_sources?.some((p) => p.provider === "muse")).toBe(true)
    expect(all.refreshed_sources.some((r) => r.source_id === "ag-ultra-1")).toBe(true)
    await expect(demoFetch("POST", "/api/models/refresh", { source_id: "nope" })).rejects.toMatchObject({ status: 404 })
    await expect(demoFetch("POST", "/api/models/refresh", { source_kind: "api_provider", source_id: "anthropic-api" })).rejects.toMatchObject({ status: 400 })
  })
})

describe("Day-0 wildcard testing", () => {
  test("any model name can be tested, and the source says where its route came from", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Routes />)
    await tiersOf("claude-opus-5-5")
    const name = screen.getByRole("textbox", { name: "Model" }) as HTMLInputElement
    expect(name.value).toBe("claude-opus-5-5")
    await user.click(screen.getByRole("button", { name: "Test route" }))
    const source = await screen.findByText("Source")
    expect(source.nextElementSibling).toHaveTextContent("Custom route")

    await user.clear(name)
    await user.type(name, "gpt-6.4-new")
    await user.click(screen.getByRole("button", { name: "Test route" }))
    await waitFor(() => expect(calls.filter((c) => c.url === "/api/route/test").at(-1)?.body).toMatchObject({ model: "gpt-6.4-new" }))
    const dd = (await screen.findByText("Source")).nextElementSibling!
    await waitFor(() => expect(dd).toHaveTextContent("Wildcard · gpt-* · built-in"))
    expect(within(dd as HTMLElement).getByText("gpt-*")).toHaveClass("mono")
    expect(screen.getByText("gpt-6.4-new", { selector: ".pick .mono" })).toBeInTheDocument()
  })

  test("a discovered route reports the accounts that listed it", async () => {
    const r = await demoFetch<RouteTestReport>("POST", "/api/route/test", { model: "deepseek-v4" })
    expect(r.source).toEqual({ kind: "discovered", source_kind: "api_provider", sources: ["openrouter"] })
    stubFetchWithDemo()
    window.history.replaceState(null, "", "/routes?model=deepseek-v4")
    const user = userEvent.setup()
    render(<Routes />)
    await tiersOf("deepseek-v4")
    await user.click(screen.getByRole("button", { name: "Test route" }))
    await waitFor(() => expect(screen.getByText("Source").nextElementSibling).toHaveTextContent("Discovered · OpenRouter"))
  })
})

describe("Wildcard fallbacks", () => {
  test("lists each rule with its target and kind, under the catalog status", async () => {
    calls = stubFetchWithDemo()
    render(<Routes />)
    const h = await screen.findByRole("heading", { name: "Wildcard fallbacks" }, { timeout: 5000 })
    expect(h.parentElement?.textContent).toMatch(/Auto-discovery on · Refreshed /)
    const rows = within(screen.getByRole("list", { name: "Wildcard fallbacks" })).getAllByRole("listitem")
    const gpt = rows.find((r) => r.textContent?.startsWith("gpt-*"))!
    expect(gpt.textContent).toContain("Codex")
    expect(within(gpt).getByText("Built-in")).toHaveClass("tag", "tag-mu")
    const custom = rows.find((r) => r.textContent?.startsWith("qwen-*"))!
    expect(custom.textContent).toContain("Custom tiers")
    expect(within(custom).getByText("Custom")).toHaveClass("tag", "tag-mu")
    expect(document.body.textContent).not.toMatch(JARGON)
  })

  test("says when discovery is off and nothing is in force", async () => {
    const list = await demoFetch<ModelsListResponse>("GET", "/api/models")
    stubFetchWithDemo({ "GET /api/models": { ...list, wildcards: [], catalog: { ...list.catalog!, enabled: false } } })
    render(<Routes />)
    const h = await screen.findByRole("heading", { name: "Wildcard fallbacks" }, { timeout: 5000 })
    expect(h.parentElement?.textContent).toContain("Auto-discovery off")
    expect(screen.getByText("Wildcard fallbacks are off")).toBeInTheDocument()
  })
})

describe("API provider discovery", () => {
  const provider = (over: Partial<ApiProvider> = {}): ApiProvider => ({
    id: "openrouter",
    name: "OpenRouter",
    dialect: "openai_chat",
    base_url: "https://openrouter.ai/api/v1",
    enabled: true,
    headers: {},
    model_aliases: {},
    daily_cap_usd: null,
    monthly_cap_usd: null,
    weight: 1,
    priority: 0,
    keys: [],
    discovery: { enabled: true, include: ["deepseek-*", "qwen-*"] },
    ...over,
  })

  test("the row tags discovery and refreshes only that provider", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<ProviderRow p={provider()} onEdit={() => {}} />)
    expect(screen.getByText("Discovery")).toHaveAttribute("title", "Includes deepseek-*, qwen-*")
    await user.click(screen.getByRole("button", { name: "Refresh models for OpenRouter" }))
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Catalog refreshed", { description: "1 model from 1 source" }))
    expect(calls.find((c) => c.url === "/api/models/refresh")?.body).toEqual({ source_kind: "api_provider", source_id: "openrouter" })
  })

  test("no Refresh while the provider or its discovery is off; no tag without discovery", () => {
    const off = render(<ProviderRow p={provider({ enabled: false })} onEdit={() => {}} />)
    expect(screen.getByText("Discovery")).toBeInTheDocument()
    expect(screen.queryByRole("button", { name: /^Refresh models/ })).toBeNull()
    off.unmount()
    render(<ProviderRow p={provider({ discovery: { enabled: false } })} onEdit={() => {}} />)
    expect(screen.queryByText("Discovery")).toBeNull()
    expect(screen.queryByRole("button", { name: /^Refresh models/ })).toBeNull()
    expect(discoveryTitle(provider({ discovery: { enabled: true, exclude: ["*-preview"] } }))).toBe("Excludes *-preview")
    expect(discoveryTitle(provider({ discovery: { enabled: true } }))).toBeUndefined()
  })

  test("a new API can opt in with patterns and a models path", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    window.history.replaceState(null, "", "/accounts")
    render(<Accounts />)
    await screen.findByText("Anthropic API", undefined, { timeout: 5000 })
    await user.click(screen.getByRole("button", { name: "Add API" }))
    const dlg = await screen.findByRole("dialog")
    const sw = within(dlg).getByRole("switch", { name: "Discover models automatically" })
    expect(sw).not.toBeChecked()
    expect(within(dlg).queryByLabelText("Include patterns")).toBeNull()
    await user.type(within(dlg).getByLabelText("Name"), "Together")
    await user.type(within(dlg).getByLabelText("Base URL"), "https://api.together.example/v1")
    await user.type(within(dlg).getByLabelText("API key"), "tg-secret-0000")
    await user.click(sw)
    await user.type(within(dlg).getByLabelText("Include patterns"), "qwen-*, kimi-*")
    await user.type(within(dlg).getByLabelText("Exclude patterns"), "*-preview")
    // Blank means the router's own default, which already fits a base URL ending in /v1.
    expect(within(dlg).getByLabelText("Models path")).toHaveAttribute("placeholder", "Default")
    await user.type(within(dlg).getByLabelText("Models path"), " /models ")
    await user.click(within(dlg).getByRole("button", { name: "Add API" }))
    await waitFor(() => expect(calls.some((c) => c.method === "POST" && c.url === "/api/providers")).toBe(true))
    const body = calls.find((c) => c.method === "POST" && c.url === "/api/providers")!.body as Record<string, unknown>
    expect(body.discovery).toEqual({ enabled: true, include: ["qwen-*", "kimi-*"], exclude: ["*-preview"], models_path: "/models" })
    const saved = (await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")).providers.find((p) => p.id === "together")!
    expect(saved.discovery).toEqual({ enabled: true, include: ["qwen-*", "kimi-*"], exclude: ["*-preview"], models_path: "/models" })
    await demoFetch("DELETE", "/api/providers/together")
  })

  test("editing shows saved settings, and turning discovery off is saved and drops its models", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    window.history.replaceState(null, "", "/accounts")
    render(<Accounts />)
    await screen.findByText("OpenRouter", undefined, { timeout: 5000 })
    expect(screen.getByRole("button", { name: "Refresh models for OpenRouter" })).toBeInTheDocument()
    await user.click(screen.getByRole("button", { name: "Edit OpenRouter" }))
    const dlg = await screen.findByRole("dialog")
    const sw = within(dlg).getByRole("switch", { name: "Discover models automatically" })
    expect(sw).toBeChecked()
    expect((within(dlg).getByLabelText("Include patterns") as HTMLInputElement).value).toBe("deepseek-*, qwen-*")
    expect((within(dlg).getByLabelText("Exclude patterns") as HTMLInputElement).value).toBe("")
    await user.click(sw)
    expect(within(dlg).queryByLabelText("Include patterns")).toBeNull()
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PUT" && c.url === "/api/providers/openrouter")).toBe(true))
    const body = calls.find((c) => c.method === "PUT")!.body as Record<string, unknown>
    expect(body.discovery).toEqual({ enabled: false, include: ["deepseek-*", "qwen-*"], exclude: [], models_path: null })
    const list = await demoFetch<ModelsListResponse>("GET", "/api/models")
    expect(list.models.some((m) => m.model === "deepseek-v4")).toBe(false)
    await expect(demoFetch("POST", "/api/models/refresh", { source_kind: "api_provider", source_id: "openrouter" })).rejects.toMatchObject({ status: 400 })
    // Put the demo back so the tests stay order-independent.
    const or = (await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")).providers.find((p) => p.id === "openrouter")!
    await demoFetch("PUT", "/api/providers/openrouter", { ...or, discovery: { enabled: true, include: ["deepseek-*", "qwen-*"] } })
    expect((await demoFetch<ModelsListResponse>("GET", "/api/models")).models.some((m) => m.model === "deepseek-v4")).toBe(true)
  })
})
