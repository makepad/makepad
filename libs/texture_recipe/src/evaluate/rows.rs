use super::*;

// Unlike image sampling, lattice coordinates can span the full authored u32
// count. Keep i64 here, but divide only outside the adjacent wrapped periods.
fn lattice_wrap(i: i64, n: u32) -> i32 {
    let n = n as i64;
    (if i >= 0 && i < n { i } else if i >= -n && i < 0 { i + n }
        else if i >= n && i < 2 * n { i - n } else { i.rem_euclid(n) }) as i32
}

struct CellularRow {
    count: [u32; 2],
    jitter: f32,
    seed: u32,
    hex: bool,
    y: f32,
    iy: i64,
    column: i64,
    points: [[f32; 2]; 25],
    ids: [f32; 25],
    nearest: usize,
    denominators: [f32; 25],
}

impl CellularRow {
    fn new(v: f32, count: [u32; 2], jitter: f32, seed: u32, hex: bool) -> Self {
        let row_height = if hex { 0.866_025_4 } else { 1.0 };
        let y = v * count[1] as f32 * row_height;
        Self { count, jitter, seed, hex, y, iy: (y / row_height).floor() as i64,
            column: i64::MIN, points: [[0.0; 2]; 25], ids: [0.0; 25],
            nearest: usize::MAX, denominators: [0.0; 25] }
    }

    fn sample(&mut self, u: f32, border: bool) -> (f32, f32, f32) {
        let x = u * self.count[0] as f32;
        let ix = x.floor() as i64;
        if ix != self.column {
            self.column = ix;
            self.nearest = usize::MAX;
            let row_height = if self.hex { 0.866_025_4 } else { 1.0 };
            for dy in -2..=2 { for dx in -2..=2 {
                let (cx, cy) = (ix + dx, self.iy + dy);
                let (hx, hy) = (lattice_wrap(cx, self.count[0]), lattice_wrap(cy, self.count[1]));
                let shift = if self.hex { cy.rem_euclid(2) as f32 * 0.5 } else { 0.0 };
                let i = ((dy + 2) * 5 + dx + 2) as usize;
                self.points[i] = [cx as f32 + 0.5 + shift + (rnd(hx, hy, self.seed ^ 0x51ed) - 0.5) * self.jitter,
                    (cy as f32 + 0.5 + (rnd(hx, hy, self.seed ^ 0xa2c3) - 0.5) * self.jitter) * row_height];
                self.ids[i] = rnd(hx, hy, self.seed);
            } }
        }
        let mut distances = [0.0; 25];
        let (mut nearest, mut distance) = (0, f32::MAX);
        for (i, (p, d)) in self.points.iter().zip(&mut distances).enumerate() {
            *d = (p[0] - x) * (p[0] - x) + (p[1] - self.y) * (p[1] - self.y);
            // Preserve candidate order and the original strict tie break.
            if *d < distance { nearest = i; distance = *d; }
        }
        if !border { return (gm::sqrt(distance), 0.0, self.ids[nearest]); }
        if nearest != self.nearest {
            self.nearest = nearest;
            let closest = self.points[nearest];
            for (p, denominator) in self.points.iter().zip(&mut self.denominators) {
                let (vx, vy) = (p[0] - closest[0], p[1] - closest[1]);
                let len = vx * vx + vy * vy;
                *denominator = if len > 1e-10 { 2.0 * gm::sqrt(len) } else { 0.0 };
            }
        }
        let mut edge = f32::MAX;
        for (d, denominator) in distances.iter().zip(&self.denominators) {
            // Retain division: multiplying by a cached reciprocal changes bits.
            if *denominator != 0.0 { edge = edge.min((*d - distance) / denominator); }
        }
        (gm::sqrt(distance), (edge * 2.0).clamp(0.0, 1.0), self.ids[nearest])
    }
}

struct RectangularRow {
    nx: u32,
    row_id: i32,
    shift: f32,
    ty: f32,
    jitter: f32,
    seed: u32,
    column: i64,
    lines: [f32; 4],
    ids: [f32; 3],
}

