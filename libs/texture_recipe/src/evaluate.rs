use super::*;
use crate::noise::{gnoise, q8, rnd, GradientRow};
use makepad_math::deterministic as gm;

mod rows;

/// One synthesised set, RGBA8 row-major, `size` x `size`.
#[derive(Clone, Debug, PartialEq)]
pub struct TextureSet {
    pub size: u32,
    /// sRGB colour; alpha = height (raised features high).
    pub albedo: Vec<u8>,
    /// Tangent-space normal RGB, glTF convention (+X = +U, +Y = up the image).
    /// Alpha = roughness offset: 0.5 is the material factor, full range ±0.35.
    /// Texture builders store their authored roughness field directly here
    /// with factor 0.5; the current shader maps it to dry roughness 0.15..0.85.
    pub normal: Vec<u8>,
    /// Authored coverage, one byte per texel; only models' base colour reads it.
    pub model_alpha: Option<Vec<u8>>,
}

/// Runs every index of `0..count` once, in any order, and returns when all are
/// done: how a host lends its thread pool to an evaluation.
pub type Run<'a> = dyn Fn(usize, &(dyn Fn(usize) + Sync)) + 'a;

/// [`Run`] on the calling thread.
pub fn run_inline(count: usize, work: &(dyn Fn(usize) + Sync)) { (0..count).for_each(work); }

/// What an evaluation has just finished, for a host that times it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage { Synthesized, Packed }

pub(crate) fn for_each_mut<T: Send>(run: &Run, items: &mut [T], f: impl Fn(&mut T) + Sync) {
    // Each index is claimed once; the lock only hands over its borrow.
    let slots: Vec<_> = items.iter_mut().map(|item| std::sync::Mutex::new(Some(item))).collect();
    run(slots.len(), &|index| {
        let item = slots[index].lock().unwrap().take().expect("each index runs once");
        f(item);
    });
}

enum Buffer { Field(Vec<f32>), Color(Vec<[f32; 3]>) }
fn field(buffers: &[Option<Buffer>], index: usize) -> &[f32] {
    match buffers[index].as_ref().expect("live input") { Buffer::Field(v) => v, _ => unreachable!("validated field") }
}
fn color(buffers: &[Option<Buffer>], index: usize) -> &[[f32; 3]] {
    match buffers[index].as_ref().expect("live input") { Buffer::Color(v) => v, _ => unreachable!("validated colour") }
}
fn mix(a: f32, b: f32, t: f32) -> f32 { a + (b - a) * t }
fn smooth(lo: f32, hi: f32, x: f32) -> f32 {
    if hi <= lo { return if x >= hi { 1.0 } else { 0.0 }; }
    let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}
fn wrap(i: i64, n: usize) -> usize { i.rem_euclid(n as i64) as usize }
fn sample(a: &[f32], n: usize, x: f32, y: f32) -> f32 {
    let (fx, fy) = (x.floor(), y.floor());
    let (x0, x1, y0, y1) = (wrap(fx as i64, n), wrap(fx as i64 + 1, n), wrap(fy as i64, n), wrap(fy as i64 + 1, n));
    mix(mix(a[y0 * n + x0], a[y0 * n + x1], x - fx), mix(a[y1 * n + x0], a[y1 * n + x1], x - fx), y - fy)
}

fn value_noise(u: f32, v: f32, p: i32, seed: u32) -> f32 {
    let (x, y) = (u * p as f32, v * p as f32);
    let (ix, iy) = (x.floor() as i32, y.floor() as i32);
    let fade = |t: f32| t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
    let at = |x: i32, y: i32| rnd(x.rem_euclid(p), y.rem_euclid(p), seed);
    mix(mix(at(ix, iy), at(ix + 1, iy), fade(x - ix as f32)), mix(at(ix, iy + 1), at(ix + 1, iy + 1), fade(x - ix as f32)), fade(y - iy as f32))
}

