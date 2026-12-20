//! Compute entry points and their host ABI. Every target shares the original
//! address-slot/parameter byte layout. SPIR-V and PTX consume the addresses;
//! text targets bind buffers separately and leave those slots as padding.
//! Storage images have explicit format and binding reflection, as do sampled
//! textures (read only, through the kernel's samplers). Params past the 128
//! push-constant bytes Vulkan guarantees go in a parameter block on every target.

use crate::shader_ir::*;
use makepad_live_id::LiveId;
use relax_api::relax_api;

#[relax_api(plain)]
#[repr(u32)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ComputeTarget {
    #[default]
    Spirv = 0,
    Msl = 1,
    Hlsl = 2,
    Ptx = 3,
}

/// NVIDIA architecture and associated virtual instruction set.
#[relax_api(plain)]
#[repr(u32)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PtxArch {
    #[default]
    Sm80 = 80,
    Sm86 = 86,
    Sm89 = 89,
    Sm90 = 90,
    Sm100 = 100,
    Sm120 = 120,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum BlockScaleKind {
    Unscaled,
    Ue8m0,
    Ue4m3,
}

impl PtxArch {
    pub const fn from_sm(major: u32, minor: u32) -> Self {
        match major * 10 + minor {
            0..=85 => Self::Sm80,
            86..=88 => Self::Sm86,
            90 => Self::Sm90,
            100 => Self::Sm100,
            120 => Self::Sm120,
            // Architecture-specific "a" targets require an exact device match.
            _ => Self::Sm89,
        }
    }

    pub const fn ptx_version(self) -> &'static str {
        match self {
            Self::Sm80 | Self::Sm86 => "8.0",
            Self::Sm89 => "8.4",
            Self::Sm90 => "8.5",
            Self::Sm100 | Self::Sm120 => "8.7",
        }
    }

    pub const fn target_str(self) -> &'static str {
        match self {
            Self::Sm80 => "sm_80",
            Self::Sm86 => "sm_86",
            Self::Sm89 => "sm_89",
            Self::Sm90 => "sm_90a",
            Self::Sm100 => "sm_100a",
            Self::Sm120 => "sm_120a",
        }
    }

    // PTX ISA 8.7, warp-level mma. The sm_100a block-scaled operation uses
    // tcgen05 with a different operand and execution model.
    pub(crate) fn supports_mma(self, a: CooperativeScalar, b: CooperativeScalar,
        acc: CooperativeScalar, scale: BlockScaleKind) -> bool {
        use BlockScaleKind::*;
        use CooperativeScalar::*;
        use PtxArch::*;
        match ((self, self.ptx_version()), a, b, acc, scale) {
            (_, F16, F16, F16 | F32, Unscaled)
            | (_, BF16, BF16, F32, Unscaled)
            | (_, TF32, TF32, F32, Unscaled)
            | (_, I8 | U8, I8 | U8, I32 | U32, Unscaled) => true,
            ((Sm89, "8.4") | (Sm90, "8.5") | (Sm100 | Sm120, "8.7"),
                F8E4M3 | F8E5M2, F8E4M3 | F8E5M2, F32, Unscaled) => true,
            ((Sm120, "8.7"), F4E2M1, F4E2M1, F32, Ue8m0 | Ue4m3) => true,
            _ => false,
        }
    }

    pub fn supports_fp8_mma(self) -> bool {
        use CooperativeScalar::*;
        self.supports_mma(F8E4M3, F8E4M3, F32, BlockScaleKind::Unscaled)
    }

    pub fn supports_fp4_mma(self) -> bool {
        use CooperativeScalar::*;
        self.supports_mma(F4E2M1, F4E2M1, F32, BlockScaleKind::Ue4m3)
    }
}

pub const SPIRV_EMULATE_F32_ATOMIC_BUFFER: u32 = 1 << 0;
pub const SPIRV_EMULATE_F32_ATOMIC_SHARED: u32 = 1 << 1;
pub const SPIRV_EMULATE_COOPMAT: u32 = 1 << 2;
pub const SPIRV_EMULATE_BF16_COOPMAT: u32 = 1 << 3;

#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ComputeCompileOptions {
    pub target: ComputeTarget,
    pub ptx_arch: PtxArch,
    pub min_blocks_per_sm: u32,
    pub spirv_flags: u32,
}

#[relax_api(plain)]
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StorageTextureFormat {
    R16f,
    R8unorm,
    R32f,
    R32uint,
    Rgba8unorm,
    Rgba16f,
    Rgba32f,
    Rgba32uint,
    Rgba32sint,
    R32sint,
    Rg32f,
    Bgra8unorm,
}

