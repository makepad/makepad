//! Bakes on the native GPU, measured against the CPU evaluator and codecs.

use super::*;
use makepad_draw::makepad_platform::makepad_hal::{self as hal_api, open_flags, Hal, OpenReq};
use makepad_texcomp::{astc, bc7, rgtc, run_inline};
use makepad_texture_recipe::TextureSet;
use std::cell::RefCell;
use std::rc::Rc;

/// The recipe pass against the CPU, in bytes.
const MEAN_MAX: f64 = 1.0;
const WORST_MAX: u8 = 4;
/// How far, in dB, the GPU's blocks may fall below the CPU encoder's. ASTC is
/// held to the CPU's BC7, whose two-line modes its one line cannot follow
/// where channels go their own ways.
const BC7_LOSS_MAX: f64 = 1.5;
const BC5_LOSS_MAX: f64 = 1.5;
const ASTC_LOSS_MAX: f64 = 12.0;
/// Turns before a bake counts as hung (no wall clock).
const TURNS: usize = 20_000;

struct Rig { _window: WindowHandle, pass: DrawPass, root: DrawList2d, baker: Baker }

/// Closes its GPU session even when an assertion unwinds the test.
struct Bench { cx: Cx, id: u32, rig: Rc<RefCell<Option<Rig>>> }

impl Drop for Bench {
    fn drop(&mut self) {
        self.cx.hal_close_session();
        Hal::global().close(self.id);
    }
}

impl Bench {
    fn open() -> Self {
        let view = dvec2(16.0, 16.0);
        let rig: Rc<RefCell<Option<Rig>>> = Rc::new(RefCell::new(None));
        let drawn = rig.clone();
        let mut cx = Cx::new(Box::new(move |cx, event| {
            if matches!(event, Event::Startup) {
                cx.with_vm(|vm| {
                    vm.capture_errors();
                    makepad_draw::makepad_platform::script::script_mod(vm);
                    makepad_draw::script_mod(vm);
                    crate::script_mod(vm);
                    let errors = vm.take_errors();
                    assert!(errors.is_empty(), "bake script errors: {errors:#?}");
                });
                let mut window = WindowHandle::new(cx);
                window.configure_window(cx, view, dvec2(0.0, 0.0), false, "Texture bake".into());
                let pass = DrawPass::new_with_name(cx, "texture bake window");
                window.set_pass(cx, &pass);
                pass.set_window_clear_color(cx, vec4(0.0, 0.0, 0.0, 1.0));
                *drawn.borrow_mut() = Some(Rig { _window: window, pass, root: DrawList2d::new(cx), baker: Baker::default() });
            }
            if let Event::Draw(event) = event {
                let mut guard = drawn.borrow_mut();
                let Some(r) = guard.as_mut() else { return };
                let mut draw = CxDraw::new(cx, event);
                let mut cx = Cx2d::new(&mut draw);
                cx.begin_pass(&r.pass, None);
                r.root.begin_always(&mut cx);
                cx.begin_root_turtle(view, Layout::flow_overlay());
                r.baker.draw(cx.cx);
                cx.end_pass_sized_turtle();
                r.root.end(&mut cx);
                cx.end_pass(&r.pass);
            }
        }));
        cx.init_cx_os();
        let info = Hal::global().open(&OpenReq {
            backend: if cfg!(target_vendor = "apple") { hal_api::backend_id::METAL } else if cfg!(windows) { hal_api::backend_id::D3D11 } else { hal_api::backend_id::AUTO },
            flags: open_flags::OFFSCREEN_WINDOWS | open_flags::RETAIN_WINDOWS,
            dpi_hint: 1.0,
            ..OpenReq::default()
        });
        assert_ne!(info.session, 0, "no GPU session");
        let mut bench = Bench { cx, id: info.session, rig };
        bench.cx.hal_attach_session(info);
        assert_ne!(info.backend, hal_api::backend_id::HEADLESS, "the bake needs a real GPU");
        for _ in 0..TURNS {
            if bench.rig.borrow().is_some() { break; }
            assert!(bench.cx.hal_session_turn(1_000_000, false), "HAL ended starting");
        }
        bench
    }

