//! The shortcut grab. Windows takes Win, Alt+Tab and the like before a
//! window sees them, so while the viewer has focus a low-level keyboard hook
//! swallows every key and sends it to the remote machine instead.
//! The release hotkey (Shift+Escape unless `--release-hotkey` says
//! otherwise) gives the keyboard back to Windows until the window is
//! clicked, as in the GTK viewer; losing focus gives it back too. F11 is
//! kept from the remote and toggles fullscreen. Caps Lock goes to both, so
//! the two stay in step, as on Linux.
//!
//! The hook runs on its own thread. [`Filter`] holds the decisions and has
//! no Windows in it, so they are tested here; the hook itself is a thin
//! shell around it.

use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use gliff_proto::ClientMsg;
use tokio::sync::mpsc::UnboundedSender;

const KEY_ESC: u32 = 1;
const KEY_LEFTCTRL: u32 = 29;
const KEY_RIGHTCTRL: u32 = 97;
const KEY_LEFTSHIFT: u32 = 42;
const KEY_RIGHTSHIFT: u32 = 54;
const KEY_LEFTALT: u32 = 56;
const KEY_RIGHTALT: u32 = 100;
const KEY_LEFTMETA: u32 = 125;
const KEY_RIGHTMETA: u32 = 126;
const KEY_CAPSLOCK: u32 = 58;
const KEY_F11: u32 = 87;

/// The evdev `KEY_*` code for a Windows scan code (set 1), and whether it
/// came with the `E0` prefix. The first 0x58 codes agree with evdev; the
/// extended ones are a short table.
pub fn evdev_from_scancode(scancode: u32, extended: bool) -> Option<u32> {
    if extended {
        return Some(match scancode {
            0x1C => 96,  // KP Enter
            0x1D => 97,  // Right Ctrl
            0x35 => 98,  // KP Divide
            0x37 => 99,  // Print Screen
            0x38 => 100, // Right Alt
            0x47 => 102, // Home
            0x48 => 103, // Up
            0x49 => 104, // Page Up
            0x4B => 105, // Left
            0x4D => 106, // Right
            0x4F => 107, // End
            0x50 => 108, // Down
            0x51 => 109, // Page Down
            0x52 => 110, // Insert
            0x53 => 111, // Delete
            0x5B => 125, // Left Win
            0x5C => 126, // Right Win
            0x5D => 127, // Menu
            _ => return None,
        });
    }
    match scancode {
        // Unextended 0x45 is Pause, though evdev's 0x45 is Num Lock, which
        // Windows marks extended.
        0x45 => Some(119),
        0x01..=0x53 | 0x56..=0x58 => Some(scancode),
        0x73 => Some(89),  // ABNT / Ro
        0x7D => Some(124), // Yen
        _ => None,
    }
}

const MOD_CTRL: u8 = 1;
const MOD_ALT: u8 = 2;
const MOD_SHIFT: u8 = 4;
const MOD_SUPER: u8 = 8;

/// The modifier a key is, if it is one.
fn modifier_of(keycode: u32) -> Option<u8> {
    match keycode {
        KEY_LEFTCTRL | KEY_RIGHTCTRL => Some(MOD_CTRL),
        KEY_LEFTALT | KEY_RIGHTALT => Some(MOD_ALT),
        KEY_LEFTSHIFT | KEY_RIGHTSHIFT => Some(MOD_SHIFT),
        KEY_LEFTMETA | KEY_RIGHTMETA => Some(MOD_SUPER),
        _ => None,
    }
}

/// Whether a held `keycode` goes on as repeated presses. A modifier and Caps
/// Lock do not: the Linux viewer sends them once too.
pub fn repeats(keycode: u32) -> bool {
    modifier_of(keycode).is_none() && keycode != KEY_CAPSLOCK
}

