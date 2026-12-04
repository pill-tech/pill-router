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
