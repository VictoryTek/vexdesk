# VexDesk

[![CI](https://github.com/VictoryTek/vexdesk/actions/workflows/ci.yml/badge.svg)](https://github.com/VictoryTek/vexdesk/actions/workflows/ci.yml)

VexDesk is a remote desktop for Linux and Windows. It shows the desktop
session of another machine in a window on yours, and all it needs between the
two is ssh: no open ports, no accounts, no relay.

VexDesk is a fork of [gliff](https://github.com/omacom/gliff) by Kevin
McConnell. It adds a GNOME (Mutter) backend for the remote machine and a
native Windows viewer, `vexdesk`, and keeps merging gliff's changes. So that
those merges stay clean, the Linux programs keep gliff's names: the viewer is
`gliff`, the remote side `gliff-server`, and the checker `gliff-probe`.

> **GNOME support is in this fork.** The remote machine can also run a
> GNOME (Mutter) session, not only Hyprland. It is work in progress; see
> [docs/gnome-backend.md](../docs/gnome-backend.md) for what works so far.

Text stays sharp. Most remote desktops send video with halved colour
resolution, which blurs coloured text; VexDesk sends full-resolution colour
(4:4:4) through the H.264 hardware every GPU has. Video runs on the GPU at
both ends, and falls back to the CPU on machines where it cannot.

![A VexDesk window showing a terminal on a remote machine](assets/screenshot.png)

## What you get

- Mirror any screen of the remote machine, or get a private screen that
  exists only for your session and follows the size of your window.
- Your keyboard layout, not the remote's: keys map the same on both ends.
- A shared clipboard in both directions: text, images, and copied files.
- Quality that adapts to the link, giving up frame rate before sharpness.
- Reconnection when the link drops.
- A window that follows your Omarchy theme.

## Requirements

- On the remote machine: a running Hyprland session, or a GNOME session
  (in progress).
- On your machine: Hyprland, or Windows 10 or 11 for the Windows viewer.
- ssh access from your machine to the remote one.
- For GPU video: an AMD or Intel GPU with its Vulkan and VA-API drivers
  (on Arch, `vulkan-radeon` and `mesa` for AMD, or `vulkan-intel` and
  `intel-media-driver` for Intel). Without them, and on NVIDIA, VexDesk uses
  the CPU and needs nothing extra.

## Install

Install VexDesk on both machines: your machine runs the viewer (`gliff` on
Linux, `vexdesk` on Windows), the remote one runs `gliff-server`. The remote
machine runs Linux.

**Arch**: build and install the package from this repository:

```
git clone https://github.com/VictoryTek/vexdesk.git
cd vexdesk
bin/install
```

This uses the current checkout. (Upstream gliff's package in the Omarchy
Package Repository is gliff itself, without this fork's GNOME backend.)

**NixOS**: add this repository as a flake input and enable the module, which
installs `gliff` and `gliff-server` and turns on the GPU drivers:

```nix
inputs.vexdesk.url = "github:VictoryTek/vexdesk";
# in your configuration:
imports = [ inputs.vexdesk.nixosModules.default ];
programs.gliff.enable = true;
```

Then open **VexDesk** from the app launcher, or run `gliff` in a terminal.

To build from source, see [docs/development.md](../docs/development.md).

### Windows viewer

`vexdesk` is a native Windows viewer for a `gliff-server` remote (tested
against GNOME):
video, mouse, keyboard, clipboard (text, pictures and files) and cursor.
Super and Alt+Tab go to the remote; Shift+Esc gives the keyboard back to
Windows and a click takes it again. It needs the Windows OpenSSH client (built into Windows 10 and 11).
It logs in with an ssh key or agent, or asks for the password in a dialog,
and types with your Windows keyboard layout. With no address it
opens with the address bar in the tab bar, as on Linux; `vexdesk user@host` opens that
Machine's tab, in the window already open if the app runs. Errors show in
the tab, the Machines are kept in
`%APPDATA%\VexDesk\config.toml` (the Linux viewer's format), and the log is
`%LOCALAPPDATA%\VexDesk\vexdesk.log`.

To install it, download `vexdesk-<version>-x86_64-windows.msi` from the
[latest `win-v*` release](https://github.com/VictoryTek/vexdesk/releases) and
run it. It installs for your user only, to `%LOCALAPPDATA%\Programs\VexDesk`,
with no admin prompt, and adds Start menu and desktop shortcuts; uninstall it
from Apps & Features (Settings, Apps). The MSI is not signed, so on first
install SmartScreen warns of an unknown publisher: choose "More info", then
"Run anyway".

Pushing a tag `win-v<version>` (say `win-v0.1.0`) builds and publishes the
MSI and `vexdesk-<version>-x86_64-windows.zip`. These tags are the viewer's own and
leave `Cargo.toml` and upstream's `v*` tags alone. To install and upgrade the
MSI with winget instead, run this in the checkout, in PowerShell:

```
winget settings --enable LocalManifestFiles    # once, in an elevated terminal
.\scripts\winget-install.ps1                   # the latest release; run again to upgrade
```

SmartScreen warns as above each time winget runs the MSI. If an earlier
version of the script installed the portable zip (the `vexdesk` command), the
script uninstalls it first, so one copy is left.

Or build it from source: `cargo run --release -p vexdesk -- user@host`.

## Use

On Linux, the viewer is `gliff`:

```
gliff user@host
```

This mirrors the screen that has focus on the remote machine. To pick a
screen, or to get a private one:

```
gliff --output DP-1 user@host   # mirror a named remote screen
gliff --headless user@host      # a private remote screen, sized and
                                # scaled to this window
```

A mirrored screen keeps its own size and is fitted into the window. A private
screen follows the window as you resize it, and is removed when you
disconnect.

Every machine you connect to gets a tab in the title bar. Click a tab to
connect to that machine, or to switch to it: each connection keeps running
while you look at another, so switching is instant. Hover a tab for its
button: a stop square disconnects a running machine, and an X forgets one
that is not running. Drag the tabs to reorder them. The + after the tabs
opens the address bar; type `user@host` and press Enter to add a machine.
A bare `gliff` opens the window with a tab for each machine you have used,
and connects again to the ones that were connected when you closed it; with
no machines yet, it opens with the address bar ready.

**Keyboard.** While the pointer is over the picture, everything you type goes
to the remote machine, window-manager shortcuts included; move the pointer
off it to get your own back. Press `Shift+Esc` to get your shortcuts back
without moving the pointer. `--release-hotkey` changes that key (`ctrl+alt+q`,
`double-escape`, or `none`).

**Clipboard.** Copy on one machine and paste on the other. A copy announces
only its types, and the contents are sent when the other side asks for them,
normally when you paste. A paste that takes more than a second shows its
progress with a cancel button. Pasted files are kept in `~/.cache/gliff/clipboard`.

What you copy locally is offered only to the machine in the tab you are
looking at. Switching tabs withdraws it from the old machine and offers your
current clipboard to the new one.

Clipboard sharing trusts the host you are looking at: it can request the
advertised clipboard contents without a local paste. Use `gliff --no-clipboard`
to disable sharing in both directions when connecting to an untrusted host.
Local selections marked `x-kde-passwordManagerHint` are not shared.

Changing the clipboard cancels unfinished pastes from this machine to the
remote host. Wait for a file paste to finish before copying something else. Switching
tabs also cancels unfinished pastes to the tab you leave.

**Slow links.** VexDesk measures the link and lowers the frame rate, then the
colour detail, then the resolution, and raises them again when there is
room. Two flags change the video, and you pass them to the server through
`--server-bin`: `--low-bandwidth` sends 4:2:0 colour from the start, and
`--full-chroma` keeps 4:4:4 on a server that encodes on the CPU.

```
gliff --server-bin 'gliff-server --low-bandwidth' user@host
```

## If something does not work

- Run `gliff-probe all` on each machine. It checks the compositor, the GPU
  drivers and both video paths, and prints PASS or FAIL for each.
- If ssh cannot find `gliff-server`, give its path:
  `gliff --server-bin /path/to/gliff-server user@host`.
- The server needs the remote user's running desktop session, which it
  finds under `XDG_RUNTIME_DIR`, or `/run/user/<uid>` when ssh does not set
  it. If the session is elsewhere, set it through
  `--server-bin 'env XDG_RUNTIME_DIR=/path gliff-server'`.
- To rule out a driver problem, force the CPU on your end with
  `gliff --video cpu user@host`.
- If the window connects but stays black, the remote GPU may allocate
  capture buffers it never fills (a VM's virtio-gpu with virgl, or a GPU the
  compositor does not render on). Have the compositor read the frames back
  instead: `gliff --server-bin 'gliff-server --capture shm' user@host`.
  The server then encodes on the CPU.
- Screens wider than 4096 pixels are streamed at a reduced size and scaled
  back up.

## More

- [docs/architecture.md](../docs/architecture.md): how it works, the design
  choices, measurements, and what is not built yet.
- [docs/hardware-quirks.md](../docs/hardware-quirks.md): what each GPU driver
  and Hyprland do, and what is tested where.
- [docs/gnome-backend.md](../docs/gnome-backend.md): the GNOME backend.
- [docs/development.md](../docs/development.md): building, running on one
  machine, and the tests.

VexDesk, like gliff, is released under the MIT license.
