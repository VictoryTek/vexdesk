//! One app per user: a second launch hands its address to the running one,
//! which opens that Machine's tab and comes to the front, and then exits.
//!
//! The running app listens on a named pipe (a Unix socket elsewhere). A
//! launch sends one line, the address or an empty one, and waits for a line
//! back, so it does not exit before the app has it.

use std::io;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

/// The longest line a launch may send.
const MAX_LINE: u64 = 4096;
/// How long one launch may take to say its line.
const TALK_LIMIT: Duration = Duration::from_secs(5);
/// Tries at reaching an app that is starting or ending at the same moment.
const ATTEMPTS: u32 = 5;

/// What a launch is.
pub enum Claim {
    /// No app ran: this one is the app, and listens for later launches.
    First(Listener),
    /// The running app has the address; this launch is done.
    Handed,
}

/// Where later launches reach the app.
pub struct Listener {
    rt: tokio::runtime::Runtime,
    #[cfg(windows)]
    server: tokio::net::windows::named_pipe::NamedPipeServer,
    #[cfg(windows)]
    path: String,
    #[cfg(unix)]
    listener: tokio::net::UnixListener,
}

/// The name the app listens under: one per user and, on Windows, per logon
/// session, so the window opens on the desktop of the one who launched it.
pub fn app_name() -> String {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
        let mut session = 0u32;
        // SAFETY: `session` is a valid place for the id.
        unsafe { ProcessIdToSessionId(std::process::id(), &mut session) };
        let user = std::env::var("USERNAME").unwrap_or_default();
        let user: String = user
            .chars()
            .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .collect();
        format!("vexdesk-{user}-{session}")
    }
    #[cfg(not(windows))]
    {
        let user = std::env::var("USER").unwrap_or_default();
        format!("vexdesk-{user}")
    }
}

/// Become the app named `name`, or hand `address` to the one already
/// running.
pub fn claim(name: &str, address: Option<&str>) -> io::Result<Claim> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    let line = format!("{}\n", address.unwrap_or_default());
    if line.len() as u64 > MAX_LINE || line[..line.len() - 1].contains('\n') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad address"));
    }
    imp::claim(rt, name, &line)
}

impl Listener {
    /// Listen on a thread of its own, telling `on_open` each address a later
    /// launch hands over (`None` for a launch with no address).
    pub fn serve(self, on_open: impl Fn(Option<String>) + Send + 'static) {
        let spawned = std::thread::Builder::new()
            .name("instance".into())
            .spawn(move || imp::serve(self, on_open));
        if let Err(e) = spawned {
            tracing::warn!("cannot listen for later launches: {e}");
        }
    }
}

/// Send `line` and wait for the app to say it has it.
async fn hand<S: AsyncRead + AsyncWrite + Unpin>(stream: S, line: &str) -> io::Result<()> {
    let mut stream = BufReader::new(stream);
    stream.get_mut().write_all(line.as_bytes()).await?;
    let mut ack = String::new();
    tokio::time::timeout(TALK_LIMIT, stream.read_line(&mut ack))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    if ack != "\n" {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    Ok(())
}

/// Take one launch's line and say it arrived.
async fn receive<S: AsyncRead + AsyncWrite + Unpin>(stream: S) -> io::Result<Option<String>> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    let mut limited = (&mut stream).take(MAX_LINE);
    tokio::time::timeout(TALK_LIMIT, limited.read_line(&mut line))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    let Some(address) = line.strip_suffix('\n') else {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    };
    let address = address.trim();
    let address = (!address.is_empty()).then(|| address.to_owned());
    stream.get_mut().write_all(b"\n").await?;
    Ok(address)
}

