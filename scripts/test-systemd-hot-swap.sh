#!/usr/bin/env bash
# End-to-end check of hot-swap upgrades under systemd, in a systemd container:
#   scripts/test-systemd-hot-swap.sh BINARY
# BINARY is a debug build of pill-router (the timeout case uses its test hook).
# The unit is the one `pill-router service print --target linux` renders
# (Type=notify, NotifyAccess=all, Restart=on-failure), run as a system unit.
# Cases: a swap moves MainPID to the new process and the unit stays active;
# `systemctl reload` swaps; a new process that misses its deadline is rolled
# back with MainPID unchanged; `systemctl stop` while the old process drains
# stops the unit within TimeoutStopSec.
# Needs docker (privileged containers). Creates and removes its own image and
# container. The base image follows the host's /etc/os-release (Debian or
# Ubuntu), so the host-built binary finds the same C library.

set -euo pipefail

BIN="$(realpath "${1:?usage: $0 BINARY}")"
NAME="pr-systemd-$$"
IMAGE="pr-systemd-e2e:$$"
WORK="$(mktemp -d)"
CFG=/srv/pr/pill-router.toml
STARTED=$SECONDS

cleanup() {
	docker rm -f "$NAME" >/dev/null 2>&1 || true
	docker rmi -f "$IMAGE" >/dev/null 2>&1 || true
	rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

PASS=0
pass() {
	PASS=$((PASS + 1))
	printf 'ok   %s  (t=%ss)\n' "$1" "$((SECONDS - STARTED))"
}
fail() {
	printf 'FAIL %s\n' "$1" >&2
	docker exec "$NAME" systemctl status pill-router --no-pager >&2 || true
	docker exec "$NAME" journalctl -u pill-router --no-pager -n 80 >&2 || true
	exit 1
}
ctr() { docker exec "$NAME" "$@"; }
main_pid() { ctr systemctl show -p MainPID --value pill-router; }
state() { ctr systemctl is-active pill-router || true; }
restarts() { ctr systemctl show -p NRestarts --value pill-router; }
alive() { ctr kill -0 "$1" >/dev/null 2>&1; }
router() { ctr pill-router --config "$CFG" "$@"; }
wait_gone() { # wait_gone PID SECONDS
	local i
	for i in $(seq "$(($2 * 10))"); do
		alive "$1" || return 0
		sleep 0.1
	done
	return 1
}

# shellcheck disable=SC1091
. /etc/os-release
case "${ID:-}" in
debian | ubuntu) ;;
*) fail "host is ${ID:-unknown}; this check builds a Debian or Ubuntu systemd image" ;;
esac
BASE="$ID:${VERSION_ID:?no VERSION_ID in /etc/os-release}"

