#![forbid(unsafe_code)]

//! WGSL expression and statement types: the reference, pointer, texture and sampler rules
//! lowering relies on.
//!
//! The checker rejects only what is certainly invalid. A type it does not model is
//! [`Ty::Unknown`], which agrees with everything, so such code is left to lowering.
//!
//! It also records the store type of every function variable and splits assignments to several
//! lanes of a vector (`v.zx = ..`) into one assignment per lane.

use std::collections::{HashMap, HashSet};
use std::ops::RangeInclusive;

use makepad_shader::shader_ir::IrScalar;
use makepad_web_types::{GpuError, GpuTextureSampleType, GpuTextureViewDimension};

use crate::glsl_lex::Span;
use crate::wgsl_ast::*;
use crate::wgsl_check::{
    check_type_size, collect_wgsl_expr_idents, dependency_order, layout_round_up, resolve_wgsl_type, wgsl_layout,
    CheckedWgslField, CheckedWgslGlobal, CheckedWgslStruct, ConstVal, SampledTextureKind, WgslType,
    HAS_ATOMIC, HAS_BOOL, HAS_RUNTIME_ARRAY, NON_CONSTRUCTIBLE, NON_STORABLE,
};
use crate::wgsl_const::{CVal, ConstEval, ConstScope, Fault, Sk, MAX_CONST_LEAVES};
use crate::wgsl_lower_builtins::result_struct;
use crate::wgsl_lower_const::{decl_value, ModuleScope};
use crate::wgsl_uniformity::check_uniformity;

/// What a module declares, as resolved before its function bodies are checked.
pub(crate) struct ModuleDecls<'a> {
    pub(crate) aliases: &'a HashMap<String, WgslType>,
    pub(crate) struct_map: &'a HashMap<String, usize>,
    pub(crate) structs: &'a [CheckedWgslStruct],
    pub(crate) consts: &'a HashMap<String, (ConstVal, WgslType)>,
    pub(crate) vals: &'a HashMap<String, CVal>,
    pub(crate) globals: &'a [CheckedWgslGlobal],
    pub(crate) limits: &'a crate::ShaderCompileLimits,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Sc {
    AInt,
    AFloat,
    Is(IrScalar),
}

/// The part of a vector a reference names.
#[derive(Clone, Copy, Debug, PartialEq)]
enum View {
    Whole,
    /// One lane: a memory view with no address.
    Lane,
    /// Several lanes, or the same one several times.
    Lanes([u8; 4], u8),
}

