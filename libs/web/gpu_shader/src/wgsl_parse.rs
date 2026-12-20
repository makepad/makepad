#![forbid(unsafe_code)]

//! Recursive-descent parser for WGSL 1.0 with AST node and nesting-depth caps.

use std::collections::{HashMap, HashSet};

use makepad_web_types::{gpu_types::WgslLanguageFeature, GpuError};

use crate::glsl_ast::AstBudget;
use crate::glsl_lex::Span;
use crate::wgsl_ast::*;
use crate::wgsl_lex::{WgslTokKind, WgslToken};
use crate::ShaderCompileLimits;

/// How deep the braces of a function's statements may nest, as WGSL guarantees.
const MAX_BLOCK_DEPTH: usize = 127;

pub fn parse_wgsl(tokens: &[WgslToken], limits: &ShaderCompileLimits) -> Result<WgslAst, GpuError> {
    let mut p = Parser {
        toks: tokens,
        pos: 0,
        pending_gt: false,
        budget: AstBudget::new(limits.max_ast_nodes, limits.max_nesting_depth),
        blocks: AstBudget::new(limits.max_ast_nodes, MAX_BLOCK_DEPTH),
        expr_depth: 0,
        const_length_names: HashSet::new(),
        const_sized_names: HashSet::new(),
        uniform_derivatives: true,
        unchecked: HashSet::new(),
        predeclared: HashSet::new(),
    };
    let mut ast = p.parse_module()?;
    ast.unchecked = p.unchecked;
    check_override_lengths(&ast, p.const_length_names, p.const_sized_names)?;
    check_f16_enabled(&ast, tokens)?;
    if let Some(n) = p.predeclared.iter().find(|n| declares(&ast, n)) {
        return Err(GpuError::ShaderCompile(format!("WGSL '{n}' is a declaration of the module and names no predeclared type or mode")));
    }
    Ok(ast)
}

/// An override sizes only the outermost array of a workgroup variable, by its type, an alias of
/// it or what a pointer points to: neither array lengths that are const-expressions (naming
/// `lengths`) nor types used anywhere else (`types`) depend on one.
fn check_override_lengths(ast: &WgslAst, lengths: HashSet<String>, mut types: HashSet<String>) -> Result<(), GpuError> {
    types.extend(ast.functions.iter().flat_map(crate::wgsl_check::callees).map(str::to_owned));
    let overrides: HashSet<&str> = ast.overrides.iter().map(|o| o.name.as_str()).collect();
    if overrides.is_empty() { return Ok(()); }
    // The aliases of arrays sized by one, with its name.
    let mut sized: HashMap<&str, &str> = HashMap::new();
    for a in &ast.aliases {
        let WgslTypeExpr::Array(_, Some(len)) = &a.ty else { continue };
        let mut names = Vec::new();
        crate::wgsl_check::collect_wgsl_expr_idents(len, &mut names);
        if let Some(ov) = names.into_iter().find(|n| overrides.contains(n)) { sized.insert(&a.name, ov); }
    }
    let mut known = 0;
    while known != sized.len() {
        known = sized.len();
        for a in &ast.aliases {
            let WgslTypeExpr::Named(of) = &a.ty else { continue };
            if let Some(&ov) = sized.get(of.as_str()) { sized.insert(&a.name, ov); }
        }
    }
    let bad = overrides.into_iter().find(|o| lengths.contains(*o))
        .or_else(|| sized.into_iter().find(|(alias, _)| types.contains(*alias)).map(|(_, ov)| ov));
    bad.map_or(Ok(()), |ov| Err(GpuError::ShaderCompile(format!("WGSL override '{ov}' can size only an outermost workgroup array"))))
}

/// `f16` (its literals, its predeclared name and the `h` vector and matrix aliases) is usable
/// only after `enable f16;`, unless the module declares the name itself.
fn check_f16_enabled(ast: &WgslAst, toks: &[WgslToken]) -> Result<(), GpuError> {
    if ast.enable_f16 {
        return Ok(());
    }
    let declared = |n: &str| declares(ast, n) || ast.functions.iter().any(|f| f.params.iter().any(|p| p.name == n))
        || toks.windows(2).any(|w| matches!(w[0].kind, WgslTokKind::KwLet | WgslTokKind::KwConst | WgslTokKind::KwVar)
            && matches!(&w[1].kind, WgslTokKind::Ident(name) if name == n));
    // `f16: i32` is a name of its own.
    let names = |i: usize| toks.get(i + 1).is_some_and(|t| t.kind == WgslTokKind::Colon);
    for (i, t) in toks.iter().enumerate() {
        let used = match &t.kind {
            WgslTokKind::F16Lit(_) => true,
            // a member access `.f16` names a field, not the type
            WgslTokKind::Ident(n) => is_f16_name(n) && !declared(n) && !names(i) && !(i > 0 && toks[i - 1].kind == WgslTokKind::Dot),
            _ => false,
        };
        if used {
            return Err(GpuError::ShaderCompile(format!("WGSL line {}:{}: f16 is used without `enable f16;`", t.span.line, t.span.col)));
        }
    }
    Ok(())
}

/// Whether the module itself declares `n`.
fn declares(ast: &WgslAst, n: &str) -> bool {
    ast.aliases.iter().any(|a| a.name == n) || ast.structs.iter().any(|s| s.name == n)
        || ast.consts.iter().any(|c| c.name == n) || ast.overrides.iter().any(|o| o.name == n)
        || ast.globals.iter().any(|g| g.name == n) || ast.functions.iter().any(|f| f.name == n)
}

fn is_f16_name(n: &str) -> bool {
    n == "f16" || n.ends_with('h') && predeclared_alias(n).is_some()
}

