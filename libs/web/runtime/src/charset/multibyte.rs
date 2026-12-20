//! The WHATWG Encoding Standard's multi-byte decoders and encoders: Shift_JIS, EUC-JP,
//! ISO-2022-JP, EUC-KR, Big5, GBK and gb18030.
//!
//! A stateless decoder is one step function, from the bytes at hand to the next character
//! and the bytes it took; taking fewer than it looked at is the standard's "prepend the
//! byte to the queue". One loop around it handles chunk ends and errors.
use makepad_web_types::charset::{jis0208, jis0208_entries, shift_jis_pair};
use std::sync::OnceLock;

use super::{cjk_tables, Charset};

/// A forward index: code point (its low 16 bits) by pointer, 0 where there is none.
struct Index {
    base64: &'static str,
    table: OnceLock<Box<[u16]>>,
}

impl Index {
    const fn new(base64: &'static str) -> Self {
        Self { base64, table: OnceLock::new() }
    }

    fn table(&self) -> &[u16] {
        self.table.get_or_init(|| {
            let raw = makepad_base64::base64_decode(self.base64.as_bytes()).expect("valid index table");
            raw.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect()
        })
    }

    fn code_point(&self, pointer: usize) -> Option<u32> {
        self.table().get(pointer).copied().filter(|&cp| cp != 0).map(u32::from)
    }
}

static JIS0212: Index = Index::new(cjk_tables::JIS0212);
static EUC_KR: Index = Index::new(cjk_tables::EUC_KR);
static BIG5: Index = Index::new(cjk_tables::BIG5);
static GB18030: Index = Index::new(cjk_tables::GB18030);

/// Big5 reaches into plane 2: a bit per pointer says the code point is `0x20000` higher.
fn big5_code_point(pointer: usize) -> Option<u32> {
    static PLANE2: OnceLock<Vec<u8>> = OnceLock::new();
    let plane2 = PLANE2.get_or_init(|| {
        makepad_base64::base64_decode(cjk_tables::BIG5_PLANE2.as_bytes()).expect("valid index table")
    });
    let high = plane2.get(pointer / 8).is_some_and(|byte| byte & (1 << (pointer % 8)) != 0);
    match BIG5.table().get(pointer).copied()? {
        low if high => Some(0x20000 + u32::from(low)),
        0 => None,
        low => Some(u32::from(low)),
    }
}

/// The code point of a gb18030 four-byte pointer.
fn gb18030_ranges_code_point(pointer: u32) -> Option<u32> {
    if (pointer > 39419 && pointer < 189000) || pointer > 1237575 {
        return None;
    }
    if pointer == 7457 {
        return Some(0xE7C7);
    }
    let ranges = &cjk_tables::GB18030_RANGES;
    let (first, code_point) = ranges[ranges.partition_point(|&(first, _)| first <= pointer) - 1];
    Some(code_point + pointer - first)
}

/// What the next bytes of a stateless decoder are.
enum Unit {
    Char(char),
    /// Big5 has four pointers that name two code points each.
    Pair(char, char),
    Error,
    /// A sequence the input ends inside.
    Short,
}

fn scalar(code_point: Option<u32>) -> Option<char> {
    code_point.and_then(char::from_u32)
}

/// A two-byte sequence: an unmapped one with an ASCII trail leaves the trail to be read again.
fn two_bytes(ch: Option<char>, trail: u8) -> (Unit, usize) {
    match ch {
        Some(ch) => (Unit::Char(ch), 2),
        None => (Unit::Error, if trail < 0x80 { 1 } else { 2 }),
    }
}

fn next_shift_jis(bytes: &[u8]) -> (Unit, usize) {
    let lead = bytes[0];
    match lead {
        0x00..=0x80 => (Unit::Char(lead.into()), 1),
        0xA1..=0xDF => match char::from_u32(0xFF61 + u32::from(lead - 0xA1)) {
            Some(ch) => (Unit::Char(ch), 1),
            None => (Unit::Error, 1),
        },
        0x81..=0x9F | 0xE0..=0xFC => {
            let Some(&trail) = bytes.get(1) else { return (Unit::Short, 1) };
            two_bytes(shift_jis_pair(lead, trail), trail)
        }
        _ => (Unit::Error, 1),
    }
}

