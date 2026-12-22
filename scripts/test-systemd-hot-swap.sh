#!/usr/bin/env bash
# End-to-end check of hot-swap upgrades under systemd, in a systemd container:
#   scripts/test-systemd-hot-swap.sh BINARY [MOCK_HARNESS]
# BINARY is a debug build of pill-router (the timeout and post-drain crash
# cases use its test hooks).
# MOCK_HARNESS is the workspace's mock-acp-harness test fixture (default: beside
# BINARY, where `cargo build --workspace` puts it).
# The unit is the one `pill-router service print --target linux` renders
# (Type=notify, NotifyAccess=all, Restart=on-failure), run as a system unit.
# Cases: a swap moves MainPID to the new process and the unit stays active;
# `systemctl reload` swaps; a new process that misses its deadline is rolled
# back with MainPID unchanged; `systemctl stop` while the old process drains
# stops the unit within TimeoutStopSec; a swapped-in MainPID killed after the
# old process exited (re-parented to PID 1) is restarted, also with a harness
# it spawned leaving a long-lived process in the unit cgroup; a swapped-in
# MainPID killed while the old process still drains (still the old one's
# child, so systemd cannot see it die: the old process takes the main PID
# back and exits non-zero) is restarted under Restart=on-failure and, via a
# drop-in, Restart=always, well before the drain would have ended; one
# killed after the old process drained but before it exited (held there by a
# debug hook) is left for systemd to reap and is restarted too.
# MID_DRAIN_EXPECT (restart | miss) says what the mid-drain cases expect;
# `miss` (for a router without that fix) reports them as XFAIL and fails a
# restart as XPASS.
# Needs docker (privileged containers). Creates and removes its own image and
# container. The base image follows the host's /etc/os-release (Debian or
# Ubuntu), so the host-built binary finds the same C library.

set -euo pipefail

BIN="$(realpath "${1:?usage: $0 BINARY [MOCK_HARNESS]}")"
HARNESS="${2:-$(dirname "$BIN")/mock-acp-harness}"
[ -x "$HARNESS" ] || {
	printf 'FAIL no mock-acp-harness at %s (cargo build --workspace builds it)\n' "$HARNESS" >&2
	exit 1
}
HARNESS="$(realpath "$HARNESS")"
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

MID_DRAIN_EXPECT="${MID_DRAIN_EXPECT:-restart}"
case "$MID_DRAIN_EXPECT" in miss | restart) ;; *)
	printf 'FAIL MID_DRAIN_EXPECT is %s, not miss or restart\n' "$MID_DRAIN_EXPECT" >&2
	exit 1
	;;
esac

