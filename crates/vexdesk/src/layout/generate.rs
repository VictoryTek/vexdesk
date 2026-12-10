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

impl Dump {
    /// Whether any key types a letter from a to z.
    pub fn types_latin(&self) -> bool {
        self.keys.iter().any(|key| {
            matches!(&key.typed[PLAIN], Typed::Text(t) if t.len() == 1 && t.as_bytes()[0].is_ascii_lowercase())
        })
    }
}

/// The keysym name for what a key types, or `None` for what no keysym holds:
/// a ligature, or a dead key XKB has no name for.
pub(super) fn keysym(typed: &Typed) -> Option<String> {
    match typed {
        Typed::Nothing => Some("VoidSymbol".to_owned()),
        Typed::Dead(accent) => dead_name(*accent).map(str::to_owned),
        Typed::Text(text) => {
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Some(code_point(c)),
                _ => None,
            }
        }
    }
}

/// The name of our key type with this many levels, where Caps Lock acts as
/// Shift on the plain pair (`low`) and on the AltGr pair (`high`).
fn type_name(levels: u8, low: bool, high: bool) -> String {
    format!("VEXDESK_{levels}_{}{}", u8::from(low), u8::from(high))
}

/// Our key types. XKB's own leave Caps Lock to the client, which then
/// capitalizes (µ to Μ); these take it, and give the level Windows does.
fn type_section(levels: u8) -> String {
    let mut types = "\t\tvirtual_modifiers LevelThree;\n".to_owned();
    for (low, high) in [(false, false), (true, false), (false, true), (true, true)] {
        if levels == 2 && high {
            continue;
        }
        let (name, level3) = (type_name(levels, low, high), levels == 4);
        let mods = if level3 { "+LevelThree" } else { "" };
        types.push_str(&format!(
            "\t\ttype \"{name}\" {{\n\t\t\tmodifiers = Shift+Lock{mods};\n"
        ));
        for state in 1..2 * levels {
            let (shift, lock, altgr) = (state & 1 != 0, state & 2 != 0, state & 4 != 0);
            let shifted = shift ^ (lock && if altgr { high } else { low });
            let held: Vec<&str> = [(shift, "Shift"), (lock, "Lock"), (altgr, "LevelThree")]
                .into_iter()
                .filter_map(|(on, name)| on.then_some(name))
                .collect();
            let level = 1 + u8::from(shifted) + 2 * u8::from(altgr);
            types.push_str(&format!("\t\t\tmap[{}] = {level};\n", held.join("+")));
        }
        types.push_str("\t\t};\n");
    }
    types
}

/// The type of a key, by what Windows types on it with Caps Lock.
fn key_type(typed: &[Typed; STATES], levels: u8) -> String {
    let shifted_by_caps = |plain: usize, shift: usize, caps: usize| {
        typed[plain] != typed[shift] && typed[caps] == typed[shift]
    };
    let low = shifted_by_caps(PLAIN, SHIFT, CAPS);
    let high = levels == 4 && shifted_by_caps(ALTGR, SHIFT_ALTGR, CAPS_ALTGR);
    type_name(levels, low, high)
}

/// A keymap written out from a [`Dump`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generated {
    pub text: String,
    /// Whether it types everything the layout does.
    pub complete: bool,
}

/// The keymap text for `dump`, or `None` if it is no usable layout. Keys that
/// do not type (Enter, F1) are the server's US ones.
pub fn generate(dump: &Dump) -> Option<Generated> {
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
    let mut complete = true;
    for key in &dump.keys {
        let Some((_, name)) = NAMES.iter().find(|(evdev, _)| *evdev == key.evdev) else {
            continue;
        };
        let (kind, syms) = if key.evdev == KEYPAD_DECIMAL {
            // Only a comma differs from the point the server already has.
            if key.typed[PLAIN] != Typed::Text(",".to_owned()) {
                continue;
            }
            ("KEYPAD".to_owned(), "KP_Delete, KP_Separator".to_owned())
        } else {
            let syms: Vec<String> = key.typed[..usize::from(levels)]
                .iter()
                .map(|typed| {
                    keysym(typed).unwrap_or_else(|| {
                        complete = false;
                        "VoidSymbol".to_owned()
                    })
                })
                .collect();
            // A third character under Caps Lock (Swiss German's Ö on ö, é)
            // has no level in our types.
            let third = |plain: usize, shift: usize, caps: usize| {
                key.typed[caps] != key.typed[plain] && key.typed[caps] != key.typed[shift]
            };
            if third(PLAIN, SHIFT, CAPS) || (levels == 4 && third(ALTGR, SHIFT_ALTGR, CAPS_ALTGR)) {
                complete = false;
            }
            (key_type(&key.typed, levels), syms.join(", "))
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
    let key_types = type_section(levels);
    let text = format!(
        "xkb_keymap {{\n\
         \txkb_keycodes {{ include \"evdev+aliases(qwerty)\" }};\n\
         \txkb_types {{\n\
         \t\tinclude \"complete\"\n\
         {key_types}\
         \t}};\n\
         \txkb_compat {{ include \"complete\" }};\n\
         \txkb_symbols {{\n\
         \t\tinclude \"pc+us+inet(evdev)\"\n\
         {level3}\
         {symbols}\
         \t}};\n\
         }};\n"
    );
    Some(Generated { text, complete })
}

#[cfg(test)]
pub(super) mod tests;
