//! ssh's password prompt, inside the app. `vexdesk` is its own
//! `SSH_ASKPASS` helper: each Session's worker listens on a pipe (a Unix
//! socket elsewhere) of its own, and the ssh it starts runs `vexdesk` with
//! `VEXDESK_ASKPASS` naming that pipe. The helper sends ssh's prompt there
//! and prints the answer for ssh. The worker answers its ssh's first
//! question with the password kept for the Session, if there is one, and
//! puts every other question to the window. ssh asking the same again means
//! the last answer was wrong.
//!
//! The helper proves it was started by this Session's ssh with a token from
//! its environment. A question with no answer (the Session stopped, the
//! window closed) ends the helper with a failure, which ssh takes as no
//! password. Nothing here logs a prompt's answer.

use std::ffi::OsString;
use std::io;
use std::process::ExitCode;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;

/// The variable that names the pipe, and starts `vexdesk` as the helper.
pub const ENDPOINT_VAR: &str = "VEXDESK_ASKPASS";
const TOKEN_VAR: &str = "VEXDESK_ASKPASS_TOKEN";
/// The longest line a helper may send.
const MAX_LINE: u64 = 8192;
/// How long a helper may take to say what it asks.
const TALK_LIMIT: Duration = Duration::from_secs(5);
/// Tries at a pipe that is busy with another helper.
#[cfg(windows)]
const ATTEMPTS: u32 = 20;

/// How ssh reaches the app: the helper to run and the pipe it talks to.
#[derive(Debug, Default, Clone)]
pub struct Askpass {
    pub program: OsString,
    pub endpoint: String,
    pub token: String,
}

impl Askpass {
    /// Make `cmd` (ssh) ask for passwords through the app, never on its
    /// console.
    pub fn set_env(&self, cmd: &mut std::process::Command) {
        cmd.env("SSH_ASKPASS", &self.program)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env(ENDPOINT_VAR, &self.endpoint)
            .env(TOKEN_VAR, &self.token);
    }
}

/// A question from ssh for the window. Dropping `answer` refuses it.
pub struct Question {
    pub prompt: String,
    /// ssh asks the same again: the last answer was wrong.
    pub retry: bool,
    pub answer: oneshot::Sender<String>,
}

/// A Session's end of the helper's pipe.
pub struct Server {
    askpass: Askpass,
    listener: imp::Listener,
}

impl Server {
    /// Listen on a new pipe. Must run inside a tokio runtime.
    pub fn bind() -> io::Result<Self> {
        let token = random_hex();
        let (listener, endpoint) = imp::bind(&random_hex())?;
        Ok(Self {
            askpass: Askpass {
                program: std::env::current_exe()?.into_os_string(),
                endpoint,
                token,
            },
            listener,
        })
    }

    pub fn askpass(&self) -> &Askpass {
        &self.askpass
    }

    /// Answer the helpers until dropped: the first question with `kept`, if
    /// given, every other by `ask`.
    pub async fn serve(self, mut kept: Option<String>, ask: impl Fn(Question)) {
        let Self {
            askpass,
            mut listener,
        } = self;
        let mut first = true;
        // ssh asks the same again when the answer was wrong.
        let mut last: Option<String> = None;
        loop {
            let mut conn = match imp::accept(&mut listener).await {
                Ok(conn) => conn,
                Err(e) => {
                    tracing::warn!("a password prompt could not reach the app: {e}");
                    // A Windows pipe that cannot be made again stays broken.
                    #[cfg(windows)]
                    return;
                    #[cfg(not(windows))]
                    continue;
                }
            };
            let answered = answer(conn.stream(), &askpass.token, |prompt| {
                let retry = last.as_ref() == Some(&prompt);
                last = Some(prompt.clone());
                let (tx, rx) = oneshot::channel();
                match kept.take().filter(|_| std::mem::take(&mut first)) {
                    Some(password) => {
                        let _ = tx.send(password);
                    }
                    None => ask(Question {
                        prompt,
                        retry,
                        answer: tx,
                    }),
                }
                rx
            })
            .await;
            if let Err(e) = answered {
                tracing::warn!("a password prompt went unanswered: {e}");
            }
        }
    }
}

