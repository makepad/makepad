#![forbid(unsafe_code)]

//! Shared SPIR-V inputs for the draw contract and the two ISA integration tests.

use makepad_shader::shader_ir::*;
use makepad_shader::shader_ir_draw::*;
use makepad_shader::spirv::*;
use makepad_shader::spirv_read::{ir_check, spirv_to_ir, SpirvModule};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Case {
    Tint,
    Instanced,
    Textured,
}

fn var(b: &mut SpvBuilder, class: u32, ty: u32, decoration: u32, value: u32) -> u32 {
    let ptr = b.type_pointer(class, ty);
    let id = b.global_variable(ptr, class, 0);
    b.decorate(id, decoration, &[value]);
    id
}

fn start(b: &mut SpvBuilder, stage: u32, io: &[u32]) {
    let void = b.type_void();
    let signature = b.type_function(void, &[]);
    let main = b.id();
    let label = b.id();
    b.entry_point(stage, main, "main", io);
    if stage == EXEC_MODEL_FRAGMENT { b.execution_mode(main, EXEC_MODE_ORIGIN_UPPER_LEFT); }
    spv_inst(&mut b.functions, OP_FUNCTION, &[void, main, 0, signature]);
    spv_inst(&mut b.functions, OP_LABEL, &[label]);
}

fn result(b: &mut SpvBuilder, op: u32, ty: u32, args: &[u32]) -> u32 {
    let id = b.id();
    let mut operands = vec![ty, id];
    operands.extend_from_slice(args);
    spv_inst(&mut b.functions, op, &operands);
    id
}

fn finish(mut b: SpvBuilder) -> SpirvModule {
    spv_inst(&mut b.functions, OP_RETURN, &[]);
    spv_inst(&mut b.functions, OP_FUNCTION_END, &[]);
    spirv_to_ir(&b.finish()).unwrap()
}

fn vertex(case: Case) -> SpirvModule {
    let mut b = SpvBuilder::new();
    let f = b.type_f32();
    let v4 = b.type_vector(f, 4);
    let pos = var(&mut b, SC_INPUT, v4, DECO_LOCATION, 0);
    let clip = var(&mut b, SC_OUTPUT, v4, DECO_BUILT_IN, BUILTIN_POSITION);
    match case {
        Case::Tint | Case::Textured => {
            let ty = if case == Case::Tint { v4 } else { b.type_vector(f, 2) };
            let attr = var(&mut b, SC_INPUT, ty, DECO_LOCATION, 2);
            let out = var(&mut b, SC_OUTPUT, ty, DECO_LOCATION, 7);
            start(&mut b, EXEC_MODEL_VERTEX, &[pos, attr, clip, out]);
            let p = result(&mut b, OP_LOAD, v4, &[pos]);
            spv_inst(&mut b.functions, OP_STORE, &[clip, p]);
            let value = result(&mut b, OP_LOAD, ty, &[attr]);
            spv_inst(&mut b.functions, OP_STORE, &[out, value]);
        }
        Case::Instanced => {
            let u = b.type_u32();
            let offset = var(&mut b, SC_INPUT, v4, DECO_LOCATION, 2);
            let vertex = var(&mut b, SC_INPUT, u, DECO_BUILT_IN, BUILTIN_VERTEX_INDEX);
            let instance = var(&mut b, SC_INPUT, u, DECO_BUILT_IN, BUILTIN_INSTANCE_INDEX);
            let out = var(&mut b, SC_OUTPUT, u, DECO_LOCATION, 7);
            b.decorate(out, DECO_FLAT, &[]);
            start(&mut b, EXEC_MODEL_VERTEX, &[pos, offset, vertex, instance, clip, out]);
            let p = result(&mut b, OP_LOAD, v4, &[pos]);
            let delta = result(&mut b, OP_LOAD, v4, &[offset]);
            let moved = result(&mut b, OP_F_ADD, v4, &[p, delta]);
            spv_inst(&mut b.functions, OP_STORE, &[clip, moved]);
            let v = result(&mut b, OP_LOAD, u, &[vertex]);
            let i = result(&mut b, OP_LOAD, u, &[instance]);
            let id = result(&mut b, OP_I_ADD, u, &[v, i]);
            spv_inst(&mut b.functions, OP_STORE, &[out, id]);
        }
    }
    finish(b)
}

