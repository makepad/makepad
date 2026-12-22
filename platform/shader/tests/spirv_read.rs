//! Binary fixtures come from the in-tree emitter or SpvBuilder alone.
use makepad_shader;
use makepad_shader::makepad_live_id::{id, LiveId};
use makepad_shader::shader_ir::*;
use makepad_shader::shader_ir_compute::{compute_target_layout, ComputeSlotKind, ComputeTarget};
use makepad_shader::shader_ir_spirv::{fullscreen_blit_spirv, ir_to_spirv};
use makepad_shader::spirv::*;
use makepad_shader::spirv_read::*;

#[path = "common/spirv_roundtrip.rs"]
mod oracle;
use oracle::{instructions, roundtrip, roundtrip_words};

fn entry(name: &str, stage: IrStage) -> IrFunction {
    let mut f = IrFunction::new(name.into(), TY_VOID);
    f.entry = Some(IrEntry { stage, inputs: vec![], outputs: vec![] });
    f
}

fn io(name: &str, ty: TyId, binding: IrIoBinding) -> IrEntryIo {
    IrEntryIo { name: name.into(), ty, binding }
}

#[test]
fn passthrough_draw_and_fullscreen_blit() {
    let mut m = IrModule::new();
    let v4 = m.vec_ty(4, IrScalar::F32);
    let mut v = entry("vertex_main", IrStage::Vertex);
    let input = v.expr(ExprKind::EntryIn(0), v4);
    let pos = v.expr(ExprKind::EntryOut(0), v4);
    let io_v = v.entry.as_mut().unwrap();
    io_v.inputs.push(io("geometry", v4, IrIoBinding::Location(0)));
    io_v.outputs.push(io("position", v4, IrIoBinding::Builtin(IrBuiltinIo::Position)));
    v.body.extend([Stmt::Assign(pos, input), Stmt::Return(NO_EXPR)]);
    let mut f = entry("fragment_main", IrStage::Fragment);
    f.entry.as_mut().unwrap().outputs.push(io("color", v4, IrIoBinding::Location(0)));
    let one = f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
    let color = f.expr(ExprKind::Construct(vec![one; 4]), v4);
    let out = f.expr(ExprKind::EntryOut(0), v4);
    f.body.extend([Stmt::Assign(out, color), Stmt::Return(NO_EXPR)]);
    m.functions.extend([v, f]);
    for e in 0..2 {
        let r = roundtrip(&m, e, false, 0);
        assert_eq!(r.entries[0].name, m.functions[e as usize].name);
        assert_ne!(r.ir.functions[r.entries[0].func as usize].name, r.entries[0].name);
    }
    let (vs, fs) = fullscreen_blit_spirv();
    let v = roundtrip_words(&vs, false, 0);
    let f = roundtrip_words(&fs, false, 0);
    assert_eq!(v.entries[0].stage, IrStage::Vertex);
    assert_eq!(f.entries[0].stage, IrStage::Fragment);
    assert_eq!(f.reflection.resources.len(), 2);
}

#[test]
fn draw_depth_binding_follows_live_depth_clip() {
    use makepad_shader::shader_ids::ShaderTypeId;
    use makepad_shader::shader_ir_draw::{draw_pick_spirv_result, draw_spirv};
    use makepad_shader::shader_output::{ShaderIo, ShaderIoKind, ShaderOutput};
    use makepad_shader::shader_schema::{ShaderTypeData, ShaderTypeKind, ShaderVec};
    use makepad_shader::shader_types::ShaderTypes;

    struct Types(ShaderTypeData);
    impl ShaderTypes for Types {
        fn type_data(&self, ty: ShaderTypeId) -> &ShaderTypeData {
            assert_eq!(ty, ShaderTypeId(1));
            &self.0
        }
    }
    let types = Types(ShaderTypeData::new(None, ShaderTypeKind::Vec(ShaderVec::Vec4f)));
    let mut out = ShaderOutput::default();
    for (kind, name) in [(ShaderIoKind::DynInstance, id!(tint)), (ShaderIoKind::FragmentOutput(0), id!(color))] {
        out.io.push(ShaderIo { kind, name, ty: ShaderTypeId(1), buffer_index: None, instance_lane: None });
    }
    let mat = out.ir.ty(IrTy::Mat(4, 4));
    let pass = out.ir.synthetic_struct("DrawPass", vec![
        IrField { name: id!(depth_projection), ty: mat }, IrField { name: id!(depth_view), ty: mat },
    ]);
    let pass = out.ir.global(IrGlobalKind::Io(IrIo::UniformBuffer), id!(draw_pass), pass);
    out.ir.globals[pass as usize].binding = Some(0);
    let v4 = out.ir.vec_ty(4, IrScalar::F32);
    let tint = out.ir.global(IrGlobalKind::Io(IrIo::DynInstance), id!(tint), v4);
    let color = out.ir.global(IrGlobalKind::Io(IrIo::FragmentOutput(0)), id!(color), v4);
    let mut f = IrFunction::new("io_fragment".into(), TY_VOID);
    let value = f.expr(ExprKind::Global(tint), v4);
    let one = f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
    let world = f.expr(ExprKind::Construct(vec![one; 4]), v4);
    let clipped = f.expr(ExprKind::DepthClip(world, value, one), v4);
    let dst = f.expr(ExprKind::Global(color), v4);
    out.ir.functions.push(f);
    for live in [false, true] {
        out.ir.functions[0].body = vec![Stmt::Assign(dst, if live { clipped } else { value }), Stmt::Return(NO_EXPR)];
        let [window, xr] = draw_spirv(&out, &types).unwrap();
        let pick = draw_pick_spirv_result(&out, &types);
        let pick = pick.source(0).unwrap();
        assert_eq!(pick.info.pick_binding, Some(5));
        for (stage, arrayed) in [(&window, false), (&xr, true), (pick, false)] {
            assert_eq!(stage.info.instance_binding, Some(4));
            assert_eq!(stage.info.xr_depth_binding(), if live { 3 } else { u32::MAX });
            let mut images = instructions(stage.fragment()).filter(|(op, _)| *op == OP_TYPE_IMAGE);
            assert_eq!(images.next().map(|(_, a)| (a[3], a[4])), live.then_some((1, u32::from(arrayed))));
            assert!(images.next().is_none());
            assert_eq!(instructions(stage.fragment()).any(|(op, args)| op == OP_DECORATE && args[1..] == [DECO_BINDING, 3]), live);
        }
    }
}

#[test]
fn interface_normalizes_ids_but_preserves_nested_layout() {
    let make = |shift, count, offset, binding| {
        let mut b = SpvBuilder::new();
        if shift { b.const_bool(true); }
        let ty = b.type_u32();
        let array = b.type_array(ty, count, 4);
        let inner = b.intern_type(OP_TYPE_STRUCT, &[ty, array]);
        b.member_decorate(inner, 0, DECO_OFFSET, &[0]);
        b.member_decorate(inner, 1, DECO_OFFSET, &[offset]);
        let block = b.intern_type(OP_TYPE_STRUCT, &[inner]);
        b.decorate(block, DECO_BLOCK, &[]);
        b.member_decorate(block, 0, DECO_OFFSET, &[0]);
        let ptr = b.type_pointer(SC_STORAGE_BUFFER, block);
        let var = b.global_variable(ptr, SC_STORAGE_BUFFER, 0);
        b.decorate(var, DECO_DESCRIPTOR_SET, &[0]);
        b.decorate(var, DECO_BINDING, &[binding]);
        begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
        oracle::interface(&finish(b))
    };
    let expected = make(false, 2, 4, 0);
    assert_eq!(expected, make(true, 2, 4, 0));
    assert_ne!(expected, make(false, 3, 4, 0));
    assert_ne!(expected, make(false, 2, 16, 0));
    assert_ne!(expected, make(false, 2, 4, 3));
}

fn save(f: &mut IrFunction, value: ExprId) {
    let local = f.local(id!(result), 0, f.ty_of(value), true, LocalKind::User);
    f.body.push(Stmt::Local(local, value));
}

fn live(f: &IrFunction) -> impl Iterator<Item = &ExprKind> {
    let used = live_exprs(f);
    f.exprs.iter().zip(used).filter_map(|(e, used)| used.then_some(&e.kind))
}

#[test]
fn invert_guarded_integer_div_and_rem() {
    for (ty, a, b) in [
        (TY_I32, IrLit::I32(-8), IrLit::I32(3)),
        (TY_U32, IrLit::U32(8), IrLit::U32(3)),
    ] {
        for lanes in [1, 2] {
            for op in [BinOp::Div, BinOp::Rem] {
                let mut m = IrModule::new();
                let mut f = entry("main", IrStage::Compute);
                let out = m.vec_ty(lanes, m.scalar_of(ty).unwrap());
                let [l, r] = [a, b].map(|lit| {
                    let x = f.expr(ExprKind::Lit(lit), ty);
                    if lanes == 1 { x } else { f.expr(ExprKind::Construct(vec![x]), out) }
                });
                let result = f.expr(ExprKind::Binary(op, l, r), out);
                save(&mut f, result);
                m.functions.push(f);
                let s = ir_to_spirv(&m, 0, false).unwrap();
                let count = |code| instructions(&s).filter(|(o, _)| *o == code).count();
                assert_eq!(count(OP_SELECT), 1);
                assert_eq!(count(OP_I_EQUAL), if ty == TY_I32 { 3 } else { 1 });
                if ty == TY_I32 {
                    assert_eq!(count(OP_LOGICAL_AND), 1);
                    assert_eq!(count(OP_LOGICAL_OR), 1);
                    assert_eq!(count(OP_S_DIV), 1);
                    assert_eq!(count(OP_I_MUL), usize::from(op == BinOp::Rem));
                    assert_eq!(count(OP_I_SUB), usize::from(op == BinOp::Rem));
                } else {
                    assert_eq!(count(if op == BinOp::Div { OP_U_DIV } else { OP_U_MOD }), 1);
                }
                let r = roundtrip_words(&s, false, 0);
                let f = &r.ir.functions[0];
                assert_eq!(live(f).filter(|k| matches!(k, ExprKind::Binary(o, ..) if *o == op)).count(), 1);
                assert!(!live(f).any(|k| matches!(k, ExprKind::Select(..) | ExprKind::Binary(BinOp::Mul, ..))));
            }
        }
    }
}

