import { readFileSync } from "node:fs"
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import { ApiError } from "../api/errors"
import type { ApiProvider, ModelListEntry, ModelsListResponse, ProviderModel } from "../api/types"
import {
  AddModelsDialog,
  buildRows,
  livePicks,
  moveActive,
  offeredCapabilities,
  pickKey,
  picksAfterAdd,
  pressSelectedText,
  revealsOnFocus,
  rowWindow,
  togglePick,
  type AddOutcome,
  type ModelPick,
  type Unavailable,
} from "../components/AddModelsDialog"
import { globMatch, patternProblem, type ModelLoad } from "../lib/providerModels"
import { Accounts, appendPatterns, includeStatus } from "../views/Accounts"
import { Routes, addRoutes, routeBatch, routeTaken, routedAliases, routedNames } from "../views/Routes"
import { reply, stubFetchWithDemo, type Call } from "./fetch-demo"

const toastMock = vi.hoisted(() => Object.assign(vi.fn(), { error: vi.fn(), warning: vi.fn(), info: vi.fn(), success: vi.fn() }))
vi.mock("@ui-sdk/react/toast", async (orig) => ({ ...(await orig<object>()), toast: toastMock }))

// Held in a variable so Vite leaves `new URL(…, import.meta.url)` alone (see brand-assets.test.tsx).
const HERE = import.meta.url

const JARGON = /\b(ACP|SSE|SQLite|TOML|PKCE|CSRF|SSRF|mutex)\b/

let calls: Call[] = []
beforeEach(() => {
  vi.clearAllMocks()
  window.history.replaceState(null, "", "/routes")
})
afterEach(async () => {
  vi.unstubAllGlobals()
  window.history.replaceState(null, "", "/")
  // Routes a test created leave the shared demo, so the next test starts from the same routes.
  for (const c of calls) if (c.method === "PUT" && c.url.startsWith("/api/models/")) await demoFetch("DELETE", c.url).catch(() => {})
  calls = []
})

const prov = (id: string, name = id, aliases: Record<string, string> = {}): ApiProvider => ({ id, name, model_aliases: aliases, enabled: true }) as unknown as ApiProvider
const model = (id: string, extra: Partial<ProviderModel> = {}): ProviderModel => ({ id, image_generation: false, ...extra })
const ready = (models: ProviderModel[]): ModelLoad => ({ state: "ready", models, truncated: false })
const never: Unavailable = () => null

const OR = prov("openrouter", "OpenRouter", { "claude-opus-5-5": "anthropic/claude-opus-5.5" })
const AN = prov("anthropic-api", "Anthropic API")
const OR_MODELS = [
  model("anthropic/claude-opus-5.5", { display_name: "Claude Opus 5.5", efforts: ["low", "high"], default_effort: "high" }),
  model("deepseek/deepseek-v4.1-pro", { display_name: "DeepSeek V4.1 Pro", efforts: ["low", "medium", "high"], default_effort: "medium" }),
  model("google/gemini-nano-banana-3", { display_name: "Nano Banana 3", image_generation: true }),
  model("qwen/qwen-4-coder", { display_name: "Qwen 4 Coder", efforts: [] }),
]
const AN_MODELS = [model("claude-haiku-5", { display_name: "Claude Haiku 5" }), model("claude-opus-5-5", { display_name: "Claude Opus 5.5" })]

describe("rows: search and capability filters", () => {
  const loads = { openrouter: ready(OR_MODELS), "anthropic-api": ready(AN_MODELS) }

  test("every word must match the id or name, ignoring case; unchosen or unloaded APIs add nothing", () => {
    expect(buildRows([OR, AN], loads, ["openrouter"], "", [], never).map((r) => r.model.id)).toEqual(OR_MODELS.map((m) => m.id))
    expect(buildRows([OR, AN], loads, ["openrouter"], "OPUS 5.5", [], never).map((r) => r.model.id)).toEqual(["anthropic/claude-opus-5.5"])
    expect(buildRows([OR, AN], loads, ["openrouter"], "opus haiku", [], never)).toEqual([])
    expect(buildRows([OR, AN], { openrouter: { state: "loading" } }, ["openrouter", "anthropic-api"], "", [], never)).toEqual([])
  })

  test("two APIs interleave by id and each row keeps its API", () => {
    const rows = buildRows([OR, AN], loads, ["openrouter", "anthropic-api"], "opus", [], never)
    expect(rows.map((r) => [r.provider.id, r.model.id])).toEqual([
      ["openrouter", "anthropic/claude-opus-5.5"],
      ["anthropic-api", "claude-opus-5-5"],
    ])
    expect(rows[0]!.key).toBe(pickKey("openrouter", "anthropic/claude-opus-5.5"))
  })

  test("capabilities come only from the list: image flag and listed efforts", () => {
    expect(offeredCapabilities(loads, ["openrouter"])).toEqual(["image", "reasoning"])
    expect(offeredCapabilities(loads, ["anthropic-api"])).toEqual([])
    expect(buildRows([OR], loads, ["openrouter"], "", ["image"], never).map((r) => r.model.id)).toEqual(["google/gemini-nano-banana-3"])
    // An empty efforts list is not reasoning.
    expect(buildRows([OR], loads, ["openrouter"], "", ["reasoning"], never).map((r) => r.model.id)).toEqual(["anthropic/claude-opus-5.5", "deepseek/deepseek-v4.1-pro"])
    expect(buildRows([OR], loads, ["openrouter"], "", ["image", "reasoning"], never)).toEqual([])
  })
})

describe("selection", () => {
  const routed = routeTaken(["claude-opus-5-5"])
  const taken: Unavailable = (p, id) => (routed(p, id) ? "Routed" : null)
  const entry = (model: string, source: ModelListEntry["source"], aliases: string[] = []): ModelListEntry => ({
    model,
    aliases,
    image_generation: false,
    tiers: 1,
    health: { available: true, targets: 1 },
    source,
  })

  test("a model already routed, by name or as an API's upstream model, is taken", () => {
    expect(routed(AN, "claude-opus-5-5")).toBe(true)
    expect(routed(OR, "anthropic/claude-opus-5.5")).toBe(true)
    expect(routed(OR, "qwen/qwen-4-coder")).toBe(false)
  })

  test("every listed name counts, custom or discovered, and every alias", () => {
    const names = routedNames([entry("claude-opus-5-5", "explicit", ["opus"]), entry("qwen/qwen-4-coder", "discovered"), entry("old-route", undefined, ["deepseek/deepseek-v4.1-pro"])])
    expect(names).toEqual(["claude-opus-5-5", "opus", "qwen/qwen-4-coder", "old-route", "deepseek/deepseek-v4.1-pro"])
    const t = routeTaken(names)
    expect(t(OR, "qwen/qwen-4-coder")).toBe(true)
    expect(t(OR, "deepseek/deepseek-v4.1-pro")).toBe(true)
    expect(t(OR, "opus")).toBe(true)
    expect(t(OR, "google/gemini-nano-banana-3")).toBe(false)
  })

  test("every pick still pickable counts and gets sent, whichever API is in view", () => {
    const rows = buildRows([OR, AN], { openrouter: ready(OR_MODELS), "anthropic-api": ready(AN_MODELS) }, ["openrouter", "anthropic-api"], "", [], never)
    let s = new Map<string, ModelPick>()
    for (const r of rows) s = togglePick(s, r)
    // Routed since it was picked: it drops out. Picks under both APIs stay.
    const live = livePicks(s, [OR, AN], (_, id) => (id === "qwen/qwen-4-coder" ? "Routed" : null))
    expect(live.map((p) => p.model.id).sort()).toEqual(["anthropic/claude-opus-5.5", "claude-haiku-5", "claude-opus-5-5", "deepseek/deepseek-v4.1-pro", "google/gemini-nano-banana-3"])
  })

  test("a pick whose API went away mid-session no longer counts and isn't sent", () => {
    const rows = buildRows([OR, AN], { openrouter: ready(OR_MODELS), "anthropic-api": ready(AN_MODELS) }, ["openrouter", "anthropic-api"], "", [], never)
    let s = new Map<string, ModelPick>()
    for (const r of rows) s = togglePick(s, r)
    expect(livePicks(s, [OR, AN], never)).toHaveLength(6)
    // Anthropic API was disabled or deleted (another tab), so only OpenRouter's picks remain.
    const live = livePicks(s, [OR], never)
    expect(live.map((p) => p.provider.id)).toEqual(["openrouter", "openrouter", "openrouter", "openrouter"])
    expect(live.map((p) => p.model.id).sort()).toEqual(OR_MODELS.map((m) => m.id).sort())
  })

  test("after a partial failure only the failed picks stay", () => {
    const rows = buildRows([OR, AN], { openrouter: ready(OR_MODELS), "anthropic-api": ready(AN_MODELS) }, ["openrouter", "anthropic-api"], "", [], never)
    let s = new Map<string, ModelPick>()
    for (const r of rows) s = togglePick(s, r)
    const sent = livePicks(s, [OR, AN], never)
    expect(sent).toHaveLength(6)
    const left = picksAfterAdd(s, sent, [{ model: "qwen/qwen-4-coder", message: "no" }])
    expect([...left.values()].map((p) => p.model.id)).toEqual(["qwen/qwen-4-coder"])
  })

  test("toggling picks and unpicks; a taken row never changes", () => {
    const rows = buildRows([OR], { openrouter: ready(OR_MODELS) }, ["openrouter"], "", [], taken)
    expect(rows.map((r) => r.tag)).toEqual(["Routed", null, null, null])
    let s = togglePick(new Map(), rows[1]!)
    s = togglePick(s, rows[3]!)
    expect([...s.values()].map((p) => p.model.id)).toEqual(["deepseek/deepseek-v4.1-pro", "qwen/qwen-4-coder"])
    expect(togglePick(s, rows[0]!).size).toBe(2)
    expect([...togglePick(s, rows[1]!).values()].map((p) => p.model.id)).toEqual(["qwen/qwen-4-coder"])
  })
})

