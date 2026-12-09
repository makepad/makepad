//! The browser's client identity: the Safari-compatible profile, request
//! destinations, referrer policy and the browser-managed request headers.

use crate::{H2Profile, Host, RawHttpRequest, RequestMode, Url};

pub const SAFARI_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15";
pub const SAFARI_ACCEPT_LANGUAGE: &str = "en-US,en;q=0.9";

pub const CHROMIUM_MAJOR_VERSION: u32 = 158;
pub const CHROMIUM_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WireProfile {
    #[default]
    SafariMacOs,
    ChromiumMacOs,
}

impl WireProfile {
    pub fn h2_profile(self) -> H2Profile {
        match self {
            Self::SafariMacOs => H2Profile::Safari,
            Self::ChromiumMacOs => H2Profile::Chromium,
        }
    }
}

/// Referrer URLs longer than this are sent as their origin only.
const MAX_REFERRER_LEN: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientProfile {
    pub wire_profile: WireProfile,
    pub user_agent: String,
    pub accept_language: String,
    /// Send `Sec-Fetch-*` on requests to potentially trustworthy URLs.
    pub send_fetch_metadata: bool,
    pub sec_ch_ua: Option<String>,
    pub sec_ch_ua_mobile: Option<String>,
    pub sec_ch_ua_platform: Option<String>,
    /// The `Sec-CH-Prefers-Color-Scheme` wire value (`"dark"` or `"light"`, quoted), sent on
    /// secure Chromium-profile requests. `None` sends nothing.
    pub sec_ch_prefers_color_scheme: Option<String>,
}
impl ClientProfile {
    pub fn safari_macos() -> Self {
        Self {
            wire_profile: WireProfile::SafariMacOs,
            user_agent: SAFARI_USER_AGENT.into(),
            accept_language: SAFARI_ACCEPT_LANGUAGE.into(),
            send_fetch_metadata: true,
            sec_ch_ua: None,
            sec_ch_ua_mobile: None,
            sec_ch_ua_platform: None,
            sec_ch_prefers_color_scheme: None,
        }
    }
    pub fn chromium_macos(major_version: u32) -> Self {
        Self {
            wire_profile: WireProfile::ChromiumMacOs,
            user_agent: format!("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major_version}.0.0.0 Safari/537.36"),
            accept_language: SAFARI_ACCEPT_LANGUAGE.into(),
            send_fetch_metadata: true,
            sec_ch_ua: Some(format!(r#""Not.A/Brand";v="24", "Chromium";v="{major_version}""#)),
            sec_ch_ua_mobile: Some("?0".into()),
            sec_ch_ua_platform: Some(r#""macOS""#.into()),
            sec_ch_prefers_color_scheme: None,
        }
    }
    /// Advertises the user's colour scheme (`"light"` or `"dark"`) in
    /// `Sec-CH-Prefers-Color-Scheme`, so servers render the matching theme.
    pub fn with_prefers_color_scheme(mut self, scheme: &str) -> Self {
        self.sec_ch_prefers_color_scheme = Some(format!("\"{}\"", scheme.trim().trim_matches('"')));
        self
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
    /// A top-level navigation.
    Document,
    /// A navigation of a nested browsing context (`<iframe>`, `<frame>`): its cookies follow
    /// RFC 6265bis' cross-site rules, `SameSite=Lax` ones only for top-level navigations.
    Iframe,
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
            Self::Iframe => "iframe",
            Self::Style => "style",
            Self::Script => "script",
            Self::Image => "image",
            Self::Font => "font",
        }
    }
    /// Top-level and nested documents send `Upgrade-Insecure-Requests` on HTTP.
    /// Chromium also sends it on HTTPS.
    pub fn is_document(self) -> bool {
        matches!(self, Self::Document | Self::Iframe)
    }
    /// Safari's default `Accept` value. Images advertise only formats the
    /// browser decodes (no AVIF, JPEG XL or HEIC).
    pub fn accept(self) -> &'static str {
        match self {
            Self::Document | Self::Iframe => "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            Self::Style => "text/css,*/*;q=0.1",
            Self::Image => "image/webp,image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5",
            Self::Script | Self::Font | Self::Empty => "*/*",
        }
    }
    pub fn accept_for(self, profile: WireProfile) -> &'static str {
        match (profile, self) {
            (WireProfile::ChromiumMacOs, Self::Document | Self::Iframe) =>
                "text/html,application/xhtml+xml,application/xml;q=0.9,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
            (WireProfile::ChromiumMacOs, Self::Image) => "image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8",
            _ => self.accept(),
        }
    }

