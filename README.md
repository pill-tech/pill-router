# pill-router

ACP-first AI subscription & API router with live all-model quota forecasting, smart banked-reset optimization, and a hosted MCP control plane — compiled to a single Rust binary.

Part of [pill.dev](https://pill.dev).

## What it does

- **ACP-first subscription pooling:** Pool Claude Code, Codex, Antigravity, and Muse accounts with isolated per-account homes and official harnesses. Optional per-provider HTTP OAuth executor for Claude and Codex; Antigravity and Muse completions stay strictly ACP-only (Antigravity quota is read from Google's read-only Cloud Code quota summary, with an ACP probe as fallback; see [SECURITY.md](SECURITY.md)).
- **Custom API provider mesh:** Add unlimited OpenAI-, Anthropic-, and Gemini-compatible API providers with ordered failover, weighted / lowest-latency / lowest-cost load balancing, model alias mapping, circuit breakers, and daily/monthly spend caps.
- **Canonical model routes & bucket graph:** Map one model (e.g. `claude-opus-5-5`) across multiple subscription pools and API fallbacks, while internally tracking per-model token burn and prompt-cache hit rates across shared 5h, 7d, and scoped quota buckets.
- **Protocol fidelity:** Preserves thinking blocks and family-scoped thought signatures, server-side compaction (`/v1/responses/compact`), image generation, session affinity with monotonic 429 lock guards, and pre-commit failover on empty or capacity-error streams.
- **Smart banked-reset optimizer:** Horizon beam-search planner across Anthropic and OpenAI reset grants with shortfall rescue, expiry harvesting, and closed-loop reset-prep routing hints. Auto-consume is enabled by default and toggleable globally or per grant.
- **Hosted MCP server (`/mcp`):** Manage accounts, trigger remote sign-in flows, check quotas/forecasts, inspect or spend resets, edit routes, and test failover from any MCP-capable agent.
- **Independent optional auth:** Independently configure auth for the Data Plane (API keys or open), Web Portal (password or open), and MCP server (bearer token or open). Encrypted AES-256-GCM credential vault.

## Quick start

Prebuilt binaries for macOS (Apple Silicon and Intel) and Linux (x86_64 and ARM64, glibc 2.35+ / Ubuntu 22.04+) are on [GitHub Releases](https://github.com/pill-tech/pill-router/releases/latest), with checksums in `SHA256SUMS.txt`. Each archive holds the `pill-router` binary, with the Web Portal built in, and `pill-router.example.toml`; run the commands below with `pill-router` in place of `cargo run --release -p pill-router --`.

The macOS binaries are unsigned. If you downloaded the archive in a browser, clear the quarantine attribute before running it:

```bash
xattr -d com.apple.quarantine ./pill-router
```

To build from source:

```bash
cp pill-router.example.toml pill-router.toml   # edit accounts, providers, models
cargo run --release -p pill-router -- doctor    # check config, vault key, harness binaries
cargo run --release -p pill-router -- serve     # http://127.0.0.1:8317
```

| Command | Purpose |
| --- | --- |
| `pill-router serve` | Data plane (`/v1/*`, `/acp`), hosted MCP (`/mcp`), Admin API (`/api/*`) and Web Portal |
| `pill-router acp-stdio --url <router>` | ACP over stdio, bridged to a running router |
| `pill-router mcp-stdio --url <router>` | MCP over stdio, bridged to a running router's `/mcp` |
| `pill-router doctor` | Read-only environment checks |
| `pill-router service install\|status\|uninstall\|print` | Run the router as a per-user background service |
| `pill-router version` | Print the version |

The master key comes from `PILL_ROUTER_MASTER_KEY` (base64 or hex, 32 bytes), the OS keychain when `vault.use_keychain = true`, or an auto-generated `0600` keyfile at `<data_dir>/private/master.key`. The database lives next to it in `<data_dir>/private/`; per-account harness homes live in `<data_dir>/homes/`. Files from older releases in the data directory root are moved into `private/` on first start.

> **Subscription routes execute tools.** `/acp` and `/v1/*` requests routed to subscription accounts drive real agent harnesses that can read and write files and run commands as the router's user, so a data-plane key that reaches them is owner access to harness-readable files. Keep the router on loopback, or enable auth before binding to another address: on non-loopback binds, `/acp`, `/v1` subscription routes, an open admin API and open MCP are refused until their auth is on (or `server.allow_insecure_remote = true`). See [`SECURITY.md`](SECURITY.md).

## Connecting clients

Point any client at the router for models, MCP or both. [`docs/clients.md`](docs/clients.md) has every config, for open and protected auth; the portal's **Access → Connect a client** fills in your origin, auth and models.

| Client | Models | MCP |
| --- | --- | --- |
| [Claude Code & Claude Desktop](docs/clients.md#claude) | `ANTHROPIC_BASE_URL` | `claude mcp add`, `claude_desktop_config.json` |
| [Codex](docs/clients.md#codex) | `~/.codex/config.toml` | `codex mcp add` |
| [Antigravity](docs/clients.md#antigravity) | Via router accounts | `mcp_config.json` |
| [OpenCode](docs/clients.md#opencode) | `opencode.json` | `opencode.json` |
| [pi](docs/clients.md#pi) | `~/.pi/agent/models.json` | `pi mcp add` |
| [t3code](docs/clients.md#t3code) | Settings → Providers | `~/.t3/userdata/settings.json` |
| [pill](docs/clients.md#pill) | `pill-hub cmd account.add` | `pill-hub cmd node.set_mcp_servers` |
| [Anything else](docs/clients.md#other) | `/v1/responses`, `/v1/chat/completions`, `/v1/messages`, `acp-stdio` | `/mcp`, `mcp-stdio` |

## Harnesses

Each subscription account runs the provider's ACP server in its own home under `<data_dir>/homes/`, with the provider's config directory, credential file and telemetry switches pointed there. With no `[harness.binaries.<provider>]` entry, pill-router searches `PATH`:

| Provider | Default ACP server | Notes |
| --- | --- | --- |
| `claude_code` | `claude-agent-acp` (or `claude-code-acp`) | Reads `<home>/.claude/.credentials.json` |
| `codex` | `codex-acp` | Reads `<home>/.codex/auth.json`; `config.toml` forces file-based ChatGPT credentials |
| `antigravity` | `agy_acp_server.par` (`.exe` on Windows) | `ANTIGRAVITY_ACP_EXECUTABLE` overrides; `--uid=` on Linux; signs in with `oauth-personal` from `<home>/.gemini/antigravity-acp/acp_token.json` |
| `muse` | `muse acp` | Device sign-in through the Muse CLI |

```toml
[harness.binaries.codex]
path = "/usr/local/bin/codex-acp"
args = []
```

A configured entry is used exactly as written. `pill-router doctor` shows which binary each provider resolves to.

## Remote sign-in

The portal's **Add account** and the `account_signin_start` MCP tool return a sign-in link (or a device code for Muse). Claude Code and Codex use their public PKCE clients out of the box. Antigravity signs in with Google OAuth, which needs a client ID and secret of your own:

```toml
[signin.antigravity]
client_id = "<your Google OAuth client id>"
client_secret = "<your Google OAuth client secret>"
```

Every field of `[signin.claude_code]`, `[signin.codex]` and `[signin.antigravity]` (`client_id`, `client_secret`, `authorize_url`, `token_url`, `redirect_uri`, `scopes`) can also come from `PILL_ROUTER_<PROVIDER>_OAUTH_<FIELD>` environment variables (`<PROVIDER>` is `CLAUDE_CODE`, `CODEX` or `ANTIGRAVITY`; `SCOPES` is space-separated). Environment variables win over `config.toml`, which wins over the built-in defaults. Config edits apply without a restart. Client secrets stay in the `0600` config file and are redacted from logs, the Admin API and MCP.

`GET /api/accounts/signin/providers` (MCP: `accounts_signin_providers`) reports, per provider, whether sign-in is ready and which variables are missing. The portal shows the same and keeps **Continue** disabled until a provider is configured.

## Running as a service

```bash
pill-router --config /path/to/pill-router.toml service install    # write the unit and load it
pill-router service status                                         # unit file present? loaded?
pill-router service print --target linux                           # render without installing
pill-router service uninstall                                      # unload and remove
```

On macOS this writes a launchd agent at `~/Library/LaunchAgents/dev.pill.router.plist` (`RunAtLoad`, `KeepAlive`, logs in `<data_dir>/logs/pill-router.log`). On Linux it writes a systemd user unit at `~/.config/systemd/user/pill-router.service` (`Restart=on-failure`, logs in the journal). `--binary`, `--log-path` and `--env-file` (a file of `KEY=value` lines, e.g. the `PILL_ROUTER_*_OAUTH_*` variables; macOS sources it with `/bin/sh`, so use POSIX shell quoting there, while systemd reads plain `KEY=VALUE` lines; keep it `chmod 600`) adjust the unit; `install --no-load` only writes it. The unit keeps the `PATH` it was installed with, so harness binaries resolve as they do in your shell.

See [`SPEC.md`](SPEC.md) for the full technical architecture.

## License

MIT — see [`LICENSE`](LICENSE).
