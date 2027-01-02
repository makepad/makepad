#![forbid(unsafe_code)]

//! Opaque response blocking (ORB) and blocking by MIME type (WHATWG Fetch).
//!
//! ORB keeps a cross-origin `no-cors` load from bringing data into the page's process that no
//! element could use: only scripts, style sheets, images, audio and video may cross that way.
//! Where this differs from the standard: a response labelled `image/*`, `audio/*` or `video/*`
//! passes, so formats this engine does not sniff keep loading; one with no type passes whatever
//! its status; and one that starts with a JSON parser breaker is refused whatever its label but
//! `text/css` (as CORB did).

use crate::http::{has_nosniff, single, values, Headers};
use crate::mime::MimeType;
use crate::RequestDestination;

const NEVER_SNIFFED: &[&str] = &[
    "application/dash+xml", "application/gzip", "application/msexcel", "application/mspowerpoint",
    "application/msword", "application/msword-template", "application/pdf",
    "application/vnd.apple.mpegurl", "application/vnd.ces-quickpoint",
    "application/vnd.ces-quicksheet", "application/vnd.ces-quickword", "application/vnd.ms-excel",
    "application/vnd.ms-excel.sheet.macroenabled.12", "application/vnd.ms-powerpoint",
    "application/vnd.ms-powerpoint.presentation.macroenabled.12", "application/vnd.ms-word",
    "application/vnd.ms-word.document.12", "application/vnd.ms-word.document.macroenabled.12",
    "application/vnd.msword",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/vnd.openxmlformats-officedocument.presentationml.template",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.template",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.template",
    "application/vnd.presentation-openxml", "application/vnd.presentation-openxmlm",
    "application/vnd.spreadsheet-openxml", "application/vnd.wordprocessing-openxml",
    "application/x-gzip", "application/x-protobuf", "application/x-protobuffer",
    "application/zip", "audio/mpegurl", "multipart/byteranges", "multipart/signed", "text/csv",
    "text/event-stream", "text/vtt",
];

/// Whether the response must not be handed to the page because of its MIME type (Fetch "should
/// response to request be blocked due to its MIME type" and "… due to nosniff").
pub(crate) fn mime_blocks(destination: RequestDestination, headers: &Headers) -> bool {
    let mime = || MimeType::extract_from_headers(headers);
    if destination == RequestDestination::Style {
        return has_nosniff(headers) && mime().is_none_or(|m| m.essence() != "text/css");
    }
    destination.is_script_like() && blocks_script_mime(mime().as_ref(), has_nosniff(headers))
}

/// Fetch's MIME and nosniff checks for a script-like destination. Module
/// scripts additionally require a supported type even without nosniff.
pub fn blocks_script_mime(mime: Option<&MimeType>, nosniff: bool) -> bool {
    match mime {
        Some(m) if m.is_javascript() => false,
        Some(m) if matches!(m.type_.as_str(), "audio" | "image" | "video") || m.essence() == "text/csv" => true,
        _ => nosniff,
    }
}

/// Whether ORB refuses this opaque response. `ranged` says the request itself asked for a range.
pub(crate) fn blocks(status: u16, headers: &Headers, body: &[u8], ranged: bool) -> bool {
    let mime = MimeType::extract_from_headers(headers);
    let nosniff = has_nosniff(headers);
    if let Some(mime) = &mime {
        let essence = mime.essence();
        if mime.is_javascript() || essence == "text/css" || essence == "image/svg+xml" {
            // Parser breakers keep data out of a `<script>` whatever it is labelled.
            return essence != "text/css" && has_parser_breaker(body);
        }
        let blocklisted = mime.is_html() || mime.is_json() || mime.is_xml();
        if NEVER_SNIFFED.contains(&essence.as_str())
            || (status == 206 && blocklisted)
            || (nosniff && (blocklisted || essence == "text/plain"))
        {
            return true;
        }
    }
    if has_parser_breaker(body) {
        return true;
    }
    // A part of a resource the page did not ask for by range cannot be sniffed.
    if status == 206 && !ranged && !starts_at_zero(headers) {
        return true;
    }
    if sniffs_as_media(body) {
        return false;
    }
    if nosniff {
        return true;
    }
    let Some(mime) = mime else { return false };
    if !(200..300).contains(&status) {
        return true;
    }
    if mime.is_image() || mime.is_audio_or_video() {
        return false;
    }
    let text = decode(body, mime.parameter("charset"));
    is_json(&text) || !is_script(&text)
}

