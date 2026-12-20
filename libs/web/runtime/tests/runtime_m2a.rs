#![forbid(unsafe_code)]
//! Interactive document tests run through the same command, input and frame entry points as a tab.
use makepad_web_runtime::{PageSession,RuntimeConfig,RuntimeEvent};
use makepad_web_types::{Color,DisplayItem,FixedTextMeasurer,PageCommand,PageEvent,Rect,Size,WebInputEvent};
use std::io::{BufRead,BufReader,Write};
use std::net::{TcpListener,TcpStream};
use std::sync::{Arc,Condvar,Mutex};
use std::thread::{self,JoinHandle};
use std::time::{Duration,Instant};

const SECOND: Duration = Duration::from_secs(1);
fn tab() -> PageSession { PageSession::new(Size::new(800.0,600.0),RuntimeConfig::default()) }
fn cmd(p: &mut PageSession,c: PageCommand) -> Vec<RuntimeEvent> {p.handle_command(c,&mut FixedTextMeasurer)}
fn load(p: &mut PageSession,html: &str) -> Vec<RuntimeEvent> {
    cmd(p,PageCommand::LoadHtml {base_url:"https://page.test/".into(),html:html.into()})
}
fn idle(p: &mut PageSession) -> Vec<RuntimeEvent> {
    let events=p.poll_until_idle(&mut FixedTextMeasurer,Duration::from_secs(3));
    assert!(!p.is_loading(),"navigation still pending");
    events
}
fn evaluate(p: &mut PageSession,source: &str) -> (bool,String) {
    cmd(p,PageCommand::EvalJs {id:37,source:source.into()}).into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult {id:37,ok,value})=>Some((ok,value)),_=>None,
    }).expect("EvalJs result")
}
fn eval(p: &mut PageSession,source: &str) -> String {
    let (ok,v)=evaluate(p,source);assert!(ok,"{source} threw {v}");v
}
fn text(p: &PageSession) -> String {
    p.display_list().unwrap().text_runs().map(|run|run.text).collect()
}
fn rect(p: &mut PageSession,id: &str) -> Rect {
    let js=format!("(()=>{{let r=document.getElementById('{id}').getBoundingClientRect();return [r.x,r.y,r.width,r.height].join(',')}})()");
    let parts=eval(p,&js).split(',').map(|s|s.parse::<f32>().unwrap()).collect::<Vec<_>>();
    Rect {x:parts[0],y:parts[1],width:parts[2],height:parts[3]}
}
fn input(p: &mut PageSession,i: WebInputEvent) {cmd(p,PageCommand::Input(i));}
fn click(p: &mut PageSession,id: &str) {
    let r=rect(p,id);assert!(r.width>0.0 && r.height>0.0,"#{id} clickable box {r:?}");
    let (x,y)=(r.x+r.width/2.0,r.y+r.height/2.0);
    input(p,WebInputEvent::MouseMove{x,y});
    input(p,WebInputEvent::MouseDown{x,y,button:0,clicks:1});
    input(p,WebInputEvent::MouseUp{x,y,button:0});
}
fn key(p: &mut PageSession,key: &str) {
    input(p,WebInputEvent::KeyDown {key:key.into(),code:key.into(),shift:false,ctrl:false,alt:false,meta:false});
}
fn logs(events: &[RuntimeEvent]) -> Vec<String> {
    events.iter().filter_map(|e|match e {RuntimeEvent::Page(PageEvent::Console{message,..})=>Some(message.clone()),_=>None}).collect()
}

