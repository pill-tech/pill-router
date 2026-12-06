#!/bin/sh
# pill-router installer: downloads a release archive from GitHub, verifies its
# SHA-256 against the release's SHA256SUMS.txt and installs the binary.
#
#   curl -fsSL https://raw.githubusercontent.com/pill-tech/pill-router/main/install.sh | sh
#   curl -fsSL .../install.sh | sh -s -- --version v0.1.1 --dir /usr/local/bin
#
# It never edits shell startup files and never overwrites pill-router.toml.
# Everything runs from main(), called on the last line, so a truncated
# download (`curl | sh` cut off mid-stream) cannot run part of the script.


set -eu

REPO="${PILL_ROUTER_REPO:-pill-tech/pill-router}"
VERSION="${PILL_ROUTER_VERSION:-}"
INSTALL_DIR="${PILL_ROUTER_INSTALL_DIR:-}"
BASE_URL="${PILL_ROUTER_BASE_URL:-}"

TMP_DIR=""
TMP_BIN=""

usage() {
	cat <<'EOF'
Install pill-router from GitHub Releases.

Usage: install.sh [--version vX.Y.Z] [--dir PATH]

Options:
  --version vX.Y.Z  Release to install (default: the latest release)
  --dir PATH        Install directory (default: $HOME/.local/bin)
  -h, --help        Show this help

Environment:
  PILL_ROUTER_VERSION      Same as --version
  PILL_ROUTER_INSTALL_DIR  Same as --dir
  PILL_ROUTER_REPO         GitHub repository (default: pill-tech/pill-router)
  PILL_ROUTER_BASE_URL     Release download base URL
                           (default: https://github.com/<repo>/releases/download)
EOF
}

say() {
	printf 'pill-router: %s\n' "$*" >&2
}

warn() {
	printf 'pill-router: warning: %s\n' "$*" >&2
}

die() {
	printf 'pill-router: error: %s\n' "$*" >&2
	exit 1
}

cleanup() {
	if [ -n "$TMP_BIN" ] && [ -e "$TMP_BIN" ]; then
		rm -f "$TMP_BIN"
	fi
	if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
		rm -rf "$TMP_DIR"
	fi
}

need_arg() {
	if [ "$2" -lt 2 ]; then
		die "$1 needs a value"
	fi
}

parse_args() {
	while [ "$#" -gt 0 ]; do
		case "$1" in
		--version)
			need_arg "$1" "$#"
			VERSION="$2"
			shift 2
			;;
		--version=*)
			VERSION="${1#*=}"
			shift
			;;
		--dir)
			need_arg "$1" "$#"
			INSTALL_DIR="$2"
			shift 2
			;;
		--dir=*)
			INSTALL_DIR="${1#*=}"
			shift
			;;
		-h | --help)
			usage
			exit 0
			;;
		*)
			usage >&2
			die "unknown option: $1"
			;;
		esac
	done
}

has() {
	command -v "$1" >/dev/null 2>&1
}

valid_tag() {
	case "$1" in
	*"
"*) return 1 ;;
	esac
	printf '%s\n' "$1" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$'
}

# --- downloader ------------------------------------------------------------

DOWNLOADER=""
CURL_PROTO="=https"
WGET_FLAGS=""

setup_downloader() {
	if has curl; then
		DOWNLOADER=curl
	elif has wget; then
		DOWNLOADER=wget
	else
		die "curl or wget is required"
	fi
	# Only https by default; a custom PILL_ROUTER_BASE_URL may use http (tests, mirrors).
	if [ -n "$BASE_URL" ]; then
		CURL_PROTO="=http,https"
		case "$BASE_URL" in
		http://*) warn "PILL_ROUTER_BASE_URL uses plain http; downloads are only protected by the checksum file from the same server" ;;
		esac
	else
		CURL_PROTO="=https"
		if [ "$DOWNLOADER" = wget ]; then
			# GNU wget / wget2 can enforce https and TLS 1.2; BusyBox wget has
			# neither flag, so probe before passing them.
			wget_help="$(wget --help 2>&1 || true)"
			case "$wget_help" in
			*--https-only*) WGET_FLAGS="$WGET_FLAGS --https-only" ;;
			esac
			case "$wget_help" in
			*--secure-protocol*) WGET_FLAGS="$WGET_FLAGS --secure-protocol=TLSv1_2" ;;
			esac
		fi
	fi
}

