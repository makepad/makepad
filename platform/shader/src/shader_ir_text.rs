//! Text from the shader IR: expressions, statements and functions in the
//! syntax of a text backend. The module around them (declarations, entry
//! points, preambles) is each backend's own (shader_ir_wgsl.rs,
//! shader_ir_glsl.rs, ...).
use relax_api::relax_api;

use crate::shader_ir::*;
use crate::shader_ir_compute_text::{metal_cm_coords, metal_cm_shape};
use crate::shader_output::{pick_twin_name, glsl_texture_uniform_name, TextureType};
use makepad_live_id::{id, LiveId};
use std::fmt::Write;

#[relax_api(plain)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dialect {
    Wgsl,
    /// GLSL ES 3.00 (GL ES, WebGL 2; the host adds the preamble with
    /// `VIEW_ID`, `sample2d*`, `samplecube*`, `sample2dOES`, `depth_clip`).
    Glsl,
    /// HLSL for D3D11 (shader model 5). Matrices are `row_major`: an HLSL
    /// matrix holds the IR matrix transposed, so `m[i]` is column i as
    /// everywhere else, constructors take columns, and `a * b` is
    /// `mul(b, a)`.
    Hlsl,
    /// Metal Shading Language. MSL has no mutable program-scope variables:
    /// the per-invocation state (IO globals, resources) is one `Mp` struct
    /// every function takes as `thread Mp &_mp`.
    Metal,
}

/// What a module printer decides for the shared printer.
pub struct TextCx<'a> {
    pub m: &'a IrModule,
    pub compute: Option<&'a crate::shader_ir_compute::ComputeLayout>,
    pub dialect: Dialect,
    /// Checked once at the first discard, including derivatives in callees.
    module_has_derivatives: Option<bool>,
    /// XR variant: the pass matrices select by the view.
    pub xr: bool,
    /// Helpers the printed code calls (the module printer emits them).
    pub needs_inverse: bool,
    pub needs_pass_helpers: bool,
    /// A half type was printed (WGSL needs `enable f16;`).
    pub uses_f16: std::cell::Cell<bool>,
    /// WGSL: halves print as halves (the device has `shader-f16`); off, as f32.
    pub wgsl_f16: bool,
    /// WGSL: a uniform block holds a value as another type (`shader_ir_wgsl::uniform_needs_read`),
    /// so reads through uniform globals convert.
    pub wgsl_uniform_reads: bool,
    /// WGSL: inout arguments copied through a function variable, as (`AddrOf` expression,
    /// temporary) for the statement being printed.
    wgsl_inout: Vec<(ExprId, String)>,
    wgsl_inout_seq: u32,
    /// GLSL: video textures are `samplerExternalOES` sampled by
    /// `sample2dOES` (GL ES on Android and Linux, not under Vulkan).
    pub glsl_oes_video: bool,
    /// GLSL combined-sampler uniform for each (texture global, sampler index).
    pub glsl_sampler_names: Vec<(GlobalId, u32, String)>,
    /// HLSL: the structs built by a constructor (HLSL has none; the module
    /// printer emits `_mp_make_<struct>` for each).
    pub hlsl_ctors: Vec<u32>,
    /// Globals needing a GetDimensions helper, once per view.
    hlsl_texture_queries: Vec<GlobalId>,
    /// Metal pick variant: the 2D textures with a pick twin, as (texture
    /// global, bit); their samples also read the twin.
    /// Pick variants (Metal, HLSL): each sampled 2D texture global and its bit in the twin mask.
    pub pick_twins: Vec<(GlobalId, u32)>,
}

pub fn lid(id: LiveId) -> String {
    format!("{}", id)
}

pub fn wgsl_float(v: f64) -> String {
    let mut out = String::new();
    let a = v.abs();
    if a != 0.0 && (a >= 1e15 || a < 1e-6) {
        write!(out, "{:e}", v).ok();
    } else {
        write!(out, "{}", v).ok();
        if !out.contains('.') && !out.contains('e') && !out.contains("inf") && !out.contains("NaN") {
            out.push_str(".0");
        }
    }
    out
}

/// The shortest text that reads back as the same f32, with a point or an
/// exponent (a float literal in every dialect).
pub fn f32_text(v: f32) -> String {
    if v.is_nan() {
        return "(0.0/0.0)".to_string();
    }
    if v.is_infinite() {
        return if v > 0.0 { "3.4028235e38".to_string() } else { "-3.4028235e38".to_string() };
    }
    let s = format!("{:?}", v);
    if s.contains('.') || s.contains('e') {
        s
    } else {
        format!("{}.0", s)
    }
}

impl<'a> TextCx<'a> {
    pub fn new(m: &'a IrModule, dialect: Dialect, xr: bool) -> Self {
        TextCx {
            m,
            compute: None,
            dialect,
            module_has_derivatives: None,
            xr,
            needs_inverse: false,
            needs_pass_helpers: false,
            uses_f16: std::cell::Cell::new(false),
            wgsl_f16: true,
            wgsl_uniform_reads: false,
            wgsl_inout: Vec::new(),
            wgsl_inout_seq: 0,
            glsl_oes_video: false,
            glsl_sampler_names: Vec::new(),
            hlsl_ctors: Vec::new(),
            hlsl_texture_queries: Vec::new(),
            pick_twins: Vec::new(),
        }
    }

    fn glsl(&self) -> bool {
        self.dialect == Dialect::Glsl
    }

    fn hlsl(&self) -> bool {
        self.dialect == Dialect::Hlsl
    }

    fn metal(&self) -> bool {
        self.dialect == Dialect::Metal
    }

    /// GLSL and HLSL: C-like declarations, no typed literals.
    fn c_like(&self) -> bool {
        self.dialect != Dialect::Wgsl
    }

