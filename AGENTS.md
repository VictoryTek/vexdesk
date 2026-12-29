# AGENTS.md
**VexDesk** (fork of gliff) — remote desktop over SSH. Languages: Rust, Bash, Nix. Frameworks: GTK4/libadwaita, egui/winit/wgpu, tokio. Package manager(s): Cargo, Nix flake.

## Commands

Build:
- `env -u NIX_LDFLAGS -u NIX_CFLAGS_LINK -u NIX_CFLAGS_COMPILE -u PKG_CONFIG_PATH nix develop -c bin/build`
- `scripts/winvm.sh build` (Windows viewer, on the VM)

Test:
- `scripts/check-local.sh` (rustfmt, clippy, unit tests)
- `scripts/winvm.sh check` (Windows clippy and tests)
- `scripts/e2e.sh` (needs a Hyprland session)

Preflight (final gate): `scripts/check-local.sh`
Fast verify (also run by the Stop hook): `scripts/check-local.sh`

## Repository

- Key directories:
  - `crates/` (Cargo workspace; `vexdesk` is the Windows viewer, `gliff` the Linux one)
  - `scripts/`, `nix/`, `packaging/windows/`, `docs/`
- Architecture: viewer runs `gliff-server` over SSH; the server has Hyprland and GNOME backends (`docs/architecture.md`, `docs/gnome-backend.md`)
- Constraints:
  - CI: GitHub Actions, hosted runners (Arch container for Linux, `windows-latest` for the viewer)
  - Fork: edits to upstream-owned files conflict on sync; read `CODING_STANDARDS.md` and `docs/adr/0002-windows-viewer-lives-in-fork-owned-files.md`
  - Build host: plain `cargo` or `nix develop` can fail to link here (`GLIBC_2.4x` undefined); use the commands above
  - Hardware: `scripts/e2e.sh` GPU cases need Vulkan compute and VA-API H.264

### Project-specific rules

- Run `scripts/check.sh` before every push or PR. It runs the CI checks (rustfmt, clippy with warnings as errors, the unit tests); a clippy warning is a CI failure.
- `scripts/e2e.sh` covers the hardware paths and needs a Hyprland session; the GPU cases need Vulkan compute and a VA-API H.264 codec. Run it before merging changes to the video pipeline.
- See `docs/architecture.md` for the design and `docs/development.md` for the build and the testing tools.
- On this machine run `scripts/check-local.sh` in place of `scripts/check.sh`, and judge it by its exit code.
- Windows checks, builds, installs and screenshots for `vexdesk` go through `scripts/winvm.sh` (the Windows VM); read its header first.
- Pushing a `v*` or `win-v*` tag publishes a release.
- A pull request that merges upstream (`sync/*` branches, the sync-failure issues) is merged with `gh pr merge --merge`, not `--squash`: a squash drops upstream's commits from history, so the next sync conflicts again. This overrides the `land` skill's squash command.

## Forbidden commands

Never run these. Settings block them where possible.

- `bin/install` — reason: builds and installs a system package. Use instead: the Build command
- `bin/install-dev` — reason: installs a launcher entry on the live system. Use instead: the Build command

## How to work

State the task's tier in one line before starting. If it fits two, use the larger.

- **Tier 1 — ask or explore** (questions, reading code, anything that changes no files): just answer.
- **Tier 2 — standard change** (bug fix, small feature, config or docs change, tests; a few files, no new dependency, no change to a public interface, schema, or build/CI config).
- **Tier 3 — major change** (new dependency; many files or modules; public interface, schema, or migration; security-sensitive code; build, CI, or deploy config; hard to reverse): plan mode, and **wait for approval** before editing.

For Tier 2 and 3, and whenever a workflow skill runs, load the `land` skill before the first edit: it holds the steps, the git and GitHub rules, review, merging, and commit text. If it is not installed, say so and stop at an open pull request. The user can ask for more or less process ("just do it", "full process"); forbidden commands, verification, review, and the merge rules still apply.

The git guard hook is for accidents: add no rules or parsing to it for contrived bypasses.

Merge policy: ask before merging, then merge when the `land` skill's merge rules hold. To make a human click merge instead, change this line to "Merge policy: stop at an open pull request."

## Unattended upstream sync

The scheduled task "Upstream sync" follows `docs/agents/upstream-sync.md`. For that task only, the user has approved in advance, with no question asked: pushing `sync/*` branches, opening, updating, closing and reopening their pull requests, marking them ready, commenting on them, filing `needs-triage` issues, and working from the runbook without plan approval. It never merges, force pushes, pushes tags, or changes repository settings.

## Agent skills

### Issue tracker

GitHub Issues in `VictoryTek/vexdesk` (this fork) via `gh`; never file into upstream `omacom/gliff`. See `docs/agents/issue-tracker.md`.

### Triage labels

Default vocabulary: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: one `GLOSSARY.md` and `docs/adr/` at the repo root. See `docs/agents/domain.md`.