#[test]
fn invert_only_exact_conversion_clamps() {
    for scalar in [IrScalar::U8, IrScalar::I8, IrScalar::U16, IrScalar::I16,
        IrScalar::U32, IrScalar::I32, IrScalar::U64, IrScalar::I64] {
        let mut m = IrModule::new();
        let mut f = entry("main", IrStage::Compute);
        let x = f.expr(ExprKind::Lit(IrLit::F32(2.5)), TY_F32);
        let zero = f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
        let one = f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
        let clamped = f.expr(ExprKind::Builtin(Builtin::Clamp, vec![x, zero, one]), TY_F32);
        let a = f.expr(ExprKind::Convert(clamped), scalar.ty_id());
        save(&mut f, a);
        let v = f.expr(ExprKind::Construct(vec![x]), m.vec_ty(2, IrScalar::F32));
        let b = f.expr(ExprKind::Convert(v), m.vec_ty(2, scalar));
        save(&mut f, b);
        m.functions.push(f);
        let s = ir_to_spirv(&m, 0, false).unwrap();
        let conv = if scalar.is_signed() { OP_CONVERT_F_TO_S } else { OP_CONVERT_F_TO_U };
        assert_eq!(instructions(&s).filter(|(op, _)| *op == conv).count(), 2);
        assert_eq!(instructions(&s).filter(|(op, a)| *op == OP_EXT_INST && a[3] == GL_F_CLAMP).count(), 3);
        let r = roundtrip_words(&s, false, 0);
        let f = &r.ir.functions[0];
        assert_eq!(live(f).filter(|k| matches!(k, ExprKind::Convert(_))).count(), 2, "{scalar:?}");
        assert_eq!(live(f).filter(|k| matches!(k, ExprKind::Builtin(Builtin::Clamp, _))).count(), 1,
            "only the explicit [0,1] clamp should survive for {scalar:?}");
    }
}

#[test]
fn invert_clz_and_expand_bare_find_msb() {
    let mut m = IrModule::new();
    let mut f = entry("main", IrStage::Compute);
    let x = f.expr(ExprKind::Lit(IrLit::U32(0x40)), TY_U32);
    let value = f.expr(ExprKind::Builtin(Builtin::Clz, vec![x]), TY_U32);
    save(&mut f, value);
    m.functions.push(f);
    let s = ir_to_spirv(&m, 0, false).unwrap();
    let top = instructions(&s).find(|(op, a)| *op == OP_EXT_INST && a[3] == GL_FIND_U_MSB).unwrap().1[1];
    let bits = instructions(&s).find(|(op, a)| *op == OP_CONSTANT && a[2] == 31).unwrap().1[1];
    assert!(instructions(&s).any(|(op, a)| op == OP_I_SUB && a[2..] == [bits, top]));
    let r = roundtrip_words(&s, false, 0);
    let f = &r.ir.functions[0];
    assert!(live(f).any(|k| matches!(k, ExprKind::Builtin(Builtin::Clz, _))));
    assert!(!live(f).any(|k| matches!(k, ExprKind::Binary(BinOp::Sub, ..))));

    let mut b = SpvBuilder::new();
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    let ty = b.type_u32();
    let x = b.const_u32(64);
    let msb = ext(&mut b, ty, GL_FIND_U_MSB, &[x]);
    store_private(&mut b, ty, msb);
    let r = roundtrip_words(&finish(b), false, 0);
    let f = &r.ir.functions[0];
    assert!(live(f).any(|k| matches!(k, ExprKind::Builtin(Builtin::Clz, _))));
    assert!(live(f).any(|k| matches!(k, ExprKind::Binary(BinOp::Sub, ..))));
}

#[path = "common/short_circuit.rs"]
mod short_circuit;

#[test]
fn short_circuit_family() {
    for op in [BinOp::LogicOr, BinOp::LogicAnd] {
        for (read, nested) in [(false, false), (true, false), (true, true)] {
            let m = short_circuit::module(op, read, nested);
            let r = roundtrip(&m, 1, false, 0);
            let phis = r.ir.functions.iter().flat_map(|f| &f.locals).filter(|l| l.kind == LocalKind::Phi).count();
            assert_eq!(phis, if read { 1 + usize::from(nested) } else { 0 });
        }
        for case in ["a > b", "dot", "float division", "odd", "integer division"] {
            roundtrip(&short_circuit::with_rhs(op, case), 1, false, 0);
        }
    }
}

#[test]
fn storage_capabilities_follow_declared_resources() {
    let mut m = IrModule::new();
    let buffer = m.ty(IrTy::Array(TY_U8, 0));
    let array = m.ty(IrTy::Array(TY_U16, 4));
    m.global(IrGlobalKind::Io(IrIo::Storage(false)), id!(buffer), buffer);
    let param = m.global(IrGlobalKind::Io(IrIo::Uniform), id!(param), TY_U32);
    let shared = m.global(IrGlobalKind::Io(IrIo::Workgroup), id!(shared), array);
    for (params, workgroup) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut f = entry("main", IrStage::Compute);
        if params {
            // Using even a single parameter declares the full block. Its
            // device pointer must stay at the same offset for every entry.
            let x = f.expr(ExprKind::Global(param), TY_U32);
            save(&mut f, x);
        }
        if workgroup {
            let a = f.expr(ExprKind::Global(shared), array);
            let zero = f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
            let x = f.expr(ExprKind::Index(a, zero), TY_U16);
            save(&mut f, x);
        }
        let e = m.functions.len() as FuncId;
        m.functions.push(f);
        let words = ir_to_spirv(&m, e, false).unwrap();
        let addressing = instructions(&words).find(|(op, _)| *op == OP_MEMORY_MODEL).unwrap().1[0];
        assert_eq!(addressing, if params { ADDRESSING_PHYSICAL_STORAGE_BUFFER_64 } else { ADDRESSING_LOGICAL });
        for (cap, extension, used) in [
            (CAP_PHYSICAL_STORAGE_BUFFER_ADDRESSES, "SPV_KHR_physical_storage_buffer", params),
            (CAP_STORAGE_BUFFER_8BIT_ACCESS, "SPV_KHR_8bit_storage", params),
            (CAP_STORAGE_BUFFER_16BIT_ACCESS, "SPV_KHR_16bit_storage", workgroup),
        ] {
            let mut name = Vec::new();
            spv_string(&mut name, extension);
            assert_eq!(instructions(&words).any(|(op, a)| op == OP_CAPABILITY && a == [cap]), used);
            assert_eq!(instructions(&words).any(|(op, a)| op == OP_EXTENSION && a == name.as_slice()), used);
        }
        roundtrip_words(&words, false, 0);
    }
}

#[test]
fn nested_calls_preserve_helper_order_when_materialized() {
    let mut m = IrModule::new();
    let mut f = entry("main", IrStage::Fragment);
    let value = f.expr(ExprKind::Call(1, vec![]), TY_F32);
    let outer = f.expr(ExprKind::Call(2, vec![value]), TY_F32);
    save(&mut f, outer);
    let mut inner = IrFunction::new("inner".into(), TY_F32);
    let x = inner.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
    inner.body.push(Stmt::Return(x));
    let mut outer = IrFunction::new("outer".into(), TY_F32);
    outer.params.push(IrParam { name: id!(x), shadow: 0, ty: TY_F32, inout: false });
    let x = outer.expr(ExprKind::Param(0), TY_F32);
    outer.body.push(Stmt::Return(x));
    m.functions.extend([f, inner, outer]);
    let r = roundtrip(&m, 0, false, 0);
    let f = &r.ir.functions[0];
    let calls: Vec<_> = live(f).filter_map(|k| match k {
        ExprKind::Call(_, args) => Some(args.len()),
        _ => None,
    }).collect();
    assert_eq!(calls, [0, 1]);
}

#[test]
fn counted_loop_and_inout_call() {
    let mut m = IrModule::new();
    let mut f = entry("main", IrStage::Compute);
    let zero = f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
    let end = f.expr(ExprKind::Lit(IrLit::U32(12)), TY_U32);
    let sum = f.local(id!(sum), 0, TY_U32, true, LocalKind::User);
    let place = f.expr(ExprKind::Local(sum), TY_U32);
    let addr = f.expr(ExprKind::AddrOf(place), TY_U32);
    let var = f.local(id!(i), 0, TY_U32, true, LocalKind::User);
    let i = f.expr(ExprKind::Local(var), TY_U32);
    let call = f.expr(ExprKind::Call(1, vec![addr, i]), TY_VOID);
    f.body.push(Stmt::Local(sum, zero));
    f.body.push(Stmt::For(var, zero, end, vec![Stmt::Expr(call)]));
    let mut add = IrFunction::new("add".into(), TY_VOID);
    add.params.push(IrParam { name: id!(sum), shadow: 0, ty: TY_U32, inout: true });
    add.params.push(IrParam { name: id!(x), shadow: 0, ty: TY_U32, inout: false });
    let ptr = add.expr(ExprKind::Param(0), TY_U32);
    let dst = add.expr(ExprKind::Deref(ptr), TY_U32);
    let x = add.expr(ExprKind::Param(1), TY_U32);
    add.body.push(Stmt::CompoundAssign(dst, BinOp::Add, x));
    m.functions.extend([f, add]);
    let r = roundtrip(&m, 0, false, 0);
    assert!(r.ir.functions[0].body.iter().any(|stmt| matches!(stmt, Stmt::For(..))));
    assert!(r.ir.functions[1].params[0].inout);
    assert!(live(&r.ir.functions[0]).any(|k| matches!(k, ExprKind::AddrOf(_))));
}

fn begin(b: &mut SpvBuilder, stage: u32, interface: &[u32]) -> (u32, u32) {
    let void = b.type_void();
    let signature = b.type_function(void, &[]);
    let main = b.id();
    let label = b.id();
    b.entry_point(stage, main, "guest", interface);
    match stage {
        EXEC_MODEL_FRAGMENT => b.execution_mode(main, EXEC_MODE_ORIGIN_UPPER_LEFT),
        EXEC_MODEL_GL_COMPUTE => b.execution_mode_args(main, EXEC_MODE_LOCAL_SIZE, &[1, 1, 1]),
        _ => {}
    }
    spv_inst(&mut b.functions, OP_FUNCTION, &[void, main, 0, signature]);
    spv_inst(&mut b.functions, OP_LABEL, &[label]);
    (main, label)
}

fn result(b: &mut SpvBuilder, op: u32, ty: u32, args: &[u32]) -> u32 {
    let id = b.id();
    let mut operands = vec![ty, id];
    operands.extend_from_slice(args);
    spv_inst(&mut b.functions, op, &operands);
    id
}

fn ext(b: &mut SpvBuilder, ty: u32, instruction: u32, args: &[u32]) -> u32 {
    let mut operands = vec![b.glsl_ext, instruction];
    operands.extend_from_slice(args);
    result(b, OP_EXT_INST, ty, &operands)
}

fn store_private(b: &mut SpvBuilder, ty: u32, value: u32) -> u32 {
    let ptr = b.type_pointer(SC_PRIVATE, ty);
    let zero = b.const_null(ty);
    let var = b.global_variable(ptr, SC_PRIVATE, zero);
    spv_inst(&mut b.functions, OP_STORE, &[var, value]);
    var
}

