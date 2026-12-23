//! The network and decode worker: run `gliff-server --stdio` over ssh, speak
//! the protocol, decode the stream on the CPU (4:4:4 sent as two 4:2:0
//! streams, or a single 4:2:0 one) and hand finished pictures to the window.
//! Input flows the other way as `ClientMsg`s.

use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use gliff_proto::clipboard::CHUNK;
use gliff_proto::{
    features, is_incompatible, version_mismatch, ChromaMode, ClientCaps, ClientMsg, Codec,
    ServerMsg, VideoPipeline, ERROR_ENDED_BY_HOST, ERROR_SETUP, FEATURE_CLIENT_REPEAT,
    FEATURE_LOCK_STATE, PROTOCOL_VERSION,
};
use gliff_sw::{BgraFrame, Decoder};
use gliff_transport::clipboard::progress::Progress;
use gliff_transport::clipboard::{outbound_channel, Side, Transfers};
use gliff_transport::{Framed, SshTarget};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::sync::watch;

use crate::askpass::{self, Question};
use crate::clip::{Bridge, FromWin, WinTx};
use crate::cursor::{payload_fits, CursorShape};
use crate::layout;
use crate::machines::Screen;
use crate::ssh;

#[cfg(test)]
mod fake;

/// What the window may be asked to decode: the largest stream we advertise.
const MAX_STREAM: (u32, u32) = (3840, 2160);
/// The CPU decoder holds the first picture of a High-profile stream until
/// the next access unit; a still screen sends none, so drain it after this.
const IDLE_DRAIN: Duration = Duration::from_millis(150);
/// How often the stats overlay's line is sent.
const REPORT_EVERY: Duration = Duration::from_secs(1);
/// How long the last messages (Bye) get to leave before the worker ends.
const FLUSH_WAIT: Duration = Duration::from_secs(1);
/// How long a failed write waits for a notice the server sent before it
/// closed, as in the Linux Viewer.
const LAST_NOTICE_WAIT: Duration = Duration::from_millis(200);

/// The geometry a picture was encoded under, which the window needs to map
/// the pointer. It travels with the picture so the two never disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Stream size in physical pixels.
    pub stream: (u32, u32),
    /// The size the stream is stretched to before it is fitted to the window.
    pub view: (u32, u32),
    /// Effective stream scale x1000.
    pub scale_milli: u32,
}

/// A Session's last second of video, for the stats overlay.
#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    /// The server's tier, then this viewer's: "GPU→CPU".
    pub video: String,
    pub fps: f32,
    pub mbit: f32,
    /// The mean decode time of a picture.
    pub decode_ms: f32,
    /// The server's frame-rate ceiling.
    pub fps_cap: u32,
}

impl Stats {
    /// The overlay's line, as the Linux Viewer writes it, with the size of
    /// the picture on screen (`geometry`).
    pub fn line(&self, geometry: Option<Geometry>) -> String {
        let (stream, view) = geometry.map_or(((0, 0), (0, 0)), |g| (g.stream, g.view));
        let size = if stream == view {
            format!("{}x{}", stream.0, stream.1)
        } else {
            format!("{}x{} → {}x{}", stream.0, stream.1, view.0, view.1)
        };
        let Self {
            video,
            fps,
            mbit,
            decode_ms,
            fps_cap,
        } = self;
        format!(
            "{video}  {fps:.0} fps  {mbit:.1} Mbit/s  decode {decode_ms:.1} ms  {size} @{fps_cap}"
        )
    }
}

pub struct Picture {
    pub bgra: BgraFrame,
    pub geometry: Geometry,
}

/// The newest picture not yet shown. A slow window skips pictures, it never
/// queues them.
pub type Slot = Arc<Mutex<Option<Picture>>>;

/// The newest cursor shape not yet taken: a newer one replaces it.
pub type CursorSlot = Arc<Mutex<Option<CursorShape>>>;

pub enum UiEvent {
    /// A new picture waits in the slot.
    Frame,
    /// A new cursor shape waits in the cursor slot.
    Cursor,
    Connected {
        headless: bool,
        /// The stats line until the first stats arrive.
        video: String,
        /// The host's screens, without any Session's Private screen.
        screens: Vec<Screen>,
    },
    /// The last second's stats.
    Stats(Stats),
    /// A line for the tab, or `None` to clear it.
    Notice(Option<String>),
    /// ssh asks for a password (or a passphrase, or a yes).
    Ask(Question),
    /// A paste from the remote that takes a while, as it goes, until a
    /// final state.
    Transfer { id: u32, progress: Progress },
    /// The worker ended, with the reason if it failed.
    Closed(Option<String>),
    /// The worker ended on a server it cannot work with, with why: trying
    /// again cannot help.
    Incompatible(String),
    /// The worker ended because the host ended the Session, with the
    /// server's words: it is not tried again by itself.
    EndedByHost(String),
    /// The worker ended because the screen it asked for is not there.
    ScreenGone,
}

/// The two ends cannot work together (another protocol version, or a
/// server `Error` in the incompatible range), so reconnecting cannot help.
#[derive(Debug)]
struct Incompatible(String);

impl std::fmt::Display for Incompatible {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Incompatible {}

/// The host ended the Session on purpose, so it must not come back by itself.
#[derive(Debug)]
struct EndedByHost(String);

impl std::fmt::Display for EndedByHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EndedByHost {}

/// The server has no screen by the name asked for.
#[derive(Debug)]
struct ScreenGone;

impl std::fmt::Display for ScreenGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the screen is gone")
    }
}

impl std::error::Error for ScreenGone {}

/// Whether `name` is a screen to offer: a plain connector name, since it
/// goes on ssh's remote command line, and no Session's Private screen
/// (`gliff-N`, or Mutter's `Meta-N` for another Session's on GNOME).
pub fn is_screen_name(name: &str) -> bool {
    !name.starts_with("gliff-")
        && !name.starts_with("Meta-")
        && !name.starts_with('-')
        && !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// The error for a server `Error` after which the Session is not tried again,
/// or `None` for one that is.
fn final_error(code: u16, message: &str) -> Option<anyhow::Error> {
    if is_incompatible(code) {
        Some(Incompatible(message.to_owned()).into())
    } else if code == ERROR_ENDED_BY_HOST {
        Some(EndedByHost(message.to_owned()).into())
    } else {
        None
    }
}

/// The error a server `Error` ends a connected Session with.
fn server_error(code: u16, message: &str) -> anyhow::Error {
    final_error(code, message).unwrap_or_else(|| anyhow::anyhow!("server error {code}: {message}"))
}

/// Where the worker's events go: the window's event loop, or a test's channel.
#[derive(Clone)]
enum Sink {
    Window(Arc<dyn Fn(UiEvent) + Send + Sync>),
    #[cfg(test)]
    Recorder(tokio::sync::mpsc::UnboundedSender<UiEvent>),
}

impl Sink {
    fn send(&self, event: UiEvent) {
        match self {
            Sink::Window(send) => send(event),
            #[cfg(test)]
            Sink::Recorder(tx) => {
                let _ = tx.send(event);
            }
        }
    }
}

/// Everything the worker reports to the window.
#[derive(Clone)]
pub struct Ui {
    sink: Sink,
    slot: Slot,
    /// Set while a `UiEvent::Frame` is on its way, so a fast stream cannot
    /// flood the event loop.
    notified: Arc<AtomicBool>,
    cursor: CursorSlot,
}

impl Ui {
    /// A `Ui` whose events go to the window by `send`.
    pub fn new(
        send: impl Fn(UiEvent) + Send + Sync + 'static,
    ) -> (Self, Slot, Arc<AtomicBool>, CursorSlot) {
        Self::with_sink(Sink::Window(Arc::new(send)))
    }

    /// A `Ui` with no window: its events go to `events`.
    #[cfg(test)]
    fn recording(
        events: tokio::sync::mpsc::UnboundedSender<UiEvent>,
    ) -> (Self, Slot, Arc<AtomicBool>, CursorSlot) {
        Self::with_sink(Sink::Recorder(events))
    }

    fn with_sink(sink: Sink) -> (Self, Slot, Arc<AtomicBool>, CursorSlot) {
        let slot = Slot::default();
        let notified = Arc::new(AtomicBool::new(false));
        let cursor = CursorSlot::default();
        let ui = Self {
            sink,
            slot: slot.clone(),
            notified: notified.clone(),
            cursor: cursor.clone(),
        };
        (ui, slot, notified, cursor)
    }

    /// Hand a cursor shape to the window. Only the first shape after the
    /// window last took one sends a notice, so a burst queues nothing.
    fn publish_cursor(&self, shape: CursorShape) {
        let first = self
            .cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(shape)
            .is_none();
        if first {
            self.sink.send(UiEvent::Cursor);
        }
    }

    fn publish(&self, picture: Picture) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(picture);
        if !self.notified.swap(true, Ordering::AcqRel) {
            self.sink.send(UiEvent::Frame);
        }
    }

    fn send(&self, event: UiEvent) {
        self.sink.send(event);
    }
}