download() {
	if [ "$DOWNLOADER" = curl ]; then
		curl --proto "$CURL_PROTO" --tlsv1.2 -fsSL --retry 3 -o "$2" "$1"
	else
		# shellcheck disable=SC2086 # WGET_FLAGS is a list of flags without spaces
		wget -q $WGET_FLAGS -O "$2" "$1"
	fi
}

# Print the final URL after redirects (no API call, so no rate limit).
effective_url() {
	if [ "$DOWNLOADER" = curl ]; then
		curl --proto "$CURL_PROTO" --tlsv1.2 -fsSL --retry 3 -o /dev/null -w '%{url_effective}' "$1"
	else
		# GNU wget prints "Location: <url> [following]"; keep only the URL.
		# shellcheck disable=SC2086 # WGET_FLAGS is a list of flags without spaces
		wget -S $WGET_FLAGS -O /dev/null "$1" 2>&1 | tr -d '\r' | sed -n 's/^ *[Ll]ocation: *\([^ ]*\).*/\1/p' | tail -n 1
	fi
}

# Physical path of an existing directory (symlinks resolved), or nothing.
real_dir() {
	(cd "$1" 2>/dev/null && pwd -P) || true
}

# Whether directory $1 (a physical path) is on PATH, comparing physical paths.
on_path() {
	want="$1"
	old_ifs="$IFS"
	IFS=:
	# shellcheck disable=SC2086 # split PATH on ':'
	set -- ${PATH:-}
	IFS="$old_ifs"
	for entry in "$@"; do
		[ -n "$entry" ] || continue
		if [ "$entry" = "$want" ] || [ "$(real_dir "$entry")" = "$want" ]; then
			return 0
		fi
	done
	return 1
}

# --- platform ----------------------------------------------------------------

detect_target() {
	os="$(uname -s)"
	arch="$(uname -m)"
	case "$os" in
	Darwin)
		# An x86_64 shell under Rosetta on Apple Silicon: install the native build.
		if [ "$arch" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ]; then
			arch=arm64
		fi
		case "$arch" in
		arm64 | aarch64) echo aarch64-apple-darwin ;;
		x86_64 | amd64) echo x86_64-apple-darwin ;;
		*) die "unsupported macOS architecture: $arch" ;;
		esac
		;;
	Linux)
		case "$arch" in
		x86_64 | amd64) echo x86_64-unknown-linux-gnu ;;
		aarch64 | arm64) echo aarch64-unknown-linux-gnu ;;
		*) die "unsupported Linux architecture: $arch (use Docker or build with cargo)" ;;
		esac
		;;
	*)
		die "unsupported OS: $os (use Docker or build with cargo)"
		;;
	esac
}

# The Linux builds need glibc 2.35+ (Ubuntu 22.04, Debian 12 or newer).
check_libc() {
	hint="use the Docker image (docs/docker.md) or build from source with cargo"
	if ldd --version 2>&1 | grep -qi musl; then
		die "musl libc detected; the prebuilt Linux binaries need glibc 2.35+; $hint"
	fi
	glibc="$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')" || glibc=""
	if [ -z "$glibc" ]; then
		glibc="$(ldd --version 2>/dev/null | head -n 1 | awk '{print $NF}')" || glibc=""
	fi
	case "$glibc" in
	[0-9]*.[0-9]*) ;;
	*)
		warn "could not determine the glibc version; the binary needs glibc 2.35+"
		return 0
		;;
	esac
	major="${glibc%%.*}"
	minor="${glibc#*.}"
	minor="${minor%%.*}"
	case "$major$minor" in
	*[!0-9]*)
		warn "could not parse glibc version '$glibc'; the binary needs glibc 2.35+"
		return 0
		;;
	esac
	if [ "$major" -lt 2 ] || { [ "$major" -eq 2 ] && [ "$minor" -lt 35 ]; }; then
		die "glibc $glibc found; the prebuilt Linux binaries need glibc 2.35+; $hint"
	fi
}

