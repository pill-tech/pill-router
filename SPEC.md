# pill-router Technical Specification (v1)

## 1. Architecture Overview

`pill-router` is a single-binary Rust service (`axum` + `tokio` + SQLite WAL + embedded React/Vite UI) that unifies four concerns into one clean runtime:

1. **Dual-Plane AI Router (ACP-First + HTTP `/v1/*`)**
2. **Quota Bucket Graph & Internal Per-Model Burn Tracker**
3. **Horizon Beam-Search Banked-Reset Optimizer (Auto-Consume ON by default)**
4. **Hosted MCP Control Plane (`/mcp`) & Human-First Web Portal**

### Workspace Crates

| Crate | Responsibility |
| --- | --- |
| `crates/core` | Config, single-writer SQLite WAL + lockfile, AES-256-GCM credential vault, canonical model routes, Quota Bucket Graph, internal per-model burn ledger, session affinity store (monotonic lock guard), family-scoped thought-signature store. |
| `crates/planner` | Capacity calibration (API-equivalent $/tier), 24h/7d hour-of-day demand model, multi-account hourly simulator, Horizon Beam-Search Reset Optimizer, reset-prep routing hints, idempotent redemption ledger. |
| `crates/proxy` | HTTP data plane (`/v1/messages`, `/v1/responses`, `/v1/responses/compact`, `/v1/alpha/search`, `/v1/chat/completions`, `/v1/images/generations`, `/v1/models`), custom API provider pool (failover, weighted LB, EWMA latency, lowest cost, $ budget caps, circuit breakers), protocol translation, thinking/signature preservation, empty/SSE-error failover, remote image prefetch, opt-in Claude/Codex OAuth HTTP executors. |
| `crates/acp` | ACP-first subscription router (stdio, HTTP-SSE, WebSocket ingress), isolated per-account harness homes (`claude`, `codex`, `antigravity`, `muse acp`), remote OAuth/device sign-in state machine, live quota pollers. |
| `crates/mcp` | Hosted Streamable HTTP MCP server (`/mcp`) + local stdio bridge (`pill-router mcp-stdio`) exposing full control-plane parity with strict secret redaction. |
| `crates/server` | `pill-router` binary, Axum server, three independent optional auth gates, hot config reload, graceful drain, embedded Web Portal (`rust-embed`), CLI (`serve`, `mcp-stdio`, `doctor`, `version`). |

### Grant Feedback Usage Contract (pinned, version 1)

`POST /v1/grants/antigravity/feedback` takes the optional fields below. Send them only to a router whose `GET /v1/capabilities` answers `"grant_feedback_usage"` with 1 or higher (older routers reject the `usage` outcome with a 400). Every field sits at the top level of the JSON body, next to `account_id` and `outcome`. A body with none of them is handled, and answered, exactly as before: `{"ok": true, "account_id": "...", "locked": <bool>}`, plus `"validation_required": true` when the report flagged the account for verification.

**Rules that apply to every report**, `usage` reports included:

- A model-restricted API key must name one of its allowed models in `model`, or it gets a 403.
- `model` decides which model the report's tokens count under. Without it, they count under the model the lease was granted for.
- An account the router no longer has answers 404. Drop that report; don't retry it.

**Outcomes.** These are the existing `ok`, `rate_limited`, `quota_exhausted`, `unauthorized`, `validation_required` and `invalid_argument`, plus:

- `usage`: **record-only**. The report is written to the usage study ledger and nothing else happens. It installs or lifts no lock, latch or verification flag, binds or unbinds no session affinity, renews no token, and never starts or ends a limit episode.
  - A body that carries `usage` (any JSON value but `null`) and no `outcome` is read as `outcome: "usage"`. It is answered 200 even when `usage` is `{}` or none of its counts is valid.
- Interval reports (usage while a lease is still in use) must use `usage`.
- A lease that ends normally gets a final report with `usage`.
- **Every other outcome acts every time it is sent**, as listed below.
  - So the failure report sent when the failure happens is that lease's final report, and it carries the lease's remaining `usage` (`usage` is accepted with every outcome).
  - Never repeat a failure outcome later or in a batch. Any later or delayed report about the same lease must use `usage`.

**What each acting outcome does** (§2 points here; its `invalid_argument` sentence is the same). Two banners in `reason` override the outcome:
- Antigravity's "Verify your account" banner makes any acting outcome but `ok` a `validation_required` report.
- Its "Usage Limit Reached" banner makes `rate_limited` a `quota_exhausted` report.

