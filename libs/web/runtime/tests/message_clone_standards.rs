#![forbid(unsafe_code)]
//! HTML structured data and web messaging, with only inline documents and an empty transport.
use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn page(html: &str) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(320., 240.), RuntimeConfig::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://messages.example/".into(), html: html.into(),
    }, &mut FixedTextMeasurer);
    page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "script threw {value}\n{source}");
            Some(value)
        }
        _ => None,
    }).expect("EvalResult")
}

#[test]
fn message_channel_and_port_idl_receivers() {
    let mut page = page("<iframe></iframe>");
    assert_eq!(eval(&mut page, r#"
        const channel = new MessageChannel();
        const get = (o,k) => Object.getOwnPropertyDescriptor(o,k).get;
        const port = get(MessageChannel.prototype, 'port1');
        const child = new frames[0].MessageChannel();
        const bad = f => { try { f(); return false } catch (e) { return e instanceof TypeError } };
        const target = new EventTarget();
        const on = Object.getOwnPropertyDescriptor(MessagePort.prototype, 'onmessage');
        [port.call(channel) === channel.port1, port.call(child) === child.port1,
         !Object.hasOwn(channel,'port1'), channel.port1 !== channel.port2,
         Object.prototype.toString.call(channel), Object.prototype.toString.call(channel.port2),
         bad(() => port.call({})), bad(() => channel.port1.postMessage()),
         bad(() => on.set.call(target, () => {})), target.onmessage === null,
         bad(() => on.get.call(target)), bad(() => get(MessagePort.prototype,'onmessageerror').call(target)),
         bad(() => MessagePort.prototype.postMessage.call(target, 1))].join()
    "#), "true,true,true,true,[object MessageChannel],[object MessagePort],true,true,true,true,true,true,true");
}

#[test]
fn message_event_ports_are_a_frozen_snapshot_of_branded_ports() {
    let mut page = page("");
    assert_eq!(eval(&mut page, r#"
        const ch = new MessageChannel(), ports = [ch.port1], log = [];
        const e = new MessageEvent('message', {
            get origin(){ log.push('origin'); return location.origin },
            get lastEventId(){ log.push('id'); return 'id' },
            get source(){ log.push('source'); ports.pop(); return ch.port2 },
            get ports(){ log.push('ports'); return ports }
        });
        const invalid = function*(){
            try { yield new EventTarget(); log.push('unreachable') }
            finally { log.push('closed') }
        };
        try { new MessageEvent('message', {ports:invalid()}) }
        catch(err) { log.push(err.name) }
        [e.ports[0] === ch.port1, e.source === ch.port2, Object.isFrozen(e.ports),
         Object.isFrozen(new MessageEvent('message').ports), log.join('-')].join()
    "#), "true,true,true,true,id-origin-ports-source-closed-TypeError");
}

#[test]
fn validate_receivers_and_target_origin_before_transfer() {
    let mut page = page("");
    assert_eq!(eval(&mut page, r#"
        const b = new ArrayBuffer(4), log = [];
        const options = {get transfer(){ log.push("transfer"); return [b] },
                         get targetOrigin(){ log.push("origin"); return "invalid" }};
        const data = {get x(){ log.push("data"); return b }};
        function error(f) { try { f(); return "ok" } catch(e) { return e.name } }
        const port = new MessageChannel().port1;
        [error(() => structuredClone.call({}, data, options)),
         error(() => postMessage.apply({}, [data, options])),
         error(() => postMessage(data, options)), b.byteLength, log.join('-'),
         error(() => structuredClone(data, 4)), error(() => structuredClone(data, {transfer:null})),
         error(() => port.postMessage(data, {transfer:null})),
         error(() => port.postMessage(data, [b, null])), b.byteLength,
         error(() => port.postMessage(data, [b, b])), b.byteLength,
         error(() => structuredClone(new MessageChannel()))].join()
    "#), "TypeError,TypeError,SyntaxError,4,transfer-origin,TypeError,TypeError,TypeError,TypeError,4,DataCloneError,4,DataCloneError");
}

#[test]
fn port_and_clone_preserve_internal_slots_and_shared_references() {
    let mut page = page("");
    assert_eq!(eval(&mut page, r#"
        const channel = new MessageChannel(), moved = new MessageChannel();
        const re = /a\/b/gi;
        re.lastIndex = 5;
        const fail = () => { throw Error('author getter ran') };
        Object.defineProperties(re, {source:{get:fail}, flags:{get:fail}});
        Object.defineProperty(RegExp.prototype, 'constructor', {get:fail});
        const data = {re, date:new Date(17), buf:new ArrayBuffer(8), map:new Map(), set:new Set(),
                      text:'a\ud800\ufffd\udfff', str:Object('\udc00'), n:Object(-123456789012345678901234n)};
        data.ints = [0n, 255n, -256n, 1n << 32n, -(1n << 521n)];
        data.view = new Uint8Array(data.buf, 2, 4);
        data.view[1] = 9;
        data.map.set(data, data.set);
        data.set.add(data);
        const check = c => c !== data && c.re.source === 'a\\/b' && c.re.flags === 'gi' && c.re.lastIndex === 0 &&
            c.ints.every((v, i) => v === data.ints[i]) &&
            c.date.getTime() === 17 && c.map.get(c) === c.set && c.set.has(c) &&
            c.view.buffer === c.buf && c.view.byteOffset === 2 && c.view[1] === 9 &&
            c.text === data.text && c.str.valueOf() === '\udc00' && c.n.valueOf() === data.n.valueOf();
        const direct = check(structuredClone(data)), wire = check(structuredClone(data, {transfer:[]}));
        window.got = '';
        channel.port1.onmessage = e => {
            got = [check(e.data), e.origin === '', e.source === null, Object.isFrozen(e.ports),
                   e.ports.length, e.ports[0] === e.data.port, e.target === channel.port1].join();
        };
        data.port = moved.port2;
        let reads = 0;
        channel.port2.postMessage(data, {get [Symbol.iterator]() {
            ++reads;
            return function*(){ yield data.buf; yield moved.port2 };
        }});
        [direct, wire, reads, data.buf.byteLength].join()
    "#), "true,true,1,0");
    page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "got"), "true,true,true,true,1,true,true");
}

#[test]
fn cross_origin_window_message_uses_receiver_realm_and_sender_origin() {
    let mut page = page(r#"<iframe sandbox="allow-scripts" srcdoc="<script>
        onmessage = e => parent.postMessage([e.origin, e.source === parent, e.ports.length,
            e.data.list instanceof Array, e.data.date instanceof Date, e.data.date.getTime()], '*')
    </script>"></iframe>"#);
    assert_eq!(eval(&mut page, r#"
        const frame = document.querySelector('iframe');
        const child = frame.contentWindow;
        window.messages = [];
        onmessage = e => messages.push([e.origin, e.source === child, e.data instanceof Array, ...e.data].join());
        child.postMessage({list:[], date:new Date(1)}, '/');
        child.postMessage({list:[], date:new Date(42)}, {targetOrigin:'*'});
        frame.contentDocument === null
    "#), "true");
    page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "messages.join('|')"), "null,true,true,https://messages.example,true,0,true,true,42");
}