impl RectangularRow {
    fn new(v: f32, kind: Cells, count: [u32; 2], jitter: f32, seed: u32) -> Self {
        let y = v * count[1] as f32;
        let yline = |j: i64| j as f32 + (rnd(0, lattice_wrap(j, count[1]), seed ^ 13) - 0.5) * jitter * 0.5;
        let mut row = y.floor() as i64;
        if y < yline(row) { row -= 1; } else if y >= yline(row + 1) { row += 1; }
        let row_id = lattice_wrap(row, count[1]);
        let shift = match kind { Cells::Bricks => row.rem_euclid(2) as f32 * 0.5,
            Cells::Planks => rnd(row_id, 0, seed ^ 19), _ => 0.0 };
        Self { nx: count[0], row_id, shift, ty: (y - yline(row)) / (yline(row + 1) - yline(row)),
            jitter, seed, column: i64::MIN, lines: [0.0; 4], ids: [0.0; 3] }
    }

    fn sample(&mut self, u: f32) -> (f32, f32) {
        let x = u * self.nx as f32 + self.shift;
        let col = x.floor() as i64;
        if col != self.column {
            self.column = col;
            for (i, line) in self.lines.iter_mut().enumerate() {
                let c = col + i as i64 - 1;
                *line = c as f32 + (rnd(lattice_wrap(c, self.nx), self.row_id, self.seed ^ 17) - 0.5) * self.jitter * 0.5;
            }
            for (i, id) in self.ids.iter_mut().enumerate() {
                *id = rnd(lattice_wrap(col + i as i64 - 1, self.nx), self.row_id, self.seed);
            }
        }
        let i = if x < self.lines[1] { 0 } else if x >= self.lines[2] { 2 } else { 1 };
        let tx = (x - self.lines[i]) / (self.lines[i + 1] - self.lines[i]);
        let edge = 2.0 * tx.min(1.0 - tx).min(self.ty.min(1.0 - self.ty));
        (edge.clamp(0.0, 1.0), self.ids[i])
    }
}

fn fill(out: &mut [f32], f: impl FnMut(usize) -> f32) {
    let mut f = f;
    for (x, value) in out.iter_mut().enumerate() { *value = f(x).clamp(0.0, 1.0); }
}

fn blend_row(out: &mut [f32], a: &[f32], b: &[f32], mask: Option<&[f32]>, amount: f32, target: impl Fn(f32, f32) -> f32) {
    if let Some(mask) = mask {
        for (((out, &a), &b), &m) in out.iter_mut().zip(a).zip(b).zip(mask) {
            *out = mix(a, target(a, b), m * amount).clamp(0.0, 1.0);
        }
    } else {
        for ((out, &a), &b) in out.iter_mut().zip(a).zip(b) {
            *out = mix(a, target(a, b), 1.0 * amount).clamp(0.0, 1.0);
        }
    }
}

fn noise_row(node: &Node, n: usize, v: f32, out: &mut [f32]) {
    let Node::Noise { kind, scale, octaves, seed } = node else { unreachable!() };
    let p = (*scale).min((n / 2).max(1) as u32) as i32;
    match kind {
        Noise::Worley => {
            let mut cells = CellularRow::new(v, [p as u32; 2], 1.0, *seed, false);
            fill(out, |x| cells.sample(x as f32 / n as f32, false).0.min(1.0));
        }
        Noise::Value => {
            let y = v * p as f32;
            let iy = y.floor() as i32;
            let fade = |t: f32| t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
            let fy = fade(y - iy as f32);
            let (y0, y1) = (iy.rem_euclid(p), (iy + 1).rem_euclid(p));
            let mut column = i32::MIN;
            let mut corners = [0.0; 4];
            fill(out, |x| {
                let x = (x as f32 / n as f32) * p as f32;
                let ix = x.floor() as i32;
                if ix != column {
                    column = ix;
                    let (x0, x1) = (ix.rem_euclid(p), (ix + 1).rem_euclid(p));
                    corners = [rnd(x0, y0, *seed), rnd(x1, y0, *seed), rnd(x0, y1, *seed), rnd(x1, y1, *seed)];
                }
                let fx = fade(x - ix as f32);
                mix(mix(corners[0], corners[1], fx), mix(corners[2], corners[3], fx), fy)
            });
        }
        Noise::Perlin | Noise::Fbm => {
            let (mut freq, mut amp, mut weight) = (p, 1.0, 0.0);
            let mut lattices = Vec::new();
            for octave in 0..if *kind == Noise::Perlin { 1 } else { *octaves } {
                lattices.push((GradientRow::new(v, freq, seed.wrapping_add(octave.wrapping_mul(7919))), amp));
                weight += amp;
                if freq > n as i32 / 4 { break; }
                freq *= 2; amp *= 0.5;
            }
            fill(out, |x| {
                let u = x as f32 / n as f32;
                if *kind == Noise::Perlin { 0.5 + 0.5 * lattices[0].0.sample(u) } else {
                    let mut sum = 0.0;
                    for (lattice, amp) in &lattices { sum += *amp * lattice.sample(u); }
                    0.5 + 0.85 * sum / weight
                }
            });
        }
    }
}

