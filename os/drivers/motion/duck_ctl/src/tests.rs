use crate::config::*;
use crate::controller::{observation, *};
use crate::policy::*;
use crate::safety::*;
use crate::wire::*;
use dxl2::crc::crc16;
use dxl2::imu_to_dxl::RawSample;
use dxl2::xl330::*;
use dxl2::{BusConfig, BusPolicy, DxlBus, DxlError, HalfDuplexSerial, SyncReadKind, SyncWriteAllowed};
use lsm6dsv16x::{reg, I2cRegBus, Lsm6dsv16x, Quaternion, ADDR_LOW, CHIP_ID};
use std::boxed::Box;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::string::String;
use std::vec::Vec;
use std::{format, vec};

// ---- ONNX files ----

fn varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn field(number: u64, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    varint(number << 3 | 2, &mut out);
    varint(content.len() as u64, &mut out);
    out.extend_from_slice(content);
    out
}

fn int(number: u64, value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    varint(number << 3, &mut out);
    varint(value, &mut out);
    out
}

fn floats(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// Its floats are packed (field 4) for a vector and raw (field 9) for a matrix, as both occur.
fn tensor(name: &str, dims: &[usize], values: &[f32]) -> Vec<u8> {
    let place = if dims.len() == 2 { 9 } else { 4 };
    let dims: Vec<u8> = dims.iter().flat_map(|&d| int(1, d as u64)).collect();
    [dims, int(2, 1), field(place, &floats(values)), field(8, name.as_bytes())].concat()
}

fn node(op: &str, inputs: &[&str], output: &str, attributes: &[(&str, f32)]) -> Vec<u8> {
    let mut out: Vec<u8> = inputs.iter().flat_map(|name| field(1, name.as_bytes())).collect();
    out.extend(field(2, output.as_bytes()));
    out.extend(field(4, op.as_bytes()));
    for (name, value) in attributes {
        let value = if name.starts_with("trans") { int(3, *value as u64) } else { [&[0x15][..], &value.to_le_bytes()].concat() };
        out.extend(field(5, &[field(1, name.as_bytes()), value].concat()));
    }
    out
}

fn model(nodes: &[Vec<u8>], tensors: &[Vec<u8>], metadata: &[(&str, &str)]) -> Vec<u8> {
    let mut graph: Vec<u8> = nodes.iter().flat_map(|n| field(1, n)).collect();
    graph.extend(tensors.iter().flat_map(|t| field(5, t)));
    graph.extend(field(11, &field(1, b"obs")));
    graph.extend(field(12, &field(1, b"act")));
    let mut out = [int(1, 8), field(7, &graph)].concat();
    for (key, value) in metadata {
        out.extend(field(14, &[field(1, key.as_bytes()), field(2, value.as_bytes())].concat()));
    }
    out
}

/// Repeatable values in `-scale..scale`.
fn noise(count: usize, seed: u32, scale: f32) -> Vec<f32> {
    let mut state = seed | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (state as f32 / u32::MAX as f32 * 2.0 - 1.0) * scale
    };
    (0..count).map(|_| next()).collect()
}

/// `act[i] = gain * obs[first + i] + bias[i]`.
fn echo(first: usize, gain: f32, bias: &[f32; JOINTS]) -> Vec<u8> {
    let mut weights = vec![0.0; JOINTS * observation::SIZE];
    for i in 0..JOINTS.min(observation::SIZE - first) {
        weights[i * observation::SIZE + first + i] = gain;
    }
    model(
        &[node("Gemm", &["obs", "w", "b"], "act", &[("transB", 1.0)])],
        &[tensor("w", &[JOINTS, observation::SIZE], &weights), tensor("b", &[JOINTS], bias)],
        &[],
    )
}

// ---- Policies ----

#[test]
fn the_maths_agrees_with_std() {
    for i in -8700..8800 {
        let x = i as f32 * 0.01;
        let (got, want) = (f64::from(exp(x)), f64::from(x).exp());
        assert!((got / want - 1.0).abs() < 5e-7, "exp {x}: {got} {want}");
        assert!((f64::from(tanh(x)) - f64::from(x).tanh()).abs() < 3e-7, "tanh {x}");
        let (sine, cosine) = sin_cos_turns(x * 0.02);
        let angle = f64::from(x * 0.02) * std::f64::consts::TAU;
        assert!((f64::from(sine) - angle.sin()).abs() < 1e-6 && (f64::from(cosine) - angle.cos()).abs() < 1e-6, "sine {x}");
    }
    assert!(exp(f32::NAN).is_nan() && tanh(f32::NAN).is_nan() && silu(1.0, f32::NAN).is_nan());
    for (x, want) in [(-3e38, 0.0), (-90.0, 0.0), (3e38, 3e38), (-1.0, -0.268_941_4)] {
        assert!((silu(1.0, x) - want).abs() < 1e-6, "silu {x}: {}", silu(1.0, x));
    }
}

/// An activation would make a finite action of an infinite layer.
#[test]
fn an_infinity_inside_a_policy_is_seen() {
    for activation in ["Relu", "Elu", "Tanh", "Silu"] {
        let bytes = model(&[node("MatMul", &["obs", "w"], "a", &[]), node(activation, &["a"], "act", &[])], &[tensor("w", &[1, 1], &[-3e38])], &[]);
        let policy = MlpPolicy::from_onnx(&bytes).unwrap();
        let mut out = [0.0];
        assert_eq!(policy.eval(&[10.0], &mut out, &mut Scratch::default()), Err(PolicyError::NotFinite), "{activation}");
        assert_eq!(policy.eval(&[1.0], &mut out, &mut Scratch::default()), Ok(()), "{activation}");
        assert!((-1.0..=0.0).contains(&out[0]), "{activation}: {out:?}");
    }
}

/// Both weight layouts and every operator, against the same maths in `f64`.
#[test]
fn every_operator_matches_reference_maths() {
    let (mean, spread) = (noise(20, 3, 0.5), [0.5f32, 2.0, 1.5, 4.0, 0.8].repeat(4));
    let (w1, b1, w2, b2) = (noise(20 * 18, 5, 0.6), noise(18, 7, 0.3), noise(18 * 3, 9, 0.6), noise(3, 11, 0.3));
    let bytes = model(
        &[
            node("Sub", &["obs", "mean"], "a", &[]),
            node("Div", &["a", "spread"], "b", &[]),
            node("Gemm", &["b", "w1", "b1"], "c", &[("alpha", 0.5), ("beta", 2.0), ("transB", 1.0)]),
            node("Elu", &["c"], "d", &[("alpha", 0.7)]),
            node("Sigmoid", &["d"], "gate", &[]),
            node("Mul", &["gate", "d"], "e", &[]),
            node("MatMul", &["e", "w2"], "f", &[]),
            node("Add", &["b2", "f"], "g", &[]),
            node("Tanh", &["g"], "h", &[]),
            node("Identity", &["h"], "i", &[]),
            node("Sub", &["one", "i"], "act", &[]),
        ],
        &[
            tensor("mean", &[1, 20], &mean),
            tensor("spread", &[20], &spread),
            tensor("w1", &[18, 20], &w1),
            tensor("b1", &[18], &b1),
            tensor("w2", &[18, 3], &w2),
            tensor("b2", &[3], &b2),
            tensor("one", &[], &[1.0]),
        ],
        &[("joint_names", " a,b ")],
    );
    let policy = MlpPolicy::from_onnx(&bytes).unwrap();
    assert_eq!((policy.inputs(), policy.outputs()), (20, 3));
    assert_eq!((policy.metadata("joint_names"), policy.metadata("other")), (Ok("a,b"), Ok("")));
    let mut scratch = Scratch::default();
    for seed in 1..20 {
        let observation = noise(20, seed, 2.0);
        let mut got = [0.0; 3];
        policy.eval(&observation, &mut got, &mut scratch).unwrap();
        let wide = |values: &[f32]| -> Vec<f64> { values.iter().map(|v| f64::from(*v)).collect() };
        let input: Vec<f64> = (0..20).map(|i| f64::from(observation[i] - mean[i]) / f64::from(spread[i])).collect();
        let hidden: Vec<f64> = (0..18)
            .map(|r| {
                let sum: f64 = wide(&w1[r * 20..][..20]).iter().zip(&input).map(|(w, v)| w * v).sum();
                let v = 0.5 * sum + 2.0 * f64::from(b1[r]);
                let elu = if v < 0.0 { 0.7 * v.exp_m1() } else { v };
                elu / (1.0 + (-elu).exp())
            })
            .collect();
        for (c, got) in got.iter().enumerate() {
            let sum: f64 = (0..18).map(|r| hidden[r] * f64::from(w2[r * 3 + c])).sum();
            let want = 1.0 - (sum + f64::from(b2[c])).tanh();
            assert!((f64::from(*got) - want).abs() < 1e-5, "{got} {want}");
        }
    }
}

/// The shipped policies' size, as an ONNX file and as plain weights.
#[test]
fn a_full_size_policy_is_the_same_from_flat_weights() {
    let sizes = [61, 512, 256, 128, 14];
    let (mut nodes, mut tensors, mut flat, mut input) = (Vec::new(), Vec::new(), Vec::new(), String::from("obs"));
    for (i, pair) in sizes.windows(2).enumerate() {
        let (w, b) = (noise(pair[0] * pair[1], i as u32 * 8 + 5, 0.1), noise(pair[1], i as u32 * 8 + 9, 0.1));
        let (made, output) = (format!("h{i}"), if i == 3 { String::from("act") } else { format!("e{i}") });
        nodes.push(node("Gemm", &[&input, &format!("w{i}"), &format!("b{i}")], if i == 3 { "act" } else { &made }, &[("transB", 1.0)]));
        if i < 3 {
            nodes.push(node("Elu", &[&made], &output, &[]));
        }
        tensors.extend([tensor(&format!("w{i}"), &[pair[1], pair[0]], &w), tensor(&format!("b{i}"), &[pair[1]], &b)]);
        flat.extend(floats(&w));
        flat.extend(floats(&b));
        input = output;
    }
    let onnx = model(&nodes, &tensors, &[]);
    // At an odd address: the file may lie anywhere.
    flat.insert(0, 0);
    let policies = [MlpPolicy::from_onnx(&onnx), MlpPolicy::from_flat(&flat[1..], &sizes, Activation::Elu)].map(Result::unwrap);
    let (observation, mut scratch) = (noise(61, 1, 1.0), Scratch::default());
    let [a, b] = policies.map(|policy| {
        let mut action = [0.0; JOINTS];
        policy.eval(&observation, &mut action, &mut scratch).unwrap();
        action
    });
    assert!(a == b && a.iter().any(|v| v.abs() > 1e-3), "{a:?}");
    // As the files have it, after two layers that bring the observation to a common scale.
    let (mean, spread) = (noise(61, 3, 0.5), [0.5f32, 2.0, 1.5, 4.0, 0.8].repeat(13));
    nodes[0] = node("Gemm", &["scaled", "w0", "b0"], "h0", &[("transB", 1.0)]);
    nodes.splice(0..0, [node("Sub", &["obs", "mean"], "centred", &[]), node("Div", &["centred", "spread"], "scaled", &[])]);
    tensors.extend([tensor("mean", &[1, 61], &mean), tensor("spread", &[1, 61], &spread[..61])]);
    let onnx = model(&nodes, &tensors, &[("command_names", "twist")]);
    let policy = MlpPolicy::from_onnx(&onnx).unwrap();
    assert_eq!((nodes.len(), check_policy(&policy)), (9, Ok(())));
    let seen: Vec<f32> = (0..61).map(|i| observation[i] * spread[i] + mean[i]).collect();
    let mut action = [0.0; JOINTS];
    policy.eval(&seen, &mut action, &mut scratch).unwrap();
    assert!(action.iter().zip(&a).all(|(got, want)| (got - want).abs() < 1e-5), "{action:?} {a:?}");
    assert_eq!(MlpPolicy::from_flat(&flat[1..flat.len() - 4], &sizes, Activation::Elu).unwrap_err(), PolicyError::Malformed("too few weights"));
}

#[test]
fn bad_policies_are_refused() {
    let good = echo(0, 1.0, &[0.5; JOINTS]);
    let policy = MlpPolicy::from_onnx(&good).unwrap();
    for cut in 0..good.len() {
        assert!(MlpPolicy::from_onnx(&good[..cut]).is_err(), "cut at {cut}");
    }
    // Damage anywhere may change the policy, but never panics.
    for at in 0..good.len() {
        let mut damaged = good.clone();
        damaged[at] ^= 0xff;
        if let Ok(policy) = MlpPolicy::from_onnx(&damaged) {
            _ = policy.eval(&[0.0; 61], &mut [0.0; JOINTS], &mut Scratch::default());
        }
    }
    let (w, one) = (tensor("w", &[2, 2], &[1.0; 4]), tensor("one", &[], &[1.0]));
    let dense = node("MatMul", &["obs", "w"], "act", &[]);
    let refused = |nodes: &[Vec<u8>], tensors: &[Vec<u8>]| MlpPolicy::from_onnx(&model(nodes, tensors, &[])).unwrap_err();
    assert_eq!(refused(&[node("Softmax", &["obs"], "act", &[])], &[]), PolicyError::Unsupported("operator"));
    assert_eq!(refused(&[dense.clone()], &[]), PolicyError::Missing);
    assert_eq!(refused(&[node("Relu", &["obs"], "act", &[])], &[]), PolicyError::Missing, "nothing tells its width");
    assert_eq!(refused(&[node("Relu", &["other"], "act", &[])], &[]), PolicyError::NotAChain);
    assert_eq!(refused(&[node("MatMul", &["obs", "w"], "x", &[])], &[w.clone()]), PolicyError::NotAChain);
    assert_eq!(refused(&[dense.clone()], &[tensor("w", &[2, 3], &[1.0; 4])]), PolicyError::Shape { expected: 6, got: 4 });
    assert_eq!(refused(&[dense.clone()], &[tensor("w", &[1, 513], &[1.0; 513])]), PolicyError::Shape { expected: MAX_WIDTH, got: 513 });
    assert_eq!(refused(&[dense.clone()], &[tensor("w", &[2, 2], &[1.0, f32::NAN, 1.0, 1.0])]), PolicyError::NotFinite);
    assert_eq!(refused(&[node("Div", &["obs", "w"], "act", &[])], &[tensor("w", &[2], &[1.0, 0.0])]), PolicyError::NotFinite);
    let sigmoid = node("Sigmoid", &["obs"], "s", &[]);
    assert_eq!(refused(&[sigmoid, node("Mul", &["s", "one"], "act", &[])], &[one]), PolicyError::Unsupported("Sigmoid outside a SiLU"));
    let many: Vec<_> = (0..=MAX_LAYERS).map(|i| node("Relu", &[&if i == 0 { "obs".into() } else { format!("{i}") }], &format!("{}", i + 1), &[])).collect();
    assert_eq!(refused(&many, &[]), PolicyError::TooManyLayers);

    // An unknown field whose value takes ten bytes: 64 bits fit, the 65th does not.
    let long = |last: u8| [&[15 << 3][..], &[0xff; 9], &[last], &good].concat();
    assert!(MlpPolicy::from_onnx(&long(1)).is_ok());
    for last in [2, 0x81] {
        assert_eq!(MlpPolicy::from_onnx(&long(last)).unwrap_err(), PolicyError::Malformed("a varint above 64 bits"));
    }

    let (mut out, mut scratch) = ([0.0; JOINTS], Scratch::default());
    let mut observation = [0.0; 61];
    observation[40] = f32::INFINITY;
    assert_eq!(policy.eval(&observation, &mut out, &mut scratch), Err(PolicyError::NotFinite));
    assert_eq!(policy.eval(&[0.0; 60], &mut out, &mut scratch), Err(PolicyError::Shape { expected: 61, got: 60 }));
}

// ---- The wire ----

const REFLEX: FaceReflexState = FaceReflexState {
    phase: ReflexPhase::Tracking, lip_talking: true, hears_speech: false, faces: 2, lip_score: 200,
    face: Some(WireFace { x: 0x8001, y: 0x6002, width: 0x1003, height: 0x2004 }), yaw_mrad: -300, pitch_mrad: 80,
};

fn every_message(pcm: &[[u8; 2]]) -> Vec<Message<'_>> {
    let mut state = RobotState { mode: WireMode::Walk, limp: true, quat_wxyz: [1.0, 0.0, 0.0, 0.0], battery_v: 7.1, missed_ticks: 9, ..Default::default() };
    state.joints_rad = std::array::from_fn(|i| i as f32 * 0.1);
    (state.temps_c[14], state.currents_ma[9]) = (32.0, 240.0);
    state.telemetry.policy_slots[4] = PolicySlotInfo { model: ShortStr::of("ball_kick_left.onnx"), active: true };
    state.telemetry.limited_by = ShortStr::of("deadman");
    state.telemetry.imu_stale = 70_000;
    let mut messages = vec![
        Message::State(state),
        Message::Tof(TofFrame { dist_mm: std::array::from_fn(|i| i as u16 * 60), status: std::array::from_fn(|i| i as u8) }),
        Message::Camera { width: 2, height: 1, rgb: &[1, 2, 3, 4, 5, 6] },
        Message::Mic16k(pcm),
        Message::Refused(kind::DRIVE),
        Message::H264 { width: 640, height: 360, flags: H264_KEY, pts_ms: 0x01020304, annex_b: &[7] },
        Message::Init,
        Message::Enable,
        Message::Relax,
        Message::EStop,
        Message::Drive([0.1, -0.05, 0.6]),
        Message::Head([0.1, 0.2, -0.3, 0.4]),
        Message::BodyPose([-0.01, 0.1, 0.0]),
        Message::Beak(0.5),
        Message::Flashlight([1, 2, 255]),
        Message::Quack,
        Message::Speaker24k(&[]),
        Message::RequestCamera,
        Message::Listen(true),
        Message::Listen(false),
        Message::HushSpeaker,
        Message::RequestH264,
        Message::WakeScan,
    ];
    messages.extend(ReflexPhase::ALL.map(|phase| Message::FaceReflex(FaceReflexState { phase, ..REFLEX })));
    messages.push(Message::FaceReflex(FaceReflexState { face: None, lip_talking: false, ..REFLEX }));
    messages.extend(SkillRequest::ALL.map(Message::Skill));
    messages
}

#[test]
fn every_message_comes_back() {
    let pcm = [[1, 2], [0xff, 0x7f]];
    for message in every_message(&pcm) {
        let mut out = [0xaa; STATE_FRAME];
        let len = message.encode_into(&mut out).unwrap();
        assert_eq!(Message::decode(&out), Ok(Some((message, len))), "what follows is left alone");
        for cut in 0..len {
            assert_eq!(Message::decode(&out[..cut]), Ok(None), "waits for the rest");
            assert_eq!(message.encode_into(&mut [0; STATE_FRAME][..cut]), Err(WireError::BufferTooSmall));
        }
        if len > HEADER && !matches!(message, Message::Mic16k(_)) {
            // One byte less, and announced so.
            out[4..8].copy_from_slice(&((len - HEADER - 1) as u32).to_le_bytes());
            assert_eq!(Message::decode(&out[..len - 1]), Err(WireError::Malformed(message.kind())));
        }
    }
}

/// The payload built field by field, in the order that `link.rs` writes it.
#[test]
fn the_state_frame_is_laid_out_as_the_link_has_it() {
    fn text(text: &str, room: usize) -> Vec<u8> {
        let mut out = vec![text.len() as u8];
        out.extend(text.as_bytes());
        out.resize(room + 1, 0);
        out
    }
    let ramp = |from: f32| -> [f32; SERVOS] { std::array::from_fn(|i| from + i as f32) };
    let mut slots = [PolicySlotInfo::default(); POLICY_SLOTS];
    slots[1] = PolicySlotInfo { model: ShortStr::of("s.onnx"), active: true };
    let state = RobotState {
        mode: WireMode::EmergencyStop, fallen: true, limp: false, picked_up: true, has_speaker: true,
        quat_wxyz: [0.5; 4], gyro_rad_s: [1.0, 2.0, 3.0], position_m: [4.0, 5.0, 6.0],
        joints_rad: ramp(10.0), goals_rad: ramp(30.0), velocities_rad_s: ramp(50.0), currents_ma: ramp(70.0), temps_c: ramp(90.0),
        battery_v: 7.5, cpu_temp_c: 55.0, loop_hz: 50.0, missed_ticks: 0x01020304,
        telemetry: Telemetry {
            policy_mode: ShortStr::of("stand"), policy_model: ShortStr::of("s.onnx"), policy_slots: slots,
            move_requested: [0.1, 0.2, 0.3], move_applied: [0.4, 0.5, 0.6], limited_by: ShortStr::of("fell"), safety_gain: 160,
            battery_pct: 38.0, motor_max_c: 36.0, motor_mean_c: 28.0, camera_fps: 30.0, hottest_motor: ShortStr::of("mouth"),
            cpu_khz: 1_800_000, bus_consec_err: 3, imu_stale: 70_000, impact_guard: std::array::from_fn(|i| i as u8),
        },
    };
    let mut want = vec![b'D', b'K', 2, 0x01];
    want.extend(((STATE_FRAME - 8) as u32).to_le_bytes());
    want.extend([4, 0b10_0101]);
    want.extend(floats(&[0.5, 0.5, 0.5, 0.5, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0]));
    want.extend([10.0, 30.0, 50.0, 70.0, 90.0].iter().flat_map(|from| floats(&ramp(*from))));
    want.extend(floats(&[7.5, 55.0, 50.0]));
    want.extend([4, 3, 2, 1]);
    want.extend([text("stand", 24), text("s.onnx", 32)].concat());
    for slot in 0..7 {
        want.extend(text(if slot == 1 { "s.onnx" } else { "" }, 28));
        want.push(u8::from(slot == 1));
    }
    want.extend(floats(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6]));
    want.extend(text("fell", 40));
    want.extend([160, 0]);
    want.extend(floats(&[38.0, 36.0, 28.0, 30.0]));
    want.extend(text("mouth", 16));
    want.extend(1_800_000u32.to_le_bytes());
    want.extend([3, 0]);
    want.extend(70_000u32.to_le_bytes());
    want.extend(0..15);
    let mut out = [0; STATE_FRAME];
    assert_eq!(Message::State(state).encode_into(&mut out), Ok(STATE_FRAME));
    assert_eq!(out[..], want[..]);

    // Who sends a state without the speaker can add it, and changes nothing else.
    assert_eq!(Message::State(RobotState { has_speaker: false, ..state }).encode_into(&mut out), Ok(STATE_FRAME));
    assert_eq!(out[STATE_FLAGS_OFFSET], 0b101);
    stamp_state_flags(&mut out, FLAG_HAS_SPEAKER);
    assert_eq!(out[..], want[..]);
    assert_eq!(Message::decode(&out), Ok(Some((Message::State(state), STATE_FRAME))));
    stamp_state_flags(&mut out, FLAG_OFFERS_MIC);
    assert_eq!(out[STATE_FLAGS_OFFSET], 0b11_0101);
    assert_eq!(Message::decode(&out), Ok(Some((Message::State(state), STATE_FRAME))));
    let mut drive = [0; 20];
    Message::Drive([1.0; 3]).encode_into(&mut drive).unwrap();
    let before = drive;
    stamp_state_flags(&mut drive, FLAG_HAS_SPEAKER);
    stamp_state_flags(&mut drive[..4], FLAG_HAS_SPEAKER);
    stamp_state_flags(&mut [], FLAG_HAS_SPEAKER);
    assert_eq!(drive, before, "no state");
    let mut hush = [0; HEADER];
    assert_eq!((Message::HushSpeaker.encode_into(&mut hush), hush), (Ok(HEADER), [b'D', b'K', 2, 0x4f, 0, 0, 0, 0]));
    let mut listen = [0; HEADER + 1];
    assert_eq!((Message::Listen(true).encode_into(&mut listen), listen), (Ok(HEADER + 1), [b'D', b'K', 2, 0x4e, 1, 0, 0, 0, 1]));
}

