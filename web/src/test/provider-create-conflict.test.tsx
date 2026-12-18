import { cleanup, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { createAgent } from "@ui-sdk/react/agent"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiProvider } from "../api/types"
import { Accounts } from "../views/Accounts"
import { stubFetchWithDemo, type Call } from "./fetch-demo"

const toastMock = vi.hoisted(() => Object.assign(vi.fn(), { error: vi.fn(), warning: vi.fn(), info: vi.fn(), success: vi.fn() }))
vi.mock("@ui-sdk/react/toast", async (orig) => ({ ...(await orig<object>()), toast: toastMock }))

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

const STALE = "stale-api"
const SAVED_URL = "https://saved.example.invalid/v1"
const TYPED_URL = "https://typed.example.invalid/v1"
const TYPED_KEY = "sk-typed-key-0000aaaa"
const TAKEN = "An API with this ID already exists"

const posts = (calls: Call[]) => calls.filter((c) => c.method === "POST" && c.url === "/api/providers")
const listLoads = (calls: Call[]) => calls.filter((c) => c.method === "GET" && c.url === "/api/providers").length
const saved = async (id: string) => (await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")).providers.find((p) => p.id === id)

// Each test renders Accounts and types a whole form (3-6s on CI), past vitest's 5s default.
describe("Add with an ID the stale list doesn't have yet", { timeout: 20_000 }, () => {
  beforeEach(async () => {
    vi.clearAllMocks()
    await demoFetch("PUT", `/api/providers/${STALE}`, { name: "Stale API", dialect: "openai_chat", base_url: SAVED_URL, api_keys: ["sk-saved-key-1111bbbb"], model_aliases: {} })
  })
  afterEach(async () => {
    for (const id of [STALE, "fresh-api"]) if (await saved(id)) await demoFetch("DELETE", `/api/providers/${id}`)
  })

  /** The portal's list leaves `stale-api` out, as if it loaded before that API was saved. */
  async function openAdd() {
    const all = await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")
    const calls = stubFetchWithDemo({ "GET /api/providers": { providers: all.providers.filter((p) => p.id !== STALE) } })
    const user = userEvent.setup()
    render(<Accounts />)
    await screen.findByText("Anthropic API", undefined, { timeout: 5000 })
    expect(screen.queryByText("Stale API")).toBeNull()
    await user.click(screen.getByRole("button", { name: "Add API" }))
    const dlg = await screen.findByRole("dialog")
    await user.type(within(dlg).getByLabelText("Name"), "Typed API")
    await user.type(within(dlg).getByLabelText("ID"), STALE)
    await user.type(within(dlg).getByLabelText("Base URL"), TYPED_URL)
    await user.type(within(dlg).getByLabelText("API key"), TYPED_KEY)
    await user.type(within(dlg).getByLabelText("Daily cap, USD"), "5")
    const submit = within(dlg).getByRole("button", { name: "Add API" })
    await waitFor(() => expect(submit).toBeEnabled())
    return { user, dlg, submit, calls }
  }

  async function addHits409() {
    const o = await openAdd()
    const loadsBefore = listLoads(o.calls)
    await o.user.click(o.submit)
    await waitFor(() => expect(within(o.dlg).getByText(TAKEN)).toBeInTheDocument())
    expect(posts(o.calls)).toHaveLength(1)
    // The 409 reloads the list: a GET after the click, not just the first load.
    await waitFor(() => expect(listLoads(o.calls)).toBeGreaterThan(loadsBefore))
    return o
  }

  test("a 409 shows the ID line, keeps every typed field and the dialog, and changes nothing saved", async () => {
    const { dlg, submit } = await addHits409()
    expect(submit).toBeDisabled()
    expect(screen.getByRole("dialog")).toBe(dlg)
    expect(within(dlg).getByLabelText("ID")).toHaveValue(STALE)
    expect(within(dlg).getByLabelText("Name")).toHaveValue("Typed API")
    expect(within(dlg).getByLabelText("Base URL")).toHaveValue(TYPED_URL)
    expect(within(dlg).getByLabelText("API key")).toHaveValue(TYPED_KEY)
    expect((within(dlg).getByLabelText("Daily cap, USD") as HTMLInputElement).value).toBe("5")
    expect(within(dlg).queryByRole("alert")).toBeNull()
    expect(toastMock).not.toHaveBeenCalledWith("API added", undefined)
    expect(toastMock).not.toHaveBeenCalled()
    expect(toastMock.error).not.toHaveBeenCalled()
    // Add turned off, so focus moves to the ID, which describes itself as taken.
    const idField = within(dlg).getByLabelText("ID")
    await waitFor(() => expect(idField).toHaveFocus())
    expect(idField).toHaveAccessibleDescription(TAKEN)
    const s = (await saved(STALE))!
    expect(s.base_url).toBe(SAVED_URL)
    expect(s.name).toBe("Stale API")
    expect(s.keys).toHaveLength(1)
    expect(s.daily_cap_usd).toBeNull()
  })

  test("changing the ID clears the line, and Add then succeeds", async () => {
    const { user, dlg, submit, calls } = await addHits409()
    const idField = within(dlg).getByLabelText("ID")
    await user.clear(idField)
    await user.type(idField, "fresh-api")
    expect(within(dlg).queryByText(TAKEN)).toBeNull()
    await waitFor(() => expect(submit).toBeEnabled())
    await user.click(submit)
    await waitFor(() => expect(posts(calls)).toHaveLength(2))
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
    expect(toastMock).toHaveBeenCalledWith("API added", undefined)
    const fresh = (await saved("fresh-api"))!
    expect(fresh.base_url).toBe(TYPED_URL)
    expect(fresh.keys).toHaveLength(1)
    expect((await saved(STALE))!.base_url).toBe(SAVED_URL)
  })

  test("after the 409, an agent pressing Add API is refused", async () => {
    const { calls } = await addHits409()
    const agent = createAgent({ allow: () => true })
    const r = await agent.act({ steps: [{ ref: "dialog", action: "press", args: ["Add API"] }] })
    expect(r.ok).toBe(false)
    expect(r.error?.message).toContain("is disabled now")
    expect(posts(calls)).toHaveLength(1)
  })
})

describe("demo POST /api/providers adds only", () => {
  test("POST with a saved ID is a 409 that changes nothing; PUT still updates", async () => {
    await demoFetch("PUT", `/api/providers/${STALE}`, { name: "Stale API", dialect: "openai_chat", base_url: SAVED_URL, api_keys: ["sk-saved-key-1111bbbb"], model_aliases: {} })
    await expect(demoFetch("POST", "/api/providers", { id: STALE, name: "Other", dialect: "anthropic_messages", base_url: TYPED_URL, api_keys: [TYPED_KEY], model_aliases: {} })).rejects.toMatchObject({
      status: 409,
      kind: "conflict",
      message: `api provider \`${STALE}\` already exists; change it with PUT /api/providers/${STALE}`,
    })
    let s = (await saved(STALE))!
    expect(s.base_url).toBe(SAVED_URL)
    expect(s.name).toBe("Stale API")
    expect(s.dialect).toBe("openai_chat")
    expect(s.keys).toHaveLength(1)
    await expect(demoFetch("PUT", `/api/providers/${STALE}`, { name: "Renamed", dialect: "openai_chat", base_url: TYPED_URL, api_keys: [], model_aliases: {} })).resolves.toBeTruthy()
    s = (await saved(STALE))!
    expect(s.name).toBe("Renamed")
    expect(s.base_url).toBe(TYPED_URL)
    await demoFetch("DELETE", `/api/providers/${STALE}`)
  })
})
