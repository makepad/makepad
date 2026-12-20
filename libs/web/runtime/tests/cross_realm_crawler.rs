//! The cross-realm crawler: every WebIDL interface the page's realm installed is exercised from a
//! frame's realm (its interface object, constructor, static and prototype members, and the
//! members of an instance of each prototype the crawl reaches), and nothing script gets back
//! there (results, exceptions, resolutions and rejections) has a prototype of the page's realm.
//! The denominators come from the runtime's own interface table.

#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::collections::HashMap;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Installed interfaces no window exposes by name. Each is reached through the members that
/// return its objects, and none may become exposed or appear without being listed here.
const UNEXPOSED: &[&str] = &["CSSStyleDeclarationBase", "FormData Iterator", "Headers Iterator", "IDB event path",
    "PairIterator", "ReadableStream AsyncIterator", "URLSearchParams Iterator"];

/// The crawl, run in the frame's realm with the installed names as its argument. Operations are
/// called without arguments; those that would navigate, open dialogs or windows, rewrite or
/// empty the document, or repeat forever are skipped and counted as `denied`.
const CRAWLER: &str = r#"(names => {
    'use strict';
    const W = self, P = parent, D = document;
    const FRAME_OP = Object.prototype, ROOT_OP = P.Object.prototype, FramePromise = Promise;
    const getProto = Object.getPrototypeOf, ownKeys = Reflect.ownKeys, gopd = Object.getOwnPropertyDescriptor, apply = Reflect.apply;
    const then = Promise.prototype.then;
    const DENY = new Set(['alert', 'confirm', 'prompt', 'print', 'open', 'close', 'stop', 'write', 'writeln', 'reload',
        'assign', 'replace', 'back', 'forward', 'go', 'pushState', 'replaceState', 'submit', 'requestSubmit', 'click',
        'showModal', 'showPicker', 'requestFullscreen', 'webkitRequestFullscreen', 'webkitRequestFullScreen',
        'exitFullscreen', 'webkitExitFullscreen', 'webkitCancelFullScreen', 'requestPointerLock', 'exitPointerLock',
        'setInterval', 'remove', 'replaceWith', 'replaceChildren', 'setHTMLUnsafe', 'setHTML', 'moveTo', 'moveBy',
        'resizeTo', 'resizeBy', 'getUserMedia', 'getDisplayMedia', 'requestPermission', 'share', 'vibrate',
        'sendBeacon', 'showOpenFilePicker', 'showSaveFilePicker', 'showDirectoryPicker']);
    // Members that return another window's objects by definition.
    const CROSS = new Set(['parent', 'top', 'opener', 'frameElement']);
    const SKIP_OWN = new Set(['JSON', 'Math', 'Reflect', 'Atomics', 'Intl', 'console'].map(name => W[name]));
    const r = { installed: names.length, exposed: 0, exercised_interfaces: 0, members: 0, exercised_members: 0,
        denied: 0, constructed: 0, crawled_protos: 0, checked: 0, resolved: 0, rejected: 0, leaks: 0,
        internal: [], unexercised: [], leak_sites: [] };
    const isObj = v => (typeof v === 'object' && v !== null) || typeof v === 'function' || (typeof v === 'undefined' && v !== undefined);
    const protoOf = x => { try { return getProto(x); } catch (e) { return undefined; } };
    function realmOf(x) {
        let p = x;
        for (let i = 0; i < 256; i++) {
            const q = protoOf(p);
            if (q === undefined) return 'opaque';
            if (q === null) return p === FRAME_OP ? 'frame' : p === ROOT_OP ? 'root' : 'none';
            p = q;
        }
        return 'deep';
    }
    function check(where, v) {
        if (!isObj(v)) return false;
        r.checked++;
        const realm = realmOf(v);
        if (realm === 'root') {
            r.leaks++;
            if (r.leak_sites.length < 200) r.leak_sites.push(where);
        }
        return realm === 'frame';
    }
    const queued = new Set(), queue = [];
    function take(where, v, threw) {
        if (!check(where, v) || threw) return;
        if (v instanceof FramePromise) {
            apply(then, v, [x => { r.resolved++; take(where + ' resolved', x, false); },
                e => { r.rejected++; take(where + ' rejected', e, true); }]);
        } else if (!queued.has(v)) {
            queued.add(v);
            queue.push(v);
        }
    }
    const nameOf = key => typeof key === 'symbol' ? key.description : key;
    function invoke(where, target, holder, key) {
        const d = gopd(holder, key);
        if (!d) return 'none';
        let fn;
        if (d.get) {
            if (CROSS.has(nameOf(key))) return 'denied';
            fn = d.get;
        } else if (typeof d.value === 'function') {
            if (DENY.has(nameOf(key))) return 'denied';
            fn = d.value;
        } else {
            return 'none';
        }
        let v, threw = false;
        try { v = apply(fn, target, []); } catch (e) { v = e; threw = true; }
        take(where, v, threw);
        return 'ran';
    }
    const callable = (o, key) => { const d = gopd(o, key); return !!d && (!!d.get || typeof d.value === 'function'); };
    const memberKeys = o => ownKeys(o).filter(k => k !== 'constructor' && (typeof k === 'string' || k === Symbol.iterator
        || k === Symbol.asyncIterator) && callable(o, k));
    const STATIC = new Set(['prototype', 'length', 'name']);

    // Each installed interface: the frame's own copy, its constructor, and every member, with
    // the prototype itself as the receiver of the prototype's.
    for (const name of names) {
        let C, F;
        try { C = P[name]; } catch (e) {}
        if (typeof C !== 'function' || !isObj(C.prototype)) { r.internal.push(name); continue; }
        r.exposed++;
        try { F = W[name]; } catch (e) {}
        if (typeof F !== 'function' || F === C || !isObj(F.prototype) || F.prototype === C.prototype
            || realmOf(F) !== 'frame' || realmOf(F.prototype) !== 'frame') {
            r.unexercised.push(name + ' (no copy of its own)');
            continue;
        }
        let v, threw = false;
        try { v = new F(); } catch (e) { v = e; threw = true; }
        r.constructed++;
        take(name + ' constructor', v, threw);
        let missed = 0;
        for (const [holder, label] of [[F, name + '.'], [F.prototype, name + '.prototype.']]) {
            for (const key of memberKeys(holder)) {
                if (holder === F && STATIC.has(key)) continue;
                r.members++;
                const how = invoke(label + String(key), holder, holder, key);
                if (how === 'denied') r.denied++;
                else if (how === 'ran') r.exercised_members++;
                else missed++;
            }
        }
        if (missed) r.unexercised.push(name + ' (' + missed + ' members)');
        else r.exercised_interfaces++;
    }

    // Instances: the members of each prototype run once, on the first object reached that has it.
    // The window and its namespaces have operations of their own; other plain objects are data.
    const crawled = new Set(), namespaces = new Set();
    function crawlOwn(x) {
        for (const key of ownKeys(x)) {
            const d = gopd(x, key);
            if (!d) continue;
            const name = nameOf(key);
            if (d.get) {
                if (!CROSS.has(name)) invoke('own ' + String(key), x, x, key);
            } else if (typeof d.value === 'function') {
                if (/^[a-z]/.test(name) && !DENY.has(name)) invoke('own ' + name, x, x, key);
            } else {
                if (x === W && isObj(d.value) && protoOf(d.value) === FRAME_OP && !SKIP_OWN.has(d.value)) namespaces.add(d.value);
                take('own ' + String(key), d.value, false);
            }
        }
    }
    function crawl(x) {
        const proto = protoOf(x);
        if (x === W || namespaces.has(x)) crawlOwn(x);
        else if (proto === FRAME_OP || proto === null) {
            for (const key of ownKeys(x)) { const d = gopd(x, key); if (d && !d.get) take('data ' + String(key), d.value, false); }
        }
        for (let o = proto; o && o !== FRAME_OP; o = protoOf(o)) {
            if (crawled.has(o)) continue;
            crawled.add(o);
            r.crawled_protos++;
            let tag = '?';
            try { tag = String(o[Symbol.toStringTag] || '?'); } catch (e) {}
            for (const key of memberKeys(o)) invoke(tag + ' instance .' + String(key), x, o, key);
        }
    }
    const seed = f => { let v; try { v = f(); } catch (e) { return; } take('seed ' + f, v, false); };
    seed(() => W);
    seed(() => D);
    const HTML = ('a abbr address area article aside audio b base bdi bdo blockquote br button canvas caption cite code col '
        + 'colgroup data datalist dd del details dfn dialog div dl dt em embed fieldset figcaption figure footer form h1 '
        + 'header hgroup hr i iframe img input ins kbd label legend li link main map mark menu meta meter nav noscript object '
        + 'ol optgroup option output p picture pre progress q rp rt ruby s samp search script section select slot small source '
        + 'span strong style sub summary sup table tbody td template textarea tfoot th thead time title tr track u ul var video '
        + 'wbr marquee frameset frame font dir unknown-tag').split(' ');
    const SVG = ('svg g path rect circle ellipse line polyline polygon text tspan textPath defs use symbol image marker mask '
        + 'pattern clipPath linearGradient radialGradient stop filter feBlend feColorMatrix feComponentTransfer feComposite '
        + 'feConvolveMatrix feDiffuseLighting feDisplacementMap feDistantLight feDropShadow feFlood feFuncA feFuncB feFuncG '
        + 'feFuncR feGaussianBlur feImage feMerge feMergeNode feMorphology feOffset fePointLight feSpecularLighting '
        + 'feSpotLight feTile feTurbulence foreignObject switch view metadata desc animate animateMotion animateTransform set '
        + 'mpath a script style title').split(' ');
    for (const tag of HTML) seed(() => D.createElement(tag));
    for (const tag of SVG) seed(() => D.createElementNS('http://www.w3.org/2000/svg', tag));
    for (const tag of ['math', 'mi', 'mrow']) seed(() => D.createElementNS('http://www.w3.org/1998/Math/MathML', tag));
    for (const f of [() => D.createTextNode('t'), () => D.createComment('c'), () => D.createDocumentFragment(),
        () => D.createAttribute('a'), () => D.createCDATASection('x'), () => D.createProcessingInstruction('x', 'y'),
        () => D.createRange(), () => D.implementation, () => D.implementation.createHTMLDocument('d'),
        () => D.implementation.createDocument(null, 'x'), () => D.doctype, () => new MessageChannel().port1,
        () => new Headers([['a', 'b']]).entries(), () => new URLSearchParams('a=b').keys(),
        () => new Blob(['blob']), () => new Response('body'), () => new ReadableStream().values(),
        () => D.documentElement, () => D.head, () => D.body]) seed(f);
    function drain() { while (queue.length) crawl(queue.shift()); }
    drain();
    r.drain = drain;
    return r;
})"#;

