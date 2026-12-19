#!/usr/bin/env bash
# Under pipefail, piping a command into grep -q (or head) fails at random: the reader
# exits early, the command dies of SIGPIPE (141) and the pipeline fails. Capture the
# output first.
#   scripts/check-pipefail-readers.sh [FILE...]   scan FILEs, relative to the current
#       directory (default: every scripts/*.sh that sets pipefail, plus every workflow:
#       release.yml runs its steps with bash -eo pipefail; the others are scanned too,
#       so a later pipefail default cannot slip one in)
#   scripts/check-pipefail-readers.sh --self-test   check the pattern against
#       scripts/testdata/pipefail-readers/{bad,good}.txt
# Exit 0: clean. 1: a hit (or a failed self-test). 2: an error.

set -euo pipefail
caller="$PWD"
cd "$(dirname "$0")/.."

# A single `|` or `|&` (not the second bar of `||`), optional `command` / VAR=x
# prefixes and an optional `/path/`, then `head` followed by a non-word character or
# the end of the line, or a grep, egrep or fgrep (`\grep` too) that may stop early:
# -q/-l/-L/-m in any short-option cluster or position, or --quiet/--silent/
# --max-count/--files-with-matches/--files-without-match. Options are read up to the
# next `|`, `;`, `&`, unmatched `)` or backquote, crossing one level of `(...)`, so
# `grep "$(printf x)" -q` is caught and the `-eq` of `[ "$(... grep -c x)" -eq 0 ]` is
# not taken for grep's. This is a line check: it cannot see `sed 1q`, `awk ...exit`,
# a reader inside `{ ...; }`, a pipeline split over several lines, an option after a
# backquoted argument (grep "`x`" -q) or after a nested $(...$(...)...).
PATTERN='(^|[^|])\|&?[[:space:]]*(command[[:space:]]+|[A-Za-z_][A-Za-z0-9_]*=[^[:space:]]*[[:space:]]+)*([^[:space:]|;&()]*/)?(head([^[:alnum:]_.-]|$)|\\?[ef]?grep[[:space:]](([^|;&)`]|\([^|;&()]*\))*[[:space:]])?-(-quiet|-silent|-max-count|-files-with(out)?-match(es)?|[[:alnum:]]*[qlmL]))'

# matches LINE: 0 match, 1 none; anything else is an error.
matches() {
	local rc=0
	grep -qE -- "$PATTERN" <<<"$1" || rc=$?
	if ((rc > 1)); then
		echo "error: grep exited $rc" >&2
		exit 2
	fi
	return "$rc"
}

if [[ "${1:-}" == --self-test ]]; then
	dir=scripts/testdata/pipefail-readers
	bad=0 good=0 wrong=0
	while IFS= read -r line; do
		[[ -z "$line" || "$line" == '#'* ]] && continue
		bad=$((bad + 1))
		matches "$line" || {
			echo "missed (should be flagged): $line"
			wrong=$((wrong + 1))
		}
	done <"$dir/bad.txt"
	while IFS= read -r line; do
		[[ -z "$line" || "$line" == '#'* ]] && continue
		good=$((good + 1))
		if matches "$line"; then
			echo "flagged (full reader, should pass): $line"
			wrong=$((wrong + 1))
		fi
	done <"$dir/good.txt"
	if ((bad == 0 || good == 0)); then
		echo "error: empty sample set (bad=$bad good=$good)" >&2
		exit 2
	fi
	echo "pipefail-readers self-test: $bad bad flagged, $good full readers passed, $wrong wrong"
	((wrong == 0)) || exit 1
	exit 0
fi

if (($# > 0)); then
	# FILE args are relative to the caller's directory, not the repo root.
	files=()
	for f in "$@"; do
		[[ "$f" == /* ]] || f="$caller/$f"
		files+=("$f")
	done
else
	rc=0
	list="$(grep -l -- pipefail scripts/*.sh)" || rc=$?
	if ((rc != 0)); then
		echo "error: listing scripts that set pipefail: grep exited $rc" >&2
		exit 2
	fi
	mapfile -t files <<<"$list"
	files+=(.github/workflows/*.yml)
fi

rc=0
grep -nHE -- "$PATTERN" "${files[@]}" || rc=$?
case "$rc" in
0)
	echo "::error::pipe into an early-exit reader (grep -q/-l/-L/-m, head) under pipefail (SIGPIPE flake); capture the output first"
	exit 1
	;;
1) echo "pipefail readers: ${#files[@]} files clean" ;;
*)
	echo "error: grep exited $rc scanning ${files[*]}" >&2
	exit 2
	;;
esac