describe("list keys and window", () => {
  test("arrows, Home, End and pages stay inside the list", () => {
    expect(moveActive(0, 5, "ArrowDown")).toBe(1)
    expect(moveActive(4, 5, "ArrowDown")).toBe(4)
    expect(moveActive(0, 5, "ArrowUp")).toBe(0)
    expect(moveActive(3, 5, "Home")).toBe(0)
    expect(moveActive(0, 5, "End")).toBe(4)
    expect(moveActive(0, 100, "PageDown", 10)).toBe(10)
    expect(moveActive(5, 100, "PageUp", 10)).toBe(0)
    // An active row past a shrunk list moves from the last one.
    expect(moveActive(50, 5, "ArrowUp")).toBe(3)
    expect(moveActive(0, 0, "ArrowDown")).toBeNull()
    expect(moveActive(0, 5, "a")).toBeNull()
    expect(moveActive(0, 5, " ")).toBeNull()
  })

  test("only keyboard focus scrolls to the active row; a tap's focus never moves the list", () => {
    expect(revealsOnFocus({ matches: (q: string): boolean => q === ":focus-visible" })).toBe(true)
    expect(revealsOnFocus({ matches: () => false })).toBe(false)
    // A browser that can't answer the question never scrolls.
    expect(
      revealsOnFocus({
        matches: () => {
          throw new SyntaxError("unsupported")
        },
      })
    ).toBe(false)
  })

  test("a click skips the toggle only when that press made a text selection", () => {
    expect(pressSelectedText("", "")).toBe(false)
    expect(pressSelectedText("", "qwen/qwen-4-coder")).toBe(true)
    // Text selected before the press (somewhere else) doesn't block picking.
    expect(pressSelectedText("older", "older")).toBe(false)
  })

  test("only the rows in view, plus a margin, render", () => {
    expect(rowWindow(0, 520, 52, 5000, 8)).toEqual([0, 19])
    expect(rowWindow(52 * 1000, 520, 52, 5000, 8)).toEqual([992, 1019])
    expect(rowWindow(52 * 4999, 520, 52, 5000, 8)).toEqual([4991, 5000])
    expect(rowWindow(0, 520, 52, 0)).toEqual([0, 0])
  })
})

describe("batch bodies", () => {
  const pick = (provider: ApiProvider, id: string): ModelPick => ({ provider, model: [...OR_MODELS, ...AN_MODELS].find((m) => m.id === id)! })

  test("one route per model, built as New route builds one", () => {
    expect(routeBatch([pick(OR, "deepseek/deepseek-v4.1-pro"), pick(OR, "google/gemini-nano-banana-3")])).toEqual([
      {
        model: "deepseek/deepseek-v4.1-pro",
        body: {
          tiers: [{ name: null, strategy: "strict_priority", target: { kind: "api_provider_pool", providers: ["openrouter"] } }],
          aliases: [],
          image_generation: false,
          efforts: ["low", "medium", "high"],
          default_effort: "medium",
          provider_upstream_models: { openrouter: "deepseek/deepseek-v4.1-pro" },
        },
      },
      {
        model: "google/gemini-nano-banana-3",
        body: {
          tiers: [{ name: null, strategy: "strict_priority", target: { kind: "api_provider_pool", providers: ["openrouter"] } }],
          aliases: [],
          image_generation: true,
          provider_upstream_models: { openrouter: "google/gemini-nano-banana-3" },
        },
      },
    ])
  })

  test("the same id from two APIs is one route served by both, never two that overwrite each other", () => {
    const both = { ...pick(AN, "claude-haiku-5") }
    const batch = routeBatch([both, { provider: OR, model: both.model }, both])
    expect(batch).toHaveLength(1)
    expect(batch[0]!.body.tiers[0]!.target).toEqual({ kind: "api_provider_pool", providers: ["anthropic-api", "openrouter"] })
    expect(batch[0]!.body.provider_upstream_models).toEqual({ "anthropic-api": "claude-haiku-5", openrouter: "claude-haiku-5" })
  })

  test("a failure keeps the successes and says why in plain words", async () => {
    const sent: string[] = []
    const out = await addRoutes([pick(OR, "deepseek/deepseek-v4.1-pro"), pick(OR, "qwen/qwen-4-coder"), pick(OR, "google/gemini-nano-banana-3")], async (m) => {
      sent.push(m)
      if (m === "qwen/qwen-4-coder") throw new ApiError(409, "conflict", "a route named `qwen/qwen-4-coder` already exists")
    })
    expect(sent).toEqual(["deepseek/deepseek-v4.1-pro", "qwen/qwen-4-coder", "google/gemini-nano-banana-3"])
    expect(out.created).toEqual(["deepseek/deepseek-v4.1-pro", "google/gemini-nano-banana-3"])
    expect(out.failed).toHaveLength(1)
    expect(out.failed[0]!.model).toBe("qwen/qwen-4-coder")
    expect(out.failed[0]!.message).toMatch(/already exists/)
  })

  test("progress counts routes, not picks, and ends at the total", async () => {
    const seen: Array<[number, number]> = []
    await addRoutes([pick(AN, "claude-haiku-5"), { provider: OR, model: pick(AN, "claude-haiku-5").model }, pick(OR, "qwen/qwen-4-coder")], async () => {}, (d, t) => seen.push([d, t]))
    expect(seen).toEqual([
      [0, 2],
      [1, 2],
      [2, 2],
    ])
  })

  test("discovery patterns match as the router matches: * only, ASCII case-insensitive", () => {
    expect(globMatch("qwen-*", "QWEN-4")).toBe(true)
    expect(globMatch("qwen-*", "qwen/qwen-4")).toBe(false)
    expect(globMatch("*coder*", "qwen/qwen-4-coder")).toBe(true)
    expect(globMatch("a?c", "abc")).toBe(false)
    expect(globMatch("**", "")).toBe(true)
    expect(globMatch("a*b*c", "a".repeat(200) + "c")).toBe(false)
    const status = includeStatus(["*coder*"], ["*banana*"])
    expect(status(OR, "qwen/qwen-4-coder")).toBe("Included")
    expect(status(OR, "google/gemini-nano-banana-3")).toBe("Excluded")
    expect(status(OR, "deepseek/deepseek-v4.1-pro")).toBeNull()
    // An empty Include lets everything through, but nothing reads as included: picking narrows it.
    expect(includeStatus([], [])(OR, "deepseek/deepseek-v4.1-pro")).toBeNull()
    expect(patternProblem("x".repeat(128))).toBeNull()
    expect(patternProblem("x".repeat(129))).toBe("Too long")
    expect(patternProblem("é".repeat(65))).toBe("Too long")
    expect(patternProblem("a,b")).toBe("Can't include")
  })

  test("each row's id is encoded once, however many patterns it is matched against", () => {
    const status = includeStatus(["a-*", "b-*", "*coder*"], ["*banana*", "*nano*"])
    const encode = vi.spyOn(TextEncoder.prototype, "encode")
    try {
      expect(status(OR, "qwen/qwen-4-coder")).toBe("Included")
      expect(status(OR, "deepseek/deepseek-v4.1-pro")).toBeNull()
      expect(encode).toHaveBeenCalledTimes(2)
    } finally {
      encode.mockRestore()
    }
  })

  test("a new route's aliases that a client can already call are named, each once", () => {
    const routed = new Set(["claude-opus-5-5", "opus", "qwen/qwen-4-coder"])
    expect(routedAliases(["opus", "fresh", "claude-opus-5-5", "qwen/qwen-4-coder", "opus"], routed)).toEqual(["opus", "claude-opus-5-5", "qwen/qwen-4-coder"])
    expect(routedAliases(["fresh", "opus-latest"], routed)).toEqual([])
  })

  test("chosen ids append to Include once each, keeping its patterns", () => {
    expect(appendPatterns("", ["a/b"])).toBe("a/b")
    expect(appendPatterns("deepseek-*, qwen-*", ["qwen/qwen-4-coder", "deepseek-*", "qwen/qwen-4-coder"])).toBe("deepseek-*, qwen-*, qwen/qwen-4-coder")
  })
})

// ---------------------------------------------------------------- the dialog, against the demo router

const puts = () => calls.filter((c) => c.method === "PUT" && c.url.startsWith("/api/models/"))
const modelLists = () => calls.filter((c) => c.method === "GET" && /^\/api\/providers\/[^/]+\/models/.test(c.url))

async function openAdd(provider: string | null = "openrouter") {
  window.history.replaceState(null, "", provider ? `/routes?add=1&provider=${provider}` : "/routes?add=1")
  render(<Routes />)
  return screen.findByRole("dialog", { name: "Add models" }, { timeout: 5000 })
}
/** The demo router with only these custom APIs enabled, in its own order. */
async function onlyApis(ids: string[]) {
  const all = await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")
  return { "GET /api/providers": { ...all, providers: all.providers.filter((p) => ids.includes(p.id)) } }
}
const listbox = (dlg: HTMLElement) => within(dlg).findByRole("listbox", { name: "Models" }, { timeout: 5000 })
const option = (dlg: HTMLElement, id: RegExp) => within(dlg).getByRole("option", { name: id })
const optAt = (list: HTMLElement, i: number) => document.getElementById(`${list.id}-opt-${i}`)
const activeOf = (list: HTMLElement) => list.getAttribute("aria-activedescendant")
const optId = (list: HTMLElement, i: number) => `${list.id}-opt-${i}`

