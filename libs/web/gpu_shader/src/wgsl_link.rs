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
use makepad_web_types::{GpuError, GpuShaderStage};

use crate::shader_ident_id;
use crate::wgsl_ast::*;
use crate::wgsl_check::*;
use crate::wgsl_lower::{
    lower_compute_entry, lower_helper_body, lower_render_entry, StorageBufBinding, WgslLowerEnv,
};
use crate::wgsl_lower_expr::{has_runtime_array_or_atomic, wgsl_to_ir_ty};
use crate::ShaderCompileLimits;

/// Resource class of one reflected binding, as the HAL binds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WgslResourceKind {
    UniformBuffer,
    /// `var<storage>`; a compute `var<uniform>` also lowers to a read-only storage buffer.
    StorageBuffer { writable: bool },
    Texture,
    StorageTexture,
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
    /// The hidden `MpWgpuBounds` uniform block of a render program that reads storage buffers.
    pub bounds_global: Option<GlobalId>,
}

impl WgslResourceLayout {
    pub fn binding_of(&self, global: GlobalId) -> Option<&WgslResourceBinding> {
        self.resources.iter().find(|r| r.global == global)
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
    Texture(TextureType),
    StorageTexture(StorageTextureFormat),
    Sampler(bool),
}

fn classify(g: &CheckedWgslGlobal) -> Option<ResClass> {
    match (&g.space, &g.ty) {
        (WgslAddrSpace::Storage { read_write }, _) => Some(ResClass::Storage { read_write: *read_write }),
        (WgslAddrSpace::Uniform, _) => Some(ResClass::Uniform),
        (WgslAddrSpace::Workgroup | WgslAddrSpace::Private, _) => None,
        (_, WgslType::Texture { tex_type, .. }) => Some(ResClass::Texture(*tex_type)),
        (_, WgslType::StorageTexture { ir_format, .. }) => Some(ResClass::StorageTexture(*ir_format)),
        (_, WgslType::Sampler(cmp)) => Some(ResClass::Sampler(*cmp)),
        _ => None,
    }
}

/// Per-part name maps of the resource globals a part's code reads.
#[derive(Default)]
struct PartResources {
    storage_bufs: HashMap<String, (StorageBufBinding, WgslType)>,
    uniform_bufs: HashMap<String, (GlobalId, TyId, WgslType)>,
    textures: HashMap<String, (GlobalId, TyId, TextureType, bool)>,
    samplers: HashMap<String, u32>,
}

/// A created resource global and what a second declaration of its binding must match to share it.
struct Created {
    class: ResClass,
    kind: IrGlobalKind,
    ty: TyId,
    storage: Option<StorageBufBinding>,
    sampler_slot: u32,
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
        if let Some(name) = idents.iter().find(|id| part.checked.unset_overrides.contains(**id)) {
            return Err(GpuError::Validation(format!(
                "pipeline constant '{name}' has no initializer and no value was supplied"
            )));
        }
        if pipeline {
            check_vertex_storage(part)?;
        }
    }
    let (struct_tys, field_ix) = register_structs(&mut m, parts, allow_f16);
    // Helper structs for atomicCompareExchangeWeak
    let cas_u32 = m.synthetic_struct(
        "MpAtomicCasU32",
        vec![
            IrField { name: shader_ident_id("old_value"), ty: TY_U32 },
            IrField { name: shader_ident_id("exchanged"), ty: TY_BOOL },
        ],
    );
    let cas_i32 = m.synthetic_struct(
        "MpAtomicCasI32",
        vec![
            IrField { name: shader_ident_id("old_value"), ty: TY_I32 },
            IrField { name: shader_ident_id("exchanged"), ty: TY_BOOL },
        ],
    );
    let (part_res, layout, bounds_ubo, mut used_names) =
        register_resources(&mut m, parts, &reach, &struct_tys, is_compute, allow_f16)?;

    let mut envs = Vec::with_capacity(parts.len());
    let mut helpers = Vec::with_capacity(parts.len());
    for ((pi, part), res) in parts.iter().enumerate().zip(part_res) {
        let (workgroup_vars, private_vars) = register_module_vars(&mut m, part, &mut used_names, &struct_tys[pi], allow_f16);
        let (fn_map, defs) = register_helpers(&mut m, part, &reach[pi].fns, &struct_tys[pi], allow_f16)?;
        helpers.push(defs);
        envs.push(WgslLowerEnv {
            checked: part.checked,
            is_compute,
            allow_f16,
            struct_tys: struct_tys[pi].clone(),
            field_ix: field_ix.clone(),
            cas_struct_u32: Some(cas_u32),
            cas_struct_i32: Some(cas_i32),
            bounds_ubo,
            storage_bufs: res.storage_bufs,
            uniform_bufs: res.uniform_bufs,
            workgroup_vars,
            private_vars,
            textures: res.textures,
            samplers: res.samplers,
            fn_map,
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
                s => lower_render_entry(&mut m, env, f, s)?,
            }
        }
    }
    Ok((m, layout))
}

