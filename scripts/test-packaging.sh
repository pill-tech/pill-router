#!/usr/bin/env bash
# Tests for install.sh and scripts/render-homebrew-formula.sh against a local
# fake release server. Needs python3; the formula syntax check needs ruby
# (skipped with a notice when ruby is missing, unless REQUIRE_RUBY=1).

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
INSTALL_SH="$ROOT/install.sh"
RENDER="$ROOT/scripts/render-homebrew-formula.sh"

WORK="$(mktemp -d)"
SERVER_PID=""
cleanup() {
	# python3 may be a wrapper (e.g. a package-firewall shim): stop the real
	# server by the PID it recorded, then the wrapper.
	if [[ -s "$WORK/server.pid" ]]; then
		kill "$(cat "$WORK/server.pid")" 2>/dev/null || true
	fi
	if [[ -n "$SERVER_PID" ]]; then
		kill "$SERVER_PID" 2>/dev/null || true
		wait "$SERVER_PID" 2>/dev/null || true
	fi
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
	if [[ -n "${2:-}" && -f "$2" ]]; then
		sed 's/^/     | /' "$2" >&2
	fi
	exit 1
}

sha256() {
	if command -v sha256sum >/dev/null 2>&1; then
		sha256sum "$1" | awk '{print $1}'
	else
		shasum -a 256 "$1" | awk '{print $1}'
	fi
}

TARGETS=(aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu)

# make_release TAG [MODE]; MODE: good (default), badsum, nosum, badbin (binary fails to run)
make_release() {
	local tag="$1" mode="${2:-good}" version="${1#v}"
	local dir="$WORK/srv/releases/download/$tag"
	mkdir -p "$dir"
	local t
	for t in "${TARGETS[@]}"; do
		local name="pill-router-${tag}-${t}"
		local stage="$WORK/stage/$tag/$name"
		mkdir -p "$stage"
		if [[ "$mode" == badbin ]]; then
			printf '#!/bin/sh\necho "broken build" >&2\nexit 1\n' >"$stage/pill-router"
		else
			cat >"$stage/pill-router" <<EOF
#!/bin/sh
if [ "\${1:-}" = version ]; then echo "pill-router ${version}"; exit 0; fi
echo "fake pill-router" >&2; exit 2
EOF
		fi
		chmod 0755 "$stage/pill-router"
		printf '# example %s\n[server]\ndata_dir = "data"\n' "$tag" >"$stage/pill-router.example.toml"
		printf 'readme\n' >"$stage/README.md"
		printf 'license\n' >"$stage/LICENSE"
		printf 'notices\n' >"$stage/THIRD_PARTY_NOTICES.md"
		tar -C "$WORK/stage/$tag" -czf "$dir/$name.tar.gz" "$name"
	done
	(
		cd "$dir"
		for f in pill-router-*.tar.gz; do
			printf '%s  %s\n' "$(sha256 "$f")" "$f"
		done
	) | LC_ALL=C sort -k2 >"$dir/SHA256SUMS.txt"
	case "$mode" in
	badsum)
		awk '{print "0000000000000000000000000000000000000000000000000000000000000000  " $2}' \
			"$dir/SHA256SUMS.txt" >"$dir/SHA256SUMS.tmp"
		mv "$dir/SHA256SUMS.tmp" "$dir/SHA256SUMS.txt"
		;;
	nosum)
		: >"$dir/SHA256SUMS.txt"
		;;
	esac
}

make_release v9.8.7
make_release v9.8.8 badsum
make_release v9.8.9 nosum
make_release v10.0.0-rc.1
make_release v9.9.0 badbin

# --- fake GitHub release server ---------------------------------------------
mkdir -p "$WORK/py"
cat >"$WORK/py/server.py" <<'PY'
import functools, http.server, os, sys, threading

root, port_file, pid_file = sys.argv[1], sys.argv[2], sys.argv[3]
with open(pid_file, "w") as f:
    f.write(str(os.getpid()))