fn next_euc_jp(bytes: &[u8]) -> (Unit, usize) {
    let lead = bytes[0];
    if lead < 0x80 {
        return (Unit::Char(lead.into()), 1);
    }
    if lead != 0x8E && lead != 0x8F && !(0xA1..=0xFE).contains(&lead) {
        return (Unit::Error, 1);
    }
    let Some(&next) = bytes.get(1) else { return (Unit::Short, 1) };
    if lead == 0x8E && (0xA1..=0xDF).contains(&next) {
        return two_bytes(char::from_u32(0xFF61 + u32::from(next - 0xA1)), next);
    }
    let (lead, trail, used) = if lead == 0x8F && (0xA1..=0xFE).contains(&next) {
        let Some(&trail) = bytes.get(2) else { return (Unit::Short, 2) };
        (next, trail, 3)
    } else {
        (lead, next, 2)
    };
    let ch = ((0xA1..=0xFE).contains(&lead) && (0xA1..=0xFE).contains(&trail))
        .then(|| usize::from(lead - 0xA1) * 94 + usize::from(trail - 0xA1))
        .and_then(|pointer| scalar(if used == 3 { JIS0212.code_point(pointer) } else { jis0208(pointer) }));
    match ch {
        Some(ch) => (Unit::Char(ch), used),
        None => (Unit::Error, if trail < 0x80 { used - 1 } else { used }),
    }
}

fn next_euc_kr(bytes: &[u8]) -> (Unit, usize) {
    let lead = bytes[0];
    match lead {
        0x00..=0x7F => (Unit::Char(lead.into()), 1),
        0x81..=0xFE => {
            let Some(&trail) = bytes.get(1) else { return (Unit::Short, 1) };
            let ch = (0x41..=0xFE).contains(&trail)
                .then(|| usize::from(lead - 0x81) * 190 + usize::from(trail - 0x41))
                .and_then(|pointer| scalar(EUC_KR.code_point(pointer)));
            two_bytes(ch, trail)
        }
        _ => (Unit::Error, 1),
    }
}

fn next_big5(bytes: &[u8]) -> (Unit, usize) {
    let lead = bytes[0];
    match lead {
        0x00..=0x7F => (Unit::Char(lead.into()), 1),
        0x81..=0xFE => {
            let Some(&trail) = bytes.get(1) else { return (Unit::Short, 1) };
            let pointer = matches!(trail, 0x40..=0x7E | 0xA1..=0xFE).then(|| {
                let offset = if trail < 0x7F { 0x40 } else { 0x62 };
                usize::from(lead - 0x81) * 157 + usize::from(trail - offset)
            });
            let pair = match pointer {
                Some(1133) => Some(('\u{CA}', '\u{304}')),
                Some(1135) => Some(('\u{CA}', '\u{30C}')),
                Some(1164) => Some(('\u{EA}', '\u{304}')),
                Some(1166) => Some(('\u{EA}', '\u{30C}')),
                _ => None,
            };
            if let Some((first, second)) = pair {
                return (Unit::Pair(first, second), 2);
            }
            two_bytes(pointer.and_then(|pointer| scalar(big5_code_point(pointer))), trail)
        }
        _ => (Unit::Error, 1),
    }
}