fn finish(mut b: SpvBuilder) -> Vec<u32> {
    spv_inst(&mut b.functions, OP_RETURN, &[]);
    spv_inst(&mut b.functions, OP_FUNCTION_END, &[]);
    b.finish()
}

fn guest(words: &[u32]) -> SpirvModule {
    let r = spirv_to_ir(words).unwrap();
    ir_check(&r.ir).unwrap();
    r
}

#[test]
fn headers_debug_names_and_specialization_defaults() {
    let mut b = SpvBuilder::new();
    b.extension("SPV_TEST_unknown");
    let (main, _) = begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    let file = b.id();
    let mut debug = vec![file];
    spv_string(&mut debug, "example.glsl");
    spv_inst(&mut b.annotations, OP_STRING, &debug);
    spv_inst(&mut b.annotations, OP_SOURCE, &[2, 450, file]);
    for op in [OP_SOURCE_EXTENSION, OP_MODULE_PROCESSED] {
        let mut text = vec![];
        spv_string(&mut text, "ignored");
        spv_inst(&mut b.annotations, op, &text);
    }
    let ty = b.type_u32();
    let structure = b.intern_type(OP_TYPE_STRUCT, &[ty]);
    for (op, mut text) in [(OP_NAME, vec![main]), (OP_MEMBER_NAME, vec![structure, 0])] {
        spv_string(&mut text, "depth_clip); discard; /*");
        spv_inst(&mut b.annotations, op, &text);
    }
    let size = b.intern_const(OP_SPEC_CONSTANT, ty, &[4]);
    b.decorate(size, DECO_SPEC_ID, &[39]);
    let one = b.const_u32(1);
    let sum = b.intern_const(OP_SPEC_CONSTANT_OP, ty, &[OP_I_ADD, size, size]);
    let v3 = b.type_vector(ty, 3);
    let dims = b.intern_const(OP_SPEC_CONSTANT_COMPOSITE, v3, &[sum, size, one]);
    let boolean = b.type_bool();
    let yes = b.intern_const(OP_SPEC_CONSTANT_TRUE, boolean, &[]);
    let no = b.intern_const(OP_SPEC_CONSTANT_FALSE, boolean, &[]);
    spv_inst(&mut b.functions, OP_LINE, &[file, 1, 1]);
    result(&mut b, OP_LOGICAL_OR, boolean, &[yes, no]);
    spv_inst(&mut b.functions, OP_NO_LINE, &[]);
    b.execution_modes.clear();
    spv_inst(&mut b.execution_modes, OP_EXECUTION_MODE_ID, &[main, EXEC_MODE_LOCAL_SIZE_ID, sum, size, one]);
    spv_inst(&mut b.functions, OP_RETURN, &[]);
    spv_inst(&mut b.functions, OP_FUNCTION_END, &[]);
    let mut words = b.finish();
    words[1] = 0x10600;
    let r = guest(&words);
    assert_eq!(r.ir.workgroup, [8, 4, 1]);
    assert_eq!(r.reflection.spec_ids, [39]);
    assert_eq!(spirv_to_ir_with(&words, &[(39, 3)]).unwrap().ir.workgroup, [6, 3, 1]);
    assert!(spirv_to_ir_with(&words, &[(39, 0)]).is_err());
    assert!(!format!("{:?}", r.ir).contains("discard;"));
    assert_eq!(r.ir.functions[0].name, "f0");

    b.execution_modes.clear();
    b.decorate(dims, DECO_BUILT_IN, &[BUILTIN_WORKGROUP_SIZE]);
    let r = guest(&b.finish());
    assert_eq!(r.ir.workgroup, [8, 4, 1]);
    assert_eq!(spirv_to_ir_with(&b.finish(), &[(39, 5)]).unwrap().ir.workgroup, [10, 5, 1]);

    let mut b = SpvBuilder::new();
    begin(&mut b, EXEC_MODEL_VERTEX, &[]);
    let mut s = finish(b);
    for minor in 0..=6 {
        s[1] = 0x10000 | minor << 8;
        assert_eq!(guest(&s).reflection.version, s[1]);
    }
}

#[test]
fn per_vertex_members_interpolation_and_ignored_decorations() {
    let mut b = SpvBuilder::new();
    let ty = b.type_f32();
    let v4 = b.type_vector(ty, 4);
    let distances = b.type_array_unlaid(ty, 1);
    let block = b.intern_type(OP_TYPE_STRUCT, &[v4, distances, distances]);
    b.decorate(block, DECO_BLOCK, &[]);
    for (i, builtin) in [BUILTIN_POSITION, BUILTIN_CLIP_DISTANCE, BUILTIN_CULL_DISTANCE].into_iter().enumerate() {
        b.member_decorate(block, i as u32, DECO_BUILT_IN, &[builtin]);
    }
    let ptr = b.type_pointer(SC_OUTPUT, block);
    let var = b.global_variable(ptr, SC_OUTPUT, 0);
    let out = b.type_pointer(SC_OUTPUT, v4);
    let varying = b.global_variable(out, SC_OUTPUT, 0);
    b.decorate(varying, DECO_LOCATION, &[3]);
    b.decorate(varying, DECO_NOPERSPECTIVE, &[]);
    b.decorate(varying, DECO_CENTROID, &[]);
    b.decorate(varying, DECO_RELAXED_PRECISION, &[]);
    b.member_decorate(block, 0, DECO_INVARIANT, &[]);
    let zero = b.const_u32(0);
    let null = b.const_null(v4);
    begin(&mut b, EXEC_MODEL_VERTEX, &[var, varying]);
    let position = result(&mut b, OP_IN_BOUNDS_ACCESS_CHAIN, out, &[var, zero]);
    spv_inst(&mut b.functions, OP_STORE, &[position, null]);
    spv_inst(&mut b.functions, OP_STORE, &[varying, null]);
    let r = guest(&finish(b));
    let io = &r.ir.functions[0].entry.as_ref().unwrap().outputs;
    assert_eq!(io.len(), 2);
    assert_eq!(io[0].binding, IrIoBinding::Builtin(IrBuiltinIo::Position));
    assert_eq!(r.ir.io_interp(&io[1]), IrInterp::Linear);
    assert!(r.reflection.notes.iter().any(|n| n.target == varying && n.decoration == DECO_CENTROID));
}

#[test]
fn combined_samplers_and_image_operands() {
    for (op, operands, expected) in [
        (OP_IMAGE_SAMPLE_IMPLICIT_LOD, IMAGE_OPERAND_BIAS, SampleKind::Bias),
        (OP_IMAGE_SAMPLE_EXPLICIT_LOD, IMAGE_OPERAND_GRAD, SampleKind::Grad),
        (OP_IMAGE_SAMPLE_PROJ_IMPLICIT_LOD, 0, SampleKind::Implicit),
        (OP_IMAGE_SAMPLE_PROJ_EXPLICIT_LOD, IMAGE_OPERAND_LOD, SampleKind::Lod),
        (OP_IMAGE_SAMPLE_DREF_IMPLICIT_LOD, 0, SampleKind::CompareLevel0),
        (OP_IMAGE_SAMPLE_PROJ_DREF_IMPLICIT_LOD, 0, SampleKind::CompareLevel0),
        (OP_IMAGE_SAMPLE_PROJ_DREF_EXPLICIT_LOD, IMAGE_OPERAND_LOD, SampleKind::CompareLevel0),
    ] {
        let mut b = SpvBuilder::new();
        let depth = expected == SampleKind::CompareLevel0;
        let ty = b.type_f32();
        let image = b.type_image(ty, DIM_2D, depth, false);
        let sampled = b.type_sampled_image(image);
        let ptr = b.type_pointer(SC_UNIFORM_CONSTANT, sampled);
        let tex = b.global_variable(ptr, SC_UNIFORM_CONSTANT, 0);
        b.decorate(tex, DECO_DESCRIPTOR_SET, &[2]);
        b.decorate(tex, DECO_BINDING, &[7]);
        let v2 = b.type_vector(ty, 2);
        let v3 = b.type_vector(ty, 3);
        let v4 = b.type_vector(ty, 4);
        let z = b.const_f32(0.0);
        let one = b.const_f32(1.0);
        let uv = b.const_composite(v2, &[z, z]);
        let proj = b.const_composite(v3, &[z, z, one]);
        let out = if depth { ty } else { v4 };
        let dst = b.type_pointer(SC_OUTPUT, out);
        let var = b.global_variable(dst, SC_OUTPUT, 0);
        b.decorate(var, DECO_LOCATION, &[0]);
        begin(&mut b, EXEC_MODEL_FRAGMENT, &[tex, var]);
        let handle = result(&mut b, OP_LOAD, sampled, &[tex]);
        let mut args = vec![handle, if op >= OP_IMAGE_SAMPLE_PROJ_IMPLICIT_LOD { proj } else { uv }];
        if depth { args.push(z); }
        match operands {
            IMAGE_OPERAND_GRAD => args.extend([operands, uv, uv]),
            IMAGE_OPERAND_BIAS | IMAGE_OPERAND_LOD => args.extend([operands, z]),
            _ => {}
        }
        let color = result(&mut b, op, out, &args);
        spv_inst(&mut b.functions, OP_STORE, &[var, color]);
        let mut s = finish(b);
        s[1] = 0x10400;
        let r = guest(&s);
        let bindings: Vec<_> = r.reflection.resources.iter()
            .map(|v| r.ir.globals[v.global as usize].binding).collect();
        assert_eq!(bindings, [Some(7), Some(0)]);
        let exported = oracle::reemit(&r, false, 0);
        let again = roundtrip_words(&exported, false, 0);
        assert!(again.reflection.resources.iter().all(|v| v.combined && (v.set, v.binding) == (2, 7)));
        assert_eq!(again.reflection.resources.len(), 2);
        assert_eq!(r.reflection.resources.len(), 2);
        assert!(r.reflection.resources.iter().all(|v| v.combined && (v.set, v.binding) == (2, 7)));
        assert!(r.ir.globals.iter().any(|g| matches!(r.ir.get(g.ty), IrTy::Sampler(c) if *c == depth)));
        assert!(live(&r.ir.functions[0]).any(|k| matches!(k, ExprKind::Sample(s) if s.kind == expected)));
    }
}

