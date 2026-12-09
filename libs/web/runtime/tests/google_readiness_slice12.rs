//! Google Search readiness, slices 1 and 2: the Trusted Types sinks `Range.createContextualFragment`,
//! `<iframe srcdoc>` and event handler attributes, and the per-turn budget of passive resource loads.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::{Duration, Instant};

/// A page at `url` fetched through a mock transport, answered with `headers` and `html`.
fn navigate(config: RuntimeConfig, url: &str, headers: &[(&str, &str)], html: &str) -> PageSession {
    let mut mock = MockTransport::default();
    let mut response = RawHttpResponse::new(200, html.as_bytes().to_vec());
    response.headers = [("content-type", "text/html")].iter().chain(headers).map(|(k, v)| (k.to_string(), v.to_string())).collect();
    mock.insert("GET", &Url::parse(url).unwrap(), response);
    let mut page = PageSession::with_transport(Size::new(800., 600.), config, mock);
    page.handle_command(PageCommand::Navigate { url: url.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
        RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("JS threw {value}\nsource:\n{source}"),
        _ => None,
    }).expect("EvalResult")
}

fn wait_for(page: &mut PageSession, expr: &str, want: &str) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while eval(page, expr) != want {
        assert!(Instant::now() < deadline, "timed out waiting for {expr} == {want} (got {})", eval(page, expr));
        page.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
        std::thread::sleep(Duration::from_millis(2));
    }
}

const SINKS: &str = r#"
    window.err = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
    window.r = document.createRange();
    r.selectNodeContents(d);
    window.html = node => { const div = document.createElement('div'); div.appendChild(node); return div.innerHTML; };
"#;

#[test]
fn range_contextual_fragment_and_iframe_srcdoc_enforce_trusted_html() {
    let body = "<!doctype html><body><div id=d></div><iframe id=f></iframe></body>";
    // Without the CSP directive every sink takes a string, and a trusted value by its string.
    let mut free = navigate(RuntimeConfig::chromium_macos(), "https://www.google.com/", &[], body);
    eval(&mut free, SINKS);
    let unenforced = eval(&mut free, r#"
        const p = trustedTypes.createPolicy('goog#html', { createHTML: s => s });
        f.setAttribute('srcdoc', '<p>raw</p>');
        d.setAttribute('onclick', 'window.clicked = 1');
        d.click();
        [html(r.createContextualFragment('<b>raw</b>')), html(r.createContextualFragment(p.createHTML('<b>t</b>'))),
         f.getAttribute('srcdoc'), window.clicked].join('|')
    "#);
    assert_eq!(unenforced, "<b>raw</b>|<b>t</b>|<p>raw</p>|1", "no enforcement: strings and trusted values pass");

    let csp = "require-trusted-types-for 'script'; trusted-types goog#html default";
    let mut page = navigate(RuntimeConfig::chromium_macos(), "https://www.google.com/", &[("content-security-policy", csp)], body);
    eval(&mut page, SINKS);
    let refused = eval(&mut page, r#"
        [err(() => r.createContextualFragment('<b>x</b>')), err(() => f.setAttribute('srcdoc', '<p>x</p>')),
         err(() => d.setAttribute('onclick', 'window.clicked = 1')), err(() => d.setAttribute('ONCLICK', 'window.clicked = 1')),
         err(() => d.setAttribute('title', 'plain')), err(() => d.setAttribute('srcdoc', 'not an iframe')),
         d.hasAttribute('onclick'), f.hasAttribute('srcdoc')].join()
    "#);
    assert_eq!(refused, "TypeError,TypeError,TypeError,TypeError,ok,ok,false,false", "strings are refused at the three sinks only");
    let trusted = eval(&mut page, r#"
        window.p = trustedTypes.createPolicy('goog#html', { createHTML: s => s, createScript: s => s });
        f.setAttribute('srcdoc', p.createHTML('<p>doc</p>'));
        d.setAttribute('onclick', p.createScript('window.clicked = 1'));
        d.click();
        [html(r.createContextualFragment(p.createHTML('<i>ok</i>'))), f.getAttribute('srcdoc'), window.clicked,
         err(() => r.createContextualFragment(p.createScript('<b>x</b>'))), err(() => d.setAttribute('onclick', p.createHTML('x')))].join('|')
    "#);
    assert_eq!(trusted, "<i>ok</i>|<p>doc</p>|1|TypeError|TypeError", "a trusted value of the sink's own type passes, another type does not");
    let routed = eval(&mut page, r#"
        trustedTypes.createPolicy('default', {
            createHTML: (s, type, sink) => s === 'drop' ? null : s + '<!--' + type + '|' + sink + '-->',
            createScript: (s, type, sink) => s + ' // ' + type + '|' + sink,
        });
        f.setAttribute('srcdoc', '<p>s</p>');
        d.setAttribute('onclick', 'window.clicked = 2');
        d.click();
        [html(r.createContextualFragment('<u>d</u>')), f.getAttribute('srcdoc'), d.getAttribute('onclick'), window.clicked,
         err(() => r.createContextualFragment('drop'))].join('|')
    "#);
    assert_eq!(routed, "<u>d</u><!--TrustedHTML|Range createContextualFragment-->|<p>s</p><!--TrustedHTML|HTMLIFrameElement srcdoc-->|\
        window.clicked = 2 // TrustedScript|Element onclick|2|TypeError", "the default policy sees each sink by name and may refuse");
}

#[test]
fn serp_with_200_data_uri_images_does_not_hit_action_limit() {
    let mut page = navigate(RuntimeConfig::default(), "https://www.google.com/search?q=makepad", &[], "<!doctype html><body><div id=results></div></body>");
    // One turn of a results page: 200 distinct inline thumbnails and one script fetch.
    eval(&mut page, r#"
        window.answered = 0;
        window.got = 'pending';
        for (let i = 0; i < 200; i++) {
            const img = new Image();
            img.onload = img.onerror = () => window.answered++;
            img.src = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='" + (i + 1) + "' height='1'/%3E";
            results.appendChild(img);
        }
        fetch('data:text/plain,fetched').then(r => r.text()).then(t => window.got = t, e => window.got = String(e));
        0
    "#);
    wait_for(&mut page, "window.got", "fetched");
    wait_for(&mut page, "String(window.answered)", "200");
    assert_eq!(page.stats().js_errors, 0, "passive image loads do not use up the script action budget");
}
