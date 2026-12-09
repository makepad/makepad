#![forbid(unsafe_code)]

//! WGSL 1.0 type resolution, `override` specialization, byte-layout computation,
//! resource cap checking, and `layout: "auto"` bind-group reflection.

use std::collections::{BTreeMap, HashMap, HashSet};

use makepad_shader::shader_ir::{round_up, IrInterp, IrScalar};
use makepad_shader::shader_ir_compute::StorageTextureFormat;
use makepad_shader::shader_output::TextureType;
use makepad_web_types::{
    GpuBindGroupLayoutEntry, GpuBindingType, GpuError, GpuShaderStage, GpuTextureFormat,
    GpuTextureSampleType, GpuTextureViewDimension, WgslEntryPointInfo, WgslModuleReflection,
    WgslOverrideInfo,
};

use crate::wgsl_ast::*;
use crate::wgsl_const::CVal;
use crate::wgsl_lower_const::ModuleScope;
use crate::ShaderCompileLimits;

#[derive(Clone, Copy, Debug)]
pub enum ConstVal {
    Bool(bool),
    Int(i64),
    Float(f64),
}

impl ConstVal {
    pub fn as_i64(self) -> i64 {
        match self {
            Self::Bool(b) => i64::from(b),
            Self::Int(v) => v,
            Self::Float(v) => v as i64,
        }
    }
    pub fn as_f64(self) -> f64 {
        match self {
            Self::Bool(b) => if b { 1.0 } else { 0.0 },
            Self::Int(v) => v as f64,
            Self::Float(v) => v,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WgslType {
    Void,
    Scalar(IrScalar),
    Vec(u8, IrScalar),
    Mat(u8, u8, IrScalar),
    Array(Box<WgslType>, Option<u32>),
    Atomic(IrScalar),
    Ptr(WgslAddrSpace, Box<WgslType>),
    Struct(usize),
    Sampler(bool),
    Texture {
        dim: GpuTextureViewDimension,
        sample_type: GpuTextureSampleType,
        tex_type: TextureType,
    },
    StorageTexture {
        format: GpuTextureFormat,
        ir_format: StorageTextureFormat,
        read_write: bool,
    },
}

#[derive(Clone, Debug)]
pub struct CheckedWgslField {
    pub name: String,
    pub ty: WgslType,
    pub byte_offset: u32,
    pub location: Option<u32>,
    pub builtin: Option<String>,
    pub interp: IrInterp,
}

#[derive(Clone, Debug)]
pub struct CheckedWgslStruct {
    pub name: String,
    pub fields: Vec<CheckedWgslField>,
    pub byte_size: u32,
    pub align: u32,
}

#[derive(Clone, Debug)]
pub struct CheckedWgslGlobal {
    pub name: String,
    pub space: WgslAddrSpace,
    pub group: Option<u32>,
    pub binding: Option<u32>,
    pub ty: WgslType,
    pub init: Option<WgslExpr>,
}

#[derive(Clone, Debug)]
pub struct CheckedWgslModule {
    pub enable_f16: bool,
    pub aliases: HashMap<String, WgslType>,
    pub structs: Vec<CheckedWgslStruct>,
    pub struct_map: HashMap<String, usize>,
    pub consts: HashMap<String, (ConstVal, WgslType)>,
    pub globals: Vec<CheckedWgslGlobal>,
    pub ast: WgslAst,
    pub reflection: WgslModuleReflection,
    /// `override`s with no initializer and no supplied value: an entry point using one cannot
    /// be specialized.
    pub unset_overrides: HashSet<String>,
    /// The overrides' values and the module `const`s `wgsl_const` folds, by name.
    pub const_values: HashMap<String, CVal>,
    /// Per entry point, its `@workgroup_size` override-expression error (a pipeline-creation
    /// error; a const-expression error fails the module).
    pub workgroup_errors: HashMap<String, String>,
}

pub fn check_wgsl_module(
    ast: WgslAst,
    overrides: &[(String, f64)],
    limits: &ShaderCompileLimits,
) -> Result<CheckedWgslModule, GpuError> {
    let mut consts: HashMap<String, (ConstVal, WgslType)> = HashMap::new();
    let mut aliases: HashMap<String, WgslType> = HashMap::new();
    let mut structs: Vec<CheckedWgslStruct> = Vec::new();
    let mut struct_map: HashMap<String, usize> = HashMap::new();

    // 1. Evaluate module consts & overrides (needed for array lengths and @workgroup_size)
    let override_map: HashMap<&str, f64> = overrides.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    for c in &ast.consts {
        let val = eval_wgsl_const(&c.init, &consts).unwrap_or(ConstVal::Int(0));
        let ty = match &c.ty {
            Some(te) => resolve_wgsl_type(te, &aliases, &struct_map, &consts)?,
            None => infer_const_ty(val, &c.init),
        };
        consts.insert(c.name.clone(), (val, ty));
    }
    let mut refl_overrides = Vec::new();
    let mut unset_overrides = HashSet::new();
    for ov in &ast.overrides {
        let id = ov.attrs.iter().find_map(|a| if let WgslAttr::Id(n) = a { Some(*n) } else { None });
        let init_val = ov.init.as_ref().and_then(|e| eval_wgsl_const(e, &consts));
        let default_val = init_val.unwrap_or(ConstVal::Float(0.0));
        let ty = match &ov.ty {
            Some(te) => resolve_wgsl_type(te, &aliases, &struct_map, &consts)?,
            None => ov.init.as_ref().map_or(WgslType::Scalar(IrScalar::F32), |e| infer_const_ty(default_val, e)),
        };
        // An override with no initializer has no value before pipeline creation: an integer one
        // stands in as 1, so an array it sizes (`array<u32, n>`) or a workgroup size checks.
        let placeholder = match (init_val, &ty) {
            (None, WgslType::Scalar(IrScalar::I32 | IrScalar::U32)) => ConstVal::Int(1),
            _ => default_val,
        };
        let supplied = override_map
            .get(ov.name.as_str())
            .copied()
            .or_else(|| id.and_then(|n| override_map.get(n.to_string().as_str()).copied()));
        let effective = match supplied {
            Some(v) => match ty {
                WgslType::Scalar(IrScalar::Bool) => ConstVal::Bool(v != 0.0),
                WgslType::Scalar(IrScalar::I32 | IrScalar::U32) => ConstVal::Int(v as i64),
                _ => ConstVal::Float(v),
            },
            None => {
                if ov.init.is_none() {
                    unset_overrides.insert(ov.name.clone());
                }
                placeholder
            }
        };
        consts.insert(ov.name.clone(), (effective, ty));
        refl_overrides.push(WgslOverrideInfo {
            name: ov.name.clone(),
            id,
            default_value: default_val.as_f64(),
        });
    }

    // 2. Resolve aliases & structs (multiple passes in case alias references struct or vice-versa)
    for a in &ast.aliases {
        if let Ok(t) = resolve_wgsl_type(&a.ty, &aliases, &struct_map, &consts) {
            aliases.insert(a.name.clone(), t);
        }
    }
    for sd in &ast.structs {
        if sd.fields.len() > limits.max_struct_fields {
            return Err(GpuError::ShaderCompile(format!(
                "WGSL struct '{}' exceeds max_struct_fields ({})",
                sd.name, limits.max_struct_fields
            )));
        }
        let idx = structs.len();
        struct_map.insert(sd.name.clone(), idx);
        structs.push(CheckedWgslStruct {
            name: sd.name.clone(),
            fields: Vec::new(),
            byte_size: 0,
            align: 1,
        });
    }
    for a in &ast.aliases {
        let t = resolve_wgsl_type(&a.ty, &aliases, &struct_map, &consts)?;
        aliases.insert(a.name.clone(), t);
    }
    for (idx, sd) in ast.structs.iter().enumerate() {
        let mut fields = Vec::with_capacity(sd.fields.len());
        let mut offset = 0u32;
        let mut max_align = 1u32;
        for f in &sd.fields {
            let fty = resolve_wgsl_type(&f.ty, &aliases, &struct_map, &consts)?;
            let (mut sz, mut al) = wgsl_layout(&fty, &structs);
            let mut location = None;
            let mut builtin = None;
            let mut interp = IrInterp::Perspective;
            for attr in &f.attrs {
                match attr {
                    WgslAttr::Align(a) => al = al.max(*a),
                    WgslAttr::Size(s) => sz = sz.max(*s),
                    WgslAttr::Location(l) => location = Some(*l),
                    WgslAttr::Builtin(b) => builtin = Some(b.clone()),
                    WgslAttr::Interpolate(m, _) => {
                        interp = match m.as_str() {
                            "flat" => IrInterp::Flat,
                            "linear" => IrInterp::Linear,
                            _ => IrInterp::Perspective,
                        };
                    }
                    _ => {}
                }
            }
            if matches!(fty, WgslType::Scalar(IrScalar::I32 | IrScalar::U32) | WgslType::Vec(_, IrScalar::I32 | IrScalar::U32)) {
                interp = IrInterp::Flat;
            }
            offset = round_up(offset, al);
            fields.push(CheckedWgslField {
                name: f.name.clone(),
                ty: fty,
                byte_offset: offset,
                location,
                builtin,
                interp,
            });
            offset += sz;
            max_align = max_align.max(al);
        }
        let byte_size = round_up(offset.max(4), max_align);
        structs[idx].fields = fields;
        structs[idx].byte_size = byte_size;
        structs[idx].align = max_align;
    }

    let const_values = ModuleScope {
        ast: &ast,
        aliases: &aliases,
        struct_map: &struct_map,
        consts: &consts,
        vals: &HashMap::new(),
    }
    .module_const_values()?;
    let module_scope = ModuleScope { ast: &ast, aliases: &aliases, struct_map: &struct_map, consts: &consts, vals: &const_values };
    let mut workgroup_errors = HashMap::new();

    // 3. Resolve globals and enforce workgroup/private memory caps
    let mut globals = Vec::with_capacity(ast.globals.len());
    let mut workgroup_bytes = 0usize;
    let mut private_bytes = 0usize;
    for g in &ast.globals {
        let group = g.attrs.iter().find_map(|a| if let WgslAttr::Group(n) = a { Some(*n) } else { None });
        let binding = g.attrs.iter().find_map(|a| if let WgslAttr::Binding(n) = a { Some(*n) } else { None });
        let ty = match &g.ty {
            Some(te) => resolve_wgsl_type(te, &aliases, &struct_map, &consts)?,
            None => g
                .init
                .as_ref()
                .and_then(|e| eval_wgsl_const(e, &consts).map(|v| infer_const_ty(v, e)))
                .unwrap_or(WgslType::Scalar(IrScalar::F32)),
        };
        let (sz, _) = wgsl_layout(&ty, &structs);
        match g.space {
            WgslAddrSpace::Workgroup => {
                workgroup_bytes = workgroup_bytes.saturating_add(sz as usize);
                if workgroup_bytes > limits.max_workgroup_storage_bytes {
                    return Err(GpuError::ShaderCompile(format!(
                        "WGSL workgroup storage {workgroup_bytes} exceeds limit {}",
                        limits.max_workgroup_storage_bytes
                    )));
                }
            }
            WgslAddrSpace::Private => {
                private_bytes = private_bytes.saturating_add(sz as usize);
                if private_bytes > limits.max_private_memory_bytes {
                    return Err(GpuError::ShaderCompile(format!(
                        "WGSL private memory {private_bytes} exceeds limit {}",
                        limits.max_private_memory_bytes
                    )));
                }
            }
            _ => {}
        }
        globals.push(CheckedWgslGlobal {
            name: g.name.clone(),
            space: g.space,
            group,
            binding,
            ty,
            init: g.init.clone(),
        });
    }

    // 4. Local array / private memory checks per function
    for func in &ast.functions {
        let mut fn_mem = 0usize;
        check_wgsl_fn_mem(&func.body, &aliases, &struct_map, &structs, &consts, limits, &mut fn_mem)?;
    }

    // 5. Build auto-layout reflection per entry point
    let global_names: HashSet<&str> = globals.iter().map(|g| g.name.as_str()).collect();
    let mut entry_points = Vec::new();
    for (fi, func) in ast.functions.iter().enumerate() {
        let stage = if func.attrs.iter().any(|a| matches!(a, WgslAttr::Vertex)) {
            Some(GpuShaderStage::VERTEX)
        } else if func.attrs.iter().any(|a| matches!(a, WgslAttr::Fragment)) {
            Some(GpuShaderStage::FRAGMENT)
        } else if func.attrs.iter().any(|a| matches!(a, WgslAttr::Compute)) {
            Some(GpuShaderStage::COMPUTE)
        } else {
            None
        };
        let Some(stage) = stage else { continue };
        let mut wg_size = [1u32, 1, 1];
        for a in &func.attrs {
            if let WgslAttr::WorkgroupSize(x, y, z) = a {
                for (dim, e) in wg_size.iter_mut().zip([Some(x), y.as_ref(), z.as_ref()]) {
                    let Some(e) = e else { continue };
                    match module_scope.workgroup_dim(e) {
                        Ok(v) => *dim = v,
                        Err((msg, false)) => return Err(GpuError::ShaderCompile(msg)),
                        Err((msg, true)) => {
                            workgroup_errors.entry(func.name.clone()).or_insert(msg);
                        }
                    }
                }
            }
        }
        let reachable_globals = collect_reachable_globals(fi, &ast.functions, &global_names);
        let mut groups: BTreeMap<u32, Vec<GpuBindGroupLayoutEntry>> = BTreeMap::new();
        for g in &globals {
            if !reachable_globals.contains(g.name.as_str()) {
                continue;
            }
            let (Some(grp), Some(bnd)) = (g.group, g.binding) else { continue };
            let bty = binding_type_of_global(g, &structs);
            groups.entry(grp).or_default().push(GpuBindGroupLayoutEntry {
                binding: bnd,
                visibility: stage,
                ty: bty,
            });
        }
        let bind_groups: Vec<(u32, Vec<GpuBindGroupLayoutEntry>)> = groups
            .into_iter()
            .map(|(grp, mut entries)| {
                entries.sort_by_key(|e| e.binding);
                (grp, entries)
            })
            .collect();

        let mut vertex_locations = Vec::new();
        if stage == GpuShaderStage::VERTEX {
            for p in &func.params {
                if let Some(loc) = p.attrs.iter().find_map(|a| if let WgslAttr::Location(l) = a { Some(*l) } else { None }) {
                    vertex_locations.push(loc);
                } else if let Ok(WgslType::Struct(si)) = resolve_wgsl_type(&p.ty, &aliases, &struct_map, &consts) {
                    for f in &structs[si].fields {
                        if let Some(loc) = f.location {
                            vertex_locations.push(loc);
                        }
                    }
                }
            }
        }
        let mut color_outputs = Vec::new();
        if stage == GpuShaderStage::FRAGMENT {
            if let Some(loc) = func.ret_attrs.iter().find_map(|a| if let WgslAttr::Location(l) = a { Some(*l) } else { None }) {
                color_outputs.push(loc);
            } else if let Some(rt) = &func.ret_ty {
                if let Ok(WgslType::Struct(si)) = resolve_wgsl_type(rt, &aliases, &struct_map, &consts) {
                    for f in &structs[si].fields {
                        if let Some(loc) = f.location {
                            color_outputs.push(loc);
                        }
                    }
                }
            }
        }
        entry_points.push(WgslEntryPointInfo {
            name: func.name.clone(),
            stage,
            workgroup_size: wg_size,
            bind_groups,
            vertex_locations,
            color_outputs,
        });
    }

    let reflection = WgslModuleReflection {
        entry_points,
        overrides: refl_overrides,
        messages: Vec::new(),
    };

    Ok(CheckedWgslModule {
        enable_f16: ast.enable_f16,
        aliases,
        structs,
        struct_map,
        consts,
        globals,
        ast,
        reflection,
        unset_overrides,
        const_values,
        workgroup_errors,
    })
}

fn binding_type_of_global(g: &CheckedWgslGlobal, structs: &[CheckedWgslStruct]) -> GpuBindingType {
    match (&g.space, &g.ty) {
        (WgslAddrSpace::Uniform, ty) => {
            let (sz, _) = wgsl_layout(ty, structs);
            GpuBindingType::UniformBuffer { has_dynamic_offset: false, min_binding_size: u64::from(sz) }
        }
        (WgslAddrSpace::Storage { read_write }, ty) => {
            let (sz, _) = wgsl_layout(ty, structs);
            GpuBindingType::StorageBuffer {
                read_only: !*read_write,
                has_dynamic_offset: false,
                min_binding_size: u64::from(sz),
            }
        }
        (_, WgslType::Sampler(cmp)) => {
            GpuBindingType::Sampler { comparison: *cmp, non_filtering: false }
        }
        (_, WgslType::Texture { dim, sample_type, .. }) => GpuBindingType::Texture {
            dimension: *dim,
            sample_type: *sample_type,
            multisampled: false,
        },
        (_, WgslType::StorageTexture { format, read_write, .. }) => GpuBindingType::StorageTexture {
            format: *format,
            dimension: GpuTextureViewDimension::D2,
            read_write: *read_write,
        },
        _ => GpuBindingType::UniformBuffer { has_dynamic_offset: false, min_binding_size: 0 },
    }
}

pub fn resolve_wgsl_type(
    expr: &WgslTypeExpr,
    aliases: &HashMap<String, WgslType>,
    struct_map: &HashMap<String, usize>,
    consts: &HashMap<String, (ConstVal, WgslType)>,
) -> Result<WgslType, GpuError> {
    Ok(match expr {
        WgslTypeExpr::Named(n) => match n.as_str() {
            "bool" => WgslType::Scalar(IrScalar::Bool),
            "i32" => WgslType::Scalar(IrScalar::I32),
            "u32" => WgslType::Scalar(IrScalar::U32),
            "f32" => WgslType::Scalar(IrScalar::F32),
            "f16" => WgslType::Scalar(IrScalar::F16),
            "sampler" => WgslType::Sampler(false),
            "sampler_comparison" => WgslType::Sampler(true),
            _ => {
                if let Some(t) = aliases.get(n) {
                    t.clone()
                } else if let Some(&si) = struct_map.get(n) {
                    WgslType::Struct(si)
                } else {
                    return Err(GpuError::ShaderCompile(format!("unknown WGSL type '{n}'")));
                }
            }
        },
        WgslTypeExpr::Vec(n, inner) => {
            let s = match resolve_wgsl_type(inner, aliases, struct_map, consts)? {
                WgslType::Scalar(s) => s,
                _ => IrScalar::F32,
            };
            WgslType::Vec(*n, s)
        }
        WgslTypeExpr::Mat(c, r, inner) => {
            let s = match resolve_wgsl_type(inner, aliases, struct_map, consts)? {
                WgslType::Scalar(s) => s,
                _ => IrScalar::F32,
            };
            WgslType::Mat(*c, *r, s)
        }
        WgslTypeExpr::Array(elem, len) => {
            let et = resolve_wgsl_type(elem, aliases, struct_map, consts)?;
            let n = match len {
                Some(le) => {
                    let v = eval_wgsl_const(le, consts)
                        .ok_or_else(|| GpuError::ShaderCompile("WGSL array length must be constant".into()))?
                        .as_i64();
                    if v <= 0 || v > 65_536 {
                        return Err(GpuError::ShaderCompile(format!("invalid WGSL array length {v}")));
                    }
                    Some(v as u32)
                }
                None => None,
            };
            WgslType::Array(Box::new(et), n)
        }
        WgslTypeExpr::Atomic(inner) => {
            let s = match resolve_wgsl_type(inner, aliases, struct_map, consts)? {
                WgslType::Scalar(s @ (IrScalar::U32 | IrScalar::I32)) => s,
                _ => IrScalar::U32,
            };
            WgslType::Atomic(s)
        }
        WgslTypeExpr::Ptr(sp, inner) => {
            let it = resolve_wgsl_type(inner, aliases, struct_map, consts)?;
            WgslType::Ptr(*sp, Box::new(it))
        }
        WgslTypeExpr::Texture { kind, arg0, arg1 } => {
            if kind.starts_with("texture_storage") {
                let fmt_name = match arg0.as_deref() {
                    Some(WgslTypeExpr::Named(s)) => s.as_str(),
                    _ => "rgba8unorm",
                };
                let (format, ir_format) = match fmt_name {
                    "rgba8unorm" => (GpuTextureFormat::Rgba8Unorm, StorageTextureFormat::Rgba8unorm),
                    "bgra8unorm" => (GpuTextureFormat::Bgra8Unorm, StorageTextureFormat::Bgra8unorm),
                    "rgba16float" => (GpuTextureFormat::Rgba16Float, StorageTextureFormat::Rgba16f),
                    "rgba32float" => (GpuTextureFormat::Rgba32Float, StorageTextureFormat::Rgba32f),
                    "rgba32uint" => (GpuTextureFormat::Rgba32Uint, StorageTextureFormat::Rgba32uint),
                    "rgba32sint" => (GpuTextureFormat::Rgba32Sint, StorageTextureFormat::Rgba32sint),
                    "r32float" => (GpuTextureFormat::R32Float, StorageTextureFormat::R32f),
                    "r32uint" => (GpuTextureFormat::R32Uint, StorageTextureFormat::R32uint),
                    "r32sint" => (GpuTextureFormat::R32Sint, StorageTextureFormat::R32sint),
                    "rg32float" => (GpuTextureFormat::Rg32Float, StorageTextureFormat::Rg32f),
                    other => return Err(GpuError::ShaderCompile(format!("unsupported storage texture format '{other}'"))),
                };
                let read_write = arg1.as_deref() == Some("read_write");
                WgslType::StorageTexture { format, ir_format, read_write }
            } else {
                let sample_type = if kind.starts_with("texture_depth") {
                    GpuTextureSampleType::Depth
                } else {
                    match arg0.as_deref() {
                        Some(WgslTypeExpr::Named(s)) if s == "u32" => GpuTextureSampleType::Uint,
                        Some(WgslTypeExpr::Named(s)) if s == "i32" => GpuTextureSampleType::Sint,
                        _ => GpuTextureSampleType::Float,
                    }
                };
                let (dim, tex_type) = match kind.as_str() {
                    "texture_1d" => (GpuTextureViewDimension::D1, TextureType::Texture1d),
                    "texture_2d" | "texture_multisampled_2d" => (GpuTextureViewDimension::D2, TextureType::Texture2d),
                    "texture_2d_array" => (GpuTextureViewDimension::D2Array, TextureType::Texture2dArray),
                    "texture_3d" => (GpuTextureViewDimension::D3, TextureType::Texture3d),
                    "texture_cube" => (GpuTextureViewDimension::Cube, TextureType::TextureCube),
                    "texture_cube_array" => (GpuTextureViewDimension::CubeArray, TextureType::TextureCubeArray),
                    "texture_depth_2d" | "texture_depth_multisampled_2d" => (GpuTextureViewDimension::D2, TextureType::TextureDepth),
                    "texture_depth_2d_array" => (GpuTextureViewDimension::D2Array, TextureType::TextureDepthArray),
                    "texture_depth_cube" => (GpuTextureViewDimension::Cube, TextureType::TextureCube),
                    _ => (GpuTextureViewDimension::D2, TextureType::Texture2d),
                };
                WgslType::Texture { dim, sample_type, tex_type }
            }
        }
    })
}

pub fn wgsl_layout(ty: &WgslType, structs: &[CheckedWgslStruct]) -> (u32, u32) {
    match ty {
        WgslType::Scalar(s) | WgslType::Atomic(s) => (s.width(), s.width()),
        WgslType::Vec(n, s) => {
            let w = s.width();
            match n {
                2 => (2 * w, 2 * w),
                3 => (3 * w, 4 * w),
                _ => (4 * w, 4 * w),
            }
        }
        WgslType::Mat(c, r, s) => {
            let w = s.width();
            let col_align = if *r == 2 { 2 * w } else { 4 * w };
            (*c as u32 * col_align, col_align)
        }
        WgslType::Array(elem, len) => {
            let (es, ea) = wgsl_layout(elem, structs);
            let stride = round_up(es, ea);
            (stride * len.unwrap_or(1), ea)
        }
        WgslType::Struct(idx) => {
            let st = &structs[*idx];
            (st.byte_size.max(4), st.align.max(1))
        }
        _ => (4, 4),
    }
}

pub fn wgsl_array_stride(elem: &WgslType, structs: &[CheckedWgslStruct]) -> u32 {
    let (es, ea) = wgsl_layout(elem, structs);
    round_up(es, ea)
}

pub fn eval_wgsl_const(expr: &WgslExpr, consts: &HashMap<String, (ConstVal, WgslType)>) -> Option<ConstVal> {
    match &expr.kind {
        WgslExprKind::BoolLit(b) => Some(ConstVal::Bool(*b)),
        WgslExprKind::AbstractInt(v) => Some(ConstVal::Int(*v)),
        WgslExprKind::I32Lit(v) => Some(ConstVal::Int(i64::from(*v))),
        WgslExprKind::U32Lit(v) => Some(ConstVal::Int(i64::from(*v))),
        WgslExprKind::AbstractFloat(v) => Some(ConstVal::Float(*v)),
        WgslExprKind::F32Lit(v) | WgslExprKind::F16Lit(v) => Some(ConstVal::Float(f64::from(*v))),
        WgslExprKind::Ident(n) => consts.get(n).map(|(v, _)| *v),
        WgslExprKind::Unary(op, inner) => {
            let v = eval_wgsl_const(inner, consts)?;
            match (op, v) {
                (WgslUnaryOp::Neg, ConstVal::Int(i)) => Some(ConstVal::Int(i.wrapping_neg())),
                (WgslUnaryOp::Neg, ConstVal::Float(f)) => Some(ConstVal::Float(-f)),
                (WgslUnaryOp::Not, ConstVal::Bool(b)) => Some(ConstVal::Bool(!b)),
                (WgslUnaryOp::BitNot, ConstVal::Int(i)) => Some(ConstVal::Int(!i)),
                _ => None,
            }
        }
        WgslExprKind::Binary(op, l, r) => {
            let a = eval_wgsl_const(l, consts)?;
            let b = eval_wgsl_const(r, consts)?;
            if matches!(a, ConstVal::Float(_)) || matches!(b, ConstVal::Float(_)) {
                let (fa, fb) = (a.as_f64(), b.as_f64());
                return Some(match op {
                    WgslBinOp::Add => ConstVal::Float(fa + fb),
                    WgslBinOp::Sub => ConstVal::Float(fa - fb),
                    WgslBinOp::Mul => ConstVal::Float(fa * fb),
                    WgslBinOp::Div if fb != 0.0 => ConstVal::Float(fa / fb),
                    _ => return None,
                });
            }
            let (ia, ib) = (a.as_i64(), b.as_i64());
            Some(match op {
                WgslBinOp::Add => ConstVal::Int(ia.wrapping_add(ib)),
                WgslBinOp::Sub => ConstVal::Int(ia.wrapping_sub(ib)),
                WgslBinOp::Mul => ConstVal::Int(ia.wrapping_mul(ib)),
                WgslBinOp::Div if ib != 0 => ConstVal::Int(ia.wrapping_div(ib)),
                WgslBinOp::Rem if ib != 0 => ConstVal::Int(ia.wrapping_rem(ib)),
                WgslBinOp::Shl => ConstVal::Int(ia.wrapping_shl(ib as u32)),
                WgslBinOp::Shr => ConstVal::Int(ia.wrapping_shr(ib as u32)),
                WgslBinOp::BitAnd => ConstVal::Int(ia & ib),
                WgslBinOp::BitOr => ConstVal::Int(ia | ib),
                WgslBinOp::BitXor => ConstVal::Int(ia ^ ib),
                _ => return None,
            })
        }
        WgslExprKind::Call { callee, args } if args.len() == 1 => {
            let v = eval_wgsl_const(&args[0], consts)?;
            match callee.as_str() {
                "i32" | "u32" => Some(ConstVal::Int(v.as_i64())),
                "f32" | "f16" => Some(ConstVal::Float(v.as_f64())),
                "bool" => Some(ConstVal::Bool(v.as_i64() != 0)),
                _ => None,
            }
        }
        _ => None,
    }
}

fn infer_const_ty(val: ConstVal, expr: &WgslExpr) -> WgslType {
    match &expr.kind {
        WgslExprKind::U32Lit(_) => WgslType::Scalar(IrScalar::U32),
        WgslExprKind::I32Lit(_) => WgslType::Scalar(IrScalar::I32),
        WgslExprKind::F16Lit(_) => WgslType::Scalar(IrScalar::F16),
        WgslExprKind::F32Lit(_) => WgslType::Scalar(IrScalar::F32),
        WgslExprKind::BoolLit(_) => WgslType::Scalar(IrScalar::Bool),
        _ => match val {
            ConstVal::Bool(_) => WgslType::Scalar(IrScalar::Bool),
            ConstVal::Int(_) => WgslType::Scalar(IrScalar::I32),
            ConstVal::Float(_) => WgslType::Scalar(IrScalar::F32),
        },
    }
}

fn check_wgsl_fn_mem(
    stmts: &[WgslStmt],
    aliases: &HashMap<String, WgslType>,
    struct_map: &HashMap<String, usize>,
    structs: &[CheckedWgslStruct],
    consts: &HashMap<String, (ConstVal, WgslType)>,
    limits: &ShaderCompileLimits,
    total: &mut usize,
) -> Result<(), GpuError> {
    for s in stmts {
        match s {
            WgslStmt::Var { name, ty: Some(te), .. } | WgslStmt::Let { name, ty: Some(te), .. } => {
                if let Ok(wt) = resolve_wgsl_type(te, aliases, struct_map, consts) {
                    let (sz, _) = wgsl_layout(&wt, structs);
                    let sz = sz as usize;
                    if matches!(wt, WgslType::Array(..)) && sz > limits.max_local_array_bytes {
                        return Err(GpuError::ShaderCompile(format!(
                            "WGSL local array '{name}' size {sz} exceeds limit {}",
                            limits.max_local_array_bytes
                        )));
                    }
                    *total = total.saturating_add(sz);
                    if *total > limits.max_private_memory_bytes {
                        return Err(GpuError::ShaderCompile(format!(
                            "WGSL function memory {total} exceeds limit {}",
                            limits.max_private_memory_bytes
                        )));
                    }
                }
            }
            WgslStmt::Block(b) | WgslStmt::While { body: b, .. } => {
                check_wgsl_fn_mem(b, aliases, struct_map, structs, consts, limits, total)?;
            }
            WgslStmt::If { then_body, else_body, .. } => {
                check_wgsl_fn_mem(then_body, aliases, struct_map, structs, consts, limits, total)?;
                check_wgsl_fn_mem(else_body, aliases, struct_map, structs, consts, limits, total)?;
            }
            WgslStmt::For { init, body, .. } => {
                if let Some(i) = init {
                    check_wgsl_fn_mem(std::slice::from_ref(i.as_ref()), aliases, struct_map, structs, consts, limits, total)?;
                }
                check_wgsl_fn_mem(body, aliases, struct_map, structs, consts, limits, total)?;
            }
            WgslStmt::Loop { body, continuing, .. } => {
                check_wgsl_fn_mem(body, aliases, struct_map, structs, consts, limits, total)?;
                check_wgsl_fn_mem(continuing, aliases, struct_map, structs, consts, limits, total)?;
            }
            WgslStmt::Switch { cases, .. } => {
                for c in cases {
                    check_wgsl_fn_mem(&c.body, aliases, struct_map, structs, consts, limits, total)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn collect_reachable_globals<'a>(
    entry: usize,
    fns: &'a [WgslFnDecl],
    global_names: &HashSet<&str>,
) -> HashSet<&'a str> {
    let (_, idents) = reachable_from(fns, &[entry]);
    idents.into_iter().filter(|id| global_names.contains(id)).collect()
}

/// What the entry points `entries` (indices into `fns`) reach: per function whether it is
/// called (transitively, the entries included), and every identifier those functions and the
/// entries' `@workgroup_size` read (module globals and overrides among them).
pub(crate) fn reachable_from<'a>(fns: &'a [WgslFnDecl], entries: &[usize]) -> (Vec<bool>, HashSet<&'a str>) {
    let fn_index: HashMap<&str, usize> = fns.iter().enumerate().map(|(i, f)| (f.name.as_str(), i)).collect();
    let mut visited = vec![false; fns.len()];
    let mut stack = entries.to_vec();
    let mut used = HashSet::new();
    let mut idents = Vec::new();
    for &e in entries {
        for a in &fns[e].attrs {
            if let WgslAttr::WorkgroupSize(x, y, z) = a {
                for d in [Some(x), y.as_ref(), z.as_ref()].into_iter().flatten() {
                    collect_wgsl_expr_idents(d, &mut idents);
                }
            }
        }
    }
    used.extend(idents.drain(..));
    while let Some(fi) = stack.pop() {
        if std::mem::replace(&mut visited[fi], true) {
            continue;
        }
        collect_wgsl_stmt_idents(&fns[fi].body, &mut idents);
        for id in idents.drain(..) {
            if let Some(&callee) = fn_index.get(id) {
                if !visited[callee] {
                    stack.push(callee);
                }
            }
            used.insert(id);
        }
    }
    (visited, used)
}

fn collect_wgsl_stmt_idents<'a>(stmts: &'a [WgslStmt], out: &mut Vec<&'a str>) {
    for s in stmts {
        match s {
            WgslStmt::Block(b) => collect_wgsl_stmt_idents(b, out),
            WgslStmt::Let { init, .. }
            | WgslStmt::Const { init, .. }
            | WgslStmt::PhonyAssign(init)
            | WgslStmt::Expr(init)
            | WgslStmt::Return(Some(init)) => collect_wgsl_expr_idents(init, out),
            WgslStmt::Var { init: Some(e), .. } => collect_wgsl_expr_idents(e, out),
            WgslStmt::Assign { lhs, rhs, .. } => {
                collect_wgsl_expr_idents(lhs, out);
                collect_wgsl_expr_idents(rhs, out);
            }
            WgslStmt::IncDec { target, .. } => collect_wgsl_expr_idents(target, out),
            WgslStmt::If { cond, then_body, else_body } => {
                collect_wgsl_expr_idents(cond, out);
                collect_wgsl_stmt_idents(then_body, out);
                collect_wgsl_stmt_idents(else_body, out);
            }
            WgslStmt::Switch { expr, cases } => {
                collect_wgsl_expr_idents(expr, out);
                for c in cases {
                    collect_wgsl_stmt_idents(&c.body, out);
                }
            }
            WgslStmt::For { init, cond, update, body } => {
                if let Some(i) = init { collect_wgsl_stmt_idents(std::slice::from_ref(i.as_ref()), out); }
                if let Some(c) = cond { collect_wgsl_expr_idents(c, out); }
                if let Some(u) = update { collect_wgsl_stmt_idents(std::slice::from_ref(u.as_ref()), out); }
                collect_wgsl_stmt_idents(body, out);
            }
            WgslStmt::While { cond, body } => {
                collect_wgsl_expr_idents(cond, out);
                collect_wgsl_stmt_idents(body, out);
            }
            WgslStmt::Loop { body, continuing, break_if } => {
                collect_wgsl_stmt_idents(body, out);
                collect_wgsl_stmt_idents(continuing, out);
                if let Some(b) = break_if { collect_wgsl_expr_idents(b, out); }
            }
            _ => {}
        }
    }
}

/// The identifiers a type expression reads (its array lengths).
pub(crate) fn collect_wgsl_type_idents<'a>(ty: &'a WgslTypeExpr, out: &mut Vec<&'a str>) {
    match ty {
        WgslTypeExpr::Array(elem, len) => {
            collect_wgsl_type_idents(elem, out);
            if let Some(len) = len {
                collect_wgsl_expr_idents(len, out);
            }
        }
        WgslTypeExpr::Vec(_, t) | WgslTypeExpr::Mat(_, _, t) | WgslTypeExpr::Atomic(t) | WgslTypeExpr::Ptr(_, t) => {
            collect_wgsl_type_idents(t, out);
        }
        WgslTypeExpr::Named(_) | WgslTypeExpr::Texture { .. } => {}
    }
}

fn collect_wgsl_expr_idents<'a>(expr: &'a WgslExpr, out: &mut Vec<&'a str>) {
    match &expr.kind {
        WgslExprKind::Ident(s) => out.push(s.as_str()),
        WgslExprKind::Unary(_, a) | WgslExprKind::Bitcast { arg: a, .. } | WgslExprKind::Field(a, _) => {
            collect_wgsl_expr_idents(a, out);
        }
        WgslExprKind::Binary(_, a, b) | WgslExprKind::Index(a, b) => {
            collect_wgsl_expr_idents(a, out);
            collect_wgsl_expr_idents(b, out);
        }
        WgslExprKind::Call { callee, args } => {
            out.push(callee.as_str());
            for a in args { collect_wgsl_expr_idents(a, out); }
        }
        WgslExprKind::TypeCall { args, .. } => {
            for a in args { collect_wgsl_expr_idents(a, out); }
        }
        _ => {}
    }
}
