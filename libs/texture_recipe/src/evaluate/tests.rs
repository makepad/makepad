use super::*;

fn varied(node: Node, inputs: &[Option<Buffer>], label: &str) {
    let out = eval_node(&node, inputs, 63);
    let values: Vec<f32> = match out { Buffer::Field(v) => v, Buffer::Color(v) => v.into_iter().map(|c| c[0]).collect() };
    assert!(values.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)), "{label}: finite 0..1 output");
    let (lo, hi) = values.iter().fold((1.0f32, 0.0f32), |(lo, hi), &v| (lo.min(v), hi.max(v)));
    assert!(hi - lo > 1.0 / 255.0, "{label}: nonconstant output {lo}..{hi}");
}

#[test]
fn every_generator_and_operator_has_bounded_useful_output() {
    let a = eval_node(&Node::Noise { kind: Noise::Fbm, scale: 5, octaves: 3, seed: 7 }, &[], 63);
    let b = eval_node(&Node::Gradient([0.3, 0.7]), &[], 63);
    let inputs = vec![Some(a), Some(b), Some(Buffer::Color(vec![[0.1, 0.2, 0.3]; 63 * 63])), Some(Buffer::Color(vec![[0.9, 0.6, 0.4]; 63 * 63]))];
    for kind in [Noise::Value, Noise::Perlin, Noise::Fbm, Noise::Worley] {
        varied(Node::Noise { kind, scale: 5, octaves: 3, seed: 17 }, &[], &format!("noise {kind:?}"));
    }
    for kind in [Cells::Bricks, Cells::Tiles, Cells::Planks, Cells::Hex, Cells::Voronoi] {
        for channel in [Channel::Height, Channel::Id, Channel::Edge] {
            varied(Node::Cells { kind, count: [4, 6], gap: 0.04, bevel: 0.3, jitter: 0.4, seed: 31, channel }, &[], &format!("cells {kind:?} {channel:?}"));
        }
    }
    for node in [
        Node::Gradient([0.0, 1.0]), Node::Speckle { density: 0.5, size: 0.06, seed: 31 },
        Node::Scratches { count: 12, length: 0.4, seed: 31 }, Node::Drips { count: 12, length: 0.4, seed: 31 },
        Node::Cracks { scale: 5, width: 0.08, seed: 31 },
        Node::Levels { a: 0, lo: 0.2, hi: 0.8, gamma: 1.3 }, Node::Invert(0), Node::Threshold { a: 0, at: 0.5, soft: 0.1 },
        Node::Warp { a: 0, by: 1, amount: 0.1 }, Node::Blur { a: 0, radius: 0.04 }, Node::SlopeBlur { a: 0, by: 1, amount: 0.05 },
        Node::Colorize { a: 0, ramp: vec![(0.0, [0.1; 3]), (0.5, [0.4; 3]), (1.0, [0.9; 3])] },
        Node::MixColor { a: 2, b: 3, mask: 0 },
    ] { let label = format!("{node:?}"); varied(node, &inputs, &label); }
    for mode in [Blend::Mix, Blend::Add, Blend::Multiply, Blend::Max, Blend::Min, Blend::Overlay, Blend::Height] {
        varied(Node::Blend { a: 0, b: 1, mode, amount: 0.4, mask: Some(0) }, &inputs, &format!("blend {mode:?}"));
    }
    match eval_node(&Node::Const(0.37), &[], 63) { Buffer::Field(v) => assert!(v.iter().all(|&v| v == 0.37), "const preserves its value"), _ => panic!("const type") }
    match eval_node(&Node::Color([0.1, 0.2, 0.3]), &[], 63) { Buffer::Color(v) => assert!(v.iter().all(|&v| v == [0.1, 0.2, 0.3]), "constant colour"), _ => panic!("color type") }
}

fn program(node: Node) -> Program {
    Program { size: 64, seed: 7, nodes: vec![node, Node::Colorize { a: 0, ramp: vec![(0.0, [0.0; 3]), (1.0, [1.0; 3])] }],
        outputs: Some(Outputs { base_color: 1, height: 0, roughness: 0, alpha: None, normal_strength: 1.0 }), ageing: [0.0; 4] }
}

