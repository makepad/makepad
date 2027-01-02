#![forbid(unsafe_code)]

//! Seeking and long playback in a `MediaSource` through the site thread, the platform decoders, the frame queue and
//! the mixer, with the display and the sound card played by the test.

use makepad_web_media_host::HostMediaBackend;
use makepad_web_runtime::{
    BrowserServicesHandle, ResourceOp, RuntimeConfig, SiteCommand, SiteEvent, SiteKey, SiteTransport, SiteTransportConfig,
    ThreadSiteTransport,
};
use makepad_web_types::media::*;
use makepad_web_types::{AudioAutoplayPolicy, FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::fmt::Write;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

#[allow(dead_code)]
#[path = "../../runtime/tests/media_progressive/fixture.rs"]
mod fixture;
use fixture::{access_unit, atom, picture, words};

const FPS: u32 = 24;
const TICKS: u32 = 512;
const GOP: u32 = 120;
const VIDEO_SEGMENTS: u32 = 24;
const AUDIO_UNITS: u32 = 469;

/// A picture that repeats the one before it: a P slice of skipped macroblocks.
fn repeat(n: u32) -> Vec<u8> {
    let bits = (0b1_1_1 << 18) | ((n % 16) << 14) | (0b000_1 << 10) | (0b0000_10001 << 1) | 1;
    let bits = bits << 3;
    vec![0, 0, 0, 4, 0x41, (bits >> 16) as u8, (bits >> 8) as u8, bits as u8]
}

/// The second rendition's 128x64 key picture, twice the macroblocks of [`picture`].
fn wide_picture() -> Vec<u8> {
    let narrow = picture();
    let macroblocks = &narrow[4 + 4..narrow.len() - 1];
    let slice = [&narrow[4..8], macroblocks, &[0x0d, 0], macroblocks, &[0x80]].concat();
    [words(&[slice.len() as u32]), slice].concat()
}

/// [`repeat`] for the second rendition: 32 skipped macroblocks.
fn wide_repeat(n: u32) -> Vec<u8> {
    let bits = (0b1_1_1 << 20) | ((n % 16) << 16) | (0b000_1 << 12) | (0b00000_100001 << 1) | 1;
    let bits = bits << 1;
    vec![0, 0, 0, 4, 0x41, (bits >> 16) as u8, (bits >> 8) as u8, bits as u8]
}

fn init(video: bool) -> Vec<u8> {
    init_sized(video, false)
}

fn init_sized(video: bool, wide: bool) -> Vec<u8> {
    let matrix = words(&[1 << 16, 0, 0, 0, 1 << 16, 0, 0, 0, 1 << 30]);
    let (kind, scale, entry, dims) = if video {
        let mut visual = vec![0; 78];
        visual[7] = 1;
        visual[24..28].copy_from_slice(&[0, if wide { 128 } else { 64 }, 0, 64]);
        let sps: &[u8] = if wide { &[0x67, 66, 0xc0, 31, 0xda, 0x08, 0x26, 0x40] } else { &[0x67, 66, 0xc0, 31, 0xda, 0x10, 0x99] };
        let avcc = atom(b"avcC", &[
            vec![1, 66, 0xc0, 31, 0xff, 0xe1, 0, sps.len() as u8], sps.to_vec(), vec![1, 0, 4, 0x68, 0xce, 0x38, 0x80],
        ]);
        (b"vide", FPS * TICKS, atom(b"avc1", &[visual, avcc]), 64 << 16)
    } else {
        let esds = atom(b"esds", &[
            words(&[0]), vec![3, 25, 0, 1, 0, 4, 17, 0x40, 0x15], vec![0; 11], vec![5, 2, 0x11, 0x90, 6, 1, 2],
        ]);
        (b"soun", 48_000, atom(b"mp4a", &[words(&[0, 1, 0, 0, 2 << 16 | 16, 0, 48_000 << 16]), esds]), 0)
    };
    let mut tables = vec![atom(b"stsd", &[words(&[0, 1]), entry])];
    for kind in [b"stts", b"stsc", b"stco"] { tables.push(atom(kind, &[words(&[0, 0])])); }
    tables.push(atom(b"stsz", &[words(&[0, 0, 0])]));
    let mdia = atom(b"mdia", &[
        atom(b"mdhd", &[words(&[0, 0, 0, scale, 0, 0x55c4_0000])]),
        atom(b"hdlr", &[words(&[0, 0]), kind.to_vec(), vec![0; 13]]),
        atom(b"minf", &[atom(b"stbl", &tables)]),
    ]);
    let tkhd = atom(b"tkhd", &[words(&[3, 0, 0, 1, 0, 0, 0, 0, 0, 0]), matrix.clone(), words(&[dims, dims])]);
    let mvhd = atom(b"mvhd", &[words(&[0, 0, 0, 1000, VIDEO_SEGMENTS * 5000, 1 << 16, 1 << 24, 0, 0]), matrix, vec![0; 24], words(&[2])]);
    let mvex = atom(b"mvex", &[atom(b"trex", &[words(&[0, 1, 1, 0, 0, 0])])]);
    [atom(b"ftyp", &[b"iso6\0\0\0\0iso6mp41".to_vec()]), atom(b"moov", &[mvhd, atom(b"trak", &[tkhd, mdia]), mvex])].concat()
}

fn fragment(start: u32, samples: &[(u32, bool, Vec<u8>)]) -> Vec<u8> {
    let mut run = Vec::new();
    for (duration, key, bytes) in samples {
        run.extend([*duration, bytes.len() as u32, if *key { 0x0200_0000 } else { 0x0101_0000 }]);
    }
    let moof = |offset| {
        let traf = atom(b"traf", &[
            atom(b"tfhd", &[words(&[0x020000, 1])]), atom(b"tfdt", &[words(&[0, start])]),
            atom(b"trun", &[words(&[0x0100_0701, samples.len() as u32, offset]), words(&run)]),
        ]);
        atom(b"moof", &[atom(b"mfhd", &[words(&[0, 1])]), traf])
    };
    let data: Vec<_> = samples.iter().map(|s| s.2.clone()).collect();
    [moof(moof(0).len() as u32 + 8), atom(b"mdat", &data)].concat()
}

/// A slice with bytes after its last macroblock, which VideoToolbox refuses after the push.
fn damaged(n: u32) -> Vec<u8> {
    let mut slice = repeat(n);
    slice.extend([0x5a; 60]);
    let size = slice.len() as u32 - 4;
    slice[..4].copy_from_slice(&size.to_be_bytes());
    slice
}

/// Five seconds, one key picture.
fn video_segment(i: u32, mode: Mode) -> Vec<u8> {
    let samples: Vec<_> = (0..GOP).map(|n| {
        let bytes = match n {
            0 if mode.wide(i) => wide_picture(),
            n if mode.wide(i) => wide_repeat(n),
            0 => picture(),
            119 if mode.damaged == Some(i) => damaged(n),
            n => repeat(n),
        };
        (TICKS, n == 0, bytes)
    }).collect();
    fragment(i * GOP * TICKS, &samples)
}

fn audio_segment(i: u32) -> Vec<u8> {
    fragment(i * AUDIO_UNITS * 1024, &vec![(1024, true, access_unit()); AUDIO_UNITS as usize])
}

/// An EBML element of fewer than 2^21 bytes.
fn ebml(id: u32, body: &[&[u8]]) -> Vec<u8> {
    let body = body.concat();
    let id = &id.to_be_bytes()[id.leading_zeros() as usize / 8..];
    [id, &(0x20_0000 | body.len() as u32).to_be_bytes()[1..], &body].concat()
}

const OPUS_PACKETS: u32 = 500;

fn webm_opus_init() -> Vec<u8> {
    let head = [&b"OpusHead\x01\x02"[..], &[0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0]].concat();
    let track = ebml(0xae, &[
        &ebml(0xd7, &[&[1]]), &ebml(0x73c5, &[&[1]]), &ebml(0x83, &[&[2]]), &ebml(0x86, &[b"A_OPUS"]), &ebml(0x63a2, &[&head]),
        &ebml(0xe1, &[&ebml(0xb5, &[&48_000f32.to_be_bytes()]), &ebml(0x9f, &[&[2]])]),
    ]);
    // A segment of unknown size, with times in milliseconds.
    [ebml(0x1a45_dfa3, &[&ebml(0x4282, &[b"webm"])]), words(&[0x1853_8067]), vec![0xff],
        ebml(0x1549_a966, &[&ebml(0x2a_d7b1, &[&[0x0f, 0x42, 0x40]])]), ebml(0x1654_ae6b, &[&track])].concat()
}

/// A 20 ms packet of a 400 Hz tone. Whole periods, so that it can follow itself.
fn opus_packet() -> Vec<u8> {
    use makepad_opus::{Bandwidth, Channels, Encoder, EncoderConfig, FrameSize};
    let mut encoder = Encoder::new(EncoderConfig {
        channels: Channels::Stereo, bandwidth: Bandwidth::Full, frame: FrameSize::Ms20, bitrate: 32_000,
    });
    let tone: Vec<f32> = (0..1920).map(|i| (std::f32::consts::TAU * (i / 2) as f32 / 120.).sin() * 0.3).collect();
    let mut packet = vec![0; encoder.packet_bytes()];
    for _ in 0..10 { encoder.encode(&tone, &mut packet); }
    packet
}

/// Ten seconds in two clusters.
fn webm_opus_segment(i: u32, packet: &[u8]) -> Vec<u8> {
    (0..2).flat_map(|half| {
        let mut body = ebml(0xe7, &[&((i * 2 + half) * OPUS_PACKETS * 10).to_be_bytes()]);
        for n in 0..OPUS_PACKETS / 2 {
            let [high, low] = (n as u16 * 20).to_be_bytes();
            body.extend(ebml(0xa3, &[&[0x81, high, low, 0x80], packet]));
        }
        ebml(0x1f43_b675, &[&body])
    }).collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| { write!(s, "{b:02x}").unwrap(); s })
}

