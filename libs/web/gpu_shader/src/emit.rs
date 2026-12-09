#![forbid(unsafe_code)]

//! Backend emitter translating safety-hardened `IrModule`s into target driver
//! artifacts (`MSL`, `SPIR-V`, `HLSL`, `GLSL ES 3.00`) through `makepad-shader`.

use std::fmt::Write;

use makepad_shader::shader_ir::*;
use makepad_shader::shader_ir_compute::{compute_target_layout, ComputeLayout, ComputeSampler, ComputeTarget};
use makepad_shader::shader_ir_compute_text::compute_text;
use makepad_shader::shader_ir_spirv::ir_to_spirv;
use makepad_shader::shader_ir_text::{
    callees_first, hlsl_texture_type, lid, metal_texture_type, Dialect, TextCx,
};
use makepad_web_types::GpuError;

use crate::{CompiledShaderBlob, ShaderTargetDialect};

/// Packed SPIR-V multi-stage header magic (`"MPVS"`). Single-stage shaders emit
/// raw SPIR-V starting with `0x0723_0203`; two-stage shaders pack `[MAGIC, v_len, f_len, ...v, ...f]`.
pub const SPIRV_PAIR_MAGIC: u32 = 0x5356_504d;
pub const SPIRV_MAGIC: u32 = 0x0723_0203;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompiledSpirvStages {
    pub vertex: Option<Vec<u32>>,
    pub fragment: Option<Vec<u32>>,
    pub compute: Option<Vec<u32>>,
}

pub fn emit_module(ir: &IrModule, target: ShaderTargetDialect) -> Result<CompiledShaderBlob, GpuError> {
    let compute_entry = ir.functions.iter().position(|f| {
        f.entry.as_ref().is_some_and(|e| e.stage == IrStage::Compute)
    });
    if let Some(ci) = compute_entry {
        return emit_compute(ir, ci as FuncId, target);
    }
    match target {
        ShaderTargetDialect::SpirV => {
            // The SPIR-V draw ABI binds storage buffers read-only (`draw_storage_layout`).
            if ir.globals.iter().any(|g| g.kind == IrGlobalKind::Io(IrIo::Storage(true))) {
                return Err(GpuError::Unsupported("fragment storage writes: the SPIR-V draw backend binds storage read-only".into()));
            }
            let stages = emit_spirv_stages(ir)?;
            match (stages.vertex, stages.fragment) {
                (Some(v), Some(f)) => {
                    let mut out = Vec::with_capacity(3 + v.len() + f.len());
                    out.push(SPIRV_PAIR_MAGIC);
                    out.push(v.len() as u32);
                    out.push(f.len() as u32);
                    out.extend_from_slice(&v);
                    out.extend_from_slice(&f);
                    Ok(CompiledShaderBlob::SpirV(out))
                }
                (Some(v), None) => Ok(CompiledShaderBlob::SpirV(v)),
                (None, Some(f)) => Ok(CompiledShaderBlob::SpirV(f)),
                (None, None) => Err(GpuError::ShaderCompile("IrModule has no entry point".into())),
            }
        }
        ShaderTargetDialect::Msl => Ok(CompiledShaderBlob::Text(emit_metal_render(ir)?)),
        ShaderTargetDialect::Hlsl => Ok(CompiledShaderBlob::Text(emit_hlsl_render(ir)?)),
        ShaderTargetDialect::GlslEs300 => {
            let (v, f) = emit_glsl_render(ir)?;
            Ok(CompiledShaderBlob::Text(format!("{v}\n// === FRAGMENT ===\n{f}")))
        }
    }
}

fn emit_compute(ir: &IrModule, entry: FuncId, target: ShaderTargetDialect) -> Result<CompiledShaderBlob, GpuError> {
    match target {
        ShaderTargetDialect::SpirV => {
            let words = ir_to_spirv(ir, entry, false).map_err(GpuError::ShaderCompile)?;
            validate_spirv_module(&words)?;
            Ok(CompiledShaderBlob::SpirV(words))
        }
        ShaderTargetDialect::Msl => {
            let layout = kernel_layout(ir, ComputeTarget::Msl)?;
            let src = compute_text(ir, entry, &layout).map_err(GpuError::ShaderCompile)?;
            Ok(CompiledShaderBlob::Text(src))
        }
        ShaderTargetDialect::Hlsl => {
            let layout = kernel_layout(ir, ComputeTarget::Hlsl)?;
            let src = compute_text(ir, entry, &layout).map_err(GpuError::ShaderCompile)?;
            Ok(CompiledShaderBlob::Text(src))
        }
        ShaderTargetDialect::GlslEs300 => Err(GpuError::Unsupported(
            "compute shaders are not supported on GLSL ES 3.00".into(),
        )),
    }
}

/// The sampler every kernel sampler slot gets: linear (which reads texel centres exactly as
/// nearest does), clamped to the edge (WebGPU's default address mode).
pub const KERNEL_SAMPLER: ComputeSampler = ComputeSampler { filter: 1, address: 1 };

