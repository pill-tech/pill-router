# Running pill-router in Docker

The image `ghcr.io/pill-tech/pill-router` (linux/amd64, linux/arm64) runs the router as a non-root user (uid `10001`) on `debian:bookworm-slim`, with every auth gate on by default.

## What works in a container

| Works out of the box | Better native (or a custom image) |
| --- | --- |
| The API provider mesh: OpenAI-, Anthropic- and Gemini-compatible providers, failover, spend caps | ACP harness accounts (`claude-agent-acp`, `codex-acp`, Antigravity, Muse, Grok): the harness binaries are not in the image. That includes Grok accounts with HTTP OAuth on: only the Grok CLI can renew their sign-in, so without it they stop after a few hours |
| Claude Code and Codex accounts through the HTTP OAuth executor and remote sign-in | Anything that needs your desktop: the OS keychain, a browser on the same machine, local CLIs |
| The Web Portal, Admin API, hosted MCP (`/mcp`) and quota planner | |

Subscription routes drive real agent harnesses that read and write files as the router's user. If you need ACP harnesses, run pill-router natively (`brew install pill-tech/tap/pill-router` or `install.sh`), or build a derived image (see [Custom harnesses](#custom-harnesses)).

## Quick start

With Docker Compose ([`docker-compose.yml`](../docker-compose.yml)):

```bash
mkdir -p config && sudo chown 10001:10001 config
read -rs PILL_ROUTER_PORTAL_PASSWORD && export PILL_ROUTER_PORTAL_PASSWORD   # type a long password
docker compose up -d
```

Then open <http://127.0.0.1:8317> in a browser and sign in with that password.

Or a single `docker run`:

```bash
docker volume create pill-router-data
read -rs PILL_ROUTER_PORTAL_PASSWORD && export PILL_ROUTER_PORTAL_PASSWORD
docker run -d --name pill-router --restart unless-stopped --init --stop-timeout 40 \
  -p 127.0.0.1:8317:8317 \
  -v pill-router-data:/data \
  -e PILL_ROUTER_PORTAL_PASSWORD \
  --cap-drop ALL --security-opt no-new-privileges:true \
  ghcr.io/pill-tech/pill-router:latest
```

`--init` (`init: true` in Compose) reaps exited child processes. `--stop-timeout 40` (`stop_grace_period: 40s`) gives running requests time to finish on a stop (`server.drain_timeout_secs`, default 30); raise it along with `drain_timeout_secs`, or Docker kills the router mid-drain.

Both publish the port on loopback only. The container listens on `0.0.0.0:8317` inside its network namespace.

On first boot the entrypoint copies the starter config ([`docker/pill-router.docker.toml`](../docker/pill-router.docker.toml)) to `/config/pill-router.toml` when that file is missing and `/config` is writable. Edit it there; changes hot-reload. The file is created `0600` and owned by uid `10001`, so on Linux edit it with `sudo` (e.g. `sudo nano config/pill-router.toml`). If `/config` is not writable by uid `10001`, the router runs from the image's copy of the starter config instead, changes made in the portal are not saved, and the log names the fix (`sudo chown 10001:10001 ./config`).

`server.bind` in that file is honored. Inside the container it must stay `0.0.0.0:<port>`; publish the same port (`-p 127.0.0.1:9000:9000`). Other commands run as given: `docker run --rm -it ghcr.io/pill-tech/pill-router sh` opens a shell, and `docker run --rm ghcr.io/pill-tech/pill-router version` prints the version without touching `/config`.

## Portal password

The starter config sets `auth.portal = "password"`, `auth.api = "api_keys"` and `auth.mcp = "bearer_tokens"`. Create API keys and MCP tokens in the portal after signing in. You never need `allow_insecure_remote`.

Set the first password with one of these (setting both is a startup error):

- `PILL_ROUTER_PORTAL_PASSWORD_FILE`: path to a file holding the password, e.g. a Docker or Compose secret. Preferred, because the value stays out of `docker inspect`.
- `PILL_ROUTER_PORTAL_PASSWORD`: the password itself.

Either one is read only while no password is stored. A password shorter than 8 characters, or a password file that is missing or unreadable, stops the router with an error. Once a password is stored, these variables are ignored with a warning and the file is not opened, so you can remove the variable and the secret after first boot. In both forms a single trailing newline is ignored.

