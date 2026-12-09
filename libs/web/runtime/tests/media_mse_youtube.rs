//! End-to-end MSE, HTMLMediaElement, A/V sync, NV12 video paint, EME clean rejection,
//! and YouTube player platform API tests (Slices 3 & 4).

use makepad_web_paint::software::{rasterize_display_list, SoftwareResources};
use makepad_web_runtime::{PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::media::{
    AudioClockSnapshot, AudioCodecConfig, CodecCapability, EncodedAudioPacket, EncodedVideoPacket,
    MediaCodecSupport, MediaDecodeBackend, MediaDecodeError, MediaDecoderSession, VideoCodecConfig,
    VideoColorSpace, VideoFrameBacking, VideoFrameSurface, VideoHandle, VideoPixelLayout,
};
use makepad_web_types::{Color, DisplayItem, FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ----- Deterministic Mock MediaDecodeBackend -----

struct MockState {
    caps: MediaCodecSupport,
    audio_clock_ns: i64, audio_drained_eos: bool, video_eos: bool, audio_eos: bool,
    generation: u64, next_frame_id: u64, video_w: u32, video_h: u32, nv12_fill: (u8, u8, u8),
    video_configs: Vec<VideoCodecConfig>, audio_configs: Vec<AudioCodecConfig>,
    pushed_video: Vec<EncodedVideoPacket>, pushed_audio: Vec<EncodedAudioPacket>,
    flushes: Vec<(u64, i64)>, pending_frames: Vec<VideoFrameSurface>, playing: bool,
}

impl MockState {
    fn new(caps: MediaCodecSupport) -> Self {
        Self {
            caps, audio_clock_ns: 0, audio_drained_eos: false, video_eos: false, audio_eos: false,
            generation: 0, next_frame_id: 1, video_w: 640, video_h: 360, nv12_fill: (173, 42, 26),
            video_configs: Vec::new(), audio_configs: Vec::new(), pushed_video: Vec::new(),
            pushed_audio: Vec::new(), flushes: Vec::new(), pending_frames: Vec::new(), playing: false,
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
            h264: hw.clone(), hevc: CodecCapability::default(), vp9: hw, av1: CodecCapability::default(),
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
    fn wants_video_input(&self) -> bool { true }
    fn wants_audio_input(&self) -> bool { true }
    fn push_video(&mut self, pkt: EncodedVideoPacket) -> Result<(), MediaDecodeError> {
        let mut s = self.0.lock().unwrap();
        let (w, h, (y, u, v)) = (s.video_w, s.video_h, s.nv12_fill);
        let fid = s.next_frame_id;
        s.next_frame_id += 1;
        s.pending_frames.push(VideoFrameSurface {
            frame_id: fid, pts_ns: pkt.pts_ns, duration_ns: pkt.duration_ns, width: w, height: h,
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
            buffered_frames: 0, drained_eos: s.audio_drained_eos,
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
        RuntimeEvent::Resource(ResourceOp::PutVideoFrame { handle, frame }) => Some((*handle, frame.clone())),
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

fn webm_vp9_init(w: u64, h: u64, dur_ms: f64) -> Vec<u8> {
    let hdr = ebml(0x1A45_DFA3, &ebml(0x4282, b"webm"));
    let info = ebml(0x1549_A966, &[ebml_u(0x2AD7_B1, 1_000_000), ebml_f(0x4489, dur_ms)].concat());
    let track = ebml(0xAE, &[
        ebml_u(0xD7, 1), ebml_u(0x83, 1), ebml(0x86, b"V_VP9"), ebml_u(0x23E3_83, 33_333_333),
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
        for (const ev of ['loadedmetadata','loadeddata','canplay','playing','timeupdate','ended'])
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
}

// ----- Required Test 2: mse_webm_vp9_opus_streaming_and_seek -----

#[test]
fn mse_webm_vp9_opus_streaming_and_seek() {
    let backend = MockBackend::hw_full();
    let mut p = make_session(backend.clone(), "<video id='v'></video>");

    let v_init = webm_vp9_init(640, 360, 2000.0);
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

    // Part 2: Appending an `encv` fMP4 fragment aborts cleanly with MEDIA_ERR_DECODE (code 3)
    // and sends ZERO packets to MediaDecoderSession.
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
    assert_eq!(eval(&mut p, "v.error ? v.error.code : 0"), "3");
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
