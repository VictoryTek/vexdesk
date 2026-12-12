//! Clipboard between Windows and the remote: text, pictures and files.
//!
//! Nothing is pushed. When the Windows clipboard changes the session offers
//! what it holds; the remote asks for the bytes only when something there
//! pastes. The other way round, a remote offer puts *delayed* formats on the
//! Windows clipboard and Windows asks us to render one (`WM_RENDERFORMAT`)
//! only when an application pastes, which is when it is fetched.
//!
//! Text crosses as UTF-8, formatted text (`HTML Format`) as `text/html`, a
//! picture (`CF_DIB`) as PNG, and copied files
//! (`CF_HDROP`) as the offer's file list, served from disk. The remote's
//! files go on the Windows clipboard as virtual files, as Remote Desktop
//! does: an OLE data object names them (`CFSTR_FILEDESCRIPTORW`) and hands
//! out a stream per file (`CFSTR_FILECONTENTS`) that fetches it only when
//! read, so a copy alone fetches nothing.
//!
//! Copied files are the exception to "offers go out at once": the Machine
//! starts fetching a file offer as soon as anything there looks at its
//! clipboard (GNOME Files does on focus), paste or not, and that cannot be
//! changed on its side. So the files are held, and offered on Ctrl+V (see
//! `net::PasteIntent`); a Cancel takes them back.
//!
//! A paste that takes a while shows in the Machine's tab with a Cancel,
//! whichever way it goes.
//!
//! Two halves, joined by channels: a [`Bridge`] on the session's thread runs
//! the shared transfer engine, and on Windows a thread of its own owns a
//! hidden window that sees clipboard changes and renders on demand.

// Only Windows has a clipboard thread to talk to; elsewhere the crate just
// has to build.
#![cfg_attr(not(windows), allow(dead_code))]

mod formats;
#[cfg(windows)]
mod ole;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::future::Future;
use std::io;
use std::io::Cursor;
use std::path::PathBuf;
use std::rc::Rc;
#[cfg(windows)]
use std::sync::atomic::AtomicIsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use gliff_proto::clipboard::{
    forwardable_mimes, is_text_mime, validate_files, MAX_ITEM, TEXT_MIME, WINDOW,
};
use gliff_proto::{ClipboardFile, ClipboardItem, ClipboardMsg};
use gliff_transport::clipboard::files::{list_files, open_source, LocalFiles};
use gliff_transport::clipboard::progress::{describe_files, describe_mime, Jobs, Meter, Progress};
use gliff_transport::clipboard::{
    ChunkSink, ChunkSource, Event, ReadSource, TransferError, Transfers,
};
use tokio::sync::{mpsc, oneshot, OnceCell};
use tokio::task::JoinSet;

/// How long the Windows side waits for the local text or picture to be read.
const READ_WAIT: Duration = Duration::from_secs(10);
/// The wire type of a picture.
pub const PNG_MIME: &str = "image/png";
/// The wire type of formatted text.
pub const HTML_MIME: &str = "text/html";
/// How long a paste of files waits, with no file being read, for the next one
/// to be opened (by Windows, or asked for by the Machine) before the paste
/// counts as over.
const STREAM_GRACE: Duration = Duration::from_secs(5);
/// How long released files stay on offer with no file asked for (Ctrl+V went
/// to something that does not paste files) before they are held again, or
/// the Machine's next look at its clipboard would start the transfer.
#[cfg(not(test))]
const RELEASE_IDLE: Duration = Duration::from_secs(10);
#[cfg(test)]
const RELEASE_IDLE: Duration = Duration::from_millis(100);

/// What a clipboard offer holds, of the kinds forwarded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kinds {
    pub text: bool,
    pub image: bool,
    pub html: bool,
    pub files: bool,
}

impl Kinds {
    fn any(self) -> bool {
        self.text || self.image || self.html || self.files
    }

    fn has(self, kind: Kind) -> bool {
        match kind {
            Kind::Text => self.text,
            Kind::Image => self.image,
            Kind::Html => self.html,
        }
    }
}

/// A kind of clipboard content pasted whole; files are read as streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Image,
    Html,
}

impl Kind {
    /// The kind's type on the wire.
    fn mime(self) -> &'static str {
        match self {
            Kind::Text => TEXT_MIME,
            Kind::Image => PNG_MIME,
            Kind::Html => HTML_MIME,
        }
    }
}

/// The remote's content, fetched for a paste.
#[derive(Debug, PartialEq, Eq)]
pub enum Pasted {
    Text(String),
    /// A PNG.
    Image(Vec<u8>),
    Html(String),
}

/// From the Windows clipboard thread to the session.
pub enum FromWin {
    /// The clipboard changed to something not ours: what of it may be
    /// offered (nothing, when it holds nothing forwarded).
    Local {
        text: bool,
        image: bool,
        html: bool,
        files: Vec<PathBuf>,
        /// The serial of the last remote offer the thread had heard of when
        /// it saw this change, or 0 before any. Only the thread knows which of
        /// the two came first.
        seen_server: u32,
    },
    /// The clipboard now holds another Session's offer, which is not a local
    /// copy: what was offered earlier is gone.
    Taken,
    /// An application pastes the remote's text or picture: fetch it and
    /// answer.
    Paste {
        serial: u32,
        kind: Kind,
        reply: Sender<Result<Pasted, String>>,
    },
    /// An application read the names of the remote's files, as a paste
    /// does before it reads any file.
    Listed { serial: u32 },
    /// An application reads the remote's file `index` of the offer: fetch
    /// it into `chunks`, each chunk as it comes and then `None` once the
    /// whole file is in. A channel closed before that is a failed read.
    Stream {
        serial: u32,
        index: u32,
        chunks: mpsc::Sender<Option<Bytes>>,
    },
}

