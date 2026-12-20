#![forbid(unsafe_code)]

//! Links one or two checked WGSL modules into one `IrModule`: entry-point selection, struct
//! registration (same-shaped structs shared between a vertex and a separate fragment module,
//! colliding names prefixed), resource globals merged per `(group, binding)` into one
//! deterministic table, stage-prefixed helpers and private globals, then the entry points.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};

use makepad_shader::shader_ids::ShaderTypeId;
use makepad_shader::shader_ir::*;
use makepad_shader::shader_ir_compute::StorageTextureFormat;
use makepad_shader::shader_output::TextureType;
use makepad_web_types::{GpuError, GpuShaderStage, GpuTextureFormat, GpuTextureSampleType, GpuTextureViewDimension};

use crate::shader_ident_id;
use crate::wgsl_ast::*;
use crate::wgsl_check::*;
use crate::emit::{spirv_image_format, ShaderInterface, VaryingSampling};
use crate::wgsl_lower::{
    lower_compute_entry, lower_helper_body, lower_render_entry, ModuleVars, PrivateVar, StorageBufBinding, TextureVar, WgslLowerEnv,
};
use crate::wgsl_lower_builtins::RESULT_STRUCTS;
use crate::wgsl_lower_expr::{has_runtime_array_or_atomic, wgsl_to_ir_ty};
use crate::ShaderCompileLimits;

/// Resource class of one reflected binding, as the HAL binds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WgslResourceKind {
    UniformBuffer,
    /// `var<storage>`; a compute `var<uniform>` also lowers to a read-only storage buffer.
    StorageBuffer { writable: bool },
    Texture,
    StorageTexture { format: GpuTextureFormat },
    Sampler { comparison: bool },
}

/// One `@group(g) @binding(b)` resource and the IR global carrying it. A binding has two
/// globals when a vertex and a separate fragment module declare it with different (layout
/// compatible) types; both are bound to the same resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WgslResourceBinding {
    pub group: u32,
    pub binding: u32,
    pub kind: WgslResourceKind,
    pub global: GlobalId,
    /// Compute storage buffers: the `wgpu_buf_words_k` param global holding the bound word count.
    pub words_global: Option<GlobalId>,
    /// Render storage buffers: the `MpWgpuBounds` field holding the bound word count.
    pub words_field: Option<u32>,
    /// Uniform and storage buffers: the smallest range the declared type fits in (a runtime
    /// array counted with one element), the WebGPU minimum binding size.
    pub min_size: u64,
}

/// Merged resource table of a linked WGSL program, sorted by `(group, binding)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WgslResourceLayout {
    pub resources: Vec<WgslResourceBinding>,
    /// The hidden `MpWgpuBounds` uniform block of a render program that reads storage buffers
    /// or writes a fragment depth.
    pub bounds_global: Option<GlobalId>,
    /// The first of its two `f32` fields holding the viewport's depth range, which a written
    /// fragment depth is clamped to.
    pub depth_range_field: Option<u32>,
    /// Sampling points indexed by fragment input location.
    pub(crate) sampling: VaryingSampling,
}

impl WgslResourceLayout {
    pub fn binding_of(&self, global: GlobalId) -> Option<&WgslResourceBinding> {
        self.resources.iter().find(|r| r.global == global)
    }

    /// The linked formats and sampling points needed by the emitter.
    pub fn shader_interface(&self) -> Result<ShaderInterface, GpuError> {
        let storage_formats = self.resources.iter().filter_map(|r| match r.kind {
            WgslResourceKind::StorageTexture { format } => Some((r.global, format)),
            _ => None,
        }).map(|(global, format)| match spirv_image_format(format) {
            Some(f) => Ok((global, f)),
            None => Err(GpuError::Validation(format!("storage texture format {format:?} is not supported"))),
        }).collect::<Result<_, _>>()?;
        Ok(ShaderInterface { storage_formats, sampling: self.sampling })
    }
}

/// One checked module and the entry points lowered from it.
pub(crate) struct LinkPart<'a> {
    pub(crate) checked: &'a CheckedWgslModule,
    pub(crate) entries: Vec<(IrStage, &'a WgslFnDecl)>,
    /// Prefix of this part's helper functions and private globals, and of its struct names
    /// that collide with another part's (empty for a single module).
    pub(crate) prefix: &'static str,
    pub(crate) workgroup: [u32; 3],
}

/// Whether the entry point `func` of `module` outputs the builtin `name`.
pub(crate) fn outputs_builtin(module: &CheckedWgslModule, func: &WgslFnDecl, name: &str) -> Result<bool, GpuError> {
    let Some(ret) = &func.ret_ty else { return Ok(false) };
    Ok(match resolve_wgsl_type(ret, &module.aliases, &module.struct_map, &module.consts)? {
        WgslType::Struct(i) => module.structs[i].fields.iter().any(|f| f.builtin.as_deref() == Some(name)),
        _ => func.ret_attrs.iter().any(|a| a.builtin_name() == Some(name)),
    })
}

