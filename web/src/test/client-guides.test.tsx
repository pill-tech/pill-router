import { render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { createAgent } from "@ui-sdk/react/agent"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import type { AuthSettings } from "../api/types"
import { ClientGuides } from "../components/ClientGuides"
import { CLIENT_ORDER } from "../lib/clientGuides"
import { Access } from "../views/Access"
import { reply, stubFetchWithDemo } from "./fetch-demo"

const origin = () => window.location.origin
const open: Pick<AuthSettings, "api" | "mcp"> = { api: "none", mcp: "none" }
const locked: Pick<AuthSettings, "api" | "mcp"> = { api: "api_keys", mcp: "bearer_tokens" }

const panel = () => screen.getByRole("tabpanel")
const block = (id: string) => panel().querySelector(`[data-snippet="${id}"] pre`)?.textContent ?? ""

beforeEach(() => {
  stubFetchWithDemo()
  window.history.replaceState(null, "", "/access")
})
afterEach(() => vi.unstubAllGlobals())

describe("Connect a client", () => {
  test("eight tabs in order, Claude first", async () => {
    render(<ClientGuides settings={open} />)
    const list = screen.getByRole("tablist", { name: "Client" })
    const tabs = within(list).getAllByRole("tab")
    expect(tabs.map((t) => t.textContent)).toEqual(CLIENT_ORDER.map((c) => c.name))
    expect(tabs[0]).toHaveAttribute("aria-selected", "true")
    expect(panel()).toHaveAccessibleName("Claude")
    expect(within(panel()).getByRole("heading", { name: "Models" })).toBeInTheDocument()
    expect(within(panel()).getByRole("heading", { name: "MCP" })).toBeInTheDocument()
  })

  test("every tab opens its own panel by click", async () => {
    const user = userEvent.setup()
    render(<ClientGuides settings={open} />)
    for (const c of CLIENT_ORDER) {
      await user.click(screen.getByRole("tab", { name: c.name }))
      expect(screen.getByRole("tab", { name: c.name })).toHaveAttribute("aria-selected", "true")
      expect(panel()).toHaveAccessibleName(c.name)
      expect(within(panel()).getAllByRole("heading", { level: 3 }).length).toBeGreaterThanOrEqual(2)
    }
  })

  test("arrow keys, Home and End move between tabs", async () => {
    const user = userEvent.setup()
    render(<ClientGuides settings={open} />)
    await user.tab()
    expect(screen.getByRole("radio", { name: "Streamable HTTP" })).toHaveFocus()
    await user.tab()
    expect(screen.getByRole("tab", { name: "Claude" })).toHaveFocus()
    await user.keyboard("{ArrowRight}")
    expect(screen.getByRole("tab", { name: "Codex" })).toHaveFocus()
    expect(screen.getByRole("tab", { name: "Codex" })).toHaveAttribute("aria-selected", "true")
    expect(block("codex-config")).toContain("[model_providers.pill-router]")
    await user.keyboard("{End}")
    expect(screen.getByRole("tab", { name: "Other" })).toHaveAttribute("aria-selected", "true")
    await user.keyboard("{ArrowRight}")
    expect(screen.getByRole("tab", { name: "Claude" })).toHaveAttribute("aria-selected", "true")
    await user.keyboard("{ArrowLeft}")
    expect(screen.getByRole("tab", { name: "Other" })).toHaveAttribute("aria-selected", "true")
    await user.keyboard("{Home}")
    expect(screen.getByRole("tab", { name: "Claude" })).toHaveAttribute("aria-selected", "true")
  })

  test("the live origin fills every snippet", async () => {
    const user = userEvent.setup()
    render(<ClientGuides settings={open} />)
    for (const c of CLIENT_ORDER) {
      await user.click(screen.getByRole("tab", { name: c.name }))
      const pres = [...panel().querySelectorAll("pre")]
      expect(pres.length).toBeGreaterThan(0)
      expect(pres.some((p) => p.textContent!.includes(origin())), `${c.name} names ${origin()}`).toBe(true)
    }
  })

  test("example models come from the live routes", async () => {
    const user = userEvent.setup()
    render(<ClientGuides settings={open} />)
    await waitFor(() => expect(block("claude-code-env")).toContain(`ANTHROPIC_MODEL=claude-opus-5-5`))
    expect(block("claude-code-env")).toContain(`ANTHROPIC_DEFAULT_HAIKU_MODEL=claude-opus-5-5`)
    await user.click(screen.getByRole("tab", { name: "Codex" }))
    expect(block("codex-config")).toContain(`model = "gpt-6-astra"`)
  })

  test("example models fall back when routes fail to load", async () => {
    vi.unstubAllGlobals()
    stubFetchWithDemo({ "GET /api/models": reply(500, { error: { type: "internal", message: "down" } }) })
    const user = userEvent.setup()
    render(<ClientGuides settings={open} />)
    await user.click(screen.getByRole("tab", { name: "pi" }))
    await waitFor(() => expect(block("pi-models")).toContain(`"id": "gpt-5.4"`))
    await user.click(screen.getByRole("tab", { name: "Claude" }))
    expect(block("claude-code-env")).toContain(`ANTHROPIC_MODEL=claude-sonnet-4-6`)
  })

  test("the transport switch swaps HTTP for stdio", async () => {
    const user = userEvent.setup()
    render(<ClientGuides settings={open} />)
    expect(block("claude-code-mcp")).toBe(`claude mcp add -s user --transport http pill-router ${origin()}/mcp`)
    await user.click(screen.getByRole("radio", { name: "Local stdio" }))
    expect(block("claude-code-mcp")).toBe(`claude mcp add -s user pill-router -- pill-router mcp-stdio --url ${origin()}`)
    await user.click(screen.getByRole("tab", { name: "Antigravity" }))
    expect(block("antigravity-mcp")).toContain(`"command": "pill-router"`)
    await user.click(screen.getByRole("radio", { name: "Streamable HTTP" }))
    expect(block("antigravity-mcp")).toContain(`"serverUrl": "${origin()}/mcp"`)
  })

  test("Copy copies the snippet exactly", async () => {
    const user = userEvent.setup()
    const writeText = vi.fn(async () => {})
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } })
    render(<ClientGuides settings={locked} />)
    await user.click(screen.getByRole("tab", { name: "Codex" }))
    await user.click(screen.getByRole("button", { name: "Copy Codex MCP command" }))
    expect(writeText).toHaveBeenCalledWith(
      `export PILL_ROUTER_MCP_TOKEN='<mcp-token>'\ncodex mcp add pill-router --url ${origin()}/mcp --bearer-token-env-var PILL_ROUTER_MCP_TOKEN`
    )
  })

  test("every snippet has a named Copy button", async () => {
    const user = userEvent.setup()
    render(<ClientGuides settings={locked} />)
    for (const c of CLIENT_ORDER) {
      await user.click(screen.getByRole("tab", { name: c.name }))
      const blocks = panel().querySelectorAll("[data-snippet]")
      const copies = within(panel()).getAllByRole("button", { name: /^Copy / })
      expect(copies).toHaveLength(blocks.length)
    }
  })

  test("groups are headed, not landmarks", async () => {
    render(<ClientGuides settings={open} />)
    expect(within(panel()).queryAllByRole("region")).toHaveLength(0)
    expect(panel().querySelectorAll(".guide-group")).toHaveLength(2)
  })

  test("a loading placeholder keeps the heading and shows no snippets", () => {
    render(<ClientGuides loading />)
    expect(screen.getByRole("heading", { name: "Connect a client" })).toBeInTheDocument()
    expect(screen.getByRole("status", { name: "Loading client guides" })).toBeInTheDocument()
    expect(screen.queryByRole("tablist")).toBeNull()
    expect(document.querySelector("pre")).toBeNull()
  })

  test("without settings, snippets assume both gates are on", () => {
    render(<ClientGuides />)
    expect(block("claude-code-env")).toContain("<api-key>")
    expect(block("claude-code-mcp")).toContain("<mcp-token>")
  })

  test("Antigravity's models note links to Accounts", async () => {
    const user = userEvent.setup()
    render(<ClientGuides settings={open} />)
    await user.click(screen.getByRole("tab", { name: "Antigravity" }))
    expect(within(panel()).getByRole("link", { name: "Accounts" })).toHaveAttribute("href", "/accounts")
  })
})