/// The evdev code of a key named on the command line: a letter, a digit,
/// `f1`..`f12`, or one of a few others, in any case.
fn key_from_name(name: &str) -> Result<u32, String> {
    let n = name.trim().to_ascii_lowercase();
    const TOP_ROW: &str = "qwertyuiop";
    const HOME_ROW: &str = "asdfghjkl";
    const BOTTOM_ROW: &str = "zxcvbnm";
    if n.len() == 1 {
        let c = n.chars().next().unwrap_or(' ');
        if let Some(i) = TOP_ROW.find(c) {
            return Ok(16 + i as u32);
        }
        if let Some(i) = HOME_ROW.find(c) {
            return Ok(30 + i as u32);
        }
        if let Some(i) = BOTTOM_ROW.find(c) {
            return Ok(44 + i as u32);
        }
        if let Some(d) = c.to_digit(10) {
            return Ok(if d == 0 { 11 } else { 1 + d });
        }
    }
    if let Some(f) = n.strip_prefix('f').and_then(|d| d.parse::<u32>().ok()) {
        match f {
            1..=10 => return Ok(58 + f),
            12 => return Ok(88),
            _ => {}
        }
    }
    if n == "f11" {
        return Err("F11 toggles fullscreen and cannot release the grab".into());
    }
    Ok(match n.as_str() {
        "esc" | "escape" => 1,
        "minus" => 12,
        "equal" => 13,
        "backspace" => 14,
        "tab" => 15,
        "bracketleft" => 26,
        "bracketright" => 27,
        "enter" | "return" => 28,
        "semicolon" => 39,
        "apostrophe" | "quote" => 40,
        "grave" | "backquote" => 41,
        "backslash" => 43,
        "comma" => 51,
        "period" => 52,
        "slash" => 53,
        "space" => 57,
        "print" => 99,
        "home" => 102,
        "up" => 103,
        "pageup" => 104,
        "left" => 105,
        "right" => 106,
        "end" => 107,
        "down" => 108,
        "pagedown" => 109,
        "insert" => 110,
        "delete" => 111,
        "pause" => 119,
        _ => return Err(format!("unknown key '{name}'")),
    })
}

/// The name of an evdev code `key_from_name` takes, for the hint.
fn key_name(keycode: u32) -> String {
    if keycode == 1 {
        return "Esc".into();
    }
    for name in ('a'..='z')
        .map(String::from)
        .chain((0..=9).map(|d| d.to_string()))
        .chain((1..=12).map(|f| format!("f{f}")))
    {
        if key_from_name(&name) == Ok(keycode) {
            return name.to_uppercase();
        }
    }
    for name in [
        "minus",
        "equal",
        "backspace",
        "tab",
        "bracketleft",
        "bracketright",
        "enter",
        "semicolon",
        "apostrophe",
        "grave",
        "backslash",
        "comma",
        "period",
        "slash",
        "space",
        "print",
        "home",
        "up",
        "pageup",
        "left",
        "right",
        "end",
        "down",
        "pagedown",
        "insert",
        "delete",
        "pause",
    ] {
        if key_from_name(name) == Ok(keycode) {
            let mut c = name.chars();
            return c
                .next()
                .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                .unwrap_or_default();
        }
    }
    format!("key {keycode}")
}

/// How the user gives the keyboard back to Windows, as the GTK viewer's
/// `--release-hotkey` spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseHotkey {
    /// No hotkey: moving off the window or losing focus is the only way.
    None,
    /// The key with exactly these modifiers down.
    Chord { mods: u8, keycode: u32 },
    /// The key pressed twice within `DOUBLE_TAP`; the first tap still goes
    /// to the remote.
    DoubleTap { keycode: u32 },
}

/// The longest gap between the two taps of a double tap.
const DOUBLE_TAP: Duration = Duration::from_millis(400);

impl Default for ReleaseHotkey {
    fn default() -> Self {
        Self::Chord {
            mods: MOD_SHIFT,
            keycode: KEY_ESC,
        }
    }
}

impl std::str::FromStr for ReleaseHotkey {
    type Err = String;

    /// `shift+escape`, `ctrl+alt+q`, `super+escape`; `double-escape` (or
    /// `double:escape`); or `none` (or nothing at all).
    fn from_str(spec: &str) -> Result<Self, String> {
        let s = spec.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("none") {
            return Ok(Self::None);
        }
        let lower = s.to_ascii_lowercase();
        if let Some(rest) = lower
            .strip_prefix("double-")
            .or_else(|| lower.strip_prefix("double:"))
        {
            return Ok(Self::DoubleTap {
                keycode: key_from_name(rest)?,
            });
        }
        let mut mods = 0;
        let mut keycode = None;
        for tok in s.split('+') {
            match tok.trim().to_ascii_lowercase().as_str() {
                "" => {}
                "ctrl" | "control" => mods |= MOD_CTRL,
                "alt" => mods |= MOD_ALT,
                "shift" => mods |= MOD_SHIFT,
                "super" | "logo" | "win" | "meta" => mods |= MOD_SUPER,
                other => keycode = Some(key_from_name(other)?),
            }
        }
        match keycode {
            Some(keycode) => Ok(Self::Chord { mods, keycode }),
            None => Err(format!("no key in release hotkey '{spec}'")),
        }
    }
}