#[cfg(windows)]
mod imp {
    use super::*;
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY};

    pub(super) fn claim(rt: tokio::runtime::Runtime, name: &str, line: &str) -> io::Result<Claim> {
        let path = format!(r"\\.\pipe\{name}");
        for _ in 0..ATTEMPTS {
            let created = {
                let _in_rt = rt.enter();
                ServerOptions::new().first_pipe_instance(true).create(&path)
            };
            match created {
                Ok(server) => return Ok(Claim::First(Listener { rt, server, path })),
                // The pipe is there: an app runs.
                Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {}
                Err(e) => return Err(e),
            }
            let handed = rt.block_on(async {
                let pipe = ClientOptions::new().open(&path)?;
                // Let the app take the foreground from this launch, which
                // has it.
                // SAFETY: a plain call with no pointers.
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(
                        windows_sys::Win32::UI::WindowsAndMessaging::ASFW_ANY,
                    )
                };
                hand(pipe, line).await
            });
            match handed {
                Ok(()) => return Ok(Claim::Handed),
                // The app is ending, or busy with another launch.
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound
                        || e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) =>
                {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other("the running app does not answer"))
    }

    pub(super) fn serve(listener: Listener, on_open: impl Fn(Option<String>)) {
        let Listener {
            rt,
            mut server,
            path,
        } = listener;
        rt.block_on(async move {
            loop {
                let connected = server.connect().await;
                // A new pipe end for the next launch before this one is
                // answered, so the pipe is never missing. One that failed
                // to connect is dropped, not reused.
                let next = match ServerOptions::new().create(&path) {
                    Ok(next) => next,
                    Err(e) => {
                        tracing::warn!("cannot listen for later launches: {e}");
                        return;
                    }
                };
                let pipe = std::mem::replace(&mut server, next);
                if let Err(e) = connected {
                    tracing::warn!("a launch could not reach the app: {e}");
                    continue;
                }
                match receive(pipe).await {
                    Ok(address) => on_open(address),
                    Err(e) => tracing::warn!("a launch sent nothing usable: {e}"),
                }
            }
        });
    }
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::path::PathBuf;
    use tokio::net::{UnixListener, UnixStream};

    fn socket_path(name: &str) -> PathBuf {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("{name}.sock"))
    }

    pub(super) fn claim(rt: tokio::runtime::Runtime, name: &str, line: &str) -> io::Result<Claim> {
        let path = socket_path(name);
        for _ in 0..ATTEMPTS {
            let handed = rt.block_on(async { hand(UnixStream::connect(&path).await?, line).await });
            match handed {
                Ok(()) => return Ok(Claim::Handed),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                // Left by an app that did not end cleanly.
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    let _ = std::fs::remove_file(&path);
                }
                Err(e) => return Err(e),
            }
            let bound = {
                let _in_rt = rt.enter();
                UnixListener::bind(&path)
            };
            match bound {
                Ok(listener) => return Ok(Claim::First(Listener { rt, listener })),
                // Another launch bound it first: hand to that one.
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => {}
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other("the running app does not answer"))
    }

    pub(super) fn serve(listener: Listener, on_open: impl Fn(Option<String>)) {
        let Listener { rt, listener } = listener;
        rt.block_on(async move {
            loop {
                let stream = match listener.accept().await {
                    Ok((stream, _)) => stream,
                    Err(e) => {
                        tracing::warn!("a launch could not reach the app: {e}");
                        continue;
                    }
                };
                match receive(stream).await {
                    Ok(address) => on_open(address),
                    Err(e) => tracing::warn!("a launch sent nothing usable: {e}"),
                }
            }
        });
    }

    #[cfg(test)]
    pub(super) fn remove(name: &str) {
        let _ = std::fs::remove_file(socket_path(name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn unique_name() -> String {
        format!(
            "vexdesk-test-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        )
        .replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "")
    }

    #[test]
    fn a_second_launch_hands_its_address_to_the_first() {
        let name = unique_name();
        let Claim::First(listener) = claim(&name, None).unwrap() else {
            panic!("nothing runs yet, so the first launch is the app");
        };
        let (tx, rx) = mpsc::channel();
        listener.serve(move |address| {
            let _ = tx.send(address);
        });

        assert!(matches!(
            claim(&name, Some("me@box")).unwrap(),
            Claim::Handed
        ));
        let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(got.as_deref(), Some("me@box"));

        assert!(matches!(claim(&name, None).unwrap(), Claim::Handed));
        let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(got, None);

        #[cfg(unix)]
        imp::remove(&name);
    }
}
