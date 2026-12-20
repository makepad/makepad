//! Compute resource declarations and entry points for Metal and D3D11.
use crate::shader_ir::*;
use crate::shader_ir_compute::*;
use crate::shader_ir_text::*;
use std::fmt::Write;

pub fn compute_text(m: &IrModule, entry: FuncId, layout: &ComputeLayout) -> Result<String, String> {
    let metal = layout.target == ComputeTarget::Msl;
    let mut cx = TextCx::new(m, if metal { Dialect::Metal } else { Dialect::Hlsl }, false);
    cx.compute = Some(layout);
    let mut out = String::new();
    if metal {
        out.push_str("#include <metal_stdlib>\nusing namespace metal;\n");
        if layout.precise_math { out.push_str("#pragma clang fp contract(off)\n"); }
    }
    let mut declared = vec![false; m.structs.len()];
    for binding in &layout.buffers {
        metal_buffer_struct(&cx, m.globals[binding.global as usize].ty, &mut declared, &mut out);
    }
    for (ti, t) in m.types.iter().enumerate() {
        if matches!(t, IrTy::Struct(_)) {
            metal_buffer_struct(&cx, ti as TyId, &mut declared, &mut out);
        }
    }
    let mut fields = String::from("    uint _mp_iter;\n");
    let mut resources = Vec::new();
    let mut fill = String::new();
    if metal && layout.param_binding.is_some() {
        fields.push_str("    constant uint *kp;\n");
        resources.push(format!("constant uint *kp [[buffer({})]]", layout.param_binding.unwrap()));
        fill.push_str("    _mp.kp = kp;\n");
    } else if !metal {
        if layout.param_binding.is_some() {
            writeln!(out, "cbuffer KernelParams : register(b0) {{ uint4 kp[{}]; }}", layout.param_binding_size / 16).ok();
        }
        out.push_str("static uint _mp_iter;\n");
    }
    for b in &layout.buffers {
        let g = &m.globals[b.global as usize];
        let IrTy::Array(elem, _) = m.get(g.ty) else { unreachable!() };
        let name = cx.plain_global_name(b.global);
        if metal {
            let decl = format!("{}device {} *{name}", if b.writable { "" } else { "const " }, cx.ty_name(*elem));
            writeln!(fields, "    {decl};").ok();
            resources.push(format!("{decl} [[buffer({})]]", b.index));
            writeln!(fill, "    _mp.{name} = {name};").ok();
        } else {
            hlsl_buffer_declaration(&cx, b, &mut out);
        }
    }
    for (i, g) in m.globals.iter().enumerate() {
        if g.kind == IrGlobalKind::Io(IrIo::Workgroup) {
            let name = cx.plain_global_name(i as GlobalId);
            let IrTy::Array(elem, len) = m.get(g.ty) else { unreachable!() };
            if metal {
                writeln!(fields, "    threadgroup {} *{name};", cx.ty_name(*elem)).ok();
                writeln!(fill, "    threadgroup {} {name}[{len}];\n    _mp.{name} = {name};", cx.ty_name(*elem)).ok();
            } else {
                writeln!(out, "groupshared {} {name}[{len}];", cx.ty_name(*elem)).ok();
                if matches!(m.scalar_of(*elem), Some(IrScalar::U32 | IrScalar::I32)) {
                    let ty = cx.scalar_name(m.scalar_of(*elem).unwrap());
                    let (size, align) = crate::shader_ir::ir_layout(m, *elem);
                    let stride = round_up(size, align);
                    let place = if m.lanes(*elem) == 1 { format!("{name}[off / {stride}u]") }
                        else { format!("{name}[off / {stride}u][(off % {stride}u) / 4u]") };
                    for (prefix, intrinsic) in [("", "Add"), ("min_", "Min"), ("max_", "Max"), ("and_", "And"), ("or_", "Or"), ("xor_", "Xor"), ("exch_", "Exchange")] {
                        writeln!(out, "{ty} _mp_atomic_{prefix}{name}(uint off, {ty} value) {{ {ty} old; Interlocked{intrinsic}({place}, value, old); return old; }}").ok();
                    }
                    writeln!(out, "{ty} _mp_atomic_sub_{name}(uint off, {ty} value) {{ {ty} old; InterlockedAdd({place}, ({ty})(0 - value), old); return old; }}").ok();
                    writeln!(out, "{ty} _mp_atomic_load_{name}(uint off) {{ {ty} old; InterlockedOr({place}, ({ty})0, old); return old; }}").ok();
                    writeln!(out, "void _mp_atomic_store_{name}(uint off, {ty} value) {{ {ty} old; InterlockedExchange({place}, value, old); }}").ok();
                    writeln!(out, "{ty} _mp_atomic_cas_{name}(uint off, {ty} expected, {ty} desired) {{ {ty} old; InterlockedCompareExchange({place}, expected, desired, old); return old; }}").ok();
                }
            }
        }
    }
    let uses_storage_read = m.reachable(entry).into_iter().any(|fi| {
        m.functions[fi as usize].exprs.iter().any(|e| matches!(e.kind, ExprKind::Builtin(Builtin::StorageTextureRead, _)))
    });
    for tex in &layout.storage_textures {
        let name = cx.plain_global_name(tex.global);
        let access = if uses_storage_read { "read_write" } else { "write" };
        let ty = cx.storage_texture_type(tex.global, tex.format, access);
        if metal {
            let decl = format!("{ty} {name}");
            writeln!(fields, "    {decl};").ok();
            resources.push(format!("{decl} [[texture({})]]", tex.index));
            writeln!(fill, "    _mp.{name} = {name};").ok();
        } else {
            writeln!(out, "{ty} {name} : register(u{});", tex.index).ok();
        }
    }
    // sampled textures, read through the kernel's samplers (Metal declares them in the
    // kernel, HLSL takes them at s0.. from the host)
    for t in &layout.textures {
        let name = cx.plain_global_name(t.global);
        let IrGlobalKind::Io(IrIo::Texture(tt)) = m.globals[t.global as usize].kind else { return Err("invalid sampled texture".into()) };
        let scalar = m.integer_textures.get(&t.global).copied().unwrap_or(IrScalar::F32);
        let ty = cx.sampled_texture_type(tt, scalar);
        if metal {
            let decl = format!("{ty} {name}");
            writeln!(fields, "    {decl};").ok();
            resources.push(format!("{decl} [[texture({})]]", t.index));
            writeln!(fill, "    _mp.{name} = {name};").ok();
        } else {
            writeln!(out, "{ty} {name} : register(t{});", t.index).ok();
        }
    }
    for (i, smp) in layout.samplers.iter().enumerate() {
        if metal {
            if m.dynamic_samplers {
                writeln!(fields, "    sampler _s{i};").ok();
                resources.push(format!("sampler _s{i} [[sampler({i})]]"));
                writeln!(fill, "    _mp._s{i} = _s{i};").ok();
            } else {
                let filter = if smp.filter == 0 { "nearest" } else { "linear" };
                let address = match smp.address { 0 => "repeat", 1 => "clamp_to_edge", 2 => "clamp_to_zero", _ => "mirrored_repeat" };
                writeln!(out, "constexpr sampler _s{i}(filter::{filter}, mip_filter::linear, address::{address}, coord::normalized);").ok();
            }
        } else {
            writeln!(out, "SamplerState _s{i} : register(s{i});").ok();
        }
    }
    for (name, ty, attr, semantic) in [
        ("global_id", "uint3", "thread_position_in_grid", "SV_DispatchThreadID"),
        ("local_id", "uint3", "thread_position_in_threadgroup", "SV_GroupThreadID"),
        ("group_id", "uint3", "threadgroup_position_in_grid", "SV_GroupID"),
        ("local_index", "uint", "thread_index_in_threadgroup", "SV_GroupIndex"),
        ("group_count", "uint3", "threadgroups_per_grid", ""),
        ("subgroup_lane", "uint", "thread_index_in_simdgroup", ""),
        ("subgroup_id", "uint", "simdgroup_index_in_threadgroup", ""),
        ("subgroup_size", "uint", "threads_per_simdgroup", ""),
    ] {
        if metal {
            writeln!(fields, "    {ty} _{name};").ok();
            resources.push(format!("{ty} _{name} [[{attr}]]"));
            writeln!(fill, "    _mp._{name} = _{name};").ok();
        } else if !semantic.is_empty() {
            writeln!(out, "static {ty} _mp_{name};").ok();
            resources.push(format!("{ty} _{name} : {semantic}"));
            writeln!(fill, "    _mp_{name} = _{name};").ok();
        }
    }
    if metal {
        let scratch_bytes = coopmat_scratch_bytes(m, ComputeTarget::Msl, 0)?;
        if scratch_bytes > 0 {
            fields.push_str("    threadgroup float *_mp_cm_scratch;\n");
            writeln!(fill, "    threadgroup float _mp_cm_scratch_buf[{}];", scratch_bytes / 4).unwrap();
            fill.push_str("    _mp._mp_cm_scratch = _mp_cm_scratch_buf;\n");
        }
        metal_coopmat_helpers(m, entry, layout, &mut out);
        writeln!(out, "struct Mp {{\n{fields}}};").ok();
        out.push_str(crate::shader_ir_metal::METAL_HELPERS);
        metal_ml_helpers(m, entry, &mut out);
        out.push_str("inline uint _mp_pack_half2(float2 x) { return as_type<uint>(half2(x)); }\n");
    } else {
        out.push_str(crate::shader_ir_hlsl::HLSL_HELPERS);
        if m.reachable(entry).into_iter().any(|fi| {
            m.functions[fi as usize].exprs.iter().any(|e| matches!(e.kind, ExprKind::Builtin(Builtin::Erf, _)))
        }) {
            emit_erf_helper(false, &mut out);
        }
        out.push_str("uint _mp_pack_half2(float2 x) { return f32tof16(x.x) | (f32tof16(x.y) << 16u); }\n");
    }
    out.push_str("uint _mp_extract_bits(uint x, uint off, uint count) { if (off >= 32u || count == 0u) return 0u; uint n = min(count, 32u - off); return (x >> off) & (0xffffffffu >> (32u - n)); }\n");
    // Shift the sign bit to bit 31 before the arithmetic shift back down.
    let (signed, unsigned) = if metal { ("as_type<int>", "as_type<uint>") } else { ("asint", "asuint") };
    writeln!(out, "int _mp_extract_bits(int x, uint off, uint count) {{ if (off >= 32u || count == 0u) return 0; uint n = min(count, 32u - off); return {signed}({unsigned}(x) << (32u - off - n)) >> (32u - n); }}").ok();
    out.push_str("uint _mp_dot4_u8(uint a, uint b) { return (a & 255u)*(b & 255u) + ((a >> 8u)&255u)*((b >> 8u)&255u) + ((a >> 16u)&255u)*((b >> 16u)&255u) + (a >> 24u)*(b >> 24u); }\n");
    let mut fn_out = String::new();
    for f in callees_first(m, &[entry]) {
        if f != entry { cx.function(f, &mut fn_out); }
    }
    if !metal {
        writeln!(fn_out, "[numthreads({}, {}, {})]", layout.workgroup[0], layout.workgroup[1], layout.workgroup[2]).ok();
    }
    writeln!(fn_out, "{}void kernel_main({}) {{", if metal { "kernel " } else { "" }, resources.join(",\n    ")).ok();
    if metal { fn_out.push_str("    Mp _mp;\n    _mp._mp_iter = 0u;\n"); }
    else { fn_out.push_str("    _mp_iter = 0u;\n"); }
    fn_out.push_str(&fill);
    cx.stmts(&m.functions[entry as usize], &m.functions[entry as usize].body, 1, &mut fn_out);
    fn_out.push_str("}\n");
    if !metal {
        cx.hlsl_texture_helpers(&mut out);
        for &s in &cx.hlsl_ctors {
            let name = cx.struct_name(s);
            let sty = m.types.iter().position(|t| *t == IrTy::Struct(s)).unwrap_or(0) as TyId;
            let mut params = Vec::new();
            let mut sets = String::new();
            for (i, fd) in m.structs[s as usize].fields.iter().enumerate() {
                params.push(cx.decl(fd.ty, &format!("p{i}")));
                write!(sets, " r.{} = p{i};", cx.field_name(sty, i as u32)).ok();
            }
            writeln!(out, "{name} _mp_make_{name}({}) {{ {name} r;{sets} return r; }}", params.join(", ")).ok();
        }
    }
    out.push_str(&fn_out);
    Ok(out)
}

