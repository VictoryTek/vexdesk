//! Start ssh for the session with no console window, and keep its stderr.
//!
//! The command is upstream's (`gliff_transport::ssh`, which stays as it is;
//! ADR 0002) with two changes. ssh starts with `CREATE_NO_WINDOW`: it still
//! gets a console, just an invisible one, so it must never prompt there.
//! It asks for passwords through `vexdesk` itself instead, as its
//! `SSH_ASKPASS` helper (`SSH_ASKPASS_REQUIRE=force`; see `askpass.rs`),
//! which brings the question into the Machine's tab.
//!
//! stderr carries ssh's own errors and gliff-server's log. Both go to the log
//! file, and the last lines explain a failed connection in the window.
//! stderr is a file, not a pipe: Windows' ssh (OpenSSH_for_Windows 9.5)
//! that has written to a stderr pipe hangs before it starts its askpass
//! helper. The file is deleted as soon as ssh has it open, and read as it
//! grows.

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gliff_transport::SshTarget;

use crate::askpass::{self, Askpass};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;

/// How many of ssh's last stderr lines explain a failure.
const TAIL: usize = 3;
/// How long a failed session waits for ssh's last words.
const LAST_WORDS: Duration = Duration::from_secs(2);
/// How often the stderr file is read for new lines.
const FOLLOW: Duration = Duration::from_millis(100);

/// The running ssh: the session's stdio, and its stderr being read.
pub struct Ssh {
    /// Kills ssh when dropped.
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: Stderr,
}

/// ssh's stderr, logged line by line as it comes, with the last lines kept.
pub struct Stderr {
    tail: Arc<Mutex<Tail>>,
    reader: JoinHandle<()>,
    /// Tells the reader the session is over: it reads what is left, then ends.
    ended: Arc<AtomicBool>,
}

impl Stderr {
    /// `reason`, followed by the last lines ssh wrote before it ended.
    pub async fn explain(self, reason: String) -> String {
        self.ended.store(true, Ordering::Release);
        let _ = tokio::time::timeout(LAST_WORDS, self.reader).await;
        let tail = self.tail.lock().unwrap_or_else(|e| e.into_inner());
        tail.explain(&reason)
    }
}

/// Spawn ssh with `gliff-server --stdio` on the other end, asking for
/// passwords through `askpass`.
pub fn spawn(target: &SshTarget, askpass: &Askpass) -> std::io::Result<Ssh> {
    let path = std::env::temp_dir().join(format!("vexdesk-ssh-{}.log", askpass::random_hex()));
    let writer = std::fs::File::create(&path)?;
    let opened = std::fs::File::open(&path);
    let mut cmd = command(target, host_key_checking_is_default(target), askpass);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(writer)
        .kill_on_drop(true);
    no_window(cmd.as_std_mut());
    let spawned = opened.and_then(|stderr| Ok((cmd.spawn()?, stderr)));
    // The open handles keep it; nothing stays on disk.
    let _ = std::fs::remove_file(&path);
    let (mut child, stderr) = spawned?;
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let tail = Arc::new(Mutex::new(Tail::default()));
    let ended = Arc::new(AtomicBool::new(false));
    let reader = tokio::spawn(read(
        tokio::fs::File::from_std(stderr),
        tail.clone(),
        ended.clone(),
    ));
    Ok(Ssh {
        child,
        stdin,
        stdout,
        stderr: Stderr {
            tail,
            reader,
            ended,
        },
    })
}

/// Log each line of `stderr` and keep the last ones, following the file as
/// it grows until `ended`, and then to its end. Lines are bytes decoded
/// leniently: on Windows some of ssh's errors come in the console's code
/// page, not UTF-8.
async fn read(stderr: impl AsyncRead + Unpin, tail: Arc<Mutex<Tail>>, ended: Arc<AtomicBool>) {
    let mut stderr = BufReader::new(stderr);
    let mut buf = Vec::new();
    loop {
        // Before the read, so what was written before the end is still read.
        let last = ended.load(Ordering::Acquire);
        match stderr.read_until(b'\n', &mut buf).await {
            Ok(n) if n > 0 && buf.ends_with(b"\n") => {}
            // Half a line so far: the rest may follow.
            Ok(n) if n > 0 => continue,
            _ if !last => {
                tokio::time::sleep(FOLLOW).await;
                continue;
            }
            _ if buf.is_empty() => return,
            _ => {}
        }
        let line = strip_ansi(String::from_utf8_lossy(&buf).trim_end());
        tracing::info!(target: "vexdesk::ssh", "{line}");
        tail.lock().unwrap_or_else(|e| e.into_inner()).push(&line);
        buf.clear();
    }
}

/// Upstream's ssh command, with the app as its password prompt.
fn command(target: &SshTarget, accept_new_host: bool, askpass: &Askpass) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.arg("-T")
        .arg("-o")
        .arg("Compression=no")
        .arg("-o")
        .arg("IPQoS=lowdelay")
        .args(&target.ssh_args);
    askpass.set_env(cmd.as_std_mut());
    // No one to answer the host-key prompt: trust a host on first connect,
    // as typing "yes" would. A changed key still fails.
    if accept_new_host {
        cmd.arg("-o").arg("StrictHostKeyChecking=accept-new");
    }
    cmd.arg("--")
        .arg(&target.host)
        .arg(&target.server_bin)
        .arg("--stdio")
        .args(&target.server_args);
    cmd
}