#[test]
fn malformed_frames_are_refused() {
    let frame = |kind: u8, payload: &[u8]| [&[b'D', b'K', 2, kind][..], &(payload.len() as u32).to_le_bytes(), payload].concat();
    assert_eq!(Message::decode(b"X"), Err(WireError::NotDuckLink));
    assert_eq!(Message::decode(b"GET / HTTP/1.1"), Err(WireError::NotDuckLink));
    assert_eq!(Message::decode(&[b'D', b'K', 1, kind::INIT, 0, 0, 0, 0]), Err(WireError::Version(1)));
    assert_eq!(Message::decode(&[b'D', b'K', 2, kind::MIC, 0, 0, 0, 0xff]), Err(WireError::TooLong(0xff00_0000)));
    // An older version's, the bridge's own, and nobody's.
    for unknown in [0x03, 0x07, 0x08, 0x4d, 0x7f] {
        assert_eq!(Message::decode(&frame(unknown, &[1])), Err(WireError::UnknownKind(unknown)));
    }
    for (kind, payload) in [
        (kind::INIT, &[0u8][..]),
        (kind::SKILL, &[6]),
        (kind::MIC, &[1, 2, 3]),
        (kind::LISTEN, &[]),
        (kind::LISTEN, &[2]),
        (kind::LISTEN, &[1, 0]),
        (kind::BEAK, &f32::NAN.to_le_bytes()),
        (kind::BEAK, &1.01f32.to_le_bytes()),
        (kind::DRIVE, &[0; 13]),
        (kind::DRIVE, &floats(&[0.0, f32::INFINITY, 0.0])),
        (kind::CAMERA, &[2, 0, 1, 0, 9, 9, 9, 9, 9]),
        (kind::CAMERA, &[0, 0, 0, 0]),
        // No bytes, half a head, no width, no height, and a request that says more.
        (kind::H264, &[2, 0, 1, 0, 1, 0, 0, 0, 0]),
        (kind::H264, &[2, 0, 1, 0, 1]),
        (kind::H264, &[0, 0, 1, 0, 1, 0, 0, 0, 0, 9]),
        (kind::H264, &[2, 0, 0, 0, 1, 0, 0, 0, 0, 9]),
        (kind::HUSH_SPEAKER, &[1]),
        (kind::REQUEST_H264, &[1]),
        (kind::WAKE_SCAN, &[1]),
        // A phase that there is not, and a byte too many.
        (kind::FACE_REFLEX, &[4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        (kind::FACE_REFLEX, &[0; 17]),
    ] {
        assert_eq!(Message::decode(&frame(kind, payload)), Err(WireError::Malformed(kind)), "{payload:?}");
    }
    let mut state = [0; STATE_FRAME];
    Message::State(RobotState::default()).encode_into(&mut state).unwrap();
    // The policy's mode: longer than its place, and a byte that is no letter.
    let text_at = HEADER + 2 + 88 * 4 + 4;
    for (at, byte) in [(text_at, 25), (text_at + 1, 0xff), (text_at + 3, b'x'), (HEADER, 5)] {
        let mut broken = state;
        broken[at] = byte;
        assert_eq!(Message::decode(&broken), Err(WireError::Malformed(kind::STATE)), "{at}");
    }
    let mut out = [0; STATE_FRAME];
    let h264 = |width, height, annex_b| Message::H264 { width, height, flags: 0, pts_ms: 0, annex_b };
    for message in [Message::Beak(1.5), Message::Drive([f32::NAN; 3]), Message::Camera { width: 2, height: 1, rgb: &[0; 5] }, h264(0, 1, &[1]), h264(1, 0, &[1]), h264(1, 1, &[])] {
        assert_eq!(message.encode_into(&mut out), Err(WireError::Malformed(message.kind())));
    }
}

/// Byte for byte as `link.rs` has it in its own test.
#[test]
fn an_h264_frame_is_laid_out_as_the_link_has_it() {
    let message = Message::H264 { width: 640, height: 360, flags: H264_KEY, pts_ms: 0x01020304, annex_b: &[0, 0, 1, 0x65] };
    let mut out = [0; 32];
    let len = message.encode_into(&mut out).unwrap();
    assert_eq!(out[..len], [b'D', b'K', 2, 0x09, 13, 0, 0, 0, 0x80, 2, 0x68, 1, 1, 4, 3, 2, 1, 0, 0, 1, 0x65]);
    assert_eq!(Message::RequestH264.encode_into(&mut out), Ok(HEADER));
    assert_eq!(out[..HEADER], [b'D', b'K', 2, 0x50, 0, 0, 0, 0]);

    let bytes = vec![1; MAX_PAYLOAD - H264_HEAD + 1];
    let (mut long, h264) = (vec![0; HEADER + MAX_PAYLOAD + 1], |annex_b| Message::H264 { width: 2, height: 2, flags: 0, pts_ms: 0, annex_b });
    assert_eq!(h264(&bytes[..]).encode_into(&mut long), Err(WireError::TooLong(MAX_PAYLOAD + 1)));
    assert_eq!(h264(&bytes[1..]).encode_into(&mut long), Ok(HEADER + MAX_PAYLOAD));
    assert_eq!(Message::decode(&long), Ok(Some((h264(&bytes[1..]), HEADER + MAX_PAYLOAD))));
}

#[test]
fn the_reflex_frames_keep_their_layout() {
    let mut out = [0; HEADER + FACE_REFLEX];
    assert_eq!(Message::FaceReflex(REFLEX).encode_into(&mut out), Ok(out.len()));
    assert_eq!(out, [b'D', b'K', 2, 0x0a, 16, 0, 0, 0, 1, 0b011, 2, 200, 1, 0x80, 2, 0x60, 3, 0x10, 4, 0x20, 0xd4, 0xfe, 80, 0]);
    // A flag of a later version.
    out[HEADER + 1] |= 0x80;
    assert_eq!(Message::decode(&out), Ok(Some((Message::FaceReflex(REFLEX), out.len()))));
    assert_eq!(Message::WakeScan.encode_into(&mut out), Ok(HEADER));
    assert_eq!(out[..HEADER], [b'D', b'K', 2, 0x51, 0, 0, 0, 0]);
}

// ---- A duck on the bench ----

const PING: u8 = 0x01;
const READ: u8 = 0x02;
const WRITE: u8 = 0x03;
const REBOOT: u8 = 0x08;
const SYNC_READ: u8 = 0x82;
const SYNC_WRITE: u8 = 0x83;
const FAST_SYNC_READ: u8 = 0x8a;

/// Test data in the shape of the stock robot. Only 22, 23 and 24 are proven there.
const IDS: [u8; SERVOS] = [20, 21, 22, 23, 24, 30, 31, 32, 33, 34, 10, 11, 12, 13, 14];

fn map() -> ServoMap {
    let mut servos = IDS.map(|id| ServoConfig { id, reversed: false, drive_mode_reversed: false, homing_offset: 0, zero_steps: CENTRE, min_rad: -1.5, max_rad: 1.5, max_rad_s: 8.0 });
    // One of each kind of odd mounting.
    (servos[3].reversed, servos[7].zero_steps) = (true, 2300);
    let beak = &mut servos[Servo::Beak as usize];
    (beak.min_rad, beak.max_rad) = (0.0, 0.6);
    ServoMap::new(servos).unwrap()
}

/// The steps of a start: the checks, then five servos in each.
const START_STEPS: usize = 4;
/// The steps until a servo that was told to restart is expected back.
const REBOOT_STEPS: usize = 20;
/// The most steps between two looks at a servo that does not confirm a stop, once the bus was silent.
const ASK_STEPS: usize = 13;

struct Device {
    table: [u8; 256],
    /// Never answers and never obeys.
    dead: bool,
    alert: bool,
    refuses_goals: bool,
    /// Keeps its torque whatever it is told.
    stuck_on: bool,
    refuses_gains: bool,
    /// Does not answer when its torque is read.
    hides_torque: bool,
    /// Takes its goals without a word, and does not answer when they are read.
    hides_goals: bool,
    /// Does not answer when it is asked for its hardware errors.
    hides_errors: bool,
    /// Instructions that it misses while it restarts.
    restarting: usize,
}

impl Device {
    /// As a status reports it.
    fn alerts(&self) -> bool {
        self.alert || self.table[usize::from(HARDWARE_ERROR)] != 0
    }

    fn set(&mut self, addr: u16, data: &[u8]) {
        self.table[usize::from(addr)..][..data.len()].copy_from_slice(data);
    }

    fn get(&self, addr: u16) -> i32 {
        i32::from_le_bytes(*self.table[usize::from(addr)..].first_chunk().unwrap())
    }

    fn torque(&self) -> bool {
        self.table[usize::from(TORQUE_ENABLE)] == 1
    }
}

/// Servos on a wire that are where they are told to be at once, while they have torque.
struct Line {
    servos: Vec<Device>,
    rx: VecDeque<u8>,
    /// Instructions that went out, by ID.
    sent: Vec<(u8, u8, Vec<u8>)>,
    /// The furthest that any goal was from the one before it, in steps, under torque.
    leap: i32,
    lose_next_reply: bool,
    /// That went over the wire, both ways: 10 us each at 1 Mbaud.
    bytes: usize,
    /// The line's clock, if it has one. Bytes and timeouts move it on.
    clock_us: Option<u64>,
    /// How long each reply is late.
    delay_us: u64,
    /// When each servo was told to push.
    turned_on_us: Vec<u64>,
}

#[derive(Clone)]
struct Wire(Rc<RefCell<Line>>);

fn packet(id: u8, body: &[u8]) -> Vec<u8> {
    assert!(!body.windows(3).any(|w| w == [0xff, 0xff, 0xfd]), "needs stuffing");
    let mut out = vec![0xff, 0xff, 0xfd, 0x00, id];
    out.extend((body.len() as u16 + 2).to_le_bytes());
    out.extend(body);
    out.extend(crc16(0, &out).to_le_bytes());
    out
}

impl Line {
    fn pass(&mut self, us: u64) {
        self.clock_us = self.clock_us.map(|clock_us| clock_us + us);
    }

    fn write(&mut self, id: u8, addr: u16, data: &[u8]) -> Option<u8> {
        let i = IDS.iter().position(|known| *known == id)?;
        let servo = &mut self.servos[i];
        if servo.dead {
            return None;
        }
        if servo.refuses_gains && addr == POSITION_P_GAIN {
            return Some(1);
        }
        if servo.stuck_on && addr == TORQUE_ENABLE {
            return Some(0);
        }
        if addr == GOAL_POSITION {
            if servo.refuses_goals {
                return Some(4);
            }
            let goal = i32::from_le_bytes(data.try_into().unwrap());
            assert!((0..STEPS_PER_TURN).contains(&goal), "servo {id} was sent {goal}");
            if servo.torque() {
                self.leap = self.leap.max((goal - servo.get(GOAL_POSITION)).abs());
                servo.set(PRESENT_POSITION, data);
            }
        }
        servo.set(addr, data);
        Some(0)
    }
}

impl HalfDuplexSerial for Wire {
    type Error = ();

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), ()> {
        let line = &mut *self.0.borrow_mut();
        let mut copy = bytes.to_vec();
        let request = dxl2::packet::decode(&mut copy).unwrap();
        let (id, instruction, p) = (request.id, request.instruction, request.params.to_vec());
        line.sent.push((id, instruction, p.clone()));
        if let (WRITE, [64, 0, 1], Some(clock_us)) = (instruction, &p[..], line.clock_us) {
            line.turned_on_us.push(clock_us);
        }
        for servo in line.servos.iter_mut().filter(|servo| servo.restarting > 0) {
            servo.restarting -= 1;
            servo.dead = servo.restarting > 0;
        }
        let word = |at: usize| u16::from_le_bytes([p[at], p[at + 1]]);
        let mut reply = Vec::new();
        let of = |servos: &Vec<Device>, id: u8, addr: u16, size: u16| -> Option<(u8, Vec<u8>)> {
            let servo = servos.get(IDS.iter().position(|known| *known == id)?).filter(|servo| !servo.dead)?;
            Some((if servo.alerts() { 0x80 } else { 0 }, servo.table[usize::from(addr)..][..usize::from(size)].to_vec()))
        };
        let hides_goals = |servos: &Vec<Device>, id: u8| word(0) == GOAL_POSITION && servos.iter().zip(IDS).any(|(servo, known)| known == id && servo.hides_goals);
        let hides_errors = |servos: &Vec<Device>, id: u8| word(0) == HARDWARE_ERROR && servos.iter().zip(IDS).any(|(servo, known)| known == id && servo.hides_errors);
        let answer = |id: u8, (status, data): (u8, Vec<u8>)| packet(id, &[&[0x55, status][..], &data].concat());
        match instruction {
            PING => reply.extend(of(&line.servos, id, 0, 2).zip(of(&line.servos, id, 6, 1)).map(|((s, a), (_, b))| answer(id, (s, [a, b].concat()))).unwrap_or_default()),
            REBOOT => {
                let servo = &mut line.servos[IDS.iter().position(|known| *known == id).expect("one servo, never all")];
                if !servo.dead {
                    reply.extend(packet(id, &[0x55, 0x80]));
                    servo.set(HARDWARE_ERROR, &[0]);
                    servo.set(TORQUE_ENABLE, &[0]);
                    servo.set(BUS_WATCHDOG, &[0]);
                    (servo.dead, servo.restarting) = (true, 40);
                }
            }
            READ if word(0) == TORQUE_ENABLE && line.servos.iter().zip(IDS).any(|(servo, known)| known == id && servo.hides_torque) => {}
            READ => reply.extend(of(&line.servos, id, word(0), word(2)).map(|data| answer(id, data)).unwrap_or_default()),
            WRITE => reply.extend(line.write(id, word(0), &p[2..]).filter(|_| !hides_goals(&line.servos, id)).map(|status| answer(id, (status, vec![]))).unwrap_or_default()),
            SYNC_READ => p[4..].iter().filter(|&&id| !hides_goals(&line.servos, id) && !hides_errors(&line.servos, id)).for_each(|&id| reply.extend(of(&line.servos, id, word(0), word(2)).map(|data| answer(id, data)).unwrap_or_default())),
            FAST_SYNC_READ => {
                let size = usize::from(word(2));
                reply.extend([0xff, 0xff, 0xfd, 0x00, 0xfe]);
                reply.extend((1 + (p.len() as u16 - 4) * (size as u16 + 4)).to_le_bytes());
                reply.push(0x55);
                for (id, (status, data)) in p[4..].iter().map_while(|&id| Some((id, of(&line.servos, id, word(0), word(2))?))) {
                    reply.extend([status, id]);
                    reply.extend(data);
                    reply.extend(crc16(0, &reply).to_le_bytes());
                }
            }
            SYNC_WRITE => {
                for item in p[4..].chunks_exact(usize::from(word(2)) + 1) {
                    line.write(item[0], word(0), &item[1..]);
                }
            }
            other => panic!("instruction {other:#x} on the bus"),
        }
        line.bytes += bytes.len() + reply.len();
        line.pass((bytes.len() + reply.len()) as u64 * 10 + line.delay_us);
        if !std::mem::take(&mut line.lose_next_reply) {
            line.rx.extend(reply);
        }
        Ok(())
    }

    fn read_byte_timeout(&mut self, timeout_us: u32) -> Result<Option<u8>, ()> {
        let line = &mut *self.0.borrow_mut();
        let byte = line.rx.pop_front();
        if byte.is_none() {
            line.pass(timeout_us.into());
        }
        Ok(byte)
    }

    fn now_us(&self) -> Option<u64> {
        self.0.borrow().clock_us
    }

    fn flush_rx(&mut self) -> Result<(), ()> {
        self.0.borrow_mut().rx.clear();
        Ok(())
    }
}

const LEVEL: Quaternion = Quaternion { w: 1.0, x: 0.0, y: 0.0, z: 0.0 };

/// Pitched nose down by this much.
fn pitched(rad: f32) -> Quaternion {
    let (sine, cosine) = (rad / 2.0).sin_cos();
    Quaternion { w: cosine, x: 0.0, y: sine, z: 0.0 }
}

struct Bench<'a> {
    duck: DuckController<'a, Wire>,
    line: Rc<RefCell<Line>>,
    now_us: u64,
    rotation: Quaternion,
    gyro: [f32; 3],
    feels_g: f32,
    imu_works: bool,
    legs: Option<Legs>,
}

/// What the legs of a duck under a policy do.
#[derive(Clone, Copy)]
struct Legs {
    /// What each foot presses on the floor, N.
    foot_n: f32,
    rad_s: f32,
}

const STANDS: Legs = Legs { foot_n: 4.4, rad_s: 0.0 };
const WALKS: Legs = Legs { foot_n: 4.4, rad_s: 3.0 };
/// The feet hang, and the policy waves them.
const FLAILS: Legs = Legs { foot_n: -0.5, rad_s: 4.0 };

/// How far the hip, knee and ankle of a leg fall behind their goals, in rad, to press so on the floor in the standing
/// pose, by statics: the floor pushes straight up under the ankle.
fn sags(legs: Legs, gain: f32, volts: f32) -> [f32; 3] {
    let (hip, knee) = (STANDING[Servo::LeftHipPitch as usize], -STANDING[Servo::LeftKnee as usize]);
    // How far forward of the joint above it the next one is.
    let thigh = hip.cos() * -0.0358 + hip.sin() * -0.022;
    let shank = (hip + knee).sin() * -0.042;
    let torques = [(thigh + shank) * legs.foot_n, shank * legs.foot_n, 0.0];
    // The knee turns the other way.
    let duties = [torques[0], -torques[1], torques[2]].map(|torque| (torque / 0.52 + legs.rad_s / 10.8) * 5.0 / volts);
    // P gain 128 is one unit of 885 for each of 4096 steps a turn.
    duties.map(|duty| duty * 885.0 * 128.0 / gain * std::f32::consts::TAU / 4096.0)
}

impl<'a> Bench<'a> {
    fn with(config: Config, policy: BusPolicy) -> Self {
        Self::built(map(), config, policy)
    }

    fn built(map: ServoMap, config: Config, policy: BusPolicy) -> Self {
        let servos = map.servos().map(|place| {
            let mut servo = Device { table: [0; 256], dead: false, alert: false, refuses_goals: false, stuck_on: false, refuses_gains: false, hides_torque: false, hides_goals: false, hides_errors: false, restarting: 0 };
            servo.set(MODEL_NUMBER, &MODEL.to_le_bytes());
            servo.set(FIRMWARE, &[46]);
            servo.set(OPERATING_MODE, &[3]);
            servo.set(SECONDARY_ID, &[255]);
            servo.set(MAX_POSITION_LIMIT, &4095u32.to_le_bytes());
            servo.set(SHUTDOWN, &[53]);
            // Pushing, as after a restart of the controller alone.
            servo.set(TORQUE_ENABLE, &[1]);
            servo.set(PRESENT_POSITION, &place.to_steps(0.3).unwrap().to_le_bytes());
            servo.set(PRESENT_VOLTAGE, &50u16.to_le_bytes());
            servo.set(PRESENT_TEMP, &[30]);
            servo
        });
        let line = Rc::new(RefCell::new(Line { servos: servos.into(), rx: VecDeque::new(), sent: vec![], leap: 0, lose_next_reply: false, bytes: 0, clock_us: None, delay_us: 0, turned_on_us: vec![] }));
        let bus = DxlBus::new(Wire(line.clone()), BusConfig { policy, ..BusConfig::default() });
        Self { duck: DuckController::new(bus, map, config).unwrap(), line, now_us: 1_000_000, rotation: LEVEL, gyro: [0.0; 3], feels_g: 1.0, imu_works: true, legs: None }
    }

    fn new(config: Config) -> Self {
        Self::with(config, BusPolicy::SharedBusConservative)
    }

    /// As the robot is: a full pack on servos whose own limit is 7.0 V, so all report their supply.
    fn on_a_pack() -> Self {
        let bench = Self::new(pack());
        bench.volts(74);
        Servo::ALL.into_iter().for_each(|servo| bench.servo(servo, |s| {
            s.set(SHUTDOWN, &[0x34]);
            s.set(HARDWARE_ERROR, &[1]);
        }));
        bench
    }