fn metal_buffer_struct(cx: &TextCx, mut ty: TyId, declared: &mut [bool], out: &mut String) {
    while let IrTy::Array(elem, _) = *cx.m.get(ty) { ty = elem; }
    let IrTy::Struct(id) = *cx.m.get(ty) else { return };
    if std::mem::replace(&mut declared[id as usize], true) { return; }
    let fields = &cx.m.structs[id as usize].fields;
    for field in fields { metal_buffer_struct(cx, field.ty, declared, out); }
    writeln!(out, "struct {} {{", cx.struct_name(id)).unwrap();
    for (i, field) in fields.iter().enumerate() {
        writeln!(out, "    {};", cx.decl(field.ty, &cx.field_name(ty, i as u32))).unwrap();
    }
    out.push_str("};\n");
}

pub(crate) fn metal_cm_shape(cm: CooperativeMatrix) -> String {
    let tag = match cm.scalar { CooperativeScalar::F16 => "f16", CooperativeScalar::BF16 => "bf16",
        CooperativeScalar::F32 => "f32", _ => unreachable!("Metal matrix scalar validated by layout") };
    format!("{tag}_{}x{}", cm.rows, cm.cols)
}

fn metal_cm_scalar(cm: CooperativeMatrix) -> &'static str {
    match cm.scalar { CooperativeScalar::F16 => "half", CooperativeScalar::BF16 => "bfloat",
        CooperativeScalar::F32 => "float", _ => unreachable!() }
}

