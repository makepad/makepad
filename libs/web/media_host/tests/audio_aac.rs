#![forbid(unsafe_code)]

//! Stereo AAC-LC through the page's decode worker, platform decoder and JS AudioBuffer.

use makepad_video::AudioStreamDecoder;
use makepad_web_media_host::HostMediaBackend;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent, WebAudioPolicy};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const PACKETS: u32 = 3;
const FRAMES: u32 = 1024;
const RATE: u32 = 48_000;
/// When a wait counts as hung. It includes the JIT compiling the page and its decoders on a cold
/// cache, so it says nothing about speed.
const HUNG: Duration = Duration::from_secs(60);

#[path = "../../runtime/tests/media_progressive/fixture.rs"]
mod fixture;
use fixture::{access_unit, atom, words};

fn adts(packet: &[u8]) -> Vec<u8> {
    let len = 7 + packet.len();
    let mut frame = vec![
        0xff, 0xf1, 0x4c, 0x80 | (len >> 11) as u8,
        (len >> 3) as u8, (len << 5) as u8 | 0x1f, 0xfc,
    ];
    frame.extend_from_slice(packet);
    frame.repeat(PACKETS as usize)
}

/// One audio track, with the access units either in a single indexed chunk
/// or in a fragment using the duration and size defaults from trex.
fn mp4(packet: &[u8], fragmented: bool) -> Vec<u8> {
    let size = packet.len() as u32;
    let mut file = atom(b"ftyp", &[b"iso6\0\0\0\0iso6mp41".to_vec()]);
    let mdat = atom(b"mdat", &[packet.repeat(PACKETS as usize)]);
    // ES_Descriptor, DecoderConfigDescriptor and 48 kHz stereo AAC-LC AudioSpecificConfig.
    let esds = atom(b"esds", &[
        words(&[0]), vec![3, 25, 0, 1, 0, 4, 17, 0x40, 0x15], vec![0; 11],
        vec![5, 2, 0x11, 0x90, 6, 1, 2],
    ]);
    let entry = atom(b"mp4a", &[words(&[0, 1, 0, 0, 2 << 16 | 16, 0, RATE << 16]), esds]);
    let mut tables = vec![atom(b"stsd", &[words(&[0, 1]), entry])];
    if fragmented {
        for kind in [b"stts", b"stsc", b"stco"] { tables.push(atom(kind, &[words(&[0, 0])])); }
        tables.push(atom(b"stsz", &[words(&[0, 0, 0])]));
    } else {
        tables.push(atom(b"stts", &[words(&[0, 1, PACKETS, FRAMES])]));
        tables.push(atom(b"stsc", &[words(&[0, 1, 1, PACKETS, 1])]));
        tables.push(atom(b"stsz", &[words(&[0, size, PACKETS])]));
        tables.push(atom(b"stco", &[words(&[0, 1, file.len() as u32 + 8])]));
        file.extend_from_slice(&mdat);
    }
    let dref = atom(b"dref", &[words(&[0, 1]), atom(b"url ", &[words(&[1])])]);
    let minf = atom(b"minf", &[
        atom(b"smhd", &[words(&[0, 0])]), atom(b"dinf", &[dref]), atom(b"stbl", &tables),
    ]);
    let duration = if fragmented { 0 } else { PACKETS * FRAMES };
    let mdhd = atom(b"mdhd", &[words(&[0, 0, 0, RATE, duration, 0x55c4_0000])]);
    let hdlr = atom(b"hdlr", &[words(&[0, 0]), b"soun".to_vec(), vec![0; 13]]);
    let mdia = atom(b"mdia", &[mdhd, hdlr, minf]);
    let matrix = words(&[1 << 16, 0, 0, 0, 1 << 16, 0, 0, 0, 1 << 30]);
    let tkhd = atom(b"tkhd", &[
        words(&[3, 0, 0, 1, 0, duration, 0, 0, 0, 1 << 24]), matrix.clone(), words(&[0, 0]),
    ]);
    let mvhd = atom(b"mvhd", &[
        words(&[0, 0, 0, RATE, duration, 1 << 16, 1 << 24, 0, 0]), matrix, vec![0; 24], words(&[2]),
    ]);
    let mut moov = vec![mvhd, atom(b"trak", &[tkhd, mdia])];
    if fragmented {
        let trex = atom(b"trex", &[words(&[0, 1, 1, FRAMES, size, 0])]);
        moov.push(atom(b"mvex", &[trex]));
    }
    file.extend(atom(b"moov", &moov));
    if fragmented {
        let fragment = |offset| {
            let tfhd = atom(b"tfhd", &[words(&[0x020000, 1])]);
            let tfdt = atom(b"tfdt", &[words(&[0, 0])]);
            let trun = atom(b"trun", &[words(&[1, PACKETS, offset])]);
            atom(b"moof", &[atom(b"mfhd", &[words(&[0, 1])]), atom(b"traf", &[tfhd, tfdt, trun])])
        };
        file.extend(fragment(fragment(0).len() as u32 + 8));
        file.extend(mdat);
    }
    file
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let cmd = PageCommand::EvalJs { id: 1, source: source.into() };
    for event in page.handle_command(cmd, &mut FixedTextMeasurer) {
        if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = event {
            assert!(ok, "JS threw: {value}");
            return value;
        }
    }
    panic!("missing EvalResult");
}

