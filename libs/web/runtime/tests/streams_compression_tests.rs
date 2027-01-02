//! Exercise the public stream constructors through a browser page and its microtask queue.
#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn eval(page: &mut PageSession, source: &str) -> String {
    page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer)
        .into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
            RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("JS threw {value}"),
            _ => None,
        }).expect("EvalResult")
}

fn page() -> PageSession {
    let mut page = PageSession::with_transport(Size::new(320., 200.), RuntimeConfig::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(),
        html: "<!doctype html><body></body>".into() }, &mut FixedTextMeasurer);
    page
}

fn run(body: &str) {
    let mut page = page();
    let common = r#"
        const check = (v, msg) => { if (!v) throw Error(msg); };
        const source = chunks => new ReadableStream({ start(c) { for (const v of chunks) c.enqueue(v); c.close(); } });
        const all = async s => {
            const values = [], reader = s.getReader();
            for (;;) { const r = await reader.read(); if (r.done) return values; values.push(r.value); }
        };
        const rejects = async (p, msg) => {
            const e = await p.then(() => null, e => e);
            check(e instanceof TypeError, msg + ' (' + e + ')');
        };
    "#;
    eval(&mut page, &format!("globalThis.result = 'pending'; (async () => {{ {common}\n{body} }})().then(\
        () => globalThis.result = 'ok', e => globalThis.result = String(e));"));
    page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "globalThis.result"), "ok");
}

