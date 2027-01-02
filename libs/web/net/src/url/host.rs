//! Host parsing (§3.5) and serialization (§3.6).

use super::idna::{is_forbidden_domain_char, is_forbidden_host_char, to_ascii};
use super::parser::{encode, Encode};
use super::{percent_decode_bytes, UrlError};
use makepad_compact_str::CompactStr;
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Host {
    Domain(CompactStr),
    Ipv4(Ipv4Addr),
    Ipv6(Ipv6Addr),
}
impl Host {
    pub fn to_compact(&self) -> CompactStr {
        match self {
            Self::Domain(name) => name.clone(),
            addr => format_args!("{addr}").into(),
        }
    }
}
impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Domain(name) => f.write_str(name),
            Self::Ipv4(addr) => addr.fmt(f),
            Self::Ipv6(addr) => {
                // WHATWG URL §3.6 IPv6 serializer: always 8 hex pieces with
                // the longest run of >1 zero pieces compressed to `::`.
                let segs = addr.segments();
                let (mut best_start, mut best_len) = (0usize, 0usize);
                let mut i = 0;
                while i < 8 {
                    if segs[i] == 0 {
                        let start = i;
                        while i < 8 && segs[i] == 0 {
                            i += 1;
                        }
                        let len = i - start;
                        if len > 1 && len > best_len {
                            best_start = start;
                            best_len = len;
                        }
                    } else {
                        i += 1;
                    }
                }
                f.write_str("[")?;
                let mut idx = 0;
                while idx < 8 {
                    if best_len > 1 && idx == best_start {
                        f.write_str("::")?;
                        idx += best_len;
                        continue;
                    }
                    if idx > 0 && !(best_len > 1 && idx == best_start + best_len) {
                        f.write_str(":")?;
                    }
                    write!(f, "{:x}", segs[idx])?;
                    idx += 1;
                }
                f.write_str("]")
            }
        }
    }
}

fn ipv4_number(part: &str) -> Option<u32> {
    if part.is_empty() {
        return None;
    }
    let (radix, digits) = if part.starts_with("0x") || part.starts_with("0X") {
        (16, &part[2..])
    } else if part.len() > 1 && part.starts_with('0') {
        (8, &part[1..])
    } else {
        (10, part)
    };
    if digits.is_empty() {
        return Some(0);
    }
    if !digits.bytes().all(|b| (b as char).is_digit(radix)) {
        return None;
    }
    u32::from_str_radix(digits, radix).ok()
}

fn parse_ipv4(name: &str) -> Result<Option<Ipv4Addr>, UrlError> {
    let name = name.strip_suffix('.').unwrap_or(name);
    let last = name.rsplit('.').next().unwrap_or("");
    let numeric = !last.is_empty()
        && (last.bytes().all(|b| b.is_ascii_digit())
            || last
                .strip_prefix("0x")
                .or_else(|| last.strip_prefix("0X"))
                .is_some_and(|s| s.bytes().all(|b| b.is_ascii_hexdigit())));
    if !numeric {
        return Ok(None);
    }
    let parts: Vec<_> = name.split('.').collect();
    if parts.len() > 4 {
        return Err(UrlError("invalid IPv4 address"));
    }
    let mut result = 0;
    for (i, part) in parts.iter().enumerate() {
        let n = ipv4_number(part).ok_or(UrlError("invalid IPv4 component"))?;
        if i + 1 == parts.len() {
            if n as u64 >= 1u64 << (8 * (4 - i)) {
                return Err(UrlError("IPv4 address out of range"));
            }
            result |= n;
        } else {
            if n > 255 {
                return Err(UrlError("IPv4 octet out of range"));
            }
            result |= n << (24 - 8 * i);
        }
    }
    Ok(Some(result.into()))
}

/// Domain to ASCII (§3.3). An ASCII domain is only lowercased.
fn domain_to_ascii(domain: &str) -> Result<String, UrlError> {
    if domain.is_ascii() {
        return Ok(domain.to_ascii_lowercase());
    }
    to_ascii(domain)
}

pub(super) fn parse_host(input: &str, is_special: bool) -> Result<Host, UrlError> {
    if input.starts_with('[') {
        let addr = input
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .and_then(|s| s.parse().ok())
            .ok_or(UrlError("invalid IPv6 literal"))?;
        return Ok(Host::Ipv6(addr));
    }
    if !is_special {
        if input.chars().any(is_forbidden_host_char) {
            return Err(UrlError("invalid opaque host"));
        }
        return Ok(Host::Domain(encode(input, Encode::C0Control).into()));
    }
    let ascii: CompactStr = if input.is_ascii() && !input.contains('%') {
        crate::http::lowercase(input)
    } else {
        domain_to_ascii(&String::from_utf8_lossy(&percent_decode_bytes(input)))?.into()
    };
    if ascii.is_empty() {
        return Err(UrlError("empty domain"));
    }
    if ascii.chars().any(is_forbidden_domain_char) {
        return Err(UrlError("forbidden domain character"));
    }
    Ok(parse_ipv4(&ascii)?.map(Host::Ipv4).unwrap_or(Host::Domain(ascii)))
}
