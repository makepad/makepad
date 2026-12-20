#![forbid(unsafe_code)]
#![cfg(feature = "rtc")]

use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

fn eval(url: &str, source: &str) -> String {
    let mut page = PageSession::with_transport(Size::new(320., 200.), RuntimeConfig::default(), makepad_web_net::MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: url.into(), html: "<body>".into() }, &mut FixedTextMeasurer);
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => { assert!(ok, "JS failed {value}"); Some(value) }
        _ => None,
    }).expect("EvalResult")
}

#[test]
fn w4b_recorder_support_and_permission_checks() {
    assert_eq!(eval("http://insecure.test/", "typeof MediaRecorder + '/' + typeof SpeechRecognition"), "undefined/undefined");
    assert_eq!(eval("https://audio.test/", r#"
        let stream = new MediaStream(), r = new MediaRecorder(stream), names = [];
        if (new MediaRecorder(stream, {mimeType:'Audio/Ogg; codecs="opus"'}).mimeType !== 'audio/ogg;codecs=opus')
            throw Error('Opus container');
        for (let fn of [() => r.start(), () => r.pause(), () => r.requestData(), () => new SpeechRecognition().start()]) {
            try { fn(); names.push('allowed') } catch(e) { names.push(e.name) }
        }
        let support = ['audio/webm;codecs=opus', 'audio/ogg;codecs=opus', 'video/webm;codecs=vp9,opus', 'video/mp4'].map(x => MediaRecorder.isTypeSupported(x));
        let blob = new Blob(['ok']), event = new BlobEvent('dataavailable', {data:blob, timecode:4});
        [r.stream === stream, r.state, event.data === blob, event.timecode, support.join('/'), names.join('/')].join(',')
    "#), "true,inactive,true,4,true/true/false/false,NotSupportedError/InvalidStateError/InvalidStateError/NotAllowedError");
}