class Handler(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        if self.path.rstrip("/") == "/releases/latest":
            self.send_response(302)
            self.send_header("Location", "/releases/tag/v9.8.7")
            self.end_headers()
            return
        if self.path.startswith("/releases/tag/"):
            body = b"release page"
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        super().do_GET()

    def log_message(self, *args):
        pass

srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Handler, directory=root))
with open(port_file, "w") as f:
    f.write(str(srv.server_address[1]))
threading.Timer(600, srv.shutdown).start()  # never outlive the test run
srv.serve_forever()
PY
python3 -I "$WORK/py/server.py" "$WORK/srv" "$WORK/port" "$WORK/server.pid" >/dev/null 2>&1 &
SERVER_PID=$!
for _ in $(seq 1 100); do
	[[ -s "$WORK/port" ]] && break
	sleep 0.1
done
[[ -s "$WORK/port" ]] || fail "fake release server did not start"
PORT="$(cat "$WORK/port")"
BASE="http://127.0.0.1:${PORT}/releases/download"

# run_install NAME [args...]: isolated HOME, no PILL_ROUTER_* from the caller.
run_install() {
	local name="$1"
	shift
	local home="$WORK/home-$name"
	mkdir -p "$home"
	env -i PATH="/usr/bin:/bin:/usr/sbin:/sbin:${EXTRA_PATH:-}" HOME="$home" \
		PILL_ROUTER_BASE_URL="$BASE" "$@"
}

# 1. Latest release (redirect), default install dir, PATH hint, example config.
LOG="$WORK/log1"
if ! run_install latest sh "$INSTALL_SH" >"$LOG" 2>&1; then fail "install latest" "$LOG"; fi
H="$WORK/home-latest"
[[ -x "$H/.local/bin/pill-router" ]] || fail "binary installed in ~/.local/bin" "$LOG"
[[ "$("$H/.local/bin/pill-router" version)" == "pill-router 9.8.7" ]] || fail "latest resolved to v9.8.7" "$LOG"
grep -q "checksum verified" "$LOG" || fail "checksum verified message" "$LOG"
HBIN="$(cd "$H/.local/bin" && pwd -P)" # the installer prints the physical path
grep -q "export PATH=\"$HBIN:\$PATH\"" "$LOG" || fail "PATH hint printed" "$LOG"
grep -q "cd \"$H/.config/pill-router\"" "$LOG" || fail "next steps cd to the config directory" "$LOG"
grep -q "# example v9.8.7" "$H/.config/pill-router/pill-router.example.toml" || fail "example config copied" "$LOG"
[[ ! -e "$H/.config/pill-router/pill-router.toml" ]] || fail "no pill-router.toml created" "$LOG"
if [[ -n "$(find "$H/.local/bin" -name '.pill-router.tmp*' -print -quit)" ]]; then fail "temp file left behind" "$LOG"; fi
[[ "$(stat -c '%a' "$H/.local/bin/pill-router" 2>/dev/null || stat -f '%Lp' "$H/.local/bin/pill-router")" == "755" ]] ||
	fail "binary mode 0755" "$LOG"
pass "latest release via redirect, default dir, PATH hint, example config"

# 2. --version and --dir flags; existing pill-router.toml preserved; dir on PATH -> no hint.
H="$WORK/home-flags"
mkdir -p "$H/.config/pill-router" "$WORK/bin-flags"
printf 'keep me\n' >"$H/.config/pill-router/pill-router.toml"
LOG="$WORK/log2"
if ! EXTRA_PATH="$WORK/bin-flags" run_install flags sh "$INSTALL_SH" --version v10.0.0-rc.1 --dir "$WORK/bin-flags" >"$LOG" 2>&1; then
	fail "install --version --dir" "$LOG"
