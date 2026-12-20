//! The particle flipbook atlas, generated procedurally once per process on a
//! worker thread (no files, no fleet round-trip). 2048² as an 8×8 grid of
//! 256 px cells:
//!
//! * rows 0–1: 16 frames of a billowing smoke puff: cauliflower billows
//!   (inverted Worley cells over value noise) that swell, rise and break up
//!   over its life. rgb = normal (for sun and flash lighting), a = density.
//! * rows 2–3: 16 frames of flame tongues licking upward. r = heat,
//!   a = coverage.
//! * row 4: col 0 and 4–7 lumpy dust clumps, cols 1–3 faceted debris chips
//!   (rgb = normal, a = coverage).
//! * row 5: 8 frames of thin curling smoke (gun smoke, steam).
//! * rows 6–7: 16 frames of a pyroclastic fireball, its rim domed by
//!   billows: r = heat (where it burns longest, the thick core most),
//!   g = fissures (the cracks its glow shows through as the crust
//!   darkens), b = optical depth (its thickness), a = coverage.
//!
//! The frames drift up and swell from one to the next, the motion the
//! shader's flow-advected cross-fade carries between them. Until the atlas
//! lands the shader draws its procedural fallback shapes, so nothing waits
//! on it.

pub const ATLAS_SIZE: usize = 2048;
pub const CELL: usize = 256;

fn hash_u32(x: i32, y: i32, z: i32) -> u32 {
    let mut h = (x as u32).wrapping_mul(0x8da6_b343) ^ (y as u32).wrapping_mul(0xd816_3841) ^ (z as u32).wrapping_mul(0xcb1a_b31f);
    h ^= h >> 13;
    h = h.wrapping_mul(0x5bd1_e995);
    h ^= h >> 15;
    h
}

fn hash3(x: i32, y: i32, z: i32) -> f32 {
    (hash_u32(x, y, z) & 0x00ff_ffff) as f32 / 16_777_215.0
}

fn noise3(x: f32, y: f32, z: f32) -> f32 {
    let (ix, iy, iz) = (x.floor(), y.floor(), z.floor());
    let (fx, fy, fz) = (x - ix, y - iy, z - iz);
    let s = |t: f32| t * t * (3.0 - 2.0 * t);
    let (ux, uy, uz) = (s(fx), s(fy), s(fz));
    let (ix, iy, iz) = (ix as i32, iy as i32, iz as i32);
    let l = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let c = |dx: i32, dy: i32, dz: i32| hash3(ix + dx, iy + dy, iz + dz);
    let a = l(l(c(0, 0, 0), c(1, 0, 0), ux), l(c(0, 1, 0), c(1, 1, 0), ux), uy);
    let b = l(l(c(0, 0, 1), c(1, 0, 1), ux), l(c(0, 1, 1), c(1, 1, 1), ux), uy);
    l(a, b, uz)
}

fn fbm(x: f32, y: f32, z: f32, octaves: u32) -> f32 {
    let (mut sum, mut amp, mut freq, mut norm) = (0.0, 0.5, 1.0, 0.0);
    for o in 0..octaves {
        let k = o as f32 * 17.3;
        sum += noise3(x * freq + k, y * freq - k, z * freq + k * 0.5) * amp;
        norm += amp;
        amp *= 0.5;
        freq *= 2.03;
    }
    sum / norm
}

/// Distance to the nearest feature point of a 2D Worley field, 0..~1. Each
/// cell's point wanders inside it along triangle waves of `t` (one hash per
/// cell: jitter and pace), so successive frames move smoothly.
fn worley(x: f32, y: f32, t: f32) -> f32 {
    let (ix, iy) = (x.floor() as i32, y.floor() as i32);
    let (fx, fy) = (x - ix as f32, y - iy as f32);
    let tri = |u: f32| 1.0 - (2.0 * (u - u.floor()) - 1.0).abs();
    let byte = |h: u32, s: u32| ((h >> s) & 255) as f32 / 255.0;
    let mut best = 4.0f32;
    for dy in -1..=1 {
        for dx in -1..=1 {
            let h = hash_u32(ix + dx, iy + dy, 0x5eed);
            let pace = 0.3 + 0.4 * byte(h, 24);
            let px = dx as f32 + 0.1 + 0.8 * tri(byte(h, 0) + t * pace) - fx;
            let py = dy as f32 + 0.1 + 0.8 * tri(byte(h, 8) + t * pace * 0.8 + byte(h, 16)) - fy;
            best = best.min(px * px + py * py);
        }
    }
    best.sqrt().min(1.0)
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn pack(r: f32, g: f32, b: f32, a: f32) -> u32 {
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    (q(a) << 24) | (q(r) << 16) | (q(g) << 8) | q(b)
}

/// One independently writable row of eight flipbook cells.
struct Sheet<'a> {
    cell: usize,
    texels: &'a mut [u32],
}

