//! Every contract of the checked crates as a reviewer reads it: what it says, whether its body
//! was proved, its digest, and whether O3 can use it.
use super::*;
use crate::diag::quote;
use crate::program::{DefKind, Prim, NO_DEF};
use crate::tcx::{Tcx, TypingEnv};
use crate::types::{TyId, TyKind};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Proved,
    /// The codes of what does not hold.
    Failed(Vec<String>),
    /// Why no body was checked.
    Unchecked(&'static str),
}

#[derive(Clone, Debug)]
pub struct ContractAudit {
    pub def: DefId,
    pub item: String,
    pub file: String,
    pub line: u32,
    pub col: u32,
    pub contracts: Vec<String>,
    /// The trait method whose contracts these are, for an implementation that inherits them.
    pub inherited: Option<String>,
    pub verdict: Verdict,
    /// `None`: a predicate the prover cannot read.
    pub digest: Option<[u8; 32]>,
    /// `Err`: the first rule that keeps O3 from using the contract at any call site.
    pub o3: Result<(), String>,
}

/// The contracts of `crates` in source order. `summary` gives a checked body's proof,
/// `in_registers` whether a returned type needs no memory.
pub fn audit_contracts<'a>(prog: &Program, tcx: &Tcx, crates: &[bool], summary: impl Fn(DefId) -> Option<&'a BodyContractSummary>,
    in_registers: impl Fn(TyId) -> bool) -> Vec<ContractAudit> {
    if !has_contracts(prog) { return Vec::new(); }
    let env = TypingEnv::fully_monomorphized(prog);
    let mut rows = Vec::new();
    for i in 0..prog.defs.len() {
        let d = DefId(i as u32);
        let def = prog.def(d);
        if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn) || crates.get(def.krate as usize) != Some(&true) || !prog.is_live_def(d) { continue; }
        let mut attrs = fn_contracts(prog, d);
        let mut declared = d;
        if attrs.is_empty() {
            let Some(&decl) = prog.trait_item_def_id.get(&d) else { continue };
            attrs = fn_contracts(prog, decl);
            declared = decl;
        }
        if attrs.is_empty() { continue; }
        let body = crate::borrowck::body::CheckedBody::item(prog, d).is_some();
        let found = summary(d);
        let verdict = match found {
            _ if !body => Verdict::Unchecked("a declaration: each implementation is proved"),
            None => Verdict::Unchecked("the check stopped before this body"),
            Some(s) if s.verified() => Verdict::Proved,
            Some(s) => {
                let mut codes: Vec<_> = s.diagnostics.iter().map(|d| d.code.clone()).collect();
                codes.sort();
                codes.dedup();
                Verdict::Failed(codes)
            }
        };
        let file = &prog.files[def.file as usize];
        let (line, col) = file.error_line_col(file.ast.item(def.item).lo);
        rows.push(ContractAudit {
            def: d, item: prog.def_path(d), file: prog.file_paths[def.file as usize].to_string(), line: line as u32, col: col as u32,
            contracts: attrs.iter().map(|(_, c)| c.to_string()).collect(),
            inherited: (declared != d).then(|| prog.def_path(declared)),
            digest: contract_digest(prog, tcx, env, declared, &attrs),
            o3: o3_rule(prog, tcx, d, &attrs, &verdict, found, &in_registers),
            verdict,
        });
    }
    rows.sort_by(|a, b| (&a.file, a.line, a.col).cmp(&(&b.file, b.line, b.col)));
    rows
}

fn unsigned(tcx: &Tcx, ty: TyId) -> bool {
    matches!(tcx.tys.kind(ty), TyKind::Int(Prim::U8 | Prim::U16 | Prim::U32 | Prim::U64 | Prim::Usize))
}

