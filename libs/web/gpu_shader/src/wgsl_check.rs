#![forbid(unsafe_code)]

//! WGSL 1.0 type resolution, `override` specialization, byte-layout computation,
//! resource cap checking, and `layout: "auto"` bind-group reflection.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use makepad_shader::shader_ir::IrScalar;
use makepad_shader::shader_output::TextureType;
use makepad_web_types::{
    GpuBindGroupLayoutEntry, GpuBindingType, GpuError, GpuShaderStage, GpuTextureFormat,
    GpuTextureSampleType, GpuTextureViewDimension, WgslEntryPointInfo, WgslModuleReflection,
    WgslOverrideInfo,
};

use crate::wgsl_ast::*;
use crate::wgsl_const::{CVal, ConstEval, Fault, Sk};
use crate::wgsl_expand::expand_functions;
use crate::wgsl_lower_const::{override_cval, ModuleScope, MAX_STORED_CONST_LEAVES};
use crate::wgsl_sema::{check_functions, check_pointer_type, initializer_result, initializer_type, type_lengths, ModuleDecls};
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

/// A pipeline constant converted to its override's type: an integer truncates and must fit,
/// a float must round to a finite value.
fn supplied_override(v: f64, ty: &WgslType) -> Result<ConstVal, String> {
    let int = |lo: f64, hi: f64| {
        let t = v.trunc();
        if (lo..=hi).contains(&t) { Ok(ConstVal::Int(t as i64)) } else { Err(format!("{v} is out of range")) }
    };
    match ty {
        WgslType::Scalar(IrScalar::Bool) => Ok(ConstVal::Bool(v != 0.0)),
        WgslType::Scalar(IrScalar::I32) => int(f64::from(i32::MIN), f64::from(i32::MAX)),
        WgslType::Scalar(IrScalar::U32) => int(0.0, f64::from(u32::MAX)),
        // f16's largest finite value is 65504; from 65520 on a value rounds to infinity.
        WgslType::Scalar(IrScalar::F16) if v.abs() >= 65520.0 => Err(format!("{v} does not fit f16")),
        WgslType::Scalar(IrScalar::F32) if !(v as f32).is_finite() => Err(format!("{v} does not fit f32")),
        _ => Ok(ConstVal::Float(v)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampledTextureKind {
    Sampled,
    Multisampled,
    External,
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
        kind: SampledTextureKind,
        dim: GpuTextureViewDimension,
        sample_type: GpuTextureSampleType,
        tex_type: TextureType,
    },
    StorageTexture {
        dim: GpuTextureViewDimension,
        format: GpuTextureFormat,
        access: WgslAccess,
    },
}

#[derive(Clone, Debug)]
pub struct CheckedWgslField {
    pub name: String,
    pub ty: WgslType,
    pub byte_offset: u32,
    pub location: Option<u32>,
    pub builtin: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CheckedWgslStruct {
    pub name: String,
    pub fields: Vec<CheckedWgslField>,
    pub byte_size: u32,
    pub align: u32,
    pub(crate) flags: u8,
}

pub(crate) const HAS_BOOL: u8 = 1;
pub(crate) const HAS_ATOMIC: u8 = 2;
pub(crate) const HAS_RUNTIME_ARRAY: u8 = 4;
pub(crate) const NON_STORABLE: u8 = 8;
pub(crate) const NON_CONSTRUCTIBLE: u8 = NON_STORABLE | HAS_ATOMIC | HAS_RUNTIME_ARRAY;

impl WgslType {
    /// Struct layout folds each field's flags once, so shared subtypes cost one lookup.
    pub(crate) fn flags(&self, structs: &[CheckedWgslStruct]) -> u8 {
        let mut ty = self;
        let mut flags = 0;
        while let Self::Array(elem, len) = ty {
            if len.is_none() { flags |= HAS_RUNTIME_ARRAY; }
            ty = elem;
        }
        flags | match ty {
            Self::Struct(i) => structs[*i].flags,
            Self::Scalar(IrScalar::Bool) | Self::Vec(_, IrScalar::Bool) => HAS_BOOL,
            Self::Scalar(_) | Self::Vec(..) | Self::Mat(..) => 0,
            Self::Atomic(_) => HAS_ATOMIC,
            _ => NON_STORABLE,
        }
    }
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
    /// Per override without a supplied value, its initializer's override-expression error: a
    /// pipeline whose entry point reads the override fails.
    pub override_errors: HashMap<String, String>,
}

/// A module-scope type or constant, by its place among the declarations of its kind.
#[derive(Clone, Copy)]
enum Decl {
    Alias(usize),
    Struct(usize),
    Const(usize),
    Override(usize),
}

fn attr_names<'a>(attrs: &'a [WgslAttr], names: &mut Vec<&'a str>) {
    for a in attrs {
        if let WgslAttr::Int(_, e) = a { collect_wgsl_expr_idents(e, names); }
    }
}

/// The types and constants of `ast`, each after those it names.
fn declaration_order(ast: &WgslAst) -> Result<Vec<Decl>, GpuError> {
    let decls: Vec<Decl> = (0..ast.aliases.len()).map(Decl::Alias)
        .chain((0..ast.structs.len()).map(Decl::Struct))
        .chain((0..ast.consts.len()).map(Decl::Const))
        .chain((0..ast.overrides.len()).map(Decl::Override))
        .collect();
    let name_of = |d: Decl| match d {
        Decl::Alias(i) => (ast.aliases[i].name.as_str(), ast.aliases[i].span),
        Decl::Struct(i) => (ast.structs[i].name.as_str(), ast.structs[i].span),
        Decl::Const(i) => (ast.consts[i].name.as_str(), ast.consts[i].span),
        Decl::Override(i) => (ast.overrides[i].name.as_str(), ast.overrides[i].span),
    };
    let fail = |d: Decl, msg: String| {
        let (name, at) = name_of(d);
        Err(GpuError::ShaderCompile(format!("WGSL line {}:{}: '{name}' {msg}", at.line, at.col)))
    };
    let index: HashMap<&str, usize> = decls.iter().enumerate().map(|(i, d)| (name_of(*d).0, i)).collect();
    let runtime: HashSet<_> = ast.globals.iter().map(|g| g.name.as_str())
        .chain(ast.functions.iter().map(|f| f.name.as_str())).collect();
    let mut uses = Vec::with_capacity(decls.len());
    for &d in &decls {
        let mut names = Vec::new();
        let (ty, init) = match d {
            Decl::Alias(i) => (Some(&ast.aliases[i].ty), None),
            Decl::Const(i) => (ast.consts[i].ty.as_ref(), Some(&ast.consts[i].init)),
            Decl::Override(i) => {
                attr_names(&ast.overrides[i].attrs, &mut names);
                (ast.overrides[i].ty.as_ref(), ast.overrides[i].init.as_ref())
            }
            Decl::Struct(i) => {
                for f in &ast.structs[i].fields {
                    attr_names(&f.attrs, &mut names);
                    collect_wgsl_type_idents(&f.ty, &mut names);
                }
                (None, None)
            }
        };
        if let Some(ty) = ty { collect_wgsl_type_idents(ty, &mut names); }
        if let Some(init) = init { collect_wgsl_expr_idents(init, &mut names); }
        if let Some(n) = names.iter().find(|n| runtime.contains(**n)) {
            return fail(d, format!("depends on the runtime value '{n}'"));
        }
        let used: Vec<usize> = names.iter().filter_map(|n| index.get(n).copied()).collect();
        if let (Decl::Const(_), Some(&o)) = (d, used.iter().find(|&&u| matches!(decls[u], Decl::Override(_)))) {
            return fail(d, format!("is a constant and depends on the override '{}'", name_of(decls[o]).0));
        }
        uses.push(used);
    }
    match dependency_order(&uses) {
        Ok(order) => Ok(order.into_iter().map(|i| decls[i]).collect()),
        Err(i) => fail(decls[i], "is defined in terms of itself".into()),
    }
}

/// Entry-point builtins have fixed types and directions. A name occurs at
/// most once on each side, including fields of different struct parameters.
fn builtin_type(stage: GpuShaderStage, input: bool, name: &str) -> Option<WgslType> {
    use GpuShaderStage as Stage;
    use IrScalar::{Bool, F32, U32};
    use WgslType::{Scalar, Vec};
    Some(match (stage, input, name) {
        (Stage::VERTEX, true, "vertex_index" | "instance_index") => Scalar(U32),
        (Stage::VERTEX, false, "position") | (Stage::FRAGMENT, true, "position") => Vec(4, F32),
        (Stage::FRAGMENT, true, "front_facing") => Scalar(Bool),
        (Stage::FRAGMENT, true, "sample_index") | (Stage::FRAGMENT, _, "sample_mask") => Scalar(U32),
        (Stage::FRAGMENT, false, "frag_depth") => Scalar(F32),
        (Stage::COMPUTE, true, "global_invocation_id" | "local_invocation_id" | "workgroup_id" | "num_workgroups") => Vec(3, U32),
        (Stage::COMPUTE, true, "local_invocation_index" | "global_invocation_index" | "workgroup_index"
            | "subgroup_size" | "subgroup_invocation_id") => Scalar(U32),
        _ => return None,
    })
}

/// The builtins only one stage has.
const STAGE_BUILTINS: [(GpuShaderStage, &[&str]); 2] = [
    (GpuShaderStage::FRAGMENT, &[
        "textureSample", "textureSampleBias", "textureSampleCompare", "dpdx", "dpdxCoarse", "dpdxFine", "dpdy", "dpdyCoarse",
        "dpdyFine", "fwidth", "fwidthCoarse", "fwidthFine", "discard",
    ]),
    (GpuShaderStage::COMPUTE, &["storageBarrier", "textureBarrier", "workgroupBarrier", "workgroupUniformLoad"]),
];

/// The attribute `kind` with the value `v`, which must be one it takes.
fn int_attr(kind: WgslIntAttr, v: &CVal) -> Result<WgslAttr, String> {
    let n = match *v {
        CVal::AInt(n) => i32::try_from(n).map(i64::from).map_err(|_| format!("{n} does not fit i32"))?,
        CVal::I32(n) => i64::from(n),
        CVal::U32(n) => i64::from(n),
        _ => return Err("the value is no integer".into()),
    };
    let n = u32::try_from(n).map_err(|_| format!("{n} is negative"))?;
    Ok(match kind {
        WgslIntAttr::Group => WgslAttr::Group(n),
        WgslIntAttr::Binding => WgslAttr::Binding(n),
        WgslIntAttr::Location => WgslAttr::Location(n),
        WgslIntAttr::Id => WgslAttr::Id(n),
        WgslIntAttr::Align if n.is_power_of_two() => WgslAttr::Align(n),
        WgslIntAttr::Align => return Err(format!("{n} is not a power of two")),
        WgslIntAttr::Size if n > 0 => WgslAttr::Size(n),
        WgslIntAttr::Size => return Err("the size is not positive".into()),
    })
}

/// Replaces each integer attribute's argument with its value.
fn resolve_int_attrs(attrs: &mut [WgslAttr], scope: &ModuleScope<'_>) -> Result<(), GpuError> {
    for attr in attrs {
        let WgslAttr::Int(kind, e) = attr else { continue };
        let eval = ConstEval::new(scope);
        let v = match eval.eval(e) {
            _ if eval.override_seen.get() => Err("the value is no const-expression".into()),
            Ok(v) => int_attr(*kind, &v),
            Err(Fault::Error(msg)) => Err(msg),
            Err(Fault::NotConst) => Err("the value is no const-expression".into()),
        };
        *attr = v.map_err(|msg| {
            let name = format!("{kind:?}").to_lowercase();
            GpuError::ShaderCompile(format!("WGSL line {}:{}: invalid @{name}: {msg}", e.span.line, e.span.col))
        })?;
    }
    Ok(())
}

/// The nodes `0..uses.len()` with those each one uses before it, or one that uses itself.
pub(crate) fn dependency_order(uses: &[Vec<usize>]) -> Result<Vec<usize>, usize> {
    let mut order = Vec::with_capacity(uses.len());
    // 0 unseen, 1 on the current path, 2 done
    let mut state = vec![0u8; uses.len()];
    for root in 0..uses.len() {
        let mut path = vec![(root, 0usize)];
        while let Some((n, next)) = path.pop() {
            if next == 0 {
                if state[n] == 2 { continue; }
                state[n] = 1;
            }
            let Some(&used) = uses[n].get(next) else {
                state[n] = 2;
                order.push(n);
                continue;
            };
            path.push((n, next + 1));
            match state[used] {
                0 => path.push((used, 0)),
                1 => return Err(used),
                _ => {}
            }
        }
    }
    Ok(order)
}

/// Whether memory can hold a `ty`; `runtime`: with a size known only once a buffer is bound.
fn check_storable(ty: &WgslType, structs: &[CheckedWgslStruct], runtime: bool) -> Result<(), String> {
    match ty {
        WgslType::Array(_, None) if !runtime => Err("a runtime-sized array must be a storage buffer or its last member".into()),
        WgslType::Struct(i) if !runtime && structs[*i].flags & HAS_RUNTIME_ARRAY != 0 => Err(format!("struct '{}' ends in a runtime-sized array", structs[*i].name)),
        WgslType::Array(elem, _) => check_storable(elem, structs, false),
        WgslType::Scalar(_) | WgslType::Vec(..) | WgslType::Mat(..) | WgslType::Atomic(_) | WgslType::Struct(_) => Ok(()),
        _ => Err(format!("{ty:?} cannot be stored in memory")),
    }
}

/// Whether a module variable in `space` can have type `ty`.
fn check_global_type(space: WgslAddrSpace, ty: &WgslType, structs: &[CheckedWgslStruct]) -> Result<(), String> {
    if space == WgslAddrSpace::Handle {
        return match ty {
            WgslType::Texture { .. } | WgslType::StorageTexture { .. } | WgslType::Sampler(_) => Ok(()),
            _ => Err(format!("a variable of type {ty:?} needs an address space")),
        };
    }
    let storage = matches!(space, WgslAddrSpace::Storage { .. });
    check_storable(ty, structs, storage)?;
    let shared = storage || space == WgslAddrSpace::Uniform;
    let flags = ty.flags(structs);
    if shared && flags & HAS_BOOL != 0 {
        return Err("a buffer cannot hold a bool".into());
    }
    if flags & HAS_ATOMIC != 0 && !matches!(space, WgslAddrSpace::Workgroup | WgslAddrSpace::Storage { read_write: true }) {
        return Err(format!("{space:?} memory cannot hold an atomic"));
    }
    Ok(())
}

/// The layout of `sd`, whose members have the types `tys`, themselves laid out in `structs`.
/// Writes out the array lengths in `ty` that the scalar constants alone do not give. Whether an
/// override takes part in one: until a pipeline gives its value, a length that is none stands as 1.
fn settle_lengths(ty: &mut WgslTypeExpr, scope: &ModuleScope<'_>) -> Result<bool, GpuError> {
    let mut sized = false;
    let mut error = None;
    type_lengths(ty, &mut |len| {
        let eval = ConstEval::new(scope);
        let value = eval.eval(len);
        let unset = eval.override_seen.get() && scope.ast.unspecialized;
        sized |= eval.override_seen.get();
        let n = match value {
            Ok(CVal::AInt(n)) => n,
            Ok(CVal::I32(n)) => n.into(),
            Ok(CVal::U32(n)) => n.into(),
            Ok(_) => { error.get_or_insert("an array length must be an integer".to_string()); return }
            Err(Fault::Error(_)) if unset => 1,
            Err(Fault::Error(msg)) => { error.get_or_insert(msg); return }
            Err(Fault::NotConst) => return,
        };
        let n = if unset && !(1..=i64::from(u32::MAX)).contains(&n) { 1 } else { n };
        if !matches!(eval_wgsl_const(len, scope.consts), Some(ConstVal::Int(v)) if v == n) { len.kind = WgslExprKind::AbstractInt(n); }
    });
    error.map_or(Ok(sized), |msg| Err(GpuError::ShaderCompile(format!("WGSL {msg}"))))
}

fn lay_out_struct(sd: &WgslStructDef, tys: Vec<WgslType>, structs: &[CheckedWgslStruct]) -> Result<CheckedWgslStruct, GpuError> {
    let Some(last) = tys.len().checked_sub(1) else {
        return Err(GpuError::ShaderCompile(format!("WGSL struct '{}' has no members", sd.name)));
    };
    let mut fields: Vec<CheckedWgslField> = Vec::with_capacity(tys.len());
    let (mut offset, mut align) = (0u32, 1u32);
    let mut flags = 0;
    let mut names = HashSet::new();
    for (i, (f, ty)) in sd.fields.iter().zip(tys).enumerate() {
        let bad = |msg: String| {
            GpuError::ShaderCompile(format!("WGSL line {}:{}: member '{}' of struct '{}' {msg}", f.span.line, f.span.col, f.name, sd.name))
        };
        if !names.insert(f.name.as_str()) {
            return Err(bad("is declared twice".into()));
        }
        let unsized_array = matches!(ty, WgslType::Array(_, None));
        check_storable(&ty, structs, unsized_array && i == last).map_err(bad)?;
        if f.attrs.iter().any(|a| matches!(a, WgslAttr::Invariant)) && !f.attrs.iter().any(|a| a.builtin_name() == Some("position")) {
            return Err(bad("is @invariant but no @builtin(position)".into()));
        }
        let (mut size, mut al) = wgsl_layout(&ty, structs);
        let mut location = None;
        let mut builtin = None;
        for attr in &f.attrs {
            match attr {
                WgslAttr::Align(a) if a % al != 0 => return Err(bad(format!("has @align({a}), no multiple of its type's {al}"))),
                WgslAttr::Align(a) => al = *a,
                WgslAttr::Size(_) if unsized_array => return Err(bad("has a runtime size and takes no @size".into())),
                WgslAttr::Size(s) if *s < size => return Err(bad(format!("has @size({s}), less than its type's {size}"))),
                WgslAttr::Size(s) => size = *s,
                WgslAttr::Location(l) => location = Some(*l),
                WgslAttr::Builtin(b, _) => builtin = Some(b.clone()),
                _ => {}
            }
        }
        offset = layout_round_up(offset, al);
        flags |= ty.flags(structs);
        fields.push(CheckedWgslField { name: f.name.clone(), ty, byte_offset: offset, location, builtin });
        offset = offset.saturating_add(size);
        align = align.max(al);
    }
    // WGSL: the end of the last member, rounded up to the alignment (2 for a lone f16).
    let byte_size = layout_round_up(offset, align);
    check_type_size(byte_size, &format!("struct '{}'", sd.name))?;
    Ok(CheckedWgslStruct { name: sd.name.clone(), fields, byte_size, align, flags })
}

pub fn check_wgsl_module(
    mut ast: WgslAst,
    overrides: &[(String, f64)],
    limits: &ShaderCompileLimits,
) -> Result<CheckedWgslModule, GpuError> {
    let mut consts: HashMap<String, (ConstVal, WgslType)> = HashMap::new();
    let mut aliases: HashMap<String, WgslType> = HashMap::new();
    let mut structs: Vec<CheckedWgslStruct> = Vec::new();
    let mut struct_map: HashMap<String, usize> = HashMap::new();

    for (i, sd) in ast.structs.iter().enumerate() {
        if sd.fields.len() > limits.max_struct_fields {
            return Err(GpuError::ShaderCompile(format!(
                "WGSL struct '{}' exceeds max_struct_fields ({})",
                sd.name, limits.max_struct_fields
            )));
        }
        struct_map.insert(sd.name.clone(), i);
    }

    structs.extend(ast.structs.iter().map(|sd| CheckedWgslStruct { name: sd.name.clone(), fields: Vec::new(), byte_size: 0, align: 1, flags: 0 }));

    let override_map: HashMap<&str, f64> = overrides.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    // A pipeline constant names an override by its `@id`, or by its name when it has none.
    let override_key = |ov: &WgslOverrideDecl| match ov.attrs.iter().find_map(|a| if let WgslAttr::Id(n) = a { Some(*n) } else { None }) {
        Some(n) => n.to_string(),
        None => ov.name.clone(),
    };
    let mut refl_overrides = Vec::new();
    let mut unset_overrides = HashSet::new();
    let mut override_ids = HashSet::new();
    let mut const_values: HashMap<String, CVal> = HashMap::new();
    let mut const_leaves = 0usize;
    let mut override_sized: HashSet<String> = HashSet::new();

    // 1. Resolve the types and evaluate the constants, each after those it names
    for decl in declaration_order(&ast)? {
        match decl {
            Decl::Alias(i) => {
                let mut te = ast.aliases[i].ty.clone();
                let scope = ModuleScope { ast: &ast, aliases: &aliases, struct_map: &struct_map, structs: &structs, consts: &consts, vals: &const_values };
                if settle_lengths(&mut te, &scope)? { override_sized.insert(ast.aliases[i].name.clone()); }
                let ty = resolve_wgsl_type(&te, &aliases, &struct_map, &consts)?;
                aliases.insert(ast.aliases[i].name.clone(), ty);
                ast.aliases[i].ty = te;
            }
            Decl::Const(i) => {
                let c = &ast.consts[i];
                let scope = ModuleScope { ast: &ast, aliases: &aliases, struct_map: &struct_map, structs: &structs, consts: &consts, vals: &const_values };
                let value = scope.const_value(c)?;
                let scalar = match value {
                    Some(CVal::Bool(b)) => ConstVal::Bool(b),
                    Some(CVal::AInt(v)) => ConstVal::Int(v),
                    Some(CVal::I32(v)) => ConstVal::Int(i64::from(v)),
                    Some(CVal::U32(v)) => ConstVal::Int(i64::from(v)),
                    _ => eval_wgsl_const(&c.init, &consts).unwrap_or(ConstVal::Int(0)),
                };
                let ty = match &c.ty {
                    Some(te) => resolve_wgsl_type(te, &aliases, &struct_map, &consts)?,
                    None => infer_const_ty(scalar, &c.init),
                };
                consts.insert(c.name.clone(), (scalar, ty));
                if let Some(v) = value {
                    const_leaves += v.leaves();
                    if const_leaves > MAX_STORED_CONST_LEAVES {
                        return Err(GpuError::ShaderCompile(format!(
                            "WGSL module constants hold more than {MAX_STORED_CONST_LEAVES} scalars"
                        )));
                    }
                    const_values.insert(c.name.clone(), v);
                }
            }
            Decl::Override(i) => {
                let mut attrs = std::mem::take(&mut ast.overrides[i].attrs);
                let scope = ModuleScope { ast: &ast, aliases: &aliases, struct_map: &struct_map, structs: &structs, consts: &consts, vals: &const_values };
                resolve_int_attrs(&mut attrs, &scope)?;
                ast.overrides[i].attrs = attrs;
                let ov = &ast.overrides[i];
                let id = ov.attrs.iter().find_map(|a| if let WgslAttr::Id(n) = a { Some(*n) } else { None });
                if id.is_some_and(|id| id > u32::from(u16::MAX) || !override_ids.insert(id)) {
                    return Err(GpuError::ShaderCompile(format!("invalid or duplicate WGSL @id on '{}'", ov.name)));
                }
                let init_val = ov.init.as_ref().and_then(|e| eval_wgsl_const(e, &consts));
                let default_val = init_val.unwrap_or(ConstVal::Float(0.0));
                let ty = match &ov.ty {
                    Some(te) => resolve_wgsl_type(te, &aliases, &struct_map, &consts)?,
                    None => match &ov.init {
                        Some(e) => infer_const_ty(default_val, e),
                        None => return Err(GpuError::ShaderCompile(format!("WGSL override '{}' needs a type or initializer", ov.name))),
                    },
                };
                if !matches!(ty, WgslType::Scalar(_)) {
                    return Err(GpuError::ShaderCompile(format!("WGSL override '{}' must be scalar", ov.name)));
                }
                // An override with no initializer has no value before pipeline creation: an integer one
                // stands in as 1, so an array it sizes (`array<u32, n>`) or a workgroup size checks.
                let placeholder = match (init_val, &ty) {
                    (None, WgslType::Scalar(IrScalar::I32 | IrScalar::U32)) => ConstVal::Int(1),
                    _ => default_val,
                };
                let effective = match override_map.get(override_key(ov).as_str()) {
                    Some(&v) => supplied_override(v, &ty).map_err(|msg| {
                        GpuError::Validation(format!("pipeline constant for override '{}': {msg}", ov.name))
                    })?,
                    None => {
                        if ov.init.is_none() {
                            unset_overrides.insert(ov.name.clone());
                        }
                        placeholder
                    }
                };
                if let Some(v) = override_cval(effective, &ty) {
                    const_values.insert(ov.name.clone(), v);
                }
                consts.insert(ov.name.clone(), (effective, ty));
                refl_overrides.push(WgslOverrideInfo { name: ov.name.clone(), id, default_value: default_val.as_f64() });
            }
            Decl::Struct(i) => {
                let mut fields = std::mem::take(&mut ast.structs[i].fields);
                let scope = ModuleScope { ast: &ast, aliases: &aliases, struct_map: &struct_map, structs: &structs, consts: &consts, vals: &const_values };
                for f in &mut fields {
                    resolve_int_attrs(&mut f.attrs, &scope)?;
                    settle_lengths(&mut f.ty, &scope)?;
                }
                let tys = fields.iter().map(|f| resolve_wgsl_type(&f.ty, &aliases, &struct_map, &consts)).collect::<Result<_, _>>()?;
                ast.structs[i].fields = fields;
                structs[i] = lay_out_struct(&ast.structs[i], tys, &structs)?;
            }
        }
    }
    if let Some((key, _)) = overrides.iter().find(|(k, _)| !ast.overrides.iter().any(|ov| override_key(ov) == *k)) {
        return Err(GpuError::Validation(format!("pipeline constant '{key}' names no override of the module")));
    }
    let (mut globals, mut functions) = (std::mem::take(&mut ast.globals), std::mem::take(&mut ast.functions));
    let scope = ModuleScope { ast: &ast, aliases: &aliases, struct_map: &struct_map, structs: &structs, consts: &consts, vals: &const_values };
    for g in &mut globals {
        let Some(te) = &mut g.ty else { continue };
        if settle_lengths(te, &scope)? { override_sized.insert(g.name.clone()); }
    }
    for attrs in globals.iter_mut().map(|g| &mut g.attrs)
        .chain(functions.iter_mut().flat_map(|f| f.params.iter_mut().map(|p| &mut p.attrs).chain([&mut f.ret_attrs])))
    {
        resolve_int_attrs(attrs, &scope)?;
    }
    (ast.globals, ast.functions) = (globals, functions);
    let mut result_vars = HashMap::new();
    for g in ast.globals.iter().filter(|g| g.ty.is_none()) {
        let decls = ModuleDecls { aliases: &aliases, struct_map: &struct_map, structs: &structs, consts: &consts, vals: &const_values, globals: &[], limits };
        let Some(result) = g.init.as_ref().and_then(|e| initializer_result(&ast, &decls, e)) else { continue };
        let i = structs.iter().position(|s| s.name == result.name).unwrap_or(structs.len());
        if i == structs.len() { structs.push(result); }
        result_vars.insert(g.name.clone(), WgslType::Struct(i));
    }

    // 2. Check what needs every type and constant
    for a in &ast.aliases {
        check_pointer_type(&aliases[&a.name], &structs)
            .map_err(|msg| GpuError::ShaderCompile(format!("WGSL alias '{}': {msg}", a.name)))?;
    }

    let module_scope = ModuleScope { ast: &ast, aliases: &aliases, struct_map: &struct_map, structs: &structs, consts: &consts, vals: &const_values };
    let mut workgroup_errors = HashMap::new();
    let mut override_errors = HashMap::new();
    for ov in ast.overrides.iter().filter(|ov| !override_map.contains_key(override_key(ov).as_str())) {
        if let Some(msg) = module_scope.override_init_error(ov)? {
            override_errors.insert(ov.name.clone(), msg);
        }
    }

    // 3. Resolve globals and enforce workgroup/private memory caps
    let runtime: HashSet<_> = ast.globals.iter().map(|g| g.name.as_str())
        .chain(ast.functions.iter().map(|f| f.name.as_str())).collect();
    let decls = ModuleDecls { aliases: &aliases, struct_map: &struct_map, structs: &structs, consts: &consts, vals: &const_values, globals: &[], limits };
    let mut globals = Vec::with_capacity(ast.globals.len());
    let mut private_bytes = 0usize;
    for g in &ast.globals {
        let group = g.attrs.iter().find_map(|a| if let WgslAttr::Group(n) = a { Some(*n) } else { None });
        let binding = g.attrs.iter().find_map(|a| if let WgslAttr::Binding(n) = a { Some(*n) } else { None });
        let ty = match &g.ty {
            Some(te) => resolve_wgsl_type(te, &aliases, &struct_map, &consts)?,
            None => result_vars.remove(&g.name).or_else(|| g.init.as_ref().and_then(|e| initializer_type(&ast, &decls, e))).or_else(|| g.init.as_ref().and_then(|e| {
                // A private initializer can be a vector-valued override expression.
                // Use the same specialized type as the value lowered into the entry.
                let v = ConstEval::new(&module_scope).eval(e).ok()?;
                let scalar = match v.kind()? {
                    Sk::Bool => IrScalar::Bool,
                    Sk::U32 => IrScalar::U32,
                    Sk::AInt | Sk::I32 => IrScalar::I32,
                    Sk::AFloat | Sk::F32 => IrScalar::F32,
                    Sk::F16 => IrScalar::F16,
                };
                match v {
                    CVal::Vec(lanes) => Some(WgslType::Vec(lanes.len() as u8, scalar)),
                    CVal::Array(_) | CVal::Struct(..) | CVal::Result(_) | CVal::Mat(_) => None,
                    _ => Some(WgslType::Scalar(scalar)),
                }
            })).or_else(|| g.init.as_ref().and_then(|e| eval_wgsl_const(e, &consts).map(|v| infer_const_ty(v, e))))
                .unwrap_or(WgslType::Scalar(IrScalar::F32)),
        };
        let bad = |msg: String| GpuError::ShaderCompile(format!("WGSL line {}:{}: variable '{}': {msg}", g.span.line, g.span.col, g.name));
        check_global_type(g.space, &ty, &structs).map_err(bad)?;
        let resource = !matches!(g.space, WgslAddrSpace::Private | WgslAddrSpace::Workgroup);
        if group.is_some() != resource || binding.is_some() != resource {
            return Err(bad(format!("{:?} memory {} @group and @binding", g.space, if resource { "needs" } else { "takes no" })));
        }
        if g.init.is_some() && g.space != WgslAddrSpace::Private {
            return Err(bad(format!("{:?} memory takes no initializer", g.space)));
        }
        let mut names = Vec::new();
        if let Some(init) = &g.init { collect_wgsl_expr_idents(init, &mut names); }
        if let Some(n) = names.iter().find(|n| runtime.contains(**n)) {
            return Err(bad(format!("its initializer depends on the runtime value '{n}'")));
        }
        let (mut ty, mut sz) = (ty.clone(), wgsl_layout(&ty, &structs).0);
        // A pipeline may still size it to fit.
        let sized = override_sized.contains(&g.name) || matches!(&g.ty, Some(WgslTypeExpr::Named(n)) if override_sized.contains(n));
        if let (WgslType::Array(_, len), true) = (&mut ty, ast.unspecialized && sized && sz as usize > limits.max_workgroup_storage_bytes) {
            *len = Some(1);
            sz = wgsl_layout(&ty, &structs).0;
        }
        check_type_size(sz, &format!("variable '{}'", g.name))?;
        match g.space {
            // Each entry point's own workgroup variables count against the device limit at
            // pipeline creation (`workgroup_storage_size`); here one variable meets the cap.
            WgslAddrSpace::Workgroup if sz as usize > limits.max_workgroup_storage_bytes => {
                return Err(GpuError::ShaderCompile(format!(
                    "WGSL workgroup variable '{}' of {sz} bytes exceeds limit {}",
                    g.name, limits.max_workgroup_storage_bytes
                )));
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

    // 4. Check the function bodies and what their variables take
    let decls = ModuleDecls { globals: &globals, ..decls };
    let aliases_places = check_functions(&mut ast, &decls)?;

    // 5. Write them without pointers and handles
    if aliases_places {
        expand_functions(&mut ast, &decls, limits)?;
    }
    let module_scope = ModuleScope { ast: &ast, aliases: &aliases, struct_map: &struct_map, structs: &structs, consts: &consts, vals: &const_values };

    // 6. Build auto-layout reflection per entry point
    let mut entry_points = Vec::new();
    for (fi, func) in ast.functions.iter().enumerate() {
        let bad = |msg: String| GpuError::ShaderCompile(format!("WGSL line {}:{}: function '{}' {msg}", func.span.line, func.span.col, func.name));
        let mut stages = func.attrs.iter().filter_map(|a| match a {
            WgslAttr::Vertex => Some(GpuShaderStage::VERTEX),
            WgslAttr::Fragment => Some(GpuShaderStage::FRAGMENT),
            WgslAttr::Compute => Some(GpuShaderStage::COMPUTE),
            _ => None,
        });
        let stage = stages.next();
        if stages.next().is_some() {
            return Err(bad("has two stages".into()));
        }
        if (stage == Some(GpuShaderStage::COMPUTE)) != func.attrs.iter().any(|a| matches!(a, WgslAttr::WorkgroupSize(..))) {
            return Err(bad("needs both @compute and @workgroup_size, or neither".into()));
        }
        if stage.is_some() && func.attrs.iter().any(|a| matches!(a, WgslAttr::MustUse)) {
            return Err(bad("is an entry point, which nothing calls".into()));
        }
        let Some(stage) = stage else {
            if func.params.iter().any(|p| !p.attrs.is_empty()) || !func.ret_attrs.is_empty() {
                return Err(bad("is no entry point and takes no input or output attributes".into()));
            }
            continue;
        };
        let mut wg_size = [1u32, 1, 1];
        for a in &func.attrs {
            if let WgslAttr::WorkgroupSize(x, y, z) = a {
                let mut kind = None;
                for (dim, e) in wg_size.iter_mut().zip([Some(x), y.as_ref(), z.as_ref()]) {
                    let Some(e) = e else { continue };
                    match module_scope.workgroup_dim(e) {
                        Ok((v, k)) => {
                            *dim = v;
                            if k != Sk::AInt && kind.replace(k).is_some_and(|before| before != k) {
                                return Err(bad("mixes i32 and u32 in @workgroup_size".into()));
                            }
                        }
                        Err((msg, false)) => return Err(GpuError::ShaderCompile(msg)),
                        Err((msg, true)) => {
                            workgroup_errors.entry(func.name.clone()).or_insert(msg);
                        }
                    }
                }
            }
        }
        let (reachable_globals, pairs) = entry_resources(fi, &ast.functions, &globals);
        let filtered: HashSet<&str> = pairs.iter().map(|(t, _)| *t).collect();
        let calls = |name: &str| reachable_globals.contains(name) && !ast.functions.iter().any(|f| f.name == name);
        if let Some(name) = STAGE_BUILTINS.iter().filter(|(only, _)| *only != stage).flat_map(|(_, names)| *names).find(|n| calls(n)) {
            return Err(bad(format!("calls '{name}', which its stage does not have")));
        }
        if stage == GpuShaderStage::VERTEX {
            if let Some(name) = reachable_globals.iter().find(|n| n.starts_with("atomic") && calls(n)) {
                return Err(bad(format!("calls '{name}', which its stage does not have")));
            }
            let writable = |g: &&CheckedWgslGlobal| matches!(g.space, WgslAddrSpace::Storage { read_write: true })
                || matches!(g.ty, WgslType::StorageTexture { access: WgslAccess::Write | WgslAccess::ReadWrite, .. });
            if let Some(g) = globals.iter().filter(writable).find(|g| reachable_globals.contains(g.name.as_str())) {
                return Err(bad(format!("uses '{}', which a vertex stage cannot write", g.name)));
            }
        }
        if stage != GpuShaderStage::COMPUTE {
            if let Some(g) = globals.iter().find(|g| g.space == WgslAddrSpace::Workgroup && reachable_globals.contains(g.name.as_str())) {
                return Err(bad(format!("uses the workgroup variable '{}' outside a compute shader", g.name)));
            }
        }
        let workgroup_storage_size = globals
            .iter()
            .filter(|g| matches!(g.space, WgslAddrSpace::Workgroup) && reachable_globals.contains(g.name.as_str()))
            .map(|g| layout_round_up(wgsl_layout(&g.ty, &structs).0, 16))
            .fold(0u32, u32::saturating_add);
        let mut groups: BTreeMap<u32, Vec<GpuBindGroupLayoutEntry>> = BTreeMap::new();
        for g in &globals {
            if !reachable_globals.contains(g.name.as_str()) {
                continue;
            }
            let (Some(grp), Some(bnd)) = (g.group, g.binding) else { continue };
            let bty = binding_type_of_global(g, &structs, filtered.contains(g.name.as_str()));
            let group = groups.entry(grp).or_default();
            if group.iter().any(|e| e.binding == bnd) {
                return Err(bad(format!("uses two variables at @group({grp}) @binding({bnd})")));
            }
            group.push(GpuBindGroupLayoutEntry {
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
        let mut color_outputs = Vec::new();
        let mut builtins = HashSet::new();
        let mut locations = HashSet::new();
        let mut record = |input: bool, ty: &WgslType, attrs: &[WgslAttr]| -> Result<(), GpuError> {
            let name = attrs.iter().find_map(WgslAttr::builtin_name);
            let loc = attrs.iter().find_map(|a| if let WgslAttr::Location(l) = a { Some(*l) } else { None });
            if attrs.iter().any(|a| matches!(a, WgslAttr::Invariant)) && name != Some("position") {
                return Err(GpuError::ShaderCompile("only @builtin(position) can be @invariant".into()));
            }
            if let Some(name) = name {
                if loc.is_some() || builtin_type(stage, input, name).as_ref() != Some(ty) {
                    return Err(GpuError::ShaderCompile(format!("invalid type or stage for @builtin({name})")));
                }
                if !builtins.insert((input, name.to_string())) {
                    return Err(GpuError::ShaderCompile(format!("duplicate @builtin({name})")));
                }
                return Ok(());
            }
            let (Some(loc), WgslType::Scalar(s) | WgslType::Vec(_, s)) = (loc, ty) else {
                return Err(GpuError::ShaderCompile(format!("an entry point value of type {ty:?} needs a @builtin, or a @location and a numeric type")));
            };
            if stage == GpuShaderStage::COMPUTE || *s == IrScalar::Bool {
                return Err(GpuError::ShaderCompile("invalid entry point interface".into()));
            }
            if !locations.insert((input, loc)) {
                return Err(GpuError::ShaderCompile(format!("duplicate @location({loc})")));
            }
            let flat = attrs.iter().any(|a| matches!(a, WgslAttr::Interpolate(mode, _) if mode == "flat"));
            match (stage, input) {
                (GpuShaderStage::VERTEX, true) => vertex_locations.push(loc),
                (GpuShaderStage::FRAGMENT, false) => color_outputs.push(loc),
                _ if !flat && s.is_int() => {
                    return Err(GpuError::ShaderCompile(format!("the integers at @location({loc}) need @interpolate(flat)")));
                }
                _ => {}
            }
            Ok(())
        };
        let inputs = func.params.iter().map(|p| (true, &p.ty, &p.attrs));
        let outputs = func.ret_ty.iter().map(|ty| (false, ty, &func.ret_attrs));
        for (input, ty, attrs) in inputs.chain(outputs) {
            let ty = resolve_wgsl_type(ty, &aliases, &struct_map, &consts)?;
            if let WgslType::Struct(si) = ty {
                if !attrs.is_empty() {
                    return Err(GpuError::ShaderCompile("interface attributes belong on struct members".into()));
                }
                for (f, decl) in structs[si].fields.iter().zip(&ast.structs[si].fields) {
                    record(input, &f.ty, &decl.attrs.iter().filter(|a| !matches!(a, WgslAttr::Align(_) | WgslAttr::Size(_))).cloned().collect::<Vec<_>>())?;
                }
            } else {
                record(input, &ty, attrs)?;
            }
        }
        if stage == GpuShaderStage::VERTEX && !builtins.iter().any(|(input, name)| !input && name == "position") {
            return Err(GpuError::ShaderCompile("vertex entry must output @builtin(position)".into()));
        }
        let key = |name: &str| globals.iter().find(|g| g.name == name).and_then(|g| Some((g.group?, g.binding?)));
        let sampled_pairs = pairs.iter().filter_map(|(t, s)| Some((key(t)?, key(s)?))).collect();
        entry_points.push(WgslEntryPointInfo {
            name: func.name.clone(),
            stage,
            workgroup_size: wg_size,
            workgroup_storage_size,
            bind_groups,
            vertex_locations,
            color_outputs,
            sampled_pairs,
        });
    }

    let reflection = WgslModuleReflection {
        entry_points,
        overrides: refl_overrides,
        messages: Vec::new(),
        enables_f16: ast.enable_f16,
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
        override_errors,
    })
}

fn binding_type_of_global(g: &CheckedWgslGlobal, structs: &[CheckedWgslStruct], filtered: bool) -> GpuBindingType {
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
        (_, WgslType::Texture { dim, sample_type, kind, .. }) => GpuBindingType::Texture {
            dimension: *dim,
            sample_type: match sample_type {
                GpuTextureSampleType::Float if !filtered && *kind != SampledTextureKind::External => GpuTextureSampleType::UnfilterableFloat,
                _ => *sample_type,
            },
            multisampled: *kind == SampledTextureKind::Multisampled,
        },
        (_, WgslType::StorageTexture { format, access, dim }) => GpuBindingType::StorageTexture {
            format: *format,
            dimension: *dim,
            read_write: *access == WgslAccess::ReadWrite,
        },
        _ => GpuBindingType::UniformBuffer { has_dynamic_offset: false, min_binding_size: 0 },
    }
}

/// WGSL's storage texel formats, `texture-formats-tier1`'s included (the device decides which
/// it binds).
const TEXEL_FORMATS: [(&str, GpuTextureFormat); 34] = {
    use GpuTextureFormat::*;
    [
        ("rgba8unorm", Rgba8Unorm), ("rgba8snorm", Rgba8Snorm), ("rgba8uint", Rgba8Uint), ("rgba8sint", Rgba8Sint),
        ("rgba16uint", Rgba16Uint), ("rgba16sint", Rgba16Sint), ("rgba16float", Rgba16Float),
        ("r32uint", R32Uint), ("r32sint", R32Sint), ("r32float", R32Float),
        ("rg32uint", Rg32Uint), ("rg32sint", Rg32Sint), ("rg32float", Rg32Float),
        ("rgba32uint", Rgba32Uint), ("rgba32sint", Rgba32Sint), ("rgba32float", Rgba32Float),
        ("bgra8unorm", Bgra8Unorm),
        ("r8unorm", R8Unorm), ("r8snorm", R8Snorm), ("r8uint", R8Uint), ("r8sint", R8Sint),
        ("rg8unorm", Rg8Unorm), ("rg8snorm", Rg8Snorm), ("rg8uint", Rg8Uint), ("rg8sint", Rg8Sint),
        ("r16uint", R16Uint), ("r16sint", R16Sint), ("r16float", R16Float),
        ("rg16uint", Rg16Uint), ("rg16sint", Rg16Sint), ("rg16float", Rg16Float),
        ("rgb10a2uint", Rgb10a2Uint), ("rgb10a2unorm", Rgb10a2Unorm), ("rg11b10ufloat", Rg11b10Ufloat),
    ]
};

pub fn resolve_wgsl_type(
    expr: &WgslTypeExpr,
    aliases: &HashMap<String, WgslType>,
    struct_map: &HashMap<String, usize>,
    consts: &HashMap<String, (ConstVal, WgslType)>,
) -> Result<WgslType, GpuError> {
    Ok(match expr {
        WgslTypeExpr::Named(n) => match n.as_str() {
            "sampler" => WgslType::Sampler(false),
            "sampler_comparison" => WgslType::Sampler(true),
            _ => {
                if let Some(t) = scalar_type(n) {
                    t
                } else if let Some(t) = aliases.get(n) {
                    t.clone()
                } else if let Some(&si) = struct_map.get(n) {
                    WgslType::Struct(si)
                } else {
                    return Err(GpuError::ShaderCompile(format!("unknown WGSL type '{n}'")));
                }
            }
        },
        WgslTypeExpr::Vec(n, inner) => {
            let WgslType::Scalar(s) = resolve_wgsl_type(inner, aliases, struct_map, consts)? else {
                return Err(GpuError::ShaderCompile("a WGSL vector holds scalars".into()));
            };
            WgslType::Vec(*n, s)
        }
        WgslTypeExpr::Mat(c, r, inner) => {
            let WgslType::Scalar(s @ (IrScalar::F32 | IrScalar::F16)) = resolve_wgsl_type(inner, aliases, struct_map, consts)? else {
                return Err(GpuError::ShaderCompile("a WGSL matrix holds f32 or f16 values".into()));
            };
            WgslType::Mat(*c, *r, s)
        }
        WgslTypeExpr::Array(elem, len) => {
            let et = resolve_wgsl_type(elem, aliases, struct_map, consts)?;
            if matches!(et, WgslType::Ptr(..) | WgslType::Sampler(_) | WgslType::Texture { .. } | WgslType::StorageTexture { .. } | WgslType::Array(_, None)) {
                return Err(GpuError::ShaderCompile(format!("a WGSL array cannot hold {et:?}")));
            }
            let n = match len {
                Some(le) => {
                    let v = eval_wgsl_const(le, consts)
                        .ok_or_else(|| GpuError::ShaderCompile("WGSL array length must be constant".into()))?
                        .as_i64();
                    // What its bytes may be depends on where it is used (see `check_type_size`).
                    Some(u32::try_from(v).ok().filter(|&n| n > 0).ok_or_else(|| GpuError::ShaderCompile(format!("invalid WGSL array length {v}")))?)
                }
                None => None,
            };
            WgslType::Array(Box::new(et), n)
        }
        WgslTypeExpr::Atomic(inner) => {
            let WgslType::Scalar(s @ (IrScalar::U32 | IrScalar::I32)) = resolve_wgsl_type(inner, aliases, struct_map, consts)? else {
                return Err(GpuError::ShaderCompile("a WGSL atomic holds an i32 or u32".into()));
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
                let Some(&(_, format)) = TEXEL_FORMATS.iter().find(|(name, _)| *name == fmt_name) else {
                    return Err(GpuError::ShaderCompile(format!("unknown storage texture format '{fmt_name}'")));
                };
                let access = match arg1.as_deref() {
                    Some("read") => WgslAccess::Read,
                    Some("write") => WgslAccess::Write,
                    Some("read_write") => WgslAccess::ReadWrite,
                    _ => return Err(GpuError::ShaderCompile("a storage texture needs an access mode".into())),
                };
                let dim = match kind.as_str() {
                    "texture_storage_1d" => GpuTextureViewDimension::D1,
                    "texture_storage_2d" => GpuTextureViewDimension::D2,
                    "texture_storage_2d_array" => GpuTextureViewDimension::D2Array,
                    "texture_storage_3d" => GpuTextureViewDimension::D3,
                    _ => return Err(GpuError::ShaderCompile(format!("unknown storage texture type '{kind}'"))),
                };
                WgslType::StorageTexture { dim, format, access }
            } else {
                let sample_type = if kind.starts_with("texture_depth") {
                    GpuTextureSampleType::Depth
                } else {
                    match arg0.as_deref().map(|of| resolve_wgsl_type(of, aliases, struct_map, consts)).transpose()? {
                        None | Some(WgslType::Scalar(IrScalar::F32)) => GpuTextureSampleType::Float,
                        Some(WgslType::Scalar(IrScalar::U32)) => GpuTextureSampleType::Uint,
                        Some(WgslType::Scalar(IrScalar::I32)) => GpuTextureSampleType::Sint,
                        Some(_) => return Err(GpuError::ShaderCompile("a sampled texture holds f32, i32 or u32 values".into())),
                    }
                };
                let (dim, tex_type) = match kind.as_str() {
                    "texture_1d" => (GpuTextureViewDimension::D1, TextureType::Texture1d),
                    "texture_2d" | "texture_multisampled_2d" | "texture_external" => (GpuTextureViewDimension::D2, TextureType::Texture2d),
                    "texture_2d_array" => (GpuTextureViewDimension::D2Array, TextureType::Texture2dArray),
                    "texture_3d" => (GpuTextureViewDimension::D3, TextureType::Texture3d),
                    "texture_cube" => (GpuTextureViewDimension::Cube, TextureType::TextureCube),
                    "texture_cube_array" | "texture_depth_cube_array" => (GpuTextureViewDimension::CubeArray, TextureType::TextureCubeArray),
                    "texture_depth_2d" | "texture_depth_multisampled_2d" => (GpuTextureViewDimension::D2, TextureType::TextureDepth),
                    "texture_depth_2d_array" => (GpuTextureViewDimension::D2Array, TextureType::TextureDepthArray),
                    "texture_depth_cube" => (GpuTextureViewDimension::Cube, TextureType::TextureCube),
                    _ => return Err(GpuError::ShaderCompile(format!("unknown texture type '{kind}'"))),
                };
                let kind = match kind.as_str() {
                    "texture_external" => SampledTextureKind::External,
                    "texture_multisampled_2d" | "texture_depth_multisampled_2d" => SampledTextureKind::Multisampled,
                    _ => SampledTextureKind::Sampled,
                };
                WgslType::Texture { kind, dim, sample_type, tex_type }
            }
        }
    })
}

/// `v` rounded up to a multiple of `align`, `u32::MAX` past the end of `u32`.
pub(crate) fn layout_round_up(v: u32, align: u32) -> u32 {
    v.checked_next_multiple_of(align.max(1)).unwrap_or(u32::MAX)
}

/// A type too large for `u32` byte sizes: its layout saturated (see [`wgsl_layout`]).
pub(crate) fn check_type_size(size: u32, what: impl std::fmt::Display) -> Result<(), GpuError> {
    if size == u32::MAX {
        return Err(GpuError::ShaderCompile(format!("WGSL {what} is too large: its byte size overflows u32")));
    }
    Ok(())
}

/// `(size, align)` of `ty` in bytes. Sizes saturate at `u32::MAX` (a type that large is rejected
/// where it is declared, by `check_type_size`).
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
            (layout_round_up(es, ea).saturating_mul(len.unwrap_or(1)), ea)
        }
        WgslType::Struct(idx) => {
            let st = &structs[*idx];
            (st.byte_size, st.align.max(1))
        }
        _ => (4, 4),
    }
}

pub fn wgsl_array_stride(elem: &WgslType, structs: &[CheckedWgslStruct]) -> u32 {
    let (es, ea) = wgsl_layout(elem, structs);
    layout_round_up(es, ea)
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
            if matches!((op, a), (WgslBinOp::And, ConstVal::Bool(false)) | (WgslBinOp::Or, ConstVal::Bool(true))) {
                return Some(a);
            }
            let b = eval_wgsl_const(r, consts)?;
            if matches!(op, WgslBinOp::Lt | WgslBinOp::Le | WgslBinOp::Gt | WgslBinOp::Ge | WgslBinOp::Eq | WgslBinOp::Ne)
                || matches!(a, ConstVal::Bool(_))
            {
                let float = matches!(a, ConstVal::Float(_)) || matches!(b, ConstVal::Float(_));
                let scalar = |v| match v {
                    ConstVal::Bool(x) => CVal::Bool(x),
                    ConstVal::Int(x) if !float => CVal::AInt(x),
                    _ => CVal::AFloat(v.as_f64()),
                };
                return match crate::wgsl_const::scalar_binary(*op, &scalar(a), &scalar(b)) {
                    Ok(CVal::Bool(v)) => Some(ConstVal::Bool(v)),
                    _ => None,
                };
            }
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
            // The constant folder rejects overflowing shifts.
            if matches!(op, WgslBinOp::Shl | WgslBinOp::Shr) {
                return match crate::wgsl_const::scalar_binary(*op, &CVal::AInt(ia), &CVal::AInt(ib)) {
                    Ok(CVal::AInt(v)) => Some(ConstVal::Int(v)),
                    _ => None,
                };
            }
            op.wrapping_i64(ia, ib).map(ConstVal::Int)
        }
        WgslExprKind::Call { callee, args } => {
            let args = args.iter().map(|a| eval_wgsl_const(a, consts)).collect::<Option<Vec<_>>>()?;
            match (callee.as_str(), &*args) {
                ("i32" | "u32", [v]) => Some(ConstVal::Int(v.as_i64())),
                ("f32" | "f16", [v]) => Some(ConstVal::Float(v.as_f64())),
                ("bool", [v]) => Some(ConstVal::Bool(v.as_i64() != 0)),
                (name, args) => {
                    let args: Vec<CVal> = args.iter().map(|v| match *v {
                        ConstVal::Bool(x) => CVal::Bool(x),
                        ConstVal::Int(x) => CVal::AInt(x),
                        ConstVal::Float(x) => CVal::AFloat(x),
                    }).collect();
                    match crate::wgsl_const_fns::builtin(name, &args).ok()? {
                        CVal::Bool(x) => Some(ConstVal::Bool(x)),
                        CVal::AInt(x) => Some(ConstVal::Int(x)),
                        CVal::AFloat(x) => Some(ConstVal::Float(x)),
                        _ => None,
                    }
                }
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

/// The identifiers entry point `entry` reaches, and the variables of each texture and sampler it
/// reads together. (A float binding in an automatic layout needs filtering only in such a pair.)
fn entry_resources<'a>(entry: usize, fns: &'a [WgslFnDecl], globals: &[CheckedWgslGlobal]) -> (HashSet<&'a str>, BTreeSet<(&'a str, &'a str)>) {
    let handle = |e: &'a WgslExpr, sampler: bool| {
        let WgslExprKind::Ident(n) = &e.kind else { return None };
        let g = globals.iter().find(|g| g.name == *n)?;
        (g.space == WgslAddrSpace::Handle && matches!(g.ty, WgslType::Sampler(_)) == sampler).then_some(n.as_str())
    };
    let mut pairs = BTreeSet::new();
    let (_, used) = trace_calls(fns, &[entry], |callee, name, args| {
        if callee.is_none() && (name.starts_with("textureSample") || name.starts_with("textureGather")) {
            // A gather from colour has its component before the texture.
            pairs.extend(args.windows(2).take(2).find_map(|w| Some((handle(&w[0], false)?, handle(&w[1], true)?))));
        }
    });
    (used, pairs)
}

/// What the entry points `entries` (indices into `fns`) reach: per function whether it is
/// called (transitively, the entries included), and every identifier those functions and the
/// entries' `@workgroup_size` read (module globals and overrides among them).
pub(crate) fn reachable_from<'a>(fns: &'a [WgslFnDecl], entries: &[usize]) -> (Vec<bool>, HashSet<&'a str>) {
    trace_calls(fns, entries, |_, _, _| {})
}

fn trace_calls<'a>(fns: &'a [WgslFnDecl], entries: &[usize],
    mut call: impl FnMut(Option<usize>, &'a str, &'a [WgslExpr])) -> (Vec<bool>, HashSet<&'a str>) {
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
        visit_stmt_idents(&fns[fi].body, &mut |id, actual| {
            if let Some(actual) = actual {
                let callee = fn_index.get(id).copied();
                call(callee, id, actual);
                if let Some(i) = callee {
                    if !visited[i] { stack.push(i); }
                }
            }
            used.insert(id);
        }, &|_| true);
    }
    (visited, used)
}