fn fragment(case: Case) -> SpirvModule {
    let mut b = SpvBuilder::new();
    let f = b.type_f32();
    let v4 = b.type_vector(f, 4);
    let out = var(&mut b, SC_OUTPUT, v4, DECO_LOCATION, 0);
    let color = match case {
        Case::Tint => {
            let input = var(&mut b, SC_INPUT, v4, DECO_LOCATION, 7);
            let block = b.intern_type(OP_TYPE_STRUCT, &[v4]);
            b.decorate(block, DECO_BLOCK, &[]);
            b.member_decorate(block, 0, DECO_OFFSET, &[0]);
            let tint = var(&mut b, SC_UNIFORM, block, DECO_BINDING, 5);
            b.decorate(tint, DECO_DESCRIPTOR_SET, &[1]);
            // Only the helper uses the uniform. Its ID precedes the entry ID.
            let helper = b.id();
            let sig = b.type_function(v4, &[]);
            let label = b.id();
            spv_inst(&mut b.functions, OP_FUNCTION, &[v4, helper, 0, sig]);
            spv_inst(&mut b.functions, OP_LABEL, &[label]);
            let ptr = b.type_pointer(SC_UNIFORM, v4);
            let zero = b.const_u32(0);
            let field = result(&mut b, OP_ACCESS_CHAIN, ptr, &[tint, zero]);
            let value = result(&mut b, OP_LOAD, v4, &[field]);
            spv_inst(&mut b.functions, OP_RETURN_VALUE, &[value]);
            spv_inst(&mut b.functions, OP_FUNCTION_END, &[]);
            start(&mut b, EXEC_MODEL_FRAGMENT, &[input, out]);
            let scale = result(&mut b, OP_FUNCTION_CALL, v4, &[helper]);
            let color = result(&mut b, OP_LOAD, v4, &[input]);
            result(&mut b, OP_F_MUL, v4, &[color, scale])
        }
        Case::Instanced => {
            let u = b.type_u32();
            let boolean = b.type_bool();
            let input = var(&mut b, SC_INPUT, u, DECO_LOCATION, 7);
            b.decorate(input, DECO_FLAT, &[]);
            let coord = var(&mut b, SC_INPUT, v4, DECO_BUILT_IN, BUILTIN_FRAG_COORD);
            let second = var(&mut b, SC_OUTPUT, v4, DECO_LOCATION, 1);
            start(&mut b, EXEC_MODEL_FRAGMENT, &[input, coord, out, second]);
            let p = result(&mut b, OP_LOAD, v4, &[coord]);
            let x = result(&mut b, OP_COMPOSITE_EXTRACT, f, &[p, 0]);
            let id = result(&mut b, OP_LOAD, u, &[input]);
            let value = result(&mut b, OP_CONVERT_U_TO_F, f, &[id]);
            let condition = result(&mut b, OP_F_ORD_LESS_THAN, boolean, &[x, value]);
            let kill = b.id();
            let merge = b.id();
            spv_inst(&mut b.functions, OP_SELECTION_MERGE, &[merge, 0]);
            spv_inst(&mut b.functions, OP_BRANCH_CONDITIONAL, &[condition, kill, merge]);
            spv_inst(&mut b.functions, OP_LABEL, &[kill]);
            spv_inst(&mut b.functions, OP_KILL, &[]);
            spv_inst(&mut b.functions, OP_LABEL, &[merge]);
            let one = b.const_f32(1.0);
            spv_inst(&mut b.functions, OP_STORE, &[second, p]);
            result(&mut b, OP_COMPOSITE_CONSTRUCT, v4, &[value, x, value, one])
        }
        Case::Textured => {
            b.capability(CAP_IMAGE_QUERY);
            let v2 = b.type_vector(f, 2);
            let i = b.type_i32();
            let i2 = b.type_vector(i, 2);
            let uv = var(&mut b, SC_INPUT, v2, DECO_LOCATION, 7);
            let image = b.type_image(f, DIM_2D, false, false);
            let sampled = b.type_sampled_image(image);
            let tex = var(&mut b, SC_UNIFORM_CONSTANT, sampled, DECO_BINDING, 3);
            b.decorate(tex, DECO_DESCRIPTOR_SET, &[0]);
            start(&mut b, EXEC_MODEL_FRAGMENT, &[uv, out]);
            let xy = result(&mut b, OP_LOAD, v2, &[uv]);
            let handle = result(&mut b, OP_LOAD, sampled, &[tex]);
            let raw = result(&mut b, OP_IMAGE, image, &[handle]);
            let zero = b.const_u32(0);
            let size = result(&mut b, OP_IMAGE_QUERY_SIZE_LOD, i2, &[raw, zero]);
            let size = result(&mut b, OP_CONVERT_S_TO_F, v2, &[size]);
            let normalized = result(&mut b, OP_F_DIV, v2, &[xy, size]);
            result(&mut b, OP_IMAGE_SAMPLE_IMPLICIT_LOD, v4, &[handle, normalized])
        }
    };
    spv_inst(&mut b.functions, OP_STORE, &[out, color]);
    finish(b)
}