/// Nearest feature and exact distance to its Voronoi border. Five by five
/// candidates cover jittered unit lattice cells (including rectangular seams).
fn cellular(u: f32, v: f32, count: [u32; 2], jitter: f32, seed: u32, hex: bool, border: bool) -> (f32, f32, f32) {
    let row_height = if hex { 0.866_025_4 } else { 1.0 };
    let (x, y) = (u * count[0] as f32, v * count[1] as f32 * row_height);
    let (ix, iy) = (x.floor() as i64, (y / row_height).floor() as i64);
    let point = |cx: i64, cy: i64| {
        let (hx, hy) = (cx.rem_euclid(count[0] as i64) as i32, cy.rem_euclid(count[1] as i64) as i32);
        let shift = if hex { cy.rem_euclid(2) as f32 * 0.5 } else { 0.0 };
        [cx as f32 + 0.5 + shift + (rnd(hx, hy, seed ^ 0x51ed) - 0.5) * jitter,
            (cy as f32 + 0.5 + (rnd(hx, hy, seed ^ 0xa2c3) - 0.5) * jitter) * row_height]
    };
    let (mut nearest, mut distance, mut id) = ([0.0; 2], f32::MAX, 0.0);
    let mut points = [[0.0; 2]; 25];
    for dy in -2..=2 { for dx in -2..=2 {
        let p = point(ix + dx, iy + dy);
        points[((dy + 2) * 5 + dx + 2) as usize] = p;
        let d = (p[0] - x) * (p[0] - x) + (p[1] - y) * (p[1] - y);
        if d < distance {
            distance = d; nearest = p;
            id = rnd((ix + dx).rem_euclid(count[0] as i64) as i32, (iy + dy).rem_euclid(count[1] as i64) as i32, seed);
        }
    } }
    if !border { return (gm::sqrt(distance), 0.0, id); }
    let mut edge = f32::MAX;
    for p in points {
        let (vx, vy) = (p[0] - nearest[0], p[1] - nearest[1]);
        let len = vx * vx + vy * vy;
        if len > 1e-10 {
            let border = ((p[0] - x) * (p[0] - x) + (p[1] - y) * (p[1] - y) - distance) / (2.0 * gm::sqrt(len));
            edge = edge.min(border);
        }
    }
    (gm::sqrt(distance), (edge * 2.0).clamp(0.0, 1.0), id)
}

fn rectangular(u: f32, v: f32, kind: Cells, count: [u32; 2], jitter: f32, seed: u32) -> (f32, f32) {
    let (x, y) = (u * count[0] as f32, v * count[1] as f32);
    let ny = count[1] as i64;
    let nx = count[0] as i64;
    let yline = |j: i64| j as f32 + (rnd(0, j.rem_euclid(ny) as i32, seed ^ 13) - 0.5) * jitter * 0.5;
    let mut row = y.floor() as i64;
    if y < yline(row) { row -= 1; } else if y >= yline(row + 1) { row += 1; }
    let row_id = row.rem_euclid(ny) as i32;
    let shift = match kind { Cells::Bricks => row.rem_euclid(2) as f32 * 0.5, Cells::Planks => rnd(row_id, 0, seed ^ 19), _ => 0.0 };
    let x = x + shift;
    let xline = |i: i64| i as f32 + (rnd(i.rem_euclid(nx) as i32, row_id, seed ^ 17) - 0.5) * jitter * 0.5;
    let mut col = x.floor() as i64;
    if x < xline(col) { col -= 1; } else if x >= xline(col + 1) { col += 1; }
    let tx = (x - xline(col)) / (xline(col + 1) - xline(col));
    let ty = (y - yline(row)) / (yline(row + 1) - yline(row));
    let edge = 2.0 * tx.min(1.0 - tx).min(ty.min(1.0 - ty));
    (edge.clamp(0.0, 1.0), rnd(col.rem_euclid(nx) as i32, row_id, seed))
}

/// A separable periodic box filter. Sliding f64 sums give O(1) work per
/// texel per pass, independent of radius; only one temporary tile is needed.
fn blur(a: &[f32], n: usize, radius: f32) -> Vec<f32> {
    let r = (radius * n as f32).round() as i64;
    if r == 0 { return a.to_vec(); }
    let mut temp = vec![0.0; n * n];
    let mut out = vec![0.0; n * n];
    blur_pass(a, &mut temp, n, r, false);
    blur_pass(&temp, &mut out, n, r, true);
    out
}

