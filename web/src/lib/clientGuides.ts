import type { AuthSettings } from "../api/types"

export type ClientId = "claude" | "codex" | "antigravity" | "opencode" | "pi" | "t3code" | "pill" | "other"
export type McpTransport = "http" | "stdio"
export type Platform = "mac" | "windows" | "linux"
export type ModelFamily = "openai" | "anthropic"

export interface RouteLike {
  model: string
  image_generation?: boolean
}

export interface GuideContext {
  origin: string
  api: AuthSettings["api"]
  mcp: AuthSettings["mcp"]
  transport: McpTransport
  routes?: RouteLike[] | null
  platform?: Platform
}

export interface Snippet {
  id: string
  /** Names the snippet for its Copy button, e.g. "Codex config.toml". */
  label: string
  /** A file path or a settings location, shown above the code. */
  where?: string
  code: string
}

export type NotePart = string | { to: string; text: string }

export interface GuideGroup {
  title: string
  snippets: Snippet[]
  note?: NotePart[]
}

export interface ClientGuide {
  id: ClientId
  name: string
  groups: GuideGroup[]
}

export const DEFAULT_ORIGIN = "http://127.0.0.1:8317"
export const FALLBACK_MODEL: Record<ModelFamily, string> = { openai: "gpt-5.4", anthropic: "claude-sonnet-4-6" }
export const API_KEY_PLACEHOLDER = "<api-key>"
export const MCP_TOKEN_PLACEHOLDER = "<mcp-token>"
export const NODE_PLACEHOLDER = "<node-id>"
/** Any non-empty key satisfies clients that insist on one while the data plane is open. */
export const OPEN_KEY = "pill-router"
/** Coding CLIs send tools; subscription accounts behind their app reject them over `/v1/*`. */
export const TOOLS_NOTE: NotePart[] = [
  "Tool calls over HTTP need an API tier, or ",
  { to: "/accounts", text: "HTTP OAuth" },
  " on a Claude Code, Codex or Grok account.",
]
/** Codex declares its own tools in a shape only the OpenAI Responses wire keeps. */
export const CODEX_TOOLS_NOTE: NotePart[] = [
  "Codex's own tools need an OpenAI Responses API tier, or ",
  { to: "/accounts", text: "HTTP OAuth" },
  " on a Codex account.",
]

export const CLIENT_ORDER: ReadonlyArray<{ id: ClientId; name: string }> = [
  { id: "claude", name: "Claude" },
  { id: "codex", name: "Codex" },
  { id: "antigravity", name: "Antigravity" },
  { id: "opencode", name: "OpenCode" },
  { id: "pi", name: "pi" },
  { id: "t3code", name: "t3code" },
  { id: "pill", name: "pill" },
  { id: "other", name: "Other" },
]

const FAMILY_PATTERN: Record<ModelFamily, RegExp> = {
  openai: /(?:^|\/)(gpt|o\d|codex)/i,
  anthropic: /(?:^|\/)claude/i,
}

/** A routed model to show in examples: the first of the client's family, else the first text route, else a fallback. */
export function exampleModel(routes: RouteLike[] | null | undefined, family: ModelFamily): string {
  const text = (routes ?? []).filter((r) => !r.image_generation && r.model.trim()).map((r) => r.model)
  return text.find((m) => FAMILY_PATTERN[family].test(m)) ?? text[0] ?? FALLBACK_MODEL[family]
}

export function detectPlatform(userAgent: string): Platform {
  if (/windows/i.test(userAgent)) return "windows"
  if (/android/i.test(userAgent)) return "mac"
  if (/linux|x11|cros/i.test(userAgent)) return "linux"
  return "mac"
}

export function claudeDesktopConfigPath(platform: Platform): string {
  if (platform === "windows") return "%APPDATA%\\Claude\\claude_desktop_config.json"
  if (platform === "linux") return "~/.config/Claude/claude_desktop_config.json"
  return "~/Library/Application Support/Claude/claude_desktop_config.json"
}

