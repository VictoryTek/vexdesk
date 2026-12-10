//! A scripted fake gliff-server for testing the **Session** with no ssh child
//! and no window. [`start`] runs `session` over an in-memory stream pair; the
//! test then plays `ServerMsg`s through the [`FakeServer`], reads the
//! `ClientMsg`s the session sends back, and watches what reaches the window
//! through the [`FakeWindow`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gliff_proto::{
    features, ChromaMode, ClientMsg, Codec, OutputInfo, ServerMsg, SessionInfo, PROTOCOL_VERSION,
};
use gliff_transport::Framed;
use tokio::io::DuplexStream;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::{session, ClipLink, Picture, Slot, Ui, UiEvent};
use crate::clip::{FromWin, ToWin, WinTx};
use crate::layout::Layout;

/// How long a test waits for something the session should do at once.
const WAIT: Duration = Duration::from_secs(5);
/// How long a test listens before taking it that nothing is coming.
const QUIET: Duration = Duration::from_millis(100);
/// Room in the in-memory pipe: more than any frame a test sends.
const PIPE: usize = 4 << 20;

/// The server's end of the stream pair.
pub struct FakeServer {
    reader: Framed<DuplexStream>,
    writer: Framed<DuplexStream>,
}

impl FakeServer {
    /// The next message the session sent. Its payload, if any, is skipped.
    pub async fn recv(&mut self) -> ClientMsg {
        tokio::time::timeout(WAIT, self.reader.read_msg::<ClientMsg>())
            .await
            .expect("the session sent nothing")
            .expect("read from the session")
    }

    /// Whether the session sends nothing for a while, which also gives it
    /// time to take what the window did.
    pub async fn hears_nothing(&mut self) -> bool {
        let next = self.reader.read_msg::<ClientMsg>();
        tokio::time::timeout(QUIET, next).await.is_err()
    }

    /// The payload of `len` bytes after the message just received.
    pub async fn recv_payload(&mut self, len: u32) -> bytes::Bytes {
        tokio::time::timeout(WAIT, self.reader.read_payload(len))
            .await
            .expect("the session sent no payload")
            .expect("read a payload from the session")
    }

    /// Send any message with no payload.
    pub async fn send(&mut self, msg: ServerMsg) {
        self.send_with_payloads(msg, &[]).await;
    }

    /// Send a message followed by its payloads' bytes, in order.
    pub async fn send_with_payloads(&mut self, msg: ServerMsg, payloads: &[&[u8]]) {
        self.writer
            .write_msg_with_payloads(&msg, payloads)
            .await
            .expect("write to the session");
    }

    /// Answer a `Hello` the way gliff-server does: `HelloAck`, then the
    /// `StreamConfig` of a Single420 H.264 stream of this size.
    pub async fn accept(&mut self, width: u32, height: u32) {
        self.send(hello_ack(false)).await;
        self.send(stream_config(width, height, ChromaMode::Single420))
            .await;
    }

    /// Send one encoded picture as a `VideoFrame`: the main stream's access
    /// unit, and the aux stream's when the stream is `Dual420` (else empty).
    pub async fn send_frame(&mut self, frame_id: u64, keyframe: bool, main: &[u8], aux: &[u8]) {
        let msg = ServerMsg::VideoFrame {
            frame_id,
            pts_us: frame_id * 16_667,
            keyframe,
            damage: vec![],
            data_len: main.len() as u32,
            aux_len: aux.len() as u32,
        };
        self.send_with_payloads(msg, &[main, aux]).await;
    }

    /// Drop the stream, as a dead link or an exiting server does.
    pub fn drop_stream(self) {}

    /// Stop reading, so the session's next write fails while what the server
    /// sends still arrives.
    pub fn stop_reading(&mut self) {
        self.reader = Framed::new(tokio::io::duplex(1).0);
    }
}

/// The `HelloAck` of a server showing its `DP-1`, or a **Private screen**
/// when `headless` (the protocol's name for it).
pub fn hello_ack(headless: bool) -> ServerMsg {
    ServerMsg::HelloAck {
        version: PROTOCOL_VERSION,
        session: SessionInfo {
            headless,
            output: "DP-1".into(),
        },
        outputs: vec![OutputInfo {
            name: "DP-1".into(),
            width: 1920,
            height: 1080,
            scale_milli: 1000,
        }],
        features: features(),
    }
}

/// The `StreamConfig` of an H.264 stream of this size and kind, unscaled.
pub fn stream_config(width: u32, height: u32, chroma: ChromaMode) -> ServerMsg {
    ServerMsg::StreamConfig {
        codec: Codec::H264,
        chroma,
        pipeline: None,
        width,
        height,
        scale_milli: 1000,
        extradata: vec![],
        aux_extradata: None,
        view_width: width,
        view_height: height,
        fps_cap: 60,
    }
}

/// What the session reaches on the window's side, and the window's ways in.
pub struct FakeWindow {
    events: UnboundedReceiver<UiEvent>,
    slot: Slot,
    /// Set while a `UiEvent::Frame` is on its way; the window clears it when
    /// it takes the picture.
    notified: Arc<AtomicBool>,
    /// The window's input; `None` once the window has closed.
    input: Option<UnboundedSender<ClientMsg>>,
    /// The clipboard thread's end, held open as the real thread holds it.
    clip_events: UnboundedSender<FromWin>,
    /// Whether the session's Machine is the one on screen.
    shown: watch::Sender<bool>,
    /// The tab's Cancel for a paste in progress.
    cancel: UnboundedSender<()>,
    /// What the session asked of the Windows clipboard thread.
    to_win: std::sync::mpsc::Receiver<ToWin>,
    /// The Windows keyboard layout, as the window reads it.
    layout: watch::Sender<Layout>,
}

