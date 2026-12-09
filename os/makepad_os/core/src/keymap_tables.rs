//! Static `#![no_std]` international keyboard layout tables (US, UK, DE, FR, NL/US-Intl)
//! and sorted dead-key composition table.
//!
//! Indexed directly by Linux evdev keycodes `0..=127` (including ISO `KEY_102ND = 86`),
//! with 4 shift/AltGr levels: `[base, shift, altgr, shift+altgr]`. Zero heap allocations.
#![forbid(unsafe_code)]

use crate::keymap::{DeadKey, KeySym, KeyboardLayout, ModifierState};

/// Number of direct-indexed evdev entries (`0..=127`, includes `KEY_102ND = 86`).
pub const TABLE_LEN: usize = 128;

/// Four levels for a single physical evdev key: `[base, Shift, AltGr, Shift+AltGr]`.
pub type KeyLevels = [KeySym; 4];

const NONE: KeySym = KeySym::None;
const EMPTY: KeyLevels = [NONE, NONE, NONE, NONE];

const fn ch(c: char) -> KeySym {
    KeySym::Char(c)
}

const fn dead(d: DeadKey) -> KeySym {
    KeySym::Dead(d)
}

const fn k2(a: char, b: char) -> KeyLevels {
    [ch(a), ch(b), NONE, NONE]
}

const fn k3(a: char, b: char, c: char) -> KeyLevels {
    [ch(a), ch(b), ch(c), NONE]
}

const fn k4(a: char, b: char, c: char, d: char) -> KeyLevels {
    [ch(a), ch(b), ch(c), ch(d)]
}

const fn build_us_qwerty() -> [KeyLevels; TABLE_LEN] {
    let mut t = [EMPTY; TABLE_LEN];
    t[2] = k2('1', '!');
    t[3] = k2('2', '@');
    t[4] = k2('3', '#');
    t[5] = k2('4', '$');
    t[6] = k2('5', '%');
    t[7] = k2('6', '^');
    t[8] = k2('7', '&');
    t[9] = k2('8', '*');
    t[10] = k2('9', '(');
    t[11] = k2('0', ')');
    t[12] = k2('-', '_');
    t[13] = k2('=', '+');

    t[16] = k2('q', 'Q');
    t[17] = k2('w', 'W');
    t[18] = k2('e', 'E');
    t[19] = k2('r', 'R');
    t[20] = k2('t', 'T');
    t[21] = k2('y', 'Y');
    t[22] = k2('u', 'U');
    t[23] = k2('i', 'I');
    t[24] = k2('o', 'O');
    t[25] = k2('p', 'P');
    t[26] = k2('[', '{');
    t[27] = k2(']', '}');

    t[30] = k2('a', 'A');
    t[31] = k2('s', 'S');
    t[32] = k2('d', 'D');
    t[33] = k2('f', 'F');
    t[34] = k2('g', 'G');
    t[35] = k2('h', 'H');
    t[36] = k2('j', 'J');
    t[37] = k2('k', 'K');
    t[38] = k2('l', 'L');
    t[39] = k2(';', ':');
    t[40] = k2('\'', '"');
    t[41] = k2('`', '~');
    t[43] = k2('\\', '|');

    t[44] = k2('z', 'Z');
    t[45] = k2('x', 'X');
    t[46] = k2('c', 'C');
    t[47] = k2('v', 'V');
    t[48] = k2('b', 'B');
    t[49] = k2('n', 'N');
    t[50] = k2('m', 'M');
    t[51] = k2(',', '<');
    t[52] = k2('.', '>');
    t[53] = k2('/', '?');

    t[57] = k4(' ', ' ', ' ', ' ');
    t[86] = k2('<', '>');
    t
}

const fn build_uk_qwerty() -> [KeyLevels; TABLE_LEN] {
    let mut t = build_us_qwerty();
    t[3] = k2('2', '"');
    t[4] = k2('3', '£');
    t[5] = k4('4', '$', '€', '€');
    t[18] = k4('e', 'E', 'é', 'É');
    t[22] = k4('u', 'U', 'ú', 'Ú');
    t[23] = k4('i', 'I', 'í', 'Í');
    t[24] = k4('o', 'O', 'ó', 'Ó');
    t[30] = k4('a', 'A', 'á', 'Á');
    t[40] = k2('\'', '@');
    t[41] = k4('`', '¬', '¦', '¦');
    t[43] = k2('#', '~');
    t[46] = k4('c', 'C', 'ç', 'Ç');
    t[86] = k4('\\', '|', '|', '¦');
    t
}

