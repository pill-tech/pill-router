# syntax=docker/dockerfile:1
# pill-router from source: `docker build -t pill-router .`
# Release images are built from prebuilt binaries by docker/Dockerfile.release.

# Rust toolchain image (needs >= 1.88, the workspace rust-version; matches CI's stable).
ARG RUST_VERSION=1.100

FROM node:22-bookworm-slim AS web-builder
WORKDIR /src/web
COPY web/package.json web/package-lock.json ./
RUN npm ci --ignore-scripts --no-audit --no-fund
COPY web/ ./
RUN npm run build && test -s dist/index.html

# Toolchain comes from the pinned image (RUST_VERSION, top). rust-toolchain.toml
# is deliberately not copied: rustup would download a toolchain on every uncached build.
FROM rust:${RUST_VERSION}-bookworm AS rust-builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
# Build settings the binary depends on (ARM64 page size).
COPY .cargo ./.cargo
COPY crates ./crates
COPY --from=web-builder /src/web/dist ./web/dist
RUN rustc --version && cargo build --release --locked --bin pill-router \
    && ./target/release/pill-router version

FROM debian:bookworm-slim AS runtime
ARG PILL_ROUTER_UID=10001
LABEL org.opencontainers.image.title="pill-router" \
      org.opencontainers.image.description="ACP-first AI subscription & API router" \
      org.opencontainers.image.source="https://github.com/pill-tech/pill-router" \
      org.opencontainers.image.licenses="MIT"
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid "${PILL_ROUTER_UID}" pill-router \
    && useradd --system --uid "${PILL_ROUTER_UID}" --gid "${PILL_ROUTER_UID}" \
        --home-dir /data --no-create-home --shell /usr/sbin/nologin pill-router \
    && install -d -m 0700 -o "${PILL_ROUTER_UID}" -g "${PILL_ROUTER_UID}" /data \
    && install -d -m 0755 -o "${PILL_ROUTER_UID}" -g "${PILL_ROUTER_UID}" /config
COPY --from=rust-builder /src/target/release/pill-router /usr/local/bin/pill-router
COPY docker/pill-router.docker.toml /etc/pill-router/pill-router.docker.toml
COPY docker/entrypoint.sh /usr/local/bin/docker-entrypoint.sh
# The binary embeds third-party code and fonts whose licenses ask for their notices.
COPY LICENSE THIRD_PARTY_NOTICES.md /usr/share/doc/pill-router/
RUN chmod 0755 /usr/local/bin/pill-router /usr/local/bin/docker-entrypoint.sh \
    && chmod 0644 /etc/pill-router/pill-router.docker.toml /usr/share/doc/pill-router/*

USER 10001:10001
WORKDIR /data
ENV PILL_ROUTER_CONFIG=/config/pill-router.toml \
    HOME=/data
EXPOSE 8317
VOLUME ["/data", "/config"]
# Probes the address the router actually bound (recorded in
# /data/private/listen.addr), so a changed server.bind or `serve --bind` works.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/docker-entrypoint.sh", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
# server.bind comes from /config/pill-router.toml (0.0.0.0:8317 in the starter).
CMD ["serve"]
