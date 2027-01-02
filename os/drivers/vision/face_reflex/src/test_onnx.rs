//! Writes small ONNX files and draws faces, for the tests.

use std::{format, vec, vec::Vec};

fn key(out: &mut Vec<u8>, mut value: u64) {
    while value > 127 {
        out.push(value as u8 | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

pub fn int(field: u64, value: i64) -> Vec<u8> {
    let mut out = vec![];
    key(&mut out, field << 3);
    key(&mut out, value as u64);
    out
}

pub fn bytes(field: u64, of: &[u8]) -> Vec<u8> {
    let mut out = vec![];
    key(&mut out, field << 3 | 2);
    key(&mut out, of.len() as u64);
    out.extend(of);
    out
}

/// A constant whose numbers are of the type `kind`, as their bytes.
pub fn raw(name: &str, kind: i64, dims: &[i64], raw: &[u8]) -> Vec<u8> {
    [dims.iter().flat_map(|dim| int(1, *dim)).collect(), int(2, kind), bytes(8, name.as_bytes()), bytes(9, raw)].concat()
}

pub fn floats(name: &str, dims: &[i64], values: &[f32]) -> Vec<u8> {
    raw(name, 1, dims, &values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>())
}

pub fn ints(name: &str, values: &[i64]) -> Vec<u8> {
    raw(name, 7, &[values.len() as i64], &values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>())
}

pub fn node(op: &str, from: &[&str], to: &str, attributes: &[(&str, &[i64])]) -> Vec<u8> {
    let mut out: Vec<u8> = from.iter().flat_map(|name| bytes(1, name.as_bytes())).collect();
    out.extend([bytes(2, to.as_bytes()), bytes(4, op.as_bytes())].concat());
    for (name, values) in attributes {
        out.extend(bytes(5, &[bytes(1, name.as_bytes()), values.iter().flat_map(|v| int(8, *v)).collect()].concat()));
    }
    out
}

fn value(name: &str, dims: &[i64]) -> Vec<u8> {
    let shape: Vec<u8> = dims.iter().flat_map(|dim| bytes(1, &int(1, *dim))).collect();
    [bytes(1, name.as_bytes()), bytes(2, &bytes(1, &bytes(2, &shape)))].concat()
}

/// A file whose one input is called `in`.
pub fn file(shape: &[i64], constants: &[Vec<u8>], nodes: &[Vec<u8>], outputs: &[&str]) -> Vec<u8> {
    let nodes = nodes.iter().map(|node| bytes(1, node));
    let rest = constants.iter().map(|tensor| bytes(5, tensor)).chain([bytes(11, &value("in", shape))]).chain(outputs.iter().map(|name| bytes(12, &value(name, &[]))));
    bytes(7, &nodes.chain(rest).collect::<Vec<_>>().concat())
}

/// A file with the real one's input and outputs that takes a red pixel at the first corner of a cell for a face as
/// large as the cell looks for.
pub fn red_finder() -> Vec<u8> {
    let (mut constants, mut nodes) = (vec![ints("pairs", &[1, -1, 2]), ints("fours", &[1, -1, 4])], vec![]);
    for (stride, sizes) in [(8i64, 3i64), (16, 2), (32, 2), (64, 3)] {
        let name = |what: &str| format!("{what}{stride}");
        // No face, then a face: red counts for it, and green and blue against it.
        let scores: Vec<f32> = (0..sizes).flat_map(|_| [-6., 3., 3., 6., -3., -3.]).collect();
        constants.extend([floats(&name("sw"), &[2 * sizes, 3, 1, 1], &scores), floats(&name("pw"), &[4 * sizes, 3, 1, 1], &vec![0.; 12 * sizes as usize])]);
        for (what, shape) in [("s", "pairs"), ("p", "fours")] {
            nodes.extend([
                node("Conv", &["in", &name(&format!("{what}w"))], &name(&format!("{what}c")), &[("strides", &[stride; 2])]),
                node("Transpose", &[&name(&format!("{what}c"))], &name(&format!("{what}t")), &[("perm", &[0, 2, 3, 1])]),
                node("Reshape", &[&name(&format!("{what}t")), shape], &name(what), &[]),
            ]);
        }
    }
    nodes.push(node("Concat", &["s8", "s16", "s32", "s64"], "scores", &[("axis", &[1])]));
    nodes.push(node("Concat", &["p8", "p16", "p32", "p64"], "places", &[("axis", &[1])]));
    file(&[1, 3, 240, 320], &constants, &nodes, &["scores", "places"])
}

/// A file of the real network, where it is installed.
pub fn installed(name: &str) -> Option<Vec<u8>> {
    let path = std::path::Path::new(&std::env::var_os("HOME")?).join(".makepad/weights/face/ultraface-rfb-320").join(name);
    std::fs::read(path).ok()
}

pub const INSTALLED: [&str; 2] = ["ultraface-rfb-320_raspberry_onnx_original.onnx", "ultraface-rfb-320_raspberry_onnx_optimized.onnx"];

/// A simple drawn face, no real one: skin, eyes, brows, nose and mouth. `open` is how far the mouth is open, 0 to 1.
pub fn draw(rgb: &mut [u8], width: usize, [cx, cy, size]: [f32; 3], open: f32) {
    for (i, pixel) in rgb.as_chunks_mut::<3>().0.iter_mut().enumerate() {
        let (u, v) = (((i % width) as f32 - cx) / size, ((i / width) as f32 - cy) / size);
        let round = |x: f32, y: f32, w: f32, h: f32| ((u - x) / w).powi(2) + ((v - y) / h).powi(2);
        let light = 1. - 0.35 * u.abs() - 0.1 * v;
        let mut paint = |color: [f32; 3]| *pixel = color.map(|c| c.clamp(0., 255.) as u8);
        if round(0., 0.75, 0.6, 0.22) < 1. { paint([60., 80., 130.]) }
        if round(0., -0.12, 0.46, 0.56) < 1. { paint([55., 38., 28.]) }
        if round(0., 0.05, 0.38, 0.52) < 1. { paint([222., 176., 150.].map(|c| c * light)) }
        for side in [-0.16, 0.16] {
            if round(side, -0.05, 0.085, 0.04) < 1. { paint([240., 238., 235.]) }
            if round(side, -0.05, 0.035, 0.04) < 1. { paint([40., 28., 22.]) }
            if round(side, -0.14, 0.1, 0.018) < 1. { paint([70., 48., 36.]) }
            if round(side * 0.25, 0.17, 0.022, 0.015) < 1. { paint([120., 80., 66.]) }
        }
        if round(0., 0.1, 0.03, 0.09) < 1. { paint([238., 196., 172.]) }
        if round(0., 0.31, 0.13, 0.035 + 0.05 * open) < 1. { paint([176., 82., 80.]) }
        if open > 0. && round(0., 0.31, 0.1, 0.055 * open) < 1. { paint([45., 15., 15.]) }
    }
}

/// Full-range BT.601, as the camera makes it: the light, then the colours.
pub fn nv12(rgb: &[u8], width: usize) -> (Vec<u8>, Vec<u8>) {
    let pixels = rgb.as_chunks::<3>().0;
    let by = |[r, g, b]: [u8; 3], k: [f32; 3]| f32::from(r) * k[0] + f32::from(g) * k[1] + f32::from(b) * k[2];
    let y = pixels.iter().map(|p| by(*p, [0.299, 0.587, 0.114]).round() as u8).collect();
    let uv = (0..pixels.len() / width / 2).flat_map(|row| (0..width / 2).map(move |x| row * 2 * width + x * 2)).flat_map(|at| {
        [[-0.168736, -0.331264, 0.5], [0.5, -0.418688, -0.081312]].map(|k| (128. + by(pixels[at], k)).round().clamp(0., 255.) as u8)
    }).collect();
    (y, uv)
}