fn blur_pass(src: &[f32], dst: &mut [f32], n: usize, r: i64, vertical: bool) {
    let index = |line: usize, pos: i64| if vertical { wrap(pos, n) * n + line } else { line * n + wrap(pos, n) };
    let inv = 1.0 / (2 * r + 1) as f64;
    for line in 0..n {
        let mut sum: f64 = (-r..=r).map(|j| src[index(line, j)] as f64).sum();
        for pos in 0..n as i64 {
            dst[index(line, pos)] = ((sum * inv) as f32).clamp(0.0, 1.0);
            sum += src[index(line, pos + r + 1)] as f64 - src[index(line, pos - r)] as f64;
        }
    }
}

/// Rasterise only the pixels each stroke touches, with wrapped destinations.
/// Cost is O(count * length * n * width_in_pixels^2), rather than count per texel.
fn strokes(n: usize, count: u32, length: f32, seed: u32, drips: bool) -> Vec<f32> {
    let mut out = vec![0.0f32; n * n];
    for k in 0..count {
        let x = rnd(k as i32, 0, seed) * n as f32;
        let y = rnd(k as i32, 1, seed) * n as f32;
        let len = length * (0.4 + 0.6 * rnd(k as i32, 2, seed)) * n as f32;
        let angle = rnd(k as i32, 3, seed) * std::f32::consts::TAU;
        let direction = if drips { [0.0, 1.0] } else { [gm::cos(angle), gm::sin(angle)] };
        let steps = (len * 2.0).ceil() as usize;
        if steps == 0 { continue; }
        for step in 0..=steps {
            let t = step as f32 / steps as f32;
            let radius = (if drips { 0.004 * (1.0 - t * 0.7) } else { 0.0015 }) * n as f32 + 0.5;
            let px = x + direction[0] * len * t;
            let py = y + direction[1] * len * t;
            let r = radius.ceil() as i64;
            for dy in -r..=r { for dx in -r..=r {
                let (sx, sy) = (px.floor() as i64 + dx, py.floor() as i64 + dy);
                let dist = gm::sqrt((sx as f32 - px) * (sx as f32 - px) + (sy as f32 - py) * (sy as f32 - py));
                let ink = (1.0 - smooth(radius * 0.2, radius, dist)) * if drips { 1.0 - t * 0.65 } else { 1.0 };
                let index = wrap(sy, n) * n + wrap(sx, n);
                out[index] = out[index].max(ink);
            } }
        }
    }
    out
}

// Monomorphise each point operation and hoist the row coordinate. The
// previous dyn Fn grid dispatched and recomputed integer row/column per pixel.
fn grid(n: usize, f: impl Fn(usize, usize, f32, f32) -> f32 + Sync) -> Buffer {
    let mut out = vec![0.0; n * n];
    let mut rows: Vec<_> = out.chunks_mut(n).enumerate().collect();
    let run = |(y, row): &mut (usize, &mut [f32])| {
        let v = *y as f32 / n as f32;
        for (x, value) in row.iter_mut().enumerate() { *value = f(x, *y, x as f32 / n as f32, v).clamp(0.0, 1.0); }
    };
    rows.iter_mut().for_each(run);
    Buffer::Field(out)
}

