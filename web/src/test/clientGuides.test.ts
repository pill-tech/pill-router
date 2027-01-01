import { describe, expect, test } from "vitest"
import {
  API_KEY_PLACEHOLDER,
  CLIENT_ORDER,
  CODEX_TOOLS_NOTE,
  FALLBACK_MODEL,
  MCP_TOKEN_PLACEHOLDER,
  NODE_PLACEHOLDER,
  OPEN_KEY,
  TOOLS_NOTE,
  buildGuide,
  buildGuides,
  claudeDesktopConfigPath,
  detectPlatform,
  exampleModel,
  shQuote,
  tomlString,
  type ClientGuide,
  type GuideContext,
  type McpTransport,
} from "../lib/clientGuides"

const ORIGIN = "http://127.0.0.1:8317"
/** Internal words no guide heading, note or snippet label should show a user. */
const JARGON = /\b(ACP|SSE|SQLite|TOML|PKCE|mutex)\b/
const ctx = (over: Partial<GuideContext> = {}): GuideContext => ({ origin: ORIGIN, api: "none", mcp: "none", transport: "http", ...over })
const group = (g: ClientGuide, title: string) => g.groups.find((x) => x.title === title)
const code = (g: ClientGuide, title: string) => (group(g, title)?.snippets ?? []).map((s) => s.code).join("\n")
const snippet = (g: ClientGuide, id: string) => g.groups.flatMap((x) => x.snippets).find((s) => s.id === id)!.code
const all = (g: ClientGuide) => g.groups.flatMap((x) => x.snippets.map((s) => s.code)).join("\n")