/// From the session to the Windows clipboard thread.
pub enum ToWin {
    /// The remote's selection changed: put (or withdraw) delayed formats.
    /// `files` is the offer's file list, checked, when `kinds.files`.
    Remote {
        serial: u32,
        kinds: Kinds,
        files: Vec<ClipboardFile>,
        /// Set while the offer's pastes are cancelled, so a read that fails
        /// then tells the reader it was cancelled, not broken.
        cancelled: Arc<AtomicBool>,
    },
    /// The Machine's selection changed while its tab was not shown: the
    /// Windows clipboard is left alone, but later copies were made after it.
    Seen { serial: u32 },
    /// Read the text (as UTF-8), the picture (as PNG) or the formatted text
    /// (as HTML) now on the Windows
    /// clipboard, for the remote's request.
    Read {
        kind: Kind,
        reply: oneshot::Sender<Option<Vec<u8>>>,
    },
    /// Report the clipboard as it is, once the tab is shown.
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
    /// A sender with no thread behind it, and the receiving end, which
    /// tests read and [`off`] drops.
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

/// A handle with no clipboard thread, for when sharing is off: the Windows
/// clipboard is neither watched nor written.
pub fn off() -> ClipHandle {
    ClipHandle {
        win: WinTx::detached().0,
        thread: None,
    }
}

/// The remote's current offer.
struct RemoteOffer {
    serial: u32,
    kinds: Kinds,
    files: Vec<ClipboardFile>,
    /// The picture, fetched once per offer, so a paste after one that gave
    /// up waiting gets the same fetch.
    picture: Rc<OnceCell<Vec<u8>>>,
    /// The job of the paste reading the files, and its way to take the
    /// next file Windows opens.
    files_job: Option<(u32, mpsc::UnboundedSender<FileRead>)>,
    /// After a Cancel, reads are refused until a new paste reads the file
    /// names, so the cancelled paste does not go on with its next file.
    /// Shared with the offer's streams, so their reads fail as cancelled.
    refusing: Arc<AtomicBool>,
}

/// One file of the offer to fetch into a reader's stream: its index, size
/// and the stream.
type FileRead = (u32, u64, mpsc::Sender<Option<Bytes>>);

/// The Machine's paste of our files.
#[derive(Default)]
enum FilePaste {
    #[default]
    None,
    /// Its job, which may have ended since.
    Job {
        job: u32,
        /// Takes the next file the Machine asks for: its index, and the end
        /// of its serve.
        files: mpsc::UnboundedSender<(u32, ServeEnd)>,
        meter: Meter,
    },
    /// Cancelled, so it does not go on with its next file. A new paste, which
    /// starts at the first one, ends this.
    Stopped,
}

/// Told how a serve ended: all of it sent, or a failed read. Dropped with
/// neither, the serve was cut off.
type ServeEnd = oneshot::Receiver<io::Result<()>>;

/// What one serve to the Machine tells its paste's job: the bytes gone out,
/// and its [`ServeEnd`].
struct Ticket {
    meter: Meter,
    end: oneshot::Sender<io::Result<()>>,
}

impl Ticket {
    /// The serve never began, as the file did not open.
    fn fail(self, e: &io::Error) {
        let _ = self.end.send(Err(failure(e)));
    }

