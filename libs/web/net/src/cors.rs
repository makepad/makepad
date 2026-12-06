use crate::client::is_potentially_trustworthy;
use crate::http::{single, values, Headers};
use crate::{ClientProfile, NetError, NetLimits, NetTransport, Origin, RawHttpRequest};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CredentialsMode {
    Omit,
    SameOrigin,
    Include,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RequestMode {
    Navigate,
    SameOrigin,
    Cors,
    /// A document's own subresource load (`<img>`, `<link>`): it may cross
    /// origins without CORS, and counts as neither a navigation nor same-site.
    NoCors,
}

pub fn check_origin(
    headers: &Headers,
    origin: &Origin,
    credentials: CredentialsMode,
) -> Result<(), NetError> {
    let allowed = single(headers, "access-control-allow-origin")
        .map_err(|_| NetError::Cors)?
        .ok_or(NetError::Cors)?;
    if allowed == "*" && credentials != CredentialsMode::Include {
        return Ok(());
    }
    if allowed != origin.to_string() {
        return Err(NetError::Cors);
    }
    if credentials == CredentialsMode::Include
        && single(headers, "access-control-allow-credentials").map_err(|_| NetError::Cors)?
            != Some("true")
    {
        return Err(NetError::Cors);
    }
    Ok(())
}

fn safelisted(name: &str, value: &str) -> bool {
    if value.len() > 128 {
        return false;
    }
    let safe_bytes = || {
        value
            .bytes()
            .all(|b| !(b < 32 && b != 9 || b == 127 || b"\"():<>?@[\\]{}".contains(&b) || b == b'`'))
    };
    match name {
        "accept" => safe_bytes(),
        "accept-language" | "content-language" => value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" *,-.;=".contains(&b)),
        "content-type" => {
            safe_bytes()
                && matches!(
                    value
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase()
                        .as_str(),
                    "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
                )
        }
        "range" => value
            .strip_prefix("bytes=")
            .and_then(|v| v.split_once('-'))
            .is_some_and(|(a, b)| {
                !a.is_empty()
                    && a.bytes().chain(b.bytes()).all(|n| n.is_ascii_digit())
                    && (b.is_empty()
                        || a.parse::<u64>()
                            .ok()
                            .zip(b.parse::<u64>().ok())
                            .is_some_and(|(x, y)| x <= y))
            }),
        _ => false,
    }
}
fn unsafe_names(headers: &Headers) -> Vec<String> {
    let mut unsafe_fields = Vec::new();
    let mut safe_fields = Vec::new();
    let mut safe_size = 0;
    for (name, value) in headers {
        let name = name.to_ascii_lowercase();
        if safelisted(&name, value) {
            safe_size += value.len();
            safe_fields.push(name);
        } else {
            unsafe_fields.push(name);
        }
    }
    if safe_size > 1024 {
        unsafe_fields.extend(safe_fields);
    }
    unsafe_fields.sort_unstable();
    unsafe_fields.dedup();
    unsafe_fields
}
fn simple_method(method: &str) -> bool {
    matches!(method, "GET" | "POST" | "HEAD")
}
#[derive(Hash, Eq, PartialEq)]
pub(crate) struct Key {
    origin: Origin,
    url: String,
    credentials: bool,
    method: String,
    names: Vec<String>,
}
#[derive(Default)]
pub(crate) struct Preflights(HashMap<Key, Instant>);
impl Preflights {
    pub(crate) fn missing(&mut self, req: &RawHttpRequest, origin: &Origin, credentials: CredentialsMode) -> Option<Key> {
        let names = unsafe_names(&req.headers);
        if names.is_empty() && simple_method(&req.method) {
            return None;
        }
        let key = Key {
            origin: origin.clone(),
            url: req.url.without_fragment(),
            method: req.method.clone(),
            credentials: credentials == CredentialsMode::Include,
            names,
        };
        let now = Instant::now();
        self.0.retain(|_, expiry| *expiry > now);
        if self.0.contains_key(&key) {
            return None;
        }
        Some(key)
    }

    pub(crate) fn record(&mut self, key: Key, expiry: Instant) {
        self.0.insert(key, expiry);
    }
}

impl Key {
    /// Sends the preflight. It carries the browser's identity headers but
    /// never cookies, `Sec-Fetch-User` or the author's own fields.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request<T: NetTransport>(
        &self, transport: &T, req: &RawHttpRequest, origin: &Origin,
        credentials: CredentialsMode, limits: &NetLimits,
        profile: &ClientProfile, sec_fetch_site: &str,
    ) -> Result<Option<Instant>, NetError> {
        let now = Instant::now();
        let mut headers = vec![
            ("Origin".into(), origin.to_string()),
            ("Access-Control-Request-Method".into(), req.method.clone()),
        ];
        if !self.names.is_empty() {
            headers.push(("Access-Control-Request-Headers".into(), self.names.join(", ")));
        }
        if !profile.user_agent.is_empty() {
            headers.push(("User-Agent".into(), profile.user_agent.clone()));
        }
        headers.push(("Accept".into(), "*/*".into()));
        if !profile.accept_language.is_empty() {
            headers.push(("Accept-Language".into(), profile.accept_language.clone()));
        }
        if profile.send_fetch_metadata && is_potentially_trustworthy(&req.url) {
            headers.push(("Sec-Fetch-Dest".into(), "empty".into()));
            headers.push(("Sec-Fetch-Mode".into(), "cors".into()));
            headers.push(("Sec-Fetch-Site".into(), sec_fetch_site.into()));
        }
        let request = RawHttpRequest {
            method: "OPTIONS".into(),
            url: req.url.clone(),
            headers,
            body: vec![],
        };
        let res = transport.round_trip(&request, limits)?;
        if !(200..300).contains(&res.status) {
            return Err(NetError::Cors);
        }
        check_origin(&res.headers, origin, credentials)?;
        let permits = |header, name: &str, is_method: bool| {
            values(&res.headers, header)
                .flat_map(|v| v.split(','))
                .map(str::trim)
                .any(|s| {
                    (s == "*" && !self.credentials && !name.eq_ignore_ascii_case("authorization"))
                        || if is_method {
                            s == name
                        } else {
                            s.eq_ignore_ascii_case(name)
                        }
                })
        };
        if !simple_method(&req.method) && !permits("access-control-allow-methods", &req.method, true)
            || self
                .names
                .iter()
                .any(|k| !permits("access-control-allow-headers", k, false))
        {
            return Err(NetError::Cors);
        }
        let age = single(&res.headers, "access-control-max-age")
            .ok()
            .flatten()
            .map_or(5, |s| s.parse::<u64>().unwrap_or(0));
        Ok(now.checked_add(Duration::from_secs(age)).filter(|expiry| *expiry > now))
    }
}
pub(crate) fn filter_response(headers: &mut Headers, cors: bool, credentials: CredentialsMode) {
    let exposed: Vec<String> = values(headers, "access-control-expose-headers")
        .flat_map(|v| v.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    headers.retain(|(k, _)| {
        let k = k.to_ascii_lowercase();
        !matches!(k.as_str(), "set-cookie" | "set-cookie2")
            && (!cors
                || matches!(
                    k.as_str(),
                    "cache-control"
                        | "content-language"
                        | "content-length"
                        | "content-type"
                        | "expires"
                        | "last-modified"
                        | "pragma"
                )
                || exposed
                    .iter()
                    .any(|s| *s == k || (s == "*" && credentials != CredentialsMode::Include)))
    });
}
