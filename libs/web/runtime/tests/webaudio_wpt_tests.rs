//! WebAudio behaviour the web platform tests check: render size hints, incremental offline
//! rendering, `ScriptProcessorNode`, connections to the listener, detached frames and worklets
//! under a quantum other than 128.
#![cfg(feature = "audio")]

use makepad_web_runtime::{AudioAutoplayPolicy, PageSession, RuntimeConfig, RuntimeEvent, WebAudioPolicy};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::mpsc;
use std::time::{Duration, Instant};

struct Page { p: PageSession, wake: mpsc::Receiver<()> }

impl Page {
    fn new() -> Self {
        let (notify, wake) = mpsc::channel();
        let config = RuntimeConfig {
            web_audio_policy: WebAudioPolicy::AllowAll,
            audio_autoplay: AudioAutoplayPolicy::Allow,
            wake: Some(std::sync::Arc::new(move || { let _ = notify.send(()); })),
            ..RuntimeConfig::default()
        };
        let mut p = PageSession::new(Size::new(400.0, 300.0), config);
        let html = "<p>x</p>".into();
        p.handle_command(PageCommand::LoadHtml { base_url: "https://page.test/".into(), html }, &mut FixedTextMeasurer);
        Self { p, wake }
    }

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

    /// Runs the body of an async function and turns the event loop until it returns.
    fn run(&mut self, body: &str) -> String {
        self.eval(&format!(
            "globalThis.result = undefined; (async () => {{ {body} }})().then(v => result = String(v), e => result = 'threw ' + e); 0"
        ));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.p.poll(&mut FixedTextMeasurer);
            if self.eval("result !== undefined") == "true" { return self.eval("result"); }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out: {body}");
            let _ = self.wake.recv_timeout(left.min(Duration::from_millis(5)));
        }
    }
}

/// `name(promise)` or `name(function)`: the `DOMException` or error name it fails with.
const FAILS: &str = "globalThis.fails = async f => { try { await (typeof f === 'function' ? f() : f); return 'ok'; } catch (e) { return e.name; } };";

