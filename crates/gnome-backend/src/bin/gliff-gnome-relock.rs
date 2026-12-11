//! Lock the screen again once the server that unlocked it is gone, however it
//! went. `gliff-server` starts this as a user unit of its own:
//! `gliff-gnome-relock <server pid> <its start time> <logind session> <registry>`.

#![forbid(unsafe_code)]

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use gnome_ipc::lock::{self, Logind, Registry};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [pid, start, session, registry] = args.as_slice() else {
        anyhow::bail!("usage: gliff-gnome-relock PID START SESSION REGISTRY");
    };
    let pid: u32 = pid.parse().context("PID")?;
    let start: u64 = start.parse().context("START")?;

    while lock::is_running(pid, start) {
        std::thread::sleep(Duration::from_millis(500));
    }

    let registry = Registry::at(Path::new(registry));
    // When the others cannot be counted, locking is the safe side.
    let left = registry
        .remove(pid)
        .and_then(|()| registry.live_count(lock::is_running))
        .unwrap_or_else(|e| {
            eprintln!("cannot read the unlock registry: {e}");
            0
        });
    if lock::should_lock(left) {
        Logind::connect()?.lock(session)?;
    }
    Ok(())
}