// Strokes scatter into wrapped rows. Bin their stamps once, preserving the
// original step order, then rasterise directly into reusable row scratch.
struct Stamp { px: f32, py: f32, sy: i64, radius: f32, strength: f32 }

fn stroke_rows(n: usize, count: u32, length: f32, seed: u32, drips: bool) -> Vec<Vec<Stamp>> {
    let mut rows: Vec<Vec<Stamp>> = (0..n).map(|_| Vec::new()).collect();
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
            for dy in -r..=r {
                let sy = py.floor() as i64 + dy;
                rows[wrap(sy, n)].push(Stamp { px, py, sy, radius, strength: if drips { 1.0 - t * 0.65 } else { 1.0 } });
            }
        }
    }
    rows
}

fn paint_row(stamps: &[Stamp], out: &mut [f32]) {
    out.fill(0.0);
    for &Stamp { px, py, sy, radius, strength } in stamps {
        let r = radius.ceil() as i64;
        for dx in -r..=r {
            let sx = px.floor() as i64 + dx;
            let dist = gm::sqrt((sx as f32 - px) * (sx as f32 - px) + (sy as f32 - py) * (sy as f32 - py));
            let ink = (1.0 - smooth(radius * 0.2, radius, dist)) * strength;
            let x = wrap(sx, out.len());
            out[x] = out[x].max(ink);
        }
    }
}

fn empty(node: &Node, len: usize) -> Buffer {
    if node.is_color() { Buffer::Color(vec![[0.0; 3]; len]) } else { Buffer::Field(vec![0.0; len]) }
}

struct Inputs<'a> {
    rows: &'a [Option<Buffer>],
    tiles: &'a [Option<Buffer>],
    start: usize,
    n: usize,
}
impl Inputs<'_> {
    fn field(&self, i: usize) -> &[f32] {
        if self.rows[i].is_some() { field(self.rows, i) } else { &field(self.tiles, i)[self.start..self.start + self.n] }
    }
    fn color(&self, i: usize) -> &[[f32; 3]] {
        if self.rows[i].is_some() { color(self.rows, i) } else { &color(self.tiles, i)[self.start..self.start + self.n] }
    }
}