| Outcome | Effects |
| --- | --- |
| `quota_exhausted` | Hard-locks the account from the time of the report until the reset: `retry_after_secs`, else the reset named in `reason`, else 1 hour; at most 7 days. Marks the model's quota window spent and unbinds the session. Writes a `limit` row unless that account and model's last limit is still open and the account still hard-locked for a limit (§10); the row opens a limit episode, or joins the one still open for that scope. This is the only outcome that marks a window spent or writes a `limit` row. |
| `rate_limited` | A transient lock on the account for `retry_after_secs`, else a reset named in `reason` ("resets in 2 hours"), else 60 s; at most 24 h (repeated failures stretch a shorter lock to at least 30 s). Unbinds the session. Marks nothing spent and opens no episode. |
| `unauthorized` | Renews the account's token. When renewal is refused, the account is locked until it is signed in again; when renewal fails for now, it gets a short transient lock. Either way the session is unbound. |
| `validation_required` | Flags the account as needing verification (out of every grant and route until verified) and unbinds the session. The answer carries `"validation_required": true`. |
| `invalid_argument` | `invalid_argument` (Google's `400 INVALID_ARGUMENT`) locks nothing on its own: once 2 distinct sessions report it for the same account and `model` within 10 minutes, that (account, model) pair is paused (a transient lock: 10 minutes, doubling for each repeat within 2 hours, up to 1 hour; never a quota statement). Reports while the pause runs are dropped. Signing the account in again, or removing it, forgets the pair's reports and repeats at once. A clean turn pill-router serves on the pair while its pause still runs lifts the pause and forgets its repeats too, as proof the pair works; one after the pause has ended keeps them, so the next pause within 2 hours still doubles. |
| `ok` | A health statement about a call that just succeeded. It lifts a verification flag set at least 60 s earlier and keeps the session's affinity, so never send it on a delayed batch. |

**Tokens from another sign-in.** A report naming an `access_token` leased while the account held a different Google account (it was removed and added back under the same id, or signed in again, as a different Google account), or whose credential has since been removed, is kept only when its outcome is the record-only `usage`. Any other outcome, `ok` included, locks nothing, lifts nothing, counts nothing, marks nothing spent and writes no ledger row. It is answered `{"ok": true, "account_id": "...", "locked": false}` whatever the account's state. Google accounts are told apart by the sign-in identity (email, else subject) the credential names. A credential that names none is told apart by its grant, so then a new sign-in, or a renewal that rotates the refresh token, also counts as another sign-in. Signing the same Google account in again, or renewing its token, keeps its leases' reports acting. A report with no `access_token`, or one whose lease the router no longer knows (expired past its grace period, or issued before a restart), cannot be matched to a sign-in and acts as before.

**`usage`**: an object whose keys are each optional. A key's value is an integer from 0 to 2^63−1: a JSON integer, or a string of plain ASCII decimal digits (`"1500"`; surrounding whitespace is trimmed, but a sign such as `+` or any other character makes it invalid). Unknown keys are ignored. Any other value (negative, fractional, too large, or anything else) is dropped, and the report's `outcome` still applies. The counts follow the router's own data-plane convention:

| Key | Counts |
| --- | --- |
| `input` | Fresh prompt tokens only: prompt tokens **not** served from cache. |
| `cache_read` | Prompt tokens served from cache. |
| `cache_write` | Tokens written to cache, summed over every cache-write tier. |
| `output` | Every generated token, **reasoning included**. |
| `reasoning` | Reasoning ("thinking") tokens. Informational: already part of `output`. |
| `requests` | Upstream model calls. |

The total is `input + cache_read + cache_write + output`; `reasoning` is never added on top. Worked example, from Gemini's `usageMetadata`:

| Gemini field | Value |
| --- | --- |
| `promptTokenCount` | 1000 |
| `cachedContentTokenCount` | 800 |
| `candidatesTokenCount` | 150 |
| `thoughtsTokenCount` | 50 |

For one call this gives `{"input": 200, "cache_read": 800, "cache_write": 0, "output": 200, "reasoning": 50, "requests": 1}`, a total of 1200.

**`report_id`**: a string of 1 to 64 printable characters (a UUID per report is fine), unique per report, compared after trimming surrounding whitespace. A retry reuses the same `report_id`. A repeated `report_id` for the same account is answered 200 and changes nothing: no row, no lock, no latch. Without a valid `report_id` every report is counted, so retries double-count. An invalid one (not a string, empty after trimming, over 64 characters, or holding control characters) is ignored as if it were absent.

**`interval_start`, `interval_end`**: unix milliseconds. Send both when `usage` covers one report interval rather than the whole lease. Usage counts toward the time (and UTC day) of `interval_start`, else the time of the report. An interval is used only when start ≤ end, end ≤ now + 5 min and start ≥ now − 7 days; otherwise it is dropped and the usage counts at report time. Send per-interval reports or one whole-lease report for a lease, never both: the router adds up every distinct report.

**`access_token`**: the access token the usage was served with. An expired or rotated one is fine. It ties the report to its lease, which is stored only as a one-way digest, never the token.

- An unknown token is no error for an unrestricted API key.
- A model-restricted key may send an unknown token (for example, a lease pruned after expiry or a router restart) on `usage` reports only. The report is then tied to `account_id` and the key.
- A token leased to another caller or account is refused (403), as before.
- Without `access_token`, an unrestricted key's report is tied to `account_id` only. A model-restricted key without a token is accepted **only** for `usage`; every other outcome is refused (403).

**`quotaResetDelay`, `quotaResetTimeStamp`**: exactly these camelCase names, Google's raw error fields as the lessee received them. Send Google's own string forms (`"3h12m5s"`, an RFC 3339 time); unix seconds or milliseconds would be lost to the cleaning. On a failure outcome, send them and `message` even when there is no `usage`. A string is kept as is and any other JSON value as compact JSON, cleaned like `message` (any run of 10 or more digits, even inside a word, becomes `[number]`) and cut to 128 characters. When absent, they are read from `reason` or `message` if quoted there.

**`message`**: Google's raw error text. Before it is stored, the router removes:
- credentials, including bare Google tokens (`ya29.…`, `1//…`, `AIza…`);
- email addresses and Cloud Code project ids;
- every run of 10 or more digits, even inside a word (`consumer:681255809395`);
- URL query strings and fragments.

Whitespace is collapsed, and only the first 300 characters are kept.

**`node`**: the caller's node name, at most 128 characters. It is also accepted on `POST /v1/grants/antigravity`. It is stored cleaned like `message`, so a run of 10 or more digits, an email-like word or a token shape in it is masked; use a plain short name.

Rows record the account id, lease digest, API key id, session digest, node, model and the fields above (§10).

---

## 2. Subscription Providers & Compliance Model (ACP-First + Opt-In HTTP OAuth)

| Provider | Primary Plane | Isolated Home | Opt-In HTTP OAuth | Quota & Grant Source |
| --- | --- | --- | --- | --- |
| **Claude Code** | ACP (`claude`) | Per-account dir | Allowed (`http_oauth_enabled`; `false` when absent from config, `true` for an account a sign-in adds unless the caller passes `false`) | `api.anthropic.com/api/oauth/usage?cedar_ember=1` + unified response headers |
| **Codex** | ACP (`codex`) | Per-account dir | Allowed (`http_oauth_enabled`, default `false`) | `chatgpt.com/backend-api/wham/usage` + `/wham/rate-limit-reset-credits` |
| **Antigravity** | ACP (`antigravity`) | Per-account dir | **Forbidden** (strictly ACP-only) | Cloud Code quota summary (`retrieveUserQuotaSummary` + `loadCodeAssist`: per-family 5h + weekly windows, plan, project, `VALIDATION_REQUIRED` gating; for `ws-*` Workspace plans also the read-only per-model `retrieveUserQuota {project}`, behind `pollers.antigravity_workspace_user_quota`) and project setup (`onboardUser`, which changes the Google account, for an account on a managed tier that has none), both only when `pollers.antigravity_quota_summary = true` (default) and never for completions, with an ACP probe (`initialize` + `session/new`, per-model quota from the server's debug log) as fallback |
| **Muse** | ACP (`muse acp`) | Per-account dir | **Forbidden** (strictly ACP-only) | `muse usage` / ACP allowance reporting |

### Compliance invariant
Antigravity and Muse cannot be configured for raw HTTP OAuth execution. This is enforced in the domain type system (`ProviderKind::supports_http_oauth()`) and validated on config load, Admin API writes, and MCP writes.

Antigravity quota polling is separate from completions: the poller reads Google's Cloud Code quota summary (`/v1internal:retrieveUserQuotaSummary`, plus `/v1internal:loadCodeAssist` on every poll) with the account's own token when `pollers.antigravity_quota_summary = true` (default), and falls back to the ACP probe when the summary is unavailable (filling in from the probe any family the summary omits). It may renew an expired or 401-rejected Antigravity OAuth token via plain `grant_type=refresh_token`. The same switch covers project setup: `loadCodeAssist` names the account's Cloud Code project, and for an account without one on a managed tier pill-router calls `/v1internal:onboardUser` (which changes the Google account: it enrols it in the tier and Google creates the project), at most once at a time per account. The project is kept in the account meta and `acp_token.json`; `/v1/grants/antigravity` never hands out a token without one. The same two answers also carry display-only plan details (`paidTier.availableCredits`, `paidTier.quotaAccessOverride`, `isWorkspaceUser`, `modelAvailabilities`, `bankedResets`): they are kept in the account meta and shown in the portal's account drawer, never read by routing or planning, and on a Google Workspace plan (`ws-*`) both raw answers are written to the debug log with project ids, emails, tokens, account names and URLs removed. With `pollers.antigravity_workspace_user_quota = true` (the default; it needs `antigravity_quota_summary` on too) a Workspace plan whose summary reports no Gemini window is also asked for its read-only per-model quota (`/v1internal:retrieveUserQuota {project}`), only on each endpoint whose `loadCodeAssist` named the Workspace plan, with the project that endpoint named; Gemini windows it reports become the account's real usage and reset (one current window per family, the most-used model's), third-party models stay off the plan, and an answer with no Gemini model leaves the plan unmetered, as does the free-tier Starter Quota (an answer whose only Gemini model is Hydrogen, or one where every Gemini window is at 0% with its reset a full week ahead); a failed read keeps the per-model windows already known until they reset, but only while at least one of them shows any use or is blocked by `VALIDATION_REQUIRED` (when all are at 0% and none is blocked, the plan reads as unmetered), and a flagship window kept without a plain Gemini one counts as plain Gemini, and on a Workspace plan the ACP probe's Gemini reading is never used (neither when the summary is down nor when it omits the Gemini group). With the switch off no Cloud Code endpoint is called at all, and an account without a stored project shows an error and gets no grants. Completions never use these endpoints.

Callers that lease a token from `/v1/grants/antigravity` report how it fared to `/v1/grants/antigravity/feedback` (`outcome`: `rate_limited`, `quota_exhausted`, `unauthorized`, `validation_required`, `invalid_argument`, `ok`, or the record-only `usage`; §1 lists what each does, in the same words as here for `invalid_argument`). `invalid_argument` (Google's `400 INVALID_ARGUMENT`) locks nothing on its own: once 2 distinct sessions report it for the same account and `model` within 10 minutes, that (account, model) pair is paused (a transient lock: 10 minutes, doubling for each repeat within 2 hours, up to 1 hour; never a quota statement). Reports while the pause runs are dropped. Signing the account in again, or removing it, forgets the pair's reports and repeats at once. A clean turn pill-router serves on the pair while its pause still runs lifts the pause and forgets its repeats too, as proof the pair works; one after the pause has ended keeps them, so the next pause within 2 hours still doubles. Such reports must carry `model` and the caller's stable per-thread `session`: without a session they fall back, best effort, to the leased `access_token` (shared by every session on the account's current token), and with neither they do not count. The response's `locked` is true while any lock holds the account, or the account for the reported `model`. A report on a token leased while the account held a different Google account, or whose credential has since been removed, is kept only when its outcome is `usage` (§1).

### Remote Sign-In Flow (Web Portal + MCP)
Because `pill-router` may run headless on a remote server, every subscription provider supports a two-step remote sign-in state machine:
1. `account_signin_start(provider, label)` → returns `{ flow_id, kind: "oauth_url" | "device_code", auth_url, user_code?, expires_at, instructions }`. A new account's `label` follows the rename rules (trimmed, 1-128 characters, no control characters, unique per provider ignoring case, else `conflict`) and is checked before any flow starts; a blank label uses the generated account id, and a re-sign (`account_id`) keeps the account's own label. Optional `http_oauth_enabled` sets the new account's plane: left out, a new Claude Code account starts on HTTP OAuth (tool-calling clients need it) and every other provider ACP-only; `true` for Antigravity/Muse is a `compliance_violation`, and any value with `account_id` is `invalid_request` (a re-sign never changes an existing account's setting, including an explicit `false`).
2. `account_signin_complete(flow_id, callback_url_or_code)` → exchanges/verifies credentials, stores tokens in the encrypted vault, runs an initial quota/profile probe, and marks the account active.

---

## 3. Custom API Providers (1 to N)