fn layout(case: Case) -> DrawVertexLayout {
    use VertexStep::*;
    let (vertex_words, instance_words, step, word_offset, words) = match case {
        Case::Tint => (8, 0, Vertex, 4, 4),
        Case::Instanced => (4, 4, Instance, 0, 4),
        Case::Textured => (6, 0, Vertex, 4, 2),
    };
    DrawVertexLayout { vertex_words, instance_words, attrs: vec![
        VertexAttr { location: 2, step, word_offset, words },
        VertexAttr { location: 0, step: Vertex, word_offset: 0, words: 4 },
    ] }
}

fn merged(case: Case) -> MergedDrawIr {
    let vs = vertex(case);
    let fs = fragment(case);
    let pair = merge_draw_ir(&vs.ir, vs.entries[0].func, &fs.ir, fs.entries[0].func).unwrap();
    ir_check(&pair.ir).unwrap();
    for resource in &fs.reflection.resources {
        let g = pair.fs_globals[resource.global as usize];
        assert_eq!(pair.ir.globals[g as usize].binding, fs.ir.globals[resource.global as usize].binding);
    }
    pair
}

pub fn draw(case: Case) -> (IrModule, SassDrawInfo) {
    let MergedDrawIr { mut ir, vertex, fragment, .. } = merged(case);
    let info = build_sass_entries_from_ir(&mut ir, vertex, fragment, &layout(case)).unwrap();
    ir_check(&ir).unwrap();
    assert_eq!((info.vertex, info.fragment), (vertex, fragment));
    for f in &ir.functions {
        assert!(f.entry.is_none());
        assert!(!f.exprs.iter().any(|e| matches!(e.kind, ExprKind::EntryIn(_) | ExprKind::EntryOut(_))));
    }
    (ir, info)
}

