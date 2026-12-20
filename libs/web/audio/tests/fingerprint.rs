//! `OfflineAudioContext` fingerprint graphs: the same graph renders the same samples on every
//! run and thread, and the output keeps the shape the Web Audio specification defines.

use makepad_web_audio::{
    AudioGraph, AudioLimits, EdgeTarget, GraphEdge, NodeId, NodeKind, NodeSpec,
    OfflineRenderEngine, OscillatorType, BiquadFilterType,
};

const FRAMES: usize = 5000;
const RATE: f32 = 44_100.0;

fn connect(g: &mut AudioGraph, src: NodeId, dst: NodeId) {
    g.connect(GraphEdge {
        src_node: src,
        src_output: 0,
        target: EdgeTarget::NodeInput { node: dst, input: 0 },
    })
    .unwrap();
}

fn oscillator(g: &mut AudioGraph, ty: OscillatorType, freq: f32) -> NodeId {
    let osc = g.add_node(NodeSpec::Oscillator).unwrap();
    if let NodeKind::Oscillator(o) = &mut g.node_mut(osc).unwrap().kind {
        o.set_type(ty).unwrap();
        o.frequency.set_value(freq);
        o.start(0.0).unwrap();
    }
    osc
}

/// The graphs of the capture page: a 10 kHz triangle through a compressor, the four oscillator
/// types at 1 kHz, and a 1 kHz sawtooth through a lowpass biquad.
fn render(name: &str) -> Vec<f32> {
    let mut off = OfflineRenderEngine::new(1, FRAMES, RATE, AudioLimits::default()).unwrap();
    let g = off.graph_mut();
    match name {
        "triangle_comp" => {
            let osc = oscillator(g, OscillatorType::Triangle, 10_000.0);
            let comp = g.add_node(NodeSpec::DynamicsCompressor).unwrap();
            if let NodeKind::DynamicsCompressor(c) = &mut g.node_mut(comp).unwrap().kind {
                c.threshold.set_value(-50.0);
                c.knee.set_value(40.0);
                c.ratio.set_value(12.0);
                c.attack.set_value(0.0);
                c.release.set_value(0.25);
            }
            connect(g, osc, comp);
            connect(g, comp, NodeId::DESTINATION);
        }
        "biquad" => {
            let osc = oscillator(g, OscillatorType::Sawtooth, 1000.0);
            let bq = g.add_node(NodeSpec::BiquadFilter).unwrap();
            if let NodeKind::BiquadFilter(f) = &mut g.node_mut(bq).unwrap().kind {
                f.filter_type = BiquadFilterType::Lowpass;
                f.frequency.set_value(800.0);
                f.q.set_value(3.0);
            }
            connect(g, osc, bq);
            connect(g, bq, NodeId::DESTINATION);
        }
        _ => {
            let ty = match name {
                "osc_sine" => OscillatorType::Sine,
                "osc_triangle" => OscillatorType::Triangle,
                "osc_square" => OscillatorType::Square,
                _ => OscillatorType::Sawtooth,
            };
            let osc = oscillator(g, ty, 1000.0);
            connect(g, osc, NodeId::DESTINATION);
        }
    }
    off.render_to_completion().unwrap().channel_data(0).unwrap().to_vec()
}

const GRAPHS: [&str; 6] =
    ["triangle_comp", "osc_sine", "osc_triangle", "osc_square", "osc_sawtooth", "biquad"];

fn bits(v: &[f32]) -> Vec<u32> {
    v.iter().map(|s| s.to_bits()).collect()
}

