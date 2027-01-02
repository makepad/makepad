//! Triangles, depth, coverage and blending of the software queue. Vertices snap
//! to 1/256 of a pixel and the top-left rule makes shared edges watertight.

use crate::eval::{DrawProgram, Eval, Quad, Value, Watchdog, ALL, OPAQUE};
use crate::*;
use makepad_shader::shader_ir_draw::{SassInterp, SASS_ATTR_GENERIC, SASS_ATTR_INSTANCE_ID, SASS_ATTR_POSITION, SASS_ATTR_VERTEX_ID};
use std::array::from_fn;

/// An image and the start of its bytes in the pool.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Surface {
    pub target: Target,
    pub base: usize,
}

impl Surface {
    fn texel(&self, x: u32, y: u32, sample: u32) -> std::ops::Range<usize> {
        let t = &self.target;
        let bytes = t.format.bytes_per_texel() as usize;
        let start = self.base + y as usize * t.row_pitch as usize + (x * t.samples.count() + sample) as usize * bytes;
        start..start + bytes
    }

    pub fn read(&self, pool: &[u8], x: u32, y: u32, sample: u32) -> [f32; 4] {
        self.target.format.decode(&pool[self.texel(x, y, sample)])
    }

    fn write(&self, pool: &mut [u8], x: u32, y: u32, sample: u32, color: [f32; 4]) {
        self.target.format.encode(color, &mut pool[self.texel(x, y, sample)]);
    }

    pub fn clear(&self, pool: &mut [u8], color: [f32; 4], watchdog: &mut Watchdog) -> Eval<()> {
        for y in 0..self.target.height {
            for x in 0..self.target.width {
                for sample in 0..self.target.samples.count() {
                    watchdog.tick(1)?;
                    self.write(pool, x, y, sample, color);
                }
            }
        }
        Ok(())
    }

    /// Run a region that `ImageRegion::check` has accepted.
    pub fn transfer(&self, pool: &mut [u8], dst: &Surface, op: ImageOp, region: ImageRegion, watchdog: &mut Watchdog)
        -> Eval<()> {
        let [sx, sy, sx1, sy1] = region.src;
        let [dx0, dy0, dx1, dy1] = region.dst;
        let (left, top) = (dx0.min(dx1), dy0.min(dy1));
        for y in top..dy0.max(dy1) {
            for x in left..dx0.max(dx1) {
                watchdog.tick(4)?; // the most texels that one operation reads
                let (u, v) = (sx.wrapping_add(x - left), sy.wrapping_add(y - top));
                match op {
                    ImageOp::Copy => for sample in 0..self.target.samples.count() {
                        pool.copy_within(self.texel(u, v, sample), dst.texel(x, y, sample).start);
                    },
                    ImageOp::Resolve => dst.write(pool, x, y, 0, self.mean(pool, u, v)),
                    ImageOp::Blit(filter) => {
                        let along = |at: u32, d0: u32, d1: u32, s0: u32, s1: u32| {
                            let t = (f64::from(at) + 0.5 - f64::from(d0)) / (f64::from(d1) - f64::from(d0));
                            f64::from(s0) + t * (f64::from(s1) - f64::from(s0))
                        };
                        let at = [along(x, dx0, dx1, sx, sx1), along(y, dy0, dy1, sy, sy1)];
                        dst.write(pool, x, y, 0, self.filtered(pool, at, filter));
                    }
                }
            }
        }
        Ok(())
    }

    /// Filter at a texel position. Samples past the image repeat its edge.
    fn filtered(&self, pool: &[u8], at: [f64; 2], filter: FilterMode) -> [f32; 4] {
        let last = [self.target.width - 1, self.target.height - 1];
        let clamp = |v: f64, axis: usize| v.clamp(0., last[axis].into()) as u32;
        if filter == FilterMode::Nearest { return self.read(pool, clamp(at[0], 0), clamp(at[1], 1), 0) }
        let base = at.map(|v| (v - 0.5).floor());
        let part: [f64; 2] = from_fn(|i| at[i] - 0.5 - base[i]);
        let mut sum = [0f64; 4];
        for (dx, dy) in [(0., 0.), (1., 0.), (0., 1.), (1., 1.)] {
            let weight = (if dx == 0. { 1. - part[0] } else { part[0] }) * if dy == 0. { 1. - part[1] } else { part[1] };
            if weight == 0. { continue }
            let texel = self.read(pool, clamp(base[0] + dx, 0), clamp(base[1] + dy, 1), 0);
            for (s, v) in sum.iter_mut().zip(texel) { *s += weight * f64::from(v); }
        }
        sum.map(|v| v as f32)
    }

