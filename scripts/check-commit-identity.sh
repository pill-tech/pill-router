#!/usr/bin/env bash
# Fails when a commit above the cutoff is neither the project's nor a listed
# contributor's. The cutoff commit and its ancestors (history from before this
# rule existed) are not checked. A commit passes when
#   - its author and committer emails are both exactly ALLOWED_EMAIL, or
#   - its author email is in CONTRIBUTORS_FILE and its committer email is that
#     same address, ALLOWED_EMAIL or noreply@github.com (GitHub's web editor).
# To add a contributor, put the author email of their commits on its own line in
# scripts/contributor-emails.txt.
#
# A pull request opened by anyone but OWNER_LOGIN passes whatever its commits
# say: contributors keep their own name. Their address must be listed by the
# time the commits are pushed to main.
#
# The commits checked depend on GITHUB_EVENT_NAME:
#   pull_request  PR_HEAD_SHA, minus PR_BASE_SHA and the cutoff. GitHub's
#                 synthetic merge commit (the checked-out HEAD) is never read.
#                 PR_AUTHOR_LOGIN is the login that opened the pull request.
#   push          PUSH_AFTER_SHA minus the cutoff: every commit above the
#                 cutoff, not only the pushed ones. The push's before SHA is
#                 never subtracted, so a cancelled, skipped ([skip ci]) or
#                 failed earlier run cannot leave a bad commit unchecked.
#   anything else HEAD minus the cutoff (local runs).
#
# Needs the full history (actions/checkout with fetch-depth: 0); a shallow
# clone is a setup error even when it contains the cutoff.
# Exit codes: 0 all commits pass, 1 a commit does not, 2 setup error (including
# a missing or malformed contributor list and an empty PR_AUTHOR_LOGIN).

set -euo pipefail

ALLOWED_EMAIL="${ALLOWED_EMAIL:-12951142+Abdullah1738@users.noreply.github.com}"
CUTOFF_SHA="${CUTOFF_SHA:-2accab1f15880dee9dcc81c47c0ed44bff114986}"
OWNER_LOGIN="${OWNER_LOGIN:-Abdullah1738}"
CONTRIBUTORS_FILE="${CONTRIBUTORS_FILE:-$(dirname "$0")/contributor-emails.txt}"
GITHUB_EMAIL="noreply@github.com"
ZERO_SHA="0000000000000000000000000000000000000000"

# Never let replace refs rewrite the commits being checked.
export GIT_NO_REPLACE_OBJECTS=1

die() {
	printf 'error: %s\n' "$*" >&2
	exit 2
}

is_sha() {
	[[ "$1" =~ ^[0-9a-f]{40}$ || "$1" =~ ^[0-9a-f]{64}$ ]]
}

is_zero_sha() {
	[[ "$1" == "$ZERO_SHA" || "$1" =~ ^0{64}$ ]]
}

# resolve_commit NAME VALUE: prints the full commit SHA, or exits 2.
resolve_commit() {
	local name=$1 value=$2 resolved
	[[ -n "$value" ]] || die "$name is empty"
	is_sha "$value" || die "$name is not a full lowercase commit SHA: '$value'"
	resolved="$(git rev-parse --verify --quiet "${value}^{commit}")" ||
		die "$name ($value) is not a commit in this clone"
	printf '%s\n' "$resolved"
}

# read_contributors: fills the contributors array from CONTRIBUTORS_FILE, or
# exits 2. Entries are plain ASCII addresses; stray spaces, CRLF line ends and
# wildcards are errors, not entries that silently never match.
contributors=()
read_contributors() {
	local LC_ALL=C line number=0
	local email_re='^[A-Za-z0-9._%+-]+(\[bot\])?@[A-Za-z0-9-]+(\.[A-Za-z0-9-]+)+$'
	[[ -f "$CONTRIBUTORS_FILE" && -r "$CONTRIBUTORS_FILE" ]] ||
		die "contributor list $CONTRIBUTORS_FILE is missing or unreadable"
	while IFS= read -r line || [[ -n "$line" ]]; do
		number=$((number + 1))
		[[ -z "$line" || "$line" == '#'* ]] && continue
		[[ "$line" =~ $email_re ]] ||
			die "$CONTRIBUTORS_FILE line $number is not a plain email address: '$line'"
		[[ "$line" != "$ALLOWED_EMAIL" && "$line" != "$GITHUB_EMAIL" ]] ||
			die "$CONTRIBUTORS_FILE line $number: <$line> cannot be a contributor"
		contributors+=("$line")
	done <"$CONTRIBUTORS_FILE"
}