fi
[[ "$("$WORK/bin-flags/pill-router" version)" == "pill-router 10.0.0-rc.1" ]] || fail "--version honoured" "$LOG"
[[ "$(cat "$H/.config/pill-router/pill-router.toml")" == "keep me" ]] || fail "existing config preserved" "$LOG"
grep -q "# example v10.0.0-rc.1" "$H/.config/pill-router/pill-router.example.toml" || fail "example refreshed" "$LOG"
if grep -q "export PATH" "$LOG"; then fail "no PATH hint when dir is on PATH" "$LOG"; fi
pass "--version/--dir, existing pill-router.toml preserved, no PATH hint"

# 3. Env vars, XDG_CONFIG_HOME, version without the v prefix, upgrade in place.
LOG="$WORK/log3"
if ! run_install flags env PILL_ROUTER_VERSION=9.8.7 PILL_ROUTER_INSTALL_DIR="$WORK/bin-flags" \
	XDG_CONFIG_HOME="$WORK/xdg" sh "$INSTALL_SH" >"$LOG" 2>&1; then
	fail "install via env vars" "$LOG"
fi
[[ "$("$WORK/bin-flags/pill-router" version)" == "pill-router 9.8.7" ]] || fail "replaced in place" "$LOG"
[[ -f "$WORK/xdg/pill-router/pill-router.example.toml" ]] || fail "XDG_CONFIG_HOME used" "$LOG"
pass "env vars, XDG_CONFIG_HOME, bare version, in-place upgrade"

# 3b. A binary that fails to run is never moved into place: the existing
#     working install stays.
LOG="$WORK/log3b"
if ! run_install keep sh "$INSTALL_SH" --version v9.8.7 --dir "$WORK/bin-keep" >"$LOG" 2>&1; then
	fail "install v9.8.7 before the broken upgrade" "$LOG"
fi
if run_install keep sh "$INSTALL_SH" --version v9.9.0 --dir "$WORK/bin-keep" >"$LOG" 2>&1; then
	fail "a binary that fails to run must not install" "$LOG"
fi
grep -q "failed to run (existing install left untouched)" "$LOG" || fail "smoke failure reported" "$LOG"
[[ "$("$WORK/bin-keep/pill-router" version)" == "pill-router 9.8.7" ]] || fail "existing binary kept" "$LOG"
if [[ -n "$(find "$WORK/bin-keep" -name '.pill-router.tmp*' -print -quit)" ]]; then fail "temp file left behind" "$LOG"; fi
pass "broken download is smoke-tested before mv and leaves the existing binary intact"

# 3c. Another pill-router earlier on PATH (e.g. Homebrew): a notice names it.
mkdir -p "$WORK/shadow" "$WORK/bin-shadowed"
printf '#!/bin/sh\necho "pill-router 0.0.1"\n' >"$WORK/shadow/pill-router"
chmod 0755 "$WORK/shadow/pill-router"
LOG="$WORK/log3c"
if ! EXTRA_PATH="$WORK/shadow:$WORK/bin-shadowed" run_install shadow sh "$INSTALL_SH" --version v9.8.7 \
	--dir "$WORK/bin-shadowed" >"$LOG" 2>&1; then
	fail "install with a shadowing pill-router" "$LOG"
fi
grep -q "another pill-router comes first on your PATH: $WORK/shadow/pill-router" "$LOG" || fail "shadow notice" "$LOG"
if grep -q "export PATH" "$LOG"; then fail "no PATH hint when the dir is on PATH" "$LOG"; fi
pass "notice when another pill-router comes first on PATH"

# 3d. A truncated download (`curl | sh` cut off) runs nothing: main is called
#     only on the last line.
total="$(wc -c <"$INSTALL_SH")"
for cut in $((total / 4)) $((total / 2)) $((total - 2)); do
	head -c "$cut" "$INSTALL_SH" >"$WORK/truncated.sh"
	run_install trunc sh "$WORK/truncated.sh" --version v9.8.7 --dir "$WORK/bin-trunc" >"$WORK/log3d" 2>&1 || true
	[[ ! -e "$WORK/bin-trunc" ]] || fail "truncated installer (${cut} bytes) must not install" "$WORK/log3d"