#[derive(Clone, Debug, PartialEq)]
enum Ty {
    Unknown,
    Void,
    /// An abstract number, a vector of `lanes` of them, or an array of `len` of those.
    Abstract { float: bool, lanes: u8, len: Option<u32> },
    /// A matrix of abstract floats, by its columns and rows.
    AbstractMat(u8, u8),
    Val(WgslType),
    Ref { space: WgslAddrSpace, ty: WgslType, view: View },
    /// A builtin's result struct, by its members (its type has no name).
    Result([(&'static str, Box<Ty>); 2]),
}

const U32: Ty = Ty::Val(WgslType::Scalar(IrScalar::U32));
const BOOL: Ty = Ty::Val(WgslType::Scalar(IrScalar::Bool));

fn val(s: Sc, lanes: u8) -> Ty {
    match s {
        Sc::Is(s) if lanes == 1 => Ty::Val(WgslType::Scalar(s)),
        Sc::Is(s) => Ty::Val(WgslType::Vec(lanes, s)),
        _ => Ty::Abstract { float: s == Sc::AFloat, lanes, len: None },
    }
}

fn mat(columns: u8, rows: u8, s: Sc) -> Ty {
    match s {
        Sc::Is(s) => Ty::Val(WgslType::Mat(columns, rows, s)),
        _ => Ty::AbstractMat(columns, rows),
    }
}

/// The scalars a builtin's value arguments may have.
#[derive(Clone, Copy)]
enum Takes {
    Any,
    Number,
    Signed,
    Float,
    F32,
    Int,
    Bool,
}

impl Takes {
    /// What an argument of scalar kind `s` becomes, when it fits.
    fn converts(self, s: Sc) -> Option<Sc> {
        use IrScalar::{Bool, F16, F32, I32, U32};
        Some(match (self, s) {
            (Takes::Any, _) | (Takes::Float, Sc::AFloat | Sc::Is(F32 | F16)) => s,
            (Takes::Number, _) if s != Sc::Is(Bool) => s,
            (Takes::Signed, _) if !matches!(s, Sc::Is(Bool | U32)) => s,
            (Takes::Float, Sc::AInt) => Sc::AFloat,
            (Takes::F32, Sc::AInt | Sc::AFloat | Sc::Is(F32)) => Sc::Is(F32),
            (Takes::Int, Sc::AInt) => Sc::Is(I32),
            (Takes::Int, Sc::Is(I32 | U32)) | (Takes::Bool, Sc::Is(Bool)) => s,
            _ => return None,
        })
    }
}

/// How many arguments the built-in function `name` takes.
fn builtin_arity(name: &str) -> Option<RangeInclusive<usize>> {
    Some(match name {
        "workgroupBarrier" | "storageBarrier" | "textureBarrier" => 0..=0,
        "textureNumLevels" | "textureNumLayers" | "textureNumSamples"
        | "arrayLength" | "workgroupUniformLoad" | "atomicLoad" | "pack4x8unorm" | "saturate"
        | "any" | "all" | "fwidth" | "fwidthCoarse" | "fwidthFine" | "dpdx" | "dpdxCoarse" | "dpdxFine" | "dpdy"
        | "dpdyCoarse" | "dpdyFine" | "abs" | "acos" | "acosh" | "asin" | "asinh" | "atan" | "atanh" | "ceil" | "cos"
        | "cosh" | "degrees" | "exp" | "exp2" | "floor" | "fract" | "inverseSqrt" | "length" | "log" | "log2"
        | "normalize" | "radians" | "round" | "sign" | "sin" | "sinh" | "sqrt" | "tan" | "tanh" | "trunc"
        | "countOneBits" | "countLeadingZeros" | "reverseBits" | "pack2x16float" | "unpack2x16float"
        | "unpack2x16unorm" | "unpack2x16snorm" | "unpack4x8unorm" | "unpack4x8snorm" | "modf" | "frexp"
        | "countTrailingZeros" | "determinant" | "firstLeadingBit" | "firstTrailingBit" | "pack2x16snorm"
        | "pack2x16unorm" | "pack4x8snorm" | "quantizeToF16" | "transpose" => 1..=1,
        "textureDimensions" => 1..=2,
        "atomicStore" | "atomicAdd" | "atomicSub" | "atomicMin" | "atomicMax" | "atomicAnd" | "atomicOr" | "atomicXor"
        | "atomicExchange" | "atan2" | "cross" | "distance" | "dot" | "ldexp" | "max" | "min" | "pow" | "reflect"
        | "step" => 2..=2,
        "textureLoad" => 2..=4,
        "atomicCompareExchangeWeak" | "select" | "clamp" | "fma" | "mix" | "smoothstep" | "extractBits" | "faceForward" | "refract"
        | "textureSampleBaseClampToEdge" => 3..=3,
        "insertBits" => 4..=4,
        "textureStore" => 3..=4,
        "textureSample" => 3..=5,
        "textureSampleLevel" | "textureSampleBias" | "textureSampleCompare" | "textureSampleCompareLevel" => 4..=6,
        "textureSampleGrad" => 5..=7,
        _ => return None,
    })
}

/// The type both operands of scalar kinds `a` and `b` take.
fn unify(a: Sc, b: Sc) -> Option<Sc> {
    Some(match (a, b) {
        _ if a == b => a,
        (Sc::AInt, Sc::AFloat) | (Sc::AFloat, Sc::AInt) => Sc::AFloat,
        (Sc::AInt, s @ Sc::Is(t)) | (s @ Sc::Is(t), Sc::AInt) if t != IrScalar::Bool => s,
        (Sc::AFloat, s @ Sc::Is(IrScalar::F32 | IrScalar::F16)) | (s @ Sc::Is(IrScalar::F32 | IrScalar::F16), Sc::AFloat) => s,
        _ => return None,
    })
}

impl Ty {
    /// A scalar or vector as its scalar kind and lanes.
    fn lanes(&self) -> Option<(Sc, u8)> {
        Some(match *self {
            Ty::Abstract { float, lanes, len: None } => (if float { Sc::AFloat } else { Sc::AInt }, lanes),
            Ty::Val(WgslType::Scalar(s)) => (Sc::Is(s), 1),
            Ty::Val(WgslType::Vec(n, s)) => (Sc::Is(s), n),
            _ => return None,
        })
    }

    /// A matrix as its columns, rows and scalar kind.
    fn matrix(&self) -> Option<(u8, u8, Sc)> {
        match *self {
            Ty::Val(WgslType::Mat(c, r, s)) => Some((c, r, Sc::Is(s))),
            Ty::AbstractMat(c, r) => Some((c, r, Sc::AFloat)),
            _ => None,
        }
    }

    fn assignable_to(&self, to: &WgslType) -> bool {
        match (self, to) {
            (Ty::Unknown, _) => true,
            (Ty::Val(t), _) => t == to,
            (&Ty::Abstract { float, lanes, len: Some(n) }, WgslType::Array(elem, Some(m))) => {
                n == *m && Ty::Abstract { float, lanes, len: None }.assignable_to(elem)
            }
            (Ty::Abstract { len: None, .. }, WgslType::Scalar(s) | WgslType::Vec(_, s)) => {
                let n = if let WgslType::Vec(n, _) = to { *n } else { 1 };
                self.lanes().is_some_and(|(from, lanes)| lanes == n && unify(from, Sc::Is(*s)) == Some(Sc::Is(*s)))
            }
            (Ty::AbstractMat(c, r), WgslType::Mat(columns, rows, _)) => c == columns && r == rows,
            _ => false,
        }
    }

    /// The type a declaration without one takes from this initializer.
    fn concrete(self) -> Option<WgslType> {
        match self {
            Ty::Val(t) => Some(t),
            Ty::Abstract { float, lanes, len } => {
                let s = if float { IrScalar::F32 } else { IrScalar::I32 };
                let t = if lanes == 1 { WgslType::Scalar(s) } else { WgslType::Vec(lanes, s) };
                Some(match len {
                    Some(_) => WgslType::Array(Box::new(t), len),
                    None => t,
                })
            }
            Ty::AbstractMat(c, r) => Some(WgslType::Mat(c, r, IrScalar::F32)),
            _ => None,
        }
    }
}

struct FnSig {
    entry: bool,
    must_use: bool,
    params: Vec<Ty>,
    ret: Ty,
}

enum Binding {
    /// A parameter or `let`.
    Value(Ty),
    Const(Ty, Option<CVal>),
    Var(Option<WgslType>),
    /// Declared in a loop's body after a `continue` that skips the declaration.
    Skipped,
}

/// The loop statements are checked in.
#[derive(Default)]
struct Loop {
    /// The depth of its body's scope.
    depth: usize,
    /// A `continue` of it came before.
    continued: bool,
    /// The names its body has declared since.
    late: Vec<String>,
}

struct Sema<'a> {
    decls: &'a ModuleDecls<'a>,
    globals: HashMap<&'a str, &'a CheckedWgslGlobal>,
    /// With their declared types.
    overrides: HashMap<&'a str, Option<WgslType>>,
    const_names: HashMap<&'a str, Option<Ty>>,
    fns: HashMap<String, FnSig>,
    scopes: Vec<HashMap<String, Binding>>,
    loops: Vec<Loop>,
    ret: Ty,
    local_bytes: usize,
    /// A pointer or handle is named, dereferenced or passed on (see [`check_functions`]).
    aliases_places: bool,
}

fn shader_error(span: Span, msg: impl std::fmt::Display) -> GpuError {
    GpuError::ShaderCompile(format!("WGSL line {}:{}: {msg}", span.line, span.col))
}

pub(crate) fn fail<T>(span: Span, msg: impl std::fmt::Display) -> Result<T, GpuError> {
    Err(shader_error(span, msg))
}

/// A type name nothing declares.
fn unknown_type_name<'t>(te: &'t WgslTypeExpr, decls: &ModuleDecls<'_>) -> Option<&'t str> {
    match te {
        WgslTypeExpr::Named(n) => {
            let known = matches!(n.as_str(), "bool" | "i32" | "u32" | "f32" | "f16" | "sampler" | "sampler_comparison")
                || decls.aliases.contains_key(n) || decls.struct_map.contains_key(n);
            (!known).then_some(n)
        }
        WgslTypeExpr::Vec(_, t) | WgslTypeExpr::Mat(_, _, t) | WgslTypeExpr::Atomic(t)
        | WgslTypeExpr::Ptr(_, t) | WgslTypeExpr::Array(t, _) => unknown_type_name(t, decls),
        WgslTypeExpr::Texture { .. } => None,
    }
}

/// Runs `f` on the array lengths in `ty`.
pub(crate) fn type_lengths(ty: &mut WgslTypeExpr, f: &mut dyn FnMut(&mut WgslExpr)) {
    match ty {
        WgslTypeExpr::Array(elem, len) => {
            type_lengths(elem, f);
            if let Some(len) = len {
                expr_lengths(len, f);
                f(len);
            }
        }
        WgslTypeExpr::Ptr(_, t) => type_lengths(t, f),
        _ => {}
    }
}

/// Runs `f` on the array lengths in the types `e` names.
fn expr_lengths(e: &mut WgslExpr, f: &mut dyn FnMut(&mut WgslExpr)) {
    match &mut e.kind {
        WgslExprKind::Unary(_, a) | WgslExprKind::Field(a, _) => expr_lengths(a, f),
        WgslExprKind::Binary(_, a, b) | WgslExprKind::Index(a, b) => {
            expr_lengths(a, f);
            expr_lengths(b, f);
        }
        WgslExprKind::Call { args, .. } => args.iter_mut().for_each(|a| expr_lengths(a, f)),
        WgslExprKind::TypeCall { ty, args } => {
            type_lengths(ty, f);
            args.iter_mut().for_each(|a| expr_lengths(a, f));
        }
        WgslExprKind::Bitcast { ty, arg } => {
            type_lengths(ty, f);
            expr_lengths(arg, f);
        }
        _ => {}
    }
}

/// Whether a value of `ty` can be made, loaded and held by a variable.
fn constructible(ty: &WgslType, structs: &[CheckedWgslStruct]) -> bool {
    ty.flags(structs) & NON_CONSTRUCTIBLE == 0
}

/// A pointer type must point at what a variable of its address space could store.
pub(crate) fn check_pointer_type(ty: &WgslType, structs: &[CheckedWgslStruct]) -> Result<(), String> {
    let WgslType::Ptr(space, store) = ty else { return Ok(()) };
    let flags = store.flags(structs);
    let bad = if flags & NON_STORABLE != 0 {
        "a type that cannot be stored"
    } else if flags & HAS_ATOMIC != 0 && !matches!(space, WgslAddrSpace::Workgroup | WgslAddrSpace::Storage { read_write: true }) {
        "an atomic"
    } else if flags & HAS_RUNTIME_ARRAY != 0 && !matches!(space, WgslAddrSpace::Storage { .. }) {
        "a runtime-sized array"
    } else if flags & HAS_BOOL != 0 && matches!(space, WgslAddrSpace::Uniform | WgslAddrSpace::Storage { .. }) {
        "a bool"
    } else {
        return Ok(());
    };
    Err(format!("a pointer to {space:?} memory cannot point at {bad}"))
}

/// Checks the bodies of `ast`'s functions and its module-scope initializers, records the types
/// of the functions' variables and splits their multi-lane assignments. Whether any function
/// names a place or a handle by anything but the variable itself (the functions then need
/// `wgsl_expand`).
pub(crate) fn check_functions(ast: &mut WgslAst, decls: &ModuleDecls<'_>) -> Result<bool, GpuError> {
    let mut functions = std::mem::take(&mut ast.functions);
    check_module_names(ast, &functions)?;
    let mut sema = Sema::new(ast, decls);
    for f in &functions {
        let sig = sema.signature(f)?;
        sema.fns.insert(f.name.clone(), sig);
    }
    let order = call_order(&functions)?;
    let inits = ast.consts.iter().map(|c| (c.ty.as_ref(), Some(&c.init), c.span))
        .chain(ast.overrides.iter().map(|o| (o.ty.as_ref(), o.init.as_ref(), o.span)))
        .chain(ast.globals.iter().map(|g| (g.ty.as_ref(), g.init.as_ref(), g.span)));
    for (ty, init, span) in inits {
        let Some(init) = init else { continue };
        let from = sema.value(init)?;
        if let Some(to) = ty.and_then(|t| sema.resolve(t)) {
            sema.expect(&from, &to, span)?;
        }
    }
    for e in &ast.asserts {
        sema.const_assert(e)?;
    }
    for f in &mut functions {
        sema.function(f)?;
    }
    let aliases = sema.aliases_places;
    ast.functions = functions;
    check_uniformity(ast, decls, &order)?;
    Ok(aliases)
}

/// The type a module-scope variable without one takes from `init`, when it is known here.
pub(crate) fn initializer_type(ast: &WgslAst, decls: &ModuleDecls<'_>, init: &WgslExpr) -> Option<WgslType> {
    Sema::new(ast, decls).value(init).ok()?.concrete()
}

/// The result struct of `frexp` or `modf` that a module-scope variable without a type takes
/// from `init`. Its name starts as no name in WGSL source can.
pub(crate) fn initializer_result(ast: &WgslAst, decls: &ModuleDecls<'_>, init: &WgslExpr) -> Option<CheckedWgslStruct> {
    let ty = match Sema::new(ast, decls).value(init).ok()? {
        // It reads an override declared without a type, so it has a value.
        Ty::Unknown => {
            let ModuleDecls { aliases, struct_map, structs, consts, vals, .. } = *decls;
            const_ty(&ConstEval::new(&ModuleScope { ast, aliases, struct_map, structs, consts, vals }).eval(init).ok()?)
        }
        ty => ty,
    };
    let Ty::Result(members) = ty else { return None };
    let frexp = members[1].0 == "exp";
    let (mut fields, mut end, mut align) = (Vec::new(), 0, 1);
    for (name, ty) in members {
        let ty = ty.concrete()?;
        let (size, al) = wgsl_layout(&ty, &[]);
        let byte_offset = layout_round_up(end, al);
        fields.push(CheckedWgslField { name: name.into(), ty, byte_offset, location: None, builtin: None });
        (end, align) = (byte_offset + size, align.max(al));
    }
    let (s, lanes) = match fields[0].ty {
        WgslType::Scalar(s) => (s, 1),
        WgslType::Vec(n, s) => (s, n as usize),
        _ => return None,
    };
    let name = format!("__{}", result_struct(frexp, s, lanes));
    Some(CheckedWgslStruct { name, fields, byte_size: layout_round_up(end, align), align, flags: 0 })
}

fn check_module_names(ast: &WgslAst, functions: &[WgslFnDecl]) -> Result<(), GpuError> {
    let names = ast.aliases.iter().map(|d| (&d.name, d.span))
        .chain(ast.structs.iter().map(|d| (&d.name, d.span)))
        .chain(ast.consts.iter().map(|d| (&d.name, d.span)))
        .chain(ast.overrides.iter().map(|d| (&d.name, d.span)))
        .chain(ast.globals.iter().map(|d| (&d.name, d.span)))
        .chain(functions.iter().map(|d| (&d.name, d.span)));
    let mut seen = HashSet::new();
    for (name, span) in names {
        if !seen.insert(name) {
            return fail(span, format!("'{name}' is declared twice"));
        }
    }
    Ok(())
}

/// The functions after those they call. None calls itself, directly or through others.
fn call_order(fns: &[WgslFnDecl]) -> Result<Vec<usize>, GpuError> {
    let index: HashMap<&str, usize> = fns.iter().enumerate().map(|(i, f)| (f.name.as_str(), i)).collect();
    let callees: Vec<Vec<usize>> = fns.iter().map(|f| crate::wgsl_check::callees(f).filter_map(|n| index.get(n).copied()).collect()).collect();
    dependency_order(&callees).map_err(|f| shader_error(fns[f].span, format!("recursion through function '{}'", fns[f].name)))
}

impl ConstScope for Sema<'_> {
    fn ident(&self, name: &str) -> Option<&CVal> {
        match self.lookup(name) {
            Some(Binding::Const(_, v)) => v.as_ref(),
            Some(_) => None,
            None if self.overrides.contains_key(name) => None,
            None => self.decls.vals.get(name),
        }
    }
    fn resolve(&self, ty: &WgslTypeExpr) -> Option<WgslType> {
        Sema::resolve(self, ty)
    }
    fn structure(&self, index: usize) -> Option<&CheckedWgslStruct> {
        self.decls.structs.get(index)
    }
    fn user_fn(&self, name: &str) -> bool {
        self.fns.contains_key(name)
    }
    fn is_override(&self, name: &str) -> bool {
        self.lookup(name).is_none() && self.overrides.contains_key(name)
    }
}

impl<'a> Sema<'a> {
    fn new(ast: &'a WgslAst, decls: &'a ModuleDecls<'a>) -> Self {
        let mut sema = Sema {
            decls,
            globals: decls.globals.iter().map(|g| (g.name.as_str(), g)).collect(),
            overrides: HashMap::new(),
            const_names: HashMap::new(),
            fns: HashMap::new(),
            scopes: Vec::new(),
            loops: Vec::new(),
            ret: Ty::Void,
            local_bytes: 0,
            aliases_places: false,
        };
        for c in &ast.consts {
            let ty = c.ty.as_ref().and_then(|t| sema.resolve(t)).map(Ty::Val);
            sema.const_names.insert(&c.name, ty);
        }
        for o in &ast.overrides {
            let ty = o.ty.as_ref().and_then(|t| sema.resolve(t));
            sema.overrides.insert(&o.name, ty);
        }
        sema
    }