impl StorageTextureFormat {
    pub fn channels(self) -> u32 {
        match self {
            Self::Rgba8unorm | Self::Bgra8unorm | Self::Rgba16f | Self::Rgba32f
            | Self::Rgba32uint | Self::Rgba32sint => 4,
            Self::Rg32f => 2,
            Self::R16f | Self::R8unorm | Self::R32f | Self::R32uint | Self::R32sint => 1,
        }
    }
    pub fn scalar(self) -> IrScalar {
        match self {
            Self::R32uint | Self::Rgba32uint => IrScalar::U32,
            Self::R32sint | Self::Rgba32sint => IrScalar::I32,
            _ => IrScalar::F32,
        }
    }
    pub fn spirv_format(self) -> u32 {
        match self {
            Self::Rgba32f => 1,
            Self::Rgba16f => 2,
            Self::R32f => 3,
            Self::Rgba8unorm | Self::Bgra8unorm => 4,
            Self::R16f => 9,
            Self::Rg32f => 6,
            Self::R8unorm => 15,
            Self::Rgba32sint => 21,
            Self::R32sint => 24,
            Self::Rgba32uint => 30,
            Self::R32uint => 33,
        }
    }
}

#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct StorageTextureBinding {
    pub name: LiveId,
    pub global: GlobalId,
    pub format: StorageTextureFormat,
    /// SPIR-V descriptor set (zero); unused on text targets.
    pub set: u32,
    /// SPIR-V binding, Metal texture index, or HLSL u register.
    pub index: u32,
}

/// A texture a kernel samples, read only. The global carries its shape.
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SampledTextureBinding {
    pub name: LiveId,
    pub global: GlobalId,
    /// Metal texture index or SPIR-V binding (after the storage images), or HLSL t register
    /// (after the read-only buffers).
    pub index: u32,
}

/// A sampler a kernel's samples use (`_s<i>`, i its place in `ComputeLayout::samplers`):
/// Metal declares it in the kernel, HLSL binds it at register s<i>, SPIR-V at the binding
/// after the sampled textures plus i ([`kernel_spirv_binding`]).
#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ComputeSampler {
    /// 0 nearest, 1 linear
    pub filter: u32,
    /// 0 repeat, 1 clamp to edge, 2 clamp to zero, 3 mirrored repeat
    pub address: u32,
}

#[relax_api(plain)]
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferBindingClass {
    DeviceAddress,
    MetalBuffer,
    ShaderResource,
    UnorderedAccess,
}

#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ComputeBufferBinding {
    pub name: LiveId,
    pub global: GlobalId,
    pub class: BufferBindingClass,
    /// Metal buffer / HLSL t or u register. For DeviceAddress this is only
    /// the buffer ordinal; the host writes its address at `offset`.
    pub index: u32,
    /// Eight-byte address slot in the common parameter block (padding on
    /// text targets); for draw shaders, the Vulkan push-constant offset.
    pub offset: u32,
    /// Bytes between adjacent elements, including vec3's std430 padding.
    /// For a block, the trailing array stride or the fixed block size.
    pub stride: u32,
    /// Required base alignment and allocation-size multiple. HLSL raw
    /// buffers require at least four bytes, including packed half buffers.
    pub alignment: u32,
    /// Scalar/vector component type, or raw bytes for a structured buffer.
    pub scalar: IrScalar,
    /// Zero for a struct, whose byte layout is described by stride and alignment.
    pub lanes: u32,
    pub writable: bool,
}

#[relax_api(plain)]
#[repr(C, u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputeSlotKind {
    /// A device buffer address (u64). Writable for `buffer_rw`.
    Buffer { writable: bool },
    /// A param of `lanes` lanes of `scalar`. Fixed aggregates are passed
    /// as u32 words in the layout of the global's type.
    Param { scalar: IrScalar, lanes: u32 },
}

#[relax_api(plain)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ComputeSlot {
    pub name: LiveId,
    pub global: GlobalId,
    pub kind: ComputeSlotKind,
    /// Byte offset in the push-constant block.
    pub offset: u32,
    pub size: u32,
    /// For a queried storage array, the byte offset of its u32 element
    /// count. See [ComputeSlot::runtime_array_layout] for its source range.
    pub length_offset: Option<u32>,
}

impl ComputeSlot {
    /// Byte offset from the buffer base and stride of the runtime array.
    /// Only complete elements after the block header count towards its length.
    pub fn runtime_array_layout(&self, m: &IrModule) -> Option<(u32, u32)> {
        let (ty, field) = m.storage_array(self.global)?;
        let IrTy::Array(elem, _) = m.get(ty) else { return None };
        let offset = if let Some(k) = field {
            let IrTy::Struct(s) = m.get(m.globals[self.global as usize].ty) else { return None };
            ir_struct_offsets(m, *s)[k as usize]
        } else { 0 };
        Some((offset, ir_array_stride(m, *elem)))
    }
}