impl Sheet<'_> {
    fn put(&mut self, col: usize, x: usize, y: usize, texel: u32) {
        self.texels[y * self.cell * 8 + col * self.cell + x] = texel;
    }

    /// A density field over one cell.
    fn field(&self, f: impl Fn(f32, f32) -> f32) -> Vec<f32> {
        coords(self.cell).map(|(_, _, px, py)| f(px, py)).collect()
    }

    /// Write one cell from a density field: normals from its gradient
    /// (`relief` per unit of the cell's -1..1 span, so any cell size shades
    /// alike) blended with a sphere's, so a puff reads round, with lumpy
    /// detail.
    fn density_cell(&mut self, col: usize, dens: &[f32], relief: f32) {
        let cell = self.cell;
        let scale = relief * cell as f32 / 4.0;
        for (x, y, px, py) in coords(cell) {
            let at = |x: usize, y: usize| dens[y.min(cell - 1) * cell + x.min(cell - 1)];
            let gx = (at(x + 1, y) - at(x.saturating_sub(1), y)) * scale;
            let gy = (at(x, y + 1) - at(x, y.saturating_sub(1))) * scale;
            let r2 = (px * px + py * py).min(1.0);
            // Texture v grows DOWN; the normal's y is up.
            let (sx, sy, sz) = (px * 0.7, -py * 0.7, (1.0 - r2 * 0.49).sqrt());
            let (mut nx, mut ny, mut nz) = (sx - gx, sy + gy, sz);
            let l = (nx * nx + ny * ny + nz * nz).sqrt().max(1.0e-4);
            nx /= l;
            ny /= l;
            nz /= l;
            self.put(col, x, y, pack(nx * 0.5 + 0.5, ny * 0.5 + 0.5, nz, at(x, y)));
        }
    }
}

/// Every texel of a `cell`-pixel cell: (x, y, px, py), p in -1..1 with y
/// down.
fn coords(cell: usize) -> impl Iterator<Item = (usize, usize, f32, f32)> {
    (0..cell).flat_map(move |y| {
        (0..cell).map(move |x| {
            let px = (x as f32 + 0.5) / cell as f32 * 2.0 - 1.0;
            let py = (y as f32 + 0.5) / cell as f32 * 2.0 - 1.0;
            (x, y, px, py)
        })
    })
}

/// Inverted Worley billows over value noise: round domes packed together,
/// broken up finely, drifting up as the frame `f` advances.
fn billows(px: f32, py: f32, f: f32, seed: f32) -> f32 {
    let qy = py + f * 0.45;
    let big = 1.0 - worley(px * 2.6 + seed, qy * 2.6 + seed * 0.7, f * 0.8);
    let small = 1.0 - worley(px * 5.3 + 7.1, qy * 5.3 + 3.3, f * 1.3 + seed);
    let fine = fbm(px * 4.1 + seed, qy * 4.1, f * 1.1 + seed * 3.1, 3);
    big * 0.6 + small * 0.28 + fine * 0.25
}

fn smoke_frame(sheet: &Sheet, f: f32, seed: f32) -> Vec<f32> {
    // The puff swells and thins over its frames.
    let reach = 0.62 + 0.3 * f;
    sheet.field(|px, py| {
        let r = (px * px + py * py).sqrt();
        let fall = (1.0 - (r / reach).powi(2)).clamp(0.0, 1.0);
        let b = billows(px, py, f, seed);
        let v = (fall * 1.75 - (1.0 - b) * (0.95 + 0.4 * f)).max(0.0) * (1.0 - 0.35 * f);
        v.min(1.0) * smoothstep(1.0, 0.86, r)
    })
}

fn wisp_frame(sheet: &Sheet, f: f32) -> Vec<f32> {
    sheet.field(|px, py| {
        let curl = (py * 3.1 + f * 4.0).sin() * 0.22 * (0.4 + f);
        let band = (-((px - curl) / (0.22 + 0.25 * f)).powi(2)).exp();
        let n = fbm(px * 2.0 + 3.0, py * 3.5 + f * 2.0, f * 1.7, 4);
        let v = (band * (0.55 + n) - 0.45).max(0.0) * 1.6 * (1.0 - py * py) * (1.0 - 0.4 * f);
        v.min(1.0) * smoothstep(1.0, 0.85, (px * px + py * py).sqrt())
    })
}