/// The entry point of `stage` named `name` (the first of that stage when `None`).
pub(crate) fn pick_entry<'a>(
    checked: &'a CheckedWgslModule,
    stage: GpuShaderStage,
    name: Option<&str>,
) -> Result<(&'a WgslFnDecl, [u32; 3]), GpuError> {
    let what = match stage {
        GpuShaderStage::VERTEX => "@vertex",
        GpuShaderStage::FRAGMENT => "@fragment",
        _ => "@compute",
    };
    let ep = checked
        .reflection
        .entry_points
        .iter()
        .find(|ep| ep.stage == stage && name.is_none_or(|n| ep.name == n))
        .ok_or_else(|| {
            GpuError::ShaderCompile(match name {
                Some(n) => format!("WGSL module has no {what} entry point '{n}'"),
                None => format!("WGSL module has no {what} entry point"),
            })
        })?;
    // Its `@workgroup_size` with the pipeline's constants: not positive is a pipeline error.
    if let Some(msg) = checked.workgroup_errors.get(&ep.name) {
        return Err(GpuError::Validation(msg.clone()));
    }
    let f = checked.ast.functions.iter().find(|f| f.name == ep.name).ok_or_else(|| {
        GpuError::ShaderCompile(format!("WGSL entry point '{}' has no function", ep.name))
    })?;
    Ok((f, ep.workgroup_size))
}

#[derive(Clone, Copy, PartialEq)]
enum ResClass {
    Storage { read_write: bool },
    Uniform,
    /// A sampled texture and the scalar of its texels.
    Texture(TextureType, IrScalar, SampledTextureKind),
    StorageTexture(GpuTextureFormat, TextureType),
    Sampler(bool),
}

/// The IR's storage image for texel format `format`: of that format, or, where the IR has none,
/// of four channels of its type (the emitter declares the format itself: `storage_formats`).
pub(crate) fn ir_storage_format(format: GpuTextureFormat) -> StorageTextureFormat {
    use GpuTextureFormat::*;
    match format {
        Rgba8Unorm => StorageTextureFormat::Rgba8unorm,
        Bgra8Unorm => StorageTextureFormat::Bgra8unorm,
        Rgba16Float => StorageTextureFormat::Rgba16f,
        R32Float => StorageTextureFormat::R32f,
        Rg32Float => StorageTextureFormat::Rg32f,
        R32Uint => StorageTextureFormat::R32uint,
        R32Sint => StorageTextureFormat::R32sint,
        R8Uint | Rg8Uint | R16Uint | Rg16Uint | Rgba8Uint | Rgba16Uint | Rg32Uint | Rgb10a2Uint | Rgba32Uint => StorageTextureFormat::Rgba32uint,
        R8Sint | Rg8Sint | R16Sint | Rg16Sint | Rgba8Sint | Rgba16Sint | Rg32Sint | Rgba32Sint => StorageTextureFormat::Rgba32sint,
        _ => StorageTextureFormat::Rgba32f,
    }
}

fn classify(g: &CheckedWgslGlobal) -> Option<ResClass> {
    match (&g.space, &g.ty) {
        (WgslAddrSpace::Storage { read_write }, _) => Some(ResClass::Storage { read_write: *read_write }),
        (WgslAddrSpace::Uniform, _) => Some(ResClass::Uniform),
        (WgslAddrSpace::Workgroup | WgslAddrSpace::Private, _) => None,
        (_, WgslType::Texture { tex_type, sample_type, kind, .. }) => Some(ResClass::Texture(*tex_type, match sample_type {
            GpuTextureSampleType::Uint => IrScalar::U32,
            GpuTextureSampleType::Sint => IrScalar::I32,
            _ => IrScalar::F32,
        }, *kind)),
        (_, WgslType::StorageTexture { format, dim, .. }) => Some(ResClass::StorageTexture(*format, match dim {
            GpuTextureViewDimension::D1 => TextureType::Texture1d,
            GpuTextureViewDimension::D2Array => TextureType::Texture2dArray,
            GpuTextureViewDimension::D3 => TextureType::Texture3d,
            _ => TextureType::Texture2d,
        })),
        (_, WgslType::Sampler(cmp)) => Some(ResClass::Sampler(*cmp)),
        _ => None,
    }
}

/// What code reading texture global `global`, of class `class`, needs of it.
fn texture_var(class: ResClass, global: GlobalId, ty: TyId) -> TextureVar {
    let (tex_type, texel, sampled) = match class {
        ResClass::Texture(tex_type, texel, kind) => (tex_type, texel, Some(kind)),
        ResClass::StorageTexture(format, tt) => (tt, ir_storage_format(format).scalar(), None),
        _ => unreachable!("a texture class"),
    };
    TextureVar { global, ty, tex_type, texel, sampled }
}

/// The fixed inter-stage budget exposed by the WebGPU adapter.
pub const MAX_INTER_STAGE_SHADER_VARIABLES: u32 = 16;

