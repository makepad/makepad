use crate::{quic::QuicEndpoint, split_header_values, Origin, Url};
use std::collections::HashMap;
use std::io;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alternative {
    pub host: String,
    pub port: u16,
    pub expires: u64,
}
#[derive(Default)]
pub struct AltSvcCache(HashMap<Origin, Alternative>);
impl AltSvcCache {
    /// Apply a response from this authenticated origin. now is measured in seconds.
    pub fn update(&mut self, origin: &Origin, header: &str, now: u64) {
        let Origin::Tuple { scheme, host, .. } = origin else { return };
        if scheme != "https" {
            return;
        }
        if header.trim() == "clear" {
            self.0.remove(origin);
            return;
        }
        for item in split_header_values(header) {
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
                host.to_string()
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
                if age > 0 {
                    self.0.insert(
                        origin.clone(),
                        Alternative { host: name, port, expires: now.saturating_add(age) },
                    );
                }
                return;
            }
        }
    }
    pub fn get(&self, origin: &Origin, now: u64) -> Option<&Alternative> {
        self.0.get(origin).filter(|a| now < a.expires)
    }
}
#[derive(Debug)]
pub struct Fallback {
    pub cause: io::Error,
}
/// Poll before submitting a request. A failed trial permits the HTTP/2 path
/// to open its own authenticated connection without replaying a request body.
pub fn connect_or_fallback(endpoint: &mut QuicEndpoint) -> Result<bool, Fallback> {
    endpoint.poll().map_err(|cause| Fallback { cause })?;
    if endpoint.connection().is_some_and(|c| c.closed()) {
        return Err(Fallback { cause: io::ErrorKind::ConnectionAborted.into() });
    }
    Ok(endpoint.connection().is_some_and(|c| c.connected()))
}