fn point_row(node: &Node, inputs: Inputs<'_>, y: usize, out: &mut Buffer) {
    let n = inputs.n;
    let v = y as f32 / n as f32;
    match out {
        Buffer::Color(out) => match node {
            Node::Color(value) => out.fill(*value),
            Node::Colorize { a, ramp } => {
                for (out, &v) in out.iter_mut().zip(inputs.field(*a)) {
                    let next = ramp.partition_point(|(at, _)| *at < v);
                    *out = if next == 0 { ramp[0].1 } else if next == ramp.len() { ramp[next - 1].1 } else {
                        let (lo, hi) = (ramp[next - 1], ramp[next]);
                        let t = (v - lo.0) / (hi.0 - lo.0);
                        std::array::from_fn(|k| mix(lo.1[k], hi.1[k], t))
                    };
                }
            }
            Node::MixColor { a, b, mask } => {
                for (((out, a), b), &t) in out.iter_mut().zip(inputs.color(*a)).zip(inputs.color(*b)).zip(inputs.field(*mask)) {
                    *out = std::array::from_fn(|k| mix(a[k], b[k], t));
                }
            }
            _ => unreachable!("colour node"),
        },
        Buffer::Field(out) => match node {
            Node::Const(value) => out.fill(*value),
            Node::Noise { .. } => noise_row(node, n, v, out),
            Node::Gradient(dir) => {
                let norm = dir[0].abs().max(dir[1].abs());
                let (dx, dy) = (dir[0] / norm, dir[1] / norm);
                let triangle = |t: f32| 0.5 - (2.0 * t - 1.0).abs();
                fill(out, |x| 0.5 + (dx * triangle(x as f32 / n as f32) + dy * triangle(v)) / (dx.abs() + dy.abs()));
            }
            Node::Cracks { scale, width, seed } => {
                let p = (*scale).min(n as u32);
                let mut cells = CellularRow::new(v, [p; 2], 1.0, *seed, false);
                fill(out, |x| 1.0 - smooth(0.0, *width + p as f32 / n as f32 * 0.5,
                    cells.sample(x as f32 / n as f32, true).1));
            }
            Node::Speckle { density, size, seed } => {
                let p = (1.0 / size).ceil().min(n as f32).max(1.0) as i32;
                fill(out, |x| {
                    let (x, y) = (x as f32 / n as f32 * p as f32, v * p as f32);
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
                });
            }
            Node::Blend { a, b, mode, amount, mask } => {
                let (a, b) = (inputs.field(*a), inputs.field(*b));
                // Bind all inputs once per row, including the optional mask.
                let mask = mask.map(|i| inputs.field(i));
                match mode {
                    Blend::Mix => blend_row(out, a, b, mask, *amount, |_, b| b),
                    Blend::Add => blend_row(out, a, b, mask, *amount, |a, b| (a + b).min(1.0)),
                    Blend::Multiply => blend_row(out, a, b, mask, *amount, |a, b| a * b),
                    Blend::Max => blend_row(out, a, b, mask, *amount, f32::max),
                    Blend::Min => blend_row(out, a, b, mask, *amount, f32::min),
                    Blend::Overlay => blend_row(out, a, b, mask, *amount, |a, b| if a < 0.5 { 2.0 * a * b } else { 1.0 - 2.0 * (1.0 - a) * (1.0 - b) }),
                    Blend::Height => blend_row(out, a, b, mask, 1.0, |a, b| mix(a, b, smooth(-amount * 0.5, amount * 0.5, b - a))),
                }
            }
            Node::Levels { a, lo, hi, gamma } => {
                let inverse_gamma = 1.0 / gamma;
                for (out, &a) in out.iter_mut().zip(inputs.field(*a)) {
                    // gm::pow is an exp/ln approximation, including exponents
                    // 1, 2 and 0.5. Algebraic substitutions are not bit-exact.
                    *out = gm::pow(((a - lo) / (hi - lo)).clamp(0.0, 1.0), inverse_gamma).clamp(0.0, 1.0);
                }
            }
            Node::Invert(a) => {
                for (out, &a) in out.iter_mut().zip(inputs.field(*a)) { *out = (1.0 - a).clamp(0.0, 1.0); }
            }
            Node::Threshold { a, at, soft } => {
                let (lo, hi) = (at - soft * 0.5, at + soft * 0.5);
                for (out, &a) in out.iter_mut().zip(inputs.field(*a)) { *out = smooth(lo, hi, a).clamp(0.0, 1.0); }
            }
            Node::Warp { a, by, amount } => {
                let (a, by) = (field(inputs.tiles, *a), field(inputs.tiles, *by));
                fill(out, |x| sample(a, n, x as f32 + (by[y * n + x] - 0.5) * amount * n as f32,
                    y as f32 + (by[x * n + y] - 0.5) * amount * n as f32));
            }
            Node::SlopeBlur { a, by, amount } => {
                let (a, by) = (field(inputs.tiles, *a), field(inputs.tiles, *by));
                let (above, below) = (((y + n - 1) % n) * n, ((y + 1) % n) * n);
                fill(out, |x| {
                    let dx = (by[y * n + (x + 1) % n] - by[y * n + (x + n - 1) % n]) * n as f32 * 0.5;
                    let dy = (by[below + x] - by[above + x]) * n as f32 * 0.5;
                    let scale = amount * n as f32 / (1.0 + gm::sqrt(dx * dx + dy * dy));
                    (0..8).map(|tap| { let t = tap as f32 / 7.0; sample(a, n, x as f32 + dx * scale * t, y as f32 + dy * scale * t) }).sum::<f32>() / 8.0
                });
            }
            _ => unreachable!("row node"),
        },
    }
}

fn cells_row(nodes: &[Node], scratch: &mut [Option<Buffer>], n: usize, y: usize) {
    let Node::Cells { kind, count, gap, bevel, jitter, seed, .. } = &nodes[0] else { unreachable!() };
    let border = nodes.iter().zip(scratch.iter()).any(|(node, buffer)| buffer.is_some()
        && matches!(node, Node::Cells { channel: Channel::Height | Channel::Edge, .. }));
    let v = y as f32 / n as f32;
    let mut cellular = CellularRow::new(v, *count, *jitter, *seed, *kind == Cells::Hex);
    let mut rectangular = RectangularRow::new(v, *kind, *count, *jitter, *seed);
    for x in 0..n {
        let u = x as f32 / n as f32;
        let (edge, id) = if matches!(kind, Cells::Hex | Cells::Voronoi) {
            let (_, edge, id) = cellular.sample(u, border); (edge, id)
        } else { rectangular.sample(u) };
        let height = smooth(*gap, gap + bevel * (1.0 - gap), edge);
        for (node, buffer) in nodes.iter().zip(scratch.iter_mut()) {
            if let (Node::Cells { channel, .. }, Some(Buffer::Field(row))) = (node, buffer) {
                row[x] = match channel { Channel::Height => height, Channel::Id => id, Channel::Edge => edge }.clamp(0.0, 1.0);
            }
        }
    }
}