fn session(html: &str) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(480., 320.), RuntimeConfig::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer)
        .into_iter().find_map(|event| match event {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "{value}");
                Some(value)
            }
            _ => None,
        }).expect("script result")
}

/// Runs the host's tasks, timers and frames until the settlements started so far are in.
fn settle(page: &mut PageSession) {
    for _ in 0..6 {
        page.advance_time(Duration::from_millis(20), true, &mut FixedTextMeasurer);
    }
}

fn counts(report: &str) -> HashMap<&str, usize> {
    report.lines().next().unwrap_or_default().split(' ').filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k, v.parse().unwrap_or(usize::MAX))).collect()
}

#[test]
fn every_installed_interface_stays_in_the_frame_realm() {
    let started = Instant::now();
    let mut page = session("<!doctype html><body><iframe></iframe>");
    let installed = page.installed_interfaces();
    assert!(!installed.is_empty());
    let names = installed.iter().map(|n| format!("{n:?}")).collect::<Vec<_>>().join(",");
    let loaded = started.elapsed();
    eval(&mut page, &format!("var crawl = document.querySelector('iframe').contentWindow.eval({CRAWLER:?})([{names}])"));
    let crawled = started.elapsed();
    settle(&mut page);
    eval(&mut page, "crawl.drain()");
    settle(&mut page);
    let report = eval(&mut page, "const keys = ['installed', 'exposed', 'exercised_interfaces', 'members', \
        'exercised_members', 'denied', 'constructed', 'crawled_protos', 'checked', 'resolved', 'rejected', 'leaks']; \
        [keys.map(k => k + '=' + crawl[k]).join(' '), 'internal: ' + crawl.internal.join(','), \
        'unexercised: ' + crawl.unexercised.join(','), 'leaks:\\n' + crawl.leak_sites.join('\\n')].join('\\n')");
    let c = counts(&report);
    let mut unexposed: Vec<&str> = report.lines().find_map(|l| l.strip_prefix("internal: ")).unwrap_or_default()
        .split(',').filter(|s| !s.is_empty()).collect();
    unexposed.sort_unstable();
    let mut documented = UNEXPOSED.to_vec();
    documented.sort_unstable();
    eprintln!("cross_realm_crawler: installed_interfaces={} exposed={} exercised_interfaces={} installed_members={} \
        exercised_members={} denied_members={} constructed={} crawled_protos={} checked_objects={} \
        async_resolutions={} async_rejections={} realm_leaks={} load_ms={} crawl_ms={} total_ms={}",
        installed.len(), c["exposed"], c["exercised_interfaces"], c["members"], c["exercised_members"], c["denied"],
        c["constructed"], c["crawled_protos"], c["checked"], c["resolved"], c["rejected"], c["leaks"],
        loaded.as_millis(), (crawled - loaded).as_millis(), started.elapsed().as_millis());
    assert_eq!(c["installed"], installed.len(), "{report}");
    assert_eq!(unexposed, documented, "{report}");
    assert_eq!(c["exposed"] + unexposed.len(), installed.len(), "{report}");
    assert!(c["exposed"] > 0, "{report}");
    assert_eq!(c["exercised_interfaces"], c["exposed"], "{report}");
    assert!(c["exercised_members"] > 0, "{report}");
    assert_eq!(c["exercised_members"] + c["denied"], c["members"], "{report}");
    assert!(c["resolved"] > 0 && c["rejected"] > 0, "{report}");
    assert_eq!(c["leaks"], 0, "{report}");
}

