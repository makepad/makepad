#![forbid(unsafe_code)]

//! GLSL ES 1.00 / 3.00 type resolution, std140 layout reflection, interface
//! matching (attributes, varyings, MRT outputs, loose uniforms, UBOs, samplers),
//! and static resource cap validation.

use std::collections::{BTreeMap, HashMap};

use makepad_shader::shader_ir::{round_up, IrInterp};
use makepad_shader::shader_output::TextureType;
use makepad_web_types::{
    GpuError, GpuShaderVarType, WebGlActiveAttrib, WebGlActiveUniform, WebGlActiveUniformBlock,
    WebGlProgramReflection, WebGlShaderVersion,
};

use crate::glsl_ast::*;
use crate::ShaderCompileLimits;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GlslSamplerKind {
    S2d, SCube, S3d, S2dArray, S2dShadow, SCubeShadow, S2dArrayShadow,
    IS2d, US2d, IS3d, US3d, IS2dArray, US2dArray,
}

impl GlslSamplerKind {
    pub fn texture_type(self) -> TextureType {
        match self {
            Self::S2d | Self::IS2d | Self::US2d => TextureType::Texture2d,
            Self::SCube | Self::SCubeShadow => TextureType::TextureCube,
            Self::S3d | Self::IS3d | Self::US3d => TextureType::Texture3d,
            Self::S2dArray | Self::IS2dArray | Self::US2dArray => TextureType::Texture2dArray,
            Self::S2dShadow => TextureType::TextureDepth,
            Self::S2dArrayShadow => TextureType::TextureDepthArray,
        }
    }

    pub fn is_shadow(self) -> bool {
        matches!(self, Self::S2dShadow | Self::SCubeShadow | Self::S2dArrayShadow)
    }