/// The kernel layout of `ir` for `target`, with a sampler for each sampler slot the kernel
/// declares. A dispatch binds no samplers: Metal declares them `constexpr` in the kernel and
/// the other targets create them from the pipeline's sampler table.
pub fn kernel_layout(ir: &IrModule, target: ComputeTarget) -> Result<ComputeLayout, GpuError> {
    let mut layout = compute_target_layout(ir, target).map_err(GpuError::ShaderCompile)?;
    let slots = ir.globals.iter().filter_map(|g| match g.kind {
        IrGlobalKind::Sampler(slot) => Some(slot + 1),
        _ => None,
    });
    layout.samplers = vec![KERNEL_SAMPLER; slots.max().unwrap_or(0) as usize];
    Ok(layout)
}

/// Emit validated raw SPIR-V 1.3 modules for every entry point in `ir`.
pub fn emit_spirv_stages(ir: &IrModule) -> Result<CompiledSpirvStages, GpuError> {
    let mut out = CompiledSpirvStages::default();
    for (i, f) in ir.functions.iter().enumerate() {
        let Some(entry) = &f.entry else { continue };
        let words = ir_to_spirv(ir, i as FuncId, false).map_err(GpuError::ShaderCompile)?;
        validate_spirv_module(&words)?;
        match entry.stage {
            IrStage::Vertex => out.vertex = Some(words),
            IrStage::Fragment => out.fragment = Some(words),
            IrStage::Compute => out.compute = Some(words),
        }
    }
    Ok(out)
}

/// Unpack a `CompiledShaderBlob::SpirV` word stream into its stage module(s).
pub fn unpack_spirv_stages(words: &[u32]) -> Result<CompiledSpirvStages, GpuError> {
    if words.first() == Some(&SPIRV_PAIR_MAGIC) && words.len() >= 3 {
        let nv = words[1] as usize;
        let nf = words[2] as usize;
        if words.len() != 3 + nv + nf {
            return Err(GpuError::ShaderCompile("truncated packed SPIR-V pair".into()));
        }
        let v = words[3..3 + nv].to_vec();
        let f = words[3 + nv..].to_vec();
        validate_spirv_module(&v)?;
        validate_spirv_module(&f)?;
        return Ok(CompiledSpirvStages { vertex: Some(v), fragment: Some(f), compute: None });
    }
    validate_spirv_module(words)?;
    Ok(CompiledSpirvStages { compute: Some(words.to_vec()), ..Default::default() })
}

/// Structural validator verifying SPIR-V header magic, version, id bound, and instruction framing.
pub fn validate_spirv_module(words: &[u32]) -> Result<(), GpuError> {
    if words.len() < 5 {
        return Err(GpuError::ShaderCompile("SPIR-V module shorter than 5-word header".into()));
    }
    if words[0] != SPIRV_MAGIC {
        return Err(GpuError::ShaderCompile(format!("invalid SPIR-V magic 0x{:08x}", words[0])));
    }
    if words[3] == 0 {
        return Err(GpuError::ShaderCompile("SPIR-V id bound is zero".into()));
    }
    let mut at = 5usize;
    while at < words.len() {
        let wc = (words[at] >> 16) as usize;
        if wc == 0 || at + wc > words.len() {
            return Err(GpuError::ShaderCompile(format!("malformed SPIR-V instruction at word {at}")));
        }
        at += wc;
    }
    Ok(())
}

// --- Metal (MSL) Render Emitter ---