/// How long the Machine is given to take copied files that were just offered
/// before the Ctrl+V that follows is sent.
const RELEASE_WAIT: Duration = Duration::from_millis(250);

/// Spots the input that pastes: Ctrl+V. Nothing else does, as the Machine
/// starts fetching copied files as soon as they are on offer, and a menu
/// opened by a click would have to be given them before it is known to be
/// used for Paste. Codes are evdev's.
#[derive(Default)]
struct PasteIntent {
    ctrl: u8,
}

impl PasteIntent {
    const CTRL: [u32; 2] = [29, 97];
    const V: u32 = 47;

    /// Take note of `m`, and say whether it starts a paste.
    fn is_paste(&mut self, m: &ClientMsg) -> bool {
        let ClientMsg::Key { keycode, pressed } = *m else {
            return false;
        };
        if Self::CTRL.contains(&keycode) {
            self.ctrl = if pressed {
                self.ctrl.saturating_add(1)
            } else {
                self.ctrl.saturating_sub(1)
            };
            return false;
        }
        pressed && keycode == Self::V && self.ctrl > 0
    }
}

/// The session's two ends of the clipboard thread, and whether its tab is
/// shown, which decides if the local clipboard is offered.
pub struct ClipLink {
    pub events: UnboundedReceiver<FromWin>,
    pub win: WinTx,
    pub shown: watch::Receiver<bool>,
    /// The tab's Cancel: stop the pastes in progress.
    pub cancel: UnboundedReceiver<()>,
    /// Clipboard sharing is on. Off, nothing crosses in either direction.
    pub share: bool,
}

/// Run the worker on its own thread. It ends when the connection does, or
/// when `input` is closed. `password`, kept from an earlier connect, answers
/// ssh's first question.
pub fn spawn(
    target: SshTarget,
    password: Option<String>,
    ui: Ui,
    input: UnboundedReceiver<ClientMsg>,
    clip: ClipLink,
    layout: watch::Receiver<layout::Layout>,
    screen: Option<String>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("vexdesk-net".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    ui.send(UiEvent::Closed(Some(format!("runtime: {e}"))));
                    return;
                }
            };
            // The clipboard engine runs its tasks on this thread.
            let local = tokio::task::LocalSet::new();
            let result = rt.block_on(local.run_until(async {
                let askpass = askpass::Server::bind().context("cannot listen for ssh's prompts")?;
                let ssh = ssh::spawn(&target, askpass.askpass()).context("cannot run ssh")?;
                // Answers ssh until the worker ends, which drops the task.
                let asker = ui.clone();
                tokio::task::spawn_local(
                    askpass.serve(password, move |q| asker.send(UiEvent::Ask(q))),
                );
                // `ssh.child` stays alive until the session ends; dropping it
                // kills ssh.
                let _child = ssh.child;
                let screen = screen.as_deref();
                match session(ssh.stdout, ssh.stdin, &ui, input, clip, layout, screen).await {
                    Ok(()) => Ok(()),
                    Err(e)
                        if e.is::<Incompatible>()
                            || e.is::<EndedByHost>()
                            || e.is::<ScreenGone>() =>
                    {
                        Err(e)
                    }
                    // ssh's own words say why, when the connection is all
                    // the session saw end.
                    Err(e) => Err(anyhow::anyhow!(ssh.stderr.explain(format!("{e:#}")).await)),
                }
            }));
            ui.send(result.map_or_else(closed_by, |()| UiEvent::Closed(None)));
        })
}

/// The event for a worker that ended on `e`.
fn closed_by(e: anyhow::Error) -> UiEvent {
    if e.is::<ScreenGone>() {
        return UiEvent::ScreenGone;
    }
    e.downcast::<Incompatible>()
        .map(|Incompatible(message)| UiEvent::Incompatible(message))
        .or_else(|e| {
            e.downcast::<EndedByHost>()
                .map(|EndedByHost(message)| UiEvent::EndedByHost(message))
        })
        .unwrap_or_else(|e| UiEvent::Closed(Some(format!("{e:#}"))))
}

struct Config {
    geometry: Geometry,
    chroma: ChromaMode,
}

impl Config {
    fn new(
        stream: (u32, u32),
        chroma: ChromaMode,
        scale_milli: u32,
        view: (u32, u32),
    ) -> Result<Self> {
        let sane = |(w, h): (u32, u32)| w > 0 && h > 0 && w <= MAX_STREAM.0 && h <= MAX_STREAM.1;
        if !sane(stream) || !sane(view) || scale_milli == 0 {
            bail!("server sent a stream of {stream:?} (view {view:?}, scale {scale_milli})");
        }
        if !matches!(chroma, ChromaMode::Dual420 | ChromaMode::Single420) {
            bail!("server sent {chroma:?}, but this viewer decodes only Dual420 and Single420");
        }
        Ok(Self {
            geometry: Geometry {
                stream,
                view,
                scale_milli,
            },
            chroma,
        })
    }

    /// A decoder for this stream: two decoders and the 4:4:4 recombine for
    /// `Dual420`, one for `Single420`.
    fn decoder(&self) -> Result<Decoder> {
        let (w, h) = self.geometry.stream;
        Decoder::new(self.chroma == ChromaMode::Dual420, w, h).context("video decoder")
    }

    /// Whether the coded stream changed, which needs a new decoder; a change
    /// of scale or view alone does not.
    fn recodes(&self, next: &Config) -> bool {
        self.geometry.stream != next.geometry.stream || self.chroma != next.chroma
    }
}

/// Track held keys for a server without `client-repeat`, returning true for
/// auto-repeat presses that should be dropped.
fn is_legacy_repeat(held_keys: &mut BTreeSet<u32>, keycode: u32, pressed: bool) -> bool {
    if pressed {
        !held_keys.insert(keycode)
    } else {
        held_keys.remove(&keycode);
        false
    }
}

