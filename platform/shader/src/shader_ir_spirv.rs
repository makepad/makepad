//! SPIR-V from the shader IR: one SPIR-V 1.3 module per entry point, with
//! only the functions and globals it reaches, for Vulkan.
//!
//! Lowering rules taken from naga's SPIR-V backend (MIT/Apache-2.0, The
//! gfx-rs developers; see platform/shader/CREDITS.md), each marked where it
//! is used: integer division and remainder that never divide by zero or
//! overflow (back/spv/writer.rs `write_wrapped_binary_op`); float to integer
//! conversion clamped to the target's range (back/spv/block.rs `write_as`);
//! integer `clamp` as max-then-min, `saturate` as FClamp, `mix` with a
//! splatted scalar selector, `abs` of unsigned as a copy (block.rs, math
//! functions); `Flat` on every integer fragment input, builtins included,
//! and never on vertex inputs (writer.rs `write_varying`); uniform and
//! storage globals wrapped in a `Block` struct, matrices `ColMajor` with a
//! `MatrixStride`, read-only storage `NonWritable` (writer.rs
//! `write_global_variable`, `decorate_struct_member`); private globals
//! zero-initialized.

use crate::shader_ir::*;
use crate::shader_ir_compute::{compute_layout, ComputeLayout, ComputeSlotKind,
    SPIRV_EMULATE_F32_ATOMIC_BUFFER, SPIRV_EMULATE_F32_ATOMIC_SHARED};
use crate::shader_output::TextureType;
use crate::spirv::*;
use crate::spirv_read::{SpirvModule, SpirvReflection, SpirvResource};
use makepad_live_id::{id, LiveId};
use std::collections::HashSet;

/// Identify the compute loop budget independently of private variable order.
pub(crate) const ITER_COUNTER_NAME: &str = "makepad.iter_counter";

/// The SPIR-V of entry function `entry` (an `IrFunction` with `entry` set).
/// `xr`: the view-dependent pass matrices select by the view index.
pub fn ir_to_spirv(m: &IrModule, entry: FuncId, xr: bool) -> Result<Vec<u32>, String> {
    ir_to_spirv_with(m, entry, xr, 0)
}

pub fn ir_to_spirv_with(m: &IrModule, entry: FuncId, xr: bool, spirv_flags: u32) -> Result<Vec<u32>, String> {
    emit(m, entry, xr, spirv_flags, &m.functions[entry as usize].name, None)
}

/// Export an entry of a decoded module. Text backends use the separate
/// sampler slots and synthetic names. Restore the binary entry name,
/// descriptor sets and combined image samplers from reflection.
pub fn reemit_spirv(module: &SpirvModule, entry: usize, xr: bool, spirv_flags: u32) -> Result<Vec<u32>, String> {
    let entry = module.entries.get(entry).ok_or("missing SPIR-V entry")?;
    emit(&module.ir, entry.func, xr, spirv_flags, &entry.name, Some(&module.reflection))
}

fn emit(m: &IrModule, entry: FuncId, xr: bool, spirv_flags: u32, name: &str,
    reflection: Option<&SpirvReflection>) -> Result<Vec<u32>, String> {
    let resources = reflection.map_or(&[][..], |r| r.resources.as_slice());
    let mut descriptors = Vec::new();
    if !resources.is_empty() {
        descriptors.resize(m.globals.len(), None);
        for r in resources {
            let g = m.globals.get(r.global as usize).ok_or("missing descriptor")?;
            if r.integer_texels && matches!(g.kind, IrGlobalKind::Io(IrIo::Texture(_))) {
                return err("SPIR-V export of integer sampled images");
            }
            descriptors[r.global as usize] = Some(r);
        }
    }
    let stage = match &m.functions[entry as usize].entry {
        Some(e) => e.stage,
        None => return Err("not an entry point".to_string()),
    };
    let mut compute = if stage == IrStage::Compute { Some(compute_layout(m)?) }
        else if m.globals.iter().any(|g| matches!(g.kind, IrGlobalKind::Io(IrIo::Storage(_)))) {
            Some(crate::shader_ir_compute::draw_storage_layout(m, crate::shader_ir_compute::ComputeTarget::Spirv)?)
        } else { None };
    // Re-exported descriptors carry their own bounds. Only the address-based
    // kernel ABI needs buffer pointers and element counts in its parameters.
    if let (Some(layout), Some(r)) = (&mut compute, reflection) {
        layout.slots.retain(|s| descriptors.get(s.global as usize).copied().flatten().is_none());
        if !r.push_members.is_empty() {
            for slot in &mut layout.slots {
                let member = r.push_members.iter().find(|p| p.global == slot.global).ok_or("missing push member")?;
                slot.offset = member.vk_offset;
            }
        }
    }
    let cooperative = m.reachable(entry).iter().any(|fi| {
        let f = &m.functions[*fi as usize];
        let matrix = |ty| matches!(m.get(ty), IrTy::CooperativeMatrix(_));
        matrix(f.ret) || f.locals.iter().any(|l| matrix(l.ty))
            || f.params.iter().any(|p| matrix(p.ty)) || f.exprs.iter().any(|e| matrix(e.ty))
    });
    if cooperative && stage != IrStage::Compute {
        return err("cooperative matrices exist only in compute kernels");
    }
    // a kernel's params past the push constants every device has: a storage buffer instead
    let param_block = compute.as_ref().filter(|l| stage == IrStage::Compute && l.push_size > crate::shader_ir_compute::MAX_PUSH_PARAMS
        && reflection.is_none_or(|r| r.push_members.is_empty()))
        .map(|_| crate::shader_ir_compute::kernel_spirv_binding(m, None));
    let mut atomic_shared = HashSet::new();
    if spirv_flags & SPIRV_EMULATE_F32_ATOMIC_SHARED != 0 {
        for fi in m.reachable(entry) {
            let f = &m.functions[fi as usize];
            for expr in &f.exprs {
                let ExprKind::Builtin(Builtin::AtomicAdd, args) = &expr.kind else { continue };
                if f.ty_of(args[0]) != TY_F32 { continue }
                let mut e = args[0];
                while let ExprKind::Index(base, _) | ExprKind::Swizzle(base, _, 1) = f.exprs[e as usize].kind {
                    e = base;
                }
                if let ExprKind::Global(g) = f.exprs[e as usize].kind {
                    if m.globals[g as usize].kind == IrGlobalKind::Io(IrIo::Workgroup) {
                        atomic_shared.insert(g);
                    }
                }
            }
        }
    }
    let mut g = Gen {
        m,
        descriptors,
        spirv_flags,
        fallback: cooperative && crate::shader_ir_compute::emulate_coopmat(m, spirv_flags),
        scratch: 0,
        scratch_words: 0,
        stage_tiles: [0; 2],
        stage_words: [0; 2],
        atomic_shared,
        shared_word_ptrs: HashSet::new(),
        b: SpvBuilder::new(),
        compute,
        param_block,
        pc_var: 0,
        builtin_vars: Vec::new(),
        buffer_wrappers: Vec::new(),
        ty_ids: vec![0; m.types.len()],
        global_ids: vec![0; m.globals.len()],
        fn_ids: vec![0; m.functions.len()],
        reads_textures: vec![None; m.functions.len()],
        queue: Vec::new(),
        interface: Vec::new(),
        stage,
        xr,
        precise: m.precise,
        uses_view_index: false,
        f: FnCx::default(),
    };
    if cooperative {
        use Builtin::*;
        if !g.fallback {
            g.b.capability(CAP_COOPERATIVE_MATRIX_KHR);
            g.b.capability(CAP_VULKAN_MEMORY_MODEL);
            g.b.extension("SPV_KHR_cooperative_matrix");
            g.b.extension("SPV_KHR_vulkan_memory_model");
            g.b.memory_model = 3;
        }
        let fallback = g.fallback;
        let mut tier2 = false;
        for fi in m.reachable(entry) {
            let f = &m.functions[fi as usize];
            for e in &f.exprs {
                if let ExprKind::Builtin(op, args) = &e.kind {
                    if matches!(op, CooperativeLen | CooperativeRowOf | CooperativeColOf) { tier2 = true; }
                    if matches!(op, CooperativeGet | CooperativeSet | CooperativeRowMax | CooperativeRowSum |
                        CooperativeRowScale | CooperativeRepackCToA) {
                        tier2 = true;
                        if !fallback {
                            let cm = g.matrix(f.ty_of(args[0]))?;
                            g.scratch_words = g.scratch_words.max(cm.rows.checked_mul(cm.cols).ok_or("tile size overflow")?);
                        }
                    }
                    if fallback && matches!(op, CooperativeMulAdd | CooperativeMulAddScaled) {
                        for i in 0..2 {
                            let cm = g.matrix(f.ty_of(args[i]))?;
                            g.stage_words[i] = g.stage_words[i].max(cm.rows.checked_mul(cm.cols).ok_or("tile size overflow")?);
                        }
                    }
                }
            }
        }
        for cm in &g.compute.as_ref().unwrap().cooperative_matrices {
            if (cm.rows != 8 && cm.rows % 16 != 0) || cm.cols % 8 != 0 || cm.rows.checked_mul(cm.cols).is_none() {
                return err("SPIR-V matrices require 8 rows or a multiple of 16 rows and a multiple of 8 columns within u32");
            }
        }
        if fallback || tier2 {
            let groups = crate::shader_ir_compute::validate_cooperative_workgroup(m.workgroup, "SPIR-V lane operations require")?;
            g.scratch = g.shared_words(groups, g.scratch_words)?;
            for i in 0..2 { g.stage_tiles[i] = g.shared_words(groups, g.stage_words[i])?; }
        }
    }
    let entry_id = g.b.id();
    g.gen_function(entry, entry_id)?;
    while let Some((fi, fid)) = g.queue.pop() {
        g.gen_function(fi, fid)?;
    }
    let interface = std::mem::take(&mut g.interface);
    match stage {
        IrStage::Vertex => g.b.entry_point(EXEC_MODEL_VERTEX, entry_id, name, &interface),
        IrStage::Fragment => {
            g.b.entry_point(EXEC_MODEL_FRAGMENT, entry_id, name, &interface);
            g.b.execution_mode(entry_id, EXEC_MODE_ORIGIN_UPPER_LEFT);
            // Writing FragDepth needs DepthReplacing; the conservative
            // variants add DepthGreater / DepthLess (early tests stay on).
            if let Some(e) = m.functions[entry as usize].entry.as_ref() {
                for io in &e.outputs {
                    let mode = match io.binding {
                        IrIoBinding::Builtin(IrBuiltinIo::FragDepth) => Some(None),
                        IrIoBinding::Builtin(IrBuiltinIo::FragDepthGreater) => Some(Some(EXEC_MODE_DEPTH_GREATER)),
                        IrIoBinding::Builtin(IrBuiltinIo::FragDepthLess) => Some(Some(EXEC_MODE_DEPTH_LESS)),
                        _ => None,
                    };
                    if let Some(extra) = mode {
                        g.b.execution_mode(entry_id, EXEC_MODE_DEPTH_REPLACING);
                        if let Some(x) = extra {
                            g.b.execution_mode(entry_id, x);
                        }
                    }
                }
            }
        }
        IrStage::Compute => {
            g.b.entry_point(EXEC_MODEL_GL_COMPUTE, entry_id, name, &interface);
            let [x, y, z] = m.workgroup;
            g.b.execution_mode_args(entry_id, EXEC_MODE_LOCAL_SIZE, &[x, y, z]);
        }
    }
    Ok(g.b.finish())
}

#[derive(Default)]
struct FnCx {
    func: u32,
    body: Vec<u32>,
    vars: Vec<u32>,
    locals: Vec<u32>,
    params: Vec<u32>,
    open: bool,
    label: u32,
    loops: Vec<(u32, u32)>,
    entry_in: Vec<u32>,
    entry_out: Vec<u32>,
    is_entry: bool,
}

/// A pointer and what it points at.
#[derive(Clone, Copy)]
struct Ptr {
    id: u32,
    ty: TyId,
    sc: u32,
}

#[derive(Clone,Copy)]
struct MatrixMemory {
    base: u32,
    sc: u32,
    start: u32,
    stride: u32,
    array_stride: u32,
    vector: bool,
    storage: IrScalar,
    column_major: bool,
}

struct Gen<'a> {
    descriptors: Vec<Option<&'a SpirvResource>>,
    m: &'a IrModule,
    spirv_flags: u32,
    fallback: bool,
    scratch: u32,
    scratch_words: u32,
    stage_tiles: [u32; 2],
    stage_words: [u32; 2],
    atomic_shared: HashSet<GlobalId>,
    /// Word-backed workgroup variables and the access chains derived from them.
    shared_word_ptrs: HashSet<u32>,
    b: SpvBuilder,
    ty_ids: Vec<u32>,
    global_ids: Vec<u32>,
    fn_ids: Vec<u32>,
    /// Per function: whether it reads a texture, itself or through a call.
    reads_textures: Vec<Option<bool>>,
    /// Functions still to emit, with their SPIR-V id.
    queue: Vec<(FuncId, u32)>,
    interface: Vec<u32>,
    stage: IrStage,
    xr: bool,
    /// `IrModule::precise`: float arithmetic results carry NoContraction.
    precise: bool,
    uses_view_index: bool,
    f: FnCx,
    /// A compute kernel's push-constant block (buffer addresses, params).
    compute: Option<ComputeLayout>,
    /// The binding of the storage buffer that holds that block instead, when its params are
    /// past the push constants' 128 bytes.
    param_block: Option<u32>,
    pc_var: u32,
    /// Compute builtin input variables, by builtin.
    builtin_vars: Vec<(u32, u32)>,
    /// The `Block` struct around each device buffer's array type, by access.
    buffer_wrappers: Vec<(TyId, bool, u32)>,
}

fn err<T>(msg: &str) -> Result<T, String> {
    Err(msg.to_string())
}

impl<'a> Gen<'a> {
    // ---- types ----

    fn ty(&mut self, t: TyId) -> u32 {
        if self.ty_ids[t as usize] != 0 {
            return self.ty_ids[t as usize];
        }
        let id = match self.m.get(t).clone() {
            IrTy::Void => self.b.type_void(),
            IrTy::Scalar(s) | IrTy::Vec(1, s) => self.scalar(s),
            IrTy::AbstractInt => self.b.type_i32(),
            IrTy::AbstractFloat => self.b.type_f32(),
            IrTy::Vec(n, s) => {
                let c = self.scalar(s);
                self.b.type_vector(c, n as u32)
            }
            IrTy::Mat(c, r) => {
                let f = self.b.type_f32();
                let col = self.b.type_vector(f, r as u32);
                self.b.type_matrix(col, c as u32)
            }
            IrTy::CooperativeMatrix(cm) if self.fallback => {
                let elem = self.ty(Self::cm_elem(cm.scalar));
                self.b.type_array_unlaid(elem, cm.rows * cm.cols / 32)
            }
            IrTy::CooperativeMatrix(matrix) => {
                let component = self.cooperative_scalar(matrix.scalar);
                let scope = self.b.const_u32(SCOPE_SUBGROUP);
                let rows = self.b.const_u32(matrix.rows);
                let cols = self.b.const_u32(matrix.cols);
                let usage = self.b.const_u32(match matrix.usage {
                    CooperativeUse::A => 0, CooperativeUse::B => 1, CooperativeUse::Accumulator => 2,
                });
                self.b.intern_type(OP_TYPE_COOPERATIVE_MATRIX_KHR, &[component, scope, rows, cols, usage])
            }
            IrTy::Array(e, n) => {
                let eid = self.ty(e);
                let stride = ir_array_stride(self.m, e);
                if n == 0 {
                    self.b.type_runtime_array(eid, stride)
                } else {
                    self.b.type_array(eid, n, stride)
                }
            }
            IrTy::Struct(si) => {
                let fields = self.m.structs[si as usize].fields.clone();
                let mut member_ids = Vec::new();
                for f in &fields {
                    member_ids.push(self.ty(f.ty));
                }
                let id = self.b.id();
                let mut words = vec![id];
                words.extend_from_slice(&member_ids);
                spv_inst(&mut self.b.globals, OP_TYPE_STRUCT, &words);
                let offsets = ir_struct_offsets(self.m, si);
                for (k, f) in fields.iter().enumerate() {
                    self.member_layout(id, k as u32, f.ty, offsets[k]);
                }
                id
            }
            IrTy::Texture(tt) => {
                let f = self.b.type_f32();
                let (dim, depth, arrayed) = image_shape(tt);
                if dim == DIM_CUBE && arrayed {
                    self.b.capability(CAP_SAMPLED_CUBE_ARRAY);
                }
                let image = self.b.type_image(f, dim, depth, arrayed);
                // a video texture is a combined image sampler (its sampler is the binding's own:
                // a decoder's picture is sampled through its format's Y'CbCr conversion)
                if matches!(tt, TextureType::TextureVideo) { self.b.type_sampled_image(image) } else { image }
            }
            IrTy::Sampler(_) => self.b.type_sampler(),
        };
        self.ty_ids[t as usize] = id;
        id
    }

    fn scalar(&mut self, s: IrScalar) -> u32 {
        match s {
            IrScalar::Bool => self.b.type_bool(),
            IrScalar::F32 => self.b.type_f32(),
            IrScalar::F16 => self.b.type_f16(),
            IrScalar::I32 => self.b.type_i32(),
            IrScalar::I8 | IrScalar::U8 | IrScalar::I16 | IrScalar::U16 | IrScalar::BF16
            | IrScalar::I64 | IrScalar::U64 => {
                self.b.capability(match s.width() {
                    1 => CAP_INT8,
                    2 => CAP_INT16,
                    _ => CAP_INT64,
                });
                self.b.intern_type(OP_TYPE_INT, &[8 * s.width(), u32::from(s.is_signed())])
            }
            IrScalar::U32 => self.b.type_u32(),
        }
    }

    fn matrix(&self, ty: TyId) -> Result<CooperativeMatrix,String> {
        match *self.m.get(ty) { IrTy::CooperativeMatrix(cm) => Ok(cm), _ => err("expected a cooperative matrix") }
    }

    fn cm_elem(s: CooperativeScalar) -> TyId {
        if s.is_float() { TY_F32 } else if s.is_signed() { TY_I32 } else { TY_U32 }
    }

    fn shared_words(&mut self, groups: u32, per_group: u32) -> Result<u32, String> {
        if per_group == 0 { return Ok(0) }
        let uint = self.b.type_u32();
        let arr = self.b.type_array_unlaid(uint, groups.checked_mul(per_group).ok_or("cooperative staging size overflow")?);
        let ptr = self.b.type_pointer(SC_WORKGROUP, arr);
        Ok(self.b.global_variable(ptr, SC_WORKGROUP, 0))
    }

    fn sg_builtin(&mut self, builtin: u32) -> u32 {
        self.b.capability(CAP_GROUP_NON_UNIFORM);
        self.compute_builtin(builtin, TY_U32)
    }

    fn sg_barrier(&mut self) {
        let scope = self.b.const_u32(SCOPE_SUBGROUP);
        let sem = self.b.const_u32(SEMANTICS_ACQUIRE_RELEASE | SEMANTICS_WORKGROUP_MEMORY);
        self.emit(OP_CONTROL_BARRIER, &[scope, scope, sem]);
    }

    fn cm_coords(&mut self, cm: CooperativeMatrix, lane: u32, i: u32) -> (u32,u32) {
        let r0 = self.uint_imm(OP_SHIFT_RIGHT_LOGICAL, lane, 2);
        let q = self.uint_imm(OP_BITWISE_AND, lane, 3);
        let col0 = self.uint_imm(OP_I_MUL, q, 2);
        let last = self.uint_imm(OP_BITWISE_AND, i, 1);
        let col0 = self.ins(OP_I_ADD, TY_U32, &[col0,last]);
        let tile = self.uint_imm(OP_SHIFT_RIGHT_LOGICAL, i, if cm.rows == 8 {1} else {2});
        let cb = self.uint_imm(OP_U_MOD, tile, cm.cols/8);
        let off = self.uint_imm(OP_I_MUL,cb,8);
        let col = self.ins(OP_I_ADD, TY_U32, &[col0,off]);
        if cm.rows == 8 { return (r0,col) }
        let rb = self.uint_imm(OP_U_DIV,tile,cm.cols/8);
        let off = self.uint_imm(OP_I_MUL,rb,16);
        let row = self.ins(OP_I_ADD,TY_U32,&[r0,off]);
        let half = self.uint_imm(OP_BITWISE_AND,i,2);
        let off = self.uint_imm(OP_I_MUL, half,4);
        (self.ins(OP_I_ADD,TY_U32,&[row,off]),col)
    }

    fn tile_offset(&mut self, cm: CooperativeMatrix, lane: u32, i: u32) -> u32 {
        let idx = self.b.const_u32(i);
        let (r,c) = self.cm_coords(cm,lane,idx);
        let row = self.uint_imm(OP_I_MUL,r,cm.cols);
        self.ins(OP_I_ADD,TY_U32,&[row,c])
    }

    fn scratch_base(&mut self, words: u32) -> u32 {
        let sg = self.sg_builtin(BUILTIN_SUBGROUP_ID);
        self.uint_imm(OP_I_MUL,sg,words)
    }

    fn word_at(&mut self, var: u32, base: u32, offset: u32) -> Ptr {
        let idx = self.ins(OP_I_ADD,TY_U32,&[base,offset]);
        let pt = self.ptr_ty(SC_WORKGROUP,TY_U32);
        Ptr {id:self.ins_id(OP_ACCESS_CHAIN,pt,&[var,idx]), ty:TY_U32, sc:SC_WORKGROUP}
    }

    fn half_word(&mut self, value: u32) -> u32 {
        let vt = self.vec_id(IrScalar::F32,2);
        let pair = self.ins_id(OP_COMPOSITE_CONSTRUCT,vt,&[value,value]);
        let uint = self.b.type_u32();
        let both = self.ext_id(GL_PACK_HALF_2X16,uint,&[pair]);
        self.uint_imm(OP_BITWISE_AND,both,0xffff)
    }

    fn cm_decode(&mut self, word: u32, s: CooperativeScalar) -> u32 {
        use CooperativeScalar as S;
        match s {
            S::U32 => word,
            S::F32 | S::TF32 | S::I32 => self.ins(OP_BITCAST,Self::cm_elem(s),&[word]),
            S::F16 | S::F8E5M2 => {
                let word = if s == S::F8E5M2 { self.uint_imm(OP_SHIFT_LEFT_LOGICAL,word,8) } else { word };
                let pair = self.vec_id(IrScalar::F32,2);
                let both = self.ext_id(GL_UNPACK_HALF_2X16,pair,&[word]);
                self.ins(OP_COMPOSITE_EXTRACT,TY_F32,&[both,0])
            }
            S::BF16 => {
                let bits = self.uint_imm(OP_SHIFT_LEFT_LOGICAL,word,16);
                self.ins(OP_BITCAST,TY_F32,&[bits])
            }
            S::I8 => {
                let signed = self.ins(OP_BITCAST,TY_I32,&[word]);
                let zero = self.b.const_u32(0);
                let eight = self.b.const_u32(8);
                self.ins(OP_BIT_FIELD_S_EXTRACT,TY_I32,&[signed,zero,eight])
            }
            S::U8 => self.uint_imm(OP_BITWISE_AND,word,255),
            S::F8E4M3 | S::F4E2M1 => {
                let bits = self.unpack_quant_bits(word,s.bits());
                self.ins(OP_BITCAST,TY_F32,&[bits])
            }
        }
    }