/** `window.location.origin`, or the router's default address when there is none. */
export function liveOrigin(): string {
  if (typeof window === "undefined") return DEFAULT_ORIGIN
  const o = window.location.origin
  return o && o !== "null" ? o.replace(/\/+$/, "") : DEFAULT_ORIGIN
}

const json = (v: unknown) => JSON.stringify(v, null, 2)

/** A POSIX shell word: as-is when it holds only safe characters, else single-quoted so nothing expands. */
export function shQuote(s: string): string {
  return /^[A-Za-z0-9_@%+=:,./-]+$/.test(s) ? s : `'${s.replace(/'/g, "'\\''")}'`
}

/** A TOML basic string. JSON's escapes are valid TOML; DEL is the one control character JSON leaves bare. */
export function tomlString(s: string): string {
  return JSON.stringify(s).replace(/\x7f/g, "\\u007F")
}

const shArgs = (args: string[]) => args.map(shQuote).join(" ")
const lines = (...ls: Array<string | false | null | undefined>) => ls.filter((l): l is string => typeof l === "string").join("\n")

interface Parts {
  origin: string
  apiOn: boolean
  mcpOn: boolean
  http: boolean
  apiKey: string
  gpt: string
  claude: string
  stdioArgs: string[]
}

function parts(ctx: GuideContext): Parts {
  const origin = ctx.origin.replace(/\/+$/, "") || DEFAULT_ORIGIN
  const apiOn = ctx.api !== "none"
  return {
    origin,
    apiOn,
    mcpOn: ctx.mcp !== "none",
    http: ctx.transport === "http",
    apiKey: apiOn ? API_KEY_PLACEHOLDER : OPEN_KEY,
    gpt: exampleModel(ctx.routes, "openai"),
    claude: exampleModel(ctx.routes, "anthropic"),
    stdioArgs: ["mcp-stdio", "--url", origin],
  }
}

const exportVar = (name: string, value: string) => `export ${name}=${shQuote(value)}`
const envArg = (name: string, value: string) => `${name}=${shQuote(value)}`
const exportMcpToken = exportVar("PILL_ROUTER_MCP_TOKEN", MCP_TOKEN_PLACEHOLDER)

function claude(p: Parts, platform: Platform): ClientGuide {
  const mcpCmd = p.http
    ? `claude mcp add -s user --transport http pill-router ${shQuote(`${p.origin}/mcp`)}${p.mcpOn ? ` --header ${shQuote(`Authorization: Bearer ${MCP_TOKEN_PLACEHOLDER}`)}` : ""}`
    : `claude mcp add -s user pill-router${p.mcpOn ? ` -e ${envArg("PILL_ROUTER_MCP_TOKEN", MCP_TOKEN_PLACEHOLDER)}` : ""} -- pill-router ${shArgs(p.stdioArgs)}`
  const desktop = {
    mcpServers: {
      "pill-router": {
        command: "pill-router",
        args: p.stdioArgs,
        ...(p.mcpOn ? { env: { PILL_ROUTER_MCP_TOKEN: MCP_TOKEN_PLACEHOLDER } } : {}),
      },
    },
  }
  return {
    id: "claude",
    name: "Claude",
    groups: [
      {
        title: "Models",
        snippets: [
          {
            id: "claude-code-env",
            label: "Claude Code environment",
            code: lines(
              exportVar("ANTHROPIC_BASE_URL", p.origin),
              exportVar("ANTHROPIC_AUTH_TOKEN", p.apiKey),
              exportVar("ANTHROPIC_MODEL", p.claude),
              exportVar("ANTHROPIC_DEFAULT_HAIKU_MODEL", p.claude)
            ),
          },
        ],
        note: TOOLS_NOTE,
      },
      {
        title: "MCP",
        snippets: [
          { id: "claude-code-mcp", label: "Claude Code MCP command", code: mcpCmd },
          { id: "claude-desktop-mcp", label: "Claude Desktop config", where: claudeDesktopConfigPath(platform), code: json(desktop) },
        ],
      },
    ],
  }
}

