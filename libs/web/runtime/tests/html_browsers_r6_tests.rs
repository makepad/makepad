#![forbid(unsafe_code)]
use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Runs `script` as an async function on a page that hosts popups; it fails by throwing.
fn run(script: &str) {
    let (wake, wakes) = mpsc::channel();
    let config = RuntimeConfig {
        wake: Some(Arc::new(move || {
            let _ = wake.send(());
        })),
        ..RuntimeConfig::default()
    };
    let mut session = PageSession::with_transport(Size::new(480., 320.), config, MockTransport::default());
    session.set_hosted_popups(true);
    let load = PageCommand::LoadHtml {
        base_url: "https://example.com/".into(),
        html: "<body><div style='height:600px'></div><div id=target style='height:600px'></div></body>".into(),
    };
    session.handle_command(load, &mut FixedTextMeasurer);
    let source = format!("function check(ok, what) {{ if (!ok) throw new Error(what); }}
        const until = async test => {{ while (!test()) await new Promise(r => setTimeout(r, 1)); }};
        (async function(){{ {script} }})().then(()=>console.log('r6-pass'),e=>console.error('r6-fail '+e.name+' '+e.message));");
    let mut events = session.handle_command(PageCommand::EvalJs { id: 1, source }, &mut FixedTextMeasurer);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        for event in events {
            match event {
                RuntimeEvent::Page(PageEvent::Console { message, .. }) if message == "r6-pass" => return,
                RuntimeEvent::Page(PageEvent::Console { level, message }) if level >= 3 => panic!("page script: {message}"),
                RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("eval: {value}"),
                _ => (),
            }
        }
        let _ = wakes.recv_timeout(Duration::from_millis(5));
        assert!(Instant::now() < deadline, "the script never settled");
        events = session.poll(&mut FixedTextMeasurer);
    }
}

#[test]
fn a_frame_loads_after_the_frames_inside_it() {
    run("const seen = [];
        window.note = what => seen.push(what);
        const frame = document.createElement('iframe');
        frame.srcdoc = `<iframe src='data:text/html,x' onload='parent.note(\\\"child\\\")'></iframe>`;
        frame.onload = () => seen.push('parent');
        document.body.appendChild(frame);
        await until(() => seen.includes('parent'));
        check(seen.join() === 'child,parent', 'order ' + seen);
        const emptied = document.createElement('iframe');
        emptied.srcdoc = `<iframe src='data:text/html,y'></iframe><script>setTimeout(() => document.querySelector('iframe').remove())</script>`;
        let loaded = false;
        emptied.onload = () => loaded = true;
        document.body.appendChild(emptied);
        await until(() => loaded);");
}

#[test]
fn a_frame_navigating_its_initial_document_replaces_it() {
    run("const start = history.length;
        const frame = document.body.appendChild(document.createElement('iframe'));
        frame.contentWindow.open('about:blank?two', '_self');
        await until(() => frame.contentWindow.location.search === '?two');
        check(history.length === start, 'replaced, not added');
        check(location.search === '', 'not the opener');");
}

#[test]
fn an_inserted_blank_frame_has_loaded_and_keeps_its_content() {
    run("for (const src of [null, '', 'about:blank', 'about:blank#x']) {
            const frame = document.createElement('iframe');
            if (src !== null) frame.src = src;
            let loads = 0;
            frame.onload = () => loads++;
            document.body.appendChild(frame);
            check(loads === 1, 'load within appendChild, src ' + src + ': ' + loads);
            frame.contentDocument.body.textContent = 'kept';
            await new Promise(r => setTimeout(r, 5));
            check(loads === 1 && frame.contentDocument.body.textContent === 'kept', 'no second document, src ' + src);
        }");
}

#[test]
fn push_state_on_an_initial_document_replaces_it() {
    run("const start = history.length;
        const frame = document.body.appendChild(document.createElement('iframe'));
        frame.contentWindow.history.pushState(1, '');
        check(history.length === start, 'pushState replaces');");
}

#[test]
fn a_fragment_navigation_has_scrolled_and_fired_popstate_on_return() {
    run("const seen = [];
        onpopstate = e => seen.push('popstate:' + e.state);
        onhashchange = () => seen.push('hashchange');
        location.hash = 'target';
        check(seen.join() === 'popstate:null' && scrollY > 500, 'sync: ' + seen + ' ' + scrollY);
        await until(() => seen.length === 2);
        scrollTo(0, 0);
        const link = document.body.appendChild(document.createElement('a'));
        link.href = '#target';
        link.click();
        check(scrollY > 500 && seen.length === 3, 'same fragment: popstate only, ' + seen);
        await new Promise(r => setTimeout(r, 5));
        check(seen.length === 3, 'no hashchange: ' + seen);");
}

#[test]
fn a_script_clicked_link_with_a_target_goes_there() {
    run("const frame = document.createElement('iframe');
        frame.name = 'inner';
        document.body.appendChild(frame);
        const link = document.body.appendChild(document.createElement('a'));
        link.target = 'inner';
        link.href = 'about:blank?linked';
        link.click();
        await until(() => frame.contentWindow.location.search === '?linked');
        check(location.href === 'https://example.com/', 'the page stayed');");
}