/// Compare the selected entry points before lowering merges their interpolation modes.
/// A vertex entry may have extra outputs, but each fragment input needs an exact match.
fn check_varyings(parts: &[LinkPart<'_>]) -> Result<(), GpuError> {
    fn locations<'a>(
        module: &'a CheckedWgslModule,
        values: impl Iterator<Item = (&'a WgslTypeExpr, &'a [WgslAttr])>,
    ) -> Result<HashMap<u32, (WgslType, &'a str, &'a str)>, GpuError> {
        let mut map = HashMap::new();
        let mut builtins = 0;
        let mut add = |ty: WgslType, attrs: &'a [WgslAttr]| -> Result<(), GpuError> {
            let mut location = None;
            let (mut mode, mut sampling) = ("perspective", "center");
            for attr in attrs {
                match attr {
                    WgslAttr::Location(l) => location = Some(*l),
                    WgslAttr::Builtin(name, _) if name != "position" => builtins += 1,
                    WgslAttr::Interpolate(m, s) => {
                        mode = m.as_str();
                        sampling = s.as_deref().unwrap_or(if mode == "flat" { "first" } else { "center" });
                    }
                    _ => {}
                }
            }
            if let Some(loc) = location {
                if loc >= MAX_INTER_STAGE_SHADER_VARIABLES {
                    return Err(GpuError::Validation(format!("inter-stage @location({loc}) exceeds maxInterStageShaderVariables")));
                }
                if map.insert(loc, (ty, mode, sampling)).is_some() {
                    return Err(GpuError::Validation(format!("duplicate inter-stage @location({loc})")));
                }
            }
            Ok(())
        };
        for (ty, attrs) in values {
            let ty = resolve_wgsl_type(ty, &module.aliases, &module.struct_map, &module.consts)?;
            if let WgslType::Struct(i) = ty {
                for (field, decl) in module.structs[i].fields.iter().zip(&module.ast.structs[i].fields) {
                    add(field.ty.clone(), &decl.attrs)?;
                }
            } else {
                add(ty, attrs)?;
            }
        }
        if map.len() + builtins > MAX_INTER_STAGE_SHADER_VARIABLES as usize {
            return Err(GpuError::Validation("stage exceeds maxInterStageShaderVariables".into()));
        }
        Ok(map)
    }

    let entry = |stage| parts.iter().find_map(|part| part.entries.iter()
        .find(|(s, _)| *s == stage).map(|(_, f)| (part.checked, *f)));
    let Some((vs, v)) = entry(IrStage::Vertex) else { return Ok(()) };
    let outputs = locations(vs, v.ret_ty.iter().map(|ty| (ty, v.ret_attrs.as_slice())))?;
    let Some((fs, f)) = entry(IrStage::Fragment) else { return Ok(()) };
    let inputs = locations(fs, f.params.iter().map(|p| (&p.ty, p.attrs.as_slice())))?;
    for (loc, input) in inputs {
        if outputs.get(&loc) != Some(&input) {
            return Err(GpuError::Validation(format!("fragment input @location({loc}) has no matching vertex output")));
        }
    }
    Ok(())
}

/// Lowers `parts` into one module. A single part keeps its names; two parts (a vertex and a
/// separate fragment module) get their prefixes.
/// `pipeline`: a pipeline compile, which specialises the overrides and checks what WebGPU
/// checks at pipeline creation; else a module compile (`createShaderModule`).
pub(crate) fn link_wgsl(
    parts: &[LinkPart<'_>],
    allow_f16: bool,
    pipeline: bool,
    limits: &ShaderCompileLimits,
) -> Result<(IrModule, WgslResourceLayout), GpuError> {
    let is_compute = parts.iter().any(|p| p.entries.iter().any(|(s, _)| *s == IrStage::Compute));
    let mut m = IrModule::new();
    // Render samplers are bound per draw. A Metal compute dispatch binds no samplers, so a
    // kernel declares its samplers `constexpr` from the layout's sampler table instead.
    m.dynamic_samplers = !is_compute;
    if is_compute {
        m.workgroup = parts[0].workgroup;
    } else if pipeline {
        check_varyings(parts)?;
    }
    let vec2f = m.vec_ty(2, IrScalar::F32);
    let vec3f = m.vec_ty(3, IrScalar::F32);
    let vec4f = m.vec_ty(4, IrScalar::F32);
    let vec3u = m.vec_ty(3, IrScalar::U32);

    let reach: Vec<Reach<'_>> = parts.iter().map(reach_of).collect();
    for (part, r) in parts.iter().zip(&reach) {
        // What the entry points read, and the array lengths of the globals they read.
        let mut idents: Vec<&str> = r.idents.iter().copied().collect();
        for g in part.checked.ast.globals.iter().filter(|g| r.idents.contains(g.name.as_str())) {
            if let Some(te) = &g.ty {
                collect_wgsl_type_idents(te, &mut idents);
            }
        }
        // ... and what the overrides among them are initialised from, transitively.
        let mut seen: HashSet<&str> = idents.iter().copied().collect();
        let mut next = 0;
        while let Some(&id) = idents.get(next) {
            next += 1;
            let Some(init) = part.checked.ast.overrides.iter().find(|ov| ov.name == id).and_then(|ov| ov.init.as_ref()) else { continue };
            let mut deps = Vec::new();
            collect_wgsl_expr_idents(init, &mut deps);
            idents.extend(deps.into_iter().filter(|d| seen.insert(*d)));
        }
        if let Some(name) = idents.iter().find(|id| part.checked.unset_overrides.contains(**id)) {
            return Err(GpuError::Validation(format!(
                "pipeline constant '{name}' has no initializer and no value was supplied"
            )));
        }
        if pipeline {
            if let Some(msg) = idents.iter().find_map(|id| part.checked.override_errors.get(*id)) {
                return Err(GpuError::Validation(msg.clone()));
            }
        }
    }
    let (struct_tys, field_ix) = register_structs(&mut m, parts, allow_f16);
    // Helper structs for atomicCompareExchangeWeak
    let [cas_u32, cas_i32] = [("MpAtomicCasU32", TY_U32), ("MpAtomicCasI32", TY_I32)].map(|(name, ty)| {
        m.synthetic_struct(name, vec![
            IrField { name: shader_ident_id("old_value"), ty },
            IrField { name: shader_ident_id("exchanged"), ty: TY_BOOL },
        ])
    });
    let (part_res, mut layout, bounds_ubo, mut used_names) =
        register_resources(&mut m, parts, &reach, &struct_tys, is_compute, allow_f16)?;

    let mut envs = Vec::with_capacity(parts.len());
    let mut helpers = Vec::with_capacity(parts.len());
    for ((pi, part), mut vars) in parts.iter().enumerate().zip(part_res) {
        register_module_vars(&mut m, part, &reach[pi], &mut used_names, &struct_tys[pi], allow_f16, &mut vars);
        let (fn_map, fn_privates, defs) = register_helpers(&mut m, part, &reach[pi].fns, &struct_tys[pi], &vars.private_vars, allow_f16)?;
        helpers.push(defs);
        envs.push(WgslLowerEnv {
            checked: part.checked,
            allow_f16,
            struct_tys: &struct_tys[pi],
            field_ix: &field_ix,
            cas_u32,
            cas_i32,
            bounds_ubo,
            depth_range_field: layout.depth_range_field,
            vars,
            fn_map,
            fn_privates,
            vec2f,
            vec3f,
            vec4f,
            vec3u,
            pipeline,
            max_ir_exprs: limits.max_ir_exprs,
            folded_exprs: Cell::new(0),
        });
    }
    for (env, defs) in envs.iter().zip(helpers) {
        for (fid, func) in defs {
            lower_helper_body(&mut m, env, fid, func)?;
        }
    }
    for (env, part) in envs.iter().zip(parts) {
        for &(stage, f) in &part.entries {
            match stage {
                IrStage::Compute => lower_compute_entry(&mut m, env, f)?,
                s => lower_render_entry(&mut m, env, f, s, &mut layout.sampling)?,
            }
        }
    }
    Ok((m, layout))
}

/// What a part's selected entry points use: per function whether it is reached, and the
/// identifiers the reached code reads (only the resources it binds are registered).
struct Reach<'a> {
    fns: Vec<bool>,
    idents: HashSet<&'a str>,
    /// The identifiers read outside effect-free phony assignments: a resource only those name
    /// stays in the layout and out of the program.
    bound: HashSet<&'a str>,
}