    fn bake(&mut self, plans: Vec<BakePlan>) -> Vec<BakedSet> {
        let ids: Vec<BakeId> = plans.into_iter().map(|p| self.rig.borrow_mut().as_mut().expect("started").baker.queue(p)).collect();
        let mut done = Vec::new();
        for _ in 0..TURNS {
            done.extend(self.rig.borrow_mut().as_mut().unwrap().baker.take(&mut self.cx));
            if done.len() == ids.len() { break; }
            self.cx.redraw_all();
            assert!(self.cx.hal_session_turn(1_000_000, true), "HAL ended baking");
        }
        assert_eq!(done.iter().map(|(id, _)| *id).collect::<Vec<_>>(), ids, "every bake comes back, in order");
        done.into_iter().map(|(_, set)| set.unwrap()).collect()
    }
}

fn orm_of(set: &BakedSet) -> &BakedMap { set.orm.as_ref().expect("a model's set") }

/// Mean and worst difference of `channels` of two RGBA images.
fn difference(a: &[u8], b: &[u8], channels: std::ops::Range<usize>) -> (f64, u8) {
    assert_eq!(a.len(), b.len());
    let (mut sum, mut worst, mut count) = (0u64, 0, 0);
    for (a, b) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
        for c in channels.clone() { let d = a[c].abs_diff(b[c]); sum += d as u64; worst = worst.max(d); count += 1; }
    }
    (sum as f64 / count as f64, worst)
}
fn psnr(a: &[u8], b: &[u8], channels: std::ops::Range<usize>) -> f64 {
    assert_eq!(a.len(), b.len());
    let (mut sum, mut count) = (0.0, 0.0);
    for (a, b) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
        for c in channels.clone() { sum += (a[c] as f64 - b[c] as f64).powi(2); count += 1.0; }
    }
    10.0 * (255.0f64 * 255.0 / (sum / count).max(1e-9)).log10()
}
fn decode_bc5(data: &[u8], side: usize) -> Vec<u8> {
    rgtc::decode_image(data, side as u32, side as u32, 2).chunks_exact(2).flat_map(|c| [c[0], c[1], 255, 255]).collect()
}
fn decode_astc(data: &[u8], side: usize) -> Vec<u8> {
    let across = side.div_ceil(4);
    let mut out = vec![0; side * side * 4];
    for (i, block) in data.chunks_exact(16).enumerate() {
        let texels = astc::decode_block(block.try_into().unwrap()).unwrap_or_else(|| panic!("block {i} is no ASTC block: {block:02x?}"));
        for (k, texel) in texels.iter().enumerate() {
            let (x, y) = (i % across * 4 + k % 4, i / across * 4 + k / 4);
            if x < side && y < side { out[(y * side + x) * 4..][..4].copy_from_slice(texel); }
        }
    }
    out
}
/// The CPU's closed tile without its repeated last row and column: colour with
/// coverage, normals with height, and roughness in green.
fn open_tile(set: &TextureSet, n: usize) -> [Vec<u8>; 3] {
    // It repeats without a seam, so a bake that matches it does.
    let texel = |x: usize, y: usize| { let i = (y * (n + 1) + x) * 4; (&set.albedo[i..][..4], &set.normal[i..][..4]) };
    assert!((0..=n).all(|k| texel(0, k) == texel(n, k) && texel(k, 0) == texel(k, n)), "the tile closes");
    let mut out = [Vec::new(), Vec::new(), Vec::new()];
    for y in 0..n { for x in 0..n {
        let i = y * (n + 1) + x;
        let (c, v) = (&set.albedo[i * 4..][..4], &set.normal[i * 4..][..4]);
        out[0].extend([c[0], c[1], c[2], set.model_alpha.as_ref().map_or(255, |a| a[i])]);
        out[1].extend([v[0], v[1], v[2], c[3]]);
        out[2].extend([0, v[3], 0, 0]);
    } }
    out
}