    pub fn scalar_name(&self, s: IrScalar) -> &'static str {
        match self.dialect {
            Dialect::Wgsl if s == IrScalar::F16 && !self.wgsl_f16 => "f32",
            Dialect::Wgsl => match s {
                IrScalar::BF16 => "bf16",
                IrScalar::I8 => "i8",
                IrScalar::U8 => "u8",
                IrScalar::I16 => "i16",
                IrScalar::U16 => "u16",
                IrScalar::I64 => "i64",
                IrScalar::U64 => "u64",
                IrScalar::Bool => "bool",
                IrScalar::F32 => "f32",
                IrScalar::F16 => "f16",
                IrScalar::I32 => "i32",
                IrScalar::U32 => "u32",
            },
            Dialect::Glsl | Dialect::Hlsl => match s {
                IrScalar::BF16 => "bfloat16_t",
                IrScalar::I8 => "int8_t",
                IrScalar::U8 => "uint8_t",
                IrScalar::I16 => "int16_t",
                IrScalar::U16 => "uint16_t",
                IrScalar::I64 => "int64_t",
                IrScalar::U64 => "uint64_t",
                IrScalar::Bool => "bool",
                IrScalar::F32 | IrScalar::F16 => "float",
                IrScalar::I32 => "int",
                IrScalar::U32 => "uint",
            },
            Dialect::Metal => match s {
                IrScalar::BF16 => "bfloat",
                IrScalar::I8 => "char",
                IrScalar::U8 => "uchar",
                IrScalar::I16 => "short",
                IrScalar::U16 => "ushort",
                IrScalar::I64 => "long",
                IrScalar::U64 => "ulong",
                IrScalar::Bool => "bool",
                IrScalar::F32 => "float",
                IrScalar::F16 => "half",
                IrScalar::I32 => "int",
                IrScalar::U32 => "uint",
            },
        }
    }

    pub fn struct_name(&self, s: u32) -> String {
        let st = &self.m.structs[s as usize];
        if let Some(n) = st.synth {
            return n.to_string();
        }
        if st.name == id!(shared) {
            return "_mp_type_shared".to_string();
        }
        if st.name == LiveId(0) {
            return format!("_mp_struct{}", s);
        }
        self.ident(lid(st.name))
    }

    /// A user-given name, kept clear of the dialect's reserved words (and, in WGSL, of the
    /// `__` prefix and the lone `_` WGSL keeps for itself).
    pub fn ident(&self, n: String) -> String {
        if (self.hlsl() && HLSL_RESERVED.contains(&n.as_str())) || (self.metal() && METAL_RESERVED.contains(&n.as_str())) {
            return format!("_mp_{}", n);
        }
        if self.dialect == Dialect::Wgsl && (WGSL_RESERVED.binary_search(&n.as_str()).is_ok() || n.starts_with("__") || n == "_") {
            return format!("mp_{}", n);
        }
        n
    }

    /// A function's name as declared and called (WGSL: kept clear of its reserved words).
    pub fn func_name(&self, fi: FuncId) -> String {
        let name = self.m.functions[fi as usize].name.replace('$', "_mp_generic_");
        if self.dialect == Dialect::Wgsl { self.ident(name) } else { name }
    }

    pub fn ty_name(&self, t: TyId) -> String {
        if self.m.scalar_of(t) == Some(IrScalar::F16) && (self.dialect != Dialect::Wgsl || self.wgsl_f16) {
            self.uses_f16.set(true);
        }
        match self.m.get(t) {
            IrTy::Void => "void".to_string(),
            IrTy::Scalar(s) => self.scalar_name(*s).to_string(),
            IrTy::AbstractInt => self.scalar_name(IrScalar::I32).to_string(),
            IrTy::AbstractFloat => self.scalar_name(IrScalar::F32).to_string(),
            IrTy::Vec(n, s) => match self.dialect {
                Dialect::Wgsl => match s {
                    IrScalar::F32 => format!("vec{}f", n),
                    IrScalar::F16 if !self.wgsl_f16 => format!("vec{}f", n),
                    IrScalar::F16 => format!("vec{}h", n),
                    IrScalar::I32 => format!("vec{}i", n),
                    IrScalar::U32 => format!("vec{}u", n),
                    IrScalar::Bool => format!("vec{}<bool>", n),
                    _ => format!("vec{n}<{}>", self.scalar_name(*s)),
                },
                Dialect::Glsl => match s {
                    IrScalar::F32 | IrScalar::F16 => format!("vec{}", n),
                    IrScalar::I32 => format!("ivec{}", n),
                    IrScalar::U32 => format!("uvec{}", n),
                    IrScalar::Bool => format!("bvec{}", n),
                    _ => format!("{}{n}", self.scalar_name(*s)),
                },
                Dialect::Hlsl | Dialect::Metal => format!("{}{}", self.scalar_name(*s), n),
            },
            IrTy::Mat(c, r) => match self.dialect {
                Dialect::Wgsl => format!("mat{}x{}f", c, r),
                Dialect::Glsl => {
                    if c == r {
                        format!("mat{}", c)
                    } else {
                        format!("mat{}x{}", c, r)
                    }
                }
                // Transposed: C rows of R.
                Dialect::Hlsl => format!("float{}x{}", c, r),
                Dialect::Metal => format!("float{}x{}", c, r),
            },
            IrTy::Array(e, n) => match self.dialect {
                Dialect::Wgsl => {
                    if *n == 0 {
                        format!("array<{}>", self.ty_name(*e))
                    } else {
                        format!("array<{}, {}>", self.ty_name(*e), n)
                    }
                }
                Dialect::Glsl => format!("{}[{}]", self.ty_name(*e), n),
                // Only in a declaration (`decl` puts the length after the name).
                Dialect::Hlsl => format!("{}[{}]", self.ty_name(*e), n),
                Dialect::Metal => format!("array<{}, {}>", self.ty_name(*e), n),
            },
            IrTy::Struct(s) => self.struct_name(*s),
            IrTy::CooperativeMatrix(cm) if self.metal() => format!("_mp_cm_{}", metal_cm_shape(*cm)),
            IrTy::CooperativeMatrix(_) => unreachable!("unsupported matrix target rejected by compute layout"),
            IrTy::Texture(tt) => match self.dialect {
                Dialect::Wgsl => wgsl_texture_type(*tt).to_string(),
                Dialect::Glsl => self.glsl_sampler_type(*tt).to_string(),
                Dialect::Hlsl => hlsl_texture_type(*tt).to_string(),
                Dialect::Metal => metal_texture_type(*tt).to_string(),
            },
            IrTy::Sampler(c) => {
                if self.hlsl() {
                    return if *c { "SamplerComparisonState".to_string() } else { "SamplerState".to_string() };
                }
                if *c {
                    "sampler_comparison".to_string()
                } else {
                    "sampler".to_string()
                }
            }
        }
    }

    /// Metal and HLSL texture declarations preserve both shape and component type.
    pub fn sampled_texture_type(&self, tt: TextureType, scalar: IrScalar) -> String {
        let scalar = self.scalar_name(scalar);
        if self.metal() {
            metal_texture_type(tt).replace("<float>", &format!("<{scalar}>"))
        } else {
            let base = hlsl_texture_type(tt);
            if base.contains('<') { base.to_string() } else { format!("{base}<{scalar}4>") }
        }
    }

    pub fn storage_texture_type(&self, g: GlobalId, format: crate::shader_ir_compute::StorageTextureFormat, access: &str) -> String {
        use crate::shader_ir_compute::StorageTextureFormat::*;
        let tt = self.m.get(self.m.globals[g as usize].ty);
        let scalar = self.scalar_name(format.scalar());
        if self.metal() {
            let shape = match tt {
                IrTy::Texture(TextureType::Texture2dArray) => "texture2d_array",
                IrTy::Texture(TextureType::Texture3d) => "texture3d",
                _ => "texture2d",
            };
            format!("{shape}<{scalar}, access::{access}>")
        } else {
            let shape = match tt {
                IrTy::Texture(TextureType::Texture2dArray) => "RWTexture2DArray",
                IrTy::Texture(TextureType::Texture3d) => "RWTexture3D",
                _ => "RWTexture2D",
            };
            let unorm = if matches!(format, R8unorm | Rgba8unorm | Bgra8unorm) { "unorm " } else { "" };
            let lanes = match format.channels() { 4 => "4", 2 => "2", _ => "" };
            format!("{shape}<{unorm}{scalar}{lanes}>")
        }
    }

    pub fn glsl_sampler_type(&self, tt: TextureType) -> &'static str {
        match tt {
            TextureType::Texture1d | TextureType::Texture2d => "sampler2D",
            TextureType::Texture1dArray | TextureType::Texture2dArray => "sampler2DArray",
            TextureType::Texture3d | TextureType::Texture3dArray => "sampler3D",
            TextureType::TextureCube => "samplerCube",
            TextureType::TextureCubeArray => "samplerCubeArray",
            TextureType::TextureDepth => "sampler2DShadow",
            TextureType::TextureDepthArray => "sampler2DArray",
            TextureType::TextureVideo => {
                if self.glsl_oes_video {
                    "samplerExternalOES"
                } else {
                    "sampler2D"
                }
            }
        }
    }

    /// A declaration `type name` (GLSL puts an array's length after the
    /// name's type: `float[4] name`).
    pub fn decl(&self, t: TyId, name: &str) -> String {
        match self.dialect {
            Dialect::Wgsl => format!("{}: {}", name, self.ty_name(t)),
            Dialect::Glsl | Dialect::Metal => format!("{} {}", self.ty_name(t), name),
            Dialect::Hlsl => {
                // `T name[n]` (arrays of arrays: `T name[n][m]`).
                let mut dims = String::new();
                let mut e = t;
                while let IrTy::Array(inner, n) = self.m.get(e) {
                    write!(dims, "[{}]", n).ok();
                    e = *inner;
                }
                format!("{} {}{}", self.ty_name(e), name, dims)
            }
        }
    }

    pub fn global_name(&self, g: GlobalId) -> String {
        if let Some(layout) = self.compute {
            if let Some(slot) = layout.slots.iter().find(|s| s.global == g) {
                if let crate::shader_ir_compute::ComputeSlotKind::Param { scalar, lanes } = slot.kind {
                    let parts: Vec<_> = (0..lanes).map(|i| {
                        let byte = slot.offset + i * scalar.width();
                        let word = byte / 4;
                        let bits = if self.metal() { format!("_mp.kp[{word}]") }
                            else { format!("kp[{}][{}]", word / 4, word % 4) };
                        match (self.metal(), scalar) {
                            (true, IrScalar::F32) => format!("as_type<float>({bits})"),
                            (true, IrScalar::I32) => format!("as_type<int>({bits})"),
                            (true, IrScalar::I64 | IrScalar::U64) => {
                                let wide = format!("(ulong({bits}) | (ulong(_mp.kp[{}]) << 32u))", word + 1);
                                if scalar == IrScalar::I64 { format!("as_type<long>({wide})") } else { wide }
                            }
                            (false, IrScalar::F32) => format!("asfloat({bits})"),
                            (false, IrScalar::I32) => format!("asint({bits})"),
                            (true, IrScalar::F16) => format!("as_type<half2>({bits})[{}]", (byte % 4) / 2),
                            (false, IrScalar::F16) => format!("f16tof32(({bits} >> {}u) & 65535u)", (byte % 4) * 8),
                            _ => bits,
                        }
                    }).collect();
                    return if lanes == 1 { parts[0].clone() } else {
                        format!("{}({})", self.ty_name(self.m.globals[g as usize].ty), parts.join(", "))
                    };
                }
            }
        }
        if self.metal() {
            let glob = &self.m.globals[g as usize];
            let n = lid(glob.name);
            return match glob.kind {
                IrGlobalKind::Io(IrIo::UniformBuffer) => format!("(*_mp.unibuf_{})", n),
                IrGlobalKind::Io(IrIo::Uniform) => format!("_mp.u->uni_{}", n),
                IrGlobalKind::Io(IrIo::ScopeUniform) => format!("_mp.su->su_{}", n),
                IrGlobalKind::ViewId => "0".to_string(),
                IrGlobalKind::InstanceBuffer => format!("_mp.{}", word_buffer_name(glob.name)),
                _ => format!("_mp.{}", self.plain_global_name(g)),
            };
        }
        self.plain_global_name(g)
    }

    /// A global's own name (Metal: its field in `Mp`).
    pub fn plain_global_name(&self, g: GlobalId) -> String {
        let glob = &self.m.globals[g as usize];
        let n = lid(glob.name);
        match glob.kind {
            IrGlobalKind::Io(io) => match io {
                IrIo::Geometry => format!("vb_{}", n),
                IrIo::DynInstance => format!("dyninst_{}", n),
                IrIo::RustInstance => format!("rustinst_{}", n),
                IrIo::Uniform => format!("uni_{}", n),
                IrIo::ScopeUniform => format!("su_{}", n),
                IrIo::UniformBuffer => format!("unibuf_{}", n),
                IrIo::Varying => format!("var_{}", n),
                IrIo::FragmentOutput(i) => format!("frag_fb{}", i),
                IrIo::FragmentDepth => "frag_depth_out".to_string(),
                IrIo::FragmentPosition => "frag_position".to_string(),
                IrIo::Texture(_) if self.glsl() => glsl_texture_uniform_name(glob.name, 0),
                IrIo::Texture(_) => format!("tex_{}", n),
                IrIo::Storage(_) | IrIo::Workgroup => format!("kernel_{}", n),
            },
            IrGlobalKind::StorageTexture(_) => format!("image_{}", n),
            IrGlobalKind::VertexPosition => "vtx_pos".to_string(),
            IrGlobalKind::IterCounter => "_mp_iter".to_string(),
            IrGlobalKind::ViewId => {
                if self.glsl() {
                    "int(VIEW_ID)".to_string()
                } else {
                    "VIEW_ID".to_string()
                }
            }
            IrGlobalKind::InstanceIndex => "_mp_instance_index".to_string(),
            IrGlobalKind::DynUniformBlock => "_mp_dyn_uniforms".to_string(),
            IrGlobalKind::ScopeUniformBlock => "_mp_scope_uniforms".to_string(),
            IrGlobalKind::InstanceBuffer => "_mp_inst".to_string(),
            IrGlobalKind::XrDepth => "tex_xr_depth".to_string(),
            IrGlobalKind::Sampler(i) => format!("_s{}", i),
            IrGlobalKind::ClipYFlip => "mp_clip_y_flip".to_string(),
            IrGlobalKind::FragYOrigin => "mp_frag_y".to_string(),
            IrGlobalKind::InstanceBase => "_mp_inst_base".to_string(),
        }
    }

    pub fn local_name(&self, f: &IrFunction, l: LocalId) -> String {
        let local = &f.locals[l as usize];
        match local.kind {
            LocalKind::Phi => format!("_phi_{}", l),
            LocalKind::Guard => format!("_mp_loop_guard_{}", l),
            LocalKind::LoopEnd => format!("_mp_end_{}", l),
            LocalKind::Temp => format!("_t{}", l),
            LocalKind::User => format!("l{}_{}", l, lid(local.name)),
        }
    }

    pub fn param_name(&self, f: &IrFunction, i: u32) -> String {
        let p = &f.params[i as usize];
        if p.name == id!(self) {
            return "_self".to_string();
        }
        format!("p_{}", lid(p.name))
    }

    pub fn field_name(&self, base_ty: TyId, index: u32) -> String {
        match self.m.get(base_ty) {
            IrTy::Struct(s) => {
                let st = &self.m.structs[*s as usize];
                match st.fields.get(index as usize) {
                    Some(f) => {
                        // Uniform block fields carry their global's prefix.
                        if st.synth == Some("MpDynUniforms") {
                            return format!("uni_{}", lid(f.name));
                        }
                        if st.synth == Some("MpScopeUniforms") {
                            return format!("su_{}", lid(f.name));
                        }
                        self.ident(lid(f.name))
                    }
                    None => format!("_f{}", index),
                }
            }
            _ => format!("_f{}", index),
        }
    }

    fn lit(&self, l: IrLit) -> String {
        let glsl = self.c_like();
        match l {
            IrLit::Bool(b) => {
                if b {
                    "true".to_string()
                } else {
                    "false".to_string()
                }
            }
            IrLit::F32(v) => {
                if glsl {
                    f32_text(v)
                } else {
                    format!("{}f", f32_text(v))
                }
            }
            IrLit::F16(v) => {
                if self.metal() {
                    return format!("{}h", f32_text(v));
                }
                if glsl {
                    return f32_text(v);
                }
                if !self.wgsl_f16 {
                    return format!("{}f", f32_text(v));
                }
                self.uses_f16.set(true);
                format!("{}h", f32_text(v))
            }
            IrLit::I32(v) => {
                if v == i32::MIN {
                    if glsl {
                        "(-2147483647 - 1)".to_string()
                    } else {
                        "i32(-2147483648)".to_string()
                    }
                } else if glsl {
                    format!("{}", v)
                } else {
                    format!("{}i", v)
                }
            }
            IrLit::BF16(v) => format!("{}({})", self.scalar_name(IrScalar::BF16), f32_text(v)),
            IrLit::I8(v) => format!("{}({v})", self.scalar_name(IrScalar::I8)),
            IrLit::U8(v) => format!("{}({v})", self.scalar_name(IrScalar::U8)),
            IrLit::I16(v) => format!("{}({v})", self.scalar_name(IrScalar::I16)),
            IrLit::U16(v) => format!("{}({v})", self.scalar_name(IrScalar::U16)),
            IrLit::I64(i64::MIN) => match self.dialect {
                Dialect::Metal => "(-9223372036854775807L - 1L)".to_string(),
                Dialect::Glsl | Dialect::Hlsl => "(-9223372036854775807LL - 1LL)".to_string(),
                Dialect::Wgsl => "i64(-9223372036854775807 - 1)".to_string(),
            },
            IrLit::I64(v) => match self.dialect {
                Dialect::Metal => format!("{v}L"),
                Dialect::Glsl | Dialect::Hlsl => format!("{v}LL"),
                Dialect::Wgsl => format!("i64({v})"),
            },
            IrLit::U64(v) => match self.dialect {
                Dialect::Metal => format!("{v}UL"),
                Dialect::Glsl | Dialect::Hlsl => format!("{v}ULL"),
                Dialect::Wgsl => format!("u64({v})"),
            },
            IrLit::U32(v) => format!("{}u", v),
            IrLit::AbstractInt(v) => format!("{}", v),
            IrLit::AbstractFloat(v) => wgsl_float(v),
        }
    }

    fn is_mat(&self, t: TyId) -> bool {
        matches!(self.m.get(t), IrTy::Mat(..))
    }

    fn is_vec(&self, t: TyId) -> bool {
        matches!(self.m.get(t), IrTy::Vec(..))
    }

    pub fn expr(&mut self, f: &IrFunction, e: ExprId) -> String {
        if e == NO_EXPR {
            return "0".to_string();
        }
        let ex = &f.exprs[e as usize];
        let ty = ex.ty;
        if self.wgsl_uniform_reads {
            if let Some(place) = self.wgsl_uniform_place(f, e) {
                return crate::shader_ir_wgsl::uniform_read(self, ty, &place);
            }
        }
        if self.hlsl() {
            if let Some((g, offset)) = self.raw_buffer_place(f, e) {
                return self.raw_buffer_load(g, &offset, ty);
            }
        }
        if let ExprKind::Builtin(op, args) = &ex.kind {
            if self.metal() || self.hlsl() {
                if let Some(s) = self.compute_builtin(f, *op, args, ty) { return s; }
            }
        }
        let glsl = self.glsl();
        if self.hlsl() {
            if let Some(s) = self.hlsl_expr(f, e) {
                return s;
            }
        }
        if self.metal() {
            if let Some(s) = self.metal_expr(f, e) {
                return s;
            }
        }
        match &ex.kind {
            ExprKind::Lit(l) => self.lit(*l),
            ExprKind::Local(l) => self.local_name(f, *l),
            ExprKind::Param(i) => self.param_name(f, *i),
            ExprKind::Global(g) => self.global_name(*g),
            ExprKind::Field(b, i) => {
                let bt = f.exprs[*b as usize].ty;
                format!("{}.{}", self.expr(f, *b), self.field_name(bt, *i))
            }
            ExprKind::Swizzle(b, lanes, n) => {
                let mut s = self.expr(f, *b);
                s.push('.');
                for k in 0..*n as usize {
                    s.push(['x', 'y', 'z', 'w'][lanes[k] as usize & 3]);
                }
                s
            }
            ExprKind::Index(b, i) => format!("{}[{}]", self.expr(f, *b), self.expr(f, *i)),
            ExprKind::Deref(p) => {
                if self.c_like() {
                    self.expr(f, *p)
                } else {
                    format!("(*{})", self.expr(f, *p))
                }
            }
            ExprKind::Unary(op, a) => {
                let a = self.expr(f, *a);
                match op {
                    UnOp::Neg => format!("(-{})", a),
                    UnOp::Not => {
                        if glsl && self.is_vec(ty) {
                            format!("not({})", a)
                        } else {
                            format!("(!{})", a)
                        }
                    }
                    UnOp::BitNot => format!("(~{})", a),
                }
            }
            ExprKind::Binary(op, a, b) => self.binary(f, *op, *a, *b, ty),
            ExprKind::Convert(a) => format!("{}({})", self.ty_name(ty), self.expr(f, *a)),
            ExprKind::Bitcast(a) => {
                let at = f.exprs[*a as usize].ty;
                let s = self.expr(f, *a);
                if glsl {
                    let from = self.m.scalar_of(at).unwrap_or(IrScalar::F32);
                    let to = self.m.scalar_of(ty).unwrap_or(IrScalar::F32);
                    match (from.is_float(), to) {
                        (true, IrScalar::U32) => format!("floatBitsToUint({})", s),
                        (true, IrScalar::I32) => format!("floatBitsToInt({})", s),
                        (false, IrScalar::F32 | IrScalar::F16) => {
                            if from == IrScalar::I32 {
                                format!("intBitsToFloat({})", s)
                            } else {
                                format!("uintBitsToFloat({})", s)
                            }
                        }
                        _ => format!("{}({})", self.ty_name(ty), s),
                    }
                } else {
                    format!("bitcast<{}>({})", self.ty_name(ty), s)
                }
            }
            ExprKind::Construct(args) => {
                if args.is_empty() && glsl {
                    return self.glsl_zero(ty);
                }
                let mut s = format!("{}(", self.ty_name(ty));
                for (k, a) in args.iter().enumerate() {
                    if k > 0 {
                        s.push_str(", ");
                    }
                    let t = self.expr(f, *a);
                    s.push_str(&t);
                }
                s.push(')');
                s
            }
            ExprKind::Call(fi, args) => {
                let name = self.func_name(*fi);
                if self.metal() {
                    let mut s = self.call_text(f, &name, args);
                    let at = name.len() + 1;
                    s.insert_str(at, if args.is_empty() { "_mp" } else { "_mp, " });
                    return s;
                }
                self.call_text(f, &name, args)
            }
            ExprKind::Builtin(op, args) => self.builtin(f, *op, args, ty),
            ExprKind::AddrOf(p) => {
                if self.c_like() {
                    self.expr(f, *p)
                } else if let Some((_, copy)) = self.wgsl_inout.iter().find(|(a, _)| *a == e) {
                    format!("&{}", copy)
                } else {
                    format!("&{}", self.expr(f, *p))
                }
            }
            ExprKind::Select(c, t, fl) => {
                let ct = f.exprs[*c as usize].ty;
                let cs = self.expr(f, *c);
                let ts = self.expr(f, *t);
                let fs = self.expr(f, *fl);
                if glsl {
                    if self.is_vec(ct) {
                        format!("mix({}, {}, {})", fs, ts, cs)
                    } else {
                        format!("({} ? {} : {})", cs, ts, fs)
                    }
                } else {
                    format!("select({}, {}, {})", fs, ts, cs)
                }
            }
            ExprKind::Sample(s) => {
                if glsl {
                    self.glsl_sample(f, s, ty)
                } else {
                    self.wgsl_sample(f, s, ty)
                }
            }
            ExprKind::TexSize(t) => {
                let ts = self.expr(f, *t);
                let unsigned = self.m.scalar_of(ty) == Some(IrScalar::U32);
                if self.m.lanes(ty) == 3 {
                    if glsl {
                        format!("{}(textureSize({ts}, 0))", self.ty_name(ty))
                    } else if matches!(self.m.get(f.ty_of(*t)), IrTy::Texture(TextureType::Texture3d)) {
                        format!("{}(textureDimensions({ts}))", self.ty_name(ty))
                    } else {
                        format!("{}(vec3u(textureDimensions({ts}), textureNumLayers({ts})))", self.ty_name(ty))
                    }
                } else if glsl {
                    if unsigned {
                        format!("uvec2(textureSize({}, 0).xy)", ts)
                    } else {
                        format!("vec2(textureSize({}, 0).xy)", ts)
                    }
                } else if unsigned {
                    format!("textureDimensions({})", ts)
                } else {
                    format!("vec2f(textureDimensions({}).xy)", ts)
                }
            }
            ExprKind::TexLoad(t, c, layer, lod) => {
                let ts = self.expr(f, *t);
                let cs = self.expr(f, *c);
                let ls = self.expr(f, *lod);
                if glsl {
                    let r = if *layer != NO_EXPR {
                        let l = self.expr(f, *layer);
                        format!("texelFetch({}, ivec3({}, {}), {})", ts, cs, l, ls)
                    } else {
                        format!("texelFetch({}, {}, {})", ts, cs, ls)
                    };
                    if ty == TY_F32 {
                        format!("{}.x", r)
                    } else {
                        r
                    }
                } else {
                    let r = if *layer != NO_EXPR {
                        let l = self.expr(f, *layer);
                        format!("textureLoad({}, {}, {}, {})", ts, cs, l, ls)
                    } else {
                        format!("textureLoad({}, {}, {})", ts, cs, ls)
                    };
                    // A colour texture loads a vec4; a depth texture its one value.
                    let depth = matches!(self.m.get(f.ty_of(*t)), IrTy::Texture(TextureType::TextureDepth | TextureType::TextureDepthArray));
                    if ty == TY_F32 && !depth { format!("{}.x", r) } else { r }
                }
            }
            ExprKind::PassMatrix(which) => {
                let n = pass_matrix_name(*which);
                if glsl {
                    format!("unibuf_draw_pass.{}[int(VIEW_ID)]", n)
                } else if self.xr {
                    self.needs_pass_helpers = true;
                    format!("mp_draw_pass_{}()", n)
                } else {
                    format!("unibuf_draw_pass.{}", n)
                }
            }
            ExprKind::InstanceIndex => {
                if glsl {
                    "uint(gl_InstanceID)".to_string()
                } else {
                    "_mp_instance_index".to_string()
                }
            }
            ExprKind::InstanceTexWord(slot) => format!("_mp_inst_word({})", slot),
            ExprKind::DepthClip(a, b, c) => self.call_text(f, "depth_clip", &[*a, *b, *c]),
            ExprKind::EntryIn(i) => {
                let entry = f.entry.as_ref().unwrap();
                let io = &entry.inputs[*i as usize];
                if glsl {
                    match io.binding {
                        IrIoBinding::Builtin(IrBuiltinIo::Position) => "gl_FragCoord".to_string(),
                        IrIoBinding::Builtin(IrBuiltinIo::InstanceIndex) => "uint(gl_InstanceID)".to_string(),
                        IrIoBinding::Builtin(IrBuiltinIo::VertexIndex) => "uint(gl_VertexID)".to_string(),
                        IrIoBinding::Builtin(IrBuiltinIo::FrontFacing) => "gl_FrontFacing".to_string(),
                        IrIoBinding::Builtin(IrBuiltinIo::PointCoord) => "gl_PointCoord".to_string(),
                        _ => io.name.clone(),
                    }
                } else {
                    format!("in.{}", io.name)
                }
            }
            ExprKind::EntryOut(i) => {
                let entry = f.entry.as_ref().unwrap();
                let io = &entry.outputs[*i as usize];
                if glsl {
                    match io.binding {
                        IrIoBinding::Builtin(IrBuiltinIo::Position) => "gl_Position".to_string(),
                        IrIoBinding::Builtin(IrBuiltinIo::PointSize) => "gl_PointSize".to_string(),
                        IrIoBinding::Builtin(IrBuiltinIo::FragDepth | IrBuiltinIo::FragDepthGreater | IrBuiltinIo::FragDepthLess) => "gl_FragDepth".to_string(),
                        _ => io.name.clone(),
                    }
                } else {
                    format!("out_data.{}", io.name)
                }
            }
            ExprKind::Nop | ExprKind::Error | ExprKind::Range(..) => "0".to_string(),
        }
    }

    /// WGSL: a place in a uniform block, as the block holds it (`shader_ir_wgsl::uniform_decl`);
    /// None for any other expression.
    fn wgsl_uniform_place(&mut self, f: &IrFunction, e: ExprId) -> Option<String> {
        match f.exprs[e as usize].kind {
            ExprKind::Global(g) => {
                let uniform = matches!(
                    self.m.globals[g as usize].kind,
                    IrGlobalKind::Io(IrIo::UniformBuffer) | IrGlobalKind::DynUniformBlock | IrGlobalKind::ScopeUniformBlock
                );
                uniform.then(|| self.global_name(g))
            }
            ExprKind::Field(b, k) => {
                let base = self.wgsl_uniform_place(f, b)?;
                Some(format!("{}.{}", base, self.field_name(f.exprs[b as usize].ty, k)))
            }
            ExprKind::Index(b, i) => {
                let base = self.wgsl_uniform_place(f, b)?;
                let i = self.expr(f, i);
                Some(match self.m.get(f.exprs[b as usize].ty) {
                    IrTy::Array(el, _) if crate::shader_ir_wgsl::uniform_padded(self.m, *el) => format!("{}[{}].v", base, i),
                    IrTy::Mat(_, 2) => format!("{}[{}].xy", base, i),
                    _ => format!("{}[{}]", base, i),
                })
            }
            ExprKind::Swizzle(b, lanes, n) => {
                let mut place = self.wgsl_uniform_place(f, b)?;
                place.push('.');
                for k in 0..n as usize {
                    place.push(['x', 'y', 'z', 'w'][lanes[k] as usize & 3]);
                }
                Some(place)
            }
            _ => None,
        }
    }

    /// GLSL has no `T()` zero constructor.
    fn glsl_zero(&self, ty: TyId) -> String {
        match self.m.get(ty) {
            IrTy::Scalar(s) | IrTy::Vec(_, s) => {
                let z = match s {
                    IrScalar::Bool => "false",
                    IrScalar::F32 | IrScalar::F16 | IrScalar::BF16 => "0.0",
                    IrScalar::I8 | IrScalar::I16 | IrScalar::I32 | IrScalar::I64 => "0",
                    IrScalar::U8 | IrScalar::U16 | IrScalar::U32 | IrScalar::U64 => "0u",
                };
                if matches!(self.m.get(ty), IrTy::Scalar(_)) {
                    z.to_string()
                } else {
                    format!("{}({})", self.ty_name(ty), z)
                }
            }
            IrTy::Mat(..) => format!("{}(0.0)", self.ty_name(ty)),
            IrTy::Array(e, n) => {
                let mut parts = Vec::new();
                for _ in 0..*n {
                    parts.push(self.glsl_zero(*e));
                }
                format!("{}({})", self.ty_name(ty), parts.join(", "))
            }
            IrTy::Struct(s) => {
                let mut parts = Vec::new();
                for fd in &self.m.structs[*s as usize].fields {
                    parts.push(self.glsl_zero(fd.ty));
                }
                format!("{}({})", self.ty_name(ty), parts.join(", "))
            }
            _ => "0".to_string(),
        }
    }

    fn binary(&mut self, f: &IrFunction, op: BinOp, a: ExprId, b: ExprId, ty: TyId) -> String {
        let at = f.exprs[a as usize].ty;
        let bt = f.exprs[b as usize].ty;
        let sa = self.expr(f, a);
        let mut sb = self.expr(f, b);
        let glsl = self.glsl();
        if matches!(op, BinOp::Shl | BinOp::Shr) && !glsl {
            // WGSL shifts by a u32 of the left side's shape.
            let n = self.m.lanes(at);
            if n > 1 && self.m.lanes(bt) == 1 {
                sb = format!("vec{}u({})", n, sb);
            }
        }
        if glsl {
            // Component-wise comparisons of vectors are functions.
            if op.is_compare() && self.is_vec(at) {
                let fname = match op {
                    BinOp::Eq => "equal",
                    BinOp::Ne => "notEqual",
                    BinOp::Lt => "lessThan",
                    BinOp::Le => "lessThanEqual",
                    BinOp::Gt => "greaterThan",
                    _ => "greaterThanEqual",
                };
                return format!("{}({}, {})", fname, sa, sb);
            }
            // A float remainder (GLSL's `%` is integer only).
            if op == BinOp::Rem && self.m.scalar_of(ty).map(|s| s.is_float()).unwrap_or(false) {
                return format!("mod({}, {})", sa, sb);
            }
            // Logic on bool vectors.
            if matches!(op, BinOp::LogicAnd | BinOp::LogicOr | BinOp::BitAnd | BinOp::BitOr) && self.is_vec(ty) && self.m.scalar_of(ty) == Some(IrScalar::Bool) {
                let n = self.m.lanes(ty);
                let o = if matches!(op, BinOp::LogicAnd | BinOp::BitAnd) { "&&" } else { "||" };
                let mut parts = Vec::new();
                for k in 0..n {
                    let c = ['x', 'y', 'z', 'w'][k as usize];
                    parts.push(format!("({}.{} {} {}.{})", sa, c, o, sb, c));
                }
                return format!("bvec{}({})", n, parts.join(", "));
            }
            if op == BinOp::BitXor && self.m.scalar_of(ty) == Some(IrScalar::Bool) {
                return format!("({} != {})", sa, sb);
            }
        }
        format!("({} {} {})", sa, op.text(), sb)
    }

    fn call_text(&mut self, f: &IrFunction, name: &str, args: &[ExprId]) -> String {
        let mut s = format!("{}(", name);
        for (k, a) in args.iter().enumerate() {
            if k > 0 {
                s.push_str(", ");
            }
            let t = self.expr(f, *a);
            s.push_str(&t);
        }
        s.push(')');
        s
    }

    /// An argument converted to `ty`'s shape (a scalar splatted, a scalar
    /// of another kind converted), as the component-wise builtins need.
    fn arg_as(&mut self, f: &IrFunction, a: ExprId, ty: TyId) -> String {
        let at = f.exprs[a as usize].ty;
        let s = self.expr(f, a);
        if at == ty {
            return s;
        }
        if self.hlsl() {
            return format!("(({})({}))", self.ty_name(ty), s);
        }
        format!("{}({})", self.ty_name(ty), s)
    }

    fn builtin(&mut self, f: &IrFunction, op: Builtin, args: &[ExprId], ty: TyId) -> String {
        if self.dialect == Dialect::Wgsl {
            if matches!(op, Builtin::TextureNumLevels | Builtin::TextureNumLayers) {
                let name = if op == Builtin::TextureNumLevels { "textureNumLevels" } else { "textureNumLayers" };
                return self.call_text(f, name, args);
            }
            if op == Builtin::ArrayLength {
                return format!("arrayLength(&{})", self.expr(f, args[0]));
            }
            if let Some((name, _)) = crate::shader_ir_wgsl::compute_input(op) {
                return format!("_mp_{name}");
            }
        }
        let glsl = self.glsl();
        let name = match op {
            Builtin::Abs => "abs",
            Builtin::Acos => "acos",
            Builtin::Acosh => "acosh",
            Builtin::Asin => "asin",
            Builtin::Asinh => "asinh",
            Builtin::Atan => "atan",
            Builtin::Atanh => "atanh",
            Builtin::Atan2 => {
                if glsl {
                    "atan"
                } else {
                    "atan2"
                }
            }
            Builtin::Ceil => "ceil",
            Builtin::Clamp => "clamp",
            Builtin::Cos => "cos",
            Builtin::Cosh => "cosh",
            Builtin::Cross => "cross",
            Builtin::Degrees => "degrees",
            Builtin::Distance => "distance",
            Builtin::Dot => "dot",
            Builtin::Exp => "exp",
            Builtin::Exp2 => "exp2",
            Builtin::Floor => "floor",
            Builtin::Fma => {
                if glsl {
                    let a = self.arg_as(f, args[0], ty);
                    let b = self.arg_as(f, args[1], ty);
                    let c = self.arg_as(f, args[2], ty);
                    return format!("({} * {} + {})", a, b, c);
                }
                "fma"
            }
            Builtin::Fract => "fract",
            Builtin::Inverse => {
                if glsl {
                    "inverse"
                } else {
                    self.needs_inverse = true;
                    "_mp_inverse4"
                }
            }
            Builtin::InverseSqrt => {
                if glsl {
                    "inversesqrt"
                } else {
                    "inverseSqrt"
                }
            }
            Builtin::Length => "length",
            Builtin::Log => "log",
            Builtin::Log2 => "log2",
            Builtin::Max => "max",
            Builtin::Min => "min",
            Builtin::Mix => "mix",
            Builtin::Normalize => "normalize",
            Builtin::Pow => "pow",
            Builtin::Radians => "radians",
            // halfway cases to even on every target, as WGSL's and HLSL's round and SPIR-V's
            // RoundEven: MSL's round goes away from zero and GLSL's is either
            Builtin::Round => {
                if self.metal() {
                    "rint"
                } else if glsl {
                    "roundEven"
                } else {
                    "round"
                }
            }
            Builtin::Sign => "sign",
            Builtin::Sin => "sin",
            Builtin::Sinh => "sinh",
            Builtin::Smoothstep => "smoothstep",
            Builtin::Sqrt => "sqrt",
            Builtin::Step => "step",
            Builtin::Tan => "tan",
            Builtin::Tanh => "tanh",
            Builtin::Trunc => "trunc",
            Builtin::Dpdx => {
                if glsl {
                    "dFdx"
                } else {
                    "dpdx"
                }
            }
            Builtin::Dpdy => {
                if glsl {
                    "dFdy"
                } else {
                    "dpdy"
                }
            }
            Builtin::Unpack2f16 | Builtin::Unpack4u8 => {
                let a = self.expr(f, args[0]);
                let at = f.exprs[args[0] as usize].ty;
                if glsl {
                    let n = if op == Builtin::Unpack2f16 { "_mp_unpack2f16" } else { "_mp_unpack4u8" };
                    let a = if at == TY_U32 { format!("uintBitsToFloat({})", a) } else { a };
                    return format!("{}({})", n, a);
                }
                let bits = if at == TY_U32 { a } else { format!("bitcast<u32>({})", a) };
                let n = if op == Builtin::Unpack2f16 { "unpack2x16float" } else { "unpack4x8unorm" };
                return format!("{}({})", n, bits);
            }
            Builtin::Unpack2x16Float => {
                if glsl {
                    "unpackHalf2x16"
                } else {
                    "unpack2x16float"
                }
            }
            Builtin::Unpack2x16Unorm => {
                if glsl {
                    "unpackUnorm2x16"
                } else {
                    "unpack2x16unorm"
                }
            }
            Builtin::Unpack2x16Snorm => {
                if glsl {
                    "unpackSnorm2x16"
                } else {
                    "unpack2x16snorm"
                }
            }
            Builtin::Unpack4x8Unorm => {
                if glsl {
                    "_mp_unpack_unorm4x8"
                } else {
                    "unpack4x8unorm"
                }
            }
            Builtin::Unpack4x8Snorm => {
                if glsl {
                    "_mp_unpack_snorm4x8"
                } else {
                    "unpack4x8snorm"
                }
            }
            // Compute kernels print only to SPIR-V (shader_ir_compute.rs).
            _ => "compute_kernel_builtin_unsupported",
        };
        // Component-wise builtins take arguments of the result's shape
        // (mix's selector and step's edge may be scalars).
        let componentwise = matches!(
            op,
            Builtin::Abs | Builtin::Clamp | Builtin::Max | Builtin::Min | Builtin::Mix | Builtin::Step | Builtin::Smoothstep | Builtin::Pow | Builtin::Atan2
                | Builtin::Fma
        );
        let mut parts = Vec::new();
        for a in args {
            if componentwise && self.m.lanes(ty) >= 1 {
                parts.push(self.arg_as(f, *a, ty));
            } else {
                parts.push(self.expr(f, *a));
            }
        }
        format!("{}({})", name, parts.join(", "))
    }

    fn wgsl_sample(&mut self, f: &IrFunction, s: &IrSample, ty: TyId) -> String {
        let t = self.expr(f, s.tex);
        let smp = format!("_s{}", s.sampler);
        let c = self.expr(f, s.coord);
        let arrayed = matches!(s.tex_type, TextureType::Texture2dArray | TextureType::TextureDepthArray | TextureType::Texture1dArray);
        // the layer rounds to nearest, as GLSL, HLSL, Metal and SPIR-V take it
        let coord = if arrayed { format!("({}).xy, i32(round(({}).z))", c, c) } else { c };
        let depth = matches!(s.tex_type, TextureType::TextureDepth | TextureType::TextureDepthArray);
        let r = match s.kind {
            SampleKind::Implicit => format!("textureSample({}, {}, {})", t, smp, coord),
            SampleKind::Lod => {
                let lod = self.expr(f, s.lod);
                if depth {
                    format!("textureSampleLevel({}, {}, {}, i32({}))", t, smp, coord, lod)
                } else {
                    format!("textureSampleLevel({}, {}, {}, {})", t, smp, coord, lod)
                }
            }
            SampleKind::Bias => {
                let bias = self.expr(f, s.lod);
                format!("textureSampleBias({}, {}, {}, {})", t, smp, coord, bias)
            }
            SampleKind::Video => format!("textureSampleLevel({}, {}, {}, 0.0)", t, smp, coord),
            SampleKind::Grad => {
                let dx = self.expr(f, s.dx);
                let dy = self.expr(f, s.dy);
                format!("textureSampleGrad({}, {}, {}, {}, {})", t, smp, coord, dx, dy)
            }
            SampleKind::CompareLevel0 => {
                let r = self.expr(f, s.reference);
                return format!("textureSampleCompareLevel({}, {}, {}, {})", t, smp, coord, r);
            }
        };
        if depth && ty != TY_F32 {
            // A depth texture samples one value; the IR's sample is a vec4.
            return format!("vec4f({})", r);
        }
        r
    }

    /// GLSL samples through the host's helpers (`sample2d`, `samplecube`,
    /// `sample2dOES`) with one uniform for each texture/sampler pair.
    fn glsl_sample(&mut self, f: &IrFunction, s: &IrSample, ty: TyId) -> String {
        let binding = match f.exprs[s.tex as usize].kind {
            ExprKind::Global(g) => self.glsl_sampler_names.iter()
                .find(|(global, sampler, _)| *global == g && *sampler == s.sampler),
            _ => None,
        };
        let t = match binding {
            Some((_, _, name)) => name.clone(),
            None => self.expr(f, s.tex),
        };
        let c = self.expr(f, s.coord);
        let r = match s.kind {
            SampleKind::CompareLevel0 => {
                let r = self.expr(f, s.reference);
                return format!("textureLod({}, vec3({}, {}), 0.0)", t, c, r);
            }
            SampleKind::Grad => {
                let dx = self.expr(f, s.dx);
                let dy = self.expr(f, s.dy);
                format!("textureGrad({}, {}, {}, {})", t, c, dx, dy)
            }
            SampleKind::Bias => {
                let bias = self.expr(f, s.lod);
                format!("texture({}, {}, {})", t, c, bias)
            }
            SampleKind::Video => {
                if self.glsl_oes_video {
                    format!("sample2dOES({}, {})", t, c)
                } else {
                    format!("sample2d({}, {})", t, c)
                }
            }
            SampleKind::Implicit | SampleKind::Lod => {
                let lod = if s.kind == SampleKind::Lod { Some(self.expr(f, s.lod)) } else { None };
                match s.tex_type {
                    TextureType::TextureCube | TextureType::TextureCubeArray => match lod {
                        Some(l) => format!("samplecube_lod({}, {}, {})", t, c, l),
                        None => format!("samplecube({}, {})", t, c),
                    },
                    TextureType::Texture2dArray | TextureType::TextureDepthArray | TextureType::Texture1dArray | TextureType::Texture3d | TextureType::Texture3dArray => match lod {
                        Some(l) => format!("textureLod({}, {}, {})", t, c, l),
                        None => format!("texture({}, {})", t, c),
                    },
                    TextureType::TextureDepth => match lod {
                        Some(l) => format!("vec4(textureLod({}, vec3({}, 0.0), {}))", t, c, l),
                        None => format!("vec4(texture({}, vec3({}, 0.0)))", t, c),
                    },
                    _ => match lod {
                        Some(l) => format!("sample2d_lod({}, {}, {})", t, c, l),
                        None => format!("sample2d({}, {})", t, c),
                    },
                }
            }
        };
        let r = match (&f.exprs[s.tex as usize].kind, s.tex_type) {
            (ExprKind::Global(g), TextureType::Texture2d) => match self.pick_twins.iter().find(|(pg, _)| pg == g) {
                Some((_, bit)) => format!("_mp_pick_sample({}u, {}, {}, {})", bit, pick_twin_name(&self.plain_global_name(*g)), r, c),
                None => r,
            },
            _ => r,
        };
        if ty == TY_F32 {
            return format!("{}.x", r);
        }
        r
    }


    // ---- HLSL ----

    /// The expressions HLSL spells its own way (None: the shared spelling).
    fn hlsl_expr(&mut self, f: &IrFunction, e: ExprId) -> Option<String> {
        let ex = &f.exprs[e as usize];
        let ty = ex.ty;
        Some(match &ex.kind {
            ExprKind::Binary(op, a, b) => {
                let at = f.exprs[*a as usize].ty;
                let bt = f.exprs[*b as usize].ty;
                let sa = self.expr(f, *a);
                let sb = self.expr(f, *b);
                if *op == BinOp::Mul && (self.is_mat(at) || self.is_mat(bt)) {
                    return Some(format!("mul({}, {})", sb, sa));
                }
                if self.m.scalar_of(ty) == Some(IrScalar::Bool) && self.m.scalar_of(at) == Some(IrScalar::Bool) {
                    match op {
                        BinOp::BitAnd => return Some(format!("({} && {})", sa, sb)),
                        BinOp::BitOr => return Some(format!("({} || {})", sa, sb)),
                        BinOp::BitXor => return Some(format!("({} != {})", sa, sb)),
                        _ => {}
                    }
                }
                format!("({} {} {})", sa, op.text(), sb)
            }
            ExprKind::Convert(a) => format!("(({})({}))", self.ty_name(ty), self.expr(f, *a)),
            ExprKind::Bitcast(a) => {
                let s = self.expr(f, *a);
                match self.m.scalar_of(ty) {
                    Some(IrScalar::U32) => format!("asuint({})", s),
                    Some(IrScalar::I32) => format!("asint({})", s),
                    Some(IrScalar::F32 | IrScalar::F16) => format!("asfloat({})", s),
                    _ => format!("(({})({}))", self.ty_name(ty), s),
                }
            }
            ExprKind::Construct(args) => self.hlsl_construct(f, args, ty),
            ExprKind::Builtin(op, args) => return self.hlsl_builtin(f, *op, args, ty),
            ExprKind::Select(c, t, fl) => {
                let cs = self.expr(f, *c);
                let ts = self.expr(f, *t);
                let fs = self.expr(f, *fl);
                format!("({} ? {} : {})", cs, ts, fs)
            }
            ExprKind::Sample(smp) => {
                let t = self.expr(f, smp.tex);
                let c = self.expr(f, smp.coord);
                let depth = matches!(smp.tex_type, TextureType::TextureDepth | TextureType::TextureDepthArray);
                let r = match smp.kind {
                    SampleKind::CompareLevel0 => {
                        let r = self.expr(f, smp.reference);
                        return Some(format!("{}.SampleCmpLevelZero(_s{}, {}, {})", t, smp.sampler, c, r));
                    }
                    SampleKind::Grad => {
                        let dx = self.expr(f, smp.dx);
                        let dy = self.expr(f, smp.dy);
                        format!("{}.SampleGrad(_s{}, {}, {}, {})", t, smp.sampler, c, dx, dy)
                    }
                    SampleKind::Lod => {
                        let l = self.expr(f, smp.lod);
                        format!("{}.SampleLevel(_s{}, {}, {})", t, smp.sampler, c, l)
                    }
                    SampleKind::Bias => {
                        let b = self.expr(f, smp.lod);
                        format!("{}.SampleBias(_s{}, {}, {})", t, smp.sampler, c, b)
                    }
                    // D3D11 samples level 0 (no implicit derivatives), as
                    // the platform's textures have one level.
                    SampleKind::Implicit | SampleKind::Video => format!("{}.SampleLevel(_s{}, {}, 0.0)", t, smp.sampler, c),
                };
                // The pick variant: a 2D texture's sample also reads its twin.
                let r = match (&f.exprs[smp.tex as usize].kind, smp.tex_type) {
                    (ExprKind::Global(g), TextureType::Texture2d) => match self.pick_twins.iter().find(|(pg, _)| pg == g) {
                        Some((_, bit)) => format!("_mp_pick_sample({}u, {}, {}, {})", bit, pick_twin_name(&self.plain_global_name(*g)), r, c),
                        None => r,
                    },
                    _ => r,
                };
                if ty == TY_F32 {
                    if depth {
                        return Some(r);
                    }
                    return Some(format!("{}.x", r));
                }
                if depth {
                    return Some(format!("((float4)({}))", r));
                }
                r
            }
            ExprKind::TexSize(t) => {
                if let ExprKind::Global(g) = f.exprs[*t as usize].kind {
                    if self.m.integer_textures.contains_key(&g)
                        || matches!(self.m.globals[g as usize].kind, IrGlobalKind::StorageTexture(_))
                        || !matches!(self.m.get(f.ty_of(*t)), IrTy::Texture(TextureType::Texture2d | TextureType::TextureDepth | TextureType::Texture3d)) {
                        let dims = self.hlsl_texture_info(g);
                        let lanes = if self.m.lanes(ty) == 3 { "xyz" } else { "xy" };
                        return Some(format!("{}({dims}.{lanes})", self.ty_name(ty)));
                    }
                }
                let ts = self.expr(f, *t);
                if self.m.lanes(ty) == 3 {
                    format!("{}(_mpTexSize3D({}))", self.ty_name(ty), ts)
                } else if self.m.scalar_of(ty) == Some(IrScalar::U32) {
                    format!("((uint2)_mpTexSize2D({}))", ts)
                } else {
                    format!("_mpTexSize2D({})", ts)
                }
            }
            ExprKind::TexLoad(t, c, layer, lod) => {
                let tt = f.exprs[*t as usize].ty;
                let depth = matches!(self.m.get(tt), IrTy::Texture(TextureType::TextureDepth));
                let ts = self.expr(f, *t);
                let cs = self.expr(f, *c);
                let ls = self.expr(f, *lod);
                let r = if *layer != NO_EXPR {
                    let l = self.expr(f, *layer);
                    format!("{}.Load(int4({}, {}, {}))", ts, cs, l, ls)
                } else if matches!(self.m.get(tt), IrTy::Texture(TextureType::Texture3d)) {
                    format!("{}.Load(int4({}, {}))", ts, cs, ls)
                } else {
                    format!("{}.Load(int3({}, {}))", ts, cs, ls)
                };
                if ty == TY_F32 && !depth {
                    format!("{}.x", r)
                } else {
                    r
                }
            }
            ExprKind::PassMatrix(which) => format!("unibuf_draw_pass.{}", self.ident(pass_matrix_name(*which).to_string())),
            ExprKind::DepthClip(_, color, _) => self.expr(f, *color),
            ExprKind::EntryIn(i) => {
                let entry = f.entry.as_ref().unwrap();
                format!("input.{}", entry.inputs[*i as usize].name)
            }
            ExprKind::EntryOut(i) => {
                let entry = f.entry.as_ref().unwrap();
                format!("out_data.{}", entry.outputs[*i as usize].name)
            }
            _ => return None,
        })
    }

    fn hlsl_construct(&mut self, f: &IrFunction, args: &[ExprId], ty: TyId) -> String {
        let mut parts = Vec::new();
        for a in args {
            parts.push(self.expr(f, *a));
        }
        match self.m.get(ty).clone() {
            IrTy::Array(..) => {
                if parts.is_empty() {
                    return self.hlsl_zero_init(ty);
                }
                format!("{{{}}}", parts.join(", "))
            }
            IrTy::Struct(s) => {
                if parts.is_empty() {
                    return format!("(({})0)", self.ty_name(ty));
                }
                if !self.hlsl_ctors.contains(&s) {
                    self.hlsl_ctors.push(s);
                }
                format!("_mp_make_{}({})", self.struct_name(s), parts.join(", "))
            }
            IrTy::Mat(c, r) => {
                let name = self.ty_name(ty);
                if parts.is_empty() {
                    return format!("(({})0)", name);
                }
                if parts.len() == 1 {
                    let at = f.exprs[args[0] as usize].ty;
                    if self.is_mat(at) {
                        return format!("(({})({}))", name, parts[0]);
                    }
                    // A scalar on the diagonal.
                    let mut cells = Vec::new();
                    for i in 0..c {
                        for j in 0..r {
                            cells.push(if i == j { parts[0].clone() } else { "0.0".to_string() });
                        }
                    }
                    return format!("{}({})", name, cells.join(", "));
                }
                format!("{}({})", name, parts.join(", "))
            }
            IrTy::Vec(..) => {
                let name = self.ty_name(ty);
                if parts.is_empty() {
                    return format!("(({})0)", name);
                }
                if parts.len() == 1 && self.m.lanes(f.exprs[args[0] as usize].ty) <= 1 {
                    return format!("(({})({}))", name, parts[0]);
                }
                format!("{}({})", name, parts.join(", "))
            }
            _ => {
                let name = self.ty_name(ty);
                if parts.is_empty() {
                    return format!("(({})0)", name);
                }
                format!("(({})({}))", name, parts[0])
            }
        }
    }

    /// A zero in a declaration's initializer (arrays as initializer lists).
    pub fn hlsl_zero_init(&self, ty: TyId) -> String {
        match self.m.get(ty) {
            IrTy::Array(e, n) => {
                let mut parts = Vec::new();
                for _ in 0..*n {
                    parts.push(self.hlsl_zero_init(*e));
                }
                format!("{{{}}}", parts.join(", "))
            }
            _ => format!("(({})0)", self.ty_name(ty)),
        }
    }

    /// Assignments HLSL cannot write as one: an array from its elements.
    fn hlsl_assign(&mut self, f: &IrFunction, p: ExprId, v: ExprId, indent: usize, out: &mut String) -> bool {
        let IrTy::Array(..) = self.m.get(f.exprs[p as usize].ty) else { return false };
        let ExprKind::Construct(args) = &f.exprs[v as usize].kind else { return false };
        let place = self.expr(f, p);
        for (k, a) in args.iter().enumerate() {
            let val = self.expr(f, *a);
            Self::pad(out, indent);
            writeln!(out, "{}[{}] = {};", place, k, val).ok();
        }
        true
    }

    fn hlsl_texture_info(&mut self, g: GlobalId) -> String {
        if !self.hlsl_texture_queries.contains(&g) { self.hlsl_texture_queries.push(g); }
        format!("_mpTextureInfo{g}()")
    }

    /// HLSL reports dimensions through out parameters. Return width, height,
    /// depth or array length, and mip count, using each view's overload.
    pub fn hlsl_texture_helpers(&self, out: &mut String) {
        for &g in &self.hlsl_texture_queries {
            let global = &self.m.globals[g as usize];
            let IrTy::Texture(tt) = self.m.get(global.ty) else { continue };
            let axes = match tt {
                TextureType::Texture1d => "w",
                TextureType::Texture1dArray => "w, z",
                TextureType::Texture2dArray | TextureType::TextureDepthArray | TextureType::TextureCubeArray
                    | TextureType::Texture3d | TextureType::Texture3dArray => "w, h, z",
                _ => "w, h",
            };
            let args = if matches!(global.kind, IrGlobalKind::StorageTexture(_)) {
                axes.to_string()
            } else {
                format!("0u, {axes}, levels")
            };
            let tex = self.plain_global_name(g);
            writeln!(out, "uint4 _mpTextureInfo{g}() {{ uint w, h = 1u, z = 1u, levels = 1u; {tex}.GetDimensions({args}); return uint4(w, h, z, levels); }}").ok();
        }
    }

    fn hlsl_builtin(&mut self, f: &IrFunction, op: Builtin, args: &[ExprId], ty: TyId) -> Option<String> {
        let name = match op {
            Builtin::TextureNumLevels | Builtin::TextureNumLayers => {
                let ExprKind::Global(g) = f.exprs[args[0] as usize].kind else { return None };
                let component = if op == Builtin::TextureNumLevels { "w" } else { "z" };
                return Some(format!("{}.{component}", self.hlsl_texture_info(g)));
            }
            Builtin::Atan2 => "atan2",
            Builtin::Fract => "frac",
            Builtin::Mix => "lerp",
            Builtin::InverseSqrt => "rsqrt",
            Builtin::Dpdx => "ddx",
            Builtin::Dpdy => "ddy",
            Builtin::Fma => "mad",
            Builtin::Inverse => {
                self.needs_inverse = true;
                "_mp_inverse4"
            }
            Builtin::Sign => {
                let a = self.expr(f, args[0]);
                return Some(format!("(({})sign({}))", self.ty_name(ty), a));
            }
            Builtin::Asinh => {
                let a = self.expr(f, args[0]);
                return Some(format!("_mp_asinh({})", a));
            }
            Builtin::Acosh => {
                let a = self.expr(f, args[0]);
                return Some(format!("_mp_acosh({})", a));
            }
            Builtin::Atanh => {
                let a = self.expr(f, args[0]);
                return Some(format!("_mp_atanh({})", a));
            }
            Builtin::Unpack2f16 | Builtin::Unpack4u8 => {
                let a = self.expr(f, args[0]);
                let at = f.exprs[args[0] as usize].ty;
                let n = if op == Builtin::Unpack2f16 { "_mp_unpack2f16" } else { "_mp_unpack4u8" };
                let a = if at == TY_F32 { a } else { format!("asfloat({})", a) };
                return Some(format!("{}({})", n, a));
            }
            Builtin::Unpack2x16Float => "_mp_unpack_half2x16",
            Builtin::Unpack2x16Unorm => "_mp_unpack_unorm2x16",
            Builtin::Unpack2x16Snorm => "_mp_unpack_snorm2x16",
            Builtin::Unpack4x8Unorm => "_mp_unpack_unorm4x8",
            Builtin::Unpack4x8Snorm => "_mp_unpack_snorm4x8",
            _ => return None,
        };
        let componentwise = matches!(op, Builtin::Mix | Builtin::Atan2 | Builtin::Fma);
        let mut parts = Vec::new();
        for a in args {
            if componentwise {
                parts.push(self.arg_as(f, *a, ty));
            } else {
                parts.push(self.expr(f, *a));
            }
        }
        Some(format!("{}({})", name, parts.join(", ")))
    }


    // ---- Metal ----

    /// Integer `a % b` of type `ty` through the `_mp_rem` helpers ([`crate::shader_ir_metal::METAL_HELPERS`]),
    /// a vector's lane by lane, each operand at `ty` (a scalar beside a vector is splat).
    fn metal_int_rem(&self, ty: TyId, a: &str, b: &str) -> String {
        let lanes = self.m.lanes(ty);
        let scalar = self.scalar_name(self.m.scalar_of(ty).unwrap());
        if lanes == 1 {
            format!("_mp_rem<{scalar}>({a}, {b})")
        } else {
            let t = self.ty_name(ty);
            format!("_mp_remv<{scalar}>({t}({a}), {t}({b}))")
        }
    }

    fn metal_construct(&self, ty: TyId, parts: &[String]) -> String {
        let name = self.ty_name(ty);
        match self.m.get(ty) {
            IrTy::Struct(_) | IrTy::Array(..) => format!("{}{{{}}}", name, parts.join(", ")),
            _ if parts.is_empty() => format!("{}(0)", name),
            _ => format!("{}({})", name, parts.join(", ")),
        }
    }

    /// The expressions MSL spells its own way (None: the shared spelling).
    fn metal_expr(&mut self, f: &IrFunction, e: ExprId) -> Option<String> {
        let ex = &f.exprs[e as usize];
        let ty = ex.ty;
        Some(match &ex.kind {
            ExprKind::Convert(src) if matches!(self.m.get(ty), IrTy::CooperativeMatrix(_)) =>
                self.metal_cm_convert(f, *src, ty),
            ExprKind::Construct(args) if matches!(self.m.get(ty), IrTy::CooperativeMatrix(_)) => {
                let IrTy::CooperativeMatrix(cm) = *self.m.get(ty) else { unreachable!() };
                let v = args.first().map_or_else(|| "0".into(), |a| self.expr(f, *a));
                format!("_mp_cm_fill_{}({v})", metal_cm_shape(cm))
            }
            ExprKind::Binary(op, a, b) => {
                let at = f.exprs[*a as usize].ty;
                let sa = self.expr(f, *a);
                let sb = self.expr(f, *b);
                if self.m.scalar_of(at) == Some(IrScalar::BF16) {
                    let wide = |t| match self.m.lanes(t) { 0 | 1 => "float".to_owned(), n => format!("float{n}") };
                    let lhs = format!("{}({sa})", wide(at));
                    let rhs = format!("{}({sb})", wide(f.exprs[*b as usize].ty));
                    let expr = if *op == BinOp::Rem { format!("fmod({lhs}, {rhs})") }
                        else { format!("({lhs} {} {rhs})", op.text()) };
                    return Some(format!("{}({expr})", self.ty_name(ty)));
                }
                if *op == BinOp::Rem && self.m.scalar_of(ty).map(|s| s.is_float()).unwrap_or(false) {
                    let sa = if self.m.lanes(at) < self.m.lanes(ty) { format!("{}({})", self.ty_name(ty), sa) } else { sa };
                    return Some(format!("fmod({}, {})", sa, sb));
                }
                if *op == BinOp::Rem && self.m.scalar_of(ty).is_some_and(|s| s.is_int()) {
                    return Some(self.metal_int_rem(ty, &sa, &sb));
                }
                if self.m.scalar_of(ty) == Some(IrScalar::Bool) && self.m.scalar_of(at) == Some(IrScalar::Bool) {
                    let o = match op {
                        BinOp::BitAnd | BinOp::LogicAnd => Some("&&"),
                        BinOp::BitOr | BinOp::LogicOr => Some("||"),
                        BinOp::BitXor => Some("!="),
                        _ => None,
                    };
                    if let Some(o) = o {
                        if self.is_vec(ty) {
                            let n = self.m.lanes(ty);
                            let mut parts = Vec::new();
                            for k in 0..n {
                                let c = ['x', 'y', 'z', 'w'][k as usize];
                                parts.push(format!("({}.{} {} {}.{})", sa, c, o, sb, c));
                            }
                            return Some(format!("bool{}({})", n, parts.join(", ")));
                        }
                        return Some(format!("({} {} {})", sa, o, sb));
                    }
                }
                let expr = format!("({} {} {})", sa, op.text(), sb);
                if matches!(self.m.get(ty), IrTy::Scalar(IrScalar::I8 | IrScalar::U8 | IrScalar::I16 | IrScalar::U16)) {
                    format!("{}({expr})", self.ty_name(ty))
                } else { expr }
            }
            ExprKind::Bitcast(a) => {
                let from = f.exprs[*a as usize].ty;
                let value = self.expr(f, *a);
                if self.m.scalar_of(from).is_some_and(|s| s.width() == 2) && matches!(self.m.scalar_of(ty), Some(IrScalar::U32 | IrScalar::I32)) {
                    let half_bits = match self.m.lanes(from) { 0 | 1 => "ushort".into(), n => format!("ushort{n}") };
                    format!("{}(as_type<{half_bits}>({value}))", self.ty_name(ty))
                } else { format!("as_type<{}>({value})", self.ty_name(ty)) }
            }
            ExprKind::Construct(args) => {
                let mut parts = Vec::new();
                for a in args {
                    parts.push(self.expr(f, *a));
                }
                self.metal_construct(ty, &parts)
            }
            ExprKind::Builtin(op, args) => return self.metal_builtin(f, *op, args, ty),
            ExprKind::Select(c, t, fl) => {
                let ct = f.exprs[*c as usize].ty;
                let cs = self.expr(f, *c);
                let ts = self.expr(f, *t);
                let fs = self.expr(f, *fl);
                if self.is_vec(ct) {
                    format!("select({}, {}, {})", fs, ts, cs)
                } else {
                    format!("({} ? {} : {})", cs, ts, fs)
                }
            }
            ExprKind::Sample(smp) => {
                let t = self.expr(f, smp.tex);
                let c = self.expr(f, smp.coord);
                let arrayed = matches!(smp.tex_type, TextureType::Texture2dArray | TextureType::TextureDepthArray | TextureType::Texture1dArray);
                let coord = if arrayed { format!("({}).xy, uint(({}).z + 0.5)", c, c) } else { c.clone() };
                let depth = matches!(smp.tex_type, TextureType::TextureDepth | TextureType::TextureDepthArray);
                let smp_ref = if self.m.dynamic_samplers {
                    format!("_mp._s{}", smp.sampler)
                } else {
                    format!("_s{}", smp.sampler)
                };
                let r = match smp.kind {
                    SampleKind::CompareLevel0 => {
                        let r = self.expr(f, smp.reference);
                        return Some(format!("{}.sample_compare({}, {}, {})", t, smp_ref, coord, r));
                    }
                    SampleKind::Grad => {
                        let dx = self.expr(f, smp.dx);
                        let dy = self.expr(f, smp.dy);
                        let grad_fn = match smp.tex_type {
                            TextureType::TextureCube | TextureType::TextureCubeArray => "gradientcube",
                            TextureType::Texture3d | TextureType::Texture3dArray => "gradient3d",
                            _ => "gradient2d",
                        };
                        format!("{}.sample({}, {}, {}({}, {}))", t, smp_ref, coord, grad_fn, dx, dy)
                    }
                    SampleKind::Lod => {
                        let l = self.expr(f, smp.lod);
                        format!("{}.sample({}, {}, level({}))", t, smp_ref, coord, l)
                    }
                    SampleKind::Bias => {
                        let b = self.expr(f, smp.lod);
                        if self.compute.is_some() {
                            format!("{}.sample({}, {}, level(0.0))", t, smp_ref, coord)
                        } else {
                            format!("{}.sample({}, {}, bias({}))", t, smp_ref, coord, b)
                        }
                    }
                    // a kernel has no derivatives: an implicit sample reads the top level
                    SampleKind::Implicit | SampleKind::Video if self.compute.is_some() => format!("{}.sample({}, {}, level(0.0))", t, smp_ref, coord),
                    SampleKind::Implicit | SampleKind::Video => format!("{}.sample({}, {})", t, smp_ref, coord),
                };
                // The pick variant: a 2D texture's sample also reads its twin.
                let r = match (&f.exprs[smp.tex as usize].kind, smp.tex_type) {
                    (ExprKind::Global(g), TextureType::Texture2d) => match self.pick_twins.iter().find(|(pg, _)| pg == g) {
                        Some((_, bit)) => {
                            let twin = format!("_mp.{}", pick_twin_name(&self.plain_global_name(*g)));
                            format!("_mp_pick_sample(_mp, {}u, {}, {}, {})", bit, twin, r, c)
                        }
                        None => r,
                    },
                    _ => r,
                };
                if ty == TY_F32 {
                    if depth {
                        return Some(r);
                    }
                    return Some(format!("{}.x", r));
                }
                if depth {
                    return Some(format!("float4({})", r));
                }
                r
            }
            ExprKind::TexSize(t) => {
                let ts = self.expr(f, *t);
                if self.m.lanes(ty) == 3 {
                    let third = if matches!(self.m.get(f.ty_of(*t)), IrTy::Texture(TextureType::Texture3d)) { "get_depth" } else { "get_array_size" };
                    format!("{}({ts}.get_width(), {ts}.get_height(), {ts}.{third}())", self.ty_name(ty))
                } else if self.m.scalar_of(ty) == Some(IrScalar::U32) {
                    format!("uint2({0}.get_width(), {0}.get_height())", ts)
                } else {
                    format!("float2({0}.get_width(), {0}.get_height())", ts)
                }
            }
            ExprKind::TexLoad(t, c, layer, lod) => {
                let tt = f.exprs[*t as usize].ty;
                let depth = matches!(self.m.get(tt), IrTy::Texture(TextureType::TextureDepth | TextureType::TextureDepthArray));
                let ts = self.expr(f, *t);
                let cs = self.expr(f, *c);
                let ls = self.expr(f, *lod);
                let r = if *layer != NO_EXPR {
                    let l = self.expr(f, *layer);
                    format!("{}.read(uint2({}), uint({}), uint({}))", ts, cs, l, ls)
                } else if matches!(self.m.get(tt), IrTy::Texture(TextureType::Texture3d)) {
                    format!("{}.read(uint3({}), uint({}))", ts, cs, ls)
                } else {
                    format!("{}.read(uint2({}), uint({}))", ts, cs, ls)
                };
                if ty == TY_F32 && !depth {
                    format!("{}.x", r)
                } else {
                    r
                }
            }
            ExprKind::PassMatrix(which) => format!("(*_mp.unibuf_draw_pass).{}", self.ident(pass_matrix_name(*which).to_string())),
            ExprKind::DepthClip(_, color, _) => self.expr(f, *color),
            ExprKind::InstanceIndex => "_mp._mp_instance_index".to_string(),
            ExprKind::EntryIn(i) => {
                let entry = f.entry.as_ref().unwrap();
                let io = &entry.inputs[*i as usize];
                match entry.stage {
                    IrStage::Vertex | IrStage::Compute => io.name.clone(),
                    IrStage::Fragment => match io.binding {
                        IrIoBinding::Builtin(IrBuiltinIo::FrontFacing | IrBuiltinIo::PointCoord) => io.name.clone(),
                        _ => format!("input.{}", io.name),
                    },
                }
            }
            ExprKind::EntryOut(i) => {
                let entry = f.entry.as_ref().unwrap();
                format!("out_data.{}", entry.outputs[*i as usize].name)
            }
            _ => return None,
        })
    }

    fn metal_cm_scratch(&self) -> String {
        let elems = self.compute.unwrap().cooperative_matrices.iter().map(|cm| cm.rows * cm.cols).max().unwrap();
        format!("(_mp._mp_cm_scratch + _mp._subgroup_id * {elems}u)")
    }

    fn metal_cm_convert(&mut self, f: &IrFunction, src: ExprId, dst: TyId) -> String {
        let IrTy::CooperativeMatrix(a) = *self.m.get(f.ty_of(src)) else { unreachable!() };
        let IrTy::CooperativeMatrix(b) = *self.m.get(dst) else { unreachable!() };
        format!("_mp_cm_convert_{}_{}({}, {}, _mp._subgroup_lane)", metal_cm_shape(a), metal_cm_shape(b),
            self.expr(f, src), self.metal_cm_scratch())
    }

    fn metal_builtin(&mut self, f: &IrFunction, op: Builtin, args: &[ExprId], ty: TyId) -> Option<String> {
        let name = match op {
            Builtin::TextureNumLevels => return Some(format!("{}.get_num_mip_levels()", self.expr(f, args[0]))),
            Builtin::TextureNumLayers => return Some(format!("{}.get_array_size()", self.expr(f, args[0]))),
            Builtin::CooperativeLoad | Builtin::CooperativeStore => {
                let store = op == Builtin::CooperativeStore;
                let cm_ty = if store { f.ty_of(args[1]) } else { ty };
                let IrTy::CooperativeMatrix(cm) = *self.m.get(cm_ty) else { unreachable!() };
                let scalar = self.scalar_name(cm.scalar.ir_scalar().unwrap());
                let (g, off) = self.memory_place(f, args[0], true)?;
                let space = if self.m.globals[g as usize].kind == IrGlobalKind::Io(IrIo::Workgroup) { "threadgroup" } else { "device" };
                let elem = ir_array_stride(self.m, f.ty_of(args[0]));
                let qual = if store { "" } else { "const " };
                let ptr = format!("reinterpret_cast<{qual}{space} {scalar} *>(reinterpret_cast<{qual}{space} uchar *>({}) + ({off}))", self.global_name(g));
                let stride = self.expr(f, args[1 + usize::from(store)]);
                let layout = self.expr(f, args[2 + usize::from(store)]);
                let args_tail = format!("{ptr}, ulong({stride}) * {elem}ul / sizeof({scalar}), bool({layout})");
                let shape = metal_cm_shape(cm);
                return Some(if store { format!("_mp_cm_store_{shape}({}, {args_tail})", self.expr(f, args[1])) }
                    else { format!("_mp_cm_load_{shape}({args_tail})") });
            }
            Builtin::CooperativeMulAdd => {
                let names: Vec<_> = args.iter().map(|&a| match self.m.get(f.ty_of(a)) {
                    IrTy::CooperativeMatrix(cm) => metal_cm_shape(*cm), _ => unreachable!(),
                }).collect();
                let values: Vec<_> = args.iter().map(|&a| self.expr(f, a)).collect();
                return Some(format!("_mp_cm_mma_{}({})", names.join("_"), values.join(", ")));
            }
            Builtin::CooperativeLen | Builtin::CooperativeRowOf | Builtin::CooperativeColOf => {
                let IrTy::CooperativeMatrix(cm) = *self.m.get(f.ty_of(args[0])) else { unreachable!() };
                if op == Builtin::CooperativeLen { return Some(format!("{}u", cm.rows * cm.cols / 32)); }
                let (r, c) = metal_cm_coords(cm, "_mp._subgroup_lane", &self.expr(f, args[1]));
                return Some(if op == Builtin::CooperativeRowOf { r } else { c });
            }
            Builtin::CooperativeRepackCToA => return Some(self.metal_cm_convert(f, args[0], ty)),
            Builtin::CooperativeGet | Builtin::CooperativeSet | Builtin::CooperativeScale |
            Builtin::CooperativeRowScale | Builtin::CooperativeRowSum | Builtin::CooperativeRowMax => {
                let IrTy::CooperativeMatrix(cm) = *self.m.get(f.ty_of(args[0])) else { unreachable!() };
                let mut operands = vec![self.expr(f, args[0]), self.metal_cm_scratch(), "_mp._subgroup_lane".into()];
                operands.extend(args[1..].iter().map(|&a| self.expr(f, a)));
                return Some(format!("_mp_cm_{op:?}_{}({})", metal_cm_shape(cm), operands.join(", ")));
            }
            Builtin::InverseSqrt => "rsqrt",
            Builtin::Dpdx => "dfdx",
            Builtin::Dpdy => "dfdy",
            Builtin::Inverse => "_mp_inverse",
            Builtin::Unpack2f16 | Builtin::Unpack4u8 => {
                let a = self.expr(f, args[0]);
                let at = f.exprs[args[0] as usize].ty;
                let n = if op == Builtin::Unpack2f16 { "_mp_unpack2f16" } else { "_mp_unpack4u8" };
                let a = if at == TY_F32 { a } else { format!("as_type<float>({})", a) };
                return Some(format!("{}({})", n, a));
            }
            Builtin::Unpack2x16Float => {
                let a = self.expr(f, args[0]);
                return Some(format!("float2(as_type<half2>({}))", a));
            }
            Builtin::Unpack2x16Unorm => "unpack_unorm2x16_to_float",
            Builtin::Unpack2x16Snorm => "unpack_snorm2x16_to_float",
            Builtin::Unpack4x8Unorm => "unpack_unorm4x8_to_float",
            Builtin::Unpack4x8Snorm => "unpack_snorm4x8_to_float",
            _ => return None,
        };
        let mut parts = Vec::new();
        for a in args {
            parts.push(self.expr(f, *a));
        }
        Some(format!("{}({})", name, parts.join(", ")))
    }

    // ---- statements ----

    pub fn stmts(&mut self, f: &IrFunction, stmts: &[Stmt], indent: usize, out: &mut String) {
        if self.hlsl() && crate::shader_ir_short_circuit::needed(f, stmts) {
            let mut lowered = f.clone();
            let stmts = crate::shader_ir_short_circuit::lower(&mut lowered, stmts);
            self.stmts(&lowered, &stmts, indent, out);
            return;
        }
        for s in stmts {
            self.stmt(f, s, indent, out);
        }
    }

    fn pad(out: &mut String, indent: usize) {
        for _ in 0..indent {
            out.push_str("    ");
        }
    }

    fn stmt(&mut self, f: &IrFunction, s: &Stmt, indent: usize, out: &mut String) {
        if self.dialect == Dialect::Wgsl && self.wgsl_inout_stmt(f, s, indent, out) {
            return;
        }
        let glsl = self.c_like();
        match s {
            Stmt::Local(l, init) => {
                let local = &f.locals[*l as usize];
                if local.ty == TY_VOID {
                    return;
                }
                let name = self.local_name(f, *l);
                Self::pad(out, indent);
                let missing = *init == NO_EXPR || matches!(f.exprs[*init as usize].kind, ExprKind::Error);
                if glsl {
                    let mut decl = self.decl(local.ty, &name);
                    // precise math in HLSL: a `precise` value's ops never fuse or reassociate
                    if self.hlsl() && self.m.precise
                        && (matches!(self.m.get(local.ty), IrTy::Mat(..)) || matches!(self.m.get(local.ty), IrTy::Scalar(s) | IrTy::Vec(_, s) if s.is_float()))
                    {
                        decl.insert_str(0, "precise ");
                    }
                    if missing {
                        let z = if self.hlsl() {
                            self.hlsl_zero_init(local.ty)
                        } else if self.metal() {
                            format!("{}{{}}", self.ty_name(local.ty))
                        } else {
                            self.glsl_zero(local.ty)
                        };
                        writeln!(out, "{} = {};", decl, z).ok();
                    } else {
                        let v = self.expr(f, *init);
                        writeln!(out, "{} = {};", decl, v).ok();
                    }
                    return;
                }
                let ty = self.ty_name(local.ty);
                let composite = matches!(self.m.get(local.ty), IrTy::Vec(..) | IrTy::Mat(..) | IrTy::Struct(_) | IrTy::Array(..));
                let kw = if local.mutable || composite { "var" } else { "let" };
                if missing {
                    if kw == "var" {
                        writeln!(out, "var {}: {};", name, ty).ok();
                    } else {
                        writeln!(out, "let {}: {} = {}();", name, ty, ty).ok();
                    }
                } else {
                    let v = self.expr(f, *init);
                    writeln!(out, "{} {}: {} = {};", kw, name, ty, v).ok();
                }
            }
            Stmt::Assign(p, v) => {
                if self.hlsl() && self.raw_buffer_store(f, *p, None, *v, indent, out) { return; }
                if self.hlsl() && self.compute.is_some() && self.vector_lane_store(f, *p, None, *v, indent, out) { return; }
                if self.hlsl() && self.hlsl_assign(f, *p, *v, indent, out) {
                    return;
                }
                if !glsl {
                    if let ExprKind::Swizzle(base, lanes, n) = f.exprs[*p as usize].kind {
                        if n > 1 {
                            // WGSL writes one lane at a time.
                            let vt = f.exprs[*v as usize].ty;
                            let val = self.expr(f, *v);
                            let b = self.expr(f, base);
                            Self::pad(out, indent);
                            write!(out, "{{ let _w: {} = {};", self.ty_name(vt), val).ok();
                            for k in 0..n as usize {
                                let c = ['x', 'y', 'z', 'w'][lanes[k] as usize & 3];
                                let src = ['x', 'y', 'z', 'w'][k];
                                write!(out, " {}.{} = _w.{};", b, c, src).ok();
                            }
                            out.push_str(" }\n");
                            return;
                        }
                    }
                }
                let p = self.expr(f, *p);
                let v = self.expr(f, *v);
                Self::pad(out, indent);
                writeln!(out, "{} = {};", p, v).ok();
            }
            Stmt::CompoundAssign(p, op, v) => {
                if self.hlsl() && self.raw_buffer_store(f, *p, Some(*op), *v, indent, out) { return; }
                if self.hlsl() && self.compute.is_some() && self.vector_lane_store(f, *p, Some(*op), *v, indent, out) { return; }
                if !glsl {
                    if let ExprKind::Swizzle(base, lanes, n) = f.exprs[*p as usize].kind {
                        if n > 1 {
                            // WGSL writes one lane at a time: the right side once, then each lane.
                            let pt = f.exprs[*p as usize].ty;
                            let place = self.expr(f, *p);
                            let val = self.expr(f, *v);
                            let val = match matches!(op, BinOp::Shl | BinOp::Shr) && self.m.lanes(f.exprs[*v as usize].ty) == 1 {
                                true => format!("vec{}u({})", n, val),
                                false => val,
                            };
                            let b = self.expr(f, base);
                            Self::pad(out, indent);
                            write!(out, "{{ let _w: {} = ({} {} {});", self.ty_name(pt), place, op.text(), val).ok();
                            for k in 0..n as usize {
                                let c = ['x', 'y', 'z', 'w'][lanes[k] as usize & 3];
                                let src = ['x', 'y', 'z', 'w'][k];
                                write!(out, " {}.{} = _w.{};", b, c, src).ok();
                            }
                            out.push_str(" }\n");
                            return;
                        }
                    }
                }
                let pt = f.exprs[*p as usize].ty;
                let place = self.expr(f, *p);
                let mut val = self.expr(f, *v);
                Self::pad(out, indent);
                if self.hlsl() && *op == BinOp::Mul && (self.is_mat(pt) || self.is_mat(f.exprs[*v as usize].ty)) {
                    writeln!(out, "{} = mul({}, {});", place, val, place).ok();
                    return;
                }
                if self.metal() && *op == BinOp::Rem && self.m.scalar_of(pt).map(|s| s.is_float()).unwrap_or(false) {
                    writeln!(out, "{} = fmod({}, {});", place, place, val).ok();
                    return;
                }
                if self.metal() && *op == BinOp::Rem && self.m.scalar_of(pt).is_some_and(|s| s.is_int()) {
                    writeln!(out, "{} = {};", place, self.metal_int_rem(pt, &place, &val)).ok();
                    return;
                }
                if self.glsl() && *op == BinOp::Rem && self.m.scalar_of(pt).map(|s| s.is_float()).unwrap_or(false) {
                    writeln!(out, "{} = mod({}, {});", place, place, val).ok();
                    return;
                }
                if matches!(op, BinOp::Shl | BinOp::Shr) && !glsl {
                    let n = self.m.lanes(pt);
                    if n > 1 && self.m.lanes(f.exprs[*v as usize].ty) == 1 {
                        val = format!("vec{}u({})", n, val);
                    }
                }
                writeln!(out, "{} {}= {};", place, op.text(), val).ok();
            }
            Stmt::Expr(e) => {
                if matches!(f.exprs[*e as usize].kind, ExprKind::Nop | ExprKind::Error) {
                    return;
                }
                if self.hlsl() && self.m.precise {
                    if let ExprKind::Builtin(Builtin::StorageTextureWrite, args) = &f.exprs[*e as usize].kind {
                        let tex = self.expr(f, args[0]);
                        let coord = self.expr(f, args[1]);
                        let value = self.expr(f, args[2]);
                        let ty = f.exprs[args[2] as usize].ty;
                        let precise = if self.m.scalar_of(ty).is_some_and(|s| s.is_float()) { "precise " } else { "" };
                        Self::pad(out, indent);
                        let coord_ty = self.ty_name(f.ty_of(args[1]));
                        writeln!(out, "{{ {coord_ty} _coord = {coord}; {precise}{} _texel = {value}; {tex}[_coord] = _texel; }}", self.ty_name(ty)).ok();
                        return;
                    }
                }
                let ty = f.exprs[*e as usize].ty;
                let v = self.expr(f, *e);
                Self::pad(out, indent);
                if glsl || ty == TY_VOID {
                    writeln!(out, "{};", v).ok();
                } else {
                    writeln!(out, "_ = {};", v).ok();
                }
            }
            Stmt::If(c, a, b) => {
                // FXC may flatten ordinary conditionals, evaluating guarded loads.
                let branch = if self.hlsl() && matches!(f.exprs[*c as usize].kind,
                    ExprKind::Local(l) if f.locals[l as usize].kind == LocalKind::Temp) { "[branch] " } else { "" };
                let c = self.expr(f, *c);
                Self::pad(out, indent);
                if b.is_empty() && a.len() == 1 && matches!(a[0], Stmt::Break) {
                    writeln!(out, "if ({}) {{ break; }}", c).ok();
                    return;
                }
                writeln!(out, "{}if ({}) {{", branch, c).ok();
                self.stmts(f, a, indent + 1, out);
                if !b.is_empty() {
                    Self::pad(out, indent);
                    out.push_str("} else {\n");
                    self.stmts(f, b, indent + 1, out);
                }
                Self::pad(out, indent);
                out.push_str("}\n");
            }
            Stmt::For(var, start, end, body) => {
                let v = self.local_name(f, *var);
                let s = self.expr(f, *start);
                let e = self.expr(f, *end);
                Self::pad(out, indent);
                if self.hlsl() && !matches!(f.exprs[*end as usize].kind, ExprKind::Lit(_)) {
                    // A runtime bound: FXC would try to unroll a loop with a
                    // gradient in it, and fail.
                    out.push_str("[loop] ");
                }
                if self.hlsl() || self.metal() {
                    let t = self.ty_name(f.locals[*var as usize].ty);
                    writeln!(out, "for ({3} {0} = {1}; {0} < {2}; {0}++) {{", v, s, e, t).ok();
                } else if glsl {
                    writeln!(out, "for (uint {0} = {1}; {0} < {2}; {0}++) {{", v, s, e).ok();
                } else {
                    let t = self.ty_name(f.locals[*var as usize].ty);
                    writeln!(out, "for (var {0}: {3} = {1}; {0} < {2}; {0}++) {{", v, s, e, t).ok();
                }
                self.stmts(f, body, indent + 1, out);
                Self::pad(out, indent);
                out.push_str("}\n");
            }
            Stmt::Loop(body) => {
                Self::pad(out, indent);
                if self.hlsl() {
                    if let Some(count) = self.compute.and_then(|_| bounded_induction_loop(f, body)) {
                        // FXC fails convergence analysis for a varying rolled
                        // helper loop before a barrier. This is a proven upper
                        // bound, not an iteration limit: no work is truncated.
                        writeln!(out, "[unroll({count})] while (true) {{").ok();
                    } else {
                        out.push_str("[loop] while (true) {\n");
                    }
                } else if glsl {
                    out.push_str("while (true) {\n");
                } else {
                    out.push_str("loop {\n");
                }
                self.stmts(f, body, indent + 1, out);
                Self::pad(out, indent);
                out.push_str("}\n");
            }
            Stmt::Break => {
                Self::pad(out, indent);
                out.push_str("break;\n");
            }
            Stmt::Continue => {
                Self::pad(out, indent);
                out.push_str("continue;\n");
            }
            Stmt::Discard => {
                Self::pad(out, indent);
                out.push_str(if self.metal() { "discard_fragment();\n" } else { "discard;\n" });
                // WGSL needs uniform control flow for later implicit samples and derivatives.
                if self.dialect == Dialect::Wgsl {
                    return;
                }
                // A demoted lane still supplies its quad neighbours' derivatives.
                if *self.module_has_derivatives.get_or_insert_with(|| {
                    self.m.functions.iter().flat_map(|f| &f.exprs)
                        .any(|e| matches!(e.kind, ExprKind::Builtin(Builtin::Dpdx | Builtin::Dpdy, _)))
                }) {
                    return;
                }
                if f.entry.is_some() || f.ret == TY_VOID {
                    self.stmt(f, &Stmt::Return(NO_EXPR), indent, out);
                } else {
                    Self::pad(out, indent);
                    if self.hlsl() && matches!(self.m.get(f.ret), IrTy::Array(..)) {
                        // An HLSL array initializer list needs a declaration.
                        writeln!(out, "{{ {} = {}; return _mp_zero; }}", self.decl(f.ret, "_mp_zero"), self.hlsl_zero_init(f.ret)).ok();
                    } else {
                        let zero = match self.dialect {
                            Dialect::Metal => self.metal_construct(f.ret, &[]),
                            Dialect::Hlsl => self.hlsl_zero_init(f.ret),
                            Dialect::Glsl => self.glsl_zero(f.ret),
                            Dialect::Wgsl => unreachable!(),
                        };
                        writeln!(out, "return {};", zero).ok();
                    }
                }
            }
            Stmt::Return(e) => {
                Self::pad(out, indent);
                if !self.glsl() && f.entry.as_ref().map(|en| !en.outputs.is_empty()).unwrap_or(false) {
                    out.push_str("return out_data;\n");
                } else if *e == NO_EXPR || f.entry.is_some() {
                    out.push_str("return;\n");
                } else {
                    let v = self.expr(f, *e);
                    writeln!(out, "return {};", v).ok();
                }
            }
        }
    }

    /// WGSL: whether a place is (in) a function variable, which an inout argument may point
    /// to as is: `ptr<function, T>` takes no private, uniform or storage memory, a `let` or a
    /// by-value parameter, and no vector lane.
    fn wgsl_function_place(&self, f: &IrFunction, e: ExprId) -> bool {
        match f.exprs[e as usize].kind {
            ExprKind::Local(l) => {
                let local = &f.locals[l as usize];
                local.mutable || matches!(self.m.get(local.ty), IrTy::Vec(..) | IrTy::Mat(..) | IrTy::Struct(_) | IrTy::Array(..))
            }
            ExprKind::Deref(p) => matches!(f.exprs[p as usize].kind, ExprKind::Param(i) if f.params[i as usize].inout),
            ExprKind::Field(b, _) => self.wgsl_function_place(f, b),
            ExprKind::Index(b, _) => !self.is_vec(f.exprs[b as usize].ty) && self.wgsl_function_place(f, b),
            _ => false,
        }
    }

    /// WGSL: whether an inout argument's place takes its value back (not a read-only binding).
    fn wgsl_writable_place(&self, f: &IrFunction, e: ExprId) -> bool {
        match f.exprs[e as usize].kind {
            ExprKind::Field(b, _) | ExprKind::Index(b, _) | ExprKind::Swizzle(b, _, _) => self.wgsl_writable_place(f, b),
            ExprKind::Global(g) => !matches!(
                self.m.globals[g as usize].kind,
                IrGlobalKind::Io(IrIo::UniformBuffer | IrIo::Texture(_) | IrIo::Storage(false))
                    | IrGlobalKind::DynUniformBlock
                    | IrGlobalKind::ScopeUniformBlock
                    | IrGlobalKind::Sampler(_)
                    | IrGlobalKind::XrDepth
                    | IrGlobalKind::InstanceBuffer
            ),
            ExprKind::Local(_) | ExprKind::Deref(_) => self.wgsl_function_place(f, e),
            _ => false,
        }
    }

    /// WGSL: the inout arguments (`AddrOf` expressions) under `roots` that point at no
    /// function variable.
    fn wgsl_inout_copies(&self, f: &IrFunction, roots: &[ExprId]) -> Vec<ExprId> {
        let mut stack = roots.to_vec();
        let mut copies = Vec::new();
        while let Some(e) = stack.pop() {
            if e == NO_EXPR {
                continue;
            }
            let kind = &f.exprs[e as usize].kind;
            if let ExprKind::Call(fi, args) = kind {
                let callee = &self.m.functions[*fi as usize];
                for (k, a) in args.iter().enumerate() {
                    let ExprKind::AddrOf(p) = f.exprs[*a as usize].kind else { continue };
                    if callee.params.get(k).is_some_and(|p| p.inout) && !self.wgsl_function_place(f, p) && !copies.contains(a) {
                        copies.push(*a);
                    }
                }
            }
            expr_children(kind, &mut stack);
        }
        copies
    }

    /// WGSL: a statement whose call passes an inout argument pointing at no function variable
    /// (a private global, a vector lane): the argument goes through a function variable,
    /// `var _mp_inout_N = place;` before and `place = _mp_inout_N;` after, as GLSL, HLSL and
    /// Metal copy an inout argument in and out. False when the statement needs no copy.
    fn wgsl_inout_stmt(&mut self, f: &IrFunction, s: &Stmt, indent: usize, out: &mut String) -> bool {
        if !self.wgsl_inout.is_empty() {
            return false;
        }
        let roots = match s {
            Stmt::Local(_, e) | Stmt::Expr(e) | Stmt::Return(e) => vec![*e],
            Stmt::Assign(a, b) | Stmt::CompoundAssign(a, _, b) => vec![*a, *b],
            Stmt::If(c, _, _) => vec![*c],
            _ => return false,
        };
        let copies = self.wgsl_inout_copies(f, &roots);
        if copies.is_empty() {
            return false;
        }
        for a in copies {
            let ExprKind::AddrOf(p) = f.exprs[a as usize].kind else { continue };
            let name = format!("_mp_inout_{}", self.wgsl_inout_seq);
            self.wgsl_inout_seq += 1;
            let ty = self.ty_name(f.exprs[p as usize].ty);
            let v = self.expr(f, p);
            Self::pad(out, indent);
            writeln!(out, "var {}: {} = {};", name, ty, v).ok();
            self.wgsl_inout.push((a, name));
        }
        match s {
            Stmt::Return(e) if *e != NO_EXPR && f.entry.is_none() => {
                let name = format!("_mp_inout_{}", self.wgsl_inout_seq);
                self.wgsl_inout_seq += 1;
                let v = self.expr(f, *e);
                Self::pad(out, indent);
                writeln!(out, "let {}: {} = {};", name, self.ty_name(f.ret), v).ok();
                self.wgsl_inout_copy_back(f, indent, out);
                Self::pad(out, indent);
                writeln!(out, "return {};", name).ok();
            }
            Stmt::If(c, a, b) => {
                let name = format!("_mp_inout_{}", self.wgsl_inout_seq);
                self.wgsl_inout_seq += 1;
                let v = self.expr(f, *c);
                Self::pad(out, indent);
                writeln!(out, "let {}: bool = {};", name, v).ok();
                self.wgsl_inout_copy_back(f, indent, out);
                Self::pad(out, indent);
                writeln!(out, "if ({}) {{", name).ok();
                self.stmts(f, a, indent + 1, out);
                if !b.is_empty() {
                    Self::pad(out, indent);
                    out.push_str("} else {\n");
                    self.stmts(f, b, indent + 1, out);
                }
                Self::pad(out, indent);
                out.push_str("}\n");
            }
            _ => {
                // Printed with the copies in place of the arguments (`wgsl_inout_stmt` is not
                // re-entered while they are set).
                self.stmt(f, s, indent, out);
                self.wgsl_inout_copy_back(f, indent, out);
            }
        }
        true
    }

    /// WGSL: each inout copy's value back into its place, and the copies cleared.
    fn wgsl_inout_copy_back(&mut self, f: &IrFunction, indent: usize, out: &mut String) {
        let copies = std::mem::take(&mut self.wgsl_inout);
        for (a, name) in copies {
            let ExprKind::AddrOf(p) = f.exprs[a as usize].kind else { continue };
            if !self.wgsl_writable_place(f, p) {
                continue;
            }
            Self::pad(out, indent);
            match f.exprs[p as usize].kind {
                ExprKind::Swizzle(base, lanes, n) if n > 1 => {
                    let b = self.expr(f, base);
                    let lanes: Vec<_> = (0..n as usize)
                        .map(|k| format!("{}.{} = {}.{};", b, ['x', 'y', 'z', 'w'][lanes[k] as usize & 3], name, ['x', 'y', 'z', 'w'][k]))
                        .collect();
                    writeln!(out, "{}", lanes.join(" ")).ok();
                }
                _ => {
                    let place = self.expr(f, p);
                    writeln!(out, "{} = {};", place, name).ok();
                }
            }
        }
    }

    /// Byte location within an HLSL raw buffer, including vector lanes.
    fn raw_buffer_place(&mut self, f: &IrFunction, e: ExprId) -> Option<(GlobalId, String)> {
        self.memory_place(f, e, false)
    }

    fn memory_place(&mut self, f: &IrFunction, e: ExprId, workgroup: bool) -> Option<(GlobalId, String)> {
        match f.exprs[e as usize].kind {
            ExprKind::Index(base, index) => {
                if let ExprKind::Global(g) = f.exprs[base as usize].kind {
                    let kind = self.m.globals[g as usize].kind;
                    if matches!(kind, IrGlobalKind::Io(IrIo::Storage(_))) || (workgroup && kind == IrGlobalKind::Io(IrIo::Workgroup)) {
                        let ty = f.exprs[e as usize].ty;
                        let (size, align) = ir_layout(self.m, ty);
                        let stride = round_up(size, align);
                        let index = self.expr(f, index);
                        let offset = if self.metal() { format!("ulong({index}) * {stride}ul") }
                            else { format!("({index}) * {stride}u") };
                        return Some((g, offset));
                    }
                }
                let (g, off) = self.memory_place(f, base, workgroup)?;
                let size = self.m.scalar_of(f.exprs[e as usize].ty)?.width();
                Some((g, format!("({off}) + ({}) * {size}u", self.expr(f, index))))
            }
            ExprKind::Field(base, idx) => {
                let (g, off) = self.memory_place(f, base, workgroup)?;
                let IrTy::Struct(si) = *self.m.get(f.exprs[base as usize].ty) else { return None };
                let field_off = ir_struct_offsets(self.m, si)[idx as usize];
                Some((g, format!("({off}) + {field_off}u")))
            }
            ExprKind::Swizzle(base, lanes, 1) => {
                let (g, off) = self.memory_place(f, base, workgroup)?;
                let size = self.m.scalar_of(f.exprs[e as usize].ty)?.width();
                Some((g, format!("({off}) + {}u", lanes[0] as u32 * size)))
            }
            _ => None,
        }
    }

    fn raw_buffer_load(&self, g: GlobalId, offset: &str, ty: TyId) -> String {
        let name = self.plain_global_name(g);
        let scalar = self.m.scalar_of(ty).unwrap();
        let lanes = self.m.lanes(ty).max(1);
        if scalar == IrScalar::F16 {
            let parts: Vec<_> = (0..lanes).map(|lane| format!("_mp_load_half_{name}(({offset}) + {}u)", lane * 2)).collect();
            return if lanes == 1 { parts[0].clone() } else { format!("{}({})", self.ty_name(ty), parts.join(", ")) };
        }
        let suffix = if lanes == 1 { String::new() } else { lanes.to_string() };
        let load = format!("{name}.Load{suffix}({offset})");
        return match scalar { IrScalar::F32 => format!("asfloat({load})"), IrScalar::I32 => format!("asint({load})"), _ => load };
    }

    fn vector_lane_store(&mut self, f: &IrFunction, p: ExprId, op: Option<BinOp>, v: ExprId, indent: usize, out: &mut String) -> bool {
        let ExprKind::Index(base, index) = f.exprs[p as usize].kind else { return false };
        let IrTy::Vec(lanes, _) = self.m.get(f.exprs[base as usize].ty) else { return false };
        if !matches!(f.exprs[base as usize].kind, ExprKind::Local(_) | ExprKind::Param(_)) || matches!(f.exprs[index as usize].kind, ExprKind::Lit(_)) {
            return false;
        }
        // DXBC has no dynamically indexed vector destination. Leaving this
        // to FXC can force unrolling an enclosing runtime-bounded loop.
        let base = self.expr(f, base);
        let index = self.expr(f, index);
        let mut value = self.expr(f, v);
        if let Some(op) = op { value = format!("({base}[_lane] {} {value})", op.text()); }
        Self::pad(out, indent);
        let ty = f.exprs[p as usize].ty;
        let precise = if self.m.precise && self.m.scalar_of(ty).is_some_and(|s| s.is_float()) { "precise " } else { "" };
        writeln!(out, "{{ uint _lane = {index}; {precise}{} _value = {value};", self.ty_name(ty)).ok();
        for lane in 0..*lanes {
            let component = ['x', 'y', 'z', 'w'][lane as usize];
            writeln!(out, "if (_lane == {lane}u) {base}.{component} = _value;").ok();
        }
        Self::pad(out, indent);
        out.push_str("}\n");
        true
    }

    fn raw_buffer_store(&mut self, f: &IrFunction, p: ExprId, op: Option<BinOp>, v: ExprId, indent: usize, out: &mut String) -> bool {
        if let ExprKind::Swizzle(base, components, count) = f.exprs[p as usize].kind {
            if count > 1 {
                if let Some((g, offset)) = self.raw_buffer_place(f, base) {
                    let ty = f.exprs[p as usize].ty;
                    let scalar = self.m.scalar_of(ty).unwrap();
                    let name = self.plain_global_name(g);
                    let mut value = self.expr(f, v);
                    if let Some(op) = op {
                        let suffix: String = components[..count as usize].iter().map(|c| ['x', 'y', 'z', 'w'][*c as usize]).collect();
                        let old = self.raw_buffer_load(g, "_off", f.exprs[base as usize].ty);
                        value = format!("(({old}).{suffix} {} {value})", op.text());
                    }
                    Self::pad(out, indent);
                    let precise = if self.m.precise && scalar.is_float() { "precise " } else { "" };
                    writeln!(out, "{{ uint _off = {offset}; {precise}{} _value = {value};", self.ty_name(ty)).ok();
                    for (i, component) in components[..count as usize].iter().enumerate() {
                        let off = *component as u32 * scalar.width();
                        if scalar == IrScalar::F16 {
                            writeln!(out, "_mp_store_half_{name}(_off + {off}u, _value[{i}]);").ok();
                        } else {
                            writeln!(out, "{name}.Store(_off + {off}u, asuint(_value[{i}]));").ok();
                        }
                    }
                    Self::pad(out, indent);
                    out.push_str("}\n");
                    return true;
                }
            }
        }
        let Some((g, offset)) = self.raw_buffer_place(f, p) else { return false };
        let ty = f.exprs[p as usize].ty;
        let scalar = self.m.scalar_of(ty).unwrap();
        let lanes = self.m.lanes(ty).max(1);
        let name = self.plain_global_name(g);
        let mut value = self.expr(f, v);
        if let Some(op) = op { value = format!("({} {} {value})", self.raw_buffer_load(g, "_off", ty), op.text()); }
        // Evaluate the address and value once (including compound assignments).
        Self::pad(out, indent);
        let precise = if self.m.precise && scalar.is_float() { "precise " } else { "" };
        writeln!(out, "{{ uint _off = {offset}; {precise}{} _value = {value};", self.ty_name(ty)).ok();
        if scalar == IrScalar::F16 {
            for lane in 0..lanes {
                let val = if lanes == 1 { "_value".into() } else { format!("_value[{lane}]") };
                writeln!(out, "_mp_store_half_{name}(_off + {}u, {val});", lane * 2).ok();
            }
        } else {
            let suffix = if lanes == 1 { String::new() } else { lanes.to_string() };
            let val = if scalar == IrScalar::U32 { "_value" } else { "asuint(_value)" };
            writeln!(out, "{name}.Store{suffix}(_off, {val});").ok();
        }
        Self::pad(out, indent);
        out.push_str("}\n");
        true
    }

    fn compute_builtin(&mut self, f: &IrFunction, op: Builtin, args: &[ExprId], ty: TyId) -> Option<String> {
        let metal = self.metal();
        if op == Builtin::ArrayLength {
            let g = self.m.array_length_global(f, args)?;
            let word = self.compute?.array_length_offset(g)? / 4;
            return Some(if metal { format!("_mp.kp[{word}]") } else { format!("kp[{}][{}]", word / 4, word % 4) });
        }
        if matches!(op, Builtin::StorageTextureWrite | Builtin::StorageTextureRead) {
            let tex = self.expr(f, args[0]);
            let coord = self.expr(f, args[1]);
            let coord = if metal {
                match self.m.get(f.ty_of(args[0])) {
                    IrTy::Texture(TextureType::Texture2dArray) => format!("{coord}.xy, {coord}.z"),
                    IrTy::Texture(TextureType::Texture3d) => format!("uint3({coord})"),
                    _ => format!("uint2({coord})"),
                }
            } else { coord };
            if op == Builtin::StorageTextureRead {
                return Some(if metal { format!("{tex}.read({coord})") } else { format!("{tex}[{coord}]") });
            }
            let mut value = self.expr(f, args[2]);
            if metal {
                let t = f.exprs[args[2] as usize].ty;
                if self.m.lanes(t) <= 1 {
                    value = format!("{}4({value}, 0, 0, 0)", if t == TY_U32 { "uint" } else { "float" });
                }
                return Some(format!("{tex}.write({value}, {coord})"));
            }
            return Some(format!("{tex}[{coord}] = {value}"));
        }
        let field = match op {
            Builtin::GlobalId => Some("global_id"), Builtin::LocalId => Some("local_id"),
            Builtin::GroupId => Some("group_id"), Builtin::GroupCount => Some("group_count"),
            Builtin::LocalIndex => Some("local_index"), Builtin::SubgroupSize => Some("subgroup_size"),
            Builtin::SubgroupLane => Some("subgroup_lane"), Builtin::SubgroupId => Some("subgroup_id"),
            _ => None,
        };
        if let Some(field) = field {
            if !metal && op == Builtin::GroupCount {
                let offset = self.compute.unwrap().group_count_offset.unwrap() / 16;
                return Some(format!("kp[{offset}].xyz"));
            }
            return Some(format!("{}_{field}", if metal { "_mp." } else { "_mp" }));
        }
        if op == Builtin::Barrier {
            return Some(if metal { "threadgroup_barrier(mem_flags::mem_device | mem_flags::mem_threadgroup)" }
                else { "AllMemoryBarrierWithGroupSync()" }.into());
        }
        if op == Builtin::WorkgroupBarrier {
            return Some(if metal { "threadgroup_barrier(mem_flags::mem_threadgroup)" }
                else { "GroupMemoryBarrierWithGroupSync()" }.into());
        }
        if matches!(
            op,
            Builtin::AtomicAdd | Builtin::AtomicSub | Builtin::AtomicMin | Builtin::AtomicMax
            | Builtin::AtomicAnd | Builtin::AtomicOr | Builtin::AtomicXor
            | Builtin::AtomicLoad | Builtin::AtomicStore | Builtin::AtomicCas | Builtin::AtomicExch
        ) {
            let (g, off) = self.memory_place(f, args[0], true).expect("atomic memory place");
            let elem_ty = if op == Builtin::AtomicStore { f.ty_of(args[1]) } else { ty };
            if metal {
                let workgroup = self.m.globals[g as usize].kind == IrGlobalKind::Io(IrIo::Workgroup);
                let space = if workgroup { "threadgroup" } else { "device" };
                let buffer = self.global_name(g);
                if op == Builtin::AtomicAdd && elem_ty == TY_F32 && workgroup {
                    let value = self.expr(f, args[1]);
                    let ptr = format!("(reinterpret_cast<threadgroup atomic_uint*>({buffer}) + (({off}) / 4u))");
                    return Some(format!("_mp_atomic_add_f32_tg({ptr}, {value})"));
                }
                let scalar = self.ty_name(elem_ty);
                let ptr = format!("(reinterpret_cast<{space} atomic_{scalar}*>({buffer}) + (({off}) / 4u))");
                return Some(match op {
                    Builtin::AtomicLoad => format!("atomic_load_explicit({ptr}, memory_order_relaxed)"),
                    Builtin::AtomicStore => format!("atomic_store_explicit({ptr}, {}, memory_order_relaxed)", self.expr(f, args[1])),
                    Builtin::AtomicCas => format!("_mp_atomic_cas({ptr}, {}, {})", self.expr(f, args[1]), self.expr(f, args[2])),
                    Builtin::AtomicExch => format!("atomic_exchange_explicit({ptr}, {}, memory_order_relaxed)", self.expr(f, args[1])),
                    Builtin::AtomicAdd => format!("atomic_fetch_add_explicit({ptr}, {}, memory_order_relaxed)", self.expr(f, args[1])),
                    Builtin::AtomicSub => format!("atomic_fetch_sub_explicit({ptr}, {}, memory_order_relaxed)", self.expr(f, args[1])),
                    Builtin::AtomicMin => format!("atomic_fetch_min_explicit({ptr}, {}, memory_order_relaxed)", self.expr(f, args[1])),
                    Builtin::AtomicMax => format!("atomic_fetch_max_explicit({ptr}, {}, memory_order_relaxed)", self.expr(f, args[1])),
                    Builtin::AtomicAnd => format!("atomic_fetch_and_explicit({ptr}, {}, memory_order_relaxed)", self.expr(f, args[1])),
                    Builtin::AtomicOr => format!("atomic_fetch_or_explicit({ptr}, {}, memory_order_relaxed)", self.expr(f, args[1])),
                    Builtin::AtomicXor => format!("atomic_fetch_xor_explicit({ptr}, {}, memory_order_relaxed)", self.expr(f, args[1])),
                    _ => unreachable!(),
                });
            }
            let gname = self.plain_global_name(g);
            return Some(match op {
                Builtin::AtomicLoad => format!("_mp_atomic_load_{gname}({off})"),
                Builtin::AtomicStore => format!("_mp_atomic_store_{gname}({off}, {})", self.expr(f, args[1])),
                Builtin::AtomicCas => format!("_mp_atomic_cas_{gname}({off}, {}, {})", self.expr(f, args[1]), self.expr(f, args[2])),
                Builtin::AtomicExch => format!("_mp_atomic_exch_{gname}({off}, {})", self.expr(f, args[1])),
                Builtin::AtomicAdd => format!("_mp_atomic_{gname}({off}, {})", self.expr(f, args[1])),
                Builtin::AtomicSub => format!("_mp_atomic_sub_{gname}({off}, {})", self.expr(f, args[1])),
                Builtin::AtomicMin => format!("_mp_atomic_min_{gname}({off}, {})", self.expr(f, args[1])),
                Builtin::AtomicMax => format!("_mp_atomic_max_{gname}({off}, {})", self.expr(f, args[1])),
                Builtin::AtomicAnd => format!("_mp_atomic_and_{gname}({off}, {})", self.expr(f, args[1])),
                Builtin::AtomicOr => format!("_mp_atomic_or_{gname}({off}, {})", self.expr(f, args[1])),
                Builtin::AtomicXor => format!("_mp_atomic_xor_{gname}({off}, {})", self.expr(f, args[1])),
                _ => unreachable!(),
            });
        }
        let name = match op {
            Builtin::SubgroupAdd | Builtin::SubgroupMin | Builtin::SubgroupMax => {
                let fun = match op { Builtin::SubgroupMin => "min", Builtin::SubgroupMax => "max", _ => "sum" };
                let x = self.expr(f, args[0]);
                return Some(match ty {
                    TY_BF16 => format!("bfloat(simd_{fun}(float({x})))"),
                    TY_BOOL => format!("bool(simd_{fun}(uint({x})))"),
                    TY_U64 | TY_I64 => format!("_mp_wide_{fun}({x})"),
                    _ => format!("simd_{fun}({x})"),
                });
            }
            Builtin::SubgroupShuffle | Builtin::SubgroupShuffleXor | Builtin::SubgroupShuffleDown | Builtin::SubgroupShuffleUp | Builtin::SubgroupFirst => {
                let fun = match op { Builtin::SubgroupShuffleXor => "simd_shuffle_xor", Builtin::SubgroupShuffleDown => "simd_shuffle_down",
                    Builtin::SubgroupShuffleUp => "simd_shuffle_up", Builtin::SubgroupFirst => "simd_broadcast_first", _ => "simd_shuffle" };
                let x = self.expr(f, args[0]);
                let selector = if args.len() == 1 { String::new() } else { format!(", ushort({})", self.expr(f, args[1])) };
                return Some(match ty {
                    TY_U64 | TY_I64 => format!("as_type<{}>({fun}(as_type<uint2>({x}){selector}))", self.ty_name(ty)),
                    TY_BF16 => format!("as_type<bfloat>({fun}(as_type<ushort>({x}){selector}))"),
                    TY_BOOL => format!("bool({fun}(uint({x}){selector}))"),
                    _ => format!("{fun}({x}{selector})"),
                });
            }
            Builtin::SubgroupAny => "simd_any", Builtin::SubgroupAll => "simd_all",
            Builtin::SubgroupBallot => return Some(format!("uint(static_cast<uint64_t>(simd_ballot({})))", self.expr(f, args[0]))),
            Builtin::SubgroupBarrier => return Some("simdgroup_barrier(mem_flags::mem_threadgroup)".into()),
            Builtin::ExtractBits => "_mp_extract_bits", Builtin::Dot4U8 => "_mp_dot4_u8",
            Builtin::PackHalf2 => "_mp_pack_half2", Builtin::Dot4I8 => "_mp_dot4_i8", Builtin::Dot4U8I8 => "_mp_dot4_u8_i8",
            Builtin::Erf => "_mp_erf",
            Builtin::IsNan | Builtin::IsInf => {
                let cmp = if op == Builtin::IsNan { ">" } else { "==" };
                return Some(format!("((as_type<uint>(float({})) & 0x7fffffffu) {cmp} 0x7f800000u)", self.expr(f, args[0])));
            }
            Builtin::PopCount => "popcount", Builtin::Clz => "clz", Builtin::BitReverse => "reverse_bits",
            Builtin::BytePerm => "_mp_byte_perm", Builtin::MulHi => "mulhi",
            Builtin::F32ToBf16Rn | Builtin::F32ToBf16Trunc => {
                return Some(format!("as_type<bfloat>(_mp_bf16_bits({}, {}))", self.expr(f, args[0]), op == Builtin::F32ToBf16Rn));
            }
            Builtin::PackBf16x2 => "_mp_pack_bf16", Builtin::UnpackBf16x2 => "_mp_unpack_bf16",
            Builtin::PackF8E4M3x2 => "_mp_pack_fp8", Builtin::UnpackF8E4M3x2 => "_mp_unpack_fp8",
            Builtin::PackF4E2M1x2 => "_mp_pack_fp4", Builtin::UnpackF4E2M1x2 => "_mp_unpack_fp4",
            Builtin::AsyncCopy16 | Builtin::AsyncCopy8 => {
                let (d, di) = self.memory_place(f, args[0], true).expect("workgroup copy destination");
                let (s, si) = self.memory_place(f, args[1], false).expect("storage copy source");
                let len = if op == Builtin::AsyncCopy16 { 16 } else { 8 };
                return Some(format!("_mp_async_copy<{len}>(reinterpret_cast<threadgroup uchar*>({}), {di}, reinterpret_cast<const device uchar*>({}), {si}, {})",
                    self.global_name(d), self.global_name(s), self.expr(f, args[2])));
            }
            Builtin::AsyncCommit | Builtin::AsyncWait | Builtin::AsyncWaitAll => return Some("((void)0)".into()),
            _ => return None,
        };
        Some(self.call_text(f, name, args))
    }

    /// A function's text (not an entry point).
    pub fn function(&mut self, fi: FuncId, out: &mut String) {
        let m = self.m;
        let f = &m.functions[fi as usize];
        let mut params = Vec::new();
        for (k, p) in f.params.iter().enumerate() {
            let n = self.param_name(f, k as u32);
            match self.dialect {
                Dialect::Wgsl => {
                    if p.inout {
                        params.push(format!("{}: ptr<function, {}>", n, self.ty_name(p.ty)));
                    } else {
                        params.push(format!("{}: {}", n, self.ty_name(p.ty)));
                    }
                }
                Dialect::Glsl | Dialect::Hlsl => {
                    let d = self.decl(p.ty, &n);
                    if p.inout {
                        params.push(format!("inout {}", d));
                    } else {
                        params.push(d);
                    }
                }
                Dialect::Metal => {
                    if p.inout {
                        params.push(format!("thread {}& {}", self.ty_name(p.ty), n));
                    } else {
                        params.push(self.decl(p.ty, &n));
                    }
                }
            }
        }
        if self.metal() {
            params.insert(0, "thread Mp &_mp".to_string());
        }
        match self.dialect {
            Dialect::Wgsl => {
                let ret = if f.ret == TY_VOID { String::new() } else { format!(" -> {}", self.ty_name(f.ret)) };
                writeln!(out, "fn {}({}){} {{", self.func_name(fi), params.join(", "), ret).ok();
            }
            Dialect::Glsl | Dialect::Hlsl | Dialect::Metal => {
                writeln!(out, "{} {}({}) {{", self.ty_name(f.ret), f.name.replace('$', "_mp_generic_"), params.join(", ")).ok();
            }
        }
        self.stmts(f, &f.body, 1, out);
        out.push_str("}\n\n");
    }
}