/// GBK decodes as gb18030: two bytes by index, four by range.
fn next_gb18030(bytes: &[u8]) -> (Unit, usize) {
    let lead = bytes[0];
    match lead {
        0x00..=0x7F => return (Unit::Char(lead.into()), 1),
        0x80 => return (Unit::Char('\u{20AC}'), 1),
        0xFF => return (Unit::Error, 1),
        _ => {}
    }
    let Some(&second) = bytes.get(1) else { return (Unit::Short, 1) };
    if !second.is_ascii_digit() {
        let ch = matches!(second, 0x40..=0x7E | 0x80..=0xFE).then(|| {
            let offset = if second < 0x7F { 0x40 } else { 0x41 };
            usize::from(lead - 0x81) * 190 + usize::from(second - offset)
        }).and_then(|pointer| scalar(GB18030.code_point(pointer)));
        return two_bytes(ch, second);
    }
    let Some(&third) = bytes.get(2) else { return (Unit::Short, 2) };
    if !(0x81..=0xFE).contains(&third) {
        return (Unit::Error, 1);
    }
    let Some(&fourth) = bytes.get(3) else { return (Unit::Short, 3) };
    if !fourth.is_ascii_digit() {
        return (Unit::Error, 1);
    }
    let pointer = ((u32::from(lead - 0x81) * 10 + u32::from(second - 0x30)) * 126
        + u32::from(third - 0x81)) * 10 + u32::from(fourth - 0x30);
    match scalar(gb18030_ranges_code_point(pointer)) {
        Some(ch) => (Unit::Char(ch), 4),
        None => (Unit::Error, 4),
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
enum JisMode { #[default] Ascii, Roman, Katakana, Kanji }

/// What an ISO-2022-JP stream carries from one chunk to the next.
#[derive(Default)]
pub(crate) struct Iso2022Jp {
    mode: JisMode,
    /// Set by an escape sequence; a second one with no text between is an error.
    switched: bool,
}

/// Escape sequences switch between ASCII, JIS Roman, half-width katakana and two-byte
/// JIS X 0208.
fn decode_iso_2022_jp(bytes: &[u8], state: &mut Iso2022Jp, last: bool, fatal: bool) -> Result<(String, usize), ()> {
    let mut out = String::with_capacity(bytes.len());
    let error = |out: &mut String| {
        out.push('\u{FFFD}');
        if fatal { Err(()) } else { Ok(()) }
    };
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let cut_off = match bytes[i..] {
            [0x1B] | [0x1B, b'(' | b'$'] => true,
            [lead] => state.mode == JisMode::Kanji && (0x21..=0x7E).contains(&lead),
            _ => false,
        };
        if cut_off && !last { break; }
        i += 1;
        if b == 0x1B {
            let next = match (bytes.get(i), bytes.get(i + 1)) {
                (Some(b'('), Some(b'B')) => Some(JisMode::Ascii),
                (Some(b'('), Some(b'J')) => Some(JisMode::Roman),
                (Some(b'('), Some(b'I')) => Some(JisMode::Katakana),
                (Some(b'$'), Some(b'@' | b'B')) => Some(JisMode::Kanji),
                _ => None,
            };
            match next {
                Some(next) => {
                    state.mode = next;
                    i += 2;
                    if state.switched { error(&mut out)?; }
                    state.switched = true;
                }
                // Not an escape sequence: the bytes after ESC are read again.
                None => {
                    state.switched = false;
                    error(&mut out)?;
                }
            }
            continue;
        }
        state.switched = false;
        let ch = match state.mode {
            JisMode::Ascii => (b < 0x80 && b != 0x0E && b != 0x0F).then_some(b as char),
            JisMode::Roman => match b {
                0x5C => Some('\u{A5}'),
                0x7E => Some('\u{203E}'),
                _ => (b < 0x80 && b != 0x0E && b != 0x0F).then_some(b as char),
            },
            JisMode::Katakana => (0x21..=0x5F).contains(&b).then(|| char::from_u32(0xFF61 + u32::from(b - 0x21))).flatten(),
            JisMode::Kanji if (0x21..=0x7E).contains(&b) => match bytes.get(i) {
                // A lead byte cut off by an escape or the end of input.
                None | Some(0x1B) => None,
                Some(&trail) => {
                    i += 1;
                    (0x21..=0x7E).contains(&trail).then(|| usize::from(b - 0x21) * 94 + usize::from(trail - 0x21))
                        .and_then(|pointer| scalar(jis0208(pointer)))
                }
            },
            JisMode::Kanji => None,
        };
        match ch {
            Some(ch) => out.push(ch),
            None => error(&mut out)?,
        }
    }
    Ok((out, i))
}

/// Whether `decode_multi_byte` decodes this encoding.
pub(crate) fn is_multi_byte(charset: Charset) -> bool {
    matches!(charset, Charset::ShiftJis | Charset::EucJp | Charset::Iso2022Jp | Charset::EucKr
        | Charset::Big5 | Charset::Gbk | Charset::Gb18030)
}

/// The text of a chunk and the bytes of it used: unless `last`, a sequence the chunk ends
/// inside is left for the next one. `state` is only used by ISO-2022-JP. An error fails a
/// `fatal` decode and is U+FFFD otherwise. `charset` must be `is_multi_byte`.
pub(crate) fn decode_multi_byte(bytes: &[u8], charset: Charset, state: &mut Iso2022Jp, last: bool, fatal: bool) -> Result<(String, usize), ()> {
    let next: fn(&[u8]) -> (Unit, usize) = match charset {
        Charset::ShiftJis => next_shift_jis,
        Charset::EucJp => next_euc_jp,
        Charset::EucKr => next_euc_kr,
        Charset::Big5 => next_big5,
        Charset::Gbk | Charset::Gb18030 => next_gb18030,
        Charset::Iso2022Jp => return decode_iso_2022_jp(bytes, state, last, fatal),
        _ => return Err(()),
    };
    // Two bytes become at most four of UTF-8, and a bad byte three.
    let mut out = String::with_capacity(bytes.len() + bytes.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        let (unit, used) = next(&bytes[i..]);
        match unit {
            Unit::Char(ch) => out.push(ch),
            Unit::Pair(first, second) => out.extend([first, second]),
            Unit::Short if !last => break,
            _ if fatal => return Err(()),
            Unit::Short => {
                out.push('\u{FFFD}');
                return Ok((out, bytes.len()));
            }
            Unit::Error => out.push('\u{FFFD}'),
        }
        i += used;
    }
    Ok((out, i))
}

/// A reverse index: the pointer of each code point, by code point.
struct Pointers(Vec<(u32, u16)>);

impl Pointers {
    /// `entries` in the order they are preferred when a code point has several pointers.
    fn new(entries: impl Iterator<Item = (usize, Option<u32>)>) -> Self {
        let mut list: Vec<(u32, u16)> = entries
            .filter_map(|(pointer, cp)| Some((cp?, pointer as u16)))
            .collect();
        list.sort_by_key(|&(cp, _)| cp);
        list.dedup_by_key(|&mut (cp, _)| cp);
        Self(list)
    }

    fn get(&self, ch: char) -> Option<usize> {
        let at = self.0.binary_search_by_key(&u32::from(ch), |&(cp, _)| cp).ok()?;
        Some(usize::from(self.0[at].1))
    }
}

fn index_pointers(index: &Index, pointers: impl Iterator<Item = usize>) -> Pointers {
    Pointers::new(pointers.map(|pointer| (pointer, index.code_point(pointer))))
}

fn jis0208_pointer(ch: char) -> Option<usize> {
    static TABLE: OnceLock<Pointers> = OnceLock::new();
    TABLE.get_or_init(|| Pointers::new(jis0208_entries())).get(ch)
}

/// Shift_JIS skips the duplicate rows 8272..=8835 so the later IBM positions win.
fn shift_jis_pointer(ch: char) -> Option<usize> {
    static TABLE: OnceLock<Pointers> = OnceLock::new();
    TABLE.get_or_init(|| Pointers::new(jis0208_entries().filter(|&(p, _)| !(8272..8836).contains(&p)))).get(ch)
}

fn euc_kr_pointer(ch: char) -> Option<usize> {
    static TABLE: OnceLock<Pointers> = OnceLock::new();
    TABLE.get_or_init(|| index_pointers(&EUC_KR, 0..EUC_KR.table().len())).get(ch)
}

/// Big5 encodes without the Hong Kong rows before lead `0xA1`, and takes the last pointer
/// of the six code points the standard names.
fn big5_pointer(ch: char) -> Option<usize> {
    static TABLE: OnceLock<Pointers> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let first = (0xA1 - 0x81) * 157;
        let end = BIG5.table().len();
        let preferred = (first..end).rev()
            .filter(|&p| matches!(big5_code_point(p), Some(0x2550 | 0x255E | 0x2561 | 0x256A | 0x5341 | 0x5345)));
        Pointers::new(preferred.chain(first..end).map(|p| (p, big5_code_point(p))))
    });
    table.get(ch)
}

