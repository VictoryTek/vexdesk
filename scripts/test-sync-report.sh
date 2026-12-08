#!/usr/bin/env bash
# Tests for scripts/sync-report.sh (and the outputs of sync-upstream.sh it
# relies on), against a fake gh. Run by scripts/check-local.sh and, in CI, by
# .github/workflows/fork-scripts.yml.
#
# The fake gh logs each call, and the text of any --body-file, to $LOG, and
# answers from: ISSUE (the open sync-failure issue), PR_HEADS (the head
# commits of the branch name's pull requests, in any state), OPEN_PRS (how many
# are open).
# The backticks in the single-quoted texts are literal (markdown).
# shellcheck disable=SC2016
set -euo pipefail
cd "$(dirname "$0")/.."
report="$PWD/scripts/sync-report.sh"
sync="$PWD/scripts/sync-upstream.sh"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/bin"
cat > "$tmp/bin/gh" <<'FAKE'
#!/usr/bin/env bash
echo "gh $*" >> "$LOG"
prev=""
for a in "$@"; do
    [ "$prev" != --body-file ] || cat "$a" >> "$LOG"
    prev=$a
done
case "$1 $2" in
    "issue list") echo "${ISSUE:-}" ;;
    "pr list") case "$*" in *"--state open"*) echo "${OPEN_PRS:-0}" ;; *) printf '%s' "${PR_HEADS:-}" ;; esac ;;
    "pr view") echo "https://github.com/me/fork/pull/9" ;;
esac
FAKE
chmod +x "$tmp/bin/gh"

failed=0
name=""
LOG="$tmp/log"

# run VAR=value... -- args: sync-report.sh with a clean log; sets $status.
run() {
    local vars=()
    while [ "$1" != -- ]; do vars+=("$1"); shift; done
    shift
    : > "$LOG"
    : > "$tmp/output"
    status=0
    env -i PATH="$tmp/bin:$PATH" LOG="$LOG" GITHUB_OUTPUT="$tmp/output" \
        GH_REPO=me/fork RUN_URL=https://github.com/me/fork/actions/runs/1 \
        "${vars[@]}" "$report" "$@" > "$tmp/stdout" 2>&1 || status=$?
}
fail() { echo "FAIL: $name: $1"; sed 's/^/    /' "$LOG" "$tmp/stdout"; failed=1; }
logged() { grep -qF -- "$1" "$LOG" || fail "expected '$1'"; }
not_logged() { ! grep -qF -- "$1" "$LOG" || fail "did not expect '$1'"; }
exits() { [ "$status" = "$1" ] || fail "exit $status, expected $1"; }

summary='Conflicting files:

- `Cargo.lock`

Upstream commits not in this branch:

- abc1234 Fix omacom/gliff#12, thanks @someone'

name="a conflict opens an issue"
run MERGE_RESULT=failure TEST_RESULT=skipped REPORT_RESULT=skipped \
    SYNC_RESULT=conflict SUMMARY="$summary" -- report
exits 0
logged "gh issue create"
logged "--label needs-triage"
logged "--label sync-failure"
logged "What failed:** merge conflict"
logged "https://github.com/me/fork/actions/runs/1"
logged '- `Cargo.lock`'
logged "git merge upstream/main"
# Upstream text is fenced, so it mentions nobody and links nothing upstream.
fenced=$(sed -n '/^~~~~$/,/^~~~~$/p' "$LOG")
[[ $fenced == '~~~~'*@someone*'~~~~' ]] || fail "summary is not fenced"

name="a repeat failure comments on the open issue"
run ISSUE=5 MERGE_RESULT=failure TEST_RESULT=skipped REPORT_RESULT=skipped \
    SYNC_RESULT=conflict SUMMARY="$summary" -- report
exits 0
logged "gh issue comment 5"
logged "merge conflict"
not_logged "gh issue create"

for case in "missing-token|missing \`SYNC_TOKEN\`|SYNC_TOKEN" \
    "push-or-pr|push or pull request creation|gh pr create -R me/fork" \
    "no-pr|branch pushed without a pull request|--head sync/upstream-abc" \
    "|other|read the run log"; do
    IFS='|' read -r failure what fix <<< "$case"
    name="merge failure '$failure' is named"
    run MERGE_RESULT=failure TEST_RESULT=skipped REPORT_RESULT=skipped \
        SYNC_RESULT=merged FAILURE="$failure" BRANCH=sync/upstream-abc -- report
    logged "What failed:** $what"
    logged "$fix"
