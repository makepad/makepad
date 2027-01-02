//! WGSL for a WebGPU device: every module validates with the web's WGSL checker, binds in
//! three groups (pass/list/call/user/live uniforms, instance records, the draw's resources)
//! and lays uniform blocks out as the host's std140 uniform stream packs them.
use makepad_live_id::{id, LiveId};
use makepad_script::makepad_shader::shader_ir::*;
use makepad_script::makepad_shader::shader_ir_text::WGSL_RESERVED;
use makepad_script::makepad_shader::uniform_packing::UniformPacking;
use makepad_script::shader_backend::ShaderBackend;
use makepad_script::shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions};
use makepad_script::shader_ir_wgsl::*;
use makepad_script::shader_output::ShaderOutput;
use makepad_script::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost};
use makepad_web_gpu_shader::wgsl_check::{check_wgsl_module, CheckedWgslModule, WgslType};
use makepad_web_gpu_shader::{validate_wgsl_module, wgsl_lex, wgsl_parse, ShaderCompileLimits, ShaderTargetDialect};

const HEAD: &str = "use mod.pod.*\nuse mod.math.*\nuse mod.shader\nuse mod.shader.depth_clip\n";

fn compile(src: &str) -> (ShaderOutput, ScriptVmBase) {
    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    vm.capture_errors();
    let code = format!("{HEAD}{src}");
    let value = vm.with_instruction_limit(5_000_000, |vm| vm.eval(ScriptMod::new("", "", "wgsl_webgpu.splash", 0, 0, &code, &[])));
    let errors = vm.take_errors();
    assert!(errors.is_empty(), "eval errors: {errors:?}");
    let obj = value.as_object().expect("a shader object");
    let opts = IrCompileOptions { use_vulkan: true, backend: ShaderBackend::Wgsl, ..Default::default() };
    let output = compile_draw_shader_ir_with(&mut vm, obj, &opts);
    assert!(!output.has_errors, "{}", output.error_report());
    (output, *vm.bx)
}

/// The module validates for a device with `shader-f16` (Metal) and, when it enables no
/// halves, for one without (D3D).
fn validate(wgsl: &str) {
    let mut targets = vec![ShaderTargetDialect::Msl];
    if !wgsl.contains("enable f16;") {
        targets.push(ShaderTargetDialect::Hlsl);
    }
    for target in targets {
        if let Err(e) = validate_wgsl_module(wgsl, target, &ShaderCompileLimits::DEFAULT) {
            panic!("{target:?}: {e:?}\n{wgsl}");
        }
    }
}

/// A draw's WGSL, validated outside XR (XR reads `@builtin(view_index)`, which core WebGPU
/// does not have).
fn draw(src: &str, xr: bool, options: WgslEmitOptions) -> WgslDrawShaderSource {
    let (output, vm) = compile(src);
    let source = draw_wgsl_with(&output, &vm.heap, xr, &options).unwrap_or_else(|e| panic!("{e}"));
    if !xr {
        validate(&source.wgsl);
    }
    source
}

/// A name the text printers can spell (manual IR).
fn name(s: &str) -> LiveId {
    LiveId::from_str_with_lut(s).unwrap()
}

fn checked(wgsl: &str) -> CheckedWgslModule {
    let limits = ShaderCompileLimits::DEFAULT;
    let tokens = wgsl_lex::lex_wgsl(wgsl).unwrap();
    check_wgsl_module(wgsl_parse::parse_wgsl(&tokens, &limits).unwrap(), &[], &limits).unwrap()
}

/// Every (group, binding) the module declares, by global name.
fn declared(wgsl: &str) -> Vec<(String, u32, u32)> {
    let mut out: Vec<_> = checked(wgsl).globals.iter()
        .filter_map(|g| Some((g.name.clone(), g.group?, g.binding?)))
        .collect();
    out.sort_by_key(|(_, g, b)| (*g, *b));
    out
}