fn linear(c: u8) -> f64 { let c = c as f64 / 255.0; if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) } }
fn byte(v: f64) -> u8 { (v.clamp(0.0, 1.0) * 255.0).round() as u8 }

/// The occlusion a height tile gives itself, in red of an RGBA image.
fn occlusion(normal: &[u8], n: usize, strength: f64) -> Vec<u8> {
    let height = |x: i64, y: i64| normal[(y.rem_euclid(n as i64) as usize * n + x.rem_euclid(n as i64) as usize) * 4 + 3] as f64 / 255.0;
    let mut out = Vec::new();
    for y in 0..n as i64 { for x in 0..n as i64 {
        let mut open = 0.0;
        for (dx, dy) in [(1.0, 0.0), (1.0, 1.0), (0.0, 1.0), (-1.0, 1.0), (-1.0, 0.0), (-1.0, -1.0), (0.0, -1.0), (1.0, -1.0f64)] {
            let long = (dx * dx + dy * dy).sqrt();
            let horizon = [1.0, 3.0, 9.0].iter().fold(0.0f64, |horizon, ring| {
                let ring = ring * (n as f64 / 256.0).max(1.0);
                let (tx, ty) = ((dx / long * ring + 0.5).floor(), (dy / long * ring + 0.5).floor());
                horizon.max((height(x + tx as i64, y + ty as i64) - height(x, y)) * 0.01 * strength * n as f64 / (tx * tx + ty * ty).sqrt())
            });
            open += 1.0 / (1.0 + horizon * horizon) / 8.0;
        }
        out.extend([byte(open), 0, 0, 0]);
    } }
    out
}

/// A level of each map averaged from the full one's bytes: colour in linear
/// light by coverage, normals made whole again, and roughness with what the
/// normals lost.
fn averaged(set: &BakedSet, level: usize) -> [Vec<u8>; 3] {
    let (n, step) = (set.normal.size, 1 << level);
    let (color, normal, orm) = (set.base_color.level(0), set.normal.level(0), orm_of(set).level(0));
    let mut out = [Vec::new(), Vec::new(), Vec::new()];
    for y in 0..n / step { for x in 0..n / step {
        let (mut c, mut weight, mut cover, mut v, mut ao, mut r4) = ([0.0; 3], 0.0, 0.0, [0.0; 3], 0.0, 0.0);
        for i in (0..step * step).map(|k| ((y * step + k / step) * n + x * step + k % step) * 4) {
            let a = color[i + 3] as f64 / 255.0;
            let w = a * 0.999 + 0.001;
            for k in 0..3 { c[k] += linear(color[i + k]) * w; }
            weight += w;
            cover += a;
            let t = [0, 1, 2].map(|k| normal[i + k] as f64 / 127.5 - 1.0);
            let long = t.iter().map(|t| t * t).sum::<f64>().sqrt();
            for k in 0..3 { v[k] += t[k] / long; }
            ao += orm[i] as f64 / 255.0;
            r4 += (orm[i + 1] as f64 / 255.0).powi(4);
        }
        let count = (step * step) as f64;
        out[0].extend(c.map(|c| { let c = c / weight; byte(if c <= 0.0031308 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 }) }));
        out[0].push(byte(cover / count));
        let long = v.iter().map(|v| v * v).sum::<f64>().sqrt();
        out[1].extend(v.map(|v| byte(v / long * 0.5 + 0.5)));
        out[1].push(0);
        let (len, r4) = (long / count, r4 / count);
        // As Blinn-Phong powers: 1/s' = 1/s + (1 - |n|) / |n|; full roughness
        // has no power left to lose.
        let inverse = r4 / (2.0 * (1.0 - r4)) + (1.0 - len) / len;
        let folded = if r4 < 1.0 { 2.0 * inverse / (1.0 + 2.0 * inverse) } else { 1.0 };
        out[2].extend([byte(ao / count), byte(folded.powf(0.25)), orm[2], 255]);
    } }
    out
}