fn bounded_induction_loop(f: &IrFunction, body: &[Stmt]) -> Option<u32> {
    let Stmt::If(test, yes, no) = body.first()? else { return None };
    if !no.is_empty() || !matches!(yes.as_slice(), [Stmt::Break]) { return None; }
    let ExprKind::Unary(UnOp::Not, cond) = f.exprs[*test as usize].kind else { return None };
    let ExprKind::Binary(BinOp::Lt, left, right) = f.exprs[cond as usize].kind else { return None };
    let ExprKind::Local(var) = f.exprs[left as usize].kind else { return None };
    if f.locals[var as usize].ty != TY_U32 { return None; }
    let ExprKind::Lit(IrLit::U32(bound)) = f.exprs[right as usize].kind else { return None };
    let Stmt::CompoundAssign(place, BinOp::Add, step) = body.last()? else { return None };
    if !matches!(f.exprs[*place as usize].kind, ExprKind::Local(l) if l == var) { return None; }
    let ExprKind::Lit(IrLit::U32(step)) = f.exprs[*step as usize].kind else { return None };
    if step == 0 || bound == 0 || bound.checked_add(step - 1).is_none() { return None; }
    fn modifies(f: &IrFunction, stmts: &[Stmt], var: LocalId) -> bool {
        stmts.iter().any(|s| match s {
            Stmt::Assign(p, _) | Stmt::CompoundAssign(p, _, _) => matches!(f.exprs[*p as usize].kind, ExprKind::Local(l) if l == var),
            Stmt::Local(l, _) | Stmt::For(l, _, _, _) if *l == var => true,
            Stmt::For(_, _, _, body) | Stmt::Loop(body) => modifies(f, body, var),
            Stmt::If(_, a, b) => modifies(f, a, var) || modifies(f, b, var),
            Stmt::Continue => true,
            _ => false,
        })
    }
    if modifies(f, &body[..body.len() - 1], var) || f.exprs.iter().any(|e|
        matches!(e.kind, ExprKind::AddrOf(p) if matches!(f.exprs[p as usize].kind, ExprKind::Local(l) if l == var))) {
        return None;
    }
    Some((bound + step - 1) / step)
}

