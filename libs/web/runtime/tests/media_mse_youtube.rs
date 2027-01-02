//! End-to-end MSE, HTMLMediaElement, A/V sync, NV12 video paint, EME clean rejection,
//! and YouTube player platform API tests (Slices 3 & 4).

#![forbid(unsafe_code)]

use makepad_web_paint::software::{rasterize_display_list, SoftwareResources};
use makepad_web_runtime::{PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::media::{
    host_ns_at, AudioClockSnapshot, AudioCodecConfig, AudioCodecKind, CodecCapability, EncodedAudioPacket, EncodedVideoPacket,
    MediaCodecSupport, MediaDecodeBackend, MediaDecodeError, MediaDecoderSession, VideoCodecConfig, VideoCodecKind,
    VideoColorSpace, VideoFrameBacking, VideoFrameSurface, VideoHandle, VideoPixelLayout, VideoRotation,
};
use makepad_web_types::{Color, DisplayItem, FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ----- Deterministic Mock MediaDecodeBackend -----

struct MockState {
    caps: MediaCodecSupport,
    audio_clock_ns: i64, buffered_audio_frames: u32, audio_drained_eos: bool, video_eos: bool, audio_eos: bool,
    generation: u64, next_frame_id: u64, video_w: u32, video_h: u32, nv12_fill: (u8, u8, u8),
    video_configs: Vec<VideoCodecConfig>, audio_configs: Vec<AudioCodecConfig>,
    pushed_video: Vec<EncodedVideoPacket>, pushed_audio: Vec<EncodedAudioPacket>,
    flushes: Vec<(u64, i64)>, pending_frames: Vec<VideoFrameSurface>, playing: bool,
    video_capacity: usize,
    sessions_created: usize,
    no_sessions: bool,
}

impl MockState {
    fn new(caps: MediaCodecSupport) -> Self {
        Self {
            caps, audio_clock_ns: 0, buffered_audio_frames: 0, audio_drained_eos: false, video_eos: false, audio_eos: false,
            generation: 0, next_frame_id: 1, video_w: 640, video_h: 360, nv12_fill: (173, 42, 26),
            video_configs: Vec::new(), audio_configs: Vec::new(), pushed_video: Vec::new(),
            pushed_audio: Vec::new(), flushes: Vec::new(), pending_frames: Vec::new(), playing: false,
            video_capacity: usize::MAX, sessions_created: 0, no_sessions: false,
        }
    }
}

fn solid_nv12(w: u32, h: u32, y: u8, u: u8, v: u8) -> Vec<u8> {
    let y_len = (w * h) as usize;
    let uv_len = (w * (h / 2)) as usize;
    let mut out = vec![y; y_len + uv_len];
    for pair in out[y_len..].chunks_exact_mut(2) {
        pair[0] = u;
        pair[1] = v;
    }
    out
}

#[derive(Clone)]
struct MockBackend(Arc<Mutex<MockState>>);

impl MockBackend {
    fn new(caps: MediaCodecSupport) -> Self {
        Self(Arc::new(Mutex::new(MockState::new(caps))))
    }
    fn hw_full() -> Self {
        let hw = CodecCapability { supported: true, hardware: true, max_width: 3840, max_height: 2160, ten_bit: true };
        Self::new(MediaCodecSupport {
            h264: hw.clone(), hevc: CodecCapability::default(), vp8: hw.clone(), vp9: hw, av1: CodecCapability::default(),
            aac: true, opus: true, vorbis: true, mp3: true, flac: true,
        })
    }
    fn set_audio_clock(&self, ns: i64, drained_eos: bool) {
        let mut s = self.0.lock().unwrap();
        s.audio_clock_ns = ns;
        s.audio_drained_eos = drained_eos;
    }
}

struct MockSession(Arc<Mutex<MockState>>);

impl MediaDecodeBackend for MockBackend {
    fn capabilities(&self) -> MediaCodecSupport { self.0.lock().unwrap().caps.clone() }
    fn create_session(&self, _: VideoHandle, _: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn MediaDecoderSession>, MediaDecodeError> {
        let mut state = self.0.lock().unwrap();
        if state.no_sessions { return Err(MediaDecodeError::Closed); }
        state.sessions_created += 1;
        Ok(Box::new(MockSession(Arc::clone(&self.0))))
    }
}

impl MediaDecoderSession for MockSession {
    fn configure_video(&mut self, cfg: VideoCodecConfig, _gen: u32) -> Result<(), MediaDecodeError> {
        let mut s = self.0.lock().unwrap();
        s.video_w = cfg.width.max(2);
        s.video_h = cfg.height.max(2);
        s.video_configs.push(cfg);
        Ok(())
    }
    fn configure_audio(&mut self, cfg: AudioCodecConfig, _gen: u32) -> Result<(), MediaDecodeError> {
        self.0.lock().unwrap().audio_configs.push(cfg);
        Ok(())
    }
    fn wants_video_input(&self) -> bool {
        let s = self.0.lock().unwrap();
        s.pending_frames.len() < s.video_capacity
    }
    fn wants_audio_input(&self) -> bool { true }
    fn push_video(&mut self, pkt: EncodedVideoPacket) -> Result<(), MediaDecodeError> {
        let mut s = self.0.lock().unwrap();
        let (w, h, (y, u, v)) = (s.video_w, s.video_h, s.nv12_fill);
        let fid = s.next_frame_id;
        s.next_frame_id += 1;
        // As a decoder does, every frame takes the orientation of the configured track.
        let orientation = s.video_configs.last().map_or_else(Default::default, |c| c.orientation);
        s.pending_frames.push(VideoFrameSurface {
            frame_id: fid, pts_ns: pkt.pts_ns, duration_ns: pkt.duration_ns, width: w, height: h, orientation,
            layout: VideoPixelLayout::CpuNv12, color: VideoColorSpace::from_h273(1, 1, 1, false, w, h),
            backing: VideoFrameBacking::CpuBytes(Arc::new(solid_nv12(w, h, y, u, v))), lease: None,
        });
        s.pushed_video.push(pkt);
        Ok(())
    }
    fn push_audio(&mut self, pkt: EncodedAudioPacket) -> Result<(), MediaDecodeError> {
        self.0.lock().unwrap().pushed_audio.push(pkt);
        Ok(())
    }
    fn end_video_input(&mut self) { self.0.lock().unwrap().video_eos = true; }
    fn end_audio_input(&mut self) { self.0.lock().unwrap().audio_eos = true; }
    fn flush(&mut self, generation: u64, target_pts_ns: i64) {
        let mut s = self.0.lock().unwrap();
        s.generation = generation; s.audio_clock_ns = target_pts_ns;
        s.video_eos = false; s.audio_eos = false; s.audio_drained_eos = false;
        s.pending_frames.clear(); s.flushes.push((generation, target_pts_ns));
    }
    fn set_playback_state(&mut self, playing: bool, _vol: f32, _muted: bool, _rate: f64) {
        self.0.lock().unwrap().playing = playing;
    }
    fn poll_video_frames(&mut self, out: &mut Vec<VideoFrameSurface>) -> Result<(), MediaDecodeError> {
        out.append(&mut self.0.lock().unwrap().pending_frames);
        Ok(())
    }
    fn audio_clock(&self) -> Option<AudioClockSnapshot> {
        let s = self.0.lock().unwrap();
        Some(AudioClockSnapshot {
            played_pts_ns: s.audio_clock_ns, host_time_ns: 0, generation: s.generation,
            buffered_frames: s.buffered_audio_frames, drained_eos: s.audio_drained_eos,
        })
    }
    fn video_eos_reached(&self) -> bool {
        let s = self.0.lock().unwrap();
        s.video_eos && s.pending_frames.is_empty()
    }
    fn close(&mut self) { self.0.lock().unwrap().pending_frames.clear(); }
}

// ----- Session & JS Test Helpers -----

fn make_session(backend: MockBackend, html: &str) -> PageSession {
    make_session_with_budget(backend, html, 150 << 20)
}

fn make_session_with_budget(backend: MockBackend, html: &str, max_v: usize) -> PageSession {
    let config = RuntimeConfig {
        media_backend: Some(Arc::new(backend)),
        max_video_buffer_bytes: max_v,
        web_audio_policy: makepad_web_types::WebAudioPolicy::AllowAll,
        ..RuntimeConfig::default()
    };
    let mut p = PageSession::new(Size::new(800.0, 600.0), config);
    p.handle_command(
        PageCommand::LoadHtml { base_url: "https://media.test/watch".into(), html: html.into() },
        &mut FixedTextMeasurer,
    );
    p
}

fn eval_events(p: &mut PageSession, src: &str) -> (String, Vec<RuntimeEvent>) {
    let events = p.handle_command(PageCommand::EvalJs { id: 1, source: src.into() }, &mut FixedTextMeasurer);
    for ev in &events {
        if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = ev {
            assert!(*ok, "JS eval threw: {value}\nsource:\n{src}");
            return (value.clone(), events);
        }
    }
    panic!("EvalResult missing");
}

fn eval(p: &mut PageSession, src: &str) -> String { eval_events(p, src).0 }

fn b64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn js_u8(bytes: &[u8]) -> String {
    format!("Uint8Array.from(atob('{}'), c => c.charCodeAt(0))", b64(bytes))
}

fn extract_video_frames(events: &[RuntimeEvent]) -> Vec<(VideoHandle, VideoFrameSurface)> {
    events.iter().filter_map(|e| match e {
        RuntimeEvent::Resource(ResourceOp::PutVideoFrame { handle, frame, .. }) => Some((*handle, frame.clone())),
        _ => None,
    }).collect()
}

// ----- Synthetic fMP4 Builders -----

fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}
fn full(kind: &[u8; 4], ver: u8, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![ver, 0, 0, 0];
    p.extend_from_slice(payload);
    bx(kind, &p)
}
fn flagged(kind: &[u8; 4], flags: u32, payload: &[u8]) -> Vec<u8> {
    bx(kind, &[flags.to_be_bytes().as_slice(), payload].concat())
}
fn u32s(v: &[u32]) -> Vec<u8> { v.iter().flat_map(|x| x.to_be_bytes()).collect() }

fn fmp4_trak(id: u32, handler: &[u8; 4], timescale: u32, w: u32, h: u32, entry: Vec<u8>) -> Vec<u8> {
    let mut tkhd = vec![0u8; 80];
    tkhd[8..12].copy_from_slice(&id.to_be_bytes());
    tkhd[72..76].copy_from_slice(&(w << 16).to_be_bytes());
    tkhd[76..80].copy_from_slice(&(h << 16).to_be_bytes());
    let mdhd = full(b"mdhd", 0, &u32s(&[0, 0, timescale, 0, 0]));
    let hdlr = full(b"hdlr", 0, &[&[0u8; 4][..], handler, &[0u8; 12], b"\0"].concat());
    let stsd = full(b"stsd", 0, &[u32s(&[1]), entry].concat());
    let mdia = bx(b"mdia", &[mdhd, hdlr, bx(b"minf", &bx(b"stbl", &stsd))].concat());
    bx(b"trak", &[flagged(b"tkhd", 1, &tkhd), mdia].concat())
}

fn fmp4_init(tracks: &[(u32, Vec<u8>, u32)], duration_ms: u32) -> Vec<u8> {
    let ftyp = bx(b"ftyp", b"iso5\0\0\0\x01iso5dashmp41");
    let mut mvhd = u32s(&[0, 0, 1000, duration_ms]);
    mvhd.extend_from_slice(&[0u8; 80]);
    let mut body = full(b"mvhd", 0, &mvhd);
    let mut mvex = Vec::new();
    for (id, trak, def_dur) in tracks {
        body.extend_from_slice(trak);
        mvex.extend(full(b"trex", 0, &u32s(&[*id, 1, *def_dur, 0, 0])));
    }
    body.extend(bx(b"mvex", &mvex));
    [ftyp, bx(b"moov", &body)].concat()
}

fn avc1_entry(w: u16, h: u16) -> Vec<u8> {
    let avcc = bx(b"avcC", &[1, 0x64, 0x00, 0x1f, 0xff, 0xe1, 0, 4, 0x67, 0x64, 0x00, 0x1f, 1, 0, 2, 0x68, 0xee]);
    let mut e = vec![0u8; 78];
    e[24..26].copy_from_slice(&w.to_be_bytes());
    e[26..28].copy_from_slice(&h.to_be_bytes());
    e.extend(avcc);
    bx(b"avc1", &e)
}

fn encv_entry(w: u16, h: u16) -> Vec<u8> {
    let mut e = vec![0u8; 78];
    e[24..26].copy_from_slice(&w.to_be_bytes());
    e[26..28].copy_from_slice(&h.to_be_bytes());
    bx(b"encv", &e)
}

fn opus_fmp4_entry() -> Vec<u8> {
    let mut dops = vec![0u8, 2];
    dops.extend_from_slice(&312u16.to_be_bytes());
    dops.extend_from_slice(&48_000u32.to_be_bytes());
    dops.extend_from_slice(&0u16.to_be_bytes());
    dops.push(0);
    let mut e = vec![0u8; 28];
    e[16..18].copy_from_slice(&2u16.to_be_bytes());
    e[24..28].copy_from_slice(&(48_000u32 << 16).to_be_bytes());
    e.extend(bx(b"dOps", &dops));
    bx(b"Opus", &e)
}

fn fmp4_fragment(track_id: u32, tfdt: u64, samples: &[(u32, u32, &[u8])]) -> Vec<u8> {
    let mut mdat = Vec::new();
    for (_, _, b) in samples { mdat.extend_from_slice(b); }
    let make_moof = |data_offset: u32| {
        let mut trun = u32s(&[samples.len() as u32, data_offset]);
        for (dur, flags, b) in samples {
            trun.extend_from_slice(&dur.to_be_bytes());
            trun.extend_from_slice(&(b.len() as u32).to_be_bytes());
            trun.extend_from_slice(&flags.to_be_bytes());
        }
        let traf = bx(b"traf", &[
            flagged(b"tfhd", 0x020000, &u32s(&[track_id])),
            full(b"tfdt", 1, &tfdt.to_be_bytes()),
            flagged(b"trun", 0x000701, &trun),
        ].concat());
        bx(b"moof", &[full(b"mfhd", 0, &u32s(&[1])), traf].concat())
    };
    let moof_len = make_moof(0).len() as u32;
    [make_moof(moof_len + 8), bx(b"mdat", &mdat)].concat()
}

fn avcc_sample(payload_len: usize, nal_type: u8) -> Vec<u8> {
    let len = payload_len.max(4);
    let mut out = Vec::with_capacity(4 + len);
    out.extend_from_slice(&(len as u32).to_be_bytes());
    out.push(nal_type);
    out.resize(4 + len, 0xaa);
    out
}

// ----- Synthetic WebM Builders -----

fn ebml_id(out: &mut Vec<u8>, id: u32) {
    let b = id.to_be_bytes();
    let s = b.iter().position(|&x| x != 0).unwrap_or(3);
    out.extend_from_slice(&b[s..]);
}
fn ebml_vint(out: &mut Vec<u8>, sz: u64) {
    if sz < 0x7f { out.push(0x80 | sz as u8); }
    else if sz < 0x3fff { out.extend_from_slice(&(0x4000 | sz as u16).to_be_bytes()); }
    else { out.extend_from_slice(&(0x1000_0000 | sz as u32).to_be_bytes()); }
}
fn ebml(id: u32, p: &[u8]) -> Vec<u8> {
    let mut out = Vec::new(); ebml_id(&mut out, id); ebml_vint(&mut out, p.len() as u64); out.extend_from_slice(p); out
}
fn ebml_unk(id: u32) -> Vec<u8> { let mut out = Vec::new(); ebml_id(&mut out, id); out.push(0xff); out }
fn ebml_u(id: u32, v: u64) -> Vec<u8> { let b = v.to_be_bytes(); let s = b.iter().position(|&x| x != 0).unwrap_or(7); ebml(id, &b[s..]) }
fn ebml_f(id: u32, v: f64) -> Vec<u8> { ebml(id, &v.to_be_bytes()) }

fn webm_video_init(codec: &[u8], w: u64, h: u64, dur_ms: f64) -> Vec<u8> {
    let hdr = ebml(0x1A45_DFA3, &ebml(0x4282, b"webm"));
    let info = ebml(0x1549_A966, &[ebml_u(0x2AD7_B1, 1_000_000), ebml_f(0x4489, dur_ms)].concat());
    let track = ebml(0xAE, &[
        ebml_u(0xD7, 1), ebml_u(0x83, 1), ebml(0x86, codec), ebml_u(0x23E3_83, 33_333_333),
        ebml(0xE0, &[ebml_u(0xB0, w), ebml_u(0xBA, h)].concat()),
    ].concat());
    [hdr, ebml_unk(0x1853_8067), info, ebml(0x1654_AE6B, &track)].concat()
}

fn webm_opus_init(dur_ms: f64) -> Vec<u8> {
    let hdr = ebml(0x1A45_DFA3, &ebml(0x4282, b"webm"));
    let info = ebml(0x1549_A966, &[ebml_u(0x2AD7_B1, 1_000_000), ebml_f(0x4489, dur_ms)].concat());
    let track = ebml(0xAE, &[
        ebml_u(0xD7, 1), ebml_u(0x83, 2), ebml(0x86, b"A_OPUS"), ebml_u(0x23E3_83, 20_000_000),
        ebml(0xE1, &[ebml_f(0xB5, 48_000.0), ebml_u(0x9F, 2)].concat()),
    ].concat());
    [hdr, ebml_unk(0x1853_8067), info, ebml(0x1654_AE6B, &track)].concat()
}

fn webm_cluster(ts_ms: u64, blocks: &[(i16, bool, &[u8])]) -> Vec<u8> {
    let mut body = ebml_u(0xE7, ts_ms);
    for &(rel_ts, key, payload) in blocks {
        let mut b = vec![0x81]; // track 1
        b.extend_from_slice(&rel_ts.to_be_bytes());
        b.push(if key { 0x80 } else { 0x00 });
        b.extend_from_slice(payload);
        body.extend(ebml(0xA3, &b));
    }
    ebml(0x1F43_B675, &body)
}

// Valid 1x1 red PNG (RGB 255,0,0) for poster testing.
const RED_1X1_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

// ----- Required Test 1: mse_fmp4_end_to_end_playback_and_av_sync -----

#[test]
fn mse_fmp4_end_to_end_playback_and_av_sync() {
    let backend = MockBackend::hw_full();
    let mut p = make_session(backend.clone(), "<video id='v'></video>");

    let v_init = fmp4_init(&[(1, fmp4_trak(1, b"vide", 90_000, 640, 360, avc1_entry(640, 360)), 3000)], 2000);
    let a_init = fmp4_init(&[(2, fmp4_trak(2, b"soun", 48_000, 0, 0, opus_fmp4_entry()), 960)], 2000);

    // 2 seconds of 30fps video (60 frames, keyframe every 30 frames) + 100 Opus frames (20ms each).
    let idr = avcc_sample(64, 0x65);
    let pfr = avcc_sample(32, 0x41);
    let v_samples: Vec<(u32, u32, &[u8])> = (0..60)
        .map(|i| if i % 30 == 0 { (3000, 0x0200_0000, idr.as_slice()) } else { (3000, 0x0101_0000, pfr.as_slice()) })
        .collect();
    let v_frag = fmp4_fragment(1, 0, &v_samples);
    let a_pkt = [0xFCu8; 24];
    let a_samples: Vec<(u32, u32, &[u8])> = (0..100).map(|_| (960, 0x0001_0000, a_pkt.as_slice())).collect();
    let a_frag = fmp4_fragment(2, 0, &a_samples);

    let script = format!(r#"
        window.log = [];
        window.v = document.getElementById('v');
        for (const ev of ['loadedmetadata','loadeddata','canplay','playing','timeupdate','pause','ended'])
            v.addEventListener(ev, () => log.push(ev));
        window.ms = new MediaSource();
        ms.addEventListener('sourceopen', () => {{
            log.push('sourceopen');
            window.vsb = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
            window.asb = ms.addSourceBuffer('audio/mp4; codecs="opus"');
            vsb.addEventListener('updatestart', () => log.push('updatestart'));
            vsb.addEventListener('update', () => log.push('update'));
            vsb.addEventListener('updateend', () => {{
                log.push('updateend');
                if (!window.vAppended) {{ window.vAppended = true; vsb.appendBuffer({v_frag}); }}
                else if (window.aDone && ms.readyState === 'open') {{ ms.endOfStream(); }}
            }});
            asb.addEventListener('updateend', () => {{
                if (!window.aAppended) {{ window.aAppended = true; asb.appendBuffer({a_frag}); }}
                else {{ window.aDone = true; if (!vsb.updating && ms.readyState === 'open') ms.endOfStream(); }}
            }});
            vsb.appendBuffer({v_init});
            asb.appendBuffer({a_init});
        }});
        v.src = URL.createObjectURL(ms);
        'started';
    "#, v_init = js_u8(&v_init), a_init = js_u8(&a_init), v_frag = js_u8(&v_frag), a_frag = js_u8(&a_frag));
    eval(&mut p, &script);
    for _ in 0..8 { p.poll(&mut FixedTextMeasurer); }

    assert_eq!(eval(&mut p, "[v.videoWidth, v.videoHeight, v.readyState, v.buffered.length, v.buffered.start(0)].join(',')"), "640,360,4,1,0");
    let buf_end: f64 = eval(&mut p, "v.buffered.end(0)").parse().unwrap();
    assert!(buf_end >= 1.9, "expected buffered end >= 1.9, got {buf_end}");

    eval(&mut p, "v.play();");
    let mut presented_deltas_ms = Vec::new();
    let step_ns: i64 = 33_333_333;
    for i in 1..=65 {
        let clock_ns = (i as i64 * step_ns).min(2_050_000_000);
        backend.set_audio_clock(clock_ns, clock_ns >= 2_000_000_000);
        let events = p.advance_time(Duration::from_nanos(step_ns as u64), true, &mut FixedTextMeasurer);
        for (_, frame) in extract_video_frames(&events) {
            let diff_ms = (frame.pts_ns - clock_ns).abs() as f64 / 1e6;
            presented_deltas_ms.push(diff_ms);
        }
    }
    assert!(presented_deltas_ms.len() >= 55, "expected >=55 presented frames, got {}", presented_deltas_ms.len());
    for &d in &presented_deltas_ms {
        assert!(d <= 20.0, "video PTS drifted {d:.2} ms from audio clock (>20ms)");
    }

    let log_str = eval(&mut p, "log.join(',')");
    let evs: Vec<&str> = log_str.split(',').collect();
    let expected = ["sourceopen", "updatestart", "update", "updateend", "loadedmetadata", "loadeddata", "canplay", "playing", "timeupdate", "ended"];
    let mut pos = 0usize;
    for want in expected {
        let found = evs[pos..].iter().position(|&e| e == want)
            .unwrap_or_else(|| panic!("event `{want}` missing in spec order after idx {pos}; log={log_str}"));
        pos += found + 1;
    }
    assert_eq!(eval(&mut p, "v.ended"), "true");
    assert!(evs.ends_with(&["timeupdate", "pause", "ended"]), "{log_str}");
    assert_eq!(evs.iter().filter(|&&e| e == "pause").count(), 1);
}

#[test]
fn mse_webm_vp8_passes_raw_pictures_to_the_decoder() {
    let backend = MockBackend::hw_full();
    let mut p = make_session(backend.clone(), "<video id='v'></video>");
    let picture = [0x10, 0x02, 0, 0x9d, 0x01, 0x2a, 64, 0, 48, 0];
    let bytes = js_u8(&[webm_video_init(b"V_VP8", 64, 48, 1000.0), webm_cluster(0, &[(0, true, &picture)])].concat());
    eval(&mut p, &format!(r#"
        window.v = document.getElementById('v'); window.ms = new MediaSource();
        ms.onsourceopen = () => {{
            const sb = ms.addSourceBuffer('video/webm; codecs="vp8"');
            sb.onupdateend = () => ms.endOfStream();
            sb.appendBuffer({bytes});
        }};
        v.src = URL.createObjectURL(ms);
        v.play();
    "#));
    for _ in 0..4 { p.advance_time(Duration::from_millis(33), true, &mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "[v.videoWidth, v.videoHeight].join()"), "64,48");
    let state = backend.0.lock().unwrap();
    assert_eq!(state.video_configs[0].codec, VideoCodecKind::Vp8);
    assert_eq!(state.pushed_video[0].bytes, picture);
}

#[test]
fn encoded_chunk_source_buffers_feed_the_media_tracks_and_settle_after_append() {
    let backend = MockBackend::hw_full();
    let mut p = make_session(backend.clone(), "<video id='v'></video>");
    eval(&mut p, r#"
        window.v = document.getElementById('v'); window.ms = new MediaSource(); window.log = [];
        const videoConfig = {codec:'vp09.00.10.08',codedWidth:64,codedHeight:48};
        const audioConfig = {codec:'opus',sampleRate:48000,numberOfChannels:1};
        const picture = (type, timestamp, byte) => new EncodedVideoChunk({
            type, timestamp, duration:20000, data:Uint8Array.of(byte)
        });
        ms.onsourceopen = async () => {
            const video = ms.addSourceBuffer({videoConfig});
            const audio = ms.addSourceBuffer({audioConfig});
            const packets = [picture('key',0,9), picture('delta',20000,7)];
            const done = video.appendEncodedChunks(packets);
            log.push(video.updating);
            await done;
            log.push(video.updating, video.buffered.end(0));
            await audio.appendEncodedChunks(new EncodedAudioChunk({
                type:'key',timestamp:0,data:Uint8Array.of(0xf8, 0xff, 0xfe)
            }));
            log.push(ms.activeSourceBuffers.length);
            ms.endOfStream();
            v.play();
        };
        v.src = URL.createObjectURL(ms);
    "#);
    for _ in 0..8 { p.advance_time(Duration::from_millis(10), true, &mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "log.join()"), "true,false,0.04,2");
    let state = backend.0.lock().unwrap();
    assert_eq!(state.video_configs[0].codec, VideoCodecKind::Vp9);
    assert_eq!(state.audio_configs[0].codec, AudioCodecKind::Opus);
    assert_eq!(state.pushed_video[0].bytes, [9]);
    assert_eq!(state.pushed_video[1].pts_ns, 20_000_000);
    assert_eq!(state.pushed_video[1].bytes, [7]);
    assert_eq!(state.pushed_audio[0].duration_ns, 20_000_000);
}

#[test]
fn encoded_chunk_source_buffers_validate_before_updating_and_abort_pending_promises() {
    let mut p = make_session_with_budget(MockBackend::hw_full(), "<video id='v'></video>", 1);
    eval(&mut p, r#"
        window.ms = new MediaSource(); window.log = [];
        const videoConfig = {codec:'vp8'};
        const audioConfig = {codec:'opus',sampleRate:48000,numberOfChannels:2};
        const check = f => { try { f(); log.push('missed'); } catch (e) { log.push(e.name); } };
        check(() => ms.addSourceBuffer({audioConfig,videoConfig}));
        check(() => ms.addSourceBuffer({audioConfig}));
        ms.onsourceopen = async () => {
            check(() => ms.addSourceBuffer({videoConfig:{codec:'unsupported'}}));
            check(() => ms.addSourceBuffer(null));
            const sb = ms.addSourceBuffer({videoConfig});
            check(() => sb.changeType(null));
            check(() => sb.appendBuffer(Uint8Array.of(1)));
            const picture = timestamp => new EncodedVideoChunk({type:'key',timestamp,duration:10000,data:Uint8Array.of(1)});
            const packet = picture(0);
            for (const input of [{}, picture(1e17), [packet, packet]]) {
                try { await sb.appendEncodedChunks(input); } catch (e) { log.push(e.name); }
            }
            log.push(sb.updating, sb.buffered.length);
            for (const stop of [() => sb.abort(), () => ms.removeSourceBuffer(sb)]) {
                const done = sb.appendEncodedChunks(packet);
                stop();
                try { await done; } catch (e) { log.push(e.name); }
            }
        };
        document.querySelector('video').src = URL.createObjectURL(ms);
    "#);
    for _ in 0..8 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "log.join()"), concat!(
        "TypeError,InvalidStateError,NotSupportedError,NotSupportedError,NotSupportedError,",
        "InvalidStateError,TypeError,TypeError,QuotaExceededError,false,0,AbortError,AbortError"
    ));
}

#[test]
fn mse_metadata_sizes_video_and_notifies_before_any_frame() {
    let mut p = make_session(MockBackend::hw_full(), "<video id='v'></video>");
    let init = js_u8(&webm_video_init(b"V_VP9", 640, 360, 2000.0));
    let (_, mut events) = eval_events(&mut p, &format!(r#"
        var v = document.querySelector('video'), ms = new MediaSource(), sizes = [];
        v.onresize = () => sizes.push([v.videoWidth, v.videoHeight].join('x'));
        v.onloadedmetadata = () => sizes.push([v.offsetWidth, v.offsetHeight].join('x'));
        ms.onsourceopen = () => ms.addSourceBuffer('video/webm; codecs="vp9"').appendBuffer({init});
        v.src = URL.createObjectURL(ms);
    "#));
    events.extend(p.poll(&mut FixedTextMeasurer));
    assert_eq!(eval(&mut p, "[v.readyState, ...sizes].join()"), "1,640x360,640x360");
    assert!(extract_video_frames(&events).is_empty());
    assert!(!events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::Frame(list))
        if list.items.iter().any(|i| matches!(i, DisplayItem::DrawVideo { .. })))));
    assert_eq!(eval(&mut p, "v.removeAttribute('src'); v.load(); [v.videoWidth, v.offsetWidth, v.offsetHeight].join()"), "0,300,150");
}

/// A track whose `tkhd` matrix turns it a quarter reports the turned size, and its frames
/// take the orientation along with their stored pixels.
#[test]
fn a_quarter_turned_track_plays_at_its_turned_size() {
    let backend = MockBackend::hw_full();
    let mut p = make_session(backend.clone(), "<video id='v'></video>");
    let mut trak = fmp4_trak(1, b"vide", 90_000, 640, 360, avc1_entry(640, 360));
    // The matrix {a b u c d v x y w} of the version 0 `tkhd`: a quarter turn clockwise.
    let matrix = trak.windows(4).position(|w| w == b"tkhd").unwrap() + 8 + 36;
    for (at, value) in [(0, 0i32), (4, 1 << 16), (12, -(1 << 16)), (16, 0)] {
        trak[matrix + at..][..4].copy_from_slice(&value.to_be_bytes());
    }
    let init = fmp4_init(&[(1, trak, 3000)], 1000);
    let idr = avcc_sample(64, 0x65);
    let frag = fmp4_fragment(1, 0, &[(3000, 0x0200_0000, idr.as_slice())]);
    let script = format!(r#"window.v = document.getElementById('v'); window.ms = new MediaSource();
        window.resizes = 0; v.onresize = () => window.resizes++;
        ms.addEventListener('sourceopen', () => {{
            const sb = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
            sb.addEventListener('updateend', () => {{
                if (!window.sent) {{ window.sent = true; sb.appendBuffer({frag}); }} else if (ms.readyState === 'open') ms.endOfStream();
            }});
            sb.appendBuffer({init});
        }});
        v.src = URL.createObjectURL(ms); 1"#, init = js_u8(&init), frag = js_u8(&frag));
    let (_, mut events) = eval_events(&mut p, &script);
    for _ in 0..8 { events.extend(p.poll(&mut FixedTextMeasurer)); }
    assert_eq!(eval(&mut p, "[v.videoWidth, v.videoHeight].join()"), "360,640", "the metadata gives the turned size");

    events.extend(eval_events(&mut p, "v.play();").1);
    for _ in 0..4 {
        events.extend(p.advance_time(Duration::from_millis(33), true, &mut FixedTextMeasurer));
    }
    let frames = extract_video_frames(&events);
    let (_, frame) = frames.last().expect("a presented frame");
    assert_eq!(((frame.width, frame.height), frame.orientation.rotation, frame.display_size()), ((640, 360), VideoRotation::Deg90, (360, 640)));
    assert_eq!(eval(&mut p, "[v.videoWidth, v.videoHeight].join()"), "360,640", "a frame keeps the turned size");
    assert_eq!(eval(&mut p, "window.resizes"), "1", "the first frame has the metadata size");
}

/// Each `SourceBuffer` track is listed by the buffer and the element, turning it
/// off leaves `activeSourceBuffers`, and removing the buffer empties both lists.
#[test]
fn mse_track_lists_follow_their_source_buffer() {
    let mut p = make_session(MockBackend::hw_full(), "<video id='v'></video>");
    let init = js_u8(&webm_video_init(b"V_VP9", 640, 360, 2000.0));
    eval(&mut p, &format!(r#"
        window.v = document.getElementById('v'); window.ms = new MediaSource(); window.log = [];
        ms.onsourceopen = () => {{
            window.sb = ms.addSourceBuffer('video/webm; codecs="vp9"');
            sb.videoTracks.onaddtrack = e => log.push('add:' + (e.track === v.videoTracks[0]));
            v.videoTracks.onremovetrack = () => log.push('remove');
            v.videoTracks.onchange = () => log.push('change');
            sb.appendBuffer({init});
        }};
        v.src = URL.createObjectURL(ms);
    "#));
    for _ in 0..4 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "const t = sb.videoTracks[0]; window.t = t; [v.videoTracks.length, sb.audioTracks.length, t.selected, t.sourceBuffer === sb, t.language, log].join()"), "1,0,true,true,eng,add:true");
    assert_eq!(eval(&mut p, "t.selected = false; [ms.activeSourceBuffers.length, v.videoTracks.selectedIndex].join()"), "0,-1");
    assert_eq!(eval(&mut p, "t.selected = true; ms.removeSourceBuffer(sb); [v.videoTracks.length, sb.videoTracks.length, t.sourceBuffer].join()"), "0,0,");
    for _ in 0..4 { p.advance_time(Duration::from_millis(1), false, &mut FixedTextMeasurer); }
    assert!(eval(&mut p, "log.join()").ends_with("remove,change"));
}

// ----- Required Test 2: mse_webm_vp9_opus_streaming_and_seek -----

#[test]
fn mse_webm_vp9_opus_streaming_and_seek() {
    let backend = MockBackend::hw_full();
    let mut p = make_session(backend.clone(), "<video id='v'></video>");

    let v_init = webm_video_init(b"V_VP9", 640, 360, 2000.0);
    let a_init = webm_opus_init(2000.0);
    let mut v_media = Vec::new();
    for c in 0..4u64 {
        let base_ms = c * 500;
        let blocks: Vec<(i16, bool, &[u8])> = (0..15)
            .map(|i| ((i * 33) as i16, i == 0, b"VP9_DATA".as_slice()))
            .collect();
        v_media.extend(webm_cluster(base_ms, &blocks));
    }
    let mut a_media = Vec::new();
    for c in 0..4u64 {
        let blocks: Vec<(i16, bool, &[u8])> = (0..25).map(|i| ((i * 20) as i16, true, b"OPUS".as_slice())).collect();
        a_media.extend(webm_cluster(c * 500, &blocks));
    }

    let script = format!(r#"
        window.evs = [];
        window.v = document.getElementById('v');
        v.addEventListener('seeking', () => evs.push('seeking'));
        v.addEventListener('seeked', () => evs.push('seeked'));
        window.ms = new MediaSource();
        ms.addEventListener('sourceopen', () => {{
            window.vsb = ms.addSourceBuffer('video/webm; codecs="vp9"');
            window.asb = ms.addSourceBuffer('audio/webm; codecs="opus"');
            vsb.appendBuffer({v_full});
            asb.appendBuffer({a_full});
        }});
        v.src = URL.createObjectURL(ms);
    "#, v_full = js_u8(&[v_init, v_media].concat()), a_full = js_u8(&[a_init, a_media].concat()));
    eval(&mut p, &script);
    for _ in 0..6 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "v.readyState"), "4");

    // Seek to 1.0s!
    let (_, seek_events) = eval_events(&mut p, "v.currentTime = 1.0;");
    let mut post_seek_frames = extract_video_frames(&seek_events);
    for _ in 0..4 {
        let evs = p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        post_seek_frames.extend(extract_video_frames(&evs));
    }
    assert_eq!(eval(&mut p, "evs.join(',')"), "seeking,seeked");
    assert_eq!(eval(&mut p, "v.seeking"), "false");

    let st = backend.0.lock().unwrap();
    assert!(!st.flushes.is_empty(), "expected session.flush() on seek");
    assert_eq!(st.flushes.last().unwrap().1, 1_000_000_000);
    // Verify a keyframe at 1.0s was re-fed and zero stale pre-seek frames were emitted.
    assert!(st.pushed_video.iter().any(|pkt| pkt.is_keyframe && pkt.pts_ns == 1_000_000_000));
    assert!(!post_seek_frames.is_empty(), "expected preview frame after seek");
    for (_, f) in &post_seek_frames {
        assert!(f.pts_ns >= 999_500_000, "stale pre-seek frame emitted: pts_ns={}", f.pts_ns);
    }
    let paused_audio_packets = st.pushed_audio.len();
    drop(st);
    assert_eq!(paused_audio_packets, 0, "a paused preview must not fill the shared decoder's audio ring");
    eval(&mut p, "v.play()");
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(!backend.0.lock().unwrap().pushed_audio.is_empty(), "audio starts when playback resumes");
}

fn four_frame_video() -> PageSession {
    four_frame_video_with(MockBackend::hw_full())
}

fn four_frame_video_with(backend: MockBackend) -> PageSession {
    init_four_frame_video(make_session(backend, "<video id='v'></video>"))
}

fn init_four_frame_video(mut p: PageSession) -> PageSession {
    let init = fmp4_init(&[(1, fmp4_trak(1, b"vide", 1000, 16, 16, avc1_entry(16, 16)), 250)], 1000);
    let idr = avcc_sample(16, 0x65);
    let inter = avcc_sample(16, 0x41);
    let fragment = fmp4_fragment(1, 0, &[(250, 0x0200_0000, &idr), (250, 0x0101_0000, &inter),
        (250, 0x0200_0000, &idr), (250, 0x0101_0000, &inter)]);
    eval(&mut p, &format!(r#"
        window.v = document.getElementById('v'); window.ms = new MediaSource();
        ms.addEventListener('sourceopen', () => {{
            const sb = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
            sb.appendBuffer({});
        }}, {{once:true}});
        v.src = URL.createObjectURL(ms);
    "#, js_u8(&[init, fragment].concat())));
    for _ in 0..3 { p.poll(&mut FixedTextMeasurer); }
    eval(&mut p, "ms.endOfStream()");
    assert_eq!(eval(&mut p, "v.duration"), "1");
    p
}

#[test]
fn pending_play_waits_for_a_source_and_coded_frames_without_polling() {
    let mut p = make_session(MockBackend::hw_full(), "<video id='v'></video>");
    eval(&mut p, "var v = document.querySelector('video'); v.play().catch(() => {})");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.paused,v.readyState,v.networkState].join()"), "false,0,0");
    assert_eq!((p.has_pending_raf(), p.next_wakeup()), (false, None), "waiting for a source");

    eval(&mut p, r#"
        var ms = new MediaSource(), sb, played = false, callbacks = 0;
        ms.onsourceopen = () => { sb = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"'); };
        v.src = URL.createObjectURL(ms);
        v.requestVideoFrameCallback(() => callbacks++);
        v.play().then(() => played = true);
    "#);
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[ms.readyState,v.readyState,played].join()"), "open,0,false");
    assert_eq!((p.has_pending_raf(), p.next_wakeup()), (false, None), "waiting for the init segment");
    eval(&mut p, &format!("sb.appendBuffer({})", js_u8(&small_init())));
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.readyState,played,callbacks].join()"), "1,false,0");
    assert_eq!((p.has_pending_raf(), p.next_wakeup()), (false, None), "waiting for the first picture");

    eval(&mut p, &format!("sb.appendBuffer({})", js_u8(&small_frames(0, 1, 250))));
    assert!(p.has_pending_raf(), "a decoded picture needs a display turn");
    let frames = p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(extract_video_frames(&frames).len(), 1);
    assert_eq!(eval(&mut p, "[v.readyState,played,callbacks].join()"), "4,true,1");
}

#[test]
fn buffered_video_waits_for_the_first_decoded_frame_before_playing() {
    let backend = MockBackend::hw_full();
    backend.0.lock().unwrap().video_capacity = 0;
    let mut p = four_frame_video_with(backend.clone());
    eval(&mut p, "var played = false; v.play().then(() => played = true)");
    p.advance_time(Duration::from_millis(500), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.buffered.length,v.readyState,v.currentTime,played].join()"), "1,2,0,false");
    backend.0.lock().unwrap().video_capacity = 4;
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.readyState,played].join()"), "4,true");
}

#[test]
fn removing_the_playing_range_waits_for_refill_without_media_ticks() {
    let backend = MockBackend::hw_full();
    let mut p = four_frame_video_with(backend.clone());
    p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
    eval(&mut p, "var sb = ms.sourceBuffers[0], log = []; v.play()");
    p.advance_time(Duration::from_millis(125), true, &mut FixedTextMeasurer);
    eval(&mut p, "for (const e of ['waiting','playing']) v.addEventListener(e, () => log.push(e)); sb.remove(0, .5)");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.currentTime,v.readyState,log].join('|')"), "0.125|2|waiting");
    assert!(!p.has_pending_raf() && p.next_wakeup().is_none());
    p.advance_time(Duration::from_secs(2), false, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.currentTime,log].join('|')"), "0.125|waiting");
    assert_eq!(backend.0.lock().unwrap().flushes.len(), 1);
    let idr = avcc_sample(16, 0x65);
    let refill = fmp4_fragment(1, 0, &[(500, 0x0200_0000, &idr)]);
    eval(&mut p, &format!("sb.appendBuffer({})", js_u8(&refill)));
    p.advance_time(Duration::from_millis(125), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.currentTime,v.readyState,log].join('|')"), "0.25|4|waiting,playing");
}

#[test]
fn seeking_into_the_last_picture_waits_for_future_data_before_playing() {
    let backend = MockBackend::hw_full();
    let mut p = four_frame_video_with(backend.clone());
    eval(&mut p, "var sb = ms.sourceBuffers[0]; sb.mode = 'segments'; ms.duration = 2; v.play()");
    p.poll(&mut FixedTextMeasurer);
    eval(&mut p, r#"
        var log = [], played = false;
        for (const e of ['seeking','waiting','canplay','seeked','playing'])
            v.addEventListener(e, () => log.push(e));
        v.currentTime = .999;
        v.play().then(() => played = true);
    "#);
    p.advance_time(Duration::from_millis(100), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.currentTime,v.readyState,v.seeking,played,log].join('|')"),
        "0.999|2|false|false|seeking,waiting,seeked");
    assert!(!backend.0.lock().unwrap().playing);
    eval(&mut p, &format!("sb.appendBuffer({})", js_u8(&small_frames(1000, 1, 250))));
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.readyState,played,log].join('|')"), "4|true|seeking,waiting,seeked,canplay,playing");
    assert!(backend.0.lock().unwrap().playing);
}

#[test]
fn seek_waits_only_for_active_source_buffers() {
    let mut p = four_frame_video();
    eval(&mut p, r#"
        ms.sourceBuffers[0].mode = 'segments';
        var a = ms.addSourceBuffer('audio/webm; codecs="opus"');
        v.currentTime = .125;
    "#);
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[ms.activeSourceBuffers.length,v.buffered.length,v.seeking].join()"), "1,1,false");

    eval(&mut p, &format!("a.appendBuffer({})", js_u8(&webm_opus_init(1000.0))));
    p.poll(&mut FixedTextMeasurer);
    eval(&mut p, "v.currentTime = .625");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[ms.activeSourceBuffers.length,v.buffered.length,v.seeking].join()"), "2,0,true");
    eval(&mut p, "a.audioTracks[0].enabled = false");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[ms.activeSourceBuffers.length,v.buffered.length,v.seeking,v.currentTime].join()"), "1,1,false,0.625");
}

#[test]
fn removing_a_seek_target_before_or_during_decode_waits_for_a_fresh_keyframe() {
    for in_flight in [false, true] {
        let backend = MockBackend::hw_full();
        let mut p = four_frame_video_with(backend.clone());
        p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
        eval(&mut p, "var sb = ms.sourceBuffers[0], log = []; v.play()");
        backend.0.lock().unwrap().video_capacity = 0;
        let seek = r#"
            for (const e of ['seeking','timeupdate','waiting','canplay','seeked','playing'])
                v.addEventListener(e, () => log.push(e));
            v.currentTime = .125;
        "#;
        if in_flight {
            eval(&mut p, seek);
            p.poll(&mut FixedTextMeasurer);
            eval(&mut p, "sb.remove(0, .5)");
        } else {
            eval(&mut p, &format!("{seek} sb.remove(0, .5)"));
        }
        p.poll(&mut FixedTextMeasurer);
        assert_eq!(eval(&mut p, "[v.currentTime,v.seeking,v.readyState,log].join('|')"),
            "0.125|true|1|seeking,timeupdate,waiting");
        assert!(!p.has_pending_raf() && p.next_wakeup().is_none());
        backend.0.lock().unwrap().video_capacity = 2;
        let refill = js_u8(&small_frames(0, 1, 500));
        let (_, mut events) = eval_events(&mut p, &format!("sb.abort(); sb.appendBuffer({refill})"));
        events.extend(p.poll(&mut FixedTextMeasurer));
        assert_eq!(extract_video_frames(&events).last().map(|(_, f)| f.pts_ns), Some(0));
        assert_eq!(eval(&mut p, "[v.currentTime,v.seeking,v.readyState,log].join('|')"),
            "0.125|false|4|seeking,timeupdate,waiting,canplay,timeupdate,seeked,playing");
        let state = backend.0.lock().unwrap();
        assert_eq!(state.flushes.len(), if in_flight { 2 } else { 1 });
        assert!(state.playing);
    }
}

#[test]
fn abort_resets_sequence_preroll_and_preserves_pending_buffer_order() {
    let mut p = four_frame_video();
    let idr = avcc_sample(16, 0x65);
    let inter = avcc_sample(16, 0x41);
    let first = fmp4_fragment(1, 4000, &[(250, 0x0200_0000, &idr)]);
    let next = fmp4_fragment(1, 8000, &[(250, 0x0101_0000, &inter), (250, 0x0200_0000, &idr)]);
    eval(&mut p, &format!("var sb = ms.sourceBuffers[0]; sb.mode = 'sequence'; sb.appendBuffer({})", js_u8(&first)));
    assert_eq!(eval(&mut p, "sb.buffered.end(0)"), "1.25");
    assert_eq!(eval(&mut p, "var prior = sb.buffered; prior === sb.buffered"), "true");
    eval(&mut p, &format!(r#"
        var other = ms.addSourceBuffer('audio/mp4; codecs="mp4a.40.2"'), log = [];
        sb.addEventListener('abort', () => log.push('abort'));
        other.addEventListener('update', () => log.push('audio'));
        sb.addEventListener('update', () => log.push('video'));
        sb.appendWindowStart = 2;
        sb.appendWindowEnd = 3;
        sb.appendBuffer(new Uint8Array(1));
        other.remove(0, .1);
        sb.abort();
        sb.appendBuffer({});
    "#, js_u8(&next)));
    assert_eq!(eval(&mut p, "[log,sb.updating,sb.appendWindowStart,sb.appendWindowEnd].join('|')"),
        "abort,audio,video|false|0|Infinity");
    assert_eq!(eval(&mut p, "[sb.buffered.length,sb.buffered.end(0)].join()"), "1,1.5");
    assert_eq!(eval(&mut p, "prior !== sb.buffered && prior.end(0) === 1.25 && sb.buffered === sb.buffered"), "true");
}

#[test]
fn played_records_only_playback_and_keeps_history_across_seeks() {
    let mut p = four_frame_video();
    p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
    eval(&mut p, r#"
        function ranges(r) {
            return Array.from({length:r.length}, (_, i) =>
                Math.round(r.start(i)*1000) + '-' + Math.round(r.end(i)*1000)).join(',');
        }
        ms.sourceBuffers[0].mode = 'segments';
        ms.duration = 120;
        v.currentTime = .5;
    "#);
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.seeking,v.played.length].join()"), "false,0", "a paused preview plays nothing");

    eval(&mut p, "v.play()");
    p.advance_time(Duration::from_millis(100), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "var saved = v.played; ranges(saved)"), "500-600");
    eval(&mut p, "v.currentTime = 75");
    p.advance_time(Duration::from_secs(1), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.currentTime,v.seeking,ranges(v.played)].join()"), "75,true,500-600");
    assert!(!p.has_pending_raf() && p.next_wakeup().is_none());

    eval(&mut p, "v.currentTime = .1");
    p.poll(&mut FixedTextMeasurer);
    p.advance_time(Duration::from_millis(100), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "ranges(v.played)"), "100-200,500-600");
    p.advance_time(Duration::from_millis(300), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "ranges(v.played)"), "100-600", "adjacent intervals merge");
    p.advance_time(Duration::from_millis(700), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "ranges(v.played)"), "100-1000", "a stalled clock stops at the buffered end");
    eval(&mut p, "v.removeAttribute('src'); v.load()");
    assert_eq!(eval(&mut p, "[v.played.length,ranges(saved)].join()"), "0,500-600", "load resets history, leaving old snapshots intact");
}

#[test]
fn pause_queues_one_position_update_before_pause_and_preserves_seek_order() {
    let mut p = four_frame_video();
    p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
    eval(&mut p, "v.play()");
    p.advance_time(Duration::from_millis(125), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, r#"
        var log = [];
        for (const e of ['timeupdate','pause','seeking','seeked'])
            v.addEventListener(e, () => log.push(e + '@' + v.currentTime));
        v.pause(); v.pause();
        [v.paused,log.length].join()
    "#), "true,0");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "log.join()"), "timeupdate@0.125,pause@0.125");
    eval(&mut p, "v.currentTime = .5; v.pause()");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "log.join()"),
        "timeupdate@0.125,pause@0.125,seeking@0.5,timeupdate@0.5,seeked@0.5");
}

#[test]
fn paused_preview_rests_and_rapid_seeks_flush_only_the_last_target() {
    let backend = MockBackend::hw_full();
    backend.0.lock().unwrap().video_capacity = 1;
    let mut p = four_frame_video_with(backend.clone());
    assert_eq!(backend.0.lock().unwrap().pushed_video.len(), 1);
    eval(&mut p, "v.currentTime=.1; v.currentTime=.8; v.currentTime=.55");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.currentTime,v.seeking].join()"), "0.55,false");
    let state = backend.0.lock().unwrap();
    assert_eq!(state.flushes.iter().map(|&(_, t)| t).collect::<Vec<_>>(), [550_000_000]);
    assert_eq!(state.pushed_video.len(), 2);
    drop(state);
    eval(&mut p, "v.play()");
    p.advance_time(Duration::from_millis(32), true, &mut FixedTextMeasurer);
    assert_eq!(backend.0.lock().unwrap().pushed_video.len(), 3);
}