Users can register any number of custom API providers and keys:
- **Dialects:** `openai_chat`, `openai_responses`, `anthropic_messages`, `gemini_native`.
- **Capabilities per provider:** base URL, encrypted API key (or multiple keys per provider), custom headers, model alias map (`canonical_model -> upstream_model`), optional param transforms (e.g., strip unsupported thinking fields, enforce standard service tier), rate-limit/retry HTTP status policy, circuit breaker thresholds, and **daily / monthly USD spend caps** (auto-trips to the next tier when hit).
- **Pool strategies** (the tier's `strategy`; same names as §4):
  - `strict_priority` (lowest provider `priority` first, default `0`, then listed order; what `optimal_default` resolves to for API pools)
  - `weighted_lb` (smooth weighted round-robin by provider `weight`)
  - `lowest_latency_ewma` (lowest EWMA time to first token; a provider with no sample counts as the mean of the others)
  - `lowest_cost` (cheapest blended $/1M tokens from `pricing`, input:output 3:1; a provider with no `pricing` counts as $0 and sorts first)
  - `least_active_sessions` (fewest in-flight requests, then priority)
  - Any other strategy on an API tier orders by priority. Under every strategy, a provider whose per-model circuit breaker is open or whose spend cap is reached is skipped.

---

## 4. Canonical Model Routes & Internal Quota Bucket Graph

Clients request a canonical model name (e.g., `claude-opus-5-5`, `gpt-6-astra`, `gemini-4-neon`). Each canonical model owns an ordered list of **Tiers**, where each tier is either a **Subscription Pool** (e.g., 5 Claude Code accounts, or 2 Antigravity accounts drawing from `claude_gpt`) or a **Custom API Provider Pool**.

**Resolution order:** explicit `[[models]]` (name, then alias) > **discovered** models (stored in SQLite, never in the config file; a model a subscription account discovered routes to subscription tiers only, and when a built-in wildcard gives the name to a provider (its owner, say Claude Code for a `claude-` id that Antigravity listed) that owner always takes the first tier, whether or not it listed the name itself, with the other discovering providers following as fallbacks and no provider repeated; otherwise opt-in API providers with `discovery.enabled`, filtered live by `include`/`exclude`) > **wildcards** at request time only (custom `[[catalog.wildcards]]` in order, then case-sensitive built-in prefixes `gpt-`/`o1`/`o3`/`o4`/`codex-` → Codex, `claude-` → Claude Code, `gemini-` → Antigravity (image models excluded), `muse-` → Muse, each only with an enabled account). Wildcard names are limited to `[A-Za-z0-9._:@+-]` with no `..`. Wildcards are never listed by `/v1/models` or `/v1/capabilities`. A definitive upstream `model_not_found` for the requested model, or a harness rejecting the name on every account, puts a wildcard model in a bounded negative cache (`catalog.negative_cache_ttl_secs`): repeats answer `404` without reaching an upstream. A harness rejecting a model locks only that `(account, model)` pair, never the whole account; plan refusals, `429`, `5xx`, `401` and `403` never feed the negative cache. On a **discovered** route, a definitive upstream model-not-found (a `400` or `404` whose structured error names the model) on an HTTP OAuth attempt instead hard-locks only that `(account, model)` pair for one hour, never the account and never the negative cache, and the walk moves on to the next target; if every target refuses, the client gets the last upstream answer with its own status. A transient harness failure locks only the `(account, model)` pair on a wildcard route, and on a subscription-discovered route when no account of the failing account's provider listed the model (the owner tried first on a guess); on explicit and API-provider-discovered routes it locks the account as before.

**Live model discovery.** A background pass at startup (never delaying it) and then every `catalog.poll_interval_secs` (default 900) asks each source which models it serves, at most 4 at a time with a 15 s budget each: Codex accounts (`GET {pollers.openai_base_url}/backend-api/codex/models?client_version=<v>`, OAuth token, sent as the Codex CLI: `user-agent: codex_cli_rs/<v>`, `originator: codex_cli_rs`, `openai-beta: codex-1`, `accept: application/json` and `chatgpt-account-id` when the account has one; `<v>` is `pollers.codex_client_version`, default `0.176.0`, because the list hides models that need a newer client; set it to 1-64 characters of `A-Z a-z 0-9 . _ + -`, blank meaning the default; `supported_reasoning_levels` / `default_reasoning_level` become efforts; hidden entries skipped), Claude Code accounts (`GET {pollers.anthropic_base_url}/v1/models?limit=1000`, OAuth token, `accept: application/json`), and API providers with `discovery.enabled = true` only (dialect default path, or `discovery.models_path`, joined onto `base_url`; the list URL must keep `base_url`'s scheme, host and port before the provider's key is attached; the request carries the same headers as the provider's completions: dialect auth from its first stored key, if any, then its custom `headers` replacing same-named ones case-insensitively; Gemini keys go in `x-goog-api-key`, never the query string; an OpenAI-style list's efforts come from `supported_reasoning_levels`, `reasoning_efforts` or `supported_reasoning_efforts`, else flat `supported_efforts` / `efforts`, and its default from `default_reasoning_level` or `default_reasoning_effort`, else `default_effort`). Discovery uses its own client that never follows redirects and ignores proxy environment variables. A model list answering `401`/`403` is a plain error: it never triggers an OAuth token refresh. The background pass runs only while `pollers.enabled = true`; a manual refresh works either way. Antigravity and Muse are never asked over HTTP. Antigravity accounts are listed actively, side by side with the HTTP sources and under their own lock (a refresh with no Antigravity account in scope never waits on a probe): each enabled account gets one ACP probe of its server, the account's token renewed first when expiring, as many at a time as the quota poller has probe slots (two), each probe taking a slot first, with a 300 s budget that includes that wait. Catalog probes and quota polls share those two slots, first come first served, so a quota poll may queue behind up to two catalog probes (each at most 45 s); its own budget starts only once it holds a slot, so the wait never times it out. A probe sends `initialize` and `session/new`; when the session advertises a separate effort option (agy's `thinking_level`, category `thought_level`), it then switches the model option (`session/set_config_option`) to each other offered model, at most 15, to read that model's own effort options. On a Workspace seat (plan tier `ws-*`), or on any seat whose last polled quota marks the Claude/GPT family as not included in its plan, it only switches to Gemini models, never to one the plan excludes (a switch sends no prompt, so it never bills). Switching stops once 35 s of the 45 s probe budget are spent (a quarter of the budget kept, at most 10 s), or when one switch has not answered within 10 s; the lists and the efforts read so far are kept. It never sends a prompt. The efforts of the `thought_level` option belong to the session's current model only; a model whose efforts were not read keeps none, never another model's. The server's own model list (`fetchAvailableModels` in its debug log) replaces the account's *poll* rows, only when the probe saw one; the models `session/new` offered, with their efforts, are added or refreshed as *passive* rows. Each source's answer is stored as soon as it arrives, so a slow probe never delays an HTTP list. So a model Google starts serving is listed within an hour, or at once on a manual refresh: a background pass probes an account again only an hour after a probe listed its models (or after half of `catalog.stale_ttl_secs`, when that is shorter, so its rows never go stale between probes); a failed probe is retried on the next pass, each further failure in a row doubling the wait (two pass intervals, then four, ...) up to that same cadence (a listing, a sign-in or a re-enable clears that backoff), and a manual refresh always probes. Each probe that planned model switches logs one `info` line with the account id and how many switches it planned, how many answered, and whether switching was cut short (`switch_timeout`, `budget` or `probe_ended`). Accounts quota-polled through `pollers.antigravity_status_command` are probed for models all the same. Without an Antigravity server installed, the account is reported under `passive_sources`; Muse is always passive. A failed probe is reported in plain words (sign-in needed, no answer in time, no models listed). A quota poll that falls back to a probe records the same two lists the same way (poll rows and passive rows), and the models any harness offers in ACP `session/new` during routing are captured passively (no extra RPC). A passive write that brings no efforts for a model keeps the efforts and default effort its row already has (these writers read the efforts of the session's current model only), so a model keeps the efforts a catalog probe read for as long as it is offered (each passive write refreshes the row, so it only goes stale once no writer offers the model), even after the model stops advertising them. Rows record their origin: a good poll answer replaces the source's earlier *poll* rows (persisted first), while passively captured rows are only added or refreshed and never removed by a poll; where a source has both for one model, the poll's efforts, default effort and display name win and the passive row only fills what the poll left empty. A failed answer (transport error, timeout, HTTP error, rejected credential, bad JSON, missing credential, a list with no usable id) keeps every row the source listed before. Display names are trimmed, stripped of control and invisible formatting characters and capped at 128 characters. Each pass prunes rows older than `catalog.stale_ttl_secs`. Discovered models are never written to the config file.

**Reasoning efforts.** `[[models]]` may set `efforts = [...]` (each 1-32 characters of `a-z 0-9 _ -`, no duplicates) and `default_effort` (one of `efforts` when both are set). `/v1/capabilities` reports, per model, `efforts` (lowest first: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra`, `persistent`, then other names in ASCII order) and `default_effort`: the explicit route values when set, else the union of fresh discovered rows for the model id or the harness / upstream ids its tiers select (subscription rows win over API provider rows), else the union of the canonical effort ladders the route's enabled API providers named in a reasoning-effort clamp retry that succeeded within the last 15 minutes under the current configuration revision (never a default; dropped when that clamp retry or a later clamped send is refused as invalid, or an effort outside the ladder is served as asked), else both fields are omitted. A `default_effort` is always one of `efforts` when both are present.

### Internal Quota Bucket Graph
- Each account owns 1..N live **Quota Buckets**:
  - `five_hour` (rolling 5h session window)
  - `seven_day` (7d weekly window)
  - `scoped_weekly:<model_or_family>` (e.g., Anthropic Fable allowance with `allowance_of_weekly` share, or Antigravity family buckets like `claude_gpt`, `gemini_argon`, `gemini`)
  - `spend_cap` (optional OpenAI business individual spend cap)
- Every `(account, model)` edge links to the exact bucket(s) it draws from.
- Internally, every completed request records **per-model burn** (`requests`, `input_tokens`, `output_tokens`, `reasoning_tokens`, `cache_read_tokens`, `cache_write_tokens`, `api_equiv_usd`, `bucket_delta_pct`) in hourly SQLite rollups, so shared-bucket accounts still expose exact per-model attribution and cache-hit rates.

### Optimal Default Routing Policies (Overridable per Tier)
- **Claude Code:** `soonest_7d_reset` (drain expiring weekly capacity first, spilling on 5h saturation, preserving session affinity).
- **Codex:** `soonest_7d_reset` + spend-cap awareness + reset-prep hints for accounts holding `restarts_week` credits.
- **Antigravity:** `family_soonest_reset` (evaluates the exact family bucket for the requested model; auto-excludes `VALIDATION_REQUIRED` and ineligible tiers).
- **Muse:** `most_remaining` (spreads across remaining allowance & concurrency).
- **All selectable strategies:** `optimal_default` (the default; resolves per provider as above, `strict_priority` for API pools), `soonest_7d_reset`, `soonest_5h_reset`, `family_soonest_reset`, `most_remaining`, `least_active_sessions`, `strict_priority`, `weighted_lb`, `lowest_latency_ewma`, `lowest_cost`. These are the exact wire names in config, Admin REST, MCP and the portal; parsing also accepts the legacy aliases `soonest7d_reset` / `soonest5h_reset`.

---

## 5. Protocol & Proxy Fidelity Guarantees

1. **Session Affinity & Prompt-Cache Protection:**
   - Extracts session key from ACP `sessionId`, headers (`x-session-id`, `x-opencode-session`, `x-claude-code-session-id`, `x-session-affinity`), or body (`prompt_cache_key`, `session_id`, `conversation_id`, `metadata.user_id`).
   - Short-lock wait (configurable, default up to 8s) for transient upstream glitches so a warm prompt cache isn't evicted prematurely; immediate failover on hard quota exhaustion or non-transient errors.
   - **Org-aware warm failover** (`[affinity] prefer_same_org_failover`, default `true`; **Claude Code only**): Anthropic shares prompt caches across the seats of one organization, so when a *warm* session bound to a Claude Code seat fails over (and for the runtime fallbacks behind its sticky hit), seats of the same Anthropic organization (`provider_org_ref` account meta) move ahead of other Claude Code seats, inside the same routing priority band and planner hint weight only. New bindings, cold sessions (idle past `warm_cache_ttl_secs`, their cache expired), cold rotations and plan refusals (`MODEL_UNSUPPORTED`, likely organization-wide) are never steered by organization. Other providers' organization refs (e.g. Codex workspaces) are recorded and logged only. A re-sign-in that cannot prove the same identity forgets the account's organization until the next poll.
   - **Warm-session admission smoothing** (quota-reset strategies `soonest_7d_reset`, `soonest_5h_reset`, `family_soonest_reset` only — which `optimal_default` resolves to for Claude Code, Codex and Antigravity; Muse and API pools are unaffected): inside a priority band and behind planner hints, accounts whose live 5h window has less than `five_hour_headroom_floor_pct` (default `15`) left go after healthier ones, then accounts go in buckets of `max_warm_sessions_per_account` (default `12`) warm sessions. Sessions already bound to an account are never moved. `0` turns either knob off; other strategies are unchanged.
   - The `pill_router::cache_diag` log line carries `org_cohort` (`o1_<12 hex>`, a keyed digest of the serving seat's organization; empty when unknown or `x-pill-private`). Response headers and the cache-diagnostics ring are unchanged.
   - **Monotonic lock guard:** Every request stamps `sent_at`. An older in-flight `200` (`sent_at < lock.rejected_at`) never clears a fresher `429` quota lock.
   - **Local `503` retry hint:** The router's own `503`s — plan-time `no_capacity` (chat endpoints and `/v1/images/generations`), client-side-tools `no_capacity`, and every-target-failed — carry `Retry-After` (whole seconds) and `retry-after-ms`, both rounded up and always together. They name when the first target the request passed over or tried can serve again: a router lock ends (an upstream `Retry-After` / `retry-after-ms` sets that lock), a quota window resets, an API model's open breaker closes, or a spend cap rolls over (only when spend already recorded has reached it; a $0 cap is a pause and never does). Targets no clock brings back (disabled, resting, broken, needing sign-in, plan refusal, a $0 spend cap) are ignored. There is no header when any target may serve now or at an unknown time (it failed without a lock, or its quota has no known reset), or when the wait is over 300 s. A locked API model counts until both its lock and its open breaker have ended. For a request with client-side tools, every one of these `503`s counts only targets that can run them; when only ACP-only accounts were left to refuse the tools and no target that can run them is merely out for now, the answer is the non-retryable `400` `client_tools_unsupported` instead. An API provider paused by a $0 spend cap, locked or not, counts there as a disabled one does (the `400`); one that has reached a nonzero cap keeps the retryable `503`. After Anthropic refuses a request's shape over Claude Code HTTP OAuth, no Claude Code HTTP OAuth account (tried or passed over) and no account reachable only through a harness counts toward that request's hint; when no other target could serve on a retry, the answer is a non-retryable `400` (`x-pill-router-error: oauth_terse_429_unsupported`, `x-should-retry: false`), and an API provider paused by a $0 spend cap, like a disabled one, is no such target. The out-of-credit `503` keeps its own `Retry-After`. The upstream's own header is never passed through, and the error body is the same with or without the hint.
2. **Empty & SSE-Embedded Error Failover:**
   - Streams are buffered in a small pre-commit peek window until real progress arrives: a text, thinking or tool call delta, image output, a policy refusal (refusal text, or a content-free policy stop such as Anthropic `refusal`, OpenAI `content_filter`, Gemini policy `blockReason`/finish reasons, or ACP `refusal`), or an opaque provider block (Anthropic server-tool, MCP, code-execution and compaction blocks, non-empty `redacted_thinking`, a non-empty Anthropic thinking signature (omitted thinking), OpenAI Responses opaque/encrypted items, and Chat Completions `reasoning_details` with a non-empty encrypted payload or signature, except `google-gemini*` thought-signature entries). A signature alone from other families is not progress, so a Gemini reply that is only a signed empty part still fails over, both natively and behind Chat Completions (`google-gemini*` `reasoning_details`). SSE-embedded capacity/overload errors transparently retry or fail over to the next eligible account/tier without corrupting client state.
   - Policy refusals pass through to the client as they are: no failover, quota lock, transient strike or breaker failure.
   - A decoded reply with no content that stops on its token budget (`max_tokens` / `length`) after spending output tokens is a real truncation: it commits with its stop reason and a metadata-only log line, never failing over. With zero or unreported output tokens it stays an empty completion.
   - A decoded empty completion logs metadata-only diagnostics (stop reason, token counts, body kind, event kinds, upstream request id; never prompts, body bytes or credentials) and fails over without locking or penalizing the target. Empty attempts are capped at 2 across tiers, then the client gets `502 Bad Gateway` with `x-should-retry: false` (a single-target pool returns a retryable `503`). A 2xx HTTP upstream body that does not decode as the API (a login or error page) is logged as a non-API 2xx response and stays a transient failure.
3. **Preserve Thinking & Thought Signatures:**
   - Lossless passthrough of reasoning/thinking blocks across Anthropic, OpenAI Responses, and Gemini formats.
   - Family-scoped thought-signature store (`claude` vs `gemini` vs `openai`) with in-memory LRU + SQLite persistence; never replays a signature across incompatible families; separates private/unlogged requests from logged captures.
4. **Server-Side Compaction:**
   - First-class `/v1/responses/compact` support including headerless response classification (sniffs initial bytes for SSE vs JSON without losing bytes).
   - Preserves Anthropic compaction headers/betas and streaming/non-streaming semantics.
5. **Image Generation & Multimodal:**
   - Dedicated `/v1/images/generations` plus chat-embedded image generation models.
   - Automatic remote image URL → base64 prefetch for upstream providers that cannot fetch remote URLs.
6. **Cache-Rate Telemetry:**
   - Computes `cache_hit_rate = cache_read_tokens / (input_tokens + cache_read_tokens + cache_write_tokens)` per model, account, provider, and overall.
7. **Codex Web Search (`POST /v1/alpha/search`):** see below.

### Codex Web Search (`/v1/alpha/search`)

Codex 0.179+ runs its standalone web search (`web.run`) as one non-streaming JSON call.

- **Routing:** by the body's top-level `model`, through the same aliases, allowlists, pools, health and failover as `/v1/responses`. The session's binding is read (a bound account goes first) but never changed: planning is read-only, and a search commits no binding, prefix-diagnostics lane or account-switch event.
- **Targets:** Codex HTTP OAuth accounts call `/backend-api/codex/alpha/search` with the client's `originator`, `version` and `user-agent` (else `codex_cli_rs`, `pollers.codex_client_version` or `0.179.0`, and `codex_cli_rs/{version}`). Enabled OpenAI Responses API providers call `{base_url}/alpha/search`. Every other dialect, ACP-only account and harness backend is skipped ("web search is not supported …").
- **Body:** passed through as sent except `model`: no Codex `/responses` normalization, no provider transforms, no effort clamp. The reply (`output`, `encrypted_output`, `results`) is returned as received.
- **Failures stay with the request.** A failed search never sets `needs_signin` (an account with no stored credential is still flagged, as on every endpoint: that is a fact about the account, not the search), never locks the account, the `(account, model)` pair or the API model, opens no breaker, records no credit note, never reads or applies the reply's `x-codex-*` rate-limit headers, never refreshes a token after a 401, never caches the model as unknown, and never learns or applies an effort clamp. `/v1/responses` and `/v1/responses/compact` are unaffected. A rate limit, overload or network failure locks only the target's search key (`search:acct:{id}`, `search:api:{provider}:{model}`; upstream `Retry-After`, else 5 s), so repeated searches back off from that target alone. Every failure, a 404/405/501 (no search endpoint) included, fails over to the next target; the operator error log records `search_auth`, `search_refused`, `search_no_endpoint`, `search_bad_request` or `search_unavailable`.
- **Client answers.** Past the router's own key gate (below), a search never answers `401`, `402` or `429`, and never relays upstream text: older gateways read those statuses as a sign-out of the router, a spent credit lock or a model lock. The gate itself never answers a search `429`. The body is the router's own OpenAI-shaped error naming the client's model.

| When no target serves the search | Status | `error.type` |
| --- | --- | --- |
| Some target may serve later (rate limit, quota, credit, overload, network, locked, out of capacity) | `503` + `Retry-After` when known (as the local `503` hint above, search-capable targets only) | `overloaded_error` |
| Else, a target rejected the request body itself (upstream `400`/`413`/`415`/`422`, not a plan or model refusal) | `400` | `invalid_request_error` |
| Else: every target refused it (`401`/`403`, a subscription's `402`, plan refusal, unknown model, no search endpoint) | `502` + `x-should-retry: false` | `api_error` |
| No target on the route could ever serve search (none capable, or only disabled, resting, broken or plan-refused ones) | `400` | `invalid_request_error` |
| Malformed JSON or no `model` | `400` | `invalid_request_error` |

A final guard rewrites any `401`/`402` that would still reach the client to `502` and any `429` to `503` (keeping `Retry-After`).

The router's own data-plane key gate runs before any routing. For a search it answers:

| Gate check | Status | `error.type` |
| --- | --- | --- |
| Missing, wrong or expired router API key (a real failure of that key, as on every `/v1/*` endpoint) | `401` | `authentication_error` |
| Key over its `rate_limit_rpm` | `503` + `Retry-After` (seconds until the key's oldest request leaves the 1-minute window) | `overloaded_error` |
| Key over its monthly USD cap | `503`, no `Retry-After` (the cap lifts only at the UTC month's rollover or when the operator raises it; no honest short wait exists) | `overloaded_error` |

Both `503`s carry the router's own text and never the key or its spend. Every other path (`/v1/responses`, `/v1/responses/compact`, …) keeps the gate's `429 rate_limit_error` and `429 budget_exceeded`. The router's other local refusals answer as on `/v1/responses`: a key's model allowlist or the remote-subscription refusal (`403`), and an unknown model (`404`).

---

## 6. Smart Banked-Reset Optimizer (Auto-Consume ON by Default)

### Grant Model
Each subscription account exposes 0..N normalized `BankedGrant` records:
- `id`, `account_id`, `provider`, `label`
- `scope`: `all_models` | `scoped(model_or_family)`
- `clears`: subset of `["five_hour", "seven_day", "scoped_weekly"]`
- `gives_back_weekly`: `bool` (Anthropic scoped grants returning consumed weekly share)
- `restarts_week`: `bool` (`false` for Anthropic — keeps existing reset timestamp; `true` for OpenAI — resets 7d clock to `now + 7d`, forfeiting the upcoming natural refill)
- `requires_limit`: `bool` (must be at/near limit before provider accepts redemption)
- `starts_at`, `expires_at`, `cooldown_until`, `usable_now`, `paused`, `unavailable_reason`, `resets_left`

### Capacity Calibration & Demand Forecast
- Values usage at API-equivalent list prices: a route's configured API provider pricing when it has token prices, otherwise built-in reference prices per model family. Subscription usage recorded without a value is valued from its tokens; free API providers stay free.
- Learns API-equivalent USD per full 7d and 5h window per plan tier from measured history (`spent_since_window_open / utilization_frac`, median across accounts), falling back to nominal tier weights until calibrated. Antigravity takes readings per quota family (one capacity per tier); readings count per account and family, family tiers never set the ratio other tiers borrow, and readings below 5% of the tier's nominal window value are ignored. Readings are tied to the window they were taken in and judged in the order they were taken: a later reading of the same window at higher utilization counts only when the value recorded since the last kept reading passes the same 5% floor for the extra share, so use the router never sees cannot drag capacity down. A same-window drop (a redemption that keeps the window's clock: at least 5 points below the previous reading, even to 0%) starts a new segment: the drop itself gives no estimate, and later readings in that window are valued from the value and utilization added since the drop. Smaller dips are poll jitter and stay in their segment. The bounded reading history never evicts a drop still in use or the reading just before it.
- Builds an hourly demand profile over a 14-day (or 30-day) horizon blending 24h recent burn (60%) and 7d baseline (40%) modulated by the 7-day hour-of-day shape.
- Adds quota-observed burn for usage the router never sees (direct token leases): when an account's active window shows use that the value recorded in it does not explain (under 10% of `used share × window value`, or a full window valued below the 5% nominal floor), the unexplained part is added as a steady burn over the window's age. When an earlier reading of the same window sits at least 5 points lower, the rise since it must pass the same two checks on the value recorded since it, so value recorded early in a window cannot hide a later leased rise. After a same-window drop only the segment since it counts: used share, recorded value and burn time run from the drop (at least 6h for a weekly window, 1h for 5h), and a snapshot that is itself the drop adds nothing. Readings repeat each other (dedup between the live snapshot and history) only inside that active segment, so use after a drop that revisits a pre-drop percentage drops neither reading.
- Runway reads honestly: `"3.8 days"` when subscriptions run dry inside the horizon, `"14+ days"` when they cover it, and no countdown without demand (`"No usage yet"` in the portal, `"No recent usage: …"` in the planner summary and `quotas_summary` headline). Providers that run dry are listed first.

### Horizon Beam-Search Optimizer
Runs every 5 minutes (and on demand after quota changes). Searches grant-redemption schedules over the planning horizon with bounded beam width (`W = 24`) to maximize:

```
NetValue(schedule) =
    avoided_shortfall_usd               // paid API avoided, or API-equivalent unmet demand served without a fallback
  + recovered_working_hours * value_per_hour
  - forfeited_natural_refill_usd        // penalizes premature OpenAI restarts_week
  - unused_grant_opportunity_cost       // favors spending expiring grants before non-expiring ones
```

The beam ranks partial schedules by a discounted `search_score` (36h half-life): shortfall avoided and hours recovered count by the hour they happen, refills forfeited by the hour they are given up, and a non-expiring grant's waste over the hours its usable capacity serves demand. A live outage is rescued now rather than held for a bigger recovery days later, and among grants spendable now the one recovering most goes first. Expiry-harvest costs stay undiscounted. Reported values (`ValueBreakdown`, recommendation net values) and the `MIN_GAIN_USD` pruning of redemptions that add nothing stay undiscounted.

A scoped grant with `gives_back_weekly` (e.g. a Fable launch reset that keeps the reset date) clears its model's weekly lane and hands that use back to the base weekly window (and the shared 5h window): one model's request draws on both, so the refund is counted once. A drained base week it would refund counts as a shortfall to rescue even while the scoped lane itself is not full.

**Three intelligent mechanisms:**
1. **Shortfall Rescue (5h-blip immune):** Ignores transient 5h dips that resolve within the session window; schedules a reset only when weekly capacity runs genuinely dry (or spills onto paid API fallback above the configured threshold).
2. **Expiry Harvest:** Detects grants that will expire before natural shortfall occurs and schedules them at the highest-recoverable-usage moment before `expires_at` (never wasting a grant at 0 value).
3. **Closed-Loop Reset-Prep Routing Hints:** Emits soft routing hints back to the router:
   - *Post-reset drain for `restarts_week` grants:* When an account holding an OpenAI credit has just naturally reset (`ahead > 0.75` of its week), prioritize routing to it so when it reaches limit, redeeming the credit recovers maximum net weekly capacity.
   - *Expiry prep for `requires_limit` grants:* When a `requires_limit` grant is approaching expiry, bias traffic onto that account so it cleanly reaches eligibility in time to harvest.

### Auto-Consume Policy & Safety
- **Global default: `auto_consume_enabled = true` (ON by default).**
- One-click toggle to switch globally to `suggest_only` (OFF).
- Per-provider and per-grant overrides: `inherit | auto | suggest_only | hold`.
- **Idempotency & audit:** Every redemption generates a stable `request_id` recorded in SQLite (`redemptions` table) before calling the upstream redeem endpoint; ambiguous outcomes retry with the same `request_id`, never double-spending.

---

## 7. Hosted MCP Server (`/mcp`)

Served natively at `/mcp` (Streamable HTTP, JSON-RPC 2.0) and locally via `pill-router mcp-stdio --url <router-url>`.

**Auth:** with `auth.mcp = "bearer_tokens"`, callers present an MCP token (scope `read_only` or `admin`). With `auth.mcp_accept_api_keys = true`, an unrestricted, unexpired data-plane API key (one with no `allowed_models`) is also accepted, with `read_only` scope; under `bearer_tokens` a model-restricted (or expired) key is always refused with `401`, so it cannot read models or routes outside its allowlist through control-plane tools. With `auth.mcp = "none"`, no credential is checked on `/mcp`.

### Tool Catalog (Full Control-Plane Parity)
- **Accounts & Sign-In:**
  - `accounts_list` — list all subscription accounts, status, `needs_signin`, `validation_required`, `expiring_soon`, active buckets
  - `account_signin_start` — begin remote OAuth / device-code flow (optional `http_oauth_enabled` for a new account; Claude Code defaults to `true`)
  - `account_signin_complete` — complete remote sign-in with callback URL / code
  - `account_health_check` — trigger live quota/auth probe on one or all accounts
  - `account_probe` — one isolated validation turn on an account (disabled ones too; §11). Optional `model` runs exactly that model, with no fallback and never another model: a route serving the account by name or alias (explicit or discovered) runs as its harness model, or as the name given when the route names none; otherwise a model id the account serves (one a routed model serving it runs as, or one its own fresh discovered model list offers) or a name a wildcard routes to the account's provider (the built-in `gemini-*`, `claude-*`, `gpt-*` … rules while `catalog.wildcard_enabled`) runs as given. One the account's plan excludes, or that nothing routes to the account (e.g. a `gpt-*` name on an Antigravity account), is refused with `invalid_request` (400) before any turn; a harness that refuses the model reports `model_disabled`, which is no evidence about the account. Returns `{ok, error_class, error, latency_ms, model, at, account_health}` (`model`: the model that ran); `not_implemented` (501) for a provider without a probe. Admin REST: `POST /api/accounts/{id}/probe` with an optional JSON body `{"model"?}` (an empty body is fine; CSRF-guarded like `/health`)
  - `account_toggle` — rename an account (`label`: trimmed, 1-128 characters, no control characters, unique per provider ignoring case, else `conflict`; the id, credential, grants and routing pools are untouched), enable/disable it, set its `routing_priority` (`use_first | normal | save_for_last | rest`; `rest` takes no requests, its sessions move elsewhere, and dashboards and the planner count it as serving nothing), or toggle opt-in `http_oauth_enabled` (rejected for Antigravity/Muse). Admin REST: `PATCH /api/accounts/{id}`
  - `account_remove` — remove account and wipe vault entry
- **Quotas & Banked Resets:**
  - `quotas_summary` — human-readable runway, pooled capacity across all models/providers, cache hit rate, attention flags, plus truthful `capacity` (each account bounded by its tightest window, pools weighted by plan tier, trapped weekly share, next unlock), `next_up` per lead model and `usage_24h`
  - `quotas_forecast` — hourly projection with and without resets over `horizon_hours` (`1..=720`, wins over legacy `days`), optionally narrowed by `provider` / `group`: usable share and outcome per hour, per-account swimlanes, unlocks, waste risks and paid-API spill. Read-only what-if: `demand_multiplier` (`0.25..=4`, else `400`), `offline_accounts` (account ids simulated as offline; `404` if unknown) and `preview_grant_id` (a banked grant simulated as used now; `404` if unknown) run one fast pass with no reset search and add `what_if` (`demand_multiplier`, `offline_accounts`, `preview_grant_id`, `delta`: runway before/after in hours, `hours_gained`, paid API before/after/delta, plain-English `summary`); without them the result is unchanged and has no `what_if`. Admin REST: `GET /api/forecast` (`offline_accounts` comma-separated)
  - `resets_plan` — full optimizer output: actionable recommendations, plain-English explanations, expiry harvest alerts, routing hints
  - `reset_spend` — redeem a specific grant now (idempotent `request_id`). With `dry_run: true` (Admin REST: `POST /api/resets/{id}/spend?dry_run=1`) it only previews using the grant now: nothing is stored, locked or sent upstream; `404` for an unknown grant or account; a held or not-yet-redeemable grant still answers `200` with `on_hold` / `redeemable_now` and a plain-English `summary`, plus runway, paid-API and recovered-capacity figures for the grant's provider
  - `reset_policy_set` — toggle global auto-consume or set per-provider / per-grant override (`auto | suggest_only | hold`)
- **Models & Custom API Providers:**
  - `models_list` — list explicit and discovered models with their source and effective health, the wildcard rules in force, and `catalog` status (`enabled`, `wildcard_enabled`, `poll_interval_secs`, `stale_ttl_secs`, `last_refresh_at`, `discovered_count`)
  - `models_catalog_refresh` (admin) — ask providers for their model lists now: every source, one `source_kind` (`subscription` | `api_provider`) or one `source_id`. Returns `{enabled, refreshed_sources, discovered_models, pruned, last_refresh_at, errors: [{source_kind, source_id, message}], passive_sources}` with ids, counts and plain error words only. Admin REST: `POST /api/models/refresh` (same optional JSON body)
  - `model_route_get` / `model_route_set` — inspect or configure ordered tiers & strategy per model (plus optional `efforts` / `default_effort`: left out, the route keeps its current values, except that a new `efforts` list drops a default it no longer contains; `null` or `[]` clears them). Optional `provider_upstream_models` (`{provider_id: upstream_model | null}`) sets, in the same config write as the route, the upstream model each named API provider sends for this route (`model_aliases[model]`); `null`, a blank name or the route's own name removes the mapping, providers left out keep theirs, and an unknown provider id fails the whole write. A Custom APIs tier must name at least one provider. Admin REST: `PUT /api/models/{model}` (a slashed model id is sent as `%2F`)
  - `api_provider_list` / `api_provider_upsert` / `api_provider_delete` — manage custom API providers, keys, aliases, caps, LB inputs (`weight`, `priority`, `pricing`). Admin REST: `POST /api/providers` adds only (`409 conflict` if the ID exists); `PUT /api/providers/{id}` adds or updates, like the tool.
  - `api_provider_models` (admin) — one API provider's model list right now, for picking a model by hand: the same host-locked, no-redirect request as discovery (`discovery.models_path` or the dialect default, the provider's own headers and first key), whether or not discovery or the catalog is on, bounded by the 15s source timeout, never waiting for a catalog pass and never adding the models to the catalog. Answers are kept in memory for 5 minutes (64 providers at most), keyed by the provider and its dialect, base URL and list path, dropped when the provider is saved or deleted, and skipped with `refresh: true`. Returns `{provider_id, models: [{id, display_name?, image_generation, efforts?, default_effort?}], cached, fetched_at, truncated?}`, ids trimmed, each once, sorted, at most 5000; errors are plain words (`502 upstream_error`, `404` for an unknown provider) and never carry keys or upstream bodies. Admin REST: `GET /api/providers/{id}/models[?refresh=1]` (`Cache-Control: no-store`)
  - `route_test` — dry-run (or live probe) showing exact tier/account selected, affinity match, and fallback chain
  - `route_preview` — read-only: the target that serves a model next, up to 3 alternates, and a plain-English reason for every skipped target with `resets_at`, the time the router would next admit it (the later of its spent windows and locks, a model-only lock included; for a locked API, the later of its lock and the end of an open breaker on its model; for an API the pool skips, its open breaker's end or its reached spend caps' roll-over, as the 503 `Retry-After` reads them; null when no time is known or for a $0-cap Paused API)
- **Observability:**
  - `usage_stats` — per-model internal burn, cache-hit rates, subscription API-equivalent value vs. paid API spend
  - `usage_series` — zero-filled hourly (up to 168h) or daily usage series grouped by `target`, `model` or `provider` (top 8 plus `other`)
  - `errors_recent` — recent failures separated into `upstream` vs. `local` provenance. Each names its caller as closed enums only: `client` (`codex-cli`, `claude-code`, `sdk`, `other`; `unknown` for background and harness-layer rows; `null` on rows from before schema v9) and `session_source` (`acp_session_id`, `header`, `body`, or `null`), never a User-Agent, session key, email or address. With `rollup_hours` (1 to 168) the reply adds `rollup: {hours, since, rows: [{hour, client, model, kind, count}], truncated}`: failure counts per UTC hour, the current one included, newest hour first, at most 2000 groups. Admin REST: `GET /api/errors?limit=&rollup_hours=`
  - `diagnostics_cache_recent` — recent served replies' prompt-cache diagnostics, newest first, from a bounded in-memory ring (8192 entries, never persisted, never holding `x-pill-private` replies): look up by the `message_ids` clients received (at most 256, each at most 128 bytes), `since_ms` (inclusive) and `limit` (default 200, 1 to 1000). Each entry holds the client-visible message id (the upstream's on passthrough; the one the router's translation wrote or minted otherwise), cache lane digest, route switch reason, transport, mode, prefix and breakpoint digests, previous-prefix match, cache read/write tokens (with the 5m/1h write split) and timing; never prompt text, account ids or session keys. Admin REST: `GET /api/diagnostics/cache-recent` (`Cache-Control: no-store`)
  - `events_recent` — plain-English activity log, newest first (`limit`, `kind`, `account_id`, `provider`, `since`, paging by `before_id`): account switches, accounts paused at their limit or after repeated failures, banked resets used, paid-API spill behind subscriptions (one line per spell), sign-in alerts and operator changes. Summaries carry no upstream payloads, lock codes or secrets. Admin REST: `GET /api/events`

**Cache diagnostic response headers:** every committed `/v1/*` model-inference reply (not `/v1/images/generations` or `/v1/models`) carries `x-pill-router-cache-cohort` (`c1_<16 hex>`, keyed digest of transport and serving lane), `x-pill-router-route-switch-reason` (`sticky_hit`, `sticky_wait_hit`, `new_binding`, `no_session`, `cold_rotation`, `failover_hard_lock`, `failover_transient_lock`, `failover_exhausted`, `failover_busy`, `failover_attempt_error`, `failover_transport_fallback`, `failover_removed`), `x-pill-router-transport` (`http_oauth`, `acp`, `api`), `x-pill-router-prefix-hash` (`p1_<16 hex>`), `x-pill-router-breakpoint-hashes` (`b1:<loc>:<ttl>:<12 hex>,...` for Anthropic `cache_control` breakpoints, plus `b1:auto:<ttl>:<12 hex>` for top-level automatic caching) and `x-pill-router-prev-prefix-match` (`hit`, `mutated`, `shrunk`, `none`; compared with the session's last committed turn on the same lane kind: transport, wire dialect and upstream model, so accounts of one transport and keys of one provider share it). Digests are HMAC-SHA256 under a subkey derived from the vault master key. `x-pill-private` replies carry no `x-pill-router-*` header at all and are never tracked, logged or held in the ring.

**Secret redaction invariant:** No MCP tool or Admin API endpoint ever returns plaintext tokens, cookies, or API keys.

---

## 8. Independent Optional Authentication & Vault

Three completely independent auth toggles (each can be `none` or enabled). Opening one gate never widens another: with `portal = password` and `mcp = none`, MCP is read-only unless `mcp_open_admin = true`. All browser-reachable surfaces enforce a `Host` allowlist (loopback, `public_url`, `allowed_hosts`), same-origin `Origin`, and JSON-only (or `X-Pill-Router-CSRF`) state changes. ACP ingress is refused on non-loopback binds while `auth.api = none` unless `server.allow_insecure_remote = true`.
1. **Data Plane (`auth.api`):** `none` | `api_keys` (multi-key table with optional per-key model allowlist, rate limit, monthly USD cap, and expiry).
2. **Web Portal (`auth.portal`):** `none` | `password` (Argon2id hash, HTTP-only SameSite=Lax signed session cookie).
3. **MCP Server (`auth.mcp`):** `none` | `bearer_tokens` (scoped `read_only` or `admin`; can optionally accept *unrestricted* Data Plane API keys, with `read_only` scope).

### Encrypted Credential Vault
- Master 256-bit key loaded from: `PILL_ROUTER_MASTER_KEY` env → OS Keychain (`pill-router-master-key`; only `errSecItemNotFound` creates a key, any other keychain failure fails closed) → auto-generated `0600` keyfile at `<data_dir>/private/master.key`.
- Data layout: `<data_dir>/private/` (`0700`: `master.key`, `pill-router.db`) is isolated from `<data_dir>/homes/<provider>/<account>/` (`0700` harness homes). Legacy root-level files are migrated into `private/` on startup.
- Every secret stored in SQLite is encrypted with AES-256-GCM + random 96-bit nonce + AAD bound to `(record_id, secret_kind)`.

---

## 9. Web Portal UX (`pill.dev` Brand)

Built in React + TypeScript + Vite using `@ui-sdk/react` for accessible interactive controls, embedded into the Rust binary via `rust-embed`, styled strictly with `DESIGN.md` (`pill.dev` Ink/Paper/Signal, Instrument Sans + JetBrains Mono, flat 12px panels, 999px pill controls, Control Start-Edge Alignment, minimal copy, light & dark, responsive down to 390px).

### Views
1. **Overview (Runway & All-Models Quotas):** Top plain-English runway hero ("3.8 days Claude · 5.2 days Codex · 87% cache hit"), urgent action strip (accounts needing sign-in or verification), and unified all-models capacity bars across every provider and model family.
2. **Resets & Forecast:** Clean 7d/14d runway chart toggling `Without resets` vs `With smart resets`, global Auto-Consume pill (ON by default), and scannable **Reset Action Cards** (what it clears, expiry countdown, why the optimizer picked Wait / Spend now / Harvest, exact hours/USD gained, `Spend now` / `Auto` / `Hold` pills).
3. **Models & Routes:** Visual stacked tier waterfall per canonical model, reorder tiers, pick routing strategy, click `Test route`.
4. **Accounts & APIs:** Unified Accounts (Claude, Codex, Antigravity, Muse) with remote sign-in modal + Custom API Providers drawer (dialect, keys, aliases, spend caps, priority, weight, input / output price). An API pool's strategy is picked on its route tier (Models & Routes).
5. **Usage & Cache:** Cache hit rate breakdown, per-model internal burn inside shared buckets, subscription value harvested vs. paid API spend, live request/error log with upstream-vs-local badges.
6. **Access & MCP:** Independent toggles for Data Plane keys, Web Portal password, MCP auth, plus one-click copyable MCP client configs.

---

## 10. Usage Study Ledger (quota history & lease ledger)

pill-router records how every account's quota moves and how its grant leases fare. The record is observational: it never steers routing. It lives in two append-only SQLite tables (schema v7):

- **`quota_history`**: one row per account, per poll, per window. A row is written only when a value changed, or as an hourly heartbeat (`heartbeat = 1`). The reset of a window at 0% is ignored, because an unstarted window's reset floats.
  - `source` is `summary` (the provider's windows as polled), `probe` (windows an ACP probe read) or `per_model`. A `per_model` row is one model's own window, from Cloud Code `retrieveUserQuota` on Workspace plans; it keeps `remaining_fraction`, `remaining_amount` and `token_type` as Google sent them, and each model and token type is its own series.
  - `bucket` is the bucket key (`family_five_hour:gemini`), or the model id for `per_model`.
  - Windows a poll carried over from an earlier poll are routed on but never written as readings: stored windows after a failed read, or a probe's preserved layout.
  - Each row also has `plan_tier`, `used_pct`, `resets_at` and `eligible`.
- **`lease_ledger`**: `kind` is one of:
  - `lease`: a grant went out, with `lease_id`, `model`, session digest, `node`, `expires_at` and the API key id.
  - `feedback`: every report (§1), with its `outcome`, raw fields, `usage`, interval, `report_id`, and `lease_known` (whether the token named a lease the router still knew). It is written before the report acts. A report dropped because its token was leased while the account held a different Google account, or because its credential has since been removed (§1), is not written: whatever `usage` it carried is not counted (the lease's earlier `usage` reports were).
  - `limit`: one row when a quota limit begins for an account and model, never one per report. It comes from grant feedback (`quota_exhausted`, or the quota banner) or from a data-plane ACP turn that hit a hard quota lock (any subscription provider). No new row is written while that account and model's last limit is still open and still hard-locked: its `lock_until` lies ahead (or, with no known end, it is under an hour old) and the router's hard lock on the account still holds (or, on a Claude Code account, that model's weekly allowance is still spent). A lock a poll healed early lets the next limit be recorded as a new one. Data-plane rows set `reason` to `usage_limit_reached` or `quota_exhausted`.
  - `lock` / `unlock`: each lock install or change, and each early release, on an account or account model, with its kind, end and reason.
  - `attributed_at` is the time the row's tokens count: the interval start, else the row time.

Rows hold account ids only. They never hold tokens: a lease is a one-way digest. Free text is cleaned before it is stored:
- credentials, email addresses and URL query strings and fragments (including bare `plt=` values) are removed;
- Cloud Code project ids are removed in every shape Google writes them (`projects/…`, `project: …`, `"project": "…"`, `project_number:…`, `in project N`), and so is the account's stored project id, by value;
- bare Google tokens (`ya29.…`, `1//…`, `AIza…`) and every run of 10 or more digits, even inside a word, are removed;
- the result is cut to 300 characters.

Rows age out after 60 days. Quota rows older than 14 days are thinned to the last reading per window per hour, and both tables are capped in rows. Compaction runs at start and then hourly. The migration is additive: dropping both tables and the version-7 row restores the earlier schema.

**Admin-only, read-only API.** Rows are read a day at a time, so a long range never holds the database connection for long.

- `GET /api/accounts/{id}/usage-history?from&to&grain=5m|1h` returns:
  - `quota`: series per source, bucket and token type, with the last reading in each slot;
  - `leases`, `feedback` and `limit_events` (`limit`, `lock`, `unlock` rows), by when they happened;
  - `tokens`: per slot, `grant`, `data_plane` and `total` counts (`input`, `output`, `cache_read`, `cache_write`, `reasoning`, `requests`) plus `total_tokens`. Reported tokens count at their interval start. Data-plane usage is hourly, so at a 5-minute grain it falls in the slot that starts the hour.
- `GET /api/usage-study/summary?from&to` returns, per account and UTC day:
  - `tokens`: grant, data plane and total, plus `total_tokens = input + cache_read + cache_write + output`; reasoning is part of output and is never added again;
  - `tokens_by_model`, `requests`, `leases`, `limit_events` (limit episodes that began, however many `limit` rows each collected), `recoveries`, `first_limit_after_recovery_secs` and `remaining_fraction` (an hourly trajectory per window).

  Each entry in `recoveries` is one **limit episode** of one scope: a model on the account, or the whole account.
  - It opens at a `limit` row. Further limits of the scope join it (`limits`).
  - `lock_released_at` / `lock_secs` report when the episode's **first** hard lock ended: its first hard `unlock` between the limit and the recovery, else when it ran out (extensions while it was on count as the same lock). `relocks` counts the hard locks installed again after that, before recovery; each is a re-lease that failed again.
  - `recovered_at` / `recovery_secs` / `recovered_by` report the first true recovery:
    - a lease of the scope that no limit of the scope follows within 120 s; the re-lease when a lock runs out on a still-spent window is limited again within seconds and does not count;
    - or an `ok` feedback about a lease issued (or an interval begun) after the limit.
  - An `ok` or lease that names no model speaks for its lease's model.
  - Lock expiry, transient unlocks, `usage` reports and every other outcome (`invalid_argument` included) neither start nor end an episode.
  - `first_limit_after_recovery_secs` is the time from one recovery of a scope to its next limit.
  - The ledger is read from 24 h before `from` to 24 h after `to` (never past now). Episodes are built from all of it, so one crossing either end of the range is seen whole when it ends within 24 h of that end. Each episode is reported on the day it began, and only when it began inside the range.

`from` and `to` are RFC 3339 times or unix milliseconds. `to` defaults to now and `from` to one day before `to`. A range may span at most 62 days, and at most 10,000 slots per series.

## 11. Account Health (detection, validation probe, routing policy)

An account can be enabled, polled and on a paid plan, and still fail every lease within seconds (a Workspace seat whose tenant has no quota, a suspended account). Quota polls do not see this, so pill-router judges each account from what its leases and requests actually did, every `[health] interval_secs` (60).

- **States:** `healthy`, `unverified` (signed in or re-enabled, no success or passing probe yet), `suspect`, `broken`. Each account's state, reason and `since` are stored in `account_health` (schema v8): reason codes, counts and a Workspace domain only, never a token or an email.
- **Evidence:**
  - A *success* is a grant lease no failure followed within `success_quiet_secs` (120), an `ok` (or token-carrying `usage`) report about a lease, a data-plane turn that succeeded, or a passing probe. The newest success is stored per account and survives restarts; an account seen for the first time is seeded with its newest data-plane usage hour or served grant lease from the last 14 days, so a limit spanning the deploy never flags an account that was working.
  - A *failure* is a grant lease followed within that time by a grant `limit` row or a `rate_limited`, `quota_exhausted`, `unauthorized` or `validation_required` report, or a hard data-plane refusal of the whole account, counted once per reply by the router itself (an HTTP OAuth reply whose headers and body both lock the account counts once) (data-plane `limit` rows in the ledger are never read as health evidence; `grant:` locks are judged from the ledger). `invalid_argument` is a request problem and never counts.
  - An account's *epoch* is when it was first evaluated (deploy), or its last sign-in, re-enable or passing probe. Only evidence since the epoch counts: older history is never backfilled.
- **Reasons:**
  - `NEVER_SERVED` (broken): at least `never_served_failures` (10) failures since the epoch and no success on record at all. A limit on an account that has ever served is never `NEVER_SERVED`.
  - `PERSISTENT_FAILURE` (broken): no success in the last `persistent_failure_hours` (12, after the epoch) while tried at least `persistent_failure_min_attempts` (20) times.
  - `TENANT_DRAIN` (broken): the whole Workspace domain is one unit. It is drained when it has at least `tenant_drain_min_seats` (2) enabled Workspace (`ws-*`) Antigravity seats and every one is failing (at least `tenant_drain_min_failures` (3) failures since the later of its epoch and `tenant_drain_hours` (6) ago, and no success in that window) or already broken on its own evidence (a seat blocked on sign-in or verification is never part of a drain), while an account on another domain, on a plan one of its seats shares, serves. Each seat and the domain are flagged; the domain flag ends as soon as the domain is no longer drained, and each seat clears as it serves or passes a probe.
  - `SIGNIN` / `AUTH` (broken): mirror the existing `needs_signin` and `validation_required` states, and clear with them.
  - `PROBE_FAILED`: the validation probe failed, with its `error_class` (`quota`, `auth`, `permission`, `tos_suspended`, `model_disabled`, `unknown`). `auth`, `permission` and `tos_suspended`, or `quota` on an account with no success on record, make it broken. `model_disabled` (the harness would not run the probe's model for this account, e.g. "not available for the current authentication method", or says that very model does not exist: "model `x` not found", "model x does not exist", or an API `not_found_error` naming it; a "not found" about anything else (a session, a file) is not this class) is a miss of the probe's model choice, never evidence: the result is recorded, the state, miss count and backoff step stay, and a flagged or unverified account is probed again at its current step (a manual probe keeps an automatic re-check already due sooner). Any other failure (a timeout, a harness error, a quota error on an account that has served) says nothing about the account either: the result is recorded, its state stays, and a flagged or unverified account is probed again at the next backoff step (a manual probe here too keeps an automatic re-check already due sooner). No probe result ever sets or lifts the validation latch.
- **Recovery:** any real success, or a passing probe (which also starts a new epoch), returns the account to `healthy` and clears the reason. `broken` and `suspect` are sticky otherwise: evidence ageing out never heals them. A suspect account refused again is broken again, one backoff step on. A broken account that is never probed automatically (a provider outside `auto_probe_providers`, or `probe = false`) is *released* at each re-check time instead: it becomes `suspect` (routable, ranked last) with its reason kept and a new epoch, so one real success heals it and one new refusal breaks it again at the next step. A re-check is due at the next backoff step or at the account's known quota reset (a spent window's reset, or its hard lock's end), whichever comes first.
- **Validation probe:** one tiny ACP turn on exactly that account, in a throwaway session outside the pool, under `probe_timeout_secs`, on a model the account's plan includes (never a `PLAN_NOT_INCLUDED` family, so only Gemini on a Workspace seat; a seat with no such route is not probed). Its models are tried in order, the same for the same config and catalogue: `[health.probe_models]` for the provider; then, when the account's own discovered model list is known, the routed models serving it that the list offers together with the list's other models, by preference (lightest first, routed ones first within a rank), then the remaining routed ones; without such a list, the routed models serving the account by preference, then the other routed ones. The list is the account's fresh discovered rows (none while `catalog.enabled` is off, none older than `catalog.stale_ttl_secs`). Within that order the first model of each base comes ahead of other effort forms of a base already listed, so a refused base takes one try, not several. With no list, none of those preferred and nothing configured, a non-Workspace account runs the harness default, and if the harness refuses that default as `model_disabled`, the models the session itself lists follow by preference, one per base model, only well-formed ids the account's plan includes, and never the refused default in any effort form (the default being the session's model option value, else its `models.currentModelId`, each only when it names a model rather than `default` or nothing), the default counting toward the 3 tries. When the new session's model list offers any of them, the others are skipped (a pin included); a list offering none leaves them all, in order. A model is offered when the list names it or its base model, with an effort as `-<effort>` or `/<effort>` on either side (Antigravity lists bare `gemini-4-neon` and sets the effort apart, which offers `gemini-4-neon-low`). A model the harness rejects (`model_disabled` class, e.g. Antigravity's "not available for the current authentication method") gives way to the next in the same session, at most 3 models within the one timeout, those a refused `session/new` was asked for included; `model` reports the one that ran (or was tried last). It never touches grants, session affinity, locks, usage or demand. It always runs on demand, for every provider and for disabled accounts too. Automatically, only for `auto_probe_providers` (default `["antigravity"]`; a test turn elsewhere spends real quota): once after sign-in or re-enable, then re-checks of broken and suspect accounts after 5 h, then 10 h, then daily (`probe_backoff_hours`), at most `probe_daily_cap` (4) automatic probes per account per UTC day, two at a time; `probe = false` turns the automatic ones off. A re-enabled or re-signed-in account of another provider stays `unverified` (ranked behind every healthy account) until it serves, since no probe is coming. One probe per account at a time (another answers 409); a probe whose caller goes away still finishes and is stored. Error text is scrubbed (the account's project id included) and capped at 300 characters.
- **Routing policy (while `enforce = true`, the default):** a broken account is excluded from grants and routing like a hard lock (skip reason `BROKEN:<REASON>`; a session bound to it fails over), capacity counts it on its own (`excluded`, never as locked or ready, no usable room), and the forecast and auto-consume treat it as serving nothing until its next re-check. Suspect accounts are used only when no healthy or unverified one can serve; unverified ones rank below healthy ones. Health ranks ahead of routing priority bands. `enforce = false` only flags.
- **Surfacing:** `account_health` on every account view (with `auto_probe` and `probing`). `quotas_summary` / `/api/overview` carry `summary.account_health` (`counts`, `attention`, `enforced`, `drained_domains`) and, in the existing `attention` list, one `{"kind": "account_health", "account_id", "provider", "state", "reason", "since", "domain"?}` flag per enabled suspect or broken account and one `{"kind": "tenant_drain", "domain", "provider", "plan_tier", "accounts": [ids], "reason", "since"}` flag per domain the latest evaluation found drained, instead of its seats (a seat still carrying `TENANT_DRAIN` after its domain recovered is flagged as `account_health`). Accounts needing sign-in or verification keep only their existing flag. Each state change writes one `account_health` activity event (non-broken changes at most every 10 minutes). The attention list and the activity log are the hook an assistant reads; the router never notifies anyone directly.
