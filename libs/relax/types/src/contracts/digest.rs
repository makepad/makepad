//! What a function's contracts mean, apart from how they are spelled: parameters by position,
//! fields by definition, named constants by value, comparisons in one direction, clauses as a set.
//! A caller's proof holds for exactly one digest.
use super::*;
use super::prove::{int_value, named_const, pointee};
use crate::tcx::{Tcx, TypingEnv};
use crate::typeck::ty_to_string_paths;
use crate::types::{TyId, TyKind};
use std::collections::{BTreeMap, BTreeSet};

/// Changes with the encoding below, never with a contract.
const VERSION: &str = "relax-contract-1";

enum Root { At(String, TyId), Value(i128) }

struct Canon<'a> {
    prog: &'a Program,
    tcx: &'a Tcx,
    env: TypingEnv,
    def: DefId,
    names: BTreeMap<String, (String, TyId)>,
}

/// The digest of `contracts`, declared on `d`. `None`: a predicate names something the prover
/// cannot read either (E9005).
pub fn contract_digest(prog: &Program, tcx: &Tcx, env: TypingEnv, d: DefId, contracts: &[(u32, Contract)]) -> Option<[u8; 32]> {
    let def = prog.def(d);
    let file = &prog.files[def.file as usize];
    let crate::ast::ItemKind::Fn(sig, ..) = file.ast.item(def.item).kind else { return None };
    let types = tcx.fn_sig(prog, d)?;
    let sig = file.ast.fn_sig(sig);
    let mut names = BTreeMap::new();
    let mut params = types.params(&tcx.tys).iter().enumerate();
    if sig.self_param.is_some() {
        if let Some((i, &ty)) = params.next() { names.insert("self".to_string(), (format!("arg{i}"), ty)); }
    }
    for (p, (i, &ty)) in file.ast.list(sig.params).iter().zip(params) {
        if let crate::ast::Pat::Ident { name, by_ref: false, sub, .. } = file.ast.pat(p.pat) {
            if sub.get().is_none() { names.insert(file.text(*name).into(), (format!("arg{i}"), ty)); }
        }
    }
    let generics = tcx.item_generic_env(prog, d);
    let state = crate::tcx::EvalState::new();
    let cx = crate::tcx::EvalCx::new(prog, tcx, env, &state);
    for &(i, file, ty) in &generics.consts {
        let ty = tcx.lower_ty(&cx, prog, file, def.scope, &generics, ty);
        names.insert(prog.syms.str(generics.names[i as usize]).into(), (format!("generic{i}"), ty));
    }
    let mut canon = Canon { prog, tcx, env, def: d, names };
    let mut facts = BTreeSet::new();
    for (_, c) in contracts {
        let ret = c.ret_name().map(|name| {
            let place = match c.binder { CBinder::Ok(_) => "ok", CBinder::Some(_) => "some", _ => "ret" };
            (name.to_string(), place, payload(tcx, &c.binder, types.ret))
        });
        if let Some((name, place, ty)) = ret {
            if canon.names.insert(name.clone(), (place.into(), ty?)).is_some() { return None; }
            canon.clauses(c, place, &mut facts)?;
            canon.names.remove(&name);
        } else {
            canon.clauses(c, "", &mut facts)?;
        }
    }
    let mut text = VERSION.to_string();
    for fact in facts { text.push('\n'); text.push_str(&fact); }
    Some(crate::sha256::sha256(text.as_bytes()))
}

/// The type an `ensures` binder names.
fn payload(tcx: &Tcx, binder: &CBinder, ret: TyId) -> Option<TyId> {
    if matches!(binder, CBinder::Bare | CBinder::Value(_)) { return Some(ret); }
    // `Ok` and `Some` hold the first type argument
    let TyKind::Adt(_, args, _) = *tcx.tys.kind(ret) else { return None };
    tcx.tys.list(args).first().copied()
}

fn pair(op: &str, mut a: String, mut b: String, ordered: bool) -> String {
    if !ordered && b < a { std::mem::swap(&mut a, &mut b); }
    format!("({op} {a} {b})")
}