#[test]
fn gpu_bakes_match_the_cpu_and_its_codecs() {
    let n = 128;
    let mut bench = Bench::open();
    let recipes = recipes(41);
    let plans = [Encoding::Rgba8, Encoding::Bc, Encoding::Astc4x4].into_iter()
        .flat_map(|encoding| recipes.iter().map(move |(_, p)| BakePlan::new(p, n, 0.25, encoding).unwrap())).collect();
    let sets = bench.bake(plans);
    let mut broken = Vec::new();
    let mut check = |ok: bool, what: String| { println!("[bake] {}{what}", if ok { "" } else { "BROKEN " }); if !ok { broken.push(what); } };
    for (i, (name, program)) in recipes.iter().enumerate() {
        let (plain, bc, astc) = (&sets[i], &sets[i + 4], &sets[i + 8]);
        let mut closed = program.clone();
        closed.size = n as u32 + 1;
        let cpu = open_tile(&closed.evaluate().unwrap(), n);
        for (map, gpu, cpu, channels) in [("colour", &plain.base_color, &cpu[0], 0..4), ("normal and height", &plain.normal, &cpu[1], 0..4), ("roughness", orm_of(plain), &cpu[2], 1..2)] {
            let (mean, worst) = difference(gpu.level(0), cpu, channels);
            check(mean <= MEAN_MAX && worst <= WORST_MAX, format!("{name} {map}: mean {mean:.4}, worst {worst} of 255 from the CPU"));
        }
        check(orm_of(plain).level(0).chunks_exact(4).all(|c| c[2] == 64), format!("{name}: metalness is the plan's"));
        let strength = program.outputs.as_ref().unwrap().normal_strength as f64;
        let (mean, worst) = difference(orm_of(plain).level(0), &occlusion(plain.normal.level(0), n, strength), 0..1);
        check(mean <= MEAN_MAX && worst <= WORST_MAX, format!("{name} occlusion: mean {mean:.4}, worst {worst}"));
        for level in 1..=n.ilog2() as usize {
            let cpu = averaged(plain, level);
            for (map, gpu, cpu, channels) in [("colour", &plain.base_color, &cpu[0], 0..4), ("normal", &plain.normal, &cpu[1], 0..3), ("orm", orm_of(plain), &cpu[2], 0..4)] {
                let (mean, worst) = difference(gpu.level(level), cpu, channels);
                check(mean <= MEAN_MAX && worst <= WORST_MAX, format!("{name} level {level} {map}: mean {mean:.4}, worst {worst} from the average"));
            }
        }
        // Every level of the chain down to one block, against the plain bake's.
        for level in 0..=n.ilog2() as usize - 2 {
            let side = n >> level;
            let s = side as u32;
            let theirs7 = |plain: &[u8]| bc7::decode_image(&bc7::encode_image(plain, s, s, &run_inline).unwrap(), s, s).unwrap();
            let (color, normal, orm) = (plain.base_color.level(level), plain.normal.level(level), orm_of(plain).level(level));
            let mut results = Vec::new();
            for (map, plain, ours7, ours_astc) in [("colour", color, &bc.base_color, &astc.base_color), ("orm", orm, orm_of(bc), orm_of(astc))] {
                let theirs = psnr(plain, &theirs7(plain), 0..4);
                results.push((format!("BC7 {map}"), psnr(plain, &bc7::decode_image(ours7.level(level), s, s).unwrap(), 0..4), theirs, BC7_LOSS_MAX));
                results.push((format!("ASTC {map}"), psnr(plain, &decode_astc(ours_astc.level(level), side), 0..4), theirs, ASTC_LOSS_MAX));
            }
            let theirs = psnr(normal, &decode_bc5(&rgtc::encode_bc5_image(normal, s, s, &run_inline), side), 0..2);
            results.push(("BC5 normal".into(), psnr(normal, &decode_bc5(bc.normal.level(level), side), 0..2), theirs, BC5_LOSS_MAX));
            // ASTC holds x and y on one line; BC7 of the same two is its measure.
            let flat: Vec<u8> = normal.chunks_exact(4).flat_map(|c| [c[0], c[1], 255, 255]).collect();
            results.push(("ASTC normal".into(), psnr(normal, &decode_astc(astc.normal.level(level), side), 0..2), psnr(&flat, &theirs7(&flat), 0..2), ASTC_LOSS_MAX));
            for (map, ours, theirs, loss) in results { check(ours >= theirs - loss, format!("{name} level {level} {map}: {ours:.2} dB, the CPU's {theirs:.2}")); }
        }
    }
    assert!(broken.is_empty(), "the bake:\n{}", broken.join("\n"));
}