#[derive(Clone, Debug, Default)]
pub struct ComputeLayout {
    pub target: ComputeTarget,
    pub buffers: Vec<ComputeBufferBinding>,
    pub storage_textures: Vec<StorageTextureBinding>,
    /// Sampled textures.
    pub textures: Vec<SampledTextureBinding>,
    /// The samplers the kernel's samples use, filled from the shader's samplers.
    pub samplers: Vec<ComputeSampler>,
    /// MSL buffer index, HLSL b register or SPIR-V binding of the parameter block (SPIR-V:
    /// params past [`MAX_PUSH_PARAMS`]); None for push constants.
    pub param_binding: Option<u32>,
    /// Allocation/binding byte size; HLSL rounds the common block to 16 bytes.
    /// Hosts copy push_size bytes and zero any trailing binding padding.
    pub param_binding_size: u32,
    /// HLSL uint3 dispatch group counts, written by the host at this byte offset.
    pub group_count_offset: Option<u32>,
    /// Disable fast math when compiling the target library.
    pub precise_math: bool,
    pub slots: Vec<ComputeSlot>,
    /// Bytes of the push-constant block.
    pub push_size: u32,
    pub workgroup: [u32; 3],
    /// Upper bound for static workgroup allocation, including alignment.
    /// HLSL widens half workgroup elements to 32 bits in shader model 5.
    pub shared_bytes: u32,
    pub dynamic_shared_bytes: u32,
    pub min_blocks_per_sm: u32,
    /// Opaque subgroup matrix types declared by this kernel. The host can
    /// compare these with its device's cooperative matrix shape reports.
    pub cooperative_matrices: Vec<CooperativeMatrix>,
}

impl ComputeLayout {
    pub fn slot(&self, name: LiveId) -> Option<&ComputeSlot> {
        self.slots.iter().find(|s| s.name == name)
    }

    /// Storage globals and their runtime element-count offsets, in block order.
    pub fn length_slots(&self) -> impl Iterator<Item = (GlobalId, u32)> + '_ {
        self.slots.iter().filter_map(|s| Some((s.global, s.length_offset?)))
    }

    pub fn array_length_offset(&self, global: GlobalId) -> Option<u32> {
        self.slots.iter().find(|s| s.global == global)?.length_offset
    }
}

/// The most bytes of params a kernel takes as SPIR-V push constants (the Vulkan minimum every
/// device guarantees); past them they go in a parameter block, as on the text targets.
pub const MAX_PUSH_PARAMS: u32 = 128;
/// The most bytes of params a kernel takes in a parameter block (Metal's `setBytes`, D3D11's
/// constant buffer, a Vulkan storage buffer).
pub const MAX_BLOCK_PARAMS: u32 = 4096;

/// Where a kernel's Vulkan descriptors bind (set 0), in the order of its globals: its storage
/// images from 0, then its sampled textures, then its samplers (`_s<i>`), then its parameter
/// block. `global`: the binding of that image, texture or sampler; None: the parameter block's.
pub fn kernel_spirv_binding(m: &IrModule, global: Option<GlobalId>) -> u32 {
    let rank = |k: IrGlobalKind| match k {
        IrGlobalKind::StorageTexture(_) => Some(0),
        IrGlobalKind::Io(IrIo::Texture(_)) => Some(1),
        IrGlobalKind::Sampler(_) => Some(2),
        _ => None,
    };
    let (own, at) = global.map_or((3, m.globals.len()), |g| (rank(m.globals[g as usize].kind).unwrap_or(3), g as usize));
    m.globals.iter().enumerate().filter(|(i, g)| rank(g.kind).is_some_and(|r| r < own || (r == own && *i < at))).count() as u32
}

fn fixed_param(m: &IrModule, ty: TyId) -> bool {
    match m.get(ty) {
        IrTy::Scalar(s) | IrTy::Vec(_, s) => s.width() >= 4 && *s != IrScalar::Bool,
        IrTy::Mat(..) => true,
        IrTy::Array(elem, n) => *n != 0 && fixed_param(m, *elem),
        IrTy::Struct(s) => {
            let fields = &m.structs[*s as usize].fields;
            !fields.is_empty() && fields.iter().all(|f| fixed_param(m, f.ty))
        }
        _ => false,
    }
}