PASS=0
XFAIL=0
pass() {
	PASS=$((PASS + 1))
	printf 'ok   %s  (t=%ss)\n' "$1" "$((SECONDS - STARTED))"
}
xfail() {
	XFAIL=$((XFAIL + 1))
	printf 'XFAIL %s  (t=%ss)\n' "$1" "$((SECONDS - STARTED))"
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
now_ms() {
	local t="${EPOCHREALTIME//[!0-9]/}"
	printf '%s\n' "$((10#$t / 1000))"
}
router() { ctr pill-router --config "$CFG" "$@"; }
wait_gone() { # wait_gone PID SECONDS
	for _ in $(seq "$(($2 * 10))"); do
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
	-v "$BIN:/usr/local/bin/pill-router:ro" \
	-v "$HARNESS:/usr/local/bin/mock-acp-harness:ro" "$IMAGE" >/dev/null || fail "starting a privileged systemd container"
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

# 5-6 run with a Claude Code account whose harness is a test wrapper: it starts
# a long-lived process in the harness's process group (as a harness's helpers
# would), then runs the mock-acp-harness fixture. No router test hook needed:
# the config's [harness.binaries] override, as the integration tests use.
# The account has no credential, so health would flag it broken (SIGNIN) and
# routing would skip it: [health] only flags here, and probes nothing.
cat >"$WORK/harness.sh" <<'EOF'
#!/bin/sh
/bin/sleep 86399 </dev/null >/dev/null 2>&1 &
exec /usr/local/bin/mock-acp-harness "$@"
EOF
cat >>"$WORK/pill-router.toml" <<'EOF'

[health]
enforce = false
probe = false

[harness.binaries.claude_code]
path = "/srv/pr/harness.sh"

[[accounts]]
id = "cc-1"
provider = "claude_code"

[[models]]
model = "claude-opus-5-5"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }
EOF
docker cp "$WORK/harness.sh" "$NAME:/srv/pr/harness.sh"
ctr chmod 755 /srv/pr/harness.sh
docker cp "$WORK/pill-router.toml" "$NAME:$CFG"

unit_procs() {
	local cg
	cg="$(ctr systemctl show -p ControlGroup --value pill-router)"
	ctr cat "/sys/fs/cgroup$cg/cgroup.procs"
}
in_unit_cgroup() { # in_unit_cgroup PID
	local cg
	cg="$(ctr cat "/proc/$1/cgroup")"
	case "$cg" in *"/system.slice/pill-router.service"*) return 0 ;; esac
	return 1
}
one_pid() { # one_pid WHAT PIDS: PIDS is exactly one PID
	case "$2" in "" | *[!0-9]*) fail "$1: expected one PID, got '${2//$'\n'/ }'" ;; esac
}
ppid_of() {
	local p
	p="$(ctr ps -o ppid= -p "$1")" || return 1
	printf '%s\n' "${p// /}"
}
# The journal line a restart must follow: systemd saw its main process end
# this way (the killed MainPID itself, or, mid-drain, the old process that
# took the main PID back).
KILLED_LINE='Main process exited, code=killed, status=9/KILL'
FAILED_LINE='Main process exited, code=exited, status=1/FAILURE'
EXIT_LINE="$KILLED_LINE"
exits_logged() { # EXIT_LINE lines in the unit's journal so far
	local j
	j="$(ctr journalctl -u pill-router --no-pager -o cat)"
	grep -cF "$EXIT_LINE" <<<"$j" || true
}
# fresh_swap LABEL: (re)start the unit, hot swap, wait for the old process to
# exit; the new one is then re-parented to PID 1 (systemd). Sets SWAPPED.
fresh_swap() {
	local old out ppid
	ctr systemctl restart pill-router
	[ "$(state)" = active ] || fail "$1: the unit did not start"
	old="$(main_pid)"
	out="$(router upgrade 2>&1)" || fail "$1: upgrade failed: $out"
	SWAPPED="$(main_pid)"
	[ "$SWAPPED" != "$old" ] || fail "$1: MainPID did not move ($old)"
	wait_gone "$old" 40 || fail "$1: old process $old still runs"
	sleep 1
	[ "$(state)" = active ] || fail "$1: the unit is $(state) after the swap"
	[ "$(main_pid)" = "$SWAPPED" ] || fail "$1: MainPID is $(main_pid), not $SWAPPED"
	ppid="$(ppid_of "$SWAPPED")" || fail "$1: no ppid for $SWAPPED"
	[ "$ppid" = 1 ] || fail "$1: swapped-in $SWAPPED has ppid $ppid, not 1, after the old process exited"
	printf '     | %s: swapped %s -> %s, old exited, new ppid %s\n' "$1" "$old" "$SWAPPED" "$ppid"
}
# crash_watch LABEL PID BOUND WATCH [OLD]: PID must be the MainPID; kill -9 it
# and watch the unit for up to WATCH s, logging every change of its state (and
# OLD's exit). Sets NOTICED_MS (state or MainPID moved), UP_MS and RESTARTED
# (NRestarts up and a new MainPID active/running, i.e. past READY), N0, N1 and
# EXITS0. Returns 0 when the unit was back within BOUND s.
# With KILLED_AT_MS set, the caller has already checked MainPID, read N0 and
# EXITS0, and killed PID at that time (ms since the epoch); only the watch runs.
crash_watch() {
	local label="$1" pid="$2" bound_ms=$(($3 * 1000)) watch_ms=$(($4 * 1000)) old="${5:-}"
	local t0 now props k v a s m n r cur last=""
	NOTICED_MS=""
	UP_MS=""
	RESTARTED=""
	if [ -n "${KILLED_AT_MS:-}" ]; then
		t0="$KILLED_AT_MS"
	else
		[ "$(main_pid)" = "$pid" ] || fail "$label: MainPID is $(main_pid), not the swapped-in $pid"
		N0="$(restarts)"
		EXITS0="$(exits_logged)"
		t0="$(now_ms)"
		ctr kill -9 "$pid"
	fi
	while :; do
		now=$(($(now_ms) - t0))
		props="$(ctr systemctl show -p ActiveState -p SubState -p MainPID -p NRestarts -p Result pill-router)"
		a="" s="" m="" n="" r=""
		while IFS='=' read -r k v; do
			case "$k" in
			ActiveState) a="$v" ;;
			SubState) s="$v" ;;
			MainPID) m="$v" ;;
			NRestarts) n="$v" ;;
			Result) r="$v" ;;
			esac
		done <<<"$props"
		cur="$a/$s MainPID=$m NRestarts=$n Result=$r"
		if [ -n "$old" ] && ! alive "$old"; then
			printf '     | %s: +%sms old process %s exited\n' "$label" "$now" "$old"
			old=""
		fi
		if [ "$cur" != "$last" ]; then
			printf '     | %s: +%sms %s\n' "$label" "$now" "$cur"
			last="$cur"
		fi
		if [ -z "$NOTICED_MS" ] && { [ "$a" != active ] || [ "$m" != "$pid" ]; }; then
			NOTICED_MS="$now"
		fi
		if [ "$a" = active ] && [ "$s" = running ] && [ "${m:-0}" != 0 ] && [ "$m" != "$pid" ] && [ "${n:-0}" -gt "$N0" ]; then
			UP_MS="$now"
			RESTARTED="$m"
			break
		fi
		[ "$now" -lt "$watch_ms" ] || break
		sleep 0.1
	done
	N1="$n"
	[ -n "$UP_MS" ] && [ "$UP_MS" -le "$bound_ms" ]
}
# restarted_ok LABEL PID: after crash_watch returned 0 for the killed PID.
restarted_ok() {
	local k
	[ "$N1" = $((N0 + 1)) ] || fail "$1: NRestarts $N0 -> $N1, not +1"
	alive "$2" && fail "$1: killed process $2 still runs"
	for _ in $(seq 100); do
		ctr curl -fsS http://127.0.0.1:8317/healthz >/dev/null 2>&1 && break
		sleep 0.1
	done
	ctr curl -fsS http://127.0.0.1:8317/healthz >/dev/null || fail "$1: healthz after the restart"
	[ "$(ctr cat /srv/pr/data/private/router.pid)" = "$RESTARTED" ] || fail "$1: router.pid is not MainPID $RESTARTED"
	k="$EXITS0"
	for _ in $(seq 30); do
		k="$(exits_logged)"
		[ "$k" -gt "$EXITS0" ] && break
		sleep 0.1
	done
	[ "$k" -gt "$EXITS0" ] || fail "$1: systemd logged no '$EXIT_LINE' after killing $2"
	printf '     | %s: NRestarts %s -> %s, MainPID %s active/running at +%sms, healthz 200, journal: %s\n' \
		"$1" "$N0" "$N1" "$RESTARTED" "$UP_MS" "$EXIT_LINE"
}