#[test]
fn deterministic_tiles_wrap_and_preserve_authored_channels() {
    let noise = Node::Noise { kind: Noise::Fbm, scale: 5, octaves: 3, seed: 7 };
    let mut blurred = program(noise.clone());
    blurred.nodes.push(Node::Blur { a: 0, radius: 0.04 });
    blurred.outputs.as_mut().unwrap().height = 2;
    for p in [program(noise), program(Node::Cells { kind: Cells::Bricks, count: [4, 6], gap: 0.04, bevel: 0.3, jitter: 0.2, seed: 3, channel: Channel::Height }), blurred] {
        let a = p.evaluate().unwrap();
        let serial = p.evaluate_reference(&mut |_| {}).unwrap();
        assert_eq!(a, serial, "optimized program preserves single-threaded bytes");
        for (label, bytes) in [("albedo/height", &a.albedo), ("normal/roughness", &a.normal)] {
            for i in 0..64 { for channel in 0..4 {
                let x0 = bytes[(i * 64) * 4 + channel];
                let x1 = bytes[(i * 64 + 63) * 4 + channel];
                let y0 = bytes[i * 4 + channel];
                let y1 = bytes[(63 * 64 + i) * 4 + channel];
                assert!(x0.abs_diff(x1) <= 1 && y0.abs_diff(y1) <= 1, "{label}: opposite edges within 1/255");
            } }
        }
    }
    let mut p = program(Node::Const(0.2));
    p.nodes.push(Node::Const(0.8));
    p.outputs.as_mut().unwrap().roughness = 2;
    let set = p.evaluate().unwrap();
    assert!(set.albedo.chunks_exact(4).all(|v| v[3] == 51), "height is not equalized");
    assert!(set.normal.chunks_exact(4).all(|v| v == [128, 128, 255, 204]), "flat normals and direct roughness alpha");
}

#[test]
fn authored_coverage_packs_independently_and_keys_the_graph() {
    let mut p = Program::new(32, 3);
    let noise = rec(&mut p, "noise", [options([("scale", num(5.0))])]);
    let white = rec(&mut p, "color", [rgb(0xffffff)]);
    let out = |p: &mut Program, alpha: Option<Value>| {
        let mut pairs = vec![("base_color".to_string(), white.clone()), ("height".into(), noise.clone()), ("roughness".into(), num(0.62))];
        pairs.extend(alpha.map(|a| ("alpha".into(), a)));
        p.record("out", &[Value::Object(pairs)])
    };
    out(&mut p, None).unwrap();
    let opaque = p.clone();
    assert_eq!(opaque.evaluate().unwrap().model_alpha, None, "no plane unless authored");
    out(&mut p, Some(num(0.5))).unwrap();
    let half = p.evaluate().unwrap();
    assert!(half.model_alpha.as_ref().unwrap().iter().all(|&a| a == 128));
    assert_ne!(p.hash(), opaque.hash());
    let cut = rec(&mut p, "threshold", [noise.clone(), options([("at", num(0.47)), ("soft", num(0.03))])]);
    out(&mut p, Some(cut)).unwrap();
    let a = p.evaluate().unwrap();
    assert_eq!(a, p.evaluate_reference(&mut |_| {}).unwrap(), "both packers agree");
    assert_eq!(a.albedo, half.albedo, "coverage leaves height alone");
    assert_eq!(a.normal, half.normal, "coverage leaves roughness alone");
    let plane = a.model_alpha.unwrap();
    assert!(plane.iter().any(|&v| v < 64) && plane.iter().any(|&v| v > 192), "varied coverage");
    for i in 0..32 {
        assert_eq!(plane[i * 32], plane[i * 32 + 31], "columns close the tile");
        assert_eq!(plane[i], plane[31 * 32 + i], "rows close the tile");
    }
    let before = p.nodes.len();
    for bad in [num(1.5), Value::Color(1), Value::Field(999)] {
        assert!(out(&mut p, Some(bad)).unwrap_err().contains("alpha"));
    }
    assert_eq!(p.nodes.len(), before, "a failed out records no constant");
}

