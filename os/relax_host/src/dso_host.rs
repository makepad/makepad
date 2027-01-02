//! Hardware Mali-T860 + Rigol DHO924S host wiring:
//! - Registers `MaliBackend` (`backend_id::MALI`), `dialect::MIDGARD` (`MaliDrawBinary`), and the
//!   bare-metal DHO924S C-ABI bridge symbols (`dho900_bridge`).
//! - `/mali/verify`: self-contained `Cx` + `MaliBackend` smoke render (`DrawQuad` + `DrawColor` +
//!   `DrawText` compiled to Midgard VLIW and rendered on hardware Mali-T860 onto the live 1024x600
//!   LCD), measuring and logging FPS; then the silicon micro-probes (`mali_midgard::f16_probes` and
//!   `mali_midgard::clip_probes`), each a 64x64 quad read back at its center pixel.
//! - `/apps/dso`: launches the full Relax ARM64 JIT domain compiling and executing `/apps/dso`
//!   against the registered `Hal::global()` (`MaliBackend`) and `dho900_bridge` host symbols.
//!   When the commercial pack holds `/src/apps/commercial/dso/Cargo.toml`, the cached JIT boot
//!   (`app_boot::boot_cached_jit_app`) runs `makepad-dso` from it instead.

use makepad_os_relax_host::hal_mali;
pub use makepad_os_relax_host::init_mali_and_dho900;
use makepad_hal::buffers::CmdWriter;
use makepad_hal::types::{Attr, Id as HalId, PipelineDesc};
use makepad_hal::{backend_id, dialect, Hal, OpenReq};
use makepad_os_core::abi::KernelPalTable;
use makepad_os_mali::desc::MaliFormat;
use makepad_os_mali_midgard::binary::{MaliDrawBinary, MaliStageBinary, MaliVarying};
use makepad_os_mali_midgard::clip_probes::all_clip_probes;
use makepad_os_mali_midgard::f16_probes::{all_f16_probes, check_bgra8_within_1_lsb, F16ProbeSpec, F16ProbeStage};
use makepad_os_mali_midgard::isa::VaryInterp;
use makepad_widgets::*;
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

pub const MALI_VERIFY: &str = "/mali/verify";
/// The panel, for the probes when the smoke render gives no size.
const PANEL_SIZE: (u32, u32) = (1024, 600);
pub const DSO_APP_DIR: &str = "/apps/dso";
const DSO_UNITS_JSON: &str = "/apps/dso/units.json";
const DSO_MAIN_RS: &str = "/apps/dso/src/main.rs";
const HOST_API_RS: &str = "/apps/host_api/src/lib.rs";

static LEXER_REGISTERED: Once = Once::new();

fn prepare_relax_for_apps() {
    std::env::set_var("RELAX_STD", "/std");
    std::env::set_var("HOME", "/tmp");
    std::env::set_var("RELAX_CACHE_DIR", "/tmp/relax");
    LEXER_REGISTERED.call_once(|| {
        relax_compiler::lexer::register_raw_body(&["script_mod"]);
    });
    relax_compiler::pmhost::install();
    relax_compiler::jit::CHECK_FIRST.store(false, Ordering::Relaxed);
}

// =================================================================================================
// `/mali/verify`: self-contained `Cx` + `MaliBackend` Midgard VLIW smoke render + FPS benchmark
// =================================================================================================

