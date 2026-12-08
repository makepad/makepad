#![forbid(unsafe_code)]

//! GLSL ES 1.00 / 3.00 preprocessor with strict recursion, nesting, and expansion
//! byte caps to defeat macro-bomb and DoS inputs.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use makepad_web_types::{GpuError, WebGlShaderVersion};

use crate::ShaderCompileLimits;

const MAX_IF_DEPTH: usize = 32;
const MAX_MACRO_DEPTH: usize = 32;

const ALLOWED_EXTENSIONS: &[&str] = &[
    "GL_OES_standard_derivatives",
    "GL_EXT_shader_texture_lod",
    "GL_EXT_draw_buffers",
    "GL_EXT_frag_depth",
    "GL_OVR_multiview2",
    "GL_EXT_clip_cull_distance",
    "GL_OES_texture_3D",
    "GL_NV_shadow_samplers_cube",
    "GL_ARB_shading_language_420pack",
    "all",
];

#[derive(Clone, Debug)]
pub struct PreprocessedGlsl {
    pub source: String,
    pub version: WebGlShaderVersion,
    pub extensions: Vec<String>,
}

#[derive(Clone, Debug)]
struct MacroDef {
    params: Option<Vec<String>>,
    body: String,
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
    if source.len() > limits.max_source_bytes {
        return Err(GpuError::ShaderCompile(format!(
            "GLSL source size {} exceeds limit {}",
            source.len(),
            limits.max_source_bytes
        )));
    }
    let cleaned = strip_comments_and_splice(source, limits)?;
    let mut macros: HashMap<String, MacroDef> = HashMap::new();
    macros.insert("GL_ES".into(), MacroDef { params: None, body: "1".into() });
    macros.insert(
        "GL_FRAGMENT_PRECISION_HIGH".into(),
        MacroDef { params: None, body: "1".into() },
    );
    macros.insert("__VERSION__".into(), MacroDef { params: None, body: "100".into() });

    let mut version = WebGlShaderVersion::Es100;
    let mut seen_non_ws = false;
    let mut seen_version = false;
    let mut extensions = Vec::new();
    let mut if_stack: Vec<IfFrame> = Vec::new();
    let mut out = String::with_capacity(cleaned.len().min(64 * 1024));

