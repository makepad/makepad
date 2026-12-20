#![forbid(unsafe_code)]
#![cfg(any(target_os = "linux", target_os = "macos"))]
use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{browser_host::*, process_transport::run_site_worker, StorageNamespace};
use makepad_web_types::Size;
use std::{collections::HashSet, sync::{Arc, mpsc}, time::{Duration, Instant}};

fn browser() -> IsolatedBrowserHost {
    let mut http = MockTransport::default();
    let mut insert = |url: &str, body: &str| {
        let mut response = RawHttpResponse::new(200, body.as_bytes());
        response.headers.push(("content-type".into(), "text/html".into()));
        if url.ends_with("/coop") {
            response.headers.push(("cross-origin-opener-policy".into(), "same-origin".into()));
        }
        http.insert("GET", &Url::parse(url).unwrap(), response);
    };
    for site in ["a", "c"] {
        insert(&format!("https://b.test/{site}"), &format!(r#"
            <iframe width=100 height=60 src="https://{site}.test/leaf"></iframe>
            <script>onmessage = e => {{
                if(e.data === 'leaf') e.source.postMessage('reply', e.origin);
                if(e.data === 'ack') parent.postMessage('leaf-ok','*');
                if(e.data === 'reply') parent.postMessage('middle-ok','*');
            }}; parent.postMessage('middle','*')</script>"#));
        insert(&format!("https://{site}.test/leaf"), r#"<script>
            onmessage = e => { if (e.data === 'reply') parent.postMessage('ack','*') };
            parent.postMessage('leaf','*')</script>"#);
    }
    insert("https://a.test/opaque", r#"<script>
        onmessage = e => { if (e.data === 'reply') parent.postMessage('sandbox-ok','*') };
        parent.postMessage('opaque','*')</script>"#);
    insert("https://a.test/descendant", r#"
        <script>onmessage=e=>parent.postMessage('inherited:' + e.origin,'*')</script>
        <iframe sandbox="allow-scripts allow-same-origin" src="https://c.test/leaf"></iframe>"#);
    insert("https://a.test/popup", r#"<script>
        onstorage = e => console.log(['storage', e.key, e.oldValue === null, e.newValue, e.url].join('|'));
        onmessage = e => { if (e.data === 'ping' && e.source === opener) opener.postMessage('pong',e.origin) };
        opener.postMessage('ready','https://a.test')</script>"#);
    insert("https://a.test/coop", "<script>console.log('no-opener:' + (opener === null))</script>");
    insert("https://a.test/done", "<title>done</title>");
    IsolatedBrowserHost::with_process_launcher(|| {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.env_clear().args(["--exact", "w2a_universal_oopif_nested_and_sandboxed", "--nocapture", "--skip"]);
        command
    }, Arc::new(http))
}

fn tab() -> TabSpec {
    TabSpec { initial_url: "https://a.test/".into(), viewport: Size::new(700., 450.), dpi: 1., dark: false, visible: true }
}

struct Context<'a> {
    host: &'a IsolatedBrowserHost,
    id: BrowserContextId,
    wake: mpsc::Receiver<()>,
}

impl<'a> Context<'a> {
    fn new(host: &'a IsolatedBrowserHost, incognito: bool) -> Self {
        let id = host.create_context(ContextSpec {
            namespace: StorageNamespace::transient(), incognito, allow_local_network: false, allow_file_urls: false,
            label: None, init: RendererInitConfig { enable_js: true, fetch_workers: 1, ..Default::default() },
        }).unwrap();
        Self::attach(host, id)
    }

    fn attach(host: &'a IsolatedBrowserHost, id: BrowserContextId) -> Self {
        let (tx, wake) = mpsc::sync_channel(1);
        host.set_event_wake(id, Some(Arc::new(move || { let _ = tx.try_send(()); }))).unwrap();
        Self { host, id, wake }
    }

    fn open(&self, markup: String) -> TabHandle { self.host.open_html(self.id, tab(), markup, 0, 0).unwrap() }

    fn until(&self, expected: &[&str]) -> Vec<String> {
        // Each descendant starts a fresh executable, including its compiler
        // loader when running under the JIT. Bound inactivity, not tree depth.
        let mut last = 0;
        let mut progress = Instant::now();
        loop {
            let (seq, events) = self.host.poll_events(self.id, 0, usize::MAX).unwrap();
            if seq > last { last = seq; progress = Instant::now(); }
            let logs: Vec<_> = events.iter().filter_map(|e| match &e.kind {
                HostEventKind::ConsoleMessage { message, .. } => Some(message.clone()),
                HostEventKind::ProcessCrashed { frame_id, reason, .. } => panic!("frame {frame_id:?}: {reason}, events {events:?}"),
                _ => None,
            }).collect();
            if expected.iter().all(|l| logs.iter().any(|m| m == l)) { return logs; }
            if self.wake.recv_timeout(Duration::from_secs(30).saturating_sub(progress.elapsed())).is_err() {
                let tabs = self.host.list_tabs(self.id).unwrap();
                let trees: Vec<_> = tabs.iter().map(|t| self.host.frame_tree(self.id, t.tab_id)).collect();
                panic!("expected {expected:?}, saw {logs:?}, tabs {tabs:?}, trees {trees:?}");
            }
        }
    }
}

#[test]
fn w2a_universal_oopif_nested_and_sandboxed() {
    if std::env::args_os().any(|arg| arg == "--web-site-worker") {
        run_site_worker(|| {}).unwrap();
        return;
    }
    let host = browser();
    for site in ["a", "c"] {
        let ctx = Context::new(&host, false);
        let sandbox = if site == "c" {
            r#"src="https://a.test/opaque""#
        } else {
            r#"srcdoc="<script>onmessage=e=>{if(e.data==='reply')parent.postMessage('sandbox-ok','*')};parent.postMessage('opaque','*')</script>""#
        };
        let root = ctx.open(format!(r#"<script>onmessage = e => {{
            if (e.data === 'middle' || (e.data === 'opaque' && e.origin === 'null')) {{
                try {{ void e.source.document; console.log('leak') }} catch(err) {{ console.log(err.name) }}
                e.source.postMessage('reply','*')
            }} else console.log(e.data)
        }}</script><iframe width=300 height=160 src="https://b.test/{site}"></iframe>
        <iframe sandbox="allow-scripts" {sandbox}></iframe>"#));
        let logs = ctx.until(&["middle-ok", "leaf-ok", "sandbox-ok", "SecurityError"]);
        assert!(!logs.iter().any(|s| s == "leak"));
        let tree = host.frame_tree(ctx.id, root).unwrap();
        assert_eq!(tree.frames.len(), 4);
        assert_eq!(logs.iter().filter(|s| s.ends_with("-ok")).count(), 3);
        assert!(tree.frames.iter().any(|f| f.url == format!("https://{site}.test/leaf")
            && f.parent_frame_id.is_some_and(|id| id != tree.root_frame_id)));
        assert_eq!(tree.frames.iter().map(|n| n.process_incarnation).collect::<HashSet<_>>().len(), 4);
        assert_eq!(tree.frames.iter().filter(|n| n.origin.to_string() == "null").count(), 1);
        for f in tree.frames.iter().filter(|n| n.is_oopif) {
            let p = f.placement.expect("bound child");
            assert!(p.visible_clip_rect.width > 0. && p.visible_clip_rect.height > 0.);
            assert_eq!(p.transform_to_parent[15], 1.);
            assert_eq!(p.surface_id, f.surface_id);
        }
        host.navigate(ctx.id, root, "https://a.test/done".into()).unwrap();
        assert_eq!(host.frame_tree(ctx.id, root).unwrap().frames.len(), 1);
        assert_eq!(host.context_info(ctx.id).unwrap().process_count, 1);
        assert!(host.destroy_context(ctx.id).unwrap().is_clean());
    }
}

#[test]
fn w2a_sandboxed_ancestor_restricts_descendants() {
    let host = browser();
    let ctx = Context::new(&host, true);
    let root = ctx.open(r#"<script>onmessage=e=>console.log(e.data)</script>
        <iframe sandbox="allow-scripts" src="https://a.test/descendant"></iframe>"#.into());
    ctx.until(&["inherited:null"]);
    let tree = host.frame_tree(ctx.id, root).unwrap();
    assert_eq!(tree.frames.len(), 3);
    assert_eq!(tree.frames.iter().filter(|f| f.origin.to_string() == "null").count(), 2);
    assert_eq!(tree.frames.iter().map(|f| f.process_incarnation).collect::<HashSet<_>>().len(), 3);
    assert!(host.destroy_context(ctx.id).unwrap().is_clean());
}

#[test]
fn w2a_opfs_and_cache_storage_in_sandbox_track_fork_boundary() {
    let host = browser();
    let ctx = Context::new(&host, true);
    let write = |value| {
        ctx.open(format!(r#"<script>
            (async () => {{
                const root = await navigator.storage.getDirectory();
                const file = await root.getFileHandle('key', {{create:true}});
                const out = await file.createWritable();
                await out.write('{value}');
                await out.close();
                const c = await caches.open('docs');
                await c.put('/key',new Response('{value}'));
                console.log('saved:{value}');
            }})()
        </script>"#));
        ctx.until(&[&format!("saved:{value}")]);
    };
    write("before");
    let fork = host.fork_context(ctx.id, Default::default()).unwrap().fork_context_id;
    let child = Context::attach(&host, fork);
    write("after");
    for (context, expected) in [(&ctx, "after"), (&child, "before")] {
        context.open(r#"<script>
            (async () => {
                const root = await navigator.storage.getDirectory();
                const handle = await root.getFileHandle('key');
                const file = await handle.getFile();
                console.log('file:' + await file.text());
                const response = await caches.match('/key');
                console.log('read:' + await response.text());
            })()
        </script>"#.into());
        context.until(&[&format!("read:{expected}"), &format!("file:{expected}")]);
    }
    assert!(host.destroy_context(fork).unwrap().is_clean());
    assert!(host.destroy_context(ctx.id).unwrap().is_clean());
}

#[test]
fn w2a_window_open_coop_and_storage_event() {
    let host = browser();
    let ctx = Context::new(&host, false);
    let private = Context::new(&host, true);
    private.open("<script>onstorage = () => console.log('private-leak'); console.log('armed')</script>".into());
    private.until(&["armed"]);
    ctx.open(r#"<script>
        onstorage = () => console.log('source-leak');
        const w = window.open('https://a.test/popup','p1');
        console.log('live:' + (w !== null && w.closed === false));
        onmessage = e => {
            if(e.source !== w || e.origin !== 'https://a.test') return;
            if(e.data === 'ready') w.postMessage('ping', e.origin);
            if(e.data === 'pong') {
                console.log('round-trip');
                localStorage.setItem('k','v'); localStorage.setItem('k','v');
                window.open('https://a.test/coop','p2')
            }
        }
    </script>"#.into());
    let logs = ctx.until(&["live:true", "round-trip", "storage|k|true|v|https://a.test/", "no-opener:true"]);
    assert_eq!(logs.iter().filter(|s| s.starts_with("storage|")).count(), 1);
    assert!(!logs.iter().any(|s| s == "source-leak"));
    let tabs = host.list_tabs(ctx.id).unwrap();
    assert_eq!(tabs.len(), 3);
    let places: HashSet<_> = tabs.iter().map(|t|
        host.frame_tree(ctx.id, t.tab_id).unwrap().frames[0].process_incarnation).collect();
    assert_eq!(places.len(), 3, "the COOP popup needs its own renderer");
    assert!(!private.until(&["armed"]).iter().any(|s| s == "private-leak"));
    assert!(host.destroy_context(ctx.id).unwrap().is_clean());
    assert!(host.destroy_context(private.id).unwrap().is_clean());
}