# 5. A crash after a swap (old process gone, MainPID re-parented to systemd):
#    systemd restarts the unit.
fresh_swap "crash after swap"
procs="$(unit_procs)"
[ "$procs" = "$SWAPPED" ] || fail "crash after swap: the unit cgroup holds more than MainPID $SWAPPED: ${procs//$'\n'/ }"
crash_watch "crash after swap" "$SWAPPED" 30 30 || fail "crash after swap: not back within 30 s (seen at +${NOTICED_MS:-never}ms)"
restarted_ok "crash after swap" "$SWAPPED"
pass "crash after swap: kill -9 $SWAPPED (ppid 1), seen +${NOTICED_MS}ms, restarted as $RESTARTED, serving +${UP_MS}ms"

# 6. The same with a harness the swapped-in process spawned and a long-lived
#    process of that harness left in the unit cgroup.
fresh_swap "crash with harness child"
code="$(ctr curl -sS --max-time 60 -o /tmp/acp.out -w '%{http_code}' -X POST http://127.0.0.1:8317/v1/chat/completions \
	-H 'content-type: application/json' \
	-d '{"model":"claude-opus-5-5","messages":[{"role":"user","content":"hi"}]}')" || code="curl failed"
printf '     | crash with harness child: ACP request -> %s %s\n' "$code" "$(ctr head -c 160 /tmp/acp.out || true)"
hp="$(ctr pgrep -P "$SWAPPED" -f /usr/local/bin/mock-acp-harness || true)"
one_pid "crash with harness child: mock-acp-harness child of MainPID $SWAPPED (request: $code)" "$hp"
lp="$(ctr pgrep -P "$hp" -x -f '/bin/sleep 86399' || true)"
one_pid "crash with harness child: long-lived child of harness $hp" "$lp"
in_unit_cgroup "$hp" || fail "crash with harness child: harness $hp is not in the unit cgroup"
in_unit_cgroup "$lp" || fail "crash with harness child: process $lp is not in the unit cgroup"
procs="$(unit_procs)"
printf '     | crash with harness child: harness %s (ppid %s), long-lived %s (ppid %s); unit cgroup: %s\n' \
	"$hp" "$SWAPPED" "$lp" "$hp" "${procs//$'\n'/ }"
