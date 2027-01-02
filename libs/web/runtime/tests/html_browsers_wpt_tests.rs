#![forbid(unsafe_code)]
//! `html/browsers/` behaviour: history, location, child browsing contexts and origins.

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);
const HOME: &str = "https://home.test/";

fn route(mock: &mut MockTransport, address: &str, body: &str) {
    let mut res = RawHttpResponse::new(200, body.as_bytes());
    res.headers.push(("Content-Type".into(), "text/html".into()));
    mock.insert("GET", &Url::parse(address).unwrap(), res);
}

fn open(mock: MockTransport) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), mock);
    page.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    let value = page.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "eval threw {value} in {source}");
            Some(value)
        }
        _ => None,
    });
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    value.expect("eval result")
}

/// Frame documents load after the page's own load, so wait for what `source` should say.
fn wait_for(page: &mut PageSession, source: &str, expected: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        let value = eval(page, source);
        if value == expected { return; }
        assert!(Instant::now() < deadline, "{source}: {value:?}, expected {expected:?}");
        page.poll(&mut FixedTextMeasurer);
        std::thread::yield_now();
    }
}

fn page_with(body: &str, routes: &[(&str, &str)]) -> PageSession {
    let mut mock = MockTransport::default();
    route(&mut mock, HOME, body);
    for (path, body) in routes {
        route(&mut mock, path, body);
    }
    open(mock)
}

