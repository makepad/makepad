#![forbid(unsafe_code)]

//! GLSL ES 1.00 / 3.00 constructor and builtin function type checking.

use makepad_web_types::GpuError;

use crate::glsl_check::{GlslSamplerKind, GlslType};
use crate::glsl_check_sema::{ExprVal, SemaCtx, VarInfo};
use crate::glsl_lex::Span;
use crate::glsl_raster::CLIP_DISTANCE;

/// Returns the argument index of the constant `offset` parameter for ESSL 3.00
/// texture*Offset / texelFetchOffset built-ins.
pub(super) fn texture_offset_arg_index(name: &str, argc: usize) -> Option<usize> {
    match name {
        "textureOffset" | "textureProjOffset" if matches!(argc, 3 | 4) => Some(2),
        "textureLodOffset" | "textureProjLodOffset" | "texelFetchOffset" if argc == 4 => Some(3),
        "textureGradOffset" | "textureProjGradOffset" if argc == 5 => Some(4),
        _ => None,
    }
}

impl SemaCtx {
    pub(super) fn install_builtins(&mut self) {
        let dr_idx = self.structs.len();
        self.structs.push(vec![
            ("near".into(), GlslType::Float),
            ("far".into(), GlslType::Float),
            ("diff".into(), GlslType::Float),
        ]);
        self.struct_map.insert("gl_DepthRangeParameters".into(), dr_idx);
        self.insert_ro("gl_DepthRange", GlslType::Struct(dr_idx));
        for c in crate::glsl_keywords::BUILTIN_INT_CONSTS {
            let c = *c;
            if crate::glsl_keywords::const_extension(c).is_some_and(|ext| !self.exts.contains(ext)) { continue; }
            let draw_buffers = self.exts.contains("GL_EXT_draw_buffers");
            if let Some(value) = crate::glsl_keywords::builtin_int_const(c, self.es3(), draw_buffers) {
                self.scopes[0].insert(c.into(), VarInfo { ty: GlslType::Int, writable: false, is_const: true });
                self.consts.insert(c.into(), value);
            }
        }
        if self.exts.contains("GL_ANGLE_clip_cull_distance") {
            let ty = GlslType::Array(Box::new(GlslType::Float), makepad_web_types::WEBGL_MAX_CLIP_DISTANCES);
            let writable = self.vert();
            self.scopes[0].insert(CLIP_DISTANCE.into(), VarInfo { ty, writable, is_const: false });
            self.non_const_init_vars.insert(CLIP_DISTANCE.into());
        }
        if self.vert() {
            self.insert_rw("gl_Position", GlslType::Vec(4));
            self.insert_rw("gl_PointSize", GlslType::Float);
            self.non_const_init_vars.extend(["gl_Position".into(), "gl_PointSize".into()]);
            if self.exts.contains("GL_ANGLE_multi_draw") {
                self.insert_ro("gl_DrawID", GlslType::Int);
                self.non_const_init_vars.insert("gl_DrawID".into());
            }
            if self.es3() {
                self.insert_ro("gl_VertexID", GlslType::Int);
                self.insert_ro("gl_InstanceID", GlslType::Int);
                self.non_const_init_vars.extend(["gl_VertexID".into(), "gl_InstanceID".into()]);
            }
        } else {
            self.insert_ro("gl_FragCoord", GlslType::Vec(4));
            self.insert_ro("gl_FrontFacing", GlslType::Bool);
            self.insert_ro("gl_PointCoord", GlslType::Vec(2));
            self.non_const_init_vars.extend(["gl_FragCoord".into(), "gl_FrontFacing".into(), "gl_PointCoord".into()]);
            if self.exts.contains("GL_OES_sample_variables") {
                let word = || GlslType::Array(Box::new(GlslType::Int), 1);
                self.insert_ro("gl_SampleID", GlslType::Int);
                self.insert_ro("gl_SamplePosition", GlslType::Vec(2));
                self.insert_ro("gl_SampleMaskIn", word());
                self.insert_rw("gl_SampleMask", word());
                self.insert_ro("gl_NumSamples", GlslType::Int);
                self.non_const_init_vars.extend(["gl_SampleID", "gl_SamplePosition", "gl_SampleMaskIn", "gl_SampleMask", "gl_NumSamples"].map(String::from));
            }
            if !self.es3() {
                self.insert_rw("gl_FragColor", GlslType::Vec(4));
                self.insert_rw("gl_FragData", GlslType::Array(Box::new(GlslType::Vec(4)), crate::glsl_keywords::MAX_DRAW_BUFFERS));
                self.non_const_init_vars.extend(["gl_FragColor".into(), "gl_FragData".into()]);
                if self.exts.contains("GL_EXT_frag_depth") {
                    self.insert_rw("gl_FragDepthEXT", GlslType::Float);
                    self.non_const_init_vars.insert("gl_FragDepthEXT".into());
                }
            } else {
                self.insert_rw("gl_FragDepth", GlslType::Float);
                self.non_const_init_vars.insert("gl_FragDepth".into());
            }
        }
    }