pub fn pass_matrix_name(which: PassMatrix) -> &'static str {
    match which {
        PassMatrix::CameraProjection => "camera_projection",
        PassMatrix::CameraView => "camera_view",
        PassMatrix::DepthProjection => "depth_projection",
        PassMatrix::DepthView => "depth_view",
        PassMatrix::CameraInv => "camera_inv",
    }
}

pub fn hlsl_texture_type(tt: TextureType) -> &'static str {
    match tt {
        TextureType::Texture1d => "Texture1D",
        TextureType::Texture1dArray => "Texture1DArray",
        TextureType::Texture2d => "Texture2D",
        TextureType::Texture2dArray => "Texture2DArray",
        TextureType::Texture3d | TextureType::Texture3dArray => "Texture3D",
        TextureType::TextureCube => "TextureCube",
        TextureType::TextureCubeArray => "TextureCubeArray",
        TextureType::TextureDepth => "Texture2D<float>",
        TextureType::TextureDepthArray => "Texture2DArray",
        TextureType::TextureVideo => "Texture2D",
    }
}

/// HLSL's reserved words a user-given struct or field name may hit.
pub const HLSL_RESERVED: &[&str] = &[
    "AppendStructuredBuffer", "Buffer", "ByteAddressBuffer", "ConsumeStructuredBuffer", "InputPatch", "OutputPatch", "RWBuffer",
    "RWByteAddressBuffer", "RWStructuredBuffer", "RWTexture1D", "RWTexture2D", "RWTexture3D", "SamplerComparisonState", "SamplerState",
    "StructuredBuffer", "Texture1D", "Texture2D", "Texture3D", "TextureCube", "asm", "asm_fragment", "auto", "bool", "break", "case", "catch",
    "cbuffer", "centroid", "char", "class", "column_major", "compile", "compile_fragment", "const", "const_cast", "continue", "default",
    "delete", "discard", "do", "double", "dword", "dynamic_cast", "else", "enum", "explicit", "export", "extern", "false", "float", "for",
    "friend", "fxgroup", "goto", "groupshared", "half", "if", "in", "inline", "inout", "int", "interface", "line", "lineadj", "linear",
    "long", "matrix", "min10float", "min12int", "min16float", "min16int", "min16uint", "mutable", "namespace", "new", "nointerpolation",
    "noperspective", "operator", "out", "packoffset", "pass", "pixelfragment", "point", "precise", "private", "protected", "public",
    "register", "reinterpret_cast", "return", "row_major", "sample", "sampler", "shared", "short", "signed", "sizeof", "snorm", "stateblock",
    "static", "static_cast", "string", "struct", "switch", "tbuffer", "technique", "template", "texture", "this", "throw", "triangle",
    "triangleadj", "true", "try", "typedef", "typename", "uint", "uniform", "union", "unorm", "unsigned", "using", "vector", "vertexfragment",
    "virtual", "void", "volatile", "while",
];

