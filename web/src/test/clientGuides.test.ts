import { describe, expect, test } from "vitest"
import {
  API_KEY_PLACEHOLDER,
  CLIENT_ORDER,
  FALLBACK_MODEL,
  MCP_TOKEN_PLACEHOLDER,
  OPEN_KEY,
  buildGuide,
  buildGuides,
  claudeDesktopConfigPath,
  detectPlatform,
  exampleModel,
  type ClientGuide,
  type GuideContext,
  type McpTransport,
} from "../lib/clientGuides"

const ORIGIN = "http://127.0.0.1:8317"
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
        const models = g.id === "other" ? code(g, "HTTP") + code(g, "ACP") : code(g, "Models")
        if (g.id === "antigravity") {
          expect(group(g, "Models")!.snippets).toHaveLength(0)
          expect(group(g, "Models")!.note).toBeTruthy()
        } else if (s.api === "api_keys") {
          expect(models, `${g.id} models carry the key`).toMatch(/<api-key>|PILL_ROUTER_API_KEY/)
        }
        if (s.api === "none") expect(all(g), `${g.id} asks for no key while open`).not.toContain(API_KEY_PLACEHOLDER)
        for (const sn of g.groups.flatMap((x) => x.snippets)) {
          expect(sn.code.trim(), `${sn.id} is empty`).not.toBe("")
          expect(sn.label.trim(), `${sn.id} has no label`).not.toBe("")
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
  test("Claude Code reads the router through its env vars", () => {
    const open = buildGuide("claude", ctx({ routes: [{ model: "claude-opus-5-5" }] }))
    expect(snippet(open, "claude-code-env")).toBe(
      [`export ANTHROPIC_BASE_URL="${ORIGIN}"`, `export ANTHROPIC_AUTH_TOKEN="${OPEN_KEY}"`, `export ANTHROPIC_MODEL="claude-opus-5-5"`].join("\n")
    )
    expect(snippet(buildGuide("claude", ctx({ api: "api_keys" })), "claude-code-env")).toContain(`ANTHROPIC_AUTH_TOKEN="<api-key>"`)
  })
  test("MCP over HTTP adds the bearer header only when protected", () => {
    expect(snippet(buildGuide("claude", ctx()), "claude-code-mcp")).toBe(`claude mcp add --transport http pill-router ${ORIGIN}/mcp`)
    expect(snippet(buildGuide("claude", ctx({ mcp: "bearer_tokens" })), "claude-code-mcp")).toBe(
      `claude mcp add --transport http pill-router ${ORIGIN}/mcp --header "Authorization: Bearer <mcp-token>"`
    )
  })
  test("stdio puts -e after the name, so the variadic flag can't swallow it", () => {
    expect(snippet(buildGuide("claude", ctx({ transport: "stdio" })), "claude-code-mcp")).toBe(
      `claude mcp add pill-router -- pill-router mcp-stdio --url ${ORIGIN}`
    )
    expect(snippet(buildGuide("claude", ctx({ transport: "stdio", mcp: "bearer_tokens" })), "claude-code-mcp")).toBe(
      `claude mcp add pill-router -e PILL_ROUTER_MCP_TOKEN="<mcp-token>" -- pill-router mcp-stdio --url ${ORIGIN}`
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
    expect(snippet(g, "codex-env")).toBe(`export PILL_ROUTER_API_KEY="${OPEN_KEY}"`)
    expect(snippet(buildGuide("codex", ctx({ api: "api_keys" })), "codex-env")).toBe(`export PILL_ROUTER_API_KEY="<api-key>"`)
  })
  test("MCP uses --bearer-token-env-var over HTTP and --env over stdio", () => {
    expect(snippet(buildGuide("codex", ctx()), "codex-mcp")).toBe(`codex mcp add pill-router --url ${ORIGIN}/mcp`)
    expect(snippet(buildGuide("codex", ctx({ mcp: "bearer_tokens" })), "codex-mcp")).toBe(
      `export PILL_ROUTER_MCP_TOKEN="<mcp-token>"\ncodex mcp add pill-router --url ${ORIGIN}/mcp --bearer-token-env-var PILL_ROUTER_MCP_TOKEN`
    )
    expect(snippet(buildGuide("codex", ctx({ mcp: "bearer_tokens", transport: "stdio" })), "codex-mcp")).toBe(
      `codex mcp add pill-router --env PILL_ROUTER_MCP_TOKEN="<mcp-token>" -- pill-router mcp-stdio --url ${ORIGIN}`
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
    expect(snippet(prot, "opencode-env")).toBe(`export PILL_ROUTER_API_KEY="<api-key>"`)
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
  test("settings.json shapes match t3code's schema", () => {
    const g = buildGuide("t3code", ctx({ api: "api_keys", mcp: "bearer_tokens" }))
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
  test("open MCP over HTTP targets /mcp; protected MCP runs mcp-stdio with the token", () => {
    const target = (c: GuideContext) => (jsonBodies(snippet(buildGuide("pill", c), "pill-mcp"))[0] as { servers: Array<{ target: string }> }).servers[0]!.target
    expect(target(ctx())).toBe(`${ORIGIN}/mcp`)
    expect(target(ctx({ mcp: "bearer_tokens" }))).toBe(`pill-router mcp-stdio --url ${ORIGIN} --token <mcp-token>`)
    expect(target(ctx({ transport: "stdio" }))).toBe(`pill-router mcp-stdio --url ${ORIGIN}`)
    expect(group(buildGuide("pill", ctx()), "MCP")!.note!.join("")).toMatch(/whole server list/)
  })
})

describe("Other", () => {
  test("lists the HTTP endpoints, ACP and the generic MCP configs", () => {
    const g = buildGuide("other", ctx({ api: "api_keys" }))
    const http = snippet(g, "other-http")
    for (const p of ["/v1/responses", "/v1/chat/completions", "/v1/messages"]) expect(http).toContain(`${ORIGIN}${p}`)
    expect(http).toContain("Authorization: Bearer <api-key>")
    expect(snippet(g, "other-acp")).toBe(`PILL_ROUTER_API_KEY="<api-key>" pill-router acp-stdio --url ${ORIGIN}`)
    expect(snippet(buildGuide("other", ctx()), "other-acp")).toBe(`pill-router acp-stdio --url ${ORIGIN}`)
    expect(JSON.parse(snippet(buildGuide("other", ctx()), "other-mcp"))).toEqual({ mcpServers: { "pill-router": { type: "http", url: `${ORIGIN}/mcp` } } })
    expect(JSON.parse(snippet(buildGuide("other", ctx({ transport: "stdio", mcp: "bearer_tokens" })), "other-mcp"))).toEqual({
      mcpServers: { "pill-router": { command: "pill-router", args: ["mcp-stdio", "--url", ORIGIN], env: { PILL_ROUTER_MCP_TOKEN: "<mcp-token>" } } },
    })
  })
})