function codex(p: Parts): ClientGuide {
  const toml = lines(
    `model_provider = "pill-router"`,
    `model = ${tomlString(p.gpt)}`,
    "",
    "[model_providers.pill-router]",
    `name = "pill-router"`,
    `base_url = ${tomlString(`${p.origin}/v1`)}`,
    `env_key = "PILL_ROUTER_API_KEY"`,
    `wire_api = "responses"`
  )
  const mcp = p.http
    ? p.mcpOn
      ? lines(exportMcpToken, `codex mcp add pill-router --url ${shQuote(`${p.origin}/mcp`)} --bearer-token-env-var PILL_ROUTER_MCP_TOKEN`)
      : `codex mcp add pill-router --url ${shQuote(`${p.origin}/mcp`)}`
    : `codex mcp add pill-router${p.mcpOn ? ` --env ${envArg("PILL_ROUTER_MCP_TOKEN", MCP_TOKEN_PLACEHOLDER)}` : ""} -- pill-router ${shArgs(p.stdioArgs)}`
  return {
    id: "codex",
    name: "Codex",
    groups: [
      {
        title: "Models",
        snippets: [
          { id: "codex-config", label: "Codex config.toml", where: "~/.codex/config.toml", code: toml },
          { id: "codex-env", label: "Codex API key", code: exportVar("PILL_ROUTER_API_KEY", p.apiKey) },
        ],
        note: CODEX_TOOLS_NOTE,
      },
      { title: "MCP", snippets: [{ id: "codex-mcp", label: "Codex MCP command", code: mcp }] },
    ],
  }
}

function antigravity(p: Parts): ClientGuide {
  const server = p.http
    ? { serverUrl: `${p.origin}/mcp`, ...(p.mcpOn ? { headers: { Authorization: `Bearer ${MCP_TOKEN_PLACEHOLDER}` } } : {}) }
    : { command: "pill-router", args: p.stdioArgs, ...(p.mcpOn ? { env: { PILL_ROUTER_MCP_TOKEN: MCP_TOKEN_PLACEHOLDER } } : {}) }
  return {
    id: "antigravity",
    name: "Antigravity",
    groups: [
      {
        title: "Models",
        snippets: [],
        note: [
          "Antigravity can't use a custom OpenAI or Anthropic endpoint. Add Antigravity accounts under ",
          { to: "/accounts", text: "Accounts" },
          " to use its models elsewhere.",
        ],
      },
      {
        title: "MCP",
        snippets: [
          {
            id: "antigravity-mcp",
            label: "Antigravity mcp_config.json",
            where: "~/.gemini/config/mcp_config.json",
            code: json({ mcpServers: { "pill-router": server } }),
          },
        ],
      },
    ],
  }
}