fn dust_cell(sheet: &Sheet, seed: f32) -> Vec<f32> {
    sheet.field(|px, py| {
        let r = (px * px + py * py).sqrt();
        let fall = (1.0 - r * r / 0.7).clamp(0.0, 1.0);
        let n = fbm(px * 3.4 + seed, py * 3.4 + seed * 1.7, seed, 5);
        (fall * 1.8 - (1.0 - n) * 1.1).max(0.0).min(1.0) * smoothstep(1.0, 0.8, r)
    })
}

fn debris_cell(sheet: &mut Sheet, col: usize, seed: f32) {
    // A faceted chip: a radius that jumps between a few facets, domed.
    let facets = 5.0 + (seed * 3.0).floor();
    for (x, y, px, py) in coords(sheet.cell) {
        let a = py.atan2(px);
        let k = ((a / std::f32::consts::TAU + 0.5) * facets).floor();
        let rim = 0.5 + 0.35 * hash3(k as i32, seed as i32 * 7 + 3, 11);
        let r = (px * px + py * py).sqrt();
        let cover = smoothstep(rim, rim - 0.03, r);
        // Each facet tilts its own way.
        let tilt = hash3(k as i32, 5, seed as i32) * std::f32::consts::TAU;
        let (nx, ny) = (tilt.cos() * 0.45, tilt.sin() * 0.45);
        let nz = (1.0 - nx * nx - ny * ny).sqrt();
        sheet.put(col, x, y, pack(nx * 0.5 + 0.5, ny * 0.5 + 0.5, nz, cover));
    }
}

fn fire_cell(sheet: &mut Sheet, col: usize, f: f32) {
    for (x, y, px, py) in coords(sheet.cell) {
        // h = 0 at the base (bottom of the cell), 1 at the tip.
        let h = (1.0 - (py * 0.5 + 0.5)).clamp(0.0, 1.0);
        let n = fbm(px * 3.0, h * 3.0 - f * 5.0, f * 2.0, 4);
        // A rounded, soft-edged tongue: wide soft sides and a feathered
        // base, so a quad never shows its outline once additive light
        // saturates the dense middle.
        let width = 0.55 * (1.0 - h).powf(0.5) + 0.06;
        let edge = px.abs() + (n - 0.5) * 0.5 * (0.3 + h);
        let body = smoothstep(width, width * 0.1, edge);
        let tip = smoothstep(0.95, 0.4, h + (n - 0.5) * 0.5);
        let base = smoothstep(0.0, 0.3, h);
        let cover = (body * tip * base).clamp(0.0, 1.0).powf(1.4);
        let heat = cover * (1.0 - h).powf(0.7) * (0.65 + 0.35 * n);
        sheet.put(col, x, y, pack(heat, heat * heat, 0.0, cover));
    }
}

/// Frame `f` (0..1) of the fireball: a ball whose rim is pushed out by
/// billows (pyroclastic), swelling and rising, thinning into ragged smoke
/// toward its last frames.
fn fireball_cell(sheet: &mut Sheet, col: usize, f: f32) {
    for (x, y, px, py) in coords(sheet.cell) {
        let r = (px * px + py * py).sqrt();
        let b = billows(px, py, f, 4.7);
        let radius = (0.5 + 0.22 * f) * (0.78 + 0.32 * b);
        let u = r / radius;
        // The rim softens and frays as the ball turns to smoke.
        let cover = smoothstep(0.0, 0.12 + 0.2 * f, 1.0 - u - (1.0 - b) * 0.25 * f) * smoothstep(1.0, 0.86, r);
        // Chord through the ball, lumpy with the billows.
        let thick = (1.0 - u * u).max(0.0).sqrt() * (0.7 + 0.3 * b);
        let heat = (thick * (0.55 + 0.45 * b)).clamp(0.0, 1.0).powf(0.8);
        let n = fbm(px * 5.0 + 9.0, py * 5.0 + f * 0.45, f * 1.2 + 3.0, 4);
        let fissure = smoothstep(0.6, 0.95, 1.0 - (2.0 * n - 1.0).abs());
        sheet.put(col, x, y, pack(heat, fissure * cover, thick, cover));
    }
}

