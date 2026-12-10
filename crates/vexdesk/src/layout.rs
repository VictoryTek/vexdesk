//! The keyboard layout the **Machine** types with. Keys go by position (see
//! `keys`), so which characters they make is the keymap's business: the
//! viewer writes out what its Windows layout types on each key (`read`,
//! `generate`) as XKB text, which the server's xkbcommon completes from its
//! own XKB data. A layout that cannot be read is named from [`TABLE`].

mod generate;
#[cfg(windows)]
mod read;

use generate::{generate, Dump};

/// Windows layout IDs (KLIDs) and the XKB layout, with its variant, that
/// puts the same characters on the same keys. Layouts typed through an IME
/// (Chinese) sit on the US keys.
const TABLE: &[(&str, &str)] = &[
    ("00000401", "ara"),            // Arabic (101)
    ("00000402", "bg"),             // Bulgarian (Typewriter)
    ("00000404", "us"),             // Chinese (Traditional) - US
    ("00000405", "cz"),             // Czech
    ("00000406", "dk"),             // Danish
    ("00000407", "de"),             // German
    ("00000408", "gr"),             // Greek
    ("00000409", "us"),             // US
    ("0000040A", "es"),             // Spanish
    ("0000040B", "fi"),             // Finnish
    ("0000040C", "fr"),             // French (Legacy, AZERTY)
    ("0000040D", "il"),             // Hebrew
    ("0000040E", "hu"),             // Hungarian
    ("0000040F", "is"),             // Icelandic
    ("00000410", "it"),             // Italian
    ("00000411", "jp"),             // Japanese
    ("00000412", "kr"),             // Korean
    ("00000413", "nl"),             // Dutch
    ("00000414", "no"),             // Norwegian
    ("00000415", "pl(qwertz)"),     // Polish (214)
    ("00000416", "br"),             // Portuguese (Brazil ABNT)
    ("00000418", "ro(winkeys)"),    // Romanian (Legacy)
    ("00000419", "ru"),             // Russian
    ("0000041A", "hr"),             // Croatian
    ("0000041B", "sk"),             // Slovak
    ("0000041D", "se"),             // Swedish
    ("0000041E", "th"),             // Thai Kedmanee
    ("0000041F", "tr"),             // Turkish Q
    ("00000422", "ua"),             // Ukrainian
    ("00000423", "by"),             // Belarusian
    ("00000424", "si"),             // Slovenian
    ("00000425", "ee"),             // Estonian
    ("00000426", "lv"),             // Latvian
    ("00000427", "lt(ibm)"),        // Lithuanian IBM
    ("00000429", "ir"),             // Persian
    ("0000042A", "vn"),             // Vietnamese
    ("00000438", "fo"),             // Faeroese
    ("0000043F", "kz"),             // Kazakh
    ("00000452", "gb(extd)"),       // United Kingdom Extended
    ("00000804", "us"),             // Chinese (Simplified) - US
    ("00000807", "ch"),             // Swiss German
    ("00000809", "gb"),             // United Kingdom
    ("0000080A", "latam"),          // Latin American
    ("0000080C", "be"),             // Belgian French
    ("00000813", "be"),             // Belgian (Period)
    ("00000816", "pt"),             // Portuguese
    ("0000081A", "rs(latin)"),      // Serbian (Latin)
    ("00000C0C", "ca(fr-legacy)"),  // Canadian French (Legacy)
    ("00000C1A", "rs"),             // Serbian (Cyrillic)
    ("00001009", "ca"),             // Canadian French
    ("0000100C", "ch(fr)"),         // Swiss French
    ("00001809", "ie"),             // Irish
    ("00004009", "in(eng)"),        // India
    ("00010405", "cz(qwerty)"),     // Czech (QWERTY)
    ("00010407", "de"),             // German (IBM)
    ("00010409", "us(dvorak)"),     // United States-Dvorak
    ("0001040A", "es"),             // Spanish Variation
    ("0001040C", "fr(afnor)"),      // French (Standard, AZERTY)
    ("00010410", "it"),             // Italian (142)
    ("00010415", "pl"),             // Polish (Programmers)
    ("00010416", "br"),             // Portuguese (Brazil ABNT2)
    ("00010418", "ro(std)"),        // Romanian (Standard)
    ("00010419", "ru(typewriter)"), // Russian (Typewriter)
    ("0001041B", "sk(qwerty)"),     // Slovak (QWERTY)
    ("0001041F", "tr(f)"),          // Turkish F
    ("00010427", "lt"),             // Lithuanian
    ("0001080C", "be"),             // Belgian (Comma)
    ("00011009", "ca(multix)"),     // Canadian Multilingual Standard
    ("00020409", "us(intl)"),       // United States-International
    ("00020418", "ro"),             // Romanian (Programmers)
    ("00020422", "ua"),             // Ukrainian (Enhanced)
    ("00020426", "lv"),             // Latvian (Standard)
    ("00030402", "bg"),             // Bulgarian
    ("00030409", "us(dvorak-l)"),   // United States-Dvorak for left hand
    ("00040409", "us(dvorak-r)"),   // United States-Dvorak for right hand
];

