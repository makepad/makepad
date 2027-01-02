use super::*;
use crate::test_onnx::{bytes, draw, file, floats, installed, ints, node, nv12, raw, red_finder, INSTALLED};

fn run(net: &Net, input: &[f32]) -> Vec<f32> {
    let (mut buffers, mut panel) = net.scratch().unwrap();
    buffers[net.buffers[0]][..input.len()].copy_from_slice(input);
    net.run(&mut buffers, &mut panel);
    net.outputs.first().map_or(vec![], |(output, _)| net.value(&buffers, *output).to_vec())
}

fn result(file: &[u8], input: &[f32]) -> Vec<f32> {
    run(&Net::read(file).unwrap(), input)
}

/// Straight from the definition.
fn slow(input: &[f32], [channels, h, w]: [usize; 3], weights: &[f32], [made, looks_at, kh, kw]: [usize; 4], [stride, dilation, pad]: [usize; 3]) -> Vec<f32> {
    let groups = channels / looks_at;
    let side = |from: usize, k: usize| (from + 2 * pad - dilation * (k - 1) - 1) / stride + 1;
    let mut out = vec![];
    for i in 0..made {
        for y in 0..side(h, kh) {
            for x in 0..side(w, kw) {
                let mut sum = i as f32;
                for (c, ky, kx) in (0..looks_at).flat_map(|c| (0..kh).flat_map(move |ky| (0..kw).map(move |kx| (c, ky, kx)))) {
                    let (Some(at_y), Some(at_x)) = ((y * stride + ky * dilation).checked_sub(pad), (x * stride + kx * dilation).checked_sub(pad)) else { continue };
                    if at_y < h && at_x < w {
                        sum += weights[((i * looks_at + c) * kh + ky) * kw + kx] * input[((i / (made / groups) * looks_at + c) * h + at_y) * w + at_x];
                    }
                }
                out.push(sum);
            }
        }
    }
    out
}

fn noise(n: usize, by: usize) -> Vec<f32> {
    (0..n).map(|i| (i * by % 23) as f32 / 8. - 1.).collect()
}

#[test]
fn every_kind_of_convolution_is_worked_out_as_defined() {
    let forms = [
        (4, 3, [1, 1, 1]), (4, 3, [2, 1, 1]), (1, 3, [1, 1, 1]), (1, 3, [2, 1, 1]), (1, 3, [2, 1, 0]), (1, 3, [2, 2, 2]), (2, 3, [1, 3, 3]), (4, 3, [1, 5, 5]), (4, 3, [3, 1, 1]),
        (4, 3, [1, 2, 9]), (4, 1, [1, 1, 0]), (2, 1, [1, 1, 0]), (4, 1, [2, 1, 0]), (4, 2, [3, 2, 2]), (4, 1, [1, 1, 2]),
    ];
    for ((looks_at, kernel, form), [h, w], made) in forms.into_iter().flat_map(|form| [([7, 9], 8), ([8, 8], 4), ([6, 7], 12)].map(|(sides, made)| (form, sides, made))) {
        let channels = 4;
        let (input, weights) = (noise(channels * h * w, 7), noise(made * looks_at * kernel * kernel, 11));
        let dims = [made, looks_at, kernel, kernel];
        let bias: Vec<_> = (0..made).map(|i| i as f32).collect();
        if form[2] * 2 + h.min(w) <= form[1] * (kernel - 1) {
            continue;
        }
        let [stride, dilation, pad] = form.map(|v| v as i64);
        let conv = node("Conv", &["in", "w", "b"], "out", &[("group", &[(channels / looks_at) as i64]), ("strides", &[stride; 2]), ("dilations", &[dilation; 2]), ("pads", &[pad; 4])]);
        let net = file(&[1, 4, h as i64, w as i64], &[floats("w", &dims.map(|v| v as i64), &weights), floats("b", &[made as i64], &bias)], &[conv], &["out"]);
        let (fast, right) = (result(&net, &input), slow(&input, [channels, h, w], &weights, dims, form));
        assert_eq!(fast.len(), right.len(), "{form:?}");
        assert!(fast.iter().zip(&right).all(|(a, b)| (a - b).abs() < 1e-3), "{looks_at} {kernel} {form:?} {h}x{w}");
    }
}