function opencode(p: Parts): ClientGuide {
  const models = {
    $schema: "https://opencode.ai/config.json",
    provider: {
      "pill-router": {
        npm: "@ai-sdk/openai-compatible",
        name: "pill-router",
        options: { baseURL: `${p.origin}/v1`, apiKey: p.apiOn ? "{env:PILL_ROUTER_API_KEY}" : OPEN_KEY },
        models: { [p.gpt]: { name: p.gpt } },
      },
    },
  }
  const server = p.http
    ? { type: "remote", url: `${p.origin}/mcp`, ...(p.mcpOn ? { headers: { Authorization: "Bearer {env:PILL_ROUTER_MCP_TOKEN}" } } : {}) }
    : {
        type: "local",
        command: ["pill-router", ...p.stdioArgs],
        ...(p.mcpOn ? { environment: { PILL_ROUTER_MCP_TOKEN: "{env:PILL_ROUTER_MCP_TOKEN}" } } : {}),
      }
  const where = "~/.config/opencode/opencode.json"
  return {
    id: "opencode",
    name: "OpenCode",
    groups: [
      {
        title: "Models",
        snippets: [
          { id: "opencode-models", label: "OpenCode provider", where, code: json(models) },
          ...(p.apiOn ? [{ id: "opencode-env", label: "OpenCode API key", code: exportVar("PILL_ROUTER_API_KEY", API_KEY_PLACEHOLDER) }] : []),
        ],
        note: TOOLS_NOTE,
      },
      {
        title: "MCP",
        snippets: [
          { id: "opencode-mcp", label: "OpenCode MCP server", where, code: json({ mcp: { "pill-router": server } }) },
          ...(p.mcpOn ? [{ id: "opencode-mcp-env", label: "OpenCode MCP token", code: exportMcpToken }] : []),
        ],
      },
    ],
  }
}

function pi(p: Parts): ClientGuide {
  const models = {
    providers: {
      "pill-router": {
        baseUrl: `${p.origin}/v1`,
        api: "openai-responses",
        apiKey: p.apiOn ? "$PILL_ROUTER_API_KEY" : OPEN_KEY,
        models: [{ id: p.gpt }],
      },
    },
  }
  const mcp = p.http
    ? p.mcpOn
      ? lines(exportMcpToken, `pi mcp add pill-router --url ${shQuote(`${p.origin}/mcp`)} --bearer-token-env-var PILL_ROUTER_MCP_TOKEN`)
      : `pi mcp add pill-router --url ${shQuote(`${p.origin}/mcp`)}`
    : `pi mcp add pill-router${p.mcpOn ? ` --env ${envArg("PILL_ROUTER_MCP_TOKEN", MCP_TOKEN_PLACEHOLDER)}` : ""} -- pill-router ${shArgs(p.stdioArgs)}`
  return {
    id: "pi",
    name: "pi",
    groups: [
      {
        title: "Models",
        snippets: [
          { id: "pi-models", label: "pi models.json", where: "~/.pi/agent/models.json", code: json(models) },
          ...(p.apiOn ? [{ id: "pi-env", label: "pi API key", code: exportVar("PILL_ROUTER_API_KEY", API_KEY_PLACEHOLDER) }] : []),
        ],
        note: TOOLS_NOTE,
      },
      { title: "MCP", snippets: [{ id: "pi-mcp", label: "pi MCP command", code: mcp }] },
    ],
  }
}

const T3CODE_SETTINGS = "~/.t3/userdata/settings.json"

function t3code(p: Parts): ClientGuide {
  const transport = p.http
    ? {
        type: "http",
        url: `${p.origin}/mcp`,
        ...(p.mcpOn ? { headers: [{ name: "Authorization", value: `Bearer ${MCP_TOKEN_PLACEHOLDER}`, sensitive: true }] } : {}),
      }
    : {
        type: "stdio",
        command: "pill-router",
        args: p.stdioArgs,
        ...(p.mcpOn ? { env: [{ name: "PILL_ROUTER_MCP_TOKEN", value: MCP_TOKEN_PLACEHOLDER, sensitive: true }] } : {}),
      }
  const generator = {
    textGenerators: {
      "pill-router": { kind: "openaiCompatible", label: "pill-router", baseUrl: `${p.origin}/v1`, apiKey: p.apiKey },
    },
  }
  return {
    id: "t3code",
    name: "t3code",
    groups: [
      {
        title: "Models",
        snippets: [
          {
            id: "t3code-claude-env",
            label: "t3code Claude environment",
            where: "Settings → Providers → Claude → Environment",
            code: lines(`ANTHROPIC_BASE_URL=${p.origin}`, `ANTHROPIC_AUTH_TOKEN=${p.apiKey}`),
          },
          { id: "t3code-text-generator", label: "t3code text generator", where: T3CODE_SETTINGS, code: json(generator) },
        ],
        note: ["Codex, OpenCode and pi instances read their own CLI configs."],
      },
      {
        title: "MCP",
        snippets: [
          {
            id: "t3code-mcp",
            label: "t3code MCP server",
            where: T3CODE_SETTINGS,
            code: json({ mcpServers: { "pill-router": { enabled: true, transport } } }),
          },
        ],
      },
    ],
  }
}