async fn session<R, W>(
    rd: R,
    wr: W,
    ui: &Ui,
    mut input: UnboundedReceiver<ClientMsg>,
    mut clip: ClipLink,
    mut layout: watch::Receiver<layout::Layout>,
    // The screen named on the server's command line, if any.
    screen: Option<&str>,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut reader = Framed::new(rd);
    let mut writer = Framed::new(wr);

    // Keys go by position; the keymap the server reads them with is the
    // window's Windows layout, in XKB. A switch from here on is sent
    // once the session is up.
    let mut keymap = layout::keymap(&layout.borrow_and_update());
    if keymap.notice.is_some() {
        ui.send(UiEvent::Notice(keymap.notice.clone()));
    }
    writer
        .write_msg(&ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            keymap: keymap.text.clone(),
            caps: ClientCaps {
                codecs: vec![Codec::H264],
                max_width: MAX_STREAM.0,
                max_height: MAX_STREAM.1,
                // 4:4:4 first, for sharp text; a server that cannot send it
                // falls back to plain 4:2:0.
                chroma: vec![ChromaMode::Dual420, ChromaMode::Single420],
                features: features(),
            },
        })
        .await?;

    // The server may Ping between HelloAck and StreamConfig; answer at once.
    // Closing the window cancels the wait (ssh may be at a password prompt);
    // input typed before the connection is up is dropped.
    let handshake = async {
        let mut got_ack = false;
        let mut headless = false;
        let mut server_locks = false;
        let mut server_client_repeat = false;
        let mut screens = Vec::new();
        loop {
            match reader.read_msg::<ServerMsg>().await? {
                ServerMsg::HelloAck {
                    version,
                    session,
                    features,
                    outputs,
                } => {
                    if version != PROTOCOL_VERSION {
                        let why = version_mismatch(PROTOCOL_VERSION, version);
                        return Err(Incompatible(why.into()).into());
                    }
                    headless = session.headless;
                    server_locks = features.iter().any(|f| f == FEATURE_LOCK_STATE);
                    server_client_repeat = features.iter().any(|f| f == FEATURE_CLIENT_REPEAT);
                    screens = outputs
                        .into_iter()
                        .filter(|o| is_screen_name(&o.name))
                        .map(|o| Screen {
                            name: o.name,
                            width: o.width,
                            height: o.height,
                        })
                        .collect();
                    got_ack = true;
                }
                ServerMsg::Ping { t } => writer.write_msg(&ClientMsg::Pong { t }).await?,
                ServerMsg::StreamConfig {
                    width,
                    height,
                    chroma,
                    scale_milli,
                    view_width,
                    view_height,
                    pipeline,
                    fps_cap,
                    ..
                } if got_ack => {
                    let cfg = Config::new(
                        (width, height),
                        chroma,
                        scale_milli,
                        (view_width, view_height),
                    )?;
                    return Ok::<_, anyhow::Error>((
                        cfg,
                        headless,
                        server_locks,
                        server_client_repeat,
                        pipeline,
                        fps_cap,
                        screens,
                    ));
                }
                // gliff-server's words for a `--output` it cannot find.
                ServerMsg::Error { code, message, .. }
                    if code == ERROR_SETUP
                        && screen.is_some_and(|s| message == format!("no output {s}")) =>
                {
                    return Err(ScreenGone.into())
                }
                ServerMsg::Error { code, message, .. } => {
                    return Err(final_error(code, &message)
                        .unwrap_or_else(|| anyhow::anyhow!("server: {message}")))
                }
                other => bail!("unexpected message before StreamConfig: {other:?}"),
            }
        }
    };
    let (mut cfg, headless, server_locks, server_client_repeat, pipeline, mut fps_cap, screens) = tokio::select! {
        done = handshake => done?,
        _ = async { while input.recv().await.is_some() {} } => return Ok(()),
    };
    let mut decoder = cfg.decoder()?;
    tracing::info!(?cfg.geometry, headless, "connected");
    let mut video = tier_label(pipeline);
    ui.send(UiEvent::Connected {
        headless,
        video: video.clone(),
        screens,
    });

    // Writes run on their own task so reading never waits on a write.
    let (out_tx, mut out_rx) = unbounded_channel::<(ClientMsg, Bytes)>();
    let mut writes = tokio::spawn(async move {
        while let Some((m, payload)) = out_rx.recv().await {
            if payload.is_empty() {
                writer.write_msg(&m).await?;
            } else {
                writer.write_msg_with_payloads(&m, &[&payload]).await?;
            }
        }
        Ok::<(), gliff_transport::Error>(())
    });
    // Clipboard transfers write through the same channel, in chunks. With
    // sharing off there is no bridge, so nothing is offered or taken.
    let bridge = clip.share.then(|| {
        let (clip_out_tx, mut clip_out_rx) = outbound_channel();
        let out_tx = out_tx.clone();
        tokio::task::spawn_local(async move {
            while let Some((m, payload)) = clip_out_rx.recv().await {
                if out_tx.send((ClientMsg::from(m), payload)).is_err() {
                    break;
                }
            }
        });
        let shown = *clip.shown.borrow_and_update();
        let reporter = ui.clone();
        Bridge::new(
            Transfers::new(clip_out_tx, Side::Client),
            clip.win.clone(),
            shown,
            move |id, progress| reporter.send(UiEvent::Transfer { id, progress }),
        )
    });
    // Nothing is offered at connect, only copies made from now on. The
    // Machine offers its own clipboard at session start, and an offer of
    // ours would cross it: each side would take the other's, and the
    // Machine's read of ours (Mutter reads a new selection at once) would
    // be cut off, which it shows as a failed paste. So changes from before
    // the session was up are dropped.
    while clip.events.try_recv().is_ok() {}
    let mut clip_open = true;
    let mut shown_open = true;
    let mut cancel_open = true;
    let mut layout_open = true;
    // The window's input joins the same channel. When the window closes its
    // end, the session is over.
    let (ui_gone_tx, mut ui_gone) = tokio::sync::oneshot::channel::<()>();
    {
        let out_tx = out_tx.clone();
        let bridge = bridge.clone();
        tokio::task::spawn_local(async move {
            let mut intent = PasteIntent::default();
            let mut held_keys = BTreeSet::new();
            while let Some(m) = input.recv().await {
                if matches!(m, ClientMsg::Locks { .. }) && !server_locks {
                    continue;
                }
                // A server without `client-repeat` repeats held keys itself.
                if let ClientMsg::Key { keycode, pressed } = m {
                    if !server_client_repeat && is_legacy_repeat(&mut held_keys, keycode, pressed) {
                        continue;
                    }
                }
                // Copied files go to the Machine only when a paste is about
                // to happen; it then needs a moment to take them before the
                // Ctrl+V reaches it.
                if intent.is_paste(&m) && bridge.as_ref().is_some_and(|b| b.release_files()) {
                    tokio::time::sleep(RELEASE_WAIT).await;
                }
                if out_tx.send((m, Bytes::new())).is_err() {
                    return;
                }
            }
            let _ = ui_gone_tx.send(());
        });
    }

    let mut drain_at = tokio::time::Instant::now() + IDLE_DRAIN;
    let mut logged_first = false;
    // The stats of the second so far, counted as the Linux Viewer counts
    // them: decoded pictures, received bytes, and their decode time.
    let mut frames_since = 0u32;
    let mut bytes_since = 0u64;
    let mut decode_ms_acc = 0f32;
    let mut last_report = Instant::now();
    let mut report_at = tokio::time::Instant::now() + REPORT_EVERY;
    // Geometry of the access units inside the decoder, oldest first: the CPU
    // decoder returns the PREVIOUS unit's picture, and a scale-only config
    // can land in between, so a picture takes the geometry it was sent under.
    let mut in_decoder: VecDeque<Geometry> = VecDeque::new();
    let publish = |bgra: BgraFrame, geometry: Geometry, logged: &mut bool| {
        if !*logged {
            tracing::info!("first frame decoded");
            *logged = true;
        }
        ui.publish(Picture { bgra, geometry });
    };
    loop {
        let read = tokio::select! {
            read = reader.read_msg::<ServerMsg>() => read,
            _ = &mut ui_gone => {
                // Let the Bye the window queued leave before ssh is killed.
                drop(out_tx);
                let _ = tokio::time::timeout(FLUSH_WAIT, &mut writes).await;
                return Ok(());
            }
            written = &mut writes => {
                let Err(e) = written.context("writer task")?.context("write to server") else {
                    return Ok(());
                };
                // A server that ended the session may close before its notice
                // is read here, so read what it left before calling it a drop.
                let notice = async {
                    loop {
                        if let ServerMsg::Error { code, message, .. } = reader.read_msg().await? {
                            return Ok::<_, gliff_transport::Error>(server_error(code, &message));
                        }
                    }
                };
                return Err(match tokio::time::timeout(LAST_NOTICE_WAIT, notice).await {
                    Ok(Ok(notice)) => notice,
                    _ => e,
                });
            }
            event = clip.events.recv(), if clip_open => {
                match event {
                    Some(event) => {
                        if let Some(bridge) = &bridge {
                            bridge.on_win(event);
                        }
                    }
                    None => clip_open = false,
                }
                continue;
            }
            changed = clip.shown.changed(), if shown_open => {
                match changed {
                    Ok(()) => {
                        let shown = *clip.shown.borrow_and_update();
                        if let Some(bridge) = &bridge {
                            bridge.set_shown(shown);
                        }
                    }
                    Err(_) => shown_open = false,
                }
                continue;
            }
            cancel = clip.cancel.recv(), if cancel_open => {
                match cancel {
                    Some(()) => {
                        if let Some(bridge) = &bridge {
                            bridge.cancel_pastes();
                        }
                    }
                    None => cancel_open = false,
                }
                continue;
            }
            changed = layout.changed(), if layout_open => {
                if changed.is_err() {
                    layout_open = false;
                    continue;
                }
                let next = layout::keymap(&layout.borrow_and_update());
                if next.text != keymap.text {
                    tracing::info!(layout = %layout.borrow().klid, "keyboard layout switched");
                    let msg = ClientMsg::Keymap { keymap: next.text.clone() };
                    let _ = out_tx.send((msg, Bytes::new()));
                }
                if next.notice != keymap.notice {
                    ui.send(UiEvent::Notice(next.notice.clone()));
                }
                keymap = next;
                continue;
            }
            // On a timer, so a still screen, which sends nothing, shows 0 fps.
            _ = tokio::time::sleep_until(report_at) => {
                let secs = last_report.elapsed().as_secs_f32();
                ui.send(UiEvent::Stats(Stats {
                    video: video.clone(),
                    fps: frames_since as f32 / secs,
                    mbit: bytes_since as f32 * 8.0 / 1_000_000.0 / secs,
                    decode_ms: if frames_since > 0 {
                        decode_ms_acc / frames_since as f32
                    } else {
                        0.0
                    },
                    fps_cap,
                }));
                frames_since = 0;
                bytes_since = 0;
                decode_ms_acc = 0.0;
                last_report = Instant::now();
                report_at = tokio::time::Instant::now() + REPORT_EVERY;
                continue;
            }
            _ = tokio::time::sleep_until(drain_at), if decoder.has_pending() => {
                drain_at = tokio::time::Instant::now() + IDLE_DRAIN;
                match decoder.flush() {
                    Ok(Some(frame)) => {
                        let geometry = in_decoder.pop_front().unwrap_or(cfg.geometry);
                        publish(frame, geometry, &mut logged_first);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        in_decoder.clear();
                        tracing::warn!(error = %e, "idle drain failed; requesting keyframe");
                        let _ = out_tx.send((ClientMsg::RequestKeyframe, Bytes::new()));
                    }
                }
                continue;
            }
        };
        let msg = match read {
            Ok(m) => m,
            Err(gliff_transport::Error::Closed) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        match msg {
            ServerMsg::VideoFrame {
                frame_id,
                data_len,
                aux_len,
                ..
            } => {
                let main = reader.read_payload(data_len).await?;
                let aux = if aux_len > 0 {
                    reader.read_payload(aux_len).await?
                } else {
                    Bytes::new()
                };
                drain_at = tokio::time::Instant::now() + IDLE_DRAIN;
                bytes_since += u64::from(data_len) + u64::from(aux_len);
                in_decoder.push_back(cfg.geometry);
                let t0 = Instant::now();
                let decoded = decoder.decode(&main, &aux);
                let dec_ms = t0.elapsed().as_secs_f32() * 1000.0;
                // Ack at once so the server keeps pacing.
                let _ = out_tx.send((
                    ClientMsg::FrameAck {
                        frame_id,
                        decoded_at_ms: now_ms(),
                    },
                    Bytes::new(),
                ));
                match decoded {
                    Ok(Some(frame)) => {
                        let geometry = in_decoder.pop_front().unwrap_or(cfg.geometry);
                        publish(frame, geometry, &mut logged_first);
                        frames_since += 1;
                        decode_ms_acc += dec_ms;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        in_decoder.clear();
                        tracing::warn!(error = %e, "decode error; requesting keyframe");
                        let _ = out_tx.send((ClientMsg::RequestKeyframe, Bytes::new()));
                    }
                }
            }
            ServerMsg::StreamConfig {
                width,
                height,
                chroma,
                scale_milli,
                view_width,
                view_height,
                pipeline,
                fps_cap: cap,
                ..
            } => {
                video = tier_label(pipeline);
                fps_cap = cap;
                let next = Config::new(
                    (width, height),
                    chroma,
                    scale_milli,
                    (view_width, view_height),
                )?;
                if cfg.recodes(&next) {
                    decoder = next.decoder()?;
                    in_decoder.clear();
                }
                cfg = next;
            }
            ServerMsg::Ping { t } => {
                let _ = out_tx.send((ClientMsg::Pong { t }, Bytes::new()));
            }
            ServerMsg::Error { code, message, .. } => {
                return Err(server_error(code, &message));
            }
            ServerMsg::CursorShape {
                width,
                height,
                hot_x,
                hot_y,
                argb_len,
                ..
            } => {
                // A payload that is not exactly the pixels is skipped by the
                // next read and shown as "no usable shape".
                let bgra = if payload_fits(width, height, argb_len) {
                    reader.read_payload(argb_len).await?.to_vec()
                } else {
                    Vec::new()
                };
                ui.publish_cursor(CursorShape {
                    width,
                    height,
                    hot_x,
                    hot_y,
                    bgra,
                });
            }
            other => {
                // Clipboard messages go to the bridge; the cursor position
                // is not needed (the window's own pointer is the cursor).
                if let Ok(clip_msg) = other.into_clipboard() {
                    let payload = match &clip_msg {
                        gliff_proto::ClipboardMsg::Data { data_len, .. } => {
                            if *data_len as usize > CHUNK {
                                bail!("clipboard chunk of {data_len} bytes exceeds the limit");
                            }
                            reader.read_payload(*data_len).await?
                        }
                        _ => Bytes::new(),
                    };
                    if let Some(bridge) = &bridge {
                        // A tab switch still waiting its turn above counts
                        // first, so a Machine just left takes nothing.
                        bridge.set_shown(*clip.shown.borrow());
                        bridge.on_peer(clip_msg, payload);
                    }
                }
            }
        }
    }
}