impl ReleaseHotkey {
    /// The hotkey as the capture hint names it, or `None` with no hotkey.
    pub fn describe(&self) -> Option<String> {
        match self {
            Self::None => None,
            Self::DoubleTap { keycode } => Some(format!("double-tap {}", key_name(*keycode))),
            Self::Chord { mods, keycode } => {
                let mut parts = Vec::new();
                for (bit, name) in [
                    (MOD_CTRL, "Ctrl"),
                    (MOD_ALT, "Alt"),
                    (MOD_SHIFT, "Shift"),
                    (MOD_SUPER, "Super"),
                ] {
                    if mods & bit != 0 {
                        parts.push(name.to_string());
                    }
                }
                parts.push(key_name(*keycode));
                Some(parts.join("+"))
            }
        }
    }
}

/// What the hook does with one key event.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Not ours: let Windows have it.
    Pass,
    /// Ours, with nothing to send (a held modifier repeating, F11's repeats).
    Swallow,
    /// Send it to the remote and keep it from Windows.
    Forward { keycode: u32, pressed: bool },
    /// Send it to the remote and let Windows have it too (Caps Lock).
    ForwardAndPass { keycode: u32, pressed: bool },
    /// The release hotkey: the grab is over.
    Release,
    /// F11, the fullscreen toggle: kept from the remote and from Windows.
    Fullscreen,
}

/// A key the grab keeps for the window, which [`Grab::install`]'s callback
/// is told of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hotkey {
    /// The release hotkey: the keyboard is Windows' again.
    Release,
    /// F11: fullscreen on or off.
    Fullscreen,
}

#[derive(Default)]
pub struct Filter {
    active: bool,
    hotkey: ReleaseHotkey,
    /// When the key of a double-tap hotkey last went down, if that tap is
    /// still waiting for its second.
    last_tap: Option<Instant>,
    /// Keys the remote believes are down because we sent them.
    held: BTreeSet<u32>,
    /// Modifier keys physically down, whether or not the grab is on or sent
    /// them: the release hotkey follows the keyboard, not the remote.
    mods: BTreeSet<u32>,
    /// F11 is down and its press was taken, so its repeats and release are
    /// too.
    f11: bool,
    /// Caps Lock presses sent to the remote that the window, which gets them
    /// too, has not seen yet.
    echoes: u32,
}

impl Filter {
    pub fn new(hotkey: ReleaseHotkey) -> Self {
        Self {
            hotkey,
            ..Self::default()
        }
    }

    /// The modifiers physically down, as `MOD_*` bits.
    fn mod_bits(&self) -> u8 {
        self.mods
            .iter()
            .filter_map(|&k| modifier_of(k))
            .fold(0, |bits, m| bits | m)
    }

    /// Whether this press is the release hotkey. `repeat` is a key held
    /// down repeating, which is never a second tap.
    fn is_release(&mut self, keycode: u32, repeat: bool, now: Instant) -> bool {
        match self.hotkey {
            ReleaseHotkey::None => false,
            ReleaseHotkey::Chord { mods, keycode: k } => keycode == k && self.mod_bits() == mods,
            ReleaseHotkey::DoubleTap { keycode: k } => {
                if keycode != k || repeat {
                    return false;
                }
                match self.last_tap.take() {
                    Some(prev) if now.duration_since(prev) <= DOUBLE_TAP => true,
                    _ => {
                        self.last_tap = Some(now);
                        false
                    }
                }
            }
        }
    }

    /// Turn the grab on or off. Turning it off returns the keys still down
    /// on the remote, which the caller releases there.
    pub fn set_active(&mut self, on: bool) -> Vec<u32> {
        self.active = on;
        self.last_tap = None;
        if on {
            Vec::new()
        } else {
            self.echoes = 0;
            std::mem::take(&mut self.held).into_iter().collect()
        }
    }