#[test]
fn navigation_from_element_load_yields_to_posted_messages() {
    let mut page = page_with(r#"<body><script>
        const sequence = [], child = document.createElement('iframe');
        onmessage = e => sequence.push(e.data);
        child.onload = () => {
            sequence.push('load');
            if (sequence.length === 1) {
                postMessage('message', '*');
                child.removeAttribute('srcdoc');
            }
        };
        child.srcdoc = 'first';
        document.body.append(child);
    </script>"#, &[]);
    wait_for(&mut page, "sequence.join(',')", "load,message,load");
}

#[test]
fn origin_interface() {
    let mut page = page_with("<a id=a href='/x'>x</a><iframe id=f src='https://other.test/'></iframe>",
        &[("https://other.test/", "o")]);
    assert_eq!(eval(&mut page, "[Origin.from('https://sub.site.example:123/p').opaque, \
        Origin.from('data:text/plain,x').opaque, new Origin().opaque, Origin.from(new URL('about:blank')).opaque].join()"),
        "false,true,true,true");
    assert_eq!(eval(&mut page, "var a=Origin.from('https://a.a.example'), b=Origin.from('https://b.a.example'); \
        var o=new Origin(); [a.isSameOrigin(b), a.isSameSite(b), o.isSameOrigin(o), o.isSameOrigin(new Origin()), \
        Origin.from(o).isSameOrigin(o), a.isSameSite(Origin.from('http://a.example'))].join()"),
        "false,true,true,false,true,false");
    assert_eq!(eval(&mut page, "var home=Origin.from('https://home.test'); \
        [window, location, document.getElementById('a'), Origin.from(window)].slice(0,1).concat([document.getElementById('a'), \
        Origin.from(window)]).every(v => Origin.from(v).isSameOrigin(home))"), "true");
    assert_eq!(eval(&mut page, "[undefined, 1, {}, '', 'nope', location, document.body, \
        document.getElementById('f').contentWindow, new MessageEvent('message', {origin: 'https://home.test'})]\
        .map(v => { try { Origin.from(v); return 'ok' } catch (e) { return e.name } }).join()"),
        ["TypeError"; 9].join(","));
    eval(&mut page, "var got; onmessage = e => got = Origin.from(e).isSameOrigin(Origin.from(location.origin)); \
        postMessage('x', '*')");
    wait_for(&mut page, "got", "true");
}

#[test]
fn cross_origin_window_and_location() {
    let mut page = page_with("<iframe id=f src='https://other.test/'></iframe>", &[("https://other.test/", "o")]);
    eval(&mut page, "var w=document.getElementById('f').contentWindow");
    wait_for(&mut page, "try { w.document; 'same' } catch (e) { e.name }", "SecurityError");
    assert_eq!(eval(&mut page, "[w, w.location].map(o => [Reflect.setPrototypeOf(o, {}), Reflect.setPrototypeOf(o, null)].join()).join()"),
        "false,true,false,true");
    assert_eq!(eval(&mut page, "[w, w.location].map(o => { try { Object.setPrototypeOf(o, {}) } catch (e) { return e.name } }).join()"),
        "TypeError,TypeError");
    assert_eq!(eval(&mut page, "var d=Object.getOwnPropertyDescriptor(w,'top'); \
        [typeof d.get, d.set, d.enumerable, d.configurable, d.get.call(w)===window].join()"), "function,,false,true,true");
    assert_eq!(eval(&mut page, "var m=Object.getOwnPropertyDescriptor(w,'close'), t=Object.getOwnPropertyDescriptor(w,'then'); \
        var l=Object.getOwnPropertyDescriptor(w,'location'); \
        [typeof m.value, m.writable, 'value' in t, t.value, typeof l.get, typeof l.set, w.opener].join()"),
        "function,false,true,,function,function,");
}

#[test]
fn location_navigation_in_a_frame() {
    let mut page = page_with(
        "<iframe id=f src='/dir/a'></iframe>",
        &[("https://home.test/dir/a", "a"), ("https://home.test/b", "<script>var from=document.referrer</script>b")],
    );
    wait_for(&mut page, "document.getElementById('f').contentDocument.body.textContent", "a");
    eval(&mut page, "var f=document.getElementById('f'), log=[]; \
        onpopstate=()=>log.push('top'); \
        f.contentWindow.onpopstate=e=>log.push('pop '+e.state); \
        f.contentWindow.onhashchange=e=>log.push('hash '+new URL(e.oldURL).hash+'>'+new URL(e.newURL).hash)");
    eval(&mut page, "f.contentWindow.location.hash='one'; log.push('sync')");
    wait_for(&mut page, "log.join()", "pop null,sync,hash >#one");
    eval(&mut page, "f.contentWindow.location.hash='one'");
    assert_eq!(eval(&mut page, "log.length"), "3");

    // A `javascript:` URL that yields a string replaces the document, `?` and `#` included.
    eval(&mut page, "f.contentWindow.location.href=\"javascript:'made?#'\"");
    wait_for(&mut page, "f.contentDocument.body.textContent", "made?#");
    eval(&mut page, "f.contentWindow.location.href='javascript:void(window.ran=1)'");
    wait_for(&mut page, "f.contentDocument.body.textContent+f.contentWindow.ran", "made?#1");

    // Relative to the caller's document, not the frame's, and referred by it.
    eval(&mut page, "f.contentWindow.location='b'");
    wait_for(&mut page, "f.contentWindow.location.href+' '+f.contentWindow.from", "https://home.test/b https://home.test/");
    assert_eq!(eval(&mut page, "try { f.contentWindow.location.href='http://:' } catch (e) { e.name }"), "SyntaxError");

    eval(&mut page, "f.contentWindow.location='about:srcdoc'");
    wait_for(&mut page, "f.contentDocument", "null");
}

#[test]
fn location_ancestor_origins() {
    let mut page = page_with(
        "<iframe id=f src='https://other.test/'></iframe><iframe id=h referrerpolicy=no-referrer></iframe><iframe id=s></iframe>",
        &[("https://other.test/", "o")],
    );
    eval(&mut page, "var f=document.getElementById('s'), l=f.contentWindow.location");
    assert_eq!(eval(&mut page, "[location.ancestorOrigins.length, Array.from(l.ancestorOrigins), \
        l.ancestorOrigins===l.ancestorOrigins, l.ancestorOrigins.contains(origin)].join()"),
        "0,https://home.test,true,true");
    assert_eq!(eval(&mut page, "document.getElementById('h').contentWindow.location.ancestorOrigins[0]"), "null");
    assert_eq!(eval(&mut page, "var before=l.ancestorOrigins; f.remove(); \
        [l.ancestorOrigins.length, l.ancestorOrigins!==before].join()"), "0,true");
}

#[test]
fn compiled_event_handler_uses_its_own_document_as_the_entry_base() {
    let mut page = page_with("<iframe src='/dir/start'></iframe>", &[
        ("https://home.test/dir/start", r#"<button onclick="window.open('next', 'child')">next</button>"#),
        ("https://home.test/dir/next", "<title>relative</title>"),
    ]);
    page.set_hosted_popups(true);
    eval(&mut page, "frames[0].document.querySelector('button').click()");
    assert_eq!(eval(&mut page, "window.open('', 'child').document.title"), "relative");
}

#[test]
fn window_open_hosts_a_popup() {
    let mut mock = MockTransport::default();
    route(&mut mock, HOME, "");
    route(&mut mock, "https://other.test/", "<script>opener.postMessage(origin+' '+\
        (()=>{try{opener.document}catch(e){return e.name}})(), '*'); onmessage = () => close()</script>");
    route(&mut mock, "https://home.test/child", "<title>C</title><script>\
        opener.postMessage('from '+name+' '+(window===top)+' '+(parent===window), '*'); \
        onmessage = e => opener.got.push('echo '+e.data+' '+(e.source===opener))</script>");
    let mut page = open(mock);
    page.set_hosted_popups(true);
    eval(&mut page, "var got=[]; onmessage = e => got.push(e.data+' '+(e.source===w)); var w=window.open()");
    assert_eq!(eval(&mut page, "[w!==window, w.opener===window, w.closed, w.location.href, \
        w.document.body.childNodes.length, w.top===w, w.parent===w, w.frameElement, frames.length].join()"),
        "true,true,false,about:blank,0,true,true,,0");
    assert_eq!(eval(&mut page, "w.document.body.textContent='hi'; w.x=1; [w.document.body.textContent, w.x].join()"), "hi,1");
    eval(&mut page, "w.close()");
    assert_eq!(eval(&mut page, "[w.closed, w.opener].join()"), "true,");

    eval(&mut page, "w=window.open('/child','kid')");
    wait_for(&mut page, "got.join()", "from kid true true true");
    eval(&mut page, "w.postMessage('ping','*')");
    wait_for(&mut page, "got.length+' '+got[1]", "2 echo ping true");
    assert_eq!(eval(&mut page, "[window.open('', 'kid')===w, w.document.title, w.history.length].join()"), "true,C,1");
    eval(&mut page, "w.opener=null");
    assert_eq!(eval(&mut page, "w.opener"), "null");
    eval(&mut page, "var h=w.history; w.close()");
    assert_eq!(eval(&mut page, "[w.closed, (()=>{try{h.length}catch(e){return e.name}})()].join()"), "true,SecurityError");

    // Cross-origin: only the `WindowProxy` members, and it may close itself.
    eval(&mut page, "got=[]; w=window.open('https://other.test/')");
    wait_for(&mut page, "got.join()", "https://other.test SecurityError true");
    assert_eq!(eval(&mut page, "[(()=>{try{w.document}catch(e){return e.name}})(), w.opener===window, w.closed].join()"),
        "SecurityError,true,false");
    eval(&mut page, "w.postMessage('bye','*')");
    wait_for(&mut page, "w.closed", "true");
}

#[test]
fn window_open_goes_to_the_browser_unless_popups_are_hosted() {
    let mut page = page_with("", &[]);
    for source in ["window.open('/a')", "window.open()", "window.open('/a','_blank','noopener')"] {
        let command = PageCommand::EvalJs { id: 1, source: format!("String({source})") };
        let events = page.handle_command(command, &mut FixedTextMeasurer);
        assert!(events.iter().any(|e| matches!(e, RuntimeEvent::OpenUrl { new_tab: true, .. })), "{source}");
        assert!(events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::EvalResult { value, .. }) if value == "null")), "{source}");
    }
}

