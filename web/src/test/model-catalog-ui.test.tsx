import { act, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiProvider, CatalogRefreshSummary, ModelRoute, ModelsListResponse, RouteTestReport } from "../api/types"
import { refreshCatalog } from "../lib/catalog"
import { lastSource } from "../lib/modelSources"
import { invalidate } from "../lib/resource"
import { Accounts, discoveryBody } from "../views/Accounts"
import { Routes } from "../views/Routes"
import { reply, stubFetchWithDemo, undoAtEnd, type Call } from "./fetch-demo"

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
const tiersOf = (model: string) => screen.findByRole("list", { name: `Tiers for ${model}` })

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
    await screen.findByRole("radiogroup", { name: "Route source" })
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
    const filter = await screen.findByRole("radiogroup", { name: "Route source" })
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
    undoAtEnd(() => demoFetch("DELETE", "/api/models/gpt-6.3-astra"))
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
    const edit = await screen.findByRole("button", { name: "Edit" })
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
    undoAtEnd(() => demoFetch("DELETE", "/api/models/gpt-6.3-astra"))
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Routes />)
    const filter = await screen.findByRole("radiogroup", { name: "Route source" })
    await user.click(within(filter).getByRole("radio", { name: "Discovered" }))
    // No ?model=: the filter shows the first discovered model by fallback.
    await tiersOf("gpt-6.3-astra")
    await user.click(screen.getByRole("button", { name: "Pin route" }))
    // The demo matches the router: a discovered route carries no efforts of its own.
    expect((screen.getByLabelText("Reasoning efforts") as HTMLInputElement).value).toBe("")
    expect((screen.getByLabelText("Default effort") as HTMLInputElement).value).toBe("")
    await user.click(screen.getByRole("button", { name: "Save" }))
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Route pinned", undefined))
    await screen.findByRole("button", { name: "Edit" })
    expect(screen.getByRole("list", { name: "Tiers for gpt-6.3-astra" })).toBeInTheDocument()
    expect(within(filter).getByRole("radio", { name: "All" })).toBeChecked()
    expect(window.location.search).toBe("?model=gpt-6.3-astra")
  })

  test("creating a route under the Discovered filter shows the new route", async () => {
    undoAtEnd(() => demoFetch("DELETE", "/api/models/kimi-k3"))
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    render(<Routes />)
    const filter = await screen.findByRole("radiogroup", { name: "Route source" })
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
    const alert = await screen.findByText(/Couldn't load this route/)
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
    undoAtEnd(() => demoFetch("DELETE", "/api/models/kimi-k3"))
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
  })
})

describe("efforts", () => {
  const restoreEfforts = () =>
    undoAtEnd(async () => {
      const { tiers, aliases } = await demoFetch<ModelRoute>("GET", "/api/models/gpt-6-astra")
      await demoFetch("PUT", "/api/models/gpt-6-astra", { tiers, aliases, efforts: ["low", "medium", "high"], default_effort: "medium" })
    })

  test("only edited effort keys are sent; an emptied field clears", async () => {
    restoreEfforts()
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
  })

  test("the demo keeps left-out efforts like the router, and clears on null", async () => {
    restoreEfforts()
    const r = await demoFetch<ModelRoute>("GET", "/api/models/gpt-6-astra")
    const kept = await demoFetch<ModelRoute>("PUT", "/api/models/gpt-6-astra", { tiers: r.tiers, aliases: r.aliases })
    expect(kept.efforts).toEqual(["low", "medium", "high"])
    expect(kept.default_effort).toBe("medium")
    const narrowed = await demoFetch<ModelRoute>("PUT", "/api/models/gpt-6-astra", { tiers: r.tiers, aliases: r.aliases, efforts: ["high"] })
    expect(narrowed.default_effort).toBeNull()
    const cleared = await demoFetch<ModelRoute>("PUT", "/api/models/gpt-6-astra", { tiers: r.tiers, aliases: r.aliases, efforts: null })
    expect(cleared.efforts).toEqual([])
    await expect(demoFetch("PUT", "/api/models/gpt-6-astra", { tiers: r.tiers, efforts: ["low"], default_effort: "max" })).rejects.toMatchObject({ status: 400 })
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
    const h = await screen.findByRole("heading", { name: "Wildcard fallbacks" })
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
    const h = await screen.findByRole("heading", { name: "Wildcard fallbacks" })
    expect(h.parentElement?.textContent).toContain("Auto-discovery off")
    expect(screen.getByText("Wildcard fallbacks are off")).toBeInTheDocument()
  })
})