/// Host operations a window starts, each settled by a host task, timer or worker reply. `log`
/// is the page's array and takes strings alone, so a window that is gone is not kept for them;
/// each says where the settled value comes from: `own` window, the `page`, `none` for a primitive.
const START_OPS: &str = r#"((tag, log) => {
    const pageOP = parent.Object.prototype, ownOP = Object.prototype;
    const realm = v => {
        let p = v, end = null;
        while (p !== null && (typeof p === 'object' || typeof p === 'function')) { end = p; p = Object.getPrototypeOf(p); }
        return end === null ? 'none' : end === ownOP ? 'own' : end === pageOP ? 'page' : 'other';
    };
    const report = what => v => log.push(tag + ' ' + what + ' ' + realm(v));
    const run = (what, start) => {
        try { start().then(report(what), report(what + ' rejected')); }
        catch (e) { log.push(tag + ' ' + what + ' threw ' + realm(e)); }
    };
    run('blob', () => new Blob(['abc']).text());
    run('response', () => new Response('body').arrayBuffer());
    run('fetch', () => fetch('data:text/plain,hi'));
    run('digest', () => crypto.subtle.digest('SHA-256', new Uint8Array(1)));
    run('bitmap', () => createImageBitmap(new ImageData(1, 1)));
    setTimeout(() => log.push(tag + ' timeout none'), 0);
    requestAnimationFrame(() => log.push(tag + ' animation-frame none'));
})"#;

