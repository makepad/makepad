//! WebAudio end to end through the page runtime: the interfaces, the opt-in policy, autoplay
//! gating, tab mute and close, quotas, offline rendering, and the patterns three.js, Google Meet
//! and media-element graphs use. A mock media backend stands in for the host mixer: it hands the
//! test each context's render source, so the test renders realtime contexts itself.
#![cfg(feature = "audio")]

use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_runtime::{AudioAutoplayPolicy, AudioLimits, PageSession, RuntimeConfig, RuntimeEvent, WebAudioPermissionStore, WebAudioPolicy};
use makepad_web_types::media::{
    AudioClockSnapshot, AudioCodecConfig, AudioOutputHandle, AudioOutputSlot, AudioRenderSource, CodecCapability,
    EncodedAudioPacket, EncodedVideoPacket, MediaAudioTap, MediaCodecSupport, MediaDecodeBackend, MediaDecodeError,
    MediaDecoderSession, VideoCodecConfig, VideoFrameSurface, VideoHandle,
};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

type Source = Arc<Mutex<Option<Box<dyn AudioRenderSource>>>>;

/// What the runtime handed the "host": render sources, their mute flags and media taps.
#[derive(Default)]
struct Out {
    sources: Mutex<Vec<Source>>,
    muted: Mutex<Vec<bool>>,
    taps: Mutex<Vec<Arc<dyn MediaAudioTap>>>,
}

#[derive(Clone, Default)]
struct MockAudioBackend(Arc<Out>);

struct Slot(Arc<Out>, usize, Source);
impl AudioOutputSlot for Slot {
    fn set_muted(&self, muted: bool) { self.0.muted.lock().unwrap()[self.1] = muted; }
    fn release(&self) -> Option<Box<dyn AudioRenderSource>> { self.2.lock().unwrap().take() }
}

struct MockSession(Arc<Out>);
impl MediaDecoderSession for MockSession {
    fn configure_video(&mut self, _: VideoCodecConfig, _: u32) -> Result<(), MediaDecodeError> { Ok(()) }
    fn configure_audio(&mut self, _: AudioCodecConfig, _: u32) -> Result<(), MediaDecodeError> { Ok(()) }
    fn wants_video_input(&self) -> bool { true }
    fn wants_audio_input(&self) -> bool { true }
    fn push_video(&mut self, _: EncodedVideoPacket) -> Result<(), MediaDecodeError> { Ok(()) }
    fn push_audio(&mut self, _: EncodedAudioPacket) -> Result<(), MediaDecodeError> { Ok(()) }
    fn end_video_input(&mut self) {}
    fn end_audio_input(&mut self) {}
    fn flush(&mut self, _: u64, _: i64) {}
    fn set_playback_state(&mut self, _: bool, _: f32, _: bool, _: f64) {}
    fn poll_video_frames(&mut self, _: &mut Vec<VideoFrameSurface>) -> Result<(), MediaDecodeError> { Ok(()) }
    fn audio_clock(&self) -> Option<AudioClockSnapshot> { None }
    fn video_eos_reached(&self) -> bool { false }
    fn close(&mut self) {}
    fn set_audio_tap(&mut self, tap: Option<Arc<dyn MediaAudioTap>>) {
        if let Some(t) = tap { self.0.taps.lock().unwrap().push(t); }
    }
}

impl MediaDecodeBackend for MockAudioBackend {
    fn capabilities(&self) -> MediaCodecSupport {
        MediaCodecSupport {
            h264: CodecCapability::default(), hevc: CodecCapability::default(), vp8: CodecCapability::default(), vp9: CodecCapability::default(),
            av1: CodecCapability::default(), aac: true, opus: true, vorbis: true, mp3: true, flac: true,
        }
    }
    fn create_session(&self, _: VideoHandle, _: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn MediaDecoderSession>, MediaDecodeError> {
        Ok(Box::new(MockSession(self.0.clone())))
    }
    fn attach_audio_render(&self, source: Box<dyn AudioRenderSource>) -> Option<AudioOutputHandle> {
        let src: Source = Arc::new(Mutex::new(Some(source)));
        let mut list = self.0.sources.lock().unwrap();
        self.0.muted.lock().unwrap().push(false);
        list.push(src.clone());
        Some(AudioOutputHandle::new(Box::new(Slot(self.0.clone(), list.len() - 1, src))))
    }
}

impl Out {
    /// Renders `frames` stereo frames of source `i` at 48 kHz: the peak of each channel, or `None`
    /// once the source was released.
    fn render(&self, i: usize, frames: usize) -> Option<(f32, f32)> {
        let src = self.sources.lock().unwrap()[i].clone();
        let mut guard = src.lock().unwrap();
        let s = guard.as_mut()?;
        let mut peak = (0.0f32, 0.0f32);
        for _ in 0..frames.div_ceil(128) {
            let (mut l, mut r) = ([0.0f32; 128], [0.0f32; 128]);
            s.render_add(48_000, 0, &mut l, &mut r);
            peak.0 = l.iter().fold(peak.0, |m, v| m.max(v.abs()));
            peak.1 = r.iter().fold(peak.1, |m, v| m.max(v.abs()));
        }
        Some(peak)
    }
    fn released(&self, i: usize) -> bool { self.sources.lock().unwrap()[i].lock().unwrap().is_none() }
}

/// Serves `/a.webm` (a short Opus WebM) on every host, allowing any origin by CORS.
struct Server(Vec<u8>);
impl NetTransport for Server {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        if req.url.path() != "/a.webm" { return Err(NetError::NoMockRoute); }
        let mut res = RawHttpResponse::new(200, self.0.clone());
        res.headers.extend([
            ("Content-Type".into(), "audio/webm".into()),
            ("Content-Length".into(), self.0.len().to_string().into()),
            ("Access-Control-Allow-Origin".into(), "*".into()),
        ]);
        Ok(res)
    }
}