describe("saving an API", () => {
  const apiNow = async (id: string) => (await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")).providers.find((p) => p.id === id)!
  const sent = (method: string, url: string) => calls.find((c) => c.method === method && c.url === url)!.body as Record<string, unknown>

  async function openEditor(name: string) {
    window.history.replaceState(null, "", "/accounts")
    render(<Accounts />)
    await userEvent.setup().click(await screen.findByRole("button", { name }))
    return screen.findByRole("dialog")
  }

  test("has no model settings but the list path, which always shows", async () => {
    calls = stubFetchWithDemo()
    const dlg = await openEditor("Edit OpenRouter")
    expect(within(dlg).queryByRole("switch")).toBeNull()
    for (const label of ["Include patterns", "Exclude patterns", "Model aliases"]) expect(within(dlg).queryByLabelText(label)).toBeNull()
    expect(within(dlg).queryByRole("button", { name: "Choose models" })).toBeNull()
    expect(within(dlg).getByLabelText("Models path")).toHaveAttribute("placeholder", "Default")
  })

  test("keeps its discovery settings and aliases: neither is sent unless the list path changes, and then only that differs", async () => {
    const before = structuredClone(await apiNow("openrouter"))
    expect(before.discovery).toEqual({ enabled: true, include: ["deepseek-*", "qwen-*"] })
    expect(before.model_aliases).toEqual({ "claude-opus-5-5": "anthropic/claude-opus-5.5" })
    undoAtEnd(() => demoFetch("PUT", "/api/providers/openrouter", { ...before, api_keys: [] }))
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openEditor("Edit OpenRouter")
    const name = within(dlg).getByLabelText("Name")
    await user.clear(name)
    await user.type(name, "Router two")
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
    expect(sent("PUT", "/api/providers/openrouter")).not.toHaveProperty("model_aliases")
    expect(sent("PUT", "/api/providers/openrouter")).not.toHaveProperty("discovery")
    let now = await apiNow("openrouter")
    expect(now).toMatchObject({ name: "Router two", discovery: before.discovery, model_aliases: before.model_aliases })

    calls.length = 0
    await user.click(await screen.findByRole("button", { name: "Edit Router two" }))
    const again = await screen.findByRole("dialog")
    await user.type(within(again).getByLabelText("Models path"), " /models ")
    await user.click(within(again).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
    expect(sent("PUT", "/api/providers/openrouter")).not.toHaveProperty("model_aliases")
    expect(sent("PUT", "/api/providers/openrouter").discovery).toEqual({ enabled: true, include: ["deepseek-*", "qwen-*"], models_path: "/models" })
    now = await apiNow("openrouter")
    expect(now.discovery).toEqual({ ...before.discovery, models_path: "/models" })
    expect(now.model_aliases).toEqual(before.model_aliases)
  })

  test("a list path or a switch changed elsewhere while the form was open is not put back", async () => {
    const before = structuredClone(await apiNow("openrouter"))
    undoAtEnd(() => demoFetch("PUT", "/api/providers/openrouter", { ...before, api_keys: [] }))
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openEditor("Edit OpenRouter")
    await demoFetch("PUT", "/api/providers/openrouter", { ...before, api_keys: [], discovery: { enabled: false, models_path: "/elsewhere" } })
    act(() => invalidate())
    await waitFor(() => expect(calls.filter((c) => c.url === "/api/providers").length).toBeGreaterThan(2))
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
    expect(sent("PUT", "/api/providers/openrouter")).not.toHaveProperty("discovery")
    expect((await apiNow("openrouter")).discovery).toEqual({ enabled: false, models_path: "/elsewhere" })
  })

  test("a changed list path goes with the discovery settings as they are now, not as the page loaded them", async () => {
    const before = structuredClone(await apiNow("openrouter"))
    undoAtEnd(() => demoFetch("PUT", "/api/providers/openrouter", { ...before, api_keys: [] }))
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openEditor("Edit OpenRouter")
    // The form's own reload is in; then the switch is turned off in another tab, which nothing here hears of.
    await waitFor(() => expect(calls.filter((c) => c.url === "/api/providers").length).toBeGreaterThan(1))
    await demoFetch("POST", "/api/providers/openrouter/discovery", { enabled: false })
    await user.type(within(dlg).getByLabelText("Models path"), "/models")
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
    expect(sent("PUT", "/api/providers/openrouter").discovery).toEqual({ ...before.discovery, enabled: false, models_path: "/models" })
  })

  test("a list path emptied is cleared, and every other saved setting goes back as it was", () => {
    const saved = { discovery: { enabled: false, include: ["a-*"], exclude: ["*-old"], models_path: "/list" } } as ApiProvider
    expect(discoveryBody(saved, "/list")).toEqual({})
    expect(discoveryBody(saved, " ")).toEqual({ discovery: { enabled: false, include: ["a-*"], exclude: ["*-old"], models_path: null } })
    expect(discoveryBody(null, "")).toEqual({})
    expect(discoveryBody(null, "/m")).toEqual({ discovery: { enabled: false, models_path: "/m" } })
  })

  test("a new API sends no model settings, and Add models opens on it next", async () => {
    undoAtEnd(() => demoFetch("DELETE", "/api/providers/together"))
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openEditor("Add API")
    await user.type(within(dlg).getByLabelText("Name"), "Together")
    await user.type(within(dlg).getByLabelText("Base URL"), "https://api.together.example/v1")
    await user.type(within(dlg).getByLabelText("API key"), "tg-secret-0000")
    await user.click(within(dlg).getByRole("button", { name: "Add API" }))
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
    expect(sent("POST", "/api/providers")).not.toHaveProperty("model_aliases")
    expect(sent("POST", "/api/providers")).not.toHaveProperty("discovery")
    expect(lastSource()).toBe("api_provider:together")
    localStorage.clear()
  })

  test("every API row counts the models that use it", async () => {
    calls = stubFetchWithDemo()
    window.history.replaceState(null, "", "/accounts")
    render(<Accounts />)
    const { models } = await demoFetch<ModelsListResponse>("GET", "/api/models")
    const n = models.filter((m) => m.api_providers!.includes("openai-api")).length
    expect(n).toBeGreaterThan(1)
    expect(await screen.findByRole("link", { name: `${n} models from OpenAI API` })).toHaveAttribute("href", "/routes?api=openai-api")
  })
})