/// The XKB layout, with its variant, for a Windows layout ID (a KLID, as
/// `GetKeyboardLayoutNameW` gives it), or `None` for a layout with no entry.
pub fn xkb_layout(klid: &str) -> Option<&'static str> {
    TABLE
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(klid))
        .map(|(_, xkb)| *xkb)
}

/// XKB keymap text that only names `layout` (`de`, or `de(nodeadkeys)`):
/// the includes `setxkbmap` would print for it on a pc105 keyboard, which
/// the server resolves against its own XKB data.
pub fn keymap_text(layout: &str) -> String {
    format!(
        "xkb_keymap {{\n\
         \txkb_keycodes {{ include \"evdev+aliases(qwerty)\" }};\n\
         \txkb_types {{ include \"complete\" }};\n\
         \txkb_compat {{ include \"complete\" }};\n\
         \txkb_symbols {{ include \"pc+{layout}+inet(evdev)\" }};\n\
         }};\n"
    )
}

/// What the **Session** sends for a Windows layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    /// XKB keymap text for `Hello` or `Keymap`.
    pub text: String,
    /// The line for the tab when US stands in for the layout, or some of its
    /// keys cannot be typed.
    pub notice: Option<String>,
}

/// A Windows keyboard layout, as the window's thread read it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Layout {
    /// A KLID such as `00000407`; empty if Windows cannot say.
    pub klid: String,
    /// What it types; empty if it was not read.
    dump: Dump,
}

/// Plain US, which is sent by name: GNOME 46 to 49 take key codes only from a
/// viewer whose keymap equals the server's, which a written out one never does.
const US: &str = "00000409";

/// The keymap for a Windows layout. By name from the table: US, a listed
/// layout with no Latin letters (GNOME 46 to 49 find Cyrillic or Hebrew keys
/// only by the keysyms XKB's own layouts use), and a listed one that writing
/// out would lose some of. Else written out from what it types. With neither,
/// US with a notice.
pub fn keymap(layout: &Layout) -> Keymap {
    let klid = &layout.klid;
    let named = xkb_layout(klid);
    let latin = layout.dump.types_latin();
    if let Some(generated) = generate(&layout.dump).filter(|_| klid != US) {
        if named.is_none() || (generated.complete && latin) {
            return Keymap {
                text: generated.text,
                notice: (!generated.complete)
                    .then(|| format!("keyboard layout {klid}: some keys cannot be typed")),
            };
        }
    }
    match named {
        Some(name) => Keymap {
            text: keymap_text(name),
            notice: None,
        },
        None => Keymap {
            text: keymap_text("us"),
            notice: Some(if klid.is_empty() {
                "keyboard layout unknown, typing as US".to_owned()
            } else {
                format!("keyboard layout {klid} unknown, typing as US")
            }),
        },
    }
}

