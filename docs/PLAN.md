# Plan: a GNOME-capable Gliff fork to replace Sunshine/Moonlight in vexos

## Status

Update this table when a step finishes. Past results and decisions are in [`docs/history/plan-log.md`](history/plan-log.md), and so is each result or finding the table and milestones name in quotes; read the section you need, not the whole log.

| Step | State | Notes |
|---|---|---|
| Fork, flake, branch model | done | Fork is `VictoryTek/gliff`. The `upstream` mirror branch is optional and not published; GNOME work lives on `main`. |
| M0 feasibility spike | done, gate passed with a limit | Works unlocked; a locked screen blocks it. Sunshine is replaced anyway (decision). The server has unlocked it since #105. Spike code is in `~/Projects/gliff-spike` on one machine only, not in this repo; its findings are in "M0 result" in the log. |
| M1 Nix packaging | done, one gate item waived | Package builds, 275 tests pass. Hyprland-to-Hyprland run not done (no Hyprland host); assumed to work. |
| M2 the seam | done, one gate item waived | `scripts/check.sh` passes (276 tests). `scripts/e2e.sh` not run (no Hyprland session); assumed to pass. |
| M3 GNOME backend | **in progress**: steps 1 `gnome-ipc`, 2a `gnome-capture` (shared memory), 3 `gnome-input`, 4 `gnome-clipboard` and 5 virtual output, keep-awake and wake-from-idle, and the `GnomeBackend` wiring into `gliff-server` done; 2b dmabuf: capture side done and verified on the NVIDIA desktop (see "M3 step 2b result, part 1"); the server runs on the GPU pipeline on GNOME (see "M3 step 2b result, part 2"); then M4 (viewer on GNOME) | Steps: 1 `gnome-ipc` (done), 2a `gnome-capture` (done), 2b dmabuf with modifier negotiation (done and verified on NVIDIA, server included), 3 `gnome-input` (done; keymap forwarding added later, see "Keyboard layouts on GNOME"), 4 `gnome-clipboard` (done), 5 virtual output, keep-awake and wake-from-idle (done), then the `GnomeBackend` wiring (done; `gliff-server` runs on GNOME, on the GPU pipeline where the GPU allows it, otherwise on the CPU pipeline). |
| M4 viewer and hardware matrix | **in progress**: viewer audit and a first run of the real viewer on a GNOME desktop done (no viewer code change needed); the GNOME server side now also passes on a real NVIDIA desktop (RTX 2080 Ti) on both pipelines (the GPU one too, see "M3 step 2b result, part 2"), and so does the two-GPU laptop (see "M4 hardware result: the two-GPU laptop"); scale now follows the viewer on GNOME (see "Scale (HiDPI) on GNOME"); the shortcut prompt is answered (launch from the application grid, see "The shortcut prompt on GNOME"); an Intel-only host now passes too (see "M4 hardware result: Intel thin client"); no AMD-only host is available, and the by-eye check of the viewer waits for its owner to be at a desktop | See "M4 part 1 result" and "M4 hardware result: NVIDIA". |
| M5 vexos integration | not started | Done in a session in the vexos repo, after M4 passes. Sunshine stays until then. |
| M6 sync automation | script and CI edit verified; **the sync workflow has run twice and succeeded** (run 1 by hand on 2026-11-22, run 2 on schedule on 2026-11-23); **both found the fork 0 commits behind upstream, so the "open a draft pull request" step was skipped both times and has never run**; whether the "create pull requests" setting is on cannot be read without credentials | `.github/workflows/upstream-sync.yml` and `scripts/sync-upstream.sh` exist. The script ran against a throwaway clone in every case and, after the push, for real against upstream ("up to date"). `ci.yml` passed on the fork (fmt, clippy, tests in the Arch container) with the added `pipewire clang`. The workflow passed `actionlint` but has not run: it needs the repository setting "Allow GitHub Actions to create and approve pull requests" and a first manual start. See "M6 result". |
| M7 Windows viewer | **done 2026-12-04**: every sub-issue of #1 is closed (see "M7: the rest of the plan"); history: step 0 done (`gliff-proto`, `gliff-transport`, `gliff-sw` build and pass on Windows; the one failing test is fixed, 78 of 78 pass); **step 1 done in part**: the Linux viewer runs under WSLg and connected to a GNOME server (see "M7 step 1 result"); by-eye check done in mirror mode: picture, mouse, typing and the release hotkey work; the Windows-to-remote clipboard and the shortcut grab do not under WSLg (see "M7 step 1 result"; a focus re-offer was tried 2026-11-27 and does not help); **step 2 started 2026-11-27**: the native viewer `crates/vexdesk` works with video, mouse, keyboard, the shortcut grab (Super and Alt+Tab reach the remote), the text clipboard both ways and the remote cursor shape (see "M7 step 2 result"); **non-US keyboard layouts done 2026-11-28 (#3)**, checked by eye on GNOME and Hyprland; **clipboard files and images done 2026-12-01 (#12)**, checked by eye on Windows (see "M7: clipboard files and images"); **reconnect done 2026-12-01 (#11)**, checked by eye on Windows (network unplugged and restored); **4:4:4 decode done 2026-11-28**, checked against a real server (see "M7: 4:4:4 in vexdesk") | |

