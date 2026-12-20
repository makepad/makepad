//! Slice 1 integration tests (part 1): SPSC rings, W3C channel mixing, `AudioParam` timeline,
//! topological pull-evaluation & cycle rules, quotas, opt-in policy, and NaN sanitization.

use makepad_web_audio::{
    compute_channel_count, spsc_channel, AudioBufferData, AudioBus, AudioContextController,
    AudioError, GraphCommand, AudioGraph, AudioLimits, AudioParamState, AudioSampleRing, AutomationRate,
    ChannelCountMode, ChannelInterpretation, EdgeTarget, GraphEdge, NodeId, NodeKind, NodeSpec,
    OfflineRenderEngine, ParamIndex, WebAudioPolicy, RENDER_QUANTUM_FRAMES,
};
use std::f32::consts::FRAC_1_SQRT_2;
use std::sync::Arc;
use std::thread;

fn assert_near(actual: f32, expected: f32, tol: f32, label: &str) {
    assert!(
        (actual - expected).abs() <= tol,
        "{label}: actual={actual}, expected={expected}, diff={} (tol={tol})",
        (actual - expected).abs()
    );
}

#[test]
fn spsc_ring_fifo_bounded_and_no_drop_loss() {
    let (mut tx, mut rx) = spsc_channel::<u32>(8);
    assert_eq!(tx.capacity(), 8);
    assert!(rx.is_empty());

    for i in 0..8 {
        assert_eq!(tx.push(i), Ok(()));
    }
    assert_eq!(tx.push(99), Err(99));
    assert_eq!((tx.free(), rx.len()), (0, 8));

    for i in 0..8 {
        assert_eq!(rx.pop(), Some(i));
    }
    assert_eq!(rx.pop(), None);

    // Cross-thread stress: 20,000 items in exact FIFO order without loss.
    let (mut tx2, mut rx2) = spsc_channel::<u64>(64);
    let count = 20_000u64;
    let prod = thread::spawn(move || {
        for v in 0..count {
            let mut cur = v;
            while let Err(back) = tx2.push(cur) {
                cur = back;
                thread::yield_now();
            }
        }
    });
    let cons = thread::spawn(move || {
        let mut expected = 0u64;
        while expected < count {
            if let Some(got) = rx2.pop() {
                assert_eq!(got, expected);
                expected += 1;
            } else {
                thread::yield_now();
            }
        }
    });
    prod.join().unwrap();
    cons.join().unwrap();

    // AudioSampleRing wrap-around & snapshot_latest_mono.
    let ring = AudioSampleRing::new(2, 256, 48_000);
    assert_eq!(ring.capacity_frames(), 256);
    let mut seq_in = 0usize;
    let mut seq_out = 0usize;
    for _ in 0..10 {
        let mut chunk = [0.0f32; 200]; // 100 stereo frames
        for i in 0..100 {
            chunk[2 * i] = (seq_in + i) as f32;
            chunk[2 * i + 1] = -((seq_in + i) as f32);
        }
        assert_eq!(ring.push_interleaved_stereo(&chunk), 100);
        seq_in += 100;

        let mut l = [0.0f32; 100];
        let mut r = [0.0f32; 100];
        assert_eq!(ring.pop_planar(&mut l, &mut r), 100);
        for i in 0..100 {
            assert_eq!(l[i], (seq_out + i) as f32);
            assert_eq!(r[i], -((seq_out + i) as f32));
        }
        seq_out += 100;
    }

    // Overwrite mono tap wrap-around + snapshot_latest_mono.
    let mono_ring = AudioSampleRing::new(1, 256, 48_000);
    let mut batch = [0.0f32; 100];
    for round in 0..6 {
        for i in 0..100 {
            batch[i] = (round * 100 + i) as f32;
        }
        mono_ring.push_mono_overwrite(&batch);
    }
    let mut snap = [0.0f32; 128];
    let w = mono_ring.snapshot_latest_mono(&mut snap);
    assert_eq!(w, 600);
    for i in 0..128 {
        assert_eq!(snap[i], (600 - 128 + i) as f32);
    }
}

#[test]
fn mono_ring_preserves_bounded_and_independent_overwrite_cursors() {
    let ring = AudioSampleRing::new(1, 256, 48_000);
    let mut cursor = None;
    let mut left = [1.0; 4];
    let mut right = [1.0; 3];
    assert_eq!(ring.read_planar_at(&mut cursor, 2, &mut left, &mut right), 0);
    assert_eq!(cursor, None);
    assert_eq!(left, [0.0, 0.0, 0.0, 1.0]);
    assert_eq!(ring.push_planar_stereo(&[1.0; 257], &[3.0; 257]), 256);
    assert_eq!(ring.push_interleaved_stereo(&[1.0, 3.0]), 0);
    assert_eq!(ring.pop_planar(&mut left, &mut right), 3);
    assert_eq!(right, [2.0; 3]);
    ring.push_planar_stereo_overwrite(&[6.0; 256], &[2.0; 256]);
    assert_eq!(ring.available_at(Some(1), 2), 2);
    assert_eq!(ring.read_planar_at(&mut cursor, 2, &mut left, &mut right), 2);
    assert_eq!(right, [4.0, 4.0, 0.0]);
    assert_eq!(ring.available_at(cursor, 2), 0);
    assert_eq!(ring.read_pos(), 3);
}

