use crate::{http::header_items, quic::QuicEndpoint, Origin, Url};
use makepad_compact_str::CompactStr;
use std::collections::HashMap;
use std::io;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alternative {
    pub host: CompactStr,
    pub port: u16,
    pub expires: u64,
}
impl Alternative {
    pub(super) fn same_endpoint(&self, other: &Self) -> bool {
        self.port == other.port && self.host == other.host
    }
}

/// The origins with a known alternative, at most [`AltSvcCache::MAX_ORIGINS`] of them.
#[derive(Default)]
pub struct AltSvcCache(HashMap<Origin, Alternative>);

impl AltSvcCache {
    pub const MAX_ORIGINS: usize = 256;

    /// Apply a response from this authenticated origin. now is measured in seconds. Returns an
    /// origin that made room for this one.
    pub fn update(&mut self, origin: &Origin, header: &str, now: u64) -> Option<Origin> {
        let Origin::Tuple { scheme, host, .. } = origin else { return None };
        if scheme != "https" {
            return None;
        }
        if header.trim() == "clear" {
            self.0.remove(origin);
            return None;
        }
        for item in header_items(header) {
            let mut fields = item.split(';');
            let Some((protocol, authority)) = fields.next().and_then(|v| v.split_once('=')) else { continue };
            if protocol.trim() != "h3" {
                continue;
            }
            let Some(authority) = authority.trim().strip_prefix('"').and_then(|v| v.strip_suffix('"')) else {
                continue;
            };
            let Some((name, port)) = authority.rsplit_once(':') else { continue };
            if port.is_empty() || !port.bytes().all(|v| v.is_ascii_digit()) {
                continue;
            }
            let Ok(port) = port.parse::<u16>() else { continue };
            if port == 0 {
                continue;
            }
            let name = if name.is_empty() {
                host.clone()
            } else {
                if name.contains(['@', '/', '?', '#', '\\']) || name.bytes().any(|b| b <= 32 || b == 127) {
                    continue;
                }
                let Ok(url) = Url::parse(&format!("https://{name}:{port}/")) else { continue };
                let Some(host) = url.host() else { continue };
                host.to_compact()
            };
            let mut age = None;
            let mut valid = true;
            for param in fields {
                let Some((k, v)) = param.trim().split_once('=') else { continue };
                if k.eq_ignore_ascii_case("ma") {
                    let v = v.trim();
                    if age.is_some() || !v.bytes().all(|b| b.is_ascii_digit()) {
                        valid = false;
                        break;
                    }
                    age = v.parse::<u64>().ok();
                    valid = age.is_some();
                    if !valid {
                        break;
                    }
                }
            }
            if valid {
                self.0.remove(origin);
                let age = age.unwrap_or(86400);
                if age == 0 { return None; }
                // The route that runs out first makes room.
                let evicted = (self.0.len() >= Self::MAX_ORIGINS).then(|| {
                    self.0.retain(|_, alt| alt.expires > now);
                    (self.0.len() >= Self::MAX_ORIGINS).then(|| self.0.iter().min_by_key(|(_, alt)| alt.expires).map(|(o, _)| o.clone()))
                }).flatten().flatten();
                if let Some(old) = &evicted { self.0.remove(old); }
                self.0.insert(origin.clone(), Alternative { host: name, port, expires: now.saturating_add(age) });
                return evicted;
            }
        }
        None
    }
    pub fn get(&self, origin: &Origin, now: u64) -> Option<&Alternative> {
        self.0.get(origin).filter(|a| now < a.expires)
    }

    /// The route as stored, live or not.
    pub(super) fn stored(&self, origin: &Origin) -> Option<&Alternative> {
        self.0.get(origin)
    }

    pub(super) fn origins(&self) -> impl Iterator<Item = &Origin> {
        self.0.keys()
    }
}
#[derive(Debug)]
pub struct Fallback {
    pub cause: io::Error,
}
/// Poll before submitting a request. A failed trial permits the HTTP/2 path
/// to open its own authenticated connection without replaying a request body.
pub fn connect_or_fallback(endpoint: &mut QuicEndpoint) -> Result<bool, Fallback> {
    let polled = endpoint.poll();
    let closed = endpoint.connection().is_some_and(|c| c.closed());
    if let Some(e) = polled.err().or_else(|| closed.then(|| io::ErrorKind::ConnectionAborted.into())) {
        // One origin can have several addresses to try.
        let peer = endpoint.peer_addr().map_or_else(String::new, |peer| format!("{peer}: "));
        return Err(Fallback { cause: io::Error::new(e.kind(), format!("{peer}{e}")) });
    }
    Ok(endpoint.connection().is_some_and(|c| c.connected()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_route_that_runs_out_first_makes_room() {
        let origin = |i: usize| Url::parse(&format!("https://o{i}.test/")).unwrap().origin();
        let mut cache = AltSvcCache::default();
        for i in 0..AltSvcCache::MAX_ORIGINS {
            assert!(cache.update(&origin(i), &format!("h3=\":443\"; ma={}", 1000 + i), 0).is_none());
        }
        assert_eq!(cache.update(&origin(9999), "h3=\":443\"; ma=5000", 0), Some(origin(0)));
        assert!(cache.get(&origin(0), 0).is_none() && cache.get(&origin(9999), 0).is_some());
        // Expired routes go before any live one.
        assert_eq!(cache.update(&origin(10_000), "h3=\":443\"; ma=10", 1100), None);
        assert!(cache.get(&origin(1), 1100).is_none() && cache.get(&origin(200), 1100).is_some());
    }
}