    for (line_idx, raw_line) in cleaned.split('\n').enumerate() {
        if line_idx & 63 == 0 && started.elapsed().as_millis() as u64 > limits.max_compile_ms {
            return Err(GpuError::ShaderCompile("GLSL preprocess wall-clock limit exceeded".into()));
        }
        let line_no = line_idx + 1;
        let trimmed = raw_line.trim_start_matches([' ', '\t', '\r']);
        let active = if_stack.last().map_or(true, |f| f.parent_active && f.branch_active);

        if let Some(rest) = trimmed.strip_prefix('#') {
            let rest = rest.trim_start_matches([' ', '\t']);
            let (dir, arg) = split_ident_head(rest);
            let arg = arg.trim();
            match dir {
                "" => {
                    out.push('\n');
                }
                "if" => {
                    if if_stack.len() >= MAX_IF_DEPTH {
                        return Err(GpuError::ShaderCompile(format!(
                            "line {line_no}: #if nesting depth exceeds {MAX_IF_DEPTH}"
                        )));
                    }
                    let cond = if active {
                        eval_pp_expr(arg, &macros, limits, line_no)? != 0
                    } else {
                        false
                    };
                    if_stack.push(IfFrame {
                        parent_active: active,
                        branch_active: cond,
                        any_taken: cond,
                        seen_else: false,
                    });
                    out.push('\n');
                }
                "ifdef" | "ifndef" => {
                    if if_stack.len() >= MAX_IF_DEPTH {
                        return Err(GpuError::ShaderCompile(format!(
                            "line {line_no}: #ifdef nesting depth exceeds {MAX_IF_DEPTH}"
                        )));
                    }
                    let (name, _) = split_ident_head(arg);
                    if name.is_empty() {
                        return Err(GpuError::ShaderCompile(format!(
                            "line {line_no}: expected macro name after #{dir}"
                        )));
                    }
                    let is_def = macros.contains_key(name);
                    let cond = if active {
                        if dir == "ifdef" { is_def } else { !is_def }
                    } else {
                        false
                    };
                    if_stack.push(IfFrame {
                        parent_active: active,
                        branch_active: cond,
                        any_taken: cond,
                        seen_else: false,
                    });
                    out.push('\n');
                }
                "elif" => {
                    let frame = if_stack.last_mut().ok_or_else(|| {
                        GpuError::ShaderCompile(format!("line {line_no}: #elif without #if"))
                    })?;
                    if frame.seen_else {
                        return Err(GpuError::ShaderCompile(format!(
                            "line {line_no}: #elif after #else"
                        )));
                    }
                    if frame.parent_active && !frame.any_taken {
                        let cond = eval_pp_expr(arg, &macros, limits, line_no)? != 0;
                        frame.branch_active = cond;
                        if cond {
                            frame.any_taken = true;
                        }
                    } else {
                        frame.branch_active = false;
                    }
                    out.push('\n');
                }
                "else" => {
                    let frame = if_stack.last_mut().ok_or_else(|| {
                        GpuError::ShaderCompile(format!("line {line_no}: #else without #if"))
                    })?;
                    if frame.seen_else {
                        return Err(GpuError::ShaderCompile(format!(
                            "line {line_no}: duplicate #else"
                        )));
                    }
                    frame.seen_else = true;
                    frame.branch_active = frame.parent_active && !frame.any_taken;
                    frame.any_taken = true;
                    out.push('\n');
                }
                "endif" => {
                    if if_stack.pop().is_none() {
                        return Err(GpuError::ShaderCompile(format!(
                            "line {line_no}: #endif without #if"
                        )));
                    }
                    out.push('\n');
                }
                "version" if active => {
                    if seen_version || seen_non_ws {
                        return Err(GpuError::ShaderCompile(format!(
                            "line {line_no}: #version must appear first"
                        )));
                    }
                    seen_version = true;
                    let parts: Vec<&str> = arg.split_whitespace().collect();
                    match parts.as_slice() {
                        ["100"] => {
                            version = WebGlShaderVersion::Es100;
                            macros.insert("__VERSION__".into(), MacroDef { params: None, body: "100".into() });
                        }
                        ["300", "es"] => {
                            if !is_webgl2 {
                                return Err(GpuError::ShaderCompile(
                                    "#version 300 es requires a WebGL 2 context".into(),
                                ));
                            }
                            version = WebGlShaderVersion::Es300;
                            macros.insert("__VERSION__".into(), MacroDef { params: None, body: "300".into() });
                        }
                        _ => {
                            return Err(GpuError::ShaderCompile(format!(
                                "line {line_no}: unsupported GLSL #version '{arg}'"
                            )));
                        }
                    }
                    out.push('\n');
                }
                "extension" if active => {
                    if let Some((ext, beh)) = arg.split_once(':') {
                        let ext = ext.trim();
                        let beh = beh.trim();
                        let known = ALLOWED_EXTENSIONS.contains(&ext);
                        match beh {
                            "require" if !known => {
                                return Err(GpuError::ShaderCompile(format!(
                                    "line {line_no}: required extension '{ext}' is not supported"
                                )));
                            }
                            "enable" | "require" => {
                                if known && ext != "all" && !extensions.iter().any(|e| e == ext) {
                                    extensions.push(ext.to_string());
                                    macros.insert(ext.to_string(), MacroDef { params: None, body: "1".into() });
                                }
                            }
                            "warn" | "disable" => {}
                            _ => {
                                return Err(GpuError::ShaderCompile(format!(
                                    "line {line_no}: invalid #extension behavior '{beh}'"
                                )));
                            }
                        }
                    }
                    out.push('\n');
                }
                "define" if active => {
                    let (name, after_name) = split_ident_head(arg);
                    if name.is_empty() {
                        return Err(GpuError::ShaderCompile(format!(
                            "line {line_no}: invalid #define name"
                        )));
                    }
                    let def = if let Some(after_lparen) = after_name.strip_prefix('(') {
                        let close = after_lparen.find(')').ok_or_else(|| {
                            GpuError::ShaderCompile(format!(
                                "line {line_no}: unterminated parameter list in #define {name}"
                            ))
                        })?;
                        let param_str = after_lparen[..close].trim();
                        let mut params = Vec::new();
                        if !param_str.is_empty() {
                            for p in param_str.split(',') {
                                let p = p.trim();
                                if !is_ident(p) {
                                    return Err(GpuError::ShaderCompile(format!(
                                        "line {line_no}: invalid macro param '{p}'"
                                    )));
                                }
                                params.push(p.to_string());
                            }
                        }
                        let body = after_lparen[close + 1..].trim().to_string();
                        MacroDef { params: Some(params), body }
                    } else {
                        MacroDef { params: None, body: after_name.trim().to_string() }
                    };
                    macros.insert(name.to_string(), def);
                    out.push('\n');
                }
                "undef" if active => {
                    let (name, _) = split_ident_head(arg);
                    if !name.is_empty() {
                        macros.remove(name);
                    }
                    out.push('\n');
                }
                "error" if active => {
                    return Err(GpuError::ShaderCompile(format!("line {line_no}: #error {arg}")));
                }
                "pragma" | "line" => {
                    out.push('\n');
                }
                _ if !active => {
                    out.push('\n');
                }
                _ => {
                    return Err(GpuError::ShaderCompile(format!(
                        "line {line_no}: unsupported preprocessor directive '#{dir}'"
                    )));
                }
            }
            continue;
        }

        if !active {
            out.push('\n');
            continue;
        }
        if !trimmed.is_empty() {
            seen_non_ws = true;
        }
        let mut active_set = HashSet::new();
        let remaining = limits.max_preprocessed_bytes.saturating_sub(out.len());
        let expanded = expand_text(raw_line, &macros, &mut active_set, 0, remaining)?;
        out.push_str(&expanded);
        out.push('\n');
        if out.len() > limits.max_preprocessed_bytes {
            return Err(GpuError::ShaderCompile(format!(
                "GLSL preprocessed output exceeds {} bytes",
                limits.max_preprocessed_bytes
            )));
        }
    }