#[test]
fn a_hosted_noopener_window_runs_without_an_opener() {
    let child = "<script>var c=new BroadcastChannel('c'), seen=[String(opener), name, document.referrer];\
        onload=()=>seen.push('load'); onpageshow=e=>{seen.push('show '+e.persisted); c.postMessage(seen.join())};\
        onpagehide=e=>c.postMessage('hide '+e.persisted); onunload=()=>{c.postMessage('unload'); location.href='/never'};\
        c.onmessage=e=>{if(e.data==='go') location.href='/next'}</script>";
    let mut page = page_with("", &[("https://home.test/child", child),
        ("https://home.test/next", "<script>new BroadcastChannel('c').postMessage('next')</script>")]);
    page.set_hosted_popups(true);
    eval(&mut page, "var got=[], c=new BroadcastChannel('c'); c.onmessage=e=>got.push(e.data)");
    assert_eq!(eval(&mut page, "String(window.open('/child','kid','noreferrer'))"), "null");
    wait_for(&mut page, "got.join()", "null,kid,,load,show false");
    assert_eq!(eval(&mut page, "var made=window.open('','other'); [String(window.open('','other','noopener')), \
        window.open('','other')===made].join()"), "null,true");
    eval(&mut page, "got=[]; c.postMessage('go')");
    wait_for(&mut page, "got.join()", "hide false,unload,next");
}