#[derive(Default)]
struct VerifyApp {
    ui: WidgetRef,
    shaders: Vec<(&'static str, makepad_platform::DrawShaderId)>,
    startup_error: Option<String>,
}

impl VerifyApp {
    fn startup(&mut self, cx: &mut Cx) -> Result<(), String> {
        cx.with_vm(|vm| {
            makepad_platform::script::script_mod(vm);
            makepad_widgets::script_mod(vm);
        });

        macro_rules! verify_shader {
            ($name:literal, $shader:ty, $source:literal) => {{
                // A shader compiles when it is first drawn; ask for it now to inspect its code.
                let id = cx
                    .with_vm(|vm| {
                        let value = vm.eval(makepad_platform::makepad_script::ScriptMod::new(
                            "", "", $name, 0, 0, $source, &[],
                        ));
                        <$shader>::script_from_value(vm, value).draw_vars.shader_id_in(vm)
                    })
                    .ok_or_else(|| format!("{}: no compiled Midgard shader", $name))?;
                let code = cx.draw_shaders.shaders[id.index]
                    .mapping
                    .hal_code
                    .as_deref()
                    .ok_or_else(|| format!("{}: missing MKPMAL1 hal_code", $name))?;
                let bin = MaliDrawBinary::decode(code)
                    .map_err(|e| format!("{}: MKPMAL1 decode failed: {e}", $name))?;
                println!(
                    "[mali-verify] {}: {} B MKPMAL1 (vs {} B / {} r, fs {} B / {} r, {} varyings, {} tex)",
                    $name,
                    code.len(),
                    bin.vertex.code_bytes.len(),
                    bin.vertex.work_reg_count,
                    bin.fragment.code_bytes.len(),
                    bin.fragment.work_reg_count,
                    bin.varyings.len(),
                    bin.textures.len(),
                );
                self.shaders.push(($name, id));
            }};
        }

        verify_shader!("DrawQuad", DrawQuad, "mod.draw.DrawQuad{}");
        verify_shader!("DrawColor", DrawColor, "mod.draw.DrawColor{}");
        verify_shader!("DrawText", DrawText, "mod.draw.DrawText{}");

        self.ui = cx.with_vm(|vm| {
            vm.capture_errors();
            let value = script_eval!(vm, {
                use mod.prelude.widgets.*
                Root{
                    main := Window{
                        window.inner_size: vec2(1024, 600)
                        show_caption_bar: false
                        body +: {
                            flow: Down
                            padding: Inset{left: 32 top: 28}
                            spacing: 16
                            title := Label{text: "MakepadOS Mali-T860 MP4 Hardware Verify"}
                            status := Label{text: "DrawQuad + DrawColor + DrawText (Midgard VLIW)"}
                            action := Button{width: 180 height: 48 text: "Hardware GPU"}
                        }
                    }
                }
            });
            let root = WidgetRef::script_from_value(vm, value);
            let errors = vm.take_errors();
            if errors.is_empty() { Ok(root) } else { Err(errors.join("\n")) }
        })?;
        set_ui_root(cx, &self.ui);
        cx.redraw_all();
        Ok(())
    }