fn emit_metal_render(ir: &IrModule) -> Result<String, GpuError> {
    let vs = ir.functions.iter().position(|f| f.entry.as_ref().is_some_and(|e| e.stage == IrStage::Vertex));
    let fs = ir.functions.iter().position(|f| f.entry.as_ref().is_some_and(|e| e.stage == IrStage::Fragment));
    let mut roots = Vec::new();
    if let Some(v) = vs { roots.push(v as FuncId); }
    if let Some(f) = fs { roots.push(f as FuncId); }
    if roots.is_empty() {
        return Err(GpuError::ShaderCompile("no vertex or fragment entry for Metal emit".into()));
    }
    let funcs = callees_first(ir, &roots);
    let mut cx = TextCx::new(ir, Dialect::Metal, false);

    let mut bodies = String::new();
    for &fi in &funcs {
        if ir.functions[fi as usize].entry.is_none() {
            cx.function(fi, &mut bodies);
        }
    }

    let mut out = String::new();
    out.push_str("#include <metal_stdlib>\nusing namespace metal;\n");

    // Emit all structs in dependency order
    let mut done = vec![false; ir.structs.len()];
    for s in 0..ir.structs.len() {
        emit_struct_def(&cx, s as u32, &mut done, &mut out);
    }

    // Build `struct Mp`, resource parameter list, and fill statements
    out.push_str("struct Mp {\n    uint _mp_iter;\n");
    let mut resources = Vec::new();
    let mut fill = String::from("    Mp _mp = {};\n    _mp._mp_iter = 0u;\n");
    let mut buf_slot = 2u32;
    let mut tex_slot = 0u32;

    for (g, glob) in ir.globals.iter().enumerate() {
        let gid = g as GlobalId;
        let pname = cx.plain_global_name(gid);
        match glob.kind {
            IrGlobalKind::Io(IrIo::UniformBuffer) => {
                let ty = cx.ty_name(glob.ty);
                writeln!(out, "    constant {ty} *{pname};").ok();
                resources.push(format!("constant {ty} *{pname} [[buffer({buf_slot})]]"));
                writeln!(fill, "    _mp.{pname} = {pname};").ok();
                buf_slot += 1;
            }
            IrGlobalKind::Io(IrIo::Storage(writable)) => {
                let IrTy::Array(elem, _) = ir.get(glob.ty) else { continue };
                let ety = cx.ty_name(*elem);
                let qual = if writable { "" } else { "const " };
                writeln!(out, "    {qual}device {ety} *{pname};").ok();
                resources.push(format!("{qual}device {ety} *{pname} [[buffer({buf_slot})]]"));
                writeln!(fill, "    _mp.{pname} = {pname};").ok();
                buf_slot += 1;
            }
            IrGlobalKind::Io(IrIo::Texture(tt)) => {
                let mty = metal_texture_type(tt);
                writeln!(out, "    {mty} {pname};").ok();
                resources.push(format!("{mty} {pname} [[texture({tex_slot})]]"));
                writeln!(fill, "    _mp.{pname} = {pname};").ok();
                tex_slot += 1;
            }
            IrGlobalKind::Sampler(slot) => {
                writeln!(out, "    sampler _s{slot};").ok();
                resources.push(format!("sampler _s{slot} [[sampler({slot})]]"));
                writeln!(fill, "    _mp._s{slot} = _s{slot};").ok();
            }
            IrGlobalKind::Io(
                IrIo::Geometry | IrIo::DynInstance | IrIo::RustInstance | IrIo::Varying
                | IrIo::FragmentOutput(_) | IrIo::FragmentDepth | IrIo::FragmentPosition,
            )
            | IrGlobalKind::VertexPosition
            | IrGlobalKind::InstanceIndex => {
                writeln!(out, "    {};", cx.decl(glob.ty, &pname)).ok();
            }
            _ => {}
        }
    }
    out.push_str("};\n");
    out.push_str(MSL_WEB_HELPERS);
    out.push_str(&bodies);

    // Emit VertexOut struct (from vertex outputs, or synthesized from fragment inputs if fragment-only)
    let vout_ios: Vec<IrEntryIo> = if let Some(vi) = vs {
        ir.functions[vi].entry.as_ref().unwrap().outputs.clone()
    } else if let Some(fi) = fs {
        ir.functions[fi]
            .entry
            .as_ref()
            .unwrap()
            .inputs
            .iter()
            .filter(|io| !matches!(io.binding, IrIoBinding::Builtin(IrBuiltinIo::FrontFacing | IrBuiltinIo::PointCoord)))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };

    out.push_str("struct _MpVertexOut {\n");
    for io in &vout_ios {
        match io.binding {
            IrIoBinding::Builtin(IrBuiltinIo::Position) => writeln!(out, "    float4 {} [[position]];", io.name).ok(),
            IrIoBinding::Builtin(IrBuiltinIo::PointSize) => writeln!(out, "    float {} [[point_size]];", io.name).ok(),
            _ => {
                let is_int = matches!(ir.scalar_of(io.ty), Some(IrScalar::I32 | IrScalar::U32 | IrScalar::Bool));
                let attr = match ir.io_interp(io) {
                    IrInterp::Flat => " [[flat]]",
                    IrInterp::Linear => " [[center_no_perspective]]",
                    IrInterp::Perspective if is_int => " [[flat]]",
                    IrInterp::Perspective => "",
                };
                writeln!(out, "    {}{};", cx.decl(io.ty, &io.name), attr).ok()
            }
        };
    }
    // WebGPU points are one pixel; Metal leaves an unwritten `[[point_size]]` undefined.
    let point_size = vs.is_some() && !vout_ios.iter().any(|io| io.binding == IrIoBinding::Builtin(IrBuiltinIo::PointSize));
    if point_size {
        out.push_str("    float _mp_point_size [[point_size]];\n");
    }
    out.push_str("};\n");

    // Vertex entry point
    if let Some(vi) = vs {
        let vf = &ir.functions[vi];
        let ve = vf.entry.as_ref().unwrap();
        let loc_inputs: Vec<&IrEntryIo> = ve.inputs.iter().filter(|io| matches!(io.binding, IrIoBinding::Location(_))).collect();
        let mut vparams = Vec::new();
        if !loc_inputs.is_empty() {
            // The HAL binds a draw's repacked vertex stream at buffer 0 and its instance
            // stream at buffer 1 (no `MTLVertexDescriptor`): attributes are fetched by hand.
            out.push_str(&metal_vertex_fetch_defaults(ir, &loc_inputs));
            vparams.push("constant uint *_mp_geom [[buffer(0)]]".to_string());
            vparams.push("constant uint *_mp_inst [[buffer(1)]]".to_string());
        }
        vparams.extend(resources.iter().cloned());
        let (mut vid, mut iid) = (None, None);
        for io in &ve.inputs {
            match io.binding {
                IrIoBinding::Builtin(IrBuiltinIo::VertexIndex) => vid = Some(io.name.clone()),
                IrIoBinding::Builtin(IrBuiltinIo::InstanceIndex) => iid = Some(io.name.clone()),
                _ => {}
            }
        }
        if !loc_inputs.is_empty() {
            vid.get_or_insert_with(|| "_mp_vid".to_string());
            iid.get_or_insert_with(|| "_mp_iid".to_string());
        }
        if let Some(v) = &vid { vparams.push(format!("uint {v} [[vertex_id]]")); }
        if let Some(i) = &iid { vparams.push(format!("uint {i} [[instance_id]]")); }
        writeln!(out, "vertex _MpVertexOut vertex_main(\n    {}\n) {{", vparams.join(",\n    ")).ok();
        out.push_str(&fill);
        if let (Some(v), Some(i)) = (&vid, &iid) {
            for io in &loc_inputs {
                out.push_str(&metal_vertex_fetch(&cx, ir, io, v, i));
            }
        }
        out.push_str("    _MpVertexOut out_data = {};\n");
        if point_size {
            out.push_str("    out_data._mp_point_size = 1.0f;\n");
        }
        cx.stmts(vf, &vf.body, 1, &mut out);
        if !vf.body.last().is_some_and(|s| matches!(s, Stmt::Return(_))) {
            out.push_str("    return out_data;\n");
        }
        out.push_str("}\n");
    }

    // Fragment entry point
    if let Some(fi) = fs {
        let ff = &ir.functions[fi];
        let fe = ff.entry.as_ref().unwrap();
        // A fragment writing nothing (depth/stencil only) is `void`: its returns carry no value.
        let ret = if fe.outputs.is_empty() { "void" } else { "_MpFragmentOut" };
        out.push_str("struct _MpFragmentOut {\n");
        for io in &fe.outputs {
            match io.binding {
                IrIoBinding::Location(l) => writeln!(out, "    {} [[color({l})]];", cx.decl(io.ty, &io.name)).ok(),
                IrIoBinding::Builtin(IrBuiltinIo::FragDepth) => writeln!(out, "    float {} [[depth(any)]];", io.name).ok(),
                IrIoBinding::Builtin(IrBuiltinIo::FragDepthGreater) => writeln!(out, "    float {} [[depth(greater)]];", io.name).ok(),
                IrIoBinding::Builtin(IrBuiltinIo::FragDepthLess) => writeln!(out, "    float {} [[depth(less)]];", io.name).ok(),
                _ => None,
            };
        }
        out.push_str("};\n");
        let mut fparams = vec!["_MpVertexOut input [[stage_in]]".to_string()];
        for io in &fe.inputs {
            match io.binding {
                IrIoBinding::Builtin(IrBuiltinIo::FrontFacing) => fparams.push(format!("bool {} [[front_facing]]", io.name)),
                IrIoBinding::Builtin(IrBuiltinIo::PointCoord) => fparams.push(format!("float2 {} [[point_coord]]", io.name)),
                _ => {}
            }
        }
        fparams.extend(resources.iter().cloned());
        writeln!(out, "fragment {ret} fragment_main(\n    {}\n) {{", fparams.join(",\n    ")).ok();
        out.push_str(&fill);
        if !fe.outputs.is_empty() {
            out.push_str("    _MpFragmentOut out_data = {};\n");
        }
        cx.stmts(ff, &ff.body, 1, &mut out);
        if !fe.outputs.is_empty() && !ff.body.last().is_some_and(|s| matches!(s, Stmt::Return(_))) {
            out.push_str("    return out_data;\n");
        }
        out.push_str("}\n");
    } else {
        // A vertex-only (depth-only) pipeline: the HAL builds Metal pipelines from both
        // functions and leaves this empty stage out when no colour target is written.
        out.push_str("fragment void fragment_main() {}\n");
    }

    Ok(out)
}

