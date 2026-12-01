//! Clipboard between Windows and the remote: text, pictures and files.
//!
//! Nothing is pushed. When the Windows clipboard changes the session offers
//! what it holds; the remote asks for the bytes only when something there
//! pastes. The other way round, a remote offer puts *delayed* formats on the
//! Windows clipboard and Windows asks us to render one (`WM_RENDERFORMAT`)
//! only when an application pastes, which is when it is fetched.
//!
//! Text crosses as UTF-8, a picture (`CF_DIB`) as PNG, and copied files
//! (`CF_HDROP`) as the offer's file list, served from disk; pasted files are
//! fetched into a spool directory first and handed over as its paths.
//!
//! Two halves, joined by channels: a [`Bridge`] on the session's thread runs
//! the shared transfer engine, and on Windows a thread of its own owns a
//! hidden window that sees clipboard changes and renders on demand.

// Only Windows has a clipboard thread to talk to; elsewhere the crate just
// has to build.
#![cfg_attr(not(windows), allow(dead_code))]

mod formats;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::future::Future;
use std::io::Cursor;
use std::path::PathBuf;
use std::rc::Rc;
#[cfg(windows)]
use std::sync::atomic::AtomicIsize;
use std::sync::mpsc::{channel, Sender};
#[cfg(windows)]
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use gliff_proto::clipboard::{
    forwardable_mimes, is_text_mime, validate_files, MAX_ITEM, TEXT_MIME, WINDOW,
};
use gliff_proto::{ClipboardFile, ClipboardItem, ClipboardMsg};
use gliff_transport::clipboard::files::{
    fetch_files, list_files, open_source, retire, LocalFiles, Spool,
};
use gliff_transport::clipboard::progress::{describe_files, describe_mime, Jobs, Meter, Progress};
use gliff_transport::clipboard::{Event, ReadSource, TransferError, Transfers};
use tokio::sync::{mpsc, oneshot, OnceCell};

/// How long the Windows side waits for the local text or picture to be read.
const READ_WAIT: Duration = Duration::from_secs(10);
/// The wire type of a picture.
pub const PNG_MIME: &str = "image/png";

/// What a clipboard offer holds, of the kinds forwarded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kinds {
    pub text: bool,
    pub image: bool,
    pub files: bool,
}

impl Kinds {
    fn any(self) -> bool {
        self.text || self.image || self.files
    }

    fn has(self, kind: Kind) -> bool {
        match kind {
            Kind::Text => self.text,
            Kind::Image => self.image,
            Kind::Files => self.files,
        }
    }
}

/// One kind of clipboard content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Image,
    Files,
}

/// The remote's content, fetched for a paste.
#[derive(Debug, PartialEq, Eq)]
pub enum Pasted {
    Text(String),
    /// A PNG.
    Image(Vec<u8>),
    /// The top-level pasted files and folders, in the spool.
    Files(Vec<PathBuf>),
}

/// From the Windows clipboard thread to the session.
pub enum FromWin {
    /// The clipboard changed to something not ours: what of it may be
    /// offered (nothing, when it holds nothing forwarded).
    Local {
        text: bool,
        image: bool,
        files: Vec<PathBuf>,
    },
    /// An application pastes the remote's `kind`: fetch it and answer.
    Paste {
        serial: u32,
        kind: Kind,
        reply: Sender<Result<Pasted, String>>,
    },
}

/// From the session to the Windows clipboard thread.
pub enum ToWin {
    /// The remote's selection changed: put (or withdraw) delayed formats.
    Remote { serial: u32, kinds: Kinds },
    /// Read the text (as UTF-8) or the picture (as PNG) now on the Windows
    /// clipboard, for the remote's request.
    Read {
        image: bool,
        reply: oneshot::Sender<Option<Vec<u8>>>,
    },
    /// Report the clipboard as it is, once the session is up.
    Resync,
    /// Leave the clipboard clean and end the thread.
    Quit,
}

/// The session's way to the clipboard thread.
#[derive(Clone)]
pub struct WinTx {
    tx: Sender<ToWin>,
    #[cfg(windows)]
    wake: Arc<AtomicIsize>,
}

impl WinTx {
    /// A sender with no thread behind it, and the receiving end, for tests.
    #[cfg(test)]
    pub fn detached() -> (Self, std::sync::mpsc::Receiver<ToWin>) {
        let (tx, rx) = channel();
        (
            Self {
                tx,
                #[cfg(windows)]
                wake: Arc::new(AtomicIsize::new(0)),
            },
            rx,
        )
    }

    /// False when the thread is gone.
    pub fn send(&self, cmd: ToWin) -> bool {
        let sent = self.tx.send(cmd).is_ok();
        #[cfg(windows)]
        if sent {
            win::wake(&self.wake);
        }
        sent
    }
}

