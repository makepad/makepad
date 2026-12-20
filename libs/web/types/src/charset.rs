//! WHATWG encodings shared by document, stream and stylesheet decoders.
mod indexes;

// Keep the document name, TextDecoder name, aliases and optional single-byte index together.
macro_rules! charsets {
    ($($kind:ident $(($table:ident))? => $name:literal, $label:literal $(| $alias:literal)*;)+) => {
        /// A character encoding recognized by the web platform.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Charset {
            $($kind,)+
        }

        impl Charset {
            /// Canonical WHATWG encoding name (for `document.characterSet`).
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$kind => $name,)+
                }
            }

            /// Lowercase encoding name (for `TextDecoder.prototype.encoding`).
            pub fn encoding_name(self) -> &'static str {
                match self {
                    $(Self::$kind => $label,)+
                }
            }

            /// Look up a label after the caller has stripped its delimiters.
            pub fn for_label(label: &str) -> Option<Self> {
                match label.to_ascii_lowercase().as_str() {
                    $($label $(| $alias)* => Some(Self::$kind),)+
                    _ => None,
                }
            }

            /// Mappings for bytes 0x80 through 0xFF, with zero at unmapped positions.
            pub fn single_byte_table(self) -> Option<&'static [u16; 128]> {
                match self {
                    $($(Self::$kind => Some(&indexes::$table),)?)+
                    _ => None,
                }
            }
        }
    };
}

