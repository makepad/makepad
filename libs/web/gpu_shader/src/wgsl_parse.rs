#![forbid(unsafe_code)]

//! Recursive-descent parser for WGSL 1.0 with AST node and nesting-depth caps.

use makepad_web_types::GpuError;

use crate::glsl_ast::AstBudget;
use crate::glsl_lex::Span;
use crate::wgsl_ast::*;
use crate::wgsl_lex::{WgslTokKind, WgslToken};
use crate::ShaderCompileLimits;

pub fn parse_wgsl(tokens: &[WgslToken], limits: &ShaderCompileLimits) -> Result<WgslAst, GpuError> {
    let mut p = Parser {
        toks: tokens,
        pos: 0,
        pending_gt: false,
        budget: AstBudget::new(limits.max_ast_nodes, limits.max_nesting_depth),
        expr_depth: 0,
    };
    p.parse_module()
}

struct Parser<'a> {
    toks: &'a [WgslToken],
    pos: usize,
    pending_gt: bool,
    budget: AstBudget,
    /// The tree depth of the expression parsed last (see `set_depth`).
    expr_depth: usize,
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
        while !matches!(self.peek().kind, WgslTokKind::Eof) {
            if self.eat(&WgslTokKind::Semi) {
                continue;
            }
            if self.eat(&WgslTokKind::KwEnable) {
                loop {
                    let ext = self.expect_ident("extension name")?;
                    if ext == "f16" {
                        ast.enable_f16 = true;
                    }
                    if !self.eat(&WgslTokKind::Comma) {
                        break;
                    }
                }
                self.expect(&WgslTokKind::Semi, "';'")?;
                continue;
            }
            if self.eat(&WgslTokKind::KwDiagnostic) {
                self.skip_balanced_parens()?;
                self.expect(&WgslTokKind::Semi, "';'")?;
                continue;
            }
            if self.eat(&WgslTokKind::KwRequires) {
                while !matches!(self.peek().kind, WgslTokKind::Semi | WgslTokKind::Eof) {
                    self.bump();
                }
                self.expect(&WgslTokKind::Semi, "';'")?;
                continue;
            }

            let attrs = self.parse_attrs()?;
            let span = self.span();
            match self.peek().kind {
                WgslTokKind::KwAlias => {
                    self.bump();
                    let name = self.expect_ident("alias name")?;
                    self.expect(&WgslTokKind::Assign, "'='")?;
                    let ty = self.parse_type()?;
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
                        self.expect(&WgslTokKind::Gt, "'>'")?;
                        sp
                    } else {
                        WgslAddrSpace::Handle
                    };
                    let name = self.expect_ident("var name")?;
                    let ty = if self.eat(&WgslTokKind::Colon) { Some(self.parse_type()?) } else { None };
                    let init = if self.eat(&WgslTokKind::Assign) { Some(self.parse_expr()?) } else { None };
                    self.expect(&WgslTokKind::Semi, "';'")?;
                    ast.globals.push(WgslGlobalVar { attrs, space, name, ty, init, span });
                }
                WgslTokKind::KwFn => {
                    ast.functions.push(self.parse_fn(attrs, span)?);
                }
                _ => return Err(self.err("expected WGSL module-level declaration")),
            }
        }
        Ok(ast)
    }

    fn skip_balanced_parens(&mut self) -> Result<(), GpuError> {
        self.expect(&WgslTokKind::LParen, "'('")?;
        let mut depth = 1usize;
        while depth > 0 && !matches!(self.peek().kind, WgslTokKind::Eof) {
            match self.bump().kind {
                WgslTokKind::LParen => depth += 1,
                WgslTokKind::RParen => depth -= 1,
                _ => {}
            }
        }
        Ok(())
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
                "group" => {
                    self.expect(&WgslTokKind::LParen, "'('")?;
                    let n = self.parse_u32_lit()?;
                    let _ = self.eat(&WgslTokKind::Comma);
                    self.expect(&WgslTokKind::RParen, "')'")?;
                    WgslAttr::Group(n)
                }
                "binding" => {
                    self.expect(&WgslTokKind::LParen, "'('")?;
                    let n = self.parse_u32_lit()?;
                    let _ = self.eat(&WgslTokKind::Comma);
                    self.expect(&WgslTokKind::RParen, "')'")?;
                    WgslAttr::Binding(n)
                }
                "location" => {
                    self.expect(&WgslTokKind::LParen, "'('")?;
                    let n = self.parse_u32_lit()?;
                    let _ = self.eat(&WgslTokKind::Comma);
                    self.expect(&WgslTokKind::RParen, "')'")?;
                    WgslAttr::Location(n)
                }
                "align" => {
                    self.expect(&WgslTokKind::LParen, "'('")?;
                    let n = self.parse_u32_lit()?;
                    let _ = self.eat(&WgslTokKind::Comma);
                    self.expect(&WgslTokKind::RParen, "')'")?;
                    WgslAttr::Align(n)
                }
                "size" => {
                    self.expect(&WgslTokKind::LParen, "'('")?;
                    let n = self.parse_u32_lit()?;
                    let _ = self.eat(&WgslTokKind::Comma);
                    self.expect(&WgslTokKind::RParen, "')'")?;
                    WgslAttr::Size(n)
                }
                "id" => {
                    self.expect(&WgslTokKind::LParen, "'('")?;
                    let n = self.parse_u32_lit()?;
                    let _ = self.eat(&WgslTokKind::Comma);
                    self.expect(&WgslTokKind::RParen, "')'")?;
                    WgslAttr::Id(n)
                }
                "builtin" => {
                    self.expect(&WgslTokKind::LParen, "'('")?;
                    let bi = self.expect_ident("builtin name")?;
                    let _ = self.eat(&WgslTokKind::Comma);
                    self.expect(&WgslTokKind::RParen, "')'")?;
                    WgslAttr::Builtin(bi)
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
                _ => {
                    if matches!(self.peek().kind, WgslTokKind::LParen) {
                        self.skip_balanced_parens()?;
                    }
                    WgslAttr::Other(name)
                }
            };
            attrs.push(attr);
        }
        Ok(attrs)
    }

    fn parse_u32_lit(&mut self) -> Result<u32, GpuError> {
        match self.peek().kind {
            WgslTokKind::AbstractInt(v) if v >= 0 => { self.bump(); Ok(v as u32) }
            WgslTokKind::U32Lit(v) => { self.bump(); Ok(v) }
            WgslTokKind::I32Lit(v) if v >= 0 => { self.bump(); Ok(v as u32) }
            _ => Err(self.err("expected unsigned integer literal in attribute")),
        }
    }

    fn parse_addr_space(&mut self) -> Result<WgslAddrSpace, GpuError> {
        let space_name = self.expect_ident("address space")?;
        let mut read_write = false;
        if self.eat(&WgslTokKind::Comma) {
            let acc = self.expect_ident("access mode")?;
            read_write = acc == "read_write" || acc == "write";
        }
        Ok(match space_name.as_str() {
            "function" => WgslAddrSpace::Function,
            "private" => WgslAddrSpace::Private,
            "workgroup" => WgslAddrSpace::Workgroup,
            "uniform" => WgslAddrSpace::Uniform,
            "storage" => WgslAddrSpace::Storage { read_write },
            _ => return Err(self.err(&format!("unknown WGSL address space '{space_name}'"))),
        })
    }

    fn parse_type(&mut self) -> Result<WgslTypeExpr, GpuError> {
        self.budget.node()?;
        let name = self.expect_ident("type name")?;
        if !self.eat(&WgslTokKind::Lt) {
            return Ok(match name.as_str() {
                "vec2f" => WgslTypeExpr::Vec(2, Box::new(WgslTypeExpr::Named("f32".into()))),
                "vec3f" => WgslTypeExpr::Vec(3, Box::new(WgslTypeExpr::Named("f32".into()))),
                "vec4f" => WgslTypeExpr::Vec(4, Box::new(WgslTypeExpr::Named("f32".into()))),
                "vec2h" => WgslTypeExpr::Vec(2, Box::new(WgslTypeExpr::Named("f16".into()))),
                "vec3h" => WgslTypeExpr::Vec(3, Box::new(WgslTypeExpr::Named("f16".into()))),
                "vec4h" => WgslTypeExpr::Vec(4, Box::new(WgslTypeExpr::Named("f16".into()))),
                "vec2i" => WgslTypeExpr::Vec(2, Box::new(WgslTypeExpr::Named("i32".into()))),
                "vec3i" => WgslTypeExpr::Vec(3, Box::new(WgslTypeExpr::Named("i32".into()))),
                "vec4i" => WgslTypeExpr::Vec(4, Box::new(WgslTypeExpr::Named("i32".into()))),
                "vec2u" => WgslTypeExpr::Vec(2, Box::new(WgslTypeExpr::Named("u32".into()))),
                "vec3u" => WgslTypeExpr::Vec(3, Box::new(WgslTypeExpr::Named("u32".into()))),
                "vec4u" => WgslTypeExpr::Vec(4, Box::new(WgslTypeExpr::Named("u32".into()))),
                "mat2x2f" => WgslTypeExpr::Mat(2, 2, Box::new(WgslTypeExpr::Named("f32".into()))),
                "mat2x3f" => WgslTypeExpr::Mat(2, 3, Box::new(WgslTypeExpr::Named("f32".into()))),
                "mat2x4f" => WgslTypeExpr::Mat(2, 4, Box::new(WgslTypeExpr::Named("f32".into()))),
                "mat3x2f" => WgslTypeExpr::Mat(3, 2, Box::new(WgslTypeExpr::Named("f32".into()))),
                "mat3x3f" => WgslTypeExpr::Mat(3, 3, Box::new(WgslTypeExpr::Named("f32".into()))),
                "mat3x4f" => WgslTypeExpr::Mat(3, 4, Box::new(WgslTypeExpr::Named("f32".into()))),
                "mat4x2f" => WgslTypeExpr::Mat(4, 2, Box::new(WgslTypeExpr::Named("f32".into()))),
                "mat4x3f" => WgslTypeExpr::Mat(4, 3, Box::new(WgslTypeExpr::Named("f32".into()))),
                "mat4x4f" => WgslTypeExpr::Mat(4, 4, Box::new(WgslTypeExpr::Named("f32".into()))),
                "mat2x2h" => WgslTypeExpr::Mat(2, 2, Box::new(WgslTypeExpr::Named("f16".into()))),
                "mat3x3h" => WgslTypeExpr::Mat(3, 3, Box::new(WgslTypeExpr::Named("f16".into()))),
                "mat4x4h" => WgslTypeExpr::Mat(4, 4, Box::new(WgslTypeExpr::Named("f16".into()))),
                s if s.starts_with("texture_depth") => WgslTypeExpr::Texture { kind: name, arg0: None, arg1: None },
                _ => WgslTypeExpr::Named(name),
            });
        }

        // Template arguments `<...>`: nested templates are nesting.
        self.budget.enter()?;
        let res = match name.as_str() {
            "vec2" | "vec3" | "vec4" => {
                let n = name.as_bytes()[3] - b'0';
                let inner = self.parse_type()?;
                let _ = self.eat(&WgslTokKind::Comma);
                WgslTypeExpr::Vec(n, Box::new(inner))
            }
            "mat2x2" | "mat2x3" | "mat2x4" | "mat3x2" | "mat3x3" | "mat3x4" | "mat4x2" | "mat4x3" | "mat4x4" => {
                let c = name.as_bytes()[3] - b'0';
                let r = name.as_bytes()[5] - b'0';
                let inner = self.parse_type()?;
                let _ = self.eat(&WgslTokKind::Comma);
                WgslTypeExpr::Mat(c, r, Box::new(inner))
            }
            "array" => {
                let elem = self.parse_type()?;
                let len = if self.eat(&WgslTokKind::Comma) && !matches!(self.peek().kind, WgslTokKind::Gt | WgslTokKind::Shr) {
                    // Stop before `>` / `>>` so the template closing delimiter is not parsed as a comparison/shift!
                    let e = self.parse_binary(9)?;
                    let _ = self.eat(&WgslTokKind::Comma);
                    Some(Box::new(e))
                } else {
                    None
                };
                WgslTypeExpr::Array(Box::new(elem), len)
            }
            "atomic" => {
                let inner = self.parse_type()?;
                WgslTypeExpr::Atomic(Box::new(inner))
            }
            "ptr" => {
                let space_name = self.expect_ident("ptr address space")?;
                self.expect(&WgslTokKind::Comma, "','")?;
                let inner = self.parse_type()?;
                let mut read_write = false;
                if self.eat(&WgslTokKind::Comma) && !matches!(self.peek().kind, WgslTokKind::Gt | WgslTokKind::Shr) {
                    let acc = self.expect_ident("ptr access mode")?;
                    read_write = acc == "read_write" || acc == "write";
                }
                let space = match space_name.as_str() {
                    "function" => WgslAddrSpace::Function,
                    "private" => WgslAddrSpace::Private,
                    "workgroup" => WgslAddrSpace::Workgroup,
                    "uniform" => WgslAddrSpace::Uniform,
                    "storage" => WgslAddrSpace::Storage { read_write },
                    _ => WgslAddrSpace::Function,
                };
                WgslTypeExpr::Ptr(space, Box::new(inner))
            }
            s if s.starts_with("texture_storage") => {
                let fmt = self.expect_ident("storage texture format")?;
                self.expect(&WgslTokKind::Comma, "','")?;
                let acc = self.expect_ident("storage texture access")?;
                WgslTypeExpr::Texture {
                    kind: name,
                    arg0: Some(Box::new(WgslTypeExpr::Named(fmt))),
                    arg1: Some(acc),
                }
            }
            s if s.starts_with("texture_") => {
                let sampled = self.parse_type()?;
                WgslTypeExpr::Texture { kind: name, arg0: Some(Box::new(sampled)), arg1: None }
            }
            _ => {
                let _ = self.parse_type()?;
                WgslTypeExpr::Named(name)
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
            let rt = self.parse_type()?;
            (ra, Some(rt))
        } else {
            (Vec::new(), None)
        };
        let body = self.parse_block()?;
        Ok(WgslFnDecl { attrs, name, params, ret_attrs, ret_ty, body, span })
    }

    fn parse_block(&mut self) -> Result<Vec<WgslStmt>, GpuError> {
        self.budget.enter()?;
        self.expect(&WgslTokKind::LBrace, "'{'")?;
        let mut stmts = Vec::new();
        while !matches!(self.peek().kind, WgslTokKind::RBrace | WgslTokKind::Eof) {
            if self.eat(&WgslTokKind::Semi) {
                continue;
            }
            stmts.push(self.parse_stmt()?);
        }
        self.expect(&WgslTokKind::RBrace, "'}'")?;
        self.budget.leave();
        Ok(stmts)
    }

    fn parse_stmt(&mut self) -> Result<WgslStmt, GpuError> {
        self.budget.node()?;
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
                self.budget.enter()?;
                self.bump();
                let cond = self.parse_expr()?;
                let body = self.parse_block()?;
                self.budget.leave();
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
                    let _ = self.parse_addr_space()?;
                    self.expect(&WgslTokKind::Gt, "'>'")?;
                }
                let name = self.expect_ident("var name")?;
                let ty = if self.eat(&WgslTokKind::Colon) { Some(self.parse_type()?) } else { None };
                let init = if self.eat(&WgslTokKind::Assign) { Some(self.parse_expr()?) } else { None };
                Ok(WgslStmt::Var { name, ty, init })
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
        let op = match self.peek().kind {
            WgslTokKind::Assign => Some(WgslAssignOp::Assign),
            WgslTokKind::PlusAssign => Some(WgslAssignOp::Add),
            WgslTokKind::MinusAssign => Some(WgslAssignOp::Sub),
            WgslTokKind::StarAssign => Some(WgslAssignOp::Mul),
            WgslTokKind::SlashAssign => Some(WgslAssignOp::Div),
            WgslTokKind::PercentAssign => Some(WgslAssignOp::Rem),
            WgslTokKind::AmpAssign => Some(WgslAssignOp::BitAnd),
            WgslTokKind::PipeAssign => Some(WgslAssignOp::BitOr),
            WgslTokKind::CaretAssign => Some(WgslAssignOp::BitXor),
            WgslTokKind::ShlAssign => Some(WgslAssignOp::Shl),
            WgslTokKind::ShrAssign => Some(WgslAssignOp::Shr),
            _ => None,
        };
        if let Some(op) = op {
            self.bump();
            let rhs = self.parse_expr()?;
            Ok(WgslStmt::Assign { lhs, op, rhs })
        } else {
            Ok(WgslStmt::Expr(lhs))
        }
    }

    fn parse_if(&mut self) -> Result<WgslStmt, GpuError> {
        self.budget.enter()?;
        self.expect(&WgslTokKind::KwIf, "'if'")?;
        let cond = self.parse_expr()?;
        let then_body = self.parse_block()?;
        let else_body = if self.eat(&WgslTokKind::KwElse) {
            if matches!(self.peek().kind, WgslTokKind::KwIf) {
                vec![self.parse_if()?]
            } else {
                self.parse_block()?
            }
        } else {
            Vec::new()
        };
        self.budget.leave();
        Ok(WgslStmt::If { cond, then_body, else_body })
    }

    fn parse_switch(&mut self) -> Result<WgslStmt, GpuError> {
        self.budget.enter()?;
        self.expect(&WgslTokKind::KwSwitch, "'switch'")?;
        let expr = self.parse_expr()?;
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
        self.budget.leave();
        Ok(WgslStmt::Switch { expr, cases })
    }

    fn parse_for(&mut self) -> Result<WgslStmt, GpuError> {
        self.budget.enter()?;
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
        self.budget.leave();
        Ok(WgslStmt::For { init, cond, update, body })
    }

    fn parse_loop(&mut self) -> Result<WgslStmt, GpuError> {
        self.budget.enter()?;
        self.expect(&WgslTokKind::KwLoop, "'loop'")?;
        self.expect(&WgslTokKind::LBrace, "'{'")?;
        let mut body = Vec::new();
        let mut continuing = Vec::new();
        let mut break_if = None;
        while !matches!(self.peek().kind, WgslTokKind::RBrace | WgslTokKind::Eof) {
            if self.eat(&WgslTokKind::Semi) {
                continue;
            }
            if self.eat(&WgslTokKind::KwContinuing) {
                self.expect(&WgslTokKind::LBrace, "'{'")?;
                while !matches!(self.peek().kind, WgslTokKind::RBrace | WgslTokKind::Eof) {
                    if self.eat(&WgslTokKind::Semi) { continue; }
                    if matches!(self.peek().kind, WgslTokKind::KwBreak) && matches!(self.peek_at(1), WgslTokKind::KwIf) {
                        self.bump();
                        self.bump();
                        break_if = Some(self.parse_expr()?);
                        self.expect(&WgslTokKind::Semi, "';'")?;
                    } else {
                        continuing.push(self.parse_stmt()?);
                    }
                }
                self.expect(&WgslTokKind::RBrace, "'}'")?;
            } else {
                body.push(self.parse_stmt()?);
            }
        }
        self.expect(&WgslTokKind::RBrace, "'}'")?;
        self.budget.leave();
        Ok(WgslStmt::Loop { body, continuing, break_if })
    }

    // --- Expressions ---

    fn parse_expr(&mut self) -> Result<WgslExpr, GpuError> {
        self.parse_binary(1)
    }

    fn binop_info(k: &WgslTokKind) -> Option<(u8, WgslBinOp)> {
        Some(match k {
            WgslTokKind::OrOr => (1, WgslBinOp::Or),
            WgslTokKind::AndAnd => (2, WgslBinOp::And),
            WgslTokKind::Pipe => (3, WgslBinOp::BitOr),
            WgslTokKind::Caret => (4, WgslBinOp::BitXor),
            WgslTokKind::Amp => (5, WgslBinOp::BitAnd),
            WgslTokKind::EqEq => (6, WgslBinOp::Eq),
            WgslTokKind::BangEq => (6, WgslBinOp::Ne),
            WgslTokKind::Lt => (7, WgslBinOp::Lt),
            WgslTokKind::Le => (7, WgslBinOp::Le),
            WgslTokKind::Gt => (7, WgslBinOp::Gt),
            WgslTokKind::Ge => (7, WgslBinOp::Ge),
            WgslTokKind::Shl => (8, WgslBinOp::Shl),
            WgslTokKind::Shr => (8, WgslBinOp::Shr),
            WgslTokKind::Plus => (9, WgslBinOp::Add),
            WgslTokKind::Minus => (9, WgslBinOp::Sub),
            WgslTokKind::Star => (10, WgslBinOp::Mul),
            WgslTokKind::Slash => (10, WgslBinOp::Div),
            WgslTokKind::Percent => (10, WgslBinOp::Rem),
            _ => return None,
        })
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
        while let Some((prec, op)) = Self::binop_info(&self.peek().kind) {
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

fn is_wgsl_template_type_head(name: &str) -> bool {
    matches!(
        name,
        "vec2" | "vec3" | "vec4"
            | "mat2x2" | "mat2x3" | "mat2x4"
            | "mat3x2" | "mat3x3" | "mat3x4"
            | "mat4x2" | "mat4x3" | "mat4x4"
            | "array"
    )
}