fn eval_node(node: &Node, buffers: &[Option<Buffer>], n: usize) -> Buffer {
    match node {
        Node::Noise { kind, scale, octaves, seed } => {
            // Stop fractal octaves at the grid's Nyquist frequency, not at an
            // arbitrary iteration limit. Subpixel detail cannot be represented.
            let p = (*scale).min((n / 2).max(1) as u32) as i32;
            grid(n, |_, _, u, v| match kind {
                Noise::Value => value_noise(u, v, p, *seed),
                Noise::Perlin => 0.5 + 0.5 * gnoise(u, v, p, *seed),
                Noise::Worley => cellular(u, v, [p as u32; 2], 1.0, *seed, false, false).0.min(1.0),
                Noise::Fbm => {
                    let (mut sum, mut weight, mut amp, mut freq) = (0.0, 0.0, 1.0, p);
                    for octave in 0..*octaves {
                        sum += amp * gnoise(u, v, freq, seed.wrapping_add(octave.wrapping_mul(7919)));
                        weight += amp;
                        if freq > n as i32 / 4 { break; }
                        freq *= 2; amp *= 0.5;
                    }
                    0.5 + 0.85 * sum / weight
                }
            })
        }
        Node::Cells { kind, count, gap, bevel, jitter, seed, channel } => grid(n, |_, _, u, v| {
            let (edge, id) = if matches!(kind, Cells::Hex | Cells::Voronoi) {
                let (_, edge, id) = cellular(u, v, *count, *jitter, *seed, *kind == Cells::Hex, *channel != Channel::Id); (edge, id)
            } else { rectangular(u, v, *kind, *count, *jitter, *seed) };
            match channel { Channel::Height => smooth(*gap, gap + bevel * (1.0 - gap), edge), Channel::Id => id, Channel::Edge => edge }
        }),
        Node::Gradient(dir) => {
            let norm = dir[0].abs().max(dir[1].abs());
            let (dx, dy) = (dir[0] / norm, dir[1] / norm);
            // Fold each axis, then project along the direction: unlike a
            // linear projected ramp this is periodic for noninteger directions.
            grid(n, |_, _, u, v| {
                let triangle = |t: f32| 0.5 - (2.0 * t - 1.0).abs();
                0.5 + (dx * triangle(u) + dy * triangle(v)) / (dx.abs() + dy.abs())
            })
        }
        Node::Speckle { density, size, seed } => {
            let p = (1.0 / size).ceil().min(n as f32).max(1.0) as i32;
            grid(n, |_, _, u, v| {
                let (x, y) = (u * p as f32, v * p as f32);
                let (ix, iy) = (x.floor() as i32, y.floor() as i32);
                let mut ink = 0.0f32;
                for dy in -1..=1 { for dx in -1..=1 {
                    let (hx, hy) = ((ix + dx).rem_euclid(p), (iy + dy).rem_euclid(p));
                    if rnd(hx, hy, *seed) >= *density { continue; }
                    let px = (ix + dx) as f32 + 0.2 + rnd(hx, hy, seed ^ 31) * 0.6;
                    let py = (iy + dy) as f32 + 0.2 + rnd(hx, hy, seed ^ 37) * 0.6;
                    let distance = gm::sqrt((px - x) * (px - x) + (py - y) * (py - y));
                    let radius = size * p as f32 * 0.4;
                    ink = ink.max(1.0 - smooth(radius * 0.5, radius + p as f32 / n as f32 * 0.5, distance));
                } }
                ink
            })
        }
        Node::Scratches { count, length, seed } => Buffer::Field(strokes(n, *count, *length, *seed, false)),
        Node::Drips { count, length, seed } => Buffer::Field(strokes(n, *count, *length, *seed, true)),
        Node::Cracks { scale, width, seed } => grid(n, |_, _, u, v| {
            let p = (*scale).min(n as u32);
            let edge = cellular(u, v, [p; 2], 1.0, *seed, false, true).1;
            1.0 - smooth(0.0, *width + p as f32 / n as f32 * 0.5, edge)
        }),
        Node::Blend { a, b, mode, amount, mask } => {
            let (a, b) = (field(buffers, *a), field(buffers, *b));
            grid(n, |x, y, _, _| {
                let i = y * n + x;
                let (a, b) = (a[i], b[i]);
                let mask = mask.map_or(1.0, |m| field(buffers, m)[i]);
                let target = match mode {
                    Blend::Mix => b,
                    Blend::Add => (a + b).min(1.0),
                    Blend::Multiply => a * b,
                    Blend::Max => a.max(b),
                    Blend::Min => a.min(b),
                    Blend::Overlay => if a < 0.5 { 2.0 * a * b } else { 1.0 - 2.0 * (1.0 - a) * (1.0 - b) },
                    Blend::Height => mix(a, b, smooth(-amount * 0.5, amount * 0.5, b - a)),
                };
                mix(a, target, mask * if *mode == Blend::Height { 1.0 } else { *amount })
            })
        }
        Node::Levels { a, lo, hi, gamma } => {
            let a = field(buffers, *a);
            let inverse_gamma = 1.0 / gamma;
            grid(n, |x, y, _, _| gm::pow(((a[y * n + x] - lo) / (hi - lo)).clamp(0.0, 1.0), inverse_gamma))
        }
        Node::Invert(a) => { let a = field(buffers, *a); grid(n, |x, y, _, _| 1.0 - a[y * n + x]) }
        Node::Threshold { a, at, soft } => { let a = field(buffers, *a); grid(n, |x, y, _, _| smooth(at - soft * 0.5, at + soft * 0.5, a[y * n + x])) }
        Node::Warp { a, by, amount } => {
            let (a, by) = (field(buffers, *a), field(buffers, *by));
            grid(n, |x, y, _, _| sample(a, n, x as f32 + (by[y * n + x] - 0.5) * amount * n as f32,
                y as f32 + (by[x * n + y] - 0.5) * amount * n as f32))
        }
        Node::Blur { a, radius } => Buffer::Field(blur(field(buffers, *a), n, *radius)),
        Node::SlopeBlur { a, by, amount } => {
            let (a, by) = (field(buffers, *a), field(buffers, *by));
            grid(n, |x, y, _, _| {
                let dx = (by[y * n + (x + 1) % n] - by[y * n + (x + n - 1) % n]) * n as f32 * 0.5;
                let dy = (by[((y + 1) % n) * n + x] - by[((y + n - 1) % n) * n + x]) * n as f32 * 0.5;
                let scale = amount * n as f32 / (1.0 + gm::sqrt(dx * dx + dy * dy));
                // Eight equally spaced quadrature taps along the local slope.
                (0..8).map(|tap| { let t = tap as f32 / 7.0; sample(a, n, x as f32 + dx * scale * t, y as f32 + dy * scale * t) }).sum::<f32>() / 8.0
            })
        }
        Node::Const(value) => Buffer::Field(vec![*value; n * n]),
        Node::Color(value) => Buffer::Color(vec![*value; n * n]),
        Node::Colorize { a, ramp } => {
            let a = field(buffers, *a);
            Buffer::Color(a.iter().map(|&v| {
                let next = ramp.partition_point(|(at, _)| *at < v);
                if next == 0 { return ramp[0].1; }
                if next == ramp.len() { return ramp[next - 1].1; }
                let (lo, hi) = (ramp[next - 1], ramp[next]);
                let t = (v - lo.0) / (hi.0 - lo.0);
                std::array::from_fn(|k| mix(lo.1[k], hi.1[k], t))
            }).collect())
        }
        Node::MixColor { a, b, mask } => {
            let (a, b, mask) = (color(buffers, *a), color(buffers, *b), field(buffers, *mask));
            Buffer::Color(a.iter().zip(b).zip(mask).map(|((a, b), &t)| std::array::from_fn(|k| mix(a[k], b[k], t))).collect())
        }
    }
}