#[test]
fn decode_audio_data_preserves_aac_frames_and_stereo_gain() {
    check_decode(HostMediaBackend::new(), AudioStreamDecoder::decodes_aac());
    // A previous page registering the platform decoder must not grant AAC to this page.
    check_decode(HostMediaBackend::with_capabilities(Default::default(), Default::default()), false);
}

fn check_decode(backend: HostMediaBackend, supported: bool) {
    let (notify, wake) = mpsc::channel();
    let config = RuntimeConfig {
        media_backend: Some(Arc::new(backend)),
        web_audio_policy: WebAudioPolicy::AllowAll,
        wake: Some(Arc::new(move || { let _ = notify.send(()); })),
        ..RuntimeConfig::default()
    };
    let mut page = PageSession::new(Size::new(320.0, 200.0), config);
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://audio.test/".into(), html: "<p>AAC</p>".into(),
    }, &mut FixedTextMeasurer);
    eval(&mut page, r#"
        const ctx = new AudioContext({sampleRate: 48000});
        function decode(input) {
            window.result = 'pending';
            ctx.decodeAudioData(input).then(b => {
                const left = b.getChannelData(0), right = b.getChannelData(1);
                let energy = 0, error = 0;
                for (let i = 0; i < b.length; i++) {
                    const delta = left[i] - 2 * right[i];
                    energy += left[i] * left[i];
                    error += delta * delta;
                }
                result = [b.sampleRate, b.numberOfChannels, b.length,
                    Math.sqrt(energy / b.length) > 0.01, error < energy * 1e-6].join();
            }).catch(e => result = e.name + ' ' + e.message);
            return input.byteLength;
        }
    "#);
    let packet = access_unit();
    for (name, data) in [("ADTS", adts(&packet)), ("M4A", mp4(&packet, false)), ("fMP4", mp4(&packet, true))] {
        let js = format!("decode(new Uint8Array({data:?}).buffer)");
        assert_eq!(eval(&mut page, &js), "0", "{name} input detached");
        let deadline = Instant::now() + Duration::from_secs(5);
        let result = loop {
            page.poll(&mut FixedTextMeasurer);
            let value = eval(&mut page, "result");
            if value != "pending" { break value; }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero() && wake.recv_timeout(left).is_ok(), "{name} decode timed out");
        };
        println!("{name} AAC supported={supported}, result={result}");
        if supported {
            assert_eq!(result, format!("{RATE},2,{},true,true", PACKETS * FRAMES), "{name}");
        } else {
            assert!(result.starts_with("EncodingError ") && result.contains("AAC decoder not available on this platform"),
                "{name} failed to report unavailable AAC: {result}");
        }
    }
    eval(&mut page, "ctx.close()");
}

#[test]
fn progressive_avc_aac_reaches_the_stereo_mixer() {
    use makepad_web_types::media::MediaDecodeBackend;
    use std::fmt::Write;
    let backend = Arc::new(HostMediaBackend::new());
    let caps = backend.capabilities();
    if !caps.aac || !caps.h264.supported {
        assert_eq!(caps.aac, AudioStreamDecoder::decodes_aac());
        assert_eq!(caps.h264.supported, makepad_video::VideoStreamDecoder::decodes(makepad_video::StreamVideoCodec::H264));
        return;
    }
    let (wake, ready) = mpsc::channel();
    let config = RuntimeConfig {
        media_backend: Some(backend.clone()),
        audio_autoplay: makepad_web_types::AudioAutoplayPolicy::Allow,
        wake: Some(Arc::new(move || { let _ = wake.send(()); })),
        ..RuntimeConfig::default()
    };
    let mut page = PageSession::new(Size::new(320., 240.), config);
    let mut html = "<video autoplay src='data:video/mp4,".to_string();
    for byte in fixture::indexed_mp4(3) { write!(html, "%{byte:02x}").unwrap(); }
    html.push_str("'></video><script>window.movie=document.querySelector('video')</script>");
    page.handle_command(PageCommand::LoadHtml { base_url: "https://media.test/".into(), html }, &mut FixedTextMeasurer);
    // The output device pulls at its own rate and wakes no page for it. The page runs when it
    // asked to: on a wake, or when a timer of its own is due.
    let block = Duration::from_secs(1024) / RATE;
    let deadline = Instant::now() + HUNG;
    let mut left = [0.0; 1024];
    let mut right = [0.0; 1024];
    let mut woken = true;
    let mut page_due = None;
    loop {
        if woken {
            page.poll(&mut FixedTextMeasurer);
            assert_eq!(eval(&mut page, "movie.error?.message || 'ok'"), "ok");
            page_due = page.next_wakeup().map(|wait| Instant::now() + wait);
        }
        backend.mixer().render(48_000., 0, &mut left, &mut right);
        let rms = (left.iter().map(|x| x * x).sum::<f32>() / left.len() as f32).sqrt();
        if rms > 0.01 {
            let error: f32 = left.iter().zip(right).map(|(&l, r)| (l - 2. * r).powi(2)).sum();
            assert!(error < 1e-4, "channel order and 2:1 gain");
            assert_eq!(eval(&mut page, "[movie.videoWidth,movie.audioTracks.length,movie.duration].join()"), "64,1,0.128");
            println!("progressive AVC/AAC audio_rms={rms} channels=2 duration=0.128");
            break;
        }
        let next_block = Instant::now() + block;
        let until = page_due.map_or(next_block, |due| next_block.min(due));
        woken = match ready.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(()) => true,
            Err(mpsc::RecvTimeoutError::Timeout) => page_due.is_some_and(|due| due <= Instant::now()),
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the page dropped its wake"),
        };
        assert!(Instant::now() < deadline, "no audible AAC: {}",
            eval(&mut page, "[movie.readyState,movie.error?.message,movie.paused,movie.currentTime].join()"));
    }
}