done
pass "truncated installer runs nothing"

# 4. Checksum mismatch: fails closed, installs nothing.
LOG="$WORK/log4"
if run_install badsum sh "$INSTALL_SH" --version v9.8.8 --dir "$WORK/bin-badsum" >"$LOG" 2>&1; then
	fail "bad checksum must fail" "$LOG"
fi
grep -q "checksum mismatch" "$LOG" || fail "checksum mismatch reported" "$LOG"
[[ ! -e "$WORK/bin-badsum/pill-router" ]] || fail "nothing installed on bad checksum" "$LOG"
pass "checksum mismatch rejected"

# 5. Missing checksum entry: fails closed.
LOG="$WORK/log5"
if run_install nosum sh "$INSTALL_SH" --version v9.8.9 --dir "$WORK/bin-nosum" >"$LOG" 2>&1; then
	fail "missing checksum must fail" "$LOG"
fi
grep -q "no entry for" "$LOG" || fail "missing entry reported" "$LOG"
[[ ! -e "$WORK/bin-nosum/pill-router" ]] || fail "nothing installed without checksum" "$LOG"
pass "missing checksum entry rejected"

# 6. Invalid version, unknown release, unknown option, --help.
LOG="$WORK/log6"
if run_install bad sh "$INSTALL_SH" --version 'v1.2;rm -rf /' >"$LOG" 2>&1; then fail "invalid version must fail" "$LOG"; fi
grep -q "invalid version" "$LOG" || fail "invalid version reported" "$LOG"
if run_install bad sh "$INSTALL_SH" --version v1.2.3 --dir "$WORK/bin-missing" >"$LOG" 2>&1; then fail "missing release must fail" "$LOG"; fi
grep -q "download failed" "$LOG" || fail "download failure reported" "$LOG"
if run_install bad sh "$INSTALL_SH" --bogus >"$LOG" 2>&1; then fail "unknown option must fail" "$LOG"; fi
run_install bad sh "$INSTALL_SH" --help >"$LOG" 2>&1 || fail "--help exits 0" "$LOG"
grep -q "Usage: install.sh" "$LOG" || fail "--help prints usage" "$LOG"
pass "invalid version, missing release, unknown option, --help"