// --- HLSL SM5 Render Emitter ---

/// The location of a vertex input in the HAL's repacked streams, as MSL macros a pipeline
/// overrides (`gpu_core` prepends its layout's `#define`s): `_MP_VA<loc>_I` (1: instance
/// stream), `_MP_VA<loc>_O` (word offset in the element), `_MP_VA<loc>_N` (words the format
/// provides; 0: unbound) and the element strides `_MP_VSTRIDE` / `_MP_ISTRIDE` in words.
/// Without a pipeline layout the inputs are packed per vertex in location order.
fn metal_vertex_fetch_defaults(ir: &IrModule, inputs: &[&IrEntryIo]) -> String {
    let mut sorted: Vec<(u32, u32)> = inputs
        .iter()
        .filter_map(|io| match io.binding {
            IrIoBinding::Location(loc) => Some((loc, ir.lanes(io.ty).clamp(1, 4))),
            _ => None,
        })
        .collect();
    sorted.sort_unstable();
    let mut out = String::from("#ifndef _MP_VSTRIDE\n");
    let mut off = 0u32;
    for (loc, n) in &sorted {
        writeln!(out, "#define _MP_VA{loc}_I 0\n#define _MP_VA{loc}_O {off}\n#define _MP_VA{loc}_N {n}").ok();
        off += n;
    }
    writeln!(out, "#define _MP_VSTRIDE {off}\n#define _MP_ISTRIDE 1\n#endif").ok();
    for (loc, _) in &sorted {
        writeln!(out, "#ifndef _MP_VA{loc}_N\n#define _MP_VA{loc}_I 0\n#define _MP_VA{loc}_O 0\n#define _MP_VA{loc}_N 0\n#endif").ok();
    }
    out
}