    pub(super) fn comp_count(ty: &GlslType) -> Option<usize> {
        Some(match ty {
            GlslType::Bool | GlslType::Int | GlslType::Uint | GlslType::Float => 1,
            GlslType::Vec(n) | GlslType::IVec(n) | GlslType::UVec(n) | GlslType::BVec(n) => *n as usize,
            GlslType::Mat(c, r) => (*c as usize) * (*r as usize),
            _ => return None,
        })
    }

    pub(super) fn check_ctor(&self, target: GlslType, args: &[GlslType], span: Span) -> Result<ExprVal, GpuError> {
        if args.is_empty() { return Err(self.err(span, "constructor requires at least one argument")); }
        for a in args {
            if Self::comp_count(a).is_none() {
                return Err(self.err(span, "arrays, structs, and samplers cannot be passed to scalar/vector/matrix constructors"));
            }
        }
        match &target {
            GlslType::Bool | GlslType::Int | GlslType::Uint | GlslType::Float => {
                if args.len() != 1 { return Err(self.err(span, "scalar constructor expects 1 argument")); }
            }
            GlslType::Vec(n) | GlslType::IVec(n) | GlslType::UVec(n) | GlslType::BVec(n) => {
                let need = *n as usize;
                if args.len() == 1 && Self::comp_count(&args[0]) == Some(1) {
                    return Ok(ExprVal { ty: Some(target), writable: false });
                }
                let mut sum = 0usize;
                for (i, a) in args.iter().enumerate() {
                    if i + 1 == args.len() && sum >= need {
                        return Err(self.err(span, "too many arguments in vector constructor"));
                    }
                    sum += Self::comp_count(a).unwrap();
                }
                if sum < need { return Err(self.err(span, "too few components in vector constructor")); }
            }
            GlslType::Mat(c, r) => {
                let need = (*c as usize) * (*r as usize);
                if args.len() == 1
                    && matches!(args[0], GlslType::Float | GlslType::Int | GlslType::Uint | GlslType::Bool | GlslType::Mat(..))
                {
                    return Ok(ExprVal { ty: Some(target), writable: false });
                }
                let mut sum = 0usize;
                for (i, a) in args.iter().enumerate() {
                    if matches!(a, GlslType::Mat(..)) {
                        return Err(self.err(span, "matrix argument cannot be combined with other arguments"));
                    }
                    if i + 1 == args.len() && sum >= need {
                        return Err(self.err(span, "too many arguments in matrix constructor"));
                    }
                    sum += Self::comp_count(a).unwrap();
                }
                if sum < need { return Err(self.err(span, "too few components in matrix constructor")); }
            }
            _ => return Err(self.err(span, "invalid constructor type")),
        }
        Ok(ExprVal { ty: Some(target), writable: false })
    }

    fn is_fgen(t: &GlslType) -> bool { matches!(t, GlslType::Float | GlslType::Vec(_)) }
    fn is_igen(t: &GlslType) -> bool { matches!(t, GlslType::Int | GlslType::IVec(_)) }
    fn is_ugen(t: &GlslType) -> bool { matches!(t, GlslType::Uint | GlslType::UVec(_)) }
    fn is_vec_or_scalar(t: &GlslType) -> bool {
        matches!(t, GlslType::Float | GlslType::Vec(_) | GlslType::Int | GlslType::IVec(_) | GlslType::Uint | GlslType::UVec(_))
    }
    fn base_scalar(t: &GlslType) -> Option<GlslType> {
        Some(match t {
            GlslType::Float | GlslType::Vec(_) => GlslType::Float,
            GlslType::Int | GlslType::IVec(_) => GlslType::Int,
            GlslType::Uint | GlslType::UVec(_) => GlslType::Uint,
            GlslType::Bool | GlslType::BVec(_) => GlslType::Bool,
            _ => return None,
        })
    }
    fn bool_of(t: &GlslType) -> Option<GlslType> {
        Some(match t {
            GlslType::Float | GlslType::Int | GlslType::Uint => GlslType::Bool,
            GlslType::Vec(n) | GlslType::IVec(n) | GlslType::UVec(n) => GlslType::BVec(*n),
            _ => return None,
        })
    }