    fn lookup(&self, name: &str) -> Option<&Binding> {
        self.scopes.iter().rev().find_map(|s| s.get(name))
    }

    /// Fails where a name of the function hides the predeclared `name`.
    fn predeclared(&self, name: &str, span: Span) -> Result<(), GpuError> {
        match self.lookup(name) {
            Some(_) => fail(span, format!("'{name}' is a name of the function here")),
            None => Ok(()),
        }
    }

    fn resolve(&self, te: &WgslTypeExpr) -> Option<WgslType> {
        resolve_wgsl_type(te, self.decls.aliases, self.decls.struct_map, self.decls.consts).ok()
    }

    /// The type `te` names, checked: none when its array lengths are not understood here.
    fn declared(&mut self, te: &WgslTypeExpr, span: Span) -> Result<Option<WgslType>, GpuError> {
        let mut array = te;
        while let WgslTypeExpr::Array(elem, len) = array {
            array = elem;
            let Some(len) = len else { continue };
            self.value(len)?;
            let runtime = self.runtime_name(len);
            if let Some(n) = runtime.filter(|n| self.lookup(n).is_some()) {
                return fail(len.span, format!("an array length depends on '{n}'"));
            }
            match ConstEval::new(&*self).eval(len) {
                Err(Fault::Error(msg)) => return fail(len.span, msg),
                Ok(n) if n.as_i128().is_none_or(|n| n <= 0) && runtime.is_none() => return fail(len.span, "invalid array length"),
                _ => {}
            }
        }
        if let Some(n) = unknown_type_name(te, self.decls) {
            return fail(span, format!("unknown type '{n}'"));
        }
        let ty = self.resolve(te);
        if let Some(Err(msg)) = ty.as_ref().map(|t| check_pointer_type(t, self.decls.structs)) {
            return fail(span, msg);
        }
        Ok(ty)
    }

    fn signature(&mut self, f: &WgslFnDecl) -> Result<FnSig, GpuError> {
        let entry = f.attrs.iter().any(|a| matches!(a, WgslAttr::Vertex | WgslAttr::Fragment | WgslAttr::Compute));
        let must_use = f.attrs.iter().any(|a| matches!(a, WgslAttr::MustUse));
        if must_use && f.ret_ty.is_none() {
            return fail(f.span, format!("function '{}' has no result to use", f.name));
        }
        let mut params = Vec::with_capacity(f.params.len());
        for p in &f.params {
            let Some(ty) = self.declared(&p.ty, p.span)? else {
                params.push(Ty::Unknown);
                continue;
            };
            let alias = matches!(ty, WgslType::Ptr(..) | WgslType::Texture { .. } | WgslType::StorageTexture { .. } | WgslType::Sampler(_));
            if alias && entry || !alias && !constructible(&ty, self.decls.structs) {
                return fail(p.span, format!("parameter '{}' cannot have type {ty:?}", p.name));
            }
            self.aliases_places |= alias;
            params.push(Ty::Val(ty));
        }
        let ret = match &f.ret_ty {
            None => Ty::Void,
            Some(te) => match self.declared(te, f.span)? {
                None => Ty::Unknown,
                Some(t) if constructible(&t, self.decls.structs) => Ty::Val(t),
                Some(t) => return fail(f.span, format!("function '{}' cannot return {t:?}", f.name)),
            },
        };
        Ok(FnSig { entry, must_use, params, ret })
    }

    fn declare(&mut self, name: &str, b: Binding, span: Span) -> Result<(), GpuError> {
        // Lowering finds a module's variables by name: expansion renames the local one.
        self.aliases_places |= self.globals.contains_key(name);
        if let Some(l) = self.loops.last_mut().filter(|l| l.continued && l.depth == self.scopes.len()) {
            l.late.push(name.to_string());
        }
        let Some(scope) = self.scopes.last_mut() else { return Ok(()) };
        if scope.insert(name.to_string(), b).is_some() {
            return fail(span, format!("'{name}' is declared twice in one scope"));
        }
        Ok(())
    }

    fn function(&mut self, f: &mut WgslFnDecl) -> Result<(), GpuError> {
        let Some(sig) = self.fns.get(&f.name) else { return Ok(()) };
        self.local_bytes = 0;
        self.ret = sig.ret.clone();
        let params = sig.params.clone();
        self.scopes = vec![HashMap::new()];
        for (p, ty) in f.params.iter().zip(params) {
            self.declare(&p.name, Binding::Value(ty), p.span)?;
        }
        self.stmts(&mut f.body, f.span)?;
        self.scopes.clear();
        let exits = behavior(&f.body).or_else(|msg| fail(f.span, format!("function '{}': {msg}", f.name)))?;
        if exits & (BREAK | CONTINUE) != 0 {
            return fail(f.span, format!("function '{}' has a 'break' or 'continue' outside a loop", f.name));
        }
        if exits & NEXT != 0 && self.ret != Ty::Void {
            return fail(f.span, format!("function '{}' can end without returning a value", f.name));
        }
        Ok(())
    }

    /// Charge declared and inferred locals alike using the already computed WGSL layout.
    fn account_local(&mut self, name: &str, ty: &WgslType, span: Span) -> Result<(), GpuError> {
        let limits = self.decls.limits;
        let (size, _) = wgsl_layout(ty, self.decls.structs);
        check_type_size(size, format_args!("variable '{name}'"))?;
        let size = size as usize;
        if matches!(ty, WgslType::Array(..)) && size > limits.max_local_array_bytes {
            return fail(span, format!("local array '{name}' size {size} exceeds limit {}", limits.max_local_array_bytes));
        }
        self.local_bytes = self.local_bytes.saturating_add(size);
        if self.local_bytes > limits.max_private_memory_bytes {
            return fail(span, format!("function memory {} exceeds limit {}", self.local_bytes, limits.max_private_memory_bytes));
        }
        Ok(())
    }

