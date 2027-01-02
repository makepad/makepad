//! Which web addresses a view may load: data that the view's owner sets and that the process which
//! loads the page enforces.
//!
//! An address alone tells of a private host only if it is written as one. A name also has to be
//! resolved ([`WebReach::host_to_resolve`], [`WebReach::allows_ip`]) before anything is loaded from it.
use crate::makepad_micro_serde::*;
use std::net::{IpAddr, Ipv4Addr};

/// Names that are never public, with everything below them.
const PRIVATE_NAMES: [&str; 15] = [
    "localhost", "localdomain", "localdomain6", "local", "internal", "intranet", "lan", "home", "corp", "home.arpa", "test", "invalid", "ip6-localhost", "ip6-loopback", "localhost6",
];
/// A longer address is no address that somebody means.
const LONGEST: usize = 2048;

/// An http(s) address in its parts, as far as they say who answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebAddress {
    pub is_secure: bool,
    pub host: WebHost,
    pub port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebHost {
    /// In lower case, without a dot at its end.
    Name(String),
    Ip(IpAddr),
}

/// What is loaded from an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebLoad {
    /// The document of the view itself.
    Page,
    /// A document inside another one.
    Frame,
    /// Anything that a document asks for.
    Resource,
}

/// The addresses that a view may load.
#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub enum WebReach {
    #[default]
    Any,
    /// Hosts that anybody on the internet reaches.
    Public,
    /// Those, and the one origin (scheme, host and port) of this address, wherever that is.
    PublicAnd { origin: String },
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_broadcast() || ip.is_documentation() || ip.is_multicast()
        || a == 0 || a >= 240
        // Shared by a provider's customers, for protocols, and for measuring.
        || a == 100 && b & 0xc0 == 64 || (a, b, c) == (192, 0, 0) || a == 198 && b & 0xfe == 18)
}

/// Whether anybody on the internet can reach it.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => match ip.segments() {
            // A network without IPv4 writes those addresses so.
            [0x64, 0xff9b, 0, 0, 0, 0, high, low] => is_public_v4(Ipv4Addr::from(u32::from(high) << 16 | u32::from(low))),
            // Only this block is given out. In it: tunnels, which hide another address, and documentation.
            [a, b, ..] => a & 0xe000 == 0x2000 && a != 0x2002 && !(a == 0x2001 && (b < 0x200 || b == 0xdb8)) && a & 0xfff0 != 0x3ff0,
        },
    }
}

impl WebAddress {
    /// Reads an http(s) address; any other, and one that a browser could read in another way, is an error.
    pub fn read(url: &str) -> Result<Self, String> {
        if url.len() > LONGEST {
            return Err("the address is too long".into());
        }
        // Browsers drop or turn round some of these, so that they would read another address than this does.
        if url.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\') {
            return Err("the address has a space, a backslash or a hidden character in it".into());
        }
        const BEGIN: &str = "the address must begin with https:// or http://";
        let (scheme, rest) = url.split_once(':').ok_or(BEGIN)?;
        let is_secure = scheme.eq_ignore_ascii_case("https");
        if !is_secure && !scheme.eq_ignore_ascii_case("http") {
            return Err(format!("only https:// and http:// pages can be shown, not {}:", scheme.chars().take(20).collect::<String>()));
        }
        let rest = rest.strip_prefix("//").ok_or(BEGIN)?;
        let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
        if authority.contains('@') {
            return Err("an address with a user name in it is not shown".into());
        }
        const PORT: &str = "the address has no port that can be read";
        let (host, port) = match authority.strip_prefix('[') {
            Some(v6) => {
                let (ip, port) = v6.split_once(']').ok_or("the address has half a bracket")?;
                let ip = ip.parse().map_err(|_| "the address is no IPv6 address")?;
                (WebHost::Ip(IpAddr::V6(ip)), port.strip_prefix(':').or(port.is_empty().then_some("")).ok_or(PORT)?)
            }
            None => {
                let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
                (WebHost::read(host)?, port)
            }
        };
        let port = match port {
            "" if is_secure => 443,
            "" => 80,
            port => port.bytes().all(|b| b.is_ascii_digit()).then(|| port.parse().ok()).flatten().ok_or(PORT)?,
        };
        Ok(Self { is_secure, host, port })
    }

    /// Whether the address is written as one that anybody on the internet can reach.
    pub fn is_public(&self) -> bool {
        match &self.host {
            WebHost::Ip(ip) => is_public_ip(*ip),
            WebHost::Name(name) => name.contains('.') && !name.starts_with("localhost.")
                && !PRIVATE_NAMES.iter().any(|private| name.strip_suffix(private).is_some_and(|before| before.is_empty() || before.ends_with('.'))),
        }
    }
}