fn reach_of<'a>(part: &LinkPart<'a>) -> Reach<'a> {
    let fns = &part.checked.ast.functions;
    let mut entries: Vec<usize> = part
        .entries
        .iter()
        .filter_map(|(_, f)| fns.iter().position(|g| std::ptr::eq(g, *f)))
        .collect();
    // A module with no stages still needs all its helper bodies checked.
    if part.entries.is_empty() {
        entries.extend(0..fns.len());
    }
    let (reached, idents) = reachable_from(fns, &entries);
    let bound = bound_idents(fns, &reached);
    Reach { fns: reached, idents, bound }
}

/// For each struct of `b`, the struct of `a` of the same name and shape (field names, offsets
/// and types, nested structs matched the same way), found as a greatest fixpoint.
fn same_shape_structs(a: &[CheckedWgslStruct], b: &[CheckedWgslStruct]) -> Vec<Option<usize>> {
    fn same_ty(ta: &WgslType, tb: &WgslType, map: &[Option<usize>]) -> bool {
        match (ta, tb) {
            (WgslType::Struct(x), WgslType::Struct(y)) => map[*y] == Some(*x),
            (WgslType::Array(ea, na), WgslType::Array(eb, nb)) => na == nb && same_ty(ea, eb, map),
            (WgslType::Ptr(sa, ea), WgslType::Ptr(sb, eb)) => sa == sb && same_ty(ea, eb, map),
            _ => ta == tb,
        }
    }
    let mut map: Vec<Option<usize>> =
        b.iter().map(|s| a.iter().position(|x| x.name == s.name)).collect();
    loop {
        let mut changed = false;
        for i in 0..b.len() {
            let Some(j) = map[i] else { continue };
            let same = a[j].fields.len() == b[i].fields.len()
                && a[j].fields.iter().zip(&b[i].fields).all(|(fa, fb)| {
                    fa.name == fb.name && fa.byte_offset == fb.byte_offset && same_ty(&fa.ty, &fb.ty, &map)
                });
            if !same {
                map[i] = None;
                changed = true;
            }
        }
        if !changed {
            return map;
        }
    }
}

fn unique_name(used: &mut HashSet<String>, base: &str, prefix: &str) -> String {
    let mut name = base.to_string();
    if used.contains(&name) {
        name = format!("{prefix}{base}");
    }
    let mut n = 1;
    while used.contains(&name) {
        name = format!("{prefix}{base}_{n}");
        n += 1;
    }
    used.insert(name.clone());
    name
}

/// The most bytes of a uniform buffer a pipeline binds.
const MAX_UNIFORM_BYTES: u32 = 65_536;

/// Linker-made struct names a WGSL struct must not take (besides `RESULT_STRUCTS`).
const RESERVED_STRUCTS: [&str; 3] = ["MpWgpuBounds", "MpAtomicCasU32", "MpAtomicCasI32"];