cat >"$WORK/Dockerfile" <<EOF
FROM $BASE
RUN apt-get update \\
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends systemd systemd-sysv dbus python3 curl ca-certificates procps \\
 && rm -rf /var/lib/apt/lists/*
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
EOF
docker build -q -t "$IMAGE" "$WORK" >/dev/null || fail "building the systemd image from $BASE"
docker run -d --name "$NAME" --privileged --cgroupns=private \
	--tmpfs /run --tmpfs /run/lock \
	-v "$BIN:/usr/local/bin/pill-router:ro" "$IMAGE" >/dev/null || fail "starting a privileged systemd container"
for _ in $(seq 120); do
	s="$(ctr systemctl is-system-running 2>/dev/null || true)"
	case "$s" in running | degraded) break ;; esac
	sleep 0.5
done
case "$s" in running | degraded) ;; *) fail "systemd in the container is not up (state: ${s:-none})" ;; esac
printf 'systemd %s in %s (%s)\n' "$(ctr systemctl --version | sed -n 1p)" "$BASE" "$s"
pass "systemd runs in a container"

# A mock upstream that streams a slow chat completion (40 chunks, 0.5 s apart).
cat >"$WORK/upstream.py" <<'EOF'
import http.server, json, time

class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a):
        pass
    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", "0")))
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("connection", "close")
        self.end_headers()
        for i in range(40):
            chunk = {"id": "c", "object": "chat.completion.chunk", "model": "gpt-slow",
                     "choices": [{"index": 0, "delta": {"content": f"c{i} "}, "finish_reason": None}]}
            self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
            self.wfile.flush()
            time.sleep(0.5)
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()

http.server.ThreadingHTTPServer(("127.0.0.1", 9999), H).serve_forever()
EOF
cat >"$WORK/pill-router.toml" <<'EOF'
[server]
bind = "127.0.0.1:8317"
data_dir = "/srv/pr/data"
drain_timeout_secs = 30

[pollers]
enabled = false
anthropic_base_url = "http://127.0.0.1:9"
openai_base_url = "http://127.0.0.1:9"
antigravity_quota_base_url = "http://127.0.0.1:9"

[[api_providers]]
id = "mock"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9999/v1"
api_keys = ["sk-mock-systemd-0123456789"]

[[models]]
model = "gpt-slow"
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["mock"] }
EOF
printf 'PILL_ROUTER_LOG=info\n' >"$WORK/env"
ctr mkdir -p /srv/pr
docker cp "$WORK/upstream.py" "$NAME:/srv/pr/upstream.py"
docker cp "$WORK/pill-router.toml" "$NAME:$CFG"
docker cp "$WORK/env" "$NAME:/srv/pr/env"
ctr chmod 600 /srv/pr/env
ctr systemd-run --unit=mock-upstream --quiet python3 /srv/pr/upstream.py

ctr sh -c "cd /srv/pr && pill-router --config $CFG service print --target linux --binary /usr/local/bin/pill-router --env-file /srv/pr/env" >"$WORK/unit"
# shellcheck disable=SC2016 # $MAINPID is systemd's, not ours
for want in Type=notify NotifyAccess=all Restart=on-failure 'ExecReload=/bin/kill -USR2 $MAINPID'; do
	grep -qxF "$want" "$WORK/unit" || fail "rendered unit lacks $want"
done
sed 's/^WantedBy=default.target$/WantedBy=multi-user.target/' "$WORK/unit" >"$WORK/pill-router.service"
docker cp "$WORK/pill-router.service" "$NAME:/etc/systemd/system/pill-router.service"
printf -- '--- rendered unit ---\n'
cat "$WORK/pill-router.service"
printf -- '---\n'
ctr systemctl daemon-reload
ctr systemctl start pill-router
[ "$(state)" = active ] || fail "the unit did not start"
P0="$(main_pid)"
pass "Type=notify unit active, MainPID $P0"

# 1. A swap: MainPID moves to the new process; the unit stays active after the
#    old process exits.
out="$(router upgrade 2>&1)" || fail "upgrade failed: $out"
printf '%s\n' "$out" | sed 's/^/     | /'
P1="$(main_pid)"
[ "$P1" != "$P0" ] || fail "MainPID did not move ($P0)"
[ "$(ctr cat /srv/pr/data/private/router.pid)" = "$P1" ] || fail "router.pid is not MainPID $P1"
wait_gone "$P0" 40 || fail "old process $P0 still runs"
sleep 2
[ "$(state)" = active ] || fail "the unit is $(state) after the old process exited"
[ "$(main_pid)" = "$P1" ] || fail "MainPID is $(main_pid), not $P1"
[ "$(restarts)" = 0 ] || fail "systemd restarted the unit"
ctr curl -fsS http://127.0.0.1:8317/healthz >/dev/null || fail "healthz after the swap"
pass "swap: MainPID $P0 -> $P1, old exited, unit active, no restart"

# 2. `systemctl reload` is the same hot swap.
ctr systemctl reload pill-router
P2="$P1"
for _ in $(seq 300); do
	P2="$(main_pid)"
	[ "$P2" != "$P1" ] && break
	sleep 0.1
done
[ "$P2" != "$P1" ] || fail "reload did not move MainPID"
wait_gone "$P1" 40 || fail "old process $P1 still runs after reload"
sleep 1
[ "$(state)" = active ] || fail "the unit is $(state) after reload"
[ "$(ctr cat /srv/pr/data/private/router.pid)" = "$P2" ] || fail "router.pid is not MainPID $P2"
pass "reload: MainPID $P1 -> $P2, unit active"

# 3. A new process that misses its deadline (held 8 s before its bootstrap;
#    timeout 5 s): rolled back before it commits; MainPID never moves.
printf 'PILL_ROUTER_LOG=info\nPILL_ROUTER_TEST_PREPARE_DELAY_MS=8000\n' >"$WORK/env"
docker cp "$WORK/env" "$NAME:/srv/pr/env"
ctr systemctl restart pill-router
P3="$(main_pid)"
if out="$(router upgrade --timeout 5 2>&1)"; then
	fail "upgrade succeeded although the new process was held past its deadline: $out"
fi
printf '%s\n' "$out" | sed 's/^/     | /'
case "$out" in *"not prepared within 5 s"*) ;; *) fail "unexpected rollback reason: $out" ;; esac
sleep 2
[ "$(state)" = active ] || fail "the unit is $(state) after the rollback"
[ "$(main_pid)" = "$P3" ] || fail "MainPID moved to $(main_pid) on a rollback (was $P3)"
[ "$(ctr cat /srv/pr/data/private/router.pid)" = "$P3" ] || fail "router.pid changed on a rollback"
ctr curl -fsS http://127.0.0.1:8317/healthz >/dev/null || fail "healthz after the rollback"
pass "timeout rollback: unit active, MainPID still $P3"

# 4. `systemctl stop` while the old process drains a stream: the unit stops
#    within TimeoutStopSec.
printf 'PILL_ROUTER_LOG=info\n' >"$WORK/env"
docker cp "$WORK/env" "$NAME:/srv/pr/env"
ctr systemctl restart pill-router
P4="$(main_pid)"
docker exec -d "$NAME" sh -c 'curl -sN -X POST http://127.0.0.1:8317/v1/chat/completions -H "content-type: application/json" -d "{\"model\":\"gpt-slow\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" >/tmp/slow.out 2>&1'
sleep 1
out="$(router upgrade 2>&1)" || fail "upgrade before the stop failed: $out"
P5="$(main_pid)"
[ "$P5" != "$P4" ] || fail "MainPID did not move before the stop"
alive "$P4" || fail "old process $P4 is not draining the stream"
limit_us="$(ctr systemctl show -p TimeoutStopUSec --value pill-router)"
t0=$SECONDS
ctr systemctl stop pill-router
took=$((SECONDS - t0))
[ "$(state)" = inactive ] || fail "the unit is $(state) after stop"
alive "$P4" && fail "old process $P4 survived the stop"
alive "$P5" && fail "process $P5 survived the stop"
printf '     | stop took %ss (TimeoutStopSec %s)\n' "$took" "$limit_us"
[ "$took" -lt 90 ] || fail "stop took ${took}s"
result="$(ctr systemctl show -p Result --value pill-router)"
[ "$result" = success ] || fail "unit result is $result (killed at the stop timeout?)"
pass "stop mid-drain: inactive in ${took}s, result $result"

printf -- '--- handover timeline (journal) ---\n'
ctr journalctl -u pill-router --no-pager -o cat | sed -e 's/\x1b\[[0-9;]*m//g' -n -e '/upgrade: /s/^/     | /p'
printf '%s checks passed\n' "$PASS"