#[test]
fn channel_mixing_w3c_speaker_and_discrete_matrices() {
    let make_bus = |vals: &[f32]| {
        let mut b = AudioBus::new_max(vals.len());
        b.silence(vals.len());
        for (c, &v) in vals.iter().enumerate() {
            b.channel_mut(c).fill(v);
        }
        b
    };

    // 1 -> 2 Speakers
    let src1 = make_bus(&[0.8]);
    let mut dst2 = AudioBus::new_max(2);
    dst2.silence(2);
    dst2.mix_from(&src1, ChannelInterpretation::Speakers);
    assert_near(dst2.channel(0)[0], 0.8, 1e-6, "1->2 L");
    assert_near(dst2.channel(1)[0], 0.8, 1e-6, "1->2 R");

    // 2 -> 1 Speakers
    let src2 = make_bus(&[1.0, 0.2]);
    let mut dst1 = AudioBus::new_max(1);
    dst1.silence(1);
    dst1.mix_from(&src2, ChannelInterpretation::Speakers);
    assert_near(dst1.channel(0)[0], 0.6, 1e-6, "2->1 M");

    // 1 -> 6 Speakers (mono maps to Center ch 2)
    let mut dst6 = AudioBus::new_max(6);
    dst6.silence(6);
    dst6.mix_from(&src1, ChannelInterpretation::Speakers);
    for (c, expected) in [0.0, 0.0, 0.8, 0.0, 0.0, 0.0].into_iter().enumerate() {
        assert_near(dst6.channel(c)[0], expected, 1e-6, "1->6");
    }

    // 2 -> 4 and 2 -> 6 Speakers
    let mut dst4 = AudioBus::new_max(4);
    dst4.silence(4);
    dst4.mix_from(&src2, ChannelInterpretation::Speakers);
    assert_near(dst4.channel(0)[0], 1.0, 1e-6, "2->4 L");
    assert_near(dst4.channel(1)[0], 0.2, 1e-6, "2->4 R");
    assert_near(dst4.channel(2)[0], 0.0, 1e-6, "2->4 SL");
    assert_near(dst4.channel(3)[0], 0.0, 1e-6, "2->4 SR");

    dst6.silence(6);
    dst6.mix_from(&src2, ChannelInterpretation::Speakers);
    assert_near(dst6.channel(0)[0], 1.0, 1e-6, "2->6 L");
    assert_near(dst6.channel(1)[0], 0.2, 1e-6, "2->6 R");
    assert_near(dst6.channel(2)[0], 0.0, 1e-6, "2->6 C");

    // 4 -> 6 Speakers (L, R, SL->4, SR->5)
    let src4 = make_bus(&[0.1, 0.2, 0.3, 0.4]);
    dst6.silence(6);
    dst6.mix_from(&src4, ChannelInterpretation::Speakers);
    assert_near(dst6.channel(0)[0], 0.1, 1e-6, "4->6 L");
    assert_near(dst6.channel(1)[0], 0.2, 1e-6, "4->6 R");
    assert_near(dst6.channel(2)[0], 0.0, 1e-6, "4->6 C");
    assert_near(dst6.channel(3)[0], 0.0, 1e-6, "4->6 LFE");
    assert_near(dst6.channel(4)[0], 0.3, 1e-6, "4->6 SL");
    assert_near(dst6.channel(5)[0], 0.4, 1e-6, "4->6 SR");

    // 6 -> 1 Speakers: SQRT1_2*(L+R) + C + 0.5*(SL+SR)
    let src6 = make_bus(&[1.0, 0.5, 0.4, 0.9, 0.2, 0.6]);
    dst1.silence(1);
    dst1.mix_from(&src6, ChannelInterpretation::Speakers);
    let exp_6_1 = FRAC_1_SQRT_2 * (1.0 + 0.5) + 0.4 + 0.5 * (0.2 + 0.6);
    assert_near(dst1.channel(0)[0], exp_6_1, 1e-6, "6->1");

    // 6 -> 2 Speakers: L + SQRT1_2*(C + SL), R + SQRT1_2*(C + SR)
    dst2.silence(2);
    dst2.mix_from(&src6, ChannelInterpretation::Speakers);
    assert_near(
        dst2.channel(0)[0],
        1.0 + FRAC_1_SQRT_2 * (0.4 + 0.2),
        1e-6,
        "6->2 L",
    );
    assert_near(
        dst2.channel(1)[0],
        0.5 + FRAC_1_SQRT_2 * (0.4 + 0.6),
        1e-6,
        "6->2 R",
    );

    // 6 -> 4 Speakers
    dst4.silence(4);
    dst4.mix_from(&src6, ChannelInterpretation::Speakers);
    assert_near(dst4.channel(0)[0], 1.0 + FRAC_1_SQRT_2 * 0.4, 1e-6, "6->4 L");
    assert_near(dst4.channel(1)[0], 0.5 + FRAC_1_SQRT_2 * 0.4, 1e-6, "6->4 R");
    assert_near(dst4.channel(2)[0], 0.2, 1e-6, "6->4 SL");
    assert_near(dst4.channel(3)[0], 0.6, 1e-6, "6->4 SR");

    // Discrete truncation (6 -> 2) & zero-pad (2 -> 6)
    dst2.silence(2);
    dst2.mix_from(&src6, ChannelInterpretation::Discrete);
    assert_near(dst2.channel(0)[0], 1.0, 1e-6, "discrete 6->2 ch0");
    assert_near(dst2.channel(1)[0], 0.5, 1e-6, "discrete 6->2 ch1");

    dst6.silence(6);
    dst6.mix_from(&src2, ChannelInterpretation::Discrete);
    assert_near(dst6.channel(0)[0], 1.0, 1e-6, "discrete 2->6 ch0");
    assert_near(dst6.channel(1)[0], 0.2, 1e-6, "discrete 2->6 ch1");
    for c in 2..6 {
        assert_near(dst6.channel(c)[0], 0.0, 1e-6, "discrete 2->6 zero pad");
    }

    assert_eq!(compute_channel_count(ChannelCountMode::Max, 2, 6), 6);
    assert_eq!(compute_channel_count(ChannelCountMode::ClampedMax, 2, 6), 2);
    assert_eq!(compute_channel_count(ChannelCountMode::Explicit, 4, 1), 4);
}