    if !if_stack.is_empty() {
        return Err(GpuError::ShaderCompile("unterminated #if/#ifdef directive".into()));
    }

    Ok(PreprocessedGlsl { source: out, version, extensions })
}

fn strip_comments_and_splice(src: &str, limits: &ShaderCompileLimits) -> Result<String, GpuError> {
    let bytes = src.as_bytes();
    let mut spliced = String::with_capacity(src.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < bytes.len() && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'\r' {
            i += 1;
            continue;
        }
        let ch = src[i..].chars().next().unwrap();
        spliced.push(ch);
        i += ch.len_utf8();
    }

    let b = spliced.as_bytes();
    let mut out = String::with_capacity(spliced.len());
    let mut k = 0;
    while k < b.len() {
        if k + 1 < b.len() && b[k] == b'/' && b[k + 1] == b'/' {
            k += 2;
            while k < b.len() && b[k] != b'\n' {
                k += 1;
            }
            continue;
        }
        if k + 1 < b.len() && b[k] == b'/' && b[k + 1] == b'*' {
            k += 2;
            out.push(' ');
            let mut closed = false;
            while k < b.len() {
                if k + 1 < b.len() && b[k] == b'*' && b[k + 1] == b'/' {
                    k += 2;
                    closed = true;
                    break;
                }
                if b[k] == b'\n' {
                    out.push('\n');
                }
                k += 1;
            }
            if !closed {
                return Err(GpuError::ShaderCompile("unterminated /* block comment".into()));
            }
            continue;
        }
        let ch = spliced[k..].chars().next().unwrap();
        out.push(ch);
        k += ch.len_utf8();
        if out.len() > limits.max_preprocessed_bytes {
            return Err(GpuError::ShaderCompile("GLSL source exceeds preprocessed byte limit".into()));
        }
    }
    Ok(out)
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_ident(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && is_ident_start(b[0]) && b[1..].iter().all(|&c| is_ident_cont(c))
}

fn split_ident_head(s: &str) -> (&str, &str) {
    let b = s.as_bytes();
    if b.is_empty() || !is_ident_start(b[0]) {
        return ("", s);
    }
    let mut end = 1;
    while end < b.len() && is_ident_cont(b[end]) {
        end += 1;
    }
    (&s[..end], &s[end..])
}

fn expand_text(
    input: &str,
    macros: &HashMap<String, MacroDef>,
    active: &mut HashSet<String>,
    depth: usize,
    budget: usize,
) -> Result<String, GpuError> {
    if depth > MAX_MACRO_DEPTH {
        return Err(GpuError::ShaderCompile(format!(
            "macro expansion depth exceeded limit ({MAX_MACRO_DEPTH})"
        )));
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len().min(4096));
    let mut i = 0;

    while i < bytes.len() {
        if out.len() > budget {
            return Err(GpuError::ShaderCompile(
                "GLSL macro expansion exceeded maximum byte limit (possible macro bomb)".into(),
            ));
        }
        if is_ident_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_cont(bytes[i]) {
                i += 1;
            }
            let ident = &input[start..i];
            if !active.contains(ident) {
                if let Some(def) = macros.get(ident) {
                    if let Some(params) = &def.params {
                        let mut j = i;
                        while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                            j += 1;
                        }
                        if j < bytes.len() && bytes[j] == b'(' {
                            let (args, after_call) = parse_macro_args(input, j)?;
                            if args.len() != params.len() && !(params.is_empty() && args.len() == 1 && args[0].trim().is_empty()) {
                                return Err(GpuError::ShaderCompile(format!(
                                    "macro '{ident}' expects {} args, got {}",
                                    params.len(),
                                    args.len()
                                )));
                            }
                            let clean_args = if params.is_empty() { Vec::new() } else { args };
                            let substituted = substitute_params(&def.body, params, &clean_args, macros, active, depth, budget)?;
                            let pasted = apply_token_paste(&substituted);
                            active.insert(ident.to_string());
                            let rem = budget.saturating_sub(out.len());
                            let expanded = expand_text(&pasted, macros, active, depth + 1, rem)?;
                            active.remove(ident);
                            out.push_str(&expanded);
                            i = after_call;
                            continue;
                        }
                    } else {
                        let pasted = apply_token_paste(&def.body);
                        active.insert(ident.to_string());
                        let rem = budget.saturating_sub(out.len());
                        let expanded = expand_text(&pasted, macros, active, depth + 1, rem)?;
                        active.remove(ident);
                        out.push_str(&expanded);
                        continue;
                    }
                }
            }
            out.push_str(ident);
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    if out.len() > budget {
        return Err(GpuError::ShaderCompile(
            "GLSL macro expansion exceeded maximum byte limit (possible macro bomb)".into(),
        ));
    }
    Ok(out)
}

fn parse_macro_args(input: &str, open_paren: usize) -> Result<(Vec<String>, usize), GpuError> {
    let bytes = input.as_bytes();
    let mut i = open_paren + 1;
    let mut depth = 1usize;
    let mut args = Vec::new();
    let mut cur_start = i;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    args.push(input[cur_start..i].trim().to_string());
                    return Ok((args, i + 1));
                }
            }
            b',' if depth == 1 => {
                args.push(input[cur_start..i].trim().to_string());
                cur_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    Err(GpuError::ShaderCompile("unterminated function-like macro invocation".into()))
}

