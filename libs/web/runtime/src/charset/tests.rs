use super::*;

fn charset(label: &str) -> Charset {
    from_label(label).unwrap()
}

#[test]
fn multi_byte_decoders() {
    for (label, bytes, text) in [
        ("euc-kr", &b"\x81\x41\xC7\xD1a"[..], "\u{AC02}\u{D55C}a"),
        // Plane 2, and a pointer that names two code points.
        ("big5", b"\x87\x45\x88\x62\xA4\xA4", "\u{27267}\u{CA}\u{304}\u{4E2D}"),
        ("gbk", b"\x80\x81\x40\xFE\xFE", "\u{20AC}\u{4E02}\u{E4C5}"),
        ("gb18030", b"\xA6\xD9\x81\x35\xF4\x37\x94\x39\xDA\x33", "\u{FE10}\u{E7C7}\u{1F4A9}"),
        // The IBM rows past the 94x94 plane, and the private use rows.
        ("shift_jis", b"\xFA\x40\xF0\x40\x80", "\u{2170}\u{E000}\u{80}"),
        ("euc-jp", b"\x8F\xB0\xA1\x8E\xB1", "\u{4E02}\u{FF71}"),
        // Errors: an ASCII byte that broke a sequence is read again.
        ("euc-kr", b"\x81 \xFF", "\u{FFFD} \u{FFFD}"),
        ("gb18030", b"\x81\x30\xFF", "\u{FFFD}0\u{FFFD}"),
        ("gb18030", b"\x81\x30\xFE", "\u{FFFD}"),
        ("big5", b"\xA4", "\u{FFFD}"),
    ] {
        assert_eq!(decode_with(bytes, charset(label)), text, "{label} {bytes:02X?}");
    }
    assert_eq!(decode_with_fatal(b"\x81 ", charset("big5"), true), Err(()));
    // A lead surrogate and half a unit at the end are one error.
    assert_eq!(decode_with(b"\x00\xD8\x00", Charset::Utf16Le), "\u{FFFD}");
}

#[test]
fn chunks_keep_an_unfinished_sequence() {
    let mut state = Iso2022Jp::default();
    for (label, bytes) in [("gb18030", &b"\x94\x39\xDA\x33"[..]), ("euc-jp", b"\x8F\xB0\xA1"), ("big5", b"\xA4\xA4")] {
        for end in 1..bytes.len() {
            let got = decode_multi_byte(&bytes[..end], charset(label), &mut state, false, true);
            assert_eq!(got, Ok((String::new(), 0)), "{label} {end}");
        }
    }
}

#[test]
fn encoders() {
    for (label, text, bytes) in [
        ("euc-kr", "a\u{D55C}", &b"a\xC7\xD1"[..]),
        // The last pointer of a code point the standard names, and nothing before lead A1.
        ("big5", "\u{5341}\u{4E2D}", b"\xA4\x51\xA4\xA4"),
        ("shift_jis", "\u{A5}\u{2212}\u{2170}", b"\x5C\x81\x7C\xFA\x40"),
        ("euc-jp", "\u{FF71}\u{4E9C}", b"\x8E\xB1\xB0\xA1"),
        ("iso-2022-jp", "a\u{A5}\u{4E9C}\u{FF71}b", b"a\x1B(J\x5C\x1B$B\x30\x21\x25\x22\x1B(Bb"),
        ("iso-2022-jp", "\u{4E9C}\u{AC00}", b"\x1B$B\x30\x21\x1B(B&#44032;"),
        ("gbk", "\u{20AC}\u{E78D}\u{E5E5}", b"\x80\xA6\xD9&#58853;"),
        ("gb18030", "\u{20AC}\u{E7C7}\u{1F4A9}\u{10FFFF}", b"\xA2\xE3\x81\x35\xF4\x37\x94\x39\xDA\x33\xE3\x32\x9A\x35"),
        ("windows-1251", "\u{416}\u{4E9C}", b"\xC6&#20124;"),
        ("utf-16le", "\u{E9}", b"\xC3\xA9"),
    ] {
        assert_eq!(encode_form(text, charset(label)), bytes, "{label} {text}");
    }
}

#[test]
fn queries_and_forms() {
    let big5 = charset("big5");
    assert_eq!(encode_query("a\u{4E2D}'\u{AC00}", big5, true), "a%A4%A4%27%26%2344032%3B");
    let mut url = Url::parse("https://example.com/?\u{4E2D}#\u{4E2D}").unwrap();
    encode_url_query(&mut url, " https://example.com/?\u{4E2D}#\u{4E2D}", big5);
    assert_eq!(url.to_string(), "https://example.com/?%A4%A4#%E4%B8%AD");
    let pairs = [("q".to_string(), "\u{4E2D} &".to_string())];
    assert_eq!(encode_urlencoded(&pairs, big5), "q=%A4%A4+%26");
    assert_eq!(form_encoding(Some("nonsense big5"), Charset::Utf8), big5);
    assert_eq!(form_encoding(Some("nonsense"), big5), Charset::Utf8);
    assert_eq!(form_encoding(None, Charset::Utf16Be), Charset::Utf8);
}

#[test]
fn shared_indexes_keep_document_and_stylesheet_rules() {
    let bytes = b"\xf0\x40\xf9\xfc\xfa\x40\x82!\x82";
    let text = "\u{E000}\u{E757}\u{2170}\u{FFFD}!\u{FFFD}";
    assert_eq!(decode_with(bytes, Charset::ShiftJis), text);
    assert_eq!(decode_css_with_fallback(bytes, None, Some("Windows-31J")), text);
    assert_eq!(decode_with_fatal(bytes, Charset::ShiftJis, true), Err(()));
    assert_eq!(decode_text_with_fallback(b"\x80", None, Some("'latin1'")), "€");
    assert_eq!(decode_css_with_fallback(b"\x80", None, Some("'latin1'")), "�");
    assert_eq!(decode_css_with_fallback(b"\x80", Some("text/css;charset=gbk"), Some("latin1")), "€");
    assert_eq!(decode_css(b"\xFF\xFE\x00\xD8\x00", None), "��");
    assert_eq!(charset("logical").name(), "ISO-8859-8-I");
    assert_eq!(charset("logical").encoding_name(), "iso-8859-8-i");
}