fn metal_coopmat_helpers(m: &IrModule, entry: FuncId, layout: &ComputeLayout, out: &mut String) {
    use std::collections::HashSet;
    if layout.cooperative_matrices.is_empty() { return }
    let mut emitted = HashSet::new();
    for &cm in &layout.cooperative_matrices {
        let shape = metal_cm_shape(cm);
        if !emitted.insert(shape.clone()) { continue }
        let scalar = metal_cm_scalar(cm);
        let (r, c) = (cm.rows / 8, cm.cols / 8);
        let ty = format!("_mp_cm_{shape}");
        writeln!(out, "struct {ty} {{ simdgroup_matrix<{scalar}, 8, 8> t[{r}][{c}]; }};").unwrap();
        writeln!(out, "inline {ty} _mp_cm_fill_{shape}({scalar} x) {{
    {ty} v;
    for (uint r = 0; r < {r}; ++r)
        for (uint c = 0; c < {c}; ++c)
            v.t[r][c] = make_filled_simdgroup_matrix<{scalar}, 8, 8>(x);
    return v;
}}").unwrap();
        for space in ["device", "threadgroup"] {
            writeln!(out, "inline {ty} _mp_cm_load_{shape}(const {space} {scalar} *p, ulong stride, bool trans) {{
    {ty} v;
    for (uint r = 0; r < {r}; ++r)
        for (uint c = 0; c < {c}; ++c) {{
            ulong offset = trans ? c * 8 * stride + r * 8 : r * 8 * stride + c * 8;
            simdgroup_load(v.t[r][c], p + offset, stride, ulong2(0), trans);
        }}
    return v;
}}
inline void _mp_cm_store_{shape}({ty} v, {space} {scalar} *p, ulong stride, bool trans) {{
    for (uint r = 0; r < {r}; ++r)
        for (uint c = 0; c < {c}; ++c) {{
            ulong offset = trans ? c * 8 * stride + r * 8 : r * 8 * stride + c * 8;
            simdgroup_store(v.t[r][c], p + offset, stride, ulong2(0), trans);
        }}
}}").unwrap();
        }
    }

    for fi in m.reachable(entry) {
        let f = &m.functions[fi as usize];
        for e in &f.exprs {
            let matrix = |ty| match *m.get(ty) { IrTy::CooperativeMatrix(cm) => Some(cm), _ => None };
            match &e.kind {
                ExprKind::Builtin(Builtin::CooperativeMulAdd, args) => {
                    let a = matrix(f.ty_of(args[0])).unwrap();
                    let b = matrix(f.ty_of(args[1])).unwrap();
                    let c = matrix(e.ty).unwrap();
                    let (aa, bb, cc) = (metal_cm_shape(a), metal_cm_shape(b), metal_cm_shape(c));
                    let name = format!("_mp_cm_mma_{aa}_{bb}_{cc}");
                    if !emitted.insert(name.clone()) { continue }
                    let (nr, nk, nc) = (a.rows / 8, a.cols / 8, b.cols / 8);
                    writeln!(out, "inline _mp_cm_{cc} {name}(_mp_cm_{aa} a, _mp_cm_{bb} b, _mp_cm_{cc} c) {{
    for (uint r = 0; r < {nr}; ++r)
        for (uint col = 0; col < {nc}; ++col)
            for (uint k = 0; k < {nk}; ++k)
                simdgroup_multiply_accumulate(c.t[r][col], a.t[r][k], b.t[k][col], c.t[r][col]);
    return c;
}}").unwrap();
                }
                ExprKind::Convert(src) if matrix(e.ty).is_some() =>
                    metal_cm_convert_helper(matrix(f.ty_of(*src)).unwrap(), matrix(e.ty).unwrap(), &mut emitted, out),
                ExprKind::Builtin(Builtin::CooperativeRepackCToA, args) =>
                    metal_cm_convert_helper(matrix(f.ty_of(args[0])).unwrap(), matrix(e.ty).unwrap(), &mut emitted, out),
                ExprKind::Builtin(op, args) if matches!(op, Builtin::CooperativeScale | Builtin::CooperativeGet |
                    Builtin::CooperativeSet | Builtin::CooperativeRowScale | Builtin::CooperativeRowMax | Builtin::CooperativeRowSum) =>
                    metal_cm_element_helper(*op, matrix(f.ty_of(args[0])).unwrap(), &mut emitted, out),
                _ => {}
            }
        }
    }
}