fn substitute_params(
    body: &str,
    params: &[String],
    raw_args: &[String],
    macros: &HashMap<String, MacroDef>,
    active: &mut HashSet<String>,
    depth: usize,
    budget: usize,
) -> Result<String, GpuError> {
    let mut expanded_args = Vec::with_capacity(raw_args.len());
    for a in raw_args {
        expanded_args.push(expand_text(a, macros, active, depth + 1, budget)?);
    }
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len());
    let mut i = 0;
    while i < bytes.len() {
        if out.len() > budget {
            return Err(GpuError::ShaderCompile("macro substitution exceeded byte limit".into()));
        }
        if is_ident_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_cont(bytes[i]) {
                i += 1;
            }
            let ident = &body[start..i];
            if let Some(pos) = params.iter().position(|p| p == ident) {
                let adj_paste = touches_token_paste(body, start, i);
                out.push_str(if adj_paste { &raw_args[pos] } else { &expanded_args[pos] });
            } else {
                out.push_str(ident);
            }
        } else {
            let ch = body[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

fn touches_token_paste(body: &str, start: usize, end: usize) -> bool {
    let before = body[..start].trim_end_matches([' ', '\t']);
    let after = body[end..].trim_start_matches([' ', '\t']);
    before.ends_with("##") || after.starts_with("##")
}

fn apply_token_paste(s: &str) -> String {
    if !s.contains("##") {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(idx) = rest.find("##") {
        let left = rest[..idx].trim_end_matches([' ', '\t']);
        out.push_str(left);
        rest = rest[idx + 2..].trim_start_matches([' ', '\t']);
    }
    out.push_str(rest);
    out
}

// --- #if / #elif constant integer expression evaluator ---

#[derive(Clone, Debug, PartialEq, Eq)]
enum PpTok {
    Int(i64),
    LParen, RParen, Bang, Tilde, Plus, Minus, Star, Slash, Percent,
    Shl, Shr, Lt, Le, Gt, Ge, Eq, Ne, BitAnd, BitXor, BitOr, And, Or, QMark, Colon,
}

fn eval_pp_expr(
    expr: &str,
    macros: &HashMap<String, MacroDef>,
    limits: &ShaderCompileLimits,
    line_no: usize,
) -> Result<i64, GpuError> {
    let resolved = resolve_defined_ops(expr, macros, line_no)?;
    let mut active = HashSet::new();
    let expanded = expand_text(&resolved, macros, &mut active, 0, limits.max_preprocessed_bytes)?;
    let toks = lex_pp_expr(&expanded, line_no)?;
    if toks.is_empty() {
        return Err(GpuError::ShaderCompile(format!("line {line_no}: empty #if expression")));
    }
    let mut p = PpParser { toks: &toks, pos: 0, line_no };
    let val = p.parse_ternary()?;
    if p.pos != p.toks.len() {
        return Err(GpuError::ShaderCompile(format!(
            "line {line_no}: unexpected trailing tokens in #if expression"
        )));
    }
    Ok(val)
}

fn resolve_defined_ops(
    expr: &str,
    macros: &HashMap<String, MacroDef>,
    line_no: usize,
) -> Result<String, GpuError> {
    let bytes = expr.as_bytes();
    let mut out = String::with_capacity(expr.len());
    let mut i = 0;
    while i < bytes.len() {
        if is_ident_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_cont(bytes[i]) {
                i += 1;
            }
            let ident = &expr[start..i];
            if ident == "defined" {
                while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
                    i += 1;
                }
                let has_paren = i < bytes.len() && bytes[i] == b'(';
                if has_paren {
                    i += 1;
                    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
                        i += 1;
                    }
                }
                let nstart = i;
                while i < bytes.len() && is_ident_cont(bytes[i]) {
                    i += 1;
                }
                let name = &expr[nstart..i];
                if name.is_empty() {
                    return Err(GpuError::ShaderCompile(format!(
                        "line {line_no}: expected identifier in defined()"
                    )));
                }
                if has_paren {
                    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
                        i += 1;
                    }
                    if i >= bytes.len() || bytes[i] != b')' {
                        return Err(GpuError::ShaderCompile(format!(
                            "line {line_no}: expected ')' in defined({name})"
                        )));
                    }
                    i += 1;
                }
                out.push_str(if macros.contains_key(name) { " 1 " } else { " 0 " });
            } else {
                out.push_str(ident);
            }
        } else {
            let ch = expr[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

fn lex_pp_expr(s: &str, line_no: usize) -> Result<Vec<PpTok>, GpuError> {
    let b = s.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'(' => { toks.push(PpTok::LParen); i += 1; }
            b')' => { toks.push(PpTok::RParen); i += 1; }
            b'~' => { toks.push(PpTok::Tilde); i += 1; }
            b'+' => { toks.push(PpTok::Plus); i += 1; }
            b'-' => { toks.push(PpTok::Minus); i += 1; }
            b'*' => { toks.push(PpTok::Star); i += 1; }
            b'/' => { toks.push(PpTok::Slash); i += 1; }
            b'%' => { toks.push(PpTok::Percent); i += 1; }
            b'^' => { toks.push(PpTok::BitXor); i += 1; }
            b'?' => { toks.push(PpTok::QMark); i += 1; }
            b':' => { toks.push(PpTok::Colon); i += 1; }
            b'!' => {
                if b.get(i + 1) == Some(&b'=') { toks.push(PpTok::Ne); i += 2; }
                else { toks.push(PpTok::Bang); i += 1; }
            }
            b'=' if b.get(i + 1) == Some(&b'=') => { toks.push(PpTok::Eq); i += 2; }
            b'<' => {
                if b.get(i + 1) == Some(&b'<') { toks.push(PpTok::Shl); i += 2; }
                else if b.get(i + 1) == Some(&b'=') { toks.push(PpTok::Le); i += 2; }
                else { toks.push(PpTok::Lt); i += 1; }
            }
            b'>' => {
                if b.get(i + 1) == Some(&b'>') { toks.push(PpTok::Shr); i += 2; }
                else if b.get(i + 1) == Some(&b'=') { toks.push(PpTok::Ge); i += 2; }
                else { toks.push(PpTok::Gt); i += 1; }
            }
            b'&' => {
                if b.get(i + 1) == Some(&b'&') { toks.push(PpTok::And); i += 2; }
                else { toks.push(PpTok::BitAnd); i += 1; }
            }
            b'|' => {
                if b.get(i + 1) == Some(&b'|') { toks.push(PpTok::Or); i += 2; }
                else { toks.push(PpTok::BitOr); i += 1; }
            }
            c if c.is_ascii_digit() => {
                let start = i;
                if c == b'0' && matches!(b.get(i + 1), Some(b'x' | b'X')) {
                    i += 2;
                    while i < b.len() && b[i].is_ascii_hexdigit() { i += 1; }
                    let v = i64::from_str_radix(&s[start + 2..i], 16).unwrap_or(0);
                    while i < b.len() && matches!(b[i], b'u' | b'U') { i += 1; }
                    toks.push(PpTok::Int(v));
                } else {
                    while i < b.len() && b[i].is_ascii_digit() { i += 1; }
                    let raw = &s[start..i];
                    let v = if raw.len() > 1 && raw.starts_with('0') {
                        i64::from_str_radix(&raw[1..], 8).unwrap_or(0)
                    } else {
                        raw.parse::<i64>().unwrap_or(0)
                    };
                    while i < b.len() && matches!(b[i], b'u' | b'U') { i += 1; }
                    toks.push(PpTok::Int(v));
                }
            }
            c if is_ident_start(c) => {
                i += 1;
                while i < b.len() && is_ident_cont(b[i]) { i += 1; }
                // Undefined identifiers evaluate to 0 in GLSL/C preprocessor #if.
                toks.push(PpTok::Int(0));
            }
            other => {
                return Err(GpuError::ShaderCompile(format!(
                    "line {line_no}: unexpected character '{}' in #if expression",
                    other as char
                )));
            }
        }
    }
    Ok(toks)
}

struct PpParser<'a> {
    toks: &'a [PpTok],
    pos: usize,
    line_no: usize,
}

