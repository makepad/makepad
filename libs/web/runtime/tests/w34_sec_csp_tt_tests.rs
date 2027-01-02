#![forbid(unsafe_code)]
//! What keeps one origin's script out of another's: the security check of the `Window` members,
//! per-origin storage keys of in-process frames, Content Security Policy and Trusted Types.

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);
const HOME: &str = "https://home.test/";
const EVIL: &str = "https://evil.test/";

/// A response: its address, its headers beyond the type, its body.
type Route<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str);

struct Tab {
    page: PageSession,
    console: Vec<String>,
}

impl Tab {
    /// Opens the first of `routes`.
    fn open(routes: &[Route<'_>]) -> Self {
        let mut mock = MockTransport::default();
        for (address, headers, body) in routes {
            let mut res = RawHttpResponse::new(200, body.as_bytes());
            let mime = if address.ends_with(".js") { "text/javascript" } else if address.ends_with(".css") { "text/css" } else { "text/html" };
            res.headers.push(("Content-Type".into(), mime.into()));
            res.headers.extend(headers.iter().map(|(k, v)| ((*k).into(), (*v).into())));
            mock.insert("GET", &Url::parse(address).unwrap(), res);
        }
        let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), mock);
        page.set_hosted_popups(true);
        let mut tab = Self { page, console: Vec::new() };
        tab.send(PageCommand::Navigate { url: routes[0].0.into() });
        let events = tab.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        tab.keep(events);
        tab
    }

    fn keep(&mut self, events: Vec<RuntimeEvent>) -> Option<(bool, String)> {
        let mut result = None;
        for event in events {
            match event {
                RuntimeEvent::Page(PageEvent::Console { message, .. }) => self.console.push(message),
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => result = Some((ok, value)),
                _ => {}
            }
        }
        result
    }

    fn send(&mut self, command: PageCommand) -> Option<(bool, String)> {
        let events = self.page.handle_command(command, &mut FixedTextMeasurer);
        self.keep(events)
    }

    fn eval(&mut self, source: &str) -> String {
        let (ok, value) = self.send(PageCommand::EvalJs { id: 1, source: source.into() }).expect("eval result");
        assert!(ok, "{value} while evaluating {source}");
        value
    }

    /// Lets the page run, animation frames included, until `source` is true.
    fn wait_for(&mut self, source: &str) {
        let until = Instant::now() + WAIT;
        while self.eval(source) != "true" {
            assert!(Instant::now() < until, "timed out waiting for {source}: {:?}", self.console);
            let events = self.page.tick(true, &mut FixedTextMeasurer);
            self.keep(events);
            std::thread::yield_now();
        }
    }
}

/// `attack(target)` calls every member of `Window` that other origins may not use on `target`,
/// and names those that did not refuse with a `SecurityError` of the attacker's own realm.
/// `later(target)` does it from promise jobs, with no script of the attacker on the stack.
const ATTACK: &str = "<script>
    const find = name => { for (let o = window; o; o = Object.getPrototypeOf(o)) { const d = Object.getOwnPropertyDescriptor(o, name); if (d) return d; } };
    const refused = e => e instanceof DOMException && e.name === 'SecurityError';
    const calls = target => {
        const list = [];
        for (const name of ['DOMMatrix', 'DOMPoint', 'DOMPointReadOnly', 'DOMRect', 'DOMQuad', 'Path2D', 'crypto', 'event', 'performance',
            'innerWidth', 'scrollX', 'name', 'document', 'self', 'navigator']) {
            const d = find(name);
            if (d?.get) list.push(['get ' + name, d.get.bind(target)]);
            if (d?.set) list.push(['set ' + name, d.set.bind(target, 'changed')]);
        }
        for (const value of [null, 'changed']) list.push(['set opener ' + value, find('opener').set.bind(target, value)]);
        const args = { requestAnimationFrame: [() => {}], matchMedia: ['all'], resizeTo: [1, 1], moveBy: [1, 1], open: ['', '_self'],
            setTimeout: ['leak()'], setInterval: ['leak()'], clearTimeout: [1], addEventListener: ['message', () => {}] };
        for (const name in args) list.push([name, window[name].bind(target, ...args[name])]);
        return list;
    };
    const attack = target => calls(target).filter(([, call]) => { try { call(); } catch (e) { return !refused(e); } return true; }).map(c => c[0]).join();
    const later = target => Promise.all(calls(target).map(([name, call]) => Promise.resolve().then(call).then(() => name, e => refused(e) ? '' : name)))
        .then(names => names.filter(Boolean).join());
</script>";

const LISTEN: &str = "<!doctype html><title>secret</title><script>
    var got = [], leaks = 0, leak = () => leaks++, opened = opener;
    addEventListener('message', e => got.push([e.data, e.origin, e.source === document.querySelector('iframe')?.contentWindow].join('|')));
</script>";