crash_watch "crash with harness child" "$SWAPPED" 30 30 || fail "crash with harness child: not back within 30 s (seen at +${NOTICED_MS:-never}ms)"
restarted_ok "crash with harness child" "$SWAPPED"
alive "$lp" && fail "crash with harness child: long-lived process $lp survived into the new instance (cgroup: $(ctr cat "/proc/$lp/cgroup" 2>/dev/null || echo gone))"
printf '     | crash with harness child: long-lived process %s ended with the old instance\n' "$lp"
pass "crash with harness child: kill -9 $SWAPPED with $lp in the cgroup, seen +${NOTICED_MS}ms, restarted as $RESTARTED, serving +${UP_MS}ms, $lp ended"

# 7. A crash mid-drain: kill the swapped-in MainPID while the old process
#    still drains a stream (40 chunks, 0.5 s apart; drain_timeout_secs 30).
#    The new process is then the old one's child, not systemd's: the window
#    of systemd's "not our child" warning. The old process sees the crash,
#    takes the main PID back and exits non-zero. The unit must be back within
#    15 s, well before the drain ends, so a restart that only follows the
#    drain fails.
# mid_drain_crash LABEL: sets MID_OLD, MID_NEW; returns crash_watch's status.
mid_drain_crash() {
	local label="$1" out ppid
	ctr systemctl restart pill-router
	[ "$(state)" = active ] || fail "$label: the unit did not start"
	MID_OLD="$(main_pid)"
	docker exec -d "$NAME" sh -c 'curl -sN -X POST http://127.0.0.1:8317/v1/chat/completions -H "content-type: application/json" -d "{\"model\":\"gpt-slow\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" >/tmp/slow7.out 2>&1'
	sleep 1
	out="$(router upgrade 2>&1)" || fail "$label: upgrade failed: $out"
	MID_NEW="$(main_pid)"
	[ "$MID_NEW" != "$MID_OLD" ] || fail "$label: MainPID did not move ($MID_OLD)"
	alive "$MID_OLD" || fail "$label: old process $MID_OLD is not draining the stream"
	ppid="$(ppid_of "$MID_NEW")" || fail "$label: no ppid for $MID_NEW"
	[ "$ppid" = "$MID_OLD" ] || fail "$label: swapped-in $MID_NEW has ppid $ppid, not the draining old process $MID_OLD"
	printf '     | %s: swapped %s -> %s; old still draining; new ppid %s (the old process)\n' "$label" "$MID_OLD" "$MID_NEW" "$ppid"
	crash_watch "$label" "$MID_NEW" 15 45 "$MID_OLD"
}
# mid_drain_case LABEL: runs mid_drain_crash and judges it by MID_DRAIN_EXPECT.
mid_drain_case() {
	local label="$1" late state_now
	if mid_drain_crash "$label"; then
		restarted_ok "$label" "$MID_NEW"
		[ "$MID_DRAIN_EXPECT" = restart ] || fail "$label: XPASS, back within 15 s although MID_DRAIN_EXPECT=miss"
		pass "$label: kill -9 $MID_NEW (ppid $MID_OLD, draining), seen +${NOTICED_MS}ms, restarted as $RESTARTED, serving +${UP_MS}ms"
		return
	fi
	state_now="$(ctr systemctl show -p ActiveState -p SubState -p Result -p NRestarts -p MainPID pill-router)"
	state_now="${state_now//$'\n'/ }"
	if [ -n "$UP_MS" ]; then late="restarted only at +${UP_MS}ms as $RESTARTED"; else late="no restart within 45 s"; fi
	[ "$MID_DRAIN_EXPECT" = miss ] || fail "$label: not back within 15 s: seen at +${NOTICED_MS:-never}ms, $late; now $state_now"
	xfail "$label: kill -9 $MID_NEW (ppid $MID_OLD, draining): seen at +${NOTICED_MS:-never}ms, $late, NRestarts $N0 -> $N1; now $state_now (known miss, MID_DRAIN_EXPECT=miss)"
}