    /// The runtime value `e` reads, if any: no const-expression does.
    fn runtime_name<'e>(&self, e: &'e WgslExpr) -> Option<&'e str> {
        let mut names = Vec::new();
        collect_wgsl_expr_idents(e, &mut names);
        names.into_iter().find(|n| match self.lookup(n) {
            Some(b) => !matches!(b, Binding::Const(..)),
            None => self.globals.contains_key(n) || self.overrides.contains_key(n) || self.fns.contains_key(*n),
        })
    }

    fn const_assert(&mut self, e: &WgslExpr) -> Result<(), GpuError> {
        self.condition(e)?;
        if let Some(n) = self.runtime_name(e) {
            return fail(e.span, format!("a const_assert depends on '{n}'"));
        }
        match ConstEval::new(&*self).eval(e) {
            Ok(CVal::Bool(false)) => fail(e.span, "the const_assert is false"),
            Err(Fault::Error(msg)) => fail(e.span, msg),
            _ => Ok(()),
        }
    }

    /// A loop's body, in scopes of its own that stay for what follows the body in the loop.
    fn loop_body(&mut self, body: &mut [WgslStmt], span: Span) -> Result<Loop, GpuError> {
        self.scopes.push(HashMap::new());
        self.loops.push(Loop { depth: self.scopes.len(), ..Loop::default() });
        self.stmts(body, span)?;
        Ok(self.loops.pop().unwrap_or_default())
    }

    fn block(&mut self, body: &mut [WgslStmt], span: Span) -> Result<(), GpuError> {
        self.scopes.push(HashMap::new());
        let res = self.stmts(body, span);
        self.scopes.pop();
        res
    }

    fn stmts(&mut self, body: &mut [WgslStmt], span: Span) -> Result<(), GpuError> {
        body.iter_mut().try_for_each(|s| self.stmt(s, span))
    }

    fn expect(&self, from: &Ty, to: &WgslType, span: Span) -> Result<(), GpuError> {
        if from.assignable_to(to) { Ok(()) } else { fail(span, format!("a value of type {from:?} where {to:?} is expected")) }
    }

    fn condition(&mut self, e: &WgslExpr) -> Result<(), GpuError> {
        let t = self.value(e)?;
        self.expect(&t, &WgslType::Scalar(IrScalar::Bool), e.span)
    }

    /// Checks a declaration's type against its initializer. The declared or inferred type.
    fn initialized(&mut self, te: Option<&WgslTypeExpr>, init: &WgslExpr) -> Result<(Ty, Option<WgslType>), GpuError> {
        let from = self.value(init)?;
        if from == Ty::Void {
            return fail(init.span, "an initializer has no value");
        }
        let Some(te) = te else {
            let ty = from.clone().concrete();
            return Ok((from, ty));
        };
        let ty = self.declared(te, init.span)?;
        if let Some(to) = &ty {
            self.expect(&from, to, init.span)?;
        }
        Ok((ty.clone().map_or(Ty::Unknown, Ty::Val), ty))
    }

    /// Writes out an array length read from the function's own constants: types are resolved
    /// where only the module's are known.
    fn settle_length(&self, len: &mut WgslExpr) {
        let mut names = Vec::new();
        collect_wgsl_expr_idents(len, &mut names);
        if !names.iter().any(|n| matches!(self.lookup(n), Some(Binding::Const(..)))) {
            return;
        }
        let n = ConstEval::new(self).eval(len).ok().and_then(|v| v.as_i128()).and_then(|n| i64::try_from(n).ok());
        if let Some(n) = n {
            len.kind = WgslExprKind::AbstractInt(n);
        }
    }

    fn settle(&self, e: &mut WgslExpr) {
        expr_lengths(e, &mut |len| self.settle_length(len));
    }

    /// Settles the array lengths `s` has outside the statements in it.
    fn settle_stmt(&self, s: &mut WgslStmt) {
        match s {
            WgslStmt::Let { ty, init, .. } | WgslStmt::Const { ty, init, .. } => {
                if let Some(t) = ty { type_lengths(t, &mut |len| self.settle_length(len)); }
                self.settle(init);
            }
            WgslStmt::Var { ty, init, .. } => {
                if let Some(t) = ty { type_lengths(t, &mut |len| self.settle_length(len)); }
                if let Some(e) = init { self.settle(e); }
            }
            WgslStmt::Assign { lhs, rhs, .. } => {
                self.settle(lhs);
                self.settle(rhs);
            }
            WgslStmt::PhonyAssign(e) | WgslStmt::ConstAssert(e) | WgslStmt::Expr(e) | WgslStmt::Return(Some(e))
            | WgslStmt::IncDec { target: e, .. } | WgslStmt::If { cond: e, .. } | WgslStmt::While { cond: e, .. } => self.settle(e),
            WgslStmt::Switch { expr, cases } => {
                self.settle(expr);
                cases.iter_mut().flat_map(|c| &mut c.selectors).for_each(|e| self.settle(e));
            }
            // Their conditions read what is declared inside them.
            WgslStmt::For { .. } | WgslStmt::Loop { .. } => {}
            WgslStmt::Block(_) | WgslStmt::Return(None) | WgslStmt::Break | WgslStmt::Continue | WgslStmt::Discard => {}
        }
    }

    fn stmt(&mut self, s: &mut WgslStmt, span: Span) -> Result<(), GpuError> {
        self.settle_stmt(s);
        match s {
            WgslStmt::Block(b) => self.block(b, span),
            WgslStmt::Let { name, ty, init } => {
                let (_, t) = self.initialized(ty.as_ref(), init)?;
                if let Some(t) = &t {
                    self.aliases_places |= !constructible(t, self.decls.structs);
                    self.account_local(name, t, init.span)?;
                }
                self.declare(name, Binding::Value(t.map_or(Ty::Unknown, Ty::Val)), init.span)
            }
            WgslStmt::Const { name, ty, init } => {
                let (t, _) = self.initialized(ty.as_ref(), init)?;
                if let Some(n) = self.runtime_name(init) {
                    return fail(init.span, format!("constant '{name}' depends on '{n}'"));
                }
                let v = decl_value(&ConstEval::new(&*self), &*self, ty.as_ref(), init).ok();
                self.declare(name, Binding::Const(t, v), init.span)
            }
            WgslStmt::Var { name, ty, init, store } => {
                let at = init.as_ref().map_or(span, |e| e.span);
                let t = match (&ty, &init) {
                    (te, Some(init)) => self.initialized(te.as_ref(), init)?.1,
                    (Some(te), None) => self.declared(te, at)?,
                    (None, None) => return fail(at, format!("variable '{name}' needs a type or an initializer")),
                };
                if let Some(t) = &t {
                    if !constructible(t, self.decls.structs) { return fail(at, format!("variable '{name}' cannot store {t:?}")); }
                    self.account_local(name, t, at)?;
                }
                *store = t.clone();
                self.declare(name, Binding::Var(t), at)
            }
            WgslStmt::Assign { lhs, op, rhs } => {
                let place = self.ty(lhs)?;
                let mut from = self.value(rhs)?;
                let at = lhs.span;
                if let Some(to) = self.writable(&place, at)? {
                    if let Some(binary) = op.compound() {
                        let cur = self.load(place.clone(), at)?;
                        from = self.binary(binary, cur, from, at)?;
                    }
                    self.expect(&from, &to, at)?;
                }
                if let Some(split) = self.split_lanes(&place, lhs, *op, rhs)? {
                    *s = split;
                }
                Ok(())
            }
            WgslStmt::IncDec { target, is_inc } => {
                let place = self.ty(target)?;
                let at = target.span;
                if let Some(t) = self.writable(&place, at)? {
                    if !matches!(t, WgslType::Scalar(IrScalar::I32 | IrScalar::U32)) {
                        return fail(at, "only an integer can be incremented or decremented");
                    }
                }
                let op = if *is_inc { WgslAssignOp::Add } else { WgslAssignOp::Sub };
                let one = WgslExpr { kind: WgslExprKind::AbstractInt(1), span: at };
                if let Some(split) = self.split_lanes(&place, target, op, &one)? {
                    *s = split;
                }
                Ok(())
            }
            WgslStmt::PhonyAssign(e) => match self.value(e)? {
                Ty::Void => fail(e.span, "a phony assignment needs a value"),
                _ => Ok(()),
            },
            WgslStmt::ConstAssert(e) => {
                self.const_assert(e)?;
                *s = WgslStmt::Block(Vec::new());
                Ok(())
            }
            WgslStmt::Expr(e) => {
                let WgslExprKind::Call { callee, .. } = &e.kind else {
                    return fail(e.span, "an expression statement must be a function call");
                };
                let t = self.ty(e)?;
                let must_use = match self.fns.get(callee) {
                    Some(sig) => sig.must_use,
                    None => t != Ty::Void && !callee.starts_with("atomic"),
                };
                if must_use { fail(e.span, format!("the result of '{callee}' is not used")) } else { Ok(()) }
            }
            WgslStmt::If { cond, then_body, else_body } => {
                self.condition(cond)?;
                self.block(then_body, span)?;
                self.block(else_body, span)
            }
            WgslStmt::Switch { expr, cases } => {
                let t = self.value(expr)?;
                if !matches!(t, Ty::Unknown | Ty::Val(WgslType::Scalar(IrScalar::I32 | IrScalar::U32)) | Ty::Abstract { float: false, lanes: 1, len: None }) {
                    return fail(expr.span, "a switch selector must be an integer");
                }
                let mut taken = HashSet::new();
                // The selector and all its cases have one type.
                let mut kind = t.lanes().map(|(k, _)| k);
                for c in cases.iter_mut() {
                    for sel in &c.selectors {
                        let v = self.value(sel)?;
                        if v != Ty::Unknown {
                            let of = v.lanes().filter(|(k, lanes)| *lanes == 1 && matches!(k, Sc::AInt | Sc::Is(IrScalar::I32 | IrScalar::U32)));
                            let Some(k) = of.and_then(|(k, _)| unify(kind.unwrap_or(k), k)) else {
                                return fail(sel.span, format!("a case of type {v:?} in a switch over {t:?}"));
                            };
                            kind = Some(k);
                        }
                        let n = match ConstEval::new(&*self).eval(sel) {
                            Ok(CVal::AInt(n)) => n,
                            Ok(CVal::I32(n)) => i64::from(n),
                            Ok(CVal::U32(n)) => i64::from(n),
                            Err(Fault::Error(msg)) => return fail(sel.span, msg),
                            _ => match self.runtime_name(sel) {
                                Some(n) => return fail(sel.span, format!("a case selector depends on '{n}'")),
                                None => continue,
                            },
                        };
                        if !taken.insert(n) {
                            return fail(sel.span, format!("the switch has two cases for {n}"));
                        }
                    }
                    self.block(&mut c.body, span)?;
                }
                match cases.iter().filter(|c| c.is_default).count() {
                    1 => Ok(()),
                    n => fail(expr.span, format!("a switch needs one default case, not {n}")),
                }
            }
            WgslStmt::For { init, cond, update, body } => {
                self.scopes.push(HashMap::new());
                if let Some(i) = init { self.stmt(i, span)?; }
                if let Some(c) = cond {
                    self.settle(c);
                    self.condition(c)?;
                }
                if let Some(u) = update { self.stmt(u, span)?; }
                self.loop_body(body, span)?;
                self.scopes.truncate(self.scopes.len() - 2);
                Ok(())
            }
            WgslStmt::While { cond, body } => {
                self.condition(cond)?;
                self.loop_body(body, span)?;
                self.scopes.pop();
                Ok(())
            }
            WgslStmt::Loop { body, continuing, break_if } => {
                // The continuing block sees the body's declarations, `break if` the block's.
                let skipped = self.loop_body(body, span)?.late;
                if let Some(scope) = self.scopes.last_mut() {
                    scope.extend(skipped.into_iter().map(|name| (name, Binding::Skipped)));
                }
                self.scopes.push(HashMap::new());
                self.stmts(continuing, span)?;
                if let Some(c) = break_if {
                    self.settle(c);
                    self.condition(c)?;
                }
                self.scopes.truncate(self.scopes.len() - 2);
                Ok(())
            }
            WgslStmt::Return(e) => {
                let ret = self.ret.clone();
                match (e, ret) {
                    (None, Ty::Void | Ty::Unknown) => Ok(()),
                    (None, _) => fail(span, "return needs a value"),
                    (Some(e), Ty::Void) => fail(e.span, "a function without a return type returns a value"),
                    (Some(e), Ty::Val(to)) => {
                        let from = self.value(e)?;
                        self.expect(&from, &to, e.span)
                    }
                    (Some(e), _) => self.value(e).map(|_| ()),
                }
            }
            WgslStmt::Continue => {
                if let Some(l) = self.loops.last_mut() { l.continued = true; }
                Ok(())
            }
            WgslStmt::Break | WgslStmt::Discard => Ok(()),
        }
    }

    /// The type a store to `place` takes (none when not known).
    fn writable(&self, place: &Ty, span: Span) -> Result<Option<WgslType>, GpuError> {
        let (space, ty, view) = match place {
            Ty::Unknown => return Ok(None),
            Ty::Ref { space, ty, view } => (space, ty, view),
            _ => return fail(span, "cannot assign to a value"),
        };
        if matches!(space, WgslAddrSpace::Uniform | WgslAddrSpace::Storage { read_write: false } | WgslAddrSpace::Handle) {
            return fail(span, format!("cannot write to {space:?} memory"));
        }
        if !constructible(ty, self.decls.structs) {
            return fail(span, format!("cannot assign a value of type {ty:?}"));
        }
        if let View::Lanes(lanes, n) = view {
            let lanes = &lanes[..*n as usize];
            if (1..lanes.len()).any(|i| lanes[..i].contains(&lanes[i])) {
                return fail(span, "an assigned swizzle names a lane twice");
            }
        }
        Ok(Some(ty.clone()))
    }

    /// `lhs op rhs` when `lhs` goes through several lanes of a vector, as assignments to whole
    /// vectors' single lanes.
    fn split_lanes(&mut self, place: &Ty, lhs: &WgslExpr, op: WgslAssignOp, rhs: &WgslExpr) -> Result<Option<WgslStmt>, GpuError> {
        let Ty::Ref { view, ty, .. } = place else { return Ok(None) };
        // Walk down to the vector: each step is a swizzle, or an index into one.
        let (mut base, mut index, mut lanes) = (lhs, None, None);
        while let (WgslExprKind::Field(b, _) | WgslExprKind::Index(b, _), Ty::Ref { view, .. }) = (&base.kind, self.ty(base)?) {
            match view {
                View::Whole => break,
                View::Lanes(l, n) if lanes.is_none() => lanes = Some((l, n)),
                View::Lane => if let WgslExprKind::Index(_, i) = &base.kind { index = Some(&**i) },
                _ => {}
            }
            base = b;
        }
        let Some((lanes, n)) = lanes else { return Ok(None) };
        let sp = lhs.span;
        let ex = |kind| WgslExpr { kind, span: sp };
        let ident = |n: &str| ex(WgslExprKind::Ident(n.into()));
        let lit = |v: u8| ex(WgslExprKind::AbstractInt(i64::from(v)));
        let at = |base: WgslExpr, i: WgslExpr| ex(WgslExprKind::Index(Box::new(base), Box::new(i)));
        let deref = |e: WgslExpr| ex(WgslExprKind::Unary(WgslUnaryOp::Deref, Box::new(e)));
        let size = |v: &WgslType| if let WgslType::Vec(n, _) = v { *n } else { 0 };
        let (vector, size) = match self.ty(base)? {
            Ty::Val(WgslType::Ptr(_, v)) => (deref(base.clone()), size(&v)),
            Ty::Ref { ty, .. } => (base.clone(), size(&ty)),
            _ => return Ok(None),
        };
        self.aliases_places = true;
        if *view == View::Lane {
            // One lane of the swizzle: `v.zx.y`, or `v.zx[i]` with the lane read from a table.
            let lane = match (&lhs.kind, index) {
                (WgslExprKind::Field(_, f), _) => lit(lanes[crate::wgsl_ast::swizzle_lanes(f).map_or(0, |l| l.0[0]) as usize & 3]),
                (_, Some(i)) => {
                    let table = WgslExprKind::TypeCall {
                        ty: WgslTypeExpr::Vec(n, Box::new(WgslTypeExpr::Named("u32".into()))),
                        args: lanes[..n as usize].iter().map(|&l| lit(l)).collect(),
                    };
                    at(ex(table), i.clone())
                }
                _ => return Ok(None),
            };
            return Ok(Some(WgslStmt::Assign { lhs: at(vector, lane), op, rhs: rhs.clone() }));
        }
        if op == WgslAssignOp::Assign && n == size {
            // Every lane: the vector itself takes the value's lanes in their order.
            let from = |lane: u8| lanes[..n as usize].iter().position(|&l| l == lane).map_or('x', |i| char::from(b"xyzw"[i]));
            let rhs = ex(WgslExprKind::Field(Box::new(rhs.clone()), (0..n).map(from).collect()));
            return Ok(Some(WgslStmt::Assign { lhs: vector, op, rhs }));
        }
        let place = ex(WgslExprKind::Unary(WgslUnaryOp::AddrOf, Box::new(vector)));
        let held = || deref(ident("__place"));
        let value = match op.compound() {
            None => rhs.clone(),
            Some(binary) => {
                let swizzle: String = lanes[..n as usize].iter().map(|&l| char::from(b"xyzw"[l as usize])).collect();
                let cur = ex(WgslExprKind::Field(Box::new(held()), swizzle));
                ex(WgslExprKind::Binary(binary, Box::new(cur), Box::new(rhs.clone())))
            }
        };
        let mut block = vec![
            WgslStmt::Let { name: "__place".into(), ty: None, init: place },
            WgslStmt::Let { name: "__lanes".into(), ty: type_expr(ty, self.decls.structs), init: value },
        ];
        block.extend((0..n).map(|i| WgslStmt::Assign {
            lhs: at(held(), lit(lanes[i as usize])),
            op: WgslAssignOp::Assign,
            rhs: at(ident("__lanes"), lit(i)),
        }));
        Ok(Some(WgslStmt::Block(block)))
    }

    /// The type of `e` read as a value.
    fn value(&mut self, e: &WgslExpr) -> Result<Ty, GpuError> {
        let t = self.ty(e)?;
        self.load(t, e.span)
    }

    fn load(&self, t: Ty, span: Span) -> Result<Ty, GpuError> {
        match t {
            Ty::Ref { ty, .. } if constructible(&ty, self.decls.structs) => Ok(Ty::Val(ty)),
            Ty::Ref { ty, .. } => fail(span, format!("a value of type {ty:?} cannot be read")),
            t => Ok(t),
        }
    }

    fn ty(&mut self, e: &WgslExpr) -> Result<Ty, GpuError> {
        let scalar = |s| Ok(Ty::Val(WgslType::Scalar(s)));
        match &e.kind {
            WgslExprKind::BoolLit(_) => Ok(BOOL),
            WgslExprKind::AbstractInt(_) => Ok(val(Sc::AInt, 1)),
            WgslExprKind::AbstractFloat(_) => Ok(val(Sc::AFloat, 1)),
            WgslExprKind::I32Lit(_) => scalar(IrScalar::I32),
            WgslExprKind::U32Lit(_) => Ok(U32),
            WgslExprKind::F32Lit(_) => scalar(IrScalar::F32),
            WgslExprKind::F16Lit(_) => scalar(IrScalar::F16),
            WgslExprKind::Ident(n) => self.ident_ty(n, e.span),
            WgslExprKind::Unary(op, a) => self.unary(*op, a, e.span),
            WgslExprKind::Binary(op, a, b) => {
                let (a, b) = (self.value(a)?, self.value(b)?);
                self.binary(*op, a, b, e.span)
            }
            WgslExprKind::Call { callee, args } => self.call(callee, args, e.span),
            WgslExprKind::TypeCall { ty, args } => {
                let head = match ty {
                    WgslTypeExpr::Vec(n, _) => format!("vec{n}"),
                    WgslTypeExpr::Mat(c, r, _) => format!("mat{c}x{r}"),
                    _ => "array".into(),
                };
                self.predeclared(&head, e.span)?;
                let args = args.iter().map(|a| self.value(a)).collect::<Result<Vec<_>, _>>()?;
                let ty = self.declared(ty, e.span)?;
                match ty {
                    Some(ty) => self.construct(ty, &args, e.span),
                    None => Ok(Ty::Unknown),
                }
            }
            WgslExprKind::Bitcast { ty, arg } => {
                self.predeclared("bitcast", e.span)?;
                let from = self.value(arg)?;
                let to = self.declared(ty, e.span)?.map_or(Ty::Unknown, Ty::Val);
                let bits = |t: &Ty| match t.lanes() {
                    Some((Sc::Is(IrScalar::Bool), _)) | None => None,
                    Some((Sc::Is(IrScalar::F16), n)) => Some(16 * n),
                    Some((_, n)) => Some(32 * n),
                };
                if from != Ty::Unknown && to != Ty::Unknown && (bits(&to).is_none() || bits(&from) != bits(&to)) {
                    return fail(e.span, format!("bitcast does not make {to:?} of {from:?}"));
                }
                Ok(to)
            }
            WgslExprKind::Index(base, i) => {
                let b = self.ty(base)?;
                let it = self.value(i)?;
                if !matches!(it, Ty::Unknown | Ty::Val(WgslType::Scalar(IrScalar::I32 | IrScalar::U32)) | Ty::Abstract { float: false, lanes: 1, len: None }) {
                    return fail(i.span, "an index must be an integer");
                }
                self.index(b, i, e.span)
            }
            WgslExprKind::Field(base, f) => {
                let b = self.ty(base)?;
                self.field(b, f, e.span)
            }
        }
    }

    fn ident_ty(&self, name: &str, span: Span) -> Result<Ty, GpuError> {
        let reference = |space, ty: &WgslType| Ty::Ref { space, ty: ty.clone(), view: View::Whole };
        if let Some(b) = self.lookup(name) {
            return Ok(match b {
                Binding::Skipped => return fail(span, format!("a 'continue' skips the declaration of '{name}'")),
                Binding::Value(t) | Binding::Const(t, _) => t.clone(),
                Binding::Var(Some(t)) => reference(WgslAddrSpace::Function, t),
                Binding::Var(None) => Ty::Unknown,
            });
        }
        if let Some(g) = self.globals.get(name) {
            if matches!(g.ty, WgslType::Struct(i) if self.decls.structs[i].name.starts_with("__")) {
                return Ok(Ty::Unknown);
            }
            return Ok(if g.space == WgslAddrSpace::Handle { Ty::Val(g.ty.clone()) } else { reference(g.space, &g.ty) });
        }
        if let Some(declared) = self.const_names.get(name) {
            return Ok(declared.clone().or_else(|| self.decls.vals.get(name).map(const_ty)).unwrap_or(Ty::Unknown));
        }
        if let Some(ty) = self.overrides.get(name) {
            // The type of an override declared without one is its initializer's; not tracked.
            return Ok(ty.clone().map_or(Ty::Unknown, Ty::Val));
        }
        fail(span, format!("'{name}' names no value"))
    }

    fn unary(&mut self, op: WgslUnaryOp, a: &WgslExpr, span: Span) -> Result<Ty, GpuError> {
        match op {
            WgslUnaryOp::AddrOf => match self.ty(a)? {
                Ty::Unknown => {
                    self.aliases_places = true;
                    Ok(Ty::Unknown)
                }
                Ty::Ref { space, ty, view: View::Whole } if space != WgslAddrSpace::Handle => Ok(Ty::Val(WgslType::Ptr(space, Box::new(ty)))),
                Ty::Ref { .. } => fail(span, "a vector's lanes have no address"),
                _ => fail(span, "only a variable has an address"),
            },
            WgslUnaryOp::Deref => {
                self.aliases_places = true;
                match self.value(a)? {
                    Ty::Unknown => Ok(Ty::Unknown),
                    Ty::Val(WgslType::Ptr(space, ty)) => Ok(Ty::Ref { space, ty: *ty, view: View::Whole }),
                    t => fail(span, format!("a value of type {t:?} is no pointer")),
                }
            }
            _ => {
                let t = self.value(a)?;
                if t == Ty::Unknown { return Ok(t); }
                let ok = t.lanes().is_some_and(|(s, _)| match op {
                    WgslUnaryOp::Neg => !matches!(s, Sc::Is(IrScalar::Bool | IrScalar::U32)),
                    WgslUnaryOp::Not => s == Sc::Is(IrScalar::Bool),
                    _ => matches!(s, Sc::AInt | Sc::Is(IrScalar::I32 | IrScalar::U32)),
                });
                if ok { Ok(t) } else { fail(span, format!("operator {op:?} does not take {t:?}")) }
            }
        }
    }

    fn binary(&self, op: WgslBinOp, a: Ty, b: Ty, span: Span) -> Result<Ty, GpuError> {
        use WgslBinOp::*;
        let mismatch = || fail(span, format!("operator {op:?} does not take {a:?} and {b:?}"));
        if a == Ty::Unknown || b == Ty::Unknown {
            return Ok(if matches!(op, And | Or) { BOOL } else { Ty::Unknown });
        }
        if a.matrix().is_some() || b.matrix().is_some() {
            return match matrix_binary(op, &a, &b) {
                Some(t) => Ok(t),
                None => mismatch(),
            };
        }
        let (Some((sa, na)), Some((sb, nb))) = (a.lanes(), b.lanes()) else { return mismatch() };
        if matches!(op, Shl | Shr) {
            let int = matches!(sa, Sc::AInt | Sc::Is(IrScalar::I32 | IrScalar::U32));
            if !int || !matches!(sb, Sc::AInt | Sc::Is(IrScalar::U32)) || na != nb {
                return mismatch();
            }
            return Ok(if sa == Sc::AInt && sb != Sc::AInt { Ty::Unknown } else { a });
        }
        let Some(s) = unify(sa, sb) else { return mismatch() };
        let is_bool = s == Sc::Is(IrScalar::Bool);
        let is_int = matches!(s, Sc::AInt | Sc::Is(IrScalar::I32 | IrScalar::U32));
        let mixes_lanes = matches!(op, Add | Sub | Mul | Div | Rem);
        if na != nb && !(mixes_lanes && (na == 1 || nb == 1)) {
            return mismatch();
        }
        let n = na.max(nb);
        match op {
            Add | Sub | Mul | Div | Rem if !is_bool => Ok(val(s, n)),
            And | Or if is_bool && n == 1 => Ok(BOOL),
            BitAnd | BitOr if is_bool || is_int => Ok(val(s, n)),
            BitXor if is_int => Ok(val(s, n)),
            Eq | Ne => Ok(val(Sc::Is(IrScalar::Bool), n)),
            Lt | Le | Gt | Ge if !is_bool => Ok(val(Sc::Is(IrScalar::Bool), n)),
            _ => mismatch(),
        }
    }

    /// A pointer's composite is named through it as through the reference it points with.
    fn through_pointer(&mut self, t: Ty) -> Ty {
        match t {
            Ty::Val(WgslType::Ptr(space, ty)) => {
                self.aliases_places = true;
                Ty::Ref { space, ty: *ty, view: View::Whole }
            }
            t => t,
        }
    }

    fn index(&mut self, base: Ty, i: &WgslExpr, span: Span) -> Result<Ty, GpuError> {
        let base = self.through_pointer(base);
        let composite = match &base {
            Ty::Ref { ty, .. } | Ty::Val(ty) => ty,
            &Ty::Abstract { float, lanes, len } => {
                let s = if float { Sc::AFloat } else { Sc::AInt };
                return match len {
                    Some(_) => Ok(val(s, lanes)),
                    None if lanes > 1 => Ok(val(s, 1)),
                    None => fail(span, "a number cannot be indexed"),
                };
            }
            &Ty::AbstractMat(_, r) => return Ok(val(Sc::AFloat, r)),
            Ty::Unknown => return Ok(Ty::Unknown),
            Ty::Void | Ty::Result(_) => return fail(span, "cannot index this value"),
        };
        let (elem, len, view) = match composite {
            // An override can size this array differently in every pipeline.
            WgslType::Array(elem, n) => ((**elem).clone(), n.filter(|_| self.overrides.is_empty()), View::Whole),
            WgslType::Vec(n, s) => (WgslType::Scalar(*s), Some(u32::from(*n)), View::Lane),
            WgslType::Mat(c, r, s) => (WgslType::Vec(*r, *s), Some(u32::from(*c)), View::Whole),
            t => return fail(span, format!("a value of type {t:?} cannot be indexed")),
        };
        let constant = match ConstEval::new(&*self).eval(i) {
            Ok(CVal::AInt(v)) => Some(v),
            Ok(CVal::I32(v)) => Some(i64::from(v)),
            Ok(CVal::U32(v)) => Some(i64::from(v)),
            _ => None,
        };
        if constant.is_some_and(|v| v < 0 || len.is_some_and(|n| v >= i64::from(n))) {
            return fail(span, format!("index {} is out of bounds", constant.unwrap_or(0)));
        }
        Ok(match base {
            Ty::Ref { space, .. } => Ty::Ref { space, ty: elem, view },
            _ => Ty::Val(elem),
        })
    }

    fn field(&mut self, base: Ty, name: &str, span: Span) -> Result<Ty, GpuError> {
        let base = self.through_pointer(base);
        let (s, n) = match &base {
            Ty::Unknown => return Ok(Ty::Unknown),
            Ty::Result(members) => return match members.iter().find(|(n, _)| *n == name) {
                Some((_, t)) => Ok((**t).clone()),
                None => fail(span, format!("no member '.{name}'")),
            },
            Ty::Ref { ty: WgslType::Struct(i), .. } | Ty::Val(WgslType::Struct(i)) => {
                let Some(f) = self.decls.structs[*i].fields.iter().find(|f| f.name == name) else {
                    return fail(span, format!("no member '.{name}'"));
                };
                return Ok(match &base {
                    Ty::Ref { space, .. } => Ty::Ref { space: *space, ty: f.ty.clone(), view: View::Whole },
                    _ => Ty::Val(f.ty.clone()),
                });
            }
            Ty::Ref { ty: WgslType::Vec(n, s), .. } => (Sc::Is(*s), *n),
            t => match t.lanes() {
                Some((s, n)) if n > 1 => (s, n),
                _ => return fail(span, format!("no member '.{name}' on {t:?}")),
            },
        };
        let Some((lanes, k)) = crate::wgsl_ast::swizzle_lanes(name).filter(|(l, k)| l[..*k as usize].iter().all(|&l| l < n)) else {
            return fail(span, format!("invalid swizzle '.{name}'"));
        };
        Ok(match (base, s) {
            (Ty::Ref { space, view, .. }, Sc::Is(s)) => {
                let through = |l: u8| if let View::Lanes(of, _) = view { of[l as usize] } else { l };
                if k == 1 {
                    Ty::Ref { space, ty: WgslType::Scalar(s), view: View::Lane }
                } else {
                    Ty::Ref { space, ty: WgslType::Vec(k, s), view: View::Lanes(lanes.map(through), k) }
                }
            }
            _ => val(s, k),
        })
    }

    fn call(&mut self, callee: &str, args: &[WgslExpr], span: Span) -> Result<Ty, GpuError> {
        let tys = args.iter().map(|a| self.value(a)).collect::<Result<Vec<_>, _>>()?;
        if self.lookup(callee).is_some() {
            return fail(span, format!("'{callee}' is no function"));
        }
        if let Some(sig) = self.fns.get(callee) {
            if sig.entry {
                return fail(span, format!("entry point '{callee}' cannot be called"));
            }
            if sig.params.len() != tys.len() {
                return fail(span, format!("'{callee}' takes {} arguments, not {}", sig.params.len(), tys.len()));
            }
            for (to, from) in sig.params.iter().zip(&tys) {
                if let Ty::Val(to) = to { self.expect(from, to, span)?; }
                if *from == Ty::Void { return fail(span, "an argument has no value"); }
            }
            return Ok(sig.ret.clone());
        }
        if self.globals.contains_key(callee) || self.const_names.contains_key(callee) || self.overrides.contains_key(callee) {
            return fail(span, format!("'{callee}' is no function"));
        }
        if let Some(ty) = self.resolve(&WgslTypeExpr::Named(callee.into())).or_else(|| predeclared_alias(callee)) {
            return self.construct(ty, &tys, span);
        }
        if let Some(t) = inferred_ctor(callee, &tys) {
            return t.ok_or_else(|| shader_error(span, format!("'{callee}' cannot be constructed from these values")));
        }
        self.builtin(callee, &tys, args, span)
    }

    /// The type of `ty(args..)`.
    fn construct(&self, ty: WgslType, args: &[Ty], span: Span) -> Result<Ty, GpuError> {
        if !constructible(&ty, self.decls.structs) {
            return fail(span, format!("a value of type {ty:?} cannot be constructed"));
        }
        if matches!(ty, WgslType::Array(_, Some(n)) if n as usize > MAX_CONST_LEAVES) {
            return fail(span, "too many elements for a value");
        }
        let fits = args.is_empty() || match &ty {
            WgslType::Array(elem, n) => {
                args.iter().try_for_each(|a| self.expect(a, elem, span))?;
                n.is_none_or(|n| n as usize == args.len())
            }
            WgslType::Struct(i) => {
                let fields = &self.decls.structs[*i].fields;
                for (f, a) in fields.iter().zip(args) { self.expect(a, &f.ty, span)?; }
                fields.len() == args.len()
            }
            _ => constructs(&Ty::Val(ty.clone()), args),
        };
        if !fits { return fail(span, format!("a value of type {ty:?} cannot be constructed from these values")); }
        Ok(Ty::Val(ty))
    }

    fn builtin(&self, name: &str, args: &[Ty], exprs: &[WgslExpr], span: Span) -> Result<Ty, GpuError> {
        let count = Packed4x8::builtin(name).map(|op| op.arity()..=op.arity()).or_else(|| builtin_arity(name));
        let unknown = count.is_none() && !name.starts_with("texture");
        if count.is_some_and(|count| !count.contains(&args.len())) {
            return fail(span, format!("'{name}' does not take {} arguments", args.len()));
        }
        if unknown { return fail(span, format!("no function '{name}'")); }
        if name.starts_with("texture") {
            return self.texture_builtin(name, args, exprs, span);
        }
        let scalar = |s| Ty::Val(WgslType::Scalar(s));
        let vec = |n, s| Ty::Val(WgslType::Vec(n, s));
        let bad = || shader_error(span, format!("'{name}' has no overload for these arguments"));
        // The kind and lanes that `args` share. Arguments of unknown type give none.
        let same = |args: &[Ty], takes: Takes, lanes: RangeInclusive<u8>| -> Result<Option<(Sc, u8)>, GpuError> {
            if args.contains(&Ty::Unknown) { return Ok(None); }
            let mut shared: Option<(Sc, u8)> = None;
            for a in args {
                let Some((s, n)) = a.lanes().filter(|(_, n)| lanes.contains(n)) else { return Err(bad()) };
                let kind = match shared {
                    None => Some(s),
                    Some((t, m)) if m == n => unify(s, t),
                    _ => None,
                };
                let Some(kind) = kind else { return Err(bad()) };
                shared = Some((kind, n));
            }
            let Some((s, n)) = shared else { return Ok(None) };
            let Some(s) = takes.converts(s) else { return Err(bad()) };
            Ok(Some((s, n)))
        };
        let whole = |shared: Option<(Sc, u8)>| shared.map_or(Ty::Unknown, |(s, n)| val(s, n));
        let lane = |shared: Option<(Sc, u8)>| shared.map_or(Ty::Unknown, |(s, _)| val(s, 1));
        if let Some(op) = name.strip_prefix("atomic") {
            let s = match args.first() {
                Some(Ty::Val(WgslType::Ptr(WgslAddrSpace::Workgroup | WgslAddrSpace::Storage { read_write: true }, t))) => match **t {
                    WgslType::Atomic(s) => s,
                    _ => return fail(span, format!("'{name}' needs a pointer to an atomic")),
                },
                Some(Ty::Unknown) => return Ok(Ty::Unknown),
                _ => return fail(span, format!("'{name}' needs a pointer to a writable atomic")),
            };
            for a in &args[1..] {
                self.expect(a, &WgslType::Scalar(s), span)?;
            }
            return Ok(match op {
                "Store" => Ty::Void,
                "CompareExchangeWeak" => Ty::Result([("old_value", Box::new(scalar(s))), ("exchanged", Box::new(BOOL))]),
                _ => scalar(s),
            });
        }
        Ok(match name {
            "workgroupBarrier" | "storageBarrier" => Ty::Void,
            "arrayLength" => match args {
                [Ty::Val(WgslType::Ptr(WgslAddrSpace::Storage { .. }, t))] if matches!(**t, WgslType::Array(_, None)) => U32,
                [Ty::Unknown] => U32,
                _ => return fail(span, "arrayLength needs a pointer to a runtime-sized array"),
            },
            "workgroupUniformLoad" => match args {
                [Ty::Unknown] => Ty::Unknown,
                [Ty::Val(WgslType::Ptr(WgslAddrSpace::Workgroup, t))] => match &**t {
                    WgslType::Atomic(s) => scalar(*s),
                    t if constructible(t, self.decls.structs) => Ty::Val(t.clone()),
                    _ => return fail(span, "workgroupUniformLoad cannot load this type"),
                },
                _ => return fail(span, "workgroupUniformLoad takes a pointer to workgroup memory"),
            },
            "any" | "all" => {
                same(args, Takes::Bool, 1..=4)?;
                BOOL
            }
            "dot" => lane(same(args, Takes::Number, 2..=4)?),
            "length" | "distance" => lane(same(args, Takes::Float, 1..=4)?),
            "dot4I8Packed" | "dot4U8Packed" | "unpack4xI8" | "unpack4xU8" | "unpack4x8unorm" | "unpack4x8snorm"
            | "unpack2x16unorm" | "unpack2x16snorm" | "unpack2x16float" => {
                for a in args { self.expect(a, &WgslType::Scalar(IrScalar::U32), span)?; }
                match name {
                    "dot4I8Packed" => scalar(IrScalar::I32),
                    "dot4U8Packed" => U32,
                    "unpack4xI8" => vec(4, IrScalar::I32),
                    "unpack4xU8" => vec(4, IrScalar::U32),
                    _ => vec(if name.starts_with("unpack4") { 4 } else { 2 }, IrScalar::F32),
                }
            }
            "pack4xI8" | "pack4xU8" | "pack4xI8Clamp" | "pack4xU8Clamp" | "pack4x8unorm" | "pack4x8snorm" | "pack2x16unorm"
            | "pack2x16snorm" | "pack2x16float" => {
                let from = match name {
                    "pack4xI8" | "pack4xI8Clamp" => IrScalar::I32,
                    "pack4xU8" | "pack4xU8Clamp" => IrScalar::U32,
                    _ => IrScalar::F32,
                };
                for a in args { self.expect(a, &WgslType::Vec(if name.starts_with("pack4") { 4 } else { 2 }, from), span)?; }
                U32
            }
            "determinant" | "transpose" => match args[0].matrix() {
                Some((c, r, s)) if name == "transpose" => mat(r, c, s),
                Some((c, r, s)) if c == r => val(s, 1),
                None if args[0] == Ty::Unknown => Ty::Unknown,
                _ => return Err(bad()),
            },
            "modf" | "frexp" => match same(args, Takes::Float, 1..=4)? {
                Some((s, n)) => {
                    let second = match s {
                        _ if name == "modf" => ("whole", s),
                        Sc::Is(_) => ("exp", Sc::Is(IrScalar::I32)),
                        _ => ("exp", Sc::AInt),
                    };
                    Ty::Result([("fract", Box::new(val(s, n))), (second.0, Box::new(val(second.1, n)))])
                }
                None => Ty::Unknown,
            },
            "ldexp" => {
                let shared = same(&args[..1], Takes::Float, 1..=4)?;
                let exponent = same(&args[1..], Takes::Signed, 1..=4)?;
                if exponent.is_some_and(|(s, n)| !matches!(s, Sc::AInt | Sc::Is(IrScalar::I32)) || shared.is_some_and(|(_, m)| m != n)) {
                    return Err(bad());
                }
                whole(shared)
            }
            "select" => {
                let shared = same(&args[..2], Takes::Any, 1..=4)?;
                let by = same(&args[2..], Takes::Bool, 1..=4)?;
                if shared.zip(by).is_some_and(|((_, n), (_, m))| m != 1 && m != n) { return Err(bad()); }
                whole(shared)
            }
            "mix" | "refract" if name == "refract" || args[2].lanes().is_some_and(|(_, n)| n == 1) => {
                let shared = same(&args[..2], Takes::Float, if name == "mix" { 1 } else { 2 }..=4)?;
                match shared.zip(same(&args[2..], Takes::Float, 1..=1)?) {
                    Some(((a, n), (b, _))) => val(unify(a, b).ok_or_else(bad)?, n),
                    None => Ty::Unknown,
                }
            }
            "extractBits" | "insertBits" => {
                let (values, range) = args.split_at(args.len() - 2);
                for a in range { self.expect(a, &WgslType::Scalar(IrScalar::U32), span)?; }
                whole(same(values, Takes::Int, 1..=4)?)
            }
            "abs" | "clamp" | "max" | "min" => whole(same(args, Takes::Number, 1..=4)?),
            "sign" => whole(same(args, Takes::Signed, 1..=4)?),
            "cross" => whole(same(args, Takes::Float, 3..=3)?),
            "normalize" | "reflect" | "faceForward" => whole(same(args, Takes::Float, 2..=4)?),
            "mix" | "pow" | "atan2" | "step" | "smoothstep" | "fma" | "acos" | "acosh" | "asin" | "asinh" | "atan" | "atanh"
            | "ceil" | "cos" | "cosh" | "degrees" | "exp" | "exp2" | "floor" | "fract" | "inverseSqrt" | "log" | "log2"
            | "radians" | "round" | "saturate" | "sin" | "sinh" | "sqrt" | "tan" | "tanh" | "trunc" => {
                whole(same(args, Takes::Float, 1..=4)?)
            }
            "quantizeToF16" | "dpdx" | "dpdy" | "dpdxCoarse" | "dpdyCoarse" | "dpdxFine" | "dpdyFine" | "fwidth"
            | "fwidthCoarse" | "fwidthFine" => whole(same(args, Takes::F32, 1..=4)?),
            "countOneBits" | "countLeadingZeros" | "countTrailingZeros" | "firstLeadingBit" | "firstTrailingBit"
            | "reverseBits" => whole(same(args, Takes::Int, 1..=4)?),
            _ => Ty::Unknown,
        })
    }

    /// A texture builtin's arguments, matched against what its texture takes, and its result.
    fn texture_builtin(&self, name: &str, args: &[Ty], exprs: &[WgslExpr], span: Span) -> Result<Ty, GpuError> {
        use GpuTextureViewDimension::{Cube, CubeArray, D1, D2Array, D3};
        if name == "textureBarrier" {
            return if args.is_empty() { Ok(Ty::Void) } else { fail(span, "textureBarrier takes no arguments") };
        }
        let vec = |n, s| if n == 1 { WgslType::Scalar(s) } else { WgslType::Vec(n, s) };
        // The component of a gather from colour comes before its texture.
        let component = usize::from(name == "textureGather" && !matches!(args.first(), Some(Ty::Val(WgslType::Texture { .. }))));
        let no_texture = || fail(span, format!("'{name}' needs a texture"));
        let Some(texture) = args.get(component) else { return no_texture() };
        let (dim, kind, texel, depth, access) = match texture {
            Ty::Unknown => return Ok(Ty::Unknown),
            Ty::Val(WgslType::Texture { dim, sample_type, kind, .. }) => (*dim, Some(*kind), match sample_type {
                GpuTextureSampleType::Uint => IrScalar::U32,
                GpuTextureSampleType::Sint => IrScalar::I32,
                _ => IrScalar::F32,
            }, *sample_type == GpuTextureSampleType::Depth, None),
            Ty::Val(WgslType::StorageTexture { dim, format, access }) => {
                (*dim, None, crate::wgsl_link::ir_storage_format(*format).scalar(), false, Some(*access))
            }
            _ => return no_texture(),
        };
        let sampled = kind == Some(SampledTextureKind::Sampled);
        let multisampled = kind == Some(SampledTextureKind::Multisampled);
        let external = kind == Some(SampledTextureKind::External);
        let array = matches!(dim, D2Array | CubeArray);
        let cube = matches!(dim, Cube | CubeArray);
        let flat = !matches!(dim, D1 | D3);
        let texels = match dim { D1 => 1, D3 => 3, _ => 2 };
        let float = kind.is_some() && texel == IrScalar::F32;
        let sample_op = name.strip_prefix("textureSample");
        let takes = match name {
            "textureDimensions" => true,
            "textureNumLayers" => array,
            "textureNumLevels" => sampled,
            "textureNumSamples" => multisampled,
            "textureLoad" => !cube && access != Some(WgslAccess::Write),
            "textureStore" => matches!(access, Some(WgslAccess::Write | WgslAccess::ReadWrite)),
            "textureGather" => sampled && flat && (component == 0) == depth,
            "textureGatherCompare" => sampled && depth && flat,
            _ => match sample_op {
                Some("BaseClampToEdge") => external || sampled && dim == GpuTextureViewDimension::D2 && float && !depth,
                Some("" | "Level") => sampled && float,
                Some("Bias" | "Grad") => sampled && float && !depth && dim != D1,
                Some("Compare" | "CompareLevel") => sampled && depth,
                _ => return Ok(Ty::Unknown),
            },
        };
        if !takes {
            return fail(span, format!("'{name}' does not take {texture:?}"));
        }
        let mut rest = args.iter().zip(exprs).skip(component + 1);
        let mut take = |what: &str, types: &[WgslType]| match rest.next() {
            None => fail(span, format!("'{name}' needs a {what}")),
            Some((from, e)) if types.iter().any(|to| from.assignable_to(to)) => Ok(e),
            Some((from, e)) => fail(e.span, format!("the {what} of '{name}' cannot be {from:?}")),
        };
        // An argument whose value the shader fixes.
        let constant = |what: &str, e: &WgslExpr, range: std::ops::RangeInclusive<i64>| {
            if let Some(n) = self.runtime_name(e) {
                return fail(e.span, format!("the {what} of '{name}' depends on '{n}'"));
            }
            let within = |v: &CVal| match v {
                CVal::AInt(n) => range.contains(n),
                CVal::I32(n) => range.contains(&i64::from(*n)),
                CVal::U32(n) => range.contains(&i64::from(*n)),
                _ => true,
            };
            let ok = match ConstEval::new(self).eval(e) {
                Ok(CVal::Vec(lanes)) => lanes.iter().all(within),
                Ok(v) => within(&v),
                Err(Fault::Error(msg)) => return fail(e.span, msg),
                Err(Fault::NotConst) => true,
            };
            if ok { Ok(()) } else { fail(e.span, format!("the {what} of '{name}' is out of range")) }
        };
        const INDEX: [WgslType; 2] = [WgslType::Scalar(IrScalar::I32), WgslType::Scalar(IrScalar::U32)];
        const F32: WgslType = WgslType::Scalar(IrScalar::F32);
        if component == 1 {
            if !INDEX.iter().any(|to| args[0].assignable_to(to)) {
                return fail(span, "the component of a gather must be an integer");
            }
            constant("component", &exprs[0], 0..=3)?;
        }
        let result = match name {
            "textureDimensions" => {
                if args.len() > 1 && sampled { take("level", &INDEX)?; }
                vec(texels, IrScalar::U32)
            }
            "textureNumLayers" | "textureNumLevels" | "textureNumSamples" => vec(1, IrScalar::U32),
            "textureLoad" | "textureStore" => {
                take("coordinates", &[vec(texels, IrScalar::I32), vec(texels, IrScalar::U32)])?;
                if array { take("array index", &INDEX)?; }
                if sampled { take("level", &INDEX)?; }
                if multisampled { take("sample index", &INDEX)?; }
                if name == "textureStore" {
                    take("value", &[vec(4, texel)])?;
                    if args.len() > 3 + usize::from(array) {
                        return fail(span, "'textureStore' has too many arguments");
                    }
                    return Ok(Ty::Void);
                }
                if depth { F32 } else { vec(4, texel) }
            }
            _ => {
                let compares = name.contains("Compare");
                let coords = vec(if dim == D1 { 1 } else if cube || dim == D3 { 3 } else { 2 }, IrScalar::F32);
                take("sampler", &[WgslType::Sampler(compares)])?;
                take("coordinates", &[coords.clone()])?;
                if array { take("array index", &INDEX)?; }
                match sample_op {
                    Some("Bias") => { take("bias", &[F32])?; }
                    Some("Level") if depth => { take("level", &INDEX)?; }
                    Some("Level") => { take("level", &[F32])?; }
                    Some("Grad") => for _ in 0..2 { take("gradient", &[coords.clone()])?; },
                    _ if compares => { take("reference", &[F32])?; }
                    _ => {}
                }
                let fixed = component + 3 + usize::from(array) + usize::from(compares)
                    + match sample_op { Some("Bias" | "Level") => 1, Some("Grad") => 2, _ => 0 };
                if args.len() > fixed && !cube && dim != D1 && sample_op != Some("BaseClampToEdge") {
                    let offset = take("offset", &[vec(texels, IrScalar::I32)])?;
                    constant("offset", offset, -8..=7)?;
                }
                match sample_op {
                    None => vec(4, texel),
                    Some(_) if depth => F32,
                    Some(_) => vec(4, IrScalar::F32),
                }
            }
        };
        if rest.next().is_some() {
            return fail(span, format!("'{name}' has too many arguments"));
        }
        Ok(Ty::Val(result))
    }
}

