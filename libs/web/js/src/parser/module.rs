//! The Module parse goal. Only the outer ModuleItemList admits declarations.
use super::*;
use crate::module::{ImportPhase, ModuleType};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

#[derive(Default)]
struct ModuleItems {
    requests: Vec<Rc<str>>,
    request_types: Vec<ModuleType>,
    request_attributes: Vec<Vec<(Rc<str>, Rc<str>)>>,
    request_phases: Vec<ImportPhase>,
    request_indices: HashMap<(Rc<str>, Vec<(Rc<str>, Rc<str>)>, ImportPhase), u32>,
    imports: Vec<ImportSpec>,
    exports: Vec<ExportSpec>,
}

pub fn parse_module(src: &str, atoms: &mut AtomTable) -> PResult<ParsedModule> {
    parse_module_with_lazy(src, atoms, true)
}

pub fn parse_module_with_lazy(src: &str, atoms: &mut AtomTable, lazy: bool) -> PResult<ParsedModule> {
    let mut p = Parser::new_with_mode(src, atoms, true, false)?;
    let mode = if lazy { Mode::Full } else { Mode::Eager };
    p.in_module = true;
    p.funcs.push(FnCtx { mode, strict: true, is_async: true, is_module_top: true, ..Default::default() });
    let mut items = ModuleItems::default();
    let mut body = Vec::new();
    while p.tok.tok != Tok::Eof {
        if p.is_kw(Kw::Import) && !matches!(p.peek()?.tok, Tok::Punct(P::Dot | P::LParen)) {
            p.advance()?;
            p.import_declaration(&mut items)?;
        } else if p.is_p(P::At) {
            let start = p.tok.start;
            let decs = p.parse_decorators()?;
            if p.eat_kw(Kw::Export)? {
                if let Some(stmt) = p.export_decorated_class(&mut items, start, decs)? { body.push(stmt); }
            } else {
                p.expect_kw(Kw::Class)?;
                let line = p.tok.line;
                let c = p.class_decorated(true, start, decs)?;
                body.push(p.ast.add_stmt(Stmt::ClassDecl(c), line));
            }
        } else if p.eat_kw(Kw::Export)? {
            if let Some(stmt) = p.export_declaration(&mut items)? { body.push(stmt); }
        } else {
            body.push(p.statement_list_item()?);
        }
    }
    let ctx = p.funcs.pop().unwrap();
    if lazy && ctx.uses.has_direct_eval && p.has_skipped_since(0) {
        drop(p);
        return parse_module_with_lazy(src, atoms, false);
    }
    let root = p.ast.add_func(FuncNode {
        class_initializer: false, is_async: ctx.saw_tla, is_generator: false, name: None,
        code: FuncCode::new(Vec::new(), body, ctx.var_names), source: None, kind: FuncKind::Module, strict: true,
        uses_arguments: false, forwards_arguments: false, param_has_direct_eval: false, body_has_direct_eval: ctx.uses.has_direct_eval,
        captures_receiver: ctx.uses.captures_receiver, implicit_super: false, line: 1,
    });
    p.check_function(root, 0, true, &items.imports, None)?;
    Ok(ParsedModule {
        ast: p.ast,
        root,
        requests: items.requests,
        request_types: items.request_types,
        request_attributes: items.request_attributes,
        request_phases: items.request_phases,
        imports: items.imports,
        exports: items.exports,
    })
}