const fn build_de_qwertz() -> [KeyLevels; TABLE_LEN] {
    let mut t = build_us_qwerty();
    t[2] = k2('1', '!');
    t[3] = k3('2', '"', '²');
    t[4] = k3('3', '§', '³');
    t[5] = k2('4', '$');
    t[6] = k2('5', '%');
    t[7] = k2('6', '&');
    t[8] = k3('7', '/', '{');
    t[9] = k3('8', '(', '[');
    t[10] = k3('9', ')', ']');
    t[11] = k3('0', '=', '}');
    t[12] = k4('ß', '?', '\\', '¿');
    t[13] = [dead(DeadKey::Acute), dead(DeadKey::Grave), NONE, NONE];

    t[16] = k3('q', 'Q', '@');
    t[18] = k3('e', 'E', '€');
    t[21] = k2('z', 'Z');
    t[26] = k2('ü', 'Ü');
    t[27] = k3('+', '*', '~');

    t[39] = k2('ö', 'Ö');
    t[40] = k2('ä', 'Ä');
    t[41] = [dead(DeadKey::Circumflex), ch('°'), NONE, NONE];
    t[43] = k2('#', '\'');

    t[44] = k2('y', 'Y');
    t[50] = k3('m', 'M', 'µ');
    t[51] = k2(',', ';');
    t[52] = k2('.', ':');
    t[53] = k2('-', '_');
    t[86] = k3('<', '>', '|');
    t
}

const fn build_fr_azerty() -> [KeyLevels; TABLE_LEN] {
    let mut t = build_us_qwerty();
    t[2] = k2('&', '1');
    t[3] = k3('é', '2', '~');
    t[4] = k3('"', '3', '#');
    t[5] = k3('\'', '4', '{');
    t[6] = k3('(', '5', '[');
    t[7] = k3('-', '6', '|');
    t[8] = k3('è', '7', '`');
    t[9] = k3('_', '8', '\\');
    t[10] = k3('ç', '9', '^');
    t[11] = k3('à', '0', '@');
    t[12] = k3(')', '°', ']');
    t[13] = k3('=', '+', '}');

    t[16] = k2('a', 'A');
    t[17] = k2('z', 'Z');
    t[18] = k3('e', 'E', '€');
    t[26] = [dead(DeadKey::Circumflex), dead(DeadKey::Diaeresis), NONE, NONE];
    t[27] = k3('$', '£', '¤');

    t[30] = k2('q', 'Q');
    t[39] = k2('m', 'M');
    t[40] = k2('ù', '%');
    t[41] = k2('²', '~');
    t[43] = k2('*', 'µ');

    t[44] = k2('w', 'W');
    t[50] = k2(',', '?');
    t[51] = k2(';', '.');
    t[52] = k2(':', '/');
    t[53] = k2('!', '§');
    t[86] = k2('<', '>');
    t
}