/// The push-constant block of a lowered kernel: its buffers (in the order
/// the kernel first uses them) then its params, at their natural alignment.
pub fn compute_layout(m: &IrModule) -> Result<ComputeLayout, String> {
    let mut slots = Vec::new();
    let mut offset = 0u32;
    for (i, g) in m.globals.iter().enumerate() {
        let writable = match g.kind {
            IrGlobalKind::Io(IrIo::Storage(writable)) => writable,
            IrGlobalKind::Io(IrIo::UniformBuffer) if g.binding.is_some() => false,
            _ => continue,
        };
        slots.push(ComputeSlot { name: g.name, global: i as GlobalId, kind: ComputeSlotKind::Buffer { writable }, offset, size: 8, length_offset: None });
        offset += 8;
    }
    for (i, g) in m.globals.iter().enumerate() {
        if g.kind != IrGlobalKind::Io(IrIo::Uniform) {
            continue;
        }
        let (size, align) = ir_layout(m, g.ty);
        let (scalar, lanes) = match m.get(g.ty) {
            IrTy::Scalar(s) => (*s, 1),
            IrTy::Vec(n, s) => (*s, *n as u32),
            IrTy::Mat(..) | IrTy::Struct(_) | IrTy::Array(..) if fixed_param(m, g.ty) => (IrScalar::U32, size / 4),
            other => return Err(format!("unsupported kernel param {} of type {other:?}", g.name)),
        };
        if scalar == IrScalar::Bool {
            return Err(format!("kernel param {} cannot be a bool (use u32)", g.name));
        }
        if scalar.width() < 4 {
            return Err(format!("kernel param {} has narrow type {scalar:?}; use a 32-bit or 64-bit param", g.name));
        }
        offset = round_up(offset, align);
        slots.push(ComputeSlot { name: g.name, global: i as GlobalId, kind: ComputeSlotKind::Param { scalar, lanes }, offset, size, length_offset: None });
        let next = offset.checked_add(size)
            .ok_or_else(|| format!("kernel parameters are over the {MAX_BLOCK_PARAMS}-byte parameter block limit"))?;
        if next > MAX_BLOCK_PARAMS {
            return Err(format!("kernel parameters ({next} bytes) are over the {MAX_BLOCK_PARAMS}-byte parameter block limit"));
        }
        offset = next;
    }
    // Append counts after the ordinary slots, once per queried buffer in
    // declaration order. A kernel without length queries keeps its entire ABI.
    let mut lengths = vec![false; m.globals.len()];
    for f in &m.functions {
        for e in &f.exprs {
            if let ExprKind::Builtin(Builtin::ArrayLength, args) = &e.kind {
                let g = m.array_length_global(f, args).ok_or("expected a runtime storage array")?;
                lengths[g as usize] = true;
            }
        }
    }
    for slot in &mut slots {
        if lengths[slot.global as usize] {
            slot.length_offset = Some(offset);
            offset += 4;
        }
    }
    let push_size = round_up(offset, 8);
    if push_size > MAX_BLOCK_PARAMS {
        return Err(format!("kernel params take {} bytes, over the {MAX_BLOCK_PARAMS} a parameter block holds", push_size));
    }
    let mut shared_bytes = 0u32;
    for g in &m.globals {
        if g.kind == IrGlobalKind::Io(IrIo::Workgroup) {
            let (size, align) = ir_layout(m, g.ty);
            shared_bytes = round_up(shared_bytes, align).checked_add(size).ok_or("workgroup allocation overflows u32")?;
        }
    }
    let cooperative_matrices = m.types.iter().filter_map(|t| {
        if let IrTy::CooperativeMatrix(matrix) = t { Some(*matrix) } else { None }
    }).collect();
    Ok(ComputeLayout { slots, push_size, workgroup: m.workgroup, shared_bytes, cooperative_matrices, precise_math: m.precise, ..Default::default() })
}

/// Target bindings supplement, never reorder, the common byte layout.
pub fn compute_target_layout(m: &IrModule, target: ComputeTarget) -> Result<ComputeLayout, String> {
    compute_target_layout_with(m, target, 0)
}