/// A painted layer's two maps against the CPU's, which packs its own the same
/// way, and against the codec.
#[test]
fn a_layer_carries_height_and_roughness_in_its_alphas() {
    let n = 128;
    let mut bench = Bench::open();
    let recipes = recipes(17);
    let sets = bench.bake([Encoding::Rgba8, Encoding::Bc, Encoding::Astc4x4].into_iter().flat_map(|encoding| recipes.iter().map(move |(_, p)| BakePlan::layer(p, n, encoding).unwrap())).collect());
    for (i, (name, program)) in recipes.iter().enumerate() {
        let (plain, bc, astc) = (&sets[i], &sets[i + 4], &sets[i + 8]);
        let mut closed = program.clone();
        closed.size = n as u32 + 1;
        let cpu = closed.evaluate().unwrap();
        let open = |map: &[u8]| map.chunks_exact((n + 1) * 4).take(n).flat_map(|row| row[..n * 4].to_vec()).collect::<Vec<u8>>();
        for (map, gpu, cpu) in [("colour and height", &plain.base_color, open(&cpu.albedo)), ("normal and roughness", &plain.normal, open(&cpu.normal))] {
            let (mean, worst) = difference(gpu.level(0), &cpu, 0..4);
            assert!(mean <= MEAN_MAX && worst <= WORST_MAX, "{name} {map}: mean {mean:.4}, worst {worst} of 255 from the CPU");
        }
        assert!([plain, bc, astc].iter().all(|set| set.orm.is_none()));
        for level in 0..=n.ilog2() as usize - 2 {
            let (side, s) = (n >> level, (n >> level) as u32);
            // Blocks leave z out of a normal.
            let flat: Vec<u8> = plain.normal.level(level).chunks_exact(4).flat_map(|c| [c[0], c[1], 255, c[3]]).collect();
            for (map, plain, bc, astc) in [("colour", plain.base_color.level(level), &bc.base_color, &astc.base_color), ("normal", &flat[..], &bc.normal, &astc.normal)] {
                let theirs = psnr(plain, &bc7::decode_image(&bc7::encode_image(plain, s, s, &run_inline).unwrap(), s, s).unwrap(), 0..4);
                for (codec, ours, loss) in [("BC7", bc7::decode_image(bc.level(level), s, s).unwrap(), BC7_LOSS_MAX), ("ASTC", decode_astc(astc.level(level), side), ASTC_LOSS_MAX)] {
                    let ours = psnr(plain, &ours, 0..4);
                    println!("[layer] {name} level {level} {codec} {map}: {ours:.2} dB, the CPU's {theirs:.2}");
                    assert!(ours >= theirs - loss, "{name} level {level} {codec} {map}: {ours:.2} dB, the CPU's {theirs:.2}");
                }
            }
        }
    }
}

