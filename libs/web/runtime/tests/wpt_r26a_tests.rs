#![forbid(unsafe_code)]
//! Windows and their history, document policy, forms, custom element internals, event dispatch
//! and focus.

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent, WebAudioPolicy};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);
const HOME: &str = "https://home.test/";

fn response(status: u16, body: &str, headers: &[(&str, &str)]) -> RawHttpResponse {
    let mut res = RawHttpResponse::new(status, body.as_bytes());
    for (k, v) in [("Content-Type", "text/html")].iter().chain(headers) { res.headers.push(((*k).into(), (*v).into())); }
    res
}

fn open(mock: MockTransport, config: RuntimeConfig) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(800., 600.), config, mock);
    page.set_hosted_popups(true);
    page.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    page
}

fn page_with(body: &str, routes: &[(&str, &str)]) -> PageSession {
    let mut mock = MockTransport::default();
    for (address, body) in [(HOME, body)].iter().chain(routes) {
        mock.insert("GET", &Url::parse(address).unwrap(), response(200, body, &[]));
    }
    open(mock, RuntimeConfig::default())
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

/// Presses and releases the button at the middle of the element `selector` finds.
fn click(page: &mut PageSession, selector: &str) {
    let at = eval(page, &format!("{{ const r = document.querySelector('{selector}').getBoundingClientRect();
        (r.x + r.width / 2) + ' ' + (r.y + r.height / 2) }}"));
    let (x, y) = at.split_once(' ').unwrap();
    let (x, y) = (x.parse().unwrap(), y.parse().unwrap());
    for input in [WebInputEvent::MouseMove { x, y }, WebInputEvent::MouseDown { x, y, button: 0, clicks: 1 },
        WebInputEvent::MouseUp { x, y, button: 0 }]
    {
        page.handle_command(PageCommand::Input(input), &mut FixedTextMeasurer);
    }
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
}

#[test]
fn document_domain_joins_two_hosts_only_when_both_set_it() {
    let mut mock = MockTransport::default();
    let site_keyed = [("Origin-Agent-Cluster", "?0")];
    mock.insert("GET", &Url::parse(HOME).unwrap(), response(200, "<iframe id=f src=https://www.home.test/f></iframe>", &site_keyed));
    mock.insert("GET", &Url::parse("https://www.home.test/f").unwrap(), response(200,
        "<p id=there>x</p><script>onmessage = () => { document.domain = 'home.test'; parent.postMessage('set', '*') }</script>", &site_keyed));
    let mut page = open(mock, RuntimeConfig::default());
    assert_eq!(eval(&mut page, "originAgentCluster"), "false");
    let reach = "try { f.contentWindow.document.body.firstChild.id } catch (e) { e.name }";
    eval(&mut page, "document.domain = 'home.test'; window.seen = 0; onmessage = () => ++seen; 0");
    assert_eq!(eval(&mut page, reach), "SecurityError");
    eval(&mut page, "f.contentWindow.postMessage('go', '*')");
    wait_for(&mut page, "seen", "1");
    assert_eq!(eval(&mut page, reach), "there");
    assert_eq!(eval(&mut page, "try { document.domain = 'other.test' } catch (e) { e.name }"), "SecurityError");
}

#[test]
fn a_response_s_policy_reaches_the_blank_documents_it_creates() {
    let mut mock = MockTransport::default();
    let route = |mock: &mut MockTransport, url: &str, body: &str, headers: &[(&str, &str)]| {
        mock.insert("GET", &Url::parse(url).unwrap(), response(200, body, headers));
    };
    route(&mut mock, HOME, "<script>window.log = []; onmessage = e => log.push(e.data)</script><iframe id=f src=/f></iframe>
        <iframe id=g src=/g></iframe>", &[]);
    route(&mut mock, "https://home.test/f", "<iframe id=i></iframe><script>
        const image = i.contentDocument.createElement('img');
        image.onload = () => top.postMessage('load', '*'); image.onerror = () => top.postMessage('error', '*');
        image.src = 'https://home.test/i.svg'; i.contentDocument.body.append(image)</script>",
        &[("Content-Security-Policy", "img-src 'none'")]);
    route(&mut mock, "https://home.test/g", "<script>parent.postMessage(self.origin, '*')</script>",
        &[("Content-Security-Policy", "sandbox allow-scripts")]);
    mock.insert("GET", &Url::parse("https://home.test/i.svg").unwrap(),
        { let mut r = RawHttpResponse::new(200, &b"<svg xmlns='http://www.w3.org/2000/svg' width='5' height='5'/>"[..]);
          r.headers.push(("Content-Type".into(), "image/svg+xml".into())); r });
    let mut page = open(mock, RuntimeConfig::default());
    wait_for(&mut page, "log.sort().join()", "error,null");
}

#[test]
fn a_window_knows_its_parent_while_its_frame_is_in_the_page() {
    let mut page = page_with("<iframe id=f></iframe>", &[]);
    assert_eq!(eval(&mut page, "window.w = f.contentWindow; [w.parent === window, w.top === window, w.frameElement === f,
        w.document.compatMode].join()"), "true,true,true,BackCompat");
    assert_eq!(eval(&mut page, "f.remove(); [w.parent, w.top, w.frameElement].join('|')"), "||");
}

#[test]
fn frames_share_one_history() {
    let frame = |name: &str| format!("<p id={name}></p>");
    let (a, b) = (frame("a"), frame("b"));
    let mut page = page_with("<iframe id=f src=/a></iframe><iframe id=g src=/a></iframe>",
        &[("https://home.test/a", &a), ("https://home.test/b", &b)]);
    eval(&mut page, "window.same = 1; window.at = () => [f, g].map(x => x.contentWindow.location.pathname).join(); window.start = history.length");
    eval(&mut page, "f.contentWindow.location = '/b'");
    wait_for(&mut page, "at()", "/b,/a");
    eval(&mut page, "g.contentWindow.location = '/b'");
    wait_for(&mut page, "at() + (history.length - start)", "/b,/b2");
    // The address it already has takes the place of its entry.
    eval(&mut page, "g.contentWindow.replaced = 1; g.contentWindow.location = '/b'");
    wait_for(&mut page, "g.contentWindow.replaced + at() + (history.length - start)", "undefined/b,/b2");
    eval(&mut page, "history.back()");
    wait_for(&mut page, "at()", "/b,/a");
    eval(&mut page, "f.contentWindow.history.back()");
    wait_for(&mut page, "at()", "/a,/a");
    eval(&mut page, "history.go(2)");
    wait_for(&mut page, "at() + same", "/b,/b1");
}

#[test]
fn a_fragment_fires_popstate_before_the_setter_returns() {
    let mut page = page_with("<iframe id=f src=/a></iframe>", &[("https://home.test/a", "<p id=x>")]);
    assert_eq!(eval(&mut page, "{ const w = f.contentWindow, log = []; w.onpopstate = e => log.push('pop' + e.state + e.hasUAVisualTransition);
        w.location.hash = 'x'; log.push('set'); log.join() }"), "popnullfalse,set");
}

#[test]
fn an_empty_response_and_stop_leave_the_document() {
    let mut mock = MockTransport::default();
    for (url, status) in [(HOME, 200), ("https://home.test/a", 200), ("https://home.test/empty", 204)] {
        let body = if url == HOME { "<iframe id=f src=/a></iframe>" } else { "<p id=a></p>" };
        mock.insert("GET", &Url::parse(url).unwrap(), response(status, body, &[]));
    }
    let mut page = open(mock, RuntimeConfig::default());
    eval(&mut page, "f.contentWindow.kept = 1; window.loads = 0; f.onload = () => ++loads; f.contentWindow.location = '/empty'");
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    eval(&mut page, "f.contentWindow.location = '/a'; f.contentWindow.stop()");
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    assert_eq!(eval(&mut page, "[f.contentWindow.kept, f.contentWindow.location.pathname, loads].join()"), "1,/a,0");
}

#[test]
fn the_first_document_a_frame_loads_takes_over_its_window() {
    let mut page = page_with("", &[("https://home.test/a", "<p id=a></p>")]);
    eval(&mut page, "window.f = document.createElement('iframe'); f.src = '/a'; document.body.append(f);
        window.w = f.contentWindow; w.kept = 1; window.before = [w.document, w.customElements, w.Array];
        w.customElements.define('x-y', class extends w.HTMLElement {})");
    wait_for(&mut page, "w.location.pathname", "/a");
    assert_eq!(eval(&mut page, "[w.kept, w.document === before[0], w.customElements === before[1], w.customElements.get('x-y'),
        w.Array === before[2]].join()"), "1,false,false,,true");
}

#[test]
fn an_opened_window_is_found_by_name_and_knows_its_opener() {
    let mut page = page_with("<iframe id=f name=inner></iframe>", &[("https://home.test/a", "<p id=a></p>")]);
    eval(&mut page, "window.w = open('/a', 'other', 'popup,width=300,height=200')");
    wait_for(&mut page, "w.location.pathname", "/a");
    assert_eq!(eval(&mut page, "[w.opener === window, w.name, w.parent === w, w.innerWidth, w.innerHeight, w.menubar.visible,
        menubar.visible, open('', 'other') === w, open('', 'inner') === f.contentWindow].join()"),
        "true,other,true,300,200,false,true,true,true");
    assert_eq!(eval(&mut page, "String(open('/a', 'third', 'noopener')) + (f.contentWindow.open('', '_parent') === window)"), "nulltrue");
    eval(&mut page, "w.close()");
    wait_for(&mut page, "w.closed", "true");
}

#[test]
fn location_and_activation_follow_their_interfaces() {
    let mut page = page_with("<button id=b>x</button>", &[]);
    assert_eq!(eval(&mut page, "{ const own = Object.getOwnPropertyDescriptors(location);
        ['href', 'assign', 'ancestorOrigins', 'toString'].map(k => own[k] && own[k].configurable).join() }"), "false,false,false,false");
    assert_eq!(eval(&mut page, "navigator.userActivation.hasBeenActive"), "false");
    click(&mut page, "#b");
    assert_eq!(eval(&mut page, "[navigator.userActivation.hasBeenActive, navigator.userActivation.isActive].join()"), "true,true");
}

#[test]
fn document_open_takes_the_address_of_its_caller() {
    let mut page = page_with("<iframe id=f src=/a></iframe>", &[("https://home.test/a", "<p id=a></p>")]);
    assert_eq!(eval(&mut page, "{ const d = f.contentDocument; d.open(); d.write('<p id=n>'); d.close();
        [d.URL, d.body.firstChild.id, d === f.contentDocument].join() }"), "https://home.test/,n,true");
    assert_eq!(eval(&mut page, "try { document.implementation.createDocument(null, 'a').open() } catch (e) { e.name }"), "InvalidStateError");
}

#[test]
fn an_opened_document_keeps_its_origin() {
    // The frame of another site holds one of this page's, whose blank child opens it.
    let mut page = page_with("<iframe src=https://other.test/a></iframe>", &[("https://other.test/a", "<iframe src=https://home.test/b></iframe>"),
        ("https://home.test/b", "<iframe id=c></iframe><script>
            const reach = w => { try { return w.document.URL } catch (e) { return e.name } };
            function check() { document.write('<iframe id=n></iframe>'); document.close();
                top.log = [document.URL, origin, reach(top), reach(parent), n.contentWindow.origin].join() }
            c.contentWindow.setTimeout('parent.setTimeout(\"check()\", 0); parent.document.open()', 0)</script>")]);
    wait_for(&mut page, "window.log || ''", "about:blank,https://home.test,https://home.test/,SecurityError,https://home.test");
}

#[test]
fn opening_a_blank_document_drops_what_was_to_replace_it() {
    let mut page = page_with("<p>x</p>", &[("https://home.test/a", "<p id=a>x</p>")]);
    eval(&mut page, "{ window.log = []; window.f = document.createElement('iframe'); f.src = '/a'; document.body.append(f);
        f.contentWindow.mark = 1; f.contentDocument.open(); f.src = '/a';
        f.onload = () => log.push(f.contentDocument.URL, f.contentWindow.mark) }");
    wait_for(&mut page, "log.join()", "https://home.test/a,");
    // Without a second request it stays the document that was opened.
    eval(&mut page, "{ window.g = document.createElement('iframe'); g.src = '/a'; document.body.append(g);
        const d = g.contentDocument; d.open(); d.write('<p id=own>'); d.close(); window.d = d }");
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    assert_eq!(eval(&mut page, "[g.contentDocument === d, !!d.getElementById('own')].join()"), "true,true");
}

#[test]
fn a_document_its_own_script_navigates_is_written_to_no_more() {
    let mut page = page_with("<script>window.log = []; function loaded() { log.push(f.contentDocument.body.textContent) }</script>
        <iframe id=f srcdoc=\"<script>location.href = URL.createObjectURL(new Blob(['PASS'], { type: 'text/html' }));
            frameElement.onload = parent.loaded; document.open(); document.write('FAIL'); document.close()</script>\"></iframe>", &[]);
    wait_for(&mut page, "log.join()", "PASS");
}

#[test]
fn a_realm_is_whole_under_a_budget_its_scripts_exhaust() {
    let mut mock = MockTransport::default();
    mock.insert("GET", &Url::parse(HOME).unwrap(), response(200, "<p>x", &[]));
    let mut page = open(mock, RuntimeConfig { script_ops_budget: 2_000, web_audio_policy: WebAudioPolicy::AllowAll, ..RuntimeConfig::default() });
    assert_eq!(eval(&mut page, "typeof AudioWorkletNode + typeof AudioContext.prototype.close"), "functionfunction");
}

#[test]
fn a_form_lists_its_entries_once_and_announces_them() {
    let mut page = page_with("<form id=f><input name=a value=1><input type=hidden name=_charset_ value=x>
        <input name=d dirname=d.dir value=2><select name=s multiple><option selected>3<option selected>4</select>
        <textarea name=t>a\nb</textarea><datalist><input name=no value=1></datalist><input type=file name=u></form>", &[]);
    assert_eq!(eval(&mut page, "{ const log = []; f.onformdata = e => { log.push(e.bubbles, e.cancelable, e instanceof FormDataEvent);
            try { new FormData(f) } catch (x) { log.push(x.name) } e.formData.append('more', '5') };
        const data = new FormData(f);
        log.concat([...data].map(([k, v]) => k + '=' + (v instanceof File ? 'file' + v.size : JSON.stringify(v)))).join(' ') }"),
        r#"true false true InvalidStateError a="1" _charset_="UTF-8" d="2" d.dir="ltr" s="3" s="4" t="a\nb" u=file0 more="5""#);
}

#[test]
fn a_submit_waits_for_its_listeners_and_goes_to_the_frame_it_names() {
    let mut page = page_with("<div id=box></div>", &[("https://home.test/a?n=v%0D%0Aw", "<p id=a></p>")]);
    // The frame's blank document is announced while the markup goes in, before the listener.
    eval(&mut page, "box.innerHTML = '<form id=f action=/a target=t><textarea name=n></textarea></form><iframe name=t id=i></iframe>';
        window.log = []; i.onload = () => log.push(i.contentWindow.location.search); f.n.value = 'v\\nw'; f.submit()");
    wait_for(&mut page, "log.join()", "?n=v%0D%0Aw");
    assert_eq!(eval(&mut page, "{ const log = []; f.onsubmit = e => { log.push(e instanceof SubmitEvent, e.submitter); f.requestSubmit(); return false };
        f.requestSubmit(); log.join() }"), "true,");
}

#[test]
fn files_go_from_a_data_transfer_to_the_entries_of_a_form() {
    let mut page = page_with("<form id=f><input id=i name=file type=file required><input name=none type=file></form>", &[]);
    assert_eq!(eval(&mut page, "{ const d = new DataTransfer(), a = new File(['xy'], 'a.txt', { type: 'text/plain' }); window.a = a;
        const item = d.items.add(a); d.setData('text/plain', 't');
        [item.kind, item.type, item.getAsFile() === a, d.items.length, d.types.join('+'), d.files.length, d.files[0] === a,
         i.checkValidity(), (i.files = d.files, i.files[0] === a), i.files === i.files, i.checkValidity(), i.value].join() }"),
        "file,text/plain,true,2,text/plain+Files,1,true,false,true,true,true,C:\\fakepath\\a.txt");
    assert_eq!(eval(&mut page, "{ const d = new FormData(f); [d.get('file') === a, d.get('none').name, d.get('none').size].join() }"), "true,,0");
    assert_eq!(eval(&mut page, "i.value = ''; const left = i.files.length; left + new FormData(f).get('file').name"), "0");
}

#[test]
fn a_form_closes_its_dialog_and_asks_the_sandbox() {
    let mut page = page_with("<dialog id=d open><form id=g method=dialog><button id=b value=yes>x</button></form></dialog>
        <iframe id=f sandbox=allow-scripts srcdoc=\"<form id=s action=/a></form><script>let fired = 0;
            s.onformdata = () => ++fired; s.submit(); s.requestSubmit(); parent.postMessage(fired, '*')</script>\"></iframe>
        <script>window.got = []; onmessage = e => got.push(e.data)</script>", &[]);
    wait_for(&mut page, "got.join()", "0");
    assert_eq!(eval(&mut page, "b.click(); d.open + d.returnValue"), "falseyes");
    assert_eq!(eval(&mut page, "d.show(); g.submit(); d.open + d.returnValue"), "falseyes");
}

#[test]
fn the_history_hands_out_one_state_object_for_each_entry() {
    let mut page = page_with("<p>x</p>", &[]);
    assert_eq!(eval(&mut page, "history.pushState({ a: 1 }, ''); history.state.b = 2;
        const first = history.state; history.pushState({ a: 1 }, ''); [history.state === first, history.state.b].join()"), "false,");
    eval(&mut page, "window.seen = ''; onpopstate = e => seen += (e.state === history.state) + JSON.stringify(e.state); history.back(); 0");
    wait_for(&mut page, "seen", "true{\"a\":1}");
}

#[test]
fn documents_tell_when_they_were_modified() {
    let mut mock = MockTransport::default();
    mock.insert("GET", &Url::parse(HOME).unwrap(), response(200, "x", &[("Last-Modified", "Tue, 15 Nov 1994 12:45:26 GMT")]));
    let mut page = open(mock, RuntimeConfig::default());
    // In local time, which is at most a day off.
    assert_eq!(eval(&mut page, "/^11\\/1[456]\\/1994 \\d\\d:\\d\\d:26$/.test(document.lastModified)"), "true");
    assert_eq!(eval(&mut page, "/^\\d\\d\\/\\d\\d\\/\\d{4} \\d\\d:\\d\\d:\\d\\d$/.test(document.implementation.createHTMLDocument('').lastModified)"), "true");
}

const CONTROL: &str = "<script>
    window.log = [];
    customElements.define('x-c', class extends HTMLElement {
        static formAssociated = true;
        constructor() { super(); this.i = this.attachInternals(); }
        connectedCallback() { log.push('connected') }
        formAssociatedCallback(form) { log.push('form:' + (form && form.id)) }
        formDisabledCallback(on) { log.push('disabled:' + on) }
        formResetCallback() { log.push('reset') }
    });
    window.take = () => log.splice(0).join();
</script>";

#[test]
fn internals_make_a_custom_element_a_form_control() {
    let mut page = page_with(&format!("{CONTROL}<form id=f><fieldset id=s><legend><x-c id=l></x-c></legend><label for=c>name</label>
        <x-c id=c name=n></x-c></fieldset></form>"), &[]);
    assert_eq!(eval(&mut page, "take()"), "connected,form:f,connected,form:f");
    assert_eq!(eval(&mut page, "c.i.setFormValue('v'); l.i.setFormValue('unnamed'); [...new FormData(f)].join('|') + f.elements.length
        + s.elements.length + (c.i.form === f) + c.i.labels.length"), "n,v32true1");
    assert_eq!(eval(&mut page, "{ const d = new FormData(); d.append('p', 'q'); c.i.setFormValue(d); [...new FormData(f)].join('|') }"), "p,q");
    // What is in the first legend of a disabled field set stays enabled.
    assert_eq!(eval(&mut page, "s.disabled = true; [take(), c.matches(':disabled'), l.matches(':enabled'), [...new FormData(f)].length].join()"),
        "disabled:true,true,true,0");
    assert_eq!(eval(&mut page, "s.disabled = false; f.reset(); take()"), "disabled:false,reset,reset");
    assert_eq!(eval(&mut page, "c.i.setValidity({ customError: true }, 'no'); [c.i.willValidate, c.i.validity.customError, c.i.validationMessage,
        c.matches(':invalid'), f.matches(':invalid'), f.checkValidity()].join()"), "true,true,no,true,true,false");
    assert_eq!(eval(&mut page, "c.i.setValidity({}); c.matches(':valid') + '' + f.checkValidity()"), "truetrue");
    assert_eq!(eval(&mut page, "try { c.i.setValidity({ badInput: true }) } catch (e) { e.name }"), "TypeError");
    assert_eq!(eval(&mut page, "{ const e = c; e.remove(); take() + (e.i.form === null) }"), "form:nulltrue");
}

#[test]
fn internals_hold_states_the_shadow_root_and_default_aria() {
    let mut page = page_with(&format!("{CONTROL}<x-c id=c></x-c><p id=p></p>"), &[]);
    assert_eq!(eval(&mut page, "c.attachShadow({ mode: 'closed' }); c.i.states.add('on'); c.i.role = 'button';
        [c.i.shadowRoot.mode, c.i.states.has('on'), c.i.states.size, c.i.role, c.getAttribute('role')].join()"), "closed,true,1,button,");
    // An element of another tree is hidden until it joins this one.
    assert_eq!(eval(&mut page, "{ const d = document.createElement('div'); c.i.ariaLabelledByElements = [p, d];
        const n = c.i.ariaLabelledByElements.length; document.body.append(d); n + '' + c.i.ariaLabelledByElements.length }"), "12");
    assert_eq!(eval(&mut page, "[() => c.attachInternals(), () => document.createElement('div').attachInternals()].map(m => {
        try { m() } catch (e) { return e.name } }).join()"), "NotSupportedError,NotSupportedError");
}

#[test]
fn promises_run_between_the_listeners_of_one_event() {
    let mut page = page_with("<button id=b>x</button><script>window.log = [];
        b.addEventListener('click', e => { log.push('1'); Promise.resolve().then(() => log.push('p', String(window.event === e))) });
        b.addEventListener('click', () => log.push('2'));</script>", &[]);
    click(&mut page, "#b");
    assert_eq!(eval(&mut page, "log.join()"), "1,p,true,2");
    // Script that dispatches is still on the stack: its microtasks wait for it.
    assert_eq!(eval(&mut page, "log.length = 0; b.click(); log.join()"), "1,2");
}

#[test]
fn a_disabled_control_takes_no_click() {
    let mut page = page_with("<form onclick='++clicks'><button id=b disabled>x</button></form><script>window.clicks = 0</script>", &[]);
    click(&mut page, "#b");
    assert_eq!(eval(&mut page, "clicks"), "0");
    eval(&mut page, "b.type = 'button'; b.disabled = false");
    click(&mut page, "#b");
    assert_eq!(eval(&mut page, "clicks"), "1");
    // A disabled `fieldset` takes those on itself.
    eval(&mut page, "b.outerHTML = '<fieldset id=s disabled><i id=i>text</i></fieldset>'");
    click(&mut page, "#i");
    click(&mut page, "#s");
    assert_eq!(eval(&mut page, "clicks"), "3");
}

#[test]
fn only_focusable_areas_take_the_focus() {
    let mut page = page_with("<div id=plain>x</div><div id=tab tabindex=-1>x</div><button id=hidden style='display:none'>x</button>
        <div inert><button id=inert>x</button></div><details open><summary id=first>x</summary><summary id=second>y</summary></details>
        <img src='data:,' usemap=#m width=10 height=10><map name=m><area id=mapped href=/></map><map name=n><area id=unmapped href=/></map>
        <div id=edit contenteditable><b id=inside>x</b></div>", &[]);
    assert_eq!(eval(&mut page, "['plain', 'tab', 'hidden', 'inert', 'first', 'second', 'mapped', 'unmapped', 'edit', 'inside'].map(id => {
        document.activeElement.blur(); document.getElementById(id).focus(); return document.activeElement.id }).join()"),
        ",tab,,,first,,mapped,,edit,");
}

#[test]
fn blur_on_a_delegating_host_spares_its_slotted_children() {
    let mut page = page_with("<div id=h><input id=slotted></div>", &[]);
    assert_eq!(eval(&mut page, "{ const r = h.attachShadow({ mode: 'open', delegatesFocus: true }); r.innerHTML = '<input><slot>';
        const at = () => document.activeElement.id + !!r.activeElement + ' ';
        h.focus(); let log = at(); h.blur(); log += at(); slotted.focus(); log += at(); h.blur(); log + at() }"),
        "htrue false slottedfalse slottedfalse ");
}

#[test]
fn focus_moves_with_events_that_name_the_other_element() {
    let mut page = page_with("<input id=a><input id=b><div id=h></div><script>window.log = [];
        for (const t of ['blur', 'focusout', 'focus', 'focusin']) document.addEventListener(t, e => log.push(e.target.id + ':' + t + ':'
            + (e.relatedTarget && e.relatedTarget.id) + (e instanceof FocusEvent ? '' : '!')), true);
        h.attachShadow({ mode: 'open', delegatesFocus: true }).innerHTML = '<p>x</p><input id=in>';</script>", &[]);
    let expected = "a:blur:b,a:focusout:b,b:focus:a,b:focusin:a";
    assert_eq!(eval(&mut page, "a.focus(); log.length = 0; b.focus(); log.join()"), expected);
    eval(&mut page, "a.focus(); log.length = 0");
    click(&mut page, "#b");
    assert_eq!(eval(&mut page, "log.join()"), expected);
    assert_eq!(eval(&mut page, "h.focus(); document.activeElement.id + h.shadowRoot.activeElement.id"), "hin");
    assert_eq!(eval(&mut page, "log.length = 0; h.blur(); log.join() + document.activeElement.tagName"), "h:blur:null,h:focusout:nullBODY");
}

#[test]
fn access_key_label_follows_the_live_keyboard_shortcut() {
    let mut page = page_with("<input type=checkbox id=box accesskey=b><button accesskey='two keys' id=bad></button>", &[]);
    let press = |page: &mut PageSession| {
        let key = WebInputEvent::KeyDown { key: "B".into(), code: "KeyB".into(), shift: true, ctrl: false, alt: true, meta: false };
        page.handle_command(PageCommand::Input(key), &mut FixedTextMeasurer);
    };
    assert_eq!(eval(&mut page, "[box.accessKeyLabel,bad.accessKeyLabel].join()"), "Alt+Shift+B,");
    press(&mut page);
    assert_eq!(eval(&mut page, "[document.activeElement.id,box.checked].join()"), "box,true");
    eval(&mut page, "box.addEventListener('keydown', e => e.preventDefault(), {once:true})");
    press(&mut page);
    assert_eq!(eval(&mut page, "box.checked"), "true");
    eval(&mut page, "box.accessKey='x'");
    press(&mut page);
    assert_eq!(eval(&mut page, "[box.accessKeyLabel,box.checked].join()"), "Alt+Shift+X,true");
}

#[test]
fn keys_and_labels_find_their_element() {
    let mut page = page_with("<label id=l>x<input id=i></label><script>window.log = [];
        document.addEventListener('keydown', e => log.push(e.target.tagName));</script>", &[("https://home.test/a", "<iframe id=n src='about:blank'></iframe>")]);
    for _ in 0..2 {
        let key = WebInputEvent::KeyDown { key: "k".into(), code: "KeyK".into(), shift: false, ctrl: false, alt: false, meta: false };
        page.handle_command(PageCommand::Input(key), &mut FixedTextMeasurer);
        eval(&mut page, "l.focus(); 0");
    }
    assert_eq!(eval(&mut page, "log.join()"), "BODY,INPUT");
    // An opened window's document is rendered, though it hangs from nothing in this one.
    eval(&mut page, "window.w = open('/a', 'w'); 0");
    wait_for(&mut page, "w.document.readyState + !!w.n", "completetrue");
    assert_eq!(eval(&mut page, "w.n.focus(); w.document.activeElement.id + w.getComputedStyle(w.document.body).display"), "nblock");
}

#[test]
fn a_moved_image_uses_the_map_of_its_new_tree() {
    let mut page = page_with("<div id=box><img id=i usemap=#m width=100 height=100 style='display:block' src='data:,'><map name=m><area id=a coords=0,0,100,100 href=#a>
        </map><div id=host></div></div>", &[]);
    assert_eq!(eval(&mut page, "{ const r = host.attachShadow({ mode: 'open' }), m = document.querySelector('map').cloneNode(true);
        m.firstElementChild.id = 'b'; r.append(m);
        window.at = scope => { const b = i.getBoundingClientRect(), e = scope.elementFromPoint(b.x + 50, b.y + 50); return e && e.id };
        window.r = r; window.i = i; at(document) }"), "a");
    assert_eq!(eval(&mut page, "r.moveBefore(i, null); at(r)"), "b");
}

#[test]
fn a_release_ends_active_for_an_element_moved_meanwhile() {
    let mut page = page_with("<div id=old><div id=t>target</div></div><div id=new>new</div>", &[]);
    for input in [WebInputEvent::MouseMove { x: 20., y: 12. }, WebInputEvent::MouseDown { x: 20., y: 12., button: 0, clicks: 1 }] {
        page.handle_command(PageCommand::Input(input), &mut FixedTextMeasurer);
    }
    let active = "['t', 'old', 'new'].map(id => document.getElementById(id).matches(':active')).join()";
    assert_eq!(eval(&mut page, active), "true,true,false");
    eval(&mut page, "document.getElementById('new').moveBefore(t, null); 0");
    page.handle_command(PageCommand::Input(WebInputEvent::MouseUp { x: 20., y: 12., button: 0 }), &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, active), "false,false,false");
}

#[test]
fn a_range_over_a_control_s_value_follows_edits() {
    let mut page = page_with("<input id=i value=abcdef>", &[]);
    assert_eq!(eval(&mut page, "{ const r = i.createValueRange(2, 4), at = () => r.startOffset + '-' + r.endOffset + ' ';
        let log = at(); i.setRangeText('XY', 0, 1); log += at(); i.setRangeText('', 3, 5); log += at();
        log + (r instanceof AbstractRange) + (r.getBoundingClientRect().width >= 0) }"), "2-4 3-5 3-3 truetrue");
}

#[test]
fn measured_canvas_text_answers_by_index_and_offset() {
    let mut page = page_with("", &[]);
    assert_eq!(eval(&mut page, "{ const c = document.createElement('canvas').getContext('2d'); c.font = '20px sans-serif';
        const m = c.measureText('abcd'), all = m.getSelectionRects(0, 4), some = m.getSelectionRects(1, 3);
        [m instanceof TextMetrics, Math.abs(all[0].width - m.width) < 0.01, some.length, some[0].x > 0,
         m.getIndexFromOffset(0), m.getIndexFromOffset(m.width + 5), m.getTextClusters().map(x => x.start + ':' + x.end).join(' ')].join() }"),
        "true,true,1,true,0,4,0:1 1:2 2:3 3:4");
    // A cluster keeps the units of one character together.
    assert_eq!(eval(&mut page, "{ const c = document.createElement('canvas').getContext('2d');
        c.measureText('e\u{301}x').getTextClusters().map(x => x.start + ':' + x.end).join(' ') }"), "0:2 2:3");
}

#[test]
fn canvas_layers_draw_through_their_filter() {
    let mut page = page_with("", &[]);
    let source = "{ const c = document.createElement('canvas'); c.width = c.height = 40; const x = c.getContext('2d');
        const px = (a, b) => [...x.getImageData(a, b, 1, 1).data].join('/');
        x.beginLayer({ filter: { name: 'colorMatrix', values: [0,0,0,0,0, 1,0,0,0,0, 0,0,0,0,0, 0,0,0,1,0] } });
        x.fillStyle = '#f00'; x.fillRect(20, 20, 10, 10); x.endLayer();
        const layer = px(25, 25) + ' ' + px(5, 5);
        x.filter = new CanvasFilter({ name: 'dropShadow', dx: 8, dy: 0, stdDeviation: 0, floodColor: '#00f' });
        x.fillStyle = '#f00'; x.fillRect(2, 2, 4, 4);
        layer + ' ' + px(3, 3) + ' ' + px(11, 3) + ' ' + (x.filter instanceof CanvasFilter) }";
    assert_eq!(eval(&mut page, source), "0/255/0/255 0/0/0/0 255/0/0/255 0/0/255/255 true");
}

#[test]
fn a_wheel_gesture_stays_with_the_element_it_began_on() {
    let mut page = page_with("<div id=a style='height:50px'></div><div id=b style='height:50px'></div><script>window.log = [];
        onwheel = e => { log.push(e.target.id); a.remove() }</script>", &[]);
    for _ in 0..2 {
        page.handle_command(PageCommand::Input(WebInputEvent::Wheel { x: 30., y: 30., dx: 0., dy: 5. }), &mut FixedTextMeasurer);
    }
    assert_eq!(eval(&mut page, "log.join()"), "a,b");
}

#[test]
fn script_scrolls_a_frame_and_its_boxes_with_events() {
    let mut page = page_with("<iframe id=f srcdoc=\"<div id=s style='width:50px;height:50px;overflow:scroll'><p style='height:500px'></div>
        <p style='height:3000px'>\"></iframe>", &[]);
    eval(&mut page, "window.w = f.contentWindow; window.log = [];
        for (const t of ['scroll', 'scrollend']) w.document.addEventListener(t, e => log.push((e.target.id || 'doc') + t), true);
        w.scrollTo(0, 40); w.s.scrollTop = 30; 0");
    for _ in 0..20 { page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer); }
    wait_for(&mut page, "log.sort().join()", "docscroll,docscrollend,sscroll,sscrollend");
    assert_eq!(eval(&mut page, "[w.scrollY, w.s.scrollTop, w.document.scrollingElement.scrollTop].join()"), "40,30,40");
}

#[test]
fn only_the_scrolling_element_scrolls_the_viewport() {
    let frame = |doctype: &str| format!("<iframe srcdoc=\"{doctype}<body style='margin:0;overflow:hidden'><p style='margin:0;width:700px;height:900px'>\"></iframe>");
    let mut page = page_with(&(frame("<!doctype html>") + &frame("")), &[]);
    assert_eq!(eval(&mut page, "[0, 1].map(quirks => { const d = frames[quirks].document; return [d.documentElement, d.body].map(e => {
            e.scroll(50, 60); e.scrollBy(1, 2); e.scrollLeft += 3; const at = e.scrollLeft + ' ' + e.scrollTop; e.scroll(0, 0); return at })
        + (quirks ? ' ' + d.compatMode + d.body.scrollWidth + 'x' + d.body.scrollHeight : '') }).join('|')"),
        "54 62,0 0|0 0,54 62 BackCompat700x900");
}

#[test]
fn a_shadow_tree_takes_presentational_attributes() {
    let mut page = page_with("<div id=h></div><div id=late></div>", &[]);
    let size = "const size = e => { const r = e.getBoundingClientRect(); return r.width + 'x' + r.height };";
    assert_eq!(eval(&mut page, &format!("{{ {size} const r = h.attachShadow({{ mode: 'open' }}); window.r = r;
        r.innerHTML = '<style>b {{ color: red }}</style><img width=100 height=40 style=display:block src=data:,>'; size(r.lastChild) }}")), "100x40");
    assert_eq!(eval(&mut page, &format!("{{ {size} r.lastChild.setAttribute('width', 60); size(r.lastChild) }}")), "60x40");
    // The rule set of a tree follows an image that moves in with its attributes.
    assert_eq!(eval(&mut page, &format!("{{ {size} const q = late.attachShadow({{ mode: 'open' }}); size(late); const i = r.lastChild;
        q.append(i); size(i) + getComputedStyle(i).width }}")), "60x4060px");
}

#[test]
fn an_opened_window_has_styles_and_layout() {
    let mut page = page_with("<p>page</p>", &[("https://home.test/a", "<style>body{margin:0;color:red}</style><p id=p style='height:30px'>x</p>")]);
    eval(&mut page, "window.w = open('/a', 'w', 'width=400,height=300'); 0");
    wait_for(&mut page, "w.document.readyState + !!w.p", "completetrue");
    assert_eq!(eval(&mut page, "{ const c = w.getComputedStyle(w.document.body), r = w.p.getBoundingClientRect();
        [c.display, c.color, c.width, r.width, r.height, w.innerWidth].join() }"), "block,rgb(255, 0, 0),400px,400,30,400");
}

#[test]
fn unloading_runs_from_the_outside_in_and_opens_nothing() {
    let mut page = page_with("<iframe id=f src=/a></iframe><script>window.log = []</script>", &[
        ("https://home.test/a", "<iframe src=/b></iframe><script>for (const t of ['beforeunload', 'pagehide', 'visibilitychange', 'unload'])
            (t[0] === 'v' ? document : window).addEventListener(t, () => top.log.push('a' + t + (t === 'unload' ? open('/x') : '')))</script>"),
        ("https://home.test/b", "<script>for (const t of ['beforeunload', 'pagehide', 'unload']) addEventListener(t, () => top.log.push('b' + t))</script>"),
        ("https://home.test/c", "<p id=c>c</p>"),
    ]);
    eval(&mut page, "f.contentWindow.location = '/c'; 0");
    wait_for(&mut page, "!!f.contentDocument.getElementById('c')", "true");
    assert_eq!(eval(&mut page, "log.join()"), "abeforeunload,bbeforeunload,apagehide,avisibilitychange,aunloadnull,bpagehide,bunload");
}

#[test]
fn an_origin_is_keyed_as_its_first_document_was() {
    let tell = "<script>top.postMessage(originAgentCluster, '*'); localStorage.keyed = originAgentCluster</script>";
    let mut mock = MockTransport::default();
    mock.insert("GET", &Url::parse(HOME).unwrap(), response(200, "<script>var log = ''; onmessage = e => log += e.data + ' '</script>", &[]));
    for (address, keyed) in [("https://a.test/plain", None), ("https://a.test/keyed", Some("?1")), ("https://b.test/keyed", Some("?1;x")),
        ("https://b.test/plain", None), ("http://c.test/keyed", Some("?1")), ("https://d.test/keyed", Some("?1")), ("https://home.test/keyed", Some("?1"))] {
        let header = keyed.map(|v| ("Origin-Agent-Cluster", v));
        mock.insert("GET", &Url::parse(address).unwrap(), response(200, tell, header.as_slice()));
    }
    let mut page = open(mock, RuntimeConfig::default());
    let mut expected = String::new();
    // A site-keyed origin stays so when a later document asks, and an origin-keyed one when none does.
    for (address, keyed) in [("https://a.test/plain", false), ("https://a.test/keyed", false), ("https://b.test/keyed", true),
        ("https://b.test/plain", true), ("http://c.test/keyed", false), ("data:text/html,<script>parent.postMessage(originAgentCluster, '*')</script>", true),
        // What a secure page embeds by `data:` embeds securely in turn.
        ("data:text/html,<iframe src=https://d.test/keyed></iframe>", true)] {
        eval(&mut page, &format!("document.querySelector('iframe')?.remove(); const f = document.createElement('iframe'); f.src = `{address}`;
            document.body.append(f); 0").replace("const f", "var f"));
        expected += if keyed { "true " } else { "false " };
        wait_for(&mut page, "log", &expected);
    }
    assert_eq!(eval(&mut page, "originAgentCluster + '' + (() => { f = document.createElement('iframe'); document.body.append(f);
        const w = f.contentWindow, before = w.originAgentCluster; f.remove(); return before + '' + w.originAgentCluster })()"), "falsefalsefalse");
    // A window without an opener is in a group of its own, where nothing keyed the origin yet.
    eval(&mut page, "open('/keyed', '', 'noopener'); 0");
    wait_for(&mut page, "localStorage.keyed", "true");
}

#[test]
fn a_javascript_src_runs_only_where_its_page_may_reach() {
    let mut mock = MockTransport::default();
    mock.insert("GET", &Url::parse(HOME).unwrap(), response(200, "<iframe id=other src=https://other.test/></iframe><iframe id=same></iframe>
        <script>var log = []; onmessage = e => log.push(e.data)</script>", &[]));
    mock.insert("GET", &Url::parse("https://other.test/").unwrap(), response(200, "<script>parent.postMessage('loaded', '*')</script>", &[]));
    let mut page = open(mock, RuntimeConfig::default());
    wait_for(&mut page, "log.join()", "loaded");
    eval(&mut page, "for (const f of [other, same]) f.src = `javascript:top.postMessage('${f.id}', '*')`; 0");
    wait_for(&mut page, "log.join()", "loaded,same");
}

#[test]
fn a_module_reaches_its_agent_cluster_only() {
    let mut page = page_with("<iframe id=same></iframe><iframe id=opaque sandbox=allow-scripts srcdoc=\"<script>
        onmessage = onmessageerror = e => parent.postMessage(e.type + e.data + (e.source === parent), '*')</script>\"></iframe>
        <script>var log = [], m = new WebAssembly.Module(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]));
        onmessage = e => log.push(e.data)</script>", &[]);
    eval(&mut page, "{ const w = same.contentWindow;
        w.onmessage = w.onmessageerror = e => log.push(e.type + (e.data[0] instanceof w.WebAssembly.Module) + (e.data[0] === e.data[1]));
        w.postMessage([m, m]); } 0");
    wait_for(&mut page, "log.join()", "messagetruetrue");
    eval(&mut page, "opaque.contentWindow.postMessage(m, '*'); 0");
    wait_for(&mut page, "log.join()", "messagetruetrue,messageerrornulltrue");
    assert_eq!(eval(&mut page, "{ let name; try { history.pushState(m, '') } catch (e) { name = e.name }
        name + (structuredClone(m) instanceof WebAssembly.Module) + (structuredClone(m) !== m) }"), "DataCloneErrortruetrue");
    // Each window makes them with prototypes of its own.
    assert_eq!(eval(&mut page, "{ const A = same.contentWindow.WebAssembly; let error; try { new A.Module(new Uint8Array(1)) } catch (e) { error = e }
        [new A.Module(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0])), new A.Memory({ initial: 1 })].map((o, i) => o instanceof [A.Module, A.Memory][i])
            .concat(error instanceof A.CompileError, m instanceof A.Module).join() }"), "true,true,true,false");
}

#[test]
fn window_members_are_the_window_s_own() {
    let mut page = page_with("<iframe id=f></iframe>", &[]);
    let odd = "[window, f.contentWindow].flatMap(w => {
        const own = k => k in w.Window.prototype ? undefined : Object.getOwnPropertyDescriptor(w, k);
        const methods = ['close', 'stop', 'focus', 'blur', 'open', 'alert', 'confirm', 'prompt', 'print', 'postMessage', 'queueMicrotask',
            'getSelection', 'matchMedia', 'moveBy', 'moveTo', 'resizeBy', 'resizeTo', 'scroll', 'scrollTo', 'scrollBy'];
        const attributes = ['localStorage', 'sessionStorage', 'locationbar', 'menubar', 'personalbar', 'scrollbars', 'statusbar', 'toolbar',
            'external', 'oncancel', 'ondblclick', 'onmessageerror', 'onplay'];
        return [...methods.filter(k => !(own(k)?.enumerable && own(k).value instanceof w.Function)),
            ...attributes.filter(k => !(own(k)?.enumerable && own(k).get instanceof w.Function))];
    }).join()";
    assert_eq!(eval(&mut page, odd), "");
    assert_eq!(eval(&mut page, "{ const w = f.contentWindow; localStorage.k = 'v'; external.AddSearchProvider(); menubar = 5;
        [w.localStorage.k, w.localStorage === localStorage, localStorage === localStorage, w.external instanceof w.External, menubar, w.menubar.visible].join() }"),
        "v,false,true,true,5,true");
    // Interface and namespace objects are no enumerable ones, before or after their first use.
    let listed = "[window, f.contentWindow].flatMap(w => { w.CSS; w.CSSUnitValue; w.CSSStyleSheet; w.PageRevealEvent; w.DOMMatrix; const r = [];
        for (const k in w) if (/^[A-Z]/.test(k)) r.push(k); return r }).join()";
    assert_eq!(eval(&mut page, listed), "");
    eval(&mut page, "var told; new Worker(URL.createObjectURL(new Blob([`postMessage(['focus', 'matchMedia', 'external', 'menubar',
        'onplay', 'ElementInternals', 'onmessageerror'].filter(k => k in self).join())`]))).onmessage = e => told = e.data; 0");
    wait_for(&mut page, "told", "onmessageerror");
}

/// Answers for `/held` once the gate opens.
struct Gated(MockTransport, Arc<(Mutex<bool>, Condvar)>);

impl NetTransport for Gated {
    fn round_trip(&self, request: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        if request.url.path() == "/held" { drop(self.1.1.wait_while(self.1.0.lock().unwrap(), |open| !*open).unwrap()); }
        self.0.round_trip(request, limits)
    }
}

#[test]
fn a_frame_s_load_waits_for_the_sheets_its_header_names() {
    let mut mock = MockTransport::default();
    for (address, body, headers) in [(HOME, "<script>var log = []; onmessage = e => log.push(e.data)</script><iframe src=/frame onload=\"log.push('load')\"></iframe>", None),
        ("https://home.test/frame", "<script>onload = () => parent.log.push('inner'); parent.postMessage('parsed')</script>", Some(("Link", "</held>;rel=stylesheet, </gone>;rel=icon"))),
        ("https://home.test/held", "", None)] {
        mock.insert("GET", &Url::parse(address).unwrap(), response(200, body, headers.as_slice()));
    }
    let gate = Arc::<(Mutex<bool>, Condvar)>::default();
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), Gated(mock, gate.clone()));
    page.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
    let until = Instant::now() + WAIT;
    while eval(&mut page, "globalThis.log?.join()") != "parsed" {
        assert!(Instant::now() < until, "the frame was not parsed");
        page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_millis(10));
    }
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_millis(30));
    assert_eq!(eval(&mut page, "log.join()"), "parsed");
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    wait_for(&mut page, "log.join()", "parsed,inner,load");
}

#[test]
fn an_image_button_is_its_picture_and_holds_the_load() {
    let button = "<style>input { border: 0; padding: 0 }</style><input type=image id=b src=/p.svg>
        <script>onload = () => { atLoad = b.getBoundingClientRect().width; b.onload = () => { again = b.offsetWidth } }</script>";
    let mut mock = MockTransport::default();
    for (address, body) in [(HOME, format!("{button}<iframe id=f src=/f></iframe>")), ("https://home.test/f", button.into())] {
        mock.insert("GET", &Url::parse(address).unwrap(), response(200, &body, &[]));
    }
    for (path, side) in [("p.svg", 200), ("q.svg", 120)] {
        let mut picture = response(200, &format!("<svg xmlns='http://www.w3.org/2000/svg' width='{side}' height='{side}'/>"), &[]);
        picture.headers = vec![("Content-Type".into(), "image/svg+xml".into())];
        mock.insert("GET", &Url::parse(&format!("{HOME}{path}")).unwrap(), picture);
    }
    let mut page = open(mock, RuntimeConfig::default());
    assert_eq!(eval(&mut page, "atLoad"), "200");
    wait_for(&mut page, "f.contentWindow.atLoad", "200");
    eval(&mut page, "b.src = '/q.svg'");
    wait_for(&mut page, "window.again", "120");
    assert_eq!(eval(&mut page, "b.removeAttribute('src'); b.offsetWidth != 120"), "true");
    assert_eq!(eval(&mut page, "there = f.contentDocument.getElementById('b'); there.removeAttribute('src'); there.offsetWidth != 200"), "true");
}

#[test]
fn a_frame_s_allow_governs_synchronous_requests_and_fullscreen() {
    let frame = "<script>const x = new XMLHttpRequest; x.open('GET', 'data:,', false);
        let sync = 'ok'; try { x.send() } catch (e) { sync = e.name }
        parent.postMessage(sync + ' ' + document.fullscreenEnabled, '*')</script>";
    let mut page = page_with("<body><script>onmessage = e => { answer = e.data };
        function ask(src, allow) { answer = ''; const f = document.createElement('iframe'); f.src = src;
            if (allow != null) f.allow = allow; document.body.append(f) }</script>",
        &[("https://home.test/f", frame), ("https://other.test/f", frame)]);
    for (src, allow, expected) in [
        ("/f", "null", "ok true"), ("https://other.test/f", "null", "ok false"),
        ("/f", "\"sync-xhr 'none'; fullscreen 'none'\"", "NetworkError false"),
        ("https://other.test/f", "\"fullscreen; sync-xhr 'self'\"", "NetworkError true"),
        ("https://other.test/f", "'fullscreen https://third.test; sync-xhr https://other.test'", "ok false"),
    ] {
        eval(&mut page, &format!("ask('{src}', {allow})"));
        wait_for(&mut page, "answer", expected);
    }
}

#[test]
fn a_message_arrives_before_the_document_that_replaces_its_sender_s() {
    let mut mock = MockTransport::default();
    for (address, body) in [(HOME, "<script>var log = []; onmessage = e => log.push(e.data + b.contentWindow.location.pathname)</script><iframe id=a></iframe><iframe id=b src=/first></iframe>"),
        ("https://home.test/first", ""), ("https://home.test/second", ""), ("https://home.test/teller", "<script>parent.postMessage('told', '*')</script>")] {
        mock.insert("GET", &Url::parse(address).unwrap(), response(200, body, &[]));
    }
    let mock = Arc::new(mock);
    struct Shared(Arc<MockTransport>);
    impl NetTransport for Shared {
        fn round_trip(&self, request: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> { self.0.round_trip(request, limits) }
    }
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), Shared(mock.clone()));
    page.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    // Both answers are there when the page takes its next turn, the teller's first.
    for (frame, path) in [("a", "/teller"), ("b", "/second")] {
        let before = mock.requests().len();
        eval(&mut page, &format!("{frame}.src = '{path}'; 0"));
        let until = Instant::now() + WAIT;
        while mock.requests().len() == before {
            assert!(Instant::now() < until, "{path} was not asked for");
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    wait_for(&mut page, "log.join()", "told/first");
}

#[test]
fn every_event_has_its_handler_attribute() {
    let mut page = page_with("<body><p id=p>x</p><svg id=s></svg><video id=v onpause=\"log.push('pause')\"></video><script>var log = []</script>", &[]);
    // Each interface has functions of its own.
    assert_eq!(eval(&mut page, "new Set([HTMLElement, SVGElement, MathMLElement, Document].flatMap(c => { const d = Object.getOwnPropertyDescriptor(c.prototype, 'oncancel'); return [d.get, d.set] })).size"), "8");
    assert_eq!(eval(&mut page, "{
        for (const [target, type] of [[p, 'dblclick'], [p, 'invalid'], [s, 'keypress'], [document, 'contextmenu'], [window, 'cancel'], [v, 'play']]) {
            target['on' + type] = e => log.push(e.type);
            target.dispatchEvent(new Event(type));
            target['on' + type] = null;
            target.dispatchEvent(new Event(type));
        }
        v.dispatchEvent(new Event('pause'));
        document.body.onmessageerror = () => log.push('window');
        dispatchEvent(new Event('messageerror'));
        log.join() + ['oncancel', 'onplay'].some(k => k in EventTarget.prototype || k in document.createTextNode('')) + p.oncancel }"),
        "dblclick,invalid,keypress,contextmenu,cancel,play,pause,windowfalsenull");
}
