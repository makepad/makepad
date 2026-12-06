//! Hardware Mali-T860 + Rigol DHO924S host wiring:
//! - Registers `MaliBackend` (`backend_id::MALI`), `dialect::MIDGARD` (`MaliDrawBinary`), and the
//!   4 bare-metal DHO924S C-ABI bridge symbols (`dho900_bridge`).
//! - `/mali/verify`: self-contained `Cx` + `MaliBackend` smoke render (`DrawQuad` + `DrawColor` +
//!   `DrawText` compiled to Midgard VLIW and rendered on hardware Mali-T860 onto the live 1024x600
//!   LCD), measuring and logging FPS.
//! - `/apps/dso`: launches the full Relax ARM64 JIT domain compiling and executing `/apps/dso`
//!   against the registered `Hal::global()` (`MaliBackend`) and `dho900_bridge` host symbols.

use crate::dho900_bridge;
use crate::hal_mali::{self, LiveMaliBackend};
use makepad_hal::{backend_id, dialect, Hal, OpenReq};
use makepad_os_core::abi::KernelPalTable;
use makepad_os_mali_midgard::binary::MaliDrawBinary;
use makepad_platform::makepad_script::shader_compile::register_global_draw_dialect;
use makepad_widgets::*;
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

pub const MALI_VERIFY: &str = "/mali/verify";
pub const DSO_APP_DIR: &str = "/apps/dso";
const DSO_UNITS_JSON: &str = "/apps/dso/units.json";
const DSO_MAIN_RS: &str = "/apps/dso/src/main.rs";
const HOST_API_RS: &str = "/apps/host_api/src/lib.rs";

static MALI_REGISTERED: Once = Once::new();
static LEXER_REGISTERED: Once = Once::new();