/// Folds every rendered sample of every graph into one 64-bit FNV-1a value.
fn fingerprint() -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for name in GRAPHS {
        for b in bits(&render(name)) {
            hash = (hash ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

#[test]
fn fingerprint_graphs_report() {
    for name in GRAPHS {
        let d = render(name);
        let sum: f64 = d[4500..].iter().map(|s| s.abs() as f64).sum();
        eprintln!("FP {name} sum={sum:.12} head={:?}", &d[4500..4508]);
    }
    eprintln!("FP hash={:#018x}", fingerprint());
}

#[test]
fn fingerprint_graphs_render_identically_on_every_run_and_thread() {
    for name in GRAPHS {
        let first = render(name);
        let again = render(name);
        let threaded = std::thread::spawn(move || render(name)).join().unwrap();
        assert_eq!(bits(&first), bits(&again), "{name} differs between runs");
        assert_eq!(bits(&first), bits(&threaded), "{name} differs between threads");
    }
}

/// The same graphs give the same bits on any machine of an architecture, so the whole output
/// folds to one value that only a change of the DSP may move.
#[test]
fn fingerprint_matches_the_pinned_render() {
    assert_eq!(fingerprint(), PINNED_FINGERPRINT);
}

const PINNED_FINGERPRINT: u64 = 0xbe6b6da84aa26fb6;

#[test]
fn fingerprint_graphs_track_chrome_158() {
    let sums = [124.043475, 320.459284, 251.984601, 414.593001, 206.080403, 163.076025];
    for (name, reference) in GRAPHS.into_iter().zip(sums) {
        let sum: f64 = render(name)[4500..].iter().map(|s| s.abs() as f64).sum();
        let tolerance = if name == "triangle_comp" { 0.001 } else { reference * 1e-7 };
        assert!((sum - reference).abs() < tolerance, "{name}: {sum}, expected {reference}");
    }
}

#[test]
fn built_in_waves_peak_at_one() {
    for ty in [OscillatorType::Square, OscillatorType::Sawtooth, OscillatorType::Triangle] {
        let mut off = OfflineRenderEngine::new(1, 4410, RATE, AudioLimits::default()).unwrap();
        let g = off.graph_mut();
        let osc = oscillator(g, ty, 100.0);
        connect(g, osc, NodeId::DESTINATION);
        let out = off.render_to_completion().unwrap();
        let peak = out.channel_data(0).unwrap().iter().fold(0.0f32, |p, s| p.max(s.abs()));
        assert!((0.9..=1.0001).contains(&peak), "{ty:?} peak {peak}");
    }
}

/// Reduction in dB after a constant full-scale input, switched off at `stop` seconds, has run
/// `frames` frames through a compressor with threshold -24, ratio 20, no knee.
fn reduction_after(attack: f32, release: f32, stop: f64, frames: usize) -> f32 {
    let mut off = OfflineRenderEngine::new(1, frames, RATE, AudioLimits::default()).unwrap();
    let g = off.graph_mut();
    let src = g.add_node(NodeSpec::ConstantSource).unwrap();
    if let NodeKind::ConstantSource(c) = &mut g.node_mut(src).unwrap().kind {
        c.start(0.0).unwrap();
        c.stop(stop).unwrap();
    }
    let comp = g.add_node(NodeSpec::DynamicsCompressor).unwrap();
    let reduction = if let NodeKind::DynamicsCompressor(c) = &mut g.node_mut(comp).unwrap().kind {
        c.threshold.set_value(-24.0);
        c.knee.set_value(0.0);
        c.ratio.set_value(20.0);
        c.attack.set_value(attack);
        c.release.set_value(release);
        c.reduction_handle()
    } else {
        unreachable!()
    };
    connect(g, src, comp);
    connect(g, comp, NodeId::DESTINATION);
    off.render_to_completion().unwrap();
    f32::from_bits(reduction.load(std::sync::atomic::Ordering::Acquire))
}

/// The adaptive envelope remembers the largest excursion during an attack.
/// The reduction meter follows it down immediately and decays during release.
#[test]
fn compressor_attack_and_release_follow_the_envelope() {
    // Full scale sits on the curve at -24 + 24/20 = -22.8 dB.
    let settled = reduction_after(0.0, 0.25, 1.0, 4410);
    assert!((settled + 22.8).abs() < 0.05, "settled reduction {settled}");
    // The meter is updated at the end of a render quantum. Convert the
    // expected angular gain error at that instant back to linear gain.
    let frames = 35 * makepad_web_audio::RENDER_QUANTUM_FRAMES;
    let falling = reduction_after(0.4, 0.25, 1.0, frames);
    let target = 10.0f64.powf(-22.8 / 20.0).asin() * std::f64::consts::FRAC_2_PI;
    let residual = (0.25 / (-20.0 * target.log10())).powf(frames as f64 / (0.4 * RATE as f64));
    let gain = ((target + (1.0 - target) * residual) * std::f64::consts::FRAC_PI_2).sin();
    assert!((falling as f64 - 20.0 * gain.log10()).abs() < 0.01, "attack reduction {falling}");

    let rising = reduction_after(0.0, 0.2, 0.1, 8820);
    let slow = reduction_after(0.0, 0.8, 0.1, 8820);
    assert!((rising + 19.43).abs() < 0.05, "reduction 0.1 s into a 0.2 s release: {rising}");
    assert!((slow + 21.86).abs() < 0.05, "reduction 0.1 s into a 0.8 s release: {slow}");
}