fn has_parser_breaker(body: &[u8]) -> bool {
    [&b")]}'"[..], b"{}&&", b"{} &&"].iter().any(|p| body.starts_with(p))
}

fn starts_at_zero(headers: &Headers) -> bool {
    single(headers, "content-range").ok().flatten().is_some_and(|range| range.starts_with("bytes 0-"))
        // A `multipart/byteranges` answer is refused by its type.
        || values(headers, "content-range").next().is_none()
}

/// The image, audio and video signatures of WHATWG MIME Sniffing §6.
fn sniffs_as_media(body: &[u8]) -> bool {
    const PREFIXES: [&[u8]; 15] = [
        b"\x89PNG\r\n\x1a\n", b"\xff\xd8\xff", b"GIF87a", b"GIF89a", b"BM", b"\0\0\x01\0",
        b"\0\0\x02\0", b"OggS\0", b"ID3", b"MThd\0\0\0\x06", b"\x1a\x45\xdf\xa3", b"fLaC",
        b"FORM", b"\xff\xfb", b"\xff\xf1",
    ];
    PREFIXES.iter().any(|p| body.starts_with(p))
        || body.get(4..8) == Some(b"ftyp")
        || body.starts_with(b"RIFF") && matches!(body.get(8..12), Some(b"WEBP" | b"WAVE" | b"AVI "))
}