impl Canon<'_> {
    fn clauses(&self, c: &Contract, on: &str, out: &mut BTreeSet<String>) -> Option<()> {
        for clause in &c.clauses {
            let guard = match &clause.guard { Some(g) => self.atom(g)?, None => String::new() };
            out.insert(format!("{} {on} [{guard}] {}", c.kind.name(), self.atom(&clause.atom)?));
        }
        Some(())
    }

    fn atom(&self, a: &CAtom) -> Option<String> {
        Some(match a {
            CAtom::Bool(p, yes) => format!("(is {} {yes})", self.place(p)?),
            CAtom::Cmp(a, op, b) => {
                let (a, b) = (self.expr(a)?, self.expr(b)?);
                match op {
                    CRel::Lt | CRel::Le => pair(op.text(), a, b, true),
                    CRel::Gt => pair("<", b, a, true),
                    CRel::Ge => pair("<=", b, a, true),
                    CRel::Eq | CRel::Ne => pair(op.text(), a, b, false),
                }
            }
        })
    }

    fn expr(&self, e: &CExpr) -> Option<String> {
        if let Some(k) = self.constant(e) { return Some(k.to_string()); }
        Some(match e {
            CExpr::Int(k) => k.to_string(),
            CExpr::Place(p) => self.place(p)?,
            CExpr::Add(a, b) => pair("+", self.expr(a)?, self.expr(b)?, false),
            CExpr::Sub(a, b) => pair("-", self.expr(a)?, self.expr(b)?, true),
            CExpr::Mul(a, b) => pair("*", self.expr(a)?, self.expr(b)?, false),
            CExpr::MulConst(a, k) => pair("*", self.expr(a)?, k.to_string(), false),
            CExpr::DivConst(a, k) => pair("/", self.expr(a)?, k.to_string(), true),
            CExpr::RemConst(a, k) => pair("%", self.expr(a)?, k.to_string(), true),
            CExpr::AndConst(a, k) => pair("&", self.expr(a)?, k.to_string(), true),
            CExpr::ShrConst(a, k) => pair(">>", self.expr(a)?, k.to_string(), true),
        })
    }

    /// Sums and products of constants are one constant.
    fn constant(&self, e: &CExpr) -> Option<i128> {
        match e {
            CExpr::Int(k) => Some(*k),
            CExpr::Place(p) if p.fields.is_empty() && !p.len => match self.root(&p.root)? { Root::Value(k) => Some(k), Root::At(..) => None },
            CExpr::Add(a, b) => self.constant(a)?.checked_add(self.constant(b)?),
            CExpr::Sub(a, b) => self.constant(a)?.checked_sub(self.constant(b)?),
            CExpr::Mul(a, b) => self.constant(a)?.checked_mul(self.constant(b)?),
            CExpr::MulConst(a, k) => self.constant(a)?.checked_mul(*k),
            _ => None,
        }
    }

    fn root(&self, name: &str) -> Option<Root> {
        if let Some((at, ty)) = self.names.get(name) { return Some(Root::At(at.clone(), *ty)); }
        let (bits, ty) = named_const(self.prog, self.tcx, self.env, self.def, name)?;
        Some(Root::Value(int_value(self.tcx, ty, bits)?))
    }

    fn place(&self, p: &CPlace) -> Option<String> {
        let (mut text, mut ty) = match self.root(&p.root)? {
            Root::At(at, ty) => (at, ty),
            Root::Value(k) if p.fields.is_empty() && !p.len => return Some(k.to_string()),
            Root::Value(_) => return None,
        };
        for name in &p.fields {
            if let Some(t) = pointee(self.tcx, ty) { ty = t; }
            let owner = ty_to_string_paths(self.prog, self.tcx, ty);
            let TyKind::Adt(d, args, _) = *self.tcx.tys.kind(ty) else { return None };
            let i = self.tcx.adts.get(&d)?.variants.first()?.fields.iter().position(|f| self.prog.syms.str(f.name) == name)? as u32;
            ty = self.tcx.field_ty(self.prog, self.env, d, 0, i, self.tcx.tys.list(args));
            text.push_str(&format!(".{owner}#{i}"));
        }
        if p.len { text.push_str(".len"); }
        Some(format!("{text}:{}", ty_to_string_paths(self.prog, self.tcx, ty)))
    }
}
