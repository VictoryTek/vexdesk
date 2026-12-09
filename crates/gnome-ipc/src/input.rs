//! Input injection into a started RemoteDesktop session.

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::os::fd::OwnedFd;

use anyhow::{anyhow, Context, Result};
use nix::fcntl::{fcntl, FcntlArg, SealFlag};
use nix::sys::memfd::{memfd_create, MFdFlags};
use zbus::blocking::Proxy;
use zbus::zvariant::{Fd, Value};

/// `keymap-type` 0: an XKB keymap. `xkb-keymap-format` 1: XKB text v1.
const KEYMAP_TYPE_XKB: u32 = 0;
const KEYMAP_FORMAT_TEXT_V1: u32 = 1;

/// `NotifyPointerAxis` flags.
pub const AXIS_FINISH: u32 = 1;
pub const AXIS_SOURCE_WHEEL: u32 = 2;
pub const AXIS_SOURCE_FINGER: u32 = 4;

/// The input calls of a RemoteDesktop session, from [`crate::Session::input`].
///
/// Cheap to clone. Calls fail once the session has ended. Mutter only takes
/// input after the session has started.
#[derive(Clone)]
pub struct InputPort {
    pub(crate) rd: Proxy<'static>,
}

impl InputPort {
    /// A key by evdev keycode, as the session's own keymap reads it.
    pub fn key(&self, code: u32, pressed: bool) -> Result<()> {
        self.rd
            .call::<_, _, ()>("NotifyKeyboardKeycode", &(code, pressed))
            .context("NotifyKeyboardKeycode")
    }

    /// A key by keysym: Mutter finds the key for it in the session's keymap,
    /// or makes one, whatever the layout is.
    pub fn keysym(&self, sym: u32, pressed: bool) -> Result<()> {
        self.rd
            .call::<_, _, ()>("NotifyKeyboardKeysym", &(sym, pressed))
            .context("NotifyKeyboardKeysym")
    }

    /// A pointer button by evdev `BTN_*` code.
    pub fn button(&self, button: u32, pressed: bool) -> Result<()> {
        self.rd
            .call::<_, _, ()>("NotifyPointerButton", &(button as i32, pressed))
            .context("NotifyPointerButton")
    }

    /// Smooth scrolling; 10.0 is one wheel step. `flags` are `AXIS_*`.
    pub fn axis(&self, dx: f64, dy: f64, flags: u32) -> Result<()> {
        self.rd
            .call::<_, _, ()>("NotifyPointerAxis", &(dx, dy, flags))
            .context("NotifyPointerAxis")
    }

    /// Wheel steps: `axis` 0 is vertical, 1 horizontal.
    pub fn axis_discrete(&self, axis: u32, steps: i32) -> Result<()> {
        self.rd
            .call::<_, _, ()>("NotifyPointerAxisDiscrete", &(axis, steps))
            .context("NotifyPointerAxisDiscrete")
    }

    /// Move the pointer to `x`, `y` within the stream `stream` (its D-Bus path).
    pub fn motion_absolute(&self, stream: &str, x: f64, y: f64) -> Result<()> {
        self.rd
            .call::<_, _, ()>("NotifyPointerMotionAbsolute", &(stream, x, y))
            .context("NotifyPointerMotionAbsolute")
    }

    /// Caps Lock and Num Lock as the session's keyboard sees them.
    pub fn lock_state(&self) -> Result<(bool, bool)> {
        let caps = self.rd.get_property::<bool>("CapsLockState")?;
        let num = self.rd.get_property::<bool>("NumLockState")?;
        Ok((caps, num))
    }

    /// Whether this Mutter has `SetKeymap` (Mutter 50 and later). Read from
    /// the session's introspection: `KeymapCapabilities` is declared but
    /// never filled in, so it cannot tell.
    pub fn supports_set_keymap(&self) -> bool {
        let Ok(proxy) = Proxy::new(
            self.rd.connection(),
            self.rd.destination().to_owned(),
            self.rd.path().to_owned(),
            "org.freedesktop.DBus.Introspectable",
        ) else {
            return false;
        };
        proxy
            .call::<_, _, String>("Introspect", &())
            .is_ok_and(|xml| introspection_has_set_keymap(&xml))
    }

