#!/bin/sh
# pill-router container entrypoint.
#
# - `serve` (the default CMD) puts a starter config in /config on first boot,
#   then execs the router as PID 1 (so SIGTERM/SIGINT reach it directly).
# - Other pill-router subcommands (auth, healthcheck, version, ...) run
#   unchanged; while /config/pill-router.toml does not exist yet they read the
#   image's starter config, so they see the same data_dir (/data) as `serve`.
# - Anything else (`docker run --rm -it IMAGE sh`) is executed as given.
set -eu

ROUTER=/usr/local/bin/pill-router
STARTER=/etc/pill-router/pill-router.docker.toml
DEFAULT_CONFIG=/config/pill-router.toml

if [ "$#" -gt 0 ]; then
	case "$1" in
	serve | acp-stdio | mcp-stdio | doctor | service | auth | healthcheck | version | help | -*) ;;
	*) exec "$@" ;;
	esac
fi

# Find the subcommand, skipping global flags (`--config <path>` takes a value).
sub=""
explicit_config=0
skip=0
info=0
for arg in "$@"; do
	if [ "$skip" = 1 ]; then
		skip=0
		continue
	fi
	case "$arg" in
	-c | --config)
		explicit_config=1
		skip=1
		;;
	--config=* | -c?*) explicit_config=1 ;;
	-h | --help | -V | --version) info=1 ;;
	-*) ;;
	*)
		sub="$arg"
		break
		;;
	esac
done
if [ -z "$sub" ]; then
	# No subcommand: the router serves, unless only --help/--version was asked.
	if [ "$info" = 1 ]; then sub=help; else sub=serve; fi
fi

if [ "$explicit_config" = 0 ] && [ "${PILL_ROUTER_CONFIG:-}" = "$DEFAULT_CONFIG" ] && [ ! -e "$DEFAULT_CONFIG" ]; then
	if [ "$sub" = serve ] && [ -d /config ] && [ -w /config ]; then
		(umask 077 && cp "$STARTER" "$DEFAULT_CONFIG")
		chmod 600 "$DEFAULT_CONFIG"
		echo "pill-router: wrote starter config to $DEFAULT_CONFIG" >&2
	else
		if [ "$sub" = serve ]; then
			# Read-only or foreign-owned /config: run from the image's starter
			# config. Edits made in the portal then cannot be saved.
			echo "pill-router: warning: /config is not writable by uid $(id -u); using $STARTER (portal config changes will not persist). Fix on the host: sudo chown 10001:10001 ./config" >&2
		fi
		PILL_ROUTER_CONFIG="$STARTER"
		export PILL_ROUTER_CONFIG
	fi
fi

exec "$ROUTER" "$@"
