#![forbid(unsafe_code)]

use makepad_web_idb::paged_store::{FaultInjectingFs, Op};
use makepad_web_idb::{Durability, IdbCommit, IdbEngine, IdbError, IdbKvBackend, IdbSnapshot};
use makepad_web_net::{MockTransport, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

struct Tab {
    session: PageSession,
    log: Vec<String>,
}

impl Tab {
    fn new(config: RuntimeConfig, url: &str, script: &str) -> Self {
        let session = PageSession::with_transport(Size::new(240., 120.), config, MockTransport::default());
        let mut tab = Self { session, log: Vec::new() };
        let events = tab.session.handle_command(
            PageCommand::LoadHtml { base_url: url.into(), html: format!("<body><script>{script}</script>") },
            &mut FixedTextMeasurer,
        );
        tab.record(events);
        tab
    }

    fn record(&mut self, events: Vec<RuntimeEvent>) {
        for event in events {
            if let RuntimeEvent::Page(PageEvent::Console { level, message }) = event {
                assert!(level < 3, "script error: {message}, previous output: {:?}", self.log);
                self.log.push(message);
            }
        }
    }

    fn eval(&mut self, code: &str) -> String {
        let events =
            self.session.handle_command(PageCommand::EvalJs { id: 1, source: code.into() }, &mut FixedTextMeasurer);
        let result = events
            .iter()
            .find_map(|e| match e {
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                    assert!(ok, "evaluating {code}: {value}");
                    Some(value.clone())
                }
                _ => None,
            })
            .expect("EvalJs result");
        self.record(events);
        result
    }
}

fn config() -> RuntimeConfig {
    let thread = std::thread::current();
    RuntimeConfig { wake: Some(Arc::new(move || thread.unpark())), ..Default::default() }
}

fn wait_for(tabs: &mut [&mut Tab], message: &str) {
    wait_for_with(tabs, message, Tab::record);
}

fn wait_for_with(tabs: &mut [&mut Tab], message: &str, mut record: impl FnMut(&mut Tab, Vec<RuntimeEvent>)) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        for tab in tabs.iter_mut() {
            let events = tab.session.poll(&mut FixedTextMeasurer);
            record(tab, events);
        }
        if tabs.iter().any(|tab| tab.log.iter().any(|line| line == message)) {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "waiting for {message:?}, logs: {:?}",
            tabs.iter().map(|t| &t.log).collect::<Vec<_>>()
        );
        if tabs.iter().all(|tab| !tab.session.has_pending_raf()) {
            std::thread::park_timeout(left);
        }
    }
}