    pub(super) fn check_builtin_call(&self, name: &str, args: &[GlslType], span: Span) -> Result<ExprVal, GpuError> {
        let es3_only = |msg: &str| {
            if !self.es3() { Err(self.err(span, format!("'{msg}' requires #version 300 es"))) } else { Ok(()) }
        };
        let n = args.len();
        let ret = match name {
            "radians" | "degrees" | "sin" | "cos" | "tan" | "asin" | "acos"
            | "exp" | "log" | "exp2" | "log2" | "sqrt" | "inversesqrt"
            | "floor" | "ceil" | "fract" | "normalize" if n == 1 && Self::is_fgen(&args[0]) => args[0].clone(),
            "sinh" | "cosh" | "tanh" | "asinh" | "acosh" | "atanh"
            | "trunc" | "round" | "roundEven" if n == 1 && Self::is_fgen(&args[0]) => {
                es3_only(name)?; args[0].clone()
            }
            "atan" if n == 1 && Self::is_fgen(&args[0]) => args[0].clone(),
            "atan" if n == 2 && Self::is_fgen(&args[0]) && args[0] == args[1] => args[0].clone(),
            "abs" | "sign" if n == 1 && (Self::is_fgen(&args[0]) || (self.es3() && Self::is_igen(&args[0]))) => args[0].clone(),
            "pow" if n == 2 && Self::is_fgen(&args[0]) && args[0] == args[1] => args[0].clone(),
            "mod" if n == 2 && Self::is_fgen(&args[0]) && (args[0] == args[1] || args[1] == GlslType::Float) => args[0].clone(),
            "min" | "max" if n == 2 && Self::is_vec_or_scalar(&args[0])
                && (Self::is_fgen(&args[0]) || self.es3())
                && (args[0] == args[1] || Self::base_scalar(&args[0]).as_ref() == Some(&args[1])) => args[0].clone(),
            "clamp" if n == 3 && Self::is_vec_or_scalar(&args[0])
                && (Self::is_fgen(&args[0]) || self.es3())
                && ((args[1] == args[0] && args[2] == args[0])
                    || (Self::base_scalar(&args[0]).as_ref() == Some(&args[1]) && args[1] == args[2])) => args[0].clone(),
            "mix" if n == 3 && Self::is_fgen(&args[0]) && args[0] == args[1]
                && (args[2] == args[0] || args[2] == GlslType::Float
                    || (self.es3() && Self::bool_of(&args[0]).as_ref() == Some(&args[2]))) => args[0].clone(),
            "step" if n == 2 && Self::is_fgen(&args[1]) && (args[0] == args[1] || args[0] == GlslType::Float) => args[1].clone(),
            "smoothstep" if n == 3 && Self::is_fgen(&args[2]) && args[0] == args[1]
                && (args[0] == args[2] || args[0] == GlslType::Float) => args[2].clone(),
            "modf" if n == 2 && Self::is_fgen(&args[0]) && args[0] == args[1] => {
                es3_only(name)?;
                args[0].clone()
            }
            "isnan" | "isinf" if n == 1 && Self::is_fgen(&args[0]) => {
                es3_only(name)?; Self::bool_of(&args[0]).unwrap()
            }
            "floatBitsToInt" if n == 1 && Self::is_fgen(&args[0]) => {
                es3_only(name)?;
                match args[0] { GlslType::Float => GlslType::Int, GlslType::Vec(k) => GlslType::IVec(k), _ => unreachable!() }
            }
            "floatBitsToUint" if n == 1 && Self::is_fgen(&args[0]) => {
                es3_only(name)?;
                match args[0] { GlslType::Float => GlslType::Uint, GlslType::Vec(k) => GlslType::UVec(k), _ => unreachable!() }
            }
            "intBitsToFloat" if n == 1 && Self::is_igen(&args[0]) => {
                es3_only(name)?;
                match args[0] { GlslType::Int => GlslType::Float, GlslType::IVec(k) => GlslType::Vec(k), _ => unreachable!() }
            }
            "uintBitsToFloat" if n == 1 && Self::is_ugen(&args[0]) => {
                es3_only(name)?;
                match args[0] { GlslType::Uint => GlslType::Float, GlslType::UVec(k) => GlslType::Vec(k), _ => unreachable!() }
            }
            "packSnorm2x16" | "packUnorm2x16" | "packHalf2x16" if n == 1 && args[0] == GlslType::Vec(2) => {
                es3_only(name)?; GlslType::Uint
            }
            "unpackSnorm2x16" | "unpackUnorm2x16" | "unpackHalf2x16" if n == 1 && args[0] == GlslType::Uint => {
                es3_only(name)?; GlslType::Vec(2)
            }
            "length" if n == 1 && Self::is_fgen(&args[0]) => GlslType::Float,
            "distance" | "dot" if n == 2 && Self::is_fgen(&args[0]) && args[0] == args[1] => GlslType::Float,
            "cross" if n == 2 && args[0] == GlslType::Vec(3) && args[1] == GlslType::Vec(3) => GlslType::Vec(3),
            "faceforward" if n == 3 && Self::is_fgen(&args[0]) && args[0] == args[1] && args[0] == args[2] => args[0].clone(),
            "reflect" if n == 2 && Self::is_fgen(&args[0]) && args[0] == args[1] => args[0].clone(),
            "refract" if n == 3 && Self::is_fgen(&args[0]) && args[0] == args[1] && args[2] == GlslType::Float => args[0].clone(),
            "matrixCompMult" if n == 2 && matches!(args[0], GlslType::Mat(..)) && args[0] == args[1] => args[0].clone(),
            "outerProduct" if n == 2 => {
                es3_only(name)?;
                match (&args[0], &args[1]) {
                    (GlslType::Vec(r), GlslType::Vec(c)) => GlslType::Mat(*c, *r),
                    _ => return Err(self.err(span, "outerProduct requires float vectors")),
                }
            }
            "transpose" if n == 1 => {
                es3_only(name)?;
                match args[0] { GlslType::Mat(c, r) => GlslType::Mat(r, c), _ => return Err(self.err(span, "transpose requires matrix")) }
            }
            "determinant" if n == 1 => {
                es3_only(name)?;
                match args[0] { GlslType::Mat(c, r) if c == r => GlslType::Float, _ => return Err(self.err(span, "determinant requires square matrix")) }
            }
            "inverse" if n == 1 => {
                es3_only(name)?;
                match args[0] { GlslType::Mat(c, r) if c == r => GlslType::Mat(c, r), _ => return Err(self.err(span, "inverse requires square matrix")) }
            }
            "lessThan" | "lessThanEqual" | "greaterThan" | "greaterThanEqual"
                if n == 2 && args[0] == args[1] && matches!(args[0], GlslType::Vec(_) | GlslType::IVec(_) | GlslType::UVec(_)) => {
                Self::bool_of(&args[0]).unwrap()
            }
            "equal" | "notEqual"
                if n == 2 && args[0] == args[1] && matches!(args[0], GlslType::Vec(_) | GlslType::IVec(_) | GlslType::UVec(_) | GlslType::BVec(_)) => {
                match args[0] { GlslType::BVec(k) => GlslType::BVec(k), _ => Self::bool_of(&args[0]).unwrap() }
            }
            "any" | "all" if n == 1 && matches!(args[0], GlslType::BVec(_)) => GlslType::Bool,
            "not" if n == 1 && matches!(args[0], GlslType::BVec(_)) => args[0].clone(),
            "dFdx" | "dFdy" | "fwidth" if n == 1 && Self::is_fgen(&args[0]) => {
                if !self.frag() { return Err(self.err(span, format!("'{name}' only allowed in fragment shader"))); }
                if !self.es3() && !self.exts.contains("GL_OES_standard_derivatives") {
                    return Err(self.err(span, format!("'{name}' requires GL_OES_standard_derivatives")));
                }
                args[0].clone()
            }
            "interpolateAtCentroid" | "interpolateAtSample" | "interpolateAtOffset" if self.interpolates_at() => {
                let rest = match name {
                    "interpolateAtSample" => &[GlslType::Int][..],
                    "interpolateAtOffset" => &[GlslType::Vec(2)],
                    _ => &[],
                };
                if n == 0 || !Self::is_fgen(&args[0]) || args[1..] != *rest {
                    return Err(self.err(span, format!("no overload of '{name}' takes these argument types")));
                }
                args[0].clone()
            }
            _ => return self.check_sampler_builtin(name, args, span),
        };
        Ok(ExprVal { ty: Some(ret), writable: false })
    }