#[test]
fn color_and_uniform_in_callee() {
    let (ir, info) = draw(Case::Tint);
    assert_eq!(info.geometry_words, 8);
    assert_eq!(info.geometry, [SassField { io: 0, offset: 0, words: 4 }, SassField { io: 2, offset: 4, words: 4 }]);
    assert_eq!(info.varyings.len(), 8);
    for (i, l) in info.varyings.iter().enumerate() {
        assert_eq!(l.addr, SASS_ATTR_POSITION + 4 * i as u32);
        assert_eq!(l.interp, if i < 4 { SassInterp::ScreenLinear } else { SassInterp::Perspective });
    }
    let [u] = info.uniforms[..] else { panic!("one uniform") };
    assert_eq!((u.io, u.offset, u.words, info.cbuf0_bytes), (u.global as usize, 0, 4, 16));
    assert_eq!(ir.globals[u.global as usize].binding, Some(5));
}

#[test]
fn instanced_flat_fragment_position_and_targets() {
    let (ir, info) = draw(Case::Instanced);
    assert_eq!((info.geometry_words, info.instance_words), (4, 4));
    assert_eq!(info.instance, [SassField { io: 2, offset: 0, words: 4 }]);
    for addr in [SASS_ATTR_VERTEX_ID, SASS_ATTR_INSTANCE_ID] {
        assert!(info.vs_in.iter().any(|l| l.addr == addr && l.interp == SassInterp::Flat));
    }
    let inputs: Vec<_> = info.vs_in.iter().filter(|l| l.addr < SASS_ATTR_INSTANCE_ID).map(|l| l.addr).collect();
    assert_eq!(inputs, (0..8).map(|i| SASS_ATTR_GENERIC + 4 * i).collect::<Vec<_>>());
    assert_eq!(info.varyings.iter().filter(|l| l.addr == SASS_ATTR_GENERIC && l.interp == SassInterp::Flat).count(), 1);
    let coords: Vec<_> = info.varyings.iter().filter(|l|
        ir.globals[l.global as usize].kind == IrGlobalKind::Io(IrIo::FragmentPosition)).collect();
    assert_eq!(coords.len(), 4);
    for l in coords { assert_eq!((l.addr, l.interp), (SASS_ATTR_POSITION + 4 * l.comp, SassInterp::ScreenLinear)); }
    assert_eq!(info.fs_out.len(), 8);
    for (i, l) in info.fs_out.iter().enumerate() { assert_eq!((l.addr, l.interp), (4 * i as u32, SassInterp::Flat)); }
}

#[test]
fn sampled_image_and_dimensions() {
    let (ir, info) = draw(Case::Textured);
    let [t] = info.textures[..] else { panic!("one texture") };
    assert_eq!((t.io, t.sampler, t.offset), (t.global as usize, Some(0), 0));
    assert_eq!(ir.globals[t.io].binding, Some(3));
    assert_eq!(info.tex_sizes, [(0, 4)]);
    assert_eq!(info.cbuf0_bytes, 12);
    let mut queries = 0;
    for f in &ir.functions {
        for (e, live) in f.exprs.iter().zip(live_exprs(f)) {
            if live && matches!(e.kind, ExprKind::TexSize(_)) {
                assert_eq!(*ir.get(e.ty), IrTy::Vec(2, IrScalar::F32));
                queries += 1;
            }
        }
    }
    assert_eq!(queries, 1);
}