// Drive the same indexed movie through a deterministic decoder and the production sink.
// These checks also run where the platform lacks an H.264 or AAC decoder.
mod video_surface {
    use super::{fixture, mpsc, Arc, Duration, FixedTextMeasurer, HostMediaBackend, Instant, PageCommand, PageEvent, PageSession, RuntimeConfig, RuntimeEvent, Size, HUNG};
    use makepad_web_media_host::sink::{SinkWakes, SurfaceSink, VideoSurface};
    use makepad_web_runtime::{ResourceOp, VideoSourceHandoff};
    use makepad_web_types::media::*;
    use makepad_web_types::AudioAutoplayPolicy;
    use std::fmt::Write;

    struct Backend;

    impl MediaDecodeBackend for Backend {
        fn capabilities(&self) -> MediaCodecSupport {
            let h264 = CodecCapability { supported: true, max_width: 64, max_height: 64, ..Default::default() };
            MediaCodecSupport { h264, aac: true, ..Default::default() }
        }

        fn create_session(&self, _: VideoHandle, _: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn MediaDecoderSession>, MediaDecodeError> {
            Ok(Box::new(Decoder::default()))
        }
    }

    #[derive(Default)]
    struct Decoder {
        sink: Option<SurfaceSink>,
        sequence: u64,
        target_ns: i64,
    }

    impl MediaDecoderSession for Decoder {
        fn video_surface(&mut self, playback: VideoFrameStamp, clock: SinkClockMode) -> Option<VideoSurfaceHandoff> {
            assert!(self.sink.is_none(), "one source per session");
            let VideoSurface { sink, source, control } = VideoSurface::new(playback, clock, SinkWakes::none());
            self.sink = Some(sink);
            Some(VideoSurfaceHandoff { source: Box::new(source), control: Box::new(control) })
        }

        fn poll_video_frames(&mut self, _: &mut Vec<VideoFrameSurface>) -> Result<(), MediaDecodeError> {
            assert!(self.sink.is_none(), "sink pictures must bypass page polling");
            Ok(())
        }

        fn configure_video(&mut self, _: VideoCodecConfig, _: u32) -> Result<(), MediaDecodeError> { Ok(()) }
        fn configure_audio(&mut self, _: AudioCodecConfig, _: u32) -> Result<(), MediaDecodeError> { Ok(()) }
        fn wants_video_input(&self) -> bool { self.sink.as_ref().unwrap().credit() != 0 }
        fn wants_audio_input(&self) -> bool { true }
        fn push_video(&mut self, pkt: EncodedVideoPacket) -> Result<(), MediaDecodeError> {
            if pkt.pts_ns + pkt.duration_ns <= self.target_ns { return Ok(()); }
            let sink = self.sink.as_mut().unwrap();
            let stamp = VideoFrameStamp { presentation_id: self.sequence, ..sink.playback() };
            self.sequence += 1;
            sink.publish(stamp, Arc::new(VideoFrameSurface {
                frame_id: self.sequence, pts_ns: pkt.pts_ns, duration_ns: pkt.duration_ns,
                width: 64, height: 64, color: VideoColorSpace::BT709, orientation: Default::default(),
                layout: VideoPixelLayout::CpuRgba8, backing: VideoFrameBacking::HostRef(self.sequence), lease: None,
            })).unwrap();
            Ok(())
        }
        fn push_audio(&mut self, _: EncodedAudioPacket) -> Result<(), MediaDecodeError> { Ok(()) }
        fn end_video_input(&mut self) {
            let sink = self.sink.as_mut().unwrap();
            let stamp = sink.playback();
            sink.finish(stamp);
        }
        fn end_audio_input(&mut self) {}
        fn flush(&mut self, generation: u64, target_ns: i64) {
            assert_eq!(self.sink.as_mut().unwrap().playback().seek_gen, generation);
            self.target_ns = target_ns;
        }
        fn set_playback_state(&mut self, _: bool, _: f32, _: bool, _: f64) {}
        fn audio_clock(&self) -> Option<AudioClockSnapshot> { None }
        fn video_eos_reached(&self) -> bool { panic!("end comes from the presenting end") }
        fn close(&mut self) {}
    }

    fn load() -> (PageSession, VideoSourceHandoff) {
        let (page, offer, _) = load_video(Arc::new(Backend), 6);
        (page, offer)
    }