/// The clipboard thread, to be shut down when the viewer ends.
pub struct ClipHandle {
    pub win: WinTx,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ClipHandle {
    pub fn shutdown(mut self) {
        let _ = self.win.send(ToWin::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Start the clipboard thread; changes and pastes come back on `events`.
pub fn start(events: mpsc::UnboundedSender<FromWin>) -> ClipHandle {
    let (tx, rx) = channel();
    #[cfg(windows)]
    {
        let wake = Arc::new(AtomicIsize::new(0));
        let thread = win::spawn(rx, events, wake.clone());
        ClipHandle {
            win: WinTx { tx, wake },
            thread,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (rx, events);
        ClipHandle {
            win: WinTx { tx },
            thread: None,
        }
    }
}

/// The remote's current offer.
struct RemoteOffer {
    serial: u32,
    kinds: Kinds,
    files: Vec<ClipboardFile>,
    /// The spooled top-level paths, fetched once per offer.
    spooled: Rc<OnceCell<Vec<PathBuf>>>,
    /// The picture, fetched once per offer, so a paste after one that gave
    /// up waiting gets the same fetch.
    picture: Rc<OnceCell<Vec<u8>>>,
    spool: Option<Rc<Spool>>,
    /// The job fetching the files, which a later paste joins.
    files_job: Option<u32>,
}

/// Where pasted files are spooled: under the temp directory, which on
/// Windows is the user's own.
pub fn spool_base() -> PathBuf {
    std::env::temp_dir().join("vexdesk").join("clipboard")
}

/// The session's half: runs the transfer engine for the clipboard thread.
pub struct Bridge {
    transfers: Transfers,
    win: WinTx,
    /// The serial of the offer we made for the Windows clipboard, while it
    /// still holds what we offered. Serial zero is a valid wire value, so it
    /// is an Option.
    local_serial: Rc<Cell<Option<u32>>>,
    /// What that offer holds, and the files behind it.
    local_kinds: Cell<Kinds>,
    local_files: RefCell<LocalFiles>,
    /// Bumped by every revocation, so files still being listed for an offer
    /// are not offered once something newer has happened.
    generation: Cell<u64>,
    /// Kept across revocations so a new offer never repeats a serial the
    /// remote still holds.
    last_serial: Cell<u32>,
    /// The remote's current offer, if it has one.
    remote: RefCell<Option<RemoteOffer>>,
    /// The Machine is on screen. Only then is the local clipboard offered,
    /// as the Linux Viewer does.
    shown: Cell<bool>,
    /// Pastes in progress, reported to the Machine's tab.
    jobs: Jobs,
    /// The jobs started and not yet ended, which Cancel stops: all of them,
    /// as the tab shows one bar. `Jobs` keeps no list a caller can read.
    running: Rc<RefCell<HashSet<u32>>>,
}

impl Bridge {
    /// `report` sees each paste that lasts long enough to show, as it goes.
    pub fn new(
        transfers: Transfers,
        win: WinTx,
        shown: bool,
        report: impl Fn(u32, Progress) + 'static,
    ) -> Rc<Self> {
        Rc::new(Self {
            transfers,
            win,
            local_serial: Rc::new(Cell::new(None)),
            local_kinds: Cell::new(Kinds::default()),
            local_files: RefCell::default(),
            generation: Cell::new(0),
            last_serial: Cell::new(0),
            remote: RefCell::new(None),
            shown: Cell::new(shown),
            jobs: Jobs::new(report),
            running: Rc::default(),
        })
    }

    /// Stop every paste in progress: each fetch is aborted, which tells the
    /// remote, and files half spooled for the offer are removed.
    pub fn cancel_pastes(&self) {
        let ids: Vec<u32> = self.running.borrow_mut().drain().collect();
        for id in ids {
            self.jobs.cancel(id);
        }
        // The aborted fetches drop their hold on the spool; with the offer's
        // gone too, it is deleted. Files already handed over stay.
        if let Some(offer) = self.remote.borrow_mut().as_mut() {
            if !offer.spooled.initialized() {
                offer.spool = None;
            }
        }
    }

    /// Run a paste as a job the tab can show and cancel.
    fn run_job<F, Fut>(&self, label: String, total: Option<u64>, work: F) -> u32
    where
        F: FnOnce(Meter) -> Fut,
        Fut: Future<Output = Result<(), TransferError>> + 'static,
    {
        let running = self.running.clone();
        let me = Rc::new(Cell::new(0));
        let this = me.clone();
        let id = self.jobs.run(label, total, |meter| {
            let fut = work(meter);
            async move {
                let r = fut.await;
                running.borrow_mut().remove(&this.get());
                r
            }
        });
        // The job runs only once this thread yields, so its id is set first.
        me.set(id);
        self.running.borrow_mut().insert(id);
        id
    }

    /// The Machine's tab was shown or left. Shown, it is offered the
    /// clipboard as it is now; left, it loses the offer.
    pub fn set_shown(self: &Rc<Self>, shown: bool) {
        if self.shown.replace(shown) == shown {
            return;
        }
        if shown {
            self.resync();
        } else {
            self.offer_local(false, false, Vec::new());
        }
    }

    /// Ask the clipboard thread to report what is on the clipboard now.
    pub fn resync(&self) {
        self.win.send(ToWin::Resync);
    }

    /// Nothing offered earlier stays readable: refuse new requests against
    /// it and stop what is being served.
    fn revoke_local(&self) {
        self.local_serial.set(None);
        self.generation.set(self.generation.get().wrapping_add(1));
        self.transfers.abort_serving();
    }

    pub fn on_peer(&self, msg: ClipboardMsg, payload: Bytes) {
        match self.transfers.on_msg(msg, payload) {
            Some(Event::Offer {
                serial,
                mime_types,
                files,
            }) => {
                // The remote's selection now holds the clipboard, so ours is
                // no longer on offer.
                self.revoke_local();
                let kinds = Kinds {
                    text: mime_types.iter().any(|m| is_text_mime(m)),
                    image: mime_types.iter().any(|m| m == PNG_MIME),
                    files: !files.is_empty(),
                };
                let previous = self.remote.replace(Some(RemoteOffer {
                    serial,
                    kinds,
                    files,
                    spooled: Rc::default(),
                    picture: Rc::default(),
                    spool: None,
                    files_job: None,
                }));
                // An application may still be reading the old files.
                if let Some(spool) = previous.and_then(|p| p.spool) {
                    retire(spool);
                }
                self.win.send(ToWin::Remote { serial, kinds });
            }
            Some(Event::Request { id, serial, item }) => self.on_request(id, serial, item),
            None => {}
        }
    }

    fn on_request(&self, id: u32, serial: u32, item: ClipboardItem) {
        let kinds = self.local_kinds.get();
        if self.local_serial.get() != Some(serial) {
            tracing::debug!(id, serial, "clipboard request refused");
            self.transfers.refuse(id);
            return;
        }
        match &item {
            ClipboardItem::Mime(m) if kinds.text && is_text_mime(m) => {
                self.serve_read(id, serial, false)
            }
            ClipboardItem::Mime(m) if kinds.image && m == PNG_MIME => {
                self.serve_read(id, serial, true)
            }
            ClipboardItem::File(_) => {
                let Some(path) = self.local_files.borrow().path_for(&item).map(PathBuf::from)
                else {
                    self.transfers.refuse(id);
                    return;
                };
                let transfers = self.transfers.clone();
                let current = self.local_serial.clone();
                tokio::task::spawn_local(async move {
                    let opened = open_source(&path).await;
                    // A revocation while the file opened has nothing to
                    // abort yet, so it is caught here instead.
                    if current.get() != Some(serial) {
                        transfers.refuse(id);
                        return;
                    }
                    match opened {
                        Ok(src) => transfers.serve(id, src),
                        Err(e) => {
                            tracing::warn!(id, path = %path.display(), error = %e, "clipboard file open failed");
                            transfers.refuse(id);
                        }
                    }
                });
            }
            ClipboardItem::Mime(_) => {
                tracing::debug!(id, serial, "clipboard request for a type not offered");
                self.transfers.refuse(id);
            }
        }
    }

    /// Serve the text or the picture the clipboard thread reads now.
    fn serve_read(&self, id: u32, serial: u32, image: bool) {
        let (reply, rx) = oneshot::channel();
        if !self.win.send(ToWin::Read { image, reply }) {
            self.transfers.refuse(id);
            return;
        }
        let transfers = self.transfers.clone();
        let current = self.local_serial.clone();
        tokio::task::spawn_local(async move {
            let bytes = tokio::time::timeout(READ_WAIT, rx)
                .await
                .ok()
                .and_then(Result::ok)
                .flatten();
            // The clipboard may have changed while it was read.
            if current.get() != Some(serial) {
                transfers.refuse(id);
                return;
            }
            match bytes {
                Some(b) if b.len() as u64 <= MAX_ITEM => {
                    transfers.serve(id, ReadSource(Cursor::new(b)));
                }
                _ => transfers.refuse(id),
            }
        });
    }

    /// Offer what the local clipboard holds, or withdraw the offer,
    /// replacing the last one. Copied files are listed off this thread
    /// first, as a big folder takes a while.
    fn offer_local(self: &Rc<Self>, text: bool, image: bool, files: Vec<PathBuf>) {
        self.revoke_local();
        if files.is_empty() {
            self.publish(text, image, LocalFiles::default());
            return;
        }
        let generation = self.generation.get();
        let this = Rc::clone(self);
        tokio::task::spawn_local(async move {
            let listed = match tokio::task::spawn_blocking(move || list_files(&files)).await {
                Ok(Ok(listed)) => listed,
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "the copied files are not offered");
                    LocalFiles::default()
                }
                Err(e) => {
                    tracing::warn!(error = %e, "listing the copied files failed");
                    LocalFiles::default()
                }
            };
            if this.generation.get() == generation {
                this.publish(text, image, listed);
            }
        });
    }

    /// Send the offer; an empty one withdraws the previous one.
    fn publish(&self, text: bool, image: bool, files: LocalFiles) {
        let serial = self.last_serial.get().wrapping_add(1);
        self.last_serial.set(serial);
        let kinds = Kinds {
            text,
            image,
            files: !files.entries.is_empty(),
        };
        if kinds.any() {
            self.local_serial.set(Some(serial));
        }
        self.local_kinds.set(kinds);
        let entries = files.entries.clone();
        *self.local_files.borrow_mut() = files;
        let mut mime_types = if text {
            forwardable_mimes(&[TEXT_MIME.to_string()])
        } else {
            Vec::new()
        };
        if image {
            mime_types.push(PNG_MIME.to_string());
        }
        let transfers = self.transfers.clone();
        tokio::task::spawn_local(async move {
            let _ = transfers
                .send(ClipboardMsg::Offer {
                    serial,
                    mime_types,
                    files: entries,
                })
                .await;
        });
    }

    pub fn on_win(self: &Rc<Self>, event: FromWin) {
        match event {
            FromWin::Local { text, image, files } if self.shown.get() => {
                self.offer_local(text, image, files)
            }
            FromWin::Local { .. } => self.revoke_local(),
            FromWin::Paste {
                serial,
                kind,
                reply,
            } => self.paste(serial, kind, reply),
        }
    }

    /// An application pastes the remote's `kind`: fetch it.
    fn paste(&self, serial: u32, kind: Kind, reply: Sender<Result<Pasted, String>>) {
        let mut remote = self.remote.borrow_mut();
        let Some(offer) = remote
            .as_mut()
            .filter(|o| o.serial == serial && o.kinds.has(kind))
        else {
            let _ = reply.send(Err("the offer was replaced".into()));
            return;
        };
        let transfers = self.transfers.clone();
        match kind {
            Kind::Text => {
                self.run_job(describe_mime(TEXT_MIME), None, |meter| async move {
                    let (result, outcome) =
                        match fetch_bytes(&transfers, TEXT_MIME, serial, &meter).await {
                            Ok(bytes) => (
                                String::from_utf8(bytes)
                                    .map(Pasted::Text)
                                    .map_err(|_| "the text is not UTF-8".to_string()),
                                Ok(()),
                            ),
                            Err(e) => (Err(e.to_string()), Err(e)),
                        };
                    let _ = reply.send(result);
                    outcome
                });
            }
            Kind::Image => {
                let picture = offer.picture.clone();
                self.run_job(describe_mime(PNG_MIME), None, |meter| async move {
                    let fetched = picture
                        .get_or_try_init(|| fetch_bytes(&transfers, PNG_MIME, serial, &meter))
                        .await;
                    match fetched {
                        Ok(png) => {
                            let _ = reply.send(Ok(Pasted::Image(png.clone())));
                            Ok(())
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e.to_string()));
                            Err(e)
                        }
                    }
                });
            }
            // Windows gives up on a paste after 30 s and the user pastes
            // again: that paste waits for the fetch already running, so the
            // tab keeps one bar, and a cancel answers it too.
            Kind::Files
                if offer
                    .files_job
                    .is_some_and(|id| self.running.borrow().contains(&id)) =>
            {
                let spooled = offer.spooled.clone();
                tokio::task::spawn_local(async move {
                    // A failed or cancelled fetch is the running job's to
                    // report; this paste is just let go.
                    let joined = spooled
                        .get_or_try_init(|| async { Err(TransferError::Aborted) })
                        .await;
                    if let Ok(paths) = joined {
                        let _ = reply.send(Ok(Pasted::Files(paths.clone())));
                    }
                });
            }
            Kind::Files => {
                // Checked before the sizes are summed for the progress.
                if let Err(e) = validate_files(&offer.files) {
                    let _ = reply.send(Err(e.to_string()));
                    return;
                }
                if offer.spool.is_none() {
                    match Spool::create_in(&spool_base()) {
                        Ok(s) => offer.spool = Some(Rc::new(s)),
                        Err(e) => {
                            let _ = reply.send(Err(format!("clipboard spool: {e}")));
                            return;
                        }
                    }
                }
                let files = offer.files.clone();
                let spooled = offer.spooled.clone();
                let spool = offer.spool.clone().expect("just created");
                let (label, total) = describe_files(&files);
                offer.files_job = Some(self.run_job(label, total, |meter| async move {
                    let fetched = spooled
                        .get_or_try_init(|| fetch_files(&transfers, &files, serial, &spool, &meter))
                        .await;
                    match fetched {
                        Ok(paths) => {
                            let _ = reply.send(Ok(Pasted::Files(paths.clone())));
                            Ok(())
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e.to_string()));
                            Err(e)
                        }
                    }
                }));
            }
        }
    }
}

