//! gliff input commands to Mutter calls, without D-Bus.

use std::collections::BTreeSet;

use anyhow::{bail, Result};
use gnome_ipc::input::{AXIS_FINISH, AXIS_SOURCE_FINGER};
use hypr_input::{Axis, InputCmd};

use crate::active::ActiveLayout;
use crate::keymap::{Mode, ViewerKeys};

/// One RemoteDesktop input call.
#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    Key {
        code: u32,
        pressed: bool,
    },
    /// A key by keysym, from the viewer's layout.
    Keysym {
        sym: u32,
        pressed: bool,
    },
    Button {
        button: u32,
        pressed: bool,
    },
    Motion {
        x: f64,
        y: f64,
    },
    Axis {
        dx: f64,
        dy: f64,
        flags: u32,
    },
    AxisDiscrete {
        axis: u32,
        steps: i32,
    },
    /// Install the viewer's keymap (XKB text) on the seat, Mutter's
    /// `SetKeymap`; keys then go as plain codes.
    InstallKeymap(String),
}

const CAPS_LOCK: u32 = 0xffe5;
const NUM_LOCK: u32 = 0xff7f;

/// A press and release. By symbol, so a server layout that moved the lock to
/// another key still toggles it.
fn tap(sym: u32) -> [Call; 2] {
    [true, false].map(|pressed| Call::Keysym { sym, pressed })
}

/// Tracks held keys and buttons and the pointer's extent.
#[derive(Debug)]
pub struct Translator {
    keys: BTreeSet<u32>,
    /// The viewer's layout, once it has sent one.
    viewer: Option<ViewerKeys>,
    /// Whether the server's Num Lock is on, for a layout that arrives next.
    num_lock: bool,
    /// Whether the server's Caps Lock is on.
    server_caps: bool,
    /// The viewer's Caps Lock, once it has said.
    caps_lock: Option<bool>,
    /// The server's own keymap, once known, and which version of it this is.
    server: Option<String>,
    server_generation: u64,
    /// Which of the server's layouts is in use, when known.
    active: Option<ActiveLayout>,
    buttons: BTreeSet<u32>,
    extent: (u32, u32),
    stopped: bool,
    /// Mutter can take the viewer's keymap (`SetKeymap`): install it and send
    /// key codes, instead of keysyms.
    native: bool,
    /// The keymap installed on the seat, when native.
    installed: Option<String>,
}

impl Translator {
    pub fn new(extent: (u32, u32)) -> Self {
        Self {
            keys: BTreeSet::new(),
            viewer: None,
            num_lock: true,
            server_caps: false,
            caps_lock: None,
            server: None,
            server_generation: 0,
            active: None,
            buttons: BTreeSet::new(),
            extent: (extent.0.max(1), extent.1.max(1)),
            stopped: false,
            native: false,
            installed: None,
        }
    }

    /// Use Mutter's `SetKeymap` for the viewer's layout (`true`), or the
    /// keysym path (`false`). What is installed stays marked until the
    /// caller has reset the seat's keymap ([`Translator::take_installed`]).
    pub fn set_native(&mut self, on: bool) {
        self.native = on;
    }

    pub fn is_native(&self) -> bool {
        self.native
    }

    /// The keymap installed on the seat, if any.
    pub fn installed_keymap(&self) -> Option<&str> {
        self.installed.as_deref()
    }

    /// Forget the installed keymap (the seat was given its own back).
    pub fn take_installed(&mut self) -> Option<String> {
        self.installed.take()
    }

    /// Tell the translator whether the server's Num Lock is on; a viewer
    /// layout that arrives later starts with the keypad in that state.
    pub fn set_num_lock(&mut self, on: bool) {
        self.num_lock = on;
    }

    /// The server's locks as they are now, to know which to toggle.
    pub fn set_server_locks(&mut self, caps: bool, num: bool) {
        self.server_caps = caps;
        self.num_lock = num;
    }

    /// Put the server's Caps Lock where the viewer's keys need it: as the
    /// viewer has it for key codes, off for symbols, which carry it already.
    fn sync_caps(&mut self) -> Vec<Call> {
        let Some(caps) = self.caps_lock else {
            return Vec::new();
        };
        let want = caps && self.key_mode() != Some(Mode::Keysyms);
        if want == self.server_caps {
            return Vec::new();
        }
        self.server_caps = want;
        tap(CAPS_LOCK).to_vec()
    }

    /// The server's keymap is `text` (version `generation`; `None` when not
    /// known). Returns the calls that let go of keys held under the old
    /// way of sending them, if it changes.
    pub fn set_server_keymap(&mut self, generation: u64, text: Option<String>) -> Vec<Call> {
        self.update_server(generation, text, self.active)
    }

    /// The server's layout in use is `active` (`None` when not known).
    #[cfg(test)]
    pub(crate) fn set_active_layout(&mut self, active: Option<ActiveLayout>) -> Vec<Call> {
        self.update_server(self.server_generation, self.server.clone(), active)
    }

    /// The server's keymap and the layout in use, taken together so that keys
    /// are let go only if the way they go changes between the old pair and
    /// the new one, not between half of each.
    pub(crate) fn update_server(
        &mut self,
        generation: u64,
        text: Option<String>,
        active: Option<ActiveLayout>,
    ) -> Vec<Call> {
        if generation == self.server_generation && active == self.active {
            return Vec::new();
        }
        if generation != self.server_generation {
            self.server_generation = generation;
            self.server = text;
        }
        self.active = active;
        let was = self.key_mode();
        let mut calls = match &mut self.viewer {
            Some(v) => v.set_server(self.server.as_deref(), self.active),
            None => Vec::new(),
        };
        if self.key_mode() != was {
            self.read_caps();
            // With key codes the server's followed the viewer's; with
            // symbols it was off.
            self.server_caps = was != Some(Mode::Keysyms) && self.caps_lock == Some(true);
            calls.extend(self.sync_caps());
        }
        calls
    }

    /// The viewer's Caps Lock key may have toggled it since it last said.
    fn read_caps(&mut self) {
        if let (Some(caps), Some(v)) = (&mut self.caps_lock, &self.viewer) {
            *caps = v.caps_lock();
        }
    }

    /// How keys are being sent, when a viewer layout has arrived.
    pub fn key_mode(&self) -> Option<Mode> {
        self.viewer.as_ref().map(ViewerKeys::mode)
    }

