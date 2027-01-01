<p align="left">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="web/public/brand/pill-router-lockup-on-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="web/public/brand/pill-router-lockup-on-light.svg" />
    <img alt="pill router" src="web/public/brand/pill-router-lockup-on-light.svg" height="52" />
  </picture>
</p>

# pill-router

ACP-first AI subscription & API router with live all-model quota forecasting, smart banked-reset optimization, and a hosted MCP control plane — compiled to a single Rust binary.

Part of [pill.dev](https://pill.dev).

## What it does

- **ACP-first subscription pooling:** Pool Claude Code, Codex, Antigravity, Muse, and Grok accounts with isolated per-account homes and official harnesses. Optional per-account HTTP OAuth executor for Claude, Codex and Grok (Grok: off by default, [at your own risk](#grok-connected-directly)); Antigravity and Muse completions stay strictly ACP-only (Antigravity quota is read from Google's Cloud Code quota summary, with an ACP probe as fallback; the same `pollers.antigravity_quota_summary` switch lets pill-router set up a missing Cloud Code project through `onboardUser`, which changes the Google account; see [SECURITY.md](SECURITY.md)).
- **Custom API provider mesh:** Add unlimited OpenAI-, Anthropic-, and Gemini-compatible API providers with ordered failover, weighted / lowest-latency / lowest-cost load balancing, model alias mapping, circuit breakers, and daily/monthly spend caps.
- **Canonical model routes & bucket graph:** Map one model (e.g. `claude-opus-5-5`) across multiple subscription pools and API fallbacks, while internally tracking per-model token burn and prompt-cache hit rates across shared 5h, 7d, and scoped quota buckets.
- **Protocol fidelity:** Preserves thinking blocks and family-scoped thought signatures, server-side compaction (`/v1/responses/compact`), Codex web search (`/v1/alpha/search`), image generation, session affinity with monotonic 429 lock guards, and pre-commit failover on empty or capacity-error streams.
- **Smart banked-reset optimizer:** Spends a banked Anthropic or OpenAI reset only when a pool of accounts has run out or is about to, one at a time per pool, on the account that would refill last. Never early because it is about to expire: a reset that is never needed lapses. Auto-consume is enabled by default and toggleable globally or per grant.
- **Hosted MCP server (`/mcp`):** Manage accounts, trigger remote sign-in flows, check quotas/forecasts, inspect or spend resets, edit routes, and test failover from any MCP-capable agent.
- **Independent optional auth:** Independently configure auth for the Data Plane (API keys or open), Web Portal (password or open), and MCP server (bearer token or open). Encrypted AES-256-GCM credential vault.

## Install

### Homebrew (macOS, Linux)

```bash
brew install pill-tech/tap/pill-router
pill-router --config "$(brew --prefix)/etc/pill-router/pill-router.toml" doctor
brew services start pill-router
```

The config lives at `$(brew --prefix)/etc/pill-router/pill-router.toml` and is kept across upgrades.

### Shell installer (macOS, Linux)

```bash
curl -fsSL https://raw.githubusercontent.com/pill-tech/pill-router/main/install.sh | sh
```

It downloads the latest release for your platform, verifies it against the release's `SHA256SUMS.txt`, installs `pill-router` into `~/.local/bin` and puts `pill-router.example.toml` in `~/.config/pill-router/`. Options: `sh -s -- --version v0.1.1 --dir /usr/local/bin` (or `PILL_ROUTER_VERSION`, `PILL_ROUTER_INSTALL_DIR`). It never edits your shell profile or an existing `pill-router.toml`.

### Docker

```bash
mkdir -p config && sudo chown 10001:10001 config
PILL_ROUTER_PORTAL_PASSWORD='choose-a-long-password' docker compose up -d   # http://127.0.0.1:8317
```

The image (`ghcr.io/pill-tech/pill-router`, amd64 and arm64) runs as a non-root user with every auth gate on. It covers the API provider mesh and Claude Code / Codex HTTP OAuth accounts; ACP harness accounts (Antigravity, Muse, Grok, CLI harnesses) are better run natively. See [`docs/docker.md`](docs/docker.md).

### Prebuilt archives or source

Prebuilt binaries for macOS (Apple Silicon and Intel) and Linux (x86_64 and ARM64, glibc 2.35+ / Ubuntu 22.04+) are on [GitHub Releases](https://github.com/pill-tech/pill-router/releases/latest), with checksums in `SHA256SUMS.txt`. Each archive holds the `pill-router` binary, with the Web Portal built in, and `pill-router.example.toml`. The macOS binaries are unsigned; if you downloaded the archive in a browser, clear the quarantine attribute before running it:

```bash
xattr -d com.apple.quarantine ./pill-router
```

To build from source (run the commands with `cargo run --release -p pill-router --` in place of `pill-router`):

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
| `pill-router accounts list` / `accounts rename <id> <label>` | List accounts (plan tier, status) or rename one on a running router, over `/mcp` |
| `pill-router doctor` | Read-only environment checks; warns (without failing) about explicit routes whose `harness_model` no account in the pool lists |
| `pill-router auth set-password --stdin\|--password-file <path>` | Set the portal password and sign out every session (router stopped) |
| `pill-router healthcheck [--url <url>]` | Exit 0 when a running router's `/healthz` answers 200 |
| `pill-router service install\|status\|uninstall\|print` | Run the router as a per-user background service |
| `pill-router upgrade [--hard] [--timeout <secs>]` | Switch a running router to the binary now at its path, without refusing a connection ([Upgrading](#upgrading)) |
| `pill-router version` | Print the version |

The master key comes from `PILL_ROUTER_MASTER_KEY` (base64 or hex, 32 bytes), the OS keychain when `vault.use_keychain = true`, or an auto-generated `0600` keyfile at `<data_dir>/private/master.key`. The database lives next to it in `<data_dir>/private/`; per-account harness homes live in `<data_dir>/homes/`. Files from older releases in the data directory root are moved into `private/` on first start.

On first start, `PILL_ROUTER_PORTAL_PASSWORD_FILE` (preferred) or `PILL_ROUTER_PORTAL_PASSWORD` sets the portal password if none is stored yet; an existing password is never overwritten.

> **Subscription routes execute tools.** `/acp` and `/v1/*` requests routed to subscription accounts drive real agent harnesses that can read and write files and run commands as the router's user, so a data-plane key that reaches them is owner access to harness-readable files. (Only `/v1/*` requests a Claude Code harness serves run without tools.) Keep the router on loopback, or enable auth before binding to another address: on non-loopback binds, `/acp`, `/v1` subscription routes, an open admin API and open MCP are refused until their auth is on (or `server.allow_insecure_remote = true`). See [`SECURITY.md`](SECURITY.md).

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
| `grok` | `grok --no-auto-update agent --no-leader stdio` | Needs Grok CLI 1.0.122 or newer; `GROK_EXECUTABLE` overrides; device sign-in through the Grok CLI, which keeps `<home>/.grok/auth.json` |

```toml
[harness.binaries.codex]
path = "/usr/local/bin/codex-acp"
args = []
```

To add a Grok account, install its CLI on the router's machine and use **Add account**, which shows a link and a code to approve with your Grok plan:

```bash
npm install -g @xai-official/grok
```

Grok answers from your plan, never from an xAI API key, and its sessions run without tools (no shell, files, web or MCP), native `/acp` ones included. For an xAI API key, add `https://api.x.ai/v1` as a custom API provider instead.

<a id="grok-connected-directly"></a>
**Coding apps with a Grok plan.** They need their own tools, which the Grok CLI does not pass on. Turning on **HTTP OAuth** for the account (`http_oauth_enabled = true`) sends its `/v1/*` chats straight to xAI's plan endpoint, tools included. It is off for every Grok account until you turn it on. xAI hasn't said that apps like this one may do that, and it could limit or suspend your account. The Grok CLI must stay installed: it alone keeps the sign-in fresh, and still reads the usage and the model list. Details: [`docs/clients.md`](docs/clients.md).

A configured entry is used exactly as written. `pill-router doctor` shows which binary each provider resolves to.

## Remote sign-in

The portal's **Add account** and the `account_signin_start` MCP tool return a sign-in link (or a device code for Muse and Grok). Claude Code and Codex use their public PKCE clients out of the box. Antigravity signs in with Google OAuth, which needs a client ID and secret of your own:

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

On macOS this writes a launchd agent at `~/Library/LaunchAgents/dev.pill.router.plist` (`RunAtLoad`, `KeepAlive`, logs in `<data_dir>/logs/pill-router.log`). On Linux it writes a systemd user unit at `~/.config/systemd/user/pill-router.service` (`Type=notify`, `Restart=on-failure`, logs in the journal; `systemctl --user reload pill-router` upgrades without downtime, see below). `--binary`, `--log-path` and `--env-file` (a file of `KEY=value` lines, e.g. the `PILL_ROUTER_*_OAUTH_*` variables; macOS sources it with `/bin/sh`, so use POSIX shell quoting there, while systemd reads plain `KEY=VALUE` lines; keep it `chmod 600`) adjust the unit; `install --no-load` only writes it. The unit keeps the `PATH` it was installed with, so harness binaries resolve as they do in your shell.

## Upgrading

Replace the binary at its path (Homebrew, the installer or a copy over the old file), then:

```bash
pill-router --config /path/to/pill-router.toml upgrade
```

The running router starts the new binary and hands it the listening socket, so connections are never refused:

1. The new process checks the config, the bind address, the vault key, the harness binaries and the database schema while the old one keeps serving.
2. The old process stops taking new connections (they wait in the queue instead of failing) and lets go of the data directory. Connections it already has keep being served.
3. The new process opens the data directory and gets ready, without taking connections yet.
4. If that happened within `--timeout` seconds (default 60), the old process hands over: under systemd it makes the new process the service's main process (and gives up, as for a missed deadline, if systemd does not confirm that), then tells it to go. The new process serves the waiting connections, usually within a few seconds of the start.
5. The old process finishes the requests it already had (up to `server.swap_drain_timeout_secs`, default 120 seconds, read when the swap happens), then exits. The limit is per request: one that still reaches the old process on a connection kept open gets it from its own start, so the old process can stay for up to twice as long. A request still running when the drain ends is cut: a harness request that has not sent anything yet gets a `503` with `Retry-After: 1`, so the client retries on the new process (a request to an HTTP upstream is dropped with no answer). A stop (`SIGTERM`, `systemctl stop` or `restart`) that reaches the old process meanwhile cuts what is left of its drain to `server.drain_timeout_secs` (30 seconds), so the service still stops in time. Each of its responses from then on closes its connection, so clients that keep connections open move to the new process between requests, never in the middle of one; connections left idle close at the end of the drain. For those few minutes the old process may answer a portal, MCP or ACP request that still reaches it with a `503` and `Retry-After: 1`, which is safe to retry.

If the new process dies by a signal (a crash, `SIGKILL`) or exits non-zero while the old one is still finishing its requests, the old one makes itself the service's main process again and exits with an error at once, cutting the requests it still had, so a service manager restarts the router (`Restart=on-failure` or `always`) instead of waiting out the drain. A clean exit (0, e.g. a plain `kill`, which the router handles as a stop) keeps the drain going. One limit: if a second `upgrade` runs while the first old process still drains, and the process in the middle then dies abnormally during its own drain, the first old process takes the service back from the healthy newest one and the unit restarts: a short outage, never a stopped service.

If the new process fails a check, or is not ready within `--timeout`, the old one stops it before it takes a single connection and keeps serving; `upgrade` exits non-zero and prints why. A stop (`SIGTERM`, `systemctl stop`) during an upgrade cancels it the same way, then the router shuts down as usual. One upgrade runs at a time; a second `upgrade` meanwhile is refused.

What does not carry over, as with a restart: state the old process only had in memory (live harness sessions, Codex conversation bindings, cooldowns not yet saved).

`pill-router upgrade --hard` stops the router and has it started again, which refuses connections until the new process is up. Use it for critical fixes, and when `upgrade` says you must:

- The new binary changes the database schema. A hot swap never migrates while the old process still writes.
- The config changes `server.bind` (or you pass another `--bind`). A hot swap keeps the listening socket, so the new address needs a restart.
- The router runs under launchd (macOS service), in a container, or in a systemd service that is not `Type=notify` (a unit installed by an older release: run `pill-router service install` again). Restart those the usual way, or use `--hard`.
- The running router is older than this release (it has no hot swap; the first switch to this release is a restart).

A hot swap never moves to another data directory, and `upgrade`, also with `--hard`, looks for the running router in the one the config names. To change `server.data_dir`, stop the router's service, move the directory, edit the config and start the service again. On macOS, run `pill-router service install` again, with the options you installed it with, instead of starting it: the launchd agent names a log file inside the data directory, and this writes the new path and starts the service. If you do not move the data, the new directory starts empty: no sign-ins, no keys and no record of the banked resets already used.

Under a systemd service, `--hard` restarts the unit through `systemctl` and never stops the process behind systemd's back; when `systemctl` cannot act (a system unit and no root, no user session bus), it fails and prints the command to run, e.g. `sudo systemctl restart pill-router.service`.

With the unit from `pill-router service install`, `systemctl --user reload pill-router` starts the same hot swap and `systemctl --user restart pill-router` is the hard one. `systemctl reload` only sends the signal: it exits 0 even when the swap is refused or rolled back, so only `pill-router upgrade` reports the outcome; deploy scripts should use it. A hand-written systemd unit needs `Type=notify`, `NotifyAccess=all` and `ExecReload=/bin/kill -USR2 $MAINPID`. `SIGUSR2` starts a hot swap; `SIGHUP` still reloads the config.

Supervisors that track the router's process ID themselves (supervisord, runit, s6, pm2 and the like) are not supported for hot swaps: they read the old process's exit as a crash. Under those, upgrade by restarting.

See [`SPEC.md`](SPEC.md) for the full technical architecture.

## License

MIT — see [`LICENSE`](LICENSE).
