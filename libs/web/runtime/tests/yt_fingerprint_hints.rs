#![forbid(unsafe_code)]
//! Client hints on the request that commits the document and its script-facing values.

use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::time::{Duration, Instant};

struct Server;

impl NetTransport for Server {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let fields = ["sec-ch-ua-platform", "sec-ch-ua-arch", "sec-ch-ua-bitness", "sec-ch-ua-model",
            "sec-ch-ua-platform-version", "sec-ch-ua-wow64", "sec-ch-ua-mobile", "device-memory", "sec-ch-device-memory",
            "dpr", "sec-ch-dpr", "rtt", "downlink", "ect", "sec-ch-prefers-color-scheme"];
        let header = |name: &str| req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map_or("", |(_, v)| v.as_str());
        let values = fields.map(header);
        if req.url.path() == "/echo" {
            return Ok(RawHttpResponse::new(200, [values[9], values[10], values[14]].join("|").into_bytes()));
        }
        let language = header("accept-language");
        let frame = if req.url.path() == "/frame" { "<iframe src=/policy></iframe>" } else { "" };
        let html = format!("<!doctype html><script>window.sent = {values:?}; window.acceptLanguage = {language:?}</script>{frame}");
        let mut response = RawHttpResponse::new(200, html.into_bytes());
        response.headers.push(("Content-Type".into(), "text/html".into()));
        match req.url.path() {
            "/policy" => response.headers.push(("Permissions-Policy".into(), "battery=(), ch-ua-high-entropy-values=()".into())),
            "/challenge" => {
                response.headers.push(("Accept-CH".into(), fields.join(", ").into()));
                response.headers.push(("Critical-CH".into(), "Sec-CH-UA-Arch".into()));
            }
            _ => {}
        }
        Ok(response)
    }
}

fn load(url: &str) -> PageSession {
    load_with(RuntimeConfig::default(), url)
}

fn load_with(config: RuntimeConfig, url: &str) -> PageSession {
    load_on(config, url, 1., false)
}

/// Loads `url` in a tab on a display of `dpi` device pixels per CSS pixel, whose user prefers `dark`.
fn load_on(config: RuntimeConfig, url: &str, dpi: f32, dark: bool) -> PageSession {
    let mut tab = PageSession::with_transport(Size::new(480., 320.), config, Server);
    show(&mut tab, dpi, dark);
    tab.handle_command(PageCommand::Navigate { url: url.into() }, &mut FixedTextMeasurer);
    tab.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    tab
}

fn show(tab: &mut PageSession, dpi: f32, dark: bool) {
    tab.handle_command(PageCommand::Input(WebInputEvent::Resize { width: 480., height: 320., dpi }), &mut FixedTextMeasurer);
    tab.handle_command(PageCommand::SetDarkMode(dark), &mut FixedTextMeasurer);
}

/// Polls until `source` is true: a load after the page's own ends while nothing waits on it.
fn wait_for(tab: &mut PageSession, source: &str) {
    let until = Instant::now() + Duration::from_secs(5);
    while eval(tab, source) != "true" {
        assert!(Instant::now() < until, "timed out waiting for {source}");
        tab.poll(&mut FixedTextMeasurer);
        std::thread::yield_now();
    }
}

/// What the page reports for the display hints: `devicePixelRatio`, twice, and its colour scheme.
const DISPLAY: &str = "[devicePixelRatio, devicePixelRatio, matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light']";

fn eval(tab: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    tab.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| {
        let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = e else { return None };
        assert!(ok, "{value} for {source}");
        Some(value)
    }).unwrap()
}

