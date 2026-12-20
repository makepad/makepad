use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn session(config: RuntimeConfig) -> PageSession {
    PageSession::new(Size::new(640.0, 480.0), config)
}

fn load(page: &mut PageSession, base: &str, html: &str) {
    page.handle_command(PageCommand::LoadHtml { base_url: base.into(), html: html.into() }, &mut FixedTextMeasurer);
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    for event in events {
        if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = event {
            assert!(ok, "evaluation failed: {value}");
            return value;
        }
    }
    panic!("missing evaluation result")
}

#[test]
fn detached_deferred_script_is_pinned_through_load() {
    let mut page = session(RuntimeConfig::default());
    page.set_stress_gc(true);
    let script = "var phases = [document.currentScript.id]; document.currentScript.remove(); queueMicrotask(() => phases.push(document.currentScript === null));";
    let encoded = makepad_base64::base64_encode(script.as_bytes(), &makepad_base64::BASE64_STANDARD);
    let html = format!(
        r#"<body><script defer id="deferred" src="data:text/javascript;base64,{}" onload="phases.push(event.target.id, document.currentScript === null)"></script></body>"#,
        String::from_utf8(encoded).unwrap()
    );
    load(&mut page, "https://page.test/", &html);
    let with_script = page.dom().node_count();
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    assert_eq!(eval(&mut page, "phases.join()"), "deferred,true,deferred,true");
    page.collect_garbage();
    assert_eq!(page.dom().node_count() + 1, with_script, "detached script reclaimed");
    assert_eq!(page.stats().js_errors, 0);
}

#[test]
fn request_animation_frame_cancel_and_next_frame_tick() {
    let mut p = session(RuntimeConfig::default());
    load(&mut p, "https://page.test/", "<body><div id=box>box</div>");
    p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
    eval(
        &mut p,
        r#"var seq=[],box=document.querySelector('#box'),start=performance.now();
        var a=requestAnimationFrame(()=>seq.push('canceled'));
        requestAnimationFrame(t=>{seq.push(t>=start+15);box.style.width='77px';cancelAnimationFrame(b)});
        var b=requestAnimationFrame(()=>seq.push('late'));cancelAnimationFrame(a)"#,
    );
    assert!(p.has_pending_raf());
    p.advance_time(Duration::from_millis(16), false, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "seq.length"), "0");
    p.collect_garbage();
    p.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[seq.join(),box.offsetWidth].join()"), "true,77");
    assert!(!p.has_pending_raf());
}

#[test]
fn url_and_url_search_params_web_api() {
    let mut p = session(RuntimeConfig::default());
    assert_eq!(
        eval(
            &mut p,
            r#"var u=new URL('../b?x=1&y=2#h','https://example.com:8443/dir/a'),params=u.searchParams;
        [u.href,u.origin,u.protocol,u.hostname,u.port,u.pathname,u.search,u.hash,params.get('x')].join('|')"#
        ),
        "https://example.com:8443/b?x=1&y=2#h|https://example.com:8443|https:|example.com|8443|/b|?x=1&y=2|#h|1"
    );
    assert_eq!(
        eval(&mut p, "params.append('a','a b');params.set('x','3');params.delete('y');params.sort();String(u)"),
        "https://example.com:8443/b?a=a+b&x=3#h"
    );
    assert_eq!(
        eval(&mut p, "u.search='?new=two';u.hostname='other.test';[params===u.searchParams,params.get('new'),u.host].join()"),
        "true,two,other.test:8443"
    );
    assert_eq!(eval(&mut p,"u.host='new.test';u.hostname='ignored.test:1';u.username='a/b@c';u.protocol='data:';[u.host,u.username,u.protocol].join()"),"new.test:8443,a%2Fb%40c,https:");
}