/// The tiers in use, server then this viewer's CPU decoder, as the Linux
/// Viewer's stats line shows them: "GPU→CPU".
fn tier_label(pipeline: Option<VideoPipeline>) -> String {
    let server = pipeline.map_or("?", |p| match p {
        VideoPipeline::Gpu => "GPU",
        VideoPipeline::Cpu => "CPU",
    });
    format!("{server}→CPU")
}

fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clip::ToWin;
    use crate::layout::keymap_text;

    const US: &str = "00000409";
    const GERMAN: &str = "00000407";

    #[test]
    fn only_ctrl_v_is_a_paste() {
        let mut i = PasteIntent::default();
        let key = |keycode, pressed| ClientMsg::Key { keycode, pressed };
        // V alone is typing; with Ctrl it pastes, and not once Ctrl is up.
        assert!(!i.is_paste(&key(47, true)));
        assert!(!i.is_paste(&key(29, true)));
        assert!(i.is_paste(&key(47, true)));
        assert!(!i.is_paste(&key(47, false)));
        assert!(!i.is_paste(&key(29, false)));
        assert!(!i.is_paste(&key(47, true)));
        // The right Ctrl too.
        assert!(!i.is_paste(&key(97, true)));
        assert!(i.is_paste(&key(47, true)));
        assert!(!i.is_paste(&key(97, false)));
        // Not Shift+Insert, nor a click.
        assert!(!i.is_paste(&key(54, true)));
        assert!(!i.is_paste(&key(110, true)));
        for button in [272, 273] {
            let click = ClientMsg::PointerButton {
                button,
                pressed: true,
            };
            assert!(!i.is_paste(&click));
        }
    }

    #[test]
    fn the_stats_line_reads_as_on_linux() {
        let stats = Stats {
            video: "GPU→CPU".into(),
            fps: 59.6,
            mbit: 12.34,
            decode_ms: 3.21,
            fps_cap: 60,
        };
        let at = |stream, view| Geometry {
            stream,
            view,
            scale_milli: 1000,
        };
        assert_eq!(
            stats.line(Some(at((1920, 1080), (1920, 1080)))),
            "GPU→CPU  60 fps  12.3 Mbit/s  decode 3.2 ms  1920x1080 @60"
        );
        assert_eq!(
            stats.line(Some(at((1280, 720), (1920, 1080)))),
            "GPU→CPU  60 fps  12.3 Mbit/s  decode 3.2 ms  1280x720 → 1920x1080 @60"
        );
        // No picture yet.
        assert_eq!(
            stats.line(None),
            "GPU→CPU  60 fps  12.3 Mbit/s  decode 3.2 ms  0x0 @60"
        );
    }

    #[test]
    fn a_two_stream_or_single_stream_kind_is_accepted() {
        assert!(Config::new((1920, 1080), ChromaMode::Dual420, 1000, (1920, 1080)).is_ok());
        assert!(Config::new((1920, 1080), ChromaMode::Single420, 1000, (1920, 1080)).is_ok());
    }

    #[test]
    fn a_native_444_stream_is_refused() {
        assert!(Config::new((1920, 1080), ChromaMode::Native444, 1000, (1920, 1080)).is_err());
    }

    #[test]
    fn a_stream_with_no_size_or_scale_is_refused() {
        assert!(Config::new((0, 1080), ChromaMode::Single420, 1000, (1920, 1080)).is_err());
        assert!(Config::new((1920, 1080), ChromaMode::Single420, 0, (1920, 1080)).is_err());
        assert!(Config::new((8000, 1080), ChromaMode::Single420, 1000, (1920, 1080)).is_err());
    }

    #[test]
    fn only_a_new_coded_stream_needs_a_new_decoder() {
        let a = Config::new((1920, 1080), ChromaMode::Single420, 1000, (1920, 1080)).unwrap();
        let rescaled = Config::new((1920, 1080), ChromaMode::Single420, 2000, (960, 540)).unwrap();
        let resized = Config::new((1280, 720), ChromaMode::Single420, 1000, (1280, 720)).unwrap();
        assert!(!a.recodes(&rescaled));
        assert!(a.recodes(&resized));
    }

    /// `count` access units of the BGRA picture `bgra`, a keyframe first,
    /// as gliff-server's CPU path encodes them (Baseline, so the decoder
    /// returns each at once); `dual` makes the Dual420 pair.
    fn encode(
        width: u32,
        height: u32,
        dual: bool,
        bgra: &[u8],
        count: usize,
    ) -> Vec<gliff_sw::EncodedFrame> {
        let settings = gliff_sw::EncoderSettings {
            width,
            height,
            bitrate: 8_000_000,
            framerate: 60,
        };
        let mut encoder = gliff_sw::Encoder::new(settings, dual).expect("encoder");
        (0..count)
            .map(|i| encoder.encode_bgra(bgra, i == 0).expect("encode"))
            .collect()
    }

    /// A flat grey picture.
    fn grey(width: u32, height: u32) -> Vec<u8> {
        vec![0x80u8; (width * height * 4) as usize]
    }

    /// One-pixel columns of red and blue: 4:4:4 keeps them apart, 4:2:0
    /// averages each pair to purple.
    fn red_blue_columns(width: u32, height: u32) -> Vec<u8> {
        (0..width * height)
            .flat_map(|i| {
                if (i % width).is_multiple_of(2) {
                    [0, 0, 255, 255]
                } else {
                    [255, 0, 0, 255]
                }
            })
            .collect()
    }

    /// How far apart the red of neighbouring columns is, at worst, along the
    /// middle row: near 255 for sharp columns, near 0 for blended ones.
    fn worst_column_contrast(frame: &BgraFrame) -> u8 {
        let w = frame.width as usize;
        let row = &frame.pixels[w * 4 * (frame.height as usize / 2)..][..w * 4];
        let red = |x: usize| row[x * 4 + 2];
        (4..w - 4)
            .step_by(2)
            .map(|x| red(x).abs_diff(red(x + 1)))
            .min()
            .expect("a row of pixels")
    }

    /// Run `f` on a single-threaded runtime inside a `LocalSet`, as `spawn`
    /// runs the session.
    fn run_local<F: std::future::Future>(f: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(tokio::task::LocalSet::new().run_until(f))
    }

    #[test]
    fn a_session_says_hello_and_shows_the_first_frame() {
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);

            let ClientMsg::Hello {
                version,
                keymap,
                caps,
            } = server.recv().await
            else {
                panic!("the session did not open with Hello");
            };
            assert_eq!(version, PROTOCOL_VERSION);
            assert_eq!(keymap, keymap_text("us"));
            assert_eq!(caps.codecs, vec![Codec::H264]);
            assert_eq!(
                caps.chroma,
                vec![ChromaMode::Dual420, ChromaMode::Single420]
            );
            assert_eq!((caps.max_width, caps.max_height), (3840, 2160));

            server.accept(320, 240).await;
            assert!(matches!(
                window.event().await,
                UiEvent::Connected {
                    headless: false,
                    ..
                }
            ));

            let frames = encode(320, 240, false, &grey(320, 240), 2);
            server.send_frame(1, true, &frames[0].main, &[]).await;
            assert!(matches!(
                server.recv().await,
                ClientMsg::FrameAck { frame_id: 1, .. }
            ));
            assert!(matches!(window.event().await, UiEvent::Frame));
            let picture = window.take_picture().expect("a picture in the slot");
            assert_eq!((picture.bgra.width, picture.bgra.height), (320, 240));
            assert_eq!(
                picture.geometry,
                Geometry {
                    stream: (320, 240),
                    view: (320, 240),
                    scale_milli: 1000,
                }
            );

            // Once the window has taken a picture, the next one is announced.
            server.send_frame(2, false, &frames[1].main, &[]).await;
            assert!(matches!(
                server.recv().await,
                ClientMsg::FrameAck { frame_id: 2, .. }
            ));
            assert!(matches!(window.event().await, UiEvent::Frame));
            assert!(window.take_picture().is_some());

            server.drop_stream();
            fake::ended(task)
                .await
                .expect("a dropped stream ends cleanly");
        });
    }

    #[test]
    fn a_dual420_stream_decodes_sharp_and_a_switch_to_single420_still_decodes() {
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.send(fake::hello_ack(false)).await;
            server
                .send(fake::stream_config(320, 240, ChromaMode::Dual420))
                .await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));

            let columns = red_blue_columns(320, 240);
            let dual = encode(320, 240, true, &columns, 1);
            let aux = dual[0].aux.as_deref().expect("a Dual420 pair");
            server.send_frame(1, true, &dual[0].main, aux).await;
            assert!(matches!(
                server.recv().await,
                ClientMsg::FrameAck { frame_id: 1, .. }
            ));
            assert!(matches!(window.event().await, UiEvent::Frame));
            let picture = window.take_picture().expect("a 4:4:4 picture");
            let contrast = worst_column_contrast(&picture.bgra);
            assert!(contrast > 200, "4:4:4 columns blurred: {contrast}");

            // The server drops the aux stream on a slow link: the viewer
            // decodes the single stream that follows, blurred as 4:2:0 is.
            server
                .send(fake::stream_config(320, 240, ChromaMode::Single420))
                .await;
            let single = encode(320, 240, false, &columns, 1);
            server.send_frame(2, true, &single[0].main, &[]).await;
            assert!(matches!(
                server.recv().await,
                ClientMsg::FrameAck { frame_id: 2, .. }
            ));
            assert!(matches!(window.event().await, UiEvent::Frame));
            let picture = window.take_picture().expect("a 4:2:0 picture");
            let contrast = worst_column_contrast(&picture.bgra);
            assert!(contrast < 60, "4:2:0 columns came out sharp: {contrast}");

            server.drop_stream();
            fake::ended(task).await.expect("ends cleanly");
        });
    }

    /// The error a session ended with, which must say the server is
    /// incompatible.
    async fn incompatible(task: tokio::task::JoinHandle<Result<()>>) -> String {
        let e = fake::ended(task).await.expect_err("the session must fail");
        match e.downcast::<Incompatible>() {
            Ok(Incompatible(message)) => message,
            Err(e) => panic!("not an incompatible server: {e:#}"),
        }
    }

    #[test]
    fn a_hello_ack_of_another_version_ends_as_incompatible() {
        run_local(async {
            let (mut server, _window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            let mut ack = fake::hello_ack(false);
            let ServerMsg::HelloAck { version, .. } = &mut ack else {
                unreachable!()
            };
            *version = PROTOCOL_VERSION + 1;
            server.send(ack).await;
            assert_eq!(incompatible(task).await, "Client version is too old");
        });
    }

    #[test]
    fn the_hosts_screens_reach_the_window_without_private_ones() {
        run_local(async {
            let (mut server, mut window, _task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            let mut ack = fake::hello_ack(false);
            let ServerMsg::HelloAck { outputs, .. } = &mut ack else {
                unreachable!()
            };
            for name in ["HDMI-A-1", "gliff-2", "Meta-0", "x;reboot"] {
                outputs.push(gliff_proto::OutputInfo {
                    name: name.into(),
                    width: 1080,
                    height: 1920,
                    scale_milli: 1000,
                });
            }
            server.send(ack).await;
            server
                .send(fake::stream_config(320, 240, ChromaMode::Single420))
                .await;
            let UiEvent::Connected { screens, .. } = window.event().await else {
                panic!("not connected");
            };
            let names: Vec<&str> = screens.iter().map(|s| s.name.as_str()).collect();
            assert_eq!(names, ["DP-1", "HDMI-A-1"]);
        });
    }

    /// How a session asked for `screen` ends when setup fails with `message`.
    fn setup_failure(screen: Option<&'static str>, message: &str) -> UiEvent {
        run_local(async {
            let (mut server, _window, task) = fake::start_on(US, screen);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server
                .send(ServerMsg::error(gliff_proto::ERROR_SETUP, message))
                .await;
            closed_by(fake::ended(task).await.expect_err("setup failed"))
        })
    }

    #[test]
    fn a_screen_that_is_not_there_ends_as_gone() {
        assert!(matches!(
            setup_failure(Some("DP-2"), "no output DP-2"),
            UiEvent::ScreenGone
        ));
        // Another screen, another failure, or no screen asked for: a drop.
        for (screen, message) in [
            (Some("DP-2"), "no output DP-3"),
            (Some("DP-2"), "no Hyprland"),
            (None, "no output DP-2"),
        ] {
            assert!(matches!(
                setup_failure(screen, message),
                UiEvent::Closed(Some(_))
            ));
        }
    }

    #[test]
    fn an_incompatible_server_error_ends_as_incompatible() {
        run_local(async {
            let (mut server, _window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server
                .send(ServerMsg::error(gliff_proto::ERROR_NO_CODEC, "no H.264"))
                .await;
            assert_eq!(incompatible(task).await, "no H.264");
        });
    }

    #[test]
    fn an_incompatible_server_error_after_connect_ends_as_incompatible() {
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));
            server
                .send(ServerMsg::error(gliff_proto::ERROR_VERSION, "too old"))
                .await;
            assert_eq!(incompatible(task).await, "too old");
        });
    }

    #[test]
    fn another_server_error_is_not_incompatible() {
        run_local(async {
            let (mut server, _window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server
                .send(ServerMsg::error(gliff_proto::ERROR_SETUP, "no Hyprland"))
                .await;
            let e = fake::ended(task).await.expect_err("the session must fail");
            assert!(!e.is::<Incompatible>(), "{e:#}");
        });
    }

    /// The error a session ended with, which must say the host ended it.
    async fn ended_by_host(task: tokio::task::JoinHandle<Result<()>>) {
        let e = fake::ended(task).await.expect_err("the session must fail");
        assert!(e.is::<EndedByHost>(), "not ended by the host: {e:#}");
    }

    #[test]
    fn a_session_the_host_ends_during_setup_ends_as_ended_by_host() {
        run_local(async {
            let (mut server, _window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server
                .send(ServerMsg::error(gliff_proto::ERROR_ENDED_BY_HOST, "ended"))
                .await;
            ended_by_host(task).await;
        });
    }

    #[test]
    fn a_session_the_host_ends_after_connect_ends_as_ended_by_host() {
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));
            server
                .send(ServerMsg::error(gliff_proto::ERROR_ENDED_BY_HOST, "ended"))
                .await;
            ended_by_host(task).await;
        });
    }

    #[test]
    fn a_notice_behind_a_failed_write_still_ends_as_ended_by_host() {
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));
            server.stop_reading();
            window.input(ClientMsg::Key {
                keycode: 30,
                pressed: true,
            });
            tokio::time::sleep(LAST_NOTICE_WAIT / 4).await;
            server
                .send(ServerMsg::error(gliff_proto::ERROR_ENDED_BY_HOST, "ended"))
                .await;
            ended_by_host(task).await;
        });
    }

    #[test]
    fn hello_names_the_windows_layout() {
        run_local(async {
            let (mut server, mut window, task) = fake::start(GERMAN);
            let ClientMsg::Hello { keymap, .. } = server.recv().await else {
                panic!("the session did not open with Hello");
            };
            assert_eq!(keymap, keymap_text("de"));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));
            server.drop_stream();
            fake::ended(task).await.expect("ends cleanly");
        });
    }

    #[test]
    fn a_layout_with_no_entry_falls_back_to_us_and_says_so() {
        run_local(async {
            let (mut server, mut window, task) = fake::start("a0000407");
            let ClientMsg::Hello { keymap, .. } = server.recv().await else {
                panic!("the session did not open with Hello");
            };
            assert_eq!(keymap, keymap_text("us"));
            let UiEvent::Notice(Some(line)) = window.event().await else {
                panic!("no notice for the unknown layout");
            };
            assert!(line.contains("a0000407") && line.contains("US"), "{line}");
            server.drop_stream();
            assert!(fake::ended(task).await.is_err());
        });
    }

    #[test]
    fn a_layout_switch_after_connect_sends_the_new_keymap() {
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));

            window.set_layout(GERMAN);
            let ClientMsg::Keymap { keymap } = server.recv().await else {
                panic!("no Keymap after the layout switch");
            };
            assert_eq!(keymap, keymap_text("de"));

            // To a layout with no entry: US again, and the tab says so.
            window.set_layout("a0000407");
            let ClientMsg::Keymap { keymap } = server.recv().await else {
                panic!("no Keymap after the second switch");
            };
            assert_eq!(keymap, keymap_text("us"));
            assert!(matches!(window.event().await, UiEvent::Notice(Some(_))));

            // Back to a known layout clears the line.
            window.set_layout(GERMAN);
            let ClientMsg::Keymap { keymap } = server.recv().await else {
                panic!("no Keymap after the third switch");
            };
            assert_eq!(keymap, keymap_text("de"));
            assert!(matches!(window.event().await, UiEvent::Notice(None)));

            server.drop_stream();
            fake::ended(task).await.expect("ends cleanly");
        });
    }

    #[test]
    fn is_legacy_repeat_drops_only_repeated_presses() {
        let mut held = BTreeSet::new();
        assert!(!is_legacy_repeat(&mut held, 31, true));
        assert!(is_legacy_repeat(&mut held, 31, true));
        assert!(!is_legacy_repeat(&mut held, 31, false));
        assert!(!is_legacy_repeat(&mut held, 31, true));
    }

    #[test]
    fn locks_go_only_to_a_server_that_takes_them() {
        run_local(async {
            let locks = ClientMsg::Locks {
                caps: true,
                num: false,
            };
            let key = ClientMsg::Key {
                keycode: 30,
                pressed: true,
            };
            for listed in [true, false] {
                let (mut server, mut window, task) = fake::start(US);
                assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
                let mut ack = fake::hello_ack(false);
                if let ServerMsg::HelloAck { features, .. } = &mut ack {
                    if !listed {
                        features.clear();
                    }
                }
                server.send(ack).await;
                server
                    .send(fake::stream_config(320, 240, ChromaMode::Single420))
                    .await;
                assert!(matches!(window.event().await, UiEvent::Connected { .. }));

                window.input(locks.clone());
                window.input(key.clone());
                if listed {
                    assert_eq!(server.recv().await, locks);
                }
                assert_eq!(server.recv().await, key);

                server.drop_stream();
                fake::ended(task).await.expect("ends cleanly");
            }
        });
    }

    /// Whether `msg` offers the remote text (else it withdraws the offer).
    fn offers_text(msg: &ClientMsg) -> bool {
        match msg {
            ClientMsg::ClipboardOffer { mime_types, .. } => !mime_types.is_empty(),
            other => panic!("expected a clipboard offer, got {other:?}"),
        }
    }

    #[test]
    fn a_local_copy_is_offered_to_the_shown_machine_only() {
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            window.set_shown(false);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));

            // A copy while another tab is shown goes nowhere.
            window.copy(true);
            server.send(ServerMsg::Ping { t: 1 }).await;
            assert!(matches!(server.recv().await, ClientMsg::Pong { t: 1 }));

            // Once shown, the clipboard as it is now is offered.
            window.set_shown(true);
            assert!(matches!(window.clipboard_request().await, ToWin::Resync));
            window.copy(true);
            assert!(offers_text(&server.recv().await));

            // Shown no more, the offer is withdrawn.
            window.set_shown(false);
            assert!(!offers_text(&server.recv().await));

            server.drop_stream();
            fake::ended(task).await.expect("ends cleanly");
        });
    }

    /// As the Linux Viewer: a background Machine's copy stays off the local
    /// clipboard, but its serial counts as seen.
    #[test]
    fn a_background_machines_copy_stays_off_the_windows_clipboard() {
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            window.set_shown(false);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));

            let offer = |serial| ServerMsg::ClipboardOffer {
                serial,
                mime_types: vec!["text/plain".into()],
                files: vec![],
                seen_server: None,
            };
            server.send(offer(1)).await;
            assert!(matches!(
                window.clipboard_request().await,
                ToWin::Seen { serial: 1 }
            ));

            // Shown, the Machine's next copy takes the clipboard.
            window.set_shown(true);
            assert!(matches!(window.clipboard_request().await, ToWin::Resync));
            server.send(offer(2)).await;
            assert!(matches!(
                window.clipboard_request().await,
                ToWin::Remote { serial: 2, .. }
            ));

            server.drop_stream();
            fake::ended(task).await.expect("ends cleanly");
        });
    }

    /// The tab is left just as the Machine's copy arrives. Which of the two
    /// the session takes first is random, so this runs many times.
    #[test]
    fn a_copy_arriving_as_the_tab_is_left_stays_off_the_windows_clipboard() {
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));

            for serial in 1..=32 {
                window.set_shown(false);
                server
                    .send(ServerMsg::ClipboardOffer {
                        serial,
                        mime_types: vec!["text/plain".into()],
                        files: vec![],
                        seen_server: None,
                    })
                    .await;
                assert!(matches!(
                    window.clipboard_request().await,
                    ToWin::Seen { serial: got } if got == serial
                ));
                // The withdrawal for the tab that was left.
                assert!(!offers_text(&server.recv().await));
                window.set_shown(true);
                assert!(matches!(window.clipboard_request().await, ToWin::Resync));
            }

            server.drop_stream();
            fake::ended(task).await.expect("ends cleanly");
        });
    }

    #[test]
    fn with_sharing_off_neither_sides_copy_crosses() {
        run_local(async {
            let (mut server, mut window, task) = fake::start_with(US, false);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));

            // A copy on Windows, then the tab left and shown again.
            window.copy(true);
            assert!(server.hears_nothing().await);
            window.set_shown(false);
            assert!(server.hears_nothing().await);
            window.set_shown(true);
            assert!(server.hears_nothing().await);

            // The Machine's copy, and a chunk nobody asked for, whose bytes
            // must still be read off the stream.
            server
                .send(ServerMsg::ClipboardOffer {
                    serial: 1,
                    mime_types: vec!["text/plain".into()],
                    files: vec![],
                    seen_server: None,
                })
                .await;
            let data = ServerMsg::ClipboardData {
                id: 1,
                offset: 0,
                data_len: 3,
                done: true,
            };
            server.send_with_payloads(data, &[b"abc"]).await;

            // The Pong shows both were taken.
            server.send(ServerMsg::Ping { t: 1 }).await;
            assert!(matches!(server.recv().await, ClientMsg::Pong { t: 1 }));
            assert!(server.hears_nothing().await);
            assert!(window.clipboard_untouched());

            server.drop_stream();
            fake::ended(task).await.expect("ends cleanly");
        });
    }

    #[test]
    fn connecting_offers_no_clipboard_and_takes_the_machines() {
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));

            // The Machine offers its clipboard at session start. The session
            // made no offer of its own that this could cross, so nothing the
            // Machine reads for it is cut off: the offer goes to Windows.
            server
                .send(ServerMsg::ClipboardOffer {
                    serial: 1,
                    mime_types: vec!["text/plain".into()],
                    files: vec![],
                    seen_server: None,
                })
                .await;
            assert!(matches!(
                window.clipboard_request().await,
                ToWin::Remote { serial: 1, .. }
            ));
            server.send(ServerMsg::Ping { t: 1 }).await;
            assert!(matches!(server.recv().await, ClientMsg::Pong { t: 1 }));

            // A copy made after connecting is offered.
            window.copy(true);
            assert!(offers_text(&server.recv().await));

            server.drop_stream();
            fake::ended(task).await.expect("ends cleanly");
        });
    }

    /// What the clipboard thread is answered for a paste, waited for
    /// without blocking so the session runs meanwhile.
    async fn pasted(
        answer: &std::sync::mpsc::Receiver<Result<crate::clip::Pasted, String>>,
    ) -> crate::clip::Pasted {
        for _ in 0..5000 {
            if let Ok(r) = answer.try_recv() {
                return r.expect("the paste failed");
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        panic!("the paste was not answered");
    }

    /// The bytes of the transfer `id` the session serves, up to its end.
    async fn served(server: &mut fake::FakeServer, id: u32) -> Vec<u8> {
        let mut all = Vec::new();
        loop {
            let ClientMsg::ClipboardData {
                id: got,
                data_len,
                done,
                ..
            } = server.recv().await
            else {
                panic!("no clipboard data");
            };
            assert_eq!(got, id);
            all.extend_from_slice(&server.recv_payload(data_len).await);
            if done {
                return all;
            }
        }
    }

    #[test]
    fn a_file_and_a_picture_cross_the_clipboard_both_ways() {
        use crate::clip::{FromWin, Kind, Kinds, Pasted};
        use gliff_proto::{ClipboardFile, ClipboardItem};
        let dir = std::env::temp_dir().join(format!("vexdesk-clip-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));

            // A file copied in Explorer is not offered at once: the Machine
            // would start fetching it as soon as anything there looks at its
            // clipboard. Ctrl+V offers it, and then it is served from disk.
            window.clipboard(FromWin::Local {
                text: false,
                image: false,
                html: false,
                files: vec![dir.join("a.txt")],
                seen_server: 0,
            });
            let ClientMsg::ClipboardOffer { files: none, .. } = server.recv().await else {
                panic!("no offer of the copy");
            };
            assert!(none.is_empty());
            for (keycode, pressed) in [(29, true), (47, true)] {
                window.input(ClientMsg::Key { keycode, pressed });
            }
            // The offer goes out before the V does.
            let offer = loop {
                match server.recv().await {
                    ClientMsg::Key { keycode: 47, .. } => panic!("V came before the files"),
                    m @ ClientMsg::ClipboardOffer { .. } => break m,
                    _ => {}
                }
            };
            let ClientMsg::ClipboardOffer {
                serial,
                mime_types,
                files,
                ..
            } = offer
            else {
                unreachable!()
            };
            assert!(mime_types.is_empty());
            let a = ClipboardFile {
                path: "a.txt".into(),
                size: 5,
                dir: false,
            };
            assert_eq!(files, vec![a]);
            server
                .send(ServerMsg::ClipboardRequest {
                    id: 2,
                    serial,
                    item: ClipboardItem::File(0),
                })
                .await;
            assert_eq!(served(&mut server, 2).await, b"hello");

            // A copied picture is offered as PNG and read when asked for.
            window.clipboard(FromWin::Local {
                text: false,
                image: true,
                html: false,
                files: vec![],
                seen_server: 0,
            });
            let ClientMsg::ClipboardOffer {
                serial,
                mime_types,
                files,
                ..
            } = server.recv().await
            else {
                panic!("no offer of the picture");
            };
            assert_eq!(mime_types, vec!["image/png".to_string()]);
            assert!(files.is_empty());
            server
                .send(ServerMsg::ClipboardRequest {
                    id: 4,
                    serial,
                    item: ClipboardItem::Mime("image/png".into()),
                })
                .await;
            let ToWin::Read {
                kind: Kind::Image,
                reply,
            } = window.clipboard_request().await
            else {
                panic!("the picture was not read");
            };
            reply.send(Some(b"PNG bytes".to_vec())).unwrap();
            assert_eq!(served(&mut server, 4).await, b"PNG bytes");

            // The remote's file is put on the clipboard with nothing fetched;
            // a paste reads it as a stream.
            let b = ClipboardFile {
                path: "b.txt".into(),
                size: 3,
                dir: false,
            };
            server
                .send(ServerMsg::ClipboardOffer {
                    serial: 7,
                    mime_types: vec![],
                    files: vec![b.clone()],
                    seen_server: None,
                })
                .await;
            let files_only = Kinds {
                files: true,
                ..Kinds::default()
            };
            assert!(matches!(
                window.clipboard_request().await,
                ToWin::Remote { serial: 7, kinds, files, .. } if kinds == files_only && files == vec![b]
            ));
            let chunks = open_stream(&window, 7, 0);
            let ClientMsg::ClipboardRequest {
                id,
                serial: 7,
                item: ClipboardItem::File(0),
            } = server.recv().await
            else {
                panic!("no request for the remote's file");
            };
            let data = ServerMsg::ClipboardData {
                id,
                offset: 0,
                data_len: 3,
                done: true,
            };
            server.send_with_payloads(data, &[b"abc"]).await;
            assert_eq!(streamed(chunks).await.as_deref(), Some(&b"abc"[..]));

            // The remote's picture is put on the clipboard and fetched when
            // pasted.
            server
                .send(ServerMsg::ClipboardOffer {
                    serial: 8,
                    mime_types: vec!["image/png".into()],
                    files: vec![],
                    seen_server: None,
                })
                .await;
            let image_only = Kinds {
                image: true,
                ..Kinds::default()
            };
            assert!(matches!(
                window.clipboard_request().await,
                ToWin::Remote { serial: 8, kinds, .. } if kinds == image_only
            ));
            let (reply, answer) = std::sync::mpsc::channel();
            window.clipboard(FromWin::Paste {
                serial: 8,
                kind: Kind::Image,
                reply,
            });
            let ClientMsg::ClipboardRequest {
                id,
                serial: 8,
                item: ClipboardItem::Mime(mime),
            } = server.recv().await
            else {
                panic!("no request for the remote's picture");
            };
            assert_eq!(mime, "image/png");
            let data = ServerMsg::ClipboardData {
                id,
                offset: 0,
                data_len: 3,
                done: true,
            };
            server.send_with_payloads(data, &[b"img"]).await;
            assert_eq!(pasted(&answer).await, Pasted::Image(b"img".to_vec()));

            server.drop_stream();
            fake::ended(task).await.expect("ends cleanly");
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Read the remote's file `index` as Explorer reads a pasted stream.
    fn open_stream(
        window: &fake::FakeWindow,
        serial: u32,
        index: u32,
    ) -> tokio::sync::mpsc::Receiver<Option<Bytes>> {
        let (chunks, rx) = tokio::sync::mpsc::channel(8);
        window.clipboard(crate::clip::FromWin::Stream {
            serial,
            index,
            chunks,
        });
        rx
    }

    /// The whole of a stream, or `None` if it ended without its end marker.
    async fn streamed(mut rx: tokio::sync::mpsc::Receiver<Option<Bytes>>) -> Option<Vec<u8>> {
        let mut all = Vec::new();
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .expect("the stream stalled")
            {
                Some(Some(chunk)) => all.extend_from_slice(&chunk),
                Some(None) => return Some(all),
                None => return None,
            }
        }
    }

    #[test]
    fn a_stream_of_a_replaced_offer_or_a_folder_fails_at_once() {
        use gliff_proto::ClipboardFile;
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));
            let folder = ClipboardFile {
                path: "d".into(),
                size: 0,
                dir: true,
            };
            server
                .send(ServerMsg::ClipboardOffer {
                    serial: 2,
                    mime_types: vec![],
                    files: vec![folder],
                    seen_server: None,
                })
                .await;
            assert!(matches!(
                window.clipboard_request().await,
                ToWin::Remote { serial: 2, .. }
            ));
            assert_eq!(streamed(open_stream(&window, 1, 0)).await, None);
            assert_eq!(streamed(open_stream(&window, 2, 0)).await, None);
            assert_eq!(streamed(open_stream(&window, 2, 5)).await, None);

            server.drop_stream();
            fake::ended(task).await.expect("ends cleanly");
        });
    }

    #[test]
    fn an_offer_with_unsafe_paths_puts_no_files_on_the_clipboard() {
        use gliff_proto::ClipboardFile;
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));
            let bad = ClipboardFile {
                path: "../evil".into(),
                size: 1,
                dir: false,
            };
            server
                .send(ServerMsg::ClipboardOffer {
                    serial: 2,
                    mime_types: vec!["text/plain".into()],
                    files: vec![bad],
                    seen_server: None,
                })
                .await;
            assert!(matches!(
                window.clipboard_request().await,
                ToWin::Remote { serial: 2, kinds, .. } if kinds.text && !kinds.files
            ));

            server.drop_stream();
            fake::ended(task).await.expect("ends cleanly");
        });
    }

    #[test]
    fn cancelling_a_paste_aborts_its_stream() {
        use gliff_proto::ClipboardFile;
        use gliff_transport::clipboard::progress::State;
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));

            let big = ClipboardFile {
                path: "big.bin".into(),
                size: 1 << 20,
                dir: false,
            };
            server
                .send(ServerMsg::ClipboardOffer {
                    serial: 3,
                    mime_types: vec![],
                    files: vec![big],
                    seen_server: None,
                })
                .await;
            assert!(matches!(
                window.clipboard_request().await,
                ToWin::Remote { serial: 3, .. }
            ));
            let chunks = open_stream(&window, 3, 0);
            let ClientMsg::ClipboardRequest { id, .. } = server.recv().await else {
                panic!("no request for the remote's file");
            };
            // Part of the file arrives; the rest never does.
            let data = ServerMsg::ClipboardData {
                id,
                offset: 0,
                data_len: 4,
                done: false,
            };
            server.send_with_payloads(data, &[b"part"]).await;
            assert!(matches!(
                server.recv().await,
                ClientMsg::ClipboardAck { .. }
            ));

            // A paste that lasts shows its progress in the tab.
            let job = loop {
                if let UiEvent::Transfer { id, progress } = window.event().await {
                    assert_eq!(progress.state, State::Running);
                    assert_eq!(progress.done, 4);
                    assert_eq!(progress.total, Some(1 << 20));
                    break id;
                }
            };

            window.cancel_paste();
            assert!(
                matches!(server.recv().await, ClientMsg::ClipboardAbort { id: a, cancelled: None } if a == id)
            );
            loop {
                if let UiEvent::Transfer { id, progress } = window.event().await {
                    assert_eq!(id, job);
                    assert_eq!(progress.state, State::Cancelled);
                    break;
                }
            }
            // Explorer's read fails rather than ending the file short.
            assert_eq!(streamed(chunks).await, None);
            // The cancelled paste does not go on with another file.
            assert_eq!(streamed(open_stream(&window, 3, 0)).await, None);
            // A new paste, which reads the names first, fetches again.
            window.clipboard(crate::clip::FromWin::Listed { serial: 3 });
            let _again = open_stream(&window, 3, 0);
            assert!(matches!(
                server.recv().await,
                ClientMsg::ClipboardRequest { serial: 3, .. }
            ));

            server.drop_stream();
            fake::ended(task).await.expect("ends cleanly");
        });
    }

    #[test]
    fn the_streams_of_one_paste_share_one_job() {
        use gliff_proto::{ClipboardFile, ClipboardItem};
        use gliff_transport::clipboard::progress::State;
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));

            let files = vec![
                ClipboardFile {
                    path: "d".into(),
                    size: 0,
                    dir: true,
                },
                ClipboardFile {
                    path: "d/one".into(),
                    size: 4,
                    dir: false,
                },
                ClipboardFile {
                    path: "d/two".into(),
                    size: 4,
                    dir: false,
                },
            ];
            server
                .send(ServerMsg::ClipboardOffer {
                    serial: 4,
                    mime_types: vec![],
                    files,
                    seen_server: None,
                })
                .await;
            assert!(matches!(
                window.clipboard_request().await,
                ToWin::Remote { serial: 4, .. }
            ));
            let first = open_stream(&window, 4, 1);
            let ClientMsg::ClipboardRequest {
                id,
                item: ClipboardItem::File(1),
                ..
            } = server.recv().await
            else {
                panic!("no request for the first file");
            };
            let data = ServerMsg::ClipboardData {
                id,
                offset: 0,
                data_len: 2,
                done: false,
            };
            server.send_with_payloads(data, &[b"on"]).await;
            assert!(matches!(
                server.recv().await,
                ClientMsg::ClipboardAck { .. }
            ));
            let job = loop {
                if let UiEvent::Transfer { id, progress } = window.event().await {
                    assert_eq!(progress.total, Some(8));
                    break id;
                }
            };
            let data = ServerMsg::ClipboardData {
                id,
                offset: 2,
                data_len: 2,
                done: true,
            };
            server.send_with_payloads(data, &[b"e!"]).await;
            assert_eq!(streamed(first).await.as_deref(), Some(&b"one!"[..]));

            // Explorer opens the next file: the same job carries it.
            let second = open_stream(&window, 4, 2);
            let ClientMsg::ClipboardRequest {
                id,
                item: ClipboardItem::File(2),
                ..
            } = server.recv().await
            else {
                panic!("no request for the second file");
            };
            let data = ServerMsg::ClipboardData {
                id,
                offset: 0,
                data_len: 4,
                done: true,
            };
            server.send_with_payloads(data, &[b"two!"]).await;
            assert_eq!(streamed(second).await.as_deref(), Some(&b"two!"[..]));

            // One paste, one bar, done once every file is read.
            loop {
                let UiEvent::Transfer { id, progress } = window.event().await else {
                    continue;
                };
                assert_eq!(id, job, "a second job was reported: {progress:?}");
                if progress.state == State::Done {
                    assert_eq!(progress.done, 8);
                    break;
                }
            }

            server.drop_stream();
            fake::ended(task).await.expect("ends cleanly");
        });
    }

    #[test]
    fn closing_the_window_sends_its_bye_and_ends_the_session() {
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));

            window.input(ClientMsg::Bye);
            window.close();
            assert!(matches!(server.recv().await, ClientMsg::Bye));
            fake::ended(task)
                .await
                .expect("closing the window ends cleanly");
        });
    }

    #[test]
    fn a_dropped_stream_reconnects_with_a_new_hello_and_shows_a_frame() {
        use crate::machines::{Machines, Status, RETRY_DELAY};
        run_local(async {
            let mut machines = Machines::load(None);
            let now = std::time::Instant::now();
            machines.connect("ana@box");
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));
            machines.set_status("ana@box", Status::Connected);

            // The link drops: the Session ends, and its tab reconnects.
            server.drop_stream();
            fake::ended(task)
                .await
                .expect("a dropped stream ends cleanly");
            machines.dropped("ana@box", "gone".into(), now);
            assert!(matches!(
                machines.status("ana@box"),
                Some(Status::Reconnecting { attempt: 1, .. })
            ));
            assert_eq!(machines.due(now + RETRY_DELAY), vec!["ana@box".to_owned()]);

            // The new Session says Hello again and shows a frame.
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));
            machines.set_status("ana@box", Status::Connected);
            let frames = encode(320, 240, false, &grey(320, 240), 1);
            server.send_frame(1, true, &frames[0].main, &[]).await;
            assert!(matches!(
                server.recv().await,
                ClientMsg::FrameAck { frame_id: 1, .. }
            ));
            assert!(matches!(window.event().await, UiEvent::Frame));
            assert!(window.take_picture().is_some());

            server.drop_stream();
            fake::ended(task).await.expect("ends cleanly");
        });
    }

    #[test]
    fn a_stream_dropped_mid_handshake_ends_the_session() {
        run_local(async {
            let (mut server, _window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.send(fake::hello_ack(false)).await;
            server.drop_stream();
            assert!(fake::ended(task).await.is_err());
        });
    }

    #[test]
    fn a_server_error_ends_the_session_with_its_message() {
        run_local(async {
            let (mut server, mut window, task) = fake::start(US);
            assert!(matches!(server.recv().await, ClientMsg::Hello { .. }));
            server.accept(320, 240).await;
            assert!(matches!(window.event().await, UiEvent::Connected { .. }));
            server.send(ServerMsg::error(7, "capture failed")).await;
            let err = fake::ended(task).await.expect_err("an error");
            assert!(format!("{err:#}").contains("capture failed"), "{err:#}");
        });
    }
}