pub(crate) const NEXT: u8 = 1;
pub(crate) const BREAK: u8 = 2;
pub(crate) const CONTINUE: u8 = 4;
pub(crate) const RETURN: u8 = 8;

/// How control can leave `body` (WGSL's behavior analysis), or what is wrong with it.
fn behavior(body: &[WgslStmt]) -> Result<u8, &'static str> {
    const ENDLESS: &str = "a loop never ends";
    let mut exits = NEXT;
    for s in body {
        let of = match s {
            WgslStmt::Break => BREAK,
            WgslStmt::Continue => CONTINUE,
            WgslStmt::Return(_) => RETURN,
            WgslStmt::Block(b) => behavior(b)?,
            WgslStmt::If { then_body, else_body, .. } => behavior(then_body)? | behavior(else_body)?,
            WgslStmt::Switch { cases, .. } => {
                let of = cases.iter().try_fold(0, |of, c| behavior(&c.body).map(|b| of | b))?;
                if of & BREAK != 0 { of & !BREAK | NEXT } else { of }
            }
            WgslStmt::While { body, .. } => behavior(body)? & RETURN | NEXT,
            WgslStmt::For { cond, body, .. } => {
                let of = behavior(body)?;
                let ends = cond.is_some() || of & BREAK != 0;
                of & RETURN | if ends { NEXT } else if of & RETURN != 0 { 0 } else { return Err(ENDLESS) }
            }
            WgslStmt::Loop { body, continuing, break_if } => {
                if behavior(continuing)? & !NEXT != 0 {
                    return Err("a continuing block is left early");
                }
                let of = behavior(body)?;
                let ends = break_if.is_some() || of & BREAK != 0;
                of & RETURN | if ends { NEXT } else if of & RETURN != 0 { 0 } else { return Err(ENDLESS) }
            }
            _ => NEXT,
        };
        // What follows an exit is checked and never runs.
        if exits & NEXT != 0 {
            exits = exits & !NEXT | of;
        }
    }
    Ok(exits)
}