/// Fetch one item of the remote's offer into memory.
async fn fetch_bytes(
    transfers: &Transfers,
    mime: &str,
    serial: u32,
    meter: &Meter,
) -> Result<Vec<u8>, TransferError> {
    let (sink, mut chunks) = mpsc::channel::<Bytes>(WINDOW as usize + 2);
    let collect = async {
        let mut all = Vec::new();
        while let Some(c) = chunks.recv().await {
            all.extend_from_slice(&c);
        }
        all
    };
    let fetch = transfers.fetch(
        ClipboardItem::Mime(mime.to_string()),
        serial,
        meter.wrap(sink),
        Some(MAX_ITEM),
    );
    let (fetched, bytes) = tokio::join!(fetch, collect);
    fetched.map(|_| bytes)
}

// The wire carries "\n" line ends and UTF-8; Windows text is "\r\n" UTF-16
// with a terminating NUL.

/// Windows text (UTF-16, maybe NUL-terminated) as wire text.
#[cfg_attr(not(windows), allow(dead_code))]
fn from_windows_text(units: &[u16]) -> String {
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end]).replace("\r\n", "\n")
}

/// Wire text as NUL-terminated Windows text.
#[cfg_attr(not(windows), allow(dead_code))]
fn to_windows_text(text: &str) -> Vec<u16> {
    let mut out: Vec<u16> = Vec::with_capacity(text.len() + 1);
    let mut prev_cr = false;
    for u in text.encode_utf16() {
        if u == u16::from(b'\n') && !prev_cr {
            out.push(u16::from(b'\r'));
        }
        prev_cr = u == u16::from(b'\r');
        out.push(u);
    }
    out.push(0);
    out
}