    pub fn translate(&mut self, cmd: InputCmd) -> Result<Vec<Call>> {
        if self.stopped {
            bail!("input has been stopped");
        }
        Ok(match cmd {
            InputCmd::Key { code, pressed } if self.viewer.is_some() => {
                let pointer_down = !self.buttons.is_empty();
                self.viewer
                    .as_mut()
                    .map(|v| v.key(code, pressed, pointer_down))
                    .unwrap_or_default()
            }
            InputCmd::Key { code, pressed } => {
                if pressed {
                    self.keys.insert(code);
                } else {
                    self.keys.remove(&code);
                }
                vec![Call::Key { code, pressed }]
            }
            InputCmd::Button { button, pressed } => {
                let mut calls = Vec::new();
                if pressed {
                    self.buttons.insert(button);
                    // Shift+click needs the Shift the viewer holds.
                    if let Some(v) = &mut self.viewer {
                        calls.extend(v.before_pointer());
                    }
                } else {
                    self.buttons.remove(&button);
                }
                calls.push(Call::Button { button, pressed });
                calls
            }
            InputCmd::Motion { x, y } => {
                let (w, h) = self.extent;
                vec![Call::Motion {
                    x: x.clamp(0.0, f64::from(w - 1)),
                    y: y.clamp(0.0, f64::from(h - 1)),
                }]
            }
            InputCmd::Axis {
                axis,
                value,
                discrete,
                stop,
            } => {
                let index = match axis {
                    Axis::Vertical => 0,
                    Axis::Horizontal => 1,
                };
                if stop {
                    vec![Call::Axis {
                        dx: 0.0,
                        dy: 0.0,
                        flags: AXIS_FINISH | AXIS_SOURCE_FINGER,
                    }]
                } else {
                    // Shift+scroll needs the Shift the viewer holds.
                    let mut calls = match &mut self.viewer {
                        Some(v) => v.before_pointer(),
                        None => Vec::new(),
                    };
                    if let Some(steps) = discrete {
                        calls.push(Call::AxisDiscrete { axis: index, steps });
                    } else {
                        let (dx, dy) = match axis {
                            Axis::Vertical => (0.0, value),
                            Axis::Horizontal => (value, 0.0),
                        };
                        calls.push(Call::Axis {
                            dx,
                            dy,
                            flags: AXIS_SOURCE_FINGER,
                        });
                    }
                    calls
                }
            }
            InputCmd::SetExtent { width, height } => {
                self.extent = (width.max(1), height.max(1));
                Vec::new()
            }
            InputCmd::ReleaseAll => self.release_all(),
            // Like the Hyprland input: let go of everything, then take no more.
            InputCmd::Stop => {
                self.stopped = true;
                self.release_all()
            }
            // Keys held under the old layout are let go first, then the new
            // layout takes over from a clean state.
            InputCmd::SetKeymap(text) if self.native => {
                if self.installed.as_deref() == Some(text.as_str()) {
                    return Ok(Vec::new());
                }
                let mut calls = self.release_keys();
                self.installed = Some(text.clone());
                calls.push(Call::InstallKeymap(text));
                calls
            }
            InputCmd::SetKeymap(text) => {
                if self.viewer.as_ref().is_some_and(|v| v.text() == text) {
                    return Ok(Vec::new());
                }
                self.read_caps();
                let mut next =
                    ViewerKeys::new(&text, self.num_lock, self.server.as_deref(), self.active)?;
                if let Some(caps) = self.caps_lock {
                    next.set_locks(caps, self.num_lock);
                }
                let mut calls = self.release_keys();
                self.viewer = Some(next);
                calls.extend(self.sync_caps());
                calls
            }
            InputCmd::SetLocks { caps, num } => {
                self.caps_lock = Some(caps);
                if let Some(v) = &mut self.viewer {
                    v.set_locks(caps, num);
                }
                let mut calls = self.sync_caps();
                if num != self.num_lock {
                    self.num_lock = num;
                    calls.extend(tap(NUM_LOCK));
                }
                calls
            }
        })
    }
}

impl Translator {
    /// Let go of every held key, whether it went as a code or as a keysym.
    fn release_keys(&mut self) -> Vec<Call> {
        let mut calls: Vec<Call> = std::mem::take(&mut self.keys)
            .into_iter()
            .map(|code| Call::Key {
                code,
                pressed: false,
            })
            .collect();
        if let Some(viewer) = &mut self.viewer {
            calls.extend(viewer.release_all());
        }
        calls
    }