impl WebHost {
    fn read(text: &str) -> Result<Self, String> {
        let name = text.strip_suffix('.').unwrap_or(text).to_ascii_lowercase();
        // Letters of other scripts are written in their ASCII form (xn--) where they are meant.
        if name.is_empty() || name.split('.').any(str::is_empty) || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')) {
            return Err("the address has no host that can be read".into());
        }
        // A browser reads a last part that is a number as an IPv4 address, in some ways to write one that
        // look like none (2130706433, 0x7f.1). Only the plain way passes here.
        let last = name.rsplit('.').next().unwrap_or_default();
        if last.bytes().all(|b| b.is_ascii_digit()) || last.starts_with("0x") {
            return name.parse().map(|ip| Self::Ip(IpAddr::V4(ip))).map_err(|_| "the address is a number that is no plain IPv4 address".into());
        }
        Ok(Self::Name(name))
    }
}

impl WebReach {
    fn is_own(&self, address: &WebAddress) -> bool {
        matches!(self, Self::PublicAnd { origin } if WebAddress::read(origin).as_ref() == Ok(address))
    }

    /// Whether this may be loaded, by its address alone.
    pub fn allows(&self, url: &str, load: WebLoad) -> bool {
        if *self == Self::Any || url == "about:blank" {
            return true;
        }
        // What is in the document itself, or was made by it, comes from nowhere.
        let has = |scheme: &str| url.get(..scheme.len()).is_some_and(|start| start.eq_ignore_ascii_case(scheme));
        if load != WebLoad::Page && (url == "about:srcdoc" || has("data:") || has("blob:")) {
            return true;
        }
        WebAddress::read(url).is_ok_and(|address| address.is_public() || self.is_own(&address))
    }

    /// The name and port to resolve before an allowed address is loaded: each of its addresses has to
    /// pass [`Self::allows_ip`]. `None` where there is nothing to find out.
    pub fn host_to_resolve(&self, url: &str) -> Option<(String, u16)> {
        if *self == Self::Any {
            return None;
        }
        let address = WebAddress::read(url).ok().filter(|address| !self.is_own(address))?;
        match address.host {
            WebHost::Name(name) => Some((name, address.port)),
            WebHost::Ip(_) => None,
        }
    }

    pub fn allows_ip(&self, ip: IpAddr) -> bool {
        *self == Self::Any || is_public_ip(ip)
    }

    /// Resolves `host` with `resolve` and says whether all that it leads to is allowed. A name that leads
    /// nowhere is not. It may take seconds: for a worker.
    pub fn allows_resolved(&self, host: &str, port: u16, resolve: impl FnOnce(&str, u16) -> std::io::Result<Vec<IpAddr>>) -> std::io::Result<bool> {
        let all = resolve(host, port)?;
        Ok(!all.is_empty() && all.into_iter().all(|ip| self.allows_ip(ip)))
    }
}