#[test]
fn location_setters_and_unforgeable_members() {
    let mut page = page_with("", &[]);
    assert_eq!(eval(&mut page, "['+x', '', 'ht tp', '1a'].map(v => { try { location.protocol=v; return 'ok' } \
        catch (e) { return e.name } }).concat((()=>{try{location.href='http://:'}catch(e){return e.name}})()).join()"),
        ["SyntaxError"; 5].join(","));
    assert_eq!(eval(&mut page, "location.protocol='data'; location.protocol"), "https:");
    assert_eq!(eval(&mut page, "var d=k=>Object.getOwnPropertyDescriptor(location,k); \
        [d('toString').enumerable, d('toString').configurable, d('valueOf').value===Object.prototype.valueOf, \
        d(Symbol.toPrimitive).value, 'toString' in Location.prototype && Location.prototype.hasOwnProperty('toString'), \
        String(location)].join()"), "true,false,true,,false,https://home.test/");
    eval(&mut page, "var kept=1; location.hash='a'");
    eval(&mut page, "location.href=location.href");
    assert_eq!(eval(&mut page, "[kept, location.href].join()"), "1,https://home.test/#a");
    assert_eq!(eval(&mut page, "var r=[history.scrollRestoration]; history.scrollRestoration='nope'; \
        r.push(history.scrollRestoration); history.scrollRestoration='manual'; r.concat(history.scrollRestoration).join()"),
        "auto,auto,manual");
}

#[test]
fn frames_share_the_session_history() {
    let mut page = page_with("<iframe id=f src='/a'></iframe>", &[("https://home.test/a", "a"), ("https://home.test/b", "b")]);
    wait_for(&mut page, "document.getElementById('f').contentDocument.body.textContent", "a");
    eval(&mut page, "var f=document.getElementById('f'), w=f.contentWindow, log=[], n=history.length; \
        onpopstate=()=>log.push('top'); w.onpopstate=e=>log.push('pop '+JSON.stringify(e.state)); \
        w.onhashchange=e=>log.push('hash '+new URL(e.newURL).hash)");
    eval(&mut page, "w.location.hash='x'");
    eval(&mut page, "w.history.pushState({p:1}, '', '#y')");
    assert_eq!(eval(&mut page, "[history.length-n, w.location.hash, location.hash, w.history.state.p].join()"), "2,#y,,1");
    eval(&mut page, "log=[]; history.back()");
    wait_for(&mut page, "[w.location.hash, log.join()].join()", "#x,pop null,hash #x");
    eval(&mut page, "log=[]; history.go(-1)");
    wait_for(&mut page, "[w.location.hash, log.join()].join()", ",pop null,hash ");
    eval(&mut page, "history.go(2)");
    wait_for(&mut page, "[w.location.hash, w.history.state && w.history.state.p].join()", "#y,1");

    eval(&mut page, "w.location='/b'");
    wait_for(&mut page, "f.contentDocument.body.textContent", "b");
    assert_eq!(eval(&mut page, "history.length-n"), "3");
    eval(&mut page, "history.back()");
    wait_for(&mut page, "f.contentDocument.body.textContent", "a");
    assert_eq!(eval(&mut page, "history.length-n"), "3");
}

