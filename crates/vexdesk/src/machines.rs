//! The Machines model: the tabs, which one is shown, the status of each
//! Session, and the config file. It has no window and no sockets; the
//! window draws it and the workers report to it.
//!
//! The config is `%APPDATA%\VexDesk\config.toml`, in the Linux Viewer's
//! format (`machines`, `open`, `shown`), plus `clipboard`: `false` turns
//! clipboard sharing off, like `--no-clipboard`, and `[screens]`: the
//! screen each Machine is to show, set from its tab's menu. ssh passwords
//! are kept here in memory only, never in the file.
//!
//! A connection that drops (or never comes up) is tried again, as in the
//! Linux Viewer, to bring the Session back:
//! up to [`RETRY_LIMIT`] times, [`RETRY_DELAY`] apart. An incompatible
//! server is not tried again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// The config file under the given `%APPDATA%`, or `None` without one.
pub fn config_in(app_data: Option<OsString>) -> Option<PathBuf> {
    let base = PathBuf::from(app_data.filter(|dir| !dir.is_empty())?);
    Some(base.join("VexDesk").join("config.toml"))
}

/// The config file's contents: the Linux Viewer's keys, `clipboard`,
/// `screens` and `check_updates`.
#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
struct Config {
    /// Every Machine connected to, in the order first connected.
    #[serde(default, alias = "recent_machines")]
    machines: Vec<String>,
    /// The Machines with a running Session.
    #[serde(default)]
    open: Vec<String>,
    /// The Machine shown last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shown: Option<String>,
    /// Set by hand: `false` turns clipboard sharing off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clipboard: Option<bool>,
    /// Set by hand: `false` stops the look for a newer release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    check_updates: Option<bool>,
    /// The screen to mirror, per Machine; one with no entry shows the
    /// host's default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    screens: BTreeMap<String, String>,
}

impl Config {
    /// Read the config. A missing, unreadable or unparsable file starts
    /// empty, so a hand edit gone wrong never stops the app.
    fn load(path: &Path) -> Self {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "cannot read config");
                return Self::default();
            }
        };
        match toml::from_str::<Self>(&text) {
            Ok(config) => config.cleaned(),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "cannot parse config");
                Self::default()
            }
        }
    }

    /// Drop blanks and repeats, and open Machines that are not remembered,
    /// as the Linux Viewer does.
    fn cleaned(mut self) -> Self {
        let mut seen = HashSet::new();
        self.machines
            .retain(|m| !m.trim().is_empty() && seen.insert(m.clone()));
        let mut seen = HashSet::new();
        let machines = &self.machines;
        self.open
            .retain(|m| machines.contains(m) && seen.insert(m.clone()));
        self
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = toml::to_string(self).map_err(std::io::Error::other)?;
        std::fs::write(path, text)
    }
}

/// How many times a dropped connection is tried again before its
/// tab gives up, as in the Linux Viewer.
pub const RETRY_LIMIT: u32 = 5;
/// The wait before each try, as in the Linux Viewer.
pub const RETRY_DELAY: Duration = Duration::from_millis(1500);

/// One of a Machine's screens, as its server lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    pub name: String,
    pub width: u32,
    pub height: u32,
}

/// What a tab's screen menu offers.
pub struct ScreenMenu {
    pub rows: Vec<ScreenRow>,
    /// The host's screens are known: it has connected this run.
    pub listed: bool,
}

pub struct ScreenRow {
    pub label: String,
    /// The screen this row picks; `None` is the host's default.
    pub screen: Option<String>,
    pub chosen: bool,
}

/// Where a Machine's Session stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Connected,
    /// The connection dropped, with why, and try `attempt` of
    /// [`RETRY_LIMIT`] runs or waits its turn.
    Reconnecting {
        attempt: u32,
        reason: String,
    },
    /// The Session ended, with what to tell the user.
    Failed(String),
    /// No Session: stopped by the user, or not started this run.
    Stopped,
}

impl Status {
    /// The Session runs, or will again by itself: it can be stopped, not
    /// forgotten.
    pub fn running(&self) -> bool {
        matches!(
            self,
            Status::Connecting | Status::Connected | Status::Reconnecting { .. }
        )
    }
}

pub struct Machines {
    /// No file, no saving (a run with no `%APPDATA%`).
    path: Option<PathBuf>,
    config: Config,
    /// The tabs: the remembered Machines, then this run's new ones.
    tabs: Vec<(String, Status)>,
    /// The tab on screen, if any.
    shown: Option<String>,
    /// The ssh password last typed for each Machine, until its Session is
    /// stopped or the app closes.
    passwords: HashMap<String, String>,
    /// When each reconnecting Machine is tried again.
    retry_at: HashMap<String, Instant>,
    /// Each Machine's screens, as it listed them this run.
    screens: HashMap<String, Vec<Screen>>,
    /// The line saying a Machine's saved screen was gone, until another is
    /// chosen or its Session is stopped.
    gone: HashMap<String, String>,
}

impl Machines {
    /// Start with the config at `path`: a tab per remembered Machine, none
    /// running, and none shown.
    pub fn load(path: Option<PathBuf>) -> Self {
        let config = path.as_deref().map(Config::load).unwrap_or_default();
        let tabs = config
            .machines
            .iter()
            .map(|m| (m.clone(), Status::Stopped))
            .collect();
        Self {
            path,
            config,
            tabs,
            shown: None,
            passwords: HashMap::new(),
            retry_at: HashMap::new(),
            screens: HashMap::new(),
            gone: HashMap::new(),
        }
    }