    /// Make `text` (XKB text v1) the keymap of the seat, key codes read with
    /// it. Mutter applies it to the whole seat, the host's own keyboard
    /// included, until [`InputPort::reset_keymap`] or a change on the host.
    /// `lock-keymap` stays off: it breaks input methods.
    pub fn set_keymap(&self, text: &str) -> Result<()> {
        let fd = sealed_keymap_fd(text)?;
        let mut options: HashMap<&str, Value> = HashMap::new();
        options.insert("keymap-type", Value::from(KEYMAP_TYPE_XKB));
        options.insert("xkb-keymap-format", Value::from(KEYMAP_FORMAT_TEXT_V1));
        options.insert("xkb-keymap", Value::from(Fd::from(fd)));
        options.insert("lock-keymap", Value::from(false));
        self.rd
            .call::<_, _, ()>("SetKeymap", &(options,))
            .context("SetKeymap")
    }

    /// Give the seat back the keymap the desktop would have (no
    /// `keymap-type`). Only undoes a keymap this session set.
    pub fn reset_keymap(&self) -> Result<()> {
        let options: HashMap<&str, Value> = HashMap::new();
        self.rd
            .call::<_, _, ()>("SetKeymap", &(options,))
            .context("SetKeymap (reset)")
    }
}

/// Whether a session's introspection XML lists the `SetKeymap` method.
fn introspection_has_set_keymap(xml: &str) -> bool {
    xml.contains("<method name=\"SetKeymap\"")
}

/// `text` and a closing NUL in a memfd sealed against growing, shrinking and
/// writing, as Mutter requires of a keymap it reads.
fn sealed_keymap_fd(text: &str) -> Result<OwnedFd> {
    let fd = memfd_create(
        c"gliff-keymap",
        MFdFlags::MFD_CLOEXEC | MFdFlags::MFD_ALLOW_SEALING,
    )
    .map_err(|e| anyhow!("memfd_create: {e}"))?;
    let mut file = File::from(fd);
    file.write_all(text.as_bytes())?;
    file.write_all(&[0])?;
    file.flush()?;
    fcntl(
        &file,
        FcntlArg::F_ADD_SEALS(
            SealFlag::F_SEAL_GROW | SealFlag::F_SEAL_SHRINK | SealFlag::F_SEAL_WRITE,
        ),
    )
    .map_err(|e| anyhow!("seal keymap memfd: {e}"))?;
    Ok(file.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};

    #[test]
    fn set_keymap_is_found_in_the_introspection_xml() {
        let with = r#"<interface name="x"><method name="SetKeymap"><arg/></method>
            <method name="SetKeymapLayoutIndex"/></interface>"#;
        let without = r#"<interface name="x"><method name="NotifyKeyboardKeycode"/>
            <property name="Keymap" type="s"/></interface>"#;
        assert!(introspection_has_set_keymap(with));
        // Mutter 46 to 49: no such method, and no false hit on a longer name.
        assert!(!introspection_has_set_keymap(without));
        assert!(!introspection_has_set_keymap(
            r#"<method name="SetKeymapLayoutIndex"/>"#
        ));
    }

    #[test]
    fn the_keymap_fd_holds_the_text_and_a_nul_and_is_sealed() {
        let fd = sealed_keymap_fd("xkb_keymap {}").unwrap();
        let mut file = File::from(fd);
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"xkb_keymap {}\0");
        let seals = fcntl(&file, FcntlArg::F_GET_SEALS).unwrap();
        let want =
            (SealFlag::F_SEAL_GROW | SealFlag::F_SEAL_SHRINK | SealFlag::F_SEAL_WRITE).bits();
        assert_eq!(seals & want, want);
        assert!(file.write_all(b"x").is_err());
    }
}