#[test]
fn location_and_history_pushstate_popstate_hashchange() {
    let mut p = session(RuntimeConfig::default());
    load(&mut p, "https://page.test/", "<body><p id=sec>History</p>");
    assert_eq!(eval(&mut p,"var states=[];onpopstate=e=>states.push(e.state===null?'null':e.state.step);history.pushState({step:1},'', '/step1');[location.pathname,history.state.step,history.length].join()"),"/step1,1,2");
    assert!(p.can_go_back());
    assert!(!p.is_loading());
    eval(&mut p, "history.back()");
    assert_eq!(eval(&mut p, "[location.pathname,states.join()].join('|')"), "/|null");
    eval(&mut p, "history.forward()");
    assert_eq!(eval(&mut p, "states.join()"), "null,1");
    assert_eq!(eval(&mut p,"try{history.pushState({},'','https://other.test/')}catch(e){[e.name,e instanceof DOMException,e instanceof Error].join()}"),"SecurityError,true,true");
    assert_eq!(
        eval(&mut p, "var hashes=[];onhashchange=e=>hashes.push(e.oldURL,e.newURL);location.hash='#sec';location.hash"),
        "#sec"
    );
    assert_eq!(eval(&mut p, "hashes.join()"), "https://page.test/step1,https://page.test/step1#sec");
    assert!(p.url().ends_with("#sec"));
    assert_eq!(
        eval(&mut p, "let count=history.length;location.replace('#next');[history.length===count,location.hash].join()"),
        "true,#next"
    );
    assert!(p.url().ends_with("#next"));
    assert_eq!(p.stats().js_errors, 0);
}

#[test]
fn local_storage_session_storage_origin_isolation_and_quota() {
    let cfg = RuntimeConfig { shared_storage: Some(Default::default()), storage_quota_bytes: 24, ..Default::default() };
    let mut a = session(cfg.clone());
    let mut b = session(cfg);
    load(&mut a, "https://storage.test/a", "<p>A</p>");
    load(&mut b, "https://storage.test/b", "<p>B</p>");
    eval(&mut a, "localStorage.setItem('test','shared');sessionStorage.setItem('test','private')");
    assert_eq!(eval(&mut b, "[localStorage.getItem('test'),sessionStorage.getItem('test')===null].join()"), "shared,true");
    load(&mut a, "https://storage.test/c", "<p>C</p>");
    assert_eq!(eval(&mut a, "sessionStorage.getItem('test')"), "private");
    load(&mut b, "https://other.test/", "<p>D</p>");
    assert_eq!(eval(&mut b, "localStorage.getItem('test')===null"), "true");
    assert_eq!(eval(&mut a, "try{localStorage.setItem('test','x'.repeat(25))}catch(e){e.name}"), "QuotaExceededError");
    assert_eq!(eval(&mut a, "localStorage.getItem('test')"), "shared");
}