describe("Add models dialog", () => {
  test("opens on the linked API with the search focused, and adds the picked models as routes", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd()
    await waitFor(() => expect(window.location.search).toBe(""))
    const search = within(dlg).getByRole("searchbox", { name: "Search models" })
    await waitFor(() => expect(document.activeElement).toBe(search))
    // Seven APIs: one API menu, opened on the linked one.
    const group = within(dlg).getByRole("group", { name: "Custom APIs" })
    expect(within(group).getByRole("button", { name: "API: OpenRouter" })).toHaveAttribute("aria-haspopup", "menu")

    const list = await listbox(dlg)
    expect(list).toHaveAttribute("aria-multiselectable", "true")
    // 400+ models, only a window of them in the page.
    const total = Number(within(list).getAllByRole("option")[0]!.getAttribute("aria-setsize"))
    expect(total).toBeGreaterThan(400)
    expect(within(list).getAllByRole("option").length).toBeLessThan(60)
    expect(modelLists().map((c) => c.url)).toEqual(["/api/providers/openrouter/models"])
    expect(within(dlg).getByRole("button", { name: "Add models" })).toBeDisabled()

    await user.type(search, "v4.1 pro")
    expect(within(dlg).getByText(`1 of ${total.toLocaleString()}`)).toBeInTheDocument()
    await user.click(option(dlg, /deepseek\/deepseek-v4\.1-pro/))
    expect(option(dlg, /deepseek\/deepseek-v4\.1-pro/)).toHaveAttribute("aria-selected", "true")
    await user.clear(search)
    await user.type(search, "qwen coder")
    await user.click(option(dlg, /qwen\/qwen-4-coder/))
    expect(within(dlg).getByRole("button", { name: "Add 2 models" })).toBeEnabled()
    expect(within(dlg).queryByText(/selected/)).toBeNull()

    // Already routed: shown as routed, and clicking it picks nothing.
    await user.clear(search)
    await user.type(search, "claude opus 5.5")
    const opus = option(dlg, /anthropic\/claude-opus-5\.5/)
    expect(opus).toHaveAttribute("aria-disabled", "true")
    expect(within(opus).getByText("Routed")).toBeInTheDocument()
    await user.click(opus)
    expect(within(dlg).getByRole("button", { name: "Add 2 models" })).toBeEnabled()

    await user.click(within(dlg).getByRole("button", { name: "Add 2 models" }))
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("2 routes created", undefined))
    expect(puts().map((c) => c.url)).toEqual(["/api/models/deepseek%2Fdeepseek-v4.1-pro", "/api/models/qwen%2Fqwen-4-coder"])
    expect(puts()[0]!.body).toMatchObject({ efforts: ["low", "medium", "high"], default_effort: "medium", provider_upstream_models: { openrouter: "deepseek/deepseek-v4.1-pro" } })
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Add models" })).toBeNull())
  })

  test("keyboard: down into the list, arrows move, Space picks, up out to the search, Enter adds", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd()
    const list = await listbox(dlg)
    const search = within(dlg).getByRole("searchbox", { name: "Search models" })
    await user.click(search)
    await user.type(search, "deepseek v4.1")
    await user.keyboard("{ArrowDown}")
    expect(document.activeElement).toBe(list)
    expect(activeOf(list)).toBe(optId(list, 0))
    await user.keyboard("{ArrowDown}")
    expect(activeOf(list)).toBe(optId(list, 1))
    await user.keyboard(" ")
    expect(optAt(list, 1)).toHaveAttribute("aria-selected", "true")
    expect(optAt(list, 0)).toHaveAttribute("aria-selected", "false")
    await user.keyboard("{End}")
    const last = Number(optAt(list, 0)!.getAttribute("aria-setsize")) - 1
    expect(activeOf(list)).toBe(optId(list, last))
    await user.keyboard("{Home}{ArrowUp}")
    expect(document.activeElement).toBe(search)
    // Typing ahead from the list goes to the search and starts again from the top.
    await user.keyboard("{ArrowDown}{ArrowDown}")
    expect(activeOf(list)).toBe(optId(list, 1))
    await user.keyboard("x")
    expect(document.activeElement).toBe(search)
    expect((search as HTMLInputElement).value).toBe("deepseek v4.1x")
    await user.keyboard("{Backspace}{ArrowDown}")
    expect(activeOf(list)).toBe(optId(list, 0))
    await user.click(list)
    await user.keyboard("{Enter}")
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Route created", undefined))
    expect(puts().map((c) => c.url)).toEqual(["/api/models/deepseek%2Fdeepseek-v4.1-pro"])
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Add models" })).toBeNull())
  })

  test("Escape closes it without adding anything", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd()
    await listbox(dlg)
    await user.keyboard("{Escape}")
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Add models" })).toBeNull())
    expect(puts()).toHaveLength(0)
  })

  test("a partial failure keeps the successes and lists what failed", async () => {
    // A simulated refusal: the router has no create-only guard (PUT replaces a route), which is why the dialog
    // never offers a routed name in the first place.
    calls = stubFetchWithDemo({ "PUT /api/models/qwen%2Fqwen-4-coder": reply(409, { error: { type: "conflict", message: "a route named `qwen/qwen-4-coder` already exists" } }) })
    const user = userEvent.setup()
    const dlg = await openAdd()
    await listbox(dlg)
    const search = within(dlg).getByRole("searchbox", { name: "Search models" })
    await user.type(search, "v4.1 pro")
    await user.click(option(dlg, /deepseek\/deepseek-v4\.1-pro/))
    await user.clear(search)
    await user.type(search, "qwen coder")
    await user.click(option(dlg, /qwen\/qwen-4-coder/))
    await user.click(within(dlg).getByRole("button", { name: "Add 2 models" }))
    const alert = await within(dlg).findByRole("alert")
    expect(alert.textContent).toContain("Couldn't add 1 model")
    expect(alert.textContent).toContain("qwen/qwen-4-coder")
    expect(alert.textContent).toMatch(/already exists/)
    expect(toastMock).toHaveBeenCalledWith("Route created", undefined)
    // The failed one stays picked; the added one now reads as added.
    expect(within(dlg).getByRole("button", { name: "Add 1 model" })).toBeEnabled()
    await user.clear(search)
    await user.type(search, "v4.1 pro")
    expect(option(dlg, /deepseek\/deepseek-v4\.1-pro/)).toHaveAttribute("aria-disabled", "true")
    expect(option(dlg, /deepseek\/deepseek-v4\.1-pro/)).toHaveAccessibleName(/(Added|Routed)$/)
    expect(screen.getByRole("dialog", { name: "Add models" })).toBe(dlg)
  })

  test("one API failing never blocks the others; each refreshes on its own", async () => {
    calls = stubFetchWithDemo({
      "GET /api/providers/openrouter/models": reply(502, { error: { type: "upstream_error", message: "could not list the models of `openrouter`: credential was rejected" } }),
      "GET /api/providers/openai-api/models": reply(404, { error: { type: "not_found", message: "no route" } }),
    })
    const user = userEvent.setup()
    const dlg = await openAdd(null)
    expect(await within(dlg).findByText("OpenRouter: Its key was rejected.", undefined, { timeout: 5000 })).toBeInTheDocument()
    expect(await within(dlg).findByText("OpenAI API can't list its models here.")).toBeInTheDocument()
    const list = await listbox(dlg)
    expect(within(list).getByRole("option", { name: "claude-haiku-5, Claude Haiku 5, Anthropic API" })).toBeInTheDocument()
    expect(dlg.textContent).not.toMatch(JARGON)
    // One quiet line, no loading notes; each failed API has its own Try again.
    const line = dlg.querySelector(".am-note")!
    expect(line.textContent).toContain("OpenRouter: Its key was rejected. Try again")
    expect(line.textContent).toContain(" · OpenAI API can't list its models here. Try again")
    expect(within(dlg).queryByText(/Loading/)).toBeNull()
    const retries = within(line as HTMLElement).getAllByRole("button", { name: "Try again" })
    expect(retries.length).toBe(line.textContent!.split(" · ").length)
    const orRetry = within(line as HTMLElement).getByText("OpenRouter: Its key was rejected.").nextElementSibling!
    expect(orRetry).toHaveTextContent("Try again")
    await user.click(orRetry)
    // The button goes while its list reloads; focus lands on the search, not the page.
    expect(document.activeElement).toBe(within(dlg).getByRole("searchbox", { name: "Search models" }))
    await waitFor(() => expect(modelLists().map((c) => c.url)).toContain("/api/providers/openrouter/models?refresh=1"))
    expect(modelLists().filter((c) => c.url.includes("refresh=1")).map((c) => c.url)).toEqual(["/api/providers/openrouter/models?refresh=1"])
    // No per-API refresh buttons: one refreshes every list in view.
    expect(within(dlg).queryByRole("button", { name: /Refresh models from/ })).toBeNull()
    const enabled = new Set(modelLists().filter((c) => !c.url.includes("refresh=1")).map((c) => c.url))
    await user.click(within(dlg).getByRole("button", { name: "Refresh model lists" }))
    await waitFor(() => expect(modelLists().filter((c) => c.url.includes("refresh=1")).length).toBe(enabled.size + 1))
    expect(new Set(modelLists().filter((c) => c.url.includes("refresh=1")).map((c) => c.url.replace("?refresh=1", "")))).toEqual(enabled)
  })

  test("capabilities live in one menu: its label follows what's on, each toggle filters at once and keeps it open", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd()
    await listbox(dlg)
    expect(within(dlg).queryByRole("group", { name: "Capabilities" })).toBeNull()
    const trigger = within(dlg).getByRole("button", { name: "Capabilities" })
    expect(trigger).toHaveAttribute("aria-haspopup", "menu")
    expect(trigger).toHaveAttribute("aria-expanded", "false")
    await user.click(trigger)
    expect(trigger).toHaveAttribute("aria-expanded", "true")
    const menu = await screen.findByRole("menu")
    expect(within(menu).getAllByRole("menuitemcheckbox").map((b) => b.textContent)).toEqual(["Image generation", "Reasoning"])
    await user.click(within(menu).getByRole("menuitemcheckbox", { name: "Reasoning" }))
    expect(within(menu).getByRole("menuitemcheckbox", { name: "Reasoning" })).toHaveAttribute("aria-checked", "true")
    expect(screen.getByRole("menu")).toBe(menu)
    expect(trigger).toHaveTextContent(/^Reasoning$/)
    expect(trigger).toHaveAccessibleName("Capabilities: Reasoning")
    expect(trigger).toHaveClass("is-on")
    const ids = within(await listbox(dlg)).getAllByRole("option").map((o) => o.querySelector(".am-id")!.textContent)
    expect(ids).toEqual(["anthropic/claude-opus-5.5", "deepseek/deepseek-v4.1-pro", "openai/gpt-6.3-astra"])
    expect(dlg.querySelector(".am-count")!.textContent).toMatch(/^3 of \d{1,3}(,\d{3})*$/)
    await user.click(within(menu).getByRole("menuitemcheckbox", { name: "Image generation" }))
    expect(trigger).toHaveTextContent(/^2 capabilities$/)
    expect(trigger).toHaveAccessibleName("Capabilities: 2 capabilities")
    expect(within(dlg).getByText("No models match these filters.")).toBeInTheDocument()
    // Escape closes the menu only, and focus goes back to its trigger.
    expect(menu).toContainElement(document.activeElement as HTMLElement)
    await user.keyboard("{Escape}")
    await waitFor(() => expect(screen.queryByRole("menu")).toBeNull())
    expect(screen.getByRole("dialog", { name: "Add models" })).toBe(dlg)
    expect(document.activeElement).toBe(trigger)
    expect(trigger).toHaveAttribute("aria-expanded", "false")
    // From the keyboard too: Enter opens it on its first item, Space toggles and keeps it open.
    await user.keyboard("{Enter}")
    const again = await screen.findByRole("menu")
    await waitFor(() => expect(document.activeElement).toBe(within(again).getByRole("menuitemcheckbox", { name: "Image generation" })))
    await user.keyboard(" ")
    expect(trigger).toHaveTextContent(/^Reasoning$/)
    expect(screen.getByRole("menu")).toBe(again)
    await user.keyboard("{Escape}")
    await waitFor(() => expect(screen.queryByRole("menu")).toBeNull())
    expect(document.activeElement).toBe(trigger)
    expect(screen.getByRole("dialog", { name: "Add models" })).toBe(dlg)
    await user.click(trigger)
    await user.click(within(await screen.findByRole("menu")).getByRole("menuitemcheckbox", { name: "Image generation" }))
    await user.keyboard("{Escape}")
    await waitFor(() => expect(screen.queryByRole("menu")).toBeNull())
    await user.click(within(dlg).getByRole("button", { name: "Clear filters" }))
    expect(trigger).toHaveTextContent(/^Capabilities$/)
    expect(trigger).toHaveAccessibleName("Capabilities")
    expect(trigger).not.toHaveClass("is-on")
    expect(document.activeElement).toBe(within(dlg).getByRole("searchbox", { name: "Search models" }))
    expect(Number(within(await listbox(dlg)).getAllByRole("option")[0]!.getAttribute("aria-setsize"))).toBeGreaterThan(400)
    // An outside press closes the menu, never the dialog.
    await user.click(trigger)
    await screen.findByRole("menu")
    await user.click(dlg.querySelector('[data-slot="dialog-title"]')!)
    await waitFor(() => expect(screen.queryByRole("menu")).toBeNull())
    expect(screen.getByRole("dialog", { name: "Add models" })).toBe(dlg)
  })

  test("thousands of models stay a window; End reaches the last one; a cut-short list says so", async () => {
    const big = Array.from({ length: 5000 }, (_, i) => model(`vendor/model-${String(i).padStart(4, "0")}`))
    calls = stubFetchWithDemo({ "GET /api/providers/openrouter/models": { provider_id: "openrouter", models: big, cached: false, truncated: true, fetched_at: new Date().toISOString() } })
    const user = userEvent.setup()
    const dlg = await openAdd()
    const list = await listbox(dlg)
    expect(within(list).getAllByRole("option").length).toBeLessThan(60)
    expect(dlg.querySelector(".am-count")!.textContent).toBe("5,000")
    // The cut-short note is the list's last line, inside the scroller.
    const cut = within(dlg).getByText("Showing the first 5,000 OpenRouter models.")
    expect(list).toContainElement(cut)
    expect(list.lastElementChild).toBe(cut)
    await user.click(list)
    await user.keyboard("{End}")
    expect(activeOf(list)).toBe(optId(list, 4999))
    expect(optAt(list, 4999)).toHaveTextContent("vendor/model-4999")
    expect(within(optAt(list, 4999)!).getByText("vendor/model-4999")).toHaveAttribute("title", "vendor/model-4999")
    await user.keyboard(" ")
    expect(within(dlg).getByRole("button", { name: "Add 1 model" })).toBeEnabled()
  })
})