    fn movie(pictures: u32) -> PageCommand {
        let mut html = "<video id='v' src='data:video/mp4,".to_string();
        for byte in fixture::indexed_mp4(pictures) { write!(html, "%{byte:02x}").unwrap(); }
        html.push_str("'></video><script>
            window.v = document.getElementById('v');
            window.shown = [];
            function record(t, m) { shown.push([m.presentedFrames, Math.round(m.mediaTime * 1000), m.width, m.height].join('/')); }
            v.requestVideoFrameCallback(record);
        </script>");
        PageCommand::LoadHtml { base_url: "https://media.test/".into(), html }
    }

    fn load_video(backend: Arc<dyn MediaDecodeBackend>, pictures: u32) -> (PageSession, VideoSourceHandoff, mpsc::Receiver<()>) {
        let (wake, ready) = mpsc::channel();
        let config = RuntimeConfig {
            media_backend: Some(backend), audio_autoplay: AudioAutoplayPolicy::Allow,
            wake: Some(Arc::new(move || { let _ = wake.send(()); })), ..RuntimeConfig::default()
        };
        let mut page = PageSession::new(Size::new(320., 240.), config);
        let mut events = page.handle_command(movie(pictures), &mut FixedTextMeasurer);
        events.extend(page.poll(&mut FixedTextMeasurer));
        let deadline = Instant::now() + HUNG;
        loop {
            let mut frames = events.into_iter().filter_map(|event| match event {
                RuntimeEvent::Resource(ResourceOp::PutVideoFrame { frame, schedule, .. }) => Some((frame, schedule)),
                _ => None,
            });
            if let Some((frame, offer)) = frames.next() {
                assert_eq!((frame.display_size(), frame.pts_ns), ((64, 64), 0));
                assert!(frames.next().is_none());
                assert!(offer.active());
                return (page, offer, ready);
            }
            ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("first picture wake");
            events = page.poll(&mut FixedTextMeasurer);
        }
    }

    fn eval(page: &mut PageSession, source: &str) -> String {
        let mut result = None;
        for event in page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer) {
            match event {
                RuntimeEvent::Resource(ResourceOp::PutVideoFrame { .. }) => panic!("a second source appeared"),
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                    assert!(ok, "JS threw: {value}");
                    result = Some(value);
                }
                _ => {}
            }
        }
        result.unwrap()
    }

    fn present(source: &mut dyn VideoSurfaceSource, now: u64) -> i64 {
        let (stamp, frame) = source.take_due(now, None).expect("a picture is due");
        acknowledge(source, stamp, &frame, now);
        frame.pts_ns
    }

    fn acknowledge(source: &mut dyn VideoSurfaceSource, stamp: VideoFrameStamp, frame: &VideoFrameSurface, now: u64) {
        source.presented(VideoPresentedMeta {
            stamp, presented_host_ns: now, expected_display_host_ns: now + 8_333_333, media_time_ns: frame.pts_ns,
            width: frame.width, height: frame.height, presented_frames: 0, skipped_frames: 0, processing_ns: None, rtp: None,
        });
    }

    struct ClockedBackend {
        host: HostMediaBackend,
        clock: std::sync::OnceLock<Arc<dyn PlaybackClock>>,
    }

    impl MediaDecodeBackend for ClockedBackend {
        fn capabilities(&self) -> MediaCodecSupport { self.host.capabilities() }

        fn create_session(&self, handle: VideoHandle, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn MediaDecoderSession>, MediaDecodeError> {
            let session = self.host.create_session(handle, wake)?;
            assert!(self.clock.set(session.playback_clock().unwrap()).is_ok());
            Ok(session)
        }
    }

    fn wait_pcm(clock: &dyn PlaybackClock, page_wake: &mpsc::Receiver<()>, samples: u32) {
        let deadline = Instant::now() + HUNG;
        while clock.snapshot().buffered_frames < samples {
            page_wake.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("AAC input drained");
        }
    }