#[test]
fn atob_btoa_text_encoder_text_decoder() {
    let mut p = session(RuntimeConfig::default());
    assert_eq!(eval(&mut p,"var bytes=new TextEncoder().encode('Hello € 😀');[bytes instanceof Uint8Array,new TextDecoder().decode(bytes)].join('|')"),"true|Hello € 😀");
    assert_eq!(eval(&mut p, "new TextDecoder('windows-1252').decode(new Uint8Array([128]))"), "€");
    assert_eq!(
        eval(&mut p, "try{new TextDecoder('utf-16le',{fatal:true}).decode(new Uint8Array([0,216]))}catch(e){e.name}"),
        "TypeError"
    );
    assert_eq!(
        eval(&mut p, "new TextDecoder('utf-8',{ignoreBOM:true}).decode(new Uint8Array([239,187,191,65])).charCodeAt(0)"),
        "65279"
    );
    assert_eq!(eval(&mut p, r#"atob(btoa('éÿ'))+atob(' YQ\n')"#), "éÿa");
    for invalid in ["atob('a')", "atob('a===')", "atob('aa=a')", "atob('ab_c')", "btoa('€')"] {
        assert_eq!(eval(&mut p, &format!("try{{{invalid}}}catch(e){{e.name}}")), "InvalidCharacterError");
    }
}

#[test]
fn mutation_observer_and_get_computed_style() {
    let mut p = session(RuntimeConfig::default());
    p.set_stress_gc(true);
    load(
        &mut p,
        "https://page.test/",
        "<style>.red{color:#f00;display:block}.blue{color:#00f}</style><body><div class=red id=root><b>old</b></div>",
    );
    assert_eq!(
        eval(
            &mut p,
            r#"var root=document.querySelector('#root'),order=[],style=getComputedStyle(root);
        var obs=new MutationObserver(rs=>order.push(rs.map(r=>r.type+':'+(r.removedNodes[0]?r.removedNodes[0].textContent:'')).join(',')));
        obs.observe(root,{childList:true,attributes:true,subtree:true});
        [style.color,style.display].join('|')"#
        ),
        "rgb(255, 0, 0)|block"
    );
    eval(&mut p,"queueMicrotask(()=>order.push('before'));root.className='blue';root.textContent='';queueMicrotask(()=>order.push('after'));0");
    assert_eq!(eval(&mut p, "order.join('|')"), "before|attributes:,childList:old|after");
    assert_eq!(eval(&mut p, "obs.disconnect();root.id='other';style.color"), "rgb(0, 0, 255)");
    p.collect_garbage();
    assert_eq!(eval(&mut p, "order.length"), "3");
    assert_eq!(
        eval(&mut p, "root.style.padding='2px 4px';root.style.margin='1px';[style.margin,style.padding].join('|')"),
        "1px|2px 4px"
    );
}

#[test]
fn dynamic_scripts_stop_with_the_budget_of_their_turn() {
    let mut p = session(RuntimeConfig { turn_ops_budget: 20_000, ..Default::default() });
    load(&mut p, "https://page.test/", "<body></body>");
    eval(&mut p,"var ran=0;const insert=()=>{let s=document.createElement('script');s.textContent='ran++';document.body.appendChild(s)};0");
    eval(&mut p,"for(let i=0;i<500;i++)insert();0");
    assert_eq!(eval(&mut p, "ran"), "500");
    assert_eq!(p.stats().js_errors, 0);
    // Scripts inserted without end use up the turn that inserts them, and no other.
    eval(&mut p,"setTimeout(()=>{for(;;)insert()},0);0");
    p.advance_time(Duration::from_millis(5), false, &mut FixedTextMeasurer);
    assert_eq!(p.stats().js_errors, 1);
    let ran: u32 = eval(&mut p, "ran").parse().unwrap();
    assert!(ran > 1000, "{ran} ran");
    assert_eq!(eval(&mut p, "insert();ran"), (ran + 1).to_string());
    assert_eq!(p.stats().js_errors, 1);
}

#[test]
fn zero_interval_clamps_without_a_catchup_burst() {
    let mut p = session(RuntimeConfig::default());
    p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
    eval(&mut p, "var ticks=0, timer=setInterval(()=>ticks++,0)");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "ticks"), "4");
    assert!(p.next_wakeup().unwrap() <= Duration::from_millis(4));
    p.advance_time(Duration::from_secs(2), false, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "ticks"), "5");
    eval(&mut p, "clearInterval(timer);setTimeout(()=>{},Infinity)");
    assert!(p.next_wakeup().unwrap() <= Duration::from_millis(i32::MAX as u64));
}

#[test]
fn cross_document_navigation_finishes_in_the_new_realm() {
    let mut p = session(RuntimeConfig::default());
    load(
        &mut p,
        "https://page.test/first",
        "<title>First</title><body><script>var fresh=true, seen='';onpopstate=e=>seen=e.state.step</script>",
    );
    eval(&mut p, "history.pushState({step:'restored'},'','/first?step')");
    load(
        &mut p,
        "https://page.test/second",
        "<title>Second</title><body><script defer src='data:text/javascript,history.back()' onload='throw 1'></script>",
    );
    p.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    assert_eq!(p.title(), "First");
    assert_eq!(eval(&mut p, "fresh"), "true");
    assert_eq!(eval(&mut p, "seen"), "restored");
    assert_eq!(p.stats().js_errors, 0);
}

