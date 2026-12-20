#![forbid(unsafe_code)]

//! Declaration rules of the GLSL ES semantic validator: global variables,
//! function prototypes, definitions, and overloads.

use std::collections::HashMap;

use makepad_web_types::GpuError;

use crate::glsl_ast::*;
use crate::glsl_check::GlslType;
use crate::glsl_check_sema::{FnSig, SemaCtx, VarInfo};
use crate::glsl_raster::CLIP_DISTANCE;

/// Functions built into GLSL ES 3.00, which user code can neither redeclare nor overload.
const ES3_BUILTIN_FNS: &[&str] = &[
    "radians", "degrees", "sin", "cos", "tan", "asin", "acos", "atan", "sinh", "cosh", "tanh",
    "asinh", "acosh", "atanh", "pow", "exp", "log", "exp2", "log2", "sqrt", "inversesqrt", "abs",
    "sign", "floor", "trunc", "round", "roundEven", "ceil", "fract", "mod", "modf", "min", "max",
    "clamp", "mix", "step", "smoothstep", "isnan", "isinf", "floatBitsToInt", "floatBitsToUint",
    "intBitsToFloat", "uintBitsToFloat", "packSnorm2x16", "unpackSnorm2x16", "packUnorm2x16",
    "unpackUnorm2x16", "packHalf2x16", "unpackHalf2x16", "length", "distance", "dot", "cross",
    "normalize", "faceforward", "reflect", "refract", "matrixCompMult", "outerProduct",
    "transpose", "determinant", "inverse", "lessThan", "lessThanEqual", "greaterThan",
    "greaterThanEqual", "equal", "notEqual", "any", "all", "not", "textureSize", "texture",
    "textureProj", "textureLod", "textureOffset", "texelFetch", "texelFetchOffset",
    "textureProjOffset", "textureLodOffset", "textureProjLod", "textureProjLodOffset",
    "textureGrad", "textureGradOffset", "textureProjGrad", "textureProjGradOffset", "dFdx", "dFdy",
    "fwidth",
];

fn float_based(ty: &GlslType) -> bool {
    match ty {
        GlslType::Float | GlslType::Vec(_) | GlslType::Mat(..) => true,
        GlslType::Array(elem, _) => float_based(elem),
        _ => false,
    }
}