    fn cm_encode(&mut self, value: u32, s: CooperativeScalar) -> u32 {
        use CooperativeScalar as S;
        match s {
            S::U32 | S::U8 => value,
            S::F32 | S::TF32 | S::I32 | S::I8 => self.ins(OP_BITCAST,TY_U32,&[value]),
            S::BF16 => self.bf16_word(value,1,true),
            S::F16 => self.half_word(value),
            S::F4E2M1 | S::F8E4M3 => self.pack_quant_lane(value,s.bits()),
            S::F8E5M2 => {
                let h = self.half_word(value);
                let top = self.uint_imm(OP_SHIFT_RIGHT_LOGICAL,h,8);
                let odd = self.uint_imm(OP_BITWISE_AND,top,1);
                let bias = self.uint_imm(OP_I_ADD,odd,127);
                let rounded = self.ins(OP_I_ADD,TY_U32,&[h,bias]);
                self.uint_imm(OP_SHIFT_RIGHT_LOGICAL,rounded,8)
            }
        }
    }

    fn cm_quantize(&mut self, value: u32, s: CooperativeScalar) -> u32 {
        if s.bits() == 32 { value } else {
            let word = self.cm_encode(value,s);
            self.cm_decode(word,s)
        }
    }

    fn matrix_mem(&mut self, place: ExprId, stride: ExprId, layout: ExprId) -> Result<MatrixMemory,String> {
        let ExprKind::Index(base,index) = self.func().exprs[place as usize].kind else { return err("matrix memory requires an indexed array") };
        let ExprKind::Global(g) = self.func().exprs[base as usize].kind else { return err("matrix memory requires a global array") };
        let elem = self.ety(place);
        let array_stride = ir_array_stride(self.m,elem);
        let storage = self.scalar_of(elem);
        let sc = self.global_sc(g);
        let (base,start) = if sc == SC_WORKGROUP {
            let i = self.value(index)?;
            (self.global_var(g),self.convert(i,self.ety(index),TY_U32)?)
        } else {
            let ptr = self.place(place)?;
            (self.ins(OP_CONVERT_PTR_TO_U,TY_U64,&[ptr.id]),0)
        };
        let value = self.value(stride)?;
        let value = self.convert(value,self.ety(stride),if sc == SC_WORKGROUP { TY_U32 } else { TY_U64 })?;
        let stride = if sc == SC_WORKGROUP { self.uint_imm(OP_I_MUL,value,array_stride) } else {
            let bytes = self.const_bits(IrScalar::U64,u64::from(array_stride));
            self.ins(OP_I_MUL,TY_U64,&[value,bytes])
        };
        let column_major = matches!(self.func().exprs[layout as usize].kind,ExprKind::Lit(IrLit::I32(1) | IrLit::U32(1)));
        Ok(MatrixMemory {base,sc,start,stride,array_stride,vector:self.lanes(elem)>1,storage,column_major})
    }

    /// The scalar storage element at a byte displacement. A vector workgroup
    /// array requires separate array and vector indices in its access chain.
    fn matrix_unit(&mut self, mem: MatrixMemory, offset: u32) -> Ptr {
        let ty = mem.storage.ty_id();
        if mem.sc == SC_WORKGROUP {
            let elem = self.uint_imm(OP_U_DIV,offset,mem.array_stride);
            let idx = self.ins(OP_I_ADD,TY_U32,&[mem.start,elem]);
            if mem.vector {
                let within = self.uint_imm(OP_U_MOD,offset,mem.array_stride);
                let lane = self.uint_imm(OP_U_DIV,within,mem.storage.width());
                self.access_chain(mem.sc,ty,&[mem.base,idx,lane])
            } else { self.access_chain(mem.sc,ty,&[mem.base,idx]) }
        } else {
            let mask = self.const_bits(IrScalar::U64,!(u64::from(mem.storage.width())-1));
            let aligned = self.ins(OP_BITWISE_AND,TY_U64,&[offset,mask]);
            let pt = self.ptr_ty(mem.sc,ty);
            Ptr { id:self.ins_id(OP_CONVERT_U_TO_PTR,pt,&[aligned]), sc:mem.sc, ty }
        }
    }

    fn cm_cas_bits(&mut self, ptr: Ptr, val: u32, shift: u32, bits: u32) -> Result<(),String> {
        if ptr.ty != TY_U32 && ptr.ty != TY_I32 { return err("packed matrix stores require a 32-bit integer backing word"); }
        let uint = self.ty(TY_U32);
        let t = self.ty(ptr.ty);
        let scope = self.b.const_u32(if ptr.sc == SC_WORKGROUP {SCOPE_WORKGROUP} else {SCOPE_DEVICE});
        let sem = self.b.const_u32(0);
        let entry = self.f.label;
        let old = self.ins_id(OP_ATOMIC_LOAD,t,&[ptr.id,scope,sem]);
        let header = self.b.id();
        let retry = self.b.id();
        let merge = self.b.id();
        let seen = self.b.id();
        self.branch(header);
        self.label(header);
        let old = self.ins_id(OP_PHI,t,&[old,entry,seen,retry]);
        let raw = if t != uint {self.ins_id(OP_BITCAST,uint,&[old])} else {old};
        let width = self.b.const_u32(bits);
        let next = self.ins_id(OP_BIT_FIELD_INSERT,uint,&[raw,val,shift,width]);
        let next = if t != uint {self.ins_id(OP_BITCAST,t,&[next])} else {next};
        self.emit(OP_ATOMIC_COMPARE_EXCHANGE,&[t,seen,ptr.id,scope,sem,sem,next,old]);
        let done = self.ins(OP_I_EQUAL,TY_BOOL,&[seen,old]);
        self.emit(OP_LOOP_MERGE,&[merge,retry,0]);
        self.emit(OP_BRANCH_CONDITIONAL,&[done,merge,retry]);
        self.label(retry);
        self.branch(header);
        self.label(merge);
        Ok(())
    }

    fn matrix_io(&mut self, op: Builtin, ty: TyId, args: &[ExprId]) -> Result<u32,String> {
        let store = op == Builtin::CooperativeStore;
        let cm = self.matrix(if store { self.ety(args[1]) } else {ty})?;
        let mem = self.matrix_mem(args[0],args[1+usize::from(store)],args[2+usize::from(store)])?;
        let matrix = if store {self.value(args[1])?} else {0};
        let bits = cm.scalar.bits();
        let unit_bits = mem.storage.width()*8;
        if unit_bits > 32 {return err("matrix backing elements must be at most 32 bits")}
        let lane = self.sg_builtin(BUILTIN_SUBGROUP_LOCAL_INVOCATION_ID);
        let et = Self::cm_elem(cm.scalar);
        let mut vals = Vec::new();
        let mut i = 0;
        while i < cm.rows*cm.cols/32 {
            let idx = self.b.const_u32(i);
            let (r,c) = self.cm_coords(cm,lane,idx);
            let (outer,inner) = if mem.column_major {(c,r)} else {(r,c)};
            let byte = self.uint_imm(OP_I_MUL,inner,bits);
            let byte = self.uint_imm(OP_U_DIV,byte,8);
            let address_ty = if mem.sc == SC_WORKGROUP {TY_U32} else {TY_U64};
            let outer = self.convert(outer,TY_U32,address_ty)?;
            let inner_byte = self.convert(byte,TY_U32,address_ty)?;
            let row = self.ins(OP_I_MUL,address_ty,&[outer,mem.stride]);
            let off = self.ins(OP_I_ADD,address_ty,&[row,inner_byte]);
            let address = if mem.sc == SC_WORKGROUP {off} else {self.ins(OP_I_ADD,TY_U64,&[mem.base,off])};
            let pair = store && !mem.column_major && bits == 16 && unit_bits == 32;
            let stored_bits = if pair {32} else {bits};
            let mut word = if store {
                let x = self.ins(OP_COMPOSITE_EXTRACT,et,&[matrix,i]);
                let lo = self.cm_encode(x,cm.scalar);
                if pair {
                    let y = self.ins(OP_COMPOSITE_EXTRACT,et,&[matrix,i+1]);
                    let hi = self.cm_encode(y,cm.scalar);
                    let hi = self.uint_imm(OP_SHIFT_LEFT_LOGICAL,hi,16);
                    self.ins(OP_BITWISE_OR,TY_U32,&[lo,hi])
                } else {lo}
            } else {self.b.const_u32(0)};
            for bit in (0..stored_bits).step_by(unit_bits as usize) {
                let at = if bit == 0 {address} else {
                    let add = self.const_bits(if address_ty == TY_U32 {IrScalar::U32} else {IrScalar::U64},u64::from(bit/8));
                    self.ins(OP_I_ADD,address_ty,&[address,add])
                };
                let ptr = self.matrix_unit(mem,at);
                let unsigned = match unit_bits {8=>TY_U8,16=>TY_U16,_=>TY_U32};
                if stored_bits < unit_bits {
                    let byte = self.convert(at,address_ty,TY_U32)?;
                    let byte = self.uint_imm(OP_BITWISE_AND,byte,unit_bits/8-1);
                    let mut shift = self.uint_imm(OP_SHIFT_LEFT_LOGICAL,byte,3);
                    if bits == 4 {
                        let odd = self.uint_imm(OP_BITWISE_AND,inner,1);
                        let nib = self.uint_imm(OP_I_MUL,odd,4);
                        shift = self.ins(OP_I_ADD,TY_U32,&[shift,nib]);
                    }
                    if store { self.cm_cas_bits(ptr,word,shift,bits)?; continue }
                    let data = self.load(ptr);
                    let u = if self.ty(ptr.ty) == self.ty(unsigned) {data} else {self.ins(OP_BITCAST,unsigned,&[data])};
                    let u = self.convert(u,unsigned,TY_U32)?;
                    let width = self.b.const_u32(bits);
                    word = self.ins(OP_BIT_FIELD_U_EXTRACT,TY_U32,&[u,shift,width]);
                } else if store {
                    let u = if bit == 0 {word} else {self.uint_imm(OP_SHIFT_RIGHT_LOGICAL,word,bit)};
                    let u = self.convert(u,TY_U32,unsigned)?;
                    let x = if self.ty(ptr.ty) == self.ty(unsigned) {u} else {self.ins(OP_BITCAST,ptr.ty,&[u])};
                    self.store_ptr(ptr,x);
                } else {
                    let x = self.load(ptr);
                    let u = if self.ty(ptr.ty) == self.ty(unsigned) {x} else {self.ins(OP_BITCAST,unsigned,&[x])};
                    let u = self.convert(u,unsigned,TY_U32)?;
                    if bit == 0 { word = u; } else {
                        let part = self.uint_imm(OP_SHIFT_LEFT_LOGICAL,u,bit);
                        word = self.ins(OP_BITWISE_OR,TY_U32,&[word,part]);
                    }
                }
            }
            if !store {vals.push(self.cm_decode(word,cm.scalar));}
            i += if pair {2} else {1};
        }
        Ok(if store {0} else {self.ins(OP_COMPOSITE_CONSTRUCT,ty,&vals)})
    }

    /// Expose native fragments in the same lane order as the software tiles.
    /// The final barrier lets the next operation immediately reuse scratch.
    fn lane_values(&mut self, cm: CooperativeMatrix, value: u32) -> Result<Vec<u32>, String> {
        let et = Self::cm_elem(cm.scalar);
        let len = cm.rows*cm.cols/32;
        if self.fallback {
            return Ok((0..len).map(|i| self.ins(OP_COMPOSITE_EXTRACT,et,&[value,i])).collect())
        }
        let bits = cm.scalar.bits();
        if bits < 16 { return err("native cooperative matrix lane operations require at least 16-bit components"); }
        let base = self.scratch_base(self.scratch_words);
        let lane = self.sg_builtin(BUILTIN_SUBGROUP_LOCAL_INVOCATION_ID);
        let row_major = self.b.const_u32(0);
        let ptr = self.word_at(self.scratch,base,row_major);
        let stride = self.b.const_u32(cm.cols * bits/32);
        self.emit(OP_COOPERATIVE_MATRIX_STORE_KHR,&[ptr.id,value,row_major,stride,self.shared_memory_access(ptr)]);
        self.sg_barrier();
        let values = (0..len).map(|i| {
            let at = self.tile_offset(cm,lane,i);
            let at = self.uint_imm(OP_U_DIV,at,32/bits);
            let ptr = self.word_at(self.scratch,base,at);
            let word = self.load(ptr);
            let word = if bits < 32 {self.uint_bits(word,(i%(32/bits))*bits,bits)} else {word};
            self.cm_decode(word,cm.scalar)
        }).collect();
        self.sg_barrier();
        Ok(values)
    }

    fn from_lane_values(&mut self, ty: TyId, cm: CooperativeMatrix, values: &[u32]) -> Result<u32, String> {
        if self.fallback { return Ok(self.ins(OP_COMPOSITE_CONSTRUCT,ty,values)) }
        let bits = cm.scalar.bits();
        if bits < 16 { return err("native cooperative matrix lane operations require at least 16-bit components"); }
        let base = self.scratch_base(self.scratch_words);
        let lane = self.sg_builtin(BUILTIN_SUBGROUP_LOCAL_INVOCATION_ID);
        let packed = 32/bits;
        for (i,chunk) in values.chunks_exact(packed as usize).enumerate() {
            let mut word = self.cm_encode(chunk[0],cm.scalar);
            for (j,&v) in chunk.iter().enumerate().skip(1) {
                let v = self.cm_encode(v,cm.scalar);
                let hi = self.uint_imm(OP_SHIFT_LEFT_LOGICAL,v,bits*j as u32);
                word = self.ins(OP_BITWISE_OR,TY_U32,&[word,hi]);
            }
            let off = self.tile_offset(cm,lane,i as u32*packed);
            let off = self.uint_imm(OP_U_DIV,off,packed);
            let p = self.word_at(self.scratch,base,off);
            self.store_ptr(p,word);
        }
        self.sg_barrier();
        let zero = self.b.const_u32(0);
        let ptr = self.word_at(self.scratch,base,zero);
        let stride = self.b.const_u32(cm.cols / packed);
        let result = self.ins(OP_COOPERATIVE_MATRIX_LOAD_KHR,ty,&[ptr.id,zero,stride,self.shared_memory_access(ptr)]);
        self.sg_barrier();
        Ok(result)
    }

    fn matrix_elements(&mut self, op: Builtin, ty: TyId, args: &[ExprId]) -> Result<u32,String> {
        use Builtin::*;
        let cm = self.matrix(self.ety(args[0]))?;
        let et = Self::cm_elem(cm.scalar);
        if matches!(op, CooperativeLen | CooperativeRowOf | CooperativeColOf) {
            if op == CooperativeLen { return Ok(self.b.const_u32(cm.rows*cm.cols/32)) }
            let lane = self.sg_builtin(BUILTIN_SUBGROUP_LOCAL_INVOCATION_ID);
            let i = self.value(args[1])?;
            let (r,c) = self.cm_coords(cm,lane,i);
            return Ok(if op == CooperativeRowOf {r} else {c})
        }
        let v = self.value(args[0])?;
        let mut vals = self.lane_values(cm,v)?;
        match op {
            CooperativeGet | CooperativeSet => {
                let index = self.value(args[1])?;
                let val = if op == CooperativeSet {
                    let v = self.value(args[2])?;
                    self.convert(v,self.ety(args[2]),et)?
                } else {vals[0]};
                let mut selected = vals[0];
                for (i,x) in vals.iter_mut().enumerate() {
                    let k = self.b.const_u32(i as u32);
                    let eq = self.ins(OP_I_EQUAL,TY_BOOL,&[index,k]);
                    if op == CooperativeSet { *x = self.ins(OP_SELECT,et,&[eq,val,*x]); }
                    else { selected = self.ins(OP_SELECT,et,&[eq,*x,selected]); }
                }
                if op == CooperativeGet { return self.convert(selected,et,ty) }
            }
            CooperativeScale => {
                let scale = self.value(args[1])?;
                let scale = self.convert(scale,self.ety(args[1]),et)?;
                for x in &mut vals {
                    let val = self.ins(if cm.scalar.is_float() {OP_F_MUL} else {OP_I_MUL},et,&[*x,scale]);
                    *x = self.cm_quantize(val,cm.scalar);
                }
            }
            CooperativeRowMax | CooperativeRowSum | CooperativeRowScale => {
                let mut pair = if args.len() == 2 {
                    let v = self.value(args[1])?;
                    [0,1].map(|i| self.ins(OP_COMPOSITE_EXTRACT,TY_F32,&[v,i]))
                } else {[self.b.const_f32(0.0);2]};
                let ft = self.b.type_f32();
                for (i,x) in vals.iter_mut().enumerate() {
                    let row = &mut pair[i/2%2];
                    match op {
                        CooperativeRowScale => *x = self.ins(OP_F_MUL,TY_F32,&[*x,*row]),
                        CooperativeRowSum => *row = self.ins(OP_F_ADD,TY_F32,&[*row,*x]),
                        _ => *row = self.ext_id(GL_F_MAX,ft,&[*row,*x]),
                    }
                }
                if op != CooperativeRowScale {
                    self.b.capability(CAP_GROUP_NON_UNIFORM_SHUFFLE);
                    let scope = self.b.const_u32(SCOPE_SUBGROUP);
                    for d in [1,2] {
                        let d = self.b.const_u32(d);
                        for x in &mut pair {
                            let peer = self.ins(OP_GROUP_NON_UNIFORM_SHUFFLE_XOR,TY_F32,&[scope,*x,d]);
                            *x = if op == CooperativeRowSum {self.ins(OP_F_ADD,TY_F32,&[*x,peer])}
                                else {self.ext_id(GL_F_MAX,ft,&[*x,peer])};
                        }
                    }
                    return Ok(self.ins(OP_COMPOSITE_CONSTRUCT,ty,&pair))
                }
            }
            CooperativeRepackCToA => {
                let dst = self.matrix(ty)?;
                if self.fallback {for x in &mut vals { *x = self.cm_quantize(*x,dst.scalar); }}
                return self.from_lane_values(ty,dst,&vals)
            }
            _ => return err("invalid cooperative element operation"),
        }
        self.from_lane_values(ty,cm,&vals)
    }

    fn fallback_mma(&mut self, ty: TyId, args: &[ExprId]) -> Result<u32,String> {
        let lane = self.sg_builtin(BUILTIN_SUBGROUP_LOCAL_INVOCATION_ID);
        let a = self.matrix(self.ety(args[0]))?;
        let c = self.matrix(ty)?;
        let et = Self::cm_elem(c.scalar);
        let mut bases = [0;2];
        for i in 0..2 {
            let cm = self.matrix(self.ety(args[i]))?;
            let v = self.value(args[i])?;
            let vals = self.lane_values(cm,v)?;
            let base = self.scratch_base(self.stage_words[i]);
            bases[i] = base;
            for (j,x) in vals.into_iter().enumerate() {
                let bits = if Self::cm_elem(cm.scalar) == TY_U32 {x} else {self.ins(OP_BITCAST,TY_U32,&[x])};
                let offset = self.tile_offset(cm,lane,j as u32);
                let p = self.word_at(self.stage_tiles[i],base,offset);
                self.store_ptr(p,bits);
            }
        }
        self.sg_barrier();
        let accum = self.value(args[2])?;
        let mut vals = self.lane_values(c,accum)?;
        let zero = self.b.const_u32(0);
        let one = self.b.const_u32(1);
        let depth = self.b.const_u32(a.cols);
        let t = self.ty(et);
        let scaled = if args.len() == 6 {
            Some((self.value(args[3])?,self.value(args[4])?,matches!(self.func().exprs[args[5] as usize].kind,ExprKind::Lit(IrLit::U32(1)))))
        } else {None};
        for (i,x) in vals.iter_mut().enumerate() {
            let idx = self.b.const_u32(i as u32);
            let (row,col) = self.cm_coords(c,lane,idx);
            let row_base = self.uint_imm(OP_I_MUL,row,a.cols);
            let scales = scaled.map(|(sa,sb,nv)| {
                let scope = self.b.const_u32(SCOPE_SUBGROUP);
                self.b.capability(CAP_GROUP_NON_UNIFORM_SHUFFLE);
                let mut row_scale = |v, r| {
                    let lo = self.uint_imm(OP_BITWISE_AND,r,7);
                    let lo = self.uint_imm(OP_I_MUL,lo,4);
                    let hi = self.uint_imm(OP_SHIFT_RIGHT_LOGICAL,r,3);
                    let src = self.ins(OP_I_ADD,TY_U32,&[lo,hi]);
                    self.ins(OP_GROUP_NON_UNIFORM_SHUFFLE,TY_U32,&[scope,v,src])
                };
                (row_scale(sa,row),row_scale(sb,col),nv)
            });
            let entry = self.f.label;
            let (header,body,cont,merge) = (self.b.id(),self.b.id(),self.b.id(),self.b.id());
            let next_k = self.b.id();
            let next_x = self.b.id();
            self.branch(header);
            self.label(header);
            let k = self.ins(OP_PHI,TY_U32,&[zero,entry,next_k,cont]);
            let final_sum = self.ins(OP_PHI,et,&[*x,entry,next_x,cont]);
            let active = self.ins(OP_U_LESS_THAN,TY_BOOL,&[k,depth]);
            self.emit(OP_LOOP_MERGE,&[merge,cont,0]);
            self.emit(OP_BRANCH_CONDITIONAL,&[active,body,merge]);
            self.label(body);
            let ai = self.ins(OP_I_ADD,TY_U32,&[row_base,k]);
            let br = self.uint_imm(OP_I_MUL,k,c.cols);
            let bi = self.ins(OP_I_ADD,TY_U32,&[br,col]);
            let mut operands = [0;2];
            for (j,at) in [ai,bi].into_iter().enumerate() {
                let ptr = self.word_at(self.stage_tiles[j],bases[j],at);
                let bits = self.load(ptr);
                operands[j] = if et == TY_U32 {bits} else {self.ins(OP_BITCAST,et,&[bits])};
            }
            if let Some((sa,sb,nv)) = scales {
                let block = self.uint_imm(OP_U_DIV,k,if nv {16} else {32});
                let shift = self.uint_imm(OP_I_MUL,block,8);
                for (operand,s) in operands.iter_mut().zip([sa,sb]) {
                    let bits = self.ins(OP_SHIFT_RIGHT_LOGICAL,TY_U32,&[s,shift]);
                    let bits = self.uint_imm(OP_BITWISE_AND,bits,255);
                    let f = if nv {self.unpack_quant_bits(bits,8)} else {self.uint_imm(OP_SHIFT_LEFT_LOGICAL,bits,23)};
                    let scale = self.ins(OP_BITCAST,TY_F32,&[f]);
                    *operand = self.ins(OP_F_MUL,TY_F32,&[*operand,scale]);
                }
            }
            let sum = if c.scalar.is_float() {self.ext_id(GL_FMA,t,&[operands[0],operands[1],final_sum])} else {
                let product = self.ins(OP_I_MUL,et,&operands);
                self.ins(OP_I_ADD,et,&[final_sum,product])
            };
            self.branch(cont);
            self.label(cont);
            let uint = self.b.type_u32();
            self.emit(OP_I_ADD,&[uint,next_k,k,one]);
            self.emit(OP_COPY_OBJECT,&[t,next_x,sum]);
            self.branch(header);
            self.label(merge);
            // The header phi dominates the loop exit, including a zero-trip loop.
            *x = self.cm_quantize(final_sum,c.scalar);
        }
        self.sg_barrier();
        Ok(self.ins(OP_COMPOSITE_CONSTRUCT,ty,&vals))
    }

