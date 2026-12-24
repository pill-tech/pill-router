#!/usr/bin/env bash
# End-to-end smoke test of a pill-router container image:
#   scripts/test-docker.sh [IMAGE]        (default: pill-router:test)
# Needs docker, curl and python3. Creates and removes its own containers and volumes.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IMAGE="${1:-pill-router:test}"
ID="pr-smoke-$$"
NAME="$ID"
VOL_DATA="$ID-data"
VOL_CONFIG="$ID-config"
PASSWORD="test-password-1234"
WORK="$(mktemp -d)"

CUR="$NAME" # container whose logs a failure prints

cleanup() {
	docker rm -f "$NAME" "$NAME-ro" "$NAME-nopw" "$NAME-sec" "$NAME-bind" >/dev/null 2>&1 || true
	# shellcheck disable=SC2046
	docker volume rm -f $(docker volume ls -q --filter "name=^${ID}-") >/dev/null 2>&1 || true
	rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

PASS=0
pass() {
	PASS=$((PASS + 1))
	printf 'ok   %s\n' "$1"
}
fail() {
	printf 'FAIL %s\n' "$1" >&2
	docker logs "$CUR" 2>&1 | tail -n 40 | sed 's/^/     | /' >&2 || true
	exit 1
}

json_field() { # json_field FILE EXPR  (EXPR indexes `d`, e.g. d["portal"])
	python3 -I -c 'import json, sys; d = json.load(open(sys.argv[1])); print(eval(sys.argv[2]))' "$1" "$2"
}

start_as() { # start_as NAME DATA_VOLUME CONFIG_VOLUME [docker run args...] [-- IMAGE ARGS...]
	local name="$1" data="$2" config="$3"
	shift 3
	local run_args=() cmd_args=()
	while [[ "$#" -gt 0 ]]; do
		if [[ "$1" == -- ]]; then
			shift
			cmd_args=("$@")
			break
		fi
		run_args+=("$1")
		shift
	done
	CUR="$name"
	docker run -d --name "$name" -p 127.0.0.1::8317 \
		-v "$data:/data" -v "$config:/config" \
		--cap-drop ALL --security-opt no-new-privileges:true \
		"${run_args[@]}" "$IMAGE" "${cmd_args[@]}" >/dev/null
	for _ in $(seq 1 60); do
		if docker exec "$name" pill-router healthcheck >/dev/null 2>&1; then
			BASE="http://$(docker port "$name" 8317/tcp | sed -n 1p)" # sed reads all: no SIGPIPE
			return 0
		fi
		if [[ "$(docker inspect -f '{{.State.Running}}' "$name")" != true ]]; then
			fail "container $name exited during startup"
		fi
		sleep 1
	done
	fail "container $name never answered healthcheck"
}

start() { # start [extra docker run args...]
	start_as "$NAME" "$VOL_DATA" "$VOL_CONFIG" "$@"
}

wait_healthy() { # wait_healthy NAME: Docker's own HEALTHCHECK status reaches healthy
	local health=""
	for _ in $(seq 1 60); do
		health="$(docker inspect -f '{{.State.Health.Status}}' "$1")"
		[[ "$health" == healthy ]] && return 0
		sleep 1
	done
	CUR="$1"
	fail "HEALTHCHECK status of $1 is healthy (got $health)"
}

login() { # login PASSWORD -> prints HTTP status, writes $WORK/cookie on success
	local code
	code="$(curl -sS -o "$WORK/login.json" -D "$WORK/login.headers" -w '%{http_code}' \
		-H 'content-type: application/json' --data "{\"password\": \"$1\"}" "$BASE/api/auth/login")"
	if [[ "$code" == 200 ]]; then
		sed -n 's/^[Ss]et-[Cc]ookie: \(pr_session=[^;]*\).*/\1/p' "$WORK/login.headers" | tr -d '\r' >"$WORK/cookie"
	fi
	printf '%s' "$code"
}

settings_status() { # settings_status COOKIE -> HTTP status of /api/auth/settings
	curl -sS -o "$WORK/settings.json" -w '%{http_code}' -H "cookie: $1" "$BASE/api/auth/settings"
}

# logs_have NAME TEXT: TEXT appears literally in the container's logs. The logs
# are captured first: under pipefail, piping docker logs into grep -q fails at random
# when grep exits on the first match and docker logs dies of SIGPIPE (141).
# A grep error fails the test, so `if logs_have ...` can never read it as "absent".
logs_have() {
	local logs rc=0
	logs="$(docker logs "$1" 2>&1)" || {
		CUR="$1"
		fail "docker logs $1"
	}
	grep -qF -- "$2" <<<"$logs" || rc=$?
	if ((rc > 1)); then
		CUR="$1"
		fail "grep docker logs $1 (exit $rc)"
	fi
	return "$rc"
}

# 0: entrypoint. Utilities run as given; only `serve` seeds /config.
out="$(docker run --rm -v "$ID-ep-config:/config" "$IMAGE" version)"
[[ "$out" == "pill-router "* ]] || fail "version runs through the entrypoint (got '$out')"
docker run --rm -v "$ID-ep-config:/config" "$IMAGE" healthcheck --help >/dev/null || fail "healthcheck --help"
docker run --rm -v "$ID-ep-config:/config" "$IMAGE" --help >/dev/null || fail "--help"
docker run --rm -v "$ID-ep-config:/config" --entrypoint sh "$IMAGE" -c 'test ! -e /config/pill-router.toml' ||
	fail "version/--help must not seed /config"
[[ "$(docker run --rm "$IMAGE" sh -c 'echo shell-ok')" == shell-ok ]] || fail "docker run IMAGE sh runs a shell"
pass "entrypoint: utilities (version, --help, sh) run without seeding /config"

# License notices ship with the binary, readable by the image's own user.
for f in LICENSE THIRD_PARTY_NOTICES.md; do
	docker run --rm --entrypoint cat "$IMAGE" "/usr/share/doc/pill-router/$f" >"$WORK/$f" || fail "$f is in the image"
	cmp "$WORK/$f" "$ROOT/$f" || fail "$f matches the repository's"
done
pass "LICENSE and THIRD_PARTY_NOTICES.md in /usr/share/doc/pill-router, readable by uid 10001"

# 1-5: first boot with a bootstrap password.
start -e PILL_ROUTER_PORTAL_PASSWORD="$PASSWORD"
[[ "$(docker exec "$NAME" id -u)" == 10001 && "$(docker exec "$NAME" id -g)" == 10001 ]] || fail "runs as 10001:10001"
uid1="$(docker exec "$NAME" sh -c 'grep ^Uid: /proc/1/status' | awk '{print $2}')"
comm1="$(docker exec "$NAME" cat /proc/1/comm)"
[[ "$uid1" == 10001 && "$comm1" == pill-router ]] || fail "PID 1 is pill-router as uid 10001 (got $comm1 uid $uid1)"
[[ "$(docker exec "$NAME" stat -c '%a %u' /config/pill-router.toml)" == "600 10001" ]] || fail "starter config written 0600"
[[ "$(docker exec "$NAME" stat -c '%a' /data)" == 700 ]] || fail "/data is 0700"
logs_have "$NAME" "initial portal password seeded" || fail "seed logged"
if logs_have "$NAME" "$PASSWORD"; then fail "password leaked into logs"; fi
pass "boots as non-root uid 10001 (PID 1 = pill-router), starter config 0600, password seeded"

docker exec "$NAME" pill-router healthcheck || fail "pill-router healthcheck"
pass "pill-router healthcheck exits 0 inside the container"

[[ "$(curl -sS -o /dev/null -w '%{http_code}' "$BASE/healthz")" == 200 ]] || fail "/healthz 200"
pass "/healthz returns 200 through the published port"

curl -sS "$BASE/api/auth/status" >"$WORK/status.json"
[[ "$(json_field "$WORK/status.json" 'd["portal_auth"]')" == password ]] || fail "/api/auth/status portal_auth=password"
[[ "$(curl -sS -o /dev/null -w '%{http_code}' "$BASE/api/auth/settings")" == 401 ]] || fail "settings need sign-in"
[[ "$(login wrong-password-0000)" == 401 ]] || fail "wrong password refused"
[[ "$(login "$PASSWORD")" == 200 ]] || fail "login with bootstrap password"
COOKIE1="$(cat "$WORK/cookie")"
[[ "$COOKIE1" == pr_session=* ]] || fail "session cookie set (got '$COOKIE1')"
grep -qi '^set-cookie: pr_session=.*HttpOnly' "$WORK/login.headers" || fail "pr_session cookie is HttpOnly"
[[ "$(settings_status "$COOKIE1")" == 200 ]] || fail "settings with session"
[[ "$(json_field "$WORK/settings.json" 'd["portal_password_set"]')" == True ]] || fail "portal_password_set true"
[[ "$(json_field "$WORK/settings.json" 'd["portal"]')" == password ]] || fail "portal = password"
[[ "$(json_field "$WORK/settings.json" 'd["api"]')" == api_keys ]] || fail "api = api_keys"
[[ "$(json_field "$WORK/settings.json" 'd["mcp"]')" == bearer_tokens ]] || fail "mcp = bearer_tokens"
pass "/api/auth/status portal_auth=password; login sets pr_session; settings report portal_password_set=true"

# Docker's own health status (first probe runs after the 30 s interval).
for _ in $(seq 1 50); do
	health="$(docker inspect -f '{{.State.Health.Status}}' "$NAME")"
	[[ "$health" == healthy ]] && break
	sleep 1
done
[[ "$health" == healthy ]] || fail "HEALTHCHECK status healthy (got $health)"
pass "image HEALTHCHECK reports healthy"

# SIGTERM reaches the router as PID 1 and it exits cleanly.
t0="$(date +%s)"
docker stop -t 20 "$NAME" >/dev/null
elapsed=$(($(date +%s) - t0))
code="$(docker inspect -f '{{.State.ExitCode}}' "$NAME")"
[[ "$code" == 0 && "$elapsed" -lt 15 ]] || fail "graceful stop (exit $code after ${elapsed}s)"
pass "docker stop: graceful exit 0 in ${elapsed}s"
docker rm "$NAME" >/dev/null

# 6: restart with a different bootstrap password; the stored one is kept.
start -e PILL_ROUTER_PORTAL_PASSWORD=another-password-5678
logs_have "$NAME" "already set and was kept" || fail "keep warning logged"
[[ "$(login another-password-5678)" == 401 ]] || fail "new bootstrap password must not work"
[[ "$(settings_status "$COOKIE1")" == 200 ]] || fail "existing session still valid after restart"
[[ "$(login "$PASSWORD")" == 200 ]] || fail "original password still works"
pass "restart with a different PILL_ROUTER_PORTAL_PASSWORD keeps the stored password"

# 7: rotate with `auth set-password --stdin` while stopped; old sessions end.
docker stop "$NAME" >/dev/null
if printf 'rotated-password-9012\n' | docker run --rm -i -v "$VOL_DATA:/data" -v "$VOL_CONFIG:/config" \
	"$IMAGE" auth set-password --stdin --password-file /dev/null >/dev/null 2>&1; then
	fail "--stdin with --password-file must be refused"
fi
# While the router runs, set-password refuses (single-writer lock) without changing anything.
docker start "$NAME" >/dev/null
for _ in $(seq 1 60); do
	docker exec "$NAME" pill-router healthcheck >/dev/null 2>&1 && break
	sleep 1
done
if printf 'rotated-password-9012\n' | docker exec -i "$NAME" pill-router auth set-password --stdin >"$WORK/locked.txt" 2>&1; then
	fail "set-password must refuse while the router runs"
fi
grep -q "stop it first" "$WORK/locked.txt" || fail "lock refusal explains what to do"
docker stop "$NAME" >/dev/null
printf 'rotated-password-9012\n' | docker run --rm -i -v "$VOL_DATA:/data" -v "$VOL_CONFIG:/config" \
	--cap-drop ALL --security-opt no-new-privileges:true \
	"$IMAGE" auth set-password --stdin >"$WORK/rotate.txt" 2>&1 || {
	cat "$WORK/rotate.txt" >&2
	fail "auth set-password --stdin"
}
grep -q "Portal password updated" "$WORK/rotate.txt" || fail "rotation confirmation"
if grep -q "rotated-password-9012" "$WORK/rotate.txt"; then fail "password echoed"; fi
docker rm "$NAME" >/dev/null
start
[[ "$(settings_status "$COOKIE1")" == 401 ]] || fail "old session must be invalid after rotation"
[[ "$(login "$PASSWORD")" == 401 ]] || fail "old password must fail after rotation"
[[ "$(login rotated-password-9012)" == 200 ]] || fail "rotated password works"
[[ "$(settings_status "$(cat "$WORK/cookie")")" == 200 ]] || fail "new session works"
pass "auth set-password --stdin rotates the password and ends old sessions (refused while running)"

# A TTY on stdin is refused (the password would echo).
if docker run --rm -t -v "$VOL_DATA:/data" -v "$VOL_CONFIG:/config" "$IMAGE" \
	auth set-password --stdin >"$WORK/tty.txt" 2>&1; then
	fail "set-password --stdin must refuse a terminal"
fi
grep -q "refusing to read password from an interactive terminal" "$WORK/tty.txt" || fail "terminal refusal message"
pass "auth set-password --stdin refuses an interactive terminal"

# Read-only /config: runs from the image's starter config.
docker run -d --name "$NAME-ro" -v "$ID-ro-data:/data" \
	--mount type=tmpfs,destination=/config,tmpfs-mode=0555 \
	-e PILL_ROUTER_PORTAL_PASSWORD="$PASSWORD" \
	--cap-drop ALL --security-opt no-new-privileges:true "$IMAGE" >/dev/null
ok=0
for _ in $(seq 1 60); do
	if docker exec "$NAME-ro" pill-router healthcheck >/dev/null 2>&1; then
		ok=1
		break
	fi
	sleep 1
done
[[ "$ok" == 1 ]] || {
	docker logs "$NAME-ro" >&2
	fail "read-only /config still serves"
}
CUR="$NAME-ro"
logs_have "$NAME-ro" "/config is not writable" || fail "read-only /config warning"
logs_have "$NAME-ro" "sudo chown 10001:10001 ./config" || fail "read-only warning gives the fix"
# The image HEALTHCHECK command (through the entrypoint) uses the same config.
docker exec "$NAME-ro" /usr/local/bin/docker-entrypoint.sh healthcheck || fail "HEALTHCHECK command with read-only /config"
pass "read-only /config falls back to the image's starter config (warning names the chown fix)"

# No password configured: sign-in is locked, and both the log and the login
# error say how to fix it.
start_as "$NAME-nopw" "$ID-nopw-data" "$ID-nopw-config"
logs_have "$NAME-nopw" "portal sign-in is locked" || fail "lockout warning logged"
logs_have "$NAME-nopw" "PILL_ROUTER_PORTAL_PASSWORD_FILE" || fail "lockout warning names the variable"
logs_have "$NAME-nopw" "auth set-password --stdin" || fail "lockout warning names set-password"
[[ "$(login any-password-1234)" == 400 ]] || fail "login without a stored password is a 400"
grep -q "PILL_ROUTER_PORTAL_PASSWORD" "$WORK/login.json" || fail "login error names the variable"
grep -q "auth set-password --stdin" "$WORK/login.json" || fail "login error names set-password"
docker rm -f "$NAME-nopw" >/dev/null
pass "no password: startup warns that sign-in is locked; login error explains the fix"

# Password file (Docker secret) removed after first boot: restarts cleanly.
printf 'secret-file-password-1\n' >"$WORK/portal_password"
chmod 0644 "$WORK/portal_password" # readable by uid 10001
start_as "$NAME-sec" "$ID-sec-data" "$ID-sec-config" \
	-v "$WORK/portal_password:/run/secrets/portal_password:ro" \
	-e PILL_ROUTER_PORTAL_PASSWORD_FILE=/run/secrets/portal_password
logs_have "$NAME-sec" "initial portal password seeded" || fail "seeded from the secret file"
[[ "$(login secret-file-password-1)" == 200 ]] || fail "login with the secret file password"
docker rm -f "$NAME-sec" >/dev/null
rm -f "$WORK/portal_password"
start_as "$NAME-sec" "$ID-sec-data" "$ID-sec-config" \
	-e PILL_ROUTER_PORTAL_PASSWORD_FILE=/run/secrets/portal_password
logs_have "$NAME-sec" "already set and was kept" || fail "kept the stored password"
[[ "$(login secret-file-password-1)" == 200 ]] || fail "stored password still works"
docker rm -f "$NAME-sec" >/dev/null
pass "secret file deleted after first boot (variable still set): restarts without a crash loop"

# Non-default ports: `serve --bind` and an edited server.bind both keep the
# HEALTHCHECK green (it follows /data/private/listen.addr).
CUR="$NAME-bind"
docker run -d --name "$NAME-bind" -v "$ID-bind-data:/data" -v "$ID-bind-config:/config" \
	--health-interval 2s --health-start-period 2s \
	-e PILL_ROUTER_PORTAL_PASSWORD="$PASSWORD" \
	--cap-drop ALL --security-opt no-new-privileges:true \
	"$IMAGE" serve --bind 0.0.0.0:9000 >/dev/null
wait_healthy "$NAME-bind"
docker exec "$NAME-bind" pill-router healthcheck || fail "healthcheck follows serve --bind 0.0.0.0:9000"
[[ "$(docker exec "$NAME-bind" cat /data/private/listen.addr)" == "0.0.0.0:9000" ]] || fail "listen.addr records the bound address"
docker stop "$NAME-bind" >/dev/null
docker run --rm -v "$ID-bind-data:/data" -v "$ID-bind-config:/config" --entrypoint sh "$IMAGE" \
	-c 'test ! -e /data/private/listen.addr' || fail "graceful stop removes listen.addr"
docker rm "$NAME-bind" >/dev/null
docker run --rm -v "$ID-bind-config:/config" --entrypoint sed "$IMAGE" \
	-i 's/^bind = .*/bind = "0.0.0.0:9100"/' /config/pill-router.toml
docker run -d --name "$NAME-bind" -v "$ID-bind-data:/data" -v "$ID-bind-config:/config" \
	--health-interval 2s --health-start-period 2s \
	--cap-drop ALL --security-opt no-new-privileges:true "$IMAGE" >/dev/null
wait_healthy "$NAME-bind"
[[ "$(docker exec "$NAME-bind" cat /data/private/listen.addr)" == "0.0.0.0:9100" ]] || fail "server.bind = 0.0.0.0:9100 honored"
docker rm -f "$NAME-bind" >/dev/null
pass "HEALTHCHECK follows serve --bind 0.0.0.0:9000 and an edited server.bind (9100)"

printf '\n%d container checks passed for %s\n' "$PASS" "$IMAGE"
