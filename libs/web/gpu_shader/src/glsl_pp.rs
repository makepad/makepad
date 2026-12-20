#![forbid(unsafe_code)]

//! GLSL ES 1.00 / 3.00 preprocessor with strict recursion, nesting, and expansion
//! byte caps to defeat macro-bomb and DoS inputs.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

use makepad_web_types::{
    GpuError, WebGlShaderVersion, GLSL_EXT_ALL_WEBGL1, GLSL_EXT_ANGLE_MULTI_DRAW,
    GLSL_EXT_NV_NOPERSPECTIVE, GLSL_EXT_EXT_CONSERVATIVE_DEPTH, GLSL_EXT_EXT_DRAW_BUFFERS,
    GLSL_EXT_EXT_FRAG_DEPTH, GLSL_EXT_EXT_SHADER_TEXTURE_LOD, GLSL_EXT_OES_STANDARD_DERIVATIVES,
    GLSL_EXT_ANGLE_CLIP_CULL_DISTANCE, GLSL_EXT_OES_MULTISAMPLE_INTERPOLATION, GLSL_EXT_OES_SAMPLE_VARIABLES,
};

use crate::glsl_pp_expr::{eval_pp_expr, eval_pp_exprs};
use crate::glsl_pp_macro::{Expander, MacroDef};
use crate::glsl_pp_tok::{pp_lines, write_tokens, PpKind, PpLine, PpTok};
use crate::ShaderCompileLimits;

const MAX_IF_DEPTH: usize = 32;

const ALLOWED_EXTENSIONS: &[&str] = &[
    "GL_OVR_multiview2",
    "GL_EXT_clip_cull_distance",
    "GL_OES_texture_3D",
    "GL_NV_shadow_samplers_cube",
    "GL_ARB_shading_language_420pack",
    "all",
];

const EXT_BITS: &[(&str, u32)] = &[
    ("GL_OES_standard_derivatives", GLSL_EXT_OES_STANDARD_DERIVATIVES),
    ("GL_EXT_shader_texture_lod", GLSL_EXT_EXT_SHADER_TEXTURE_LOD),
    ("GL_EXT_draw_buffers", GLSL_EXT_EXT_DRAW_BUFFERS),
    ("GL_EXT_frag_depth", GLSL_EXT_EXT_FRAG_DEPTH),
    ("GL_ANGLE_multi_draw", GLSL_EXT_ANGLE_MULTI_DRAW),
    ("GL_NV_shader_noperspective_interpolation", GLSL_EXT_NV_NOPERSPECTIVE),
    ("GL_EXT_conservative_depth", GLSL_EXT_EXT_CONSERVATIVE_DEPTH),
    ("GL_OES_sample_variables", GLSL_EXT_OES_SAMPLE_VARIABLES),
    ("GL_OES_shader_multisample_interpolation", GLSL_EXT_OES_MULTISAMPLE_INTERPOLATION),
    ("GL_ANGLE_clip_cull_distance", GLSL_EXT_ANGLE_CLIP_CULL_DISTANCE),
];

#[derive(Clone, Debug)]
pub struct PreprocessedGlsl {
    pub source: String,
    pub version: WebGlShaderVersion,
    pub extensions: Vec<String>,
    pub pragma_invariant_all: bool,
}

#[derive(Clone, Copy, Debug)]
struct IfFrame {
    parent_active: bool,
    branch_active: bool,
    any_taken: bool,
    seen_else: bool,
}

pub fn preprocess_glsl(
    source: &str,
    is_webgl2: bool,
    limits: &ShaderCompileLimits,
    started: Instant,
) -> Result<PreprocessedGlsl, GpuError> {
    preprocess_glsl_with_exts(source, is_webgl2, if is_webgl2 { 0 } else { GLSL_EXT_ALL_WEBGL1 }, limits, started)
}