/// Reads vertex input `io` from the repacked streams (32-bit words: f32 bits, u32 or i32).
/// Components the format lacks are 0, and 1 for `w` (WebGPU vertex attribute defaults).
fn metal_vertex_fetch(cx: &TextCx, ir: &IrModule, io: &IrEntryIo, vid: &str, iid: &str) -> String {
    let IrIoBinding::Location(loc) = io.binding else { return String::new() };
    let decl = cx.decl(io.ty, &io.name);
    let n = ir.lanes(io.ty);
    let Some(scalar) = ir.scalar_of(io.ty).filter(|_| (1..=4).contains(&n)) else {
        return format!("    {decl} = {{}};\n");
    };
    let (conv, zero, one): (fn(&str) -> String, &str, &str) = match scalar {
        IrScalar::I32 => (|w| format!("as_type<int>({w})"), "0", "1"),
        IrScalar::U32 => (|w| w.to_string(), "0u", "1u"),
        IrScalar::F16 => (|w| format!("half(as_type<float>({w}))"), "half(0.0)", "half(1.0)"),
        _ => (|w| format!("as_type<float>({w})"), "0.0f", "1.0f"),
    };
    let comps: Vec<String> = (0..n)
        .map(|k| {
            let default = if k == 3 { one } else { zero };
            format!("(_MP_VA{loc}_N > {k} ? {} : {default})", conv(&format!("_mp_p{loc}[{k}]")))
        })
        .collect();
    let value = if n == 1 { comps[0].clone() } else { format!("{}({})", cx.ty_name(io.ty), comps.join(", ")) };
    format!(
        "    constant uint *_mp_p{loc} = (_MP_VA{loc}_I ? _mp_inst + {iid} * _MP_ISTRIDE : _mp_geom + {vid} * _MP_VSTRIDE) + _MP_VA{loc}_O;\n    {decl} = {value};\n"
    )
}

fn emit_hlsl_render(ir: &IrModule) -> Result<String, GpuError> {
    let vs = ir.functions.iter().position(|f| f.entry.as_ref().is_some_and(|e| e.stage == IrStage::Vertex));
    let fs = ir.functions.iter().position(|f| f.entry.as_ref().is_some_and(|e| e.stage == IrStage::Fragment));
    let mut roots = Vec::new();
    if let Some(v) = vs { roots.push(v as FuncId); }
    if let Some(f) = fs { roots.push(f as FuncId); }
    let funcs = callees_first(ir, &roots);
    let mut cx = TextCx::new(ir, Dialect::Hlsl, false);

    let mut bodies = String::new();
    for &fi in &funcs {
        if ir.functions[fi as usize].entry.is_none() {
            cx.function(fi, &mut bodies);
        }
    }
    let mut entries = String::new();
    if let Some(vi) = vs {
        emit_hlsl_entry(&mut cx, vi as FuncId, "_MpVertexIn", "_MpVertexOut", "vertex_main", false, &mut entries);
    }
    if let Some(fi) = fs {
        emit_hlsl_entry(&mut cx, fi as FuncId, "_MpVertexOut", "_MpPixelOut", "pixel_main", true, &mut entries);
    }

    let mut out = String::from("#pragma pack_matrix(row_major)\n");
    let mut done = vec![false; ir.structs.len()];
    for s in 0..ir.structs.len() {
        emit_struct_def(&cx, s as u32, &mut done, &mut out);
    }
    for &s in &cx.hlsl_ctors {
        let name = cx.struct_name(s);
        let sty = ir.types.iter().position(|t| *t == IrTy::Struct(s)).unwrap_or(0) as TyId;
        let mut params = Vec::new();
        let mut sets = String::new();
        for (i, fd) in ir.structs[s as usize].fields.iter().enumerate() {
            params.push(cx.decl(fd.ty, &format!("p{i}")));
            write!(sets, " r.{} = p{i};", cx.field_name(sty, i as u32)).ok();
        }
        writeln!(out, "{name} _mp_make_{name}({}) {{ {name} r;{sets} return r; }}", params.join(", ")).ok();
    }

    let mut cb_slot = 0u32;
    let mut t_slot = 0u32;
    for (g, glob) in ir.globals.iter().enumerate() {
        let gid = g as GlobalId;
        let pname = cx.plain_global_name(gid);
        match glob.kind {
            IrGlobalKind::Io(IrIo::UniformBuffer) => {
                writeln!(out, "cbuffer cb_{cb_slot} : register(b{cb_slot}) {{ {} {pname}; }};", cx.ty_name(glob.ty)).ok();
                cb_slot += 1;
            }
            // A fragment stage's `read_write` buffer is a UAV; its slot follows the SRVs'.
            IrGlobalKind::Io(IrIo::Storage(true)) => {
                writeln!(out, "RWByteAddressBuffer {pname} : register(u{t_slot});").ok();
                t_slot += 1;
            }
            IrGlobalKind::Io(IrIo::Storage(false)) => {
                writeln!(out, "ByteAddressBuffer {pname} : register(t{t_slot});").ok();
                t_slot += 1;
            }
            IrGlobalKind::Io(IrIo::Texture(tt)) => {
                writeln!(out, "{} {pname} : register(t{t_slot});", hlsl_texture_type(tt)).ok();
                t_slot += 1;
            }
            IrGlobalKind::Sampler(slot) => {
                let cmp = matches!(ir.get(glob.ty), IrTy::Sampler(true));
                let sty = if cmp { "SamplerComparisonState" } else { "SamplerState" };
                writeln!(out, "{sty} _s{slot} : register(s{slot});").ok();
            }
            IrGlobalKind::Io(
                IrIo::Geometry | IrIo::DynInstance | IrIo::RustInstance | IrIo::Varying
                | IrIo::FragmentOutput(_) | IrIo::FragmentDepth | IrIo::FragmentPosition,
            )
            | IrGlobalKind::VertexPosition
            | IrGlobalKind::InstanceIndex => {
                writeln!(out, "static {};", cx.decl(glob.ty, &pname)).ok();
            }
            _ => {}
        }
    }
    out.push_str("static uint _mp_iter = 0u;\n");
    out.push_str(HLSL_WEB_HELPERS);
    out.push_str(&bodies);
    out.push_str(&entries);
    Ok(out)
}