To check the repo: `scripts/check-local.sh`.


## Milestones

Each milestone has a gate. If a gate fails we stop and report. We don't stack workarounds.

**M0 — Feasibility spike (days). Throwaway code, in `~/Projects/gliff-spike`, not in vexos.**
A small Rust program (zbus + pipewire crates). Run it over SSH on one of your real GNOME vexos hosts, with nobody touching the machine:
- create a RemoteDesktop + ScreenCast session
- `RecordMonitor` and `RecordVirtual`, receive PipeWire frames (shared memory first, then dmabuf)
- inject a key, a pointer move, a scroll
- set the clipboard and read it back
- repeat with the screen **locked**, and with the session on a different GPU brand if you have one

Gate: works with no prompt on current GNOME → continue. Works only through the xdg-desktop-portal route (one approval click per workstation, then remembered) → I come back to you, because that partly reintroduces the "setup per workstation" you dislike, though far lighter than PIN pairing. Works through neither → plan stops.

**M1 — Fork and Nix packaging.**
- You create the fork (`gh repo fork omacom/gliff` is an outward-facing action on your account, so you run it; I will not).
- I clone it locally outside vexos (e.g. `~/Projects/gliff`) and add `flake.nix`, with `packages.default` built from the Cargo workspace and `nixosModules.default` (installs `gliff` and `gliff-server`, sets up the Vulkan/VA-API libraries).
- Build dependencies come from upstream's PKGBUILD: cargo, pkgconf, nasm, a C++ compiler, gtk4 ≥ 4.14, libadwaita ≥ 1.5, libva ≥ 2.20, libdrm, libxkbcommon, mesa, vulkan-loader, wayland.
- Gate: unmodified Gliff builds under Nix. It runs Hyprland → Hyprland between two vexos hosts, using the `gliff-probe all` checks.

**M2 — The seam (no behavior change).**
Extract the `Backend` interface in `gliff-server`: `discover`, `list_outputs`, `create_virtual_output`, `set_mode`, `remove_output`, `keep_awake`, `start_capture`, `start_input`, `start_clipboard`. Move the Hyprland calls behind it with the smallest possible diff. Gate: existing tests and the Hyprland end-to-end script (`scripts/e2e.sh`) still pass.