/// WGSL's keywords and reserved words (spec 15.2 and 15.3), in byte order: a user-given
/// name that is one prints as `mp_<name>`.
pub const WGSL_RESERVED: &[&str] = &[
    "NULL", "Self", "abstract", "active", "alias", "alignas", "alignof", "as", "asm", "asm_fragment", "async",
    "attribute", "auto", "await", "become", "break", "case", "cast", "catch", "class", "co_await",
    "co_return", "co_yield", "coherent", "column_major", "common", "compile", "compile_fragment", "concept",
    "const", "const_assert", "const_cast", "consteval", "constexpr", "constinit", "continue", "continuing",
    "crate", "debugger", "decltype", "default", "delete", "demote", "demote_to_helper", "diagnostic",
    "discard", "do", "dynamic_cast", "else", "enable", "enum", "explicit", "export", "extends", "extern",
    "external", "fallthrough", "false", "filter", "final", "finally", "fn", "for", "friend", "from",
    "fxgroup", "get", "goto", "groupshared", "highp", "if", "impl", "implements", "import", "inline",
    "instanceof", "interface", "layout", "let", "loop", "lowp", "macro", "macro_rules", "match", "mediump",
    "meta", "mod", "module", "move", "mut", "mutable", "namespace", "new", "nil", "noexcept", "noinline",
    "nointerpolation", "non_coherent", "noncoherent", "noperspective", "null", "nullptr", "of", "operator",
    "override", "package", "packoffset", "partition", "pass", "patch", "pixelfragment", "precise",
    "precision", "premerge", "priv", "protected", "pub", "public", "readonly", "ref", "regardless",
    "register", "reinterpret_cast", "require", "requires", "resource", "restrict", "return", "self", "set",
    "shared", "sizeof", "smooth", "snorm", "static", "static_assert", "static_cast", "std", "struct",
    "subroutine", "super", "switch", "target", "template", "this", "thread_local", "throw", "trait", "true",
    "try", "type", "typedef", "typeid", "typename", "typeof", "union", "unless", "unorm", "unsafe", "unsized",
    "use", "using", "var", "varying", "virtual", "volatile", "wgsl", "where", "while", "with", "writeonly",
    "yield",
];