pub fn preprocess_glsl_with_exts(
    source: &str,
    is_webgl2: bool,
    glsl_exts: u32,
    limits: &ShaderCompileLimits,
    started: Instant,
) -> Result<PreprocessedGlsl, GpuError> {
    let glsl_exts = glsl_exts & if is_webgl2 {
        GLSL_EXT_ANGLE_MULTI_DRAW | GLSL_EXT_NV_NOPERSPECTIVE | GLSL_EXT_EXT_CONSERVATIVE_DEPTH
            | GLSL_EXT_OES_SAMPLE_VARIABLES | GLSL_EXT_OES_MULTISAMPLE_INTERPOLATION | GLSL_EXT_ANGLE_CLIP_CULL_DISTANCE
    } else {
        GLSL_EXT_ALL_WEBGL1
    };
    if source.len() > limits.max_source_bytes {
        return Err(GpuError::ShaderCompile(format!(
            "GLSL source size {} exceeds limit {}",
            source.len(),
            limits.max_source_bytes
        )));
    }
    let lines = pp_lines(source, limits.max_preprocessed_bytes)?;
    let mut pp = Preprocessor {
        macros: HashMap::new(),
        is_webgl2,
        glsl_exts,
        limits,
        started,
        budget: limits.max_preprocessed_bytes,
        version: WebGlShaderVersion::Es100,
        seen_version: false,
        seen_other: false,
        extensions: Vec::new(),
        pragma_invariant_all: false,
        if_stack: Vec::new(),
        line_delta: 0,
        file: 0,
        segment: Vec::new(),
        out: String::with_capacity(source.len().min(64 * 1024)),
        out_line: 1,
        version_on_first_line: source.trim_start_matches([' ', '\t']).starts_with('#'),
    };
    for name in ["GL_ES", "GL_FRAGMENT_PRECISION_HIGH"] {
        pp.macros.insert(name.into(), MacroDef::object("1"));
    }
    pp.macros.insert("__VERSION__".into(), MacroDef::object("100"));
    for &(name, bit) in EXT_BITS {
        if (glsl_exts & bit) != 0 {
            pp.macros.insert(name.into(), MacroDef::object("1"));
        }
    }
    for (idx, line) in lines.into_iter().enumerate() {
        if idx & 63 == 0 && started.elapsed().as_millis() as u64 > limits.max_compile_ms {
            return Err(GpuError::ShaderCompile("GLSL preprocess wall-clock limit exceeded".into()));
        }
        if line.directive {
            pp.flush_segment()?;
            pp.directive(line)?;
        } else if pp.active() {
            pp.seen_other = true;
            pp.segment.extend(line.toks);
        }
    }
    pp.flush_segment()?;
    if !pp.if_stack.is_empty() {
        return Err(GpuError::ShaderCompile("unterminated #if/#ifdef directive".into()));
    }
    Ok(PreprocessedGlsl { source: pp.out, version: pp.version, extensions: pp.extensions, pragma_invariant_all: pp.pragma_invariant_all })
}

struct Preprocessor<'a> {
    macros: HashMap<Rc<str>, MacroDef>,
    is_webgl2: bool,
    glsl_exts: u32,
    limits: &'a ShaderCompileLimits,
    started: Instant,
    budget: usize,
    version: WebGlShaderVersion,
    seen_version: bool,
    /// A token or directive other than `#version` came first.
    seen_other: bool,
    extensions: Vec<String>,
    pragma_invariant_all: bool,
    if_stack: Vec<IfFrame>,
    line_delta: i64,
    file: i64,
    /// Text tokens since the last directive: macro calls may span their lines.
    segment: Vec<PpTok>,
    out: String,
    out_line: u32,
    version_on_first_line: bool,
}

fn err(line: u32, msg: impl std::fmt::Display) -> GpuError {
    GpuError::ShaderCompile(format!("line {line}: {msg}"))
}