/// Every identifier `f`'s body reads.
pub(crate) fn fn_idents(f: &WgslFnDecl) -> HashSet<&str> {
    let mut names = HashSet::new();
    visit_stmt_idents(&f.body, &mut |id, _| { names.insert(id); }, &|_| true);
    names
}

/// The functions `f` calls, builtins and constructors included.
pub(crate) fn callees(f: &WgslFnDecl) -> impl Iterator<Item = &str> {
    let mut names = Vec::new();
    visit_stmt_idents(&f.body, &mut |id, args| if args.is_some() { names.push(id) }, &|_| true);
    names.into_iter()
}

/// `phony`: whether a phony assignment's expression counts.
fn visit_stmt_idents<'a>(stmts: &'a [WgslStmt], out: &mut impl FnMut(&'a str, Option<&'a [WgslExpr]>), phony: &dyn Fn(&WgslExpr) -> bool) {
    for s in stmts {
        match s {
            WgslStmt::PhonyAssign(e) if !phony(e) => {}
            WgslStmt::Discard => out("discard", Some(&[])),
            WgslStmt::Block(b) => visit_stmt_idents(b, out, phony),
            WgslStmt::Let { init, .. }
            | WgslStmt::Const { init, .. }
            | WgslStmt::PhonyAssign(init)
            | WgslStmt::Expr(init)
            | WgslStmt::Return(Some(init)) => visit_expr_idents(init, out),
            WgslStmt::Var { init: Some(e), .. } => visit_expr_idents(e, out),
            WgslStmt::Assign { lhs, rhs, .. } => {
                visit_expr_idents(lhs, out);
                visit_expr_idents(rhs, out);
            }
            WgslStmt::IncDec { target, .. } => visit_expr_idents(target, out),
            WgslStmt::If { cond, then_body, else_body } => {
                visit_expr_idents(cond, out);
                visit_stmt_idents(then_body, out, phony);
                visit_stmt_idents(else_body, out, phony);
            }
            WgslStmt::Switch { expr, cases } => {
                visit_expr_idents(expr, out);
                for c in cases {
                    visit_stmt_idents(&c.body, out, phony);
                }
            }
            WgslStmt::For { init, cond, update, body } => {
                if let Some(i) = init { visit_stmt_idents(std::slice::from_ref(i.as_ref()), out, phony); }
                if let Some(c) = cond { visit_expr_idents(c, out); }
                if let Some(u) = update { visit_stmt_idents(std::slice::from_ref(u.as_ref()), out, phony); }
                visit_stmt_idents(body, out, phony);
            }
            WgslStmt::While { cond, body } => {
                visit_expr_idents(cond, out);
                visit_stmt_idents(body, out, phony);
            }
            WgslStmt::Loop { body, continuing, break_if } => {
                visit_stmt_idents(body, out, phony);
                visit_stmt_idents(continuing, out, phony);
                if let Some(b) = break_if { visit_expr_idents(b, out); }
            }
            _ => {}
        }
    }
}

