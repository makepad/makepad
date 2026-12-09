#![forbid(unsafe_code)]

//! Recursive-descent parser for GLSL ES 1.00 and GLSL ES 3.00 with AST node and
//! nesting-depth budget enforcement.

use std::collections::HashSet;

use makepad_web_types::GpuError;

use crate::glsl_ast::*;
use crate::glsl_lex::{GlslTokKind, GlslToken, Span};
use crate::ShaderCompileLimits;

pub fn parse_glsl(tokens: &[GlslToken], limits: &ShaderCompileLimits) -> Result<GlslUnit, GpuError> {
    let mut p = Parser {
        toks: tokens,
        pos: 0,
        structs: HashSet::new(),
        budget: AstBudget::new(limits.max_ast_nodes, limits.max_nesting_depth),
    };
    p.parse_unit()
}

struct Parser<'a> {
    toks: &'a [GlslToken],
    pos: usize,
    structs: HashSet<String>,
    budget: AstBudget,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> &GlslToken {
        self.toks.get(self.pos).unwrap_or_else(|| self.toks.last().unwrap())
    }

    fn peek_at(&self, offset: usize) -> &GlslTokKind {
        self.toks
            .get(self.pos + offset)
            .map(|t| &t.kind)
            .unwrap_or(&GlslTokKind::Eof)
    }

    fn span(&self) -> Span {
        self.peek().span
    }

    fn bump(&mut self) -> GlslToken {
        let t = self.peek().clone();
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
        t
    }

    fn eat(&mut self, k: &GlslTokKind) -> bool {
        if &self.peek().kind == k {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, k: &GlslTokKind, what: &str) -> Result<(), GpuError> {
        if self.eat(k) {
            Ok(())
        } else {
            let s = self.span();
            Err(GpuError::ShaderCompile(format!(
                "GLSL line {}:{}: expected {what}, found {:?}",
                s.line, s.col, self.peek().kind
            )))
        }
    }

    fn expect_ident(&mut self, what: &str) -> Result<String, GpuError> {
        match self.peek().kind.clone() {
            GlslTokKind::Ident(s) => {
                self.bump();
                Ok(s)
            }
            _ => {
                let sp = self.span();
                Err(GpuError::ShaderCompile(format!(
                    "GLSL line {}:{}: expected {what}, found {:?}",
                    sp.line, sp.col, self.peek().kind
                )))
            }
        }
    }

    fn err(&self, msg: &str) -> GpuError {
        let s = self.span();
        GpuError::ShaderCompile(format!("GLSL line {}:{}: {msg}", s.line, s.col))
    }

    fn parse_unit(&mut self) -> Result<GlslUnit, GpuError> {
        let mut decls = Vec::new();
        while !matches!(self.peek().kind, GlslTokKind::Eof) {
            if self.eat(&GlslTokKind::Semi) {
                continue;
            }
            self.parse_top_decl(&mut decls)?;
        }
        Ok(GlslUnit { decls })
    }

    fn parse_top_decl(&mut self, out: &mut Vec<GlslDecl>) -> Result<(), GpuError> {
        self.budget.node()?;
        if self.eat(&GlslTokKind::KwPrecision) {
            self.skip_precision_qual();
            let _ = self.parse_base_type()?;
            self.expect(&GlslTokKind::Semi, "';'")?;
            out.push(GlslDecl::Precision);
            return Ok(());
        }
        // Standalone `invariant gl_Position;`
        if matches!(self.peek().kind, GlslTokKind::KwInvariant)
            && matches!(self.peek_at(1), GlslTokKind::Ident(_))
            && matches!(self.peek_at(2), GlslTokKind::Semi)
        {
            self.bump();
            self.bump();
            self.bump();
            return Ok(());
        }

        let span = self.span();
        let quals = self.parse_qualifiers()?;

        // Check for uniform interface block: `[layout(...)] uniform BlockName { ... } [inst];`
        if quals.storage == GlslStorage::Uniform
            && matches!(self.peek().kind, GlslTokKind::Ident(_))
            && matches!(self.peek_at(1), GlslTokKind::LBrace)
        {
            let block = self.parse_uniform_block(quals, span)?;
            out.push(GlslDecl::UniformBlock(block));
            return Ok(());
        }

        // Check for `struct Name { ... } [var ...];`
        if self.eat(&GlslTokKind::KwStruct) {
            let sdef = self.parse_struct_def(span)?;
            let sname = sdef.name.clone();
            out.push(GlslDecl::StructDef(sdef));
            if self.eat(&GlslTokKind::Semi) {
                return Ok(());
            }
            let ty = GlslTypeSpec { base: GlslBaseType::Struct(sname), array_len: None, unsized_array: false };
            let vars = self.parse_var_declarators(quals, ty)?;
            for v in vars {
                out.push(GlslDecl::GlobalVar(v));
            }
            return Ok(());
        }

        let ty = self.parse_type_spec()?;
        // Could be a function declaration/definition or global variable(s).
        if matches!(self.peek().kind, GlslTokKind::Ident(_)) && matches!(self.peek_at(1), GlslTokKind::LParen) {
            let func = self.parse_function(ty, span)?;
            out.push(GlslDecl::Function(func));
            return Ok(());
        }

        let vars = self.parse_var_declarators(quals, ty)?;
        for v in vars {
            out.push(GlslDecl::GlobalVar(v));
        }
        Ok(())
    }

    fn parse_qualifiers(&mut self) -> Result<GlslQualifiers, GpuError> {
        let mut q = GlslQualifiers::default();
        loop {
            match &self.peek().kind {
                GlslTokKind::KwConst => { self.bump(); q.is_const = true; }
                GlslTokKind::KwUniform => { self.bump(); q.storage = GlslStorage::Uniform; }
                GlslTokKind::KwAttribute => { self.bump(); q.storage = GlslStorage::Attribute; }
                GlslTokKind::KwVarying => { self.bump(); q.storage = GlslStorage::Varying; }
                GlslTokKind::KwIn => { self.bump(); q.storage = GlslStorage::In; }
                GlslTokKind::KwOut => { self.bump(); q.storage = GlslStorage::Out; }
                GlslTokKind::KwFlat => { self.bump(); q.interp = GlslInterpQual::Flat; }
                GlslTokKind::KwSmooth => { self.bump(); q.interp = GlslInterpQual::Smooth; }
                GlslTokKind::KwCentroid | GlslTokKind::KwInvariant
                | GlslTokKind::KwLowp | GlslTokKind::KwMediump | GlslTokKind::KwHighp => {
                    self.bump();
                }
                GlslTokKind::KwLayout => {
                    self.bump();
                    self.expect(&GlslTokKind::LParen, "'('")?;
                    while !matches!(self.peek().kind, GlslTokKind::RParen | GlslTokKind::Eof) {
                        let key = self.expect_ident("layout qualifier")?;
                        if self.eat(&GlslTokKind::Assign) {
                            let val = self.parse_layout_int()?;
                            match key.as_str() {
                                "location" => q.location = Some(val),
                                "binding" => q.binding = Some(val),
                                _ => {}
                            }
                        } else if key == "std140" {
                            q.std140 = true;
                        }
                        if !self.eat(&GlslTokKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&GlslTokKind::RParen, "')'")?;
                }
                _ => break,
            }
        }
        Ok(q)
    }

    fn parse_layout_int(&mut self) -> Result<u32, GpuError> {
        match self.peek().kind {
            GlslTokKind::IntLit(v) if v >= 0 => { self.bump(); Ok(v as u32) }
            GlslTokKind::UintLit(v) => { self.bump(); Ok(v as u32) }
            _ => Err(self.err("expected non-negative integer in layout qualifier")),
        }
    }

    fn skip_precision_qual(&mut self) {
        while matches!(
            self.peek().kind,
            GlslTokKind::KwLowp | GlslTokKind::KwMediump | GlslTokKind::KwHighp
        ) {
            self.bump();
        }
    }

    fn parse_base_type(&mut self) -> Result<GlslBaseType, GpuError> {
        self.skip_precision_qual();
        match self.peek().kind.clone() {
            GlslTokKind::KwVoid => { self.bump(); Ok(GlslBaseType::Void) }
            GlslTokKind::Ident(s) => {
                if let Some(bt) = GlslBaseType::from_builtin_name(&s) {
                    self.bump();
                    Ok(bt)
                } else if self.structs.contains(&s) {
                    self.bump();
                    Ok(GlslBaseType::Struct(s))
                } else {
                    Err(self.err(&format!("unknown type '{s}'")))
                }
            }
            _ => Err(self.err("expected type specifier")),
        }
    }

    fn parse_type_spec(&mut self) -> Result<GlslTypeSpec, GpuError> {
        let base = self.parse_base_type()?;
        let (array_len, unsized_array) = self.parse_opt_array_dim()?;
        Ok(GlslTypeSpec { base, array_len, unsized_array })
    }

    fn parse_opt_array_dim(&mut self) -> Result<(Option<Box<GlslExpr>>, bool), GpuError> {
        if !self.eat(&GlslTokKind::LBracket) {
            return Ok((None, false));
        }
        if self.eat(&GlslTokKind::RBracket) {
            return Ok((None, true));
        }
        let e = self.parse_expr()?;
        self.expect(&GlslTokKind::RBracket, "']'")?;
        Ok((Some(Box::new(e)), false))
    }

    fn parse_struct_def(&mut self, span: Span) -> Result<GlslStructDef, GpuError> {
        let name = self.expect_ident("struct name")?;
        self.expect(&GlslTokKind::LBrace, "'{'")?;
        let mut fields = Vec::new();
        while !matches!(self.peek().kind, GlslTokKind::RBrace | GlslTokKind::Eof) {
            let fspan = self.span();
            let _ = self.parse_qualifiers()?;
            let base_ty = self.parse_type_spec()?;
            loop {
                let fname = self.expect_ident("field name")?;
                let (arr, unsized_arr) = self.parse_opt_array_dim()?;
                let mut fty = base_ty.clone();
                if arr.is_some() || unsized_arr {
                    fty.array_len = arr;
                    fty.unsized_array = unsized_arr;
                }
                fields.push(GlslField { name: fname, ty: fty, span: fspan });
                if !self.eat(&GlslTokKind::Comma) {
                    break;
                }
            }
            self.expect(&GlslTokKind::Semi, "';'")?;
        }
        self.expect(&GlslTokKind::RBrace, "'}'")?;
        self.structs.insert(name.clone());
        Ok(GlslStructDef { name, fields, span })
    }

    fn parse_uniform_block(&mut self, quals: GlslQualifiers, span: Span) -> Result<GlslUniformBlock, GpuError> {
        let block_name = self.expect_ident("uniform block name")?;
        self.expect(&GlslTokKind::LBrace, "'{'")?;
        let mut fields = Vec::new();
        while !matches!(self.peek().kind, GlslTokKind::RBrace | GlslTokKind::Eof) {
            let fspan = self.span();
            let _ = self.parse_qualifiers()?;
            let base_ty = self.parse_type_spec()?;
            loop {
                let fname = self.expect_ident("uniform block field")?;
                let (arr, unsized_arr) = self.parse_opt_array_dim()?;
                let mut fty = base_ty.clone();
                if arr.is_some() || unsized_arr {
                    fty.array_len = arr;
                    fty.unsized_array = unsized_arr;
                }
                fields.push(GlslField { name: fname, ty: fty, span: fspan });
                if !self.eat(&GlslTokKind::Comma) {
                    break;
                }
            }
            self.expect(&GlslTokKind::Semi, "';'")?;
        }
        self.expect(&GlslTokKind::RBrace, "'}'")?;
        let mut instance_name = None;
        let mut array_len = None;
        if let GlslTokKind::Ident(inst) = self.peek().kind.clone() {
            self.bump();
            instance_name = Some(inst);
            if let (Some(e), _) = self.parse_opt_array_dim()? {
                array_len = Some(*e);
            }
        }
        self.expect(&GlslTokKind::Semi, "';'")?;
        Ok(GlslUniformBlock {
            block_name,
            instance_name,
            array_len,
            fields,
            binding: quals.binding,
            span,
        })
    }

    fn parse_var_declarators(
        &mut self,
        qualifiers: GlslQualifiers,
        base_ty: GlslTypeSpec,
    ) -> Result<Vec<GlslVarDecl>, GpuError> {
        let mut out = Vec::new();
        loop {
            self.budget.node()?;
            let span = self.span();
            let name = self.expect_ident("variable name")?;
            let (arr, unsized_arr) = self.parse_opt_array_dim()?;
            let mut ty = base_ty.clone();
            if arr.is_some() || unsized_arr {
                ty.array_len = arr;
                ty.unsized_array = unsized_arr;
            }
            let init = if self.eat(&GlslTokKind::Assign) {
                Some(self.parse_assign_expr()?)
            } else {
                None
            };
            out.push(GlslVarDecl { qualifiers, ty, name, init, span });
            if !self.eat(&GlslTokKind::Comma) {
                break;
            }
        }
        self.expect(&GlslTokKind::Semi, "';'")?;
        Ok(out)
    }

    fn parse_function(&mut self, ret: GlslTypeSpec, span: Span) -> Result<GlslFunction, GpuError> {
        let name = self.expect_ident("function name")?;
        self.expect(&GlslTokKind::LParen, "'('")?;
        let mut params = Vec::new();
        if !matches!(self.peek().kind, GlslTokKind::RParen) {
            if matches!(self.peek().kind, GlslTokKind::KwVoid) && matches!(self.peek_at(1), GlslTokKind::RParen) {
                self.bump();
            } else {
                loop {
                    let pspan = self.span();
                    let mut is_const = false;
                    let mut dir = GlslParamDir::In;
                    loop {
                        match self.peek().kind {
                            GlslTokKind::KwConst => { self.bump(); is_const = true; }
                            GlslTokKind::KwIn => { self.bump(); dir = GlslParamDir::In; }
                            GlslTokKind::KwOut => { self.bump(); dir = GlslParamDir::Out; }
                            GlslTokKind::KwInOut => { self.bump(); dir = GlslParamDir::InOut; }
                            GlslTokKind::KwLowp | GlslTokKind::KwMediump | GlslTokKind::KwHighp => { self.bump(); }
                            _ => break,
                        }
                    }
                    let mut pty = self.parse_type_spec()?;
                    let pname = if let GlslTokKind::Ident(s) = self.peek().kind.clone() {
                        self.bump();
                        let (arr, unsized_arr) = self.parse_opt_array_dim()?;
                        if arr.is_some() || unsized_arr {
                            pty.array_len = arr;
                            pty.unsized_array = unsized_arr;
                        }
                        s
                    } else {
                        String::new()
                    };
                    params.push(GlslParam { dir, is_const, ty: pty, name: pname, span: pspan });
                    if !self.eat(&GlslTokKind::Comma) {
                        break;
                    }
                }
            }
        }
        self.expect(&GlslTokKind::RParen, "')'")?;
        let body = if self.eat(&GlslTokKind::Semi) {
            None
        } else {
            Some(self.parse_block_stmts()?)
        };
        Ok(GlslFunction { ret, name, params, body, span })
    }

    fn parse_block_stmts(&mut self) -> Result<Vec<GlslStmt>, GpuError> {
        self.budget.enter()?;
        self.expect(&GlslTokKind::LBrace, "'{'")?;
        let mut stmts = Vec::new();
        while !matches!(self.peek().kind, GlslTokKind::RBrace | GlslTokKind::Eof) {
            stmts.push(self.parse_stmt()?);
        }
        self.expect(&GlslTokKind::RBrace, "'}'")?;
        self.budget.leave();
        Ok(stmts)
    }

    fn looks_like_local_decl(&self) -> bool {
        let mut k = 0usize;
        while matches!(
            self.peek_at(k),
            GlslTokKind::KwConst | GlslTokKind::KwLowp | GlslTokKind::KwMediump | GlslTokKind::KwHighp
        ) {
            k += 1;
        }
        let is_ty = match self.peek_at(k) {
            GlslTokKind::Ident(s) => GlslBaseType::from_builtin_name(s).is_some() || self.structs.contains(s),
            _ => false,
        };
        if !is_ty {
            return false;
        }
        k += 1;
        // Skip optional `[expr]` on type (`float[4] a;`)
        if matches!(self.peek_at(k), GlslTokKind::LBracket) {
            let mut d = 1usize;
            k += 1;
            while d > 0 && !matches!(self.peek_at(k), GlslTokKind::Eof) {
                if matches!(self.peek_at(k), GlslTokKind::LBracket) { d += 1; }
                else if matches!(self.peek_at(k), GlslTokKind::RBracket) { d -= 1; }
                k += 1;
            }
        }
        matches!(self.peek_at(k), GlslTokKind::Ident(_))
    }

    fn parse_stmt(&mut self) -> Result<GlslStmt, GpuError> {
        self.budget.node()?;
        match self.peek().kind {
            GlslTokKind::LBrace => Ok(GlslStmt::Block(self.parse_block_stmts()?)),
            GlslTokKind::Semi => { self.bump(); Ok(GlslStmt::Empty) }
            GlslTokKind::KwIf => {
                self.budget.enter()?;
                self.bump();
                self.expect(&GlslTokKind::LParen, "'('")?;
                let cond = self.parse_expr()?;
                self.expect(&GlslTokKind::RParen, "')'")?;
                let then_br = Box::new(self.parse_stmt()?);
                let else_br = if self.eat(&GlslTokKind::KwElse) {
                    Some(Box::new(self.parse_stmt()?))
                } else {
                    None
                };
                self.budget.leave();
                Ok(GlslStmt::If { cond, then_br, else_br })
            }
            GlslTokKind::KwFor => {
                self.budget.enter()?;
                self.bump();
                self.expect(&GlslTokKind::LParen, "'('")?;
                let init = if self.eat(&GlslTokKind::Semi) {
                    None
                } else if self.looks_like_local_decl() {
                    let quals = self.parse_qualifiers()?;
                    let ty = self.parse_type_spec()?;
                    Some(Box::new(GlslStmt::VarDecl(self.parse_var_declarators(quals, ty)?)))
                } else {
                    let e = self.parse_expr()?;
                    self.expect(&GlslTokKind::Semi, "';'")?;
                    Some(Box::new(GlslStmt::Expr(e)))
                };
                let cond = if self.eat(&GlslTokKind::Semi) {
                    None
                } else {
                    let e = self.parse_expr()?;
                    self.expect(&GlslTokKind::Semi, "';'")?;
                    Some(e)
                };
                let step = if self.eat(&GlslTokKind::RParen) {
                    None
                } else {
                    let e = self.parse_expr()?;
                    self.expect(&GlslTokKind::RParen, "')'")?;
                    Some(e)
                };
                let body = Box::new(self.parse_stmt()?);
                self.budget.leave();
                Ok(GlslStmt::For { init, cond, step, body })
            }
            GlslTokKind::KwWhile => {
                self.budget.enter()?;
                self.bump();
                self.expect(&GlslTokKind::LParen, "'('")?;
                let cond = self.parse_expr()?;
                self.expect(&GlslTokKind::RParen, "')'")?;
                let body = Box::new(self.parse_stmt()?);
                self.budget.leave();
                Ok(GlslStmt::While { cond, body })
            }
            GlslTokKind::KwDo => {
                self.budget.enter()?;
                self.bump();
                let body = Box::new(self.parse_stmt()?);
                self.expect(&GlslTokKind::KwWhile, "'while'")?;
                self.expect(&GlslTokKind::LParen, "'('")?;
                let cond = self.parse_expr()?;
                self.expect(&GlslTokKind::RParen, "')'")?;
                self.expect(&GlslTokKind::Semi, "';'")?;
                self.budget.leave();
                Ok(GlslStmt::DoWhile { body, cond })
            }
            GlslTokKind::KwSwitch => {
                self.budget.enter()?;
                self.bump();
                self.expect(&GlslTokKind::LParen, "'('")?;
                let expr = self.parse_expr()?;
                self.expect(&GlslTokKind::RParen, "')'")?;
                self.expect(&GlslTokKind::LBrace, "'{'")?;
                let mut cases = Vec::new();
                while !matches!(self.peek().kind, GlslTokKind::RBrace | GlslTokKind::Eof) {
                    let label = if self.eat(&GlslTokKind::KwCase) {
                        let e = self.parse_expr()?;
                        self.expect(&GlslTokKind::Colon, "':'")?;
                        Some(e)
                    } else if self.eat(&GlslTokKind::KwDefault) {
                        self.expect(&GlslTokKind::Colon, "':'")?;
                        None
                    } else {
                        return Err(self.err("expected 'case' or 'default' in switch"));
                    };
                    let mut stmts = Vec::new();
                    while !matches!(
                        self.peek().kind,
                        GlslTokKind::KwCase | GlslTokKind::KwDefault | GlslTokKind::RBrace | GlslTokKind::Eof
                    ) {
                        stmts.push(self.parse_stmt()?);
                    }
                    cases.push(GlslSwitchCase { label, stmts });
                }
                self.expect(&GlslTokKind::RBrace, "'}'")?;
                self.budget.leave();
                Ok(GlslStmt::Switch { expr, cases })
            }
            GlslTokKind::KwBreak => { self.bump(); self.expect(&GlslTokKind::Semi, "';'")?; Ok(GlslStmt::Break) }
            GlslTokKind::KwContinue => { self.bump(); self.expect(&GlslTokKind::Semi, "';'")?; Ok(GlslStmt::Continue) }
            GlslTokKind::KwDiscard => { self.bump(); self.expect(&GlslTokKind::Semi, "';'")?; Ok(GlslStmt::Discard) }
            GlslTokKind::KwReturn => {
                self.bump();
                let val = if self.eat(&GlslTokKind::Semi) {
                    None
                } else {
                    let e = self.parse_expr()?;
                    self.expect(&GlslTokKind::Semi, "';'")?;
                    Some(e)
                };
                Ok(GlslStmt::Return(val))
            }
            _ if self.looks_like_local_decl() => {
                let quals = self.parse_qualifiers()?;
                let ty = self.parse_type_spec()?;
                Ok(GlslStmt::VarDecl(self.parse_var_declarators(quals, ty)?))
            }
            _ => {
                let e = self.parse_expr()?;
                self.expect(&GlslTokKind::Semi, "';'")?;
                Ok(GlslStmt::Expr(e))
            }
        }
    }

    // --- Expressions (precedence climbing) ---

    fn parse_expr(&mut self) -> Result<GlslExpr, GpuError> {
        let mut lhs = self.parse_assign_expr()?;
        while self.eat(&GlslTokKind::Comma) {
            self.budget.node()?;
            let sp = lhs.span;
            let rhs = self.parse_assign_expr()?;
            lhs = GlslExpr { kind: GlslExprKind::Comma(Box::new(lhs), Box::new(rhs)), span: sp };
        }
        Ok(lhs)
    }

    fn parse_assign_expr(&mut self) -> Result<GlslExpr, GpuError> {
        let lhs = self.parse_ternary()?;
        let op = match self.peek().kind {
            GlslTokKind::Assign => Some(GlslAssignOp::Assign),
            GlslTokKind::PlusAssign => Some(GlslAssignOp::Add),
            GlslTokKind::MinusAssign => Some(GlslAssignOp::Sub),
            GlslTokKind::StarAssign => Some(GlslAssignOp::Mul),
            GlslTokKind::SlashAssign => Some(GlslAssignOp::Div),
            GlslTokKind::PercentAssign => Some(GlslAssignOp::Rem),
            GlslTokKind::AmpAssign => Some(GlslAssignOp::BitAnd),
            GlslTokKind::PipeAssign => Some(GlslAssignOp::BitOr),
            GlslTokKind::CaretAssign => Some(GlslAssignOp::BitXor),
            GlslTokKind::ShlAssign => Some(GlslAssignOp::Shl),
            GlslTokKind::ShrAssign => Some(GlslAssignOp::Shr),
            _ => None,
        };
        if let Some(op) = op {
            self.bump();
            self.budget.node()?;
            let sp = lhs.span;
            let rhs = self.parse_assign_expr()?;
            Ok(GlslExpr { kind: GlslExprKind::Assign(op, Box::new(lhs), Box::new(rhs)), span: sp })
        } else {
            Ok(lhs)
        }
    }

    fn parse_ternary(&mut self) -> Result<GlslExpr, GpuError> {
        let cond = self.parse_binary(1)?;
        if self.eat(&GlslTokKind::Question) {
            self.budget.enter()?;
            self.budget.node()?;
            let sp = cond.span;
            let then_e = self.parse_expr()?;
            self.expect(&GlslTokKind::Colon, "':'")?;
            let else_e = self.parse_assign_expr()?;
            self.budget.leave();
            Ok(GlslExpr {
                kind: GlslExprKind::Ternary(Box::new(cond), Box::new(then_e), Box::new(else_e)),
                span: sp,
            })
        } else {
            Ok(cond)
        }
    }

    fn binop_info(kind: &GlslTokKind) -> Option<(u8, GlslBinOp)> {
        Some(match kind {
            GlslTokKind::OrOr => (1, GlslBinOp::Or),
            GlslTokKind::CaretCaret => (2, GlslBinOp::Xor),
            GlslTokKind::AndAnd => (3, GlslBinOp::And),
            GlslTokKind::Pipe => (4, GlslBinOp::BitOr),
            GlslTokKind::Caret => (5, GlslBinOp::BitXor),
            GlslTokKind::Amp => (6, GlslBinOp::BitAnd),
            GlslTokKind::EqEq => (7, GlslBinOp::Eq),
            GlslTokKind::BangEq => (7, GlslBinOp::Ne),
            GlslTokKind::Lt => (8, GlslBinOp::Lt),
            GlslTokKind::Le => (8, GlslBinOp::Le),
            GlslTokKind::Gt => (8, GlslBinOp::Gt),
            GlslTokKind::Ge => (8, GlslBinOp::Ge),
            GlslTokKind::Shl => (9, GlslBinOp::Shl),
            GlslTokKind::Shr => (9, GlslBinOp::Shr),
            GlslTokKind::Plus => (10, GlslBinOp::Add),
            GlslTokKind::Minus => (10, GlslBinOp::Sub),
            GlslTokKind::Star => (11, GlslBinOp::Mul),
            GlslTokKind::Slash => (11, GlslBinOp::Div),
            GlslTokKind::Percent => (11, GlslBinOp::Rem),
            _ => return None,
        })
    }

    fn parse_binary(&mut self, min_prec: u8) -> Result<GlslExpr, GpuError> {
        let mut lhs = self.parse_unary()?;
        while let Some((prec, op)) = Self::binop_info(&self.peek().kind) {
            if prec < min_prec {
                break;
            }
            self.bump();
            self.budget.node()?;
            let sp = lhs.span;
            let rhs = self.parse_binary(prec + 1)?;
            lhs = GlslExpr { kind: GlslExprKind::Binary(op, Box::new(lhs), Box::new(rhs)), span: sp };
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<GlslExpr, GpuError> {
        let sp = self.span();
        let op = match self.peek().kind {
            GlslTokKind::Plus => Some(GlslUnaryOp::Pos),
            GlslTokKind::Minus => Some(GlslUnaryOp::Neg),
            GlslTokKind::Bang => Some(GlslUnaryOp::Not),
            GlslTokKind::Tilde => Some(GlslUnaryOp::BitNot),
            GlslTokKind::PlusPlus => Some(GlslUnaryOp::PreInc),
            GlslTokKind::MinusMinus => Some(GlslUnaryOp::PreDec),
            _ => None,
        };
        if let Some(op) = op {
            self.bump();
            self.budget.enter()?;
            self.budget.node()?;
            let inner = self.parse_unary()?;
            self.budget.leave();
            Ok(GlslExpr { kind: GlslExprKind::Unary(op, Box::new(inner)), span: sp })
        } else {
            self.parse_postfix()
        }
    }

    fn parse_postfix(&mut self) -> Result<GlslExpr, GpuError> {
        let mut expr = self.parse_primary()?;
        loop {
            let sp = expr.span;
            if self.eat(&GlslTokKind::LBracket) {
                self.budget.node()?;
                let idx = self.parse_expr()?;
                self.expect(&GlslTokKind::RBracket, "']'")?;
                expr = GlslExpr { kind: GlslExprKind::Index(Box::new(expr), Box::new(idx)), span: sp };
            } else if self.eat(&GlslTokKind::Dot) {
                self.budget.node()?;
                let field = self.expect_ident("field or method name")?;
                if self.eat(&GlslTokKind::LParen) {
                    let args = self.parse_arg_list()?;
                    expr = GlslExpr {
                        kind: GlslExprKind::MethodCall { receiver: Box::new(expr), method: field, args },
                        span: sp,
                    };
                } else {
                    expr = GlslExpr { kind: GlslExprKind::Field(Box::new(expr), field), span: sp };
                }
            } else if self.eat(&GlslTokKind::PlusPlus) {
                self.budget.node()?;
                expr = GlslExpr { kind: GlslExprKind::Unary(GlslUnaryOp::PostInc, Box::new(expr)), span: sp };
            } else if self.eat(&GlslTokKind::MinusMinus) {
                self.budget.node()?;
                expr = GlslExpr { kind: GlslExprKind::Unary(GlslUnaryOp::PostDec, Box::new(expr)), span: sp };
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<GlslExpr, GpuError> {
        self.budget.node()?;
        let sp = self.span();
        match self.peek().kind.clone() {
            GlslTokKind::BoolLit(b) => { self.bump(); Ok(GlslExpr { kind: GlslExprKind::BoolLit(b), span: sp }) }
            GlslTokKind::IntLit(v) => { self.bump(); Ok(GlslExpr { kind: GlslExprKind::IntLit(v), span: sp }) }
            GlslTokKind::UintLit(v) => { self.bump(); Ok(GlslExpr { kind: GlslExprKind::UintLit(v), span: sp }) }
            GlslTokKind::FloatLit(v) => { self.bump(); Ok(GlslExpr { kind: GlslExprKind::FloatLit(v), span: sp }) }
            GlslTokKind::LParen => {
                self.budget.enter()?;
                self.bump();
                let inner = self.parse_expr()?;
                self.expect(&GlslTokKind::RParen, "')'")?;
                self.budget.leave();
                Ok(inner)
            }
            GlslTokKind::Ident(name) => {
                self.bump();
                // ES 3.00 array constructor: `float[4](...)` or `float[](...)`
                let known_type = GlslBaseType::from_builtin_name(&name)
                    .or_else(|| self.structs.contains(&name).then(|| GlslBaseType::Struct(name.clone())));
                if let Some(elem) = known_type {
                    if matches!(self.peek().kind, GlslTokKind::LBracket) {
                        let save = self.pos;
                        if let Ok((len, unsized_arr)) = self.parse_opt_array_dim() {
                            if (len.is_some() || unsized_arr) && self.eat(&GlslTokKind::LParen) {
                                let args = self.parse_arg_list()?;
                                return Ok(GlslExpr {
                                    kind: GlslExprKind::ArrayCtor { elem, len, args },
                                    span: sp,
                                });
                            }
                        }
                        self.pos = save;
                    }
                }
                if self.eat(&GlslTokKind::LParen) {
                    let args = self.parse_arg_list()?;
                    Ok(GlslExpr { kind: GlslExprKind::Call { callee: name, args }, span: sp })
                } else {
                    Ok(GlslExpr { kind: GlslExprKind::Ident(name), span: sp })
                }
            }
            _ => Err(self.err("expected expression")),
        }
    }

    fn parse_arg_list(&mut self) -> Result<Vec<GlslExpr>, GpuError> {
        let mut args = Vec::new();
        if !self.eat(&GlslTokKind::RParen) {
            loop {
                args.push(self.parse_assign_expr()?);
                if !self.eat(&GlslTokKind::Comma) {
                    break;
                }
            }
            self.expect(&GlslTokKind::RParen, "')'")?;
        }
        Ok(args)
    }
}