done

name="failed tests link the draft pull request"
run MERGE_RESULT=success TEST_RESULT=failure REPORT_RESULT=success \
    SYNC_RESULT=merged BRANCH=sync/upstream-abc -- report
logged "What failed:** tests"
logged "https://github.com/me/fork/pull/9"

name="a failed report job is reported"
run MERGE_RESULT=success TEST_RESULT=success REPORT_RESULT=failure \
    SYNC_RESULT=merged BRANCH=sync/upstream-abc -- report
logged "What failed:** other"
# A new run would find the branch already made and skip the failed step.
logged "Re-run failed jobs"

for result in up-to-date merged; do
    name="a good run ($result) closes the issue"
    run ISSUE=5 MERGE_RESULT=success TEST_RESULT=success REPORT_RESULT=success \
        SYNC_RESULT="$result" -- report
    exits 0
    logged "gh issue close 5 --comment"
done

name="a good run with no open issue does nothing"
run MERGE_RESULT=success TEST_RESULT=skipped REPORT_RESULT=skipped \
    SYNC_RESULT=up-to-date -- report
exits 0
not_logged "gh issue close"
not_logged "gh issue create"

name="already made with its pull request open leaves the issue"
run ISSUE=5 OPEN_PRS=1 MERGE_RESULT=success TEST_RESULT=skipped \
    REPORT_RESULT=skipped SYNC_RESULT=already-made BRANCH=sync/upstream-abc -- report
exits 0
not_logged "gh issue close"

name="already made with its pull request closed closes the issue"
run ISSUE=5 MERGE_RESULT=success TEST_RESULT=skipped REPORT_RESULT=skipped \
    SYNC_RESULT=already-made BRANCH=sync/upstream-abc -- report
logged "gh issue close 5"

name="a cancelled run touches nothing"
run ISSUE=5 MERGE_RESULT=success TEST_RESULT=cancelled REPORT_RESULT=success \
    SYNC_RESULT=merged -- report
exits 0
not_logged "gh issue"

for repo in "" omacom/gliff; do
    name="GH_REPO='$repo' is refused"
    run GH_REPO="$repo" MERGE_RESULT=failure -- report
    exits 2
    not_logged "gh "
done

export GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t

# check-branch reads the branch's commit from origin, as the workflow's checkout
# has it.
git init -q -b main "$tmp/checkout"
git -C "$tmp/checkout" commit -q --allow-empty -m "an earlier sync"
old=$(git -C "$tmp/checkout" rev-parse HEAD)
git -C "$tmp/checkout" commit -q --allow-empty -m "this sync"
new=$(git -C "$tmp/checkout" rev-parse HEAD)
git -C "$tmp/checkout" update-ref refs/remotes/origin/sync/upstream-abc "$new"
cd "$tmp/checkout"

name="a branch with no pull request fails the run"
run -- check-branch sync/upstream-abc
exits 1
logged "gh pr list --head sync/upstream-abc --state all"
grep -qx "failure=no-pr" "$tmp/output" || fail "no failure=no-pr output"

name="an old pull request of the same branch name does not count"
run PR_HEADS="$old"$'\n' -- check-branch sync/upstream-abc
exits 1
grep -qx "failure=no-pr" "$tmp/output" || fail "no failure=no-pr output"

name="a branch with a pull request for its commit passes"
run PR_HEADS="$old"$'\n'"$new"$'\n' -- check-branch sync/upstream-abc
exits 0

name="sync-upstream.sh names the branch it already made"
(
    git init -q -b main "$tmp/upstream"
    git -C "$tmp/upstream" commit -q --allow-empty -m one
    git clone -q "$tmp/upstream" "$tmp/fork"
    git -C "$tmp/upstream" commit -q --allow-empty -m two
    cd "$tmp/fork"
    export UPSTREAM_URL="$tmp/upstream"
    "$sync" >/dev/null
    GITHUB_OUTPUT="$tmp/output.sync" "$sync" >/dev/null
)
: > "$LOG"
: > "$tmp/stdout"
grep -qx "result=already-made" "$tmp/output.sync" || fail "not already-made"
grep -qx "branch=sync/upstream-$(git -C "$tmp/upstream" rev-parse --short=8 HEAD)" "$tmp/output.sync" \
    || fail "no branch output"

[ "$failed" = 0 ] && echo "sync-report: all tests passed"
exit "$failed"