#[test]
fn rejects_bad_interfaces_and_layouts_before_rewriting() {
    fn reject(mut pair: MergedDrawIr, layout: &DrawVertexLayout, reason: &str) {
        let n = pair.ir.globals.len();
        let err = build_sass_entries_from_ir(&mut pair.ir, pair.vertex, pair.fragment, layout).unwrap_err();
        assert!(err.contains(reason), "{err:?} should mention {reason:?}");
        assert_eq!(pair.ir.globals.len(), n);
        assert!(pair.ir.functions[pair.vertex as usize].entry.is_some());
        assert!(pair.ir.functions[pair.fragment as usize].entry.is_some());
    }
    let base = merged(Case::Tint);
    let valid = layout(Case::Tint);
    let vs = base.vertex as usize;
    let fs = base.fragment as usize;
    let mut bad = base.clone();
    bad.ir.functions[vs].entry.as_mut().unwrap().outputs[0].binding = IrIoBinding::Location(1);
    reject(bad, &valid, "Position");
    for (index, error) in [(0, "Position"), (1, "location 7")] {
        let mut bad = base.clone();
        let f = &mut bad.ir.functions[vs];
        f.body.retain(|stmt| !matches!(stmt, Stmt::Assign(dst, _) if matches!(f.exprs[*dst as usize].kind, ExprKind::EntryOut(i) if i == index)));
        reject(bad, &valid, error);
    }
    let mut bad = base.clone();
    bad.ir.functions[fs].entry.as_mut().unwrap().inputs[0].binding = IrIoBinding::Location(4);
    reject(bad, &valid, "location 4");
    let mut bad = base.clone();
    let ty = bad.ir.vec_ty(4, IrScalar::U32);
    let f = &mut bad.ir.functions[fs];
    f.entry.as_mut().unwrap().inputs[0].ty = ty;
    for e in &mut f.exprs {
        if matches!(e.kind, ExprKind::EntryIn(0)) { e.ty = ty; }
    }
    reject(bad, &valid, "type mismatch");
    for (binding, error) in [
        (IrIoBinding::Location(SASS_MAX_TARGETS as u32), "colour output"),
        (IrIoBinding::Builtin(IrBuiltinIo::FragDepth), "FragDepth"),
    ] {
        let mut bad = base.clone();
        bad.ir.functions[fs].entry.as_mut().unwrap().outputs[0].binding = binding;
        reject(bad, &valid, error);
    }
    let mut bad = base.clone();
    let ty = bad.ir.vec_ty(4, IrScalar::U32);
    let f = &mut bad.ir.functions[fs];
    f.entry.as_mut().unwrap().outputs[0].ty = ty;
    for e in &mut f.exprs {
        if matches!(e.kind, ExprKind::EntryOut(0)) { e.ty = ty; }
    }
    let zero = f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
    let value = f.expr(ExprKind::Construct(vec![zero]), ty);
    for stmt in &mut f.body {
        if let Stmt::Assign(dst, src) = stmt {
            if matches!(f.exprs[*dst as usize].kind, ExprKind::EntryOut(0)) { *src = value; }
        }
    }
    reject(bad, &valid, "f32 lanes");
    let mut bad = valid.clone();
    bad.vertex_words = 4 * SASS_MAX_ATTRIBUTES;
    bad.instance_words = 1;
    reject(base.clone(), &bad, "32");
    let mut bad = valid.clone();
    bad.attrs[0].word_offset = usize::MAX;
    reject(base.clone(), &bad, "record");
    let mut bad = valid.clone();
    bad.attrs.push(bad.attrs[0]);
    reject(base.clone(), &bad, "duplicate");
    let mut bad = valid.clone();
    bad.attrs[0].words = 3;
    reject(base.clone(), &bad, "3 words");
    reject(base, &DrawVertexLayout::default(), "missing vertex attribute");
}

#[test]
fn stage_validation_and_dangling_references() {
    let mut pair = merged(Case::Tint);
    assert!(merge_draw_ir(&pair.ir, pair.fragment, &pair.ir, pair.vertex).unwrap_err().contains("Vertex"));
    assert!(merge_draw_ir(&pair.ir, u32::MAX, &pair.ir, pair.fragment).is_err());
    let f = &mut pair.ir.functions[pair.vertex as usize];
    f.body.push(Stmt::Expr(100_000));
    assert!(merge_draw_ir(&pair.ir, pair.vertex, &pair.ir, pair.fragment).is_err());
    assert!(build_sass_entries_from_ir(&mut pair.ir, pair.vertex, pair.fragment, &layout(Case::Tint)).is_err());
}