describe("auth settings loading on the Access screen", () => {
  test("shows a placeholder, never open snippets, while settings load", async () => {
    vi.unstubAllGlobals()
    stubFetchWithDemo()
    const demo = globalThis.fetch
    vi.stubGlobal("fetch", (input: RequestInfo | URL, init?: RequestInit) =>
      String(input).split("?")[0] === "/api/auth/settings" ? new Promise<Response>(() => {}) : demo(input, init)
    )
    render(<Access />)
    expect(screen.getByRole("heading", { name: "Connect a client" })).toBeInTheDocument()
    expect(await screen.findByRole("status", { name: "Loading client guides" })).toBeInTheDocument()
    await waitFor(() => expect(screen.queryByRole("status", { name: "Loading API keys" })).toBeNull())
    expect(screen.queryByRole("tablist", { name: "Client" })).toBeNull()
    expect(document.querySelector("[data-snippet]")).toBeNull()
  })

  test("falls back to protected snippets when settings fail to load", async () => {
    vi.unstubAllGlobals()
    stubFetchWithDemo({ "GET /api/auth/settings": reply(500, { error: { type: "internal", message: "down" } }) })
    const user = userEvent.setup()
    render(<Access />)
    await screen.findByRole("tablist", { name: "Client" })
    expect(screen.queryByRole("status", { name: "Loading client guides" })).toBeNull()
    for (const t of CLIENT_ORDER) {
      await user.click(screen.getByRole("tab", { name: t.name }))
      const text = [...panel().querySelectorAll("pre")].map((p) => p.textContent).join("\n")
      if (t.id !== "antigravity") expect(text, `${t.name} key`).toContain("<api-key>")
      expect(text, `${t.name} token`).toContain("<mcp-token>")
      expect(text, `${t.name} open key`).not.toMatch(/AUTH_TOKEN=pill-router|API_KEY=pill-router|"apiKey": "pill-router"|"key": "pill-router"/)
    }
  })
})