    #[test]
    fn platform_avc_and_aac_play_through_a_busy_page_on_display_credit_and_mixer_clock() {
        let backend = Arc::new(ClockedBackend { host: HostMediaBackend::new(), clock: Default::default() });
        let caps = backend.capabilities();
        if !caps.aac || !caps.h264.supported {
            assert_eq!(caps, makepad_web_media_host::probe_capabilities());
            return;
        }
        let (mut page, offer, page_wake) = load_video(backend.clone(), 14);
        let mut source = offer.take().unwrap();
        drop(offer);
        let (wake, ready) = mpsc::sync_channel(1);
        source.set_presenter_wake(Arc::new(move || { let _ = wake.try_send(()); }));
        let now = host_now_ns();
        let (initial, picture) = source.take_due(now, None).unwrap();
        let clock = backend.clock.get().unwrap();
        // A volume change during startup must not let the audio clock get
        // ahead of a display still waiting to accept the first picture.
        eval(&mut page, "v.play(); v.volume = 0.5");
        wait_pcm(&**clock, &page_wake, 14 * 2048);
        let (mut left, mut right) = ([0.0; 2048], [0.0; 2048]);
        backend.host.mixer().render(48_000., host_now_ns(), &mut left, &mut right);
        assert_eq!(clock.snapshot().buffered_frames, 14 * 2048, "preroll stays queued until the display accepts it");
        assert!(left.iter().chain(&right).all(|&sample| sample == 0.0));
        acknowledge(&mut *source, initial, &picture, host_now_ns());
        let first = Arc::downgrade(&picture);
        drop(picture);
        page.poll(&mut FixedTextMeasurer);
        eval(&mut page, "v.volume = 1; v.play(); v.requestVideoFrameCallback(record)");
        // Consume two real AAC packets per image. The test drives output block
        // times, and the production mixer's position paces the display. No page
        // calls or sleeps between startup and the last presentation.
        let deadline = Instant::now() + HUNG;
        let origin = host_now_ns();
        // Packet PTS and sample offsets are independently truncated to nanoseconds.
        let last_sample_ns = 1_000_000_000 / 48_000 + 2;
        for index in 1..=14 {
            let pts = index * 2048 * 1_000_000_000 / 48_000;
            let now = origin + pts as u64;
            backend.host.mixer().render(48_000., now, &mut left, &mut right);
            assert!(left.iter().any(|sample| sample.abs() > 0.01));
            let dac = clock.snapshot();
            assert_eq!(dac.buffered_frames, (14 - index) as u32 * 2048);
            assert!((pts - dac.played_pts_ns).abs() <= last_sample_ns, "last sample at {dac:?}, block ends at {pts}");
            if index == 14 { break; }
            let display = loop {
                if let Some(due) = source.next_due_ns(now, None) { break due; }
                ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("display refill");
            };
            assert!(display - now <= last_sample_ns as u64, "the image follows the last sample by at most one sample period");
            let (stamp, frame) = source.take_due(display, None).expect("picture due on the audio clock");
            assert_eq!((stamp.presentation_id, frame.pts_ns), (index as u64, pts));
            acknowledge(&mut *source, stamp, &frame, display);
        }
        assert!(clock.snapshot().drained_eos);
        assert!(first.upgrade().is_none(), "a page stall must not pin the initial surface");
        assert_eq!(eval(&mut page, "Math.round(v.currentTime * 1000)"), "597");
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "shown.join()"), "1/0/64/64,14/555/64/64");
        assert_eq!(eval(&mut page, "var q=v.getVideoPlaybackQuality(); [q.totalVideoFrames,q.droppedVideoFrames].join()"), "14,0");