/// A level's worth of recipes through one baker, each of four shapes with six
/// seeds, a few passes a frame. MAKEPAD_BAKE_SIDES=1024,2048 bakes them at
/// those sides instead and prints what they cost.
#[test]
fn twenty_four_recipes_share_a_baker() {
    let sides: Vec<usize> = std::env::var("MAKEPAD_BAKE_SIDES").map_or(vec![32], |v| v.split(',').map(|s| s.parse().unwrap()).collect());
    let shelf: Vec<Program> = (0..6).flat_map(|seed| recipes(seed * 101 + 7).map(|(_, p)| p)).collect();
    let mut bench = Bench::open();
    let encoding = if cfg!(target_vendor = "apple") { [Encoding::Bc, Encoding::Astc4x4] } else { [Encoding::Bc, Encoding::Rgba8] };
    for encoding in encoding {
        // Compiles the pipelines, which a host does once.
        let started = std::time::Instant::now();
        bench.bake(shelf[..4].iter().map(|p| BakePlan::new(p, 32, 0.0, encoding).unwrap()).collect());
        println!("[shelf] {encoding:?}: the first four bakes with their pipelines {:.0} ms", started.elapsed().as_secs_f64() * 1e3);
        for &side in &sides {
            bench.rig.borrow_mut().as_mut().unwrap().baker.texels_a_frame = if side > 32 { 16 << 20 } else { side * side * 3 };
            bench.cx.gpu_prof_recording(30);
            let started = std::time::Instant::now();
            let plans: Vec<BakePlan> = shelf.iter().map(|p| BakePlan::new(p, side, 0.0, encoding).unwrap()).collect();
            let lowered = started.elapsed();
            let sets = bench.bake(plans);
            let wall = started.elapsed();
            for set in &sets {
                for map in [&set.base_color, &set.normal, orm_of(set)] { assert_eq!((map.size, map.data.len()), (side, BakedMap::chain_bytes(map.format, side))); }
            }
            assert!(sets.iter().enumerate().all(|(i, a)| sets[..i].iter().all(|b| a.base_color != b.base_color)), "each recipe is its own");
            let layers: Vec<&BakedMap> = sets.iter().map(|s| &s.base_color).collect();
            assert!(texture_array(&layers, TextureWrap::Repeat).is_ok());
            println!("[shelf] {encoding:?} 24 at {side}: {:.0} ms in all, {:.1} ms of it lowering, {} MB of targets", wall.as_secs_f64() * 1e3, lowered.as_secs_f64() * 1e3,
                bench.rig.borrow().as_ref().unwrap().baker.target_bytes() >> 20);
            bench.report_gpu();
        }
    }
}

impl Bench {
    /// Prints the GPU time of the bake passes recorded since the last report.
    fn report_gpu(&mut self) {
        for _ in 0..30 {
            self.cx.gpu_prof_recording(30);
            assert!(self.cx.hal_session_turn(1_000_000, false), "HAL ended profiling");
        }
        let mut spent = std::collections::BTreeMap::<String, (usize, f64)>::new();
        if let Some(rec) = self.cx.gpu_prof_recording(30) {
            for pass in rec.frames.iter().flat_map(|f| &f.passes).filter(|p| p.end > p.start && rec.s(p.name).starts_with("bake")) {
                let of = spent.entry(rec.s(pass.name).to_string()).or_default();
                of.0 += 1;
                of.1 += (pass.end - pass.start) as f64 / 1e6;
            }
        }
        self.cx.gpu_prof_stop();
        println!("[shelf] GPU {:.1} ms: {}", spent.values().map(|v| v.1).sum::<f64>(), spent.iter().map(|(name, (n, ms))| format!("{name} {ms:.1} ({n})")).collect::<Vec<_>>().join(", "));
    }
}