const fn build_nl_us_intl() -> [KeyLevels; TABLE_LEN] {
    let mut t = build_us_qwerty();
    t[2] = k4('1', '!', '¡', '¹');
    t[3] = k3('2', '@', '²');
    t[4] = k3('3', '#', '³');
    t[5] = k4('4', '$', '¤', '£');
    t[6] = k3('5', '%', '€');
    t[7] = [ch('6'), dead(DeadKey::Circumflex), ch('¼'), ch('^')];
    t[8] = k3('7', '&', '½');
    t[9] = k3('8', '*', '¾');
    t[10] = k3('9', '(', '‘');
    t[11] = k3('0', ')', '’');
    t[12] = k3('-', '_', '¥');
    t[13] = k4('=', '+', '×', '÷');

    t[16] = k4('q', 'Q', 'ä', 'Ä');
    t[17] = k4('w', 'W', 'å', 'Å');
    t[18] = k4('e', 'E', 'é', 'É');
    t[19] = k3('r', 'R', '®');
    t[20] = k4('t', 'T', 'þ', 'Þ');
    t[21] = k4('y', 'Y', 'ü', 'Ü');
    t[22] = k4('u', 'U', 'ú', 'Ú');
    t[23] = k4('i', 'I', 'í', 'Í');
    t[24] = k4('o', 'O', 'ó', 'Ó');
    t[25] = k4('p', 'P', 'ö', 'Ö');
    t[26] = k3('[', '{', '«');
    t[27] = k3(']', '}', '»');

    t[30] = k4('a', 'A', 'á', 'Á');
    t[31] = k4('s', 'S', 'ß', '§');
    t[32] = k4('d', 'D', 'ð', 'Ð');
    t[38] = k4('l', 'L', 'ø', 'Ø');
    t[39] = k4(';', ':', '¶', '°');
    t[40] = [dead(DeadKey::Acute), dead(DeadKey::Diaeresis), ch('´'), ch('¨')];
    t[41] = [dead(DeadKey::Grave), dead(DeadKey::Tilde), ch('`'), ch('~')];
    t[43] = k4('\\', '|', '¬', '¦');

    t[44] = k4('z', 'Z', 'æ', 'Æ');
    t[46] = k4('c', 'C', '©', '¢');
    t[49] = k4('n', 'N', 'ñ', 'Ñ');
    t[50] = k3('m', 'M', 'µ');
    t[51] = k4(',', '<', 'ç', 'Ç');
    t[53] = k3('/', '?', '¿');
    t[86] = k2('\\', '|');
    t
}

static US_QWERTY: [KeyLevels; TABLE_LEN] = build_us_qwerty();
static UK_QWERTY: [KeyLevels; TABLE_LEN] = build_uk_qwerty();
static DE_QWERTZ: [KeyLevels; TABLE_LEN] = build_de_qwertz();
static FR_AZERTY: [KeyLevels; TABLE_LEN] = build_fr_azerty();
static NL_US_INTL: [KeyLevels; TABLE_LEN] = build_nl_us_intl();

/// Return the 128-entry static keymap table for `layout`.
pub fn layout_table(layout: KeyboardLayout) -> &'static [KeyLevels; TABLE_LEN] {
    match layout {
        KeyboardLayout::UsQwerty => &US_QWERTY,
        KeyboardLayout::UkQwerty => &UK_QWERTY,
        KeyboardLayout::DeQwertz => &DE_QWERTZ,
        KeyboardLayout::FrAzerty => &FR_AZERTY,
        KeyboardLayout::NlUsIntl => &NL_US_INTL,
    }
}

/// Look up the `KeySym` for an evdev keycode under `layout` and `mods`.
///
/// Honors `AltGr` (levels 2/3 on non-US layouts), `Shift`, `CapsLock` (only flips level `0 <-> 1`
/// when both level-0 and level-1 entries are alphabetic characters), and `NumLock` for keypad digits.
pub fn lookup_key(layout: KeyboardLayout, evdev_code: u16, mods: ModifierState) -> KeySym {
    // Keypad operators work regardless of NumLock; keypad digits require NumLock.
    match evdev_code {
        55 => return ch('*'),
        74 => return ch('-'),
        78 => return ch('+'),
        98 => return ch('/'),
        71 if mods.num_lock => return ch('7'),
        72 if mods.num_lock => return ch('8'),
        73 if mods.num_lock => return ch('9'),
        75 if mods.num_lock => return ch('4'),
        76 if mods.num_lock => return ch('5'),
        77 if mods.num_lock => return ch('6'),
        79 if mods.num_lock => return ch('1'),
        80 if mods.num_lock => return ch('2'),
        81 if mods.num_lock => return ch('3'),
        82 if mods.num_lock => return ch('0'),
        83 if mods.num_lock => return ch('.'),
        _ => {}
    }

    let idx = evdev_code as usize;
    if idx >= TABLE_LEN {
        return NONE;
    }
    let levels = layout_table(layout)[idx];
    let alt_gr = mods.alt_gr(layout);
    let mut shift = mods.shift();

    if !alt_gr && mods.caps_lock {
        if let (KeySym::Char(lo), KeySym::Char(hi)) = (levels[0], levels[1]) {
            if lo.is_alphabetic() && hi.is_alphabetic() {
                shift = !shift;
            }
        }
    }

    let level = (usize::from(alt_gr) << 1) | usize::from(shift);
    levels[level]
}

