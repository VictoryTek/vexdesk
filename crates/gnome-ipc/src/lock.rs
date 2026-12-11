//! The screen lock: logind's calls, and the bookkeeping that decides when a
//! screen gliff unlocked is locked again.
//!
//! A locked GNOME screen refuses remote-desktop sessions, so the server
//! unlocks it through logind (the session's owner may) before it starts. A
//! watcher outside the server locks it again when the server is gone. Several
//! servers can serve one host, so each one that needs the screen unlocked
//! is entered in a [`Registry`], and only the last to go locks it. Both ends
//! hold [`Registry::exclusive`] while they read the lock and change it.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use zbus::blocking::{proxy::Builder, Connection, Proxy};
use zbus::proxy::CacheProperties;
use zbus::zvariant::OwnedObjectPath;

const LOGIND: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const SESSION: &str = "org.freedesktop.login1.Session";

/// What a server does about the screen lock when it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    /// gliff did not unlock the screen and need not: leave it alone.
    Nothing,
    /// Another server unlocked it: keep it unlocked until this one ends too.
    Join,
    /// It is locked: unlock it, and lock it again afterwards.
    Unlock,
}

pub fn decide(locked: bool, holders: usize) -> Hold {
    match (locked, holders) {
        (true, _) => Hold::Unlock,
        (false, 0) => Hold::Nothing,
        (false, _) => Hold::Join,
    }
}

/// Whether the screen is locked when a holder goes.
pub fn should_lock(live_holders_left: usize) -> bool {
    live_holders_left == 0
}

/// `GLIFF_GNOME_UNLOCK`: on unless it says otherwise.
pub fn enabled(setting: Option<&str>) -> bool {
    !matches!(
        setting.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "no" | "off")
    )
}

/// The start time of a running process from its `/proc/<pid>/stat`; `None`
/// for one that has exited and is only waiting to be reaped. With the pid it
/// names one process, however often the pid is used again.
pub fn parse_start_time(stat: &str) -> Option<u64> {
    // The command name, in parentheses, may itself hold spaces and ")".
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let state = fields.next()?;
    if matches!(state, "Z" | "X") {
        return None;
    }
    // The state is field 3 of the file, the start time field 22.
    fields.nth(18)?.parse().ok()
}