#[test]
fn resources_are_live_and_a_texture_has_one_sampler() {
    let mut pair = merged(Case::Textured);
    let unused = pair.ir.globals.len() as GlobalId;
    let mut g = pair.ir.globals[0].clone();
    g.kind = IrGlobalKind::Io(IrIo::Storage(true));
    g.ty = pair.ir.ty(IrTy::Array(TY_U32, 0));
    pair.ir.globals.push(g.clone());
    let f = &mut pair.ir.functions[pair.fragment as usize];
    let dead = f.expr(ExprKind::Global(unused), g.ty);
    let mut clean = pair.ir.clone();
    let attrs = layout(Case::Textured);
    let info = build_sass_entries_from_ir(&mut clean, pair.vertex, pair.fragment, &attrs).unwrap();
    assert_eq!(info.textures.len(), 1);
    let f = &mut pair.ir.functions[pair.fragment as usize];
    f.body.insert(0, Stmt::Expr(dead));
    for kind in [IrGlobalKind::Io(IrIo::Storage(true)), IrGlobalKind::Io(IrIo::Workgroup),
        IrGlobalKind::StorageTexture(makepad_shader::shader_ir_compute::StorageTextureFormat::Rgba8unorm)] {
        pair.ir.globals[unused as usize].kind = kind;
        let err = build_sass_entries_from_ir(&mut pair.ir, pair.vertex, pair.fragment, &attrs).unwrap_err();
        assert!(err.contains("unsupported draw resource"), "{err}");
    }
    let mut second = pair.ir.globals.iter().find(|g| matches!(g.kind, IrGlobalKind::Sampler(_))).unwrap().clone();
    second.kind = IrGlobalKind::Sampler(1);
    pair.ir.globals.push(second);
    let f = &mut pair.ir.functions[pair.fragment as usize];
    f.body.remove(0);
    let mut sample = f.exprs.iter().find(|e| matches!(e.kind, ExprKind::Sample(_))).unwrap().clone();
    let ExprKind::Sample(s) = &mut sample.kind else { unreachable!() };
    s.sampler = 1;
    let other = f.expr(sample.kind, sample.ty);
    f.body.insert(0, Stmt::Expr(other));
    let err = build_sass_entries_from_ir(&mut pair.ir, pair.vertex, pair.fragment, &attrs).unwrap_err();
    assert!(err.contains("two samplers"), "{err}");
}

#[test]
fn mixed_interpolation_and_integer_attributes() {
    // Add signed and unsigned words alongside the SPIR-V color and uniform.
    let mut vs = vertex(Case::Tint);
    let mut fs = fragment(Case::Tint);
    let mut attrs = layout(Case::Tint);
    for (loc, ty, step) in [(3, TY_I32, VertexStep::Vertex), (4, TY_U32, VertexStep::Instance)] {
        let v = &mut vs.ir.functions[vs.entries[0].func as usize];
        let f = &mut fs.ir.functions[fs.entries[0].func as usize];
        let io = IrEntryIo { name: format!("id{loc}"), ty, binding: IrIoBinding::Location(loc) };
        let entry = v.entry.as_mut().unwrap();
        let k = entry.outputs.len() as u32;
        entry.inputs.push(io.clone());
        entry.outputs.push(io.clone());
        let src = v.expr(ExprKind::EntryIn(k), ty);
        let dst = v.expr(ExprKind::EntryOut(k), ty);
        v.body.insert(0, Stmt::Assign(dst, src));
        f.entry.as_mut().unwrap().inputs.push(io);
        let read = f.expr(ExprKind::EntryIn(k - 1), ty);
        f.body.insert(0, Stmt::Expr(read));
        let stride = if step == VertexStep::Vertex { &mut attrs.vertex_words } else { &mut attrs.instance_words };
        attrs.attrs.push(VertexAttr { location: loc, step, word_offset: *stride, words: 1 });
        *stride += 1;
    }
    fs.ir.set_location_interp(3, IrInterp::Flat);
    let mut pair = merge_draw_ir(&vs.ir, vs.entries[0].func, &fs.ir, fs.entries[0].func).unwrap();
    let info = build_sass_entries_from_ir(&mut pair.ir, pair.vertex, pair.fragment, &attrs).unwrap();
    ir_check(&pair.ir).unwrap();
    assert_eq!(info.varyings.len(), 10);
    assert!(info.varyings[4..8].iter().all(|l| l.interp == SassInterp::Perspective));
    assert!(info.varyings[8..].iter().all(|l| l.interp == SassInterp::Flat));
    assert_eq!(info.varyings[9].addr, SASS_ATTR_GENERIC + 20);
    assert_eq!(info.vs_in.last().unwrap().addr, SASS_ATTR_GENERIC + 48);
    assert_eq!(info.uniforms[0].words, 4);
    assert!(pair.ir.functions[info.vertex as usize].exprs.iter().any(|e| e.ty == TY_I32 && matches!(e.kind, ExprKind::Bitcast(_))));
}

