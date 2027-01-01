# pill-router

## What it is
An open-source, single-binary Rust AI router that pools subscription accounts (Claude Code, Codex, Antigravity, Muse, Grok) alongside custom API providers under canonical model routes — with live all-model quota forecasting, smart banked-reset optimization, a hosted MCP control plane, and a human-first web portal.

## Who uses it
- Individuals and small teams pooling multiple AI subscriptions and pay-per-use API keys across coding agents, IDEs, and scripts.
- Autonomous agents managing accounts, checking sign-in health, inspecting quotas, testing routes, and consuming banked resets via the hosted MCP server.

## Core principles
- **ACP-first compliance:** Subscriptions route through their official first-party harnesses by default; Antigravity and Muse are strictly ACP-only. Claude Code, Codex and Grok accounts can be connected directly, which for Grok is off until the owner accepts the risk to the account.
- **Zero-regression protocol fidelity:** Thinking preservation, family-scoped thought signatures, server-side compaction, image generation, session affinity, and prompt-cache hit rates are first-class guarantees.
- **Plain-English clarity:** Lead with human answers ("3.8 days runway", "87% cache hit", "1 account needs sign-in") before exposing raw quota math. Minimal on-screen text.
- **Smart automation, clear control:** Banked-reset auto-consume is on by default with transparent reasoning, instant global pause, and per-grant overrides.
- **Zero telemetry, encrypted vault:** Single binary, local SQLite WAL, AES-256-GCM encrypted secrets, independent optional auth on Data Plane, Web Portal, and MCP.

## Brand & visual commitments
`pill.dev` design system (`DESIGN.md`): Ink `#121311` ground, Paper `#F4F4F1` type, Signal `#FF4019` (`#C42B08` on light) for one primary action and key highlight. Instrument Sans for UI, JetBrains Mono for code/IDs/metrics. Flat 12px panels, 999px pill controls, Control Start-Edge Alignment, Glossy Buddy only as official SVG asset, light and dark modes, WCAG AA.