/// The hints the replayed navigation sent, as its document's script reads the same values.
fn assert_replay_matches_script(tab: &mut PageSession, display: &str) {
    eval(tab, &format!(r#"navigator.userAgentData.getHighEntropyValues(
        ["architecture", "bitness", "model", "platformVersion", "wow64"]).then(h => {{
            const n = navigator, c = n.connection, [dpr, , scheme] = {DISPLAY};
            window.expected = [h.platform, h.architecture, h.bitness, h.model, h.platformVersion].map(v => JSON.stringify(v))
                .concat(h.wow64 ? "?1" : "?0", h.mobile ? "?1" : "?0", n.deviceMemory, n.deviceMemory,
                    dpr, dpr, c.rtt, c.downlink, c.effectiveType, scheme);
        }})"#));
    assert_eq!(eval(tab, "sent.join('|')"), eval(tab, "expected.join('|')"));
    assert_eq!(eval(tab, "[sent[9], sent[10], sent[14]].join('|')"), display);
}

#[test]
fn navigation_replay_and_script_share_the_profile() {
    let mut tab = load("https://page.test/challenge");
    assert_replay_matches_script(&mut tab, "1|1|light");
}

#[test]
fn retina_dark_hints_follow_the_page_on_every_request() {
    let mut tab = load_on(RuntimeConfig::default(), "https://page.test/challenge", 2., true);
    assert_replay_matches_script(&mut tab, "2|2|dark");
    for (dpi, dark, hints) in [(2., true, "2|2|dark"), (1., false, "1|1|light"), (1.5, true, "1.5|1.5|dark")] {
        show(&mut tab, dpi, dark);
        eval(&mut tab, "window.echo = null; fetch('/echo').then(r => r.text()).then(t => window.echo = t)");
        wait_for(&mut tab, "echo !== null");
        assert_eq!(eval(&mut tab, "echo"), hints, "a subresource sends what the page shows now");
        assert_eq!(eval(&mut tab, &format!("{DISPLAY}.join('|')")), hints, "the page reports what its requests send");
    }
}

#[test]
fn secure_navigator_values_have_their_own_window_and_policy() {
    let mut tab = load("https://page.test/frame");
    eval(&mut tab, r#"let child = frames[0].navigator;
        const battery = navigator.getBattery();
        battery.then(m => window.b = [m instanceof BatteryManager, m instanceof EventTarget, m.charging,
            m.chargingTime, m.dischargingTime, m.level, m.onlevelchange === null].join());
        child.getBattery().catch(e => window.denied = e.name);
        child.userAgentData.getHighEntropyValues(["bitness"]).then(v => window.keys = Object.keys(v).join())"#);
    assert_eq!(eval(&mut tab, "battery === navigator.getBattery()"), "true");
    assert_eq!(eval(&mut tab, "b"), "true,true,true,0,Infinity,1,true");
    assert_eq!(eval(&mut tab, "denied"), "NotAllowedError");
    assert_eq!(eval(&mut tab, "keys"), "brands,mobile,platform");
    assert_eq!(eval(&mut tab, "navigator.userAgentData !== child.userAgentData"), "true");
    eval(&mut tab, r#"const high = NavigatorUAData.prototype.getHighEntropyValues;
        high.call(child.userAgentData, ["bitness"]).then(v => window.borrowed = Object.keys(v).join());
        high.call(Object.create(NavigatorUAData.prototype), []).catch(e => window.forged = e.name);
        Navigator.prototype.getBattery.call(Object.create(navigator)).catch(e => window.invalid = e.name)"#);
    assert_eq!(eval(&mut tab, "borrowed"), "brands,mobile,platform");
    assert_eq!(eval(&mut tab, "[forged,invalid].join()"), "TypeError,TypeError");
    let mut insecure = load("http://page.test/");
    assert_eq!(eval(&mut insecure, "['deviceMemory','userAgentData','getBattery'].some(k => k in navigator)"), "false");
}

#[test]
fn intl_speaks_the_language_the_profile_sends() {
    let locales = "[acceptLanguage, navigator.language, navigator.languages.join(), Intl.DateTimeFormat().resolvedOptions().locale,
        new Intl.NumberFormat().resolvedOptions().locale].join('|')";
    for (accept_language, expected) in [
        ("nl-NL,nl;q=0.9", "nl-NL,nl;q=0.9|nl-NL|nl-NL,nl|nl-NL|nl-NL"),
        // Without data for the first language, the first the engine has.
        ("qaa-ZZ,fr-CA;q=0.8", "qaa-ZZ,fr-CA;q=0.8|qaa-ZZ|qaa-ZZ,fr-CA|fr-CA|fr-CA"),
    ] {
        let config = RuntimeConfig { accept_language: accept_language.into(), ..RuntimeConfig::default() };
        let mut tab = load_with(config, "https://page.test/");
        assert_eq!(eval(&mut tab, locales), expected, "Accept-Language, navigator and Intl agree on {accept_language}");
    }
}