const OPS: [&str; 7] = ["blob", "response", "fetch", "digest", "bitmap", "timeout", "animation-frame"];
/// The operations whose promise settles within the turn that started them.
const SAME_TURN: [&str; 2] = ["blob", "response"];

/// Runs turns, frames and worker replies until `done` holds or a few seconds pass.
fn pump(page: &mut PageSession, wakes: &mpsc::Receiver<()>, mut done: impl FnMut(&mut PageSession) -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        if done(page) { return true; }
        if Instant::now() >= deadline { return false; }
        let _ = wakes.recv_timeout(Duration::from_millis(20));
        page.poll(&mut FixedTextMeasurer);
    }
}

fn entries<'a>(log: &'a str, tag: &str) -> Vec<&'a str> {
    log.lines().filter_map(|e| e.strip_prefix(tag)?.strip_prefix(' ')).collect()
}

#[test]
fn async_operations_of_a_gone_window_never_settle_in_its_reused_realm() {
    let started = Instant::now();
    // A small DOM limit, so that crowding it releases a retired window that nothing holds.
    let (wake, wakes) = mpsc::channel();
    let config = RuntimeConfig {
        max_dom_nodes: 200,
        wake: Some(Arc::new(move || { let _ = wake.send(()); })),
        ..RuntimeConfig::default()
    };
    let mut page = PageSession::with_transport(Size::new(480., 320.), config, MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: "<!doctype html><body>".into() },
        &mut FixedTextMeasurer);
    page.collect_garbage();
    let realms = |page: &PageSession| page.resource_usage().unwrap().js.realm_count;
    let base = realms(&page);
    // Removed in the turn that started its operations: none of them may keep its realm.
    eval(&mut page, &format!("var log = [], start = {START_OPS:?}, f = document.createElement('iframe');
        document.body.append(f);
        f.contentWindow.eval('(' + start + ')')('removed', log);
        f.remove(); f = null"));
    assert_eq!(realms(&page), base + 1);
    eval(&mut page, "var filler = document.createElement('div'); document.body.append(filler);
        for (let i = 0; i < 150; i++) filler.append(document.createElement('i'))");
    assert!(pump(&mut page, &wakes, |page| realms(page) == base), "the removed window was not released: {}",
        eval(&mut page, "log.join('\\n')"));
    let released = started.elapsed();
    eval(&mut page, "filler.remove(); filler = null");
    // The engine hands the released id to the next realm it makes.
    eval(&mut page, "var f = document.createElement('iframe'); document.body.append(f);
        f.contentWindow.eval('(' + start + ')')('reused', log)");
    assert_eq!(realms(&page), base + 1);
    let settled = |page: &mut PageSession, tag: &str| entries(&eval(page, "log.join('\\n')"), tag).len() >= OPS.len();
    assert!(pump(&mut page, &wakes, |page| settled(page, "reused")), "{}", eval(&mut page, "log.join('\\n')"));
    let reused = started.elapsed();

    // A window that navigates mid-operation: what its first document started never settles in
    // the next document's realm, while what the next one starts does.
    eval(&mut page, "var g = document.createElement('iframe'); g.srcdoc = '<body>first'; document.body.append(g)");
    assert!(pump(&mut page, &wakes, |page| eval(page, "g.contentDocument.body.textContent") == "first"));
    eval(&mut page, "g.contentWindow.eval('(' + start + ')')('navigated', log); g.srcdoc = '<body>second'");
    assert!(pump(&mut page, &wakes, |page| eval(page, "g.contentDocument.body.textContent") == "second"));
    eval(&mut page, "g.contentWindow.eval('(' + start + ')')('second', log)");
    assert!(pump(&mut page, &wakes, |page| settled(page, "second")), "{}", eval(&mut page, "log.join('\\n')"));

    let log = eval(&mut page, "log.join('\\n')");
    let lines: Vec<&str> = log.lines().collect();
    // Reactions queued within the turn that removed or navigated the window may still run
    // there, in its own realm, before the next realm exists; nothing a host task, timer or
    // worker settles arrives once its document is gone.
    for (gone, next) in [("removed", "reused"), ("navigated", "second")] {
        let first_next = lines.iter().position(|e| e.starts_with(next)).expect("the next window settled");
        for (i, e) in lines.iter().enumerate().filter(|(_, e)| e.starts_with(gone)) {
            assert!(i < first_next && SAME_TURN.contains(&e.split(' ').nth(1).unwrap_or_default())
                && (e.ends_with(" own") || e.ends_with(" none")), "{gone}: {log}");
        }
    }
    for tag in ["reused", "second"] {
        let got = entries(&log, tag);
        assert!(got.iter().all(|e| e.ends_with(" own") || e.ends_with(" none")), "{tag}: {log}");
        for what in OPS {
            assert_eq!(got.iter().filter(|e| e.split(' ').next() == Some(what)).count(), 1, "{tag} {what}: {log}");
        }
    }
    eprintln!("cross_realm_crawler: async operations across removal, navigation and realm reuse in {} ms \
        (released {} ms, reused {} ms)", started.elapsed().as_millis(), released.as_millis(), reused.as_millis());
}