/// The IR struct of every part's structs (`TY_VOID` for a struct only storage buffers hold,
/// read word by word), and, for each IR struct with padding fields, the IR field of each of
/// its WGSL fields.
fn register_structs(
    m: &mut IrModule,
    parts: &[LinkPart<'_>],
    allow_f16: bool,
) -> (Vec<Vec<TyId>>, HashMap<u32, Vec<u32>>) {
    let mut out: Vec<Vec<TyId>> = Vec::with_capacity(parts.len());
    let mut field_ix = HashMap::new();
    let mut used: HashSet<String> = RESERVED_STRUCTS.iter().chain(&RESULT_STRUCTS).map(|n| n.to_string()).collect();
    for (pi, part) in parts.iter().enumerate() {
        let structs = &part.checked.structs;
        let shared = if pi == 0 {
            vec![None; structs.len()]
        } else {
            same_shape_structs(&parts[0].checked.structs, structs)
        };
        let mut tys = vec![TY_VOID; structs.len()];
        for (i, s) in structs.iter().enumerate() {
            if has_runtime_array_or_atomic(&WgslType::Struct(i), structs) {
                continue;
            }
            if let Some(j) = shared[i] {
                tys[i] = out[0][j];
                continue;
            }
            let name = unique_name(&mut used, &s.name, part.prefix);
            let idx = m.structs.len() as u32;
            m.structs.push(IrStruct {
                name: shader_ident_id(&name),
                synth: s.name.strip_prefix("__").and_then(|n| RESULT_STRUCTS.into_iter().find(|r| *r == n)),
                pod: ShaderTypeId::VOID,
                fields: Vec::new(),
            });
            tys[i] = m.ty(IrTy::Struct(idx));
        }
        let mut done: Vec<bool> = shared.iter().map(Option::is_some).collect();
        for i in 0..structs.len() {
            fill_struct(m, structs, &tys, i, &mut done, &mut field_ix, allow_f16);
        }
        out.push(tys);
    }
    (out, field_ix)
}

/// The struct a field of type `ty` holds (directly or as array elements).
pub(crate) fn nested_struct(ty: &WgslType) -> Option<usize> {
    match ty {
        WgslType::Struct(j) => Some(*j),
        WgslType::Array(e, _) => nested_struct(e),
        _ => None,
    }
}

/// Fills the IR fields of WGSL struct `i` (its nested structs first, so their IR layout is
/// known). Where the IR's natural layout would place a field before its WGSL `byte_offset`
/// (an `@align` / `@size` gap) or end the struct before its WGSL size, explicit padding
/// fields fill the gap, so the emitted struct keeps the host-visible offsets.
fn fill_struct(
    m: &mut IrModule,
    structs: &[CheckedWgslStruct],
    tys: &[TyId],
    i: usize,
    done: &mut [bool],
    field_ix: &mut HashMap<u32, Vec<u32>>,
    allow_f16: bool,
) {
    if std::mem::replace(&mut done[i], true) || tys[i] == TY_VOID {
        return;
    }
    let IrTy::Struct(ir_idx) = *m.get(tys[i]) else { return };
    for f in &structs[i].fields {
        if let Some(j) = nested_struct(&f.ty) {
            fill_struct(m, structs, tys, j, done, field_ix, allow_f16);
        }
    }
    let s = &structs[i];
    let names: HashSet<&str> = s.fields.iter().map(|f| f.name.as_str()).collect();
    // Only a uniform block is read with the struct's own layout, and none is larger.
    let buffer_sized = s.byte_size <= MAX_UNIFORM_BYTES;
    let mut fields = Vec::with_capacity(s.fields.len());
    let mut ix = Vec::with_capacity(s.fields.len());
    let (mut end, mut align, mut pad_no, mut padded) = (0u32, 1u32, 0u32, false);
    let mut pad_to = |fields: &mut Vec<IrField>, end: &mut u32, to: u32| {
        let mut pad = |fields: &mut Vec<IrField>, ty: TyId| {
            while names.contains(format!("_mp_pad{pad_no}").as_str()) {
                pad_no += 1;
            }
            fields.push(IrField { name: shader_ident_id(&format!("_mp_pad{pad_no}")), ty });
            pad_no += 1;
        };
        while round_up(*end, 4) + 4 <= to {
            *end = round_up(*end, 4) + 4;
            pad(fields, TY_U32);
        }
        if allow_f16 && round_up(*end, 2) + 2 <= to {
            *end = round_up(*end, 2) + 2;
            pad(fields, TY_F16);
        }
    };
    for f in &s.fields {
        let ty = wgsl_to_ir_ty(m, &f.ty, tys, allow_f16);
        if buffer_sized {
            let (size, fa) = ir_layout(m, ty);
            if f.byte_offset > round_up(end, fa) {
                pad_to(&mut fields, &mut end, f.byte_offset);
                padded = true;
            }
            end = round_up(end, fa) + size;
            align = align.max(fa);
        }
        ix.push(fields.len() as u32);
        fields.push(IrField { name: shader_ident_id(&f.name), ty });
    }
    if buffer_sized && s.byte_size > round_up(end, align) {
        pad_to(&mut fields, &mut end, s.byte_size);
        padded = true;
    }
    m.structs[ir_idx as usize].fields = fields;
    if padded {
        field_ix.insert(ir_idx, ix);
    }
}

/// Per-part resources, the merged layout, the hidden bounds block, and every global name taken.
type ResourceTables<'a> = (Vec<ModuleVars<'a>>, WgslResourceLayout, Option<(GlobalId, TyId)>, HashSet<String>);

