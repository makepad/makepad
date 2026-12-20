//! Media element behaviour: type probes, cue markup, resource selection and the order in
//! which a `MediaSource` is announced.

use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::media::{
    CodecCapability, MediaCodecSupport, MediaDecodeBackend, MediaDecodeError, MediaDecoderSession, VideoHandle,
};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::Arc;
use std::time::Duration;

/// Claims codecs and opens no decoder.
struct Probe;

impl MediaDecodeBackend for Probe {
    fn capabilities(&self) -> MediaCodecSupport {
        MediaCodecSupport { h264: CodecCapability::default(), opus: true, aac: true, ..Default::default() }
    }
    fn create_session(&self, _: VideoHandle, _: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn MediaDecoderSession>, MediaDecodeError> {
        Err(MediaDecodeError::Closed)
    }
}

fn page(html: &str) -> PageSession {
    let config = RuntimeConfig { media_backend: Some(Arc::new(Probe)), ..RuntimeConfig::default() };
    let mut page = PageSession::new(Size::new(320.0, 200.0), config);
    page.handle_command(PageCommand::LoadHtml { base_url: "https://media.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    for _ in 0..8 { page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer); }
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|event| match event {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => { assert!(ok, "{value}"); Some(value) }
        _ => None,
    }).expect("no result")
}

#[test]
fn a_container_that_carries_supported_audio_may_play() {
    let mut page = page("<video></video>");
    assert_eq!(eval(&mut page, "const v = document.querySelector('video'); \
        ['video/webm', 'video/mp4', 'video/ogg'].map(t => v.canPlayType(t)).join()"), "maybe,maybe,");
}

#[test]
fn cue_ruby_text_exists_only_inside_ruby() {
    let mut page = page("");
    assert_eq!(eval(&mut page, "const show = text => { const d = document.createElement('div'); \
        d.appendChild(new VTTCue(0, 1, text).getCueAsHTML()); return d.innerHTML; }; \
        show('<rt>a</rt><ruby>b<rt>c</rt></ruby>')"), "a<ruby>b<rt>c</rt></ruby>");
}

#[test]
fn a_parsed_source_without_src_is_tried_and_fails() {
    let mut page = page("<script>var failed = 0;</script><video><source onerror='failed++'></video>");
    assert_eq!(eval(&mut page, "failed + ' ' + document.querySelector('video').networkState"), "1 3");
}

#[test]
fn source_open_follows_the_elements_load_start() {
    let mut page = page("<audio></audio>");
    eval(&mut page, "var seen = []; const a = document.querySelector('audio'), source = new MediaSource(); \
        a.onloadstart = () => seen.push('loadstart'); source.onsourceopen = () => seen.push('sourceopen'); \
        a.src = URL.createObjectURL(source); 0");
    for _ in 0..4 { page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer); }
    assert_eq!(eval(&mut page, "seen.join()"), "loadstart,sourceopen");
}
