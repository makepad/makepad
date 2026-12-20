//! The browser's client identity: the Safari-compatible profile, request
//! destinations, referrer policy and the browser-managed request headers.

use crate::chromium_order::map_order;
use crate::{http, H2Profile, Headers, Host, RawHttpRequest, RequestMode, Url};

pub const SAFARI_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15";
pub const SAFARI_ACCEPT_LANGUAGE: &str = "en-US,en;q=0.9";

pub const CHROMIUM_MAJOR_VERSION: u32 = 158;
/// The release behind `Sec-CH-UA-Full-Version`; the user agent string stays reduced.
const CHROMIUM_FULL_VERSION: &str = "158.0.8127.108";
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

/// Unquoted values shared by navigator.userAgentData and the HTTP serializers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UaClientHints {
    pub ua_full_version: String,
    pub ua_arch: &'static str,
    pub ua_bitness: &'static str,
    pub ua_platform: &'static str,
    pub ua_platform_version: &'static str,
    pub ua_model: &'static str,
    pub ua_wow64: bool,
    pub ua_mobile: bool,
    pub ua_form_factors: &'static [&'static str],
}

impl UaClientHints {
    /// Coarse Device Memory and Network Information readings shared with Navigator.
    pub const DEVICE_MEMORY: u8 = 8;
    pub const RTT_MS: u16 = 50;
    pub const DOWNLINK_MBPS: u8 = 10;
    pub const EFFECTIVE_TYPE: &'static str = "4g";

