#![forbid(unsafe_code)]

//! Recursive-descent parser for GLSL ES 1.00 and GLSL ES 3.00 with AST node and
//! nesting-depth budget enforcement.

use std::collections::HashMap;

use makepad_web_types::GpuError;

use crate::glsl_ast::*;
use crate::glsl_lex::{GlslTokKind, GlslToken, Span};
use crate::ShaderCompileLimits;

pub fn parse_glsl(tokens: &[GlslToken], limits: &ShaderCompileLimits) -> Result<GlslUnit, GpuError> {
    let mut p = Parser {
        toks: tokens,
        pos: 0,
        scopes: vec![HashMap::new()],
        hoisted: Vec::new(),
        struct_serial: 0,
        in_struct: false,
        budget: AstBudget::new(limits.max_ast_nodes, limits.max_nesting_depth),
    };
    p.parse_unit()
}

/// What a name means in one scope: a struct type (by its unit-wide unique name) or anything else.
enum Bind {
    Struct(String),
    Other,
}

pub(crate) struct Parser<'a> {
    toks: &'a [GlslToken],
    pos: usize,
    scopes: Vec<HashMap<String, Bind>>,
    /// Struct definitions met while parsing the current declaration; they become unit-level
    /// declarations under unique names so every later pass sees one flat struct namespace.
    hoisted: Vec<GlslStructDef>,
    struct_serial: u32,
    in_struct: bool,
    pub(crate) budget: AstBudget,
}

impl<'a> Parser<'a> {
    pub(crate) fn lookup_struct(&self, name: &str) -> Option<&str> {
        match self.scopes.iter().rev().find_map(|s| s.get(name))? {
            Bind::Struct(unique) => Some(unique),
            Bind::Other => None,
        }
    }

