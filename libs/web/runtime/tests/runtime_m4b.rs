#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const BASE: &str = "https://page.test/";
const WAIT: Duration = Duration::from_secs(4);
const SVG: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='24' height='12'><rect width='24' height='12' fill='blue'/></svg>";

struct Transport(Arc<MockTransport>, Option<Mutex<mpsc::Receiver<()>>>);
impl NetTransport for Transport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        if let Some(gate) = &self.1 { let _ = gate.lock().unwrap().recv_timeout(WAIT); }
        self.0.round_trip(req, limits)
    }
}

struct Tab {
    page: PageSession,
    wake: mpsc::Receiver<()>,
    network: Arc<MockTransport>,
    resources: Vec<ResourceOp>,
}
impl Tab {
    fn with(config: RuntimeConfig, base: &str, html: &str, network: MockTransport) -> Self {
        Self::with_gate(config, base, html, network, None)
    }
    fn with_gate(config: RuntimeConfig, base: &str, html: &str, network: MockTransport, gate: Option<mpsc::Receiver<()>>) -> Self {
        let (tx, wake) = mpsc::channel();
        let config = RuntimeConfig { wake: Some(Arc::new(move || { let _ = tx.send(()); })), ..config };
        let network = Arc::new(network);
        let page = PageSession::with_transport(Size::new(800., 600.), config, Transport(network.clone(),gate.map(Mutex::new)));
        let mut tab = Self { page, wake, network, resources: vec![] };
        tab.load(base, html);
        tab
    }
    fn new(html: &str) -> Self {
        Self::with(Default::default(), BASE, html, Default::default())
    }
    fn load(&mut self, base: &str, html: &str) {
        self.page.handle_command(PageCommand::LoadHtml { base_url: base.into(), html: html.into() }, &mut FixedTextMeasurer);
        self.tick(0);
    }
    fn tick(&mut self, ms: u64) {
        let events = self.page.advance_time(Duration::from_millis(ms), true, &mut FixedTextMeasurer);
        self.resources.extend(events.into_iter().filter_map(|e| match e {
            RuntimeEvent::Resource(resource) => Some(resource),
            _ => None,
        }));
    }
    fn eval(&mut self, source: &str) -> String {
        let events = self.page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        let mut result = None;
        for event in events {
            match event {
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                    assert!(ok, "JavaScript threw {value} evaluating {source}");
                    result = Some(value);
                }
                RuntimeEvent::Resource(resource) => self.resources.push(resource),
                _ => {}
            }
        }
        result.expect("missing EvalResult")
    }
    fn check(&mut self, expression: &str) {
        assert_eq!(self.eval(expression), "true", "{expression}");
    }
    fn until(&mut self, expression: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            self.tick(0);
            if self.eval(expression) == "true" { break; }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {expression}");
            if self.page.next_wakeup() != Some(Duration::ZERO) {
                self.wake.recv_timeout(left).unwrap_or_else(|_| panic!("missing wake while waiting for {expression}"));
            }
        }
    }
    fn run_async(&mut self, body: &str) -> String {
        self.eval(&format!("var result, finished=false; (async()=>{{{body}}})().then(v=>{{result=v;finished=true}},e=>{{result=e.name+': '+e.message;finished=true}});0"));
        self.until("finished");
        self.eval("result")
    }
}

fn route(mock: &mut MockTransport, method: &str, url: &str, body: &[u8], headers: &[(&str, &str)]) {
    let mut res = RawHttpResponse::new(200, body.to_vec());
    res.headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    mock.insert(method, &Url::parse(url).unwrap(), res);
}
fn header<'a>(req: &'a RawHttpRequest, name: &str) -> &'a str {
    req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map_or("", |(_, v)| v.as_str())
}

