//! XKB keymap text from what a Windows layout types on each key (a [`Dump`],
//! which `read` fills in from Windows).

/// What one key types in one state. Only Windows reads layouts.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Typed {
    #[default]
    Nothing,
    /// One character, or the several of a ligature.
    Text(String),
    /// A dead key, by the accent Windows shows for it.
    Dead(char),
}

/// The states a key is read in, in the order [`Key::typed`] holds them.
pub const PLAIN: usize = 0;
pub const SHIFT: usize = 1;
pub const ALTGR: usize = 2;
pub const SHIFT_ALTGR: usize = 3;
pub const CAPS: usize = 4;
pub const CAPS_ALTGR: usize = 5;
pub const STATES: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    /// The evdev `KEY_*` code.
    pub evdev: u32,
    pub typed: [Typed; STATES],
}

/// A Windows layout, as far as the keymap needs it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Dump {
    pub keys: Vec<Key>,
}

/// XKB names of the keys that type, by evdev code.
const NAMES: &[(u32, &str)] = &[
    (41, "TLDE"),
    (2, "AE01"),
    (3, "AE02"),
    (4, "AE03"),
    (5, "AE04"),
    (6, "AE05"),
    (7, "AE06"),
    (8, "AE07"),
    (9, "AE08"),
    (10, "AE09"),
    (11, "AE10"),
    (12, "AE11"),
    (13, "AE12"),
    (124, "AE13"),
    (16, "AD01"),
    (17, "AD02"),
    (18, "AD03"),
    (19, "AD04"),
    (20, "AD05"),
    (21, "AD06"),
    (22, "AD07"),
    (23, "AD08"),
    (24, "AD09"),
    (25, "AD10"),
    (26, "AD11"),
    (27, "AD12"),
    (30, "AC01"),
    (31, "AC02"),
    (32, "AC03"),
    (33, "AC04"),
    (34, "AC05"),
    (35, "AC06"),
    (36, "AC07"),
    (37, "AC08"),
    (38, "AC09"),
    (39, "AC10"),
    (40, "AC11"),
    (43, "BKSL"),
    (86, "LSGT"),
    (44, "AB01"),
    (45, "AB02"),
    (46, "AB03"),
    (47, "AB04"),
    (48, "AB05"),
    (49, "AB06"),
    (50, "AB07"),
    (51, "AB08"),
    (52, "AB09"),
    (53, "AB10"),
    (89, "AB11"),
    (57, "SPCE"),
    (KEYPAD_DECIMAL, "KPDL"),
];

pub const KEYPAD_DECIMAL: u32 = 83;

/// The evdev codes of the keys a [`Dump`] reads.
#[cfg(windows)]
pub fn typing_keys() -> impl Iterator<Item = u32> {
    NAMES.iter().map(|(evdev, _)| *evdev)
}

/// A layout types on at least this many keys.
const FEWEST_KEYS: usize = 20;

/// The XKB name of the dead key for the accent Windows shows.
fn dead_name(accent: char) -> Option<&'static str> {
    Some(match accent {
        '`' => "dead_grave",
        '´' | '\'' | '΄' => "dead_acute",
        '^' => "dead_circumflex",
        '~' => "dead_tilde",
        '¯' => "dead_macron",
        '˘' => "dead_breve",
        '˙' => "dead_abovedot",
        '¨' | '"' => "dead_diaeresis",
        '°' | '˚' => "dead_abovering",
        '˝' => "dead_doubleacute",
        'ˇ' => "dead_caron",
        '¸' | ',' => "dead_cedilla",
        '˛' => "dead_ogonek",
        _ => return None,
    })
}

/// The names of Α to Ω and α to ω, in Unicode order from each.
const GREEK: [&str; 25] = [
    "ALPHA", "BETA", "GAMMA", "DELTA", "EPSILON", "ZETA", "ETA", "THETA", "IOTA", "KAPPA", "LAMDA",
    "MU", "NU", "XI", "OMICRON", "PI", "RHO", "", "SIGMA", "TAU", "UPSILON", "PHI", "CHI", "PSI",
    "OMEGA",
];

