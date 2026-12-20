use alloc::string::String;
use fs_common::binary::is_valid_entry_name;

// FAT short names have no code-page field. Use the original DOS OEM code page.
const OEM_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■ ";

fn oem(byte: u8) -> char {
    if byte < 128 {
        char::from(byte)
    } else {
        OEM_HIGH
            .chars()
            .nth(usize::from(byte - 128))
            .unwrap_or(char::REPLACEMENT_CHARACTER)
    }
}

pub fn label(raw: &[u8]) -> String {
    let len = raw
        .iter()
        .rposition(|&b| b != b' ' && b != 0)
        .map_or(0, |i| i + 1);
    raw[..len].iter().copied().map(oem).collect()
}

pub fn short_name(slot: &[u8; 32]) -> String {
    let mut stem = [0; 8];
    stem.copy_from_slice(&slot[..8]);
    if stem[0] == 5 {
        stem[0] = 0xe5;
    }
    let mut name = label(&stem);
    let mut ext = label(&slot[8..11]);
    if slot[12] & 8 != 0 {
        name = name.to_lowercase();
    }
    if slot[12] & 16 != 0 {
        ext = ext.to_lowercase();
    }
    if !ext.is_empty() {
        name.push('.');
        name.push_str(&ext);
    }
    name
}

pub struct LongName {
    units: [u16; 260],
    length: usize,
    remaining: u8,
    checksum: u8,
}

impl LongName {
    pub fn new() -> Self {
        Self {
            units: [0; 260],
            length: 0,
            remaining: 0,
            checksum: 0,
        }
    }

    pub fn clear(&mut self) {
        self.length = 0;
    }

    pub fn push(&mut self, slot: &[u8; 32]) {
        let seq = slot[0] & !0x40;
        if !(1..=20).contains(&seq) || slot[12] != 0 || slot[26..28] != [0, 0] {
            self.clear();
            return;
        }
        if slot[0] & 0x40 != 0 {
            self.remaining = seq;
            self.checksum = slot[13];
            self.length = usize::from(seq) * 13;
        }
        if self.length == 0 || self.remaining != seq || self.checksum != slot[13] {
            self.clear();
            return;
        }
        let start = usize::from(seq - 1) * 13;
        for (i, off) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
            .iter()
            .copied()
            .enumerate()
        {
            self.units[start + i] = u16::from_le_bytes([slot[off], slot[off + 1]]);
        }
        self.remaining -= 1;
    }

    pub fn take(&mut self, short: &[u8]) -> Option<String> {
        let len = core::mem::take(&mut self.length);
        if len == 0
            || self.remaining != 0
            || self.checksum
                != short
                    .iter()
                    .fold(0u8, |s, b| s.rotate_right(1).wrapping_add(*b))
        {
            return None;
        }
        let units = &self.units[..len];
        let end = units.iter().position(|u| *u == 0).unwrap_or(len);
        if end > 255 || (end < len && units[end + 1..].iter().any(|u| *u != 0xffff)) {
            return None;
        }
        String::from_utf16(&units[..end])
            .ok()
            .filter(|s| is_valid_entry_name(s))
    }
}