    pub fn priority(self, profile: WireProfile) -> &'static str {
        match self {
            Self::Document | Self::Iframe => "u=0, i",
            Self::Style => "u=0",
            Self::Script => "u=1",
            Self::Font => "u=2",
            Self::Image if profile == WireProfile::ChromiumMacOs => "u=2, i",
            Self::Image => "u=3, i",
            Self::Empty => "u=1, i",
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
/// `https`/`wss`, or `http`/`ws` to a loopback host.
pub fn is_potentially_trustworthy(url: &Url) -> bool {
    match url.scheme() {
        "https" | "wss" => true,
        "http" | "ws" => url.host().is_some_and(host_is_local),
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

pub(crate) fn accept_encoding(url: &Url, profile: WireProfile) -> &'static str {
    match (url.scheme(), profile) {
        ("https", WireProfile::ChromiumMacOs) => "gzip, deflate, br, zstd",
        ("https", WireProfile::SafariMacOs) => "gzip, deflate, br",
        _ => "gzip, deflate",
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

pub(crate) struct BrowserHeaders<'a> {
    pub destination: RequestDestination,
    pub mode: RequestMode,
    pub sec_fetch_site: &'a str,
    pub user_activated: bool,
    pub referer: Option<&'a str>,
    pub origin: Option<&'a str>,
    pub jar_cookie: Option<&'a str>,
}

impl ClientProfile {
    pub(crate) fn assemble_headers(&self, wire: &mut RawHttpRequest, h: BrowserHeaders) {
        let profile = self.wire_profile;
        let document = h.destination.is_document();
        let secure = is_potentially_trustworthy(&wire.url);
        let metadata = secure && self.send_fetch_metadata;
        let mut ua = None;
        let mut accept = None;
        let mut language = None;
        let mut priority = None;
        let mut cookie = None;
        let mut range = false;
        let mut has_upgrade = false;
        // Move author overrides into their managed slots. The remaining fields keep their order.
        wire.headers.retain_mut(|(name, value)| {
            let slot = if name.eq_ignore_ascii_case("User-Agent") { &mut ua }
                else if name.eq_ignore_ascii_case("Accept") { &mut accept }
                else if name.eq_ignore_ascii_case("Accept-Language") { &mut language }
                else if name.eq_ignore_ascii_case("Priority") { &mut priority }
                else if name.eq_ignore_ascii_case("Cookie") { &mut cookie }
                else {
                    range |= name.eq_ignore_ascii_case("Range");
                    has_upgrade |= name.eq_ignore_ascii_case("Upgrade-Insecure-Requests");
                    return true;
                };
            slot.get_or_insert_with(|| std::mem::take(value));
            false
        });
        let ua = ua.as_deref().or_else(|| (!self.user_agent.is_empty()).then_some(self.user_agent.as_str()));
        let language = language.as_deref().or_else(|| (!self.accept_language.is_empty()).then_some(self.accept_language.as_str()));
        let accept = accept.as_deref().unwrap_or_else(|| h.destination.accept_for(profile));
        let priority = priority.as_deref().unwrap_or_else(|| h.destination.priority(profile));
        let cookie = cookie.as_deref().or(h.jar_cookie);
        let encoding = if range { "identity" } else { accept_encoding(&wire.url, profile) };
        let dest = metadata.then_some(h.destination.as_str());
        let site = metadata.then_some(h.sec_fetch_site);
        let mode = metadata.then_some(mode_token(h.mode));
        let user = (metadata && h.mode == RequestMode::Navigate && h.user_activated).then_some("?1");
        let upgrade = document && !has_upgrade;
        let mut push = |name: &str, value: Option<&str>| {
            if let Some(value) = value {
                wire.headers.push((name.into(), value.into()));
            }
        };
        match profile {
            WireProfile::SafariMacOs => {
                push("Sec-Fetch-Dest", dest);
                push("User-Agent", ua);
                push("Accept", Some(accept));
                push("Upgrade-Insecure-Requests", (upgrade && wire.url.scheme() == "http").then_some("1"));
                push("Origin", h.origin);
                push("Referer", h.referer);
                push("Sec-Fetch-Site", site);
                push("Sec-Fetch-Mode", mode);
                push("Sec-Fetch-User", user);
                push("Accept-Language", language);
                push("Priority", Some(priority));
                push("Accept-Encoding", Some(encoding));
                push("Cookie", cookie);
            }
            WireProfile::ChromiumMacOs => {
                push("Origin", h.origin);
                if document {
                    if secure {
                        push("Sec-CH-UA", self.sec_ch_ua.as_deref());
                        push("Sec-CH-UA-Mobile", self.sec_ch_ua_mobile.as_deref());
                        push("Sec-CH-UA-Platform", self.sec_ch_ua_platform.as_deref());
                        push("Sec-CH-Prefers-Color-Scheme", self.sec_ch_prefers_color_scheme.as_deref());
                    }
                    push("Upgrade-Insecure-Requests", upgrade.then_some("1"));
                    push("User-Agent", ua);
                } else {
                    if secure { push("Sec-CH-UA-Platform", self.sec_ch_ua_platform.as_deref()); }
                    push("User-Agent", ua);
                    if secure {
                        push("Sec-CH-UA", self.sec_ch_ua.as_deref());
                        push("Sec-CH-UA-Mobile", self.sec_ch_ua_mobile.as_deref());
                        push("Sec-CH-Prefers-Color-Scheme", self.sec_ch_prefers_color_scheme.as_deref());
                    }
                }
                push("Accept", Some(accept));
                push("Accept-Language", language);
                push("Sec-Fetch-Site", site);
                push("Sec-Fetch-Mode", mode);
                if document { push("Sec-Fetch-User", user); }
                push("Sec-Fetch-Dest", dest);
                push("Referer", h.referer);
                push("Accept-Encoding", Some(encoding));
                push("Cookie", cookie);
                push("Priority", Some(priority));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::http::values;
    use crate::*;

    #[test]
    fn client_profile_emits_sec_ch_prefers_color_scheme_on_secure_chromium_requests() {
        let secure = Url::parse("https://hints.test/").unwrap();
        let plain = Url::parse("http://hints.test/").unwrap();
        let mut mock = MockTransport::default();
        for url in [&secure, &plain] {
            mock.insert("GET", url, RawHttpResponse::new(200, []));
        }
        let mut client = FetchClient::new(mock);
        let hint = |client: &FetchClient<MockTransport>| {
            let last = client.transport.requests().pop().unwrap();
            let hint = values(&last.headers, "sec-ch-prefers-color-scheme").next().map(str::to_owned);
            hint
        };
        assert_eq!(ClientProfile::chromium_macos(158).sec_ch_prefers_color_scheme, None, "default chromium sends no hint");
        assert_eq!(ClientProfile::safari_macos().sec_ch_prefers_color_scheme, None, "default safari sends no hint");
        client.profile = ClientProfile::chromium_macos(158).with_prefers_color_scheme("dark");
        client.fetch(FetchRequest::get(secure.clone())).unwrap();
        assert_eq!(hint(&client).as_deref(), Some("\"dark\""), "secure chromium navigation");
        let names: Vec<String> = client.transport.requests().pop().unwrap().headers.into_iter().map(|(k, _)| k).collect();
        let at = |n: &str| names.iter().position(|k| k == n).unwrap();
        assert_eq!(at("Sec-CH-Prefers-Color-Scheme"), at("Sec-CH-UA-Platform") + 1, "hint joins the client hints");
        client.fetch_with_meta(FetchRequest::no_cors(secure.clone(), secure.origin()), FetchMetadata {
            destination: RequestDestination::Image, ..Default::default()
        }).unwrap();
        assert_eq!(hint(&client).as_deref(), Some("\"dark\""), "secure chromium subresource");
        client.fetch(FetchRequest::get(plain)).unwrap();
        assert_eq!(hint(&client), None, "insecure request");
        client.profile = ClientProfile::chromium_macos(158).with_prefers_color_scheme("\"light\"");
        client.fetch(FetchRequest::get(secure.clone())).unwrap();
        assert_eq!(hint(&client).as_deref(), Some("\"light\""), "a quoted value is not quoted twice");
        client.profile = ClientProfile::safari_macos().with_prefers_color_scheme("dark");
        client.fetch(FetchRequest::get(secure)).unwrap();
        assert_eq!(hint(&client), None, "safari sends no client hints");
    }
}