#[test]
fn padded_offsets_and_member_indices() {
    let mut b = SpvBuilder::new();
    let t = b.type_f32();
    let block = b.intern_type(OP_TYPE_STRUCT, &[t, t]);
    b.decorate(block, DECO_BLOCK, &[]);
    b.member_decorate(block, 0, DECO_OFFSET, &[0]);
    b.member_decorate(block, 1, DECO_OFFSET, &[16]);
    let p = b.type_pointer(SC_UNIFORM, block);
    let var = b.global_variable(p, SC_UNIFORM, 0);
    b.decorate(var, DECO_DESCRIPTOR_SET, &[4]);
    b.decorate(var, DECO_BINDING, &[9]);
    let member = b.const_u32(1);
    let p = b.type_pointer(SC_UNIFORM, t);
    begin(&mut b, EXEC_MODEL_VERTEX, &[]);
    let ptr = result(&mut b, OP_ACCESS_CHAIN, p, &[var, member]);
    let value = result(&mut b, OP_LOAD, t, &[ptr]);
    store_private(&mut b, t, value);
    let r = guest(&finish(b));
    let ubo = &r.reflection.resources[0];
    assert_eq!((ubo.storage_class, ubo.set, ubo.binding), (SC_UNIFORM, 4, 9));
    let IrTy::Struct(s) = r.ir.get(r.ir.globals[ubo.global as usize].ty) else { panic!("UBO") };
    let offsets = ir_struct_offsets(&r.ir, *s);
    assert!(offsets.len() > 2);
    assert_eq!(offsets.last(), Some(&16));
    let field = offsets.len() as u32 - 1;
    assert!(live(&r.ir.functions[0]).any(|k| matches!(k, ExprKind::Field(_, i) if *i == field)));
}

#[test]
fn push_block_layout_and_stride_refusals() {
    for (deco, arg) in [(DECO_MATRIX_STRIDE, 8), (DECO_MATRIX_STRIDE, 16), (DECO_ROW_MAJOR, 0),
        (DECO_ARRAY_STRIDE, 16)] {
        let mut b = SpvBuilder::new();
        let scalar = b.type_f32();
        let v2 = b.type_vector(scalar, 2);
        let field = if deco == DECO_ARRAY_STRIDE { b.type_array(scalar, 4, arg) } else { b.type_matrix(v2, 2) };
        let block = b.intern_type(OP_TYPE_STRUCT, &[field]);
        b.decorate(block, DECO_BLOCK, &[]);
        b.member_decorate(block, 0, DECO_OFFSET, &[0]);
        if deco != DECO_ARRAY_STRIDE {
            let major = if deco == DECO_ROW_MAJOR { DECO_ROW_MAJOR } else { DECO_COL_MAJOR };
            b.member_decorate(block, 0, major, &[]);
            b.member_decorate(block, 0, DECO_MATRIX_STRIDE, &[arg.max(8)]);
        }
        let ptr = b.type_pointer(SC_PUSH_CONSTANT, block);
        let push = b.global_variable(ptr, SC_PUSH_CONSTANT, 0);
        begin(&mut b, EXEC_MODEL_VERTEX, &[]);
        let words = finish(b);
        if arg == 8 {
            let r = guest(&words);
            let (g, size) = r.reflection.push_constant.unwrap();
            assert_eq!(size, 16);
            assert_eq!(r.ir.globals[g as usize].kind, IrGlobalKind::Io(IrIo::UniformBuffer));
        } else {
            assert!(matches!(spirv_to_ir(&words), Err(SpirvReadError::Layout { global, .. }) if global == push));
        }
    }
}

fn storage_buffer(b: &mut SpvBuilder) -> (u32, u32) {
    let t = b.type_u32();
    let array = b.type_runtime_array(t, 4);
    let block = b.intern_type(OP_TYPE_STRUCT, &[array]);
    b.decorate(block, DECO_BLOCK, &[]);
    b.member_decorate(block, 0, DECO_OFFSET, &[0]);
    let ptr = b.type_pointer(SC_STORAGE_BUFFER, block);
    (block, b.global_variable(ptr, SC_STORAGE_BUFFER, 0))
}

fn compute_block(b: &mut SpvBuilder, sc: u32, fields: &[(u32, u32)]) -> (u32, u32) {
    let types: Vec<_> = fields.iter().map(|&(ty, _)| ty).collect();
    let block = b.intern_type(OP_TYPE_STRUCT, &types);
    b.decorate(block, DECO_BLOCK, &[]);
    for (k, &(_, offset)) in fields.iter().enumerate() {
        b.member_decorate(block, k as u32, DECO_OFFSET, &[offset]);
    }
    let p = b.type_pointer(sc, block);
    let var = b.global_variable(p, sc, 0);
    if sc != SC_PUSH_CONSTANT {
        b.decorate(var, DECO_DESCRIPTOR_SET, &[1]);
        b.decorate(var, DECO_BINDING, &[7]);
    }
    (block, var)
}

#[test]
fn storage_block_length_uses_the_mapped_trailing_field() {
    let make = |member| {
        let mut b = SpvBuilder::new();
        let u = b.type_u32();
        let f = b.type_f32();
        let bias = b.type_vector(f, 4);
        let data = b.type_runtime_array(f, 4);
        let (_, buf) = compute_block(&mut b, SC_STORAGE_BUFFER, &[(u, 0), (bias, 16), (data, 48)]);
        let ptr = b.type_pointer(SC_STORAGE_BUFFER, u);
        let zero = b.const_u32(0);
        begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
        let n = result(&mut b, OP_ARRAY_LENGTH, u, &[buf, member]);
        let header = result(&mut b, OP_ACCESS_CHAIN, ptr, &[buf, zero]);
        spv_inst(&mut b.functions, OP_STORE, &[header, n]);
        finish(b)
    };
    let r = guest(&make(2));
    let g = r.reflection.resources[0].global;
    let f = &r.ir.functions[0];
    let args = live(f).find_map(|e| match e {
        ExprKind::Builtin(Builtin::ArrayLength, args) => Some(args), _ => None,
    }).unwrap();
    assert_eq!(r.ir.array_length_global(f, args), Some(g));
    assert!(matches!(f.exprs[args[0] as usize].kind, ExprKind::Field(_, 3)));
    for target in [ComputeTarget::Ptx, ComputeTarget::Spirv] {
        let layout = compute_target_layout(&r.ir, target).unwrap();
        assert_eq!(layout.length_slots().collect::<Vec<_>>(), [(g, 8)]);
        assert_eq!(layout.slots[0].runtime_array_layout(&r.ir), Some((48, 4)));
        let buffer = &layout.buffers[0];
        assert_eq!((buffer.stride, buffer.alignment, buffer.writable), (4, 16, true));
    }
    for member in [0, 1, 3] {
        assert!(spirv_to_ir(&make(member)).is_err());
    }
}

#[test]
fn compute_fixed_blocks_keep_their_descriptors() {
    for sc in [SC_STORAGE_BUFFER, SC_UNIFORM] {
        let mut b = SpvBuilder::new();
        let u = b.type_u32();
        let v = b.type_vector(u, 4);
        let fields = if sc == SC_UNIFORM { vec![(u, 0)] } else { (0..9).map(|k| (v, k * 16)).collect() };
        let (_, buf) = compute_block(&mut b, sc, &fields);
        if sc == SC_STORAGE_BUFFER { b.decorate(buf, DECO_NON_WRITABLE, &[]); }
        begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
        let r = guest(&finish(b));
        assert_eq!(r.reflection.resources.len(), 1);
        let g = r.reflection.resources[0].global;
        assert!(matches!(r.ir.get(r.ir.globals[g as usize].ty), IrTy::Struct(_)));
        let layout = compute_target_layout(&r.ir, ComputeTarget::Ptx).unwrap();
        assert_eq!(layout.slots[0].runtime_array_layout(&r.ir), None);
        let binding = &layout.buffers[0];
        assert_eq!((binding.global, binding.writable), (g, false));
        assert_eq!(binding.stride, if sc == SC_UNIFORM { 4 } else { 144 });
    }
}

#[test]
fn storage_array_of_structs_uses_the_padded_item_stride() {
    let mut b = SpvBuilder::new();
    let f = b.type_f32();
    let pos = b.type_vector(f, 4);
    let u = b.type_u32();
    let item = b.intern_type(OP_TYPE_STRUCT, &[pos, u]);
    b.member_decorate(item, 0, DECO_OFFSET, &[0]);
    b.member_decorate(item, 1, DECO_OFFSET, &[16]);
    let items = b.type_runtime_array(item, 32);
    let (_, buf) = compute_block(&mut b, SC_STORAGE_BUFFER, &[(items, 0)]);
    let ptr = b.type_pointer(SC_STORAGE_BUFFER, u);
    let zero = b.const_u32(0);
    let one = b.const_u32(1);
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    let flags = result(&mut b, OP_ACCESS_CHAIN, ptr, &[buf, zero, one, one]);
    let len = result(&mut b, OP_ARRAY_LENGTH, u, &[buf, 0]);
    spv_inst(&mut b.functions, OP_STORE, &[flags, len]);
    let r = guest(&finish(b));
    for target in [ComputeTarget::Ptx, ComputeTarget::Spirv, ComputeTarget::Msl] {
        let layout = compute_target_layout(&r.ir, target).unwrap();
        assert_eq!(layout.slots[0].runtime_array_layout(&r.ir), Some((0, 32)));
        let buf = &layout.buffers[0];
        assert_eq!((buf.stride, buf.alignment, buf.lanes), (32, 16, 0));
    }
    assert!(compute_target_layout(&r.ir, ComputeTarget::Hlsl).is_err());
}

#[test]
fn compute_uniform_block_is_a_read_only_address() {
    let make = |write| {
        let mut b = SpvBuilder::new();
        let f = b.type_f32();
        let v = b.type_vector(f, 4);
        let matrix = b.type_matrix(v, 4);
        let nested = b.intern_type(OP_TYPE_STRUCT, &[f, v]);
        b.member_decorate(nested, 0, DECO_OFFSET, &[0]);
        b.member_decorate(nested, 1, DECO_OFFSET, &[16]);
        let (block, buf) = compute_block(&mut b, SC_UNIFORM, &[(nested, 0), (matrix, 48)]);
        b.member_decorate(block, 1, DECO_COL_MAJOR, &[]);
        b.member_decorate(block, 1, DECO_MATRIX_STRIDE, &[16]);
        let ptr = b.type_pointer(SC_UNIFORM, v);
        let zero = b.const_u32(0);
        let one = b.const_u32(1);
        begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
        let src = result(&mut b, OP_ACCESS_CHAIN, ptr, &[buf, zero, one]);
        let col = result(&mut b, OP_ACCESS_CHAIN, ptr, &[buf, one, zero]);
        let value = result(&mut b, OP_LOAD, v, &[src]);
        if write { spv_inst(&mut b.functions, OP_STORE, &[col, value]); }
        finish(b)
    };
    let r = guest(&make(false));
    let resource = &r.reflection.resources[0];
    assert_eq!((resource.set, resource.binding, resource.writable), (1, 7, false));
    assert_eq!(r.ir.globals[resource.global as usize].kind, IrGlobalKind::Io(IrIo::UniformBuffer));
    for target in [ComputeTarget::Ptx, ComputeTarget::Spirv] {
        let layout = compute_target_layout(&r.ir, target).unwrap();
        let slot = &layout.slots[0];
        assert_eq!((slot.kind, slot.offset, slot.size), (ComputeSlotKind::Buffer { writable: false }, 0, 8));
        assert_eq!(slot.runtime_array_layout(&r.ir), None);
        let buf = &layout.buffers[0];
        assert_eq!((buf.stride, buf.alignment, buf.writable), (112, 16, false));
    }
    for target in [ComputeTarget::Msl, ComputeTarget::Hlsl] {
        assert!(compute_target_layout(&r.ir, target).is_err());
    }
    assert!(spirv_to_ir(&make(true)).is_err());
}