#[test]
fn a_frame_follows_meta_refresh() {
    let mut page = page_with("<iframe id=f src='/r'></iframe>",
        &[("https://home.test/r", "<meta http-equiv=refresh content='0;url=/next'>r"), ("https://home.test/next", "next")]);
    wait_for(&mut page, "var d=document.getElementById('f').contentDocument; d && d.body ? d.body.textContent : ''", "next");
}

#[test]
fn page_lexicals_stay_visible_to_calls_from_a_cross_origin_frame() {
    let mut page = page_with("<script>const outer='s'; let calls=0; onmessage = e => calls++</script>\
        <iframe id=f src='https://other.test/'></iframe>",
        &[("https://other.test/", "<script>const own='o'; onmessage=e=>parent.postMessage(own,'*'); parent.postMessage('up','*')</script>")]);
    wait_for(&mut page, "String(calls)", "1");
    eval(&mut page, "var seen=[]; onmessage=async e=>{ await new Promise(r=>setTimeout(r)); seen.push(outer+e.data) }; \
        document.getElementById('f').contentWindow.postMessage('x','*')");
    wait_for(&mut page, "seen.join()", "so");
}

#[test]
fn window_open_features_size_the_popup_and_hide_its_bars() {
    let mut page = page_with("", &[]);
    page.set_hosted_popups(true);
    let read = "var see=f=>{var w=window.open('','_blank',f); return [w.innerWidth, w.innerHeight, w.screenX, w.screenY, w.menubar.visible]}; ";
    assert_eq!(eval(&mut page, &format!("{read}see('width=405.5,height=+201px,left=105,screeny=7')")), "405,201,105,7,false");
    assert_eq!(eval(&mut page, "[see('').slice(0,4).join()===see('width=L4').slice(0,4).join(), see('noopener=0,popup=0,width=200')[4], \
        see(' innerwidth = 210 ')[0], locationbar.visible, String(locationbar), locationbar!==menubar].join()"),
        "true,true,210,true,[object BarProp],true");
}

#[test]
fn close_is_seen_at_once_and_unloads_in_a_task_of_its_own() {
    let mut page = page_with("", &[]);
    page.set_hosted_popups(true);
    eval(&mut page, "var log=[], w=window.open('','n'); w.onpagehide=()=>log.push('hide '+w.closed+' '+(w.opener===window)); \
        w.onunload=e=>log.push('unload '+(e.target===w.document)); w.close(); log.push('now '+w.closed+' '+(w.opener===window)); \
        var again=window.open('','n'); log.push(again!==w)");
    wait_for(&mut page, "log.join()+','+w.opener", "now true true,true,hide true true,unload true,null");
}

#[test]
fn a_frame_navigating_itself_in_beforeunload_is_ignored() {
    let mut page = page_with("<iframe id=f></iframe>",
        &[("https://home.test/a", "a"), ("https://home.test/b", "b")]);
    eval(&mut page, "var w=document.getElementById('f').contentWindow, n=0; \
        w.onbeforeunload=()=>{n++; w.location.href='/b'}; w.location.href='/a'");
    wait_for(&mut page, "[n, document.getElementById('f').contentWindow.location.pathname].join()", "1,/a");
}

