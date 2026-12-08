//! The browser's client identity: the Safari-compatible profile, request
//! destinations, referrer policy and the browser-managed request headers.

use crate::{Host, RequestMode, Url};

pub const SAFARI_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15";
pub const SAFARI_ACCEPT_LANGUAGE: &str = "en-US,en;q=0.9";

/// Referrer URLs longer than this are sent as their origin only.
const MAX_REFERRER_LEN: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientProfile {
    pub user_agent: String,
    pub accept_language: String,
    /// Send `Sec-Fetch-*` on requests to potentially trustworthy URLs.
    pub send_fetch_metadata: bool,
}
impl ClientProfile {
    pub fn safari_macos() -> Self {
        Self {
            user_agent: SAFARI_USER_AGENT.into(),
            accept_language: SAFARI_ACCEPT_LANGUAGE.into(),
            send_fetch_metadata: true,
        }
    }
}
impl Default for ClientProfile {
    fn default() -> Self {
        Self::safari_macos()
    }
}

/// What a request loads, per the Fetch standard's request destination.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RequestDestination {
    #[default]
    Empty,
    Document,
    Style,
    Script,
    Image,
    Font,
}
impl RequestDestination {
    /// The `Sec-Fetch-Dest` token.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Document => "document",
            Self::Style => "style",
            Self::Script => "script",
            Self::Image => "image",
            Self::Font => "font",
        }
    }
    /// Safari's default `Accept` value. Images advertise only formats the
    /// browser decodes (no AVIF, JPEG XL or HEIC).
    pub fn accept(self) -> &'static str {
        match self {
            Self::Document => "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            Self::Style => "text/css,*/*;q=0.1",
            Self::Image => "image/webp,image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5",
            Self::Script | Self::Font | Self::Empty => "*/*",
        }
    }
}

/// W3C Referrer Policy.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ReferrerPolicy {
    NoReferrer,
    NoReferrerWhenDowngrade,
    Origin,
    OriginWhenCrossOrigin,
    SameOrigin,
    StrictOrigin,
    #[default]
    StrictOriginWhenCrossOrigin,
    UnsafeUrl,
}
impl ReferrerPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoReferrer => "no-referrer",
            Self::NoReferrerWhenDowngrade => "no-referrer-when-downgrade",
            Self::Origin => "origin",
            Self::OriginWhenCrossOrigin => "origin-when-cross-origin",
            Self::SameOrigin => "same-origin",
            Self::StrictOrigin => "strict-origin",
            Self::StrictOriginWhenCrossOrigin => "strict-origin-when-cross-origin",
            Self::UnsafeUrl => "unsafe-url",
        }
    }
    /// One policy token, matched without ASCII case (`<meta name="referrer">`,
    /// `referrerpolicy` attributes).
    pub fn parse_token(token: &str) -> Option<Self> {
        let token = token.trim_matches([' ', '\t', '\n', '\r', '\x0c']);
        [
            Self::NoReferrer,
            Self::NoReferrerWhenDowngrade,
            Self::Origin,
            Self::OriginWhenCrossOrigin,
            Self::SameOrigin,
            Self::StrictOrigin,
            Self::StrictOriginWhenCrossOrigin,
            Self::UnsafeUrl,
        ]
        .into_iter()
        .find(|p| p.as_str().eq_ignore_ascii_case(token))
    }
    /// A `Referrer-Policy` header value: the last recognised token wins
    /// (Referrer Policy §8.1).
    pub fn parse_header(header_value: &str) -> Option<Self> {
        header_value.split(',').rev().find_map(Self::parse_token)
    }
}

fn host_is_local(host: &Host) -> bool {
    match host {
        Host::Domain(name) => {
            let name = name.strip_suffix('.').unwrap_or(name);
            name.eq_ignore_ascii_case("localhost")
                || name
                    .get(name.len().saturating_sub(10)..)
                    .is_some_and(|tail| tail.eq_ignore_ascii_case(".localhost"))
        }
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

/// Secure Contexts' "potentially trustworthy URL" for network schemes:
/// `https`, or `http` to a loopback host.
pub fn is_potentially_trustworthy(url: &Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => url.host().is_some_and(host_is_local),
        _ => false,
    }
}

fn serialize_origin_only(url: &Url, host: &Host) -> String {
    match url.port() {
        Some(port) => format!("{}://{host}:{port}/", url.scheme()),
        None => format!("{}://{host}/", url.scheme()),
    }
}

/// The `Referer` value for a request from a document at `referrer` to
/// `target` under `policy` (Referrer Policy §8.3), or `None` to send none.
/// Credentials and fragments are never sent; non-HTTP(S) referrers never leak.
pub fn compute_referrer(referrer: &Url, target: &Url, policy: ReferrerPolicy) -> Option<String> {
    if !matches!(referrer.scheme(), "http" | "https") {
        return None;
    }
    let host = referrer.host()?;
    let origin_only = serialize_origin_only(referrer, host);
    let mut stripped_url = origin_only.clone();
    stripped_url.pop();
    stripped_url.push_str(referrer.path());
    if let Some(query) = referrer.query() {
        stripped_url.push('?');
        stripped_url.push_str(query);
    }
    if stripped_url.len() > MAX_REFERRER_LEN {
        stripped_url.clone_from(&origin_only);
    }
    let downgrade = is_potentially_trustworthy(referrer) && !is_potentially_trustworthy(target);
    let same_origin = referrer.origin().same_origin(&target.origin());
    match policy {
        ReferrerPolicy::NoReferrer => None,
        ReferrerPolicy::UnsafeUrl => Some(stripped_url),
        ReferrerPolicy::Origin => Some(origin_only),
        ReferrerPolicy::NoReferrerWhenDowngrade => (!downgrade).then_some(stripped_url),
        ReferrerPolicy::SameOrigin => same_origin.then_some(stripped_url),
        ReferrerPolicy::StrictOrigin => (!downgrade).then_some(origin_only),
        ReferrerPolicy::OriginWhenCrossOrigin => {
            Some(if same_origin { stripped_url } else { origin_only })
        }
        ReferrerPolicy::StrictOriginWhenCrossOrigin => {
            if same_origin {
                Some(stripped_url)
            } else if downgrade {
                None
            } else {
                Some(origin_only)
            }
        }
    }
}

/// The `Accept-Encoding` Safari sends: Brotli only over TLS.
pub(crate) fn accept_encoding(url: &Url) -> &'static str {
    if url.scheme() == "https" {
        "gzip, deflate, br"
    } else {
        "gzip, deflate"
    }
}

/// The `Sec-Fetch-Mode` token.
pub(crate) fn mode_token(mode: RequestMode) -> &'static str {
    match mode {
        RequestMode::Navigate => "navigate",
        RequestMode::SameOrigin => "same-origin",
        RequestMode::Cors => "cors",
        RequestMode::NoCors => "no-cors",
    }
}