#[test]
fn compute_blocks_refuse_non_natural_std140_array_strides() {
    for sc in [SC_UNIFORM, SC_STORAGE_BUFFER, SC_PUSH_CONSTANT] {
        let mut b = SpvBuilder::new();
        let f = b.type_f32();
        let array = b.type_array(f, 4, 16);
        let (_, var) = compute_block(&mut b, sc, &[(array, 0)]);
        begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
        assert!(matches!(spirv_to_ir(&finish(b)), Err(SpirvReadError::Layout { global, what })
            if global == var && what == "non-natural ArrayStride"));
    }
}

#[test]
fn descriptor_storage_and_integer_texels() {
    let mut b = SpvBuilder::new();
    let (_, buf) = storage_buffer(&mut b);
    let t = b.type_u32();
    let image = b.type_image(t, DIM_2D, false, false);
    let ptr = b.type_pointer(SC_UNIFORM_CONSTANT, image);
    let tex = b.global_variable(ptr, SC_UNIFORM_CONSTANT, 0);
    for (var, binding) in [(buf, 3), (tex, 7)] {
        b.decorate(var, DECO_DESCRIPTOR_SET, &[5]);
        b.decorate(var, DECO_BINDING, &[binding]);
    }
    b.decorate(buf, DECO_RESTRICT, &[]);
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    let r = guest(&finish(b));
    let resources = &r.reflection.resources;
    let ssbo = resources.iter().find(|r| r.binding == 3).unwrap();
    let image = resources.iter().find(|r| r.binding == 7).unwrap();
    assert_eq!((ssbo.storage_class, ssbo.set, ssbo.writable), (SC_STORAGE_BUFFER, 5, true));
    assert_eq!(r.ir.globals[ssbo.global as usize].kind, IrGlobalKind::Io(IrIo::Storage(true)));
    assert!(image.integer_texels);
    assert!(!image.combined);
}

#[test]
fn runtime_array_length_roundtrips_and_uses_one_count_per_buffer() {
    use makepad_shader::shader_ir_compute::PtxArch;
    use makepad_shader::shader_ir_ptx::ir_to_ptx;
    use makepad_shader::shader_ir_wgsl::ir_to_wgsl;

    let mut b = SpvBuilder::new();
    let (block, src) = storage_buffer(&mut b);
    let ptr = b.type_pointer(SC_STORAGE_BUFFER, block);
    let dst = b.global_variable(ptr, SC_STORAGE_BUFFER, 0);
    b.decorate(src, DECO_NON_WRITABLE, &[]);
    for (buffer, binding) in [(src, 7), (dst, 3)] {
        b.decorate(buffer, DECO_DESCRIPTOR_SET, &[2]);
        b.decorate(buffer, DECO_BINDING, &[binding]);
    }
    let t = b.type_u32();
    let ptr = b.type_pointer(SC_STORAGE_BUFFER, t);
    let zero = b.const_u32(0);
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    let a = result(&mut b, OP_ARRAY_LENGTH, t, &[src, 0]);
    let c = result(&mut b, OP_ARRAY_LENGTH, t, &[src, 0]);
    let sum = result(&mut b, OP_I_ADD, t, &[a, c]);
    let out = result(&mut b, OP_ACCESS_CHAIN, ptr, &[dst, zero, zero]);
    spv_inst(&mut b.functions, OP_STORE, &[out, sum]);
    let (r, words) = oracle::verify_words(&finish(b), false, 0);
    assert_eq!(instructions(&words).filter(|(op, _)| *op == OP_ARRAY_LENGTH).count(), 2);
    let src = r.reflection.resources.iter().find(|r| r.binding == 7).unwrap().global;
    let layout = compute_target_layout(&r.ir, ComputeTarget::Ptx).unwrap();
    assert_eq!(layout.length_slots().collect::<Vec<_>>(), [(src, 16)]);
    assert_eq!(layout.push_size, 24);
    let ptx = ir_to_ptx(&r.ir, 0, &layout, PtxArch::Sm120).unwrap();
    assert!(ptx.contains("ld.param.u32") && ptx.contains("[_mp_params+16]"));
    let wgsl = ir_to_wgsl(&r.ir, &[0], false);
    assert!(wgsl.contains("@binding(7) var<storage, read>") && wgsl.contains("@binding(3) var<storage, read_write>"));
    assert!(wgsl.contains("@compute @workgroup_size(1, 1, 1)") && wgsl.contains("arrayLength(&kernel_"));
    assert!(!wgsl.contains("unsupported"));
    // The device-address ABI has no descriptor from which to query a length.
    let address = guest(&ir_to_spirv(&r.ir, 0, false).unwrap());
    assert!(address.reflection.resources.is_empty());
    assert_eq!(address.reflection.push_members.iter().map(|p| (p.vk_offset, p.size)).collect::<Vec<_>>(),
        [(0, 8), (8, 8), (16, 4)]);
}

#[test]
fn length_slots_leave_buffer_and_uniform_offsets_intact() {
    use makepad_shader::shader_ir_compute::compute_layout;
    let mut m = IrModule::new();
    let array = m.ty(IrTy::Array(TY_U32, 0));
    let a = m.global(IrGlobalKind::Io(IrIo::Storage(false)), id!(a), array);
    let n = m.global(IrGlobalKind::Io(IrIo::Uniform), id!(n), TY_U32);
    let b = m.global(IrGlobalKind::Io(IrIo::Storage(true)), id!(b), array);
    let mut f = entry("main", IrStage::Compute);
    let before = compute_layout(&m).unwrap();
    assert_eq!(before.push_size, 24);
    assert_eq!(before.length_slots().count(), 0);
    for g in [b, a, b] {
        let arg = f.expr(ExprKind::Global(g), array);
        let len = f.expr(ExprKind::Builtin(Builtin::ArrayLength, vec![arg]), TY_U32);
        save(&mut f, len);
    }
    m.functions.push(f);
    let after = compute_layout(&m).unwrap();
    for layout in [&before, &after] {
        assert_eq!(layout.slots.iter().map(|s| (s.global, s.offset, s.size)).collect::<Vec<_>>(),
            [(a, 0, 8), (b, 8, 8), (n, 16, 4)]);
    }
    assert_eq!(after.length_slots().collect::<Vec<_>>(), [(a, 20), (b, 24)]);
    assert_eq!(after.push_size, 32);
}

#[test]
fn array_length_rejects_fixed_arrays_and_bad_ir() {
    let mut b = SpvBuilder::new();
    let t = b.type_u32();
    let array = b.type_array(t, 3, 4);
    let block = b.intern_type(OP_TYPE_STRUCT, &[array]);
    b.decorate(block, DECO_BLOCK, &[]);
    b.member_decorate(block, 0, DECO_OFFSET, &[0]);
    let ptr = b.type_pointer(SC_STORAGE_BUFFER, block);
    let fixed = b.global_variable(ptr, SC_STORAGE_BUFFER, 0);
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    result(&mut b, OP_ARRAY_LENGTH, t, &[fixed, 0]);
    assert!(matches!(spirv_to_ir(&finish(b)), Err(SpirvReadError::BadId { .. })));

    let mut m = IrModule::new();
    let mut f = entry("main", IrStage::Compute);
    let arg = f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
    let length = f.expr(ExprKind::Builtin(Builtin::ArrayLength, vec![arg]), TY_U32);
    save(&mut f, length);
    m.functions.push(f);
    assert!(ir_check(&m).is_err());
}

#[test]
fn descriptor_atomics_require_writable_storage() {
    let mut b = SpvBuilder::new();
    let (block, buf) = storage_buffer(&mut b);
    b.decorate(buf, DECO_DESCRIPTOR_SET, &[0]);
    b.decorate(buf, DECO_BINDING, &[1]);
    let t = b.type_u32();
    let ptr = b.type_pointer(SC_STORAGE_BUFFER, t);
    let zero = b.const_u32(0);
    let increment = b.const_u32(7);
    let device = b.const_u32(SCOPE_DEVICE);
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    let p = result(&mut b, OP_ACCESS_CHAIN, ptr, &[buf, zero, zero]);
    spv_inst(&mut b.functions, OP_ATOMIC_STORE, &[p, device, zero, zero]);
    result(&mut b, OP_ATOMIC_I_ADD, t, &[p, device, zero, increment]);
    spv_inst(&mut b.functions, OP_RETURN, &[]);
    spv_inst(&mut b.functions, OP_FUNCTION_END, &[]);
    let r = roundtrip_words(&b.finish(), false, 0);
    let f = &r.ir.functions[0];
    for op in [Builtin::AtomicStore, Builtin::AtomicAdd] {
        assert!(live(f).any(|k| matches!(k, ExprKind::Builtin(o, _) if *o == op)));
    }
    b.member_decorate(block, 0, DECO_NON_WRITABLE, &[]);
    assert!(matches!(spirv_to_ir(&b.finish()), Err(SpirvReadError::Unsupported { what, .. })
        if what.contains("read-only storage buffer")));
}

#[test]
fn memory_barrier_scopes_and_operands() {
    let read = |args: &[u32]| {
        let mut b = SpvBuilder::new();
        begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
        let ids: Vec<_> = args.iter().map(|&v| b.const_u32(v)).collect();
        spv_inst(&mut b.functions, OP_MEMORY_BARRIER, &ids);
        spirv_to_ir(&finish(b))
    };
    let local = SEMANTICS_ACQUIRE_RELEASE | SEMANTICS_WORKGROUP_MEMORY;
    let uniform = SEMANTICS_ACQUIRE_RELEASE | SEMANTICS_UNIFORM_MEMORY;
    for (sem, op) in [(local, Builtin::WorkgroupBarrier), (uniform, Builtin::Barrier), (local | uniform, Builtin::Barrier)] {
        let r = read(&[SCOPE_WORKGROUP, sem]).unwrap();
        assert!(live(&r.ir.functions[0]).any(|k| matches!(k, ExprKind::Builtin(o, args) if *o == op && args.is_empty())));
    }
    assert!(matches!(read(&[SCOPE_DEVICE, uniform]), Err(SpirvReadError::Unsupported { what, .. })
        if what.contains("device-scope")));
    assert!(matches!(read(&[SCOPE_WORKGROUP, 0]), Err(SpirvReadError::Unsupported { .. })));
    assert!(matches!(read(&[SCOPE_WORKGROUP]), Err(SpirvReadError::Malformed { .. })));
    assert!(matches!(read(&[SCOPE_WORKGROUP, local, local]), Err(SpirvReadError::Malformed { .. })));
}