/// Run as ssh's helper: ask the app `prompt` and print its answer. Fails
/// when the app gives none.
pub fn helper(endpoint: OsString, prompt: &str) -> ExitCode {
    let token = std::env::var(TOKEN_VAR).unwrap_or_default();
    let asked = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .and_then(|rt| {
            rt.block_on(async { request(imp::connect(&endpoint).await?, &token, prompt).await })
        });
    match asked {
        Ok(Some(password)) => {
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            match writeln!(out, "{password}").and_then(|()| out.flush()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            }
        }
        _ => ExitCode::FAILURE,
    }
}

/// The helper's side: send the token and the prompt, and wait for the
/// answer, or `None` when the app ends the talk without one.
async fn request<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    token: &str,
    prompt: &str,
) -> io::Result<Option<String>> {
    let mut stream = BufReader::new(stream);
    let line = format!("{token}\n{}\n", escape(prompt));
    stream.get_mut().write_all(line.as_bytes()).await?;
    let mut answer = String::new();
    // The app hangs up (on Windows, with an error) when it has no answer.
    if stream.read_line(&mut answer).await.is_err() {
        return Ok(None);
    }
    Ok(answer.strip_suffix('\n').map(str::to_owned))
}

/// The app's side of one helper: check its token, take its prompt, and send
/// back what `ask` gives for it. A refused question sends nothing.
async fn answer<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    token: &str,
    ask: impl FnOnce(String) -> oneshot::Receiver<String>,
) -> io::Result<()> {
    let mut stream = BufReader::new(stream);
    let mut said = String::new();
    let mut limited = (&mut stream).take(MAX_LINE);
    tokio::time::timeout(TALK_LIMIT, async {
        limited.read_line(&mut said).await?;
        limited.read_line(&mut said).await
    })
    .await
    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    let mut lines = said.split_terminator('\n');
    let (Some(sent), Some(prompt), None) = (lines.next(), lines.next(), lines.next()) else {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    };
    if sent != token || !said.ends_with('\n') {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    let Ok(password) = ask(unescape(prompt)).await else {
        return Ok(());
    };
    stream
        .get_mut()
        .write_all(format!("{password}\n").as_bytes())
        .await?;
    // The helper hangs up once it has read the answer; ours goes after.
    let _ = tokio::time::timeout(TALK_LIMIT, stream.read(&mut [0; 1])).await;
    Ok(())
}

/// A prompt on one line: ssh's can span several.
fn escape(prompt: &str) -> String {
    prompt.replace('\\', "\\\\").replace('\n', "\\n")
}

fn unescape(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
        } else if let Some(c) = chars.next() {
            out.push(if c == 'n' { '\n' } else { c });
        }
    }
    out
}

/// 128 random bits in hex, from the OS-seeded keys of std's hasher.
pub fn random_hex() -> String {
    use std::hash::BuildHasher;
    let state = std::collections::hash_map::RandomState::new();
    format!("{:016x}{:016x}", state.hash_one(1u8), state.hash_one(2u8))
}

#[cfg(windows)]
mod imp {
    use super::*;
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;

    pub struct Listener {
        server: NamedPipeServer,
        path: String,
    }

    /// One helper's talk. Dropping it hangs up on the helper at once, so it
    /// ends: a dropped tokio pipe closes only when the runtime runs again,
    /// and a waiting helper keeps the ssh pipes it inherited open, which the
    /// worker's runtime waits for as it ends.
    pub struct Conn(NamedPipeServer);

    impl Conn {
        pub fn stream(&mut self) -> &mut NamedPipeServer {
            &mut self.0
        }
    }

    impl Drop for Conn {
        fn drop(&mut self) {
            let _ = self.0.disconnect();
        }
    }