fn metal_cm_convert_helper(src: CooperativeMatrix, dst: CooperativeMatrix, emitted: &mut std::collections::HashSet<String>, out: &mut String) {
    let (a, b) = (metal_cm_shape(src), metal_cm_shape(dst));
    let name = format!("_mp_cm_convert_{a}_{b}");
    if !emitted.insert(name.clone()) { return }
    let (at, bt, cols, len) = (metal_cm_scalar(src), metal_cm_scalar(dst), src.cols, src.rows * src.cols / 32);
    writeln!(out, "inline _mp_cm_{b} {name}(_mp_cm_{a} m, threadgroup float *buf, uint lane) {{
    threadgroup {at} *src = reinterpret_cast<threadgroup {at} *>(buf);
    threadgroup {bt} *dst = reinterpret_cast<threadgroup {bt} *>(buf);
    _mp_cm_store_{a}(m, src, {cols}, false);
    simdgroup_barrier(mem_flags::mem_threadgroup);
    {at} vals[{len}];
    for (uint i = 0; i < {len}; ++i) vals[i] = src[lane + 32*i];
    simdgroup_barrier(mem_flags::mem_threadgroup);
    for (uint i = 0; i < {len}; ++i) dst[lane + 32*i] = {bt}(vals[i]);
    simdgroup_barrier(mem_flags::mem_threadgroup);
    _mp_cm_{b} result = _mp_cm_load_{b}(dst, {cols}, false);
    simdgroup_barrier(mem_flags::mem_threadgroup);
    return result;
}}").unwrap();
}