#[test]
fn param_timeline_all_six_automations_and_cancel() {
    let mut p = AudioParamState::new(0.0, -10.0, 10.0, AutomationRate::ARate, false, 64);

    // 1. SetValue + LinearRamp
    p.set_value_at_time(1.0, 0.0).unwrap();
    p.linear_ramp_to_value_at_time(5.0, 1.0, 0.0).unwrap();
    assert_near(p.intrinsic_value_at(0.0), 1.0, 1e-5, "linear t=0");
    assert_near(p.intrinsic_value_at(0.25), 2.0, 1e-5, "linear t=0.25");
    assert_near(p.intrinsic_value_at(0.5), 3.0, 1e-5, "linear t=0.5");
    assert_near(p.intrinsic_value_at(1.0), 5.0, 1e-5, "linear t=1.0");

    // 2. ExponentialRamp (including zero rejection + sign-change safety)
    assert!(matches!(
        p.exponential_ramp_to_value_at_time(0.0, 2.0, 0.0),
        Err(AudioError::Range(_))
    ));
    p.exponential_ramp_to_value_at_time(20.0, 2.0, 0.0).unwrap();
    // 5 * (20/5)^0.5 = 10.0
    assert_near(p.intrinsic_value_at(1.5), 10.0, 1e-5, "exp t=1.5");
    assert_near(p.intrinsic_value_at(2.0), 20.0, 1e-5, "exp t=2.0");

    // Opposite sign exponential ramp: safe (no NaN), holds v0 then jumps at t1.
    let mut p_sign = AudioParamState::new(1.0, -10.0, 10.0, AutomationRate::ARate, false, 64);
    p_sign.set_value_at_time(2.0, 0.0).unwrap();
    p_sign.exponential_ramp_to_value_at_time(-2.0, 1.0, 0.0).unwrap();
    assert_near(p_sign.intrinsic_value_at(0.5), 2.0, 1e-5, "exp sign hold");
    assert_near(p_sign.intrinsic_value_at(1.0), -2.0, 1e-5, "exp sign end");

    // 3. SetTarget (tau > 0 and tau == 0 instant step)
    let mut p_tgt = AudioParamState::new(0.0, -10.0, 10.0, AutomationRate::ARate, false, 64);
    p_tgt.set_value_at_time(0.0, 0.0).unwrap();
    p_tgt.set_target_at_time(1.0, 0.5, 0.25).unwrap();
    let exp_075 = 1.0 - (-1.0f64).exp() as f32;
    assert_near(p_tgt.intrinsic_value_at(0.75), exp_075, 1e-5, "setTarget tau=0.25");
    p_tgt.set_target_at_time(0.5, 2.0, 0.0).unwrap();
    assert_near(p_tgt.intrinsic_value_at(2.0), 0.5, 1e-5, "setTarget tau=0");

    // 4. SetValueCurve + overlap rejection (NotSupported) + len < 2 (InvalidState)
    let mut p_curve = AudioParamState::new(0.0, -10.0, 10.0, AutomationRate::ARate, false, 64);
    assert!(matches!(
        p_curve.set_value_curve_at_time(Arc::from([1.0f32]), 0.0, 1.0),
        Err(AudioError::InvalidState(_))
    ));
    p_curve
        .set_value_curve_at_time(Arc::from([0.0f32, 2.0, 1.0]), 1.0, 2.0)
        .unwrap();
    assert!(matches!(
        p_curve.set_value_at_time(3.0, 1.5),
        Err(AudioError::NotSupported(_))
    ));
    assert!(matches!(
        p_curve.set_value_curve_at_time(Arc::from([0.0f32, 1.0]), 2.5, 1.0),
        Err(AudioError::NotSupported(_))
    ));
    assert_near(p_curve.intrinsic_value_at(1.0), 0.0, 1e-5, "curve start");
    assert_near(p_curve.intrinsic_value_at(1.5), 1.0, 1e-5, "curve quarter");
    assert_near(p_curve.intrinsic_value_at(2.0), 2.0, 1e-5, "curve mid");
    assert_near(p_curve.intrinsic_value_at(2.5), 1.5, 1e-5, "curve 3/4");
    assert_near(p_curve.intrinsic_value_at(4.0), 1.0, 1e-5, "curve hold after end");

    // 5. cancelScheduledValues & cancelAndHoldAtTime
    let mut p_cancel = AudioParamState::new(0.0, -10.0, 10.0, AutomationRate::ARate, false, 64);
    p_cancel.set_value_at_time(0.0, 0.0).unwrap();
    p_cancel.linear_ramp_to_value_at_time(4.0, 1.0, 0.0).unwrap();
    p_cancel.set_value_at_time(9.0, 2.0).unwrap();
    p_cancel.cancel_and_hold_at_time(0.5, &mut |_| {}).unwrap();
    assert_near(p_cancel.intrinsic_value_at(0.25), 1.0, 1e-5, "hold ramp before");
    assert_near(p_cancel.intrinsic_value_at(0.5), 2.0, 1e-5, "hold ramp at cancel");
    assert_near(p_cancel.intrinsic_value_at(3.0), 2.0, 1e-5, "hold ramp after cancel");

    let mut retired = 0usize;
    p_curve
        .cancel_scheduled_values(1.5, &mut |_| retired += 1)
        .unwrap();
    assert_eq!(retired, 1);
    assert_near(p_curve.intrinsic_value_at(2.0), 0.0, 1e-5, "cancelled curve");

    // 6. a-rate modulation addition + clamping
    let mut p_mod = AudioParamState::new(8.0, -10.0, 10.0, AutomationRate::ARate, false, 64);
    let mut mod_in = [0.0f32; RENDER_QUANTUM_FRAMES];
    mod_in[0] = 5.0; // 8 + 5 -> clamped to 10
    mod_in[1] = -25.0; // 8 - 25 -> clamped to -10
    mod_in[2] = -3.0; // 8 - 3 = 5
    let mut out = [0.0f32; RENDER_QUANTUM_FRAMES];
    let is_const = p_mod.compute_quantum(0, 48_000.0, Some(&mod_in), &mut out, &mut |_| {});
    assert!(!is_const);
    assert_near(out[0], 10.0, 1e-6, "mod clamp max");
    assert_near(out[1], -10.0, 1e-6, "mod clamp min");
    assert_near(out[2], 5.0, 1e-6, "mod sum");
}