#[test]
fn reading_an_indexed_window_does_not_consume_a_pending_blank_navigation() {
    let mut page = page_with("<iframe id=f src='/outer'></iframe>", &[("https://home.test/outer", "outer")]);
    wait_for(&mut page, "f.contentDocument.body.textContent", "outer");
    let immediate = eval(&mut page, "var log=[], w=f.contentWindow, d=w.document; \
        f.onload=()=>log.push('load'); w.onbeforeunload=()=>log.push('before'); \
        w.onpagehide=()=>{d.open();log.push(d.body.textContent)}; \
        d.addEventListener('visibilitychange',()=>log.push('hidden')); w.onunload=()=>log.push('unload'); \
        f.src='about:blank'; [window[0]===w,log.length].join()");
    assert_eq!(immediate, "true,0");
    wait_for(&mut page, "log.join()", "before,outer,hidden,unload,load");
}

#[test]
fn nested_windows_keep_their_own_origins_when_the_parent_navigates() {
    let mut page = page_with("<iframe id=f src='/outer'></iframe>", &[
        ("https://home.test/outer", "<iframe src='/inner'></iframe><iframe src='https://other.test/x'></iframe>"),
        ("https://home.test/inner", "<body>same"), ("https://other.test/x", "<body>other"),
        ("https://home.test/next", "<body>next")]);
    wait_for(&mut page, "f.contentDocument.querySelectorAll('iframe').length", "2");
    eval(&mut page, "var outer = f.contentDocument, before = '', [same,other] = Array.from(outer.querySelectorAll('iframe'), i => i.contentWindow); \
        same.addEventListener('beforeunload', () => { outer.open(); before = !!outer.body }); f.src = '/next'");
    wait_for(&mut page, "f.contentDocument.body.textContent", "next");
    assert_eq!(eval(&mut page, "var denied; try { other.location.href } catch (e) { denied = e.name } \
        [before,same.location.pathname,denied].join()"), "true,/inner,SecurityError");
}

#[test]
fn opening_a_document_deactivates_handlers_without_removing_attributes() {
    let mut page = page_with("<iframe id=f></iframe>", &[]);
    eval(&mut page, "var d=f.contentDocument, div=d.body.appendChild(d.createElement('div')); \
        div.setAttribute('onclick','return 1'); div.setAttribute('oninput','return 2')");
    assert_eq!(eval(&mut page, "typeof div.onclick"), "function");
    assert_eq!(eval(&mut page, "d.open(); [div.getAttribute('onclick'),div.onclick,div.oninput].join()"), "return 1,,");
    assert_eq!(eval(&mut page, "div.setAttribute('onclick','return 3'); div.onclick()"), "3");
}

#[test]
fn a_location_navigation_during_load_replaces_the_entry() {
    let mut page = page_with("<iframe id=f></iframe>", &[
        ("https://home.test/a", "<script>onload=()=>{ location.href='/b' }</script>"), ("https://home.test/b", "b")]);
    eval(&mut page, "var n=history.length, f=document.getElementById('f'); f.src='/a'");
    wait_for(&mut page, "f.contentDocument.body.textContent", "b");
    assert_eq!(eval(&mut page, "history.length-n"), "0");
}

#[test]
fn window_open_self_during_load_pushes_an_entry() {
    let mut page = page_with("<iframe id=f></iframe>", &[
        ("https://home.test/a", "<script>onload=()=>{ open('/b','_self') }</script>"), ("https://home.test/b", "b")]);
    eval(&mut page, "var n=history.length, f=document.getElementById('f'); f.src='/a'");
    wait_for(&mut page, "f.contentDocument.body.textContent", "b");
    assert_eq!(eval(&mut page, "history.length-n"), "1");
}

