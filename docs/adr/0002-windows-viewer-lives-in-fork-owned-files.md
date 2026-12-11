# The Windows viewer lives in fork-owned files and needs no protocol change

VexDesk syncs with `omacom/gliff`, so every edit to an upstream-owned file can conflict on a later merge. The Windows viewer's code therefore goes only in fork-owned places: `crates/vexdesk/`, `packaging/windows/` and `.github/workflows/windows.yml`. An upstream-owned file changes only for a small portability fix in a crate both platforms share (`gliff-proto`, `gliff-transport`, `gliff-sw`). Each such fix is logged in the PLAN.md table of patches to upstream files, and only there. No upstream pull request is opened or drafted.

## Consequences

- One approved exception outside the shared crates: `gliff-server` fills the existing `HelloAck.outputs` with every screen, so `vexdesk` can offer them (#100). The wire format is unchanged.
- No protocol changes, apart from the #126 exception below. The keyboard layout is sent as XKB text: the symbols Windows gives for each typing key, over includes (US, AltGr) which the server's xkbcommon completes from its own XKB data. A layout that cannot be read is only named (for example `pc+de`). A new layout-name field in `Hello` would have touched `gliff-proto` and both servers.
- ssh passwords are asked for inside the app by making `vexdesk` its own `SSH_ASKPASS` helper, set in the environment of the `ssh` it starts, so `gliff-transport/src/ssh.rs` stays as upstream wrote it.
- One approved wire exception (#126): `ClipboardAbort` has an optional `cancelled` field, set when the user presses Cancel in `vexdesk` during a paste to the Machine, so the Machine reports it as cancelled, not failed. It follows the compatibility rules in `gliff-proto/src/msg.rs`: an older peer ignores the field and reads a plain abort.
