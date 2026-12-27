#!/usr/bin/env bash
# Tests for scripts/check-commit-identity.sh. Builds throwaway git repos in a
# temp dir, so it works in a shallow checkout or an exported source tree.
# Uses placeholder emails only.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CHECK="$ROOT/scripts/check-commit-identity.sh"

WORK="$(mktemp -d)"
cleanup() {
	rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Keep the developer's or runner's git config (signing, hooks, mailmap,
# default branch) out of the test repos.
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_CONFIG_NOSYSTEM=1
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL \
	GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL

ALLOWED="allowed@example.com"
OTHER="other@example.com"
COMMITTER="committer@example.com"
GITHUB_BOT="noreply@github.com"
OWNER="owner-login"
CONTRIBUTOR="1234+contributor@users.noreply.example.com"
CONTRIBUTOR2="second@example.com"
ZERO="0000000000000000000000000000000000000000"
MISSING_SHA="1234567890abcdef1234567890abcdef12345678"

# The list most cases run with. OTHER and COMMITTER are never in it.
LIST="$WORK/contributors.txt"
printf '# a comment\n\n%s\n%s\n' "$CONTRIBUTOR" "$CONTRIBUTOR2" >"$LIST"
NOBODY="$WORK/nobody.txt"
printf '# nobody yet\n' >"$NOBODY"

OUT="$WORK/out"
ERR="$WORK/err"

PASS=0
FAILED=0
LABEL=""
pass() {
	PASS=$((PASS + 1))
	printf 'ok   %s\n' "$1"
}
fail() {
	FAILED=$((FAILED + 1))
	printf 'FAIL %s\n' "$1" >&2
	for f in "$OUT" "$ERR"; do
		[[ -s "$f" ]] && sed "s/^/     | $(basename "$f"): /" "$f" >&2
	done
	return 0
}

# commit REPO AUTHOR_EMAIL COMMITTER_EMAIL MESSAGE: prints the new SHA.
commit() {
	GIT_AUTHOR_NAME="Test Author" GIT_AUTHOR_EMAIL="$2" \
		GIT_COMMITTER_NAME="Test Committer" GIT_COMMITTER_EMAIL="$3" \
		git -C "$1" commit -q --allow-empty -m "$4"
	git -C "$1" rev-parse HEAD
}

# check LABEL WANT_STATUS REPO [VAR=value...]: runs the guard in REPO with a
# clean GitHub environment plus the given variables and compares the status.
# Unless a variable says otherwise, pull requests are the owner's.
check() {
	local want=$2 repo=$3 status=0
	LABEL=$1
	shift 3
	(
		cd "$repo"
		env -u GITHUB_EVENT_NAME -u PR_BASE_SHA -u PR_HEAD_SHA \
			-u PUSH_BEFORE_SHA -u PUSH_AFTER_SHA \
			ALLOWED_EMAIL="$ALLOWED" CUTOFF_SHA="$CUTOFF" OWNER_LOGIN="$OWNER" \
			CONTRIBUTORS_FILE="$LIST" PR_AUTHOR_LOGIN="$OWNER" "$@" "$CHECK"
	) >"$OUT" 2>"$ERR" || status=$?
	if [[ "$status" -eq "$want" ]]; then
		pass "$LABEL (exit $status)"
	else
		fail "$LABEL: want exit $want, got $status"
	fi
}
out_has() {
	grep -qF -- "$1" "$OUT" || fail "$LABEL: stdout lacks '$1'"
}
err_has() {
	grep -qF -- "$1" "$ERR" || fail "$LABEL: stderr lacks '$1'"
}
err_lacks() {
	if grep -qF -- "$1" "$ERR"; then fail "$LABEL: stderr has '$1'"; fi
}

# History shared by most cases:
#   legacy (bad) <- cutoff (bad) <- c1 <- c2 <- c3   on main
REPO="$WORK/repo"
git init -q -b main "$REPO"
LEGACY="$(commit "$REPO" "$OTHER" "$OTHER" "legacy")"
CUTOFF="$(commit "$REPO" "$OTHER" "$COMMITTER" "cutoff")"
C1="$(commit "$REPO" "$ALLOWED" "$ALLOWED" "c1")"
commit "$REPO" "$ALLOWED" "$ALLOWED" "c2" >/dev/null
C3="$(commit "$REPO" "$ALLOWED" "$ALLOWED" "c3")"

on_branch() {
	git -C "$REPO" checkout -q -B "$1" "$2"
}

echo "== 1. clean push"
# Pushes check everything above the cutoff, not only before..after.
check "push with clean commits" 0 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$C1" PUSH_AFTER_SHA="$C3"
out_has "ok: verified 3 commit(s) match $ALLOWED"

echo "== 2. wrong author"
on_branch bad-author "$C3"
BAD_AUTHOR="$(commit "$REPO" "$OTHER" "$ALLOWED" "bad author")"
check "push with a wrong author email" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$C3" PUSH_AFTER_SHA="$BAD_AUTHOR"
err_has "commit $BAD_AUTHOR: author <$OTHER>, committer <$ALLOWED>"
err_has "1 of 4 commit(s)"

echo "== 3. wrong committer"
on_branch bad-committer "$C3"
BAD_COMMITTER="$(commit "$REPO" "$ALLOWED" "$COMMITTER" "bad committer")"
check "push with a clean author but wrong committer email" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$C3" PUSH_AFTER_SHA="$BAD_COMMITTER"
err_has "commit $BAD_COMMITTER: author <$ALLOWED>, committer <$COMMITTER>"

echo "== 4. several bad commits in one push"
on_branch multi "$C3"
M_BAD1="$(commit "$REPO" "$OTHER" "$ALLOWED" "m bad 1")"
M_GOOD="$(commit "$REPO" "$ALLOWED" "$ALLOWED" "m good")"
M_BAD2="$(commit "$REPO" "$ALLOWED" "$COMMITTER" "m bad 2")"
M_BAD3="$(commit "$REPO" "$OTHER" "$OTHER" "m bad 3")"
check "push with three bad commits reports all of them" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$C3" PUSH_AFTER_SHA="$M_BAD3"
err_has "commit $M_BAD1:"
err_has "commit $M_BAD2:"
err_has "commit $M_BAD3:"
err_lacks "commit $M_GOOD:"
err_has "3 of 7 commit(s)"

echo "== 5. cutoff and its ancestors are excluded"
check "bad cutoff and legacy commits are not checked" 0 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_AFTER_SHA="$C3"
out_has "ok: verified 3 commit(s)"
check "a bad commit above the cutoff is still caught" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_AFTER_SHA="$BAD_AUTHOR"
err_has "commit $BAD_AUTHOR:"
err_lacks "commit $CUTOFF:"
err_lacks "commit $LEGACY:"
check "moving the cutoff down puts the old cutoff commit in range" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_AFTER_SHA="$C3" CUTOFF_SHA="$LEGACY"
err_has "commit $CUTOFF: author <$OTHER>, committer <$COMMITTER>"
err_lacks "commit $LEGACY:"

echo "== 6. push when before is zero or gone"
check "new branch (before all zeros), clean" 0 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$ZERO" PUSH_AFTER_SHA="$C3"
out_has "ok: verified 3 commit(s)"
check "new branch (before all zeros), bad commit above cutoff" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$ZERO" PUSH_AFTER_SHA="$BAD_COMMITTER"
err_has "commit $BAD_COMMITTER:"
# A force push: the old tip was rewritten and is no longer in the clone.
on_branch rewritten "$C3"
GONE="$(commit "$REPO" "$ALLOWED" "$ALLOWED" "to be force-pushed away")"
git -C "$REPO" checkout -q main
git -C "$REPO" branch -q -D rewritten
git -C "$REPO" reflog expire --expire=now --all
git -C "$REPO" gc -q --prune=now
if git -C "$REPO" cat-file -e "${GONE}^{commit}" 2>/dev/null; then
	fail "test setup: force-pushed commit $GONE is still in the repo"
fi
check "force push (before gone), clean" 0 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$GONE" PUSH_AFTER_SHA="$C3"
out_has "ok: verified 3 commit(s)"
check "force push (before gone), bad commit above cutoff" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$GONE" PUSH_AFTER_SHA="$BAD_AUTHOR"
err_has "commit $BAD_AUTHOR:"
check "force push (before never existed), bad commit above cutoff" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$MISSING_SHA" PUSH_AFTER_SHA="$BAD_AUTHOR"
err_has "commit $BAD_AUTHOR:"

echo "== 7. pull_request ignores the synthetic merge commit"
# main moves on to BASE; the PR forks from C3. GitHub checks out a merge of
# HEAD into BASE committed by its own bot address.
on_branch main "$C3"
BASE="$(commit "$REPO" "$ALLOWED" "$ALLOWED" "base moved on")"
on_branch pr "$C3"
commit "$REPO" "$ALLOWED" "$ALLOWED" "pr 1" >/dev/null
P2="$(commit "$REPO" "$ALLOWED" "$ALLOWED" "pr 2")"
synthetic_merge() {
	git -C "$REPO" checkout -q --detach "$BASE"
	GIT_AUTHOR_NAME=GitHub GIT_AUTHOR_EMAIL="$GITHUB_BOT" \
		GIT_COMMITTER_NAME=GitHub GIT_COMMITTER_EMAIL="$GITHUB_BOT" \
		git -C "$REPO" merge -q --no-ff --no-edit "$1"
	git -C "$REPO" rev-parse HEAD
}
MERGE="$(synthetic_merge "$P2")"
check "pull_request with clean PR commits" 0 "$REPO" \
	GITHUB_EVENT_NAME=pull_request PR_BASE_SHA="$BASE" PR_HEAD_SHA="$P2"
out_has "ok: verified 2 commit(s)"
check "control: a local run on the merge commit does see the bot email" 1 "$REPO"
err_has "commit $MERGE: author <$GITHUB_BOT>, committer <$GITHUB_BOT>"

on_branch pr "$P2"
P_BAD_AUTHOR="$(commit "$REPO" "$OTHER" "$ALLOWED" "pr bad author")"
MERGE="$(synthetic_merge "$P_BAD_AUTHOR")"
check "pull_request with a bad author in the PR" 1 "$REPO" \
	GITHUB_EVENT_NAME=pull_request PR_BASE_SHA="$BASE" PR_HEAD_SHA="$P_BAD_AUTHOR"
err_has "commit $P_BAD_AUTHOR: author <$OTHER>"
err_lacks "commit $MERGE:"
err_has "1 of 3 commit(s)"

on_branch pr "$P2"
P_BAD_COMMITTER="$(commit "$REPO" "$ALLOWED" "$COMMITTER" "pr bad committer")"
MERGE="$(synthetic_merge "$P_BAD_COMMITTER")"
check "pull_request with a bad committer in the PR" 1 "$REPO" \
	GITHUB_EVENT_NAME=pull_request PR_BASE_SHA="$BASE" PR_HEAD_SHA="$P_BAD_COMMITTER"
err_has "commit $P_BAD_COMMITTER: author <$ALLOWED>, committer <$COMMITTER>"
err_lacks "commit $MERGE:"
git -C "$REPO" checkout -q main

echo "== 8. cutoff missing from the clone"
check "cutoff SHA that is not in the repo" 2 "$REPO" CUTOFF_SHA="$MISSING_SHA"
err_has "fetch-depth: 0"
SHALLOW="$WORK/shallow"
git clone -q --depth 1 --branch main "file://$REPO" "$SHALLOW"
check "shallow clone without the cutoff" 2 "$SHALLOW" \
	GITHUB_EVENT_NAME=push PUSH_AFTER_SHA="$BASE"
err_has "cutoff commit $CUTOFF is not in this clone"
err_has "fetch-depth: 0"
# main is legacy <- cutoff <- c1 <- c2 <- c3 <- base: depth 5 stops at the
# cutoff, so the clone holds it but is still shallow.
SHALLOW_WITH_CUTOFF="$WORK/shallow-with-cutoff"
git clone -q --depth 5 --branch main "file://$REPO" "$SHALLOW_WITH_CUTOFF"
if ! git -C "$SHALLOW_WITH_CUTOFF" cat-file -e "${CUTOFF}^{commit}" 2>/dev/null; then
	fail "test setup: shallow clone does not contain the cutoff $CUTOFF"
fi
if [[ "$(git -C "$SHALLOW_WITH_CUTOFF" rev-parse --is-shallow-repository)" != "true" ]]; then
	fail "test setup: $SHALLOW_WITH_CUTOFF is not shallow"
fi
check "shallow clone that contains the cutoff" 2 "$SHALLOW_WITH_CUTOFF" \
	GITHUB_EVENT_NAME=push PUSH_AFTER_SHA="$BASE"
err_has "shallow clone detected"
err_has "fetch-depth: 0"
check "shallow clone that contains the cutoff, local run" 2 "$SHALLOW_WITH_CUTOFF"
err_has "shallow clone detected"
check "cutoff that is not a SHA" 2 "$REPO" CUTOFF_SHA="HEAD"
err_has "CUTOFF_SHA is not a full lowercase commit SHA"
NOT_REPO="$WORK/not-a-repo"
mkdir "$NOT_REPO"
check "outside a git repository" 2 "$NOT_REPO" GIT_CEILING_DIRECTORIES="$WORK"
err_has "not inside a git repository"

echo "== 9. missing or invalid event variables"
check "pull_request without PR_BASE_SHA" 2 "$REPO" \
	GITHUB_EVENT_NAME=pull_request PR_HEAD_SHA="$P2"
err_has "PR_BASE_SHA is empty"
check "pull_request without PR_HEAD_SHA" 2 "$REPO" \
	GITHUB_EVENT_NAME=pull_request PR_BASE_SHA="$BASE"
err_has "PR_HEAD_SHA is empty"
check "pull_request with PR_HEAD_SHA not in the clone" 2 "$REPO" \
	GITHUB_EVENT_NAME=pull_request PR_BASE_SHA="$BASE" PR_HEAD_SHA="$MISSING_SHA"
err_has "PR_HEAD_SHA ($MISSING_SHA) is not a commit in this clone"
check "pull_request with a ref name instead of a SHA" 2 "$REPO" \
	GITHUB_EVENT_NAME=pull_request PR_BASE_SHA="$BASE" PR_HEAD_SHA="--all"
err_has "PR_HEAD_SHA is not a full lowercase commit SHA"
check "push without PUSH_AFTER_SHA" 2 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$C1"
err_has "PUSH_AFTER_SHA is empty"
check "push with PUSH_AFTER_SHA all zeros" 2 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$C1" PUSH_AFTER_SHA="$ZERO"
err_has "PUSH_AFTER_SHA is all zeros"

echo "== 10. near-miss emails"
on_branch case "$C3"
CASE="$(commit "$REPO" "Allowed@Example.com" "$ALLOWED" "case mismatch")"
check "author email differing only in case" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$C3" PUSH_AFTER_SHA="$CASE"
err_has "commit $CASE: author <Allowed@Example.com>"
on_branch empty "$C3"
EMPTY="$(commit "$REPO" "" "$ALLOWED" "empty author email")"
check "empty author email" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$C3" PUSH_AFTER_SHA="$EMPTY"
err_has "commit $EMPTY: author <>, committer <$ALLOWED>"
EMPTY_C="$(commit "$REPO" "$ALLOWED" "" "empty committer email")"
check "empty committer email" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$EMPTY" PUSH_AFTER_SHA="$EMPTY_C"
err_has "commit $EMPTY_C: author <$ALLOWED>, committer <>"

echo "== 11. local run (no GitHub event)"
on_branch local-clean "$C3"
check "local run, clean above cutoff" 0 "$REPO"
out_has "ok: verified 3 commit(s)"
check "workflow_dispatch behaves like a local run" 0 "$REPO" \
	GITHUB_EVENT_NAME=workflow_dispatch
on_branch local-dirty "$M_BAD3"
check "local run, bad commits above cutoff" 1 "$REPO"
err_has "commit $M_BAD1:"
err_has "commit $M_BAD3:"

echo "== 12. a committed .mailmap cannot launder emails"
on_branch mailmap "$C3"
printf 'Test Author <%s> <%s>\nTest Committer <%s> <%s>\n' \
	"$ALLOWED" "$OTHER" "$ALLOWED" "$COMMITTER" >"$REPO/.mailmap"
git -C "$REPO" add .mailmap
MAILMAP="$(commit "$REPO" "$OTHER" "$COMMITTER" "add mailmap")"
git -C "$REPO" config log.mailmap true
check "mailmap rewriting bad emails to the allowed one" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$C3" PUSH_AFTER_SHA="$MAILMAP"
err_has "commit $MAILMAP: author <$OTHER>, committer <$COMMITTER>"

echo "== 13. a bad commit at or below PUSH_BEFORE_SHA is still caught"
# An earlier run that was cancelled, skipped or failed must not let a later
# clean push hide the bad commit beneath its before SHA.
on_branch bad-author "$BAD_AUTHOR"
CLEAN_CHILD="$(commit "$REPO" "$ALLOWED" "$ALLOWED" "clean child of bad author")"
check "clean push on top of an unchecked bad commit" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$BAD_AUTHOR" PUSH_AFTER_SHA="$CLEAN_CHILD"
err_has "commit $BAD_AUTHOR: author <$OTHER>, committer <$ALLOWED>"
err_lacks "commit $CLEAN_CHILD:"
err_has "1 of 5 commit(s)"
check "re-run with before equal to after still checks the bad commit" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$BAD_AUTHOR" PUSH_AFTER_SHA="$BAD_AUTHOR"
err_has "commit $BAD_AUTHOR:"
git -C "$REPO" checkout -q main

# push_one LABEL WANT_STATUS AUTHOR COMMITTER [VAR=value...]: pushes one commit
# with these emails on top of C3; its SHA is left in ONE.
push_one() {
	local label=$1 want=$2 author=$3 committer=$4
	shift 4
	on_branch one "$C3"
	ONE="$(commit "$REPO" "$author" "$committer" "$label")"
	check "$label" "$want" "$REPO" \
		GITHUB_EVENT_NAME=push PUSH_BEFORE_SHA="$C3" PUSH_AFTER_SHA="$ONE" "$@"
}

echo "== 14. a contributor's pull request, then the same commits on main"
on_branch contributor-pr "$C3"
commit "$REPO" "$CONTRIBUTOR" "$CONTRIBUTOR" "contributor 1" >/dev/null
commit "$REPO" "$CONTRIBUTOR" "$GITHUB_BOT" "contributor 2, web editor" >/dev/null
K3="$(commit "$REPO" "$CONTRIBUTOR" "$ALLOWED" "contributor 3, applied by us")"
check "contributor PR, not listed" 0 "$REPO" GITHUB_EVENT_NAME=pull_request \
	PR_AUTHOR_LOGIN=someone PR_BASE_SHA="$BASE" PR_HEAD_SHA="$K3" \
	CONTRIBUTORS_FILE="$NOBODY"
out_has "ok: pull request by someone: 3 commit(s)"
check "contributor PR with any author and committer" 0 "$REPO" \
	GITHUB_EVENT_NAME=pull_request PR_AUTHOR_LOGIN=someone \
	PR_BASE_SHA="$BASE" PR_HEAD_SHA="$M_BAD3" CONTRIBUTORS_FILE="$NOBODY"
check "the same commits in the owner's PR, not listed" 1 "$REPO" \
	GITHUB_EVENT_NAME=pull_request PR_BASE_SHA="$BASE" PR_HEAD_SHA="$K3" \
	CONTRIBUTORS_FILE="$NOBODY"
err_has "3 of 3 commit(s)"
check "the same commits in the owner's PR, listed" 0 "$REPO" \
	GITHUB_EVENT_NAME=pull_request PR_BASE_SHA="$BASE" PR_HEAD_SHA="$K3"
check "the same commits pushed to main, not listed" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_AFTER_SHA="$K3" CONTRIBUTORS_FILE="$NOBODY"
err_has "3 of 6 commit(s)"
err_has "To add a contributor"
err_has "scripts/contributor-emails.txt"
check "the same commits pushed to main, listed" 0 "$REPO" \
	GITHUB_EVENT_NAME=push PUSH_AFTER_SHA="$K3"
out_has "ok: verified 6 commit(s)"
check "the same commits in a local run, not listed" 1 "$REPO" \
	CONTRIBUTORS_FILE="$NOBODY"
check "the same commits in a local run, listed" 0 "$REPO"
check "PR_AUTHOR_LOGIN does not loosen a push" 1 "$REPO" \
	GITHUB_EVENT_NAME=push PR_AUTHOR_LOGIN=someone PUSH_AFTER_SHA="$K3" \
	CONTRIBUTORS_FILE="$NOBODY"
check "PR_AUTHOR_LOGIN does not loosen a local run" 1 "$REPO" \
	PR_AUTHOR_LOGIN=someone CONTRIBUTORS_FILE="$NOBODY"

echo "== 15. who may commit whose work on main"
push_one "listed author, another contributor as committer" 1 "$CONTRIBUTOR" "$CONTRIBUTOR2"
err_has "commit $ONE: author <$CONTRIBUTOR>, committer <$CONTRIBUTOR2>"
push_one "listed author, unlisted committer" 1 "$CONTRIBUTOR" "$COMMITTER"
push_one "listed author, empty committer" 1 "$CONTRIBUTOR" ""
push_one "project author, listed committer" 1 "$ALLOWED" "$CONTRIBUTOR"
push_one "project author, GitHub as committer" 1 "$ALLOWED" "$GITHUB_BOT"
push_one "GitHub as author, project committer" 1 "$GITHUB_BOT" "$ALLOWED"
push_one "GitHub as author and committer" 1 "$GITHUB_BOT" "$GITHUB_BOT"
push_one "unlisted author, listed committer" 1 "$OTHER" "$CONTRIBUTOR"
push_one "unlisted author, GitHub as committer" 1 "$OTHER" "$GITHUB_BOT"
push_one "empty author and committer" 1 "" ""

echo "== 16. near misses of a listed address"
for near in "1234+Contributor@users.noreply.example.com" \
	"234+contributor@users.noreply.example.com" \
	"11234+contributor@users.noreply.example.com" \
	"contributor@users.noreply.example.com" \
	"$CONTRIBUTOR.evil.example" \
	"1234+contributor@usersxnoreply.example.com" \
	"# a comment"; do
	push_one "near miss <$near>" 1 "$near" "$near"
	err_has "commit $ONE: author <$near>, committer <$near>"
done

echo "== 17. contributor list missing or malformed"
# bad_list LABEL MESSAGE: BAD_LIST must stop every kind of run with exit 2.
BAD_LIST="$WORK/bad-list.txt"
bad_list() {
	local label=$1 message=$2
	check "$label, push" 2 "$REPO" GITHUB_EVENT_NAME=push \
		PUSH_AFTER_SHA="$C3" CONTRIBUTORS_FILE="$BAD_LIST"
	err_has "$message"
	check "$label, contributor PR" 2 "$REPO" GITHUB_EVENT_NAME=pull_request \
		PR_AUTHOR_LOGIN=someone PR_BASE_SHA="$BASE" PR_HEAD_SHA="$P2" \
		CONTRIBUTORS_FILE="$BAD_LIST"
	err_has "$message"
	check "$label, local run" 2 "$REPO" CONTRIBUTORS_FILE="$BAD_LIST"
	err_has "$message"
}
bad_list "missing list" "is missing or unreadable"
mkdir "$BAD_LIST"
bad_list "list that is a directory" "is missing or unreadable"
rmdir "$BAD_LIST"
for entry in "not-an-email" "*@example.com" "@example.com" "a@b@example.com" \
	"user@localhost" " $CONTRIBUTOR" "$CONTRIBUTOR " "$CONTRIBUTOR"$'\r' \
	"$CONTRIBUTOR # name" "$CONTRIBUTOR $CONTRIBUTOR2" "Name <$CONTRIBUTOR>" " "; do
	printf '# ok\n%s\n%s\n' "$CONTRIBUTOR2" "$entry" >"$BAD_LIST"
	bad_list "list with '${entry//$'\r'/\\r}'" "line 3 is not a plain email address"
done
printf '%s' "not-an-email" >"$BAD_LIST"
bad_list "bad last line without a newline" "line 1 is not a plain email address"
for entry in "$ALLOWED" "$GITHUB_BOT"; do
	printf '%s\n' "$entry" >"$BAD_LIST"
	bad_list "list with <$entry>" "line 1: <$entry> cannot be a contributor"
done
NO_NEWLINE="$WORK/no-newline.txt"
printf '%s' "$CONTRIBUTOR" >"$NO_NEWLINE"
push_one "last entry without a newline counts" 0 "$CONTRIBUTOR" "$CONTRIBUTOR" \
	CONTRIBUTORS_FILE="$NO_NEWLINE"
BOT="1234+some-app[bot]@users.noreply.example.com"
printf '%s\n' "$BOT" >"$NO_NEWLINE"
push_one "a [bot] address can be listed" 0 "$BOT" "$BOT" CONTRIBUTORS_FILE="$NO_NEWLINE"
push_one "[bot] is not a pattern" 1 "${BOT/\[bot\]/b}" "${BOT/\[bot\]/b}" \
	CONTRIBUTORS_FILE="$NO_NEWLINE"

echo "== 18. the list shipped next to the script"
# An empty CONTRIBUTORS_FILE means the default path.
push_one "shipped list is well formed, project commit" 0 "$ALLOWED" "$ALLOWED" \
	CONTRIBUTORS_FILE=
push_one "shipped list does not list a stranger" 1 "$OTHER" "$OTHER" CONTRIBUTORS_FILE=
cp "$CHECK" "$WORK/check-alone.sh"
SHIPPED_CHECK="$CHECK"
CHECK="$WORK/check-alone.sh"
check "no list next to the script" 2 "$REPO" CONTRIBUTORS_FILE=
err_has "contributor-emails.txt is missing or unreadable"
CHECK="$SHIPPED_CHECK"

echo "== 19. pull request author"
check "pull_request without PR_AUTHOR_LOGIN" 2 "$REPO" \
	GITHUB_EVENT_NAME=pull_request PR_AUTHOR_LOGIN= PR_BASE_SHA="$BASE" PR_HEAD_SHA="$P2"
err_has "PR_AUTHOR_LOGIN is empty"
check "contributor PR without PR_HEAD_SHA" 2 "$REPO" \
	GITHUB_EVENT_NAME=pull_request PR_AUTHOR_LOGIN=someone PR_BASE_SHA="$BASE"
err_has "PR_HEAD_SHA is empty"
check "contributor PR in a shallow clone" 2 "$SHALLOW_WITH_CUTOFF" \
	GITHUB_EVENT_NAME=pull_request PR_AUTHOR_LOGIN=someone \
	PR_BASE_SHA="$BASE" PR_HEAD_SHA="$BASE"
err_has "shallow clone detected"
git -C "$REPO" checkout -q main

echo
if [[ "$FAILED" -gt 0 ]]; then
	printf '%d passed, %d failed\n' "$PASS" "$FAILED" >&2
	exit 1
fi
printf 'all %d checks passed\n' "$PASS"