/// The identifiers the reached functions `fns` (per function whether reached) read outside
/// effect-free phony assignments: the resources a program binds.
pub(crate) fn bound_idents<'a>(fns: &'a [WgslFnDecl], reached: &[bool]) -> HashSet<&'a str> {
    let user_fn = |n: &str| fns.iter().any(|f| f.name == n);
    let mut idents = Vec::new();
    for f in fns.iter().zip(reached).filter(|(_, r)| **r).map(|(f, _)| f) {
        visit_stmt_idents(&f.body, &mut |id, _| idents.push(id), &|e| !wgsl_effect_free(e, &user_fn));
    }
    idents.into_iter().collect()
}

/// Whether evaluating `e` has no effect: it calls no function of the module (`user_fn`), atomic,
/// store, barrier or uniform load.
pub(crate) fn wgsl_effect_free(e: &WgslExpr, user_fn: &dyn Fn(&str) -> bool) -> bool {
    match &e.kind {
        WgslExprKind::Call { callee, args } => {
            !user_fn(callee)
                && !callee.starts_with("atomic")
                && !callee.ends_with("Barrier")
                && !matches!(callee.as_str(), "textureStore" | "workgroupUniformLoad")
                && args.iter().all(|a| wgsl_effect_free(a, user_fn))
        }
        WgslExprKind::TypeCall { args, .. } => args.iter().all(|a| wgsl_effect_free(a, user_fn)),
        WgslExprKind::Unary(_, a) | WgslExprKind::Bitcast { arg: a, .. } | WgslExprKind::Field(a, _) => wgsl_effect_free(a, user_fn),
        WgslExprKind::Binary(_, a, b) | WgslExprKind::Index(a, b) => wgsl_effect_free(a, user_fn) && wgsl_effect_free(b, user_fn),
        _ => true,
    }
}

