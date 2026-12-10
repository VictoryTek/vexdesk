//! Asks Windows what a keyboard layout types on each key.

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, MapVirtualKeyExW, ToUnicodeEx, HKL, MAPVK_VSC_TO_VK_EX, VK_CAPITAL,
    VK_CONTROL, VK_DECIMAL, VK_LCONTROL, VK_MENU, VK_RMENU, VK_SHIFT, VK_SPACE,
};

use super::generate::{typing_keys, Dump, Key, Typed, KEYPAD_DECIMAL, STATES};

/// "Leave the keyboard state alone" (Windows 10 1607): a dead key read here
/// is not left pending.
const KEEP_STATE: u32 = 0x4;

/// The calling thread's (the window's) layout.
pub fn current() -> Dump {
    // SAFETY: no pointers; thread 0 is the calling one.
    dump(unsafe { GetKeyboardLayout(0) })
}

/// What `hkl` types.
pub fn dump(hkl: HKL) -> Dump {
    // A dead key the user left pending would join the first key read.
    let mut state = [0u8; 256];
    for _ in 0..2 {
        translate(hkl, VK_SPACE.into(), scan_code(57), &state, 0);
    }
    let keys = typing_keys()
        .map(|evdev| {
            let scan = scan_code(evdev);
            // The keypad's key is Delete to a scan code with Num Lock off.
            let vk = if evdev == KEYPAD_DECIMAL {
                VK_DECIMAL.into()
            } else {
                // SAFETY: no pointers; an unmapped code gives 0.
                unsafe { MapVirtualKeyExW(scan, MAPVK_VSC_TO_VK_EX, hkl) }
            };
            let mut typed: [Typed; STATES] = Default::default();
            if vk != 0 {
                // In the order of `generate`'s states: Shift, AltGr, Caps Lock.
                for (slot, (shift, altgr, caps)) in typed.iter_mut().zip([
                    (false, false, false),
                    (true, false, false),
                    (false, true, false),
                    (true, true, false),
                    (false, false, true),
                    (false, true, true),
                ]) {
                    state = [0; 256];
                    if shift {
                        state[usize::from(VK_SHIFT)] = 0x80;
                    }
                    if altgr {
                        for key in [VK_CONTROL, VK_LCONTROL, VK_MENU, VK_RMENU] {
                            state[usize::from(key)] = 0x80;
                        }
                    }
                    state[usize::from(VK_CAPITAL)] = u8::from(caps);
                    *slot = translate(hkl, vk, scan, &state, KEEP_STATE);
                }
            }
            Key { evdev, typed }
        })
        .collect();
    Dump { keys }
}

/// The set 1 scan code of an evdev code, for the keys that type.
fn scan_code(evdev: u32) -> u32 {
    match evdev {
        89 => 0x73,  // ABNT / Ro
        124 => 0x7D, // Yen
        _ => evdev,
    }
}

fn translate(hkl: HKL, vk: u32, scan: u32, state: &[u8; 256], flags: u32) -> Typed {
    let mut buf = [0u16; 8];
    // SAFETY: the state has the 256 bytes the call reads, and the buffer's
    // length is passed.
    let len = unsafe {
        ToUnicodeEx(
            vk,
            scan,
            state.as_ptr(),
            buf.as_mut_ptr(),
            buf.len() as i32,
            flags,
            hkl,
        )
    };
    if len < 0 {
        return char::from_u32(buf[0].into()).map_or(Typed::Nothing, Typed::Dead);
    }
    let text = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
    if text.is_empty() || text.chars().any(char::is_control) {
        Typed::Nothing
    } else {
        Typed::Text(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        LoadKeyboardLayoutW, UnloadKeyboardLayout, KLF_NOTELLSHELL,
    };

    /// Prints the fixtures in `fixtures/`:
    /// `cargo test -p vexdesk record_layouts -- --ignored --nocapture`.
    #[test]
    #[ignore = "records fixtures by hand"]
    fn record_layouts() {
        for klid in ["00000407", "0000040C", "0000043A"] {
            let name: Vec<u16> = klid.encode_utf16().chain([0]).collect();
            // SAFETY: a null-terminated KLID.
            let hkl = unsafe { LoadKeyboardLayoutW(name.as_ptr(), KLF_NOTELLSHELL) };
            assert!(!hkl.is_null(), "{klid} does not load");
            println!("== {klid}");
            print!("{}", super::super::generate::tests::record(&dump(hkl)));
            // SAFETY: the handle just loaded.
            unsafe { UnloadKeyboardLayout(hkl) };
        }
    }
}
