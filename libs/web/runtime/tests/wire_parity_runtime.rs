//! Document navigation through the input, fetch-worker and JavaScript entry points.
#![forbid(unsafe_code)]
use makepad_web_net::{
    MockTransport, NetError, NetLimits, NetTiming, NetTransport, RawHttpRequest, RawHttpResponse,
    Url, CHROMIUM_USER_AGENT, SAFARI_USER_AGENT,
};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent, WireProfile};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::sync::Arc;
use std::time::Duration;

const HOME: &str = "https://wire.test/";

struct TimedMock(Arc<MockTransport>);

impl NetTransport for TimedMock {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.round_trip(req, limits)
    }

    fn round_trip_timed(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<(RawHttpResponse, NetTiming), NetError> {
        let response = self.round_trip(req, limits)?;
        Ok((response, NetTiming {
            dns_us: 12_000, tcp_us: 18_000, tls_us: 25_000, ttfb_us: 40_000,
            download_us: 15_000, total_us: 110_000, conn_id: 1, tls_version: 0x0304, tls_cipher: 0x1301, ..NetTiming::default()
        }))
    }
}

fn tab(config: RuntimeConfig, mock: MockTransport) -> (PageSession, Arc<MockTransport>) {
    let mock = Arc::new(mock);
    let page = PageSession::with_transport(Size::new(480., 320.), config, TimedMock(mock.clone()));
    (page, mock)
}

fn eval(tab: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    tab.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| {
        if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = e {
            assert!(ok, "eval failed: {value}");
            Some(value)
        } else { None }
    }).unwrap()
}

fn idle(tab: &mut PageSession) {
    tab.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    assert!(!tab.is_loading());
}

fn enter(tab: &mut PageSession) {
    tab.handle_command(PageCommand::Input(WebInputEvent::KeyDown {
        key: "Enter".into(), code: "Enter".into(), shift: false, ctrl: false, alt: false, meta: false,
    }), &mut FixedTextMeasurer);
}

fn header<'a>(req: &'a RawHttpRequest, name: &str) -> Option<&'a str> {
    req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

#[test]
fn async_form_submit_after_keydown_preserves_sec_fetch_user() {
    let mut mock = MockTransport::default();
    let mut download = RawHttpResponse::new(200, vec![1]);
    // Keep the initiating document installed to distinguish consumption from a document reset.
    download.headers.push(("Content-Disposition".into(), "attachment".into()));
    mock.insert("POST", &Url::parse("https://wire.test/search").unwrap(), download);
    let (mut tab, mock) = tab(RuntimeConfig::default(), mock);
    tab.handle_command(PageCommand::LoadHtml {
        base_url: HOME.into(),
        html: "<form method=post action=/search id=f><input id=q name=q></form>".into(),
    }, &mut FixedTextMeasurer);
    eval(&mut tab, "var form=document.getElementById('f'), input=document.getElementById('q'); input.focus();
        var mode='async', submits=0;
        input.addEventListener('keydown', e => {
            if (mode !== 'default') e.preventDefault();
            if (mode === 'async') setTimeout(() => form.submit(), 0);
        });
        form.addEventListener('submit', e => {
            ++submits; e.preventDefault(); setTimeout(() => form.submit(), 0);
        })");
    let check = |count, expected| {
        let requests = mock.requests();
        assert_eq!(requests.len(), count, "one request per navigation");
        let req = requests.last().unwrap();
        assert_eq!(req.url.path(), "/search");
        assert_eq!(header(req, "sec-fetch-user"), expected);
    };
    enter(&mut tab);
    tab.advance_time(Duration::from_millis(1), false, &mut FixedTextMeasurer);
    idle(&mut tab);
    check(1, Some("?1"));
    eval(&mut tab, "form.submit()");
    idle(&mut tab);
    check(2, None);

    eval(&mut tab, "mode='expire'");
    enter(&mut tab);
    tab.advance_time(Duration::from_secs(6), false, &mut FixedTextMeasurer);
    eval(&mut tab, "form.submit()");
    idle(&mut tab);
    check(3, None);

    eval(&mut tab, "mode='default'");
    enter(&mut tab);
    tab.advance_time(Duration::from_millis(1), false, &mut FixedTextMeasurer);
    idle(&mut tab);
    assert_eq!(eval(&mut tab, "submits"), "1", "the native submit event ran and was canceled");
    check(4, Some("?1"));
}

#[test]
fn safari_profile_navigator_hides_chromium_only_apis() {
    for config in [RuntimeConfig::default(),
        RuntimeConfig { wire_profile: WireProfile::ChromiumMacOs, ..Default::default() },
        RuntimeConfig::chromium_macos()] {
        let chromium = config.wire_profile == WireProfile::ChromiumMacOs;
        let mut mock = MockTransport::default();
        let html = b"<script>var duringParse = performance.timing.domInteractive;
            var duringDcl, duringLoad;
            document.addEventListener('DOMContentLoaded', () => { duringDcl = performance.timing.domContentLoadedEventEnd });
            addEventListener('load', () => { duringLoad = performance.timing.loadEventEnd });</script>";
        let mut response = RawHttpResponse::new(200, html.as_slice());
        response.headers.push(("Content-Type".into(), "text/html".into()));
        mock.insert("GET", &Url::parse(HOME).unwrap(), response);
        let (mut tab, mock) = tab(config, mock);
        tab.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
        idle(&mut tab);
        let expected = if chromium { CHROMIUM_USER_AGENT } else { SAFARI_USER_AGENT };
        assert_eq!(header(&mock.requests()[0], "user-agent"), Some(expected));
        assert_eq!(eval(&mut tab, "navigator.userAgent"), expected);
        let identity = if chromium {
            "navigator.deviceMemory === 8 && navigator.connection.effectiveType === '4g' && navigator.vendor === 'Google Inc.'"
        } else {
            "navigator.deviceMemory === undefined && navigator.connection === undefined && navigator.vendor === 'Apple Computer, Inc.'"
        };
        assert_eq!(eval(&mut tab, identity), "true");
        assert_eq!(eval(&mut tab, "var t=performance.timing; [t.domainLookupEnd-t.domainLookupStart,
            t.connectEnd-t.connectStart, t.secureConnectionStart-t.connectStart, t.responseStart-t.requestStart,
            t.responseEnd-t.responseStart, t.domLoading-t.navigationStart, t.redirectStart, t.redirectEnd].join()"),
            "12,43,18,40,15,110,0,0");
        assert_eq!(eval(&mut tab, "[duringParse,duringDcl,duringLoad].join()"), "0,0,0");
        assert_eq!(eval(&mut tab, "t.navigationStart > 0 && t.navigationStart <= t.domLoading &&
            t.domLoading <= t.domInteractive && t.domInteractive <= t.domContentLoadedEventStart &&
            t.domContentLoadedEventStart <= t.domContentLoadedEventEnd && t.domContentLoadedEventEnd <= t.domComplete &&
            t.domComplete <= t.loadEventStart && t.loadEventStart <= t.loadEventEnd"), "true");
    }
}