    fn cooperative_scalar(&mut self, s: CooperativeScalar) -> u32 {
        match s {
            CooperativeScalar::F16 => self.b.type_f16(),
            CooperativeScalar::BF16 => {
                self.b.capability(CAP_BFLOAT16_COOPERATIVE_MATRIX_KHR);
                self.b.type_bf16()
            }
            CooperativeScalar::F32 | CooperativeScalar::TF32 | CooperativeScalar::F8E4M3
            | CooperativeScalar::F8E5M2 | CooperativeScalar::F4E2M1 => self.b.type_f32(),
            CooperativeScalar::I32 => self.b.type_i32(),
            CooperativeScalar::U32 => self.b.type_u32(),
            CooperativeScalar::I8 | CooperativeScalar::U8 => {
                self.b.capability(CAP_INT8);
                self.b.intern_type(OP_TYPE_INT, &[8, u32::from(s.is_signed())])
            }
        }
    }

    fn cooperative_component_value(&mut self, e: ExprId, s: CooperativeScalar) -> Result<u32, String> {
        let v = self.value(e)?;
        let from = self.ety(e);
        let target = match s {
            CooperativeScalar::F16 => TY_F16,
            CooperativeScalar::F32 | CooperativeScalar::BF16 | CooperativeScalar::TF32
            | CooperativeScalar::F8E4M3 | CooperativeScalar::F8E5M2 | CooperativeScalar::F4E2M1 => TY_F32,
            CooperativeScalar::I8 | CooperativeScalar::I32 => TY_I32,
            CooperativeScalar::U8 | CooperativeScalar::U32 => TY_U32,
        };
        let v = self.convert(v, from, target)?;
        if s == CooperativeScalar::BF16 {
            let t = self.cooperative_scalar(s);
            return Ok(self.ins_id(OP_F_CONVERT, t, &[v]));
        }
        if matches!(s, CooperativeScalar::I8 | CooperativeScalar::U8) {
            let t = self.cooperative_scalar(s);
            return Ok(self.ins_id(if s.is_signed() { OP_S_CONVERT } else { OP_U_CONVERT }, t, &[v]));
        }
        Ok(v)
    }

    /// naga back/spv/writer.rs `decorate_struct_member`: Offset, and
    /// ColMajor + MatrixStride on matrices (also inside arrays).
    fn member_layout(&mut self, id: u32, index: u32, ty: TyId, offset: u32) {
        self.b.member_decorate(id, index, DECO_OFFSET, &[offset]);
        let mut inner = ty;
        while let IrTy::Array(e, _) = self.m.get(inner) {
            inner = *e;
        }
        if let IrTy::Mat(_, r) = self.m.get(inner) {
            let stride = if *r == 2 { 8 } else { 16 };
            self.b.member_decorate(id, index, DECO_COL_MAJOR, &[]);
            self.b.member_decorate(id, index, DECO_MATRIX_STRIDE, &[stride]);
        }
    }

    fn ptr_ty(&mut self, sc: u32, t: TyId) -> u32 {
        let base = self.ty(t);
        self.b.type_pointer(sc, base)
    }

    fn lanes(&self, t: TyId) -> u32 {
        self.m.lanes(t)
    }

    fn scalar_of(&self, t: TyId) -> IrScalar {
        self.m.scalar_of(t).unwrap_or(IrScalar::F32)
    }

    fn vec_id(&mut self, s: IrScalar, n: u32) -> u32 {
        let c = self.scalar(s);
        if n == 1 {
            c
        } else {
            self.b.type_vector(c, n)
        }
    }

    // ---- instructions ----

    fn emit(&mut self, op: u32, operands: &[u32]) {
        spv_inst(&mut self.f.body, op, operands);
    }

    /// `op type result args...` with a raw type id.
    fn ins_id(&mut self, op: u32, ty_id: u32, args: &[u32]) -> u32 {
        let id = self.b.id();
        let mut words = Vec::with_capacity(args.len() + 2);
        words.push(ty_id);
        words.push(id);
        words.extend_from_slice(args);
        spv_inst(&mut self.f.body, op, &words);
        // precise math: no float op may fuse with its neighbours (a*b+c stays two roundings)
        if self.precise && matches!(op, OP_F_NEGATE | OP_F_ADD | OP_F_SUB | OP_F_MUL | OP_F_DIV | OP_F_REM | OP_VECTOR_TIMES_SCALAR
            | OP_MATRIX_TIMES_SCALAR | OP_VECTOR_TIMES_MATRIX | OP_MATRIX_TIMES_VECTOR | OP_MATRIX_TIMES_MATRIX | OP_OUTER_PRODUCT | OP_DOT)
        {
            self.b.decorate(id, DECO_NO_CONTRACTION, &[]);
        }
        id
    }

    fn ins(&mut self, op: u32, ty: TyId, args: &[u32]) -> u32 {
        let t = self.ty(ty);
        self.ins_id(op, t, args)
    }

    fn ext_id(&mut self, gl: u32, ty_id: u32, args: &[u32]) -> u32 {
        let mut words = Vec::with_capacity(args.len() + 2);
        words.push(self.b.glsl_ext);
        words.push(gl);
        words.extend_from_slice(args);
        self.ins_id(OP_EXT_INST, ty_id, &words)
    }

    fn label(&mut self, id: u32) {
        self.emit(OP_LABEL, &[id]);
        self.f.label = id;
        self.f.open = true;
    }

    fn branch(&mut self, target: u32) {
        self.emit(OP_BRANCH, &[target]);
        self.f.open = false;
    }

    fn local_var(&mut self, ty: TyId) -> u32 {
        let p = self.ptr_ty(SC_FUNCTION, ty);
        let id = self.b.id();
        spv_inst(&mut self.f.vars, OP_VARIABLE, &[p, id, SC_FUNCTION]);
        id
    }

    fn load(&mut self, p: Ptr) -> u32 {
        let shared = self.shared_memory_access(p);
        if self.shared_word_ptrs.contains(&p.id) {
            let word_ty = self.vec_id(IrScalar::U32, self.lanes(p.ty));
            let word = if shared == 0 { self.ins_id(OP_LOAD, word_ty, &[p.id]) }
                else { self.ins_id(OP_LOAD, word_ty, &[p.id, shared]) };
            return self.ins(OP_BITCAST, p.ty, &[word]);
        }
        if p.sc == SC_PHYSICAL_STORAGE_BUFFER {
            let (_, align) = ir_layout(self.m, p.ty);
            return self.ins(OP_LOAD, p.ty, &[p.id, MEMORY_ACCESS_ALIGNED | shared, align]);
        }
        if shared != 0 { return self.ins(OP_LOAD, p.ty, &[p.id, shared]); }
        self.ins(OP_LOAD, p.ty, &[p.id])
    }

    fn shared_memory_access(&self, p: Ptr) -> u32 {
        // Shared accesses must participate in the Vulkan memory model's
        // visibility chains, including scalar copies around matrix loads.
        if self.b.memory_model == 3 && matches!(p.sc, SC_WORKGROUP | SC_PHYSICAL_STORAGE_BUFFER) {
            MEMORY_ACCESS_NON_PRIVATE_POINTER
        } else { 0 }
    }

    fn store_ptr(&mut self, p: Ptr, v: u32) {
        let shared = self.shared_memory_access(p);
        let v = if self.shared_word_ptrs.contains(&p.id) {
            let word_ty = self.vec_id(IrScalar::U32, self.lanes(p.ty));
            self.ins_id(OP_BITCAST, word_ty, &[v])
        } else { v };
        if p.sc == SC_PHYSICAL_STORAGE_BUFFER {
            let (_, align) = ir_layout(self.m, p.ty);
            self.emit(OP_STORE, &[p.id, v, MEMORY_ACCESS_ALIGNED | shared, align]);
        } else if shared != 0 {
            self.emit(OP_STORE, &[p.id, v, shared]);
        } else {
            self.emit(OP_STORE, &[p.id, v]);
        }
    }

    // ---- constants ----

    fn const_bits(&mut self, s: IrScalar, bits: u64) -> u32 {
        let t = self.scalar(s);
        let words = [bits as u32, (bits >> 32) as u32];
        self.b.intern_const(OP_CONSTANT, t, &words[..if s.width() == 8 { 2 } else { 1 }])
    }

    fn const_scalar(&mut self, s: IrScalar, v: f64) -> u32 {
        match s {
            IrScalar::BF16 => self.const_bits(s, bf16_bits(v as f32).into()),
            IrScalar::I8 | IrScalar::I16 | IrScalar::I64 => self.const_bits(s, v as i64 as u64),
            IrScalar::U8 | IrScalar::U16 | IrScalar::U64 => self.const_bits(s, v as u64),
            IrScalar::F32 => self.b.const_f32(v as f32),
            IrScalar::F16 => {
                let t = self.b.type_f16();
                self.b.intern_const(OP_CONSTANT, t, &[f32_to_f16_bits(v as f32)])
            }
            IrScalar::I32 => self.b.const_i32(v as i32),
            IrScalar::U32 => self.b.const_u32(v as u32),
            IrScalar::Bool => self.b.const_bool(v != 0.0),
        }
    }

    /// A constant of a scalar or vector type with every lane `v`.
    fn splat_const(&mut self, s: IrScalar, n: u32, v: f64) -> u32 {
        let c = self.const_scalar(s, v);
        if n <= 1 {
            return c;
        }
        let t = self.vec_id(s, n);
        let parts = vec![c; n as usize];
        self.b.const_composite(t, &parts)
    }

    fn splat(&mut self, s: IrScalar, n: u32, v: u32) -> u32 {
        if n <= 1 {
            return v;
        }
        let t = self.vec_id(s, n);
        let parts = vec![v; n as usize];
        self.ins_id(OP_COMPOSITE_CONSTRUCT, t, &parts)
    }

    // ---- globals ----

    // Each entry emits its own module. Request storage features when a
    // variable or buffer pointer is declared, even for nested aggregates.
    fn storage_capabilities(&mut self, ty: TyId) {
        if ty_has_width(self.m, ty, 1) {
            self.b.capability(CAP_STORAGE_BUFFER_8BIT_ACCESS);
            self.b.extension("SPV_KHR_8bit_storage");
        }
        if ty_has_width(self.m, ty, 2) {
            self.b.capability(CAP_STORAGE_BUFFER_16BIT_ACCESS);
            self.b.extension("SPV_KHR_16bit_storage");
        }
    }

    fn global_sc(&self, g: GlobalId) -> u32 {
        if matches!(self.m.globals[g as usize].kind, IrGlobalKind::Io(IrIo::Storage(_))) {
            return if self.descriptor(g).is_some() { SC_STORAGE_BUFFER } else { SC_PHYSICAL_STORAGE_BUFFER };
        }
        if self.stage == IrStage::Compute {
            match self.m.globals[g as usize].kind {
                IrGlobalKind::Io(IrIo::Uniform) => return SC_PUSH_CONSTANT,
                IrGlobalKind::Io(IrIo::Workgroup) => return SC_WORKGROUP,
                _ => {}
            }
        }
        match self.m.globals[g as usize].kind {
            IrGlobalKind::Io(IrIo::UniformBuffer) | IrGlobalKind::DynUniformBlock | IrGlobalKind::ScopeUniformBlock => SC_UNIFORM,
            IrGlobalKind::InstanceBuffer => SC_STORAGE_BUFFER,
            IrGlobalKind::Io(IrIo::Texture(_)) | IrGlobalKind::XrDepth | IrGlobalKind::Sampler(_) => SC_UNIFORM_CONSTANT,
            _ => SC_PRIVATE,
        }
    }

