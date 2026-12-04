# pill-router

ACP-first AI subscription & API router with live all-model quota forecasting, smart banked-reset optimization, and a hosted MCP control plane — compiled to a single Rust binary.

Part of [pill.dev](https://pill.dev).

## What it does

- **ACP-first subscription pooling:** Pool Claude Code, Codex, Antigravity, and Muse accounts with isolated per-account homes and official harnesses. Optional per-provider HTTP OAuth executor for Claude and Codex; Antigravity and Muse stay strictly ACP-only.
- **Custom API provider mesh:** Add unlimited OpenAI-, Anthropic-, and Gemini-compatible API providers with ordered failover, weighted / lowest-latency / lowest-cost load balancing, model alias mapping, circuit breakers, and daily/monthly spend caps.
- **Canonical model routes & bucket graph:** Map one model (e.g. `claude-opus-5-5`) across multiple subscription pools and API fallbacks, while internally tracking per-model token burn and prompt-cache hit rates across shared 5h, 7d, and scoped quota buckets.
- **Protocol fidelity:** Preserves thinking blocks and family-scoped thought signatures, server-side compaction (`/v1/responses/compact`), image generation, session affinity with monotonic 429 lock guards, and pre-commit failover on empty or capacity-error streams.
- **Smart banked-reset optimizer:** Horizon beam-search planner across Anthropic and OpenAI reset grants with shortfall rescue, expiry harvesting, and closed-loop reset-prep routing hints. Auto-consume is enabled by default and toggleable globally or per grant.
- **Hosted MCP server (`/mcp`):** Manage accounts, trigger remote sign-in flows, check quotas/forecasts, inspect or spend resets, edit routes, and test failover from any MCP-capable agent.
- **Independent optional auth:** Independently configure auth for the Data Plane (API keys or open), Web Portal (password or open), and MCP server (bearer token or open). Encrypted AES-256-GCM credential vault.

See [`SPEC.md`](SPEC.md) for the full technical architecture.

## License

MIT — see [`LICENSE`](LICENSE).