    fn load(mut self, slot: PolicySlot, bytes: &'a [u8]) -> Self {
        self.duck.load(slot, &format!("{}.onnx", slot.name()), Box::leak(Box::new(MlpPolicy::from_onnx(bytes).unwrap()))).unwrap();
        self
    }

    fn servo(&self, servo: Servo, change: impl FnOnce(&mut Device)) {
        change(&mut self.line.borrow_mut().servos[servo as usize]);
    }

    fn steps(&mut self, count: usize) {
        for _ in 0..count {
            self.now_us += TICK_US;
            let sample = self.imu_works.then_some(ImuSample { rotation: self.rotation, gyro_rad_s: self.gyro, feels_g: self.feels_g, at_us: self.now_us });
            self.duck.tick(self.now_us, sample);
            self.move_legs();
        }
    }

    fn move_legs(&self) {
        let Some(legs) = self.legs.filter(|_| self.slot() != "held") else { return };
        let (goals, volts) = (self.duck.robot_state().goals_rad, self.duck.supply_v());
        for servo in Servo::ALL.into_iter().take(10).filter(|servo| self.line.borrow().servos[*servo as usize].torque()) {
            let (i, place) = (servo as usize, *map().get(servo));
            let side = if i < 5 { 1.0 } else { -1.0 };
            self.servo(servo, |s| {
                let gain = (s.get(POSITION_P_GAIN) & 0xffff) as f32;
                // Hip yaw and roll carry nothing here.
                let sag = if i % 5 < 2 { 0.0 } else { sags(Legs { rad_s: side * legs.rad_s, ..legs }, gain, volts)[i % 5 - 2] };
                s.set(PRESENT_POSITION, &place.to_steps(goals[i] - side * sag).unwrap().to_le_bytes());
                s.set(PRESENT_VELOCITY, &((legs.rad_s / place.to_rad_s(1)).round() as i32).to_le_bytes());
            });
        }
    }

    /// The steps until it is known to be in a hand.
    fn until_picked_up(&mut self, most: usize) -> Option<usize> {
        (1..=most).find(|_| {
            self.steps(1);
            self.duck.robot_state().picked_up
        })
    }

    /// A hand holds it, not quite still.
    fn hang(&mut self, legs: Legs) {
        (self.legs, self.gyro, self.feels_g) = (Some(legs), [0.3, 0.2, 0.0], 1.05);
    }

    /// At rest on its feet.
    fn put_down(&mut self) {
        (self.legs, self.gyro, self.feels_g, self.rotation) = (None, [0.0; 3], 1.0, LEVEL);
        Servo::ALL.into_iter().for_each(|servo| self.servo(servo, |s| s.set(PRESENT_VELOCITY, &[0; 4])));
    }

    fn say(&mut self, message: Message) -> Result<(), Refusal> {
        self.duck.command(self.now_us, &message)
    }

    /// Held in the standing pose, then balancing.
    fn standing(mut self) -> Self {
        self.say(Message::Enable).unwrap();
        self.steps(60);
        assert_eq!((self.duck.mode(), self.duck.fault()), (WireMode::Stand, None), "{:?}", self.duck.hold());
        self
    }

    fn driven(&mut self, count: usize, drive: [f32; 3]) {
        for _ in 0..count {
            self.say(Message::Drive(drive)).unwrap();
            self.steps(1);
        }
    }

    fn volts(&self, tenths: u16) {
        Servo::ALL.into_iter().for_each(|servo| self.servo(servo, |s| s.set(PRESENT_VOLTAGE, &tenths.to_le_bytes())));
    }

    /// Whether any servo was told to push since the last look.
    fn was_turned_on(&self) -> bool {
        std::mem::take(&mut self.line.borrow_mut().sent).iter().any(|sent| sent.1 == WRITE && sent.2 == [64, 0, 1])
    }

    /// Who was told to restart since the last look.
    fn rebooted(&self) -> Vec<u8> {
        std::mem::take(&mut self.line.borrow_mut().sent).iter().filter(|sent| sent.1 == REBOOT).map(|sent| sent.0).collect()
    }

    fn goal(&self, servo: Servo) -> i32 {
        self.line.borrow().servos[servo as usize].get(GOAL_POSITION)
    }

    fn torques(&self) -> usize {
        self.line.borrow().servos.iter().filter(|servo| servo.torque()).count()
    }

    fn applied(&self) -> [f32; 3] {
        self.duck.robot_state().telemetry.move_applied
    }

    fn slot(&self) -> String {
        self.duck.robot_state().telemetry.policy_mode.as_str().into()
    }
}

fn pack() -> Config {
    Config { supply: Supply::Pack2S(AboveRating::accepted_by_operator()), servo_low_v: 6.8, servo_too_low_v: 6.4, servo_too_high_v: 8.4, ..Config::default() }
}

fn still_policy() -> Vec<u8> {
    echo(0, 0.0, &[0.0; JOINTS])
}

// ---- Configuration ----

#[test]
fn servo_maps_are_checked() {
    let good = *map().servos();
    let changed = |servo: Servo, change: fn(&mut ServoConfig)| {
        let mut servos = good;
        change(&mut servos[servo as usize]);
        ServoMap::new(servos).unwrap_err()
    };
    assert_eq!(changed(Servo::LeftKnee, |s| s.id = 30), ConfigError::Id(30));
    assert_eq!(changed(Servo::LeftKnee, |s| s.id = 254), ConfigError::Id(254));
    for change in [
        (|s| s.min_rad = f32::NAN) as fn(&mut ServoConfig),
        |s| (s.min_rad, s.max_rad) = (0.5, 1.0),
        // Beyond the end of the turn.
        |s| s.max_rad = 3.3,
        |s| s.zero_steps = 3600,
        |s| s.max_rad_s = 0.0,
    ] {
        assert_eq!(changed(Servo::LeftAnkle, change), ConfigError::Limits(Servo::LeftAnkle));
    }
    let knee = map().servos()[3];
    assert_eq!((knee.to_steps(0.5), knee.to_steps(f32::NAN)), (Some(CENTRE - 326), None));
    assert!((knee.to_radians(CENTRE - 326) - 0.5).abs() < 1e-3 && knee.to_rad_s(100) < -2.0);
    assert_eq!((knee.limit(9.0, 0.0, 1.0), knee.limit(f32::NAN, 0.0, 1.0), knee.limit(9.0, 1.45, 8.0)), (Some(0.02), None, Some(1.5)));
    for wrong in [Config { bus_watchdog: 0, ..Config::default() }, Config { too_hot_c: 90, ..Config::default() }, Config { servo_low_v: f32::NAN, ..Config::default() }] {
        assert!(Governor::new(wrong).is_err());
    }
    for sag_ticks in [0, 101] {
        assert_eq!(Governor::new(Config { sag_ticks, ..Config::default() }).unwrap_err(), ConfigError::Safety("sag_ticks"));
    }
    // Thresholds for a two-cell battery are none for an XL330.
    for wrong in [Config { servo_too_high_v: 7.4, ..Config::default() }, Config { servo_too_low_v: 3.6, ..Config::default() }] {
        assert_eq!(Governor::new(wrong).unwrap_err(), ConfigError::Safety("servo voltage"));
    }
    let pickup = PickupConfig::default();
    for pickup in [
        PickupConfig { unloaded_n: f32::NAN, ..pickup },
        PickupConfig { swinging_rad_s: 0.0, ..pickup },
        PickupConfig { rest_rad_s: -0.1, ..pickup },
        PickupConfig { ticks: 0, ..pickup },
        PickupConfig { ticks: 101, ..pickup },
        PickupConfig { rest_ticks: 0, ..pickup },
    ] {
        assert_eq!(Governor::new(Config { pickup, ..Config::default() }).unwrap_err(), ConfigError::Safety("pickup"));
    }
    // Unless somebody has measured it and says so. All of the PWM is then allowed, and every other limit stays.
    let pack = pack();
    assert_eq!(pack.goal_pwm, 885);
    assert!(Governor::new(pack).is_ok());
    for (wrong, rule) in [
        (Config { goal_pwm: 886, ..pack }, "goal_pwm"),
        (Config { goal_pwm: 0, ..pack }, "goal_pwm"),
        (Config { servo_too_high_v: 8.5, ..pack }, "servo voltage"),
        (Config { servo_too_low_v: 3.6, ..pack }, "servo voltage"),
        (Config { too_hot_c: 71, ..pack }, "temperature"),
    ] {
        assert_eq!(Governor::new(wrong).unwrap_err(), ConfigError::Safety(rule));
    }
    // A policy may turn a goal by 0.8 rad in a step, within the same limits.
    let near = |got: Option<f32>, want: f32| assert!((got.unwrap() - want).abs() < 1e-6, "{got:?} instead of {want}");
    near(knee.follow(0.5, -0.2), 0.5);
    near(knee.follow(9.0, 0.0), 0.8);
    near(knee.follow(-9.0, -1.0), -1.5);
    assert_eq!((knee.follow(f32::NAN, 0.0), knee.follow(0.0, f32::INFINITY)), (None, None));
    for speed in [-1.0, f32::NAN, f32::INFINITY] {
        assert_eq!(knee.limit(1.0, 0.0, speed), None);
    }
    for (min_rad, max_rad, max_rad_s) in [(1.0, -1.0, 8.0), (f32::NAN, 1.0, 8.0), (-1.0, 1.0, -8.0), (-1.0, 1.0, f32::NAN), (-1.0, 1.0, f32::INFINITY), (-1.0, f32::INFINITY, 8.0), (f32::NEG_INFINITY, 1.0, 8.0)] {
        assert_eq!(ServoConfig { min_rad, max_rad, max_rad_s, ..knee }.limit(0.0, 0.0, 1.0), None);
    }
    // From outside it comes back by steps.
    assert!((knee.limit(0.0, 1.58, 1.2).unwrap() - 1.556).abs() < 1e-6);
}

#[test]
fn policies_for_another_robot_are_refused() {
    let nodes = [node("MatMul", &["obs", "w"], "act", &[])];
    let weights = [tensor("w", &[61, 14], &[0.0; 61 * 14])];
    let names = POLICY_JOINTS.map(Servo::name).join(",");
    let pose = POLICY_JOINTS.map(|joint| format!("{:.3}", STANDING[joint as usize])).join(",");
    let mut bench = Bench::new(Config::default());
    // The files must outlive the duck that runs them.
    let load = |bench: &mut Bench, metadata: &[(&str, &str)]| {
        bench.duck.load(PolicySlot::Walk, "x", Box::leak(Box::new(MlpPolicy::from_onnx(model(&nodes, &weights, metadata).leak()).unwrap())))
    };
    assert_eq!(load(&mut bench, &[("joint_names", &names), ("default_joint_pos", &pose)]), Ok(()));
    assert_eq!(load(&mut bench, &[("joint_names", &names.replace("left", "right"))]), Err(PolicyError::Trained("joints")));
    assert_eq!(load(&mut bench, &[("default_joint_pos", &pose.replace("0.349", "0.5"))]), Err(PolicyError::Trained("standing pose")));
    assert_eq!(load(&mut bench, &[("observation_names", "projected_gravity,base_ang_vel")]), Err(PolicyError::Trained("observations")));
    for commands in ["twist", "twist, head_pose", "twist,head_pose,body_pose"] {
        assert_eq!(load(&mut bench, &[("command_names", commands)]), Ok(()));
    }
    for commands in ["head_pose", "head_pose,twist", "twist,head_pose,body_pose,more", "twist,"] {
        assert_eq!(load(&mut bench, &[("command_names", commands)]), Err(PolicyError::Trained("commands")), "{commands}");
    }
    // The good one must not hide the other, whichever comes first.
    for twice in [[("command_names", "twist"), ("command_names", "head_pose")], [("command_names", ""), ("command_names", "twist")]] {
        assert_eq!(load(&mut bench, &twice), Err(PolicyError::Malformed("metadata given twice")));
    }
    let small = [0; 4 * (2 * 14 + 14)];
    let small = MlpPolicy::from_flat(&small, &[2, 14], Activation::Relu).unwrap();
    assert_eq!(DuckController::new(DxlBus::new(Wire(bench.line.clone()), BusConfig::default()), map(), Config::default()).unwrap().load(PolicySlot::Walk, "x", &small), Err(PolicyError::Shape { expected: 61, got: 2 }));
}

// ---- Torque ----

/// The most that a goal moves in one step on the way to the standing pose.
const HOMING_STEPS: i32 = (1.2 * 0.02 * 4096.0 / std::f32::consts::TAU) as i32 + 1;

#[test]
fn it_starts_limp_and_checks_the_fleet_before_any_torque() {
    for (kind, policy) in [
        (SyncReadKind::Separate, BusPolicy::SharedBusConservative),
        (SyncReadKind::Fast, BusPolicy::VerifiedSyncWriteSafe(SyncWriteAllowed::after_bench_check())),
    ] {
        let shared = policy == BusPolicy::SharedBusConservative;
        let mut bench = Bench::with(Config { read_kind: kind, ..Config::default() }, policy);
        assert_eq!(bench.torques(), SERVOS);
        bench.steps(1);
        assert!(bench.torques() == 0 && bench.duck.is_off() && bench.duck.mode() == WireMode::Limp);
        bench.line.borrow_mut().sent.clear();
        bench.say(Message::Init).unwrap();
        bench.steps(START_STEPS);
        assert_eq!((bench.torques(), bench.duck.fault()), (SERVOS, None));
        {
            let line = bench.line.borrow();
            let is_on = |(_, instruction, p): &&(u8, u8, Vec<u8>)| *instruction == WRITE && p[..] == [64, 0, 1];
            let first_on = line.sent.iter().position(|sent| is_on(&sent)).unwrap();
            for id in IDS {
                let before = |what: &dyn Fn(&(u8, u8, Vec<u8>)) -> bool| line.sent[..first_on].iter().any(|sent| sent.0 == id && what(sent));
                assert!(before(&|sent| sent.1 == PING), "{id} is known");
                assert!(before(&|sent| sent.1 == READ && sent.2 == [10, 0, 3, 0]), "{id}: the goal check read Drive Mode and Secondary ID");
                assert!(before(&|sent| sent.1 == WRITE && sent.2[..2] == [116, 0]), "{id} holds where it is");
                // Its watchdog runs only from right before its torque.
                let own: Vec<_> = line.sent.iter().filter(|sent| sent.0 == id && sent.1 == WRITE).collect();
                let on = own.iter().position(|sent| is_on(sent)).unwrap();
                assert_eq!((&own[on - 2].2[..2], &own[on - 1].2[..]), (&[116, 0][..], &[98, 0, 5][..]), "{id}");
            }
        }
        bench.steps(60);
        assert_eq!(bench.duck.mode(), WireMode::Idle);
        let state = bench.duck.robot_state();
        for (joint, pose) in STANDING.iter().enumerate() {
            assert!((state.joints_rad[joint] - pose).abs() < 2e-3, "{joint}: {} {pose}", state.joints_rad[joint]);
        }
        let line = bench.line.borrow();
        // 1.2 rad/s, for the beak too.
        assert!(line.leap <= HOMING_STEPS, "{}", line.leap);
        assert_eq!(line.sent.iter().any(|sent| sent.1 == SYNC_WRITE), !shared);
        assert!(line.sent.iter().all(|sent| sent.0 != 0xfe || matches!(sent.1, SYNC_READ | FAST_SYNC_READ | SYNC_WRITE)), "no other broadcast");
    }
}

#[test]
fn a_fleet_that_is_not_as_described_gets_no_torque() {
    let knee = Servo::RightKnee;
    let cases: [(fn(&mut Device), Fault); 18] = [
        (|s| s.set(MODEL_NUMBER, &[1]), Fault::WrongServo(knee, "model")),
        (|s| s.set(DRIVE_MODE, &[1]), Fault::WrongServo(knee, "direction in Drive Mode")),
        (|s| s.set(OPERATING_MODE, &[4]), Fault::WrongServo(knee, "Operating Mode")),
        (|s| s.set(HOMING_OFFSET, &[9]), Fault::WrongServo(knee, "Homing Offset")),
        (|s| s.set(MAX_POSITION_LIMIT, &3000u32.to_le_bytes()), Fault::WrongServo(knee, "position limits")),
        (|s| s.set(MIN_POSITION_LIMIT, &1500u32.to_le_bytes()), Fault::WrongServo(knee, "position limits")),
        (|s| s.set(MIN_POSITION_LIMIT, &(-1i32).to_le_bytes()), Fault::WrongServo(knee, "position limits")),
        (|s| s.set(MAX_POSITION_LIMIT, &4096u32.to_le_bytes()), Fault::WrongServo(knee, "position limits")),
        (|s| s.set(SHUTDOWN, &[53 & !4]), Fault::WrongServo(knee, "Shutdown")),
        (|s| s.set(60, &[1]), Fault::WrongServo(knee, "torque on at power-up")),
        (|s| s.set(RETURN_DELAY, &[250]), Fault::WrongServo(knee, "Return Delay Time")),
        (|s| s.set(DRIVE_MODE, &[8]), Fault::NotAdmitted(DxlError::TorqueOnByGoalEnabled)),
        (|s| s.set(SECONDARY_ID, &[22]), Fault::NotAdmitted(DxlError::SecondaryIdActive(33))),
        (|s| s.set(PRESENT_POSITION, &100u32.to_le_bytes()), Fault::OutOfRange(knee)),
        (|s| s.set(PRESENT_TEMP, &[68]), Fault::TooHot(knee)),
        (|s| s.set(PRESENT_VOLTAGE, &61u16.to_le_bytes()), Fault::TooHighVoltage(knee)),
        (|s| s.alert = true, Fault::ServoAlert(knee)),
        (|s| s.refuses_goals = true, Fault::NotStarted(knee, DxlError::Device { code: dxl2::StatusCode::OutOfRange, alert: false })),
    ];
    for (change, fault) in cases {
        let mut bench = Bench::new(Config::default());
        bench.steps(1);
        bench.servo(knee, change);
        bench.line.borrow_mut().sent.clear();
        bench.say(Message::Init).unwrap();
        bench.steps(3);
        if matches!(fault, Fault::ServoAlert(_)) {
            // A restart did not help.
            bench.steps(REBOOT_STEPS);
        }
        assert_eq!((bench.duck.fault(), bench.duck.mode(), bench.torques()), (Some(fault), WireMode::Limp, 0));
        assert!(!bench.line.borrow().sent.iter().any(|sent| sent.1 == WRITE && sent.2 == [64, 0, 1]), "{fault:?}: no servo was turned on");
    }
    // One that is not there at all, as three were on the real robot.
    let mut bench = Bench::new(Config::default());
    bench.servo(Servo::LeftKnee, |s| s.dead = true);
    bench.say(Message::Init).unwrap();
    bench.steps(5);
    assert_eq!((bench.duck.fault(), bench.duck.is_off(), bench.duck.mode()), (Some(Fault::NotOff(Servo::LeftKnee)), false, WireMode::EmergencyStop));
    assert_eq!(bench.duck.robot_state().telemetry.limited_by.as_str(), "not_off: left_knee");
}

#[test]
fn an_emergency_stop_acts_at_once_and_only_init_ends_it() {
    let policy = still_policy();
    let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy).standing();
    bench.driven(20, [0.3, 0.0, 0.0]);
    assert_eq!((bench.duck.mode(), bench.torques()), (WireMode::Walk, SERVOS));
    bench.say(Message::EStop).unwrap();
    assert_eq!((bench.torques(), bench.duck.mode(), bench.duck.fault()), (0, WireMode::EmergencyStop, Some(Fault::EStop)), "without a step");
    // Confirmed just now, more of them cost the bus nothing. After the next step they ask again.
    bench.line.borrow_mut().sent.clear();
    (0..3).for_each(|_| bench.say(Message::EStop).unwrap());
    assert!(bench.line.borrow().sent.is_empty());
    bench.steps(1);
    bench.line.borrow_mut().sent.clear();
    bench.say(Message::EStop).unwrap();
    assert_eq!(bench.line.borrow().sent.len(), 2 * SERVOS);
    for (message, answer) in [
        (Message::Enable, Err(Refusal::Stopped)),
        (Message::Drive([0.1, 0.0, 0.0]), Err(Refusal::Stopped)),
        (Message::Skill(SkillRequest::StandUp), Err(Refusal::Stopped)),
        (Message::Relax, Ok(())),
        (Message::Beak(1.0), Err(Refusal::Stopped)),
        (Message::Quack, Err(Refusal::NotMotion)),
    ] {
        assert_eq!(bench.say(message), answer, "{message:?}");
        bench.steps(5);
        assert_eq!((bench.torques(), bench.duck.mode()), (0, WireMode::EmergencyStop), "{message:?}");
    }
    bench.say(Message::Init).unwrap();
    bench.steps(60);
    assert_eq!((bench.duck.mode(), bench.duck.fault(), bench.torques()), (WireMode::Idle, None, SERVOS));
    bench.say(Message::Relax).unwrap();
    assert_eq!((bench.duck.mode(), bench.torques()), (WireMode::Limp, 0));
    // A release never asks again what is confirmed.
    bench.steps(1);
    bench.line.borrow_mut().sent.clear();
    bench.say(Message::Relax).unwrap();
    assert!(bench.line.borrow().sent.is_empty());
}