    fn descriptor(&self, g: GlobalId) -> Option<&'a SpirvResource> {
        self.descriptors.get(g as usize).copied().flatten()
    }

    fn global_var(&mut self, g: GlobalId) -> u32 {
        if self.global_ids[g as usize] != 0 {
            return self.global_ids[g as usize];
        }
        let glob = self.m.globals[g as usize].clone();
        let sc = self.global_sc(g);
        if sc == SC_WORKGROUP {
            self.storage_capabilities(glob.ty);
            // Workgroup memory has no explicit layout: its arrays unstrided.
            let base = match self.m.get(glob.ty).clone() {
                IrTy::Array(e, n) if n > 0 => {
                    let eid = if self.atomic_shared.contains(&g) { self.vec_id(IrScalar::U32, self.lanes(e)) }
                        else { self.ty(e) };
                    self.b.type_array_unlaid(eid, n)
                }
                _ => return self.global_ptr_fallback(g),
            };
            let p = self.b.type_pointer(SC_WORKGROUP, base);
            let id = self.b.global_variable(p, SC_WORKGROUP, 0);
            if self.atomic_shared.contains(&g) { self.shared_word_ptrs.insert(id); }
            self.global_ids[g as usize] = id;
            return id;
        }
        let id = match sc {
            SC_PRIVATE => {
                let p = self.ptr_ty(SC_PRIVATE, glob.ty);
                let t = self.ty(glob.ty);
                let null = self.b.const_null(t);
                let id = self.b.global_variable(p, SC_PRIVATE, null);
                if self.stage == IrStage::Compute && glob.kind == IrGlobalKind::IterCounter {
                    let mut name = vec![id];
                    spv_string(&mut name, ITER_COUNTER_NAME);
                    spv_inst(&mut self.b.debug, OP_NAME, &name);
                }
                id
            }
            SC_UNIFORM | SC_STORAGE_BUFFER => {
                // naga back/spv/writer.rs `write_global_variable`: the
                // buffer's type wrapped in a `Block` struct.
                let inner = self.ty(glob.ty);
                let wrapper = self.b.id();
                spv_inst(&mut self.b.globals, OP_TYPE_STRUCT, &[wrapper, inner]);
                self.b.decorate(wrapper, DECO_BLOCK, &[]);
                self.member_layout(wrapper, 0, glob.ty, 0);
                let p = self.b.type_pointer(sc, wrapper);
                let var = self.b.global_variable(p, sc, 0);
                if sc == SC_STORAGE_BUFFER && glob.kind != IrGlobalKind::Io(IrIo::Storage(true)) {
                    self.b.decorate(var, DECO_NON_WRITABLE, &[]);
                }
                var
            }
            _ => {
                let p = if self.descriptor(g).is_some_and(|r| r.combined) {
                    let image = self.ty(glob.ty);
                    let sampled = self.b.type_sampled_image(image);
                    self.b.type_pointer(SC_UNIFORM_CONSTANT, sampled)
                } else { self.ptr_ty(SC_UNIFORM_CONSTANT, glob.ty) };
                self.b.global_variable(p, SC_UNIFORM_CONSTANT, 0)
            }
        };
        if sc != SC_PRIVATE {
            // a kernel's textures and samplers bind after its storage images
            let (set, binding) = if let Some(r) = self.descriptor(g) { (r.set, r.binding) }
                else if self.stage == IrStage::Compute { (0, crate::shader_ir_compute::kernel_spirv_binding(self.m, Some(g))) }
                else { (0, glob.binding.unwrap_or(0)) };
            self.b.decorate(id, DECO_DESCRIPTOR_SET, &[set]);
            self.b.decorate(id, DECO_BINDING, &[binding]);
        }
        if matches!(glob.kind, IrGlobalKind::ViewId) {
            self.uses_view_index = true;
        }
        self.global_ids[g as usize] = id;
        id
    }

    fn global_ptr(&mut self, g: GlobalId) -> Ptr {
        let sc = self.global_sc(g);
        let ty = self.m.globals[g as usize].ty;
        if sc == SC_PUSH_CONSTANT {
            let (pc, member) = self.push_constant_member(g);
            let sc = self.block_sc();
            let p = self.ptr_ty(sc, ty);
            let k = self.b.const_u32(member);
            let id = self.ins_id(OP_ACCESS_CHAIN, p, &[pc, k]);
            return Ptr { id, ty, sc };
        }
        if sc == SC_PHYSICAL_STORAGE_BUFFER {
            // The buffer's address from the push constants, then its array.
            let (pc, member) = self.push_constant_member(g);
            let writable = self.m.globals[g as usize].kind == IrGlobalKind::Io(IrIo::Storage(true));
            let (wrapper_ptr, _) = self.buffer_pointer_ty(ty, writable);
            let pp = self.b.type_pointer(self.block_sc(), wrapper_ptr);
            let k = self.b.const_u32(member);
            let at = self.ins_id(OP_ACCESS_CHAIN, pp, &[pc, k]);
            let base = self.ins_id(OP_LOAD, wrapper_ptr, &[at]);
            let zero = self.b.const_u32(0);
            let p = self.ptr_ty(sc, ty);
            let id = self.ins_id(OP_ACCESS_CHAIN, p, &[base, zero]);
            return Ptr { id, ty, sc };
        }
        let var = self.global_var(g);
        if sc == SC_UNIFORM || sc == SC_STORAGE_BUFFER {
            let zero = self.b.const_u32(0);
            let p = self.ptr_ty(sc, ty);
            let id = self.ins_id(OP_ACCESS_CHAIN, p, &[var, zero]);
            return Ptr { id, ty, sc };
        }
        Ptr { id: var, ty, sc }
    }

    fn global_ptr_fallback(&mut self, g: GlobalId) -> u32 {
        let ty = self.m.globals[g as usize].ty;
        let p = self.ptr_ty(SC_WORKGROUP, ty);
        let id = self.b.global_variable(p, SC_WORKGROUP, 0);
        self.global_ids[g as usize] = id;
        id
    }

    /// A device buffer's pointer type: PhysicalStorageBuffer pointer to a
    /// `Block` struct wrapping the runtime array `ty`; and that struct.
    fn buffer_pointer_ty(&mut self, ty: TyId, writable: bool) -> (u32, u32) {
        let inner = self.ty(ty);
        // One wrapper struct per array type and access: a read-only
        // buffer's array is NonWritable.
        let wrapper = match self.buffer_wrappers.iter().find(|(t, w, _)| *t == ty && *w == writable) {
            Some((_, _, w)) => *w,
            None => {
                self.b.addressing = ADDRESSING_PHYSICAL_STORAGE_BUFFER_64;
                self.b.capability(CAP_PHYSICAL_STORAGE_BUFFER_ADDRESSES);
                self.b.extension("SPV_KHR_physical_storage_buffer");
                self.storage_capabilities(ty);
                let w = self.b.id();
                spv_inst(&mut self.b.globals, OP_TYPE_STRUCT, &[w, inner]);
                self.b.decorate(w, DECO_BLOCK, &[]);
                self.member_layout(w, 0, ty, 0);
                if !writable {
                    self.b.member_decorate(w, 0, DECO_NON_WRITABLE, &[]);
                }
                self.buffer_wrappers.push((ty, writable, w));
                w
            }
        };
        (self.b.type_pointer(SC_PHYSICAL_STORAGE_BUFFER, wrapper), wrapper)
    }

    /// Where the push-constant block lives: push constants, or the parameter block's buffer.
    fn block_sc(&self) -> u32 {
        if self.param_block.is_some() { SC_STORAGE_BUFFER } else { SC_PUSH_CONSTANT }
    }

    /// The push-constant block variable and the member index of global `g`.
    fn push_constant_member(&mut self, g: GlobalId) -> (u32, u32) {
        let layout = self.compute.clone().unwrap_or_default();
        if self.pc_var == 0 {
            let mut members = Vec::new();
            for slot in &layout.slots {
                let t = match slot.kind {
                    ComputeSlotKind::Buffer { writable } => {
                        let gty = self.m.globals[slot.global as usize].ty;
                        self.buffer_pointer_ty(gty, writable).0
                    }
                    ComputeSlotKind::Param { .. } => {
                        let gty = self.m.globals[slot.global as usize].ty;
                        self.ty(gty)
                    }
                };
                members.push(t);
            }
            for _ in layout.length_slots() { members.push(self.b.type_u32()); }
            let st = self.b.id();
            let mut words = vec![st];
            words.extend_from_slice(&members);
            spv_inst(&mut self.b.globals, OP_TYPE_STRUCT, &words);
            self.b.decorate(st, DECO_BLOCK, &[]);
            for (k, slot) in layout.slots.iter().enumerate() {
                self.b.member_decorate(st, k as u32, DECO_OFFSET, &[slot.offset]);
            }
            for (k, (_, offset)) in layout.length_slots().enumerate() {
                self.b.member_decorate(st, (layout.slots.len() + k) as u32, DECO_OFFSET, &[offset]);
            }
            let sc = self.block_sc();
            let p = self.b.type_pointer(sc, st);
            self.pc_var = self.b.global_variable(p, sc, 0);
            if let Some(binding) = self.param_block {
                self.b.decorate(self.pc_var, DECO_DESCRIPTOR_SET, &[0]);
                self.b.decorate(self.pc_var, DECO_BINDING, &[binding]);
                self.b.decorate(self.pc_var, DECO_NON_WRITABLE, &[]);
            }
        }
        let member = layout.slots.iter().position(|s| s.global == g).unwrap_or(0) as u32;
        (self.pc_var, member)
    }

    /// A compute builtin input (`GlobalInvocationId` ...), loaded.
    fn compute_builtin(&mut self, builtin: u32, ty: TyId) -> u32 {
        let var = match self.builtin_vars.iter().find(|(b, _)| *b == builtin) {
            Some((_, v)) => *v,
            None => {
                let p = self.ptr_ty(SC_INPUT, ty);
                let v = self.b.global_variable(p, SC_INPUT, 0);
                self.b.decorate(v, DECO_BUILT_IN, &[builtin]);
                self.interface.push(v);
                self.builtin_vars.push((builtin, v));
                v
            }
        };
        self.ins(OP_LOAD, ty, &[var])
    }

    fn find_global(&self, kind: IrGlobalKind) -> Option<GlobalId> {
        for (i, g) in self.m.globals.iter().enumerate() {
            if g.kind == kind {
                return Some(i as GlobalId);
            }
        }
        None
    }

    // ---- functions ----

    /// The function a call goes to. A function that reads a texture gets its
    /// own copy for every call: PowerVR (test phone) fails pipeline creation
    /// with a bare ERROR_UNKNOWN when one such function of some size (the
    /// Video widget's YUV fetch) is called from two places, and passes when
    /// each call has its own copy. Other functions are emitted once.
    fn fn_id(&mut self, fi: FuncId) -> u32 {
        if self.reads_textures(fi) {
            let id = self.b.id();
            self.queue.push((fi, id));
            return id;
        }
        if self.fn_ids[fi as usize] == 0 {
            self.fn_ids[fi as usize] = self.b.id();
            self.queue.push((fi, self.fn_ids[fi as usize]));
        }
        self.fn_ids[fi as usize]
    }

    fn reads_textures(&mut self, fi: FuncId) -> bool {
        if let Some(r) = self.reads_textures[fi as usize] {
            return r;
        }
        let m = self.m;
        let func = &m.functions[fi as usize];
        let live = live_exprs(func);
        let mut r = false;
        for (i, e) in func.exprs.iter().enumerate() {
            if !live[i] {
                continue;
            }
            r = match &e.kind {
                ExprKind::Sample(_) | ExprKind::TexSize(_) | ExprKind::TexLoad(..) | ExprKind::DepthClip(..)
                | ExprKind::Builtin(Builtin::TextureNumLevels | Builtin::TextureNumLayers, _) => true,
                ExprKind::Call(callee, _) => self.reads_textures(*callee),
                _ => false,
            };
            if r {
                break;
            }
        }
        self.reads_textures[fi as usize] = Some(r);
        r
    }

    fn io_var(&mut self, io: &IrEntryIo, input: bool) -> u32 {
        let sc = if input { SC_INPUT } else { SC_OUTPUT };
        let p = self.ptr_ty(sc, io.ty);
        let var = self.b.global_variable(p, sc, 0);
        self.interface.push(var);
        let is_int = matches!(self.m.scalar_of(io.ty), Some(IrScalar::I32 | IrScalar::U32 | IrScalar::Bool));
        match io.binding {
            IrIoBinding::Location(loc) => {
                self.b.decorate(var, DECO_LOCATION, &[loc]);
                // naga back/spv/writer.rs `write_varying`: no interpolation
                // decorations on vertex inputs or fragment outputs.
                let allowed = !(input && self.stage == IrStage::Vertex) && !(!input && self.stage == IrStage::Fragment);
                if allowed {
                    match self.m.io_interp(io) {
                        IrInterp::Flat => self.b.decorate(var, DECO_FLAT, &[]),
                        IrInterp::Linear => self.b.decorate(var, DECO_NOPERSPECTIVE, &[]),
                        IrInterp::Perspective if input && is_int => self.b.decorate(var, DECO_FLAT, &[]),
                        IrInterp::Perspective => {}
                    }
                }
            }
            IrIoBinding::Builtin(bi) => {
                let builtin = match bi {
                    IrBuiltinIo::Position => {
                        if input {
                            BUILTIN_FRAG_COORD
                        } else {
                            BUILTIN_POSITION
                        }
                    }
                    IrBuiltinIo::VertexIndex => BUILTIN_VERTEX_INDEX,
                    IrBuiltinIo::InstanceIndex => BUILTIN_INSTANCE_INDEX,
                    IrBuiltinIo::ViewIndex => {
                        self.b.capability(CAP_MULTI_VIEW);
                        BUILTIN_VIEW_INDEX
                    }
                    IrBuiltinIo::FrontFacing => BUILTIN_FRONT_FACING,
                    IrBuiltinIo::PointSize => BUILTIN_POINT_SIZE,
                    IrBuiltinIo::PointCoord => BUILTIN_POINT_COORD,
                    IrBuiltinIo::FragDepth | IrBuiltinIo::FragDepthGreater | IrBuiltinIo::FragDepthLess => BUILTIN_FRAG_DEPTH,
                };
                self.b.decorate(var, DECO_BUILT_IN, &[builtin]);
                // naga back/spv/writer.rs `write_varying`: every integer
                // fragment input is Flat (VUID-StandaloneSpirv-Flat-04744).
                if input && self.stage == IrStage::Fragment && is_int {
                    self.b.decorate(var, DECO_FLAT, &[]);
                }
            }
        }
        var
    }

    fn gen_function(&mut self, fi: FuncId, fid: u32) -> Result<(), String> {
        let m = self.m;
        let func = &m.functions[fi as usize];
        self.f = FnCx { func: fi, open: true, ..Default::default() };
        let mut header = Vec::new();
        if let Some(entry) = &func.entry {
            self.f.is_entry = true;
            let void = self.b.type_void();
            let fnty = self.b.type_function(void, &[]);
            spv_inst(&mut header, OP_FUNCTION, &[void, fid, 0, fnty]);
            for io in &entry.inputs {
                let v = self.io_var(io, true);
                self.f.entry_in.push(v);
            }
            for io in &entry.outputs {
                let v = self.io_var(io, false);
                self.f.entry_out.push(v);
            }
        } else {
            let ret = self.ty(func.ret);
            let mut param_tys = Vec::new();
            for p in &func.params {
                let t = if p.inout { self.ptr_ty(SC_FUNCTION, p.ty) } else { self.ty(p.ty) };
                param_tys.push(t);
            }
            let fnty = self.b.type_function(ret, &param_tys);
            spv_inst(&mut header, OP_FUNCTION, &[ret, fid, 0, fnty]);
            for t in param_tys {
                let id = self.b.id();
                spv_inst(&mut header, OP_FUNCTION_PARAMETER, &[t, id]);
                self.f.params.push(id);
            }
        }
        let mut locals = Vec::new();
        for l in &func.locals {
            if l.ty == TY_VOID {
                locals.push(0);
                continue;
            }
            locals.push(self.local_var(l.ty));
        }
        self.f.locals = locals;
        let label = self.b.id();
        self.f.label = label;
        self.stmts(&func.body)?;
        if self.f.open {
            if func.ret == TY_VOID || self.f.is_entry {
                self.emit(OP_RETURN, &[]);
            } else {
                self.emit(OP_UNREACHABLE, &[]);
            }
            self.f.open = false;
        }
        let out = &mut self.b.functions;
        out.extend_from_slice(&header);
        spv_inst(out, OP_LABEL, &[label]);
        out.extend_from_slice(&self.f.vars);
        out.extend_from_slice(&self.f.body);
        spv_inst(out, OP_FUNCTION_END, &[]);
        Ok(())
    }

    fn func(&self) -> &'a IrFunction {
        &self.m.functions[self.f.func as usize]
    }

    fn ety(&self, e: ExprId) -> TyId {
        self.func().exprs[e as usize].ty
    }

    // ---- statements ----

    fn stmts(&mut self, stmts: &[Stmt]) -> Result<(), String> {
        for s in stmts {
            if !self.f.open {
                break;
            }
            self.stmt(s)?;
        }
        Ok(())
    }

    fn stmt(&mut self, s: &Stmt) -> Result<(), String> {
        match s {
            Stmt::Local(l, init) => {
                let var = self.f.locals[*l as usize];
                if var == 0 {
                    return Ok(());
                }
                let ty = self.func().locals[*l as usize].ty;
                let v = if *init == NO_EXPR || matches!(self.func().exprs[*init as usize].kind, ExprKind::Error) {
                    let t = self.ty(ty);
                    self.b.const_null(t)
                } else {
                    self.value(*init)?
                };
                self.emit(OP_STORE, &[var, v]);
            }
            Stmt::Assign(place, value) => {
                let v = self.value(*value)?;
                self.store(*place, v)?;
            }
            Stmt::CompoundAssign(place, op, value) => {
                if let ExprKind::Swizzle(_, _, n) = self.func().exprs[*place as usize].kind {
                    if n > 1 {
                        let cur = self.value(*place)?;
                        let pty = self.ety(*place);
                        let r = self.value(*value)?;
                        let rty = self.ety(*value);
                        let res = self.binary(*op, cur, pty, r, rty, pty)?;
                        return self.store(*place, res);
                    }
                }
                let p = self.place(*place)?;
                let cur = self.load(p);
                let r = self.value(*value)?;
                let rty = self.ety(*value);
                let res = self.binary(*op, cur, p.ty, r, rty, p.ty)?;
                self.store_ptr(p, res);
            }
            Stmt::Expr(e) => {
                if !matches!(self.func().exprs[*e as usize].kind, ExprKind::Nop | ExprKind::Error) {
                    self.value(*e)?;
                }
            }
            Stmt::If(c, then, els) => {
                let c = self.value(*c)?;
                let then_l = self.b.id();
                let merge = self.b.id();
                let else_l = if els.is_empty() { merge } else { self.b.id() };
                self.emit(OP_SELECTION_MERGE, &[merge, 0]);
                self.emit(OP_BRANCH_CONDITIONAL, &[c, then_l, else_l]);
                self.label(then_l);
                self.stmts(then)?;
                let mut reaches = els.is_empty();
                if self.f.open {
                    self.branch(merge);
                    reaches = true;
                }
                if !els.is_empty() {
                    self.label(else_l);
                    self.stmts(els)?;
                    if self.f.open {
                        self.branch(merge);
                        reaches = true;
                    }
                }
                self.label(merge);
                if !reaches {
                    self.emit(OP_UNREACHABLE, &[]);
                    self.f.open = false;
                }
            }
            Stmt::For(var, start, end, body) => {
                let v = self.f.locals[*var as usize];
                let ty = self.func().locals[*var as usize].ty;
                let scalar = self.scalar_of(ty);
                let s = self.value(*start)?;
                let s = self.convert(s, self.ety(*start), ty)?;
                self.emit(OP_STORE, &[v, s]);
                let header = self.b.id();
                let body_l = self.b.id();
                let cont = self.b.id();
                let merge = self.b.id();
                self.branch(header);
                self.label(header);
                let cur = self.ins(OP_LOAD, ty, &[v]);
                let e = self.value(*end)?;
                let e = self.convert(e, self.ety(*end), ty)?;
                let bool_t = self.b.type_bool();
                let c = self.ins_id(if scalar.is_signed() { OP_S_LESS_THAN } else { OP_U_LESS_THAN }, bool_t, &[cur, e]);
                self.emit(OP_LOOP_MERGE, &[merge, cont, 0]);
                self.emit(OP_BRANCH_CONDITIONAL, &[c, body_l, merge]);
                self.f.open = false;
                self.label(body_l);
                self.f.loops.push((merge, cont));
                let r = self.stmts(body);
                self.f.loops.pop();
                r?;
                if self.f.open {
                    self.branch(cont);
                }
                self.label(cont);
                let cur = self.ins(OP_LOAD, ty, &[v]);
                let one = self.const_scalar(scalar, 1.0);
                let next = self.ins(OP_I_ADD, ty, &[cur, one]);
                self.emit(OP_STORE, &[v, next]);
                self.branch(header);
                self.label(merge);
            }
            Stmt::Loop(body) => {
                let header = self.b.id();
                let body_l = self.b.id();
                let cont = self.b.id();
                let merge = self.b.id();
                self.branch(header);
                self.label(header);
                self.emit(OP_LOOP_MERGE, &[merge, cont, 0]);
                self.branch(body_l);
                self.label(body_l);
                self.f.loops.push((merge, cont));
                let r = self.stmts(body);
                self.f.loops.pop();
                r?;
                if self.f.open {
                    self.branch(cont);
                }
                self.label(cont);
                self.branch(header);
                self.label(merge);
            }
            Stmt::Break => {
                let (merge, _) = match self.f.loops.last() {
                    Some(l) => *l,
                    None => return err("break outside a loop"),
                };
                self.branch(merge);
            }
            Stmt::Continue => {
                let (_, cont) = match self.f.loops.last() {
                    Some(l) => *l,
                    None => return err("continue outside a loop"),
                };
                self.branch(cont);
            }
            Stmt::Return(e) => {
                if self.f.is_entry || *e == NO_EXPR {
                    if *e != NO_EXPR {
                        self.value(*e)?;
                    }
                    self.emit(OP_RETURN, &[]);
                } else {
                    let v = self.value(*e)?;
                    self.emit(OP_RETURN_VALUE, &[v]);
                }
                self.f.open = false;
            }
            Stmt::Discard => {
                self.emit(OP_KILL, &[]);
                self.f.open = false;
            }
        }
        Ok(())
    }

    fn store(&mut self, place: ExprId, v: u32) -> Result<(), String> {
        if let ExprKind::Swizzle(base, lanes, n) = self.func().exprs[place as usize].kind {
            if n > 1 {
                // A multi-lane swizzle write: shuffle the new lanes in.
                let p = self.place(base)?;
                let cur = self.load(p);
                let width = self.lanes(p.ty);
                let mut comps = Vec::new();
                for i in 0..width {
                    let mut src = i;
                    for k in 0..n as usize {
                        if lanes[k] as u32 == i {
                            src = width + k as u32;
                        }
                    }
                    comps.push(src);
                }
                let mut args = vec![cur, v];
                args.extend_from_slice(&comps);
                let t = self.ty(p.ty);
                let merged = self.ins_id(OP_VECTOR_SHUFFLE, t, &args);
                self.store_ptr(p, merged);
                return Ok(());
            }
        }
        let p = self.place(place)?;
        self.store_ptr(p, v);
        Ok(())
    }

    // ---- places ----

    fn is_place(&self, e: ExprId) -> bool {
        if e == NO_EXPR {
            return false;
        }
        match &self.func().exprs[e as usize].kind {
            ExprKind::Local(_) | ExprKind::Global(_) | ExprKind::Deref(_) | ExprKind::EntryOut(_) => true,
            ExprKind::Field(b, _) | ExprKind::Index(b, _) => self.is_place(*b),
            ExprKind::Swizzle(b, _, n) => *n == 1 && self.is_place(*b),
            _ => false,
        }
    }

    fn access_chain(&mut self, sc: u32, ty: TyId, path: &[u32]) -> Ptr {
        let words = sc == SC_WORKGROUP && self.shared_word_ptrs.contains(&path[0]);
        let pt = if words {
            let elem = self.vec_id(IrScalar::U32, self.lanes(ty));
            self.b.type_pointer(sc, elem)
        } else { self.ptr_ty(sc, ty) };
        let id = self.ins_id(OP_ACCESS_CHAIN, pt, path);
        if words { self.shared_word_ptrs.insert(id); }
        Ptr { id, ty, sc }
    }

    fn place(&mut self, e: ExprId) -> Result<Ptr, String> {
        let ty = self.ety(e);
        match self.func().exprs[e as usize].kind.clone() {
            ExprKind::Local(l) => {
                let id = self.f.locals[l as usize];
                Ok(Ptr { id, ty, sc: SC_FUNCTION })
            }
            ExprKind::Global(g) => Ok(self.global_ptr(g)),
            ExprKind::Deref(p) => match self.func().exprs[p as usize].kind {
                ExprKind::Param(i) => Ok(Ptr { id: self.f.params[i as usize], ty, sc: SC_FUNCTION }),
                _ => err("deref of a non-parameter"),
            },
            ExprKind::EntryOut(i) => Ok(Ptr { id: self.f.entry_out[i as usize], ty, sc: SC_OUTPUT }),
            ExprKind::Field(b, idx) if self.is_place(b) => {
                let bp = self.place(b)?;
                let c = self.b.const_u32(idx);
                Ok(self.access_chain(bp.sc, ty, &[bp.id, c]))
            }
            ExprKind::Index(b, i) if self.is_place(b) => {
                let bp = self.place(b)?;
                let iv = self.value(i)?;
                Ok(self.access_chain(bp.sc, ty, &[bp.id, iv]))
            }
            ExprKind::Swizzle(b, lanes, 1) if self.is_place(b) => {
                let bp = self.place(b)?;
                let c = self.b.const_u32(lanes[0] as u32);
                Ok(self.access_chain(bp.sc, ty, &[bp.id, c]))
            }
            _ => {
                // A value used where a place is needed: a temporary.
                let v = self.value(e)?;
                let var = self.local_var(ty);
                self.emit(OP_STORE, &[var, v]);
                Ok(Ptr { id: var, ty, sc: SC_FUNCTION })
            }
        }
    }

    // ---- expressions ----

    fn value(&mut self, e: ExprId) -> Result<u32, String> {
        if e == NO_EXPR {
            return err("a missing value (an earlier shader error)");
        }
        let ty = self.ety(e);
        if let ExprKind::Global(g) = self.func().exprs[e as usize].kind.clone() {
            if let IrGlobalKind::StorageTexture(format) = self.m.globals[g as usize].kind {
                let scalar = self.scalar(format.scalar());
                let (dim, _, arrayed) = match self.m.get(ty) {
                    IrTy::Texture(tt) => image_shape(*tt),
                    _ => (DIM_2D, false, false),
                };
                let image = self.b.type_storage_image_shape(scalar, format.spirv_format(), dim, arrayed);
                let var = if self.global_ids[g as usize] != 0 { self.global_ids[g as usize] } else {
                    // StorageImageExtendedFormats includes narrow/extended storage image formats.
                    if matches!(
                        format,
                        crate::shader_ir_compute::StorageTextureFormat::R16f
                            | crate::shader_ir_compute::StorageTextureFormat::R8unorm
                            | crate::shader_ir_compute::StorageTextureFormat::Rg32f
                            | crate::shader_ir_compute::StorageTextureFormat::R32sint
                    ) {
                        self.b.capability(CAP_STORAGE_IMAGE_EXTENDED_FORMATS);
                    }
                    let p = self.b.type_pointer(SC_UNIFORM_CONSTANT, image);
                    let var = self.b.global_variable(p, SC_UNIFORM_CONSTANT, 0);
                    let index = self.m.globals[..g as usize].iter().filter(|g| matches!(g.kind, IrGlobalKind::StorageTexture(_))).count() as u32;
                    self.b.decorate(var, DECO_DESCRIPTOR_SET, &[0]);
                    self.b.decorate(var, DECO_BINDING, &[index]);
                    let has_read = self.m.functions.iter().any(|f| {
                        f.exprs.iter().any(|ex| matches!(ex.kind, ExprKind::Builtin(Builtin::StorageTextureRead, _)))
                    });
                    if !has_read {
                        self.b.decorate(var, DECO_NON_READABLE, &[]);
                    }
                    self.global_ids[g as usize] = var;
                    var
                };
                return Ok(self.ins_id(OP_LOAD, image, &[var]));
            }
        }
        if self.is_place(e) {
            let p = self.place(e)?;
            return Ok(self.load(p));
        }
        let kind = self.func().exprs[e as usize].kind.clone();
        match kind {
            ExprKind::Lit(l) => Ok(match l {
                IrLit::Bool(b) => self.b.const_bool(b),
                IrLit::F32(v) => self.b.const_f32(v),
                IrLit::F16(v) => self.const_scalar(IrScalar::F16, v as f64),
                IrLit::BF16(v) => self.const_bits(IrScalar::BF16, bf16_bits(v).into()),
                IrLit::I8(v) => self.const_bits(IrScalar::I8, v as u64),
                IrLit::U8(v) => self.const_bits(IrScalar::U8, v as u64),
                IrLit::I16(v) => self.const_bits(IrScalar::I16, v as u64),
                IrLit::U16(v) => self.const_bits(IrScalar::U16, v as u64),
                IrLit::I64(v) => self.const_bits(IrScalar::I64, v as u64),
                IrLit::U64(v) => self.const_bits(IrScalar::U64, v),
                IrLit::I32(v) => self.b.const_i32(v),
                IrLit::U32(v) => self.b.const_u32(v),
                IrLit::AbstractInt(v) => self.b.const_i32(v as i32),
                IrLit::AbstractFloat(v) => self.b.const_f32(v as f32),
            }),
            ExprKind::Param(i) => Ok(self.f.params[i as usize]),
            ExprKind::EntryIn(i) => {
                let var = self.f.entry_in[i as usize];
                Ok(self.ins(OP_LOAD, ty, &[var]))
            }
            ExprKind::Field(b, idx) => {
                let bv = self.value(b)?;
                Ok(self.ins(OP_COMPOSITE_EXTRACT, ty, &[bv, idx]))
            }
            ExprKind::Swizzle(b, lanes, n) => {
                let bv = self.value(b)?;
                if n == 1 {
                    return Ok(self.ins(OP_COMPOSITE_EXTRACT, ty, &[bv, lanes[0] as u32]));
                }
                let mut args = vec![bv, bv];
                for k in 0..n as usize {
                    args.push(lanes[k] as u32);
                }
                Ok(self.ins(OP_VECTOR_SHUFFLE, ty, &args))
            }
            ExprKind::Index(b, i) => {
                let bty = self.ety(b);
                if let IrTy::Vec(..) = self.m.get(bty) {
                    let bv = self.value(b)?;
                    let iv = self.value(i)?;
                    return Ok(self.ins(OP_VECTOR_EXTRACT_DYNAMIC, ty, &[bv, iv]));
                }
                // An array or matrix value indexed at run time: through a
                // temporary.
                let p = self.place(b)?;
                let iv = self.value(i)?;
                let pt = self.ptr_ty(p.sc, ty);
                let ptr = self.ins_id(OP_ACCESS_CHAIN, pt, &[p.id, iv]);
                Ok(self.load(Ptr { id: ptr, ty, sc: p.sc }))
            }
            ExprKind::Unary(op, a) => {
                let av = self.value(a)?;
                let s = self.scalar_of(ty);
                Ok(match op {
                    UnOp::Neg => {
                        if s == IrScalar::BF16 {
                            let mask = self.splat_const(IrScalar::U16, self.lanes(ty).max(1), 32768.0);
                            self.ins(OP_BITWISE_XOR, ty, &[av, mask])
                        } else if s.is_float() {
                            self.ins(OP_F_NEGATE, ty, &[av])
                        } else {
                            self.ins(OP_S_NEGATE, ty, &[av])
                        }
                    }
                    UnOp::Not => self.ins(OP_LOGICAL_NOT, ty, &[av]),
                    UnOp::BitNot => self.ins(OP_NOT, ty, &[av]),
                })
            }
            ExprKind::Binary(op, a, b) => {
                let av = self.value(a)?;
                if ty == TY_BOOL && matches!(op, BinOp::LogicAnd | BinOp::LogicOr) && !self.func().trivially_pure(b) {
                    let left = self.f.label;
                    let rhs = self.b.id();
                    let merge = self.b.id();
                    let (yes, no) = if op == BinOp::LogicAnd { (rhs, merge) } else { (merge, rhs) };
                    self.emit(OP_SELECTION_MERGE, &[merge, 0]);
                    self.emit(OP_BRANCH_CONDITIONAL, &[av, yes, no]);
                    self.label(rhs);
                    let bv = self.value(b)?;
                    // A nested logical expression can end in a different block.
                    let right = self.f.label;
                    self.branch(merge);
                    self.label(merge);
                    return Ok(self.ins(OP_PHI, TY_BOOL, &[av, left, bv, right]));
                }
                let bv = self.value(b)?;
                let at = self.ety(a);
                let bt = self.ety(b);
                self.binary(op, av, at, bv, bt, ty)
            }
            ExprKind::Convert(a) => {
                let av = self.value(a)?;
                let at = self.ety(a);
                self.convert(av, at, ty)
            }
            ExprKind::Bitcast(a) => {
                let av = self.value(a)?;
                if self.ety(a) == ty {
                    return Ok(av);
                }
                let from = self.scalar_of(self.ety(a));
                if from.width() == 2 && matches!(ty, TY_U32 | TY_I32) {
                    let bits = if from == IrScalar::BF16 || from == IrScalar::U16 { av }
                        else { self.ins(OP_BITCAST, TY_U16, &[av]) };
                    let bits = self.ins(OP_U_CONVERT, TY_U32, &[bits]);
                    return Ok(if ty == TY_I32 { self.ins(OP_BITCAST, ty, &[bits]) } else { bits });
                }
                Ok(self.ins(OP_BITCAST, ty, &[av]))
            }
            ExprKind::Construct(args) => self.construct(ty, &args),
            ExprKind::Call(fi, args) => self.call(fi, &args, ty),
            ExprKind::Builtin(op, args) => self.builtin(op, &args, ty),
            ExprKind::Select(c, t, f) => {
                let cv = self.value(c)?;
                let tv = self.value(t)?;
                let fv = self.value(f)?;
                let n = self.lanes(ty);
                let cv = if n > 1 && self.lanes(self.ety(c)) == 1 { self.splat(IrScalar::Bool, n, cv) } else { cv };
                Ok(self.ins(OP_SELECT, ty, &[cv, tv, fv]))
            }
            ExprKind::Sample(s) => self.sample(&s, ty),
            ExprKind::TexSize(t) => self.tex_size(t, ty),
            ExprKind::TexLoad(t, c, layer, lod) => self.tex_load(t, c, layer, lod, ty),
            ExprKind::PassMatrix(which) => self.pass_matrix(which, ty),
            ExprKind::InstanceIndex => match self.find_global(IrGlobalKind::InstanceIndex) {
                Some(g) => {
                    let p = self.global_ptr(g);
                    Ok(self.load(p))
                }
                None => err("instance_index() outside a draw shader"),
            },
            ExprKind::DepthClip(w, c, clip) => {
                let helper = self.m.function_by_name("depth_clip");
                match helper {
                    Some(h) => self.call(h, &[w, c, clip], ty),
                    None => self.value(c),
                }
            }
            ExprKind::AddrOf(p) => {
                let p = self.place(p)?;
                Ok(p.id)
            }
            ExprKind::InstanceTexWord(_) => err("a GL instance texture read in SPIR-V"),
            ExprKind::Nop | ExprKind::Error | ExprKind::Range(..) => err("a value expected (an earlier shader error)"),
            ExprKind::Local(_) | ExprKind::Global(_) | ExprKind::Deref(_) | ExprKind::EntryOut(_) => {
                let p = self.place(e)?;
                Ok(self.load(p))
            }
        }
    }

    fn call(&mut self, fi: FuncId, args: &[ExprId], ty: TyId) -> Result<u32, String> {
        let callee = &self.m.functions[fi as usize];
        let params = callee.params.clone();
        let fid = self.fn_id(fi);
        let mut ids = Vec::new();
        let mut writebacks = Vec::new();
        for (k, a) in args.iter().enumerate() {
            let inout = params.get(k).map(|p| p.inout).unwrap_or(false);
            if !inout {
                ids.push(self.value(*a)?);
                continue;
            }
            // A reference argument: a function-local variable or a pointer
            // param passes as is; anything else (a private global, a part
            // of a variable) goes through a temporary copied in and out.
            let target = match self.func().exprs[*a as usize].kind {
                ExprKind::AddrOf(p) => p,
                _ => *a,
            };
            match self.func().exprs[target as usize].kind.clone() {
                ExprKind::Param(i) => ids.push(self.f.params[i as usize]),
                ExprKind::Local(l) => ids.push(self.f.locals[l as usize]),
                ExprKind::Deref(p) => match self.func().exprs[p as usize].kind {
                    ExprKind::Param(i) => ids.push(self.f.params[i as usize]),
                    _ => return err("deref of a non-parameter"),
                },
                _ => {
                    let pty = params[k].ty;
                    let tmp = self.local_var(pty);
                    if self.is_place(target) {
                        let p = self.place(target)?;
                        let v = self.load(p);
                        self.emit(OP_STORE, &[tmp, v]);
                        writebacks.push((tmp, target, pty));
                    } else {
                        let v = self.value(target)?;
                        self.emit(OP_STORE, &[tmp, v]);
                    }
                    ids.push(tmp);
                }
            }
        }
        let mut words = vec![fid];
        words.extend_from_slice(&ids);
        let r = self.ins(OP_FUNCTION_CALL, ty, &words);
        for (tmp, target, pty) in writebacks {
            let v = self.ins(OP_LOAD, pty, &[tmp]);
            self.store(target, v)?;
        }
        Ok(r)
    }

    /// Numeric conversion (naga back/spv/block.rs `write_as`: float to
    /// integer clamps to the target's representable range first).
    fn convert(&mut self, id: u32, from: TyId, to: TyId) -> Result<u32, String> {
        if from == to {
            return Ok(id);
        }
        if let (IrTy::CooperativeMatrix(a), IrTy::CooperativeMatrix(b)) = (self.m.get(from), self.m.get(to)) {
            if (a.rows, a.cols, a.usage) != (b.rows, b.cols, b.usage) { return err("matrix conversion changes shape or use"); }
            if self.fallback {
                let (src, dst) = (*a,*b);
                let mut vals = Vec::new();
                for i in 0..src.rows*src.cols/32 {
                    let x = self.ins(OP_COMPOSITE_EXTRACT,Self::cm_elem(src.scalar),&[id,i]);
                    let v = self.convert(x,Self::cm_elem(src.scalar),Self::cm_elem(dst.scalar))?;
                    vals.push(self.cm_quantize(v,dst.scalar));
                }
                return Ok(self.ins(OP_COMPOSITE_CONSTRUCT,to,&vals));
            }
            let op = match (a.scalar.is_float(), b.scalar.is_float()) {
                (true, true) => OP_F_CONVERT,
                (true, false) => if b.scalar.is_signed() { OP_CONVERT_F_TO_S } else { OP_CONVERT_F_TO_U },
                (false, true) => if a.scalar.is_signed() { OP_CONVERT_S_TO_F } else { OP_CONVERT_U_TO_F },
                (false, false) if a.scalar.width() == b.scalar.width() => OP_BITCAST,
                // Extension to a wider integer follows the source's sign.
                (false, false) => if a.scalar.is_signed() { OP_S_CONVERT } else { OP_U_CONVERT },
            };
            let t = self.ty(to);
            return Ok(self.ins_id(op, t, &[id]));
        }
        let (fs, ts) = match (self.m.scalar_of(from), self.m.scalar_of(to)) {
            (Some(a), Some(b)) => (a, b),
            _ => return err("conversion of a non-numeric value"),
        };
        let n = self.lanes(to);
        if self.lanes(from) != n {
            if self.lanes(from) == 1 {
                // A scalar converted to a vector: convert then splat.
                let c = self.convert_scalar(id, fs, ts, 1)?;
                return Ok(self.splat(ts, n, c));
            }
            return err("conversion between shapes");
        }
        self.convert_scalar(id, fs, ts, n.max(1))
    }

    fn convert_scalar(&mut self, id: u32, fs: IrScalar, ts: IrScalar, n: u32) -> Result<u32, String> {
        if fs == ts {
            return Ok(id);
        }
        use IrScalar::*;
        if fs == BF16 {
            let ft = self.vec_id(F32, n);
            let u = self.vec_id(U32, n);
            let v = self.ins_id(OP_U_CONVERT, u, &[id]);
            let shift = self.splat_const(U32, n, 16.0);
            let v = self.ins_id(OP_SHIFT_LEFT_LOGICAL, u, &[v, shift]);
            let f = self.ins_id(OP_BITCAST, ft, &[v]);
            return self.convert_scalar(f, F32, ts, n);
        }
        if ts == BF16 {
            let f = self.convert_scalar(id, fs, F32, n)?;
            return Ok(self.f32_to_bf16(f, n, true));
        }
        let to = self.vec_id(ts, n);
        Ok(match (fs, ts) {
            (Bool, _) => {
                let one = self.splat_const(ts, n, 1.0);
                let zero = self.splat_const(ts, n, 0.0);
                self.ins_id(OP_SELECT, to, &[id, one, zero])
            }
            (_, Bool) => {
                let zero = self.splat_const(fs, n, 0.0);
                self.ins_id(if fs.is_float() { OP_F_UNORD_NOT_EQUAL } else { OP_I_NOT_EQUAL }, to, &[id, zero])
            }
            (F16 | F32, F16 | F32) => self.ins_id(OP_F_CONVERT, to, &[id]),
            (F16 | F32, _) => {
                let f = self.convert_scalar(id, fs, F32, n)?;
                let width = ts.width() * 8;
                let top = (2f32).powi((width - u32::from(ts.is_signed())) as i32);
                let lo = if ts.is_signed() { -top } else { 0.0 };
                let hi = if width <= 16 { top - 1.0 } else { f32::from_bits(top.to_bits() - 1) };
                let lo = self.splat_const(F32, n, lo as f64);
                let hi = self.splat_const(F32, n, hi as f64);
                let ft = self.vec_id(F32, n);
                let clamped = self.ext_id(GL_F_CLAMP, ft, &[f, lo, hi]);
                self.ins_id(if ts.is_signed() { OP_CONVERT_F_TO_S } else { OP_CONVERT_F_TO_U }, to, &[clamped])
            }
            (_, F16 | F32) => self.ins_id(if fs.is_signed() { OP_CONVERT_S_TO_F } else { OP_CONVERT_U_TO_F }, to, &[id]),
            _ if fs.width() == ts.width() => self.ins_id(OP_BITCAST, to, &[id]),
            _ => {
                let mid = match (ts.width(), fs.is_signed()) {
                    (1, true) => I8, (1, false) => U8, (2, true) => I16, (2, false) => U16,
                    (4, true) => I32, (4, false) => U32, (_, true) => I64, (_, false) => U64,
                };
                let mt = self.vec_id(mid, n);
                let v = self.ins_id(if fs.is_signed() { OP_S_CONVERT } else { OP_U_CONVERT }, mt, &[id]);
                if mid == ts { v } else { self.ins_id(OP_BITCAST, to, &[v]) }
            }
        })
    }

    fn f32_to_bf16(&mut self, f: u32, n: u32, round: bool) -> u32 {
        let out = self.bf16_word(f, n, round);
        let h = self.vec_id(IrScalar::U16, n);
        self.ins_id(OP_U_CONVERT, h, &[out])
    }

    fn bf16_word(&mut self, f: u32, n: u32, round: bool) -> u32 {
        use IrScalar::*;
        let u = self.vec_id(U32, n);
        let b = self.vec_id(Bool, n);
        let c = |g: &mut Self, v: u32| g.splat_const(U32, n, v as f64);
        let shift = c(self, 16);
        let bits = self.ins_id(OP_BITCAST, u, &[f]);
        let top = self.ins_id(OP_SHIFT_RIGHT_LOGICAL, u, &[bits, shift]);
        let nan = self.ins_id(OP_IS_NAN, b, &[f]);
        let quiet = c(self, 0x40);
        let nan_bits = self.ins_id(OP_BITWISE_OR, u, &[top, quiet]);
        let finite = if round {
            let one = c(self, 1);
            let odd = self.ins_id(OP_BITWISE_AND, u, &[top, one]);
            let bias = c(self, 0x7fff);
            let x = self.ins_id(OP_I_ADD, u, &[bits, bias]);
            let x = self.ins_id(OP_I_ADD, u, &[x, odd]);
            self.ins_id(OP_SHIFT_RIGHT_LOGICAL, u, &[x, shift])
        } else { top };
        self.ins_id(OP_SELECT, u, &[nan, nan_bits, finite])
    }

    fn binary(&mut self, op: BinOp, a: u32, at: TyId, b: u32, bt: TyId, rt: TyId) -> Result<u32, String> {
        let (al, bl) = (self.lanes(at), self.lanes(bt));
        let is_mat = |m: &IrModule, t: TyId| matches!(m.get(t), IrTy::Mat(..));
        if is_mat(self.m, at) || is_mat(self.m, bt) {
            return self.matrix_binary(op, a, at, b, bt, rt);
        }
        let s = self.scalar_of(at);
        // Float vector times scalar.
        if op == BinOp::Mul && s.is_float() && s != IrScalar::BF16 {
            if al > 1 && bl == 1 {
                return Ok(self.ins(OP_VECTOR_TIMES_SCALAR, rt, &[a, b]));
            }
            if al == 1 && bl > 1 {
                return Ok(self.ins(OP_VECTOR_TIMES_SCALAR, rt, &[b, a]));
            }
        }
        let n = al.max(bl);
        let (a, b) = if al == 1 && n > 1 && op != BinOp::Shl && op != BinOp::Shr {
            let sa = self.scalar_of(at);
            (self.splat(sa, n, a), b)
        } else {
            (a, b)
        };
        let b = if bl == 1 && n > 1 {
            let sb = self.scalar_of(bt);
            self.splat(sb, n, b)
        } else {
            b
        };
        let operand_ty = if al >= bl { at } else { bt };
        let is_bf16 = s == IrScalar::BF16;
        let (a, b) = if is_bf16 {
            (self.convert_scalar(a, s, IrScalar::F32, n)?, self.convert_scalar(b, s, IrScalar::F32, n)?)
        } else { (a, b) };
        let o = match op {
            BinOp::Add => if s.is_float() { OP_F_ADD } else { OP_I_ADD },
            BinOp::Sub => if s.is_float() { OP_F_SUB } else { OP_I_SUB },
            BinOp::Mul => if s.is_float() { OP_F_MUL } else { OP_I_MUL },
            BinOp::Div | BinOp::Rem => {
                if s.is_float() {
                    if op == BinOp::Div { OP_F_DIV } else { OP_F_REM }
                } else {
                    return Ok(self.safe_int_div(op, a, b, operand_ty, s, n));
                }
            }
            BinOp::Shl => OP_SHIFT_LEFT_LOGICAL,
            BinOp::Shr => if s.is_signed() { OP_SHIFT_RIGHT_ARITHMETIC } else { OP_SHIFT_RIGHT_LOGICAL },
            BinOp::BitAnd => if s == IrScalar::Bool { OP_LOGICAL_AND } else { OP_BITWISE_AND },
            BinOp::BitOr => if s == IrScalar::Bool { OP_LOGICAL_OR } else { OP_BITWISE_OR },
            BinOp::BitXor => if s == IrScalar::Bool { OP_LOGICAL_NOT_EQUAL } else { OP_BITWISE_XOR },
            BinOp::LogicAnd => OP_LOGICAL_AND,
            BinOp::LogicOr => OP_LOGICAL_OR,
            BinOp::Eq => match s {
                IrScalar::Bool => OP_LOGICAL_EQUAL,
                s if s.is_float() => OP_F_ORD_EQUAL,
                _ => OP_I_EQUAL,
            },
            BinOp::Ne => match s {
                IrScalar::Bool => OP_LOGICAL_NOT_EQUAL,
                s if s.is_float() => OP_F_UNORD_NOT_EQUAL,
                _ => OP_I_NOT_EQUAL,
            },
            BinOp::Lt => match s {
                s if s.is_float() => OP_F_ORD_LESS_THAN,
                s if s.is_signed() => OP_S_LESS_THAN,
                _ => OP_U_LESS_THAN,
            },
            BinOp::Le => match s {
                s if s.is_float() => OP_F_ORD_LESS_THAN_EQUAL,
                s if s.is_signed() => OP_S_LESS_THAN_EQUAL,
                _ => OP_U_LESS_THAN_EQUAL,
            },
            BinOp::Gt => match s {
                s if s.is_float() => OP_F_ORD_GREATER_THAN,
                s if s.is_signed() => OP_S_GREATER_THAN,
                _ => OP_U_GREATER_THAN,
            },
            BinOp::Ge => match s {
                s if s.is_float() => OP_F_ORD_GREATER_THAN_EQUAL,
                s if s.is_signed() => OP_S_GREATER_THAN_EQUAL,
                _ => OP_U_GREATER_THAN_EQUAL,
            },
        };
        if is_bf16 && self.scalar_of(rt) == IrScalar::BF16 {
            let ft = self.vec_id(IrScalar::F32, n);
            let result = self.ins_id(o, ft, &[a, b]);
            return Ok(self.f32_to_bf16(result, n, true));
        }
        Ok(self.ins(o, rt, &[a, b]))
    }

    fn matrix_binary(&mut self, op: BinOp, a: u32, at: TyId, b: u32, bt: TyId, rt: TyId) -> Result<u32, String> {
        let am = self.m.get(at).clone();
        let bm = self.m.get(bt).clone();
        match (op, &am, &bm) {
            (BinOp::Mul, IrTy::Mat(..), IrTy::Vec(..)) => Ok(self.ins(OP_MATRIX_TIMES_VECTOR, rt, &[a, b])),
            (BinOp::Mul, IrTy::Vec(..), IrTy::Mat(..)) => Ok(self.ins(OP_VECTOR_TIMES_MATRIX, rt, &[a, b])),
            (BinOp::Mul, IrTy::Mat(..), IrTy::Mat(..)) => Ok(self.ins(OP_MATRIX_TIMES_MATRIX, rt, &[a, b])),
            (BinOp::Mul, IrTy::Mat(..), IrTy::Scalar(_)) => Ok(self.ins(OP_MATRIX_TIMES_SCALAR, rt, &[a, b])),
            (BinOp::Mul, IrTy::Scalar(_), IrTy::Mat(..)) => Ok(self.ins(OP_MATRIX_TIMES_SCALAR, rt, &[b, a])),
            (BinOp::Add | BinOp::Sub, IrTy::Mat(c, r), IrTy::Mat(..)) => {
                let col = self.vec_id(IrScalar::F32, *r as u32);
                let mut cols = Vec::new();
                for k in 0..*c as u32 {
                    let x = self.ins_id(OP_COMPOSITE_EXTRACT, col, &[a, k]);
                    let y = self.ins_id(OP_COMPOSITE_EXTRACT, col, &[b, k]);
                    let o = if op == BinOp::Add { OP_F_ADD } else { OP_F_SUB };
                    cols.push(self.ins_id(o, col, &[x, y]));
                }
                Ok(self.ins(OP_COMPOSITE_CONSTRUCT, rt, &cols))
            }
            _ => err("unsupported matrix operation"),
        }
    }

    /// Integer `/` and `%` that never divide by zero or overflow (naga
    /// back/spv/writer.rs `write_wrapped_binary_op`, inlined).
    fn safe_int_div(&mut self, op: BinOp, l: u32, r: u32, ty: TyId, s: IrScalar, n: u32) -> u32 {
        let bool_t = self.vec_id(IrScalar::Bool, n);
        let zero = self.splat_const(s, n, 0.0);
        let one = self.splat_const(s, n, 1.0);
        let r_zero = self.ins_id(OP_I_EQUAL, bool_t, &[r, zero]);
        let bad = if s.is_signed() {
            let min = self.splat_const(s, n, -(2f64).powi((8 * s.width() - 1) as i32));
            let neg = self.splat_const(s, n, -1.0);
            let l_min = self.ins_id(OP_I_EQUAL, bool_t, &[l, min]);
            let r_neg = self.ins_id(OP_I_EQUAL, bool_t, &[r, neg]);
            let both = self.ins_id(OP_LOGICAL_AND, bool_t, &[l_min, r_neg]);
            self.ins_id(OP_LOGICAL_OR, bool_t, &[r_zero, both])
        } else {
            r_zero
        };
        let t = self.ty(ty);
        let divisor = self.ins_id(OP_SELECT, t, &[bad, one, r]);
        let o = match (op, s) {
            (BinOp::Div, s) if s.is_signed() => OP_S_DIV,
            (BinOp::Div, _) => OP_U_DIV,
            (_, s) if s.is_signed() => {
                // l - (l / d) * d, the remainder OpSRem defines: Vulkan on an NVIDIA GPU gave
                // OpSRem of a negative operand as the unsigned remainder of its bits
                // (platform/tests/compute_int_remainder.rs)
                let q = self.ins_id(OP_S_DIV, t, &[l, divisor]);
                let m = self.ins_id(OP_I_MUL, t, &[q, divisor]);
                return self.ins_id(OP_I_SUB, t, &[l, m]);
            }
            _ => OP_U_MOD,
        };
        self.ins_id(o, t, &[l, divisor])
    }

    fn construct(&mut self, ty: TyId, args: &[ExprId]) -> Result<u32, String> {
        let t = self.ty(ty);
        if let IrTy::CooperativeMatrix(matrix) = *self.m.get(ty) {
            if self.fallback {
                let elem = Self::cm_elem(matrix.scalar);
                let val = if let Some(&arg) = args.first() {
                    let value = self.value(arg)?;
                    let value = self.convert(value,self.ety(arg),elem)?;
                    self.cm_quantize(value,matrix.scalar)
                } else { let t = self.ty(elem); self.b.const_null(t) };
                return Ok(self.ins_id(OP_COMPOSITE_CONSTRUCT,t,&vec![val;(matrix.rows*matrix.cols/32) as usize]));
            }
            if args.len() != 1 { return err("a cooperative matrix constructor takes one scalar"); }
            let v = self.cooperative_component_value(args[0], matrix.scalar)?;
            return Ok(self.ins_id(OP_COMPOSITE_CONSTRUCT, t, &[v]));
        }
        if args.is_empty() {
            return Ok(self.b.const_null(t));
        }
        match self.m.get(ty).clone() {
            IrTy::Scalar(_) => {
                let v = self.value(args[0])?;
                let at = self.ety(args[0]);
                self.convert(v, at, ty)
            }
            IrTy::Vec(n, s) => {
                if args.len() == 1 {
                    let v = self.value(args[0])?;
                    let at = self.ety(args[0]);
                    if self.lanes(at) == 1 {
                        let c = self.convert_scalar(v, self.scalar_of(at), s, 1)?;
                        return Ok(self.splat(s, n as u32, c));
                    }
                    return self.convert(v, at, ty);
                }
                let mut parts = Vec::new();
                let mut count = 0;
                for a in args {
                    let v = self.value(*a)?;
                    let at = self.ety(*a);
                    count += self.lanes(at);
                    parts.push(v);
                }
                if count != n as u32 {
                    return err("vector constructor with the wrong number of components");
                }
                Ok(self.ins_id(OP_COMPOSITE_CONSTRUCT, t, &parts))
            }
            IrTy::Mat(c, r) => {
                let col_t = self.vec_id(IrScalar::F32, r as u32);
                if args.len() == 1 {
                    let v = self.value(args[0])?;
                    let at = self.ety(args[0]);
                    if at == ty {
                        return Ok(v);
                    }
                    // A scalar: the diagonal.
                    let zero = self.b.const_f32(0.0);
                    let mut cols = Vec::new();
                    for k in 0..c as u32 {
                        let mut comps = Vec::new();
                        for j in 0..r as u32 {
                            comps.push(if j == k { v } else { zero });
                        }
                        cols.push(self.ins_id(OP_COMPOSITE_CONSTRUCT, col_t, &comps));
                    }
                    return Ok(self.ins_id(OP_COMPOSITE_CONSTRUCT, t, &cols));
                }
                let mut vals = Vec::new();
                for a in args {
                    vals.push(self.value(*a)?);
                }
                if args.len() as u32 == c as u32 {
                    return Ok(self.ins_id(OP_COMPOSITE_CONSTRUCT, t, &vals));
                }
                if args.len() as u32 == c as u32 * r as u32 {
                    let mut cols = Vec::new();
                    for k in 0..c as usize {
                        let part = &vals[k * r as usize..(k + 1) * r as usize];
                        cols.push(self.ins_id(OP_COMPOSITE_CONSTRUCT, col_t, part));
                    }
                    return Ok(self.ins_id(OP_COMPOSITE_CONSTRUCT, t, &cols));
                }
                err("matrix constructor with the wrong number of arguments")
            }
            IrTy::Struct(_) | IrTy::Array(..) => {
                let mut vals = Vec::new();
                for a in args {
                    vals.push(self.value(*a)?);
                }
                Ok(self.ins_id(OP_COMPOSITE_CONSTRUCT, t, &vals))
            }
            _ => err("cannot construct this type"),
        }
    }

    /// Component-wise builtin arguments: each converted to `s` and
    /// splatted to `n` lanes.
    fn uniform_args(&mut self, args: &[ExprId], s: IrScalar, n: u32) -> Result<Vec<u32>, String> {
        let mut out = Vec::new();
        for a in args {
            let v = self.value(*a)?;
            let at = self.ety(*a);
            let al = self.lanes(at);
            let as_ = self.scalar_of(at);
            let v = if as_ != s { self.convert_scalar(v, as_, s, al.max(1))? } else { v };
            out.push(if al == 1 && n > 1 { self.splat(s, n, v) } else { v });
        }
        Ok(out)
    }

    fn uint_imm(&mut self, op: u32, x: u32, c: u32) -> u32 {
        let c = self.b.const_u32(c);
        self.ins(op, TY_U32, &[x, c])
    }

    fn uint_bits(&mut self, x: u32, offset: u32, width: u32) -> u32 {
        let offset = self.b.const_u32(offset);
        let width = self.b.const_u32(width);
        self.ins(OP_BIT_FIELD_U_EXTRACT, TY_U32, &[x, offset, width])
    }

    fn byte_perm(&mut self, a: u32, b: u32, control: u32) -> u32 {
        let mut word = self.b.const_u32(0);
        for lane in 0..4 {
            let from_b = self.uint_bits(control, 4 * lane + 2, 1);
            let sext = self.uint_bits(control, 4 * lane + 3, 1);
            let zero = self.b.const_u32(0);
            let from_b = self.ins(OP_I_NOT_EQUAL, TY_BOOL, &[from_b, zero]);
            let sext = self.ins(OP_I_NOT_EQUAL, TY_BOOL, &[sext, zero]);
            let src = self.ins(OP_SELECT, TY_U32, &[from_b, b, a]);
            let index = self.uint_bits(control, 4 * lane, 2);
            let bit = self.uint_imm(OP_SHIFT_LEFT_LOGICAL, index, 3);
            let count = self.b.const_u32(8);
            let byte = self.ins(OP_BIT_FIELD_U_EXTRACT, TY_U32, &[src, bit, count]);
            let sign = self.uint_bits(byte, 7, 1);
            let repeated = self.uint_imm(OP_I_MUL, sign, 0xff);
            let byte = self.ins(OP_SELECT, TY_U32, &[sext, repeated, byte]);
            let byte = self.uint_imm(OP_SHIFT_LEFT_LOGICAL, byte, 8 * lane);
            word = self.ins(OP_BITWISE_OR, TY_U32, &[word, byte]);
        }
        word
    }

    fn erf(&mut self, x: u32) -> u32 {
        let ft = self.b.type_f32();
        let a = self.ext_id(GL_F_ABS, ft, &[x]);
        let one = self.b.const_f32(1.0);
        let half = self.b.const_f32(-0.5);
        let u = self.ext_id(GL_FMA, ft, &[a, a, half]);
        let poly = |g: &mut Self, v: u32, c: &[f32; 7]| {
            let mut p = g.b.const_f32(c[6]);
            for &coeff in c[..6].iter().rev() {
                let ci = g.b.const_f32(coeff);
                p = g.ext_id(GL_FMA, ft, &[p, v, ci]);
            }
            p
        };
        let p = poly(self, u, &ERF_SMALL);
        let small = self.ext_id(GL_FMA, ft, &[a, p, a]);
        let denom = self.ins(OP_F_ADD, TY_F32, &[one, a]);
        let reciprocal = self.ins(OP_F_DIV, TY_F32, &[one, denom]);
        let center = self.b.const_f32(0.35);
        let v = self.ins(OP_F_SUB, TY_F32, &[reciprocal, center]);
        let q = poly(self, v, &ERF_TAIL);
        let squared = self.ins(OP_F_MUL, TY_F32, &[a, a]);
        let neg = self.ins(OP_F_NEGATE, TY_F32, &[squared]);
        let exp = self.ext_id(GL_EXP, ft, &[neg]);
        let neg_exp = self.ins(OP_F_NEGATE, TY_F32, &[exp]);
        let tail = self.ext_id(GL_FMA, ft, &[neg_exp, q, one]);
        let four = self.b.const_f32(4.0);
        let below_four = self.ins(OP_F_ORD_LESS_THAN, TY_BOOL, &[a, four]);
        let large = self.ins(OP_SELECT, TY_F32, &[below_four, tail, one]);
        let below_one = self.ins(OP_F_ORD_LESS_THAN, TY_BOOL, &[a, one]);
        let mag = self.ins(OP_SELECT, TY_F32, &[below_one, small, large]);
        let bits = self.ins(OP_BITCAST, TY_U32, &[x]);
        let sign = self.uint_imm(OP_BITWISE_AND, bits, 0x80000000);
        let mag = self.ins(OP_BITCAST, TY_U32, &[mag]);
        let signed = self.ins(OP_BITWISE_OR, TY_U32, &[sign, mag]);
        let answer = self.ins(OP_BITCAST, TY_F32, &[signed]);
        let nan = self.ins(OP_IS_NAN, TY_BOOL, &[x]);
        self.ins(OP_SELECT, TY_F32, &[nan, x, answer])
    }

    fn quant_pair(&mut self, op: Builtin, x: u32) -> u32 {
        use Builtin::*;
        let width = match op {
            PackBf16x2 | UnpackBf16x2 => 16,
            PackF8E4M3x2 | UnpackF8E4M3x2 => 8,
            _ => 4,
        };
        if matches!(op, PackBf16x2 | PackF8E4M3x2 | PackF4E2M1x2) {
            let mut pair = self.b.const_u32(0);
            for i in 0..2 {
                let lane = self.ins(OP_COMPOSITE_EXTRACT, TY_F32, &[x, i]);
                let code = if width == 16 {
                    let h = self.f32_to_bf16(lane, 1, true);
                    self.ins(OP_U_CONVERT, TY_U32, &[h])
                } else { self.pack_quant_lane(lane, width) };
                let code = self.uint_imm(OP_SHIFT_LEFT_LOGICAL, code, i * width);
                pair = self.ins(OP_BITWISE_OR, TY_U32, &[pair, code]);
            }
            pair
        } else {
            let mut lanes = [0; 2];
            for (i, lane) in lanes.iter_mut().enumerate() {
                let code = self.uint_bits(x, i as u32 * width, width);
                let bits = if width == 16 {
                    self.uint_imm(OP_SHIFT_LEFT_LOGICAL, code, 16)
                } else { self.unpack_quant_bits(code, width) };
                *lane = self.ins(OP_BITCAST, TY_F32, &[bits]);
            }
            let t = self.vec_id(IrScalar::F32, 2);
            self.ins_id(OP_COMPOSITE_CONSTRUCT, t, &lanes)
        }
    }

    fn pack_quant_lane(&mut self, x: u32, width: u32) -> u32 {
        let bits = self.ins(OP_BITCAST, TY_U32, &[x]);
        let abs = self.uint_imm(OP_BITWISE_AND, bits, 0x7fffffff);
        let sign = self.uint_bits(bits, 31, 1);
        let sign = self.uint_imm(OP_SHIFT_LEFT_LOGICAL, sign, width - 1);
        let zero = self.b.const_u32(0);
        let one = self.b.const_u32(1);
        let mag = if width == 4 {
            let mut sum = zero;
            for (i, threshold) in [0.25f32, 0.75, 1.25, 1.75, 2.5, 3.5, 5.0].into_iter().enumerate() {
                let threshold = self.b.const_u32(threshold.to_bits());
                let cmp = if i % 2 == 0 { OP_U_GREATER_THAN } else { OP_U_GREATER_THAN_EQUAL };
                let greater = self.ins(cmp, TY_BOOL, &[abs, threshold]);
                let step = self.ins(OP_SELECT, TY_U32, &[greater, one, zero]);
                sum = self.ins(OP_I_ADD, TY_U32, &[sum, step]);
            }
            sum
        } else {
            let u = self.b.type_u32();
            let odd = self.uint_bits(abs, 20, 1);
            let rounded = self.uint_imm(OP_I_ADD, abs, 0x7ffff);
            let rounded = self.ins(OP_I_ADD, TY_U32, &[rounded, odd]);
            let top = self.uint_imm(OP_SHIFT_RIGHT_LOGICAL, rounded, 20);
            let normal = self.uint_imm(OP_I_SUB, top, 960);
            let max = self.b.const_u32(126);
            let normal = self.ext_id(GL_U_MIN, u, &[normal, max]);
            // Below 2^-6 the FP8 step is exactly 2^-9. Bound the speculative
            // conversion also for non-finite inputs, then round the scaled value.
            let boundary = self.b.const_u32(0x3c800000);
            let limited = self.ext_id(GL_U_MIN, u, &[abs, boundary]);
            let f = self.ins(OP_BITCAST, TY_F32, &[limited]);
            let scale = self.b.const_f32(512.0);
            let scaled = self.ins(OP_F_MUL, TY_F32, &[f, scale]);
            let ft = self.b.type_f32();
            let rounded = self.ext_id(GL_ROUND_EVEN, ft, &[scaled]);
            let sub = self.ins(OP_CONVERT_F_TO_U, TY_U32, &[rounded]);
            let small = self.ins(OP_U_LESS_THAN, TY_BOOL, &[abs, boundary]);
            let finite = self.ins(OP_SELECT, TY_U32, &[small, sub, normal]);
            let inf = self.b.const_u32(0x7f800000);
            let nan = self.ins(OP_U_GREATER_THAN, TY_BOOL, &[abs, inf]);
            let nan_code = self.b.const_u32(127);
            self.ins(OP_SELECT, TY_U32, &[nan, nan_code, finite])
        };
        self.ins(OP_BITWISE_OR, TY_U32, &[sign, mag])
    }

    fn unpack_quant_bits(&mut self, code: u32, width: u32) -> u32 {
        let sign = self.uint_bits(code, width - 1, 1);
        let sign = self.uint_imm(OP_SHIFT_LEFT_LOGICAL, sign, 31);
        let mag = self.uint_bits(code, 0, width - 1);
        let (normal, sub, boundary) = if width == 4 {
            let rebased = self.uint_imm(OP_I_ADD, mag, 252);
            (self.uint_imm(OP_SHIFT_LEFT_LOGICAL, rebased, 22),
             self.uint_imm(OP_I_MUL, mag, 0x3f000000), 2)
        } else {
            let rebased = self.uint_imm(OP_I_ADD, mag, 960);
            let normal = self.uint_imm(OP_SHIFT_LEFT_LOGICAL, rebased, 20);
            let nan_code = self.b.const_u32(127);
            let nan = self.ins(OP_I_EQUAL, TY_BOOL, &[mag, nan_code]);
            let qnan = self.b.const_u32(0x7fc00000);
            let normal = self.ins(OP_SELECT, TY_U32, &[nan, qnan, normal]);
            let f = self.ins(OP_CONVERT_U_TO_F, TY_F32, &[mag]);
            let scale = self.b.const_f32(1.0 / 512.0);
            let f = self.ins(OP_F_MUL, TY_F32, &[f, scale]);
            (normal, self.ins(OP_BITCAST, TY_U32, &[f]), 8)
        };
        let boundary = self.b.const_u32(boundary);
        let small = self.ins(OP_U_LESS_THAN, TY_BOOL, &[mag, boundary]);
        let bits = self.ins(OP_SELECT, TY_U32, &[small, sub, normal]);
        self.ins(OP_BITWISE_OR, TY_U32, &[sign, bits])
    }

    /// Compute the byte offset inside the original workgroup variable. Logical
    /// workgroup pointers cannot be converted to integers or reinterpreted.
    fn workgroup_offset(&mut self, e: ExprId) -> Result<(GlobalId, u32), String> {
        match self.func().exprs[e as usize].kind.clone() {
            ExprKind::Global(g) if self.global_sc(g) == SC_WORKGROUP => Ok((g, self.b.const_u32(0))),
            ExprKind::Index(base, i) => {
                let (g, start) = self.workgroup_offset(base)?;
                let stride = match *self.m.get(self.ety(base)) {
                    IrTy::Array(elem, _) => ir_array_stride(self.m, elem),
                    IrTy::Vec(_, s) => s.width(),
                    IrTy::Mat(_, r) => if r == 2 { 8 } else { 16 },
                    _ => return err("async copy workgroup index requires an array, matrix or vector"),
                };
                let idx = self.value(i)?;
                // A workgroup allocation and every valid offset into it fit in u32.
                let idx = self.convert(idx, self.ety(i), TY_U32)?;
                let off = self.uint_imm(OP_I_MUL, idx, stride);
                Ok((g, self.ins(OP_I_ADD, TY_U32, &[start, off])))
            }
            ExprKind::Field(base, f) => {
                let (g, start) = self.workgroup_offset(base)?;
                let IrTy::Struct(si) = *self.m.get(self.ety(base)) else { return err("expected a workgroup struct") };
                let offset = ir_struct_offsets(self.m, si)[f as usize];
                Ok((g, self.uint_imm(OP_I_ADD, start, offset)))
            }
            ExprKind::Swizzle(base, lanes, 1) => {
                let (g, start) = self.workgroup_offset(base)?;
                Ok((g, self.uint_imm(OP_I_ADD, start, lanes[0] as u32 * self.scalar_of(self.ety(e)).width())))
            }
            _ => err("async copy destination must be a workgroup place"),
        }
    }

    /// Structured selection with a value, used to guard actual memory reads.
    /// OpSelect would execute the short-tail load even when the pointer is OOB.
    fn conditional_value(&mut self, pred: u32, ty: TyId,
        yes: impl FnOnce(&mut Self) -> u32, no: impl FnOnce(&mut Self) -> u32) -> u32 {
        let then = self.b.id();
        let other = self.b.id();
        let merge = self.b.id();
        self.emit(OP_SELECTION_MERGE, &[merge, 0]);
        self.emit(OP_BRANCH_CONDITIONAL, &[pred, then, other]);
        self.label(then);
        let y = yes(self);
        let yl = self.f.label;
        self.branch(merge);
        self.label(other);
        let n = no(self);
        let nl = self.f.label;
        self.branch(merge);
        self.label(merge);
        self.ins(OP_PHI, ty, &[y, yl, n, nl])
    }

    fn physical_read(&mut self, address: u32, offset: u32, ty: TyId) -> u32 {
        let off = self.const_bits(IrScalar::U64, offset as u64);
        let at = self.ins(OP_I_ADD, TY_U64, &[address, off]);
        let ptr = self.ptr_ty(SC_PHYSICAL_STORAGE_BUFFER, ty);
        let id = self.ins_id(OP_CONVERT_U_TO_PTR, ptr, &[at]);
        self.load(Ptr { id, ty, sc: SC_PHYSICAL_STORAGE_BUFFER })
    }

    fn async_copy(&mut self, args: &[ExprId], bytes: u32) -> Result<(), String> {
        let (g, start) = self.workgroup_offset(args[0])?;
        let source = self.place(args[1])?;
        if source.sc != SC_PHYSICAL_STORAGE_BUFFER { return err("async copy requires a storage source") }
        let address = self.ins(OP_CONVERT_PTR_TO_U, TY_U64, &[source.id]);
        let n = self.value(args[2])?;
        let literal = match self.func().exprs[args[2] as usize].kind {
            ExprKind::Lit(IrLit::U32(v)) => Some(v),
            _ => None,
        };
        let root_ty = self.m.globals[g as usize].ty;
        let root = self.global_var(g);
        let unit = smallest_scalar_width(self.m, root_ty);
        for i in (0..bytes).step_by(8) {
            let full = |g: &mut Self| g.physical_read(address, i, TY_U64);
            let short = |g: &mut Self| {
                let mut word = g.const_bits(IrScalar::U64, 0);
                for k in 0..8 {
                    if literal.is_some_and(|v| i + k >= v) { break }
                    g.b.capability(CAP_STORAGE_BUFFER_8BIT_ACCESS);
                    g.b.extension("SPV_KHR_8bit_storage");
                    let load = |g: &mut Self| {
                        let b = g.physical_read(address, i + k, TY_U8);
                        g.ins(OP_U_CONVERT, TY_U64, &[b])
                    };
                    let b = if literal.is_some() { load(g) } else {
                        let idx = g.b.const_u32(i + k);
                        let valid = g.ins(OP_U_GREATER_THAN, TY_BOOL, &[n, idx]);
                        g.conditional_value(valid, TY_U64, load, |g| g.const_bits(IrScalar::U64, 0))
                    };
                    let shift = g.b.const_u32(8 * k);
                    let part = g.ins(OP_SHIFT_LEFT_LOGICAL, TY_U64, &[b, shift]);
                    word = g.ins(OP_BITWISE_OR, TY_U64, &[word, part]);
                }
                word
            };
            let word = if let Some(v) = literal {
                if v >= i + 8 { full(self) } else { short(self) }
            } else {
                let end = self.b.const_u32(i + 8);
                let valid = self.ins(OP_U_GREATER_THAN_EQUAL, TY_BOOL, &[n, end]);
                self.conditional_value(valid, TY_U64, full, short)
            };
            for k in (0..8).step_by(unit as usize) {
                let at = self.uint_imm(OP_I_ADD, start, i + k);
                self.async_store(&self.m.get(root_ty).clone(), &mut vec![root], at, word, k)?;
            }
        }
        Ok(())
    }

    /// Descend the declared destination layout, then emit a naturally typed
    /// store. Each aligned scalar is written once. Padding has no typed value.
    fn async_store(&mut self, ty: &IrTy, path: &mut Vec<u32>, offset: u32, word: u32, byte: u32) -> Result<(), String> {
        let (child, stride, count) = match *ty {
            IrTy::Scalar(s) => {
                if byte % s.width() != 0 { return Ok(()) }
                let bits = if byte == 0 { word } else {
                    let shift = self.b.const_u32(byte * 8);
                    self.ins(OP_SHIFT_RIGHT_LOGICAL, TY_U64, &[word, shift])
                };
                let unsigned = match s.width() { 1 => TY_U8, 2 => TY_U16, 4 => TY_U32, _ => TY_U64 };
                let bits = if unsigned == TY_U64 { bits } else { self.ins(OP_U_CONVERT, unsigned, &[bits]) };
                let ty = s.ty_id();
                let val = if self.ty(unsigned) == self.ty(ty) { bits } else if s == IrScalar::Bool {
                    let zero = self.b.const_u32(0);
                    self.ins(OP_I_NOT_EQUAL, TY_BOOL, &[bits, zero])
                } else { self.ins(OP_BITCAST, ty, &[bits]) };
                let ptr = self.access_chain(SC_WORKGROUP, ty, path);
                self.store_ptr(ptr, val);
                return Ok(());
            }
            IrTy::Array(e, _) => (self.m.get(e).clone(), ir_array_stride(self.m, e), None),
            IrTy::Vec(n, s) => (IrTy::Scalar(s), s.width(), (n == 3).then_some(3)),
            IrTy::Mat(_, r) => (IrTy::Vec(r, IrScalar::F32), if r == 2 { 8 } else { 16 }, None),
            IrTy::Struct(si) => {
                let fields = self.m.structs[si as usize].fields.clone();
                let offsets = ir_struct_offsets(self.m, si);
                for (i, field) in fields.iter().enumerate() {
                    let rel = self.uint_imm(OP_I_SUB, offset, offsets[i]);
                    let size = self.b.const_u32(ir_layout(self.m, field.ty).0);
                    let pred = self.ins(OP_U_LESS_THAN, TY_BOOL, &[rel, size]);
                    let merge = self.start_if(pred);
                    path.push(self.b.const_u32(i as u32));
                    self.async_store(&self.m.get(field.ty).clone(), path, rel, word, byte)?;
                    path.pop();
                    self.branch(merge);
                    self.label(merge);
                }
                return Ok(());
            }
            _ => return err("async copy destination must have a concrete data layout"),
        };
        let index = self.uint_imm(OP_U_DIV, offset, stride);
        let rel = self.uint_imm(OP_U_MOD, offset, stride);
        let merge = count.map(|n| {
            let n = self.b.const_u32(n);
            let pred = self.ins(OP_U_LESS_THAN, TY_BOOL, &[index, n]);
            self.start_if(pred)
        });
        path.push(index);
        self.async_store(&child, path, rel, word, byte)?;
        path.pop();
        if let Some(merge) = merge {
            self.branch(merge);
            self.label(merge);
        }
        Ok(())
    }

    fn start_if(&mut self, predicate: u32) -> u32 {
        let then = self.b.id();
        let merge = self.b.id();
        self.emit(OP_SELECTION_MERGE, &[merge, 0]);
        self.emit(OP_BRANCH_CONDITIONAL, &[predicate, then, merge]);
        self.label(then);
        merge
    }

    fn builtin(&mut self, op: Builtin, args: &[ExprId], ty: TyId) -> Result<u32, String> {
        use Builtin::*;
        match op {
            CooperativeLoad | CooperativeStore if self.fallback => return self.matrix_io(op,ty,args),
            CooperativeMulAdd | CooperativeMulAddScaled if self.fallback => return self.fallback_mma(ty,args),
            CooperativeScale if self.fallback => return self.matrix_elements(op,ty,args),
            CooperativeLen | CooperativeRowOf | CooperativeColOf | CooperativeGet | CooperativeSet |
            CooperativeRowMax | CooperativeRowSum | CooperativeRowScale | CooperativeRepackCToA =>
                return self.matrix_elements(op,ty,args),
            _ => {}
        }
        let rs = self.scalar_of(ty);
        let rn = self.lanes(ty).max(1);
        let t = self.ty(ty);
        let gl_float = match op {
            Builtin::Sin => Some(GL_SIN),
            Builtin::Cos => Some(GL_COS),
            Builtin::Tan => Some(GL_TAN),
            Builtin::Asin => Some(GL_ASIN),
            Builtin::Acos => Some(GL_ACOS),
            Builtin::Atan => Some(GL_ATAN),
            Builtin::Sinh => Some(GL_SINH),
            Builtin::Cosh => Some(GL_COSH),
            Builtin::Tanh => Some(GL_TANH),
            Builtin::Asinh => Some(GL_ASINH),
            Builtin::Acosh => Some(GL_ACOSH),
            Builtin::Atanh => Some(GL_ATANH),
            Builtin::Atan2 => Some(GL_ATAN2),
            Builtin::Radians => Some(GL_RADIANS),
            Builtin::Degrees => Some(GL_DEGREES),
            Builtin::Exp => Some(GL_EXP),
            Builtin::Exp2 => Some(GL_EXP2),
            Builtin::Log => Some(GL_LOG),
            Builtin::Log2 => Some(GL_LOG2),
            Builtin::Pow => Some(GL_POW),
            Builtin::Sqrt => Some(GL_SQRT),
            Builtin::InverseSqrt => Some(GL_INVERSE_SQRT),
            Builtin::Floor => Some(GL_FLOOR),
            Builtin::Ceil => Some(GL_CEIL),
            Builtin::Fract => Some(GL_FRACT),
            Builtin::Trunc => Some(GL_TRUNC),
            Builtin::Round => Some(GL_ROUND_EVEN),
            Builtin::Fma => Some(GL_FMA),
            Builtin::Step => Some(GL_STEP),
            Builtin::Smoothstep => Some(GL_SMOOTH_STEP),
            Builtin::Normalize => Some(GL_NORMALIZE),
            Builtin::Cross => Some(GL_CROSS),
            // naga back/spv/block.rs: a scalar mix selector is splatted.
            Builtin::Mix => Some(GL_F_MIX),
            _ => None,
        };
        let promote = rs == IrScalar::BF16 && (gl_float.is_some() || matches!(op, Builtin::Abs |
            Builtin::Min | Builtin::Max | Builtin::Clamp | Builtin::Sign | Builtin::Length |
            Builtin::Distance | Builtin::Dot | Builtin::SubgroupAdd | Builtin::SubgroupMin | Builtin::SubgroupMax));
        let (rs, t) = if promote { (IrScalar::F32, self.vec_id(IrScalar::F32, rn)) } else { (rs, t) };
        if let Some(gl) = gl_float {
            let ids = self.uniform_args(args, rs, rn)?;
            let v = self.ext_id(gl, t, &ids);
            return Ok(if promote { self.f32_to_bf16(v, rn, true) } else { v });
        }
        let result = match op {
            Builtin::Abs => {
                let ids = self.uniform_args(args, rs, rn)?;
                match rs {
                    s if s.is_signed() => self.ext_id(GL_S_ABS, t, &ids),
                    // naga back/spv/block.rs: abs of an unsigned is a copy.
                    s if s.is_int() => self.ins_id(OP_COPY_OBJECT, t, &ids),
                    _ => self.ext_id(GL_F_ABS, t, &ids),
                }
            }
            Builtin::Min | Builtin::Max => {
                let ids = self.uniform_args(args, rs, rn)?;
                let gl = match (op, rs) {
                    (Builtin::Min, s) if s.is_signed() => GL_S_MIN,
                    (Builtin::Min, s) if s.is_int() => GL_U_MIN,
                    (Builtin::Min, _) => GL_F_MIN,
                    (_, s) if s.is_signed() => GL_S_MAX,
                    (_, s) if s.is_int() => GL_U_MAX,
                    _ => GL_F_MAX,
                };
                self.ext_id(gl, t, &ids)
            }
            Builtin::Clamp => {
                let ids = self.uniform_args(args, rs, rn)?;
                if ids.len() != 3 {
                    return err("clamp takes 3 arguments");
                }
                // naga back/spv/block.rs: integer clamp as max then min.
                match rs {
                    s if s.is_signed() => {
                        let x = self.ext_id(GL_S_MAX, t, &[ids[0], ids[1]]);
                        self.ext_id(GL_S_MIN, t, &[x, ids[2]])
                    }
                    s if s.is_int() => {
                        let x = self.ext_id(GL_U_MAX, t, &[ids[0], ids[1]]);
                        self.ext_id(GL_U_MIN, t, &[x, ids[2]])
                    }
                    _ => self.ext_id(GL_F_CLAMP, t, &ids),
                }
            }
            Builtin::Sign => {
                let ids = self.uniform_args(args, rs, rn)?;
                if rs.is_int() && !rs.is_signed() {
                    let one = self.splat_const(rs, rn, 1.0);
                    self.ext_id(GL_U_MIN, t, &[ids[0], one])
                } else {
                    self.ext_id(if rs.is_signed() { GL_S_SIGN } else { GL_F_SIGN }, t, &ids)
                }
            }
            Builtin::Length | Builtin::Distance => {
                let at = self.ety(args[0]);
                let n = self.lanes(at).max(1);
                let s = if promote { IrScalar::F32 } else { self.scalar_of(at) };
                let ids = self.uniform_args(args, s, n)?;
                let gl = if op == Builtin::Length { GL_LENGTH } else { GL_DISTANCE };
                self.ext_id(gl, t, &ids)
            }
            Builtin::Dot => {
                let at = self.ety(args[0]);
                let n = self.lanes(at).max(1);
                let s = if promote { IrScalar::F32 } else { self.scalar_of(at) };
                let ids = self.uniform_args(args, s, n)?;
                if s.is_float() {
                    self.ins_id(OP_DOT, t, &ids)
                } else {
                    let vt = self.vec_id(s, n);
                    let prod = self.ins_id(OP_I_MUL, vt, &ids);
                    let mut sum = self.ins_id(OP_COMPOSITE_EXTRACT, t, &[prod, 0]);
                    for k in 1..n {
                        let c = self.ins_id(OP_COMPOSITE_EXTRACT, t, &[prod, k]);
                        sum = self.ins_id(OP_I_ADD, t, &[sum, c]);
                    }
                    sum
                }
            }
            Builtin::Inverse => {
                let v = self.value(args[0])?;
                self.ext_id(GL_MATRIX_INVERSE, t, &[v])
            }
            Builtin::Dpdx | Builtin::Dpdy => {
                let ids = self.uniform_args(args, rs, rn)?;
                let o = if op == Builtin::Dpdx { OP_DPDX } else { OP_DPDY };
                self.ins_id(o, t, &ids)
            }
            Builtin::Unpack2f16 | Builtin::Unpack4u8 => {
                let v = self.value(args[0])?;
                let at = self.ety(args[0]);
                let u = if self.scalar_of(at) == IrScalar::U32 {
                    v
                } else {
                    let ut = self.b.type_u32();
                    self.ins_id(OP_BITCAST, ut, &[v])
                };
                let gl = if op == Builtin::Unpack2f16 { GL_UNPACK_HALF_2X16 } else { GL_UNPACK_UNORM_4X8 };
                self.ext_id(gl, t, &[u])
            }
            Builtin::Unpack2x16Float | Builtin::Unpack2x16Unorm | Builtin::Unpack2x16Snorm | Builtin::Unpack4x8Unorm | Builtin::Unpack4x8Snorm => {
                let v = self.value(args[0])?;
                let gl = match op {
                    Builtin::Unpack2x16Float => GL_UNPACK_HALF_2X16,
                    Builtin::Unpack2x16Unorm => GL_UNPACK_UNORM_2X16,
                    Builtin::Unpack2x16Snorm => GL_UNPACK_SNORM_2X16,
                    Builtin::Unpack4x8Unorm => GL_UNPACK_UNORM_4X8,
                    _ => GL_UNPACK_SNORM_4X8,
                };
                self.ext_id(gl, t, &[v])
            }
            Builtin::TextureNumLevels | Builtin::TextureNumLayers => {
                let &[tex] = args else { return err("expected one texture") };
                let IrTy::Texture(tt) = self.m.get(self.ety(tex)) else { return err("expected a texture") };
                if ty != TY_U32 { return err("texture count must be u32") }
                if op == Builtin::TextureNumLevels {
                    if self.is_storage_image(tex) { return err("storage image has no mip chain") }
                    self.b.capability(CAP_IMAGE_QUERY);
                    let img = self.image_of(tex)?;
                    self.ins_id(OP_IMAGE_QUERY_LEVELS, t, &[img])
                } else {
                    if !image_shape(*tt).2 { return err("expected an array texture") }
                    let (size, _) = self.image_size(tex)?;
                    self.ins_id(OP_COMPOSITE_EXTRACT, t, &[size, 2])
                }
            }
            Builtin::ArrayLength => {
                let g = self.m.array_length_global(self.func(), args).ok_or("expected a runtime storage array")?;
                if self.global_sc(g) == SC_STORAGE_BUFFER {
                    let var = self.global_var(g);
                    self.ins_id(OP_ARRAY_LENGTH, t, &[var, 0])
                } else {
                    let layout = self.compute.as_ref().ok_or("missing array length layout")?;
                    let index = layout.length_slots().position(|(id, _)| id == g).ok_or("missing array length slot")?;
                    let member = self.b.const_u32((layout.slots.len() + index) as u32);
                    let (pc, _) = self.push_constant_member(g);
                    let ptr = self.access_chain(self.block_sc(), TY_U32, &[pc, member]);
                    self.load(ptr)
                }
            }
            Builtin::GlobalId => self.compute_builtin(BUILTIN_GLOBAL_INVOCATION_ID, ty),
            Builtin::LocalId => self.compute_builtin(BUILTIN_LOCAL_INVOCATION_ID, ty),
            Builtin::GroupId => self.compute_builtin(BUILTIN_WORKGROUP_ID, ty),
            Builtin::GroupCount => self.compute_builtin(BUILTIN_NUM_WORKGROUPS, ty),
            Builtin::LocalIndex => self.compute_builtin(BUILTIN_LOCAL_INVOCATION_INDEX, ty),
            Builtin::SubgroupSize | Builtin::SubgroupLane | Builtin::SubgroupId => {
                self.b.capability(CAP_GROUP_NON_UNIFORM);
                let bi = match op {
                    Builtin::SubgroupSize => BUILTIN_SUBGROUP_SIZE,
                    Builtin::SubgroupLane => BUILTIN_SUBGROUP_LOCAL_INVOCATION_ID,
                    _ => BUILTIN_SUBGROUP_ID,
                };
                self.compute_builtin(bi, ty)
            }
            Builtin::Barrier => {
                // The workgroup's storage writes are published to the workgroup too, as Metal's
                // threadgroup_barrier(mem_device | mem_threadgroup) does: workgroup scope, never a
                // device-wide fence (no barrier synchronizes workgroups; across them, atomics).
                let scope = self.b.const_u32(SCOPE_WORKGROUP);
                let sem = self.b.const_u32(SEMANTICS_ACQUIRE_RELEASE | SEMANTICS_WORKGROUP_MEMORY | SEMANTICS_UNIFORM_MEMORY);
                self.emit(OP_CONTROL_BARRIER, &[scope, scope, sem]);
                0
            }
            Builtin::WorkgroupBarrier => {
                // Workgroup execution + workgroup-memory-only fence (no storage-buffer publish).
                let scope = self.b.const_u32(SCOPE_WORKGROUP);
                let sem = self.b.const_u32(SEMANTICS_ACQUIRE_RELEASE | SEMANTICS_WORKGROUP_MEMORY);
                self.emit(OP_CONTROL_BARRIER, &[scope, scope, sem]);
                0
            }
            Builtin::StorageTextureWrite => {
                let image = self.value(args[0])?;
                let coord = self.value(args[1])?;
                let value = self.value(args[2])?;
                let scalar = self.m.scalar_of(self.ety(args[2])).unwrap();
                let value = if self.m.lanes(self.ety(args[2])) <= 1 { self.splat(scalar, 4, value) } else { value };
                self.emit(OP_IMAGE_WRITE, &[image, coord, value]);
                0
            }
            Builtin::StorageTextureRead => {
                let image = self.value(args[0])?;
                let coord = self.value(args[1])?;
                self.ins_id(OP_IMAGE_READ, t, &[image, coord])
            }
            Builtin::SubgroupAdd | Builtin::SubgroupMin | Builtin::SubgroupMax => {
                self.b.capability(CAP_GROUP_NON_UNIFORM);
                self.b.capability(CAP_GROUP_NON_UNIFORM_ARITHMETIC);
                let ids = self.uniform_args(args, rs, rn)?;
                let o = match (op, rs) {
                    (Builtin::SubgroupAdd, s) if s.is_float() => OP_GROUP_NON_UNIFORM_F_ADD,
                    (Builtin::SubgroupAdd, _) => OP_GROUP_NON_UNIFORM_I_ADD,
                    (Builtin::SubgroupMin, s) if s.is_float() => OP_GROUP_NON_UNIFORM_F_MIN,
                    (Builtin::SubgroupMin, s) if s.is_signed() => OP_GROUP_NON_UNIFORM_S_MIN,
                    (Builtin::SubgroupMin, _) => OP_GROUP_NON_UNIFORM_U_MIN,
                    (_, s) if s.is_float() => OP_GROUP_NON_UNIFORM_F_MAX,
                    (_, s) if s.is_signed() => OP_GROUP_NON_UNIFORM_S_MAX,
                    _ => OP_GROUP_NON_UNIFORM_U_MAX,
                };
                let scope = self.b.const_u32(SCOPE_SUBGROUP);
                self.ins_id(o, t, &[scope, GROUP_OPERATION_REDUCE, ids[0]])
            }
            Builtin::SubgroupShuffle | Builtin::SubgroupShuffleXor | Builtin::SubgroupShuffleUp | Builtin::SubgroupShuffleDown => {
                self.b.capability(CAP_GROUP_NON_UNIFORM);
                self.b.capability(if matches!(op, Builtin::SubgroupShuffleUp | Builtin::SubgroupShuffleDown) {
                    CAP_GROUP_NON_UNIFORM_SHUFFLE_RELATIVE
                } else { CAP_GROUP_NON_UNIFORM_SHUFFLE });
                if args.len() != 2 {
                    return err("subgroup shuffles take a value and a lane");
                }
                let v = self.uniform_args(&args[..1], rs, rn)?[0];
                let lane = self.value(args[1])?;
                let lt = self.ety(args[1]);
                let lane = self.convert(lane, lt, TY_U32)?;
                let o = match op {
                    Builtin::SubgroupShuffle => OP_GROUP_NON_UNIFORM_SHUFFLE,
                    Builtin::SubgroupShuffleXor => OP_GROUP_NON_UNIFORM_SHUFFLE_XOR,
                    Builtin::SubgroupShuffleUp => OP_GROUP_NON_UNIFORM_SHUFFLE_UP,
                    _ => OP_GROUP_NON_UNIFORM_SHUFFLE_DOWN,
                };
                let scope = self.b.const_u32(SCOPE_SUBGROUP);
                self.ins_id(o, t, &[scope, v, lane])
            }
            Builtin::SubgroupFirst => {
                self.b.capability(CAP_GROUP_NON_UNIFORM);
                // BroadcastFirst is in the Ballot capability.
                self.b.capability(CAP_GROUP_NON_UNIFORM_BALLOT);
                let v = self.uniform_args(args, rs, rn)?[0];
                let scope = self.b.const_u32(SCOPE_SUBGROUP);
                self.ins_id(OP_GROUP_NON_UNIFORM_BROADCAST_FIRST, t, &[scope, v])
            }
            Builtin::PackHalf2 => {
                let v = self.value(args[0])?;
                self.ext_id(GL_PACK_HALF_2X16, t, &[v])
            }
            Builtin::ExtractBits => {
                if args.len() != 3 {
                    return err("extract_bits takes a value, an offset and a count");
                }
                let v = self.value(args[0])?;
                let off = self.value(args[1])?;
                let ot = self.ety(args[1]);
                let off = self.convert(off, ot, TY_U32)?;
                let cnt = self.value(args[2])?;
                let ct = self.ety(args[2]);
                let cnt = self.convert(cnt, ct, TY_U32)?;
                let o = if rs == IrScalar::I32 { OP_BIT_FIELD_S_EXTRACT } else { OP_BIT_FIELD_U_EXTRACT };
                self.ins_id(o, t, &[v, off, cnt])
            }
            Builtin::Dot4U8 | Builtin::Dot4I8 | Builtin::Dot4U8I8 => {
                self.b.capability(CAP_DOT_PRODUCT);
                self.b.capability(CAP_DOT_PRODUCT_INPUT_4X8_BIT_PACKED);
                self.b.extension("SPV_KHR_integer_dot_product");
                let a = self.value(args[0])?;
                let b = self.value(args[1])?;
                // All packed operands are 32-bit bit strings. SUDot takes the signed input first.
                let (code, x, y) = match op {
                    Builtin::Dot4U8 => (OP_U_DOT, a, b),
                    Builtin::Dot4I8 => (OP_S_DOT, a, b),
                    _ => (OP_SU_DOT, b, a),
                };
                self.ins_id(code, t, &[x, y, PACKED_VECTOR_FORMAT_4X8_BIT])
            }
            Builtin::AtomicAdd | Builtin::AtomicSub | Builtin::AtomicMin | Builtin::AtomicMax
            | Builtin::AtomicAnd | Builtin::AtomicOr | Builtin::AtomicXor
            | Builtin::AtomicLoad | Builtin::AtomicStore | Builtin::AtomicCas | Builtin::AtomicExch => {
                let p = self.place(args[0])?;
                let scope = match p.sc {
                    SC_WORKGROUP => SCOPE_WORKGROUP,
                    SC_PHYSICAL_STORAGE_BUFFER | SC_STORAGE_BUFFER => SCOPE_DEVICE,
                    _ => return err("atomic operations need a workgroup or device buffer element"),
                };
                if scope == SCOPE_DEVICE && self.b.memory_model == 3 {
                    self.b.capability(CAP_VULKAN_MEMORY_MODEL_DEVICE_SCOPE);
                }
                let scope = self.b.const_u32(scope);
                let sem = self.b.const_u32(0);
                if op == Builtin::AtomicLoad {
                    return Ok(self.ins(OP_ATOMIC_LOAD, p.ty, &[p.id, scope, sem]));
                }
                let v = self.value(args[1])?;
                let v = self.convert(v, self.ety(args[1]), p.ty)?;
                if op == Builtin::AtomicStore {
                    self.emit(OP_ATOMIC_STORE, &[p.id, scope, sem, v]);
                    return Ok(0);
                }
                let code = match op {
                    Builtin::AtomicCas => {
                        let desired = self.value(args[2])?;
                        let desired = self.convert(desired, self.ety(args[2]), p.ty)?;
                        return Ok(self.ins(OP_ATOMIC_COMPARE_EXCHANGE, p.ty, &[p.id, scope, sem, sem, desired, v]));
                    }
                    Builtin::AtomicExch => OP_ATOMIC_EXCHANGE,
                    Builtin::AtomicSub => OP_ATOMIC_I_SUB,
                    Builtin::AtomicAnd => OP_ATOMIC_AND,
                    Builtin::AtomicOr => OP_ATOMIC_OR,
                    Builtin::AtomicXor => OP_ATOMIC_XOR,
                    Builtin::AtomicMin => if rs.is_signed() { OP_ATOMIC_S_MIN } else { OP_ATOMIC_U_MIN },
                    Builtin::AtomicMax => if rs.is_signed() { OP_ATOMIC_S_MAX } else { OP_ATOMIC_U_MAX },
                    _ if p.ty == TY_F32 => {
                        if self.shared_word_ptrs.contains(&p.id) || (p.sc == SC_PHYSICAL_STORAGE_BUFFER
                            && self.spirv_flags & SPIRV_EMULATE_F32_ATOMIC_BUFFER != 0) {
                            let ptr = if p.sc == SC_WORKGROUP { p.id } else {
                                let address = self.ins(OP_CONVERT_PTR_TO_U, TY_U64, &[p.id]);
                                let word_ptr = self.ptr_ty(p.sc, TY_U32);
                                self.ins_id(OP_CONVERT_U_TO_PTR, word_ptr, &[address])
                            };
                            let initial = self.ins(OP_ATOMIC_LOAD, TY_U32, &[ptr, scope, sem]);
                            let start = self.f.label;
                            let header = self.b.id();
                            let retry = self.b.id();
                            let merge = self.b.id();
                            let observed = self.b.id();
                            self.branch(header);
                            self.label(header);
                            let expected = self.ins(OP_PHI, TY_U32, &[initial, start, observed, retry]);
                            let old = self.ins(OP_BITCAST, TY_F32, &[expected]);
                            let sum = self.ins(OP_F_ADD, TY_F32, &[old, v]);
                            let next = self.ins(OP_BITCAST, TY_U32, &[sum]);
                            let uint = self.b.type_u32();
                            self.emit(OP_ATOMIC_COMPARE_EXCHANGE, &[uint, observed, ptr, scope, sem, sem, next, expected]);
                            let success = self.ins(OP_I_EQUAL, TY_BOOL, &[expected, observed]);
                            self.emit(OP_LOOP_MERGE, &[merge, retry, 0]);
                            self.emit(OP_BRANCH_CONDITIONAL, &[success, merge, retry]);
                            self.label(retry);
                            self.branch(header);
                            self.label(merge);
                            return Ok(old);
                        }
                        self.b.capability(CAP_ATOMIC_FLOAT32_ADD_EXT);
                        self.b.extension("SPV_EXT_shader_atomic_float_add");
                        OP_ATOMIC_F_ADD_EXT
                    }
                    _ => OP_ATOMIC_I_ADD,
                };
                self.ins(code, p.ty, &[p.id, scope, sem, v])
            }
            Builtin::IsNan | Builtin::IsInf => {
                let v = self.value(args[0])?;
                let v = self.convert(v, self.ety(args[0]), TY_F32)?;
                self.ins_id(if op == Builtin::IsNan { OP_IS_NAN } else { OP_IS_INF }, t, &[v])
            }
            Builtin::PopCount | Builtin::BitReverse | Builtin::Clz => {
                let x = self.value(args[0])?;
                if op == Builtin::Clz {
                    let top = self.ext_id(GL_FIND_U_MSB, t, &[x]);
                    let bits = self.b.const_u32(31);
                    self.ins_id(OP_I_SUB, t, &[bits, top])
                } else {
                    self.ins_id(if op == Builtin::PopCount { OP_BIT_COUNT } else { OP_BIT_REVERSE }, t, &[x])
                }
            }
            Builtin::MulHi => {
                let a = self.value(args[0])?;
                let b = self.value(args[1])?;
                let pair = self.b.intern_type(OP_TYPE_STRUCT, &[t, t]);
                let v = self.ins_id(if rs.is_signed() { OP_S_MUL_EXTENDED } else { OP_U_MUL_EXTENDED }, pair, &[a, b]);
                self.ins_id(OP_COMPOSITE_EXTRACT, t, &[v, 1])
            }
            Builtin::BytePerm => {
                let a = self.value(args[0])?;
                let b = self.value(args[1])?;
                let control = self.value(args[2])?;
                self.byte_perm(a, b, control)
            }
            Builtin::Erf => {
                let x = self.value(args[0])?;
                self.erf(x)
            }
            Builtin::F32ToBf16Rn | Builtin::F32ToBf16Trunc => {
                let x = self.value(args[0])?;
                self.f32_to_bf16(x, 1, op == Builtin::F32ToBf16Rn)
            }
            Builtin::PackBf16x2 | Builtin::PackF8E4M3x2 | Builtin::PackF4E2M1x2 |
            Builtin::UnpackBf16x2 | Builtin::UnpackF8E4M3x2 | Builtin::UnpackF4E2M1x2 => {
                let x = self.value(args[0])?;
                self.quant_pair(op, x)
            }
            Builtin::SubgroupBarrier | Builtin::SubgroupBallot | Builtin::SubgroupAll | Builtin::SubgroupAny => {
                self.b.capability(CAP_GROUP_NON_UNIFORM);
                let scope = self.b.const_u32(SCOPE_SUBGROUP);
                if op == Builtin::SubgroupBarrier {
                    let semantics = self.b.const_u32(SEMANTICS_ACQUIRE_RELEASE | SEMANTICS_WORKGROUP_MEMORY);
                    self.emit(OP_CONTROL_BARRIER, &[scope, scope, semantics]);
                    0
                } else {
                    let pred = self.value(args[0])?;
                    if op == Builtin::SubgroupBallot {
                        self.b.capability(CAP_GROUP_NON_UNIFORM_BALLOT);
                        let lanes = self.vec_id(IrScalar::U32, 4);
                        let mask = self.ins_id(OP_GROUP_NON_UNIFORM_BALLOT, lanes, &[scope, pred]);
                        self.ins_id(OP_COMPOSITE_EXTRACT, t, &[mask, 0])
                    } else {
                        self.b.capability(CAP_GROUP_NON_UNIFORM_VOTE);
                        self.ins_id(if op == Builtin::SubgroupAll { OP_GROUP_NON_UNIFORM_ALL } else { OP_GROUP_NON_UNIFORM_ANY }, t, &[scope, pred])
                    }
                }
            }
            Builtin::AsyncCommit | Builtin::AsyncWaitAll | Builtin::AsyncWait => 0,
            Builtin::AsyncCopy16 | Builtin::AsyncCopy8 => {
                self.async_copy(args, if op == Builtin::AsyncCopy16 { 16 } else { 8 })?;
                0
            }
            Builtin::CooperativeLoad | Builtin::CooperativeStore => {
                let p = self.place(args[0])?;
                let store = op == Builtin::CooperativeStore;
                let offset = usize::from(store);
                let stride = self.value(args[1 + offset])?;
                let layout = self.value(args[2 + offset])?;
                let mut operands = if store {
                    let matrix = self.value(args[1])?;
                    vec![p.id, matrix, layout, stride]
                } else { vec![p.id, layout, stride] };
                if p.sc == SC_PHYSICAL_STORAGE_BUFFER {
                    // The array element's natural alignment is guaranteed by
                    // its address and index, including packed vector arrays.
                    operands.extend_from_slice(&[MEMORY_ACCESS_ALIGNED | self.shared_memory_access(p), ir_layout(self.m, p.ty).1]);
                } else {
                    operands.push(self.shared_memory_access(p));
                }
                if store { self.emit(OP_COOPERATIVE_MATRIX_STORE_KHR, &operands); 0 }
                else { self.ins_id(OP_COOPERATIVE_MATRIX_LOAD_KHR, t, &operands) }
            }
            Builtin::CooperativeMulAdd => {
                let mut operands = Vec::new();
                let mut signed = 0;
                for (i, a) in args.iter().enumerate() {
                    operands.push(self.value(*a)?);
                    if let IrTy::CooperativeMatrix(m) = self.m.get(self.ety(*a)) {
                        if m.scalar.is_signed() { signed |= 1 << i; }
                    }
                }
                if let IrTy::CooperativeMatrix(m) = self.m.get(ty) {
                    if m.scalar.is_signed() { signed |= 8; }
                }
                operands.push(signed);
                self.ins_id(OP_COOPERATIVE_MATRIX_MUL_ADD_KHR, t, &operands)
            }
            Builtin::CooperativeScale => {
                let IrTy::CooperativeMatrix(matrix) = *self.m.get(ty) else { return err("scale requires a cooperative matrix"); };
                let a = self.value(args[0])?;
                let scale = self.cooperative_component_value(args[1], matrix.scalar)?;
                if matrix.scalar.is_float() { self.ins_id(OP_MATRIX_TIMES_SCALAR, t, &[a, scale]) }
                else {
                    let b = self.ins_id(OP_COMPOSITE_CONSTRUCT, t, &[scale]);
                    self.ins_id(OP_I_MUL, t, &[a, b])
                }
            }
            _ => return err("unsupported builtin"),
        };
        Ok(if promote { self.f32_to_bf16(result, rn, true) } else { result })
    }

    // ---- textures ----

    /// Whether texture expression `tex` is a video texture (a combined image sampler).
    fn is_video(&self, tex: ExprId) -> bool {
        matches!(self.m.get(self.ety(tex)), IrTy::Texture(TextureType::TextureVideo))
    }

    fn combined_image(&mut self, tex: ExprId) -> Option<(u32, u32)> {
        let ExprKind::Global(g) = self.func().exprs[tex as usize].kind else { return None };
        if !self.descriptor(g)?.combined { return None }
        let var = self.global_var(g);
        let image = self.ty(self.ety(tex));
        let sampled = self.b.type_sampled_image(image);
        Some((self.ins_id(OP_LOAD, sampled, &[var]), image))
    }

    /// The image of texture expression `tex` (a video texture's, out of its combined sampler).
    fn image_of(&mut self, tex: ExprId) -> Result<u32, String> {
        if let Some((v, image)) = self.combined_image(tex) {
            return Ok(self.ins_id(OP_IMAGE, image, &[v]));
        }
        let v = self.value(tex)?;
        if !self.is_video(tex) {
            return Ok(v);
        }
        let f = self.b.type_f32();
        let image = self.b.type_image(f, DIM_2D, false, false);
        Ok(self.ins_id(OP_IMAGE, image, &[v]))
    }

    fn sampled_image(&mut self, tex: ExprId, sampler: u32) -> Result<u32, String> {
        if let Some((v, _)) = self.combined_image(tex) { return Ok(v) }
        if self.is_video(tex) {
            return self.value(tex);
        }
        let img = self.value(tex)?;
        let tex_ty = self.ety(tex);
        let it = self.ty(tex_ty);
        let sg = match self.find_global(IrGlobalKind::Sampler(sampler)) {
            Some(g) => g,
            None => return err("a texture sample without its sampler"),
        };
        let sp = self.global_ptr(sg);
        let smp = self.load(sp);
        let st = self.b.type_sampled_image(it);
        Ok(self.ins_id(OP_SAMPLED_IMAGE, st, &[img, smp]))
    }

    fn sample(&mut self, s: &IrSample, ty: TyId) -> Result<u32, String> {
        let si = self.sampled_image(s.tex, s.sampler)?;
        let coord = self.value(s.coord)?;
        // An arrayed image takes the layer as the coordinate's last lane, rounded to nearest by
        // the sampler (as GLSL, HLSL and Metal take it).
        let v4 = self.vec_id(IrScalar::F32, 4);
        let f32t = self.b.type_f32();
        let r = match s.kind {
            SampleKind::Implicit => {
                // only a fragment has derivatives: a vertex or a kernel reads the top level
                if self.stage != IrStage::Fragment {
                    let zero = self.b.const_f32(0.0);
                    self.ins_id(OP_IMAGE_SAMPLE_EXPLICIT_LOD, v4, &[si, coord, IMAGE_OPERAND_LOD, zero])
                } else {
                    self.ins_id(OP_IMAGE_SAMPLE_IMPLICIT_LOD, v4, &[si, coord])
                }
            }
            SampleKind::Lod => {
                let lod = self.value(s.lod)?;
                self.ins_id(OP_IMAGE_SAMPLE_EXPLICIT_LOD, v4, &[si, coord, IMAGE_OPERAND_LOD, lod])
            }
            SampleKind::Bias => {
                if self.stage != IrStage::Fragment {
                    let zero = self.b.const_f32(0.0);
                    self.ins_id(OP_IMAGE_SAMPLE_EXPLICIT_LOD, v4, &[si, coord, IMAGE_OPERAND_LOD, zero])
                } else {
                    let bias = self.value(s.lod)?;
                    self.ins_id(OP_IMAGE_SAMPLE_IMPLICIT_LOD, v4, &[si, coord, IMAGE_OPERAND_BIAS, bias])
                }
            }
            SampleKind::Video => {
                let zero = self.b.const_f32(0.0);
                self.ins_id(OP_IMAGE_SAMPLE_EXPLICIT_LOD, v4, &[si, coord, IMAGE_OPERAND_LOD, zero])
            }
            SampleKind::Grad => {
                let dx = self.value(s.dx)?;
                let dy = self.value(s.dy)?;
                self.ins_id(OP_IMAGE_SAMPLE_EXPLICIT_LOD, v4, &[si, coord, IMAGE_OPERAND_GRAD, dx, dy])
            }
            SampleKind::CompareLevel0 => {
                let reference = self.value(s.reference)?;
                let zero = self.b.const_f32(0.0);
                return Ok(self.ins_id(OP_IMAGE_SAMPLE_DREF_EXPLICIT_LOD, f32t, &[si, coord, reference, IMAGE_OPERAND_LOD, zero]));
            }
        };
        if ty == TY_F32 {
            return Ok(self.ins_id(OP_COMPOSITE_EXTRACT, f32t, &[r, 0]));
        }
        Ok(r)
    }

    fn is_storage_image(&self, tex: ExprId) -> bool {
        matches!(self.func().exprs[tex as usize].kind, ExprKind::Global(g)
            if matches!(self.m.globals[g as usize].kind, IrGlobalKind::StorageTexture(_)))
    }

    /// Full query result, including the final layer count of an array view.
    fn image_size(&mut self, tex: ExprId) -> Result<(u32, u32), String> {
        self.b.capability(CAP_IMAGE_QUERY);
        let img = self.image_of(tex)?;
        let tex_ty = self.ety(tex);
        let tt = match self.m.get(tex_ty) {
            IrTy::Texture(t) => *t,
            _ => return err("size() of a non-texture"),
        };
        let (dim, _, arrayed) = image_shape(tt);
        let n = if dim == DIM_3D || arrayed { 3 } else { 2 };
        let qt = self.vec_id(IrScalar::U32, n);
        let size = if self.is_storage_image(tex) {
            self.ins_id(OP_IMAGE_QUERY_SIZE, qt, &[img])
        } else {
            let lod = self.b.const_u32(0);
            self.ins_id(OP_IMAGE_QUERY_SIZE_LOD, qt, &[img, lod])
        };
        Ok((size, n))
    }

    fn tex_size(&mut self, tex: ExprId, ty: TyId) -> Result<u32, String> {
        let (size, n) = self.image_size(tex)?;
        let size = if n == 3 && self.lanes(ty) == 2 {
            let u2 = self.vec_id(IrScalar::U32, 2);
            self.ins_id(OP_VECTOR_SHUFFLE, u2, &[size, size, 0, 1])
        } else {
            size
        };
        if self.scalar_of(ty) == IrScalar::U32 {
            return Ok(size);
        }
        let t = self.ty(ty);
        Ok(self.ins_id(OP_CONVERT_U_TO_F, t, &[size]))
    }

    fn tex_load(&mut self, tex: ExprId, coord: ExprId, layer: ExprId, lod: ExprId, ty: TyId) -> Result<u32, String> {
        let img = self.image_of(tex)?;
        let c = self.value(coord)?;
        let c = if layer != NO_EXPR {
            let l = self.value(layer)?;
            let lt = self.ety(layer);
            let l = self.convert(l, lt, TY_I32)?;
            let i = self.b.type_i32();
            let x = self.ins_id(OP_COMPOSITE_EXTRACT, i, &[c, 0]);
            let y = self.ins_id(OP_COMPOSITE_EXTRACT, i, &[c, 1]);
            let v3 = self.vec_id(IrScalar::I32, 3);
            self.ins_id(OP_COMPOSITE_CONSTRUCT, v3, &[x, y, l])
        } else {
            c
        };
        let lod = if lod == NO_EXPR { self.b.const_i32(0) } else { self.value(lod)? };
        let v4 = self.vec_id(IrScalar::F32, 4);
        let r = self.ins_id(OP_IMAGE_FETCH, v4, &[img, c, IMAGE_OPERAND_LOD, lod]);
        if ty == TY_F32 {
            let f = self.b.type_f32();
            return Ok(self.ins_id(OP_COMPOSITE_EXTRACT, f, &[r, 0]));
        }
        Ok(r)
    }

    /// The pass matrices: the draw pass uniform buffer's field, in XR the
    /// `_r` one for the right view.
    fn pass_matrix(&mut self, which: PassMatrix, ty: TyId) -> Result<u32, String> {
        let (name, name_r) = match which {
            PassMatrix::CameraProjection => (id!(camera_projection), id!(camera_projection_r)),
            PassMatrix::CameraView => (id!(camera_view), id!(camera_view_r)),
            PassMatrix::DepthProjection => (id!(depth_projection), id!(depth_projection_r)),
            PassMatrix::DepthView => (id!(depth_view), id!(depth_view_r)),
            PassMatrix::CameraInv => (id!(camera_inv), id!(camera_inv_r)),
        };
        let mut pass = None;
        for (i, g) in self.m.globals.iter().enumerate() {
            if g.kind == IrGlobalKind::Io(IrIo::UniformBuffer) && g.name == id!(draw_pass) {
                pass = Some(i as GlobalId);
            }
        }
        let Some(pass) = pass else {
            return err("the pass matrices need the draw pass uniforms");
        };
        let pty = self.m.globals[pass as usize].ty;
        let IrTy::Struct(si) = self.m.get(pty).clone() else {
            return err("the draw pass uniforms are not a struct");
        };
        let mut idx = None;
        let mut idx_r = None;
        for (k, f) in self.m.structs[si as usize].fields.iter().enumerate() {
            if f.name == name {
                idx = Some(k as u32);
            }
            if f.name == name_r {
                idx_r = Some(k as u32);
            }
        }
        let Some(idx) = idx else {
            return err("the draw pass uniforms lack a matrix");
        };
        let p = self.global_ptr(pass);
        let load_field = |g: &mut Gen, k: u32| -> u32 {
            let c = g.b.const_u32(k);
            let pt = g.ptr_ty(p.sc, ty);
            let fp = g.ins_id(OP_ACCESS_CHAIN, pt, &[p.id, c]);
            g.ins(OP_LOAD, ty, &[fp])
        };
        let base = load_field(self, idx);
        let (true, Some(idx_r)) = (self.xr, idx_r) else {
            return Ok(base);
        };
        let right = load_field(self, idx_r);
        let view = match self.find_global(IrGlobalKind::ViewId) {
            Some(g) => {
                let vp = self.global_ptr(g);
                self.load(vp)
            }
            None => return Ok(base),
        };
        let zero = self.b.const_i32(0);
        let bt = self.b.type_bool();
        let is_right = self.ins_id(OP_I_NOT_EQUAL, bt, &[view, zero]);
        // OpSelect of a matrix needs SPIR-V 1.4: select column by column.
        let (c, r) = match self.m.get(ty) {
            IrTy::Mat(c, r) => (*c as u32, *r as u32),
            _ => return Ok(base),
        };
        let col = self.vec_id(IrScalar::F32, r);
        let bv = self.vec_id(IrScalar::Bool, r);
        let cond = self.splat(IrScalar::Bool, r, is_right);
        let _ = bv;
        let mut cols = Vec::new();
        for k in 0..c {
            let a = self.ins_id(OP_COMPOSITE_EXTRACT, col, &[right, k]);
            let b = self.ins_id(OP_COMPOSITE_EXTRACT, col, &[base, k]);
            cols.push(self.ins_id(OP_SELECT, col, &[cond, a, b]));
        }
        let t = self.ty(ty);
        Ok(self.ins_id(OP_COMPOSITE_CONSTRUCT, t, &cols))
    }
}

