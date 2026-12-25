//! Turns the Windows keyboard layout into an xkb keymap.

use bridge_proto::{KeyEntry, Sym};
use std::{fmt::Write, ops::Range};

/// Key codes for characters that are not in the layout. They belong to rare
/// media keys, which `wlhost` never sends. X11 has no key codes above these.
pub const SPARE: Range<u16> = 200..248;

fn key_name(code: u16) -> Option<String> {
    Some(match code {
        2..=13 => format!("AE{:02}", code - 1),
        16..=27 => format!("AD{:02}", code - 15),
        30..=40 => format!("AC{:02}", code - 29),
        41 => "TLDE".into(),
        43 => "BKSL".into(),
        44..=53 => format!("AB{:02}", code - 43),
        86 => "LSGT".into(),
        89 => "AB11".into(),
        124 => "AE13".into(),
        _ => return None,
    })
}

fn keysym(sym: Sym) -> String {
    let dead = |c| {
        Some(match c {
            '`' => "dead_grave",
            '´' | '\'' => "dead_acute",
            '^' => "dead_circumflex",
            '~' => "dead_tilde",
            '¯' => "dead_macron",
            '˘' => "dead_breve",
            '˙' => "dead_abovedot",
            '¨' | '"' => "dead_diaeresis",
            '°' | '˚' => "dead_abovering",
            '˝' => "dead_doubleacute",
            'ˇ' => "dead_caron",
            '¸' => "dead_cedilla",
            '˛' => "dead_ogonek",
            _ => return None,
        })
    };
    match sym {
        Sym::None => "NoSymbol".into(),
        Sym::Dead(c) => dead(c).map_or_else(|| keysym(Sym::Char(c)), Into::into),
        Sym::Char(c) => format!("U{:04X}", c as u32),
    }
}

pub fn build(keys: &[KeyEntry], spare: &[char]) -> String {
    let altgr = keys.iter().any(|k| k.levels[2] != Sym::None || k.levels[3] != Sym::None);
    let mut symbols = String::new();
    for k in keys {
        let Some(name) = key_name(k.code) else { continue };
        let letter = matches!((k.levels[0], k.levels[1]), (Sym::Char(a), Sym::Char(b))
            if a != b && a.to_uppercase().eq([b]));
        let (ty, count) = match (altgr, letter) {
            (true, true) => ("FOUR_LEVEL_SEMIALPHABETIC", 4),
            (true, false) => ("FOUR_LEVEL", 4),
            (false, true) => ("ALPHABETIC", 2),
            (false, false) => ("TWO_LEVEL", 2),
        };
        let syms: Vec<_> = k.levels[..count].iter().map(|s| keysym(*s)).collect();
        let _ = writeln!(
            symbols,
            "    replace key <{name}> {{ type=\"{ty}\", symbols[Group1]=[ {} ] }};",
            syms.join(", ")
        );
    }
    for (code, c) in SPARE.zip(spare) {
        let _ = writeln!(
            symbols,
            "    replace key <I{}> {{ type=\"PLAIN\", symbols[Group1]=[ {} ] }};",
            code + 8,
            keysym(Sym::Char(*c))
        );
    }
    let level3 = if altgr { "+level3(ralt_switch)" } else { "" };
    format!(
        "xkb_keymap {{\n\
         xkb_keycodes {{ include \"evdev+aliases(qwerty)\" }};\n\
         xkb_types {{ include \"complete\"\n    type \"PLAIN\" {{\n\
         \x20       modifiers = Shift+Lock;\n        map[Shift] = Level1;\n\
         \x20       map[Lock] = Level1;\n        map[Shift+Lock] = Level1;\n\
         \x20       level_name[Level1] = \"Any\";\n    }};\n}};\n\
         xkb_compat {{ include \"complete\" }};\n\
         xkb_symbols \"windows\" {{\n    include \"pc+us+inet(evdev){level3}\"\n\
         \x20   name[Group1]=\"Windows layout\";\n{symbols}}};\n}};\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::input::keyboard::xkb;

    #[test]
    fn german_layout_compiles() {
        use Sym::*;
        let keys = [
            KeyEntry { code: 16, levels: [Char('q'), Char('Q'), Char('@'), None] },
            KeyEntry { code: 21, levels: [Char('z'), Char('Z'), None, None] },
            KeyEntry { code: 26, levels: [Char('ü'), Char('Ü'), None, None] },
            KeyEntry { code: 13, levels: [Dead('´'), Dead('`'), None, None] },
        ];
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let map = xkb::Keymap::new_from_string(
            &ctx,
            build(&keys, &['語', 'a', '🐎']),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::COMPILE_NO_FLAGS,
        )
        .expect("keymap compiles");
        let mut state = xkb::State::new(&map);
        let sym = |s: &xkb::State, code: u32| s.key_get_one_sym((code + 8).into());
        assert_eq!(sym(&state, 21), xkb::Keysym::z);
        assert_eq!(sym(&state, 26), xkb::Keysym::udiaeresis);
        assert_eq!(sym(&state, 13), xkb::Keysym::dead_acute);
        assert_eq!(sym(&state, 28), xkb::Keysym::Return);
        assert_eq!(sym(&state, 200), xkb::Keysym::from_char('語'));
        assert_eq!(sym(&state, 202), xkb::Keysym::from_char('🐎'));
        state.update_key(58u32.into(), xkb::KeyDirection::Down); // Shift
        assert_eq!(sym(&state, 201), xkb::Keysym::from_char('a'));
        state.update_key(58u32.into(), xkb::KeyDirection::Up);
        state.update_key(108u32.into(), xkb::KeyDirection::Down);
        assert_eq!(sym(&state, 16), xkb::Keysym::at);
    }
}