#[test]
fn transform_stream_identity_and_async_transform_flush() {
    run(r#"
        const token = {};
        const identity = new TransformStream();
        check(identity.readable instanceof ReadableStream && identity.writable instanceof WritableStream, 'stream sides');
        check((await all(source([token]).pipeThrough(identity)))[0] === token, 'identity');
        const log = [];
        const transform = {
            async start(c) {
                check(c instanceof TransformStreamDefaultController && c.desiredSize === 0, 'controller');
                await Promise.resolve(); log.push('start');
            },
            async transform(x, c) {
                check(this === transform, 'callback receiver');
                await Promise.resolve(); log.push(x); c.enqueue(x + x);
            },
            async flush(c) { await Promise.resolve(); log.push('end'); c.enqueue('!'); }
        };
        const ts = new TransformStream(transform);
        const writer = ts.writable.getWriter();
        const firstWrite = writer.write('a');
        check(writer.desiredSize === 0, 'writable queue size');
        let ready = false;
        writer.ready.then(() => ready = true);
        await Promise.resolve();
        check(!ready, 'writer.ready waits for backpressure');
        const writes = [firstWrite, writer.write('b'), writer.close()];
        await Promise.resolve();
        check(!log.includes('a'), 'wait for readable demand');
        check((await all(ts.readable)).join() === 'aa,bb,!', 'async transform and flush');
        await Promise.all(writes);
        check(log.join() === 'start,a,b,end', 'ordered callbacks');

        let control;
        const stop = new TransformStream({start(c) { control = c; }});
        const w = stop.writable.getWriter();
        const closed = rejects(w.closed, 'terminated writer');
        control.enqueue('last'); control.terminate();
        check((await all(stop.readable)).join() === 'last', 'terminate drains queued data');
        await closed; await rejects(w.write('late'), 'write after terminate');

        const reason = Error('transform failed');
        const failed = source([1]).pipeThrough(new TransformStream({ async transform() { throw reason; } }));
        check(await failed.getReader().read().catch(e => e) === reason, 'same rejection on readable');

        const interrupted = new TransformStream({
            transform(chunk, c) { c.enqueue(chunk); c.terminate(); throw reason; }
        }, undefined, {highWaterMark: 1});
        const writer2 = interrupted.writable.getWriter();
        const reader2 = interrupted.readable.getReader();
        const closed2 = reader2.closed.catch(e => e);
        check(await writer2.write(1).catch(e => e) === reason, 'write rejects with transform exception');
        check(await closed2 === reason, 'queued output cannot hide an exception after terminate');
    "#);
}

#[test]
fn retained_stream_endpoints_settle_after_removing_their_frame() {
    run(r#"
        for (const name of ['TransformStream', 'TextEncoderStream', 'TextDecoderStream']) {
            const frame = document.body.appendChild(document.createElement('iframe'));
            const stream = new frame.contentWindow[name]();
            const reader = stream.readable.getReader();
            const writer = stream.writable.getWriter();
            const next = reader.read();
            if (name !== 'TransformStream') await writer.ready;
            frame.remove();
            await writer.write(name === 'TextDecoderStream' ? new Uint8Array([65]) : 'A');
            const item = await next;
            check(!item.done && (name === 'TextEncoderStream' ? item.value[0] === 65 : item.value === 'A'), name);
            await writer.close();
            await Promise.all([reader.closed, writer.closed]);
        }
    "#);
}

#[test]
fn compression_and_decompression_roundtrip_all_three_formats() {
    run(r#"
        const text = 'streams '.repeat(400);
        const data = new TextEncoder().encode(text);
        const chunks = () => source([data.subarray(0, 7), new DataView(data.buffer, 7, 24), data.subarray(31)]);
        for (const format of ['gzip', 'deflate', 'deflate-raw']) {
            const compress = () => chunks().pipeThrough(new CompressionStream(format));
            const compressed = new Uint8Array(await new Response(compress()).arrayBuffer());
            check(compressed.length < data.length, 'compressible ' + format);
            const bytes = new Uint8Array(await new Response(compress().pipeThrough(new DecompressionStream(format))).arrayBuffer());
            check(bytes.length === data.length && bytes.every((b,i) => b === data[i]), 'exact roundtrip ' + format);
            const half = compressed.length >> 1;
            const decoded = source([compressed.slice(0,half).buffer, compressed.subarray(half)])
                .pipeThrough(new DecompressionStream(format));
            check(await new Response(decoded).text() === text, 'split compressed data ' + format);
            const truncated = compressed.slice(0, compressed.length - 1);
            await rejects(new Response(source([truncated]).pipeThrough(new DecompressionStream(format))).arrayBuffer(), 'truncated ' + format);
            const ds = new DecompressionStream(format);
            const readError = rejects(new Response(ds.readable).text(), 'reader rejects corruption');
            const writer = ds.writable.getWriter();
            const closed = rejects(writer.closed, 'writer.closed rejects corruption');
            await rejects(writer.write(new Uint8Array([255, 255, 255])), 'writer.write rejects malformed header');
            await rejects(writer.close(), 'writer.close rejects corruption');
            await Promise.all([closed, readError]);
        }
        for (const C of [CompressionStream, DecompressionStream]) {
            let error;
            try { new C('br'); } catch (e) { error = e; }
            check(error instanceof TypeError, 'invalid format');
        }
    "#);
}

#[test]
fn decompression_emits_before_close_and_obeys_reader_demand() {
    run(r#"
        for (const format of ['gzip', 'deflate', 'deflate-raw']) {
            const input = new Uint8Array(180003).fill(81);
            const packed = new Uint8Array(await new Response(
                source([input]).pipeThrough(new CompressionStream(format))).arrayBuffer());
            const ds = new DecompressionStream(format);
            const writer = ds.writable.getWriter(), reader = ds.readable.getReader();
            let finished = false;
            const writing = writer.write(packed).then(() => { finished = true; });
            const first = await reader.read();
            check(!first.done && first.value.length > 0 && first.value.length <= 32768, 'bounded first read');
            await Promise.resolve();
            check(!finished, 'one write must wait for more reads');
            packed.fill(0);
            let count = first.value.length;
            const close = writer.close();
            for (;;) {
                const { done, value } = await reader.read();
                if (done) break;
                check(value.length > 0 && value.length <= 32768, 'bounded output');
                check(value[0] === 81 && value[value.length - 1] === 81, 'write snapshot');
                count += value.length;
            }
            await Promise.all([writing, close]);
            check(finished && count === input.length, 'all output bytes');
        }
    "#);
}

#[test]
fn corrupt_trailer_errors_after_live_one_byte_writes() {
    run(r#"
        for (const format of ['gzip', 'deflate']) {
            const input = new Uint8Array(8193).fill(101);
            const packed = new Uint8Array(await new Response(
                source([input]).pipeThrough(new CompressionStream(format))).arrayBuffer());
            const ds = new DecompressionStream(format);
            const writer = ds.writable.getWriter(), reader = ds.readable.getReader();
            let count = 0;
            const reading = rejects((async () => {
                for (;;) {
                    const { done, value } = await reader.read();
                    if (done) return;
                    count += value.length;
                }
            })(), 'corrupt trailer reaches reader');
            for (let i = 0; i < packed.length - 1; i++) await writer.write(packed.subarray(i, i + 1));
            check(count === input.length, 'all data before end of trailer');
            const bad = new Uint8Array([packed[packed.length - 1] ^ 1]);
            await rejects(writer.write(bad), 'corrupt trailer reaches writer');
            await reading;
        }
    "#);
}

#[test]
fn codec_cancellation_unblocks_a_partial_write() {
    run(r#"
        const packed = await new Response(source([new Uint8Array(100003)])
            .pipeThrough(new CompressionStream('gzip'))).arrayBuffer();
        for (const abort of [true, false]) {
            const ds = new DecompressionStream('gzip');
            const writer = ds.writable.getWriter(), reader = ds.readable.getReader();
            const reason = { abort };
            const writing = writer.write(packed).catch(e => e);
            check((await reader.read()).value.length > 0, 'work before cancellation');
            if (abort) await writer.abort(reason);
            else await reader.cancel(reason);
            check(await writing === reason, 'partial write rejects with cancellation reason');
        }
    "#);
}

#[test]
fn text_encoder_and_decoder_stream_split_multibyte_chunks() {
    run(r#"
        const encoder = new TextEncoderStream();
        check(encoder.encoding === 'utf-8', 'encoder label');
        const encoded = source(['A\uD83D', '', '\uDE42漢', '\uDC00', '\uD800']).pipeThrough(encoder);
        check(await new Response(encoded).text() === 'A🙂漢��', 'split pair, lone low and trailing high surrogate');
        const decoder = new TextDecoderStream();
        check(decoder.encoding === 'utf-8' && !decoder.fatal && !decoder.ignoreBOM, 'decoder defaults');
        const bytes = xs => new Uint8Array(xs);
        const split = [[239],[187,191,240,159],[153,130,230],[188],[162]].map(bytes);
        check((await all(source(split).pipeThrough(decoder))).join('') === '🙂漢', 'split BOM, emoji and CJK');
        const keep = new TextDecoderStream('utf8', {ignoreBOM:true});
        check(keep.ignoreBOM && (await all(source(split).pipeThrough(keep))).join('') === '\uFEFF🙂漢', 'preserve BOM');
        const fatal = new TextDecoderStream('utf-8', {fatal:true});
        check(fatal.fatal, 'fatal getter');
        await rejects(all(source([bytes([255])]).pipeThrough(fatal)), 'invalid UTF-8');
        await rejects(all(source([bytes([240,159])]).pipeThrough(new TextDecoderStream('utf8', {fatal:true}))), 'truncated UTF-8 on flush');
    "#);
}

#[test]
fn readable_stream_byob_reader_and_pipe_to() {
    run(r#"
        let ctrl;
        const s = new ReadableStream({type:'bytes', start(c){ctrl=c;}});
        const r = s.getReader({mode:'byob'});
        check(r instanceof ReadableStreamBYOBReader, 'reader brand');
        const buf = new ArrayBuffer(8);
        new Uint8Array(buf).fill(99);
        const pending = r.read(new Uint8Array(buf,2,3));
        check(buf.byteLength === 0, 'transferred immediately');
        ctrl.enqueue(new Uint8Array([1,2,3,4,5]));
        const a = await pending;
        check(!a.done && a.value.byteOffset === 2 && a.value.byteLength === 3 && a.value.join() === '1,2,3', 'offset BYOB read');
        check(new Uint8Array(a.value.buffer)[5] === 99, 'untouched suffix');
        const b = await r.read(new DataView(new ArrayBuffer(8),3));
        check(!b.done && b.value instanceof DataView && b.value.byteLength === 2 && b.value.getUint8(1) === 5, 'queued surplus');
        const partial = r.read(new Uint16Array(2));
        ctrl.enqueue(new Uint8Array([6])); ctrl.enqueue(new Uint8Array([7])); ctrl.close();
        const c = await partial;
        check(c.value instanceof Uint16Array && new Uint8Array(c.value.buffer,0,2).join() === '6,7', 'partial element');
        const end = await r.read(new Uint8Array(4));
        check(end.done && end.value.byteLength === 0, 'BYOB EOF');
        let pulls = 0;
        const direct = new ReadableStream({type:'bytes', async pull(controller) {
            check(controller instanceof ReadableByteStreamController, 'byte controller');
            const req = controller.byobRequest;
            check(req instanceof ReadableStreamBYOBRequest && req === controller.byobRequest, 'active request');
            if (pulls++ === 0) {
                await Promise.resolve();
                const v = req.view; v[0] = 9; v[1] = 8; v[2] = 7;
                req.respondWithNewView(v.subarray(0,3));
                check(req.view === null && v.byteLength === 0, 'request invalidated after response');
            } else { controller.close(); req.respond(0); }
        }}).getReader({mode:'byob'});
        const word = await direct.read(new Uint16Array(2));
        check(word.value.byteLength === 2 && new Uint8Array(word.value.buffer)[0] === 9, 'responded into supplied buffer');
        check((await direct.read(new Uint8Array(4))).value.join() === '7', 'unaligned response retains remainder');
        check((await direct.read(new Uint8Array(2))).done, 'source responded at EOF');
        let push; const writes = [];
        const rs = new ReadableStream({start(c) { push = c; }});
        const ws = new WritableStream({async write(x){await Promise.resolve(); writes.push(x);}, close(){writes.push('end');}});
        const piped = rs.pipeTo(ws,{preventClose:true});
        check(rs.locked && ws.locked, 'synchronous locks');
        await Promise.resolve(); push.enqueue('a'); push.enqueue('b'); push.close();
        await piped;
        check(!rs.locked && !ws.locked && writes.join() === 'a,b', 'pending source and preventClose');
        await ws.close(); check(writes.join() === 'a,b,end', 'explicit close');
        const aborter = new AbortController();
        const signal = aborter.signal;
        let cancelled = false, aborted = false;
        const idle = new ReadableStream({async cancel(v) { await Promise.resolve(); cancelled = v; }});
        const dest = new WritableStream({async abort(v) { await Promise.resolve(); aborted = v; }});
        const stopped = idle.pipeTo(dest, {signal});
        aborter.abort('stop');
        check(await stopped.catch(e => e) === 'stop' && cancelled === 'stop' && aborted === 'stop', 'signal shutdown');
        check(!idle.locked && !dest.locked, 'abort releases locks');
    "#);
}

#[test]
fn tee_delivers_live_chunks_before_close_and_preserves_binary_views() {
    run(r#"
        let producer;
        const input = new ReadableStream({type:'bytes', start(c){ producer = c; }});
        const [left, right] = input.tee();
        check(input.locked, 'tee owns the producer');
        const reader = left.getReader({mode:'byob'});
        const first = reader.read(new Uint8Array(4));
        producer.enqueue(new Uint8Array([99, 2, 3, 99]).subarray(1,3));
        const chunk = await first;
        check(!chunk.done && String(chunk.value) === '2,3', 'first bytes before EOF');
        chunk.value[0] = 9;
        producer.enqueue(new Uint8Array([4]));
        producer.close();
        check(String((await reader.read(new Uint8Array(3))).value) === '4', 'second chunk');
        check((await reader.read(new Uint8Array(1))).done, 'left EOF');
        check(String(new Uint8Array(await new Response(right).arrayBuffer())) === '2,3,4', 'independent bytes');
        const marker = {};
        const [a,b] = source([marker, 7]).tee();
        const [aa,bb] = await Promise.all([all(a), all(b)]);
        check(aa[0] === marker && bb[0] === marker && aa[1] === 7 && bb[1] === 7, 'default streams share values');
    "#);
}

#[test]
fn cloned_streaming_bodies_keep_queued_and_future_bytes() {
    run(r#"
        for (const upload of [false,true]) {
            let count = 0;
            const source = new ReadableStream({async pull(c) {
                await Promise.resolve();
                c.enqueue(new Uint8Array([65 + count++]));
                if (count === 3) c.close();
            }});
            const first = upload ? new Request('/segment', {method:'POST', body:source, duplex:'half'}) : new Response(source);
            const second = first.clone();
            check(first.body !== second.body && source.locked, 'clone splits a live body');
            const left = first.text();
            check(await second.text() === 'ABC' && await left === 'ABC' && count === 3, 'one producer, both consumers');
        }
    "#);
}

#[test]
fn tee_propagates_failures_and_waits_for_both_cancellations() {
    run(r#"
        let reason;
        const input = new ReadableStream({cancel(v){reason = v;}});
        const [left,right] = input.tee();
        let done = false;
        const waiting = right.cancel('right').then(() => { done = true; });
        await Promise.resolve();
        check(!done && reason === undefined, 'first branch waits');
        await left.cancel('left');
        await waiting;
        check(String(reason) === 'left,right', 'reasons keep branch order');
        let producer;
        const [a,b] = new ReadableStream({start(c){producer = c;}}).tee();
        const reading = a.getReader().read().catch(e => e);
        producer.error('broken');
        check(await reading === 'broken' && await b.getReader().read().catch(e => e) === 'broken', 'error reaches both');
        const [c,d] = source(['first','next']).tee();
        const canceled = c.cancel();
        check(String(await all(d)) === 'first,next', 'other branch continues');
        await canceled;
    "#);
}

#[test]
fn tee_keeps_live_branches_and_cancel_reasons_across_collection() {
    let mut page = page();
    page.set_stress_gc(true);
    eval(&mut page, r#"
        var result = 'pending', next, waiting, copy, producer;
        (() => {
            const stream = new ReadableStream({async cancel([a,b]) {
                await Promise.resolve();
                result = a.data.join() + '|' + b.data.join();
            }});
            const [a,b] = stream.tee();
            next = b;
            waiting = a.cancel({data:new Uint8Array([0,5])});
            const original = new Response(new ReadableStream({start(c) { producer = c; }}));
            copy = original.clone();
        })();
    "#);
    page.collect_garbage();
    eval(&mut page, r#"
        Promise.all([waiting,next.cancel({data:new Uint8Array([255,2])}),copy.text()])
            .then(([, , text]) => { result += '|' + text; });
        producer.enqueue(new Uint8Array([65]));
        producer.close();
    "#);
    page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "result"), "0,5|255,2|A");
}

#[test]
fn streams_abort_and_fetch_conformance() {
    run(r#"
        const source3 = () => source([1, 2, 3]);
        check(await source3().cancel('x') === undefined, 'stream cancel');
        check(await source3().getReader().cancel('x') === undefined, 'reader cancel');

        const seen = [];
        for await (const v of source3()) seen.push(v);
        check(seen.join() === '1,2,3', 'for await ' + seen);
        check(ReadableStream.prototype[Symbol.asyncIterator] === ReadableStream.prototype.values, 'values');
        const early = source3();
        for await (const v of early) break;
        check(!early.locked, 'break releases the lock');
        const from = [];
        for await (const v of ReadableStream.from([Promise.resolve('a'), 'b'])) from.push(v);
        check(from.join() === 'a,b', 'from ' + from);

        const count = new CountQueuingStrategy({ highWaterMark: 4 });
        const bytes = new ByteLengthQueuingStrategy({ highWaterMark: 16 });
        check(count.highWaterMark === 4 && count.size('abc') === 1, 'count');
        check(bytes.highWaterMark === 16 && bytes.size(new Uint8Array(3)) === 3, 'bytes');
        check(count instanceof CountQueuingStrategy, 'instance');

        const got = [];
        await source3().pipeTo(new WritableStream({ write(c) { got.push(c); } }, { highWaterMark: 1 }));
        check(got.join() === '1,2,3', 'hwm 1 ' + got);
        const stalled = [];
        source3().pipeTo(new WritableStream({ write(c) { stalled.push(c); } }, { highWaterMark: 0 }));
        await Promise.resolve();
        check(stalled.length === 0, 'hwm 0 backpressure ' + stalled);

        const signal = new AbortController();
        const order = [];
        signal.signal.addEventListener('abort', () => order.push('first'));
        signal.signal.onabort = () => order.push('onabort');
        signal.signal.addEventListener('abort', { handleEvent(e) { order.push('object ' + e.type); } });
        const gone = new AbortController();
        signal.signal.addEventListener('abort', () => order.push('removed'), { signal: gone.signal });
        gone.abort();
        signal.signal.dispatchEvent(new Event('abort'));
        check(order.join() === 'first,onabort,object abort', 'order ' + order);
        order.length = 0;
        signal.abort();
        check(order.join() === 'first,onabort,object abort', 'abort ' + order);

        for (const f of [Headers, Response, AbortController]) {
            let name;
            try { f(); } catch (e) { name = e.name; }
            check(name === 'TypeError', f.name + ' without new');
        }
    "#);
}

#[test]
fn a_cancelled_fetch_rejects_with_an_abort_error() {
    let mut p = page();
    eval(&mut p, "globalThis.names = new Set(); \
        const c = new AbortController(); \
        for (let i = 0; i < 160; i++) fetch('/x', { signal: c.signal }).catch(e => names.add((e instanceof DOMException) + ':' + e.name)); \
        c.abort();");
    p.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "names.has('true:AbortError')"), "true");
}

#[test]
fn iterators_queue_totals_and_pipe_writes_follow_the_standard() {
    run(r#"
        const it = new ReadableStream().values();
        const proto = Object.getPrototypeOf(it);
        const asyncProto = Object.getPrototypeOf(Object.getPrototypeOf(async function* () {}).prototype);
        check(Object.getPrototypeOf(proto) === asyncProto, 'iterator prototype');
        check(Object.keys(proto).sort().join() === 'next,return', 'iterator methods');
        let threw = false;
        try { ReadableStream.from('text'); } catch (e) { threw = e instanceof TypeError; }
        check(threw, 'from() needs an object');

        let c;
        new ReadableStream({ start(x) { c = x; } });
        c.enqueue(1);
        const writes = [];
        let control;
        const input = new ReadableStream({ start(x) { control = x; } });
        const done = input.pipeTo(new WritableStream({ write(v) { writes.push(v); } }));
        for (let i = 0; i < 10; i++) await Promise.resolve();
        control.enqueue('a');
        check(writes.length === 0, 'enqueue must not call write');
        control.close();
        await done;
        check(writes.join() === 'a', 'piped');
    "#);
}

#[test]
fn releasing_a_lock_rejects_pending_promises_and_replaces_settled_ones() {
    run(r#"
        const stream = new ReadableStream({type: 'bytes'});
        for (const options of [undefined, {mode: 'byob'}]) {
            const reader = stream.getReader(options);
            const first = reader.closed;
            const read = reader.read(new Uint8Array(1));
            reader.releaseLock();
            check(!stream.locked && reader.closed === first, 'pending reader.closed');
            await rejects(first, 'released reader');
            await rejects(read, 'queued read');
        }
        const reader = source([]).getReader();
        const done = reader.closed;
        reader.releaseLock();
        check(reader.closed !== done, 'settled reader.closed');
        await done;
        await rejects(reader.closed, 'released after close');

        const sink = new WritableStream();
        const writer = sink.getWriter();
        const ready = writer.ready, closed = writer.closed;
        writer.releaseLock();
        check(!sink.locked && writer.closed === closed, 'pending writer.closed');
        check(writer.ready !== ready, 'settled writer.ready');
        await ready;
        await rejects(writer.ready, 'released writer.ready');
        await rejects(closed, 'released writer.closed');

        const next = sink.getWriter();
        const finished = next.closed;
        await next.close();
        next.releaseLock();
        check(next.closed !== finished, 'settled writer.closed');
        await finished;
        await rejects(next.closed, 'writer released after close');
    "#);
}
