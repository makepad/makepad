//! Explicit `f16` / `vec2h` / `vec3h` / `vec4h` varying lane preservation across all entry
//! builders (`build_draw_entries`, `build_gl_entries`, `build_hlsl_entries`, `build_metal_entries`,
//! `build_sass_entries`) plus `mix(vec*h, vec*h, f16)` and abstract-literal concretization.

use std::collections::BTreeMap;

use makepad_live_id::{id, LiveId};
use makepad_script::shader_backend::ShaderBackend;
use makepad_script::shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions};
use makepad_script::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost};
use makepad_shader::shader_ir::*;
use makepad_shader::shader_ir_draw::{
    build_draw_entries, build_gl_entries, build_hlsl_entries, build_metal_entries,
    build_sass_entries, DrawEntryTarget, SassInterp, SASS_ATTR_GENERIC,
};
use makepad_script::shader_output::ShaderOutput;

fn compile_ir(src: &str, backend: ShaderBackend) -> (ShaderOutput, ScriptVmBase) {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm {
        host: host.host_context(),
        bx: Box::new(ScriptVmBase::new()),
    };
    vm.capture_errors();
    let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{src}");
    let value = vm.eval(ScriptMod::new("", "", "f16_test.splash", 0, 0, &code, &[]));
    let eval_errors = vm.take_errors();
    assert!(eval_errors.is_empty(), "eval errors: {eval_errors:?}");
    let obj = value.as_object().expect("expected shader object");
    let output = compile_draw_shader_ir_with(
        &mut vm,
        obj,
        &IrCompileOptions::new(backend, false, false, false, false),
    );
    (output, *vm.bx)
}

fn compile_draw_source(src: &str, backend: &str) -> String {
    let host = Box::leak(Box::new(ScriptVmHost::new(0i32, ())));
    let mut vm = ScriptVm {
        host: host.host_context(),
        bx: Box::new(ScriptVmBase::new()),
    };
    vm.capture_errors();
    let code = format!(
        "use mod.pod.*\nuse mod.math.*\nuse mod.shader\nlet sh = {src}\nshader.test_compile_draw_source(sh, \"{backend}\", false)"
    );
    let value = vm.with_instruction_limit(5_000_000, |vm| {
        vm.eval(ScriptMod::new("", "", "f16_src.splash", 0, 0, &code, &[]))
    });
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "{backend}: {errors:?}");
    vm.bx.heap.string_with(value, |_, s| s.to_string()).unwrap()
}

/// Count scalar varying lanes passed through `vertex_main`'s `Location` outputs (excluding `inst`).
fn count_varying_io_lanes(ir: &IrModule, func_name: &str) -> usize {
    let f = ir
        .functions
        .iter()
        .find(|f| f.name == func_name)
        .unwrap_or_else(|| panic!("missing entry {func_name}"));
    let entry = f.entry.as_ref().expect("entry metadata");
    entry
        .outputs
        .iter()
        .filter(|io| matches!(io.binding, IrIoBinding::Location(_)) && !io.name.contains("inst"))
        .map(|io| ir.lanes(io.ty).max(1) as usize)
        .sum()
}