/// A vertex stage writes no storage buffer: a `read_write` one its vertex entry reaches makes
/// the pipeline's (auto or explicit) layout invalid.
fn check_vertex_storage(part: &LinkPart<'_>) -> Result<(), GpuError> {
    let fns = &part.checked.ast.functions;
    let entries: Vec<usize> = part
        .entries
        .iter()
        .filter(|(s, _)| *s == IrStage::Vertex)
        .filter_map(|(_, f)| fns.iter().position(|g| std::ptr::eq(g, *f)))
        .collect();
    if entries.is_empty() {
        return Ok(());
    }
    let (_, idents) = reachable_from(fns, &entries);
    let writable = part.checked.globals.iter().find(|g| {
        matches!(g.space, WgslAddrSpace::Storage { read_write: true }) && idents.contains(g.name.as_str())
    });
    match writable {
        Some(g) => Err(GpuError::Validation(format!(
            "WGSL vertex stage uses read_write storage buffer '{}'; vertex shaders cannot write storage",
            g.name
        ))),
        None => Ok(()),
    }
}

/// What a part's selected entry points use: per function whether it is reached, and the
/// identifiers the reached code reads (only these resources are registered and bound).
struct Reach<'a> {
    fns: Vec<bool>,
    idents: HashSet<&'a str>,
}

fn reach_of<'a>(part: &LinkPart<'a>) -> Reach<'a> {
    let fns = &part.checked.ast.functions;
    let entries: Vec<usize> = part
        .entries
        .iter()
        .filter_map(|(_, f)| fns.iter().position(|g| std::ptr::eq(g, *f)))
        .collect();
    let (fns, idents) = reachable_from(fns, &entries);
    Reach { fns, idents }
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

/// Linker-made struct names a WGSL struct must not take.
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
    let mut used: HashSet<String> = RESERVED_STRUCTS.iter().map(|n| n.to_string()).collect();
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
                synth: None,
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
fn nested_struct(ty: &WgslType) -> Option<usize> {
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
        let (size, fa) = ir_layout(m, ty);
        if f.byte_offset > round_up(end, fa) {
            pad_to(&mut fields, &mut end, f.byte_offset);
            padded = true;
        }
        ix.push(fields.len() as u32);
        fields.push(IrField { name: shader_ident_id(&f.name), ty });
        end = round_up(end, fa) + size;
        align = align.max(fa);
    }
    if s.byte_size > round_up(end, align) {
        pad_to(&mut fields, &mut end, s.byte_size);
        padded = true;
    }
    m.structs[ir_idx as usize].fields = fields;
    if padded {
        field_ix.insert(ir_idx, ix);
    }
}

/// Per-part resources, the merged layout, the hidden bounds block, and every global name taken.
type ResourceTables = (Vec<PartResources>, WgslResourceLayout, Option<(GlobalId, TyId)>, HashSet<String>);