impl Preprocessor<'_> {
    fn active(&self) -> bool {
        self.if_stack.last().map_or(true, |f| f.parent_active && f.branch_active)
    }

    fn expander(&mut self) -> Expander<'_> {
        Expander {
            macros: &self.macros,
            budget: &mut self.budget,
            started: self.started,
            max_ms: self.limits.max_compile_ms,
            line_delta: self.line_delta,
            file: self.file,
            steps: 0,
        }
    }

    fn flush_segment(&mut self) -> Result<(), GpuError> {
        if self.segment.is_empty() {
            return Ok(());
        }
        let toks = std::mem::take(&mut self.segment);
        let expanded = self.expander().expand(toks, true, 0)?;
        write_tokens(&expanded, &mut self.out, &mut self.out_line);
        if self.out.len() > self.limits.max_preprocessed_bytes {
            return Err(GpuError::ShaderCompile(format!(
                "GLSL preprocessed output exceeds {} bytes",
                self.limits.max_preprocessed_bytes
            )));
        }
        Ok(())
    }

    fn push_if(&mut self, line: u32, active: bool, cond: bool) -> Result<(), GpuError> {
        if self.if_stack.len() >= MAX_IF_DEPTH {
            return Err(err(line, format!("#if nesting depth exceeds {MAX_IF_DEPTH}")));
        }
        self.if_stack.push(IfFrame { parent_active: active, branch_active: cond, any_taken: cond, seen_else: false });
        Ok(())
    }

    fn directive(&mut self, l: PpLine) -> Result<(), GpuError> {
        let line = l.line;
        let active = self.active();
        let Some(name) = l.toks.first() else { return Ok(()) };
        let dir: &str = if name.is_ident() { &name.text } else { "" };
        let args = &l.toks[1..];
        let conditional = matches!(dir, "if" | "ifdef" | "ifndef" | "elif" | "else" | "endif");
        if !active && !conditional {
            return Ok(());
        }
        // A skipped group only has its conditionals matched up; their operands are not read.
        let live = match dir {
            "elif" | "else" | "endif" => self.if_stack.last().is_some_and(|f| f.parent_active),
            _ => active,
        };
        if live {
            if let Some(bad) = l.toks.iter().find(|t| t.kind == PpKind::Other) {
                return Err(err(line, format!("character '{}' outside the GLSL ES character set in directive", bad.text)));
            }
        }
        if dir != "version" {
            self.seen_other = true;
        }
        let no_more = |rest: &[PpTok]| match rest.first() {
            Some(t) if live => Err(err(line, format!("unexpected token '{}' after #{dir}", t.text))),
            _ => Ok(()),
        };
        match dir {
            "if" => {
                let cond = active && eval_pp_expr(args, &mut self.expander(), line)? != 0;
                self.push_if(line, active, cond)
            }
            "ifdef" | "ifndef" => {
                let mut cond = false;
                if active {
                    let name = args.first().filter(|t| t.is_ident()).ok_or_else(|| err(line, format!("expected macro name after #{dir}")))?;
                    no_more(&args[1..])?;
                    cond = self.macros.contains_key(&name.text) == (dir == "ifdef");
                }
                self.push_if(line, active, cond)
            }
            "elif" => {
                let frame = *self.if_stack.last().ok_or_else(|| err(line, "#elif without #if"))?;
                if frame.seen_else {
                    return Err(err(line, "#elif after #else"));
                }
                let cond = frame.parent_active && !frame.any_taken && eval_pp_expr(args, &mut self.expander(), line)? != 0;
                if let Some(f) = self.if_stack.last_mut() {
                    f.branch_active = cond;
                    f.any_taken |= cond;
                }
                Ok(())
            }
            "else" => {
                let frame = self.if_stack.last_mut().ok_or_else(|| err(line, "#else without #if"))?;
                if frame.seen_else {
                    return Err(err(line, "duplicate #else"));
                }
                frame.seen_else = true;
                frame.branch_active = frame.parent_active && !frame.any_taken;
                frame.any_taken = true;
                no_more(args)
            }
            "endif" => {
                no_more(args)?;
                self.if_stack.pop().map(|_| ()).ok_or_else(|| err(line, "#endif without #if"))
            }
            "version" => self.version_directive(line, args),
            "extension" => self.extension_directive(line, args),
            "define" => self.define(line, args),
            "undef" => {
                let name = args.first().filter(|t| t.is_ident()).ok_or_else(|| err(line, "expected macro name after #undef"))?;
                no_more(&args[1..])?;
                if self.macros.get(&name.text).is_some_and(|m| m.predefined) || matches!(&*name.text, "__LINE__" | "__FILE__") {
                    return Err(err(line, format!("predefined macro '{}' cannot be undefined", name.text)));
                }
                self.macros.remove(&name.text);
                Ok(())
            }
            "error" => {
                let msg: Vec<&str> = args.iter().map(|t| &*t.text).collect();
                Err(err(line, format!("#error {}", msg.join(" "))))
            }
            "pragma" => {
                let words: Vec<&str> = args.iter().map(|t| &*t.text).collect();
                if words == ["STDGL", "invariant", "(", "all", ")"] {
                    self.pragma_invariant_all = true;
                }
                Ok(())
            }
            "line" => {
                let vals = eval_pp_exprs(args, &mut self.expander(), line)?;
                if vals.len() > 2 || vals.iter().any(|v| *v < 0) {
                    return Err(err(line, "#line takes a line number and an optional source string number"));
                }
                self.line_delta = vals[0] - i64::from(line) - 1;
                if let Some(file) = vals.get(1) {
                    self.file = *file;
                }
                Ok(())
            }
            _ => Err(err(line, format!("unsupported preprocessor directive '#{}'", name.text))),
        }
    }

    fn version_directive(&mut self, line: u32, args: &[PpTok]) -> Result<(), GpuError> {
        if self.seen_version || self.seen_other {
            return Err(err(line, "#version must appear first"));
        }
        self.seen_version = true;
        let words: Vec<&str> = args.iter().map(|t| &*t.text).collect();
        match words.as_slice() {
            ["100"] => self.version = WebGlShaderVersion::Es100,
            ["300", "es"] => {
                if !self.is_webgl2 {
                    return Err(GpuError::ShaderCompile("#version 300 es requires a WebGL 2 context".into()));
                }
                if line != 1 || !self.version_on_first_line {
                    return Err(err(line, "#version 300 es must appear on line 1 before comments or whitespace"));
                }
                self.version = WebGlShaderVersion::Es300;
                self.macros.insert("__VERSION__".into(), MacroDef::object("300"));
            }
            _ => return Err(err(line, format!("unsupported GLSL #version '{}'", words.join(" ")))),
        }
        Ok(())
    }

    fn extension_directive(&mut self, line: u32, args: &[PpTok]) -> Result<(), GpuError> {
        let [ext, colon, beh] = args else {
            return Err(err(line, "expected '#extension name : behavior'"));
        };
        if !ext.is_ident() || !colon.is_punct(":") || !beh.is_ident() {
            return Err(err(line, "expected '#extension name : behavior'"));
        }
        let (ext, beh) = (&*ext.text, &*beh.text);
        let known = ALLOWED_EXTENSIONS.contains(&ext)
            || EXT_BITS.iter().any(|&(name, bit)| name == ext && (self.glsl_exts & bit) != 0);
        match (ext, beh) {
            ("all", "enable" | "require") => Err(err(line, format!("#extension all cannot use '{beh}'"))),
            (_, "require") if !known => Err(err(line, format!("required extension '{ext}' is not supported"))),
            ("all", "warn") => Ok(()),
            (_, "enable" | "require" | "warn") => {
                if known && !self.extensions.iter().any(|e| e == ext) {
                    self.extensions.push(ext.to_string());
                    self.macros.insert(ext.into(), MacroDef::object("1"));
                }
                Ok(())
            }
            ("all", "disable") => {
                self.extensions.clear();
                Ok(())
            }
            (_, "disable") => {
                self.extensions.retain(|e| e != ext);
                Ok(())
            }
            _ => Err(err(line, format!("invalid #extension behavior '{beh}'"))),
        }
    }

    fn define(&mut self, line: u32, args: &[PpTok]) -> Result<(), GpuError> {
        let name = args.first().filter(|t| t.is_ident()).ok_or_else(|| err(line, "invalid #define name"))?;
        let reserved = name.text.starts_with("GL_") || name.text.starts_with("webgl_") || name.text.starts_with("_webgl_")
            || matches!(&*name.text, "defined" | "__LINE__" | "__FILE__" | "__VERSION__");
        if reserved {
            return Err(err(line, format!("reserved macro name '{}'", name.text)));
        }
        let mut body = &args[1..];
        let mut params = None;
        if body.first().is_some_and(|t| t.is_punct("(") && !t.ws) {
            let close = body.iter().position(|t| t.is_punct(")")).ok_or_else(|| err(line, format!("unterminated parameter list in #define {}", name.text)))?;
            let mut names: Vec<Rc<str>> = Vec::new();
            for (k, p) in body[1..close].iter().enumerate() {
                let want_name = k % 2 == 0;
                if want_name != p.is_ident() || (!want_name && !p.is_punct(",")) || names.contains(&p.text) {
                    return Err(err(line, format!("invalid macro parameter list at '{}'", p.text)));
                }
                if want_name {
                    names.push(p.text.clone());
                }
            }
            if close > 1 && close % 2 == 1 {
                return Err(err(line, "macro parameter list ends with ','"));
            }
            params = Some(names);
            body = &body[close + 1..];
        }
        let max_len = if self.is_webgl2 || self.version == WebGlShaderVersion::Es300 { 1024 } else { 256 };
        if args.iter().any(|t| t.is_ident() && t.text.len() > max_len) {
            return Err(err(line, format!("identifier in #define exceeds {max_len} characters")));
        }
        let def = MacroDef { params, body: body.to_vec(), predefined: false };
        if self.macros.get(&name.text).is_some_and(|old| old.predefined || !old.same_as(&def)) {
            return Err(err(line, format!("macro '{}' redefined differently", name.text)));
        }
        self.macros.insert(name.text.clone(), def);
        Ok(())
    }
}