#[test]
fn seek_just_before_a_range_prerolls_from_that_range() {
    let backend = MockBackend::hw_full();
    let mut p = four_frame_video_with(backend.clone());
    assert!(!p.has_pending_raf(), "future pictures alone must not animate a paused player");
    let idr = avcc_sample(16, 0x65);
    let later = fmp4_fragment(1, 3040, &[(250, 0x0200_0000, &idr)]);
    eval(&mut p, &format!("ms.sourceBuffers[0].appendBuffer({})", js_u8(&later)));
    p.poll(&mut FixedTextMeasurer);
    backend.0.lock().unwrap().pushed_video.clear();
    eval(&mut p, "v.currentTime=3");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "v.seeking"), "false");
    let state = backend.0.lock().unwrap();
    assert_eq!(state.pushed_video.iter().map(|pkt| pkt.pts_ns).collect::<Vec<_>>(), [3_040_000_000]);
}

#[test]
fn local_video_yields_page_turns_until_the_next_refill_or_script_callback() {
    let mut p = four_frame_video();
    p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
    eval(&mut p, "v.play()");
    let before_display = std::time::Instant::now();
    let events = p.advance_time(Duration::from_millis(250), true, &mut FixedTextMeasurer);
    let mut display = events.into_iter().find_map(|e| match e {
        RuntimeEvent::Resource(ResourceOp::PutVideoFrame { schedule, .. }) => schedule.take(),
        _ => None,
    }).expect("two more pictures for the local compositor");
    assert!(p.has_pending_raf(), "a client that cannot consume the schedule still gets display turns");
    assert!(display.take_due(host_ns_at(before_display), None).is_none());
    assert!(!p.has_pending_raf(), "the local display is taking care of the next pictures");
    assert!(p.next_wakeup().is_some_and(|d| d > Duration::from_millis(8) && d < Duration::from_millis(250)));
    eval(&mut p, "v.requestVideoFrameCallback((t, m) => window.seen = m.mediaTime)");
    assert!(p.has_pending_raf() && display.retired());
    p.advance_time(Duration::from_millis(250), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "seen"), "0.5");
    eval(&mut p, "v.pause()");
    p.poll(&mut FixedTextMeasurer);
    assert!(!p.has_pending_raf());
    eval(&mut p, "v.currentTime = 0.125");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.currentTime, v.seeking, v.paused].join()"), "0.125,false,true");
}