#[test]
fn the_other_steps_make_boxes_out_of_channels() {
    let nodes = [
        node("Relu", &["in"], "r", &[]), node("Mul", &["in", "half"], "m", &[]), node("Add", &["r", "m"], "a", &[]),
        node("Transpose", &["a"], "t", &[("perm", &[0, 2, 3, 1])]), node("Reshape", &["t", "shape"], "s", &[]), node("Concat", &["s", "s"], "out", &[("axis", &[1])]),
    ];
    let net = Net::read(&file(&[1, 2, 1, 2], &[floats("half", &[1], &[0.5]), ints("shape", &[1, -1, 2])], &nodes, &["out"])).unwrap();
    let once = [1.5, 4.5, -1., 6.];
    assert_eq!(run(&net, &[1., -2., 3., 4.]), [once, once].concat());
    assert_eq!(net.outputs[0].1, [1, 4, 2]);
}

/// A value that is read late keeps its numbers, and those that are not share their memory.
#[test]
fn values_share_memory_only_once_nobody_reads_them() {
    let mut nodes = vec![node("Relu", &["in"], "v0", &[])];
    for i in 0..8 {
        nodes.push(node("Add", &[&format!("v{i}"), "in"], &format!("v{}", i + 1), &[]));
    }
    nodes.push(node("Relu", &["v8"], "late", &[]));
    nodes.push(node("Relu", &["v8"], "unread", &[]));
    nodes.push(node("Add", &["late", "v3"], "out", &[]));
    let net = Net::read(&file(&[1, 1, 1, 2], &[], &nodes, &["out", "v5"])).unwrap();
    let (mut buffers, mut panel) = net.scratch().unwrap();
    buffers[net.buffers[0]].copy_from_slice(&[1., -1.]);
    net.run(&mut buffers, &mut panel);
    // v(n) is n + 1 times the input above 0, and n times it below.
    assert_eq!(net.value(&buffers, net.outputs[0].0), [9. + 4., 0. - 3.]);
    assert_eq!(net.value(&buffers, net.outputs[1].0), [6., -5.]);
    assert!(net.buffer_lens.len() <= 6, "{:?}", net.buffers);
}

#[test]
fn weights_of_8_bits_become_the_floats_that_they_stand_for() {
    let nodes = [
        node("DequantizeLinear", &["q", "scale", "zero"], "w", &[("axis", &[0])]),
        node("QuantizeLinear", &["in", "s", "z"], "iq", &[]),
        node("DequantizeLinear", &["iq", "s", "z"], "id", &[]),
        node("Conv", &["id", "w"], "out", &[]),
    ];
    let with = |scales: &[f32], zeros: &[u8]| {
        let constants = [
            raw("q", 3, &[2, 1, 1, 1], &[10, (-20i8) as u8]), floats("scale", &[scales.len() as i64], scales), raw("zero", 3, &[zeros.len() as i64], zeros),
            floats("s", &[1], &[0.1]), raw("z", 2, &[1], &[128]),
        ];
        file(&[1, 1, 1, 1], &constants, &nodes, &["out"])
    };
    assert_eq!(result(&with(&[0.5, 0.25], &[0, 4]), &[2.]), [10., -12.]);
    assert_eq!(result(&with(&[0.5], &[0]), &[2.]), [10., -20.]);
    for (scales, zeros) in [(&[0.5, 0.25, 1.][..], &[0, 0, 0][..]), (&[0.5, 0.25], &[0]), (&[f32::MAX, 1.], &[0, 0])] {
        assert!(Net::read(&with(scales, zeros)).is_err(), "{scales:?}");
    }
}

