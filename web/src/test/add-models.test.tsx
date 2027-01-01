import { readFileSync } from "node:fs"
import { act, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import { ApiError } from "../api/errors"
import type { Account, ApiProvider, DirectoryModel, ModelDetails, ModelRoute, ModelSourceList, ModelsListResponse, SourceModel } from "../api/types"
import { AddModelsDialog } from "../components/AddModelsDialog"
import { lineTops, lineWindow, moveActive } from "../components/ModelGrid"
import {
  SUGGESTED_MODELS,
  addDetails,
  directoryDetails,
  editBody,
  editedFields,
  formValues,
  formatContext,
  inputTypes,
  lastSource,
  parseContext,
  plainReason,
  refreshProblem,
  refusal,
  rememberSource,
  sourcesOf,
  subscriptionName,
  type Source,
} from "../lib/modelSources"
import { useResource } from "../lib/resource"
import { Routes, routedAliases, routedNames } from "../views/Routes"
import { reply, stubFetchWithDemo, undoAtEnd, type Call } from "./fetch-demo"

const toastMock = vi.hoisted(() => Object.assign(vi.fn(), { error: vi.fn(), warning: vi.fn(), info: vi.fn(), success: vi.fn() }))
vi.mock("@ui-sdk/react/toast", async (orig) => ({ ...(await orig<object>()), toast: toastMock }))

// Held in a variable so Vite leaves `new URL(…, import.meta.url)` alone (see brand-assets.test.tsx).
const HERE = import.meta.url

let calls: Call[] = []
beforeEach(() => {
  vi.clearAllMocks()
  localStorage.clear()
  window.history.replaceState(null, "", "/routes")
})
afterEach(() => {
  vi.unstubAllGlobals()
  localStorage.clear()
  window.history.replaceState(null, "", "/")
})

// ---------------------------------------------------------------- a source of our own

const OR: Source = {
  kind: "api_provider",
  id: "or",
  key: "api_provider:or",
  name: "OpenRouter",
  tag: "API",
  api: { id: "or", name: "OpenRouter", discovery: { enabled: false } } as ApiProvider,
}
const TWO: Source = { ...OR, id: "two", key: "api_provider:two", name: "Second", api: { id: "two", name: "Second", discovery: { enabled: false } } as ApiProvider }
const GPT: Source = { kind: "subscription", id: "codex", key: "subscription:codex", name: "ChatGPT Plus", tag: "Plan", accounts: ["cx-1", "cx-2"] }

const BASE = "/api/model-sources/api_provider/or"
const LIST = `GET ${BASE}/models`
const ADD = `POST ${BASE}/add`
const REMOVE = `POST ${BASE}/remove`
const DIR = "GET /api/model-directory"

const m = (id: string, over: Partial<SourceModel> = {}): SourceModel => ({ id, image_generation: false, listed: true, state: "available", ...over })
const listOf = (models: SourceModel[], over: Partial<ModelSourceList> = {}): ModelSourceList => ({
  list: { status: "ok" },
  fetched_at: new Date().toISOString(),
  cached: false,
  truncated: false,
  total: models.filter((x) => x.listed).length,
  models,
  ...over,
})
const conflict = (message: string, info: object = {}) => reply(409, { error: { type: "conflict", message, ...info } })
/** Long enough for an answer already given to reach the window. */
const settled = () => act(() => new Promise<void>((r) => setTimeout(r, 20)))
/** An answer that waits until it is let go. */
function gate<T>() {
  let open!: (v: T) => void
  const wait = new Promise<T>((r) => (open = r))
  return { wait, open }
}

async function openWith(overrides: Record<string, unknown>, props: Partial<Parameters<typeof AddModelsDialog>[0]> = {}) {
  calls = stubFetchWithDemo(overrides)
  const onOpenChange = vi.fn()
  const onEditRoute = vi.fn()
  const view = render(<AddModelsDialog open onOpenChange={onOpenChange} sources={[OR]} onEditRoute={onEditRoute} {...props} />)
  const dlg = await screen.findByRole("dialog")
  return { dlg, onOpenChange, onEditRoute, view, user: userEvent.setup() }
}
const grid = (dlg: HTMLElement) => within(dlg).findByRole("grid", { name: "Models" })
const btn = (dlg: HTMLElement, name: string | RegExp) => within(dlg).getByRole("button", { name })
const search = (dlg: HTMLElement) => within(dlg).getByRole("searchbox")
/** What the window says of the list: how many models, how old it is or what it is doing, and what went wrong. */
const count = (dlg: HTMLElement) => dlg.querySelector(".am-count")!.textContent
const when = (dlg: HTMLElement) => dlg.querySelector(".am-when")!.textContent
const problem = (dlg: HTMLElement) => dlg.querySelector(".am-problem")!.textContent
const pickProvider = async (user: ReturnType<typeof userEvent.setup>, dlg: HTMLElement, name: RegExp) => {
  await user.click(btn(dlg, /^Provider/))
  await user.click(within(await screen.findByRole("menu")).getByRole("menuitemradio", { name }))
}
const rowNames = (dlg: HTMLElement) => [...dlg.querySelectorAll(".am-item-row .am-name")].map((x) => x.textContent)
/** Stands for the page behind the window: it loads again whenever the window tells the pages to. */
function PageBehind() {
  useResource("/api/page-behind")
  return null
}
const PAGE = "GET /api/page-behind"
const sent = (key: string) => calls.filter((c) => `${c.method} ${c.url.split("?")[0]}` === key)

// ---------------------------------------------------------------- the rules

describe("the provider menu", () => {
  const acct = (id: string, provider: string, plan_tier: string, over: Partial<Account> = {}) => ({ id, provider, plan_tier, enabled: true, ...over }) as Account

  test("a subscription is named by its plan only when every enabled account has the same one", () => {
    expect(subscriptionName("codex", [acct("a", "codex", "plus"), acct("b", "codex", "plus")])).toBe("ChatGPT Plus")
    expect(subscriptionName("claude_code", [acct("a", "claude_code", "max_20x")])).toBe("Claude Max 20x")
    // A plan that names its brand isn't named twice.
    expect(subscriptionName("grok", [acct("a", "grok", "SuperGrok")])).toBe("SuperGrok")
    expect(subscriptionName("grok", [acct("a", "grok", "premium_plus")])).toBe("Grok Premium plus")
    expect(subscriptionName("codex", [acct("a", "codex", "plus"), acct("b", "codex", "pro")])).toBe("ChatGPT subscription")
    expect(subscriptionName("claude_code", [acct("a", "claude_code", "")])).toBe("Claude subscription")
    expect(subscriptionName("codex", [acct("a", "codex", "free", { plan_tier_pending: true })])).toBe("ChatGPT subscription")
  })

  test("subscriptions with an enabled account come first, once each, then enabled APIs", () => {
    const accounts = [acct("m", "muse", "standard"), acct("c1", "codex", "plus"), acct("c2", "codex", "plus"), acct("c3", "codex", "pro", { enabled: false }), acct("a", "antigravity", "ultra", { enabled: false })]
    const apis = [
      { id: "or", name: "OpenRouter", enabled: true },
      { id: "off", name: "Off", enabled: false },
      { id: "bare", name: "", enabled: true },
    ] as ApiProvider[]
    expect(sourcesOf(accounts, apis).map((s) => [s.name, s.tag, s.key])).toEqual([
      ["ChatGPT Plus", "Plan", "subscription:codex"],
      ["Muse Standard", "Plan", "subscription:muse"],
      ["OpenRouter", "API", "api_provider:or"],
      ["bare", "API", "api_provider:bare"],
    ])
    expect(sourcesOf(accounts, apis)[0]!.accounts).toEqual(["c1", "c2"])
  })
})

describe("words", () => {
  test("a refusal says why without code marks, and only a 409 that names a state carries one", () => {
    expect(plainReason("route `nick` already has `org/b`")).toBe("Route nick already has org/b")
    expect(plainReason("`org/a` is already added")).toBe("org/a is already added")
    const e = (status: number, info: Record<string, unknown>) => new ApiError(status, "conflict", "no", info)
    expect(refusal(e(409, { state: "elsewhere", route: "nick" }))).toEqual({ reason: "No", now: { state: "elsewhere", route: "nick" } })
    expect(refusal(e(409, { state: "available" }))).toEqual({ reason: "No", now: { state: "available" } })
    expect(refusal(e(409, {}))).toEqual({ reason: "No" })
    expect(refusal(e(409, { state: "odd" }))).toEqual({ reason: "No" })
    expect(refusal(e(400, { state: "added" }))).toEqual({ reason: "No" })
  })

  test("a subscription's refresh is a problem only when none of its own accounts answered", () => {
    const sum = { enabled: true, refreshed_sources: [{ source_kind: "subscription" as const, source_id: "x", models: 1 }], discovered_models: 1, pruned: 0, last_refresh_at: null, errors: [{ source_kind: "subscription" as const, source_id: "a", message: "timed out after 15s" }] }
    expect(refreshProblem(sum, ["a", "b"])).toBe("Timed out")
    expect(refreshProblem(sum, ["a", "x"])).toBeNull()
    expect(refreshProblem(sum, ["b"])).toBeNull()
    expect(refreshProblem({ ...sum, enabled: false }, ["x"])).toBe("Model discovery is off")
  })

  test("a context window reads and writes the same size", () => {
    for (const [text, n] of [["200K", 200_000], ["200k", 200_000], ["1M", 1_000_000], ["1.05M", 1_050_000], ["131072", 131_072], ["131,072", 131_072], [" 8 K ", 8000]] as const) expect(parseContext(text)).toBe(n)
    expect(parseContext("  ")).toBeNull()
    for (const bad of ["0", "big", "1.5", "-1", "200KB", "101M", "1,2"]) expect(parseContext(bad)).toBeUndefined()
    for (const n of [1, 999, 1000, 8192, 128_000, 131_072, 200_000, 1_000_000, 1_048_576, 1_050_000, 2_000_000]) expect(parseContext(formatContext(n))).toBe(n)
    expect([1_000_000, 200_000, 1_050_000, 131_072].map(formatContext)).toEqual(["1M", "200K", "1.05M", "131,072"])
  })

  test("input types always hold text, each once", () => {
    expect(inputTypes([])).toEqual(["text"])
    expect(inputTypes(["pdf", "image", "pdf", "text"])).toEqual(["text", "image", "pdf"])
  })

  test("names a client can already call: every route and alias, each refused alias once", () => {
    const models = [{ model: "a", aliases: ["x"] }, { model: "b", aliases: [] }] as unknown as ModelsListResponse["models"]
    expect(routedNames(models)).toEqual(["a", "x", "b"])
    expect(routedAliases(["x", "y", "x"], new Set(routedNames(models)))).toEqual(["x"])
  })

  test("the suggested models are the five approved ones, in their order", () => {
    expect(SUGGESTED_MODELS).toEqual(["z-ai/glm-5.4", "moonshotai/kimi-k3.1-pro", "qwen/qwen4-max", "minimax/minimax-m4", "deepseek/deepseek-v4.1-flash-1214"])
  })
})

describe("the custom model form's rules", () => {
  const details = (typed: Parameters<typeof formValues>[0], known: Parameters<typeof formValues>[1] = {}, id = "acme/foo") => addDetails(id, formValues(typed, known), known)
  const DEV: DirectoryModel = { id: "acme/foo", display_name: "Foo", image_generation: false, context_window: 400_000, input_modalities: ["text", "pdf"], efforts: ["low", "high"], state: "available" }

  test("Vision starts on, and is left unsaid while nobody touched Accepts and nothing is known", () => {
    expect(formValues({}, {}).accepts.value).toEqual(["image"])
    expect(details({})).toBeUndefined()
    expect(details({ name: "Foo" })).toEqual({ display_name: "Foo" })
    expect(details({ accepts: ["image", "pdf"] })).toEqual({ input_modalities: ["text", "image", "pdf"] })
    expect(details({ accepts: [] })).toEqual({ input_modalities: ["text"] })
  })

  test("models.dev fills whatever wasn't typed", () => {
    expect(details({}, { directory: DEV })).toEqual({ display_name: "Foo", context_window: 400_000, input_modalities: ["text", "pdf"], efforts: ["low", "high"], image_generation: false })
    expect(details({ name: "Mine", context: "" }, { directory: DEV })).toEqual({ display_name: "Mine", input_modalities: ["text", "pdf"], efforts: ["low", "high"], image_generation: false })
    // A name that is only the id says nothing.
    expect(details({ name: "acme/foo", context: "8K" })).toEqual({ context_window: 8000 })
  })

  test("what the API's own list says is left to the router, unless there is more to say; then it goes along", () => {
    const listed = m("acme/foo", { display_name: "Listed", efforts: ["low", "high"], default_effort: "low", image_generation: true })
    expect(details({}, { listed })).toBeUndefined()
    expect(details({ context: "8K" }, { listed })).toEqual({ display_name: "Listed", context_window: 8000, efforts: ["low", "high"], default_effort: "low", image_generation: true })
    // Efforts emptied by hand must not come back from the list.
    expect(details({ efforts: "" }, { listed })).toEqual({ display_name: "Listed", image_generation: true })
    expect(details({}, { listed, directory: DEV })).toMatchObject({ display_name: "Listed", context_window: 400_000 })
  })

  test("what a model had when it was removed here comes first", () => {
    const removed: ModelDetails = { display_name: "Old", input_modalities: ["text", "file"], default_effort: "high", efforts: ["high"], image_generation: true }
    expect(details({}, { removed, directory: DEV })).toEqual({ ...removed, context_window: 400_000 })
  })

  test("a models.dev model added as it is takes its facts with it", () => {
    expect(directoryDetails({ ...DEV, input_modalities: ["pdf", "pdf"] })).toEqual({ display_name: "Foo", context_window: 400_000, input_modalities: ["text", "pdf"], efforts: ["low", "high"], image_generation: false })
    expect(directoryDetails({ id: "x", image_generation: true, state: "available" })).toEqual({ image_generation: true })
  })

  test("an edit sends only what changed; an emptied field is null", () => {
    const model = m("acme/foo", { display_name: "Foo", context_window: 1000, input_modalities: ["text", "image", "file"], efforts: ["low"], state: "added" })
    expect(editedFields(model, {})).toEqual({})
    expect(editedFields(model, { name: "Foo ", context: "1K", accepts: ["file", "image"], efforts: "low" })).toEqual({})
    expect(editedFields(model, { name: "", context: "", efforts: " " })).toEqual({ display_name: null, context_window: null, efforts: null })
    // A type the form has no chip for stays.
    expect(editedFields(model, { accepts: ["image", "pdf"] })).toEqual({ input_modalities: ["text", "image", "pdf", "file"] })
  })

  test("an edit gives tiers, aliases and the image flag back as they are, and a discovered route's efforts too", () => {
    const route: ModelRoute = {
      model: "acme/foo",
      aliases: ["foo"],
      image_generation: true,
      efforts: ["low", "high"],
      default_effort: "high",
      tiers: [{ name: "mine", strategy: "lowest_cost", target: { kind: "api_provider_pool", providers: ["or"] } }],
      source: { kind: "explicit" },
    }
    const kept = { tiers: route.tiers, aliases: ["foo"], image_generation: true }
    expect(editBody(route, { context_window: 5 })).toEqual({ ...kept, context_window: 5 })
    const found: ModelRoute = { ...route, source: { kind: "discovered", source_kind: "api_provider", sources: ["or"] } }
    expect(editBody(found, { context_window: 5 })).toEqual({ ...kept, context_window: 5, efforts: ["low", "high"], default_effort: "high" })
    expect(editBody(found, { efforts: ["low"] })).toEqual({ ...kept, efforts: ["low"] })
    expect(editBody(found, { efforts: null })).toEqual({ ...kept, efforts: null })
  })
})

describe("the list's window", () => {
  test("only the lines in view, plus a margin, render, whatever their heights", () => {
    const tops = lineTops([36, 52, 152, 52, 52])
    expect(tops).toEqual([0, 36, 88, 240, 292, 344])
    expect(lineWindow(tops, 0, 80, 0)).toEqual([0, 2])
    expect(lineWindow(tops, 100, 100, 0)).toEqual([2, 3])
    expect(lineWindow(tops, 250, 500, 0)).toEqual([3, 5])
    expect(lineWindow([0], 0, 100, 0)).toEqual([0, 0])
    const [a, b] = lineWindow(lineTops(Array.from({ length: 5000 }, () => 52)), 52_000, 520, 416)
    expect([a, b]).toEqual([992, 1019])
  })

  test("arrows, Home, End and pages stay inside the list", () => {
    expect(moveActive(0, 5, "ArrowDown")).toBe(1)
    expect(moveActive(4, 5, "ArrowDown")).toBe(4)
    expect(moveActive(0, 5, "ArrowUp")).toBe(0)
    expect(moveActive(2, 5, "End")).toBe(4)
    expect(moveActive(4, 50, "PageDown", 10)).toBe(14)
    expect(moveActive(0, 0, "Home")).toBeNull()
    expect(moveActive(0, 5, "a")).toBeNull()
  })
})

// ---------------------------------------------------------------- rows

describe("each row", () => {
  test("shows the state the router gives it, and nothing about what the model can do", async () => {
    const { dlg, onEditRoute, user } = await openWith({
      [LIST]: listOf([
        m("org/a", { display_name: "Org A", efforts: ["low", "high"], image_generation: true }),
        m("org/b", { state: "added", route: "org/b" }),
        m("org/c", { state: "elsewhere", route: "nick" }),
        m("org/mine", { state: "added", route: "org/mine", listed: false }),
      ]),
    })
    await grid(dlg)
    expect(btn(dlg, "Add Org A")).toHaveTextContent("Add")
    expect(btn(dlg, "Remove org/b")).toHaveTextContent("Remove")
    expect(btn(dlg, "Edit route nick")).toHaveTextContent("Edit route")
    expect([...dlg.querySelectorAll(".am-meta")].map((x) => x.textContent)).toEqual(["Not listed"])
    expect(dlg.textContent).not.toMatch(/Reasoning|Images|Vision|Tools/)
    expect(count(dlg)).toBe("4 models")
    expect(when(dlg)).toBe("Listed just now")
    await user.click(btn(dlg, "Edit route nick"))
    expect(onEditRoute).toHaveBeenCalledWith("nick")
    expect(calls.filter((c) => c.method === "POST")).toEqual([])
  })

  test("Add and Remove apply at once, in place; after a second it says Saving", async () => {
    const add = gate<unknown>()
    const { dlg, user } = await openWith({
      [LIST]: listOf([m("org/a"), m("org/b"), m("org/c")]),
      [ADD]: () => add.wait,
      [REMOVE]: { model: m("org/b") },
    })
    await grid(dlg)
    const button = btn(dlg, "Add org/b")
    await user.click(button)
    // The same button, already flipped, before the router answers.
    expect(btn(dlg, "Remove org/b")).toBe(button)
    expect(button).toHaveFocus()
    expect(button).toHaveAttribute("aria-busy", "true")
    // Pressing again while it is being saved sends nothing.
    await user.click(button)
    expect(sent(ADD).map((c) => c.body)).toEqual([{ model: "org/b" }])
    expect(sent(REMOVE)).toHaveLength(0)
    expect(within(dlg).queryByText("Saving")).toBeNull()
    expect(await within(dlg).findByText("Saving", undefined, { timeout: 5000 })).toBeInTheDocument()
    await act(async () => add.open({ model: m("org/b", { state: "added", route: "org/b" }) }))
    await waitFor(() => expect(button).not.toHaveAttribute("aria-busy"))
    expect(within(dlg).queryByText("Saving")).toBeNull()
    expect(rowNames(dlg)).toEqual(["org/a", "org/b", "org/c"])
    expect(lastSource()).toBe("api_provider:or")
    await user.click(button)
    await waitFor(() => expect(sent(REMOVE).map((c) => c.body)).toEqual([{ model: "org/b" }]))
    await waitFor(() => expect(btn(dlg, "Add org/b")).not.toHaveAttribute("aria-busy"))
  })

  test("a 409 with a state puts the row in it and says why", async () => {
    const { dlg, onEditRoute, user } = await openWith({
      [LIST]: listOf([m("org/a"), m("org/b"), m("org/c", { state: "added", route: "org/c" })]),
      [ADD]: (c: Call) =>
        (c.body as { model: string }).model === "org/a" ? conflict("route `nick` already has `org/a`", { state: "elsewhere", route: "nick" }) : conflict("`org/b` is already added", { state: "added", route: "org/b" }),
      [REMOVE]: conflict("`org/c` is not added", { state: "available" }),
    })
    await grid(dlg)
    await user.click(btn(dlg, "Add org/a"))
    expect(await within(dlg).findByText("Route nick already has org/a", { selector: ".am-reason" })).toBeInTheDocument()
    await user.click(btn(dlg, "Edit route nick"))
    expect(onEditRoute).toHaveBeenCalledWith("nick")
    await user.click(btn(dlg, "Add org/b"))
    expect(await within(dlg).findByText("org/b is already added", { selector: ".am-reason" })).toBeInTheDocument()
    expect(btn(dlg, "Remove org/b")).toBeInTheDocument()
    await user.click(btn(dlg, "Remove org/c"))
    expect(await within(dlg).findByText("org/c is not added", { selector: ".am-reason" })).toBeInTheDocument()
    expect(btn(dlg, "Add org/c")).toBeInTheDocument()
  })

  test("a 409 without one, or any other error, puts the row back and says why; the next press clears it", async () => {
    let next: unknown = conflict("10000 models are removed already, the most there can be")
    const { dlg, user } = await openWith({
      [LIST]: listOf([m("org/a", { state: "added", route: "org/a" }), m("org/b")]),
      [REMOVE]: () => next,
      [ADD]: reply(500, { error: { type: "internal", message: "could not write the config" } }),
    })
    await grid(dlg)
    await user.click(btn(dlg, "Remove org/a"))
    expect(await within(dlg).findByText("10000 models are removed already, the most there can be", { selector: ".am-reason" })).toBeInTheDocument()
    expect(btn(dlg, "Remove org/a")).toBeInTheDocument()
    await user.click(btn(dlg, "Add org/b"))
    expect(await within(dlg).findByText("Could not write the config", { selector: ".am-reason" })).toBeInTheDocument()
    expect(btn(dlg, "Add org/b")).toBeInTheDocument()
    next = { model: m("org/a") }
    await user.click(btn(dlg, "Remove org/a"))
    await waitFor(() => expect(btn(dlg, "Add org/a")).not.toHaveAttribute("aria-busy"))
    expect(within(dlg).queryByText(/most there can be/, { selector: ".am-reason" })).toBeNull()
  })

  test("adding again after a remove sends back what the model had, once", async () => {
    const had: ModelDetails = { display_name: "Mine", context_window: 9000, input_modalities: ["text", "pdf"], image_generation: false }
    const on = m("org/mine", { display_name: "Mine", state: "added", route: "org/mine", listed: false })
    const { dlg, user } = await openWith({
      [LIST]: listOf([on, m("org/plain", { state: "added", route: "org/plain" })]),
      [REMOVE]: (c: Call) => ((c.body as { model: string }).model === "org/mine" ? { model: m("org/mine", { listed: false }), details: had } : { model: m("org/plain") }),
      [ADD]: (c: Call) => ({ model: { ...on, id: (c.body as { model: string }).model } }),
    })
    await grid(dlg)
    // Found by the name it was given, which goes with its route: the row stays, and so does the way back.
    await user.type(search(dlg), "mine")
    await user.click(btn(dlg, "Remove Mine"))
    await waitFor(() => expect(btn(dlg, "Add Mine")).not.toHaveAttribute("aria-busy"))
    await user.click(btn(dlg, "Add Mine"))
    await waitFor(() => expect(sent(ADD).map((c) => c.body)).toEqual([{ model: "org/mine", details: had }]))
    await user.clear(search(dlg))
    await user.click(btn(dlg, "Remove org/plain"))
    await waitFor(() => expect(btn(dlg, "Add org/plain")).not.toHaveAttribute("aria-busy"))
    await user.click(btn(dlg, "Add org/plain"))
    await waitFor(() => expect(sent(ADD)).toHaveLength(2))
    expect(sent(ADD)[1]!.body).toEqual({ model: "org/plain" })
  })

  test("a remove that answers without details forgets the ones kept from an earlier remove", async () => {
    const added = m("org/a", { state: "added", route: "org/a" })
    let removes = 0
    let adds = 0
    const { dlg, user } = await openWith({
      [LIST]: listOf([added]),
      [REMOVE]: () => (removes++ === 0 ? { model: m("org/a"), details: { display_name: "Old", image_generation: false } } : { model: m("org/a") }),
      // Another tab added it back meanwhile, plainly.
      [ADD]: () => (adds++ === 0 ? conflict("`org/a` is already added", { state: "added", route: "org/a" }) : { model: added }),
    })
    await grid(dlg)
    await user.click(btn(dlg, "Remove org/a"))
    await waitFor(() => expect(btn(dlg, "Add org/a")).not.toHaveAttribute("aria-busy"))
    await user.click(btn(dlg, "Add org/a"))
    await waitFor(() => expect(btn(dlg, "Remove org/a")).not.toHaveAttribute("aria-busy"))
    await user.click(btn(dlg, "Remove org/a"))
    await waitFor(() => expect(btn(dlg, "Add org/a")).not.toHaveAttribute("aria-busy"))
    await user.click(btn(dlg, "Add org/a"))
    await waitFor(() => expect(sent(ADD)).toHaveLength(2))
    expect(sent(ADD)[1]!.body).toEqual({ model: "org/a" })
  })

  test("a removed model its API doesn't list keeps its row and its details until the window closes", async () => {
    const had: ModelDetails = { display_name: "Mine", context_window: 9000, image_generation: false }
    const mine = m("org/mine", { display_name: "Mine", state: "added", route: "org/mine", listed: false })
    let added = true
    // As the router has it: a model that isn't listed is on the list only while it is routed.
    const over = {
      [LIST]: () => listOf([m("org/a"), ...(added ? [mine] : []), m("org/z")]),
      "GET /api/model-sources/api_provider/two/models": listOf([m("org/b")]),
      [REMOVE]: () => ((added = false), { model: m("org/mine", { listed: false }), details: had }),
      [ADD]: () => ((added = true), { model: mine }),
      "POST /api/providers/or/discovery": { ...OR.api, discovery: { enabled: true } },
      "POST /api/models/refresh": { enabled: true, refreshed_sources: [], discovered_models: 0, pruned: 0, last_refresh_at: null, errors: [] },
    }
    const props = { sources: [OR, TWO], initial: OR.key }
    const { dlg, user, view } = await openWith(over, props)
    await grid(dlg)
    const whole = ["org/a", "Mine", "org/z"]
    const pickProvider = async (name: RegExp) => {
      await user.click(btn(dlg, /^Provider/))
      await user.click(within(await screen.findByRole("menu")).getByRole("menuitemradio", { name }))
    }
    await user.click(btn(dlg, "Remove Mine"))
    await waitFor(() => expect(btn(dlg, "Add Mine")).not.toHaveAttribute("aria-busy"))

    await user.click(btn(dlg, "Refresh models"))
    await waitFor(() => expect(sent(LIST)).toHaveLength(2))
    await waitFor(() => expect(when(dlg)).toBe("Listed just now"))
    expect(rowNames(dlg)).toEqual(whole)

    await user.click(within(dlg).getByRole("switch"))
    await waitFor(() => expect(sent(LIST)).toHaveLength(3))
    await waitFor(() => expect(when(dlg)).toBe("Listed just now"))
    expect(rowNames(dlg)).toEqual(whole)

    await pickProvider(/Second/)
    await within(dlg).findByRole("button", { name: "Add org/b" })
    expect(rowNames(dlg)).toEqual(["org/b"])
    await pickProvider(/OpenRouter/)
    await user.click(await within(dlg).findByRole("button", { name: "Add Mine" }))
    await waitFor(() => expect(sent(ADD).map((c) => c.body)).toEqual([{ model: "org/mine", details: had }]))
    await user.click(btn(dlg, "Refresh models"))
    await waitFor(() => expect(sent(LIST)).toHaveLength(5))
    await waitFor(() => expect(when(dlg)).toBe("Listed just now"))
    expect(rowNames(dlg)).toEqual(whole)

    await user.click(btn(dlg, "Remove Mine"))
    await waitFor(() => expect(btn(dlg, "Add Mine")).not.toHaveAttribute("aria-busy"))
    view.unmount()
    const next = await openWith(over, props)
    await grid(next.dlg)
    expect(rowNames(next.dlg)).toEqual(["org/a", "org/z"])
  })

  test("a removed model its API stops listing keeps its row too, as not listed; one it still lists is as the list says", async () => {
    let reads = 0
    const { dlg, user } = await openWith({
      [LIST]: () => listOf(reads++ === 0 ? [m("org/a", { state: "added", route: "org/a" }), m("org/b", { state: "added", route: "org/b" })] : [m("org/b", { state: "elsewhere", route: "nick" })]),
      // Neither had details to give back.
      [REMOVE]: (c: Call) => ({ model: m((c.body as { model: string }).model) }),
    })
    await grid(dlg)
    for (const id of ["org/a", "org/b"]) {
      await user.click(btn(dlg, `Remove ${id}`))
      await waitFor(() => expect(btn(dlg, `Add ${id}`)).not.toHaveAttribute("aria-busy"))
    }
    expect(dlg.querySelector(".am-meta")).toBeNull()
    await user.click(btn(dlg, "Refresh models"))
    expect(await within(dlg).findByRole("button", { name: "Edit route nick" })).toBeInTheDocument()
    expect(rowNames(dlg)).toEqual(["org/a", "org/b"])
    expect(btn(dlg, "Add org/a")).toBeInTheDocument()
    expect([...dlg.querySelectorAll(".am-meta")].map((x) => x.textContent)).toEqual(["Not listed"])
  })

  describe("a removed model's row, when another provider takes the model", () => {
    const id = "org/mine"
    const had: ModelDetails = { display_name: "Mine", context_window: 9000, image_generation: false }
    const added = m(id, { state: "added", route: id, listed: false })

    test("says whose it is, and offers it again once that one lets go", async () => {
      // As the router has it: a model neither API lists is only on the list of the one that has it.
      let owner: "or" | "two" | null = "or"
      const two = "/api/model-sources/api_provider/two"
      const { dlg, user } = await openWith(
        {
          [LIST]: () => listOf([m("org/a"), ...(owner === "or" ? [{ ...added, display_name: "Mine" }] : [])]),
          [`GET ${two}/models`]: () => listOf([m("org/b"), ...(owner === "two" ? [added] : [])]),
          [DIR]: { status: "off", exact: false, models: [] },
          [REMOVE]: () => ((owner = null), { model: m(id, { listed: false }), details: had }),
          [ADD]: () => ((owner = "or"), { model: added }),
          [`POST ${two}/add`]: () => ((owner = "two"), { model: added }),
          [`POST ${two}/remove`]: () => ((owner = null), { model: m(id, { listed: false }) }),
        },
        { sources: [OR, TWO], initial: OR.key }
      )
      await grid(dlg)
      await user.click(btn(dlg, "Remove Mine"))
      await waitFor(() => expect(btn(dlg, "Add Mine")).not.toHaveAttribute("aria-busy"))

      await pickProvider(user, dlg, /Second/)
      await within(dlg).findByRole("button", { name: "Add org/b" })
      await user.click(btn(dlg, "Custom model"))
      await user.type(within(dlg).getByLabelText("Model ID"), id)
      await user.click(btn(dlg, "Add"))
      await within(dlg).findByRole("button", { name: `Remove ${id}` })

      await pickProvider(user, dlg, /OpenRouter/)
      expect(await within(dlg).findByRole("button", { name: `Edit route ${id}` })).toBeInTheDocument()
      expect(rowNames(dlg)).toEqual(["org/a", "Mine"])
      expect(within(dlg).queryByRole("button", { name: "Add Mine" })).toBeNull()

      await pickProvider(user, dlg, /Second/)
      await user.click(await within(dlg).findByRole("button", { name: `Remove ${id}` }))
      await waitFor(() => expect(btn(dlg, `Add ${id}`)).not.toHaveAttribute("aria-busy"))
      await pickProvider(user, dlg, /OpenRouter/)
      await user.click(await within(dlg).findByRole("button", { name: "Add Mine" }))
      await waitFor(() => expect(sent(ADD).map((c) => c.body)).toEqual([{ model: id, details: had }]))
    })

    test("a subscription's answer counts too, even once the window is back on the API", async () => {
      const late = gate<unknown>()
      let there = true
      const sub = "/api/model-sources/subscription/codex"
      const { dlg, user } = await openWith(
        {
          [LIST]: () => listOf([m("org/a"), ...(there ? [added] : [])]),
          [REMOVE]: () => ((there = false), { model: m(id, { listed: false }) }),
          [`GET ${sub}/models`]: listOf([m(id)]),
          [`POST ${sub}/add`]: () => late.wait,
        },
        { sources: [GPT, OR], initial: OR.key }
      )
      await grid(dlg)
      await user.click(btn(dlg, `Remove ${id}`))
      await waitFor(() => expect(btn(dlg, `Add ${id}`)).not.toHaveAttribute("aria-busy"))
      await pickProvider(user, dlg, /ChatGPT/)
      await user.click(await within(dlg).findByRole("button", { name: `Add ${id}` }))
      await pickProvider(user, dlg, /OpenRouter/)
      await within(dlg).findByRole("button", { name: "Add org/a" })
      expect(btn(dlg, `Add ${id}`)).toBeInTheDocument()
      await act(async () => late.open({ model: m(id, { state: "added", route: id }) }))
      expect(await within(dlg).findByRole("button", { name: `Edit route ${id}` })).toBeInTheDocument()
    })

    test("a custom model refused elsewhere, because a route has it, says so in the kept row", async () => {
      let there = true
      const two = "/api/model-sources/api_provider/two"
      const { dlg, user } = await openWith(
        {
          [LIST]: () => listOf([m("org/a"), ...(there ? [added] : [])]),
          [REMOVE]: () => ((there = false), { model: m(id, { listed: false }) }),
          [`GET ${two}/models`]: listOf([m("org/b")]),
          [`POST ${two}/add`]: conflict("route `nick` already has it", { state: "elsewhere", route: "nick" }),
          [DIR]: { status: "off", exact: false, models: [] },
        },
        { sources: [OR, TWO], initial: OR.key }
      )
      await grid(dlg)
      await user.click(btn(dlg, `Remove ${id}`))
      await waitFor(() => expect(btn(dlg, `Add ${id}`)).not.toHaveAttribute("aria-busy"))
      await pickProvider(user, dlg, /Second/)
      await within(dlg).findByRole("button", { name: "Add org/b" })
      await user.click(btn(dlg, "Custom model"))
      await user.type(within(dlg).getByLabelText("Model ID"), id)
      await user.click(btn(dlg, "Add"))
      await within(dlg).findByRole("alert")
      await user.click(btn(dlg, "Back"))
      // No row here for a model this API neither lists nor has.
      expect(rowNames(dlg)).toEqual(["org/b"])
      await pickProvider(user, dlg, /OpenRouter/)
      expect(await within(dlg).findByRole("button", { name: "Edit route nick" })).toBeInTheDocument()
    })
  })

  describe("an answer that comes once the window shows another provider", () => {
    const id = "org/x"
    const TWO_AT = "/api/model-sources/api_provider/two"
    const added = m(id, { state: "added", route: id })
    /** How the other provider's add ends: done, or refused because the model was added elsewhere meanwhile. */
    const ENDS = [
      ["done", { model: added }],
      ["refused", conflict("`org/x` is already added", { state: "added", route: id })],
    ] as const

    test.each(ENDS)("a kept row both providers list is as its own list says (add %s)", async (_, answer) => {
      const late = gate<unknown>()
      // Both add what they list on their own: a model is added at both, or taken off at both.
      let on = true
      const both = () => listOf([m("org/a"), on ? added : m(id)])
      const { dlg, user } = await openWith(
        { [LIST]: both, [`GET ${TWO_AT}/models`]: both, [REMOVE]: () => ((on = false), { model: m(id) }), [`POST ${TWO_AT}/add`]: () => late.wait },
        { sources: [OR, TWO], initial: OR.key }
      )
      await grid(dlg)
      await user.click(btn(dlg, `Remove ${id}`))
      await waitFor(() => expect(btn(dlg, `Add ${id}`)).not.toHaveAttribute("aria-busy"))
      await pickProvider(user, dlg, /Second/)
      await user.click(await within(dlg).findByRole("button", { name: `Add ${id}` }))
      await pickProvider(user, dlg, /OpenRouter/)
      expect(await within(dlg).findByRole("button", { name: `Add ${id}` })).toBeInTheDocument()
      on = true
      await act(async () => late.open(answer))
      expect(await within(dlg).findByRole("button", { name: `Remove ${id}` })).toBeInTheDocument()
      expect(within(dlg).queryByRole("button", { name: /^Edit route/ })).toBeNull()
      expect(rowNames(dlg)).toEqual(["org/a", id])
      expect(sent(LIST)).toHaveLength(3)
    })

    test.each(ENDS)("a models.dev row is as the router has it for the provider on screen (add %s)", async (_, answer) => {
      const late = gate<unknown>()
      let on = false
      const { dlg, user } = await openWith(
        {
          [LIST]: listOf([], { list: { status: "none" }, total: undefined }),
          [`GET ${TWO_AT}/models`]: () => listOf([on ? added : m(id)]),
          [`POST ${TWO_AT}/add`]: () => late.wait,
          // Only the other provider has it.
          [DIR]: () => ({ status: "ok", exact: true, models: [{ id, image_generation: false, ...(on ? { state: "elsewhere", route: id } : { state: "available" }) }] }),
        },
        { sources: [OR, TWO], initial: TWO.key }
      )
      await grid(dlg)
      await user.click(btn(dlg, `Add ${id}`))
      await pickProvider(user, dlg, /OpenRouter/)
      await waitFor(() => expect(search(dlg)).toHaveAccessibleName("Search models.dev"))
      await user.type(search(dlg), "org")
      expect(await within(dlg).findByRole("button", { name: `Add ${id}` })).toBeInTheDocument()
      const before = sent(DIR).length
      on = true
      await act(async () => late.open(answer))
      expect(await within(dlg).findByRole("button", { name: `Edit route ${id}` })).toBeInTheDocument()
      expect(within(dlg).queryByRole("button", { name: `Remove ${id}` })).toBeNull()
      expect(sent(DIR)).toHaveLength(before + 1)
      expect(search(dlg)).toHaveValue("org")
    })

    test("the list on screen is read again quietly: the search, focus and rows stay, and so does a name given by hand", async () => {
      const late = gate<unknown>()
      const again = gate<void>()
      let on = true
      let reads = 0
      const { dlg, user } = await openWith(
        {
          [LIST]: async () => {
            if (reads++ === 2) await again.wait
            return listOf([m("org/a"), on ? { ...added, display_name: "Mine" } : m(id), m("org/z")])
          },
          [REMOVE]: () => ((on = false), { model: m(id) }),
          [ADD]: (c: Call) => ({ model: m((c.body as { model: string }).model, { state: "added" }) }),
          [`GET ${TWO_AT}/models`]: listOf([m("two/b")]),
          [`POST ${TWO_AT}/add`]: () => late.wait,
        },
        { sources: [TWO, OR], initial: TWO.key }
      )
      await grid(dlg)
      await user.click(btn(dlg, "Add two/b"))
      await pickProvider(user, dlg, /OpenRouter/)
      await user.click(await within(dlg).findByRole("button", { name: "Remove Mine" }))
      await waitFor(() => expect(btn(dlg, "Add Mine")).not.toHaveAttribute("aria-busy"))
      // A change at the provider on screen reads nothing again.
      expect(sent(LIST)).toHaveLength(1)
      reads = 2
      await user.type(search(dlg), "mine")
      const button = btn(dlg, "Add Mine")
      act(() => button.focus())
      await act(async () => late.open({ model: m("two/b", { state: "added", route: "two/b" }) }))
      await waitFor(() => expect(sent(LIST)).toHaveLength(2))
      expect(when(dlg)).toBe("Listed just now")
      expect(btn(dlg, "Add Mine")).toBe(button)
      await act(async () => again.open())
      expect(btn(dlg, "Add Mine")).toBe(button)
      expect(button).toHaveFocus()
      expect(search(dlg)).toHaveValue("mine")
      expect(count(dlg)).toBe("1 of 3")
    })

    test("a model just added from models.dev keeps its place and the focus through that read", async () => {
      const late = gate<unknown>()
      let on = false
      const { dlg, user } = await openWith(
        {
          [LIST]: () => listOf([m("org/a"), ...(on ? [{ ...added, listed: false }] : [])]),
          [ADD]: () => ((on = true), { model: { ...added, listed: false } }),
          [`GET ${TWO_AT}/models`]: listOf([m("two/b")]),
          [`POST ${TWO_AT}/add`]: () => late.wait,
          [DIR]: () => ({ status: "ok", exact: true, models: [{ id, image_generation: false, ...(on ? { state: "added", route: id } : { state: "available" }) }] }),
        },
        { sources: [TWO, OR], initial: TWO.key }
      )
      await grid(dlg)
      await user.click(btn(dlg, "Add two/b"))
      await pickProvider(user, dlg, /OpenRouter/)
      await within(dlg).findByRole("button", { name: "Add org/a" })
      await user.type(search(dlg), id)
      const button = await within(dlg).findByRole("button", { name: `Add ${id}` })
      await user.click(button)
      await waitFor(() => expect(button).not.toHaveAttribute("aria-busy"))
      const asked = sent(DIR).length
      await act(async () => late.open({ model: m("two/b", { state: "added", route: "two/b" }) }))
      await waitFor(() => expect(sent(DIR)).toHaveLength(asked + 1))
      expect(sent(LIST)).toHaveLength(2)
      expect(btn(dlg, `Remove ${id}`)).toBe(button)
      expect(button).toHaveFocus()
      // At the next search it joins the list.
      await user.clear(search(dlg))
      expect(rowNames(dlg)).toEqual(["org/a", id])
    })

    test("leaving during that read doesn't leave a list loading, and a closed window reads nothing", async () => {
      const lates = [gate<unknown>(), gate<unknown>()]
      let adds = 0
      let reads = 0
      const { dlg, user, view } = await openWith(
        {
          [LIST]: () => (reads++ === 1 ? new Promise(() => {}) : listOf([m("org/a")])),
          [`GET ${TWO_AT}/models`]: listOf([m("two/b"), m("two/c")]),
          [`POST ${TWO_AT}/add`]: () => lates[adds++]!.wait,
        },
        { sources: [TWO, OR], initial: TWO.key }
      )
      await grid(dlg)
      await user.click(btn(dlg, "Add two/b"))
      await user.click(btn(dlg, "Add two/c"))
      await pickProvider(user, dlg, /OpenRouter/)
      await within(dlg).findByRole("button", { name: "Add org/a" })
      await act(async () => lates[0]!.open({ model: m("two/b", { state: "added", route: "two/b" }) }))
      await waitFor(() => expect(sent(LIST)).toHaveLength(2))
      await pickProvider(user, dlg, /Second/)
      await within(dlg).findByRole("button", { name: "Add two/b" })
      await pickProvider(user, dlg, /OpenRouter/)
      await within(dlg).findByRole("button", { name: "Add org/a" })
      expect(when(dlg)).toBe("Listed just now")
      expect(sent(LIST)).toHaveLength(3)
      view.unmount()
      await act(async () => lates[1]!.open({ model: m("two/c", { state: "added", route: "two/c" }) }))
      expect(sent(LIST)).toHaveLength(3)
    })

    test("a refresh it cuts off is asked for again", async () => {
      const late = gate<unknown>()
      let refreshes = 0
      const { dlg, user } = await openWith(
        {
          [LIST]: (c: Call) => (!c.url.endsWith("?refresh=1") ? listOf([m("org/a")]) : refreshes++ === 0 ? new Promise(() => {}) : listOf([m("org/a"), m("org/new")])),
          [`GET ${TWO_AT}/models`]: listOf([m("two/b")]),
          [`POST ${TWO_AT}/add`]: () => late.wait,
        },
        { sources: [TWO, OR], initial: TWO.key }
      )
      await grid(dlg)
      await user.click(btn(dlg, "Add two/b"))
      await pickProvider(user, dlg, /OpenRouter/)
      await within(dlg).findByRole("button", { name: "Add org/a" })
      await user.click(btn(dlg, "Refresh models"))
      await waitFor(() => expect(refreshes).toBe(1))
      await act(async () => late.open({ model: m("two/b", { state: "added", route: "two/b" }) }))
      expect(await within(dlg).findByRole("button", { name: "Add org/new" })).toBeInTheDocument()
      expect(when(dlg)).toBe("Listed just now")
    })

    test("a models.dev answer stays when asking again fails; a first ask that fails says unreachable", async () => {
      const late = gate<unknown>()
      let down = true
      const { dlg, user } = await openWith(
        {
          [LIST]: listOf([], { list: { status: "none" }, total: undefined }),
          [`GET ${TWO_AT}/models`]: listOf([m("two/b")]),
          [`POST ${TWO_AT}/add`]: () => late.wait,
          [DIR]: () => (down ? reply(502, { error: { type: "internal", message: "no answer" } }) : { status: "ok", exact: true, models: [{ id, image_generation: false, state: "available" }] }),
        },
        { sources: [TWO, OR], initial: TWO.key }
      )
      await grid(dlg)
      await user.click(btn(dlg, "Add two/b"))
      await pickProvider(user, dlg, /OpenRouter/)
      await waitFor(() => expect(search(dlg)).toHaveAccessibleName("Search models.dev"))
      await user.type(search(dlg), "org")
      expect(await within(dlg).findByText("models.dev unreachable")).toBeInTheDocument()
      down = false
      await user.type(search(dlg), "/")
      const button = await within(dlg).findByRole("button", { name: `Add ${id}` })
      down = true
      const asked = sent(DIR).length
      await act(async () => late.open({ model: m("two/b", { state: "added", route: "two/b" }) }))
      await waitFor(() => expect(sent(DIR)).toHaveLength(asked + 1))
      await settled()
      expect(btn(dlg, `Add ${id}`)).toBe(button)
      expect(within(dlg).queryByText("models.dev unreachable")).toBeNull()
    })

    test("a name cleared in the edit form doesn't come back when the read after it is cut off", async () => {
      const late = gate<unknown>()
      const tiers = [{ name: null, strategy: "strict_priority", target: { kind: "api_provider_pool", providers: ["or"] } }]
      const route = { model: id, aliases: [], display_name: "Mine", image_generation: false, tiers, source: { kind: "explicit" } }
      let reads = 0
      const { dlg, user } = await openWith(
        {
          [LIST]: () => (reads++ === 0 ? listOf([{ ...added, display_name: "Mine" }]) : reads === 2 ? new Promise(() => {}) : listOf([added])),
          [`GET /api/models/${encodeURIComponent(id)}`]: route,
          [`PUT /api/models/${encodeURIComponent(id)}`]: route,
          [`GET ${TWO_AT}/models`]: listOf([m("two/b")]),
          [`POST ${TWO_AT}/add`]: () => late.wait,
        },
        { sources: [TWO, OR], initial: TWO.key }
      )
      await grid(dlg)
      await user.click(btn(dlg, "Add two/b"))
      await pickProvider(user, dlg, /OpenRouter/)
      await user.click(await within(dlg).findByRole("button", { name: /^Mine/ }))
      await user.click(btn(dlg, "Edit Mine"))
      await waitFor(() => expect(within(dlg).getByLabelText("Name")).not.toHaveAttribute("readonly"))
      await user.clear(within(dlg).getByLabelText("Name"))
      await user.click(btn(dlg, "Save"))
      await waitFor(() => expect(sent(LIST)).toHaveLength(2))
      await act(async () => late.open({ model: m("two/b", { state: "added", route: "two/b" }) }))
      await waitFor(() => expect(when(dlg)).toBe("Listed just now"))
      expect(sent(LIST)).toHaveLength(3)
      expect(rowNames(dlg)).toEqual([id])
    })

    describe("during a subscription's refresh", () => {
      const PLAN = "GET /api/model-sources/subscription/codex/models"
      const FETCH = "POST /api/models/refresh"
      const worked = { enabled: true, refreshed_sources: [{ source_kind: "subscription", source_id: "cx-1", models: 1 }], discovered_models: 1, pruned: 0, last_refresh_at: null, errors: [] }
      const done = { model: m("two/b", { state: "added", route: "two/b" }) }
      /** The window on the subscription, with an add at another provider still unanswered. */
      const openOnPlan = async (plan: () => unknown, api: unknown = listOf([m("org/a")])) => {
        const late = gate<unknown>()
        const posts = [gate<unknown>(), gate<unknown>()]
        let asked = 0
        const opened = await openWith(
          { [PLAN]: plan, [FETCH]: () => posts[asked++]!.wait, [LIST]: api, [`GET ${TWO_AT}/models`]: listOf([m("two/b")]), [`POST ${TWO_AT}/add`]: () => late.wait },
          { sources: [TWO, GPT, OR], initial: TWO.key }
        )
        await grid(opened.dlg)
        await opened.user.click(btn(opened.dlg, "Add two/b"))
        await pickProvider(opened.user, opened.dlg, /ChatGPT/)
        await within(opened.dlg).findByRole("button", { name: "Add gpt-a" })
        return { ...opened, late, posts }
      }

      test.each([
        ["works", listOf([m("gpt-a")])],
        ["fails", reply(502, { error: { type: "internal", message: "no answer" } })],
      ])("the window says it is listing until the refresh is done, when the quiet read %s", async (_, quiet) => {
        const answers = [listOf([m("gpt-a")]), quiet, listOf([m("gpt-a"), m("gpt-b")])]
        const { dlg, user, late, posts } = await openOnPlan(() => answers.shift())
        await user.click(btn(dlg, "Refresh models"))
        await waitFor(() => expect(sent(FETCH)).toHaveLength(1))
        await act(async () => late.open(done))
        await waitFor(() => expect(sent(PLAN)).toHaveLength(2))
        await settled()
        expect(when(dlg)).toBe("Listing models")
        expect(problem(dlg)).toBe("")
        expect(btn(dlg, "Add gpt-a")).toBeInTheDocument()
        await act(async () => posts[0]!.open(worked))
        expect(await within(dlg).findByRole("button", { name: "Add gpt-b" })).toBeInTheDocument()
        expect(when(dlg)).toBe("Listed just now")
        expect(sent(PLAN)).toHaveLength(3)
      })

      test("of two that overlap after leaving and coming back, the newest one's end is what ends it", async () => {
        const { dlg, user, late, posts } = await openOnPlan(() => listOf([m("gpt-a")]))
        await user.click(btn(dlg, "Refresh models"))
        await pickProvider(user, dlg, /OpenRouter/)
        await within(dlg).findByRole("button", { name: "Add org/a" })
        await pickProvider(user, dlg, /ChatGPT/)
        await within(dlg).findByRole("button", { name: "Add gpt-a" })
        await user.click(btn(dlg, "Refresh models"))
        await waitFor(() => expect(sent(FETCH)).toHaveLength(2))
        const reads = sent(PLAN).length
        await act(async () => late.open(done))
        await waitFor(() => expect(sent(PLAN)).toHaveLength(reads + 1))
        await act(async () => posts[0]!.open(worked))
        await settled()
        expect(when(dlg)).toBe("Listing models")
        await act(async () => posts[1]!.open(worked))
        await waitFor(() => expect(when(dlg)).toBe("Listed just now"))
        expect(sent(PLAN)).toHaveLength(reads + 2)
      })

      test("the older of two ending before a late answer doesn't end the newer one", async () => {
        const { dlg, user, late, posts } = await openOnPlan(() => listOf([m("gpt-a")]))
        await user.click(btn(dlg, "Refresh models"))
        await pickProvider(user, dlg, /OpenRouter/)
        await within(dlg).findByRole("button", { name: "Add org/a" })
        await pickProvider(user, dlg, /ChatGPT/)
        await within(dlg).findByRole("button", { name: "Add gpt-a" })
        await user.click(btn(dlg, "Refresh models"))
        await waitFor(() => expect(sent(FETCH)).toHaveLength(2))
        await act(async () => posts[0]!.open(worked))
        await settled()
        const reads = sent(PLAN).length
        await act(async () => late.open(done))
        await waitFor(() => expect(sent(PLAN)).toHaveLength(reads + 1))
        await settled()
        expect(when(dlg)).toBe("Listing models")
        await act(async () => posts[1]!.open(worked))
        await waitFor(() => expect(when(dlg)).toBe("Listed just now"))
      })

      test("an API's opening that a late answer cuts off ends, though the refresh left behind is still out", async () => {
        let opens = 0
        const { dlg, user, late } = await openOnPlan(
          () => listOf([m("gpt-a")]),
          () => (opens++ === 0 ? new Promise(() => {}) : listOf([m("org/a")]))
        )
        await user.click(btn(dlg, "Refresh models"))
        await waitFor(() => expect(sent(FETCH)).toHaveLength(1))
        await pickProvider(user, dlg, /OpenRouter/)
        await waitFor(() => expect(sent(LIST)).toHaveLength(1))
        expect(when(dlg)).toBe("Listing models")
        await act(async () => late.open(done))
        expect(await within(dlg).findByRole("button", { name: "Add org/a" })).toBeInTheDocument()
        await settled()
        expect(when(dlg)).toBe("Listed just now")
        expect(sent(LIST)).toHaveLength(2)
      })

      describe("that fails, the reason and Try again stay, said once", () => {
        const failed = reply(500, { error: { type: "internal", message: "no room" } })

        test("when a late answer has the list read again after it, until trying again works", async () => {
          const { dlg, user, late, posts } = await openOnPlan(() => listOf([m("gpt-a")]))
          await user.click(btn(dlg, "Refresh models"))
          await act(async () => posts[0]!.open(failed))
          await waitFor(() => expect(problem(dlg)).toBe("Couldn't list models · No room Try again"))
          const again = btn(dlg, "Try again")
          act(() => again.focus())
          const reads = sent(PLAN).length
          await act(async () => late.open(done))
          await waitFor(() => expect(problem(dlg)).toBe("Couldn't refresh · No room Try again"))
          expect(sent(PLAN)).toHaveLength(reads + 1)
          expect(when(dlg)).toBe("Listed just now")
          expect(btn(dlg, "Try again")).toBe(again)
          expect(again).toHaveFocus()
          await user.click(again)
          await waitFor(() => expect(sent(FETCH)).toHaveLength(2))
          await act(async () => posts[1]!.open(worked))
          await waitFor(() => expect(when(dlg)).toBe("Listed just now"))
          expect(problem(dlg)).toBe("")
        })

        test("when the late answer came first", async () => {
          const { dlg, user, late, posts } = await openOnPlan(() => listOf([m("gpt-a")]))
          await user.click(btn(dlg, "Refresh models"))
          await waitFor(() => expect(sent(FETCH)).toHaveLength(1))
          await act(async () => late.open(done))
          await act(async () => posts[0]!.open(failed))
          await waitFor(() => expect(problem(dlg)).toBe("Couldn't refresh · No room Try again"))
          expect(toastMock.error).not.toHaveBeenCalled()
        })
      })

      test("an opening that a late answer cuts off still ends, though an older refresh is out", async () => {
        let hang = false
        const { dlg, user, late, posts } = await openOnPlan(() => (hang ? ((hang = false), new Promise(() => {})) : listOf([m("gpt-a")])))
        await user.click(btn(dlg, "Refresh models"))
        await user.click(btn(dlg, "Refresh models"))
        await waitFor(() => expect(sent(FETCH)).toHaveLength(2))
        await act(async () => posts[1]!.open(worked))
        await waitFor(() => expect(when(dlg)).toBe("Listed just now"))
        await pickProvider(user, dlg, /OpenRouter/)
        await within(dlg).findByRole("button", { name: "Add org/a" })
        hang = true
        await pickProvider(user, dlg, /ChatGPT/)
        await waitFor(() => expect(when(dlg)).toBe("Listing models"))
        await act(async () => late.open(done))
        await waitFor(() => expect(when(dlg)).toBe("Listed just now"))
        await act(async () => posts[0]!.open(worked))
        await settled()
        expect(when(dlg)).toBe("Listed just now")
      })
    })
  })

  test("the same refusal twice is read out twice: the words go while it is asked again", async () => {
    const again = gate<unknown>()
    const no = conflict("no room")
    let asked = 0
    const { dlg, user } = await openWith({ [LIST]: listOf([m("org/a")]), [ADD]: () => (asked++ === 0 ? no : again.wait) })
    await grid(dlg)
    const said = () => dlg.querySelector("p.sr-only")!.textContent
    await user.click(btn(dlg, "Add org/a"))
    await waitFor(() => expect(said()).toBe("org/a: No room"))
    await user.click(btn(dlg, "Add org/a"))
    expect(said()).toBe("")
    await act(async () => again.open(no))
    await waitFor(() => expect(said()).toBe("org/a: No room"))
  })

  test("a 409 that names a state reloads the page behind when the window closes; one without doesn't", async () => {
    let info: object = {}
    const { dlg, user, view } = await openWith({ [LIST]: listOf([m("org/a")]), [ADD]: () => conflict("no", info), [PAGE]: {} })
    render(<PageBehind />)
    await grid(dlg)
    await user.click(btn(dlg, "Add org/a"))
    await within(dlg).findByText("No", { selector: ".am-reason" })
    view.unmount()
    expect(sent(PAGE)).toHaveLength(1)

    info = { state: "elsewhere", route: "nick" }
    const next = render(<AddModelsDialog open onOpenChange={() => {}} sources={[OR]} onEditRoute={() => {}} />)
    const again = await screen.findByRole("dialog")
    await grid(again)
    await user.click(btn(again, "Add org/a"))
    await within(again).findByRole("button", { name: "Edit route nick" })
    expect(sent(PAGE)).toHaveLength(1)
    next.unmount()
    await waitFor(() => expect(sent(PAGE)).toHaveLength(2))
  })

  test("a subscription's add never sends details, even after a remove that answered with some", async () => {
    const at = "/api/model-sources/subscription/codex"
    const { dlg, user } = await openWith(
      {
        [`GET ${at}/models`]: listOf([m("gpt-a", { state: "added", route: "gpt-a" })]),
        // A router that takes an explicit subscription route away says what went with it.
        [`POST ${at}/remove`]: { model: m("gpt-a"), details: { display_name: "Mine", image_generation: false } },
        [`POST ${at}/add`]: { model: m("gpt-a", { state: "added", route: "gpt-a" }) },
      },
      { sources: [GPT] }
    )
    await grid(dlg)
    await user.click(btn(dlg, "Remove gpt-a"))
    await waitFor(() => expect(btn(dlg, "Add gpt-a")).not.toHaveAttribute("aria-busy"))
    await user.click(btn(dlg, "Add gpt-a"))
    await waitFor(() => expect(sent(`POST ${at}/add`).map((c) => c.body)).toEqual([{ model: "gpt-a" }]))
  })

  test("the details open from the name, with Edit only on an added API model", async () => {
    const { dlg, user } = await openWith({
      [LIST]: listOf([
        m("org/a", { display_name: "Org A", state: "added", route: "org/a", context_window: 1_000_000, input_modalities: ["text", "image", "pdf"], efforts: ["low", "high"], default_effort: "low" }),
        m("org/pic", { image_generation: true }),
        m("org/c", { state: "elsewhere", route: "nick" }),
      ]),
    })
    await grid(dlg)
    const pairs = () => [...dlg.querySelectorAll(".am-details dl > div")].map((d) => [...d.children].map((x) => x.textContent))
    const name = btn(dlg, /^Org A/)
    expect(name).toHaveAttribute("aria-expanded", "false")
    await user.click(name)
    expect(name).toHaveAttribute("aria-expanded", "true")
    // The row shows the name and the id: neither is said twice.
    expect(pairs()).toEqual([["Context", "1M"], ["Accepts", "Vision, PDF"], ["Efforts", "low, high"], ["Default effort", "low"]])
    expect(btn(dlg, "Edit Org A")).toBeInTheDocument()
    // One at a time.
    await user.click(btn(dlg, "org/pic"))
    expect(pairs()).toEqual([["Creates", "Images"]])
    expect(within(dlg).queryByRole("button", { name: /^Edit org/ })).toBeNull()
    await user.click(btn(dlg, "org/c"))
    expect(pairs()).toEqual([["Route", "nick"]])
  })

  test("a name or id cut short in its row is whole in the details; a model nothing is known of says so", async () => {
    const wide = vi.spyOn(Element.prototype, "scrollWidth", "get").mockImplementation(function (this: Element) {
      return (this.textContent ?? "").length > 20 ? 500 : 0
    })
    try {
      const long = "vendor/a-model-id-that-is-far-too-long"
      const { dlg, user } = await openWith({ [LIST]: listOf([m("org/a", { display_name: "A" }), m(long, { display_name: "A model name that is far too long" }), m("org/mine", { state: "added", route: "org/mine" })]) })
      await grid(dlg)
      const pairs = () => [...dlg.querySelectorAll(".am-details dl > div")].map((d) => [...d.children].map((x) => x.textContent))
      await user.click(btn(dlg, /^A model name/))
      expect(pairs()).toEqual([["Name", "A model name that is far too long"], ["ID", long]])
      await user.click(btn(dlg, /^A ?org/))
      expect(pairs()).toEqual([])
      expect(within(dlg).getByText("No details")).toBeInTheDocument()
      // With something to press there, nothing needs saying.
      await user.click(btn(dlg, "org/mine"))
      expect(btn(dlg, "Edit org/mine")).toBeInTheDocument()
      expect(within(dlg).queryByText("No details")).toBeNull()
    } finally {
      wide.mockRestore()
    }
  })

  test("suggested models come first with Add all, only for ids the API has, and not while searching", async () => {
    const { dlg, user } = await openWith(
      { [LIST]: listOf([m("org/a"), m("org/b", { state: "added", route: "org/b" }), m("org/c")]), [ADD]: (c: Call) => ({ model: m((c.body as { model: string }).model, { state: "added" }) }) },
      { suggested: ["org/c", "org/b", "org/ghost", "org/a"] }
    )
    await grid(dlg)
    expect(rowNames(dlg)).toEqual(["org/c", "org/b", "org/a", "org/a", "org/b", "org/c"])
    expect([...dlg.querySelectorAll(".am-group > span")].map((x) => x.textContent)).toEqual(["Suggested", "All models"])
    expect(sent(ADD)).toHaveLength(0)
    await user.click(btn(dlg, "Add all"))
    await waitFor(() => expect(sent(ADD).map((c) => c.body)).toEqual([{ model: "org/c" }, { model: "org/a" }]))
    await user.type(search(dlg), "org/a")
    expect(rowNames(dlg)).toEqual(["org/a"])
  })

  test("by default the approved ones are suggested, for an API that lists them", async () => {
    const listed = [...SUGGESTED_MODELS, "org/a"].sort()
    const { dlg } = await openWith({ [LIST]: listOf(listed.map((id) => m(id))) })
    await grid(dlg)
    expect([...dlg.querySelectorAll(".am-group > span")].map((x) => x.textContent)).toEqual(["Suggested", "All models"])
    expect(rowNames(dlg)).toEqual([...SUGGESTED_MODELS, ...listed])
    expect(calls.filter((c) => c.method === "POST")).toEqual([])
  })

  test.each([
    ["an API that lists none of them", OR, LIST, ["org/a", "org/b"]],
    ["a subscription that lists them", GPT, "GET /api/model-sources/subscription/codex/models", [...SUGGESTED_MODELS].sort()],
  ])("nothing is suggested for %s", async (_, source, list, ids) => {
    const { dlg } = await openWith({ [list]: listOf(ids.map((id) => m(id))) }, { sources: [source] })
    await grid(dlg)
    expect(rowNames(dlg)).toEqual(ids)
    expect(dlg.querySelectorAll(".am-group")).toHaveLength(0)
    expect(within(dlg).queryByRole("button", { name: "Add all" })).toBeNull()
  })

  test.each([
    ["all five were added and the API's list now fails", { status: "failed", message: "credential was rejected" }, [...SUGGESTED_MODELS].sort()],
    ["one was added by hand to an API without a model list", { status: "none" }, [SUGGESTED_MODELS[0]!]],
  ] as const)("nothing is suggested when %s", async (_, list, ids) => {
    const { dlg } = await openWith({ [LIST]: listOf(ids.map((id) => m(id, { state: "added", route: id, listed: false })), { list, total: undefined, fetched_at: undefined }) })
    await grid(dlg)
    // Each one once.
    expect(rowNames(dlg)).toEqual(ids)
    expect(dlg.querySelectorAll(".am-group")).toHaveLength(0)
  })

  test("a model the API doesn't list isn't suggested once removed, and Add all leaves it out", async () => {
    const [gone, other] = [SUGGESTED_MODELS[0]!, SUGGESTED_MODELS[1]!]
    const { dlg, user } = await openWith({
      [LIST]: listOf([m(other), m("org/a"), m(gone, { state: "added", route: gone, listed: false })]),
      [REMOVE]: { model: m(gone, { listed: false }) },
      [ADD]: (c: Call) => ({ model: m((c.body as { model: string }).model, { state: "added" }) }),
    })
    await grid(dlg)
    await user.click(within(dlg).getAllByRole("button", { name: `Remove ${gone}` })[0]!)
    await waitFor(() => expect(within(dlg).getAllByRole("button", { name: `Add ${gone}` })[0]).not.toHaveAttribute("aria-busy"))
    await user.click(btn(dlg, "Add all"))
    await waitFor(() => expect(within(dlg).getAllByRole("button", { name: `Remove ${other}` })[0]).not.toHaveAttribute("aria-busy"))
    expect(sent(ADD).map((c) => c.body)).toEqual([{ model: other }])
    // The one it does list is still suggested; the removed one can be added back from its own row.
    expect([...dlg.querySelectorAll(".am-group > span")].map((x) => x.textContent)).toEqual(["Suggested", "All models"])
    expect(rowNames(dlg)).toEqual([other, other, "org/a", gone])
    expect(btn(dlg, `Add ${gone}`)).toBeInTheDocument()
  })
})

// ---------------------------------------------------------------- list states

describe("each list state", () => {
  test("loading: placeholder rows and Listing models", async () => {
    const { dlg } = await openWith({ [LIST]: () => new Promise(() => {}) })
    expect(when(dlg)).toBe("Listing models")
    expect(count(dlg)).toBe("")
    expect(dlg.querySelectorAll(".am-skel").length).toBeGreaterThan(3)
    expect(within(dlg).queryByRole("grid")).toBeNull()
    expect(within(dlg).queryByRole("button", { name: "Custom model" })).toBeNull()
  })

  test("failed: says why, tries again, and searches models.dev; what is routed still shows", async () => {
    let n = 0
    const { dlg, user } = await openWith({
      [LIST]: () => (n++ === 0 ? listOf([m("org/a", { state: "added", listed: false })], { list: { status: "failed", message: "credential was rejected" }, total: undefined }) : listOf([m("org/a", { state: "added" })])),
    })
    await grid(dlg)
    expect(problem(dlg)).toBe("Couldn't list models · Key rejected Try again")
    // Nor say how many there are.
    expect(count(dlg)).toBe("")
    expect(search(dlg)).toHaveAccessibleName("Search models.dev")
    expect(btn(dlg, "Remove org/a")).toBeInTheDocument()
    // An unread list can't say what isn't on it.
    expect(within(dlg).queryByText("Not listed")).toBeNull()
    await user.click(btn(dlg, "Try again"))
    await waitFor(() => expect(count(dlg)).toBe("1 model"))
    expect(problem(dlg)).toBe("")
    expect(when(dlg)).toBe("Listed just now")
    expect(calls.filter((c) => c.url.startsWith(BASE)).map((c) => c.url)).toEqual([`${BASE}/models`, `${BASE}/models?refresh=1`])
    expect(search(dlg)).toHaveFocus()
    expect(search(dlg)).toHaveAccessibleName("Search models")
  })

  test("none: No model list, and a search of models.dev", async () => {
    const { dlg } = await openWith({ [LIST]: listOf([], { list: { status: "none" }, total: undefined, fetched_at: undefined }) })
    await waitFor(() => expect(when(dlg)).toBe("No model list"))
    expect(problem(dlg)).toBe("")
    expect(search(dlg)).toHaveAttribute("placeholder", "Search models.dev")
    expect(btn(dlg, "Custom model")).toBeInTheDocument()
  })

  test("part of a long list: how many of how many", async () => {
    const { dlg, user } = await openWith({ [LIST]: listOf(Array.from({ length: 400 }, (_, i) => m(`org/m-${String(i).padStart(3, "0")}`)), { truncated: true, total: 1214 }) })
    await grid(dlg)
    expect(count(dlg)).toBe("400 of 1,214 models")
    // A search is of the ones held.
    await user.type(search(dlg), "m-39")
    expect(count(dlg)).toBe("10 of 400")
    await user.clear(search(dlg))
    expect(dlg.querySelectorAll(".am-item").length).toBeLessThan(60)
  })

  test("an API with nothing on its list, and a list that can't be reached", async () => {
    const empty = await openWith({ [LIST]: listOf([]) })
    expect(await within(empty.dlg).findByText("No models")).toBeInTheDocument()
    empty.view.unmount()
    const { dlg } = await openWith({ [LIST]: reply(500, { error: { type: "internal", message: "database is locked" } }) })
    await waitFor(() => expect(problem(dlg)).toBe("Couldn't list models · Database is locked Try again"))
  })

  test("an older router: models can't be changed here, and the rest of the window still works", async () => {
    const { dlg, user } = await openWith({ [LIST]: reply(404, { error: { type: "not_found", message: "unknown admin endpoint" } }) }, { sources: [OR, TWO], initial: OR.key })
    expect(await within(dlg).findByText("Models can't be changed here")).toBeInTheDocument()
    for (const role of ["searchbox", "switch", "grid"]) expect(within(dlg).queryByRole(role)).toBeNull()
    for (const name of ["Custom model", "Refresh models"]) expect(within(dlg).queryByRole("button", { name })).toBeNull()
    await user.click(btn(dlg, /^Provider: OpenRouter/))
    expect(await screen.findByRole("menuitemradio", { name: /Second/ })).toBeInTheDocument()
    await user.keyboard("{Escape}")
    expect(btn(dlg, "Done")).toBeInTheDocument()
  })

  test("a subscription refreshes its accounts, then reads the list again, never with ?refresh", async () => {
    const at = "/api/model-sources/subscription/codex/models"
    const { dlg, user } = await openWith(
      {
        [`GET ${at}`]: listOf([m("gpt-a", { state: "added" })]),
        "POST /api/models/refresh": { enabled: true, refreshed_sources: [], discovered_models: 0, pruned: 0, last_refresh_at: null, errors: [{ source_kind: "subscription", source_id: "cx-1", message: "timed out after 15s" }] },
      },
      { sources: [GPT] }
    )
    await grid(dlg)
    // Nothing of an API's: no custom model, no automatic adding, no Edit.
    expect(within(dlg).queryByRole("button", { name: "Custom model" })).toBeNull()
    expect(within(dlg).queryByRole("switch")).toBeNull()
    await user.click(btn(dlg, "gpt-a"))
    expect(within(dlg).queryByRole("button", { name: "Edit gpt-a" })).toBeNull()
    calls.length = 0
    await user.click(btn(dlg, "Refresh models"))
    await waitFor(() => expect(problem(dlg)).toBe("Couldn't refresh · Timed out"))
    expect(count(dlg)).toBe("1 model")
    expect(calls.map((c) => `${c.method} ${c.url}`)).toEqual(["POST /api/models/refresh", `GET ${at}`])
    expect(calls[0]!.body).toEqual({ source_kind: "subscription" })
  })

  test("a change answered while the list is read again is not undone by the older list", async () => {
    const list = gate<unknown>()
    let n = 0
    const { dlg, user } = await openWith({
      [LIST]: () => (n++ === 0 ? listOf([m("org/a"), m("org/b")]) : list.wait),
      [ADD]: { model: m("org/a", { state: "added", route: "org/a" }) },
    })
    await grid(dlg)
    await user.click(btn(dlg, "Refresh models"))
    await user.click(btn(dlg, "Add org/a"))
    await waitFor(() => expect(btn(dlg, "Remove org/a")).not.toHaveAttribute("aria-busy"))
    await act(async () => list.open(listOf([m("org/a"), m("org/b"), m("org/new")])))
    await waitFor(() => expect(btn(dlg, "Add org/new")).toBeInTheDocument())
    expect(btn(dlg, "Remove org/a")).toBeInTheDocument()
  })
})

// ---------------------------------------------------------------- search

describe("search", () => {
  const dir = (models: Array<Partial<DirectoryModel> & { id: string }>, over: object = {}) => ({ status: "ok", exact: true, models: models.map((x) => ({ image_generation: false, state: "available", ...x })), ...over })

  test("the API's own list first; models.dev only from two characters and only without a match", async () => {
    const { dlg, user } = await openWith({
      [LIST]: listOf([m("org/alpha", { display_name: "Alpha One" }), m("org/beta")]),
      [DIR]: dir([{ id: "acme/atlas", display_name: "Atlas", context_window: 5000, input_modalities: ["pdf"] }, { id: "acme/atlas-9", state: "elsewhere", route: "nine" }]),
      [ADD]: { model: m("acme/atlas", { display_name: "Atlas", state: "added", listed: false }) },
    })
    await grid(dlg)
    expect(count(dlg)).toBe("2 models")
    await user.type(search(dlg), "one alpha")
    expect(rowNames(dlg)).toEqual(["Alpha One"])
    expect(count(dlg)).toBe("1 of 2")
    await user.clear(search(dlg))
    await user.type(search(dlg), "z")
    expect(within(dlg).getByText("No matches")).toBeInTheDocument()
    await new Promise((r) => setTimeout(r, 350))
    expect(sent(DIR)).toHaveLength(0)

    await user.clear(search(dlg))
    await user.type(search(dlg), "atlas")
    expect(await within(dlg).findByText("Not listed by OpenRouter")).toBeInTheDocument()
    expect(sent(DIR).at(-1)!.url).toBe("/api/model-directory?provider=or&q=atlas")
    expect(btn(dlg, "Edit route nine")).toBeInTheDocument()
    // Known to be this API's own id: added at once, with what models.dev says of it. The row stays where it is.
    await user.click(btn(dlg, "Add Atlas"))
    await waitFor(() => expect(sent(ADD).map((c) => c.body)).toEqual([{ model: "acme/atlas", details: { display_name: "Atlas", context_window: 5000, input_modalities: ["text", "pdf"], image_generation: false } }]))
    expect(await within(dlg).findByRole("button", { name: "Remove Atlas" })).toBeInTheDocument()
    expect(within(dlg).getByText("Not listed by OpenRouter")).toBeInTheDocument()
    // The next search finds it in the list.
    await user.type(search(dlg), " acme")
    expect(rowNames(dlg)).toEqual(["Atlas"])
    expect(within(dlg).queryByText("Not listed by OpenRouter")).toBeNull()
    expect(within(dlg).getByText("Not listed")).toBeInTheDocument()
  })

  test("ids that aren't known to be this API's open the form, filled in", async () => {
    const { dlg, user } = await openWith({ [LIST]: listOf([m("org/a")]), [DIR]: dir([{ id: "acme/atlas", display_name: "Atlas", context_window: 400_000, input_modalities: ["text"], efforts: ["low"] }], { exact: false }) })
    await grid(dlg)
    await user.type(search(dlg), "atlas")
    await user.click(await within(dlg).findByRole("button", { name: "Add Atlas" }))
    expect(sent(ADD)).toHaveLength(0)
    expect(await screen.findByRole("dialog", { name: "Custom model" })).toBe(dlg)
    expect(within(dlg).getByLabelText("Model ID")).toHaveValue("acme/atlas")
    expect(within(dlg).getByLabelText("Name")).toHaveValue("Atlas")
    expect(within(dlg).getByLabelText("Context window")).toHaveValue("400K")
    expect(within(dlg).getByLabelText("Efforts")).toHaveValue("low")
    expect(btn(dlg, "Vision")).toHaveAttribute("aria-pressed", "false")
    // Back to the search as it was.
    await user.click(btn(dlg, "Back"))
    expect(search(dlg)).toHaveValue("atlas")
    expect(search(dlg)).toHaveFocus()
  })

  test("models.dev unreachable or off: the custom row is still offered", async () => {
    for (const [status, line] of [["unreachable", "models.dev unreachable"], ["off", "No matches"]] as const) {
      const { dlg, user, view } = await openWith({ [LIST]: listOf([m("org/a")]), [DIR]: { status, exact: false, models: [] } })
      await grid(dlg)
      await user.type(search(dlg), "acme/foo")
      expect(await within(dlg).findByText(line)).toBeInTheDocument()
      await user.click(btn(dlg, "Add “acme/foo” as a custom model"))
      expect(within(dlg).getByLabelText("Model ID")).toHaveValue("acme/foo")
      view.unmount()
    }
  })

  test("a list cut short can't say what isn't on it", async () => {
    const { dlg, user } = await openWith({ [LIST]: listOf([m("org/a"), m("org/own", { state: "added", listed: false })], { truncated: true, total: 9000 }), [DIR]: dir([{ id: "acme/atlas" }]) })
    await grid(dlg)
    await user.type(search(dlg), "atlas")
    expect(await within(dlg).findByText("models.dev")).toBeInTheDocument()
    expect(within(dlg).queryByText(/^Not listed/)).toBeNull()
  })

  test("one total, searching or not: a model added by hand counts though the API doesn't list it", async () => {
    const { dlg, user } = await openWith({ [LIST]: listOf([m("org/a"), m("org/b"), m("org/own", { state: "added", listed: false })]) })
    await grid(dlg)
    expect(count(dlg)).toBe("3 models")
    await user.type(search(dlg), "own")
    expect(count(dlg)).toBe("1 of 3")
  })

  test("a list that failed or doesn't exist searches models.dev beside what is routed, under its own name", async () => {
    const { dlg, user } = await openWith({
      [LIST]: listOf([m("acme/atlas", { state: "added", listed: false })], { list: { status: "none" }, total: undefined }),
      [DIR]: dir([{ id: "acme/atlas", state: "added" }, { id: "acme/atlas-2" }]),
    })
    await grid(dlg)
    await user.type(search(dlg), "atlas")
    expect(await within(dlg).findByText("models.dev")).toBeInTheDocument()
    expect(rowNames(dlg).slice(0, 2)).toEqual(["acme/atlas", "acme/atlas-2"])
    expect(within(dlg).queryByText(/^Not listed/)).toBeNull()
  })

  test("a subscription is never searched on models.dev and takes no custom model", async () => {
    const { dlg, user } = await openWith({ "GET /api/model-sources/subscription/codex/models": listOf([m("gpt-a")]) }, { sources: [GPT] })
    await grid(dlg)
    await user.type(search(dlg), "acme/foo")
    expect(within(dlg).getByText("No matches")).toBeInTheDocument()
    await new Promise((r) => setTimeout(r, 350))
    expect(sent(DIR)).toHaveLength(0)
    expect(within(dlg).queryByText(/as a custom model/)).toBeNull()
  })
})

// ---------------------------------------------------------------- the form

describe("the custom model form", () => {
  test("an id alone sends no details; no Tools, Reasoning or Small and fast; an id with a space can't be added", async () => {
    const { dlg, user } = await openWith({ [LIST]: listOf([m("org/a")]), [DIR]: { status: "ok", exact: true, models: [] }, [ADD]: { model: m("acme/foo", { state: "added", listed: false }) } })
    await grid(dlg)
    await user.click(btn(dlg, "Custom model"))
    const id = within(dlg).getByLabelText("Model ID")
    expect(id).toHaveFocus()
    expect(btn(dlg, "Add")).toBeDisabled()
    expect(btn(dlg, "Vision")).toHaveAttribute("aria-pressed", "true")
    for (const name of ["PDF", "Audio", "Video"]) expect(btn(dlg, name)).toHaveAttribute("aria-pressed", "false")
    expect(dlg.textContent).not.toMatch(/Tools|Reasoning|Small and fast/)
    await user.type(id, "acme/ foo")
    expect(within(dlg).getByText("No spaces")).toBeInTheDocument()
    expect(btn(dlg, "Add")).toBeDisabled()
    await user.clear(id)
    await user.type(id, "acme/foo")
    await user.click(btn(dlg, "Add"))
    await waitFor(() => expect(sent(ADD).map((c) => c.body)).toEqual([{ model: "acme/foo" }]))
    // Back in the list, on the new row.
    await waitFor(() => expect(btn(dlg, "Remove acme/foo")).toHaveFocus())
    expect(rowNames(dlg)).toEqual(["acme/foo", "org/a"])
  })

  test("models.dev fills what isn't typed, by exact id, and what is typed stays", async () => {
    const { dlg, user } = await openWith({
      [LIST]: listOf([]),
      [DIR]: { status: "ok", exact: false, models: [{ id: "acme/foo", display_name: "Foo", image_generation: false, context_window: 1_050_000, input_modalities: ["text", "image", "pdf"], state: "available" }] },
      [ADD]: { model: m("acme/foo", { state: "added", listed: false }) },
    })
    await user.click(await within(dlg).findByRole("button", { name: "Custom model" }))
    await user.type(within(dlg).getByLabelText("Name"), "Mine")
    await user.type(within(dlg).getByLabelText("Model ID"), "acme/foo")
    await waitFor(() => expect(within(dlg).getByLabelText("Context window")).toHaveValue("1.05M"))
    expect(sent(DIR).at(-1)!.url).toBe("/api/model-directory?provider=or&id=acme%2Ffoo")
    expect(within(dlg).getByLabelText("Name")).toHaveValue("Mine")
    expect(btn(dlg, "PDF")).toHaveAttribute("aria-pressed", "true")
    await user.click(btn(dlg, "Audio"))
    const size = within(dlg).getByLabelText("Context window")
    await user.clear(size)
    await user.type(size, "lots")
    expect(within(dlg).getByText("Tokens, like 200K or 1M")).toBeInTheDocument()
    expect(btn(dlg, "Add")).toBeDisabled()
    await user.clear(size)
    await user.type(size, "200K")
    await user.click(btn(dlg, "Add"))
    await waitFor(() => expect(sent(ADD)).toHaveLength(1))
    expect(sent(ADD)[0]!.body).toEqual({ model: "acme/foo", details: { display_name: "Mine", context_window: 200_000, input_modalities: ["text", "image", "pdf", "audio"], image_generation: false } })
  })

  test("a refused add keeps the form and says why", async () => {
    const { dlg, user } = await openWith({ [LIST]: listOf([m("org/a")]), [DIR]: { status: "off", exact: false, models: [] }, [ADD]: conflict("route `nick` already has `org/a`", { state: "elsewhere", route: "nick" }) })
    await grid(dlg)
    await user.type(search(dlg), "org/a")
    await user.click(btn(dlg, "Custom model"))
    await user.click(btn(dlg, "Add"))
    expect(await within(dlg).findByRole("alert")).toHaveTextContent("Route nick already has org/a")
    expect(within(dlg).getByLabelText("Model ID")).toHaveValue("org/a")
    await user.click(btn(dlg, "Back"))
    expect(btn(dlg, "Edit route nick")).toBeInTheDocument()
  })

  test("Edit saves only what changed and gives the route back whole", async () => {
    const tiers = [{ name: null, strategy: "strict_priority", target: { kind: "api_provider_pool", providers: ["or"] } }]
    const route = { model: "org/a", aliases: [], display_name: "Org A", context_window: 1000, image_generation: true, efforts: ["low"], default_effort: null, tiers, source: { kind: "explicit" } }
    const { dlg, user } = await openWith({
      [LIST]: listOf([m("org/a", { display_name: "Org A", state: "added", route: "org/a", context_window: 1000, efforts: ["low"] })]),
      "GET /api/models/org%2Fa": route,
      "PUT /api/models/org%2Fa": route,
    })
    await grid(dlg)
    await user.click(btn(dlg, /^Org A/))
    await user.click(btn(dlg, "Edit Org A"))
    expect(await screen.findByRole("dialog", { name: "Edit Org A" })).toBe(dlg)
    expect(within(dlg).getByLabelText("Model ID")).toHaveAttribute("readonly")
    await waitFor(() => expect(within(dlg).getByLabelText("Context window")).toHaveValue("1K"))
    expect(btn(dlg, "Save")).toBeDisabled()
    await user.clear(within(dlg).getByLabelText("Name"))
    await user.click(btn(dlg, "PDF"))
    await user.click(btn(dlg, "Save"))
    await waitFor(() => expect(sent("PUT /api/models/org%2Fa")).toHaveLength(1))
    expect(sent("PUT /api/models/org%2Fa")[0]!.body).toEqual({ tiers, aliases: [], image_generation: true, display_name: null, input_modalities: ["text", "image", "pdf"] })
    // An edit asks models.dev nothing.
    expect(sent(DIR)).toHaveLength(0)
    await waitFor(() => expect(sent(LIST)).toHaveLength(2))
    expect(await screen.findByRole("dialog", { name: "Add models" })).toBe(dlg)
  })

  test("Edit shows what the route has, not what the API lists where the route has nothing", async () => {
    const tiers = [{ name: null, strategy: "strict_priority", target: { kind: "api_provider_pool", providers: ["or"] } }]
    const read = gate<unknown>()
    let reads = 0
    const route = { model: "org/a", aliases: [], image_generation: false, efforts: [], default_effort: null, tiers, source: { kind: "explicit" } }
    const { dlg, user } = await openWith({
      // Its efforts were cleared: the list fills them in from the API's own.
      [LIST]: listOf([m("org/a", { state: "added", route: "org/a", efforts: ["low", "high"], default_effort: "low" })]),
      "GET /api/models/org%2Fa": () => (reads++ === 0 ? read.wait : route),
      "PUT /api/models/org%2Fa": route,
    })
    await grid(dlg)
    await user.click(btn(dlg, "org/a"))
    await user.click(btn(dlg, "Edit org/a"))
    const efforts = within(dlg).getByLabelText("Efforts")
    // Nothing to edit until the route is in.
    expect(efforts).toHaveAttribute("readonly")
    expect(btn(dlg, "PDF")).toBeDisabled()
    await act(async () => read.open(route))
    await waitFor(() => expect(efforts).not.toHaveAttribute("readonly"))
    expect(efforts).toHaveValue("")
    await user.type(efforts, "low, high")
    await user.click(btn(dlg, "Save"))
    await waitFor(() => expect(sent("PUT /api/models/org%2Fa").map((c) => c.body)).toEqual([{ tiers, aliases: [], image_generation: false, efforts: ["low", "high"] }]))
  })

  test("Back from Edit returns to the model's row; from Custom model, to the search", async () => {
    const { dlg, user } = await openWith({
      [LIST]: listOf([m("org/a"), m("org/b", { state: "added", route: "org/b" })]),
      "GET /api/models/org%2Fb": { model: "org/b", aliases: [], image_generation: false, tiers: [], source: { kind: "explicit" } },
    })
    await grid(dlg)
    await user.click(btn(dlg, "org/b"))
    await user.click(btn(dlg, "Edit org/b"))
    await user.click(btn(dlg, "Back"))
    await waitFor(() => expect(btn(dlg, "Remove org/b")).toHaveFocus())
    await user.click(btn(dlg, "Custom model"))
    await user.click(btn(dlg, "Back"))
    await waitFor(() => expect(search(dlg)).toHaveFocus())
  })

  test("Edit never shows a value it hasn't read; a read that fails can be tried again", async () => {
    const answers = [gate<unknown>(), gate<unknown>()]
    let reads = 0
    const { dlg, user } = await openWith({
      [LIST]: listOf([m("org/a", { state: "added", route: "org/a", input_modalities: ["text"] })]),
      "GET /api/models/org%2Fa": () => answers[reads++]!.wait,
    })
    await grid(dlg)
    await user.click(btn(dlg, "org/a"))
    await user.click(btn(dlg, "Edit org/a"))
    const vision = btn(dlg, "Vision")
    expect(vision).toHaveAttribute("aria-pressed", "false")
    expect(within(dlg).queryByRole("button", { name: "Try again" })).toBeNull()
    await act(async () => answers[0]!.open(reply(500, { error: { type: "internal", message: "no room" } })))
    expect(await within(dlg).findByRole("alert")).toHaveTextContent("No room Try again")
    expect(vision).toHaveAttribute("aria-pressed", "false")
    await user.click(btn(dlg, "Try again"))
    expect(within(dlg).queryByRole("alert")).toBeNull()
    expect(within(dlg).getByLabelText("Name")).toHaveFocus()
    await act(async () => answers[1]!.open({ model: "org/a", aliases: [], display_name: "Org A", image_generation: false, input_modalities: ["text"], tiers: [], source: { kind: "explicit" } }))
    await waitFor(() => expect(within(dlg).getByLabelText("Name")).toHaveValue("Org A"))
    expect(vision).toHaveAttribute("aria-pressed", "false")
    expect(vision).not.toBeDisabled()
  })

  test("a model removed before the edit opened can't be edited, and says so", async () => {
    const { dlg, user } = await openWith({
      [LIST]: listOf([m("gpt-x", { state: "added", route: "gpt-x" })]),
      "GET /api/models/gpt-x": reply(404, { error: { type: "not_found", message: "model `gpt-x`" } }),
    })
    await grid(dlg)
    await user.click(btn(dlg, "gpt-x"))
    await user.click(btn(dlg, "Edit gpt-x"))
    expect(await within(dlg).findByRole("alert")).toHaveTextContent("No longer added")
    expect(within(dlg).getByLabelText("Name")).toHaveAttribute("readonly")
    expect(btn(dlg, "Save")).toBeDisabled()
    // Reading it again can't bring it back.
    expect(within(dlg).queryByRole("button", { name: "Try again" })).toBeNull()
    expect(within(dlg).getByLabelText("Name")).toHaveFocus()
    await user.click(btn(dlg, "Back"))
    await waitFor(() => expect(btn(dlg, "Remove gpt-x")).toHaveFocus())
  })

  test("Try again shows for a read that failed, and goes once the model turns out to be removed", async () => {
    let reads = 0
    const { dlg, user } = await openWith({
      [LIST]: listOf([m("gpt-x", { state: "added", route: "gpt-x" })]),
      "GET /api/models/gpt-x": () => (reads++ === 0 ? reply(502, { error: { type: "internal", message: "no answer" } }) : reply(404, { error: { type: "not_found", message: "model `gpt-x`" } })),
    })
    await grid(dlg)
    await user.click(btn(dlg, "gpt-x"))
    await user.click(btn(dlg, "Edit gpt-x"))
    await user.click(await within(dlg).findByRole("button", { name: "Try again" }))
    await waitFor(() => expect(within(dlg).getByRole("alert")).toHaveTextContent(/^No longer added$/))
    expect(within(dlg).queryByRole("button", { name: "Try again" })).toBeNull()
    expect(within(dlg).getByLabelText("Name")).toHaveFocus()
  })

  test("a model removed since is not made anew by an edit", async () => {
    const route = { model: "gpt-x", aliases: [], image_generation: false, tiers: [] }
    let reads = 0
    const { dlg, user } = await openWith({
      [LIST]: listOf([m("gpt-x", { state: "added", route: "gpt-x" })]),
      "GET /api/models/gpt-x": () => ({ ...route, source: reads++ === 0 ? { kind: "explicit" } : { kind: "wildcard", pattern: "gpt-*", builtin: true } }),
    })
    await grid(dlg)
    await user.click(btn(dlg, "gpt-x"))
    await user.click(btn(dlg, "Edit gpt-x"))
    await waitFor(() => expect(within(dlg).getByLabelText("Name")).not.toHaveAttribute("readonly"))
    await user.type(within(dlg).getByLabelText("Name"), "X")
    await user.click(btn(dlg, "Save"))
    expect(await within(dlg).findByRole("alert")).toHaveTextContent("No longer added")
    expect(calls.some((c) => c.method === "PUT")).toBe(false)
  })
})

// ---------------------------------------------------------------- automatic adding

describe("Add all models automatically", () => {
  const withPatterns: Source = { ...OR, api: { ...OR.api!, discovery: { enabled: false, include: ["deepseek-*", "qwen-*"], exclude: ["*-old"] } } }

  test("switches discovery alone, adds what is listed now, and shows the saved patterns as values", async () => {
    const { dlg, user } = await openWith(
      {
        [LIST]: listOf([m("org/a")]),
        "POST /api/providers/or/discovery": { ...withPatterns.api, discovery: { ...withPatterns.api!.discovery, enabled: true } },
        "POST /api/models/refresh": { enabled: true, refreshed_sources: [], discovered_models: 0, pruned: 0, last_refresh_at: null, errors: [] },
      },
      { sources: [withPatterns] }
    )
    await grid(dlg)
    expect([...dlg.querySelectorAll(".am-patterns > div")].map((d) => [...d.children].map((x) => x.textContent))).toEqual([["Include", "deepseek-*, qwen-*"], ["Exclude", "*-old"]])
    const sw = within(dlg).getByRole("switch", { name: "Add all models automatically" })
    expect(sw).not.toBeChecked()
    await user.click(sw)
    await waitFor(() => expect(sent(LIST)).toHaveLength(2))
    expect(sent("POST /api/providers/or/discovery").map((c) => c.body)).toEqual([{ enabled: true }])
    expect(sent("POST /api/models/refresh").map((c) => c.body)).toEqual([{ source_kind: "api_provider", source_id: "or" }])
    expect(sw).toBeChecked()
    expect(calls.some((c) => c.method === "PUT")).toBe(false)
  })

  test("while the models are still being asked for, it can be switched off again", async () => {
    const asked = gate<unknown>()
    const { dlg, user } = await openWith({
      [LIST]: listOf([m("org/a")]),
      "POST /api/providers/or/discovery": (c: Call) => ({ ...OR.api, discovery: { enabled: (c.body as { enabled: boolean }).enabled } }),
      "POST /api/models/refresh": () => asked.wait,
    })
    await grid(dlg)
    const sw = within(dlg).getByRole("switch")
    await user.click(sw)
    await waitFor(() => expect(sent("POST /api/models/refresh")).toHaveLength(1))
    await user.click(sw)
    await waitFor(() => expect(sent("POST /api/providers/or/discovery").map((c) => c.body)).toEqual([{ enabled: true }, { enabled: false }]))
    expect(sw).not.toBeChecked()
    await act(async () => asked.open({ enabled: true, refreshed_sources: [], discovered_models: 0, pruned: 0, last_refresh_at: null, errors: [] }))
    expect(sw).not.toBeChecked()
  })

  test("a refused switch goes back and says why; an API without patterns shows none", async () => {
    const { dlg, user } = await openWith({ [LIST]: listOf([m("org/a")]), "POST /api/providers/or/discovery": reply(500, { error: { type: "internal", message: "could not write the config" } }) })
    await grid(dlg)
    expect(dlg.querySelector(".am-patterns")).toBeNull()
    const sw = within(dlg).getByRole("switch")
    await user.click(sw)
    expect(await within(dlg).findByRole("alert")).toHaveTextContent("Could not write the config")
    expect(sw).not.toBeChecked()
  })

  const SWITCH = "POST /api/providers/or/discovery"
  const FETCH = "POST /api/models/refresh"
  const on = { ...OR.api, discovery: { enabled: true } }
  const sum = (over: object = {}) => ({ enabled: true, refreshed_sources: [], discovered_models: 0, pruned: 0, last_refresh_at: null, errors: [], ...over })

  test("a switch refused after the window closed says so", async () => {
    const late = gate<unknown>()
    const { dlg, user, view } = await openWith({ [LIST]: listOf([m("org/a")]), [SWITCH]: () => late.wait })
    await grid(dlg)
    await user.click(within(dlg).getByRole("switch"))
    view.unmount()
    await act(async () => late.open(reply(500, { error: { type: "internal", message: "no room" } })))
    await waitFor(() => expect(toastMock.error).toHaveBeenCalledWith("Couldn't turn on automatic adding for OpenRouter", { description: "No room" }))
  })

  test("a switch refused after another provider was picked says so, and not under that one", async () => {
    const late = gate<unknown>()
    const other = "GET /api/model-sources/api_provider/two/models"
    const { dlg, user } = await openWith(
      { [LIST]: listOf([m("org/a")]), [other]: listOf([m("org/b")]), [SWITCH]: () => late.wait },
      { sources: [OR, TWO], initial: OR.key }
    )
    await grid(dlg)
    await user.click(within(dlg).getByRole("switch"))
    await user.click(btn(dlg, /^Provider/))
    await user.click(within(await screen.findByRole("menu")).getByRole("menuitemradio", { name: /Second/ }))
    await within(dlg).findByRole("button", { name: "Add org/b" })
    await act(async () => late.open(reply(500, { error: { type: "internal", message: "no room" } })))
    await waitFor(() => expect(toastMock.error).toHaveBeenCalledWith("Couldn't turn on automatic adding for OpenRouter", { description: "No room" }))
    expect(within(dlg).queryByRole("alert")).toBeNull()
    // Nothing changed, so nothing is read again.
    expect(sent(other)).toHaveLength(1)
  })

  describe("ending once another provider is on screen, that one's rows are read again", () => {
    const other = "GET /api/model-sources/api_provider/two/models"
    test.each([
      ["done", sum(), null],
      ["its refresh failed", reply(500, { error: { type: "internal", message: "no room" } }), "No room"],
    ])("a switch turned on: %s", async (_, answer, said) => {
      const late = gate<unknown>()
      let routed = false
      const { dlg, user } = await openWith(
        { [LIST]: listOf([m("org/x")]), [other]: () => listOf([routed ? m("org/x", { state: "elsewhere", route: "org/x" }) : m("org/x")]), [SWITCH]: on, [FETCH]: () => late.wait },
        { sources: [OR, TWO], initial: OR.key }
      )
      await grid(dlg)
      await user.click(within(dlg).getByRole("switch"))
      await waitFor(() => expect(sent(FETCH)).toHaveLength(1))
      await pickProvider(user, dlg, /Second/)
      expect(await within(dlg).findByRole("button", { name: "Add org/x" })).toBeInTheDocument()
      routed = true
      await act(async () => late.open(answer))
      expect(await within(dlg).findByRole("button", { name: "Edit route org/x" })).toBeInTheDocument()
      expect(sent(other)).toHaveLength(2)
      expect(toastMock.error.mock.calls).toEqual(said ? [["Couldn't refresh OpenRouter", { description: said }]] : [])
    })

    test.each([
      ["done", sum({ refreshed_sources: [{ source_kind: "subscription", source_id: "cx-1", models: 1 }] }), null],
      ["with a problem", sum({ errors: [{ source_kind: "subscription", source_id: "cx-1", message: "timed out after 15s" }] }), "Timed out"],
    ])("a subscription's refresh: %s", async (_, answer, said) => {
      const late = gate<unknown>()
      let routed = false
      const { dlg, user } = await openWith(
        { "GET /api/model-sources/subscription/codex/models": listOf([m("gpt-a")]), [other]: () => listOf([routed ? m("gpt-b", { state: "elsewhere", route: "gpt-b" }) : m("gpt-b")]), [FETCH]: () => late.wait },
        { sources: [GPT, TWO], initial: GPT.key }
      )
      await grid(dlg)
      await user.click(btn(dlg, "Refresh models"))
      await pickProvider(user, dlg, /Second/)
      expect(await within(dlg).findByRole("button", { name: "Add gpt-b" })).toBeInTheDocument()
      routed = true
      await act(async () => late.open(answer))
      expect(await within(dlg).findByRole("button", { name: "Edit route gpt-b" })).toBeInTheDocument()
      expect(sent(other)).toHaveLength(2)
      expect(toastMock.error.mock.calls).toEqual(said ? [["Couldn't refresh ChatGPT Plus", { description: said }]] : [])
    })
  })

  test("closed while its models are being listed, the page behind loads again once they are in, and a failure is said", async () => {
    const late = gate<unknown>()
    const { dlg, user, view } = await openWith({ [LIST]: listOf([m("org/a")]), [SWITCH]: on, [FETCH]: () => late.wait, [PAGE]: {} })
    render(<PageBehind />)
    await grid(dlg)
    await user.click(within(dlg).getByRole("switch"))
    await waitFor(() => expect(sent(FETCH)).toHaveLength(1))
    view.unmount()
    await waitFor(() => expect(sent(PAGE)).toHaveLength(2))
    await act(async () => late.open(sum({ errors: [{ source_kind: "api_provider", source_id: "or", message: "timed out after 15s" }] })))
    await waitFor(() => expect(sent(PAGE)).toHaveLength(3))
    expect(toastMock.error).toHaveBeenCalledWith("Couldn't refresh OpenRouter", { description: "Timed out" })
    expect(sent(LIST)).toHaveLength(1)
  })

  test("of a subscription's refreshes, only the newest says how it went", async () => {
    const at = "GET /api/model-sources/subscription/codex/models"
    const failed = sum({ errors: [{ source_kind: "subscription", source_id: "cx-1", message: "timed out after 15s" }] })
    const worked = sum({ refreshed_sources: [{ source_kind: "subscription", source_id: "cx-1", models: 1 }] })
    for (const [second, toasts] of [[failed, 1], [worked, 0]] as const) {
      toastMock.error.mockClear()
      const late = [gate<unknown>(), gate<unknown>()]
      let asked = 0
      const { dlg, user, view } = await openWith({ [at]: listOf([m("gpt-a")]), [FETCH]: () => late[asked++]!.wait, [PAGE]: {} }, { sources: [GPT] })
      const page = render(<PageBehind />)
      await grid(dlg)
      await user.click(btn(dlg, "Refresh models"))
      await user.click(btn(dlg, "Refresh models"))
      await waitFor(() => expect(sent(FETCH)).toHaveLength(2))
      view.unmount()
      await act(async () => late[0]!.open(failed))
      await act(async () => late[1]!.open(second))
      // Closed, then once for each that ended.
      await waitFor(() => expect(sent(PAGE)).toHaveLength(4))
      expect(toastMock.error).toHaveBeenCalledTimes(toasts)
      page.unmount()
    }
  })

  test("a subscription's refresh that ends after leaving and coming back shows there", async () => {
    const at = "GET /api/model-sources/subscription/codex/models"
    const late = gate<unknown>()
    let done = false
    const { dlg, user } = await openWith({ [at]: () => listOf(done ? [m("gpt-a"), m("gpt-b")] : [m("gpt-a")]), [LIST]: listOf([m("org/a")]), [FETCH]: () => late.wait }, { sources: [GPT, OR], initial: GPT.key })
    const pickProvider = async (name: RegExp) => {
      await user.click(btn(dlg, /^Provider/))
      await user.click(within(await screen.findByRole("menu")).getByRole("menuitemradio", { name }))
    }
    await grid(dlg)
    await user.click(btn(dlg, "Refresh models"))
    await pickProvider(/OpenRouter/)
    await within(dlg).findByRole("button", { name: "Add org/a" })
    await pickProvider(/ChatGPT/)
    await within(dlg).findByRole("button", { name: "Add gpt-a" })
    done = true
    await act(async () => late.open(sum({ errors: [{ source_kind: "subscription", source_id: "cx-1", message: "timed out after 15s" }] })))
    expect(await within(dlg).findByRole("button", { name: "Add gpt-b" })).toBeInTheDocument()
    expect(problem(dlg)).toBe("Couldn't refresh · Timed out")
    expect(toastMock.error).not.toHaveBeenCalled()
  })

  test("a subscription's Refresh does the same", async () => {
    const at = "GET /api/model-sources/subscription/codex/models"
    const answers = [sum({ errors: [{ source_kind: "subscription", source_id: "cx-1", message: "timed out after 15s" }] }), reply(500, { error: { type: "internal", message: "no room" } }), sum({ refreshed_sources: [{ source_kind: "subscription", source_id: "cx-1", models: 1 }] })]
    const said = [[["Couldn't refresh ChatGPT Plus", { description: "Timed out" }]], [["Couldn't refresh ChatGPT Plus", { description: "No room" }]], []]
    for (const [i, answer] of answers.entries()) {
      toastMock.error.mockClear()
      const late = gate<unknown>()
      const { dlg, user, view } = await openWith({ [at]: listOf([m("gpt-a")]), [FETCH]: () => late.wait, [PAGE]: {} }, { sources: [GPT] })
      const page = render(<PageBehind />)
      await grid(dlg)
      await user.click(btn(dlg, "Refresh models"))
      await waitFor(() => expect(sent(FETCH)).toHaveLength(1))
      view.unmount()
      await waitFor(() => expect(sent(PAGE)).toHaveLength(2))
      await act(async () => late.open(answer))
      await waitFor(() => expect(sent(PAGE)).toHaveLength(3))
      expect(toastMock.error.mock.calls).toEqual(said[i])
      expect(sent(at)).toHaveLength(1)
      page.unmount()
    }
  })
})

// ---------------------------------------------------------------- keys, opening, closing

describe("keys", () => {
  test("Down enters the list, arrows move, Enter presses the row's button, Up leaves, typing searches", async () => {
    const { dlg, user } = await openWith({ [LIST]: listOf([m("org/a"), m("org/b"), m("org/c")]), [ADD]: (c: Call) => ({ model: m((c.body as { model: string }).model, { state: "added" }) }) })
    const list = await grid(dlg)
    expect(search(dlg)).toHaveFocus()
    expect(list).toHaveAttribute("aria-rowcount", "3")
    await user.keyboard("{Enter}")
    expect(sent(ADD)).toHaveLength(0)
    await user.keyboard("{ArrowDown}")
    expect(btn(dlg, "Add org/a")).toHaveFocus()
    await user.keyboard("{ArrowDown}")
    await waitFor(() => expect(btn(dlg, "Add org/b")).toHaveFocus())
    // One tab stop for the buttons, one for the names.
    expect([...list.querySelectorAll('[tabindex="0"]')].map((x) => (x as HTMLElement).dataset.col)).toEqual(["name", "act"])
    await user.keyboard("{Enter}")
    await waitFor(() => expect(sent(ADD).map((c) => c.body)).toEqual([{ model: "org/b" }]))
    expect(btn(dlg, "Remove org/b")).toHaveFocus()
    await user.keyboard("{ArrowLeft}")
    expect(btn(dlg, "org/b")).toHaveFocus()
    await user.keyboard("{End}")
    await waitFor(() => expect(btn(dlg, "org/c")).toHaveFocus())
    await user.keyboard("{ArrowRight}{Home}")
    await waitFor(() => expect(btn(dlg, "Add org/a")).toHaveFocus())
    await user.keyboard("{ArrowUp}")
    expect(search(dlg)).toHaveFocus()
    await user.keyboard("{ArrowDown}c")
    expect(search(dlg)).toHaveFocus()
    expect(search(dlg)).toHaveValue("c")
    expect(rowNames(dlg)[0]).toBe("org/c")
  })

  test("End reaches the last of thousands", async () => {
    const { dlg, user } = await openWith({ [LIST]: listOf(Array.from({ length: 5000 }, (_, i) => m(`org/m-${String(i).padStart(4, "0")}`))) })
    await grid(dlg)
    await user.keyboard("{ArrowDown}{End}")
    await waitFor(() => expect(btn(dlg, "Add org/m-4999")).toHaveFocus())
    expect(dlg.querySelectorAll(".am-item").length).toBeLessThan(60)
  })

  test("on touch the search doesn't take the focus on open", async () => {
    vi.stubGlobal("matchMedia", (q: string) => ({ matches: q.includes("coarse"), media: q, addEventListener() {}, removeEventListener() {} }))
    const { dlg } = await openWith({ [LIST]: listOf([m("org/a")]) })
    await grid(dlg)
    expect(search(dlg)).not.toHaveFocus()
    expect(dlg.contains(document.activeElement)).toBe(true)
  })
})

describe("where it opens", () => {
  const two = (first: SourceModel[], second: SourceModel[]) => ({ [LIST]: listOf(first), "GET /api/model-sources/api_provider/two/models": listOf(second) })

  test("on the one asked for, else the last used, else the first with something to add", async () => {
    const both = { sources: [OR, TWO] }
    const lists = two([m("org/a", { state: "added" })], [m("org/b")])
    const asked = await openWith(lists, { ...both, initial: OR.key })
    expect(btn(asked.dlg, "Provider: OpenRouter, API")).toBeInTheDocument()
    asked.view.unmount()

    rememberSource(OR.key)
    const last = await openWith(lists, both)
    await grid(last.dlg)
    expect(btn(last.dlg, "Provider: OpenRouter, API")).toBeInTheDocument()
    last.view.unmount()

    localStorage.clear()
    const first = await openWith(lists, both)
    expect(await within(first.dlg).findByRole("button", { name: "Add org/b" })).toBeInTheDocument()
    expect(btn(first.dlg, "Provider: Second, API")).toBeInTheDocument()
    first.view.unmount()

    const none = await openWith(two([m("org/a", { state: "added" })], [m("org/b", { state: "added" })]), both)
    expect(await within(none.dlg).findByRole("button", { name: "Remove org/a" })).toBeInTheDocument()
  })

  test("picking another provider asks for its list afresh, clears the search, and is remembered", async () => {
    const { dlg, user } = await openWith(two([m("org/a")], [m("org/b")]), { sources: [OR, TWO], initial: OR.key })
    await grid(dlg)
    await user.type(search(dlg), "org")
    await user.click(btn(dlg, /^Provider/))
    const menu = await screen.findByRole("menu")
    expect(within(menu).getAllByRole("menuitemradio").map((x) => x.textContent)).toEqual(["OpenRouterAPI", "SecondAPI"])
    expect(within(menu).getByRole("menuitem", { name: "Add provider" })).toBeInTheDocument()
    await user.click(within(menu).getByRole("menuitemradio", { name: /Second/ }))
    expect(await within(dlg).findByRole("button", { name: "Add org/b" })).toBeInTheDocument()
    expect(search(dlg)).toHaveValue("")
    expect(lastSource()).toBe(TWO.key)
    await user.click(btn(dlg, /^Provider/))
    await user.click(within(await screen.findByRole("menu")).getByRole("menuitemradio", { name: /OpenRouter/ }))
    await waitFor(() => expect(sent(LIST)).toHaveLength(2))
  })

  test("Add provider goes to Accounts; with no provider at all it is the only thing to do", async () => {
    const some = await openWith({ [LIST]: listOf([m("org/a")]) })
    await some.user.click(btn(some.dlg, /^Provider/))
    await some.user.click(await screen.findByRole("menuitem", { name: "Add provider" }))
    expect(some.onOpenChange).toHaveBeenCalledWith(false)
    expect(window.location.pathname).toBe("/accounts")
    some.view.unmount()
    const { dlg } = await openWith({}, { sources: [] })
    expect(within(dlg).getByText("No providers yet")).toBeInTheDocument()
    expect(within(dlg).getByRole("link", { name: "Add provider" })).toHaveAttribute("href", "/accounts")
  })

  test("a change that fails after the window closed still says so", async () => {
    const late = gate<unknown>()
    const { dlg, user, view } = await openWith({ [LIST]: listOf([m("org/a")]), [ADD]: () => late.wait })
    await grid(dlg)
    await user.click(btn(dlg, "Add org/a"))
    view.unmount()
    await act(async () => late.open(reply(500, { error: { type: "internal", message: "no room" } })))
    await waitFor(() => expect(toastMock.error).toHaveBeenCalledWith("Couldn't add org/a", { description: "no room" }))
  })
})

// ---------------------------------------------------------------- on Routes, with the demo router

describe("on Routes", () => {
  const routeNow = (id: string) => demoFetch<ModelRoute>("GET", `/api/models/${encodeURIComponent(id)}`)
  async function openAdd(query = "?add=1&provider=openrouter") {
    window.history.replaceState(null, "", `/routes${query}`)
    render(<Routes />)
    return screen.findByRole("dialog", { name: "Add models" })
  }

  test("a link opens it on that API; a model added there routes, and one removed is gone for the whole router", async () => {
    const id = "qwen/qwen-4-coder"
    undoAtEnd(() => demoFetch("POST", "/api/model-sources/api_provider/openrouter/remove", { model: id }).catch(() => {}))
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd()
    await waitFor(() => expect(window.location.search).toBe(""))
    expect(btn(dlg, "Provider: OpenRouter, API")).toBeInTheDocument()
    await grid(dlg)
    await user.type(search(dlg), "qwen coder")
    await user.click(btn(dlg, "Add Qwen 4 Coder"))
    await waitFor(() => expect(btn(dlg, "Remove Qwen 4 Coder")).not.toHaveAttribute("aria-busy"))
    expect((await routeNow(id)).tiers).toEqual([{ name: null, strategy: "strict_priority", target: { kind: "api_provider_pool", providers: ["openrouter"] } }])
    // The page behind loads again once, when the window closes.
    const loads = () => calls.filter((c) => c.method === "GET" && c.url === "/api/models").length
    expect(loads()).toBe(1)
    await user.click(btn(dlg, "Remove Qwen 4 Coder"))
    await waitFor(() => expect(btn(dlg, "Add Qwen 4 Coder")).not.toHaveAttribute("aria-busy"))
    await expect(routeNow(id)).rejects.toMatchObject({ status: 404 })
    await user.click(btn(dlg, "Done"))
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
    await waitFor(() => expect(loads()).toBe(2))
  })

  test("Edit route opens the route that has the model", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd()
    await grid(dlg)
    await user.type(search(dlg), "claude opus 5.5")
    await user.click(btn(dlg, "Edit route claude-opus-5-5"))
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
    expect(await screen.findByRole("list", { name: "Tiers for claude-opus-5-5" })).toBeInTheDocument()
    expect(window.location.search).toBe("?model=claude-opus-5-5")
  })

  describe("Edit route on a route made since the page loaded", () => {
    const NEW = "claude-opus-5-5"
    /** The page's first list lacks the route; `next` answers the ones after it. */
    async function editNew(next: (whole: ModelsListResponse) => unknown) {
      const whole = await demoFetch<ModelsListResponse>("GET", "/api/models")
      const old = { ...whole, models: whole.models.filter((x) => x.model !== NEW) }
      let loads = 0
      calls = stubFetchWithDemo({ "GET /api/models": () => (loads++ === 0 ? old : next(whole)) })
      const user = userEvent.setup()
      const dlg = await openAdd()
      await grid(dlg)
      await user.type(search(dlg), "claude opus 5.5")
      await user.click(btn(dlg, `Edit route ${NEW}`))
      await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
      return { user, old }
    }
    const steps = () => screen.queryByRole("list", { name: /^Tiers for/ })

    test("waits for it, showing no other route meanwhile", async () => {
      const late = gate<unknown>()
      let whole!: ModelsListResponse
      await editNew((w) => ((whole = w), late.wait))
      expect(screen.getByLabelText("Loading route")).toBeInTheDocument()
      expect(steps()).toBeNull()
      expect(screen.queryByRole("button", { name: "Edit" })).toBeNull()
      await act(async () => late.open(whole))
      expect(await screen.findByRole("list", { name: `Tiers for ${NEW}` })).toBeInTheDocument()
      expect(window.location.search).toBe(`?model=${NEW}`)
    })

    test("says so when it is still missing, until another route is picked", async () => {
      let old!: ModelsListResponse
      const { user } = await editNew((w) => (old = { ...w, models: w.models.filter((x) => x.model !== NEW) }))
      expect(await screen.findByText(/^No route named/)).toHaveTextContent(`No route named ${NEW}`)
      expect(steps()).toBeNull()
      await user.click(screen.getByRole("combobox", { name: "Model" }))
      const other = old.models[1]!.model
      await user.click(await screen.findByRole("option", { name: other }))
      expect(await screen.findByRole("list", { name: `Tiers for ${other}` })).toBeInTheDocument()
      expect(screen.queryByText(/^No route named/)).toBeNull()
    })

    test("a reload that fails says that instead, and can be tried again", async () => {
      let up = false
      const { user } = await editNew((w) => (up ? w : reply(500, { error: { type: "internal", message: "no room" } })))
      expect(await screen.findByRole("alert")).toHaveTextContent("Couldn't load this route. no room")
      expect(steps()).toBeNull()
      up = true
      await user.click(within(screen.getByRole("alert")).getByRole("button", { name: "Retry" }))
      expect(await screen.findByRole("list", { name: `Tiers for ${NEW}` })).toBeInTheDocument()
    })
  })

  test("providers that couldn't be loaded are not `No providers yet`, and can be tried again", async () => {
    const whole = await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")
    let up = false
    calls = stubFetchWithDemo({ "GET /api/accounts": { accounts: [] }, "GET /api/providers": () => (up ? whole : reply(500, { error: { type: "internal", message: "no room" } })) })
    const user = userEvent.setup()
    const dlg = await openAdd("?add=1")
    expect(dlg.querySelector(".am-blank")).toHaveTextContent("Couldn't load custom APIs · No room Try again")
    expect(within(dlg).queryByText("No providers yet")).toBeNull()
    up = true
    await user.click(btn(dlg, "Try again"))
    expect(await within(dlg).findByRole("button", { name: /^Provider: .*, API$/ })).toBeInTheDocument()
    expect(dlg).not.toHaveTextContent("Couldn't load")
    await waitFor(() => expect(search(dlg)).toHaveFocus())
  })

  test("with only some providers loaded, the window names the ones that weren't", async () => {
    calls = stubFetchWithDemo({ "GET /api/accounts": reply(500, { error: { type: "internal", message: "no room" } }) })
    const dlg = await openAdd()
    await grid(dlg)
    expect(problem(dlg)).toBe("Couldn't load accounts · No room Try again")
  })

  test("the menu lists the demo's subscriptions by plan, then its APIs", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    const dlg = await openAdd()
    await user.click(btn(dlg, /^Provider/))
    const items = within(await screen.findByRole("menu")).getAllByRole("menuitemradio").map((x) => x.textContent)
    expect(items.slice(0, 6)).toEqual(["Claude Max 20xPlan", "ChatGPT ProPlan", "Antigravity subscriptionPlan", "Muse StandardPlan", "SuperGrokPlan", "Anthropic APIAPI"])
  })

  test("?api= shows only that API's routes, with a filter that clears; picking a route keeps it", async () => {
    calls = stubFetchWithDemo()
    const user = userEvent.setup()
    window.history.replaceState(null, "", "/routes?api=gemini-api")
    render(<Routes />)
    expect(await screen.findByRole("list", { name: "Tiers for gemini-4-neon" })).toBeInTheDocument()
    const picker = () => screen.getByRole("combobox", { name: "Model" })
    await user.click(picker())
    const only = (await screen.findAllByRole("option")).map((o) => o.textContent)
    expect(only).toEqual(["gemini-4-neon"])
    await user.click(screen.getByRole("option", { name: "gemini-4-neon" }))
    expect(new URLSearchParams(window.location.search).get("api")).toBe("gemini-api")
    // Add models starts on the API in view.
    await user.click(screen.getByRole("button", { name: "Add models" }))
    const dlg = await screen.findByRole("dialog", { name: "Add models" })
    expect(btn(dlg, "Provider: Gemini API, API")).toBeInTheDocument()
    await user.click(btn(dlg, "Done"))
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
    await user.click(screen.getByRole("button", { name: "Clear filter: Gemini API" }))
    expect(screen.queryByRole("button", { name: /^Clear filter/ })).toBeNull()
    expect(window.location.search).toBe("")
    await user.click(picker())
    expect((await screen.findAllByRole("option")).length).toBeGreaterThan(4)
  })

  test("an API nothing uses, and a router that doesn't name each route's APIs", async () => {
    const { models } = await demoFetch<ModelsListResponse>("GET", "/api/models")
    calls = stubFetchWithDemo()
    window.history.replaceState(null, "", "/routes?api=nobody")
    const none = render(<Routes />)
    expect(await screen.findByText("No models from this API")).toBeInTheDocument()
    none.unmount()
    vi.unstubAllGlobals()
    calls = stubFetchWithDemo({ "GET /api/models": { models: models.map(({ api_providers: _, subscriptions: __, ...x }) => x) } })
    render(<Routes />)
    expect(await screen.findByRole("list", { name: /^Tiers for/ })).toBeInTheDocument()
    expect(screen.queryByRole("button", { name: /^Clear filter/ })).toBeNull()
  })
})