describe("Add models: one field, one list, one button", () => {
  const searchOf = (dlg: HTMLElement) => within(dlg).getByRole("searchbox", { name: "Search models" }) as HTMLInputElement

  test("up to three APIs: chips, All by default; the API filter changes the view, never the picks", async () => {
    calls = stubFetchWithDemo(await onlyApis(["anthropic-api", "aws-bedrock", "openrouter"]))
    const user = userEvent.setup()
    const dlg = await openAdd(null)
    const group = within(dlg).getByRole("group", { name: "Custom APIs" })
    const chips = within(group).getAllByRole("button")
    expect(chips.map((c) => c.textContent)).toEqual(["All", "Anthropic API", "AWS Bedrock", "OpenRouter"])
    expect(within(dlg).queryByRole("button", { name: /^API:/ })).toBeNull()
    expect(chips[0]).toHaveTextContent(/^All$/)
    expect(chips[0]).toHaveAttribute("aria-pressed", "true")
    for (const c of chips.slice(1)) expect(c).toHaveAttribute("aria-pressed", "false")
    // No counts inside chips.
    expect(within(group).getByRole("button", { name: "OpenRouter" }).textContent).toBe("OpenRouter")
    await listbox(dlg)
    await user.type(searchOf(dlg), "claude haiku 5")
    await user.click(within(dlg).getByRole("option", { name: /^claude-haiku-5, Claude Haiku 5, Anthropic API$/ }))
    expect(within(dlg).getByRole("button", { name: "Add 1 model" })).toBeEnabled()

    await user.click(within(group).getByRole("button", { name: "Anthropic API" }))
    expect(within(group).getByRole("button", { name: "Anthropic API" })).toHaveAttribute("aria-pressed", "true")
    expect(chips[0]).toHaveAttribute("aria-pressed", "false")
    // Pressing the pressed chip again keeps it: one is always on.
    await user.click(within(group).getByRole("button", { name: "Anthropic API" }))
    expect(within(group).getByRole("button", { name: "Anthropic API" })).toHaveAttribute("aria-pressed", "true")
    const one = await listbox(dlg)
    expect(within(one).getAllByRole("option").map((o) => o.getAttribute("aria-label"))).toEqual(["claude-haiku-5, Claude Haiku 5"])
    // One API in view: rows don't name it.
    expect(one.querySelector(".am-meta")).toBeNull()

    // Another API in view: the pick under Anthropic API still counts, and a pick here adds to it.
    await user.click(within(group).getByRole("button", { name: "OpenRouter" }))
    expect(within(dlg).getByRole("button", { name: "Add 1 model" })).toBeEnabled()
    expect(within(dlg).getByRole("button", { name: "Clear" })).toBeEnabled()
    await user.clear(searchOf(dlg))
    await user.type(searchOf(dlg), "v4.1 pro")
    await user.click(option(dlg, /deepseek\/deepseek-v4\.1-pro/))
    await user.click(within(group).getByRole("button", { name: "All" }))
    await user.clear(searchOf(dlg))
    await user.type(searchOf(dlg), "claude haiku 5")
    expect(within(dlg).getByRole("option", { name: /^claude-haiku-5, Claude Haiku 5, Anthropic API$/ })).toHaveAttribute("aria-selected", "true")
    await user.click(within(group).getByRole("button", { name: "AWS Bedrock" }))
    await user.click(within(dlg).getByRole("button", { name: "Add 2 models" }))
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("2 routes created", undefined))
    expect(puts().map((c) => c.url).sort()).toEqual(["/api/models/claude-haiku-5", "/api/models/deepseek%2Fdeepseek-v4.1-pro"])
  })

  test("past three APIs the chips fold into one API menu: single choice, it closes on a pick, focus goes back", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd(null)
    await listbox(dlg)
    const group = within(dlg).getByRole("group", { name: "Custom APIs" })
    const trigger = within(group).getByRole("button", { name: "API: All APIs" })
    expect(trigger).toHaveAttribute("aria-haspopup", "menu")
    expect(trigger).toHaveTextContent(/^All APIs$/)
    expect(trigger).not.toHaveClass("is-on")
    expect(within(dlg).queryByRole("button", { name: "OpenRouter" })).toBeNull()
    await user.click(trigger)
    let menu = await screen.findByRole("menu")
    const items = within(menu).getAllByRole("menuitemradio")
    expect(items.length).toBeGreaterThan(4)
    expect(items[0]).toHaveTextContent(/^All APIs$/)
    expect(items[0]).toHaveAttribute("aria-checked", "true")
    expect(items.filter((i) => i.getAttribute("aria-checked") === "true")).toHaveLength(1)
    // An outside press closes the menu, never the dialog.
    await user.click(dlg.querySelector('[data-slot="dialog-title"]')!)
    await waitFor(() => expect(screen.queryByRole("menu")).toBeNull())
    expect(screen.getByRole("dialog", { name: "Add models" })).toBe(dlg)

    await user.click(trigger)
    menu = await screen.findByRole("menu")
    await user.click(within(menu).getByRole("menuitemradio", { name: "OpenRouter" }))
    await waitFor(() => expect(screen.queryByRole("menu")).toBeNull())
    expect(trigger).toHaveAccessibleName("API: OpenRouter")
    expect(trigger).toHaveTextContent(/^OpenRouter$/)
    expect(trigger).toHaveClass("is-on")
    expect(document.activeElement).toBe(trigger)
    expect(modelLists().map((c) => c.url)).toContain("/api/providers/openrouter/models")
    for (const m of (await listbox(dlg)).querySelectorAll(".am-meta")) expect(m.textContent).not.toBe("OpenRouter")

    // From the keyboard: Enter opens it, Escape closes it and focus stays on the trigger.
    await user.keyboard("{Enter}")
    menu = await screen.findByRole("menu")
    expect(within(menu).getByRole("menuitemradio", { name: "OpenRouter" })).toHaveAttribute("aria-checked", "true")
    await user.keyboard("{Escape}")
    await waitFor(() => expect(screen.queryByRole("menu")).toBeNull())
    expect(document.activeElement).toBe(trigger)
    expect(screen.getByRole("dialog", { name: "Add models" })).toBe(dlg)
  })

  test("rows lead with the display name, fall back to the id, and name only their API", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd(null)
    await listbox(dlg)
    await user.type(searchOf(dlg), "haiku 5")
    const named = within(dlg).getByRole("option", { name: /^claude-haiku-5, Claude Haiku 5, Anthropic API$/ })
    const txt = named.querySelector(".am-txt")!
    expect(txt.children[0]).toHaveClass("am-name")
    expect(txt.children[0]).toHaveTextContent(/^Claude Haiku 5$/)
    expect(txt.children[1]).toHaveClass("am-id")
    expect(txt.children[1]).toHaveTextContent(/^claude-haiku-5$/)
    expect(txt.children[1]).toHaveAttribute("translate", "no")
    expect(named.querySelector(".am-meta")).toHaveTextContent(/^Anthropic API$/)
    // No display name: the id alone, as the only line.
    const bare = within(dlg).getByRole("option", { name: /^anthropic\.claude-haiku-5-v1, AWS Bedrock$/ })
    expect(bare.querySelector(".am-name")).toBeNull()
    expect(bare.querySelector(".am-txt")!.children).toHaveLength(1)
    expect(bare.querySelector(".am-id")).toHaveClass("am-id-only")

    // Capabilities stay off the rows; only the option's name says them.
    await user.clear(searchOf(dlg))
    await user.type(searchOf(dlg), "v4.1 pro")
    const reasoning = within(dlg).getByRole("option", { name: /^deepseek\/deepseek-v4\.1-pro, DeepSeek V4\.1 Pro, OpenRouter, Reasoning$/ })
    expect(reasoning.textContent).toBe("DeepSeek V4.1 Prodeepseek/deepseek-v4.1-proOpenRouter")
    for (const o of within(dlg).getAllByRole("option")) expect(o.textContent).not.toMatch(/Reasoning|Image generation/)
  })

  test("Clear drops every pick; there's no Cancel", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd()
    await listbox(dlg)
    expect(within(dlg).queryByRole("button", { name: "Cancel" })).toBeNull()
    expect(within(dlg).queryByRole("button", { name: "Clear" })).toBeNull()
    await user.type(searchOf(dlg), "v4.1 pro")
    await user.click(option(dlg, /deepseek\/deepseek-v4\.1-pro/))
    await user.clear(searchOf(dlg))
    await user.type(searchOf(dlg), "qwen coder")
    await user.click(option(dlg, /qwen\/qwen-4-coder/))
    await user.click(within(dlg).getByRole("button", { name: "Clear" }))
    expect(within(dlg).getByRole("button", { name: "Add models" })).toBeDisabled()
    expect(within(dlg).queryByRole("button", { name: "Clear" })).toBeNull()
    // Clear goes with the picks; focus lands on the search, not the page.
    expect(document.activeElement).toBe(searchOf(dlg))
    expect(option(dlg, /qwen\/qwen-4-coder/)).toHaveAttribute("aria-selected", "false")
    expect(screen.getByRole("dialog", { name: "Add models" })).toBe(dlg)
  })

  test("no matches: Clear search empties the search and the capabilities, and goes back to the search", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd()
    await listbox(dlg)
    const trigger = within(dlg).getByRole("button", { name: "Capabilities" })
    await user.click(trigger)
    await user.click(within(await screen.findByRole("menu")).getByRole("menuitemcheckbox", { name: "Reasoning" }))
    await user.keyboard("{Escape}")
    await waitFor(() => expect(screen.queryByRole("menu")).toBeNull())
    await user.type(searchOf(dlg), "zzz nothing")
    expect(within(dlg).getByText("No models match “zzz nothing”.")).toBeInTheDocument()
    expect(within(dlg).queryByRole("listbox")).toBeNull()
    // The empty list is the plain list: its message starts on the content edge, with no class of its own.
    expect(dlg.querySelector(".am-list")!.className).toBe("am-list")
    await user.click(within(dlg).getByRole("button", { name: "Clear search" }))
    expect(searchOf(dlg).value).toBe("")
    expect(document.activeElement).toBe(searchOf(dlg))
    expect(trigger).toHaveTextContent(/^Capabilities$/)
    expect(Number(within(await listbox(dlg)).getAllByRole("option")[0]!.getAttribute("aria-setsize"))).toBeGreaterThan(400)
  })

  test("a link to one API opens on it; with nothing to filter by there's no Capabilities menu", async () => {
    calls = stubFetchWithDemo()
    const dlg = await openAdd("anthropic-api")
    await listbox(dlg)
    expect(within(within(dlg).getByRole("group", { name: "Custom APIs" })).getByRole("button", { name: "API: Anthropic API" })).toHaveClass("is-on")
    expect(within(dlg).queryByRole("button", { name: "Capabilities" })).toBeNull()
    expect(dlg.querySelector(".am-count")!.textContent).toBe("4")
  })

  test("while lists load: placeholder rows, no count; an API that lists nothing says so in the list", async () => {
    calls = stubFetchWithDemo({ "GET /api/providers/openrouter/models": { provider_id: "openrouter", models: [], cached: false, fetched_at: new Date().toISOString() } })
    const inner = globalThis.fetch
    let release!: () => void
    const gate = new Promise<void>((r) => (release = r))
    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
      if (String(input).startsWith("/api/providers/openrouter/models")) await gate
      return inner(input, init)
    })
    const dlg = await openAdd()
    const busy = await waitFor(() => {
      const el = dlg.querySelector('.am-list[aria-busy="true"]')
      expect(el).not.toBeNull()
      return el as HTMLElement
    })
    expect(busy.querySelectorAll(".am-skel")).toHaveLength(7)
    expect(within(busy).getByText("Loading models")).toHaveClass("sr-only")
    expect(dlg.querySelector(".am-count")!.textContent).toBe("")
    expect(dlg.querySelector(".am-note")).toBeNull()
    release()
    expect(await within(dlg).findByText("OpenRouter lists no models.")).toBeInTheDocument()
    expect(dlg.querySelector(".am-list")).not.toHaveAttribute("aria-busy")
    expect(dlg.querySelector(".am-note")).toBeNull()
  })
})