// Recorded cells append height/id/edge together. Evaluate their geometry
// once and write only live channels; no per-pixel allocation or tile scratch.
fn cells_end(nodes: &[Node], start: usize) -> usize {
    let mut key = nodes[start].clone();
    if let Node::Cells { channel, .. } = &mut key { *channel = Channel::Height; } else { return start + 1; }
    let mut end = start + 1;
    while end < nodes.len() {
        let mut next = nodes[end].clone();
        if let Node::Cells { channel, .. } = &mut next { *channel = Channel::Height; } else { break; }
        if next != key { break; }
        end += 1;
    }
    end
}

impl Program {
    /// Pointwise intermediates live in reusable row scratch; spatial stages
    /// retain their inputs. Work stays on the texture owner and existing pool.
    pub fn evaluate(&self) -> Result<TextureSet, String> {
        self.evaluate_with(&run_inline, &mut |_| {})
    }

    /// [`Program::evaluate`] with the rows spread by `run`.
    pub fn evaluate_with(&self, run: &Run, finished: &mut dyn FnMut(Stage)) -> Result<TextureSet, String> {
        self.evaluate_by(Some(run), finished)
    }

    /// The serial evaluator, one node at a time: the byte reference of
    /// [`Program::evaluate`].
    pub fn evaluate_reference(&self, finished: &mut dyn FnMut(Stage)) -> Result<TextureSet, String> {
        self.evaluate_by(None, finished)
    }