#[test]
fn a_stop_that_is_not_confirmed_is_sent_again_and_not_told_as_done() {
    let mut bench = Bench::new(Config::default());
    bench.say(Message::Init).unwrap();
    bench.steps(5);
    bench.servo(Servo::HeadYaw, |s| s.stuck_on = true);
    bench.say(Message::EStop).unwrap();
    let mut silent = vec![0];
    for _ in 0..60 {
        let state = bench.duck.robot_state();
        assert_eq!((bench.duck.is_off(), state.mode, state.limp), (false, WireMode::EmergencyStop, false));
        assert_eq!((bench.duck.fault(), state.telemetry.limited_by.as_str()), (Some(Fault::EStop), "not_off: head_yaw"));
        bench.line.borrow_mut().sent.clear();
        bench.steps(1);
        let line = bench.line.borrow();
        if line.sent.is_empty() {
            *silent.last_mut().unwrap() += 1;
        } else {
            // Before the silence is over only the stop and its read-backs. Never anything that turns on.
            let is_stop = |sent: &(u8, u8, Vec<u8>)| sent.2[..2] == [64, 0] && (sent.1 == READ || sent.2[2..] == [0]);
            assert!(line.sent.iter().all(|sent| is_stop(sent) || (silent.len() > 3 && matches!(sent.1, READ | SYNC_READ))), "{:?}", line.sent);
            silent.push(0);
        }
    }
    // Twice more at once, then with the servo's watchdog of five in between, and from then on it reads.
    assert_eq!((&silent[..4], silent[4..].iter().sum::<i32>()), (&[0, 0, 7, 0][..], 0));
    assert_eq!(bench.say(Message::Enable), Err(Refusal::Stopped));
    bench.servo(Servo::HeadYaw, |s| s.stuck_on = false);
    // The start waits for the next try, after which it comes.
    bench.say(Message::Init).unwrap();
    let waited = (0..ASK_STEPS).position(|_| {
        bench.steps(1);
        bench.duck.is_off()
    });
    assert!(waited.is_some());
    assert_eq!((bench.torques(), bench.duck.mode()), (0, WireMode::EmergencyStop));
    bench.steps(START_STEPS);
    assert_eq!((bench.torques(), bench.duck.mode(), bench.duck.fault()), (SERVOS, WireMode::Idle, None));
}

#[test]
fn a_stop_after_a_step_that_confirmed_one_asks_every_servo_again() {
    let mut bench = Bench::new(Config::default());
    bench.say(Message::Init).unwrap();
    bench.steps(5);
    bench.servo(Servo::HeadYaw, |s| s.stuck_on = true);
    bench.say(Message::EStop).unwrap();
    assert!(!bench.duck.is_off());
    bench.servo(Servo::HeadYaw, |s| s.stuck_on = false);
    bench.steps(1);
    assert!(bench.duck.is_off(), "the step's own try");
    // One pushes again before the next stop, whose answer must not be the step's.
    bench.servo(Servo::HeadYaw, |s| (s.stuck_on, s.table[usize::from(TORQUE_ENABLE)]) = (true, 1));
    bench.line.borrow_mut().sent.clear();
    bench.say(Message::EStop).unwrap();
    assert!(bench.line.borrow().sent[..SERVOS].iter().all(|sent| sent.1 == WRITE && sent.2 == [64, 0, 0]));
    assert!(!bench.duck.is_off());
}

/// Steps that catch up come faster than every 20 ms, but the servo's watchdog runs by the clock.
#[test]
fn a_stop_stays_silent_for_long_enough_by_the_clock_too() {
    for (pace_us, blocked_us) in [(TICK_US, 0), (1_000, 0), (1_000, 300_000), (7_000, 90_000), (3 * TICK_US, 0)] {
        let mut bench = Bench::new(Config::default());
        bench.say(Message::Init).unwrap();
        bench.steps(5);
        bench.servo(Servo::HeadYaw, |s| s.stuck_on = true);
        bench.say(Message::EStop).unwrap();
        bench.steps(2);
        let mut is_over = false;
        // A try blocks for so long, and only then its silence begins.
        let quiet_from = bench.now_us + blocked_us;
        bench.now_us += blocked_us;
        let mut steps = 0;
        while !is_over {
            bench.line.borrow_mut().sent.clear();
            bench.now_us += pace_us;
            steps += 1;
            bench.duck.tick(bench.now_us, None);
            if !bench.line.borrow().sent.is_empty() {
                assert!(bench.now_us - quiet_from >= 7 * TICK_US && steps >= 7, "{pace_us} {blocked_us}: {}", bench.now_us - quiet_from);
                assert!(bench.now_us - quiet_from <= 7 * TICK_US + 7 * pace_us, "and it does come");
                is_over = true;
            }
        }
    }
    // A clock that is set back does not put the next try off for good.
    let mut bench = Bench::new(Config::default());
    bench.say(Message::Init).unwrap();
    bench.steps(5);
    bench.servo(Servo::HeadYaw, |s| s.stuck_on = true);
    bench.say(Message::EStop).unwrap();
    bench.steps(4);
    bench.now_us -= 500_000;
    bench.line.borrow_mut().sent.clear();
    bench.steps(9);
    assert!(!bench.line.borrow().sent.is_empty());
}

/// Whatever an operator hammers on, a deaf servo's watchdog gets its silence.
#[test]
fn no_command_breaks_the_silence_of_a_stop() {
    for messages in [&[Message::EStop][..], &[Message::Relax], &[Message::Init], &[Message::Init, Message::Relax, Message::EStop]] {
        let mut bench = Bench::new(Config::default());
        bench.say(Message::Init).unwrap();
        bench.steps(5);
        bench.servo(Servo::HeadYaw, |s| s.stuck_on = true);
        bench.say(Message::Relax).unwrap();
        bench.line.borrow_mut().sent.clear();
        let mut silent = vec![0];
        for _ in 0..60 {
            for message in messages {
                bench.say(*message).unwrap();
            }
            bench.steps(1);
            assert_eq!((bench.duck.is_off(), bench.duck.mode()), (false, WireMode::EmergencyStop));
            if bench.line.borrow().sent.is_empty() {
                *silent.last_mut().unwrap() += 1;
            } else {
                assert!(!bench.was_turned_on());
                silent.push(0);
            }
        }
        assert_eq!((&silent[..4], silent[4..].iter().sum::<i32>()), (&[0, 0, 7, 0][..], 0), "{messages:?}");
        if messages.contains(&Message::EStop) {
            assert_eq!(bench.duck.fault(), Some(Fault::EStop));
        }
        assert_eq!(bench.say(Message::Enable), Err(if messages.contains(&Message::EStop) { Refusal::Stopped } else { Refusal::NoPolicy }));
    }
    // The first stop of all does not wait for a step.
    let mut bench = Bench::new(Config::default());
    bench.say(Message::EStop).unwrap();
    assert_eq!((bench.torques(), bench.duck.mode()), (0, WireMode::EmergencyStop));
}

#[test]
fn a_failed_init_leaves_the_stop_latched() {
    let policy = still_policy();
    let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy).standing();
    bench.say(Message::Head([0.1, 0.2, 0.3, 0.4])).unwrap();
    bench.say(Message::Beak(1.0)).unwrap();
    bench.driven(20, [0.3, 0.0, 0.0]);
    bench.say(Message::EStop).unwrap();
    assert_eq!(bench.applied(), [0.0; 3]);
    bench.servo(Servo::RightKnee, |s| s.alert = true);
    bench.say(Message::Init).unwrap();
    assert_eq!((bench.say(Message::Enable), bench.duck.fault()), (Err(Refusal::Stopped), Some(Fault::EStop)), "not before it has succeeded");
    // Nor is anything noted for afterwards.
    for message in [Message::Head([0.1; 4]), Message::BodyPose([0.01, 0.1, 0.1]), Message::Beak(1.0)] {
        assert_eq!(bench.say(message), Err(Refusal::Stopped));
    }
    bench.steps(3 + REBOOT_STEPS);
    assert_eq!((bench.duck.fault(), bench.duck.mode()), (Some(Fault::ServoAlert(Servo::RightKnee)), WireMode::EmergencyStop));
    assert_eq!(bench.say(Message::Enable), Err(Refusal::Stopped));
    bench.servo(Servo::RightKnee, |s| s.alert = false);
    bench.say(Message::Init).unwrap();
    bench.steps(80);
    let goals = bench.duck.robot_state().goals_rad;
    assert_eq!((bench.duck.mode(), bench.duck.fault()), (WireMode::Idle, None));
    // The head and the beak have forgotten what they were told before the stop.
    assert!(goals.iter().zip(STANDING.iter().chain(&[0.0])).all(|(goal, pose)| (goal - pose).abs() < 1e-3), "{goals:?}");
}

#[test]
fn a_limp_servo_that_turns_itself_on_is_stopped() {
    let mut bench = Bench::new(Config::default());
    bench.steps(20);
    bench.servo(Servo::LeftKnee, |s| s.set(TORQUE_ENABLE, &[1]));
    bench.steps(SERVOS);
    assert_eq!((bench.torques(), bench.duck.fault(), bench.duck.mode()), (0, Some(Fault::NotOff(Servo::LeftKnee)), WireMode::EmergencyStop));
    assert_eq!(Bench::new(Config::default()).say(Message::Beak(1.0)), Err(Refusal::MustStand), "nothing holds it yet");
    // One that was away is looked at in the step in which it is back.
    bench.say(Message::Init).unwrap();
    bench.steps(5);
    bench.say(Message::Relax).unwrap();
    bench.servo(Servo::HeadRoll, |s| s.dead = true);
    bench.steps(5);
    bench.servo(Servo::HeadRoll, |s| (s.dead, s.table[usize::from(TORQUE_ENABLE)]) = (false, 1));
    bench.steps(1);
    assert_eq!((bench.torques(), bench.duck.fault()), (0, Some(Fault::NotOff(Servo::HeadRoll))));
}

#[test]
fn a_limp_servo_that_hides_its_torque_is_not_called_off() {
    for (stop, mode) in [(Message::Relax, WireMode::Limp), (Message::EStop, WireMode::EmergencyStop)] {
        let mut bench = Bench::new(Config::default());
        bench.say(Message::Init).unwrap();
        bench.steps(5);
        bench.say(stop).unwrap();
        bench.steps(20);
        assert_eq!(bench.duck.mode(), mode);
        bench.servo(Servo::LeftKnee, |s| (s.hides_torque, s.table[usize::from(TORQUE_ENABLE)]) = (true, 1));
        bench.steps(SERVOS + 5);
        let state = bench.duck.robot_state();
        assert_eq!((bench.duck.is_off(), state.mode, state.telemetry.limited_by.as_str()), (false, WireMode::EmergencyStop, "not_off: left_knee"));
        assert_eq!(bench.torques(), 0, "and it was told to stop again");
        bench.servo(Servo::LeftKnee, |s| s.hides_torque = false);
        bench.steps(ASK_STEPS);
        assert_eq!((bench.duck.is_off(), bench.duck.mode()), (true, mode));
    }
}

/// As the robot's left ankle did while it lay on its side: its cable is out, and the other fourteen answer.
#[test]
fn an_unplugged_servo_freezes_nothing_and_is_taken_back_without_a_restart() {
    let (policy, ankle) = (still_policy(), Servo::LeftAnkle);
    let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy).standing();
    bench.servo(ankle, |s| s.dead = true);
    bench.steps(5);
    assert_eq!((bench.duck.fault(), bench.duck.is_off()), (Some(Fault::ServoLost(ankle)), false));
    let told = |bench: &Bench| {
        let state = bench.duck.robot_state();
        assert_eq!((state.mode, state.limp, state.telemetry.limited_by.as_str(), state.telemetry.policy_mode.as_str()), (WireMode::EmergencyStop, false, "not_off: left_ankle", "stopping"));
    };
    while bench.duck.bus_reader().is_none() {
        told(&bench);
        bench.steps(1);
    }
    // The others and the IMU are live again.
    let (silent, mut asked) = (bench.duck.readings()[ankle as usize].silent, 0);
    for step in 0..100 {
        bench.servo(Servo::RightKnee, |s| s.set(PRESENT_CURRENT, &(step as u16).to_le_bytes()));
        bench.line.borrow_mut().sent.clear();
        bench.line.borrow_mut().clock_us = Some(bench.now_us);
        // The IMU's turn costs about as much as this.
        bench.duck.bus_reader().unwrap().read(IDS[0], PRESENT_POSITION, &mut [0; 4]).unwrap();
        bench.steps(1);
        let took_us = bench.line.borrow().clock_us.unwrap() - (bench.now_us - TICK_US);
        assert!(took_us < TICK_US, "a step took {took_us} us");
        told(&bench);
        let readings = bench.duck.readings();
        assert_eq!((readings[Servo::RightKnee as usize].current_ma, readings[ankle as usize].silent), (step as f32, silent + step + 1));
        let line = bench.line.borrow();
        let writes: Vec<_> = line.sent.iter().filter(|sent| !matches!(sent.1, READ | SYNC_READ)).collect();
        assert!(writes.iter().all(|sent| (sent.0, sent.1, &sent.2[..]) == (IDS[ankle as usize], WRITE, &[64, 0, 0][..])), "nobody else is written to: {writes:?}");
        asked += writes.len();
    }
    assert!((100 / ASK_STEPS..=100 / ASK_STEPS + 1).contains(&asked), "{asked}");
    // Nothing starts without it.
    for message in [Message::Init, Message::Relax, Message::Init] {
        bench.say(message).unwrap();
        bench.steps(ASK_STEPS + 1);
        assert!(!bench.was_turned_on() && !bench.duck.wants_torque());
        told(&bench);
    }
    assert_eq!(bench.duck.fault(), Some(Fault::NotOff(ankle)));
    // Its cable is back, and it kept its torque.
    bench.servo(ankle, |s| s.dead = false);
    assert_eq!(bench.torques(), 1);
    bench.steps(1);
    assert_eq!((bench.torques(), bench.duck.is_off(), bench.duck.mode()), (0, true, WireMode::EmergencyStop));
    bench.say(Message::Init).unwrap();
    bench.steps(60);
    assert_eq!((bench.duck.mode(), bench.duck.fault(), bench.torques()), (WireMode::Idle, None, SERVOS));
    bench.say(Message::Enable).unwrap();
    bench.steps(5);
    assert_eq!(bench.duck.mode(), WireMode::Stand);
}

/// All of them, as when the servos' supply comes back after the processor's.
#[test]
fn a_whole_fleet_that_was_away_is_taken_back() {
    let mut bench = Bench::new(Config::default());
    Servo::ALL.into_iter().for_each(|servo| bench.servo(servo, |s| s.dead = true));
    bench.steps(50);
    assert_eq!((bench.duck.is_off(), bench.duck.mode(), bench.torques()), (false, WireMode::EmergencyStop, SERVOS));
    Servo::ALL.into_iter().for_each(|servo| bench.servo(servo, |s| s.dead = false));
    bench.steps(3);
    assert_eq!((bench.duck.is_off(), bench.duck.mode(), bench.torques()), (true, WireMode::Limp, 0));
}

/// The processor runs from USB with the battery out. An `Init` from then must not act once it is in.
#[test]
fn an_init_without_any_servo_is_refused_and_starts_nothing_later() {
    let mut bench = Bench::new(Config::default());
    Servo::ALL.into_iter().for_each(|servo| bench.servo(servo, |s| s.dead = true));
    while bench.duck.bus_reader().is_none() {
        bench.steps(1);
    }
    bench.line.borrow_mut().sent.clear();
    bench.say(Message::Init).unwrap();
    assert!(bench.duck.wants_torque());
    // Each servo costs a step, as none answers.
    bench.steps(ASK_STEPS + SERVOS);
    assert_eq!((bench.duck.wants_torque(), bench.duck.fault()), (false, Some(Fault::NotOff(Servo::LeftHipYaw))));
    let asked: Vec<u8> = bench.line.borrow().sent.iter().filter(|sent| sent.1 == WRITE && sent.2 == [64, 0, 0]).map(|sent| sent.0).collect();
    assert!(IDS.iter().all(|id| asked.contains(id)), "{asked:?}");
    Servo::ALL.into_iter().for_each(|servo| bench.servo(servo, |s| s.dead = false));
    bench.steps(60);
    assert_eq!((bench.duck.mode(), bench.torques(), bench.was_turned_on()), (WireMode::Limp, 0, false));
}

/// What a servo once confirmed may not hold for as long as another is away.
#[test]
fn a_servo_that_turns_itself_on_while_another_is_away_is_stopped_with_all() {
    let (away, on) = (Servo::LeftAnkle, Servo::HeadRoll);
    for message in [Message::EStop, Message::Relax] {
        let mut bench = Bench::new(Config::default());
        bench.say(Message::Init).unwrap();
        bench.steps(5);
        bench.servo(away, |s| s.dead = true);
        bench.say(message).unwrap();
        bench.steps(30);
        assert!(bench.duck.bus_reader().is_some());
        bench.servo(on, |s| s.set(TORQUE_ENABLE, &[1]));
        bench.line.borrow_mut().sent.clear();
        let seen = (0..SERVOS).position(|_| {
            bench.steps(1);
            bench.line.borrow().servos[on as usize].table[usize::from(TORQUE_ENABLE)] == 0
        });
        assert!(seen.is_some());
        let told: Vec<u8> = bench.line.borrow().sent.iter().filter(|sent| sent.1 == WRITE && sent.2 == [64, 0, 0]).map(|sent| sent.0).collect();
        assert!(IDS.iter().all(|id| told.contains(id)), "{told:?}");
        // The silence starts over for the one that is away.
        assert!(bench.duck.bus_reader().is_none() && !bench.duck.is_off());
        bench.servo(away, |s| s.dead = false);
        bench.steps(1);
        assert_eq!((bench.duck.is_off(), bench.torques()), (true, 0));
    }
}

/// An overload turns a servo's torque off until it restarts.
#[test]
fn an_init_restarts_a_servo_that_shut_itself_down() {
    let (policy, ankle, id) = (still_policy(), Servo::LeftAnkle, IDS[Servo::LeftAnkle as usize]);
    let shut_down = |bits: u8| {
        let mut bench = Bench::on_a_pack().load(PolicySlot::Walk, &policy).standing();
        bench.servo(ankle, |s| (s.table[usize::from(HARDWARE_ERROR)], s.table[usize::from(TORQUE_ENABLE)]) = (bits, 0));
        bench.steps(2);
        assert_eq!((bench.duck.fault(), bench.duck.is_off(), bench.torques()), (Some(Fault::ServoAlert(ankle)), true, 0), "it counts as off");
        bench.rebooted();
        bench
    };
    for bits in [0x20, 0x10, 0x08, 0x02, 0x21] {
        let mut bench = shut_down(bits);
        bench.steps(50);
        assert!(bench.rebooted().is_empty(), "nobody asked for it");
        bench.say(Message::Init).unwrap();
        bench.steps(1);
        assert_eq!(bench.rebooted(), [id], "it alone");
        for _ in 1..REBOOT_STEPS {
            // Asked for again meanwhile, it is not restarted twice.
            bench.say(Message::Init).unwrap();
            bench.steps(1);
            assert_eq!((bench.torques(), bench.duck.is_off(), bench.duck.mode()), (0, true, WireMode::EmergencyStop));
            assert!(bench.line.borrow().sent.iter().all(|sent| matches!(sent.1, READ | SYNC_READ)), "the wait only reads");
        }
        bench.steps(START_STEPS);
        assert_eq!((bench.duck.fault(), bench.torques(), bench.rebooted().len()), (None, SERVOS, 0), "{bits:#x}");
        // The pack's own error comes back at once, and stops nothing.
        bench.steps(60);
        assert_eq!((bench.duck.mode(), bench.duck.fault()), (WireMode::Idle, None));
    }

    // While it is still hot or has too high a supply it would only do it again, and nobody is restarted.
    // Nor while that holds for one that reports nothing: they share the supply.
    let quiet = Servo::HeadRoll;
    for (addr, value, fault) in [(PRESENT_TEMP, 61, Fault::TooHot as fn(Servo) -> Fault), (PRESENT_VOLTAGE, 85, Fault::TooHighVoltage)] {
        for (bits, servo) in [(0x04, ankle), (0x20, ankle), (0x20, quiet)] {
            let mut bench = shut_down(bits);
            bench.servo(Servo::LeftHipYaw, |s| s.set(HARDWARE_ERROR, &[0x20]));
            bench.servo(servo, |s| s.set(addr, &[value]));
            bench.say(Message::Init).unwrap();
            bench.steps(REBOOT_STEPS + START_STEPS);
            assert_eq!((bench.duck.fault(), bench.rebooted().len(), bench.torques()), (Some(fault(servo)), 0, 0), "{bits:#x}");
        }
    }
    // With nobody to restart, a warm servo is no reason not to start.
    let mut bench = Bench::on_a_pack();
    bench.servo(quiet, |s| s.set(PRESENT_TEMP, &[61]));
    bench.steps(1);
    bench.say(Message::Init).unwrap();
    bench.steps(START_STEPS);
    assert_eq!((bench.duck.fault(), bench.torques()), (None, SERVOS));
    // Whoever's turn it is, the step that restarts a servo does not wait for its torque.
    for lead in 0..SERVOS {
        let mut bench = shut_down(0x20);
        bench.steps(lead);
        bench.rebooted();
        bench.say(Message::Init).unwrap();
        bench.steps(1);
        let line = bench.line.borrow();
        let told = line.sent.iter().position(|sent| sent.1 == REBOOT).unwrap();
        assert!(line.sent[told + 1..].iter().all(|sent| sent.0 != id), "{lead}");
    }
    // A stop or a release ends the wait, and the start with it.
    for message in [Message::EStop, Message::Relax] {
        let mut bench = shut_down(0x20);
        bench.say(Message::Init).unwrap();
        bench.steps(3);
        bench.say(message).unwrap();
        bench.steps(60);
        assert_eq!((bench.torques(), bench.was_turned_on(), bench.duck.mode(), bench.duck.is_off()), (0, false, WireMode::EmergencyStop, true), "{message:?}");
    }
    // One that comes back with torque is stopped, and nothing starts.
    let mut bench = shut_down(0x20);
    bench.say(Message::Init).unwrap();
    bench.steps(1);
    bench.servo(ankle, |s| s.set(TORQUE_ENABLE, &[1]));
    bench.steps(REBOOT_STEPS + START_STEPS);
    assert_eq!((bench.duck.fault(), bench.torques(), bench.was_turned_on()), (Some(Fault::ServoAlert(ankle)), 0, false));
    // Neither `Enable` nor a wish to get up restarts a servo.
    let mut bench = Bench::on_a_pack().load(PolicySlot::Walk, &policy);
    bench.servo(ankle, |s| s.set(HARDWARE_ERROR, &[0x20]));
    bench.steps(1);
    bench.say(Message::Enable).unwrap();
    bench.steps(5);
    assert_eq!((bench.duck.fault(), bench.rebooted().len()), (Some(Fault::ServoAlert(ankle)), 0));
}