describe("the demo router's model sources", () => {
  const at = (s: string) => `/api/model-sources/${s}`

  test("answers and refuses like the router", async () => {
    const codex = await demoFetch<ModelSourceList>("GET", at("subscription/codex/models"))
    expect(codex.models.map((x) => [x.id, x.state])).toEqual([
      ["gpt-6-astra", "elsewhere"],
      ["gpt-6-astra-mini", "elsewhere"],
      ["gpt-6.1-sol", "available"],
      ["gpt-6.1-terra", "available"],
      ["gpt-6.3-astra", "added"],
      ["gpt-6.3-codex", "available"],
    ])
    await expect(demoFetch("GET", at("subscription/codex/models?refresh=1"))).rejects.toMatchObject({ status: 400 })
    await expect(demoFetch("GET", at("api_provider/ghost/models"))).rejects.toMatchObject({ status: 404 })
    await expect(demoFetch("POST", at("subscription/codex/add"), { model: "gpt-6.1-sol", details: { context_window: 1 } })).rejects.toMatchObject({ status: 400 })
    await expect(demoFetch("POST", at("subscription/codex/add"), { model: "gpt-6-astra" })).rejects.toMatchObject({ status: 409, info: { state: "elsewhere", route: "gpt-6-astra" } })
    expect((await demoFetch<ModelSourceList>("GET", at("api_provider/aws-bedrock/models"))).list).toEqual({ status: "failed", message: "credential was rejected" })
    expect((await demoFetch<ModelSourceList>("GET", at("api_provider/google-vertex/models"))).list).toEqual({ status: "none" })
  })

  test("a removed model comes back whole, and is served by nothing meanwhile", async () => {
    const details: ModelDetails = { display_name: "Mine", context_window: 5000, input_modalities: ["text", "pdf"], efforts: ["low"], default_effort: "low", image_generation: false }
    const model = "gpt-house"
    await demoFetch("GET", `/api/models/${model}`)
    await demoFetch("POST", at("api_provider/openai-api/add"), { model, details })
    undoAtEnd(() => demoFetch("DELETE", `/api/models/${model}`))
    const gone = await demoFetch<{ details: ModelDetails; model: SourceModel }>("POST", at("api_provider/openai-api/remove"), { model })
    expect(gone.details).toEqual(details)
    expect(gone.model).toMatchObject({ state: "available", listed: false })
    // Not by the `gpt-*` rule either.
    await expect(demoFetch("GET", `/api/models/${model}`)).rejects.toMatchObject({ status: 404 })
    const back = await demoFetch<{ model: SourceModel }>("POST", at("api_provider/openai-api/add"), { model, details: gone.details })
    expect(back.model).toMatchObject({ ...details, state: "added", route: model })
  })
})

