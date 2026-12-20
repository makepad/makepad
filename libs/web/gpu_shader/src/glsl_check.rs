#![forbid(unsafe_code)]

//! GLSL ES 1.00 / 3.00 type resolution, std140 layout reflection, interface
//! matching (attributes, varyings, MRT outputs, loose uniforms, UBOs, samplers),
//! and static resource cap validation.

use std::collections::{BTreeMap, HashMap};

use makepad_shader::shader_ir::{round_up, IrInterp, IrScalar};
use makepad_shader::shader_output::TextureType;
use makepad_web_types::{
    GpuError, GpuShaderVarType, WebGlActiveAttrib, WebGlActiveUniform, WebGlActiveUniformBlock,
    WebGlProgramReflection, WebGlShaderVersion,
};

use crate::glsl_ast::*;
pub use crate::glsl_check_reflect::{eval_const_i64, resolve_type_spec, std140_layout};
use crate::glsl_check_reflect::{
    collect_consts, collect_structs, collect_unit_idents, find_free_slots, reflect_uniform_members,
    std140_layout_checked, validate_function_memory,
};
use crate::emit::Sampling;
use crate::glsl_keywords::MAX_DRAW_BUFFERS;
use crate::glsl_raster::{RasterUse, CLIP_DISTANCE};
use crate::ShaderCompileLimits;

// Keep the lexer, the checked type and the reflected GPU type in agreement.
// The exhaustive resolution match also checks that no AST variant was omitted.
macro_rules! sampler_kinds {
    ($($kind:ident => $base:ident($name:literal, $version:literal, $texture:ident, $scalar:ident, $shadow:literal),)+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum GlslSamplerKind { $($kind,)+ }

        impl GlslSamplerKind {
            pub fn texture_type(self) -> TextureType {
                match self { $(Self::$kind => TextureType::$texture,)+ }
            }

            pub fn is_shadow(self) -> bool {
                match self { $(Self::$kind => $shadow,)+ }
            }

            pub fn sample_scalar(self) -> IrScalar {
                match self { $(Self::$kind => IrScalar::$scalar,)+ }
            }

            pub fn var_type(self) -> GpuShaderVarType {
                match self { $(Self::$kind => GpuShaderVarType::$base,)+ }
            }
        }

        impl GlslBaseType {
            pub(crate) fn sampler_constructor(name: &str, es3: bool) -> Option<Self> {
                match name {
                    $($name if es3 || $version == 100 => Some(Self::$base),)+
                    _ => None,
                }
            }

            pub(crate) fn sampler_kind(&self) -> Option<GlslSamplerKind> {
                match self {
                    $(Self::$base => Some(GlslSamplerKind::$kind),)+
                    _ => None,
                }
            }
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
                $(GlslBaseType::$base => GlslType::Sampler(GlslSamplerKind::$kind),)+
                GlslBaseType::Struct(name) => {
                    let idx = *struct_map
                        .get(name)
                        .ok_or_else(|| GpuError::ShaderCompile(format!("unknown struct type '{name}'")))?;
                    GlslType::Struct(idx)
                }
            })
        }
    };
}