    fn event(&mut self, cx: &mut Cx, event: &Event) {
        if matches!(event, Event::Startup) {
            self.startup_error = self.startup(cx).err();
        }
        self.ui.handle_event(cx, event, &mut Scope::empty());
    }
}

/// Run the `/mali/verify` hardware Mali-T860 smoke render (logging measured FPS), then the
/// silicon micro-probes. Both probe sets run whatever the smoke render or the first set finds.
pub fn mali_verify_main(pal: &'static KernelPalTable) -> bool {
    init_mali_and_dho900(pal);
    let smoke = run_mali_verify();
    let (fb_w, fb_h) = smoke.as_ref().map_or(PANEL_SIZE, |&(_, w, h)| (w, h));
    let results = [smoke.map(|(detail, ..)| detail), run_f16_probes(fb_w, fb_h), run_clip_probes(fb_w, fb_h)];
    let passed = results.iter().all(|r| r.is_ok());
    let detail = results.map(|r| r.unwrap_or_else(|e| e)).join(" ");
    let verdict = if passed { Ok(detail) } else { Err(detail) };
    match verdict {
        Ok(detail) => {
            println!("MAKEPADOS_MALI_VERIFY_PASS: {detail}");
            true
        }
        Err(err) => {
            println!("[FAIL] mali_verify: {err}");
            false
        }
    }
}

fn run_mali_verify() -> Result<(String, u32, u32), String> {
    let app = Rc::new(RefCell::new(VerifyApp::default()));
    let events = app.clone();
    let mut cx = Cx::new(Box::new(move |cx, ev| events.borrow_mut().event(cx, ev)));
    cx.init_cx_os();
    cx.set_shader_const_table_mode(false);

    let hal = Hal::global();
    let info = hal.open(&OpenReq {
        backend: backend_id::MALI,
        app_key: 0x0860_0001,
        flags: 0,
        dpi_hint: 1.0,
        parent: 0,
    });
    if info.session == 0 || info.backend != backend_id::MALI || info.dialect != dialect::MIDGARD {
        if info.session != 0 {
            hal.close(info.session);
        }
        return Err(format!(
            "Mali HAL session refused: session={} backend={} dialect={}",
            info.session, info.backend, info.dialect
        ));
    }
    let sid = info.session;
    cx.hal_attach_session(info);

    let result = (|| -> Result<(String, u32, u32), String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        // Wait for startup, shader compilation, and first completed hardware frame.
        while Instant::now() < deadline {
            if !cx.hal_session_turn(2_000_000, true) {
                return Err("Mali verify session ended early".into());
            }
            if let Some(err) = app.borrow_mut().startup_error.take() {
                return Err(err);
            }
            let ready = {
                let a = app.borrow();
                a.shaders.len() == 3 && a.shaders.iter().all(|(_, id)| cx.draw_shader_ready(*id, false))
            };
            if ready && cx.frame_completion_serial() > 0 {
                break;
            }
        }
        if cx.frame_completion_serial() == 0 {
            return Err("timed out waiting for first Mali-T860 hardware frame".into());
        }

        // Benchmark 30 live hardware frames on Mali-T860 MP4 and log exact FPS.
        const BENCH_FRAMES: u64 = 30;
        let start_stats = hal_mali::stats();
        let t0 = Instant::now();
        for i in 0..BENCH_FRAMES {
            if hal_mali::stats().errors >= 2 {
                break;
            }
            app.borrow()
                .ui
                .label(&mut cx, ids!(status))
                .set_text(&mut cx, &format!("Hardware Mali-T860 frame {}/{BENCH_FRAMES}", i + 1));
            let prev = cx.frame_completion_serial();
            cx.redraw_all();
            let frame_deadline = Instant::now() + Duration::from_secs(5);
            while cx.frame_completion_serial() == prev {
                if !cx.hal_session_turn(1_000_000, true) {
                    return Err("Mali verify session ended during frame benchmark".into());
                }
                if Instant::now() >= frame_deadline {
                    return Err(format!("frame {} timed out", i + 1));
                }
            }
        }
        let elapsed = t0.elapsed();
        let end_stats = hal_mali::stats();
        let frames = end_stats.frames.saturating_sub(start_stats.frames);
        let draws = end_stats.draws.saturating_sub(start_stats.draws);
        let secs = elapsed.as_secs_f64().max(1e-6);
        let fps = (frames as f64) / secs;
        let gpu_ns = end_stats.total_gpu_ns.saturating_sub(start_stats.total_gpu_ns);
        let gpu_timing = if frames > 0 && gpu_ns > 0 {
            let avg_ns = gpu_ns as f64 / frames as f64;
            format!("gpu avg {:.2} ms (~{:.1} unpaced FPS)", avg_ns / 1e6, 1e9 / avg_ns)
        } else {
            "gpu timing unavailable".to_string()
        };

        let px = hal
            .window_pixels(sid, None)
            .ok_or("Mali framebuffer readback returned None")?;
        let nonzero = px.rgba.chunks_exact(4).filter(|p| p[0] != 0 || p[1] != 0 || p[2] != 0).count();
        let mut hist = std::collections::BTreeMap::<u32, usize>::new();
        for p in px.rgba.chunks_exact(4) {
            let k = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
            *hist.entry(k).or_insert(0) += 1;
        }
        let mut top: Vec<(u32, usize)> = hist.into_iter().collect();
        top.sort_by(|a, b| b.1.cmp(&a.1));
        let top_str: Vec<String> = top.iter().take(6).map(|(c, n)| format!("{c:#010x}:{n}")).collect();

        println!(
            "[mali-verify] rendered {frames} hardware frames ({draws} draws): wall {:.1} ms ({fps:.1} FPS, VSYNC-paced) | {gpu_timing} (fb {}x{}, {nonzero} lit pixels, unique_colors={}, top=[{}], errors={})",
            secs * 1000.0,
            px.w,
            px.h,
            top.len(),
            top_str.join(", "),
            end_stats.errors,
        );
        // Compact 64x15 luminance preview of the hardware-rendered 1024x600 framebuffer.
        const RAMP: &[u8] = b" .:-=+*#%@";
        for gy in 0..15usize {
            let y = gy * (px.h as usize) / 15 + (px.h as usize) / 30;
            let mut row = String::with_capacity(64);
            for gx in 0..64usize {
                let x = gx * (px.w as usize) / 64 + (px.w as usize) / 128;
                let off = (y * (px.w as usize) + x) * 4;
                let lum = if off + 3 < px.rgba.len() {
                    (px.rgba[off] as usize * 3 + px.rgba[off + 1] as usize * 6 + px.rgba[off + 2] as usize) / 10
                } else {
                    0
                };
                row.push(RAMP[(lum * (RAMP.len() - 1)) / 255] as char);
            }
            println!("[mali-fb] |{row}|");
        }
        if end_stats.errors != 0 {
            return Err(format!("Mali hardware reported {} submit errors", end_stats.errors));
        }
        Ok((
            format!(
                "backend=mali dialect=midgard shaders=3 frames={frames} draws={draws} fps={fps:.1} fb={}x{}",
                px.w, px.h
            ),
            px.w,
            px.h,
        ))
    })();

    cx.hal_close_session();
    hal.close(sid);
    result
}

// =================================================================================================
// `/mali/verify`: silicon micro-probes (`mali_midgard::f16_probes`, `mali_midgard::clip_probes`)
// =================================================================================================

/// Side of each probe's quad, in framebuffer pixels.
const PROBE_QUAD: u32 = 64;
/// Horizontal pitch between probe quads, so a stale readback can never show another probe's pixel
/// at this one's center.
const PROBE_PITCH: u32 = 96;
const PROBE_ANSWER: Duration = Duration::from_secs(5);

const PROBE_WINDOW: HalId = HalId::new(0, 1);
const PROBE_INDICES: HalId = HalId::new(1, 1);

fn probe_pipe(index: u32) -> HalId {
    HalId::new(16 + index, 1)
}

fn probe_vb(index: u32) -> HalId {
    HalId::new(32 + index, 1)
}

