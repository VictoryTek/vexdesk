use super::*;

/// A [`Dump`] as the recorded fixtures hold it: a key per line, its evdev
/// code then a field per state: `-` for nothing, the UTF-16 units typed in
/// hex joined by `+`, or `*` and the accent of a dead key.
#[cfg(windows)]
pub fn record(dump: &Dump) -> String {
    let field = |t: &Typed| match t {
        Typed::Nothing => "-".to_owned(),
        Typed::Dead(c) => format!("*{:04X}", u32::from(*c)),
        Typed::Text(s) => s
            .encode_utf16()
            .map(|u| format!("{u:04X}"))
            .collect::<Vec<_>>()
            .join("+"),
    };
    dump.keys
        .iter()
        .map(|k| {
            let fields: Vec<String> = k.typed.iter().map(field).collect();
            format!("{} {}\n", k.evdev, fields.join(" "))
        })
        .collect()
}

/// Reads back what [`record`] wrote.
pub fn recorded(text: &str) -> Dump {
    let unit = |hex: &str| u16::from_str_radix(hex, 16).expect("a UTF-16 unit");
    let field = |f: &str| {
        if f == "-" {
            Typed::Nothing
        } else if let Some(accent) = f.strip_prefix('*') {
            Typed::Dead(char::from_u32(unit(accent).into()).expect("a character"))
        } else {
            let units: Vec<u16> = f.split('+').map(unit).collect();
            Typed::Text(String::from_utf16(&units).expect("UTF-16"))
        }
    };
    let keys = text
        .lines()
        .map(|line| {
            let mut fields = line.split_whitespace();
            let evdev = fields.next().and_then(|f| f.parse().ok()).expect("a code");
            let typed: Vec<Typed> = fields.map(field).collect();
            Key {
                evdev,
                typed: typed.try_into().expect("a field per state"),
            }
        })
        .collect();
    Dump { keys }
}

fn text(s: &str) -> Typed {
    Typed::Text(s.to_owned())
}

/// A key that types `plain` and `shift`, with Caps Lock leaving it alone.
fn key(evdev: u32, plain: &str, shift: &str) -> Key {
    let mut typed: [Typed; STATES] = Default::default();
    typed[PLAIN] = text(plain);
    typed[SHIFT] = text(shift);
    typed[CAPS] = text(plain);
    Key { evdev, typed }
}

/// Enough keys to count as a layout, plus `extra`.
fn dump(extra: Vec<Key>) -> Dump {
    let mut keys: Vec<Key> = (2..=11)
        .chain(16..=25)
        .map(|evdev| key(evdev, "1", "!"))
        .filter(|k| extra.iter().all(|e| e.evdev != k.evdev))
        .collect();
    keys.extend(extra);
    Dump { keys }
}

fn line(keymap: &Generated, name: &str) -> String {
    keymap
        .text
        .lines()
        .find(|l| l.contains(&format!("<{name}>")))
        .unwrap_or_else(|| panic!("no <{name}> in\n{}", keymap.text))
        .trim()
        .to_owned()
}

#[test]
fn a_dump_with_no_characters_is_no_layout() {
    assert_eq!(generate(&Dump::default()), None);
}

#[test]
fn a_layout_without_altgr_leaves_right_alt_alone() {
    let keymap = generate(&dump(vec![key(30, "a", "A")])).expect("a keymap");
    assert!(!keymap.text.contains("ralt_switch"), "{}", keymap.text);
    assert_eq!(
        line(&keymap, "AE01"),
        "replace key <AE01> { type[Group1]=\"VEXDESK_2_00\", symbols[Group1]=[ U0031, U0021 ] };"
    );
}

#[test]
fn caps_lock_and_altgr_choose_the_key_type() {
    let mut letter = key(30, "a", "A");
    letter.typed[CAPS] = text("A");
    let mut euro = key(18, "e", "E");
    euro.typed[CAPS] = text("E");
    euro.typed[ALTGR] = text("€");
    let mut accented = euro.clone();
    accented.evdev = 31;
    accented.typed[SHIFT_ALTGR] = text("Ś");
    accented.typed[CAPS_ALTGR] = text("Ś");
    let keymap = generate(&dump(vec![letter, euro, accented])).expect("a keymap");
    assert!(
        keymap.text.contains("include \"level3(ralt_switch)\""),
        "{}",
        keymap.text
    );
    assert!(line(&keymap, "AE01").contains("\"VEXDESK_4_00\""));
    assert!(line(&keymap, "AC01").contains("\"VEXDESK_4_10\""));
    assert!(line(&keymap, "AC02").contains("\"VEXDESK_4_11\""));
    assert!(line(&keymap, "AD03").contains("[ U0065, U0045, U20AC, VoidSymbol ]"));
}

#[test]
fn dead_keys_and_the_keypad_comma() {
    let mut accent = key(13, "x", "x");
    accent.typed[PLAIN] = Typed::Dead('´');
    accent.typed[SHIFT] = Typed::Dead('`');
    accent.typed[CAPS] = Typed::Dead('´');
    let comma = key(83, ",", ",");
    let keymap = generate(&dump(vec![accent, comma])).expect("a keymap");
    assert!(line(&keymap, "AE12").contains("[ dead_acute, dead_grave ]"));
    assert!(keymap.complete);
    assert!(line(&keymap, "KPDL").contains("[ KP_Delete, KP_Separator ]"));
}

#[test]
fn what_no_keysym_holds_makes_it_incomplete() {
    let mut accent = key(13, "x", "x");
    accent.typed[PLAIN] = Typed::Dead('¤');
    for lost in [accent, key(48, "لا", "x")] {
        let keymap = generate(&dump(vec![lost])).expect("a keymap");
        assert!(!keymap.complete);
        assert!(keymap.text.contains("VoidSymbol"));
    }
}

/// Swiss German's ö: Ö with Caps Lock, é with Shift.
#[test]
fn a_character_only_caps_lock_gives_makes_it_incomplete() {
    let mut umlaut = key(39, "ö", "é");
    umlaut.typed[CAPS] = text("Ö");
    assert!(!generate(&dump(vec![umlaut])).expect("a keymap").complete);
}

#[test]
fn a_keypad_point_is_the_servers_own() {
    let keymap = generate(&dump(vec![key(83, ".", ".")])).expect("a keymap");
    assert!(!keymap.text.contains("<KPDL>"), "{}", keymap.text);
}

/// The compose tables match Greek dead keys on these names, not on Unicode
/// keysyms.
#[test]
fn greek_letters_go_by_their_greek_names() {
    let keymap = generate(&dump(vec![key(30, "α", "Α"), key(17, "ς", "Σ")])).expect("a keymap");
    assert!(line(&keymap, "AC01").contains("[ Greek_alpha, Greek_ALPHA ]"));
    assert!(line(&keymap, "AD02").contains("[ Greek_finalsmallsigma, Greek_SIGMA ]"));
}