const RESOURCES: &str = "
let pass = struct{view_proj: mat4x4f, dpi_factor: f32}
let list = struct{view_transform: mat4x4f}
let call = struct{zbias: f32}
let Taps = struct{taps: array{vec4f 4}, count: f32}
let sh = {
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    pixel: shader.fragment_output(0, vec4f)
    draw_pass: shader.uniform_buffer(pass)
    draw_list: shader.uniform_buffer(list)
    draw_call: shader.uniform_buffer(call)
    taps: shader.uniform_buffer(Taps)
    tint: shader.instance(vec4f)
    u_gain: shader.uniform(1.0)
    pts: shader.buffer(vec4f)
    tex: shader.texture_2d(float)
    data: shader.texture_2d(float)
    shadow: shader.texture_depth()
    vertex: fn() {
        self.vertex_pos = self.draw_pass.view_proj * self.draw_list.view_transform * vec4(self.geom, self.draw_call.zbias, 1.0) + self.pts[0]
    }
    fragment: fn() {
        let uv = vec2(self.u_gain * self.draw_pass.dpi_factor, self.taps.taps[1].y * self.taps.count)
        let lit = self.shadow.sample_compare(uv, 0.5)
        self.pixel = (self.tex.sample(uv) + self.data.sample_nearest(uv)) * self.tint * lit + vec4(dFdx(uv.x))
    }
}
sh";

/// G1, G2, G13, G15: three groups, quad derivatives, the binding table and read-only storage.
#[test]
fn webgpu_layout_binds_three_groups() {
    {
        let source = draw(RESOURCES, false, WgslEmitOptions::webgpu(true));
        let wgsl = &source.wgsl;
        assert!(source.three_group_layout);
        assert!(wgsl.contains("diagnostic(off, derivative_uniformity);"), "{wgsl}");
        let table = &source.bindings;
        assert_eq!(table.resource_group, 2);
        let uniforms: Vec<_> = table.uniforms.iter().map(|u| (u.kind, u.group, u.binding)).collect();
        assert_eq!(uniforms, [
            (WgslUniformKind::DrawPass, 0, 0),
            (WgslUniformKind::DrawList, 0, 1),
            (WgslUniformKind::DrawCall, 0, 2),
            (WgslUniformKind::User, 0, 3),
            (WgslUniformKind::Custom, 2, 6),
        ]);
        assert_eq!(table.instance, Some((1, 0)));
        // Group 2: textures, then samplers, then own uniform buffers, then storage buffers.
        let textures: Vec<_> = table.textures.iter().map(|t| (t.name, t.binding, t.dim, t.depth, t.filterable, t.xr_depth)).collect();
        assert_eq!(textures, [
            (id!(tex), 0, WgslTextureDim::D2, false, true, false),
            (id!(data), 1, WgslTextureDim::D2, false, false, false),
            (id!(shadow), 2, WgslTextureDim::D2, true, false, false),
        ]);
        let samplers: Vec<_> = table.samplers.iter().map(|s| (s.binding, s.filtering, s.compare)).collect();
        assert_eq!(samplers.len(), 3, "{samplers:?}");
        assert!(samplers.iter().zip(3..).all(|((binding, ..), b)| *binding == b), "{samplers:?}");
        assert!(samplers.iter().any(|s| s.1 && !s.2), "a linear sampler: {samplers:?}");
        assert!(samplers.iter().any(|s| !s.1 && !s.2), "a nearest sampler: {samplers:?}");
        assert!(samplers.iter().any(|s| !s.1 && s.2), "a comparison sampler: {samplers:?}");
        assert_eq!(table.storage_buffers.iter().map(|s| (s.name, s.binding)).collect::<Vec<_>>(), [(id!(pts), 7)]);
        assert!(wgsl.contains("var<storage, read>"), "{wgsl}");
        // What the table names is exactly what the module declares.
        let mut expected: Vec<(u32, u32)> = table.uniforms.iter().map(|u| (u.group, u.binding))
            .chain(table.textures.iter().map(|t| (2, t.binding)))
            .chain(table.samplers.iter().map(|s| (2, s.binding)))
            .chain(table.storage_buffers.iter().map(|s| (2, s.binding)))
            .chain(table.instance)
            .collect();
        expected.sort();
        let actual: Vec<_> = declared(wgsl).into_iter().map(|(_, g, b)| (g, b)).collect();
        assert_eq!(actual, expected, "{wgsl}");
        // Every block's minimum binding size is its std140 size.
        let sizes: Vec<_> = table.uniforms.iter().map(|u| u.size).collect();
        assert_eq!(sizes, [80, 64, 16, 16, 80]);
    }
}

