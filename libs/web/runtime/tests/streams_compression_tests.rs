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

fn run(body: &str) {
    let mut page = PageSession::with_transport(Size::new(320., 200.), RuntimeConfig::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(),
        html: "<!doctype html><body></body>".into() }, &mut FixedTextMeasurer);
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
            await writer.write(new Uint8Array([255, 255, 255]));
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