        // A playing seek may wait on the UI. Refill the mixer in parallel,
        // without playing before the new picture or extrapolating a stale DAC.
        eval(&mut page, "v.currentTime = 0; v.play()");
        assert_eq!(clock.snapshot().generation, initial.seek_gen + 1);
        wait_pcm(&**clock, &page_wake, 14 * 2048);
        let deadline = Instant::now() + HUNG;
        let (stamp, first) = loop {
            if let Some(first) = source.take_due(host_now_ns(), None) { break first; }
            ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("seek picture");
        };
        assert_eq!((stamp.seek_gen, first.pts_ns), (initial.seek_gen + 1, 0));
        acknowledge(&mut *source, stamp, &first, host_now_ns());
        page.poll(&mut FixedTextMeasurer);
        let later = host_now_ns() + 1_000_000_000;
        let next = loop {
            if let Some(next) = source.next_due_ns(later, None) { break next; }
            ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("seek refill");
        };
        assert_eq!(next, later + 42_666_666);
        assert!(source.take_due(later, None).is_none());
        for index in 1..=13 {
            let now = later + index * 2048 * 1_000_000_000 / 48_000;
            backend.host.mixer().render(48_000., now, &mut left, &mut right);
        }
        assert_eq!(clock.snapshot().buffered_frames, 2048);
        let delay = page.next_wakeup().expect("a timer for the final audio block");
        assert!(!delay.is_zero() && delay <= Duration::from_millis(43), "finish before another timeupdate, got {delay:?}");
        drop(page);
        assert!(source.retired());
    }

    #[test]
    fn a_platform_movie_reopens_its_decoder_on_show_and_follows_hidden_audio() {
        let backend = Arc::new(ClockedBackend { host: HostMediaBackend::new(), clock: Default::default() });
        let caps = backend.capabilities();
        if !caps.aac || !caps.h264.supported {
            assert_eq!(caps, makepad_web_media_host::probe_capabilities());
            return;
        }
        let (mut page, offer, page_wake) = load_video(backend.clone(), 14);
        let mut source = offer.take().unwrap();
        drop(offer);
        let (wake, ready) = mpsc::sync_channel(1);
        source.set_presenter_wake(Arc::new(move || { let _ = wake.try_send(()); }));
        let now = host_now_ns();
        let (first, picture) = source.take_due(now, None).unwrap();
        acknowledge(&mut *source, first, &picture, now);
        let mut id = picture.frame_id;
        drop(picture);
        page.poll(&mut FixedTextMeasurer);
        for _ in 0..2 {
            page.set_visibility(false, &mut FixedTextMeasurer);
            page.poll(&mut FixedTextMeasurer);
            assert!(source.next_due_ns(host_now_ns(), None).is_none());
            page.set_visibility(true, &mut FixedTextMeasurer);
            page.poll(&mut FixedTextMeasurer);
            let deadline = Instant::now() + HUNG;
            let (stamp, frame) = loop {
                if let Some(taken) = source.take_due(host_now_ns(), None) { break taken; }
                ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("resumed platform picture");
            };
            assert_eq!((stamp.seek_gen, frame.pts_ns, frame.display_size()), (first.seek_gen, 0, (64, 64)));
            assert!(frame.frame_id > id, "the current picture comes from a fresh decoder");
            id = frame.frame_id;
            acknowledge(&mut *source, stamp, &frame, host_now_ns());
            page.poll(&mut FixedTextMeasurer);
            assert_eq!(eval(&mut page, "[v.paused,v.currentTime,v.error].join()"), "true,0,");
        }
        // Audio can advance between the last hidden timeupdate and the
        // visibility event. Resume at the sample already heard by the DAC.
        page.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
        eval(&mut page, "var atShow = -1; document.addEventListener('visibilitychange', () => {
            if (!document.hidden) atShow = Math.round(v.currentTime * 1000);
        }); v.play()");
        let clock = backend.clock.get().unwrap();
        wait_pcm(&**clock, &page_wake, 14 * 2048);
        page.set_visibility(false, &mut FixedTextMeasurer);
        page.poll(&mut FixedTextMeasurer);
        assert!(source.next_due_ns(host_now_ns(), None).is_none());
        let (mut left, mut right) = ([0.0; 2048], [0.0; 2048]);
        for _ in 0..4 {
            backend.host.mixer().render(48_000., host_now_ns(), &mut left, &mut right);
            assert!(left.iter().any(|sample| sample.abs() > 0.01));
        }
        assert_eq!(clock.snapshot().buffered_frames, 10 * 2048);
        page.set_visibility(true, &mut FixedTextMeasurer);
        page.poll(&mut FixedTextMeasurer);
        let deadline = Instant::now() + HUNG;
        let (stamp, frame) = loop {
            if let Some(taken) = source.preview() { break taken; }
            ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("resumed video at the DAC");
        };
        assert_eq!(stamp.seek_gen, first.seek_gen);
        assert_eq!((eval(&mut page, "atShow").as_str(), frame.pts_ns), ("171", 128_000_000));
        assert_eq!(clock.snapshot().buffered_frames, 10 * 2048);
        drop(page);
        assert!(source.retired());
    }

    #[test]
    fn the_display_drives_playback_and_callbacks_observe_only_accepted_pictures() {
        let (mut page, offer) = load();
        assert_eq!(eval(&mut page, "[shown.length,v.getVideoPlaybackQuality().totalVideoFrames].join()"), "0,0");
        let now = host_now_ns();
        let mut source = offer.take_at(now, now + 8_333_333).unwrap();
        assert!(offer.take().is_none());
        drop(offer);
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "shown.join()"), "1/0/64/64");
        assert!(source.next_due_ns(now, None).is_none(), "held while paused");
        eval(&mut page, "v.requestVideoFrameCallback(record); v.playbackRate = 2; v.play()");
        page.poll(&mut FixedTextMeasurer);
        assert!(!page.has_pending_raf(), "a requested callback waits for a presentation wake");
        let due = source.next_due_ns(now, None).unwrap();
        assert!(source.take_due(due - 1, None).is_none());
        assert_eq!(present(&mut *source, due), 42_666_666);
        let next = source.next_due_ns(due, None).unwrap();
        assert_eq!(next - due, 21_333_334, "the display follows the requested playback rate");
        assert_eq!(present(&mut *source, next), 85_333_333);
        // No intervening page step. The new registration must wait for another accepted picture.
        assert_eq!(eval(&mut page, r#"
            const before = v.currentTime;
            v.requestVideoFrameCallback(record);
            [Math.round(before * 1000), before === v.currentTime].join()
        "#), "85,true");
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "shown.join()"), "1/0/64/64,3/85/64/64");
        assert_eq!(present(&mut *source, next + 200_000_000), 213_333_333);
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "shown.join()"), "1/0/64/64,3/85/64/64,4/213/64/64");
        // The last picture starts before the audio track ends. Advance the page's
        // clock too; the synthetic display timestamps above never move that clock.
        page.advance_time(std::time::Duration::from_millis(256), false, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "var q=v.getVideoPlaybackQuality(); [q.totalVideoFrames,q.droppedVideoFrames,v.ended].join()"), "6,2,true");
    }

    #[test]
    fn looping_reuses_the_source_and_resets_the_clock_and_decoder_together() {
        let (mut page, offer) = load();
        let mut now = host_now_ns();
        let mut source = offer.take().unwrap();
        drop(offer);
        let (initial, picture) = source.take_due(now, None).unwrap();
        acknowledge(&mut *source, initial, &picture, now);
        page.poll(&mut FixedTextMeasurer);
        eval(&mut page, "var ends=0; v.onended=()=>ends++; v.loop = true; v.play()");
        for lap in 1..=3 {
            for frame in 1..6 {
                now = source.next_due_ns(now, None).unwrap();
                assert_eq!(present(&mut *source, now), frame * 2048 * 1_000_000_000 / 48_000);
            }
            page.advance_time(Duration::from_millis(256), false, &mut FixedTextMeasurer);
            page.poll(&mut FixedTextMeasurer);
            assert_eq!(eval(&mut page, "v.requestVideoFrameCallback(record); [v.paused,v.ended,v.seeking,ends].join()"), "false,false,true,0");
            now = host_now_ns();
            let (stamp, first) = source.take_due(now, None).expect("loop preroll");
            assert_eq!((stamp.seek_gen, first.pts_ns), (initial.seek_gen + lap, 0));
            acknowledge(&mut *source, stamp, &first, now);
            page.poll(&mut FixedTextMeasurer);
            assert_eq!(eval(&mut page, "[v.seeking,v.currentTime,shown[shown.length-1]].join()"), format!("false,0,{}/0/64/64", lap * 6 + 1));
        }
        assert_eq!(eval(&mut page, "var q=v.getVideoPlaybackQuality(); [q.totalVideoFrames,q.droppedVideoFrames].join()"), "19,0");
        drop(page);
        assert!(source.retired());
    }

    #[test]
    fn hiding_revokes_pending_presentations_and_showing_resumes_at_the_running_clock() {
        let (mut page, offer) = load();
        let now = host_now_ns();
        let mut source = offer.take_at(now, now).unwrap();
        drop(offer);
        // Put the page clock under test control before play() anchors it.
        page.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
        eval(&mut page, "v.requestVideoFrameCallback(record); v.play()");
        let due = source.next_due_ns(now, None).unwrap();
        let (old, pending) = source.take_due(due, None).unwrap();
        let lease = Arc::downgrade(&pending);
        page.set_visibility(false, &mut FixedTextMeasurer);
        page.poll(&mut FixedTextMeasurer);
        acknowledge(&mut *source, old, &pending, due);
        drop(pending);
        assert!(lease.upgrade().is_none());
        assert!(source.take_due(due + 1_000_000_000, None).is_none());
        page.advance_time(Duration::from_millis(100), false, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "[document.hidden,v.currentTime,shown].join()"), "true,0.1,1/0/64/64");
        let resume = host_now_ns();
        page.set_visibility(true, &mut FixedTextMeasurer);
        page.poll(&mut FixedTextMeasurer);
        let (stamp, frame) = source.take_due(resume, None).expect("resumed picture");
        assert_eq!((stamp.seek_gen, frame.pts_ns), (old.seek_gen, 85_333_333));
        acknowledge(&mut *source, stamp, &frame, resume);
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "[document.hidden,v.paused,shown].join()"), "false,false,1/0/64/64,2/85/64/64");
        page.set_visibility(false, &mut FixedTextMeasurer);
        eval(&mut page, "v.removeAttribute('src'); v.load()");
        assert!(source.retired());
        let lease = Arc::downgrade(&frame);
        drop(frame);
        drop(source);
        assert!(lease.upgrade().is_none());
    }

    #[test]
    fn hiding_a_paused_site_republishes_its_idle_schedule_without_drawing() {
        use makepad_web_runtime::{BrowserServicesHandle, SiteCommand, SiteEvent, SiteKey, SiteQuery, SiteTransport, SiteTransportConfig, ThreadSiteTransport};
        let (wake, ready) = mpsc::sync_channel(1);
        let site = ThreadSiteTransport::spawn(SiteTransportConfig {
            site_key: SiteKey::from_url("https://media.test/"),
            services: BrowserServicesHandle::from_config(RuntimeConfig {
                media_backend: Some(Arc::new(Backend)), ..Default::default()
            }),
            ui_wake: Some(Arc::new(move || { let _ = wake.try_send(()); })),
            ..Default::default()
        }, Box::new(FixedTextMeasurer)).unwrap();
        site.send(SiteCommand::OpenTab {
            tab_id: 1, url: "about:blank".into(), viewport: Size::new(320., 240.), dpi: 1., dark: false, network_tools_open: false,
        }).unwrap();
        site.send(SiteCommand::Page { tab_id: 1, cmd: movie(6) }).unwrap();
        let deadline = Instant::now() + HUNG;
        let mut source = 'offer: loop {
            while let Some(event) = site.try_recv() {
                if let SiteEvent::Resources { ops, .. } = event {
                    for op in ops {
                        if let ResourceOp::PutVideoFrame { schedule, .. } = op { break 'offer schedule.take().unwrap(); }
                    }
                }
            }
            ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("video resource");
        };
        let now = host_now_ns();
        let (stamp, picture) = source.take_due(now, None).unwrap();
        let shown = Arc::downgrade(&picture);
        acknowledge(&mut *source, stamp, &picture, now);
        drop(picture);
        let settle = || { site.query_sync(1, SiteQuery::A11yPageState, HUNG).unwrap(); };
        site.send(SiteCommand::RenderOpportunity { tab_id: 1, cycle_id: 1, vsync_ns: now }).unwrap();
        settle();
        let mut idle = false;
        while let Some(event) = site.try_recv() {
            if let SiteEvent::NeedsRender { has_raf, next_wakeup_ms, .. } = event { idle = !has_raf && next_wakeup_ms.is_none(); }
        }
        assert!(idle && shown.upgrade().is_some(), "already paused before the tab is hidden");
        site.send(SiteCommand::SetVisible { tab_id: 1, visible: false }).unwrap();
        settle();
        let mut notices = 0;
        while let Some(event) = site.try_recv() {
            match event {
                SiteEvent::NeedsRender { has_raf, next_wakeup_ms, .. } => {
                    assert_eq!((has_raf, next_wakeup_ms), (false, None));
                    assert!(source.next_due_ns(now, None).is_none());
                    notices += 1;
                }
                SiteEvent::Frame(_) => panic!("a hidden video requested a frame"),
                _ => {}
            }
        }
        assert_eq!(notices, 1);
        assert!(shown.upgrade().is_none(), "the display discarded its old epoch");
        site.send(SiteCommand::SetVisible { tab_id: 1, visible: true }).unwrap();
        settle();
        assert_eq!(present(&mut *source, host_now_ns()), 0);
    }

    #[test]
    fn a_paused_seek_while_hidden_replaces_the_old_picture_on_show() {
        let (mut page, offer) = load();
        let now = host_now_ns();
        let mut source = offer.take_at(now, now).unwrap();
        page.poll(&mut FixedTextMeasurer);
        page.set_visibility(false, &mut FixedTextMeasurer);
        eval(&mut page, "v.requestVideoFrameCallback(record); v.currentTime = 0.1");
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "[v.paused,v.seeking,shown].join()"), "true,false,1/0/64/64");
        assert!(source.take_due(now, None).is_none());
        page.set_visibility(true, &mut FixedTextMeasurer);
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(present(&mut *source, now), 85_333_333);
        assert!(source.next_due_ns(now + 1_000_000_000, None).is_none());
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "[v.paused,v.currentTime,shown].join()"), "true,0.1,1/0/64/64,2/85/64/64");
    }

    #[test]
    fn a_page_presenter_can_leave_the_offer_untouched_and_still_show_seeks() {
        let (mut page, offer, ready) = load_video(Arc::new(Backend), 6);
        let last = offer.clone();
        drop(offer);
        ready.try_iter().for_each(drop);
        assert_eq!(eval(&mut page, "shown.length"), "0");
        drop(last);
        ready.try_recv().expect("the last unused event wakes a sleeping software presenter");
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "shown.join()"), "1/0/64/64");
        let cmd = PageCommand::EvalJs { id: 2, source: "v.requestVideoFrameCallback(record); v.currentTime = 0.1".into() };
        let frames: Vec<_> = page.handle_command(cmd, &mut FixedTextMeasurer).into_iter().filter_map(|event| match event {
            RuntimeEvent::Resource(ResourceOp::PutVideoFrame { frame, schedule, .. }) => Some((frame.pts_ns, schedule.active())),
            _ => None,
        }).collect();
        assert_eq!(frames, [(85_333_333, false)]);
        assert_eq!(eval(&mut page, "[v.seeking,v.currentTime,shown].join()"), "false,0.1,1/0/64/64,2/85/64/64");
    }

    #[test]
    fn entering_picture_in_picture_borrows_the_picture_already_on_display() {
        let (mut page, offer) = load();
        let now = host_now_ns();
        let mut source = offer.take_at(now, now).unwrap();
        drop(offer);
        page.poll(&mut FixedTextMeasurer);
        eval(&mut page, "v.play()");
        let due = source.next_due_ns(now, None).unwrap();
        assert_eq!(present(&mut *source, due), 42_666_666);
        page.poll(&mut FixedTextMeasurer);
        assert!(page.picture_in_picture_frame().is_none());
        page.set_picture_in_picture_enabled(true);
        page.handle_command(PageCommand::Input(makepad_web_types::WebInputEvent::KeyDown {
            key: "a".into(), code: "KeyA".into(), shift: false, ctrl: false, alt: false, meta: false,
        }), &mut FixedTextMeasurer);
        eval(&mut page, "v.requestPictureInPicture()");
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(page.picture_in_picture_frame().unwrap().pts_ns, 42_666_666);
        page.set_visibility(false, &mut FixedTextMeasurer);
        let next = source.next_due_ns(due, None).unwrap();
        assert_eq!(present(&mut *source, next), 85_333_333);
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(page.picture_in_picture_frame().unwrap().pts_ns, 85_333_333);
        assert_eq!(eval(&mut page, "document.hidden"), "true");
        eval(&mut page, "document.exitPictureInPicture()");
        assert!(page.picture_in_picture_frame().is_none());
    }

    #[test]
    fn permanent_import_failure_retires_the_source_and_rejects_play() {
        let (mut page, offer) = load();
        let mut source = offer.take().unwrap();
        eval(&mut page, "var failed=false; v.play().catch(()=>failed=true)");
        let (stamp, _) = source.take_due(host_now_ns(), None).expect("a retry after pressure");
        source.rejected(stamp);
        page.poll(&mut FixedTextMeasurer);
        assert!(source.retired());
        assert_eq!(eval(&mut page, "[v.paused,v.error.code,failed,shown.length].join()"), "true,3,true,0");
        assert_eq!(eval(&mut page, "var q=v.getVideoPlaybackQuality(); [q.totalVideoFrames,q.droppedVideoFrames,q.corruptedVideoFrames].join()"), "1,1,1");
        assert!(!page.has_pending_raf());
    }

    #[test]
    fn an_unaccepted_preview_retries_and_a_paused_seek_keeps_the_same_source() {
        let (mut page, offer) = load();
        let mut source = offer.take().unwrap();
        drop(offer);
        assert_eq!(eval(&mut page, "shown.length"), "0");
        assert_eq!(present(&mut *source, host_now_ns()), 0);
        page.poll(&mut FixedTextMeasurer);
        eval(&mut page, "v.requestVideoFrameCallback(record); v.currentTime = 0.1");
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "[v.paused,v.seeking,shown].join()"), "true,true,1/0/64/64");
        assert_eq!(present(&mut *source, host_now_ns()), 85_333_333);
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "[v.seeking,v.currentTime,shown].join()"), "false,0.1,1/0/64/64,2/85/64/64");
        eval(&mut page, "v.removeAttribute('src'); v.load()");
        assert!(source.retired());
    }
}