/// G13: the default layout keeps the Vulkan binding numbers in one group.
#[test]
fn default_layout_keeps_one_group() {
    let source = draw(RESOURCES, false, WgslEmitOptions::default());
    assert!(!source.three_group_layout);
    assert!(!source.wgsl.contains("diagnostic("));
    assert!(declared(&source.wgsl).iter().all(|(_, g, _)| *g == 0), "{}", source.wgsl);
    assert_eq!(source.bindings.instance.map(|(g, _)| g), Some(0));
    let (output, vm) = compile(RESOURCES);
    let (wgsl, info) = draw_wgsl(&output, &vm.heap, false).unwrap();
    assert_eq!(wgsl, source.wgsl);
    assert_eq!(info.instance_binding, source.bindings.instance.map(|(_, b)| b));
}

/// G9: halves print as f16 under `enable f16;` only when the device has them.
#[test]
fn halves_follow_allow_f16() {
    let src = "let sh = {
        vertex_pos: shader.vertex_position(vec4f)
        pixel: shader.fragment_output(0, vec4f)
        v_half: shader.varying(vec2h)
        vertex: fn() { self.v_half = vec2h(0.5h, 0.25h); self.vertex_pos = vec4(0.0, 0.0, 0.0, 1.0) }
        fragment: fn() { let h = self.v_half * 2.0h; self.pixel = vec4(f32(h.x), f32(h.y), 0.0, 1.0) }
    }
    sh";
    let on = draw(src, false, WgslEmitOptions::webgpu(true));
    assert!(on.uses_f16 && on.wgsl.starts_with("enable f16;"), "{}", on.wgsl);
    let off = draw(src, false, WgslEmitOptions::webgpu(false));
    assert!(!off.uses_f16, "{}", off.wgsl);
    assert!(!off.wgsl.contains("f16") && !off.wgsl.contains("vec2h") && !off.wgsl.contains("0.5h"), "{}", off.wgsl);
}

const DEPTH_CLIP: &str = "
let pass = struct{depth_projection: mat4x4f, depth_view: mat4x4f}
let sh = {
    vertex_pos: shader.vertex_position(vec4f)
    draw_pass: shader.uniform_buffer(pass)
    pixel: shader.fragment_output(0, vec4f)
    vertex: fn() { self.vertex_pos = vec4(0.25, 0.5, 0.75, 1.0) }
    fragment: fn() { self.pixel = BODY }
}
sh";

/// G10 (and G7's scalar depth loads): the XR depth texture is bound only where `depth_clip`
/// reads it.
#[test]
fn xr_depth_only_with_depth_clip() {
    for options in [WgslEmitOptions::default(), WgslEmitOptions::webgpu(true)] {
        for xr in [false, true] {
            let plain = draw(&DEPTH_CLIP.replace("BODY", "vec4(1.0)"), xr, options);
            assert!(!plain.wgsl.contains("tex_xr_depth"), "{}", plain.wgsl);
            assert!(plain.bindings.textures.is_empty());
            let clipped = draw(&DEPTH_CLIP.replace("BODY", "depth_clip(vec4(0.25, 0.5, 0.75, 1.0), vec4(1.0), 1.0)"), xr, options);
            assert!(clipped.wgsl.contains("tex_xr_depth"), "{}", clipped.wgsl);
            let depth: Vec<_> = clipped.bindings.textures.iter().filter(|t| t.xr_depth).map(|t| (t.binding, t.depth, t.filterable)).collect();
            assert_eq!(depth, [(clipped.xr_depth_binding, true, false)]);
            let dim = clipped.bindings.textures[0].dim;
            assert_eq!(dim, if xr { WgslTextureDim::D2Array } else { WgslTextureDim::D2 });
        }
    }
}