fn server(run: impl FnOnce(TcpStream) + Send + 'static) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        s.set_write_timeout(Some(WAIT)).unwrap();
        run(s);
    });
    (format!("http://{addr}/"), handle)
}
fn upgrade(s: &mut TcpStream, headers: &str) -> String {
    let mut head = String::new();
    let mut reader = BufReader::new(&mut *s);
    while !head.ends_with("\r\n\r\n") {
        assert!(reader.read_line(&mut head).unwrap() > 0, "missing Upgrade request");
    }
    let key = head.lines().find_map(|l| l.strip_prefix("Sec-WebSocket-Key: ")).unwrap();
    let accept = makepad_web_net::ws::accept_key(key);
    write!(s, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n{headers}\r\n").unwrap();
    head
}
fn client_frame(s: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut hdr = [0; 2];
    s.read_exact(&mut hdr).unwrap();
    assert!(hdr[1] & 128 != 0 && hdr[1] & 127 < 126);
    let mut mask = [0; 4];
    s.read_exact(&mut mask).unwrap();
    let mut bytes = vec![0; usize::from(hdr[1] & 127)];
    s.read_exact(&mut bytes).unwrap();
    for (i, b) in bytes.iter_mut().enumerate() { *b ^= mask[i % 4]; }
    (hdr[0] & 15, bytes)
}

#[test]
fn m4a_p1_tailwind_transition_shorthands_and_steps_jump_start_terminal() {
    let mut tab = Tab::new(r#"<style>
        #x {border:1px solid red;opacity:0;transition:border-color .2s linear, filter .2s, opacity .2s linear}
        #x.on {border-color:blue;opacity:1} @keyframes fade {from{opacity:0}to{opacity:1}}
        #a {animation:fade .2s steps(4,jump-start) forwards}
        #b {animation:fade .2s steps(4,jump-start) reverse forwards}
        </style><div id=x>x</div><div id=a></div><div id=b></div>"#);
    tab.eval("var x=document.querySelector('#x'),s=getComputedStyle(x); x.className='on'");
    tab.tick(100);
    assert_eq!(tab.eval("[s.borderTopColor,s.opacity].join('|')"), "rgb(128, 0, 128)|0.5");
    tab.tick(100);
    assert_eq!(tab.eval("['#a','#b'].map(id=>getComputedStyle(document.querySelector(id)).opacity).join()"), "1,0");
    tab.eval(r#"var skipped=[], el=document.createElement('div');el.style.opacity='.25';
        el.onanimationstart=()=>skipped.push('start');el.onanimationend=()=>skipped.push('end');
        el.style.animation='fade .2s -1s linear forwards';document.body.appendChild(el)"#);
    tab.tick(0);
    tab.check("getComputedStyle(el).opacity==='1' && skipped.length===0");
}

#[test]
fn m4a_p1_dataset_prevent_extensions_and_define_property_preserve() {
    let mut tab = Tab::new("<div id=x data-a=1></div>");
    tab.check("var x=document.querySelector('#x'), d=x.dataset; !Reflect.preventExtensions(d) && Object.isExtensible(d)");
    assert_eq!(tab.eval("try {Object.preventExtensions(d); 'allowed'} catch(e){e.name}"), "TypeError");
    tab.check("x.setAttribute('data-b','2'); Object.defineProperty(d,'a',{enumerable:true}); Object.keys(d).join()==='a,b' && d.a==='1'");
    tab.check("Object.defineProperty(d,'a',{value:undefined}); d.a==='undefined'");
}

#[test]
fn m4a_p1_websocket_httponly_cookie_set_cookie_blob_and_buffered_gc() {
    // Hold one frame before its first byte leaves the worker, so collection
    // deterministically happens while the socket has a positive bufferedAmount.
    static NEXT_MASK: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);
    fn random(bytes: &mut [u8]) -> std::io::Result<()> {
        if bytes.len() == 4 {
            let gate = NEXT_MASK.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.recv_timeout(WAIT).map_err(|_| std::io::ErrorKind::TimedOut)?;
            }
        }
        bytes.fill(37);
        Ok(())
    }
    let (base, task) = server(|mut s| {
        let head = upgrade(&mut s, "Set-Cookie: ws_tok=ok; HttpOnly; Path=/\r\n");
        assert!(head.contains("Cookie: seed=yes\r\n"));
        assert_eq!(client_frame(&mut s), (2, vec![9,8,7]));
        s.write_all(&[0x82,3,9,8,7]).unwrap();
        assert_eq!(client_frame(&mut s), (2, vec![4,5]));
    });
    let mut mock = MockTransport::default();
    route(&mut mock, "GET", &(base.clone()+"seed"), b"seeded", &[("Set-Cookie","seed=yes; HttpOnly; Path=/")]);
    route(&mut mock, "GET", &(base.clone()+"next"), b"ok", &[]);
    let mut tab = Tab::with(RuntimeConfig {random_bytes:random,..Default::default()}, &base, "", mock);
    tab.page.set_stress_gc(true);
    assert_eq!(tab.run_async("return await (await fetch('/seed')).text()"), "seeded");
    tab.eval(r#"var payload='', ws=new WebSocket('/echo');
        ws.onopen=()=>ws.send(new Blob([new Uint8Array([9,8,7])]));
        ws.onmessage=async e=>{
            payload=[ws.binaryType,e.data instanceof Blob,(await e.data.bytes()).join()].join('|');
        }"#);
    tab.until("payload!==''");
    let (release, gate) = mpsc::channel();
    *NEXT_MASK.lock().unwrap() = Some(gate);
    assert_eq!(tab.eval("ws.onmessage=null;ws.onopen=null;ws.send(new File([new Uint8Array([4,5])],'v.bin'));var queued=ws.bufferedAmount;ws=null;queued"),"2");
    tab.page.collect_garbage();
    release.send(()).unwrap();
    assert_eq!(tab.eval("payload"), "blob|true|9,8,7");
    assert_eq!(tab.run_async("return await (await fetch('/next')).text()"), "ok");
    let requests = tab.network.requests();
    let cookies = header(requests.last().unwrap(), "cookie");
    assert!(cookies.contains("seed=yes") && cookies.contains("ws_tok=ok"), "{cookies}");
    assert_eq!(tab.eval("document.cookie"), "");
    task.join().unwrap();
}

#[test]
fn blob_and_file_constructor_slice_text_arraybuffer_bytes() {
    let mut tab = Tab::new("");
    assert_eq!(tab.run_async(r#"
        const b=new Blob(['hi ',new Uint8Array([65,66]),new Blob(['!'])],{type:'Text/Plain'});
        const f=new File([b],'a.txt',{type:'Text/Plain',lastModified:1234});
        return [b.size,b.type,await b.text(),(await b.bytes()).join(),new Uint8Array(await b.arrayBuffer()).join(),
            await b.slice(-3,500).text(),b.slice(3,1).size,new Blob([],{type:'é'}).type,
            f instanceof Blob,f instanceof File,f.name,f.lastModified,await f.text()].join('|')"#),
        "6|text/plain|hi AB!|104,105,32,65,66,33|104,105,32,65,66,33|AB!|0||true|true|a.txt|1234|hi AB!");
    let native = if cfg!(windows) { "a\r\nb" } else { "a\nb" };
    assert_eq!(tab.run_async(r"return await new Blob(['a\r\nb'],{endings:'native'}).text()"), native);
}

#[test]
fn file_reader_text_arraybuffer_dataurl_abort_and_gc() {
    let mut tab = Tab::new("");
    tab.page.set_stress_gc(true);
    tab.eval(r#"var log=[], value='', aborted=''; (() => {
        const r=new FileReader();
        for(const k of ['loadstart','progress','load','loadend']) r.addEventListener(k,e=>log.push(e.type));
        r.onload=()=>value=r.result; r.readAsText(new Blob([new Uint8Array([128])]),'windows-1252');
        try {r.readAsText(new Blob([]))} catch(e) {log.push(e.name)}
        const a=new FileReader();a.onabort=()=>aborted+='abort|';a.onloadend=()=>aborted+='end:'+a.result;
        a.readAsArrayBuffer(new Blob(['x']));a.abort();
    })();0"#);
    tab.page.collect_garbage();
    tab.until("value!==''");
    assert_eq!(tab.eval("value"), "€");
    assert_eq!(tab.eval("log.filter(k=>k!=='InvalidStateError').join()"),"loadstart,progress,load,loadend");
    tab.check("log.includes('InvalidStateError') && aborted==='abort|end:null'");
    assert_eq!(tab.run_async(r#"const b=new Blob(['A'],{type:'text/plain'});
        function read(method){return new Promise(ok=>{const r=new FileReader();r.onload=()=>ok(r.result);r[method](b)})}
        return [new Uint8Array(await read('readAsArrayBuffer')).join(),await read('readAsDataURL')].join('|')"#),
        "65|data:text/plain;base64,QQ==");
}

#[test]
fn url_create_object_url_fetch_img_and_navigation_revoke() {
    let mut tab = Tab::new("<img id=icon>");
    tab.eval(&format!("var svg={SVG:?}, b=new Blob([svg],{{type:'image/svg+xml'}}), u=URL.createObjectURL(b); document.querySelector('#icon').src=u"));
    assert_eq!(tab.run_async("return await (await fetch(u)).text()"), SVG);
    tab.until("document.querySelector('#icon').getBoundingClientRect().width===24");
    assert!(tab.resources.iter().any(|r| matches!(r, ResourceOp::PutSvg { source, .. } if source.contains("<rect"))));
    assert_eq!(tab.run_async("URL.revokeObjectURL(u);try{await fetch(u);return 'found'}catch(e){return e.name}"), "TypeError");
    let old = tab.eval("URL.createObjectURL(b)");
    tab.load(BASE,"<p>next</p>");
    assert_eq!(tab.run_async(&format!("try{{await fetch({old:?});return 'found'}}catch(e){{return e.name}}")), "TypeError");
}

#[test]
fn fetch_queues_requests_beyond_the_dispatch_limit() {
    let mut mock = MockTransport::default();
    for i in 0..64 {
        route(&mut mock, "GET", &format!("{BASE}item/{i}"), b"ok", &[]);
    }
    let mut tab = Tab::with(Default::default(), BASE, "", mock);
    assert_eq!(tab.run_async(r#"
        const requests = Array.from({length: 64}, (_, i) => fetch('/item/' + i));
        const responses = await Promise.all(requests);
        return responses.filter(r => r.status === 200).length"#), "64");
    assert_eq!(tab.network.requests().len(), 64);
}

#[test]
fn fetch_rejects_when_dispatch_is_disabled() {
    let config = RuntimeConfig { max_inflight_fetches: 0, ..Default::default() };
    let mut tab = Tab::with(config, BASE, "", MockTransport::default());
    assert_eq!(tab.run_async("return fetch('/item').catch(e => e.name)"), "TypeError");
    assert!(tab.network.requests().is_empty());
}

#[test]
fn form_data_crud_form_snapshot_iterators_and_multipart_fetch() {
    let html = r#"<form id=f><input name=n value=A><input name=skip disabled value=X>
        <input type=checkbox name=on checked><input type=checkbox name=off><select name=s><option selected value=B>B</option></select>
        <textarea name=t>one</textarea><button id=go type=submit name=send value=yes>Send</button></form>"#;
    let mut mock = MockTransport::default();
    route(&mut mock,"POST","https://page.test/upload",b"saved",&[]);
    let mut tab = Tab::with(Default::default(), BASE, html, mock);
    tab.check("var fd=new FormData(document.querySelector('#f'),document.querySelector('#go')); [...fd].map(p=>p.join('=')).join()==='n=A,on=on,s=B,t=one,send=yes'");
    tab.check(r#"fd.append('n','C');fd.set('n','Z');fd.delete('t');var pairs=[];fd.forEach((v,k,f)=>pairs.push(f===fd?k+'='+v:'bad'));
        fd.getAll('n').join()==='Z' && !fd.has('t') && fd.get('t')===null && [...fd.keys()].join()==='n,on,s,send' &&
        [...fd.values()].join()==='Z,on,B,yes' && pairs.join()===Array.from(fd.entries(),p=>p.join('=')).join()"#);
    assert_eq!(tab.run_async(r#"var data=new FormData();data.append('value','one');data.append('piece',new Blob(['A'],{type:'text/plain'}));
        data.append('file',new File([new Uint8Array([0,255])],'q".bin'));
        return await (await fetch('/upload',{method:'POST',body:data})).text()"#), "saved");
    let requests = tab.network.requests();
    let req = requests.iter().find(|r| r.url.path()=="/upload").unwrap();
    let boundary = header(req,"content-type").strip_prefix("multipart/form-data; boundary=").unwrap();
    assert!(!boundary.is_empty());
    let expected = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"value\"\r\n\r\none\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"piece\"; filename=\"blob\"\r\nContent-Type: text/plain\r\n\r\nA\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"q%22.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n");
    let end = format!("\r\n--{boundary}--\r\n");
    assert_eq!(req.body,[expected.as_bytes(), &[0,255], end.as_bytes()].concat());
}

#[test]
fn request_constructor_clone_and_response_blob_clone_statics() {
    let mut mock = MockTransport::default();
    route(&mut mock,"POST","https://page.test/api",b"received",&[("Content-Type","text/plain")]);
    let mut tab = Tab::with(Default::default(), BASE, "", mock);
    assert_eq!(tab.run_async(r#"const req=new Request('/api',{method:'POST',headers:{'X-A':'1'},body:new Blob(['hi'],{type:'text/plain'})});
        const copy=req.clone(), mime=copy.headers.get('content-type'), text=await copy.text();
        const r=await fetch(req,{headers:{'X-B':'2'}}), twin=r.clone(), b=await r.blob();let err='';
        try{await r.text()}catch(e){err=e.name}
        const json=Response.json({ok:true}), red=Response.redirect('/next',301), failure=Response.error();
        return [req.url,req.method,mime,text,b.type,await b.text(),await twin.text(),r.bodyUsed,err,
            (await json.json()).ok,json.headers.get('content-type'),red.status,red.headers.get('location'),
            failure.status,failure.ok].join('|')"#),
        "https://page.test/api|POST|text/plain|hi|text/plain|received|received|true|TypeError|true|application/json|301|https://page.test/next|0|false");
    let requests = tab.network.requests();
    assert_eq!(requests.len(),1);
    assert_eq!((&requests[0].method[..],requests[0].body.as_slice()),("POST",&b"hi"[..]));
    assert_eq!(header(&requests[0],"x-b"),"2");
    assert_eq!(header(&requests[0],"x-a"),"");
}

#[test]
fn url_search_params_and_headers_es6_iterators() {
    let mut tab = Tab::new("");
    tab.check(r#"var params=new URLSearchParams('a=1&b=2&a=3'), log=[];
        params.forEach((v,k,p)=>log.push(p===params?k+'='+v:'bad'));var it=params.entries();
        it[Symbol.iterator]()===it && [...params].map(p=>p.join('=')).join()===log.join() &&
        log.join()==='a=1,b=2,a=3' && [...params.keys()].join()==='a,b,a' && [...params.values()].join()==='1,2,3' &&
        Object.fromEntries(params).a==='3'"#);
    tab.check(r#"var h=new Headers([['X-B','2'],['X-A','1'],['x-a','3']]);log=[];
        h.forEach((v,k,o)=>log.push(o===h?k+'='+v:'bad'));
        JSON.stringify([...h])==='[["x-a","1, 3"],["x-b","2"]]' && log.join('|')==='x-a=1, 3|x-b=2' &&
        [...h.keys()].join()==='x-a,x-b' && [...h.values()].join('|')==='1, 3|2'"#);
    tab.check("var f=new FormData(); f.append('a','1 2'); f.append('a','3'); new URLSearchParams(f).toString()==='a=1+2&a=3'");
}

#[test]
fn constructable_event_target_and_abort_signal_listener_cleanup() {
    let (base, task) = server(|mut s| { upgrade(&mut s,""); s.write_all(&[0x88,0]).unwrap(); });
    let mut tab = Tab::with(Default::default(), &base, "<div id=x></div>", Default::default());
    tab.check(r#"class Bus extends EventTarget{};var bus=new Bus(), target=new EventTarget(), log=[];
        bus.addEventListener('change',e=>{log.push(e.detail);e.stopImmediatePropagation()},{once:true});
        bus.addEventListener('change',()=>log.push('next'));
        bus.dispatchEvent(new CustomEvent('change',{detail:'first'}));bus.dispatchEvent(new Event('change'));
        bus instanceof Bus && bus instanceof EventTarget && log.join()==='first,next'"#);
    tab.check(r#"var c=new AbortController(), hits=0, w=new WebSocket('/echo'), r=new FileReader();
        var targets=[window,document.querySelector('#x'),target,w,r];
        for(const t of targets)t.addEventListener('observe',()=>hits++,{signal:c.signal});
        for(const t of targets)t.dispatchEvent(new Event('observe'));
        c.abort();for(const t of targets){
            t.addEventListener('observe',()=>hits++,{signal:c.signal});t.dispatchEvent(new Event('observe'))
        };hits===targets.length"#);
    task.join().unwrap();
}

#[test]
fn iframe_detached_methods_keep_the_document_of_their_realm() {
    let mut tab = Tab::new("<iframe id=f></iframe>");
    tab.check(r#"var w = f.contentWindow, timeout = w.AbortSignal.timeout, childException = w.DOMException;
        var signal = timeout(10), later = timeout.call(AbortSignal, 20);
        signal.onabort = () => f.remove();
        signal instanceof w.AbortSignal && !signal.aborted"#);
    tab.tick(20);
    tab.check("signal.aborted && signal.reason instanceof childException && !document.querySelector('iframe') && !later.aborted");
}

#[test]
fn iframe_fetch_and_response_bodies_use_the_child_realm() {
    let mut mock = MockTransport::default();
    route(&mut mock, "GET", &format!("{BASE}data"), b"b", &[]);
    let mut tab = Tab::with(Default::default(), BASE, "<iframe id=f></iframe>", mock);
    assert_eq!(tab.run_async(r#"
        const w = f.contentWindow, get = w.fetch;
        const bytes = await new w.Response('a').bytes();
        const response = await get('data');
        const data = await response.arrayBuffer();
        return [response instanceof w.Response, bytes instanceof w.Uint8Array, bytes instanceof Uint8Array,
            data instanceof w.ArrayBuffer, data instanceof ArrayBuffer].join()"#), "true,true,false,true,false");
}

#[test]
fn abort_signal_static_abort_timeout_and_any() {
    let (release, hold) = mpsc::channel();
    let mut mock=MockTransport::default();
    route(&mut mock,"GET","https://page.test/held",b"ok",&[]);
    let mut tab=Tab::with_gate(Default::default(),BASE,"",mock,Some(hold));
    tab.check(r#"var first=AbortSignal.abort('boom'), a=new AbortController(), b=new AbortController();
        var pre=AbortSignal.any([a.signal,first]), any=AbortSignal.any([a.signal,b.signal]), seen=[];
        any.addEventListener('abort',()=>seen.push(any.reason));b.abort('second');a.abort('third');
        first.aborted && pre.reason==='boom' && any.reason==='second' && seen.join()==='second'"#);
    tab.eval("var timeout=AbortSignal.timeout(150), pending='';fetch('/held',{signal:timeout}).then(()=>pending='ok',e=>pending=e.name)");
    tab.tick(100);
    tab.check("!timeout.aborted && pending===''");
    tab.tick(50);
    tab.check("timeout.aborted && timeout.reason.name==='TimeoutError' && pending==='TimeoutError'");
    release.send(()).unwrap();
}

#[test]
fn structured_clone_cycles_collections_binary_blob_transfer_and_errors() {
    let mut tab=Tab::new("<div></div>");
    tab.check(r#"var ab=new ArrayBuffer(8), ta=new Uint8Array(ab,2,3), dv=new DataView(ab,2,3);ta.set([1,2,3]);
        var file=new File(['F'],'x.txt',{lastModified:9}), blob=new Blob(['B']), re=/a/gi;re.lastIndex=1;
        var source={ab,ta,dv,file,blob,re,date:new Date(77),map:new Map(),set:new Set(),err:new TypeError('bad')};
        source.self=source;source.array=[source,source.ta];source.map.set(source,source.set);source.set.add(source);
        var c=structuredClone(source,{transfer:[ab]});
        c!==source && c.self===c && c.array[0]===c && c.array[1]===c.ta && c.map.get(c)===c.set && c.set.has(c) &&
        c.ab!==ab && c.ta.buffer===c.ab && c.dv.buffer===c.ab && c.ta.join()==='1,2,3' && c.dv.getUint8(1)===2 &&
        c.ta.byteOffset===2 && c.ta.byteLength===3 && c.dv.byteOffset===2 && c.dv.byteLength===3 &&
        c.date.getTime()===77 && c.re.source==='a' && c.re.flags==='gi' && c.re.lastIndex===0 &&
        c.file instanceof File && c.file!==file && c.file.name==='x.txt' && c.file.lastModified===9 && c.blob!==blob &&
        c.err instanceof TypeError && c.err.message==='bad'"#);
    assert_eq!(tab.run_async("return (await c.file.text())+(await c.blob.text())"),"FB");
    tab.check(r#"function errorOf(fn){try{fn();return ''}catch(e){return e.name}}
        ab.byteLength===0 && ta.buffer===ab && ta.length===0 && ta.byteLength===0 && ta.byteOffset===0 &&
        ta[0]===undefined && Object.keys(ta).length===0 && dv.buffer===ab && dv.byteLength===0 && dv.byteOffset===0 &&
        [()=>dv.getUint8(0),()=>dv.setUint8(0,1),()=>new Uint8Array(ab),
         ()=>new Uint8Array(ta),()=>new Uint8Array(4).set(ta),()=>ab.slice(0)].every(f=>errorOf(f)==='TypeError')"#);
    tab.check(r#"ta.tag=1; Object.seal(ta)===ta && Object.isSealed(ta) && !Object.isFrozen(ta) &&
        Object.freeze(ta)===ta && Object.isFrozen(ta) && Object.isSealed(ta)"#);
    tab.check(r#"var ta2=new Uint8Array([9]);Object.preventExtensions(ta2);
        var before=!Object.isFrozen(ta2) && !Object.isSealed(ta2);
        structuredClone(ta2.buffer,{transfer:[ta2.buffer]});before && Object.isFrozen(ta2) && Object.isSealed(ta2)"#);
    tab.check(r#"var keep=new ArrayBuffer(3);var cause=AbortSignal.abort().reason, copied=structuredClone(cause);
        copied instanceof DOMException && copied!==cause && copied.name==='AbortError' &&
        [()=>{},Symbol('a'),document.querySelector('div'),Promise.resolve(),window].every(x=>errorOf(()=>structuredClone(x))==='DataCloneError') &&
        errorOf(()=>structuredClone(keep,{transfer:[keep,keep]}))==='DataCloneError' && keep.byteLength===3 &&
        errorOf(()=>structuredClone(keep,{transfer:[keep,ab]}))==='DataCloneError' && keep.byteLength===3 &&
        errorOf(()=>structuredClone({get item(){throw Error('stop')}},{transfer:[keep]}))==='Error' && keep.byteLength===3"#);
    tab.check(r#"var untouched=new ArrayBuffer(4), changed=new ArrayBuffer(2);
        var outer={get item(){structuredClone(changed,{transfer:[changed]});return 1}};
        errorOf(()=>structuredClone(outer,{transfer:[untouched,changed]}))==='DataCloneError'
        && untouched.byteLength===4 && changed.byteLength===0"#);
    check_view_attachment_during_callbacks();

}

// Keep the bytes as a canary so a stale write is observable independently of
// the allocator. The transfer above exercises the real ownership move.
fn check_view_attachment_during_callbacks() {
    use makepad_js::{JsRuntime, JsValue};
    let mut js = JsRuntime::new();
    let mark = js.register_native_fn("markDetached", 1, |cx, _, args| {
        assert!(cx.vm.mark_array_buffer_detached(args[0].as_obj().unwrap()));
        Ok(JsValue::from_i32(0))
    });
    js.set_global("markDetached", JsValue::from_obj(mark));
    for operation in [
        "v[0]=index; true",
        "rejects(()=>buf.slice(index))",
        "rejects(()=>view.setUint8(0,index))",
        "rejects(()=>v.slice(index))",
        "v.set({length:1,get 0(){return change()}}); true",
        "rejects(()=>v.set([9],index))",
        "v.map((n,i)=>{if(!i)change();else observed=n;return n}); observed===undefined",
        "v.sort((a,b)=>{change();return a-b}); true",
        "rejects(()=>new DataView(buf,index))",
        "rejects(()=>new Uint8Array(buf,index))",
    ] {
        let buffer = js
            .eval("var v=new Uint8Array([5,3]),buf=v.buffer,view=new DataView(buf);buf", "views")
            .unwrap()
            .as_obj()
            .unwrap();
        js.eval(
            "var change=()=>markDetached(buf),index={valueOf:change},observed=1;
            function rejects(f){try{f();return false}catch(e){return e instanceof TypeError}}",
            "views",
        )
        .unwrap();
        assert_eq!(js.eval(operation, "views").unwrap().as_bool(), Some(true), "{operation}");
        js.with_context(None, |cx| {
            let (data, detached) = cx.vm.array_buffer_raw(buffer).unwrap();
            assert!(detached, "callback did not run during {operation}");
            assert_eq!(data, &[5, 3], "stale write during {operation}");
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn intersection_targets_follow_the_viewport_across_reflow_and_registration() {
    let mut tab = Tab::new(r#"<style>*{margin:0}#spacer{height:620px}#row{height:20px}
        #fixed{position:fixed;top:10px;width:50px;height:20px}</style>
        <div id=spacer></div><div id=row></div><div id=fixed></div><div style="height:1000px"></div>"#);
    tab.eval(r#"var rows=[], row=document.getElementById('row'), fixed=document.getElementById('fixed');
        var watcher=new IntersectionObserver(es=>es.forEach(e=>rows.push([e.target.id,e.isIntersecting,
            e.boundingClientRect.top,e.intersectionRatio].join())),{threshold:[0,0.5,1]});
        watcher.observe(row);watcher.observe(fixed)"#);
    tab.check("rows.join('|')==='row,false,620,0|fixed,true,10,1'");
    tab.eval("rows=[];scrollTo(0,20)");
    tab.eval("scrollTo(0,30)");
    tab.eval("scrollTo(0,40)");
    tab.check("rows.join('|')==='row,true,600,0|row,true,590,0.5|row,true,580,1'");
    tab.eval("rows=[];row.style.transform='translateY(50px)';row.getBoundingClientRect().top");
    tab.eval("scrollTo(0,90)");
    tab.check("rows.join('|')==='row,false,630,0|row,true,580,1'");
    tab.eval("rows=[];watcher.unobserve(row);watcher.observe(row)");
    tab.check("rows.join('|')==='row,true,580,1'");
    tab.eval("document.getElementById('spacer').style.height='1000px';scrollTo(0,700)");
    tab.check("rows.length===1");
    tab.eval("scrollTo(0,0)");
    tab.check("rows.join('|')==='row,true,580,1|row,false,1050,0'");
}

#[test]
fn intersection_observer_viewport_scroll_root_margin_and_thresholds() {
    let mut tab=Tab::new(r#"<style>*{margin:0;padding:0}#top{height:20px}#gap{height:660px}
        #target{height:100px}#outer{overflow:auto;width:100px;height:40px}#inner{height:20px}#pad{height:60px}</style>
        <div id=top></div><div id=gap></div><div id=target></div>
        <div id=outer><div id=pad></div><div id=inner></div></div><div style="height:600px"></div>"#);
    tab.eval(r#"var q=s=>document.querySelector(s), topNode=q('#top'), targetNode=q('#target'), items=[];
        var io=new IntersectionObserver((es,o)=>{for(const e of es)items.push([e.target.id,e.isIntersecting,e.intersectionRatio,
            e.boundingClientRect.top,e.rootBounds.top,e.rootBounds.bottom,o===io])},{threshold:[1,0,.5],rootMargin:'50px 0px'});
        io.observe(topNode);io.observe(targetNode)"#);
    tab.check("io.root===null && io.thresholds.join()==='0,0.5,1' && io.rootMargin==='50px 0px 50px 0px' && items[0].join()==='top,true,1,0,-50,650,true' && items[1].join()==='target,false,0,680,-50,650,true'");
    tab.eval("window.scrollTo(0,80)");
    tab.check("items[items.length-1].join()==='target,true,0.5,600,-50,650,true'");
    tab.eval("window.scrollTo(0,600)");
    tab.check("items[items.length-1].join()==='target,true,1,80,-50,650,true'");
    tab.eval(r#"var root=q('#outer'), inner=q('#inner'), ratios=[];
        var inside=new IntersectionObserver(es=>ratios.push(es[0].intersectionRatio),{root,threshold:[0,1]});inside.observe(inner)"#);
    tab.eval("root.scrollTop=40");
    tab.check("inside.root===root && ratios.join()==='0,1' && inside.takeRecords().length===0");
    tab.eval("inside.disconnect();io.unobserve(topNode);io.disconnect();var count=items.length;root.scrollTop=0;window.scrollTo(0,0)");
    tab.check("ratios.join()==='0,1' && count===items.length");
    assert_eq!(tab.eval(r#"var errors=[]; for(const opts of [{rootMargin:'2em'},{threshold:-1},{threshold:1.1}])
        try{new IntersectionObserver(()=>{},opts)}catch(e){errors.push(e.name)}errors.join()"#),"SyntaxError,RangeError,RangeError");
}

#[test]
fn adversarial_dos_caps_blob_clone_and_observer_stress_gc() {
    let config=RuntimeConfig{max_blob_bytes:4,..Default::default()};
    let mut tab=Tab::with(config,BASE,"<div id=holder></div>",Default::default());
    tab.page.set_stress_gc(true);
    tab.check(r#"var catchName=f=>{try{f();return ''}catch(e){return e.name}};
        var b=new Blob(['1234']), u=URL.createObjectURL(b);
        catchName(()=>new Blob([b,'x']))==='RangeError'"#);
    tab.check("URL.revokeObjectURL(u);typeof URL.createObjectURL(b)==='string'");
    tab.check("var t=AbortSignal.timeout(2), t2=AbortSignal.timeout(3);!t.aborted && !t2.aborted");
    tab.tick(3);
    tab.check("t.aborted && t2.aborted && !AbortSignal.timeout(5).aborted");
    tab.check(r#"var cycle={};cycle.self=cycle;var copy=structuredClone(cycle);
        var deep={};for(let i=0;i<130;i++)deep={child:deep};copy.self===copy && catchName(()=>structuredClone(deep))==='DataCloneError'"#);
    tab.eval(r#"var delivered=0;(()=>{const e=document.createElement('span');document.querySelector('#holder').appendChild(e);
        const o=new IntersectionObserver(es=>{delivered+=es.length});o.observe(e)})();0"#);
    tab.until("delivered===1");
    tab.eval("document.querySelector('#holder').textContent='';0");
    tab.page.collect_garbage();
    tab.tick(0);
    assert_eq!(tab.page.stats().js_errors,0);
}

#[test]
fn integrated_spa_upload_realtime_lazy_feed() {
    let (base, task)=server(|mut s| {
        upgrade(&mut s,"");
        s.write_all(&[0x82,4,b'l',b'i',b'v',b'e']).unwrap();
        assert_eq!(client_frame(&mut s).0,8);
        s.write_all(&[0x88,2,3,232]).unwrap();
    });
    let mut mock=MockTransport::default();
    route(&mut mock,"POST",&(base.clone()+"upload"),SVG.as_bytes(),&[("Content-Type","image/svg+xml")]);
    let mut tab=Tab::with(Default::default(),&base,r#"
        <style>#card{background-color:black;transition:background-color .2s linear, filter .2s}
        #card[data-state=live]{background-color:red}</style>
        <form id=f><input name=card value=news></form><div id=card><img id=icon></div>"#,mock);
    tab.eval(r#"var card=document.querySelector('#card'),icon=document.querySelector('#icon');
        var ws=new WebSocket('/news'), status='', uploaded='', failure='';
        ws.onmessage=async e=>{try{const state=structuredClone({name:await e.data.text()});
            card.dataset.state=state.name;status=state.name;ws.close(1000)}catch(e){failure=e.name}};
        var io=new IntersectionObserver(async es=>{
            if(!es.some(e=>e.isIntersecting))return;io.disconnect();
            try{const req=new Request('/upload',{method:'POST',signal:AbortSignal.timeout(5000),body:new FormData(document.querySelector('#f'))});
                const image=await (await fetch(req)).blob();icon.src=URL.createObjectURL(image);
                const r=new FileReader();r.onload=()=>uploaded=r.result;r.readAsText(image)
            }catch(e){failure=e.name}
        });io.observe(card)"#);
    tab.until("failure!=='' || (uploaded!=='' && status==='live' && icon.getBoundingClientRect().width===24 && ws.readyState===3)");
    assert_eq!(tab.eval("failure"),"");
    assert_eq!(tab.eval("uploaded"),SVG);
    tab.tick(100);
    assert_eq!(tab.eval("getComputedStyle(card).backgroundColor"),"rgb(128, 0, 0)");
    assert_eq!(tab.network.requests().iter().filter(|r| r.method=="POST").count(),1);
    assert_eq!(tab.page.stats().js_errors,0);
    task.join().unwrap();
}

#[test]
fn live_native_browser_smoke() {
    use makepad_web_types::DisplayItem;
    let mut tab=Tab::new(r#"<style>#card{opacity:.5;transition:opacity .2s linear,filter .2s}
        #card.on{opacity:1}</style><article id=card><span id=title></span><img id=icon></article>"#);
    tab.eval(&format!("var image=new Blob([{SVG:?}],{{type:'image/svg+xml'}});var state=structuredClone({{title:'News card'}})"));
    tab.eval(r#"var card=document.querySelector('#card');document.querySelector('#title').textContent=state.title;
        var observer=new IntersectionObserver(es=>{if(es[0].isIntersecting){observer.disconnect();
        document.querySelector('#icon').src=URL.createObjectURL(image);card.className='on'}});observer.observe(card)"#);
    tab.until("card.className==='on' && document.querySelector('#icon').getBoundingClientRect().width===24");
    tab.tick(100);
    let display=tab.page.display_list().unwrap();
    let list=&display.items;
    assert!(list.iter().any(|i| matches!(i,DisplayItem::DrawSvg{rect,..} if rect.width==24. && rect.height==12.)));
    assert!(list.iter().any(|i| matches!(i,DisplayItem::PushOpacity(v) if *v==0.75)));
    assert!(display.text_runs().any(|run| run.text.contains("News")));
    assert_eq!(tab.page.stats().js_errors,0);
}

#[test]
fn document_collections_all_htmldda_root_client_size_and_io_entry() {
    let mut tab = Tab::new(r#"<!doctype html>
        <style>html,body{margin:0;padding:0;height:0} #box{position:fixed;top:10px;left:10px;width:40px;height:40px}</style>
        <div id="box"></div>
        <img id="im" name="dup">
        <a id="lk" href="/x" name="anc">go</a>
        <embed id="em" name="dup">
        <script id="sc">window.__ran = true;</script>"#);
    assert_eq!(
        tab.eval(r#"(() => {
            const same = document.scripts === document.scripts
                && document.images === document.images
                && document.links === document.links
                && document.embeds === document.embeds
                && document.plugins === document.embeds
                && document.anchors === document.anchors
                && document.all === document.all;
            const counts = [
                document.scripts.length,
                document.images.length,
                document.links.length,
                document.embeds.length,
                document.plugins.length,
                document.anchors.length,
            ].join(',');
            const all = document.all;
            const dda = [
                typeof all,
                Boolean(all),
                all == null,
                all == undefined,
                all === undefined,
                all === null,
                all instanceof HTMLAllCollection,
                all.namedItem('box') === document.getElementById('box'),
                all('box') === document.getElementById('box'),
                all() === null,
                all.namedItem('dup') instanceof HTMLCollection && all.namedItem('dup').length === 2,
                all.length > 5,
            ].join(',');
            const rootClient = [
                document.documentElement.clientWidth,
                document.documentElement.clientHeight,
            ].join('x');
            let illegalErr = '';
            try { new IntersectionObserverEntry(); } catch (e) { illegalErr = e.name; }
            const ioProto = [
                'IntersectionObserverEntry' in window,
                'isIntersecting' in IntersectionObserverEntry.prototype,
                'intersectionRatio' in IntersectionObserverEntry.prototype,
                illegalErr,
            ].join(',');
            return [same, counts, dda, rootClient, ioProto].join('|');
        })()"#),
        "true|1,1,1,1,1,1|undefined,false,true,true,false,false,true,true,true,true,true,true|800x600|true,true,true,TypeError"
    );
    tab.eval(r#"window.__ioSeen = '';
        const io = new IntersectionObserver(es => {
            const e = es[0];
            window.__ioSeen = [
                e instanceof IntersectionObserverEntry,
                e.isIntersecting,
                e.intersectionRatio === 1,
                e.target.id,
                e.rootBounds.width,
                e.rootBounds.height,
            ].join(',');
            io.disconnect();
        });
        io.observe(document.getElementById('box'));"#);
    tab.until("window.__ioSeen !== ''");
    assert_eq!(tab.eval("window.__ioSeen"), "true,true,true,box,800,600");
    assert_eq!(tab.page.stats().js_errors, 0);
}
