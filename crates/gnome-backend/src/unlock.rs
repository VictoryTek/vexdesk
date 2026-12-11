//! Unlock a locked screen before serving it, and leave a watcher behind that
//! locks it again when this server is gone.
//!
//! The SSH login is the authentication; nothing more is asked. The watcher is
//! a transient unit of the user's systemd, so it outlives the ssh login and a
//! server that crashes or is killed. Without one the screen stays locked.

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use gnome_ipc::lock::{self, Hold, Logind, Registry};
use gnome_ipc::GraphicalSession;

/// The watcher's binary, installed beside `gliff-server`.
const WATCHER: &str = "gliff-gnome-relock";

/// How long the desktop gets to leave its lock screen.
const UNLOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// Unlock the desktop's screen if it is locked, for as long as this process
/// runs. `GLIFF_GNOME_UNLOCK=0` switches it off.
///
/// Anything that fails before the screen is unlocked only leaves it as it
/// was; the error is for a screen that was asked to unlock and did not.
pub fn prepare(desktop: &GraphicalSession) -> Result<()> {
    let setting = std::env::var("GLIFF_GNOME_UNLOCK").ok();
    if !lock::enabled(setting.as_deref()) || !behind_a_login(std::env::args_os()) {
        return Ok(());
    }
    let (logind, hold) = match hold(desktop) {
        Ok(held) => held,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "a locked screen cannot be unlocked");
            return Ok(());
        }
    };
    if hold != Hold::Unlock {
        return Ok(());
    }
    tracing::info!(session = %desktop.id, "the screen is locked; unlocking it");
    logind.unlock(&desktop.id)?;
    let conn = gnome_ipc::mutter::connect(&desktop.bus_address)?;
    logind.wait_unlocked(&desktop.id, &conn, UNLOCK_TIMEOUT)
}

/// Whether the client had to log in to reach this server, which is what
/// stands in for the screen's password. `--listen` takes anyone.
fn behind_a_login(args: impl IntoIterator<Item = OsString>) -> bool {
    !args.into_iter().any(|arg| {
        let arg = arg.to_string_lossy();
        arg == "--listen" || arg.starts_with("--listen=")
    })
}

/// Decide what this server does about the lock and, if it needs the screen
/// unlocked, register it and start its watcher.
fn hold(desktop: &GraphicalSession) -> Result<(Logind, Hold)> {
    let logind = Logind::connect()?;
    let dir = desktop.runtime_dir.join("gliff/unlock");
    let registry = Registry::at(&dir);
    // Until our watcher runs, no other watcher may count us and then not lock.
    let _exclusive = registry.exclusive().context("lock the unlock registry")?;
    let hold = lock::decide(
        logind.is_locked(&desktop.id)?,
        registry.live_count(lock::is_running)?,
    );
    if hold == Hold::Nothing {
        return Ok((logind, hold));
    }
    let pid = std::process::id();
    let start = lock::start_time(pid).context("read our own start time")?;
    registry
        .add(pid, start)
        .context("register for the unlock")?;
    if let Err(e) = start_watcher(desktop, pid, start, &dir) {
        let _ = registry.remove(pid);
        return Err(e);
    }
    Ok((logind, hold))
}

fn start_watcher(desktop: &GraphicalSession, pid: u32, start: u64, registry: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("find our own binary")?;
    let bin_dir = exe.parent().context("our binary has no directory")?;
    if !bin_dir.join(WATCHER).is_file() {
        bail!("{WATCHER} is not beside {}", exe.display());
    }
    let out = Command::new("systemd-run")
        .args(relock_command(bin_dir, pid, start, &desktop.id, registry))
        .env("XDG_RUNTIME_DIR", &desktop.runtime_dir)
        .env("DBUS_SESSION_BUS_ADDRESS", &desktop.bus_address)
        // stdout is the protocol.
        .output()
        .context("run systemd-run")?;
    if !out.status.success() {
        bail!(
            "systemd-run: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// The `systemd-run` arguments that start the watcher for server `pid`.
fn relock_command(
    bin_dir: &Path,
    pid: u32,
    start: u64,
    session: &str,
    registry: &Path,
) -> Vec<OsString> {
    let unit = format!("--unit=gliff-relock-{pid}-{start}");
    let mut args: Vec<OsString> = [
        "--user",
        "--quiet",
        "--collect",
        "--service-type=exec",
        &unit,
        "--",
    ]
    .map(OsString::from)
    .into();
    args.push(bin_dir.join(WATCHER).into());
    args.extend([pid.to_string(), start.to_string(), session.to_string()].map(OsString::from));
    args.push(registry.into());
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_server_behind_a_login_unlocks() {
        let behind = |args: &[&str]| behind_a_login(args.iter().map(OsString::from));
        // ssh starts it with --stdio, which is also what no transport means.
        assert!(behind(&["gliff-server", "--stdio"]));
        assert!(behind(&["gliff-server"]));
        assert!(behind(&["gliff-server", "--output", "DP-1"]));
        // A development listener asks nobody who they are.
        assert!(!behind(&["gliff-server", "--listen", "127.0.0.1:9000"]));
        assert!(!behind(&["gliff-server", "--listen=127.0.0.1:9000"]));
    }

    #[test]
    fn the_watcher_is_a_user_unit_of_its_own() {
        let args = relock_command(
            Path::new("/opt/gliff/bin"),
            77,
            4242,
            "2",
            Path::new("/run/user/1000/gliff/unlock"),
        );
        assert_eq!(
            args,
            [
                "--user",
                "--quiet",
                "--collect",
                "--service-type=exec",
                "--unit=gliff-relock-77-4242",
                "--",
                "/opt/gliff/bin/gliff-gnome-relock",
                "77",
                "4242",
                "2",
                "/run/user/1000/gliff/unlock",
            ]
            .map(OsString::from)
        );
    }
}