/// A beak that comes and goes must not take the others' turns.
#[test]
fn no_servo_hides_behind_one_that_flaps() {
    let flap = |bench: &mut Bench| {
        for step in 0..SERVOS + 15 {
            bench.servo(Servo::Beak, |s| s.dead = step % 3 != 2);
            bench.steps(1);
        }
    };
    let (hidden, dropped) = (Servo::LeftHipYaw, Servo::HeadRoll);
    let cases: [(Servo, fn(&mut Device), Fault); 2] =
        [(hidden, |s| s.hides_torque = true, Fault::ServoLost(hidden)), (dropped, |s| s.set(TORQUE_ENABLE, &[0]), Fault::ServoDropped(dropped))];
    for (servo, change, fault) in cases {
        for lead in 0..SERVOS {
            let mut bench = Bench::new(Config::default());
            bench.say(Message::Init).unwrap();
            bench.steps(5 + lead);
            bench.servo(servo, change);
            flap(&mut bench);
            assert_eq!(bench.duck.fault(), Some(fault), "{lead}");
        }
    }
    let mut limp = Bench::new(Config::default());
    limp.steps(3);
    limp.servo(hidden, |s| s.hides_torque = true);
    flap(&mut limp);
    assert_eq!((limp.duck.is_off(), limp.duck.mode()), (false, WireMode::EmergencyStop));
}

/// Past the end of the turn no goal names the joint's place, and the nearest is a jump away.
#[test]
fn a_joint_that_no_goal_can_name_gets_no_torque() {
    for (zero_steps, homing_offset, limits, present, fault) in [
        (0, 0, [0.0, 1.0], -60, Some(Fault::OutOfRange(Servo::LeftHipYaw))),
        (0, 0, [0.0, 1.0], -1, Some(Fault::OutOfRange(Servo::LeftHipYaw))),
        (4095, 0, [-1.0, 0.0], 4155, Some(Fault::OutOfRange(Servo::LeftHipYaw))),
        (60, 0, [0.0, 1.0], 0, None),
        // Its shaft is at -60, and would be at 4036 once it has torque.
        (100, 100, [0.0, 1.0], 40, Some(Fault::OutOfRange(Servo::LeftHipYaw))),
        (100, 100, [0.0, 1.0], 99, Some(Fault::OutOfRange(Servo::LeftHipYaw))),
        (100, 100, [0.0, 1.0], 100, None),
        // At 4096, and would be at 0.
        (3995, -100, [-1.0, 0.0], 3996, Some(Fault::OutOfRange(Servo::LeftHipYaw))),
        (3995, -100, [-1.0, 0.0], 3995, None),
    ] {
        let mut servos = *map().servos();
        let place = &mut servos[Servo::LeftHipYaw as usize];
        (place.zero_steps, place.homing_offset, [place.min_rad, place.max_rad]) = (zero_steps, homing_offset, limits);
        let mut bench = Bench::built(ServoMap::new(servos).unwrap(), Config::default(), BusPolicy::SharedBusConservative);
        bench.servo(Servo::LeftHipYaw, |s| {
            s.set(PRESENT_POSITION, &i32::to_le_bytes(present));
            s.set(HOMING_OFFSET, &i32::to_le_bytes(homing_offset));
        });
        bench.steps(1);
        bench.say(Message::Init).unwrap();
        bench.steps(START_STEPS);
        assert_eq!((bench.duck.fault(), bench.torques()), (fault, if fault.is_some() { 0 } else { SERVOS }), "{present}");
        assert_eq!((bench.was_turned_on(), bench.line.borrow().leap), (fault.is_none(), 0));
    }
}

#[test]
fn the_beak_comes_home_as_slowly_as_the_joints() {
    let policy = still_policy();
    let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy);
    let places = map();
    for (joint, pose) in Servo::ALL.into_iter().zip(STANDING) {
        bench.servo(joint, |s| s.set(PRESENT_POSITION, &places.get(joint).to_steps(pose).unwrap().to_le_bytes()));
    }
    bench.steps(1);
    bench.say(Message::Enable).unwrap();
    bench.steps(START_STEPS);
    let mut last = bench.goal(Servo::Beak);
    // 0.3 rad at 1.2 rad/s, and no command makes it longer.
    for step in 0..12 {
        bench.say(Message::Beak(1.0)).unwrap();
        bench.steps(1);
        let goal = bench.goal(Servo::Beak);
        assert_eq!((bench.slot().as_str(), goal < last), ("held", true), "{step}");
        last = goal;
    }
    assert!(bench.line.borrow().leap <= HOMING_STEPS, "{}", bench.line.borrow().leap);
    bench.steps(2);
    assert_eq!(bench.slot(), "walk");
}

#[test]
fn torque_comes_on_without_a_jump() {
    let mut bench = Bench::new(Config::default());
    // A little outside its limits.
    let outside = map().get(Servo::RightAnkle).to_steps(1.58).unwrap();
    bench.servo(Servo::RightAnkle, |s| s.set(PRESENT_POSITION, &outside.to_le_bytes()));
    bench.steps(1);
    bench.say(Message::Init).unwrap();
    bench.steps(START_STEPS);
    let at = |bench: &Bench| bench.line.borrow().servos[Servo::RightAnkle as usize].get(PRESENT_POSITION);
    assert_eq!((bench.torques(), at(&bench), bench.line.borrow().leap), (SERVOS, outside, 0));
    bench.steps(5);
    assert!(at(&bench) < outside && bench.line.borrow().leap <= HOMING_STEPS, "{}", bench.line.borrow().leap);
}

#[test]
fn a_sync_written_goal_counts_once_it_is_read_back() {
    let bench = || Bench::with(Config::default(), BusPolicy::VerifiedSyncWriteSafe(SyncWriteAllowed::after_bench_check()));
    let ankle = Servo::RightAnkle as usize;
    let mut refused = bench();
    refused.say(Message::Init).unwrap();
    refused.steps(START_STEPS + 3);
    let before = refused.duck.robot_state().goals_rad;
    refused.servo(Servo::RightAnkle, |s| s.refuses_goals = true);
    refused.steps(4);
    let after = refused.duck.robot_state().goals_rad;
    assert!(after[ankle] == before[ankle] && after[0] != before[0], "it waits for the one that does not follow");
    refused.steps(1);
    assert_eq!((refused.duck.fault(), refused.torques()), (Some(Fault::GoalRefused(Servo::RightAnkle, DxlError::UnexpectedReply)), 0));
    // One that takes them again in time goes on from where it was.
    let mut late = bench();
    late.say(Message::Init).unwrap();
    late.steps(START_STEPS + 3);
    late.servo(Servo::RightAnkle, |s| s.refuses_goals = true);
    late.steps(4);
    late.servo(Servo::RightAnkle, |s| s.refuses_goals = false);
    late.steps(60);
    assert_eq!((late.duck.fault(), late.torques()), (None, SERVOS));
    assert!(late.line.borrow().leap <= HOMING_STEPS);
}

#[test]
fn no_servo_gets_a_goal_after_one_that_was_refused_for_good() {
    for refuses in [0, 7, SERVOS - 1] {
        let mut bench = Bench::new(Config::default());
        bench.say(Message::Init).unwrap();
        bench.steps(START_STEPS + 3);
        bench.servo(Servo::ALL[refuses], |s| s.refuses_goals = true);
        bench.line.borrow_mut().sent.clear();
        bench.steps(1);
        let told: Vec<u8> = bench.line.borrow().sent.iter().filter(|sent| sent.1 == WRITE && sent.2[..2] == [116, 0]).map(|sent| sent.0).collect();
        assert_eq!(told, IDS[..=refuses]);
        let refused = Fault::GoalRefused(Servo::ALL[refuses], DxlError::Device { code: dxl2::StatusCode::OutOfRange, alert: false });
        assert_eq!((bench.duck.fault(), bench.torques()), (Some(refused), 0));
    }
}

const WRITE_MODES: fn() -> [BusPolicy; 2] = || [BusPolicy::SharedBusConservative, BusPolicy::VerifiedSyncWriteSafe(SyncWriteAllowed::after_bench_check())];

/// How a goal fails to be confirmed: only its answer is lost, or the goal itself.
const LOSSES: [fn(&mut Device, bool); 2] = [|s, on| s.hides_goals = on, |s, on| s.dead = on];

/// Holding, with the beak at 0.3 rad.
fn beak_held(policy: BusPolicy) -> Bench<'static> {
    let mut bench = Bench::with(Config::default(), policy);
    bench.say(Message::Init).unwrap();
    bench.steps(60);
    bench.say(Message::Beak(0.5)).unwrap();
    bench.steps(30);
    assert_eq!((bench.duck.mode(), Some(bench.goal(Servo::Beak))), (WireMode::Idle, map().get(Servo::Beak).to_steps(0.3)));
    bench
}

/// A servo whose answer is lost may have the last goal or the one before. 8 rad/s are 104.3 steps.
#[test]
fn a_goal_after_one_that_is_not_confirmed_starts_from_what_the_servo_has() {
    for policy in WRITE_MODES() {
        for (lose, lasted, steps) in LOSSES.into_iter().zip([0.46, 0.3]).flat_map(|(lose, lasted)| [(lose, lasted, 1), (lose, lasted, 4)]) {
            let mut bench = beak_held(policy);
            let beak = *map().get(Servo::Beak);
            bench.servo(Servo::Beak, |s| lose(s, true));
            bench.say(Message::Beak(1.0)).unwrap();
            bench.steps(1);
            bench.say(Message::Beak(0.0)).unwrap();
            bench.steps(steps - 1);
            assert_eq!(Some(bench.goal(Servo::Beak)), beak.to_steps(lasted));
            bench.servo(Servo::Beak, |s| lose(s, false));
            bench.steps(1);
            let back = beak.to_steps(lasted).unwrap() - bench.goal(Servo::Beak);
            assert!((104..=105).contains(&back), "a step back from there: {back}");
            bench.steps(30);
            assert_eq!((Some(bench.goal(Servo::Beak)), bench.duck.fault()), (beak.to_steps(0.0), None));
            assert!(bench.line.borrow().leap <= 105, "{}", bench.line.borrow().leap);
        }
        let mut bench = Bench::with(Config::default(), policy);
        bench.say(Message::Init).unwrap();
        bench.steps(60);
        bench.servo(Servo::Beak, |s| s.hides_goals = true);
        bench.steps(4);
        assert_eq!(bench.duck.fault(), None);
        bench.steps(1);
        assert_eq!((bench.duck.fault(), bench.torques()), (Some(Fault::GoalRefused(Servo::Beak, DxlError::Timeout)), 0));
    }
}

/// The way home is slower than the beak, so what went out before it must not go out again.
#[test]
fn a_lost_goal_does_not_come_back_on_the_way_home() {
    for policy in WRITE_MODES() {
        for lose in LOSSES {
            for steps in 1..4 {
                let mut bench = beak_held(policy);
                bench.servo(Servo::Beak, |s| lose(s, true));
                bench.say(Message::Beak(1.0)).unwrap();
                bench.steps(1);
                bench.say(Message::Init).unwrap();
                bench.steps(steps);
                let held = bench.goal(Servo::Beak);
                bench.servo(Servo::Beak, |s| lose(s, false));
                bench.line.borrow_mut().leap = 0;
                bench.steps(1);
                assert!((1..=HOMING_STEPS).contains(&(held - bench.goal(Servo::Beak))), "on from {held} to {}", bench.goal(Servo::Beak));
                bench.steps(40);
                assert!(bench.line.borrow().leap <= HOMING_STEPS, "{}", bench.line.borrow().leap);
                assert_eq!((Some(bench.goal(Servo::Beak)), bench.duck.fault()), (map().get(Servo::Beak).to_steps(0.0), None));
            }
        }
        // It is not home while a goal that leads away from there may have arrived.
        let mut bench = beak_held(policy);
        bench.say(Message::Beak(0.0)).unwrap();
        bench.steps(30);
        bench.servo(Servo::Beak, |s| s.hides_goals = true);
        bench.say(Message::Beak(1.0)).unwrap();
        bench.steps(1);
        bench.say(Message::Init).unwrap();
        bench.steps(2);
        bench.servo(Servo::Beak, |s| s.hides_goals = false);
        bench.line.borrow_mut().leap = 0;
        for _ in 0..40 {
            _ = bench.say(Message::Beak(0.0));
            bench.steps(1);
        }
        assert!((1..=HOMING_STEPS).contains(&bench.line.borrow().leap), "{}", bench.line.borrow().leap);
    }
}

/// Four steps without an answer, then one that brings the telemetry but not the goal's.
#[test]
fn a_servo_that_flaps_does_not_put_off_the_fault_of_its_goal() {
    for policy in WRITE_MODES() {
        let mut bench = beak_held(policy);
        bench.servo(Servo::Beak, |s| (s.hides_goals, s.dead) = (true, true));
        bench.steps(4);
        assert_eq!(bench.duck.fault(), None);
        bench.servo(Servo::Beak, |s| s.dead = false);
        bench.steps(1);
        assert_eq!((bench.duck.fault(), bench.torques()), (Some(Fault::GoalRefused(Servo::Beak, DxlError::Timeout)), 0));
    }
}

/// The others' good supply must not hide one servo's, nor the past the present.
#[test]
fn the_weakest_servos_supply_decides_at_once() {
    let policy = still_policy();
    let bench = || Bench::new(Config::default()).load(PolicySlot::Walk, &policy).load(PolicySlot::KickLeft, &policy).standing();
    let mut one = bench();
    one.driven(20, [0.3, 0.0, 0.0]);
    one.servo(Servo::RightKnee, |s| s.set(PRESENT_VOLTAGE, &41u16.to_le_bytes()));
    one.steps(1);
    assert_eq!((one.duck.hold(), one.duck.fault()), (Hold::LowSupply, None));
    assert_eq!(one.say(Message::Skill(SkillRequest::KickLeft)), Err(Refusal::Held(Hold::LowSupply)));
    one.steps(23);
    assert_eq!((one.duck.fault(), one.duck.supply_v() > 4.9), (None, true));
    one.steps(1);
    assert_eq!((one.duck.fault(), one.torques()), (Some(Fault::TooLowVoltage), 0));

    let mut all = bench();
    all.say(Message::Skill(SkillRequest::KickLeft)).unwrap();
    all.steps(5);
    assert_eq!(all.slot(), "kick_left");
    all.volts(44);
    all.steps(1);
    assert_eq!((all.slot().as_str(), all.duck.hold(), all.duck.fault()), ("walk", Hold::LowSupply, None));

    let mut start = Bench::new(Config::default());
    start.servo(Servo::Beak, |s| s.set(PRESENT_VOLTAGE, &41u16.to_le_bytes()));
    start.say(Message::Init).unwrap();
    start.steps(3);
    assert_eq!((start.duck.fault(), start.was_turned_on()), (Some(Fault::TooLowVoltage), false));
}

/// The first groups load the rail. What a running duck rides out must not bring the next one on.
#[test]
fn every_group_of_a_start_needs_a_sound_rail_and_every_reading() {
    let weak = |b: &Bench, tenths: u16| b.servo(Servo::Beak, |s| s.set(PRESENT_VOLTAGE, &tenths.to_le_bytes()));
    let cases: [(&dyn Fn(&Bench), Fault); 5] = [
        (&|b| weak(b, 41), Fault::TooLowVoltage),
        (&|b| weak(b, 0), Fault::TooLowVoltage),
        (&|b| weak(b, 61), Fault::TooHighVoltage(Servo::Beak)),
        (&|b| b.servo(Servo::Beak, |s| s.dead = true), Fault::ServoLost(Servo::Beak)),
        (&|b| b.line.borrow_mut().lose_next_reply = true, Fault::ServoLost(Servo::ALL[0])),
    ];
    for groups in 0..3 {
        for (harm, fault) in cases {
            let mut bench = Bench::new(Config::default());
            bench.steps(2);
            bench.say(Message::Init).unwrap();
            bench.steps(1 + groups);
            assert_eq!((bench.torques(), bench.duck.fault()), (5 * groups, None));
            bench.was_turned_on();
            harm(&bench);
            bench.steps(1);
            assert_eq!((bench.duck.fault(), bench.was_turned_on(), bench.torques()), (Some(fault), false, 0), "after {groups}");
            bench.steps(5);
            assert!(!bench.was_turned_on() && !bench.duck.wants_torque(), "after {groups}: {fault:?}");
        }
    }
}

/// A 5 V bus is what the servos are made for; a two-cell battery on it is not.
#[test]
fn the_servo_bus_must_be_within_its_rating() {
    let policy = still_policy();
    let start = |tenths: u16| {
        let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy);
        bench.volts(tenths);
        bench.say(Message::Enable).unwrap();
        bench.steps(60);
        bench
    };
    for tenths in [45, 50, 60] {
        let mut bench = start(tenths);
        bench.driven(10, [0.3, 0.0, 0.0]);
        assert_eq!((bench.duck.mode(), bench.duck.fault(), bench.duck.hold()), (WireMode::Walk, None, Hold::None), "{tenths}");
        assert!((bench.duck.supply_v() - f32::from(tenths) / 10.0).abs() < 1e-3);
    }
    for tenths in [42, 44] {
        let mut bench = start(tenths);
        bench.driven(10, [0.3, 0.0, 0.0]);
        assert_eq!((bench.duck.mode(), bench.duck.fault(), bench.duck.hold()), (WireMode::Stand, None, Hold::LowSupply), "{tenths}");
    }
    for (tenths, fault) in [(41, Fault::TooLowVoltage), (61, Fault::TooHighVoltage(Servo::LeftHipYaw)), (74, Fault::TooHighVoltage(Servo::LeftHipYaw))] {
        let bench = start(tenths);
        assert_eq!((bench.duck.fault(), bench.torques()), (Some(fault), 0), "{tenths}");
    }
}

/// On a pack the servos always report their supply, and that must hide nothing else.
#[test]
fn on_a_pack_the_supply_error_alone_stops_nothing() {
    let (policy, ankle) = (still_policy(), Servo::LeftAnkle);
    let error = |bench: &Bench, bits: u8| bench.servo(ankle, |s| s.set(HARDWARE_ERROR, &[bits]));
    let walking = || {
        let mut bench = Bench::on_a_pack().load(PolicySlot::Walk, &policy).standing();
        bench.driven(20, [0.3, 0.0, 0.0]);
        assert_eq!((bench.duck.mode(), bench.duck.fault(), bench.torques()), (WireMode::Walk, None, SERVOS));
        bench
    };
    for bits in [0x04, 0x10, 0x20, 0x05, 0x21, 0x80] {
        let mut bench = walking();
        error(&bench, bits);
        bench.steps(1);
        assert_eq!((bench.duck.fault(), bench.torques()), (Some(Fault::ServoAlert(ankle)), 0), "{bits:#x}");
        // Nor does it start with one that a restart does not clear, and a servo that recovers is no reason to
        // keep it down.
        bench.was_turned_on();
        bench.say(Message::Init).unwrap();
        bench.steps(1);
        error(&bench, bits);
        bench.steps(2 + REBOOT_STEPS);
        assert_eq!((bench.duck.fault(), bench.rebooted()), (Some(Fault::ServoAlert(ankle)), vec![IDS[ankle as usize]]), "{bits:#x}");
        assert!(!bench.duck.wants_torque() && bench.torques() == 0);
        error(&bench, 1);
        bench.say(Message::Init).unwrap();
        bench.steps(5);
        assert_eq!((bench.duck.fault(), bench.torques()), (None, SERVOS), "{bits:#x}");
    }
    // A servo that does not say what its error is gets as long as one that is silent.
    let mut bench = walking();
    for _ in 0..3 {
        bench.servo(ankle, |s| s.hides_errors = true);
        bench.steps(4);
        assert_eq!(bench.duck.fault(), None);
        bench.servo(ankle, |s| s.hides_errors = false);
        bench.steps(1);
    }
    bench.servo(ankle, |s| s.hides_errors = true);
    bench.steps(5);
    assert_eq!((bench.duck.fault(), bench.torques()), (Some(Fault::ServoAlert(ankle)), 0));
    let mut bench = Bench::on_a_pack();
    bench.servo(ankle, |s| s.hides_errors = true);
    bench.say(Message::Init).unwrap();
    bench.steps(5);
    assert!(bench.duck.fault().is_some() && !bench.was_turned_on());

    // The servo's own shutdown has to cover everything else, and the supply too where it is rated.
    for (shutdown, config, fits) in [(0x34, pack(), true), (0x35, pack(), true), (0x30, pack(), false), (0x14, pack(), false), (0x34, Config::default(), false)] {
        let mut bench = Bench::new(config);
        bench.volts(if config.supply == Supply::Rated { 50 } else { 74 });
        bench.servo(ankle, |s| s.set(SHUTDOWN, &[shutdown]));
        bench.say(Message::Init).unwrap();
        bench.steps(6);
        assert_eq!(bench.duck.fault(), (!fits).then_some(Fault::WrongServo(ankle, "Shutdown")), "{shutdown:#x}");
    }
    // On a rated rail the supply error is a fault like the others.
    let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy).standing();
    error(&bench, 1);
    bench.steps(1);
    assert_eq!((bench.duck.fault(), bench.torques()), (Some(Fault::ServoAlert(ankle)), 0));
}

/// 0.9 of the action at 7.4 V, as the stock robot has it, and more on a weaker pack.
#[test]
fn a_pack_scales_actions_for_its_own_voltage() {
    let policy = echo(0, 0.0, &[0.1; JOINTS]);
    for (tenths, scale) in [(74, 0.9), (82, 0.9 * 7.4 / 8.2), (69, 0.9 * 7.4 / 6.9)] {
        let bench = Bench::on_a_pack().load(PolicySlot::Walk, &policy);
        bench.volts(tenths);
        let mut bench = bench.standing();
        bench.steps(30);
        let moved = bench.duck.robot_state().goals_rad[0] - STANDING[0];
        assert!((moved - 0.1 * scale).abs() < 1e-3, "{tenths}: {moved}");
    }
}