#[test]
fn fetch_promise_json_text_headers_cors_and_abort() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{mpsc, Arc, Condvar, Mutex};
    use std::thread;
    struct Server {
        addr: std::net::SocketAddr,
        stopped: Arc<(Mutex<bool>, Condvar)>,
        join: Option<thread::JoinHandle<()>>,
    }
    impl Server {
        fn start() -> Self {
            let socket = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let addr = socket.local_addr().unwrap();
            let stopped = Arc::new((Mutex::new(false), Condvar::new()));
            let done = stopped.clone();
            let join = thread::spawn(move || {
                for stream in socket.incoming() {
                    let mut stream = stream.unwrap();
                    if *done.0.lock().unwrap() {
                        break;
                    }
                    let mut reader = BufReader::new(&stream);
                    let mut request = String::new();
                    reader.read_line(&mut request).unwrap();
                    let mut headers = String::new();
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) <= 2 {
                            break;
                        }
                        headers.push_str(&line.to_ascii_lowercase());
                    }
                    let mut words = request.split_ascii_whitespace();
                    let method = words.next().unwrap();
                    let path = words.next().unwrap();
                    let (mime, body) = match (method, path) {
                        ("GET", "/api/data") => ("application/json", r#"{"value":42}"#.into()),
                        ("POST", "/api/echo") => {
                            let len =
                                headers.lines().find_map(|s| s.strip_prefix("content-length:")).unwrap().trim().parse().unwrap();
                            let mut body = vec![0; len];
                            reader.read_exact(&mut body).unwrap();
                            ("text/plain", format!("{}|{}", headers.contains("x-test: yes"), String::from_utf8(body).unwrap()))
                        }
                        ("GET", "/slow-abort") => {
                            let _guard =
                                done.1.wait_timeout_while(done.0.lock().unwrap(), Duration::from_secs(2), |s| !*s).unwrap();
                            ("text/plain", "late".into())
                        }
                        ("GET", "/cors-ok") | ("GET", "/cors-deny") => ("text/plain", "loopback".into()),
                        _ => ("text/plain", "unexpected method or route".into()),
                    };
                    let cors = if method == "GET" && path == "/cors-ok" { "Access-Control-Allow-Origin: *\r\n" } else { "" };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\n{cors}Content-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
            Self { addr, stopped, join: Some(join) }
        }
    }
    impl Drop for Server {
        fn drop(&mut self) {
            *self.stopped.0.lock().unwrap() = true;
            self.stopped.1.notify_all();
            let _ = TcpStream::connect(self.addr);
            let result = self.join.take().unwrap().join();
            if !thread::panicking() {
                result.unwrap();
            }
        }
    }
    let a = Server::start();
    let b = Server::start();
    let (wake, rx) = mpsc::channel();
    let mut p = session(RuntimeConfig {
        wake: Some(Arc::new(move || {
            let _ = wake.send(());
        })),
        ..Default::default()
    });
    load(&mut p, &format!("http://{}/", a.addr), "<p>Fetch</p>");
    p.set_stress_gc(true);
    eval(
        &mut p,
        &format!(
            r#"
        var result='pending', cross='http://{}';
        (async()=>{{
            let r=await fetch('/api/data'), data=await r.json();
            let hdr=new Headers();hdr.set('X-Test','yes');
            let echo=await (await fetch('/api/echo',{{method:'POST',headers:hdr,body:'hello'}})).text();
            let cors=await (await fetch(cross+'/cors-ok')).text();
            async function error(p) {{try{{await p;return 'resolved'}}catch(e){{return e.name}}}}
            let denied=await error(fetch(cross+'/cors-deny'));
            let file=await error(fetch('file:///etc/passwd'));
            let ac=new AbortController(),s=ac.signal,count=0;
            s.addEventListener('abort',()=>count++);
            let slow=fetch(cross+'/slow-abort',{{signal:s}});
            setTimeout(()=>ac.abort(),0);
            let abort=await error(slow);
            result=[r.status,r.headers.get('Content-Type'),r.bodyUsed,data.value,echo,cors,denied,file,abort,s.aborted,count].join(',');
        }})().catch(e=>result=String(e));0"#,
            b.addr
        ),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while eval(&mut p, "result") == "pending" {
        p.poll(&mut FixedTextMeasurer);
        if eval(&mut p, "result") != "pending" {
            break;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!remaining.is_zero(), "fetch chain did not settle");
        let delay = p.next_wakeup().unwrap_or(remaining).min(remaining);
        let _ = rx.recv_timeout(delay);
    }
    assert_eq!(eval(&mut p, "result"), "200,application/json,true,42,true|hello,loopback,TypeError,TypeError,AbortError,true,1");
}