/// A probe's raw Midgard stages as an MKPMAL1 pipeline: geometry is `[pos.xyzw, attr1.rgba]`
/// (`LD_ATTR` 0 and 1), varyings follow the probe's descriptors, with an unused `f16` pad slot
/// when the probe's record stride is wider than its varyings (`T_F16_VARY_16_MASKF`).
fn probe_pipeline(spec: &F16ProbeSpec, uses_discard: bool) -> Result<Vec<u8>, String> {
    let stage = |s: &F16ProbeStage, uses_discard| MaliStageBinary {
        first_tag: s.first_tag,
        work_reg_count: s.work_reg_count,
        uniform_reg_count: 0,
        ubo_count: 0,
        uses_discard,
        reads_fragcoord: false,
        code_bytes: s.code_bytes.clone(),
    };
    let mut varyings = Vec::with_capacity(spec.varying_meta.len() + 1);
    for (k, v) in spec.varying_meta.iter().enumerate() {
        let (lanes, is_f16) = (1..=4u8)
            .flat_map(|n| [(n, false), (n, true)])
            .find(|&(n, h)| MaliFormat::lanes_for(n, h) == v.format)
            .ok_or_else(|| format!("{}: varying format {:?} has no lane count", spec.name, v.format))?;
        if usize::from(v.slot) != k + 1 {
            return Err(format!("{}: varying slots must run 1.. in order", spec.name));
        }
        // The `LD_VARY` word carries the interpolation mode; the backend never reads this field.
        varyings.push(MaliVarying { slot: v.slot, lanes, interp: VaryInterp::Perspective, is_f16, byte_offset: v.byte_offset });
    }
    let mut bin = MaliDrawBinary {
        vertex: stage(&spec.vertex, false),
        fragment: stage(&spec.fragment, uses_discard),
        geometry_words: 8,
        instance_words: 0,
        geometry: Vec::new(),
        instance: Vec::new(),
        packed_attributes: Vec::new(),
        varyings,
        cbuf0_bytes: 0,
        uniforms: Vec::new(),
        textures: Vec::new(),
    };
    if !bin.varyings.is_empty() && bin.varying_stride_bytes() < spec.varying_stride {
        let slot = bin.varyings.len() as u16 + 1;
        let byte_offset = spec.varying_stride - 4;
        bin.varyings.push(MaliVarying { slot, lanes: 2, interp: VaryInterp::Perspective, is_f16: true, byte_offset });
    }
    if bin.varying_stride_bytes() != spec.varying_stride && !bin.varyings.is_empty() {
        return Err(format!("{}: varying stride {} != probe stride {}", spec.name, bin.varying_stride_bytes(), spec.varying_stride));
    }
    bin.encode().map_err(|e| format!("{}: MKPMAL1 encode: {e}", spec.name))
}

/// Four vertices `[x_px, y_px, z, 1/w, attr1.rgba]`: the probe VS stores attribute 0 straight to
/// `gl_Position`, which on Midgard is already in window coordinates.
fn probe_vertices(x0: u32, y0: u32, attr1: [f32; 4]) -> Vec<u8> {
    let (x0, y0, side) = (x0 as f32, y0 as f32, PROBE_QUAD as f32);
    let mut bytes = Vec::with_capacity(4 * 8 * 4);
    for (x, y) in [(x0, y0), (x0 + side, y0), (x0 + side, y0 + side), (x0, y0 + side)] {
        for v in [x, y, 0.5, 1.0].into_iter().chain(attr1) {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    bytes
}

/// Blue of the clear color behind probe `k`; the other channels are 0 and alpha is 1.
fn probe_clear(k: u32) -> u8 {
    32 + 16 * k as u8
}

/// One quad of a probe set.
#[derive(Clone, Copy)]
struct Probe<'a> {
    spec: &'a F16ProbeSpec,
    uses_discard: bool,
    /// The clear color must show.
    killed: bool,
}

struct ProbeRun {
    passed: Vec<&'static str>,
    /// Every probe was read back without a submit error.
    clean: bool,
}

struct ProbeSession<'a> {
    hal: &'a Hal,
    sid: u32,
    store: makepad_hal::buffers::EventStore,
    last_frame_done: u64,
    ready: Vec<HalId>,
    failed: Vec<HalId>,
}