enum RowMut<'a> { Field(&'a mut [f32]), Color(&'a mut [[f32; 3]]) }

pub(super) fn pack(buffers: &[Option<Buffer>], outputs: &Outputs, size: usize, model_alpha: Option<Vec<u8>>, run: &Run) -> TextureSet {
    let n = size - 1;
    let (c, h, r) = (color(buffers, outputs.base_color), field(buffers, outputs.height), field(buffers, outputs.roughness));
    let mut albedo = vec![0; size * size * 4];
    let mut normal = vec![0; size * size * 4];
    let k = 0.01 * outputs.normal_strength as f64 * n as f64 * 0.5;
    let mut rows: Vec<_> = albedo.chunks_mut(size * 4).zip(normal.chunks_mut(size * 4)).take(n).enumerate().collect();
    let mut bands: Vec<_> = rows.chunks_mut(8).collect();
    for_each_mut(run, &mut bands, |band| {
        for (y, (albedo, normal)) in band.iter_mut() {
            let y = *y;
            let previous = if y == 0 { n - 1 } else { y - 1 };
            let next = if y + 1 == n { 0 } else { y + 1 };
            let (c, row, r) = (&c[y * n..(y + 1) * n], &h[y * n..(y + 1) * n], &r[y * n..(y + 1) * n]);
            let (above, below) = (&h[previous * n..(previous + 1) * n], &h[next * n..(next + 1) * n]);
            for (x, (albedo, normal)) in albedo.chunks_exact_mut(4).zip(normal.chunks_exact_mut(4)).take(n).enumerate() {
                albedo.copy_from_slice(&[q8(c[x][0]), q8(c[x][1]), q8(c[x][2]), q8(row[x])]);
                let left = if x == 0 { n - 1 } else { x - 1 };
                let right = if x + 1 == n { 0 } else { x + 1 };
                let dx = (row[right] - row[left]) as f64 * k;
                let dy = (below[x] - above[x]) as f64 * k;
                // Keep the serial evaluator's f64 scale/rescale and f32 root.
                let max = dx.abs().max(dy.abs()).max(1.0);
                let (nx, ny, nz) = ((-dx / max) as f32, (dy / max) as f32, (1.0 / max) as f32);
                let len = gm::sqrt(nx * nx + ny * ny + nz * nz);
                normal.copy_from_slice(&[q8(nx / len * 0.5 + 0.5), q8(ny / len * 0.5 + 0.5), q8(nz / len * 0.5 + 0.5), q8(r[x])]);
            }
            // The closed tile's last column/row are exact duplicates.
            albedo.copy_within(0..4, n * 4);
            normal.copy_within(0..4, n * 4);
        }
    });
    drop(bands);
    drop(rows);
    albedo.copy_within(0..size * 4, n * size * 4);
    normal.copy_within(0..size * 4, n * size * 4);
    TextureSet { size: size as u32, albedo, normal, model_alpha }
}

pub(super) fn evaluate(program: &Program, outputs: &Outputs, n: usize, run: &Run) -> Vec<Option<Buffer>> {
    let nodes = &program.nodes;
    let mut live = vec![false; nodes.len()];
    for i in outputs.nodes() { live[i] = true; }
    for i in (0..nodes.len()).rev() { if live[i] { for input in nodes[i].inputs() { live[input] = true; } } }
    let mut groups = Vec::new();
    let mut i = 0;
    while i < nodes.len() {
        let end = cells_end(nodes, i);
        groups.push((i, end));
        i = end;
    }

    // A spatial consumer starts a new stage. Values crossing a stage boundary
    // are retained, including shared ancestors: no node is ever re-evaluated.
    let mut stage = vec![0; nodes.len()];
    for (i, node) in nodes.iter().enumerate() {
        if live[i] {
            let spatial = matches!(node, Node::Blur { .. } | Node::Warp { .. } | Node::SlopeBlur { .. });
            stage[i] = node.inputs().into_iter().map(|j| stage[j]).max().unwrap_or(0) + usize::from(spatial);
        }
    }
    let last_stage = *stage.iter().max().unwrap();
    // Delay pointwise producers until their first consumer's stage, so an
    // unrelated early constant/noise does not acquire a tile just because
    // it was recorded before a filter. Cell channels move together to share
    // geometry even when different consumers need them in different stages.
    stage.fill(last_stage);
    for &(start, end) in groups.iter().rev() {
        let Some(first_use) = (start..end).filter(|&i| live[i]).map(|i| stage[i]).min() else { continue; };
        stage[start..end].fill(first_use);
        let spatial = matches!(nodes[start], Node::Blur { .. } | Node::Warp { .. } | Node::SlopeBlur { .. });
        for input in nodes[start].inputs() { stage[input] = stage[input].min(first_use - usize::from(spatial)); }
    }
    let mut last_use = stage.clone();
    for (i, node) in nodes.iter().enumerate() { if live[i] { for input in node.inputs() { last_use[input] = last_use[input].max(stage[i]); } } }
    for i in outputs.nodes() { last_use[i] = last_stage + 1; }
    let mut tiles: Vec<Option<Buffer>> = (0..nodes.len()).map(|_| None).collect();

    for current in 0..=last_stage {
        let mut steps = Vec::new();
        for &(i, end) in &groups {
            if !live[i..end].iter().any(|&live| live) || stage[i] != current { continue; }
            if let Node::Blur { a, radius } = nodes[i] {
                tiles[i] = Some(Buffer::Field(blur(field(&tiles, a), n, radius)));
            } else {
                steps.push((i, end));
            }
        }
        let stamps: Vec<_> = nodes.iter().enumerate().map(|(i, node)| {
            if !live[i] || stage[i] != current { return None; }
            match node {
                Node::Scratches { count, length, seed } => Some(stroke_rows(n, *count, *length, *seed, false)),
                Node::Drips { count, length, seed } => Some(stroke_rows(n, *count, *length, *seed, true)),
                _ => None,
            }
        }).collect();
        let mut retained: Vec<_> = nodes.iter().enumerate().map(|(i, node)| {
            (live[i] && stage[i] == current && last_use[i] > current && tiles[i].is_none()).then(|| empty(node, n * n))
        }).collect();
        let mut rows: Vec<_> = (0..n).map(|y| (y, Vec::new())).collect();
        for (i, buffer) in retained.iter_mut().enumerate() {
            match buffer {
                Some(Buffer::Field(tile)) => for ((_, rows), row) in rows.iter_mut().zip(tile.chunks_mut(n)) { rows.push((i, RowMut::Field(row))); },
                Some(Buffer::Color(tile)) => for ((_, rows), row) in rows.iter_mut().zip(tile.chunks_mut(n)) { rows.push((i, RowMut::Color(row))); },
                None => (),
            }
        }
        // Eight rows amortise scratch allocation/claims; fan_out's caller
        // claims bands too. This is scheduling granularity, not a work limit.
        let mut bands: Vec<_> = rows.chunks_mut(8).collect();
        for_each_mut(run, &mut bands, |band| {
            let mut scratch: Vec<_> = nodes.iter().enumerate().map(|(i, node)| {
                (live[i] && stage[i] == current && tiles[i].is_none()).then(|| empty(node, n))
            }).collect();
            for (y, destinations) in band.iter_mut() {
                for &(i, end) in &steps {
                    if matches!(nodes[i], Node::Cells { .. }) {
                        cells_row(&nodes[i..end], &mut scratch[i..end], n, *y);
                    } else {
                        let (before, after) = scratch.split_at_mut(i);
                        let out = after[0].as_mut().unwrap();
                        if let Some(stamps) = &stamps[i] {
                            let Buffer::Field(out) = out else { unreachable!() };
                            paint_row(&stamps[*y], out);
                        } else {
                            point_row(&nodes[i], Inputs { rows: before, tiles: &tiles, start: *y * n, n }, *y, out);
                        }
                    }
                }
                for (i, destination) in destinations {
                    match destination {
                        RowMut::Field(out) => out.copy_from_slice(field(&scratch, *i)),
                        RowMut::Color(out) => out.copy_from_slice(color(&scratch, *i)),
                    }
                }
            }
        });
        drop(bands);
        drop(rows);
        for (i, buffer) in retained.into_iter().enumerate() {
            if buffer.is_some() { tiles[i] = buffer; }
            if last_use[i] <= current { tiles[i] = None; }
        }
    }
    tiles
}