    fn check_sampler_builtin(&self, name: &str, args: &[GlslType], span: Span) -> Result<ExprVal, GpuError> {
        let Some(GlslType::Sampler(k)) = args.first() else {
            return Err(self.err(span, format!("unknown function or invalid arguments for '{name}'")));
        };
        let is_lod_fn = matches!(name, "texture2DLod" | "texture2DProjLod" | "textureCubeLod");
        let is_ext_fn = matches!(name, "texture2DLodEXT" | "texture2DProjLodEXT" | "texture2DGradEXT" | "texture2DProjGradEXT" | "textureCubeLodEXT" | "textureCubeGradEXT");
        let is_es3_fn = matches!(name, "texture" | "textureProj" | "textureLod" | "textureOffset" | "textureProjOffset" | "textureLodOffset" | "textureProjLod" | "textureProjLodOffset" | "textureGrad" | "textureGradOffset" | "textureProjGrad" | "textureProjGradOffset" | "texelFetch" | "texelFetchOffset" | "textureSize");
        let is_es1_fn = matches!(name, "texture2D" | "texture2DProj" | "textureCube" | "shadow2DEXT" | "shadow2DProjEXT");
        if !(is_lod_fn || is_ext_fn || is_es3_fn || is_es1_fn) {
            return Err(self.err(span, format!("unknown sampler function '{name}'")));
        }
        if is_lod_fn && !self.vert() {
            return Err(self.err(span, format!("'{name}' is only available in vertex shaders")));
        }
        if is_ext_fn && !self.es3() && !self.exts.contains("GL_EXT_shader_texture_lod") {
            return Err(self.err(span, format!("'{name}' requires GL_EXT_shader_texture_lod")));
        }
        if is_es3_fn && !self.es3() {
            return Err(self.err(span, format!("'{name}' requires #version 300 es")));
        }
        let n = args.len();
        let bad = || self.err(span, format!("invalid arguments for '{name}'"));
        if name == "textureSize" {
            if n != 2 || args[1] != GlslType::Int { return Err(bad()); }
        } else if matches!(name, "texelFetch" | "texelFetchOffset") {
            let exp_n = if name == "texelFetch" { 3 } else { 4 };
            let c_ok = matches!(
                (k, args.get(1)),
                (GlslSamplerKind::S2d | GlslSamplerKind::IS2d | GlslSamplerKind::US2d, Some(GlslType::IVec(2)))
                    | (GlslSamplerKind::S3d | GlslSamplerKind::IS3d | GlslSamplerKind::US3d
                        | GlslSamplerKind::S2dArray | GlslSamplerKind::IS2dArray | GlslSamplerKind::US2dArray, Some(GlslType::IVec(3)))
            );
            if n != exp_n || !c_ok || args.get(2) != Some(&GlslType::Int) { return Err(bad()); }
        } else {
            let min_lanes = if k.is_shadow() {
                if matches!(k, GlslSamplerKind::S2dShadow) { 3 } else { 4 }
            } else if matches!(k, GlslSamplerKind::S2d | GlslSamplerKind::IS2d | GlslSamplerKind::US2d) {
                if name.contains("Proj") { 3 } else { 2 }
            } else {
                if name.contains("Proj") { 4 } else { 3 }
            };
            let coord_ok = matches!(args.get(1), Some(GlslType::Vec(l)) if *l >= min_lanes && *l <= 4);
            let arity_ok = match name {
                "textureGrad" | "textureProjGrad" | "texture2DGradEXT" | "texture2DProjGradEXT" | "textureCubeGradEXT" | "textureLodOffset" | "textureProjLodOffset" => n == 4,
                "textureGradOffset" | "textureProjGradOffset" => n == 5,
                _ if name.contains("Lod") => n == 3 && args.get(2) == Some(&GlslType::Float),
                _ if name.contains("Offset") => (n == 3 || n == 4) && matches!(args.get(2), Some(GlslType::IVec(2 | 3))),
                // The lod bias form exists in fragment shaders only.
                _ => n == 2 || (n == 3 && self.frag() && args.get(2) == Some(&GlslType::Float)),
            };
            if !coord_ok || !arity_ok { return Err(bad()); }
        }
        let ret = if name == "textureSize" {
            match k {
                GlslSamplerKind::S3d | GlslSamplerKind::IS3d | GlslSamplerKind::US3d
                | GlslSamplerKind::S2dArray | GlslSamplerKind::IS2dArray | GlslSamplerKind::US2dArray
                | GlslSamplerKind::S2dArrayShadow => GlslType::IVec(3),
                _ => GlslType::IVec(2),
            }
        } else if k.is_shadow() {
            GlslType::Float
        } else {
            match k.sample_scalar() {
                makepad_shader::shader_ir::IrScalar::I32 => GlslType::IVec(4),
                makepad_shader::shader_ir::IrScalar::U32 => GlslType::UVec(4),
                _ => GlslType::Vec(4),
            }
        };
        Ok(ExprVal { ty: Some(ret), writable: false })
    }
}