#[test]
fn linear_varyings_and_lane_limit() {
    let mut pair = merged(Case::Tint);
    pair.ir.set_location_interp(7, IrInterp::Linear);
    let v4 = pair.ir.vec_ty(4, IrScalar::F32);
    for loc in 10..42 {
        let io = IrEntryIo { name: format!("v{loc}"), ty: v4, binding: IrIoBinding::Location(loc) };
        let v = &mut pair.ir.functions[pair.vertex as usize];
        let k = v.entry.as_ref().unwrap().outputs.len() as u32;
        v.entry.as_mut().unwrap().outputs.push(io.clone());
        let src = v.expr(ExprKind::EntryIn(1), v4);
        let dst = v.expr(ExprKind::EntryOut(k), v4);
        v.body.insert(0, Stmt::Assign(dst, src));
        let f = &mut pair.ir.functions[pair.fragment as usize];
        f.entry.as_mut().unwrap().inputs.push(io);
        let read = f.expr(ExprKind::EntryIn(k - 1), v4);
        f.body.insert(0, Stmt::Expr(read));
        if loc == 40 {
            let mut exact = pair.ir.clone();
            let info = build_sass_entries_from_ir(&mut exact, pair.vertex, pair.fragment, &layout(Case::Tint)).unwrap();
            let last = info.varyings.last().unwrap();
            assert_eq!((last.addr, last.interp), (SASS_ATTR_GENERIC + 4 * 127, SassInterp::ScreenLinear));
        }
    }
    let err = build_sass_entries_from_ir(&mut pair.ir, pair.vertex, pair.fragment, &layout(Case::Tint)).unwrap_err();
    assert!(err.contains("128 varying lanes"), "{err}");
}