/// Sorted `(dead_key as u8, base_char) -> composed_char` table for `O(log N)` binary search.
///
/// Entries MUST remain strictly ascending by `(dead, base)`! Verified by unit test.
pub static DEAD_KEY_COMPOSE_TABLE: &[((u8, char), char)] = &[
    // --- DeadKey::Acute (0) ---
    ((DeadKey::Acute as u8, ' '), '\''),
    ((DeadKey::Acute as u8, '\''), '\''),
    ((DeadKey::Acute as u8, 'A'), 'Á'),
    ((DeadKey::Acute as u8, 'C'), 'Ç'),
    ((DeadKey::Acute as u8, 'E'), 'É'),
    ((DeadKey::Acute as u8, 'I'), 'Í'),
    ((DeadKey::Acute as u8, 'L'), 'Ĺ'),
    ((DeadKey::Acute as u8, 'N'), 'Ń'),
    ((DeadKey::Acute as u8, 'O'), 'Ó'),
    ((DeadKey::Acute as u8, 'R'), 'Ŕ'),
    ((DeadKey::Acute as u8, 'S'), 'Ś'),
    ((DeadKey::Acute as u8, 'U'), 'Ú'),
    ((DeadKey::Acute as u8, 'W'), 'Ẃ'),
    ((DeadKey::Acute as u8, 'Y'), 'Ý'),
    ((DeadKey::Acute as u8, 'Z'), 'Ź'),
    ((DeadKey::Acute as u8, 'a'), 'á'),
    ((DeadKey::Acute as u8, 'c'), 'ç'),
    ((DeadKey::Acute as u8, 'e'), 'é'),
    ((DeadKey::Acute as u8, 'i'), 'í'),
    ((DeadKey::Acute as u8, 'l'), 'ĺ'),
    ((DeadKey::Acute as u8, 'n'), 'ń'),
    ((DeadKey::Acute as u8, 'o'), 'ó'),
    ((DeadKey::Acute as u8, 'r'), 'ŕ'),
    ((DeadKey::Acute as u8, 's'), 'ś'),
    ((DeadKey::Acute as u8, 'u'), 'ú'),
    ((DeadKey::Acute as u8, 'w'), 'ẃ'),
    ((DeadKey::Acute as u8, 'y'), 'ý'),
    ((DeadKey::Acute as u8, 'z'), 'ź'),
    ((DeadKey::Acute as u8, '´'), '´'),
    // --- DeadKey::Grave (1) ---
    ((DeadKey::Grave as u8, ' '), '`'),
    ((DeadKey::Grave as u8, 'A'), 'À'),
    ((DeadKey::Grave as u8, 'E'), 'È'),
    ((DeadKey::Grave as u8, 'I'), 'Ì'),
    ((DeadKey::Grave as u8, 'N'), 'Ǹ'),
    ((DeadKey::Grave as u8, 'O'), 'Ò'),
    ((DeadKey::Grave as u8, 'U'), 'Ù'),
    ((DeadKey::Grave as u8, 'W'), 'Ẁ'),
    ((DeadKey::Grave as u8, 'Y'), 'Ỳ'),
    ((DeadKey::Grave as u8, '`'), '`'),
    ((DeadKey::Grave as u8, 'a'), 'à'),
    ((DeadKey::Grave as u8, 'e'), 'è'),
    ((DeadKey::Grave as u8, 'i'), 'ì'),
    ((DeadKey::Grave as u8, 'n'), 'ǹ'),
    ((DeadKey::Grave as u8, 'o'), 'ò'),
    ((DeadKey::Grave as u8, 'u'), 'ù'),
    ((DeadKey::Grave as u8, 'w'), 'ẁ'),
    ((DeadKey::Grave as u8, 'y'), 'ỳ'),
    // --- DeadKey::Circumflex (2) ---
    ((DeadKey::Circumflex as u8, ' '), '^'),
    ((DeadKey::Circumflex as u8, '0'), '⁰'),
    ((DeadKey::Circumflex as u8, '1'), '¹'),
    ((DeadKey::Circumflex as u8, '2'), '²'),
    ((DeadKey::Circumflex as u8, '3'), '³'),
    ((DeadKey::Circumflex as u8, 'A'), 'Â'),
    ((DeadKey::Circumflex as u8, 'C'), 'Ĉ'),
    ((DeadKey::Circumflex as u8, 'E'), 'Ê'),
    ((DeadKey::Circumflex as u8, 'G'), 'Ĝ'),
    ((DeadKey::Circumflex as u8, 'H'), 'Ĥ'),
    ((DeadKey::Circumflex as u8, 'I'), 'Î'),
    ((DeadKey::Circumflex as u8, 'J'), 'Ĵ'),
    ((DeadKey::Circumflex as u8, 'O'), 'Ô'),
    ((DeadKey::Circumflex as u8, 'S'), 'Ŝ'),
    ((DeadKey::Circumflex as u8, 'U'), 'Û'),
    ((DeadKey::Circumflex as u8, 'W'), 'Ŵ'),
    ((DeadKey::Circumflex as u8, 'Y'), 'Ŷ'),
    ((DeadKey::Circumflex as u8, '^'), '^'),
    ((DeadKey::Circumflex as u8, 'a'), 'â'),
    ((DeadKey::Circumflex as u8, 'c'), 'ĉ'),
    ((DeadKey::Circumflex as u8, 'e'), 'ê'),
    ((DeadKey::Circumflex as u8, 'g'), 'ĝ'),
    ((DeadKey::Circumflex as u8, 'h'), 'ĥ'),
    ((DeadKey::Circumflex as u8, 'i'), 'î'),
    ((DeadKey::Circumflex as u8, 'j'), 'ĵ'),
    ((DeadKey::Circumflex as u8, 'o'), 'ô'),
    ((DeadKey::Circumflex as u8, 's'), 'ŝ'),
    ((DeadKey::Circumflex as u8, 'u'), 'û'),
    ((DeadKey::Circumflex as u8, 'w'), 'ŵ'),
    ((DeadKey::Circumflex as u8, 'y'), 'ŷ'),
    // --- DeadKey::Diaeresis (3) ---
    ((DeadKey::Diaeresis as u8, ' '), '"'),
    ((DeadKey::Diaeresis as u8, '"'), '"'),
    ((DeadKey::Diaeresis as u8, 'A'), 'Ä'),
    ((DeadKey::Diaeresis as u8, 'E'), 'Ë'),
    ((DeadKey::Diaeresis as u8, 'I'), 'Ï'),
    ((DeadKey::Diaeresis as u8, 'O'), 'Ö'),
    ((DeadKey::Diaeresis as u8, 'U'), 'Ü'),
    ((DeadKey::Diaeresis as u8, 'W'), 'Ẅ'),
    ((DeadKey::Diaeresis as u8, 'Y'), 'Ÿ'),
    ((DeadKey::Diaeresis as u8, 'a'), 'ä'),
    ((DeadKey::Diaeresis as u8, 'e'), 'ë'),
    ((DeadKey::Diaeresis as u8, 'i'), 'ï'),
    ((DeadKey::Diaeresis as u8, 'o'), 'ö'),
    ((DeadKey::Diaeresis as u8, 'u'), 'ü'),
    ((DeadKey::Diaeresis as u8, 'w'), 'ẅ'),
    ((DeadKey::Diaeresis as u8, 'y'), 'ÿ'),
    ((DeadKey::Diaeresis as u8, '¨'), '¨'),
    // --- DeadKey::Tilde (4) ---
    ((DeadKey::Tilde as u8, ' '), '~'),
    ((DeadKey::Tilde as u8, 'A'), 'Ã'),
    ((DeadKey::Tilde as u8, 'E'), 'Ẽ'),
    ((DeadKey::Tilde as u8, 'I'), 'Ĩ'),
    ((DeadKey::Tilde as u8, 'N'), 'Ñ'),
    ((DeadKey::Tilde as u8, 'O'), 'Õ'),
    ((DeadKey::Tilde as u8, 'U'), 'Ũ'),
    ((DeadKey::Tilde as u8, 'Y'), 'Ỹ'),
    ((DeadKey::Tilde as u8, 'a'), 'ã'),
    ((DeadKey::Tilde as u8, 'e'), 'ẽ'),
    ((DeadKey::Tilde as u8, 'i'), 'ĩ'),
    ((DeadKey::Tilde as u8, 'n'), 'ñ'),
    ((DeadKey::Tilde as u8, 'o'), 'õ'),
    ((DeadKey::Tilde as u8, 'u'), 'ũ'),
    ((DeadKey::Tilde as u8, 'y'), 'ỹ'),
    ((DeadKey::Tilde as u8, '~'), '~'),
    // --- DeadKey::Cedilla (5) ---
    ((DeadKey::Cedilla as u8, ' '), '¸'),
    ((DeadKey::Cedilla as u8, 'C'), 'Ç'),
    ((DeadKey::Cedilla as u8, 'G'), 'Ģ'),
    ((DeadKey::Cedilla as u8, 'K'), 'Ķ'),
    ((DeadKey::Cedilla as u8, 'L'), 'Ļ'),
    ((DeadKey::Cedilla as u8, 'N'), 'Ņ'),
    ((DeadKey::Cedilla as u8, 'R'), 'Ŗ'),
    ((DeadKey::Cedilla as u8, 'S'), 'Ş'),
    ((DeadKey::Cedilla as u8, 'T'), 'Ţ'),
    ((DeadKey::Cedilla as u8, 'c'), 'ç'),
    ((DeadKey::Cedilla as u8, 'g'), 'ģ'),
    ((DeadKey::Cedilla as u8, 'k'), 'ķ'),
    ((DeadKey::Cedilla as u8, 'l'), 'ļ'),
    ((DeadKey::Cedilla as u8, 'n'), 'ņ'),
    ((DeadKey::Cedilla as u8, 'r'), 'ŗ'),
    ((DeadKey::Cedilla as u8, 's'), 'ş'),
    ((DeadKey::Cedilla as u8, 't'), 'ţ'),
    // --- DeadKey::Ring (6) ---
    ((DeadKey::Ring as u8, ' '), '°'),
    ((DeadKey::Ring as u8, 'A'), 'Å'),
    ((DeadKey::Ring as u8, 'U'), 'Ů'),
    ((DeadKey::Ring as u8, 'a'), 'å'),
    ((DeadKey::Ring as u8, 'u'), 'ů'),
    ((DeadKey::Ring as u8, '°'), '°'),
    // --- DeadKey::Caron (7) ---
    ((DeadKey::Caron as u8, ' '), 'ˇ'),
    ((DeadKey::Caron as u8, 'C'), 'Č'),
    ((DeadKey::Caron as u8, 'D'), 'Ď'),
    ((DeadKey::Caron as u8, 'E'), 'Ě'),
    ((DeadKey::Caron as u8, 'L'), 'Ľ'),
    ((DeadKey::Caron as u8, 'N'), 'Ň'),
    ((DeadKey::Caron as u8, 'R'), 'Ř'),
    ((DeadKey::Caron as u8, 'S'), 'Š'),
    ((DeadKey::Caron as u8, 'T'), 'Ť'),
    ((DeadKey::Caron as u8, 'Z'), 'Ž'),
    ((DeadKey::Caron as u8, 'c'), 'č'),
    ((DeadKey::Caron as u8, 'd'), 'ď'),
    ((DeadKey::Caron as u8, 'e'), 'ě'),
    ((DeadKey::Caron as u8, 'l'), 'ľ'),
    ((DeadKey::Caron as u8, 'n'), 'ň'),
    ((DeadKey::Caron as u8, 'r'), 'ř'),
    ((DeadKey::Caron as u8, 's'), 'š'),
    ((DeadKey::Caron as u8, 't'), 'ť'),
    ((DeadKey::Caron as u8, 'z'), 'ž'),
];

/// Pure `O(log N)` binary-search lookup `(DeadKey, base_char) -> Option<char>`.
pub fn compose_dead_key(dead: DeadKey, base: char) -> Option<char> {
    let needle = (dead as u8, base);
    DEAD_KEY_COMPOSE_TABLE
        .binary_search_by_key(&needle, |&(k, _)| k)
        .ok()
        .map(|i| DEAD_KEY_COMPOSE_TABLE[i].1)
}
