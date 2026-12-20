//! Storage, binary data, encoding, compression and messaging behaviour, checked through a page.
//! Each test runs one script and reports every check that failed.
#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn eval(page: &mut PageSession, source: &str) -> String {
    page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer)
        .into_iter()
        .find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
            RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("JS threw {value}"),
            _ => None,
        })
        .expect("EvalResult")
}

fn run(body: &str) {
    let thread = std::thread::current();
    let config = RuntimeConfig { wake: Some(Arc::new(move || thread.unpark())), ..Default::default() };
    let mut page = PageSession::with_transport(Size::new(320., 200.), config, MockTransport::default());
    page.handle_command(
        PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: "<!doctype html><body></body>".into() },
        &mut FixedTextMeasurer,
    );
    let common = r#"
        const failed = [];
        let step = 'start';
        const check = (v, msg) => { if (!v) failed.push(msg); };
        const same = (a, b, msg) => check(Object.is(a, b), msg + ': ' + String(a) + ' != ' + String(b));
        const throws = (name, f, msg) => {
            try { f(); failed.push(msg + ': no throw'); } catch (e) { check(e.name === name, msg + ': ' + e); }
        };
        const rejects = (name, p, msg) => p.then(
            () => failed.push(msg + ': resolved'), e => check(e.name === name, msg + ': ' + e));
        const event = (target, type) => new Promise(r => target.addEventListener(type, r, { once: true }));
        const request = r => new Promise((ok, no) => { r.onsuccess = () => ok(r.result); r.onerror = () => no(r.error); });
    "#;
    eval(&mut page, &format!(
        "globalThis.result = 'pending'; {common}\n(async () => {{ {body} }})().then(\
        () => globalThis.result = failed.join('\\n'), e => globalThis.result = 'after ' + step + ': ' + e + '\\n' + (e && e.stack) + failed.join('\\n'));"
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        page.poll(&mut FixedTextMeasurer);
        page.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
        if eval(&mut page, "globalThis.result") != "pending" {
            break;
        }
        assert!(Instant::now() < deadline, "script did not finish after step {}: {}",
            eval(&mut page, "step"), eval(&mut page, "failed.join('\\n')"));
        std::thread::park_timeout(Duration::from_millis(1));
    }
    let failures = eval(&mut page, "globalThis.result");
    assert!(failures.is_empty(), "\n{failures}");
}