#[test]
fn graph_topological_pull_and_cycle_rules() {
    let sr = 48_000.0;
    let limits = AudioLimits::default();

    // A. Diamond DAG: src -> g1(0.25), g2(0.75) -> dest (sums cleanly, src evaluated once).
    {
        let mut offline = OfflineRenderEngine::new(1, 256, sr, limits).unwrap();
        let src = offline.graph_mut().add_node(NodeSpec::Oscillator).unwrap();
        let g1 = offline.graph_mut().add_node(NodeSpec::Gain).unwrap();
        let g2 = offline.graph_mut().add_node(NodeSpec::Gain).unwrap();
        if let NodeKind::Oscillator(o) = &mut offline.graph_mut().node_mut(src).unwrap().kind {
            o.frequency.set_value(1000.0);
            o.start(0.0).unwrap();
        }
        if let NodeKind::Gain(g) = &mut offline.graph_mut().node_mut(g1).unwrap().kind {
            g.gain.set_value(0.25);
        }
        if let NodeKind::Gain(g) = &mut offline.graph_mut().node_mut(g2).unwrap().kind {
            g.gain.set_value(0.75);
        }
        for edge in [
            GraphEdge { src_node: src, src_output: 0, target: EdgeTarget::NodeInput { node: g1, input: 0 } },
            GraphEdge { src_node: src, src_output: 0, target: EdgeTarget::NodeInput { node: g2, input: 0 } },
            GraphEdge { src_node: g1, src_output: 0, target: EdgeTarget::NodeInput { node: NodeId::DESTINATION, input: 0 } },
            GraphEdge { src_node: g2, src_output: 0, target: EdgeTarget::NodeInput { node: NodeId::DESTINATION, input: 0 } },
        ] {
            offline.graph_mut().connect(edge).unwrap();
        }
        let buf = offline.render_to_completion().unwrap();
        let ch0 = buf.channel_data(0).unwrap();
        for i in 0..256 {
            let expected = (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / sr as f64).sin() as f32;
            assert_near(ch0[i], expected, 1e-4, "diamond DAG sample");
        }
    }

    // B. Zero-delay cycle: src -> g1 -> g2 -> g1, g1 -> dest outputs exact 0.0 silence.
    {
        let mut offline = OfflineRenderEngine::new(1, 256, sr, limits).unwrap();
        let src = offline.graph_mut().add_node(NodeSpec::ConstantSource).unwrap();
        let g1 = offline.graph_mut().add_node(NodeSpec::Gain).unwrap();
        let g2 = offline.graph_mut().add_node(NodeSpec::Gain).unwrap();
        if let NodeKind::ConstantSource(c) = &mut offline.graph_mut().node_mut(src).unwrap().kind {
            c.start(0.0).unwrap();
        }
        for edge in [
            GraphEdge { src_node: src, src_output: 0, target: EdgeTarget::NodeInput { node: g1, input: 0 } },
            GraphEdge { src_node: g1, src_output: 0, target: EdgeTarget::NodeInput { node: g2, input: 0 } },
            GraphEdge { src_node: g2, src_output: 0, target: EdgeTarget::NodeInput { node: g1, input: 0 } },
            GraphEdge { src_node: g1, src_output: 0, target: EdgeTarget::NodeInput { node: NodeId::DESTINATION, input: 0 } },
        ] {
            offline.graph_mut().connect(edge).unwrap();
        }
        let buf = offline.render_to_completion().unwrap();
        for &s in buf.channel_data(0).unwrap() {
            assert_eq!(s, 0.0, "zero-delay cycle must output exact silence");
        }
    }

    // C. Feedback cycle with DelayNode: src -> g1 -> delay(0.001) -> g2(0.5) -> g1, g1 -> dest
    //    clamps delay to >= 128 samples and produces decaying echoes at exact 128-sample intervals!
    {
        let mut offline = OfflineRenderEngine::new(1, 640, sr, limits).unwrap();
        let mut imp = vec![0.0f32; 640];
        imp[0] = 1.0;
        let imp_buf = Arc::new(AudioBufferData::from_planar(sr, vec![imp]).unwrap());
        let src = offline.graph_mut().add_node(NodeSpec::AudioBufferSource).unwrap();
        let g1 = offline.graph_mut().add_node(NodeSpec::Gain).unwrap();
        let delay = offline.graph_mut().add_node(NodeSpec::Delay { max_delay_time: 1.0 }).unwrap();
        let g2 = offline.graph_mut().add_node(NodeSpec::Gain).unwrap();

        if let NodeKind::AudioBufferSource(b) = &mut offline.graph_mut().node_mut(src).unwrap().kind {
            b.set_buffer(Some(imp_buf)).unwrap();
            b.start(0.0, None, None).unwrap();
        }
        if let NodeKind::Delay(d) = &mut offline.graph_mut().node_mut(delay).unwrap().kind {
            d.delay_time.set_value(0.001); // 48 samples -> clamped to 128 in cycle!
        }
        if let NodeKind::Gain(g) = &mut offline.graph_mut().node_mut(g2).unwrap().kind {
            g.gain.set_value(0.5);
        }
        for edge in [
            GraphEdge { src_node: src, src_output: 0, target: EdgeTarget::NodeInput { node: g1, input: 0 } },
            GraphEdge { src_node: g1, src_output: 0, target: EdgeTarget::NodeInput { node: delay, input: 0 } },
            GraphEdge { src_node: delay, src_output: 0, target: EdgeTarget::NodeInput { node: g2, input: 0 } },
            GraphEdge { src_node: g2, src_output: 0, target: EdgeTarget::NodeInput { node: g1, input: 0 } },
            GraphEdge { src_node: g1, src_output: 0, target: EdgeTarget::NodeInput { node: NodeId::DESTINATION, input: 0 } },
        ] {
            offline.graph_mut().connect(edge).unwrap();
        }
        let buf = offline.render_to_completion().unwrap();
        let ch0 = buf.channel_data(0).unwrap();
        assert_near(ch0[0], 1.0, 1e-6, "echo 0");
        assert_near(ch0[128], 0.5, 1e-6, "echo 1");
        assert_near(ch0[256], 0.25, 1e-6, "echo 2");
        assert_near(ch0[384], 0.125, 1e-6, "echo 3");
        assert_near(ch0[512], 0.0625, 1e-6, "echo 4");
        for i in 0..640 {
            if i % 128 != 0 {
                assert_near(ch0[i], 0.0, 1e-6, "between echoes");
            }
        }
    }
}

