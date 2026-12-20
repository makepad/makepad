#![forbid(unsafe_code)]
//! Atomic moves, node realms across adoption, and per-window registries.

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);
const HOME: &str = "https://home.test/";

fn page_with(body: &str, routes: &[(&str, &str)]) -> PageSession {
    let mut mock = MockTransport::default();
    for (address, body) in [(HOME, body)].iter().chain(routes) {
        let mut res = RawHttpResponse::new(200, body.as_bytes());
        res.headers.push(("Content-Type".into(), "text/html".into()));
        mock.insert("GET", &Url::parse(address).unwrap(), res);
    }
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), mock);
    page.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    let value = page.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "{value} while evaluating {source}");
            Some(value)
        }
        _ => None,
    });
    value.expect("eval result")
}

fn wait_for(page: &mut PageSession, source: &str, expected: &str) {
    let until = Instant::now() + WAIT;
    loop {
        let value = eval(page, source);
        if value == expected { return; }
        assert!(Instant::now() < until, "{source} is {value}, not {expected}");
        page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_millis(20));
    }
}

#[test]
fn an_adopted_node_keeps_the_realm_it_was_made_in() {
    let mut page = page_with("<iframe></iframe>", &[]);
    let source = "const w = document.querySelector('iframe').contentWindow, box = w.document.createElement('div');
        box.innerHTML = '<p>t</p>';
        if (box.ownerDocument !== w.document) throw 'owner';
        if (!(box instanceof w.HTMLDivElement)) throw 'box realm';
        document.body.appendChild(box);
        if (!(box instanceof w.HTMLDivElement)) throw 'box after';
        const p = box.firstChild;
        [p instanceof w.HTMLParagraphElement, p.firstChild instanceof w.Text, p.ownerDocument === document].join()";
    assert_eq!(eval(&mut page, source), "true,true,true");
}

#[test]
fn each_window_has_its_own_custom_element_definitions() {
    let mut page = page_with("<iframe></iframe>", &[]);
    let source = "const w = document.querySelector('iframe').contentWindow;
        w.eval(\"customElements.define('x-a', class extends HTMLElement {})\");
        customElements.define('x-a', class extends HTMLElement { adoptedCallback() { this.adopted = true; } });
        const inner = w.document.createElement('x-a'), outer = document.createElement('x-a');
        [inner instanceof w.customElements.get('x-a'), inner.ownerDocument === w.document,
         outer instanceof customElements.get('x-a'), w.customElements.get('x-a') !== customElements.get('x-a')].join()";
    assert_eq!(eval(&mut page, source), "true,true,true,true");
}

#[test]
fn move_before_keeps_each_child_window_in_its_place() {
    let mut page = page_with("<iframe name=a></iframe><iframe name=b></iframe>", &[]);
    let source = "const [a, b] = document.querySelectorAll('iframe');
        document.body.moveBefore(b, a);
        [frames[0].name, frames[1].name, document.querySelector('iframe').name].join()";
    assert_eq!(eval(&mut page, source), "a,b,b");
}

#[test]
fn a_form_names_its_controls_over_its_own_members() {
    let mut page = page_with("<form><input name=method><input type=radio name=c value=a><input type=radio name=c value=b checked></form>", &[]);
    let source = "const f = document.querySelector('form'), m = f.method;
        f.method = 'post';
        const out = [m === f[0], f.method === m, f.c.value, f.c.length, f[1].value, 'method' in f, Object.keys(f).join('+')];
        m.remove();
        out.push(f.method, f.length);
        out.join()";
    assert_eq!(eval(&mut page, source), "true,true,b,2,a,true,0+1+2,post,2");
}

#[test]
fn a_clicked_link_replaces_the_form_submission_planned_before_it() {
    let mut page = page_with(
        "<script>var heard = []</script><iframe name=t></iframe><form target=t action='/form'></form>\
         <a target=t href='/link' onclick='document.forms[0].submit()'>go</a><script>document.links[0].click()</script>",
        &[("https://home.test/form", "<script>parent.heard.push('form')</script>"),
          ("https://home.test/link", "<script>parent.heard.push('link')</script>")],
    );
    wait_for(&mut page, "heard.join()", "link");
}

#[test]
fn navigating_the_top_takes_an_activation_or_a_sandbox_grant() {
    let child = "<script>try { top.location.href = 'https://third.test/next'; parent.postMessage('allowed', '*') } \
        catch (e) { parent.postMessage(e.name, '*') }</script>";
    let listen = "<script>var heard = []; onmessage = e => heard.push(e.data)</script>";
    let unsandboxed = format!("{listen}<iframe src='https://other.test/'></iframe>");
    let mut page = page_with(&unsandboxed, &[("https://other.test/", child)]);
    wait_for(&mut page, "heard.join()", "SecurityError");

    // A sandbox without the grant holds even a frame of the top's origin back.
    let sandboxed = format!("{listen}<iframe sandbox='allow-scripts allow-same-origin' src='/child'></iframe>");
    let mut page = page_with(&sandboxed, &[("https://home.test/child", child)]);
    wait_for(&mut page, "heard.join()", "SecurityError");
}