#[test]
fn reopening_an_initial_blank_frame_in_load_runs_defer_without_a_second_load() {
    let mut page = page_with("<body>", &[("https://home.test/new", "new")]);
    eval(&mut page, r#"var loads = 0, ran = 0, f = document.createElement('iframe');
        f.src = 'about:blank';
        f.onload = () => {
            if (++loads !== 1) return;
            const d = f.contentDocument;
            d.open();
            d.write('<script defer src="data:text/javascript,parent.ran++"></script>');
            d.close();
        };
        document.body.append(f)"#);
    wait_for(&mut page, "[ran, f.contentDocument.readyState].join()", "1,complete");
    assert_eq!(eval(&mut page, "loads"), "1");
    eval(&mut page, "f.src = '/new'");
    wait_for(&mut page, "[loads, f.contentDocument.body.textContent].join()", "2,new");
}

#[test]
fn opening_a_frame_does_not_abort_its_new_blocking_script() {
    let mut page = page_with(r#"<iframe id=f></iframe><script>
        var log = ['start'];
        const d = document.getElementById('f').contentDocument;
        d.open();
        d.write('<script src="/write.js"><\/script>');
        d.close();
        log.push('closed');
        </script>"#, &[("https://home.test/write.js",
            r#"document.write('<script>parent.log.push("nested")<\/script>'); parent.log.push("end")"#)]);
    wait_for(&mut page, "log.join()", "start,closed,nested,end");
}

#[test]
fn detached_frame_needs_an_explicit_open_to_replace_its_old_input() {
    let mut page = page_with("<iframe id=f></iframe>", &[]);
    eval(&mut page, "var d=f.contentDocument; d.body.textContent='old'; f.remove(); d.write('ignored')");
    assert_eq!(eval(&mut page, "d.body.textContent"), "old");
    eval(&mut page, "d.open(); d.write('first'); d.close()");
    assert_eq!(eval(&mut page, "d.body.textContent"), "first");
    eval(&mut page, "d.write('second'); d.close()");
    assert_eq!(eval(&mut page, "d.body.textContent"), "second");
}

#[test]
fn stopped_frame_parser_discards_later_input_and_ignores_new_writes() {
    let mut page = page_with("<iframe id=f src='/child'></iframe>", &[
        ("https://home.test/child", "<p>kept</p><script>window.stop();document.open();parent.stopped=1</script><div>later</div>")]);
    wait_for(&mut page, "window.stopped", "1");
    assert_eq!(eval(&mut page, "var d=document.getElementById('f').contentDocument; d.open(); d.write('new'); \
        [d.querySelector('p')?.textContent,d.querySelector('div')].join()"), "kept,");
}

#[test]
fn xhtml_frame_scripts_observe_only_the_input_parsed_so_far() {
    let mut mock = MockTransport::default();
    route(&mut mock, HOME, "<script>var seen=[]</script><iframe src='/child'></iframe>");
    let mut res = RawHttpResponse::new(200, br#"<html xmlns="http://www.w3.org/1999/xhtml">
        <body><script>parent.seen.push(document.querySelector('p') === null)</script>
        <script xmlns="urn:example" id="inert">parent.seen.push('unexpected')</script>
        <p>after</p><script>
          document.body.append(document.getElementById('inert'));
          parent.seen.push(document.querySelector('p').textContent)
        </script>
        </body></html>"#.as_slice());
    res.headers.push(("Content-Type".into(), "application/xhtml+xml".into()));
    mock.insert("GET", &Url::parse("https://home.test/child").unwrap(), res);
    let mut page = open(mock);
    wait_for(&mut page, "seen.join()", "true,after");
}

#[test]
fn closing_a_popup_does_not_run_its_unfinished_deferred_scripts() {
    let mut page = page_with("", &[
        ("https://home.test/p", "p"), ("https://home.test/cb.js", "opener.ran=1")]);
    page.set_hosted_popups(true);
    eval(&mut page, "var ran=0, w=open('/p'); w.document.open(); w.document.write(\"<script defer src='/cb.js'><\\/script>\")");
    eval(&mut page, "setTimeout(()=>{ w.close(); setTimeout(()=>{ window.done=1 }, 100) }, 500)");
    wait_for(&mut page, "window.done", "1");
    assert_eq!(eval(&mut page, "ran"), "0");
}

#[test]
fn a_src_change_during_load_replaces_the_entry() {
    let mut page = page_with("<iframe id=f></iframe>", &[
        ("https://home.test/a", "<script>onload=()=>{ frameElement.src='/b' }</script>"), ("https://home.test/b", "b")]);
    eval(&mut page, "var n=history.length, f=document.getElementById('f'); f.src='/a'");
    wait_for(&mut page, "f.contentDocument.body.textContent", "b");
    assert_eq!(eval(&mut page, "history.length-n"), "0");
}

#[test]
fn frame_proxy_keys_and_descriptors_follow_the_active_document() {
    let mut page = page_with(
        "<iframe id=f src='/a'></iframe>",
        &[("https://home.test/a", "a"), ("https://other.test/", "b")],
    );
    wait_for(&mut page, "document.getElementById('f').contentDocument.body.textContent", "a");
    assert_eq!(eval(&mut page, r#"
        var f = document.getElementById('f'), w = f.contentWindow, loc = w.location;
        [w, loc].every(obj => {
            const key = 'example';
            Reflect.defineProperty(obj, key, {value: 23, configurable: true, writable: true});
            const desc = Reflect.getOwnPropertyDescriptor(obj, key);
            return desc.value === 23 && desc.configurable && Reflect.ownKeys(obj).includes(key)
                && Reflect.set(obj, key, 42) && obj[key] === 42
                && Reflect.deleteProperty(obj, key) && !Reflect.has(obj, key);
        })
    "#), "true");
    eval(&mut page, "f.src = 'https://other.test/'");
    wait_for(&mut page, "f.contentDocument", "null");
    assert_eq!(eval(&mut page, r#"
        function names(o) { return Reflect.ownKeys(o).filter(k => typeof k === 'string').join(); }
        [f.contentWindow === w, w.location === loc, names(w), names(loc)].join('|')
    "#), "true|true|window,self,location,close,closed,focus,blur,frames,length,top,opener,parent,postMessage,then|href,replace,then");
    assert_eq!(eval(&mut page, r#"
        [w, loc].every(obj => {
            const keys = Reflect.ownKeys(obj);
            return [Symbol.toStringTag, Symbol.hasInstance, Symbol.isConcatSpreadable].every(k =>
                keys.includes(k) && obj[k] === undefined && !Reflect.has(obj, k)
                    && Object.getOwnPropertyDescriptor(obj, k).configurable);
        })
    "#), "true");
}

#[test]
fn timer_delays_convert_to_signed_long_before_clamping() {
    let mut mock = MockTransport::default();
    route(&mut mock, HOME, "<!doctype html><body>");
    let mut page = open(mock);
    eval(&mut page, "var timers = []; setTimeout(() => timers.push('timeout'), 2**32); \
        var id = setInterval(() => { clearInterval(id); timers.push('interval') }, 2**31);");
    wait_for(&mut page, "timers.slice().sort().join()", "interval,timeout");
}

#[test]
fn callback_exceptions_are_reported_on_the_callbacks_window() {
    let mut mock = MockTransport::default();
    route(&mut mock, HOME, "<!doctype html><iframe></iframe><iframe></iframe>");
    let mut page = open(mock);
    eval(&mut page, r#"
        const errors = [];
        for (const [i, w] of [window, frames[0], frames[1]].entries()) {
            w.onerror = (msg, url, line, col, err) => { errors.push(i + ':' + err.message); return true };
        }
        const fail = name => new frames[1].Function("throw new parent.Error('" + name + "')");
        frames[0].queueMicrotask(fail('microtask'));
        frames[0].setTimeout(fail('timer'), 0);
        frames[0].requestAnimationFrame(fail('frame'));
    "#);
    page.advance_time(Duration::from_millis(17), true, &mut FixedTextMeasurer);
    wait_for(&mut page, "errors.slice().sort().join()", "2:frame,2:microtask,2:timer");
}