charsets! {
    Utf8 => "UTF-8", "utf-8" | "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8" | "utf8" | "x-unicode20utf8";
    Utf16Le => "UTF-16LE", "utf-16le" | "utf-16" | "csunicode" | "iso-10646-ucs-2" | "ucs-2" | "unicode"
        | "unicodefeff";
    Utf16Be => "UTF-16BE", "utf-16be" | "unicodefffe";
    Windows1252(WINDOWS_1252) => "windows-1252", "windows-1252" | "ansi_x3.4-1968" | "ascii" | "cp1252" | "cp819"
        | "csisolatin1" | "ibm819" | "iso-8859-1" | "iso-ir-100" | "iso8859-1" | "iso88591" | "iso_8859-1"
        | "iso_8859-1:1987" | "l1" | "latin1" | "us-ascii" | "x-cp1252";
    Ibm866(IBM866) => "IBM866", "ibm866" | "866" | "cp866" | "csibm866";
    Iso8859_2(ISO_8859_2) => "ISO-8859-2", "iso-8859-2" | "csisolatin2" | "iso-ir-101" | "iso8859-2" | "iso88592"
        | "iso_8859-2" | "iso_8859-2:1987" | "l2" | "latin2";
    Iso8859_3(ISO_8859_3) => "ISO-8859-3", "iso-8859-3" | "csisolatin3" | "iso-ir-109" | "iso8859-3" | "iso88593"
        | "iso_8859-3" | "iso_8859-3:1988" | "l3" | "latin3";
    Iso8859_4(ISO_8859_4) => "ISO-8859-4", "iso-8859-4" | "csisolatin4" | "iso-ir-110" | "iso8859-4" | "iso88594"
        | "iso_8859-4" | "iso_8859-4:1988" | "l4" | "latin4";
    Iso8859_5(ISO_8859_5) => "ISO-8859-5", "iso-8859-5" | "csisolatincyrillic" | "cyrillic" | "iso-ir-144"
        | "iso8859-5" | "iso88595" | "iso_8859-5" | "iso_8859-5:1988";
    Iso8859_6(ISO_8859_6) => "ISO-8859-6", "iso-8859-6" | "arabic" | "asmo-708" | "csiso88596e" | "csiso88596i"
        | "csisolatinarabic" | "ecma-114" | "iso-8859-6-e" | "iso-8859-6-i" | "iso-ir-127" | "iso8859-6"
        | "iso88596" | "iso_8859-6" | "iso_8859-6:1987";
    Iso8859_7(ISO_8859_7) => "ISO-8859-7", "iso-8859-7" | "csisolatingreek" | "ecma-118" | "elot_928" | "greek"
        | "greek8" | "iso-ir-126" | "iso8859-7" | "iso88597" | "iso_8859-7" | "iso_8859-7:1987" | "sun_eu_greek";
    Iso8859_8(ISO_8859_8) => "ISO-8859-8", "iso-8859-8" | "csiso88598e" | "csisolatinhebrew" | "hebrew"
        | "iso-8859-8-e" | "iso-ir-138" | "iso8859-8" | "iso88598" | "iso_8859-8" | "iso_8859-8:1988" | "visual";
    Iso8859_8I(ISO_8859_8) => "ISO-8859-8-I", "iso-8859-8-i" | "csiso88598i" | "logical";
    Iso8859_10(ISO_8859_10) => "ISO-8859-10", "iso-8859-10" | "csisolatin6" | "iso-ir-157" | "iso8859-10"
        | "iso885910" | "l6" | "latin6";
    Iso8859_13(ISO_8859_13) => "ISO-8859-13", "iso-8859-13" | "iso8859-13" | "iso885913";
    Iso8859_14(ISO_8859_14) => "ISO-8859-14", "iso-8859-14" | "iso8859-14" | "iso885914";
    Iso8859_15(ISO_8859_15) => "ISO-8859-15", "iso-8859-15" | "csisolatin9" | "iso8859-15" | "iso885915"
        | "iso_8859-15" | "l9";
    Iso8859_16(ISO_8859_16) => "ISO-8859-16", "iso-8859-16";
    Koi8R(KOI8_R) => "KOI8-R", "koi8-r" | "cskoi8r" | "koi" | "koi8" | "koi8_r";
    Koi8U(KOI8_U) => "KOI8-U", "koi8-u" | "koi8-ru";
    Macintosh(MACINTOSH) => "macintosh", "macintosh" | "csmacintosh" | "mac" | "x-mac-roman";
    Windows874(WINDOWS_874) => "windows-874", "windows-874" | "dos-874" | "iso-8859-11" | "iso8859-11" | "iso885911"
        | "tis-620";
    Windows1250(WINDOWS_1250) => "windows-1250", "windows-1250" | "cp1250" | "x-cp1250";
    Windows1251(WINDOWS_1251) => "windows-1251", "windows-1251" | "cp1251" | "x-cp1251";
    Windows1253(WINDOWS_1253) => "windows-1253", "windows-1253" | "cp1253" | "x-cp1253";
    Windows1254(WINDOWS_1254) => "windows-1254", "windows-1254" | "cp1254" | "csisolatin5" | "iso-8859-9"
        | "iso-ir-148" | "iso8859-9" | "iso88599" | "iso_8859-9" | "iso_8859-9:1989" | "l5" | "latin5" | "x-cp1254";
    Windows1255(WINDOWS_1255) => "windows-1255", "windows-1255" | "cp1255" | "x-cp1255";
    Windows1256(WINDOWS_1256) => "windows-1256", "windows-1256" | "cp1256" | "x-cp1256";
    Windows1257(WINDOWS_1257) => "windows-1257", "windows-1257" | "cp1257" | "x-cp1257";
    Windows1258(WINDOWS_1258) => "windows-1258", "windows-1258" | "cp1258" | "x-cp1258";
    XMacCyrillic(X_MAC_CYRILLIC) => "x-mac-cyrillic", "x-mac-cyrillic" | "x-mac-ukrainian";
    ShiftJis => "Shift_JIS", "shift_jis" | "csshiftjis" | "ms932" | "ms_kanji" | "shift-jis" | "sjis"
        | "windows-31j" | "x-sjis";
    Gbk => "GBK", "gbk" | "chinese" | "csgb2312" | "csiso58gb231280" | "gb2312" | "gb_2312" | "gb_2312-80"
        | "iso-ir-58" | "x-gbk";
    Gb18030 => "gb18030", "gb18030";
    Big5 => "Big5", "big5" | "big5-hkscs" | "cn-big5" | "csbig5" | "x-x-big5";
    EucJp => "EUC-JP", "euc-jp" | "cseucpkdfmtjapanese" | "x-euc-jp";
    Iso2022Jp => "ISO-2022-JP", "iso-2022-jp" | "csiso2022jp";
    EucKr => "EUC-KR", "euc-kr" | "cseuckr" | "csksc56011987" | "iso-ir-149" | "korean" | "ks_c_5601-1987"
        | "ks_c_5601-1989" | "ksc5601" | "ksc_5601" | "windows-949";
    Replacement => "replacement", "replacement" | "csiso2022kr" | "hz-gb-2312" | "iso-2022-cn" | "iso-2022-cn-ext"
        | "iso-2022-kr";
    XUserDefined => "x-user-defined", "x-user-defined";
}