impl<'a> PpParser<'a> {
    fn peek(&self) -> Option<&PpTok> { self.toks.get(self.pos) }
    fn eat(&mut self, t: &PpTok) -> bool {
        if self.peek() == Some(t) { self.pos += 1; true } else { false }
    }
    fn parse_ternary(&mut self) -> Result<i64, GpuError> {
        let c = self.parse_or()?;
        if self.eat(&PpTok::QMark) {
            let t = self.parse_ternary()?;
            if !self.eat(&PpTok::Colon) {
                return Err(GpuError::ShaderCompile(format!("line {}: expected ':' in #if ternary", self.line_no)));
            }
            let f = self.parse_ternary()?;
            Ok(if c != 0 { t } else { f })
        } else {
            Ok(c)
        }
    }
    fn parse_or(&mut self) -> Result<i64, GpuError> {
        let mut v = self.parse_and()?;
        while self.eat(&PpTok::Or) {
            let r = self.parse_and()?;
            v = i64::from(v != 0 || r != 0);
        }
        Ok(v)
    }
    fn parse_and(&mut self) -> Result<i64, GpuError> {
        let mut v = self.parse_bitor()?;
        while self.eat(&PpTok::And) {
            let r = self.parse_bitor()?;
            v = i64::from(v != 0 && r != 0);
        }
        Ok(v)
    }
    fn parse_bitor(&mut self) -> Result<i64, GpuError> {
        let mut v = self.parse_bitxor()?;
        while self.eat(&PpTok::BitOr) { v |= self.parse_bitxor()?; }
        Ok(v)
    }
    fn parse_bitxor(&mut self) -> Result<i64, GpuError> {
        let mut v = self.parse_bitand()?;
        while self.eat(&PpTok::BitXor) { v ^= self.parse_bitand()?; }
        Ok(v)
    }
    fn parse_bitand(&mut self) -> Result<i64, GpuError> {
        let mut v = self.parse_eq()?;
        while self.eat(&PpTok::BitAnd) { v &= self.parse_eq()?; }
        Ok(v)
    }
    fn parse_eq(&mut self) -> Result<i64, GpuError> {
        let mut v = self.parse_rel()?;
        loop {
            if self.eat(&PpTok::Eq) { v = i64::from(v == self.parse_rel()?); }
            else if self.eat(&PpTok::Ne) { v = i64::from(v != self.parse_rel()?); }
            else { break; }
        }
        Ok(v)
    }
    fn parse_rel(&mut self) -> Result<i64, GpuError> {
        let mut v = self.parse_shift()?;
        loop {
            if self.eat(&PpTok::Lt) { v = i64::from(v < self.parse_shift()?); }
            else if self.eat(&PpTok::Le) { v = i64::from(v <= self.parse_shift()?); }
            else if self.eat(&PpTok::Gt) { v = i64::from(v > self.parse_shift()?); }
            else if self.eat(&PpTok::Ge) { v = i64::from(v >= self.parse_shift()?); }
            else { break; }
        }
        Ok(v)
    }
    fn parse_shift(&mut self) -> Result<i64, GpuError> {
        let mut v = self.parse_add()?;
        loop {
            if self.eat(&PpTok::Shl) { v = v.wrapping_shl(self.parse_add()? as u32); }
            else if self.eat(&PpTok::Shr) { v = v.wrapping_shr(self.parse_add()? as u32); }
            else { break; }
        }
        Ok(v)
    }
    fn parse_add(&mut self) -> Result<i64, GpuError> {
        let mut v = self.parse_mul()?;
        loop {
            if self.eat(&PpTok::Plus) { v = v.wrapping_add(self.parse_mul()?); }
            else if self.eat(&PpTok::Minus) { v = v.wrapping_sub(self.parse_mul()?); }
            else { break; }
        }
        Ok(v)
    }
    fn parse_mul(&mut self) -> Result<i64, GpuError> {
        let mut v = self.parse_unary()?;
        loop {
            if self.eat(&PpTok::Star) {
                v = v.wrapping_mul(self.parse_unary()?);
            } else if self.eat(&PpTok::Slash) {
                let d = self.parse_unary()?;
                if d == 0 {
                    return Err(GpuError::ShaderCompile(format!("line {}: division by zero in #if", self.line_no)));
                }
                v = v.wrapping_div(d);
            } else if self.eat(&PpTok::Percent) {
                let d = self.parse_unary()?;
                if d == 0 {
                    return Err(GpuError::ShaderCompile(format!("line {}: modulo by zero in #if", self.line_no)));
                }
                v = v.wrapping_rem(d);
            } else {
                break;
            }
        }
        Ok(v)
    }
    fn parse_unary(&mut self) -> Result<i64, GpuError> {
        if self.eat(&PpTok::Plus) { return self.parse_unary(); }
        if self.eat(&PpTok::Minus) { return Ok(self.parse_unary()?.wrapping_neg()); }
        if self.eat(&PpTok::Bang) { return Ok(i64::from(self.parse_unary()? == 0)); }
        if self.eat(&PpTok::Tilde) { return Ok(!self.parse_unary()?); }
        self.parse_primary()
    }
    fn parse_primary(&mut self) -> Result<i64, GpuError> {
        match self.peek().cloned() {
            Some(PpTok::Int(v)) => { self.pos += 1; Ok(v) }
            Some(PpTok::LParen) => {
                self.pos += 1;
                let v = self.parse_ternary()?;
                if !self.eat(&PpTok::RParen) {
                    return Err(GpuError::ShaderCompile(format!("line {}: expected ')' in #if", self.line_no)));
                }
                Ok(v)
            }
            _ => Err(GpuError::ShaderCompile(format!("line {}: invalid token in #if expression", self.line_no))),
        }
    }
}