#[test]
fn render_size_hint_sets_the_quantum() {
    let mut page = Page::new();
    page.eval(FAILS);
    let got = page.run(r#"
        const offline = hint => new OfflineAudioContext({length: 1000, sampleRate: 48000, renderSizeHint: hint});
        const r = [offline('default'), offline('hardware'), offline(1), offline(129), offline(288000)].map(c => c.renderQuantumSize);
        for (const bad of [0, -1, 288001, 'large']) r.push(await fails(() => offline(bad)));
        const live = new AudioContext({renderSizeHint: 4096});
        r.push(live.renderQuantumSize, live.baseLatency === 4096 / live.sampleRate);
        // Any quantum renders the same samples, and a suspend lands on a multiple of it.
        for (const q of [1, 100, 256, 4096]) {
            const c = new OfflineAudioContext({length: 8192, sampleRate: 48000, renderSizeHint: q});
            const s = new ConstantSourceNode(c);
            const d = new DelayNode(c);
            s.offset.setValueAtTime(0, 0);
            s.offset.linearRampToValueAtTime(8192, 8192 / 48000);
            d.delayTime.value = 16 / 48000;
            s.connect(d).connect(c.destination);
            s.start();
            let at;
            c.suspend(150 / 48000).then(() => { at = Math.round(c.currentTime * 48000); c.resume(); });
            const data = (await c.startRendering()).getChannelData(0);
            r.push(at, data.every((v, i) => Math.abs(v - Math.max(0, i - 16)) < 0.01));
        }
        return r.join();
    "#);
    assert_eq!(got, "128,128,1,129,288000,NotSupportedError,NotSupportedError,NotSupportedError,TypeError,4096,true,\
150,true,200,true,256,true,4096,true");
}

#[test]
fn offline_contexts_render_in_chunks_and_close() {
    let mut page = Page::new();
    page.eval(FAILS);
    let got = page.run(r#"
        const make = length => new OfflineAudioContext({numberOfChannels: 2, sampleRate: 44100, renderSizeHint: 256, length});
        const finite = make(1000);
        const chunks = [finite.startRendering(300), finite.startRendering(256), finite.startRendering()];
        const r = [await fails(finite.startRendering(1))];
        r.push((await Promise.all(chunks)).map(b => b.length).join('+'), finite.state);
        const endless = make(null);
        r.push(endless.length, (await endless.startRendering()).length, endless.state, (await endless.startRendering(300)).length);
        const pending = endless.startRendering(441000);
        await endless.close();
        r.push(await fails(pending), endless.state, await fails(endless.close()), await fails(endless.startRendering()));
        return r.join();
    "#);
    assert_eq!(got, "InvalidStateError,512+256+232,closed,,256,running,512,AbortError,closed,InvalidStateError,InvalidStateError");
}

#[test]
fn script_processor_processes_offline_blocks_in_order() {
    let mut page = Page::new();
    page.eval(FAILS);
    let got = page.run(r#"
        const ctx = new OfflineAudioContext(1, 4096, 48000);
        const r = [];
        for (const args of [[100], [256, 0, 0], [256, 33, 1]]) r.push(await fails(() => ctx.createScriptProcessor(...args)));
        r.push(await fails(() => new OfflineAudioContext({length: 8, sampleRate: 48000, renderSizeHint: 100}).createScriptProcessor(256)));
        const node = ctx.createScriptProcessor(512, 1, 1);
        r.push(node instanceof ScriptProcessorNode, node.bufferSize, node.channelCount, node.channelCountMode,
            await fails(() => { node.channelCount = 2; }));
        const source = new ConstantSourceNode(ctx, {offset: 2});
        source.connect(node).connect(ctx.destination);
        source.start();
        const times = [];
        node.onaudioprocess = e => {
            times.push(Math.round(e.playbackTime * 48000));
            const input = e.inputBuffer.getChannelData(0), output = e.outputBuffer.getChannelData(0);
            for (let i = 0; i < output.length; i++) output[i] = input[i] + times.length;
        };
        const data = (await ctx.startRendering()).getChannelData(0);
        r.push(times.length, times[0], times[1]);
        r.push(data[0], data[1023], data[1024], data[1536], data[4095]);
        return r.join();
    "#);
    assert_eq!(got, "IndexSizeError,IndexSizeError,IndexSizeError,NotSupportedError,true,512,1,explicit,NotSupportedError,\
8,1024,1536,0,0,3,4,8");
}

#[test]
fn listener_params_take_connections() {
    let mut page = Page::new();
    let got = page.run(r#"
        const render = async connected => {
            const ctx = new OfflineAudioContext(2, 512, 48000);
            const source = new ConstantSourceNode(ctx);
            const panner = new PannerNode(ctx);
            const move = new ConstantSourceNode(ctx, {offset: 10});
            source.connect(panner).connect(ctx.destination);
            if (connected) move.connect(ctx.listener.positionX);
            else { move.connect(ctx.listener.positionX); move.disconnect(ctx.listener.positionX); }
            source.start(); move.start();
            const b = await ctx.startRendering();
            return [b.getChannelData(0)[256], b.getChannelData(1)[256]];
        };
        const [l, r] = await render(true), [l0, r0] = await render(false);
        // The listener moved right of the source, so the source is heard on the left.
        return [l > r * 4, Math.abs(l0 - r0) < 1e-6, l0 > 0.5].join();
    "#);
    assert_eq!(got, "true,true,true");
}

#[test]
fn a_removed_frame_closes_its_contexts() {
    let mut page = Page::new();
    page.eval(FAILS);
    let got = page.run(r#"
        const frame = document.body.appendChild(document.createElement('iframe'));
        const win = frame.contentWindow;
        const live = new win.AudioContext(), offline = new win.OfflineAudioContext(1, 128, 48000);
        const mine = new AudioContext();
        const r = [live.state !== 'closed', live.getOutputTimestamp().performanceTime <= mine.getOutputTimestamp().performanceTime];
        frame.remove();
        r.push(live.state, offline.state, mine.state !== 'closed');
        for (const p of [() => live.suspend(), () => live.resume(), () => offline.close(), () => offline.startRendering(),
            () => live.decodeAudioData(new ArrayBuffer(1)), () => new win.AudioContext()]) r.push(await fails(p));
        return r.join();
    "#);
    assert_eq!(got, format!("true,true,closed,closed,true,{}", ["InvalidStateError"; 6].join(",")));
}

#[test]
fn worklets_process_whole_quanta() {
    let mut page = Page::new();
    let got = page.run(r#"
        const code = `registerProcessor('p', class extends AudioWorkletProcessor {
            process(inputs, outputs) {
                const out = outputs[0][0], input = inputs[0][0];
                for (let i = 0; i < out.length; i++) out[i] = input ? input[i] * 1000 + out.length : out.length;
                this.port.postMessage([renderQuantumSize, out.length]);
                return true;
            }
        });`;
        const url = URL.createObjectURL(new Blob([code], {type: 'text/javascript'}));
        const r = [];
        for (const q of [64, 256]) {
            const ctx = new OfflineAudioContext({length: 1024, sampleRate: 48000, renderSizeHint: q});
            await ctx.audioWorklet.addModule(url);
            const node = new AudioWorkletNode(ctx, 'p');
            const seen = new Promise(resolve => node.port.onmessage = e => resolve(e.data.join(' ')));
            const source = new ConstantSourceNode(ctx, {offset: 2});
            source.connect(node).connect(ctx.destination);
            source.start();
            const data = (await ctx.startRendering()).getChannelData(0);
            // Above 128 frames the processor's input arrives a quantum late.
            r.push(await seen, data[0], data[512]);
        }
        return r.join();
    "#);
    assert_eq!(got, "64 64,2064,2064,256 256,256,2256");
}

#[test]
fn audio_param_attributes_are_on_the_prototypes() {
    let mut page = Page::new();
    let got = page.run(r#"
        const ctx = new OfflineAudioContext(1, 128, 48000);
        const node = ctx.createBiquadFilter();
        const names = o => Object.keys(Object.getPrototypeOf(o)).filter(k => o[k] instanceof AudioParam).sort().join(' ');
        const get = Object.getOwnPropertyDescriptor(BiquadFilterNode.prototype, 'Q').get;
        const delay = ctx.createDelay(1.5).delayTime;
        delay.value = -1;
        const low = delay.value;
        delay.value = 9;
        const top = node.gain.maxValue === Math.fround(40 * Math.fround(Math.log10(3.4028234663852886e38)));
        return [names(node), names(ctx.listener).split(' ').length, get.call(node) === node.Q, low, delay.value, top].join();
    "#);
    assert_eq!(got, "Q detune frequency gain,9,true,0,1.5,true");
}

#[test]
fn a_processor_constructor_cannot_return_another_nodes_processor() {
    let mut page = Page::new();
    let got = page.run(r#"
        const code = `let first; registerProcessor('one', class extends AudioWorkletProcessor {
            constructor() { super(); first ||= this; return first; }
            process(inputs, outputs) { outputs[0][0].fill(1); return true; }
        });`;
        const ctx = new OfflineAudioContext(1, 256, 48000);
        await ctx.audioWorklet.addModule(URL.createObjectURL(new Blob([code], {type: 'text/javascript'})));
        const a = new AudioWorkletNode(ctx, 'one'), b = new AudioWorkletNode(ctx, 'one');
        let errors = 0;
        b.onprocessorerror = () => errors++;
        b.connect(ctx.destination);
        const data = (await ctx.startRendering()).getChannelData(0);
        return [data[0], errors].join();
    "#);
    assert_eq!(got, "0,1");
}

#[test]
fn attributes_live_on_prototypes_and_promise_operations_reject() {
    let mut page = Page::new();
    page.eval(FAILS);
    let got = page.run(r#"
        const c = new OfflineAudioContext(1, 128, 48000);
        const g = new GainNode(c);
        const r = [Object.keys(g).length, 'context' in AudioNode.prototype, 'gain' in GainNode.prototype, g.context === c];
        r.push(GainNode.length, OfflineAudioContext.length);
        r.push(await fails(OfflineAudioContext.prototype.startRendering.call({})));
        r.push(await fails(AudioContext.prototype.close.call({})));
        r.push(await fails(() => new AnalyserNode(c).getFloatFrequencyData()));
        const live = new AudioContext();
        live.listener.setPosition(1, 2, 3);
        r.push(live.listener.positionY.value);
        const out = live.createMediaStreamDestination().stream;
        const copy = new MediaStream(out.getTracks().map(t => t.clone()));
        r.push(live.createMediaStreamSource(copy).mediaStream === copy);
        r.push(live.createMediaStreamTrackSource(copy.getTracks()[0]).numberOfOutputs);
        const done = new OfflineAudioCompletionEvent('complete', {renderedBuffer: c.createBuffer(1, 1, 48000)});
        r.push(done.type, done.renderedBuffer.length);
        return r.join();
    "#);
    assert_eq!(got, "0,true,true,true,1,1,TypeError,TypeError,TypeError,2,true,1,complete,1");
}

#[test]
fn worklet_scope_has_dom_exceptions() {
    let mut page = Page::new();
    let got = page.run(r#"
        const source = `
            const names = [];
            const attempt = f => { try { f(); names.push('ok'); } catch (e) { names.push(e.name + ' ' + (e instanceof DOMException)); } };
            class P extends AudioWorkletProcessor { process() { return false; } }
            class Twice extends AudioWorkletProcessor { static get parameterDescriptors() { return [{name: 'a'}, {name: 'a'}]; } process() {} }
            registerProcessor('p', P);
            attempt(() => registerProcessor('p', P));
            attempt(() => registerProcessor('twice', Twice));
            attempt(() => { throw new QuotaExceededError('full', {quota: 1, requested: 2}); });
            registerProcessor('report', class extends AudioWorkletProcessor {
                constructor() {
                    super();
                    this.port.postMessage([names, new DOMException('made here', 'SyntaxError')]);
                }
                process() { return false; }
            });
        `;
        const c = new OfflineAudioContext(1, 256, 48000);
        await c.audioWorklet.addModule(URL.createObjectURL(new Blob([source], {type: 'text/javascript'})));
        const node = new AudioWorkletNode(c, 'report');
        const message = new Promise(resolve => node.port.onmessage = m => resolve(m.data));
        await c.startRendering();
        const [names, e] = await message;
        return [...names, e instanceof DOMException, e.name, e.message].join();
    "#);
    assert_eq!(got, "NotSupportedError true,NotSupportedError true,QuotaExceededError true,true,SyntaxError,made here");
}