#[test]
fn node_layouts_keep_channel_limits_and_parameter_indices_distinct() {
    let mut graph = AudioGraph::new(48_000.0, 3, AudioLimits::default(), None, None);
    let dest = graph.node(NodeId::DESTINATION).unwrap();
    assert_eq!((dest.inputs[0].channels(), dest.outputs.len()), (3, 0));
    let id = graph.add_node(NodeSpec::ConstantSource).unwrap();
    let mono = graph.node(id).unwrap();
    assert_eq!((mono.channel_count, mono.outputs[0].max_channels()), (2, 1));
    let id = graph.add_node(NodeSpec::ChannelSplitter { num_outputs: 4 }).unwrap();
    let split = graph.node_mut(id).unwrap();
    assert_eq!(split.channel_interpretation, ChannelInterpretation::Discrete);
    assert!(split.set_channel_config(Some(4), Some(ChannelCountMode::Explicit), None).is_ok());
    assert!(split.set_channel_config(Some(2), None, None).is_err());
    let id = graph.add_node(NodeSpec::Panner).unwrap();
    let panner = graph.node_mut(id).unwrap();
    assert_eq!(panner.kind.num_params(), 6);
    assert!(panner.kind.param_mut(ParamIndex(6)).is_none());
    for i in 0..6 {
        panner.kind.param_mut(ParamIndex(i)).unwrap().set_value(i as f32);
    }
    let NodeKind::Panner(state) = &panner.kind else { panic!("expected panner") };
    assert_eq!([state.position_x.value(), state.position_y.value(), state.position_z.value()], [0.0, 1.0, 2.0]);
    assert_eq!([state.orientation_x.value(), state.orientation_y.value(), state.orientation_z.value()], [3.0, 4.0, 5.0]);
}