#[test]
fn window_members_refuse_the_window_of_another_origin() {
    // The attacker is the frame.
    let home = format!("{LISTEN}<iframe src='{EVIL}'></iframe>");
    let evil = format!("<!doctype html>{ATTACK}<script>
        const now = attack(parent);
        requestIdleCallback.call(parent, function () {{ 'use strict'; parent.postMessage('idle ' + (window === self), '*'); }});
        scrollTo.call(parent, 0, 10).then(() => 'scrolled', e => refused(e) ? '' : String(e)).then(scroll =>
            later(parent).then(jobs => parent.postMessage('now:' + now + ' jobs:' + jobs + ' scroll:' + scroll, '*')));
    </script>");
    let mut tab = Tab::open(&[(HOME, &[], &home), (EVIL, &[], &evil)]);
    tab.wait_for("got.length === 2");
    assert_eq!(tab.eval("got.sort().join()"), "idle true|https://evil.test|true,now: jobs: scroll:|https://evil.test|true");
    assert_eq!(tab.eval("[leaks, name, typeof performance, typeof event, Object.hasOwn(window, 'changed')].join()"), "0,,object,undefined,false");

    // The attacker is the page around it.
    let home = format!("<!doctype html>{ATTACK}<iframe src='{EVIL}'></iframe>");
    let mut tab = Tab::open(&[(HOME, &[], &home), (EVIL, &[], LISTEN)]);
    assert_eq!(tab.eval("attack(frames[0])"), "");
    tab.eval("later(frames[0]).then(names => window.jobs = 'jobs:' + names)");
    tab.wait_for("!!window.jobs");
    assert_eq!(tab.eval("jobs"), "jobs:");
}

#[test]
fn window_members_work_on_the_windows_of_their_own_origin() {
    let home = format!("{LISTEN}<iframe src='/inner.html'></iframe>");
    let mut tab = Tab::open(&[(HOME, &[], &home), (&format!("{HOME}inner.html"), &[], "<!doctype html>")]);
    assert_eq!(tab.eval("var w = frames[0], get = (name, t) => Object.getOwnPropertyDescriptor(window, name).get.call(t);
        [get('DOMMatrix', w).prototype === w.DOMMatrix.prototype, w.DOMMatrix.prototype !== DOMMatrix.prototype, get('crypto', w) === w.crypto, w.crypto !== crypto, get('performance', w) === w.performance,
         get('performance', null) === performance, get('event', w), matchMedia.call(w, 'all').matches].join()"), "true,true,true,true,true,true,,true");
    tab.eval("requestAnimationFrame.call(w, function () { got.push(this !== window) }); w.requestAnimationFrame(() => got.push('own'));
        w.opener = 5; Promise.resolve().then(w.postMessage.bind(window, 'bound', '*')); 0");
    tab.wait_for("got.length === 3");
    assert_eq!(tab.eval("[got.sort().join(), w.opener].join()"), "bound|https://home.test|true,own,true,5");
}

#[test]
fn script_of_a_replaced_document_keeps_its_own_origin() {
    // In the frame of another origin, such script once counted as the page's own.
    let home = format!("{LISTEN}<iframe src='{EVIL}'></iframe>");
    let evil = format!("<!doctype html><iframe src='/a.html'></iframe><script>
        const inner = document.querySelector('iframe');
        const attempt = f => {{ try {{ return 'read ' + f(); }} catch (e) {{ return e.name; }} }};
        inner.onload = () => {{
            const read = inner.contentWindow.eval('(w) => w.document.title');
            inner.onload = () => parent.postMessage([parent, inner.contentWindow, window].map(w => attempt(() => read(w))).join(), '*');
            inner.src = '{HOME}victim.html';
        }};
    </script><title>evil</title>");
    let mut tab = Tab::open(&[(HOME, &[], &home), (EVIL, &[], &evil), (&format!("{EVIL}a.html"), &[], "<!doctype html>"),
        (&format!("{HOME}victim.html"), &[], "<!doctype html><title>victim</title>")]);
    tab.wait_for("got.length === 1");
    assert_eq!(tab.eval("got.join()"), "SecurityError,SecurityError,read evil|https://evil.test|true");
}

/// `log` gets every violation of the document: `directive|blocked|sample|disposition|target`.
const VIOLATIONS: &str = "<!doctype html><head><script nonce=n>
    var log = [];
    document.addEventListener('securitypolicyviolation', e => log.push([e.effectiveDirective, e.blockedURI, e.sample, e.disposition, e.target.id || e.target.nodeName].join('|')));
    const add = (tag, set) => { const e = document.createElement(tag); e.onload = () => log.push(e.id + ' loaded'); e.onerror = () => log.push(e.id + ' failed'); Object.assign(e, set); document.head.append(e); return e; };
</script>";

#[test]
fn scripts_run_only_as_every_enforced_policy_allows() {
    let url = |path: &str| format!("{HOME}{path}");
    let script = |id: &str| format!("log.push('{id} ran')");
    // Two headers' policies must both allow; the third only reports.
    let policies: &[(&str, &str)] = &[("Content-Security-Policy", "script-src 'nonce-n' 'self' https://cdn.test/lib/ 'report-sample', script-src-elem * 'nonce-n'"),
        ("Content-Security-Policy-Report-Only", "script-src-elem 'nonce-n'")];
    let mut tab = Tab::open(&[(HOME, policies, VIOLATIONS), (&url("own.js"), &[], &script("own")), ("https://cdn.test/lib/a.js", &[], &script("lib")),
        ("https://cdn.test/other/a.js", &[], &script("other")), ("https://evil.test/a.js", &[], &script("evil"))]);
    tab.eval("add('script', { id: 'own', src: '/own.js' }); add('script', { id: 'lib', src: 'https://cdn.test/lib/a.js' });
        add('script', { id: 'other', src: 'https://cdn.test/other/a.js' }); add('script', { id: 'evil', src: 'https://evil.test/a.js' }); 0");
    tab.wait_for("log.filter(l => /loaded|failed/.test(l)).length === 4");
    assert_eq!(tab.eval("log.filter(l => !l.includes('|')).sort().join()"), "evil failed,lib loaded,lib ran,other failed,own loaded,own ran");
    assert_eq!(tab.eval("log.filter(l => l.includes('|enforce|')).sort().join()"),
        "script-src-elem|https://cdn.test/other/a.js||enforce|#document,script-src-elem|https://evil.test/a.js||enforce|#document");
    assert_eq!(tab.eval("log.filter(l => l.includes('|report|')).length"), "4");
}

#[test]
fn requests_in_the_clear_are_made_secure_or_refused() {
    let page = format!("{VIOLATIONS}<body>");
    for (policy, result) in [("block-all-mixed-content", "a failed,block-all-mixed-content|http://cdn.test/a.js||enforce|#document,0px"), ("upgrade-insecure-requests", "a loaded,secure,7px")] {
        let mut tab = Tab::open(&[(HOME, &[("Content-Security-Policy", policy)], &page), ("https://cdn.test/a.js", &[], "log.push('secure')"), ("http://cdn.test/a.js", &[], "log.push('clear')"),
            ("https://cdn.test/a.css", &[], "html { margin: 7px }"), ("http://cdn.test/a.css", &[], "html { margin: 5px }")]);
        tab.eval("add('script', { id: 'a', src: 'http://cdn.test/a.js' }); document.body.append(document.createElement('iframe'));
            frames[0].document.head.innerHTML = '<link rel=stylesheet href=http://cdn.test/a.css>'; var margin = () => frames[0].getComputedStyle(frames[0].document.documentElement).marginTop; 0");
        tab.wait_for("log.length === 2 && (!log.includes('secure') || margin() !== '0px')");
        assert_eq!(tab.eval("[...log.sort(), margin()].join()"), result);
    }
}

#[test]
fn inline_code_needs_a_nonce_a_hash_or_a_script_that_is_trusted_to_add_it() {
    let refused = "script-src-elem|inline||enforce|added";
    for (sources, result) in [("", refused), ("'unsafe-inline'", refused), ("'sha256-DyfV5ZhBpwCz1tgpKMtCAExH2/cap/3IagCindk95Co='", "inline"), ("'strict-dynamic'", "inline")] {
        let policy = format!("script-src 'nonce-n' {sources}");
        let mut tab = Tab::open(&[(HOME, &[("Content-Security-Policy", &policy)], VIOLATIONS)]);
        tab.eval("add('script', { id: 'added', text: `log.push('inline')` }); 0");
        tab.wait_for("log.length === 1");
        assert_eq!(tab.eval("log.join()"), result, "{policy}");
    }
}

/// What the document itself holds, and where script sends data, is checked too.
#[test]
fn markup_and_connections_answer_to_the_policy() {
    let policy: &[(&str, &str)] = &[("Content-Security-Policy", "default-src 'none'; script-src 'nonce-n'; base-uri 'none'; form-action 'none'")];
    let page = format!("{VIOLATIONS}<base href='https://evil.test/'><style>body {{ margin: 3px }}</style><script>log.push('markup ran')</script>
        <body onclick='log.push(1)'><iframe name=inner></iframe><form id=form action='/sent' target=inner></form>");
    let mut tab = Tab::open(&[(HOME, policy, &page), (&format!("{HOME}data"), &[], "data"), (&format!("{HOME}sent"), &[], "sent")]);
    tab.eval("document.body.click(); fetch('/data').catch(e => log.push(e.name)); form.submit(); 0");
    tab.wait_for("log.includes('TypeError') && log.some(l => l.startsWith('form-action'))");
    assert_eq!(tab.eval("[document.baseURI, getComputedStyle(document.body).marginTop].join()"), "https://home.test/,8px");
    assert_eq!(tab.eval("log.map(l => l.split('|').slice(0, 2).join(' ')).sort().join()"), "TypeError,base-uri https://evil.test/,connect-src https://home.test/data,form-action https://home.test/sent?,script-src-attr inline,script-src-elem inline,style-src-elem inline");
}

#[test]
fn policy_checks_socket_urls_after_resolution_and_preloads_by_destination() {
    let policy = &[("Content-Security-Policy", "script-src 'nonce-n'; style-src 'self'; connect-src 'none'")];
    let mut tab = Tab::open(&[(HOME, policy, VIOLATIONS), ("https://home.test/a.css", &[], ""), ("https://home.test/a.js", &[], "")]);
    tab.eval(r#"
        for (const [as, href] of [['script', '/a.js'], ['style', '/a.css']]) {
            const link = document.createElement('link');
            link.setAttribute('as', as); link.rel = 'preload'; link.href = href;
            link.onload = link.onerror = e => log.push(as + ':' + e.type);
            document.head.append(link);
        }
        const socket = new WebSocket('/channel');
        window.socketUrl = socket.url;
        socket.onerror = () => log.push('socket:error');
        fetchLater('/beacon', { activateAfter: 0 });
        0
    "#);
    tab.wait_for("log.length >= 6");
    assert_eq!(tab.eval("socketUrl"), "wss://home.test/channel");
    assert_eq!(tab.eval("log.map(l => l.split('|').slice(0, 2).join(' ')).sort().join()"),
        "connect-src https://home.test/beacon,connect-src https://home.test/channel,script-src-elem https://home.test/a.js,script:error,socket:error,style:load");
}

#[test]
fn style_sheets_of_the_page_are_made_secure() {
    let page = format!("{VIOLATIONS}<link rel=stylesheet href=https://cdn.test/a.css><link rel=stylesheet href=http://cdn.test/a.css><body>");
    let mut tab = Tab::open(&[(HOME, &[("Content-Security-Policy", "upgrade-insecure-requests")], &page), ("https://cdn.test/a.css", &[], "html { margin: 7px }"), ("http://cdn.test/a.css", &[], "html { margin: 5px }")]);
    assert_eq!(tab.eval("getComputedStyle(document.documentElement).marginTop"), "7px");
}

#[test]
fn a_style_sheet_that_is_allowed_keeps_what_script_adds_to_it() {
    let policy: &[(&str, &str)] = &[("Content-Security-Policy", "script-src 'nonce-n'; style-src 'sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU='")];
    let page = format!("{VIOLATIONS}<body><script nonce=n>const sheet = add('style').sheet; sheet.insertRule('body {{ margin: 2px }}')</script>");
    let mut tab = Tab::open(&[(HOME, policy, &page)]);
    assert_eq!(tab.eval("[getComputedStyle(document.body).marginTop, log, document.styleSheets.length, document.styleSheets[0]?.cssRules.length].join()"), "2px, loaded,1,1");
}

/// `getSelection` of another origin's window is refused as the other members are.
#[test]
fn a_selection_is_not_given_to_another_origin() {
    let mut tab = Tab::open(&[(HOME, &[], "<!doctype html><iframe src='https://evil.test/'></iframe>"), (EVIL, &[], LISTEN)]);
    // The initial about:blank is same-origin until the mock navigation commits.
    tab.wait_for("document.querySelector('iframe').contentDocument === null");
    tab.eval("var tried = (() => { try { return getSelection.call(frames[0]).constructor.name; } catch (e) { return e.name; } })(); 0");
    assert_eq!(tab.eval("tried"), "SecurityError");
}

#[test]
fn addresses_and_code_can_be_listed_by_their_hashes() {
    // The hashes of `/try.js` and of `1 + 1`.
    let policy: &[(&str, &str)] = &[("Content-Security-Policy", "script-src 'nonce-n' https: 'url-sha256-Xwb/UEyhUJMt40giVGeSioOzhzKbExRDqG4LGMpz89M=' 'eval-sha256-cvzllEegH0iLEWnS10JnnP4waol3LWf+8Bi8/pVDH2g='")];
    let mut tab = Tab::open(&[(HOME, policy, VIOLATIONS), (&format!("{HOME}try.js"), &[], "log.push('listed ' + eval('1 + 1'))"), (&format!("{HOME}other.js"), &[], "log.push('not listed')")]);
    tab.eval("add('script', { src: '/try.js' }); add('script', { src: '/other.js', id: 'other' }); try { eval('1 + 2') } catch (e) { log.push(e.name) }");
    tab.wait_for("log.length >= 5");
    assert_eq!(tab.eval("log.sort().join()"), " loaded,EvalError,listed 2,other failed,script-src-elem|https://home.test/other.js||enforce|#document,script-src|eval||enforce|#document");
}

#[test]
fn a_frame_that_asks_again_for_what_is_refused_does_not_hold_the_page_up() {
    let policy: &[(&str, &str)] = &[("Content-Security-Policy", "frame-src 'none'")];
    let mut tab = Tab::open(&[(HOME, policy, "<!doctype html><body><script>
        var loads = 0; const f = document.createElement('iframe');
        f.onload = () => { loads++; f.src = '/frame?' + loads; }; f.src = '/frame'; document.body.append(f);</script>")]);
    tab.wait_for("loads > 3");
}

#[test]
fn a_hint_needs_one_directive_that_lets_it() {
    for (images, result) in [("'none'", "default-src|https://home.test/a.png||enforce|#document,hint failed"), ("'self'", "")] {
        let policy = format!("default-src 'none'; script-src 'nonce-n'; base-uri *; img-src {images}");
        let policy: &[(&str, &str)] = &[("Content-Security-Policy", &policy)];
        let mut tab = Tab::open(&[(HOME, policy, VIOLATIONS), (&format!("{HOME}a.png"), &[], "")]);
        tab.eval("add('link', { id: 'hint', rel: 'prefetch', href: '/a.png' }); var done = false; setTimeout(() => done = true, 5); 0");
        tab.wait_for("done");
        assert_eq!(tab.eval("log.sort().join()"), result);
    }
}

#[test]
fn strings_compile_only_with_unsafe_eval() {
    let attempt = "var tried = [() => eval('1'), () => new Function('return 1')(), () => (0, eval)('1')].map(f => { try { return f(); } catch (e) { return e.name; } }).join()";
    for (policy, result) in [("script-src 'nonce-n' 'report-sample'", "EvalError,EvalError,EvalError"), ("script-src 'nonce-n' 'unsafe-eval'", "1,1,1"), ("default-src 'self'; script-src *", "EvalError,EvalError,EvalError"), ("img-src 'none'", "1,1,1")] {
        let policy: &[(&str, &str)] = &[("Content-Security-Policy", policy)];
        let page = format!("{VIOLATIONS}<script nonce=n src='/try.js'></script>");
        let mut tab = Tab::open(&[(HOME, policy, &page), (&format!("{HOME}try.js"), &[], attempt)]);
        assert_eq!(tab.eval("tried"), result, "{policy:?}");
    }
    // The violation names the code, and a timer's string is dropped rather than thrown over.
    let policy: &[(&str, &str)] = &[("Content-Security-Policy", "script-src 'nonce-n' 'self' 'report-sample'")];
    let page = format!("{VIOLATIONS}<script src='/late.js'></script>");
    let mut tab = Tab::open(&[(HOME, policy, &page), (&format!("{HOME}late.js"), &[], "setTimeout('log.push(1)'); setTimeout(() => log.push('done'), 5)")]);
    tab.wait_for("log.includes('done')");
    assert_eq!(tab.eval("log.join()"), "script-src|eval|log.push(1)|enforce|#document,done");
}

#[test]
fn a_meta_policy_and_one_taken_from_the_creator_hold_too() {
    let home = "<!doctype html><head><meta http-equiv=Content-Security-Policy content=\"script-src 'nonce-n'; frame-src 'self' blob: data:\"><script nonce=n>
        var log = []; addEventListener('message', e => log.push(e.data));
        document.addEventListener('securitypolicyviolation', e => log.push(e.effectiveDirective + ' ' + e.blockedURI));
        </script></head><body><script nonce=n>
        const frame = src => { const f = document.createElement('iframe'); f.src = src; document.body.append(f); return f; };
        onload = () => { frame('https://evil.test/'); frame(URL.createObjectURL(new Blob(['<script nonce=n>try { eval(`1`); parent.postMessage(`ran`, `*`) } catch (e) { parent.postMessage(e.name, `*`) }<\\/script>'], { type: 'text/html' }))); };
        </script>";
    let mut tab = Tab::open(&[(HOME, &[], home), (EVIL, &[], "<script>parent.postMessage('evil frame', '*')</script>")]);
    tab.wait_for("log.length >= 2");
    assert_eq!(tab.eval("log.sort().join()"), "EvalError,frame-src https://evil.test/");
}

#[test]
fn blob_document_keeps_its_creators_policy_across_a_different_navigator() {
    let home = r#"<!doctype html><body><iframe src="/creator"></iframe>
        <script>
        var result;
        onmessage = e => result = e.data;
        onload = () => {
            const target = document.createElement('iframe');
            target.src = frames[0].address + '#part';
            document.body.append(target);
        };
        </script>"#;
    let creator = r#"<!doctype html><script nonce=n>
        var address = URL.createObjectURL(new Blob([
            '<script nonce=n>try { eval("1"); parent.postMessage("ran", "*") } catch (e) { parent.postMessage(e.name, "*") }<\/script>'
        ], { type: 'text/html' }));
        </script>"#;
    let policy = &[("Content-Security-Policy", "script-src 'nonce-n'")];
    let mut tab = Tab::open(&[(HOME, &[], home), (&format!("{HOME}creator"), policy, creator)]);
    tab.wait_for("!!result");
    assert_eq!(tab.eval("result"), "EvalError");
}

#[test]
fn integrity_tells_nothing_about_a_response_the_page_may_not_read() {
    // sha256 of `var loaded = 1`; a digest that matches would otherwise confirm a guess.
    let digest = "sha256-eeySBFO5Dewq6UN8wW76iO/Su0F/DE09rUdWdpSQirk=";
    let open: &[(&str, &str)] = &[("Access-Control-Allow-Origin", "*")];
    let home = "<!doctype html><script>var log = [], note = e => log.push((e.target.id || 'parsed') + (e.type === 'load' ? ' loaded' : ' failed'));
        const add = (id, src, cors) => { const e = document.createElement('script'); e.onload = e.onerror = note; e.id = id;
            e.integrity = 'DIGEST'; if (cors) e.crossOrigin = ''; e.src = src; document.head.append(e); };
        add('own', '/a.js'); add('opaque', 'https://evil.test/closed.js'); add('cors', 'https://evil.test/open.js', true); add('closed', 'https://evil.test/closed.js', true);
        </script><script src=https://evil.test/open.js crossorigin integrity=DIGEST onload=note(event) onerror=note(event)></script>
        <script id=late async src=https://evil.test/closed.js integrity=DIGEST onload=note(event) onerror=note(event)></script><script>late.crossOrigin = ''</script>".replace("DIGEST", digest);
    let body = "var loaded = 1";
    let mut tab = Tab::open(&[(HOME, &[], &home), (&format!("{HOME}a.js"), &[], body), (&format!("{EVIL}closed.js"), &[], body), (&format!("{EVIL}open.js"), open, body)]);
    tab.wait_for("log.length === 6");
    assert_eq!(tab.eval("log.sort().join()"), "closed failed,cors loaded,late failed,opaque failed,own loaded,parsed loaded");
}

#[test]
fn trusted_types_are_asked_for_at_every_sink_and_kept_per_document() {
    let policy: &[(&str, &str)] = &[("Content-Security-Policy", "require-trusted-types-for 'script'; trusted-types a b 'allow-duplicates'")];
    let home = format!("{VIOLATIONS}<body><div id=box></div><iframe src='{EVIL}'></iframe>");
    let evil = "<!doctype html><script>trustedTypes.createPolicy('default', { createHTML: s => '<b>evil', createScript: s => 'evil' })</script>";
    let mut tab = Tab::open(&[(HOME, policy, &home), (EVIL, &[], evil)]);
    tab.eval("var attempt = f => { try { f(); return 'ok'; } catch (e) { return e.name; } }, box = document.getElementById('box'), script = document.createElement('script'), frame = document.createElement('iframe'),
        sinks = () => [() => box.innerHTML = '<i>', () => box.outerHTML = box.outerHTML, () => box.insertAdjacentHTML('beforeend', 'x'), () => document.write('x'), () => script.text = '1', () => script.textContent = '1', () => script.src = 'x',
            () => script.setAttribute('src', 'x'), () => box.setAttribute('onclick', '1'), () => frame.srcdoc = 'x', () => new Function('1'), () => setTimeout('1'), () => new DOMParser().parseFromString('x', 'text/html'),
            () => document.createRange().createContextualFragment('x'), () => new Worker('x'), () => box.setHTMLUnsafe('x'), () => navigator.serviceWorker.register].map(attempt).join(); 0");
    // Compiling a string is refused as Content Security Policy refuses it.
    let mut refused = ["TypeError"; 16];
    refused[10] = "EvalError";
    assert_eq!(tab.eval("sinks()"), format!("{},ok", refused.join(",")), "the default policy of a frame is none of the page's");
    assert_eq!(tab.eval("[eval({}) === undefined, attempt(() => trustedTypes.createPolicy('c', {})), attempt(() => trustedTypes.createPolicy('a', {})), attempt(() => trustedTypes.createPolicy('a', {}))].join()"), "false,TypeError,ok,ok");
    tab.eval("var p = trustedTypes.createPolicy('b', { createHTML: s => s, createScript: s => s, createScriptURL: s => s }); 0");
    assert_eq!(tab.eval("[attempt(() => box.innerHTML = p.createHTML('<u>')), box.innerHTML, eval(p.createScript('2')), trustedTypes.isHTML(p.createHTML('')), trustedTypes.isHTML({}), trustedTypes.emptyHTML + '', trustedTypes.getAttributeType('script', 'src'), trustedTypes.getPropertyType('div', 'innerHTML'), trustedTypes.getAttributeType('a', 'href')].join()"),
        "ok,<u></u>,2,true,false,,TrustedScriptURL,TrustedHTML,");
    tab.wait_for("log.length >= 17");
    assert_eq!(tab.eval("[log[0], log.find(l => l.startsWith('trusted-types'))].join()"), "require-trusted-types-for|trusted-types-sink|Element innerHTML|<i>|enforce|#document,trusted-types|trusted-types-policy|c|enforce|#document");
}

#[test]
fn dom_text_inserted_between_parser_writes_is_checked_at_script_preparation() {
    let mut tab = Tab::open(&[(HOME, &[("Content-Security-Policy", "require-trusted-types-for 'script'")], r#"<body>
        <script>
        window.ran = [];
        trustedTypes.createPolicy("default", {createHTML: x => x});
        for (const tag of ["", "svg"]) {
            document.write((tag ? "<svg>" : "") + "<script>ran.push('untrusted')");
            const scripts = document.querySelectorAll('script');
            scripts[scripts.length - 1].appendChild(document.createTextNode(";"));
            document.write("<\/script><script>ran.push('parsed')<\/script>" + (tag ? "</svg>" : ""));
        }
        </script>"#)]);
    assert_eq!(tab.eval("ran.join()"), "parsed,parsed");
}

#[test]
fn trusted_literals_require_template_identity_and_normalize_only_html() {
    let mut tab = Tab::open(&[(HOME, &[], "<!doctype html><body>")]);
    assert_eq!(tab.eval(r#"
        const fake = Object.freeze(Object.assign(["abc"], { raw: Object.freeze(["abc"]) }));
        const fails = fn => { try { fn(); return false } catch (e) { return e instanceof TypeError } };
        [TrustedHTML.fromLiteral`<i>`, TrustedScript.fromLiteral`<i>`, TrustedScriptURL.fromLiteral`/x`,
         fails(() => TrustedHTML.fromLiteral(fake)), fails(() => TrustedScript.fromLiteral`x${1}`)].join()
    "#), "<i></i>,<i>,/x,true,true");
}

#[test]
fn function_policy_sees_the_whole_dynamic_source_once() {
    let policy: &[(&str, &str)] = &[("Content-Security-Policy", "require-trusted-types-for 'script'")];
    let mut tab = Tab::open(&[(HOME, policy, "<!doctype html><body>")]);
    assert_eq!(tab.eval(r#"
        const sources = [];
        trustedTypes.createPolicy('default', {createScript: s => { sources.push(s); return s }});
        const f = new Function("x", "y", "return x + y");
        [sources.length, sources[0] === f.toString(), f(1,2)].join()
    "#), "1,true,3");
}

#[test]
fn trusted_type_checks_follow_attribute_conversion_and_precede_ownership_checks() {
    let policy = &[("Content-Security-Policy", "require-trusted-types-for 'script'; trusted-types default checked bad?name")];
    let mut tab = Tab::open(&[(HOME, policy, VIOLATIONS)]);
    tab.eval("var p = trustedTypes.createPolicy('checked', { createScript: s => s }),
        a = document.createElement('div'), b = document.createElement('div');
        a.setAttribute('onclick', p.createScript('first'));
        var attr = a.attributes[0], attempt = f => { try { f(); return 'ok' } catch (e) { return e.name } }");
    assert_eq!(tab.eval("[attempt(() => b.setAttributeNode(attr)), attempt(() => a.attributes.setNamedItem(attr)),
        attempt(() => trustedTypes.createPolicy('bad?name', {}))].join()"), "TypeError,TypeError,TypeError");
    tab.eval("trustedTypes.createPolicy('default', { createScript: s => 'checked_' + s, createHTML: s => s })");
    assert_eq!(tab.eval("attr.value = p.createScript('next'); b.setHTMLUnsafe(null);
        [a.getAttribute('onclick'), b.textContent].join()"), "checked_next,null");
}

#[test]
fn javascript_links_and_location_writes_each_use_their_own_initiator() {
    let policy = &[("Content-Security-Policy", "require-trusted-types-for 'script'")];
    let child = r#"<!doctype html><script>
        trustedTypes.createPolicy('default', {createScript: s => s.replace('raw', 'checked')});
        </script><a href="javascript:void parent.got.push('raw link')" target="_self">link</a>"#;
    let mut tab = Tab::open(&[
        (HOME, &[], "<!doctype html><script>var got = []</script><iframe src='/child'></iframe>"),
        (&format!("{HOME}child"), policy, child),
    ]);
    tab.eval(r#"frames[0].document.querySelector('a').click();
        frames[0].location = "javascript:void parent.got.push('raw location')";"#);
    tab.wait_for("got.length === 2");
    assert_eq!(tab.eval("got.join()"), "checked link,raw location");
}

#[test]
fn observed_parser_script_text_needs_trusted_types_after_an_edit() {
    let policy = &[("Content-Security-Policy", "require-trusted-types-for 'script'")];
    let html = "<!doctype html><body><script>
        var ran = [];
        new MutationObserver(() => {
            const target = document.querySelector('#edit');
            if (target && !target.dataset.changed) {
                target.dataset.changed = 'yes';
                target.firstChild.data = \"ran.push('untrusted')\";
            }
        }).observe(document.body, { childList: true });
        </script><script id=edit>ran.push('original')</script><script>ran.push('next')</script>";
    let mut tab = Tab::open(&[(HOME, policy, html)]);
    assert_eq!(tab.eval("ran.join()"), "next");
}

#[test]
fn script_preparation_uses_checked_text_and_observes_policy_edits() {
    let mut tab = Tab::open(&[(HOME, &[], "<!doctype html><body>")]);
    tab.eval(r#"var calls = [], script = document.createElement('script');
        document.head.insertAdjacentHTML('beforeend', `<meta http-equiv="Content-Security-Policy" content="require-trusted-types-for 'script'">`);
        trustedTypes.createPolicy('default', {createScript: (code, type, sink) => {
            calls.push(sink);
            if (code === 'module') script.type = 'module';
            return "calls.push('checked')";
        }});
        Object.getOwnPropertyDescriptor(Node.prototype, 'textContent').set.call(script, 'module');"#);
    assert_eq!(tab.eval("calls.length"), "0");
    assert_eq!(tab.eval("document.body.appendChild(script); calls.join()"), "HTMLScriptElement text");
    tab.wait_for("calls.length === 2");
    assert_eq!(tab.eval("[calls, script.text].join()"), "HTMLScriptElement text,checked,module");
    assert_eq!(tab.eval("var svg = document.createElementNS('http://www.w3.org/2000/svg', 'script');
        try { svg.href.baseVal = 's.js'; 'accepted' } catch (e) { e.name }"), "TypeError");
}

#[test]
fn the_default_policy_decides_what_untrusted_code_becomes() {
    let policy: &[(&str, &str)] = &[("Content-Security-Policy", "require-trusted-types-for 'script'")];
    let home = format!("{VIOLATIONS}<body><iframe src='/inner.html'></iframe>");
    let mut tab = Tab::open(&[(HOME, policy, &home), (&format!("{HOME}inner.html"), &[], "<!doctype html><div id=free></div>")]);
    tab.eval("var ran = [], asked = [], attempt = f => { try { f(); return 'ok'; } catch (e) { return e.message; } }, handler = document.createAttribute('onclick'), box = document.createElement('div'); location = 'javascript:ran.push(1)'; 0");
    tab.wait_for("log.length === 1");
    assert_eq!(tab.eval("[ran, log[0]].join()"), ",require-trusted-types-for|trusted-types-sink|Location href|ran.push(1)|enforce|#document");
    tab.eval("trustedTypes.createPolicy('default', { createScript: (code, type, sink) => { if (code) asked.push(type + ' ' + sink + ' ' + code);
        if (code === 'throw') throw new Error('of the policy'); return code === 'no' ? null : code.replace('1', '2'); } }); box.setAttributeNode(handler); location = 'javascript:ran.push(1)'; 0");
    tab.wait_for("ran.length === 1");
    assert_eq!(tab.eval("[attempt(() => handler.nodeValue = 'no'), attempt(() => handler.textContent = 'throw'), attempt(() => handler.nodeValue = 'f(1)'), box.getAttribute('onclick'), attempt(() => eval('1'))].join()"),
        "Element onclick requires 'TrustedScript' assignment,of the policy,ok,f(2),eval requires 'TrustedScript' assignment");
    assert_eq!(tab.eval("[ran, asked.slice(0, 2)].join()"), "2,TrustedScript Location href ran.push(1),TrustedScript Element onclick no");
    // An element answers to its own document, whoever touches it.
    assert_eq!(tab.eval("[attempt(() => frames[0].free.innerHTML = '<i>'), attempt(() => document.adoptNode(frames[0].free).innerHTML = '<i>')].join()"), "ok,Element innerHTML requires 'TrustedHTML' assignment");
}

#[test]
fn an_opener_policy_cuts_the_window_off_from_its_opener() {
    let coop: &[(&str, &str)] = &[("Cross-Origin-Opener-Policy", "same-origin")];
    let odd: &[(&str, &str)] = &[("Cross-Origin-Opener-Policy", "same-origin ; report-to=\"a\"")];
    let child = "<!doctype html><title>child</title><script>const c = new BroadcastChannel('c'); c.onmessage = () => c.postMessage([!!opener, name, closed, window === top, !!window.open('', 'home')?.got].join()); c.postMessage('up')</script>";
    let home = "<!doctype html><iframe name=home></iframe><script>var got = []; const c = new BroadcastChannel('c'); c.onmessage = e => got.push(e.data);
        var show = w => [w.closed, w.length, (() => { try { return typeof w.document; } catch (e) { return e.name; } })(), w === w.window].join();</script>";
    let mut tab = Tab::open(&[(HOME, &[], home), (&format!("{HOME}plain"), &[], child), (&format!("{HOME}coop"), coop, child), (&format!("{HOME}odd"), odd, child)]);
    tab.eval("var w = open('/plain', 'kid'), l = w.location; 0");
    tab.wait_for("got.length === 1");
    assert_eq!(tab.eval("show(w)"), "false,0,object,true");
    tab.eval("got = []; c.postMessage(1); 0");
    tab.wait_for("got.length === 1");
    assert_eq!(tab.eval("got.join()"), "true,kid,false,true,false");
    // A malformed header says nothing.
    tab.eval("got = []; w.location = '/odd'; 0");
    tab.wait_for("got.length === 1");
    assert_eq!(tab.eval("show(w)"), "false,0,object,true");
    // The same window, sent to a document that asks to be alone.
    tab.eval("got = []; w.location = '/coop'; 0");
    tab.wait_for("got.length === 1");
    assert_eq!(tab.eval("[show(w), (() => { try { return l.href; } catch (e) { return e.name; } })()].join()"), "true,0,SecurityError,true,SecurityError");
    tab.eval("got = []; w.postMessage('x', '*'); c.postMessage(1); 0");
    tab.wait_for("got.length === 1");
    assert_eq!(tab.eval("got.join()"), "false,,false,true,false");
}

/// Posts the paths of the objects a frame gets from the platform that are of another window's
/// realm, the `Function` behind which would run code there, and what its storage holds.
const REACH: &str = "<!doctype html><script>
    const seen = new Set, leaks = [];
    const root = v => { for (let p; (p = Object.getPrototypeOf(v)); ) v = p; return v; };
    const crawl = (path, v, depth) => {
        if (Object(v) !== v || seen.has(v)) return;
        seen.add(v);
        const top = root(v);
        if (top !== Object.prototype && Object.hasOwn(top, 'hasOwnProperty')) return leaks.push(path);
        for (let o = v; depth && o && o !== Object.prototype; o = Object.getPrototypeOf(o)) for (const key of Reflect.ownKeys(o)) {
            const d = Object.getOwnPropertyDescriptor(o, key), at = path + '.' + String(key);
            for (const part of [d.value, d.get, d.set]) crawl(at, part, depth - 1);
            if (d.get) { try { crawl(at, d.get.call(v), depth - 1); } catch (e) { crawl(at + ' throws', e, 0); } }
        }
    };
    const directory = () => navigator.storage.getDirectory(), workers = navigator.serviceWorker, names = [];
    const probes = {
        caches: async () => { const c = await caches.open('evil'); await c.add('/x.js'); names.push(...await caches.keys()); return [caches, c, await caches.match('/x.js'), await c.keys(), await c.matchAll()]; },
        cacheBad: () => caches.open('evil').then(c => c.add('ftp://x/')).catch(e => e),
        files: async () => { const d = await directory(), f = await d.getFileHandle('evil', { create: true }), all = d.entries(); for await (const [name] of d) names.push(name); return [d, f, all, await all.next(), await f.createWritable()]; },
        fileMissing: async () => (await directory()).getFileHandle('none').catch(e => e),
        locks: () => new Promise(yes => navigator.locks.request('evil', async lock => { const q = await navigator.locks.query(); names.push(...q.held.map(l => l.name)); yes([navigator.locks, lock, q]); })),
        lockBad: () => navigator.locks.request('-l', () => {}).catch(e => e),
        workers: async () => { const all = await workers.getRegistrations(); names.push(all.length, workers.controller); return [workers, all, workers.ready]; }, register: () => workers.register('/sw.js').catch(e => e),
        types: () => { const p = trustedTypes.createPolicy('p', { createHTML: s => s }); return [trustedTypes, p, p.createHTML('x'), trustedTypes.emptyScript]; },
        geometry: () => [new DOMRect, DOMRect.fromRect({}), new DOMMatrix().inverse(), new DOMQuad().p1, new DOMPoint().toJSON()],
        refused: () => { try { parent.document } catch (e) { return e } },
        blob: () => { names.push(URL.createObjectURL(new Blob(['x'])).split('/').slice(0, 3).join('/')); },
    };
    onload = async () => {
        for (const name in probes) {
            const promise = probes[name](); crawl(name, promise, 1);
            const value = await promise; crawl(name, value, 2);
            if (Array.isArray(value)) value.forEach((v, i) => crawl(name + i, v, 2));
        }
        parent.postMessage('leaks:' + leaks + ' names:' + names, '*');
    };
</script>";

#[test]
fn a_frame_has_storage_and_objects_of_its_own_origin_only() {
    let home = format!("{LISTEN}<script>(async () => {{
        await caches.open('home'); await (await navigator.storage.getDirectory()).getFileHandle('home', {{ create: true }});
        navigator.locks.request('home', () => new Promise(() => {{ const f = document.createElement('iframe'); f.src = '{EVIL}'; document.body.append(f); }}));
    }})()</script><body>");
    let mut tab = Tab::open(&[(HOME, &[], &home), (EVIL, &[], REACH), (&format!("{EVIL}x.js"), &[], "x")]);
    tab.wait_for("got.length === 1");
    assert_eq!(tab.eval("got.join()"), "leaks: names:evil,evil,evil,0,,blob:https://evil.test|https://evil.test|true");
    // Nor does the page see what the frame stored.
    tab.eval("got = []; (async () => { const names = await caches.keys(); for await (const [name] of await navigator.storage.getDirectory()) names.push(name); got.push(names.join()); })(); 0");
    tab.wait_for("got.length === 1");
    assert_eq!(tab.eval("got[0]"), "home,home");
}

#[test]
fn selection_and_csp_review_security_regressions() {
    // 1. Cross-origin getSelection throws SecurityError, and a detached same-origin child
    // inside a cross-origin iframe returns null instead of falling back to the victim top doc.
    let evil = "<!doctype html><script>
        onload = () => {
            let xorig = 'ok';
            try { getSelection.call(parent); } catch (e) { xorig = e.name; }
            const f = document.createElement('iframe');
            document.body.append(f);
            const w = f.contentWindow;
            f.remove();
            const detached = getSelection.call(w);
            parent.postMessage([xorig, detached === null].join('|'), '*');
        };
    </script>";
    let home = format!("{LISTEN}<body><p id=secret>victim</p><iframe src='{EVIL}'></iframe>");
    let mut tab = Tab::open(&[(HOME, &[], &home), (EVIL, &[], evil)]);
    tab.wait_for("got.length === 1");
    assert_eq!(tab.eval("got[0]"), "SecurityError|true|https://evil.test|true");

    // 2. trusted-types 'none' must never allow a policy literally named "'none'".
    let tt_none: &[(&str, &str)] = &[("Content-Security-Policy", "trusted-types 'none'")];
    let mut tab = Tab::open(&[(HOME, tt_none, "<!doctype html><body>")]);
    assert_eq!(tab.eval("(() => { try { trustedTypes.createPolicy(\"'none'\", { createHTML: s => s }); return 'bypass'; } catch (e) { return e.name; } })()"), "TypeError");

    // 3. CSP source matching edge cases: path prefix, empty url-hash, explicit wss vs https, port 80->443.
    let csp_edge: &[(&str, &str)] = &[(
        "Content-Security-Policy",
        "script-src 'nonce-n' 'url-sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=' https://home.test/lib/; img-src wss://home.test http://home.test:80",
    )];
    let mut tab = Tab::open(&[
        (HOME, csp_edge, VIOLATIONS),
        (&format!("{HOME}blocked.js"), &[], "window.ranBlocked = 1;"),
        (&format!("{HOME}lib"), &[], "window.ranLib = 1;"),
        (&format!("{HOME}a.png"), &[], ""),
        ("http://home.test:443/b.png", &[], ""),
    ]);
    tab.eval("add('script', { type: 'module', src: '/blocked.js', id: 'm' }); add('script', { src: '/lib', id: 'l' }); add('img', { src: 'https://home.test/a.png', id: 'i1' }); add('img', { src: 'http://home.test:443/b.png', id: 'i2' }); 0");
    tab.wait_for("log.filter(l => l.includes('|enforce|')).length >= 2");
    assert_eq!(tab.eval("[!!window.ranBlocked, !!window.ranLib].join()"), "false,false");
    assert_eq!(tab.eval("log.some(l => l.startsWith('script-src-elem|https://home.test/lib|'))"), "true");
    assert_eq!(tab.eval("log.some(l => l.startsWith('script-src-elem|https://home.test/blocked.js|'))"), "true");
}