/// G12: geometry words arrive as u32 lanes (the tail as u32 / vec2u / vec3u, so the
/// attribute ends at the record's end) and float fields are bit casts, so no packed bit pattern
/// passes through a float attribute.
#[test]
fn geometry_arrives_as_u32_words() {
    let mut tails = Vec::new();
    for (geom, pos) in [
        ("f32, nil", "vec4(self.geom)"),
        ("vec2f, nil", "vec4(self.geom, 0.0, 1.0)"),
        ("vec3f, nil", "vec4(self.geom, 1.0)"),
        ("vec4f, nil", "self.geom"),
        ("struct{a: vec4f, b: f32}", "self.geom.a + vec4(self.geom.b)"),
        ("struct{a: vec4f, b: vec3f}", "self.geom.a + vec4(self.geom.b, 1.0)"),
    ] {
        let src = format!("let sh = {{
            geom: shader.vertex_buffer({geom})
            vertex_pos: shader.vertex_position(vec4f)
            pixel: shader.fragment_output(0, vec4f)
            vertex: fn() {{ self.vertex_pos = {pos} }}
            fragment: fn() {{ self.pixel = vec4(1.0) }}
        }}
        sh");
        for options in [WgslEmitOptions::default(), WgslEmitOptions::webgpu(true)] {
            let source = draw(&src, false, options);
            let slots = source.geometry_slots;
            let inputs: Vec<_> = source.wgsl.lines().filter(|l| l.contains("packed_geometry_") && l.contains("@location")).map(str::trim).collect();
            assert_eq!(inputs.len(), slots.div_ceil(4), "{geom}: {}", source.wgsl);
            let ty = |line: &str| line.rsplit(':').next().unwrap().trim_end_matches(',').trim().to_string();
            for (k, input) in inputs.iter().enumerate() {
                let lanes = (slots - 4 * k).min(4);
                let expected = if lanes == 1 { "u32".to_string() } else { format!("vec{lanes}u") };
                assert_eq!(ty(input), expected, "{geom}: {}", source.wgsl);
            }
            assert!(source.wgsl.contains("bitcast<f32>(in.packed_geometry_0"), "{geom}: {}", source.wgsl);
            tails.push(slots % 4);
        }
    }
    tails.sort();
    tails.dedup();
    assert_eq!(tails, [0, 1, 2, 3], "every tail width");
}

const UNIFORMS: &str = "
let Inner = struct{k: f32, dir: vec3f}
let Block = struct{a: f32, w: array{f32 4}, b: vec2f, v: array{vec2f 2}, c: vec3f, d: f32, inner: Inner, e: f32, m: mat2x2f, flag: bool}
let sh = {
    vertex_pos: shader.vertex_position(vec4f)
    pixel: shader.fragment_output(0, vec4f)
    block: shader.uniform_buffer(Block)
    u_a: shader.uniform(1.0)
    u_dir: shader.uniform(vec3f)
    u_b: shader.uniform(2.0)
    u_uv: shader.uniform(vec2f)
    u_on: shader.uniform(true)
    u_color: shader.uniform(vec4f)
    u_view: shader.uniform(mat4x4f(1.0,0.0,0.0,0.0, 0.0,1.0,0.0,0.0, 0.0,0.0,1.0,0.0, 0.0,0.0,0.0,1.0))
    u_c: shader.uniform(3.0)
    u_last: shader.uniform(vec3f)
    vertex: fn() { self.vertex_pos = self.u_view * vec4(self.u_dir, self.u_a) }
    fragment: fn() {
        var x = self.block.a + self.block.w[2] + self.block.v[1].y + self.block.c.z + self.block.d + self.block.inner.k + self.block.e
        x += (self.block.m * vec2(1.0, 2.0)).y + self.u_b + self.u_uv.x + self.u_c + self.u_last.z + self.block.inner.dir.y
        if self.u_on && self.block.flag { x += 1.0 }
        self.pixel = self.u_color * x
    }
}
sh";

fn struct_of(m: &CheckedWgslModule, global: &str) -> (Vec<u32>, u32) {
    let g = m.globals.iter().find(|g| g.name == global).unwrap_or_else(|| panic!("no global {global}"));
    let WgslType::Struct(s) = g.ty else { panic!("{global} is no struct") };
    let s = &m.structs[s];
    (s.fields.iter().map(|f| f.byte_offset).collect(), s.byte_size)
}

