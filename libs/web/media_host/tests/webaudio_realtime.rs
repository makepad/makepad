//! The chain a page's `AudioContext` plays through, `BrowserAudioMixer::render` over
//! `RealtimeAudioRenderer::render_add` over `AudioGraph::render_quantum_stereo`, on an audio thread
//! of its own while the control thread edits the graph: that thread never uses the heap and never
//! drops what it displaces.

use makepad_web_audio::nodes_convolver::ConvolverIr;
use makepad_web_audio::worklet_pipeline::{pipeline, WorkletEndpoint};
use makepad_web_audio::worklet_thread::WorkletThread;
use makepad_web_audio::{
    AudioBufferData, AudioContextController, AudioError, AudioLimits, AutomationRate, ContextTelemetry,
    EdgeTarget, GraphCommand, GraphEdge, NodeId, NodeSpec, OscillatorType, ParamEvent, ParamIndex,
    PeriodicWaveData, RealtimeAudioRenderer, WebAudioPolicy, WorkletParameter, WorkletProcessorBridge,
    RENDER_QUANTUM_FRAMES as Q,
};
use makepad_web_media_host::audio_mixer::BrowserAudioMixer;
use makepad_web_types::media::AudioRenderSource;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

thread_local! {
    /// This thread's allocations and frees.
    static HEAP: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    static ON_AUDIO_THREAD: Cell<bool> = const { Cell::new(false) };
}

struct CountingAlloc;

fn count(allocs: usize, frees: usize) {
    let _ = HEAP.try_with(|heap| heap.set((heap.get().0 + allocs, heap.get().1 + frees)));
}

// SAFETY: every call goes unchanged to the system allocator.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(1, 0);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(0, 1);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(1, 1);
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

/// A context attached to the mixer, as the browser attaches one.
struct Live(RealtimeAudioRenderer);

impl AudioRenderSource for Live {
    fn render_add(&mut self, rate: u32, time: u64, left: &mut [f32], right: &mut [f32]) -> bool {
        self.0.render_add(rate, time, left, right)
    }
}

/// Passes its input on.
struct Copy;

impl WorkletProcessorBridge for Copy {
    fn process(&mut self, inputs: &[&[&[f32]]], outputs: &mut [&mut [&mut [f32]]], _: &[(&str, &[f32])]) -> bool {
        for (out, input) in outputs[0].iter_mut().zip(inputs[0]) {
            out.copy_from_slice(input);
        }
        true
    }
}

/// A processor that knows which thread dropped it.
struct Probe(Arc<Drops>);

#[derive(Default)]
struct Drops {
    on_audio_thread: AtomicUsize,
    elsewhere: AtomicUsize,
}

impl WorkletProcessorBridge for Probe {
    fn process(&mut self, _: &[&[&[f32]]], outputs: &mut [&mut [&mut [f32]]], _: &[(&str, &[f32])]) -> bool {
        outputs[0][0].fill(0.01);
        true
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let on = if ON_AUDIO_THREAD.get() { &self.0.on_audio_thread } else { &self.0.elsewhere };
        on.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct Report {
    allocs: usize,
    frees: usize,
    first_block: Option<usize>,
    first_signal: Option<usize>,
    energy: f64,
    samples: usize,
}

/// Device callbacks of 480 frames, now and then at another rate, until `stop`.
fn play(mixer: &BrowserAudioMixer, blocks: &AtomicUsize, stop: &AtomicBool) -> Report {
    ON_AUDIO_THREAD.set(true);
    let mut report = Report::default();
    let (mut left, mut right) = ([0.0f32; 480], [0.0f32; 480]);
    let start = Instant::now();
    while !stop.load(Ordering::Acquire) {
        let block = blocks.load(Ordering::Relaxed);
        let rate = if block % 8 == 7 { 44_100.0 } else { 48_000.0 };
        let before = HEAP.get();
        mixer.render(rate, start.elapsed().as_nanos() as u64, &mut left, &mut right);
        let after = HEAP.get();
        if after != before {
            report.allocs += after.0 - before.0;
            report.frees += after.1 - before.1;
            report.first_block.get_or_insert(block);
        }
        report.energy += left.iter().chain(&right).map(|&s| f64::from(s * s)).sum::<f64>();
        if report.energy > 0.0 {
            report.first_signal.get_or_insert(block);
        }
        report.samples += left.len() + right.len();
        blocks.store(block + 1, Ordering::Release);
        // Leaves the worklet's worker a turn, as a device's period does.
        thread::sleep(Duration::from_micros(200));
    }
    report
}

/// The page's side: counts what it sends, so it can wait until the audio thread has applied it.
struct Page<'a> {
    ctrl: AudioContextController,
    sent: u64,
    blocks: &'a AtomicUsize,
    stop: &'a AtomicBool,
}

// An assertion failure on the control thread must let the scoped audio thread exit.
impl Drop for Page<'_> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Page<'_> {
    fn send(&mut self, cmd: GraphCommand) {
        self.ctrl.send(cmd).unwrap();
        self.sent += 1;
    }