fn emit_hlsl_entry(
    cx: &mut TextCx,
    fi: FuncId,
    in_name: &str,
    out_name: &str,
    fn_name: &str,
    fragment: bool,
    out: &mut String,
) {
    let m = cx.m;
    let f = &m.functions[fi as usize];
    let e = f.entry.as_ref().unwrap();
    if !fragment {
        writeln!(out, "struct {in_name} {{").ok();
        for io in &e.inputs {
            writeln!(out, "    {} : {};", cx.decl(io.ty, &io.name), hlsl_semantic(io.binding, false)).ok();
        }
        out.push_str("};\n");
    }
    writeln!(out, "struct {out_name} {{").ok();
    for io in &e.outputs {
        let interp = if !fragment {
            match m.io_interp(io) {
                IrInterp::Flat => "nointerpolation ",
                IrInterp::Linear => "noperspective ",
                IrInterp::Perspective if m.scalar_of(io.ty).is_some_and(|s| !s.is_float()) => "nointerpolation ",
                IrInterp::Perspective => "",
            }
        } else {
            ""
        };
        writeln!(out, "    {interp}{} : {};", cx.decl(io.ty, &io.name), hlsl_semantic(io.binding, fragment)).ok();
    }
    out.push_str("};\n");
    // An entry writing nothing (a depth/stencil-only fragment) is `void`.
    if e.outputs.is_empty() {
        writeln!(out, "void {fn_name}({in_name} input) {{").ok();
    } else {
        writeln!(out, "{out_name} {fn_name}({in_name} input) {{\n    {out_name} out_data = ({out_name})0;").ok();
    }
    cx.stmts(f, &f.body, 1, out);
    if !e.outputs.is_empty() && !f.body.last().is_some_and(|s| matches!(s, Stmt::Return(_))) {
        out.push_str("    return out_data;\n");
    }
    out.push_str("}\n");
}

fn hlsl_semantic(b: IrIoBinding, frag_out: bool) -> String {
    match b {
        IrIoBinding::Builtin(IrBuiltinIo::Position) => "SV_POSITION".into(),
        IrIoBinding::Builtin(IrBuiltinIo::VertexIndex) => "SV_VertexID".into(),
        IrIoBinding::Builtin(IrBuiltinIo::InstanceIndex) => "SV_InstanceID".into(),
        IrIoBinding::Builtin(IrBuiltinIo::ViewIndex) => "SV_ViewID".into(),
        IrIoBinding::Builtin(IrBuiltinIo::FrontFacing) => "SV_IsFrontFace".into(),
        IrIoBinding::Builtin(IrBuiltinIo::PointSize) => "PSIZE".into(),
        IrIoBinding::Builtin(IrBuiltinIo::PointCoord) => "TEXCOORD15".into(),
        IrIoBinding::Builtin(IrBuiltinIo::FragDepth) => "SV_Depth".into(),
        IrIoBinding::Builtin(IrBuiltinIo::FragDepthGreater) => "SV_DepthGreaterEqual".into(),
        IrIoBinding::Builtin(IrBuiltinIo::FragDepthLess) => "SV_DepthLessEqual".into(),
        IrIoBinding::Location(l) => if frag_out { format!("SV_TARGET{l}") } else { format!("TEXCOORD{l}") },
    }
}

// --- GLSL ES 3.00 Render Emitter ---

