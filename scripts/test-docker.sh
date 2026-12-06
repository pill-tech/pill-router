#!/usr/bin/env bash
# End-to-end smoke test of a pill-router container image:
#   scripts/test-docker.sh [IMAGE]        (default: pill-router:test)
# Needs docker, curl and python3. Creates and removes its own containers and volumes.

set -euo pipefail

IMAGE="${1:-pill-router:test}"
ID="pr-smoke-$$"
NAME="$ID"
VOL_DATA="$ID-data"
VOL_CONFIG="$ID-config"
PASSWORD="test-password-1234"
WORK="$(mktemp -d)"

cleanup() {
	docker rm -f "$NAME" "$NAME-ro" >/dev/null 2>&1 || true
	docker volume rm -f "$VOL_DATA" "$VOL_CONFIG" "$ID-ro-data" >/dev/null 2>&1 || true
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
	docker logs "$NAME" 2>&1 | tail -n 40 | sed 's/^/     | /' >&2 || true
	exit 1
}

json_field() { # json_field FILE EXPR  (EXPR indexes `d`, e.g. d["portal"])
	python3 -I -c 'import json, sys; d = json.load(open(sys.argv[1])); print(eval(sys.argv[2]))' "$1" "$2"
}

start() { # start [extra docker run args...]
	docker run -d --name "$NAME" -p 127.0.0.1::8317 \
		-v "$VOL_DATA:/data" -v "$VOL_CONFIG:/config" \
		--cap-drop ALL --security-opt no-new-privileges:true \
		"$@" "$IMAGE" >/dev/null
	for _ in $(seq 1 60); do
		if docker exec "$NAME" pill-router healthcheck >/dev/null 2>&1; then
			BASE="http://$(docker port "$NAME" 8317/tcp | head -n 1)"
			return 0
		fi
		if [[ "$(docker inspect -f '{{.State.Running}}' "$NAME")" != true ]]; then
			fail "container exited during startup"
		fi
		sleep 1
	done
	fail "container never answered healthcheck"
}

login() { # login PASSWORD -> prints HTTP status, writes $WORK/cookie on success
	local code
	code="$(curl -sS -o "$WORK/login.json" -D "$WORK/login.headers" -w '%{http_code}' \
		-H 'content-type: application/json' --data "{\"password\": \"$1\"}" "$BASE/api/auth/login")"
	if [[ "$code" == 200 ]]; then
		sed -n 's/^[Ss]et-[Cc]ookie: \([^;]*\).*/\1/p' "$WORK/login.headers" | tr -d '\r' >"$WORK/cookie"
	fi
	printf '%s' "$code"
}

settings_status() { # settings_status COOKIE -> HTTP status of /api/auth/settings
	curl -sS -o "$WORK/settings.json" -w '%{http_code}' -H "cookie: $1" "$BASE/api/auth/settings"
}

# 1-5: first boot with a bootstrap password.
start -e PILL_ROUTER_PORTAL_PASSWORD="$PASSWORD"
[[ "$(docker exec "$NAME" id -u)" == 10001 && "$(docker exec "$NAME" id -g)" == 10001 ]] || fail "runs as 10001:10001"
uid1="$(docker exec "$NAME" sh -c 'grep ^Uid: /proc/1/status' | awk '{print $2}')"
comm1="$(docker exec "$NAME" cat /proc/1/comm)"
[[ "$uid1" == 10001 && "$comm1" == pill-router ]] || fail "PID 1 is pill-router as uid 10001 (got $comm1 uid $uid1)"
[[ "$(docker exec "$NAME" stat -c '%a %u' /config/pill-router.toml)" == "600 10001" ]] || fail "starter config written 0600"
[[ "$(docker exec "$NAME" stat -c '%a' /data)" == 700 ]] || fail "/data is 0700"
docker logs "$NAME" 2>&1 | grep -q "initial portal password seeded" || fail "seed logged"
if docker logs "$NAME" 2>&1 | grep -q "$PASSWORD"; then fail "password leaked into logs"; fi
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
grep -qi '^set-cookie:.*HttpOnly' "$WORK/login.headers" || fail "cookie is HttpOnly"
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
docker logs "$NAME" 2>&1 | grep -q "already set and was kept" || fail "keep warning logged"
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
docker logs "$NAME-ro" 2>&1 | grep -q "/config is not writable" || fail "read-only /config warning"
pass "read-only /config falls back to the image's starter config"

printf '\n%d container checks passed for %s\n' "$PASS" "$IMAGE"
