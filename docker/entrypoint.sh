#!/bin/sh
# pill-router container entrypoint: put a starter config in /config on first
# boot, then exec the router as PID 1 (so SIGTERM/SIGINT reach it directly).
set -eu

STARTER=/etc/pill-router/pill-router.docker.toml
DEFAULT_CONFIG=/config/pill-router.toml

if [ "${PILL_ROUTER_CONFIG:-}" = "$DEFAULT_CONFIG" ] && [ ! -e "$DEFAULT_CONFIG" ]; then
	if [ -d /config ] && [ -w /config ]; then
		(umask 077 && cp "$STARTER" "$DEFAULT_CONFIG")
		chmod 600 "$DEFAULT_CONFIG"
		echo "pill-router: wrote starter config to $DEFAULT_CONFIG" >&2
	else
		# Read-only or foreign-owned /config: run from the image's starter
		# config. Edits made in the portal then cannot be saved.
		echo "pill-router: warning: /config is not writable by uid $(id -u); using $STARTER (portal config changes will not persist)" >&2
		PILL_ROUTER_CONFIG="$STARTER"
		export PILL_ROUTER_CONFIG
	fi
fi

exec /usr/local/bin/pill-router "$@"