fn matrix_binary(op: WgslBinOp, a: &Ty, b: &Ty) -> Option<Ty> {
    match (a.matrix(), b.matrix()) {
        (Some((ca, ra, sa)), Some((cb, rb, sb))) => {
            let s = unify(sa, sb)?;
            match op {
                WgslBinOp::Add | WgslBinOp::Sub if (ca, ra) == (cb, rb) => Some(mat(ca, ra, s)),
                WgslBinOp::Mul if ca == rb => Some(mat(cb, ra, s)),
                _ => None,
            }
        }
        (Some((c, r, s)), None) | (None, Some((c, r, s))) if op == WgslBinOp::Mul => {
            let on_left = a.matrix().is_some();
            let (other, n) = if on_left { b.lanes() } else { a.lanes() }?;
            // The vector beside a matrix, and the vector they make.
            let (takes, makes) = if on_left { (c, r) } else { (r, c) };
            let s = unify(s, other)?;
            match n {
                1 => Some(mat(c, r, s)),
                _ if n == takes => Some(val(s, makes)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether the scalar, vector or matrix type `ty` has a constructor taking `args`.
fn constructs(ty: &Ty, args: &[Ty]) -> bool {
    if args.contains(&Ty::Unknown) { return true; }
    let sum = |s: Sc| -> Option<Vec<u8>> {
        args.iter().map(|a| a.lanes().filter(|&(from, _)| unify(from, s) == Some(s)).map(|(_, n)| n)).collect()
    };
    if let Some((columns, rows, s)) = ty.matrix() {
        if let [m] = args { return m.matrix().is_some_and(|(c, r, _)| (c, r) == (columns, rows)); }
        return sum(s).is_some_and(|lanes| {
            let (each, count) = if lanes[0] == 1 { (1, columns * rows) } else { (rows, columns) };
            lanes.len() == usize::from(count) && lanes.iter().all(|&n| n == each)
        });
    }
    let Some((s, n)) = ty.lanes() else { return true };
    // A conversion keeps the number of lanes.
    matches!(args, [a] if a.lanes().is_some_and(|(_, from)| from == n))
        || sum(s).is_some_and(|lanes| lanes == [1] || n > 1 && lanes.iter().map(|&n| u32::from(n)).sum::<u32>() == u32::from(n))
}

/// The type of a folded module constant.
fn const_ty(v: &CVal) -> Ty {
    if let CVal::Struct(i, _) = v { return Ty::Val(WgslType::Struct(*i)); }
    if let CVal::Result(members) = v {
        let [a, b] = members.as_slice() else { return Ty::Unknown };
        return Ty::Result([a, b].map(|(name, v)| (*name, Box::new(const_ty(v)))));
    }
    let scalar = |k: Sk| match k {
        Sk::Bool => Sc::Is(IrScalar::Bool),
        Sk::AInt => Sc::AInt,
        Sk::AFloat => Sc::AFloat,
        Sk::I32 => Sc::Is(IrScalar::I32),
        Sk::U32 => Sc::Is(IrScalar::U32),
        Sk::F32 => Sc::Is(IrScalar::F32),
        Sk::F16 => Sc::Is(IrScalar::F16),
    };
    let Some(kind) = v.kind().map(scalar) else { return Ty::Unknown };
    match v {
        CVal::Vec(c) => val(kind, c.len() as u8),
        CVal::Mat(c) => match c.first() {
            Some(CVal::Vec(r)) => mat(c.len() as u8, r.len() as u8, kind),
            _ => Ty::Unknown,
        },
        CVal::Array(c) => match c.first().map(const_ty) {
            Some(Ty::Val(t)) => Ty::Val(WgslType::Array(Box::new(t), Some(c.len() as u32))),
            Some(Ty::Abstract { float, lanes, len: None }) => Ty::Abstract { float, lanes, len: Some(c.len() as u32) },
            _ => Ty::Unknown,
        },
        _ => val(kind, 1),
    }
}

/// `vec3(..)`, `mat2x2(..)` and `array(..)`, which take their element type from their arguments:
/// their type, or none when there is no such constructor.
fn inferred_ctor(name: &str, args: &[Ty]) -> Option<Option<Ty>> {
    let vector = vector_width(name.as_bytes());
    let matrix = matrix_shape(name.as_bytes());
    if vector.is_none() && matrix.is_none() && name != "array" { return None; }
    if let (true, Some(n)) = (args.is_empty(), vector) { return Some(Some(val(Sc::AInt, n))); }
    if args.is_empty() || args.contains(&Ty::Unknown) { return Some(Some(Ty::Unknown)); }
    let mut kinds = args.iter().filter_map(|a| a.lanes().map(|(s, _)| s).or_else(|| a.matrix().map(|(_, _, s)| s)));
    let elem = kinds.next().and_then(|first| kinds.try_fold(first, unify));
    let ty = match (vector, matrix) {
        (Some(n), _) => elem.map(|s| val(s, n)),
        (_, Some((c, r))) => elem.and_then(|s| Takes::Float.converts(s)).map(|s| mat(c, r, s)),
        _ => return Some(Some(match &args[0] {
            Ty::Val(t) if args.iter().all(|a| a.assignable_to(t)) => Ty::Val(WgslType::Array(Box::new(t.clone()), Some(args.len() as u32))),
            &Ty::Abstract { lanes, len: None, .. } if args.iter().all(|a| matches!(a, Ty::Abstract { lanes: n, len: None, .. } if *n == lanes)) => {
                Ty::Abstract { float: elem == Some(Sc::AFloat), lanes, len: Some(args.len() as u32) }
            }
            _ => Ty::Unknown,
        })),
    };
    Some(ty.filter(|t| constructs(t, args)))
}