    /// Connect again the Machines open when the app last closed, and show
    /// the one shown then, or else the first of them. Returns the Machines to
    /// start a Session for.
    pub fn restore(&mut self) -> Vec<String> {
        let open = self.config.open.clone();
        for (machine, status) in &mut self.tabs {
            if open.contains(machine) {
                *status = Status::Connecting;
            }
        }
        let shown = match &self.config.shown {
            Some(m) if open.contains(m) => Some(m.clone()),
            _ => open.first().cloned(),
        };
        self.shown = shown;
        open
    }

    /// Open a tab for `address` and show it. Returns the Machine to start a
    /// Session for, or `None` when there is nothing to start: a blank
    /// address, or a tab whose Session is already running (it is shown). A
    /// tab whose Session is not running starts one again.
    pub fn connect(&mut self, address: &str) -> Option<String> {
        let machine = address.trim();
        if machine.is_empty() {
            return None;
        }
        match self.tabs.iter_mut().find(|(m, _)| m == machine) {
            Some((_, status)) if status.running() => {
                self.show(Some(machine));
                return None;
            }
            Some((_, status)) => *status = Status::Connecting,
            None => self.tabs.push((machine.to_owned(), Status::Connecting)),
        }
        self.show(Some(machine));
        Some(machine.to_owned())
    }

    /// Show a tab, or none with `None`. An unknown Machine is
    /// ignored.
    pub fn show(&mut self, machine: Option<&str>) {
        match machine {
            None => self.shown = None,
            Some(m) if self.status(m).is_some() => {
                self.shown = Some(m.to_owned());
                if self.config.shown.as_deref() != Some(m) {
                    self.config.shown = Some(m.to_owned());
                    self.save();
                }
            }
            Some(_) => {}
        }
    }

    /// The tab on screen, if any.
    pub fn shown(&self) -> Option<&str> {
        self.shown.as_deref()
    }

    pub fn status(&self, machine: &str) -> Option<&Status> {
        self.tabs.iter().find(|(m, _)| m == machine).map(|(_, s)| s)
    }

    /// The tabs in order, with their Session's status.
    pub fn tabs(&self) -> impl Iterator<Item = (&str, &Status)> {
        self.tabs.iter().map(|(m, s)| (m.as_str(), s))
    }

    /// End `machine`'s Session by the user's hand. Its tab stays, and it is
    /// no longer open, so the next launch leaves it stopped. False when no
    /// Session of it runs.
    pub fn stop(&mut self, machine: &str) -> bool {
        let Some((_, status)) = self.tabs.iter_mut().find(|(m, _)| m == machine) else {
            return false;
        };
        if !status.running() {
            return false;
        }
        *status = Status::Stopped;
        self.passwords.remove(machine);
        self.retry_at.remove(machine);
        self.gone.remove(machine);
        if self.config.open.iter().any(|m| m == machine) {
            self.config.open.retain(|m| m != machine);
            self.save();
        }
        true
    }

    /// Remove `machine`'s tab and drop it from the remembered Machines. A
    /// running Session is stopped first, so it is not forgotten: false. When
    /// the tab was shown, the one to its right takes its place, else the one
    /// to its left, else none.
    pub fn forget(&mut self, machine: &str) -> bool {
        let Some(at) = self.tabs.iter().position(|(m, _)| m == machine) else {
            return false;
        };
        if self.tabs[at].1.running() {
            return false;
        }
        self.tabs.remove(at);
        self.passwords.remove(machine);
        self.screens.remove(machine);
        self.gone.remove(machine);
        self.config.screens.remove(machine);
        self.config.machines.retain(|m| m != machine);
        self.config.open.retain(|m| m != machine);
        if self.config.shown.as_deref() == Some(machine) {
            self.config.shown = None;
        }
        if self.shown.as_deref() == Some(machine) {
            self.shown = None;
            let next = self
                .tabs
                .get(at)
                .or(at.checked_sub(1).and_then(|i| self.tabs.get(i)));
            if let Some((next, _)) = next {
                self.show(Some(&next.clone()));
            }
        }
        self.save();
        true
    }

    /// Move `machine`'s tab to just before `target`'s, or just after it with
    /// `after`, and save the remembered Machines in the tabs' order, as the
    /// Linux Viewer's `move_tab`. Only remembered Machines move: false for
    /// any other, or onto itself.
    pub fn move_tab(&mut self, machine: &str, target: &str, after: bool) -> bool {
        let is_remembered = |m: &str| self.config.machines.iter().any(|r| r == m);
        if machine == target || !is_remembered(machine) || !is_remembered(target) {
            return false;
        }
        let at = |tabs: &[(String, Status)], name: &str| tabs.iter().position(|(m, _)| m == name);
        let (Some(from), Some(_)) = (at(&self.tabs, machine), at(&self.tabs, target)) else {
            return false;
        };
        let moved = self.tabs.remove(from);
        let to = at(&self.tabs, target).unwrap() + usize::from(after);
        self.tabs.insert(to, moved);
        // Remembered in the order the tabs show, which connects finishing
        // out of order can have parted from.
        let remembered = std::mem::take(&mut self.config.machines);
        self.config.machines = self
            .tabs
            .iter()
            .map(|(m, _)| m.clone())
            .filter(|m| remembered.contains(m))
            .collect();
        self.save();
        true
    }

    /// A worker's news about `machine`'s Session. A connected Machine is
    /// remembered and recorded as open. As in the Linux Viewer, a Session
    /// that ends by itself stays open, to come back at the next launch;
    /// only a stop by the user closes it.
    pub fn set_status(&mut self, machine: &str, status: Status) {
        let Some((_, slot)) = self.tabs.iter_mut().find(|(m, _)| m == machine) else {
            return;
        };
        let connected = status == Status::Connected;
        *slot = status;
        if !connected {
            return;
        }
        let mut changed = false;
        for list in [&mut self.config.machines, &mut self.config.open] {
            if !list.iter().any(|m| m == machine) {
                list.push(machine.to_owned());
                changed = true;
            }
        }
        if changed {
            self.save();
        }
    }