pub fn emit_glsl_render(ir: &IrModule) -> Result<(String, String), GpuError> {
    let vs = ir.functions.iter().position(|f| f.entry.as_ref().is_some_and(|e| e.stage == IrStage::Vertex));
    let fs = ir.functions.iter().position(|f| f.entry.as_ref().is_some_and(|e| e.stage == IrStage::Fragment));
    let mut cx = TextCx::new(ir, Dialect::Glsl, false);

    let mut shared = String::from(GLSL_WEB_PRELUDE);
    let mut done = vec![false; ir.structs.len()];
    for s in 0..ir.structs.len() {
        emit_struct_def(&cx, s as u32, &mut done, &mut shared);
    }
    for (g, glob) in ir.globals.iter().enumerate() {
        let gid = g as GlobalId;
        let pname = cx.plain_global_name(gid);
        match glob.kind {
            IrGlobalKind::Io(IrIo::UniformBuffer) => {
                writeln!(shared, "layout(std140) uniform ubo_{g} {{\n    {} {pname};\n}};", cx.ty_name(glob.ty)).ok();
            }
            IrGlobalKind::Io(IrIo::Texture(tt)) => {
                writeln!(shared, "uniform {} {pname};", cx.glsl_sampler_type(tt)).ok();
            }
            _ => {}
        }
    }

    let mut vertex = String::new();
    if let Some(vi) = vs {
        vertex.push_str(&shared);
        emit_glsl_private_globals(&cx, ir, true, &mut vertex);
        let vf = &ir.functions[vi];
        let ve = vf.entry.as_ref().unwrap();
        for io in &ve.inputs {
            if let IrIoBinding::Location(loc) = io.binding {
                writeln!(vertex, "layout(location = {loc}) in {};", cx.decl(io.ty, &io.name)).ok();
            }
        }
        for io in &ve.outputs {
            if let IrIoBinding::Location(_) = io.binding {
                let q = glsl_interp_qual(ir, io);
                writeln!(vertex, "{q}out {};", cx.decl(io.ty, &io.name)).ok();
            }
        }
        for fi in callees_first(ir, &[vi as FuncId]) {
            if fi != vi as FuncId {
                cx.function(fi, &mut vertex);
            }
        }
        vertex.push_str("void main() {\n");
        cx.stmts(vf, &vf.body, 1, &mut vertex);
        vertex.push_str("}\n");
    }

    let mut fragment = String::new();
    if let Some(fi) = fs {
        fragment.push_str(&shared);
        emit_glsl_private_globals(&cx, ir, false, &mut fragment);
        let ff = &ir.functions[fi];
        let fe = ff.entry.as_ref().unwrap();
        for io in &fe.inputs {
            if let IrIoBinding::Location(_) = io.binding {
                let q = glsl_interp_qual(ir, io);
                writeln!(fragment, "{q}in {};", cx.decl(io.ty, &io.name)).ok();
            }
        }
        for io in &fe.outputs {
            if let IrIoBinding::Location(loc) = io.binding {
                writeln!(fragment, "layout(location = {loc}) out {};", cx.decl(io.ty, &io.name)).ok();
            }
        }
        for cfi in callees_first(ir, &[fi as FuncId]) {
            if cfi != fi as FuncId {
                cx.function(cfi, &mut fragment);
            }
        }
        fragment.push_str("void main() {\n");
        cx.stmts(ff, &ff.body, 1, &mut fragment);
        fragment.push_str("}\n");
    }

    Ok((vertex, fragment))
}

fn glsl_interp_qual(ir: &IrModule, io: &IrEntryIo) -> &'static str {
    if ir.io_interp(io) == IrInterp::Flat
        || matches!(ir.scalar_of(io.ty), Some(IrScalar::I32 | IrScalar::U32))
    {
        "flat "
    } else {
        ""
    }
}

fn emit_glsl_private_globals(cx: &TextCx, ir: &IrModule, vertex: bool, out: &mut String) {
    for (g, glob) in ir.globals.iter().enumerate() {
        let keep = match glob.kind {
            IrGlobalKind::Io(IrIo::Geometry) | IrGlobalKind::VertexPosition => vertex,
            IrGlobalKind::Io(IrIo::Varying) => true,
            IrGlobalKind::Io(IrIo::FragmentOutput(_) | IrIo::FragmentDepth | IrIo::FragmentPosition) => !vertex,
            _ => false,
        };
        if keep {
            writeln!(out, "{};", cx.decl(glob.ty, &cx.plain_global_name(g as GlobalId))).ok();
        }
    }
}

fn emit_struct_def(cx: &TextCx, s: u32, done: &mut Vec<bool>, out: &mut String) {
    if done[s as usize] {
        return;
    }
    done[s as usize] = true;
    let st = &cx.m.structs[s as usize];
    for f in &st.fields {
        let mut t = f.ty;
        while let IrTy::Array(e, _) = cx.m.get(t) {
            t = *e;
        }
        if let IrTy::Struct(inner) = cx.m.get(t) {
            emit_struct_def(cx, *inner, done, out);
        }
    }
    let sty = cx.m.types.iter().position(|t| *t == IrTy::Struct(s)).unwrap_or(0) as TyId;
    writeln!(out, "struct {} {{", cx.struct_name(s)).ok();
    for (k, f) in st.fields.iter().enumerate() {
        let fname = if cx.dialect == Dialect::Glsl { lid(f.name) } else { cx.field_name(sty, k as u32) };
        writeln!(out, "    {};", cx.decl(f.ty, &fname)).ok();
    }
    out.push_str("};\n");
}

const GLSL_WEB_PRELUDE: &str = "#version 300 es
precision highp float;
precision highp int;
precision highp sampler2D;
precision highp samplerCube;
precision highp sampler2DArray;
precision highp sampler3D;
precision highp sampler2DShadow;
precision highp sampler2DArrayShadow;
uint _mp_iter = 0u;
vec4 sample2d(sampler2D s, vec2 p) { return texture(s, p); }
vec4 sample2d_lod(sampler2D s, vec2 p, float l) { return textureLod(s, p, l); }
vec4 samplecube(samplerCube s, vec3 p) { return texture(s, p); }
vec4 samplecube_lod(samplerCube s, vec3 p, float l) { return textureLod(s, p, l); }
vec4 _mp_unpack_unorm4x8(uint u){ return vec4(float(u & 0xffu), float((u >> 8u) & 0xffu), float((u >> 16u) & 0xffu), float((u >> 24u) & 0xffu)) * (1.0 / 255.0); }
vec4 _mp_unpack_snorm4x8(uint u){ ivec4 i = ivec4(int(u << 24u), int(u << 16u), int(u << 8u), int(u)) >> 24; return clamp(vec4(i) / 127.0, -1.0, 1.0); }
";