    fn bind(&mut self, name: &str, bind: Bind) -> Result<(), GpuError> {
        let clash = match (self.scopes.last().and_then(|s| s.get(name)), &bind) {
            (Some(Bind::Struct(_)), _) | (Some(_), Bind::Struct(_)) => true,
            _ => false,
        };
        if clash {
            return Err(self.err(&format!("redefinition of '{name}'")));
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_string(), bind);
        }
        Ok(())
    }

    pub(crate) fn peek(&self) -> &GlslToken {
        self.toks.get(self.pos).unwrap_or_else(|| self.toks.last().unwrap())
    }

    pub(crate) fn peek_at(&self, offset: usize) -> &GlslTokKind {
        self.toks
            .get(self.pos + offset)
            .map(|t| &t.kind)
            .unwrap_or(&GlslTokKind::Eof)
    }

    pub(crate) fn span(&self) -> Span {
        self.peek().span
    }

    pub(crate) fn bump(&mut self) -> GlslToken {
        let t = self.peek().clone();
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
        t
    }

    pub(crate) fn eat(&mut self, k: &GlslTokKind) -> bool {
        if &self.peek().kind == k {
            self.bump();
            true
        } else {
            false
        }
    }

    pub(crate) fn expect(&mut self, k: &GlslTokKind, what: &str) -> Result<(), GpuError> {
        if self.eat(k) { return Ok(()); }
        let s = self.span();
        Err(GpuError::ShaderCompile(format!("GLSL line {}:{}: expected {what}, found {:?}", s.line, s.col, self.peek().kind)))
    }

    pub(crate) fn expect_ident(&mut self, what: &str) -> Result<String, GpuError> {
        if let GlslTokKind::Ident(s) = self.peek().kind.clone() { self.bump(); return Ok(s); }
        let sp = self.span();
        Err(GpuError::ShaderCompile(format!("GLSL line {}:{}: expected {what}, found {:?}", sp.line, sp.col, self.peek().kind)))
    }

    pub(crate) fn err(&self, msg: &str) -> GpuError {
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
        if matches!(self.peek().kind, GlslTokKind::KwPrecision) {
            let (prec, bt) = self.parse_precision_decl()?;
            out.push(GlslDecl::Precision(prec, bt));
            return Ok(());
        }
        // Standalone `invariant gl_Position;`
        if matches!(self.peek().kind, GlslTokKind::KwInvariant)
            && matches!(self.peek_at(1), GlslTokKind::Ident(_))
            && matches!(self.peek_at(2), GlslTokKind::Semi)
        {
            self.bump();
            let name = self.expect_ident("variable name")?;
            self.bump();
            out.push(GlslDecl::Invariant(name));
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

        let mut ty = self.parse_type_spec()?;
        ty.has_precision |= quals.has_precision;
        out.extend(self.hoisted.drain(..).map(GlslDecl::StructDef));
        if self.eat(&GlslTokKind::Semi) {
            // Empty declaration (e.g. `float;`) is valid in GLSL ES.
            return Ok(());
        }
        // Empty declaration followed by declarator (`float, a = 0.0;`)
        if self.eat(&GlslTokKind::Comma) {
            let vars = self.parse_var_declarators(quals, ty)?;
            for v in vars {
                out.push(GlslDecl::GlobalVar(v));
            }
            return Ok(());
        }
        // Could be a function declaration/definition or global variable(s).
        if matches!(self.peek().kind, GlslTokKind::Ident(_)) && matches!(self.peek_at(1), GlslTokKind::LParen) {
            if quals.storage != GlslStorage::None || quals.is_const || quals.is_invariant {
                return Err(self.err("function return type cannot have storage or invariant qualifiers"));
            }
            let func = self.parse_function(ty, span)?;
            out.extend(self.hoisted.drain(..).map(GlslDecl::StructDef));
            out.push(GlslDecl::Function(func));
            return Ok(());
        }

        let vars = self.parse_var_declarators(quals, ty)?;
        for v in vars {
            out.push(GlslDecl::GlobalVar(v));
        }
        Ok(())
    }

    /// Qualifiers in the spec's fixed order: layout, invariant, interpolation, storage, precision.
    fn parse_qualifiers(&mut self) -> Result<GlslQualifiers, GpuError> {
        let mut q = GlslQualifiers::default();
        let mut last_rank = 0u8;
        loop {
            let rank = match &self.peek().kind {
                GlslTokKind::KwLayout => 1,
                GlslTokKind::KwInvariant => 2,
                GlslTokKind::KwFlat | GlslTokKind::KwSmooth | GlslTokKind::KwNoPerspective => 3,
                GlslTokKind::KwCentroid | GlslTokKind::KwSample => 4,
                GlslTokKind::KwConst | GlslTokKind::KwUniform | GlslTokKind::KwAttribute
                | GlslTokKind::KwVarying | GlslTokKind::KwIn | GlslTokKind::KwOut => 5,
                GlslTokKind::KwLowp | GlslTokKind::KwMediump | GlslTokKind::KwHighp => 6,
                _ => break,
            };
            if rank <= last_rank {
                return Err(self.err("qualifiers are repeated or out of order"));
            }
            last_rank = rank;
            match self.bump().kind {
                GlslTokKind::KwConst => q.is_const = true,
                GlslTokKind::KwUniform => q.storage = GlslStorage::Uniform,
                GlslTokKind::KwAttribute => q.storage = GlslStorage::Attribute,
                GlslTokKind::KwVarying => q.storage = GlslStorage::Varying,
                GlslTokKind::KwIn => q.storage = GlslStorage::In,
                GlslTokKind::KwOut => q.storage = GlslStorage::Out,
                GlslTokKind::KwFlat => q.interp = GlslInterpQual::Flat,
                GlslTokKind::KwSmooth => q.interp = GlslInterpQual::Smooth,
                GlslTokKind::KwNoPerspective => q.interp = GlslInterpQual::NoPerspective,
                GlslTokKind::KwCentroid => q.is_centroid = true,
                GlslTokKind::KwSample => q.is_sample = true,
                GlslTokKind::KwInvariant => q.is_invariant = true,
                GlslTokKind::KwLowp => { q.has_precision = true; q.prec = Some(GlslPrec::Lowp); }
                GlslTokKind::KwMediump => { q.has_precision = true; q.prec = Some(GlslPrec::Mediump); }
                GlslTokKind::KwHighp => { q.has_precision = true; q.prec = Some(GlslPrec::Highp); }
                _ => {
                    self.expect(&GlslTokKind::LParen, "'('")?;
                    while !matches!(self.peek().kind, GlslTokKind::RParen | GlslTokKind::Eof) {
                        let key = self.expect_ident("layout qualifier")?;
                        if self.eat(&GlslTokKind::Assign) {
                            let val = self.parse_layout_int()?;
                            match key.as_str() {
                                "location" => q.location = Some(val),
                                "binding" => q.binding = Some(val),
                                _ => q.layout_unknown = true,
                            }
                        } else {
                            match key.as_str() {
                                "std140" => q.std140 = true,
                                "row_major" => q.is_row_major = Some(true),
                                "column_major" => q.is_row_major = Some(false),
                                "depth_any" if q.depth.is_none() => q.depth = Some(GlslDepthQual::Any),
                                "depth_less" if q.depth.is_none() => q.depth = Some(GlslDepthQual::Less),
                                "depth_greater" if q.depth.is_none() => q.depth = Some(GlslDepthQual::Greater),
                                "packed" | "shared" => q.layout_disallowed = true,
                                _ => q.layout_unknown = true,
                            }
                        }
                        if !self.eat(&GlslTokKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&GlslTokKind::RParen, "')'")?;
                }
            }
        }
        if q.depth.is_some() && q.storage != GlslStorage::Out {
            return Err(self.err("depth layout requires a fragment output"));
        }
        if q.interp == GlslInterpQual::NoPerspective && !matches!(q.storage, GlslStorage::In | GlslStorage::Out) {
            return Err(self.err("noperspective requires a vertex output or fragment input"));
        }
        if q.is_sample && !matches!(q.storage, GlslStorage::In | GlslStorage::Out) {
            return Err(self.err("sample requires a vertex output or fragment input"));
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

    /// `precision <qualifier> <type>;`
    fn parse_precision_decl(&mut self) -> Result<(GlslPrec, GlslBaseType), GpuError> {
        self.bump();
        let prec = match self.bump().kind {
            GlslTokKind::KwLowp => GlslPrec::Lowp,
            GlslTokKind::KwMediump => GlslPrec::Mediump,
            GlslTokKind::KwHighp => GlslPrec::Highp,
            _ => return Err(self.err("expected precision qualifier after 'precision'")),
        };
        let (bt, _) = self.parse_base_type()?;
        self.expect(&GlslTokKind::Semi, "';'")?;
        Ok((prec, bt))
    }

    fn take_precision_qual(&mut self) -> bool {
        let any = matches!(self.peek().kind, GlslTokKind::KwLowp | GlslTokKind::KwMediump | GlslTokKind::KwHighp);
        if any {
            self.bump();
        }
        any
    }

    fn parse_base_type(&mut self) -> Result<(GlslBaseType, bool), GpuError> {
        let has_prec = self.take_precision_qual();
        match self.peek().kind.clone() {
            GlslTokKind::KwVoid => { self.bump(); Ok((GlslBaseType::Void, has_prec)) }
            GlslTokKind::TypeName(s) => {
                let bt = GlslBaseType::from_builtin_name(&s).ok_or_else(|| self.err("unknown type"))?;
                self.bump();
                Ok((bt, has_prec))
            }
            GlslTokKind::Ident(s) => {
                let unique = self.lookup_struct(&s).map(str::to_string).ok_or_else(|| self.err(&format!("unknown type '{s}'")))?;
                self.bump();
                Ok((GlslBaseType::Struct(unique), has_prec))
            }
            GlslTokKind::KwStruct => {
                let span = self.span();
                self.bump();
                let sdef = self.parse_struct_def(span)?;
                let base = GlslBaseType::Struct(sdef.name.clone());
                self.hoisted.push(sdef);
                Ok((base, has_prec))
            }
            _ => Err(self.err("expected type specifier")),
        }
    }

    fn parse_type_spec(&mut self) -> Result<GlslTypeSpec, GpuError> {
        let (base, has_precision) = self.parse_base_type()?;
        let (array_len, unsized_array) = self.parse_opt_array_dim()?;
        Ok(GlslTypeSpec { base, array_len, unsized_array, has_precision })
    }

    pub(crate) fn parse_opt_array_dim(&mut self) -> Result<(Option<Box<GlslExpr>>, bool), GpuError> {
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
        if std::mem::replace(&mut self.in_struct, true) {
            return Err(self.err("embedded struct definitions are not allowed"));
        }
        let declared = match self.peek().kind.clone() {
            GlslTokKind::Ident(s) => { self.bump(); Some(s) }
            _ => None,
        };
        // Only unit-level named structs keep their name: it is what links them across stages.
        self.struct_serial += 1;
        let name = match &declared {
            Some(s) if self.scopes.len() == 1 => s.clone(),
            Some(s) => format!("{s}__mp{}", self.struct_serial),
            None => format!("anon__mp{}", self.struct_serial),
        };
        self.expect(&GlslTokKind::LBrace, "'{'")?;
        let mut fields = Vec::new();
        while !matches!(self.peek().kind, GlslTokKind::RBrace | GlslTokKind::Eof) {
            let fspan = self.span();
            let fq = self.parse_qualifiers()?;
            if fq != (GlslQualifiers { has_precision: fq.has_precision, prec: fq.prec, ..Default::default() }) {
                return Err(self.err("struct members only take a precision qualifier"));
            }
            let mut base_ty = self.parse_type_spec()?;
            base_ty.has_precision |= fq.has_precision;
            loop {
                let fname = self.expect_ident("field name")?;
                let (arr, unsized_arr) = self.parse_opt_array_dim()?;
                let mut fty = base_ty.clone();
                if arr.is_some() || unsized_arr {
                    fty.array_len = arr;
                    fty.unsized_array = unsized_arr;
                }
                fields.push(GlslField { name: fname, ty: fty, prec: fq.prec, is_row_major: false, span: fspan });
                if !self.eat(&GlslTokKind::Comma) {
                    break;
                }
            }
            self.expect(&GlslTokKind::Semi, "';'")?;
        }
        self.expect(&GlslTokKind::RBrace, "'}'")?;
        self.in_struct = false;
        if fields.is_empty() {
            return Err(self.err("struct needs at least one member"));
        }
        if let Some(declared) = declared {
            self.bind(&declared, Bind::Struct(name.clone()))?;
        }
        Ok(GlslStructDef { name, fields, span })
    }

    fn parse_uniform_block(&mut self, quals: GlslQualifiers, span: Span) -> Result<GlslUniformBlock, GpuError> {
        let block_name = self.expect_ident("uniform block name")?;
        self.expect(&GlslTokKind::LBrace, "'{'")?;
        let mut fields = Vec::new();
        while !matches!(self.peek().kind, GlslTokKind::RBrace | GlslTokKind::Eof) {
            let fspan = self.span();
            let fq = self.parse_qualifiers()?;
            let base_ty = self.parse_type_spec()?;
            let row_major = fq.is_row_major.or(quals.is_row_major).unwrap_or(false);
            let layout_bad = fq.layout_disallowed;
            loop {
                let fname = self.expect_ident("uniform block field")?;
                let (arr, unsized_arr) = self.parse_opt_array_dim()?;
                let mut fty = base_ty.clone();
                if arr.is_some() || unsized_arr {
                    fty.array_len = arr;
                    fty.unsized_array = unsized_arr;
                }
                fields.push(GlslField { name: fname, ty: fty, prec: fq.prec, is_row_major: row_major, span: fspan });
                if layout_bad {
                    return Err(self.err("packed/shared layout qualifier is not supported on uniform block member"));
                }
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
            layout_disallowed: quals.layout_disallowed,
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
            self.bind(&name, Bind::Other)?;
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
        self.bind(&name, Bind::Other)?;
        self.expect(&GlslTokKind::LParen, "'('")?;
        self.scopes.push(HashMap::new());
        let mut params = Vec::new();
        if !matches!(self.peek().kind, GlslTokKind::RParen) {
            if matches!(self.peek().kind, GlslTokKind::KwVoid) && matches!(self.peek_at(1), GlslTokKind::RParen) {
                self.bump();
            } else {
                loop {
                    let pspan = self.span();
                    let mut is_const = false;
                    let mut p_has_prec = false;
                    let mut dir = GlslParamDir::In;
                    // Fixed order: const, direction, precision.
                    let mut last_rank = 0u8;
                    loop {
                        let rank = match self.peek().kind {
                            GlslTokKind::KwConst => 1,
                            GlslTokKind::KwIn | GlslTokKind::KwOut | GlslTokKind::KwInOut => 2,
                            GlslTokKind::KwLowp | GlslTokKind::KwMediump | GlslTokKind::KwHighp => 3,
                            _ => break,
                        };
                        if rank <= last_rank {
                            return Err(self.err("parameter qualifiers are repeated or out of order"));
                        }
                        last_rank = rank;
                        match self.bump().kind {
                            GlslTokKind::KwConst => is_const = true,
                            GlslTokKind::KwOut => dir = GlslParamDir::Out,
                            GlslTokKind::KwInOut => dir = GlslParamDir::InOut,
                            GlslTokKind::KwIn => {}
                            _ => p_has_prec = true,
                        }
                    }
                    let mut pty = self.parse_type_spec()?;
                    pty.has_precision |= p_has_prec;
                    let pname = if let GlslTokKind::Ident(s) = self.peek().kind.clone() {
                        self.bump();
                        let (arr, unsized_arr) = self.parse_opt_array_dim()?;
                        if arr.is_some() || unsized_arr {
                            pty.array_len = arr;
                            pty.unsized_array = unsized_arr;
                        }
                        self.bind(&s, Bind::Other)?;
                        s
                    } else {
                        String::new()
                    };
                    if pty.unsized_array {
                        return Err(self.err("array parameter needs a size"));
                    }
                    params.push(GlslParam { dir, is_const, ty: pty, name: pname, span: pspan });
                    if !self.eat(&GlslTokKind::Comma) {
                        break;
                    }
                }
            }
        }
        self.expect(&GlslTokKind::RParen, "')'")?;
        // Parameters share the scope of the function body.
        let body = if self.eat(&GlslTokKind::Semi) { Ok(None) } else { self.parse_block_stmts(false).map(Some) };
        self.scopes.pop();
        Ok(GlslFunction { ret, name, params, body: body?, span })
    }

    fn parse_block_stmts(&mut self, own_scope: bool) -> Result<Vec<GlslStmt>, GpuError> {
        self.budget.enter()?;
        self.expect(&GlslTokKind::LBrace, "'{'")?;
        if own_scope {
            self.scopes.push(HashMap::new());
        }
        let mut stmts = Vec::new();
        while !matches!(self.peek().kind, GlslTokKind::RBrace | GlslTokKind::Eof) {
            stmts.push(self.parse_stmt()?);
        }
        if own_scope {
            self.scopes.pop();
        }
        self.expect(&GlslTokKind::RBrace, "'}'")?;
        self.budget.leave();
        Ok(stmts)
    }

    /// A loop or branch body: a scope of its own, which a `for` body shares with the loop header.
    fn parse_scoped_stmt(&mut self, shared_scope: bool) -> Result<GlslStmt, GpuError> {
        if shared_scope && matches!(self.peek().kind, GlslTokKind::LBrace) {
            self.budget.node()?;
            return Ok(GlslStmt::Block(self.parse_block_stmts(false)?));
        }
        self.scopes.push(HashMap::new());
        let stmt = self.parse_stmt();
        self.scopes.pop();
        stmt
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
            GlslTokKind::TypeName(_) => true,
            GlslTokKind::Ident(s) => self.lookup_struct(s).is_some(),
            GlslTokKind::KwStruct => return true,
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
        matches!(self.peek_at(k), GlslTokKind::Ident(_) | GlslTokKind::Semi | GlslTokKind::Comma)
    }

    fn parse_stmt(&mut self) -> Result<GlslStmt, GpuError> {
        self.budget.node()?;
        match self.peek().kind {
            GlslTokKind::LBrace => Ok(GlslStmt::Block(self.parse_block_stmts(true)?)),
            GlslTokKind::Semi => { self.bump(); Ok(GlslStmt::Empty) }
            GlslTokKind::KwPrecision => {
                let (prec, bt) = self.parse_precision_decl()?;
                Ok(GlslStmt::Precision(prec, bt))
            }
            GlslTokKind::KwIf => {
                self.budget.enter()?;
                self.bump();
                self.expect(&GlslTokKind::LParen, "'('")?;
                let cond = self.parse_expr()?;
                self.expect(&GlslTokKind::RParen, "')'")?;
                let then_br = Box::new(self.parse_scoped_stmt(false)?);
                // Flatten `else if` chains iteratively so long cascades stay within stack/depth budgets.
                let mut chain: Vec<(GlslExpr, Box<GlslStmt>)> = vec![(cond, then_br)];
                let mut tail_else = None;
                while self.eat(&GlslTokKind::KwElse) {
                    if self.eat(&GlslTokKind::KwIf) {
                        if chain.len() >= self.budget.max_depth {
                            return Err(self.err("if/else chain exceeds maximum depth"));
                        }
                        self.budget.node()?;
                        self.expect(&GlslTokKind::LParen, "'('")?;
                        let ec = self.parse_expr()?;
                        self.expect(&GlslTokKind::RParen, "')'")?;
                        let et = Box::new(self.parse_scoped_stmt(false)?);
                        chain.push((ec, et));
                    } else {
                        tail_else = Some(Box::new(self.parse_scoped_stmt(false)?));
                        break;
                    }
                }
                self.budget.leave();
                let mut cur = tail_else;
                while let Some((c, t)) = chain.pop() {
                    cur = Some(Box::new(GlslStmt::If { cond: c, then_br: t, else_br: cur }));
                }
                Ok(*cur.unwrap())
            }
            GlslTokKind::KwFor => {
                self.budget.enter()?;
                self.bump();
                self.expect(&GlslTokKind::LParen, "'('")?;
                self.scopes.push(HashMap::new());
                let init = if self.eat(&GlslTokKind::Semi) {
                    None
                } else if self.looks_like_local_decl() {
                    let quals = self.parse_qualifiers()?;
                    let mut ty = self.parse_type_spec()?;
                    ty.has_precision |= quals.has_precision;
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
                let body = Box::new(self.parse_scoped_stmt(true)?);
                self.scopes.pop();
                self.budget.leave();
                Ok(GlslStmt::For { init, cond, step, body })
            }
            GlslTokKind::KwWhile => {
                self.budget.enter()?;
                self.bump();
                self.expect(&GlslTokKind::LParen, "'('")?;
                let cond = self.parse_expr()?;
                self.expect(&GlslTokKind::RParen, "')'")?;
                let body = Box::new(self.parse_scoped_stmt(false)?);
                self.budget.leave();
                Ok(GlslStmt::While { cond, body })
            }
            GlslTokKind::KwDo => {
                self.budget.enter()?;
                self.bump();
                let body = Box::new(self.parse_scoped_stmt(false)?);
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
                self.scopes.push(HashMap::new());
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
                self.scopes.pop();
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
                let mut ty = self.parse_type_spec()?;
                ty.has_precision |= quals.has_precision;
                if self.eat(&GlslTokKind::Semi) {
                    Ok(GlslStmt::Empty)
                } else {
                    let _ = self.eat(&GlslTokKind::Comma);
                    Ok(GlslStmt::VarDecl(self.parse_var_declarators(quals, ty)?))
                }
            }
            _ => {
                let e = self.parse_expr()?;
                self.expect(&GlslTokKind::Semi, "';'")?;
                Ok(GlslStmt::Expr(e))
            }
        }
    }
}