    pub fn bind(name: &str) -> io::Result<(Listener, String)> {
        let path = format!(r"\\.\pipe\vexdesk-askpass-{name}");
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&path)?;
        Ok((
            Listener {
                server,
                path: path.clone(),
            },
            path,
        ))
    }

    /// The next helper. A new pipe end waits for the one after it before
    /// this one is answered, so the pipe is never missing.
    pub async fn accept(listener: &mut Listener) -> io::Result<Conn> {
        let connected = listener.server.connect().await;
        let next = ServerOptions::new()
            .reject_remote_clients(true)
            .create(&listener.path)?;
        let pipe = std::mem::replace(&mut listener.server, next);
        connected.map(|()| Conn(pipe))
    }

    pub async fn connect(endpoint: &std::ffi::OsStr) -> io::Result<NamedPipeClient> {
        for _ in 0..ATTEMPTS {
            match ClientOptions::new().open(endpoint) {
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                other => return other,
            }
        }
        Err(io::Error::from(io::ErrorKind::TimedOut))
    }
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::path::PathBuf;
    use tokio::net::{UnixListener, UnixStream};

    /// The socket, removed when the Session ends.
    pub struct Listener {
        listener: UnixListener,
        path: PathBuf,
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    pub fn bind(name: &str) -> io::Result<(Listener, String)> {
        let path = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("vexdesk-askpass-{name}.sock"));
        let listener = UnixListener::bind(&path)?;
        let endpoint = path.to_string_lossy().into_owned();
        Ok((Listener { listener, path }, endpoint))
    }

    /// One helper's talk; dropping it closes the socket at once.
    pub struct Conn(UnixStream);

    impl Conn {
        pub fn stream(&mut self) -> &mut UnixStream {
            &mut self.0
        }
    }

    pub async fn accept(listener: &mut Listener) -> io::Result<Conn> {
        Ok(Conn(listener.listener.accept().await?.0))
    }

    pub async fn connect(endpoint: &std::ffi::OsStr) -> io::Result<UnixStream> {
        UnixStream::connect(endpoint).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    async fn ask(askpass: &Askpass, token: &str, prompt: &str) -> Option<String> {
        let stream = imp::connect(askpass.endpoint.as_ref()).await.unwrap();
        request(stream, token, prompt).await.unwrap()
    }

    #[tokio::test]
    async fn the_kept_password_answers_once_and_the_window_answers_the_rest() {
        let server = Server::bind().unwrap();
        let askpass = server.askpass().clone();
        let (tx, mut questions) = mpsc::unbounded_channel();
        let serving = tokio::spawn(server.serve(Some("kept".into()), move |q| {
            let _ = tx.send(q);
        }));
        let token = askpass.token.clone();

        // The first question takes the kept password; the window sees none.
        assert_eq!(
            ask(&askpass, &token, "ana@box's password: ").await,
            Some("kept".into())
        );
        assert!(questions.try_recv().is_err());

        // ssh asks the same again, so that one was wrong: the window is asked.
        let asking = tokio::spawn({
            let (askpass, token) = (askpass.clone(), token.clone());
            async move { ask(&askpass, &token, "ana@box's password: ").await }
        });
        let q = questions.recv().await.unwrap();
        assert_eq!(q.prompt, "ana@box's password: ");
        assert!(q.retry);
        q.answer.send("typed".into()).unwrap();
        assert_eq!(asking.await.unwrap(), Some("typed".into()));

        // A new question is not a retry. One the window drops (the Session
        // stopped) gets nothing.
        let asking = tokio::spawn({
            let (askpass, token) = (askpass.clone(), token.clone());
            async move { ask(&askpass, &token, "two\nlines \\ here").await }
        });
        let q = questions.recv().await.unwrap();
        assert_eq!(q.prompt, "two\nlines \\ here");
        assert!(!q.retry);
        drop(q);
        assert_eq!(asking.await.unwrap(), None);

        // Without the token, nothing is asked or answered.
        assert_eq!(ask(&askpass, "guess", "pw").await, None);
        assert!(questions.try_recv().is_err());

        // A question pending when the Session ends gets nothing either.
        let asking = tokio::spawn({
            let (askpass, token) = (askpass.clone(), token.clone());
            async move { ask(&askpass, &token, "last").await }
        });
        let pending = questions.recv().await.unwrap();
        serving.abort();
        let _ = serving.await;
        assert_eq!(asking.await.unwrap(), None);
        drop(pending);
    }

    #[tokio::test]
    async fn with_no_kept_password_the_first_question_goes_to_the_window() {
        let server = Server::bind().unwrap();
        let askpass = server.askpass().clone();
        let (tx, mut questions) = mpsc::unbounded_channel();
        tokio::spawn(server.serve(None, move |q| {
            let _ = tx.send(q);
        }));
        let asking = tokio::spawn({
            let askpass = askpass.clone();
            async move { ask(&askpass, &askpass.token, "pw: ").await }
        });
        let q = questions.recv().await.unwrap();
        assert!(!q.retry);
        q.answer.send("p".into()).unwrap();
        assert_eq!(asking.await.unwrap(), Some("p".into()));
    }

    #[test]
    fn every_pipe_has_its_own_name_and_token() {
        assert_ne!(random_hex(), random_hex());
        assert_eq!(random_hex().len(), 32);
    }
}