struct Parser<'a> {
    toks: &'a [WgslToken],
    pos: usize,
    pending_gt: bool,
    budget: AstBudget,
    /// The nesting of statements, apart from that of expressions.
    blocks: AstBudget,
    /// The tree depth of the expression parsed last (see `set_depth`).
    expr_depth: usize,
    /// Names in array lengths requiring const-expressions. Overrides may be declared later.
    const_length_names: HashSet<String>,
    /// Types named where an override can size no array. Aliases may be declared later.
    const_sized_names: HashSet<String>,
    /// Derivatives parsed now must be in uniform control flow.
    uniform_derivatives: bool,
    /// The calls parsed while they need not be.
    unchecked: HashSet<Span>,
    /// The predeclared names that take a template list or stand in one, and those of handle types.
    predeclared: HashSet<String>,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> &WgslToken {
        self.toks.get(self.pos).unwrap_or_else(|| self.toks.last().unwrap())
    }

    fn peek_at(&self, off: usize) -> &WgslTokKind {
        self.toks.get(self.pos + off).map(|t| &t.kind).unwrap_or(&WgslTokKind::Eof)
    }

    fn span(&self) -> Span { self.peek().span }

    fn bump(&mut self) -> WgslToken {
        let t = self.peek().clone();
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
        t
    }

    fn eat(&mut self, k: &WgslTokKind) -> bool {
        if &self.peek().kind == k {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, k: &WgslTokKind, what: &str) -> Result<(), GpuError> {
        if self.eat(k) {
            Ok(())
        } else {
            let s = self.span();
            Err(GpuError::ShaderCompile(format!(
                "WGSL line {}:{}: expected {what}, found {:?}",
                s.line, s.col, self.peek().kind
            )))
        }
    }

    fn expect_ident(&mut self, what: &str) -> Result<String, GpuError> {
        match self.peek().kind.clone() {
            WgslTokKind::Ident(s) => { self.bump(); Ok(s) }
            _ => {
                let sp = self.span();
                Err(GpuError::ShaderCompile(format!(
                    "WGSL line {}:{}: expected {what}, found {:?}",
                    sp.line, sp.col, self.peek().kind
                )))
            }
        }
    }

    fn err(&self, msg: &str) -> GpuError {
        let s = self.span();
        GpuError::ShaderCompile(format!("WGSL line {}:{}: {msg}", s.line, s.col))
    }

    fn parse_module(&mut self) -> Result<WgslAst, GpuError> {
        let mut ast = WgslAst::default();
        let mut declarations = false;
        let mut diagnostics: Vec<(String, WgslSeverity)> = Vec::new();
        while !matches!(self.peek().kind, WgslTokKind::Eof) {
            if self.eat(&WgslTokKind::Semi) {
                declarations = true;
                continue;
            }
            if self.eat(&WgslTokKind::KwEnable) {
                if declarations { return Err(self.err("enable must precede declarations")); }
                loop {
                    let ext = self.expect_ident("extension name")?;
                    if ext != "f16" {
                        return Err(self.err(&format!("unsupported extension '{ext}'")));
                    }
                    ast.enable_f16 = true;
                    if !self.eat(&WgslTokKind::Comma) || self.peek().kind == WgslTokKind::Semi {
                        break;
                    }
                }
                self.expect(&WgslTokKind::Semi, "';'")?;
                continue;
            }
            if self.eat(&WgslTokKind::KwDiagnostic) {
                if declarations { return Err(self.err("diagnostic must precede declarations")); }
                let (rule, severity) = self.parse_diagnostic()?;
                if diagnostics.iter().any(|(r, s)| *r == rule && *s != severity) {
                    return Err(self.err(&format!("conflicting severities for '{rule}'")));
                }
                if rule == DERIVATIVES { self.uniform_derivatives = severity == WgslSeverity::Error; }
                diagnostics.push((rule, severity));
                self.expect(&WgslTokKind::Semi, "';'")?;
                continue;
            }
            if self.eat(&WgslTokKind::KwRequires) {
                if declarations { return Err(self.err("requires must precede declarations")); }
                loop {
                    let name = self.expect_ident("language feature")?;
                    if !WgslLanguageFeature::SUPPORTED.iter().any(|f| f.name() == name) {
                        return Err(self.err(&format!("unsupported language feature '{name}'")));
                    }
                    if !self.eat(&WgslTokKind::Comma) || self.peek().kind == WgslTokKind::Semi { break; }
                }
                self.expect(&WgslTokKind::Semi, "';'")?;
                continue;
            }

            declarations = true;
            if let Some(e) = self.parse_const_assert()? {
                ast.asserts.push(e);
                continue;
            }
            let attrs = self.parse_attrs()?;
            let span = self.span();
            let allowed: fn(&WgslAttr) -> bool = match self.peek().kind {
                WgslTokKind::KwVar => |a| matches!(a, WgslAttr::Int(WgslIntAttr::Group | WgslIntAttr::Binding, _)),
                WgslTokKind::KwOverride => |a| matches!(a, WgslAttr::Int(WgslIntAttr::Id, _)),
                WgslTokKind::KwFn => |a| match a {
                    WgslAttr::Vertex | WgslAttr::Fragment | WgslAttr::Compute | WgslAttr::WorkgroupSize(..) | WgslAttr::MustUse => true,
                    a => is_diagnostic(a),
                },
                _ => |_| false,
            };
            self.check_placement(&attrs, allowed)?;
            match self.peek().kind {
                WgslTokKind::KwAlias => {
                    self.bump();
                    let name = self.expect_ident("alias name")?;
                    self.expect(&WgslTokKind::Assign, "'='")?;
                    let ty = self.parse_type_in(true)?;
                    self.expect(&WgslTokKind::Semi, "';'")?;
                    ast.aliases.push(WgslAlias { name, ty, span });
                }
                WgslTokKind::KwStruct => {
                    self.bump();
                    let name = self.expect_ident("struct name")?;
                    self.expect(&WgslTokKind::LBrace, "'{'")?;
                    let mut fields = Vec::new();
                    while !matches!(self.peek().kind, WgslTokKind::RBrace | WgslTokKind::Eof) {
                        let fattrs = self.parse_attrs()?;
                        self.check_placement(&fattrs, |a| is_io_attr(a) || matches!(a, WgslAttr::Int(WgslIntAttr::Align | WgslIntAttr::Size, _)))?;
                        let fspan = self.span();
                        let fname = self.expect_ident("field name")?;
                        self.expect(&WgslTokKind::Colon, "':'")?;
                        let fty = self.parse_type()?;
                        fields.push(WgslFieldDecl { attrs: fattrs, name: fname, ty: fty, span: fspan });
                        if !self.eat(&WgslTokKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&WgslTokKind::RBrace, "'}'")?;
                    let _ = self.eat(&WgslTokKind::Semi);
                    ast.structs.push(WgslStructDef { name, fields, span });
                }
                WgslTokKind::KwConst => {
                    self.bump();
                    let name = self.expect_ident("const name")?;
                    let ty = if self.eat(&WgslTokKind::Colon) { Some(self.parse_type()?) } else { None };
                    self.expect(&WgslTokKind::Assign, "'='")?;
                    let init = self.parse_expr()?;
                    self.expect(&WgslTokKind::Semi, "';'")?;
                    ast.consts.push(WgslConstDecl { name, ty, init, span });
                }
                WgslTokKind::KwOverride => {
                    self.bump();
                    let name = self.expect_ident("override name")?;
                    let ty = if self.eat(&WgslTokKind::Colon) { Some(self.parse_type()?) } else { None };
                    let init = if self.eat(&WgslTokKind::Assign) { Some(self.parse_expr()?) } else { None };
                    self.expect(&WgslTokKind::Semi, "';'")?;
                    ast.overrides.push(WgslOverrideDecl { attrs, name, ty, init, span });
                }
                WgslTokKind::KwVar => {
                    self.bump();
                    let space = if self.eat(&WgslTokKind::Lt) {
                        let sp = self.parse_addr_space()?;
                        if sp == WgslAddrSpace::Function {
                            return Err(self.err("a module variable cannot be in function memory"));
                        }
                        self.expect(&WgslTokKind::Gt, "'>'")?;
                        sp
                    } else {
                        WgslAddrSpace::Handle
                    };
                    let name = self.expect_ident("var name")?;
                    let ty = if self.eat(&WgslTokKind::Colon) {
                        Some(self.parse_type_in(space == WgslAddrSpace::Workgroup)?)
                    } else { None };
                    let init = if self.eat(&WgslTokKind::Assign) { Some(self.parse_expr()?) } else { None };
                    self.expect(&WgslTokKind::Semi, "';'")?;
                    ast.globals.push(WgslGlobalVar { attrs, space, name, ty, init, span });
                }
                WgslTokKind::KwFn => {
                    let outer = self.apply_diagnostics(&attrs);
                    ast.functions.push(self.parse_fn(attrs, span)?);
                    self.uniform_derivatives = outer;
                }
                _ => return Err(self.err("expected WGSL module-level declaration")),
            }
        }
        Ok(ast)
    }

    fn parse_attrs(&mut self) -> Result<Vec<WgslAttr>, GpuError> {
        let mut attrs = Vec::new();
        while self.eat(&WgslTokKind::At) {
            let name = match self.peek().kind.clone() {
                WgslTokKind::Ident(s) => { self.bump(); s }
                WgslTokKind::KwDiagnostic => { self.bump(); "diagnostic".to_string() }
                _ => return Err(self.err("expected attribute name after '@'")),
            };
            let attr = match name.as_str() {
                "vertex" => WgslAttr::Vertex,
                "fragment" => WgslAttr::Fragment,
                "compute" => WgslAttr::Compute,
                "invariant" => WgslAttr::Invariant,
                "group" => self.parse_int_attr(WgslIntAttr::Group)?,
                "binding" => self.parse_int_attr(WgslIntAttr::Binding)?,
                "location" => self.parse_int_attr(WgslIntAttr::Location)?,
                "align" => self.parse_int_attr(WgslIntAttr::Align)?,
                "size" => self.parse_int_attr(WgslIntAttr::Size)?,
                "id" => self.parse_int_attr(WgslIntAttr::Id)?,
                "must_use" => WgslAttr::MustUse,
                "builtin" => {
                    self.expect(&WgslTokKind::LParen, "'('")?;
                    let bi = self.expect_ident("builtin name")?;
                    let mut depth = None;
                    if self.eat(&WgslTokKind::Comma) && bi == "frag_depth" && self.peek().kind != WgslTokKind::RParen {
                        depth = Some(match self.expect_ident("depth qualifier")?.as_str() {
                            "less" => WgslDepthMode::Less,
                            "greater" => WgslDepthMode::Greater,
                            _ => return Err(self.err("expected 'less' or 'greater'")),
                        });
                        let _ = self.eat(&WgslTokKind::Comma);
                    }
                    self.expect(&WgslTokKind::RParen, "')'")?;
                    WgslAttr::Builtin(bi, depth)
                }
                "interpolate" => {
                    self.expect(&WgslTokKind::LParen, "'('")?;
                    let mode = self.expect_ident("interpolate mode")?;
                    let sampling = if self.eat(&WgslTokKind::Comma) {
                        if !matches!(self.peek().kind, WgslTokKind::RParen) {
                            let s = self.expect_ident("interpolate sampling")?;
                            let _ = self.eat(&WgslTokKind::Comma);
                            Some(s)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    self.expect(&WgslTokKind::RParen, "')'")?;
                    match (mode.as_str(), sampling.as_deref()) {
                        ("flat", None | Some("first" | "either")) => {}
                        ("perspective" | "linear", None | Some("center" | "centroid" | "sample")) => {}
                        _ => return Err(self.err("invalid interpolation mode or sampling")),
                    }
                    WgslAttr::Interpolate(mode, sampling)
                }
                "workgroup_size" => {
                    self.expect(&WgslTokKind::LParen, "'('")?;
                    let x = self.parse_expr()?;
                    let mut y = None;
                    let mut z = None;
                    if self.eat(&WgslTokKind::Comma) && !matches!(self.peek().kind, WgslTokKind::RParen) {
                        y = Some(self.parse_expr()?);
                        if self.eat(&WgslTokKind::Comma) && !matches!(self.peek().kind, WgslTokKind::RParen) {
                            z = Some(self.parse_expr()?);
                            let _ = self.eat(&WgslTokKind::Comma);
                        }
                    }
                    self.expect(&WgslTokKind::RParen, "')'")?;
                    WgslAttr::WorkgroupSize(x, y, z)
                }
                "diagnostic" => {
                    let (rule, severity) = self.parse_diagnostic()?;
                    WgslAttr::Diagnostic(rule, severity)
                }
                _ => return Err(self.err(&format!("unknown attribute '@{name}'"))),
            };
            let repeats = |a: &WgslAttr| match (a, &attr) {
                (WgslAttr::Int(a, _), WgslAttr::Int(b, _)) => a == b,
                (WgslAttr::Diagnostic(a, _), WgslAttr::Diagnostic(b, _)) => a == b,
                (a, b) => std::mem::discriminant(a) == std::mem::discriminant(b),
            };
            if attrs.iter().any(repeats) {
                return Err(self.err(&format!("duplicate attribute '@{name}'")));
            }
            attrs.push(attr);
        }
        if attrs.iter().any(|a| matches!(a, WgslAttr::Interpolate(..)))
            && !attrs.iter().any(|a| matches!(a, WgslAttr::Int(WgslIntAttr::Location, _)))
        {
            return Err(self.err("@interpolate requires a location"));
        }
        Ok(attrs)
    }

    fn check_placement(&self, attrs: &[WgslAttr], allowed: impl Fn(&WgslAttr) -> bool) -> Result<(), GpuError> {
        match attrs.iter().find(|a| !allowed(a)) {
            Some(a) => Err(self.err(&format!("attribute {a:?} is misplaced"))),
            None => Ok(()),
        }
    }

    /// The argument of `kind`, evaluated once the module's constants are known.
    fn parse_int_attr(&mut self, kind: WgslIntAttr) -> Result<WgslAttr, GpuError> {
        self.expect(&WgslTokKind::LParen, "'('")?;
        let value = self.parse_expr()?;
        let _ = self.eat(&WgslTokKind::Comma);
        self.expect(&WgslTokKind::RParen, "')'")?;
        Ok(WgslAttr::Int(kind, value))
    }

    /// `(severity, rule)`: the rule and what its violations are.
    fn parse_diagnostic(&mut self) -> Result<(String, WgslSeverity), GpuError> {
        self.expect(&WgslTokKind::LParen, "'('")?;
        let severity = match self.expect_ident("diagnostic severity")?.as_str() {
            "error" => WgslSeverity::Error,
            "warning" => WgslSeverity::Warning,
            "info" => WgslSeverity::Info,
            "off" => WgslSeverity::Off,
            s => return Err(self.err(&format!("unknown diagnostic severity '{s}'"))),
        };
        self.expect(&WgslTokKind::Comma, "','")?;
        let mut rule = self.expect_ident("diagnostic rule")?;
        if self.eat(&WgslTokKind::Dot) {
            rule = format!("{rule}.{}", self.expect_ident("diagnostic rule")?);
        }
        let _ = self.eat(&WgslTokKind::Comma);
        self.expect(&WgslTokKind::RParen, "')'")?;
        Ok((rule, severity))
    }

    /// `const_assert expr;`, if one comes next.
    fn parse_const_assert(&mut self) -> Result<Option<WgslExpr>, GpuError> {
        if !self.eat(&WgslTokKind::KwConstAssert) {
            return Ok(None);
        }
        let cond = self.parse_expr()?;
        self.expect(&WgslTokKind::Semi, "';'")?;
        Ok(Some(cond))
    }

    fn parse_addr_space(&mut self) -> Result<WgslAddrSpace, GpuError> {
        let space = self.parse_addr_space_name()?;
        self.parse_access(space)
    }

    fn parse_addr_space_name(&mut self) -> Result<WgslAddrSpace, GpuError> {
        let name = self.expect_ident("address space")?;
        self.predeclared.insert(name.clone());
        Ok(match name.as_str() {
            "function" => WgslAddrSpace::Function,
            "private" => WgslAddrSpace::Private,
            "workgroup" => WgslAddrSpace::Workgroup,
            "uniform" => WgslAddrSpace::Uniform,
            "storage" => WgslAddrSpace::Storage { read_write: false },
            _ => return Err(self.err(&format!("unknown WGSL address space '{name}'"))),
        })
    }

    /// The optional last template argument of `space`: only storage has an access mode.
    fn parse_access(&mut self, space: WgslAddrSpace) -> Result<WgslAddrSpace, GpuError> {
        if !self.template_comma() || self.at_gt() {
            return Ok(space);
        }
        let access = self.expect_ident("access mode")?;
        self.predeclared.insert(access.clone());
        let _ = self.eat(&WgslTokKind::Comma);
        match (space, access.as_str()) {
            (WgslAddrSpace::Storage { .. }, "read") => Ok(WgslAddrSpace::Storage { read_write: false }),
            (WgslAddrSpace::Storage { .. }, "read_write") => Ok(WgslAddrSpace::Storage { read_write: true }),
            _ => Err(self.err(&format!("invalid access mode '{access}' for {space:?}"))),
        }
    }

    /// A `,` inside the innermost open template list, which half a `>>` may have closed.
    fn template_comma(&mut self) -> bool {
        !self.pending_gt && self.eat(&WgslTokKind::Comma)
    }

    fn at_gt(&self) -> bool {
        matches!(self.peek().kind, WgslTokKind::Gt | WgslTokKind::Shr)
    }

    fn parse_type(&mut self) -> Result<WgslTypeExpr, GpuError> {
        self.parse_type_in(false)
    }

    fn parse_type_in(&mut self, workgroup: bool) -> Result<WgslTypeExpr, GpuError> {
        self.budget.node()?;
        let name = self.expect_ident("type name")?;
        if !self.eat(&WgslTokKind::Lt) {
            if let Some(alias) = predeclared_alias(&name).and_then(|ty| type_expr(&ty, &[])) {
                return Ok(alias);
            }
            return Ok(match name.as_str() {
                s if s.starts_with("texture_depth") || s == "texture_external" => {
                    self.predeclared.insert(name.clone());
                    WgslTypeExpr::Texture { kind: name, arg0: None, arg1: None }
                }
                "sampler" | "sampler_comparison" => {
                    self.predeclared.insert(name.clone());
                    WgslTypeExpr::Named(name)
                }
                _ => {
                    if !workgroup { self.const_sized_names.insert(name.clone()); }
                    WgslTypeExpr::Named(name)
                }
            });
        }

        // Template arguments `<...>`: nested templates are nesting.
        self.budget.enter()?;
        self.predeclared.insert(name.clone());
        let res = match name.as_str() {
            "array" => {
                let elem = self.parse_type()?;
                let len = if self.template_comma() && !self.at_gt() {
                    // Stop before `>` / `>>` so the template closing delimiter is not parsed as a comparison/shift!
                    let e = self.parse_binary(crate::operators::ADDITIVE)?;
                    if !workgroup {
                        let mut names = Vec::new();
                        crate::wgsl_check::collect_wgsl_expr_idents(&e, &mut names);
                        self.const_length_names.extend(names.into_iter().map(str::to_owned));
                    }
                    let _ = self.eat(&WgslTokKind::Comma);
                    Some(Box::new(e))
                } else {
                    None
                };
                WgslTypeExpr::Array(Box::new(elem), len)
            }
            "ptr" => {
                let space = self.parse_addr_space_name()?;
                self.expect(&WgslTokKind::Comma, "','")?;
                let inner = self.parse_type_in(space == WgslAddrSpace::Workgroup)?;
                WgslTypeExpr::Ptr(self.parse_access(space)?, Box::new(inner))
            }
            s if s.starts_with("texture_storage") => {
                let fmt = self.expect_ident("storage texture format")?;
                self.expect(&WgslTokKind::Comma, "','")?;
                let acc = self.expect_ident("storage texture access")?;
                let _ = self.eat(&WgslTokKind::Comma);
                self.predeclared.extend([fmt.clone(), acc.clone()]);
                WgslTypeExpr::Texture {
                    kind: name,
                    arg0: Some(Box::new(WgslTypeExpr::Named(fmt))),
                    arg1: Some(acc),
                }
            }
            _ => {
                let inner = self.parse_type()?;
                let ty = if let Some(width) = vector_width(name.as_bytes()) {
                    WgslTypeExpr::Vec(width, Box::new(inner))
                } else if let Some((c, r)) = matrix_shape(name.as_bytes()) {
                    WgslTypeExpr::Mat(c, r, Box::new(inner))
                } else if name == "atomic" {
                    WgslTypeExpr::Atomic(Box::new(inner))
                } else if name.starts_with("texture_") {
                    WgslTypeExpr::Texture { kind: name, arg0: Some(Box::new(inner)), arg1: None }
                } else {
                    WgslTypeExpr::Named(name)
                };
                if !matches!(ty, WgslTypeExpr::Named(_)) {
                    let _ = self.template_comma();
                }
                ty
            }
        };
        self.expect_gt()?;
        self.budget.leave();
        Ok(res)
    }

    /// Consume `>`, splitting `>>` into two `>` when nested templates close together (`array<vec4<f32>>`).
    fn expect_gt(&mut self) -> Result<(), GpuError> {
        if self.pending_gt {
            self.pending_gt = false;
            return Ok(());
        }
        if self.eat(&WgslTokKind::Gt) {
            return Ok(());
        }
        if self.eat(&WgslTokKind::Shr) {
            self.pending_gt = true;
            return Ok(());
        }
        let s = self.span();
        Err(GpuError::ShaderCompile(format!(
            "WGSL line {}:{}: expected '>', found {:?}",
            s.line, s.col, self.peek().kind
        )))
    }

    fn parse_fn(&mut self, attrs: Vec<WgslAttr>, span: Span) -> Result<WgslFnDecl, GpuError> {
        self.budget.node()?;
        self.expect(&WgslTokKind::KwFn, "'fn'")?;
        let name = self.expect_ident("function name")?;
        self.expect(&WgslTokKind::LParen, "'('")?;
        let mut params = Vec::new();
        while !matches!(self.peek().kind, WgslTokKind::RParen | WgslTokKind::Eof) {
            let pattrs = self.parse_attrs()?;
            self.check_placement(&pattrs, is_io_attr)?;
            let pspan = self.span();
            let pname = self.expect_ident("parameter name")?;
            self.expect(&WgslTokKind::Colon, "':'")?;
            let pty = self.parse_type()?;
            params.push(WgslParam { attrs: pattrs, name: pname, ty: pty, span: pspan });
            if !self.eat(&WgslTokKind::Comma) {
                break;
            }
        }
        self.expect(&WgslTokKind::RParen, "')'")?;
        let (ret_attrs, ret_ty) = if self.eat(&WgslTokKind::Arrow) {
            let ra = self.parse_attrs()?;
            self.check_placement(&ra, is_io_attr)?;
            let rt = self.parse_type()?;
            (ra, Some(rt))
        } else {
            (Vec::new(), None)
        };
        let body = self.parse_block()?;
        Ok(WgslFnDecl { attrs, name, params, ret_attrs, ret_ty, body, span })
    }

    fn parse_block(&mut self) -> Result<Vec<WgslStmt>, GpuError> {
        self.blocks.enter()?;
        let outer = self.parse_diagnostics()?;
        self.expect(&WgslTokKind::LBrace, "'{'")?;
        let mut stmts = Vec::new();
        while !matches!(self.peek().kind, WgslTokKind::RBrace | WgslTokKind::Eof) {
            if self.eat(&WgslTokKind::Semi) {
                continue;
            }
            stmts.push(self.parse_stmt()?);
        }
        self.expect(&WgslTokKind::RBrace, "'}'")?;
        self.uniform_derivatives = outer;
        self.blocks.leave();
        Ok(stmts)
    }

    /// Applies the attributes a block or statement may have. `uniform_derivatives` before them,
    /// to be restored after it.
    fn parse_diagnostics(&mut self) -> Result<bool, GpuError> {
        let attrs = self.parse_attrs()?;
        self.check_placement(&attrs, is_diagnostic)?;
        Ok(self.apply_diagnostics(&attrs))
    }

    fn apply_diagnostics(&mut self, attrs: &[WgslAttr]) -> bool {
        let outer = self.uniform_derivatives;
        for a in attrs {
            match a {
                WgslAttr::Diagnostic(rule, severity) if rule == DERIVATIVES => self.uniform_derivatives = *severity == WgslSeverity::Error,
                _ => {}
            }
        }
        outer
    }

    fn parse_stmt(&mut self) -> Result<WgslStmt, GpuError> {
        self.budget.node()?;
        if self.peek().kind == WgslTokKind::At {
            let outer = self.parse_diagnostics()?;
            if !matches!(self.peek().kind, WgslTokKind::LBrace | WgslTokKind::KwIf | WgslTokKind::KwSwitch | WgslTokKind::KwFor
                | WgslTokKind::KwWhile | WgslTokKind::KwLoop)
            {
                return Err(self.err("an attribute on a statement that takes none"));
            }
            let s = self.parse_stmt()?;
            self.uniform_derivatives = outer;
            return Ok(s);
        }
        if let Some(e) = self.parse_const_assert()? {
            return Ok(WgslStmt::ConstAssert(e));
        }
        match self.peek().kind {
            WgslTokKind::LBrace => Ok(WgslStmt::Block(self.parse_block()?)),
            WgslTokKind::KwLet | WgslTokKind::KwConst | WgslTokKind::KwVar => {
                let s = self.parse_var_stmt()?;
                self.expect(&WgslTokKind::Semi, "';'")?;
                Ok(s)
            }
            WgslTokKind::KwIf => self.parse_if(),
            WgslTokKind::KwSwitch => self.parse_switch(),
            WgslTokKind::KwFor => self.parse_for(),
            WgslTokKind::KwWhile => {
                self.bump();
                let cond = self.parse_expr()?;
                let body = self.parse_block()?;
                Ok(WgslStmt::While { cond, body })
            }
            WgslTokKind::KwLoop => self.parse_loop(),
            WgslTokKind::KwBreak => { self.bump(); self.expect(&WgslTokKind::Semi, "';'")?; Ok(WgslStmt::Break) }
            WgslTokKind::KwContinue => { self.bump(); self.expect(&WgslTokKind::Semi, "';'")?; Ok(WgslStmt::Continue) }
            WgslTokKind::KwDiscard => { self.bump(); self.expect(&WgslTokKind::Semi, "';'")?; Ok(WgslStmt::Discard) }
            WgslTokKind::KwReturn => {
                self.bump();
                let val = if self.eat(&WgslTokKind::Semi) {
                    None
                } else {
                    let e = self.parse_expr()?;
                    self.expect(&WgslTokKind::Semi, "';'")?;
                    Some(e)
                };
                Ok(WgslStmt::Return(val))
            }
            _ => {
                let s = self.parse_simple_stmt()?;
                self.expect(&WgslTokKind::Semi, "';'")?;
                Ok(s)
            }
        }
    }

    fn parse_var_stmt(&mut self) -> Result<WgslStmt, GpuError> {
        match self.bump().kind {
            WgslTokKind::KwLet => {
                let name = self.expect_ident("let variable name")?;
                let ty = if self.eat(&WgslTokKind::Colon) { Some(self.parse_type()?) } else { None };
                self.expect(&WgslTokKind::Assign, "'='")?;
                let init = self.parse_expr()?;
                Ok(WgslStmt::Let { name, ty, init })
            }
            WgslTokKind::KwConst => {
                let name = self.expect_ident("const name")?;
                let ty = if self.eat(&WgslTokKind::Colon) { Some(self.parse_type()?) } else { None };
                self.expect(&WgslTokKind::Assign, "'='")?;
                let init = self.parse_expr()?;
                Ok(WgslStmt::Const { name, ty, init })
            }
            WgslTokKind::KwVar => {
                if self.eat(&WgslTokKind::Lt) {
                    if self.parse_addr_space()? != WgslAddrSpace::Function {
                        return Err(self.err("a function variable is in function memory"));
                    }
                    self.expect(&WgslTokKind::Gt, "'>'")?;
                }
                let name = self.expect_ident("var name")?;
                let ty = if self.eat(&WgslTokKind::Colon) { Some(self.parse_type()?) } else { None };
                let init = if self.eat(&WgslTokKind::Assign) { Some(self.parse_expr()?) } else { None };
                Ok(WgslStmt::Var { name, ty, init, store: None })
            }
            _ => unreachable!(),
        }
    }

    fn parse_simple_stmt(&mut self) -> Result<WgslStmt, GpuError> {
        if self.eat(&WgslTokKind::Underscore) {
            self.expect(&WgslTokKind::Assign, "'='")?;
            let rhs = self.parse_expr()?;
            return Ok(WgslStmt::PhonyAssign(rhs));
        }
        let lhs = self.parse_expr()?;
        if self.eat(&WgslTokKind::PlusPlus) {
            return Ok(WgslStmt::IncDec { target: lhs, is_inc: true });
        }
        if self.eat(&WgslTokKind::MinusMinus) {
            return Ok(WgslStmt::IncDec { target: lhs, is_inc: false });
        }
        if let Some(op) = self.peek().kind.assignment_operator() {
            self.bump();
            let rhs = self.parse_expr()?;
            Ok(WgslStmt::Assign { lhs, op, rhs })
        } else {
            Ok(WgslStmt::Expr(lhs))
        }
    }

    fn parse_if(&mut self) -> Result<WgslStmt, GpuError> {
        self.expect(&WgslTokKind::KwIf, "'if'")?;
        let cond = self.parse_expr()?;
        let then_body = self.parse_block()?;
        let else_body = if self.eat(&WgslTokKind::KwElse) {
            if matches!(self.peek().kind, WgslTokKind::KwIf) {
                self.blocks.enter()?;
                let next = self.parse_if()?;
                self.blocks.leave();
                vec![next]
            } else {
                self.parse_block()?
            }
        } else {
            Vec::new()
        };
        Ok(WgslStmt::If { cond, then_body, else_body })
    }

    fn parse_switch(&mut self) -> Result<WgslStmt, GpuError> {
        self.blocks.enter()?;
        self.expect(&WgslTokKind::KwSwitch, "'switch'")?;
        let expr = self.parse_expr()?;
        let outer = self.parse_diagnostics()?;
        self.expect(&WgslTokKind::LBrace, "'{'")?;
        let mut cases = Vec::new();
        while !matches!(self.peek().kind, WgslTokKind::RBrace | WgslTokKind::Eof) {
            let mut selectors = Vec::new();
            let mut is_default = false;
            if self.eat(&WgslTokKind::KwDefault) {
                is_default = true;
            } else if self.eat(&WgslTokKind::KwCase) {
                loop {
                    if self.eat(&WgslTokKind::KwDefault) {
                        is_default = true;
                    } else {
                        selectors.push(self.parse_expr()?);
                    }
                    if !self.eat(&WgslTokKind::Comma) {
                        break;
                    }
                    if matches!(self.peek().kind, WgslTokKind::Colon | WgslTokKind::LBrace) {
                        break;
                    }
                }
            } else {
                return Err(self.err("expected 'case' or 'default' in switch"));
            }
            let _ = self.eat(&WgslTokKind::Colon);
            let body = self.parse_block()?;
            cases.push(WgslSwitchCase { selectors, is_default, body });
        }
        self.expect(&WgslTokKind::RBrace, "'}'")?;
        self.uniform_derivatives = outer;
        self.blocks.leave();
        Ok(WgslStmt::Switch { expr, cases })
    }

    fn parse_for(&mut self) -> Result<WgslStmt, GpuError> {
        self.expect(&WgslTokKind::KwFor, "'for'")?;
        self.expect(&WgslTokKind::LParen, "'('")?;
        let init = if self.eat(&WgslTokKind::Semi) {
            None
        } else {
            let s = if matches!(self.peek().kind, WgslTokKind::KwLet | WgslTokKind::KwVar | WgslTokKind::KwConst) {
                self.parse_var_stmt()?
            } else {
                self.parse_simple_stmt()?
            };
            self.expect(&WgslTokKind::Semi, "';'")?;
            Some(Box::new(s))
        };
        let cond = if self.eat(&WgslTokKind::Semi) {
            None
        } else {
            let e = self.parse_expr()?;
            self.expect(&WgslTokKind::Semi, "';'")?;
            Some(e)
        };
        let update = if self.eat(&WgslTokKind::RParen) {
            None
        } else {
            let s = self.parse_simple_stmt()?;
            self.expect(&WgslTokKind::RParen, "')'")?;
            Some(Box::new(s))
        };
        let body = self.parse_block()?;
        Ok(WgslStmt::For { init, cond, update, body })
    }

    fn parse_loop(&mut self) -> Result<WgslStmt, GpuError> {
        self.blocks.enter()?;
        self.expect(&WgslTokKind::KwLoop, "'loop'")?;
        let outer = self.parse_diagnostics()?;
        self.expect(&WgslTokKind::LBrace, "'{'")?;
        let mut body = Vec::new();
        let mut continuing = Vec::new();
        let mut break_if = None;
        while !matches!(self.peek().kind, WgslTokKind::RBrace | WgslTokKind::Eof) {
            if self.eat(&WgslTokKind::Semi) {
                continue;
            }
            if self.eat(&WgslTokKind::KwContinuing) {
                let outer = self.parse_diagnostics()?;
                self.expect(&WgslTokKind::LBrace, "'{'")?;
                while !matches!(self.peek().kind, WgslTokKind::RBrace | WgslTokKind::Eof) {
                    if self.eat(&WgslTokKind::Semi) { continue; }
                    if matches!(self.peek().kind, WgslTokKind::KwBreak) && matches!(self.peek_at(1), WgslTokKind::KwIf) {
                        self.bump();
                        self.bump();
                        break_if = Some(self.parse_expr()?);
                        self.expect(&WgslTokKind::Semi, "';'")?;
                        break;
                    }
                    continuing.push(self.parse_stmt()?);
                }
                self.expect(&WgslTokKind::RBrace, "'}' ending the continuing block")?;
                self.uniform_derivatives = outer;
                break;
            } else {
                body.push(self.parse_stmt()?);
            }
        }
        self.expect(&WgslTokKind::RBrace, "'}'")?;
        self.uniform_derivatives = outer;
        self.blocks.leave();
        Ok(WgslStmt::Loop { body, continuing, break_if })
    }

    // --- Expressions ---

    fn parse_expr(&mut self) -> Result<WgslExpr, GpuError> {
        self.parse_binary(1)
    }

    /// Records `depth` as the tree depth of the expression being built. Operator and postfix
    /// chains grow a tree without nesting, so the tree is bounded here (eight times the nesting
    /// limit): evaluation, lowering and dropping the tree recurse over its depth.
    fn set_depth(&mut self, depth: usize) -> Result<(), GpuError> {
        let max = self.budget.max_depth.saturating_mul(8);
        if depth > max {
            return Err(self.err(&format!("WGSL expression tree deeper than {max} levels")));
        }
        self.expr_depth = depth;
        Ok(())
    }

    fn parse_binary(&mut self, min_prec: u8) -> Result<WgslExpr, GpuError> {
        let mut lhs = self.parse_unary()?;
        let mut depth = self.expr_depth;
        while let Some((prec, op)) = self.peek().kind.binary_operator() {
            if prec < min_prec {
                break;
            }
            self.bump();
            self.budget.node()?;
            let sp = lhs.span;
            let rhs = self.parse_binary(prec + 1)?;
            depth = 1 + depth.max(self.expr_depth);
            self.set_depth(depth)?;
            lhs = WgslExpr { kind: WgslExprKind::Binary(op, Box::new(lhs), Box::new(rhs)), span: sp };
        }
        self.expr_depth = depth;
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<WgslExpr, GpuError> {
        let sp = self.span();
        let op = match self.peek().kind {
            WgslTokKind::Minus => Some(WgslUnaryOp::Neg),
            WgslTokKind::Bang => Some(WgslUnaryOp::Not),
            WgslTokKind::Tilde => Some(WgslUnaryOp::BitNot),
            WgslTokKind::Star => Some(WgslUnaryOp::Deref),
            WgslTokKind::Amp => Some(WgslUnaryOp::AddrOf),
            _ => None,
        };
        if let Some(op) = op {
            self.bump();
            self.budget.enter()?;
            self.budget.node()?;
            let inner = self.parse_unary()?;
            self.budget.leave();
            self.set_depth(self.expr_depth + 1)?;
            Ok(WgslExpr { kind: WgslExprKind::Unary(op, Box::new(inner)), span: sp })
        } else {
            self.parse_postfix()
        }
    }

    fn parse_postfix(&mut self) -> Result<WgslExpr, GpuError> {
        let mut expr = self.parse_primary()?;
        let mut depth = self.expr_depth;
        loop {
            let sp = expr.span;
            if self.eat(&WgslTokKind::LBracket) {
                self.budget.node()?;
                self.budget.enter()?;
                let idx = self.parse_expr()?;
                self.expect(&WgslTokKind::RBracket, "']'")?;
                self.budget.leave();
                depth = 1 + depth.max(self.expr_depth);
                self.set_depth(depth)?;
                expr = WgslExpr { kind: WgslExprKind::Index(Box::new(expr), Box::new(idx)), span: sp };
            } else if self.eat(&WgslTokKind::Dot) {
                self.budget.node()?;
                let field = self.expect_ident("field or swizzle")?;
                depth += 1;
                self.set_depth(depth)?;
                expr = WgslExpr { kind: WgslExprKind::Field(Box::new(expr), field), span: sp };
            } else {
                break;
            }
        }
        self.expr_depth = depth;
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<WgslExpr, GpuError> {
        self.budget.node()?;
        self.expr_depth = 1;
        let sp = self.span();
        match self.peek().kind.clone() {
            WgslTokKind::BoolLit(b) => { self.bump(); Ok(WgslExpr { kind: WgslExprKind::BoolLit(b), span: sp }) }
            WgslTokKind::AbstractInt(v) => { self.bump(); Ok(WgslExpr { kind: WgslExprKind::AbstractInt(v), span: sp }) }
            WgslTokKind::I32Lit(v) => { self.bump(); Ok(WgslExpr { kind: WgslExprKind::I32Lit(v), span: sp }) }
            WgslTokKind::U32Lit(v) => { self.bump(); Ok(WgslExpr { kind: WgslExprKind::U32Lit(v), span: sp }) }
            WgslTokKind::AbstractFloat(v) => { self.bump(); Ok(WgslExpr { kind: WgslExprKind::AbstractFloat(v), span: sp }) }
            WgslTokKind::F32Lit(v) => { self.bump(); Ok(WgslExpr { kind: WgslExprKind::F32Lit(v), span: sp }) }
            WgslTokKind::F16Lit(v) => { self.bump(); Ok(WgslExpr { kind: WgslExprKind::F16Lit(v), span: sp }) }
            WgslTokKind::LParen => {
                self.budget.enter()?;
                self.bump();
                let inner = self.parse_expr()?;
                self.expect(&WgslTokKind::RParen, "')'")?;
                self.budget.leave();
                Ok(inner)
            }
            WgslTokKind::Ident(name) => {
                if name == "bitcast" && matches!(self.peek_at(1), WgslTokKind::Lt) {
                    self.predeclared.insert(name);
                    self.bump();
                    self.bump();
                    let ty = self.parse_type()?;
                    self.expect_gt()?;
                    self.expect(&WgslTokKind::LParen, "'('")?;
                    self.budget.enter()?;
                    let arg = self.parse_expr()?;
                    let _ = self.eat(&WgslTokKind::Comma);
                    self.expect(&WgslTokKind::RParen, "')'")?;
                    self.budget.leave();
                    self.set_depth(self.expr_depth + 1)?;
                    return Ok(WgslExpr { kind: WgslExprKind::Bitcast { ty, arg: Box::new(arg) }, span: sp });
                }
                if is_wgsl_template_type_head(&name) && matches!(self.peek_at(1), WgslTokKind::Lt) {
                    let ty = self.parse_type()?;
                    self.expect(&WgslTokKind::LParen, "'('")?;
                    let args = self.parse_arg_list()?;
                    self.set_depth(self.expr_depth + 1)?;
                    return Ok(WgslExpr { kind: WgslExprKind::TypeCall { ty, args }, span: sp });
                }
                self.bump();
                if self.eat(&WgslTokKind::LParen) {
                    if !self.uniform_derivatives { self.unchecked.insert(sp); }
                    let args = self.parse_arg_list()?;
                    self.set_depth(self.expr_depth + 1)?;
                    Ok(WgslExpr { kind: WgslExprKind::Call { callee: name, args }, span: sp })
                } else {
                    Ok(WgslExpr { kind: WgslExprKind::Ident(name), span: sp })
                }
            }
            _ => Err(self.err("expected WGSL expression")),
        }
    }

    fn parse_arg_list(&mut self) -> Result<Vec<WgslExpr>, GpuError> {
        // Nested calls are nesting: `f(g(h(..)))` is bounded like parentheses.
        self.budget.enter()?;
        let mut args = Vec::new();
        let mut depth = 0;
        while !matches!(self.peek().kind, WgslTokKind::RParen | WgslTokKind::Eof) {
            args.push(self.parse_expr()?);
            depth = depth.max(self.expr_depth);
            if !self.eat(&WgslTokKind::Comma) {
                break;
            }
        }
        self.expect(&WgslTokKind::RParen, "')'")?;
        self.budget.leave();
        self.expr_depth = depth;
        Ok(args)
    }
}

/// The one rule a shader is checked by that diagnostics control.
const DERIVATIVES: &str = "derivative_uniformity";

fn is_diagnostic(a: &WgslAttr) -> bool {
    matches!(a, WgslAttr::Diagnostic(..))
}

/// The attributes of an entry point's inputs and outputs.
fn is_io_attr(a: &WgslAttr) -> bool {
    matches!(a, WgslAttr::Builtin(..) | WgslAttr::Interpolate(..) | WgslAttr::Invariant | WgslAttr::Int(WgslIntAttr::Location, _))
}

fn is_wgsl_template_type_head(name: &str) -> bool {
    name == "array" || vector_width(name.as_bytes()).is_some() || matrix_shape(name.as_bytes()).is_some()
}