    pub fn on_key(
        &mut self,
        scancode: u32,
        extended: bool,
        pressed: bool,
        injected: bool,
    ) -> Action {
        self.on_key_at(scancode, extended, pressed, injected, Instant::now())
    }

    /// [`Filter::on_key`] at a time the caller names, which a double tap
    /// is judged by.
    pub(crate) fn on_key_at(
        &mut self,
        scancode: u32,
        extended: bool,
        pressed: bool,
        injected: bool,
        now: Instant,
    ) -> Action {
        // A key some program injected (an on-screen keyboard, or us) is not
        // the user's physical key.
        if injected {
            return Action::Pass;
        }
        let Some(keycode) = evdev_from_scancode(scancode, extended) else {
            return Action::Pass;
        };
        if modifier_of(keycode).is_some() {
            if pressed {
                self.mods.insert(keycode);
            } else {
                self.mods.remove(&keycode);
            }
        }
        if keycode == KEY_F11 {
            if !pressed {
                return if std::mem::take(&mut self.f11) {
                    Action::Swallow
                } else {
                    Action::Pass
                };
            }
            if self.active {
                return if std::mem::replace(&mut self.f11, true) {
                    Action::Swallow
                } else {
                    Action::Fullscreen
                };
            }
        }
        if !self.active {
            return Action::Pass;
        }
        if pressed {
            if self.is_release(keycode, self.held.contains(&keycode), now) {
                return Action::Release;
            }
            if !self.held.insert(keycode) {
                // The server turns off its own key repeat (the `client-repeat`
                // feature), so a repeating key goes on as a fresh press, as in
                // the Linux viewer.
                return if repeats(keycode) {
                    Action::Forward {
                        keycode,
                        pressed: true,
                    }
                } else {
                    Action::Swallow
                };
            }
        } else if !self.held.remove(&keycode) {
            // Down before the grab began: Windows still counts it as down.
            return Action::Pass;
        }
        if keycode == KEY_CAPSLOCK {
            self.echoes += u32::from(pressed);
            return Action::ForwardAndPass { keycode, pressed };
        }
        Action::Forward { keycode, pressed }
    }

    /// Whether the window's press of `keycode` is one already sent from here.
    pub fn take_echo(&mut self, keycode: u32) -> bool {
        let echo = keycode == KEY_CAPSLOCK && self.echoes > 0;
        if echo {
            self.echoes -= 1;
        }
        echo
    }
}

struct Shared {
    filter: Filter,
    tx: Option<UnboundedSender<ClientMsg>>,
    on_hotkey: Box<dyn Fn(Hotkey) + Send>,
}

static SHARED: OnceLock<Mutex<Shared>> = OnceLock::new();

fn shared() -> Option<MutexGuard<'static, Shared>> {
    SHARED
        .get()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()))
}

impl Shared {
    fn send_key(&self, keycode: u32, pressed: bool) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(ClientMsg::Key { keycode, pressed });
        }
    }
}

/// Handle one key from the hook; true keeps it from Windows. Never panics:
/// it runs inside a Windows callback.
#[cfg_attr(not(windows), allow(dead_code))]
fn handle(scancode: u32, extended: bool, pressed: bool, injected: bool) -> bool {
    let Some(mut s) = shared() else {
        return false;
    };
    let action = s.filter.on_key(scancode, extended, pressed, injected);
    match action {
        Action::Pass => false,
        Action::Swallow => true,
        Action::Forward { keycode, pressed } => {
            s.send_key(keycode, pressed);
            true
        }
        Action::ForwardAndPass { keycode, pressed } => {
            s.send_key(keycode, pressed);
            false
        }
        Action::Release => {
            for keycode in s.filter.set_active(false) {
                s.send_key(keycode, false);
            }
            (s.on_hotkey)(Hotkey::Release);
            true
        }
        Action::Fullscreen => {
            (s.on_hotkey)(Hotkey::Fullscreen);
            true
        }
    }
}

/// The installed hook. Dropping it does not remove the hook; call
/// [`Grab::close`] so the session can end.
pub struct Grab;

impl Grab {
    /// Install the hook, with no Session to send keys to yet (see
    /// [`Grab::set_input`]). `on_hotkey` is called, from the hook thread,
    /// when the user presses the release hotkey or F11 under the grab.
    pub fn install(release: ReleaseHotkey, on_hotkey: impl Fn(Hotkey) + Send + 'static) -> Self {
        let shared = Mutex::new(Shared {
            filter: Filter::new(release),
            tx: None,
            on_hotkey: Box::new(on_hotkey),
        });
        if SHARED.set(shared).is_ok() {
            #[cfg(windows)]
            hook::spawn();
        }
        Grab
    }