#[derive(Default)]
struct State {hits: Vec<String>, finished: Vec<String>, closed: bool}
struct Server {address:String,state:Arc<(Mutex<State>,Condvar)>,listener:Option<JoinHandle<()>>}
impl Server {
    fn new(route: fn(&str)->(&'static str,&'static str,u64)) -> Self {
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let address=listener.local_addr().unwrap().to_string();
        let state=Arc::new((Mutex::new(State::default()),Condvar::new()));
        let shared=state.clone();
        let accept=thread::spawn(move || {
            let mut workers=vec![];
            for stream in listener.incoming() {
                let mut stream=stream.unwrap();
                if shared.0.lock().unwrap().closed {break;}
                let shared=shared.clone();
                workers.push(thread::spawn(move || {
                    let mut reader=BufReader::new(&stream);
                    let mut first=String::new();
                    if reader.read_line(&mut first).unwrap_or(0)==0 {return;}
                    let mut line=String::new();
                    while reader.read_line(&mut line).unwrap_or(0)>2 {line.clear();}
                    let path=first.split_whitespace().nth(1).unwrap().to_owned();
                    let (mime,body,delay)=route(&path);
                    let mut state=shared.0.lock().unwrap();
                    state.hits.push(path.clone());
                    shared.1.notify_all();
                    if delay>0 {
                        let (guard,_)=shared.1.wait_timeout_while(state,Duration::from_millis(delay),|s|!s.closed).unwrap();
                        state=guard;
                    }
                    if state.closed {return;}
                    drop(state);
                    let _=write!(stream,"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\r\n{body}",body.len());
                    shared.0.lock().unwrap().finished.push(path);
                }));
            }
            for w in workers {w.join().unwrap();}
        });
        Self {address,state,listener:Some(accept)}
    }
    fn url(&self,path: &str) -> String {format!("http://{}{path}",self.address)}
    fn go(&self,p: &mut PageSession,path: &str) -> Vec<RuntimeEvent> {cmd(p,PageCommand::Navigate{url:self.url(path)})}
    fn wait_hits(&self, prefix: &str, count: usize) {
        let state=self.state.0.lock().unwrap();
        let (s,_)=self.state.1.wait_timeout_while(state,2*SECOND,|s|s.hits.iter().filter(|p|p.starts_with(prefix)).count()<count).unwrap();
        let hits = s.hits.iter().filter(|p| p.starts_with(prefix)).count();
        drop(s);
        assert_eq!(hits, count, "worker starts");
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.state.0.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        self.state.1.notify_all();
        let _=TcpStream::connect(&self.address);
        let result = self.listener.take().unwrap().join();
        if !thread::panicking() { result.unwrap(); }
    }
}

#[test]
fn non_blocking_navigation_past_hung_slow_drip_server() {
    let server=Server::new(|p|match p {
        "/images"=>("text/html","<title>Images</title><img src=/hold0><img src=/hold1><img src=/hold2><img src=/hold3>",0),
        "/fast"=>("text/html","<title>Fast</title><p>Ready</p>",0),
        _=>("text/html","<title>Stale</title>",5000),
    });
    for (path,prefix,count) in [("/hang","/hang",1),("/images","/hold",4)] {
        let mut page=tab();
        server.go(&mut page,path);
        if path=="/images" {
            // Wait for the document only. Its four image requests remain in flight.
            let deadline=Instant::now()+SECOND;
            while page.title()!="Images" && Instant::now()<deadline {page.poll(&mut FixedTextMeasurer);thread::yield_now();}
        }
        server.wait_hits(prefix,count);
        let start=Instant::now();
        server.go(&mut page,"/fast");idle(&mut page);
        assert!(start.elapsed()<Duration::from_millis(500),"navigation elapsed {:?}",start.elapsed());
        assert_eq!(page.title(),"Fast");assert!(text(&page).contains("Ready"));
    }
}

