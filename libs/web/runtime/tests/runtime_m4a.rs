#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{DisplayItem, FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

fn page(config: RuntimeConfig) -> PageSession {
    PageSession::with_transport(Size::new(800., 600.), config, MockTransport::default())
}
fn load(p: &mut PageSession, base: &str, html: &str) {
    p.handle_command(PageCommand::LoadHtml { base_url: base.into(), html: html.into() }, &mut FixedTextMeasurer);
    tick(p, 0);
}
fn tab(html: &str) -> PageSession {
    let mut p = page(RuntimeConfig::default());
    load(&mut p, "https://page.test/", html);
    p
}
fn tick(p: &mut PageSession, ms: u64) {
    p.advance_time(Duration::from_millis(ms), true, &mut FixedTextMeasurer);
}
fn eval(p: &mut PageSession, source: &str) -> String {
    let events = p.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events
        .into_iter()
        .find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "{source}: {value}");
                Some(value)
            }
            _ => None,
        })
        .expect("missing EvalResult")
}

#[test]
fn css_transition_opacity_color_transform_bezier_and_events() {
    let mut p = tab(r#"<style>#x{opacity:0;background-color:red;width:100px;height:20px;transform:translateX(0px);
        transition:opacity 400ms linear,background-color 400ms linear,transform 400ms cubic-bezier(.25,.1,.25,1),width 400ms steps(4,end)}
        #x.on{opacity:1;background-color:blue;transform:translateX(100px);width:200px}</style><div id=x></div>"#);
    assert!(!p.has_active_animations());
    eval(&mut p,"var x=document.querySelector('#x'),s=getComputedStyle(x),log=[],frame='';for(const k of ['transitionrun','transitionstart','transitionend'])x.addEventListener(k,e=>{if(e.propertyName==='opacity'&&e instanceof TransitionEvent)log.push(e.type+':'+e.elapsedTime)});x.className='on';requestAnimationFrame(()=>frame=s.opacity)");
    assert!(p.has_active_animations() && p.has_pending_raf());
    tick(&mut p, 0);
    assert_eq!(eval(&mut p, "frame"), "0");
    tick(&mut p, 200);
    assert_eq!(eval(&mut p, "[s.opacity,s.backgroundColor,s.width].join('|')"), "0.5|rgb(128, 0, 128)|150px");
    let list = &p.display_list().unwrap().items;
    assert!(list.iter().any(|i| matches!(i,DisplayItem::PushOpacity(v) if *v==0.5)));
    assert!(list.iter().any(|i| matches!(i,DisplayItem::PushTransform(m) if (m[4]-80.24).abs()<0.02)));
    tick(&mut p, 200);
    assert_eq!(
        eval(&mut p, "[s.opacity,s.width,log.join()].join('|')"),
        "1|200px|transitionrun:0,transitionstart:0,transitionend:0.4"
    );
    assert!(!p.has_pending_raf());
}