sampler_kinds! {
    // Constructor name, first ES version, texture type, sample scalar, depth comparison.
    S2d => Sampler2d("sampler2D", 100, Texture2d, F32, false),
    SCube => SamplerCube("samplerCube", 100, TextureCube, F32, false),
    S3d => Sampler3d("sampler3D", 100, Texture3d, F32, false),
    S2dArray => Sampler2dArray("sampler2DArray", 300, Texture2dArray, F32, false),
    S2dShadow => Sampler2dShadow("sampler2DShadow", 100, TextureDepth, F32, true),
    SCubeShadow => SamplerCubeShadow("samplerCubeShadow", 300, TextureCube, F32, true),
    S2dArrayShadow => Sampler2dArrayShadow("sampler2DArrayShadow", 300, TextureDepthArray, F32, true),
    IS2d => ISampler2d("isampler2D", 300, Texture2d, I32, false),
    US2d => USampler2d("usampler2D", 300, Texture2d, U32, false),
    IS3d => ISampler3d("isampler3D", 300, Texture3d, I32, false),
    US3d => USampler3d("usampler3D", 300, Texture3d, U32, false),
    IS2dArray => ISampler2dArray("isampler2DArray", 300, Texture2dArray, I32, false),
    US2dArray => USampler2dArray("usampler2DArray", 300, Texture2dArray, U32, false),
    ISCube => ISamplerCube("isamplerCube", 300, TextureCube, I32, false),
    USCube => USamplerCube("usamplerCube", 300, TextureCube, U32, false),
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
pub struct CheckedVarying { pub name: String, pub location: u32, pub ty: GlslType, pub interp: IrInterp, pub sampling: Sampling }
#[derive(Clone, Debug)]
pub struct CheckedFragOutput { pub name: String, pub location: u32, pub ty: GlslType }
/// A uniform in `MpWebGlUniforms`. `ty` is its type in the first stage declaring it: a struct
/// uniform both stages declare has a struct of each stage's own, matched by name and fields.
#[derive(Clone, Debug)]
pub struct CheckedLooseUniform { pub name: String, pub field_idx: u32, pub ty: GlslType, pub byte_offset: u32 }
#[derive(Clone, Debug)]
pub struct CheckedSampler { pub name: String, pub slot: u32, pub kind: GlslSamplerKind, pub array_len: u32 }
#[derive(Clone, Debug)]
pub struct CheckedUbo {
    pub block_name: String, pub instance_name: Option<String>, pub ubo_slot: u32,
    pub struct_idx: usize, pub fields: Vec<(String, GlslType, u32, bool)>, pub byte_size: u32,
    pub referenced_by_vertex: bool, pub referenced_by_fragment: bool,
    /// For an element of a block instance array: its index and the array's length.
    pub array_elem: Option<(u32, u32)>,
}

#[derive(Clone, Debug)]
pub struct CheckedGlslProgram {
    pub version: WebGlShaderVersion,
    pub structs: Vec<CheckedStruct>,
    pub struct_map: HashMap<String, usize>,
    pub fs_struct_map: HashMap<String, usize>,
    pub attributes: Vec<CheckedAttrib>,
    pub varyings: Vec<CheckedVarying>,
    pub frag_outputs: Vec<CheckedFragOutput>,
    pub uses_frag_color: bool,
    pub uses_frag_data: bool,
    pub uses_frag_depth: bool,
    pub depth_layout: Option<GlslDepthQual>,
    /// The fragment shader enabled `GL_EXT_draw_buffers`.
    pub fs_draw_buffers_ext: bool,
    pub uses_front_facing: bool,
    pub uses_point_size: bool,
    pub uses_point_coord: bool,
    pub uses_vertex_id: bool,
    pub uses_instance_id: bool,
    pub raster: RasterUse,
    pub loose_uniforms: Vec<CheckedLooseUniform>,
    pub texture_query_slots: u32,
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

fn struct_types_eq(a: &GlslType, b: &GlslType, structs: &[CheckedStruct]) -> bool {
    match (a, b) {
        (GlslType::Struct(ia), GlslType::Struct(ib)) => {
            if ia == ib { return true; }
            let (sa, sb) = (&structs[*ia], &structs[*ib]);
            sa.name == sb.name
                && sa.fields.len() == sb.fields.len()
                && sa.fields.iter().zip(&sb.fields).all(|((na, ta), (nb, tb))| na == nb && struct_types_eq(ta, tb, structs))
        }
        (GlslType::Array(ea, la), GlslType::Array(eb, lb)) => la == lb && struct_types_eq(ea, eb, structs),
        _ => a == b,
    }
}

pub fn check_glsl_program(
    version: WebGlShaderVersion,
    vertex: GlslUnit,
    fragment: GlslUnit,
    explicit_attribs: &[(String, u32)],
    vs_pragma_invariant_all: bool,
    limits: &ShaderCompileLimits,
) -> Result<CheckedGlslProgram, GpuError> {
    let mut structs: Vec<CheckedStruct> = vec![CheckedStruct {
        name: "gl_DepthRangeParameters".to_string(),
        fields: vec![
            ("near".to_string(), GlslType::Float),
            ("far".to_string(), GlslType::Float),
            ("diff".to_string(), GlslType::Float),
        ],
    }];
    let mut struct_map: HashMap<String, usize> = HashMap::from([("gl_DepthRangeParameters".to_string(), 0)]);
    let mut vs_consts: HashMap<String, i64> = HashMap::new();
    let mut fs_consts: HashMap<String, i64> = HashMap::new();

    let has_main = |u: &GlslUnit| u.decls.iter().any(|d| matches!(d, GlslDecl::Function(f) if f.name == "main" && f.body.is_some()));
    if !has_main(&vertex) || !has_main(&fragment) {
        return Err(GpuError::ShaderCompile("shader program must define main() in both stages".into()));
    }
    let mut vs_invariants: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut fs_invariants: std::collections::HashSet<String> = std::collections::HashSet::new();
    for d in &vertex.decls {
        match d {
            GlslDecl::GlobalVar(v) if v.qualifiers.is_invariant => { vs_invariants.insert(v.name.clone()); }
            GlslDecl::Invariant(n) => { vs_invariants.insert(n.clone()); }
            _ => {}
        }
    }
    for d in &fragment.decls {
        match d {
            GlslDecl::GlobalVar(v) if v.qualifiers.is_invariant => { fs_invariants.insert(v.name.clone()); }
            GlslDecl::Invariant(n) => { fs_invariants.insert(n.clone()); }
            _ => {}
        }
    }

    collect_consts(&vertex, &mut vs_consts);
    collect_consts(&fragment, &mut fs_consts);

    let mut fs_struct_map: HashMap<String, usize> = HashMap::from([("gl_DepthRangeParameters".to_string(), 0)]);
    collect_structs(&vertex, &vs_consts, &mut structs, &mut struct_map, limits)?;
    collect_structs(&fragment, &fs_consts, &mut structs, &mut fs_struct_map, limits)?;

    let vs_idents = collect_unit_idents(&vertex);
    let fs_idents = collect_unit_idents(&fragment);
    crate::glsl_check_link::check_uniform_precisions(&vertex, &fragment)?;
    if version == WebGlShaderVersion::Es100 {
        crate::glsl_check_link::check_builtin_invariance(
            &|n| vs_pragma_invariant_all || vs_invariants.contains(n),
            &|n| fs_invariants.contains(n),
        )?;
    }

    // Attributes (vertex `attribute` or `in`, active only; still check explicit aliasing across all)
    let mut explicit_map: HashMap<&str, u32> = HashMap::new();
    for (n, loc) in explicit_attribs {
        explicit_map.insert(n.as_str(), *loc);
    }
    let mut used_attrib_locs = [false; 32];
    let mut explicit_used = [false; 32];
    let mut raw_attribs: Vec<(String, Option<u32>, GlslType)> = Vec::new();
    for d in &vertex.decls {
        if let GlslDecl::GlobalVar(v) = d {
            if matches!(v.qualifiers.storage, GlslStorage::Attribute | GlslStorage::In) {
                let ty = resolve_type_spec(&v.ty, &struct_map, &vs_consts)?;
                let explicit = v.qualifiers.location.or_else(|| explicit_map.get(v.name.as_str()).copied());
                let active = vs_idents.contains(&v.name.as_str());
                if let Some(loc) = explicit {
                    for s in 0..ty.attrib_slots() {
                        let idx = (loc + s) as usize;
                        if idx >= 16 {
                            return Err(GpuError::ShaderCompile(format!(
                                "attribute '{}' location {loc} exceeds limit", v.name
                            )));
                        }
                        if explicit_used[idx] {
                            return Err(GpuError::ShaderCompile(format!(
                                "attribute '{}' aliases another attribute at location {}", v.name, loc + s
                            )));
                        }
                        explicit_used[idx] = true;
                        if active { used_attrib_locs[idx] = true; }
                    }
                }
                if active {
                    raw_attribs.push((v.name.clone(), explicit, ty));
                }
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
    let interpolation = |qual, ty: &GlslType| match qual {
        GlslInterpQual::Flat => IrInterp::Flat,
        GlslInterpQual::NoPerspective => IrInterp::Linear,
        GlslInterpQual::Smooth if ty.is_int_or_uint() => IrInterp::Flat,
        GlslInterpQual::Smooth => IrInterp::Perspective,
    };
    let mut vs_outs: Vec<(String, GlslType, IrInterp, Option<u32>)> = Vec::new();
    let mut refl_vs_outputs: Vec<(String, GpuShaderVarType, u32)> = Vec::new();
    for d in &vertex.decls {
        if let GlslDecl::GlobalVar(v) = d {
            if matches!(v.qualifiers.storage, GlslStorage::Varying | GlslStorage::Out) && v.name != CLIP_DISTANCE {
                let ty = resolve_type_spec(&v.ty, &struct_map, &vs_consts)?;
                let (vt, sz) = match &ty {
                    GlslType::Array(elem, n) => (elem.to_var_type().unwrap_or(GpuShaderVarType::Vec4), (*n).max(1)),
                    _ => (ty.to_var_type().unwrap_or(GpuShaderVarType::Vec4), 1),
                };
                refl_vs_outputs.push((v.name.clone(), vt, sz));
                let interp = interpolation(v.qualifiers.interp, &ty);
                vs_outs.push((v.name.clone(), ty, interp, v.qualifiers.location));
            }
        }
    }
    let mut raster = RasterUse::new(&vertex, &fragment, &vs_consts, &fs_consts);
    let mut fs_sampling: HashMap<String, Sampling> = HashMap::new();
    let mut fs_ins: HashMap<String, (GlslType, IrInterp, Option<u32>)> = HashMap::new();
    for d in &fragment.decls {
        if let GlslDecl::GlobalVar(v) = d {
            if matches!(v.qualifiers.storage, GlslStorage::Varying | GlslStorage::In) && v.name != CLIP_DISTANCE {
                let ty = resolve_type_spec(&v.ty, &fs_struct_map, &fs_consts)?;
                let interp = interpolation(v.qualifiers.interp, &ty);
                fs_sampling.insert(v.name.clone(), raster.sampling(v));
                fs_ins.insert(v.name.clone(), (ty, interp, v.qualifiers.location));
            }
        }
    }
    let mut varyings = Vec::new();
    let mut used_var_locs = [false; 64];
    for (name, ty, interp, loc) in vs_outs {
        if let Some((fty, finterp, _)) = fs_ins.get(&name) {
            if (*finterp == IrInterp::Linear) != (interp == IrInterp::Linear) {
                return Err(GpuError::ShaderCompile(format!("varying '{name}' noperspective qualifier mismatch")));
            }
            if !struct_types_eq(fty, &ty, &structs) {
                return Err(GpuError::ShaderCompile(format!("varying '{name}' type mismatch between vertex and fragment")));
            }
            let vs_inv = vs_pragma_invariant_all || vs_invariants.contains(&name);
            if version == WebGlShaderVersion::Es100 && vs_inv != fs_invariants.contains(&name) {
                return Err(GpuError::ShaderCompile(format!("varying '{name}' invariant qualifier mismatch between vertex and fragment")));
            }
        }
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
        let sampling = fs_sampling.get(&name).copied().unwrap_or_default();
        varyings.push(CheckedVarying { name, location, ty, interp, sampling });
    }
    let clip_distances = GlslType::Array(Box::new(GlslType::Vec(4)), raster.clip_slots());
    let mut used_varyings: Vec<(&str, &GlslType)> = varyings.iter()
        .filter(|v| fs_ins.contains_key(&v.name) && fs_idents.contains(&v.name.as_str()))
        .map(|v| (v.name.as_str(), &v.ty))
        .collect();
    if raster.clip_slots() != 0 { used_varyings.push((CLIP_DISTANCE, &clip_distances)); }
    crate::glsl_check_link::check_packing("varyings", &used_varyings, &structs, crate::glsl_check_link::WEBGL_MAX_VARYING_VECTORS)?;
    for (name, (ty, interp, loc)) in fs_ins {
        if !varyings.iter().any(|v| v.name == name) {
            if fs_idents.contains(&name.as_str()) {
                return Err(GpuError::ShaderCompile(format!(
                    "fragment shader reads varying '{name}' not declared by vertex shader"
                )));
            }
            let slots = ty.attrib_slots();
            let location = match loc {
                Some(l) => l,
                None => find_free_slots(&mut used_var_locs, slots)?,
            };
            varyings.push(CheckedVarying { name, location, ty, interp, sampling: Sampling::Center });
        }
    }
    if raster.clip_slots() != 0 {
        raster.clip_location = find_free_slots(&mut used_var_locs, raster.clip_slots())?;
    }

    // Fragment outputs & builtin usage scan
    let mut frag_outputs = Vec::new();
    let mut depth_layout = None;
    let mut refl_frag_outputs: Vec<(String, u32)> = Vec::new();
    let mut frag_output_mask = 0u32;
    let mut frag_output_kinds = 0u32;
    let frag_kind_code = |t: &GlslType| -> u32 {
        let base = match t { GlslType::Array(e, _) => e.as_ref(), _ => t };
        match base {
            GlslType::Int | GlslType::IVec(_) => 2,
            GlslType::Uint | GlslType::UVec(_) => 3,
            _ => 1,
        }
    };
    for d in &fragment.decls {
        if let GlslDecl::GlobalVar(v) = d {
            if v.qualifiers.storage == GlslStorage::Out {
                if v.qualifiers.depth.is_some() {
                    depth_layout = v.qualifiers.depth;
                    continue;
                }
                let ty = resolve_type_spec(&v.ty, &fs_struct_map, &fs_consts)?;
                let loc = v.qualifiers.location.unwrap_or(frag_outputs.len() as u32);
                let kc = frag_kind_code(&ty);
                if version == WebGlShaderVersion::Es300 {
                    refl_frag_outputs.push((v.name.clone(), loc));
                    if let GlslType::Array(_, count) = ty {
                        for k in 0..count {
                            refl_frag_outputs.push((format!("{}[{k}]", v.name), loc + k));
                            if loc + k < 32 { frag_output_mask |= 1 << (loc + k); }
                            if loc + k < 16 { frag_output_kinds |= kc << ((loc + k) * 2); }
                        }
                    } else {
                        if loc < 32 { frag_output_mask |= 1 << loc; }
                        if loc < 16 { frag_output_kinds |= kc << (loc * 2); }
                    }
                }
                frag_outputs.push(CheckedFragOutput { name: v.name.clone(), location: loc, ty });
            }
        }
    }
    let located = |d: &GlslDecl| matches!(d, GlslDecl::GlobalVar(v) if v.qualifiers.storage == GlslStorage::Out && v.qualifiers.location.is_some());
    if frag_outputs.len() > 1 && fragment.decls.iter().filter(|d| located(d)).count() != frag_outputs.len() {
        return Err(GpuError::ShaderCompile("a fragment shader with several outputs must give each a layout location".into()));
    }
    let uses_frag_color = fs_idents.contains(&"gl_FragColor");
    let uses_frag_data = fs_idents.contains(&"gl_FragData");
    let uses_frag_depth = fs_idents.contains(&"gl_FragDepth") || fs_idents.contains(&"gl_FragDepthEXT");
    let uses_front_facing = fs_idents.contains(&"gl_FrontFacing");
    let uses_point_size = vs_idents.contains(&"gl_PointSize");
    let uses_point_coord = fs_idents.contains(&"gl_PointCoord");
    let uses_vertex_id = vs_idents.contains(&"gl_VertexID");
    let uses_instance_id = vs_idents.contains(&"gl_InstanceID");
    if frag_outputs.is_empty() {
        (frag_output_mask, frag_output_kinds) = if uses_frag_data {
            ((0..MAX_DRAW_BUFFERS).fold(0, |m, i| m | 1 << i), (0..MAX_DRAW_BUFFERS).fold(0, |m, i| m | 1 << (2 * i)))
        } else if uses_frag_color || version == WebGlShaderVersion::Es100 {
            (0b0001, 0b01)
        } else {
            (0, 0)
        };
    }
    if version == WebGlShaderVersion::Es300 {
        if uses_vertex_id {
            refl_attribs.push(WebGlActiveAttrib {
                name: "gl_VertexID".to_string(),
                location: u32::MAX,
                var_type: GpuShaderVarType::Int,
                size: 1,
            });
        }
        if uses_instance_id {
            refl_attribs.push(WebGlActiveAttrib {
                name: "gl_InstanceID".to_string(),
                location: u32::MAX,
                var_type: GpuShaderVarType::Int,
                size: 1,
            });
        }
    }

    if frag_outputs.is_empty() {
        if uses_frag_data {
            for i in 0..MAX_DRAW_BUFFERS {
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
    let mut vs_uniforms: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut fs_uniforms: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for (declared, unit, consts, smap) in [
        (&mut vs_uniforms, &vertex, &vs_consts, &struct_map),
        (&mut fs_uniforms, &fragment, &fs_consts, &fs_struct_map),
    ] {
        for d in &unit.decls {
            if let GlslDecl::GlobalVar(v) = d {
                if v.qualifiers.storage == GlslStorage::Uniform {
                    let ty = resolve_type_spec(&v.ty, smap, consts)?;
                    declared.insert(v.name.as_str());
                    if let Some(prev) = uniform_seen.get(&v.name) {
                        if !struct_types_eq(prev, &ty, &structs) {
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

    // A stage's own uniforms count against its limit; a name it uses may be its own local.
    for (what, idents, declared) in [
        ("vertex shader uniforms", &vs_idents, &vs_uniforms),
        ("fragment shader uniforms", &fs_idents, &fs_uniforms),
    ] {
        let used: Vec<(&str, &GlslType)> = uniform_order.iter()
            .filter(|(name, _)| declared.contains(&name.as_str()) && idents.contains(&name.as_str()))
            .map(|(name, ty)| (name.as_str(), ty))
            .collect();
        crate::glsl_check_link::check_packing(what, &used, &structs, crate::glsl_check_link::WEBGL_MAX_UNIFORM_VECTORS)?;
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
            let refl_name = if matches!(ty, GlslType::Array(..)) { format!("{name}[0]") } else { name.clone() };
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
            let (sz, al) = std140_layout_checked(&ty, &structs)?;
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
            )?;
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
    // Fragment Y transform (vec2), clip depth mode (int), and multi-draw index (int).
    ubo_cursor += 16;
    // Every sampler has a view row: signed extents for addressing and a mip count.
    let texture_query_slots = next_sampler_slot;
    let raster_offset = round_up(ubo_cursor, 16).checked_add(
        texture_query_slots.checked_mul(16).ok_or_else(|| GpuError::ShaderCompile("sampler layout overflow".into()))?
    ).ok_or_else(|| GpuError::ShaderCompile("uniform layout overflow".into()))?;
    let raster_uniform_offset = raster.needs_row().then_some(raster_offset);
    let default_uniform_block_bytes = raster_offset + if raster_uniform_offset.is_some() { 16 } else { 0 };

    // Named UBO blocks (ES 3.00)
    let mut ubo_map: BTreeMap<String, (usize, Vec<(String, GlslType, Option<GlslPrec>, bool)>)> = BTreeMap::new();
    let mut ubos: Vec<CheckedUbo> = Vec::new();
    let mut refl_blocks: Vec<WebGlActiveUniformBlock> = Vec::new();
    let mut ubo_snames: Vec<(String, usize)> = Vec::new();
    for is_vs in [true, false] {
        let (unit, consts, smap) = if is_vs { (&vertex, &vs_consts, &struct_map) } else { (&fragment, &fs_consts, &fs_struct_map) };
        for d in &unit.decls {
            if let GlslDecl::UniformBlock(ub) = d {
                let mut cur_sig = Vec::with_capacity(ub.fields.len());
                for f in &ub.fields {
                    let fty = resolve_type_spec(&f.ty, smap, consts)?;
                    cur_sig.push((f.name.clone(), fty, f.prec, f.is_row_major));
                }
                let array_len = match &ub.array_len {
                    Some(len) => Some(eval_const_i64(len, consts).filter(|n| (1..=4096).contains(n)).ok_or_else(|| {
                        GpuError::ShaderCompile(format!("uniform block array '{}' needs a constant positive size", ub.block_name))
                    })? as u32),
                    None => None,
                };
                let elems = array_len.unwrap_or(1);
                if let Some((idx, prev_sig)) = ubo_map.get(&ub.block_name) {
                    let same = prev_sig.len() == cur_sig.len() && prev_sig.iter().zip(&cur_sig).all(|((na, ta, pa, ra), (nb, tb, pb, rb))| {
                        na == nb && pa == pb && ra == rb && struct_types_eq(ta, tb, &structs)
                    });
                    if !same {
                        return Err(GpuError::ShaderCompile(format!(
                            "uniform block '{}' fields or qualifiers mismatch between vertex and fragment stages",
                            ub.block_name
                        )));
                    }
                    let idx = *idx;
                    if ubos[idx].array_elem.map(|e| e.1) != array_len {
                        return Err(GpuError::ShaderCompile(format!(
                            "uniform block '{}' array size mismatch between vertex and fragment stages",
                            ub.block_name
                        )));
                    }
                    for idx in idx..idx + elems as usize {
                        if is_vs {
                            ubos[idx].referenced_by_vertex = true;
                            refl_blocks[idx].referenced_by_vertex = true;
                        } else {
                            ubos[idx].referenced_by_fragment = true;
                            refl_blocks[idx].referenced_by_fragment = true;
                        }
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
                for (f, (_, fty, _, row_major)) in ub.fields.iter().zip(cur_sig.iter()) {
                    let (sz, al) = match fty {
                        GlslType::Mat(_, r) if *row_major => ((*r as u32) * 16, 16),
                        _ => std140_layout_checked(fty, &structs)?,
                    };
                    off = round_up(off, al);
                    let start_idx = refl_uniforms.len();
                    let prefix = match &ub.instance_name {
                        Some(_) => format!("{}.{}", ub.block_name, f.name),
                        None => f.name.clone(),
                    };
                    let mut dummy_loc = -1;
                    reflect_uniform_members(
                        &prefix,
                        fty,
                        off,
                        block_idx as i32,
                        &structs,
                        &mut dummy_loc,
                        &mut refl_uniforms,
                    )?;
                    for ui in start_idx..refl_uniforms.len() {
                        active_indices.push(ui as u32);
                    }
                    fields_ty.push((f.name.clone(), fty.clone()));
                    fields_off.push((f.name.clone(), fty.clone(), off, *row_major));
                    off += sz;
                }
                let byte_size = round_up(off.max(16), 16);
                let struct_idx = structs.len();
                let sname = format!("_wgl_ubo_{}", ub.block_name);
                structs.push(CheckedStruct { name: sname.clone(), fields: fields_ty });
                ubo_snames.push((sname, struct_idx));
                ubo_map.insert(ub.block_name.clone(), (block_idx as usize, cur_sig));
                for elem in 0..elems {
                    let ubo_slot = ub.binding.unwrap_or(block_idx) + elem;
                    let block_name = match array_len {
                        Some(_) => format!("{}[{elem}]", ub.block_name),
                        None => ub.block_name.clone(),
                    };
                    ubos.push(CheckedUbo {
                        block_name: block_name.clone(),
                        instance_name: ub.instance_name.clone(),
                        ubo_slot,
                        struct_idx,
                        fields: fields_off.clone(),
                        byte_size,
                        referenced_by_vertex: is_vs,
                        referenced_by_fragment: !is_vs,
                        array_elem: array_len.map(|n| (elem, n)),
                    });
                    refl_blocks.push(WebGlActiveUniformBlock {
                        name: block_name,
                        index: block_idx + elem,
                        byte_size,
                        ubo_slot,
                        active_uniform_indices: active_indices.clone(),
                        referenced_by_vertex: is_vs,
                        referenced_by_fragment: !is_vs,
                    });
                }
            }
        }
    }
    for (sname, struct_idx) in ubo_snames {
        struct_map.insert(sname.clone(), struct_idx);
        fs_struct_map.insert(sname, struct_idx);
    }

    // Validate local array & private memory caps across functions
    validate_function_memory(&vertex, &struct_map, &structs, &vs_consts, limits)?;
    validate_function_memory(&fragment, &fs_struct_map, &structs, &fs_consts, limits)?;

    if vs_idents.contains(&"gl_DepthRange") || fs_idents.contains(&"gl_DepthRange") {
        for field in ["gl_DepthRange.near", "gl_DepthRange.far", "gl_DepthRange.diff"] {
            refl_uniforms.push(WebGlActiveUniform {
                name: field.to_string(),
                location: -1,
                var_type: GpuShaderVarType::Float,
                size: 1,
                byte_offset: 0,
                array_stride: 0,
                matrix_stride: 0,
                block_index: -1,
                sampler_slot: None,
            });
        }
    }

    let reflection = WebGlProgramReflection {
        version,
        attributes: refl_attribs,
        uniforms: refl_uniforms,
        uniform_blocks: refl_blocks,
        frag_outputs: refl_frag_outputs,
        frag_output_mask,
        frag_output_kinds,
        vs_outputs: refl_vs_outputs,
        has_flat_varyings: varyings.iter().any(|v| v.interp == IrInterp::Flat),
        default_uniform_block_bytes,
        rt_uniform_offset: Some(rt_offset),
        frag_y_uniform_offset: Some(frag_y_offset),
        raster_uniform_offset,
        info_log: String::new(),
    };

    Ok(CheckedGlslProgram {
        version,
        structs,
        struct_map,
        fs_struct_map,
        attributes,
        varyings,
        frag_outputs,
        uses_frag_color,
        uses_frag_data,
        uses_frag_depth,
        depth_layout,
        fs_draw_buffers_ext: false,
        uses_front_facing,
        uses_point_size,
        uses_point_coord,
        uses_vertex_id,
        uses_instance_id,
        raster,
        loose_uniforms,
        texture_query_slots,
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
