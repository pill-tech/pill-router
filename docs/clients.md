# Connecting clients

Every example uses the router's default address, `http://127.0.0.1:8317`. Replace it with your
router's origin. The portal's **Access → Connect a client** section shows the same snippets with
your origin, your auth settings and one of your routed models already filled in.

- [At a glance](#at-a-glance)
- [Auth: open or protected](#auth-open-or-protected)
- [Claude Code and Claude Desktop](#claude)
- [Codex](#codex)
- [Antigravity](#antigravity)
- [OpenCode](#opencode)
- [pi](#pi)
- [t3code](#t3code)
- [pill](#pill)
- [Any other client](#other)

## At a glance

| Surface | Endpoint | Auth when protected |
| --- | --- | --- |
| OpenAI Responses | `http://127.0.0.1:8317/v1/responses` | API key |
| OpenAI Chat Completions | `http://127.0.0.1:8317/v1/chat/completions` | API key |
| Anthropic Messages | `http://127.0.0.1:8317/v1/messages` | API key |
| Capabilities | `http://127.0.0.1:8317/v1/capabilities` | API key |
| ACP over stdio | `pill-router acp-stdio --url http://127.0.0.1:8317` | API key (`--token` or `PILL_ROUTER_API_KEY`) |
| MCP, Streamable HTTP | `http://127.0.0.1:8317/mcp` | MCP token |
| MCP over stdio | `pill-router mcp-stdio --url http://127.0.0.1:8317` | MCP token (`--token` or `PILL_ROUTER_MCP_TOKEN`) |

OpenAI-style clients take `http://127.0.0.1:8317/v1` as their base URL. Anthropic SDK–based
clients (like Claude Code) take the bare origin `http://127.0.0.1:8317` and append `/v1/messages`;
some integrations (such as `@ai-sdk/anthropic` and t3code's Anthropic text generator) take `/v1`
instead.

pill-router resolves a request's model in this order:

1. a configured route, by exact name or alias;
2. a model one of your providers has listed (discovered models);
3. a wildcard rule. Built in, IDs starting with `gpt-`, `o1`, `o3`, `o4` or `codex-` go to Codex
   accounts, `claude-` to Claude Code, `gemini-` to Antigravity (image models excluded), `muse-`
   to Muse and `grok-` to Grok, each only when you have an enabled account of that provider. Prefixes match exactly,
   case included. Add your own rules under `[[catalog.wildcards]]`, or turn the built-in ones off
   with `catalog.wildcard_enabled = false`.

Any other ID gets `404`. A model ID routed by a wildcard that every account rejects also gets
`404`, and further requests for it get `404` straight away for `catalog.negative_cache_ttl_secs`
(5 minutes by default). Wildcard IDs may only use letters, digits and `. _ : @ + -`. `/v1/models`
lists configured and discovered models, never wildcards.

A model you removed from the list (its exact name is then in `catalog.removed_models`) also gets
`404`: neither a provider listing it nor a wildcard rule brings it back. A configured route or alias
of that name still works, and creating a route of that name takes it off the list of removed names.

**Tools over HTTP.** Subscription accounts serve through their official ACP harness by default,
and the harness runs its own tools (a Claude Code harness runs none for `/v1/*`). A `/v1/*`
request that carries client-side `tools` (coding CLIs send them by default) gets `400` when the
model has only ACP subscription tiers, or when its other targets can never run them: disabled, or
an API provider paused by a $0 spend cap (locked or not). While a target that can run them is
only out for now (locked, used up, or past a nonzero spend cap until it rolls over), the answer
is a `503` instead (**When no target can serve** below says when it says not to retry). For a
coding CLI over `/v1/*`, give the model an API provider tier, or turn on **HTTP OAuth**
(`http_oauth_enabled = true`) for a Claude Code, Codex or Grok account (Codex's own tools need more:
see **Codex · Models** below). A Claude Code account added by sign-in starts with it on, unless
the sign-in passes `http_oauth_enabled: false`. Antigravity and Muse are ACP-only: use them in
tool-using sessions through `pill-router acp-stdio`.

**Grok plans and tools.** A Grok account goes through the Grok CLI by default, without any tools, in
`acp-stdio` sessions too. For a coding CLI on Grok models, either add an xAI API key as an API
provider, or turn on HTTP OAuth for the account: all its `/v1/*` chats then go straight to xAI's plan
endpoint. **The risk is yours:** xAI hasn't said that apps like this one may do that, and it could
limit or suspend your account. With it on:

- OpenCode, pi and the Grok CLI work with their own tools, over Chat or Responses. Codex and Muse
  Code are not listed for it: their tools are untested there.
- Requests can hold text and images, but not an image by file id or one in system text. Other files,
  audio, hosted tools (web search), compaction and stored conversations are refused, or go to another
  tier of the model. Every request runs at standard speed.
- The Grok CLI must stay installed on the router's machine. It alone renews the sign-in.
- A request that fails goes to the next account or tier, never to the CLI instead.

**Company-managed computers.** If an administrator has installed a `managed-mcp.json` for Claude
Code on the router's computer (in `/etc/claude-code/` on Linux, or
`/Library/Application Support/ClaudeCode/` on macOS), a Claude Code harness cannot serve `/v1/*`
requests there, even if the file lists no servers. The harness runs without tools for `/v1/*`, and
Claude Code refuses to start that way next to this file. What you see:

- a request that nothing else can serve gets a `503` whose message ends in
  ``no harness could serve `<model>` (Internal error)``, and the next ones may get `no capacity`
  for a short while;
- the account check fails with `Internal error`.

`Internal error` can have other causes, so look for the file first. Native `/acp` sessions still
work. There are two ways out:

- **Move the file's MCP servers.** The administrator lists them under `managedMcpServers` in Claude
  Code's managed settings (`managed-settings.json`, in the same folder) and removes the file.
  Requests and account checks then work, still without those servers. Claude Code only accepts
  servers with an `https://` address there and ignores any other, such as one started by a command.
  Without the file, MCP servers set up elsewhere, such as in the account home, load again in native
  `/acp` sessions.
- **Turn on HTTP OAuth** for the account. Its requests then go to Anthropic without the harness.
  The account check still uses the harness and keeps failing, and so does a request that falls back
  to it after a bare `429` (next paragraph).

When Anthropic answers a Claude Code HTTP OAuth call with a bare `429` (`rate_limit_error`,
message `Error`) and the request has no client-side tools, the same account retries it through its
ACP harness instead of being locked. For the next 15 minutes, tool-less requests for that model on
that account go straight to the harness. If the request carries client-side tools (or another shape
the ACP harness cannot take over), the router skips the remaining Claude Code HTTP OAuth accounts
without locking them and still fails over to any configured API provider tier; when no non-OAuth
target can serve, it returns a non-retryable `400` (`x-pill-router-error: oauth_terse_429_unsupported`,
`x-should-retry: false`), or a `503` if a fallback provider is only temporarily unavailable
(with `Retry-After` and `retry-after-ms` when it is back within 5 minutes, told not to retry when
it is back only later). An API provider paused by a $0 spend cap counts as unavailable for good,
like a disabled one. A request the harness was asked to take and refused as invalid (an image `data:`
URL that is not base64, a file that cannot be fetched, too much media) is treated the same way, and
the `400` or `413` is then the harness path's own. A real quota rejection
still locks the account and fails over. If no harness is set up, or the harness also fails, the
usual lock and failover apply. Every `503` the router composes itself carries
`x-pill-router-error` (`no_capacity`, `session_limit`, `compaction_unsupported` or
`all_targets_failed`; the out-of-credit `503` names `upstream_credit_*`): a client or gateway
should read a `503` with that header as the router answering for this model, not as the router
being down.

<a id="when-no-target-can-serve"></a>

**When no target can serve.** The router's own `503` on a chat endpoint says whether to retry. A
target is an account or an API provider; the first row that applies wins:

| Pool state | Status | Headers | Message |
| --- | --- | --- | --- |
| Nothing comes back by itself (every target disabled, resting, broken or signed out) | `503` | no retry headers | unchanged |
| A target may be back at any moment (no known reset, or it failed without a lock) | `503` | no retry headers | unchanged |
| The first target back within 5 minutes | `503` | `Retry-After`, `retry-after-ms` | unchanged |
| Dry pool: every target that can come back does so at a known time, the first over 5 minutes away | `503` | `x-should-retry: false`, no `Retry-After` | names the time, e.g. ``no capacity for `<model>` until 2026-12-20T21:00:16Z`` |

Every row also carries `x-pill-router-error`: `no_capacity` when no target could take the request
now, `all_targets_failed` when every target the router tried failed (see above for the others).

A pool known to be dry for longer than 5 minutes tells any client or gateway not to retry, and when
capacity returns. The Anthropic and OpenAI SDKs' built-in retry stops on `x-should-retry: false`
and shows the message. To an Anthropic client (`/v1/messages`) this `503`'s error type is
`api_error`, not `overloaded_error`: Claude Code retries any `overloaded_error` whatever the header
says, but stops on this one. Other clients with their own retry logic may still retry. Web search
(`/v1/alpha/search`) keeps its `503` without `x-should-retry`. The named time is the earliest the
router knows of: capacity can come back sooner, when a probe heals a broken account or a quota poll
lifts a lock early.

The same state is on the model listings, so a gateway or hub need not send a request to learn it.
`GET /v1/capabilities` (each `models[]` entry) and `GET /v1/models` (each `data[].health`) carry
`dry` and `available_at` for every model:

```json
{"id": "claude-opus-5-5", "available": false, "dry": true, "available_at": "2026-12-21T02:00:00Z"}
```

`dry` is true exactly when a plain chat request to the model would get the dry-pool `503` above,
and `available_at` is the time that `503` names. Otherwise `dry` is false and `available_at` is
`null`: something can serve now, a target may be back at any moment, nothing comes back by itself,
the first one is back within 5 minutes (follow `Retry-After` then), or the request would get
another answer (an upstream out of credit, or subscriptions refused). Image generation models are
`dry` the same way; `/v1/images/generations` itself keeps its plain `503` (`x-pill-router-error`
and a `Retry-After` at most, never `x-should-retry: false`) while they are. While a model is
`dry`, hold new turns for it and park running ones until
`available_at` rather than retrying every minute, then try again (capacity can come back sooner,
so a gateway may also re-read the listing).

When every target failed, the `503` message (``every target failed; last error: …``, on chat and
image endpoints, and the out-of-credit ``… Last error: …``) ends with the last error, with
`[redacted]` in place of:

- the configured account, provider and model names, and the hosts (and named paths) of the
  configured base URLs;
- email addresses and `acct:`/`api:` target keys;
- upstream ids: `org-`, `proj_`, `user_` and `req_` followed by 16 or more letters and digits;
  Google project numbers after `project_number:` or `projects/`; any digits after `project=`; 6 or
  more digits after `project ` or `project #`; and a Google Cloud project id (6 to 30 lowercase
  letters, digits and `-`, starting with a letter, with a digit or `-` in it) after `projects/`,
  `project=`, `project ` or `project #`. The word `project` must stand alone (`myproject=123` is
  kept). A number after the word `project`, and a Google Cloud project id, is cut only where no
  letter, digit, `-` or `_` follows it; the digits after `project_number:` or `projects/` are cut
  up to the first other character;
- local paths starting `/home/`, `/Users/`, `/root/`, `/tmp/`, `/var/`, `/private/` or `/Volumes/`
  (also after `file://`).

Prefixes match ASCII case aside. The model you asked for (2 characters to 256 bytes) is left as you
sent it, unless a cut starting at the same place is as long or longer (a configured name, email
address, target key, upstream id or local path, such as `gpt-5.2@relay.example.org`), any cut that
starts inside it runs past its end (a configured name, email address, target key, upstream id or
local path), or the out-of-credit `503`'s 240-character cut falls on it. A word counts as the model
when it is the model once punctuation at its ends is trimmed: one with more glued on
(`<model>-Основной`) is judged like any other word. A key, `Bearer` token or `key=` value that
holds the model and more is still cut whole. The out-of-credit `503` says "a provider" where it
would name the one that ran out. Web search failures carry no upstream text. The error log keeps
all of it whole, except an image request's tail that is only a skip reason
(``provider `[redacted]` skipped: …``): no error-log row holds that one, so the router's operator
log keeps it (credentials redacted, on one line).

| Client | Models | MCP |
| --- | --- | --- |
| [Claude Code](#claude-code-models) | `ANTHROPIC_BASE_URL` | `claude mcp add` |
| [Claude Desktop](#claude-desktop-mcp) | — | `claude_desktop_config.json` |
| [Codex](#codex) | `~/.codex/config.toml` | `codex mcp add` |
| [Antigravity](#antigravity) | Not supported; add Antigravity accounts to the router instead | `mcp_config.json` |
| [OpenCode](#opencode) | `opencode.json` | `opencode.json` |
| [pi](#pi) | `~/.pi/agent/models.json` | `pi mcp add` |
| [t3code](#t3code) | Settings → Providers | `~/.t3/userdata/settings.json` |
| [pill](#pill) | `pill-hub cmd account.add` | `pill-hub cmd node.set_mcp_servers` |

## Auth: open or protected

The data plane (`/v1/*`, `/acp`) and MCP (`/mcp`) are switched separately under **Access** in the
portal.

- **Data plane open.** No key is checked. Clients that refuse to start without one accept any
  non-empty value; the examples use `pill-router`.
- **Data plane protected.** Create a key under **Access → API keys** and send it as
  `Authorization: Bearer <api-key>`, `x-api-key: <api-key>` or `x-goog-api-key: <api-key>`.
- **MCP open.** No token is checked. Leave out every header, `env` entry and token flag below.
- **MCP protected.** Create a token under **Access → MCP tokens** and send it as
  `Authorization: Bearer <mcp-token>`. With **Accept API keys** on, a data-plane key works too.
  `pill-router mcp-stdio` sends it for you from `--token` or `PILL_ROUTER_MCP_TOKEN`.

Shell examples are labelled `# open` and `# protected`. JSON examples show the protected form;
leave out the header, `env` entry or key named under each one when that surface is open.

Clients read `PILL_ROUTER_API_KEY` and `PILL_ROUTER_MCP_TOKEN` from the environment they start in.
Put the `export` lines in your shell profile (`~/.zshrc`, `~/.bashrc`) so later sessions see them.

<a id="claude"></a>

## Claude Code and Claude Desktop

<a id="claude-code-models"></a>

### Claude Code: models

Claude Code speaks Anthropic Messages, so it takes the bare origin:

```bash
export ANTHROPIC_BASE_URL=http://127.0.0.1:8317
export ANTHROPIC_AUTH_TOKEN='<api-key>'                    # any non-empty value, e.g. pill-router, when open
export ANTHROPIC_MODEL=claude-sonnet-4-6                   # a model or alias the router routes
export ANTHROPIC_DEFAULT_HAIKU_MODEL=claude-sonnet-4-6     # for background and subagent calls
```

Claude Code sends its own model IDs, Haiku for background work included. Set both variables to
routed models, or add routes or aliases matching the IDs it sends. With a Claude Code account
enabled, other `claude-` IDs go to it through the built-in wildcard rule; any ID nothing routes
gets `404`.

To keep it for every session, put the same variables in `~/.claude/settings.json`. Its `env`
block wins over shell `export`s, so change values there once it is set:

```json
{
  "env": {
    "ANTHROPIC_BASE_URL": "http://127.0.0.1:8317",
    "ANTHROPIC_AUTH_TOKEN": "<api-key>",
    "ANTHROPIC_MODEL": "claude-sonnet-4-6",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "claude-sonnet-4-6"
  }
}
```

Claude Code's ordinary turns fail over to any routed model, but its WebSearch sub-requests and
sessions with the advisor enabled carry Anthropic-only tools: they reach only a Claude Code account
signed in with HTTP OAuth or an Anthropic API provider on the model's route. A route with neither
answers `400` `unsupported_input_modality` (or the no-capacity error when those targets are busy, or
`400` `input_modality_disabled` when they are [switched off](#capabilities)), never a GPT or Gemini
answer without the tools.

### Claude Code: MCP

Streamable HTTP:

```bash
# open
claude mcp add -s user --transport http pill-router http://127.0.0.1:8317/mcp

# protected
claude mcp add -s user --transport http pill-router http://127.0.0.1:8317/mcp --header 'Authorization: Bearer <mcp-token>'
```

Local stdio:

```bash
# open
claude mcp add -s user pill-router -- pill-router mcp-stdio --url http://127.0.0.1:8317

# protected
claude mcp add -s user pill-router -e PILL_ROUTER_MCP_TOKEN='<mcp-token>' -- pill-router mcp-stdio --url http://127.0.0.1:8317
```

`-s user` registers the server for every project; without it, it is scoped to the current one.
`-e` takes several values, so it goes after the server name and before `--`.

<a id="claude-desktop-mcp"></a>

### Claude Desktop: MCP

| OS | Config file |
| --- | --- |
| macOS | `~/Library/Application Support/Claude/claude_desktop_config.json` |
| Windows | `%APPDATA%\Claude\claude_desktop_config.json` |
| Linux | `~/.config/Claude/claude_desktop_config.json` |

```json
{
  "mcpServers": {
    "pill-router": {
      "command": "pill-router",
      "args": ["mcp-stdio", "--url", "http://127.0.0.1:8317"],
      "env": { "PILL_ROUTER_MCP_TOKEN": "<mcp-token>" }
    }
  }
}
```

Leave out `env` when MCP is open. Restart Claude Desktop after saving.

Claude Desktop's config file only starts local servers, so `pill-router mcp-stdio` bridges it to
the router's `/mcp`. Its remote custom connectors connect from Anthropic's cloud, not your machine,
so they need the router on public HTTPS (port 443); for a local router use `mcp-stdio` as above.

## Codex

### Models

`~/.codex/config.toml`:

```toml
model_provider = "pill-router"
model = "gpt-5.4"                      # a model or alias the router routes

[model_providers.pill-router]
name = "pill-router"
base_url = "http://127.0.0.1:8317/v1"
env_key = "PILL_ROUTER_API_KEY"
wire_api = "responses"
```

Codex's own tools reach only a Codex account signed in with HTTP OAuth or an OpenAI Responses API
provider on the model's route; a route with neither answers `400` `unsupported_input_modality`, and
one where they are [switched off](#capabilities) answers `400` `input_modality_disabled`.

Codex reads the key from the variable named in `env_key` and needs it set, even when the data
plane is open:

```bash
export PILL_ROUTER_API_KEY='<api-key>'   # or pill-router when open
```

### Cache affinity

On a Codex account signed in with HTTP OAuth, the router forwards Codex's `originator`, `version`,
`user-agent`, `session-id`, `session_id` and `x-codex-window-id` headers and its
`x-codex-turn-state` token: the requests within a turn share an upstream shard via the
turn-state, and the session headers carry the thread, so it keeps its prompt cache. No other client header is forwarded. A turn-state token goes back only to
the account that issued it: after a failover the next account starts fresh. See
[SPEC.md](../SPEC.md#codex-shard-affinity).

### Web search

Codex 0.179+ calls the provider's `alpha/search` for web search only on the built-in `openai`
provider or a provider that declares it. Add to the `[model_providers.pill-router]` block above:

```toml
supports_standalone_web_search = true
```

The router sends the search to a Codex account signed in with HTTP OAuth or an OpenAI Responses
API provider on the model's route. A route with neither answers `400`; see
[SPEC.md](../SPEC.md#codex-web-search-v1alphasearch) for every status.

### Sound

Sound effects, music and speech, when the router has `[sound] enabled = true` and a Codex account
signed in with HTTP OAuth. Add to `~/.codex/config.toml`:

```toml
[mcp_servers.pill-router-sound]
url = "http://127.0.0.1:8317/v1/mcp/sound"
bearer_token_env_var = "PILL_ROUTER_API_KEY"   # leave out when the data plane is open
```

If you raise the router's `reply_wait_secs` (50 by default), set `tool_timeout_sec` above it. See
[Sound](#sound-generation) for why, and for the tools.

### MCP

Streamable HTTP:

```bash
# open
codex mcp add pill-router --url http://127.0.0.1:8317/mcp

# protected: Codex reads the token from the variable at startup
export PILL_ROUTER_MCP_TOKEN='<mcp-token>'
codex mcp add pill-router --url http://127.0.0.1:8317/mcp --bearer-token-env-var PILL_ROUTER_MCP_TOKEN
```

Local stdio:

```bash
# open
codex mcp add pill-router -- pill-router mcp-stdio --url http://127.0.0.1:8317

# protected
codex mcp add pill-router --env PILL_ROUTER_MCP_TOKEN='<mcp-token>' -- pill-router mcp-stdio --url http://127.0.0.1:8317
```

## Antigravity

### Models

Antigravity has no setting for a custom OpenAI or Anthropic base URL, so it can't send its
requests through pill-router. Go the other way: add your Antigravity accounts to the router under
**Accounts**, and its models become available to every other client here.

### MCP

Global config: `~/.gemini/config/mcp_config.json`. Per workspace:
`<workspace>/.agents/mcp_config.json`.

Streamable HTTP (the key is `serverUrl`):

```json
{
  "mcpServers": {
    "pill-router": {
      "serverUrl": "http://127.0.0.1:8317/mcp",
      "headers": { "Authorization": "Bearer <mcp-token>" }
    }
  }
}
```

Local stdio:

```json
{
  "mcpServers": {
    "pill-router": {
      "command": "pill-router",
      "args": ["mcp-stdio", "--url", "http://127.0.0.1:8317"],
      "env": { "PILL_ROUTER_MCP_TOKEN": "<mcp-token>" }
    }
  }
}
```

Leave out `headers` or `env` when MCP is open.

## OpenCode

`~/.config/opencode/opencode.json`, or `opencode.json` in a project:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "provider": {
    "pill-router": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "pill-router",
      "options": {
        "baseURL": "http://127.0.0.1:8317/v1",
        "apiKey": "{env:PILL_ROUTER_API_KEY}"
      },
      "models": {
        "gpt-5.4": { "name": "gpt-5.4" }
      }
    }
  },
  "mcp": {
    "pill-router": {
      "type": "remote",
      "url": "http://127.0.0.1:8317/mcp",
      "headers": { "Authorization": "Bearer {env:PILL_ROUTER_MCP_TOKEN}" }
    }
  }
}
```

```bash
export PILL_ROUTER_API_KEY='<api-key>'
export PILL_ROUTER_MCP_TOKEN='<mcp-token>'   # protected MCP only
```

- When the data plane is open, set `"apiKey": "pill-router"` and skip the export.
- Leave out `headers` when MCP is open.
- List each routed model you want to pick in OpenCode under `models`.
- For Claude models over Anthropic Messages, add a second provider with
  `"npm": "@ai-sdk/anthropic"` and `"baseURL": "http://127.0.0.1:8317/v1"`.
- `provider` and the flat `mcp.<name>` shape work on both OpenCode v1 and v2.
  `opencode.ai/config.json` marks `provider` deprecated in favor of v2's `providers` and
  `mcp.servers`.

Local stdio MCP instead of remote:

```json
{
  "mcp": {
    "pill-router": {
      "type": "local",
      "command": ["pill-router", "mcp-stdio", "--url", "http://127.0.0.1:8317"],
      "environment": { "PILL_ROUTER_MCP_TOKEN": "{env:PILL_ROUTER_MCP_TOKEN}" }
    }
  }
}
```

## pi

For [`@earendil-works/pi-coding-agent`](https://www.npmjs.com/package/@earendil-works/pi-coding-agent).

### Models

`~/.pi/agent/models.json`:

```json
{
  "providers": {
    "pill-router": {
      "baseUrl": "http://127.0.0.1:8317/v1",
      "api": "openai-responses",
      "apiKey": "$PILL_ROUTER_API_KEY",
      "models": [{ "id": "gpt-5.4" }]
    }
  }
}
```

```bash
export PILL_ROUTER_API_KEY='<api-key>'
```

- When the data plane is open, set `"apiKey": "pill-router"` and skip the export.
- `api` can also be `"openai-completions"` (same `baseUrl`) or `"anthropic-messages"` with
  `"baseUrl": "http://127.0.0.1:8317"`, per model or per provider.

### MCP

```bash
# Streamable HTTP, open
pi mcp add pill-router --url http://127.0.0.1:8317/mcp

# Streamable HTTP, protected
export PILL_ROUTER_MCP_TOKEN='<mcp-token>'
pi mcp add pill-router --url http://127.0.0.1:8317/mcp --bearer-token-env-var PILL_ROUTER_MCP_TOKEN

# Local stdio (add --env PILL_ROUTER_MCP_TOKEN='<mcp-token>' before -- when protected)
pi mcp add pill-router -- pill-router mcp-stdio --url http://127.0.0.1:8317
```

`pi mcp add` writes `~/.pi/agent/mcp.json`; add `-l` to write the project's `.pi/mcp.json`.

## t3code

For [t3code](https://github.com/pingdotgg/t3code). Its settings file is
`~/.t3/userdata/settings.json` (under `$T3CODE_HOME` when that is set).

### Models

- **Claude provider.** Under **Settings → Providers → Claude → Environment**, add
  `ANTHROPIC_BASE_URL=http://127.0.0.1:8317` and `ANTHROPIC_AUTH_TOKEN=<api-key>` (or
  `pill-router` when open). In `settings.json`:

  ```json
  {
    "providerInstances": {
      "claudeAgent": {
        "driver": "claudeAgent",
        "environment": [
          { "name": "ANTHROPIC_BASE_URL", "value": "http://127.0.0.1:8317", "sensitive": false },
          { "name": "ANTHROPIC_AUTH_TOKEN", "value": "<api-key>", "sensitive": true }
        ]
      }
    }
  }
  ```

- **Codex, OpenCode and pi providers** read their own CLI configs, so the sections above cover
  them.
- **Text generators.** Under **Settings → Providers**, add an OpenAI-compatible generator, or set
  `textGenerators` in `settings.json`:

  ```json
  {
    "textGenerators": {
      "pill-router": {
        "kind": "openaiCompatible",
        "label": "pill-router",
        "baseUrl": "http://127.0.0.1:8317/v1",
        "apiKey": "<api-key>"
      }
    }
  }
  ```

  For an Anthropic generator use `"kind": "anthropic"` and `"baseUrl": "http://127.0.0.1:8317/v1"`;
  t3code appends `/messages`.

### MCP

t3code has no MCP screen; set `mcpServers` in `~/.t3/userdata/settings.json`:

```json
{
  "mcpServers": {
    "pill-router": {
      "enabled": true,
      "transport": {
        "type": "http",
        "url": "http://127.0.0.1:8317/mcp",
        "headers": [{ "name": "Authorization", "value": "Bearer <mcp-token>", "sensitive": true }]
      }
    }
  }
}
```

Local stdio:

```json
{
  "mcpServers": {
    "pill-router": {
      "enabled": true,
      "transport": {
        "type": "stdio",
        "command": "pill-router",
        "args": ["mcp-stdio", "--url", "http://127.0.0.1:8317"],
        "env": [{ "name": "PILL_ROUTER_MCP_TOKEN", "value": "<mcp-token>", "sensitive": true }]
      }
    }
  }
}
```

Leave out `headers` or `env` when MCP is open. Values marked `sensitive` move to t3code's secret
store when saved.

## pill

For [pill](https://pill.dev).

### Models

```bash
pill-hub cmd account.add '{
  "name": "pill-router",
  "provider": "pill-router",
  "kind": "key",
  "format": "responses",
  "address": "http://127.0.0.1:8317",
  "key": "<api-key>",
  "models": { "gpt-5.4": "gpt-5.4" }
}'
```

- Use `"format": "messages"` for Anthropic Messages models.
- `address` can end in `/v1` or not; pill normalizes it.
- When the data plane is open, `key` still needs a non-empty value, e.g. `pill-router`.

### MCP

```bash
# open
pill-hub cmd node.set_mcp_servers '{
  "node": "<node-id>",
  "servers": [{ "name": "pill-router", "target": "http://127.0.0.1:8317/mcp", "on": true }]
}'

# protected: the stdio bridge sends the token
pill-hub cmd node.set_mcp_servers '{
  "node": "<node-id>",
  "servers": [{ "name": "pill-router", "target": "pill-router mcp-stdio --url http://127.0.0.1:8317 --token <mcp-token>", "on": true }]
}'
```

- pill needs exactly one of `"node": "<node-id>"` or `"place": "<place-id>"` (a place that is a
  node). `pill-hub read places.list` lists both IDs; the app shows them under **Settings → Places**.
- `node.set_mcp_servers` replaces the node's whole server list, so include its current servers
  alongside `pill-router`.
- A `--token` in `target` is stored in pill's record and shows in the node's process arguments.
  Use a dedicated read-only MCP token for it.

<a id="other"></a>

## Any other client

### Models over HTTP

| API | Base URL | Path |
| --- | --- | --- |
| OpenAI Responses | `http://127.0.0.1:8317/v1` | `/responses` |
| OpenAI Chat Completions | `http://127.0.0.1:8317/v1` | `/chat/completions` |
| Anthropic Messages | `http://127.0.0.1:8317` | `/v1/messages` |

When the data plane is protected, send `Authorization: Bearer <api-key>`, `x-api-key` or
`x-goog-api-key`.

```bash
curl http://127.0.0.1:8317/v1/chat/completions \
  -H 'Authorization: Bearer <api-key>' \
  -H "Content-Type: application/json" \
  -d '{"model":"gpt-5.4","messages":[{"role":"user","content":"Hello"}]}'
```

A Chat Completions request whose tools are not all plain function tools (a `custom` tool,
`allowed_tools`, `web_search_options`, the legacy `functions`) reaches only an OpenAI Chat
Completions API provider on the model's route; a route with none answers `400`
`unsupported_input_modality`, and one where it is [switched off](#capabilities) answers `400`
`input_modality_disabled`.

### Capabilities

`GET /v1/capabilities` lists the models your key can use, which APIs and clients each one works
with, whether it is available now, and whether Antigravity token grants are on. It changes nothing
on the router and is never cached.

A model's `available` is live: it turns false when nothing can serve it right now, for example
while every account is cooling down. `dry` and `available_at` say when a model out for longer than
5 minutes comes back (see [When no target can serve](#when-no-target-can-serve)).
`grant_brokers.antigravity.available` only says that signed-in Antigravity accounts are set up, so it
stays true through a cooldown. `wires` lists the HTTP APIs that accept client-side tools for that
model, plus `antigravity_grant` when you can lease an Antigravity token for it.
`recommended_harnesses` names only clients that can use one of the model's `wires`.
Muse Code (`muse`) uses the Responses API. It is listed for a model with a Responses API provider or
a Codex HTTP OAuth account, and also for one that only OpenAI Chat providers serve (GLM, Kimi and
DeepSeek, for example): the router translates its requests for them, so such a model lists
`openai_responses` too. Some models, such as DeepSeek and Kimi, want their earlier reasoning back
while they work with tools, and may refuse the next turn without it: for those, set
`transforms = { send_reasoning_content = true }` on the provider in the router's config. Leave it
off for a provider that refuses unknown fields. The listing does not depend on this setting.
This translation does not add Codex, which asks for a hosted web search that Chat providers don't
take. Claude and Gemini models on Chat providers don't list Muse Code, and neither does a model that
mixes Chat providers with a subscription or another kind of API provider, unless it has a Responses
API provider or a Codex HTTP OAuth account.
Grok CLI (`grok`) is listed for Grok models only, whichever kind of API provider serves them. A model
that only Grok plans serve lists it, `opencode` and `pi`, with `openai_responses` and `openai_chat`,
while one of its accounts has HTTP OAuth on; with it off it lists no client and no wire.
`tier_kinds` lists the kinds of tier set up to serve a model, in route order: `subscription` (an
enabled, signed-in subscription account; one that is rate limited or out of quota still counts)
and/or `api` (an enabled API provider). It does not follow cooldowns; use `available` for that.
Image generation models have it too; `[]` when no tier is set up.
When the router knows them, `efforts` lists the reasoning efforts a model accepts (lowest first)
and `default_effort` the provider's default; both are left out otherwise.
`speeds` lists the speed tiers a model runs at (slowest first: `flex`, `standard`, `fast`,
`ultrafast`), and `default_speed` is the default of the upstream's own client. The router never
applies it: a request that names no speed is sent no speed, so it runs at the upstream's own
default (a harness session runs at whatever speed the harness starts with). Both are left out
when the router knows nothing about the model's speeds.
To ask for a speed, use your API's own field: OpenAI chat and Responses `service_tier`
(`priority` or `fast`, `flex`, `default` or `standard`, `ultrafast`) or Anthropic `speed`
(`"fast"` or `"standard"`; `"flex"` and `"ultrafast"` too). The router maps the speed onto
whichever upstream serves the request. Where that upstream can't run it, the request runs at
standard instead of failing. Every successful reply to a request that asked for a speed
carries `x-pill-router-speed` with the speed it ran at. When that is slower than requested, it
also carries `x-pill-router-route-switch-reason: speed_downgraded`.
`input` says what a model takes besides text: `modalities` (for example `["text", "image"]`), the
largest inline media one request may carry (`limits.inline_max_bytes`), and the same per tier.
PDF, audio and video are only accepted where the router's config says a target takes them; a
request carrying one no target takes is refused with a 400 (`unsupported_input_modality`), never
sent on with the file left out. If a target could take it but is switched off (disabled, or an API
provider paused by a $0 spend cap), the 400 is `input_modality_disabled` instead, with
`x-should-retry: false`: retrying does not help, but enabling that target or raising its cap may.
The check goes by kind of media, so one file (Ogg audio, say) or a compaction can still be refused
once the target is on. A target that could take it and is out only for now comes first: the answer
is then a `503`, not this 400.
For example, Claude Code sends PDFs (and text documents) as Anthropic `document` blocks, which
reach Claude Code HTTP OAuth accounts only once the router's config lists them:

```toml
[subscriptions.claude_code.input_modalities]
"claude-*" = ["text", "image", "pdf", "file"]
```

Media also cross wires: a chat or Responses client's PDF reaches an Anthropic provider as a
`document`, and audio reaches Gemini as inline data, when those targets are verified for it. A
target whose API cannot hold a part (Anthropic audio, say) is skipped instead. Media in a tool
result or a system/developer message reach only a target on the client's own API. Accounts served
through their harness are verified separately, with `acp_input_modalities`:

```toml
[subscriptions.antigravity.acp_input_modalities]
"gemini-*" = ["text", "image", "pdf", "video"]
```

A file id (`file_id`) from a provider's Files API only works on that provider, so the router sends
requests that hold one only to an API provider marked `file_ids = true`.

```bash
curl http://127.0.0.1:8317/v1/capabilities -H 'Authorization: Bearer <api-key>'
```

<a id="sound-generation"></a>

### Sound generation

`/v1/mcp/sound` is an MCP server (Streamable HTTP) that makes WAV files through your Codex accounts.
It uses the data plane's API key, not an MCP token:

```json
{
  "mcpServers": {
    "pill-router-sound": {
      "type": "http",
      "url": "http://127.0.0.1:8317/v1/mcp/sound",
      "headers": { "Authorization": "Bearer <api-key>" }
    }
  }
}
```

Leave out `headers` when the data plane is open. It is off unless the router has `[sound] enabled = true`,
and a key limited to certain models needs `codex-sound` on its list. `/v1/capabilities` has a `sound`
entry when your key can use it.

Your client's timeout for a tool call must be longer than the router's `reply_wait_secs` (50 by
default): a client that gives up first never learns the `task_id` of its render.

| Tool | Use |
| --- | --- |
| `generate_audio` | Sound effects and music, up to 180 seconds |
| `extend_audio` | Speech in a stock voice; each transcript line needs its own `start` and `end` |
| `get_audio_result` | A render by `task_id`, for one that answered `pending` |
| `list_voices`, `get_voice` | The stock voices |

A finished render has `file.url`: download it with the same API key. Links last a day by default and
end whenever the router restarts or is upgraded. They start with `http://` and the host your client
used unless `server.public_url` is set. When the API is open, anyone with the link can fetch the file.
A render that answers `unknown` may still have been made, so the router does not send it again.

The number of renders at once (`max_concurrent_renders`, 4 by default) is shared by all API keys: a
call past it answers `limited`; try again later.

OpenAI offers no public API for Sound, so this can stop working at any time.

### Editor agents

Editors and agent hosts that speak the Agent Client Protocol (ACP) launch the stdio bridge:

```bash
pill-router acp-stdio --url http://127.0.0.1:8317
# protected
PILL_ROUTER_API_KEY='<api-key>' pill-router acp-stdio --url http://127.0.0.1:8317
```

### MCP

Most MCP clients take one of these two shapes.

Streamable HTTP:

```json
{
  "mcpServers": {
    "pill-router": {
      "type": "http",
      "url": "http://127.0.0.1:8317/mcp",
      "headers": { "Authorization": "Bearer <mcp-token>" }
    }
  }
}
```

Local stdio:

```json
{
  "mcpServers": {
    "pill-router": {
      "command": "pill-router",
      "args": ["mcp-stdio", "--url", "http://127.0.0.1:8317"],
      "env": { "PILL_ROUTER_MCP_TOKEN": "<mcp-token>" }
    }
  }
}
```

Leave out `headers` or `env` when MCP is open.