const MSL_WEB_HELPERS: &str = "template <typename T> inline T _mp_rem(T a, T b) { return a - (a / b) * b; }
template <typename T> inline vec<T, 2> _mp_remv(vec<T, 2> a, vec<T, 2> b) { return vec<T, 2>(_mp_rem<T>(a.x, b.x), _mp_rem<T>(a.y, b.y)); }
template <typename T> inline vec<T, 3> _mp_remv(vec<T, 3> a, vec<T, 3> b) { return vec<T, 3>(_mp_rem<T>(a.x, b.x), _mp_rem<T>(a.y, b.y), _mp_rem<T>(a.z, b.z)); }
template <typename T> inline vec<T, 4> _mp_remv(vec<T, 4> a, vec<T, 4> b) { return vec<T, 4>(_mp_rem<T>(a.x, b.x), _mp_rem<T>(a.y, b.y), _mp_rem<T>(a.z, b.z), _mp_rem<T>(a.w, b.w)); }
inline uint _mp_pack_half2(float2 x) { return as_type<uint>(half2(x)); }
inline float4x4 _mp_inverse(float4x4 m) {
    float a00 = m[0][0], a01 = m[0][1], a02 = m[0][2], a03 = m[0][3];
    float a10 = m[1][0], a11 = m[1][1], a12 = m[1][2], a13 = m[1][3];
    float a20 = m[2][0], a21 = m[2][1], a22 = m[2][2], a23 = m[2][3];
    float a30 = m[3][0], a31 = m[3][1], a32 = m[3][2], a33 = m[3][3];
    float b00 = a00*a11 - a01*a10, b01 = a00*a12 - a02*a10, b02 = a00*a13 - a03*a10;
    float b03 = a01*a12 - a02*a11, b04 = a01*a13 - a03*a11, b05 = a02*a13 - a03*a12;
    float b06 = a20*a31 - a21*a30, b07 = a20*a32 - a22*a30, b08 = a20*a33 - a23*a30;
    float b09 = a21*a32 - a22*a31, b10 = a21*a33 - a23*a31, b11 = a22*a33 - a23*a32;
    float det = b00*b11 - b01*b10 + b02*b09 + b03*b08 - b04*b07 + b05*b06;
    if (det == 0.0) return float4x4(1.0);
    float id = 1.0 / det;
    return float4x4(
        float4((a11*b11-a12*b10+a13*b09)*id, (a02*b10-a01*b11-a03*b09)*id, (a31*b05-a32*b04+a33*b03)*id, (a22*b04-a21*b05-a23*b03)*id),
        float4((a12*b08-a10*b11-a13*b07)*id, (a00*b11-a02*b08+a03*b07)*id, (a32*b02-a30*b05-a33*b01)*id, (a20*b05-a22*b02+a23*b01)*id),
        float4((a10*b10-a11*b08+a13*b06)*id, (a01*b08-a00*b10-a03*b06)*id, (a30*b04-a31*b02+a33*b00)*id, (a21*b02-a20*b04-a23*b00)*id),
        float4((a11*b07-a10*b09-a12*b06)*id, (a00*b09-a01*b07+a02*b06)*id, (a31*b01-a30*b03-a32*b00)*id, (a20*b03-a21*b01+a22*b00)*id));
}
";

const HLSL_WEB_HELPERS: &str = "float2 _mp_unpack_half2x16(uint u) { return float2(f16tof32(u & 0xffff), f16tof32(u >> 16)); }
float2 _mp_unpack_unorm2x16(uint u) { return float2(float(u & 0xffff), float(u >> 16)) * (1.0 / 65535.0); }
float2 _mp_unpack_snorm2x16(uint u) { int2 i = int2(int(u << 16), int(u)) >> 16; return clamp(float2(i) / 32767.0, -1.0, 1.0); }
float4 _mp_unpack_unorm4x8(uint u) { return float4(float(u & 0xff), float((u >> 8) & 0xff), float((u >> 16) & 0xff), float((u >> 24) & 0xff)) * (1.0 / 255.0); }
float4 _mp_unpack_snorm4x8(uint u) { int4 i = int4(int(u << 24), int(u << 16), int(u << 8), int(u)) >> 24; return clamp(float4(i) / 127.0, -1.0, 1.0); }
float3 _mpTexSize3D(Texture3D tex) { uint w, h, d; tex.GetDimensions(w, h, d); return float3(w, h, d); }
float2 _mpTexSize2D(Texture2D tex) { uint w, h; tex.GetDimensions(w, h); return float2(w, h); }
float2 _mpTexSize2D(Texture2D<float> tex) { uint w, h; tex.GetDimensions(w, h); return float2(w, h); }
uint _mp_pack_half2(float2 x) { return f32tof16(x.x) | (f32tof16(x.y) << 16u); }
#define _mp_asinh(x) log((x) + sqrt((x) * (x) + 1.0))
#define _mp_acosh(x) log((x) + sqrt((x) * (x) - 1.0))
#define _mp_atanh(x) (0.5 * log((1.0 + (x)) / (1.0 - (x))))
";
