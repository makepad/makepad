#![forbid(unsafe_code)]
//! Client hints on the request that commits the document and its script-facing values.

use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

struct Server;

impl NetTransport for Server {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let fields = ["sec-ch-ua-platform", "sec-ch-ua-arch", "sec-ch-ua-bitness", "sec-ch-ua-model",
            "sec-ch-ua-platform-version", "sec-ch-ua-wow64", "sec-ch-ua-mobile", "device-memory", "sec-ch-device-memory",
            "dpr", "sec-ch-dpr", "rtt", "downlink", "ect"];
        let values = fields.map(|name| req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map_or("", |(_, v)| v));
        let frame = if req.url.path() == "/frame" { "<iframe src=/policy></iframe>" } else { "" };
        let html = format!("<!doctype html><script>window.sent = {values:?}</script>{frame}");
        let mut response = RawHttpResponse::new(200, html.into_bytes());
        response.headers.push(("Content-Type".into(), "text/html".into()));
        match req.url.path() {
            "/policy" => response.headers.push(("Permissions-Policy".into(), "battery=(), ch-ua-high-entropy-values=()".into())),
            "/challenge" => {
                response.headers.push(("Accept-CH".into(), fields.join(", ")));
                response.headers.push(("Critical-CH".into(), "Sec-CH-UA-Arch".into()));
            }
            _ => {}
        }
        Ok(response)
    }
}

fn load(url: &str) -> PageSession {
    let mut tab = PageSession::with_transport(Size::new(480., 320.), RuntimeConfig::default(), Server);
    tab.handle_command(PageCommand::Navigate { url: url.into() }, &mut FixedTextMeasurer);
    tab.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    tab
}

fn eval(tab: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    tab.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| {
        let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = e else { return None };
        assert!(ok, "{value} for {source}");
        Some(value)
    }).unwrap()
}

#[test]
fn navigation_replay_and_script_share_the_profile() {
    let mut tab = load("https://page.test/challenge");
    eval(&mut tab, r#"navigator.userAgentData.getHighEntropyValues(
        ["architecture", "bitness", "model", "platformVersion", "wow64"]).then(h => {
            const n = navigator, c = n.connection;
            window.expected = [h.platform, h.architecture, h.bitness, h.model, h.platformVersion].map(v => JSON.stringify(v))
                .concat(h.wow64 ? "?1" : "?0", h.mobile ? "?1" : "?0", n.deviceMemory, n.deviceMemory,
                    devicePixelRatio, devicePixelRatio, c.rtt, c.downlink, c.effectiveType);
        })"#);
    assert_eq!(eval(&mut tab, "sent.join('|')"), eval(&mut tab, "expected.join('|')"));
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
