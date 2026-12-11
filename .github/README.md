<div align="center">

# VexDesk

**Sharp, fast remote desktop over plain ssh, for Linux and Windows.**

[![CI](https://github.com/VictoryTek/vexdesk/actions/workflows/ci.yml/badge.svg)](https://github.com/VictoryTek/vexdesk/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/VictoryTek/vexdesk?label=windows&sort=semver)](https://github.com/VictoryTek/vexdesk/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](../LICENSE)

![VexDesk showing a terminal on a remote machine](assets/screenshot.png)

</div>

VexDesk shows another machine's desktop in a window on yours. The only thing
between the two is ssh: no open ports, no accounts, no relay server.

It is a fork of [**gliff**](https://github.com/omacom/gliff), a remote
desktop built for Hyprland. VexDesk takes it further: it can serve a **GNOME**
desktop, and it adds a native **Windows** viewer.

## Highlights

- **Crisp text.** Full-resolution colour (4:4:4) H.264, so coloured text
  doesn't blur. Hardware encode and decode on both ends, CPU fallback
  everywhere else.
- **Just ssh.** Log in with a key, an agent, or a password.
- **Shared clipboard** both ways: text, images and files.
- **Your keyboard layout**, not the remote's.
- **Adapts to the link**: drops frame rate before sharpness, and reconnects
  when the link drops.
- **Tabs**: one per machine; switching between live connections is instant.

## What runs where

| | Linux | Windows |
|---|---|---|
| **Viewer** (your machine) | `gliff`, on Hyprland | `vexdesk`, Windows 10 / 11 |
| **Server** (remote machine) | `gliff-server`, on Hyprland or GNOME | — |

The Linux programs keep gliff's names so upstream changes merge cleanly.
GNOME support is in progress; see [docs/gnome-backend.md](../docs/gnome-backend.md).

## Install

Install the server on the remote machine and a viewer on yours.

### Windows viewer

Download `vexdesk-<version>-x86_64-windows.msi` from the
[latest release](https://github.com/VictoryTek/vexdesk/releases/latest) and
run it. It installs to `C:\Program Files\VexDesk` and asks once for admin
rights.

> **The Windows viewer is not signed, and won't be.** Microsoft Defender may
> flag `vexdesk.exe` as a trojan (a false positive) and quarantine it right
> after install. To keep it, exclude the install folder from Defender, either:
>
> - **at install:** tick *Add a Defender exclusion for the install folder*
>   in the installer (off by default), or pass `DEFENDER_EXCLUSION=1` to a
>   silent install from an elevated terminal
>   (`msiexec /i vexdesk-<version>-x86_64-windows.msi /qn DEFENDER_EXCLUSION=1`); or
> - **by hand:** Windows Security → Virus & threat protection → Manage
>   settings → Exclusions → Add an exclusion → Folder →
>   `C:\Program Files\VexDesk`.
>
> The exclusion covers that folder only; uninstalling VexDesk removes it,
> whichever way it was added. Where
> Defender's settings are managed or locked, the installer's checkbox has no
> effect: add the exclusion by hand or ask your administrator.
>
> SmartScreen also warns on first run: choose **More info** → **Run anyway**.

Upgrading from 0.3.0 or earlier (installed per user): uninstall that first
in Settings → Apps, or the old copy stays beside the new one.

Needs the Windows OpenSSH client, which ships with Windows 10 and 11.

**Updates.** On launch VexDesk asks GitHub whether a newer release exists. If
one does, an **Update to x.y.z** button appears in the tab bar: it downloads
the installer, checks it against the release's SHA-256, closes VexDesk,
installs (one admin prompt) and opens it again with your tabs. Command line
options of that run, such as `--ssh-arg`, are not carried over, except
`--no-clipboard`. A copy run
from the zip gets the release page instead. To turn the check off, add
`check_updates = false` to `%APPDATA%\VexDesk\config.toml`. Version 0.5.0
and earlier cannot update themselves: install the next one by hand.

### NixOS

Add the flake and enable the module. It installs `gliff` and `gliff-server`
and turns on the GPU video drivers.

```nix
# flake.nix
inputs.vexdesk.url = "github:VictoryTek/vexdesk";

# configuration.nix
imports = [ inputs.vexdesk.nixosModules.default ];
programs.gliff.enable = true;
```

### Arch

```sh
git clone https://github.com/VictoryTek/vexdesk.git
cd vexdesk
bin/install
```

### From source

See [docs/development.md](../docs/development.md).

## Use

```sh
gliff user@host        # Linux
vexdesk user@host      # Windows
```

Or open **VexDesk** from your app launcher and type `user@host` in the
address bar.

While the pointer is over the remote screen, all your keys go to it.
Press **Shift+Esc** to take your keyboard back.

For a private, resizable screen on a Hyprland remote: `gliff --headless user@host`.
Run `gliff --help` for every option.

## Troubleshooting

Run `gliff-probe all` on each machine: it checks the compositor, the GPU
drivers and both video paths, and prints PASS or FAIL for each. For more,
see [docs/hardware-quirks.md](../docs/hardware-quirks.md).

## Credits

VexDesk exists because of [**gliff**](https://github.com/omacom/gliff) by
Kevin McConnell. Its design (ssh as the only transport, sharp 4:4:4 video
on everyday GPU hardware) is what inspired this fork. I wanted that experience on more of the machines I use,
so VexDesk carries it to GNOME and Windows, and keeps merging gliff's work.
Thank you to Kevin and the gliff contributors.

How it works: [docs/architecture.md](../docs/architecture.md).

## License

MIT, like gliff. See [LICENSE](../LICENSE) and [NOTICE](../NOTICE).