struct Page { p: PageSession, out: Arc<Out>, wake: mpsc::Receiver<()> }

fn config(policy: WebAudioPolicy, autoplay: AudioAutoplayPolicy) -> RuntimeConfig {
    RuntimeConfig { web_audio_policy: policy, audio_autoplay: autoplay, ..RuntimeConfig::default() }
}

impl Page {
    fn new(config: RuntimeConfig, html: &str) -> Self {
        let backend = MockAudioBackend::default();
        let out = backend.0.clone();
        let (notify, wake) = mpsc::channel();
        let config = RuntimeConfig {
            media_backend: Some(Arc::new(backend)),
            wake: Some(Arc::new(move || { let _ = notify.send(()); })),
            ..config
        };
        let mut p = PageSession::with_transport(Size::new(400.0, 300.0), config, Server(opus_webm()));
        p.handle_command(PageCommand::LoadHtml { base_url: "https://page.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        Self { p, out, wake }
    }
    fn allow_all(html: &str) -> Self { Self::new(config(WebAudioPolicy::AllowAll, AudioAutoplayPolicy::Allow), html) }

    fn eval(&mut self, src: &str) -> String {
        let events = self.p.handle_command(PageCommand::EvalJs { id: 1, source: src.into() }, &mut FixedTextMeasurer);
        for ev in events {
            if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = ev {
                assert!(ok, "JS threw: {value}\nsource:\n{src}");
                return value;
            }
        }
        panic!("EvalResult missing");
    }

    fn poll(&mut self) { self.p.poll(&mut FixedTextMeasurer); }

    /// Turns the event loop until `expr` is true (waking on the runtime's wake calls).
    fn until(&mut self, expr: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.poll();
            if self.eval(expr) == "true" { return; }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {expr}");
            let _ = self.wake.recv_timeout(left.min(Duration::from_millis(20)));
        }
    }

    fn click(&mut self) {
        self.p.handle_command(PageCommand::Input(WebInputEvent::MouseDown { x: 5.0, y: 5.0, button: 0, clicks: 1 }), &mut FixedTextMeasurer);
    }
}

// ----- Minimal Opus WebM (EBML) for a progressive <audio src> -----

fn ebml(id: u32, p: &[u8]) -> Vec<u8> {
    let b = id.to_be_bytes();
    let mut out = b[b.iter().position(|&x| x != 0).unwrap_or(3)..].to_vec();
    if p.len() < 0x7f { out.push(0x80 | p.len() as u8) } else { out.extend_from_slice(&(0x4000 | p.len() as u16).to_be_bytes()) }
    out.extend_from_slice(p);
    out
}
fn ebml_u(id: u32, v: u64) -> Vec<u8> { let b = v.to_be_bytes(); ebml(id, &b[b.iter().position(|&x| x != 0).unwrap_or(7)..]) }
fn ebml_f(id: u32, v: f64) -> Vec<u8> { ebml(id, &v.to_be_bytes()) }

fn opus_webm() -> Vec<u8> {
    let hdr = ebml(0x1A45_DFA3, &ebml(0x4282, b"webm"));
    let info = ebml(0x1549_A966, &[ebml_u(0x2AD7_B1, 1_000_000), ebml_f(0x4489, 200.0)].concat());
    let track = ebml(0xAE, &[
        ebml_u(0xD7, 1), ebml_u(0x83, 2), ebml(0x86, b"A_OPUS"), ebml_u(0x23E3_83, 20_000_000),
        ebml(0xE1, &[ebml_f(0xB5, 48_000.0), ebml_u(0x9F, 2)].concat()),
    ].concat());
    let mut cluster = ebml_u(0xE7, 0);
    for i in 0..10i16 {
        let mut b = vec![0x81];
        b.extend_from_slice(&(i * 20).to_be_bytes());
        b.push(0x80);
        b.extend_from_slice(b"OPUS");
        cluster.extend(ebml(0xA3, &b));
    }
    [hdr, vec![0x18, 0x53, 0x80, 0x67, 0xff], info, ebml(0x1654_AE6B, &track), ebml(0x1F43_B675, &cluster)].concat()
}

/// A mono 16-bit PCM WAV of `samples` at `rate`, for `decodeAudioData`.
fn wav(samples: &[i16], rate: u32) -> Vec<u8> {
    let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    for v in [16u32, 1 | (1 << 16), rate, rate * 2, 2 | (16 << 16)] { out.extend_from_slice(&v.to_le_bytes()); }
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend(data);
    out
}

fn js_bytes(b: &[u8]) -> String {
    format!("new Uint8Array([{}]).buffer", b.iter().map(u8::to_string).collect::<Vec<_>>().join(","))
}

/// The W3C interfaces and their hierarchy.
#[test]
fn webaudio_class_hierarchy() {
    let mut pg = Page::allow_all("<p>x</p>");
    let got = pg.eval(r#"
        const ctx = new AudioContext();
        const r = [typeof webkitAudioContext === 'undefined', ctx.baseLatency === 128 / ctx.sampleRate,
            ctx.getOutputTimestamp().performanceTime > 0 && ctx.getOutputTimestamp().performanceTime <= performance.now(),
            ctx instanceof BaseAudioContext, ctx instanceof EventTarget,
            new OfflineAudioContext(1, 128, 48000) instanceof BaseAudioContext,
            ctx.destination instanceof AudioDestinationNode, ctx.destination.numberOfInputs === 1, ctx.destination.numberOfOutputs === 1,
            ctx.listener instanceof AudioListener, ctx.listener.forwardZ.value === -1, ctx.sampleRate === 48000];
        const made = {
            GainNode: ctx.createGain(), OscillatorNode: ctx.createOscillator(), AudioBufferSourceNode: ctx.createBufferSource(),
            ConstantSourceNode: ctx.createConstantSource(), BiquadFilterNode: ctx.createBiquadFilter(),
            IIRFilterNode: ctx.createIIRFilter([1], [1, -0.5]), DelayNode: ctx.createDelay(2), StereoPannerNode: ctx.createStereoPanner(),
            PannerNode: ctx.createPanner(), DynamicsCompressorNode: ctx.createDynamicsCompressor(), WaveShaperNode: ctx.createWaveShaper(),
            ConvolverNode: ctx.createConvolver(), ChannelSplitterNode: ctx.createChannelSplitter(4), ChannelMergerNode: ctx.createChannelMerger(3),
            AnalyserNode: ctx.createAnalyser(), MediaStreamAudioDestinationNode: ctx.createMediaStreamDestination(),
        };
        for (const [name, n] of Object.entries(made)) r.push(n instanceof AudioNode && n.constructor.name === name && n.context === ctx);
        r.push(made.OscillatorNode instanceof AudioScheduledSourceNode, made.GainNode.gain instanceof AudioParam,
            made.ChannelSplitterNode.numberOfOutputs === 4, made.ChannelMergerNode.numberOfInputs === 3,
            made.DelayNode.delayTime.maxValue === 2, made.AnalyserNode.frequencyBinCount === 1024,
            made.MediaStreamAudioDestinationNode.stream instanceof MediaStream,
            made.MediaStreamAudioDestinationNode.stream.getAudioTracks()[0] instanceof MediaStreamTrack);
        const g = new GainNode(ctx, { gain: 0.25, channelCount: 1 });
        const o = new OscillatorNode(ctx, { type: 'square', frequency: 220 });
        r.push(g.gain.value === 0.25, g.channelCount === 1, o.type === 'square', o.frequency.value === 220,
            new AudioBuffer({ length: 4, sampleRate: 8000 }).duration === 0.0005,
            new PeriodicWave(ctx, { real: [0, 1], imag: [0, 0] }) instanceof PeriodicWave);
        const errs = [];
        for (const f of [() => new AudioNode(), () => new AudioParam(), () => GainNode(ctx), () => new GainNode({})]) {
            try { f(); errs.push('none'); } catch (e) { errs.push(e.name); }
        }
        r.map(b => b ? 1 : 0).join('') + '|' + errs.join(',')
    "#);
    let (flags, errs) = got.split_once('|').unwrap();
    assert!(!flags.contains('0'), "class checks (1 = held), in order: {flags}");
    assert_eq!(errs, "TypeError,TypeError,TypeError,TypeError", "illegal constructors and calls without new");
}

#[test]
fn webaudio_autoplay_gesture_gating_and_resume() {
    let mut pg = Page::new(config(WebAudioPolicy::AllowAll, AudioAutoplayPolicy::RequireUserGesture), "<p>x</p>");
    pg.eval(r#"
        window.res = { changes: 0 };
        window.ctx = new AudioContext();
        ctx.onstatechange = () => res.changes++;
        res.initial = ctx.state;
        ctx.resume().then(() => res.resumed = ctx.state);
    "#);
    for _ in 0..3 { pg.poll(); }
    assert_eq!(pg.eval("[res.initial, ctx.state, String(res.resumed), res.changes].join()"), "suspended,suspended,undefined,0",
        "no gesture: the context stays suspended and resume() stays pending");
    pg.click();
    pg.until("res.resumed !== undefined");
    assert_eq!(pg.eval("[ctx.state, res.resumed, res.changes].join()"), "running,running,1", "a gesture runs it and settles resume()");
    pg.eval("ctx.suspend().then(() => res.suspended = ctx.state);");
    pg.until("res.suspended !== undefined");
    pg.click();
    pg.poll();
    assert_eq!(pg.eval("[ctx.state, res.changes].join()"), "suspended,2", "a gesture does not undo a script suspend()");
    pg.eval("ctx.resume().then(() => res.again = ctx.state); window.late = new AudioContext();");
    pg.until("res.again !== undefined");
    assert_eq!(pg.eval("[res.again, late.state].join()"), "running,running", "after a gesture resume() and new contexts run at once");
}

#[test]
fn webaudio_tab_mute_and_close_halts_render() {
    let mut pg = Page::allow_all("<p>x</p>");
    pg.eval(r#"
        window.ctx = new AudioContext();
        const c = new ConstantSourceNode(ctx, { offset: 0.5 });
        c.connect(ctx.destination); c.start();
    "#);
    let (l, r) = pg.out.render(0, 1024).unwrap();
    assert!((l - 0.5).abs() < 1e-4 && (r - 0.5).abs() < 1e-4, "a running context renders: {l} {r}");
    pg.p.handle_command(PageCommand::SetMuted(true), &mut FixedTextMeasurer);
    assert!(pg.out.muted.lock().unwrap()[0], "tab mute mutes the context's output slot");
    pg.eval("window.late = new AudioContext();");
    assert!(pg.out.muted.lock().unwrap()[1], "a context made in a muted tab starts muted");
    pg.p.handle_command(PageCommand::SetMuted(false), &mut FixedTextMeasurer);
    assert!(!pg.out.muted.lock().unwrap()[0], "unmute");
    pg.eval("ctx.close().then(() => window.closedState = ctx.state);");
    pg.until("window.closedState === 'closed'");
    assert!(pg.out.released(0) && pg.out.render(0, 128).is_none(), "close() frees the output slot");
    pg.p.handle_command(PageCommand::LoadHtml { base_url: "https://page.test/next".into(), html: "<p>y</p>".into() }, &mut FixedTextMeasurer);
    assert!(pg.out.released(1), "leaving the document closes its contexts");
}

#[test]
fn webaudio_quotas_max_contexts_nodes_buffers_delay() {
    let limits = AudioLimits { max_contexts_per_origin: 2, max_nodes_per_context: 8, max_decoded_buffer_bytes: 4096, ..AudioLimits::default() };
    let mut pg = Page::new(RuntimeConfig { audio_limits: limits, ..config(WebAudioPolicy::AllowAll, AudioAutoplayPolicy::Allow) }, "<p>x</p>");
    let got = pg.eval(r#"
        const name = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        const a = new AudioContext(), b = new AudioContext();
        const r = [name(() => new AudioContext())];
        b.close();
        r.push(name(() => window.c = new AudioContext()));
        let nodes = 0, err = '';
        for (;;) { try { a.createGain(); nodes++; } catch (e) { err = e.name; break; } if (nodes > 20) break; }
        r.push(nodes, err);
        r.push(name(() => a.createBuffer(1, 512, 48000)), name(() => a.createBuffer(1, 512, 48000)), name(() => a.createBuffer(1, 512, 48000)));
        r.push(name(() => a.createBuffer(1, 2048, 48000)));
        r.push(name(() => c.createDelay(180)), name(() => c.createDelay(0)), name(() => c.createDelay(179)), c.createDelay(5).delayTime.maxValue);
        r.join()
    "#);
    assert_eq!(got, "QuotaExceededError,ok,7,QuotaExceededError,ok,ok,QuotaExceededError,QuotaExceededError,NotSupportedError,NotSupportedError,ok,5",
        "contexts (2), nodes (8 with the destination), buffer bytes (4096), and a maxDelayTime in (0, 180) s (W3C)");
}

#[test]
fn webaudio_offline_rendering_wpt_suite() {
    let mut pg = Page::allow_all("<p>x</p>");
    pg.eval(&format!(r#"
        window.res = {{}};
        const ramp = new OfflineAudioContext({{ numberOfChannels: 1, length: 4800, sampleRate: 48000 }});
        const src = new ConstantSourceNode(ramp, {{ offset: 1 }});
        const g = ramp.createGain();
        g.gain.setValueAtTime(0, 0);
        g.gain.linearRampToValueAtTime(1, 0.1);
        src.connect(g).connect(ramp.destination);
        src.start();
        ramp.oncomplete = e => res.event = e instanceof OfflineAudioCompletionEvent && e.renderedBuffer.length;
        ramp.startRendering().then(b => {{
            const d = b.getChannelData(0);
            res.ramp = [b.length, b.sampleRate, d[0], d[2400].toFixed(3), d[4799].toFixed(3), ramp.state].join();
        }});
        ramp.startRendering().catch(e => res.twice = e.name);

        const play = new OfflineAudioContext(1, 8, 48000);
        const buf = play.createBuffer(1, 4, 48000);
        buf.copyToChannel(Float32Array.of(0.1, 0.2, 0.3, 0.4), 0);
        const bs = play.createBufferSource();
        bs.buffer = buf;
        bs.connect(play.destination);
        bs.onended = () => res.ended = true;
        bs.start();
        play.startRendering().then(b => res.play = Array.from(b.getChannelData(0), v => v.toFixed(1)).join(' '));

        const sus = new OfflineAudioContext(1, 9600, 48000);
        const one = new ConstantSourceNode(sus);
        const sg = new GainNode(sus);
        one.connect(sg).connect(sus.destination);
        one.start();
        sus.suspend(0.1).then(() => {{ res.susState = sus.state; sg.gain.value = 0.5; sus.resume(); }});
        sus.startRendering().then(b => {{ const d = b.getChannelData(0); res.sus = [d[100], d[9000]].join(); }});

        const wav = {wav};
        play.decodeAudioData(wav).then(b => res.dec = [b.length, b.sampleRate, b.getChannelData(0)[1].toFixed(2)].join());
        res.detached = wav.byteLength;
        play.decodeAudioData(new Uint8Array([1, 2, 3, 4]).buffer, null, e => res.decErrCb = e.name).catch(e => res.decErr = e.name);
    "#, wav = js_bytes(&wav(&[0, 16384, -16384, 8192], 48_000))));
    pg.until("res.ramp !== undefined && res.play !== undefined && res.sus !== undefined && res.dec !== undefined && res.decErrCb !== undefined");
    assert_eq!(pg.eval("res.ramp"), "4800,48000,0,0.500,1.000,closed", "a linear gain ramp renders sample-exact");
    assert_eq!(pg.eval("[res.event, res.twice].join()"), "4800,InvalidStateError", "oncomplete, and startRendering() runs once");
    assert_eq!(pg.eval("[res.play, res.ended].join()"), "0.1 0.2 0.3 0.4 0.0 0.0 0.0 0.0,true", "an AudioBuffer plays back exactly, then ends");
    assert_eq!(pg.eval("[res.susState, res.sus].join()"), "suspended,1,0.5", "suspend(t) pauses rendering for a graph change");
    assert_eq!(pg.eval("[res.dec, res.detached].join()"), "4,48000,0.50,0", "decodeAudioData decodes WAV and detaches the bytes");
    assert_eq!(pg.eval("[res.decErr, res.decErrCb].join()"), "EncodingError,EncodingError", "undecodable bytes reject and call back");
}

#[test]
fn webaudio_threejs_positional_audio_pattern() {
    let mut pg = Page::allow_all("<p>x</p>");
    // The calls three.js's AudioListener and PositionalAudio make, rendered offline.
    pg.eval(r#"
        window.res = {};
        const ctx = new OfflineAudioContext(2, 4800, 48000);
        const listener = ctx.listener;
        const t = ctx.currentTime;
        listener.positionX.linearRampToValueAtTime(0, t); listener.positionY.linearRampToValueAtTime(0, t);
        listener.positionZ.linearRampToValueAtTime(0, t);
        listener.forwardX.linearRampToValueAtTime(0, t); listener.forwardY.linearRampToValueAtTime(0, t);
        listener.forwardZ.linearRampToValueAtTime(-1, t);
        listener.upX.linearRampToValueAtTime(0, t); listener.upY.linearRampToValueAtTime(1, t); listener.upZ.linearRampToValueAtTime(0, t);
        const gain = ctx.createGain();
        gain.connect(ctx.destination);
        const panner = ctx.createPanner();
        panner.panningModel = 'HRTF'; panner.distanceModel = 'inverse';
        panner.refDistance = 1; panner.maxDistance = 10000; panner.rolloffFactor = 1;
        panner.coneInnerAngle = 360; panner.coneOuterAngle = 0; panner.coneOuterGain = 0;
        panner.connect(gain);
        panner.positionX.setValueAtTime(4, t); panner.positionY.setValueAtTime(0, t); panner.positionZ.setValueAtTime(0, t);
        panner.orientationX.setValueAtTime(0, t); panner.orientationY.setValueAtTime(0, t); panner.orientationZ.setValueAtTime(1, t);
        const buffer = ctx.createBuffer(1, 480, 48000);
        buffer.getChannelData(0).fill(0.8);
        const source = ctx.createBufferSource();
        source.buffer = buffer; source.loop = true; source.playbackRate.setValueAtTime(1, t);
        source.connect(panner);
        source.start(0);
        res.attrs = [panner.panningModel, panner.distanceModel, panner.refDistance, source.loop, buffer.getChannelData(0)[5].toFixed(1)].join();
        ctx.startRendering().then(b => {
            const peak = c => b.getChannelData(c).reduce((m, v) => Math.max(m, Math.abs(v)), 0);
            res.l = peak(0); res.r = peak(1);
        });
    "#);
    pg.until("res.r !== undefined");
    assert_eq!(pg.eval("res.attrs"), "HRTF,inverse,1,true,0.8", "panner and source attributes round-trip");
    let (l, r): (f64, f64) = (pg.eval("res.l").parse().unwrap(), pg.eval("res.r").parse().unwrap());
    assert!(r > 0.05 && r > l * 4.0, "a source to the listener's right renders mostly right: l {l} r {r}");
    assert!(r < 0.8 * 0.5, "inverse distance at 4 m attenuates (r {r})");
}

#[test]
fn webaudio_google_meet_stream_meter_pattern() {
    let mut pg = Page::allow_all("<p>x</p>");
    // A Meet-style level meter: a MediaStream into an analyser that nothing else pulls.
    pg.eval(r#"
        window.ctx = new AudioContext();
        const osc = new OscillatorNode(ctx, { frequency: 1000 });
        const dest = ctx.createMediaStreamDestination();
        osc.connect(dest); osc.start();
        window.stream = new MediaStream(dest.stream.getTracks());
        const src = ctx.createMediaStreamSource(stream);
        window.an = new AnalyserNode(ctx, { fftSize: 512, smoothingTimeConstant: 0 });
        src.connect(an);
        window.level = () => {
            const td = new Float32Array(an.fftSize); an.getFloatTimeDomainData(td);
            const fq = new Float32Array(an.frequencyBinCount); an.getFloatFrequencyData(fq);
            const bytes = new Uint8Array(an.frequencyBinCount); an.getByteFrequencyData(bytes);
            const peakBin = fq.indexOf(Math.max(...fq));
            return [td.reduce((m, v) => Math.max(m, Math.abs(v)), 0).toFixed(1), peakBin, bytes[peakBin]].join();
        };
    "#);
    pg.out.render(0, 4800).unwrap();
    // 1 kHz at 48 kHz with 512 points sits in bin 1000 / (48000 / 512) = 10.67.
    let level = pg.eval("level()");
    let v: Vec<&str> = level.split(',').collect();
    assert_eq!(v[0], "1.0", "the analyser sees the stream's full-scale tone");
    assert!(matches!(v[1], "10" | "11"), "the spectrum peaks at 1 kHz: {level}");
    assert_eq!(v[2], "255", "the byte spectrum is full scale at the peak: {level}");
    assert_eq!(pg.eval("[stream.active, stream.getAudioTracks().length, stream.getVideoTracks().length].join()"), "true,1,0");
    pg.eval("stream.getAudioTracks()[0].enabled = false;");
    pg.out.render(0, 4800).unwrap();
    assert_eq!(pg.eval("level().split(',')[0]"), "0.0", "a disabled track feeds silence");
    pg.eval("stream.getAudioTracks()[0].stop();");
    assert_eq!(pg.eval("[stream.getAudioTracks()[0].readyState, stream.active].join()"), "ended,false");
    // An empty stream takes WebAudio tracks, and its source plays the first by id.
    pg.eval(r#"
        const tone = gain => {
            const d = ctx.createMediaStreamDestination(), o = new OscillatorNode(ctx), g = new GainNode(ctx, { gain });
            o.connect(g).connect(d); o.start();
            return d.stream.getAudioTracks()[0];
        };
        const tracks = [tone(1), tone(0.5)].sort((a, b) => a.id < b.id ? -1 : 1);
        window.both = new MediaStream();
        both.addTrack(tracks[1]); both.addTrack(tracks[0]);
        window.first = new AnalyserNode(ctx, { fftSize: 512 });
        ctx.createMediaStreamSource(both).connect(first);
        window.peak = () => { const td = new Float32Array(512); first.getFloatTimeDomainData(td); return Math.max(...td).toFixed(1); };
    "#);
    pg.out.render(0, 4800).unwrap();
    assert_eq!(pg.eval("[both.active, both.getAudioTracks().length, peak()].join()"), "true,2,1.0");
    pg.eval("both.removeTrack(both.getAudioTracks()[0]);");
    assert_eq!(pg.eval("both.getTracks().length"), "1");
}

#[test]
fn webaudio_media_element_source_divert_and_cors_taint() {
    let mut pg = Page::allow_all(r#"<audio id="x" src="https://cdn.test/a.webm"></audio>
        <audio id="y" crossorigin="anonymous" src="https://cdn.test/a.webm"></audio>"#);
    let got = pg.eval(r#"
        window.ctx = new AudioContext();
        const x = document.getElementById('x'), y = document.getElementById('y');
        window.sx = ctx.createMediaElementSource(x);
        window.sy = new MediaElementAudioSourceNode(ctx, { mediaElement: y });
        let again = '';
        try { ctx.createMediaElementSource(x); } catch (e) { again = e.name; }
        let offline = '';
        try { new MediaElementAudioSourceNode(new OfflineAudioContext(1, 1, 48000), { mediaElement: x }); } catch (e) { offline = e.name; }
        sx.connect(ctx.destination);
        [sx.mediaElement === x, sx.numberOfInputs, again, offline].join()
    "#);
    assert_eq!(got, "true,0,InvalidStateError,NotSupportedError", "one source node per element, realtime contexts only");
    pg.until("x.readyState >= 1 && y.readyState >= 1");
    assert_eq!(pg.out.taps.lock().unwrap().len(), 2, "both elements' decoder sessions are diverted into their source nodes");
    let feed = |out: &Out| for t in out.taps.lock().unwrap().iter() { t.push_48k_stereo(&[0.5; 2400], &[0.5; 2400]); };
    feed(&pg.out);
    let (l, r) = pg.out.render(0, 2400).unwrap();
    assert!(l == 0.0 && r == 0.0, "cross-origin media without CORS is tainted: the source renders silence ({l} {r})");
    pg.eval("sx.disconnect(); sy.connect(ctx.destination);");
    feed(&pg.out);
    let (l, r) = pg.out.render(0, 2400).unwrap();
    assert!(l > 0.4 && r > 0.4, "crossorigin media that passed CORS plays through the graph ({l} {r})");
}

#[test]
fn webaudio_strict_opt_in_policy_default_disabled_and_per_origin() {
    let probe = "['AudioContext', 'BaseAudioContext', 'OfflineAudioContext'].map(n => typeof window[n]).join()";
    let mut off = Page::new(RuntimeConfig::default(), "<p>x</p>");
    assert_eq!(off.eval(probe), "undefined,undefined,undefined", "WebAudio is off by default, with no stub");

    let store = Arc::new(WebAudioPermissionStore::new());
    let prompt = RuntimeConfig { web_audio_permissions: Some(store.clone()), ..config(WebAudioPolicy::PromptPerOrigin, AudioAutoplayPolicy::Allow) };
    let mut pg = Page::new(prompt, "<p>x</p>");
    assert_eq!(pg.eval(probe), "function,function,function", "PromptPerOrigin exposes the interfaces");
    let names = pg.eval(r#"
        const name = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        [name(() => new AudioContext()), name(() => new OfflineAudioContext(1, 128, 48000))].join()
    "#);
    assert_eq!(names, "NotAllowedError,NotAllowedError", "an origin without a grant gets no context");
    assert!(pg.out.sources.lock().unwrap().is_empty(), "a refused context takes no output slot");
    store.allow_origin("https://evil.test".into());
    assert_eq!(pg.eval("(() => { try { new AudioContext(); return 'ok'; } catch (e) { return e.name; } })()"), "NotAllowedError",
        "a grant for another origin does not apply");
    store.allow_origin("https://page.test".into());
    assert_eq!(pg.eval("(window.ac = new AudioContext()).state"), "suspended", "a granted origin gets the full API, suspended at first (W3C)");
    pg.until("ac.state === 'running'");
    assert_eq!(pg.out.sources.lock().unwrap().len(), 1);
    store.allow_origin("null".into());
    assert!(!store.is_allowed(WebAudioPolicy::PromptPerOrigin, "null"), "an opaque origin is never granted");
}

#[test]
fn webaudio_buffer_shares_playback_then_reclaims_versions_on_close_and_gc() {
    let limits = AudioLimits { max_decoded_buffer_bytes: 4096, ..AudioLimits::default() };
    let mut pg = Page::new(RuntimeConfig { audio_limits: limits, ..config(WebAudioPolicy::AllowAll, AudioAutoplayPolicy::Allow) }, "");
    assert_eq!(pg.eval(r#"
        window.ctx = new AudioContext();
        window.buf = ctx.createBuffer(1, 512, 48000);
        buf.getChannelData(0).fill(0.25);
        function play() {
            const src = ctx.createBufferSource();
            src.buffer = buf;
            src.connect(ctx.destination);
            src.start();
        }
        play(); play();
        buf.copyToChannel(Float32Array.of(0.625), 0);
        function allocate(n) {
            try { return ctx.createBuffer(1, n, 48000).length; }
            catch (e) { return e.name; }
        }
        [buf.getChannelData(0)[0], allocate(1)].join()
    "#), "0.625,QuotaExceededError");
    let (left, right) = pg.out.render(0, 128).unwrap();
    assert_eq!((left, right), (0.5, 0.5), "both sources play the acquired content");
    pg.eval("window.clock = ctx.currentTime; ctx.close();");
    pg.poll();
    assert!(pg.out.released(0));
    assert_eq!(pg.eval("[ctx.currentTime === clock, ctx.state, allocate(512)].join()"), "true,closed,512");
    pg.eval("window.view = buf.getChannelData(0); window.buf = null;");
    pg.p.collect_garbage();
    assert_eq!(pg.eval("[view[0], allocate(1024)].join()"), "0.625,1024",
        "a retained closed context no longer roots disconnected wrappers or the old graph");
}

#[test]
fn webaudio_decode_queue_shares_pcm_budget_and_releases_it_after_collection() {
    let limits = AudioLimits { max_decoded_buffer_bytes: 16, ..AudioLimits::default() };
    let mut pg = Page::new(RuntimeConfig { audio_limits: limits, ..config(WebAudioPolicy::AllowAll, AudioAutoplayPolicy::Allow) }, "");
    let input = js_bytes(&wav(&[0, 16384, -16384, 8192], 48_000));
    pg.eval(&format!(r#"
        const ctx = new AudioContext();
        window.log = [];
        function decode() {{
            const bytes = {input};
            ctx.decodeAudioData(bytes, b => window.keep = b, e => log.push('callback ' + e.name))
               .then(b => log.push(b.length), e => log.push(e.name));
            return bytes.byteLength;
        }}
        window.detached = [decode(), decode()];
    "#));
    pg.until("log.length === 3");
    assert_eq!(pg.eval("[detached, log, keep.getChannelData(0)[1]].join()"),
        "0,0,4,callback EncodingError,EncodingError,0.5");
    pg.eval("window.keep = null;");
    pg.p.collect_garbage();
    assert_eq!(pg.eval("decode()"), "0");
    pg.until("log.length > 3");
    assert_eq!(pg.eval("[log[3], keep.length, keep.getChannelData(0)[2]].join()"), "4,4,-0.5");
}

#[test]
fn webaudio_idle_turn_reclaims_replaced_curves_and_unblocks_rendering() {
    let limits = AudioLimits { max_nodes_per_context: 8, max_automation_events: 64, ..AudioLimits::default() };
    let mut pg = Page::new(RuntimeConfig { audio_limits: limits, ..config(WebAudioPolicy::AllowAll, AudioAutoplayPolicy::Allow) }, "");
    pg.eval(r#"
        const ctx = new AudioContext(), src = ctx.createConstantSource(), shape = ctx.createWaveShaper();
        src.connect(shape).connect(ctx.destination);
        src.start();
        const curve = Float32Array.of(0.5, 0.5);
        for (let i = 0; i < 2200; i++) shape.curve = curve;
        shape.curve = Float32Array.of(0.75, 0.75);
    "#);
    // With no further script calls, the first 2048 returns fill the engine's retirement ring.
    assert_eq!(pg.out.render(0, 128 * 16), Some((0.5, 0.5)));
    assert!(pg.p.next_wakeup().is_some_and(|d| d <= Duration::from_millis(10)));
    pg.poll();
    assert_eq!(pg.out.render(0, 128 * 2), Some((0.75, 0.75)));
    pg.poll();
    pg.eval("ctx.close()");
}

#[test]
fn webaudio_queued_offline_chunks_reserve_and_release_their_rounded_size() {
    let limits = AudioLimits { max_decoded_buffer_bytes: 1024, ..AudioLimits::default() };
    let mut pg = Page::new(RuntimeConfig { audio_limits: limits, ..config(WebAudioPolicy::AllowAll, AudioAutoplayPolicy::Allow) }, "");
    pg.eval(r#"
        const make = () => new OfflineAudioContext({length: null, sampleRate: 48000});
        const first = make(), next = make();
        window.res = {};
        first.startRendering(129).catch(e => res.cancelled = e.name);
        next.startRendering().catch(e => res.full = e.name);
        first.close();
        next.startRendering(129).then(b => res.frames = b.length);
    "#);
    pg.until("res.frames !== undefined && res.full !== undefined && res.cancelled !== undefined");
    assert_eq!(pg.eval("[res.frames, res.full, res.cancelled].join()"), "256,QuotaExceededError,AbortError");
}

#[test]
fn webaudio_default_buffer_budget_accepts_long_audio() {
    let mut pg = Page::new(RuntimeConfig {
        max_js_heap_bytes: 512 * 1024 * 1024,
        ..config(WebAudioPolicy::AllowAll, AudioAutoplayPolicy::Allow)
    }, "");
    assert_eq!(pg.eval(r#"
        const frames = 48000 * 360;
        const b = new AudioBuffer({length: frames, sampleRate: 48000});
        b.copyToChannel(Float32Array.of(0.75), 0, frames - 1);
        const last = new Float32Array(1);
        b.copyFromChannel(last, 0, frames - 1);
        [b.duration, last[0]].join()
    "#), "360,0.75");
}