    /// `machine`'s connection dropped at `now`, for `reason`. It is
    /// tried again [`RETRY_DELAY`] later (see [`Machines::due`]), until the
    /// retries are used up: then the tab says so, and a click tries again.
    /// A Session that was not running is left alone.
    pub fn dropped(&mut self, machine: &str, reason: String, now: Instant) {
        let Some((_, status)) = self.tabs.iter_mut().find(|(m, _)| m == machine) else {
            return;
        };
        let attempt = match status {
            Status::Connecting | Status::Connected => 1,
            Status::Reconnecting { attempt, .. } => *attempt + 1,
            Status::Failed(_) | Status::Stopped => return,
        };
        if attempt > RETRY_LIMIT {
            *status = Status::Failed(format!(
                "{reason}\nDisconnected. Click the tab to try again."
            ));
            return;
        }
        *status = Status::Reconnecting { attempt, reason };
        self.retry_at.insert(machine.to_owned(), now + RETRY_DELAY);
    }

    /// `machine`'s server cannot work with this viewer, for `reason`:
    /// trying again cannot help, so the tab shows `reason` alone at once, as
    /// in the Linux Viewer, and a click tries again. A Session that was not running is
    /// left alone.
    pub fn incompatible(&mut self, machine: &str, reason: String) {
        self.give_up(machine, reason);
    }

    /// The host ended `machine`'s Session: its tab says so and stays
    /// disconnected until clicked, as in the Linux Viewer. A Session that
    /// was not running is left alone.
    pub fn ended_by_host(&mut self, machine: &str) {
        self.give_up(
            machine,
            "Disconnected by the host. Click the tab to reconnect.".into(),
        );
    }

    /// `machine` is the shown tab and no longer tried: the window must not
    /// stay fullscreen on its dead Session.
    pub fn gave_up_on_shown(&self, machine: &str) -> bool {
        self.shown() == Some(machine) && matches!(self.status(machine), Some(Status::Failed(_)))
    }

    /// Stop trying `machine`'s running Session; its tab shows `message`.
    fn give_up(&mut self, machine: &str, message: String) {
        let Some((_, status)) = self.tabs.iter_mut().find(|(m, _)| m == machine) else {
            return;
        };
        if !status.running() {
            return;
        }
        *status = Status::Failed(message);
        self.retry_at.remove(machine);
    }

    /// The reconnecting Machines whose wait is over at `now`: connect each
    /// again.
    pub fn due(&mut self, now: Instant) -> Vec<String> {
        let due: Vec<String> = self
            .retry_at
            .iter()
            .filter(|(_, &at)| at <= now)
            .map(|(machine, _)| machine.clone())
            .collect();
        for machine in &due {
            self.retry_at.remove(machine);
        }
        due
    }

    /// When the next reconnecting Machine is due.
    pub fn next_retry(&self) -> Option<Instant> {
        self.retry_at.values().min().copied()
    }

    /// Keep the password typed for `machine`'s Session, to answer ssh with
    /// when it connects again.
    pub fn set_password(&mut self, machine: &str, password: String) {
        if self.status(machine).is_some() {
            self.passwords.insert(machine.to_owned(), password);
        }
    }

    /// The screen saved for `machine`; `None` is the host's default.
    pub fn screen(&self, machine: &str) -> Option<&str> {
        self.config.screens.get(machine).map(String::as_str)
    }

    /// Save the screen `machine` is to show. True when that is a change and
    /// its Session runs, so it has to start again to show it.
    pub fn choose_screen(&mut self, machine: &str, screen: Option<String>) -> bool {
        let Some(status) = self.status(machine) else {
            return false;
        };
        if self.screen(machine) == screen.as_deref() {
            return false;
        }
        let running = status.running();
        self.gone.remove(machine);
        match screen {
            Some(screen) => self.config.screens.insert(machine.to_owned(), screen),
            None => self.config.screens.remove(machine),
        };
        self.save();
        running
    }

    /// Connect `machine`'s running Session again at once: it stays open, and
    /// its retries are counted anew.
    pub fn restart(&mut self, machine: &str) {
        let Some((_, status)) = self.tabs.iter_mut().find(|(m, _)| m == machine) else {
            return;
        };
        if status.running() {
            *status = Status::Connecting;
            self.retry_at.remove(machine);
        }
    }

    /// `machine`'s server has no screen by the saved name: forget it and
    /// connect again, on the default.
    pub fn screen_gone(&mut self, machine: &str) {
        if let Some(name) = self.config.screens.remove(machine) {
            self.save();
            let line = format!("Screen {name} is gone; showing the default screen.");
            tracing::warn!(machine, "{line}");
            self.gone.insert(machine.to_owned(), line);
        }
        self.restart(machine);
    }

    /// The line to show for a saved screen that was gone.
    pub fn gone_notice(&self, machine: &str) -> Option<&str> {
        self.gone.get(machine).map(String::as_str)
    }

    /// Keep the screens `machine`'s server listed.
    pub fn set_screens(&mut self, machine: &str, screens: Vec<Screen>) {
        if self.status(machine).is_some() {
            self.screens.insert(machine.to_owned(), screens);
        }
    }