    fn mean(&self, pool: &[u8], x: u32, y: u32) -> [f32; 4] {
        let n = self.target.samples.count();
        let mut sum = [0f64; 4];
        for sample in 0..n {
            for (s, v) in sum.iter_mut().zip(self.read(pool, x, y, sample)) { *s += f64::from(v); }
        }
        sum.map(|v| (v / f64::from(n)) as f32)
    }
}

pub(crate) struct Pass {
    pub color: Surface,
    pub depth: Option<Surface>,
    pub resolve: Option<Resolve<Surface>>,
}

impl Pass {
    pub fn end(&self, pool: &mut [u8], watchdog: &mut Watchdog) -> Eval<()> {
        let Some(resolve) = &self.resolve else { return Ok(()) };
        let [x, y, w, h] = resolve.area;
        let rect = [x, y, x + w, y + h];
        if let Some(dst) = &resolve.color {
            self.color.transfer(pool, dst, ImageOp::Resolve, ImageRegion { src: rect, dst: rect }, watchdog)?;
        }
        let (Some(src), Some(dst)) = (&self.depth, &resolve.depth) else { return Ok(()) };
        for y in rect[1]..rect[3] {
            for x in rect[0]..rect[2] {
                watchdog.tick(1)?;
                pool.copy_within(src.texel(x, y, 0), dst.texel(x, y, 0).start);
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct Texture {
    pub image: Surface,
    pub sampler: SamplerCreateInfo,
}

/// A bound record stream inside the pool.
#[derive(Clone, Copy)]
pub(crate) struct Stream {
    pub base: usize,
    pub len: u64,
    pub stride: u32,
}

impl Stream {
    /// A record the guest's indices put past the buffer reads as zero.
    fn word(&self, pool: &[u8], record: u32, word: u32) -> u32 {
        let at = u64::from(record) * u64::from(self.stride) + u64::from(word) * 4;
        if at + 4 > self.len { return 0 }
        let at = self.base + at as usize;
        u32::from_le_bytes([pool[at], pool[at + 1], pool[at + 2], pool[at + 3]])
    }
}

pub(crate) struct Draw {
    pub program: Arc<DrawProgram>,
    pub state: DrawState,
    pub params: Vec<u8>,
    /// The vertex and the instance stream.
    pub streams: [Option<Stream>; 2],
    pub textures: Vec<Texture>,
    pub index: Option<(usize, IndexType)>,
    pub count: u32,
    pub instances: u32,
    pub first: u32,
    pub base_vertex: i32,
    pub first_instance: u32,
}

/// A clipped corner: its clip position and its weights in the source triangle.
#[derive(Clone, Copy)]
struct Corner {
    clip: [f64; 4],
    weight: [f64; 3],
}

/// Keep the part of a convex polygon inside -w <= x, y <= w and 0 <= z <= w.
fn clip(triangle: [[f64; 4]; 3]) -> Vec<Corner> {
    let mut polygon: Vec<Corner> = (0..3).map(|i| Corner { clip: triangle[i], weight: from_fn(|k| f64::from(u8::from(i == k))) }).collect();
    let planes: [fn([f64; 4]) -> f64; 6] = [
        |p| p[3] + p[0], |p| p[3] - p[0], |p| p[3] + p[1], |p| p[3] - p[1], |p| p[2], |p| p[3] - p[2],
    ];
    for distance in planes {
        let mut kept = Vec::with_capacity(polygon.len() + 1);
        for (i, a) in polygon.iter().enumerate() {
            let b = &polygon[(i + 1) % polygon.len()];
            let (da, db) = (distance(a.clip), distance(b.clip));
            if da >= 0. { kept.push(*a); }
            if (da >= 0.) != (db >= 0.) {
                // Cut from the inside corner, so that a shared edge is cut alike from both sides.
                let (p, q, t) = if da >= 0. { (a, b, da / (da - db)) } else { (b, a, db / (db - da)) };
                kept.push(Corner {
                    clip: from_fn(|k| p.clip[k] + (q.clip[k] - p.clip[k]) * t),
                    weight: from_fn(|k| p.weight[k] + (q.weight[k] - p.weight[k]) * t),
                });
            }
        }
        polygon = kept;
    }
    if polygon.len() < 3 || polygon.iter().any(|c| !(c.clip[3] > 0.)) { return Vec::new() }
    polygon
}

/// Twice the signed area of a triangle. Positive is clockwise, with y down.
/// Clamped corners stay below 2^24, so no product comes near the end of i64.
fn cross(a: [i64; 2], b: [i64; 2], p: [i64; 2]) -> i64 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}

struct Triangle {
    points: [[i64; 2]; 3],
    area: f64,
    depth: [f64; 3],
    inverse_w: [f64; 3],
    weight: [[f64; 3]; 3],
}

impl Triangle {
    /// Weights of the three corners at a position in 1/256 of a pixel.
    fn weights(&self, p: [i64; 2]) -> [f64; 3] {
        let [a, b, c] = self.points;
        [cross(b, c, p), cross(c, a, p), cross(a, b, p)].map(|e| e as f64 / self.area)
    }

    fn covers(&self, p: [i64; 2]) -> bool {
        let [a, b, c] = self.points;
        [(a, b), (b, c), (c, a)].into_iter().all(|(a, b)| {
            let edge = cross(a, b, p);
            edge > 0 || edge == 0 && (b[1] < a[1] || b[1] == a[1] && b[0] > a[0])
        })
    }
}

fn blend(values: [f64; 3], weights: [f64; 3]) -> f64 { (0..3).map(|i| values[i] * weights[i]).sum() }

impl Draw {
    pub fn run(&self, pool: &mut [u8], pass: &Pass, watchdog: &mut Watchdog) -> Eval<()> {
        if self.count < 3 || self.instances == 0 { return Ok(()) }
        let template = self.program.globals(&self.params);
        let mut globals = template.clone();
        for instance in 0..self.instances {
            for triangle in 0..self.count / 3 {
                watchdog.tick(self.program.reset_steps())?;
                let vertices = from_fn(|i| {
                    let at = self.first as usize + triangle as usize * 3 + i;
                    let Some((base, ty)) = self.index else { return at as u32 };
                    let at = base + at * ty.byte_len() as usize;
                    let index = match ty {
                        IndexType::U16 => u16::from_le_bytes([pool[at], pool[at + 1]]).into(),
                        IndexType::U32 => u32::from_le_bytes([pool[at], pool[at + 1], pool[at + 2], pool[at + 3]]),
                    };
                    index.wrapping_add_signed(self.base_vertex)
                });
                globals.clone_from(&template);
                self.shade_vertices(pool, &mut globals, vertices, self.first_instance + instance, watchdog)?;
                self.triangle(pool, pass, &template, &mut globals, watchdog)?;
            }
        }
        Ok(())
    }

    fn shade_vertices(&self, pool: &[u8], globals: &mut [Value], vertices: [u32; 3], instance: u32,
        watchdog: &mut Watchdog) -> Eval<()> {
        let info = &self.program.info;
        let instance_base = SASS_ATTR_GENERIC + 16 * info.geometry_words.div_ceil(4) as u32;
        for lane in &info.vs_in {
            let word = |vertex: u32| match lane.addr {
                SASS_ATTR_VERTEX_ID => vertex,
                SASS_ATTR_INSTANCE_ID => instance,
                addr => {
                    let (stream, record) = if addr < instance_base { (0, vertex) } else { (1, instance) };
                    self.streams[stream].map_or(0, |s| s.word(pool, record, lane.comp))
                }
            };
            let [a, b, c] = vertices.map(word);
            globals[lane.global as usize][lane.comp as usize] = [a, b, c, 0];
        }
        Quad::run(&self.program, info.vertex, pool, &self.textures, globals, 0b111, watchdog)?;
        Ok(())
    }

    fn triangle(&self, pool: &mut [u8], pass: &Pass, template: &[Value], globals: &mut Vec<Value>,
        watchdog: &mut Watchdog) -> Eval<()> {
        let info = &self.program.info;
        // The first four lanes are the position, which the vertex stage always writes.
        let read = |globals: &[Value], lane: usize| globals[info.varyings[lane].global as usize][info.varyings[lane].comp as usize];
        let position: [[f64; 4]; 3] = from_fn(|v| from_fn(|k| f64::from(f32::from_bits(read(globals, k)[v]))));
        if position.iter().flatten().any(|v| !v.is_finite()) { return Ok(()) }
        let varyings: Vec<[u32; 4]> = (0..info.varyings.len()).map(|i| read(globals, i)).collect();
        let [x, y, w, h, near, far] = self.state.viewport.map(f64::from);
        let polygon = clip(position);
        for i in 2..polygon.len() {
            let mut corners = [polygon[0], polygon[i - 1], polygon[i]];
            // A cut next to w = 0 can cancel to a corner far outside the volume.
            let ndc = |c: &Corner, axis: usize, low: f64| (c.clip[axis] / c.clip[3]).clamp(low, 1.);
            let point = |c: &Corner| [x + (ndc(c, 0, -1.) + 1.) * w / 2., y + (ndc(c, 1, -1.) + 1.) * h / 2.]
                .map(|v| (v * 256.).round() as i64);
            let area = cross(point(&corners[0]), point(&corners[1]), point(&corners[2]));
            let front = (area < 0) == self.state.front_ccw;
            if area == 0 || self.state.cull == if front { Cull::Front } else { Cull::Back } { continue }
            if area < 0 { corners.swap(1, 2); }
            let triangle = Triangle {
                points: corners.each_ref().map(point),
                area: area.abs() as f64,
                depth: corners.map(|c| near + ndc(&c, 2, 0.) * (far - near)),
                inverse_w: corners.map(|c| 1. / c.clip[3]),
                weight: corners.map(|c| c.weight),
            };
            self.fill(pool, pass, &triangle, &position, &varyings, template, globals, watchdog)?;
        }
        Ok(())
    }

    fn fill(&self, pool: &mut [u8], pass: &Pass, triangle: &Triangle, position: &[[f64; 4]; 3], varyings: &[[u32; 4]],
        template: &[Value], globals: &mut Vec<Value>, watchdog: &mut Watchdog) -> Eval<()> {
        let info = &self.program.info;
        let state = &self.state;
        let target = &pass.color.target;
        let [sx, sy, sw, sh] = state.scissor;
        let limits = [[sx, sx.saturating_add(sw).min(target.width)], [sy, sy.saturating_add(sh).min(target.height)]];
        let bounds: [[i64; 2]; 2] = from_fn(|axis| {
            let of = triangle.points.map(|p| p[axis]);
            let (low, high) = (of[0].min(of[1]).min(of[2]) >> 8, of[0].max(of[1]).max(of[2]) >> 8);
            [low.max(limits[axis][0].into()), (high + 1).min(limits[axis][1].into())]
        });
        let depth_range = [state.viewport[4].min(state.viewport[5]), state.viewport[4].max(state.viewport[5])];
        let positions = target.samples.positions();
        let test = |pool: &[u8], x: u32, y: u32, sample: usize, z: f32| {
            let Some(depth) = pass.depth.as_ref().filter(|_| state.depth_test) else { return true };
            state.depth_compare.passes(z, depth.read(pool, x, y, sample as u32)[0])
        };
        for qy in (bounds[1][0] & !1..bounds[1][1]).step_by(2) {
            for qx in (bounds[0][0] & !1..bounds[0][1]).step_by(2) {
                watchdog.tick(4)?;
                let pixels: [[i64; 2]; 4] = from_fn(|l| [qx + (l as i64 & 1), qy + (l as i64 >> 1)]);
                // Bit `s` is a covered sample that passed the depth test.
                let mut coverage = [0u8; 4];
                let mut depths = [[0f32; 4]; 4];
                for (l, &[x, y]) in pixels.iter().enumerate() {
                    if !(bounds[0][0]..bounds[0][1]).contains(&x) || !(bounds[1][0]..bounds[1][1]).contains(&y) { continue }
                    for (s, at) in positions.iter().enumerate() {
                        let p = [x * 256 + at[0], y * 256 + at[1]];
                        if !triangle.covers(p) { continue }
                        let z = blend(triangle.depth, triangle.weights(p)) as f32;
                        depths[l][s] = z.clamp(depth_range[0], depth_range[1]);
                        if test(pool, x as u32, y as u32, s, depths[l][s]) { coverage[l] |= 1 << s; }
                    }
                }
                if coverage == [0; 4] { continue }
                watchdog.tick(self.program.reset_steps())?;
                globals.clone_from_slice(template);
                self.interpolate(triangle, position, varyings, &pixels, globals);
                let killed = Quad::run(&self.program, info.fragment, pool, &self.textures, globals, ALL, watchdog)?;
                for (l, &[x, y]) in pixels.iter().enumerate() {
                    if killed >> l & 1 != 0 { continue }
                    let mut color = OPAQUE;
                    for lane in &info.fs_out {
                        color[(lane.addr / 4) as usize] = globals[lane.global as usize][lane.comp as usize][l];
                    }
                    let color = target.format.clamp(color.map(f32::from_bits));
                    if state.alpha_to_coverage {
                        let covered = (color[3].clamp(0., 1.) * positions.len() as f32).round() as u32;
                        coverage[l] &= ((1u32 << covered) - 1) as u8;
                    }
                    for s in (0..positions.len()).filter(|s| coverage[l] >> s & 1 != 0) {
                        let (x, y, sample) = (x as u32, y as u32, s as u32);
                        if !info.fs_out.is_empty() {
                            let old = pass.color.read(pool, x, y, sample);
                            pass.color.write(pool, x, y, sample, state.blend.apply(color, old));
                        }
                        if let Some(depth) = pass.depth.as_ref().filter(|_| state.depth_test && state.depth_write) {
                            depth.write(pool, x, y, sample, [depths[l][s]; 4]);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Evaluate the varyings at the four pixel centers, also outside the triangle.
    fn interpolate(&self, triangle: &Triangle, position: &[[f64; 4]; 3], varyings: &[[u32; 4]], pixels: &[[i64; 2]; 4],
        globals: &mut [Value]) {
        for (l, &[x, y]) in pixels.iter().enumerate() {
            let linear = triangle.weights([x * 256 + 128, y * 256 + 128]);
            let inverse_w = blend(triangle.inverse_w, linear);
            let corner: [f64; 3] = from_fn(|i| linear[i] * triangle.inverse_w[i] / inverse_w);
            // Clipped corners are mixes of the source vertices, in clip space.
            let perspective: [f64; 3] = from_fn(|v| (0..3).map(|i| corner[i] * triangle.weight[i][v]).sum());
            let scale: f64 = (0..3).map(|v| perspective[v] * position[v][3]).sum();
            let screen: [f64; 3] = from_fn(|v| perspective[v] * position[v][3] / scale);
            let fragment = [x as f64 + 0.5, y as f64 + 0.5, blend(triangle.depth, linear), inverse_w];
            for (lane, values) in self.program.info.varyings.iter().zip(varyings) {
                let mix = |weights| {
                    let values = [values[0], values[1], values[2]].map(|v| f64::from(f32::from_bits(v)));
                    (blend(values, weights) as f32).to_bits()
                };
                let word = match lane.interp {
                    _ if lane.addr < SASS_ATTR_GENERIC => (fragment[((lane.addr - SASS_ATTR_POSITION) / 4) as usize] as f32).to_bits(),
                    SassInterp::Flat => values[0],
                    SassInterp::ScreenLinear => mix(screen),
                    SassInterp::Perspective => mix(perspective),
                };
                globals[lane.global as usize][lane.comp as usize][l] = word;
            }
        }
    }
}