sha256_of() {
	if has sha256sum; then
		sha256sum "$1" | awk '{print $1}'
	elif has shasum; then
		shasum -a 256 "$1" | awk '{print $1}'
	elif has openssl; then
		openssl dgst -sha256 "$1" | awk '{print $NF}'
	else
		die "sha256sum, shasum or openssl is required to verify the download"
	fi
}

main() {
	trap cleanup EXIT
	trap 'cleanup; exit 130' INT
	trap 'cleanup; exit 143' TERM

	parse_args "$@"

	case "$REPO" in
	*[!A-Za-z0-9_./-]* | /* | */ | */*/* | "") die "invalid PILL_ROUTER_REPO: $REPO" ;;
	*/*) ;;
	*) die "invalid PILL_ROUTER_REPO: $REPO" ;;
	esac

	setup_downloader

	# --- resolve -----------------------------------------------------------------

	TARGET="$(detect_target)"
	if [ "${TARGET#*linux}" != "$TARGET" ]; then
		check_libc
	fi

	if [ -n "$BASE_URL" ]; then
		BASE_URL="${BASE_URL%/}"
	else
		BASE_URL="https://github.com/${REPO}/releases/download"
	fi

	if [ -z "$VERSION" ]; then
		case "$BASE_URL" in
		*/download) LATEST_URL="${BASE_URL%/download}/latest" ;;
		*) die "set --version when PILL_ROUTER_BASE_URL does not end in /download" ;;
		esac
		final="$(effective_url "$LATEST_URL")" || die "could not resolve the latest release from $LATEST_URL"
		VERSION="${final%/}"
		VERSION="${VERSION##*/}"
		if ! valid_tag "$VERSION"; then
			die "could not resolve the latest release (got '$final'); pass --version vX.Y.Z"
		fi
	else
		case "$VERSION" in
		[0-9]*) VERSION="v$VERSION" ;;
		esac
		valid_tag "$VERSION" || die "invalid version '$VERSION' (expected vMAJOR.MINOR.PATCH[-PRERELEASE])"
	fi

	if [ -z "$INSTALL_DIR" ]; then
		[ -n "${HOME:-}" ] || die "HOME is not set; pass --dir"
		INSTALL_DIR="$HOME/.local/bin"
	fi

	ASSET="pill-router-${VERSION}-${TARGET}.tar.gz"
	say "installing pill-router ${VERSION} (${TARGET}) into ${INSTALL_DIR}"

	TMP_DIR="$(mktemp -d 2>/dev/null || mktemp -d -t pill-router)"
	[ -d "$TMP_DIR" ] || die "could not create a temporary directory"

	# --- download and verify -----------------------------------------------------

	download "${BASE_URL}/${VERSION}/${ASSET}" "$TMP_DIR/$ASSET" ||
		die "download failed: ${BASE_URL}/${VERSION}/${ASSET}"
	download "${BASE_URL}/${VERSION}/SHA256SUMS.txt" "$TMP_DIR/SHA256SUMS.txt" ||
		die "download failed: ${BASE_URL}/${VERSION}/SHA256SUMS.txt"

	expected="$(awk -v f="$ASSET" '$2 == f || $2 == ("*" f) {print $1}' "$TMP_DIR/SHA256SUMS.txt" | tr 'A-F' 'a-f')"
	case "$expected" in
	"") die "SHA256SUMS.txt has no entry for $ASSET" ;;
	*"
	"*) die "SHA256SUMS.txt has more than one entry for $ASSET" ;;
	esac
	if ! printf '%s\n' "$expected" | grep -Eq '^[0-9a-f]{64}$'; then
		die "SHA256SUMS.txt entry for $ASSET is not a SHA-256"
	fi
	actual="$(sha256_of "$TMP_DIR/$ASSET" | tr 'A-F' 'a-f')"
	if [ "$actual" != "$expected" ]; then
		die "checksum mismatch for $ASSET (expected $expected, got $actual)"
	fi
	say "checksum verified"

	# --- extract -----------------------------------------------------------------

	if tar -tzf "$TMP_DIR/$ASSET" | grep -Eq '(^/|(^|/)\.\.(/|$))'; then
		die "archive contains unsafe paths"
	fi
	mkdir "$TMP_DIR/x"
	tar -xzf "$TMP_DIR/$ASSET" -C "$TMP_DIR/x"
	SRC_DIR="$TMP_DIR/x/pill-router-${VERSION}-${TARGET}"
	SRC_BIN="$SRC_DIR/pill-router"
	if [ ! -f "$SRC_BIN" ] || [ -L "$SRC_BIN" ]; then
		die "archive has no pill-router binary"
	fi

	# --- install -----------------------------------------------------------------

	mkdir -p "$INSTALL_DIR"
	INSTALL_DIR="$(real_dir "$INSTALL_DIR")"
	[ -n "$INSTALL_DIR" ] || die "could not resolve the install directory"
	DEST="$INSTALL_DIR/pill-router"
	TMP_BIN="$INSTALL_DIR/.pill-router.tmp.$$"
	cp "$SRC_BIN" "$TMP_BIN"
	chmod 0755 "$TMP_BIN"
	if [ "$(uname -s)" = Darwin ]; then
		xattr -d com.apple.quarantine "$TMP_BIN" 2>/dev/null || true
	fi
	# Run the new binary before it replaces anything: a broken download never
	# clobbers a working install.
	if ! smoke="$("$TMP_BIN" version 2>&1)"; then
		rm -f "$TMP_BIN"
		TMP_BIN=""
		die "the downloaded binary failed to run (existing install left untouched): $smoke"
	fi
	mv -f "$TMP_BIN" "$DEST"
	TMP_BIN=""

	CONFIG_DIR=""
	if [ -f "$SRC_DIR/pill-router.example.toml" ]; then
		if [ -n "${XDG_CONFIG_HOME:-}" ]; then
			CONFIG_DIR="$XDG_CONFIG_HOME/pill-router"
		elif [ -n "${HOME:-}" ]; then
			CONFIG_DIR="$HOME/.config/pill-router"
		fi
		if [ -n "$CONFIG_DIR" ]; then
			mkdir -p "$CONFIG_DIR"
			# Only the example is (re)written; pill-router.toml is never touched.
			cp "$SRC_DIR/pill-router.example.toml" "$CONFIG_DIR/pill-router.example.toml"
		fi
	fi

	say "installed: $smoke"

	# --- next steps --------------------------------------------------------------

	printf '\n'
	CMD="pill-router"
	if ! on_path "$INSTALL_DIR"; then
		CMD="$DEST"
		# shellcheck disable=SC2016 # print a literal $PATH for the user to paste
		printf '%s is not on your PATH. Add it for this shell with:\n\n  export PATH="%s:$PATH"\n\n' "$INSTALL_DIR" "$INSTALL_DIR"
	else
		found="$(command -v pill-router 2>/dev/null || true)"
		case "$found" in
		/*)
			found_real="$(real_dir "$(dirname "$found")")/$(basename "$found")"
			if [ "$found_real" != "$DEST" ]; then
				CMD="$DEST"
				printf 'Note: another pill-router comes first on your PATH: %s\n(for example a Homebrew install). Run %s, or put %s earlier on PATH.\n\n' "$found" "$DEST" "$INSTALL_DIR"
			fi
			;;
		esac
	fi
	if [ -n "$CONFIG_DIR" ]; then
		CONFIG="$CONFIG_DIR/pill-router.toml"
		printf 'Next steps. Relative paths in the config (data_dir = "data") resolve from the\n'
		printf 'current directory, so run these from the config directory (the background\n'
		printf 'service does the same), or set an absolute data_dir in pill-router.toml:\n'
		printf '  cd "%s"\n' "$CONFIG_DIR"
		if [ ! -f "$CONFIG" ]; then
			printf '  cp pill-router.example.toml pill-router.toml   # then edit it\n'
		fi
		printf '  %s --config "%s" doctor\n' "$CMD" "$CONFIG"
		printf '  %s --config "%s" serve     # http://127.0.0.1:8317\n' "$CMD" "$CONFIG"
		printf '  %s --config "%s" service install   # run in the background\n' "$CMD" "$CONFIG"
	else
		printf 'Next steps: %s doctor, then %s serve\n' "$CMD" "$CMD"
	fi
}

main "$@"
