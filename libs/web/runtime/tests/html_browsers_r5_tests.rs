#![forbid(unsafe_code)]
use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Runs `script` as an async function on a secure page; it fails by throwing.
fn run(script: &str) {
    let (wake, wakes) = mpsc::channel();
    let config = RuntimeConfig {
        wake: Some(Arc::new(move || {
            let _ = wake.send(());
        })),
        ..RuntimeConfig::default()
    };
    let mut session = PageSession::with_transport(Size::new(480., 320.), config, MockTransport::default());
    let load = PageCommand::LoadHtml { base_url: "https://example.com/".into(), html: "<body></body>".into() };
    session.handle_command(load, &mut FixedTextMeasurer);
    let source = format!("function check(ok, what) {{ if (!ok) throw new Error(what); }}
        (async function(){{ {script} }})().then(()=>console.log('r5-pass'),e=>console.error('r5-fail '+e.name+' '+e.message));");
    let mut events = session.handle_command(PageCommand::EvalJs { id: 1, source }, &mut FixedTextMeasurer);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        for event in events {
            match event {
                RuntimeEvent::Page(PageEvent::Console { message, .. }) if message == "r5-pass" => return,
                RuntimeEvent::Page(PageEvent::Console { level, message }) if level >= 3 => panic!("page script: {message}"),
                RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("eval: {value}"),
                _ => (),
            }
        }
        // Frame work is queued on the session; crypto and port results arrive on a wake.
        let _ = wakes.recv_timeout(Duration::from_millis(5));
        assert!(Instant::now() < deadline, "the script never settled");
        events = session.poll(&mut FixedTextMeasurer);
    }
}

#[test]
fn crypto_keys_survive_structured_clone_and_post_message() {
    run("const key = await crypto.subtle.generateKey({name:'HMAC', hash:'SHA-256'}, true, ['sign']);
        const data = new Uint8Array([1, 2, 3]);
        const sign = async k => new Uint8Array(await crypto.subtle.sign('HMAC', k, data)).join();
        const expected = await sign(key);
        const posted = await new Promise(resolve => {
            const channel = new MessageChannel();
            channel.port2.onmessage = e => resolve(e.data.key);
            channel.port1.postMessage({key});
        });
        for (const copy of [structuredClone(key), posted]) {
            check(copy !== key && copy instanceof CryptoKey, 'a new CryptoKey');
            check(copy.type === 'secret' && copy.extractable && copy.algorithm.hash.name === 'SHA-256' && copy.usages.join() === 'sign', 'slots');
            check(await sign(copy) === expected, 'same material');
        }");
}

#[test]
fn promises_asked_for_in_a_just_inserted_blank_frame_settle() {
    run("const frame = document.createElement('iframe');
        document.body.appendChild(frame);
        const script = frame.contentDocument.createElement('script');
        script.textContent = \"crypto.subtle.digest('SHA-256', new Uint8Array(1)).then(d => parent.postMessage(d.byteLength, '*'))\";
        const answer = new Promise(resolve => onmessage = e => resolve(e.data));
        frame.contentDocument.body.appendChild(script);
        check(await answer === 32, 'digest length');");
}

#[test]
fn window_crypto_is_a_per_window_accessor() {
    run("const own = Object.getOwnPropertyDescriptor(window, 'crypto');
        check(typeof own.get === 'function' && own.set === undefined, 'accessor');
        check(own.get.call(window) === crypto && crypto === window.crypto, 'same object');
        let refused = false;
        try { own.get.call({}); } catch (e) { refused = e instanceof TypeError; }
        check(refused, 'a receiver that is no window');
        const frame = document.createElement('iframe');
        document.body.appendChild(frame);
        const other = frame.contentWindow.crypto;
        check(other !== crypto && other === frame.contentWindow.crypto && own.get.call(frame.contentWindow) === other, 'the frame has its own');
        check(typeof other.subtle.digest === 'function' && other.getRandomValues(new Uint8Array(4)).length === 4, 'usable');");
}

#[test]
fn a_fixed_opener_property_refuses_a_new_value() {
    run("Object.defineProperty(window, 'opener', {configurable: false});
        let threw = false;
        try { window.opener = 'x'; } catch (e) { threw = e instanceof TypeError; }
        check(threw && window.opener === null, 'TypeError');
        const frame = document.createElement('iframe');
        document.body.appendChild(frame);
        check(frame.contentDocument.domain === 'example.com', 'the domain of an about:blank frame');");
}

#[test]
fn a_sandboxed_document_cannot_set_document_domain() {
    run("const frame = document.createElement('iframe');
        frame.setAttribute('sandbox', 'allow-same-origin allow-scripts');
        document.body.appendChild(frame);
        const doc = frame.contentDocument;
        let name = '';
        try { doc.domain = doc.domain; } catch (e) { name = e.name; }
        check(name === 'SecurityError', 'sandboxed: ' + name);
        document.domain = document.domain;");
}