#[test]
fn cycle_breaking_requires_an_audio_edge_and_preserves_independent_inputs() {
    let mut offline = OfflineRenderEngine::new(1, 256, 48_000.0, AudioLimits::default()).unwrap();
    let graph = offline.graph_mut();
    let src = graph.add_node(NodeSpec::ConstantSource).unwrap();
    let sum = graph.add_node(NodeSpec::Gain).unwrap();
    let feedback = graph.add_node(NodeSpec::Gain).unwrap();
    let delay = graph.add_node(NodeSpec::Delay { max_delay_time: 0.1 }).unwrap();
    let param_only = graph.add_node(NodeSpec::Delay { max_delay_time: 0.1 }).unwrap();
    if let NodeKind::ConstantSource(source) = &mut graph.node_mut(src).unwrap().kind {
        source.start(0.0).unwrap();
    }
    // Cutting the delay leaves a zero-delay self-loop. Only feedback is muted.
    // The other delay has audio input from outside its component and a delayTime loop.
    for (src_node, node) in [
        (src, sum), (sum, delay), (delay, feedback), (feedback, feedback),
        (feedback, sum), (sum, NodeId::DESTINATION),
        (src, param_only), (param_only, NodeId::DESTINATION),
    ] {
        graph.connect(GraphEdge { src_node, src_output: 0, target: EdgeTarget::NodeInput { node, input: 0 } }).unwrap();
    }
    graph.connect(GraphEdge {
        src_node: param_only, src_output: 0,
        target: EdgeTarget::Param { node: param_only, param: ParamIndex(0) },
    }).unwrap();
    let render = offline.render_to_completion().unwrap();
    assert!(render.channel_data(0).unwrap().iter().all(|&sample| sample == 1.0));
}

#[test]
fn input_and_listener_fan_in_keep_connection_order_across_rebuilds() {
    let mut graph = AudioGraph::new(48_000.0, 1, AudioLimits::default(), None, None);
    let gain = graph.add_node(NodeSpec::Gain).unwrap();
    let mut edges = Vec::new();
    // Reversing this addition loses the half-unit contribution.
    for value in [1.0e10, -1.0e10, 0.5] {
        let src_node = graph.add_node(NodeSpec::ConstantSource).unwrap();
        if let NodeKind::ConstantSource(source) = &mut graph.node_mut(src_node).unwrap().kind {
            source.offset.set_value(value);
            source.start(0.0).unwrap();
        }
        for target in [
            EdgeTarget::NodeInput { node: gain, input: 0 },
            EdgeTarget::Param { node: gain, param: ParamIndex(0) },
            EdgeTarget::Listener { param: ParamIndex(0) },
        ] {
            let edge = GraphEdge { src_node, src_output: 0, target };
            graph.connect(edge).unwrap();
            edges.push(edge);
        }
    }
    graph.connect(GraphEdge {
        src_node: gain, src_output: 0, target: EdgeTarget::NodeInput { node: NodeId::DESTINATION, input: 0 },
    }).unwrap();
    let mut output = [0.0; RENDER_QUANTUM_FRAMES];
    graph.render_quantum(&mut [&mut output]);
    assert_eq!(output[0], 0.75);
    assert_eq!(graph.listener.q_pos_x[0], 0.5);
    for &edge in &edges[..3] {
        assert!(graph.disconnect_edge(edge));
        graph.connect(edge).unwrap();
    }
    graph.render_quantum(&mut [&mut output]);
    assert_eq!(output[0], 0.0);
    assert_eq!(graph.listener.q_pos_x[0], 0.0);
}

#[test]
fn offline_commands_apply_immediately_without_changing_renderer_state() {
    use makepad_web_audio::{AudioContextState, ParamEvent};

    let mut offline = OfflineRenderEngine::new(1, 128, 32_768.0, AudioLimits::default()).unwrap();
    offline.apply_command(GraphCommand::SetRunning(true));
    offline.apply_command(GraphCommand::Close);
    assert_eq!(offline.state(), AudioContextState::Suspended);

    let curve: Arc<[f32]> = Arc::from([0.0, 1.0]);
    offline.apply_command(GraphCommand::ListenerParamSchedule {
        param: 0,
        event: ParamEvent::SetValueCurve { values: curve.clone(), start_time: 1.0, duration: 0.5 },
    });
    assert_eq!(Arc::strong_count(&curve), 2);
    offline.apply_command(GraphCommand::ListenerParamCancel { param: 0, cancel_time: 0.0 });
    assert_eq!(Arc::strong_count(&curve), 1);

    let node = offline.graph_mut().add_node(NodeSpec::ConstantSource).unwrap();
    offline.apply_command(GraphCommand::ParamSetValue { node, param: ParamIndex(0), value: 0.25 });
    offline.apply_command(GraphCommand::ParamSchedule {
        node, param: ParamIndex(0), event: ParamEvent::SetValue { value: 0.5, time: 64.0 / 32_768.0 },
    });
    offline.apply_command(GraphCommand::Connect(GraphEdge {
        src_node: node, src_output: 0, target: EdgeTarget::NodeInput { node: NodeId::DESTINATION, input: 0 },
    }));
    offline.apply_command(GraphCommand::SourceStart { node, when: 0.0, offset: None, duration: None });
    offline.apply_command(GraphCommand::SourceStop { node, when: 96.0 / 32_768.0 });
    let buffer = offline.render_to_completion().unwrap();
    let samples = buffer.channel_data(0).unwrap();
    assert_eq!(&samples[..64], &[0.25; 64]);
    assert_eq!(&samples[64..96], &[0.5; 32]);
    assert_eq!(&samples[96..], &[0.0; 32]);
}