fn decode(body: &[u8], charset: Option<&str>) -> String {
    let utf16 = |bytes: &[u8], little: bool| {
        let units = bytes.chunks_exact(2).map(|pair| {
            let pair = [pair[0], pair[1]];
            if little { u16::from_le_bytes(pair) } else { u16::from_be_bytes(pair) }
        });
        char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
    };
    match body {
        [0xff, 0xfe, rest @ ..] => utf16(rest, true),
        [0xfe, 0xff, rest @ ..] => utf16(rest, false),
        [0xef, 0xbb, 0xbf, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => match charset.map(str::to_ascii_lowercase).as_deref() {
            Some("utf-16" | "utf-16le") => utf16(body, true),
            Some("utf-16be") => utf16(body, false),
            // A `<script charset>` the network layer never sees can name UTF-16 with no BOM.
            None if matches!(body, [a, 0, b, 0, ..] if *a != 0 && *b != 0) => utf16(body, true),
            None if matches!(body, [0, a, 0, b, ..] if *a != 0 && *b != 0) => utf16(body, false),
            _ => String::from_utf8_lossy(body).into_owned(),
        },
    }
}

fn is_script(source: &str) -> bool {
    makepad_js::parser::parse_script(source, &mut makepad_js::atom::AtomTable::new()).is_ok()
}

/// Whether `text` is one JSON value (RFC 8259). Nesting is walked with a stack of its own.
fn is_json(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut at = 0;
    let mut open = Vec::new();
    let skip = |at: &mut usize| {
        while bytes.get(*at).is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r')) {
            *at += 1;
        }
    };
    let string = |at: &mut usize| {
        if bytes.get(*at) != Some(&b'"') {
            return false;
        }
        *at += 1;
        while let Some(&b) = bytes.get(*at) {
            *at += 1;
            match b {
                b'"' => return true,
                b'\\' => *at += 1,
                0..=0x1f => return false,
                _ => {}
            }
        }
        false
    };
    let key = |at: &mut usize| {
        skip(at);
        let found = string(at);
        skip(at);
        let colon = bytes.get(*at) == Some(&b':');
        *at += 1;
        found && colon
    };
    loop {
        skip(&mut at);
        match bytes.get(at) {
            Some(&b) if matches!(b, b'{' | b'[') => {
                let close = if b == b'{' { b'}' } else { b']' };
                at += 1;
                skip(&mut at);
                if bytes.get(at) == Some(&close) {
                    at += 1;
                } else {
                    if close == b'}' && !key(&mut at) {
                        return false;
                    }
                    open.push(close);
                    continue;
                }
            }
            Some(b'"') => {
                if !string(&mut at) {
                    return false;
                }
            }
            Some(b'-' | b'0'..=b'9') => {
                while bytes.get(at).is_some_and(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E')) {
                    at += 1;
                }
            }
            _ => {
                let Some(word) = ["true", "false", "null"].iter().find(|w| bytes[at.min(bytes.len())..].starts_with(w.as_bytes())) else {
                    return false;
                };
                at += word.len();
            }
        }
        // A value ended: close what it completes, or go on to the next one.
        loop {
            skip(&mut at);
            let Some(&close) = open.last() else { return at == bytes.len() };
            match bytes.get(at) {
                Some(b',') => {
                    at += 1;
                    if close == b'}' && !key(&mut at) {
                        return false;
                    }
                    break;
                }
                Some(&b) if b == close => {
                    at += 1;
                    open.pop();
                }
                _ => return false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(fields: &[(&str, &str)]) -> Headers {
        fields.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
    }

    #[test]
    fn opaque_responses_pass_only_as_scripts_styles_and_media() {
        let png = b"\x89PNG\r\n\x1a\n....";
        for (mime, status, nosniff, body, blocked) in [
            ("text/html", 200, false, &png[..], false),
            ("text/html", 200, true, png, true),
            ("image/png", 404, false, png, false),
            ("application/json", 200, false, b"{\"a\": [1, -2.5e3, true, null]}", true),
            ("application/json", 200, false, b"{}", true),
            ("application/json", 200, false, b"window.ran = 1;", false),
            ("text/plain", 200, false, b"hello, world!", true),
            ("text/plain", 404, false, b"", true),
            ("text/javascript", 404, true, b"f()", false),
            ("text/javascript", 200, false, b")]}'\n{}", true),
            ("text/css", 200, false, b")]}' {}", false),
            ("application/pdf", 200, false, png, true),
            ("application/vnd.presentation-openxml", 200, false, png, true),
            ("application/vnd.presentation-openxmlm", 200, false, png, true),
            ("application/vnd.spreadsheet-openxml", 200, false, png, true),
            ("application/vnd.wordprocessing-openxml", 200, false, png, true),
            ("Audio/MPEGURL;charset=UTF-8", 200, false, png, true),
            ("audio/mpeg", 200, false, b"ID3", false),
            ("font/ttf", 200, false, b"\0\x01\0\0\0", true),
            ("", 200, false, b"hello, world!", false),
            ("", 200, true, b"hello", true),
            ("", 404, false, b"not found", false),
            ("application/json", 200, false, b"f\0(\0)\0", false),
        ] {
            let mut fields = headers(&[("Content-Type", mime)]);
            if nosniff {
                fields.push(("X-Content-Type-Options".into(), "nosniff".into()));
            }
            assert_eq!(blocks(status, &fields, body, false), blocked, "{mime} {status} {nosniff} {body:?}");
        }
        let part = headers(&[("Content-Type", "image/png"), ("Content-Range", "bytes 10-99/100")]);
        assert!(blocks(206, &part, b"xx", false));
        assert!(!blocks(206, &part, b"xx", true));
    }

    #[test]
    fn mislabelled_styles_and_scripts_are_blocked_by_type() {
        use RequestDestination::{AudioWorklet, Font, Image, Script, ServiceWorker, Style, Worker};
        for (destination, mime, plain, nosniff) in [
            (Style, "text/plain", false, true),
            (Style, "text/css", false, false),
            (Script, "text/html", false, true),
            (Script, "Text/JavaScript; charset=utf-8", false, false),
            (Script, "", false, true),
            (Script, "text/csv", true, true),
            (Worker, "text/plain", false, true),
            (ServiceWorker, "image/svg+xml", true, true),
            (AudioWorklet, "audio/wav", true, true),
            (Image, "text/plain", false, false),
            (Font, "video/mp4", false, false),
        ] {
            let labelled = headers(&[("Content-Type", mime)]);
            assert_eq!(mime_blocks(destination, &labelled), plain, "{destination:?} {mime}");
            let strict = [labelled, headers(&[("X-Content-Type-Options", "nosniff")])].concat();
            assert_eq!(mime_blocks(destination, &strict), nosniff, "{destination:?} {mime} nosniff");
        }
    }
}