#[test]
fn every_fault_stops_a_walking_duck() {
    let policy = still_policy();
    let ankle = Servo::LeftAnkle;
    type Break = fn(&mut Bench);
    // What breaks, the fault, and the most steps until the stop.
    let cases: [(Break, Fault, usize); 11] = [
        (|b| b.servo(Servo::LeftAnkle, |s| s.dead = true), Fault::ServoLost(ankle), 5),
        (|b| b.servo(Servo::LeftAnkle, |s| s.alert = true), Fault::ServoAlert(ankle), 1),
        (|b| b.servo(Servo::LeftAnkle, |s| s.set(TORQUE_ENABLE, &[0])), Fault::ServoDropped(ankle), SERVOS),
        (|b| b.servo(Servo::LeftAnkle, |s| s.set(BUS_WATCHDOG, &[0xff])), Fault::WatchdogTripped(ankle), SERVOS),
        (|b| b.servo(Servo::LeftAnkle, |s| s.set(PRESENT_TEMP, &[70])), Fault::TooHot(ankle), 1),
        (|b| b.servo(Servo::LeftAnkle, |s| s.set(PRESENT_VOLTAGE, &61u16.to_le_bytes())), Fault::TooHighVoltage(ankle), 1),
        (|b| b.volts(41), Fault::TooLowVoltage, 25),
        (|b| b.servo(Servo::LeftAnkle, |s| s.hides_torque = true), Fault::ServoLost(ankle), SERVOS + 5),
        (|b| b.servo(Servo::LeftAnkle, |s| s.refuses_goals = true), Fault::GoalRefused(ankle, DxlError::Device { code: dxl2::StatusCode::OutOfRange, alert: false }), 1),
        (|b| b.imu_works = false, Fault::ImuLost, 3),
        (|b| b.gyro = [f32::NAN; 3], Fault::ImuLost, 3),
    ];
    for (breaks, fault, most) in cases {
        let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy).standing();
        bench.driven(20, [0.3, 0.0, 0.0]);
        breaks(&mut bench);
        bench.steps(most - 1);
        if most < SERVOS || fault == Fault::TooLowVoltage {
            assert_eq!(bench.duck.fault(), None, "{fault:?} comes in step {most}");
        }
        bench.steps(1);
        let dead = usize::from(bench.line.borrow().servos.iter().any(|servo| servo.dead));
        assert_eq!((bench.duck.fault(), bench.duck.mode()), (Some(fault), WireMode::EmergencyStop));
        assert_eq!(bench.duck.is_off(), !matches!(fault, Fault::ServoLost(_)));
        // The dead one cannot hear it: its own watchdog has to let it go.
        assert_eq!(bench.torques(), dead, "{fault:?}");
    }
}

#[test]
fn a_lost_reply_is_no_fault() {
    let policy = still_policy();
    for kind in [SyncReadKind::Separate, SyncReadKind::Fast] {
        let mut bench = Bench::new(Config { read_kind: kind, ..Config::default() }).load(PolicySlot::Walk, &policy).standing();
        for _ in 0..20 {
            bench.line.borrow_mut().lose_next_reply = true;
            bench.steps(1);
            assert_eq!(bench.duck.robot_state().telemetry.bus_consec_err, 1);
            bench.steps(1);
        }
        assert_eq!((bench.duck.mode(), bench.duck.robot_state().telemetry.bus_consec_err), (WireMode::Stand, 0));
    }
}

// ---- Policies on the duck ----

#[test]
fn the_policy_sees_the_observation_it_was_trained_on() {
    // Values that differ by place, and what each part of the observation must then hold.
    let rad = |joint: Servo| STANDING[joint as usize];
    let seen = |first: usize, prepare: fn(&mut Bench)| -> [f32; JOINTS] {
        let policy = echo(first, 0.1, &[0.0; JOINTS]);
        // Joints that turn without a load are in a hand, but not here.
        let pickup = PickupConfig { unloaded_n: -100.0, ..PickupConfig::default() };
        let mut bench = Bench::new(Config { pickup, ..Config::default() }).load(PolicySlot::Walk, &policy).standing();
        prepare(&mut bench);
        // Long enough for the smoothed targets to arrive, and before a drive command runs out.
        bench.steps(20);
        assert_eq!(bench.duck.fault(), None);
        let goals = bench.duck.robot_state().goals_rad;
        // Undo what is done to an action: a tenth of the observation, at 0.9 of its size and 5 V.
        POLICY_JOINTS.map(|joint| (goals[joint as usize] - rad(joint)) / 0.09)
    };
    let near = |got: &[f32], want: &[f32]| assert!(got.iter().zip(want).all(|(a, b)| (a - b).abs() < 0.02), "{got:?} {want:?}");
    let tilted: fn(&mut Bench) = |b| (b.rotation, b.gyro) = (pitched(0.2), [0.3, -0.2, 0.1]);
    near(&seen(observation::GYRO, tilted)[..6], &[0.3, -0.2, 0.1, 0.2f32.sin(), 0.0, -0.2f32.cos()]);
    let got = seen(observation::COMMAND, |b| {
        b.say(Message::Head([0.1, 0.2, -0.3, 0.4])).unwrap();
        b.say(Message::BodyPose([0.02, 0.1, -0.15])).unwrap();
    });
    near(&got[..13], &[0.0, 0.0, 0.0, 0.1, 0.2, -0.3, 0.4, 0.0, 0.0, 0.02, 0.1, -0.15, 0.0]);
    near(&seen(observation::COMMAND, |b| b.driven(20, [0.4, -0.2, 0.8]))[..3], &[0.4, -0.2, 0.8]);
    // The joints' velocities, one for each place, by the policies' order.
    let got = seen(observation::VELOCITY, |b| POLICY_JOINTS.iter().enumerate().for_each(|(i, joint)| b.servo(*joint, |s| s.set(PRESENT_VELOCITY, &(10 * i as i32).to_le_bytes()))));
    let want: [f32; JOINTS] = std::array::from_fn(|i| 0.23981 * i as f32 * if POLICY_JOINTS[i] == Servo::LeftKnee { -1.0 } else { 1.0 });
    near(&got, &want);
}

#[test]
fn wild_actions_stay_within_limits_and_broken_ones_stop_it() {
    let wild = echo(0, 0.0, &std::array::from_fn(|i| if i % 2 == 0 { 1e30 } else { -1e30 }));
    let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &wild).standing();
    bench.steps(50);
    let state = bench.duck.robot_state();
    assert!(state.goals_rad[..JOINTS].iter().all(|goal| (goal.abs() - 1.5).abs() < 1e-3), "{:?}", state.goals_rad);
    assert!((500..=522).contains(&bench.line.borrow().leap), "0.8 rad are 521.5 steps");
    assert_eq!(bench.duck.fault(), None);

    // Finite weights whose sum is not.
    let broken = echo(observation::GRAVITY, 3e38, &[-3e38; JOINTS]);
    let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &broken);
    bench.say(Message::Enable).unwrap();
    bench.steps(60);
    assert_eq!((bench.duck.fault(), bench.torques()), (Some(Fault::Policy(PolicyError::NotFinite)), 0));
}

/// The joints' own 8 rad/s would stretch this step over five, while the policy believes that it is done.
#[test]
fn a_policy_gets_the_goal_that_it_was_trained_to_expect() {
    let (still, kick) = (still_policy(), echo(0, 0.0, &[0.5; JOINTS]));
    let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &still).load(PolicySlot::KickLeft, &kick).standing();
    bench.say(Message::Skill(SkillRequest::KickLeft)).unwrap();
    for left in [0.3, 0.09] {
        bench.steps(1);
        for (i, (goal, pose)) in bench.duck.robot_state().goals_rad.into_iter().zip(STANDING).enumerate() {
            let left = if i >= Servo::NeckPitch as usize { if left == 0.3 { 0.5 } else { 0.25 } } else { left };
            assert!((goal - pose - 0.5 * (1.0 - left)).abs() < 1e-5, "{i}: {goal}");
        }
    }
}

#[test]
fn without_a_driver_it_slows_down_and_stands() {
    let (walk, stand) = (still_policy(), still_policy());
    let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &walk).load(PolicySlot::Stand, &stand).standing();
    assert_eq!(bench.slot(), "stand");
    bench.driven(1, [9.0, 0.0, 0.0]);
    assert!((bench.applied()[0] - 0.03).abs() < 1e-6, "it speeds up by degrees");
    bench.driven(30, [9.0, 0.0, 0.0]);
    assert_eq!((bench.applied()[0], bench.slot().as_str(), bench.duck.mode()), (0.5, "walk", WireMode::Walk), "and no further than allowed");
    bench.steps(24);
    assert_eq!((bench.applied()[0], bench.duck.hold()), (0.5, Hold::None), "500 ms are not over");
    let mut last = 0.5;
    for _ in 0..17 {
        bench.steps(1);
        let speed = bench.applied()[0];
        assert!((last - speed - 0.03).abs() < 1e-5 || speed == 0.0, "{last} {speed}");
        last = speed;
    }
    assert_eq!((last, bench.duck.mode(), bench.slot().as_str(), bench.duck.hold()), (0.0, WireMode::Stand, "stand", Hold::Deadman));
    assert_eq!((bench.torques(), bench.duck.fault()), (SERVOS, None), "it stands, stiff");
    bench.driven(2, [0.1, 0.0, 0.0]);
    assert_eq!(bench.duck.mode(), WireMode::Walk);

    // Warm servos: it stops walking and does no tricks, but stands on.
    bench.servo(Servo::LeftKnee, |s| s.set(PRESENT_TEMP, &[61]));
    bench.driven(10, [0.1, 0.0, 0.0]);
    assert_eq!((bench.duck.mode(), bench.duck.hold()), (WireMode::Stand, Hold::Hot));
    bench.servo(Servo::LeftKnee, |s| s.set(PRESENT_TEMP, &[30]));

    // The clock's end and a clock that was set back do not make an old command new.
    bench.driven(10, [0.1, 0.0, 0.0]);
    bench.duck.command(u64::MAX, &Message::Drive([0.1, 0.0, 0.0])).unwrap();
    bench.steps(1);
    assert_eq!(bench.duck.hold(), Hold::Deadman);
    bench.duck.tick(u64::MAX, None);
}

#[test]
fn an_imu_sample_must_be_newer_than_the_last() {
    let policy = still_policy();
    let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy).standing();
    let sample = |at_us| Some(ImuSample { rotation: LEVEL, gyro_rad_s: [0.0; 3], feels_g: 1.0, at_us });
    let stale = bench.duck.robot_state().telemetry.imu_stale;
    let last = bench.now_us;
    // The last again, one from before it, one a moment too early and one that is not due for long.
    for (i, at_us) in [last, last - 1, last + 4, u64::MAX].into_iter().enumerate() {
        bench.duck.tick(last + 1 + i as u64, sample(at_us));
        assert_eq!(bench.duck.robot_state().telemetry.imu_stale, stale + 1 + i as u32);
    }
    bench.steps(3);
    assert_eq!((bench.duck.fault(), bench.duck.robot_state().telemetry.imu_stale), (None, stale + 4));
    // A clock that was set back makes no old sample a recent one.
    bench.duck.tick(bench.now_us - 1, None);
    assert_eq!((bench.duck.fault(), bench.torques()), (Some(Fault::ImuLost), 0));
}

#[test]
fn warm_servos_and_a_weak_supply_end_every_skill() {
    let policy = still_policy();
    let strain: [(fn(&Bench), Hold); 2] =
        [(|b| b.servo(Servo::LeftKnee, |s| s.set(PRESENT_TEMP, &[61])), Hold::Hot), (|b| b.volts(42), Hold::LowSupply)];
    let ready = || {
        let slots = [PolicySlot::Walk, PolicySlot::StandUp, PolicySlot::SitToggle, PolicySlot::KickLeft, PolicySlot::GroundPick];
        slots.into_iter().fold(Bench::new(Config::default()), |bench, slot| bench.load(slot, &policy))
    };
    for (strains, hold) in strain {
        for skill in [SkillRequest::KickLeft, SkillRequest::GroundPick] {
            let mut bench = ready().standing();
            bench.say(Message::Skill(skill)).unwrap();
            strains(&bench);
            bench.steps(1);
            assert_eq!((bench.slot().as_str(), bench.duck.hold(), bench.duck.fault()), ("walk", hold, None), "{skill:?}");
            assert_eq!(bench.say(Message::Skill(skill)), Err(Refusal::Held(hold)));
        }
        // A seated duck rises by the policy that sat it down.
        let mut bench = ready().standing();
        bench.say(Message::Skill(SkillRequest::SitToggle)).unwrap();
        bench.steps(100);
        strains(&bench);
        bench.steps(100);
        assert_eq!((bench.slot().as_str(), bench.duck.hold()), ("sitstand", hold));
        bench.steps(80);
        assert_eq!((bench.slot().as_str(), bench.duck.hold()), ("walk", hold));

        // Neither asked for, nor on the way to it, nor in it does it get up.
        let mut bench = ready();
        bench.rotation = pitched(1.5);
        bench.steps(2);
        strains(&bench);
        bench.steps(60);
        assert_eq!(bench.say(Message::Skill(SkillRequest::StandUp)), Err(Refusal::Held(hold)));
        for steps in [5, 40] {
            let mut bench = ready();
            bench.rotation = pitched(1.5);
            bench.steps(2);
            bench.say(Message::Skill(SkillRequest::StandUp)).unwrap();
            bench.steps(steps);
            assert_eq!((bench.slot().as_str(), bench.duck.fault()), (if steps == 5 { "held" } else { "stand_up" }, None));
            strains(&bench);
            bench.steps(60);
            assert_eq!((bench.duck.fault(), bench.torques(), bench.duck.hold()), (Some(Fault::StandUpFailed), 0, hold));
        }
    }
}

#[test]
fn skills_run_their_time_and_hand_back() {
    let policy = still_policy();
    let mut bench = Bench::new(Config::default());
    for slot in [PolicySlot::Walk, PolicySlot::SitToggle, PolicySlot::KickLeft, PolicySlot::GroundPick] {
        bench = bench.load(slot, &policy);
    }
    assert_eq!(bench.say(Message::Skill(SkillRequest::KickLeft)), Err(Refusal::MustStand));
    let mut bench = bench.standing();
    assert_eq!(bench.say(Message::Skill(SkillRequest::KickRight)), Err(Refusal::NoPolicy));
    assert_eq!(bench.say(Message::Skill(SkillRequest::Roulade)), Err(Refusal::NoPolicy));
    // Nothing would keep it up afterwards.
    let mut alone = Bench::new(Config::default()).load(PolicySlot::StandUp, &policy);
    alone.steps(2);
    assert_eq!(alone.say(Message::Skill(SkillRequest::StandUp)), Err(Refusal::NoPolicy));
    let mut kept = alone.load(PolicySlot::Stand, &policy);
    assert_eq!(kept.say(Message::Skill(SkillRequest::StandUp)), Ok(()));
    for (skill, name, steps) in [(SkillRequest::KickLeft, "kick_left", 25), (SkillRequest::GroundPick, "ground_pick", 140)] {
        bench.say(Message::Skill(skill)).unwrap();
        assert_eq!(bench.say(Message::Skill(SkillRequest::SitToggle)), Err(Refusal::Busy));
        bench.steps(steps - 1);
        assert_eq!(bench.slot(), name);
        bench.steps(1);
        assert_eq!(bench.slot(), "walk");
    }
    bench.say(Message::Skill(SkillRequest::SitToggle)).unwrap();
    bench.steps(300);
    assert_eq!(bench.slot(), "sitstand", "it sits until told to rise");
    bench.driven(5, [0.3, 0.0, 0.0]);
    assert_eq!((bench.applied(), bench.duck.hold()), ([0.0; 3], Hold::Skill));
    bench.say(Message::Skill(SkillRequest::SitToggle)).unwrap();
    bench.steps(149);
    assert_eq!(bench.slot(), "sitstand");
    bench.steps(1);
    assert_eq!(bench.slot(), "walk");
    let telemetry = bench.duck.robot_state().telemetry;
    assert_eq!(telemetry.policy_slots.map(|slot| slot.active), [true, false, false, false, false, false, false]);
    assert_eq!((telemetry.policy_slots[4].model.as_str(), telemetry.policy_model.as_str()), ("kick_left.onnx", "walk.onnx"));
}

#[test]
fn the_beak_and_the_head_move_on_their_own() {
    let policy = still_policy();
    let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy);
    let beak = |bench: &Bench| bench.duck.robot_state().goals_rad[Servo::Beak as usize];
    bench.say(Message::Init).unwrap();
    bench.steps(60);
    assert_eq!(beak(&bench), 0.0);
    bench.say(Message::Beak(0.5)).unwrap();
    bench.say(Message::Head([0.0, 0.0, 5.0, 0.0])).unwrap();
    bench.steps(1);
    assert!((beak(&bench) - 0.16).abs() < 1e-6, "8 rad/s");
    bench.steps(30);
    let state = bench.duck.robot_state();
    assert!((beak(&bench) - 0.3).abs() < 1e-6 && (state.goals_rad[Servo::HeadYaw as usize] - 0.9).abs() < 1e-5);
    let mut bench = bench.standing();
    bench.say(Message::Beak(1.0)).unwrap();
    bench.steps(5);
    assert!((beak(&bench) - 0.6).abs() < 1e-6);
    assert_eq!(bench.say(Message::Head([f32::NAN; 4])), Err(Refusal::NotFinite));
}

#[test]
fn the_ground_pick_opens_the_beak_for_the_dip_and_closes_it_to_rise() {
    let policy = still_policy();
    let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy).load(PolicySlot::GroundPick, &policy).standing();
    let beak = |bench: &Bench| bench.duck.robot_state().goals_rad[Servo::Beak as usize];
    // What the slider asks for holds at the least, and again afterwards.
    for (asked, rest) in [(0.0, 0.0), (0.5, 0.3)] {
        bench.say(Message::Beak(asked)).unwrap();
        bench.steps(10);
        bench.say(Message::Skill(SkillRequest::GroundPick)).unwrap();
        // 0.2 s, 0.4 s, 1.4 s, 1.6 s and 2.78 s into it, and after its end.
        for (steps, goal) in [(10, rest), (10, 0.6), (50, 0.6), (10, rest), (59, rest), (2, rest)] {
            bench.steps(steps);
            assert!((beak(&bench) - goal).abs() < 1e-6, "{} instead of {goal}", beak(&bench));
        }
        assert_eq!(bench.slot(), "walk");
    }
}

// ---- Falls ----

/// Into the step that sees it, which leaves the duck in this mode.
fn fall(bench: &mut Bench, mode: WireMode) {
    // Tipping over its nose; 60 ms of that are enough, long before it lies.
    (bench.rotation, bench.gyro) = (pitched(0.6), [0.0, 3.0, 0.0]);
    bench.steps(2);
    assert_eq!((bench.duck.fault(), bench.duck.mode()), (None, WireMode::Stand));
    bench.steps(1);
    assert_eq!((bench.duck.fault(), bench.duck.mode()), (Some(Fault::Fell), mode));
    (bench.rotation, bench.gyro) = (pitched(1.5), [0.0; 3]);
}

/// The floor bends a knee, so that the way back to the standing pose takes some steps.
fn bent(bench: &Bench) {
    let bent = map().get(Servo::RightKnee).to_steps(0.5).unwrap();
    bench.servo(Servo::RightKnee, |s| s.set(PRESENT_POSITION, &bent.to_le_bytes()));
}

#[test]
fn a_fall_leaves_it_limp() {
    let policy = still_policy();
    let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy).load(PolicySlot::StandUp, &policy).standing();
    fall(&mut bench, WireMode::EmergencyStop);
    assert_eq!(bench.torques(), 0);
    bench.steps(200);
    assert_eq!((bench.torques(), bench.duck.robot_state().fallen), (0, true));
    for message in [Message::Enable, Message::Skill(SkillRequest::StandUp)] {
        assert_eq!(bench.say(message), Err(Refusal::Stopped));
    }
    bench.say(Message::Init).unwrap();
    bench.steps(80);
    // Asked to balance where it lies, it says why it does not.
    bench.say(Message::Enable).unwrap();
    bench.steps(5);
    assert_eq!((bench.duck.mode(), bench.duck.hold()), (WireMode::Idle, Hold::NotUpright));
    bench.say(Message::Skill(SkillRequest::StandUp)).unwrap();
    bench.steps(35);
    assert_eq!(bench.slot(), "stand_up");
    bench.rotation = LEVEL;
    bench.steps(15);
    assert_eq!((bench.slot().as_str(), bench.duck.mode()), ("walk", WireMode::Stand));
}

#[test]
fn it_gets_up_by_itself_only_if_told_to_and_gives_up() {
    let policy = still_policy();
    let config = Config { on_fall: OnFall::StandUp { attempts: 2 }, ..Config::default() };
    let bench = || Bench::new(config).load(PolicySlot::Walk, &policy).load(PolicySlot::StandUp, &policy).standing();
    let mut up = bench();
    // It pushes still, so nobody is told that it is limp.
    fall(&mut up, WireMode::Idle);
    up.steps(3);
    let state = up.duck.robot_state();
    assert_eq!((up.torques(), state.mode, state.limp), (SERVOS, WireMode::Idle, false), "it yields, softly");
    assert!(up.line.borrow().servos[..JOINTS].iter().all(|servo| servo.get(POSITION_P_GAIN) & 0xffff == 50));
    up.steps(45);
    assert_eq!(up.slot(), "stand_up");
    up.rotation = LEVEL;
    up.steps(12);
    assert_eq!((up.duck.mode(), up.duck.fault()), (WireMode::Stand, None));

    let mut down = bench();
    fall(&mut down, WireMode::Idle);
    down.steps(2 * 150);
    assert_eq!(down.torques(), SERVOS, "the second try");
    down.steps(90);
    assert_eq!((down.torques(), down.duck.mode(), down.duck.fault()), (0, WireMode::EmergencyStop, Some(Fault::StandUpFailed)));

    // It does not try blind, nor stiff, nor hot, nor without the policy for it.
    let mut blind = bench();
    fall(&mut blind, WireMode::Idle);
    blind.imu_works = false;
    blind.steps(3);
    assert_eq!((blind.torques(), blind.duck.fault()), (0, Some(Fault::ImuLost)));
    let mut stiff = bench();
    stiff.servo(Servo::RightHipRoll, |s| s.refuses_gains = true);
    fall(&mut stiff, WireMode::Idle);
    stiff.steps(5);
    assert_eq!((stiff.torques(), stiff.duck.fault()), (0, Some(Fault::StaysStiff(Servo::RightHipRoll))));
    let mut hot = bench();
    hot.servo(Servo::RightKnee, |s| s.set(PRESENT_TEMP, &[61]));
    fall(&mut hot, WireMode::EmergencyStop);
    assert_eq!(hot.torques(), 0);
    let mut limp = Bench::new(config).load(PolicySlot::Walk, &policy).standing();
    fall(&mut limp, WireMode::EmergencyStop);
    assert_eq!(limp.torques(), 0);
}

