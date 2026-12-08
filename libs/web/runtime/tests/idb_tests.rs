#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::Arc;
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
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        for tab in tabs.iter_mut() {
            let events = tab.session.poll(&mut FixedTextMeasurer);
            tab.record(events);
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
    assert!(tab.log.iter().any(|s| s == "before original kept 2"), "aborted writes must leave no trace");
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