#[test]
fn quotas_enforced_nodes_delay_buffer_and_nan_sanitization() {
    let limits = AudioLimits { max_nodes_per_context: 512, ..AudioLimits::default() };
    assert_eq!(WebAudioPolicy::default(), WebAudioPolicy::Disabled);

    // Strict opt-in policy check: Disabled refuses context creation.
    assert!(matches!(
        AudioContextController::new_pair(48_000.0, limits, WebAudioPolicy::Disabled),
        Err(AudioError::NotSupported(_))
    ));
    assert!(matches!(
        OfflineRenderEngine::new_with_policy(2, 128, 48_000.0, limits, WebAudioPolicy::Disabled),
        Err(AudioError::NotSupported(_))
    ));

    // Max 512 nodes per context (slot 0 is Destination, plus 511 created = 512; 513th fails).
    let mut graph = AudioGraph::new(48_000.0, 2, limits, None, None);
    for _ in 0..511 {
        graph.add_node(NodeSpec::Gain).unwrap();
    }
    assert_eq!(graph.live_node_count(), 512);
    assert!(matches!(
        graph.add_node(NodeSpec::Gain),
        Err(AudioError::QuotaExceeded(_))
    ));

    // Same 513th-node quota on AudioContextController.
    let (mut ctrl, _renderer) =
        AudioContextController::new_pair(48_000.0, limits, WebAudioPolicy::AllowAll).unwrap();
    for _ in 0..511 {
        ctrl.create_node(NodeSpec::Gain).unwrap();
    }
    assert!(matches!(
        ctrl.create_node(NodeSpec::Gain),
        Err(AudioError::QuotaExceeded(_))
    ));

    // W3C: maxDelayTime >= 180 s, over a host's lower cap, or <= 0 s is NotSupported.
    let mut g_delay = AudioGraph::new(48_000.0, 2, limits, None, None);
    assert!(matches!(
        g_delay.add_node(NodeSpec::Delay { max_delay_time: 180.0 }),
        Err(AudioError::NotSupported(_))
    ));
    let capped = AudioLimits { max_delay_time_secs: 10.0, ..limits };
    assert!(matches!(
        AudioGraph::new(48_000.0, 2, capped, None, None).add_node(NodeSpec::Delay { max_delay_time: 10.5 }),
        Err(AudioError::NotSupported(_))
    ));
    assert!(matches!(
        g_delay.add_node(NodeSpec::Delay { max_delay_time: 0.0 }),
        Err(AudioError::NotSupported(_))
    ));

    // Buffer exceeding 64 MiB quota rejected with QuotaExceeded.
    assert!(matches!(
        AudioBufferData::new(2, 9_000_000, 48_000.0, limits.max_decoded_buffer_bytes),
        Err(AudioError::QuotaExceeded(_))
    ));

    // W3C (WPT nan-param): non-finite samples flow between nodes into an offline render.
    let mut offline = OfflineRenderEngine::new(1, 256, 48_000.0, limits).unwrap();
    let bad_buf = Arc::new(
        AudioBufferData::from_planar(48_000.0, vec![vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.5]])
            .unwrap(),
    );
    let src = offline.graph_mut().add_node(NodeSpec::AudioBufferSource).unwrap();
    let gain = offline.graph_mut().add_node(NodeSpec::Gain).unwrap();
    if let NodeKind::AudioBufferSource(b) = &mut offline.graph_mut().node_mut(src).unwrap().kind {
        b.set_buffer(Some(bad_buf)).unwrap();
        b.start(0.0, None, None).unwrap();
    }
    for edge in [
        GraphEdge { src_node: src, src_output: 0, target: EdgeTarget::NodeInput { node: gain, input: 0 } },
        GraphEdge { src_node: gain, src_output: 0, target: EdgeTarget::NodeInput { node: NodeId::DESTINATION, input: 0 } },
    ] {
        offline.graph_mut().connect(edge).unwrap();
    }
    let out = offline.render_to_completion().unwrap();
    let d = &out.channel_data(0).unwrap()[..4];
    assert!(
        d[0].is_nan() && d[1] == f32::INFINITY && d[2] == f32::NEG_INFINITY && d[3] == 0.5,
        "offline output keeps non-finite samples: {d:?}"
    );

    // The live device output never carries them: +inf and -inf summed at the destination
    // make NaN, which reaches the device as silence.
    let (mut ctrl, mut renderer) =
        AudioContextController::new_pair(48_000.0, limits, WebAudioPolicy::AllowAll).unwrap();
    let src = ctrl.create_node(NodeSpec::ConstantSource).unwrap();
    ctrl.send(GraphCommand::ParamSetValue { node: src, param: ParamIndex(0), value: 1e30 }).unwrap();
    for g in [1e30, -1e30] {
        let gain = ctrl.create_node(NodeSpec::Gain).unwrap();
        ctrl.send(GraphCommand::ParamSetValue { node: gain, param: ParamIndex(0), value: g }).unwrap();
        ctrl.connect(GraphEdge { src_node: src, src_output: 0, target: EdgeTarget::NodeInput { node: gain, input: 0 } })
            .unwrap();
        ctrl.connect(GraphEdge {
            src_node: gain,
            src_output: 0,
            target: EdgeTarget::NodeInput { node: NodeId::DESTINATION, input: 0 },
        })
        .unwrap();
    }
    ctrl.send(GraphCommand::SourceStart { node: src, when: 0.0, offset: None, duration: None }).unwrap();
    ctrl.set_running(true).unwrap();
    let (mut l, mut r) = ([0.0f32; 256], [0.0f32; 256]);
    assert!(renderer.render_add(48_000, 0, &mut l, &mut r));
    assert!(l.iter().chain(&r).all(|s| *s == 0.0), "device output is sanitized");
}

