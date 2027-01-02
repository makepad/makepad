//! Canvas image sources, the `document.body` setter, `Storage` named properties and streaming
//! text encodings.

use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};

fn session(body: &str) -> PageSession {
    let mut page = PageSession::new(Size::new(800.0, 600.0), RuntimeConfig::default());
    page.handle_command(
        PageCommand::LoadHtml { base_url: "https://handback.test/".into(), html: format!("<!DOCTYPE html><body>{body}</body>").into() },
        &mut FixedTextMeasurer,
    );
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    for event in events {
        if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = event {
            assert!(ok, "script threw: {value}\n{source}");
            return value;
        }
    }
    panic!("no result for {source}");
}

#[test]
fn draw_image_takes_offscreen_canvases_and_refuses_unusable_sources() {
    let mut page = session("<canvas id=c width=4 height=4></canvas>");
    let got = eval(&mut page, r#"
        const c = document.getElementById('c'), ctx = c.getContext('2d');
        const off = new OffscreenCanvas(2, 2), o = off.getContext('2d');
        o.fillStyle = '#0a141e'; o.fillRect(0, 0, 2, 2);
        ctx.drawImage(off, 0, 0);
        const name = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        const bitmap = off.transferToImageBitmap(); bitmap.close();
        const layered = new OffscreenCanvas(2, 2), l = layered.getContext('2d');
        const out = [ctx.getImageData(1, 1, 1, 1).data.join(' '), name(() => ctx.drawImage(bitmap, 0, 0)),
            name(() => ctx.drawImage(new OffscreenCanvas(0, 2), 0, 0)), name(() => ctx.drawImage({}, 0, 0))];
        l.beginLayer();
        out.push(name(() => ctx.drawImage(layered, 0, 0)));
        ctx.beginLayer();
        out.push(name(() => c.toDataURL()));
        ctx.endLayer();
        out.join()
    "#);
    assert_eq!(got, "10 20 30 255,InvalidStateError,InvalidStateError,TypeError,InvalidStateError,InvalidStateError");
}

#[test]
fn a_premultiplied_bitmap_draws_the_colors_it_was_made_from() {
    let mut page = session("<canvas id=c width=2 height=2></canvas>");
    eval(&mut page, r#"
        const data = new ImageData(2, 2);
        for (let i = 0; i < 4; i++) data.data.set([64, 128, 255, 128], i * 4);
        const ctx = document.getElementById('c').getContext('2d');
        createImageBitmap(data, {premultiplyAlpha: 'premultiply'}).then(b => {
            ctx.drawImage(b, 0, 0);
            globalThis.got = ctx.getImageData(0, 0, 1, 1).data.join(' ');
        });
    "#);
    // `createImageBitmap` resolves in a later task.
    page.poll_until_idle(&mut FixedTextMeasurer, std::time::Duration::from_secs(1));
    assert_eq!(eval(&mut page, "got"), "64 128 255 128");
}

#[test]
fn document_body_is_replaced_or_appended() {
    let mut page = session("<p>old</p>");
    let got = eval(&mut page, r#"
        const name = v => { try { document.body = v; return 'ok'; } catch (e) { return e.name; } };
        const old = document.body, next = document.createElement('body');
        next.id = 'next';
        const out = [name(next), document.body.id, old.isConnected, name(document.createElement('div')), name(null), name('x')];
        document.body.remove();
        const frames = document.createElement('frameset');
        out.push(name(frames), document.documentElement.lastChild === frames);
        document.documentElement.remove();
        out.push(name(document.createElement('body')));
        out.join()
    "#);
    assert_eq!(got, "ok,next,false,HierarchyRequestError,HierarchyRequestError,TypeError,ok,true,HierarchyRequestError");
}

#[test]
fn storage_items_are_named_properties() {
    let mut page = session("");
    let got = eval(&mut page, r#"
        localStorage.clear();
        localStorage.foo = 1; localStorage['bar'] = 'b';
        Object.defineProperty(localStorage, 'baz', {value: 'z'});
        const out = [localStorage.getItem('foo'), typeof localStorage.foo, 'foo' in localStorage, localStorage.length,
            Object.keys(localStorage).join(' '), JSON.stringify(localStorage)];
        delete localStorage.foo;
        out.push('foo' in localStorage, localStorage.getItem('foo'), localStorage.foo);
        // A prototype member is not shadowed by an item of its name, which `set` still stores.
        localStorage.getItem = 'x';
        out.push(typeof localStorage.getItem, localStorage.getItem('getItem'), Object.keys(localStorage).join(' '),
            localStorage instanceof Storage, String(localStorage), sessionStorage.bar);
        localStorage.clear();
        out.push(localStorage.bar, Object.keys(localStorage).length);
        out.join('|')
    "#);
    assert_eq!(got, "1|string|true|3|bar baz foo|{\"bar\":\"b\",\"baz\":\"z\",\"foo\":\"1\"}|false||\
        |function|x|bar baz|true|[object Storage]|||0");
}

#[test]
fn a_frames_storage_has_named_properties_too() {
    let mut page = session("<iframe></iframe>");
    let got = eval(&mut page, r#"
        const w = document.querySelector('iframe').contentWindow;
        w.localStorage.shared = 'yes';
        [w.localStorage.getItem('shared'), localStorage.shared, Object.keys(w.localStorage).join()].join()
    "#);
    assert_eq!(got, "yes,yes,shared");
}

#[test]
fn text_decoder_keeps_its_state_between_streamed_chunks() {
    let mut page = session("");
    let got = eval(&mut page, r#"
        const d = new TextDecoder(), s = {stream: true};
        const bytes = a => new Uint8Array(a);
        // A BOM and a three-byte character split across chunks.
        const out = [d.decode(bytes([0xEF, 0xBB]), s) + d.decode(bytes([0xBF, 0xE2]), s) + d.decode(bytes([0x82]), s) + d.decode(bytes([0xAC]))];
        // The flush ends the stream: the next one strips its own BOM, and a cut-off end is an error.
        out.push(d.decode(bytes([0xEF, 0xBB, 0xBF, 0x41])), d.decode(bytes([0xE2]), s), d.decode() === '�');
        const u = new TextDecoder('utf-16le');
        out.push(u.decode(bytes([0x3D]), s) + u.decode(bytes([0xD8, 0x00]), s) + u.decode(bytes([0xDE])));
        const f = new TextDecoder('utf-8', {fatal: true});
        f.decode(bytes([0xE2]), s);
        try { f.decode(); out.push('ok'); } catch (e) { out.push(e.name); }
        out.push(f.decode(bytes([0x42])));
        out.join()
    "#);
    assert_eq!(got, "\u{20ac},A,,true,\u{1f600},TypeError,B");
}

#[test]
fn text_encoder_encodes_into_as_many_whole_code_points_as_fit() {
    let mut page = session("");
    let got = eval(&mut page, r#"
        const e = new TextEncoder(), room = new Uint8Array(8);
        const r = e.encodeInto('a\u{1F600}€', room.subarray(1, 7));
        const name = v => { try { e.encodeInto('a', v); return 'ok'; } catch (x) { return x.name; } };
        [r.read, r.written, room.join(' '), name(new Int8Array(2)), name(new ArrayBuffer(2))].join()
    "#);
    assert_eq!(got, "3,5,0 97 240 159 152 128 0 0,TypeError,TypeError");
}

#[cfg(feature = "wasm")]
#[test]
fn text_codecs_use_shared_views_without_enabling_cross_agent_sharing() {
    let mut page = session("");
    let got = eval(&mut page, r#"
        const Shared = new WebAssembly.Memory({shared: true, initial: 0, maximum: 0}).buffer.constructor;
        const buffer = new Shared(8), bytes = new Uint8Array(buffer).fill(33);
        const enc = new TextEncoder(), dec = new TextDecoder();
        const r = enc.encodeInto('a€中', bytes.subarray(2, 7));
        const out = [crossOriginIsolated, 'SharedArrayBuffer' in self, r.read, r.written, dec.decode(buffer),
            dec.decode(new Uint16Array(buffer, 2, 2)), dec.decode(new DataView(buffer, 3, 3))];
        const stream = new TextDecoderStream();
        const reader = stream.readable.getReader(), writer = stream.writable.getWriter();
        reader.read().then(chunk => globalThis.decoded = chunk.value);
        writer.write(bytes.subarray(2, 6));
        const name = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        const port = new MessageChannel().port1;
        const growing = new Uint8Array(new Shared(8, {maxByteLength: 16}));
        out.push(name(() => structuredClone(buffer)), name(() => structuredClone(bytes)),
            name(() => port.postMessage(buffer)), name(() => port.postMessage(bytes)),
            name(() => enc.encodeInto('a', growing)), name(() => dec.decode(growing)));
        out.join()
    "#);
    assert_eq!(got, "false,false,2,4,!!a€!!,a€,€,DataCloneError,DataCloneError,DataCloneError,DataCloneError,TypeError,TypeError");
    assert_eq!(eval(&mut page, "decoded"), "a€");
}

#[test]
fn text_decoder_validates_input_before_options_and_copies_after_them() {
    let got = eval(&mut session(""), r#"
        const d = new TextDecoder(), bytes = new Uint8Array([65]);
        const out = [d.decode(bytes, {get stream() { bytes[0] = 66; return false; }})];
        const rab = new ArrayBuffer(4, {maxByteLength: 8});
        try { d.decode(new DataView(rab), {get stream() { throw new RangeError(); }}); }
        catch (e) { out.push(e.name); }
        out.push(d.decode(bytes, {get stream() { bytes.buffer.transfer(); return false; }}), d.decode(bytes));
        out.join()
    "#);
    assert_eq!(got, "B,TypeError,,");
}

#[test]
fn a_press_focuses_a_tabindex_element_but_not_over_an_editing_host() {
    let mut page = session(concat!(
        "<style>body{margin:0} div{width:100px;height:20px} #editor{width:50px}</style>",
        "<div id=tab tabindex=0></div><div id=plain></div>",
        "<div id=wrap tabindex=-1 style='height:auto'><div id=editor contenteditable>text</div></div>",
        "<a id=link href='#'><div id=nested contenteditable>edit</div></a>",
    ));
    let mut focused = |y: f32| {
        for event in [
            WebInputEvent::MouseDown { x: 10.0, y, button: 0, clicks: 1 },
            WebInputEvent::MouseUp { x: 10.0, y, button: 0 },
        ] {
            page.handle_command(PageCommand::Input(event), &mut FixedTextMeasurer);
        }
        eval(&mut page, "document.activeElement.id || document.activeElement.tagName")
    };
    assert_eq!([focused(10.0), focused(30.0), focused(50.0)], ["tab", "BODY", "editor"]);
    assert_eq!(focused(70.0), "nested");
}

#[test]
fn an_events_time_stamp_in_a_frame_starts_at_the_frames_origin() {
    let mut page = session("");
    page.advance_time(std::time::Duration::from_secs(5), false, &mut FixedTextMeasurer);
    let got = eval(&mut page, r#"
        const f = document.body.appendChild(document.createElement('iframe'));
        const w = f.contentWindow;
        [new Event('a').timeStamp >= 5000, new w.Event('b').timeStamp < 1000].join()
    "#);
    assert_eq!(got, "true,true");
}
