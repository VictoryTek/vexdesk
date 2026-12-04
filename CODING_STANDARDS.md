# Coding standards

The fork's review rules. Each one is a judgement call; CI and `scripts/check.sh` cover the mechanical ones.

## Linux parity for vexdesk

`vexdesk` (the Windows viewer) behaves as the Linux viewer (`crates/gliff`) does: the same keys, focus, clicks, labels, wording and sizes, and the same states (errors, progress, reconnects). Flag every behaviour in the diff that differs from the Linux viewer and that the PR body does not name and explain. Name the Linux code it should follow (`crates/gliff/src/…`). A difference Windows forces (Win32 APIs, no GTK) passes when the PR says so.

## Fork-owned files

Fork code goes in fork-owned places, so upstream merges do not conflict ([ADR-0002](docs/adr/0002-windows-viewer-lives-in-fork-owned-files.md)). Flag an edit to an upstream-owned file unless it is a small portability fix in a shared crate (`gliff-proto`, `gliff-transport`, `gliff-sw`) and the diff also adds its row to the patch table in `docs/PLAN.md`.
