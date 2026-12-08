//! Exact encodings for OAuth and the Gmail API: unpadded base64url, RFC 3986
//! percent-encoding, form bodies, and a constant-time comparison.
use makepad_base64::{base64_decode, base64_encode, BASE64_URL_SAFE};

/// Base64url without `=` padding (RFC 4648 §5, RFC 7636 appendix A).
pub fn base64url_encode_nopad(bytes: &[u8]) -> String {
    let mut encoded = base64_encode(bytes, &BASE64_URL_SAFE);
    while encoded.last() == Some(&b'=') {
        encoded.pop();
    }
    // The alphabet is ASCII.
    String::from_utf8(encoded).unwrap_or_default()
}

/// Decode base64url or standard base64, padded or not. ASCII whitespace is
/// skipped; padding is accepted only at the end.
pub fn base64url_decode(text: &str) -> Result<Vec<u8>, String> {
    let mut input: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut padding = 0;
    while input.last() == Some(&b'=') {
        input.pop();
        padding += 1;
    }
    if padding > 2 {
        return Err("Invalid base64 padding".into());
    }
    if !input
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'/'))
    {
        return Err("Invalid base64 character".into());
    }
    if input.len() % 4 == 1 {
        return Err("Invalid base64 length".into());
    }
    while input.len() % 4 != 0 {
        input.push(b'=');
    }
    base64_decode(&input).map_err(|_| "Invalid base64".to_string())
}

/// RFC 3986 percent-encoding: unreserved bytes pass, every other byte is
/// `%XX` in upper case.
pub fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(char::from(b"0123456789ABCDEF"[(b >> 4) as usize]));
            out.push(char::from(b"0123456789ABCDEF"[(b & 15) as usize]));
        }
    }
    out
}

/// Decode one query component: `+` is a space, `%XX` a byte. A stray `%`
/// or bytes that are not UTF-8 are refused.
pub fn percent_decode_query(text: &str) -> Result<String, String> {
    let input = text.as_bytes();
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        match input[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = |at: usize| input.get(at).and_then(|b| (*b as char).to_digit(16));
                let (Some(high), Some(low)) = (hex(i + 1), hex(i + 2)) else {
                    return Err("Malformed percent-encoding".into());
                };
                out.push((high * 16 + low) as u8);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).map_err(|_| "Percent-encoded text is not UTF-8".to_string())
}

/// `application/x-www-form-urlencoded` (also a URL query) from pairs.
pub fn form_encode(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (key, value) in pairs {
        if !out.is_empty() {
            out.push('&');
        }
        out.push_str(&percent_encode(key));
        out.push('=');
        out.push_str(&percent_encode(value));
    }
    out
}

/// Whether two byte strings are equal, in time that depends only on their
/// lengths.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Lower-case hex of a SHA-256 digest.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in makepad_network::digest::sha256_hash(bytes) {
        out.push(char::from(b"0123456789abcdef"[(b >> 4) as usize]));
        out.push(char::from(b"0123456789abcdef"[(b & 15) as usize]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_nopad_and_decode_vectors() {
        let vectors: [(&[u8], &str); 5] = [
            (b"", ""),
            (b"f", "Zg"),
            (b"fo", "Zm8"),
            (b"foo", "Zm9v"),
            (&[0xfb, 0xff, 0xfe], "-__-"),
        ];
        for (bytes, text) in vectors {
            assert_eq!(base64url_encode_nopad(bytes), text, "encode {bytes:?}");
            assert_eq!(base64url_decode(text).unwrap(), bytes, "decode unpadded {text:?}");
        }
        assert_eq!(base64url_decode("Zg==").unwrap(), b"f", "padded input");
        assert_eq!(base64url_decode("Zm8=").unwrap(), b"fo", "padded input");
        assert_eq!(base64url_decode("+//+").unwrap(), [0xfb, 0xff, 0xfe], "standard alphabet");
        assert_eq!(base64url_decode("Zm 9\r\nv").unwrap(), b"foo", "whitespace is skipped");
        assert!(base64url_decode("Zm9vZ").is_err(), "length 4n+1");
        assert!(base64url_decode("Zm9*").is_err(), "invalid character");
        assert!(base64url_decode("Z=g").is_err(), "padding inside");
        assert!(base64url_decode("Zg===").is_err(), "too much padding");
    }

    #[test]
    fn percent_and_constant_time_eq() {
        let code = "4/0AcvDMrBx-_y.z~Q+";
        let encoded = percent_encode(code);
        assert_eq!(encoded, "4%2F0AcvDMrBx-_y.z~Q%2B");
        assert_eq!(percent_decode_query(&encoded).unwrap(), code, "code round trip");
        let scope = "https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/userinfo.email";
        let encoded = percent_encode(scope);
        assert!(encoded.starts_with("https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fgmail.modify%20https%3A"));
        assert_eq!(percent_decode_query(&encoded).unwrap(), scope, "scope round trip");
        assert_eq!(percent_decode_query("a+b%20c").unwrap(), "a b c", "plus is a space");
        assert_eq!(percent_encode("é"), "%C3%A9", "UTF-8 bytes, upper-case hex");
        for bad in ["%2", "%ZZ", "%", "%FF"] {
            assert!(percent_decode_query(bad).is_err(), "{bad:?} is refused");
        }
        assert_eq!(form_encode(&[("a b", "c&d"), ("e", "")]), "a%20b=c%26d&e=");
        assert!(constant_time_eq(b"state-123", b"state-123"));
        assert!(!constant_time_eq(b"state-123", b"state-124"));
        assert!(!constant_time_eq(b"state-123", b"state-12"));
        assert!(constant_time_eq(b"", b""));
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