/// G11: uniform blocks sit at their std140 offsets (as the host's `UniformPacking::Std140`
/// places dyn uniforms) with bools, two-row matrices and small array elements held in
/// uniform-legal types.
#[test]
fn uniform_blocks_match_std140() {
    for options in [WgslEmitOptions::default(), WgslEmitOptions::webgpu(true), WgslEmitOptions::webgpu(false)] {
        let source = draw(UNIFORMS, false, options);
        let m = checked(&source.wgsl);
        // The dyn uniforms in io order, each `slots` 32-bit lanes, as the host packs them.
        let slots = [1, 3, 1, 2, 1, 4, 16, 1, 3];
        let mut cursor = 0;
        let host: Vec<u32> = slots.iter().map(|s| UniformPacking::Std140.place(&mut cursor, *s) as u32 * 4).collect();
        let host_size = cursor.div_ceil(4) as u32 * 16;
        assert_eq!(struct_of(&m, "_mp_dyn_uniforms"), (host, host_size), "{}", source.wgsl);
        let user = source.bindings.uniforms.iter().find(|u| u.kind == WgslUniformKind::User).unwrap();
        assert_eq!(user.size, host_size);
        // std140: a 0, w 16 (stride 16), b 80, v 96 (stride 16), c 128, d 140, inner 144
        // (k, dir at 16: 32 bytes), e 176, m 192 (columns 16 apart), flag 224; size 240.
        let block = source.bindings.uniforms.iter().find(|u| u.kind == WgslUniformKind::Custom).unwrap();
        let global = declared(&source.wgsl).into_iter().find(|(_, g, b)| (*g, *b) == (block.group, block.binding)).unwrap().0;
        assert_eq!(struct_of(&m, &global), (vec![0, 16, 80, 96, 128, 140, 144, 176, 192, 224], 240), "{}", source.wgsl);
        assert_eq!(block.size, 240);
        assert!(source.wgsl.contains("!= 0u)"), "bools read as u32: {}", source.wgsl);
    }
}

/// G4: names WGSL reserves are escaped; the table is sorted for its binary search.
#[test]
fn reserved_names_are_escaped() {
    assert!(WGSL_RESERVED.windows(2).all(|w| w[0] < w[1]), "WGSL_RESERVED must be sorted and unique");
    for word in ["filter", "module", "common", "meta", "self", "ref", "target", "type", "match", "fn", "let", "var", "enable", "diagnostic"] {
        assert!(WGSL_RESERVED.binary_search(&word).is_ok(), "{word}");
    }
    let mut m = IrModule::new();
    m.workgroup = [1, 1, 1];
    let s = m.synthetic_struct("named", vec![IrField { name: name("target"), ty: TY_F32 }, IrField { name: name("meta"), ty: TY_F32 }]);
    m.structs[0].synth = None;
    m.structs[0].name = name("filter");
    let g = m.global(IrGlobalKind::Io(IrIo::Varying), name("common"), s);
    let mut f = IrFunction::new("__module".into(), TY_F32);
    f.params.push(IrParam { name: name("ref"), shadow: 0, ty: TY_F32, inout: false });
    f.params.push(IrParam { name: name("__p"), shadow: 0, ty: TY_F32, inout: false });
    let a = f.expr(ExprKind::Param(0), TY_F32);
    let b = f.expr(ExprKind::Param(1), TY_F32);
    let sum = f.expr(ExprKind::Binary(BinOp::Add, a, b), TY_F32);
    f.body.push(Stmt::Return(sum));
    m.functions.push(f);
    let mut main = IrFunction::new("main".into(), TY_VOID);
    main.entry = Some(IrEntry { stage: IrStage::Compute, inputs: Vec::new(), outputs: Vec::new() });
    let st = main.expr(ExprKind::Global(g), s);
    let k = main.expr(ExprKind::Field(st, 0), TY_F32);
    let call = main.expr(ExprKind::Call(0, vec![k, k]), TY_F32);
    let st = main.expr(ExprKind::Global(g), s);
    let place = main.expr(ExprKind::Field(st, 1), TY_F32);
    main.body.push(Stmt::Assign(place, call));
    m.functions.push(main);
    let wgsl = ir_to_wgsl(&m, &[1], false);
    validate(&wgsl);
    assert!(["struct mp_filter", "mp___module(", "mp_target", "mp_meta"].iter().all(|n| wgsl.contains(n)), "{wgsl}");
}

/// A compute module whose `main` runs `body`, for statement shapes a Splash draw does not
/// reach directly.
fn compute(m: &mut IrModule, main: IrFunction) -> String {
    m.workgroup = [1, 1, 1];
    let mut main = main;
    main.entry = Some(IrEntry { stage: IrStage::Compute, inputs: Vec::new(), outputs: Vec::new() });
    m.functions.push(main);
    let wgsl = ir_to_wgsl(m, &[m.functions.len() as FuncId - 1], false);
    validate(&wgsl);
    wgsl
}