    /// Start or stop grabbing. Stopping releases on the remote every key the
    /// grab sent down.
    pub fn set_active(&self, on: bool) {
        let Some(mut s) = shared() else {
            return;
        };
        tracing::info!(on, "keyboard grab");
        for keycode in s.filter.set_active(on) {
            s.send_key(keycode, false);
        }
    }

    /// Whether keys are being grabbed.
    pub fn is_active(&self) -> bool {
        shared().is_some_and(|s| s.filter.active)
    }

    /// Whether the window's press of `keycode` was already sent by the grab.
    pub fn take_echo(&self, keycode: u32) -> bool {
        shared().is_some_and(|mut s| s.filter.take_echo(keycode))
    }

    /// Stop grabbing, and send keys to `tx` from now on. `None` lets go of
    /// the Session's input channel, which it needs to see closed to end.
    pub fn set_input(&self, tx: Option<UnboundedSender<ClientMsg>>) {
        self.set_active(false);
        if let Some(mut s) = shared() {
            s.tx = tx;
        }
    }
}

#[cfg(windows)]
mod hook {
    use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetMessageW, SetWindowsHookExW, KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL,
    };

    const HC_ACTION: i32 = 0;
    const LLKHF_EXTENDED: u32 = 0x01;
    const LLKHF_INJECTED: u32 = 0x10;
    const LLKHF_UP: u32 = 0x80;

    /// Install the hook on a thread of its own, which also pumps the
    /// messages a low-level hook needs. A slow window must never hold up
    /// the whole system's typing, so it is not the window thread.
    pub fn spawn() {
        let started = std::thread::Builder::new()
            .name("vexdesk-keyhook".into())
            .spawn(run);
        if let Err(e) = started {
            tracing::warn!(error = %e, "cannot start the keyboard hook thread; shortcuts stay local");
        }
    }

    fn run() {
        // SAFETY: a null module name asks for this executable's handle, and
        // the hook procedure below lives as long as the process. `msg` is a
        // plain C struct that GetMessageW fills in.
        unsafe {
            let hook = SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(procedure),
                GetModuleHandleW(std::ptr::null()),
                0,
            );
            if hook.is_null() {
                tracing::warn!("cannot install the keyboard hook; shortcuts stay local");
                return;
            }
            tracing::info!("keyboard hook installed");
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {}
        }
    }

    unsafe extern "system" fn procedure(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION {
            // SAFETY: for HC_ACTION, `lparam` points to a KBDLLHOOKSTRUCT
            // that stays valid for the duration of this call.
            let key = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            let swallowed = super::handle(
                key.scanCode,
                key.flags & LLKHF_EXTENDED != 0,
                key.flags & LLKHF_UP == 0,
                key.flags & LLKHF_INJECTED != 0,
            );
            if swallowed {
                return 1;
            }
        }
        // SAFETY: passing the hook's own arguments on, as the API requires.
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u32 = 0x1E;
    const WIN: u32 = 0x5B;
    const TAB: u32 = 0x0F;
    const ALT: u32 = 0x38;
    const SHIFT: u32 = 0x2A;
    const ESC: u32 = 0x01;
    const F11: u32 = 0x57;
    const CAPS: u32 = 0x3A;

    fn on() -> Filter {
        let mut f = Filter::default();
        f.set_active(true);
        f
    }

    #[test]
    fn scan_codes_are_evdev_codes() {
        assert_eq!(evdev_from_scancode(A, false), Some(30));
        assert_eq!(evdev_from_scancode(0x58, false), Some(88));
        assert_eq!(evdev_from_scancode(WIN, true), Some(125));
        assert_eq!(evdev_from_scancode(0x48, true), Some(103));
        assert_eq!(evdev_from_scancode(0x1C, true), Some(96));
        assert_eq!(evdev_from_scancode(0x1C, false), Some(28));
    }

    #[test]
    fn a_scan_code_with_no_key_has_no_code() {
        assert_eq!(evdev_from_scancode(0x54, false), None);
        assert_eq!(evdev_from_scancode(0x7F, false), None);
        assert_eq!(evdev_from_scancode(0x70, true), None);
    }

    #[test]
    fn pause_is_not_num_lock() {
        let mut f = on();
        // Both are scan code 0x45; only Num Lock comes as extended.
        assert_eq!(
            f.on_key(0x45, false, true, false),
            Action::Forward {
                keycode: 119,
                pressed: true
            }
        );
        // Num Lock goes to Windows, and the window sends it on, so the two
        // lock states stay in step.
        assert_eq!(f.on_key(0x45, true, true, false), Action::Pass);
    }

    #[test]
    fn an_inactive_grab_leaves_every_key_to_windows() {
        let mut f = Filter::default();
        assert_eq!(f.on_key(WIN, true, true, false), Action::Pass);
    }

    #[test]
    fn the_win_key_and_alt_tab_go_to_the_remote() {
        let mut f = on();
        assert_eq!(
            f.on_key(WIN, true, true, false),
            Action::Forward {
                keycode: 125,
                pressed: true
            }
        );
        f.on_key(ALT, false, true, false);
        assert_eq!(
            f.on_key(TAB, false, true, false),
            Action::Forward {
                keycode: 15,
                pressed: true
            }
        );
        assert_eq!(
            f.on_key(WIN, true, false, false),
            Action::Forward {
                keycode: 125,
                pressed: false
            }
        );
    }

    #[test]
    fn a_held_key_repeats_as_new_presses() {
        let mut f = on();
        let press = Action::Forward {
            keycode: 30,
            pressed: true,
        };
        assert_eq!(f.on_key(A, false, true, false), press);
        assert_eq!(f.on_key(A, false, true, false), press);
        assert_eq!(f.on_key(A, false, true, false), press);
    }

    #[test]
    fn a_held_modifier_does_not_repeat() {
        let mut f = on();
        let ctrl = 0x1D;
        assert!(matches!(
            f.on_key(ctrl, false, true, false),
            Action::Forward { .. }
        ));
        assert_eq!(f.on_key(ctrl, false, true, false), Action::Swallow);
    }

    #[test]
    fn a_key_released_that_was_not_sent_down_stays_with_windows() {
        let mut f = on();
        assert_eq!(f.on_key(A, false, false, false), Action::Pass);
    }

    #[test]
    fn an_injected_key_is_not_the_users() {
        let mut f = on();
        assert_eq!(f.on_key(A, false, true, true), Action::Pass);
    }

    #[test]
    fn shift_escape_releases_the_grab() {
        let mut f = on();
        f.on_key(SHIFT, false, true, false);
        assert_eq!(f.on_key(ESC, false, true, false), Action::Release);
        // The shift the remote still holds is let go with the grab.
        assert_eq!(f.set_active(false), vec![KEY_LEFTSHIFT]);
    }

    #[test]
    fn a_shift_held_before_the_grab_still_releases_it() {
        let mut f = Filter::default();
        f.on_key(SHIFT, false, true, false);
        f.set_active(true);
        assert_eq!(f.on_key(ESC, false, true, false), Action::Release);
    }

    #[test]
    fn a_shift_held_across_release_and_recapture_still_releases_it() {
        let mut f = on();
        f.on_key(SHIFT, false, true, false);
        assert_eq!(f.on_key(ESC, false, true, false), Action::Release);
        f.set_active(false);
        f.set_active(true);
        assert_eq!(f.on_key(ESC, false, true, false), Action::Release);
    }

    #[test]
    fn a_shift_let_go_while_the_grab_is_off_no_longer_counts() {
        let mut f = Filter::default();
        f.on_key(SHIFT, false, true, false);
        f.on_key(SHIFT, false, false, false);
        f.set_active(true);
        assert!(matches!(
            f.on_key(ESC, false, true, false),
            Action::Forward { .. }
        ));
    }

    #[test]
    fn escape_alone_goes_to_the_remote() {
        let mut f = on();
        assert_eq!(
            f.on_key(ESC, false, true, false),
            Action::Forward {
                keycode: 1,
                pressed: true
            }
        );
    }

    #[test]
    fn turning_the_grab_off_returns_the_held_keys_once() {
        let mut f = on();
        f.on_key(WIN, true, true, false);
        f.on_key(A, false, true, false);
        assert_eq!(f.set_active(false), vec![30, 125]);
        assert!(f.set_active(false).is_empty());
        // And a late release of a key the remote no longer holds is Windows'.
        assert_eq!(f.on_key(A, false, false, false), Action::Pass);
    }

    #[test]
    fn caps_lock_goes_to_the_remote_and_to_windows() {
        let mut f = on();
        assert_eq!(
            f.on_key(CAPS, false, true, false),
            Action::ForwardAndPass {
                keycode: 58,
                pressed: true
            }
        );
        // The window sees that press too, and must not send it again.
        assert!(f.take_echo(58));
        assert!(!f.take_echo(58));
        assert_eq!(f.on_key(CAPS, false, true, false), Action::Swallow);
        assert_eq!(
            f.on_key(CAPS, false, false, false),
            Action::ForwardAndPass {
                keycode: 58,
                pressed: false
            }
        );
    }

    #[test]
    fn a_press_the_hook_did_not_send_is_the_windows_to_send() {
        let mut f = on();
        assert!(!f.take_echo(58));
        // An on-screen keyboard's Caps Lock passes the hook by.
        assert_eq!(f.on_key(CAPS, false, true, true), Action::Pass);
        assert!(!f.take_echo(58));
        // A press the window never got is forgotten with the grab.
        f.on_key(CAPS, false, true, false);
        f.set_active(false);
        assert!(!f.take_echo(58));
    }

    #[test]
    fn f11_toggles_fullscreen_once_and_stays_local() {
        let mut f = on();
        assert_eq!(f.on_key(F11, false, true, false), Action::Fullscreen);
        // Held down, Windows repeats the press: one toggle.
        assert_eq!(f.on_key(F11, false, true, false), Action::Swallow);
        assert_eq!(f.on_key(F11, false, false, false), Action::Swallow);
        assert!(f.set_active(false).is_empty());
    }

    #[test]
    fn f11_without_the_grab_is_the_windows() {
        let mut f = Filter::default();
        assert_eq!(f.on_key(F11, false, true, false), Action::Pass);
        assert_eq!(f.on_key(F11, false, false, false), Action::Pass);
        // Pressed under the grab, let go after it ended: still ours.
        let mut f = on();
        f.on_key(F11, false, true, false);
        f.set_active(false);
        assert_eq!(f.on_key(F11, false, false, false), Action::Swallow);
        f.set_active(true);
        assert_eq!(f.on_key(F11, false, true, false), Action::Fullscreen);
    }

    fn filter(spec: &str) -> Filter {
        let mut f = Filter::new(spec.parse().unwrap());
        f.set_active(true);
        f
    }

    const CTRL: u32 = 0x1D;
    const Q: u32 = 0x10;

    #[test]
    fn hotkeys_parse_as_on_linux() {
        assert_eq!("none".parse(), Ok(ReleaseHotkey::None));
        assert_eq!("".parse(), Ok(ReleaseHotkey::None));
        assert_eq!("shift+escape".parse(), Ok(ReleaseHotkey::default()));
        assert_eq!("Shift+Esc".parse(), Ok(ReleaseHotkey::default()));
        assert_eq!(
            "ctrl+alt+q".parse(),
            Ok(ReleaseHotkey::Chord {
                mods: MOD_CTRL | MOD_ALT,
                keycode: 16
            })
        );
        assert_eq!(
            "super+escape".parse(),
            Ok(ReleaseHotkey::Chord {
                mods: MOD_SUPER,
                keycode: 1
            })
        );
        assert_eq!(
            "double-escape".parse(),
            Ok(ReleaseHotkey::DoubleTap { keycode: 1 })
        );
        assert!("ctrl+alt".parse::<ReleaseHotkey>().is_err());
        assert!("ctrl+nosuchkey".parse::<ReleaseHotkey>().is_err());
        assert_eq!(
            "f12".parse(),
            Ok(ReleaseHotkey::Chord {
                mods: 0,
                keycode: 88
            })
        );
        // F11 is the fullscreen key.
        assert!("f11".parse::<ReleaseHotkey>().is_err());
        assert!("double-f11".parse::<ReleaseHotkey>().is_err());
        assert_eq!(
            "f10".parse(),
            Ok(ReleaseHotkey::Chord {
                mods: 0,
                keycode: 68
            })
        );
    }

    #[test]
    fn the_hint_names_the_hotkey() {
        let d = |s: &str| s.parse::<ReleaseHotkey>().unwrap().describe();
        assert_eq!(d("shift+escape").as_deref(), Some("Shift+Esc"));
        assert_eq!(d("alt+ctrl+q").as_deref(), Some("Ctrl+Alt+Q"));
        assert_eq!(d("double-escape").as_deref(), Some("double-tap Esc"));
        assert_eq!(d("super+f4").as_deref(), Some("Super+F4"));
        assert_eq!(d("none"), None);
    }

    #[test]
    fn a_chord_releases_only_with_exactly_its_modifiers() {
        let mut f = filter("ctrl+alt+q");
        f.on_key(CTRL, false, true, false);
        // Ctrl alone is not the chord: Q goes to the remote.
        assert!(matches!(
            f.on_key(Q, false, true, false),
            Action::Forward { .. }
        ));
        f.on_key(Q, false, false, false);
        f.on_key(ALT, false, true, false);
        assert_eq!(f.on_key(Q, false, true, false), Action::Release);
        // Shift as well is a different chord.
        let mut f = filter("ctrl+alt+q");
        for k in [CTRL, ALT, SHIFT] {
            f.on_key(k, false, true, false);
        }
        assert!(matches!(
            f.on_key(Q, false, true, false),
            Action::Forward { .. }
        ));
    }

    #[test]
    fn another_chord_leaves_shift_escape_to_the_remote() {
        let mut f = filter("ctrl+alt+q");
        f.on_key(SHIFT, false, true, false);
        assert!(matches!(
            f.on_key(ESC, false, true, false),
            Action::Forward { .. }
        ));
    }

    #[test]
    fn altgr_is_not_ctrl_alt() {
        let mut f = filter("ctrl+alt+q");
        // AltGr is a Left Ctrl with scan code 0x21D, which has no key, then
        // Right Alt.
        assert_eq!(f.on_key(0x21D, false, true, false), Action::Pass);
        f.on_key(0x38, true, true, false);
        assert!(matches!(
            f.on_key(Q, false, true, false),
            Action::Forward { .. }
        ));
    }

    #[test]
    fn a_right_hand_modifier_counts() {
        let mut f = filter("ctrl+q");
        f.on_key(0x1D, true, true, false); // Right Ctrl
        assert_eq!(f.on_key(Q, false, true, false), Action::Release);
    }

    #[test]
    fn a_double_tap_releases_on_the_second_tap_only() {
        let mut f = filter("double-escape");
        let t = Instant::now();
        let ms = Duration::from_millis;
        // The first tap reaches the remote, down and up.
        assert!(matches!(
            f.on_key_at(ESC, false, true, false, t),
            Action::Forward { .. }
        ));
        assert!(matches!(
            f.on_key_at(ESC, false, false, false, t + ms(50)),
            Action::Forward { .. }
        ));
        assert_eq!(
            f.on_key_at(ESC, false, true, false, t + ms(200)),
            Action::Release
        );
    }

    #[test]
    fn a_slow_second_tap_is_a_first_tap() {
        let mut f = filter("double-escape");
        let t = Instant::now();
        let ms = Duration::from_millis;
        f.on_key_at(ESC, false, true, false, t);
        f.on_key_at(ESC, false, false, false, t + ms(10));
        assert!(matches!(
            f.on_key_at(ESC, false, true, false, t + ms(900)),
            Action::Forward { .. }
        ));
        f.on_key_at(ESC, false, false, false, t + ms(910));
        assert_eq!(
            f.on_key_at(ESC, false, true, false, t + ms(1000)),
            Action::Release
        );
    }

    #[test]
    fn a_held_key_repeating_is_not_a_double_tap() {
        let mut f = filter("double-escape");
        let t = Instant::now();
        f.on_key_at(ESC, false, true, false, t);
        assert_eq!(
            f.on_key_at(ESC, false, true, false, t + Duration::from_millis(30)),
            Action::Forward {
                keycode: 1,
                pressed: true
            }
        );
    }

    #[test]
    fn none_never_releases() {
        let mut f = filter("none");
        f.on_key(SHIFT, false, true, false);
        assert!(matches!(
            f.on_key(ESC, false, true, false),
            Action::Forward { .. }
        ));
        assert!(matches!(
            f.on_key(ESC, false, false, false),
            Action::Forward { .. }
        ));
        assert!(matches!(
            f.on_key(ESC, false, true, false),
            Action::Forward { .. }
        ));
    }
}