/// Registers every part's resources in `(group, binding, part)` order. A second declaration of
/// a binding of the same class and IR type shares the first's global; of another type in the
/// same class it gets its own global (bound to the same resource); of another class, an error.
fn register_resources<'a>(
    m: &mut IrModule,
    parts: &[LinkPart<'a>],
    reach: &[Reach<'_>],
    struct_tys: &[Vec<TyId>],
    is_compute: bool,
    allow_f16: bool,
) -> Result<ResourceTables<'a>, GpuError> {
    let mut decls: Vec<(u32, u32, usize, &CheckedWgslGlobal, ResClass)> = Vec::new();
    for (pi, part) in parts.iter().enumerate() {
        for g in part.checked.globals.iter().filter(|g| reach[pi].bound.contains(g.name.as_str())) {
            if let Some(class) = classify(g) {
                let key = (g.group.unwrap_or(u32::MAX), g.binding.unwrap_or(u32::MAX));
                decls.push((key.0, key.1, pi, g, class));
            }
        }
    }
    decls.sort_by_key(|d| (d.0, d.1, d.2));
    let u32_arr_ty = m.ty(IrTy::Array(TY_U32, 0));
    let mut next_binding = 0u32;
    let mut next_sampler = 0u32;
    let mut storage_slot = 0u32;

    // Render storage buffers read their bound word counts from a hidden MpWgpuBounds block.
    let bindings = || decls.chunk_by(|a, b| (a.0, a.1) == (b.0, b.1));
    let render_storage = if is_compute {
        0
    } else {
        bindings().filter(|ds| ds.iter().any(|d| matches!(d.4, ResClass::Storage { .. }))).count()
    };
    // A written fragment depth is clamped to the range of the viewport, also held there.
    let mut depth_range_field = None;
    for part in parts {
        for (stage, f) in &part.entries {
            if *stage == IrStage::Fragment && outputs_builtin(part.checked, f, "frag_depth")? {
                depth_range_field = Some(render_storage as u32);
            }
        }
    }
    let bounds_ubo = if render_storage == 0 && depth_range_field.is_none() {
        None
    } else {
        let mut fields: Vec<IrField> = (0..render_storage)
            .map(|k| IrField { name: shader_ident_id(&format!("wgpu_buf_words_{k}")), ty: TY_U32 })
            .collect();
        if depth_range_field.is_some() {
            fields.extend(["wgpu_depth_min", "wgpu_depth_max"].map(|n| IrField { name: shader_ident_id(n), ty: TY_F32 }));
        }
        let bty = m.synthetic_struct("MpWgpuBounds", fields);
        let bg = m.global(IrGlobalKind::Io(IrIo::UniformBuffer), shader_ident_id("mp_wgpu_bounds"), bty);
        m.globals[bg as usize].binding = Some(next_binding);
        next_binding += 1;
        Some((bg, bty))
    };

    let mut part_res: Vec<_> = parts.iter().map(|_| ModuleVars::default()).collect();
    let mut layout = WgslResourceLayout { bounds_global: bounds_ubo.map(|b| b.0), depth_range_field, ..Default::default() };
    // The compiler's own globals keep their names: a user resource of the same name is renamed.
    let mut used_names: HashSet<String> = (0..decls.len())
        .flat_map(|k| [format!("wgpu_buf_words_{k}"), format!("s_{k}")])
        .chain(["mp_wgpu_bounds".to_string()])
        .collect();

    for declarations in bindings() {
        // Each run declares a single binding. Only this suffix can contain a shared global.
        let first = layout.resources.len();
        for &(group, binding, pi, g, class) in declarations {
            let min_size = if matches!(class, ResClass::Storage { .. } | ResClass::Uniform) {
                u64::from(wgsl_layout(&g.ty, &parts[pi].checked.structs).0)
            } else {
                0
            };
            let (ir, ty, kind) = match class {
                // A fragment stage writes a read_write buffer too; no vertex stage reaches one.
                ResClass::Storage { read_write } => (
                    IrGlobalKind::Io(IrIo::Storage(read_write)), u32_arr_ty,
                    WgslResourceKind::StorageBuffer { writable: read_write },
                ),
                ResClass::Uniform if is_compute => (
                    IrGlobalKind::Io(IrIo::Storage(false)), u32_arr_ty, WgslResourceKind::StorageBuffer { writable: false },
                ),
                ResClass::Uniform => (
                    IrGlobalKind::Io(IrIo::UniformBuffer),
                    wgsl_to_ir_ty(m, &g.ty, &struct_tys[pi], allow_f16),
                    WgslResourceKind::UniformBuffer,
                ),
                // The HAL backs 1D textures with a single row. Keep the logical type for
                // binding compatibility and coordinate lowering, and emit the physical type.
                ResClass::Texture(tt, ..) | ResClass::StorageTexture(_, tt) => {
                    let physical = if tt == TextureType::Texture1d { TextureType::Texture2d } else { tt };
                    let ty = m.ty(IrTy::Texture(physical));
                    match class {
                        ResClass::StorageTexture(format, _) => (
                            IrGlobalKind::StorageTexture(ir_storage_format(format)), ty, WgslResourceKind::StorageTexture { format },
                        ),
                        _ => (IrGlobalKind::Io(IrIo::Texture(physical)), ty, WgslResourceKind::Texture),
                    }
                }
                ResClass::Sampler(comparison) => (
                    IrGlobalKind::Sampler(next_sampler), m.ty(IrTy::Sampler(comparison)), WgslResourceKind::Sampler { comparison },
                ),
            };
            if class != declarations[0].4 {
                return Err(GpuError::Validation(format!(
                    "WGSL @group({group}) @binding({binding}) is declared with incompatible binding types in the vertex and fragment stages"
                )));
            }
            // Same class implies the same IR kind. A uniform's struct type can still differ.
            let shared = layout.resources[first..].iter_mut().find(|r| m.globals[r.global as usize].ty == ty);
            let entry = if let Some(entry) = shared {
                entry.min_size = entry.min_size.max(min_size);
                *entry
            } else {
                let name = if let IrGlobalKind::Sampler(slot) = ir {
                    next_sampler += 1;
                    format!("s_{slot}")
                } else {
                    unique_name(&mut used_names, &g.name, &format!("{}g{group}b{binding}_", parts[pi].prefix))
                };
                let global = m.global(ir, shader_ident_id(&name), ty);
                let mut entry = WgslResourceBinding {
                    group, binding, kind, global, min_size, words_global: None, words_field: None,
                };
                if matches!(kind, WgslResourceKind::StorageBuffer { .. }) {
                    m.globals[global as usize].binding = Some(storage_slot);
                    if is_compute {
                        entry.words_global = Some(m.global(
                            IrGlobalKind::Io(IrIo::Uniform),
                            shader_ident_id(&format!("wgpu_buf_words_{storage_slot}")),
                            TY_U32,
                        ));
                    } else {
                        entry.words_field = Some(storage_slot);
                    }
                    storage_slot += 1;
                } else {
                    m.globals[global as usize].binding = Some(next_binding);
                    next_binding += 1;
                    if let ResClass::Texture(_, scalar @ (IrScalar::I32 | IrScalar::U32), _) = class {
                        m.integer_textures.insert(global, scalar);
                    }
                }
                layout.resources.push(entry);
                entry
            };
            let vars = &mut part_res[pi];
            let global = entry.global;
            match kind {
                WgslResourceKind::StorageBuffer { writable } => {
                    let buf = StorageBufBinding {
                        global, writable, words_global: entry.words_global, words_ubo_field: entry.words_field,
                    };
                    vars.storage_bufs.insert(&g.name, (buf, &g.ty));
                }
                WgslResourceKind::UniformBuffer => {
                    vars.uniform_bufs.insert(&g.name, (global, ty));
                }
                WgslResourceKind::Texture | WgslResourceKind::StorageTexture { .. } => {
                    vars.textures.insert(&g.name, texture_var(class, global, ty));
                }
                WgslResourceKind::Sampler { .. } => {
                    let IrGlobalKind::Sampler(slot) = m.globals[global as usize].kind else { unreachable!() };
                    vars.samplers.insert(&g.name, slot);
                }
            }
        }
    }
    Ok((part_res, layout, bounds_ubo, used_names))
}

