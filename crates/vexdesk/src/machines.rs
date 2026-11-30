//! The Machines model: the tabs, which one is shown, the status of each
//! Session, and the config file. It has no window and no sockets; the
//! window draws it and the workers report to it.
//!
//! The config is `%APPDATA%\VexDesk\config.toml`, in the Linux Viewer's
//! format (`machines`, `open`, `shown`). Until several tabs land, one Session
//! runs at a time.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The config file under the given `%APPDATA%`, or `None` without one.
pub fn config_in(app_data: Option<OsString>) -> Option<PathBuf> {
    let base = PathBuf::from(app_data.filter(|dir| !dir.is_empty())?);
    Some(base.join("VexDesk").join("config.toml"))
}

/// The config file's contents, key for key the Linux Viewer's.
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

/// Where a Machine's Session stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Connected,
    /// The Session ended, with what to tell the user.
    Failed(String),
}

impl Status {
    fn running(&self) -> bool {
        !matches!(self, Status::Failed(_))
    }
}

pub struct Machines {
    /// No file, no saving (a run with no `%APPDATA%`).
    path: Option<PathBuf>,
    config: Config,
    /// This run's tabs, in the order opened.
    tabs: Vec<(String, Status)>,
    /// The tab on screen, or `None` for the start screen.
    shown: Option<String>,
}

impl Machines {
    /// Start with the config at `path`, and no tabs: the start screen.
    pub fn load(path: Option<PathBuf>) -> Self {
        let config = path.as_deref().map(Config::load).unwrap_or_default();
        Self {
            path,
            config,
            tabs: Vec::new(),
            shown: None,
        }
    }

    /// Open a tab for `address` and show it. Returns the Machine to start a
    /// Session for, or `None` when there is nothing to start: a blank
    /// address, a tab whose Session is already running (it is shown), or
    /// another Machine's Session running (one at a time for now). A tab
    /// whose Session ended tries again; other ended tabs give way.
    pub fn connect(&mut self, address: &str) -> Option<String> {
        let machine = address.trim();
        if machine.is_empty() {
            return None;
        }
        if let Some((_, status)) = self.tabs.iter().find(|(m, _)| m == machine) {
            if status.running() {
                self.show(Some(machine));
                return None;
            }
        } else if self.tabs.iter().any(|(_, s)| s.running()) {
            return None;
        }
        self.tabs.retain(|(m, _)| m == machine);
        match self.tabs.first_mut() {
            Some((_, status)) => *status = Status::Connecting,
            None => self.tabs.push((machine.to_owned(), Status::Connecting)),
        }
        self.show(Some(machine));
        Some(machine.to_owned())
    }

    /// Show a tab, or the start screen with `None`. An unknown Machine is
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

    /// The tab on screen, or `None` for the start screen.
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

    /// Whether some tab's Session is running, so no other can start.
    pub fn running(&self) -> bool {
        self.tabs.iter().any(|(_, s)| s.running())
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
        assert!(m.running());
        m.set_status("ana@box", Status::Connected);
        assert_eq!(m.status("ana@box"), Some(&Status::Connected));
        m.set_status("ana@box", Status::Failed("refused".into()));
        assert_eq!(m.status("ana@box"), Some(&Status::Failed("refused".into())));
        assert!(!m.running());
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
    fn one_session_runs_at_a_time() {
        let mut m = Machines::load(None);
        m.connect("ana@box");
        assert_eq!(m.connect("bo@box"), None);
        assert_eq!(tabs(&m).len(), 1);
        assert_eq!(m.shown(), Some("ana@box"));
        // Once it ends, its tab gives way to the next Machine.
        m.set_status("ana@box", Status::Failed("refused".into()));
        assert_eq!(m.connect("bo@box"), Some("bo@box".to_owned()));
        assert_eq!(tabs(&m), vec![("bo@box".to_owned(), Status::Connecting)]);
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
        assert_eq!(m.shown(), None, "no restore yet: the start screen shows");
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
}