#[test]
fn copies_insert_and_shuffle() {
    let mut b = SpvBuilder::new();
    let t = b.type_f32();
    let ty = b.type_vector(t, 4);
    let zero = b.const_null(ty);
    let one = b.const_f32(1.0);
    let undef = b.intern_const(OP_UNDEF, ty, &[]);
    let index = b.const_u32(2);
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    let ptr = b.type_pointer(SC_FUNCTION, ty);
    let dst = result(&mut b, OP_VARIABLE, ptr, &[SC_FUNCTION]);
    let copy = result(&mut b, OP_COPY_OBJECT, ty, &[zero]);
    let logical = result(&mut b, OP_COPY_LOGICAL, ty, &[undef]);
    let inserted = result(&mut b, OP_COMPOSITE_INSERT, ty, &[one, copy, 1]);
    let dynamic = result(&mut b, OP_VECTOR_INSERT_DYNAMIC, ty, &[logical, one, index]);
    let shuffled = result(&mut b, OP_VECTOR_SHUFFLE, ty, &[inserted, dynamic, 1, 6, 2, u32::MAX]);
    spv_inst(&mut b.functions, OP_STORE, &[dst, shuffled]);
    // Two copies of a vec2 form a vec4, even when both use one SSA id.
    let v2 = b.type_vector(t, 2);
    let xy = result(&mut b, OP_VECTOR_SHUFFLE, v2, &[shuffled, shuffled, 0, 1]);
    let doubled = result(&mut b, OP_COMPOSITE_CONSTRUCT, ty, &[xy, xy]);
    spv_inst(&mut b.functions, OP_STORE, &[dst, doubled]);
    let mut words = finish(b);
    words[1] = 0x10400;
    let r = roundtrip_words(&words, false, 0);
    let f = &r.ir.functions[0];
    assert!(live(f).any(|k| matches!(k, ExprKind::Construct(parts) if parts.len() == 4)));
    assert!(live(f).any(|k| matches!(k, ExprKind::Construct(parts) if parts.len() == 2
        && parts.iter().all(|&part| r.ir.lanes(f.ty_of(part)) == 2))));
}

#[test]
fn guest_math_and_sign_reconciliation() {
    let mut b = SpvBuilder::new();
    let t = b.type_f32();
    let i = b.type_i32();
    let u = b.type_u32();
    let boolean = b.type_bool();
    let bools = b.type_vector(boolean, 2);
    let v2 = b.type_vector(t, 2);
    let mat = b.type_matrix(v2, 2);
    let x = b.const_f32(1.25);
    let y = b.const_f32(2.0);
    let a = b.const_i32(-7);
    let c = b.const_i32(2);
    let word = b.const_u32(7);
    let v = b.const_composite(v2, &[x, y]);
    let yes = b.const_bool(true);
    let no = b.const_bool(false);
    let mask = b.const_composite(bools, &[yes, no]);
    begin(&mut b, EXEC_MODEL_FRAGMENT, &[]);
    for op in [OP_F_ORD_NOT_EQUAL, OP_F_UNORD_EQUAL, OP_F_UNORD_NOT_EQUAL, OP_F_UNORD_LESS_THAN,
        OP_F_UNORD_LESS_THAN_EQUAL, OP_F_UNORD_GREATER_THAN, OP_F_UNORD_GREATER_THAN_EQUAL] {
        let cmp = result(&mut b, op, boolean, &[x, y]);
        store_private(&mut b, boolean, cmp);
    }
    for op in [OP_ANY, OP_ALL] {
        let value = result(&mut b, op, boolean, &[mask]);
        store_private(&mut b, boolean, value);
    }
    let width = result(&mut b, OP_FWIDTH, t, &[x]);
    store_private(&mut b, t, width);
    for (op, ty, left, right) in [
        (OP_S_MOD, i, a, c), (OP_S_REM, i, a, c), (OP_F_MOD, t, x, y),
        (OP_S_LESS_THAN, boolean, word, word), (OP_I_ADD, u, a, word),
        (OP_SHIFT_RIGHT_ARITHMETIC, u, word, word),
    ] {
        let value = result(&mut b, op, ty, &[left, right]);
        store_private(&mut b, ty, value);
    }
    for (op, ty, args) in [
        (GL_ROUND, t, vec![x]), (GL_N_MIN, t, vec![x, y]), (GL_N_MAX, t, vec![y, x]),
        (GL_N_CLAMP, t, vec![x, x, y]), (GL_S_CLAMP, i, vec![c, a, c]),
        (GL_U_CLAMP, u, vec![word, word, word]), (GL_I_MIX, i, vec![a, c, yes]),
        (GL_REFLECT, v2, vec![v, v]), (GL_FACE_FORWARD, v2, vec![v, v, v]),
        (GL_FIND_I_LSB, i, vec![a]), (GL_FIND_S_MSB, i, vec![a]),
    ] {
        let value = ext(&mut b, ty, op, &args);
        store_private(&mut b, ty, value);
    }
    let product = result(&mut b, OP_OUTER_PRODUCT, mat, &[v, v]);
    let slot = store_private(&mut b, mat, product);
    let input = result(&mut b, OP_LOAD, mat, &[slot]);
    let transposed = result(&mut b, OP_TRANSPOSE, mat, &[input]);
    for n in 2..=4 {
        let column = b.type_vector(t, n);
        let matrix = b.type_matrix(column, n);
        let value = if n == 2 { transposed } else { b.const_null(matrix) };
        let slot = store_private(&mut b, matrix, value);
        let arg = result(&mut b, OP_LOAD, matrix, &[slot]);
        let det = ext(&mut b, t, GL_DETERMINANT, &[arg]);
        store_private(&mut b, t, det);
    }
    let r = roundtrip_words(&finish(b), false, 0);
    let f = &r.ir.functions[0];
    assert!(live(f).any(|k| matches!(k, ExprKind::Bitcast(_))));
    assert!(live(f).any(|k| matches!(k, ExprKind::Builtin(Builtin::Dpdx, _))));
    assert!(live(f).any(|k| matches!(k, ExprKind::Builtin(Builtin::Dpdy, _))));
}

#[test]
fn fine_and_coarse_derivatives_use_plain_derivatives() {
    let mut b = SpvBuilder::new();
    b.capability(CAP_DERIVATIVE_CONTROL);
    let t = b.type_f32();
    let x = b.const_f32(1.0);
    begin(&mut b, EXEC_MODEL_FRAGMENT, &[]);
    for op in [OP_FWIDTH_FINE, OP_FWIDTH_COARSE, OP_DPDX_FINE, OP_DPDX_COARSE, OP_DPDY_FINE, OP_DPDY_COARSE] {
        let value = result(&mut b, op, t, &[x]);
        store_private(&mut b, t, value);
    }
    // The writer no longer needs DerivativeControl after the expansion.
    let r = guest(&finish(b));
    let normalized = oracle::reemit(&r, false, 0);
    for op in [OP_DPDX, OP_DPDY] {
        assert_eq!(instructions(&normalized).filter(|(o, _)| *o == op).count(), 4);
    }
    roundtrip_words(&normalized, false, 0);
}

#[test]
fn switch_phi_and_discard() {
    let mut b = SpvBuilder::new();
    let ty = b.type_u32();
    let selector = b.const_u32(2);
    let one = b.const_u32(1);
    let zero = b.const_u32(0);
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    let [first, second, default, merge] = [(); 4].map(|_| b.id());
    spv_inst(&mut b.functions, OP_SELECTION_MERGE, &[merge, 0]);
    spv_inst(&mut b.functions, OP_SWITCH, &[selector, default, 1, first, 2, second, 3, first, 4, default]);
    for label in [first, second, default] {
        spv_inst(&mut b.functions, OP_LABEL, &[label]);
        spv_inst(&mut b.functions, OP_BRANCH, &[merge]);
    }
    spv_inst(&mut b.functions, OP_LABEL, &[merge]);
    let value = result(&mut b, OP_PHI, ty, &[one, first, selector, second, zero, default]);
    store_private(&mut b, ty, value);
    let r = roundtrip_words(&finish(b), false, 0);
    assert!(r.ir.functions[0].body.iter().any(|s| matches!(s, Stmt::If(..))));
    for op in [OP_KILL, OP_TERMINATE_INVOCATION] {
        let mut b = SpvBuilder::new();
        begin(&mut b, EXEC_MODEL_FRAGMENT, &[]);
        spv_inst(&mut b.functions, op, &[]);
        spv_inst(&mut b.functions, OP_FUNCTION_END, &[]);
        let mut words = b.finish();
        words[1] = 0x10600;
        let r = roundtrip_words(&words, false, 0);
        assert!(r.ir.functions[0].body.iter().any(|s| matches!(s, Stmt::Discard)));
    }
}

#[test]
fn parallel_loop_phis_read_the_previous_iteration() {
    let mut b = SpvBuilder::new();
    let ty = b.type_u32();
    let boolean = b.type_bool();
    let zero = b.const_u32(0);
    let one = b.const_u32(1);
    let end = b.const_u32(8);
    let (_, entry) = begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    let [header, body, cont, merge, inc, add] = [(); 6].map(|_| b.id());
    spv_inst(&mut b.functions, OP_BRANCH, &[header]);
    spv_inst(&mut b.functions, OP_LABEL, &[header]);
    let i = result(&mut b, OP_PHI, ty, &[zero, entry, inc, cont]);
    let sum = result(&mut b, OP_PHI, ty, &[zero, entry, add, cont]);
    let test = result(&mut b, OP_U_LESS_THAN, boolean, &[i, end]);
    spv_inst(&mut b.functions, OP_LOOP_MERGE, &[merge, cont, 0]);
    spv_inst(&mut b.functions, OP_BRANCH_CONDITIONAL, &[test, body, merge]);
    spv_inst(&mut b.functions, OP_LABEL, &[body]);
    spv_inst(&mut b.functions, OP_BRANCH, &[cont]);
    spv_inst(&mut b.functions, OP_LABEL, &[cont]);
    spv_inst(&mut b.functions, OP_I_ADD, &[ty, inc, i, one]);
    spv_inst(&mut b.functions, OP_I_ADD, &[ty, add, sum, i]);
    spv_inst(&mut b.functions, OP_BRANCH, &[header]);
    spv_inst(&mut b.functions, OP_LABEL, &[merge]);
    store_private(&mut b, ty, sum);
    let r = roundtrip_words(&finish(b), false, 0);
    let f = &r.ir.functions[0];
    let body = f.body.iter().find_map(|s| match s { Stmt::Loop(b) => Some(b), _ => None }).unwrap();
    let [.., Stmt::Assign(tmp, rhs), Stmt::Assign(index, _), Stmt::Assign(_, value), Stmt::Continue] = body.as_slice()
        else { panic!("missing parallel assignments") };
    assert_eq!(tmp, value);
    assert!(matches!(f.exprs[*rhs as usize].kind, ExprKind::Binary(BinOp::Add, _, v) if v == *index));
}