describe("Add models: the ledger look", () => {
  const sheet = () =>
    new TextDecoder().decode(readFileSync(decodeURIComponent(new URL("../styles/app.css", HERE).pathname))).replace(/\/\*[\s\S]*?\*\//g, "")
  const rule = (css: string, selector: string) => {
    const at = css.indexOf(`\n${selector} {`)
    if (at < 0) throw new Error(`no rule ${selector}`)
    return css.slice(css.indexOf("{", at) + 1, css.indexOf("}", at))
  }

  /** The first `@media <query>` block holding `marker`. */
  const block = (css: string, query: string, marker: string) => {
    for (let at = css.indexOf(`@media ${query} {`); at >= 0; at = css.indexOf(`@media ${query} {`, at + 1)) {
      const end = css.indexOf("\n}", at)
      const body = css.slice(css.indexOf("{", at) + 1, end)
      if (body.includes(marker)) return { at, body }
    }
    throw new Error(`no @media ${query} block holding ${marker}`)
  }

  test("up to three APIs sit in the segmented tray", async () => {
    calls = stubFetchWithDemo(await onlyApis(["anthropic-api", "aws-bedrock", "openrouter"]))
    const dlg = await openAdd(null)
    expect(within(dlg).getByRole("group", { name: "Custom APIs" })).toHaveClass("am-apis", "am-seg")
  })

  test("past three APIs the menu trigger stands alone, and the menu ticks the end of the line in view", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd(null)
    await listbox(dlg)
    const group = within(dlg).getByRole("group", { name: "Custom APIs" })
    expect(group).not.toHaveClass("am-seg")
    await user.click(within(group).getByRole("button", { name: "API: All APIs" }))
    const items = within(await screen.findByRole("menu")).getAllByRole("menuitemradio")
    for (const i of items) {
      expect(i.lastElementChild).toHaveClass("am-mi-check")
      expect(i.querySelector(".am-mi-box")).toBeNull()
    }
    // The tick shows only on the item that says it is checked.
    expect(items[0]!.lastElementChild).toHaveAttribute("data-checked")
    expect(items[1]!.lastElementChild).not.toHaveAttribute("data-checked")
    const css = sheet()
    expect(rule(css, ".am-mi-check svg")).toMatch(/visibility: hidden;/)
    expect(rule(css, ".am-mi-check[data-checked] svg")).toMatch(/visibility: visible;/)
  })

  test("a capability is a tick box in its menu, the same box the list ticks", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd()
    const list = await listbox(dlg)
    await user.click(within(dlg).getByRole("button", { name: "Capabilities" }))
    const menu = await screen.findByRole("menu")
    const reasoning = within(menu).getByRole("menuitemcheckbox", { name: "Reasoning" })
    expect(reasoning.firstElementChild).toHaveClass("am-mi-box")
    expect(reasoning.firstElementChild).not.toHaveAttribute("data-checked")
    await user.click(reasoning)
    expect(reasoning.firstElementChild).toHaveAttribute("data-checked")
    expect(within(list).getAllByRole("option")[0]!.firstElementChild).toHaveClass("am-check")
    const css = sheet()
    // Hollow unless told otherwise: a row or item that says nothing about its state never reads as picked.
    expect(rule(css, ".am-check,\n.am-mi-box")).toMatch(/width: 16px;[\s\S]*border: 1\.5px solid var\(--ctrl-edge\);\s*border-radius: 5px;\s*background: transparent;/)
    expect(rule(css, '.am-opt[aria-selected="true"] .am-check,\n.am-mi-box[data-checked]')).toMatch(/border-color: var\(--inv\);\s*background: var\(--inv\);/)
    expect(rule(css, ".am-mi-box svg")).toMatch(/visibility: hidden;/)
    expect(rule(css, ".am-mi-box[data-checked] svg")).toMatch(/visibility: visible;/)
    expect(css).not.toMatch(/aria-selected="false"|\.am-mi-(box|check)\[data-unchecked\]/)
  })

  test("the list rules its top edge only while rows are scrolled under the filters", async () => {
    calls = stubFetchWithDemo()
    const dlg = await openAdd()
    const list = await listbox(dlg)
    expect(list).not.toHaveAttribute("data-scrolled")
    list.scrollTop = 120
    fireEvent.scroll(list)
    expect(list).toHaveAttribute("data-scrolled")
    list.scrollTop = 0
    fireEvent.scroll(list)
    expect(list).not.toHaveAttribute("data-scrolled")
    const css = sheet()
    expect(rule(css, ".am-list")).toMatch(/border-top: 1px solid transparent;/)
    expect(rule(css, ".am-list[data-scrolled]")).toMatch(/border-top-color: var\(--edge\);/)
    // Where scrollbars take room, the list's is the portal's thin one, so rows end as near the field's edge as
    // they can.
    expect(rule(css, "*")).toMatch(/scrollbar-width: thin;/)
    expect(rule(css, ".am-list")).not.toMatch(/scrollbar-width/)
  })

  test("one line a model at dialog widths, names and ids each on one edge; two lines on phones", () => {
    const css = sheet()
    // The name column is a share of the list, not of its own row, so every id starts on the same edge.
    expect(rule(css, ".am-list")).toMatch(/--am-row: 40px;/)
    expect(rule(css, ".am-list")).toMatch(/container-type: inline-size;/)
    expect(rule(css, ".am-name")).toMatch(/flex: 0 0 34cqi;/)
    expect(rule(css, ".am-txt")).toMatch(/align-items: baseline;/)
    expect(rule(css, ".am-txt")).not.toMatch(/flex-direction/)
    // Touch rows are 44px; phones stack the name over the id in a 56px row.
    const touch = block(css, "(pointer: coarse), (max-width: 768px)", ".am-list")
    expect(touch.body).toMatch(/\.am-list \{\s*--am-row: 44px;/)
    const phone = block(css, "(max-width: 640px)", ".am-top")
    expect(phone.body).toMatch(/\.am-list \{\s*--am-row: 56px;/)
    expect(phone.body).toMatch(/\.am-txt \{\s*flex-direction: column;/)
    // Same specificity, so the phone block comes last to win.
    expect(phone.at).toBeGreaterThan(touch.at)
  })

  test("every box starts on the title's edge and the focused search keeps its footprint", () => {
    const css = sheet()
    // Field, filters, rows and footer share the top block's 24px inset; glyph and tick share the next column in.
    expect(rule(css, ".am-top")).toMatch(/padding: 18px 24px 8px;/)
    expect(rule(css, ".am-list")).toMatch(/padding: 2px 24px 8px;/)
    expect(rule(css, ".am-foot")).toMatch(/padding: 14px 24px;/)
    expect(rule(css, ".am-opt")).toMatch(/padding: 0 12px;/)
    expect(rule(css, ".am-field > svg.ic")).toMatch(/inset-inline-start: 11px;/)
    expect(rule(css, ".am-field")).toMatch(/border: 1px solid var\(--ctrl-edge\);/)
    // Read from the sheet, so moving any one of them breaks this: a row's inset + its tick + its gap is the field's
    // border + its text inset, and the glyph's centre is the tick's.
    const n = (selector: string, re: RegExp) => Number(rule(css, selector).match(re)![1])
    const rowInset = n(".am-opt", /padding: 0 (\d+)px;/)
    const tick = n(".am-check,\n.am-mi-box", /\bwidth: (\d+)px;/)
    const border = n(".am-field", /border: (\d+)px solid/)
    expect(rowInset + tick + n(".am-opt", /gap: (\d+)px;/)).toBe(border + n(".am .am-q", /padding-inline: (\d+)px \d+px;/))
    expect(rowInset + tick / 2).toBe(border + n(".am-field > svg.ic", /inset-inline-start: (\d+)px;/) + n("svg.ic.sm", /\bwidth: (\d+)px;/) / 2)
    // The count ends where the API names end: the field's border + its end inset is a row's end inset.
    expect(border + n(".am-count", /padding-inline-end: (\d+)px;/)).toBe(rowInset)
    // The Signal ring replaces the border inside the field's own box.
    expect(rule(css, ".am-field:focus-within")).toMatch(/border-color: transparent;\s*outline: 2px solid var\(--sig\);\s*outline-offset: -2px;/)
    // A menu trigger is a visible pill, so its box (not just its words) starts on that edge.
    expect(rule(css, '.am [data-slot="menu-trigger"].am-chip')).toMatch(/background: var\(--s1\);/)
    expect(rule(css, ".am-seg")).toMatch(/background: var\(--s1\);/)
  })

  test("a tap leaves no fill behind, and a long id that failed wraps inside its block", () => {
    const css = sheet()
    // Rows fill only under a pointer that hovers; on touch the row last pressed would keep the fill.
    expect(css).not.toMatch(/\n\.am-opt:hover \{/)
    const hover = block(css, "(hover: hover)", ".am-opt:hover")
    expect(hover.body).toMatch(/\.am-opt:hover \{\s*background: var\(--s1\);/)
    expect(hover.body).toMatch(/\.am-opt\[aria-disabled="true"\]:hover \{\s*background: transparent;/)
    // The keyboard's active row is not a hover: it keeps its fill and ring at every pointer.
    expect(rule(css, ".am-list:focus-visible .am-opt[data-active]")).toMatch(/background: var\(--s1\);\s*outline: 2px solid var\(--sig\);/)
    expect(css.indexOf("\n.am-list:focus-visible .am-opt[data-active] {")).toBeGreaterThan(hover.at)
    const id = rule(css, ".am-failed .mono")
    expect(id).toMatch(/min-width: 0;/)
    expect(id).toMatch(/overflow-wrap: anywhere;/)
    expect(rule(css, ".am-failed li")).toMatch(/flex-wrap: wrap;/)
  })
})

describe("Add models: never overwrites, never half-finishes", () => {
  test("if the routes can't load, it says so and adds nothing", async () => {
    calls = stubFetchWithDemo({ "GET /api/models": reply(500, { error: { type: "internal", message: "boom" } }) })
    const user = userEvent.setup()
    const dlg = await openAdd()
    expect(within(dlg).getByText("Couldn't load your routes, so nothing can be added yet.")).toBeInTheDocument()
    await listbox(dlg)
    await user.type(within(dlg).getByRole("searchbox", { name: "Search models" }), "v4.1 pro")
    await user.click(option(dlg, /deepseek\/deepseek-v4\.1-pro/))
    expect(within(dlg).getByRole("button", { name: "Add 1 model" })).toBeDisabled()
    await user.keyboard("{Enter}")
    expect(puts()).toHaveLength(0)
  })

  test("discovered models and every alias read as routed and can't be picked", async () => {
    const live = await demoFetch<ModelsListResponse>("GET", "/api/models")
    const extra: ModelListEntry[] = [
      { model: "qwen/qwen-4-coder", aliases: [], image_generation: false, tiers: 1, health: { available: true, targets: 1 }, source: "discovered" },
      { model: "my-pro", aliases: ["deepseek/deepseek-v4.1-pro"], image_generation: false, tiers: 1, health: { available: true, targets: 1 }, source: "explicit" },
    ]
    calls = stubFetchWithDemo({ "GET /api/models": { ...live, models: [...live.models, ...extra] } })
    const user = userEvent.setup()
    const dlg = await openAdd()
    await listbox(dlg)
    const search = within(dlg).getByRole("searchbox", { name: "Search models" })
    await user.type(search, "qwen coder")
    expect(option(dlg, /qwen\/qwen-4-coder/)).toHaveAttribute("aria-disabled", "true")
    expect(within(option(dlg, /qwen\/qwen-4-coder/)).getByText("Routed")).toBeInTheDocument()
    await user.clear(search)
    await user.type(search, "v4.1 pro")
    await user.click(option(dlg, /deepseek\/deepseek-v4\.1-pro/))
    expect(option(dlg, /deepseek\/deepseek-v4\.1-pro/)).toHaveAttribute("aria-selected", "false")
    expect(within(dlg).getByRole("button", { name: "Add models" })).toBeDisabled()
  })

  test("while adding it shows progress and can't be closed; then it closes itself", async () => {
    calls = stubFetchWithDemo()
    const inner = globalThis.fetch
    let release!: () => void
    const gate = new Promise<void>((r) => (release = r))
    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
      if ((init?.method ?? "GET").toUpperCase() === "PUT") await gate
      return inner(input, init)
    })
    const user = userEvent.setup()
    const dlg = await openAdd()
    await listbox(dlg)
    const search = within(dlg).getByRole("searchbox", { name: "Search models" })
    await user.type(search, "v4.1 pro")
    await user.click(option(dlg, /deepseek\/deepseek-v4\.1-pro/))
    await user.clear(search)
    await user.type(search, "qwen coder")
    await user.click(option(dlg, /qwen\/qwen-4-coder/))
    await user.click(within(dlg).getByRole("button", { name: "Add 2 models" }))
    const busy = await within(dlg).findByRole("button", { name: "Adding 1 of 2…" })
    // Disabled, yet it keeps focus rather than dropping it to the page.
    expect(busy).toHaveAttribute("aria-disabled", "true")
    expect(document.activeElement).toBe(busy)
    expect(within(dlg).getAllByText("Adding 1 of 2…")).toHaveLength(2)
    expect(within(dlg).queryByRole("button", { name: "Cancel" })).toBeNull()
    expect(within(dlg).getByRole("button", { name: "Close" })).toBeDisabled()
    expect(within(dlg).getByRole("button", { name: "Clear" })).toBeDisabled()
    await user.keyboard("{Escape}")
    expect(screen.getByRole("dialog", { name: "Add models" })).toBe(dlg)
    release()
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("2 routes created", undefined))
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Add models" })).toBeNull())
  })

  test("a model added from one API reads as added from every API", async () => {
    // The 409 below only simulates a refusal; the router itself has no create-only guard.
    const or = await demoFetch<{ models: ProviderModel[] }>("GET", "/api/providers/openrouter/models")
    const pro = or.models.find((m) => m.id === "deepseek/deepseek-v4.1-pro")!
    // The routes list stays as it was before the add, so only the dialog's own record can mark the second API's row.
    const frozen = await demoFetch<ModelsListResponse>("GET", "/api/models")
    calls = stubFetchWithDemo({
      "GET /api/models": frozen,
      "GET /api/providers/anthropic-api/models": { provider_id: "anthropic-api", models: [pro], cached: false, fetched_at: new Date().toISOString() },
      "PUT /api/models/qwen%2Fqwen-4-coder": reply(409, { error: { type: "conflict", message: "simulated refusal" } }),
    })
    const user = userEvent.setup()
    const dlg = await openAdd()
    await listbox(dlg)
    const search = within(dlg).getByRole("searchbox", { name: "Search models" })
    await user.type(search, "v4.1 pro")
    await user.click(option(dlg, /deepseek\/deepseek-v4\.1-pro/))
    await user.clear(search)
    await user.type(search, "qwen coder")
    await user.click(option(dlg, /qwen\/qwen-4-coder/))
    await user.click(within(dlg).getByRole("button", { name: "Add 2 models" }))
    await within(dlg).findByRole("alert")
    await user.click(within(dlg).getByRole("button", { name: "API: OpenRouter" }))
    await user.click(within(await screen.findByRole("menu")).getByRole("menuitemradio", { name: "All APIs" }))
    await user.clear(search)
    await user.type(search, "v4.1 pro")
    const rows = within(await listbox(dlg)).getAllByRole("option")
    expect(rows).toHaveLength(2)
    for (const r of rows) {
      expect(r).toHaveAttribute("aria-disabled", "true")
      expect(r).toHaveAttribute("aria-selected", "false")
      expect(r).toHaveAccessibleName(/, Added$/)
    }
  })

  test("an add that ends after the dialog was closed and opened again never closes the new one", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    let finish!: (o: AddOutcome) => void
    const onAdd = vi.fn(() => new Promise<AddOutcome>((r) => (finish = r)))
    const onOpenChange = vi.fn()
    const props = { title: "Add models", providers: [OR], unavailable: never, onAdd, onOpenChange }
    const { rerender } = render(<AddModelsDialog open {...props} />)
    let dlg = await screen.findByRole("dialog", { name: "Add models" })
    await user.click(within(await listbox(dlg)).getAllByRole("option")[0]!)
    await user.click(within(dlg).getByRole("button", { name: "Add 1 model" }))
    expect(onAdd).toHaveBeenCalledTimes(1)
    // The page closes it (a route change, say), then it opens again before the add answers.
    rerender(<AddModelsDialog open={false} {...props} />)
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
    rerender(<AddModelsDialog open {...props} />)
    dlg = await screen.findByRole("dialog", { name: "Add models" })
    const before = onOpenChange.mock.calls.length
    finish({ failed: [] })
    await new Promise((r) => setTimeout(r, 50))
    expect(onOpenChange.mock.calls.slice(before)).toEqual([])
    expect(screen.getByRole("dialog", { name: "Add models" })).toBe(dlg)
    // The new session starts fresh: nothing picked.
    expect(within(dlg).getByRole("button", { name: "Add models" })).toBeDisabled()
  })

  test("with no enabled custom API it points to Accounts", async () => {
    calls = stubFetchWithDemo({ "GET /api/providers": { providers: [] } })
    const dlg = await openAdd()
    expect(within(dlg).getByText("No custom APIs yet.")).toBeInTheDocument()
    expect(within(dlg).getByRole("link", { name: "Add one in Accounts" })).toHaveAttribute("href", "/accounts")
    expect(within(dlg).queryByRole("group", { name: "Custom APIs" })).toBeNull()
    expect(within(dlg).queryByRole("button", { name: "Capabilities" })).toBeNull()
    expect(within(dlg).queryByRole("button", { name: "Refresh model lists" })).toBeNull()
    expect(dlg.querySelector(".am-count")!.textContent).toBe("")
  })
})

describe("Accounts: Choose models", () => {
  test("picks exact ids from the saved API and appends them to Include", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    window.history.replaceState(null, "", "/accounts")
    render(<Accounts />)
    await screen.findByText("OpenRouter", undefined, { timeout: 5000 })
    await user.click(screen.getByRole("button", { name: "Edit OpenRouter" }))
    const editor = await screen.findByRole("dialog", { name: "Edit OpenRouter" })
    const include = within(editor).getByLabelText("Include patterns") as HTMLInputElement
    expect(include.value).toBe("deepseek-*, qwen-*")
    await user.click(within(editor).getByRole("button", { name: "Choose models" }))
    const dlg = await screen.findByRole("dialog", { name: "Choose OpenRouter models" })
    // One API: no API chips, the refresh still there.
    expect(within(dlg).queryByRole("button", { name: "OpenRouter" })).toBeNull()
    expect(within(dlg).queryByRole("group", { name: "Custom APIs" })).toBeNull()
    expect(within(dlg).getByRole("button", { name: "Refresh model lists" })).toBeInTheDocument()
    await listbox(dlg)
    await user.type(within(dlg).getByRole("searchbox", { name: "Search models" }), "nano banana")
    await user.click(option(dlg, /google\/gemini-nano-banana-3/))
    await user.click(within(dlg).getByRole("button", { name: "Include 1 model" }))
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Choose OpenRouter models" })).toBeNull())
    expect(include.value).toBe("deepseek-*, qwen-*, google/gemini-nano-banana-3")
    expect(calls.some((c) => c.method === "PUT")).toBe(false)
    // Exclude stays a free-text field for patterns.
    expect(within(editor).getByLabelText("Exclude patterns")).toBeInTheDocument()
  })

  test("marks models by the router's own matching; an empty Include says picking narrows it", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    window.history.replaceState(null, "", "/accounts")
    render(<Accounts />)
    await screen.findByText("OpenRouter", undefined, { timeout: 5000 })
    await user.click(screen.getByRole("button", { name: "Edit OpenRouter" }))
    const editor = await screen.findByRole("dialog", { name: "Edit OpenRouter" })
    const include = within(editor).getByLabelText("Include patterns") as HTMLInputElement
    await user.clear(include)
    await user.type(include, "*CODER*")
    await user.type(within(editor).getByLabelText("Exclude patterns"), "*banana*")
    await user.click(within(editor).getByRole("button", { name: "Choose models" }))
    let dlg = await screen.findByRole("dialog", { name: "Choose OpenRouter models" })
    await listbox(dlg)
    expect(within(dlg).queryByText(/Picking limits discovery/)).toBeNull()
    const search = within(dlg).getByRole("searchbox", { name: "Search models" })
    await user.type(search, "qwen coder")
    expect(option(dlg, /qwen\/qwen-4-coder/)).toHaveAccessibleName(/Included$/)
    expect(option(dlg, /qwen\/qwen-4-coder/)).toHaveAttribute("aria-disabled", "true")
    await user.clear(search)
    await user.type(search, "nano banana")
    expect(option(dlg, /google\/gemini-nano-banana-3/)).toHaveAccessibleName(/Excluded$/)
    await user.click(option(dlg, /google\/gemini-nano-banana-3/))
    expect(within(dlg).getByRole("button", { name: "Include models" })).toBeDisabled()
    await user.click(within(dlg).getByRole("button", { name: "Close" }))
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Choose OpenRouter models" })).toBeNull())

    await user.clear(include)
    await user.click(within(editor).getByRole("button", { name: "Choose models" }))
    dlg = await screen.findByRole("dialog", { name: "Choose OpenRouter models" })
    expect(within(dlg).getByText("Every model is discovered now. Picking limits discovery to your picks.")).toBeInTheDocument()
    expect(calls.some((c) => c.method === "PUT")).toBe(false)
  })
})