#[test]
fn playback_submits_one_due_frame_on_a_display_opportunity() {
    let mut p = four_frame_video();
    eval(&mut p, "window.calls = []; function frame(t, m) { calls.push(m.mediaTime); window.presented = m.presentedFrames; v.requestVideoFrameCallback(frame) }; v.requestVideoFrameCallback(frame); v.play()");
    for _ in 0..5 {
        let work = p.advance_time(Duration::from_millis(110), false, &mut FixedTextMeasurer);
        assert!(extract_video_frames(&work).is_empty(), "background work is not a displayed frame");
    }
    assert_eq!(eval(&mut p, "calls.length"), "0");
    let display = p.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
    let shown: Vec<_> = extract_video_frames(&display).into_iter().map(|(_, f)| f.pts_ns).collect();
    assert_eq!(shown, [500_000_000]);
    assert_eq!(eval(&mut p, "calls.join(',')"), "0.5");
    assert_eq!(eval(&mut p, "var q = v.getVideoPlaybackQuality(); q.droppedVideoFrames > 0 && q.totalVideoFrames === presented + q.droppedVideoFrames && v.webkitDecodedFrameCount === q.totalVideoFrames"), "true");
}

#[test]
fn paused_seek_shows_the_frame_covering_the_target_and_completes_at_the_end() {
    let mut p = four_frame_video();
    for (time, expected_pts) in [(0.375, 250_000_000), (0.5, 500_000_000), (1.0, 750_000_000), (0.125, 0)] {
        let (_, events) = eval_events(&mut p, &format!("v.currentTime = {time}"));
        let mut frames = extract_video_frames(&events);
        frames.extend(extract_video_frames(&p.poll(&mut FixedTextMeasurer)));
        assert_eq!(eval(&mut p, "v.seeking"), "false", "seek to {time} must finish");
        assert_eq!(frames.last().map(|(_, f)| f.pts_ns), Some(expected_pts), "seek to {time}");
    }
}