fn metal_cm_element_helper(op: Builtin, cm: CooperativeMatrix, emitted: &mut std::collections::HashSet<String>, out: &mut String) {
    use Builtin::*;
    let shape = metal_cm_shape(cm);
    let scalar = metal_cm_scalar(cm);
    let ty = format!("_mp_cm_{shape}");
    let name = format!("_mp_cm_{op:?}_{shape}");
    if !emitted.insert(name.clone()) { return }
    let (ret, params) = match op {
        CooperativeGet => (scalar, ", uint i".to_owned()),
        CooperativeSet => (ty.as_str(), format!(", uint i, {scalar} v")),
        CooperativeScale => (ty.as_str(), format!(", {scalar} v")),
        CooperativeRowScale => (ty.as_str(), ", float2 v".into()),
        CooperativeRowMax => ("float2", ", float2 v".into()),
        CooperativeRowSum => ("float2", String::new()),
        _ => unreachable!(),
    };
    let (rows, cols) = (cm.rows, cm.cols);
    writeln!(out, "inline {ret} {name}({ty} m, threadgroup float *buf, uint lane{params}) {{
    threadgroup {scalar} *p = reinterpret_cast<threadgroup {scalar} *>(buf);
    _mp_cm_store_{shape}(m, p, {cols}, false);
    simdgroup_barrier(mem_flags::mem_threadgroup);").unwrap();
    match op {
        CooperativeScale => writeln!(out, "    for (uint k = lane; k < {}; k += 32) p[k] = {scalar}(float(p[k]) * float(v));", rows * cols).unwrap(),
        CooperativeGet | CooperativeSet => {
            let (r,c) = metal_cm_coords(cm, "lane", "i");
            writeln!(out, "    uint at = ({r}) * {cols} + ({c});").unwrap();
            if op == CooperativeGet {
                writeln!(out, "    {scalar} result = p[at];\n    simdgroup_barrier(mem_flags::mem_threadgroup);\n    return result;\n}}").unwrap();
                return
            }
            out.push_str("    p[at] = v;\n");
        }
        _ => {
            if op == CooperativeRowSum { out.push_str("    float2 v = float2(0);\n"); }
            writeln!(out, "    for (uint c = (lane & 3)*2; c < {cols}; c += 8) {{
        uint at = (lane >> 2)*{cols} + c;
        uint low = at + 8*{cols};").unwrap();
            out.push_str(match op {
                CooperativeRowMax => "        v = max(v, max(float2(p[at], p[low]), float2(p[at+1], p[low+1])));\n",
                CooperativeRowSum => "        v += float2(p[at], p[low]) + float2(p[at+1], p[low+1]);\n",
                _ => "        p[at] *= v.x; p[at+1] *= v.x; p[low] *= v.y; p[low+1] *= v.y;\n",
            });
            out.push_str("    }\n");
            if op != CooperativeRowScale {
                for delta in [1,2] {
                    let shuffle = format!("simd_shuffle_xor(v, ushort({delta}))");
                    if op == CooperativeRowMax { writeln!(out, "    v = max(v, {shuffle});").unwrap(); }
                    else { writeln!(out, "    v += {shuffle};").unwrap(); }
                }
                out.push_str("    simdgroup_barrier(mem_flags::mem_threadgroup);\n    return v;\n}\n");
                return
            }
        }
    }
    writeln!(out, "    simdgroup_barrier(mem_flags::mem_threadgroup);
    m = _mp_cm_load_{shape}(p, {cols}, false);
    simdgroup_barrier(mem_flags::mem_threadgroup);
    return m;
}}").unwrap();
}

pub(crate) fn metal_cm_coords(cm: CooperativeMatrix, lane: &str, idx: &str) -> (String, String) {
    let cb = cm.cols / 8;
    if cm.rows == 8 {
        (format!("(({lane}) >> 2)"), format!("((({idx}) >> 1)*8 + (({lane}) & 3)*2 + (({idx}) & 1))"))
    } else {
        (format!("((({idx}) >> 2)/{cb}u*16 + (({lane}) >> 2) + ((({idx}) & 2) << 2))"),
         format!("((({idx}) >> 2)%{cb}u*8 + (({lane}) & 3)*2 + (({idx}) & 1))"))
    }
}

/// Emit only helpers referenced by this kernel and its callees. In particular,
/// kernels that do not use bfloat do not depend on the Metal 3.1 type.
fn metal_ml_helpers(m: &IrModule, entry: FuncId, out: &mut String) {
    use Builtin::*;
    let mut ops = Vec::new();
    let mut wide_reductions = Vec::new();
    let mut uses_tg_f32_atomic_add = false;
    for fi in m.reachable(entry) {
        let f = &m.functions[fi as usize];
        for expr in &f.exprs {
            let ExprKind::Builtin(op, ref args) = expr.kind else { continue };
            if op == AtomicAdd && expr.ty == TY_F32 && !uses_tg_f32_atomic_add {
                let mut place = args[0];
                while let ExprKind::Index(base, _) | ExprKind::Swizzle(base, _, 1) | ExprKind::Field(base, _) = f.exprs[place as usize].kind {
                    place = base;
                }
                uses_tg_f32_atomic_add = matches!(f.exprs[place as usize].kind, ExprKind::Global(g)
                    if m.globals[g as usize].kind == IrGlobalKind::Io(IrIo::Workgroup));
            }
            if !ops.contains(&op) { ops.push(op); }
            if matches!(op, SubgroupAdd | SubgroupMin | SubgroupMax)
                && matches!(m.scalar_of(expr.ty), Some(IrScalar::I64 | IrScalar::U64))
                && !wide_reductions.contains(&op) {
                wide_reductions.push(op);
            }
        }
    }
    let uses = |op| ops.contains(&op);
    if uses_tg_f32_atomic_add {
        out.push_str(r#"inline float _mp_atomic_add_f32_tg(volatile threadgroup atomic_uint *p, float v) {
    uint expected = atomic_load_explicit(p, memory_order_relaxed);
    uint desired;
    do {
        desired = as_type<uint>(as_type<float>(expected) + v);
    } while (!atomic_compare_exchange_weak_explicit(p, &expected, desired, memory_order_relaxed, memory_order_relaxed));
    return as_type<float>(expected);
}
"#);
    }
    // MSL SIMD intrinsics accept at most 32 bits per component. Broadcast
    // both halves of each participating invocation in the same lane order.
    for op in wide_reductions {
        let (name, update) = match op {
            SubgroupAdd => ("sum", "r += v"),
            SubgroupMin => ("min", "r = min(r, v)"),
            SubgroupMax => ("max", "r = max(r, v)"),
            _ => unreachable!(),
        };
        let init = if op == SubgroupAdd { "T(0)" } else { "x" };
        writeln!(out, "template<typename T> inline T _mp_wide_{name}(T x) {{").ok();
        writeln!(out, "    T r = {init};").ok();
        out.push_str("    ulong mask = static_cast<uint64_t>(simd_ballot(true));\n    while (mask) {\n        T v = as_type<T>(simd_shuffle(as_type<uint2>(x), ushort(ctz(mask))));\n");
        writeln!(out, "        {update};").ok();
        out.push_str("        mask &= mask - 1ul;\n    }\n    return r;\n}\n");
    }
    if uses(BytePerm) {
        out.push_str(r#"inline uint _mp_byte_perm(uint a, uint b, uint sel) {
    uint dst = 0u;
    for (uint i = 0u; i < 4u; ++i) {
        uint nib = (sel >> (4u * i)) & 15u;
        uint byte = (((nib & 4u) ? b : a) >> (8u * (nib & 3u))) & 255u;
        if (nib & 8u) byte = (byte & 128u) ? 255u : 0u;
        dst |= byte << (8u * i);
    }
    return dst;
}
"#);
    }
    if uses(Dot4I8) || uses(Dot4U8I8) {
        out.push_str(r#"inline int _mp_dot4_i8(uint a, uint b) {
    int4 p = int4(as_type<char4>(a)) * int4(as_type<char4>(b));
    return p.x + p.y + p.z + p.w;
}
inline int _mp_dot4_u8_i8(uint a, uint b) {
    int4 p = int4(as_type<uchar4>(a)) * int4(as_type<char4>(b));
    return p.x + p.y + p.z + p.w;
}
"#);
    }
    if uses(Erf) { emit_erf_helper(true, out); }
    if uses(F32ToBf16Rn) || uses(F32ToBf16Trunc) || uses(PackBf16x2) {
        out.push_str(r#"inline ushort _mp_bf16_bits(float x, bool rn) {
    uint b = as_type<uint>(x);
    if ((b & 0x7fffffffu) > 0x7f800000u) return ushort((b >> 16u) | 0x40u);
    if (rn) b += 0x7fffu + ((b >> 16u) & 1u);
    return ushort(b >> 16u);
}
"#);
    }
    if uses(PackBf16x2) {
        out.push_str("inline uint _mp_pack_bf16(float2 v) { return uint(_mp_bf16_bits(v.x, true)) | (uint(_mp_bf16_bits(v.y, true)) << 16u); }\n");
    }
    if uses(UnpackBf16x2) {
        out.push_str("inline float2 _mp_unpack_bf16(uint u) { return as_type<float2>(uint2(u << 16u, u & 0xffff0000u)); }\n");
    }
    if uses(PackF4E2M1x2) {
        out.push_str(r#"inline uint _mp_pack_fp4_lane(float x) {
    uint b = as_type<uint>(x), a = b & 0x7fffffffu;
    uint mag = uint(a > 0x3e800000u) + uint(a >= 0x3f400000u)
             + uint(a > 0x3fa00000u) + uint(a >= 0x3fe00000u)
             + uint(a > 0x40200000u) + uint(a >= 0x40600000u) + uint(a > 0x40a00000u);
    return ((b >> 28u) & 8u) | mag;
}
inline uint _mp_pack_fp4(float2 v) { return _mp_pack_fp4_lane(v.x) | (_mp_pack_fp4_lane(v.y) << 4u); }
"#);
    }
    if uses(UnpackF4E2M1x2) {
        out.push_str(r#"inline float _mp_unpack_fp4_lane(uint nib) {
    uint mag = nib & 7u;
    uint b = mag == 0u ? 0u : (mag == 1u ? 0x3f000000u : ((mag + 252u) << 22u));
    return as_type<float>(((nib & 8u) << 28u) | b);
}
inline float2 _mp_unpack_fp4(uint u) { return float2(_mp_unpack_fp4_lane(u), _mp_unpack_fp4_lane(u >> 4u)); }
"#);
    }
    if uses(PackF8E4M3x2) {
        out.push_str(r#"inline uint _mp_pack_fp8_lane(float x) {
    uint b = as_type<uint>(x), a = b & 0x7fffffffu, sign = (b >> 24u) & 128u;
    if (a > 0x7f800000u) return sign | 127u;
    if (a >= 0x43e00000u) return sign | 126u;
    if (a <= 0x3a800000u) return sign;
    if (a < 0x3c800000u) {
        uint significand = (a & 0x7fffffu) | 0x800000u;
        uint shift = 141u - (a >> 23u);
        uint bias = ((1u << (shift - 1u)) - 1u) + ((significand >> shift) & 1u);
        return sign | ((significand + bias) >> shift);
    }
    uint rounded = a + 0x7ffffu + ((a >> 20u) & 1u);
    return sign | ((rounded >> 20u) - 960u);
}
inline uint _mp_pack_fp8(float2 v) { return _mp_pack_fp8_lane(v.x) | (_mp_pack_fp8_lane(v.y) << 8u); }
"#);
    }
    if uses(UnpackF8E4M3x2) {
        out.push_str(r#"inline float _mp_unpack_fp8_lane(uint code) {
    uint mag = code & 127u;
    uint b = mag < 8u ? as_type<uint>(float(mag) * 0x1p-9f)
             : (mag == 127u ? 0x7fc00000u : ((mag + 960u) << 20u));
    return as_type<float>(((code & 128u) << 24u) | b);
}
inline float2 _mp_unpack_fp8(uint u) { return float2(_mp_unpack_fp8_lane(u), _mp_unpack_fp8_lane(u >> 8u)); }
"#);
    }
    if uses(AtomicCas) {
        out.push_str(r#"template<typename P, typename T>
inline T _mp_atomic_cas(P p, T expected, T desired) {
    T cur = expected;
    while (!atomic_compare_exchange_weak_explicit(p, &cur, desired, memory_order_relaxed, memory_order_relaxed)
           && cur == expected) {}
    return cur;
}
"#);
    }
    if uses(AsyncCopy8) || uses(AsyncCopy16) {
        out.push_str(r#"template<uint bytes>
inline void _mp_async_copy(threadgroup uchar* dst, ulong dst_off, const device uchar* src, ulong src_off, uint live) {
    for (uint i = 0u; i < bytes; ++i) dst[dst_off + i] = i < live ? src[src_off + i] : 0;
}
"#);
    }
}

fn emit_erf_helper(metal: bool, out: &mut String) {
    let (sig, to_u32, to_f32, fma, exp) = if metal {
        ("inline float _mp_erf(float x)", "as_type<uint>", "as_type<float>", "fma", "precise::exp")
    } else {
        ("float _mp_erf(float x)", "asuint", "asfloat", "mad", "exp")
    };
    writeln!(out, "{sig} {{\n    uint bits = {to_u32}(x);\n    uint mag = bits & 0x7fffffffu;\n    if (mag > 0x7f800000u) return x;\n    float a = {to_f32}(mag);\n    float y = 1.0f;").ok();
    for (condition, var, coeff, result) in [
        ("if (a < 1.0f)", format!("{fma}(a, a, -0.5f)"), ERF_SMALL, format!("{fma}(a, p, a)")),
        ("else if (a < 4.0f)", "1.0f / (1.0f + a) - 0.35f".into(), ERF_TAIL, format!("{fma}(-{exp}(-a * a), p, 1.0f)")),
    ] {
        writeln!(out, "    {condition} {{\n        float t = {var};\n        float p = {:?}f;", coeff[6]).ok();
        for c in coeff[..6].iter().rev() {
            writeln!(out, "        p = {fma}(p, t, {c:?}f);").ok();
        }
        writeln!(out, "        y = {result};\n    }}").ok();
    }
    writeln!(out, "    return {to_f32}({to_u32}(y) | (bits & 0x80000000u));\n}}").ok();
}

/// Raw-buffer helpers also serve draw shaders; half stores preserve the
/// neighbouring half with compare/exchange (two invocations may share a word).
pub fn hlsl_buffer_declaration(cx: &TextCx, b: &ComputeBufferBinding, out: &mut String) {
    let name = cx.plain_global_name(b.global);
    writeln!(out, "{}ByteAddressBuffer {name} : register({}{});", if b.writable { "RW" } else { "" }, if b.writable { "u" } else { "t" }, b.index).ok();
    if b.scalar == IrScalar::F16 {
        writeln!(out, "float _mp_load_half_{name}(uint off) {{ return f16tof32(({name}.Load(off & ~3u) >> ((off & 2u)*8u)) & 65535u); }}").ok();
        if b.writable {
            writeln!(out, "void _mp_store_half_{name}(uint off, float value) {{ uint shift = (off & 2u)*8u; uint mask = 65535u << shift; uint bits = f32tof16(value) << shift; uint expected = {name}.Load(off & ~3u); uint old; [allow_uav_condition] while (true) {{ {name}.InterlockedCompareExchange(off & ~3u, expected, (expected & ~mask) | bits, old); if (old == expected) break; expected = old; }} }}").ok();
        }
    }
    if b.writable && matches!(b.scalar, IrScalar::U32 | IrScalar::I32) {
        let ty = if b.scalar == IrScalar::I32 { "int" } else { "uint" };
        let result = if b.scalar == IrScalar::I32 { "asint(old)" } else { "old" };
        writeln!(out, "{ty} _mp_atomic_{name}(uint off, {ty} value) {{ uint old; {name}.InterlockedAdd(off, asuint(value), old); return {result}; }}").ok();
        // Typed values pick the signed or unsigned compare.
        for op in ["Min", "Max"] {
            let lower = op.to_lowercase();
            writeln!(out, "{ty} _mp_atomic_{lower}_{name}(uint off, {ty} value) {{ {ty} old; {name}.Interlocked{op}(off, value, old); return old; }}").ok();
        }
        writeln!(out, "{ty} _mp_atomic_sub_{name}(uint off, {ty} value) {{ uint old; {name}.InterlockedAdd(off, 0u - asuint(value), old); return {result}; }}").ok();
        for (lower, op) in [("and", "And"), ("or", "Or"), ("xor", "Xor"), ("exch", "Exchange")] {
            writeln!(out, "{ty} _mp_atomic_{lower}_{name}(uint off, {ty} value) {{ uint old; {name}.Interlocked{op}(off, asuint(value), old); return {result}; }}").ok();
        }
        writeln!(out, "{ty} _mp_atomic_load_{name}(uint off) {{ uint old; {name}.InterlockedOr(off, 0u, old); return {result}; }}").ok();
        writeln!(out, "void _mp_atomic_store_{name}(uint off, {ty} value) {{ uint old; {name}.InterlockedExchange(off, asuint(value), old); }}").ok();
        writeln!(out, "{ty} _mp_atomic_cas_{name}(uint off, {ty} expected, {ty} desired) {{ uint old; {name}.InterlockedCompareExchange(off, asuint(expected), asuint(desired), old); return {result}; }}").ok();
    }
}