#[test]
fn f16_varying_slots_and_lanes_all_entry_builders() {
    let mixed_shader = r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        inst: shader.instance(vec4f)
        v_f32: shader.varying(vec2f)
        v_s: shader.varying(f16)
        v_2: shader.varying(vec2h)
        v_3: shader.varying(vec3h)
        v_4: shader.varying(vec4h)
        vertex: fn() {
            self.v_f32 = self.geom
            self.v_s = 0.125h
            self.v_2 = vec2h(0.25h, 0.375h)
            self.v_3 = vec3h(0.5h, 0.625h, 0.75h)
            self.v_4 = vec4h(0.1h, 0.2h, 0.8h, 0.9h)
            self.vertex_pos = vec4f(self.geom.x, self.geom.y, 0.0, 1.0)
        }
        fragment: fn() {
            let r = self.v_f32.x + f32(self.v_s + self.v_2.x + self.v_3.x + self.v_4.x) + self.inst.x
            let g = self.v_f32.y + f32(self.v_2.y + self.v_3.y + self.v_4.y) + self.inst.y
            let b = f32(self.v_3.z + self.v_4.z) + self.inst.z
            let a = f32(self.v_4.w) + self.inst.w
            self.fb0 = vec4f(r, g, b, a)
        }
    }"#;

    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm {
        host: host.host_context(),
        bx: Box::new(ScriptVmBase::new()),
    };
    vm.capture_errors();
    let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{mixed_shader}");
    let value = vm.eval(ScriptMod::new("", "", "f16_vary.splash", 0, 0, &code, &[]));
    assert!(vm.take_errors().is_empty());
    let obj = value.as_object().unwrap();
    let output = compile_draw_shader_ir_with(
        &mut vm,
        obj,
        &IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false),
    );
    assert!(!output.has_errors, "compile errors: {:?}", output.errors);

    // 1. `build_gl_entries`: varying_slots must be 2 + 1 + 2 + 3 + 4 = 12 (not 8!).
    let mut ir_gl = output.ir.clone();
    let gl_info = build_gl_entries(&output, &mut ir_gl, &vm);
    assert_eq!(gl_info.varying_slots, 12, "GL must allocate all 12 varying lanes (not truncated to 8)");

    // 2. `build_draw_entries` (Vulkan SPIR-V / WebGPU WGSL): 12 varying lanes + 4 flat inst lanes = 16.
    for target in [DrawEntryTarget::Vulkan, DrawEntryTarget::Wgsl, DrawEntryTarget::WebGpu] {
        let mut ir_draw = output.ir.clone();
        let _draw_info = build_draw_entries(&output, &mut ir_draw, &vm, false, target);
        let draw_vary_lanes = count_varying_io_lanes(&ir_draw, "vertex_main");
        assert_eq!(draw_vary_lanes, 12, "build_draw_entries ({target:?}) must preserve all 12 varying lanes");
    }

    // 3. `build_hlsl_entries` (D3D11): 12 varying lanes preserved.
    let mut ir_hlsl = output.ir.clone();
    let _hlsl_info = build_hlsl_entries(&output, &mut ir_hlsl, &vm);
    let hlsl_vary_lanes = count_varying_io_lanes(&ir_hlsl, "vertex_main");
    assert_eq!(hlsl_vary_lanes, 12, "build_hlsl_entries must preserve all 12 varying lanes");

    // 4. `build_metal_entries`: 12 varying lanes preserved.
    let mut ir_metal = output.ir.clone();
    let _metal_info = build_metal_entries(&output, &mut ir_metal, &vm);
    let metal_vary_lanes = count_varying_io_lanes(&ir_metal, "vertex_main");
    assert_eq!(metal_vary_lanes, 12, "build_metal_entries must preserve all 12 varying lanes");

    // 5. `build_sass_entries`:
    //    - `_mp_varyings`: Array(TY_F32, 2) at 0x80..0x88
    //    - `_mp_flat`: Array(TY_U32, 4) at 0x90..0xA0
    //    - `_mp_varyings_f16`: Array(TY_F16, 10) at 0xA0..0xC8
    //    - Zero `ExprKind::Convert` touching `_mp_varyings_f16` in vertex_main / fragment_main
    //    - Every 4-lane hardware slot `(addr - 0x80) / 16` has a single global and single interp mode.
    let mut ir_sass = output.ir.clone();
    let sass_info = build_sass_entries(&output, &mut ir_sass, &vm).expect("build_sass_entries");

    let find_global = |want: LiveId| {
        ir_sass
            .globals
            .iter()
            .enumerate()
            .find(|(_, g)| g.name == want)
            .map(|(i, g)| (i as u32, g.ty))
    };
    let (g_f32, ty_f32) = find_global(id!(_mp_varyings)).expect("missing _mp_varyings");
    let (g_flat, ty_flat) = find_global(id!(_mp_flat)).expect("missing _mp_flat");
    let (g_f16, ty_f16) = find_global(id!(_mp_varyings_f16)).expect("missing _mp_varyings_f16");
    assert_eq!(*ir_sass.get(ty_f32), IrTy::Array(TY_F32, 2));
    assert_eq!(*ir_sass.get(ty_flat), IrTy::Array(TY_U32, 4));
    assert_eq!(*ir_sass.get(ty_f16), IrTy::Array(TY_F16, 10));

    let f32_addrs: Vec<u32> = sass_info.varyings.iter().filter(|l| l.global == g_f32).map(|l| l.addr).collect();
    let flat_addrs: Vec<u32> = sass_info.varyings.iter().filter(|l| l.global == g_flat).map(|l| l.addr).collect();
    let f16_addrs: Vec<u32> = sass_info.varyings.iter().filter(|l| l.global == g_f16).map(|l| l.addr).collect();
    assert_eq!(f32_addrs, vec![0x80, 0x84]);
    assert_eq!(flat_addrs, vec![0x90, 0x94, 0x98, 0x9C]);
    assert_eq!(
        f16_addrs,
        (0..10u32).map(|k| 0xA0 + k * 4).collect::<Vec<_>>(),
        "_mp_varyings_f16 must sit at 0xA0..0xC8"
    );

    // Every 4-lane hardware slot `(addr - 0x80) / 16` must be homogeneous in global & interp.
    let mut slot_owner: BTreeMap<u32, (u32, SassInterp)> = BTreeMap::new();
    for l in &sass_info.varyings {
        if l.addr >= SASS_ATTR_GENERIC {
            let slot = (l.addr - SASS_ATTR_GENERIC) / 16;
            if let Some(&(prev_g, prev_i)) = slot_owner.get(&slot) {
                assert_eq!(prev_g, l.global, "slot {slot} mixes globals {prev_g} and {}", l.global);
                assert_eq!(prev_i, l.interp, "slot {slot} mixes interp {prev_i:?} and {:?}", l.interp);
            } else {
                slot_owner.insert(slot, (l.global, l.interp));
            }
        }
    }

    // Verify ZERO `ExprKind::Convert` directly wrapping or fed into `_mp_varyings_f16` in vertex_main / fragment_main.
    for fid in [sass_info.vertex, sass_info.fragment] {
        let f = &ir_sass.functions[fid as usize];
        let touches_f16_global = |id: ExprId| -> bool {
            let mut stack = vec![id];
            while let Some(e) = stack.pop() {
                if e == NO_EXPR {
                    continue;
                }
                match &f.exprs[e as usize].kind {
                    ExprKind::Global(g) if *g == g_f16 => return true,
                    ExprKind::Index(base, _) => stack.push(*base),
                    _ => {}
                }
            }
            false
        };
        for expr in &f.exprs {
            if let ExprKind::Convert(inner) = expr.kind {
                assert!(
                    !touches_f16_global(inner),
                    "entry {} must not roundtrip _mp_varyings_f16 through ExprKind::Convert",
                    f.name
                );
            }
        }
        // In vertex_main, every assignment into `_mp_varyings_f16[k]` must not be an `ExprKind::Convert`.
        for stmt in &f.body {
            if let Stmt::Assign(lhs, rhs) = stmt {
                if touches_f16_global(*lhs) {
                    assert!(
                        !matches!(f.exprs[*rhs as usize].kind, ExprKind::Convert(_)),
                        "vertex_main must store f16 lanes into _mp_varyings_f16 without Convert"
                    );
                }
            }
        }
    }

    // 6. Pure-f32 shader emits NO `_mp_varyings_f16` global and places `_mp_flat` at `varying_lanes.div_ceil(4) * 4`.
    let pure_f32_shader = r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        inst: shader.instance(vec4f)
        uv: shader.varying(vec2f)
        vertex: fn() {
            self.uv = self.geom
            self.vertex_pos = vec4f(self.geom.x, self.geom.y, 0.0, 1.0)
        }
        fragment: fn() {
            self.fb0 = vec4f(self.uv.x, self.uv.y, self.inst.z, self.inst.w)
        }
    }"#;
    let code2 = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{pure_f32_shader}");
    let val2 = vm.eval(ScriptMod::new("", "", "f32_only.splash", 0, 0, &code2, &[]));
    assert!(vm.take_errors().is_empty());
    let out2 = compile_draw_shader_ir_with(
        &mut vm,
        val2.as_object().unwrap(),
        &IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false),
    );
    assert!(!out2.has_errors);
    let mut ir2 = out2.ir.clone();
    let info2 = build_sass_entries(&out2, &mut ir2, &vm).expect("pure f32 build_sass_entries");
    assert!(
        !ir2.globals.iter().any(|g| g.name == id!(_mp_varyings_f16)),
        "pure f32 shader must not emit _mp_varyings_f16"
    );
    let flat_g2 = ir2
        .globals
        .iter()
        .enumerate()
        .find(|(_, g)| g.name == id!(_mp_flat))
        .map(|(i, _)| i as u32)
        .expect("missing _mp_flat");
    let flat_addrs2: Vec<u32> = info2.varyings.iter().filter(|l| l.global == flat_g2).map(|l| l.addr).collect();
    assert_eq!(flat_addrs2, vec![0x90, 0x94, 0x98, 0x9C]);
}