**M3 — GNOME backend, in this order:**
1. `gnome-ipc`: session discovery (graphical session via `loginctl`, `XDG_RUNTIME_DIR`, D-Bus address), Mutter sessions over zbus.
2. `gnome-capture`: PipeWire stream → the same `CapturedFrame` type. Shared memory first, dmabuf with modifier negotiation second.
3. `gnome-input`: key, pointer, scroll, keymap.
4. `gnome-clipboard`: plug into Gliff's existing clipboard bridge.
5. Virtual output create, resize, remove, keep-awake (idle inhibit instead of Hyprland's screen-power calls).

Gate per step: a probe command (extend `gliff-probe`) proves the step on a real GNOME host, then end to end with the viewer.

**M4 — Viewer on GNOME and hardware matrix.** First read every use of `hypr_*` in `crates/gliff/src` (`grep -rn 'hypr_' crates/gliff crates/gliff-probe`) and add the viewer part of the seam (local keymap detection, GPU/render-node choice) with a GNOME implementation. Then check the GTK4 viewer on a GNOME desktop: keyboard grab, release hotkey, theme. Test AMD, Intel and NVIDIA hosts and the VM role. Test both mirror mode and `--headless` mode.

**M5 — vexos integration (Tier 3 in this repo, after the fork works).**
- Follow the existing `vex-vpn` precedent in `flake.nix`: a flake input for the fork (`inputs.nixpkgs.follows = "nixpkgs"`), plus a module import in the roles table.
- New `modules/gliff.nix` mirroring the feature pattern in `modules/sunshine.nix` (`vexos.features.gliff.enable`, default on, off for vanilla). Imported by the same roles that import Sunshine today: desktop, htpc, server, vanilla. Stateless and headless-server have no Sunshine today, so they stay as they are unless you say otherwise.
- Remove Sunshine and Moonlight **only after** M4 passes on every host type: `modules/sunshine.nix`, its imports in `configuration-{desktop,server,htpc,vanilla}.nix`, `services.sunshine.settings.encoder` in `modules/gpu/{amd,intel,nvidia}.nix`, `pkgs.moonlight-qt` in `modules/desktop-common.nix`, the Moonlight and Sunshine dock favourites in `home-*.nix` and `modules/gnome-htpc.nix`, the sunshine entries in `just/features.just` and `template/features.nix`, and the `uinput` group grant.
- Add the new input to the daily or weekly lock-update workflow, as the vex-vpn input is missing from both today.
- Leave SSH exactly as it is (password login stays on). Add your public key to `authorized_keys` if you want prompt-free logins.

**M7 — Windows viewer (optional, after M5).** Dropping Moonlight also drops the native Windows client, so this needs its own answer.
- The existing viewer cannot be built for Windows as is: it uses GTK4/libadwaita, Vulkan plus VA-API decoding (`gliff-vk`; VA-API is Linux-only) and the `hypr-*` crates.
- The protocol is portable. It is CBOR messages over the stdio of an `ssh` child process (`ssh -T host gliff-server --stdio`), and Windows ships an OpenSSH client. The handshake lets a client ask for plain H.264 4:2:0 (`Single420`), and the CPU decoder `gliff-sw` (OpenH264) is portable.
- Step 1 (an hour): try the existing Linux viewer under WSL2/WSLg with CPU decode (`--video cpu`). Untested; shortcut capture in WSLg may be poor.
- Step 2 if that is not good enough: a native Windows viewer as a new crate reusing `gliff-proto`, `gliff-transport` and `gliff-sw`, with its own window, input capture and clipboard. Start with 4:2:0 video, add the 4:4:4 recombine later. Real work, comparable in size to the GNOME backend.
- Step 0 result (2026-11-24, Windows 11, rustc host `x86_64-pc-windows-msvc`, no extra toolchain beyond what MSVC Rust needs): `cargo check` and `cargo test -p gliff-proto -p gliff-transport -p gliff-sw` pass except one test. `gliff-proto` 25 of 25, `gliff-sw` 21 of 21 (OpenH264 builds from source), `gliff-transport` 31 of 32. The failure, `clipboard::tests::files_are_listed_spooled_and_removed`, is a real bug for a Windows client: `files.rs` `walk` builds each wire path with `rel.join(entry.file_name())` and turns it into a string, which gives `photos\a.txt` on Windows, while the wire format and `safe_relative_path` use `/`. Fix it when the Windows clipboard is built (join the components with `/`); it was left alone because nothing runs this on Windows yet and the file is upstream's. One Windows-only warning: `let mut builder` in `files.rs` is unused outside `cfg(unix)`. The ssh child process, the window, input capture and the Win32 clipboard are untouched by this check.
- Not covered: Windows as the machine being controlled. That would be a different server backend and is out of scope.

**M7 plan: from a command-line viewer to an app (agreed 2026-11-27).** The Linux viewer is about 6,900 lines and `vexdesk` about 2,500, and `vexdesk` has to be started from a terminal. The steps below close that gap. The words used (Machine, Session, Mirror, Private screen) are in `GLOSSARY.md`; the two lasting decisions are `docs/adr/0001-windows-viewer-ui-in-egui-on-our-own-winit-loop.md` and `docs/adr/0002-windows-viewer-lives-in-fork-owned-files.md`.

- **Rules for upstream-owned files.**
  - New code goes only in fork-owned files: `crates/vexdesk/**`, `packaging/windows/` (the WiX source) and `.github/workflows/windows.yml`.
  - An upstream-owned file changes only for a small portability fix in a crate both platforms share (`gliff-proto`, `gliff-transport`, `gliff-sw`). Each fix gets a row in the table under "Rule: keep upstream files in sync-able shape", and is logged there only. No upstream pull request is opened or drafted.
  - No protocol changes, except one backward-compatible field (#126). The keyboard layout goes as XKB text, and passwords go through `SSH_ASKPASS`.
  - Checked 2026-11-27: `main` already holds upstream's latest release (gliff 0.4.3, 2026-11-12), so nothing is waiting to merge. The only upstream code these steps are expected to touch is `crates/gliff-transport/src/clipboard/*` (step 5), which upstream changed a lot in September and October. `Cargo.lock` changes in every step and is regenerated, not merged by hand.
- **UI toolkit: egui, inside our own winit loop** (`egui-winit` and `egui-wgpu`, not `eframe`). The shortcut grab must see Super and Alt+Tab first, and `eframe` owns the event loop. The video becomes a wgpu texture. The window code is rewritten; the video, input and clipboard code stays.
- **Icon:** a placeholder VexDesk monogram, made as an SVG plus a multi-size `.ico` in `crates/vexdesk/assets/`, replaceable at any time. Nothing from upstream's `pkgbuild/gliff.svg` is used.
- **Order and dependencies.** Keyboard and 4:4:4 need no UI and no other step, and are small and visible, so they come first. The shell comes next and everything with a UI waits for it: the installer needs the shell and the icon, reconnect needs the shell (for the "reconnecting" state and the password prompt), and the clipboard's progress bar and cancel need the shell. The clipboard transfers themselves have no dependency and run alongside.
- **Each step goes through the Sol review, as in step 2.**

1. **Keyboard layout.**
   - Send `Hello.keymap` as XKB text written out from what the Windows layout types, or, for US, non-Latin and unreadable layouts, short text that names the layout (for example `pc+ru`). The server's xkbcommon fills in the rest, so the protocol is unchanged.
   - A Windows layout with no entry that cannot be read falls back to US, with one line saying so in the tab.
   - Switching layout in a Session (Win+Space) sends the new one at once with the existing `Keymap` message.
2. **4:4:4.** Offer `Dual420` first and `Single420` second in `ClientCaps.chroma`, and drop the check in `net.rs` that refuses anything but `Single420`. `gliff-sw`'s `Decoder::new(dual, ...)` already recombines the two streams. The server already adapts the stream to the link from the frame acks `vexdesk` sends, so the "adapts to the link" gap is expected to be false; check it on hardware. GPU decode on Windows (D3D11/DXVA) is deferred until the CPU cannot keep up at the resolution in use.
3. **The shell.**
   - No console window, and `vexdesk user@host` still works: it opens that Machine's tab and shows it. Logs go to `%LOCALAPPDATA%\VexDesk\vexdesk.log`; errors show in the tab.
   - An address bar in the tab bar (a start screen until #34). Tabs for every Machine; background tabs keep streaming; hovering a tab shows stop (a running Session) or forget (one that is not). Dragging tabs to reorder them waits.
   - **Changed (wait for a click):** the remembered Machines wait as tabs at launch and connect when one is clicked, as in the Linux viewer; only a Machine named on the command line connects at once. The old `open` and `shown` config keys are ignored and dropped on the next save.
   - ~~Mirror (a named screen, or the default) or Private screen, set per Machine from the Machine's connection options.~~ **Dropped (2026-11-30, issue #10 closed as not planned):** built and checked, then removed. On GNOME a Private screen is an extra monitor beside the real one, and GNOME puts the top bar and dash only on the primary monitor, so it showed only wallpaper; and gliff attaches only to a desktop already running, so it does not help a headless server. `vexdesk` always showed the default Mirror. **Changed (#100):** a right click on a Machine's tab picks which of its screens to mirror, or the default; the choice is kept per Machine in `config.toml` (`[screens]`) and passed as `--output NAME`. A saved screen that is gone falls back to the default with one line in the title. Private screen stays out.
   - Passwords are asked for inside the app: `vexdesk` is its own `SSH_ASKPASS` helper (`SSH_ASKPASS_REQUIRE=force`) in the environment of the `ssh` it starts, so `gliff-transport/src/ssh.rs` stays upstream's. A typed password is kept in memory for that Session so a reconnect does not ask again. It is never written to disk or to Credential Manager, and is gone when the Session is stopped or the app closes.
   - Settings live in `%APPDATA%\VexDesk\config.toml` with the Linux viewer's keys (`machines`). **Added (#96):** `clipboard = false`, set by hand, or `--no-clipboard` turns clipboard sharing off for every Machine, in both directions. Close VexDesk before editing the file: the app rewrites it as it runs. **Added (#97):** `--release-hotkey` (`shift+escape` by default, a chord, `double-<key>` or `none`, as on Linux); a flag only, no `config.toml` key, as on Linux. A bad value is a usage error shown in the window, where Linux warns and turns the hotkey off. Key names are a fixed set (letters, digits, F1-F10, F12, Esc, Tab, Space, Enter, arrows, Home/End/PageUp/PageDown, Insert/Delete and punctuation names), not every GDK name; F11 is the fullscreen key and is refused. A held key repeating is not a second tap of the release hotkey, but it is sent to the Machine as new presses (the server's `client-repeat` feature); modifiers and Caps Lock are sent once. Keys are physical positions (US names), so `z` is the key labelled Y on a German keyboard; the hint spells names its own way (`Ctrl+Alt+Q`, `Pageup`).
   - Local clipboard changes are offered only to the Machine on screen, as upstream does since `98000f3`.
   - Colours follow the system light or dark setting.
4. **Installer.** Needs the shell and the icon.
   - A per-user, unsigned MSI built with WiX in CI, installing to `%LOCALAPPDATA%\Programs\VexDesk`, with no admin prompt. It adds a Start menu shortcut, a desktop shortcut and an Apps & Features uninstall entry. Being unsigned, it shows the SmartScreen "unknown publisher" warning on first install.
   - **Changed (#64):** per-machine after 0.3.0, to `C:\Program Files\VexDesk` with one admin prompt, so the MSI can add an opt-in Defender exclusion for the install folder (a checkbox, or `DEFENDER_EXCLUSION=1` on a silent install). The exe is not signed and will not be, and Defender's ML detection can quarantine it. Uninstalling removes the exclusion; a major upgrade keeps it.
   - winget's portable type cannot make shortcuts, so winget installs the MSI from a manifest of type `wix`. `scripts/winget-install.ps1` removes the portable package once, then installs the MSI.
   - `windows.yml` builds the MSI on a `win-v*` tag next to the zip.
5. **Reconnect.** Needs the shell. A dropped link brings the Session back by itself, with the same retries as the Linux viewer; after that the tab says "Disconnected" and a click tries again. It uses the password kept in memory, and asks again only if that fails. **Built (#11):** 5 tries 1.5 s apart, also when the first connect fails, as in the Linux viewer. No `RequestKeyframe` is sent: each reconnect starts a fresh `gliff-server`, which opens with a keyframe. Checked by eye on Windows 2026-12-01: unplugging the network and restoring it brings the Session back without a password prompt; after 5 tries the tab says Disconnected and a click connects.
6. **Clipboard: files and images.** The transfers use upstream's engine in `gliff-transport/src/clipboard/` and need no UI. The progress bar and cancel need the shell. The `walk` path fix and the unused-`mut` fix from step 0 are already carried in `files.rs`. A change to upstream-owned clipboard code follows the rules above.

**M6 — Sync automation.** The weekly upstream-merge CI job and the "needs GNOME mirror" label, described in "How we keep it in sync with upstream" in the log.

## Rule: keep upstream files in sync-able shape

This fork merges omacom's `main` regularly, so our features must not make that merge harder.

- New code goes in new crates and new files (`gliff-backend`, `gnome-*`, `hypr_backend.rs`, `backend.rs`, `nix/`, `flake.nix`, `docs/gnome-backend.md`).
- An upstream-owned file is edited only when there is no other way, with the smallest change that works (one line where possible). No reformatting, renaming or tidying of upstream code. Upstream docs (`docs/architecture.md`, ...) and `README.md` are not edited; the fork's README is `.github/README.md`, which GitHub shows in place of the root one, and GNOME documentation goes in `docs/gnome-backend.md`.
- Every upstream-owned file we edit is listed here with the reason. A new entry needs a reason too.
- `Cargo.lock` is generated: after a merge, regenerate it instead of hand-merging.
- To see the footprint at any time: `git diff --name-status upstream/main` (`M` rows are upstream files we changed).

Upstream files edited so far:

| File | Change | Why |
|---|---|---|
| `crates/gliff-server/src/session.rs` | calls go through the `Backend` trait | the seam (M2); the one large edit |
| `crates/gliff-server/src/session.rs` | a four-line `let cfg = Config { capture: backend.forced_capture_mode()..., ..cfg }` after the backend is found (approved 2026-11-18, additive only) | GNOME's backend can force a capture mode (`forced_capture_mode`); it did until dmabuf capture existed (M3 step 2b, part 2) and now returns none, so the lines stay but do nothing |
| `crates/gliff-server/src/session.rs` | `HelloAck.outputs` is built by `backend::hello_outputs` from every screen, not the served one alone, and `--output NAME` no longer matches a disabled screen (approved 2026-12-10, #100; no wire change) | `vexdesk` offers the host's screens to mirror |
| `crates/gliff-server/src/session.rs` | upstream's headless mode re-set goes through `backend.set_mode`, only when `backend.loses_mode_on_reload()` (approved 2026-12-29, #138) | Hyprland drops the mode on reload; on GNOME `set_mode` can block the session |
| `crates/gliff-server/src/clipboard.rs` | `Box<dyn ClipboardControl>` instead of `Clipboard` | the seam (M2) |
| `crates/gliff-server/src/main.rs` | two `mod` lines | register our new modules |
| `Cargo.toml`, `crates/gliff-server/Cargo.toml` | member, dependency lines (one member line per new crate: `gliff-backend`, `gnome-ipc`, `gnome-capture`, `gnome-input`, `gnome-clipboard`, `gnome-backend`; the `gnome-backend` dependency line in `gliff-server`) | register our new crates |
| `crates/hypr-capture/src/lib.rs` | two added lines: `mod external;` and `pub use external::FrameSource;` (approved 2026-11-17, additive only) | `CapturedFrame` and `CaptureBuffer` have private fields, so a GNOME frame can only be built inside this crate. The constructors live in the new file `external.rs`, a child module that can see those fields; no existing line changed. |
| `crates/hypr-capture/src/lib.rs` | one more variant `Backing::External` of the private enum, a constant, and its arm in `with_mapped` and in `read_bgra` (7 lines; approved 2026-11-19, additive only) | a dmabuf that PipeWire owns has no GBM object and no memfd; the GPU imports it from `DmabufInfo`, the CPU cannot read it. Its constructor `CaptureBuffer::from_dmabuf` is in `external.rs`. |
| `crates/gliff-vk/src/device.rs` | one new public function `Gpu::dmabuf_modifiers` (about 40 lines, nothing else touched; approved 2026-11-19) | PipeWire's producer picks the modifier, so the consumer must offer the list Vulkan can import; `modifier_properties` is crate-private |
| `.github/actions/setup/action.yml` | two words added to the pacman package list: `pipewire clang` (approved 2026-11-19, additive only) | CI builds in an Arch container; `gnome-capture` needs libpipewire, and its bindgen needs clang, so CI could not compile the workspace without them |
| `crates/gliff-transport/src/clipboard/files.rs` | `walk` joins path components with `/` instead of `Path::to_str`; one `cfg_attr` for an unused `mut` on non-unix (2026-11-25; Sol round 1 approved) | on Windows the wire path came out as `photos\a.txt`, while the wire format uses `/`; found by M7 step 0 |
| `crates/gliff-proto/src/msg.rs`, `crates/gliff-proto/src/clipboard.rs` | `ClipboardAbort` gains an optional `#[n(1)] cancelled`; new `ClipboardMsg::Cancel` maps to an Abort with it set (approved 2026-12-11, #126) | the Machine can tell a cancelled paste from a cut-off one; older peers read a plain Abort |
| `crates/gliff-transport/src/clipboard/mod.rs`, `progress.rs` | `TransferError::Cancelled`, `cancel_serving`, `refuse_cancelled`; a Cancelled fetch ends as `State::Cancelled` (approved 2026-12-11, #126) | same |
| `crates/gliff-probe/src/main.rs` | the new field in one struct literal (approved 2026-12-11, #126) | compile fallout |
| `crates/gliff-server/src/notify.rs` | on `gnome-shell`, a shown paste's notification is not updated until it ends (approved 2026-12-11, #122) | GNOME shows every replaced notification as a new banner with sound |
| `Cargo.lock` | generated | follows the lines above |

Still to come, and the places most likely to need an upstream edit: the viewer (`crates/gliff/src/keymap.rs`, `net.rs`, `paintable.rs`, M4) and `gliff-probe` (M3 probes go in a new binary or module first).