/// Register hardware `MaliBackend` on `Hal::global()`, register the global `dialect::MIDGARD`
/// Midgard VLIW shader compiler, and initialize the bare-metal DHO924S FPGA/XDMA/UART0 bridge.
pub fn init_mali_and_dho900(pal: &'static KernelPalTable) {
    MALI_REGISTERED.call_once(|| {
        LiveMaliBackend::register(Hal::global(), pal);
        register_global_draw_dialect(dialect::MIDGARD, MaliDrawBinary::compile_dialect);
        std::env::set_var("MAKEPAD_HAL_BACKEND", "mali");
        dho900_bridge::init(pal);
    });
}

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
                let id = cx
                    .with_vm(|vm| {
                        let value = vm.eval(makepad_platform::makepad_script::ScriptMod::new(
                            "", "", $name, 0, 0, $source, &[],
                        ));
                        <$shader>::script_from_value(vm, value).draw_vars.draw_shader_id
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

/// Run the `/mali/verify` hardware Mali-T860 smoke render and log measured FPS.
pub fn mali_verify_main(pal: &'static KernelPalTable) -> bool {
    init_mali_and_dho900(pal);
    match run_mali_verify() {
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

fn run_mali_verify() -> Result<String, String> {
    let app = Rc::new(RefCell::new(VerifyApp::default()));
    let events = app.clone();
    let mut cx = Cx::new(Box::new(move |cx, ev| events.borrow_mut().event(cx, ev)));
    cx.init_cx_os();

    cx.provide_dependency(
        "makepad_widgets/resources/IBMPlexSans-Text.ttf",
        Rc::new(crate::cx_guest::FONT_IBM_PLEX_SANS_TEXT.to_vec()),
    );
    cx.provide_dependency(
        "makepad_widgets/resources/NotoSans-Regular.ttf",
        Rc::new(crate::cx_guest::FONT_NOTO_SANS_REGULAR.to_vec()),
    );
    cx.provide_dependency(
        "makepad_widgets/resources/jetbrains_mono_variable.ttf",
        Rc::new(crate::cx_guest::FONT_JETBRAINS_MONO.to_vec()),
    );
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

    let result = (|| -> Result<String, String> {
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

        let px = hal
            .window_pixels(sid, None)
            .ok_or("Mali framebuffer readback returned None")?;
        let nonzero = px.rgba.chunks_exact(4).filter(|p| p[0] != 0 || p[1] != 0 || p[2] != 0).count();

        println!(
            "[mali-verify] rendered {frames} hardware frames ({draws} draws) in {:.1} ms -> {:.1} FPS (fb {}x{}, {nonzero} lit pixels, errors={})",
            secs * 1000.0,
            fps,
            px.w,
            px.h,
            end_stats.errors,
        );
        if end_stats.errors != 0 {
            return Err(format!("Mali hardware reported {} submit errors", end_stats.errors));
        }
        Ok(format!(
            "backend=mali dialect=midgard shaders=3 frames={frames} draws={draws} fps={fps:.1} fb={}x{}",
            px.w, px.h
        ))
    })();

    cx.hal_close_session();
    hal.close(sid);
    result
}

// =================================================================================================
// `/apps/dso`: launch full Relax ARM64 JIT domain for `makepad-dso`
// =================================================================================================

/// Compile and execute `/apps/dso` in the Relax ARM64 JIT against `Hal::global()` (`MaliBackend`)
/// and the four registered `dho900_bridge` C-ABI host symbols.
pub fn dso_app_main(pal: &'static KernelPalTable) -> bool {
    init_mali_and_dho900(pal);
    prepare_relax_for_apps();

    println!(
        "[dso-host] Mali-T860 MP4 + DHO924S bridge ready; launching /apps/dso via Relax JIT"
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
    let mut unit = Unit::new(prog, tcx, core);
    let up = &mut *unit as *mut Unit;
    // SAFETY: `unit` lives for the entire duration of the DSO domain execution below.
    unsafe { jit::set_runtime_unit(up) };

    let main_def = (0..unit.prog.defs.len())
        .map(|i| DefId(i as u32))
        .find(|&d| unit.prog.def(d).krate == root_krate && unit.prog.name(d) == "main")
        .ok_or_else(|| format!("{DSO_UNITS_JSON} root crate defines no `main`"))?;
    let entry = owner::call(owner::Class::Program, || {
        let f = unit.fn_id(FnKey::Inst(main_def, vec![]));
        unit.entry(f)
    });
    println!(
        "[dso-host] compiled {} crates from {DSO_UNITS_JSON} (entry {entry:#x}) in {} ms",
        order.len(),
        started.elapsed().as_millis()
    );

    let dom_base = domain::create(&unit);
    if dom_base == 0 {
        return Err("failed to allocate Relax domain static block for /apps/dso".into());
    }
    let ran = unsafe { jit::call_jit_in(up, dom_base, entry, 0) };
    domain::destroy(dom_base);
    ran.map(|_| ()).map_err(|p| format!("dso domain panicked: {} ({})", p.message, p.kind))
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
    let mut unit = Unit::new(prog, tcx, core);
    let up = &mut *unit as *mut Unit;
    // SAFETY: `unit` lives for the entire duration of the DSO domain execution below.
    unsafe { jit::set_runtime_unit(up) };

    let main_def = (0..unit.prog.defs.len())
        .map(|i| DefId(i as u32))
        .find(|&d| unit.prog.def(d).krate == krate_dso && unit.prog.name(d) == "main")
        .ok_or_else(|| format!("{DSO_MAIN_RS} defines no `main`"))?;
    let entry = owner::call(owner::Class::Program, || {
        let f = unit.fn_id(FnKey::Inst(main_def, vec![]));
        unit.entry(f)
    });
    println!(
        "[dso-host] compiled /apps/dso entry at {entry:#x} in {} ms",
        started.elapsed().as_millis()
    );

    let dom_base = domain::create(&unit);
    if dom_base == 0 {
        return Err("failed to allocate Relax domain static block for /apps/dso".into());
    }
    let ran = unsafe { jit::call_jit_in(up, dom_base, entry, 0) };
    domain::destroy(dom_base);
    ran.map(|_| ()).map_err(|p| format!("dso domain panicked: {} ({})", p.message, p.kind))
}