    fn schedule(&mut self, node: NodeId, event: ParamEvent) {
        self.send(GraphCommand::ParamSchedule { node, param: ParamIndex(0), event });
    }

    fn node(&mut self, spec: NodeSpec) -> NodeId {
        self.sent += 1;
        self.ctrl.create_node(spec).unwrap()
    }

    fn remove(&mut self, node: NodeId) {
        self.sent += 1;
        self.ctrl.remove_node(node).unwrap();
    }

    fn connect(&mut self, src_node: NodeId, node: NodeId) -> GraphEdge {
        let edge = GraphEdge { src_node, src_output: 0, target: EdgeTarget::NodeInput { node, input: 0 } };
        self.sent += 1;
        self.ctrl.connect(edge).unwrap();
        edge
    }

    fn start(&mut self, node: NodeId) {
        self.send(GraphCommand::SourceStart { node, when: 0.0, offset: None, duration: None });
    }

    /// Wait until `done`, then for a few blocks played after it.
    fn wait(&mut self, what: &str, done: impl Fn(&ContextTelemetry) -> bool) {
        let telemetry = self.ctrl.telemetry().clone();
        let start = Instant::now();
        let mut until = None;
        while until.is_none_or(|block| self.blocks.load(Ordering::Acquire) < block) {
            assert!(start.elapsed().as_secs() < 20, "the audio thread never got to {what}");
            if until.is_none() && done(&telemetry) {
                until = Some(self.blocks.load(Ordering::Acquire) + 3);
            }
            self.ctrl.drain_retired();
            thread::yield_now();
        }
    }