/// Whether ssh's effective StrictHostKeyChecking for this host is the default
/// `ask`, i.e. neither ssh config nor ssh_args set it. As upstream's, but
/// with no console window.
fn host_key_checking_is_default(target: &SshTarget) -> bool {
    let mut cmd = std::process::Command::new("ssh");
    cmd.arg("-G")
        .args(&target.ssh_args)
        .arg("--")
        .arg(&target.host)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    no_window(&mut cmd);
    let Ok(out) = cmd.output() else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l == "stricthostkeychecking ask")
}

/// Start a console program with no console window: the viewer has none
/// for it to share, so Windows would open a new one.
pub(crate) fn no_window(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// The last few non-empty lines ssh wrote.
#[derive(Default)]
struct Tail(VecDeque<String>);

impl Tail {
    fn push(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        if self.0.len() == TAIL {
            self.0.pop_front();
        }
        self.0.push_back(line.to_owned());
    }

    fn explain(&self, reason: &str) -> String {
        std::iter::once(reason)
            .chain(self.0.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// `line` without terminal colour codes (gliff-server's log has them).
fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // ESC [ parameters, ended by a letter.
            if chars.next() == Some('[') {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(cmd: &Command) -> Vec<String> {
        cmd.as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn env(cmd: &Command) -> Vec<(String, String)> {
        cmd.as_std()
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v?.to_str()?.to_owned())))
            .collect()
    }

    #[test]
    fn ssh_asks_for_passwords_through_the_app() {
        let target = SshTarget::new("ana@machine");
        let askpass = Askpass {
            program: "C:/vexdesk.exe".into(),
            endpoint: "pipe-1".into(),
            token: "secret".into(),
        };
        let cmd = command(&target, false, &askpass);
        let env = env(&cmd);
        for pair in [
            ("SSH_ASKPASS", "C:/vexdesk.exe"),
            ("SSH_ASKPASS_REQUIRE", "force"),
            ("VEXDESK_ASKPASS", "pipe-1"),
            ("VEXDESK_ASKPASS_TOKEN", "secret"),
        ] {
            assert!(env.contains(&(pair.0.into(), pair.1.into())), "{pair:?}");
        }
        assert!(!args(&cmd).iter().any(|a| a.contains("BatchMode")));
    }

    #[test]
    fn the_host_cannot_supply_ssh_options() {
        let target = SshTarget::new("-oProxyCommand=touch /tmp/unwanted");
        let args = args(&command(&target, true, &Askpass::default()));
        let host = args.iter().position(|a| *a == target.host).unwrap();
        assert_eq!(args[host - 1], "--");
        assert_eq!(args[host + 1..], ["gliff-server", "--stdio"]);
    }

    #[test]
    fn a_new_host_key_is_accepted_only_when_asked() {
        let target = SshTarget::new("ana@machine");
        assert!(args(&command(&target, true, &Askpass::default()))
            .contains(&"StrictHostKeyChecking=accept-new".into()));
        assert!(!args(&command(&target, false, &Askpass::default()))
            .iter()
            .any(|a| a.starts_with("StrictHostKeyChecking")));
    }

    #[test]
    fn a_failure_is_explained_by_the_last_lines_ssh_wrote() {
        let mut tail = Tail::default();
        for line in [
            "one",
            "",
            "two",
            "  ",
            "three",
            "ssh: Could not resolve hostname x",
        ] {
            tail.push(line);
        }
        assert_eq!(
            tail.explain("connection closed"),
            "connection closed\ntwo\nthree\nssh: Could not resolve hostname x"
        );
    }

    #[tokio::test]
    async fn text_that_is_not_utf8_does_not_stop_the_reading() {
        let tail = Arc::new(Mutex::new(Tail::default()));
        let stderr: &[u8] = b"first\r\nbad \xff\xfe line\nlast words\n";
        read(stderr, tail.clone(), Arc::new(AtomicBool::new(true))).await;
        assert_eq!(
            tail.lock().unwrap().explain("closed"),
            "closed\nfirst\nbad \u{fffd}\u{fffd} line\nlast words"
        );
    }

    #[tokio::test]
    async fn the_file_is_followed_as_ssh_writes_until_the_session_ends() {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!("vexdesk-follow-{}", askpass::random_hex()));
        let mut writer = std::fs::File::create(&path).unwrap();
        let file = tokio::fs::File::open(&path).await.unwrap();
        let _ = std::fs::remove_file(&path);
        let tail = Arc::new(Mutex::new(Tail::default()));
        let ended = Arc::new(AtomicBool::new(false));
        let reader = tokio::spawn(read(file, tail.clone(), ended.clone()));
        writer.write_all(b"one\nhalf").unwrap();
        tokio::time::sleep(FOLLOW * 3).await;
        assert!(!reader.is_finished(), "ssh may write more");
        writer.write_all(b" a line\nlast words").unwrap();
        ended.store(true, Ordering::Release);
        reader.await.unwrap();
        assert_eq!(
            tail.lock().unwrap().explain("closed"),
            "closed\none\nhalf a line\nlast words"
        );
    }

    #[test]
    fn with_nothing_from_ssh_the_reason_stands_alone() {
        assert_eq!(
            Tail::default().explain("connection closed"),
            "connection closed"
        );
    }

    #[test]
    fn colour_codes_are_taken_out_of_the_servers_log() {
        assert_eq!(
            strip_ansi("\x1b[2m2026-11-29T04:34:16Z\x1b[0m \x1b[32m INFO\x1b[0m session up"),
            "2026-11-29T04:34:16Z  INFO session up"
        );
        assert_eq!(strip_ansi("plain"), "plain");
    }
}