/// A Greek letter's own keysym: the compose tables know no other.
fn greek_name(c: char) -> Option<String> {
    let (first, lower) = match c {
        'ς' => return Some("Greek_finalsmallsigma".to_owned()),
        'Α'..='Ω' => ('Α', false),
        'α'..='ω' => ('α', true),
        _ => return None,
    };
    let name = GREEK.get((u32::from(c) - u32::from(first)) as usize)?;
    let name = if lower {
        name.to_ascii_lowercase()
    } else {
        (*name).to_owned()
    };
    (!name.is_empty()).then(|| format!("Greek_{name}"))
}

fn code_point(c: char) -> String {
    if c.is_control() {
        "VoidSymbol".to_owned()
    } else if let Some(name) = greek_name(c) {
        name
    } else {
        format!("U{:04X}", u32::from(c))
    }
}

/// The keysym name for what a key types.
pub(super) fn keysym(typed: &Typed) -> String {
    match typed {
        Typed::Nothing => "VoidSymbol".to_owned(),
        Typed::Dead(accent) => {
            dead_name(*accent).map_or_else(|| code_point(*accent), str::to_owned)
        }
        Typed::Text(text) => {
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => code_point(c),
                // Arabic's one ligature has a character of its own; a keysym
                // holds no other.
                _ if text == "\u{644}\u{627}" => code_point('\u{FEFB}'),
                _ => "VoidSymbol".to_owned(),
            }
        }
    }
}

/// The key type: how many levels, and which of them Caps Lock shifts.
fn key_type(typed: &[Typed; STATES], altgr: bool) -> &'static str {
    let shifted_by_caps = |plain: usize, shift: usize, caps: usize| {
        typed[plain] != typed[shift] && typed[caps] == typed[shift]
    };
    let low = shifted_by_caps(PLAIN, SHIFT, CAPS);
    let high = shifted_by_caps(ALTGR, SHIFT_ALTGR, CAPS_ALTGR);
    match (altgr, low, high) {
        (false, false, _) => "TWO_LEVEL",
        (false, true, _) => "ALPHABETIC",
        (true, false, _) => "FOUR_LEVEL",
        (true, true, false) => "FOUR_LEVEL_SEMIALPHABETIC",
        (true, true, true) => "FOUR_LEVEL_ALPHABETIC",
    }
}

/// The keymap text for `dump`, or `None` if it is no usable layout. Keys that
/// do not type (Enter, F1) are the server's US ones.
pub fn generate(dump: &Dump) -> Option<String> {
    let types = |key: &&Key| key.typed.iter().any(|t| *t != Typed::Nothing);
    if dump.keys.iter().filter(types).count() < FEWEST_KEYS {
        return None;
    }
    let altgr = dump
        .keys
        .iter()
        .any(|k| k.typed[ALTGR] != Typed::Nothing || k.typed[SHIFT_ALTGR] != Typed::Nothing);
    let levels = if altgr { 4 } else { 2 };
    let mut symbols = String::new();
    for key in &dump.keys {
        let Some((_, name)) = NAMES.iter().find(|(evdev, _)| *evdev == key.evdev) else {
            continue;
        };
        let (kind, syms) = if key.evdev == KEYPAD_DECIMAL {
            // Only a comma differs from the point the server already has.
            if key.typed[PLAIN] != Typed::Text(",".to_owned()) {
                continue;
            }
            ("KEYPAD", "KP_Delete, KP_Separator".to_owned())
        } else {
            let syms: Vec<String> = key.typed[..levels].iter().map(keysym).collect();
            (key_type(&key.typed, altgr), syms.join(", "))
        };
        symbols.push_str(&format!(
            "\t\treplace key <{name}> {{ type[Group1]=\"{kind}\", symbols[Group1]=[ {syms} ] }};\n"
        ));
    }
    let level3 = if altgr {
        "\t\tinclude \"level3(ralt_switch)\"\n"
    } else {
        ""
    };
    Some(format!(
        "xkb_keymap {{\n\
         \txkb_keycodes {{ include \"evdev+aliases(qwerty)\" }};\n\
         \txkb_types {{ include \"complete\" }};\n\
         \txkb_compat {{ include \"complete\" }};\n\
         \txkb_symbols {{\n\
         \t\tinclude \"pc+us+inet(evdev)\"\n\
         {level3}\
         {symbols}\
         \t}};\n\
         }};\n"
    ))
}

#[cfg(test)]
pub(super) mod tests;