    fn settle(&mut self) {
        let sent = self.sent;
        self.wait("the commands sent", |t| t.commands_applied() >= sent);
        assert_eq!(self.ctrl.telemetry().commands_applied(), sent);
    }
}

fn curve(len: usize, value: f32) -> Arc<[f32]> {
    (0..len).map(|i| value * (i % 2) as f32).collect()
}

fn impulse_response(seed: usize) -> Box<ConvolverIr> {
    let samples = (0..5000).map(|i| if i % (97 + seed) == 0 { 0.5 } else { 0.0 }).collect();
    let buffer = AudioBufferData::from_planar(48_000.0, vec![samples]).unwrap();
    Box::new(ConvolverIr::from_buffer(&buffer, true, 48_000).unwrap())
}

#[test]
fn the_audio_thread_never_uses_the_heap_however_the_graph_changes() {
    let mixer = Arc::new(BrowserAudioMixer::new());
    let (blocks, stop) = (AtomicUsize::new(0), AtomicBool::new(false));
    let drops = Arc::new(Drops::default());
    let processed = Arc::new(AtomicUsize::new(0));
    let limits = AudioLimits::default();
    let (ctrl, renderer) = AudioContextController::new_pair(48_000.0, limits, WebAudioPolicy::AllowAll).unwrap();
    let telemetry = ctrl.telemetry().clone();
    let handle = mixer.attach_webaudio(Box::new(Live(renderer))).unwrap();
    handle.set_muted(true);

    let counter = processed.clone();
    let stalled = Arc::new(AtomicBool::new(false));
    let entered = stalled.clone();
    let (resume, wait) = std::sync::mpsc::sync_channel(1);
    let worker = WorkletThread::spawn(16, move |_| Some(wait), move |gate, _, pipe: &mut WorkletEndpoint| {
        pipe.drain(|_, inputs, outputs, params| {
            if let Some(wait) = gate.take() {
                entered.store(true, Ordering::Release);
                wait.recv_timeout(Duration::from_secs(20)).unwrap();
            }
            for (out, input) in outputs[0].iter_mut().zip(inputs[0]) {
                for (i, sample) in out.iter_mut().enumerate() {
                    *sample = input[i] * params[0].1[i % params[0].1.len()];
                }
            }
            counter.fetch_add(1, Ordering::Relaxed);
            true
        });
    }, |_, _| {}, |_| {}).unwrap();

    const CHURN: usize = 96;
    let report = thread::scope(|scope| {
        let audio = scope.spawn(|| play(&mixer, &blocks, &stop));
        let mut page = Page { ctrl, sent: 0, blocks: &blocks, stop: &stop };

        let osc = page.node(NodeSpec::Oscillator);
        let filter = page.node(NodeSpec::BiquadFilter);
        let gain = page.node(NodeSpec::Gain);
        let convolver = page.node(NodeSpec::Convolver);
        let (processor, endpoint) = pipeline(1, &[0], vec!["gain".into()], worker.thread(), Q);
        assert!(worker.submit(move |_, nodes| nodes.push((1, endpoint))));
        let worklet = page.node(NodeSpec::Worklet {
            number_of_inputs: 1,
            output_channels: vec![0],
            parameters: vec![WorkletParameter {
                name: "gain".into(),
                default_value: 0.2,
                min_value: 0.0,
                max_value: 1.0,
                automation_rate: AutomationRate::ARate,
            }],
            processor,
        });
        for osc_type in [OscillatorType::Square, OscillatorType::Triangle, OscillatorType::Sawtooth] {
            page.send(GraphCommand::SetOscillatorType { node: osc, osc_type });
        }
        page.send(GraphCommand::SetConvolverIr { node: convolver, ir: Some(impulse_response(0)) });
        for (from, to) in [
            (osc, filter), (filter, gain), (gain, convolver), (convolver, NodeId::DESTINATION),
            (osc, worklet), (worklet, NodeId::DESTINATION),
        ] {
            page.connect(from, to);
        }
        page.start(osc);
        page.ctrl.set_running(true).unwrap();
        page.sent += 1;
        page.settle();

        // A muted context drains the whole setup, even the command to start it.
        let muted_blocks = blocks.load(Ordering::Acquire);
        assert!(muted_blocks >= 3 && telemetry.commands_applied() > 0);
        assert_eq!(telemetry.rendered_frames(), 0);
        handle.set_muted(false);

        // Hold the first worklet callback for more than a ring. The parallel DSP path still plays.
        page.wait("the stalled worklet", |_| stalled.load(Ordering::Acquire));
        let start = telemetry.rendered_frames();
        page.wait("two rings of audio", |t| t.rendered_frames() >= start + 64 * Q as u64);
        let stalled_until = blocks.load(Ordering::Acquire);
        assert_eq!(processed.load(Ordering::Relaxed), 0);
        resume.try_send(()).unwrap();
        page.wait("worklet recovery", |_| processed.load(Ordering::Relaxed) >= 64);

        // Automation heard now: each curve is superseded, and handed back, while it plays.
        let now = page.ctrl.current_time() + 0.05;
        for i in 0..100 {
            let at = now + i as f64 * 0.004;
            page.schedule(gain, ParamEvent::SetValueCurve { values: curve(16, 0.5), start_time: at, duration: 0.002 });
            page.schedule(gain, ParamEvent::LinearRamp { value: 0.6, end_time: at + 0.003 });
            page.schedule(worklet, ParamEvent::SetTarget { target: 0.3, start_time: at, time_constant: 0.01 });
        }

        // A timeline filled to its limit, and emptied by one cancel.
        let far = page.ctrl.current_time() + 1000.0;
        for i in 0..limits.max_automation_events + 8 {
            let at = far + i as f64 * 0.01;
            page.schedule(filter, if i % 16 == 0 {
                ParamEvent::SetValueCurve { values: curve(4, 900.0), start_time: at, duration: 0.005 }
            } else {
                ParamEvent::SetValue { value: 900.0, time: at }
            });
        }
        page.settle();
        page.schedule(filter, ParamEvent::CancelAndHold { cancel_time: far + 20.0 });
        page.send(GraphCommand::ParamCancel { node: filter, param: ParamIndex(0), cancel_time: far });

        let buffer = Arc::new(AudioBufferData::from_planar(48_000.0, vec![vec![0.01; 256]]).unwrap());
        let wave = |k: usize| PeriodicWaveData::from_fourier(&[0.0, 1.0, k as f32], &[0.0; 3], false, 64).unwrap();
        for i in 0..CHURN {
            let probe = page.node(NodeSpec::Worklet {
                number_of_inputs: 0,
                output_channels: vec![1],
                parameters: Vec::new(),
                processor: Box::new(Probe(drops.clone())),
            });
            let (mix, shaper) = (page.node(NodeSpec::Gain), page.node(NodeSpec::WaveShaper));
            let source = page.node(NodeSpec::AudioBufferSource);
            let edge = page.connect(probe, mix);
            page.connect(osc, shaper);
            page.connect(source, mix);
            page.connect(mix, NodeId::DESTINATION);
            page.connect(shaper, NodeId::DESTINATION);
            page.start(source);
            let now = page.ctrl.current_time();
            page.schedule(mix, ParamEvent::SetValueCurve { values: curve(8, 0.1), start_time: now + 0.01, duration: 1.0 });
            // Refused: it overlaps the curve before it.
            page.schedule(mix, ParamEvent::SetValueCurve { values: curve(8, 0.1), start_time: now + 0.5, duration: 1.0 });
            page.send(GraphCommand::ParamCancelAndHold { node: mix, param: ParamIndex(0), cancel_time: now + 0.02 });
            page.send(GraphCommand::ParamCancel { node: mix, param: ParamIndex(0), cancel_time: now });
            page.send(GraphCommand::ListenerParamSchedule {
                param: 0,
                event: ParamEvent::SetValueCurve { values: curve(8, 1.0), start_time: now + 5.0, duration: 1.0 },
            });
            page.send(GraphCommand::ListenerParamCancel { param: 0, cancel_time: now });
            page.send(GraphCommand::SetConvolverIr { node: convolver, ir: Some(impulse_response(i % 8)) });
            page.send(GraphCommand::SetOscillatorWave { node: osc, wave: Arc::new(wave(i)) });
            // Of these buffers and curves, some replace one, some are refused, and one finds no node.
            for buffer in [Some(buffer.clone()), Some(buffer.clone()), None] {
                page.send(GraphCommand::SetBufferSourceBuffer { node: source, buffer });
            }
            for len in [3, 9, 1] {
                page.send(GraphCommand::SetWaveShaperCurve { node: shaper, curve: Some(curve(len, 0.05)) });
            }
            page.send(GraphCommand::SetWaveShaperCurve { node: probe, curve: Some(curve(4, 1.0)) });
            page.send(GraphCommand::SetChannelConfig {
                node: convolver, channel_count: Some(99), mode: None, interpretation: None,
            });
            page.send(GraphCommand::Connect(GraphEdge { src_output: 7, ..edge }));
            page.send(GraphCommand::Disconnect(edge));
            for node in [probe, mix, shaper, source] {
                page.remove(node);
            }
            page.schedule(mix, ParamEvent::SetValueCurve { values: curve(8, 0.1), start_time: now, duration: 1.0 });
            if i % 16 == 0 {
                page.settle();
            }
        }

        // Faster than the audio thread reads.
        for i in 0..20_000 {
            page.send(GraphCommand::ParamSetValue { node: gain, param: ParamIndex(0), value: (i % 10) as f32 * 0.1 });
        }
        page.settle();
        page.wait("a thousand quanta", |t| t.rendered_frames() >= 1000 * Q as u64);
        page.remove(worklet);
        page.settle();
        page.ctrl.close().unwrap();
        page.wait("the close", |_| mixer.active_webaudio_slots() == 0);
        drop(page);
        let report = audio.join().unwrap();
        let first = report.first_signal.expect("audio from the unmuted graph");
        assert!((muted_blocks..stalled_until).contains(&first), "first signal in block {first}");
        report
    });
    drop(handle);

    let quanta = telemetry.rendered_frames() / Q as u64;
    let rms = (report.energy / report.samples as f64).sqrt();
    let (applied, reclaimed) = (telemetry.commands_applied(), telemetry.owners_reclaimed());
    println!(
        "audio thread: {} allocations, {} frees, {} drops over {quanta} quanta, rms {rms:.3}, {applied} commands, \
         {reclaimed} owners reclaimed, {} worklet quanta",
        report.allocs, report.frees, drops.on_audio_thread.load(Ordering::Relaxed), processed.load(Ordering::Relaxed),
    );
    assert_eq!((report.allocs, report.frees), (0, 0), "heap calls from block {:?}", report.first_block);
    assert_eq!(drops.on_audio_thread.load(Ordering::Relaxed), 0);
    assert_eq!(drops.elsewhere.load(Ordering::Relaxed), CHURN);
    assert!(quanta >= 1000 && rms > 0.01, "{quanta} quanta, rms {rms}");
    assert!(applied >= 20_000 && reclaimed >= 10 * CHURN as u64, "{applied} commands, {reclaimed} owners");
    assert!(processed.load(Ordering::Relaxed) >= 64, "the worklet's worker took part");
}

/// A context that plays only what the test asks of it.
fn suspended(limits: AudioLimits) -> (AudioContextController, RealtimeAudioRenderer) {
    AudioContextController::new_pair(48_000.0, limits, WebAudioPolicy::AllowAll).unwrap()
}

fn to_speakers(src_node: NodeId) -> GraphEdge {
    GraphEdge { src_node, src_output: 0, target: EdgeTarget::NodeInput { node: NodeId::DESTINATION, input: 0 } }
}

fn last_sample(renderer: &mut RealtimeAudioRenderer) -> f32 {
    let (mut left, mut right) = ([0.0; Q], [0.0; Q]);
    assert!(renderer.render_add(48_000, 0, &mut left, &mut right));
    left[Q - 1]
}

#[test]
fn a_quantum_of_many_blocks_takes_wider_input_without_the_heap() {
    let (mut ctrl, mut renderer) =
        AudioContextController::new_pair_with_quantum(48_000.0, AudioLimits::default(), WebAudioPolicy::AllowAll, 512)
            .unwrap();
    let source = ctrl.create_node(NodeSpec::ConstantSource).unwrap();
    let merger = ctrl.create_node(NodeSpec::ChannelMerger { num_inputs: 6 }).unwrap();
    let worklet = ctrl.create_node(NodeSpec::Worklet {
        number_of_inputs: 1, output_channels: vec![0], parameters: Vec::new(), processor: Box::new(Copy),
    }).unwrap();
    let edge = |src_node, node, input| GraphEdge { src_node, src_output: 0, target: EdgeTarget::NodeInput { node, input } };
    ctrl.connect(edge(source, worklet, 0)).unwrap();
    ctrl.connect(to_speakers(worklet)).unwrap();
    ctrl.send(GraphCommand::SourceStart { node: source, when: 0.0, offset: None, duration: None }).unwrap();
    ctrl.set_running(true).unwrap();
    let mut heard = Vec::new();
    for channels in [1, 6] {
        if channels == 6 {
            ctrl.disconnect(edge(source, worklet, 0)).unwrap();
            for input in 0..6 {
                ctrl.connect(edge(source, merger, input)).unwrap();
            }
            ctrl.connect(edge(merger, worklet, 0)).unwrap();
        }
        let before = HEAP.get();
        for _ in 0..16 {
            last_sample(&mut renderer);
        }
        assert_eq!(HEAP.get(), before, "{channels} channels");
        heard.push(last_sample(&mut renderer));
    }
    // 5.1 down to stereo: the left channel, with the centre and the left surround at -3 dB.
    assert!(heard[0] == 1.0 && (heard[1] - 2.414).abs() < 1e-3, "{heard:?}");
}

#[test]
fn a_burst_beyond_the_first_ring_arrives_whole_and_in_order() {
    let (mut ctrl, mut renderer) = suspended(AudioLimits::default());
    let source = ctrl.create_node(NodeSpec::ConstantSource).unwrap();
    ctrl.connect(to_speakers(source)).unwrap();
    ctrl.send(GraphCommand::SourceStart { node: source, when: 0.0, offset: None, duration: None }).unwrap();
    ctrl.set_running(true).unwrap();
    let set = |value: usize| GraphCommand::ParamSetValue { node: source, param: ParamIndex(0), value: value as f32 };
    let mut sent = 0;
    while ctrl.send(set(sent)).is_ok() {
        sent += 1;
    }
    assert!(sent > 100_000, "room for {sent} commands");
    assert!(matches!(ctrl.send(set(0)), Err(AudioError::QuotaExceeded(_))));
    // Once the audio thread has read some, there is room again.
    let mut heard = -1.0;
    while ctrl.telemetry().commands_applied() < sent as u64 {
        let sample = last_sample(&mut renderer);
        assert!(sample > heard, "{sample} after {heard}");
        heard = sample;
    }
    ctrl.send(set(sent)).unwrap();
    last_sample(&mut renderer);
    assert_eq!(last_sample(&mut renderer), sent as f32);
    assert_eq!(ctrl.telemetry().commands_applied(), 4 + sent as u64 + 1);
}

#[test]
fn a_change_waits_until_there_is_room_for_what_it_displaces() {
    let (mut ctrl, mut renderer) =
        suspended(AudioLimits { max_nodes_per_context: 8, max_automation_events: 64, ..AudioLimits::default() });
    let shaper = ctrl.create_node(NodeSpec::WaveShaper).unwrap();
    ctrl.connect(to_speakers(shaper)).unwrap();
    ctrl.set_running(true).unwrap();
    const CURVES: usize = 3000;
    let curves: Vec<Arc<[f32]>> = (1..=CURVES).map(|i| Arc::from([i as f32; 2])).collect();
    for curve in &curves {
        ctrl.send(GraphCommand::SetWaveShaperCurve { node: shaper, curve: Some(curve.clone()) }).unwrap();
    }
    for _ in 0..40 {
        last_sample(&mut renderer);
    }
    // The way back holds 2048 of the curves before this one.
    assert_eq!(last_sample(&mut renderer), 2049.0);
    assert!(curves.iter().all(|curve| Arc::strong_count(curve) == 2), "none was freed or lost");
    assert_eq!(ctrl.drain_retired(), 2048);
    for _ in 0..40 {
        last_sample(&mut renderer);
    }
    assert_eq!(last_sample(&mut renderer), CURVES as f32);
    assert_eq!(ctrl.drain_retired(), CURVES - 2049);
    assert_eq!(ctrl.telemetry().owners_reclaimed(), CURVES as u64 - 1);

    // A close does not wait for what is still queued.
    for curve in &curves {
        ctrl.send(GraphCommand::SetWaveShaperCurve { node: shaper, curve: Some(curve.clone()) }).unwrap();
    }
    ctrl.close().unwrap();
    assert!(!renderer.render_add(48_000, 0, &mut [0.0; Q], &mut [0.0; Q]));
    drop((ctrl, renderer));
    assert!(curves.iter().all(|curve| Arc::strong_count(curve) == 1));
}