    /// Ordered (brand, full version) pairs for the macOS Chrome profile.
    pub fn ua_full_version_list(&self) -> [(&'static str, &str); 3] {
        [
            ("Chromium", &self.ua_full_version),
            ("Not.A/Brand", "24.0.0.0"),
            ("Google Chrome", &self.ua_full_version),
        ]
    }

    pub fn ua_brands(&self) -> [(&'static str, &str); 3] {
        self.ua_full_version_list().map(|(brand, version)| {
            (brand, version.split_once('.').map_or(version, |(major, _)| major))
        })
    }

    fn brands_header(brands: [(&str, &str); 3]) -> String {
        use std::fmt::Write;
        let mut value = String::with_capacity(96);
        for (brand, version) in brands {
            if !value.is_empty() { value.push_str(", "); }
            write!(value, "{brand:?};v={version:?}").unwrap();
        }
        value
    }
}

fn sf_boolean(value: bool) -> &'static str {
    if value { "?1" } else { "?0" }
}

/// A client hint: its field, whether only `Accept-CH` enables it, and its value.
type Hint = (&'static str, bool, fn(&ClientProfile, &UaClientHints) -> Option<String>);
/// The hints in the order Chromium lists them on a navigation.
const HINTS: [Hint; 21] = [
    ("device-memory", true, |_, _| Some(UaClientHints::DEVICE_MEMORY.to_string())),
    ("dpr", true, |profile, _| profile.device_pixel_ratio.clone()),
    ("rtt", true, |_, _| Some(UaClientHints::RTT_MS.to_string())),
    ("downlink", true, |_, _| Some(UaClientHints::DOWNLINK_MBPS.to_string())),
    ("ect", true, |_, _| Some(UaClientHints::EFFECTIVE_TYPE.into())),
    ("sec-ch-device-memory", true, |_, _| Some(UaClientHints::DEVICE_MEMORY.to_string())),
    ("sec-ch-dpr", true, |profile, _| profile.device_pixel_ratio.clone()),
    ("sec-ch-ua", false, |_, ua| Some(UaClientHints::brands_header(ua.ua_brands()))),
    ("sec-ch-ua-mobile", false, |_, ua| Some(sf_boolean(ua.ua_mobile).into())),
    ("sec-ch-ua-full-version", true, |_, ua| Some(format!("{:?}", ua.ua_full_version))),
    ("sec-ch-ua-arch", true, |_, ua| Some(format!("{:?}", ua.ua_arch))),
    ("sec-ch-ua-platform", false, |_, ua| Some(format!("{:?}", ua.ua_platform))),
    ("sec-ch-ua-platform-version", true, |_, ua| Some(format!("{:?}", ua.ua_platform_version))),
    ("sec-ch-ua-model", true, |_, ua| Some(format!("{:?}", ua.ua_model))),
    ("sec-ch-ua-bitness", true, |_, ua| Some(format!("{:?}", ua.ua_bitness))),
    ("sec-ch-ua-wow64", true, |_, ua| Some(sf_boolean(ua.ua_wow64).into())),
    ("sec-ch-ua-full-version-list", true, |_, ua| Some(UaClientHints::brands_header(ua.ua_full_version_list()))),
    ("sec-ch-ua-form-factors", true, |_, ua| {
        Some(ua.ua_form_factors.iter().map(|s| format!("{s:?}")).collect::<Vec<_>>().join(", "))
    }),
    ("sec-ch-prefers-color-scheme", true, |profile, _| profile.sec_ch_prefers_color_scheme.clone()),
    ("sec-ch-prefers-reduced-motion", true, |_, _| Some("no-preference".into())),
    ("sec-ch-prefers-reduced-transparency", true, |_, _| Some("no-preference".into())),
];
/// The order in which Chromium adds the same hints to a subresource's header map.
const HINT_INSERTION: [&str; HINTS.len()] = [
    "sec-ch-ua-arch", "sec-ch-ua-platform", "device-memory", "sec-ch-ua-platform-version", "sec-ch-ua",
    "sec-ch-device-memory", "sec-ch-ua-model", "sec-ch-ua-mobile", "sec-ch-ua-full-version-list",
    "sec-ch-ua-full-version", "sec-ch-ua-bitness", "sec-ch-ua-wow64", "sec-ch-prefers-color-scheme",
    "sec-ch-ua-form-factors", "dpr", "sec-ch-dpr", "rtt", "downlink", "ect",
    "sec-ch-prefers-reduced-motion", "sec-ch-prefers-reduced-transparency",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AcceptedHints([bool; HINTS.len()]);

impl AcceptedHints {
    /// RFC 8942 §3.1. Absent or malformed lists leave the preference alone.
    /// An empty list or a list of unsupported hints replaces it with no hints.
    pub fn from_response(headers: &Headers, top_level: bool) -> Option<Self> {
        if http::values(headers, "clear-site-data").flat_map(http::header_items)
            .any(|value| matches!(value, r#""clientHints""# | r#""cache""# | r#""cookies""# | r#""*""#))
        {
            return Some(Self::default());
        }
        // Subresources can clear a preference but cannot opt the origin in.
        if !top_level {
            return None;
        }
        Self::parse(headers, "accept-ch")
    }

    fn parse(headers: &Headers, field: &str) -> Option<Self> {
        let mut fields = http::values(headers, field).peekable();
        let mut hints = Self::default();
        if fields.peek()?.is_empty() {
            return (fields.count() == 1).then_some(hints);
        }
        for member in fields.flat_map(|v| v.split(',')) {
            let name = member.trim_matches([' ', '\t']);
            // RFC 8941 sf-token allows ':' and '/' in addition to HTTP tchar.
            let mut bytes = name.bytes();
            if !bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'*')
                || !bytes.all(|b| http::tchar(b) || matches!(b, b':' | b'/'))
            {
                return None;
            }
            if let Some(i) = HINTS.iter().position(|(key, ..)| key.eq_ignore_ascii_case(name)) {
                hints.0[i] = true;
            }
        }
        Some(hints)
    }

    /// A retry must be able to supply a critical hint missing from the first request.
    pub(crate) fn needs_restart(self, profile: &ClientProfile, sent: &Headers, response: &Headers) -> bool {
        let Some(critical) = Self::parse(response, "critical-ch") else { return false };
        let Some(ua) = profile.ua_client_hints.as_ref() else { return false };
        HINTS.iter().enumerate().any(|(i, (name, _, value))| {
            self.0[i] && critical.0[i] && !has(sent, name) && value(profile, ua).is_some()
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientProfile {
    pub wire_profile: WireProfile,
    pub user_agent: String,
    pub accept_language: String,
    /// Send `Sec-Fetch-*` on requests to potentially trustworthy URLs.
    pub send_fetch_metadata: bool,
    pub ua_client_hints: Option<UaClientHints>,
    /// The `Sec-CH-Prefers-Color-Scheme` value (`dark` or `light`), sent by the Chromium profile
    /// to origins that ask for it. `None` sends nothing.
    pub sec_ch_prefers_color_scheme: Option<String>,
    /// CSS pixels to device pixels, serialized once for DPR and Sec-CH-DPR.
    pub device_pixel_ratio: Option<String>,
}
impl ClientProfile {
    pub fn safari_macos() -> Self {
        Self {
            wire_profile: WireProfile::SafariMacOs,
            user_agent: SAFARI_USER_AGENT.into(),
            accept_language: SAFARI_ACCEPT_LANGUAGE.into(),
            send_fetch_metadata: true,
            ua_client_hints: None,
            sec_ch_prefers_color_scheme: None,
            device_pixel_ratio: None,
        }
    }
    pub fn chromium_macos(major_version: u32) -> Self {
        let reduced = format!("{major_version}.0.0.0");
        let full = if major_version == CHROMIUM_MAJOR_VERSION { CHROMIUM_FULL_VERSION } else { &reduced };
        Self {
            wire_profile: WireProfile::ChromiumMacOs,
            user_agent: format!("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{reduced} Safari/537.36"),
            accept_language: SAFARI_ACCEPT_LANGUAGE.into(),
            send_fetch_metadata: true,
            ua_client_hints: Some(UaClientHints {
                ua_full_version: full.into(), ua_arch: "arm", ua_bitness: "64", ua_platform: "macOS",
                ua_platform_version: "15.3.0", ua_model: "", ua_wow64: false, ua_mobile: false,
                ua_form_factors: &["Desktop"],
            }),
            sec_ch_prefers_color_scheme: None,
            device_pixel_ratio: Some("1".into()),
        }
    }
    /// The user's colour scheme (`light` or `dark`) for `Sec-CH-Prefers-Color-Scheme`, so
    /// servers that ask for it render the matching theme.
    pub fn with_prefers_color_scheme(mut self, scheme: &str) -> Self {
        self.sec_ch_prefers_color_scheme = Some(scheme.trim().trim_matches('"').into());
        self
    }

    pub fn with_device_pixel_ratio(mut self, ratio: f32) -> Self {
        self.device_pixel_ratio = (ratio.is_finite() && ratio > 0.).then(|| ratio.to_string());
        self
    }
}
impl Default for ClientProfile {
    fn default() -> Self {
        Self::safari_macos()
    }
}

http::http_tokens! {
    /// What a request loads, per the Fetch standard's request destination.
    /// `as_str` gives its `Sec-Fetch-Dest` token (`empty` for none).
    RequestDestination {
        #[default]
        Empty => "empty",
        /// A top-level navigation.
        Document => "document",
        /// A navigation of a nested browsing context (`<iframe>`, `<frame>`): its cookies follow
        /// RFC 6265bis' cross-site rules, `SameSite=Lax` ones only for top-level navigations.
        Iframe => "iframe",
        /// The navigation of an `<object>`'s nested browsing context.
        Object => "object",
        /// The navigation of an `<embed>`'s nested browsing context.
        Embed => "embed",
        /// The navigation of a `<frame>`.
        Frame => "frame",
        Style => "style",
        Script => "script",
        Image => "image",
        Font => "font",
        Audio => "audio",
        Video => "video",
        Track => "track",
        /// A dedicated worker's top-level script; what it imports is a `Script`.
        Worker => "worker",
        SharedWorker => "sharedworker",
        ServiceWorker => "serviceworker",
        AudioWorklet => "audioworklet",
        PaintWorklet => "paintworklet",
        /// A JSON module.
        Json => "json",
        /// A text module.
        Text => "text",
        Manifest => "manifest",
        Xslt => "xslt",
        Report => "report",
        WebIdentity => "webidentity",
        CompressionDictionary => "compression-dictionary",
    }
}

impl RequestDestination {
    /// Top-level and nested documents send `Upgrade-Insecure-Requests` on HTTP.
    /// Chromium also sends it on HTTPS.
    pub fn is_document(self) -> bool {
        matches!(self, Self::Document | Self::Iframe | Self::Object | Self::Embed | Self::Frame)
    }
    /// Fetch's script-like destinations: the response runs as code.
    pub fn is_script_like(self) -> bool {
        matches!(self, Self::Script | Self::Worker | Self::SharedWorker | Self::ServiceWorker | Self::AudioWorklet | Self::PaintWorklet)
    }
    /// Media is compressed already, and is read in ranges of its own bytes.
    fn is_media(self) -> bool {
        matches!(self, Self::Audio | Self::Video)
    }
    /// Safari's default `Accept` value. Images advertise only formats the
    /// browser decodes (no AVIF, JPEG XL or HEIC).
    pub fn accept(self) -> &'static str {
        match self {
            dest if dest.is_document() => "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            Self::Style => "text/css,*/*;q=0.1",
            Self::Image => "image/webp,image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5",
            Self::Json => "application/json,*/*;q=0.5",
            _ => "*/*",
        }
    }
    /// Chrome's default `Accept` values without AVIF and JPEG XL, which have no decoder here.
    pub fn accept_for(self, profile: WireProfile) -> &'static str {
        match (profile, self) {
            (WireProfile::ChromiumMacOs, dest) if dest.is_document() =>
                "text/html,application/xhtml+xml,application/xml;q=0.9,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
            (WireProfile::ChromiumMacOs, Self::Image) => "image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8",
            _ => self.accept(),
        }
    }

    pub fn priority(self, profile: WireProfile) -> &'static str {
        match self {
            dest if dest.is_document() => "u=0, i",
            Self::Style => "u=0",
            Self::Json | Self::Text | Self::Xslt => "u=1",
            dest if dest.is_script_like() => "u=1",
            Self::Font if profile == WireProfile::ChromiumMacOs => "u=0",
            Self::Font | Self::Manifest => "u=2",
            Self::Image | Self::Audio | Self::Video | Self::Track if profile == WireProfile::ChromiumMacOs => "i",
            Self::Image | Self::Audio | Self::Video | Self::Track => "u=3, i",
            Self::CompressionDictionary => "u=4, i",
            _ => "u=1, i",
        }
    }
}

http::http_tokens! {
    /// W3C Referrer Policy.
    ReferrerPolicy {
        NoReferrer => "no-referrer",
        NoReferrerWhenDowngrade => "no-referrer-when-downgrade",
        Origin => "origin",
        OriginWhenCrossOrigin => "origin-when-cross-origin",
        SameOrigin => "same-origin",
        StrictOrigin => "strict-origin",
        #[default]
        StrictOriginWhenCrossOrigin => "strict-origin-when-cross-origin",
        UnsafeUrl => "unsafe-url",
    }
}

impl ReferrerPolicy {
    /// One policy token, matched without ASCII case (`<meta name="referrer">`,
    /// `referrerpolicy` attributes).
    pub fn parse_token(token: &str) -> Option<Self> {
        let token = token.trim_matches([' ', '\t', '\n', '\r', '\x0c']);
        Self::TOKENS.iter().find_map(|&(name, policy)| name.eq_ignore_ascii_case(token).then_some(policy))
    }
    /// A `<meta name=referrer>` value, which also has the keywords that predate the policies
    /// (HTML "standard metadata names").
    pub fn parse_meta(content: &str) -> Option<Self> {
        let content = content.trim_matches([' ', '\t', '\n', '\r', '\x0c']);
        match content.to_ascii_lowercase().as_str() {
            "never" => Some(Self::NoReferrer),
            "default" => Some(Self::default()),
            "always" => Some(Self::UnsafeUrl),
            "origin-when-crossorigin" => Some(Self::OriginWhenCrossOrigin),
            _ => Self::parse_token(content),
        }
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

/// The `Referer` value for a request from a document at `referrer` to
/// `target` under `policy` (Referrer Policy §8.3), or `None` to send none.
/// Credentials and fragments are never sent; non-HTTP(S) referrers never leak.
pub fn compute_referrer(referrer: &Url, target: &Url, policy: ReferrerPolicy) -> Option<String> {
    if !matches!(referrer.scheme(), "http" | "https") {
        return None;
    }
    use ReferrerPolicy::*;
    let host = http::authority(referrer)?;
    let downgrade = || is_potentially_trustworthy(referrer) && !is_potentially_trustworthy(target);
    let include_path = match policy {
        NoReferrer => return None,
        Origin => false,
        UnsafeUrl => true,
        NoReferrerWhenDowngrade | StrictOrigin => {
            if downgrade() { return None; }
            policy == NoReferrerWhenDowngrade
        }
        SameOrigin | OriginWhenCrossOrigin | StrictOriginWhenCrossOrigin => {
            let same = referrer.origin().same_origin(&target.origin());
            if !same && (policy == SameOrigin || (policy == StrictOriginWhenCrossOrigin && downgrade())) {
                return None;
            }
            same
        }
    };
    let mut value = format!("{}://{host}", referrer.scheme());
    let path_len = referrer.path().len() + referrer.query().map_or(0, |q| 1 + q.len());
    if include_path && value.len() + path_len <= MAX_REFERRER_LEN {
        value.reserve(path_len);
        value.push_str(referrer.path());
        if let Some(query) = referrer.query() {
            value.push('?');
            value.push_str(query);
        }
    } else {
        value.push('/');
    }
    Some(value)
}

pub(crate) fn accept_encoding(url: &Url, profile: WireProfile) -> &'static str {
    match profile {
        WireProfile::ChromiumMacOs if is_potentially_trustworthy(url) => "gzip, deflate, br, zstd",
        WireProfile::SafariMacOs if url.scheme() == "https" => "gzip, deflate, br",
        _ => "gzip, deflate",
    }
}

fn has(headers: &Headers, name: &str) -> bool {
    headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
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
    pub accepted_hints: AcceptedHints,
    pub destination: RequestDestination,
    pub mode: RequestMode,
    pub sec_fetch_site: &'a str,
    pub user_activated: bool,
    pub referer: Option<&'a str>,
    pub origin: Option<&'a str>,
    pub jar_cookie: Option<&'a str>,
    /// The request follows a redirect.
    pub redirected: bool,
    pub storage_access: bool,
}

impl ClientProfile {
    pub(crate) fn assemble_headers(&self, wire: &mut RawHttpRequest, h: BrowserHeaders) {
        let profile = self.wire_profile;
        let safari = profile == WireProfile::SafariMacOs;
        let document = h.destination.is_document();
        let secure = is_potentially_trustworthy(&wire.url);
        let metadata = secure && self.send_fetch_metadata;
        let mut ua = None;
        let mut accept: Option<String> = None;
        let mut language = None;
        let mut priority = None;
        let mut cookie = None;
        let mut range = None;
        let mut identity = h.destination.is_media();
        let mut upgrade = document;

        // Move author overrides into their managed slots in one pass. Safari
        // keeps the first UA, priority and cookie. Chromium joins repeats and
        // leaves a subresource's accept, language and priority in its map.
        wire.headers.retain_mut(|(name, value)| {
            let (slot, join) = if name.eq_ignore_ascii_case("Cookie") {
                (&mut cookie, !safari)
            } else if name.eq_ignore_ascii_case("Range") {
                identity = true;
                if safari { return true; }
                (&mut range, true)
            } else if safari && name.eq_ignore_ascii_case("User-Agent") {
                (&mut ua, false)
            } else if (safari || document) && name.eq_ignore_ascii_case("Accept") {
                (&mut accept, true)
            } else if (safari || document) && name.eq_ignore_ascii_case("Accept-Language") {
                (&mut language, true)
            } else if (safari || document) && name.eq_ignore_ascii_case("Priority") {
                (&mut priority, !safari)
            } else {
                if name.eq_ignore_ascii_case("Upgrade-Insecure-Requests") { upgrade = false; }
                return true;
            };
            match slot {
                Some(first) if join => {
                    first.push_str(", ");
                    first.push_str(value);
                }
                Some(_) => (),
                None => *slot = Some(std::mem::take(value)),
            }
            false
        });
        let ua = ua.as_deref().or_else(|| (!self.user_agent.is_empty()).then_some(self.user_agent.as_str()));
        let language = language.as_deref().or_else(|| (!self.accept_language.is_empty()).then_some(self.accept_language.as_str()));
        let accept = accept.as_deref().unwrap_or_else(|| h.destination.accept_for(profile));
        let priority = priority.as_deref().unwrap_or_else(|| h.destination.priority(profile));
        let cookie = cookie.as_deref().or(h.jar_cookie);
        let encoding = if identity { "identity" } else { accept_encoding(&wire.url, profile) };
        let dest = metadata.then_some(h.destination.as_str());
        let site = metadata.then_some(h.sec_fetch_site);
        let mode = metadata.then_some(mode_token(h.mode));
        let user = (metadata && (safari || document) && h.mode == RequestMode::Navigate && h.user_activated).then_some("?1");
        let field = |name: &str, value: &str| (name.to_owned(), value.to_owned());

        if safari {
            let mut push = |name: &str, value: Option<&str>| {
                if let Some(value) = value {
                    wire.headers.push(field(name, value));
                }
            };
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
            return;
        }

        // Chromium writes a navigation as a fixed list and a subresource
        // through a header map. Its network service appends the rest.
        let mut author = std::mem::take(&mut wire.headers);
        let mut hints: Headers = self.ua_client_hints.as_ref().filter(|_| secure).map_or_else(Headers::new, |ua| {
            HINTS.iter().zip(h.accepted_hints.0)
                .filter(|((name, opt_in, _), accepted)| (!opt_in || *accepted) && !has(&author, name))
                .filter_map(|((name, _, value), _)| value(self, ua).map(|value| (name.to_string(), value)))
                .collect()
        });
        let user_agent = ua.filter(|_| !has(&author, "User-Agent")).map(|value| field("User-Agent", value));
        let mut origin = h.origin.map(|origin| field("Origin", origin));
        let mut out;
        if document {
            // A redirect replaces the hints, which puts them behind the fields that stay.
            out = if h.redirected { Vec::new() } else { std::mem::take(&mut hints) };
            if upgrade {
                out.push(field("Upgrade-Insecure-Requests", "1"));
            }
            out.append(&mut author);
            out.extend(user_agent);
            out.extend(origin.take());
        } else {
            // An element's CORS request carries its origin in the map; fetch and XHR add it later.
            let mut map: Headers = origin.take_if(|_| h.destination != RequestDestination::Empty).into_iter().collect();
            author.sort_by_cached_key(|(name, _)| name.to_ascii_lowercase());
            map.append(&mut author);
            hints.sort_by_key(|(name, _)| HINT_INSERTION.iter().position(|key| key == name));
            map.append(&mut hints);
            map.extend(user_agent);
            out = map_order(map);
        }
        let mut push = |name: &str, value: Option<&str>| {
            if let Some(value) = value.filter(|_| !has(&out, name)) {
                out.push(field(name, value));
            }
        };
        push("Accept", Some(accept));
        push("Origin", origin.as_ref().map(|(_, value)| value.as_str()));
        push("Sec-Fetch-Site", site);
        push("Sec-Fetch-Mode", mode);
        push("Sec-Fetch-User", user);
        push("Sec-Fetch-Dest", dest);
        push("Sec-Fetch-Storage-Access", (metadata && h.storage_access).then_some("active"));
        for (name, value) in &hints { push(name, Some(value)); }
        push("Referer", h.referer);
        push("Accept-Encoding", Some(encoding));
        push("Accept-Language", language);
        push("Cookie", cookie);
        push("Range", range.as_deref());
        push("Priority", Some(priority));
        wire.headers = out;
    }
}

#[cfg(test)]
mod tests {
    use crate::http::values;
    use crate::*;

    #[test]
    fn managed_header_repeats_follow_the_wire_profile() {
        let assemble = |profile: ClientProfile| {
            let names = ["Accept", "Cookie", "Priority", "Range", "User-Agent"];
            let headers = names.iter().flat_map(|&name| {
                [(name.into(), "first".into()), (name.to_ascii_lowercase(), "second".into())]
            }).collect();
            let mut wire = RawHttpRequest {
                method: "GET".into(), url: Url::parse("https://example.test/").unwrap(), headers, body: Vec::new(),
            };
            profile.assemble_headers(&mut wire, super::BrowserHeaders {
                accepted_hints: Default::default(), destination: RequestDestination::Document, mode: RequestMode::Navigate,
                sec_fetch_site: "none", user_activated: true, referer: None, origin: None, jar_cookie: Some("jar"),
                redirected: false, storage_access: false,
            });
            assert_eq!(values(&wire.headers, "accept-encoding").next(), Some("identity"));
            names.map(|name| values(&wire.headers, name).collect::<Vec<_>>().join("|"))
        };
        assert_eq!(assemble(ClientProfile::safari_macos()),
            ["first, second", "first", "first", "first|second", "first"]);
        assert_eq!(assemble(ClientProfile::chromium_macos(CHROMIUM_MAJOR_VERSION)),
            ["first, second", "first, second", "first, second", "first, second", "first|second"]);
    }

    #[test]
    fn meta_referrer_keywords_map_to_policies() {
        for (content, policy) in [
            (" Never\n", Some(ReferrerPolicy::NoReferrer)), ("default", Some(ReferrerPolicy::default())),
            ("ALWAYS", Some(ReferrerPolicy::UnsafeUrl)), ("same-origin", Some(ReferrerPolicy::SameOrigin)),
            ("origin-when-crossorigin", Some(ReferrerPolicy::OriginWhenCrossOrigin)), ("", None), ("nothing", None),
        ] {
            assert_eq!(ReferrerPolicy::parse_meta(content), policy, "{content}");
        }
    }
    #[test]
    fn client_profile_emits_sec_ch_prefers_color_scheme_on_secure_chromium_requests() {
        let secure = Url::parse("https://hints.test/").unwrap();
        let plain = Url::parse("http://hints.test/").unwrap();
        let mut mock = MockTransport::default();
        for url in [&secure, &plain] {
            let mut response = RawHttpResponse::new(200, []);
            response.headers = vec![
                ("Accept-CH".into(), "Sec-CH-Prefers-Color-Scheme".into()), ("Cache-Control".into(), "no-store".into()),
            ];
            mock.insert("GET", url, response);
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
        assert_eq!(hint(&client), None, "the origin has not asked yet");
        client.fetch(FetchRequest::get(secure.clone())).unwrap();
        assert_eq!(hint(&client).as_deref(), Some("dark"), "secure chromium navigation");
        let names: Vec<String> = client.transport.requests().pop().unwrap().headers.into_iter().map(|(k, _)| k).collect();
        let at = |n: &str| names.iter().position(|k| k == n).unwrap();
        assert_eq!(at("sec-ch-prefers-color-scheme"), at("sec-ch-ua-platform") + 1, "hint joins the client hints");
        client.fetch_with_meta(FetchRequest::no_cors(secure.clone(), secure.origin()), FetchMetadata {
            destination: RequestDestination::Image, ..Default::default()
        }).unwrap();
        assert_eq!(hint(&client).as_deref(), Some("dark"), "secure chromium subresource");
        client.fetch(FetchRequest::get(plain)).unwrap();
        assert_eq!(hint(&client), None, "insecure request");
        client.profile = ClientProfile::chromium_macos(158).with_prefers_color_scheme("\"light\"");
        client.fetch(FetchRequest::get(secure.clone())).unwrap();
        assert_eq!(hint(&client).as_deref(), Some("light"), "the value is a token, not a string");
        client.profile = ClientProfile::safari_macos().with_prefers_color_scheme("dark");
        client.fetch(FetchRequest::get(secure)).unwrap();
        assert_eq!(hint(&client), None, "safari sends no client hints");
    }
}
