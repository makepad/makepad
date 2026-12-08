//! CSS Syntax 3 byte stream decoding. Labels use the Encoding Standard.
mod indexes;

#[derive(Clone, Copy)]
enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    ShiftJis,
    Single(&'static [u16; 128]),
}

fn encoding(label: &str) -> Option<Encoding> {
    let label = label.trim_matches([' ', '\t', '\r', '\n', '\x0c']).to_ascii_lowercase();
    Some(match label.as_str() {
        "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8" | "utf-8" | "utf8" | "x-unicode20utf8" => Encoding::Utf8,
        "utf-16" | "utf-16le" | "csunicode" | "iso-10646-ucs-2" | "ucs-2" | "unicode" | "unicodefeff" => Encoding::Utf16Le,
        "utf-16be" | "unicodefffe" => Encoding::Utf16Be,
        "ansi_x3.4-1968" | "ascii" | "cp1252" | "cp819" | "csisolatin1" | "ibm819" | "iso-8859-1" | "iso-ir-100"
        | "iso8859-1" | "iso88591" | "iso_8859-1" | "iso_8859-1:1987" | "l1" | "latin1" | "us-ascii"
        | "windows-1252" | "x-cp1252" => Encoding::Single(&indexes::WINDOWS_1252),
        "866" | "cp866" | "csibm866" | "ibm866" => Encoding::Single(&indexes::IBM866),
        "csisolatin2" | "iso-8859-2" | "iso-ir-101" | "iso8859-2" | "iso88592" | "iso_8859-2" | "iso_8859-2:1987"
        | "l2" | "latin2" => Encoding::Single(&indexes::ISO_8859_2),
        "csisolatin3" | "iso-8859-3" | "iso-ir-109" | "iso8859-3" | "iso88593" | "iso_8859-3" | "iso_8859-3:1988"
        | "l3" | "latin3" => Encoding::Single(&indexes::ISO_8859_3),
        "csisolatin4" | "iso-8859-4" | "iso-ir-110" | "iso8859-4" | "iso88594" | "iso_8859-4" | "iso_8859-4:1988"
        | "l4" | "latin4" => Encoding::Single(&indexes::ISO_8859_4),
        "csisolatincyrillic" | "cyrillic" | "iso-8859-5" | "iso-ir-144" | "iso8859-5" | "iso88595" | "iso_8859-5"
        | "iso_8859-5:1988" => Encoding::Single(&indexes::ISO_8859_5),
        "arabic" | "asmo-708" | "csiso88596e" | "csiso88596i" | "csisolatinarabic" | "ecma-114" | "iso-8859-6"
        | "iso-8859-6-e" | "iso-8859-6-i" | "iso-ir-127" | "iso8859-6" | "iso88596" | "iso_8859-6"
        | "iso_8859-6:1987" => Encoding::Single(&indexes::ISO_8859_6),
        "csisolatingreek" | "ecma-118" | "elot_928" | "greek" | "greek8" | "iso-8859-7" | "iso-ir-126"
        | "iso8859-7" | "iso88597" | "iso_8859-7" | "iso_8859-7:1987" | "sun_eu_greek" => Encoding::Single(&indexes::ISO_8859_7),
        "csiso88598e" | "csisolatinhebrew" | "hebrew" | "iso-8859-8" | "iso-8859-8-e" | "iso-ir-138" | "iso8859-8"
        | "iso88598" | "iso_8859-8" | "iso_8859-8:1988" | "visual" => Encoding::Single(&indexes::ISO_8859_8),
        "csiso88598i" | "iso-8859-8-i" | "logical" => Encoding::Single(&indexes::ISO_8859_8),
        "csisolatin6" | "iso-8859-10" | "iso-ir-157" | "iso8859-10" | "iso885910" | "l6" | "latin6" => Encoding::Single(&indexes::ISO_8859_10),
        "iso-8859-13" | "iso8859-13" | "iso885913" => Encoding::Single(&indexes::ISO_8859_13),
        "iso-8859-14" | "iso8859-14" | "iso885914" => Encoding::Single(&indexes::ISO_8859_14),
        "csisolatin9" | "iso-8859-15" | "iso8859-15" | "iso885915" | "iso_8859-15" | "l9" => Encoding::Single(&indexes::ISO_8859_15),
        "iso-8859-16" => Encoding::Single(&indexes::ISO_8859_16),
        "cskoi8r" | "koi" | "koi8" | "koi8-r" | "koi8_r" => Encoding::Single(&indexes::KOI8_R),
        "koi8-ru" | "koi8-u" => Encoding::Single(&indexes::KOI8_U),
        "csmacintosh" | "mac" | "macintosh" | "x-mac-roman" => Encoding::Single(&indexes::MACINTOSH),
        "dos-874" | "iso-8859-11" | "iso8859-11" | "iso885911" | "tis-620" | "windows-874" => Encoding::Single(&indexes::WINDOWS_874),
        "cp1250" | "windows-1250" | "x-cp1250" => Encoding::Single(&indexes::WINDOWS_1250),
        "cp1251" | "windows-1251" | "x-cp1251" => Encoding::Single(&indexes::WINDOWS_1251),
        "cp1253" | "windows-1253" | "x-cp1253" => Encoding::Single(&indexes::WINDOWS_1253),
        "cp1254" | "csisolatin5" | "iso-8859-9" | "iso-ir-148" | "iso8859-9" | "iso88599" | "iso_8859-9"
        | "iso_8859-9:1989" | "l5" | "latin5" | "windows-1254" | "x-cp1254" => Encoding::Single(&indexes::WINDOWS_1254),
        "cp1255" | "windows-1255" | "x-cp1255" => Encoding::Single(&indexes::WINDOWS_1255),
        "cp1256" | "windows-1256" | "x-cp1256" => Encoding::Single(&indexes::WINDOWS_1256),
        "cp1257" | "windows-1257" | "x-cp1257" => Encoding::Single(&indexes::WINDOWS_1257),
        "cp1258" | "windows-1258" | "x-cp1258" => Encoding::Single(&indexes::WINDOWS_1258),
        "x-mac-cyrillic" | "x-mac-ukrainian" => Encoding::Single(&indexes::X_MAC_CYRILLIC),
        "csshiftjis" | "ms932" | "ms_kanji" | "shift-jis" | "shift_jis" | "sjis" | "windows-31j" | "x-sjis" => Encoding::ShiftJis,
        _ => return None,
    })
}