/// G3: a pod method's `self` on a private global (or a field or swizzle of one) goes through a
/// function-space copy that is written back, as WGSL takes no `ptr<private>` for a
/// `ptr<function>` parameter.
#[test]
fn inout_receivers_outside_function_space() {
    let mut m = IrModule::new();
    let vec2 = m.vec_ty(2, IrScalar::F32);
    let vec4 = m.vec_ty(4, IrScalar::F32);
    let s = m.synthetic_struct("Acc", vec![IrField { name: name("sum"), ty: TY_F32 }, IrField { name: name("dir"), ty: vec2 }]);
    let acc = m.global(IrGlobalKind::Io(IrIo::Varying), name("v_acc"), s);
    let col = m.global(IrGlobalKind::Io(IrIo::Varying), name("v_col"), vec4);
    // add(self: inout Acc, x) -> f32 { self.sum += x; return self.sum }
    let mut add = IrFunction::new("Acc_add".into(), TY_F32);
    add.params.push(IrParam { name: name("self"), shadow: 0, ty: s, inout: true });
    add.params.push(IrParam { name: name("x"), shadow: 0, ty: TY_F32, inout: false });
    let p = add.expr(ExprKind::Param(0), s);
    let d = add.expr(ExprKind::Deref(p), s);
    let sum = add.expr(ExprKind::Field(d, 0), TY_F32);
    let x = add.expr(ExprKind::Param(1), TY_F32);
    add.body.push(Stmt::CompoundAssign(sum, BinOp::Add, x));
    add.body.push(Stmt::Return(sum));
    m.functions.push(add);
    // grow(self: inout vec2) { self = self * 2.0 }
    let mut grow = IrFunction::new("vec2_grow".into(), TY_VOID);
    grow.params.push(IrParam { name: name("self"), shadow: 0, ty: vec2, inout: true });
    let p = grow.expr(ExprKind::Param(0), vec2);
    let d = grow.expr(ExprKind::Deref(p), vec2);
    let two = grow.expr(ExprKind::Lit(IrLit::F32(2.0)), TY_F32);
    let doubled = grow.expr(ExprKind::Binary(BinOp::Mul, d, two), vec2);
    grow.body.push(Stmt::Assign(d, doubled));
    m.functions.push(grow);

    let mut main = IrFunction::new("main".into(), TY_VOID);
    let g = main.expr(ExprKind::Global(acc), s);
    let r = main.expr(ExprKind::AddrOf(g), s);
    let one = main.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
    let call = main.expr(ExprKind::Call(0, vec![r, one]), TY_F32);
    let t = main.local(name("t"), 0, TY_F32, false, LocalKind::User);
    main.body.push(Stmt::Local(t, call));
    // if acc.add(t) > 0.5 { acc.dir.grow() }
    let g = main.expr(ExprKind::Global(acc), s);
    let r = main.expr(ExprKind::AddrOf(g), s);
    let tv = main.expr(ExprKind::Local(t), TY_F32);
    let call = main.expr(ExprKind::Call(0, vec![r, tv]), TY_F32);
    let half = main.expr(ExprKind::Lit(IrLit::F32(0.5)), TY_F32);
    let cond = main.expr(ExprKind::Binary(BinOp::Gt, call, half), TY_BOOL);
    let g = main.expr(ExprKind::Global(acc), s);
    let dir = main.expr(ExprKind::Field(g, 1), vec2);
    let r = main.expr(ExprKind::AddrOf(dir), vec2);
    let grow_dir = main.expr(ExprKind::Call(1, vec![r]), TY_VOID);
    main.body.push(Stmt::If(cond, vec![Stmt::Expr(grow_dir)], Vec::new()));
    // col.zx.grow()
    let c = main.expr(ExprKind::Global(col), vec4);
    let zx = main.expr(ExprKind::Swizzle(c, [2, 0, 0, 0], 2), vec2);
    let r = main.expr(ExprKind::AddrOf(zx), vec2);
    let grow_zx = main.expr(ExprKind::Call(1, vec![r]), TY_VOID);
    main.body.push(Stmt::Expr(grow_zx));
    let wgsl = compute(&mut m, main);
    assert_eq!(wgsl.matches("&_mp_inout_").count(), 4, "{wgsl}");
    assert!(wgsl.contains(".z = _mp_inout_") && wgsl.contains(".x = _mp_inout_"), "swizzle lanes written back: {wgsl}");
}