/// The declaration's part of what `jit/optimize.rs` `contracts` (`clean`, `callee_witness`,
/// `predicates`) asks of a callee, in its order. A call site has rules of its own: one contract
/// call in a caller without `requires`. `check.rs` tests the two against each other.
fn o3_rule(prog: &Program, tcx: &Tcx, d: DefId, attrs: &[(u32, Contract)], verdict: &Verdict, summary: Option<&BodyContractSummary>,
    in_registers: &impl Fn(TyId) -> bool) -> Result<(), String> {
    let no = |why: &str| Err(why.to_string());
    let def = prog.def(d);
    if def.kind != DefKind::Fn {
        return no(if def.parent != NO_DEF && prog.def(def.parent).kind == DefKind::Trait { "a trait method: O3 uses the contracts of free functions only" }
            else { "a method: O3 uses the contracts of free functions only" });
    }
    let Some(types) = tcx.fn_sig(prog, d) else { return no("no signature") };
    if types.n_generics != 0 { return no("a generic function: O3 uses the contracts of non-generic functions only"); }
    if *verdict != Verdict::Proved { return no("its body is not proved"); }
    if summary.is_some_and(|s| !s.verified_calls.is_empty()) { return no("its proof relies on another contract"); }
    if types.header.abi != crate::types::Abi::Rust { return no("not the Rust calling convention"); }
    if matches!(tcx.tys.kind(types.ret), TyKind::Alias(..)) { return no("its result is an opaque type"); }
    if !in_registers(types.ret) { return no("its result is returned through memory"); }
    let file = &prog.files[def.file as usize];
    let crate::ast::ItemKind::Fn(sig, ..) = file.ast.item(def.item).kind else { return no("no signature") };
    let mut leaves = Vec::new();
    for (p, &ty) in file.ast.list(file.ast.fn_sig(sig).params).iter().zip(types.params(&tcx.tys)) {
        let name = match file.ast.pat(p.pat) {
            crate::ast::Pat::Ident { name, by_ref: false, sub, .. } if sub.get().is_none() => file.text(*name),
            _ => return no("a parameter is a pattern, not a name"),
        };
        let len = matches!(*tcx.tys.kind(ty), TyKind::Ref(_, t, _) if matches!(tcx.tys.kind(t), TyKind::Slice(_)));
        if !len && !unsigned(tcx, ty) {
            return Err(format!("parameter `{name}` is `{}`: only unsigned integers up to 64 bits and slices are bound", crate::typeck::ty_to_string(false, prog, tcx, ty)));
        }
        leaves.push((name, len));
    }
    let mut usable = false;
    for (_, c) in attrs {
        if matches!(c.binder, CBinder::Some(_) | CBinder::Ok(_)) { continue; }
        let binds = |x: &CExpr| {
            let CExpr::Place(p) = x else { return false };
            p.fields.is_empty() && if c.kind == ContractKind::Ensures && c.ret_name() == Some(p.root.as_str()) { !p.len && unsigned(tcx, types.ret) }
                else { leaves.iter().any(|&(name, len)| name == p.root && len == p.len) }
        };
        let need = |xs: &[&CExpr], atom: &CAtom| match xs.iter().all(|x| binds(x)) {
            true => Ok(true),
            false => Err(format!("`{atom}` compares more than parameters, slice lengths and the result")),
        };
        for clause in c.clauses.iter().filter(|c| c.guard.is_none()) {
            let atom = &clause.atom;
            let CAtom::Cmp(a, op, b) = atom else { continue };
            usable |= match (a, op, b) {
                (CExpr::RemConst(x, m), CRel::Eq, CExpr::Int(r)) if *r >= 0 && r < m => need(&[&**x], atom)?,
                (CExpr::Mul(x, y), CRel::Le, l) => need(&[&**x, &**y, l], atom)?,
                (_, CRel::Ne, CExpr::Int(0)) => need(&[a], atom)?,
                (_, _, CExpr::Int(k)) if (0..=u64::MAX as i128).contains(k) => {
                    if *op == CRel::Ne || *op == CRel::Lt && *k == 0 || *op == CRel::Gt && *k == u64::MAX as i128 { false } else { need(&[a], atom)? }
                }
                _ => *op != CRel::Ne && binds(a) && binds(b),
            };
        }
    }
    if usable { Ok(()) } else { no("no clause has a form O3 reads") }
}

impl ContractAudit {
    pub fn digest_hex(&self) -> Option<String> {
        self.digest.map(|d| d.iter().map(|b| format!("{b:02x}")).collect())
    }

    /// `file:line:col: item`, then one indented line a fact.
    pub fn text(&self) -> String {
        let mut out = format!("{}:{}:{}: {}", self.file, self.line, self.col, self.item);
        for c in &self.contracts { out.push_str(&format!("\n    {c}")); }
        if let Some(from) = &self.inherited { out.push_str(&format!("\n    declared by {from}")); }
        out.push_str(&match &self.verdict {
            Verdict::Proved => "\n    proof: proved".to_string(),
            Verdict::Failed(codes) => format!("\n    proof: FAILED ({})", codes.join(", ")),
            Verdict::Unchecked(why) => format!("\n    proof: not checked ({why})"),
        });
        out.push_str(&match &self.o3 { Ok(()) => "\n    O3: usable".to_string(), Err(rule) => format!("\n    O3: not usable ({rule})") });
        out.push_str(&format!("\n    digest: {}", self.digest_hex().unwrap_or_else(|| "none (unsupported predicate)".into())));
        out
    }

    /// One line of the check's JSON stream.
    pub fn to_json(&self) -> String {
        let list = |xs: &[String]| xs.iter().map(|x| quote(x)).collect::<Vec<_>>().join(",");
        let or_null = |x: Option<&str>| x.map_or("null".to_string(), quote);
        let (proof, codes, why) = match &self.verdict {
            Verdict::Proved => ("proved", String::new(), None),
            Verdict::Failed(codes) => ("failed", list(codes), None),
            Verdict::Unchecked(why) => ("not_checked", String::new(), Some(*why)),
        };
        format!("{{\"type\":\"contract\",\"item\":{},\"file\":{},\"line\":{},\"col\":{},\"contracts\":[{}],\"inherited_from\":{},\"proof\":\"{proof}\",\"errors\":[{codes}],\"not_checked\":{},\"digest\":{},\"o3_usable\":{},\"o3_refusal\":{}}}",
            quote(&self.item), quote(&self.file), self.line, self.col, list(&self.contracts), or_null(self.inherited.as_deref()), or_null(why),
            or_null(self.digest_hex().as_deref()), self.o3.is_ok(), or_null(self.o3.as_ref().err().map(String::as_str)))
    }
}