impl FakeWindow {
    /// The next event the session sent the window.
    ///
    /// Per-second stats are skipped: a slow run may send them anywhere.
    pub async fn event(&mut self) -> UiEvent {
        let event = async {
            loop {
                match self.events.recv().await {
                    Some(UiEvent::Stats(_)) => {}
                    other => return other,
                }
            }
        };
        tokio::time::timeout(WAIT, event)
            .await
            .expect("no event reached the window")
            .expect("the session's event channel closed")
    }

    /// The picture waiting in the slot, taken as the window takes it.
    pub fn take_picture(&self) -> Option<Picture> {
        self.notified.store(false, Ordering::Release);
        self.slot.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Whether nothing waits for the Windows clipboard thread.
    pub fn clipboard_untouched(&self) -> bool {
        self.to_win.try_recv().is_err()
    }

    /// The next request the session made of the Windows clipboard thread.
    /// It is waited for without blocking, so the session runs meanwhile.
    pub async fn clipboard_request(&self) -> ToWin {
        let poll = async {
            loop {
                match self.to_win.try_recv() {
                    Ok(cmd) => return cmd,
                    Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
                }
            }
        };
        tokio::time::timeout(WAIT, poll)
            .await
            .expect("nothing reached the clipboard thread")
    }

    /// Send input as the window does.
    pub fn input(&self, msg: ClientMsg) {
        self.input
            .as_ref()
            .expect("the window is closed")
            .send(msg)
            .expect("the session stopped taking input");
    }

    /// Copy on Windows: text, or something else, as the clipboard thread
    /// reports it.
    pub fn copy(&self, text: bool) {
        self.clipboard(FromWin::Local {
            text,
            image: false,
            html: false,
            files: vec![],
            seen_server: 0,
        });
    }

    /// Send what the clipboard thread reports: a copy, or a paste.
    pub fn clipboard(&self, event: FromWin) {
        self.clip_events
            .send(event)
            .expect("the session stopped taking clipboard changes");
    }

    /// Press the tab's Cancel on the paste in progress.
    pub fn cancel_paste(&self) {
        self.cancel
            .send(())
            .expect("the session stopped taking cancels");
    }

    /// Show the session's tab, or another one.
    pub fn set_shown(&self, shown: bool) {
        self.shown.send_replace(shown);
    }

    /// Switch the Windows keyboard layout (a KLID), as Win+Space does.
    pub fn set_layout(&self, klid: &str) {
        self.layout.send_replace(klid.into());
    }

    /// Close the window: its input channel goes away.
    pub fn close(&mut self) {
        self.input = None;
    }
}

/// Start a session against a fake server, with the window on the Windows
/// keyboard layout `klid` and the session's tab shown. Call it inside a `LocalSet`: the session's
/// clipboard engine spawns local tasks.
pub fn start(klid: &str) -> (FakeServer, FakeWindow, JoinHandle<Result<()>>) {
    start_with(klid, true)
}

/// [`start`], with clipboard sharing on or off.
pub fn start_with(klid: &str, share: bool) -> (FakeServer, FakeWindow, JoinHandle<Result<()>>) {
    launch(klid, share, None)
}

/// [`start`], for a session that asked the server for `screen`.
pub fn start_on(
    klid: &str,
    screen: Option<&'static str>,
) -> (FakeServer, FakeWindow, JoinHandle<Result<()>>) {
    launch(klid, true, screen)
}

fn launch(
    klid: &str,
    share: bool,
    screen: Option<&'static str>,
) -> (FakeServer, FakeWindow, JoinHandle<Result<()>>) {
    // A pipe each way, so one can break while the other still works.
    let (client_rd, server_wr) = tokio::io::duplex(PIPE);
    let (client_wr, server_rd) = tokio::io::duplex(PIPE);

    let (events_tx, events) = unbounded_channel();
    let (ui, slot, notified, _cursor) = Ui::recording(events_tx);
    let (input_tx, input_rx) = unbounded_channel();
    let (clip_events_tx, clip_events_rx) = unbounded_channel();
    let (win, to_win) = WinTx::detached();
    let (layout, layout_rx) = watch::channel(Layout::from(klid));
    let (shown, shown_rx) = watch::channel(true);
    let (cancel, cancel_rx) = unbounded_channel();
    let clip = ClipLink {
        events: clip_events_rx,
        win,
        shown: shown_rx,
        cancel: cancel_rx,
        share,
    };
    let task = tokio::task::spawn_local(async move {
        session(client_rd, client_wr, &ui, input_rx, clip, layout_rx, screen).await
    });

    let server = FakeServer {
        reader: Framed::new(server_rd),
        writer: Framed::new(server_wr),
    };
    let window = FakeWindow {
        events,
        slot,
        notified,
        input: Some(input_tx),
        clip_events: clip_events_tx,
        shown,
        cancel,
        to_win,
        layout,
    };
    (server, window, task)
}

/// The session's result once it ends.
pub async fn ended(task: JoinHandle<Result<()>>) -> Result<()> {
    tokio::time::timeout(WAIT, task)
        .await
        .expect("the session did not end")
        .expect("the session panicked")
}