    pub fn var_type(self) -> GpuShaderVarType {
        match self {
            Self::S2d => GpuShaderVarType::Sampler2d, Self::SCube => GpuShaderVarType::SamplerCube,
            Self::S3d => GpuShaderVarType::Sampler3d, Self::S2dArray => GpuShaderVarType::Sampler2dArray,
            Self::S2dShadow => GpuShaderVarType::Sampler2dShadow, Self::SCubeShadow => GpuShaderVarType::SamplerCubeShadow,
            Self::S2dArrayShadow => GpuShaderVarType::Sampler2dArrayShadow, Self::IS2d => GpuShaderVarType::ISampler2d,
            Self::US2d => GpuShaderVarType::USampler2d, Self::IS3d => GpuShaderVarType::ISampler3d,
            Self::US3d => GpuShaderVarType::USampler3d, Self::IS2dArray => GpuShaderVarType::ISampler2dArray,
            Self::US2dArray => GpuShaderVarType::USampler2dArray,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GlslType {
    Void, Bool, Int, Uint, Float,
    Vec(u8), IVec(u8), UVec(u8), BVec(u8), Mat(u8, u8),
    Sampler(GlslSamplerKind), Struct(usize), Array(Box<GlslType>, u32),
}

impl GlslType {
    pub fn to_var_type(&self) -> Option<GpuShaderVarType> {
        Some(match self {
            Self::Bool => GpuShaderVarType::Bool, Self::Int => GpuShaderVarType::Int,
            Self::Uint => GpuShaderVarType::Uint, Self::Float => GpuShaderVarType::Float,
            Self::Vec(2) => GpuShaderVarType::Vec2, Self::Vec(3) => GpuShaderVarType::Vec3, Self::Vec(4) => GpuShaderVarType::Vec4,
            Self::IVec(2) => GpuShaderVarType::IVec2, Self::IVec(3) => GpuShaderVarType::IVec3, Self::IVec(4) => GpuShaderVarType::IVec4,
            Self::UVec(2) => GpuShaderVarType::UVec2, Self::UVec(3) => GpuShaderVarType::UVec3, Self::UVec(4) => GpuShaderVarType::UVec4,
            Self::BVec(2) => GpuShaderVarType::BVec2, Self::BVec(3) => GpuShaderVarType::BVec3, Self::BVec(4) => GpuShaderVarType::BVec4,
            Self::Mat(2, 2) => GpuShaderVarType::Mat2, Self::Mat(3, 3) => GpuShaderVarType::Mat3, Self::Mat(4, 4) => GpuShaderVarType::Mat4,
            Self::Mat(2, 3) => GpuShaderVarType::Mat2x3, Self::Mat(2, 4) => GpuShaderVarType::Mat2x4,
            Self::Mat(3, 2) => GpuShaderVarType::Mat3x2, Self::Mat(3, 4) => GpuShaderVarType::Mat3x4,
            Self::Mat(4, 2) => GpuShaderVarType::Mat4x2, Self::Mat(4, 3) => GpuShaderVarType::Mat4x3,
            Self::Sampler(k) => k.var_type(),
            _ => return None,
        })
    }

    pub fn is_sampler(&self) -> bool {
        match self {
            Self::Sampler(_) => true,
            Self::Array(e, _) => e.is_sampler(),
            _ => false,
        }
    }

    pub fn is_int_or_uint(&self) -> bool {
        matches!(self, Self::Int | Self::Uint | Self::IVec(_) | Self::UVec(_))
    }

    pub fn attrib_slots(&self) -> u32 {
        match self {
            Self::Mat(c, _) => *c as u32,
            Self::Array(e, n) => e.attrib_slots() * (*n).max(1),
            _ => 1,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CheckedStruct { pub name: String, pub fields: Vec<(String, GlslType)> }
#[derive(Clone, Debug)]
pub struct CheckedAttrib { pub name: String, pub location: u32, pub ty: GlslType }
#[derive(Clone, Debug)]
pub struct CheckedVarying { pub name: String, pub location: u32, pub ty: GlslType, pub interp: IrInterp }
#[derive(Clone, Debug)]
pub struct CheckedFragOutput { pub name: String, pub location: u32, pub ty: GlslType }
#[derive(Clone, Debug)]
pub struct CheckedLooseUniform { pub name: String, pub field_idx: u32, pub ty: GlslType, pub byte_offset: u32 }
#[derive(Clone, Debug)]
pub struct CheckedSampler { pub name: String, pub slot: u32, pub kind: GlslSamplerKind, pub array_len: u32 }
#[derive(Clone, Debug)]
pub struct CheckedUbo {
    pub block_name: String, pub instance_name: Option<String>, pub ubo_slot: u32,
    pub struct_idx: usize, pub fields: Vec<(String, GlslType, u32)>, pub byte_size: u32,
    pub referenced_by_vertex: bool, pub referenced_by_fragment: bool,
}

#[derive(Clone, Debug)]
pub struct CheckedGlslProgram {
    pub version: WebGlShaderVersion,
    pub structs: Vec<CheckedStruct>,
    pub struct_map: HashMap<String, usize>,
    pub attributes: Vec<CheckedAttrib>,
    pub varyings: Vec<CheckedVarying>,
    pub frag_outputs: Vec<CheckedFragOutput>,
    pub uses_frag_color: bool,
    pub uses_frag_data: bool,
    pub uses_frag_depth: bool,
    pub uses_front_facing: bool,
    pub uses_point_size: bool,
    pub uses_point_coord: bool,
    pub uses_vertex_id: bool,
    pub uses_instance_id: bool,
    pub loose_uniforms: Vec<CheckedLooseUniform>,
    pub rt_field_idx: u32,
    pub frag_y_field_idx: u32,
    pub samplers: Vec<CheckedSampler>,
    pub ubos: Vec<CheckedUbo>,
    pub vs_consts: HashMap<String, i64>,
    pub fs_consts: HashMap<String, i64>,
    pub vertex: GlslUnit,
    pub fragment: GlslUnit,
    pub reflection: WebGlProgramReflection,
}

pub fn check_glsl_program(
    version: WebGlShaderVersion,
    vertex: GlslUnit,
    fragment: GlslUnit,
    explicit_attribs: &[(String, u32)],
    limits: &ShaderCompileLimits,
) -> Result<CheckedGlslProgram, GpuError> {
    let mut structs: Vec<CheckedStruct> = Vec::new();
    let mut struct_map: HashMap<String, usize> = HashMap::new();
    let mut vs_consts: HashMap<String, i64> = HashMap::new();
    let mut fs_consts: HashMap<String, i64> = HashMap::new();

    collect_consts(&vertex, &mut vs_consts);
    collect_consts(&fragment, &mut fs_consts);

    collect_structs(&vertex, &vs_consts, &mut structs, &mut struct_map, limits)?;
    collect_structs(&fragment, &fs_consts, &mut structs, &mut struct_map, limits)?;

    // Attributes (vertex `attribute` or `in`)
    let mut explicit_map: HashMap<&str, u32> = HashMap::new();
    for (n, loc) in explicit_attribs {
        explicit_map.insert(n.as_str(), *loc);
    }
    let mut used_attrib_locs = [false; 32];
    let mut raw_attribs: Vec<(String, Option<u32>, GlslType)> = Vec::new();
    for d in &vertex.decls {
        if let GlslDecl::GlobalVar(v) = d {
            if matches!(v.qualifiers.storage, GlslStorage::Attribute | GlslStorage::In) {
                let ty = resolve_type_spec(&v.ty, &struct_map, &vs_consts)?;
                let explicit = v.qualifiers.location.or_else(|| explicit_map.get(v.name.as_str()).copied());
                if let Some(loc) = explicit {
                    for s in 0..ty.attrib_slots() {
                        if ((loc + s) as usize) < used_attrib_locs.len() {
                            used_attrib_locs[(loc + s) as usize] = true;
                        }
                    }
                }
                raw_attribs.push((v.name.clone(), explicit, ty));
            }
        }
    }
    let mut attributes = Vec::new();
    let mut refl_attribs = Vec::new();
    for (name, explicit, ty) in raw_attribs {
        let slots = ty.attrib_slots();
        let loc = match explicit {
            Some(l) => l,
            None => find_free_slots(&mut used_attrib_locs, slots)?,
        };
        let var_type = ty.to_var_type().unwrap_or(GpuShaderVarType::Vec4);
        refl_attribs.push(WebGlActiveAttrib { name: name.clone(), location: loc, var_type, size: 1 });
        attributes.push(CheckedAttrib { name, location: loc, ty });
    }

    // Varyings (vertex `varying`/`out` matched with fragment `varying`/`in`)
    let mut vs_outs: Vec<(String, GlslType, IrInterp, Option<u32>)> = Vec::new();
    for d in &vertex.decls {
        if let GlslDecl::GlobalVar(v) = d {
            if matches!(v.qualifiers.storage, GlslStorage::Varying | GlslStorage::Out) {
                let ty = resolve_type_spec(&v.ty, &struct_map, &vs_consts)?;
                let interp = if v.qualifiers.interp == GlslInterpQual::Flat || ty.is_int_or_uint() {
                    IrInterp::Flat
                } else {
                    IrInterp::Perspective
                };
                vs_outs.push((v.name.clone(), ty, interp, v.qualifiers.location));
            }
        }
    }
    let mut fs_ins: HashMap<String, (GlslType, IrInterp, Option<u32>)> = HashMap::new();
    for d in &fragment.decls {
        if let GlslDecl::GlobalVar(v) = d {
            if matches!(v.qualifiers.storage, GlslStorage::Varying | GlslStorage::In) {
                let ty = resolve_type_spec(&v.ty, &struct_map, &fs_consts)?;
                let interp = if v.qualifiers.interp == GlslInterpQual::Flat || ty.is_int_or_uint() {
                    IrInterp::Flat
                } else {
                    IrInterp::Perspective
                };
                fs_ins.insert(v.name.clone(), (ty, interp, v.qualifiers.location));
            }
        }
    }
    let mut varyings = Vec::new();
    let mut used_var_locs = [false; 64];
    for (name, ty, interp, loc) in vs_outs {
        let f_loc = fs_ins.get(&name).and_then(|x| x.2);
        let interp = if fs_ins.get(&name).is_some_and(|x| x.1 == IrInterp::Flat) {
            IrInterp::Flat
        } else {
            interp
        };
        let slots = ty.attrib_slots();
        let location = match loc.or(f_loc) {
            Some(l) => {
                for s in 0..slots {
                    if ((l + s) as usize) < used_var_locs.len() { used_var_locs[(l + s) as usize] = true; }
                }
                l
            }
            None => find_free_slots(&mut used_var_locs, slots)?,
        };
        varyings.push(CheckedVarying { name, location, ty, interp });
    }
    for (name, (ty, interp, loc)) in fs_ins {
        if !varyings.iter().any(|v| v.name == name) {
            let slots = ty.attrib_slots();
            let location = match loc {
                Some(l) => l,
                None => find_free_slots(&mut used_var_locs, slots)?,
            };
            varyings.push(CheckedVarying { name, location, ty, interp });
        }
    }

    // Fragment outputs & builtin usage scan
    let mut frag_outputs = Vec::new();
    for d in &fragment.decls {
        if let GlslDecl::GlobalVar(v) = d {
            if v.qualifiers.storage == GlslStorage::Out {
                let ty = resolve_type_spec(&v.ty, &struct_map, &fs_consts)?;
                let loc = v.qualifiers.location.unwrap_or(frag_outputs.len() as u32);
                frag_outputs.push(CheckedFragOutput { name: v.name.clone(), location: loc, ty });
            }
        }
    }
    let vs_idents = collect_unit_idents(&vertex);
    let fs_idents = collect_unit_idents(&fragment);
    let uses_frag_color = fs_idents.contains(&"gl_FragColor");
    let uses_frag_data = fs_idents.contains(&"gl_FragData");
    let uses_frag_depth = fs_idents.contains(&"gl_FragDepth") || fs_idents.contains(&"gl_FragDepthEXT");
    let uses_front_facing = fs_idents.contains(&"gl_FrontFacing");
    let uses_point_size = vs_idents.contains(&"gl_PointSize");
    let uses_point_coord = fs_idents.contains(&"gl_PointCoord");
    let uses_vertex_id = vs_idents.contains(&"gl_VertexID");
    let uses_instance_id = vs_idents.contains(&"gl_InstanceID");

    if frag_outputs.is_empty() {
        if uses_frag_data {
            for i in 0..4u32 {
                frag_outputs.push(CheckedFragOutput {
                    name: format!("gl_FragData_{i}"),
                    location: i,
                    ty: GlslType::Vec(4),
                });
            }
        } else {
            frag_outputs.push(CheckedFragOutput {
                name: "gl_FragColor".to_string(),
                location: 0,
                ty: GlslType::Vec(4),
            });
        }
    }

    // Loose uniforms & samplers merged across vertex + fragment
    let mut uniform_order: Vec<(String, GlslType)> = Vec::new();
    let mut uniform_seen: HashMap<String, GlslType> = HashMap::new();
    for (unit, consts) in [(&vertex, &vs_consts), (&fragment, &fs_consts)] {
        for d in &unit.decls {
            if let GlslDecl::GlobalVar(v) = d {
                if v.qualifiers.storage == GlslStorage::Uniform {
                    let ty = resolve_type_spec(&v.ty, &struct_map, consts)?;
                    if let Some(prev) = uniform_seen.get(&v.name) {
                        if prev != &ty {
                            return Err(GpuError::ShaderCompile(format!(
                                "uniform '{}' has mismatched types between vertex and fragment stages",
                                v.name
                            )));
                        }
                    } else {
                        uniform_seen.insert(v.name.clone(), ty.clone());
                        uniform_order.push((v.name.clone(), ty));
                    }
                }
            }
        }
    }

    let mut samplers = Vec::new();
    let mut loose_uniforms = Vec::new();
    let mut refl_uniforms = Vec::new();
    let mut next_loc = 0i32;
    let mut next_sampler_slot = 0u32;
    let mut ubo_cursor = 0u32;

    for (name, ty) in uniform_order {
        if ty.is_sampler() {
            let (kind, count) = match &ty {
                GlslType::Sampler(k) => (*k, 1u32),
                GlslType::Array(elem, n) => match elem.as_ref() {
                    GlslType::Sampler(k) => (*k, (*n).max(1)),
                    _ => unreachable!(),
                },
                _ => unreachable!(),
            };
            let slot = next_sampler_slot;
            next_sampler_slot += count;
            let refl_name = if count > 1 { format!("{name}[0]") } else { name.clone() };
            refl_uniforms.push(WebGlActiveUniform {
                name: refl_name,
                location: next_loc,
                var_type: kind.var_type(),
                size: count,
                byte_offset: 0,
                array_stride: 0,
                matrix_stride: 0,
                block_index: -1,
                sampler_slot: Some(slot),
            });
            next_loc += count as i32;
            samplers.push(CheckedSampler { name, slot, kind, array_len: count });
        } else {
            let (sz, al) = std140_layout(&ty, &structs);
            ubo_cursor = round_up(ubo_cursor, al);
            let field_idx = loose_uniforms.len() as u32;
            reflect_uniform_members(
                &name,
                &ty,
                ubo_cursor,
                -1,
                &structs,
                &mut next_loc,
                &mut refl_uniforms,
            );
            loose_uniforms.push(CheckedLooseUniform {
                name,
                field_idx,
                ty,
                byte_offset: ubo_cursor,
            });
            ubo_cursor += sz;
        }
    }

    // Hidden WebGL coordinate-remap uniforms inside MpWebGlUniforms
    ubo_cursor = round_up(ubo_cursor, 16);
    let rt_offset = ubo_cursor;
    let rt_field_idx = loose_uniforms.len() as u32;
    loose_uniforms.push(CheckedLooseUniform {
        name: "_wgl_rt".to_string(),
        field_idx: rt_field_idx,
        ty: GlslType::Vec(4),
        byte_offset: rt_offset,
    });
    ubo_cursor += 16;

    ubo_cursor = round_up(ubo_cursor, 8);
    let frag_y_offset = ubo_cursor;
    let frag_y_field_idx = loose_uniforms.len() as u32;
    loose_uniforms.push(CheckedLooseUniform {
        name: "_wgl_frag_y".to_string(),
        field_idx: frag_y_field_idx,
        ty: GlslType::Vec(2),
        byte_offset: frag_y_offset,
    });
    ubo_cursor += 8;
    let default_uniform_block_bytes = round_up(ubo_cursor, 16);

    // Named UBO blocks (ES 3.00)
    let mut ubo_map: BTreeMap<String, usize> = BTreeMap::new();
    let mut ubos: Vec<CheckedUbo> = Vec::new();
    let mut refl_blocks: Vec<WebGlActiveUniformBlock> = Vec::new();
    for (is_vs, unit, consts) in [(true, &vertex, &vs_consts), (false, &fragment, &fs_consts)] {
        for d in &unit.decls {
            if let GlslDecl::UniformBlock(ub) = d {
                if let Some(&idx) = ubo_map.get(&ub.block_name) {
                    if is_vs {
                        ubos[idx].referenced_by_vertex = true;
                        refl_blocks[idx].referenced_by_vertex = true;
                    } else {
                        ubos[idx].referenced_by_fragment = true;
                        refl_blocks[idx].referenced_by_fragment = true;
                    }
                    continue;
                }
                if ub.fields.len() > limits.max_struct_fields {
                    return Err(GpuError::ShaderCompile(format!(
                        "uniform block '{}' exceeds max_struct_fields ({})",
                        ub.block_name, limits.max_struct_fields
                    )));
                }
                let mut fields_ty = Vec::new();
                let mut fields_off = Vec::new();
                let mut off = 0u32;
                let mut active_indices = Vec::new();
                let block_idx = ubos.len() as u32;
                for f in &ub.fields {
                    let fty = resolve_type_spec(&f.ty, &struct_map, consts)?;
                    let (sz, al) = std140_layout(&fty, &structs);
                    off = round_up(off, al);
                    let start_idx = refl_uniforms.len();
                    let prefix = match &ub.instance_name {
                        Some(_) => format!("{}.{}", ub.block_name, f.name),
                        None => f.name.clone(),
                    };
                    let mut dummy_loc = -1;
                    reflect_uniform_members(
                        &prefix,
                        &fty,
                        off,
                        block_idx as i32,
                        &structs,
                        &mut dummy_loc,
                        &mut refl_uniforms,
                    );
                    for ui in start_idx..refl_uniforms.len() {
                        active_indices.push(ui as u32);
                    }
                    fields_ty.push((f.name.clone(), fty.clone()));
                    fields_off.push((f.name.clone(), fty, off));
                    off += sz;
                }
                let byte_size = round_up(off.max(16), 16);
                let struct_idx = structs.len();
                let sname = format!("_wgl_ubo_{}", ub.block_name);
                structs.push(CheckedStruct { name: sname.clone(), fields: fields_ty });
                struct_map.insert(sname, struct_idx);
                let ubo_slot = ub.binding.unwrap_or(block_idx);
                ubo_map.insert(ub.block_name.clone(), block_idx as usize);
                ubos.push(CheckedUbo {
                    block_name: ub.block_name.clone(),
                    instance_name: ub.instance_name.clone(),
                    ubo_slot,
                    struct_idx,
                    fields: fields_off,
                    byte_size,
                    referenced_by_vertex: is_vs,
                    referenced_by_fragment: !is_vs,
                });
                refl_blocks.push(WebGlActiveUniformBlock {
                    name: ub.block_name.clone(),
                    index: block_idx,
                    byte_size,
                    ubo_slot,
                    active_uniform_indices: active_indices,
                    referenced_by_vertex: is_vs,
                    referenced_by_fragment: !is_vs,
                });
            }
        }
    }

    // Validate local array & private memory caps across functions
    validate_function_memory(&vertex, &struct_map, &structs, &vs_consts, limits)?;
    validate_function_memory(&fragment, &struct_map, &structs, &fs_consts, limits)?;

    let reflection = WebGlProgramReflection {
        version,
        attributes: refl_attribs,
        uniforms: refl_uniforms,
        uniform_blocks: refl_blocks,
        default_uniform_block_bytes,
        rt_uniform_offset: Some(rt_offset),
        frag_y_uniform_offset: Some(frag_y_offset),
        info_log: String::new(),
    };

    Ok(CheckedGlslProgram {
        version,
        structs,
        struct_map,
        attributes,
        varyings,
        frag_outputs,
        uses_frag_color,
        uses_frag_data,
        uses_frag_depth,
        uses_front_facing,
        uses_point_size,
        uses_point_coord,
        uses_vertex_id,
        uses_instance_id,
        loose_uniforms,
        rt_field_idx,
        frag_y_field_idx,
        samplers,
        ubos,
        vs_consts,
        fs_consts,
        vertex,
        fragment,
        reflection,
    })
}

fn find_free_slots(used: &mut [bool], count: u32) -> Result<u32, GpuError> {
    let count = count.max(1) as usize;
    'outer: for start in 0..=used.len().saturating_sub(count) {
        for k in 0..count {
            if used[start + k] {
                continue 'outer;
            }
        }
        for k in 0..count {
            used[start + k] = true;
        }
        return Ok(start as u32);
    }
    Err(GpuError::ShaderCompile("shader exceeds maximum attribute/varying slots".into()))
}

fn collect_consts(unit: &GlslUnit, out: &mut HashMap<String, i64>) {
    for d in &unit.decls {
        if let GlslDecl::GlobalVar(v) = d {
            if v.qualifiers.is_const {
                if let Some(init) = &v.init {
                    if let Some(val) = eval_const_i64(init, out) {
                        out.insert(v.name.clone(), val);
                    }
                }
            }
        }
    }
}

pub fn eval_const_i64(expr: &GlslExpr, consts: &HashMap<String, i64>) -> Option<i64> {
    match &expr.kind {
        GlslExprKind::IntLit(v) => Some(*v),
        GlslExprKind::UintLit(v) => Some(*v as i64),
        GlslExprKind::BoolLit(b) => Some(i64::from(*b)),
        GlslExprKind::Ident(n) => consts.get(n).copied(),
        GlslExprKind::Unary(op, inner) => {
            let v = eval_const_i64(inner, consts)?;
            match op {
                GlslUnaryOp::Pos => Some(v),
                GlslUnaryOp::Neg => Some(v.wrapping_neg()),
                GlslUnaryOp::Not => Some(i64::from(v == 0)),
                GlslUnaryOp::BitNot => Some(!v),
                _ => None,
            }
        }
        GlslExprKind::Binary(op, l, r) => {
            let a = eval_const_i64(l, consts)?;
            let b = eval_const_i64(r, consts)?;
            Some(match op {
                GlslBinOp::Add => a.wrapping_add(b),
                GlslBinOp::Sub => a.wrapping_sub(b),
                GlslBinOp::Mul => a.wrapping_mul(b),
                GlslBinOp::Div if b != 0 => a.wrapping_div(b),
                GlslBinOp::Rem if b != 0 => a.wrapping_rem(b),
                GlslBinOp::Shl => a.wrapping_shl(b as u32),
                GlslBinOp::Shr => a.wrapping_shr(b as u32),
                GlslBinOp::BitAnd => a & b,
                GlslBinOp::BitOr => a | b,
                GlslBinOp::BitXor => a ^ b,
                GlslBinOp::Lt => i64::from(a < b),
                GlslBinOp::Le => i64::from(a <= b),
                GlslBinOp::Gt => i64::from(a > b),
                GlslBinOp::Ge => i64::from(a >= b),
                GlslBinOp::Eq => i64::from(a == b),
                GlslBinOp::Ne => i64::from(a != b),
                GlslBinOp::And => i64::from(a != 0 && b != 0),
                GlslBinOp::Or => i64::from(a != 0 || b != 0),
                GlslBinOp::Xor => i64::from((a != 0) != (b != 0)),
                _ => return None,
            })
        }
        GlslExprKind::Ternary(c, t, f) => {
            let cv = eval_const_i64(c, consts)?;
            if cv != 0 { eval_const_i64(t, consts) } else { eval_const_i64(f, consts) }
        }
        GlslExprKind::Call { callee, args } if args.len() == 1 && matches!(callee.as_str(), "int" | "uint") => {
            eval_const_i64(&args[0], consts)
        }
        _ => None,
    }
}

fn collect_structs(
    unit: &GlslUnit,
    consts: &HashMap<String, i64>,
    structs: &mut Vec<CheckedStruct>,
    struct_map: &mut HashMap<String, usize>,
    limits: &ShaderCompileLimits,
) -> Result<(), GpuError> {
    for d in &unit.decls {
        if let GlslDecl::StructDef(sd) = d {
            if struct_map.contains_key(&sd.name) {
                continue;
            }
            if sd.fields.len() > limits.max_struct_fields {
                return Err(GpuError::ShaderCompile(format!(
                    "struct '{}' has {} fields, exceeding limit {}",
                    sd.name,
                    sd.fields.len(),
                    limits.max_struct_fields
                )));
            }
            let mut fields = Vec::with_capacity(sd.fields.len());
            for f in &sd.fields {
                let fty = resolve_type_spec(&f.ty, struct_map, consts)?;
                fields.push((f.name.clone(), fty));
            }
            let idx = structs.len();
            structs.push(CheckedStruct { name: sd.name.clone(), fields });
            struct_map.insert(sd.name.clone(), idx);
        }
    }
    Ok(())
}

pub fn resolve_base_type(base: &GlslBaseType, struct_map: &HashMap<String, usize>) -> Result<GlslType, GpuError> {
    Ok(match base {
        GlslBaseType::Void => GlslType::Void,
        GlslBaseType::Bool => GlslType::Bool,
        GlslBaseType::Int => GlslType::Int,
        GlslBaseType::Uint => GlslType::Uint,
        GlslBaseType::Float => GlslType::Float,
        GlslBaseType::Vec(n) => GlslType::Vec(*n),
        GlslBaseType::IVec(n) => GlslType::IVec(*n),
        GlslBaseType::UVec(n) => GlslType::UVec(*n),
        GlslBaseType::BVec(n) => GlslType::BVec(*n),
        GlslBaseType::Mat(c, r) => GlslType::Mat(*c, *r),
        GlslBaseType::Sampler2d => GlslType::Sampler(GlslSamplerKind::S2d),
        GlslBaseType::SamplerCube => GlslType::Sampler(GlslSamplerKind::SCube),
        GlslBaseType::Sampler3d => GlslType::Sampler(GlslSamplerKind::S3d),
        GlslBaseType::Sampler2dArray => GlslType::Sampler(GlslSamplerKind::S2dArray),
        GlslBaseType::Sampler2dShadow => GlslType::Sampler(GlslSamplerKind::S2dShadow),
        GlslBaseType::SamplerCubeShadow => GlslType::Sampler(GlslSamplerKind::SCubeShadow),
        GlslBaseType::Sampler2dArrayShadow => GlslType::Sampler(GlslSamplerKind::S2dArrayShadow),
        GlslBaseType::ISampler2d => GlslType::Sampler(GlslSamplerKind::IS2d),
        GlslBaseType::USampler2d => GlslType::Sampler(GlslSamplerKind::US2d),
        GlslBaseType::ISampler3d => GlslType::Sampler(GlslSamplerKind::IS3d),
        GlslBaseType::USampler3d => GlslType::Sampler(GlslSamplerKind::US3d),
        GlslBaseType::ISampler2dArray => GlslType::Sampler(GlslSamplerKind::IS2dArray),
        GlslBaseType::USampler2dArray => GlslType::Sampler(GlslSamplerKind::US2dArray),
        GlslBaseType::Struct(name) => {
            let idx = *struct_map
                .get(name)
                .ok_or_else(|| GpuError::ShaderCompile(format!("unknown struct type '{name}'")))?;
            GlslType::Struct(idx)
        }
    })
}

pub fn resolve_type_spec(
    spec: &GlslTypeSpec,
    struct_map: &HashMap<String, usize>,
    consts: &HashMap<String, i64>,
) -> Result<GlslType, GpuError> {
    let base = resolve_base_type(&spec.base, struct_map)?;
    if let Some(len_expr) = &spec.array_len {
        let len = eval_const_i64(len_expr, consts).ok_or_else(|| {
            GpuError::ShaderCompile("GLSL array length must be a constant integer expression".into())
        })?;
        if len <= 0 || len > 4096 {
            return Err(GpuError::ShaderCompile(format!("invalid GLSL array length {len}")));
        }
        Ok(GlslType::Array(Box::new(base), len as u32))
    } else {
        Ok(base)
    }
}

pub fn std140_layout(ty: &GlslType, structs: &[CheckedStruct]) -> (u32, u32) {
    match ty {
        GlslType::Bool | GlslType::Int | GlslType::Uint | GlslType::Float => (4, 4),
        GlslType::Vec(2) | GlslType::IVec(2) | GlslType::UVec(2) | GlslType::BVec(2) => (8, 8),
        GlslType::Vec(3) | GlslType::IVec(3) | GlslType::UVec(3) | GlslType::BVec(3) => (12, 16),
        GlslType::Vec(4) | GlslType::IVec(4) | GlslType::UVec(4) | GlslType::BVec(4) => (16, 16),
        GlslType::Mat(c, _) => (*c as u32 * 16, 16),
        GlslType::Array(elem, n) => {
            let (es, ea) = std140_layout(elem, structs);
            let align = ea.max(16);
            let stride = round_up(es, align);
            (stride * (*n).max(1), align)
        }
        GlslType::Struct(idx) => {
            let mut off = 0u32;
            let mut align = 16u32;
            for (_, ft) in &structs[*idx].fields {
                let (fs, fa) = std140_layout(ft, structs);
                off = round_up(off, fa);
                off += fs;
                align = align.max(fa);
            }
            (round_up(off.max(16), align), align)
        }
        _ => (4, 4),
    }
}

fn reflect_uniform_members(
    prefix: &str,
    ty: &GlslType,
    base_offset: u32,
    block_index: i32,
    structs: &[CheckedStruct],
    next_loc: &mut i32,
    out: &mut Vec<WebGlActiveUniform>,
) {
    match ty {
        GlslType::Struct(idx) => {
            let mut off = base_offset;
            for (fname, fty) in &structs[*idx].fields {
                let (fs, fa) = std140_layout(fty, structs);
                off = round_up(off, fa);
                let name = format!("{prefix}.{fname}");
                reflect_uniform_members(&name, fty, off, block_index, structs, next_loc, out);
                off += fs;
            }
        }
        GlslType::Array(elem, count) => {
            let (es, ea) = std140_layout(elem, structs);
            let stride = round_up(es, ea.max(16));
            if matches!(elem.as_ref(), GlslType::Struct(_) | GlslType::Array(..)) {
                for i in 0..*count {
                    let elem_name = format!("{prefix}[{i}]");
                    reflect_uniform_members(
                        &elem_name,
                        elem,
                        base_offset + i * stride,
                        block_index,
                        structs,
                        next_loc,
                        out,
                    );
                }
            } else if let Some(vt) = elem.to_var_type() {
                let loc = if block_index < 0 {
                    let l = *next_loc;
                    *next_loc += *count as i32;
                    l
                } else {
                    -1
                };
                let matrix_stride = if matches!(elem.as_ref(), GlslType::Mat(..)) { 16 } else { 0 };
                out.push(WebGlActiveUniform {
                    name: format!("{prefix}[0]"),
                    location: loc,
                    var_type: vt,
                    size: *count,
                    byte_offset: base_offset,
                    array_stride: stride,
                    matrix_stride,
                    block_index,
                    sampler_slot: None,
                });
            }
        }
        _ => {
            if let Some(vt) = ty.to_var_type() {
                let loc = if block_index < 0 {
                    let l = *next_loc;
                    *next_loc += 1;
                    l
                } else {
                    -1
                };
                let matrix_stride = if matches!(ty, GlslType::Mat(..)) { 16 } else { 0 };
                out.push(WebGlActiveUniform {
                    name: prefix.to_string(),
                    location: loc,
                    var_type: vt,
                    size: 1,
                    byte_offset: base_offset,
                    array_stride: 0,
                    matrix_stride,
                    block_index,
                    sampler_slot: None,
                });
            }
        }
    }
}

fn validate_function_memory(
    unit: &GlslUnit,
    struct_map: &HashMap<String, usize>,
    structs: &[CheckedStruct],
    consts: &HashMap<String, i64>,
    limits: &ShaderCompileLimits,
) -> Result<(), GpuError> {
    for d in &unit.decls {
        if let GlslDecl::Function(func) = d {
            if let Some(body) = &func.body {
                let mut total = 0usize;
                check_stmts_mem(body, struct_map, structs, consts, limits, &mut total)?;
            }
        }
    }
    Ok(())
}

fn check_stmts_mem(
    stmts: &[GlslStmt],
    struct_map: &HashMap<String, usize>,
    structs: &[CheckedStruct],
    consts: &HashMap<String, i64>,
    limits: &ShaderCompileLimits,
    total: &mut usize,
) -> Result<(), GpuError> {
    for s in stmts {
        match s {
            GlslStmt::VarDecl(vars) => {
                for v in vars {
                    if let Ok(ty) = resolve_type_spec(&v.ty, struct_map, consts) {
                        let (sz, _) = std140_layout(&ty, structs);
                        let sz = sz as usize;
                        if matches!(ty, GlslType::Array(..)) && sz > limits.max_local_array_bytes {
                            return Err(GpuError::ShaderCompile(format!(
                                "local array '{}' size {sz} exceeds limit {}",
                                v.name, limits.max_local_array_bytes
                            )));
                        }
                        *total = total.saturating_add(sz);
                        if *total > limits.max_private_memory_bytes {
                            return Err(GpuError::ShaderCompile(format!(
                                "function private memory {total} exceeds limit {}",
                                limits.max_private_memory_bytes
                            )));
                        }
                    }
                }
            }
            GlslStmt::Block(b) => check_stmts_mem(b, struct_map, structs, consts, limits, total)?,
            GlslStmt::If { then_br, else_br, .. } => {
                check_stmts_mem(std::slice::from_ref(then_br.as_ref()), struct_map, structs, consts, limits, total)?;
                if let Some(eb) = else_br { check_stmts_mem(std::slice::from_ref(eb.as_ref()), struct_map, structs, consts, limits, total)?; }
            }
            GlslStmt::For { init, body, .. } => {
                if let Some(i) = init { check_stmts_mem(std::slice::from_ref(i.as_ref()), struct_map, structs, consts, limits, total)?; }
                check_stmts_mem(std::slice::from_ref(body.as_ref()), struct_map, structs, consts, limits, total)?;
            }
            GlslStmt::While { body, .. } | GlslStmt::DoWhile { body, .. } => {
                check_stmts_mem(std::slice::from_ref(body.as_ref()), struct_map, structs, consts, limits, total)?;
            }
            GlslStmt::Switch { cases, .. } => {
                for c in cases { check_stmts_mem(&c.stmts, struct_map, structs, consts, limits, total)?; }
            }
            _ => {}
        }
    }
    Ok(())
}

fn collect_unit_idents(unit: &GlslUnit) -> Vec<&str> {
    let mut out = Vec::new();
    for d in &unit.decls {
        if let GlslDecl::Function(f) = d {
            if let Some(body) = &f.body { collect_stmt_idents(body, &mut out); }
        }
    }
    out
}

fn collect_stmt_idents<'a>(stmts: &'a [GlslStmt], out: &mut Vec<&'a str>) {
    for s in stmts {
        match s {
            GlslStmt::Block(b) => collect_stmt_idents(b, out),
            GlslStmt::VarDecl(vars) => {
                for v in vars { if let Some(e) = &v.init { collect_expr_idents(e, out); } }
            }
            GlslStmt::Expr(e) | GlslStmt::Return(Some(e)) => collect_expr_idents(e, out),
            GlslStmt::If { cond, then_br, else_br } => {
                collect_expr_idents(cond, out);
                collect_stmt_idents(std::slice::from_ref(then_br.as_ref()), out);
                if let Some(eb) = else_br { collect_stmt_idents(std::slice::from_ref(eb.as_ref()), out); }
            }
            GlslStmt::For { init, cond, step, body } => {
                if let Some(i) = init { collect_stmt_idents(std::slice::from_ref(i.as_ref()), out); }
                if let Some(c) = cond { collect_expr_idents(c, out); }
                if let Some(st) = step { collect_expr_idents(st, out); }
                collect_stmt_idents(std::slice::from_ref(body.as_ref()), out);
            }
            GlslStmt::While { cond, body } | GlslStmt::DoWhile { body, cond } => {
                collect_expr_idents(cond, out);
                collect_stmt_idents(std::slice::from_ref(body.as_ref()), out);
            }
            GlslStmt::Switch { expr, cases } => {
                collect_expr_idents(expr, out);
                for c in cases { collect_stmt_idents(&c.stmts, out); }
            }
            _ => {}
        }
    }
}

fn collect_expr_idents<'a>(expr: &'a GlslExpr, out: &mut Vec<&'a str>) {
    match &expr.kind {
        GlslExprKind::Ident(s) => out.push(s.as_str()),
        GlslExprKind::Unary(_, a) | GlslExprKind::Field(a, _) => collect_expr_idents(a, out),
        GlslExprKind::Binary(_, a, b) | GlslExprKind::Assign(_, a, b)
        | GlslExprKind::Comma(a, b) | GlslExprKind::Index(a, b) => {
            collect_expr_idents(a, out); collect_expr_idents(b, out);
        }
        GlslExprKind::Ternary(c, t, f) => {
            collect_expr_idents(c, out); collect_expr_idents(t, out); collect_expr_idents(f, out);
        }
        GlslExprKind::Call { args, .. } | GlslExprKind::ArrayCtor { args, .. } => {
            for a in args { collect_expr_idents(a, out); }
        }
        GlslExprKind::MethodCall { receiver, args, .. } => {
            collect_expr_idents(receiver, out);
            for a in args { collect_expr_idents(a, out); }
        }
        _ => {}
    }
}