#[test]
fn a_broken_or_hostile_file_is_an_error_and_never_a_panic() {
    let conv = |attributes: &[(&str, &[i64])]| node("Conv", &["in", "w"], "out", attributes);
    let weights = || floats("w", &[1, 1, 3, 3], &[1.; 9]);
    let good = file(&[1, 1, 5, 5], &[weights()], &[conv(&[("pads", &[1; 4])])], &["out"]);
    assert!(Net::read(&good).is_ok() && UltraFace::from_onnx(&good).is_err());
    let rounded = file(&[1, 1, 5, 5], &[raw("q", 3, &[2, 1, 1, 1], &[1, 2]), floats("s", &[2], &[1.; 2])],
        &[node("DequantizeLinear", &["q", "s"], "w", &[("axis", &[0])]), conv(&[])], &["out"]);
    assert!(Net::read(&rounded).is_ok());
    for good in [&good, &rounded] {
        for len in 0..good.len() {
            let _ = Net::read(&good[..len]);
            for flip in [1, 0x80, 0xff] {
                let mut bad = good.clone();
                bad[len] ^= flip;
                if let Ok(net) = Net::read(&bad) {
                    run(&net, &[]);
                }
            }
        }
    }
    for attributes in [&[("strides", &[0i64, 1][..])][..], &[("dilations", &[9, 9])], &[("pads", &[-1; 4])], &[("pads", &[i64::MAX; 4])], &[("group", &[0])], &[("group", &[2])]] {
        assert!(Net::read(&file(&[1, 1, 5, 5], &[weights()], &[conv(attributes)], &["out"])).is_err(), "{attributes:?}");
    }
    for shape in [&[1i64, 1, 1 << 40, 1 << 40][..], &[1, 1, -1, 5], &[1, 1, 0, 5], &[]] {
        assert!(Net::read(&file(shape, &[weights()], &[conv(&[])], &["out"])).is_err(), "{shape:?}");
    }
    for nodes in [vec![node("Loop", &["in"], "out", &[])], vec![node("Relu", &["out"], "out", &[])], vec![node("Reshape", &["in", "w"], "out", &[])], vec![]] {
        assert!(Net::read(&file(&[1, 1, 5, 5], &[weights()], &nodes, &["out"])).is_err());
    }
    // Too many steps, too much work and too much memory.
    let chain = |count: usize, op: &dyn Fn(&str, &str) -> Vec<u8>| -> Vec<Vec<u8>> {
        (0..count).map(|i| op(&if i == 0 { "in".into() } else { format!("v{i}") }, &if i + 1 == count { "out".into() } else { format!("v{}", i + 1) })).collect()
    };
    assert!(Net::read(&file(&[1, 1, 5, 5], &[], &chain(MOST_STEPS + 1, &|from, to| node("Relu", &[from], to, &[])), &["out"])).is_err());
    let heavy = (floats("w", &[1, 1, 64, 64], &[1.; 4096]), node("Conv", &["in", "w"], "out", &[("pads", &[32; 4])]));
    assert!(Net::read(&file(&[1, 1, 1000, 1000], &[heavy.0], &[heavy.1], &["out"])).is_err());
    let names: Vec<String> = (0..6).map(|i| format!("v{i}")).collect();
    let wide: Vec<_> = names.iter().map(|to| node("Add", &["in", "in"], to, &[])).collect();
    assert!(Net::read(&file(&[1, 1, 1000, 1000], &[], &wide, &names.iter().map(|name| &name[..]).collect::<Vec<_>>())).is_err());
    assert!(tensor(&floats("w", &[3], &[1., 2.])).is_err() && tensor(&floats("w", &[1], &[f32::NAN])).is_err());
    assert!(tensor(&[floats("w", &[1], &[1.]), bytes(5, &[1])].concat()).is_err(), "two kinds of numbers");
}

#[test]
fn cells_and_numbers_make_the_right_boxes() {
    let cells = cells();
    assert_eq!(cells.len(), 4420);
    assert_eq!(cells[0], [4. / 320., 4. / 240., 10. / 320., 10. / 240.]);
    assert_eq!(cells[4419], [288. / 320., 224. / 240., 0.8, 1.]);
    // Right on its cell, but for a quarter of its width.
    let face = face_at([0.5, 0.5, 0.2, 0.4], [0., 5.], [2.5, 0., 0., 0.]).unwrap();
    assert!(face.score > 0.99 && [face.x1, face.y1, face.x2, face.y2].iter().zip([0.45, 0.3, 0.65, 0.7]).all(|(a, b)| (a - b).abs() < 1e-6), "{face:?}");
    assert_eq!(face_at([0.5; 4], [1., 0.], [0.; 4]), None);
    assert_eq!(face_at([0.5; 4], [0., 0.845], [0.; 4]), None, "just below the least score");
    assert!(face_at([0.5; 4], [0., 0.85], [0.; 4]).is_some());
    assert_eq!(face_at([0.5; 4], [f32::NAN, 0.], [0.; 4]), None);
    assert_eq!(face_at([0.5; 4], [0., 9.], [0., 0., 1e9, 0.]), None);
    let at = |x: f32, score| FaceBox { x1: x, y1: 0.2, x2: x + 0.2, y2: 0.4, score };
    assert_eq!(*thin_out(&mut [at(0.1, 0.8), at(0.6, 0.75), at(0.12, 0.9), at(0.61, 0.71)]), [at(0.12, 0.9), at(0.6, 0.75)]);
    let mut crowd: Vec<_> = (0..20).map(|i| FaceBox { x1: i as f32 * 0.05, y1: 0., x2: i as f32 * 0.05 + 0.04, y2: 0.1, score: 0.7 + i as f32 * 0.01 }).collect();
    let kept = thin_out(&mut crowd);
    assert!(kept.len() == MAX_FACES && (kept[0].score - 0.89).abs() < 1e-6, "{kept:?}");
}