#[test]
fn p1_regression_checks_param_boundary_waveshaper_dc_self_delay_and_mixed_cycle() {
    let sr = 48_000.0;
    let limits = AudioLimits::default();

    // 1. AudioParam boundary: setValue(1, 0) + setValue(2, 128/sr), render [0..128), then
    //    cancelScheduledValues(128/sr) must revert to 1.0 (not 2.0).
    let mut p = AudioParamState::new(0.0, -10.0, 10.0, AutomationRate::ARate, false, 64);
    p.set_value_at_time(1.0, 0.0).unwrap();
    p.set_value_at_time(2.0, 128.0 / sr as f64).unwrap();
    let mut out = [0.0f32; 128];
    p.compute_quantum(0, sr, None, &mut out, &mut drop);
    assert_eq!(out[0], 1.0);
    p.cancel_scheduled_values(128.0 / sr as f64, &mut drop).unwrap();
    p.compute_quantum(128, sr, None, &mut out, &mut drop);
    assert_eq!(out[0], 1.0, "cancelling at boundary must preserve predecessor");

    // 2. WaveShaper with no input and curve mapping 0 -> 1.0 emits 1.0 DC.
    let mut off = OfflineRenderEngine::new(1, 128, sr, limits).unwrap();
    let ws = off.graph_mut().add_node(NodeSpec::WaveShaper).unwrap();
    if let NodeKind::WaveShaper(w) = &mut off.graph_mut().node_mut(ws).unwrap().kind {
        w.set_curve(Some(Arc::from([1.0f32, 1.0, 1.0])), 1024).unwrap();
    }
    off.graph_mut().connect(GraphEdge {
        src_node: ws,
        src_output: 0,
        target: EdgeTarget::NodeInput { node: NodeId::DESTINATION, input: 0 },
    }).unwrap();
    let buf = off.render_to_completion().unwrap();
    assert_near(buf.channel_data(0).unwrap()[0], 1.0, 1e-6, "WaveShaper DC with no input");

    // 3. DelayNode self-edge (d -> d) preserves feedback across quanta.
    let mut off = OfflineRenderEngine::new(1, 384, sr, limits).unwrap();
    let mut imp = vec![0.0f32; 384];
    imp[0] = 1.0;
    let src = off.graph_mut().add_node(NodeSpec::AudioBufferSource).unwrap();
    let delay = off.graph_mut().add_node(NodeSpec::Delay { max_delay_time: 1.0 }).unwrap();
    if let NodeKind::AudioBufferSource(b) = &mut off.graph_mut().node_mut(src).unwrap().kind {
        b.set_buffer(Some(Arc::new(AudioBufferData::from_planar(sr, vec![imp]).unwrap()))).unwrap();
        b.start(0.0, None, None).unwrap();
    }
    if let NodeKind::Delay(d) = &mut off.graph_mut().node_mut(delay).unwrap().kind {
        d.delay_time.set_value(128.0 / sr);
    }
    for e in [
        GraphEdge { src_node: src, src_output: 0, target: EdgeTarget::NodeInput { node: delay, input: 0 } },
        GraphEdge { src_node: delay, src_output: 0, target: EdgeTarget::NodeInput { node: delay, input: 0 } },
        GraphEdge { src_node: delay, src_output: 0, target: EdgeTarget::NodeInput { node: NodeId::DESTINATION, input: 0 } },
    ] {
        off.graph_mut().connect(e).unwrap();
    }
    let buf = off.render_to_completion().unwrap();
    let ch0 = buf.channel_data(0).unwrap();
    assert_near(ch0[128], 1.0, 1e-6, "self-delay echo 1");
    assert_near(ch0[256], 1.0, 1e-6, "self-delay echo 2");

    // 4. Zero-delay cycle feeding Destination does not mute an independent valid source.
    let mut off = OfflineRenderEngine::new(1, 128, sr, limits).unwrap();
    let csrc = off.graph_mut().add_node(NodeSpec::ConstantSource).unwrap();
    let g1 = off.graph_mut().add_node(NodeSpec::Gain).unwrap();
    let g2 = off.graph_mut().add_node(NodeSpec::Gain).unwrap();
    if let NodeKind::ConstantSource(c) = &mut off.graph_mut().node_mut(csrc).unwrap().kind {
        c.offset.set_value(0.5);
        c.start(0.0).unwrap();
    }
    for e in [
        GraphEdge { src_node: g1, src_output: 0, target: EdgeTarget::NodeInput { node: g2, input: 0 } },
        GraphEdge { src_node: g2, src_output: 0, target: EdgeTarget::NodeInput { node: g1, input: 0 } },
        GraphEdge { src_node: g1, src_output: 0, target: EdgeTarget::NodeInput { node: NodeId::DESTINATION, input: 0 } },
        GraphEdge { src_node: csrc, src_output: 0, target: EdgeTarget::NodeInput { node: NodeId::DESTINATION, input: 0 } },
    ] {
        off.graph_mut().connect(e).unwrap();
    }
    let buf = off.render_to_completion().unwrap();
    assert_near(buf.channel_data(0).unwrap()[0], 0.5, 1e-6, "independent source survives cycle");
}