/// Registers every part's resources in `(group, binding, part)` order. A second declaration of
/// a binding of the same class and IR type shares the first's global; of another type in the
/// same class it gets its own global (bound to the same resource); of another class, an error.
fn register_resources(
    m: &mut IrModule,
    parts: &[LinkPart<'_>],
    reach: &[Reach<'_>],
    struct_tys: &[Vec<TyId>],
    is_compute: bool,
    allow_f16: bool,
) -> Result<ResourceTables, GpuError> {
    let mut decls: Vec<(u32, u32, usize, &CheckedWgslGlobal, ResClass)> = Vec::new();
    for (pi, part) in parts.iter().enumerate() {
        for g in part.checked.globals.iter().filter(|g| reach[pi].idents.contains(g.name.as_str())) {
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
    let render_storage: BTreeSet<(u32, u32)> = decls
        .iter()
        .filter(|d| !is_compute && matches!(d.4, ResClass::Storage { .. }))
        .map(|d| (d.0, d.1))
        .collect();
    let bounds_ubo = if render_storage.is_empty() {
        None
    } else {
        let fields = (0..render_storage.len())
            .map(|k| IrField { name: shader_ident_id(&format!("wgpu_buf_words_{k}")), ty: TY_U32 })
            .collect();
        let bty = m.synthetic_struct("MpWgpuBounds", fields);
        let bg = m.global(IrGlobalKind::Io(IrIo::UniformBuffer), shader_ident_id("mp_wgpu_bounds"), bty);
        m.globals[bg as usize].binding = Some(next_binding);
        next_binding += 1;
        Some((bg, bty))
    };

    let mut part_res: Vec<PartResources> = parts.iter().map(|_| PartResources::default()).collect();
    let mut layout = WgslResourceLayout { resources: Vec::new(), bounds_global: bounds_ubo.map(|b| b.0) };
    let mut created: HashMap<(u32, u32), Vec<(GlobalId, Created)>> = HashMap::new();
    // The compiler's own globals keep their names: a user resource of the same name is renamed.
    let mut used_names: HashSet<String> = (0..decls.len())
        .flat_map(|k| [format!("wgpu_buf_words_{k}"), format!("s_{k}")])
        .chain(["mp_wgpu_bounds".to_string()])
        .collect();

    for (group, binding, pi, g, class) in decls {
        let is_buffer_class = |c: ResClass| matches!(c, ResClass::Storage { .. } | ResClass::Uniform);
        let compute_buffer = is_compute && is_buffer_class(class);
        let min_size = if is_buffer_class(class) {
            u64::from(wgsl_layout(&g.ty, &parts[pi].checked.structs).0)
        } else {
            0
        };
        let (kind, ty) = match class {
            // A render stage writes a `read_write` buffer too: a fragment stage may, and a vertex
            // stage that reaches one fails the pipeline (`check_vertex_storage`).
            ResClass::Storage { read_write } => (IrGlobalKind::Io(IrIo::Storage(read_write)), u32_arr_ty),
            ResClass::Uniform if is_compute => (IrGlobalKind::Io(IrIo::Storage(false)), u32_arr_ty),
            ResClass::Uniform => (
                IrGlobalKind::Io(IrIo::UniformBuffer),
                wgsl_to_ir_ty(m, &g.ty, &struct_tys[pi], allow_f16),
            ),
            ResClass::Texture(tt) => (IrGlobalKind::Io(IrIo::Texture(tt)), m.ty(IrTy::Texture(tt))),
            ResClass::StorageTexture(fmt) => {
                (IrGlobalKind::StorageTexture(fmt), m.ty(IrTy::Texture(TextureType::Texture2d)))
            }
            ResClass::Sampler(cmp) => (IrGlobalKind::Sampler(0), m.ty(IrTy::Sampler(cmp))),
        };
        let existing = created.entry((group, binding)).or_default();
        // Both stages bind one resource: the same binding type (buffer class and access,
        // texture dimension, storage format, sampler kind), or the pipeline has no layout.
        if existing.first().is_some_and(|(_, first)| first.class != class) {
            return Err(GpuError::Validation(format!(
                "WGSL @group({group}) @binding({binding}) is declared with incompatible binding types in the vertex and fragment stages"
            )));
        }
        let shared = existing.iter().find(|(_, c)| c.ty == ty && c.kind == kind);
        let res = &mut part_res[pi];
        if let Some((gid, c)) = shared {
            if let Some(r) = layout.resources.iter_mut().find(|r| r.global == *gid) {
                r.min_size = r.min_size.max(min_size);
            }
            match class {
                _ if c.storage.is_some() => {
                    res.storage_bufs.insert(g.name.clone(), (c.storage.unwrap(), g.ty.clone()));
                }
                ResClass::Uniform => {
                    res.uniform_bufs.insert(g.name.clone(), (*gid, ty, g.ty.clone()));
                }
                ResClass::Texture(tt) => {
                    res.textures.insert(g.name.clone(), (*gid, ty, tt, false));
                }
                ResClass::StorageTexture(_) => {
                    res.textures.insert(g.name.clone(), (*gid, ty, TextureType::Texture2d, true));
                }
                ResClass::Sampler(_) => {
                    res.samplers.insert(g.name.clone(), c.sampler_slot);
                }
                ResClass::Storage { .. } => {}
            }
            continue;
        }

        let mut entry = WgslResourceBinding {
            group,
            binding,
            kind: WgslResourceKind::UniformBuffer,
            global: 0,
            words_global: None,
            words_field: None,
            min_size,
        };
        let mut storage = None;
        let mut sampler_slot = 0;
        let gid = if let ResClass::Sampler(cmp) = class {
            sampler_slot = next_sampler;
            next_sampler += 1;
            let sg = m.global(IrGlobalKind::Sampler(sampler_slot), shader_ident_id(&format!("s_{sampler_slot}")), ty);
            m.globals[sg as usize].binding = Some(next_binding);
            next_binding += 1;
            res.samplers.insert(g.name.clone(), sampler_slot);
            entry.kind = WgslResourceKind::Sampler { comparison: cmp };
            sg
        } else {
            let name = unique_name(&mut used_names, &g.name, &format!("{}g{group}b{binding}_", parts[pi].prefix));
            let gid = m.global(kind, shader_ident_id(&name), ty);
            match class {
                ResClass::Storage { .. } | ResClass::Uniform if compute_buffer || matches!(class, ResClass::Storage { .. }) => {
                    let writable = matches!(kind, IrGlobalKind::Io(IrIo::Storage(true)));
                    m.globals[gid as usize].binding = Some(storage_slot);
                    let (wg, wf) = if is_compute {
                        let ug = m.global(
                            IrGlobalKind::Io(IrIo::Uniform),
                            shader_ident_id(&format!("wgpu_buf_words_{storage_slot}")),
                            TY_U32,
                        );
                        (Some(ug), None)
                    } else {
                        (None, Some(storage_slot))
                    };
                    let sb = StorageBufBinding { global: gid, words_global: wg, words_ubo_field: wf, writable };
                    res.storage_bufs.insert(g.name.clone(), (sb, g.ty.clone()));
                    storage = Some(sb);
                    entry.kind = WgslResourceKind::StorageBuffer { writable };
                    entry.words_global = wg;
                    entry.words_field = wf;
                    storage_slot += 1;
                }
                ResClass::Uniform => {
                    m.globals[gid as usize].binding = Some(next_binding);
                    next_binding += 1;
                    res.uniform_bufs.insert(g.name.clone(), (gid, ty, g.ty.clone()));
                }
                ResClass::Texture(tt) => {
                    m.globals[gid as usize].binding = Some(next_binding);
                    next_binding += 1;
                    res.textures.insert(g.name.clone(), (gid, ty, tt, false));
                    entry.kind = WgslResourceKind::Texture;
                }
                _ => {
                    m.globals[gid as usize].binding = Some(next_binding);
                    next_binding += 1;
                    res.textures.insert(g.name.clone(), (gid, ty, TextureType::Texture2d, true));
                    entry.kind = WgslResourceKind::StorageTexture;
                }
            }
            gid
        };
        entry.global = gid;
        layout.resources.push(entry);
        existing.push((gid, Created { class, kind, ty, storage, sampler_slot }));
    }
    Ok((part_res, layout, bounds_ubo, used_names))
}

type ModuleVars = (
    HashMap<String, (GlobalId, TyId, bool)>,
    HashMap<String, (GlobalId, TyId)>,
);

/// Registers a part's workgroup and private variables, renamed away from every global name
/// already taken (the linker's own and the resources').
fn register_module_vars(
    m: &mut IrModule,
    part: &LinkPart<'_>,
    used: &mut HashSet<String>,
    struct_tys: &[TyId],
    allow_f16: bool,
) -> ModuleVars {
    let mut workgroup_vars = HashMap::new();
    let mut private_vars = HashMap::new();
    for g in &part.checked.globals {
        if !matches!(g.space, WgslAddrSpace::Workgroup | WgslAddrSpace::Private) {
            continue;
        }
        let name = shader_ident_id(&unique_name(used, &format!("{}{}", part.prefix, g.name), "mp_"));
        match g.space {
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
                workgroup_vars.insert(g.name.clone(), (wg, ir_ty, scalar_wrapped));
            }
            WgslAddrSpace::Private => {
                let ir_ty = wgsl_to_ir_ty(m, &g.ty, struct_tys, allow_f16);
                let pg = m.global(IrGlobalKind::Io(IrIo::Varying), name, ir_ty);
                private_vars.insert(g.name.clone(), (pg, ir_ty));
            }
            _ => {}
        }
    }
    (workgroup_vars, private_vars)
}

type HelperFns<'a> = (
    HashMap<String, (FuncId, Vec<(TyId, bool)>, TyId)>,
    Vec<(FuncId, &'a WgslFnDecl)>,
);

/// Pre-registers the non-entry helper functions a part's entry points call (`fn_<prefix><name>`).
fn register_helpers<'a>(
    m: &mut IrModule,
    part: &LinkPart<'a>,
    reached: &[bool],
    struct_tys: &[TyId],
    allow_f16: bool,
) -> Result<HelperFns<'a>, GpuError> {
    let checked = part.checked;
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
        let fid = m.functions.len() as FuncId;
        let mut ir_f = IrFunction::new(format!("fn_{}{}", part.prefix, f.name), ret);
        ir_f.params = ir_params;
        m.functions.push(ir_f);
        fn_map.insert(f.name.clone(), (fid, sig_params, ret));
        defs.push((fid, f));
    }
    Ok((fn_map, defs))
}