fn gb18030_pointer(ch: char) -> Option<usize> {
    static TABLE: OnceLock<Pointers> = OnceLock::new();
    TABLE.get_or_init(|| index_pointers(&GB18030, 0..GB18030.table().len())).get(ch)
}

/// The private use code points GB18030-2005 gave the characters that GB18030-2022 moved;
/// they still encode to the two bytes they had.
const GB18030_MOVED: [(u16, [u8; 2]); 18] = [
    (0xE78D, [0xA6, 0xD9]), (0xE78E, [0xA6, 0xDA]), (0xE78F, [0xA6, 0xDB]), (0xE790, [0xA6, 0xDC]),
    (0xE791, [0xA6, 0xDD]), (0xE792, [0xA6, 0xDE]), (0xE793, [0xA6, 0xDF]), (0xE794, [0xA6, 0xEC]),
    (0xE795, [0xA6, 0xED]), (0xE796, [0xA6, 0xF3]), (0xE81E, [0xFE, 0x59]), (0xE826, [0xFE, 0x61]),
    (0xE82B, [0xFE, 0x66]), (0xE82C, [0xFE, 0x67]), (0xE832, [0xFE, 0x6D]), (0xE843, [0xFE, 0x7E]),
    (0xE854, [0xFE, 0x90]), (0xE864, [0xFE, 0xA0]),
];