#[cfg(windows)]
mod win {
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::mpsc::{Receiver, RecvTimeoutError};
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::sync::mpsc::UnboundedSender;
    use windows_sys::Win32::Foundation::{GlobalFree, HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::DataExchange::{
        AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
        GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetMessageW, PostMessageW, PostQuitMessage,
        RegisterClassW, HWND_MESSAGE, MSG, WM_APP, WM_CLIPBOARDUPDATE, WM_RENDERFORMAT, WNDCLASSW,
    };

    use super::formats::{dib_to_png, dropfiles, parse_dropfiles, png_to_dib};
    use super::{from_windows_text, to_windows_text, FromWin, Kind, Kinds, Pasted, ToWin};

    const CF_DIB: u32 = 8;
    const CF_UNICODETEXT: u32 = 13;
    const CF_HDROP: u32 = 15;
    /// How long a paste waits for the remote's text before it gives up.
    const PASTE_WAIT: Duration = Duration::from_secs(10);
    /// How long a paste waits for a picture or files. Windows gives up on a
    /// delayed render after 30 s; the fetch goes on after this, and files
    /// fetched for the offer are there at once for the next paste.
    const LONG_PASTE_WAIT: Duration = Duration::from_secs(25);

    struct State {
        rx: Receiver<ToWin>,
        events: UnboundedSender<FromWin>,
        /// The serial of the remote offer now on the clipboard, and what of
        /// it is there.
        remote: Option<(u32, Kinds)>,
        /// Password managers mark what they copy with this format.
        exclude: u32,
        /// The clipboard sequence number of the text or picture last
        /// offered, or 0 when what is on it is not on offer. A read of any
        /// other state is refused, so a copy made since (a password, say) is
        /// never served.
        offered_seq: u32,
    }

    thread_local! {
        // Only the clipboard thread's window procedure touches this. Never
        // hold the borrow across a Win32 call: some of them send messages
        // straight back to the window procedure.
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// The clipboard format a kind is put on the clipboard as.
    fn format(kind: Kind) -> u32 {
        match kind {
            Kind::Text => CF_UNICODETEXT,
            Kind::Image => CF_DIB,
            Kind::Files => CF_HDROP,
        }
    }

    /// Wake the thread so it drains its command queue.
    pub fn wake(hwnd: &AtomicIsize) {
        let h = hwnd.load(Ordering::Acquire);
        if h != 0 {
            // SAFETY: posting a message to a window handle is safe even if
            // the window is gone; the call then just fails.
            unsafe { PostMessageW(h as HWND, WM_APP, 0, 0) };
        }
    }

    pub fn spawn(
        rx: Receiver<ToWin>,
        events: UnboundedSender<FromWin>,
        wake: Arc<AtomicIsize>,
    ) -> Option<std::thread::JoinHandle<()>> {
        let started = std::thread::Builder::new()
            .name("vexdesk-clipboard".into())
            .spawn(move || run(rx, events, wake));
        match started {
            Ok(t) => Some(t),
            Err(e) => {
                tracing::warn!(error = %e, "cannot start the clipboard thread; no clipboard");
                None
            }
        }
    }

    fn run(rx: Receiver<ToWin>, events: UnboundedSender<FromWin>, wake: Arc<AtomicIsize>) {
        let class = wide("vexdesk-clipboard");
        // SAFETY: plain Win32 calls with valid arguments: `class` outlives
        // them, the window procedure is a function of this module, and `msg`
        // is a C struct that GetMessageW fills in.
        unsafe {
            let hinstance = GetModuleHandleW(std::ptr::null());
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wndproc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            );
            if hwnd.is_null() || AddClipboardFormatListener(hwnd) == 0 {
                tracing::warn!("cannot watch the clipboard; no clipboard");
                return;
            }
            let exclude = RegisterClipboardFormatW(
                wide("ExcludeClipboardContentFromMonitorProcessing").as_ptr(),
            );
            STATE.with(|s| {
                *s.borrow_mut() = Some(State {
                    rx,
                    events,
                    remote: None,
                    exclude,
                    offered_seq: 0,
                });
            });
            wake.store(hwnd as isize, Ordering::Release);
            // Commands queued before the window existed.
            pump(hwnd);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                windows_sys::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
            }
            wake.store(0, Ordering::Release);
            RemoveClipboardFormatListener(hwnd);
            DestroyWindow(hwnd);
        }
        STATE.with(|s| *s.borrow_mut() = None);
    }

    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // A panic must not unwind into Windows.
        let handled = std::panic::catch_unwind(|| match msg {
            WM_APP => {
                pump(hwnd);
                true
            }
            WM_CLIPBOARDUPDATE => {
                report_local(hwnd);
                true
            }
            WM_RENDERFORMAT => {
                let kind = [Kind::Text, Kind::Image, Kind::Files]
                    .into_iter()
                    .find(|&k| format(k) == wparam as u32);
                if let Some(kind) = kind {
                    render(kind);
                }
                true
            }
            _ => false,
        });
        if matches!(handled, Ok(true)) {
            return 0;
        }
        // SAFETY: the arguments are the ones Windows gave us.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn next_command() -> Option<ToWin> {
        STATE.with(|s| {
            let s = s.borrow();
            s.as_ref()?.rx.try_recv().ok()
        })
    }

    fn pump(hwnd: HWND) {
        while let Some(cmd) = next_command() {
            match cmd {
                ToWin::Remote { serial, kinds } => {
                    STATE.with(|s| {
                        if let Some(s) = s.borrow_mut().as_mut() {
                            s.remote = kinds.any().then_some((serial, kinds));
                        }
                    });
                    if kinds.any() {
                        offer_delayed(hwnd, kinds);
                    } else {
                        clear_if_ours(hwnd);
                    }
                }
                ToWin::Read { image, reply } => {
                    let read = if image {
                        read_offered(hwnd, CF_DIB).and_then(|dib| dib_to_png(&dib))
                    } else {
                        read_offered(hwnd, CF_UNICODETEXT).map(|bytes| {
                            let units: Vec<u16> = bytes
                                .chunks_exact(2)
                                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                                .collect();
                            from_windows_text(&units).into_bytes()
                        })
                    };
                    let _ = reply.send(read);
                }
                ToWin::Resync => report_local(hwnd),
                ToWin::Quit => {
                    clear_if_ours(hwnd);
                    // SAFETY: ends this thread's message loop.
                    unsafe { PostQuitMessage(0) };
                    return;
                }
            }
        }
    }

    /// Open the clipboard, retrying: another program may hold it briefly.
    fn open(hwnd: HWND) -> bool {
        for _ in 0..10 {
            // SAFETY: `hwnd` is our window.
            if unsafe { OpenClipboard(hwnd) } != 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    fn owner_is_us(hwnd: HWND) -> bool {
        // SAFETY: no arguments; returns a handle or null.
        unsafe { GetClipboardOwner() == hwnd }
    }

    fn available(format: u32) -> bool {
        // SAFETY: format queries take no pointers.
        unsafe { IsClipboardFormatAvailable(format) != 0 }
    }

    /// Tell the session what the clipboard holds, unless it is ours.
    fn report_local(hwnd: HWND) {
        if owner_is_us(hwnd) {
            return;
        }
        let exclude = STATE.with(|s| s.borrow().as_ref().map_or(0, |s| s.exclude));
        // The sequence number comes first: a copy made after it changes the
        // number, so the formats checked next can never be those of newer
        // content that this number would then vouch for.
        // SAFETY: takes no arguments.
        let seq = unsafe { GetClipboardSequenceNumber() };
        let excluded = exclude != 0 && available(exclude);
        let text = !excluded && available(CF_UNICODETEXT);
        let image = !excluded && available(CF_DIB);
        let files = if !excluded && available(CF_HDROP) {
            read_files(hwnd, seq, exclude)
        } else {
            Vec::new()
        };
        STATE.with(|s| {
            if let Some(s) = s.borrow_mut().as_mut() {
                s.offered_seq = if text || image { seq } else { 0 };
                let _ = s.events.send(FromWin::Local { text, image, files });
            }
        });
    }

    /// Own the clipboard with formats that are rendered only when pasted.
    fn offer_delayed(hwnd: HWND, kinds: Kinds) {
        if !open(hwnd) {
            tracing::warn!("clipboard busy; the remote's copy was not offered");
            return;
        }
        // SAFETY: we have the clipboard open; a null handle promises the
        // data later, in WM_RENDERFORMAT.
        unsafe {
            EmptyClipboard();
            for kind in [Kind::Text, Kind::Image, Kind::Files] {
                if kinds.has(kind) {
                    SetClipboardData(format(kind), std::ptr::null_mut());
                }
            }
            CloseClipboard();
        }
    }

    /// Empty the clipboard if what is on it is only our promise.
    fn clear_if_ours(hwnd: HWND) {
        if owner_is_us(hwnd) && open(hwnd) {
            // SAFETY: the clipboard is open.
            unsafe {
                EmptyClipboard();
                CloseClipboard();
            }
        }
    }

    /// The bytes of `format` on the open clipboard.
    fn clipboard_bytes(format: u32) -> Option<Vec<u8>> {
        // SAFETY: the caller has the clipboard open, so the handle stays
        // valid until it is closed; the lock gives a pointer to GlobalSize
        // bytes, read no further than that.
        unsafe {
            let handle = GetClipboardData(format);
            if handle.is_null() {
                return None;
            }
            let ptr = GlobalLock(handle);
            if ptr.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(ptr as *const u8, GlobalSize(handle)).to_vec();
            GlobalUnlock(handle);
            Some(bytes)
        }
    }

    /// The bytes of `format`, or None if it is ours or no longer the
    /// content that was offered.
    fn read_offered(hwnd: HWND, format: u32) -> Option<Vec<u8>> {
        if owner_is_us(hwnd) || !open(hwnd) {
            return None;
        }
        let offered = STATE.with(|s| s.borrow().as_ref().map_or(0, |s| s.offered_seq));
        // SAFETY: takes no arguments.
        let current = unsafe { GetClipboardSequenceNumber() };
        let bytes = if offered != 0 && offered == current {
            clipboard_bytes(format)
        } else {
            None
        };
        // SAFETY: the clipboard is open.
        unsafe { CloseClipboard() };
        bytes
    }

    /// The paths of the files copied in Explorer, if the clipboard is still
    /// the content of `seq` and not marked excluded.
    fn read_files(hwnd: HWND, seq: u32, exclude: u32) -> Vec<PathBuf> {
        if !open(hwnd) {
            return Vec::new();
        }
        // The clipboard cannot change while it is open, so the checks hold
        // for what is read under them.
        // SAFETY: takes no arguments.
        let same = seq == unsafe { GetClipboardSequenceNumber() };
        let block = if same && !(exclude != 0 && available(exclude)) {
            clipboard_bytes(CF_HDROP)
        } else {
            None
        };
        // SAFETY: the clipboard is open.
        unsafe { CloseClipboard() };
        parse_dropfiles(&block.unwrap_or_default())
            .into_iter()
            .map(|p| PathBuf::from(OsString::from_wide(&p)))
            .collect()
    }

    /// An application pastes: get the remote's content and hand it over.
    /// The requester has the clipboard open, so there is no OpenClipboard
    /// here.
    fn render(kind: Kind) {
        let Some((serial, events)) = STATE.with(|s| {
            let s = s.borrow();
            let s = s.as_ref()?;
            let (serial, kinds) = s.remote?;
            kinds.has(kind).then(|| (serial, s.events.clone()))
        }) else {
            return;
        };
        let (reply, answer) = std::sync::mpsc::channel();
        if events
            .send(FromWin::Paste {
                serial,
                kind,
                reply,
            })
            .is_err()
        {
            return;
        }
        let pasted = match kind {
            Kind::Text => answer.recv_timeout(PASTE_WAIT).ok(),
            Kind::Image | Kind::Files => match answer.recv_timeout(LONG_PASTE_WAIT) {
                Ok(answer) => Some(answer),
                Err(RecvTimeoutError::Timeout) => {
                    tracing::warn!(?kind, "the remote's copy is still on its way; paste again");
                    None
                }
                // The paste was cancelled, or the Session ended.
                Err(RecvTimeoutError::Disconnected) => {
                    tracing::info!(?kind, "paste from the remote stopped");
                    None
                }
            },
        };
        let bytes = match pasted {
            Some(Ok(Pasted::Text(text))) => to_windows_text(&text)
                .iter()
                .flat_map(|u| u.to_le_bytes())
                .collect(),
            Some(Ok(Pasted::Image(png))) => match png_to_dib(&png) {
                Some(dib) => dib,
                None => {
                    tracing::warn!("the remote's picture does not decode");
                    return;
                }
            },
            Some(Ok(Pasted::Files(paths))) => {
                let paths: Vec<Vec<u16>> = paths
                    .iter()
                    .map(|p| p.as_os_str().encode_wide().collect())
                    .collect();
                dropfiles(&paths)
            }
            Some(Err(e)) => {
                tracing::warn!(error = %e, "paste from the remote failed");
                return;
            }
            None => return,
        };
        set_data(format(kind), &bytes);
    }

    /// Hand `bytes` to the open clipboard as `format`.
    fn set_data(format: u32, bytes: &[u8]) {
        // SAFETY: a moveable block of exactly `bytes.len()` bytes is filled
        // under its lock and then handed to the clipboard, which owns it on
        // success; on failure we free it.
        unsafe {
            let block = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
            if block.is_null() {
                return;
            }
            let ptr = GlobalLock(block);
            if ptr.is_null() {
                GlobalFree(block);
                return;
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
            GlobalUnlock(block);
            if SetClipboardData(format, block).is_null() {
                GlobalFree(block);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gliff_proto::clipboard::TEXT_MIMES;
    use gliff_transport::clipboard::{outbound_channel, Side};
    use tokio::task::LocalSet;

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// A Windows copy of text, or of nothing forwarded.
    fn copied(text: bool) -> FromWin {
        FromWin::Local {
            text,
            image: false,
            files: vec![],
        }
    }

    /// The serial of the remote offer a paste may fetch `kind` from.
    fn remote_serial(bridge: &Bridge, kind: Kind) -> Option<u32> {
        let remote = bridge.remote.borrow();
        remote
            .as_ref()
            .filter(|o| o.kinds.has(kind))
            .map(|o| o.serial)
    }

    #[test]
    fn text_crosses_with_the_right_line_ends() {
        let units: Vec<u16> = "a\r\nb\r\n\0junk".encode_utf16().collect();
        assert_eq!(from_windows_text(&units), "a\nb\n");
        let back = to_windows_text("a\nb\r\nc\u{e9}\u{1F600}");
        assert_eq!(*back.last().unwrap(), 0);
        let s = String::from_utf16(&back[..back.len() - 1]).unwrap();
        assert_eq!(s, "a\r\nb\r\nc\u{e9}\u{1F600}");
        assert_eq!(to_windows_text(""), vec![0]);
    }

    #[test]
    fn a_remote_text_offer_reaches_the_clipboard_thread_and_replaces_ours() {
        let rt = rt();
        LocalSet::new().block_on(&rt, async {
            let (out, _out_rx) = outbound_channel();
            let (win, from_bridge) = WinTx::detached();
            let bridge = Bridge::new(Transfers::new(out, Side::Client), win, true, |_, _| {});
            bridge.on_win(copied(true));
            assert_eq!(bridge.local_serial.get(), Some(1));
            bridge.on_peer(
                ClipboardMsg::Offer {
                    serial: 9,
                    mime_types: vec!["text/plain".into()],
                    files: vec![],
                },
                Bytes::new(),
            );
            assert_eq!(bridge.local_serial.get(), None);
            assert_eq!(remote_serial(&bridge, Kind::Text), Some(9));
            assert!(matches!(
                from_bridge.try_recv(),
                Ok(ToWin::Remote {
                    serial: 9,
                    kinds: Kinds { text: true, .. }
                })
            ));
        });
    }

    #[test]
    fn an_offer_without_text_withdraws_the_remote_text() {
        let rt = rt();
        LocalSet::new().block_on(&rt, async {
            let (out, _out_rx) = outbound_channel();
            let (win, from_bridge) = WinTx::detached();
            let bridge = Bridge::new(Transfers::new(out, Side::Client), win, true, |_, _| {});
            bridge.on_peer(
                ClipboardMsg::Offer {
                    serial: 3,
                    mime_types: vec!["image/png".into()],
                    files: vec![],
                },
                Bytes::new(),
            );
            assert_eq!(remote_serial(&bridge, Kind::Text), None);
            assert!(matches!(
                from_bridge.try_recv(),
                Ok(ToWin::Remote {
                    serial: 3,
                    kinds: Kinds { text: false, .. }
                })
            ));
        });
    }

    #[test]
    fn a_local_change_is_offered_and_a_non_text_change_withdraws_it() {
        let rt = rt();
        LocalSet::new().block_on(&rt, async {
            let (out, mut out_rx) = outbound_channel();
            let (win, _from_bridge) = WinTx::detached();
            let bridge = Bridge::new(Transfers::new(out, Side::Client), win, true, |_, _| {});
            bridge.on_win(copied(true));
            let (m, _) = out_rx.recv().await.unwrap();
            match m {
                ClipboardMsg::Offer {
                    serial,
                    mime_types,
                    files,
                } => {
                    assert_eq!(serial, 1);
                    assert!(mime_types.iter().any(|m| m == TEXT_MIME));
                    assert!(mime_types.len() == TEXT_MIMES.len() && files.is_empty());
                }
                other => panic!("{other:?}"),
            }
            bridge.on_win(copied(false));
            let (m, _) = out_rx.recv().await.unwrap();
            assert_eq!(
                m,
                ClipboardMsg::Offer {
                    serial: 2,
                    mime_types: vec![],
                    files: vec![]
                }
            );
            assert_eq!(bridge.local_serial.get(), None);
        });
    }

    #[test]
    fn a_request_against_a_replaced_or_non_text_offer_is_refused() {
        let rt = rt();
        LocalSet::new().block_on(&rt, async {
            let (out, mut out_rx) = outbound_channel();
            let (win, from_bridge) = WinTx::detached();
            let bridge = Bridge::new(Transfers::new(out, Side::Client), win, true, |_, _| {});
            bridge.on_win(copied(true));
            let _offer = out_rx.recv().await.unwrap();
            // Stale serial.
            bridge.on_peer(
                ClipboardMsg::Request {
                    id: 2,
                    serial: 99,
                    item: ClipboardItem::Mime(TEXT_MIME.into()),
                },
                Bytes::new(),
            );
            // Right serial, wrong kind of item.
            bridge.on_peer(
                ClipboardMsg::Request {
                    id: 4,
                    serial: 1,
                    item: ClipboardItem::File(0),
                },
                Bytes::new(),
            );
            for id in [2, 4] {
                let (m, _) = out_rx.recv().await.unwrap();
                assert_eq!(m, ClipboardMsg::Abort { id });
            }
            assert!(from_bridge.try_recv().is_err());
        });
    }

    #[test]
    fn a_request_is_served_from_the_text_the_clipboard_thread_reads() {
        let rt = rt();
        LocalSet::new().block_on(&rt, async {
            let (out, mut out_rx) = outbound_channel();
            let (win, from_bridge) = WinTx::detached();
            let bridge = Bridge::new(Transfers::new(out, Side::Client), win, true, |_, _| {});
            bridge.on_win(copied(true));
            let _offer = out_rx.recv().await.unwrap();
            bridge.on_peer(
                ClipboardMsg::Request {
                    id: 2,
                    serial: 1,
                    item: ClipboardItem::Mime("text/plain".into()),
                },
                Bytes::new(),
            );
            let Ok(ToWin::Read {
                image: false,
                reply,
            }) = from_bridge.try_recv()
            else {
                panic!("no read request");
            };
            reply.send(Some("h\u{e9}llo".as_bytes().to_vec())).unwrap();
            let (m, payload) = out_rx.recv().await.unwrap();
            assert!(matches!(
                m,
                ClipboardMsg::Data {
                    id: 2,
                    offset: 0,
                    ..
                }
            ));
            assert_eq!(&payload[..], "h\u{e9}llo".as_bytes());
        });
    }

    #[test]
    fn a_paste_fetches_the_remote_text() {
        let rt = rt();
        LocalSet::new().block_on(&rt, async {
            let (out, mut out_rx) = outbound_channel();
            let (win, _from_bridge) = WinTx::detached();
            let transfers = Transfers::new(out, Side::Client);
            let bridge = Bridge::new(transfers.clone(), win, true, |_, _| {});
            bridge.on_peer(
                ClipboardMsg::Offer {
                    serial: 5,
                    mime_types: vec!["text/plain;charset=utf-8".into()],
                    files: vec![],
                },
                Bytes::new(),
            );
            let (reply, answer) = channel();
            bridge.on_win(FromWin::Paste {
                serial: 5,
                kind: Kind::Text,
                reply,
            });
            let (m, _) = out_rx.recv().await.unwrap();
            let ClipboardMsg::Request { id, serial, item } = m else {
                panic!("no request");
            };
            assert_eq!(serial, 5);
            assert_eq!(item, ClipboardItem::Mime(TEXT_MIME.into()));
            let body = Bytes::from_static("pasted \u{e9}".as_bytes());
            transfers.on_msg(
                ClipboardMsg::Data {
                    id,
                    offset: 0,
                    data_len: body.len() as u32,
                    done: true,
                },
                body,
            );
            // Let the fetch finish, then read what it answered.
            for _ in 0..50 {
                if let Ok(r) = answer.try_recv() {
                    assert_eq!(r, Ok(Pasted::Text("pasted \u{e9}".to_string())));
                    return;
                }
                tokio::task::yield_now().await;
            }
            panic!("no answer");
        });
    }

    #[test]
    fn a_paste_against_a_replaced_offer_fails() {
        let rt = rt();
        LocalSet::new().block_on(&rt, async {
            let (out, _out_rx) = outbound_channel();
            let (win, _from_bridge) = WinTx::detached();
            let bridge = Bridge::new(Transfers::new(out, Side::Client), win, true, |_, _| {});
            let (reply, answer) = channel();
            bridge.on_win(FromWin::Paste {
                serial: 1,
                kind: Kind::Text,
                reply,
            });
            assert!(answer.try_recv().unwrap().is_err());
        });
    }
}