/// A streaming player: it appends an init segment and media in pieces, reads ahead, and starts
/// over at the segment under the playhead when a seek leaves the buffer.
const PLAYER: &str = r#"
const v = document.querySelector('video'), ms = new MediaSource(), log = (...a) => console.log(a.join(' '));
v.src = URL.createObjectURL(ms);
const bytes = hex => { const out = new Uint8Array(hex.length / 2); for (let i = 0; i < out.length; i++) out[i] = parseInt(hex.substr(i * 2, 2), 16); return out; };
const covered = (sb, t) => { for (let i = 0; i < sb.buffered.length; i++) if (sb.buffered.start(i) <= t + 0.05 && t < sb.buffered.end(i)) return sb.buffered.end(i); return -1; };
const tracks = [];
function track(mime, init, segments, seconds) {
    const sb = ms.addSourceBuffer(mime), t = {sb, init, segments, seconds, next: 0, ops: [() => sb.appendBuffer(init)], request: 0};
    sb.onupdateend = () => pump(t);
    sb.onerror = () => log('sberror');
    tracks.push(t);
}
function pump(t) {
    if (t.sb.updating || ms.readyState === 'closed') return;
    if (t.ops.length) { t.ops.shift()(); if (!t.sb.updating) pump(t); return; }
    if (HOLD || t.request || t.next >= t.segments.length || t.next * t.seconds > v.currentTime + AHEAD) return;
    const request = t.request = setTimeout(() => {
        if (t.request !== request) return;
        t.request = 0;
        const index = t.next++, data = t.segments[index], cut = data.length / 3 | 0;
        // A new rendition every fourth segment; the audio is trimmed here, the video by its quota.
        if (MODE.renditions && t === tracks[0] && index && index % 4 === 0)
            t.ops.push(() => t.sb.changeType(V), () => t.sb.appendBuffer(index / 4 % 2 ? wideInit : t.init));
        if (MODE.renditions && t !== tracks[0] && v.currentTime > 6) t.ops.push(() => t.sb.remove(0, v.currentTime - 5));
        if (MODE.init) t.ops.push(() => t.sb.appendBuffer(t.init));
        t.ops.push(() => t.sb.appendBuffer(data.subarray(0, cut)), () => t.sb.appendBuffer(data.subarray(cut, 2 * cut)), () => t.sb.appendBuffer(data.subarray(2 * cut)));
        pump(t);
    }, LATENCY);
}
ms.onsourceopen = () => { ms.duration = DURATION; track(V, videoInit, video, 5); track(A, audioInit, audio, AUDIO); tracks.forEach(pump); };
v.onseeking = () => {
    const at = v.currentTime;
    for (const t of tracks) {
        if (covered(t.sb, at) >= 0) { pump(t); continue; }
        clearTimeout(t.request); t.request = 0;
        // Without abort() the segment being appended has to end first.
        if (MODE.abort) { try { t.sb.abort(); t.ops = []; } catch (e) {} }
        if (MODE.remove) t.ops.push(() => t.sb.remove(0, Infinity));
        t.next = Math.min(at / t.seconds | 0, t.segments.length - 1);
        pump(t);
    }
};
v.ontimeupdate = () => tracks.forEach(pump);
v.onerror = () => log('error', v.error.code, v.error.message);
v.onseeked = () => log('seeked', v.currentTime);
"#;