/// Mip levels below the 2048² base (256 px cells down to 8 px; deeper
/// levels would blend neighbouring cells).
pub const ATLAS_MIPS: usize = 5;

/// The atlas plus its box-filtered mip chain, levels concatenated largest
/// first — the `VecMipBGRAu8_32` layout.
pub fn build_atlas_mips() -> Vec<u32> {
    mip_chain(build_atlas(), ATLAS_SIZE, ATLAS_MIPS)
}

/// `base` (`size`² texels) followed by `levels` box-filtered halvings.
fn mip_chain(mut out: Vec<u32>, mut size: usize, levels: usize) -> Vec<u32> {
    let mut start = 0;
    for _ in 0..levels {
        let half = size / 2;
        let mut next = Vec::with_capacity(half * half);
        for y in 0..half {
            for x in 0..half {
                let mut acc = [0u32; 4];
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let t = out[start + (y * 2 + dy) * size + x * 2 + dx];
                    for (c, a) in acc.iter_mut().enumerate() {
                        *a += (t >> (c * 8)) & 255;
                    }
                }
                next.push(acc.iter().enumerate().fold(0u32, |v, (c, a)| v | (((a + 2) / 4) << (c * 8))));
            }
        }
        start = out.len();
        out.extend(next);
        size = half;
    }
    out
}

/// Build the whole atlas: BGRA texels, row-major, top row first.
pub fn build_atlas() -> Vec<u32> {
    build_atlas_with(CELL)
}

/// The atlas with `cell`-pixel cells (the shipped one is [`CELL`]; the
/// layout and the look per cell are the same at any size).
fn build_atlas_with(cell: usize) -> Vec<u32> {
    let mut texels = vec![0; cell * cell * 64];
    for index in 0..64 {
        paint_cell(&mut texels, cell, index);
    }
    texels
}

fn paint_cell(texels: &mut [u32], cell: usize, index: usize) {
    let (row, col) = (index / 8, index % 8);
    let mut sheet = Sheet { cell, texels: &mut texels[row * cell * cell * 8..] };
    paint_frame(&mut sheet, row, col);
}

fn paint_frame(sheet: &mut Sheet, row: usize, col: usize) {
    let f = ((row % 2) * 8 + col) as f32 / 15.0;
    match row {
        0 | 1 => sheet.density_cell(col, &smoke_frame(sheet, f, 0.0), 0.22),
        2 | 3 => fire_cell(sheet, col, f),
        4 if (1..4).contains(&col) => debris_cell(sheet, col, col as f32),
        4 => {
            let seed = if col == 0 { 1.0 } else { (col - 2) as f32 };
            sheet.density_cell(col, &dust_cell(sheet, seed * 9.1), 0.25);
        }
        5 => sheet.density_cell(col, &wisp_frame(sheet, col as f32 / 7.0), 0.156),
        _ => fireball_cell(sheet, col, f),
    }
}

use makepad_draw::makepad_platform::thread::{current_class, TaskPool};

