//! Where the log goes. The app has no console, so on Windows tracing writes
//! to `%LOCALAPPDATA%\VexDesk\vexdesk.log`, started afresh each run; with no
//! such folder (Linux) it writes to stderr as before.

use std::ffi::OsString;
use std::fs::File;
use std::path::PathBuf;
use std::sync::Mutex;

use tracing_subscriber::EnvFilter;

/// The log file under the given `%LOCALAPPDATA%`, or `None` without one.
pub fn file_in(local_app_data: Option<OsString>) -> Option<PathBuf> {
    let base = PathBuf::from(local_app_data.filter(|dir| !dir.is_empty())?);
    Some(base.join("VexDesk").join("vexdesk.log"))
}

/// Start logging, and log panics too, which would otherwise go to a stderr
/// no one sees. `RUST_LOG` overrides the default filter.
pub fn init() {
    let filter =
        || EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn,vexdesk=info".into());
    let file = file_in(std::env::var_os("LOCALAPPDATA")).and_then(|path| {
        std::fs::create_dir_all(path.parent()?).ok()?;
        File::create(&path).ok()
    });
    match file {
        Some(file) => tracing_subscriber::fmt()
            .with_env_filter(filter())
            .with_ansi(false)
            .with_writer(Mutex::new(file))
            .init(),
        None => tracing_subscriber::fmt().with_env_filter(filter()).init(),
    }
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("{info}");
        default(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_lives_in_a_vexdesk_folder_under_local_app_data() {
        assert_eq!(
            file_in(Some(r"C:\Users\ana\AppData\Local".into())),
            Some(PathBuf::from(
                r"C:\Users\ana\AppData\Local/VexDesk/vexdesk.log"
            ))
        );
    }

    #[test]
    fn with_no_local_app_data_there_is_no_log_file() {
        assert_eq!(file_in(None), None);
        assert_eq!(file_in(Some("".into())), None);
    }
}