/// G5: a compound assignment to a multi-lane swizzle evaluates its value once and writes the
/// lanes back one by one; G6: a loop counter takes its local's type; G8: `fma` splats scalar
/// operands; G14: a void call is a plain statement.
#[test]
fn statement_shapes() {
    let mut m = IrModule::new();
    let vec2 = m.vec_ty(2, IrScalar::F32);
    let vec3 = m.vec_ty(3, IrScalar::F32);
    let vec4 = m.vec_ty(4, IrScalar::F32);
    let vec3u = m.vec_ty(3, IrScalar::U32);
    let col = m.global(IrGlobalKind::Io(IrIo::Varying), name("v_col"), vec4);
    let mut poke = IrFunction::new("poke".into(), TY_VOID);
    let c = poke.expr(ExprKind::Global(col), vec4);
    let one = poke.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
    let v = poke.expr(ExprKind::Construct(vec![one]), vec4);
    poke.body.push(Stmt::Assign(c, v));
    m.functions.push(poke);

    let mut main = IrFunction::new("main".into(), TY_VOID);
    let call = main.expr(ExprKind::Call(0, Vec::new()), TY_VOID);
    main.body.push(Stmt::Expr(call));
    let l = main.local(name("c"), 0, vec4, true, LocalKind::User);
    let half = main.expr(ExprKind::Lit(IrLit::F32(0.5)), TY_F32);
    let init = main.expr(ExprKind::Construct(vec![half]), vec4);
    main.body.push(Stmt::Local(l, init));
    let c = main.expr(ExprKind::Local(l), vec4);
    let xyz = main.expr(ExprKind::Swizzle(c, [0, 1, 2, 0], 3), vec3);
    main.body.push(Stmt::CompoundAssign(xyz, BinOp::Mul, half));
    let wx = main.expr(ExprKind::Swizzle(c, [3, 0, 0, 0], 2), vec2);
    let ones = main.expr(ExprKind::Construct(vec![half]), vec2);
    main.body.push(Stmt::CompoundAssign(wx, BinOp::Add, ones));
    let g = main.expr(ExprKind::Global(col), vec4);
    let gzy = main.expr(ExprKind::Swizzle(g, [2, 1, 0, 0], 2), vec2);
    main.body.push(Stmt::CompoundAssign(gzy, BinOp::Sub, ones));
    let k = main.local(name("k"), 0, vec3u, true, LocalKind::User);
    let one_u = main.expr(ExprKind::Lit(IrLit::U32(1)), TY_U32);
    let init = main.expr(ExprKind::Construct(vec![one_u]), vec3u);
    main.body.push(Stmt::Local(k, init));
    let kv = main.expr(ExprKind::Local(k), vec3u);
    let kxy = main.expr(ExprKind::Swizzle(kv, [0, 1, 0, 0], 2), m.vec_ty(2, IrScalar::U32));
    main.body.push(Stmt::CompoundAssign(kxy, BinOp::Shl, one_u));
    // for i in 0i..4i { c.x += fma(c.xyz, 2.0, c.zyx).y }
    let i = main.local(name("i"), 0, TY_I32, true, LocalKind::User);
    let zero = main.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32);
    let four = main.expr(ExprKind::Lit(IrLit::I32(4)), TY_I32);
    let two = main.expr(ExprKind::Lit(IrLit::F32(2.0)), TY_F32);
    let zyx = main.expr(ExprKind::Swizzle(c, [2, 1, 0, 0], 3), vec3);
    let fma = main.expr(ExprKind::Builtin(Builtin::Fma, vec![xyz, two, zyx]), vec3);
    let y = main.expr(ExprKind::Swizzle(fma, [1, 0, 0, 0], 1), TY_F32);
    let x = main.expr(ExprKind::Swizzle(c, [0, 0, 0, 0], 1), TY_F32);
    main.body.push(Stmt::For(i, zero, four, vec![Stmt::CompoundAssign(x, BinOp::Add, y)]));
    let cv = main.expr(ExprKind::Local(l), vec4);
    main.body.push(Stmt::Assign(g, cv));
    let wgsl = compute(&mut m, main);
    assert!(!wgsl.contains("_ = poke()") && wgsl.contains("poke();"), "{wgsl}");
    assert!(!wgsl.contains(".xyz *=") && !wgsl.contains(".wx +=") && !wgsl.contains(".zy -="), "{wgsl}");
    assert!(wgsl.contains("i32"), "{wgsl}");
}