// ---------------------------------------------------------------- small, short phones

describe("Add models on a small, short phone", () => {
  /** The body of the first `@media <query>` block (holding `marker`, when given), comments stripped. */
  const mediaBody = (query: string, marker = "") => {
    const css = new TextDecoder()
      .decode(readFileSync(decodeURIComponent(new URL("../styles/app.css", HERE).pathname)))
      .replace(/\/\*[\s\S]*?\*\//g, "")
    for (let at = css.indexOf(`@media ${query} {`); at >= 0; at = css.indexOf(`@media ${query} {`, at + 1)) {
      let depth = 1
      let i = css.indexOf("{", at) + 1
      const open = i
      for (; depth > 0 && i < css.length; i++) depth += css[i] === "{" ? 1 : css[i] === "}" ? -1 : 0
      const body = css.slice(open, i - 1)
      if (body.includes(marker)) return { css, at, body }
    }
    throw new Error(`no @media ${query} block holding ${marker}`)
  }

  test("at ≤640 px wide and ≤520 px tall the sheet scrolls and the list gives up height, so Add stays reachable", () => {
    const { css, at, body } = mediaBody("(max-width: 640px) and (max-height: 520px)")
    const sheet = body.match(/\[data-slot="dialog-content"\]\.am,\s*\[data-slot="dialog-content"\]\.am:has\([^)]*\)\s*\{([^}]*)\}/)![1]!
    expect(sheet).toMatch(/overflow-y: auto;/)
    // The full-height sheet stays: only its overflow changes.
    expect(sheet).not.toMatch(/height/)
    // The list fills what the controls leave but never shrinks below its floor, so the sheet scrolls instead.
    const list = body.match(/\.am-list \{([^}]*)\}/)![1]!
    expect(list).toMatch(/flex: 1 0 auto;/)
    expect(list).toMatch(/min-height: 96px;/)
    expect(list).toMatch(/height: max\(96px, calc\(100dvh - 300px\)\);/)
    // Same specificity as the ≤640 px sheet, so it must come after it to win.
    expect(at).toBeGreaterThan(mediaBody("(max-width: 640px)", ".am-top").at)
    expect(css.slice(0, at).match(/\[data-slot="dialog-content"\]\.am \{[^}]*overflow-y: auto;/)).not.toBeNull()
  })

  test("short, wide screens: the dialog is as tall as its content up to the screen, and only the list shrinks", () => {
    const { css, body } = mediaBody("(max-height: 560px) and (min-width: 641px)")
    const dialog = body.match(/\[data-slot="dialog-content"\]\.am,\s*\[data-slot="dialog-content"\]\.am:has\([^)]*\)\s*\{([^}]*)\}/)![1]!
    // Content height, capped by the screen and its safe areas: the cap is what makes the list give way.
    expect(dialog).toMatch(/\bheight: fit-content;/)
    expect(dialog).toMatch(/max-height: calc\(100dvh - 16px - env\(safe-area-inset-top\) - env\(safe-area-inset-bottom\)\);/)
    expect(dialog).toMatch(/overflow-y: auto;/)
    expect(css.match(/\[data-slot="dialog-content"\]\.am \{([^}]*)\}/)![1]!).toMatch(/display: flex;\s*flex-direction: column;/)
    // The list is the one part that shrinks: up to 280px, never under 96px, and no fixed height to keep in step
    // with the rest (a touch-height field, 44px buttons up to 768px wide, a note line all just take from it).
    const list = body.match(/\.am-list \{([^}]*)\}/)![1]!
    expect(list).toMatch(/flex: 0 1 280px;/)
    expect(list).toMatch(/min-height: 96px;/)
    expect(list).not.toMatch(/(^|[^-])\bheight:|calc\(/)
    // Under a note (its line, plus the room Try again's 44px touch box needs) the floor gives 12px, so a 740x360
    // screen still shows Add without scrolling.
    expect(body.match(/\n  \.am:has\(\.am-note\) \.am-list \{([^}]*)\}/)![1]!.trim()).toBe("min-height: 84px;")
    // Nothing else in the dialog may shrink or grow, or the list would not be the part that gives.
    for (const part of [".am-top", ".am-failed", ".am-foot"]) expect(css.match(new RegExp(`\\n\\${part} \\{([^}]*)\\}`))![1]!).toMatch(/flex: none;/)
    // Short screens trade padding for rows.
    expect(body.match(/\.am-top \{([^}]*)\}/)![1]!).toMatch(/padding-top: 12px;/)
    expect(body.match(/\.am-foot \{([^}]*)\}/)![1]!).toMatch(/padding-block: 10px;/)
    // The filter row is one line however many APIs there are.
    const filters = css.match(/\n\.am-filters \{([^}]*)\}/)![1]!
    expect(filters).toMatch(/flex-wrap: nowrap;/)
    expect(filters).toMatch(/overflow-x: auto;/)
    // Up to 768px wide the portal's own touch rule makes every button 44px, the footer's included: nothing under
    // `.am` sizes the footer's buttons at dialog widths, so no rule here may assume a 32px one.
    expect(css.slice(0, css.indexOf("@media (max-width: 640px) {", css.indexOf("\n.am-foot {")))).not.toMatch(/\.am \.am-foot \.btn \{[^}]*height/)
    expect(css).toMatch(/@media \(max-width: 768px\) \{[\s\S]*?\n  \.btn,\n  \.btn-sm,\n  \.btn-lg \{[^}]*height: 44px;/)
  })

  test("coarse pointers at dialog widths: the filter scroller leaves room for the chips' 8 px hit boxes", () => {
    const { css, body } = mediaBody("(pointer: coarse) and (min-width: 641px)", ".am-chip")
    const after = body.match(/\.am \.am-chip::after \{([^}]*)\}/)![1]!
    expect(after).toMatch(/inset: -8px -2px;/)
    // overflow-x makes the scroller clip vertically too, so its padding must cover the 8 px the hit boxes reach.
    const filters = body.match(/\.am-filters \{([^}]*)\}/)![1]!
    expect(filters).toMatch(/padding: 8px 4px;/)
    expect(filters).toMatch(/margin: -8px -4px;/)
    // A tray chip's hit box starts inside its 3 px border, so it reaches 3 px further to net the same 8 px.
    expect(body.match(/\.am \.am-seg \.am-chip::after \{([^}]*)\}/)![1]!).toMatch(/inset: -11px -5px;/)
    expect(css.match(/\n\.am \.am-seg \.am-chip \{([^}]*)\}/)![1]!).toMatch(/border: 3px solid transparent;/)
    // The hit boxes end inside the top block's own bottom padding (8 px, at every pointer), so the top block never
    // stacks over the list: a press on a scrolled row's top edge reaches the row, not the scroller's padding or a
    // chip. 8 + 1 (the list's rule) + 2 keeps a row's box 11 px under the chips.
    expect(css.match(/\n\.am-list \{([^}]*)\}/)![1]!).toMatch(/padding: 2px 24px 8px;/)
    const top = css.match(/\n\.am-top \{([^}]*)\}/)![1]!
    expect(top).toMatch(/padding: 18px 24px 8px;/)
    expect(top).not.toMatch(/z-index/)
    expect(top).not.toMatch(/position/)
    expect(body).not.toMatch(/\.am-top \{/)
    expect(body).not.toMatch(/z-index/)
  })

  test("coarse pointers change no box at dialog widths but a note line's, and short screens need no coarse-only rule", () => {
    const { css, body } = mediaBody("(pointer: coarse) and (min-width: 641px)", ".am-chip")
    // The scroller's padding is paid back by its margin.
    expect(body.match(/\.am-filters \{([^}]*)\}/)![1]!).toMatch(/margin: -8px -4px;\s*padding: 8px 4px;/)
    // Every other rule in the block is a hit box or a 44px target, except the note's margins, which hold Try again's
    // 44px box: centred on its 18px line it reaches 13px each side, past the chips' 8px boxes in the 10px gap above
    // and short of the list's top edge, 8px (the top block's padding) below.
    const sized = [...body.matchAll(/([^{}]+)\{([^{}]*)\}/g)]
      .filter(([, , decls = ""]) => /(^|[\s;])(margin|padding|height|min-height|border)[a-z-]*:/.test(decls))
      .map(([, sel = ""]) => sel.trim())
    expect(sized).toEqual([".am-filters", ".am-note", ".am .am-retry::after", ".am-mi"])
    expect(body.match(/\.am-note \{([^}]*)\}/)![1]!.trim()).toBe("margin: 12px 0 6px;")
    expect(css.match(/\n\.am-top \{([^}]*)\}/)![1]!).toMatch(/gap: 10px;/)
    expect(css.match(/\n\.am-top \{([^}]*)\}/)![1]!).toMatch(/padding: 18px 24px 8px;/)
    expect(css.match(/\n\.am-note \{([^}]*)\}/)![1]!).toMatch(/line-height: 18px;/)
    expect(body).toMatch(/\n  \.am \.am-retry::after \{\s*inset: calc\(50% - 22px\) -4px auto;\s*height: 44px;\s*\}/)
    const reach = (44 - 18) / 2
    expect(8 + reach).toBeLessThan(10 + 12)
    expect(reach).toBeLessThan(6 + 8)
    // The shrinking list absorbs that line, so short screens have no coarse-only block to keep in step.
    expect(css).not.toContain("@media (pointer: coarse) and (max-height: 560px) and (min-width: 641px)")
  })

  test("both menus scroll inside the room beside their trigger", () => {
    const { css } = mediaBody("(max-width: 640px)", ".am-top")
    const menu = css.match(/\n\.am-menu \{([^}]*)\}/)![1]!
    expect(menu).toMatch(/max-height: min\(360px, var\(--available-height, 360px\)\);/)
    expect(menu).toMatch(/overflow-y: auto;/)
    expect(menu).toMatch(/overscroll-behavior: contain;/)
  })

  test("Try again is a 44 px target on phones, clear of the chips above and the list's top edge below", () => {
    const { css, body } = mediaBody("(max-width: 640px)", ".am-chip")
    // A phone chip is its own 44 px box and the filter row's padding is paid back by its margin, so the 10 px gap
    // plus the note's 4 px clears Try again's box (13 px past its 18 px line); 6 px plus the top block's 8 px
    // bottom padding keep it off the list.
    expect(body.match(/\.am-filters \{([^}]*)\}/)![1]!).toMatch(/margin: -4px -16px;\s*padding: 4px 16px;/)
    expect(body.match(/\.am-top \{([^}]*)\}/)![1]!).toMatch(/padding: 10px 16px 8px;/)
    expect(body.match(/\.am-note \{([^}]*)\}/)![1]!.trim()).toBe("margin: 4px 0 6px;")
    expect(body).toMatch(
      /\n  \.am \.am-retry::after \{\s*content: "";\s*position: absolute;\s*inset: calc\(50% - 22px\) -4px auto;\s*height: 44px;\s*\}/
    )
    const reach = (44 - 18) / 2
    expect(reach).toBeLessThan(10 + 4)
    expect(reach).toBeLessThan(6 + 8)
    // The box hangs off the button itself, which never breaks across lines, so it is always one box.
    const retry = css.match(/\n\.am \.am-retry \{([^}]*)\}/)![1]!
    expect(retry).toMatch(/position: relative;/)
    expect(retry).toMatch(/white-space: nowrap;/)
  })

  test("on phones every chip and menu trigger is itself a 44 px target", () => {
    const { body } = mediaBody("(max-width: 640px)", ".am-chip")
    const chip = body.match(/\.am \.am-chip \{([^}]*)\}/)![1]!
    expect(chip).toMatch(/min-width: 44px;/)
    expect(chip).toMatch(/min-height: 44px;/)
    expect(chip).toMatch(/\bheight: 44px;/)
    // The pill drawn inside stays 36 px: transparent borders inset the paint, never the box.
    expect(body.match(/\.am \[data-slot="menu-trigger"\]\.am-chip \{([^}]*)\}/)![1]!).toMatch(/border-width: 4px 0;\s*background-clip: padding-box;/)
    expect(body.match(/\.am-seg::before \{([^}]*)\}/)![1]!).toMatch(/inset: 4px 0;/)
    expect(body).not.toMatch(/\.am \.am-chip \{[^}]*(?:max-height|padding-block)/)
  })
})