#[test]
fn transition_delivery_checks_the_current_path_and_legacy_listeners() {
    let mut p = tab(r#"<style>i{opacity:0;transition:opacity 40ms linear}</style>
        <div id=host><i id=item></i></div>"#);
    eval(&mut p, "var log=[],x=document.getElementById('item'),root=document.getElementById('host').attachShadow({mode:'open'});\
        root.innerHTML='<slot></slot>';root.firstChild.addEventListener('transitionrun',e=>{\
        log.push(e.type);Promise.resolve().then(()=>window.addEventListener('transitionstart',e=>log.push(e.type)))},true);\
        x.addEventListener('webkitTransitionEnd',e=>log.push(e.type));getComputedStyle(x).opacity");
    tick(&mut p, 0);
    eval(&mut p, "x.style.opacity=1");
    tick(&mut p, 0);
    tick(&mut p, 60);
    assert_eq!(eval(&mut p, "log.join()"), "transitionrun,transitionstart,webkitTransitionEnd");
}

#[test]
fn css_transition_midflight_retarget_reversing_shortening_and_cancel() {
    let mut p = tab("<style>#x{opacity:0;transition:opacity 1s linear}</style><div id=x>x</div>");
    eval(&mut p,"var x=document.querySelector('#x'),s=getComputedStyle(x),c=[];x.ontransitioncancel=e=>c.push(e.elapsedTime);x.style.opacity=1");
    tick(&mut p, 250);
    assert_eq!(eval(&mut p, "x.style.opacity=0;s.opacity"), "0.25");
    tick(&mut p, 125);
    assert_eq!(eval(&mut p, "s.opacity"), "0.125");
    tick(&mut p, 125);
    assert!(!p.has_active_animations());
    assert_eq!(eval(&mut p, "s.opacity"), "0");
    eval(&mut p, "x.style.opacity=1");
    tick(&mut p, 100);
    eval(&mut p, "x.style.display='none'");
    tick(&mut p, 0);
    assert_eq!(eval(&mut p, "c.join()"), "0.25,0.1");
}

#[test]
fn css_keyframes_multistop_direction_fill_mode_var_and_events() {
    let mut p=tab("<style>@keyframes slide{50%{width:var(--dx)}100%{width:120px}} #x{width:20px;--dx:100px}</style><div id=x></div>");
    eval(&mut p,"var x=document.querySelector('#x'),s=getComputedStyle(x),log=[];for(const k of ['animationstart','animationiteration','animationend'])document.addEventListener(k,e=>log.push([e.animationName,e.type,e.elapsedTime].join(':')));x.style.animation='slide 1s 200ms linear 2 alternate both'");
    assert_eq!(eval(&mut p, "s.width"), "20px");
    tick(&mut p, 450);
    assert_eq!(eval(&mut p, "s.width"), "60px");
    tick(&mut p, 1250);
    assert_eq!(eval(&mut p, "s.width"), "100px");
    tick(&mut p, 500);
    assert_eq!(
        eval(&mut p, "s.width+'|'+log.join()"),
        "20px|slide:animationstart:0,slide:animationiteration:1,slide:animationend:2"
    );
    assert!(!p.has_pending_raf());
}

#[test]
fn css_animation_play_state_pause_resume_and_negative_delay() {
    let mut p = tab("<style>@keyframes fade{from{opacity:0}to{opacity:1}}</style><div id=x></div>");
    eval(
        &mut p,
        "var x=document.querySelector('#x'),s=getComputedStyle(x);x.style.animation='fade 1s infinite linear'",
    );
    tick(&mut p, 250);
    eval(&mut p, "x.style.animationPlayState='paused'");
    tick(&mut p, 500);
    assert!(!p.has_active_animations());
    assert_eq!(eval(&mut p, "s.opacity"), "0.25");
    eval(&mut p, "x.style.animationPlayState='running'");
    tick(&mut p, 250);
    assert_eq!(eval(&mut p, "s.opacity"), "0.5");
    eval(&mut p, "x.style.animation='none'");
    eval(&mut p, "x.style.animation='fade 1s -500ms linear'");
    assert_eq!(eval(&mut p, "s.opacity"), "0.5");
}

#[test]
fn css_transform_matrix_decomposition_mixed_units_and_visibility() {
    let mut p=tab("<style>body{width:600px}#x{width:100px;visibility:hidden;transform:translateX(40px) rotate(0deg);transition: all 1s linear}</style><div id=x>x</div>");
    eval(&mut p,"var x=document.querySelector('#x'),s=getComputedStyle(x);x.setAttribute('style','width:50%;visibility:visible;transform:scale(2)')");
    assert_eq!(eval(&mut p, "s.visibility"), "hidden");
    tick(&mut p, 10);
    assert_eq!(eval(&mut p, "s.visibility"), "visible");
    tick(&mut p, 490);
    assert_eq!(eval(&mut p, "s.width+'|'+s.transform"), "200px|matrix(1.5, 0, 0, 1.5, 20, 0)");
    tick(&mut p, 490);
    assert_eq!(eval(&mut p, "s.visibility"), "visible");
}

#[test]
fn proxy_dataset_zero_lag_same_turn_syntax_error_and_double_hyphen() {
    let mut p = tab("<style>#x[data-open='1']{width:200px}</style><div id=x data--a=one data---a=two></div>");
    p.set_stress_gc(true);
    assert_eq!(
        eval(
            &mut p,
            r#"var x=document.querySelector('#x'),d=x.dataset;d.open='1';
        [d===x.dataset,d instanceof DOMStringMap,Object.prototype.toString.call(d),document.querySelector('[data-open="1"]')===x,
        x.matches('[data-open="1"]'),x.outerHTML.includes('data-open="1"'),x.getBoundingClientRect().width,
        d.A,d['-A'],Object.keys(d).join(),({...d}).open].join('|')"#
        ),
        "true|true|[object DOMStringMap]|true|true|true|200|one|two|A,-A,open|1"
    );
    assert_eq!(eval(&mut p,"var errors=[];for(const f of [()=>d['a-b']='1',()=>Object.defineProperty(d,'-a',{value:1})])try{f()}catch(e){errors.push([e.name,e instanceof DOMException,e instanceof Error].join())};var keys=[];for(const k in d)if(Object.hasOwn(d,k))keys.push(k);delete d.open;[errors.join('|'),keys.join(),'open' in d,x.hasAttribute('data-open')].join('|')"),
        "SyntaxError,true,true|SyntaxError,true,true|A,-A,open|false|false");
    assert_eq!(eval(&mut p,"let key=Symbol('key');Object.defineProperty(d,key,{value:7});Object.defineProperty(d,'',{value:'empty'});[d[key],Object.getOwnPropertyDescriptor(d,key).configurable,x.getAttribute('data-')].join()"),"7,false,empty");
    p.collect_garbage();
    assert_eq!(eval(&mut p, "x.dataset===d"), "true");
}

#[test]
fn m3b_p2_fix_forwards_url_search_hash_and_canvas_font() {
    let mut p = tab("<canvas id=c></canvas>");
    assert_eq!(
        eval(
            &mut p,
            "var u=new URL('https://a.test/p?x=1#h');u.search='?';var a=u.href;u.hash='#';[a,u.href].join('|')"
        ),
        "https://a.test/p?#h|https://a.test/p?#"
    );
    eval(&mut p, "history.replaceState(null,'','/?v=1');location.search='?'");
    tick(&mut p, 0);
    assert!(p.url().ends_with('?'));
    let mut p = tab("<canvas id=c></canvas>");
    assert_eq!(eval(&mut p,"var g=document.querySelector('#c').getContext('2d'),fonts=[],widths=[];for(const f of ['12px/1.4 sans-serif','bold 10pt monospace','1.5em sans-serif','2rem serif']){g.font=f;fonts.push(g.font);widths.push(g.measureText('xxxx').width)};g.font='12px/bad serif';[fonts.join('|'),g.font,widths[2]>widths[0],widths[3]>widths[2]].join('|')"),
        "12px sans-serif|bold 13.333334px monospace|24px sans-serif|32px serif|32px serif|true|true");
}

fn server(run: impl FnOnce(TcpStream) + Send + 'static) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind WebSocket loopback");
    let addr = listener.local_addr().unwrap();
    let task = std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
        run(s);
    });
    (format!("ws://{addr}/socket"), task)
}
fn handshake(s: &mut TcpStream, protocol: &str) -> String {
    let mut head = String::new();
    let mut reader = BufReader::new(&mut *s);
    while !head.ends_with("\r\n\r\n") {
        assert!(reader.read_line(&mut head).unwrap() > 0, "EOF during Upgrade");
    }
    let key = head.lines().find_map(|l| l.strip_prefix("Sec-WebSocket-Key: ")).unwrap();
    let selected = if protocol.is_empty() { String::new() } else { format!("Sec-WebSocket-Protocol: {protocol}\r\n") };
    write!(s,"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n{selected}\r\n",makepad_web_net::ws::accept_key(key)).unwrap();
    head
}
fn read_client(s: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut hdr = [0; 2];
    s.read_exact(&mut hdr).unwrap();
    assert!(hdr[1] & 128 != 0 && hdr[0] & 128 != 0);
    let len = usize::from(hdr[1] & 127);
    assert!(len < 126);
    let mut mask = [0; 4];
    s.read_exact(&mut mask).unwrap();
    let mut payload = vec![0; len];
    s.read_exact(&mut payload).unwrap();
    for (i, b) in payload.iter_mut().enumerate() {
        *b ^= mask[i % 4];
    }
    (hdr[0] & 15, payload)
}
fn send_frame(s: &mut TcpStream, first: u8, data: &[u8]) {
    assert!(data.len() < 126);
    s.write_all(&[first, data.len() as u8]).unwrap();
    s.write_all(data).unwrap();
}
fn listening(mut config: RuntimeConfig, base: &str, html: &str) -> (PageSession, mpsc::Receiver<()>) {
    let (wake, rx) = mpsc::channel();
    config.wake = Some(Arc::new(move || {
        let _ = wake.send(());
    }));
    let mut p = page(config);
    load(&mut p, base, html);
    (p, rx)
}
fn until(p: &mut PageSession, rx: &mpsc::Receiver<()>, condition: &str) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while eval(p, condition) != "true" {
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("WebSocket event wake");
        p.poll(&mut FixedTextMeasurer);
    }
}