EXIT_LINE="$FAILED_LINE"
mid_drain_case "crash mid-drain"

# 7b. The same under Restart=always (a drop-in), as production units may set.
ctr mkdir -p /etc/systemd/system/pill-router.service.d
printf '[Service]\nRestart=always\n' >"$WORK/always.conf"
docker cp "$WORK/always.conf" "$NAME:/etc/systemd/system/pill-router.service.d/always.conf"
ctr systemctl daemon-reload
[ "$(ctr systemctl show -p Restart --value pill-router)" = always ] || fail "the Restart=always drop-in did not apply"
mid_drain_case "crash mid-drain, Restart=always"
ctr rm -f /etc/systemd/system/pill-router.service.d/always.conf
ctr systemctl daemon-reload

# 7c. A crash after the drain, before the old process exits (the debug hook
#     PILL_ROUTER_TEST_EXIT_DELAY_MS holds it 8 s past "old drained", where
#     its harness shutdown would otherwise take milliseconds to seconds). The
#     old process no longer watches the new one there and must not reap it
#     either: the killed process stays its zombie until it exits, is then
#     re-parented to systemd, and systemd restarts on its SIGKILL status
#     (Restart=on-failure), within 20 s (the rest of the 8 s hold, RestartSec=5,
#     then startup: ~13 s on boat.dev).
#     The checks inside the hold (old drained and alive, new its child and
#     MainPID, the kill, 0.5 s, old still alive, the killed one's stat and
#     ppid) run in one shell in the container: a docker exec each could
#     outlast the hold on a busy host and leave nothing to check.
printf 'PILL_ROUTER_LOG=info\nPILL_ROUTER_TEST_EXIT_DELAY_MS=8000\n' >"$WORK/env"
docker cp "$WORK/env" "$NAME:/srv/pr/env"
EXIT_LINE="$KILLED_LINE"
label="crash after the drain"
ctr systemctl restart pill-router
[ "$(state)" = active ] || fail "$label: the unit did not start"
old7c="$(main_pid)"
out="$(router upgrade 2>&1)" || fail "$label: upgrade failed: $out"
new7c="$(main_pid)"
[ "$new7c" != "$old7c" ] || fail "$label: MainPID did not move ($old7c)"
# Prints `killed MS NRESTARTS EXITS STAT PPID` (STAT,PPID of the killed
# process 0.5 s on, `gone` if reaped), else what failed.
# shellcheck disable=SC2016 # expanded by the shell in the container
hold_check='old=$1 new=$2 line=$3 i=0
while :; do
	j=$(journalctl -u pill-router --no-pager -o cat | sed "s/\x1b\[[0-9;]*m//g")
	case "$j" in *"upgrade: old drained old_pid=$old "*) break ;; esac
	i=$((i + 1))
	[ "$i" -lt 100 ] || { echo "old process $old never logged old drained"; exit 0; }
	sleep 0.1