impl Charset {
    /// Whether `TextDecoder` / `TextDecoderStream` supports constructing a decoder for this encoding.
    /// WHATWG Encoding §8.1 rejects `replacement`.
    pub fn supports_text_decoder(self) -> bool {
        self != Self::Replacement
    }

    /// The encoding forms and URL queries of a document in this one are written in.
    pub fn output_encoding(self) -> Self {
        match self {
            Self::Utf16Le | Self::Utf16Be | Self::Replacement => Self::Utf8,
            other => other,
        }
    }

    /// The byte order mark for a Unicode encoding, empty for other encodings.
    pub fn bom(self) -> &'static [u8] {
        match self {
            Self::Utf8 => b"\xEF\xBB\xBF",
            Self::Utf16Le => b"\xFF\xFE",
            Self::Utf16Be => b"\xFE\xFF",
            _ => b"",
        }
    }

    /// Sniff a byte order mark and return the input following it.
    pub fn strip_bom(bytes: &[u8]) -> Option<(&[u8], Self)> {
        [Self::Utf8, Self::Utf16Le, Self::Utf16Be].into_iter()
            .find_map(|enc| bytes.strip_prefix(enc.bom()).map(|rest| (rest, enc)))
    }
}

// The stored index omits the user-defined rows before the Windows-31J extension.
const PRIVATE_START: usize = 8836;
const EXTENSION_START: usize = 10716;
const PRIVATE_LEN: usize = EXTENSION_START - PRIVATE_START;

/// A code point in the JIS 0208 index. Only Shift_JIS maps the gap to private use.
#[inline]
pub fn jis0208(pointer: usize) -> Option<u32> {
    let index = if pointer < PRIVATE_START {
        pointer
    } else if pointer < EXTENSION_START {
        return None;
    } else {
        pointer - PRIVATE_LEN
    };
    indexes::JIS0208.get(index).copied().filter(|&cp| cp != 0).map(u32::from)
}

/// The mapped rows in pointer order, for the two reverse indexes.
pub fn jis0208_entries() -> impl Iterator<Item = (usize, Option<u32>)> {
    (0..PRIVATE_START).chain(EXTENSION_START..indexes::JIS0208.len() + PRIVATE_LEN)
        .map(|p| (p, jis0208(p)))
}

/// The character for a Shift_JIS double-byte sequence, including the user-defined rows.
#[inline]
pub fn shift_jis_pair(lead: u8, trail: u8) -> Option<char> {
    let row = match lead {
        0x81..=0x9F => lead - 0x81,
        0xE0..=0xFC => lead - 0xC1,
        _ => return None,
    };
    let col = match trail {
        0x40..=0x7E => trail - 0x40,
        0x80..=0xFC => trail - 0x41,
        _ => return None,
    };
    let pointer = usize::from(row) * 188 + usize::from(col);
    if (PRIVATE_START..EXTENSION_START).contains(&pointer) {
        char::from_u32(0xE000 + (pointer - PRIVATE_START) as u32)
    } else {
        char::from_u32(jis0208(pointer)?)
    }
}