    fn release_all(&mut self) -> Vec<Call> {
        let mut calls = self.release_keys();
        calls.extend(
            std::mem::take(&mut self.buttons)
                .into_iter()
                .map(|button| Call::Button {
                    button,
                    pressed: false,
                }),
        );
        calls
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t() -> Translator {
        Translator::new((1920, 1080))
    }

    #[test]
    fn with_native_keymaps_the_viewers_layout_is_installed_and_keys_stay_codes() {
        let mut t = t();
        t.set_native(true);
        // A server layout that differs from the viewer's changes nothing.
        t.set_server_keymap(1, Some(layout("us")));
        let de = layout("de");
        let calls = t.translate(InputCmd::SetKeymap(de.clone())).unwrap();
        assert_eq!(calls, [Call::InstallKeymap(de.clone())]);
        assert_eq!(t.installed_keymap(), Some(de.as_str()));
        assert_eq!(t.key_mode(), None);
        // The same layout again installs nothing.
        assert!(t.translate(InputCmd::SetKeymap(de)).unwrap().is_empty());
        // Keys go as plain codes.
        assert_eq!(
            t.translate(InputCmd::Key {
                code: 21,
                pressed: true
            })
            .unwrap(),
            [Call::Key {
                code: 21,
                pressed: true
            }]
        );
    }

    #[test]
    fn a_new_native_keymap_lets_go_of_held_keys_first() {
        let mut t = t();
        t.set_native(true);
        t.translate(InputCmd::SetKeymap(layout("de"))).unwrap();
        t.translate(InputCmd::Key {
            code: 30,
            pressed: true,
        })
        .unwrap();
        let fr = layout("fr");
        let calls = t.translate(InputCmd::SetKeymap(fr.clone())).unwrap();
        assert_eq!(
            calls,
            [
                Call::Key {
                    code: 30,
                    pressed: false
                },
                Call::InstallKeymap(fr)
            ]
        );
    }

    #[test]
    fn without_native_the_keysym_path_is_unchanged() {
        let mut t = t();
        t.set_server_keymap(1, Some(layout("us")));
        let calls = t.translate(InputCmd::SetKeymap(layout("de"))).unwrap();
        assert!(calls.iter().all(|c| !matches!(c, Call::InstallKeymap(_))));
        assert_eq!(t.key_mode(), Some(Mode::Keysyms));
        assert_eq!(t.installed_keymap(), None);
    }

    #[test]
    fn giving_up_native_falls_back_to_keysyms_for_the_same_layout() {
        let mut t = t();
        t.set_server_keymap(1, Some(layout("us")));
        t.set_native(true);
        let de = layout("de");
        t.translate(InputCmd::SetKeymap(de.clone())).unwrap();
        t.set_native(false);
        // The seat still holds the refused layout's predecessor until reset.
        assert_eq!(t.installed_keymap(), Some(de.as_str()));
        t.take_installed();
        t.translate(InputCmd::SetKeymap(de)).unwrap();
        assert_eq!(t.key_mode(), Some(Mode::Keysyms));
    }

    #[test]
    fn keys_and_buttons_pass_through() {
        let mut t = t();
        assert_eq!(
            t.translate(InputCmd::Key {
                code: 30,
                pressed: true
            })
            .unwrap(),
            [Call::Key {
                code: 30,
                pressed: true
            }]
        );
        assert_eq!(
            t.translate(InputCmd::Button {
                button: 0x110,
                pressed: true
            })
            .unwrap(),
            [Call::Button {
                button: 0x110,
                pressed: true
            }]
        );
    }

    #[test]
    fn release_all_lets_go_of_what_is_held_once() {
        let mut t = t();
        t.translate(InputCmd::Key {
            code: 42,
            pressed: true,
        })
        .unwrap();
        t.translate(InputCmd::Key {
            code: 30,
            pressed: true,
        })
        .unwrap();
        t.translate(InputCmd::Key {
            code: 30,
            pressed: false,
        })
        .unwrap();
        t.translate(InputCmd::Button {
            button: 0x110,
            pressed: true,
        })
        .unwrap();
        assert_eq!(
            t.translate(InputCmd::ReleaseAll).unwrap(),
            [
                Call::Key {
                    code: 42,
                    pressed: false
                },
                Call::Button {
                    button: 0x110,
                    pressed: false
                },
            ]
        );
        assert!(t.translate(InputCmd::ReleaseAll).unwrap().is_empty());
    }

    #[test]
    fn stop_releases_what_is_held_and_refuses_more_input() {
        let mut t = t();
        t.translate(InputCmd::Key {
            code: 42,
            pressed: true,
        })
        .unwrap();
        t.translate(InputCmd::Button {
            button: 0x110,
            pressed: true,
        })
        .unwrap();
        assert_eq!(
            t.translate(InputCmd::Stop).unwrap(),
            [
                Call::Key {
                    code: 42,
                    pressed: false
                },
                Call::Button {
                    button: 0x110,
                    pressed: false
                },
            ]
        );
        assert!(t
            .translate(InputCmd::Key {
                code: 30,
                pressed: true
            })
            .is_err());
        assert!(t.translate(InputCmd::Motion { x: 1.0, y: 1.0 }).is_err());
    }

    #[test]
    fn motion_is_clamped_to_the_extent_and_follows_resizes() {
        let mut t = t();
        assert_eq!(
            t.translate(InputCmd::Motion { x: -5.0, y: 5000.0 })
                .unwrap(),
            [Call::Motion { x: 0.0, y: 1079.0 }]
        );
        t.translate(InputCmd::SetExtent {
            width: 800,
            height: 600,
        })
        .unwrap();
        assert_eq!(
            t.translate(InputCmd::Motion { x: 900.5, y: 10.25 })
                .unwrap(),
            [Call::Motion { x: 799.0, y: 10.25 }]
        );
    }

    #[test]
    fn wheel_steps_are_discrete_on_the_right_axis() {
        let mut t = t();
        let wheel = |axis, steps| InputCmd::Axis {
            axis,
            value: 15.0,
            discrete: Some(steps),
            stop: false,
        };
        assert_eq!(
            t.translate(wheel(Axis::Vertical, 2)).unwrap(),
            [Call::AxisDiscrete { axis: 0, steps: 2 }]
        );
        assert_eq!(
            t.translate(wheel(Axis::Horizontal, -1)).unwrap(),
            [Call::AxisDiscrete { axis: 1, steps: -1 }]
        );
    }

    #[test]
    fn smooth_scrolling_uses_the_value_and_stop_finishes_it() {
        let mut t = t();
        assert_eq!(
            t.translate(InputCmd::Axis {
                axis: Axis::Vertical,
                value: 4.5,
                discrete: None,
                stop: false
            })
            .unwrap(),
            [Call::Axis {
                dx: 0.0,
                dy: 4.5,
                flags: AXIS_SOURCE_FINGER
            }]
        );
        assert_eq!(
            t.translate(InputCmd::Axis {
                axis: Axis::Horizontal,
                value: -2.0,
                discrete: None,
                stop: false
            })
            .unwrap(),
            [Call::Axis {
                dx: -2.0,
                dy: 0.0,
                flags: AXIS_SOURCE_FINGER
            }]
        );
        assert_eq!(
            t.translate(InputCmd::Axis {
                axis: Axis::Vertical,
                value: 0.0,
                discrete: None,
                stop: true
            })
            .unwrap(),
            [Call::Axis {
                dx: 0.0,
                dy: 0.0,
                flags: AXIS_FINISH | AXIS_SOURCE_FINGER
            }]
        );
    }

    /// The text of a layout, as the viewer would send it.
    fn layout(name: &str) -> String {
        use xkbcommon::xkb;
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        xkb::Keymap::new_from_names(&ctx, "", "", name, "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)
            .expect("compile")
            .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
    }

    /// A translator for a viewer on `viewer` and a server on `server`.
    fn with_server(viewer: &str, server: &str) -> Translator {
        let mut t = t();
        t.set_server_keymap(1, Some(layout(server)));
        assert!(t
            .translate(InputCmd::SetKeymap(layout(viewer)))
            .unwrap()
            .is_empty());
        t
    }

    /// A viewer on `viewer` and a server on another layout, so keys go as
    /// keysyms.
    fn with(viewer: &str) -> Translator {
        with_server(viewer, if viewer == "us" { "de" } else { "us" })
    }

    fn key(t: &mut Translator, code: u32, pressed: bool) -> Vec<Call> {
        t.translate(InputCmd::Key { code, pressed }).unwrap()
    }

    fn sym(sym: u32, pressed: bool) -> Call {
        Call::Keysym { sym, pressed }
    }

    const KEY_1: u32 = 2;
    const KEY_T: u32 = 20;
    const KEY_LEFTCTRL: u32 = 29;
    const KEY_LEFT: u32 = 105;
    const SHIFT_L: u32 = 0xffe1;
    const KEYSYM_LEFT: u32 = 0xff51;
    const KEYSYM_CONTROL_L: u32 = 0xffe3;
    const KEY_Y: u32 = 21;
    const KEY_Z: u32 = 44;
    const KEY_Q: u32 = 16;
    const KEY_A: u32 = 30;
    const KEY_LEFTSHIFT: u32 = 42;
    const KEY_RIGHTALT: u32 = 100;
    const KEY_CAPSLOCK: u32 = 58;

    #[test]
    fn the_translator_can_move_between_threads() {
        // `Input` is held by the server's session, which needs `Send`.
        fn send<T: Send>() {}
        send::<Translator>();
    }

    #[test]
    fn the_same_layout_on_both_ends_keeps_every_key_a_code() {
        let mut de = with_server("de", "de");
        assert_eq!(de.key_mode(), Some(crate::keymap::Mode::Codes));
        assert_eq!(
            key(&mut de, KEY_Y, true),
            [Call::Key {
                code: KEY_Y,
                pressed: true
            }]
        );
        // Shift, Caps Lock and the keypad are the server's own too.
        for code in [KEY_LEFTSHIFT, KEY_CAPSLOCK, 79] {
            assert_eq!(
                key(&mut de, code, true),
                [Call::Key {
                    code,
                    pressed: true
                }]
            );
        }
        assert_eq!(
            key(&mut de, KEY_Y, false),
            [Call::Key {
                code: KEY_Y,
                pressed: false
            }]
        );
    }

    #[test]
    fn a_different_layout_sends_keysyms_and_an_unknown_server_sends_codes() {
        assert_eq!(
            with_server("de", "us").key_mode(),
            Some(crate::keymap::Mode::Keysyms)
        );
        let mut t = t();
        t.translate(InputCmd::SetKeymap(layout("de"))).unwrap();
        assert_eq!(t.key_mode(), Some(crate::keymap::Mode::Codes));
        assert_eq!(
            key(&mut t, KEY_Y, true),
            [Call::Key {
                code: KEY_Y,
                pressed: true
            }]
        );
        // The server's layout arrives: keys held as codes are let go, and
        // the key's own release then sends nothing.
        let calls = t.set_server_keymap(1, Some(layout("us")));
        assert_eq!(
            calls,
            [Call::Key {
                code: KEY_Y,
                pressed: false
            }]
        );
        assert_eq!(t.key_mode(), Some(crate::keymap::Mode::Keysyms));
        assert!(key(&mut t, KEY_Y, false).is_empty());
        assert_eq!(key(&mut t, KEY_Y, true), [sym(0x7a, true)]);
        // The same version again is no change.
        assert!(t.set_server_keymap(1, Some(layout("de"))).is_empty());
        assert_eq!(t.key_mode(), Some(crate::keymap::Mode::Keysyms));
    }

    #[test]
    fn a_shift_that_went_to_the_server_does_not_shift_the_next_character() {
        // French: hold Shift, tap Left (Shift reaches the server), then tap
        // 1 with Shift still held: it is "1", so the server's Shift must be up.
        let mut fr = with("fr");
        key(&mut fr, KEY_LEFTSHIFT, true);
        assert_eq!(
            key(&mut fr, KEY_LEFT, true),
            [sym(SHIFT_L, true), sym(KEYSYM_LEFT, true)]
        );
        key(&mut fr, KEY_LEFT, false);
        assert_eq!(
            key(&mut fr, KEY_1, true),
            [sym(SHIFT_L, false), sym(0x31, true)]
        );
        key(&mut fr, KEY_1, false);
        // And Left needs it again.
        assert_eq!(
            key(&mut fr, KEY_LEFT, true),
            [sym(SHIFT_L, true), sym(KEYSYM_LEFT, true)]
        );
    }

    #[test]
    fn only_one_character_key_is_down_on_the_server_at_a_time() {
        // Shift+Y, Shift up, then A while Y is still down: the server lets
        // go of Z (and the Shift Mutter made for it) before it presses a.
        let mut de = with("de");
        key(&mut de, KEY_LEFTSHIFT, true);
        assert_eq!(key(&mut de, KEY_Y, true), [sym(0x5a, true)]);
        key(&mut de, KEY_LEFTSHIFT, false);
        assert_eq!(
            key(&mut de, KEY_A, true),
            [sym(0x5a, false), sym(0x61, true)]
        );
        assert!(key(&mut de, KEY_Y, false).is_empty(), "already let go");
        assert_eq!(key(&mut de, KEY_A, false), [sym(0x61, false)]);
        // A repeating key is not "another" key.
        assert_eq!(key(&mut de, KEY_A, true), [sym(0x61, true)]);
        assert_eq!(key(&mut de, KEY_A, true), [sym(0x61, true)]);
    }

    #[test]
    fn a_held_shift_reaches_the_server_for_the_wheel_and_for_a_press_during_a_drag() {
        let mut us = with("us");
        key(&mut us, KEY_LEFTSHIFT, true);
        let calls = us
            .translate(InputCmd::Axis {
                axis: Axis::Horizontal,
                value: 10.0,
                discrete: Some(1),
                stop: false,
            })
            .unwrap();
        assert_eq!(
            calls,
            [sym(SHIFT_L, true), Call::AxisDiscrete { axis: 1, steps: 1 }]
        );
        key(&mut us, KEY_LEFTSHIFT, false);
        // Button down first, Shift pressed during the drag: it goes at once.
        us.translate(InputCmd::Button {
            button: 0x110,
            pressed: true,
        })
        .unwrap();
        assert_eq!(
            key(&mut us, KEY_LEFTSHIFT, true),
            [sym(SHIFT_L, true)],
            "Shift pressed with a button held"
        );
        assert_eq!(key(&mut us, KEY_LEFTSHIFT, false), [sym(SHIFT_L, false)]);
    }

    #[test]
    fn a_key_pressed_twice_is_released_once() {
        let mut us = with("us");
        key(&mut us, KEY_LEFTSHIFT, true);
        key(&mut us, KEY_LEFTSHIFT, true);
        key(&mut us, KEY_LEFTSHIFT, false);
        // The viewer's Shift is up; the letter after it is lower case.
        assert_eq!(key(&mut us, KEY_A, true), [sym(0x61, true)]);
    }

    #[test]
    fn layouts_are_compared_key_by_key_on_every_level() {
        let keymap = |name: &str| {
            use xkbcommon::xkb;
            let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
            xkb::Keymap::new_from_string(
                &ctx,
                layout(name),
                xkb::KEYMAP_FORMAT_TEXT_V1,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
            .expect("compile")
        };
        assert!(crate::keymap::same_layout_for_tests(
            &keymap("us"),
            &keymap("us")
        ));
        assert!(!crate::keymap::same_layout_for_tests(
            &keymap("us"),
            &keymap("de")
        ));
        assert!(!crate::keymap::same_layout_for_tests(
            &keymap("de"),
            &keymap("fr")
        ));
    }

    #[test]
    fn layouts_that_differ_only_in_function_and_vendor_keys_are_the_same() {
        // Seen on hardware: the same `us` layout read by two machines with
        // different xkeyboard-config versions differed in F23 and five vendor
        // keys, and the viewer's layout was taken for another one.
        use xkbcommon::xkb;
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let compile = |text: String| {
            xkb::Keymap::new_from_string(
                &ctx,
                text,
                xkb::KEYMAP_FORMAT_TEXT_V1,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
            .expect("compile")
        };
        // A layout with one more definition at the end of the symbols (a
        // later definition of a key wins).
        let with_key = |name: &str, definition: &str| {
            let text = layout(name);
            let at = text.find("xkb_symbols").expect("symbols");
            let close = at + text[at..].find("\n};").expect("close") + 1;
            compile(format!(
                "{}\t{definition}\n{}",
                &text[..close],
                &text[close..]
            ))
        };
        let with_options = |name: &str, options: &str| {
            xkb::Keymap::new_from_names(
                &ctx,
                "",
                "",
                name,
                "",
                Some(options.to_owned()),
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
            .expect("compile")
        };
        let us = compile(layout("us"));
        let fr = compile(layout("fr"));
        let same = crate::keymap::same_layout_for_tests;
        assert!(same(
            &us,
            &with_key("us", "key <FK23> { [ XF86Tools, XF86Assistant ] };")
        ));
        // Where one database has a vendor key and the other none.
        assert!(same(&us, &with_key("us", "key <I602> { [ XF86Tools ] };")));
        // Keys that type, or change what is typed, still count: a letter, a
        // dead key (it makes a different character), Compose, a modifier.
        assert!(!same(&us, &with_key("us", "key <AC01> { [ b, B ] };")));
        assert!(!same(
            &fr,
            &with_key("fr", "key <AD11> { [ dead_acute, dead_diaeresis ] };")
        ));
        // An F key of the main block remapped is a difference.
        assert!(!same(&us, &with_key("us", "key <FK01> { [ F2 ] };")));
        assert!(!same(&us, &with_options("us", "compose:menu")));
        assert!(!same(&us, &with_options("us", "ctrl:swapcaps")));
    }

    #[test]
    fn without_a_viewer_layout_keys_go_as_codes() {
        assert_eq!(
            key(&mut t(), KEY_A, true),
            [Call::Key {
                code: KEY_A,
                pressed: true
            }]
        );
    }

    #[test]
    fn a_viewer_layout_turns_key_codes_into_the_characters_it_makes() {
        // The key that is Y on a US keyboard is Z on a German one, and on a
        // French one the first letter key is A.
        let mut de = with("de");
        assert_eq!(key(&mut de, KEY_Y, true), [sym(0x7a, true)]);
        assert_eq!(key(&mut de, KEY_Y, false), [sym(0x7a, false)]);
        assert_eq!(key(&mut de, KEY_Z, true), [sym(0x79, true)]);
        let mut fr = with("fr");
        assert_eq!(key(&mut fr, KEY_Q, true), [sym(0x61, true)]);
        let mut us = with("us");
        assert_eq!(key(&mut us, KEY_A, true), [sym(0x61, true)]);
    }

    #[test]
    fn shift_and_altgr_choose_the_character_and_are_not_sent() {
        let mut de = with("de");
        assert!(key(&mut de, KEY_LEFTSHIFT, true).is_empty());
        assert_eq!(key(&mut de, KEY_Y, true), [sym(0x5a, true)], "Z");
        assert_eq!(key(&mut de, KEY_Y, false), [sym(0x5a, false)]);
        assert!(key(&mut de, KEY_LEFTSHIFT, false).is_empty());
        // AltGr+Q is @ on a German layout.
        assert!(key(&mut de, KEY_RIGHTALT, true).is_empty());
        assert_eq!(key(&mut de, KEY_Q, true), [sym(0x40, true)], "@");
    }

    #[test]
    fn a_shifted_digit_that_is_a_digit_on_this_layout_is_not_shifted_twice() {
        // French Shift+1 is "1": a Shift on the server would make it "!".
        let mut fr = with("fr");
        assert!(key(&mut fr, KEY_LEFTSHIFT, true).is_empty());
        assert_eq!(key(&mut fr, KEY_1, true), [sym(0x31, true)]);
    }

    #[test]
    fn shift_reaches_the_server_for_a_key_that_is_not_a_character() {
        let mut us = with("us");
        assert!(key(&mut us, KEY_LEFTSHIFT, true).is_empty());
        // Shift+Left selects: the server needs the Shift, once.
        assert_eq!(
            key(&mut us, KEY_LEFT, true),
            [sym(SHIFT_L, true), sym(KEYSYM_LEFT, true)]
        );
        assert_eq!(key(&mut us, KEY_LEFT, false), [sym(KEYSYM_LEFT, false)]);
        assert_eq!(key(&mut us, KEY_LEFT, true), [sym(KEYSYM_LEFT, true)]);
        key(&mut us, KEY_LEFT, false);
        // And it lets go when the viewer does.
        assert_eq!(key(&mut us, KEY_LEFTSHIFT, false), [sym(SHIFT_L, false)]);
        // A Shift that never reached the server sends no release.
        key(&mut us, KEY_LEFTSHIFT, true);
        assert!(key(&mut us, KEY_LEFTSHIFT, false).is_empty());
    }

    #[test]
    fn control_goes_as_itself_and_does_not_drag_a_held_shift_along() {
        let mut us = with("us");
        assert!(key(&mut us, KEY_LEFTSHIFT, true).is_empty());
        assert_eq!(
            key(&mut us, KEY_LEFTCTRL, true),
            [sym(KEYSYM_CONTROL_L, true)]
        );
        // Ctrl+Shift+T: a character, so Mutter adds the Shift it needs.
        assert_eq!(key(&mut us, KEY_T, true), [sym(0x54, true)]);
    }

    #[test]
    fn a_held_shift_reaches_the_server_for_a_click() {
        let mut us = with("us");
        key(&mut us, KEY_LEFTSHIFT, true);
        let calls = us
            .translate(InputCmd::Button {
                button: 0x110,
                pressed: true,
            })
            .unwrap();
        assert_eq!(
            calls,
            [
                sym(SHIFT_L, true),
                Call::Button {
                    button: 0x110,
                    pressed: true
                }
            ]
        );
        // Only once.
        let again = us
            .translate(InputCmd::Button {
                button: 0x111,
                pressed: true,
            })
            .unwrap();
        assert_eq!(again.len(), 1);
    }

    #[test]
    fn a_release_matches_its_press_even_when_the_modifiers_changed_between() {
        let mut de = with("de");
        key(&mut de, KEY_LEFTSHIFT, true);
        assert_eq!(key(&mut de, KEY_Y, true), [sym(0x5a, true)]);
        key(&mut de, KEY_LEFTSHIFT, false);
        // Shift is up, but the key was pressed as Z.
        assert_eq!(key(&mut de, KEY_Y, false), [sym(0x5a, false)]);
    }

    #[test]
    fn a_repeating_key_keeps_its_symbol() {
        let mut de = with("de");
        assert_eq!(key(&mut de, KEY_Y, true), [sym(0x7a, true)]);
        assert_eq!(key(&mut de, KEY_Y, true), [sym(0x7a, true)]);
        assert_eq!(key(&mut de, KEY_Y, false), [sym(0x7a, false)]);
    }

    #[test]
    fn the_keypad_types_digits_while_the_server_has_num_lock_on() {
        const KEY_KP1: u32 = 79;
        // Num Lock on: the keypad's 1 is the plain character 1 (Mutter would
        // make KP_1 a shifted key, which Num Lock turns into End).
        let mut on = t();
        on.set_server_keymap(1, Some(layout("de")));
        on.set_num_lock(true);
        on.translate(InputCmd::SetKeymap(layout("us"))).unwrap();
        assert_eq!(key(&mut on, KEY_KP1, true), [sym(0x31, true)], "1");
        let mut off = t();
        off.set_server_keymap(1, Some(layout("de")));
        off.set_num_lock(false);
        off.translate(InputCmd::SetKeymap(layout("us"))).unwrap();
        assert_eq!(key(&mut off, KEY_KP1, true), [sym(0xff57, true)], "End");
        // The viewer's own Num Lock key toggles it, and is not sent.
        let mut us = with("us");
        assert!(key(&mut us, 69, true).is_empty());
        key(&mut us, 69, false);
        assert_eq!(key(&mut us, KEY_KP1, true), [sym(0xff57, true)], "now off");
        // A release_all keeps the starting state.
        us.translate(InputCmd::ReleaseAll).unwrap();
        assert_eq!(key(&mut us, KEY_KP1, true), [sym(0x31, true)], "back on");
    }

    #[test]
    fn caps_lock_acts_on_the_letters_here_and_is_not_sent() {
        let mut us = with("us");
        assert!(key(&mut us, KEY_CAPSLOCK, true).is_empty());
        assert!(key(&mut us, KEY_CAPSLOCK, false).is_empty());
        assert_eq!(key(&mut us, KEY_A, true), [sym(0x41, true)], "A");
        key(&mut us, KEY_A, false);
        key(&mut us, KEY_CAPSLOCK, true);
        key(&mut us, KEY_CAPSLOCK, false);
        assert_eq!(key(&mut us, KEY_A, true), [sym(0x61, true)], "a again");
    }

    #[test]
    fn a_key_the_layout_has_no_symbol_for_goes_as_its_code() {
        let mut us = with("us");
        assert_eq!(
            key(&mut us, 250, true),
            [Call::Key {
                code: 250,
                pressed: true
            }]
        );
        assert_eq!(
            key(&mut us, 250, false),
            [Call::Key {
                code: 250,
                pressed: false
            }]
        );
    }

    #[test]
    fn a_new_layout_lets_go_of_what_the_old_one_held() {
        let mut t = t();
        t.set_server_keymap(1, Some(layout("us")));
        key(&mut t, 29, true); // a code, before any layout
        let calls = t.translate(InputCmd::SetKeymap(layout("de"))).unwrap();
        assert_eq!(
            calls,
            [Call::Key {
                code: 29,
                pressed: false
            }]
        );
        key(&mut t, KEY_Y, true);
        let calls = t.translate(InputCmd::SetKeymap(layout("fr"))).unwrap();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0], sym(0x7a, false));
        // The key still down on the viewer is let go later and sends nothing.
        assert!(key(&mut t, KEY_Y, false).is_empty());
        // The same layout again changes nothing.
        let same = layout("fr");
        assert!(t.translate(InputCmd::SetKeymap(same)).unwrap().is_empty());
    }

    #[test]
    fn release_all_and_stop_let_go_of_keysyms_too() {
        let mut de = with("de");
        key(&mut de, KEY_LEFTCTRL, true);
        key(&mut de, KEY_LEFTSHIFT, true);
        key(&mut de, KEY_Y, true);
        // Left lets go of Z and takes the viewer's Shift to the server.
        let left = key(&mut de, KEY_LEFT, true);
        assert!(left.contains(&sym(0x5a, false)), "{left:?}");
        let calls = de.translate(InputCmd::ReleaseAll).unwrap();
        assert!(calls.contains(&sym(KEYSYM_CONTROL_L, false)));
        assert!(calls.contains(&sym(KEYSYM_LEFT, false)));
        assert!(calls.contains(&sym(SHIFT_L, false)), "{calls:?}");
        assert!(de.translate(InputCmd::ReleaseAll).unwrap().is_empty());
        // After a release the viewer's Shift is gone from its state too.
        assert_eq!(key(&mut de, KEY_Y, true), [sym(0x7a, true)]);
        let calls = de.translate(InputCmd::Stop).unwrap();
        assert_eq!(calls, [sym(0x7a, false)]);
    }

    #[test]
    fn keypad_navigation_is_plain_navigation_whatever_the_servers_num_lock() {
        // KP_Left would be Left only with the server's Num Lock off.
        let mut us = with("us");
        key(&mut us, 69, true); // the viewer's Num Lock: off
        key(&mut us, 69, false);
        assert_eq!(key(&mut us, 75, true), [sym(0xff51, true)], "Left");
        assert_eq!(key(&mut us, 83, true), [sym(0xffff, true)], "Delete");
        assert_eq!(key(&mut us, 96, true), [sym(0xff0d, true)], "KP_Enter");
    }

    #[test]
    fn a_held_character_is_let_go_before_a_key_that_is_not_one_or_a_pointer_event() {
        // Mutter's Shift for Z stays down while the key does: Left or a click
        // right then would be Shift+Left, a selection.
        let mut de = with("de");
        key(&mut de, KEY_LEFTSHIFT, true);
        assert_eq!(key(&mut de, KEY_Y, true), [sym(0x5a, true)]);
        key(&mut de, KEY_LEFTSHIFT, false);
        assert_eq!(
            key(&mut de, KEY_LEFT, true),
            [sym(0x5a, false), sym(KEYSYM_LEFT, true)]
        );
        assert!(key(&mut de, KEY_Y, false).is_empty(), "already let go");
        key(&mut de, KEY_LEFT, false);
        // The same before a button.
        key(&mut de, KEY_A, true);
        assert_eq!(
            de.translate(InputCmd::Button {
                button: 0x110,
                pressed: true
            })
            .unwrap(),
            [
                sym(0x61, false),
                Call::Button {
                    button: 0x110,
                    pressed: true
                }
            ]
        );
    }

    #[test]
    fn shift_tab_is_tab_with_our_shift_and_leaves_nothing_behind() {
        // ISO_Left_Tab would get a Shift from Mutter that outlives ours.
        const KEY_TAB: u32 = 15;
        let mut us = with("us");
        key(&mut us, KEY_LEFTSHIFT, true);
        assert_eq!(
            key(&mut us, KEY_TAB, true),
            [sym(SHIFT_L, true), sym(0xff09, true)]
        );
        key(&mut us, KEY_LEFTSHIFT, false);
        // Tab is still down; the next character first lets go of nothing
        // Mutter shifted for it.
        let a = key(&mut us, KEY_A, true);
        assert_eq!(a.last(), Some(&sym(0x61, true)));
        assert!(!a.contains(&sym(0xff09, true)));
    }

    #[test]
    fn a_held_dead_key_is_let_go_before_the_next_character() {
        // US International: Shift+apostrophe is dead_diaeresis; on a French
        // server it sits on the shifted level, so Mutter's Shift for it must
        // not reach the next letter.
        const KEY_APOSTROPHE: u32 = 40;
        let mut t = with_server("us(intl)", "fr");
        key(&mut t, KEY_LEFTSHIFT, true);
        let dead = key(&mut t, KEY_APOSTROPHE, true);
        assert_eq!(dead, [sym(0xfe57, true)], "dead_diaeresis");
        key(&mut t, KEY_LEFTSHIFT, false);
        assert_eq!(
            key(&mut t, KEY_A, true),
            [sym(0xfe57, false), sym(0x61, true)]
        );
        assert!(key(&mut t, KEY_APOSTROPHE, false).is_empty());
    }

    #[test]
    fn a_server_with_several_layouts_keeps_key_codes_for_a_viewer_layout_it_has() {
        // Which layout is active there is not known, so a viewer on any of
        // them keeps key codes.
        for viewer in ["us", "de"] {
            let mut t = t();
            t.set_server_keymap(1, Some(layout("us,de")));
            t.translate(InputCmd::SetKeymap(layout(viewer))).unwrap();
            assert_eq!(t.key_mode(), Some(crate::KeyMode::Codes), "{viewer}");
            assert_eq!(
                key(&mut t, KEY_A, true),
                [Call::Key {
                    code: KEY_A,
                    pressed: true
                }]
            );
        }
    }

    #[test]
    fn a_viewer_layout_the_server_does_not_have_sends_symbols_whatever_is_active() {
        let mut t = t();
        t.set_server_keymap(1, Some(layout("us,de")));
        t.translate(InputCmd::SetKeymap(layout("fr"))).unwrap();
        assert_eq!(t.key_mode(), Some(crate::KeyMode::Keysyms));
        // The key at the position of A on a French keyboard types q.
        assert_eq!(key(&mut t, KEY_A, true), [sym(0x71, true)]);
    }

    fn active(group: u32, of: u32) -> Option<ActiveLayout> {
        Some(ActiveLayout { group, of })
    }

    #[test]
    fn a_viewer_on_the_servers_other_layout_sends_symbols_while_that_is_not_in_use() {
        // Server us+de. The viewer's layout is the one in use: key codes. It
        // is the other one: symbols, which Mutter finds in the layout in use.
        for (viewer, group, mode) in [
            ("us", 0, crate::KeyMode::Codes),
            ("de", 0, crate::KeyMode::Keysyms),
            ("us", 1, crate::KeyMode::Keysyms),
            ("de", 1, crate::KeyMode::Codes),
        ] {
            let mut t = t();
            t.set_server_keymap(1, Some(layout("us,de")));
            t.set_active_layout(active(group, 2));
            t.translate(InputCmd::SetKeymap(layout(viewer))).unwrap();
            assert_eq!(
                t.key_mode(),
                Some(mode),
                "{viewer} with group {group} in use"
            );
        }
        // A German viewer's Z key, pressed where a US keyboard has Y, is `z`
        // as a symbol (as code 21 it would type `y` on the us layout).
        let mut t = t();
        t.set_server_keymap(1, Some(layout("us,de")));
        t.set_active_layout(active(0, 2));
        t.translate(InputCmd::SetKeymap(layout("de"))).unwrap();
        assert_eq!(key(&mut t, KEY_Y, true), [sym(0x7a, true)]);
    }

    #[test]
    fn a_layout_in_use_that_does_not_fit_the_keymap_is_ignored() {
        // Three sources against a two-layout keymap, or a group past the end:
        // the old rule (any of the server's layouts) stands.
        for bad in [active(0, 3), active(2, 2)] {
            let mut t = t();
            t.set_server_keymap(1, Some(layout("us,de")));
            t.set_active_layout(bad);
            t.translate(InputCmd::SetKeymap(layout("de"))).unwrap();
            assert_eq!(t.key_mode(), Some(crate::KeyMode::Codes), "{bad:?}");
        }
    }

    #[test]
    fn switching_the_layout_in_use_lets_go_of_held_keys_and_changes_how_keys_go() {
        let mut t = t();
        t.set_server_keymap(1, Some(layout("us,de")));
        t.set_active_layout(active(1, 2));
        t.translate(InputCmd::SetKeymap(layout("de"))).unwrap();
        assert_eq!(t.key_mode(), Some(crate::KeyMode::Codes));
        assert_eq!(
            key(&mut t, KEY_A, true),
            [Call::Key {
                code: KEY_A,
                pressed: true
            }]
        );
        // Super+Space on the viewer: the server's layout in use is now us.
        let calls = t.set_active_layout(active(0, 2));
        assert_eq!(
            calls,
            [Call::Key {
                code: KEY_A,
                pressed: false
            }]
        );
        assert_eq!(t.key_mode(), Some(crate::KeyMode::Keysyms));
        // The same value again changes nothing.
        assert!(t.set_active_layout(active(0, 2)).is_empty());
        // And back.
        t.set_active_layout(active(1, 2));
        assert_eq!(t.key_mode(), Some(crate::KeyMode::Codes));
    }

    #[test]
    fn a_new_keymap_and_its_layout_in_use_arrive_together() {
        // Old: us,de with de (group 1) in use. New: de,us with de (now group
        // 0) in use. A German viewer's keys go as codes before and after;
        // taking the new keymap with the old group would pass through
        // keysyms and let go of the key held.
        let mut t = t();
        t.set_server_keymap(1, Some(layout("us,de")));
        t.set_active_layout(active(1, 2));
        t.translate(InputCmd::SetKeymap(layout("de"))).unwrap();
        assert_eq!(t.key_mode(), Some(crate::KeyMode::Codes));
        key(&mut t, KEY_A, true);
        let calls = t.update_server(2, Some(layout("de,us")), active(0, 2));
        assert!(calls.is_empty(), "{calls:?}");
        assert_eq!(t.key_mode(), Some(crate::KeyMode::Codes));
        // Half of the change, the new keymap with the old group (1 is `us`
        // there), is what the pair avoids: it would let go of the key.
        let mut half = t_with_de_in_us_de();
        let calls = half.set_server_keymap(2, Some(layout("de,us")));
        assert_eq!(
            calls,
            [Call::Key {
                code: KEY_A,
                pressed: false
            }]
        );
    }

    /// A German viewer on a `us,de` server with `de` (group 1) in use, `a`
    /// held.
    fn t_with_de_in_us_de() -> Translator {
        let mut t = t();
        t.set_server_keymap(1, Some(layout("us,de")));
        t.set_active_layout(active(1, 2));
        t.translate(InputCmd::SetKeymap(layout("de"))).unwrap();
        key(&mut t, KEY_A, true);
        t
    }

    #[test]
    fn a_keymap_that_does_not_compile_is_an_error_not_silently_ignored() {
        let err = t()
            .translate(InputCmd::SetKeymap("xkb_keymap {}".into()))
            .unwrap_err();
        assert!(err.to_string().contains("keymap"));
    }

    const CAPS: u32 = 0xffe5;
    const NUM: u32 = 0xff7f;

    fn tap(s: u32) -> [Call; 2] {
        [sym(s, true), sym(s, false)]
    }

    fn locks(t: &mut Translator, server: (bool, bool), caps: bool, num: bool) -> Vec<Call> {
        t.set_server_locks(server.0, server.1);
        t.translate(InputCmd::SetLocks { caps, num }).unwrap()
    }

    #[test]
    fn locks_that_differ_from_the_servers_are_toggled_there() {
        let mut t = Translator::new((100, 100));
        assert!(locks(&mut t, (false, true), false, true).is_empty());
        assert_eq!(locks(&mut t, (false, true), true, true), tap(CAPS));
        assert_eq!(locks(&mut t, (false, true), false, false), tap(NUM));
        assert_eq!(
            locks(&mut t, (true, false), false, true),
            [tap(CAPS), tap(NUM)].concat()
        );
    }

    #[test]
    fn with_symbols_caps_lock_acts_here_and_the_servers_stays_off() {
        let mut us = with_server("us", "de");
        assert!(locks(&mut us, (false, true), true, true).is_empty());
        assert_eq!(key(&mut us, 30, true), [sym(u32::from('A'), true)]);
        key(&mut us, 30, false);
        // Letting everything go keeps the lock.
        us.translate(InputCmd::ReleaseAll).unwrap();
        assert_eq!(key(&mut us, 30, true), [sym(u32::from('A'), true)]);
        key(&mut us, 30, false);
        assert_eq!(locks(&mut us, (true, true), true, true), tap(CAPS));
    }

    #[test]
    fn a_new_layout_keeps_the_clients_caps_lock() {
        let mut t = with_server("us", "de");
        locks(&mut t, (false, true), true, true);
        t.translate(InputCmd::SetKeymap(layout("fr"))).unwrap();
        assert_eq!(key(&mut t, 30, true), [sym(u32::from('Q'), true)]);
        // The server's own layout: key codes, so the lock moves to the server.
        key(&mut t, 30, false);
        assert_eq!(
            t.translate(InputCmd::SetKeymap(layout("de"))).unwrap(),
            tap(CAPS)
        );
    }

    /// Key codes, with Caps Lock then pressed on the viewer.
    fn caps_pressed_with_codes() -> Translator {
        let mut t = with_server("us", "us");
        locks(&mut t, (false, true), false, true);
        key(&mut t, KEY_CAPSLOCK, true);
        key(&mut t, KEY_CAPSLOCK, false);
        t
    }

    #[test]
    fn a_new_viewer_layout_keeps_a_caps_lock_pressed_since() {
        let mut t = caps_pressed_with_codes();
        t.set_server_locks(true, true);
        let calls = t.translate(InputCmd::SetKeymap(layout("fr"))).unwrap();
        assert_eq!(calls, tap(CAPS));
        assert_eq!(key(&mut t, 30, true), [sym(u32::from('Q'), true)]);
    }

    #[test]
    fn a_server_layout_switch_moves_caps_lock_with_the_way_keys_go() {
        let mut t = caps_pressed_with_codes();
        assert_eq!(t.set_server_keymap(9, Some(layout("de"))), tap(CAPS));
        assert_eq!(key(&mut t, 30, true), [sym(u32::from('A'), true)]);
        key(&mut t, 30, false);
        assert_eq!(t.set_server_keymap(10, Some(layout("us"))), tap(CAPS));
    }
}