/** Every JSON body in a snippet: whole-snippet JSON, or the quoted argument of `pill-hub cmd`. */
function jsonBodies(text: string): unknown[] {
  const t = text.trim()
  if (t.startsWith("{")) return [JSON.parse(t)]
  const hub = /^pill-hub cmd \S+ '([\s\S]*)'$/.exec(t)
  return hub ? [JSON.parse(hub[1]!.replace(/'\\''/g, "'"))] : []
}

/**
 * Splits a shell line the way a POSIX shell would, failing on anything a shell would expand,
 * redirect or treat as syntax outside single quotes. Only bare words, '...' and \x are accepted.
 */
function shWords(line: string): string[] {
  const words: string[] = []
  let cur: string | null = null
  for (let i = 0; i < line.length; ) {
    const c = line[i]!
    if (c === " ") {
      if (cur !== null) words.push(cur)
      cur = null
      i++
    } else if (c === "'") {
      const end = line.indexOf("'", i + 1)
      if (end < 0) throw new Error(`unclosed quote in ${line}`)
      cur = (cur ?? "") + line.slice(i + 1, end)
      i = end + 1
    } else if (c === "\\") {
      if (i + 1 >= line.length) throw new Error(`trailing backslash in ${line}`)
      cur = (cur ?? "") + line[i + 1]
      i += 2
    } else if (/[$`"<>|;&()*?!#~{}[\]\s]/.test(c)) {
      throw new Error(`unquoted ${JSON.stringify(c)} in ${line}`)
    } else {
      cur = (cur ?? "") + c
      i++
    }
  }
  if (cur !== null) words.push(cur)
  return words
}

describe("exampleModel", () => {
  const routes = [
    { model: "flux-image", image_generation: true },
    { model: "gemini-4-neon" },
    { model: "claude-opus-5-5" },
    { model: "gpt-6-astra" },
  ]
  test("picks the first route of the client's family", () => {
    expect(exampleModel(routes, "openai")).toBe("gpt-6-astra")
    expect(exampleModel(routes, "anthropic")).toBe("claude-opus-5-5")
  })
  test("falls back to the first text route, skipping image routes", () => {
    const only = [{ model: "flux-image", image_generation: true }, { model: "gemini-4-neon" }]
    expect(exampleModel(only, "openai")).toBe("gemini-4-neon")
    expect(exampleModel(only, "anthropic")).toBe("gemini-4-neon")
  })
  test("matches a family behind a provider prefix", () => {
    const prefixed = [{ model: "gemini-4-neon" }, { model: "anthropic/claude-opus-5-5" }, { model: "openai/gpt-6-astra" }]
    expect(exampleModel(prefixed, "openai")).toBe("openai/gpt-6-astra")
    expect(exampleModel(prefixed, "anthropic")).toBe("anthropic/claude-opus-5-5")
    expect(exampleModel([{ model: "my-claude-ish" }, { model: "x" }], "anthropic")).toBe("my-claude-ish")
  })
  test("uses the fixed fallback with no routes", () => {
    expect(exampleModel(undefined, "openai")).toBe(FALLBACK_MODEL.openai)
    expect(exampleModel(null, "anthropic")).toBe(FALLBACK_MODEL.anthropic)
    expect(exampleModel([{ model: "x", image_generation: true }], "openai")).toBe("gpt-5.4")
    expect(exampleModel([], "anthropic")).toBe("claude-sonnet-4-6")
  })
})

describe("platform", () => {
  test("detects the OS from the user agent", () => {
    expect(detectPlatform("Mozilla/5.0 (Windows NT 10.0; Win64; x64)")).toBe("windows")
    expect(detectPlatform("Mozilla/5.0 (X11; Linux x86_64)")).toBe("linux")
    expect(detectPlatform("Mozilla/5.0 (Macintosh; Intel Mac OS X 15_0)")).toBe("mac")
    expect(detectPlatform("Mozilla/5.0 (Linux; Android 15)")).toBe("mac")
  })
  test("Claude Desktop's config path follows the platform", () => {
    expect(claudeDesktopConfigPath("mac")).toBe("~/Library/Application Support/Claude/claude_desktop_config.json")
    expect(claudeDesktopConfigPath("windows")).toBe("%APPDATA%\\Claude\\claude_desktop_config.json")
    expect(claudeDesktopConfigPath("linux")).toBe("~/.config/Claude/claude_desktop_config.json")
    const g = buildGuide("claude", ctx({ platform: "windows" }))
    expect(g.groups[1]!.snippets.find((s) => s.id === "claude-desktop-mcp")!.where).toBe("%APPDATA%\\Claude\\claude_desktop_config.json")
  })
})

describe("every client, every auth state", () => {
  const states: Array<Pick<GuideContext, "api" | "mcp" | "transport">> = []
  for (const api of ["none", "api_keys"] as const)
    for (const mcp of ["none", "bearer_tokens"] as const)
      for (const transport of ["http", "stdio"] as McpTransport[]) states.push({ api, mcp, transport })

  test("coding CLIs note that HTTP tool calls need an API tier or HTTP OAuth", () => {
    for (const id of ["claude", "opencode", "pi"] as const) {
      expect(group(buildGuide(id, ctx()), "Models")!.note, id).toBe(TOOLS_NOTE)
    }
    expect(TOOLS_NOTE).toContainEqual({ to: "/accounts", text: "HTTP OAuth" })
    expect(TOOLS_NOTE.at(-1)).toBe(" on a Claude Code, Codex or Grok account.")
  })

  test("Codex notes that its own tools need a Responses API tier or Codex HTTP OAuth", () => {
    expect(group(buildGuide("codex", ctx()), "Models")!.note).toBe(CODEX_TOOLS_NOTE)
    expect(CODEX_TOOLS_NOTE).toContainEqual({ to: "/accounts", text: "HTTP OAuth" })
    const text = CODEX_TOOLS_NOTE.map((p) => (typeof p === "string" ? p : p.text)).join("")
    expect(text).toBe("Codex's own tools need an OpenAI Responses API tier, or HTTP OAuth on a Codex account.")
    expect(text).not.toMatch(/Claude Code|ACP|SSE/)
  })

  test("builds the eight guides in tab order", () => {
    expect(buildGuides(ctx()).map((g) => g.id)).toEqual(CLIENT_ORDER.map((c) => c.id))
    expect(CLIENT_ORDER.map((c) => c.name)).toEqual(["Claude", "Codex", "Antigravity", "OpenCode", "pi", "t3code", "pill", "Other"])
  })

  for (const s of states) {
    test(`api=${s.api} mcp=${s.mcp} transport=${s.transport}`, () => {
      for (const g of buildGuides(ctx(s))) {
        const mcp = code(g, "MCP")
        expect(mcp, `${g.id} MCP names the router`).toContain(ORIGIN)
        if (s.mcp === "bearer_tokens") {
          expect(mcp, `${g.id} MCP carries the token`).toMatch(/<mcp-token>|PILL_ROUTER_MCP_TOKEN/)
        } else {
          expect(mcp, `${g.id} MCP stays open`).not.toMatch(/mcp-token|PILL_ROUTER_MCP_TOKEN|Authorization/)
        }
        const models = g.id === "other" ? code(g, "HTTP") + code(g, "Editor agents") : code(g, "Models")
        if (g.id === "antigravity") {
          expect(group(g, "Models")!.snippets).toHaveLength(0)
          expect(group(g, "Models")!.note).toBeTruthy()
        } else if (s.api === "api_keys") {
          expect(models, `${g.id} models carry the key`).toMatch(/<api-key>|PILL_ROUTER_API_KEY/)
        }
        if (s.api === "none") expect(all(g), `${g.id} asks for no key while open`).not.toContain(API_KEY_PLACEHOLDER)
        for (const x of g.groups) {
          expect(x.title, `${g.id} "${x.title}" heading stays plain English`).not.toMatch(JARGON)
          if (x.note !== undefined) {
            const note = x.note.map((part) => (typeof part === "string" ? part : part.text)).join("")
            expect(note, `${g.id} "${x.title}" note stays plain English`).not.toMatch(JARGON)
          }
        }
        for (const sn of g.groups.flatMap((x) => x.snippets)) {
          expect(sn.code.trim(), `${sn.id} is empty`).not.toBe("")
          expect(sn.label.trim(), `${sn.id} has no label`).not.toBe("")
          expect(sn.label, `${sn.id} label stays plain English`).not.toMatch(JARGON)
          expect(() => jsonBodies(sn.code), `${sn.id} JSON parses`).not.toThrow()
        }
      }
    })
  }

  test("snippet ids are unique across guides", () => {
    const ids = buildGuides(ctx({ api: "api_keys", mcp: "bearer_tokens" })).flatMap((g) => g.groups.flatMap((x) => x.snippets.map((s) => s.id)))
    expect(new Set(ids).size).toBe(ids.length)
  })

  test("a trailing slash on the origin never doubles", () => {
    const text = buildGuides(ctx({ origin: "https://router.example.com/" })).map(all).join("\n")
    expect(text).toContain("https://router.example.com/mcp")
    expect(text).not.toContain("example.com//")
  })
})

describe("Claude", () => {
  test("Claude Code reads the router through its env vars, Haiku included", () => {
    const open = buildGuide("claude", ctx({ routes: [{ model: "claude-opus-5-5" }] }))
    expect(snippet(open, "claude-code-env")).toBe(
      [
        `export ANTHROPIC_BASE_URL=${ORIGIN}`,
        `export ANTHROPIC_AUTH_TOKEN=${OPEN_KEY}`,
        `export ANTHROPIC_MODEL=claude-opus-5-5`,
        `export ANTHROPIC_DEFAULT_HAIKU_MODEL=claude-opus-5-5`,
      ].join("\n")
    )
    expect(snippet(buildGuide("claude", ctx({ api: "api_keys" })), "claude-code-env")).toContain(`ANTHROPIC_AUTH_TOKEN='<api-key>'`)
  })
  test("MCP over HTTP adds the bearer header only when protected, at user scope", () => {
    expect(snippet(buildGuide("claude", ctx()), "claude-code-mcp")).toBe(`claude mcp add -s user --transport http pill-router ${ORIGIN}/mcp`)
    expect(snippet(buildGuide("claude", ctx({ mcp: "bearer_tokens" })), "claude-code-mcp")).toBe(
      `claude mcp add -s user --transport http pill-router ${ORIGIN}/mcp --header 'Authorization: Bearer <mcp-token>'`
    )
  })
  test("stdio puts -e after the name, so the variadic flag can't swallow it", () => {
    expect(snippet(buildGuide("claude", ctx({ transport: "stdio" })), "claude-code-mcp")).toBe(
      `claude mcp add -s user pill-router -- pill-router mcp-stdio --url ${ORIGIN}`
    )
    expect(snippet(buildGuide("claude", ctx({ transport: "stdio", mcp: "bearer_tokens" })), "claude-code-mcp")).toBe(
      `claude mcp add -s user pill-router -e PILL_ROUTER_MCP_TOKEN='<mcp-token>' -- pill-router mcp-stdio --url ${ORIGIN}`
    )
  })
  test("Claude Desktop runs mcp-stdio, with the token in env when protected", () => {
    expect(JSON.parse(snippet(buildGuide("claude", ctx()), "claude-desktop-mcp"))).toEqual({
      mcpServers: { "pill-router": { command: "pill-router", args: ["mcp-stdio", "--url", ORIGIN] } },
    })
    expect(JSON.parse(snippet(buildGuide("claude", ctx({ mcp: "bearer_tokens" })), "claude-desktop-mcp")).mcpServers["pill-router"].env).toEqual({
      PILL_ROUTER_MCP_TOKEN: MCP_TOKEN_PLACEHOLDER,
    })
  })
})

describe("Codex", () => {
  test("config.toml points a responses provider at /v1", () => {
    const g = buildGuide("codex", ctx({ routes: [{ model: "gpt-6-astra" }] }))
    expect(snippet(g, "codex-config")).toBe(
      [
        `model_provider = "pill-router"`,
        `model = "gpt-6-astra"`,
        "",
        "[model_providers.pill-router]",
        `name = "pill-router"`,
        `base_url = "${ORIGIN}/v1"`,
        `env_key = "PILL_ROUTER_API_KEY"`,
        `wire_api = "responses"`,
      ].join("\n")
    )
    expect(snippet(g, "codex-env")).toBe(`export PILL_ROUTER_API_KEY=${OPEN_KEY}`)
    expect(snippet(buildGuide("codex", ctx({ api: "api_keys" })), "codex-env")).toBe(`export PILL_ROUTER_API_KEY='<api-key>'`)
  })
  test("MCP uses --bearer-token-env-var over HTTP and --env over stdio", () => {
    expect(snippet(buildGuide("codex", ctx()), "codex-mcp")).toBe(`codex mcp add pill-router --url ${ORIGIN}/mcp`)
    expect(snippet(buildGuide("codex", ctx({ mcp: "bearer_tokens" })), "codex-mcp")).toBe(
      `export PILL_ROUTER_MCP_TOKEN='<mcp-token>'\ncodex mcp add pill-router --url ${ORIGIN}/mcp --bearer-token-env-var PILL_ROUTER_MCP_TOKEN`
    )
    expect(snippet(buildGuide("codex", ctx({ mcp: "bearer_tokens", transport: "stdio" })), "codex-mcp")).toBe(
      `codex mcp add pill-router --env PILL_ROUTER_MCP_TOKEN='<mcp-token>' -- pill-router mcp-stdio --url ${ORIGIN}`
    )
  })
})

describe("Antigravity", () => {
  test("HTTP uses serverUrl; stdio runs mcp-stdio", () => {
    expect(JSON.parse(snippet(buildGuide("antigravity", ctx({ mcp: "bearer_tokens" })), "antigravity-mcp"))).toEqual({
      mcpServers: { "pill-router": { serverUrl: `${ORIGIN}/mcp`, headers: { Authorization: "Bearer <mcp-token>" } } },
    })
    expect(JSON.parse(snippet(buildGuide("antigravity", ctx({ transport: "stdio" })), "antigravity-mcp"))).toEqual({
      mcpServers: { "pill-router": { command: "pill-router", args: ["mcp-stdio", "--url", ORIGIN] } },
    })
  })
  test("models point to Accounts instead of an endpoint", () => {
    const note = group(buildGuide("antigravity", ctx()), "Models")!.note!
    expect(note).toContainEqual({ to: "/accounts", text: "Accounts" })
  })
})

describe("OpenCode", () => {
  test("an openai-compatible provider, keyed from env only when protected", () => {
    const open = JSON.parse(snippet(buildGuide("opencode", ctx()), "opencode-models"))
    expect(open.$schema).toBe("https://opencode.ai/config.json")
    expect(open.provider["pill-router"]).toEqual({
      npm: "@ai-sdk/openai-compatible",
      name: "pill-router",
      options: { baseURL: `${ORIGIN}/v1`, apiKey: OPEN_KEY },
      models: { "gpt-5.4": { name: "gpt-5.4" } },
    })
    const prot = buildGuide("opencode", ctx({ api: "api_keys" }))
    expect(JSON.parse(snippet(prot, "opencode-models")).provider["pill-router"].options.apiKey).toBe("{env:PILL_ROUTER_API_KEY}")
    expect(snippet(prot, "opencode-env")).toBe(`export PILL_ROUTER_API_KEY='<api-key>'`)
  })
  test("remote and local MCP", () => {
    expect(JSON.parse(snippet(buildGuide("opencode", ctx({ mcp: "bearer_tokens" })), "opencode-mcp")).mcp["pill-router"]).toEqual({
      type: "remote",
      url: `${ORIGIN}/mcp`,
      headers: { Authorization: "Bearer {env:PILL_ROUTER_MCP_TOKEN}" },
    })
    expect(JSON.parse(snippet(buildGuide("opencode", ctx({ transport: "stdio" })), "opencode-mcp")).mcp["pill-router"]).toEqual({
      type: "local",
      command: ["pill-router", "mcp-stdio", "--url", ORIGIN],
    })
  })
})

describe("pi", () => {
  test("models.json uses openai-responses at /v1", () => {
    expect(JSON.parse(snippet(buildGuide("pi", ctx({ api: "api_keys" })), "pi-models"))).toEqual({
      providers: { "pill-router": { baseUrl: `${ORIGIN}/v1`, api: "openai-responses", apiKey: "$PILL_ROUTER_API_KEY", models: [{ id: "gpt-5.4" }] } },
    })
  })
  test("pi mcp add over HTTP and stdio", () => {
    expect(snippet(buildGuide("pi", ctx()), "pi-mcp")).toBe(`pi mcp add pill-router --url ${ORIGIN}/mcp`)
    expect(snippet(buildGuide("pi", ctx({ mcp: "bearer_tokens" })), "pi-mcp")).toContain("--bearer-token-env-var PILL_ROUTER_MCP_TOKEN")
    expect(snippet(buildGuide("pi", ctx({ transport: "stdio" })), "pi-mcp")).toBe(`pi mcp add pill-router -- pill-router mcp-stdio --url ${ORIGIN}`)
  })
})

describe("t3code", () => {
  test("produces valid JSON for t3code textGenerators and mcpServers, in its userdata settings.json", () => {
    const g = buildGuide("t3code", ctx({ api: "api_keys", mcp: "bearer_tokens" }))
    const where = (id: string) => g.groups.flatMap((x) => x.snippets).find((s) => s.id === id)!.where
    expect(where("t3code-text-generator")).toBe("~/.t3/userdata/settings.json")
    expect(where("t3code-mcp")).toBe("~/.t3/userdata/settings.json")
    expect(snippet(g, "t3code-claude-env")).toBe(`ANTHROPIC_BASE_URL=${ORIGIN}\nANTHROPIC_AUTH_TOKEN=<api-key>`)
    expect(JSON.parse(snippet(g, "t3code-text-generator"))).toEqual({
      textGenerators: { "pill-router": { kind: "openaiCompatible", label: "pill-router", baseUrl: `${ORIGIN}/v1`, apiKey: "<api-key>" } },
    })
    expect(JSON.parse(snippet(g, "t3code-mcp"))).toEqual({
      mcpServers: {
        "pill-router": {
          enabled: true,
          transport: { type: "http", url: `${ORIGIN}/mcp`, headers: [{ name: "Authorization", value: "Bearer <mcp-token>", sensitive: true }] },
        },
      },
    })
    expect(JSON.parse(snippet(buildGuide("t3code", ctx({ transport: "stdio", mcp: "bearer_tokens" })), "t3code-mcp")).mcpServers["pill-router"].transport).toEqual({
      type: "stdio",
      command: "pill-router",
      args: ["mcp-stdio", "--url", ORIGIN],
      env: [{ name: "PILL_ROUTER_MCP_TOKEN", value: "<mcp-token>", sensitive: true }],
    })
  })
})

describe("pill", () => {
  test("account.add sends a responses key account", () => {
    const [body] = jsonBodies(snippet(buildGuide("pill", ctx({ routes: [{ model: "gpt-6-astra" }] })), "pill-account"))
    expect(body).toEqual({
      name: "pill-router",
      provider: "pill-router",
      kind: "key",
      format: "responses",
      address: ORIGIN,
      key: OPEN_KEY,
      models: { "gpt-6-astra": "gpt-6-astra" },
    })
  })
  type McpBody = { node?: string; place?: string; servers: Array<{ name: string; target: string; on: boolean }> }
  const mcpBody = (c: GuideContext) => jsonBodies(snippet(buildGuide("pill", c), "pill-mcp"))[0] as McpBody
  test("node.set_mcp_servers names the node pill requires", () => {
    for (const c of [ctx(), ctx({ mcp: "bearer_tokens" }), ctx({ transport: "stdio" })]) {
      const body = mcpBody(c)
      expect(body.node).toBe(NODE_PLACEHOLDER)
      expect(body.node).toBe("<node-id>")
      expect(body.place).toBeUndefined()
      expect(body.servers).toHaveLength(1)
    }
  })
  test("open MCP over HTTP targets /mcp; protected MCP runs mcp-stdio with the token", () => {
    const target = (c: GuideContext) => mcpBody(c).servers[0]!.target
    expect(target(ctx())).toBe(`${ORIGIN}/mcp`)
    expect(target(ctx({ mcp: "bearer_tokens" }))).toBe(`pill-router mcp-stdio --url ${ORIGIN} --token '<mcp-token>'`)
    expect(target(ctx({ transport: "stdio" }))).toBe(`pill-router mcp-stdio --url ${ORIGIN}`)
    expect(group(buildGuide("pill", ctx()), "MCP")!.note).toEqual(["This replaces the node's whole server list, so include its current servers."])
  })
})

describe("Other", () => {
  test("lists the HTTP endpoints, the editor agent bridge and the generic MCP configs", () => {
    const g = buildGuide("other", ctx({ api: "api_keys" }))
    expect(g.groups.map((x) => x.title)).toEqual(["HTTP", "Editor agents", "MCP"])
    expect(group(g, "Editor agents")!.snippets.map((x) => x.label)).toEqual(["Editor agent command"])
    const http = snippet(g, "other-http")
    for (const p of ["/v1/responses", "/v1/chat/completions", "/v1/messages"]) expect(http).toContain(`${ORIGIN}${p}`)
    expect(http).toContain("Authorization: Bearer <api-key>")
    expect(snippet(g, "other-acp")).toBe(`PILL_ROUTER_API_KEY='<api-key>' pill-router acp-stdio --url ${ORIGIN}`)
    expect(snippet(buildGuide("other", ctx()), "other-acp")).toBe(`pill-router acp-stdio --url ${ORIGIN}`)
    expect(JSON.parse(snippet(buildGuide("other", ctx()), "other-mcp"))).toEqual({ mcpServers: { "pill-router": { type: "http", url: `${ORIGIN}/mcp` } } })
    expect(JSON.parse(snippet(buildGuide("other", ctx({ transport: "stdio", mcp: "bearer_tokens" })), "other-mcp"))).toEqual({
      mcpServers: { "pill-router": { command: "pill-router", args: ["mcp-stdio", "--url", ORIGIN], env: { PILL_ROUTER_MCP_TOKEN: "<mcp-token>" } } },
    })
  })
})

describe("escaping", () => {
  const TRICKY = "my\"model$1`x'\\y z"
  const ODD_ORIGIN = "https://r.example.com/a b$`'"
  const tricky = (over: Partial<GuideContext> = {}) => ctx({ origin: ODD_ORIGIN, routes: [{ model: TRICKY }], ...over })

  test("shQuote leaves safe words bare and single-quotes the rest", () => {
    expect(shQuote("http://127.0.0.1:8317/mcp")).toBe("http://127.0.0.1:8317/mcp")
    expect(shQuote("pill-router")).toBe("pill-router")
    expect(shQuote("<api-key>")).toBe("'<api-key>'")
    expect(shQuote("it's")).toBe("'it'\\''s'")
    expect(shQuote("")).toBe("''")
    expect(shWords(shQuote(TRICKY))).toEqual([TRICKY])
  })

  test("tomlString escapes quotes, backslashes and control characters", () => {
    expect(tomlString(TRICKY)).toBe('"my\\"model$1`x\'\\\\y z"')
    expect(tomlString("a\x7fb\nc\u0001")).toBe('"a\\u007Fb\\nc\\u0001"')
    expect(tomlString("a\x7fb\nc\u0001")).not.toMatch(/[\u0000-\u0008\u000a-\u001f\u007f]/)
  })

  test("Codex config.toml keeps tricky route names and origins as one TOML string", () => {
    const toml = snippet(buildGuide("codex", tricky()), "codex-config")
    const value = (key: string) => JSON.parse(new RegExp(`^${key} = (.*)$`, "m").exec(toml)![1]!)
    expect(value("model")).toBe(TRICKY)
    expect(value("base_url")).toBe(`${ODD_ORIGIN}/v1`)
  })

  const shellSnippets = ["claude-code-env", "claude-code-mcp", "codex-env", "codex-mcp", "opencode-env", "opencode-mcp-env", "pi-env", "pi-mcp", "other-acp"]
  for (const transport of ["http", "stdio"] as McpTransport[])
    for (const auth of [{ api: "none", mcp: "none" }, { api: "api_keys", mcp: "bearer_tokens" }] as const)
      test(`shell snippets stay one word per value (${transport}, api=${auth.api})`, () => {
        const ids = new Set(shellSnippets)
        const snippets = buildGuides(tricky({ transport, ...auth })).flatMap((g) => g.groups.flatMap((x) => x.snippets)).filter((s) => ids.has(s.id))
        expect(snippets.length).toBeGreaterThan(4)
        for (const sn of snippets) for (const line of sn.code.split("\n")) expect(() => shWords(line), `${sn.id}: ${line}`).not.toThrow()
      })

  test("tricky values come back exactly from a shell parse", () => {
    const env = snippet(buildGuide("claude", tricky({ api: "api_keys" })), "claude-code-env").split("\n").map(shWords)
    expect(env).toEqual([
      ["export", `ANTHROPIC_BASE_URL=${ODD_ORIGIN}`],
      ["export", "ANTHROPIC_AUTH_TOKEN=<api-key>"],
      ["export", `ANTHROPIC_MODEL=${TRICKY}`],
      ["export", `ANTHROPIC_DEFAULT_HAIKU_MODEL=${TRICKY}`],
    ])
    expect(shWords(snippet(buildGuide("claude", tricky({ mcp: "bearer_tokens" })), "claude-code-mcp"))).toEqual([
      "claude", "mcp", "add", "-s", "user", "--transport", "http", "pill-router", `${ODD_ORIGIN}/mcp`, "--header", "Authorization: Bearer <mcp-token>",
    ])
    expect(shWords(snippet(buildGuide("codex", tricky({ transport: "stdio", mcp: "bearer_tokens" })), "codex-mcp"))).toEqual([
      "codex", "mcp", "add", "pill-router", "--env", "PILL_ROUTER_MCP_TOKEN=<mcp-token>", "--", "pill-router", "mcp-stdio", "--url", ODD_ORIGIN,
    ])
    expect(shWords(snippet(buildGuide("other", tricky({ api: "api_keys" })), "other-acp"))).toEqual([
      "PILL_ROUTER_API_KEY=<api-key>", "pill-router", "acp-stdio", "--url", ODD_ORIGIN,
    ])
    const target = (jsonBodies(snippet(buildGuide("pill", tricky({ mcp: "bearer_tokens" })), "pill-mcp"))[0] as { servers: Array<{ target: string }> }).servers[0]!.target
    expect(shWords(target)).toEqual(["pill-router", "mcp-stdio", "--url", ODD_ORIGIN, "--token", "<mcp-token>"])
  })

  test("JSON snippets carry tricky values intact", () => {
    for (const g of buildGuides(tricky({ api: "api_keys", mcp: "bearer_tokens" })))
      for (const sn of g.groups.flatMap((x) => x.snippets)) expect(() => jsonBodies(sn.code), sn.id).not.toThrow()
    const [account] = jsonBodies(snippet(buildGuide("pill", tricky()), "pill-account")) as Array<{ models: Record<string, string> }>
    expect(account!.models).toEqual({ [TRICKY]: TRICKY })
  })
})