/// Parallel rows on a worker. Inline frame jobs take one cell per turn.
pub(super) fn build_job(pool: TaskPool, cell: usize) -> impl std::future::Future<Output = Vec<u32>> {
    let mut texels = vec![0; cell * cell * 64];
    let mut index = 0;
    std::future::poll_fn(move |_| {
        if current_class().is_some() && pool.worker_count() > 0 {
            pool.scope(|scope| {
                for (row, pixels) in texels.chunks_mut(cell * cell * 8).enumerate() {
                    scope.spawn(move || {
                        let mut sheet = Sheet { cell, texels: pixels };
                        for col in 0..8 { paint_frame(&mut sheet, row, col); }
                    });
                }
            });
        } else if index < 64 {
            paint_cell(&mut texels, cell, index);
            index += 1;
            return std::task::Poll::Pending;
        }
        std::task::Poll::Ready(mip_chain(std::mem::take(&mut texels), cell * 8, ATLAS_MIPS))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Small cells keep the test fast; the layout is the same at any size.
    const TEST_CELL: usize = 32;

    fn channel(t: u32, shift: u32) -> f32 {
        ((t >> shift) & 255) as f32 / 255.0
    }

    #[test]
    fn inline_atlas_job_yields_between_cells_and_preserves_every_mip() {
        use makepad_draw::makepad_platform::thread::{Class, frame_jobs_new_frame};
        let pool = TaskPool::closed().with_inline_frame_jobs();
        let worker = pool.clone();
        let mut job = pool.submit_stepped_frame_job(Class::Visible, move || build_job(worker, TEST_CELL)).unwrap();
        for _ in 0..64 {
            frame_jobs_new_frame();
            assert!(job.try_take().is_none());
        }
        frame_jobs_new_frame();
        let serial = mip_chain(build_atlas_with(TEST_CELL), TEST_CELL * 8, ATLAS_MIPS);
        assert_eq!(job.try_take().unwrap().unwrap(), serial);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pooled_atlas_rows_match_serial_mips() {
        use makepad_draw::{Cx, makepad_platform::thread::Class};
        use std::future::Future;
        let cx = Cx::new(Box::new(|_, _| {}));
        let pool = cx.task_pool();
        let worker = pool.clone();
        let task = pool.submit(Class::Visible, move || {
            let mut job = std::pin::pin!(build_job(worker, TEST_CELL));
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            job.as_mut().poll(&mut context)
        }).unwrap();
        let pixels = std::thread::scope(|s| s.spawn(move || task.join()).join().unwrap().unwrap());
        let serial = mip_chain(build_atlas_with(TEST_CELL), TEST_CELL * 8, ATLAS_MIPS);
        assert_eq!(pixels, std::task::Poll::Ready(serial));
    }

    #[test]
    fn cells_are_filled_and_fade_at_their_edges() {
        let cell = TEST_CELL;
        let size = cell * 8;
        let atlas = build_atlas_with(cell);
        assert_eq!(atlas.len(), size * size);
        let texel = |col: usize, row: usize, x: usize, y: usize| atlas[(row * cell + y) * size + col * cell + x];
        // Smoke, flame, dust, debris, wisp and fireball frames, first and last.
        for (col, row) in [(0, 0), (7, 1), (3, 2), (0, 4), (2, 4), (0, 5), (7, 5), (0, 6), (7, 7)] {
            let covered = (0..cell * cell).filter(|i| channel(texel(col, row, i % cell, i / cell), 24) > 0.2).count();
            assert!(covered > cell * cell / 40, "cell {col},{row} is nearly empty ({covered})");
            // Corners are transparent so no quad edge ever shows.
            assert!(channel(texel(col, row, 0, 0), 24) < 0.02 && channel(texel(col, row, cell - 1, cell - 1), 24) < 0.02, "cell {col},{row}");
        }
    }

    #[test]
    fn a_fireball_is_hottest_and_thickest_at_its_core() {
        let cell = TEST_CELL;
        let size = cell * 8;
        let atlas = build_atlas_with(cell);
        // An early frame: r heat, b optical depth, a coverage.
        let texel = |x: usize, y: usize| atlas[(6 * cell + y) * size + x];
        let (core, rim) = (texel(cell / 2, cell / 2), texel(cell / 2 + cell * 3 / 10, cell / 2));
        assert!(channel(core, 24) > 0.95, "the core is solid");
        assert!(channel(core, 16) > channel(rim, 16), "the core burns hottest");
        assert!(channel(core, 0) > channel(rim, 0), "the core is thickest");
        // The last frame has cooled into ragged smoke: less of what it
        // covers is solid.
        let solid_share = |col: usize, row: usize| {
            let alpha = |i: usize| channel(atlas[(row * cell + i / cell) * size + col * cell + i % cell], 24);
            let any = (0..cell * cell).filter(|&i| alpha(i) > 0.05).count();
            (0..cell * cell).filter(|&i| alpha(i) > 0.95).count() as f32 / any.max(1) as f32
        };
        assert!(solid_share(7, 7) < solid_share(0, 6), "the late ball frays");
    }

    #[test]
    fn the_mip_chain_stops_before_cells_blend() {
        assert_eq!(CELL >> ATLAS_MIPS, 8);
        assert_eq!(ATLAS_SIZE, CELL * 8);
        let size = 16;
        let base: Vec<u32> = (0..size * size).map(|i| if (i % size) < size / 2 { 0xff00_0000 } else { 0 }).collect();
        let chain = mip_chain(base, size, 2);
        assert_eq!(chain.len(), 16 * 16 + 8 * 8 + 4 * 4);
        // A box filter: a half-covered level stays half covered.
        let last = &chain[16 * 16 + 8 * 8..];
        assert_eq!(last.iter().filter(|t| **t >> 24 == 255).count(), 8);
    }
}