/// The calling thread's (the window's) layout, as a KLID; empty if Windows
/// cannot say.
#[cfg(windows)]
pub fn klid() -> String {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayoutNameW;
    use windows_sys::Win32::UI::WindowsAndMessaging::KL_NAMELENGTH;
    let mut name = [0u16; KL_NAMELENGTH as usize];
    // SAFETY: the buffer holds KL_NAMELENGTH characters, as the call needs.
    if unsafe { GetKeyboardLayoutNameW(name.as_mut_ptr()) } == 0 {
        return String::new();
    }
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    String::from_utf16_lossy(&name[..len])
}

/// Off Windows there is no Windows layout to read.
#[cfg(not(windows))]
pub fn klid() -> String {
    String::new()
}

/// The calling thread's layout, named and read.
pub fn current() -> Layout {
    Layout {
        klid: klid(),
        #[cfg(windows)]
        dump: read::current(),
        #[cfg(not(windows))]
        dump: Dump::default(),
    }
}

/// A layout that was only named.
#[cfg(test)]
impl From<&str> for Layout {
    fn from(klid: &str) -> Self {
        Layout {
            klid: klid.to_owned(),
            dump: Dump::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_layouts_are_named_in_xkb() {
        assert_eq!(xkb_layout("00000407"), Some("de"));
        assert_eq!(xkb_layout("0000040C"), Some("fr"));
        assert_eq!(xkb_layout("00000409"), Some("us"));
        assert_eq!(xkb_layout("00010409"), Some("us(dvorak)"));
        assert_eq!(xkb_layout("00000807"), Some("ch"));
    }

    /// A layout that was read needs no entry in the table.
    #[test]
    fn what_a_layout_types_beats_the_table() {
        let dump = generate::tests::recorded(include_str!("layout/fixtures/0000043A.txt"));
        let sent = keymap(&Layout {
            klid: "0000043A".to_owned(),
            dump,
        });
        assert_eq!(sent.notice, None);
        assert!(sent.text.contains("replace key <AC01>"), "{}", sent.text);
    }

    #[test]
    fn a_listed_layout_without_latin_letters_goes_by_name() {
        let mut dump = generate::tests::recorded(include_str!("layout/fixtures/00000407.txt"));
        for key in &mut dump.keys {
            key.typed[generate::PLAIN] = generate::Typed::Text("й".to_owned());
        }
        let at = |klid: &str| {
            keymap(&Layout {
                klid: klid.to_owned(),
                dump: dump.clone(),
            })
        };
        assert_eq!(at("00000419").text, keymap_text("ru"));
        assert!(at("a0000419").text.contains("replace key <AE01>"));
    }

    /// Nothing says what an unlisted layout loses, so the tab does.
    #[test]
    fn an_unlisted_layout_that_loses_keys_says_so() {
        let mut dump = generate::tests::recorded(include_str!("layout/fixtures/0000043A.txt"));
        dump.keys[1].typed[generate::PLAIN] = generate::Typed::Text("ab".to_owned());
        let sent = keymap(&Layout {
            klid: "0000043A".to_owned(),
            dump,
        });
        assert_eq!(
            sent.notice.as_deref(),
            Some("keyboard layout 0000043A: some keys cannot be typed")
        );
    }

    #[test]
    fn plain_us_goes_by_name_even_when_read() {
        let sent = keymap(&Layout {
            klid: "00000409".to_owned(),
            dump: generate::tests::recorded(include_str!("layout/fixtures/00000407.txt")),
        });
        assert_eq!(sent.text, keymap_text("us"));
    }

    /// A ligature has no keysym: a layout the table knows is named instead.
    #[test]
    fn a_layout_that_cannot_be_written_out_is_named() {
        let mut dump = generate::tests::recorded(include_str!("layout/fixtures/00000407.txt"));
        dump.keys[1].typed[generate::PLAIN] = generate::Typed::Text("ab".to_owned());
        let at = |klid: &str| {
            keymap(&Layout {
                klid: klid.to_owned(),
                dump: dump.clone(),
            })
        };
        assert_eq!(at("00000407").text, keymap_text("de"));
        let unlisted = at("a0000407");
        assert!(unlisted.notice.is_some());
        assert!(unlisted.text.contains("replace key <AE01>"));
    }

    #[test]
    fn a_layout_id_matches_in_either_case() {
        assert_eq!(xkb_layout("0000040c"), Some("fr"));
    }

    #[test]
    fn a_layout_with_no_entry_has_no_name() {
        assert_eq!(xkb_layout("00000000"), None);
        assert_eq!(xkb_layout("a0000407"), None); // a custom (MSKLC) layout
        assert_eq!(xkb_layout(""), None);
    }

    #[test]
    fn no_layout_id_is_listed_twice() {
        let mut seen = std::collections::HashSet::new();
        for (klid, _) in TABLE {
            assert!(
                seen.insert(klid.to_ascii_uppercase()),
                "{klid} is listed twice"
            );
        }
    }

    /// The keymap text compiles against this machine's XKB data, as the
    /// server's xkbcommon compiles it against its own.
    #[cfg(unix)]
    mod xkb {
        use super::super::*;
        use xkbcommon::xkb;

        fn compile(text: &str) -> Option<xkb::Keymap> {
            let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
            xkb::Keymap::new_from_string(
                &ctx,
                text.to_owned(),
                xkb::KEYMAP_FORMAT_TEXT_V1,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
        }

        /// The keysym name on the first level of the key with this evdev code.
        fn symbol(keymap: &xkb::Keymap, evdev: u32) -> String {
            keymap
                .key_get_syms_by_level(xkb::Keycode::new(evdev + 8), 0, 0)
                .first()
                .map_or_else(String::new, |s| xkb::keysym_get_name(*s))
        }

        #[test]
        fn the_text_names_the_layout() {
            const KEY_Y: u32 = 21;
            const KEY_Q: u32 = 16;
            let de = compile(&keymap_text("de")).expect("de compiles");
            assert_eq!(symbol(&de, KEY_Y), "z");
            let fr = compile(&keymap_text("fr")).expect("fr compiles");
            assert_eq!(symbol(&fr, KEY_Q), "a");
            let us = compile(&keymap_text("us")).expect("us compiles");
            assert_eq!(symbol(&us, KEY_Y), "y");
        }

        /// What a key types at a level, as a client of the server reads it.
        fn typed(keymap: &xkb::Keymap, evdev: u32, level: u32) -> String {
            keymap
                .key_get_syms_by_level(xkb::Keycode::new(evdev + 8), 0, level)
                .first()
                .map_or_else(String::new, |s| xkb::keysym_get_name(*s))
        }

        fn generated(fixture: &str) -> xkb::Keymap {
            let dump = generate::tests::recorded(fixture);
            let generated = generate::generate(&dump).expect("a keymap");
            assert!(generated.complete);
            let text = generated.text;
            compile(&text).unwrap_or_else(|| panic!("does not compile:\n{text}"))
        }

        /// Layouts recorded on Windows (`read`'s `record_layouts`).
        #[test]
        fn a_recorded_layout_compiles_to_what_windows_types() {
            let de = generated(include_str!("layout/fixtures/00000407.txt"));
            assert_eq!(typed(&de, 21, 0), "z");
            assert_eq!(typed(&de, 16, 2), "at");
            assert_eq!(typed(&de, 13, 0), "dead_acute");
            assert_eq!(typed(&de, 83, 1), "KP_Separator");
            let fr = generated(include_str!("layout/fixtures/0000040C.txt"));
            assert_eq!(typed(&fr, 16, 0), "a");
            assert_eq!(typed(&fr, 26, 0), "dead_circumflex");
            assert_eq!(typed(&fr, 3, 2), "dead_tilde");
            // Maltese has no entry in the table.
            let mt = generated(include_str!("layout/fixtures/0000043A.txt"));
            assert_eq!(typed(&mt, 27, 0), "U0127");
            assert_eq!(typed(&mt, 18, 2), "egrave");
        }

        /// Where both know a layout, the letters agree.
        #[test]
        fn the_recorded_letters_are_the_tables() {
            for (name, fixture) in [
                ("de", include_str!("layout/fixtures/00000407.txt")),
                ("fr", include_str!("layout/fixtures/0000040C.txt")),
            ] {
                let table = compile(&keymap_text(name)).expect("compiles");
                let read = generated(fixture);
                for evdev in (16..=25).chain(30..=38).chain(44..=49) {
                    for level in 0..2 {
                        assert_eq!(
                            typed(&read, evdev, level),
                            typed(&table, evdev, level),
                            "{name}: evdev {evdev}, level {level}"
                        );
                    }
                }
            }
        }

        /// What a client reads for every recorded key in every state, through
        /// the server's state: key types and Caps Lock included.
        #[test]
        fn every_recorded_state_types_what_windows_types() {
            for (name, fixture) in [
                ("de", include_str!("layout/fixtures/00000407.txt")),
                ("fr", include_str!("layout/fixtures/0000040C.txt")),
                ("mt", include_str!("layout/fixtures/0000043A.txt")),
            ] {
                let keymap = generated(fixture);
                let mask = |m: &str| 1 << keymap.mod_get_index(m);
                for key in generate::tests::recorded(fixture).keys {
                    // The keypad's key goes by Num Lock, not by these.
                    if key.evdev == generate::KEYPAD_DECIMAL {
                        continue;
                    }
                    for (slot, want) in key.typed.iter().enumerate() {
                        let shift = slot == generate::SHIFT || slot == generate::SHIFT_ALTGR;
                        let altgr = [generate::ALTGR, generate::SHIFT_ALTGR, generate::CAPS_ALTGR]
                            .contains(&slot);
                        let caps = slot == generate::CAPS || slot == generate::CAPS_ALTGR;
                        let mut state = xkb::State::new(&keymap);
                        state.update_mask(
                            if shift { mask("Shift") } else { 0 }
                                | if altgr { mask("Mod5") } else { 0 },
                            0,
                            if caps { mask("Lock") } else { 0 },
                            0,
                            0,
                            0,
                        );
                        let code = xkb::Keycode::new(key.evdev + 8);
                        let at = format!("{name}: evdev {}, state {slot}", key.evdev);
                        match want {
                            generate::Typed::Text(text) => {
                                assert_eq!(&state.key_get_utf8(code), text, "{at}")
                            }
                            generate::Typed::Dead(_) => assert!(
                                xkb::keysym_get_name(state.key_get_one_sym(code))
                                    .starts_with("dead_"),
                                "{at}"
                            ),
                            generate::Typed::Nothing => {
                                assert_eq!(state.key_get_utf8(code), "", "{at}")
                            }
                        }
                    }
                }
            }
        }

        #[test]
        fn greek_names_are_xkbs() {
            for c in ('Α'..='ω').filter(|c| c.is_alphabetic()) {
                let name =
                    generate::keysym(&generate::Typed::Text(c.to_string())).expect("a keysym");
                let keysym = xkb::keysym_from_name(&name, xkb::KEYSYM_NO_FLAGS);
                if name.starts_with("Greek_") {
                    assert_eq!(xkb::keysym_to_utf32(keysym), u32::from(c), "{name}");
                }
            }
        }

        #[test]
        fn a_name_xkb_does_not_know_does_not_compile() {
            assert!(compile(&keymap_text("de(nosuchvariant)")).is_none());
        }

        #[test]
        fn every_layout_in_the_table_compiles() {
            for (klid, layout) in TABLE {
                assert!(
                    compile(&keymap_text(layout)).is_some(),
                    "{klid}: {layout} does not compile"
                );
            }
        }
    }
}