/// The name of a word buffer global (the instance records, or Metal's
/// geometry).
pub fn word_buffer_name(name: LiveId) -> &'static str {
    if name == id!(_mp_geom) {
        "_mp_geom"
    } else {
        "_mp_inst"
    }
}

pub fn metal_texture_type(tt: TextureType) -> &'static str {
    match tt {
        TextureType::Texture1d => "texture1d<float>",
        TextureType::Texture1dArray => "texture1d_array<float>",
        TextureType::Texture2d | TextureType::TextureVideo => "texture2d<float>",
        TextureType::Texture2dArray => "texture2d_array<float>",
        TextureType::Texture3d | TextureType::Texture3dArray => "texture3d<float>",
        TextureType::TextureCube => "texturecube<float>",
        TextureType::TextureCubeArray => "texturecube_array<float>",
        TextureType::TextureDepth => "depth2d<float>",
        TextureType::TextureDepthArray => "depth2d_array<float>",
    }
}

/// MSL's (C++14's) reserved words a user-given struct or field name may hit.
pub const METAL_RESERVED: &[&str] = &[
    "alignas", "alignof", "and", "asm", "auto", "bool", "break", "case", "catch", "char", "class", "const", "constant", "constexpr",
    "const_cast", "continue", "decltype", "default", "delete", "device", "do", "double", "dynamic_cast", "else", "enum", "explicit",
    "export", "extern", "false", "float", "for", "fragment", "friend", "goto", "half", "if", "inline", "int", "kernel", "long", "mutable",
    "namespace", "new", "noexcept", "not", "nullptr", "operator", "or", "private", "protected", "public", "ray_data", "register",
    "reinterpret_cast", "return", "sampler", "short", "signed", "sizeof", "static", "static_assert", "static_cast", "struct", "switch",
    "template", "texture", "this", "thread", "threadgroup", "threadgroup_imageblock", "throw", "true", "try", "typedef", "typeid",
    "typename", "uint", "union", "unsigned", "using", "vertex", "virtual", "void", "volatile", "while", "xor", "metal", "uchar", "ushort",
];