// ---------------------------------------------------------------- the sheet

describe("sizes", () => {
  const css = new TextDecoder().decode(readFileSync(decodeURIComponent(new URL("../styles/app.css", HERE).pathname))).replace(/\/\*[\s\S]*?\*\//g, "")
  /** The first `@media <query>` block that holds `marker`. */
  const media = (query: string, marker = ".am-") => {
    for (let at = css.indexOf(`@media ${query} {`); at >= 0; at = css.indexOf(`@media ${query} {`, at + 1)) {
      const body = css.slice(at, css.indexOf("\n}", at))
      if (body.includes(marker)) return body
    }
    throw new Error(`no @media ${query} block holding ${marker}`)
  }
  const rule = (body: string, selector: string) => {
    const at = body.indexOf(`${selector} {`)
    if (at < 0) throw new Error(`no rule ${selector}`)
    return body.slice(at, body.indexOf("}", at))
  }

  test("touch and narrow windows get 44px controls and 16px type in the search", () => {
    const touch = media("(pointer: coarse), (max-width: 768px)", ".am-field")
    expect(rule(touch, ".am .am-source")).toMatch(/height: 44px/)
    expect(rule(touch, ".am .am-q")).toMatch(/font-size: 16px/)
    expect(rule(touch, ".am .am-icon")).toMatch(/width: 44px;\s*height: 44px/)
    expect(rule(touch, ".am-mi")).toMatch(/min-height: 44px/)
    expect(rule(touch, ".am .am-retry::after")).toMatch(/height: 44px/)
    expect(Number(/--am-row: (\d+)px/.exec(touch)![1])).toBeGreaterThanOrEqual(44)
  })

  test("with the keyboard up the footer leaves and three rows stay", () => {
    const short = media("(max-width: 640px) and (max-height: 520px)")
    expect(rule(short, ".am:has(.am-q:focus) .am-foot")).toMatch(/display: none/)
    expect(Number(/min-height: (\d+)px/.exec(rule(short, ".am-list"))![1])).toBeGreaterThanOrEqual(3 * 56)
  })

  test("short, wide screens: only the list gives way", () => {
    const wide = media("(max-height: 560px) and (min-width: 641px)")
    expect(rule(wide, '[data-slot="dialog-content"].am:has(input:focus, textarea:focus, select:focus)')).toMatch(/height: fit-content;[\s\S]*max-height: calc\(100dvh - 16px/)
    expect(rule(wide, ".am-list")).toMatch(/flex: 0 1 280px;\s*min-height: 96px/)
    // The title shares the controls' line, which is what leaves room for a third row.
    for (const part of ['.am-controls [data-slot="dialog-title"]', ".am-controls .am-source", ".am-controls .am-field", ".am-controls .am-refresh"]) expect(wide.slice(wide.indexOf(part))).toMatch(/^[^{]*\{\s*grid-row: 1;/)
    for (const part of ["\n.am-top", "\n.am-foot"]) expect(rule(css, part)).toMatch(/flex: none/)
  })

  test("a row fills only under a pointer that hovers, and Add, Remove and Edit route share one width", () => {
    expect(rule(media("(hover: hover)", ".am-item-row"), ".am-item-row:hover")).toMatch(/background: var\(--s1\)/)
    expect(rule(css, "\n.am-act")).toMatch(/width: 92px/)
  })

  test("on touch a row's button looks small and takes a press the height of its row", () => {
    const touch = media("(pointer: coarse), (max-width: 768px)", ".am-field")
    expect(rule(touch, ".am .am-custom .btn")).toMatch(/height: 32px/)
    expect(rule(css, "\n.am .am-act .btn::after")).toMatch(/inset-block: calc\(\(100% - var\(--am-row\)\) \/ 2\)/)
    expect(rule(touch, ".am .am-act .btn::after")).toMatch(/width: 96px/)
  })
})