#[derive(Clone, Copy, Default)]
struct Mode { abort: bool, remove: bool, init: bool, damaged: Option<u32>, renditions: bool, webm_opus: bool }

impl Mode {
    /// Whether video segment `i` is of the second rendition.
    fn wide(self, i: u32) -> bool { self.renditions && i / 4 % 2 == 1 }
}

struct Host {
    site: ThreadSiteTransport,
    backend: Arc<HostMediaBackend>,
    wake: mpsc::Receiver<()>,
    notify: mpsc::SyncSender<()>,
    source: Option<Box<dyn VideoSurfaceSource>>,
    raf: bool,
    cycle: Option<u64>,
    cycles: u64,
    shown: Option<(u64, i64)>,
    /// The time of every picture shown since the last look at them.
    presented: Vec<i64>,
    log: Vec<String>,
    evals: Vec<(u64, String)>,
    next_audio: Instant,
    sound: bool,
    audible: Audible,
}

/// How much film has been heard: what the pictures moved on by while the output had a signal in both
/// channels.
#[derive(Default)]
struct Audible {
    /// The time of the last picture shown, and the blocks of output since: all, and those with a signal.
    picture_ns: Option<i64>,
    blocks: u32,
    sounding: u32,
    film_ns: i64,
}

impl Audible {
    fn block(&mut self, left: &[f32], right: &[f32]) {
        // The tones are far above this, and a click or a decaying tail in a silent block far below.
        let sounds = |block: &[f32]| (block.iter().map(|x| x * x).sum::<f32>() / block.len() as f32).sqrt() > 0.001;
        self.blocks += 1;
        self.sounding += u32::from(sounds(left) && sounds(right));
    }