#[test]
fn m1_fixforwards_concurrent_css_media_hints_and_mouseleave() {
    let server=Server::new(|p|match p {
        "/slow.css"=>("text/css","p{color:#ff0000}",80),"/fast.css"=>("text/css","p{color:#0000ff}",0),
        _=>("text/html",r#"<link rel=stylesheet href=/slow.css><link rel=stylesheet href=/fast.css>
<style>body{margin:0;width:1500px;height:1500px}a{display:block;position:absolute;left:60px;top:60px;width:150px;height:60px}a:hover{background:#ff0000} *{width:40px}#m{width:200px}</style>
<style media="(max-width: 500px)">#m{width:123px}</style><p>Color</p><div id=m>M</div><img id=pic width=100 height=50><a id=a href=/target>Link</a>
<script>var moves=0, leaves=[];let a=document.getElementById('a');a.onmousemove=()=>moves++;a.onmouseout=()=>leaves.push('out');a.onmouseleave=()=>leaves.push('leave');</script>"#,0),
    });
    let mut p=tab();server.go(&mut p,"/");idle(&mut p);
    let order=server.state.0.lock().unwrap().finished.clone();
    assert!(order.iter().position(|v|v=="/fast.css").unwrap()<order.iter().position(|v|v=="/slow.css").unwrap());
    assert!(p.display_list().unwrap().text_runs().any(|run|run.text=="Color" && run.color.b==255 && run.color.r==0));
    for (w,expected) in [(800.,200.),(400.,123.),(800.,200.)] {
        input(&mut p,WebInputEvent::Resize{width:w,height:600.,dpi:1.});assert_eq!(rect(&mut p,"m").width,expected);
    }
    assert_eq!(rect(&mut p,"pic").width,40.);
    input(&mut p,WebInputEvent::Wheel{x:0.,y:0.,dx:50.,dy:50.});
    assert_eq!(p.paint_tree().viewport_scroll.x,50.);assert_eq!(p.paint_tree().viewport_scroll.y,50.);
    input(&mut p,WebInputEvent::MouseMove{x:20.,y:20.});assert!(p.hovered_url().unwrap().ends_with("/target"));
    input(&mut p,WebInputEvent::MouseLeave);
    assert_eq!(p.hovered_url(),None);assert_eq!(eval(&mut p,"[moves,leaves.join(','),a.matches(':hover')].join('|')"),"1|out,leave|false");
}

#[test]
fn script_execution_order_inline_external_defer_async_and_doc_write() {
    let server=Server::new(|p| match p {
        "/blk.js"=>("text/javascript","console.log('blk')",0),
        "/d1.js"=>("text/javascript","console.log('d1')",40),
        "/d2.js"=>("text/javascript","console.log('d2')",0),
        "/a.js"=>("text/javascript","console.log('async')",2),
        _=>("text/html",r#"<body><script id=inline>console.log(document.currentScript.id);document.write('<span id=w>W</span>');
console.log(document.querySelector('#w').textContent);document.addEventListener('DOMContentLoaded',()=>console.log(document.readyState));
window.onload=()=>console.log(document.readyState)</script><script src=/blk.js></script><script defer src=/d1.js></script>
<script defer src=/d2.js></script><script async src=/a.js></script>"#,0),
    });
    let mut p=tab();let mut events=server.go(&mut p,"/");events.extend(idle(&mut p));
    let mut log=logs(&events);
    let at=log.iter().position(|s|s=="async").expect("async script");
    assert!(at<log.iter().position(|s|s=="complete").unwrap());
    log.remove(at);assert_eq!(log,["inline","W","blk","d1","d2","interactive","complete"]);
    assert_eq!(p.stats().scripts_executed,5);assert_eq!(p.stats().js_errors,0);
    assert_eq!(eval(&mut p,r#"let order = [];
        const outer = document.createElement('script');
        outer.id = 'dynamic';
        outer.textContent = "order.push(document.currentScript.id);let inner=document.createElement('script');inner.textContent='order.push(2)';document.body.appendChild(inner);order.push(document.currentScript.id)";
        document.body.appendChild(outer); order.push('returned'); order.join(',')"#),"dynamic,2,dynamic,returned");
    assert_eq!(eval(&mut p,"document.currentScript === null"),"true");
}

#[test]
fn attribute_reads_preserve_case_namespaces_and_coercion_order() {
    let mut p=tab();load(&mut p,"<body><main data-x=''></main>");
    assert_eq!(eval(&mut p,r#"
        let el = document.querySelector('main'), calls = 0;
        let key = {toString() { calls++; el.setAttribute('DATA-X', 'ok'); return 'data-x' }};
        let svg = document.createElementNS('http://www.w3.org/2000/svg', 'linearGradient');
        svg.setAttributeNS('urn:test', 'p:aB', 'v');
        let result = [el.tagName, el.localName, el.nodeType, el.hasAttribute('DATA-X'),
            el.getAttribute('data-x') === '', el.hasAttribute(key), calls, el.getAttribute('DATA-X'),
            svg.tagName, svg.hasAttribute('p:ab'), svg.getAttribute('p:aB')];
        el.removeAttribute('DATA-X');
        result.push(el.getAttribute('data-x') === null, el.hasAttribute('data-x'));
        try { el.hasAttribute({toString() { throw 7 }}) } catch(e) { result.push(e) }
        try { el.getAttribute() } catch(e) { result.push(e.name) }
        result.join('|')
    "#),"MAIN|main|1|true|true|true|1|ok|linearGradient|false|v|true|false|7|TypeError");
}

#[test]
fn dom_manipulation_classlist_style_innerhtml_and_queryselector() {
    let mut p=tab();load(&mut p,"<body><main id=m></main>");
    let script=r#"var m=document.querySelector('#m'), box=document.createElement('section'), t=document.createTextNode('old');
m.appendChild(box);box.appendChild(t);let c=document.createComment('x');box.insertBefore(c,t);let f=document.createDocumentFragment();
f.appendChild(document.createTextNode('new'));box.replaceChild(f,c);box.removeChild(t);
box.setAttribute('data-test','ok');let before=box.getAttribute('data-test');box.removeAttribute('data-test');
box.classList.add('one','two');box.classList.remove('two');box.classList.toggle('three');box.style.backgroundColor='#00ff00';
box.style.setProperty('width','150px');box.innerHTML='<li class=a>One</li><li class=b>Two</li>';
[before,box.hasAttribute('data-test'),box.classList.contains('three'),box.querySelector('.a').closest('section')===box,
box.querySelector('.b').matches('li.b'),box.querySelectorAll('li').length,box.getBoundingClientRect().width].join('|')"#;
    assert_eq!(eval(&mut p,script),"ok|false|true|true|true|2|150");
    assert_eq!(eval(&mut p,r#"const note = new Comment('a🌠z');
        const pair = note.substringData(1,2); note.replaceData(1,2,'!');
        [note instanceof CharacterData,note instanceof Node,pair,note.data,note.length].join('|')"#),
        "true|true|🌠|a!z|3");
    assert_eq!(eval(&mut p,r#"box.classList.value = 'b a b'; box.classList.replace('b','a');
        let exc; try { box.classList.add('still-absent','bad token') } catch(e) { exc=e }
        [box.className,exc instanceof DOMException,exc.name,exc.code,DOMException.INVALID_CHARACTER_ERR].join('|')"#),
        "a|true|InvalidCharacterError|5|5");
    assert!(text(&p).contains("One") && text(&p).contains("Two"));
    assert!(p.display_list().unwrap().items.iter().any(|i|matches!(i,DisplayItem::FillRect{color:Color{r:0,g:255,b:0,..},rect,..} if rect.width==150.)));
    assert_eq!(eval(&mut p,"box.lastChild.outerHTML='<b>Three</b>';box.textContent"),"OneThree");
}

#[test]
fn event_bubbling_capture_stop_propagation_and_prevent_default() {
    let mut p=tab();load(&mut p,r#"<body><div id=outer><button id=inner>Click</button><a id=link href=#other>Link</a>
<a id=inline href=#fail onclick="return false">Inline</a></div><form id=f action=/go><input id=submit type=submit></form>
<script>var seq=[],outer=document.getElementById('outer'), inner=document.getElementById('inner');
for(let pair of [[window,'window'],[document,'doc'],[outer,'outer']]){
let el=pair[0],s=pair[1];el.addEventListener('check',()=>seq.push(s+':cap'),true);el.addEventListener('check',()=>seq.push(s+':bub'));}
inner.addEventListener('check',()=>seq.push('inner:target'));var stop=e=>e.preventDefault(),link=document.getElementById('link');
link.addEventListener('click',stop);document.getElementById('f').onsubmit=stop;</script>"#);
    assert_eq!(eval(&mut p,"inner.dispatchEvent(new CustomEvent('check',{bubbles:true}));seq.join()"),
        "window:cap,doc:cap,outer:cap,inner:target,outer:bub,doc:bub,window:bub");
    assert_eq!(eval(&mut p,"seq=[]; inner.addEventListener('z',e=>{seq.push(1);e.stopPropagation()},{once:true});inner.addEventListener('z',()=>seq.push(2));outer.addEventListener('z',()=>seq.push(3));inner.dispatchEvent(new Event('z',{bubbles:true}));inner.dispatchEvent(new Event('z',{bubbles:true}));seq.join()"),"1,2,2,3");
    assert_eq!(eval(&mut p,"seq=[];inner.addEventListener('i',e=>{seq.push(1);e.stopImmediatePropagation()});inner.addEventListener('i',()=>seq.push(2));inner.dispatchEvent(new Event('i'));seq.join()"),"1");
    assert_eq!(eval(&mut p,r#"const target = new EventTarget(), legacy = document.createEvent('CustomEvent');
        let reason, detail; legacy.initCustomEvent('probe',false,true,42);
        target.addEventListener('probe',{handleEvent(e) {
            detail=e.detail; try { target.dispatchEvent(e) } catch(err) { reason=err.code }
            e.returnValue=false;
        }},{once:true});
        [target.dispatchEvent(legacy),detail,reason,legacy.eventPhase,legacy.currentTarget,legacy.isTrusted].join('|')"#),
        "false|42|11|0||false");
    for id in ["link","inline","submit"] {click(&mut p,id);assert_eq!(p.url(),"https://page.test/");}
    eval(&mut p,"link.removeEventListener('click',stop)");click(&mut p,"link");assert!(p.url().ends_with("#other"));
}

#[test]
fn timers_intervals_and_promise_microtask_ordering() {
    let mut p=PageSession::new(Size::new(800.,600.),RuntimeConfig::chromium_macos());load(&mut p,"<body>");
    p.advance_time(Duration::ZERO,false,&mut FixedTextMeasurer);
    eval(&mut p,"var seq=['sync'],start=performance.now(),epoch=Date.now();setTimeout(()=>seq.push('A'),50);setTimeout(()=>{seq.push('B');queueMicrotask(()=>seq.push('BM'))},10);var id=setInterval(()=>seq.push('C'),30);queueMicrotask(()=>seq.push('M1'));Promise.resolve().then(()=>seq.push('M2'));0");
    for (delta,want) in [(0,"sync,M1,M2"),(15,"sync,M1,M2,B,BM"),(20,"sync,M1,M2,B,BM,C"),(30,"sync,M1,M2,B,BM,C,A,C")] {
        p.advance_time(Duration::from_millis(delta),false,&mut FixedTextMeasurer);assert_eq!(eval(&mut p,"seq.join()"),want);
    }
    assert_eq!(eval(&mut p,"clearInterval(id);Math.abs((Date.now()-epoch)-(performance.now()-start))<=1"),"true");
    assert_eq!(p.next_wakeup(),None);
    eval(&mut p, "seq=[];var canceled=requestIdleCallback(()=>seq.push('canceled'));cancelIdleCallback(canceled);
        var saved;requestIdleCallback(d=>{saved=d;seq.push(d instanceof IdleDeadline,d.didTimeout,d.timeRemaining()>0)});
        requestIdleCallback(d=>seq.push(d.didTimeout,d.timeRemaining()),{timeout:1});setTimeout(()=>seq.push('timer'),1)");
    p.collect_garbage();
    assert_eq!(p.next_wakeup(), Some(Duration::ZERO));
    p.advance_time(Duration::from_millis(2), false, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "seq.join()"), "timer,true,0", "due work and an expired idle timeout");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "seq.join()"), "timer,true,0,true,false,true", "the remaining idle callback has time to work");
    p.advance_time(Duration::from_millis(51), false, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "saved.timeRemaining()"), "0");
    assert_eq!(p.next_wakeup(), None);
    eval(&mut p, "seq=[];var ch=new MessageChannel(),n=0;ch.port1.onmessage=()=>{seq.push('m'+n);if(++n<3)ch.port2.postMessage(0)};
        requestIdleCallback(()=>seq.push('idle'));ch.port2.postMessage(0)");
    for _ in 0..4 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "seq.join()"), "m0,m1,m2,idle", "an idle period waits for the queued messages");
}

#[test]
fn detached_wrapper_identity_and_gc_cycle_reclamation() {
    let mut p=tab();p.set_stress_gc(true);load(&mut p,"<body><p id=x>X</p>");
    assert_eq!(eval(&mut p,"var x=document.getElementById('x');x.tag=42;x===document.querySelector('#x') && x.style===x.style && x.classList===x.classList"),"true");
    eval(&mut p,"var child;(()=>{let parent=document.createElement('div');child=document.createElement('b');parent.tag=42;parent.appendChild(child)})();0");
    p.collect_garbage();assert_eq!(eval(&mut p,"[x.tag,child.parentNode.tag].join()"),"42,42");
    eval(&mut p,"child=null;0");p.collect_garbage();
    let nodes=p.dom().node_count();let objects=p.js_heap_stats().unwrap().objects;
    eval(&mut p,"(()=>{for(let i=0;i<500;i++){let el=document.createElement('b');el.addEventListener('click',()=>el.id)}})();0");
    p.collect_garbage();assert_eq!(p.dom().node_count(),nodes);assert_eq!(p.js_heap_stats().unwrap().objects,objects);
}

#[test]
fn hostile_infinite_loop_memory_bomb_and_tab_recovery() {
    // An empty page holds 2.2 MB of interfaces and their shapes.
    let mut p=PageSession::new(Size::new(800.,600.),RuntimeConfig{script_ops_budget:5000,turn_ops_budget:1000,
        max_js_heap_bytes:3*1024*1024,max_microtasks_per_turn:12,..Default::default()});
    load(&mut p,"<body>First");
    let start=Instant::now();
    let events=cmd(&mut p,PageCommand::EvalJs{id:1,source:"while(true){}".into()});
    assert!(start.elapsed()<Duration::from_millis(200));
    assert!(events.iter().any(|e| matches!(e,RuntimeEvent::Page(PageEvent::Console{level:3,message}) if message=="Script aborted: execution budget exceeded (5000 operations in one turn)")));
    assert!(p.stats().js_errors>=1);assert_eq!(eval(&mut p,"1+2"),"3");
    assert!(!evaluate(&mut p,"(()=>{let a=[];while(true)a.push(new Array(100000).fill(1))})()").0);
    eval(&mut p,"setInterval(()=>{while(true){}},0);0");p.poll(&mut FixedTextMeasurer);assert_eq!(p.next_wakeup(),None);
    let n=p.stats().js_errors;
    eval(&mut p,"function again(){Promise.resolve().then(again)}again();0");assert_eq!(p.stats().js_errors,n+1);
    eval(&mut p,"var after=0;queueMicrotask(()=>after=1);0");assert_eq!(eval(&mut p,"after"),"1");
    let server=Server::new(|_|("text/html","<title>OK</title><p>Recovered</p>",0));
    server.go(&mut p,"/ok");idle(&mut p);assert_eq!(p.title(),"OK");assert!(text(&p).contains("Recovered"));
    check_dom_depth_limit(&mut p);
}

fn check_dom_depth_limit(p: &mut PageSession) {
    // Keep the chain detached so this exercises insertion independently of layout.
    eval(p, r#"
        var root = document.createElement('div'), tip = root;
        function extendChain() {
            for (let i = 0; i < 32; i++) tip = tip.appendChild(document.createElement('div'));
        }
        function errorOf(action) {
            try { action(); } catch (e) { return e.name + ': ' + e.message; }
            return 'succeeded';
        }
        0"#);
    for _ in 0..16 {
        eval(p, "extendChain(); 0");
    }
    eval(p, r#"
        var parent = tip.parentNode, fresh = document.createElement('p');
        var source = document.createDocumentFragment(), subtree = document.createElement('section');
        source.appendChild(document.createComment('first'));
        source.appendChild(subtree);
        subtree.appendChild(document.createElement('b'));
        var template = document.createElement('template');
        template.innerHTML = '<template><i></i></template>';
        var html = '<em></em><i><b></b></i>';
        0"#);
    let before = p.dom().node_count();
    for action in [
        "tip.appendChild(fresh)",
        "parent.appendChild(source)",
        "parent.insertBefore(source, tip)",
        "parent.replaceChild(subtree, tip)",
        "parent.innerHTML = html",
        "tip.outerHTML = html",
        "parent.parentNode.appendChild(template)",
        "tip.textContent = 'too deep'",
    ] {
        assert_eq!(eval(p, &format!("errorOf(() => {{ {action}; }})")),
            "RangeError: DOM depth limit exceeded", "{action}");
        assert_eq!(p.dom().node_count(), before, "{action} leaked nodes");
        assert_eq!(eval(p, r#"
            tip.firstChild === null && fresh.parentNode === null &&
            parent.firstChild === tip && parent.lastChild === tip &&
            source.firstChild.nodeType === 8 && source.lastChild === subtree &&
            subtree.firstChild.tagName === 'B' && template.parentNode === null &&
            template.content.firstChild.content.firstChild.tagName === 'I'
        "#), "true", "{action} changed a tree");
    }
    assert_eq!(eval(p, "tip.innerHTML = ''; tip.firstChild === null"), "true");
    assert_eq!(eval(p, "try { tip.appendChild(root) } catch (e) { [e instanceof DOMException, e.name, e.code].join() }"), "true,HierarchyRequestError,3");
    assert_eq!(eval(p, "root.parentNode === null && tip.parentNode === parent"), "true");
    // A template at depth 511 can have one level of content, even after a move.
    eval(p, "template.innerHTML = '<i></i>'; parent.parentNode.appendChild(template); 0");
    assert_eq!(eval(p, "errorOf(() => template.content.firstChild.appendChild(fresh))"),
        "RangeError: DOM depth limit exceeded");
    assert_eq!(eval(p, "template.content.firstChild.firstChild === null && fresh.parentNode === null"), "true");
}

#[test]
fn eval_js_repl_and_interactive_todomvc_mini_flow() {
    let mut p=tab();load(&mut p,r#"<style>.done{background:#00ff00}</style><form id=f><input id=entry></form><ul id=list></ul>
<script>
var entry=document.querySelector('#entry'),list=document.querySelector('#list');
document.querySelector('#f').onsubmit=e=>{
    e.preventDefault();
    let li=document.createElement('li'), cb=document.createElement('input'), del=document.createElement('button');
    cb.type='checkbox';cb.id='check';cb.onchange=()=>li.classList.toggle('done',cb.checked);
    del.id='delete';del.textContent='Delete';del.onclick=()=>li.remove();
    li.appendChild(cb);li.appendChild(document.createTextNode(entry.value));li.appendChild(del);
    list.appendChild(li);entry.value='';
};
</script>"#);
    assert_eq!(p.stats().js_errors,0);
    click(&mut p,"entry");input(&mut p,WebInputEvent::TextInput{text:"Buy milk".into()});
    key(&mut p,"Enter");assert_eq!(eval(&mut p,"list.children.length"),"1");
    assert!(text(&p).contains("Buy") && text(&p).contains("milk"));
    click(&mut p,"check");assert_eq!(eval(&mut p,"list.firstChild.className"),"done");
    assert!(p.display_list().unwrap().items.iter().any(|i|matches!(i,DisplayItem::FillRect{color:Color{r:0,g:255,b:0,..},..})));
    click(&mut p,"delete");assert_eq!(eval(&mut p,"list.children.length"),"0");
    assert!(!text(&p).contains("milk"));assert_eq!(p.stats().js_errors,0);
}

#[test]
fn body_load_and_window_handler_identity() {
    let mut p = tab();
    load(&mut p, r#"<body onload="window.ran = 1; window.receiver = this"><script>
        window.beforeLoad = window.onload === document.body.onload;
    </script>"#);
    idle(&mut p);
    assert_eq!(eval(&mut p,"window.ran === 1 && receiver === window && beforeLoad"),"true");
    assert_eq!(eval(&mut p,r#"(()=>{
        const body = document.body;
        body.onload = null;
        if (window.onload !== null || body.onload !== null) return false;
        let calls = 0;
        window.onresize = () => calls++;
        if (body.onresize !== window.onresize) return false;
        body.setAttribute("onresize","window.resized = this === window");
        window.dispatchEvent(new Event("resize"));
        body.removeAttribute("onresize");
        return resized && calls === 0 && window.onresize === null;
    })()"#),"true");
}

#[test]
fn live_ranges_across_xml_text_content_and_tree_mutations() {
    let mut p = tab();
    load(&mut p, "<body><p>abc<i>de</i>fg</p>");
    idle(&mut p);
    let result=eval(&mut p,r#"(()=>{
        const xml = new Document(), host = document.querySelector("p");
        let s = xml.createCDATASection("123"), pi = xml.createProcessingInstruction("target","abc");
        const dt = document.implementation.createDocumentType("root","public","system");
        const foreign = document.implementation.createDocument(null,"root",dt);
        foreign.documentElement.append(s,pi);
        if (s.ownerDocument !== foreign || dt.ownerDocument !== foreign || s.nodeType !== 4 || pi.nodeType !== 7)
            return "adoption";
        s.remove();
        if (s.ownerDocument !== foreign || pi.cloneNode().target !== "target") return "detached XML";
        try { document.createCDATASection("abc"); return "HTML CDATA"; } catch(e) { if(e.name !== "NotSupportedError") return e.name; }
        try { xml.createCDATASection("]]>"); return "delimiter"; } catch(e) { if(e.name !== "InvalidCharacterError") return e.name; }
        const r = new Range(), middle = host.children[0];
        r.setStart(host.firstChild,1); r.setEnd(host.lastChild,1);
        if (r.toString() !== "bcdef" || r.cloneContents().textContent !== "bcdef") return "cloning";
        getSelection().addRange(r);
        const frag = r.extractContents();
        if (frag.firstElementChild !== middle || host.textContent !== "ag" || !r.collapsed ||
            r.startContainer !== host || r.startOffset !== 1 || getSelection().getRangeAt(0) !== r) return "extraction";
        r.insertNode(frag);
        const wrap=document.createElement("b"); r.surroundContents(wrap);
        if (wrap.textContent !== "bcdef" || host.textContent !== "abcdefg" || r.toString() !== "bcdef") return "surround";
        const text = wrap.firstChild;
        r.setStart(text,1); r.setEnd(text,2);
        let split=text.splitText(1);
        if (r.startContainer!==text || r.endContainer!==split || r.endOffset!==1) return "split";
        wrap.normalize();
        if (r.endContainer!==text || r.endOffset!==2) return "normalize";
        const snapshot = new StaticRange(r);
        text.replaceData(0,1,"XYZ");
        if (snapshot.startOffset !== 1 || snapshot.endOffset !== 2) return "static range moved";
        if (r.startOffset !== 0 || r.endOffset !== 4) return "replace data";
        const style = document.createElement('style');
        style.textContent = 'p { color: red }';
        document.head.appendChild(style);
        r.setStart(style.firstChild,1); r.setEndAfter(style);
        style.sheet.insertRule('b { color: blue }', 0);
        return r.startContainer===style && r.startOffset===0 && r.commonAncestorContainer===document.head
            ? "ok" : "style text replacement";
    })()"#);
    assert_eq!(result,"ok");
}

#[test]
fn frameset_handlers_share_the_window_slot() {
    let mut p=tab();
    load(&mut p,r#"<html><head></head><frameset onload="window.ran = 1"></frameset></html>"#);
    idle(&mut p);
    assert_eq!(eval(&mut p,r#"(()=>{
        const frame=document.body, keys=["load","error","resize","scroll","hashchange","popstate",
            "beforeunload","unload","pageshow","pagehide","storage","online","offline","message"];
        return window.ran===1 && frame.localName==="frameset" && keys.every(k=>{
            let fn=()=>k;
            frame["on"+k]=fn;
            if(window["on"+k]!==fn)return false;
            window["on"+k]=null;
            return frame["on"+k]===null;
        });
    })()"#),"true");
}