done
kill -0 "$old" 2>/dev/null || { echo "old process $old exited before the hold"; exit 0; }
p=$(ps -o ppid= -p "$new" | tr -d " ")
[ "$p" = "$old" ] || { echo "$new has ppid ${p:-none}, not the held old process $old"; exit 0; }
m=$(systemctl show -p MainPID --value pill-router)
[ "$m" = "$new" ] || { echo "MainPID is $m, not the swapped-in $new"; exit 0; }
n=$(systemctl show -p NRestarts --value pill-router)
e=$(journalctl -u pill-router --no-pager -o cat | grep -cF "$line" || true)
t=$(date +%s%3N)
kill -9 "$new"
sleep 0.5
kill -0 "$old" 2>/dev/null || { echo "old process $old exited within 0.5 s of the kill, before the check"; exit 0; }
z=$(ps -o stat=,ppid= -p "$new") || z=gone
echo killed "$t" "$n" "$e" $z'
held="$(ctr sh -c "$hold_check" sh "$old7c" "$new7c" "$KILLED_LINE")" || fail "$label: the check in the hold failed: $held"
case "$held" in killed\ *) ;; *) fail "$label: $held" ;; esac
read -r _ KILLED_AT_MS N0 EXITS0 zstat zppid <<<"$held"
printf '     | %s: swapped %s -> %s; old drained, held; new ppid %s; killed %s: stat,ppid = %s %s at +500ms\n' \
	"$label" "$old7c" "$new7c" "$old7c" "$new7c" "$zstat" "${zppid:-}"
case "$zstat" in Z*) ;; *) zppid="" ;; esac
[ "${zppid:-}" = "$old7c" ] || fail "$label: killed $new7c was not left a zombie of $old7c while it ran: '$zstat ${zppid:-}'"
crash_watch "$label" "$new7c" 20 30 "$old7c" || fail "$label: not back within 20 s (seen at +${NOTICED_MS:-never}ms, up at +${UP_MS:-never}ms)"
KILLED_AT_MS=""
restarted_ok "$label" "$new7c"
pass "$label: kill -9 $new7c (ppid $old7c, held after its drain): a zombie until $old7c exited, restarted as $RESTARTED, serving +${UP_MS}ms"
printf 'PILL_ROUTER_LOG=info\n' >"$WORK/env"
docker cp "$WORK/env" "$NAME:/srv/pr/env"

printf -- '--- systemd on the swapped-in MainPIDs (journal) ---\n'
ctr journalctl -u pill-router --no-pager -o short-precise |
	sed -n -E '/not our child|Main process exited|Scheduled restart job|Deactivated|Failed with result|Started pill|Stopped pill|Stopping pill/s/^/     | /p'

printf -- '--- handover timeline (journal) ---\n'
ctr journalctl -u pill-router --no-pager -o cat | sed -e 's/\x1b\[[0-9;]*m//g' -n -e '/upgrade: /s/^/     | /p'
printf '%s checks passed, %s expected failures (XFAIL)\n' "$PASS" "$XFAIL"