/// Registers the workgroup and private variables a part's entry points reach (`reached`
/// identifiers), renamed away from every global name already taken (the linker's own and the
/// resources'). Workgroup arrays hold scalars and vectors: a variable of other values
/// (matrices, structs, nested arrays, bools) is a word array its values load from and store to
/// as storage values do.
fn register_module_vars<'a>(
    m: &mut IrModule,
    part: &LinkPart<'a>,
    reached: &Reach<'_>,
    used: &mut HashSet<String>,
    struct_tys: &[TyId],
    allow_f16: bool,
    vars: &mut ModuleVars<'a>,
) {
    let mut helper_reads = None;
    let render = part.entries.iter().any(|(stage, _)| *stage != IrStage::Compute);
    for g in &part.checked.globals {
        if !matches!(g.space, WgslAddrSpace::Workgroup | WgslAddrSpace::Private) || !reached.idents.contains(g.name.as_str()) {
            continue;
        }
        let name = shader_ident_id(&unique_name(used, &format!("{}{}", part.prefix, g.name), "mp_"));
        let elem = match &g.ty {
            WgslType::Array(elem, Some(_)) => &**elem,
            other => other,
        };
        let typed = matches!(elem, WgslType::Scalar(s) | WgslType::Vec(_, s) | WgslType::Atomic(s) if *s != IrScalar::Bool);
        match g.space {
            WgslAddrSpace::Workgroup if !typed => {
                let words = wgsl_layout(&g.ty, &part.checked.structs).0.div_ceil(4).max(1);
                let ty = m.ty(IrTy::Array(TY_U32, words));
                let global = m.global(IrGlobalKind::Io(IrIo::Workgroup), name, ty);
                let words = StorageBufBinding { global, words_global: None, words_ubo_field: None, writable: true };
                vars.storage_bufs.insert(&g.name, (words, &g.ty));
            }
            WgslAddrSpace::Workgroup => {
                let (ir_ty, scalar_wrapped) = match &g.ty {
                    WgslType::Array(elem, Some(n)) => {
                        let et = wgsl_to_ir_ty(m, elem, struct_tys, allow_f16);
                        (m.ty(IrTy::Array(et, *n)), false)
                    }
                    other => {
                        let et = wgsl_to_ir_ty(m, other, struct_tys, allow_f16);
                        (m.ty(IrTy::Array(et, 1)), true)
                    }
                };
                let wg = m.global(IrGlobalKind::Io(IrIo::Workgroup), name, ir_ty);
                vars.workgroup_vars.insert(&g.name, (wg, ir_ty, scalar_wrapped));
            }
            WgslAddrSpace::Private => {
                let ir_ty = wgsl_to_ir_ty(m, &g.ty, struct_tys, allow_f16);
                // Only variables shared with a render stage's helper need module storage.
                // Otherwise a mutable local has exactly the invocation lifetime.
                let reads = helper_reads.get_or_insert_with(|| {
                    let fns = &part.checked.ast.functions;
                    let helpers: Vec<_> = fns.iter().zip(&reached.fns).map(|(f, &used)|
                        used && !part.entries.iter().any(|(_, entry)| std::ptr::eq(f, *entry))).collect();
                    bound_idents(fns, &helpers)
                });
                let var = if render && reads.contains(g.name.as_str()) {
                    PrivateVar::Global(m.global(IrGlobalKind::Io(IrIo::Varying), name, ir_ty))
                } else {
                    PrivateVar::Entry
                };
                vars.private_vars.insert(&g.name, (var, ir_ty));
            }
            _ => {}
        }
    }
}