fn declared_encoding(bytes: &[u8]) -> Option<Encoding> {
    let head = bytes[..bytes.len().min(1024)].strip_prefix(b"@charset \"")?;
    let end = head.iter().position(|&b| b == b'"')?;
    if head.get(end + 1) != Some(&b';') { return None; }
    match encoding(std::str::from_utf8(&head[..end]).ok()?)? {
        Encoding::Utf16Le | Encoding::Utf16Be => Some(Encoding::Utf8),
        enc => Some(enc),
    }
}

fn shift_jis(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len());
    let mut input = bytes.iter().copied().peekable();
    while let Some(lead) = input.next() {
        let scalar = match lead {
            0..=0x80 => u32::from(lead),
            0xa1..=0xdf => 0xff61 + u32::from(lead - 0xa1),
            0x81..=0x9f | 0xe0..=0xfc => {
                let Some(&trail) = input.peek() else { result.push(char::REPLACEMENT_CHARACTER); break };
                let cp = if matches!(trail, 0x40..=0x7e | 0x80..=0xfc) {
                    let row = lead - if lead < 0xa0 { 0x81 } else { 0xc1 };
                    let col = trail - if trail < 0x7f { 0x40 } else { 0x41 };
                    let pointer = usize::from(row) * 188 + usize::from(col);
                    match pointer {
                        8836..=10715 => 0xe000 + (pointer - 8836) as u32,
                        p => indexes::JIS0208.get(if p < 8836 { p } else { p - 1880 })
                            .copied().map_or(0, u32::from),
                    }
                } else { 0 };
                if cp != 0 || !trail.is_ascii() { input.next(); }
                if cp == 0 { 0xfffd } else { cp }
            }
            _ => 0xfffd,
        };
        result.push(char::from_u32(scalar).unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    result
}

/// Decodes a stylesheet using its BOM, transport label, leading charset declaration,
/// or environment encoding, in that order. UTF-8 is the default.
pub fn decode_stylesheet_bytes(bytes: &[u8], http_charset: Option<&str>, fallback_charset: Option<&str>) -> String {
    let (bytes, enc) = if let Some(b) = bytes.strip_prefix(b"\xef\xbb\xbf") {
        (b, Encoding::Utf8)
    } else if let Some(b) = bytes.strip_prefix(b"\xff\xfe") {
        (b, Encoding::Utf16Le)
    } else if let Some(b) = bytes.strip_prefix(b"\xfe\xff") {
        (b, Encoding::Utf16Be)
    } else {
        let enc = http_charset.and_then(encoding).or_else(|| declared_encoding(bytes))
            .or_else(|| fallback_charset.and_then(encoding)).unwrap_or(Encoding::Utf8);
        (bytes, enc)
    };
    match enc {
        Encoding::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let mut chunks = bytes.chunks_exact(2);
            let units = chunks.by_ref().map(|p| if matches!(enc, Encoding::Utf16Le) {
                u16::from_le_bytes([p[0], p[1]])
            } else { u16::from_be_bytes([p[0], p[1]]) });
            let mut s: String = char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect();
            if !chunks.remainder().is_empty() { s.push(char::REPLACEMENT_CHARACTER); }
            s
        }
        Encoding::Single(table) => bytes.iter().map(|&b| {
            if b.is_ascii() { b as char } else {
                let cp = table[usize::from(b - 128)];
                if cp == 0 { char::REPLACEMENT_CHARACTER } else {
                    char::from_u32(u32::from(cp)).unwrap_or(char::REPLACEMENT_CHARACTER)
                }
            }
        }).collect(),
        Encoding::ShiftJis => shift_jis(bytes),
    }
}