#[test]
fn shared_cell_channels_and_row_noise_match_the_serial_evaluator() {
    for kind in [Cells::Bricks, Cells::Tiles, Cells::Planks, Cells::Hex, Cells::Voronoi] {
        let cells = |channel| Node::Cells { kind, count: [4, 6], gap: 0.04, bevel: 0.3, jitter: 0.4, seed: 31, channel };
        let mut p = Program { size: 16, seed: 31, nodes: vec![
            cells(Channel::Height), cells(Channel::Id), cells(Channel::Edge),
            Node::Colorize { a: 1, ramp: vec![(0.0, [0.1, 0.2, 0.3]), (1.0, [0.8, 0.7, 0.6])] },
        ], outputs: Some(Outputs { base_color: 3, height: 0, roughness: 2, alpha: None, normal_strength: 1.0 }), ageing: [0.0; 4] };
        // Every output live, then id only (no Voronoi border needed), then
        // height/edge sharing. A dead dependency chain must also be skipped.
        p.nodes.push(Node::Noise { kind: Noise::Fbm, scale: 5, octaves: 3, seed: 17 });
        p.nodes.push(Node::Invert(4));
        for (height, roughness) in [(0, 2), (1, 1), (2, 0)] {
            let out = p.outputs.as_mut().unwrap();
            out.height = height; out.roughness = roughness;
            assert_eq!(p.evaluate().unwrap(), p.evaluate_reference(&mut |_| {}).unwrap(), "{kind:?}: cell channels share identical geometry");
        }
    }
    for kind in [Noise::Value, Noise::Perlin, Noise::Fbm, Noise::Worley] {
        let p = program(Node::Noise { kind, scale: 5, octaves: 6, seed: u32::MAX });
        assert_eq!(p.evaluate().unwrap(), p.evaluate_reference(&mut |_| {}).unwrap(), "{kind:?}: row-cached lattice preserves bytes including octave cutoff and seed wrapping");
    }
}

fn options<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    Value::Object(pairs.into_iter().map(|(key, value)| (key.into(), value)).collect())
}

fn num(value: f64) -> Value { Value::Number(value) }
fn text(value: &str) -> Value { Value::Text(value.into()) }
fn rgb(hex: u32) -> Value {
    Value::Rgb([(hex >> 16 & 255) as f32 / 255.0, (hex >> 8 & 255) as f32 / 255.0, (hex & 255) as f32 / 255.0])
}
fn rec<const N: usize>(p: &mut Program, method: &str, args: [Value; N]) -> Value {
    p.record(method, &args).unwrap()
}
fn channel(cells: &Value, name: &str) -> Value {
    let Value::Object(channels) = cells else { panic!("cells result") };
    channels.iter().find(|(key, _)| key == name).unwrap().1.clone()
}
fn ramp(p: &mut Program, field: &Value, stops: &[(f64, u32)]) -> Value {
    rec(p, "colorize", [field.clone(), Value::List(stops.iter().map(|&(at, color)| Value::List(vec![num(at), rgb(color)])).collect())])
}
fn blend(p: &mut Program, a: &Value, b: &Value, mode: &str, amount: f64) -> Value {
    rec(p, "blend", [a.clone(), b.clone(), options([("mode", text(mode)), ("amount", num(amount))])])
}
fn out(p: &mut Program, c: Value, h: Value, r: Value, strength: f64) {
    rec(p, "out", [options([("base_color", c), ("height", h), ("roughness", r), ("normal_strength", num(strength))])]);
}

