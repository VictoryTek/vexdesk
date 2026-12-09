//! The remote's files on the Windows clipboard as virtual files: an OLE data
//! object that names them (`CFSTR_FILEDESCRIPTORW`) and hands out a stream
//! per file (`CFSTR_FILECONTENTS`), as Remote Desktop does. Explorer asks
//! for the names as soon as the clipboard changes; a file is fetched only
//! when its stream is read, which is a paste. The object also renders the
//! offer's text and picture, since OLE then owns the whole clipboard.
//!
//! Everything here runs on the clipboard thread, an OLE apartment: COM
//! hands it Explorer's calls through its message loop, one at a time.

use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::{Buf, Bytes};
use gliff_proto::clipboard::WINDOW;
use gliff_proto::ClipboardFile;
use tokio::sync::mpsc::{self, UnboundedSender};
use windows::core::{Ref, BOOL, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    GlobalFree, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED, ERROR_CANCELLED, E_FAIL, E_NOTIMPL,
    E_OUTOFMEMORY, OLE_E_ADVISENOTSUPPORTED, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION,
    STG_E_READFAULT,
};
use windows::Win32::System::Com::{
    IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA,
    ISequentialStream_Impl, IStream, IStream_Impl, DATADIR_GET, DVASPECT_CONTENT, FORMATETC,
    LOCKTYPE, STATFLAG, STATSTG, STGC, STGMEDIUM, STGMEDIUM_0, STGM_READ, STGTY_STREAM,
    STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{
    OleInitialize, OleSetClipboard, OleUninitialize, DROPEFFECT_COPY,
};
use windows::Win32::UI::Shell::{
    SHCreateStdEnumFmtEtc, CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_PREFERREDDROPEFFECT,
};
use windows_core::implement;

use super::formats::file_descriptors;
use super::win::{fetch_paste, html_format, CF_DIB, CF_UNICODETEXT};
use super::{FromWin, Kind, Kinds};

/// Join the thread to OLE; false if it cannot, and then no files are put
/// on the clipboard.
pub fn init() -> bool {
    // SAFETY: called once on the clipboard thread before any other OLE call.
    unsafe { OleInitialize(None) }.is_ok()
}

/// Leave OLE, at the end of the clipboard thread.
pub fn uninit() {
    // SAFETY: pairs the thread's successful `init`.
    unsafe { OleUninitialize() };
}

/// Put the remote's offer on the clipboard as a data object, which OLE
/// holds until the clipboard is emptied. False if a file name does not fit
/// or the clipboard stays busy.
pub fn offer(
    serial: u32,
    kinds: Kinds,
    files: Vec<ClipboardFile>,
    events: UnboundedSender<FromWin>,
    cancelled: Arc<AtomicBool>,
) -> bool {
    let Some(descriptors) = file_descriptors(&files) else {
        tracing::warn!("a remote file name is too long for Windows; the files are not offered");
        return false;
    };
    let object: IDataObject = DataObject {
        serial,
        kinds,
        files,
        descriptors,
        formats: Formats::register(),
        events,
        cancelled,
    }
    .into();
    // Another program may hold the clipboard briefly.
    for _ in 0..10 {
        // SAFETY: `object` is a live data object; OLE keeps a reference.
        if unsafe { OleSetClipboard(&object) }.is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    tracing::warn!("clipboard busy; the remote's files were not offered");
    false
}

/// The registered shell formats the object offers.
#[derive(Clone, Copy)]
struct Formats {
    descriptors: u16,
    contents: u16,
    effect: u16,
}

impl Formats {
    fn register() -> Self {
        // SAFETY: the names are static NUL-terminated strings.
        let reg = |name: PCWSTR| unsafe { RegisterClipboardFormatW(name) } as u16;
        Self {
            descriptors: reg(CFSTR_FILEDESCRIPTORW),
            contents: reg(CFSTR_FILECONTENTS),
            effect: reg(CFSTR_PREFERREDDROPEFFECT),
        }
    }
}

#[implement(IDataObject)]
struct DataObject {
    serial: u32,
    kinds: Kinds,
    files: Vec<ClipboardFile>,
    descriptors: Vec<u8>,
    formats: Formats,
    events: UnboundedSender<FromWin>,
    cancelled: Arc<AtomicBool>,
}

fn format(cf: u16, tymed: i32, lindex: i32) -> FORMATETC {
    FORMATETC {
        cfFormat: cf,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex,
        tymed: tymed as u32,
    }
}

impl DataObject {
    /// What may be asked for, in order of preference.
    fn offered(&self) -> Vec<FORMATETC> {
        let mut out = vec![
            format(self.formats.descriptors, TYMED_HGLOBAL.0, -1),
            format(self.formats.contents, TYMED_ISTREAM.0, -1),
            format(self.formats.effect, TYMED_HGLOBAL.0, -1),
        ];
        if self.kinds.text {
            out.push(format(CF_UNICODETEXT as u16, TYMED_HGLOBAL.0, -1));
        }
        if self.kinds.image {
            out.push(format(CF_DIB as u16, TYMED_HGLOBAL.0, -1));
        }
        if self.kinds.html {
            out.push(format(html_format() as u16, TYMED_HGLOBAL.0, -1));
        }
        out
    }

    /// The text or picture kind a format is, if it is one offered.
    fn kind_of(&self, cf: u16) -> Option<Kind> {
        match u32::from(cf) {
            CF_UNICODETEXT if self.kinds.text => Some(Kind::Text),
            CF_DIB if self.kinds.image => Some(Kind::Image),
            f if self.kinds.html && f == html_format() => Some(Kind::Html),
            _ => None,
        }
    }

    /// Whether `f` names something offered, in a medium it is given in.
    fn check(&self, f: &FORMATETC) -> HRESULT {
        if f.dwAspect != DVASPECT_CONTENT.0 {
            return DV_E_FORMATETC;
        }
        let tymed = if f.cfFormat == self.formats.contents {
            TYMED_ISTREAM.0
        } else if f.cfFormat == self.formats.descriptors
            || f.cfFormat == self.formats.effect
            || self.kind_of(f.cfFormat).is_some()
        {
            TYMED_HGLOBAL.0
        } else {
            return DV_E_FORMATETC;
        };
        if f.tymed & tymed as u32 == 0 {
            return DV_E_TYMED;
        }
        HRESULT(0)
    }
}

impl IDataObject_Impl for DataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        // SAFETY: COM passes a valid FORMATETC.
        let f = unsafe { pformatetcin.as_ref() }.ok_or(DV_E_FORMATETC)?;
        self.check(f).ok()?;
        if f.cfFormat == self.formats.descriptors {
            // A new paste: one stopped by Cancel may now be tried again.
            let _ = self.events.send(FromWin::Listed {
                serial: self.serial,
            });
            return hglobal(&self.descriptors);
        }
        if f.cfFormat == self.formats.effect {
            return hglobal(&DROPEFFECT_COPY.0.to_le_bytes());
        }
        if f.cfFormat == self.formats.contents {
            let file = usize::try_from(f.lindex)
                .ok()
                .and_then(|i| self.files.get(i))
                .filter(|file| !file.dir)
                .ok_or(DV_E_LINDEX)?;
            let stream: IStream = FileStream {
                serial: self.serial,
                index: f.lindex as u32,
                size: file.size,
                events: self.events.clone(),
                cancelled: self.cancelled.clone(),
                reading: RefCell::default(),
            }
            .into();
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        let kind = self.kind_of(f.cfFormat).ok_or(DV_E_FORMATETC)?;
        let bytes = fetch_paste(&self.events, self.serial, kind).ok_or(E_FAIL)?;
        hglobal(&bytes)
    }

    fn GetDataHere(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *mut STGMEDIUM,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        // SAFETY: COM passes a valid FORMATETC.
        match unsafe { pformatetc.as_ref() } {
            Some(f) => self.check(f),
            None => DV_E_FORMATETC,
        }
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        // SAFETY: COM passes a FORMATETC to fill; a null target is left be.
        if let Some(out) = unsafe { pformatetcout.as_mut() } {
            out.ptd = std::ptr::null_mut();
        }
        E_NOTIMPL
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> windows::core::Result<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        // SAFETY: the slice is copied by the call.
        unsafe { SHCreateStdEnumFmtEtc(&self.offered()) }
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Ref<IAdviseSink>,
    ) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _dwconnection: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// `bytes` in a moveable global block, as the medium of an answer.
fn hglobal(bytes: &[u8]) -> windows::core::Result<STGMEDIUM> {
    // SAFETY: a block of at least `bytes.len()` bytes is filled under its
    // lock; the medium returned owns it, and it is freed on failure.
    unsafe {
        let block = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let ptr = GlobalLock(block);
        if ptr.is_null() {
            let _ = GlobalFree(Some(block));
            return Err(E_OUTOFMEMORY.into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        let _ = GlobalUnlock(block);
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: block },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }
}

/// One remote file as Explorer reads it. The fetch starts on the first
/// read, so a stream handed out and never read costs nothing.
#[implement(IStream)]
struct FileStream {
    serial: u32,
    index: u32,
    size: u64,
    events: UnboundedSender<FromWin>,
    cancelled: Arc<AtomicBool>,
    reading: RefCell<Reading>,
}

#[derive(Default)]
struct Reading {
    /// The fetch's chunks, from the first read to the end.
    chunks: Option<mpsc::Receiver<Option<Bytes>>>,
    /// What is left of the last chunk.
    buf: Bytes,
    /// Bytes read so far.
    pos: u64,
    ended: bool,
    failed: bool,
}

impl FileStream {
    /// Fill `out` from the fetch, waiting for its chunks; short only at the
    /// end of the file.
    fn read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        let mut r = self.reading.borrow_mut();
        if r.failed {
            return Err(read_error(self.cancelled.load(Ordering::SeqCst)));
        }
        if r.chunks.is_none() && !r.ended {
            let (chunks, rx) = mpsc::channel(WINDOW as usize + 2);
            let asked = self.events.send(FromWin::Stream {
                serial: self.serial,
                index: self.index,
                chunks,
            });
            if asked.is_err() {
                r.failed = true;
                return Err(STG_E_READFAULT);
            }
            r.chunks = Some(rx);
        }
        let mut n = 0;
        // At the advertised size, wait for the end too: a reader that stops
        // there must still learn of a failed or overlong fetch.
        while n < out.len() || (!r.ended && r.buf.is_empty() && r.pos + n as u64 >= self.size) {
            if !r.buf.is_empty() {
                let k = r.buf.len().min(out.len() - n);
                out[n..n + k].copy_from_slice(&r.buf[..k]);
                r.buf.advance(k);
                n += k;
                continue;
            }
            if r.ended {
                break;
            }
            let next = r.chunks.as_mut().and_then(|c| c.blocking_recv());
            match next {
                Some(Some(chunk)) => r.buf = chunk,
                Some(None) => {
                    r.ended = true;
                    r.chunks = None;
                }
                // Cancelled, failed, or the offer was replaced.
                None => {
                    r.failed = true;
                    r.chunks = None;
                    return Err(read_error(self.cancelled.load(Ordering::SeqCst)));
                }
            }
        }
        r.pos += n as u64;
        Ok(n)
    }
}

/// What a failed read tells the reader. A Cancel is the user's: Explorer
/// then stops the copy without an error box, as for its own Cancel.
fn read_error(cancelled: bool) -> HRESULT {
    if cancelled {
        ERROR_CANCELLED.to_hresult()
    } else {
        STG_E_READFAULT
    }
}

impl ISequentialStream_Impl for FileStream_Impl {
    fn Read(&self, pv: *mut c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        if pv.is_null() {
            return STG_E_INVALIDFUNCTION;
        }
        // SAFETY: COM gives a buffer of `cb` bytes to fill.
        let out = unsafe { std::slice::from_raw_parts_mut(pv as *mut u8, cb as usize) };
        let (n, hr) = match self.read(out) {
            Ok(n) => (n, HRESULT(0)),
            Err(hr) => (0, hr),
        };
        // SAFETY: an optional count to fill.
        if let Some(count) = unsafe { pcbread.as_mut() } {
            *count = n as u32;
        }
        hr
    }

    fn Write(&self, _pv: *const c_void, _cb: u32, _pcbwritten: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for FileStream_Impl {
    /// Only to where the stream already is: the fetch reads forward.
    fn Seek(
        &self,
        dlibmove: i64,
        dworigin: STREAM_SEEK,
        plibnewposition: *mut u64,
    ) -> windows::core::Result<()> {
        let pos = self.reading.borrow().pos;
        let base = match dworigin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => pos as i64,
            STREAM_SEEK_END => self.size as i64,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        if base.checked_add(dlibmove) != Some(pos as i64) {
            return Err(STG_E_INVALIDFUNCTION.into());
        }
        // SAFETY: an optional position to fill.
        if let Some(out) = unsafe { plibnewposition.as_mut() } {
            *out = pos;
        }
        Ok(())
    }

    fn SetSize(&self, _libnewsize: u64) -> windows::core::Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn CopyTo(
        &self,
        _pstm: Ref<IStream>,
        _cb: u64,
        _pcbread: *mut u64,
        _pcbwritten: *mut u64,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Commit(&self, _grfcommitflags: &STGC) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Revert(&self) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn LockRegion(
        &self,
        _liboffset: u64,
        _cb: u64,
        _dwlocktype: &LOCKTYPE,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn UnlockRegion(
        &self,
        _liboffset: u64,
        _cb: u64,
        _dwlocktype: u32,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Stat(&self, pstatstg: *mut STATSTG, _grfstatflag: &STATFLAG) -> windows::core::Result<()> {
        // SAFETY: COM gives a STATSTG to fill.
        let out = unsafe { pstatstg.as_mut() }.ok_or(STG_E_INVALIDFUNCTION)?;
        *out = STATSTG {
            r#type: STGTY_STREAM.0 as u32,
            cbSize: self.size,
            grfMode: STGM_READ,
            ..Default::default()
        };
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}