    pub fn screen_menu(&self, machine: &str) -> ScreenMenu {
        let saved = self.screen(machine);
        let listed = self.screens.get(machine).map_or(&[][..], Vec::as_slice);
        let row = |label: String, screen: Option<&str>| ScreenRow {
            label,
            screen: screen.map(str::to_owned),
            chosen: screen == saved,
        };
        let mut rows = vec![row("Default".into(), None)];
        rows.extend(listed.iter().map(|s| {
            row(
                format!("{}  {}×{}", s.name, s.width, s.height),
                Some(&s.name),
            )
        }));
        if let Some(name) = saved.filter(|name| listed.iter().all(|s| s.name != *name)) {
            rows.push(row(name.to_owned(), Some(name)));
        }
        ScreenMenu {
            rows,
            listed: !listed.is_empty(),
        }
    }

    /// Whether the config leaves the look for a newer release on.
    pub fn checks_updates(&self) -> bool {
        self.config.check_updates != Some(false)
    }

    /// Whether the config leaves clipboard sharing on.
    pub fn clipboard_shared(&self) -> bool {
        self.config.clipboard != Some(false)
    }

    pub fn password(&self, machine: &str) -> Option<&str> {
        self.passwords.get(machine).map(String::as_str)
    }

    fn save(&self) {
        let Some(path) = &self.path else {
            return;
        };
        if let Err(e) = self.config.save(path) {
            tracing::warn!(path = %path.display(), error = %e, "cannot save config");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A config path in a folder of its own, removed when dropped.
    struct TempConfig(PathBuf);

    impl TempConfig {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("vexdesk-machines-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir.join("VexDesk").join("config.toml"))
        }

        fn path(&self) -> Option<PathBuf> {
            Some(self.0.clone())
        }

        fn text(&self) -> String {
            std::fs::read_to_string(&self.0).unwrap()
        }
    }

    impl Drop for TempConfig {
        fn drop(&mut self) {
            if let Some(dir) = self.0.parent().and_then(Path::parent) {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn tabs(m: &Machines) -> Vec<(String, Status)> {
        m.tabs().map(|(n, s)| (n.to_owned(), s.clone())).collect()
    }

    fn names(m: &Machines) -> Vec<String> {
        m.tabs().map(|(n, _)| n.to_owned()).collect()
    }

    #[test]
    fn clipboard_false_in_the_config_turns_sharing_off_and_stays() {
        let config = TempConfig::new("clipboard-off");
        std::fs::create_dir_all(config.0.parent().unwrap()).unwrap();
        std::fs::write(&config.0, "clipboard = false\n").unwrap();

        let mut machines = Machines::load(config.path());
        assert!(!machines.clipboard_shared());

        // The app's own saves keep the hand edit.
        machines.connect("ana@box");
        assert!(config.text().contains("clipboard = false"));
        assert!(!Machines::load(config.path()).clipboard_shared());
    }

    #[test]
    fn without_the_clipboard_key_sharing_is_on_and_none_is_written() {
        let config = TempConfig::new("clipboard-default");
        let mut machines = Machines::load(config.path());
        assert!(machines.clipboard_shared());
        machines.connect("ana@box");
        assert!(!config.text().contains("clipboard"));
    }

    #[test]
    fn check_updates_false_in_the_config_stops_the_check_and_stays() {
        let config = TempConfig::new("updates-off");
        std::fs::create_dir_all(config.0.parent().unwrap()).unwrap();
        assert!(Machines::load(config.path()).checks_updates());
        std::fs::write(&config.0, "check_updates = false\n").unwrap();

        let mut machines = Machines::load(config.path());
        assert!(!machines.checks_updates());
        machines.connect("ana@box");
        assert!(config.text().contains("check_updates = false"));
    }

    #[test]
    fn the_config_lives_in_a_vexdesk_folder_under_app_data() {
        assert_eq!(
            config_in(Some(r"C:\Users\ana\AppData\Roaming".into())),
            Some(PathBuf::from(
                r"C:\Users\ana\AppData\Roaming/VexDesk/config.toml"
            ))
        );
        assert_eq!(config_in(None), None);
        assert_eq!(config_in(Some("".into())), None);
    }

    #[test]
    fn it_starts_on_the_start_screen_with_no_tabs() {
        let m = Machines::load(None);
        assert_eq!(m.shown(), None);
        assert!(tabs(&m).is_empty());
    }

    #[test]
    fn connecting_opens_and_shows_a_tab() {
        let mut m = Machines::load(None);
        assert_eq!(m.connect(" ana@box "), Some("ana@box".to_owned()));
        assert_eq!(tabs(&m), vec![("ana@box".to_owned(), Status::Connecting)]);
        assert_eq!(m.shown(), Some("ana@box"));
    }

    #[test]
    fn a_blank_address_connects_nothing() {
        let mut m = Machines::load(None);
        assert_eq!(m.connect("  "), None);
        assert!(tabs(&m).is_empty());
        assert_eq!(m.shown(), None);
    }

    #[test]
    fn the_start_screen_and_the_tab_take_turns_on_screen() {
        let mut m = Machines::load(None);
        m.connect("ana@box");
        m.show(None);
        assert_eq!(m.shown(), None);
        m.show(Some("ana@box"));
        assert_eq!(m.shown(), Some("ana@box"));
        m.show(Some("nobody@nowhere"));
        assert_eq!(m.shown(), Some("ana@box"));
    }

    #[test]
    fn connecting_to_a_running_machine_shows_it_and_starts_nothing() {
        let mut m = Machines::load(None);
        m.connect("ana@box");
        m.show(None);
        assert_eq!(m.connect("ana@box"), None);
        assert_eq!(m.shown(), Some("ana@box"));
        assert_eq!(tabs(&m).len(), 1);
    }

    #[test]
    fn status_follows_the_session() {
        let mut m = Machines::load(None);
        m.connect("ana@box");
        m.set_status("ana@box", Status::Connected);
        assert_eq!(m.status("ana@box"), Some(&Status::Connected));
        m.set_status("ana@box", Status::Failed("refused".into()));
        assert_eq!(m.status("ana@box"), Some(&Status::Failed("refused".into())));
        m.set_status("nobody@nowhere", Status::Connected);
        assert_eq!(m.status("nobody@nowhere"), None);
    }

    #[test]
    fn an_ended_tab_tries_again() {
        let mut m = Machines::load(None);
        m.connect("ana@box");
        m.set_status("ana@box", Status::Failed("refused".into()));
        m.show(None);
        assert_eq!(m.connect("ana@box"), Some("ana@box".to_owned()));
        assert_eq!(tabs(&m), vec![("ana@box".to_owned(), Status::Connecting)]);
        assert_eq!(m.shown(), Some("ana@box"));
    }

    #[test]
    fn several_sessions_run_at_once() {
        let mut m = Machines::load(None);
        m.connect("ana@box");
        assert_eq!(m.connect("bo@box"), Some("bo@box".to_owned()));
        assert_eq!(
            tabs(&m),
            vec![
                ("ana@box".to_owned(), Status::Connecting),
                ("bo@box".to_owned(), Status::Connecting)
            ]
        );
        assert_eq!(m.shown(), Some("bo@box"));
        // Clicking the other tab switches to it and starts nothing.
        assert_eq!(m.connect("ana@box"), None);
        assert_eq!(m.shown(), Some("ana@box"));
    }

    #[test]
    fn stop_ends_a_session_and_keeps_its_tab() {
        let file = TempConfig::new("stop");
        let mut m = Machines::load(file.path());
        m.connect("ana@box");
        m.set_status("ana@box", Status::Connected);
        assert!(m.stop("ana@box"));
        assert_eq!(tabs(&m), vec![("ana@box".to_owned(), Status::Stopped)]);
        assert_eq!(m.shown(), Some("ana@box"));
        // A Machine stopped by hand stays stopped at the next launch.
        assert_eq!(
            file.text(),
            "machines = [\"ana@box\"]\nopen = []\nshown = \"ana@box\"\n"
        );
        // Nothing to stop: a stopped tab, or no tab at all.
        assert!(!m.stop("ana@box"));
        assert!(!m.stop("nobody@nowhere"));
        // Its tab starts it again.
        assert_eq!(m.connect("ana@box"), Some("ana@box".to_owned()));
    }

    #[test]
    fn a_password_is_kept_for_the_session_and_cleared_on_stop() {
        let file = TempConfig::new("password");
        let mut m = Machines::load(file.path());
        m.connect("ana@box");
        assert_eq!(m.password("ana@box"), None);
        m.set_password("ana@box", "hunter2".into());
        m.set_status("ana@box", Status::Connected);
        assert_eq!(m.password("ana@box"), Some("hunter2"));
        // A Session that ends by itself keeps it, for its next connect.
        m.set_status("ana@box", Status::Failed("gone".into()));
        assert_eq!(m.password("ana@box"), Some("hunter2"));
        assert!(!file.text().contains("hunter2"));
        m.connect("ana@box");
        assert!(m.stop("ana@box"));
        assert_eq!(m.password("ana@box"), None);
        // No tab, nothing kept.
        m.set_password("nobody@nowhere", "x".into());
        assert_eq!(m.password("nobody@nowhere"), None);
    }

    #[test]
    fn a_dropped_connection_retries_then_gives_up_until_clicked() {
        let mut m = Machines::load(None);
        let mut now = Instant::now();
        m.connect("ana@box");
        m.set_status("ana@box", Status::Connected);
        for attempt in 1..=RETRY_LIMIT {
            m.dropped("ana@box", "gone".into(), now);
            assert_eq!(
                m.status("ana@box"),
                Some(&Status::Reconnecting {
                    attempt,
                    reason: "gone".into()
                })
            );
            assert_eq!(m.next_retry(), Some(now + RETRY_DELAY));
            assert!(m.due(now).is_empty(), "not before the delay");
            now += RETRY_DELAY;
            assert_eq!(m.due(now), vec!["ana@box".to_owned()]);
            assert_eq!(m.next_retry(), None);
        }
        // A reconnecting tab is still running: its tab shows it and starts
        // nothing.
        assert_eq!(m.connect("ana@box"), None);
        m.dropped("ana@box", "refused".into(), now);
        assert_eq!(
            m.status("ana@box"),
            Some(&Status::Failed(
                "refused\nDisconnected. Click the tab to try again.".into()
            ))
        );
        assert_eq!(m.next_retry(), None);
        // A click tries again, with a fresh count.
        assert_eq!(m.connect("ana@box"), Some("ana@box".to_owned()));
        m.dropped("ana@box", "gone".into(), now);
        assert!(matches!(
            m.status("ana@box"),
            Some(Status::Reconnecting { attempt: 1, .. })
        ));
    }

    #[test]
    fn an_incompatible_server_gives_up_at_once_until_clicked() {
        let mut m = Machines::load(None);
        let now = Instant::now();
        m.connect("ana@box");
        m.incompatible("ana@box", "Server version is too old".into());
        assert_eq!(
            m.status("ana@box"),
            Some(&Status::Failed("Server version is too old".into()))
        );
        assert_eq!(m.next_retry(), None);
        assert!(m.due(now + RETRY_DELAY).is_empty());
        // A click tries again.
        assert_eq!(m.connect("ana@box"), Some("ana@box".to_owned()));
        assert_eq!(m.status("ana@box"), Some(&Status::Connecting));
        // A stopped Session is left alone.
        m.stop("ana@box");
        m.incompatible("ana@box", "too old".into());
        assert_eq!(m.status("ana@box"), Some(&Status::Stopped));
    }

    #[test]
    fn a_session_the_host_ends_does_not_reconnect_until_clicked() {
        let mut m = Machines::load(None);
        let now = Instant::now();
        m.connect("ana@box");
        m.set_status("ana@box", Status::Connected);
        m.ended_by_host("ana@box");
        assert_eq!(
            m.status("ana@box"),
            Some(&Status::Failed(
                "Disconnected by the host. Click the tab to reconnect.".into()
            ))
        );
        assert_eq!(m.next_retry(), None);
        assert!(m.due(now + RETRY_DELAY).is_empty());
        // A click reconnects.
        assert_eq!(m.connect("ana@box"), Some("ana@box".to_owned()));
        // A stopped Session is left alone.
        m.stop("ana@box");
        m.ended_by_host("ana@box");
        assert_eq!(m.status("ana@box"), Some(&Status::Stopped));
    }

    #[test]
    fn only_a_shown_session_given_up_on_counts() {
        let mut m = Machines::load(None);
        let now = Instant::now();
        m.connect("ana@box");
        // A drop that is still retried is not given up on.
        for _ in 1..=RETRY_LIMIT {
            m.dropped("ana@box", "gone".into(), now);
            assert!(!m.gave_up_on_shown("ana@box"));
        }
        m.dropped("ana@box", "gone".into(), now);
        assert!(m.gave_up_on_shown("ana@box"));
        // Nor is one behind another tab.
        m.connect("bo@box");
        m.incompatible("bo@box", "too old".into());
        assert!(m.gave_up_on_shown("bo@box"));
        assert!(!m.gave_up_on_shown("ana@box"));
        // Nor one the user stopped.
        m.connect("bo@box");
        m.stop("bo@box");
        assert!(!m.gave_up_on_shown("bo@box"));
    }

    #[test]
    fn a_connect_resets_the_retry_count() {
        let mut m = Machines::load(None);
        let now = Instant::now();
        m.connect("ana@box");
        m.dropped("ana@box", "gone".into(), now);
        m.dropped("ana@box", "gone".into(), now);
        m.set_status("ana@box", Status::Connected);
        m.dropped("ana@box", "gone".into(), now);
        assert!(matches!(
            m.status("ana@box"),
            Some(Status::Reconnecting { attempt: 1, .. })
        ));
    }

    #[test]
    fn a_stopped_session_does_not_reconnect() {
        let mut m = Machines::load(None);
        let now = Instant::now();
        m.connect("ana@box");
        m.set_status("ana@box", Status::Connected);
        m.dropped("ana@box", "gone".into(), now);
        assert!(m.stop("ana@box"), "a reconnecting Session can be stopped");
        assert!(m.due(now + RETRY_DELAY).is_empty());
        m.dropped("ana@box", "gone".into(), now);
        assert_eq!(m.status("ana@box"), Some(&Status::Stopped));
        assert_eq!(m.next_retry(), None);
        m.dropped("nobody@nowhere", "gone".into(), now);
        assert_eq!(m.next_retry(), None);
    }

    #[test]
    fn the_password_is_kept_while_reconnecting() {
        let mut m = Machines::load(None);
        m.connect("ana@box");
        m.set_password("ana@box", "hunter2".into());
        m.set_status("ana@box", Status::Connected);
        for _ in 0..=RETRY_LIMIT {
            m.dropped("ana@box", "gone".into(), Instant::now());
        }
        assert_eq!(m.password("ana@box"), Some("hunter2"));
    }

    #[test]
    fn forget_removes_a_tab_that_is_not_running() {
        let file = TempConfig::new("forget");
        let mut m = Machines::load(file.path());
        for machine in ["a", "b", "c"] {
            m.connect(machine);
            m.set_status(machine, Status::Connected);
        }
        m.show(Some("b"));
        assert!(!m.forget("b"), "a running Session is stopped first");
        m.stop("b");
        assert!(m.forget("b"));
        assert_eq!(
            tabs(&m),
            vec![
                ("a".to_owned(), Status::Connected),
                ("c".to_owned(), Status::Connected)
            ]
        );
        // The tab to its right is shown in its place.
        assert_eq!(m.shown(), Some("c"));
        assert_eq!(
            file.text(),
            "machines = [\"a\", \"c\"]\nopen = [\"a\", \"c\"]\nshown = \"c\"\n"
        );
        assert!(!m.forget("b"));
        // The last tab gives way to the one on its left, then to the start
        // screen.
        m.stop("c");
        m.forget("c");
        assert_eq!(m.shown(), Some("a"));
        m.set_status("a", Status::Failed("gone".into()));
        m.forget("a");
        assert_eq!(m.shown(), None);
        assert!(tabs(&m).is_empty());
        assert_eq!(file.text(), "machines = []\nopen = []\n");
    }

    #[test]
    fn forgetting_a_tab_that_is_not_shown_keeps_the_shown_one() {
        let mut m = Machines::load(None);
        m.connect("a");
        m.set_status("a", Status::Failed("refused".into()));
        m.connect("b");
        assert!(m.forget("a"));
        assert_eq!(m.shown(), Some("b"));
    }

    #[test]
    fn a_dragged_tab_moves_before_or_after_the_target_and_is_saved() {
        let file = TempConfig::new("move");
        write_config(&file, "machines = [\"a\", \"b\", \"c\", \"d\"]\n");
        let mut m = Machines::load(file.path());
        assert!(m.move_tab("d", "b", false));
        assert_eq!(names(&m), ["a", "d", "b", "c"]);
        assert!(m.move_tab("a", "c", true));
        assert_eq!(names(&m), ["d", "b", "c", "a"]);
        // Onto itself, or with a Machine not remembered: nothing moves.
        m.connect("new");
        assert!(!m.move_tab("b", "b", true));
        assert!(!m.move_tab("new", "d", false));
        assert!(!m.move_tab("d", "new", true));
        assert_eq!(names(&m), ["d", "b", "c", "a", "new"]);
        // The order survives a restart.
        assert_eq!(names(&Machines::load(file.path())), ["d", "b", "c", "a"]);
    }

    #[test]
    fn a_move_saves_the_order_the_tabs_show() {
        let file = TempConfig::new("move-order");
        write_config(&file, "machines = [\"c\"]\n");
        let mut m = Machines::load(file.path());
        m.connect("a");
        m.connect("b");
        // b comes up first, so it is remembered before a.
        m.set_status("b", Status::Connected);
        m.set_status("a", Status::Connected);
        assert!(m.move_tab("c", "b", true));
        assert_eq!(names(&m), ["a", "b", "c"]);
        assert_eq!(names(&Machines::load(file.path())), ["a", "b", "c"]);
    }

    fn write_config(file: &TempConfig, text: &str) {
        std::fs::create_dir_all(file.0.parent().unwrap()).unwrap();
        std::fs::write(&file.0, text).unwrap();
    }

    #[test]
    fn every_remembered_machine_has_a_tab_and_the_open_ones_connect_again() {
        let file = TempConfig::new("restore");
        write_config(
            &file,
            "machines = [\"a\", \"b\", \"c\"]\nopen = [\"a\", \"c\"]\nshown = \"c\"\n",
        );
        let mut m = Machines::load(file.path());
        assert_eq!(m.shown(), None);
        assert_eq!(m.restore(), vec!["a".to_owned(), "c".to_owned()]);
        assert_eq!(
            tabs(&m),
            vec![
                ("a".to_owned(), Status::Connecting),
                ("b".to_owned(), Status::Stopped),
                ("c".to_owned(), Status::Connecting)
            ]
        );
        assert_eq!(m.shown(), Some("c"), "the same one is shown");
    }

    #[test]
    fn a_restore_shows_an_open_machine_or_the_start_screen() {
        let file = TempConfig::new("restore-shown");
        write_config(
            &file,
            "machines = [\"a\", \"b\"]\nopen = [\"b\"]\nshown = \"a\"\n",
        );
        let mut m = Machines::load(file.path());
        assert_eq!(m.restore(), vec!["b".to_owned()]);
        assert_eq!(m.shown(), Some("b"), "a stopped Machine is not shown");

        let file = TempConfig::new("restore-none");
        write_config(&file, "machines = [\"a\"]\nshown = \"a\"\n");
        let mut m = Machines::load(file.path());
        assert!(m.restore().is_empty());
        assert_eq!(m.shown(), None);
        assert_eq!(tabs(&m), vec![("a".to_owned(), Status::Stopped)]);
    }

    #[test]
    fn a_connected_machine_is_saved_as_remembered_open_and_shown() {
        let file = TempConfig::new("save");
        let mut m = Machines::load(file.path());
        m.connect("ana@box");
        m.set_status("ana@box", Status::Connected);
        let saved = "machines = [\"ana@box\"]\nopen = [\"ana@box\"]\nshown = \"ana@box\"\n";
        assert_eq!(file.text(), saved);
        // A Session that ends by itself stays open, as in the Linux Viewer.
        m.set_status("ana@box", Status::Failed("gone".into()));
        assert_eq!(file.text(), saved);
    }

    #[test]
    fn a_machine_that_never_connected_is_not_remembered() {
        let file = TempConfig::new("never");
        let mut m = Machines::load(file.path());
        m.connect("ana@box");
        m.set_status("ana@box", Status::Failed("refused".into()));
        assert_eq!(
            file.text(),
            "machines = []\nopen = []\nshown = \"ana@box\"\n"
        );
    }

    #[test]
    fn the_config_round_trips_and_keeps_what_it_holds() {
        let file = TempConfig::new("roundtrip");
        let mut m = Machines::load(file.path());
        m.connect("ana@box");
        m.set_status("ana@box", Status::Connected);
        m.set_status("ana@box", Status::Failed("gone".into()));
        // A later run reads it back, and keeps it when it saves again.
        let mut m = Machines::load(file.path());
        assert_eq!(m.shown(), None, "before the restore, no tab shows");
        m.connect("bo@box");
        m.set_status("bo@box", Status::Connected);
        assert_eq!(
            file.text(),
            "machines = [\"ana@box\", \"bo@box\"]\nopen = [\"ana@box\", \"bo@box\"]\nshown = \"bo@box\"\n"
        );
    }

    #[test]
    fn a_linux_viewer_config_is_read_and_kept() {
        let file = TempConfig::new("linux");
        std::fs::create_dir_all(file.0.parent().unwrap()).unwrap();
        std::fs::write(
            &file.0,
            "machines = [\"a\", \"\", \"b\", \"a\"]\nopen = [\"b\", \"x\"]\nshown = \"b\"\n",
        )
        .unwrap();
        let mut m = Machines::load(file.path());
        m.connect("c");
        m.set_status("c", Status::Connected);
        assert_eq!(
            file.text(),
            "machines = [\"a\", \"b\", \"c\"]\nopen = [\"b\", \"c\"]\nshown = \"c\"\n"
        );
    }

    #[test]
    fn an_unreadable_file_starts_empty() {
        let file = TempConfig::new("garbage");
        std::fs::create_dir_all(file.0.parent().unwrap()).unwrap();
        std::fs::write(&file.0, "machines = 3 [").unwrap();
        let mut m = Machines::load(file.path());
        assert_eq!(m.shown(), None);
        assert!(tabs(&m).is_empty());
        m.connect("ana@box");
        m.set_status("ana@box", Status::Connected);
        assert_eq!(
            file.text(),
            "machines = [\"ana@box\"]\nopen = [\"ana@box\"]\nshown = \"ana@box\"\n"
        );
    }

    #[test]
    fn a_folder_in_place_of_the_file_starts_empty() {
        let file = TempConfig::new("folder");
        std::fs::create_dir_all(&file.0).unwrap();
        let m = Machines::load(file.path());
        assert!(tabs(&m).is_empty());
    }

    fn screen(name: &str, width: u32, height: u32) -> Screen {
        Screen {
            name: name.into(),
            width,
            height,
        }
    }

    fn rows(m: &Machines, machine: &str) -> Vec<(String, bool)> {
        m.screen_menu(machine)
            .rows
            .into_iter()
            .map(|r| (r.label, r.chosen))
            .collect()
    }

    #[test]
    fn a_chosen_screen_is_saved_per_machine_until_default_is_chosen() {
        let file = TempConfig::new("screen");
        let mut m = Machines::load(file.path());
        m.connect("ana@box");
        m.set_status("ana@box", Status::Connected);
        m.connect("bo@box");
        // A running Session has to start again; the same pick does not.
        assert!(m.choose_screen("ana@box", Some("HDMI-A-1".into())));
        assert!(!m.choose_screen("ana@box", Some("HDMI-A-1".into())));

        let mut m = Machines::load(file.path());
        assert_eq!(m.screen("ana@box"), Some("HDMI-A-1"));
        assert_eq!(m.screen("bo@box"), None);
        // Nothing runs after a load, so nothing starts again.
        assert!(!m.choose_screen("ana@box", None));
        assert_eq!(Machines::load(file.path()).screen("ana@box"), None);
        assert!(!file.text().contains("screens"));
    }

    #[test]
    fn a_screen_written_by_hand_is_read_and_kept() {
        let file = TempConfig::new("screen-hand");
        write_config(
            &file,
            "machines = [\"ana@box\"]\n[screens]\n\"ana@box\" = \"DP-2\"\n",
        );
        let mut m = Machines::load(file.path());
        m.connect("ana@box");
        m.set_status("ana@box", Status::Connected);
        assert_eq!(Machines::load(file.path()).screen("ana@box"), Some("DP-2"));
    }

    #[test]
    fn forgetting_a_machine_forgets_its_screen() {
        let file = TempConfig::new("screen-forget");
        let mut m = Machines::load(file.path());
        m.connect("ana@box");
        m.choose_screen("ana@box", Some("DP-2".into()));
        m.stop("ana@box");
        assert!(m.forget("ana@box"));
        assert_eq!(Machines::load(file.path()).screen("ana@box"), None);
    }

    #[test]
    fn a_restart_connects_again_at_once_and_stays_open() {
        let mut m = Machines::load(None);
        m.connect("ana@box");
        m.dropped("ana@box", "gone".into(), Instant::now());
        m.restart("ana@box");
        assert_eq!(m.status("ana@box"), Some(&Status::Connecting));
        assert_eq!(m.next_retry(), None);
        // A Session that does not run is left alone.
        m.stop("ana@box");
        m.restart("ana@box");
        assert_eq!(m.status("ana@box"), Some(&Status::Stopped));
    }

    #[test]
    fn a_screen_that_is_gone_falls_back_and_says_so_until_a_new_pick() {
        let file = TempConfig::new("screen-gone");
        let mut m = Machines::load(file.path());
        m.connect("ana@box");
        m.choose_screen("ana@box", Some("DP-2".into()));
        m.screen_gone("ana@box");
        assert_eq!(m.screen("ana@box"), None);
        assert_eq!(m.status("ana@box"), Some(&Status::Connecting));
        assert_eq!(Machines::load(file.path()).screen("ana@box"), None);
        // The line outlasts a drop of the Session that replaced it.
        m.dropped("ana@box", "gone".into(), Instant::now());
        assert_eq!(
            m.gone_notice("ana@box"),
            Some("Screen DP-2 is gone; showing the default screen.")
        );
        m.choose_screen("ana@box", Some("DP-1".into()));
        assert_eq!(m.gone_notice("ana@box"), None);
    }

    #[test]
    fn the_menu_offers_default_and_the_hosts_screens() {
        let mut m = Machines::load(None);
        m.connect("ana@box");
        // Not listed yet: only Default.
        assert_eq!(rows(&m, "ana@box"), [("Default".to_owned(), true)]);
        assert!(!m.screen_menu("ana@box").listed);

        m.set_screens(
            "ana@box",
            vec![screen("DP-1", 2560, 1440), screen("HDMI-A-1", 1920, 1080)],
        );
        m.choose_screen("ana@box", Some("HDMI-A-1".into()));
        assert!(m.screen_menu("ana@box").listed);
        assert_eq!(
            rows(&m, "ana@box"),
            [
                ("Default".to_owned(), false),
                ("DP-1  2560×1440".to_owned(), false),
                ("HDMI-A-1  1920×1080".to_owned(), true),
            ]
        );
        assert_eq!(
            m.screen_menu("ana@box").rows[2].screen.as_deref(),
            Some("HDMI-A-1")
        );
    }

    #[test]
    fn a_saved_screen_not_listed_still_shows_as_the_choice() {
        let mut m = Machines::load(None);
        m.connect("ana@box");
        m.choose_screen("ana@box", Some("DP-2".into()));
        assert_eq!(
            rows(&m, "ana@box"),
            [("Default".to_owned(), false), ("DP-2".to_owned(), true)]
        );
    }
}