type HelperFns<'a> = (
    HashMap<&'a str, (FuncId, Vec<(TyId, bool)>, TyId)>,
    HashMap<&'a str, Vec<&'a str>>,
    Vec<(FuncId, &'a WgslFnDecl)>,
);

/// For each function of `part`, the entry point's private variables (by their order in the
/// module) it and the functions it calls use.
fn entry_privates(part: &LinkPart<'_>, private_vars: &HashMap<&str, (PrivateVar, TyId)>) -> Vec<BTreeSet<usize>> {
    let fns = &part.checked.ast.functions;
    let vars: HashMap<&str, usize> = part.checked.globals.iter().enumerate()
        .filter(|(_, g)| matches!(private_vars.get(g.name.as_str()), Some((PrivateVar::Entry, _))))
        .map(|(i, g)| (g.name.as_str(), i)).collect();
    let mut uses = vec![BTreeSet::new(); fns.len()];
    if vars.is_empty() {
        return uses;
    }
    let index: HashMap<&str, usize> = fns.iter().enumerate().map(|(i, f)| (f.name.as_str(), i)).collect();
    let calls: Vec<Vec<usize>> = fns.iter().map(|f| callees(f).filter_map(|n| index.get(n).copied()).collect()).collect();
    // The checker has ruled out recursion.
    for i in dependency_order(&calls).unwrap_or_default() {
        let mut used: BTreeSet<usize> = fn_idents(&fns[i]).into_iter().filter_map(|n| vars.get(n).copied()).collect();
        for &callee in &calls[i] {
            used.extend(&uses[callee]);
        }
        uses[i] = used;
    }
    uses
}

/// Pre-registers the non-entry helper functions a part's entry points call (`fn_<prefix><name>`).
fn register_helpers<'a>(
    m: &mut IrModule,
    part: &LinkPart<'a>,
    reached: &[bool],
    struct_tys: &[TyId],
    private_vars: &HashMap<&str, (PrivateVar, TyId)>,
    allow_f16: bool,
) -> Result<HelperFns<'a>, GpuError> {
    let checked = part.checked;
    let privates = entry_privates(part, private_vars);
    let mut fn_privates = HashMap::new();
    let mut fn_map = HashMap::new();
    let mut defs = Vec::new();
    for (fi, f) in checked.ast.functions.iter().enumerate() {
        let entry = f.attrs.iter().any(|a| matches!(a, WgslAttr::Vertex | WgslAttr::Fragment | WgslAttr::Compute));
        if entry || !reached[fi] {
            continue;
        }
        let ret = match &f.ret_ty {
            Some(rt) => {
                let wt = resolve_wgsl_type(rt, &checked.aliases, &checked.struct_map, &checked.consts)?;
                wgsl_to_ir_ty(m, &wt, struct_tys, allow_f16)
            }
            None => TY_VOID,
        };
        let mut ir_params = Vec::new();
        let mut sig_params = Vec::new();
        for p in &f.params {
            let wt = resolve_wgsl_type(&p.ty, &checked.aliases, &checked.struct_map, &checked.consts)?;
            let (pt, inout) = match wt {
                WgslType::Ptr(_, inner) => (wgsl_to_ir_ty(m, &inner, struct_tys, allow_f16), true),
                other => (wgsl_to_ir_ty(m, &other, struct_tys, allow_f16), false),
            };
            sig_params.push((pt, inout));
            ir_params.push(IrParam { name: shader_ident_id(&p.name), shadow: 0, ty: pt, inout });
        }
        if !privates[fi].is_empty() {
            let names: Vec<&str> = privates[fi].iter().map(|&i| checked.globals[i].name.as_str()).collect();
            for name in &names {
                // No source name starts with a digit.
                ir_params.push(IrParam { name: shader_ident_id(&format!("0{name}")), shadow: 0, ty: private_vars[*name].1, inout: true });
            }
            fn_privates.insert(f.name.as_str(), names);
        }
        let fid = m.functions.len() as FuncId;
        let mut ir_f = IrFunction::new(format!("fn_{}{}", part.prefix, f.name), ret);
        ir_f.params = ir_params;
        m.functions.push(ir_f);
        fn_map.insert(f.name.as_str(), (fid, sig_params, ret));
        defs.push((fid, f));
    }
    Ok((fn_map, fn_privates, defs))
}
