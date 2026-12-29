# Weekly upstream sync

The runbook for the scheduled task "Upstream sync" (T3, Tuesdays 09:00, this machine). The GitHub workflow (`.github/workflows/upstream-sync.yml`) merges upstream on Mondays; this task finishes what it cannot, then looks for parity gaps. Follow the `land` skill, with the standing permission in `AGENTS.md`.

Work in a new `git worktree` under `~/.cache/vexdesk-sync/` (`/tmp` is too small for the builds), never in the user's checkout. Remove it at the end. Fetch with `--no-tags`: upstream's `v*` tags would publish a release if pushed.

## 1. Find the work

`git fetch --no-tags --prune origin && git fetch --no-tags upstream`, then take the first that applies:

1. An open `sync/*` pull request that is ready (not a draft), green, and has `Review: PASS` on its head: it waits for the user. Make no other, say so, go to step 4.
2. Any other open `sync/*` pull request (the workflow's, or an earlier run that stopped): step 3 on its branch, redoing whatever is missing or failing.
3. `git log origin/main..upstream/main` not empty:
   - A local or `origin` `sync/*` branch that is not merged into `origin/main` is an earlier attempt: check that its own commits are only upstream merges and their fixes, then resume it. If `upstream/main` has moved since, merge it into that branch (step 2), else go on to step 3.
   - Otherwise step 2.
4. Nothing new: step 4.

## 2. Merge by hand

The open `sync-failure` issue says what failed. Resuming an earlier attempt: check out its branch. Otherwise make `sync/<issue>-upstream-manual` (no issue: `sync/upstream-<short sha>`) from `origin/main`. Then `git merge upstream/main`.

Keep the fork's side of each conflict and carry upstream's intent into it (`CODING_STANDARDS.md`, ADR-0002, the patch table in `docs/PLAN.md`). A merge without conflicts can still fail to build: upstream calls Hyprland where the fork calls the `Backend` trait. If `bin/build` fails on `Cargo.lock` with `--locked`, run `cargo update -w` and check that only version numbers of workspace crates changed.

## 3. Check, review, open the pull request

- Build, `scripts/check-local.sh` and `scripts/winvm.sh check`, all exit 0.
- GNOME smoke, only when the merge changes a `crates/gnome-*` or `crates/hypr-*` crate, or `gliff-server`, `gliff-backend`, `gliff-proto`, `gliff-transport`, `gliff-sw`, `gliff-vk` or `gliff-va`. It mirrors the live screen for a few seconds. A locked screen refuses it (`loginctl show-session <id> -p LockedHint`): then skip it, say so in the pull request and leave that a draft. Inside `nix develop`, with the `lib` directory of a `/nix/store/*vulkan-loader*` on `LD_LIBRARY_PATH`:

  ```bash
  # From the worktree's root, after the build.
  log=$(mktemp)
  probe=./target/release/gliff-probe
  "$probe" gpu && "$probe" --video gpu roundtrip || exit 1
  RUST_LOG=info ./target/release/gliff-server --listen 127.0.0.1:9187 >"$log" 2>&1 &
  server=$!
  trap 'kill "$server" 2>/dev/null' EXIT
  timeout 30 sh -c 'until grep -q listening "$1"; do sleep 1; done' _ "$log" || { cat "$log"; exit 1; }
  out=$(timeout 60 "$probe" --video gpu stream-bench --connect 127.0.0.1:9187 --seconds 5) || exit 1
  grep first_frame_decoded <<<"$out"
  ```

  It passes when it exits 0. Keep the binaries' paths: the bare names are the installed ones. Do not use `serve-test`, which prints the user's clipboard. Never `pkill`: the user may have a live `gliff-server`.
- `scripts/e2e.sh` needs Hyprland: say in the pull request that it was not run.
- Sol review and the reviewer, as in `land`.
- Open the pull request against `VictoryTek/vexdesk`, or update the workflow's. Record `Review: PASS <sha>`. A workflow pull request has its CI waiting for approval: close and reopen it to start the checks, and mark it ready once they and the checks above pass.
- Never merge. The user merges, with a merge commit.

## 4. Gap audit

A pull request comment `Gap audit: <old>..<new>` (upstream shas) marks what has been audited. Take the newest one among the `sync/*` pull requests; with none yet, `<new>` is `2f5a49a` (audited by hand, #140 to #150). The range to audit is from its `<new>` to the upstream commit merged by the newest sync pull request, open or merged. An empty range: nothing to audit.

For each upstream change in the range, check the behaviour the user would see:

| Upstream changed | Check |
|---|---|
| `crates/gliff` (keys, clicks, tabs, labels, states, flags) | `crates/vexdesk` does the same (`CODING_STANDARDS.md`, Linux parity) |
| `crates/gliff-server`, `crates/hypr-*` | `crates/gnome-*` and the `Backend` trait do the same on GNOME |
| a shared crate (`gliff-proto`, `gliff-transport`, `gliff-sw`, `gliff-vk`, `gliff-va`) | trace what the user would see through each caller: `vexdesk`, the Linux viewer, the server and its GNOME side |

Read the code on both sides: a feature can merge cleanly and still be missing. A difference that `docs/PLAN.md`, `docs/gnome-backend.md` or a closed `wontfix` / not-planned issue records as chosen is not a gap.

File one issue per gap, labelled `needs-triage`, naming the upstream commit, the Linux or Hyprland code, and what is missing. Search open and closed issues first. Then comment `Gap audit: <old>..<new>` on that sync pull request, listing the issues or "no gaps".

## When blocked

The Windows VM is unreachable, a check keeps failing, or a choice would change behaviour the user decided: stop. Push nothing that has not passed, and say in the thread what is needed.

## Report

End with: what upstream brought, the pull request and what it waits on, the issues filed, and what was not tested.
