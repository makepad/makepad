#![forbid(unsafe_code)]
//! SourceBuffer operations through the same page event loop as an MSE player.

use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::media::{MediaCodecSupport, MediaDecodeBackend, MediaDecodeError, MediaDecoderSession, VideoHandle};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::Arc;

struct Audio;

impl MediaDecodeBackend for Audio {
    fn capabilities(&self) -> MediaCodecSupport {
        MediaCodecSupport { aac: true, ..Default::default() }
    }

    fn create_session(&self, _: VideoHandle, _: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn MediaDecoderSession>, MediaDecodeError> {
        Err(MediaDecodeError::Closed)
    }
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    for event in page.handle_command(command, &mut FixedTextMeasurer) {
        if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = event {
            assert!(ok, "{value} while evaluating {source}");
            return value;
        }
    }
    panic!("Missing evaluation result");
}

fn open_source() -> PageSession {
    let config = RuntimeConfig { media_backend: Some(Arc::new(Audio)), max_audio_buffer_bytes: 32, ..Default::default() };
    let mut page = PageSession::new(Size::new(320., 200.), config);
    page.handle_command(PageCommand::LoadHtml { base_url: "https://media.test/".into(), html: "<audio></audio>".into() }, &mut FixedTextMeasurer);
    eval(&mut page, r#"
        var element = document.querySelector('audio'), ms = new MediaSource(), sb, log = [];
        function failure(f) { try { f(); return 'ok' } catch (e) { return e.name } }
        ms.onsourceopen = () => { log.push('open'); if (!sb) sb = ms.addSourceBuffer('audio/aac') };
        element.src = URL.createObjectURL(ms);
    "#);
    for _ in 0..2 { page.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut page, "sb.mode"), "sequence");
    page
}

#[test]
fn append_queues_readiness_before_completion_and_snapshots_the_view() {
    let mut page = open_source();
    assert_eq!(eval(&mut page, r#"
        for (const name of ['loadedmetadata', 'loadeddata']) element.addEventListener(name, () => log.push(name));
        for (const name of ['updatestart', 'update', 'updateend']) sb.addEventListener(name, () => log.push(name + sb.updating));
        const bytes = new Uint8Array([0, 0xff, 0xf1, 0x4c, 0x80, 1, 0x3f, 0xfc, 0xaa, 0xbb, 0]);
        sb.appendBuffer(new DataView(bytes.buffer, 1, 9));
        bytes.fill(0);
        sb.updating
    "#), "true");
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "log.join()"), "open,updatestarttrue,loadedmetadata,loadeddata,updatefalse,updateendfalse");
    assert_eq!(eval(&mut page, "sb.buffered.end(0) === sb.timestampOffset && sb.timestampOffset > 0"), "true");
}

#[test]
fn each_element_becomes_ready_between_its_own_track_activation_and_update() {
    let mut page = open_source();
    eval(&mut page, r#"
        const second = document.createElement('audio'), other = new MediaSource();
        let next;
        other.onsourceopen = () => { next = other.addSourceBuffer('audio/aac') };
        second.src = URL.createObjectURL(other);
    "#);
    for _ in 0..2 { page.poll(&mut FixedTextMeasurer); }
    eval(&mut page, r#"
        const order = [];
        for (const [id, audio, source, buffer] of [[1, element, ms, sb], [2, second, other, next]]) {
            source.activeSourceBuffers.onaddsourcebuffer = () => order.push(id + 'active');
            audio.addEventListener('loadedmetadata', () => order.push(id + 'meta'));
            audio.addEventListener('loadeddata', () => order.push(id + 'data'));
            buffer.onupdate = () => order.push(id + 'update');
            buffer.appendBuffer(new Uint8Array([0xff, 0xf1, 0x4c, 0x80, 1, 0x3f, 0xfc, 0xaa, 0xbb]));
        }
    "#);
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "order.join()"), "1active,1meta,1data,1update,2active,2meta,2data,2update");
}

#[test]
fn prepare_append_validates_input_before_reopening_and_quota_afterwards() {
    let mut page = open_source();
    assert_eq!(eval(&mut page, r#"
        ms.endOfStream();
        const bytes = new ArrayBuffer(4, {maxByteLength: 8});
        [failure(() => sb.appendBuffer(bytes)), failure(() => sb.appendBuffer(new Uint8Array(bytes))),
         failure(() => sb.appendBuffer(new DataView(bytes))), ms.readyState,
         failure(() => sb.appendBuffer(new Uint8Array(33))), ms.readyState, sb.updating].join()
    "#), "TypeError,TypeError,TypeError,ended,QuotaExceededError,open,false");
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "log.join()"), "open,open");
}

#[test]
fn live_seekable_range_requires_unbounded_duration_and_numeric_conversions_precede_state_checks() {
    let mut page = open_source();
    assert_eq!(eval(&mut page, r#"
        ms.setLiveSeekableRange(4, 6);
        const got = [element.seekable.length];
        ms.duration = Infinity;
        got.push(element.seekable.start(0), element.seekable.end(0));
        sb.appendBuffer(new Uint8Array());
        got.push(failure(() => sb.remove(NaN, 1)), failure(() => { sb.appendWindowStart = Infinity }),
                 failure(() => sb.remove(0, 1)));
        sb.abort();
        ms.endOfStream();
        got.push(failure(() => ms.setLiveSeekableRange(-1, 0)), failure(() => ms.setLiveSeekableRange(0, NaN)));
        got.join()
    "#), "0,4,6,TypeError,TypeError,InvalidStateError,InvalidStateError,TypeError");
}

#[test]
fn managed_source_uses_its_own_controller_even_through_the_base_method() {
    let mut page = open_source();
    assert_eq!(eval(&mut page, r#"
        const names = ['ManagedMediaSource', 'ManagedSourceBuffer', 'BufferedChangeEvent'];
        const globals = names.every(name => {
            const d = Object.getOwnPropertyDescriptor(self, name);
            return typeof d.value === 'function' && d.writable && d.configurable && !d.enumerable;
        });
        const managed = new ManagedMediaSource(), events = [];
        managed.onstartstreaming = () => events.push(managed.streaming);
        managed.onsourceopen = () => {
            const b = MediaSource.prototype.addSourceBuffer.call(managed, 'audio/aac');
            events.push(b instanceof ManagedSourceBuffer);
            b.onbufferedchange = e => events.push(e instanceof BufferedChangeEvent, e.isTrusted,
                e.addedRanges === e.addedRanges, e.addedRanges.length, e.removedRanges.length);
            b.appendBuffer(new Uint8Array([0xff, 0xf1, 0x4c, 0x80, 1, 0x3f, 0xfc, 0xaa, 0xbb]));
        };
        element.src = URL.createObjectURL(managed);
        [globals, managed.streaming, new BufferedChangeEvent('empty').addedRanges.length,
         failure(() => new BufferedChangeEvent('bad', {removedRanges: []}))].join()
    "#), "true,false,0,TypeError");
    for _ in 0..3 { page.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut page, "events.join()"), "true,true,true,true,true,1,0");
    eval(&mut page, r#"
        const buffer = managed.sourceBuffers[0], changes = [];
        buffer.onbufferedchange = e => changes.push(e);
        buffer.timestampOffset = 1;
        buffer.appendBuffer(new Uint8Array([0xff, 0xf1, 0x4c, 0x80, 1, 0x3f, 0xfc, 0xaa, 0xbb]));
    "#);
    page.poll(&mut FixedTextMeasurer);
    eval(&mut page, "buffer.remove(0, Infinity)");
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, r#"
        [changes.length, changes[0].addedRanges.length, changes[0].addedRanges.start(0),
         changes[0].removedRanges.length, changes[1].addedRanges.length, changes[1].removedRanges.length,
         changes[1].removedRanges.start(1), buffer.buffered.length].join()
    "#), "2,1,1,0,0,2,1,0");
}