describe("auth switching on the Access screen", () => {
  const base: AuthSettings = { api: "none", portal: "none", mcp: "none", mcp_accept_api_keys: false, mcp_open_admin: false, portal_password_set: false }
  const cases: Array<{ name: string; s: AuthSettings; key: boolean; token: boolean }> = [
    { name: "all open", s: base, key: false, token: false },
    { name: "API keys only", s: { ...base, api: "api_keys" }, key: true, token: false },
    { name: "MCP tokens only", s: { ...base, mcp: "bearer_tokens" }, key: false, token: true },
    { name: "both protected", s: { ...base, api: "api_keys", mcp: "bearer_tokens" }, key: true, token: true },
  ]

  for (const c of cases) {
    test(c.name, async () => {
      vi.unstubAllGlobals()
      stubFetchWithDemo({ "GET /api/auth/settings": c.s })
      const user = userEvent.setup()
      render(<Access />)
      await screen.findByRole("region", { name: "MCP" })
      expect(screen.getByRole("heading", { name: "Connect a client" })).toBeInTheDocument()
      expect(screen.queryByRole("heading", { name: "MCP client config" })).toBeNull()
      for (const t of CLIENT_ORDER) {
        await user.click(screen.getByRole("tab", { name: t.name }))
        const text = [...panel().querySelectorAll("pre")].map((p) => p.textContent).join("\n")
        if (t.id !== "antigravity") expect(text.includes("<api-key>"), `${t.name} key placeholder`).toBe(c.key)
        expect(text.includes("<mcp-token>") || text.includes("PILL_ROUTER_MCP_TOKEN"), `${t.name} token`).toBe(c.token)
      }
    })
  }
})

test("an agent can switch clients and read a snippet", async () => {
  const agent = createAgent({ allow: () => true })
  render(<ClientGuides settings={open} />)
  const entries = agent.snapshot().filter((e) => !e.offPage)
  expect(entries.find((e) => e.label === "Client")).toBeTruthy()
  expect(entries.find((e) => e.label === "MCP transport")).toBeTruthy()
  const r = await agent.act({ steps: [{ ref: "Client", action: "setValue", args: ["codex"] }] })
  expect(r.ok, r.error?.message).toBe(true)
  await waitFor(() => expect(screen.getByRole("tab", { name: "Codex" })).toHaveAttribute("aria-selected", "true"))
  expect(block("codex-mcp")).toBe(`codex mcp add pill-router --url ${origin()}/mcp`)
})