    fn count<S: ChunkSource>(self, source: S) -> Sent<S> {
        Sent {
            source,
            meter: self.meter,
            end: Some(self.end),
        }
    }
}

/// A served source counted into its paste's job.
struct Sent<S> {
    source: S,
    meter: Meter,
    end: Option<oneshot::Sender<io::Result<()>>>,
}

impl<S: ChunkSource> ChunkSource for Sent<S> {
    async fn next(&mut self) -> io::Result<Option<Bytes>> {
        let chunk = self.source.next().await;
        let end = match &chunk {
            Ok(Some(bytes)) => {
                self.meter.add(bytes.len() as u64);
                None
            }
            Ok(None) => Some(Ok(())),
            // The engine only logs the error, so the job gets its own copy.
            Err(e) => Some(Err(failure(e))),
        };
        if let Some(end) = end {
            if let Some(tx) = self.end.take() {
                let _ = tx.send(end);
            }
        }
        chunk
    }
}

/// A source's error as its paste's job gets it: never a broken pipe, which
/// would read as the Machine giving the paste up.
fn failure(e: &io::Error) -> io::Error {
    io::Error::other(e.to_string())
}

/// True once a serve sent everything. One cut off, by the Machine or by a new
/// copy here, gives the paste up; a failed read fails it.
async fn served(end: ServeEnd) -> Result<bool, TransferError> {
    match end.await {
        Ok(read) => Ok(read.map(|()| true)?),
        Err(_) => Err(io::Error::from(io::ErrorKind::BrokenPipe).into()),
    }
}

/// Copied files waiting for a paste, and the rest of their offer.
struct Held {
    text: bool,
    image: bool,
    html: bool,
    files: LocalFiles,
    seen_server: u32,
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
    /// Copied files, listed but not offered: the Machine starts fetching them
    /// as soon as anything there looks at its clipboard, paste or not, so
    /// they go out only on [`Bridge::release_files`].
    held: RefCell<Option<Held>>,
    /// Files the Machine has asked for, ever; tells a release that was used.
    file_requests: Cell<u32>,
    /// The serial of the file offer a Cancel took back: a request that was
    /// already on its way is answered as cancelled, not refused.
    withdrawn: Cell<Option<u32>>,
    /// Bumped by every revocation, so files still being listed for an offer
    /// are not offered once something newer has happened.
    generation: Cell<u64>,
    /// Kept across revocations so a new offer never repeats a serial the
    /// remote still holds.
    last_serial: Cell<u32>,
    /// The remote's current offer, if it has one.
    remote: RefCell<Option<RemoteOffer>>,
    /// The Machine is on screen. Only then is the local clipboard offered
    /// to it, and its copies put on the local one, as the Linux Viewer does.
    shown: Cell<bool>,
    sending: RefCell<FilePaste>,
    /// Pastes in progress, either way, reported to the Machine's tab.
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
            held: RefCell::default(),
            file_requests: Cell::new(0),
            withdrawn: Cell::new(None),
            generation: Cell::new(0),
            last_serial: Cell::new(0),
            remote: RefCell::new(None),
            shown: Cell::new(shown),
            sending: RefCell::default(),
            jobs: Jobs::new(report),
            running: Rc::default(),
        })
    }

    /// Stop every paste in progress: each fetch and serve is aborted, which
    /// tells the remote, and a file being read fails.
    pub fn cancel_pastes(&self) {
        // Refusing first, so a read the cancel fails sees it.
        if let Some(offer) = self.remote.borrow_mut().as_mut() {
            if offer.files_job.take().is_some() {
                offer.refusing.store(true, Ordering::SeqCst);
            }
        }
        let mut sending = self.sending.borrow_mut();
        let was_sending =
            matches!(&*sending, FilePaste::Job { job, .. } if self.running.borrow().contains(job));
        if was_sending {
            *sending = FilePaste::Stopped;
        }
        drop(sending);
        let ids: Vec<u32> = self.running.borrow_mut().drain().collect();
        for id in ids {
            self.jobs.cancel(id);
        }
        // After the jobs, so they end as cancelled by us. The Machine is told
        // it was a cancel, so it does not report the paste as failed.
        self.transfers.cancel_serving();
        if was_sending {
            self.withdraw_files();
        }
    }

    /// Take the copied files off the Machine, or its next look at its
    /// clipboard would start the paste again, and hold them for the next one.
    fn withdraw_files(&self) {
        let kinds = self.local_kinds.get();
        if !kinds.files {
            return;
        }
        let files = std::mem::take(&mut *self.local_files.borrow_mut());
        let seen_server = self.remote.borrow().as_ref().map_or(0, |o| o.serial);
        self.withdrawn.set(self.local_serial.get());
        self.revoke_local();
        self.publish(
            kinds.text,
            kinds.image,
            kinds.html,
            LocalFiles::default(),
            seen_server,
        );
        *self.held.borrow_mut() = Some(Held {
            text: kinds.text,
            image: kinds.image,
            html: kinds.html,
            files,
            seen_server,
        });
    }

    /// The user is about to paste (Ctrl+V): offer the copied files the
    /// Machine has not been told of. Returns whether it offered any, so the
    /// caller can give the Machine a moment to take them before the key
    /// reaches it. Unless the Machine then asks for a file, they are held
    /// again after [`RELEASE_IDLE`].
    pub fn release_files(self: &Rc<Self>) -> bool {
        let Some(held) = self.held.take() else {
            return false;
        };
        self.publish(
            held.text,
            held.image,
            held.html,
            held.files,
            held.seen_server,
        );
        let serial = self.local_serial.get();
        let requests = self.file_requests.get();
        let this = Rc::clone(self);
        tokio::task::spawn_local(async move {
            tokio::time::sleep(RELEASE_IDLE).await;
            if this.local_serial.get() == serial && this.file_requests.get() == requests {
                this.withdraw_files();
            }
        });
        true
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
            // Not a copy, so all that has arrived counts as seen.
            let seen = self.remote.borrow().as_ref().map_or(0, |o| o.serial);
            self.offer_local(false, false, false, Vec::new(), seen);
        }
    }

    /// Ask the clipboard thread to report what is on the clipboard now.
    pub fn resync(&self) {
        self.win.send(ToWin::Resync);
    }

    /// Nothing offered earlier stays readable: refuse new requests against
    /// it and stop what is being served.
    fn revoke_local(&self) {
        self.held.take();
        self.local_serial.set(None);
        self.generation.set(self.generation.get().wrapping_add(1));
        self.transfers.abort_serving();
        self.sending.take();
    }

    pub fn on_peer(&self, msg: ClipboardMsg, payload: Bytes) {
        match self.transfers.on_msg(msg, payload) {
            Some(Event::Offer {
                serial,
                mime_types,
                files,
                ..
            }) => {
                // The remote's selection now holds the clipboard, so ours is
                // no longer on offer.
                self.revoke_local();
                // Checked once here, as Windows is told the names at once.
                let files = match validate_files(&files) {
                    Ok(()) => files,
                    Err(e) => {
                        tracing::warn!(error = %e, "the remote's copied files are not offered");
                        Vec::new()
                    }
                };
                let kinds = Kinds {
                    text: mime_types.iter().any(|m| is_text_mime(m)),
                    image: mime_types.iter().any(|m| m == PNG_MIME),
                    html: mime_types.iter().any(|m| m == HTML_MIME),
                    files: !files.is_empty(),
                };
                let refusing = Arc::new(AtomicBool::new(false));
                self.remote.replace(Some(RemoteOffer {
                    serial,
                    kinds,
                    files: files.clone(),
                    picture: Rc::default(),
                    files_job: None,
                    refusing: refusing.clone(),
                }));
                // Only the shown Machine may take over the local clipboard,
                // as the Linux Viewer does.
                self.win.send(if self.shown.get() {
                    ToWin::Remote {
                        serial,
                        kinds,
                        files,
                        cancelled: refusing,
                    }
                } else {
                    ToWin::Seen { serial }
                });
            }
            Some(Event::Request { id, serial, item }) => self.on_request(id, serial, item),
            None => {}
        }
    }

    fn on_request(&self, id: u32, serial: u32, item: ClipboardItem) {
        let kinds = self.local_kinds.get();
        if self.local_serial.get() != Some(serial) {
            tracing::debug!(id, serial, "clipboard request refused");
            if self.withdrawn.get() == Some(serial) {
                self.transfers.refuse_cancelled(id);
            } else {
                self.transfers.refuse(id);
            }
            return;
        }
        if matches!(item, ClipboardItem::File(_)) {
            self.file_requests
                .set(self.file_requests.get().wrapping_add(1));
        }
        match &item {
            ClipboardItem::Mime(m) if kinds.text && is_text_mime(m) => {
                self.serve_read(id, serial, Kind::Text)
            }
            ClipboardItem::Mime(m) if kinds.image && m == PNG_MIME => {
                self.serve_read(id, serial, Kind::Image)
            }
            ClipboardItem::Mime(m) if kinds.html && m == HTML_MIME => {
                self.serve_read(id, serial, Kind::Html)
            }
            ClipboardItem::File(index) => {
                let Some(path) = self.local_files.borrow().path_for(&item).map(PathBuf::from)
                else {
                    self.transfers.refuse(id);
                    return;
                };
                let Some(ticket) = self.send_file(*index) else {
                    // The paste was cancelled: the Machine is told so.
                    self.transfers.refuse_cancelled(id);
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
                        Ok(src) => transfers.serve(id, ticket.count(src)),
                        Err(e) => {
                            tracing::warn!(id, path = %path.display(), error = %e, "clipboard file open failed");
                            transfers.refuse(id);
                            ticket.fail(&e);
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
    fn serve_read(&self, id: u32, serial: u32, kind: Kind) {
        let (reply, rx) = oneshot::channel();
        if !self.win.send(ToWin::Read { kind, reply }) {
            self.transfers.refuse(id);
            return;
        }
        let ticket = self.send_item(kind.mime());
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
                    transfers.serve(id, ticket.count(ReadSource(Cursor::new(b))));
                }
                _ => transfers.refuse(id),
            }
        });
    }

    /// The job of a paste on the Machine of one item that is not a file.
    fn send_item(&self, mime: &str) -> Ticket {
        let (end, ended) = oneshot::channel();
        let mut meter = Meter::default();
        self.run_job(describe_mime(mime), None, |m| {
            meter = m;
            async move { served(ended).await.map(drop) }
        });
        Ticket { meter, end }
    }

    /// Count file `index` into the job of the Machine's paste of our files,
    /// starting one with none running. None when that paste was cancelled.
    fn send_file(&self, index: u32) -> Option<Ticket> {
        let local = self.local_files.borrow();
        let first = local.entries.iter().position(|f| !f.dir);
        let mut sending = self.sending.borrow_mut();
        if matches!(*sending, FilePaste::Stopped) && first != Some(index as usize) {
            return None;
        }
        let (end, ended) = oneshot::channel();
        let mut file = (index, ended);
        if let FilePaste::Job { job, files, meter } = &*sending {
            if self.running.borrow().contains(job) {
                match files.send(file) {
                    Ok(()) => {
                        let meter = meter.clone();
                        return Some(Ticket { meter, end });
                    }
                    Err(mpsc::error::SendError(f)) => file = f,
                }
            }
        }
        let (files, rx) = mpsc::unbounded_channel();
        let _ = files.send(file);
        let (label, total) = describe_files(&local.entries);
        let wanted = local.entries.iter().filter(|f| !f.dir).count();
        let mut meter = Meter::default();
        let job = self.run_job(label, total, |m| {
            meter = m;
            files_paste(wanted, rx, |(index, ended)| (index, served(ended)))
        });
        *sending = FilePaste::Job {
            job,
            files,
            meter: meter.clone(),
        };
        Some(Ticket { meter, end })
    }

    /// Offer what the local clipboard holds, or withdraw the offer,
    /// replacing the last one. Copied files are listed off this thread
    /// first, as a big folder takes a while.
    fn offer_local(
        self: &Rc<Self>,
        text: bool,
        image: bool,
        html: bool,
        files: Vec<PathBuf>,
        seen_server: u32,
    ) {
        self.revoke_local();
        if files.is_empty() {
            self.publish(text, image, html, LocalFiles::default(), seen_server);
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
            if this.generation.get() != generation {
                return;
            }
            // The rest goes out now; the files wait for a paste.
            this.publish(text, image, html, LocalFiles::default(), seen_server);
            if !listed.entries.is_empty() {
                *this.held.borrow_mut() = Some(Held {
                    text,
                    image,
                    html,
                    files: listed,
                    seen_server,
                });
            }
        });
    }

    /// Send the offer; an empty one withdraws the previous one.
    fn publish(&self, text: bool, image: bool, html: bool, files: LocalFiles, seen_server: u32) {
        let serial = self.last_serial.get().wrapping_add(1);
        self.last_serial.set(serial);
        let kinds = Kinds {
            text,
            image,
            html,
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
        if html {
            mime_types.push(HTML_MIME.to_string());
        }
        let transfers = self.transfers.clone();
        tokio::task::spawn_local(async move {
            let _ = transfers
                .send(ClipboardMsg::Offer {
                    serial,
                    mime_types,
                    files: entries,
                    seen_server: Some(seen_server),
                })
                .await;
        });
    }

    pub fn on_win(self: &Rc<Self>, event: FromWin) {
        match event {
            FromWin::Local {
                text,
                image,
                html,
                files,
                seen_server,
            } if self.shown.get() => self.offer_local(text, image, html, files, seen_server),
            FromWin::Local { .. } | FromWin::Taken => self.revoke_local(),
            FromWin::Paste {
                serial,
                kind,
                reply,
            } => self.paste(serial, kind, reply),
            FromWin::Stream {
                serial,
                index,
                chunks,
            } => self.stream_file(serial, index, chunks),
            FromWin::Listed { serial } => {
                if let Some(offer) = self.remote.borrow_mut().as_mut() {
                    if offer.serial == serial {
                        offer.refusing.store(false, Ordering::SeqCst);
                    }
                }
            }
        }
    }

    /// An application reads one of the remote's files. All the files read
    /// for one paste share a job, so the tab shows one bar for them and
    /// Cancel stops them all; a read with no job running starts one.
    fn stream_file(&self, serial: u32, index: u32, chunks: mpsc::Sender<Option<Bytes>>) {
        let mut remote = self.remote.borrow_mut();
        // Dropping `chunks` fails the read.
        let Some(offer) = remote
            .as_mut()
            .filter(|o| o.serial == serial && o.kinds.files)
        else {
            return;
        };
        let Some(file) = offer.files.get(index as usize).filter(|f| !f.dir) else {
            return;
        };
        if offer.refusing.load(Ordering::SeqCst) {
            return;
        }
        let mut read = (index, file.size, chunks);
        if let Some((id, tx)) = &offer.files_job {
            if self.running.borrow().contains(id) {
                match tx.send(read) {
                    Ok(()) => return,
                    Err(mpsc::error::SendError(r)) => read = r,
                }
            }
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(read);
        let (label, total) = describe_files(&offer.files);
        let wanted = offer.files.iter().filter(|f| !f.dir).count();
        let transfers = self.transfers.clone();
        let id = self.run_job(label, total, |meter| {
            files_paste(wanted, rx, move |(index, size, chunks)| {
                let meter = meter.clone();
                let fetch = read_file(transfers.clone(), serial, index, size, chunks, meter);
                (index, fetch)
            })
        });
        offer.files_job = Some((id, tx));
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
            Kind::Html => {
                self.run_job(describe_mime(HTML_MIME), None, |meter| async move {
                    let (result, outcome) =
                        match fetch_bytes(&transfers, HTML_MIME, serial, &meter).await {
                            Ok(bytes) => (
                                String::from_utf8(bytes)
                                    .map(Pasted::Html)
                                    .map_err(|_| "the HTML is not UTF-8".to_string()),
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
        }
    }
}

/// The job of one paste of files, either way: `start` crosses each file as
/// it is opened, giving its index and whether all of it went. Done once every
/// file of the offer did, or when none is crossing and none is opened for a
/// while (Explorer may skip some, or stop). A failure fails the paste; a
/// reader that lets go (Explorer's own Cancel) does not.
async fn files_paste<R, F>(
    wanted: usize,
    mut reads: mpsc::UnboundedReceiver<R>,
    mut start: impl FnMut(R) -> (u32, F),
) -> Result<(), TransferError>
where
    F: Future<Output = Result<bool, TransferError>> + 'static,
{
    // Dropped with the job, which aborts every fetch still going.
    let mut reading = JoinSet::new();
    let mut done = HashSet::new();
    loop {
        let read = if reading.is_empty() && done.len() >= wanted {
            // A read already sent is taken, as at the end of the grace.
            match reads.try_recv() {
                Ok(read) => read,
                Err(_) => return Ok(()),
            }
        } else {
            tokio::select! {
            Some(read) = reads.recv() => read,
            Some(joined) = reading.join_next() => {
                match joined {
                    Ok((index, Ok(true))) => {
                        done.insert(index);
                    }
                    Ok((_, Ok(false))) => {}
                    Ok((_, Err(e))) => return Err(e),
                    Err(e) => return Err(io::Error::other(e).into()),
                }
                continue;
            }
            () = tokio::time::sleep(STREAM_GRACE), if reading.is_empty() => {
                // A read sent just as the wait ran out is still taken: once
                // this returns, the job is gone and a read starts a new one.
                match reads.try_recv() {
                    Ok(read) => read,
                    Err(_) => return Ok(()),
                }
            }
            }
        };
        let (index, crossing) = start(read);
        reading.spawn_local(async move { (index, crossing.await) });
    }
}

/// Fetch file `index` into its reader's stream and mark the end. True when
/// the whole file went in; false when the reader let go first.
async fn read_file(
    transfers: Transfers,
    serial: u32,
    index: u32,
    size: u64,
    chunks: mpsc::Sender<Option<Bytes>>,
    meter: Meter,
) -> Result<bool, TransferError> {
    let end = chunks.clone();
    let fetched = transfers
        .fetch(
            ClipboardItem::File(index),
            serial,
            meter.wrap(StreamSink(chunks)),
            Some(size),
        )
        .await;
    if end.is_closed() {
        return Ok(false);
    }
    let got = fetched?;
    if got != size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file {index}: got {got} of {size} bytes"),
        )
        .into());
    }
    // Only now, with every byte in, does the reader see the end.
    Ok(end.send(None).await.is_ok())
}

/// A reader's stream as a sink. The end is marked by [`read_file`] once the
/// size is checked, so a short file is never passed off as whole.
struct StreamSink(mpsc::Sender<Option<Bytes>>);

impl ChunkSink for StreamSink {
    async fn write(&mut self, chunk: Bytes) -> io::Result<()> {
        self.0
            .send(Some(chunk))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the reader let go"))
    }

    async fn finish(&mut self) -> io::Result<()> {
        Ok(())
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
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::mpsc::{Receiver, RecvTimeoutError};
    use std::sync::{Arc, Mutex, PoisonError};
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
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetMessageW, GetWindowThreadProcessId,
        PostMessageW, PostQuitMessage, RegisterClassW, HWND_MESSAGE, MSG, WM_APP,
        WM_CLIPBOARDUPDATE, WM_RENDERFORMAT, WNDCLASSW,
    };

    use super::formats::{
        cf_html_to_html, dib_to_png, html_to_cf_html, parse_dropfiles, png_to_dib,
    };
    use super::{from_windows_text, ole, to_windows_text, FromWin, Kind, Kinds, Pasted, ToWin};

    pub(super) const CF_DIB: u32 = 8;
    pub(super) const CF_UNICODETEXT: u32 = 13;
    const CF_HDROP: u32 = 15;
    /// How long a paste waits for the remote's text before it gives up.
    const PASTE_WAIT: Duration = Duration::from_secs(10);
    /// How long a paste waits for a picture. Windows gives up on a delayed
    /// render after 30 s; the fetch goes on after this, and the picture is
    /// there at once for the next paste.
    const LONG_PASTE_WAIT: Duration = Duration::from_secs(25);

    struct State {
        rx: Receiver<ToWin>,
        events: UnboundedSender<FromWin>,
        /// The serial of the remote offer now on the clipboard, and what of
        /// it is there.
        remote: Option<(u32, Kinds)>,
        /// The serial of the last remote offer heard of, even an empty one
        /// or one from while the tab was not shown.
        seen_server: u32,
        /// Password managers mark what they copy with this format.
        exclude: u32,
        /// The clipboard sequence number of the text or picture last
        /// offered, or 0 when what is on it is not on offer. A read of any
        /// other state is refused, so a copy made since (a password, say) is
        /// never served.
        offered_seq: u32,
        /// The thread joined OLE, so files can go on the clipboard.
        ole: bool,
    }

    /// The ids of every Session's clipboard thread: what one of them holds
    /// is a Machine's copy, not a local one.
    static THREADS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

    fn threads() -> std::sync::MutexGuard<'static, Vec<u32>> {
        THREADS.lock().unwrap_or_else(PoisonError::into_inner)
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
            Kind::Html => html_format(),
        }
    }

    /// The registered clipboard format `HTML Format`, registered once.
    pub(super) fn html_format() -> u32 {
        static FORMAT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        *FORMAT.get_or_init(|| {
            // SAFETY: the name is a NUL-terminated string.
            unsafe { RegisterClipboardFormatW(wide("HTML Format").as_ptr()) }
        })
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
        let ole = ole::init();
        if !ole {
            tracing::warn!("OLE is not available; the remote's files are not offered");
        }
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
                if ole {
                    ole::uninit();
                }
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
                    seen_server: 0,
                    exclude,
                    offered_seq: 0,
                    ole,
                });
            });
            threads().push(GetCurrentThreadId());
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
        // The clipboard was left clean on Quit, so nothing is rendered here.
        if ole {
            ole::uninit();
        }
        // Last, as OLE's window may hold the clipboard until just above.
        // SAFETY: takes no arguments.
        let this = unsafe { GetCurrentThreadId() };
        threads().retain(|&t| t != this);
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
                let kind = [Kind::Text, Kind::Image, Kind::Html]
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
                ToWin::Remote {
                    serial,
                    kinds,
                    files,
                    cancelled,
                } => {
                    let ole = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let s = s.as_mut()?;
                        s.remote = kinds.any().then_some((serial, kinds));
                        s.seen_server = serial;
                        s.ole.then(|| s.events.clone())
                    });
                    // Files make OLE the clipboard's owner, with the text
                    // and picture too; without them our window stays it.
                    let placed = match ole {
                        Some(events) if kinds.files => {
                            ole::offer(serial, kinds, files, events, cancelled)
                        }
                        _ => false,
                    };
                    let kinds = Kinds {
                        files: false,
                        ..kinds
                    };
                    if !placed {
                        if kinds.any() {
                            offer_delayed(hwnd, kinds);
                        } else {
                            clear_if_ours(hwnd);
                        }
                    }
                }
                ToWin::Seen { serial } => STATE.with(|s| {
                    if let Some(s) = s.borrow_mut().as_mut() {
                        s.seen_server = serial;
                    }
                }),
                ToWin::Read { kind, reply } => {
                    let read = match kind {
                        Kind::Image => read_offered(hwnd, CF_DIB).and_then(|dib| dib_to_png(&dib)),
                        Kind::Html => read_offered(hwnd, html_format())
                            .and_then(|data| cf_html_to_html(&data))
                            .map(String::into_bytes),
                        Kind::Text => read_offered(hwnd, CF_UNICODETEXT).map(|bytes| {
                            let units: Vec<u16> = bytes
                                .chunks_exact(2)
                                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                                .collect();
                            from_windows_text(&units).into_bytes()
                        }),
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

    /// Whether the clipboard holds our offer: our window's, or the OLE
    /// window's on this thread that holds the remote's files.
    fn owner_is_us(hwnd: HWND) -> bool {
        // SAFETY: neither call takes arguments.
        unsafe { GetClipboardOwner() == hwnd || owner_thread() == GetCurrentThreadId() }
    }

    /// The thread of the window that owns the clipboard, or 0 with no owner.
    fn owner_thread() -> u32 {
        // SAFETY: no pointers but the owner handle, which may be null or
        // gone; the call then gives 0.
        unsafe { GetWindowThreadProcessId(GetClipboardOwner(), std::ptr::null_mut()) }
    }

    /// Whether the clipboard holds any Session's offer, ours or another's.
    fn owner_is_a_session() -> bool {
        threads().contains(&owner_thread())
    }

    fn available(format: u32) -> bool {
        // SAFETY: format queries take no pointers.
        unsafe { IsClipboardFormatAvailable(format) != 0 }
    }

    /// Tell the session what the clipboard holds, unless it is ours. Another
    /// Session's offer is only reported as having taken the clipboard.
    fn report_local(hwnd: HWND) {
        if owner_is_us(hwnd) {
            return;
        }
        let (exclude, seen_server) = STATE.with(|s| {
            s.borrow()
                .as_ref()
                .map_or((0, 0), |s| (s.exclude, s.seen_server))
        });
        // The sequence number comes first: a copy made after it changes the
        // number, so the formats checked next can never be those of newer
        // content that this number would then vouch for.
        // SAFETY: takes no arguments.
        let seq = unsafe { GetClipboardSequenceNumber() };
        let excluded = exclude != 0 && available(exclude);
        let text = !excluded && available(CF_UNICODETEXT);
        let image = !excluded && available(CF_DIB);
        let html = !excluded && available(html_format());
        let files = if !excluded && available(CF_HDROP) {
            read_files(hwnd, seq, exclude)
        } else {
            Vec::new()
        };
        // Looked at last: a Session taking the clipboard after this cannot
        // have put its formats among those read above.
        let taken = owner_is_a_session();
        STATE.with(|s| {
            if let Some(s) = s.borrow_mut().as_mut() {
                if taken {
                    s.offered_seq = 0;
                    let _ = s.events.send(FromWin::Taken);
                    return;
                }
                s.offered_seq = if text || image || html { seq } else { 0 };
                let _ = s.events.send(FromWin::Local {
                    text,
                    image,
                    html,
                    files,
                    seen_server,
                });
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
            for kind in [Kind::Text, Kind::Image, Kind::Html] {
                if kinds.has(kind) {
                    SetClipboardData(format(kind), std::ptr::null_mut());
                }
            }
            CloseClipboard();
        }
    }

    /// Empty the clipboard if what is on it is only our promise. An OLE
    /// offer goes too: emptying makes OLE let go of its data object.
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

    /// The bytes of `format`, or None if a Session holds the clipboard or it
    /// is no longer the content that was offered.
    fn read_offered(hwnd: HWND, format: u32) -> Option<Vec<u8>> {
        if owner_is_a_session() || !open(hwnd) {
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
        if let Some(bytes) = fetch_paste(&events, serial, kind) {
            set_data(format(kind), &bytes);
        }
    }

    /// Fetch the remote's text or picture of offer `serial` for a paste,
    /// as the bytes of its Windows format.
    pub(super) fn fetch_paste(
        events: &UnboundedSender<FromWin>,
        serial: u32,
        kind: Kind,
    ) -> Option<Vec<u8>> {
        let (reply, answer) = std::sync::mpsc::channel();
        events
            .send(FromWin::Paste {
                serial,
                kind,
                reply,
            })
            .ok()?;
        let pasted = match kind {
            Kind::Text | Kind::Html => answer.recv_timeout(PASTE_WAIT).ok(),
            Kind::Image => match answer.recv_timeout(LONG_PASTE_WAIT) {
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
        match pasted? {
            Ok(Pasted::Text(text)) => Some(
                to_windows_text(&text)
                    .iter()
                    .flat_map(|u| u.to_le_bytes())
                    .collect(),
            ),
            Ok(Pasted::Html(html)) => Some(html_to_cf_html(&html)),
            Ok(Pasted::Image(png)) => {
                let dib = png_to_dib(&png);
                if dib.is_none() {
                    tracing::warn!("the remote's picture does not decode");
                }
                dib
            }
            Err(e) => {
                tracing::warn!(error = %e, "paste from the remote failed");
                None
            }
        }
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
    use gliff_transport::clipboard::progress::State;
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
            html: false,
            files: vec![],
            seen_server: 0,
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

    /// A Windows copy of two big files, offered, with what the bridge sends
    /// the Machine and what it reports.
    async fn copied_files(
        dir: &std::path::Path,
    ) -> (
        Rc<Bridge>,
        mpsc::Receiver<(ClipboardMsg, Bytes)>,
        mpsc::UnboundedReceiver<(u32, Progress)>,
        u32,
    ) {
        std::fs::create_dir_all(dir).unwrap();
        let files: Vec<PathBuf> = ["a.bin", "b.bin"].map(|n| dir.join(n)).into();
        for f in &files {
            std::fs::write(f, vec![7u8; BIG]).unwrap();
        }
        let (out, mut out_rx) = outbound_channel();
        let (win, _) = WinTx::detached();
        let (tx, reports) = mpsc::unbounded_channel();
        let bridge = Bridge::new(
            Transfers::new(out, Side::Client),
            win,
            true,
            move |id, p| {
                let _ = tx.send((id, p));
            },
        );
        bridge.on_win(FromWin::Local {
            text: false,
            image: false,
            html: false,
            files,
            seen_server: 0,
        });
        // The files wait for a paste, and the offer without them comes first.
        let Some((ClipboardMsg::Offer { files: none, .. }, _)) = out_rx.recv().await else {
            panic!("the copy is not offered");
        };
        assert!(none.is_empty(), "files go out before any paste");
        assert!(bridge.release_files());
        let Some((ClipboardMsg::Offer { serial, files, .. }, _)) = out_rx.recv().await else {
            panic!("the files are not offered");
        };
        assert_eq!(files.len(), 2);
        (bridge, out_rx, reports, serial)
    }

    /// More than the window of chunks, so a serve waits for acks.
    const BIG: usize = 4 << 20;

    async fn report(reports: &mut mpsc::UnboundedReceiver<(u32, Progress)>) -> (u32, Progress) {
        tokio::time::timeout(READ_WAIT, reports.recv())
            .await
            .expect("no paste is reported")
            .expect("the bridge is gone")
    }

    fn request(bridge: &Bridge, id: u32, serial: u32, index: u32) {
        bridge.on_peer(
            ClipboardMsg::Request {
                id,
                serial,
                item: ClipboardItem::File(index),
            },
            Bytes::new(),
        );
    }

    /// Take file `id` as the Machine does, acking each chunk.
    async fn receive(bridge: &Bridge, out: &mut mpsc::Receiver<(ClipboardMsg, Bytes)>, id: u32) {
        let mut received = 0;
        loop {
            match out.recv().await {
                Some((ClipboardMsg::Data { done: true, .. }, _)) => return,
                Some((ClipboardMsg::Data { .. }, bytes)) => {
                    received += bytes.len() as u64;
                    bridge.on_peer(ClipboardMsg::Ack { id, received }, Bytes::new());
                }
                other => panic!("no data for the Machine: {other:?}"),
            }
        }
    }

    fn test_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("vexdesk-{name}-{}", std::process::id()))
    }

    #[test]
    fn a_long_paste_to_the_machine_shows_one_bar_until_every_file_is_sent() {
        let rt = rt();
        let dir = test_dir("outgoing");
        LocalSet::new().block_on(&rt, async {
            let (bridge, mut out, mut reports, serial) = copied_files(&dir).await;
            request(&bridge, 2, serial, 0);
            // Left unacked, the paste lasts long enough to show.
            let (job, first) = report(&mut reports).await;
            assert_eq!(first.state, State::Running);
            assert_eq!(first.label, "2 items");
            assert_eq!(first.total, Some(2 * BIG as u64));
            assert!(first.done > 0 && first.done < BIG as u64, "{}", first.done);
            receive(&bridge, &mut out, 2).await;
            request(&bridge, 4, serial, 1);
            receive(&bridge, &mut out, 4).await;
            let last = loop {
                let (id, p) = report(&mut reports).await;
                assert_eq!(id, job);
                if p.is_final() {
                    break p;
                }
            };
            assert_eq!(last.state, State::Done);
            assert_eq!(last.done, 2 * BIG as u64);
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn released_files_are_held_again_when_nothing_asks_for_them() {
        let rt = rt();
        let dir = test_dir("release-idle");
        LocalSet::new().block_on(&rt, async {
            let (bridge, mut out, _reports, _) = copied_files(&dir).await;
            tokio::time::sleep(RELEASE_IDLE * 3).await;
            let Some((
                ClipboardMsg::Offer {
                    files, mime_types, ..
                },
                _,
            )) = out.recv().await
            else {
                panic!("the files were not taken back");
            };
            assert!(files.is_empty() && mime_types.is_empty());
            // And a later paste offers them again.
            assert!(bridge.release_files());
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn released_files_that_are_asked_for_stay_on_offer() {
        let rt = rt();
        let dir = test_dir("release-used");
        LocalSet::new().block_on(&rt, async {
            let (bridge, mut out, _reports, serial) = copied_files(&dir).await;
            request(&bridge, 2, serial, 0);
            tokio::time::sleep(RELEASE_IDLE * 3).await;
            while let Ok((m, _)) = out.try_recv() {
                assert!(
                    !matches!(m, ClipboardMsg::Offer { .. }),
                    "withdrawn mid-paste"
                );
            }
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn files_are_released_once_per_copy() {
        let rt = rt();
        let dir = test_dir("released-once");
        LocalSet::new().block_on(&rt, async {
            let (bridge, mut out, _reports, _) = copied_files(&dir).await;
            assert!(!bridge.release_files());
            assert!(out.try_recv().is_err());
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancel_takes_the_files_off_the_machine_until_the_next_paste() {
        let rt = rt();
        let dir = test_dir("cancel-withdraws");
        LocalSet::new().block_on(&rt, async {
            let (bridge, mut out, mut reports, serial) = copied_files(&dir).await;
            request(&bridge, 2, serial, 0);
            let _ = report(&mut reports).await;
            bridge.cancel_pastes();
            // A withdrawing offer follows the abort of the file being sent.
            let withdrawn = loop {
                if let Some((
                    ClipboardMsg::Offer {
                        files, mime_types, ..
                    },
                    _,
                )) = out.recv().await
                {
                    break (files, mime_types);
                }
            };
            assert!(withdrawn.0.is_empty() && withdrawn.1.is_empty());
            // The next paste offers them again, under a new serial.
            assert!(bridge.release_files());
            let Some((
                ClipboardMsg::Offer {
                    serial: again,
                    files,
                    ..
                },
                _,
            )) = out.recv().await
            else {
                panic!("no new offer");
            };
            assert_ne!(again, serial);
            assert_eq!(files.len(), 2);
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancel_stops_a_paste_to_the_machine() {
        let rt = rt();
        let dir = test_dir("outgoing-cancel");
        LocalSet::new().block_on(&rt, async {
            let (bridge, mut out, mut reports, serial) = copied_files(&dir).await;
            request(&bridge, 2, serial, 0);
            let (job, _) = report(&mut reports).await;
            bridge.cancel_pastes();
            let (id, last) = loop {
                let (id, p) = report(&mut reports).await;
                if p.is_final() {
                    break (id, p);
                }
            };
            assert_eq!((id, last.state), (job, State::Cancelled));
            // The file being sent is aborted, and the files are taken off the
            // Machine, so it cannot ask for the next one.
            let aborted = |msg| matches!(msg, Some((ClipboardMsg::Cancel { .. }, _)));
            loop {
                if aborted(out.recv().await) {
                    break;
                }
            }
            request(&bridge, 4, serial, 1);
            loop {
                if matches!(out.recv().await, Some((ClipboardMsg::Cancel { id: 4 }, _))) {
                    break;
                }
            }
            // A new paste offers them again, and starts at the first file.
            while out.try_recv().is_ok() {}
            assert!(bridge.release_files());
            let serial = loop {
                if let Some((ClipboardMsg::Offer { serial, files, .. }, _)) = out.recv().await {
                    if !files.is_empty() {
                        break serial;
                    }
                }
            };
            request(&bridge, 6, serial, 0);
            assert!(matches!(
                out.recv().await,
                Some((ClipboardMsg::Data { id: 6, .. }, _))
            ));
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The Machine asks for `a.bin` after `spoil` got at it: the paste fails.
    fn spoiled_file_fails_the_paste(name: &str, spoil: fn(&std::path::Path)) {
        let rt = rt();
        let dir = test_dir(name);
        LocalSet::new().block_on(&rt, async {
            let (bridge, mut out, mut reports, serial) = copied_files(&dir).await;
            spoil(&dir.join("a.bin"));
            request(&bridge, 2, serial, 0);
            assert!(matches!(
                out.recv().await,
                Some((ClipboardMsg::Abort { id: 2 }, _))
            ));
            let (_, p) = report(&mut reports).await;
            assert!(matches!(p.state, State::Failed(_)), "{p:?}");
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_gone_since_the_copy_fails_the_paste_to_the_machine() {
        spoiled_file_fails_the_paste("outgoing-gone", |f| std::fs::remove_file(f).unwrap());
    }

    #[test]
    fn a_file_that_cannot_be_read_fails_the_paste_to_the_machine() {
        // A folder in its place: Windows refuses to open it, Linux to read it.
        spoiled_file_fails_the_paste("outgoing-unreadable", |f| {
            std::fs::remove_file(f).unwrap();
            std::fs::create_dir(f).unwrap();
        });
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
                    seen_server: None,
                },
                Bytes::new(),
            );
            assert_eq!(bridge.local_serial.get(), None);
            assert_eq!(remote_serial(&bridge, Kind::Text), Some(9));
            assert!(matches!(
                from_bridge.try_recv(),
                Ok(ToWin::Remote {
                    serial: 9,
                    kinds: Kinds { text: true, .. },
                    ..
                })
            ));
        });
    }

    #[test]
    fn a_cancel_marks_the_offers_reads_cancelled_until_the_next_paste() {
        let rt = rt();
        LocalSet::new().block_on(&rt, async {
            let (out, _out_rx) = outbound_channel();
            let (win, from_bridge) = WinTx::detached();
            let bridge = Bridge::new(Transfers::new(out, Side::Client), win, true, |_, _| {});
            let file = ClipboardFile {
                path: "a.txt".into(),
                size: 3,
                dir: false,
            };
            bridge.on_peer(
                ClipboardMsg::Offer {
                    serial: 4,
                    mime_types: vec![],
                    files: vec![file],
                    seen_server: None,
                },
                Bytes::new(),
            );
            let Ok(ToWin::Remote { cancelled, .. }) = from_bridge.try_recv() else {
                panic!("no offer for the clipboard thread");
            };
            let (chunks, _rx) = mpsc::channel(4);
            bridge.on_win(FromWin::Stream {
                serial: 4,
                index: 0,
                chunks,
            });
            assert!(!cancelled.load(Ordering::SeqCst));
            bridge.cancel_pastes();
            assert!(cancelled.load(Ordering::SeqCst));
            // A new paste reads the names again: its reads go on.
            bridge.on_win(FromWin::Listed { serial: 4 });
            assert!(!cancelled.load(Ordering::SeqCst));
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
                    seen_server: None,
                },
                Bytes::new(),
            );
            assert_eq!(remote_serial(&bridge, Kind::Text), None);
            assert!(matches!(
                from_bridge.try_recv(),
                Ok(ToWin::Remote {
                    serial: 3,
                    kinds: Kinds { text: false, .. },
                    ..
                })
            ));
        });
    }

    /// The Machine drops an offer made before its own latest reached us, so
    /// it is told what each copy was made after, not what has arrived since.
    #[test]
    fn a_copy_is_offered_with_the_remote_serial_it_was_made_after() {
        let rt = rt();
        LocalSet::new().block_on(&rt, async {
            let (out, mut out_rx) = outbound_channel();
            let (win, _from_bridge) = WinTx::detached();
            let bridge = Bridge::new(Transfers::new(out, Side::Client), win, true, |_, _| {});
            bridge.on_peer(
                ClipboardMsg::Offer {
                    serial: 9,
                    mime_types: vec!["text/plain".into()],
                    files: vec![],
                    seen_server: None,
                },
                Bytes::new(),
            );
            // The first copy crossed the remote's offer, the second did not.
            for seen in [0, 9] {
                bridge.on_win(FromWin::Local {
                    text: true,
                    image: false,
                    html: false,
                    files: vec![],
                    seen_server: seen,
                });
                let (m, _) = out_rx.recv().await.unwrap();
                assert!(
                    matches!(m, ClipboardMsg::Offer { seen_server: Some(s), .. } if s == seen),
                    "{m:?}"
                );
            }
            // Leaving the tab withdraws with all that has arrived.
            bridge.set_shown(false);
            let (m, _) = out_rx.recv().await.unwrap();
            assert!(
                matches!(m, ClipboardMsg::Offer { seen_server: Some(9), ref mime_types, .. } if mime_types.is_empty()),
                "{m:?}"
            );
        });
    }

    #[test]
    fn another_sessions_offer_withdraws_ours_without_a_new_one() {
        let rt = rt();
        LocalSet::new().block_on(&rt, async {
            let (out, mut out_rx) = outbound_channel();
            let (win, _from_bridge) = WinTx::detached();
            let bridge = Bridge::new(Transfers::new(out, Side::Client), win, true, |_, _| {});
            bridge.on_win(copied(true));
            let _offer = out_rx.recv().await.unwrap();
            bridge.on_win(FromWin::Taken);
            assert_eq!(bridge.local_serial.get(), None);
            tokio::task::yield_now().await;
            assert!(out_rx.try_recv().is_err());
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
                    ..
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
                    files: vec![],
                    seen_server: Some(0),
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
                kind: Kind::Text,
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
    fn formatted_text_is_offered_beside_plain_text_and_read_on_request() {
        let rt = rt();
        LocalSet::new().block_on(&rt, async {
            let (out, mut out_rx) = outbound_channel();
            let (win, from_bridge) = WinTx::detached();
            let bridge = Bridge::new(Transfers::new(out, Side::Client), win, true, |_, _| {});
            bridge.on_win(FromWin::Local {
                text: true,
                image: false,
                html: true,
                files: vec![],
                seen_server: 0,
            });
            let (m, _) = out_rx.recv().await.unwrap();
            let ClipboardMsg::Offer { mime_types, .. } = m else {
                panic!("no offer");
            };
            assert!(mime_types.iter().any(|m| m == TEXT_MIME));
            assert_eq!(mime_types.last().map(String::as_str), Some(HTML_MIME));
            bridge.on_peer(
                ClipboardMsg::Request {
                    id: 2,
                    serial: 1,
                    item: ClipboardItem::Mime(HTML_MIME.into()),
                },
                Bytes::new(),
            );
            let Ok(ToWin::Read {
                kind: Kind::Html,
                reply,
            }) = from_bridge.try_recv()
            else {
                panic!("no read request");
            };
            reply.send(Some(b"<b>x</b>".to_vec())).unwrap();
            let (_, payload) = out_rx.recv().await.unwrap();
            assert_eq!(&payload[..], b"<b>x</b>");
            // Not offered, not served.
            bridge.on_win(copied(true));
            loop {
                let (m, _) = out_rx.recv().await.unwrap();
                if matches!(m, ClipboardMsg::Offer { serial: 2, .. }) {
                    break;
                }
            }
            bridge.on_peer(
                ClipboardMsg::Request {
                    id: 4,
                    serial: 2,
                    item: ClipboardItem::Mime(HTML_MIME.into()),
                },
                Bytes::new(),
            );
            let (m, _) = out_rx.recv().await.unwrap();
            assert_eq!(m, ClipboardMsg::Abort { id: 4 });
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
                    seen_server: None,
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

    /// The next report of a clipboard thread, if one comes.
    #[cfg(windows)]
    fn next_report(events: &mut mpsc::UnboundedReceiver<FromWin>) -> Option<FromWin> {
        for _ in 0..200 {
            if let Ok(event) = events.try_recv() {
                return Some(event);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    /// Each Session has its own clipboard thread. What one of them holds is
    /// a Machine's copy, so no other may offer or read it, as in the Linux
    /// Viewer. Uses the real Windows clipboard.
    #[cfg(windows)]
    #[test]
    fn another_sessions_offer_is_not_a_local_copy() {
        let (a_tx, mut a_events) = mpsc::unbounded_channel();
        let (b_tx, mut b_events) = mpsc::unbounded_channel();
        let (a, b) = (start(a_tx), start(b_tx));
        // Both threads are listening once each has answered.
        for (clip, events) in [(&a, &mut a_events), (&b, &mut b_events)] {
            clip.win.send(ToWin::Resync);
            assert!(next_report(events).is_some());
        }
        let file = ClipboardFile {
            path: "a.txt".into(),
            size: 3,
            dir: false,
        };
        // Text alone is held by A's window, files by its OLE window.
        for (serial, files) in [(1, vec![]), (2, vec![file])] {
            while b_events.try_recv().is_ok() {}
            a.win.send(ToWin::Remote {
                serial,
                kinds: Kinds {
                    text: true,
                    image: false,
                    html: false,
                    files: !files.is_empty(),
                },
                files,
                cancelled: Arc::default(),
            });
            // On the change, and again when B's tab is shown.
            for resync in [false, true] {
                if resync {
                    std::thread::sleep(Duration::from_millis(200));
                    while b_events.try_recv().is_ok() {}
                    b.win.send(ToWin::Resync);
                }
                let report = next_report(&mut b_events).expect("no report");
                assert!(
                    matches!(report, FromWin::Taken),
                    "offer {serial} taken for a local copy (resync: {resync})"
                );
            }
            // A request of B's Machine gets nothing, and A fetches nothing.
            while a_events.try_recv().is_ok() {}
            let (reply, answer) = oneshot::channel();
            b.win.send(ToWin::Read {
                kind: Kind::Text,
                reply,
            });
            assert_eq!(answer.blocking_recv(), Ok(None));
            assert!(a_events.try_recv().is_err());
        }
        a.shutdown();
        b.shutdown();
    }
}
