# Security Policy

## Reporting a vulnerability

Email **security@pill.dev**. Please do not open a public GitHub issue or pull request for security vulnerabilities.

Include the version or commit hash, affected component, reproduction steps, and impact. We will acknowledge reports within three business days and coordinate disclosure once a fix is ready.

## Supported versions

`pill-router` is pre-1.0. Security fixes ship on `main` and in the latest release.

## Security model

- **No telemetry:** `pill-router` sends no analytics, crash reports, or usage telemetry.
- **Encrypted credential vault:** OAuth tokens and provider API keys are encrypted at rest with AES-256-GCM. Raw credentials are never returned over the Admin API, MCP server, Web Portal, or logs.
- **Explicit network boundaries:** All three control surfaces (Data Plane HTTP/ACP, Web Portal, and Hosted MCP) have independent optional authentication toggles so deployments can run open on localhost/tailnet or locked down on shared networks.
- **Strict harness boundaries:** Antigravity and Muse subscriptions are routed strictly through their official ACP harnesses — never through cross-harness raw HTTP spoofing.
- **Harness access is owner access to harness-readable files:** `/acp`, `/acp/ws` and every `/v1/*` request routed to a subscription account drive official agent harnesses, which can read and write files and run tools as the router's OS user. A data-plane API key (or any caller when `auth.api = "none"`) that reaches a subscription harness is therefore equivalent to owner access to every host file the harness can read. Treat data-plane keys like shell access, and allowlist models per key when a key should only reach API providers.
- **Unified exposed-bind refusal:** on a non-loopback bind, unless `server.allow_insecure_remote = true` is set explicitly, the router refuses (`403`) every open gate that would hand out that access: `/acp` with `auth.api = "none"`, `/v1/*` requests whose route plan includes a subscription tier with `auth.api = "none"` (API-provider-only routes stay served), the admin API `/api/*` with `auth.portal = "none"` (only `/api/auth/status` answers), and `/mcp` with `auth.mcp = "none"`. The router logs a startup warning for every open gate on an exposed address.
- **Harness home hardening:** each isolated Claude Code home gets `permissions.deny` rules in its `.claude/settings.json` (existing settings are kept) denying `Read`, `Grep`, `Glob`, `Edit` and `Write` on the data directory, `private/` and `homes/`, plus `Bash` commands that name those paths, so a headless session cannot quietly read the vault key or sibling accounts' credentials. Headless HTTP sessions also ask the harness for its read-only planning mode where supported. These rules are defence in depth, not a sandbox: a shell command can still construct a path at run time, so the owner-access statement above still applies.
- **Session sandboxing:** ACP sessions run in a fresh per-session scratch directory outside the data directory, under a private per-user root (`$XDG_RUNTIME_DIR/pill-router-sessions` or `<tmp>/pill-router-sessions-<user>`, `0700`); a symlinked or foreign-owned scratch root is refused. A client-supplied `cwd` is ignored unless `acp.allow_client_cwd = true`, and even then a path inside the data directory is refused.
- **Vault isolation:** `master.key` and `pill-router.db` live in `<data_dir>/private/` (`0700`, files `0600`), separate from the harness homes in `<data_dir>/homes/` (`0700`). Harnesses never receive a path under `private/`.
- **Browser protections:** `/mcp`, `/api/*`, `/acp*` and `/v1/*` only answer loopback `Host` names, the `server.public_url` host and `server.allowed_hosts` (DNS-rebinding protection), refuse cross-origin `Origin` headers, and refuse browser "simple" requests (`POST /mcp` must be `application/json`; state-changing `/api/*` calls must be JSON or carry `X-Pill-Router-CSRF`). Responses send `frame-ancestors 'none'`.
- **Auth gate independence:** with `auth.portal = "password"` and `auth.mcp = "none"`, unauthenticated MCP callers are read-only unless `auth.mcp_open_admin = true`. Portal sessions carry a persistent epoch: changing the password or "log out everywhere" invalidates every session, including across restarts.
- **Master-key canary:** on first start the vault seals a known sentinel into `private/vault.canary`; every later start must decrypt it, so a changed or regenerated master key (lost keyfile, new keychain item, different env var) stops startup instead of running with a key that cannot read the vault.
- **ACP-only credentials stay in the harness:** Antigravity and Muse requests are only ever served through their harness, and the pollers, refresher and HTTP executors never refresh their credentials. One narrow exception: right before spawning an Antigravity harness whose access token is expired (or within 5 minutes of expiry), the harness manager renews it once with the OAuth client that issued the refresh token (plain `grant_type=refresh_token`, no `scope`), so the harness does not stall in an interactive re-login. A rejected renewal marks the account `needs_signin`.
- **Keychain fail-closed:** with `vault.use_keychain = true`, only a definitive "item not found" creates a new master key; a locked or unreadable keychain stops startup instead of silently creating or overwriting a key.