is_contributor() {
	local i
	for ((i = 0; i < ${#contributors[@]}; i++)); do
		[[ "$1" == "${contributors[i]}" ]] && return 0
	done
	return 1
}

# commit_allowed AUTHOR_EMAIL COMMITTER_EMAIL
commit_allowed() {
	if [[ "$1" == "$ALLOWED_EMAIL" ]]; then
		[[ "$2" == "$ALLOWED_EMAIL" ]]
		return
	fi
	is_contributor "$1" &&
		[[ "$2" == "$1" || "$2" == "$ALLOWED_EMAIL" || "$2" == "$GITHUB_EMAIL" ]]
}

[[ -n "$ALLOWED_EMAIL" ]] || die "ALLOWED_EMAIL is empty"
git rev-parse --git-dir >/dev/null 2>&1 || die "not inside a git repository"

is_sha "$CUTOFF_SHA" || die "CUTOFF_SHA is not a full lowercase commit SHA: '$CUTOFF_SHA'"
if ! git cat-file -e "${CUTOFF_SHA}^{commit}" 2>/dev/null; then
	die "cutoff commit $CUTOFF_SHA is not in this clone; check out the full history (actions/checkout with fetch-depth: 0)"
fi
# A shallow clone can hold the cutoff yet cut off commits above it, which
# git rev-list and git log would then silently skip.
if [[ "$(git rev-parse --is-shallow-repository)" != "false" ]]; then
	die "shallow clone detected; check out the full history (actions/checkout with fetch-depth: 0)"
fi

read_contributors

event="${GITHUB_EVENT_NAME:-}"
outside_pr=0
range=()
case "$event" in
pull_request)
	pr_author="${PR_AUTHOR_LOGIN:-}"
	[[ -n "$pr_author" ]] || die "PR_AUTHOR_LOGIN is empty"
	[[ "$pr_author" == "$OWNER_LOGIN" ]] || outside_pr=1
	base="$(resolve_commit PR_BASE_SHA "${PR_BASE_SHA:-}")"
	head="$(resolve_commit PR_HEAD_SHA "${PR_HEAD_SHA:-}")"
	range=("$head" "^$base" "^$CUTOFF_SHA")
	;;
push)
	after_raw="${PUSH_AFTER_SHA:-}"
	[[ -n "$after_raw" ]] || die "PUSH_AFTER_SHA is empty"
	is_zero_sha "$after_raw" && die "PUSH_AFTER_SHA is all zeros (branch deletion); nothing to check"
	after="$(resolve_commit PUSH_AFTER_SHA "$after_raw")"
	range=("$after" "^$CUTOFF_SHA")
	;;
*)
	head="$(git rev-parse --verify --quiet 'HEAD^{commit}')" || die "HEAD does not point to a commit"
	range=("$head" "^$CUTOFF_SHA")
	;;
esac

# Validates the range and gives the count the parsed output must match.
expected="$(git rev-list --count "${range[@]}")" ||
	die "git rev-list could not walk the range ${range[*]}"

if [[ "$outside_pr" -eq 1 ]]; then
	printf 'ok: pull request by %s: %d commit(s) keep their own author and committer\n' \
		"$pr_author" "$expected"
	printf 'note: before they are pushed to main, their author emails must be in scripts/contributor-emails.txt\n'
	exit 0
fi

log_file="$(mktemp)" || die "could not create a temporary file"
trap 'rm -f "$log_file"' EXIT

# Raw emails only (%ae/%ce, never the mailmapped %aE/%cE, and mailmap off):
# a .mailmap in the checked tree must not be able to rewrite them. Fields are
# NUL-terminated; git adds a newline between commits. --no-show-signature
# keeps a local log.showSignature from mixing gpg output into the fields.
git log --no-use-mailmap --no-show-signature --format='%H%x00%ae%x00%ce%x00' \
	"${range[@]}" >"$log_file" || die "git log failed for the range ${range[*]}"

checked=0
bad=0
while IFS= read -r -d '' sha && IFS= read -r -d '' author_email &&
	IFS= read -r -d '' committer_email; do
	sha="${sha#$'\n'}"
	is_sha "$sha" || die "could not parse git log output near '$sha'"
	checked=$((checked + 1))
	if ! commit_allowed "$author_email" "$committer_email"; then
		bad=$((bad + 1))
		printf 'commit %s: author <%s>, committer <%s>\n' \
			"$sha" "$author_email" "$committer_email" >&2
	fi
done <"$log_file"

if [[ "$checked" -ne "$expected" ]]; then
	die "parsed $checked commit(s) from git log but git rev-list counted $expected"
fi

if [[ "$bad" -gt 0 ]]; then
	printf "error: %d of %d commit(s) are neither the project's nor a listed contributor's\n" \
		"$bad" "$checked" >&2
	cat >&2 <<-EOF
		Our own commits need <$ALLOWED_EMAIL> as both author and committer.
		To add a contributor, put the author email of their commits on its own line in
		scripts/contributor-emails.txt. The committer must then be that same address,
		<$ALLOWED_EMAIL> or <$GITHUB_EMAIL>.
	EOF
	exit 1
fi

printf 'ok: verified %d commit(s) match %s or a listed contributor\n' "$checked" "$ALLOWED_EMAIL"