#[test]
fn seek_at_a_buffer_boundary_does_not_skip_to_a_disjoint_fragment() {
    let mut p = four_frame_video();
    // Let play() emit its initial periodic timeupdate before recording seek events.
    p.advance_time(Duration::from_secs(1), false, &mut FixedTextMeasurer);
    let idr = avcc_sample(16, 0x65);
    let later = fmp4_fragment(1, 3000, &[(250, 0x0200_0000, &idr)]);
    eval(&mut p, &format!("var sb = ms.sourceBuffers[0]; sb.appendBuffer({})", js_u8(&later)));
    p.poll(&mut FixedTextMeasurer);
    eval(&mut p, "v.play()");
    let (_, mut events) = eval_events(&mut p, r#"
        var log = [];
        for (const e of ['seeking','timeupdate','waiting','seeked','playing'])
            v.addEventListener(e, () => log.push(e));
        v.currentTime = sb.buffered.end(0);
    "#);
    events.extend(p.advance_time(Duration::from_millis(32), true, &mut FixedTextMeasurer));
    assert_eq!(eval(&mut p, "[v.currentTime,v.seeking,v.readyState,log].join('|')"),
        "1|true|1|seeking,timeupdate,waiting");
    assert!(extract_video_frames(&events).is_empty());

    let target = fmp4_fragment(1, 1000, &[(250, 0x0200_0000, &idr)]);
    let (_, mut events) = eval_events(&mut p, &format!("sb.appendBuffer({})", js_u8(&target)));
    events.extend(p.poll(&mut FixedTextMeasurer));
    assert_eq!(extract_video_frames(&events).last().map(|(_, f)| f.pts_ns), Some(1_000_000_000));
    assert_eq!(eval(&mut p, "[v.seeking,v.readyState,log].join('|')"),
        "false|4|seeking,timeupdate,waiting,timeupdate,seeked,playing");
}

#[test]
fn backward_seek_feeds_the_refill_before_a_later_buffered_video_range() {
    let backend = MockBackend::hw_full();
    let mut p = four_frame_video_with(backend.clone());
    p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
    let later = js_u8(&small_frames(380_000, 2, 250));
    eval(&mut p, &format!("var sb = ms.sourceBuffers[0]; sb.appendBuffer({later})"));
    p.poll(&mut FixedTextMeasurer);
    eval(&mut p, "v.currentTime = 380.125; v.play()");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.currentTime,v.seeking].join()"), "380.125,false");
    backend.0.lock().unwrap().pushed_video.clear();
    let submitted = || backend.0.lock().unwrap().pushed_video.iter().map(|pkt| pkt.pts_ns).collect::<Vec<_>>();

    eval(&mut p, "v.currentTime = 95.125");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "v.seeking"), "true");
    eval(&mut p, &format!("sb.appendBuffer({})", js_u8(&small_frames(95_000, 1, 250))));
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "v.seeking"), "false");
    assert_eq!(submitted(), [95_000_000_000], "the later GOP must stay in MSE");
    eval(&mut p, &format!("sb.appendBuffer({})", js_u8(&small_frames(95_250, 2, 250))));
    p.poll(&mut FixedTextMeasurer);
    let events = p.advance_time(Duration::from_millis(250), true, &mut FixedTextMeasurer);
    assert_eq!(submitted(), [95_000_000_000, 95_250_000_000, 95_500_000_000]);
    assert_eq!(extract_video_frames(&events).last().map(|(_, f)| f.pts_ns), Some(95_250_000_000));
    eval(&mut p, "v.currentTime = 380.125");
    p.poll(&mut FixedTextMeasurer);
    assert!(submitted().contains(&380_000_000_000), "the later range still plays on its own seek");
}

#[test]
fn seek_waits_for_a_keyframe_in_the_requested_fragment() {
    let backend = MockBackend::hw_full();
    let mut p = four_frame_video_with(backend.clone());
    let idr = avcc_sample(16, 0x65);
    let inter = avcc_sample(16, 0x41);
    let partial = fmp4_fragment(1, 2000, &[(250, 0x0101_0000, &inter)]);
    let later = fmp4_fragment(1, 4000, &[(250, 0x0200_0000, &idr)]);
    eval(&mut p, &format!("var sb = ms.sourceBuffers[0]; sb.appendBuffer({})", js_u8(&[partial, later].concat())));
    p.poll(&mut FixedTextMeasurer);
    let (_, mut events) = eval_events(&mut p, r#"
        ms.endOfStream();
        var log = [];
        for (const e of ['waiting', 'seeked', 'canplay']) v.addEventListener(e, () => log.push(e));
        v.currentTime = 2.125;
    "#);
    events.extend(p.poll(&mut FixedTextMeasurer));
    assert!(extract_video_frames(&events).is_empty(), "a future range cannot supply the seek preview");
    assert_eq!(eval(&mut p, "v.seeking"), "true");
    assert!(!backend.0.lock().unwrap().video_eos, "preroll still needs input after the source reopens");
    assert_eq!(eval(&mut p, "[v.readyState,log].join('|')"), "1|", "a paused seek cannot play the partial fragment");
    assert!(!p.has_pending_raf() && p.next_wakeup().is_none(), "wait for the missing keyframe");

    // The picture appended without its keyframe was dropped: both come now.
    let key = fmp4_fragment(1, 1750, &[(250, 0x0200_0000, &idr), (250, 0x0101_0000, &inter)]);
    let (_, mut events) = eval_events(&mut p, &format!("sb.appendBuffer({})", js_u8(&key)));
    events.extend(p.poll(&mut FixedTextMeasurer));
    assert_eq!(extract_video_frames(&events).last().map(|(_, f)| f.pts_ns), Some(2_000_000_000));
    assert_eq!(eval(&mut p, "v.seeking"), "false");
    assert_eq!(eval(&mut p, "[v.readyState,log].join('|')"), "4|canplay,seeked");
}

#[test]
fn seek_waits_for_the_keyframe_before_the_target_in_a_contiguous_range() {
    let mut p = four_frame_video();
    let idr = avcc_sample(16, 0x65);
    let inter = avcc_sample(16, 0x41);
    let partial = fmp4_fragment(1, 75_000, &[(250, 0x0101_0000, &inter), (250, 0x0200_0000, &idr)]);
    eval(&mut p, &format!("var sb = ms.sourceBuffers[0]; sb.appendBuffer({})", js_u8(&partial)));
    p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
    eval(&mut p, "v.play()");
    let (_, mut events) = eval_events(&mut p, r#"
        var seeks = 0, log = [], played = false;
        v.addEventListener('seeked', () => seeks++);
        for (const e of ['seeking','timeupdate','waiting','canplay','seeked','playing'])
            v.addEventListener(e, () => log.push(e));
        v.currentTime = 75.125;
        v.play().then(() => played = true);
    "#);
    events.extend(p.poll(&mut FixedTextMeasurer));
    let shown: Vec<_> = extract_video_frames(&events).into_iter().map(|(_, f)| f.pts_ns).collect();
    assert!(shown.is_empty(), "a later keyframe cannot decode the requested picture: {shown:?}");
    assert_eq!(eval(&mut p, "[v.seeking,seeks].join()"), "true,0");
    assert_eq!(eval(&mut p, "[v.readyState,played,log].join('|')"), "1|false|seeking,timeupdate,waiting");

    // Appending more of the tail retries the seek, still without its prerequisite.
    let tail = fmp4_fragment(1, 75_500, &[(250, 0x0101_0000, &inter)]);
    let (_, mut events) = eval_events(&mut p, &format!("sb.appendBuffer({})", js_u8(&tail)));
    events.extend(p.poll(&mut FixedTextMeasurer));
    assert!(extract_video_frames(&events).is_empty());
    assert_eq!(eval(&mut p, "[v.seeking,seeks].join()"), "true,0");
    assert_eq!(eval(&mut p, "[v.readyState,played,log].join('|')"), "1|false|seeking,timeupdate,waiting");

    assert!(!p.has_pending_raf() && p.next_wakeup().is_none(), "the extra tail cannot unblock this seek");
    // The picture appended without its keyframe was dropped: both come now.
    let key = fmp4_fragment(1, 74_750, &[(250, 0x0200_0000, &idr), (250, 0x0101_0000, &inter)]);
    let (_, mut events) = eval_events(&mut p, &format!("sb.appendBuffer({})", js_u8(&key)));
    events.extend(p.poll(&mut FixedTextMeasurer));
    assert_eq!(extract_video_frames(&events).into_iter().map(|(_, f)| f.pts_ns).collect::<Vec<_>>(), [75_000_000_000]);
    assert_eq!(eval(&mut p, "[v.currentTime,v.seeking,seeks].join()"), "75.125,false,1");
    assert_eq!(eval(&mut p, "[v.readyState,played,log].join('|')"),
        "4|true|seeking,timeupdate,waiting,canplay,timeupdate,seeked,playing");
}

#[test]
fn terminal_media_error_aborts_a_pending_seek_without_reporting_success() {
    for (reason, code) in [("network", 2), ("decode", 3)] {
        let mut p = four_frame_video();
        eval(&mut p, r#"
            ms.sourceBuffers[0].mode = 'segments';
            ms.duration = 120;
            var log = [];
            v.onseeked = () => log.push('seeked');
            v.onerror = () => log.push(v.error.code, v.seeking, v.networkState);
            v.currentTime = 75;
        "#);
        assert_eq!(eval(&mut p, "[v.seeking,v.readyState,v.error].join()"), "true,1,");
        eval(&mut p, &format!("ms.endOfStream('{reason}')"));
        p.poll(&mut FixedTextMeasurer);
        assert_eq!(eval(&mut p, "[v.paused,v.seeking,...log].join()"), format!("true,false,{code},false,1"));
        assert_eq!(eval(&mut p, "v.fastSeek(0); v.seeking"), "false");
        assert_eq!(eval(&mut p, "v.pause(); v.error.code"), code.to_string(), "pause must not reload a failed source");
    }
}

#[test]
fn seek_waits_for_fetch_and_retry_without_media_ticks() {
    use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
    use std::sync::mpsc;

    // Measure the pending interval explicitly. An already arrived response head
    // would itself require an immediate turn, even with no media timer running.
    struct Server(MockTransport, mpsc::Sender<String>, Mutex<mpsc::Receiver<()>>);
    impl NetTransport for Server {
        fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
            let response = self.0.round_trip(req, limits)?;
            self.1.send(req.url.as_str()).unwrap();
            self.2.lock().unwrap().recv_timeout(Duration::from_secs(2)).expect("response released");
            Ok(response)
        }
    }

    let mut net = MockTransport::default();
    let segment = fmp4_fragment(1, 75_000, &[(250, 0x0200_0000, &avcc_sample(16, 0x65))]);
    for (path, body) in [("retry", vec![0]), ("segment", segment)] {
        net.insert("POST", &Url::parse(&format!("https://media.test/{path}")).unwrap(), RawHttpResponse::new(200, body));
    }
    let (wake, ready) = std::sync::mpsc::channel();
    let config = RuntimeConfig {
        media_backend: Some(Arc::new(MockBackend::hw_full())),
        wake: Some(Arc::new(move || { let _ = wake.send(()); })),
        ..RuntimeConfig::default()
    };
    let (requested, requests) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let mut p = PageSession::with_transport(Size::new(800.0, 600.0), config, Server(net, requested, Mutex::new(gate)));
    p.handle_command(PageCommand::LoadHtml {
        base_url: "https://media.test/watch".into(), html: "<video id='v'></video>".into(),
    }, &mut FixedTextMeasurer);
    let mut p = init_four_frame_video(p);
    p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
    eval(&mut p, "ms.sourceBuffers[0].mode = 'segments'; ms.duration = 120; v.play()");
    p.poll(&mut FixedTextMeasurer);
    eval(&mut p, r#"
        var log = [], received = '';
        for (const e of ['seeking','waiting','seeked','playing'])
            v.addEventListener(e, () => log.push(e));
        async function request(path) {
            const r = await fetch(path, {method: 'POST'});
            const data = await r.arrayBuffer();
            received = path;
            if (data.byteLength === 1) setTimeout(() => request('/segment'), 2000);
            else ms.sourceBuffers[0].appendBuffer(data);
        }
        v.addEventListener('waiting', () => request('/retry'));
        v.requestVideoFrameCallback((t, m) => log.push(m.mediaTime));
        v.currentTime = 75.125;
    "#);
    // The response head and body can wake separate turns. Do not advance the
    // page clock while delivering them or consume a wake from an earlier turn.
    let deliver = |p: &mut PageSession, path: &str| {
        ready.try_iter().for_each(drop);
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut events = Vec::new();
        loop {
            ready.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).expect("response woke the page");
            events.extend(p.poll(&mut FixedTextMeasurer));
            let (received, extra) = eval_events(p, "received");
            events.extend(extra);
            if received == path { return events; }
        }
    };
    assert_eq!(eval(&mut p, "log.join()"), "seeking,waiting");
    assert_eq!(requests.recv_timeout(Duration::from_secs(2)).unwrap(), "https://media.test/retry");
    assert_eq!((p.has_pending_raf(), p.next_wakeup()), (false, None), "only the response can advance playback");
    assert!(extract_video_frames(&deliver(&mut p, "/retry")).is_empty());
    assert!(!p.has_pending_raf());
    let delay = p.next_wakeup().expect("the script controls retry timing");
    assert!((Duration::from_millis(1999)..=Duration::from_secs(2)).contains(&delay), "{delay:?}");
    p.advance_time(Duration::from_secs(2), false, &mut FixedTextMeasurer);
    assert_eq!(requests.recv_timeout(Duration::from_secs(2)).unwrap(), "https://media.test/segment");
    assert!(!p.has_pending_raf() && p.next_wakeup().is_none(), "waiting for the retry");
    let events = deliver(&mut p, "/segment");
    assert_eq!(extract_video_frames(&events).last().map(|(_, f)| f.pts_ns), Some(75_000_000_000));
    assert_eq!(eval(&mut p, "[v.seeking,log].join()"), "false,seeking,waiting,seeked,playing,75");
    assert!(p.has_pending_raf(), "playback resumed");
}

#[test]
fn a_disjoint_audio_range_keeps_its_packets_until_the_gap_fills() {
    let backend = MockBackend::hw_full();
    let mut p = make_session(backend.clone(), "<audio id='a'></audio>");
    let init = fmp4_init(&[(2, fmp4_trak(2, b"soun", 48_000, 0, 0, opus_fmp4_entry()), 960)], 140);
    let packet = (960, 0x0200_0000, &[0xFCu8; 24][..]);
    let split = [init.clone(), fmp4_fragment(2, 0, &[packet]), fmp4_fragment(2, 6 * 960, &[packet])].concat();
    eval(&mut p, &format!(r#"
        window.ms = new MediaSource();
        ms.onsourceopen = () => {{
            window.sb = ms.addSourceBuffer('audio/mp4; codecs="opus"');
            sb.appendBuffer({});
        }};
        document.getElementById('a').src = URL.createObjectURL(ms);
    "#, js_u8(&split)));
    for _ in 0..4 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "sb.buffered.length"), "2");
    assert_eq!(backend.0.lock().unwrap().pushed_audio.len(), 1);

    // The fill has its own decoder configuration. Return to the original
    // one for the packet that was waiting beyond the gap.
    let fill = [init, fmp4_fragment(2, 960, &[packet; 5])].concat();
    eval(&mut p, &format!("sb.appendBuffer({})", js_u8(&fill)));
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "sb.buffered.length"), "1");
    eval(&mut p, "ms.endOfStream()");
    p.poll(&mut FixedTextMeasurer);
    let s = backend.0.lock().unwrap();
    let packets: Vec<_> = s.pushed_audio.iter().map(|pkt| (pkt.pts_ns, pkt.config_gen)).collect();
    assert_eq!(packets, [(0, 1), (20_000_000, 2), (40_000_000, 2), (60_000_000, 2),
        (80_000_000, 2), (100_000_000, 2), (120_000_000, 1)]);
    assert_eq!(s.audio_configs.len(), 3);
    assert!(s.audio_eos);
}

#[test]
fn seek_across_a_buffer_gap_waits_for_the_target_segment() {
    let mut p = four_frame_video();
    let idr = avcc_sample(16, 0x65);
    let later = fmp4_fragment(1, 3000, &[(250, 0x0200_0000, &idr)]);
    eval(&mut p, &format!("var sb = ms.sourceBuffers[0]; sb.appendBuffer({})", js_u8(&later)));
    p.poll(&mut FixedTextMeasurer);
    eval(&mut p, "var played = false, log = []; for (const e of ['loadeddata','waiting','playing','seeked']) v.addEventListener(e, () => log.push(e)); v.currentTime = 2.125; v.play().then(() => played = true)");
    p.advance_time(Duration::from_millis(32), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.currentTime,v.seeking,v.readyState,played,log].join('|')"), "2.125|true|1|false|waiting");

    let target = fmp4_fragment(1, 2000, &[(250, 0x0200_0000, &idr)]);
    let (_, mut events) = eval_events(&mut p, &format!("sb.appendBuffer({})", js_u8(&target)));
    for _ in 0..3 { events.extend(p.poll(&mut FixedTextMeasurer)); }
    assert_eq!(extract_video_frames(&events).last().map(|(_, f)| f.pts_ns), Some(2_000_000_000),
        "{}", eval(&mut p, "[v.currentTime,v.readyState,v.seeking,log,Array.from({length:sb.buffered.length}, (_,i)=>[sb.buffered.start(i),sb.buffered.end(i)])].join('|')"));
    assert_eq!(eval(&mut p, "[v.seeking,v.readyState,played,log].join('|')"), "false|4|true|waiting,seeked,playing");
}