/// Resolves a name as the operating system does.
pub fn resolve(host: &str, port: u16) -> std::io::Result<Vec<IpAddr>> {
    use std::net::ToSocketAddrs;
    Ok((host, port).to_socket_addrs()?.map(|address| address.ip()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host in each block that a local network gives out.
    const PRIVATE_BLOCKS: [[u8; 4]; 3] = [[10, 77, 0, 1], [172, 16, 77, 1], [192, 168, 77, 1]];

    #[test]
    fn a_public_view_goes_to_public_hosts_only() {
        let reach = WebReach::Public;
        for good in ["https://example.com/", "http://example.com:8080/a?b", "https://93.184.215.14/", "https://[2606:4700:4700::1111]/", "about:blank"] {
            assert!(reach.allows(good, WebLoad::Page), "{good}");
        }
        for bad in [
            "file:///etc/passwd", "data:text/html,x", "chrome://settings", "javascript:alert(1)", "http://localhost/", "http://localhost.localdomain/", "http://a.localdomain/", "http://localhost.example.com/",
            "http://ip6-localhost/", "http://x.invalid/", "http://127.0.0.1:8124/", "http://[::1]/", "http://[::ffff:127.0.0.1]/", "http://[64:ff9b::7f00:1]/", "https://a@example.com/",
        ] {
            assert!(!reach.allows(bad, WebLoad::Page) && WebReach::Any.allows(bad, WebLoad::Page), "{bad}");
        }
        for block in PRIVATE_BLOCKS {
            assert!(!reach.allows(&format!("http://{}/", Ipv4Addr::from(block)), WebLoad::Page), "{block:?}");
        }
        // Inside a document these come from the document; private hosts stay out of reach there too.
        for own in ["data:image/png;base64,x", "blob:https://example.com/1", "about:srcdoc"] {
            assert!(reach.allows(own, WebLoad::Resource) && reach.allows(own, WebLoad::Frame), "{own}");
        }
        assert!(!reach.allows("http://127.0.0.1:8124/", WebLoad::Resource) && !reach.allows("file:///etc/passwd", WebLoad::Frame));
    }

    #[test]
    fn one_private_origin_is_that_scheme_host_and_port() {
        let reach = WebReach::PublicAnd { origin: "http://127.0.0.1:3000/app?x".into() };
        assert!(reach.allows("http://127.0.0.1:3000/b", WebLoad::Page) && reach.allows("https://example.com/", WebLoad::Page));
        for bad in ["http://127.0.0.1:8124/", "https://127.0.0.1:3000/", "http://127.0.0.2:3000/", "http://localhost:3000/", "http://127.0.0.1/"] {
            assert!(!reach.allows(bad, WebLoad::Page) && !reach.allows(bad, WebLoad::Resource), "{bad}");
        }
    }

    #[test]
    fn a_name_counts_by_what_it_leads_to() {
        let reach = WebReach::PublicAnd { origin: "http://printer.local:631/".into() };
        assert_eq!(reach.host_to_resolve("https://Example.com/a"), Some(("example.com".into(), 443)));
        for none in ["http://printer.local:631/x", "https://93.184.215.14/", "data:text/html,x"] {
            assert_eq!(reach.host_to_resolve(none), None, "{none}");
        }
        assert_eq!(WebReach::Any.host_to_resolve("https://example.com/"), None);
        let leads_to = |all: Vec<IpAddr>| reach.allows_resolved("example.com", 443, |_, _| Ok(all)).unwrap();
        let leads = |all: &[&str]| leads_to(all.iter().map(|ip| ip.parse().unwrap()).collect());
        assert!(leads(&["93.184.215.14", "2606:4700:4700::1111"]) && leads(&["64:ff9b::5db8:d70e"]));
        for bad in ["127.0.0.1", "169.254.169.254", "0.0.0.0", "::1", "::", "fd00::1", "fe80::1", "::ffff:127.0.0.1", "64:ff9b::7f00:1"] {
            assert!(!leads(&[bad]) && !leads(&["93.184.215.14", bad]), "{bad}");
        }
        for block in PRIVATE_BLOCKS {
            let ip = Ipv4Addr::from(block);
            assert!(!leads_to(vec![ip.into()]) && !leads_to(vec![ip.to_ipv6_mapped().into()]), "{ip}");
        }
        assert!(!leads(&[]));
    }

    #[test]
    fn it_travels_as_json() {
        for reach in [WebReach::Any, WebReach::Public, WebReach::PublicAnd { origin: "http://a:1/\"".into() }] {
            assert_eq!(WebReach::deserialize_json(&reach.serialize_json()).unwrap(), reach);
        }
    }
}
