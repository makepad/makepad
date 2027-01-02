use crate::http::{check_target, connection_field, latin1, request_limits, token, values};
use crate::{H2Profile, Headers, NetError, NetLimits, RawHttpRequest};

pub(super) type Fields = Vec<(Vec<u8>, Vec<u8>)>;

pub(crate) fn request_for_profile(
    req: &RawHttpRequest,
    limits: &NetLimits,
    peer_limit: usize,
    profile: H2Profile,
) -> Result<Fields, NetError> {
    if req.method == "CONNECT" {
        return Err(NetError::InvalidHttp("invalid browser request method"));
    }
    request(req, limits, peer_limit, profile)
}

pub(super) fn request(
    req: &RawHttpRequest,
    limits: &NetLimits,
    peer_limit: usize,
    profile: H2Profile,
) -> Result<Fields, NetError> {
    let limits = request_limits(limits);
    check_target(&req.url, &limits)?;
    let authority = crate::http::authority(&req.url).ok_or(NetError::InvalidHttp("missing authority"))?;
    // Pseudo-header fields in the order Safari sends them (RFC 9113 §8.3.1 allows any order).
    let mut fields = vec![
        (b":method".to_vec(), req.method.as_bytes().to_vec()),
        (b":scheme".to_vec(), req.url.scheme().as_bytes().to_vec()),
        (b":path".to_vec(), req.url.target().into_bytes()),
        (b":authority".to_vec(), authority.to_string().into_bytes()),
    ];
    if profile == H2Profile::Chromium {
        fields[1..].rotate_right(1);
    }
    if req.method == "CONNECT" {
        fields.push((b":protocol".to_vec(), b"websocket".to_vec()));
    }
    if !req.body.is_empty() || matches!(req.method.as_str(), "POST" | "PUT" | "PATCH") {
        fields.push((
            b"content-length".to_vec(),
            req.body.len().to_string().into_bytes(),
        ));
    }
    let nominated: Vec<_> = values(&req.headers, "connection")
        .flat_map(|v| v.split(',').map(str::trim))
        .collect();
    let mut crumbs = 0;
    for (name, value) in &req.headers {
        let name = name.to_ascii_lowercase();
        let value = value.trim_matches([' ', '\t']);
        if connection_field(&name)
            || matches!(name.as_str(), "host" | "content-length")
            || nominated
                .iter()
                .any(|field| field.eq_ignore_ascii_case(&name))
            || (name == "te" && !value.eq_ignore_ascii_case("trailers"))
        {
            continue;
        }
        let bytes = |value: &str| value.chars().map(|c| c as u8).collect();
        if profile == H2Profile::Chromium && name == "cookie" {
            // RFC 9113 §8.2.3: a field for each cookie, so that one change leaves the others indexed.
            let before = fields.len();
            fields.extend(value.split(';').map(|c| (name.as_bytes().to_vec(), bytes(c.strip_prefix(' ').unwrap_or(c)))));
            crumbs += fields.len() - before - 1;
            continue;
        }
        fields.push((name.into_bytes(), bytes(value)));
    }
    let bytes = fields.iter().fold(0usize, |n, (k, v)| {
        n.saturating_add(k.len()).saturating_add(v.len())
    });
    let list_size = bytes.saturating_add(fields.len().saturating_mul(32));
    if fields.len() - crumbs > limits.max_headers || bytes > limits.max_head_bytes || list_size > peer_limit
    {
        return Err(NetError::HeadersTooLarge);
    }
    Ok(fields)
}

pub(super) struct Section {
    pub status: Option<u16>,
    pub headers: Headers,
    pub length: Option<u64>,
}

pub(super) fn response(fields: Fields, trailers: bool) -> Result<Section, NetError> {
    let mut section = Section {
        status: None,
        headers: vec![],
        length: None,
    };
    for (name, value) in fields {
        if name == b":status" && section.status.is_none() && section.headers.is_empty() && !trailers
        {
            if value.len() != 3 || !value.iter().all(u8::is_ascii_digit) {
                return Err(NetError::InvalidHttp("invalid :status"));
            }
            let status = (value[0] - b'0') as u16 * 100
                + (value[1] - b'0') as u16 * 10
                + (value[2] - b'0') as u16;
            if !(100..600).contains(&status) || status == 101 {
                return Err(NetError::InvalidHttp("unsupported :status"));
            }
            section.status = Some(status);
            continue;
        }
        let name = std::str::from_utf8(&name)
            .map_err(|_| NetError::InvalidHttp("invalid HTTP/2 field name"))?;
        if !token(name)
            || name.bytes().any(|c| c.is_ascii_uppercase())
            || connection_field(name)
            || name == "te"
            || value.first().is_some_and(|c| matches!(c, b' ' | b'\t'))
            || value.last().is_some_and(|c| matches!(c, b' ' | b'\t'))
            || value.iter().any(|&c| (c < 32 && c != b'\t') || c == 127)
        {
            return Err(NetError::InvalidHttp("malformed HTTP/2 field"));
        }
        let value = latin1(&value);
        if name == "content-length" {
            if trailers {
                return Err(NetError::InvalidHttp("unexpected content-length"));
            }
            for n in crate::http::comma_parts(&value) {
                if n.is_empty() || !n.bytes().all(|c| c.is_ascii_digit()) {
                    return Err(NetError::InvalidHttp("invalid content-length"));
                }
                let length = n.parse().unwrap_or(u64::MAX);
                if section
                    .length
                    .replace(length)
                    .is_some_and(|old| old != length)
                {
                    return Err(NetError::InvalidHttp("inconsistent content-length"));
                }
            }
        }
        section.headers.push((name.into(), value));
    }
    if !trailers {
        let status = section.status.ok_or(NetError::InvalidHttp("missing :status"))?;
        if section.length.is_some_and(|n| n != 0) {
            match status {
                100..=199 => return Err(NetError::InvalidHttp("unexpected content-length")),
                204 => return Err(NetError::InvalidHttp("204 with nonempty content")),
                205 => return Err(NetError::InvalidHttp("205 with nonempty content")),
                _ => {}
            }
        }
    }
    Ok(section)
}