/// The start time of `pid`, if it is running.
pub fn start_time(pid: u32) -> Option<u64> {
    parse_start_time(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// Whether the process `pid` that started at `start` is still running.
pub fn is_running(pid: u32, start: u64) -> bool {
    start_time(pid) == Some(start)
}

/// The servers that keep the screen unlocked: an empty file per server, named
/// `<pid>-<start time>`.
pub struct Registry {
    dir: PathBuf,
}

impl Registry {
    pub fn at(dir: &Path) -> Self {
        Self { dir: dir.into() }
    }

    /// Wait for the other servers and watchers to be done with the lock; it
    /// is ours until the file is dropped, or this process dies.
    pub fn exclusive(&self) -> io::Result<std::fs::File> {
        std::fs::create_dir_all(&self.dir)?;
        let file = std::fs::File::create(self.dir.join(".lock"))?;
        rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)?;
        Ok(file)
    }

    fn entry(&self, pid: u32, start: u64) -> PathBuf {
        self.dir.join(format!("{pid}-{start}"))
    }

    pub fn add(&self, pid: u32, start: u64) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        std::fs::File::create(self.entry(pid, start))?;
        Ok(())
    }

    pub fn remove(&self, pid: u32, start: u64) -> io::Result<()> {
        match std::fs::remove_file(self.entry(pid, start)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// How many servers are registered, running or not. One that has gone and
    /// is still here has a watcher that has yet to lock the screen.
    pub fn holders(&self) -> io::Result<usize> {
        Ok(self.entries()?.len())
    }

    fn entries(&self) -> io::Result<Vec<(u32, u64)>> {
        let files = match std::fs::read_dir(&self.dir) {
            Ok(files) => files,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut entries = Vec::new();
        for file in files {
            // Any other name is not a server: the lock file.
            let entry = file?.file_name().to_str().and_then(|name| {
                let (pid, start) = name.split_once('-')?;
                Some((pid.parse().ok()?, start.parse().ok()?))
            });
            entries.extend(entry);
        }
        Ok(entries)
    }

    /// How many registered servers are running. The others are removed, so
    /// only a watcher, which locks when none are left, may ask.
    pub fn live_count(&self, is_live: impl Fn(u32, u64) -> bool) -> io::Result<usize> {
        let mut live = 0;
        for (pid, start) in self.entries()? {
            if is_live(pid, start) {
                live += 1;
            } else {
                self.remove(pid, start)?;
            }
        }
        Ok(live)
    }
}

/// logind, on the system bus.
pub struct Logind {
    conn: Connection,
}

impl Logind {
    pub fn connect() -> Result<Self> {
        Ok(Self {
            conn: Connection::system().context("connect to the system bus")?,
        })
    }

    fn manager(&self) -> Result<Proxy<'_>> {
        Ok(Proxy::new(&self.conn, LOGIND, MANAGER_PATH, MANAGER)?)
    }

    /// Whether the desktop says the session's screen is locked.
    pub fn is_locked(&self, session: &str) -> Result<bool> {
        let path: OwnedObjectPath = self
            .manager()?
            .call("GetSession", &(session,))
            .context("logind GetSession")?;
        let proxy: Proxy = Builder::new(&self.conn)
            .destination(LOGIND)?
            .path(path)?
            .interface(SESSION)?
            .cache_properties(CacheProperties::No)
            .build()?;
        proxy
            .get_property("LockedHint")
            .context("logind LockedHint")
    }

    pub fn unlock(&self, session: &str) -> Result<()> {
        self.manager()?
            .call::<_, _, ()>("UnlockSession", &(session,))
            .context("logind UnlockSession")
    }

    pub fn lock(&self, session: &str) -> Result<()> {
        self.manager()?
            .call::<_, _, ()>("LockSession", &(session,))
            .context("logind LockSession")
    }

    /// Wait until the desktop says it has locked, so that whoever looks next
    /// sees it.
    pub fn wait_locked(&self, session: &str, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        while !self.is_locked(session)? {
            if Instant::now() >= deadline {
                bail!("the screen did not lock within {timeout:?}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    /// Wait until the desktop has left its lock screen: only then does it
    /// accept a new session. `desktop` is the session bus.
    pub fn wait_unlocked(
        &self,
        session: &str,
        desktop: &Connection,
        timeout: Duration,
    ) -> Result<()> {
        let deadline = Instant::now() + timeout;
        while self.is_locked(session)? || crate::power::is_blanked(desktop)? {
            if Instant::now() >= deadline {
                bail!("the screen did not unlock within {timeout:?}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_locked_screen_is_unlocked_whoever_else_holds_it() {
        assert_eq!(decide(true, 0), Hold::Unlock);
        assert_eq!(decide(true, 2), Hold::Unlock);
    }

    #[test]
    fn a_screen_that_was_unlocked_at_connect_is_left_alone() {
        assert_eq!(decide(false, 0), Hold::Nothing);
    }

    #[test]
    fn a_screen_another_server_unlocked_is_joined() {
        assert_eq!(decide(false, 1), Hold::Join);
    }

    #[test]
    fn only_the_last_holder_locks() {
        assert!(should_lock(0));
        assert!(!should_lock(1));
    }

    #[test]
    fn unlocking_is_on_unless_switched_off() {
        assert!(enabled(None));
        assert!(enabled(Some("1")));
        assert!(enabled(Some("")));
        for off in ["0", "false", "no", "off", " OFF "] {
            assert!(!enabled(Some(off)), "{off:?}");
        }
    }

    /// `/proc/<pid>/stat` with `state` and start time 4242 (field 22).
    fn stat(comm: &str, state: char) -> String {
        format!("77 ({comm}) {state} 1 77 77 0 -1 4194304 10 0 0 0 1 2 0 0 20 0 3 0 4242 1000 50")
    }

    #[test]
    fn the_start_time_is_read_past_any_command_name() {
        assert_eq!(parse_start_time(&stat("gliff-server", 'S')), Some(4242));
        assert_eq!(parse_start_time(&stat("a) b (c", 'R')), Some(4242));
        assert_eq!(parse_start_time("garbage"), None);
    }

    #[test]
    fn a_zombie_is_not_running() {
        assert_eq!(parse_start_time(&stat("gliff-server", 'Z')), None);
        assert_eq!(parse_start_time(&stat("gliff-server", 'X')), None);
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gliff-lock-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn the_registry_counts_the_servers_still_running() {
        let dir = temp("count");
        let reg = Registry::at(&dir);
        let all = |_, _| true;
        assert_eq!(reg.live_count(all).unwrap(), 0);
        reg.add(10, 100).unwrap();
        reg.add(11, 110).unwrap();
        assert_eq!(reg.live_count(all).unwrap(), 2);
        reg.remove(10, 100).unwrap();
        // Removing twice is not an error.
        reg.remove(10, 100).unwrap();
        assert_eq!(reg.live_count(all).unwrap(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn one_server_or_watcher_changes_the_lock_at_a_time() {
        let dir = temp("exclusive");
        let held = Registry::at(&dir).exclusive().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let other = dir.clone();
        let thread = std::thread::spawn(move || {
            let _held = Registry::at(&other).exclusive().unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        drop(held);
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        thread.join().unwrap();
        // The file it locks is not counted as a server.
        assert_eq!(Registry::at(&dir).live_count(|_, _| true).unwrap(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_dead_servers_relock_is_taken_over_by_the_next() {
        let dir = temp("pending");
        let reg = Registry::at(&dir);
        assert_eq!(reg.holders().unwrap(), 0);
        // Its watcher has not got to it yet, so the screen is still unlocked.
        reg.add(10, 100).unwrap();
        assert_eq!(decide(false, reg.holders().unwrap()), Hold::Join);
        // The next server registers; the old watcher then does not lock.
        reg.add(11, 110).unwrap();
        reg.remove(10, 100).unwrap();
        assert!(!should_lock(reg.live_count(|pid, _| pid == 11).unwrap()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_reused_pid_is_another_server() {
        let dir = temp("reused");
        let reg = Registry::at(&dir);
        reg.add(10, 100).unwrap();
        // The next server got the same pid before the first one's watcher ran.
        reg.add(10, 200).unwrap();
        reg.remove(10, 100).unwrap();
        assert_eq!(
            reg.live_count(|pid, start| (pid, start) == (10, 200))
                .unwrap(),
            1
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dead_and_reused_pids_are_forgotten() {
        let dir = temp("dead");
        let reg = Registry::at(&dir);
        reg.add(10, 100).unwrap();
        reg.add(11, 110).unwrap();
        // Pid 11 is running, but it started at another time: not our server.
        let running = |pid, start| pid == 11 && start == 999;
        assert_eq!(reg.live_count(running).unwrap(), 0);
        assert_eq!(reg.live_count(|_, _| true).unwrap(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