/// One character in a stateless multi-byte encoding, appended to `out`; `false` if the
/// encoding has no such character. ASCII has been handled.
pub(super) fn encode_multi_byte(ch: char, charset: Charset, out: &mut Vec<u8>) -> bool {
    let code_point = u32::from(ch);
    let pair = |out: &mut Vec<u8>, lead: usize, trail: usize| {
        out.extend([lead as u8, trail as u8]);
        true
    };
    match charset {
        Charset::ShiftJis | Charset::EucJp => {
            let shift_jis = charset == Charset::ShiftJis;
            match code_point {
                0x80 if shift_jis => out.push(0x80),
                0xA5 => out.push(0x5C),
                0x203E => out.push(0x7E),
                0xFF61..=0xFF9F => {
                    if !shift_jis { out.push(0x8E); }
                    out.push((code_point - 0xFF61 + 0xA1) as u8);
                }
                _ => {
                    let ch = if ch == '\u{2212}' { '\u{FF0D}' } else { ch };
                    let pointer = if shift_jis { shift_jis_pointer(ch) } else { jis0208_pointer(ch) };
                    let Some(pointer) = pointer else { return false };
                    if shift_jis {
                        let (lead, trail) = (pointer / 188, pointer % 188);
                        return pair(out, lead + if lead < 0x1F { 0x81 } else { 0xC1 },
                            trail + if trail < 0x3F { 0x40 } else { 0x41 });
                    }
                    // A pointer past the 94 rows has no EUC-JP bytes.
                    if pointer >= 94 * 94 { return false; }
                    return pair(out, pointer / 94 + 0xA1, pointer % 94 + 0xA1);
                }
            }
            true
        }
        Charset::EucKr => match euc_kr_pointer(ch) {
            Some(pointer) => pair(out, pointer / 190 + 0x81, pointer % 190 + 0x41),
            None => false,
        },
        Charset::Big5 => match big5_pointer(ch) {
            Some(pointer) => {
                let trail = pointer % 157;
                pair(out, pointer / 157 + 0x81, trail + if trail < 0x3F { 0x40 } else { 0x62 })
            }
            None => false,
        },
        Charset::Gbk | Charset::Gb18030 => {
            if ch == '\u{E5E5}' { return false; }
            if charset == Charset::Gbk && ch == '\u{20AC}' {
                out.push(0x80);
                return true;
            }
            if let Some(&(_, bytes)) = GB18030_MOVED.iter().find(|&&(moved, _)| u32::from(moved) == code_point) {
                out.extend(bytes);
                return true;
            }
            if let Some(pointer) = gb18030_pointer(ch) {
                let trail = pointer % 190;
                return pair(out, pointer / 190 + 0x81, trail + if trail < 0x3F { 0x40 } else { 0x41 });
            }
            if charset == Charset::Gbk { return false; }
            let pointer = if code_point == 0xE7C7 {
                7457
            } else {
                let ranges = &cjk_tables::GB18030_RANGES;
                let (first, start) = ranges[ranges.partition_point(|&(_, start)| start <= code_point) - 1];
                first + code_point - start
            };
            out.extend([
                (pointer / 12600 + 0x81) as u8,
                (pointer % 12600 / 1260 + 0x30) as u8,
                (pointer % 1260 / 10 + 0x81) as u8,
                (pointer % 10 + 0x30) as u8,
            ]);
            true
        }
        _ => false,
    }
}

