#!/usr/bin/env bash
# Under pipefail, piping a command into grep -q (or head) fails at random: the reader
# exits early, the command dies of SIGPIPE (141) and the pipeline fails. Capture the
# output first.
#   scripts/check-pipefail-readers.sh [FILE...]   scan FILEs (default: every
#       scripts/*.sh that sets pipefail, plus the workflows, which run bash -eo pipefail)
#   scripts/check-pipefail-readers.sh --self-test   check the pattern against
#       scripts/testdata/pipefail-readers/{bad,good}.txt
# Exit 0: clean. 1: a hit (or a failed self-test). 2: an error.

set -euo pipefail
cd "$(dirname "$0")/.."

# A single `|` or `|&` (not the second bar of `||`), optional `command` / VAR=x
# prefixes, then `head` or a grep that may stop early: -q/-l/-m in any short-option
# cluster or position, or --quiet/--silent/--max-count/--files-with-matches.
PATTERN='(^|[^|])\|&?[[:space:]]*(command[[:space:]]+|[A-Za-z_][A-Za-z0-9_]*=[^[:space:]]*[[:space:]]+)*(head([[:space:]]|$)|grep[[:space:]]([^|;&]*[[:space:]])?-(-quiet|-silent|-max-count|-files-with-matches|[[:alnum:]]*[qlm]))'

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
	files=("$@")
else
	rc=0
	list="$(grep -l -- pipefail scripts/*.sh)" || rc=$?
	if ((rc != 0)); then
		echo "error: listing scripts that set pipefail: grep exited $rc" >&2
		exit 2
	fi
	mapfile -t files <<<"$list"
	files+=(.github/workflows/ci.yml .github/workflows/release.yml)
fi

rc=0
grep -nE -- "$PATTERN" "${files[@]}" || rc=$?
case "$rc" in
0)
	echo "::error::pipe into an early-exit reader (grep -q/-l/-m, head) under pipefail (SIGPIPE flake); capture the output first"
	exit 1
	;;
1) echo "pipefail readers: ${#files[@]} files clean" ;;
*)
	echo "error: grep exited $rc scanning ${files[*]}" >&2
	exit 2
	;;
esac