impl SemaCtx {
    pub(super) fn check_global_var(&mut self, v: &GlslVarDecl) -> Result<(), GpuError> {
        let q = v.qualifiers;
        if q.depth.is_some() {
            let depth_decl = GlslQualifiers {
                storage: GlslStorage::Out, depth: q.depth, has_precision: q.has_precision, prec: q.prec,
                ..Default::default()
            };
            if !self.es3() || !self.frag() || !self.exts.contains("GL_EXT_conservative_depth")
                || v.name != "gl_FragDepth" || q != depth_decl || v.init.is_some()
                || self.check_type_spec(&v.ty, v.span)? != GlslType::Float
                || self.decl_storage.insert(v.name.clone(), q.storage).is_some()
            {
                return Err(self.err(v.span, "invalid gl_FragDepth redeclaration"));
            }
            return Ok(());
        }
        if v.name == CLIP_DISTANCE && self.scopes[0].contains_key(CLIP_DISTANCE) {
            let storage = if self.vert() { GlslStorage::Out } else { GlslStorage::In };
            let plain = GlslQualifiers { storage, has_precision: q.has_precision, prec: q.prec, ..Default::default() };
            let ty = self.check_type_spec(&v.ty, v.span)?;
            let sized = matches!(&ty, GlslType::Array(elem, n) if **elem == GlslType::Float && (1..=makepad_web_types::WEBGL_MAX_CLIP_DISTANCES).contains(n));
            if q != plain || !sized || v.init.is_some() || self.decl_storage.insert(v.name.clone(), storage).is_some() {
                return Err(self.err(v.span, "invalid gl_ClipDistance redeclaration"));
            }
            let writable = self.vert();
            self.scopes[0].insert(v.name.clone(), VarInfo { ty, writable, is_const: false });
            return Ok(());
        }
        self.check_ident_name(&v.name, v.span)?;
        if self.scopes[0].contains_key(&v.name) || self.funcs.contains_key(&v.name) {
            return Err(self.err(v.span, format!("redeclaration of '{}'", v.name)));
        }
        if q.layout_unknown {
            return Err(self.err(v.span, "unsupported layout qualifier"));
        }
        if !self.es3() {
            if matches!(q.storage, GlslStorage::In | GlslStorage::Out) {
                return Err(self.err(v.span, "global 'in'/'out' requires #version 300 es"));
            }
            if q.interp == GlslInterpQual::Flat || q.is_centroid || q.location.is_some() || q.binding.is_some() || q.std140 {
                return Err(self.err(v.span, "ES 3.00 qualifier requires #version 300 es"));
            }
            if q.storage == GlslStorage::Attribute && !self.vert() {
                return Err(self.err(v.span, "'attribute' is only allowed in a vertex shader"));
            }
        } else if matches!(q.storage, GlslStorage::Attribute | GlslStorage::Varying) {
            return Err(self.err(v.span, "'attribute'/'varying' is forbidden in #version 300 es"));
        }
        if q.is_invariant && (matches!(q.storage, GlslStorage::Uniform | GlslStorage::Attribute) || (self.es3() && (self.frag() || q.storage == GlslStorage::In))) {
            return Err(self.err(v.span, "'invariant' cannot qualify input or uniform variables"));
        }
        if q.is_invariant && q.storage == GlslStorage::None {
            return Err(self.err(v.span, "'invariant' only qualifies shader outputs"));
        }
        let ty = self.check_decl_type(&v.ty, v.span)?;
        if q.interp == GlslInterpQual::NoPerspective
            && (!self.es3() || !self.exts.contains("GL_NV_shader_noperspective_interpolation")
                || q.storage != if self.vert() { GlslStorage::Out } else { GlslStorage::In }
                || ty.is_int_or_uint())
        {
            return Err(self.err(v.span, "invalid noperspective varying"));
        }
        if q.is_sample
            && (!self.exts.contains("GL_OES_shader_multisample_interpolation")
                || q.storage != if self.vert() { GlslStorage::Out } else { GlslStorage::In })
        {
            return Err(self.err(v.span, "invalid sample varying"));
        }
        match q.storage {
            GlslStorage::Attribute if !matches!(ty, GlslType::Float | GlslType::Vec(_) | GlslType::Mat(..)) => {
                return Err(self.err(v.span, "attributes must be float, vector, or matrix typed"));
            }
            GlslStorage::Varying if !float_based(&ty) => {
                return Err(self.err(v.span, "varyings must be float, vector, or matrix typed, or arrays of these"));
            }
            _ => {}
        }
        if let Some(init) = &v.init {
            if matches!(q.storage, GlslStorage::Uniform | GlslStorage::Attribute | GlslStorage::Varying)
                || (self.vert() && q.storage == GlslStorage::In)
                || (self.frag() && q.storage == GlslStorage::In)
            {
                return Err(self.err(v.span, "interface/uniform variable cannot have an initializer"));
            }
            if let Some(reason) = crate::glsl_check_reflect::disallowed_global_init(
                init, &self.non_const_init_vars, &|f| self.funcs.contains_key(f),
            ) {
                return Err(self.err(init.span, reason));
            }
            self.check_initializer(v, &ty, init)?;
        } else if q.is_const {
            return Err(self.err(v.span, "const variable needs an initializer"));
        }
        if matches!(q.storage, GlslStorage::Attribute | GlslStorage::Varying | GlslStorage::In | GlslStorage::Out) {
            self.non_const_init_vars.insert(v.name.clone());
        }
        self.decl_storage.insert(v.name.clone(), q.storage);
        let writable = !q.is_const && matches!(q.storage, GlslStorage::None | GlslStorage::Out | GlslStorage::Varying)
            && !(self.frag() && q.storage == GlslStorage::Varying);
        self.scopes[0].insert(v.name.clone(), VarInfo { ty, writable, is_const: q.is_const });
        Ok(())
    }

