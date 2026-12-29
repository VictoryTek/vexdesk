# Weekly upstream sync

The runbook for the scheduled task "Upstream sync" (T3, Tuesdays 09:00, this machine). The GitHub workflow (`.github/workflows/upstream-sync.yml`) merges upstream on Mondays; this task finishes what it cannot, then looks for parity gaps. Follow the `land` skill, with the standing permission in `AGENTS.md`.

Work in a new `git worktree` in a temporary directory, never in the user's checkout. Remove it at the end. Fetch with `--no-tags`: upstream's `v*` tags would publish a release if pushed.

## 1. Find the work

- `git fetch --no-tags origin && git fetch --no-tags upstream`.
- An open pull request from a `sync/*` branch that already has `Review: PASS` on its head is waiting for the user: do not make another, say so, and go to step 4.
- An open one without it (the workflow's): go to step 3 with that branch.
- `git log origin/main..upstream/main` not empty, and no open sync pull request: step 2.
- Otherwise step 4.

## 2. Merge by hand

The open `sync-failure` issue says what failed. Branch `sync/<issue>-upstream-manual` (no issue: `sync/upstream-<short sha>`) from `origin/main`, then `git merge upstream/main`.

Keep the fork's side of each conflict and carry upstream's intent into it (`CODING_STANDARDS.md`, ADR-0002, the patch table in `docs/PLAN.md`). A merge without conflicts can still fail to build: upstream calls Hyprland where the fork calls the `Backend` trait. If `bin/build` fails on `Cargo.lock` with `--locked`, run `cargo update -w` and check that only version numbers of workspace crates changed.

## 3. Check, review, open the pull request

- Build, `scripts/check-local.sh` and `scripts/winvm.sh check`, all exit 0.
- GNOME smoke, only when the merge changes `crates/gliff-server`, `gliff-vk`, `gliff-va`, `gliff-proto` or a `gnome-*` crate. It mirrors the live screen for a few seconds. Inside `nix develop`, with the `lib` directory of a `/nix/store/*vulkan-loader*` on `LD_LIBRARY_PATH`:
  - `gliff-probe gpu` and `gliff-probe --video gpu roundtrip`
  - `gliff-server --listen 127.0.0.1:9187` in the background, then `gliff-probe serve-test --connect 127.0.0.1:9187 | grep -v '^CLIP'` (those lines are the user's clipboard)
  - Stop that server by its PID. Never `pkill`: the user may have a live `gliff-server`.
- `scripts/e2e.sh` needs Hyprland: say in the pull request that it was not run.
- Sol review and the reviewer, as in `land`.
- Open the pull request against `VictoryTek/vexdesk`, or update the workflow's. Record `Review: PASS <sha>`. A workflow pull request has its CI waiting for approval: close and reopen it to start the checks, and mark it ready once they and the checks above pass.
- Never merge. The user merges, with a merge commit.

## 4. Gap audit

A pull request comment `Gap audit: <old>..<new>` (upstream shas) marks what has been audited. Take the newest one among the `sync/*` pull requests. The range to audit is from its `<new>` to the upstream commit merged by the newest sync pull request, open or merged. An empty range: nothing to audit.

For each upstream change in the range, check the behaviour the user would see:

| Upstream changed | Check |
|---|---|
| `crates/gliff` (keys, clicks, tabs, labels, states, flags) | `crates/vexdesk` does the same (`CODING_STANDARDS.md`, Linux parity) |
| `crates/gliff-server`, `crates/hypr-*` | `crates/gnome-*` and the `Backend` trait do the same on GNOME |
| `crates/gliff-proto` | both handle the new message or feature |

Read the code on both sides: a feature can merge cleanly and still be missing. A difference that `docs/PLAN.md`, `docs/gnome-backend.md` or a closed `wontfix` / not-planned issue records as chosen is not a gap.

File one issue per gap, labelled `needs-triage`, naming the upstream commit, the Linux or Hyprland code, and what is missing. Search open and closed issues first. Then comment `Gap audit: <old>..<new>` on that sync pull request, listing the issues or "no gaps".

## When blocked

The Windows VM is unreachable, a check keeps failing, or a choice would change behaviour the user decided: stop. Push nothing that has not passed, and say in the thread what is needed.

## Report

End with: what upstream brought, the pull request and what it waits on, the issues filed, and what was not tested.
