# Contributing to pill-router

Contributions, bug reports, and protocol/planner improvements are welcome. For larger changes, open an issue first to align on design. Security issues go to `security@pill.dev` (see [`SECURITY.md`](SECURITY.md)).

Your commits are merged under your own name and email.

## Workspace layout

- `crates/core`: Configuration, SQLite WAL storage, single-writer lockfile, AES-256-GCM vault, Quota Bucket Graph, model pool routing, session affinity, and thought-signature store.
- `crates/planner`: Capacity calibration, demand forecasting, multi-account simulator, and the just-in-time banked-reset optimizer.
- `crates/proxy`: HTTP data plane (`/v1/messages`, `/v1/responses`, `/v1/responses/compact`, `/v1/alpha/search`, `/v1/chat/completions`, `/v1/images/generations`, `/v1/models`), custom API provider pool, protocol fidelity, and opt-in Claude/Codex OAuth HTTP executors.
- `crates/acp`: ACP-first subscription router and isolated per-account harness manager (`claude`, `codex`, `antigravity`, `muse acp`, `grok agent stdio`), remote OAuth/device sign-in state machine, and live quota pollers.
- `crates/mcp`: Hosted Streamable HTTP MCP server (`/mcp`) and local stdio bridge (`pill-router mcp-stdio`).
- `crates/server`: Single-binary entrypoint (`pill-router`), Axum router, independent auth middleware, hot config reload, and embedded Web Portal assets.
- `web/`: React + Vite + TypeScript Web Portal styled with the `pill.dev` design system (`DESIGN.md`).

## Development

Requirements: Rust stable (`rust-toolchain.toml`), a C compiler, `make` on Linux (it builds the jemalloc allocator), and Node.js 22+.

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

```bash
cd web
npm ci
npm run typecheck
npm run build
```

`scripts/memory-soak.py target/release/pill-router` (Linux) loads a release build with synthetic traffic and prints what memory it keeps once idle. Run it when changing the allocator, a cache, or how request bodies are held.

After changing a dependency in `Cargo.lock` or `web/package-lock.json`, run `npm ci` in `web`, then `scripts/third-party-notices.py`, and commit the updated `THIRD_PARTY_NOTICES.md`. CI fails when it is out of date.