#[test]
fn shared_module_preserves_or_separates_resources_and_interns_types() {
    use makepad_shader::makepad_live_id::{id, LiveId};
    let MergedDrawIr { mut ir, vertex, fragment, .. } = merged(Case::Textured);
    let inner = ir.synthetic_struct("Item", vec![IrField { name: id!(value), ty: TY_U32 }]);
    let array = ir.ty(IrTy::Array(inner, 3));
    let block = ir.synthetic_struct("Block", vec![IrField { name: id!(items), ty: array }]);
    let g = ir.global(IrGlobalKind::Io(IrIo::UniformBuffer), id!(params), block);
    ir.globals[g as usize].binding = Some(6);
    for id in [vertex, fragment] {
        let f = &mut ir.functions[id as usize];
        let uniform = f.expr(ExprKind::Global(g), block);
        let field = f.expr(ExprKind::Field(uniform, 0), array);
        f.body.insert(0, Stmt::Expr(field));
    }
    let unreachable = ir.functions.len() as FuncId;
    ir.functions.push(IrFunction::new("unused".into(), TY_VOID));
    ir.functions[vertex as usize].expr(ExprKind::Call(unreachable, vec![]), TY_VOID);
    let mut split = merge_draw_ir(&ir, vertex, &ir, fragment).unwrap();
    assert_eq!(split.ir.functions.len(), 2);
    assert_eq!(split.ir.structs.len(), ir.structs.len());
    let a = split.vs_globals[g as usize];
    let b = split.fs_globals[g as usize];
    assert_ne!(a, b);
    assert_eq!(split.ir.globals[a as usize].ty, split.ir.globals[b as usize].ty);
    for idx in [a, b] {
        let copy = &split.ir.globals[idx as usize];
        assert_eq!((copy.kind, copy.name, copy.binding), (ir.globals[g as usize].kind, id!(params), Some(6)));
    }
    let attrs = layout(Case::Textured);
    let info = build_sass_entries_from_ir(&mut split.ir, split.vertex, split.fragment, &attrs).unwrap();
    assert_eq!(info.uniforms, [
        SassUniform { io: a as usize, global: a, words: 3, offset: 0 },
        SassUniform { io: b as usize, global: b, words: 3, offset: 12 },
    ]);
    assert_eq!((info.textures[0].sampler, info.textures[0].offset), (Some(1), 24));
    assert_eq!(info.tex_sizes, [(0, 28)]);
    assert_eq!(info.cbuf0_bytes, 36);
    let direct = build_sass_entries_from_ir(&mut ir, vertex, fragment, &attrs).unwrap();
    assert_eq!(direct.uniforms, [SassUniform { io: g as usize, global: g, words: 3, offset: 0 }]);
    assert_eq!(direct.textures[0].offset, 12);
}

#[test]
fn push_block_and_uniform_have_distinct_reflection_maps() {
    let mut b = SpvBuilder::new();
    let f = b.type_f32();
    let v4 = b.type_vector(f, 4);
    let pos = var(&mut b, SC_OUTPUT, v4, DECO_BUILT_IN, BUILTIN_POSITION);
    let color = var(&mut b, SC_OUTPUT, v4, DECO_LOCATION, 7);
    let block = b.intern_type(OP_TYPE_STRUCT, &[v4]);
    b.decorate(block, DECO_BLOCK, &[]);
    b.member_decorate(block, 0, DECO_OFFSET, &[0]);
    let ptr = b.type_pointer(SC_PUSH_CONSTANT, block);
    let push = b.global_variable(ptr, SC_PUSH_CONSTANT, 0);
    let field = b.type_pointer(SC_PUSH_CONSTANT, v4);
    let zero = b.const_u32(0);
    start(&mut b, EXEC_MODEL_VERTEX, &[pos, color]);
    let addr = result(&mut b, OP_ACCESS_CHAIN, field, &[push, zero]);
    let value = result(&mut b, OP_LOAD, v4, &[addr]);
    spv_inst(&mut b.functions, OP_STORE, &[pos, value]);
    spv_inst(&mut b.functions, OP_STORE, &[color, value]);
    let vs = finish(b);
    let fs = fragment(Case::Tint);
    let mut pair = merge_draw_ir(&vs.ir, vs.entries[0].func, &fs.ir, fs.entries[0].func).unwrap();
    let (push, bytes) = vs.reflection.push_constant.unwrap();
    let uniform = fs.reflection.resources[0].global;
    assert_eq!((push, bytes), (uniform, 16));
    let a = pair.vs_globals[push as usize];
    let b = pair.fs_globals[uniform as usize];
    assert_ne!(a, b);
    let info = build_sass_entries_from_ir(&mut pair.ir, pair.vertex, pair.fragment, &DrawVertexLayout::default()).unwrap();
    assert_eq!(info.uniforms, [
        SassUniform { io: a as usize, global: a, words: 4, offset: 0 },
        SassUniform { io: b as usize, global: b, words: 4, offset: 16 },
    ]);
    assert_eq!(info.cbuf0_bytes, 32);
}