fn smallest_scalar_width(m: &IrModule, ty: TyId) -> u32 {
    match m.get(ty) {
        IrTy::Scalar(s) | IrTy::Vec(_, s) => s.width(),
        IrTy::Array(e, _) => smallest_scalar_width(m, *e),
        IrTy::Struct(i) => m.structs[*i as usize].fields.iter().map(|f| smallest_scalar_width(m, f.ty)).min().unwrap_or(1),
        _ => 4,
    }
}

/// Storage capabilities follow the lane width even inside nested aggregates.
fn ty_has_width(m: &IrModule, ty: TyId, width: u32) -> bool {
    match m.get(ty) {
        IrTy::Scalar(s) | IrTy::Vec(_, s) => s.width() == width,
        IrTy::Array(e, _) => ty_has_width(m, *e, width),
        IrTy::Struct(i) => m.structs[*i as usize].fields.iter().any(|f| ty_has_width(m, f.ty, width)),
        _ => false,
    }
}

fn image_shape(tt: TextureType) -> (u32, bool, bool) {
    match tt {
        TextureType::Texture1d | TextureType::Texture2d | TextureType::TextureVideo => (DIM_2D, false, false),
        TextureType::Texture1dArray | TextureType::Texture2dArray => (DIM_2D, false, true),
        TextureType::Texture3d | TextureType::Texture3dArray => (DIM_3D, false, false),
        TextureType::TextureCube => (DIM_CUBE, false, false),
        TextureType::TextureCubeArray => (DIM_CUBE, false, true),
        TextureType::TextureDepth => (DIM_2D, true, false),
        TextureType::TextureDepthArray => (DIM_2D, true, true),
    }
}