pub fn wgsl_texture_type(tt: TextureType) -> &'static str {
    match tt {
        TextureType::Texture1d => "texture_2d<f32>",
        TextureType::Texture1dArray => "texture_2d_array<f32>",
        TextureType::Texture2d => "texture_2d<f32>",
        TextureType::Texture2dArray => "texture_2d_array<f32>",
        TextureType::Texture3d => "texture_3d<f32>",
        TextureType::Texture3dArray => "texture_3d<f32>",
        TextureType::TextureCube => "texture_cube<f32>",
        TextureType::TextureCubeArray => "texture_cube_array<f32>",
        TextureType::TextureDepth => "texture_depth_2d",
        TextureType::TextureDepthArray => "texture_depth_2d_array",
        TextureType::TextureVideo => "texture_2d<f32>",
    }
}

/// The functions `root` reaches, callees before callers (GLSL and HLSL need
/// a function declared before its first call).
pub fn callees_first(m: &IrModule, roots: &[FuncId]) -> Vec<FuncId> {
    let mut state = vec![0u8; m.functions.len()];
    let mut order = Vec::new();
    for r in roots {
        visit(m, *r, &mut state, &mut order);
    }
    order
}

fn visit(m: &IrModule, f: FuncId, state: &mut Vec<u8>, order: &mut Vec<FuncId>) {
    if state[f as usize] != 0 {
        return;
    }
    state[f as usize] = 1;
    let func = &m.functions[f as usize];
    let live = live_exprs(func);
    for (i, e) in func.exprs.iter().enumerate() {
        if !live[i] {
            continue;
        }
        if let ExprKind::Call(c, _) = &e.kind {
            visit(m, *c, state, order);
        }
    }
    state[f as usize] = 2;
    order.push(f);
}