#[test]
fn spatial_stages_retain_shared_inputs_without_recomputing_them() {
    let mut p = Program::new(16, 7);
    let cells = rec(&mut p, "cells", [options([("kind", text("hex")), ("count", Value::Vector([2.0, 4.0]))])]);
    let a = rec(&mut p, "noise", [options([("kind", text("value")), ("scale", num(3.0))])]);
    let b = rec(&mut p, "noise", [options([("kind", text("fbm")), ("scale", num(2.0)), ("octaves", num(3.0))])]);
    let source = blend(&mut p, &a, &channel(&cells, "height"), "mix", 0.5);
    let blurred = rec(&mut p, "blur", [source, num(0.2)]);
    let warped = rec(&mut p, "warp", [blurred, b.clone(), num(0.3)]);
    let slope = rec(&mut p, "slope_blur", [warped.clone(), a.clone(), num(0.1)]);
    let h = blend(&mut p, &slope, &a, "multiply", 0.4);
    let c = ramp(&mut p, &warped, &[(0.0, 0x221100), (1.0, 0xaaccff)]);
    let tint = ramp(&mut p, &channel(&cells, "id"), &[(0.0, 0x335544), (1.0, 0xffccaa)]);
    let c = rec(&mut p, "mix_color", [c, tint, channel(&cells, "edge")]);
    out(&mut p, c, h, b, 0.9);
    assert_eq!(p.evaluate().unwrap(), p.evaluate_reference(&mut |_| {}).unwrap(), "shared ancestors, transposed warp, wrapped filters and outputs across stages");
}

#[test]
fn periodic_generators_and_filters_agree_at_the_mathematical_boundary() {
    for i in 0..17 {
        let t = i as f32 / 16.0;
        assert!((value_noise(0.0, t, 5, 7) - value_noise(1.0, t, 5, 7)).abs() < 1.0 / 255.0);
        assert!((gnoise(t, 0.0, 5, 7) - gnoise(t, 1.0, 5, 7)).abs() < 1.0 / 255.0);
        for hex in [false, true] {
            for (a, b) in [(cellular(0.0, t, [4, 6], 0.3, 7, hex, true), cellular(1.0, t, [4, 6], 0.3, 7, hex, true)),
                (cellular(t, 0.0, [4, 6], 0.3, 7, hex, true), cellular(t, 1.0, [4, 6], 0.3, 7, hex, true))] {
                assert!((a.0 - b.0).abs() < 1.0 / 255.0 && (a.1 - b.1).abs() < 1.0 / 255.0 && a.2 == b.2, "Voronoi/hex distance, border and id period");
            }
        }
        for kind in [Cells::Tiles, Cells::Bricks, Cells::Planks] {
            for (a, b) in [(rectangular(0.0, t, kind, [4, 6], 0.3, 7), rectangular(1.0, t, kind, [4, 6], 0.3, 7)),
                (rectangular(t, 0.0, kind, [4, 6], 0.3, 7), rectangular(t, 1.0, kind, [4, 6], 0.3, 7))] {
                assert!((a.0 - b.0).abs() < 1.0 / 255.0 && (a.1 - b.1).abs() < 1.0 / 255.0, "{kind:?}: profile and id period");
            }
        }
    }
    let n = 11;
    let a: Vec<f32> = (0..n * n).map(|i| rnd((i % n) as i32, (i / n) as i32, 7)).collect();
    for radius in [0.0, 0.2, 1.0] {
        let got = blur(&a, n, radius);
        let r = (radius * n as f32).round() as i64;
        for y in 0..n { for x in 0..n {
            let mut expected = 0.0f64;
            for dy in -r..=r { for dx in -r..=r { expected += a[wrap(y as i64 + dy, n) * n + wrap(x as i64 + dx, n)] as f64; } }
            expected /= ((2 * r + 1) * (2 * r + 1)) as f64;
            assert!((got[y * n + x] - expected as f32).abs() < 1e-6, "separable filter matches wrapped kernel");
        } }
        assert_eq!(sample(&got, n, 0.0, 3.25), sample(&got, n, n as f32, 3.25), "blurred field x period");
        assert_eq!(sample(&got, n, 4.25, 0.0), sample(&got, n, 4.25, n as f32), "blurred field y period");
    }
}

#[test]
fn recording_retains_integer_seeds_and_rejects_invalid_handles() {
    let mut p = Program::new(64, 1);
    p.record("noise", &[Value::Object(vec![("seed".into(), Value::Number(u32::MAX as f64))])]).unwrap();
    assert!(matches!(p.nodes[0], Node::Noise { seed: u32::MAX, .. }), "all 32 seed bits survive recording");
    let before = p.nodes.len();
    let error = p.record("invert", &[Value::Color(0)]).unwrap_err();
    assert!(error.contains("invert: a:"), "type errors name method and argument");
    assert_eq!(p.nodes.len(), before, "a failed method does not append a partial node");
}
