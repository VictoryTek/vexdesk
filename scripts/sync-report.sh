#!/usr/bin/env bash
# Report how an upstream sync run went, for .github/workflows/upstream-sync.yml.
#
#   scripts/sync-report.sh check-branch BRANCH
#   scripts/sync-report.sh report
#
# check-branch: exit 1 when no pull request, in any state, has the commit
# origin/BRANCH is at (it was pushed and opening the pull request failed), and
# write failure=no-pr to $GITHUB_OUTPUT. Run it in a checkout that has
# origin/BRANCH.
#
# report: after a failed run, open an issue labelled `sync-failure`, or comment
# on the open one; after a good run, close it. Reads from the environment:
#   MERGE_RESULT, TEST_RESULT, REPORT_RESULT  the jobs' results
#   SYNC_RESULT  sync-upstream.sh's result (up-to-date, already-made, ...)
#   FAILURE      missing-token, push-or-pr or no-pr, when the merge job knows
#   BRANCH, SUMMARY, RUN_URL
#
# Both need GH_REPO and GH_TOKEN. Tests: scripts/test-sync-report.sh.
# The backticks in the single-quoted texts are literal (markdown).
# shellcheck disable=SC2016
set -euo pipefail

# gh in a fork targets the parent project unless told otherwise, and nothing
# may ever be filed there.
if [ -z "${GH_REPO:-}" ] || [ "$GH_REPO" = omacom/gliff ]; then
    echo "GH_REPO must name the fork, not '${GH_REPO:-}'" >&2
    exit 2
fi

BRANCH="${BRANCH:-}"

check_branch() {
    local tip heads
    # By commit: an earlier sync of the same upstream commit used this branch
    # name too, and its pull request says nothing about this branch.
    tip=$(git rev-parse --verify "refs/remotes/origin/$1")
    heads=$(gh pr list --head "$1" --state all --json headRefOid --jq '.[].headRefOid')
    ! grep -qxF "$tip" <<< "$heads" || return 0
    [ -z "${GITHUB_OUTPUT:-}" ] || echo "failure=no-pr" >> "$GITHUB_OUTPUT"
    echo "::error::$1 is pushed but no pull request has its current commit."
    exit 1
}

open_issue() {
    gh issue list --label sync-failure --state open --json number --jq '.[0].number // empty'
}

# Sets $what and $fix, which the caller declares, from the job results.
describe() {
    local by_hand='Merge by hand:

```
git remote add upstream https://github.com/omacom/gliff.git   # once
git fetch upstream
git switch -c sync/upstream-manual main
git merge upstream/main
```

Resolve any conflicts, push the branch and open a pull request in this fork.'
    local orphan="Open the pull request by hand: \`gh pr create -R $GH_REPO --draft --base main --head $BRANCH\`. Or delete the branch, so the next run makes it again."

    if [ "${MERGE_RESULT:-}" = failure ]; then
        case "${SYNC_RESULT:-}:${FAILURE:-}" in
            conflict:*) what="merge conflict"; fix="$by_hand" ;;
            *:missing-token)
                what='missing `SYNC_TOKEN`'
                fix="Upstream changed workflow files. Add a \`SYNC_TOKEN\` repository secret (a token with the \`workflow\` scope) and run the workflow again.

$by_hand" ;;
            *:push-or-pr)
                what="push or pull request creation"
                fix="Check the run log, and that \"Allow GitHub Actions to create and approve pull requests\" is on (Settings, Actions, General). Then run the workflow again. If \`$BRANCH\` was pushed: $orphan" ;;
            *:no-pr)
                what="branch pushed without a pull request"
                fix="$orphan" ;;
            *) what="other"; fix="In the run, read the run log, then run the workflow again." ;;
        esac
    elif [ "${TEST_RESULT:-}" = failure ]; then
        local url
        url=$(gh pr view "$BRANCH" --json url --jq .url) || url="none found for \`$BRANCH\`"
        what="tests"
        fix="Draft pull request: $url

Fix the failure on \`$BRANCH\`, push, and run \`scripts/check.sh\`."
    else
        what="other"
        fix="In the run, read the log of the failed job, then use \"Re-run failed jobs\". A new run would find the branch already made and not mark the pull request ready or comment on it."
    fi
}

report() {
    local results="${MERGE_RESULT:-} ${TEST_RESULT:-} ${REPORT_RESULT:-}" issue

    if [[ $results == *failure* ]]; then
        local what fix body
        describe
        body=$(mktemp)
        {
            printf '**What failed:** %s\n\n**Run:** %s\n\n**To fix:** %s\n' \
                "$what" "${RUN_URL:-}" "$fix"
            # Fenced: upstream's commit subjects would otherwise mention people
            # and link issues in their repository.
            if [ -n "${SUMMARY:-}" ]; then
                printf '\n~~~~\n%s\n~~~~\n' "$SUMMARY"
            fi
        } > "$body"
        issue=$(open_issue)
        if [ -n "$issue" ]; then
            gh issue comment "$issue" --body-file "$body"
        else
            gh label create sync-failure --force --color B60205 \
                --description "The upstream sync workflow failed"
            gh issue create --title "Upstream sync failed" \
                --label needs-triage --label sync-failure --body-file "$body"
        fi
        rm -f "$body"
        return
    fi

    # A cancelled run shows nothing either way.
    [[ $results != *cancelled* && ${MERGE_RESULT:-} = success ]] || return 0

    # "Already made" ran no tests: while that pull request is open, whatever
    # went wrong with it may still be wrong.
    if [ "${SYNC_RESULT:-}" = already-made ]; then
        local open
        open=$(gh pr list --head "$BRANCH" --state open --json number --jq length)
        [ "$open" = 0 ] || return 0
    fi

    issue=$(open_issue)
    [ -z "$issue" ] || gh issue close "$issue" \
        --comment "The upstream sync succeeded again: ${RUN_URL:-}"
}

case "${1:-}" in
    check-branch) check_branch "${2:?check-branch needs a branch}" ;;
    report) report ;;
    *) echo "usage: $0 check-branch BRANCH | report" >&2; exit 2 ;;
esac