# 7. wget fallback (when wget is available): hide curl behind a PATH without it.
if command -v wget >/dev/null 2>&1; then
	SHIM="$WORK/nocurl"
	mkdir -p "$SHIM"
	for tool in sh awk sed grep tr tar gzip mktemp mkdir cp chmod mv rm uname head tail cat dirname \
		basename ls sort id sha256sum shasum openssl getconf ldd wget xattr sysctl perl env; do
		p="$(command -v "$tool" 2>/dev/null || true)"
		[[ -n "$p" && "$p" == /* ]] && ln -sf "$p" "$SHIM/$tool"
	done
	LOG="$WORK/log7"
	if ! env -i PATH="$SHIM" HOME="$WORK/home-wget" PILL_ROUTER_BASE_URL="$BASE" \
		"$SHIM/sh" "$INSTALL_SH" --dir "$WORK/bin-wget" >"$LOG" 2>&1; then
		fail "install with wget" "$LOG"
	fi
	[[ "$("$WORK/bin-wget/pill-router" version)" == "pill-router 9.8.7" ]] || fail "wget latest resolution" "$LOG"
	pass "wget fallback (latest via redirect)"
else
	printf 'skip wget fallback (wget not installed)\n'
fi

# --- Homebrew formula -------------------------------------------------------
SUMS="$WORK/srv/releases/download/v9.8.7/SHA256SUMS.txt"
FORMULA="$WORK/Formula/pill-router.rb"
LOG="$WORK/log-f1"
"$RENDER" --version v9.8.7 --checksums "$SUMS" --output "$FORMULA" >"$LOG" 2>&1 || fail "render formula" "$LOG"
grep -q '^class PillRouter < Formula$' "$FORMULA" || fail "formula class" "$FORMULA"
grep -q '^  version "9.8.7"$' "$FORMULA" || fail "formula version" "$FORMULA"
for t in "${TARGETS[@]}"; do
	asset="pill-router-v9.8.7-${t}.tar.gz"
	grep -q "url \"https://github.com/pill-tech/pill-router/releases/download/v9.8.7/${asset}\"" "$FORMULA" ||
		fail "formula url for $t" "$FORMULA"
	sum="$(awk -v f="$asset" '$2 == f {print $1}' "$SUMS")"
	grep -q "sha256 \"${sum}\"" "$FORMULA" || fail "formula sha256 for $t" "$FORMULA"
done
if grep -q '@[A-Z_]*@' "$FORMULA"; then fail "unreplaced placeholder" "$FORMULA"; fi
grep -q 'environment_variables PATH: std_service_path_env' "$FORMULA" || fail "service PATH" "$FORMULA"
grep -q 'unless config.sub!(/^data_dir = ' "$FORMULA" || fail "data_dir rewrite is checked (sub!)" "$FORMULA"
grep -q 'odie "pill-router.example.toml has no' "$FORMULA" || fail "data_dir rewrite fails loudly" "$FORMULA"
fork_formula="$("$RENDER" --version 9.8.7 --checksums "$SUMS" --repo acme/router-fork)" || fail "--repo and stdout output"
grep -q 'homepage "https://github.com/acme/router-fork"' <<<"$fork_formula" || fail "--repo and stdout output"
if command -v ruby >/dev/null 2>&1; then
	ruby -c "$FORMULA" >"$LOG" 2>&1 || fail "ruby -c formula" "$LOG"
	# The formula's data_dir rewrite must match the shipped example config.
	ruby -e 'c = File.read(ARGV[0]); exit(c.sub!(/^data_dir = .*$/, "data_dir = \"x\"") ? 0 : 1)' \
		"$ROOT/pill-router.example.toml" || fail "formula data_dir rewrite matches pill-router.example.toml"
	pass "formula renders with all four targets, passes ruby -c, data_dir rewrite matches the example"
elif [[ "${REQUIRE_RUBY:-0}" == 1 ]]; then
	fail "ruby is required (REQUIRE_RUBY=1)"
else
	pass "formula renders with all four targets (ruby missing: syntax check skipped)"
fi

# Formula failure cases.
grep -v 'x86_64-apple-darwin' "$SUMS" >"$WORK/sums-missing"
printf '%s\n' "$(head -n 1 "$SUMS")" >>"$WORK/sums-dup"
cat "$SUMS" >>"$WORK/sums-dup"
for bad in \
	"--version 9.8 --checksums $SUMS" \
	"--version v9.8.7 --checksums $WORK/sums-missing" \
	"--version v9.8.7 --checksums $WORK/sums-dup" \
	"--version v9.8.7 --checksums $WORK/does-not-exist" \
	"--version v9.8.7 --checksums $SUMS --repo not-a-repo" \
	"--version v9.8.7"; do
	# shellcheck disable=SC2086 # word splitting of the test arguments is intended
	if "$RENDER" $bad >/dev/null 2>&1; then fail "render must fail: $bad"; fi
done
# Uppercase hex is rejected (names keep their case so the entry is found).
awk '{ printf "%s  %s\n", toupper($1), $2 }' "$SUMS" >"$WORK/sums-upper"
if "$RENDER" --version v9.8.7 --checksums "$WORK/sums-upper" >/dev/null 2>&1; then fail "uppercase hex must fail"; fi
pass "formula rejects bad version, missing/duplicate/uppercase checksums, bad repo"

printf '\n%d packaging checks passed\n' "$PASS"