impl Parser<'_> {
    pub(super) fn import_expression(&mut self) -> PResult<ExprId> {
        let line = self.advance()?.line;
        let phase = if self.eat_p(P::Dot)? {
            if self.is_contextual(Atom::META) {
                if !self.in_module { return self.err("Invalid import.meta"); }
                self.advance()?;
                return Ok(self.ast.add_expr(Expr::ImportMeta, line));
            }
            if matches!(self.tok.tok, Tok::Ident(a) if !self.tok.escaped && &*self.atoms.to_rc(a) == "defer") {
                self.advance()?;
                ImportPhase::Defer
            } else if self.is_contextual(Atom::SOURCE) {
                self.advance()?;
                ImportPhase::Source
            } else {
                return self.err("Invalid import.meta");
            }
        } else {
            ImportPhase::Evaluation
        };
        self.expect_p(P::LParen)?;
        // The arguments are `+In`, also inside a `for` head.
        let saved_no_in = std::mem::replace(&mut self.no_in, false);
        let spec = self.assign()?;
        let options = if self.eat_p(P::Comma)? && !self.is_p(P::RParen) {
            let value = self.assign()?;
            self.eat_p(P::Comma)?;
            Some(value)
        } else { None };
        self.no_in = saved_no_in;
        self.expect_p(P::RParen)?;
        Ok(self.ast.add_expr(Expr::DynamicImport(spec, options, phase), line))
    }

    fn expect_word(&mut self, word: Atom) -> PResult<()> {
        if !self.is_contextual(word) { return self.unexpected(); }
        self.advance()?;
        Ok(())
    }

    fn module_export_name(&mut self) -> PResult<(Atom, bool)> {
        if matches!(self.tok.tok, Tok::StrUtf16(_)) {
            return self.err("Module export name must not contain an unpaired surrogate");
        }
        let ident = matches!(self.tok.tok, Tok::Ident(_));
        if !matches!(self.tok.tok, Tok::Ident(_) | Tok::Keyword(..) | Tok::Str(_)) { return self.unexpected(); }
        Ok((self.property_name()?, ident))
    }

    fn module_request(&mut self, items: &mut ModuleItems, phase: ImportPhase) -> PResult<u32> {
        let Tok::Str(spec) = self.advance()?.tok else { return self.err("Expected a module specifier string"); };
        // `with` may start a line; the older `assert` may not.
        let attributes = match self.tok.tok {
            Tok::Keyword(Kw::With, _) => true,
            Tok::Ident(a) => !self.tok.escaped && !self.tok.nl_before && &*self.atoms.to_rc(a) == "assert",
            _ => false,
        };
        let mut kind = ModuleType::JavaScript;
        let mut attrs: Vec<(Rc<str>, Rc<str>)> = Vec::new();
        if attributes && self.peek()?.tok == Tok::Punct(P::LBrace) {
            self.advance()?;
            self.advance()?;
            let mut keys = HashSet::new();
            while !self.eat_p(P::RBrace)? {
                let (key, _) = self.module_export_name()?;
                if !keys.insert(key) { return self.err("Duplicate import attribute"); }
                self.expect_p(P::Colon)?;
                let Tok::Str(value) = self.advance()?.tok else { return self.err("Expected a string import attribute"); };
                let key_str = self.atoms.to_rc(key);
                if &*key_str == "type" {
                    kind = ModuleType::of_attribute(&value).unwrap_or(kind);
                }
                attrs.push((key_str, value));
                if !self.eat_p(P::Comma)? { self.expect_p(P::RBrace)?; break; }
            }
            attrs.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
        }
        self.consume_semi()?;
        // One request per specifier, sorted attribute list and phase (TC39 import-defer).
        Ok(*items.request_indices.entry((spec.clone(), attrs.clone(), phase)).or_insert_with(|| {
            items.requests.push(spec);
            items.request_types.push(kind);
            items.request_attributes.push(attrs);
            items.request_phases.push(phase);
            (items.requests.len() - 1) as u32
        }))
    }

    fn import_declaration(&mut self, items: &mut ModuleItems) -> PResult<()> {
        if matches!(self.tok.tok, Tok::Str(_)) {
            self.module_request(items, ImportPhase::Evaluation)?;
            return Ok(());
        }
        if matches!(self.tok.tok, Tok::Ident(a) if !self.tok.escaped && &*self.atoms.to_rc(a) == "defer")
            && !self.peek()?.nl_before
            && self.peek()?.tok == Tok::Punct(P::Star)
        {
            self.advance()?;
            self.advance()?;
            self.expect_word(Atom::AS)?;
            let local = self.ident()?;
            self.expect_word(Atom::FROM)?;
            let request = self.module_request(items, ImportPhase::Defer)?;
            items.imports.push(ImportSpec { request, name: ModuleImportKind::DeferredNamespace, local });
            return Ok(());
        }
        if self.is_contextual(Atom::SOURCE) && matches!(self.peek()?.tok, Tok::Ident(_)) {
            let source_tok_line = self.tok.line;
            self.advance()?;
            if self.is_contextual(Atom::FROM) && matches!(self.peek()?.tok, Tok::Str(_)) {
                // `import source from "spec"` -> default import named `source`.
                self.advance()?;
                let request = self.module_request(items, ImportPhase::Evaluation)?;
                items.imports.push(ImportSpec { request, name: ModuleImportKind::Default, local: Atom::SOURCE });
                return Ok(());
            }
            let _ = source_tok_line;
            let local = self.ident()?;
            self.expect_word(Atom::FROM)?;
            let request = self.module_request(items, ImportPhase::Source)?;
            items.imports.push(ImportSpec { request, name: ModuleImportKind::Source, local });
            return Ok(());
        }
        let mut bindings = Vec::new();
        let has_default = matches!(self.tok.tok, Tok::Ident(_));
        if has_default { bindings.push((ModuleImportKind::Default, self.ident()?)); }
        if !has_default || self.eat_p(P::Comma)? {
            if self.eat_p(P::Star)? {
                self.expect_word(Atom::AS)?;
                bindings.push((ModuleImportKind::Namespace, self.ident()?));
            } else {
                self.expect_p(P::LBrace)?;
                while !self.eat_p(P::RBrace)? {
                    let (name, ident) = self.module_export_name()?;
                    let local = if self.is_contextual(Atom::AS) {
                        self.advance()?;
                        self.ident()?
                    } else if ident { name } else { return self.err("Expected an import alias"); };
                    bindings.push((ModuleImportKind::Named(name), local));
                    if !self.eat_p(P::Comma)? { self.expect_p(P::RBrace)?; break; }
                }
            }
        }
        self.expect_word(Atom::FROM)?;
        let request = self.module_request(items, ImportPhase::Evaluation)?;
        items.imports.extend(bindings.into_iter().map(|(name, local)| ImportSpec { request, name, local }));
        Ok(())
    }

    fn export_declaration(&mut self, items: &mut ModuleItems) -> PResult<Option<StmtId>> {
        let line = self.tok.line;
        if self.eat_kw(Kw::Default)? {
            let start = self.tok.start;
            let is_async = self.async_function_start()?;
            let (stmt, local) = if is_async || self.is_kw(Kw::Function) {
                if is_async { self.advance()?; }
                self.expect_kw(Kw::Function)?;
                let star = self.eat_p(P::Star)?;
                let name = if self.is_p(P::LParen) { None } else { Some(self.ident()?) };
                let f = self.function_flags(name, FuncKind::Normal, Form::Declaration, is_async, star, line, start)?;
                (Stmt::FuncDecl(f), name.unwrap_or(Atom::STAR_DEFAULT))
            } else if self.eat_kw(Kw::Class)? || self.is_p(P::At) {
                let decs = if self.is_p(P::At) {
                    let d = self.parse_decorators()?;
                    self.expect_kw(Kw::Class)?;
                    d
                } else {
                    Vec::new()
                };
                let c = self.class_decorated(false, start, decs)?;
                match self.ast.class(c).name {
                    Some(name) => (Stmt::ClassDecl(c), name),
                    None => (Stmt::ExportDefault(self.ast.add_expr(Expr::Class(c), line)), Atom::STAR_DEFAULT),
                }
            } else {
                let e = self.assign()?;
                self.consume_semi()?;
                (Stmt::ExportDefault(e), Atom::STAR_DEFAULT)
            };
            items.exports.push(ExportSpec::Local { local, name: Atom::DEFAULT });
            return Ok(Some(self.ast.add_stmt(stmt, line)));
        }
        if self.eat_p(P::Star)? {
            let alias = if self.is_contextual(Atom::AS) {
                self.advance()?;
                Some(self.module_export_name()?.0)
            } else { None };
            self.expect_word(Atom::FROM)?;
            let request = self.module_request(items, ImportPhase::Evaluation)?;
            items.exports.push(match alias {
                Some(name) => ExportSpec::Indirect { request, name, import: ModuleImportKind::Namespace },
                None => ExportSpec::Star(request),
            });
            return Ok(None);
        }
        if self.eat_p(P::LBrace)? {
            let mut names = Vec::new();
            while !self.eat_p(P::RBrace)? {
                let (local, ident) = self.module_export_name()?;
                let name = if self.is_contextual(Atom::AS) {
                    self.advance()?;
                    self.module_export_name()?.0
                } else { local };
                names.push((local, ident, name));
                if !self.eat_p(P::Comma)? { self.expect_p(P::RBrace)?; break; }
            }
            if self.is_contextual(Atom::FROM) {
                self.advance()?;
                let request = self.module_request(items, ImportPhase::Evaluation)?;
                for (local, _, name) in names {
                    items.exports.push(ExportSpec::Indirect { request, name, import: ModuleImportKind::Named(local) });
                }
            } else {
                for (local, ident, name) in names {
                    if !ident { return self.err("Expected a local identifier in export"); }
                    items.exports.push(ExportSpec::Local { local, name });
                }
                self.consume_semi()?;
            }
            return Ok(None);
        }
        if !(matches!(self.tok.tok, Tok::Keyword(Kw::Var | Kw::Const | Kw::Class | Kw::Function, _) | Tok::Punct(P::At))
            || self.is_contextual(Atom::LET)
            || self.async_function_start()?) { return self.unexpected(); }
        let stmt = self.statement_list_item()?;
        let mut names = Vec::new();
        match self.ast.stmt(stmt) {
            Stmt::VarDecl(_, decls) => for (pattern, _) in decls { pattern.names(&mut names); },
            Stmt::FuncDecl(f) => names.extend(self.ast.func(*f).name),
            Stmt::ClassDecl(c) => names.extend(self.ast.class(*c).name),
            _ => unreachable!(),
        }
        items.exports.extend(names.into_iter().map(|name| ExportSpec::Local { local: name, name }));
        Ok(Some(stmt))
    }

    fn export_decorated_class(&mut self, items: &mut ModuleItems, start: usize, decs: Vec<ExprId>) -> PResult<Option<StmtId>> {
        let line = self.tok.line;
        if self.eat_kw(Kw::Default)? {
            self.expect_kw(Kw::Class)?;
            let c = self.class_decorated(false, start, decs)?;
            let (stmt, local) = match self.ast.class(c).name {
                Some(name) => (Stmt::ClassDecl(c), name),
                None => (Stmt::ExportDefault(self.ast.add_expr(Expr::Class(c), line)), Atom::STAR_DEFAULT),
            };
            items.exports.push(ExportSpec::Local { local, name: Atom::DEFAULT });
            Ok(Some(self.ast.add_stmt(stmt, line)))
        } else {
            self.expect_kw(Kw::Class)?;
            let c = self.class_decorated(true, start, decs)?;
            if let Some(name) = self.ast.class(c).name {
                items.exports.push(ExportSpec::Local { local: name, name });
            }
            Ok(Some(self.ast.add_stmt(Stmt::ClassDecl(c), line)))
        }
    }

    fn async_function_start(&mut self) -> PResult<bool> {
        Ok(self.is_contextual(Atom::ASYNC) && !self.peek()?.nl_before && matches!(self.peek()?.tok, Tok::Keyword(Kw::Function, _)))
    }
}