    pub(super) fn check_function(&mut self, f: &GlslFunction) -> Result<(), GpuError> {
        self.check_ident_name(&f.name, f.span)?;
        if self.scopes[0].contains_key(&f.name) {
            return Err(self.err(f.span, format!("'{}' is already declared as a variable", f.name)));
        }
        let ret = self.check_decl_type(&f.ret, f.span)?;
        let mut params = Vec::with_capacity(f.params.len());
        for p in &f.params {
            if !p.name.is_empty() { self.check_ident_name(&p.name, p.span)?; }
            let pty = self.check_decl_type(&p.ty, p.span)?;
            if pty == GlslType::Void {
                return Err(self.err(p.span, "parameter cannot be void"));
            }
            if p.is_const && p.dir != GlslParamDir::In {
                return Err(self.err(p.span, "'const' cannot qualify an out or inout parameter"));
            }
            if pty.is_sampler() && p.dir != GlslParamDir::In {
                return Err(self.err(p.span, "sampler parameters cannot be out or inout"));
            }
            params.push((p.dir, pty));
        }
        if f.name == "main" && (ret != GlslType::Void || !params.is_empty()) {
            return Err(self.err(f.span, "main must be declared as 'void main()'"));
        }
        let param_tys: Vec<GlslType> = params.iter().map(|p| p.1.clone()).collect();
        let shadows_builtin = if self.es3() {
            ES3_BUILTIN_FNS.contains(&f.name.as_str())
                || (self.interpolates_at() && crate::glsl_raster::is_interpolate_at(&f.name))
        } else {
            self.check_builtin_call(&f.name, &param_tys, f.span).is_ok()
        };
        if shadows_builtin {
            return Err(self.err(f.span, format!("built-in function '{}' cannot be redeclared", f.name)));
        }
        let sig = FnSig {
            params: params.clone(),
            const_params: f.params.iter().map(|p| p.is_const).collect(),
            ret: ret.clone(),
            has_prototype: f.body.is_none(),
            defined: f.body.is_some(),
        };
        let es3 = self.es3();
        let overloads = self.funcs.entry(f.name.clone()).or_default();
        let problem = match overloads.iter_mut().find(|o| o.params.iter().map(|x| &x.1).eq(param_tys.iter())) {
            None => {
                overloads.push(sig);
                None
            }
            Some(old) if old.ret != sig.ret || old.params != sig.params || old.const_params != sig.const_params => {
                Some("does not match its earlier declaration")
            }
            Some(old) if sig.defined && old.defined => Some("is defined twice"),
            Some(old) if sig.has_prototype && old.has_prototype && !es3 => Some("is declared twice"),
            Some(old) => {
                old.defined |= sig.defined;
                old.has_prototype |= sig.has_prototype;
                None
            }
        };
        if let Some(problem) = problem {
            return Err(self.err(f.span, format!("function '{}' {problem}", f.name)));
        }
        let Some(body) = &f.body else { return Ok(()); };
        let prev_ret = std::mem::replace(&mut self.cur_ret, if ret == GlslType::Void { None } else { Some(ret) });
        let mut scope = HashMap::new();
        for (p, (_, pty)) in f.params.iter().zip(params) {
            if p.name.is_empty() {
                continue;
            }
            if scope.insert(p.name.clone(), VarInfo { ty: pty, writable: !p.is_const, is_const: false }).is_some() {
                return Err(self.err(p.span, format!("duplicate parameter '{}'", p.name)));
            }
        }
        let res = self.in_scope(|c| {
            c.scopes.last_mut().unwrap().extend(scope);
            c.check_stmts(body)
        });
        self.cur_ret = prev_ret;
        res
    }
}