    fn picture(&mut self, pts_ns: i64) {
        let Some(last) = self.picture_ns else { self.picture_ns = Some(pts_ns); return };
        // Pictures between two blocks count with the next one.
        if self.blocks == 0 || pts_ns <= last { return; }
        self.film_ns += (pts_ns - last) * i64::from(self.sounding) / i64::from(self.blocks);
        (self.picture_ns, self.blocks, self.sounding) = (Some(pts_ns), 0, 0);
    }
}

impl Host {
    fn new(mode: Mode) -> Option<Self> {
        let backend = Arc::new(HostMediaBackend::new());
        let caps = backend.capabilities();
        if !(caps.aac || mode.webm_opus) || !caps.h264.supported { return None; }
        let (notify, wake) = mpsc::sync_channel(1);
        let ui = notify.clone();
        let site = ThreadSiteTransport::spawn(SiteTransportConfig {
            site_key: SiteKey::from_url("https://media.test/"),
            services: BrowserServicesHandle::from_config(RuntimeConfig {
                media_backend: Some(backend.clone()), audio_autoplay: AudioAutoplayPolicy::Allow,
                // Room for some 30 of the 120 seconds.
                max_video_buffer_bytes: if mode.renditions { 60 << 10 } else { RuntimeConfig::default().max_video_buffer_bytes },
                ..Default::default()
            }),
            ui_wake: Some(Arc::new(move || { let _ = ui.try_send(()); })),
            ..Default::default()
        }, Box::new(FixedTextMeasurer)).unwrap();
        site.send(SiteCommand::OpenTab {
            tab_id: 1, url: "about:blank".into(), viewport: Size::new(320., 240.), dpi: 1., dark: false, network_tools_open: false,
        }).unwrap();
        let list = |segments: Vec<Vec<u8>>| segments.iter().map(|s| format!("bytes('{}')", hex(s))).collect::<Vec<_>>().join(",");
        let (audio_type, audio_init, audio_seconds) = if mode.webm_opus {
            (r#"audio/webm; codecs="opus""#, webm_opus_init(), f64::from(OPUS_PACKETS) * 0.02)
        } else {
            (r#"audio/mp4; codecs="mp4a.40.2""#, init(false), f64::from(AUDIO_UNITS) * 1024. / 48_000.)
        };
        let audio_count = (f64::from(VIDEO_SEGMENTS) * 5. / audio_seconds).ceil() as u32;
        let audio = if mode.webm_opus {
            let packet = opus_packet();
            (0..audio_count).map(|i| webm_opus_segment(i, &packet)).collect()
        } else {
            (0..audio_count).map(audio_segment).collect()
        };
        let player = PLAYER.replacen("const tracks = [];", &format!(
            "const tracks = [], AHEAD = 12, LATENCY = 20, DURATION = {}, AUDIO = {audio_seconds}, V = 'video/mp4; codecs=\"avc1.42c01f\"', A = '{audio_type}',
             MODE = {{abort: {}, remove: {}, init: {}, renditions: {}}},
             videoInit = bytes('{}'), wideInit = bytes('{}'), audioInit = bytes('{}'), video = [{}], audio = [{}];
             let HOLD = false;",
            VIDEO_SEGMENTS * 5, mode.abort, mode.remove, mode.init, mode.renditions, hex(&init(true)), hex(&init_sized(true, true)), hex(&audio_init),
            list((0..VIDEO_SEGMENTS).map(|i| video_segment(i, mode)).collect()), list(audio)), 1);
        site.send(SiteCommand::Page { tab_id: 1, cmd: PageCommand::LoadHtml {
            base_url: "https://media.test/".into(), html: format!("<video></video><script>{player}</script>"),
        } }).unwrap();
        Some(Self {
            site, backend, wake, notify, source: None, raf: false, cycle: None, cycles: 0, shown: None, presented: Vec::new(), log: Vec::new(), evals: Vec::new(),
            next_audio: Instant::now(), sound: false, audible: Audible::default(),
        })
    }

    fn js(&self, id: u64, source: &str) {
        self.site.send(SiteCommand::Page { tab_id: 1, cmd: PageCommand::EvalJs { id, source: source.into() } }).unwrap();
    }

    /// One wait of the host: a wake, the next picture due, a display tick or an audio block.
    fn turn(&mut self) {
        let now = Instant::now();
        let mut until = self.next_audio;
        if self.raf && self.cycle.is_none() { until = until.min(now + Duration::from_millis(8)); }
        if let Some(due) = self.source.as_mut().and_then(|s| s.next_due_ns(host_now_ns(), None)) { until = until.min(host_instant(due)); }
        let _ = self.wake.recv_timeout(until.saturating_duration_since(now));
        while let Some(event) = self.site.try_recv() {
            match event {
                SiteEvent::Resources { ops, .. } => for op in ops {
                    if let ResourceOp::PutVideoFrame { frame, schedule, .. } = op {
                        self.shown = Some((frame.frame_id, frame.pts_ns));
                        self.presented.push(frame.pts_ns);
                        let now = host_now_ns();
                        self.source = schedule.take_at(now, now + 8_333_333);
                        if let Some(source) = &mut self.source {
                            let notify = self.notify.clone();
                            source.set_presenter_wake(Arc::new(move || { let _ = notify.try_send(()); }));
                        }
                    }
                },
                SiteEvent::NeedsRender { has_raf, .. } => self.raf = has_raf,
                SiteEvent::RenderAck { cycle_id, .. } => if self.cycle == Some(cycle_id) { self.cycle = None },
                SiteEvent::Frame(frame) => if self.cycle == Some(frame.cycle_id) { self.cycle = None },
                SiteEvent::Page { event: PageEvent::Console { message, .. }, .. } => self.log.push(message),
                SiteEvent::Page { event: PageEvent::EvalResult { id, value, .. }, .. } => self.evals.push((id, value)),
                _ => {}
            }
        }
        let now = Instant::now();
        if let Some(source) = &mut self.source {
            let at = host_now_ns();
            if source.next_due_ns(at, None).is_some_and(|due| due <= at) {
                if let Some((stamp, frame)) = source.take_due(at + 8_333_333, None) {
                    self.shown = Some((frame.frame_id, frame.pts_ns));
                    self.presented.push(frame.pts_ns);
                    let (width, height) = frame.display_size();
                    source.presented(VideoPresentedMeta {
                        stamp, presented_host_ns: at, expected_display_host_ns: at + 8_333_333, media_time_ns: frame.pts_ns, width, height,
                        presented_frames: 0, skipped_frames: 0, processing_ns: None, rtp: None,
                    });
                }
            }
        }
        if self.raf && self.cycle.is_none() {
            self.cycles += 1;
            self.cycle = Some(self.cycles);
            self.site.send(SiteCommand::RenderOpportunity { tab_id: 1, cycle_id: self.cycles, vsync_ns: host_now_ns() }).unwrap();
        }
        while self.next_audio <= now {
            let (mut l, mut r) = ([0.; 480], [0.; 480]);
            self.backend.mixer().render(48_000., host_now_ns(), &mut l, &mut r);
            self.sound |= l.iter().any(|x| x.abs() > 0.001);
            self.audible.block(&l, &r);
            self.next_audio += Duration::from_millis(10);
        }
    }

    fn run(&mut self, limit: Duration, mut done: impl FnMut(&Self) -> bool) -> bool {
        let end = Instant::now() + limit;
        while !done(self) {
            if Instant::now() >= end { return false; }
            self.turn();
        }
        true
    }

    fn eval(&mut self, source: &str) -> String {
        self.evals.clear();
        self.js(1, source);
        let reply = |h: &Self| h.evals.iter().position(|(id, _)| *id == 1);
        assert!(self.run(LIMIT, |h| reply(h).is_some()), "the page is stuck");
        let at = reply(self).unwrap();
        self.evals.swap_remove(at).1
    }

    fn state(&mut self) -> String {
        let page = self.eval("JSON.stringify({t:v.currentTime,seeking:v.seeking,paused:v.paused,ready:v.readyState,err:v.error&&v.error.message,\
            b:tracks.map(t=>[t.next,t.sb.updating,t.ops.length,Array.from({length:t.sb.buffered.length},(_,i)=>[t.sb.buffered.start(i),t.sb.buffered.end(i)])])})");
        format!("{page} shown={:?} log={:?}", self.shown, self.log)
    }

    /// Runs `script`, which seeks to `target` seconds: `seeked` comes, with the picture there.
    fn seek(&mut self, script: &str, target: f64) {
        self.log.clear();
        self.shown = None;
        self.js(2, script);
        self.arrive(target);
    }

    fn arrive(&mut self, target: f64) {
        let at = (target * 1e9) as i64;
        let there = self.run(LIMIT, |h| h.log.iter().any(|l| seeked_to(l).is_some_and(|at| (target - 0.01..target + 1.).contains(&at)))
            && h.shown.is_some_and(|(_, pts)| pts > at - 125_000_000 && pts < at + 2_000_000_000));
        assert!(there, "seek to {target}: {}", self.state());
        assert_eq!(self.eval("v.seeking + ' ' + v.error"), "false null", "seek to {target}");
    }

    /// Pictures, sound and `currentTime` go on together from `target`.
    fn plays_on(&mut self, target: f64) {
        let past = (target * 1e9) as i64 + 300_000_000;
        assert!(self.run(LIMIT, |h| h.shown.is_some_and(|(_, pts)| pts > past)), "pictures after {target}: {}", self.state());
        self.sound = false;
        assert!(self.run(LIMIT, |h| h.sound), "sound after {target}: {}", self.state());
        let time: f64 = self.eval("String(v.currentTime)").parse().unwrap();
        let shown = self.shown.unwrap().1 as f64 / 1e9;
        assert!((time - shown).abs() < 0.5, "currentTime {time}, picture {shown}");
    }
}

/// Where a `seeked` event found the playhead. One of a seek before may still come late.
fn seeked_to(line: &str) -> Option<f64> {
    line.strip_prefix("seeked ")?.parse().ok()
}

/// Ends a hang; nothing here takes this long.
const LIMIT: Duration = Duration::from_secs(30);

fn playing(mode: Mode) -> Option<Host> {
    let Some(mut host) = Host::new(mode) else { eprintln!("no platform decoder"); return None };
    assert!(host.run(LIMIT, |h| h.shown.is_some()), "no first picture: {}", host.state());
    host.js(2, "v.play()");
    host.plays_on(0.);
    Some(host)
}

/// Every kind of seek, one after the other in one playback.
fn seeks(mode: Mode) {
    let Some(mut host) = playing(mode) else { return };
    // Out of the buffer, ahead and back.
    for target in [63.3, 21.7] {
        host.seek(&format!("v.currentTime = {target}"), target);
        host.plays_on(target);
    }
    // Again while the one before is in flight, in one task and across tasks.
    host.js(2, "v.currentTime = 90.1; v.currentTime = 12.2");
    host.run(Duration::from_millis(30), |_| false);
    host.seek("v.currentTime = 44.4", 44.4);
    host.plays_on(44.4);
    // Inside the buffer.
    host.seek("v.currentTime = 46.2", 46.2);
    host.plays_on(46.2);
    // Paused: the picture there and no further, until play.
    host.seek("v.pause(); v.currentTime = 75.5", 75.5);
    let still = host.shown;
    host.run(Duration::from_millis(100), |_| false);
    assert_eq!((host.shown, host.eval("String(v.currentTime)")), (still, "75.5".into()));
    host.js(2, "v.play()");
    host.plays_on(75.5);
    // Past the end of the buffer: the seek waits for the append and ends with it.
    host.log.clear();
    host.shown = None;
    host.js(2, "HOLD = true; v.currentTime = 101.4");
    host.run(Duration::from_millis(100), |_| false);
    assert_eq!((host.eval("v.seeking + ' ' + v.readyState + ' ' + v.currentTime"), host.shown), ("true 1 101.4".into(), None));
    host.js(2, "HOLD = false; tracks.forEach(pump)");
    host.arrive(101.4);
    host.plays_on(101.4);
}

#[test]
fn seeks_after_an_abort_and_a_removal() {
    seeks(Mode { abort: true, remove: true, init: true, ..Mode::default() });
}

#[test]
fn seeks_without_an_abort() {
    seeks(Mode::default());
}

#[test]
fn a_damaged_picture_ends_neither_playback_nor_later_seeks() {
    let Some(mut host) = playing(Mode { abort: true, damaged: Some(6), ..Mode::default() }) else { return };
    // No packet follows the damaged one, so the worker hears of it while it waits for pictures.
    host.seek("const rest = video.splice(7); v.currentTime = 34.4", 34.4);
    host.sound = false;
    assert!(host.run(LIMIT, |h| h.sound && h.shown.is_some_and(|(_, pts)| pts > 34_450_000_000)), "{}", host.state());
    host.run(Duration::from_millis(500), |_| false);
    assert_eq!(host.eval("String(v.error && v.error.message)"), "null");
    host.seek("video.push(...rest); v.currentTime = 81.3", 81.3);
    host.plays_on(81.3);
}

/// Two minutes of film in one go, sixteen times as fast: five switches between renditions, played
/// video evicted by the quota and played audio removed by the page.
fn long_playback(mode: Mode) {
    let Some(mut host) = playing(mode) else { return };
    host.presented.clear();
    host.audible = Audible::default();
    let from = host.shown.unwrap().1;
    host.audible.picture(from);
    let (mut last, mut ending) = ((Instant::now(), from), false);
    let started = Instant::now();
    host.js(2, "v.playbackRate = 16; v.onended = () => log('ended'); v.onresize = () => log('size', v.videoWidth)");
    while !host.log.iter().any(|l| l == "ended") {
        host.turn();
        // Before anything restarts the clock: a stall that this turn ended was one too. The last picture
        // stays while the sound runs out.
        assert!(last.0.elapsed() < Duration::from_secs(5), "playback stopped: {}", host.state());
        for shown in std::mem::take(&mut host.presented) {
            assert!(shown >= last.1, "a picture from {} after {}", shown, last.1);
            if shown > last.1 { last = (Instant::now(), shown); }
            host.audible.picture(shown);
        }
        let shown = last.1;
        if shown > 118_000_000_000 && !std::mem::replace(&mut ending, true) {
            host.js(3, "{
                const end = () => { if (ms.readyState === 'open' && tracks.every(t => t.next === t.segments.length && !t.sb.updating && !t.ops.length)) ms.endOfStream(); };
                tracks.forEach(t => t.sb.addEventListener('updateend', end));
                end();
            }");
        }
    }
    let wall = started.elapsed().as_secs_f64();
    let sizes: Vec<_> = host.log.iter().filter(|l| l.starts_with("size")).cloned().collect();
    assert_eq!(sizes, ["size 128", "size 64", "size 128", "size 64", "size 128"], "{}", host.state());
    let trimmed = host.eval("[v.error, ...tracks.map(t => t.sb.buffered.start(0) > 60)].join()");
    assert_eq!(trimmed, ",true,true", "{}", host.state());
    assert!(!host.log.iter().any(|l| l.contains("error")), "{}", host.state());
    let (film, heard) = ((last.1 - from) as f64 / 1e9, host.audible.film_ns as f64 / 1e9);
    println!("{heard:.1} of {film:.1} seconds heard, played in {wall:.1}");
    assert!(heard > 110., "{heard} of {film} seconds of sound: {}", host.state());
    assert!(film > 4. * wall, "{film} seconds of film took {wall}");
}

#[test]
fn long_playback_goes_on_across_renditions_and_eviction() {
    long_playback(Mode { renditions: true, ..Mode::default() });
}

/// YouTube's pair of containers: H.264 in fragmented MP4 and Opus in WebM.
#[test]
fn long_playback_goes_on_with_mp4_video_and_webm_audio() {
    long_playback(Mode { renditions: true, webm_opus: true, ..Mode::default() });
}