/// Every joint is as long on its way as the others, and no leg is ever stiffer than the other.
#[test]
fn it_takes_its_pose_in_step_and_pushes_off_with_even_legs() {
    let policy = still_policy();
    let config = Config { on_fall: OnFall::StandUp { attempts: 2 }, ..Config::default() };
    let asked = || {
        let mut bench = Bench::new(config).load(PolicySlot::Walk, &policy).load(PolicySlot::StandUp, &policy);
        bench.rotation = pitched(1.5);
        bent(&bench);
        bench.steps(2);
        bench.say(Message::Skill(SkillRequest::StandUp)).unwrap();
        bench.steps(START_STEPS);
        bench
    };
    let gains = |bench: &Bench| -> [i32; JOINTS] { std::array::from_fn(|i| bench.line.borrow().servos[i].get(POSITION_P_GAIN) & 0xffff) };
    let ramp = |bench: &mut Bench| {
        let from = bench.duck.robot_state().goals_rad;
        for step in 1..=31 {
            assert_eq!(bench.slot(), "held", "{step}");
            bench.steps(1);
            let part = (step as f32 / 30.0).min(1.0);
            for (i, (goal, pose)) in bench.duck.robot_state().goals_rad.into_iter().zip(STANDING).enumerate() {
                assert!((goal - from[i] - part * (pose - from[i])).abs() < 1e-5, "{i} in step {step}: {goal}");
            }
            let gains = gains(bench);
            assert_eq!(gains[..5], gains[5..10], "{step}");
            assert!(gains.iter().all(|gain| *gain == 200 || (step < 30 && *gain == 160)), "{step}: {gains:?}");
        }
        // The policy has yet to take its first step.
        assert_eq!((bench.slot().as_str(), gains(bench)), ("stand_up", [200; JOINTS]));
    };
    let mut bench = asked();
    ramp(&mut bench);
    bench.steps(150);
    // Its time is over. A knee that the floor has bent is let go of at once, and then it is the same again.
    bent(&bench);
    bench.steps(1);
    assert_eq!((bench.slot().as_str(), bench.goal(Servo::RightKnee)), ("held", map().get(Servo::RightKnee).to_steps(0.5).unwrap()));
    ramp(&mut bench);

    // With a joint that does not take its gain it does not push off.
    let mut stiff = asked();
    stiff.servo(Servo::RightHipRoll, |s| s.refuses_gains = true);
    stiff.steps(35);
    assert_eq!((stiff.slot().as_str(), stiff.duck.fault()), ("held", None));
    stiff.steps(1);
    assert_eq!((stiff.torques(), stiff.duck.fault()), (0, Some(Fault::StaysStiff(Servo::RightHipRoll))));
}

/// From a place where it is stuck, one push is not enough.
#[test]
fn it_keeps_trying_to_stand_up_until_it_is_up_or_told_to_stop() {
    let policy = still_policy();
    let asked = |attempts: u8| {
        let mut bench = Bench::new(Config { on_fall: OnFall::StandUp { attempts }, ..Config::default() }).load(PolicySlot::Walk, &policy).load(PolicySlot::StandUp, &policy);
        (bench.rotation, bench.imu_works) = (pitched(1.5), true);
        bench.steps(2);
        bench.say(Message::Skill(SkillRequest::StandUp)).unwrap();
        bench
    };
    let soft = |bench: &Bench| bench.line.borrow().servos[0].get(POSITION_P_GAIN) & 0xffff == 50;
    // How often it pushed until there is no torque left. It lies already, so it never yields.
    let pushes = |bench: &mut Bench, most: usize| {
        let (mut count, mut pushed) = (0, false);
        for _ in 0..most {
            bench.steps(1);
            assert!(!soft(bench));
            let pushes = bench.slot() == "stand_up";
            count += usize::from(pushes && !pushed);
            pushed = pushes;
        }
        count
    };
    for attempts in [1, 3, 12] {
        let mut bench = asked(attempts);
        assert_eq!(pushes(&mut bench, 200 * usize::from(attempts)), attempts.into());
        assert_eq!((bench.torques(), bench.duck.fault()), (0, Some(Fault::StandUpFailed)));
    }
    let mut bench = asked(OnFall::UNTIL_UP);
    assert!(pushes(&mut bench, 200 * 300) > 300, "more than it can count");
    bench.rotation = LEVEL;
    bench.steps(200);
    assert_eq!((bench.duck.mode(), bench.duck.fault()), (WireMode::Stand, None));

    // On the way to the pose after the first push, and in the second.
    for slot in ["held", "stand_up"] {
        let again = || {
            let mut bench = asked(OnFall::UNTIL_UP);
            bench.steps(100);
            assert_eq!(bench.slot(), "stand_up");
            while bench.slot() != "held" { bench.steps(1); }
            bench.steps(5);
            while bench.slot() != slot { bench.steps(1); }
            assert_eq!((bench.slot().as_str(), bench.torques()), (slot, SERVOS));
            bench
        };
        for (message, mode, fault) in [(Message::Relax, WireMode::Limp, None), (Message::EStop, WireMode::EmergencyStop, Some(Fault::EStop))] {
            let mut bench = again();
            bench.say(message).unwrap();
            assert_eq!((bench.torques(), bench.duck.mode(), bench.duck.fault()), (0, mode, fault), "at once");
            bench.steps(200);
            assert_eq!(bench.torques(), 0);
        }
        let strains: [(fn(&mut Bench), Fault, Hold, usize); 3] = [
            (|b| b.servo(Servo::LeftKnee, |s| s.set(PRESENT_TEMP, &[61])), Fault::StandUpFailed, Hold::Hot, 1),
            (|b| b.volts(44), Fault::StandUpFailed, Hold::LowSupply, 1),
            (|b| b.imu_works = false, Fault::ImuLost, Hold::None, 3),
        ];
        for (strain, fault, hold, steps) in strains {
            let mut bench = again();
            strain(&mut bench);
            bench.steps(steps);
            assert_eq!((bench.torques(), bench.duck.fault(), bench.duck.hold()), (0, Some(fault), hold), "{slot}");
        }
    }
}

#[test]
fn it_never_gets_up_blind_hot_or_weak() {
    let policy = still_policy();
    type Break = fn(&mut Bench);
    // What breaks, the fault, and the most steps until the stop.
    let cases: [(Break, Fault, usize); 3] = [
        (|b| b.imu_works = false, Fault::ImuLost, 3),
        (|b| b.servo(Servo::LeftKnee, |s| s.set(PRESENT_TEMP, &[61])), Fault::StandUpFailed, 1),
        (|b| b.servo(Servo::LeftKnee, |s| s.set(PRESENT_VOLTAGE, &44u16.to_le_bytes())), Fault::StandUpFailed, 1),
    ];
    let config = Config { on_fall: OnFall::StandUp { attempts: 2 }, ..Config::default() };
    let ready = || Bench::new(config).load(PolicySlot::Walk, &policy).load(PolicySlot::StandUp, &policy);
    for (breaks, fault, most) in cases {
        // Between the request and the torque.
        let mut asked = ready();
        asked.steps(2);
        asked.say(Message::Skill(SkillRequest::StandUp)).unwrap();
        breaks(&mut asked);
        asked.now_us += 5 * TICK_US;
        asked.line.borrow_mut().sent.clear();
        asked.steps(1);
        assert_eq!((asked.duck.fault(), asked.was_turned_on(), asked.duck.mode()), (Some(fault), false, WireMode::Limp));
        // On the way to the pose, asked for or after a fall, and while it yields to the floor.
        let mut homing = ready();
        homing.steps(2);
        homing.say(Message::Skill(SkillRequest::StandUp)).unwrap();
        homing.steps(5);
        let after_fall = |steps: usize| {
            let mut bench = ready().standing();
            fall(&mut bench, WireMode::Idle);
            bent(&bench);
            bench.steps(steps);
            bench
        };
        for mut bench in [homing, after_fall(2), after_fall(12)] {
            assert_eq!((bench.slot().as_str(), bench.torques()), ("held", SERVOS));
            breaks(&mut bench);
            bench.steps(most);
            assert_eq!((bench.duck.fault(), bench.torques()), (Some(fault), 0));
        }
    }
    let mut blind = ready();
    blind.imu_works = false;
    blind.steps(2);
    assert_eq!(blind.say(Message::Skill(SkillRequest::StandUp)), Err(Refusal::NoImu));
}

/// The checks before the torque take longer than an IMU sample stays recent.
#[test]
fn a_slow_start_does_not_get_up_on_an_old_sample() {
    let policy = still_policy();
    let asked = || {
        let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy).load(PolicySlot::StandUp, &policy);
        bench.steps(2);
        bench.say(Message::Skill(SkillRequest::StandUp)).unwrap();
        bench.line.borrow_mut().bytes = 0;
        bench.steps(1);
        let took_us = bench.line.borrow().bytes as u64 * 10;
        assert!(took_us > Config::default().imu_timeout_us, "{took_us}");
        assert_eq!((bench.torques(), bench.duck.fault(), bench.duck.mode()), (0, None, WireMode::Idle));
        (bench, took_us)
    };
    let refused = |bench: &Bench| assert_eq!((bench.torques(), bench.duck.fault(), bench.duck.mode()), (0, Some(Fault::ImuLost), WireMode::Limp));
    // The sample from before them is all there is.
    let (mut old, took_us) = asked();
    (old.imu_works, old.now_us) = (false, old.now_us + took_us);
    old.line.borrow_mut().sent.clear();
    old.steps(1);
    refused(&old);
    assert!(!old.was_turned_on());
    // It would grow old while the first group gets its torque.
    let (mut aging, _) = asked();
    (aging.imu_works, aging.now_us) = (false, aging.now_us + 1);
    aging.line.borrow_mut().sent.clear();
    aging.steps(1);
    refused(&aging);
    assert!(!aging.was_turned_on());
    // It stops coming between the groups.
    for groups in 1..3 {
        let (mut lost, took_us) = asked();
        lost.now_us += took_us;
        lost.steps(groups);
        assert_eq!(lost.torques(), 5 * groups);
        lost.imu_works = false;
        lost.now_us += 1;
        lost.steps(1);
        refused(&lost);
    }
    // With new ones it gets up, and no group takes longer than its step.
    let (mut up, took_us) = asked();
    up.now_us += took_us;
    for group in 1..START_STEPS {
        up.line.borrow_mut().bytes = 0;
        up.steps(1);
        let took_us = up.line.borrow().bytes as u64 * 10;
        assert!(took_us < TICK_US * 3 / 4, "{took_us}");
        assert_eq!((up.torques(), up.duck.fault()), (5 * group, None));
    }
    up.steps(60);
    assert_eq!((up.slot().as_str(), up.duck.fault()), ("walk", None));

    // The request itself, long after the last step.
    let (mut late, _) = asked();
    late.say(Message::Relax).unwrap();
    late.now_us += Config::default().imu_timeout_us;
    assert_eq!(late.say(Message::Skill(SkillRequest::StandUp)), Ok(()));
    late.now_us += 1;
    assert_eq!(late.say(Message::Skill(SkillRequest::StandUp)), Err(Refusal::NoImu));
}

/// A step may take longer than it should after its own look at the clock.
#[test]
fn no_servo_gets_its_torque_to_get_up_after_the_sample_is_old() {
    let policy = still_policy();
    let timeout_us = Config::default().imu_timeout_us;
    // A start with this many groups on, before a step with a sample of this age and replies this late.
    let start = |message: Message, groups: usize, age_us: u64, delay_us: u64| {
        let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy).load(PolicySlot::StandUp, &policy);
        bench.steps(2);
        bench.say(message).unwrap();
        bench.steps(1 + groups);
        assert_eq!((bench.torques(), bench.duck.fault()), (5 * groups, None));
        bench.now_us += 2 * TICK_US;
        let at_us = bench.now_us - age_us;
        {
            let line = &mut *bench.line.borrow_mut();
            (line.clock_us, line.delay_us) = (Some(bench.now_us), delay_us);
        }
        bench.duck.tick(bench.now_us, Some(ImuSample { rotation: LEVEL, gyro_rad_s: [0.0; 3], feels_g: 1.0, at_us }));
        let on = std::mem::take(&mut bench.line.borrow_mut().turned_on_us);
        assert!(message == Message::Init || on.iter().all(|on_us| on_us - at_us <= timeout_us), "{on:?} {at_us}");
        (bench, on.len())
    };
    let stand_up = Message::Skill(SkillRequest::StandUp);
    for groups in 0..3 {
        // Late from the first servo on, or only for the last ones.
        for (delay_us, some) in [(20_000, false), (1_000, true)] {
            let (bench, on) = start(stand_up, groups, TICK_US, delay_us);
            assert_eq!((bench.duck.fault(), bench.torques(), bench.duck.mode()), (Some(Fault::ImuLost), 0, WireMode::Limp));
            assert!(if some { (1..5).contains(&on) } else { on == 0 }, "{on}");
            // Holding a pose takes no sample.
            let (bench, on) = start(Message::Init, groups, TICK_US, delay_us);
            assert_eq!((bench.duck.fault(), on, bench.torques()), (None, 5, 5 * (groups + 1)));
        }
        let (bench, on) = start(stand_up, groups, TICK_US, 0);
        assert_eq!((bench.duck.fault(), on, bench.torques()), (None, 5, 5 * (groups + 1)));
    }
}

/// The timeout that a missing reply cost cannot be told without a clock.
#[test]
fn a_reply_lost_while_it_starts_to_get_up_ends_the_start() {
    let policy = still_policy();
    for groups in 0..3 {
        for clock in [false, true] {
            let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy).load(PolicySlot::StandUp, &policy);
            bench.steps(2);
            bench.say(Message::Skill(SkillRequest::StandUp)).unwrap();
            bench.steps(1 + groups);
            assert_eq!(bench.torques(), 5 * groups);
            {
                let line = &mut *bench.line.borrow_mut();
                line.sent.clear();
                (line.lose_next_reply, line.clock_us) = (true, clock.then_some(bench.now_us + TICK_US));
            }
            bench.steps(1);
            assert_eq!((bench.duck.fault(), bench.was_turned_on(), bench.torques()), (Some(Fault::ServoLost(Servo::ALL[0])), false, 0));
        }
    }
}

/// Between the groups some servos push already.
#[test]
fn a_command_during_a_start_is_heeded() {
    let policy = still_policy();
    for steps in 1..START_STEPS {
        let started = || {
            let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy);
            bench.steps(1);
            bench.say(Message::Enable).unwrap();
            bench.steps(steps);
            assert_eq!((bench.torques(), bench.duck.mode()), (5 * (steps - 1), WireMode::Idle));
            bench
        };
        for (message, mode) in [(Message::EStop, WireMode::EmergencyStop), (Message::Relax, WireMode::Limp)] {
            let mut bench = started();
            bench.say(message).unwrap();
            assert_eq!((bench.torques(), bench.duck.mode()), (0, mode), "at once");
            bench.steps(10);
            assert_eq!((bench.torques(), bench.duck.mode()), (0, mode), "and it does not go on");
        }
        // It holds its pose instead of balancing.
        let mut bench = started();
        bench.say(Message::Init).unwrap();
        bench.steps(80);
        assert_eq!((bench.torques(), bench.slot().as_str(), bench.duck.fault()), (SERVOS, "held", None));
        let mut bench = started();
        bench.servo(Servo::Beak, |s| s.alert = true);
        bench.steps(1);
        assert_eq!((bench.torques(), bench.duck.fault()), (0, Some(Fault::ServoAlert(Servo::Beak))));
    }
}

#[test]
fn no_command_cuts_the_way_up_from_a_fall_short() {
    // The walk shows what head and body are told.
    let (walk, still) = (echo(observation::COMMAND, 0.5, &[0.0; JOINTS]), still_policy());
    let config = Config { on_fall: OnFall::StandUp { attempts: 1 }, ..Config::default() };
    let fallen = |stiff: bool| {
        let mut bench = Bench::new(config).load(PolicySlot::Walk, &walk).load(PolicySlot::StandUp, &still).standing();
        for message in [Message::Head([0.1, 0.2, 0.3, 0.4]), Message::BodyPose([0.02, 0.1, 0.15]), Message::Beak(1.0)] {
            bench.say(message).unwrap();
        }
        bench.steps(30);
        bench.servo(Servo::RightHipRoll, |s| s.refuses_gains = stiff);
        fall(&mut bench, WireMode::Idle);
        bench
    };
    // It stays with the soft gain and its deadline.
    let mut stiff = fallen(true);
    for _ in 0..4 {
        assert_eq!(stiff.say(Message::Init), Err(Refusal::Busy));
        stiff.steps(1);
    }
    stiff.steps(1);
    assert_eq!((stiff.duck.fault(), stiff.torques()), (Some(Fault::StaysStiff(Servo::RightHipRoll)), 0));

    // Yielding, on the way to the pose, and in the policy: let go, it stays stopped.
    for (steps, slot) in [(1, "held"), (12, "held"), (45, "stand_up")] {
        let mut bench = fallen(false);
        bent(&bench);
        bench.steps(steps);
        assert_eq!(bench.slot(), slot);
        assert_eq!(bench.duck.fault(), Some(Fault::Fell));
        bench.say(Message::Relax).unwrap();
        assert_eq!((bench.duck.mode(), bench.duck.fault(), bench.torques()), (WireMode::EmergencyStop, Some(Fault::Fell), 0), "{steps}");
        assert_eq!(bench.say(Message::Enable), Err(Refusal::Stopped));
    }

    // Once up, it has forgotten how it was to lean, and took nothing new meanwhile.
    let mut up = fallen(false);
    for message in [Message::Head([0.1; 4]), Message::BodyPose([0.01, 0.1, 0.1]), Message::Beak(1.0)] {
        assert_eq!(up.say(message), Err(Refusal::Busy));
    }
    up.steps(45);
    assert_eq!(up.slot(), "stand_up");
    up.rotation = LEVEL;
    up.steps(40);
    let goals = up.duck.robot_state().goals_rad;
    assert_eq!((up.duck.mode(), up.duck.fault()), (WireMode::Stand, None));
    assert!(goals.iter().zip(STANDING.iter().chain(&[0.0])).all(|(goal, pose)| (goal - pose).abs() < 1e-3), "{goals:?}");
}

#[test]
fn a_lean_that_comes_back_is_no_fall() {
    let mut guard = FallGuard::default();
    let lean = |rad: f32| [rad.sin(), 0.0, -rad.cos()];
    (0..10).for_each(|_| assert!(!guard.update(lean(0.0), [0.0; 3])));
    assert!(guard.armed());
    for (rad, rate) in [(0.4, 6.0), (0.7, -3.0), (0.5, 0.5)] {
        assert!(!(0..50).any(|_| guard.update(lean(rad), [0.0, rate, 0.0])), "{rad} at {rate}");
    }
    // One that never stood is seen once it lies.
    let mut guard = FallGuard::default();
    assert_eq!((0..20).position(|_| guard.update(lean(1.5), [0.0; 3])), Some(9));
}

// ---- In a hand ----

#[test]
fn the_legs_tell_what_the_feet_carry() {
    let load = |legs: Legs, gain: u16, volts: f32| {
        let sags = sags(legs, gain.into(), volts);
        let mut readings = [ServoReading { rad_s: legs.rad_s, ..ServoReading::default() }; SERVOS];
        let goals: [f32; SERVOS] = std::array::from_fn(|i| STANDING.get(i).copied().unwrap_or(0.0));
        readings.iter_mut().zip(goals).for_each(|(reading, goal)| reading.rad = goal);
        for (i, sag) in sags.into_iter().enumerate() {
            readings[2 + i].rad -= sag;
            // The right leg mirrors the left, and so does its swing.
            (readings[7 + i].rad, readings[7 + i].rad_s) = (-readings[2 + i].rad, -readings[2 + i].rad_s);
        }
        let speed = (legs.rad_s * 10.0) as i8;
        let before = [[speed; 3], [-speed; 3]];
        feet_load(&LegDrive { readings: &readings, goals: &goals, gains: &[gain; SERVOS], supply_v: volts }, &before, [0.0, 0.0, -1.0])
    };
    for (gain, volts) in [(200, 5.0), (200, 7.4), (400, 7.4)] {
        for (legs, least, most) in [(STANDS, 1.5, 9.0), (WALKS, 1.5, 9.0), (Legs { foot_n: 0.0, rad_s: 3.0 }, -0.05, 0.05), (FLAILS, -1.0, -0.1)] {
            let load = load(legs, gain, volts);
            assert!((least..most).contains(&load), "{load} N with {} N on each foot at {gain} and {volts} V", legs.foot_n);
        }
    }
}