/// The full-width katakana of U+FF61..=U+FF9F, which ISO-2022-JP cannot write half-width.
const FULL_WIDTH_KATAKANA: &str = "。「」、・ヲァィゥェォャュョッーアイウエオカキクケコサシスセソタチツテトナニヌネノハヒフヘホマミムメモヤユヨラリルレロワン゛゜";

/// The ISO-2022-JP encoder, which carries the set the last escape sequence chose.
#[derive(Default)]
pub(super) struct Iso2022JpEncoder {
    mode: JisMode,
}

impl Iso2022JpEncoder {
    fn switch(&mut self, mode: JisMode, out: &mut Vec<u8>) {
        if self.mode != mode {
            self.mode = mode;
            out.extend_from_slice(match mode {
                JisMode::Roman => b"\x1B(J",
                JisMode::Kanji => b"\x1B$B",
                _ => b"\x1B(B",
            });
        }
    }

    /// Appends `ch`, or returns the code point to report for it as unmappable. The output
    /// is then in a state where ASCII can follow.
    pub(super) fn encode(&mut self, ch: char, out: &mut Vec<u8>) -> Option<char> {
        if matches!(ch, '\x0E' | '\x0F' | '\x1B') {
            if self.mode == JisMode::Kanji { self.switch(JisMode::Ascii, out); }
            return Some('\u{FFFD}');
        }
        if ch.is_ascii() {
            if !(self.mode == JisMode::Roman && ch != '\\' && ch != '~') {
                self.switch(JisMode::Ascii, out);
            }
            out.push(ch as u8);
            return None;
        }
        if ch == '\u{A5}' || ch == '\u{203E}' {
            self.switch(JisMode::Roman, out);
            out.push(if ch == '\u{A5}' { 0x5C } else { 0x7E });
            return None;
        }
        let mapped = match ch {
            '\u{2212}' => '\u{FF0D}',
            '\u{FF61}'..='\u{FF9F}' => {
                FULL_WIDTH_KATAKANA.chars().nth((u32::from(ch) - 0xFF61) as usize).unwrap_or(ch)
            }
            _ => ch,
        };
        let Some(pointer) = jis0208_pointer(mapped).filter(|&p| p < 94 * 94) else {
            if self.mode == JisMode::Kanji { self.switch(JisMode::Ascii, out); }
            return Some(mapped);
        };
        self.switch(JisMode::Kanji, out);
        out.extend([(pointer / 94 + 0x21) as u8, (pointer % 94 + 0x21) as u8]);
        None
    }

    /// The end of the stream returns to ASCII.
    pub(super) fn finish(&mut self, out: &mut Vec<u8>) {
        self.switch(JisMode::Ascii, out);
    }
}