pub fn compute_target_layout_with(m: &IrModule, target: ComputeTarget, spirv_flags: u32) -> Result<ComputeLayout, String> {
    for g in &m.globals {
        if target == ComputeTarget::Ptx && matches!(g.kind, IrGlobalKind::StorageTexture(_) | IrGlobalKind::Io(IrIo::Texture(_)) | IrGlobalKind::Sampler(_)) {
            return Err(format!("kernel resource {} ({:?}) is unsupported on PTX", g.name, g.kind));
        }
        // Compute entries use private globals as per-invocation scratch.
        if g.kind == IrGlobalKind::Io(IrIo::Varying) && g.ty == TY_U32 && matches!(target, ComputeTarget::Spirv | ComputeTarget::Ptx) {
            continue;
        }
        if g.kind == IrGlobalKind::Io(IrIo::UniformBuffer) && g.binding.is_some() && matches!(target, ComputeTarget::Spirv | ComputeTarget::Ptx) {
            continue;
        }
        if g.kind == IrGlobalKind::Io(IrIo::Uniform) && matches!(target, ComputeTarget::Msl | ComputeTarget::Hlsl)
            && !matches!(m.get(g.ty), IrTy::Scalar(_) | IrTy::Vec(..)) {
            return Err(format!("aggregate kernel param {} is unsupported on {target:?}", g.name));
        }
        if !matches!(g.kind, IrGlobalKind::Io(IrIo::Storage(_) | IrIo::Uniform | IrIo::Workgroup | IrIo::Texture(_))
            | IrGlobalKind::StorageTexture(_) | IrGlobalKind::Sampler(_) | IrGlobalKind::IterCounter) {
            return Err(format!("kernel resource {} ({:?}) is unsupported on {target:?}", g.name, g.kind));
        }
        if target != ComputeTarget::Spirv && g.kind == IrGlobalKind::Io(IrIo::Workgroup) {
            let IrTy::Array(elem, _) = m.get(g.ty) else { unreachable!() };
            if !matches!(m.get(*elem), IrTy::Scalar(s) | IrTy::Vec(2..=4, s) if *s != IrScalar::Bool) {
                return Err(format!("workgroup element {:?} is unsupported on {target:?}", m.get(*elem)));
            }
        }
    }
    let mut layout = compute_layout(m)?;
    layout.target = target;
    if target == ComputeTarget::Ptx {
        let mut bytes = 0u32;
        for g in &m.globals {
            if g.kind == IrGlobalKind::Io(IrIo::Workgroup) {
                let (size, align) = ir_layout(m, g.ty);
                bytes = bytes.checked_next_multiple_of(align.max(16)).and_then(|offset| offset.checked_add(size))
                    .ok_or("PTX workgroup allocation overflows u32")?;
            }
        }
        layout.shared_bytes = bytes;
        layout.dynamic_shared_bytes = if bytes > 49_152 { bytes } else { 0 };
        layout.min_blocks_per_sm = m.min_blocks_per_sm;
    }
    if !layout.cooperative_matrices.is_empty() {
        if target == ComputeTarget::Hlsl {
            return Err(format!("cooperative matrices are unsupported on {target:?}"));
        }
        if target == ComputeTarget::Msl {
            validate_cooperative_workgroup(m.workgroup, "Metal simdgroup_matrix requires")?;
            for cm in &layout.cooperative_matrices {
                if !matches!(cm.scalar, CooperativeScalar::F16 | CooperativeScalar::BF16 | CooperativeScalar::F32) {
                    return Err(format!("Metal simdgroup_matrix supports f16, bf16, and f32; got {:?}", cm.scalar));
                }
                if (cm.rows != 8 && cm.rows % 16 != 0) || cm.cols % 8 != 0 {
                    return Err("Metal matrices require 8 rows or a multiple of 16 rows and a multiple of 8 columns".into());
                }
            }
        }
        if target != ComputeTarget::Ptx {
            for (i, _) in m.functions.iter().enumerate().filter(|(_, f)| f.entry.is_some()) {
                for fi in m.reachable(i as FuncId) {
                    let f = &m.functions[fi as usize];
                    let live = live_exprs(f);
                    for (_, e) in f.exprs.iter().enumerate().filter(|(k, _)| live[*k]) {
                        match &e.kind {
                            ExprKind::Builtin(op @ (Builtin::CooperativeLoad | Builtin::CooperativeStore), args) => {
                                let layout_arg = args[2 + usize::from(*op == Builtin::CooperativeStore)];
                                if !matches!(f.exprs[layout_arg as usize].kind, ExprKind::Lit(IrLit::U32(0 | 1) | IrLit::I32(0 | 1))) {
                                    return Err(format!("swizzled cooperative matrix layout is unsupported on {target:?} (PTX only)"));
                                }
                            }
                            ExprKind::Builtin(Builtin::CooperativeRowScale, args)
                                if matches!(m.get(f.ty_of(args[0])), IrTy::CooperativeMatrix(cm) if cm.scalar != CooperativeScalar::F32) =>
                            {
                                return Err(format!("non-f32 coopmat_row_scale is unsupported on {target:?} (PTX only)"));
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        let scratch = coopmat_scratch_bytes(m, target, spirv_flags)?;
        if scratch != 0 {
            layout.shared_bytes = layout.shared_bytes.checked_next_multiple_of(16)
                .and_then(|v| v.checked_add(scratch)).ok_or("cooperative workgroup allocation overflows u32")?;
        }
    }
    let mut read = 0;
    let mut write = 0;
    for slot in &layout.slots {
        let ComputeSlotKind::Buffer { writable } = slot.kind else { continue };
        let (class, index) = match target {
            ComputeTarget::Ptx | ComputeTarget::Spirv => (BufferBindingClass::DeviceAddress, layout.buffers.len() as u32),
            ComputeTarget::Msl => (BufferBindingClass::MetalBuffer, layout.buffers.len() as u32),
            ComputeTarget::Hlsl if writable => { let n = write; write += 1; (BufferBindingClass::UnorderedAccess, n) }
            ComputeTarget::Hlsl => { let n = read; read += 1; (BufferBindingClass::ShaderResource, n) }
        };
        layout.buffers.push(buffer_binding(m, slot, target, class, index)?);
    }
    layout.param_binding = match target {
        ComputeTarget::Spirv => (layout.push_size > MAX_PUSH_PARAMS).then(|| kernel_spirv_binding(m, None)),
        ComputeTarget::Ptx => None,
        ComputeTarget::Msl => Some(layout.buffers.len() as u32),
        ComputeTarget::Hlsl => Some(0),
    };
    for (g, global) in m.globals.iter().enumerate() {
        if let IrGlobalKind::StorageTexture(format) = global.kind {
            let index = layout.storage_textures.len() as u32 + if target == ComputeTarget::Hlsl { write } else { 0 };
            layout.storage_textures.push(StorageTextureBinding { name: global.name, global: g as GlobalId, format, set: 0, index });
        }
    }
    write += layout.storage_textures.len() as u32;
    for (g, global) in m.globals.iter().enumerate() {
        if matches!(global.kind, IrGlobalKind::Io(IrIo::Texture(_))) {
            let index = layout.textures.len() as u32 + if target == ComputeTarget::Hlsl { read } else { layout.storage_textures.len() as u32 };
            layout.textures.push(SampledTextureBinding { name: global.name, global: g as GlobalId, index });
        }
    }
    if target == ComputeTarget::Hlsl {
        // The module interns every scalar, including unused ones. Check the
        // types of declarations and expressions, recursively through aggregates.
        fn unsupported_scalar(m: &IrModule, ty: TyId) -> Option<IrScalar> {
            match m.get(ty) {
                IrTy::Scalar(s) | IrTy::Vec(_, s) if !matches!(s, IrScalar::Bool | IrScalar::F32 | IrScalar::F16 | IrScalar::U32 | IrScalar::I32) => Some(*s),
                IrTy::Array(elem, _) => unsupported_scalar(m, *elem),
                IrTy::Struct(id) => m.structs[*id as usize].fields.iter().find_map(|f| unsupported_scalar(m, f.ty)),
                _ => None,
            }
        }
        // Only the functions the entry points reach (and their live expressions): constant
        // pruning leaves dead callees and dead arms that no target emits.
        let mut funcs: Vec<FuncId> = Vec::new();
        for (i, _) in m.functions.iter().enumerate().filter(|(_, f)| f.entry.is_some()) {
            for fi in m.reachable(i as FuncId) {
                if !funcs.contains(&fi) { funcs.push(fi); }
            }
        }
        let live: Vec<(&IrFunction, Vec<bool>)> = funcs.iter().map(|&fi| {
            let f = &m.functions[fi as usize];
            (f, live_exprs(f))
        }).collect();
        let types = m.globals.iter().map(|g| g.ty).chain(live.iter().flat_map(|(f, live)| {
            std::iter::once(f.ret).chain(f.params.iter().map(|p| p.ty))
                .chain(f.locals.iter().map(|l| l.ty))
                .chain(f.exprs.iter().enumerate().filter(|(i, _)| live[*i]).map(|(_, e)| e.ty))
        }));
        if let Some(s) = types.filter_map(|ty| unsupported_scalar(m, ty)).next() {
            return Err(format!("{s:?} is unsupported on D3D11 cs_5_0"));
        }
        layout.shared_bytes = 0;
        for g in &m.globals {
            if g.kind == IrGlobalKind::Io(IrIo::Workgroup) {
                let (mut size, mut align) = ir_layout(m, g.ty);
                if let IrTy::Array(elem, _) = m.get(g.ty) {
                    if m.scalar_of(*elem) == Some(IrScalar::F16) { size *= 2; align *= 2; }
                }
                layout.shared_bytes = round_up(layout.shared_bytes, align).checked_add(size).ok_or("HLSL workgroup allocation overflows u32")?;
            }
        }
        for (f, live) in &live {
            for (_, e) in f.exprs.iter().enumerate().filter(|(i, _)| live[*i]) {
                if let ExprKind::Builtin(op, _) = e.kind {
                    match op {
                        Builtin::SubgroupSize | Builtin::SubgroupLane | Builtin::SubgroupId |
                        Builtin::SubgroupAdd | Builtin::SubgroupMin | Builtin::SubgroupMax |
                        Builtin::SubgroupShuffle | Builtin::SubgroupShuffleXor | Builtin::SubgroupFirst =>
                            return Err("subgroup ops need shader model 6; D3D11 runs cs_5_0".into()),
                        Builtin::Erf => {}
                        op if op.is_ml_compute() => return Err(format!("{op:?} is unsupported by the D3D11 compute backend (cs_5_0)")),
                        Builtin::AtomicAdd if e.ty == TY_F32 => return Err("f32 atomic_add is unsupported on D3D11 cs_5_0".into()),
                        Builtin::GroupCount => layout.group_count_offset = Some(round_up(layout.push_size, 16)),
                        _ => {}
                    }
                }
            }
        }
        if let Some(offset) = layout.group_count_offset {
            layout.push_size = round_up(offset + 12, 8);
            if layout.push_size > MAX_BLOCK_PARAMS { return Err(format!("HLSL kernel params including group_count exceed {MAX_BLOCK_PARAMS} bytes")); }
        }
        if write > 8 { return Err(format!("D3D11.0 supports 8 compute UAVs; kernel needs {write}")); }
    }
    layout.param_binding_size = if target == ComputeTarget::Hlsl { round_up(layout.push_size, 16) } else { layout.push_size };
    if layout.push_size == 0 { layout.param_binding = None; }
    Ok(layout)
}

pub(crate) fn validate_cooperative_workgroup(wg: [u32; 3], prefix: &str) -> Result<u32, String> {
    let threads = wg.into_iter().try_fold(1u32, u32::checked_mul).ok_or("workgroup thread count overflows u32")?;
    if threads == 0 || threads % 32 != 0 {
        return Err(format!("{prefix} workgroup thread count to be a multiple of 32 (got {threads})"));
    }
    Ok(threads / 32)
}

pub(crate) fn emulate_coopmat(m: &IrModule, flags: u32) -> bool {
    m.types.iter().any(|ty| matches!(ty, IrTy::CooperativeMatrix(cm)
        if flags & SPIRV_EMULATE_COOPMAT != 0
        || cm.scalar == CooperativeScalar::BF16 && flags & SPIRV_EMULATE_BF16_COOPMAT != 0
        || matches!(cm.scalar, CooperativeScalar::TF32 | CooperativeScalar::F8E4M3 | CooperativeScalar::F8E5M2 | CooperativeScalar::F4E2M1)))
}

pub(crate) fn coopmat_scratch_bytes(m: &IrModule, target: ComputeTarget, flags: u32) -> Result<u32, String> {
    use Builtin::*;
    if !matches!(target, ComputeTarget::Spirv | ComputeTarget::Msl) { return Ok(0) }
    let fallback = target == ComputeTarget::Spirv && emulate_coopmat(m, flags);
    let mut tile = 0;
    let mut a = 0;
    let mut b = 0;
    let elems = |ty| match m.get(ty) {
        IrTy::CooperativeMatrix(cm) => cm.rows.checked_mul(cm.cols).ok_or("cooperative tile size overflows u32"),
        _ => Ok(0),
    };
    for (i, _) in m.functions.iter().enumerate().filter(|(_, f)| f.entry.is_some()) {
        for fi in m.reachable(i as FuncId) {
            let f = &m.functions[fi as usize];
            for e in &f.exprs {
                match &e.kind {
                    ExprKind::Builtin(CooperativeMulAdd | CooperativeMulAddScaled, args) if fallback => {
                        a = a.max(elems(f.ty_of(args[0]))?);
                        b = b.max(elems(f.ty_of(args[1]))?);
                    }
                    ExprKind::Builtin(CooperativeGet | CooperativeSet | CooperativeRowMax | CooperativeRowSum |
                        CooperativeRowScale | CooperativeRepackCToA, args) if !fallback => tile = tile.max(elems(f.ty_of(args[0]))?),
                    ExprKind::Builtin(CooperativeScale, _) | ExprKind::Convert(_) if target == ComputeTarget::Msl =>
                        tile = tile.max(elems(e.ty)?),
                    _ => {}
                }
            }
        }
    }
    if target == ComputeTarget::Msl && tile != 0 {
        for (i, _) in m.types.iter().enumerate() { tile = tile.max(elems(i as TyId)?); }
    }
    let words = if fallback { a.checked_add(b).ok_or("cooperative staging size overflows u32")? } else { tile };
    if words == 0 { return Ok(0); }
    let groups = validate_cooperative_workgroup(m.workgroup, "cooperative scratch requires")?;
    groups.checked_mul(words).and_then(|n| n.checked_mul(4)).ok_or_else(|| "cooperative scratch size overflows u32".into())
}

fn buffer_binding(m: &IrModule, slot: &ComputeSlot, target: ComputeTarget, class: BufferBindingClass, index: u32) -> Result<ComputeBufferBinding, String> {
    let ComputeSlot { global, offset, kind: ComputeSlotKind::Buffer { writable }, .. } = *slot else { unreachable!() };
    let g = &m.globals[global as usize];
    let device = class == BufferBindingClass::DeviceAddress;
    let elem = match m.get(g.ty) {
        IrTy::Array(elem, _) => *elem,
        IrTy::Struct(_) if device => g.ty,
        ty => return Err(format!("buffer type {ty:?} is unsupported on {target:?}")),
    };
    let (scalar, lanes) = match m.get(elem) {
        IrTy::Scalar(s) => (*s, 1),
        IrTy::Vec(n, s) if target == ComputeTarget::Spirv || (1..=4).contains(n) => (*s, *n as u32),
        IrTy::Struct(_) if device || target == ComputeTarget::Msl => (IrScalar::U8, 0),
        IrTy::Mat(..) | IrTy::Array(..) if device => (IrScalar::U8, 0),
        ty => return Err(format!("buffer element {ty:?} is unsupported on {target:?}")),
    };
    if target != ComputeTarget::Spirv && scalar == IrScalar::Bool {
        return Err(format!("buffer element {:?} is unsupported on {target:?}", m.get(elem)));
    }
    let (size, align) = ir_layout(m, elem);
    let stride = if elem == g.ty {
        slot.runtime_array_layout(m).map_or(size, |(_, stride)| stride)
    } else { round_up(size, align) };
    Ok(ComputeBufferBinding { name: g.name, global, class, index, offset,
        stride, alignment: if target == ComputeTarget::Hlsl { align.max(4) } else { align },
        scalar, lanes, writable })
}

/// Draw buffers use the same physical-array ABI, with no compute uniforms.
/// The frontend assigns declaration ordinals to their binding fields. Only
/// Vulkan uses a parameter block here; text targets bind resources directly.
pub fn draw_storage_layout(m: &IrModule, target: ComputeTarget) -> Result<ComputeLayout, String> {
    let mut globals: Vec<_> = m.globals.iter().enumerate().filter_map(|(i, g)|
        matches!(g.kind, IrGlobalKind::Io(IrIo::Storage(_))).then_some(i as GlobalId)).collect();
    globals.sort_by_key(|g| m.globals[*g as usize].binding.unwrap_or(*g));
    let mut layout = ComputeLayout { target, ..Default::default() };
    let class = match target {
        ComputeTarget::Ptx => return Err("PTX is a compute-only target".into()),
        ComputeTarget::Spirv => BufferBindingClass::DeviceAddress,
        ComputeTarget::Msl => BufferBindingClass::MetalBuffer,
        ComputeTarget::Hlsl => BufferBindingClass::ShaderResource,
    };
    for (i, global) in globals.into_iter().enumerate() {
        let g = &m.globals[global as usize];
        if g.kind != IrGlobalKind::Io(IrIo::Storage(false)) { return Err("draw storage buffers must be read-only".into()); }
        let offset = i as u32 * 8;
        let slot = ComputeSlot { name: g.name, global, kind: ComputeSlotKind::Buffer { writable: false }, offset, size: 8, length_offset: None };
        layout.buffers.push(buffer_binding(m, &slot, target, class, i as u32)?);
        layout.slots.push(slot);
    }
    if target == ComputeTarget::Spirv {
        layout.push_size = layout.buffers.len() as u32 * 8;
        if layout.push_size > 128 { return Err(format!("draw buffer push constants take {} bytes, over the 128 every Vulkan device has", layout.push_size)); }
        layout.param_binding_size = layout.push_size;
    }
    Ok(layout)
}

/// Wraps the parameterless kernel body in a void entry point. Evaluating the
/// body can have side effects even when the entry discards its return value.
fn const_bool(f: &IrFunction, e: ExprId) -> Option<bool> {
    if e == NO_EXPR { return None; }
    match f.exprs[e as usize].kind {
        ExprKind::Lit(IrLit::Bool(v)) => Some(v),
        ExprKind::Unary(UnOp::Not, x) => const_bool(f, x).map(|v| !v),
        ExprKind::Binary(BinOp::LogicAnd, a, b) => match (const_bool(f, a), const_bool(f, b)) {
            (Some(false), _) => Some(false),
            (Some(true), r) => r,
            _ => None,
        },
        ExprKind::Binary(BinOp::LogicOr, a, b) => match (const_bool(f, a), const_bool(f, b)) {
            (Some(true), _) => Some(true),
            (Some(false), r) => r,
            _ => None,
        },
        _ => None,
    }
}

fn is_terminator(s: &Stmt) -> bool {
    matches!(s, Stmt::Return(_) | Stmt::Break | Stmt::Continue | Stmt::Discard)
}

fn fold_const_stmts(f: &IrFunction, stmts: Vec<Stmt>) -> Vec<Stmt> {
    let mut out = Vec::with_capacity(stmts.len());
    for stmt in stmts {
        match stmt {
            Stmt::If(c, a, b) => match const_bool(f, c) {
                Some(taken) => {
                    for s in fold_const_stmts(f, if taken { a } else { b }) {
                        let term = is_terminator(&s);
                        out.push(s);
                        if term { return out; }
                    }
                }
                None => out.push(Stmt::If(c, fold_const_stmts(f, a), fold_const_stmts(f, b))),
            },
            Stmt::For(v, s, e, body) => out.push(Stmt::For(v, s, e, fold_const_stmts(f, body))),
            Stmt::Loop(body) => out.push(Stmt::Loop(fold_const_stmts(f, body))),
            other => {
                let term = is_terminator(&other);
                out.push(other);
                if term { return out; }
            }
        }
    }
    out
}

/// Folds `if` statements whose condition is a constant (specialized prototype fields fold to
/// `true`/`false` in lowering), drops statements after a guaranteed terminator, turns the
/// expressions no statement reaches into `Nop`, and empties the functions `entry` no longer
/// reaches. Globals are kept, so the layout's buffer and param slots stay the same for every
/// specialization of a kernel.
pub fn prune_const_ifs(m: &mut IrModule, entry: FuncId) {
    for f in &mut m.functions {
        let body = std::mem::take(&mut f.body);
        f.body = fold_const_stmts(f, body);
        let live = live_exprs(f);
        for (i, expr) in f.exprs.iter_mut().enumerate() {
            if !live[i] {
                expr.kind = ExprKind::Nop;
                expr.ty = TY_VOID;
            }
        }
    }
    let reachable = m.reachable(entry);
    for (i, f) in m.functions.iter_mut().enumerate() {
        if !reachable.contains(&(i as FuncId)) {
            f.body.clear();
            for expr in &mut f.exprs {
                expr.kind = ExprKind::Nop;
                expr.ty = TY_VOID;
            }
        }
    }
}

pub fn build_compute_entry(m: &mut IrModule, main: FuncId) -> FuncId {
    let mut f = IrFunction::new("kernel_main".to_string(), TY_VOID);
    let ret = m.functions[main as usize].ret;
    let call = f.expr(ExprKind::Call(main, Vec::new()), ret);
    f.body.push(Stmt::Expr(call));
    f.entry = Some(IrEntry { stage: IrStage::Compute, inputs: Vec::new(), outputs: Vec::new() });
    m.functions.push(f);
    (m.functions.len() - 1) as FuncId
}
