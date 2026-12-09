use crate::{is_valid_header_name, is_valid_header_value, Headers};
use std::collections::BTreeMap;
#[derive(Default)]
pub(super) struct Fields {
    pub wt: bool,
    pub status: Option<u16>,
    pub length: Option<u64>,
}
pub(super) fn validate(headers: &Headers, request: bool, trailers: bool) -> Result<Fields, &'static str> {
    let mut regular = false;
    let mut pseudo = BTreeMap::new();
    let mut result = Fields::default();
    for (name, value) in headers {
        if value.bytes().any(|b| b < 32 && b != b'\t' || b == 127)
            || !is_valid_header_value(value)
            || name.bytes().any(|b| b.is_ascii_uppercase())
        {
            return Err("invalid HTTP/3 header");
        }
        if name.starts_with(':') {
            if trailers || regular || pseudo.insert(name.as_str(), value.as_str()).is_some() {
                return Err("misplaced or duplicate pseudo-header");
            }
            if !(if request {
                matches!(name.as_str(), ":method" | ":scheme" | ":authority" | ":path" | ":protocol")
            } else {
                name == ":status"
            }) {
                return Err("unknown pseudo-header");
            }
        } else {
            regular = true;
            if !is_valid_header_name(name)
                || matches!(
                    name.as_str(),
                    "connection" | "proxy-connection" | "transfer-encoding" | "keep-alive" | "upgrade"
                )
                || name == "te" && (!request || !value.eq_ignore_ascii_case("trailers"))
            {
                return Err("forbidden HTTP/3 field");
            }
            if name == "content-length" {
                if trailers {
                    return Err("unexpected HTTP/3 content-length");
                }
                for part in value.split(',').map(|s| s.trim_matches([' ', '\t'])) {
                    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                        return Err("invalid HTTP/3 content-length");
                    }
                    let n = part.parse::<u64>().map_err(|_| "invalid HTTP/3 content-length")?;
                    if result.length.replace(n).is_some_and(|p| p != n) {
                        return Err("conflicting HTTP/3 content-length");
                    }
                }
            }
        }
    }
    if trailers {
        return Ok(result);
    }
    if request {
        let method = pseudo.get(":method").ok_or("missing method")?;
        if !is_valid_header_name(method) {
            return Err("invalid method");
        }
        let extended = pseudo.contains_key(":protocol");
        if extended && *method != "CONNECT" {
            return Err("protocol on non-CONNECT");
        }
        if *method == "CONNECT" && pseudo.get(":authority").is_none_or(|v| v.is_empty()) {
            return Err("missing CONNECT authority");
        }
        if *method != "CONNECT" || extended {
            if pseudo.get(":scheme").is_none_or(|v| v.is_empty())
                || pseudo.get(":path").is_none_or(|v| v.is_empty())
            {
                return Err("missing scheme or path");
            }
        } else if pseudo.contains_key(":path") || pseudo.contains_key(":scheme") {
            return Err("invalid CONNECT target");
        }
        result.wt = pseudo.get(":protocol") == Some(&"webtransport");
        if result.wt && pseudo.get(":scheme") != Some(&"https") {
            return Err("invalid WebTransport scheme");
        }
    } else {
        let v = pseudo.get(":status").ok_or("missing status")?;
        let n = v.parse::<u16>().map_err(|_| "invalid status")?;
        if v.len() != 3 || !(100..=599).contains(&n) || n == 101 {
            return Err("invalid HTTP/3 status");
        }
        if result.length.is_some_and(|len| len != 0) && (n < 200 || matches!(n, 204 | 205)) {
            return Err("forbidden content-length");
        }
        result.status = Some(n);
    }
    Ok(result)
}