impl ProbeSession<'_> {
    fn pump(&mut self, what: &str, until: impl Fn(&Self) -> bool) -> Result<(), String> {
        use makepad_hal::events::HalEvent;
        let deadline = Instant::now() + PROBE_ANSWER;
        while !until(self) {
            if Instant::now() >= deadline {
                return Err(format!("no {what} within {} ms (Mali stats {:?})", PROBE_ANSWER.as_millis(), hal_mali::stats()));
            }
            let mut buf = self.store.buf();
            let n = self.hal.pump(20_000_000, &mut buf);
            for (_, event) in self.store.reader(n, buf.arena_len) {
                match event {
                    HalEvent::FrameDone { frame, .. } => self.last_frame_done = self.last_frame_done.max(frame),
                    HalEvent::PipelineReady { pipeline } => self.ready.push(pipeline),
                    HalEvent::PipelineFailed { pipeline, .. } => self.failed.push(pipeline),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// The newest presented window frame, once its clear color carries `tag` in blue: the
    /// readback follows the flip, so this proves it shows the frame just drawn. The tag is read
    /// from the first pixel, which no quad covers.
    fn fresh_pixels(&mut self, tag: u8) -> Result<makepad_hal::Pixels, String> {
        let deadline = Instant::now() + PROBE_ANSWER;
        loop {
            if let Some(px) = self.hal.window_pixels(self.sid, Some(PROBE_WINDOW)) {
                if px.rgba.get(2).is_some_and(|b| b.abs_diff(tag) <= 1) {
                    return Ok(px);
                }
            }
            if Instant::now() >= deadline {
                return Err(format!("no readback of the frame tagged {tag} within {} ms", PROBE_ANSWER.as_millis()));
            }
            self.hal.pump(5_000_000, &mut self.store.buf());
        }
    }

    /// Each submission gets a distinct clear tag, including scans that reuse a quad.
    fn sample(&mut self, k: u32, vb: HalId, center: [u32; 2]) -> Result<[u8; 4], String> {
        use makepad_hal::types::{pass_kind, pass_load, target, Draw, FrameMeta, Inst, Pass};
        if self.failed.contains(&probe_pipe(k)) {
            return Err("pipeline failed to load".into());
        }
        let tag = probe_clear(k);
        let mut pass = Pass { kind: pass_kind::DRAW, samples: 1, dpi: 1.0, ..Default::default() };
        pass.load[0] = pass_load::CLEAR;
        pass.clear[0] = [0.0, 0.0, f32::from(tag) / 255.0, 1.0];
        let frame = u64::from(k) + 1;
        let mut w = CmdWriter::new(self.sid);
        w.frame_begin(frame, FrameMeta::default());
        w.pass(pass);
        w.draw(Draw {
            pipeline: probe_pipe(k),
            vb,
            ib: PROBE_INDICES,
            index: [0, 6],
            inst: Inst::none(1),
            scissor: [f32::NAN; 4],
            ..Default::default()
        });
        w.frame_end(PROBE_WINDOW, target::WINDOW);
        self.hal.submit(&w.buf());
        self.pump(&format!("FrameDone for probe frame {frame}"), |s| s.last_frame_done >= frame)?;
        let px = self.fresh_pixels(tag)?;
        let [cx, cy] = center;
        let at = ((cy * px.w + cx) * 4) as usize;
        let rgba = px.rgba.get(at..at + 4).ok_or("probe readback shorter than its framebuffer")?;
        Ok([rgba[2], rgba[1], rgba[0], rgba[3]])
    }

    fn scan_formats(&mut self, first: u32, spec: &F16ProbeSpec, vb: HalId, center: [u32; 2]) -> Result<(), String> {
        let mut control = spec.clone();
        control.varying_meta[0].format = MaliFormat::Rgba32F;
        control.varying_meta[1].format = MaliFormat::Rg32F;
        control.varying_meta[1].byte_offset = 16;
        control.varying_stride = 24;
        let f32_code = probe_pipeline(&control, false)?;
        let f16_code = probe_pipeline(spec, false)?;
        for (k, base) in (first..).zip(std::iter::once(None).chain(hal_mali::F16_SCAN_BASES.map(Some))) {
            let binding = base.map(u32::from);
            let code = if base.is_some() { &f16_code } else { &f32_code };
            let blob = CmdWriter::pipeline_blob(PipelineDesc::default(), code, binding.as_slice(), &[]);
            let id = probe_pipe(k);
            let mut w = CmdWriter::new(self.sid);
            w.pipeline_create(id, dialect::MIDGARD, Attr::default(), &blob);
            let before = hal_mali::stats().errors;
            self.hal.submit(&w.buf());
            let answer = self.pump("format diagnostic pipeline", |s| s.ready.contains(&id) || s.failed.contains(&id));
            let observed = answer.and_then(|()| self.sample(k, vb, center));
            let faults = hal_mali::stats().errors.saturating_sub(before);
            let bgra = observed.map(|px| format!("{px:?}")).unwrap_or_else(|e| format!("unavailable ({e})"));
            if let Some(base) = base {
                println!("[mali-f16] fmt_scan base={base:#x}: bgra={bgra} errors={faults}");
            } else {
                println!("[mali-f16] fmt_control f32: bgra={bgra} expected={:?} errors={faults}", spec.expected_bgra8);
            }
        }
        Ok(())
    }
}

/// Draw `probes` one frame each, every quad at its own spot on the cleared window, read the center
/// pixel back as `[B, G, R, A]` and hold it to `|obs - exp| <= 1` with no new submit errors.
fn run_probes(log: &str, probes: &[Probe], fb_w: u32, fb_h: u32) -> Result<ProbeRun, String> {
    use makepad_hal::types::{buffer_kind, window_kind};

    let n = probes.len() as u32;
    let columns = fb_w / PROBE_PITCH;
    if columns == 0 || fb_h < n.div_ceil(columns) * PROBE_PITCH {
        return Err(format!("framebuffer {fb_w}x{fb_h} cannot hold {n} probe quads"));
    }
    // Centered in its cell, so the first quad leaves the pixel that carries the clear tag alone.
    let margin = (PROBE_PITCH - PROBE_QUAD) / 2;
    let corner = |k: u32| [k % columns, k / columns].map(|cell| cell * PROBE_PITCH + margin);

    let hal = Hal::global();
    let info = hal.open(&OpenReq { backend: backend_id::MALI, app_key: hal_mali::F16_PROBE_APP_KEY, flags: 0, dpi_hint: 1.0, parent: 0 });
    if info.session == 0 || info.backend != backend_id::MALI || info.dialect != dialect::MIDGARD {
        if info.session != 0 {
            hal.close(info.session);
        }
        return Err(format!("probe HAL session refused: session={} backend={}", info.session, info.backend));
    }
    let mut s = ProbeSession {
        hal,
        sid: info.session,
        store: makepad_hal::buffers::EventStore::new(info.session, 64, 4096),
        last_frame_done: 0,
        ready: Vec::new(),
        failed: Vec::new(),
    };

    let result = (|| -> Result<ProbeRun, String> {
        let mut w = CmdWriter::new(s.sid);
        w.window_create(PROBE_WINDOW, window_kind::NORMAL, HalId::NONE, [0.0, 0.0, fb_w as f32, fb_h as f32], false);
        let indices: Vec<u8> = [0u16, 1, 2, 0, 2, 3].iter().flat_map(|i| i.to_le_bytes()).collect();
        w.buffer_create(PROBE_INDICES, buffer_kind::INDEX, indices.len() as u64, Attr::default());
        w.buffer_update_owned(PROBE_INDICES, 0, indices);
        for (k, probe) in (0..).zip(probes) {
            let code = probe_pipeline(probe.spec, probe.uses_discard)?;
            let blob = CmdWriter::pipeline_blob(PipelineDesc::default(), &code, &[], &[]);
            w.pipeline_create(probe_pipe(k), dialect::MIDGARD, Attr::default(), &blob);
            let [x0, y0] = corner(k);
            let verts = probe_vertices(x0, y0, probe.spec.center_attr1);
            w.buffer_create(probe_vb(k), buffer_kind::VERTEX, verts.len() as u64, Attr::default());
            w.buffer_update_owned(probe_vb(k), 0, verts);
        }
        s.hal.submit(&w.buf());
        s.pump("answer for every probe pipeline", |s| s.ready.len() + s.failed.len() >= probes.len())?;
        let center = |k| corner(k).map(|c| c + PROBE_QUAD / 2);
        let mut run = ProbeRun { passed: Vec::new(), clean: true };
        let mut failed_fmt = None;
        for (k, probe) in (0..).zip(probes) {
            let spec = probe.spec;
            let expected = if probe.killed { [probe_clear(k), 0, 0, 255] } else { spec.expected_bgra8 };
            let before = hal_mali::stats();
            let observed = s.sample(k, probe_vb(k), center(k));
            let after = hal_mali::stats();
            let faults = after.errors.saturating_sub(before.errors);
            let skipped = after.skipped_draws.saturating_sub(before.skipped_draws);
            run.clean &= faults == 0 && observed.is_ok();
            let ok = faults == 0 && observed.as_ref().is_ok_and(|&px| check_bgra8_within_1_lsb(px, expected));
            let bgra = observed.map(|px| format!("{px:?}")).unwrap_or_else(|e| format!("unavailable ({e})"));
            println!(
                "[{log}] {} {}: bgra {bgra} expected {expected:?} (|obs - exp| <= 1) clear {:?}, submit errors {faults}, skipped_draws {skipped}",
                spec.name,
                if ok { "PASS" } else { "FAIL" },
                [probe_clear(k), 0, 0, 255],
            );
            if ok {
                run.passed.push(spec.name);
            } else if spec.name == "T_F16_VARY_FMT" {
                failed_fmt = Some((k, spec));
            }
        }

        if let Some((k, spec)) = failed_fmt {
            s.scan_formats(n, spec, probe_vb(k), center(k))?;
        }
        Ok(run)
    })();

    hal.close(s.sid);
    result
}

/// Run every `f16_probes::all_f16_probes()` probe. At least one of the two mask probes must match
/// the expected color to establish how `ST_VARY_16` counts its `mask4`.
fn run_f16_probes(fb_w: u32, fb_h: u32) -> Result<String, String> {
    let specs = all_f16_probes();
    let probes: Vec<Probe> = specs.iter().map(|spec| Probe { spec, uses_discard: false, killed: false }).collect();
    let run = run_probes("mali-f16", &probes, fb_w, fb_h)?;
    let has = |name: &str| run.passed.contains(&name);
    let mask4 = match (has("T_F16_VARY_16"), has("T_F16_VARY_16_MASKF")) {
        (true, _) => "32-bit words",
        (false, true) => "16-bit halves",
        _ => "unknown",
    };
    println!("[mali-f16] ST_VARY_16 mask4 counts {mask4}");
    let summary = format!("f16_probes={}/{} st_vary16_mask4={}", run.passed.len(), probes.len(), mask4.replace(' ', "-"));
    let required_passed = specs.iter()
        .filter(|p| !matches!(p.name, "T_F16_VARY_16" | "T_F16_VARY_16_MASKF"))
        .all(|p| has(p.name));
    if run.clean && required_passed && mask4 != "unknown" {
        Ok(summary)
    } else {
        Err(summary)
    }
}

/// Run every `clip_probes::all_clip_probes()` probe: fragment discard and varying placement.
fn run_clip_probes(fb_w: u32, fb_h: u32) -> Result<String, String> {
    let clips = all_clip_probes();
    let probes: Vec<Probe> = clips.iter()
        .map(|p| Probe { spec: &p.spec, uses_discard: p.uses_discard, killed: p.killed })
        .collect();
    let run = run_probes("mali-clip", &probes, fb_w, fb_h)?;
    let failed: Vec<&str> = clips.iter().map(|p| p.spec.name).filter(|name| !run.passed.contains(name)).collect();
    let summary = format!("clip_probes={}/{} failed=[{}]", run.passed.len(), probes.len(), failed.join(","));
    if run.clean && failed.is_empty() { Ok(summary) } else { Err(summary) }
}

// =================================================================================================
// `/apps/dso`: launch full Relax ARM64 JIT domain for `makepad-dso`
// =================================================================================================

/// Compile and execute `/apps/dso` in the Relax ARM64 JIT against `Hal::global()` (`MaliBackend`)
/// and the registered `dho900_bridge` C-ABI host symbols.
pub fn dso_app_main(pal: &'static KernelPalTable) -> bool {
    // the commercial pack's makepad-dso: the cached JIT boot (app_boot)
    if Path::new(crate::app_boot::AppTarget::rigol_dso().manifest_path).is_file() {
        return crate::app_boot::boot_cached_jit_app(pal, crate::app_boot::AppTarget::rigol_dso());
    }
    init_mali_and_dho900(pal);
    prepare_relax_for_apps();

    println!(
        "[dso-host] Mali-T860 MP4 + DHO924S bridge ready; launching /apps/dso via Relax Compiler"
    );

    let session = Arc::new(relax_compiler::Session::default());

    if Path::new(DSO_UNITS_JSON).exists() {
        println!("[dso-host] booting unit graph {DSO_UNITS_JSON}");
        match run_dso_units_domain(&session) {
            Ok(()) => {
                println!("[dso-host] /apps/dso unit graph exited cleanly");
                return true;
            }
            Err(err) => {
                println!("[FAIL] dso_host (units): {err}");
                return false;
            }
        }
    }

    if Path::new(DSO_MAIN_RS).exists() {
        match run_dso_source_domain(&session) {
            Ok(()) => {
                println!("[dso-host] /apps/dso domain exited cleanly");
                return true;
            }
            Err(err) => {
                println!("[FAIL] dso_host: {err}");
                return false;
            }
        }
    }

    println!("[FAIL] dso_host: neither {DSO_UNITS_JSON} nor {DSO_MAIN_RS} exists in store");
    false
}

fn run_dso_units_domain(session: &Arc<relax_compiler::Session>) -> Result<(), String> {
    use relax_compiler::cfg::CfgSet;
    use relax_compiler::crates::{apply_substitutes, set_crate_env, topo_order};
    use relax_compiler::domain;
    use relax_compiler::jit::{self, FnKey, Unit};
    use relax_compiler::owner;
    use relax_compiler::program::{DefId, Program};
    use relax_compiler::tcx::Tcx;
    use relax_compiler::unitgraph::{self, Units};

    let started = Instant::now();
    let json = std::fs::read(DSO_UNITS_JSON)
        .map_err(|e| format!("read {DSO_UNITS_JSON}: {e}"))?;
    let units = Units::from_json(&json)?;
    let mut g = unitgraph::load(&units, false, false)?;
    apply_substitutes(session, &mut g.crates, "/std", false)?;
    let order = topo_order(&g.crates);

    let mut prog = Program::new(session);
    let (core, std_deps) = relax_compiler::load_std_crates(session, &mut prog)?;
    let mut crate_of = vec![u32::MAX; g.crates.len()];

    for &ci in &order {
        let c = &g.crates[ci];
        set_crate_env(&c.name, g.env[ci].clone());
        let mut cfg = CfgSet::host(session, &c.features);
        if !cfg.set.iter().any(|x| x == "makepad_os") {
            cfg.set.push("makepad_os".to_string());
        }
        if !cfg.set.iter().any(|x| x == "relax") {
            cfg.set.push("relax".to_string());
        }
        cfg.set.extend(g.cfgs[ci].iter().map(|x| x.replace('"', "")));
        let mut deps = std_deps.clone();
        for (d, n) in &c.deps {
            if crate_of[*d] != u32::MAX {
                deps.push((prog.syms.intern(n), crate_of[*d]));
            }
        }
        let kk = prog.load_crate_deferred(&c.name, &c.src_path, c.edition, cfg, deps)?;
        prog.crates[kk as usize].proc_macro = c.proc_macro;
        prog.crates[kk as usize].is_bin = c.bin;
        prog.crates[kk as usize].harness = c.harness;
        crate_of[ci] = kk;
    }

    let root_krate = crate_of
        .get(g.root)
        .copied()
        .filter(|&k| k != u32::MAX)
        .ok_or_else(|| format!("{DSO_UNITS_JSON}: missing root crate"))?;

    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    if !prog.errors.is_empty() {
        return Err(format!("failed to load {DSO_UNITS_JSON}:\n{}", prog.errors.join("\n")));
    }

    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let unit = Unit::new(prog, tcx, core);
    let main_def = (0..unit.prog.defs.len())
        .map(|i| DefId(i as u32))
        .find(|&d| unit.prog.def(d).krate == root_krate && unit.prog.name(d) == "main")
        .ok_or_else(|| format!("{DSO_UNITS_JSON} root crate defines no `main`"))?;
    let unit = Box::leak(unit);
    let up = unit as *mut Unit;
    // SAFETY: detached app threads can use this unit for the life of the device.
    unsafe { jit::set_runtime_unit(up) };
    let entry = owner::call(owner::Class::Program, || {
        let f = unit.fn_id(FnKey::Inst(main_def, vec![]));
        unit.entry(f)
    });
    println!(
        "[dso-host] compiled {} crates from {DSO_UNITS_JSON} (entry {entry:#x}) in {} ms",
        order.len(),
        started.elapsed().as_millis()
    );

    // SAFETY: entry is main_def's slot in the leaked unit.
    unsafe { domain::run_boot_entry(up, "makepad-dso", root_krate, main_def, entry) }
}

fn run_dso_source_domain(session: &Arc<relax_compiler::Session>) -> Result<(), String> {
    use relax_compiler::domain;
    use relax_compiler::jit::{self, FnKey, Unit};
    use relax_compiler::owner;
    use relax_compiler::program::{DefId, Program};
    use relax_compiler::tcx::Tcx;

    let started = Instant::now();
    let mut cfg = relax_compiler::cfg::CfgSet::host(session, &[]);
    if !cfg.set.iter().any(|x| x == "makepad_os") {
        cfg.set.push("makepad_os".to_string());
    }
    if !cfg.set.iter().any(|x| x == "relax") {
        cfg.set.push("relax".to_string());
    }
    let mut prog = Program::new(session);
    let (core, mut deps) = relax_compiler::load_std_crates(session, &mut prog)?;
    if Path::new(HOST_API_RS).exists() {
        let host_api =
            prog.load_crate_deferred("makepados_host_api", HOST_API_RS, 2021, cfg.clone(), deps.clone())?;
        deps.push((prog.syms.intern("makepados_host_api"), host_api));
    }
    let krate_dso = prog.load_crate_deferred("makepad_dso", DSO_MAIN_RS, 2021, cfg, deps)?;
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    if !prog.errors.is_empty() {
        return Err(format!("failed to load {DSO_MAIN_RS}:\n{}", prog.errors.join("\n")));
    }
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let unit = Unit::new(prog, tcx, core);
    let main_def = (0..unit.prog.defs.len())
        .map(|i| DefId(i as u32))
        .find(|&d| unit.prog.def(d).krate == krate_dso && unit.prog.name(d) == "main")
        .ok_or_else(|| format!("{DSO_MAIN_RS} defines no `main`"))?;
    let unit = Box::leak(unit);
    let up = unit as *mut Unit;
    // SAFETY: detached app threads can use this unit for the life of the device.
    unsafe { jit::set_runtime_unit(up) };
    let entry = owner::call(owner::Class::Program, || {
        let f = unit.fn_id(FnKey::Inst(main_def, vec![]));
        unit.entry(f)
    });
    println!(
        "[dso-host] compiled /apps/dso entry at {entry:#x} in {} ms",
        started.elapsed().as_millis()
    );

    // SAFETY: entry is main_def's slot in the leaked unit.
    unsafe { domain::run_boot_entry(up, "makepad-dso", krate_dso, main_def, entry) }
}