#[test]
fn a_duck_on_the_floor_is_not_picked_up() {
    let policy = still_policy();
    let slots = [PolicySlot::Walk, PolicySlot::StandUp, PolicySlot::SitToggle, PolicySlot::GroundPick, PolicySlot::KickLeft, PolicySlot::KickRight];
    let bench = || {
        let config = Config { on_fall: OnFall::StandUp { attempts: 3 }, ..Config::default() };
        let mut bench = slots.into_iter().fold(Bench::new(config), |bench, slot| bench.load(slot, &policy)).standing();
        (bench.legs, bench.gyro) = (Some(STANDS), [0.0, 0.5, 0.0]);
        bench
    };
    let stays = |bench: &mut Bench, steps: usize| {
        assert_eq!(bench.until_picked_up(steps), None, "{}", bench.slot());
        assert_eq!((bench.torques(), bench.duck.fault()), (SERVOS, None));
    };
    stays(&mut bench(), 200);
    let mut walking = bench();
    walking.legs = Some(WALKS);
    for i in 0..200 {
        walking.say(Message::Drive([if i / 20 % 2 == 0 { 0.5 } else { -0.5 }, 0.0, 1.0])).unwrap();
        stays(&mut walking, 1);
    }
    for skill in [SkillRequest::KickLeft, SkillRequest::KickRight, SkillRequest::SitToggle, SkillRequest::GroundPick] {
        let mut bench = bench();
        bench.legs = Some(WALKS);
        bench.say(Message::Skill(skill)).unwrap();
        stays(&mut bench, 200);
    }
    // The dip of the pick throws the legs for a moment.
    let mut pick = bench();
    pick.say(Message::Skill(SkillRequest::GroundPick)).unwrap();
    pick.legs = Some(FLAILS);
    stays(&mut pick, 10);
    pick.legs = Some(STANDS);
    stays(&mut pick, 200);
    // Friction hides what a splayed stand carries. It is at rest.
    let mut splayed = bench();
    splayed.put_down();
    splayed.legs = Some(Legs { foot_n: 0.0, rad_s: 0.0 });
    stays(&mut splayed, 300);
    // Knocked into the air it feels no weight.
    let mut knocked = bench();
    knocked.feels_g = 0.3;
    stays(&mut knocked, 3);
    knocked.legs = Some(FLAILS);
    stays(&mut knocked, 12);

    // On its back it waves its legs to get up, yields when that takes long, and the floor holds it.
    let mut down = bench();
    down.legs = None;
    fall(&mut down, WireMode::Idle);
    down.steps(45);
    for _ in 0..2 {
        assert_eq!(down.slot(), "stand_up");
        (down.legs, down.gyro) = (Some(FLAILS), [0.0, 2.0, 0.0]);
        let yields = (1..=80).find(|_| {
            down.steps(1);
            down.slot() == "held"
        });
        assert!(yields.is_some_and(|steps| steps >= 50), "{yields:?}");
        (down.legs, down.gyro) = (None, [0.0; 3]);
        assert_eq!(down.until_picked_up(45), None);
    }
    assert_eq!((down.slot().as_str(), down.torques()), ("stand_up", SERVOS));
    down.put_down();
    down.steps(15);
    assert_eq!((down.duck.mode(), down.duck.fault()), (WireMode::Stand, None));
}

/// On its feet and then off them.
fn lifted<'a>(policy: &'a [u8], drive: [f32; 3]) -> Bench<'a> {
    let config = Config { on_fall: OnFall::StandUp { attempts: 12 }, ..Config::default() };
    let mut bench = Bench::new(config).load(PolicySlot::Walk, policy).load(PolicySlot::StandUp, policy).standing();
    bench.legs = Some(if drive == [0.0; 3] { STANDS } else { WALKS });
    bench.driven(50, drive);
    bench.hang(FLAILS);
    bench
}

fn limp_in_hand(bench: &Bench) {
    let state = bench.duck.robot_state();
    assert_eq!((state.picked_up, state.limp, state.mode, bench.torques()), (true, true, WireMode::Limp, 0));
    assert_eq!((state.telemetry.limited_by.as_str(), bench.duck.hold(), bench.duck.fault()), ("picked_up", Hold::PickedUp, None));
}

#[test]
fn a_lifted_duck_goes_limp_and_stays_so() {
    let policy = still_policy();
    for drive in [[0.0; 3], [0.5, 0.0, 0.0]] {
        let mut bench = lifted(&policy, drive);
        let steps = bench.until_picked_up(50).unwrap();
        assert!((3..=15).contains(&steps), "{} ms", 20 * steps);
        // In the very step that sees it.
        limp_in_hand(&bench);
        // Zero-drive heartbeats in the hand must not clear the pickup hold.
        assert_eq!(bench.say(Message::Drive([0.0; 3])), Ok(()));
        limp_in_hand(&bench);
        bench.line.borrow_mut().sent.clear();
        // However it is turned about.
        for pitch in [0.0, 0.8, 1.6, 3.1, 0.0] {
            bench.rotation = pitched(pitch);
            bench.steps(100);
            limp_in_hand(&bench);
        }
        // Without an IMU nobody knows that it was put down.
        bench.put_down();
        bench.imu_works = false;
        bench.steps(100);
        limp_in_hand(&bench);
        assert!(!bench.was_turned_on());
    }
    // Calm legs take longer.
    let mut calm = lifted(&policy, [0.0; 3]);
    calm.legs = Some(Legs { rad_s: 0.0, ..FLAILS });
    let steps = calm.until_picked_up(100).unwrap();
    assert!((75..=90).contains(&steps), "{steps}");
    limp_in_hand(&calm);
}

#[test]
fn it_does_not_get_up_in_a_hand() {
    let policy = still_policy();
    // Tilted before its legs tell, it yields. It never lies still, so no floor has it.
    let mut tilted = lifted(&policy, [0.0; 3]);
    tilted.legs = Some(STANDS);
    (tilted.rotation, tilted.gyro) = (pitched(0.6), [0.0, 3.0, 0.0]);
    tilted.steps(3);
    assert_eq!(tilted.duck.fault(), Some(Fault::Fell));
    tilted.gyro = [0.3, 0.2, 0.0];
    for _ in 0..130 {
        tilted.steps(1);
        assert_ne!(tilted.slot(), "stand_up");
    }
    limp_in_hand(&tilted);

    // Lifted while it gets up.
    let mut rising = Bench::new(Config { on_fall: OnFall::StandUp { attempts: 12 }, ..Config::default() }).load(PolicySlot::Walk, &policy).load(PolicySlot::StandUp, &policy);
    rising.rotation = pitched(1.5);
    rising.steps(2);
    rising.say(Message::Skill(SkillRequest::StandUp)).unwrap();
    rising.steps(40);
    assert_eq!(rising.slot(), "stand_up");
    rising.hang(FLAILS);
    assert!(rising.until_picked_up(200).is_some());
    limp_in_hand(&rising);
}

#[test]
fn a_duck_that_is_put_down_is_ready_at_once() {
    let policy = still_policy();
    let held = || {
        let mut bench = lifted(&policy, [0.5, 0.0, 0.0]);
        bench.until_picked_up(50).unwrap();
        bench.steps(50);
        limp_in_hand(&bench);
        bench
    };
    // At rest it is down. Nothing moves until somebody asks for it.
    let mut rests = held();
    rests.put_down();
    rests.steps(34);
    limp_in_hand(&rests);
    // A nudge starts that anew.
    rests.gyro = [0.0, 0.2, 0.0];
    rests.steps(1);
    rests.gyro = [0.0; 3];
    rests.steps(34);
    limp_in_hand(&rests);
    rests.steps(1);
    let state = rests.duck.robot_state();
    assert_eq!((state.picked_up, state.limp, state.telemetry.limited_by.as_str(), rests.torques()), (false, true, "none", 0));
    rests.steps(200);
    assert_eq!(rests.torques(), 0);
    rests = rests.standing();
    assert!(!rests.duck.robot_state().picked_up);

    // Asked for, it need not wait so long, only be still.
    for (message, mode) in [(Message::Enable, WireMode::Stand), (Message::Skill(SkillRequest::StandUp), WireMode::Stand)] {
        let mut asked = held();
        asked.gyro = [0.0, 2.0, 0.0];
        asked.steps(1);
        assert_eq!(asked.say(message), Err(Refusal::Held(Hold::PickedUp)), "{message:?}");
        asked.steps(20);
        limp_in_hand(&asked);
        asked.put_down();
        asked.steps(5);
        limp_in_hand(&asked);
        assert_eq!(asked.say(message), Ok(()), "{message:?}");
        assert!(!asked.duck.robot_state().picked_up);
        asked.steps(80);
        assert_eq!((asked.duck.mode(), asked.duck.fault(), asked.torques(), asked.duck.robot_state().picked_up), (mode, None, SERVOS, false), "{message:?}");
    }
    // `Init` takes the pose wherever it is, so nothing can keep the duck from being used.
    let mut init = held();
    init.say(Message::Init).unwrap();
    init.steps(60);
    assert_eq!((init.duck.mode(), init.duck.hold(), init.torques(), init.duck.robot_state().picked_up), (WireMode::Idle, Hold::None, SERVOS, false));
    // And lifted again it is seen again.
    init.put_down();
    init.steps(10);
    init = init.standing();
    init.hang(FLAILS);
    assert!(init.until_picked_up(15).is_some());
}

#[test]
fn a_release_and_a_stop_come_before_the_hand() {
    let policy = still_policy();
    for (message, mode, fault) in [(Message::Relax, WireMode::Limp, None), (Message::EStop, WireMode::EmergencyStop, Some(Fault::EStop))] {
        // While the legs wave but do not tell yet, and in the hand.
        for steps in [2, 60] {
            let mut bench = lifted(&policy, [0.5, 0.0, 0.0]);
            bench.steps(steps);
            bench.say(message).unwrap();
            assert_eq!((bench.torques(), bench.duck.mode(), bench.duck.fault()), (0, mode, fault), "{message:?} without a step");
            bench.steps(50);
            assert_eq!((bench.torques(), bench.duck.mode(), bench.duck.fault()), (0, mode, fault), "{message:?} after {steps}");
            // Put down, a stop is still one.
            bench.put_down();
            bench.steps(50);
            assert!(!bench.duck.robot_state().picked_up);
            assert_eq!(bench.say(Message::Enable), if fault.is_some() { Err(Refusal::Stopped) } else { Ok(()) });
            bench.steps(60);
            assert_eq!(bench.torques(), if fault.is_some() { 0 } else { SERVOS });
            bench.say(Message::Init).unwrap();
            bench.steps(60);
            assert_eq!((bench.torques(), bench.duck.fault()), (SERVOS, None));
        }
    }
}

// ---- The IMU chip ----

/// An LSM6DSV16X: its registers and the words in its FIFO.
struct Chip {
    registers: [u8; 256],
    fifo: Vec<[u8; 7]>,
}

impl I2cRegBus for Chip {
    type Error = ();

    fn write_reg(&mut self, _addr: u8, reg: u8, data: &[u8]) -> Result<(), ()> {
        // The reset is over at once.
        self.registers[usize::from(reg)] = if reg == reg::CTRL3 { data[0] & !1 } else { data[0] };
        Ok(())
    }

    fn read_reg(&mut self, _addr: u8, reg: u8, buf: &mut [u8]) -> Result<(), ()> {
        if reg == reg::FIFO_TAG {
            let words = buf.len() / 7;
            buf.chunks_exact_mut(7).zip(self.fifo.drain(..words)).for_each(|(out, word)| out.copy_from_slice(&word));
            return Ok(());
        }
        self.registers[usize::from(reg::FIFO_STATUS1)] = self.fifo.len() as u8;
        buf.copy_from_slice(&self.registers[usize::from(reg)..][..buf.len()]);
        Ok(())
    }

    fn delay_us(&mut self, _us: u32) {}
}

#[test]
fn the_chip_on_the_body_gives_the_bodys_attitude() {
    let mut chip = Chip { registers: [0; 256], fifo: vec![] };
    chip.registers[usize::from(reg::WHO_AM_I)] = CHIP_ID;
    let lsm = Lsm6dsv16x::start(&mut chip, ADDR_LOW, &lsm6dsv16x::Config::default()).unwrap();
    // Mounted a quarter turn to the left: its x is the body's y, its y the body's -x.
    let half = std::f32::consts::FRAC_1_SQRT_2;
    let mount = BodyMount::after_tilt_check(Quaternion { w: half, x: 0.0, y: 0.0, z: half });
    let mut imu = LsmBodyImu::new(lsm, mount);
    assert_eq!(imu.poll(&mut chip, 1), Ok(None));
    // An older word, then the sensor turned by 60 degrees about its own x: 0x3800 is a half.
    let word = |x: u16| [0x13 << 3, x as u8, (x >> 8) as u8, 0, 0, 0, 0];
    chip.fifo = vec![word(0), word(0x3800)];
    // 1000 counts about the sensor's x, at 70 mdps each.
    chip.registers[usize::from(reg::GYRO_X_LOW)..][..2].copy_from_slice(&1000i16.to_le_bytes());
    let sample = imu.poll(&mut chip, 20_000).unwrap().unwrap();
    let gravity = lsm6dsv16x::projected_gravity(sample.rotation);
    let near = |got: [f32; 3], want: [f32; 3]| assert!(got.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-3), "{got:?} {want:?}");
    // About the body's y, so its nose is down.
    near(gravity, [0.866, 0.0, -0.5]);
    near(sample.gyro_rad_s, [0.0, 1.2217, 0.0]);
    assert_eq!(imu.poll(&mut chip, 40_000), Ok(Some(sample)), "nothing new: the old one with its old time");
    chip.registers[usize::from(reg::GYRO_X_LOW)..][..2].copy_from_slice(&[0; 2]);

    // And the whole duck on it: it stands, and stops once the chip gives nothing new.
    let policy = still_policy();
    let mut bench = Bench::new(Config::default()).load(PolicySlot::Walk, &policy);
    let mut run = |bench: &mut Bench, steps: usize, works: bool| {
        for _ in 0..steps {
            bench.now_us += TICK_US;
            if works {
                chip.fifo.push(word(0));
            }
            let sample = imu.poll(&mut chip, bench.now_us).unwrap();
            bench.duck.tick(bench.now_us, sample);
        }
    };
    bench.say(Message::Enable).unwrap();
    run(&mut bench, 60, true);
    assert_eq!(bench.duck.mode(), WireMode::Stand);
    run(&mut bench, 3, false);
    assert_eq!((bench.duck.fault(), bench.torques()), (Some(Fault::ImuLost), 0));
    assert_eq!(bench.duck.robot_state().telemetry.imu_stale, 3);
}

/// The registers 124 to 143 of the robot's `imu_to_dxl` board, as four reads in two boots brought them. The robot lay on its side, at rest.
const SAMPLES: [[u8; 20]; 4] = [
    [0xeb, 0xff, 0x15, 0, 0x07, 0, 0x91, 0xb6, 0x06, 0x39, 0x2a, 0xb9, 0x20, 0x0b, 0x94, 0xe2, 0x02, 0xfc, 0xbf, 0x03],
    [0xe1, 0xff, 0x14, 0, 0x0c, 0, 0x91, 0xb6, 0x06, 0x39, 0x2a, 0xb9, 0x18, 0x0b, 0x94, 0xe2, 0x03, 0xfc, 0xc7, 0x03],
    [0xef, 0xff, 0x14, 0, 0x0d, 0, 0x94, 0xb6, 0x01, 0x39, 0x2e, 0xb9, 0x52, 0x0b, 0xa4, 0xe2, 0x1f, 0xfc, 0xfc, 0x03],
    [0xe2, 0xff, 0x12, 0, 0x09, 0, 0x95, 0xb6, 0x01, 0x39, 0x2e, 0xb9, 0x57, 0x0b, 0xa5, 0xe2, 0x21, 0xfc, 0x04, 0x03],
];

/// A bus with nothing but the board on it.
struct Board {
    sample: [u8; 20],
    rx: VecDeque<u8>,
    /// Replies that get lost, and those that were asked for.
    lost: usize,
    asked: usize,
}

impl HalfDuplexSerial for Board {
    type Error = ();
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), ()> {
        assert_eq!(bytes[..12], [0xff, 0xff, 0xfd, 0, 200, 7, 0, READ, 124, 0, 20, 0]);
        self.asked += 1;
        if self.lost > 0 {
            self.lost -= 1;
        } else {
            self.rx.extend(packet(200, &[&[0x55, 0][..], &self.sample].concat()));
        }
        Ok(())
    }
    fn read_byte_timeout(&mut self, _: u32) -> Result<Option<u8>, ()> {
        Ok(self.rx.pop_front())
    }
    fn flush_rx(&mut self) -> Result<(), ()> {
        self.rx.clear();
        Ok(())
    }
}

#[test]
fn the_board_on_the_servo_bus_gives_the_bodys_attitude() {
    use lsm6dsv16x::projected_gravity;
    let mut line = DxlBus::new(Board { sample: SAMPLES[0], rx: VecDeque::new(), lost: 0, asked: 0 }, BusConfig::default());
    let mounted = |to_body| DxlBodyImu::new(BodyMount::after_tilt_check(to_body));
    let near = |got: [f32; 3], want: [f32; 3], most: f32| assert!(got.iter().zip(want).all(|(a, b)| (a - b).abs() < most), "{got:?} {want:?}");
    let count = |sample: &mut [u8; 20], seq: u16| sample[18..].copy_from_slice(&seq.to_le_bytes());

    for bytes in SAMPLES {
        let raw = RawSample::parse(&bytes);
        let g = raw.accel_g();
        let norm = g.iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!((norm - 0.991).abs() < 1e-3, "{norm}");
        let mut imu = mounted(LEVEL);
        // What the first look finds may be as old as the board.
        count(&mut line.serial_mut().sample, raw.seq.wrapping_sub(1));
        assert_eq!(imu.poll(&mut line.reader(), 1), Ok(None));
        line.serial_mut().sample = bytes;
        let sample = imu.poll(&mut line.reader(), 20_000).unwrap().unwrap();
        // At rest the accelerometer measures straight up. Another reading of the words is 6 degrees off.
        near(projected_gravity(sample.rotation), g.map(|v| -v / norm), 0.006);
        assert!((sample.feels_g - norm).abs() < 1e-6);
        assert!(sample.at_us == 20_000 && sample.gyro_rad_s.iter().all(|v| v.abs() < 0.01), "{sample:?}");
    }
    assert_eq!(RawSample::parse(&SAMPLES[2]), RawSample { gyro: [-17, 20, 13], rotation: [0xb694, 0x3901, 0xb92e], accel: [2898, -7516, -993], seq: 1020 });
    // 1000 counts are 17.5 degrees a second, and turn with the mounting like the attitude.
    let half = std::f32::consts::FRAC_1_SQRT_2;
    let mut turned = mounted(Quaternion { w: half, x: 0.0, y: 0.0, z: half });
    let mut sample = [0; 20];
    sample[..2].copy_from_slice(&1000i16.to_le_bytes());
    // By 60 degrees about the sensor's x, across the end of the count.
    sample[6..8].copy_from_slice(&0x3800u16.to_le_bytes());
    // The accelerometer's x, half a g.
    sample[12..14].copy_from_slice(&4096i16.to_le_bytes());
    sample[16] = 1;
    count(&mut sample, u16::MAX);
    line.serial_mut().sample = sample;
    assert_eq!(turned.poll(&mut line.reader(), 1), Ok(None));
    count(&mut line.serial_mut().sample, 1);
    let first = turned.poll(&mut line.reader(), 20_000).unwrap().unwrap();
    near(projected_gravity(first.rotation), [0.866, 0.0, -0.5], 1e-3);
    near(first.gyro_rad_s, [0.0, 0.305_43, 0.0], 1e-4);
    assert!((first.feels_g - 0.5).abs() < 1e-3);

    // What is not newer, or makes no sense, leaves the last one with its old time.
    let mut expect = |seq: u16, change: &dyn Fn(&mut [u8; 20]), now_us: u64, newer: bool| {
        let mut bytes = sample;
        count(&mut bytes, seq);
        change(&mut bytes);
        line.serial_mut().sample = bytes;
        let at_us = turned.poll(&mut line.reader(), now_us).unwrap().unwrap().at_us;
        assert_eq!(at_us == now_us, newer, "{seq} at {now_us}");
    };
    expect(1, &|_| {}, 40_000, false);
    expect(3, &|_| {}, 60_000, true);
    expect(5, &|b| b[6..8].copy_from_slice(&0x7e00u16.to_le_bytes()), 80_000, false);
    expect(7, &|b| b[6..10].copy_from_slice(&[0, 0x3b, 0, 0x3b]), 100_000, false);
    expect(9, &|b| b[..18].fill(0), 120_000, false);
    // The board has restarted: one look for its new count.
    expect(2, &|_| {}, 140_000, false);
    expect(4, &|_| {}, 160_000, true);

    // One lost reply costs nothing, two cost the sample.
    line.serial_mut().lost = 1;
    count(&mut line.serial_mut().sample, 6);
    line.serial_mut().asked = 0;
    assert_eq!(turned.poll(&mut line.reader(), 180_000).unwrap().unwrap().at_us, 180_000);
    line.serial_mut().lost = 2;
    assert_eq!(turned.poll(&mut line.reader(), 200_000), Err(DxlError::Timeout));
    assert_eq!(line.serial_mut().asked, 4);
}

/// Any packet could keep the watchdog of a servo that does not stop from tripping.
#[test]
fn nobody_reads_the_bus_while_a_stop_is_not_confirmed() {
    let mut bench = Bench::new(Config::default());
    assert!(bench.duck.bus_reader().is_none(), "nothing is known yet");
    bench.steps(1);
    assert!(bench.duck.bus_reader().is_some());
    bench.say(Message::Init).unwrap();
    for _ in 0..10 {
        bench.steps(1);
        assert!(bench.duck.bus_reader().is_some());
    }
    bench.servo(Servo::Beak, |s| s.stuck_on = true);
    bench.say(Message::EStop).unwrap();
    // Two more tries, the silence, and the try that ends it.
    for _ in 0..2 + 7 + 1 {
        assert!(bench.duck.bus_reader().is_none());
        bench.steps(1);
    }
    for _ in 0..40 {
        assert!(bench.duck.bus_reader().is_some() && !bench.duck.is_off());
        bench.steps(1);
    }
}

#[test]
fn late_steps_are_counted_and_the_state_goes_out() {
    let mut bench = Bench::new(Config::default());
    bench.steps(10);
    bench.now_us += 2 * TICK_US;
    bench.steps(1);
    let state = bench.duck.robot_state();
    assert_eq!(state.missed_ticks, 2);
    assert_eq!((state.battery_v, bench.duck.supply_v(), state.telemetry.motor_max_c), (0.0, 5.0, 30.0), "the servos do not see the battery");
    let mut out = [0; STATE_FRAME];
    let len = Message::State(state).encode_into(&mut out).unwrap();
    assert_eq!(Message::decode(&out[..len]), Ok(Some((Message::State(state), STATE_FRAME))));
}