#[test]
fn js_idb_platform_objects_preserve_interfaces_and_shared_views() {
    let mut tab = Tab::new(config(), "https://idb.test/clone", r#"
        const request = indexedDB.open('platform', 1);
        request.onupgradeneeded = () => {
            const store = request.result.createObjectStore('data');
            const image = new ImageData(2, 1);
            image.data[3] = 123;
            const input = document.createElement('input');
            input.type = 'file';
            const matrix = new DOMMatrixReadOnly([2,0,0,1,0,4]);
            store.put({image, pixels:image.data, matrix, again:matrix, files:input.files}, 1);
            image.data[3] = 0;
        };
        request.onsuccess = () => {
            const store = request.result.transaction('data').objectStore('data');
            store.get(1).onsuccess = e => {
                const {image,pixels,matrix,again,files} = e.target.result;
                console.log([image instanceof ImageData, image.width, image.data === pixels, pixels[3],
                    matrix instanceof DOMMatrixReadOnly, matrix === again, matrix.a, matrix.f,
                    files instanceof FileList, files.length].join());
                request.result.close();
            };
        };
    "#);
    wait_for(&mut [&mut tab], "true,2,true,123,true,true,2,4,true,0");
}

#[test]
fn js_idb_open_upgrade_crud_and_versionchange_blocked() {
    let config = config();
    let mut editor = Tab::new(
        config.clone(),
        "https://idb.test/editor",
        r#"
        var db, openRequest = indexedDB.open('notes', 1);
        openRequest.onupgradeneeded = e => {
            console.log('create ' + e.oldVersion + '>' + e.newVersion);
            const store = openRequest.result.createObjectStore('docs', {keyPath: 'id', autoIncrement: true});
            store.createIndex('title', 'title', {unique: true});
            store.createIndex('tag', 'tags', {multiEntry: true});
        };
        openRequest.onsuccess = () => {
            db = openRequest.result;
            db.onversionchange = e => console.log('editor version ' + e.oldVersion + '>' + e.newVersion);
            const write = db.transaction('docs', 'readwrite'), store = write.objectStore('docs');
            const child = {value: 7}, first = {title: 'alpha', tags: ['x','y','x'], left: child, right: child};
            first.self = first;
            let deep = first;
            for (let i=0; i<160; i++) deep = deep.child = {};
            deep.end = 'leaf';
            first.buffer = new ArrayBuffer(4);
            first.view = new Uint8Array(first.buffer, 1, 2);
            first.view[1] = 89;
            const add = store.add(first);
            add.onsuccess = () => console.log('generated ' + add.result + ' original ' + ('id' in first));
            store.add({title: 'old', tags: ['old']});
            store.put({id: 2, title: 'beta', tags: ['y']});
            Promise.resolve().then(() => store.add({title: 'third', tags: []}));
            write.oncomplete = () => console.log('write complete');
        };
    "#,
    );
    wait_for(&mut [&mut editor], "write complete");
    assert_eq!(editor.log, ["create 0>1", "generated 1 original false", "write complete"]);
    assert_eq!(editor.eval(r"indexedDB.cmp('\ud800', '\ufffd')"), "-1", "preserve UTF-16 key ordering");
    editor.eval(
        r#"
        var reads = [], read = db.transaction('docs'), records = read.objectStore('docs');
        const range = IDBKeyRange.bound(1, 3, false, true);
        const one = records.get(1), all = records.getAll(range), tags = records.index('tag');
        one.onsuccess = () => {
            const v = one.result;
            let depth = 0, deep = v;
            while (deep.child) { deep = deep.child; depth++; }
            reads.push('depth=' + depth + '/' + deep.end);
            reads.push('clone=' + [v.id,v.self === v,v.left === v.right,v.left.value].join());
            reads.push('view=' + [v.view.buffer === v.buffer,v.view.byteOffset,v.view.length,v.view[1]].join());
            Promise.resolve().then(() => {
                const nested = records.get(3);
                nested.onsuccess = () => reads.push('microtask=' + nested.result.title);
            });
        };
        all.onsuccess = () => reads.push('range=' + all.result.map(v=>v.title).join());
        const count = tags.count('y'), old = records.index('title').getKey('old');
        count.onsuccess = () => reads.push('index count=' + count.result);
        old.onsuccess = () => reads.push('old key=' + old.result);
        const cursorRequest = tags.openCursor(), rows = [];
        cursorRequest.onsuccess = () => {
            const c = cursorRequest.result;
            if (c) { rows.push(c.key + '/' + c.primaryKey + '/' + c.value.id); c.continue(); }
            else { reads.push('cursor=' + rows.join()); }
        };
        read.oncomplete = () => {
            try { records.get(1); } catch (e) { reads.push('finished=' + e.name); }
            console.log('read complete');
        };
    "#,
    );
    editor.session.collect_garbage();
    wait_for(&mut [&mut editor], "read complete");
    editor.eval(
        r#"
        const t = db.transaction('docs','readwrite'), s = t.objectStore('docs');
        s.delete(2);
        const after = s.count(), tagCount = s.index('tag').count('y');
        t.oncomplete = () => console.log('deleted ' + after.result + '/' + tagCount.result);
    "#,
    );
    wait_for(&mut [&mut editor], "deleted 2/1");

    let mut viewer = Tab::new(
        config,
        "https://idb.test/viewer",
        r#"
        var upgrade = indexedDB.open('notes', 2), nextDb;
        upgrade.onblocked = e => console.log('blocked ' + e.oldVersion + '>' + e.newVersion);
        upgrade.onupgradeneeded = e => {
            console.log('upgrade ' + e.oldVersion + '>' + e.newVersion);
            const kept = upgrade.transaction.objectStore('docs').get(1);
            kept.onsuccess = () => console.log('kept ' + kept.result.title);
        };
        upgrade.onsuccess = () => { nextDb = upgrade.result; console.log('upgraded'); };
    "#,
    );
    wait_for(&mut [&mut editor, &mut viewer], "blocked 1>2");
    assert_eq!(editor.log.last().unwrap(), "editor version 1>2", "old connection is notified before blocked");
    assert_eq!(viewer.log, ["blocked 1>2"], "upgradeneeded waits for the old connection");
    editor.eval("db.close()");
    wait_for(&mut [&mut viewer], "upgraded");
    assert_eq!(viewer.log, ["blocked 1>2", "upgrade 1>2", "kept alpha", "upgraded"]);
    viewer.eval(r#"
        nextDb.onversionchange = e => {
            console.log('drop ' + e.oldVersion + '>' + e.newVersion); nextDb.close();
        };
        const deletion = indexedDB.deleteDatabase('notes');
        deletion.onblocked = () => console.log('unexpected delete block');
        deletion.onsuccess = () => {
            indexedDB.databases().then(list => console.log('listed ' + list.length));
            const fresh = indexedDB.open('notes');
            fresh.onupgradeneeded = e => console.log('fresh ' + e.oldVersion + '/' + fresh.result.objectStoreNames.length);
            fresh.onsuccess = () => { fresh.result.close(); console.log('reopened'); };
        };
    "#);
    wait_for(&mut [&mut viewer], "listed 0");
    wait_for(&mut [&mut viewer], "reopened");
    assert!(viewer.log.iter().any(|s| s == "drop 2>null"));
    assert!(viewer.log.iter().any(|s| s == "fresh 0/0"));
    assert!(!viewer.log.iter().any(|s| s == "unexpected delete block"));
    assert_eq!(editor.eval("reads.sort().join('|')"),
        "clone=1,true,true,7|cursor=x/1/1,y/1/1,y/2/2|depth=160/leaf|finished=TransactionInactiveError|index count=2|microtask=third|old key=undefined|range=alpha,beta|view=true,1,2,89");
}

#[test]
fn brokered_upgrade_waits_for_orphan_close_and_rolls_back_before_the_next_tab() {
    let url = "https://idb.test/tabs";
    let origin = Url::parse(url).unwrap().origin();
    let namespace = makepad_web_net::origin::StorageNamespace::transient();
    let partition = namespace.storage_partition(&origin, &origin).unwrap();
    let broker = makepad_web_idb::IdbBroker::default();
    let engine = broker.open_namespace(namespace, Default::default()).unwrap();
    let tab = |script| {
        let grant = broker.grant(&partition).unwrap();
        let cfg = RuntimeConfig { shared_idb: grant.client().unwrap(), ..config() };
        (grant, Tab::new(cfg, url, script))
    };
    let (_owner, mut owner) = tab(r#"
        var frame = document.createElement('iframe');
        frame.onload = () => console.log('framed');
        frame.srcdoc = '<body>old';
        document.body.append(frame);
    "#);
    wait_for(&mut [&mut owner], "framed");
    owner.eval(r#"frame.onload = null; frame.contentWindow.eval(`
        const r = indexedDB.open('notes', 1);
        r.onupgradeneeded = () => r.result.createObjectStore('docs');
        r.onsuccess = () => {
            r.result.onversionchange = e => {
                top.console.log('notice ' + e.oldVersion + '>' + e.newVersion);
                Promise.resolve().then(() => top.console.log('still open'));
            };
            top.console.log('ready');
        };
    `)"#);
    wait_for(&mut [&mut owner], "ready");
    let (_upgrader, mut upgrader) = tab(r#"
        const r = indexedDB.open('notes', 2);
        r.onblocked = e => console.log('blocked ' + e.oldVersion + '>' + e.newVersion);
        r.onupgradeneeded = () => {
            const tx = r.transaction;
            tx.onabort = () => console.log('abort ' + r.result.version);
            r.result.createObjectStore('ghost').put('transient', 1).onsuccess = () => tx.abort();
        };
        r.onerror = () => console.log(r.error.name);
        r.onsuccess = () => console.log('unexpected success');
    "#);
    wait_for(&mut [&mut owner, &mut upgrader], "blocked 1>2");
    assert_eq!(owner.log, ["framed", "ready", "notice 1>2", "still open"]);

    // Queue another upgrade before the old frame goes away. No script closes its connection.
    let (_next, mut next) = tab(r#"
        const r = indexedDB.open('notes', 2);
        r.onblocked = () => console.log('unexpected block');
        r.onupgradeneeded = e => console.log('upgrade ' + e.oldVersion + '>' + e.newVersion
            + ' ' + [...r.result.objectStoreNames]);
        r.onsuccess = () => { r.result.close(); console.log('committed'); };
    "#);
    owner.eval(r#"
        frame.onload = () => indexedDB.databases().then(() => console.log('navigated'));
        frame.srcdoc = '<body>new';
    "#);
    wait_for(&mut [&mut owner, &mut upgrader, &mut next], "navigated");
    wait_for(&mut [&mut owner, &mut upgrader, &mut next], "AbortError");
    wait_for(&mut [&mut owner, &mut upgrader, &mut next], "committed");
    assert_eq!(owner.log, ["framed", "ready", "notice 1>2", "still open", "navigated"]);
    assert_eq!(upgrader.log, ["blocked 1>2", "abort 1", "AbortError"]);
    assert_eq!(next.log, ["upgrade 1>2 docs", "committed"]);
    assert_eq!(engine.databases(&origin).unwrap(), [("notes".into(), 2)]);
}

#[test]
fn js_idb_abort_rolls_back_and_opaque_origin_rejected() {
    let config = config();
    let mut tab = Tab::new(
        config.clone(),
        "https://idb.test/rollback",
        r#"
        var db, req = indexedDB.open('rollback'), trace = [];
        req.onupgradeneeded = () => req.result.createObjectStore('items').put('original', 1);
        req.onsuccess = () => {
            db = req.result;
            const tx = db.transaction('items', 'readwrite'), s = tx.objectStore('items');
            s.put('uncommitted', 1); s.add('temporary', 2);
            const duplicate = s.add('duplicate', 1), pending = s.put('too late', 3);
            for (const [label, target] of [['db',db],['tx',tx]]) {
                target.addEventListener('error', e => { if(e.target === duplicate) trace.push(label+e.eventPhase); }, true);
                target.addEventListener('error', e => { if(e.target === duplicate) trace.push(label+e.eventPhase); });
            }
            duplicate.onerror = () => trace.push('request ' + duplicate.error.name);
            tx.onerror = e => { if (e.target === duplicate) trace.push('bubbled'); };
            pending.onerror = () => trace.push('pending ' + pending.error.name);
            tx.onabort = () => console.log('aborted ' + tx.error.name);
        };
    "#,
    );
    wait_for(&mut [&mut tab], "aborted ConstraintError");
    assert_eq!(tab.eval("trace.join()"), "db1,tx1,request ConstraintError,tx3,bubbled,db3,pending AbortError");
    tab.eval(
        r#"
        const tx = db.transaction('items','readwrite'), store = tx.objectStore('items');
        const before = store.getAll(), first = store.add('kept', 2), fail = store.add('duplicate', 2);
        tx.onerror = e => {
            if (e.target === fail && fail.error.name === 'ConstraintError') {
                e.preventDefault(); store.put('after caught error', 3);
            }
        };
        tx.oncomplete = () => console.log('before ' + before.result.join() + ' kept ' + first.result);
        const later = db.transaction('items').objectStore('items').getAll();
        later.onsuccess = () => console.log('after ' + later.result.join());
    "#,
    );
    wait_for(&mut [&mut tab], "after original,kept,after caught error");
    assert!(tab.log.iter().any(|s| s == "before original kept 2"), "aborted writes must leave no trace: {:?}", tab.log);
    tab.eval(
        r#"
        db.close();
        var failed = indexedDB.open('rollback', 2), abortedDb;
        failed.onupgradeneeded = () => {
            abortedDb = failed.result;
            abortedDb.deleteObjectStore('items');
            abortedDb.createObjectStore('transient');
            failed.transaction.abort();
        };
        failed.onerror = () => console.log('upgrade aborted ' + failed.error.name + '/' +
            abortedDb.version + '/' + abortedDb.objectStoreNames.item(0));
    "#,
    );
    wait_for(&mut [&mut tab], "upgrade aborted AbortError/1/items");
    tab.eval(
        r#"
        const again = indexedDB.open('rollback');
        again.onsuccess = () => {
            const conn = again.result, items = conn.transaction('items').objectStore('items').getAll();
            conn.close();
            items.onsuccess = () => console.log('restored ' + conn.version + '/' + items.result.join());
        };
    "#,
    );
    wait_for(&mut [&mut tab], "restored 1/original,kept,after caught error");
    let mut opaque = Tab::new(config, "data:text/html,opaque", "");
    assert_eq!(
        opaque.eval(
            "try { indexedDB.open('rollback'); 'opened' } catch (e) { [e.name, e instanceof DOMException].join() }"
        ),
        "SecurityError,true"
    );
}

#[test]
fn js_idb_transactions_share_turns_and_getall_takes_options() {
    let mut tab = Tab::new(
        config(),
        "https://idb.test/turns",
        r#"
        var r = indexedDB.open('turns', 1);
        r.onupgradeneeded = () => {
            const db = r.result, s = db.createObjectStore('a');
            db.createObjectStore('b');
            db.createObjectStore('c');
            for (const k of ['a', 'b', 'c', 'd']) s.put(k.toUpperCase(), k);
        };
        r.onsuccess = () => {
            const db = r.result, t1 = db.transaction('c'), t2 = db.transaction('b');
            let n = 0, other = -1;
            const chain = () => { t1.objectStore('c').get('k').onsuccess = () => { if (++n < 40) chain(); }; };
            chain();
            t2.objectStore('b').get('x').onsuccess = () => { other = n; };
            t1.oncomplete = () => {
                console.log('second transaction served after ' + (other >= 0 && other < 39 ? 'few' : other) + ' requests');
                const s = db.transaction('a').objectStore('a'), res = [];
                const reqs = [s.getAll({query: IDBKeyRange.bound('b', 'c')}), s.getAllKeys({direction: 'prev', count: 2}),
                    s.getAll({count: 1}, 3), s.getAll(IDBKeyRange.lowerBound('d')), s.getAll(null, 2)];
                let got = 0;
                reqs.forEach((q, i) => q.onsuccess = () => { res[i] = JSON.stringify(q.result); if (++got == reqs.length) console.log(res.join('|')); });
                try { s.getAll([{}]); } catch (e) { console.log('key ' + e.name); }
                try { s.getAll({query: [{}]}); } catch (e) { console.log('query ' + e.name); }
                try { indexedDB.open('turns', 2 ** 53); } catch (e) { console.log('version ' + e.name); }
            };
        };
    "#,
    );
    wait_for(&mut [&mut tab], r#"["B","C"]|["d","c"]|["A"]|["D"]|["A","B"]"#);
    assert_eq!(&tab.log[..4], [
        "second transaction served after few requests", "key DataError", "query DataError", "version TypeError"]);
}

#[test]
fn js_idb_checks_in_spec_order_and_reverts_aborted_schema() {
    let mut tab = Tab::new(
        config(),
        "https://idb.test/order",
        r#"
        var r = indexedDB.open('order', 1);
        r.onupgradeneeded = () => {
            const db = r.result, s = db.createObjectStore('s');
            s.createIndex('i', 'x');
            try { s.createIndex('i', '[bad'); } catch (e) { console.log('index ' + e.name); }
            try { db.createObjectStore('s', {autoIncrement: true, keyPath: ''}); } catch (e) { console.log('store ' + e.name); }
            try { db.createObjectStore('t', {keyPath: '1 2'}); } catch (e) { console.log('path ' + e.name); }
            const gone = db.createObjectStore('gone');
            db.deleteObjectStore('gone');
            try { gone.get('k'); } catch (e) { console.log('deleted ' + e.name); }
        };
        r.onsuccess = () => {
            const db = r.result;
            try { db.transaction('nope', 'versionchange'); } catch (e) { console.log('missing ' + e.name); }
            try { db.transaction('s', 'versionchange'); } catch (e) { console.log('mode ' + e.name); }
            const s = db.transaction('s', 'readwrite').objectStore('s');
            s.put('v', 'k');
            const c = s.openKeyCursor();
            c.onsuccess = () => {
                c.onsuccess = null;
                const cursor = c.result;
                cursor.continue();
                try { cursor.continue({not: 'a key'}); } catch (e) { console.log('continue ' + e.name); }
                db.close();
                const up = indexedDB.open('order', 2);
                up.onupgradeneeded = () => {
                    const d = up.result, tx = up.transaction, made = d.createObjectStore('made'), old = tx.objectStore('s');
                    const idx = old.index('i'), dropped = old.createIndex('j', 'y');
                    const names = () => [...d.objectStoreNames].join() + '/' + [...old.indexNames].join();
                    console.log('before ' + names());
                    tx.abort();
                    console.log('after ' + names() + '/' + [...tx.objectStoreNames].join());
                    try { made.get('k'); } catch (e) { console.log('made ' + e.name); }
                    try { dropped.get('k'); } catch (e) { console.log('dropped ' + e.name); }
                };
                up.onerror = () => console.log('aborted ' + up.error.name);
            };
        };
    "#,
    );
    wait_for(&mut [&mut tab], "aborted AbortError");
    assert_eq!(tab.log, ["index ConstraintError", "store ConstraintError", "path SyntaxError", "deleted InvalidStateError",
        "missing NotFoundError", "mode TypeError", "continue InvalidStateError", "before made,s/i,j", "after s/i/s",
        "made InvalidStateError", "dropped InvalidStateError", "aborted AbortError"]);
}

#[test]
fn js_idb_close_in_upgrade_throwing_handler_and_versionchange_ack() {
    let mut tab = Tab::new(
        config(),
        "https://idb.test/lifecycle",
        r#"
        window.onerror = () => true;
        var closing = indexedDB.open('closing', 1);
        closing.onupgradeneeded = () => closing.result.close();
        closing.onerror = () => console.log('closed in upgrade ' + closing.error.name);
        var thrown = indexedDB.open('thrown', 1);
        thrown.onupgradeneeded = () => {
            const s = thrown.result.createObjectStore('s');
            s.add(1, 'k');
            s.add(2, 'k').onerror = () => { throw new Error('handler'); };
            thrown.transaction.onabort = () => console.log('handler threw ' + thrown.transaction.error.name);
        };
        var first = indexedDB.open('ack', 1);
        first.onsuccess = () => {
            const db = first.result;
            db.onversionchange = () => { Promise.resolve().then(() => db.close()); };
            const next = indexedDB.open('ack', 2);
            next.onblocked = () => console.log('blocked');
            next.onupgradeneeded = () => console.log('upgrade');
            next.onsuccess = () => console.log('reopened');
        };
    "#,
    );
    // Closing, throwing and reopening use three independent databases.
    // The second open of "ack" only orders events on "ack".
    wait_for(&mut [&mut tab], "closed in upgrade AbortError");
    wait_for(&mut [&mut tab], "handler threw AbortError");
    wait_for(&mut [&mut tab], "reopened");
    for line in ["closed in upgrade AbortError", "handler threw AbortError", "upgrade"] {
        assert!(tab.log.iter().any(|l| l == line), "{line:?} missing from {:?}", tab.log);
    }
    assert!(!tab.log.iter().any(|l| l == "blocked"), "a close in the handler's microtask precedes the acknowledgement");
}

#[test]
fn js_idb_checkpoint_distinguishes_suppression_from_zero_jobs_and_failure() {
    use makepad_js::{JsException, JsRuntime, JsValue};
    let mut js = JsRuntime::new();
    let nested = js.register_native_fn("nested", 0, |cx, _, _| {
        assert_eq!(cx.run_microtask_checkpoint(1, |_, _| Ok(()))?, None);
        Ok(JsValue::TRUE)
    });
    js.set_global("nested", JsValue::from_obj(nested));
    assert_eq!(js.eval("nested()", "checkpoint.js"), Ok(JsValue::TRUE));
    let checkpoint = |js: &mut JsRuntime, max| js.with_context(None,
        |cx| cx.run_microtask_checkpoint(max, |_, err| Err(JsException::Thrown(err))));
    assert_eq!(checkpoint(&mut js, 1), Ok(Some(0)));
    js.enqueue_microtask(nested, JsValue::UNDEFINED, vec![]);
    assert_eq!(checkpoint(&mut js, 1), Ok(Some(1)));
    js.enqueue_microtask(nested, JsValue::UNDEFINED, vec![]);
    assert_eq!(checkpoint(&mut js, 0), Err(JsException::BudgetExceeded));
    assert_eq!(checkpoint(&mut js, 1), Ok(Some(0)));
}

#[test]
fn js_idb_dispatch_and_creation_have_distinct_activation_lifetimes() {
    let mut tab = Tab::new(config(), "https://idb.test/checkpoints", r#"
        const r = indexedDB.open('active');
        let db, emptyCompletions = 0;
        function state(s) {
            try { s.count(); return 'active' } catch (e) { return e.name }
        }
        r.onupgradeneeded = () => r.result.createObjectStore('s');
        r.onsuccess = () => {
            db = r.result;
            const tx = db.transaction('s', 'readwrite'), store = tx.objectStore('s');
            const q = store.count(), second = store.count();
            let fromJob, noJobs;
            q.addEventListener('success', () => {
                const child = new EventTarget();
                child.addEventListener('nested', () => console.log('nested ' + state(store)));
                Promise.resolve().then(() => {
                    fromJob = db.transaction('s').objectStore('s');
                    child.dispatchEvent(new Event('nested'));
                    console.log('microtask ' + state(fromJob));
                });
            });
            q.addEventListener('success', () => {
                console.log('listener ' + state(store) + '/' + state(fromJob));
                noJobs = db.transaction('s').objectStore('s');
            });
            q.addEventListener('success', () => {
                console.log('zero jobs ' + state(noJobs));
                const empty = db.transaction('s');
                empty.oncomplete = () => console.log('empty ' + ++emptyCompletions);
                setTimeout(() => console.log('timer ' + state(store)), 0);
            });
            second.onsuccess = () => console.log('second ' + state(store));
        };
    "#);
    wait_for(&mut [&mut tab], "empty 1");
    assert_eq!(tab.log, ["nested active", "microtask active", "listener active/TransactionInactiveError",
        "zero jobs TransactionInactiveError", "timer TransactionInactiveError", "second active", "empty 1"]);
    tab.eval("var idle = db.transaction('s').objectStore('s')");
    assert_eq!(tab.eval("state(idle)"), "TransactionInactiveError");
}

#[test]
fn js_idb_explicit_commit_rejects_late_requests_but_preserves_handled_errors() {
    let mut tab = Tab::new(config(), "https://idb.test/commit", r#"
        window.onerror = () => true;
        const r = indexedDB.open('explicit');
        r.onupgradeneeded = () => r.result.createObjectStore('s').put('one', 1);
        r.onsuccess = () => {
            const db = r.result;
            const a = db.transaction('s', 'readwrite'), first = a.objectStore('s');
            first.put('rollback', 2);
            first.add('duplicate', 1).onerror = () => {
                try { first.count() } catch (e) { console.log('failed ' + e.name) }
            };
            a.commit();
            a.onabort = () => console.log('abort ' + a.error.name);
            const b = db.transaction('s', 'readwrite'), second = b.objectStore('s');
            second.put('three', 3);
            second.add('duplicate', 1).onerror = e => {
                e.preventDefault();
                b.commit();
                throw new Error('after handled error');
            };
            b.oncomplete = () => console.log('handled');
            const c = db.transaction('s', 'readwrite'), third = c.objectStore('s');
            third.put('four', 4).onsuccess = () => {
                try { third.count() } catch (e) { console.log('success ' + e.name) }
                try { c.abort() } catch (e) { console.log('late abort ' + e.name) }
                throw new Error('after commit');
            };
            c.commit();
            c.oncomplete = () => {
                const all = db.transaction('s').objectStore('s').getAll();
                all.onsuccess = () => console.log('saved ' + all.result.join());
            };
        };
    "#);
    wait_for(&mut [&mut tab], "saved one,three,four");
    assert_eq!(tab.log, ["failed TransactionInactiveError", "abort ConstraintError", "handled",
        "success TransactionInactiveError", "late abort InvalidStateError", "saved one,three,four"]);
}

#[test]
fn js_idb_failed_checkpoints_revert_schema_and_release_notices_and_leases() {
    let mut cfg = config();
    cfg.max_microtasks_per_turn = 1;
    let mut tab = Tab::new(cfg, "https://idb.test/fail", r#"
        function exceed(first) {
            queueMicrotask(first);
            queueMicrotask(() => console.log('unexpected second job'));
        }
        const r = indexedDB.open('failed', 1);
        r.onupgradeneeded = () => r.result.createObjectStore('s');
        r.onsuccess = () => {
            const db = r.result;
            db.onversionchange = () => exceed(() => db.close());
            const next = indexedDB.open('failed', 2);
            next.onblocked = () => console.log('unexpected blocked');
            next.onupgradeneeded = () => {
                const tx = next.transaction, d = next.result, store = tx.objectStore('s');
                store.name = 'changed';
                d.createObjectStore('new');
                tx.onabort = () => console.log('rolled back ' + d.version + '/' + store.name + '/' + [...d.objectStoreNames]);
                exceed(() => {});
            };
            next.onerror = () => {
                const open = indexedDB.open('failed');
                open.onsuccess = () => {
                    const d = open.result, write = d.transaction('s', 'readwrite');
                    write.objectStore('s').put('saved', 1).onsuccess = () => {
                        write.commit();
                        exceed(() => {});
                    };
                    write.oncomplete = () => {
                        const t = d.transaction('s'), s = t.objectStore('s'), read = s.get(1);
                        setTimeout(() => { try { s.count() } catch (e) { console.log('inactive ' + e.name) } }, 0);
                        read.onsuccess = () => console.log('read ' + read.result);
                        exceed(() => {});
                    };
                };
            };
        };
    "#);
    let mut errors = 0;
    wait_for_with(&mut [&mut tab], "read saved", |tab, mut events| {
        events.retain(|e| {
            if matches!(e, RuntimeEvent::Page(PageEvent::Console { level: 3, message })
                if message == "Script aborted: more than 1 microtasks in one checkpoint") {
                errors += 1;
                return false;
            }
            true
        });
        tab.record(events);
    });
    assert_eq!(errors, 4);
    assert_eq!(tab.log, ["rolled back 1/s/s", "inactive TransactionInactiveError", "read saved"]);
}

#[test]
fn js_idb_names_and_large_keys_preserve_utf16_units() {
    let mut tab = Tab::new(config(), "https://idb.test/names", r#"
        const hi = '\ud800', lo = '\udc00', replacement = '\ufffd', long = 'a'.repeat(65536) + hi;
        const open = indexedDB.open({toString() { return lo }});
        open.onupgradeneeded = () => {
            const db = open.result, store = db.createObjectStore('old');
            store.name = hi;
            const ix = store.createIndex('index', 'tag');
            ix.name = lo;
            db.createObjectStore(replacement);
            db.createObjectStore(lo);
            store.add({tag: lo, text: long}, long);
        };
        open.onsuccess = () => {
            const db = open.result, tx = db.transaction([replacement, lo, hi, hi]);
            const store = tx.objectStore({toString() { return hi }}), ix = store.index(lo);
            const names = [...tx.objectStoreNames];
            console.log('names ' + [db.name === lo, names.length === 3, names[0] === hi, names[1] === lo,
                names[2] === replacement, ix.name === lo, store.indexNames.contains(lo),
                !store.indexNames.contains(hi), !store.indexNames.contains(replacement)].every(Boolean));
            const cursor = ix.openCursor(lo);
            let held;
            cursor.onsuccess = () => {
                if (cursor.result) {
                    held = cursor.result;
                    console.log('units ' + (held.primaryKey === long && held.key === lo && held.value.text === long));
                    held.continue();
                } else {
                    console.log('exhausted ' + (held.key === undefined && held.primaryKey === undefined && held.value === undefined));
                }
            };
            tx.oncomplete = () => {
                db.close();
                indexedDB.databases().then(list => {
                    console.log('listed ' + (list.length === 1 && list[0].name === lo));
                    indexedDB.deleteDatabase(lo).onsuccess = () => indexedDB.databases().then(l => console.log('left ' + l.length));
                });
            };
        };
    "#);
    wait_for(&mut [&mut tab], "left 0");
    assert_eq!(tab.log, ["names true", "units true", "exhausted true", "listed true", "left 0"]);
}

enum StorageCall { Snapshot, Commit(Durability) }

struct PausedStore {
    inner: Arc<dyn IdbKvBackend>,
    site: std::thread::Thread,
    entered: mpsc::Sender<(StorageCall, mpsc::Sender<()>)>,
}

impl PausedStore {
    fn pause(&self, call: StorageCall) -> Result<(), IdbError> {
        assert_ne!(self.site.id(), std::thread::current().id(), "storage ran on the site thread");
        let (resume, wait) = mpsc::channel();
        self.entered.send((call, resume)).map_err(|_| IdbError::UnknownError)?;
        self.site.unpark();
        wait.recv_timeout(Duration::from_secs(3)).map_err(|_| IdbError::UnknownError)
    }
}

impl IdbKvBackend for PausedStore {
    fn snapshot(&self) -> Result<IdbSnapshot, IdbError> {
        self.pause(StorageCall::Snapshot)?;
        self.inner.snapshot()
    }

    fn commit(&self, ops: IdbCommit<'_>, durability: Durability) -> Result<(), IdbError> {
        self.pause(StorageCall::Commit(durability))?;
        self.inner.commit(ops, durability)
    }
}

/// Run script on the site thread while the worker is stopped inside each backend call.
fn with_paused_store(script: &str, mut paused: impl FnMut(&mut Tab, StorageCall)) -> Tab {
    let url = "https://idb.test/worker";
    let origin = Url::parse(url).unwrap().origin();
    let (entered, calls) = mpsc::channel();
    let inner = IdbEngine::default().store(&origin).unwrap();
    let store = PausedStore { inner, site: std::thread::current(), entered };
    let shared_idb = Arc::new(IdbEngine::with_backend((&origin).into(), Arc::new(store)));
    let mut tab = Tab::new(RuntimeConfig { shared_idb, ..config() }, url, script);
    wait_for_with(&mut [&mut tab], "done", |tab, events| {
        tab.record(events);
        if let Ok((call, resume)) = calls.try_recv() {
            paused(tab, call);
            resume.send(()).expect("site did not return before the backend timeout");
        }
    });
    tab
}

#[test]
fn js_idb_put_backfill_and_strict_commit_leave_the_site_runnable() {
    let tab = with_paused_store(r#"
        const r = indexedDB.open('notes');
        r.onupgradeneeded = () => r.result.createObjectStore('docs');
        r.onsuccess = () => {
            const db = r.result, tx = db.transaction('docs', 'readwrite', {durability: 'strict'});
            const docs = tx.objectStore('docs');
            docs.get(0).onsuccess = () => {
                docs.put({tag: 'a'}, 7).onsuccess = e => console.log('saved ' + e.target.result);
                tx.commit();
                console.log('put');
            };
            tx.oncomplete = () => {
                db.close();
                const up = indexedDB.open('notes', 2);
                up.onupgradeneeded = () => {
                    up.transaction.objectStore('docs').createIndex('tag', 'tag');
                    console.log('index');
                };
                up.onsuccess = () => {
                    const index = up.result.transaction('docs').objectStore('docs').index('tag');
                    index.getKey('a').onsuccess = e => {
                        console.log('indexed ' + e.target.result);
                        console.log('done');
                    };
                };
            };
        };
    "#, |tab, call| {
        let script = match (tab.log.last().map(String::as_str), call) {
            (Some("put"), StorageCall::Snapshot) => "console.log('during put')",
            (Some("saved 7"), StorageCall::Commit(Durability::Strict)) => "console.log('during commit')",
            (Some("index"), StorageCall::Snapshot) => "console.log('during backfill')",
            _ => return,
        };
        // The script holds no reference to the in-flight put request.
        tab.session.collect_garbage();
        tab.eval(script);
    });
    assert_eq!(tab.log, ["put", "during put", "saved 7", "during commit", "index", "during backfill",
        "indexed 7", "done"]);
}

#[test]
fn js_idb_abort_waits_for_in_flight_rollback_before_fifo_request_errors() {
    let tab = with_paused_store(r#"
        var r = indexedDB.open('cancel');
        r.onupgradeneeded = () => {
            const s = r.result.createObjectStore('s');
            for (const k of [1, 2, 3]) {
                const q = s.put(k, k);
                q.onsuccess = () => console.log('unexpected success');
                q.onerror = () => console.log(k + ' ' + q.error.name);
            }
            r.transaction.onabort = () => console.log('abort');
            console.log('queued');
        };
        r.onerror = () => console.log('done');
    "#, |tab, call| {
        if matches!(call, StorageCall::Snapshot) && tab.log == ["queued"] {
            assert_eq!(tab.eval("r.transaction.abort(); r.result.objectStoreNames.length"), "0");
            tab.session.collect_garbage();
            let events = tab.session.poll(&mut FixedTextMeasurer);
            tab.record(events);
            assert_eq!(tab.log, ["queued"], "the worker still owns the transaction");
        }
    });
    assert_eq!(tab.log, ["queued", "1 AbortError", "2 AbortError", "3 AbortError", "abort", "done"]);
}

#[test]
fn js_idb_failed_unique_backfill_aborts_without_a_request_target() {
    let mut tab = Tab::new(config(), "https://idb.test/backfill", r#"
        const r = indexedDB.open('duplicate');
        r.onupgradeneeded = () => {
            const s = r.result.createObjectStore('s');
            s.put({tag: 'same'}, 1);
            s.put({tag: 'same'}, 2);
        };
        r.onsuccess = () => {
            r.result.close();
            const up = indexedDB.open('duplicate', 2);
            up.onupgradeneeded = () => {
                const tx = up.transaction, db = up.result, s = tx.objectStore('s');
                s.createIndex('unique', 'tag', {unique: true});
                s.count().onerror = e => console.log(e.target.error.name + '/' + db.version + '/' + s.indexNames.length);
                tx.onabort = () => console.log(tx.error.name);
                tx.commit();
            };
            up.onerror = () => console.log('open ' + up.error.name);
        };
    "#);
    wait_for(&mut [&mut tab], "open AbortError");
    assert_eq!(tab.log, ["AbortError/1/0", "ConstraintError", "open AbortError"]);
}

#[test]
fn js_idb_complete_fuel_exhaustion_releases_the_next_transaction() {
    let mut tab = Tab::new(RuntimeConfig { turn_ops_budget: 5000, ..config() }, "https://idb.test/fuel", r#"
        const r = indexedDB.open('fuel');
        r.onupgradeneeded = () => r.result.createObjectStore('s');
        r.onsuccess = () => {
            const db = r.result, write = db.transaction('s', 'readwrite');
            write.objectStore('s').put('saved', 1);
            write.oncomplete = () => { console.log('complete'); while (true) {} };
            db.transaction('s').objectStore('s').get(1).onsuccess = e => console.log('read ' + e.target.result);
        };
    "#);
    wait_for_with(&mut [&mut tab], "read saved", |tab, events| {
        for event in events {
            if matches!(&event, RuntimeEvent::Page(PageEvent::Console { level: 3, message })
                if message == "Script aborted: execution budget exceeded (5000 operations in one turn)") {
                tab.log.push("out of fuel".into());
            } else {
                tab.record(vec![event]);
            }
        }
    });
    assert_eq!(tab.log, ["complete", "out of fuel", "read saved"]);
}

#[test]
fn js_idb_auto_commit_precedes_a_due_timer_after_the_last_request() {
    let mut tab = Tab::new(config(), "https://idb.test/commit", r#"
        const r = indexedDB.open('commit');
        r.onupgradeneeded = () => r.result.createObjectStore('s');
        r.onsuccess = () => {
            const tx = r.result.transaction('s', 'readwrite');
            const s = tx.objectStore('s');
            s.put('first', 1).onsuccess = () => Promise.resolve().then(() => {
                s.put('last', 2).onsuccess = () => setTimeout(() => {
                    try { tx.abort(); console.log('aborted'); }
                    catch (e) { console.log(e.name); }
                }, 0);
            });
            tx.oncomplete = () => console.log('complete');
        };
    "#);
    wait_for(&mut [&mut tab], "InvalidStateError");
    wait_for(&mut [&mut tab], "complete");
    assert_eq!(tab.log.len(), 2);
}

/// A site whose IndexedDB files live in `fs`, so a test can count the reads of blob sidecars.
fn paged_tab(fs: &Arc<FaultInjectingFs>, url: &str, script: &str) -> Tab {
    let shared_idb = Arc::new(IdbEngine::with_filesystem(fs.clone(), None, Default::default(), Default::default()).unwrap());
    Tab::new(RuntimeConfig { shared_idb, ..config() }, url, script)
}

fn sidecar_reads(fs: &FaultInjectingFs) -> usize {
    fs.events().iter().filter(|e| e.op == Op::Read && e.path.contains("/b/")).count()
}

#[test]
fn js_idb_paged_blob_slices_clones_and_streams_without_eager_reads() {
    let fs = Arc::new(FaultInjectingFs::new());
    let mut tab = paged_tab(&fs, "https://idb.test/paged", r#"
        const pattern = new Uint8Array(65536);
        for (let i = 0; i < pattern.length; i++) pattern[i] = (i * 7 + (i >> 8)) & 255;
        var source = new Blob([...Array(48).fill(pattern), 'tail-123'], { type: 'application/x-test' });
        const r = indexedDB.open('paged');
        r.onupgradeneeded = () => r.result.createObjectStore('s');
        r.onsuccess = () => {
            const db = r.result, tx = db.transaction('s', 'readwrite');
            tx.objectStore('s').put(source, 1);
            tx.oncomplete = () => db.transaction('s').objectStore('s').get(1).onsuccess = e => {
                window.stored = e.target.result;
                console.log('got ' + stored.size + ' ' + stored.type);
            };
        };
    "#);
    let blob_len: usize = 48 * 65536 + 8;
    wait_for(&mut [&mut tab], &format!("got {blob_len} application/x-test"));
    fs.clear_events();
    tab.eval("var part = stored.slice(5, -7), clones = structuredClone([stored, part]), copy = clones[1]; void 0");
    let eager_full_copies_on_clone_and_slice = sidecar_reads(&fs);
    tab.eval(r#"(async () => {
        const drain = async blob => {
            const reader = blob.stream().getReader(), chunks = [];
            for (;;) {
                const { done, value } = await reader.read();
                if (done) break;
                chunks.push(value);
            }
            const all = new Uint8Array(chunks.reduce((n, c) => n + c.length, 0));
            chunks.reduce((at, c) => (all.set(c, at), at + c.length), 0);
            return all;
        };
        const hex = b => [...new Uint8Array(b)].map(x => x.toString(16).padStart(2, '0')).join('');
        const sha = async b => hex(await crypto.subtle.digest('SHA-256', b));
        const whole = await drain(clones[0]), piece = await drain(copy);
        console.log('streamed ' + whole.length + ' ' + piece.length + ' '
            + (await sha(whole) === await sha(await source.arrayBuffer())) + ' '
            + (await sha(piece) === await sha(await source.slice(5, -7).arrayBuffer())));
    })(); void 0"#);
    let part_len = blob_len - 12;
    wait_for(&mut [&mut tab], &format!("streamed {blob_len} {part_len} true true"));
    // Only the streams read the sidecar: one positional read per chunk, nothing whole.
    assert_eq!(eager_full_copies_on_clone_and_slice, 0);
    assert_eq!(sidecar_reads(&fs), blob_len.div_ceil(64 << 10) + part_len.div_ceil(64 << 10));
}

#[test]
fn js_idb_blob_reads_and_requests_of_a_navigated_frame_settle_nowhere() {
    let fs = Arc::new(FaultInjectingFs::new());
    let mut tab = paged_tab(&fs, "https://idb.test/frames", r#"
        var calls = [], held = null, f = document.createElement('iframe');
        f.onload = () => console.log('framed');
        f.srcdoc = '<body>old';
        document.body.append(f);
    "#);
    wait_for(&mut [&mut tab], "framed");
    // The old document starts each read and request as it is navigated away from.
    tab.eval(r#"f.onload = null; f.contentWindow.eval(`
        const r = indexedDB.open('nav');
        r.onupgradeneeded = () => r.result.createObjectStore('s');
        r.onsuccess = () => {
            const db = r.result, tx = db.transaction('s', 'readwrite');
            tx.objectStore('s').put(new Blob([new Uint8Array(65536).fill(55)]), 1);
            tx.oncomplete = () => db.transaction('s').objectStore('s').get(1).onsuccess = e => {
                const blob = e.target.result;
                addEventListener('pagehide', () => {
                    const reader = new FileReader();
                    reader.onload = reader.onloadend = reader.onerror = () => top.calls.push('reader ' + reader.readyState);
                    reader.readAsText(blob);
                    const text = blob.text();
                    text.then(() => top.calls.push('text'), () => top.calls.push('text error'));
                    const get = db.transaction('s').objectStore('s').get(1);
                    get.onsuccess = get.onerror = () => top.calls.push('request ' + get.readyState);
                    top.held = { reader, text, get, blob };
                });
                top.console.log('armed');
            };
        };
    `)"#);
    wait_for(&mut [&mut tab], "armed");
    // The upgrade waits for the old document's connection, and the codec worker and the reader
    // queue run in order: the parent's own read of the same blob ends after the old ones.
    tab.eval(r#"
        f.onload = () => {
            held.text.then(() => calls.push('late'));
            const up = indexedDB.open('nav', 2);
            up.onsuccess = () => {
                up.result.close();
                const reader = new FileReader();
                reader.onload = () => console.log('settled ' + [typeof held.get, held.get.readyState, held.reader.readyState,
                    String(held.reader.result), reader.result.length, calls.join('|') || 'none'].join());
                reader.readAsText(held.blob);
            };
        };
        f.srcdoc = '<body>new';
    "#);
    wait_for(&mut [&mut tab], "settled object,pending,2,null,65536,none");
}