#[test]
fn preserve_loaded_value_across_store() {
    let mut b = SpvBuilder::new();
    let ty = b.type_u32();
    let ptr = b.type_pointer(SC_PRIVATE, ty);
    let zero = b.const_null(ty);
    let var = b.global_variable(ptr, SC_PRIVATE, zero);
    let one = b.const_u32(1);
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    let old = result(&mut b, OP_LOAD, ty, &[var]);
    spv_inst(&mut b.functions, OP_STORE, &[var, one]);
    let value = result(&mut b, OP_I_ADD, ty, &[old, old]);
    store_private(&mut b, ty, value);
    let r = roundtrip_words(&finish(b), false, 0);
    let f = &r.ir.functions[0];
    assert!(f.locals.iter().any(|l| l.kind == LocalKind::Temp));
    let Stmt::Local(temp, init) = f.body[0] else { panic!("expected load snapshot before store") };
    assert!(matches!(f.exprs[init as usize].kind, ExprKind::Global(_)));
    assert!(live(f).any(|k| matches!(k, ExprKind::Local(l) if *l == temp)));
}

#[test]
fn every_truncation_and_invalid_instruction_size() {
    let (vs, fs) = fullscreen_blit_spirv();
    let logic = ir_to_spirv(&short_circuit::module(BinOp::LogicAnd, true, true), 1, false).unwrap();
    for words in [vs, fs, logic] {
        guest(&words);
        for at in 0..words.len() {
            assert!(spirv_to_ir(&words[..at]).is_err(), "accepted prefix ending at word {at}");
        }
        let mut bad = words.clone();
        let mut at = 5;
        while at < words.len() {
            for size in [0, u16::MAX as u32] {
                bad[at] = (size << 16) | (words[at] & 0xffff);
                assert!(matches!(spirv_to_ir(&bad), Err(SpirvReadError::Malformed { word, .. }) if word == at));
            }
            bad[at] = words[at];
            at += (words[at] >> 16) as usize;
        }
    }
}

#[test]
fn hostile_headers_ids_and_phi_cycles() {
    let (s, mut fs) = fullscreen_blit_spirv();
    for (word, value) in [(0, 0), (1, 0), (1, 0x10700), (1, 0x10301), (3, 0),
        (3, 0x40_0000), (3, u32::MAX), (4, 1)] {
        let mut bad = s.clone();
        bad[word] = value;
        assert!(matches!(spirv_to_ir(&bad), Err(SpirvReadError::Header(_))));
    }
    let at = 5 + instructions(&fs).take_while(|(op, _)| *op != OP_SAMPLED_IMAGE)
        .map(|(_, args)| 1 + args.len()).sum::<usize>();
    fs[at + 4] = fs[at + 3]; // image id in place of its sampler
    assert!(matches!(spirv_to_ir(&fs), Err(SpirvReadError::BadId { .. })));

    let mut b = SpvBuilder::new();
    let ty = b.type_u32();
    let one = b.const_u32(1);
    let ptr = b.type_pointer(SC_PRIVATE, ty);
    let var = b.global_variable(ptr, SC_PRIVATE, 0);
    let undefined = b.id();
    let (main, label) = begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    let sum = b.id();
    // The value type alone is insufficient. A literal cannot be a pointer.
    let mut bad_load = b.finish();
    spv_inst(&mut bad_load, OP_LOAD, &[ty, sum, one]);
    spv_inst(&mut bad_load, OP_RETURN, &[]);
    spv_inst(&mut bad_load, OP_FUNCTION_END, &[]);
    assert!(matches!(spirv_to_ir(&bad_load), Err(SpirvReadError::BadId { .. })));
    let sampler = b.type_sampler();
    let mut bad_load = b.finish();
    spv_inst(&mut bad_load, OP_LOAD, &[sampler, sum, var]);
    spv_inst(&mut bad_load, OP_RETURN, &[]);
    spv_inst(&mut bad_load, OP_FUNCTION_END, &[]);
    assert!(matches!(spirv_to_ir(&bad_load), Err(SpirvReadError::BadId { .. })));
    for (dest, arg) in [(sum, undefined), (sum, 0), (sum, u32::MAX), (sum, main), (sum, ty),
        (sum, label), (sum, var), (sum, sum), (one, one)] {
        let mut bad = b.finish();
        spv_inst(&mut bad, OP_I_ADD, &[ty, dest, one, arg]);
        spv_inst(&mut bad, OP_RETURN, &[]);
        spv_inst(&mut bad, OP_FUNCTION_END, &[]);
        assert!(matches!(spirv_to_ir(&bad), Err(SpirvReadError::BadId { .. })), "id {arg} -> {dest}");
    }

    let merge = b.id();
    let x = b.id();
    let y = b.id();
    spv_inst(&mut b.functions, OP_BRANCH, &[merge]);
    spv_inst(&mut b.functions, OP_LABEL, &[merge]);
    spv_inst(&mut b.functions, OP_PHI, &[ty, x, y, label]);
    spv_inst(&mut b.functions, OP_PHI, &[ty, y, x, label]);
    store_private(&mut b, ty, x);
    assert!(spirv_to_ir(&finish(b)).is_err());

    let mut b = SpvBuilder::new();
    let ty = b.type_u32();
    b.type_array(ty, u32::MAX, 4);
    begin(&mut b, EXEC_MODEL_VERTEX, &[]);
    assert!(spirv_to_ir(&finish(b)).is_err());
}

#[test]
fn unsupported_types_and_builtins_are_distinct_from_broken_ids() {
    let mut b = SpvBuilder::new();
    b.intern_type(OP_TYPE_FLOAT, &[64]);
    begin(&mut b, EXEC_MODEL_VERTEX, &[]);
    assert!(matches!(spirv_to_ir(&finish(b)), Err(SpirvReadError::Unsupported { .. })));

    let mut b = SpvBuilder::new();
    let t = b.type_i32();
    let p = b.type_pointer(SC_INPUT, t);
    let sample = b.global_variable(p, SC_INPUT, 0);
    b.decorate(sample, DECO_BUILT_IN, &[BUILTIN_SAMPLE_ID]);
    b.decorate(sample, DECO_FLAT, &[]);
    begin(&mut b, EXEC_MODEL_FRAGMENT, &[sample]);
    result(&mut b, OP_LOAD, t, &[sample]);
    assert!(matches!(spirv_to_ir(&finish(b)), Err(SpirvReadError::Unsupported { .. })));
}

#[test]
fn single_word_mutations_never_panic() {
    // A changed bit pattern can still be valid (e.g. a different literal).
    // For these check the returned IR as well as exercising all error paths.
    let (v, f) = fullscreen_blit_spirv();
    for mut words in [v, f] {
        for at in 0..words.len() {
            let original = words[at];
            for value in [0, u32::MAX, original ^ 0x8000_0000] {
                words[at] = value;
                if let Ok(r) = spirv_to_ir(&words) { ir_check(&r.ir).unwrap(); }
            }
            words[at] = original;
        }
    }
}

#[test]
fn deeply_nested_control_flow_is_rejected_without_recursive_descent() {
    let mut b = SpvBuilder::new();
    let yes = b.const_bool(true);
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    let mut merges = Vec::new();
    for _ in 0..2048 {
        let merge = b.id();
        let next = b.id();
        merges.push(merge);
        spv_inst(&mut b.functions, OP_SELECTION_MERGE, &[merge, 0]);
        spv_inst(&mut b.functions, OP_BRANCH_CONDITIONAL, &[yes, next, merge]);
        spv_inst(&mut b.functions, OP_LABEL, &[next]);
    }
    for merge in merges.into_iter().rev() {
        spv_inst(&mut b.functions, OP_BRANCH, &[merge]);
        spv_inst(&mut b.functions, OP_LABEL, &[merge]);
    }
    assert!(matches!(spirv_to_ir(&finish(b)), Err(SpirvReadError::Flow { what: "control flow nesting", .. })));
}

#[test]
fn deep_type_and_value_chains() {
    let mut b = SpvBuilder::new();
    let u = b.type_u32();
    let mut nested = u;
    for _ in 0..2048 {
        nested = b.type_array(nested, 1, 4);
    }
    let mut x = b.const_u32(7);
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    for _ in 0..4096 {
        x = result(&mut b, OP_NOT, u, &[x]);
    }
    store_private(&mut b, u, x);
    let r = guest(&finish(b));
    assert!(r.ir.types.len() >= 2048);
    assert_eq!(live(&r.ir.functions[0]).filter(|k| matches!(k, ExprKind::Unary(UnOp::BitNot, _))).count(), 4096);
}

#[test]
fn ir_check_requires_dominance_and_proper_loop_scopes() {
    let mut m = IrModule::new();
    let mut f = entry("main", IrStage::Compute);
    let l = f.local(id!(i), 0, TY_U32, true, LocalKind::User);
    let index = f.expr(ExprKind::Local(l), TY_U32);
    let zero = f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
    let one = f.expr(ExprKind::Lit(IrLit::U32(1)), TY_U32);
    let yes = f.expr(ExprKind::Lit(IrLit::Bool(true)), TY_BOOL);
    let derived = f.expr(ExprKind::Binary(BinOp::Add, index, one), TY_U32);
    let decl = Stmt::Local(l, zero);
    let use_it = Stmt::Expr(derived);
    f.body.push(Stmt::For(l, zero, one, vec![use_it.clone(), Stmt::If(yes, vec![Stmt::Break], vec![Stmt::Continue])]));
    m.functions.push(f);
    ir_check(&m).unwrap();
    for body in [
        vec![Stmt::Break],
        vec![Stmt::Continue],
        vec![Stmt::Expr(NO_EXPR)],
        vec![Stmt::Assign(zero, one)],
        vec![Stmt::Local(l, derived)],
        vec![use_it.clone(), decl.clone()],
        vec![decl.clone(), decl.clone(), use_it.clone()],
        vec![Stmt::If(yes, vec![decl.clone()], vec![use_it.clone()])],
        vec![Stmt::If(yes, vec![decl.clone(), use_it.clone()], vec![]), use_it.clone()],
        vec![Stmt::For(l, zero, one, vec![use_it.clone()]), use_it],
    ] {
        m.functions[0].body = body;
        assert!(ir_check(&m).is_err(), "{:?}", m.functions[0].body);
    }
}