/// An f32 as IEEE half bits (round to nearest even).
fn f32_to_f16_bits(v: f32) -> u32 {
    let x = v.to_bits();
    let sign = (x >> 16) & 0x8000;
    let exp = ((x >> 23) & 0xff) as i32;
    let mant = x & 0x7f_ffff;
    if exp == 0xff {
        return sign | 0x7c00 | if mant != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 0x1f {
        return sign | 0x7c00;
    }
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        let m = (mant | 0x80_0000) >> (1 - e);
        let round = if (m & 0x1fff) > 0x1000 || ((m & 0x1fff) == 0x1000 && (m & 0x2000) != 0) { 1 } else { 0 };
        return sign | ((m >> 13) + round);
    }
    let round = if (mant & 0x1fff) > 0x1000 || ((mant & 0x1fff) == 0x1000 && (mant & 0x2000) != 0) { 1 } else { 0 };
    sign | (((e as u32) << 10) | (mant >> 13)) + round
}

/// A full-screen triangle sampling one texture: the vertex stage places
/// vertex 0..2 by `vertex_index` (uv (0,0), (2,0), (0,2)), the fragment
/// stage samples texture binding 0 with sampler binding 1 (set 0) at the
/// interpolated uv. Entry points `vertex_main` / `fragment_main`.
pub fn fullscreen_blit_spirv() -> (Vec<u32>, Vec<u32>) {
    // Vertex stage.
    let mut b = SpvBuilder::new();
    let void = b.type_void();
    let fn_ty = b.type_function(void, &[]);
    let u32_ty = b.type_u32();
    let f32_ty = b.type_f32();
    let v2 = b.type_vector(f32_ty, 2);
    let v4 = b.type_vector(f32_ty, 4);
    let in_u32 = b.type_pointer(SC_INPUT, u32_ty);
    let out_v4 = b.type_pointer(SC_OUTPUT, v4);
    let out_v2 = b.type_pointer(SC_OUTPUT, v2);
    let vertex_index = b.global_variable(in_u32, SC_INPUT, 0);
    b.decorate(vertex_index, DECO_BUILT_IN, &[BUILTIN_VERTEX_INDEX]);
    let position = b.global_variable(out_v4, SC_OUTPUT, 0);
    b.decorate(position, DECO_BUILT_IN, &[BUILTIN_POSITION]);
    let uv_out = b.global_variable(out_v2, SC_OUTPUT, 0);
    b.decorate(uv_out, DECO_LOCATION, &[0]);
    let one_u = b.const_u32(1);
    let two_u = b.const_u32(2);
    let zero_f = b.const_f32(0.0);
    let one_f = b.const_f32(1.0);
    let two_f = b.const_f32(2.0);
    let ones = b.const_composite(v2, &[one_f, one_f]);
    let main = b.id();
    let mut ids = Vec::new();
    for _ in 0..10 {
        ids.push(b.id());
    }
    let label = b.id();
    let f = &mut b.functions;
    spv_inst(f, OP_FUNCTION, &[void, main, 0, fn_ty]);
    spv_inst(f, OP_LABEL, &[label]);
    spv_inst(f, OP_LOAD, &[u32_ty, ids[0], vertex_index]);
    spv_inst(f, OP_SHIFT_LEFT_LOGICAL, &[u32_ty, ids[1], ids[0], one_u]);
    spv_inst(f, OP_BITWISE_AND, &[u32_ty, ids[2], ids[1], two_u]);
    spv_inst(f, OP_CONVERT_U_TO_F, &[f32_ty, ids[3], ids[2]]);
    spv_inst(f, OP_BITWISE_AND, &[u32_ty, ids[4], ids[0], two_u]);
    spv_inst(f, OP_CONVERT_U_TO_F, &[f32_ty, ids[5], ids[4]]);
    spv_inst(f, OP_COMPOSITE_CONSTRUCT, &[v2, ids[6], ids[3], ids[5]]);
    spv_inst(f, OP_STORE, &[uv_out, ids[6]]);
    spv_inst(f, OP_VECTOR_TIMES_SCALAR, &[v2, ids[7], ids[6], two_f]);
    spv_inst(f, OP_F_SUB, &[v2, ids[8], ids[7], ones]);
    spv_inst(f, OP_COMPOSITE_CONSTRUCT, &[v4, ids[9], ids[8], zero_f, one_f]);
    spv_inst(f, OP_STORE, &[position, ids[9]]);
    spv_inst(f, OP_RETURN, &[]);
    spv_inst(f, OP_FUNCTION_END, &[]);
    b.entry_point(EXEC_MODEL_VERTEX, main, "vertex_main", &[vertex_index, position, uv_out]);
    let vertex = b.finish();

    // Fragment stage.
    let mut b = SpvBuilder::new();
    let void = b.type_void();
    let fn_ty = b.type_function(void, &[]);
    let f32_ty = b.type_f32();
    let v2 = b.type_vector(f32_ty, 2);
    let v4 = b.type_vector(f32_ty, 4);
    let image = b.type_image(f32_ty, DIM_2D, false, false);
    let sampler = b.type_sampler();
    let sampled = b.type_sampled_image(image);
    let image_ptr = b.type_pointer(SC_UNIFORM_CONSTANT, image);
    let sampler_ptr = b.type_pointer(SC_UNIFORM_CONSTANT, sampler);
    let in_v2 = b.type_pointer(SC_INPUT, v2);
    let out_v4 = b.type_pointer(SC_OUTPUT, v4);
    let source = b.global_variable(image_ptr, SC_UNIFORM_CONSTANT, 0);
    b.decorate(source, DECO_DESCRIPTOR_SET, &[0]);
    b.decorate(source, DECO_BINDING, &[0]);
    let source_sampler = b.global_variable(sampler_ptr, SC_UNIFORM_CONSTANT, 0);
    b.decorate(source_sampler, DECO_DESCRIPTOR_SET, &[0]);
    b.decorate(source_sampler, DECO_BINDING, &[1]);
    let uv_in = b.global_variable(in_v2, SC_INPUT, 0);
    b.decorate(uv_in, DECO_LOCATION, &[0]);
    let color = b.global_variable(out_v4, SC_OUTPUT, 0);
    b.decorate(color, DECO_LOCATION, &[0]);
    let main = b.id();
    let mut ids = Vec::new();
    for _ in 0..5 {
        ids.push(b.id());
    }
    let label = b.id();
    let f = &mut b.functions;
    spv_inst(f, OP_FUNCTION, &[void, main, 0, fn_ty]);
    spv_inst(f, OP_LABEL, &[label]);
    spv_inst(f, OP_LOAD, &[image, ids[0], source]);
    spv_inst(f, OP_LOAD, &[sampler, ids[1], source_sampler]);
    spv_inst(f, OP_SAMPLED_IMAGE, &[sampled, ids[2], ids[0], ids[1]]);
    spv_inst(f, OP_LOAD, &[v2, ids[3], uv_in]);
    spv_inst(f, OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[v4, ids[4], ids[2], ids[3]]);
    spv_inst(f, OP_STORE, &[color, ids[4]]);
    spv_inst(f, OP_RETURN, &[]);
    spv_inst(f, OP_FUNCTION_END, &[]);
    b.entry_point(EXEC_MODEL_FRAGMENT, main, "fragment_main", &[uv_in, color]);
    b.execution_mode(main, EXEC_MODE_ORIGIN_UPPER_LEFT);
    (vertex, b.finish())
}

/// Test support: runs `spirv-val` (Vulkan 1.1 rules) on a module when the
/// tool is installed. None when it is not.
pub fn spirv_val(words: &[u32]) -> Option<Result<(), String>> {
    run_spirv_val(words, "vulkan1.1").ok()
}

pub fn spirv_val_env(words: &[u32], env: &str) -> Result<(), String> {
    run_spirv_val(words, env).map_err(|e| format!("spirv-val --target-env {env}: {e}"))?
}

fn run_spirv_val(words: &[u32], env: &str) -> std::io::Result<Result<(), String>> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[relax_api::relax_api(per_side)]
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "makepad-spirv-val-{}-{}.spv",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    std::fs::write(&path, &bytes)?;
    let out = std::process::Command::new("spirv-val")
        .arg("--target-env")
        .arg(env)
        .arg(&path)
        .output();
    let _ = std::fs::remove_file(&path);
    let o = out?;
    if o.status.success() { Ok(Ok(())) }
    else { Ok(Err(format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )))
    }
}