/// G7: a scalar load from a colour texture takes the first lane of WGSL's vec4.
#[test]
fn scalar_texture_load() {
    let mut m = IrModule::new();
    let tex_ty = m.ty(IrTy::Texture(makepad_script::makepad_shader::shader_output::TextureType::Texture2d));
    let vec2i = m.vec_ty(2, IrScalar::I32);
    let tex = m.global(IrGlobalKind::Io(IrIo::Texture(makepad_script::makepad_shader::shader_output::TextureType::Texture2d)), name("depth_copy"), tex_ty);
    m.globals[tex as usize].binding = Some(0);
    let out = m.global(IrGlobalKind::Io(IrIo::Varying), name("v_out"), TY_F32);
    let mut main = IrFunction::new("main".into(), TY_VOID);
    let t = main.expr(ExprKind::Global(tex), tex_ty);
    let zero = main.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32);
    let coord = main.expr(ExprKind::Construct(vec![zero]), vec2i);
    let load = main.expr(ExprKind::TexLoad(t, coord, NO_EXPR, zero), TY_F32);
    let o = main.expr(ExprKind::Global(out), TY_F32);
    main.body.push(Stmt::Assign(o, load));
    let wgsl = compute(&mut m, main);
    assert!(wgsl.contains(").x"), "{wgsl}");
}

/// G15: read-only storage buffers bind in draws; writable ones need another backend.
#[test]
fn draw_storage_buffers() {
    let src = "let sh = {
        geom: shader.vertex_buffer(vec2f, nil)
        vertex_pos: shader.vertex_position(vec4f)
        pixel: shader.fragment_output(0, vec4f)
        a: shader.buffer(vec4f)
        b: shader.buffer(u32)
        vertex: fn() { self.vertex_pos = vec4f(self.geom, 0.0, 1.0) + self.a[self.b[0]] }
        fragment: fn() { self.pixel = self.a[self.b[1]] }
    }
    sh";
    for options in [WgslEmitOptions::default(), WgslEmitOptions::webgpu(true)] {
        let source = draw(src, false, options);
        assert_eq!(source.bindings.storage_buffers.len(), 2);
        assert_eq!(source.wgsl.matches("var<storage, read> ").count(), 2, "{}", source.wgsl);
    }
}

/// A vertex stage has no derivatives, so WGSL takes no `textureSample` in it: what it samples
/// directly or through a helper reads level 0, as on the other backends. The fragment stage
/// keeps its own level, also in a helper that both stages run.
#[test]
fn vertex_samples_read_level_zero() {
    let source = draw("{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    pixel: shader.fragment_output(0, vec4f)
    history: shader.texture_2d(float)
    data: shader.texture_2d(float)
    v: shader.varying(vec4f)
    shared: fn(at: vec2){ return self.history.sample(at) }
    height: fn(at: vec2){ return self.shared(at).x + self.data.sample_nearest(at).x }
    vertex: fn() {
        self.v = self.history.sample(self.geom) + vec4(self.height(self.geom))
        self.vertex_pos = vec4(self.geom, 0.0, 1.0)
    }
    fragment: fn() { self.pixel = self.v + self.shared(self.v.xy) + self.data.sample_nearest(self.v.xy) }
}", false, WgslEmitOptions::webgpu(false));
    let body = |head: &str| {
        let at = source.wgsl.find(head).unwrap_or_else(|| panic!("no {head}:\n{}", source.wgsl));
        source.wgsl[at..].split("\n}").next().unwrap()
    };
    let shared = body("fn io_shared(");
    assert!(shared.contains("textureSample(") && !shared.contains("textureSampleLevel("), "{shared}");
    assert!(body("fn io_shared_level0(").contains("textureSampleLevel("));
    let height = body("fn io_height(");
    assert!(height.contains("io_shared_level0(") && height.contains("textureSampleLevel(") && !height.contains("textureSample("), "{height}");
    let vertex = body("fn io_vertex(");
    assert!(vertex.contains("textureSampleLevel(") && !vertex.contains("textureSample("), "{vertex}");
    let fragment = body("fn io_fragment(");
    assert!(fragment.contains("io_shared(") && fragment.contains("textureSample("), "{fragment}");
    let nearest = source.bindings.textures.iter().find(|t| t.name == name("data")).unwrap();
    assert!(!nearest.filterable, "nearest sampling alone takes any float texture");
}
