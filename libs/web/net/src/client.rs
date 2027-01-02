//! The browser's client identity: the Safari-compatible, Chromium-compatible and Makepad
//! profiles, request destinations, referrer policy and the browser-managed request headers.

use crate::chromium_order::map_order;
use crate::{http, H2Profile, Headers, Host, RawHttpRequest, RequestMode, Url};
use makepad_compact_str::CompactStr;

pub const SAFARI_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15";
pub const SAFARI_ACCEPT_LANGUAGE: &str = "en-US,en;q=0.9";

pub const CHROMIUM_MAJOR_VERSION: u32 = 158;
/// The release behind `Sec-CH-UA-Full-Version`; the user agent string stays reduced.
const CHROMIUM_FULL_VERSION: &str = "158.0.8127.108";
/// A user agent per system, in the order of [`ClientPlatform`], with `$product` before the engine.
macro_rules! user_agents {
    ($product:literal) => {
        [
            user_agents!($product, "Macintosh; Intel Mac OS X 10_15_7"),
            user_agents!($product, "Windows NT 10.0; Win64; x64"),
            user_agents!($product, "X11; Linux x86_64"),
        ]
    };
    ($product:literal, $system:literal) => {
        concat!("Mozilla/5.0 (", $system, ")", $product, " AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36")
    };
}
const CHROMIUM_USER_AGENTS: [&str; 3] = user_agents!("");
const BROWSER_USER_AGENTS: [&str; 3] = user_agents!(" Makepad/Browser");
/// Chrome's own user agent on the system this browser runs on.
pub const CHROMIUM_USER_AGENT: &str = CHROMIUM_USER_AGENTS[ClientPlatform::HOST as usize];
/// The user agent this browser sends by default: its own name, and the Chrome release whose
/// features sites may expect of it.
pub const BROWSER_USER_AGENT: &str = BROWSER_USER_AGENTS[ClientPlatform::HOST as usize];

/// The start of the browser's own product token.
const MAKEPAD_PRODUCT: &str = " Makepad/";
/// The start of the product token that claims compatibility with Chrome.
const CHROME_PRODUCT: &str = " Chrome/";
const MAKEPAD_VERSION: &str = env!("CARGO_PKG_VERSION");
/// What the browser's own name alone says of an ARM Linux; Chrome calls every Linux x86_64.
const LINUX_ARM_TOKEN: &str = "X11; Linux aarch64";

/// The desktop system a client identity names. A user agent's system token, `navigator.platform`
/// and the platform client hints all follow it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClientPlatform { MacOs, Windows, Linux }

impl ClientPlatform {
    /// MakepadOS runs the Linux build, so its programs see the Linux ABI and name that.
    const HOST: Self = if cfg!(target_vendor = "apple") { Self::MacOs } else if cfg!(windows) { Self::Windows } else { Self::Linux };

    fn from_user_agent(user_agent: &str) -> Option<Self> {
        let system = user_agent.split_once('(')?.1.split(')').next()?;
        [("Macintosh", Self::MacOs), ("Windows", Self::Windows), ("Linux", Self::Linux)].into_iter()
            .find_map(|(name, platform)| system.contains(name).then_some(platform))
    }