#[test]
fn host_listener_snapshots_keep_phase_order_and_observe_removals() {
    let mut p = tab("");
    assert_eq!(eval(&mut p, r#"
        function dispatch(t) {
            const log = [], abort = new AbortController();
            const later = () => log.push('late');
            const first = e => {
                log.push(e.currentTarget === t && e.eventPhase === 2 ? 'first' : 'wrong target');
                abort.abort();
                t.addEventListener('check', later);
                e.preventDefault();
            };
            const last = () => log.push('last');
            t.addEventListener('check', () => log.push('removed'), {signal: abort.signal});
            t.addEventListener('check', last);
            t.addEventListener('check', last, {once: true});
            t.addEventListener('check', first, {capture: true, once: true, passive: true});
            const event = new Event('check', {cancelable: true});
            log.push(t.dispatchEvent(event));
            log.push(t.dispatchEvent(event));
            return log.join();
        }
        [new EventTarget(), new FileReader(), new XMLHttpRequest(), new AbortController().signal,
            document.fonts, new WebSocket('ws://127.0.0.1:1/path')].map(dispatch).join('|')
    "#), ["first,last,late,true,last,late,true"; 4].join("|")
        + "|first,last,true,last,late,true|first,last,true,last,late,true");
}

#[test]
fn socket_and_font_handlers_keep_their_callback_and_option_rules() {
    let mut p = tab("");
    assert_eq!(eval(&mut p, r#"
        const ws = new WebSocket('ws://127.0.0.1:1/path'), fonts = document.fonts, log = [];
        const object = {handleEvent(e) { log.push(e.type); }};
        ws.onmessage = object;
        fonts.onloading = object;
        log.push(ws.onmessage === object, fonts.onloading === null);
        const options = {
            get capture() { log.push('capture'); return false; },
            get once() { log.push('once'); return true; },
            get passive() { log.push('passive'); return false; },
            get signal() { log.push('signal'); }
        };
        ws.addEventListener('message', object, options);
        fonts.addEventListener('loading', object, options);
        ws.addEventListener('message', null, options);
        fonts.addEventListener('loading', null, options);
        ws.dispatchEvent(new Event('message'));
        ws.dispatchEvent(new Event('message'));
        fonts.dispatchEvent(new Event('loading'));
        log.join()
    "#), "true,true,capture,once,passive,signal,capture,once,passive,signal,capture,once,passive,signal,message");
}

#[test]
fn websocket_url_mixed_content_and_subprotocol_validation() {
    let mut p = tab("");
    assert_eq!(eval(&mut p,r#"var err=(url,protocols)=>{try{return new WebSocket(url,protocols).url}catch(e){return e.name}};
        [err('ftp://a.test/p'),err('data:,x'),err('/path#'),err('ws://remote.test'),err('/',['x','x']),
        err('/','a b'),err('http://127.0.0.1:8081/path'),err('https://127.0.0.1:8081/path'),err('ws://127.0.0.1:1/path')].join('|')"#),
        "SyntaxError|SyntaxError|SyntaxError|ws://remote.test/|SyntaxError|SyntaxError|ws://127.0.0.1:8081/path|wss://127.0.0.1:8081/path|ws://127.0.0.1:1/path");
    // Mixed content and a blocked port fail the connection, not the constructor: `error`, then `close`.
    eval(&mut p, "var failed={};for(const u of ['ws://remote.test','ws://127.0.0.1:1/path']){const w=new WebSocket(u);\
        w.onerror=()=>failed[u]=w.readyState;w.onclose=e=>failed[u]+=' '+e.code+' '+e.wasClean}");
    tick(&mut p, 0);
    assert_eq!(eval(&mut p, "Object.keys(failed).sort().map(u=>u+' '+failed[u]).join()"),
        "ws://127.0.0.1:1/path 3 1006 false,ws://remote.test 3 1006 false");
    load(&mut p, "http://127.0.0.1:8081/base/", "");
    assert_eq!(
        eval(
            &mut p,
            "var w=new WebSocket('../socket',['chat']);[w.url,w.CONNECTING,WebSocket.CLOSED,w.binaryType].join()"
        ),
        "ws://127.0.0.1:8081/socket,0,3,blob"
    );
}

#[test]
fn websocket_loopback_handshake_text_binary_echo_and_clean_close() {
    let (url, task) = server(|mut s| {
        let head = handshake(&mut s, "chat");
        assert!(head.starts_with("GET /socket HTTP/1.1\r\n"));
        let host = head.lines().find_map(|s| s.strip_prefix("Host: ")).unwrap();
        assert!(head.contains(&format!("Origin: http://{host}\r\n")));
        assert!(head.contains("Cookie: theme=dark\r\n") && head.contains("Sec-WebSocket-Protocol: chat\r\n"));
        for (opcode, expected) in [(1, "hello 🚀".as_bytes()), (2, &[1, 2, 3, 4][..])] {
            let (op, bytes) = read_client(&mut s);
            assert_eq!((op, bytes.as_slice()), (opcode, expected));
            send_frame(&mut s, 128 | op, &bytes);
        }
        let (op, bytes) = read_client(&mut s);
        assert_eq!(op, 8);
        assert_eq!(&bytes, b"\x03\xe8done");
        send_frame(&mut s, 136, &bytes);
    });
    let base = url.replace("ws:", "http:");
    let (mut p, rx) = listening(Default::default(), &base, "");
    eval(&mut p,"document.cookie='theme=dark; Path=/';var w=new WebSocket('/socket','chat'),data=[],done='';w.binaryType='arraybuffer';w.onopen=()=>{w.send('hello 🚀');w.send(new Uint8Array([1,2,3,4]))};w.onmessage=e=>{data.push([e instanceof MessageEvent,e.origin,e.data instanceof ArrayBuffer?new Uint8Array(e.data).join():e.data].join('/'));if(data.length===2)w.close(1000,'done')};w.onclose=e=>done=[e instanceof CloseEvent,e.wasClean,e.code,e.reason,w.readyState].join()");
    until(&mut p, &rx, "done!==''");
    assert_eq!(
        eval(&mut p, "[w.protocol,done,data.join('|')].join('|')"),
        format!(
            "chat|true,true,1000,done,3|true/{}/hello 🚀|true/{}/1,2,3,4",
            url.trim_end_matches("/socket"),
            url.trim_end_matches("/socket")
        )
    );
    task.join().unwrap();
}

#[test]
fn websocket_fragmentation_and_interleaved_ping_pong() {
    let (url, task) = server(|mut s| {
        handshake(&mut s, "");
        send_frame(&mut s, 1, b"a\xf0");
        send_frame(&mut s, 137, b"hi");
        assert_eq!(read_client(&mut s), (10, b"hi".to_vec()));
        send_frame(&mut s, 0, b"\x9f\x9a");
        send_frame(&mut s, 128, b"\x80b");
        send_frame(&mut s, 136, &[]);
        assert_eq!(read_client(&mut s), (8, vec![]));
    });
    let (mut p, rx) = listening(Default::default(), "https://page.test/", "");
    eval(
        &mut p,
        &format!("var texts=[],w=new WebSocket('{url}');w.addEventListener('message',e=>texts.push(e.data));0"),
    );
    until(&mut p, &rx, "w.readyState===3");
    assert_eq!(eval(&mut p, "texts.join('|')"), "a🚀b");
    task.join().unwrap();
}

#[test]
fn websocket_protocol_errors_limits_and_invalid_states() {
    for (frame, code) in [(vec![129, 128], 1002), (vec![129, 1, 255], 1007), (vec![130, 5], 1009)] {
        let (url, task) = server(move |mut s| {
            handshake(&mut s, "");
            s.write_all(&frame).unwrap();
            assert_eq!(read_client(&mut s), (8, (code as u16).to_be_bytes().to_vec()));
        });
        let config = RuntimeConfig { max_websockets: 1, max_ws_message_bytes: 4, ..Default::default() };
        let (mut p, rx) = listening(config, "https://page.test/", "");
        let script=format!("var w=new WebSocket('{url}'),log=[];w.onerror=()=>log.push('error');w.onclose=e=>log.push(e.code);var errs=[];for(let f of [()=>w.send('a'),()=>w.close(1005),()=>w.close(2000),()=>w.close(1000,'x'.repeat(124)),()=>new WebSocket('{url}')])try{{f()}}catch(e){{errs.push(e.name)}};errs.join()");
        assert_eq!(
            eval(&mut p, &script),
            "InvalidStateError,InvalidAccessError,InvalidAccessError,SyntaxError,SecurityError"
        );
        until(&mut p, &rx, "log.length===2");
        assert_eq!(eval(&mut p, "log.join()"), format!("error,{code}"));
        task.join().unwrap();
    }
}

#[test]
fn websocket_gc_retention_under_stress_and_navigation_teardown() {
    let (release, start) = mpsc::channel();
    let (eof, observed) = mpsc::channel();
    let (url, task) = server(move |mut s| {
        handshake(&mut s, "");
        start.recv_timeout(Duration::from_secs(3)).unwrap();
        send_frame(&mut s, 129, b"retained");
        let mut byte = [0];
        let n = s.read(&mut byte).unwrap();
        eof.send(n).unwrap();
    });
    let (mut p, rx) = listening(Default::default(), "https://page.test/", "");
    p.set_stress_gc(true);
    eval(&mut p, &format!("var seen='';(()=>{{const w=new WebSocket('{url}');w.onmessage=e=>seen=e.data}})();0"));
    p.collect_garbage();
    release.send(()).unwrap();
    until(&mut p, &rx, "seen==='retained'");
    load(&mut p, "https://page.test/next", "<p>next</p>");
    assert_eq!(observed.recv_timeout(Duration::from_millis(500)).unwrap(), 0);
    task.join().unwrap();
}

#[test]
fn adversarial_animation_dos_caps_and_nonfinite_values() {
    let mut p = page(RuntimeConfig { max_animations: 6, ..Default::default() });
    let html=format!("<style>@keyframes sweep{{from{{opacity:.1}}to{{opacity:.9}}}}i{{animation:sweep 1s linear 1e30;transition-duration:999999999s;animation-timing-function:cubic-bezier(2,0,-1,1);animation-timing-function:steps(0)}}</style>{}","<i></i>".repeat(5000));
    load(&mut p, "https://page.test/", &html);
    tick(&mut p, 500);
    assert!(p.has_active_animations());
    assert_eq!(eval(&mut p,"var all=document.querySelectorAll('i'),count=0;for(let i=0;i<all.length;i++){let v=Number(getComputedStyle(all[i]).opacity);if(!Number.isFinite(v))throw Error('nonfinite opacity');if(v<1)count++};[count,getComputedStyle(all[0]).transitionDuration].join()"),"6,1000000000s");
}

#[test]
fn integrated_live_dashboard_anim_dataset_websocket_canvas() {
    let (release, start) = mpsc::channel();
    let (url, task) = server(move |mut s| {
        handshake(&mut s, "");
        send_frame(&mut s, 129, br#"{"state":"alert"}"#);
        start.recv_timeout(Duration::from_secs(3)).unwrap();
        send_frame(&mut s, 136, &[]);
        read_client(&mut s);
    });
    let (mut p, rx) = listening(
        Default::default(),
        "https://page.test/",
        r#"<style>
        @keyframes pulse{from{opacity:1}to{opacity:.5}}#card{background-color:black;transform:translateX(0px);transition:background-color .2s linear,transform .2s linear}
        #card[data-state=alert]{background-color:red;transform:translateX(40px);animation:pulse .2s linear}</style><div id=card>telemetry</div><canvas id=chart></canvas>"#,
    );
    eval(&mut p,&format!("var card=document.querySelector('#card'),g=document.querySelector('#chart').getContext('2d'),matched=false,w=new WebSocket('{url}');w.onmessage=e=>{{card.dataset.state=JSON.parse(e.data).state;matched=card.matches('[data-state=alert]');g.font='bold 10pt/1.2 monospace';g.fillStyle='red';g.fillRect(0,0,2,2);g.fillText('alert',4,15)}};0"));
    until(&mut p, &rx, "matched===true");
    tick(&mut p, 100);
    assert_eq!(
        eval(&mut p, "[getComputedStyle(card).backgroundColor,g.getImageData(0,0,1,1).data.join(),g.font].join('|')"),
        "rgb(128, 0, 0)|255,0,0,255|bold 13.333334px monospace"
    );
    assert!(p.display_list().unwrap().items.iter().any(|i| matches!(i,DisplayItem::PushTransform(m) if m[4]==20.)));
    assert_eq!(p.stats().js_errors, 0);
    release.send(()).unwrap();
    until(&mut p, &rx, "w.readyState===3");
    task.join().unwrap();
}

#[test]
fn websocket_counts_message_bytes_across_more_than_4096_fragments() {
    const BYTES: usize = 4098;
    let (url, task) = server(|mut s| {
        handshake(&mut s, "");
        let mut frames = Vec::new();
        frames.extend_from_slice(&[2, 1, 21]);
        for _ in 2..BYTES { frames.extend_from_slice(&[0, 1, 22]); }
        frames.extend_from_slice(&[128, 1, 23]);
        s.write_all(&frames).unwrap();
        let (op, payload) = read_client(&mut s);
        assert_eq!((op, payload.as_slice()), (8, &b"\x03\xe8"[..]));
        send_frame(&mut s, 136, &payload);
    });
    let config = RuntimeConfig { max_ws_message_bytes: BYTES, ..Default::default() };
    let (mut p, rx) = listening(config, &url.replace("ws:", "http:"), "");
    eval(&mut p, r#"
        var w = new WebSocket('/socket'), log = [];
        w.binaryType = 'arraybuffer';
        w.onmessage = e => {
            const b = new Uint8Array(e.data);
            log.push(b.length, b[0], b[1], b[b.length - 1]);
            try { w.send(new Uint8Array(b.length + 1)); } catch (e) { log.push(e.name, w.bufferedAmount); }
            w.close(1000);
        };
        w.onclose = e => log.push(e.wasClean);
    "#);
    until(&mut p, &rx, "w.readyState === WebSocket.CLOSED");
    assert_eq!(eval(&mut p, "log.join()"), "4098,21,22,23,QuotaExceededError,0,true");
    task.join().unwrap();
}