#[test]
fn f16_builtin_mix_and_abstract_literal_concretization() {
    let ok_shader = r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        vertex: fn() {
            self.vertex_pos = vec4f(self.geom.x, self.geom.y, 0.0, 1.0)
        }
        fragment: fn() {
            let t = 0.25h
            let m2 = mix(vec2h(0.1h, 0.2h), vec2h(0.8h, 0.9h), t)
            let m3 = mix(vec3h(0.1h, 0.2h, 0.3h), vec3h(0.7h, 0.8h, 0.9h), t)
            let m4 = mix(vec4h(0.1h, 0.2h, 0.3h, 0.4h), vec4h(0.6h, 0.7h, 0.8h, 0.9h), t)
            let m4_abs = mix(m4, vec4h(1.0h), 0.5)
            let c1 = clamp(t, 0.0, 1.0)
            let c2 = min(c1, 1.0)
            let c3 = max(c2, 0.0)
            let st = step(0.5, m2)
            let sm = smoothstep(0.0, 1.0, c3)
            self.fb0 = vec4f(f32(m4_abs.x + st.x + sm), f32(m4_abs.y + m3.y), f32(m4_abs.z + m3.z), f32(m4_abs.w))
        }
    }"#;

    let (output, _) = compile_ir(ok_shader, ShaderBackend::Wgsl);
    assert!(!output.has_errors, "explicit f16 builtins must compile cleanly: {:?}", output.errors);

    // Verify abstract float literals inside f16 builtin calls (`0.5`, `0.0`, `1.0`) concretized to `IrLit::F16`!
    let frag_fn = output
        .ir
        .functions
        .iter()
        .find(|f| f.name == "io_fragment" || f.name == "fragment")
        .expect("missing fragment function");
    let f16_lits: Vec<f32> = frag_fn
        .exprs
        .iter()
        .filter_map(|e| match e.kind {
            ExprKind::Lit(IrLit::F16(v)) => Some(v),
            _ => None,
        })
        .collect();
    assert!(f16_lits.contains(&0.5), "mix(vec4h, vec4h, 0.5) should concretize 0.5 to IrLit::F16");
    assert!(f16_lits.contains(&0.0), "clamp/max/smoothstep(f16, 0.0, ..) should concretize 0.0 to IrLit::F16");
    assert!(f16_lits.contains(&1.0), "clamp/min/smoothstep(f16, .., 1.0) should concretize 1.0 to IrLit::F16");

    // Verify `mix(vec4h, vec4h, f32_val)` fails typechecking cleanly (no invalid `vec4h(f32)` WGSL).
    let bad_shader = r#"{
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        fb0: shader.fragment_output(0, vec4f)
        alpha: shader.uniform(f32)
        vertex: fn() {
            self.vertex_pos = vec4f(self.geom.x, self.geom.y, 0.0, 1.0)
        }
        fragment: fn() {
            let m = mix(vec4h(0.0h), vec4h(1.0h), self.alpha)
            self.fb0 = vec4f(m)
        }
    }"#;
    let (bad_out, _) = compile_ir(bad_shader, ShaderBackend::Wgsl);
    assert!(bad_out.has_errors, "mix(vec4h, vec4h, f32) must fail typechecking cleanly");

    // Verify WGSL emission for `mix(a_vec4h, b_vec4h, t_f16)` contains `enable f16;` and valid `vec4h(`.
    let wgsl = compile_draw_source(ok_shader, "wgsl");
    assert!(wgsl.contains("enable f16;"), "WGSL must emit `enable f16;`:\n{wgsl}");
    assert!(wgsl.contains("vec4h(") || wgsl.contains("vec4<f16>("), "WGSL must emit valid f16 vector constructor:\n{wgsl}");
}