/// Both formats and any size of picture end in the same place.
#[test]
fn a_red_cell_is_found_in_rgb_and_nv12_of_any_size() {
    let finder = UltraFace::from_onnx(&red_finder()).unwrap();
    let mut scratch = finder.scratch().unwrap();
    for (width, height) in [(320, 240), (640, 480), (640, 360), (162, 122)] {
        let mut rgb = vec![127; width * height * 3];
        for (i, pixel) in rgb.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let (x, y) = (i % width * 320 / width, i / width * 240 / height);
            if (188..=196).contains(&x) && (92..=100).contains(&y) { *pixel = [250, 10, 10] }
        }
        let found = finder.detect_rgb(&rgb, width, height, &mut scratch);
        let (y, uv) = nv12(&rgb, width);
        let same = finder.detect_nv12(&y, &uv, width, height, &mut scratch);
        // Three grids have a cell that begins there. What they find lies around each other.
        assert_eq!((found.len(), same.len()), (4, 4), "{width}x{height} {found:?} {same:?}");
        for face in found.iter().chain(&*same) {
            let [x, y] = face.middle();
            assert!((196. ..=208.1).contains(&(x * 320.)) && (99.9..=112.1).contains(&(y * 240.)), "{face:?}");
        }
    }
    let grey = vec![127; 640 * 480 * 3 / 2];
    assert!(finder.detect_nv12(&grey[..640 * 480], &grey[640 * 480..], 640, 480, &mut scratch).is_empty());
    // Sizes that are not true, and another network's memory.
    for (width, height) in [(0, 0), (640, 479), (641, 480), (usize::MAX, 2), (1 << 40, 1 << 40)] {
        assert!(finder.detect_nv12(&grey[..640 * 480], &grey[640 * 480..], width, height, &mut scratch).is_empty());
        assert!(finder.detect_rgb(&grey, width, height, &mut scratch).is_empty());
    }
    scratch.buffers.pop();
    assert!(finder.detect_rgb(&[250; 12], 2, 2, &mut scratch).is_empty());
}

#[test]
fn nv12_gives_the_colours_of_rgb() {
    let colours = [[250, 10, 10], [10, 250, 10], [10, 10, 250], [255, 255, 255], [0, 0, 0], [222, 176, 150]];
    for colour in colours {
        let rgb: Vec<u8> = [colour; 16].concat();
        let (y, uv) = nv12(&rgb, 4);
        let mut finder = UltraFace::from_onnx(&red_finder()).unwrap();
        // As one more output the picture keeps its memory.
        finder.net.outputs.push((0, vec![]));
        (finder.net.buffers, finder.net.buffer_lens) = (vec![], vec![]);
        finder.net.share_buffers();
        let mut scratch = finder.scratch().unwrap();
        let mut picture = |is_rgb: bool| {
            if is_rgb { finder.detect_rgb(&rgb, 4, 4, &mut scratch) } else { finder.detect_nv12(&y, &uv, 4, 4, &mut scratch) };
            [0, 1, 2].map(|c| finder.picture(&mut scratch)[c * PIXELS + 100] * 128. + 127.)
        };
        let (a, b) = (picture(true), picture(false));
        assert!(a.iter().zip(b).zip(colour).all(|((a, b), c)| (a - f32::from(c)).abs() < 0.01 && (a - b).abs() < 3.), "{a:?} {b:?}");
    }
}

/// Both files of the real network, where they are installed. The one with 8 bit weights finds the same.
#[test]
fn the_installed_network_finds_a_drawn_face_where_it_is() {
    for name in INSTALLED {
        let Some(file) = installed(name) else {
            std::println!("{name}: NOT INSTALLED, not tried");
            continue;
        };
        let finder = UltraFace::from_onnx(&file).unwrap();
        let mut scratch = finder.scratch().unwrap();
        let (width, height) = (640, 480);
        let mut rgb = vec![127; width * height * 3];
        assert!(finder.detect_rgb(&rgb, width, height, &mut scratch).is_empty());
        draw(&mut rgb, width, [400., 200., 200.], 0.);
        let (y, uv) = nv12(&rgb, width);
        let start = std::time::Instant::now();
        let same = finder.detect_nv12(&y, &uv, width, height, &mut scratch);
        let took = start.elapsed();
        for faces in [finder.detect_rgb(&rgb, width, height, &mut scratch), same] {
            assert_eq!(faces.len(), 1, "{faces:?}");
            let [x, y] = faces[0].middle();
            assert!((x - 400. / 640.).abs() < 0.05 && (y - 210. / 480.).abs() < 0.08, "{faces:?}");
        }
        std::println!("{name}: {:?} in {took:?}, {} floats of memory in {} buffers", same[0], finder.net.buffer_lens.iter().sum::<usize>(), finder.net.buffer_lens.len());
    }
}