// ----- Required Test 3: mse_quota_eviction_and_remove -----

#[test]
fn mse_quota_eviction_and_remove() {
    let backend = MockBackend::hw_full();
    // Small 64 KiB video buffer budget.
    let mut p = make_session_with_budget(backend, "<video id='v'></video>", 64 * 1024);
    let v_init = fmp4_init(&[(1, fmp4_trak(1, b"vide", 90_000, 640, 360, avc1_entry(640, 360)), 9000)], 10_000);

    // Build 10 GOPs, each 0.5s (5 frames * 9000 ticks @ 90kHz) totaling ~10 KiB per GOP (100 KiB > 64 KiB).
    let big_idr = avcc_sample(2040, 0x65);
    let big_p = avcc_sample(2040, 0x41);
    let gops: Vec<String> = (0..10u64).map(|g| {
        let base_dts = g * 45_000;
        let samples = [
            (9000, 0x0200_0000, big_idr.as_slice()),
            (9000, 0x0101_0000, big_p.as_slice()),
            (9000, 0x0101_0000, big_p.as_slice()),
            (9000, 0x0101_0000, big_p.as_slice()),
            (9000, 0x0101_0000, big_p.as_slice()),
        ];
        js_u8(&fmp4_fragment(1, base_dts, &samples))
    }).collect();

    eval(&mut p, &format!(r#"
        window.v = document.getElementById('v');
        window.ms = new MediaSource();
        ms.addEventListener('sourceopen', () => {{
            window.sb = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
            sb.appendBuffer({v_init});
        }});
        v.src = URL.createObjectURL(ms);
    "#, v_init = js_u8(&v_init)));
    for _ in 0..4 { p.poll(&mut FixedTextMeasurer); }

    // Append first 5 GOPs ([0.0, 2.5s] = ~50 KiB), seek playhead to 3.2s, then append GOPs 5..10 ([2.5, 5.0s]).
    // GOPs behind playhead get evicted automatically while the GOP covering currentTime (3.2s) stays pinned!
    for (idx, gop_js) in gops.iter().enumerate() {
        if idx == 5 {
            eval(&mut p, "v.currentTime = 3.2;");
            p.poll(&mut FixedTextMeasurer);
        }
        eval(&mut p, &format!("sb.appendBuffer({gop_js});"));
        p.poll(&mut FixedTextMeasurer);
    }
    let start0: f64 = eval(&mut p, "sb.buffered.start(0)").parse().unwrap();
    let end0: f64 = eval(&mut p, "sb.buffered.end(0)").parse().unwrap();
    assert!(start0 > 0.0, "expected oldest GOPs behind playhead to be evicted, got start={start0}");
    assert!(start0 <= 3.2 && end0 >= 4.9, "GOP at currentTime=3.2 must remain buffered: [{start0}, {end0}]");

    // Verify SourceBuffer.remove(0, 3.5) trims buffered cleanly to [3.5, end]!
    eval(&mut p, "sb.remove(0, 3.5);");
    p.poll(&mut FixedTextMeasurer);
    let after_rm_start: f64 = eval(&mut p, "sb.buffered.start(0)").parse().unwrap();
    assert!((after_rm_start - 3.5).abs() < 0.05, "expected remove(0, 3.5) to trim start to ~3.5, got {after_rm_start}");

    // Also test explicit [0, 2.0) -> remove(0, 1.0) -> [1.0, 2.0).
    eval(&mut p, "sb.remove(0, 10.0);");
    p.poll(&mut FixedTextMeasurer);
    for gop_js in &gops[0..4] {
        eval(&mut p, &format!("sb.appendBuffer({gop_js});"));
        p.poll(&mut FixedTextMeasurer);
    }
    eval(&mut p, "sb.remove(0, 1.0);");
    p.poll(&mut FixedTextMeasurer);
    let rm1_start: f64 = eval(&mut p, "sb.buffered.start(0)").parse().unwrap();
    let rm1_end: f64 = eval(&mut p, "sb.buffered.end(0)").parse().unwrap();
    assert!((rm1_start - 1.0).abs() < 0.05 && rm1_end >= 1.9, "expected [1.0, ~2.0], got [{rm1_start}, {rm1_end}]");

    // Overflowing the pinned window around currentTime=1.5s (> 64 KiB) MUST throw QuotaExceededError!
    eval(&mut p, "v.currentTime = 1.5;");
    p.poll(&mut FixedTextMeasurer);
    let err_name = eval(&mut p, r#"
        try {
            sb.appendBuffer(new Uint8Array(70 * 1024));
            'NO_THROW';
        } catch (e) {
            e.name;
        }
    "#);
    assert_eq!(err_name, "QuotaExceededError");
}

// ----- Required Test 4: mse_encrypted_stream_clean_rejection -----

#[test]
fn temporary_clear_key_session_keeps_keys_and_events_scoped_to_the_session() {
    let mut p = make_session(MockBackend::hw_full(), "<video id='v'></video>");
    eval(&mut p, r#"
        var log = [], v = document.querySelector('video'), session;
        const type = 'audio/webm; codecs="opus"', config = {
            initDataTypes: ['unknown', 'keyids'], audioCapabilities: [{contentType:type}]
        };
        const encode = obj => new TextEncoder().encode(JSON.stringify(obj));
        (async () => {
            const access = await navigator.requestMediaKeySystemAccess('org.w3.clearkey', [{}, config]);
            config.audioCapabilities.length = 0;
            access.getConfiguration().initDataTypes.pop();
            log.push(access.keySystem, access.getConfiguration().initDataTypes.join(), access.getConfiguration().audioCapabilities[0].contentType === type);
            const keys = await access.createMediaKeys();
            await v.setMediaKeys(keys);
            v.load();
            log.push(v.mediaKeys === keys);
            session = keys.createSession();
            const message = new Promise(resolve => session.onmessage = resolve);
            await session.generateRequest('keyids', encode({kids:['AQI']}));
            const event = await message;
            log.push(event instanceof MediaKeyMessageEvent, event.messageType, JSON.parse(new TextDecoder().decode(event.message)).kids[0]);
            const changed = new Promise(resolve => session.onkeystatuseschange = resolve);
            const item = {kty:'oct', kid:'AQI', k:'AAECAwQFBgcICQoLDA0ODw'};
            try { await session.update(encode({keys:[item, {}]})); } catch (e) { log.push(e.name, session.keyStatuses.size); }
            await session.update(encode({keys:[item]}));
            await changed;
            log.push(session.keyStatuses.get(new Uint8Array([0,1,2]).subarray(1)), keys.createSession().keyStatuses.size);
            await session.remove();
            log.push(session.keyStatuses.size);
            await session.close();
            log.push(await session.closed);
            try { await session.update(encode({keys:[item]})); } catch (e) { log.push(e.name); }
            await v.setMediaKeys(null);
            log.push(v.mediaKeys === null);
        })().catch(e => log.push('error', String(e)));
    "#);
    p.collect_garbage();
    p.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(1));
    assert_eq!(eval(&mut p, "log.join()"),
        "org.w3.clearkey,keyids,true,true,true,license-request,AQI,TypeError,0,usable,0,0,closed-by-application,InvalidStateError,true");
}

#[test]
fn eme_arguments_and_secure_context_exposure() {
    let mut p = make_session(MockBackend::hw_full(), "<video></video>");
    eval(&mut p, r#"
        var failures;
        Promise.all([['', [{}]], ['x', []], ['x', [{}]], ['org.w3.clearkey', [{persistentState:'never'}]],
                     ['org.w3.clearkey', [{audioCapabilities:[{contentType:'audio/webm; codecs="unknown"'}]}]]]
            .map(args => navigator.requestMediaKeySystemAccess(...args).then(() => 'ok', e => e.name)))
            .then(r => failures = r.join());
    "#);
    assert_eq!(eval(&mut p, "failures"), "TypeError,TypeError,NotSupportedError,TypeError,NotSupportedError");
    p.handle_command(PageCommand::LoadHtml { base_url: "http://media.test/".into(), html: "<video></video>".into() }, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, r#"
        [typeof navigator.requestMediaKeySystemAccess, typeof MediaKeySession, typeof MediaEncryptedEvent,
         'mediaKeys' in HTMLMediaElement.prototype, typeof HTMLMediaElement.prototype.setMediaKeys].join()
    "#), "undefined,undefined,function,false,undefined");
}

#[test]
fn frame_callbacks_cancel_by_handle_during_delivery_and_keep_new_requests_for_later() {
    let mut p = four_frame_video();
    p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
    eval(&mut p, r#"
        var log = [], cb = () => log.push('same');
        v.requestVideoFrameCallback(() => {
            v.cancelVideoFrameCallback(removed);
            v.requestVideoFrameCallback(() => log.push('next'));
        });
        const removed = v.requestVideoFrameCallback(cb);
        v.requestVideoFrameCallback(cb);
        v.requestVideoFrameCallback(() => log.push('last'));
        v.play();
    "#);
    p.advance_time(Duration::from_millis(250), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "log.join()"), "same,last");
    p.advance_time(Duration::from_millis(250), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "log.join()"), "same,last,next");
    assert_eq!(eval(&mut p, "try { v.cancelVideoFrameCallback() } catch(e) { e.name }"), "TypeError");
}

#[test]
fn media_policy_and_visibility_use_the_owning_document() {
    let mut p = make_session(MockBackend::hw_full(), "<video></video>");
    assert_eq!(eval(&mut p, r#"
        var log = [], f = document.createElement('iframe');
        f.allow = "autoplay 'none'; encrypted-media 'none'";
        document.body.appendChild(f);
        var w = f.contentWindow, child = w.document.createElement('video');
        w.addEventListener('visibilitychange', () => log.push(w.document.visibilityState));
        w.navigator.requestMediaKeySystemAccess('org.w3.clearkey', [{}]).catch(e => log.push(e.name));
        child.play().catch(e => log.push(e.name));
        [navigator.getAutoplayPolicy(document.querySelector('video')), w.navigator.getAutoplayPolicy(child),
         navigator.getAutoplayPolicy('audiocontext')].join()
    "#), "allowed,disallowed,disallowed");
    for visible in [false, false, true] { p.set_visibility(visible, &mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "log.join()"), "SecurityError,NotAllowedError,hidden,visible");
}

#[test]
fn mse_encrypted_stream_clean_rejection() {
    let backend = MockBackend::hw_full();
    let mut p = make_session(backend.clone(), "<video id='v'></video>");

    // Part 1: navigator.requestMediaKeySystemAccess rejects cleanly with NotSupportedError.
    eval(&mut p, r#"
        window.emeErr = null;
        navigator.requestMediaKeySystemAccess('com.widevine.alpha', [{}])
            .then(() => { window.emeErr = 'UNEXPECTED_RESOLVE'; })
            .catch(e => { window.emeErr = e.name; });
    "#);
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "window.emeErr"), "NotSupportedError");

    // Part 2: Appending an `encv` init segment fails before there is metadata, so the element reports
    // MEDIA_ERR_SRC_NOT_SUPPORTED (code 4), closes the source and sends ZERO packets to the decoder.
    let enc_init = fmp4_init(&[(1, fmp4_trak(1, b"vide", 90_000, 640, 360, encv_entry(640, 360)), 3000)], 2000);
    eval(&mut p, &format!(r#"
        window.sbEvs = [];
        window.v = document.getElementById('v');
        window.ms = new MediaSource();
        ms.addEventListener('sourceopen', () => {{
            window.sb = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
            sb.addEventListener('error', () => sbEvs.push('error'));
            sb.addEventListener('updateend', () => sbEvs.push('updateend'));
            sb.appendBuffer({enc});
        }});
        v.src = URL.createObjectURL(ms);
    "#, enc = js_u8(&enc_init)));
    for _ in 0..4 { p.poll(&mut FixedTextMeasurer); }

    assert_eq!(eval(&mut p, "sbEvs.join(',')"), "error,updateend");
    assert_eq!(eval(&mut p, "v.error ? v.error.code : 0"), "4");
    assert_eq!(eval(&mut p, "[ms.readyState, ms.sourceBuffers.length].join()"), "closed,0");
    let st = backend.0.lock().unwrap();
    assert_eq!(st.pushed_video.len(), 0);
    assert_eq!(st.pushed_audio.len(), 0);
}

// ----- Required Test 5: video_object_fit_poster_and_nv12_paint -----

#[test]
fn video_object_fit_poster_and_nv12_paint() {
    let backend = MockBackend::hw_full();
    let poster_url = format!("data:image/png;base64,{}", b64(RED_1X1_PNG));
    let html = format!(
        "<body style='margin:0;background:#000'>\
         <video id='v' style='display:block;width:200px;height:200px;object-fit:cover;border-radius:12px' poster='{poster_url}'></video>\
         </body>"
    );
    let mut p = make_session(backend, &html);
    p.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));

    // Before first video frame: DisplayList contains poster DrawImage!
    let dl_before = p.display_list().expect("display list before video frame").clone();
    assert!(
        dl_before.items.iter().any(|i| matches!(i, DisplayItem::DrawImage { .. })),
        "expected poster DrawImage before first video frame, items={:?}", dl_before.items
    );

    // Feed a 160x80 NV12 solid-green video frame (2:1 aspect ratio -> object-fit:cover inside 200x200 => rect(-100, 0, 400, 200)).
    let v_init = fmp4_init(&[(1, fmp4_trak(1, b"vide", 90_000, 160, 80, avc1_entry(160, 80)), 3000)], 1000);
    let idr = avcc_sample(32, 0x65);
    let v_frag = fmp4_fragment(1, 0, &[(3000, 0x0200_0000, idr.as_slice())]);
    let (_, mut evs) = eval_events(&mut p, &format!(r#"
        window.v = document.getElementById('v');
        window.ms = new MediaSource();
        ms.addEventListener('sourceopen', () => {{
            window.sb = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
            sb.appendBuffer({stream});
        }});
        v.src = URL.createObjectURL(ms);
    "#, stream = js_u8(&[v_init, v_frag].concat())));
    for _ in 0..4 { evs.extend(p.poll(&mut FixedTextMeasurer)); }

    let frames = extract_video_frames(&evs);
    assert!(!frames.is_empty(), "expected PutVideoFrame after decoding first frame");
    let (handle, frame) = &frames[0];

    let dl = p.display_list().expect("display list after video frame");
    let mut saw_clip = false;
    let mut saw_video = None;
    let mut saw_pop = false;
    for item in &dl.items {
        match item {
            DisplayItem::PushClip { radii, .. } if (radii.tl - 12.0).abs() < 0.5 => saw_clip = true,
            DisplayItem::DrawVideo { rect, video } if *video == *handle => saw_video = Some(*rect),
            DisplayItem::PopClip if saw_video.is_some() => saw_pop = true,
            _ => {}
        }
    }
    assert!(saw_clip && saw_pop, "expected PushClip(radii=12) + PopClip around DrawVideo");
    let vr = saw_video.expect("expected DisplayItem::DrawVideo");
    assert!((vr.x - (-100.0)).abs() < 1.0 && vr.y.abs() < 1.0 && (vr.width - 400.0).abs() < 1.0 && (vr.height - 200.0).abs() < 1.0,
        "expected object-fit:cover rect=(-100,0,400,200), got {vr:?}");

    // Software rasterizer renders the NV12 video frame and respects the rounded clip!
    let mut res = SoftwareResources::default();
    res.put_video_frame(*handle, frame);
    let fb = rasterize_display_list(dl, &res);
    let center = fb.pixel(100, 100);
    let corner = fb.pixel(0, 0);
    assert!(center.g > 200 && center.r < 40 && center.b < 40, "expected green NV12 center pixel, got {center:?}");
    assert_eq!(corner, Color::rgb(0, 0, 0), "expected black clipped corner at (0,0), got {corner:?}");
}

// ----- Required Test 6: youtube_dash_probe_selects_clear_hw_codec_pair -----

#[test]
fn youtube_dash_probe_selects_clear_hw_codec_pair() {
    let backend = MockBackend::hw_full(); // H.264 HW + VP9 HW + AAC + Opus; AV1 unsupported!
    let mut p = make_session(backend.clone(), "<video id='v'></video><canvas id='c' width='64' height='36'></canvas>");

    let v_init = fmp4_init(&[(1, fmp4_trak(1, b"vide", 90_000, 640, 360, avc1_entry(640, 360)), 3000)], 3000);
    let a_init = fmp4_init(&[(2, fmp4_trak(2, b"soun", 48_000, 0, 0, opus_fmp4_entry()), 960)], 3000);
    let idr = avcc_sample(48, 0x65);
    let pfr = avcc_sample(24, 0x41);
    let make_v_seg = |sec: u64| {
        let s: Vec<(u32, u32, &[u8])> = (0..30)
            .map(|i| if i == 0 { (3000, 0x0200_0000, idr.as_slice()) } else { (3000, 0x0101_0000, pfr.as_slice()) })
            .collect();
        js_u8(&fmp4_fragment(1, sec * 90_000, &s))
    };
    let a_pkt = [0xFCu8; 20];
    let make_a_seg = |sec: u64| {
        let s: Vec<(u32, u32, &[u8])> = (0..50).map(|_| (960, 0x0001_0000, a_pkt.as_slice())).collect();
        js_u8(&fmp4_fragment(2, sec * 48_000, &s))
    };

    eval(&mut p, &format!(r#"
        window.probe = {{}};
        navigator.requestMediaKeySystemAccess('com.widevine.alpha', [{{}}])
            .catch(e => {{ probe.eme = e.name; }});
        probe.avc1 = MediaSource.isTypeSupported('video/mp4; codecs="avc1.64001f"');
        probe.vp09 = MediaSource.isTypeSupported('video/mp4; codecs="vp09.00.41.08"');
        probe.av01 = MediaSource.isTypeSupported('video/mp4; codecs="av01.0.08M.08"');
        probe.aac = MediaSource.isTypeSupported('audio/mp4; codecs="mp4a.40.2"');
        probe.opus = MediaSource.isTypeSupported('audio/webm; codecs="opus"');
        navigator.mediaCapabilities.decodingInfo({{
            type: 'media-source',
            video: {{ contentType: 'video/mp4; codecs="avc1.64001f"', width: 1920, height: 1080, bitrate: 4000000, framerate: 30 }},
            audio: {{ contentType: 'audio/mp4; codecs="opus"', channels: 2, samplerate: 48000 }}
        }}).then(r => {{ probe.hwCap = [r.supported, r.smooth, r.powerEfficient].join(','); }});
        navigator.mediaCapabilities.decodingInfo({{
            type: 'media-source',
            video: {{ contentType: 'video/mp4; codecs="av01.0.08M.08"', width: 1920, height: 1080, bitrate: 4000000, framerate: 30 }}
        }}).then(r => {{ probe.av1Cap = r.supported; }});

        window.v = document.getElementById('v');
        window.ms = new MediaSource();
        const url = URL.createObjectURL(ms);
        const vSegs = [{v0}, {v1}, {v2}];
        const aSegs = [{a0}, {a1}, {a2}];
        ms.addEventListener('sourceopen', () => {{
            URL.revokeObjectURL(url);
            window.vsb = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
            window.asb = ms.addSourceBuffer('audio/mp4; codecs="opus"');
            let vi = 0, ai = 0;
            vsb.addEventListener('updateend', () => {{ if (vi < vSegs.length) vsb.appendBuffer(vSegs[vi++]); }});
            asb.addEventListener('updateend', () => {{ if (ai < aSegs.length) asb.appendBuffer(aSegs[ai++]); }});
            vsb.appendBuffer({v_init});
            asb.appendBuffer({a_init});
        }});
        v.src = url;
    "#, v_init = js_u8(&v_init), a_init = js_u8(&a_init),
        v0 = make_v_seg(0), v1 = make_v_seg(1), v2 = make_v_seg(2),
        a0 = make_a_seg(0), a1 = make_a_seg(1), a2 = make_a_seg(2)));
    for _ in 0..12 { p.poll(&mut FixedTextMeasurer); }

    assert_eq!(eval(&mut p, "[probe.eme,probe.avc1,probe.vp09,probe.av01,probe.aac,probe.opus,probe.hwCap,probe.av1Cap].join('|')"),
        "NotSupportedError|true|true|false|true|true|true,true,true|false");

    // Play briefly, seek mid-stream (1.0s), verify quality counters & canvas.drawImage(video) produces green pixels!
    eval(&mut p, "v.play();");
    for i in 1..=10 {
        backend.set_audio_clock(i * 33_333_333, false);
        p.advance_time(Duration::from_nanos(33_333_333), true, &mut FixedTextMeasurer);
    }
    eval(&mut p, "v.currentTime = 1.0;");
    for _ in 0..4 { p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer); }

    let tot: u32 = eval(&mut p, "v.getVideoPlaybackQuality().totalVideoFrames").parse().unwrap();
    let drop: u32 = eval(&mut p, "v.getVideoPlaybackQuality().droppedVideoFrames").parse().unwrap();
    assert!(tot > 0 && drop == 0, "expected totalVideoFrames>0 && dropped==0, got tot={tot}, drop={drop}");

    let px = eval(&mut p, r#"
        const ctx = document.getElementById('c').getContext('2d');
        ctx.drawImage(v, 0, 0, 64, 36);
        const d = ctx.getImageData(32, 18, 1, 1).data;
        [d[0], d[1], d[2], d[3]].join(',');
    "#);
    let rgba: Vec<u8> = px.split(',').map(|s| s.parse().unwrap()).collect();
    assert!(rgba[1] > 200 && rgba[3] == 255, "expected non-black green pixel from drawImage(video), got {rgba:?}");
}

// ----- Required Test 7: av_clock_drift_stays_within_frame_budget -----

#[test]
fn av_clock_drift_stays_within_frame_budget() {
    let backend = MockBackend::hw_full();
    let mut p = make_session(backend.clone(), "<video id='v'></video>");

    let v_init = fmp4_init(&[(1, fmp4_trak(1, b"vide", 90_000, 640, 360, avc1_entry(640, 360)), 3000)], 5000);
    let a_init = fmp4_init(&[(2, fmp4_trak(2, b"soun", 48_000, 0, 0, opus_fmp4_entry()), 960)], 5000);
    let idr = avcc_sample(32, 0x65);
    let pfr = avcc_sample(20, 0x41);
    let v_samples: Vec<(u32, u32, &[u8])> = (0..150)
        .map(|i| if i % 30 == 0 { (3000, 0x0200_0000, idr.as_slice()) } else { (3000, 0x0101_0000, pfr.as_slice()) })
        .collect();
    let a_pkt = [0xFCu8; 16];
    let a_samples: Vec<(u32, u32, &[u8])> = (0..250).map(|_| (960, 0x0001_0000, a_pkt.as_slice())).collect();

    eval(&mut p, &format!(r#"
        window.stalls = 0;
        window.v = document.getElementById('v');
        v.addEventListener('waiting', () => stalls++);
        window.ms = new MediaSource();
        ms.addEventListener('sourceopen', () => {{
            const vsb = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
            const asb = ms.addSourceBuffer('audio/mp4; codecs="opus"');
            vsb.appendBuffer({v_stream});
            asb.appendBuffer({a_stream});
        }});
        v.src = URL.createObjectURL(ms);
    "#, v_stream = js_u8(&[v_init, fmp4_fragment(1, 0, &v_samples)].concat()),
        a_stream = js_u8(&[a_init, fmp4_fragment(2, 0, &a_samples)].concat())));
    for _ in 0..8 { p.poll(&mut FixedTextMeasurer); }
    eval(&mut p, "ms.endOfStream(); v.play();");

    // Step 5s at ~60 Hz wall ticks while audio clock drifts +0.5% first half and -0.5% second half (+ small jitter).
    let tick_ns: i64 = 16_666_667;
    let mut audio_ns: i64 = 0;
    let mut presented = 0usize;
    let mut max_err_ms = 0.0f64;
    for step in 1..=305 {
        let rate = if step <= 150 { 1.005 } else { 0.995 };
        let jitter = if step % 3 == 0 { 1_500_000 } else if step % 3 == 1 { -1_500_000 } else { 0 };
        audio_ns = (audio_ns + (tick_ns as f64 * rate) as i64 + jitter).max(0);
        backend.set_audio_clock(audio_ns, audio_ns >= 5_000_000_000);
        let evs = p.advance_time(Duration::from_nanos(tick_ns as u64), true, &mut FixedTextMeasurer);
        for (_, f) in extract_video_frames(&evs) {
            presented += 1;
            let err_ms = (f.pts_ns - audio_ns).abs() as f64 / 1e6;
            max_err_ms = max_err_ms.max(err_ms);
        }
    }
    assert!(presented >= 145, "expected >=145 frames presented over 5s, got {presented}");
    assert!(max_err_ms <= 25.0, "max A/V drift {max_err_ms:.2} ms exceeded 25 ms frame budget");
    assert_eq!(eval(&mut p, "stalls"), "0", "spurious waiting stalls during buffered playback");

    // The sound device reports a new played PTS on its callback. A decoder
    // refill in between changes only the queue depth, not the playback clock.
    eval(&mut p, "v.currentTime = 1; v.play()");
    p.poll(&mut FixedTextMeasurer);
    backend.set_audio_clock(1_000_000_000, false);
    p.advance_time(Duration::from_millis(8), true, &mut FixedTextMeasurer);
    let first: f64 = eval(&mut p, "v.currentTime").parse().unwrap();
    p.advance_time(Duration::from_millis(8), true, &mut FixedTextMeasurer);
    let before_refill: f64 = eval(&mut p, "v.currentTime").parse().unwrap();
    backend.0.lock().unwrap().buffered_audio_frames = 960;
    p.advance_time(Duration::from_millis(8), true, &mut FixedTextMeasurer);
    let after_refill: f64 = eval(&mut p, "v.currentTime").parse().unwrap();
    assert!(after_refill >= before_refill && after_refill - first >= 0.015,
        "clock near 1 s with no new played samples: {first:.3}, {before_refill:.3}, {after_refill:.3}");
}

// ----- Required Test 8: youtube_player_platform_apis_smoke -----

#[test]
fn youtube_player_platform_apis_smoke() {
    let backend = MockBackend::hw_full();
    let mut p = make_session(backend, "<div id='box'><video id='v'></video></div>");

    // Performance marks/measures, Fullscreen, PiP, MediaSession, TextTrackList, AudioContext.
    eval(&mut p, r#"
        window.res = {};
        res.timeOriginOk = performance.timeOrigin > 0;
        const startMark = performance.mark('start');
        performance.mark('end', { startTime: startMark.startTime + 25 });
        const m = performance.measure('dur', 'start', 'end');
        res.measureDur = Math.round(m.duration);
        res.byName = performance.getEntriesByName('dur').length;
        res.marks = performance.getEntriesByType('mark').length;
        performance.clearMarks('start');
        performance.clearMeasures();
        res.afterClear = performance.getEntriesByType('measure').length;

        res.vis = [];
        document.addEventListener('visibilitychange', () => res.vis.push(document.visibilityState + ':' + document.hidden));

        const box = document.getElementById('box');
        window.v = document.getElementById('v');
        res.fsChanges = 0;
        document.addEventListener('fullscreenchange', () => res.fsChanges++);
        res.fsEnabled = document.fullscreenEnabled;
        box.requestFullscreen().then(() => { res.fsElOk = (document.fullscreenElement === box); });

        res.pipEnabled = document.pictureInPictureEnabled;
        res.pipEl = document.pictureInPictureElement;
        v.requestPictureInPicture().catch(e => { res.pipErr = e.name; });

        navigator.mediaSession.metadata = new MediaMetadata({ title: 'Demo', artist: 'Makepad' });
        navigator.mediaSession.playbackState = 'playing';
        navigator.mediaSession.setActionHandler('play', () => {});
        navigator.mediaSession.setPositionState({ duration: 60, position: 10, playbackRate: 1 });
        res.msMeta = navigator.mediaSession.metadata.title + '/' + navigator.mediaSession.playbackState;

        res.tracks0 = v.textTracks.length;
        const tt = v.addTextTrack('captions', 'English', 'en');
        res.ttKind = tt.kind;

        const ac = new AudioContext();
        const gain = ac.createGain();
        const an = ac.createAnalyser();
        const src = ac.createMediaElementSource(v);
        src.connect(gain); gain.connect(an); an.connect(ac.destination);
        res.gainVal = gain.gain.value;
    "#);
    p.poll(&mut FixedTextMeasurer);

    // Visibility transitions + exitFullscreen + requestVideoFrameCallback.
    p.set_visibility(false, &mut FixedTextMeasurer);
    p.set_visibility(true, &mut FixedTextMeasurer);
    eval(&mut p, "document.exitFullscreen().then(() => { res.fsExited = (document.fullscreenElement === null); });");
    p.poll(&mut FixedTextMeasurer);

    let v_init = fmp4_init(&[(1, fmp4_trak(1, b"vide", 90_000, 320, 180, avc1_entry(320, 180)), 3000)], 1000);
    let idr = avcc_sample(32, 0x65);
    let v_frag = fmp4_fragment(1, 0, &[(3000, 0x0200_0000, idr.as_slice())]);
    eval(&mut p, &format!(r#"
        v.requestVideoFrameCallback((now, meta) => {{
            res.vfc = [meta.width, meta.height, meta.presentedFrames].join('x');
        }});
        const ms = new MediaSource();
        ms.addEventListener('sourceopen', () => {{
            const sb = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
            sb.appendBuffer({stream});
        }});
        v.src = URL.createObjectURL(ms);
    "#, stream = js_u8(&[v_init, v_frag].concat())));
    for _ in 0..6 { p.poll(&mut FixedTextMeasurer); }

    assert_eq!(eval(&mut p, r#"[
        res.timeOriginOk, res.measureDur, res.byName, res.marks, res.afterClear,
        res.vis.join('|'), res.fsEnabled, res.fsElOk, res.fsExited, res.fsChanges >= 2,
        res.pipEnabled, res.pipEl === null, res.pipErr,
        res.msMeta, res.tracks0, res.ttKind, res.gainVal, res.vfc
    ].join(';')"#),
        "true;25;1;2;0;hidden:true|visible:false;true;true;true;true;false;true;NotSupportedError;Demo/playing;0;captions;1;320x180x1");
}

// ----- Media element, MSE and MediaCapabilities conformance -----

/// A 16x16 AVC init segment, and a fragment of keyframes `dur_ms` long from `at_ms`.
fn small_init() -> Vec<u8> {
    fmp4_init(&[(1, fmp4_trak(1, b"vide", 1000, 16, 16, avc1_entry(16, 16)), 250)], 1000)
}
fn small_frames(at_ms: u64, count: usize, dur_ms: u32) -> Vec<u8> {
    let idr = avcc_sample(16, 0x65);
    let samples: Vec<(u32, u32, &[u8])> = (0..count).map(|_| (dur_ms, 0x0200_0000, idr.as_slice())).collect();
    fmp4_fragment(1, at_ms, &samples)
}

#[test]
fn media_source_opens_one_decoder_after_all_tracks_are_known() {
    let backend = MockBackend::hw_full();
    let mut p = make_session(backend.clone(), "<video id='v'></video>");
    eval(&mut p, r#"
        window.v = document.getElementById('v'); window.ms = new MediaSource();
        ms.onsourceopen = () => {
            window.sb = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
        };
        v.src = URL.createObjectURL(ms);
        v.play();
    "#);
    for _ in 0..3 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "[ms.readyState,v.readyState].join()"), "open,0");
    assert_eq!(backend.0.lock().unwrap().sessions_created, 0);
    eval(&mut p, &format!("sb.appendBuffer({})", js_u8(&small_init())));
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "v.readyState"), "1");
    assert_eq!(backend.0.lock().unwrap().sessions_created, 1);
    let data = [small_init(), small_frames(0, 4, 250)].concat();
    eval(&mut p, &format!("sb.appendBuffer({})", js_u8(&data)));
    p.poll(&mut FixedTextMeasurer);
    let state = backend.0.lock().unwrap();
    assert_eq!(state.sessions_created, 1);
    assert_eq!(state.pushed_video.len(), 4);
    assert!(state.playing);
}

#[test]
fn current_time_and_fast_seek_have_distinct_pre_metadata_behavior() {
    let mut p = make_session(MockBackend::hw_full(), "<video id='v'></video>");
    assert_eq!(eval(&mut p, &format!(r#"
        var v = document.querySelector('video'), ms = new MediaSource(), seeks = 0;
        v.onseeking = () => seeks++;
        const out = [];
        for (const invalid of [NaN, Infinity, undefined]) {{
            try {{ v.fastSeek(invalid); }} catch (e) {{ out.push(e.name); }}
        }}
        const setTime = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, 'currentTime').set;
        for (const op of [v.fastSeek, setTime]) {{
            try {{ op.call({{}}, {{valueOf() {{ throw 'coerced'; }} }}); }} catch (e) {{ out.push(e.name); }}
        }}
        v.currentTime = -2;
        out.push(v.currentTime);
        v.currentTime = 1 / 3;
        v.fastSeek(.75);
        ms.onsourceopen = () => ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"').appendBuffer({});
        v.src = URL.createObjectURL(ms);
        out.push(v.currentTime === 1 / 3, v.seeking);
        out.join()
    "#, js_u8(&[small_init(), small_frames(0, 4, 250)].concat()))), "TypeError,TypeError,TypeError,TypeError,TypeError,-2,true,false");
    for _ in 0..3 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "[seeks,v.seeking,Math.round(v.currentTime*1000)].join()"), "1,false,333");
    assert_eq!(eval(&mut p, "v.currentTime = 7 / 3; v.currentTime === 7 / 3"), "true");
    assert_eq!(eval(&mut p, "v.currentTime"), "1", "the decoder target is clamped at the next media step");
}

#[test]
fn unbounded_init_waits_for_a_seekable_range_and_preserves_script_endpoints() {
    let mut p = make_session(MockBackend::hw_full(), "<video id='v'></video>");
    let init = fmp4_init(&[(1, fmp4_trak(1, b"vide", 1000, 16, 16, avc1_entry(16, 16)), 250)], 0);
    eval(&mut p, &format!(r#"
        var v = document.querySelector('video'), ms = new MediaSource(), sb, seeks = 0;
        v.onseeking = () => seeks++;
        ms.onsourceopen = () => {{
            sb = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
            sb.appendBuffer({});
        }};
        v.src = URL.createObjectURL(ms);
    "#, js_u8(&init)));
    for _ in 0..3 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "[v.readyState,ms.duration,v.duration,v.seekable.length].join()"), "1,Infinity,Infinity,0");
    eval(&mut p, "v.currentTime = 5");
    assert_eq!(eval(&mut p, "[v.currentTime,v.seeking,seeks].join()"), "0,false,0");
    assert_eq!(eval(&mut p, r#"
        ms.setLiveSeekableRange(1/7, 1/3);
        const live = v.seekable;
        ms.duration = 0;
        const point = v.seekable;
        ms.duration = 1.0000000001;
        sb.remove(ms.duration, Infinity);
        [live.start(0) === 1/7, live.end(0) === 1/3, point.length, point.end(0),
            v.seekable.end(0) === ms.duration, sb.updating].join()
    "#), "true,true,1,0,true,true");
    eval(&mut p, "var changes = 0; v.addEventListener('durationchange', () => changes++); ms.duration = 1");
    assert_eq!(eval(&mut p, "[v.duration,changes].join()"), "1,1");
}

#[test]
fn ready_state_passes_through_future_data_before_canplaythrough() {
    let mut p = make_session(MockBackend::hw_full(), "<video id='v'></video>");
    eval(&mut p, &format!(r#"
        var v = document.getElementById('v'), ms = new MediaSource(), sb, log = [];
        for (const e of ['seeking','canplay','canplaythrough']) v.addEventListener(e, () => log.push(e));
        v.currentTime = 0.01;
        ms.onsourceopen = () => {{ sb = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"'); sb.appendBuffer({}); }};
        v.src = URL.createObjectURL(ms);
        v.currentTime = 0.02;
        window.early = [v.readyState, v.seeking, v.currentTime, log.length].join('|');
    "#, js_u8(&small_init())));
    // Before metadata there is nothing to seek: the position is only where playback starts.
    assert_eq!(eval(&mut p, "early"), "0|false|0.02|0");
    for _ in 0..3 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "[v.readyState, v.seeking, log].join('|')"), "1|true|seeking");
    eval(&mut p, &format!("sb.appendBuffer({})", js_u8(&small_frames(0, 1, 50))));
    for _ in 0..3 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "[v.readyState, v.seeking, log].join('|')"), "3|false|seeking,canplay");
    eval(&mut p, &format!("sb.appendBuffer({})", js_u8(&small_frames(50, 4, 50))));
    for _ in 0..3 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "[v.readyState, log].join('|')"), "4|seeking,canplay,canplaythrough");
}

#[test]
fn load_emits_abort_and_emptied_and_seeks_clamp_to_seekable() {
    let mut p = four_frame_video();
    eval(&mut p, "var log = []; for (const e of ['abort','emptied','loadstart']) v.addEventListener(e, () => log.push(e)); v.currentTime = 50");
    assert_eq!(eval(&mut p, "v.currentTime"), "1", "clamped to the duration");
    eval(&mut p, "v.removeAttribute('src'); v.load()");
    p.poll(&mut FixedTextMeasurer);
    // The second load finds an empty element.
    assert_eq!(eval(&mut p, "log.join()"), "abort,emptied");

    eval(&mut p, r#"
        var live = new MediaSource();
        live.onsourceopen = () => {
            live.duration = Infinity;
            live.setLiveSeekableRange(10, 20);
        };
        v.src = URL.createObjectURL(live);
    "#);
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.seekable.length, v.seekable.start(0), v.seekable.end(0)].join()"), "1,10,20", "a live source seeks within its live seekable range");
}

#[test]
fn relative_media_urls_resolve_against_the_owner_document() {
    let mut p = PageSession::new(Size::new(320.0, 200.0), RuntimeConfig::default());
    p.handle_command(PageCommand::LoadHtml { base_url: "https://media.test/a/b".into(),
        html: "<base href='https://cdn.test/v/'><video id='v' poster='p.png'></video>".into() }, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "document.getElementById('v').poster"), "https://cdn.test/v/p.png");
    assert_eq!(eval(&mut p, "var f = document.createElement('iframe'); document.body.appendChild(f);
        var d = f.contentDocument, b = d.createElement('base'); b.href = 'https://frame.test/x/'; d.head.appendChild(b);
        var inner = d.createElement('video'); d.body.appendChild(inner); inner.poster = 'q.png'; inner.poster"),
        "https://frame.test/x/q.png");
}

#[test]
fn a_seek_without_a_decoder_completes() {
    let backend = MockBackend::hw_full();
    backend.0.lock().unwrap().no_sessions = true;
    let mut p = make_session(backend, "<video id='v'></video>");
    let media = [small_init(), small_frames(0, 4, 250)].concat();
    eval(&mut p, &format!(r#"
        var v = document.getElementById('v'), ms = new MediaSource(), seeked = 0;
        const media = {};
        v.onseeked = () => seeked++;
        ms.onsourceopen = () => ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"').appendBuffer(media);
        v.src = URL.createObjectURL(ms);
    "#, js_u8(&media)));
    for _ in 0..3 { p.poll(&mut FixedTextMeasurer); }
    eval(&mut p, "v.currentTime = 0.5");
    for _ in 0..3 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "[v.seeking, v.currentTime, seeked].join()"), "false,0.5,1");
}

#[test]
fn media_objects_belong_to_the_realm_that_made_them() {
    let mut p = make_session(MockBackend::hw_full(), "<video></video>");
    assert_eq!(eval(&mut p, "var f = document.createElement('iframe'); document.body.appendChild(f);
        var w = f.contentWindow, ms = new w.MediaSource();
        [ms.sourceBuffers instanceof w.SourceBufferList, ms.activeSourceBuffers instanceof w.SourceBufferList,
         new w.ReadableStream().getReader() instanceof w.ReadableStreamDefaultReader].join()"), "true,true,true");
}

#[test]
fn source_buffers_activate_change_type_and_truncate_with_duration() {
    let mut p = make_session(MockBackend::hw_full(), "<video id='v'></video>");
    let media = [small_init(), small_frames(0, 8, 250)].concat();
    eval(&mut p, &format!(r#"
        var v = document.getElementById('v'), ms = new MediaSource(), sb, log = [];
        const media = {};
        ms.onsourceopen = () => {{
            sb = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
            ms.activeSourceBuffers.onaddsourcebuffer = () => log.push('active');
            log.push(ms.sourceBuffers.length + '/' + ms.activeSourceBuffers.length);
            sb.appendBuffer(media);
        }};
        v.src = URL.createObjectURL(ms);
    "#, js_u8(&media)));
    for _ in 0..3 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "[log, ms.activeSourceBuffers.length, ms.activeSourceBuffers[0] === sb, ms.duration, sb.buffered.end(0)].join()"),
        "1/0,active,1,true,2,2");

    assert_eq!(eval(&mut p, r#"
        try { ms.duration = 1.75 - 1e-10; } catch (e) { e.name }
    "#), "InvalidStateError");
    assert_eq!(eval(&mut p, r#"
        const err = (() => { try { ms.duration = 1; return 'ok'; } catch (e) { return e.name; } })();
        ms.duration = 1.85;
        [err, ms.duration].join()
    "#), "InvalidStateError,2");
    eval(&mut p, "v.currentTime = 1.5; sb.remove(1, 2);");
    for _ in 0..3 { p.poll(&mut FixedTextMeasurer); }
    eval(&mut p, "ms.duration = 1;");
    assert_eq!(eval(&mut p, "[ms.duration, sb.buffered.end(0), v.currentTime].join()"), "1,1,1");

    assert_eq!(eval(&mut p, r#"
        const name = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        ms.onsourceopen = null; // reopening fires it again
        ms.endOfStream();
        sb.timestampOffset = 1;
        const reopened = ms.readyState;
        [reopened, name(() => sb.changeType('')), name(() => sb.changeType('video/x-none')),
         name(() => sb.changeType('video/webm; codecs="vp9"')), sb.buffered.length].join()
    "#), "open,TypeError,NotSupportedError,ok,1");

    assert_eq!(eval(&mut p, r#"
        const fired = [];
        for (const e of ['abort','updateend']) sb.addEventListener(e, () => fired.push(e + ':' + sb.updating));
        sb.appendBuffer(new Uint8Array(1));
        ms.removeSourceBuffer(sb);
        'removed'
    "#), "removed");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[fired, sb.updating, ms.activeSourceBuffers.length].join()"), "abort:false,updateend:false,false,0");

    assert_eq!(eval(&mut p, r#"
        window.other = ms.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
        v.removeAttribute('src'); v.load();
        name(() => other.remove(0, 1))
    "#), "InvalidStateError");
}

#[test]
fn an_audio_only_buffer_has_the_audio_quota_from_its_first_append() {
    let config = RuntimeConfig {
        media_backend: Some(Arc::new(MockBackend::hw_full())),
        max_audio_buffer_bytes: 16 << 20,
        ..RuntimeConfig::default()
    };
    let mut p = PageSession::new(Size::new(800.0, 600.0), config);
    p.handle_command(PageCommand::LoadHtml {
        base_url: "https://media.test/watch".into(), html: "<video id='v'></video>".into(),
    }, &mut FixedTextMeasurer);
    eval(&mut p, r#"
        var ms = new MediaSource(), result;
        ms.onsourceopen = () => {
            const sb = ms.addSourceBuffer('audio/mp4; codecs="opus"');
            try { sb.appendBuffer(new Uint8Array(17 << 20)); result = 'ok'; } catch (e) { result = e.name; }
        };
        document.getElementById('v').src = URL.createObjectURL(ms);
    "#);
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "result"), "QuotaExceededError");
}

#[test]
fn media_capabilities_and_metadata_interfaces() {
    let mut p = make_session(MockBackend::hw_full(), "<video></video>");
    eval(&mut p, r#"
        var out = {};
        const audio = { contentType: 'audio/webm; codecs="opus"' };
        navigator.mediaCapabilities.encodingInfo({ type: 'record', audio }).then(r => out.enc = [r.supported, r.configuration.type]);
        navigator.mediaCapabilities.decodingInfo({ type: 'file', audio }).then(r => out.dec = r.configuration.audio !== audio
            && r.configuration.audio.contentType === audio.contentType);
        navigator.mediaCapabilities.decodingInfo({ type: 'record', audio }).catch(e => out.type = e.name);
        navigator.mediaCapabilities.decodingInfo({ type: 'file' }).catch(e => out.none = e.name);
        navigator.mediaCapabilities.decodingInfo({ type: 'file', video: { contentType: 'video/webm' } }).catch(e => out.video = e.name);
        navigator.mediaCapabilities.encodingInfo({ type: 'file', audio }).catch(e => out.encType = e.name);
    "#);
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "JSON.stringify(out)"),
        r#"{"enc":[false,"record"],"dec":true,"type":"TypeError","none":"TypeError","video":"TypeError","encType":"TypeError"}"#);
    assert_eq!(eval(&mut p, r#"
        class Track extends MediaMetadata {}
        const meta = new MediaMetadata({ title: 't' });
        [meta instanceof MediaMetadata, new Track() instanceof Track, meta.title,
         navigator.mediaSession instanceof MediaSession, typeof window.MediaSession].join()
    "#), "true,true,t,true,function");
}

#[test]
fn media_session_and_fullscreen_members_check_their_receiver() {
    let mut p = make_session(MockBackend::hw_full(), "<video></video><iframe></iframe>");
    let illegal = "TypeError:Illegal invocation";
    assert_eq!(eval(&mut p, r#"
        var thrown = f => { try { f(); return 'nothing'; } catch (e) { return e.name + ':' + e.message; } };
        var S = MediaSession.prototype, forged = Object.create(S), d = Object.getOwnPropertyDescriptor;
        [thrown(() => d(S, 'metadata').get.call(forged)), thrown(() => d(S, 'playbackState').set.call({}, 'playing')),
         thrown(() => S.setActionHandler.call(forged, 'play', null)), thrown(() => S.setPositionState.call({})),
         thrown(() => S.setMicrophoneActive.call(forged, true)), thrown(() => d(Document.prototype, 'fullscreenElement').get.call({})),
         thrown(() => { navigator.mediaSession.playbackState = 'playing'; S.setActionHandler.call(navigator.mediaSession, 'play', null) }),
         thrown(() => S.setCameraActive.call(frames[0].navigator.mediaSession, true)), navigator.mediaSession.playbackState].join('|')
    "#), [illegal, illegal, illegal, illegal, illegal, illegal, "nothing", "nothing", "playing"].join("|"));
    eval(&mut p, r#"
        var exits = [];
        Document.prototype.exitFullscreen.call({}).catch(e => exits.push(e.name + ':' + e.message))
            .then(() => Document.prototype.exitFullscreen.call(document.body)).catch(e => exits.push(e.name));
    "#);
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "exits.join()"), format!("{illegal},TypeError"), "exitFullscreen() rejects for a receiver that is no document");
}

#[test]
fn media_config_converts_optional_members_and_rejects_borrowed_methods() {
    let mut p = make_session(MockBackend::hw_full(), "<video></video>");
    eval(&mut p, r#"
        var caps = navigator.mediaCapabilities, result;
        const audio = {contentType:'audio/webm; codecs="opus"'}, cfg = {type:'media-source', audio};
        const keys = {keySystem:'org.w3.clearkey'};
        Promise.all([
            caps.decodingInfo.call({}, cfg),
            caps.encodingInfo({type:'record',audio:{...audio, samplerate:Symbol()}}),
            caps.decodingInfo({...cfg, audio:{...audio, channels:Symbol()}}),
            caps.decodingInfo({...cfg, keySystemConfiguration:{...keys, sessionTypes:{}}}),
            caps.decodingInfo({...cfg, keySystemConfiguration:{...keys, audio:1}}),
            caps.decodingInfo(cfg)
        ].map(p => p.then(info => info.supported, e => e.name))).then(v => result = v.join());
    "#);
    assert_eq!(eval(&mut p, "result"), "TypeError,TypeError,TypeError,TypeError,TypeError,true");
}

#[cfg(feature = "audio")]
#[test]
fn audio_policy_matches_context_gating_and_offline_render_is_repeatable() {
    let mut p = make_session(MockBackend::hw_full(), "<body>");
    eval(&mut p, r#"
        var samples;
        const live = new AudioContext();
        const latency = live.baseLatency === live.renderQuantumSize / live.sampleRate && live.outputLatency >= 0;
        const run = async () => {
            const ctx = new OfflineAudioContext(1, 4096, 48000);
            const osc = ctx.createOscillator(), compressor = ctx.createDynamicsCompressor(), analyser = ctx.createAnalyser();
            osc.frequency.value = 1000;
            osc.connect(compressor).connect(analyser).connect(ctx.destination);
            osc.start();
            const output = await ctx.startRendering(), window = new Float32Array(analyser.fftSize);
            analyser.getFloatTimeDomainData(window);
            return [output.getChannelData(0), window];
        };
        Promise.all([run(), run()]).then(([[a,w],[b,x]]) => {
            samples = [latency, navigator.getAutoplayPolicy(live), live.state,
                a.some(v => v !== 0), a.every((v,i) => v === b[i]),
                w.every((v,i) => v === x[i] && v === a[i + a.length - w.length])].join();
            live.close();
        });
    "#);
    p.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(1));
    assert_eq!(eval(&mut p, "samples"), "true,disallowed,suspended,true,true,true");
}

#[test]
fn media_capabilities_check_every_member_of_a_configuration() {
    let mut p = make_session(MockBackend::hw_full(), "<video></video>");
    eval(&mut p, r#"
        var bad = [], good = [];
        const video = { contentType: 'video/webm; codecs="vp09.00.10.08"', width: 800, height: 600, bitrate: 3000, framerate: 24 };
        const audio = { contentType: 'audio/webm; codecs="opus"' }, caps = navigator.mediaCapabilities;
        const hdr = { contentType: 'video/webm; codecs="vp09.02.10.10.00.09.16.09.00"', hdrMetadataType: 'smpteSt2086', colorGamut: 'rec2020', transferFunction: 'pq' };
        const bads = [
            ...[-1, 0, Infinity, NaN, '24000/1001'].map(framerate => ({ framerate })),
            ...['video/webm', 'video/webm;', 'fgeoa', 'audio/webm; codecs="opus"', 'video/webm; codecs="vp9, opus"'].map(contentType => ({ contentType })),
            { hdrMetadataType: '' }, { colorGamut: true }, { transferFunction: 3 }, { scalabilityMode: 'L1T2' },
        ].map(change => ({ type: 'file', video: { ...video, ...change } }));
        bads.push({ type: 'file', video, keySystemConfiguration: { keySystem: 'x', audio: {} } }, { type: 'file', video, keySystemConfiguration: {} });
        bads.forEach((c, i) => caps.decodingInfo(c).then(() => bad.push(i), e => { if (!(e instanceof TypeError)) bad.push(i + e.name); }));
        caps.encodingInfo({ type: 'record', video: { ...video, colorGamut: 'srgb' } }).then(() => bad.push('enc'), () => {});
        [{ video, audio }, { video: { ...video, ...hdr } }, { video: { ...video, colorGamut: 'rec2020' } }, { audio: { ...audio, spatialRendering: true } },
         { video: { ...video, width: 1080, height: 1920 } }, { audio: { contentType: 'audio/mpeg' } }]
            .forEach((c, i) => caps.decodingInfo({ type: 'file', ...c }).then(r => good[i] = [r.supported, r.keySystemAccess].join(':')));
        navigator.mediaCapabilities.decodingInfo({ type: 'file', video, keySystemConfiguration: { keySystem: 'org.w3.clearkey' } })
            .then(r => good.push('keys:' + r.supported), e => good.push('keys:' + e.name));
    "#);
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "bad.join()"), "");
    assert_eq!(eval(&mut p, "good.join()"), "true:,true:,false:,false:,true:,true:,keys:false");
}

#[test]
fn media_capabilities_answer_with_a_fresh_converted_configuration() {
    let mut p = make_session(MockBackend::hw_full(), "<video></video>");
    eval(&mut p, r#"
        var out = {}, reads = [];
        const caps = navigator.mediaCapabilities;
        const video = { contentType: 'video/webm; codecs="vp09.00.10.08"', width: '800', height: 600.7, bitrate: 3000.9, framerate: '24', unknown: 1 };
        const audio = new Proxy({ contentType: 'audio/webm; codecs="opus"', samplerate: 48000 },
            { get: (o, key) => { if (typeof key === 'string') reads.push(key); return o[key]; } });
        const cfg = { type: 'file', video, audio, extra: true };
        caps.decodingInfo(cfg).then(r => {
            const c = r.configuration;
            video.width = 1;
            out.plain = [c !== cfg, c.video !== video, c.audio !== audio, JSON.stringify(c), r.keySystemAccess].join('|');
            out.reads = reads.join();
        });
        const keys = { keySystem: 'org.w3.clearkey', sessionTypes: new Set(['temporary']), video: null, other: 1 };
        caps.decodingInfo({ type: 'file', video, keySystemConfiguration: keys })
            .then(r => out.keys = [r.supported, r.keySystemAccess, JSON.stringify(r.configuration.keySystemConfiguration)].join('|'));
    "#);
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "out.plain"), concat!(r#"true|true|true|{"audio":{"contentType":"audio/webm; codecs=\"opus\"","samplerate":48000},"#,
        r#""video":{"bitrate":3000,"contentType":"video/webm; codecs=\"vp09.00.10.08\"","framerate":24,"height":600,"width":800},"type":"file"}|"#));
    assert_eq!(eval(&mut p, "out.reads"), "bitrate,channels,contentType,samplerate,spatialRendering", "members convert in lexicographic order");
    // The demuxers do not decrypt, so an encrypted configuration stays unsupported, its dictionary converted all the same.
    assert_eq!(eval(&mut p, "out.keys"), concat!(r#"false||{"distinctiveIdentifier":"optional","initDataType":"","keySystem":"org.w3.clearkey","#,
        r#""persistentState":"optional","sessionTypes":["temporary"],"video":{"encryptionScheme":null,"robustness":""}}"#));
}

#[test]
fn a_worker_has_no_encrypted_media_capabilities() {
    let (mut page, ready) = worker_page(&MockBackend::hw_full());
    eval(&mut page, r#"
        const code = `navigator.mediaCapabilities.decodingInfo({ type: 'file', audio: { contentType: 'audio/webm; codecs="opus"' },
            keySystemConfiguration: { keySystem: 'org.w3.clearkey' } }).then(r => postMessage('resolved'), e => postMessage(e.name));`;
        const worker = new Worker(URL.createObjectURL(new Blob([code], { type: 'text/javascript' })));
        window.workerResult = 'pending';
        worker.onmessage = e => window.workerResult = String(e.data);
    "#);
    assert_eq!(worker_result(&mut page, &ready), "InvalidStateError");
}

#[test]
fn source_buffer_settings_keep_update_errors_and_reopen_order() {
    let mut p = four_frame_video();
    let got = eval(&mut p, r#"
        const buffer = ms.sourceBuffers[0], log = [];
        const attempt = f => { try { f(); return "ok"; } catch (e) { return e.name; } };
        ms.onsourceopen = () => log.push("open");
        buffer.onupdatestart = () => log.push("start");
        buffer.onupdateend = () => log.push("end");
        buffer.appendWindowStart = 0.125;
        buffer.appendWindowEnd = Infinity;
        const state = [ms.readyState, buffer.appendWindowStart, buffer.appendWindowEnd];
        state.push(attempt(() => buffer.appendWindowEnd = 0.125));
        buffer.remove(0, 0.5);
        state.push(ms.readyState, buffer.updating, attempt(() => buffer.mode = "sequence"),
            attempt(() => buffer.timestampOffset = Infinity), attempt(() => buffer.appendWindowStart = NaN),
            attempt(() => buffer.appendWindowEnd = NaN), attempt(() => buffer.abort()));
        state.join();
    "#);
    assert_eq!(got, "ended,0.125,Infinity,TypeError,open,true,InvalidStateError,TypeError,TypeError,InvalidStateError,InvalidStateError");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "log.join()"), "open,start,end");
}

/// Every assignment of `src` or `srcObject` selects its resource in a microtask of its own, in
/// turn with those of the script. Only microtasks read the state here: a read by the script queues
/// a pending selection too.
#[test]
fn each_load_selects_its_resource_in_its_own_microtask() {
    for assign in ["e.srcObject = new MediaSource()", "e.src = URL.createObjectURL(new MediaSource())"] {
        let mut p = make_session(MockBackend::hw_full(), "");
        eval(&mut p, &format!(r#"
            var log = [];
            const assign = e => {{ {assign}; }};
            const then = (name, e) => Promise.resolve().then(() => log.push(name + e.networkState));
            const [a, b, c] = [0, 1, 2].map(() => document.createElement('video'));
            for (const [name, e] of Object.entries({{ a, b, c }})) e.onloadstart = () => log.push(name + ' loadstart');
            then('a', a); assign(a); then('a', a);
            // The second load of an element takes the place of its first.
            assign(b); then('b', b); assign(b); then('b', b);
            assign(c); then('c', c);
        "#));
        for _ in 0..2 { p.poll(&mut FixedTextMeasurer); }
        assert_eq!(eval(&mut p, "log.join()"), "a3,a2,b3,b2,c2,a loadstart,b loadstart,c loadstart", "{assign}");
    }
}

#[test]
fn end_of_stream_removal_and_reattachment_follow_media_source_rules() {
    let mut p = four_frame_video();
    assert_eq!(eval(&mut p, r#"
        const out = [MediaSource.isTypeSupported('video/mp4'), MediaSource.isTypeSupported('video/webm')];
        const sb = ms.sourceBuffers[0];
        out.push(sb.buffered === sb.buffered);
        sb.mode = 'bogus';
        out.push(sb.mode);
        ms.removeSourceBuffer(sb);
        const name = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        out.push(name(() => sb.buffered), name(() => sb.abort()), name(() => { sb.mode = 'segments'; }),
            name(() => ms.removeSourceBuffer(sb)));
        out.join()
    "#), "true,false,true,segments,InvalidStateError,InvalidStateError,InvalidStateError,NotFoundError");
    eval(&mut p, "var other = document.createElement('video'); other.src = URL.createObjectURL(ms)");
    for _ in 0..2 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "[other.error.code, ms.readyState, v.error].join()"), "4,ended,");
    // The new attachment opens on a later turn, so this script still sees it closed.
    assert_eq!(eval(&mut p, "v.src = URL.createObjectURL(ms); [ms.readyState, ms.sourceBuffers.length, ms.duration].join()"),
        "closed,0,NaN");
    for _ in 0..2 { p.poll(&mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "ms.duration = Number.MAX_VALUE; [ms.readyState, ms.duration === Number.MAX_VALUE].join()"), "open,true");
}

#[test]
fn a_progressive_resource_lists_its_audio_and_video_tracks() {
    let init = fmp4_init(&[(1, fmp4_trak(1, b"vide", 90_000, 640, 360, avc1_entry(640, 360)), 3000),
        (2, fmp4_trak(2, b"soun", 48_000, 0, 0, opus_fmp4_entry()), 960)], 100);
    let video = fmp4_fragment(1, 0, &[(3000, 0x0200_0000, &avcc_sample(16, 0x65))]);
    let audio = fmp4_fragment(2, 0, &[(960, 0x0200_0000, &[0xFCu8; 24])]);
    let src = format!("data:video/mp4;base64,{}", b64(&[init, video, audio].concat()));
    let mut p = make_session(MockBackend::hw_full(), "<video id='v'></video>");
    eval(&mut p, &format!("window.v = document.getElementById('v'); window.added = [];
        v.audioTracks.onaddtrack = e => added.push(e.track instanceof AudioTrack);
        v.addEventListener('loadedmetadata', () => window.loaded = true); v.src = '{src}'; 0"));
    let read = "[v.audioTracks.length, v.videoTracks.length, v.audioTracks[0] && v.audioTracks[0].sourceBuffer,
        v.videoTracks[0] && v.videoTracks[0].selected, added.join()].join('|')";
    for _ in 0..500 {
        if eval(&mut p, "window.loaded === true && added.length > 0") == "true" { break; }
        std::thread::sleep(Duration::from_millis(1));
        p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    }
    assert_eq!(eval(&mut p, read), "1|1||true|true");
    eval(&mut p, "v.removeAttribute('src'); v.load(); 0");
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[v.audioTracks.length, v.videoTracks.length].join()"), "0,0");
}

#[test]
fn shared_budget_allows_multiple_buffers_and_host_media_actions() {
    let mut page = make_session(MockBackend::hw_full(), "<video id='v'></video>");
    page.set_picture_in_picture_enabled(true);
    eval(&mut page, r#"
        const source = new MediaSource();
        const movie = document.getElementById('v');
        source.onsourceopen = () => {
            for (let i=0; i<8; i++) source.addSourceBuffer('audio/mp4; codecs="opus"');
        };
        movie.src = URL.createObjectURL(source);
        navigator.mediaSession.metadata = new MediaMetadata({title:'Track', artist:'Artist', album:'Album'});
        navigator.mediaSession.playbackState = 'playing';
        navigator.mediaSession.setPositionState({duration:12, position:2, playbackRate:1.5});
        navigator.mediaSession.setActionHandler('seekto', e => globalThis.sought = e.seekTime);
    "#);
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "source.sourceBuffers.length"), "8");
    assert_eq!(eval(&mut page, "document.pictureInPictureEnabled"), "true");
    assert_eq!(page.media_session_metadata().unwrap(), ["Track", "Artist", "Album"]);
    assert_eq!(page.media_session_playback(), ("playing", Some((12., 2., 1.5))));
    page.media_session_action("seekto", Some(7.), &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "globalThis.sought"), "7");
}

#[test]
fn hidden_video_skips_decode_and_resumes_at_random_access() {
    let backend = MockBackend::hw_full();
    let mut p = make_session(backend.clone(), "<video id='v'></video>");
    p.set_visibility(false, &mut FixedTextMeasurer);
    eval(&mut p, &format!(r#"
        const movie = document.getElementById('v');
        const source = new MediaSource();
        source.onsourceopen = () => {{
            const sb = source.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
            sb.appendBuffer({});
        }};
        movie.src = URL.createObjectURL(source);
        movie.play();
    "#, js_u8(&[small_init(), small_frames(0, 10, 100)].concat())));
    for _ in 0..4 { p.poll(&mut FixedTextMeasurer); }
    assert!(backend.0.lock().unwrap().pushed_video.is_empty());
    assert_eq!(eval(&mut p, "movie.readyState >= 3"), "true");
    p.set_visibility(true, &mut FixedTextMeasurer);
    for _ in 0..3 { p.poll(&mut FixedTextMeasurer); }
    assert!(backend.0.lock().unwrap().pushed_video.first().is_some_and(|p| p.is_keyframe));
}

fn worker_page(backend: &MockBackend) -> (PageSession, std::sync::mpsc::Receiver<()>) {
    let (wake, ready) = std::sync::mpsc::channel();
    let config = RuntimeConfig {
        media_backend: Some(Arc::new(backend.clone())),
        wake: Some(Arc::new(move || { let _ = wake.send(()); })),
        ..RuntimeConfig::default()
    };
    let mut page = PageSession::with_transport(Size::new(320., 200.), config, makepad_web_net::MockTransport::default());
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://media.test/watch".into(), html: "<video id='v'></video>".into(),
    }, &mut FixedTextMeasurer);
    (page, ready)
}

fn worker_result(page: &mut PageSession, ready: &std::sync::mpsc::Receiver<()>) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    loop {
        page.poll(&mut FixedTextMeasurer);
        let result = eval(page, "window.workerResult");
        if result != "pending" { return result; }
        ready.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).expect("media worker completion");
    }
}

#[test]
fn dedicated_worker_source_plays_the_published_fragment() {
    let backend = MockBackend::hw_full();
    let (mut page, ready) = worker_page(&backend);
    eval(&mut page, &format!(r#"
        const video = document.getElementById('v');
        const code = `
            const source = new MediaSource();
            onmessage = e => {{
                if (e.data === 'end') {{
                    source.endOfStream();
                    postMessage(source.sourceBuffers[0].buffered.end(0));
                    return;
                }}
                if (e.data === 'precise') {{
                    source.duration = 2.0000000001;
                    postMessage('set');
                    return;
                }}
                source.onsourceopen = () => {{
                    try {{
                        const sb = source.addSourceBuffer('video/mp4; codecs="avc1.64001f"');
                        sb.onerror = () => postMessage('append failed');
                        sb.onupdateend = () => {{ source.duration = 2; postMessage('ready'); }};
                        sb.appendBuffer(e.data);
                    }} catch (err) {{ postMessage(String(err)); }}
                }};
                postMessage(source.handle, [source.handle]);
            }};
        `;
        const url = URL.createObjectURL(new Blob([code], {{type:'text/javascript'}}));
        const worker = new Worker(url);
        window.workerResult = 'pending';
        worker.onerror = e => window.workerResult = 'worker error ' + e.message;
        worker.onmessage = e => {{
            if (e.data instanceof MediaSourceHandle) video.srcObject = e.data;
            else window.workerResult = String(e.data);
        }};
        worker.postMessage({});
    "#, js_u8(&[small_init(), small_frames(0, 4, 250)].concat())));
    assert_eq!(worker_result(&mut page, &ready), "ready");
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "video.currentTime = 1.5; [video.duration,video.currentTime,video.seeking].join()"), "2,1.5,true");
    page.poll(&mut FixedTextMeasurer);
    eval(&mut page, "window.workerResult = 'pending'; worker.postMessage('precise')");
    assert_eq!(worker_result(&mut page, &ready), "set");
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "video.seekable.end(0) === 2.0000000001"), "true");
    eval(&mut page, "window.workerResult = 'pending'; worker.postMessage('end')");
    assert_eq!(worker_result(&mut page, &ready), "1");
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "[video.buffered.end(0), video.videoWidth, video.duration].join(',')"), "1,16,1");
    assert_eq!(eval(&mut page, "[video.currentTime,video.seeking].join()"), "1,false");
    assert!(backend.0.lock().unwrap().pushed_video.first().is_some_and(|p| p.is_keyframe));
    eval(&mut page, "worker.terminate(); URL.revokeObjectURL(url)");
}

#[test]
fn showing_captions_follow_active_cues_and_pip_tracks_the_playing_element() {
    let mut p = four_frame_video();
    p.set_picture_in_picture_enabled(true);
    p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
    let (_, mut events) = eval_events(&mut p, r#"
        const track = v.addTextTrack('captions', 'English', 'en');
        track.addCue(new VTTCue(0, 1, '<b>Fish</b> &amp; chips'));
        track.mode = 'showing';
        v.play();
        const caption = () => document.querySelector('[role=status]')?.textContent || '';
        const pipEvents = [];
        for (const name of ['enterpictureinpicture', 'leavepictureinpicture'])
            v.addEventListener(name, () => pipEvents.push(name));
    "#);
    events.extend(p.advance_time(Duration::from_millis(125), true, &mut FixedTextMeasurer));
    for e in events {
        if let RuntimeEvent::Page(PageEvent::Console { level, message }) = e {
            assert!(level < 3, "caption script failed: {message}");
        }
    }
    assert_eq!(eval(&mut p, "[v.currentTime,track.mode,track.activeCues.length,caption()].join('/')"), "0.125/showing/1/Fish & chips");
    assert_eq!(eval(&mut p, "track.mode = 'hidden'; [caption(),track.activeCues.length].join('/')"), "/1");
    p.handle_command(PageCommand::Input(makepad_web_types::WebInputEvent::KeyDown {
        key: "a".into(), code: "KeyA".into(), shift: false, ctrl: false, alt: false, meta: false,
    }), &mut FixedTextMeasurer);
    eval(&mut p, "v.requestPictureInPicture().then(w => window.size = w.width, e => window.size = e.name)");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[document.pictureInPictureElement === v, window.size].join('/')"), "true/16");
    assert!(p.picture_in_picture_frame().is_some());
    eval(&mut p, "document.exitPictureInPicture()");
    p.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "pipEvents.join('/')"), "enterpictureinpicture/leavepictureinpicture");
    assert!(p.picture_in_picture_frame().is_none());
}

#[cfg(feature = "rtc")]
#[test]
fn worker_native_avc_frame_survives_decoder_close_and_copy() {
    use makepad_web_rtc::video::{StreamVideoCodec, VideoStreamDecoder, VideoStreamEncoder, VideoStreamEncoderOptions};
    let codec = StreamVideoCodec::H264;
    let supported = VideoStreamDecoder::decodes(codec);
    // What the worker's VideoEncoder below asks the platform for.
    let encodes = VideoStreamEncoder::encodes(VideoStreamEncoderOptions {
        codec, width: 128, height: 128, bitrate_kbps: 2000, fps: 30, constrained_baseline: true, low_latency: true,
        ..Default::default()
    });
    let caps = MediaCodecSupport {
        h264: CodecCapability { supported, hardware: VideoStreamDecoder::decodes_hardware(codec), ..Default::default() },
        ..Default::default()
    };
    let (mut page, ready) = worker_page(&MockBackend::new(caps));
    eval(&mut page, r#"
        const code = `
            onmessage = e => (async () => {
                const cfg = {codec:'avc1.42E01E',codedWidth:128,codedHeight:128,hardwareAcceleration:'prefer-hardware'};
                if (!(await VideoDecoder.isConfigSupported(cfg)).supported) return postMessage('unavailable');
                const enc = {codec:'avc1.42E01E',width:128,height:128,bitrate:2000000,framerate:30};
                if (!(await VideoEncoder.isConfigSupported(enc)).supported) return postMessage('no encoder');
                // White on the left half, black on the right.
                const pixels = new Uint8Array(128*128*4);
                for (let i = 0; i < 128*128; ++i) { const y = i%128 < 64 ? 255 : 0; pixels.set([y,y,y,255], i*4); }
                let chunk, config;
                const encoder = new VideoEncoder({error:e=>postMessage(e.message),output:(c,m)=>{chunk = chunk || c; config = config || m.decoderConfig;}});
                encoder.configure(enc);
                const input = new VideoFrame(pixels,{format:'RGBA',codedWidth:128,codedHeight:128,timestamp:90000});
                encoder.encode(input,{keyFrame:true});
                input.close();
                await encoder.flush();
                encoder.close();
                if (chunk.type !== 'key' || !config.description) return postMessage('AVC access unit');
                const frames = [];
                const decoder = new VideoDecoder({error:e=>postMessage(e.message),output:f=>frames.push(f)});
                decoder.configure({...config,hardwareAcceleration:'prefer-hardware'});
                decoder.decode(chunk);
                await decoder.flush();
                decoder.close();
                const frame = frames[0].clone();
                frames[0].close();
                const out = new Uint8Array(frame.allocationSize({format:'RGBA'}));
                const time = frame.timestamp, pending = frame.copyTo(out,{format:'RGBA'});
                frame.close();
                await pending;
                postMessage([time, out[0] > 235, out[127*4] < 20].join(','));
            })().catch(err => postMessage(String(err)));
        `;
        const url = URL.createObjectURL(new Blob([code],{type:'text/javascript'}));
        const worker = new Worker(url);
        window.workerResult = 'pending';
        worker.onmessage = e => window.workerResult = e.data;
        worker.onerror = e => window.workerResult = 'worker error ' + e.message;
        worker.postMessage({});
    "#);
    let expected = if !supported { "unavailable" } else if !encodes { "no encoder" } else { "90000,true,true" };
    assert_eq!(worker_result(&mut page, &ready), expected);
    eval(&mut page, "worker.terminate(); URL.revokeObjectURL(url)");
}