/// The identifiers a type expression reads: the types it names and its array lengths.
pub(crate) fn collect_wgsl_type_idents<'a>(ty: &'a WgslTypeExpr, out: &mut Vec<&'a str>) {
    visit_type_idents(ty, &mut |id, _| out.push(id));
}

fn visit_type_idents<'a>(ty: &'a WgslTypeExpr, out: &mut impl FnMut(&'a str, Option<&'a [WgslExpr]>)) {
    match ty {
        WgslTypeExpr::Named(n) => out(n.as_str(), None),
        WgslTypeExpr::Array(elem, len) => {
            visit_type_idents(elem, out);
            if let Some(len) = len {
                visit_expr_idents(len, out);
            }
        }
        WgslTypeExpr::Vec(_, t) | WgslTypeExpr::Mat(_, _, t) | WgslTypeExpr::Atomic(t) | WgslTypeExpr::Ptr(_, t) => {
            visit_type_idents(t, out);
        }
        WgslTypeExpr::Texture { .. } => {}
    }
}

pub(crate) fn collect_wgsl_expr_idents<'a>(expr: &'a WgslExpr, out: &mut Vec<&'a str>) {
    visit_expr_idents(expr, &mut |id, _| out.push(id));
}

fn visit_expr_idents<'a>(expr: &'a WgslExpr, out: &mut impl FnMut(&'a str, Option<&'a [WgslExpr]>)) {
    match &expr.kind {
        WgslExprKind::Ident(s) => out(s.as_str(), None),
        WgslExprKind::Unary(_, a) | WgslExprKind::Field(a, _) => visit_expr_idents(a, out),
        WgslExprKind::Bitcast { ty, arg } => {
            visit_type_idents(ty, out);
            visit_expr_idents(arg, out);
        }
        WgslExprKind::Binary(_, a, b) | WgslExprKind::Index(a, b) => {
            visit_expr_idents(a, out);
            visit_expr_idents(b, out);
        }
        WgslExprKind::Call { callee, args } => {
            out(callee.as_str(), Some(args));
            for a in args { visit_expr_idents(a, out); }
        }
        WgslExprKind::TypeCall { ty, args } => {
            visit_type_idents(ty, out);
            for a in args { visit_expr_idents(a, out); }
        }
        _ => {}
    }
}