    fn evaluate_by(&self, run: Option<&Run>, finished: &mut dyn FnMut(Stage)) -> Result<TextureSet, String> {
        let outputs = self.validate()?;
        if !(2..=MAX_SIZE).contains(&self.size) { return Err("build: size: expected 2..2048 pixels".into()); }
        let size = self.size as usize;
        // A closed unit tile includes both endpoints; retain the original
        // period and packing, including the builder's f64 normal scaling.
        let n = size - 1;
        let buffers = if let Some(run) = run {
            rows::evaluate(self, outputs, n, run)
        } else {
            // Keep the original node-at-a-time serial evaluator as the byte
            // reference. It deliberately does not use any row caches/fusion.
            let mut uses = vec![0usize; self.nodes.len()];
            for node in &self.nodes { for input in node.inputs() { uses[input] += 1; } }
            for index in outputs.nodes() { uses[index] += 1; }
            let mut buffers: Vec<Option<Buffer>> = (0..self.nodes.len()).map(|_| None).collect();
            for (index, node) in self.nodes.iter().enumerate() {
                buffers[index] = Some(eval_node(node, &buffers, n));
                for input in node.inputs() { uses[input] -= 1; if uses[input] == 0 { buffers[input] = None; } }
                if uses[index] == 0 { buffers[index] = None; }
            }
            buffers
        };
        finished(Stage::Synthesized);
        // The closed tile's last column and row repeat the first.
        let model_alpha = outputs.alpha.map(|i| {
            let a = field(&buffers, i);
            (0..size * size).map(|p| q8(a[(p / size % n) * n + p % size % n])).collect::<Vec<u8>>()
        });
        if let Some(run) = run {
            let set = rows::pack(&buffers, outputs, size, model_alpha, run);
            finished(Stage::Packed);
            return Ok(set);
        }
        let (c, h, r) = (color(&buffers, outputs.base_color), field(&buffers, outputs.height), field(&buffers, outputs.roughness));
        let mut albedo = vec![0; size * size * 4];
        let mut normal = vec![0; size * size * 4];
        let k = 0.01 * outputs.normal_strength as f64 * n as f64 * 0.5;
        let mut rows: Vec<_> = albedo.chunks_mut(size * 4).zip(normal.chunks_mut(size * 4)).enumerate().collect();
        let run = |(y, (albedo, normal)): &mut (usize, (&mut [u8], &mut [u8]))| {
            let y = *y % n;
            for column in 0..size {
                let x = column % n;
                let i = y * n + x;
                albedo[column * 4..column * 4 + 4].copy_from_slice(&[q8(c[i][0]), q8(c[i][1]), q8(c[i][2]), q8(h[i])]);
                let dx = (h[y * n + (x + 1) % n] - h[y * n + (x + n - 1) % n]) as f64 * k;
                let dy = (h[((y + 1) % n) * n + x] - h[((y + n - 1) % n) * n + x]) as f64 * k;
                // Rescale before the deterministic f32 sqrt, even for a very large
                // authored strength. +Y is up the image, as in recipe normals.
                let max = dx.abs().max(dy.abs()).max(1.0);
                let (nx, ny, nz) = ((-dx / max) as f32, (dy / max) as f32, (1.0 / max) as f32);
                let len = gm::sqrt(nx * nx + ny * ny + nz * nz);
                normal[column * 4..column * 4 + 4].copy_from_slice(&[q8(nx / len * 0.5 + 0.5), q8(ny / len * 0.5 + 0.5), q8(nz / len * 0.5 + 0.5), q8(r[i])]);
            }
        };
        rows.iter_mut().for_each(run);
        finished(Stage::Packed);
        Ok(TextureSet { size: self.size, albedo, normal, model_alpha })
    }
}

#[cfg(test)]
mod tests;