    /// The system token of a user agent, reduced as Chrome does.
    fn token(self) -> &'static str {
        match self {
            Self::MacOs => "Macintosh; Intel Mac OS X 10_15_7",
            Self::Windows => "Windows NT 10.0; Win64; x64",
            Self::Linux => "X11; Linux x86_64",
        }
    }

    /// Whether the identity's processor is an ARM one: this machine's on its own system. A Mac
    /// named elsewhere has an Apple processor.
    fn is_arm(self) -> bool {
        if self == Self::HOST { cfg!(target_arch = "aarch64") } else { self == Self::MacOs }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WireProfile {
    #[default]
    SafariMacOs,
    /// Chromium's requests and engine features. The user agent names the system and the
    /// product, which need not be macOS or Chrome ([`ClientProfile::for_user_agent`]).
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
    /// The brand of the browser itself, beside its engine's.
    pub ua_brand: &'static str,
    pub ua_full_version: String,
    /// The full version of the Chromium release the browser is compatible with, if it names one.
    pub ua_chromium_version: Option<String>,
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

    fn desktop(platform: ClientPlatform, arm: bool, brand: &'static str, full_version: &str) -> Self {
        // User-Agent Client Hints §3: the platform version is empty on Linux.
        let (ua_platform, ua_platform_version) = match platform {
            ClientPlatform::MacOs => ("macOS", "15.3.0"),
            ClientPlatform::Windows => ("Windows", "10.0.0"),
            ClientPlatform::Linux => ("Linux", ""),
        };
        Self {
            ua_brand: brand, ua_full_version: full_version.into(), ua_chromium_version: None, ua_arch: if arm { "arm" } else { "x86" }, ua_bitness: "64",
            ua_platform, ua_platform_version, ua_model: "", ua_wow64: false, ua_mobile: false, ua_form_factors: &["Desktop"],
        }
    }

    /// Ordered (brand, full version) pairs.
    pub fn ua_full_version_list(&self) -> Vec<(&'static str, &str)> {
        let engine = self.ua_chromium_version.as_deref().map(|version| ("Chromium", version));
        engine.into_iter().chain([("Not.A/Brand", "24.0.0.0"), (self.ua_brand, &self.ua_full_version)]).collect()
    }

    pub fn ua_brands(&self) -> Vec<(&'static str, &str)> {
        self.ua_full_version_list().into_iter().map(|(brand, version)| {
            (brand, version.split_once('.').map_or(version, |(major, _)| major))
        }).collect()
    }

    fn brands_header(brands: Vec<(&str, &str)>) -> String {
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

/// What the request's client shows when the request is sent: the `devicePixelRatio` and
/// `prefers-color-scheme` its document reports, which `DPR`, `Sec-CH-DPR` and
/// `Sec-CH-Prefers-Color-Scheme` repeat (RFC 8942).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClientDisplay {
    /// CSS pixels to device pixels. A ratio that is not finite and positive sends no DPR.
    pub device_pixel_ratio: f32,
    pub prefers_dark: bool,
}

impl Default for ClientDisplay {
    fn default() -> Self {
        Self { device_pixel_ratio: 1., prefers_dark: false }
    }
}

impl ClientDisplay {
    fn dpr(self) -> Option<String> {
        let ratio = self.device_pixel_ratio;
        (ratio.is_finite() && ratio > 0.).then(|| ratio.to_string())
    }
}

/// A client hint: its field, whether only `Accept-CH` enables it, and its value.
type Hint = (&'static str, bool, fn(&UaClientHints, ClientDisplay) -> Option<String>);
/// The hints in the order Chromium lists them on a navigation.
const HINTS: [Hint; 21] = [
    ("device-memory", true, |_, _| Some(UaClientHints::DEVICE_MEMORY.to_string())),
    ("dpr", true, |_, display| display.dpr()),
    ("rtt", true, |_, _| Some(UaClientHints::RTT_MS.to_string())),
    ("downlink", true, |_, _| Some(UaClientHints::DOWNLINK_MBPS.to_string())),
    ("ect", true, |_, _| Some(UaClientHints::EFFECTIVE_TYPE.into())),
    ("sec-ch-device-memory", true, |_, _| Some(UaClientHints::DEVICE_MEMORY.to_string())),
    ("sec-ch-dpr", true, |_, display| display.dpr()),
    ("sec-ch-ua", false, |ua, _| Some(UaClientHints::brands_header(ua.ua_brands()))),
    ("sec-ch-ua-mobile", false, |ua, _| Some(sf_boolean(ua.ua_mobile).into())),
    ("sec-ch-ua-full-version", true, |ua, _| Some(format!("{:?}", ua.ua_full_version))),
    ("sec-ch-ua-arch", true, |ua, _| Some(format!("{:?}", ua.ua_arch))),
    ("sec-ch-ua-platform", false, |ua, _| Some(format!("{:?}", ua.ua_platform))),
    ("sec-ch-ua-platform-version", true, |ua, _| Some(format!("{:?}", ua.ua_platform_version))),
    ("sec-ch-ua-model", true, |ua, _| Some(format!("{:?}", ua.ua_model))),
    ("sec-ch-ua-bitness", true, |ua, _| Some(format!("{:?}", ua.ua_bitness))),
    ("sec-ch-ua-wow64", true, |ua, _| Some(sf_boolean(ua.ua_wow64).into())),
    ("sec-ch-ua-full-version-list", true, |ua, _| Some(UaClientHints::brands_header(ua.ua_full_version_list()))),
    ("sec-ch-ua-form-factors", true, |ua, _| {
        Some(ua.ua_form_factors.iter().map(|s| format!("{s:?}")).collect::<Vec<_>>().join(", "))
    }),
    ("sec-ch-prefers-color-scheme", true, |_, display| Some(if display.prefers_dark { "dark" } else { "light" }.into())),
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
    pub(crate) fn needs_restart(self, profile: &ClientProfile, display: ClientDisplay, sent: &Headers, response: &Headers) -> bool {
        let Some(critical) = Self::parse(response, "critical-ch") else { return false };
        let Some(ua) = profile.ua_client_hints.as_ref() else { return false };
        HINTS.iter().enumerate().any(|(i, (name, _, value))| {
            self.0[i] && critical.0[i] && !has(sent, name) && value(ua, display).is_some()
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
}
impl ClientProfile {
    pub fn safari_macos() -> Self {
        Self {
            wire_profile: WireProfile::SafariMacOs,
            user_agent: SAFARI_USER_AGENT.into(),
            accept_language: SAFARI_ACCEPT_LANGUAGE.into(),
            send_fetch_metadata: true,
            ua_client_hints: None,
        }
    }
    /// Chrome on a Mac with an Apple processor, wherever this runs.
    pub fn chromium_macos(major_version: u32) -> Self {
        Self::chromium(ClientPlatform::MacOs, true, major_version)
    }

    fn chromium(platform: ClientPlatform, arm: bool, major_version: u32) -> Self {
        let reduced = format!("{major_version}.0.0.0");
        let full = if major_version == CHROMIUM_MAJOR_VERSION { CHROMIUM_FULL_VERSION } else { &reduced };
        Self {
            wire_profile: WireProfile::ChromiumMacOs,
            user_agent: format!("Mozilla/5.0 ({}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{reduced} Safari/537.36", platform.token()),
            accept_language: SAFARI_ACCEPT_LANGUAGE.into(),
            send_fetch_metadata: true,
            ua_client_hints: Some(UaClientHints {
                ua_chromium_version: Some(full.into()), ..UaClientHints::desktop(platform, arm, "Google Chrome", full)
            }),
        }
    }

    /// This browser's default identity on the system it runs on: its own name beside the Chrome
    /// release it is compatible with, and never the brand "Google Chrome".
    pub fn browser() -> Self { Self::browser_on(ClientPlatform::HOST) }

    fn browser_on(platform: ClientPlatform) -> Self {
        let arm = platform.is_arm();
        Self {
            user_agent: BROWSER_USER_AGENTS[platform as usize].into(),
            ua_client_hints: Some(UaClientHints {
                ua_chromium_version: Some(CHROMIUM_FULL_VERSION.into()), ..UaClientHints::desktop(platform, arm, "Makepad", MAKEPAD_VERSION)
            }),
            ..Self::chromium(platform, arm, CHROMIUM_MAJOR_VERSION)
        }
    }

    /// The browser under its own name alone, on the system it runs on. Requests keep the Chromium
    /// profile's field order and features, and no field names Chrome or Chromium.
    pub fn makepad() -> Self { Self::makepad_on(ClientPlatform::HOST) }

    fn makepad_on(platform: ClientPlatform) -> Self {
        let system = if platform == ClientPlatform::Linux && platform.is_arm() { LINUX_ARM_TOKEN } else { platform.token() };
        Self {
            user_agent: format!("Mozilla/5.0 ({system}){MAKEPAD_PRODUCT}{MAKEPAD_VERSION}"),
            ua_client_hints: Some(UaClientHints::desktop(platform, platform.is_arm(), "Makepad", MAKEPAD_VERSION)),
            ..Self::chromium(platform, platform.is_arm(), CHROMIUM_MAJOR_VERSION)
        }
    }

    /// The Chromium-family profile `user_agent` names: its system, else this one, and Chrome,
    /// this browser with its Chrome compatibility, or this browser alone.
    pub fn for_user_agent(user_agent: &str) -> Self {
        let platform = ClientPlatform::from_user_agent(user_agent).unwrap_or(ClientPlatform::HOST);
        let profile = match (user_agent.contains(MAKEPAD_PRODUCT), user_agent.contains(CHROME_PRODUCT)) {
            (true, true) => Self::browser_on(platform),
            (true, false) => Self::makepad_on(platform),
            (false, _) => Self::chromium(platform, platform.is_arm(), CHROMIUM_MAJOR_VERSION),
        };
        Self { user_agent: user_agent.into(), ..profile }
    }

    /// Whether `user_agent` is one a Chromium-family profile starts with on any system: Chrome's,
    /// this browser's default or its own name alone.
    pub fn is_stock_chromium(user_agent: &str) -> bool {
        let own_name_on = user_agent.strip_prefix("Mozilla/5.0 (")
            .and_then(|rest| rest.strip_suffix(MAKEPAD_VERSION)?.strip_suffix(MAKEPAD_PRODUCT)?.strip_suffix(')'));
        CHROMIUM_USER_AGENTS.contains(&user_agent) || BROWSER_USER_AGENTS.contains(&user_agent)
            || own_name_on.is_some_and(|system| system == LINUX_ARM_TOKEN
                || [ClientPlatform::MacOs, ClientPlatform::Windows, ClientPlatform::Linux].iter().any(|p| p.token() == system))
    }

    /// Whether this client gives its name as Makepad and claims no compatibility with Chrome.
    pub fn is_only_makepad(&self) -> bool {
        self.user_agent.contains(MAKEPAD_PRODUCT) && !self.user_agent.contains(CHROME_PRODUCT)
    }

    /// `navigator.platform`.
    pub fn navigator_platform(&self) -> &'static str {
        match ClientPlatform::from_user_agent(&self.user_agent).unwrap_or(ClientPlatform::HOST) {
            ClientPlatform::MacOs => "MacIntel",
            ClientPlatform::Windows => "Win32",
            ClientPlatform::Linux if ClientPlatform::Linux.is_arm() => "Linux aarch64",
            ClientPlatform::Linux => "Linux x86_64",
        }
    }

    /// `navigator.vendor`.
    pub fn navigator_vendor(&self) -> &'static str {
        match self.wire_profile {
            WireProfile::SafariMacOs => "Apple Computer, Inc.",
            WireProfile::ChromiumMacOs if self.is_only_makepad() => "",
            WireProfile::ChromiumMacOs => "Google Inc.",
        }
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
    pub display: ClientDisplay,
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
        let mut accept: Option<CompactStr> = None;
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
        let field = |name: &str, value: &str| -> (CompactStr, CompactStr) { (name.into(), value.into()) };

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
                .filter_map(|((name, _, value), _)| value(ua, h.display).map(|value| (CompactStr::from_static(name), value.into())))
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
            author.sort_by_cached_key(|(name, _)| crate::http::lowercase(name));
            map.append(&mut author);
            hints.sort_by_key(|(name, _)| HINT_INSERTION.iter().position(|key| name == key));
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
                [(name.into(), "first".into()), (crate::http::lowercase(name), "second".into())]
            }).collect();
            let mut wire = RawHttpRequest {
                method: "GET".into(), url: Url::parse("https://example.test/").unwrap(), headers, body: Vec::new(),
            };
            profile.assemble_headers(&mut wire, super::BrowserHeaders {
                accepted_hints: Default::default(), display: Default::default(), destination: RequestDestination::Document, mode: RequestMode::Navigate,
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
    fn a_chromium_identity_names_one_system_throughout() {
        let host = if cfg!(target_vendor = "apple") { "macOS" } else if cfg!(windows) { "Windows" } else { "Linux" };
        for (system, platform, navigator) in [
            ("Macintosh; Intel Mac OS X 10_15_7", "macOS", "MacIntel"), ("Windows NT 10.0; Win64; x64", "Windows", "Win32"),
            ("X11; Linux x86_64", "Linux", if cfg!(all(target_arch = "aarch64", target_os = "linux")) { "Linux aarch64" } else { "Linux x86_64" }),
        ] {
            let agent = format!("Mozilla/5.0 ({system}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36");
            let profile = ClientProfile::for_user_agent(&agent);
            assert_eq!((profile.user_agent.as_str(), profile.navigator_platform()), (agent.as_str(), navigator));
            assert_eq!(profile.ua_client_hints.unwrap().ua_platform, platform);
            assert!(ClientProfile::is_stock_chromium(&agent));
            assert_eq!(CHROMIUM_USER_AGENT == agent, platform == host, "the stock agent is this system's");

            let agent = format!("Mozilla/5.0 ({system}) Makepad/Browser AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36");
            let profile = ClientProfile::for_user_agent(&agent);
            assert_eq!((profile.user_agent.as_str(), profile.navigator_platform()), (agent.as_str(), navigator));
            let ua = profile.ua_client_hints.as_ref().unwrap();
            assert_eq!(ua.ua_platform, platform);
            let version = env!("CARGO_PKG_VERSION");
            assert_eq!(ua.ua_brands(), [("Chromium", "158"), ("Not.A/Brand", "24"), ("Makepad", version.split('.').next().unwrap())]);
            assert_eq!(ua.ua_full_version_list(), [("Chromium", "158.0.8127.108"), ("Not.A/Brand", "24.0.0.0"), ("Makepad", version)]);
            assert!(ClientProfile::is_stock_chromium(&agent) && !profile.is_only_makepad());
            assert_eq!(BROWSER_USER_AGENT == agent, platform == host, "the default agent is this system's");
            assert_eq!(ClientProfile::browser() == profile, platform == host, "the user agent alone carries the identity");

            let agent = format!("Mozilla/5.0 ({system}) Makepad/{version}");
            let profile = ClientProfile::for_user_agent(&agent);
            assert_eq!((profile.user_agent.as_str(), profile.navigator_platform()), (agent.as_str(), navigator));
            assert_eq!(profile.ua_client_hints.as_ref().unwrap().ua_platform, platform);
            assert!(profile.is_only_makepad() && profile.wire_profile == WireProfile::ChromiumMacOs);
            assert!(ClientProfile::is_stock_chromium(&agent) && !ClientProfile::is_stock_chromium(&format!("{agent} Extra/1")));
        }
        assert!(ClientProfile::is_stock_chromium(&ClientProfile::chromium_macos(CHROMIUM_MAJOR_VERSION).user_agent));
        let unknown = ClientProfile::for_user_agent("Robot/1");
        assert_eq!(unknown.ua_client_hints.unwrap().ua_platform, host);
        assert_eq!(ClientProfile::safari_macos().navigator_platform(), "MacIntel");
    }

    #[test]
    fn the_makepad_identity_never_names_another_browser() {
        let profile = ClientProfile::makepad();
        assert!(profile.is_only_makepad() && profile.navigator_vendor().is_empty());
        assert!(ClientProfile::is_stock_chromium(&profile.user_agent));
        assert_eq!(ClientProfile::for_user_agent(&profile.user_agent), profile, "the user agent alone carries the identity");
        let mut wire = RawHttpRequest {
            method: "GET".into(), url: Url::parse("https://example.test/").unwrap(), headers: vec![], body: vec![],
        };
        profile.assemble_headers(&mut wire, super::BrowserHeaders {
            accepted_hints: super::AcceptedHints([true; super::HINTS.len()]), display: Default::default(),
            destination: RequestDestination::Document, mode: RequestMode::Navigate, sec_fetch_site: "none", user_activated: true,
            referer: None, origin: None, jar_cookie: None, redirected: false, storage_access: false,
        });
        let version = env!("CARGO_PKG_VERSION");
        let major = version.split('.').next().unwrap();
        let sent = |name| values(&wire.headers, name).next().unwrap();
        assert!(sent("user-agent").ends_with(&format!(" Makepad/{version}")));
        assert_eq!(sent("sec-ch-ua"), format!(r#""Not.A/Brand";v="24", "Makepad";v="{major}""#));
        assert_eq!(sent("sec-ch-ua-full-version"), format!("{version:?}"));
        for (name, value) in &wire.headers {
            assert!(!["Chrom", "Safari", "AppleWebKit", "Google"].iter().any(|other| value.contains(other)), "{name}: {value}");
        }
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
    fn display_hints_follow_each_request_on_secure_chromium_requests() {
        let secure = Url::parse("https://hints.test/").unwrap();
        let plain = Url::parse("http://hints.test/").unwrap();
        let mut mock = MockTransport::default();
        for url in [&secure, &plain] {
            let mut response = RawHttpResponse::new(200, []);
            response.headers = vec![
                ("Accept-CH".into(), "Sec-CH-Prefers-Color-Scheme, DPR, Sec-CH-DPR".into()), ("Cache-Control".into(), "no-store".into()),
            ];
            mock.insert("GET", url, response);
        }
        let mut client = FetchClient::new(mock);
        client.profile = ClientProfile::chromium_macos(158);
        let mut send = |url: &Url, destination, device_pixel_ratio, prefers_dark| {
            let request = match destination {
                RequestDestination::Document => FetchRequest::get(url.clone()),
                _ => FetchRequest::no_cors(url.clone(), url.origin()),
            };
            let display = ClientDisplay { device_pixel_ratio, prefers_dark };
            client.fetch_with_meta(request, FetchMetadata { destination, display, ..Default::default() }).unwrap();
            let last = client.transport.requests().pop().unwrap();
            ["sec-ch-prefers-color-scheme", "dpr", "sec-ch-dpr"].map(|name| values(&last.headers, name).next().unwrap_or("-")).join(" ")
        };
        let document = RequestDestination::Document;
        assert_eq!(send(&secure, document, 2., true), "- - -", "the origin has not asked yet");
        assert_eq!(send(&secure, document, 2., true), "dark 2 2", "secure chromium navigation");
        assert_eq!(send(&secure, RequestDestination::Image, 1., false), "light 1 1", "each subresource reads its own");
        assert_eq!(send(&secure, RequestDestination::Image, f32::NAN, true), "dark - -", "no ratio, no DPR");
        assert_eq!(send(&plain, document, 2., true), "- - -", "insecure request");
        let names: Vec<_> = {
            send(&secure, document, 2., true);
            client.transport.requests().pop().unwrap().headers.into_iter().map(|(k, _)| k).collect()
        };
        let at = |n: &str| names.iter().position(|k| k == n).unwrap();
        assert_eq!(at("sec-ch-prefers-color-scheme"), at("sec-ch-ua-platform") + 1, "hint joins the client hints");
        client.profile = ClientProfile::safari_macos();
        let display = ClientDisplay { device_pixel_ratio: 2., prefers_dark: true };
        client.fetch_with_meta(FetchRequest::get(secure), FetchMetadata { destination: document, display, ..Default::default() }).unwrap();
        let last = client.transport.requests().pop().unwrap();
        let hinted = |name: &str| name.to_ascii_lowercase().starts_with("sec-ch-") || name.eq_ignore_ascii_case("dpr");
        assert!(!last.headers.iter().any(|(k, _)| hinted(k)), "safari sends no client hints");
    }
}