/** `pill-hub cmd <command> '<json>'`, the JSON pretty-printed inside single quotes. */
function pillHub(command: string, body: unknown): string {
  return `pill-hub cmd ${command} '${json(body).replace(/'/g, "'\\''")}'`
}

function pill(p: Parts): ClientGuide {
  const account = {
    name: "pill-router",
    provider: "pill-router",
    kind: "key",
    format: "responses",
    address: p.origin,
    key: p.apiKey,
    models: { [p.gpt]: p.gpt },
  }
  const target =
    p.http && !p.mcpOn
      ? `${p.origin}/mcp`
      : `pill-router ${shArgs(p.stdioArgs)}${p.mcpOn ? ` --token ${shQuote(MCP_TOKEN_PLACEHOLDER)}` : ""}`
  return {
    id: "pill",
    name: "pill",
    groups: [
      { title: "Models", snippets: [{ id: "pill-account", label: "pill account", code: pillHub("account.add", account) }] },
      {
        title: "MCP",
        snippets: [
          {
            id: "pill-mcp",
            label: "pill node MCP servers",
            code: pillHub("node.set_mcp_servers", { node: NODE_PLACEHOLDER, servers: [{ name: "pill-router", target, on: true }] }),
          },
        ],
        note: ["This replaces the node's whole server list, so include its current servers."],
      },
    ],
  }
}

function other(p: Parts): ClientGuide {
  const endpoints = lines(
    `OpenAI Responses     ${p.origin}/v1/responses`,
    `Chat Completions     ${p.origin}/v1/chat/completions`,
    `Anthropic Messages   ${p.origin}/v1/messages`,
    p.apiOn && "",
    p.apiOn && `Authorization: Bearer ${API_KEY_PLACEHOLDER}`
  )
  const acp = p.apiOn
    ? `${envArg("PILL_ROUTER_API_KEY", API_KEY_PLACEHOLDER)} pill-router acp-stdio --url ${shQuote(p.origin)}`
    : `pill-router acp-stdio --url ${shQuote(p.origin)}`
  const server = p.http
    ? { type: "http", url: `${p.origin}/mcp`, ...(p.mcpOn ? { headers: { Authorization: `Bearer ${MCP_TOKEN_PLACEHOLDER}` } } : {}) }
    : { command: "pill-router", args: p.stdioArgs, ...(p.mcpOn ? { env: { PILL_ROUTER_MCP_TOKEN: MCP_TOKEN_PLACEHOLDER } } : {}) }
  return {
    id: "other",
    name: "Other",
    groups: [
      { title: "HTTP", snippets: [{ id: "other-http", label: "HTTP endpoints", code: endpoints }] },
      { title: "Editor agents", snippets: [{ id: "other-acp", label: "Editor agent command", code: acp }] },
      {
        title: "MCP",
        snippets: [{ id: "other-mcp", label: p.http ? "Streamable HTTP config" : "Local stdio config", code: json({ mcpServers: { "pill-router": server } }) }],
      },
    ],
  }
}

export function buildGuides(ctx: GuideContext): ClientGuide[] {
  const p = parts(ctx)
  const platform = ctx.platform ?? "mac"
  return [claude(p, platform), codex(p), antigravity(p), opencode(p), pi(p), t3code(p), pill(p), other(p)]
}

export function buildGuide(id: ClientId, ctx: GuideContext): ClientGuide {
  return buildGuides(ctx).find((g) => g.id === id)!
}
