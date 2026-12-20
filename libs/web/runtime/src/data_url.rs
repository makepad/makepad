//! `data:` URLs (WHATWG Fetch §4.2 "data: URL processor") with WHATWG MIME Sniffing §4.4
//! MIME type parsing and serialization, and the percent and forgiving-base64 decoders
//! they use. Pure functions, no I/O: the fetch workers call them for `data:` requests.
#![forbid(unsafe_code)]

use makepad_web_net::schemes::{data_url_parts, prepare_base64};
use makepad_web_net::url::percent_decode_bytes;

/// WHATWG Fetch §6 `data:` URL processor with WHATWG MIME Sniffing §4.4 MIME parsing/serialization.
pub(crate) fn parse_data_url_whatwg(raw_url: &str, max_bytes: usize) -> Result<(Vec<u8>, String), String> {
    let (mime, body, base64) = data_url_parts(raw_url)?;
    let mut bytes = percent_decode_bytes(body);
    if base64 {
        bytes.retain(|b| !b.is_ascii_whitespace());
        prepare_base64(&mut bytes)?;
        bytes = makepad_base64::base64_decode(&bytes).map_err(|_| "invalid base64 character")?;
    }
    if bytes.len() > max_bytes {
        return Err("data URL exceeds max body bytes".into());
    }
    Ok((bytes, mime))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_url_mime_padding_errors_and_body_limit() {
        let url = "data:;A=\"x;y\";a=z;BASE64,%20YQ%0c#fragment";
        assert_eq!(parse_data_url_whatwg(url, 1), Ok((vec![b'a'], "text/plain;a=\"x;y\"".into())));
        assert_eq!(parse_data_url_whatwg(url, 0).unwrap_err(), "data URL exceeds max body bytes");
        for (input, message) in [
            ("data:,", None),
            ("data:text/plain", Some("data URL missing comma")),
            ("data:;base64,a", Some("invalid base64 length")),
            ("data:;base64,a===", Some("invalid base64 character")),
            ("data:;base64,YQ=", Some("invalid base64 character")),
        ] {
            assert_eq!(parse_data_url_whatwg(input, 0).err().as_deref(), message);
        }
    }
}