#[test]
fn ir_check_rejects_bad_references_places_and_calls() {
    let mut m = IrModule::new();
    let mut f = IrFunction::new("caller".into(), TY_VOID);
    let zero = f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
    let l = f.local(id!(x), 0, TY_U32, true, LocalKind::User);
    let local = f.expr(ExprKind::Local(l), TY_U32);
    let addr = f.expr(ExprKind::AddrOf(local), TY_U32);
    let call = f.expr(ExprKind::Call(1, vec![addr]), TY_VOID);
    f.body.extend([Stmt::Local(l, zero), Stmt::Expr(call)]);
    let mut g = IrFunction::new("callee".into(), TY_VOID);
    g.params.push(IrParam { name: id!(arg), shadow: 0, ty: TY_U32, inout: true });
    m.functions.extend([f, g]);
    ir_check(&m).unwrap();
    let mut void_operand = m.clone();
    let bad_value = void_operand.functions[0].expr(ExprKind::Convert(call), TY_U32);
    void_operand.functions[0].body.push(Stmt::Expr(bad_value));
    assert!(ir_check(&void_operand).is_err());
    for kind in [
        ExprKind::EntryIn(0), ExprKind::EntryOut(0), ExprKind::Param(0),
        ExprKind::Global(0), ExprKind::Local(1), ExprKind::Field(zero, 0),
        ExprKind::AddrOf(zero), ExprKind::Builtin(Builtin::AtomicLoad, vec![zero]),
        ExprKind::Call(2, vec![]), ExprKind::Call(1, vec![]), ExprKind::Call(1, vec![local]),
        ExprKind::Convert(NO_EXPR), ExprKind::Unary(UnOp::Neg, call),
    ] {
        let mut bad = m.clone();
        bad.functions[0].exprs[call as usize].kind = kind;
        assert!(ir_check(&bad).is_err(), "{:?}", bad.functions[0].exprs[call as usize]);
    }
    for ty in [TY_AINT, TY_AFLOAT, u32::MAX] {
        let mut bad = m.clone();
        bad.functions[0].exprs[0].ty = ty;
        assert!(ir_check(&bad).is_err());
    }
    let cycle = m.functions[1].expr(ExprKind::Call(0, vec![]), TY_VOID);
    m.functions[1].body.push(Stmt::Expr(cycle));
    assert!(ir_check(&m).is_err());
}

#[test]
fn compute_push_members_keep_source_offsets_and_unpadded_sizes() {
    let mut b = SpvBuilder::new();
    let u = b.type_u32();
    let v = b.type_vector(u, 3);
    let block = b.intern_type(OP_TYPE_STRUCT, &[u, v, u]);
    b.decorate(block, DECO_BLOCK, &[]);
    for (member, offset) in [(0, 4), (1, 32), (2, 44)] {
        b.member_decorate(block, member, DECO_OFFSET, &[offset]);
    }
    let ptr = b.type_pointer(SC_PUSH_CONSTANT, block);
    b.global_variable(ptr, SC_PUSH_CONSTANT, 0);
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    let r = guest(&finish(b));
    assert_eq!(r.reflection.push_constant, None);
    assert_eq!(r.reflection.push_members, [
        PushMember { global: 0, vk_offset: 4, size: 4 },
        PushMember { global: 1, vk_offset: 32, size: 12 },
        PushMember { global: 2, vk_offset: 44, size: 4 },
    ]);
    assert!(r.ir.globals.iter().all(|g| g.kind == IrGlobalKind::Io(IrIo::Uniform)));
}

#[test]
fn compute_push_aggregates_preserve_source_ranges_and_indexing() {
    let mut b = SpvBuilder::new();
    let u = b.type_u32();
    let wide = b.type_u64();
    let f = b.type_f32();
    let v2 = b.type_vector(f, 2);
    let mat = b.type_matrix(v2, 2);
    let nested = b.intern_type(OP_TYPE_STRUCT, &[u, wide]);
    b.member_decorate(nested, 0, DECO_OFFSET, &[0]);
    b.member_decorate(nested, 1, DECO_OFFSET, &[16]);
    let array = b.type_array(u, 4, 4);
    let (block, push) = compute_block(&mut b, SC_PUSH_CONSTANT, &[(nested, 8), (mat, 48), (array, 80)]);
    b.member_decorate(block, 1, DECO_COL_MAJOR, &[]);
    b.member_decorate(block, 1, DECO_MATRIX_STRIDE, &[8]);
    let [zero, one, two] = [0, 1, 2].map(|i| b.const_u32(i));
    let ptr = b.type_pointer(SC_PUSH_CONSTANT, u);
    let scalar = b.type_pointer(SC_PUSH_CONSTANT, f);
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    let index = result(&mut b, OP_ACCESS_CHAIN, ptr, &[push, zero, zero]);
    let index = result(&mut b, OP_LOAD, u, &[index]);
    let col = result(&mut b, OP_ACCESS_CHAIN, ptr, &[push, two, index]);
    let col = result(&mut b, OP_LOAD, u, &[col]);
    let value = result(&mut b, OP_ACCESS_CHAIN, scalar, &[push, one, col, one]);
    let value = result(&mut b, OP_LOAD, f, &[value]);
    let bits = result(&mut b, OP_BITCAST, u, &[value]);
    store_private(&mut b, u, bits);
    let r = guest(&finish(b));
    assert!(r.reflection.resources.is_empty());
    assert_eq!(r.reflection.push_constant, None);
    let members = &r.reflection.push_members;
    assert_eq!(members.iter().map(|p| (p.vk_offset, p.size)).collect::<Vec<_>>(), [(8, 24), (48, 16), (80, 16)]);
    let globals: Vec<_> = members.iter().map(|p| &r.ir.globals[p.global as usize]).collect();
    assert!(globals.iter().all(|g| g.kind == IrGlobalKind::Io(IrIo::Uniform)));
    let IrTy::Struct(s) = r.ir.get(globals[0].ty) else { panic!("nested struct") };
    assert_eq!(ir_struct_offsets(&r.ir, *s), [0, 4, 16]);
    assert_eq!(*r.ir.get(globals[1].ty), IrTy::Mat(2, 2));
    assert_eq!(*r.ir.get(globals[2].ty), IrTy::Array(TY_U32, 4));
    for target in [ComputeTarget::Ptx, ComputeTarget::Spirv] {
        let layout = compute_target_layout(&r.ir, target).unwrap();
        assert_eq!(layout.slots.len(), 3);
        assert_eq!(layout.push_size, 56);
        for ((slot, member), off) in layout.slots.iter().zip(members).zip([0, 24, 40]) {
            assert!(matches!(slot.kind, ComputeSlotKind::Param { .. }));
            assert_eq!((slot.global, slot.offset, slot.size), (member.global, off, member.size));
        }
    }
}

#[test]
fn compute_push_refuses_runtime_arrays_and_nested_pointers() {
    for pointer in [false, true] {
        let mut b = SpvBuilder::new();
        let u = b.type_u32();
        let ty = if pointer { b.type_pointer(SC_PHYSICAL_STORAGE_BUFFER, u) } else { b.type_runtime_array(u, 4) };
        let nested = b.intern_type(OP_TYPE_STRUCT, &[ty]);
        b.member_decorate(nested, 0, DECO_OFFSET, &[0]);
        compute_block(&mut b, SC_PUSH_CONSTANT, &[(nested, 0)]);
        begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
        assert!(matches!(spirv_to_ir(&finish(b)), Err(SpirvReadError::Unsupported { what, .. })
            if what.contains(if pointer { "pointer" } else { "runtime array" })));
    }
}

#[test]
fn specialization_overrides_are_typed_and_local_to_the_read() {
    let mut b = SpvBuilder::new();
    let boolean = b.type_bool();
    let float = b.type_f32();
    let wide = b.type_u64();
    let yes = b.intern_const(OP_SPEC_CONSTANT_TRUE, boolean, &[]);
    let no = b.intern_const(OP_SPEC_CONSTANT_FALSE, boolean, &[]);
    let factor = b.intern_const(OP_SPEC_CONSTANT, float, &[1f32.to_bits()]);
    let long = b.intern_const(OP_SPEC_CONSTANT, wide, &[1, 2]);
    for (id, spec) in [(yes, 30), (no, 31), (factor, 32), (long, 33)] {
        b.decorate(id, DECO_SPEC_ID, &[spec]);
    }
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    store_private(&mut b, boolean, yes);
    store_private(&mut b, boolean, no);
    store_private(&mut b, float, factor);
    let words = finish(b);
    let values = |r: SpirvModule| live(&r.ir.functions[0]).filter_map(|kind| match kind {
        ExprKind::Lit(IrLit::Bool(v)) => Some(u32::from(*v)),
        ExprKind::Lit(IrLit::F32(v)) => Some(v.to_bits()),
        _ => None,
    }).collect::<Vec<_>>();
    let overrides = [(31, 7), (32, (-2f32).to_bits()), (30, 0), (999, 1)];
    assert_eq!(values(spirv_to_ir_with(&words, &overrides).unwrap()), [0, 1, (-2f32).to_bits()]);
    assert_eq!(values(guest(&words)), [1, 0, 1f32.to_bits()]);
    assert!(spirv_to_ir_with(&words, &[(30, 0), (30, 1)]).is_err());
    assert!(spirv_to_ir_with(&words, &[(33, 1)]).is_err());
}

#[test]
fn only_the_marked_private_word_is_an_iteration_counter() {
    let mut b = SpvBuilder::new();
    let ty = b.type_u32();
    let one = b.const_u32(1);
    begin(&mut b, EXEC_MODEL_GL_COMPUTE, &[]);
    store_private(&mut b, ty, one);
    let mut words = finish(b);
    for generator in [0, 0x1234_5678] {
        words[2] = generator;
        assert_eq!(guest(&words).ir.globals[0].kind, IrGlobalKind::Io(IrIo::Varying));
    }

    let mut m = IrModule::new();
    let scratch = m.global(IrGlobalKind::Io(IrIo::Varying), id!(scratch), TY_U32);
    let counter = m.global(IrGlobalKind::IterCounter, id!(_mp_iter), TY_U32);
    let mut f = entry("main", IrStage::Compute);
    let one = f.expr(ExprKind::Lit(IrLit::U32(1)), TY_U32);
    for g in [scratch, counter] {
        let dst = f.expr(ExprKind::Global(g), TY_U32);
        f.body.push(Stmt::Assign(dst, one));
    }
    m.functions.push(f);
    let r = roundtrip(&m, 0, false, 0);
    assert_eq!(r.ir.globals[0].kind, IrGlobalKind::Io(IrIo::Varying));
    assert_eq!(r.ir.globals[1].kind, IrGlobalKind::IterCounter);
}