Without either one and no stored password, the router starts but portal sign-in stays locked; the startup log and the sign-in error say how to set one.

With a Compose secret:

```yaml
services:
  pill-router:
    environment:
      PILL_ROUTER_PORTAL_PASSWORD_FILE: /run/secrets/portal_password
    secrets: [portal_password]
secrets:
  portal_password:
    file: ./portal_password.txt
```

Compose bind-mounts secret files with their host permissions, so the file must be readable by uid `10001` (e.g. `chmod 0400 portal_password.txt && sudo chown 10001 portal_password.txt`).

To change the password later, use **Access → Change password** in the portal, or the CLI. The CLI needs the router stopped, because it holds the data directory lock. Changing the password signs out every portal session.

```bash
docker compose stop pill-router
read -rs PW && printf '%s\n' "$PW" | docker compose run --rm -T pill-router auth set-password --stdin; unset PW
docker compose start pill-router
```

`read -rs` keeps the password out of your shell history. `--stdin` refuses an interactive terminal (the password would echo), so always pipe it. With plain `docker run`, stop the container and pipe it into `docker run --rm -i -v pill-router-data:/data ghcr.io/pill-tech/pill-router auth set-password --stdin` with the same volumes (add `-v ./config:/config` if you mount one).

## Volumes, master key and permissions

| Path | Contents |
| --- | --- |
| `/data` | Database, encrypted vault, generated master key (`/data/private/master.key`), per-account homes |
| `/config` | `pill-router.toml` (mount a directory so portal edits can be saved atomically) |

Both must be writable by uid/gid `10001`. Named volumes get this automatically. For bind mounts, run `sudo chown 10001:10001 <dir>`.

Stored credentials are encrypted with the master key. Without one, the router generates the key once in the data volume. Back up that volume (or at least the key). To manage the key yourself, set `PILL_ROUTER_MASTER_KEY` (32 bytes, base64 or hex) and keep it stable: a different key no longer opens the existing data, and the router refuses to start.

## Health checks

The image's `HEALTHCHECK` runs `pill-router healthcheck`, which requests `/healthz` on the address the router actually bound (recorded in `/data/private/listen.addr`, falling back to `server.bind`; `0.0.0.0` is probed on `127.0.0.1`) and exits 0 on HTTP 200. It follows a changed `server.bind` or a `serve --bind 0.0.0.0:<port>` command automatically. Use `--url` or `PILL_ROUTER_HEALTHCHECK_URL` to probe something else.

## Reverse proxy and remote access

Keep the published port on loopback and put a TLS reverse proxy in front. Then set the public origin in `/config/pill-router.toml`:

```toml
[server]
public_url = "https://router.example.com"   # OAuth callbacks, Secure cookies, Host/Origin allowlist
# allowed_hosts = ["router.lan:8317"]       # any other Host names you use
```

Requests whose `Host` header is not loopback, the `public_url` host or an `allowed_hosts` entry get `421`, which protects against DNS rebinding.

Behind a proxy every request reaches the router from the proxy's address, so all browsers that have not signed in before share one allowance of 10 failed sign-ins in 5 minutes. A browser that has signed in before has its own, so wrong passwords from others do not lock it out. Limiting sign-in attempts (`POST /api/auth/login`) per client at the proxy helps keep the shared allowance free for new browsers.

## Building locally

```bash
docker build -t pill-router .
```

The root [`Dockerfile`](../Dockerfile) builds the Web Portal with Node 22, compiles the router with the Rust toolchain of the pinned `rust` image (`RUST_VERSION` build argument), and copies the binary into the same runtime stage the release image uses. Release images are built by [`docker/Dockerfile.release`](../docker/Dockerfile.release) from the binaries the release workflow has already tested.

## Custom harnesses

To use ACP accounts in a container, extend the image with the harness binaries and point the config at them:

```dockerfile
FROM ghcr.io/pill-tech/pill-router:latest
USER root
COPY --chmod=0755 codex-acp /usr/local/bin/codex-acp
USER 10001:10001
```

```toml
[harness.binaries.codex]
path = "/usr/local/bin/codex-acp"
```

Harnesses run as uid `10001` with their homes under `/data/homes/`. Anything a harness can read is reachable by whoever holds a data-plane key for a subscription route, so keep `auth.api = "api_keys"`.
