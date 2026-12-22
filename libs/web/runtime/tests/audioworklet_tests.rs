//! Exercise AudioWorklet through a page, including its module loader, render graph and JS ports.

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent, WebAudioPolicy};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
#[cfg(feature = "audio")]
use std::time::{Duration, Instant};

fn page(config: RuntimeConfig, scripts: &[(&str, &str)]) -> PageSession {
    let mut transport = MockTransport::default();
    for (name, body) in scripts {
        let url = Url::parse(&format!("https://page.test/{name}")).unwrap();
        let mut response = RawHttpResponse::new(200, body.as_bytes().to_vec());
        response.headers.push(("Content-Type".into(), "text/javascript".into()));
        transport.insert("GET", &url, response);
    }
    let mut page = PageSession::with_transport(Size::new(400., 300.), config, transport);
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://page.test/".into(),
        html: "<!doctype html><body></body>".into(),
    }, &mut FixedTextMeasurer);
    page
}

fn enabled() -> RuntimeConfig {
    RuntimeConfig { web_audio_policy: WebAudioPolicy::AllowAll, ..RuntimeConfig::default() }
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "JS threw {value}\n{source}");
            Some(value)
        }
        _ => None,
    }).expect("EvalResult")
}

#[cfg(feature = "audio")]
fn run_async(page: &mut PageSession, body: &str) -> String {
    eval(page, &format!(r#"
        window.workletResult = undefined;
        (async () => {{ {body} }})().then(
            value => window.workletResult = String(value),
            error => window.workletResult = 'threw ' + String(error)
        );
    "#));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        page.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
        let result = eval(page, "window.workletResult");
        if result != "undefined" { return result; }
        assert!(Instant::now() < deadline, "worklet operation did not settle:\n{body}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(feature = "audio")]
const GAIN: &str = r#"
    import { normalize } from './level.js';
    class GainProcessor extends AudioWorkletProcessor {
        constructor(options) {
            super();
            this.scale = normalize(options.processorOptions.level);
            this.nextFrame = options.processorOptions.startFrame;
        }
        static get parameterDescriptors() {
            return [{ name: 'gain', defaultValue: 0.5, minValue: 0, maxValue: 2, automationRate: 'a-rate' }];
        }
        process(inputs, outputs, parameters) {
            const gain = parameters.gain, input = inputs[0][0], output = outputs[0][0];
            if (this.nextFrame !== undefined) {
                if (currentFrame !== this.nextFrame || currentTime !== this.nextFrame / sampleRate) {
                    throw new Error('unexpected render clock');
                }
                this.nextFrame += output.length;
            }
            for (let i = 0; i < output.length; i++) {
                output[i] = input[i] * this.scale * gain[gain.length === 1 ? 0 : i];
            }
            return true;
        }
    }
    registerProcessor('custom-gain', GainProcessor);
"#;

#[cfg(feature = "audio")]
const GAIN_MODULES: &[(&str, &str)] = &[("gain.js", GAIN), ("level.js", "export const normalize = level => level / 100;")];

#[cfg(feature = "audio")]
#[test]
fn audioworklet_gain_processor_and_a_rate_param_in_offline_context() {
    let mut pg = page(enabled(), GAIN_MODULES);
    let result = run_async(&mut pg, r#"
        const ctx = new OfflineAudioContext(1, 257, 32768);
        await ctx.audioWorklet.addModule('gain.js');
        const node = new AudioWorkletNode(ctx, 'custom-gain', {
            outputChannelCount: [1], processorOptions: {level: 100, startFrame: 0}
        });
        const gain = node.parameters.get('gain');
        const descriptor = [gain.defaultValue, gain.minValue, gain.maxValue, gain.automationRate].join();
        gain.setValueAtTime(0.5, 16 / ctx.sampleRate);
        gain.linearRampToValueAtTime(1.5, 144 / ctx.sampleRate);
        const one = new ConstantSourceNode(ctx, {offset: 1});
        one.connect(node).connect(ctx.destination);
        one.start();
        const pcm = (await ctx.startRendering()).getChannelData(0);
        for (let i = 0; i < pcm.length; i++) {
            const want = 0.5 + Math.min(128, Math.max(i - 16, 0)) / 128;
            if (pcm[i] !== want) return 'sample ' + i + ': ' + pcm[i] + ' expected ' + want;
        }
        return [descriptor, pcm.length].join();
    "#);
    assert_eq!(result, "0.5,0,2,a-rate,257");
}

#[cfg(feature = "audio")]
#[test]
fn audioworklet_bidirectional_message_port_communication() {
    let processor = r#"
        class Controlled extends AudioWorkletProcessor {
            constructor() {
                super();
                this.gain = 0;
                this.port.onmessage = event => {
                    this.gain = event.data.gain;
                    this.port.postMessage({ ack: 'ack', values: event.data.values });
                };
            }
            process(inputs, outputs) {
                outputs[0][0].fill(this.gain);
                return true;
            }
        }
        registerProcessor('controlled', Controlled);
    "#;
    let mut pg = page(enabled(), &[("controlled.js", processor)]);
    let result = run_async(&mut pg, r#"
        const ctx = new OfflineAudioContext(1, 129, 48000);
        await ctx.audioWorklet.addModule('/controlled.js');
        const node = new AudioWorkletNode(ctx, 'controlled', { outputChannelCount: [1] });
        const ack = new Promise(resolve => node.port.onmessage = event => resolve(event.data));
        node.connect(ctx.destination);
        const command = { gain: 0.25, values: ['\ud800', Object('\udfff'), Object(-4294967297n), 0n] };
        node.port.postMessage(command);
        command.gain = 1;
        const pcm = (await ctx.startRendering()).getChannelData(0);
        const { ack: message, values } = await ack;
        const intact = values[0] === '\ud800' && values[1].valueOf() === '\udfff'
            && values[2].valueOf() === -4294967297n && values[3] === 0n;
        return [message, pcm.length, pcm.every(v => v === 0.25), intact].join();
    "#);
    assert_eq!(result, "ack,129,true,true", "processor uses the cloned gain and echoes the cloned primitives");
}

#[cfg(feature = "audio")]
#[test]
fn audioworklet_error_handling_unregistered_duplicate_and_infinite_loop_fuel() {
    let spin = r#"
        class Spin extends AudioWorkletProcessor {
            process(inputs, outputs) {
                outputs[0][0].fill(1);
                while (true) {}
            }
        }
        registerProcessor('spin', Spin);
    "#;
    let mut pg = page(enabled(), &[("spin.js", spin), ("duplicate.js", spin), ("syntax.js", "class {"),
        ("invalid.js", "registerProcessor('bad', {});"),
        ("unnamed.js", "registerProcessor('', class extends AudioWorkletProcessor {});"),
        ("range.js", "registerProcessor('range', class extends AudioWorkletProcessor {
            static get parameterDescriptors() { return [{ name: 'g', defaultValue: 2, maxValue: 1 }]; } });"),
        ("twice.js", "registerProcessor('twice', class extends AudioWorkletProcessor {
            static get parameterDescriptors() { return [{ name: 'g' }, { name: 'g' }]; } });"),
        ("bare.js", "registerProcessor('bare', class extends AudioWorkletProcessor {});")]);
    let result = run_async(&mut pg, r#"
        const ctx = new OfflineAudioContext(1, 129, 48000);
        let missing = 'accepted', duplicate = 'accepted';
        try { new AudioWorkletNode(ctx, 'missing'); } catch (e) { missing = e.name; }
        await ctx.audioWorklet.addModule('/spin.js');
        try { await ctx.audioWorklet.addModule('/duplicate.js'); } catch (e) { duplicate = e.name; }
        const inline = new Blob(["registerProcessor('blob-source', class extends AudioWorkletProcessor { process() { return false; } })"], {type: 'text/javascript'});
        const blobURL = URL.createObjectURL(inline);
        await ctx.audioWorklet.addModule(blobURL);
        URL.revokeObjectURL(blobURL);
        await ctx.audioWorklet.addModule(blobURL);
        await ctx.audioWorklet.addModule('data:text/javascript,export%20default%201');
        // W3C registerProcessor(): a definition that is no constructor is a TypeError; an empty
        // name, or two AudioParams of one name, NotSupportedError; a default outside its
        // range, InvalidStateError.
        for (const [url, expected] of [['/missing.js', 'AbortError'], ['/syntax.js', 'SyntaxError'], ['/invalid.js', 'TypeError'],
            ['/unnamed.js', 'NotSupportedError'], ['/twice.js', 'NotSupportedError'], ['/range.js', 'InvalidStateError']]) {
            try { await ctx.audioWorklet.addModule(url); return 'unexpectedly loaded ' + url; }
            catch (e) { if (e.name !== expected) return url + ' threw ' + e.name; }
        }
        // Any constructor with an object prototype registers; its missing process() errors the
        // processor at the first render quantum: `processorerror`, then silence.
        await ctx.audioWorklet.addModule('/bare.js');
        const bare = new AudioWorkletNode(ctx, 'bare', { outputChannelCount: [1] });
        let errors = 0;
        bare.onprocessorerror = () => errors++;
        bare.connect(ctx.destination);
        const node = new AudioWorkletNode(ctx, 'spin', { outputChannelCount: [1] });
        node.connect(ctx.destination);
        const pcm = (await ctx.startRendering()).getChannelData(0);
        return [missing, duplicate, pcm.length, pcm.every(v => v === 0), errors].join();
    "#);
    assert_eq!(result, "InvalidStateError,NotSupportedError,129,true,1");
}

#[cfg(feature = "audio")]
mod mixer {
    use makepad_web_types::media::{AudioOutputHandle, AudioOutputSlot, AudioRenderSource, MediaCodecSupport,
        MediaDecodeBackend, MediaDecodeError, MediaDecoderSession, VideoHandle};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    pub struct Mixer(Arc<Mutex<Option<Box<dyn AudioRenderSource>>>>);

    impl AudioOutputSlot for Mixer {
        fn set_muted(&self, _: bool) {}
        fn release(&self) -> Option<Box<dyn AudioRenderSource>> { self.0.lock().unwrap().take() }
    }

    impl MediaDecodeBackend for Mixer {
        fn capabilities(&self) -> MediaCodecSupport { MediaCodecSupport::default() }
        fn create_session(&self, _: VideoHandle, _: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn MediaDecoderSession>, MediaDecodeError> {
            Err(MediaDecodeError::UnsupportedCodec("test mixer only handles PCM".into()))
        }
        fn attach_audio_render(&self, source: Box<dyn AudioRenderSource>) -> Option<AudioOutputHandle> {
            assert!(self.0.lock().unwrap().replace(source).is_none(), "prior context still owns the mixer slot");
            Some(AudioOutputHandle::new(Box::new(self.clone())))
        }
    }

    impl Mixer {
        pub fn released(&self) -> bool { self.0.lock().unwrap().is_none() }
        pub fn render(&self) -> ([f32; 128], [f32; 128]) {
            let (mut l, mut r) = ([0.; 128], [0.; 128]);
            let mut slot = self.0.lock().unwrap();
            assert!(slot.as_mut().expect("attached output").render_add(48000, 0, &mut l, &mut r));
            (l, r)
        }
    }
}

#[test]
fn audioworklet_teardown_on_close_and_feature_disabled_safe() {
    let probe = "[typeof AudioContext, typeof OfflineAudioContext, typeof AudioWorklet, typeof AudioWorkletNode].join()";
    #[cfg(not(feature = "audio"))]
    for config in [RuntimeConfig::default(), enabled()] {
        let mut pg = page(config, &[]);
        // The build's media compatibility shim exposes a basic AudioContext.
        assert_eq!(eval(&mut pg, probe), "function,undefined,undefined,undefined");
        assert_eq!(eval(&mut pg, "typeof new AudioContext().audioWorklet"), "undefined");
    }
    #[cfg(feature = "audio")]
    {
        assert_eq!(eval(&mut page(RuntimeConfig::default(), &[]), probe), "undefined,undefined,undefined,undefined");
        let mut config = enabled();
        config.audio_limits.max_contexts_per_origin = 1;
        config.audio_autoplay = makepad_web_runtime::AudioAutoplayPolicy::Allow;
        let mixer = mixer::Mixer::default();
        config.media_backend = Some(std::sync::Arc::new(mixer.clone()));
        let mut pg = page(config, GAIN_MODULES);
        assert_eq!(run_async(&mut pg, r#"
            window.first = new AudioContext();
            await first.audioWorklet.addModule('/gain.js');
            window.retained = new AudioWorkletNode(first, 'custom-gain', {outputChannelCount: [1], processorOptions: {level: 50}});
            window.source = new ConstantSourceNode(first, {offset: 0.75});
            source.connect(retained).connect(first.destination);
            source.start();
            return first.state;
        "#), "running");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (l, r) = mixer.render();
            if l == [0.1875; 128] && r == [0.1875; 128] { break; }
            assert!(l == [0.; 128] && r == [0.; 128], "unexpected live PCM: left {}, right {}", l[0], r[0]);
            assert!(Instant::now() < deadline, "live worklet never produced its gain-adjusted quantum");
            std::thread::sleep(Duration::from_secs_f64(128.0 / 48_000.0));
        }
        assert_eq!(run_async(&mut pg, r#"
            await first.close();
            return first.state;
        "#), "closed");
        assert!(mixer.released(), "close releases the first context's live renderer");
        let result = run_async(&mut pg, r#"
            const next = new AudioContext();
            await next.audioWorklet.addModule('/gain.js');
            const fresh = new AudioWorkletNode(next, 'custom-gain', {processorOptions: {level: 100}});
            await next.close();
            return [first.state, next.state, retained.context === first, fresh.context === next].join();
        "#);
        assert_eq!(result, "closed,closed,true,true", "closing releases the quota and the next context has its own registry");
        assert!(mixer.released(), "the second context also releases its renderer");
        assert_eq!(run_async(&mut pg, r#"
            window.abandoned = new AudioContext();
            await abandoned.audioWorklet.addModule('/gain.js');
            return abandoned.state;
        "#), "running");
        pg.handle_command(PageCommand::LoadHtml {
            base_url: "https://page.test/replacement".into(), html: "<body></body>".into(),
        }, &mut FixedTextMeasurer);
        assert!(mixer.released(), "document replacement releases a worklet context even before its first node");
    }
}
