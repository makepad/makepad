//! Web IDL conformance: pair iterators, `[PutForwards]`, receiver checks and
//! `popstate` on a script fragment navigation.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

const URL: &str = "https://app.example/";

fn page() -> PageSession {
    let mut mock = MockTransport::default();
    let mut response = RawHttpResponse::new(200, b"<!doctype html><body style='margin:0'><div style='height:2000px'></div></body>".to_vec());
    response.headers = vec![("content-type".into(), "text/html".into())];
    mock.insert("GET", &Url::parse(URL).unwrap(), response);
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), mock);
    page.handle_command(PageCommand::Navigate { url: URL.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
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

#[test]
fn pair_iterators_have_one_prototype_per_interface_and_for_each_is_live() {
    let mut p = page();
    let got = eval(&mut p, r#"
        const params = new URLSearchParams('a=1&b=2&c=3');
        const proto = Object.getPrototypeOf(params.entries());
        const other = new Headers().entries();
        const log = [proto === Object.getPrototypeOf(params.keys()), String(params.values()),
            proto === Object.getPrototypeOf(other)];
        try { proto.next.call(other); log.push('accepted') } catch (e) { log.push(e.name) }
        params.forEach(v => { log.push(v); params.delete('b'); if (v === '1') params.append('d', '4'); });
        log.join();
    "#);
    assert_eq!(got, "true,[object URLSearchParams Iterator],false,TypeError,1,3,4");
}

#[test]
fn live_header_and_form_iterators_observe_edits_between_steps() {
    let mut p = page();
    let got = eval(&mut p, r#"
        const headers = new Headers([['X-B','2'], ['x-a','one'], ['X-A','two'],
            ['Set-Cookie','a=1'], ['set-cookie','b=2']]);
        const log = [];
        const it = headers.entries();
        log.push(it.next().value.join('='));
        headers.append('X-A','three');
        log.push(it.next().value.join('='), it.next().value.join('='));
        headers.delete('X-B');
        headers.set('x-c','last');
        log.push(it.next().value.join('='), it.next().done);
        headers.set('x-d','later');
        log.push(it.next().value.join('='));
        headers.delete('set-cookie');
        headers.forEach((v, k, obj) => {
            if (obj !== headers) throw new Error('receiver');
            log.push(k + '=' + v);
            if (k === 'x-a') {
                headers.set('X-C','replaced');
                headers.append('x-z','tail');
            }
        });
        const data = new FormData();
        const file = new File(['abc'], 'blob.txt');
        data.append('first', 'x');
        data.append('remove', 'y');
        data.append('piece', file);
        data.forEach((v, k, obj) => {
            if (k === 'first') { obj.delete('remove'); obj.append('piece', 'extra'); }
            log.push(v === file ? v.name : v);
        });
        log.push([...data][1][1] === file, data.getAll('piece')[0] === file);
        log.join('|')
    "#);
    assert_eq!(got, "set-cookie=a=1|set-cookie=b=2|x-a=one, two, three|x-c=last|true|x-d=later|x-a=one, two, three|x-c=replaced|x-d=later|x-z=tail|x|blob.txt|extra|true|true");
}

#[test]
fn put_forwards_setters_go_through_the_getter() {
    let mut p = page();
    let got = eval(&mut p, r#"
        const el = document.createElement('a');
        el.relList = 'noopener';
        el.classList = 'x y';
        el.style = 'color: green';
        const log = [el.rel, el.className, el.style.color];
        const target = {cssText: ''};
        const set = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'style').set;
        Object.defineProperty(el, 'style', {get: () => target, set});
        el.style = 'color: red';
        log.push(target.cssText, 'style' in SVGElement.prototype);
        const body = Object.getOwnPropertyDescriptor(Document.prototype, 'body').set;
        for (const receiver of [el, {}]) {
            try { body.call(receiver); log.push('accepted') } catch (e) { log.push(e.name) }
        }
        const enter = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'onmouseenter').set;
        enter.call({}, () => {});
        const handler = () => {};
        const div = document.createElement('div');
        enter.call(div, handler);
        log.push(div.onmouseenter === handler);
        const event = Object.getOwnPropertyDescriptor(window, 'event') || Object.getOwnPropertyDescriptor(Window.prototype, 'event');
        try { event.set.call({}, 1); log.push('accepted') } catch (e) { log.push(e.name) }
        log.join();
    "#);
    assert_eq!(got, "noopener,x y,green,color: red,true,TypeError,TypeError,true,TypeError");
}

#[test]
fn a_script_fragment_navigation_fires_popstate_at_once() {
    let mut p = page();
    let got = eval(&mut p, r#"
        const log = [];
        onpopstate = e => log.push('popstate:' + e.state);
        onhashchange = () => log.push('hashchange');
        location.hash = 'target';
        log.join();
    "#);
    assert_eq!(got, "popstate:null");
}

#[test]
fn live_collection_traps_agree_on_indices_names_and_ordinary_properties() {
    let mut p = page();
    let got = eval(&mut p, r#"
        const root = document.createElement('section');
        root.innerHTML = '<i id="item"></i><b id="dup"></b><i name="dup"></i><em id="01"></em>';
        const list = root.children, desc = key => Object.getOwnPropertyDescriptor(list, key);
        const log = [typeof list.item, list.namedItem('item') === list[0], list.dup === list[1],
            list['01'] === list[3], 'dup' in list, desc('dup').enumerable, desc('0').enumerable,
            desc('0').writable, Reflect.deleteProperty(list, 'dup'), Reflect.deleteProperty(list, '9'),
            Reflect.set(list, 'dup', 1), Reflect.defineProperty(list, '9', {value: 1})];
        const sym = Symbol();
        list.extra = 3;
        list[sym] = 4;
        log.push(desc('extra').value, list[sym], Reflect.ownKeys(list).map(String).join('/'));
        root.removeChild(list[1]);
        log.push(list.dup === list[1], list.length, list[3] === undefined);
        log.join();
    "#);
    assert_eq!(got, "function,true,true,true,true,false,true,false,false,true,false,false,3,4,0/1/2/3/dup/01/extra/Symbol(),true,3,true");
}

#[test]
fn document_all_and_token_lists_track_live_membership_and_order() {
    let mut p = page();
    let got = eval(&mut p, r#"
        document.body.innerHTML = '<p id="one" class="a b a c"></p><input name="one"><i name="ignored"></i>';
        const all = document.all, matches = all.one, first = matches[0], tokens = first.classList;
        const log = [matches.length, all('one')[1] === matches[1], 'ignored' in all,
            tokens.length, tokens[1], 3 in tokens, Object.getOwnPropertyDescriptor(tokens, '0').writable,
            Reflect.defineProperty(tokens, '1', {value: 'z'}), Reflect.deleteProperty(tokens, '2')];
        matches[1].remove();
        tokens.replace('c', 'a');
        tokens.add('d', 'd');
        log.push(matches.length, all.one === first, tokens.value, tokens.item(3) === null);
        const group = document.getElementsByClassName('b d');
        log.push(group.length);
        first.className = 'b\ta\fd b';
        log.push(group.length, tokens[2], tokens.length);
        tokens.remove('b');
        log.push(group.length);
        log.join();
    "#);
    assert_eq!(got, "2,true,false,3,b,false,false,false,false,1,true,a b d,true,1,1,d,3,0");
}

#[test]
fn named_attributes_preserve_identity_order_and_namespace_shadowing() {
    let mut p = page();
    let got = eval(&mut p, r#"
        const ns = 'http://www.w3.org/2000/xmlns/';
        const el = document.createElement('div'), child = document.createElement('span');
        el.append(child);
        el.setAttribute('title', 'v');
        el.setAttributeNS(ns, 'xmlns:p', 'urn:sample');
        child.setAttributeNS('urn:sample', 'p:a', 'first');
        const attrs = child.attributes, attr = attrs['p:a'];
        const log = [attrs.length, attrs[0] === attr, attr.lookupNamespaceURI('p'), child.lookupPrefix('urn:sample'),
            Object.getOwnPropertyDescriptor(attrs, 'p:a').enumerable, Object.getOwnPropertyDescriptor(attrs, '0').writable];
        child.setAttributeNS('urn:sample', 'p:a', 'next');
        child.setAttribute('data-b', 'plain');
        log.push(attr.value, child.getAttributeNames().join('/'), child.isEqualNode(child.cloneNode()));
        child.removeAttributeNS('urn:sample', 'a');
        log.push(attr.ownerElement === null, attr.value, attrs.length, attrs[0].name, 'p:a' in attrs);
        child.setAttributeNS(ns, 'xmlns:p', '');
        log.push(child.lookupNamespaceURI('p') === null);
        child.removeAttribute('xmlns:p');
        log.push(child.lookupNamespaceURI('p'));
        log.join();
    "#);
    assert_eq!(got, "1,true,urn:sample,p,false,false,next,p:a/data-b,true,true,next,1,data-b,false,true,urn:sample");
}

#[test]
fn legacy_event_init_converts_in_order_and_does_not_reset_a_dispatching_event() {
    let mut p = page();
    let got = eval(&mut p, r#"
        const log = [];
        const value = n => ({valueOf() { log.push(n); return n; }});
        const mouse = new MouseEvent("old", {composed:true});
        mouse.initMouseEvent("probe", true, true, window, value(1), value(2), value(3), value(4), value(5),
            true, false, false, true, value(6), document.body);
        document.body.addEventListener("probe", e => {
            e.preventDefault();
            e.initMouseEvent("ignored", false, false, null, value(7));
            log.push(e.type, e.detail, e.screenX, e.screenY, e.clientX, e.clientY, e.button,
                e.ctrlKey, e.altKey, e.shiftKey, e.metaKey, e.relatedTarget === document.body,
                e.defaultPrevented, e.target === document.body);
        });
        document.body.dispatchEvent(mouse);
        mouse.initEvent("reset");
        log.push(mouse.type, mouse.target === null, mouse.defaultPrevented, mouse.composed);
        const key = document.createEvent("KeyboardEvent");
        key.initKeyboardEvent("key", false, false, undefined, "a", -1, false, true, true, false);
        log.push(key.view === null, key.key, key.location, key.ctrlKey, key.altKey, key.shiftKey, key.metaKey);
        const ui = document.createEvent("UIEvents");
        ui.initUIEvent("x", false, true, window, -3);
        log.push(ui.view === window, ui.detail, ui.cancelable);
        log.join(",");
    "#);
    assert_eq!(got, concat!("1,2,3,4,5,6,7,probe,1,2,3,4,5,6,true,false,false,true,true,true,true,",
        "reset,true,false,true,true,a,4294967295,false,true,true,false,true,-3,true"));
}

#[test]
fn event_handler_properties_keep_prefixed_spelling_and_receiver_rules() {
    let mut p = page();
    let got = eval(&mut p, r#"
        const log = [], node = document.body;
        const listener = e => log.push(e.type);
        node.onwebkitanimationstart = listener;
        log.push(node.onwebkitanimationstart === listener);
        node.dispatchEvent(new Event("webkitAnimationStart"));
        node.onwebkitanimationstart = null;
        node.dispatchEvent(new Event("webkitAnimationStart"));
        const descriptor = name => Object.getOwnPropertyDescriptor(HTMLElement.prototype, name);
        try { descriptor("onclick").get.call({}); } catch (e) { log.push(e.name); }
        log.push(descriptor("onmouseenter").get.call({}) === undefined);
        const xhr = new XMLHttpRequest();
        xhr.onprogress = listener;
        xhr.onreadystatechange = listener;
        xhr.dispatchEvent(new Event("progress"));
        xhr.dispatchEvent(new Event("readystatechange"));
        log.join(",");
    "#);
    assert_eq!(got, "true,webkitAnimationStart,TypeError,true,progress,readystatechange");
}