#[test]
fn blob_and_file() {
    run(r#"
        const text = b => b.text();
        same(await text(new Blob(['ab', new Uint8Array([99]), new Blob(['d'])])), 'abcd', 'parts');
        same(new File(['x'], 'a/b.txt').name, 'a/b.txt', 'file name');
        same(new File(['x'], 'n').webkitRelativePath, '', 'relative path');
        throws('TypeError', () => new Blob('abc'), 'string parts');
        throws('TypeError', () => new Blob([], 5), 'primitive options');
        new Blob([], null); new Blob([], () => {});
        const order = [];
        new File([{ toString() { order.push('part'); return 'a'; } }], { toString() { order.push('name'); return 'n'; } }, {
            get endings() { order.push('endings'); return undefined; },
            get lastModified() { order.push('lastModified'); return 1; },
            get type() { order.push('type'); return ''; },
        });
        same(order.join(), 'part,name,endings,type,lastModified', 'conversion order');
        same(await text(new Blob(['a\r\nb\rc'], { endings: 'native' })), 'a\nb\nc', 'native endings');
        const blob = new Blob(['hello'], { type: 'Text/Plain' });
        same(blob.type, 'text/plain', 'type lowercased');
        same(await text(blob.slice(1, -1)), 'ell', 'slice');
        step = 'stream';
        const reader = blob.stream().getReader();
        const chunk = await reader.read();
        check(chunk.value instanceof Uint8Array, 'stream chunk type');
        same(new TextDecoder().decode(chunk.value), 'hello', 'stream bytes');
        check((await reader.read()).done, 'stream ends');
        check((await new Blob().stream().getReader().read()).done, 'empty stream');
        const byob = blob.stream().getReader({ mode: 'byob' });
        same((await byob.read(new Uint8Array(3))).value.byteLength, 3, 'byob stream');
        step = 'reader';
        const read = async (how, b, ...rest) => {
            const r = new FileReader();
            r[how](b, ...rest);
            same(r.readyState, FileReader.LOADING, how + ' loading');
            await event(r, 'loadend');
            return r.result;
        };
        same(await read('readAsText', blob), 'hello', 'readAsText');
        same(await read('readAsText', new Blob([new Uint8Array([0xe9])]), 'latin1'), 'é', 'readAsText label');
        same(await read('readAsText', new Blob([new Uint8Array([0xe9])], { type: 'text/plain;charset="windows-1252"' })), 'é', 'readAsText type charset');
        same(await read('readAsBinaryString', new Blob([new Uint8Array([0, 200])])), '\u0000È', 'binary string');
        same(await read('readAsDataURL', new Blob(['hi'])), 'data:application/octet-stream;base64,aGk=', 'data url');
        same((await read('readAsArrayBuffer', blob)).byteLength, 5, 'array buffer');
        const r = new FileReader();
        const seen = [];
        for (const k of ['loadstart', 'progress', 'load', 'abort', 'error', 'loadend']) {
            check('on' + k in r, 'on' + k);
            r['on' + k] = () => seen.push(k);
        }
        r.readAsText(blob);
        throws('InvalidStateError', () => r.readAsText(blob), 'busy reader');
        await new Promise(ok => setTimeout(ok, 10));
        same(seen.join(), 'loadstart,progress,load,loadend', 'event order');
        check(r instanceof EventTarget, 'reader is an EventTarget');
        step = 'url';
        const url = URL.createObjectURL(blob);
        check(url.startsWith('blob:https://example.test/'), 'object url ' + url);
        same(await (await fetch(url)).text(), 'hello', 'fetch blob url');
        URL.revokeObjectURL(url);
        await rejects('TypeError', fetch(url), 'revoked url');
        const form = new FormData();
        form.append('f', new Blob(['x']));
        check(form.get('f') instanceof File && form.get('f').name === 'blob', 'form blob becomes a file');
    "#);
}

#[test]
fn encoding() {
    run(r#"
        const dec = (label, bytes, opts) => new TextDecoder(label, opts).decode(new Uint8Array(bytes));
        same(dec('euc-jp', [0x41, 0xa4, 0xa2, 0x8e, 0xb1]), 'Aあｱ', 'euc-jp');
        same(dec('euc-jp', [0xa4, 0x41, 0xff]), '�A�', 'euc-jp errors');
        same(dec('iso-2022-jp', [0x1b, 0x24, 0x42, 0x24, 0x22, 0x1b, 0x28, 0x42, 0x41]), 'あA', 'iso-2022-jp');
        same(dec('iso-2022-jp', [0x1b, 0x28, 0x4a, 0x5c, 0x7e, 0x1b, 0x28, 0x49, 0x31]), '¥‾ｱ', 'iso-2022-jp roman, kana');
        same(dec('iso-2022-jp', [0x1b, 0x41, 0x0e]), '�A�', 'iso-2022-jp bad escape');
        throws('TypeError', () => dec('iso-2022-jp', [0x1b, 0x28, 0x42, 0x1b, 0x28, 0x42], { fatal: true }), 'double escape');
        const streamed = async (label, chunks) => {
            const d = new TextDecoderStream(label), w = d.writable.getWriter();
            for (const c of chunks) w.write(new Uint8Array(c));
            w.close();
            let out = '';
            for (const reader = d.readable.getReader();;) {
                const { done, value } = await reader.read();
                if (done) return out;
                out += value;
            }
        };
        step = 'stream';
        same(await streamed('euc-jp', [[0xa4], [0xa2, 0x8f], [0xa1], [0xa1]]), 'あ�', 'euc-jp split');
        same(await streamed('iso-2022-jp', [[0x1b, 0x24], [0x42, 0x24], [0x22]]), 'あ', 'iso-2022-jp split');
        step = 'incremental';
        const live = new TextDecoderStream('iso-2022-jp'), writer = live.writable.getWriter(), out = live.readable.getReader();
        writer.write(new Uint8Array([0x41, 0x1b, 0x41, 0x1b]));
        same((await out.read()).value, 'A\ufffdA', 'iso-2022-jp emits before close');
        same(await streamed('utf-8', [[0xef], [0xbb], [0xbf, 0xf0, 0x9f], [0x98, 0x80]]), '\u{1f600}', 'utf-8 split with bom');
        same(await streamed('utf-16le', [[0x3d], [0xd8, 0x00], [0xde]]), '\u{1f600}', 'utf-16 split');
    "#);
}

#[test]
fn compression() {
    run(r#"
        const pipe = async (bytes, t) => new Uint8Array(await new Response(new Blob([bytes]).stream().pipeThrough(t)).arrayBuffer());
        const input = new TextEncoder().encode('squeeze '.repeat(200));
        for (const format of ['gzip', 'deflate', 'deflate-raw']) {
            step = format;
            const packed = await pipe(input, new CompressionStream(format));
            check(packed.length < 100, format + ' compresses');
            same((await pipe(packed, new DecompressionStream(format))).join(), input.join(), format + ' round trip');
            await rejects('TypeError', pipe(packed.slice(0, -1), new DecompressionStream(format)), format + ' truncated');
            const extra = new Uint8Array(packed.length + 1);
            extra.set(packed);
            await rejects('TypeError', pipe(extra, new DecompressionStream(format)), format + ' trailing data');
        }
        throws('TypeError', () => new CompressionStream('brotli-x'), 'bad format');
        step = 'string chunk';
        const gzip = new CompressionStream('gzip');
        const read = rejects('TypeError', gzip.readable.getReader().read(), 'string chunk read');
        await rejects('TypeError', gzip.writable.getWriter().write('text'), 'string chunk');
        await read;
    "#);
}

#[test]
fn structured_clone_and_broadcast() {
    run(r#"
        const e = new RangeError('bad');
        e.extra = 1;
        const clone = v => structuredClone(v, { transfer: [] });
        const c = clone(e);
        check(c instanceof RangeError && c.message === 'bad', 'error kind and message');
        check(!Object.getOwnPropertyNames(c).includes('name'), 'no own name');
        check(!Object.getOwnPropertyNames(clone(new Error())).includes('message'), 'no own message');
        const custom = new TypeError('m');
        custom.name = 'Custom';
        same(clone(custom).name, 'Error', 'unknown name');
        const file = structuredClone(new File(['abc'], 'f', { type: 'a/b', lastModified: 5 }));
        check(file instanceof File && file.name === 'f' && file.type === 'a/b' && file.lastModified === 5, 'file');
        same(await structuredClone(new Blob(['xyz']).slice(1)).text(), 'yz', 'blob slice');
        const o = { n: -0, big: -(2n ** 80n), d: new Date(5), re: /a/gi, m: new Map([[1, new Set([2])]]) };
        o.self = o;
        const copy = structuredClone(o);
        check(Object.is(copy.n, -0) && copy.big === o.big && copy.d.getTime() === 5 && copy.re.flags === 'gi'
            && copy.m.get(1).has(2) && copy.self === copy, 'graph');
        throws('DataCloneError', () => structuredClone(() => 1), 'function');
        throws('DataCloneError', () => structuredClone(Symbol()), 'symbol');
        const buf = new ArrayBuffer(4);
        same(structuredClone(buf, { transfer: [buf] }).byteLength, 4, 'transfer');
        same(buf.byteLength, 0, 'detached');
        step = 'broadcast';
        const [a, b, d] = [1, 2, 3].map(() => new BroadcastChannel('order'));
        const seen = [];
        for (const [name, ch] of [['a', a], ['b', b], ['d', d]]) ch.onmessage = ev => seen.push(name + '<' + ev.data);
        a.postMessage('a');
        d.postMessage('d');
        b.postMessage('b');
        await new Promise(ok => setTimeout(ok, 20));
        same(seen.join(), 'b<a,d<a,a<d,b<d,a<b,d<b', 'port creation order per message');
        a.close();
        throws('InvalidStateError', () => a.postMessage(1), 'closed');
        throws('TypeError', () => new BroadcastChannel(), 'name required');
        throws('DataCloneError', () => b.postMessage(() => 1), 'uncloneable');
        b.close(); d.close();
    "#);
}

#[test]
fn resizable_buffers_keep_their_max_length_through_structured_clone() {
    run(r#"
        const ab = new ArrayBuffer(8, { maxByteLength: 64 });
        new Uint8Array(ab).set([1, 2, 3, 4, 5, 6, 7, 8]);
        const [copy, view] = structuredClone([ab, new Uint8Array(ab, 2, 4)]);
        check(copy.resizable && copy.maxByteLength === 64 && copy.byteLength === 8, 'clone keeps resizable and maxByteLength');
        check(view.buffer === copy && view.length === 4 && view[0] === 3, 'the view shares the copy');
        copy.resize(32);
        check(copy.byteLength === 32 && view[3] === 6 && ab.byteLength === 8, 'the copy resizes on its own');
        const fixed = structuredClone(new ArrayBuffer(4));
        check(!fixed.resizable && fixed.maxByteLength === 4, 'a fixed buffer stays fixed');
        const moved = structuredClone(ab, { transfer: [ab] });
        check(moved.resizable && moved.maxByteLength === 64 && moved.byteLength === 8 && ab.byteLength === 0, 'transfer');
        step = 'port';
        const { port1, port2 } = new MessageChannel();
        const got = event(port2, 'message');
        port2.start();
        port1.postMessage(new ArrayBuffer(2, { maxByteLength: 16 }));
        const data = (await got).data;
        check(data.resizable && data.maxByteLength === 16 && data.byteLength === 2, 'postMessage');
        port1.close();
        port2.close();
    "#);
}

#[test]
fn web_storage() {
    run(r#"
        for (const s of [localStorage, sessionStorage]) {
            s.clear();
            s.setItem('a', 1);
            same(s.getItem('a'), '1', 'stringified');
            same(s.getItem('missing'), null, 'missing');
            same(s.length, 1, 'length');
            same(s.key(0), 'a', 'key');
            same(s.key(5), null, 'key out of range');
            s.setItem('named', 'v');
            s.removeItem('named');
            same(s.length, 1, 'one left');
            s.clear();
            same(s.length, 0, 'cleared');
            check(s instanceof Storage, 'instanceof');
        }
    "#);
}

#[test]
fn workers() {
    run(r#"
        const url = s => URL.createObjectURL(new Blob([s], { type: 'text/javascript' }));
        const src = `onmessage = async e => {
            const r = new FileReaderSync();
            const c = new BroadcastChannel('from-worker');
            c.postMessage('hi');
            postMessage([r.readAsText(e.data), r.readAsDataURL(new Blob(['hi'])), r.readAsBinaryString(new Blob([new Uint8Array([200])])),
                r.readAsArrayBuffer(e.data).byteLength, await new Response(e.data.stream()).text(), typeof indexedDB, typeof structuredClone,
                typeof CompressionStream, typeof TextDecoderStream, typeof caches].join('|'));
        };`;
        const channel = new BroadcastChannel('from-worker');
        const heard = event(channel, 'message');
        const w = new Worker(url(src));
        const got = event(w, 'message');
        w.postMessage(new Blob([new Uint8Array([0xe9])], { type: 'text/plain;charset=windows-1252' }));
        step = 'reply';
        same((await got).data, 'é|data:application/octet-stream;base64,aGk=|È|1|�|object|function|function|function|object', 'worker scope');
        step = 'broadcast';
        same((await heard).data, 'hi', 'broadcast from worker');
        w.terminate();
        channel.close();
        step = 'error';
        const bad = new Worker(url('throw new Error("boom")'));
        const error = await event(bad, 'error');
        check(error.message.includes('boom'), 'error message');
        bad.terminate();
    "#);
}

#[test]
fn indexed_db_keys_indexes_and_cursors() {
    run(r#"
        same(indexedDB.cmp(1, 2), -1, 'cmp');
        same(indexedDB.cmp([1, 'a'], [1, new Date(0)]), 1, 'cmp types');
        throws('DataError', () => indexedDB.cmp({}, 1), 'bad key');
        const open = indexedDB.open('db', 2);
        check(open instanceof IDBOpenDBRequest && open instanceof IDBRequest && open instanceof EventTarget, 'request chain');
        same(open.readyState, 'pending', 'pending');
        throws('InvalidStateError', () => open.result, 'result while pending');
        open.onupgradeneeded = () => {
            const store = open.result.createObjectStore('s', { keyPath: 'id' });
            store.createIndex('by_tag', 'tags', { multiEntry: true });
            store.createIndex('by_name', 'name', { unique: true });
            throws('ConstraintError', () => open.result.createObjectStore('s'), 'duplicate store');
            throws('SyntaxError', () => open.result.createObjectStore('t', { keyPath: 'a b' }), 'bad key path');
        };
        step = 'open';
        const db = await request(open);
        same(db.version, 2, 'version');
        same([...db.objectStoreNames].join(), 's', 'store names');
        let tx = db.transaction('s', 'readwrite');
        same(tx.durability, 'default', 'durability');
        same(tx.mode, 'readwrite', 'mode');
        same(db.transaction('s', 'readonly', { durability: 'strict' }).durability, 'strict', 'durability option');
        same(db.transaction(db.objectStoreNames).objectStoreNames.length, 1, 'scope from a string list');
        throws('InvalidAccessError', () => db.transaction([]), 'empty scope');
        throws('NotFoundError', () => db.transaction('nope'), 'unknown store');
        let store = tx.objectStore('s');
        same(tx.objectStore('s'), store, 'same store object');
        store.add({ id: 1, name: 'b', tags: ['x', 'y'], file: new Blob(['q']) });
        store.add({ id: 2, name: 'a', tags: ['y'] });
        store.add({ id: 3, name: 'c', tags: [] });
        step = 'fill';
        await event(tx, 'complete');
        tx = db.transaction('s');
        store = tx.objectStore('s');
        throws('ReadOnlyError', () => store.put({ id: 9 }), 'read only');
        step = 'queries';
        same(await request(store.count()), 3, 'count');
        same((await request(store.getAll(IDBKeyRange.lowerBound(2)))).map(v => v.id).join(), '2,3', 'getAll range');
        same((await request(store.getAllKeys(null, 2))).join(), '1,2', 'getAllKeys limit');
        same(await (await request(store.get(1))).file.text(), 'q', 'stored blob');
        same(await request(store.getKey(IDBKeyRange.bound(2, 3, true))), 3, 'getKey');
        tx = db.transaction('s');
        const index = tx.objectStore('s').index('by_tag');
        same(await request(index.count('y')), 2, 'multiEntry count');
        same((await request(index.getAllKeys('y'))).join(), '1,2', 'index keys');
        const walk = (source, ...args) => new Promise(ok => {
            const out = [], r = source.openCursor(...args);
            r.onsuccess = () => {
                const c = r.result;
                if (!c) return ok(out.join());
                out.push(c.key + ':' + c.primaryKey);
                c.continue();
            };
        });
        step = 'cursors';
        same(await walk(index), 'x:1,y:1,y:2', 'index cursor');
        same(await walk(db.transaction('s').objectStore('s').index('by_name'), null, 'prev'), 'c:3,b:1,a:2', 'reverse');
        same(await walk(db.transaction('s').objectStore('s').index('by_tag'), null, 'nextunique'), 'x:1,y:1', 'unique');
        step = 'errors';
        tx = db.transaction('s', 'readwrite');
        const dup = tx.objectStore('s').add({ id: 1, name: 'z' });
        dup.onerror = ev => { same(dup.error.name, 'ConstraintError', 'duplicate key'); ev.preventDefault(); };
        await event(tx, 'complete');
        tx = db.transaction('s', 'readwrite');
        tx.objectStore('s').delete(1);
        tx.abort();
        await event(tx, 'abort');
        same(tx.error, null, 'explicit abort has no error');
        throws('InvalidStateError', () => tx.objectStore('s'), 'finished transaction');
        same(await request(db.transaction('s').objectStore('s').count()), 3, 'abort rolls back');
        const list = await indexedDB.databases();
        same(list.map(d => d.name + d.version).join(), 'db2', 'databases');
        db.close();
        throws('InvalidStateError', () => db.transaction('s'), 'closed database');
        step = 'delete';
        same(await request(indexedDB.deleteDatabase('db')), undefined, 'delete');
    "#);
}

#[test]
fn queuing_strategy_size_is_per_realm() {
    run(r#"
        const frame = document.body.appendChild(document.createElement('iframe'));
        for (const type of ['CountQueuingStrategy', 'ByteLengthQueuingStrategy']) {
            const mine = new window[type]({ highWaterMark: 1 }), theirs = new frame.contentWindow[type]({ highWaterMark: 1 });
            same(mine.size, new window[type]({ highWaterMark: 2 }).size, type + ' one per realm');
            check(mine.size !== theirs.size, type + ' differs across realms');
            check(theirs.size instanceof frame.contentWindow.Function, type + ' belongs to its realm');
        }
        same(new ByteLengthQueuingStrategy({ highWaterMark: 1 }).size(new Uint8Array(7)), 7, 'byte size');
        frame.remove();
    "#);
}

#[test]
fn idl_attributes_live_on_prototypes() {
    run(r#"
        const open = indexedDB.open('idl', 1);
        open.onupgradeneeded = () => {
            const store = open.result.createObjectStore('s', { keyPath: 'id' });
            store.createIndex('by', 'tag');
        };
        const db = await request(open);
        const tx = db.transaction('s', 'readwrite');
        const store = tx.objectStore('s');
        await request(store.put({ id: 1, tag: 'b' }));
        await request(store.put({ id: 2, tag: 'a' }));
        same(Object.keys(store).length, 0, 'no own attributes');
        same([db.name, tx.mode, store.name, store.keyPath, store.index('by').name].join(), 'idl,readwrite,s,id,by', 'values');
        throws('TypeError', () => Object.getOwnPropertyDescriptor(IDBObjectStore.prototype, 'name').get.call({}), 'getter receiver');
        const records = await request(store.index('by').getAllRecords({ direction: 'prev', count: 1 }));
        same(records[0] instanceof IDBRecord, true, 'record');
        same([records.length, records[0].key, records[0].primaryKey, records[0].value.id].join(), '1,b,1,1', 'record members');
        throws('TypeError', () => IDBKeyRange.only(), 'required argument');
        throws('TypeError', () => indexedDB.cmp.call(null, 1, 2), 'factory receiver');
        await rejects('TypeError', indexedDB.databases.call({}), 'databases receiver');
        same(indexedDB, indexedDB, 'one factory');

        const input = document.createElement('input');
        input.type = 'file';
        same(input.files instanceof FileList, true, 'FileList');
        same(input.files, input.files, 'same list');
        same([input.files.length, input.files.item(0)].join(), '0,', 'empty list');

        const reader = new Blob(['hé']).textStream().getReader();
        let text = '';
        for (let r; !(r = await reader.read()).done;) text += r.value;
        same(text, 'hé', 'textStream');
        for (const name of ['onload', 'onabort', 'onerror']) same(name in FileReader.prototype, true, name);
    "#);
}

#[test]
fn transfer_lists_keep_graph_identity_and_commit_only_after_validation() {
    run(r#"
        const buffers = Array.from({length: 80}, (_, i) => new Uint8Array([i]).buffer);
        const duplicate = [...buffers, buffers[0]];
        throws('DataCloneError', () => structuredClone({}, {transfer: duplicate}), 'late duplicate');
        throws('DataCloneError', () => structuredClone({bad: Symbol()}, {transfer: buffers}), 'bad graph');
        check(buffers.every(b => b.byteLength === 1), 'no early detach');

        const first = new MessageChannel(), second = new MessageChannel();
        const transfer = [second.port1, ...buffers, first.port1];
        const src = {first: first.port1, second: second.port1, again: first.port1};
        src.views = buffers.slice(1).reverse().map(b => new Uint8Array(b));
        src.raw = buffers[79];
        src.self = src;
        const copy = structuredClone(src, {transfer});
        check(copy.self === copy && copy.first === copy.again && copy.first !== copy.second, 'ports and cycles');
        check(copy.raw === copy.views[0].buffer && copy.views.every((v, i) => v[0] === 79 - i), 'view aliases');
        check(buffers.every(b => b.byteLength === 0), 'even an unreferenced buffer moves');
        const received = [copy.first, copy.second].map(port =>
            new Promise(resolve => { port.onmessage = e => resolve(e.data); }));
        first.port2.postMessage('A');
        second.port2.postMessage('B');
        same((await Promise.all(received)).join(), 'A,B', 'ports retain transfer-list order');
        for (const p of [copy.first, copy.second, first.port2, second.port2]) p.close();
    "#);
}
