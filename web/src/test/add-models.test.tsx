import { render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import { ApiError } from "../api/errors"
import type { ApiProvider, ProviderModel } from "../api/types"
import { buildRows, moveActive, offeredCapabilities, pickKey, rowWindow, togglePick, type ModelPick } from "../components/AddModelsDialog"
import type { ModelLoad } from "../lib/providerModels"
import { Accounts, appendPatterns } from "../views/Accounts"
import { Routes, addRoutes, routeBatch, routeTaken } from "../views/Routes"
import { reply, stubFetchWithDemo, type Call } from "./fetch-demo"

const toastMock = vi.hoisted(() => Object.assign(vi.fn(), { error: vi.fn(), warning: vi.fn(), info: vi.fn(), success: vi.fn() }))
vi.mock("@ui-sdk/react/toast", async (orig) => ({ ...(await orig<object>()), toast: toastMock }))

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
const never = () => false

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
  const taken = routeTaken(["claude-opus-5-5"])

  test("a model already routed, by name or as an API's upstream model, is taken", () => {
    expect(taken(AN, "claude-opus-5-5")).toBe(true)
    expect(taken(OR, "anthropic/claude-opus-5.5")).toBe(true)
    expect(taken(OR, "qwen/qwen-4-coder")).toBe(false)
  })

  test("toggling picks and unpicks; a taken row never changes", () => {
    const rows = buildRows([OR], { openrouter: ready(OR_MODELS) }, ["openrouter"], "", [], taken)
    expect(rows.map((r) => r.taken)).toEqual([true, false, false, false])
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

  test("only the rows in view, plus a margin, render", () => {
    expect(rowWindow(0, 520, 52, 4096, 8)).toEqual([0, 19])
    expect(rowWindow(52 * 1000, 520, 52, 4096, 8)).toEqual([992, 1019])
    expect(rowWindow(52 * 4095, 520, 52, 4096, 8)).toEqual([4087, 4096])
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
const listbox = (dlg: HTMLElement) => within(dlg).findByRole("listbox", { name: "Models" }, { timeout: 5000 })
const option = (dlg: HTMLElement, id: RegExp) => within(dlg).getByRole("option", { name: id })

describe("Add models dialog", () => {
  test("opens on the linked API with the search focused, and adds the picked models as routes", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd()
    await waitFor(() => expect(window.location.search).toBe(""))
    const search = within(dlg).getByRole("searchbox", { name: "Search models" })
    await waitFor(() => expect(document.activeElement).toBe(search))
    const group = within(dlg).getByRole("group", { name: "Custom APIs" })
    expect(within(group).getByRole("button", { name: "OpenRouter" })).toHaveAttribute("aria-pressed", "true")
    expect(within(group).getByRole("button", { name: "Anthropic API" })).toHaveAttribute("aria-pressed", "false")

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
    expect(within(dlg).getByText("2 selected")).toBeInTheDocument()

    // Already routed: shown as added, and clicking it picks nothing.
    await user.clear(search)
    await user.type(search, "claude opus 5.5")
    const opus = option(dlg, /anthropic\/claude-opus-5\.5/)
    expect(opus).toHaveAttribute("aria-disabled", "true")
    expect(within(opus).getByText("Added")).toBeInTheDocument()
    await user.click(opus)
    expect(within(dlg).getByText("2 selected")).toBeInTheDocument()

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
    expect(list.getAttribute("aria-activedescendant")).toBe("am-opt-0")
    await user.keyboard("{ArrowDown}")
    expect(list.getAttribute("aria-activedescendant")).toBe("am-opt-1")
    await user.keyboard(" ")
    expect(document.getElementById("am-opt-1")).toHaveAttribute("aria-selected", "true")
    expect(document.getElementById("am-opt-0")).toHaveAttribute("aria-selected", "false")
    await user.keyboard("{End}")
    const last = Number(document.getElementById("am-opt-0")!.getAttribute("aria-setsize")) - 1
    expect(list.getAttribute("aria-activedescendant")).toBe(`am-opt-${last}`)
    await user.keyboard("{Home}{ArrowUp}")
    expect(document.activeElement).toBe(search)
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
    expect(within(dlg).getByText("1 selected")).toBeInTheDocument()
    await user.clear(search)
    await user.type(search, "v4.1 pro")
    expect(option(dlg, /deepseek\/deepseek-v4\.1-pro/)).toHaveAttribute("aria-disabled", "true")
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
    await user.click(within(dlg).getByRole("button", { name: "Refresh models from OpenRouter" }))
    await waitFor(() => expect(modelLists().map((c) => c.url)).toContain("/api/providers/openrouter/models?refresh=1"))
    expect(modelLists().filter((c) => c.url.includes("refresh=1"))).toHaveLength(1)
  })

  test("capability chips narrow the list to what the list reports", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd()
    await listbox(dlg)
    const caps = within(dlg).getByRole("group", { name: "Capabilities" })
    expect(within(caps).getAllByRole("button").map((b) => b.textContent)).toEqual(["Image generation", "Reasoning"])
    await user.click(within(caps).getByRole("button", { name: "Reasoning" }))
    const ids = within(await listbox(dlg)).getAllByRole("option").map((o) => o.querySelector(".am-id")!.textContent)
    expect(ids).toEqual(["anthropic/claude-opus-5.5", "deepseek/deepseek-v4.1-pro", "openai/gpt-6.3-astra"])
    await user.click(within(caps).getByRole("button", { name: "Image generation" }))
    expect(within(dlg).getByText("No matches.")).toBeInTheDocument()
  })

  test("thousands of models stay a window; End reaches the last one", async () => {
    const big = Array.from({ length: 4096 }, (_, i) => model(`vendor/model-${String(i).padStart(4, "0")}`))
    calls = stubFetchWithDemo({ "GET /api/providers/openrouter/models": { provider_id: "openrouter", models: big, cached: false, fetched_at: new Date().toISOString() } })
    const user = userEvent.setup()
    const dlg = await openAdd()
    const list = await listbox(dlg)
    expect(within(list).getAllByRole("option").length).toBeLessThan(60)
    expect(within(dlg).getByText("4,096 models")).toBeInTheDocument()
    await user.click(list)
    await user.keyboard("{End}")
    expect(list.getAttribute("aria-activedescendant")).toBe("am-opt-4095")
    expect(document.getElementById("am-opt-4095")).toHaveTextContent("vendor/model-4095")
    await user.keyboard(" ")
    expect(within(dlg).getByRole("button", { name: "Add 1 model" })).toBeEnabled()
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
    // One API: no API chips, its refresh still there.
    expect(within(dlg).queryByRole("button", { name: "OpenRouter" })).toBeNull()
    expect(within(dlg).getByRole("button", { name: "Refresh models from OpenRouter" })).toBeInTheDocument()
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
})
