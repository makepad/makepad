//! Declaration types, regions and constants in structural form. A definition is
//! a full path operand, so neither side depends on the other's interner.
//! Inference variables, placeholders and closures belong to one body's check
//! and have no declaration spelling.
#![forbid(unsafe_code)]

use super::{codec::{bytes, Wire}, AliasForm, Binder, Clause, Callable, Contract, DefPath, Error, Normalization, Parameter,
    Polarity, Predicate, Receiver, Signature, Term, TermBytes, TermData, TraitRef};
use crate::cache::pool_symbols::DefBytes;
use relax_front::program::{DefId, Prim};
use relax_front::target_features::{rust_target_features, Arch, TargetFeature, TargetFeatureKind};
use relax_pool_wire::WireReader;
use relax_types::consts::{AliasConst, AliasConstKind, AliasConstTag, BoundConst, Const, ConstKind, GenericArg,
    IsRigid, ParamConst, ScalarInt, ValTree, ValTreeKind, Value};
use relax_types::next_solver::{self as solver, AliasTerm, BoundVariableKind, ClauseKind, ClausePolarity,
    CoercePredicate, NormalizesTo, PackedBoundVar, PredicateKind, ProjectionClause, SubtypePredicate, TraitClause};
use relax_types::tcx::{outlives::{OutlivesPredicate, RegionContract}, FnSigCold,
    FnSigFlags, FnSigT, TyKey};
use relax_types::types::{variance::GenericIndices, Abi, AliasTy, AliasTyKind, BoundRegionKind, BoundTy, BoundTyKind,
    BoundVar, FnHeader, LateParamKind, LifetimeId, List, RegionArgsId, RegionId, RegionKind, RegionScope, Safety,
    TyId, TyKind, TyList, Types};

pub(super) const UNSETTLED: Error = Error::Corrupt("unsettled declaration term");

/// `path` names any definition a term mentions, and records the foreign ones.
pub(super) struct Encoder<'a> {
    pub tys: &'a Types,
    pub path: &'a dyn Fn(DefId) -> Result<DefPath, Error>,
}

impl Encoder<'_> {
    fn def(&self, d: DefId, out: &mut TermData) -> Result<(), Error> {
        out.paths.push((self.path)(d)?);
        Ok(())
    }

    fn each<T: Copy>(&self, items: &[T], out: &mut TermData, mut f: impl FnMut(T, &mut TermData) -> Result<(), Error>) -> Result<(), Error> {
        u32::try_from(items.len()).map_err(|_| Error::Overflow)?.put(&mut out.code)?;
        for &x in items { f(x, out)?; }
        Ok(())
    }

    fn tys(&self, l: TyList, out: &mut TermData) -> Result<(), Error> {
        self.each(self.tys.list(l), out, |t, out| self.put_ty(t, out))
    }

    fn regions(&self, r: RegionArgsId, out: &mut TermData) -> Result<(), Error> {
        self.each(self.tys.region_args(r), out, |r, out| self.put_region(r, out))
    }

    fn put_ty(&self, t: TyId, out: &mut TermData) -> Result<(), Error> {
        let mut prim = |p: Prim| { out.code.push(0); p.put(&mut out.code) };
        match *self.tys.kind(t) {
            TyKind::Bool => prim(Prim::Bool)?,
            TyKind::Char => prim(Prim::Char)?,
            TyKind::Str => prim(Prim::Str)?,
            TyKind::Int(p) | TyKind::Float(p) => prim(p)?,
            TyKind::Never => out.code.push(1),
            TyKind::Tuple(l) => { out.code.push(2); self.tys(l, out)?; }
            TyKind::Array(t, n) => { out.code.push(3); self.put_ty(t, out)?; self.put_const(n, out)?; }
            TyKind::Slice(t) => { out.code.push(4); self.put_ty(t, out)?; }
            TyKind::Ref(m, t, r) => { out.code.push(5); m.put(&mut out.code)?; self.put_ty(t, out)?; self.put_region(r, out)?; }
            TyKind::Ptr(m, t) => { out.code.push(6); m.put(&mut out.code)?; self.put_ty(t, out)?; }
            TyKind::Adt(d, args, regions) => { out.code.push(7); self.def(d, out)?; self.tys(args, out)?; self.regions(regions, out)?; }
            TyKind::Foreign(d) => { out.code.push(8); self.def(d, out)?; }
            TyKind::FnPtr(params, ret, header, bound) => {
                out.code.push(9);
                self.tys(params, out)?;
                self.put_ty(ret, out)?;
                header.abi.name().to_owned().put(&mut out.code)?;
                (header.safety == Safety::Unsafe).put(&mut out.code)?;
                header.c_variadic.put(&mut out.code)?;
                bound.put(&mut out.code)?;
            }
            TyKind::FnDef(d, args, regions) => { out.code.push(10); self.def(d, out)?; self.tys(args, out)?; self.regions(regions, out)?; }
            TyKind::Param(i) => { out.code.push(11); i.put(&mut out.code)?; }
            TyKind::Alias(rigid, alias) => {
                out.code.push(12);
                (rigid == IsRigid::Yes).put(&mut out.code)?;
                alias_form(alias.kind).put(&mut out.code)?;
                self.def(alias.kind.def_id(), out)?;
                self.tys(alias.args, out)?;
                self.regions(alias.regions, out)?;
            }
            TyKind::Dyn(d, args, bindings, regions, object, bound, autos) => {
                out.code.push(13);
                self.def(d, out)?;
                self.tys(args, out)?;
                self.each(self.tys.list(bindings), out, |(d, t, n), out| { self.def(d, out)?; self.put_ty(t, out)?; n.put(&mut out.code) })?;
                self.regions(regions, out)?;
                self.put_region(object, out)?;
                bound.put(&mut out.code)?;
                self.each(self.tys.list(autos), out, |d, out| self.def(d, out))?;
            }
            TyKind::Const(c) => { out.code.push(14); self.put_const(c, out)?; }
            TyKind::Error => out.code.push(15),
            TyKind::Bound(depth, BoundTy { var, kind }) => {
                out.code.push(16);
                depth.put(&mut out.code)?;
                var.0.put(&mut out.code)?;
                match kind { BoundTyKind::Anon => out.code.push(0), BoundTyKind::Param(d) => { out.code.push(1); self.def(d, out)?; } }
            }
            TyKind::Shape(_) | TyKind::Infer(_) | TyKind::IntVar(_) | TyKind::FloatVar(_) | TyKind::Closure(..) | TyKind::Placeholder(_) => return Err(UNSETTLED),
        }
        Ok(())
    }

    fn put_region(&self, r: RegionId, out: &mut TermData) -> Result<(), Error> {
        match self.tys.region_kind(r) {
            RegionKind::ReErased => out.code.push(0),
            RegionKind::ReStatic => out.code.push(1),
            RegionKind::ReEarlyParam(i) => { out.code.push(2); i.put(&mut out.code)?; }
            RegionKind::ReBound(depth, var) => { out.code.push(3); depth.put(&mut out.code)?; var.0.put(&mut out.code)?; }
            RegionKind::ReLateParam(RegionScope::Item(owner), kind) => {
                out.code.push(4);
                self.def(owner, out)?;
                match kind {
                    LateParamKind::Anon(i) => { out.code.push(0); i.put(&mut out.code)?; }
                    LateParamKind::Named(d) => { out.code.push(1); self.def(d, out)?; }
                    LateParamKind::ClosureEnv => out.code.push(2),
                }
            }
            RegionKind::ReError => out.code.push(5),
            RegionKind::ReVar(_) | RegionKind::RePlaceholder { .. } | RegionKind::ReLateParam(RegionScope::Closure { .. }, _) => return Err(UNSETTLED),
        }
        Ok(())
    }

    fn put_const(&self, c: Const, out: &mut TermData) -> Result<(), Error> {
        match self.tys.const_kind(c) {
            ConstKind::Param(p) => { out.code.push(0); p.index.put(&mut out.code)?; }
            ConstKind::Bound(depth, b) => { out.code.push(1); depth.put(&mut out.code)?; b.var.0.put(&mut out.code)?; }
            ConstKind::Alias(rigid, alias) => {
                out.code.push(2);
                (rigid == IsRigid::Yes).put(&mut out.code)?;
                const_form(alias.kind.tag()).put(&mut out.code)?;
                self.def(alias.kind.def_id(), out)?;
                self.each(self.tys.list(alias.args), out, |a, out| self.put_arg(a, out))?;
            }
            ConstKind::Value(value) => {
                out.code.push(3);
                self.put_ty(value.ty, out)?;
                match value.valtree.kind(self.tys) {
                    ValTreeKind::Leaf(x) => { out.code.push(0); x.size().put(&mut out.code)?; x.to_bits(x.size()).put(&mut out.code)?; }
                    ValTreeKind::Branch(all) => { out.code.push(1); self.each(all, out, |c, out| self.put_const(c, out))?; }
                }
            }
            ConstKind::Error => out.code.push(4),
            ConstKind::Infer(_) | ConstKind::Placeholder(_) => return Err(UNSETTLED),
        }
        Ok(())
    }

    fn put_arg(&self, a: GenericArg, out: &mut TermData) -> Result<(), Error> {
        match a {
            GenericArg::Lifetime(r) => { out.code.push(0); self.put_region(r, out) }
            GenericArg::Type(t) => { out.code.push(1); self.put_ty(t, out) }
            GenericArg::Const(c) => { out.code.push(2); self.put_const(c, out) }
        }
    }

    pub fn ty(&self, t: TyId) -> Result<TermBytes, Error> {
        let mut out = TermData::default();
        self.put_ty(t, &mut out)?;
        Ok(TermBytes::new(out))
    }

    pub fn region(&self, r: RegionId) -> Result<Term, Error> {
        if let RegionKind::ReBound(binder, var) = self.tys.region_kind(r) { return Ok(Term::Region { binder, index: var.0 }); }
        let mut out = TermData::default();
        self.put_region(r, &mut out)?;
        Ok(Term::Lifetime { region: TermBytes::new(out) })
    }

    fn constant(&self, c: Const) -> Result<Term, Error> {
        let ty = match self.tys.const_kind(c) { ConstKind::Value(v) => Some(self.ty(v.ty)?), _ => None };
        let mut out = TermData::default();
        self.put_const(c, &mut out)?;
        Ok(Term::Const { ty, value: TermBytes::new(out) })
    }

    /// A const argument in a type list is the type that wraps it.
    fn term(&self, t: TyId) -> Result<Term, Error> {
        if let TyKind::Const(c) = *self.tys.kind(t) { self.constant(c) } else { Ok(Term::Type { ty: self.ty(t)? }) }
    }

    fn arg(&self, a: GenericArg) -> Result<Term, Error> {
        match a {
            GenericArg::Lifetime(r) => self.region(r),
            GenericArg::Type(t) => Ok(Term::Type { ty: self.ty(t)? }),
            GenericArg::Const(c) => self.constant(c),
        }
    }

    /// Lifetimes first, then types and constants, as the two interned lists hold them.
    pub fn split_args(&self, regions: RegionArgsId, args: TyList) -> Result<Vec<Term>, Error> {
        self.tys.region_args(regions).iter().map(|&r| self.region(r))
            .chain(self.tys.list(args).iter().map(|&t| self.term(t))).collect()
    }

    fn solver_term(&self, t: solver::Term) -> Result<Term, Error> {
        match t { solver::Term::Ty(t) => Ok(Term::Type { ty: self.ty(t)? }), solver::Term::Const(c) => self.constant(c) }
    }

    fn normalization(&self, alias: AliasTerm, result: solver::Term) -> Result<Normalization, Error> {
        let result = self.solver_term(result)?;
        match alias {
            AliasTerm::Ty(t) => {
                let TyKind::Alias(rigid, alias) = *self.tys.kind(t) else { return Err(Error::Corrupt("projection term")) };
                Ok(Normalization { form: alias_form(alias.kind), rigid: rigid == IsRigid::Yes, item: (self.path)(alias.kind.def_id())?,
                    arguments: self.split_args(alias.regions, alias.args)?, result })
            }
            AliasTerm::Const { tag, def_id, args } => Ok(Normalization { form: const_form(tag), rigid: false, item: (self.path)(def_id)?,
                arguments: self.tys.list(args).iter().map(|&a| self.arg(a)).collect::<Result<_, _>>()?, result }),
        }
    }

    pub fn predicate(&self, p: &solver::Predicate) -> Result<Predicate, Error> {
        let binders = self.tys.list(p.bound_vars).iter().map(|v| Ok(match v.unpack() {
            BoundVariableKind::Ty => Binder::Type,
            BoundVariableKind::Const => Binder::Const,
            BoundVariableKind::Region(BoundRegionKind::Anon) => Binder::Region { name: None },
            BoundVariableKind::Region(BoundRegionKind::Named(id)) => Binder::Region { name: Some(((self.path)(id.owner)?, id.local)) },
        })).collect::<Result<_, Error>>()?;
        let clause = match p.kind {
            PredicateKind::Clause(c) => match c {
                ClauseKind::Trait(t) => Clause::Trait {
                    bound: TraitRef { definition: (self.path)(t.trait_ref.def_id)?,
                        arguments: self.tys.list(t.trait_ref.args).iter().map(|&a| self.arg(a)).collect::<Result<_, _>>()? },
                    polarity: polarity(t.polarity),
                },
                ClauseKind::Projection(p) => Clause::Projection { equation: self.normalization(p.projection_term, p.term)? },
                ClauseKind::RegionOutlives(a, b) => Clause::Outlives { longer: self.region(a)?, shorter: self.region(b)? },
                ClauseKind::TypeOutlives(t, r) => Clause::Outlives { longer: Term::Type { ty: self.ty(t)? }, shorter: self.region(r)? },
                ClauseKind::WellFormed(t) => Clause::WellFormed { term: self.solver_term(t)? },
                ClauseKind::ConstEvaluatable(c) => Clause::ConstEvaluatable { term: self.constant(c)? },
                ClauseKind::ConstArgHasType(c, t) => Clause::ConstHasType { term: self.constant(c)?, ty: self.ty(t)? },
            },
            PredicateKind::DynCompatible(d) => Clause::DynCompatible { definition: (self.path)(d)? },
            PredicateKind::Subtype(p) => Clause::Subtype { left: self.ty(p.a)?, right: self.ty(p.b)?, left_expected: p.a_is_expected },
            PredicateKind::Coerce(p) => Clause::Coerce { from: self.ty(p.a)?, to: self.ty(p.b)? },
            PredicateKind::ConstEquate(a, b) => Clause::Equal { left: self.constant(a)?, right: self.constant(b)? },
            PredicateKind::Ambiguous => Clause::Ambiguous,
            PredicateKind::NormalizesTo(p) => Clause::NormalizesTo { equation: self.normalization(p.alias, p.term)? },
        };
        Ok(Predicate { binders, clause })
    }

    /// Every slot in declaration order. A const slot's type is the one its own clause states.
    pub fn parameters(&self, g: &GenericIndices, clauses: &[solver::Predicate]) -> Result<Vec<Parameter>, Error> {
        let count = g.lifetimes.len() + g.types_consts.len();
        let mut slots = vec![None; count];
        let mut set = |i: u32, p| match slots.get_mut(i as usize) {
            Some(slot @ None) => { *slot = Some(p); Ok(()) }
            _ => Err(Error::Corrupt("generic indices")),
        };
        for &i in &g.lifetimes { set(i, Parameter::Lifetime)?; }
        for (compact, &i) in g.types_consts.iter().enumerate() {
            if !g.consts.contains(&i) { set(i, Parameter::Type)?; continue; }
            let ty = clauses.iter().find_map(|p| match p.kind {
                PredicateKind::Clause(ClauseKind::ConstArgHasType(c, t))
                    if self.tys.const_kind(c) == ConstKind::Param(ParamConst { index: compact as u32 }) => Some(t),
                _ => None,
            }).ok_or(Error::Corrupt("const parameter type"))?;
            set(i, Parameter::Const { ty: self.ty(ty)? })?;
        }
        slots.into_iter().collect::<Option<_>>().ok_or(Error::Corrupt("generic indices"))
    }

    fn outlives(&self, all: &[OutlivesPredicate]) -> Result<Vec<(Term, Term)>, Error> {
        all.iter().map(|p| Ok(match *p {
            OutlivesPredicate::Region(a, b) => (self.region(a)?, self.region(b)?),
            OutlivesPredicate::Type(t, r) => (Term::Type { ty: self.ty(t)? }, self.region(r)?),
        })).collect()
    }

    fn contract(&self, c: &RegionContract) -> Result<Contract, Error> {
        let tys = |v: &[TyId]| v.iter().map(|&t| self.ty(t)).collect::<Result<Vec<_>, _>>();
        Ok(Contract {
            callables: c.callable_signatures.iter().map(|s| Ok(Callable { parameter: s.param,
                trait_def: (self.path)(s.trait_def)?, signature: self.ty(s.signature)? })).collect::<Result<_, Error>>()?,
            regions: c.regions.iter().map(|(name, r)| Ok((name.clone(), self.region(*r)?))).collect::<Result<_, Error>>()?,
            outlives: self.outlives(&c.predicates)?, caller_outlives: self.outlives(&c.caller_predicates)?,
            assumed_wf: tys(&c.assumed_wf)?, type_names: c.type_names.clone(), own_types: c.own_types.clone(),
            trait_types: tys(&c.trait_types)?,
            trait_regions: c.trait_regions.iter().map(|&r| self.region(r)).collect::<Result<_, _>>()?,
        })
    }

    pub fn signature(&self, sig: &FnSigT, clauses: &[solver::Predicate]) -> Result<Signature, Error> {
        let contract = sig.region_contract();
        Ok(Signature {
            parameters: self.parameters(sig.generic_indices(), clauses)?,
            predicates: clauses.iter().map(|p| self.predicate(p)).collect::<Result<_, _>>()?,
            inputs: sig.params(self.tys).iter().map(|&t| self.ty(t)).collect::<Result<_, _>>()?,
            result: self.ty(sig.ret)?, abi: sig.header.abi.name().into(), flags: sig.flags.0,
            variadic: sig.header.c_variadic, requires_unsafe: sig.header.safety == Safety::Unsafe,
            target_features: sig.target_features().iter().map(|f| (f.name.into(), f.kind == TargetFeatureKind::Enabled)).collect(),
            bound_regions: sig.bound_regions, generics: sig.n_generics, parent_generics: sig.n_parent_generics,
            contract: (!contract.is_empty()).then(|| self.contract(contract)).transpose()?,
        })
    }
}

fn polarity(p: ClausePolarity) -> Polarity {
    match p { ClausePolarity::Positive => Polarity::Positive, ClausePolarity::Negative => Polarity::Negative }
}

fn alias_form(kind: AliasTyKind) -> AliasForm {
    match kind {
        AliasTyKind::Projection { .. } => AliasForm::Projection, AliasTyKind::Inherent { .. } => AliasForm::Inherent,
        AliasTyKind::Opaque { .. } => AliasForm::Opaque, AliasTyKind::Free { .. } => AliasForm::Free,
    }
}

fn const_form(tag: AliasConstTag) -> AliasForm {
    match tag {
        AliasConstTag::Projection => AliasForm::ConstProjection, AliasConstTag::InherentSelf => AliasForm::ConstInherentSelf,
        AliasConstTag::InherentImpl => AliasForm::ConstInherentImpl, AliasConstTag::Free => AliasForm::ConstFree,
        AliasConstTag::Anon => AliasForm::ConstAnon,
    }
}

fn type_alias(form: AliasForm, def_id: DefId) -> Result<AliasTyKind, Error> {
    Ok(match form {
        AliasForm::Projection => AliasTyKind::Projection { def_id }, AliasForm::Inherent => AliasTyKind::Inherent { def_id },
        AliasForm::Opaque => AliasTyKind::Opaque { def_id }, AliasForm::Free => AliasTyKind::Free { def_id },
        _ => return Err(Error::Corrupt("type alias form")),
    })
}

fn const_alias(form: AliasForm) -> Result<AliasConstTag, Error> {
    Ok(match form {
        AliasForm::ConstProjection => AliasConstTag::Projection, AliasForm::ConstInherentSelf => AliasConstTag::InherentSelf,
        AliasForm::ConstInherentImpl => AliasConstTag::InherentImpl, AliasForm::ConstFree => AliasConstTag::Free,
        AliasForm::ConstAnon => AliasConstTag::Anon,
        _ => return Err(Error::Corrupt("const alias form")),
    })
}

/// Interns into the receiving Tcx. `resolve` must answer from the pinned generation.
pub(super) struct Decoder<'a> {
    pub tys: &'a Types,
    pub resolve: &'a dyn Fn(&DefPath) -> Result<DefId, Error>,
}

struct TermReader<'a> {
    code: WireReader<'a>,
    paths: std::slice::Iter<'a, DefPath>,
}

impl<'a> std::ops::Deref for TermReader<'a> {
    type Target = WireReader<'a>;
    fn deref(&self) -> &Self::Target { &self.code }
}

impl std::ops::DerefMut for TermReader<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.code }
}

impl Decoder<'_> {
    fn def(&self, r: &mut TermReader<'_>) -> Result<DefId, Error> {
        (self.resolve)(r.paths.next().ok_or(Error::Corrupt("missing term path"))?)
    }

    fn each<T>(&self, r: &mut TermReader<'_>, mut f: impl FnMut(&mut TermReader<'_>) -> Result<T, Error>) -> Result<Vec<T>, Error> {
        let n = u32::get(r)? as usize;
        // A definition-only list (e.g. auto traits) consumes just paths.
        if n > r.remaining().saturating_add(r.paths.len()) { return Err(Error::Truncated); }
        (0..n).map(|_| f(r)).collect()
    }

    fn tys(&self, r: &mut TermReader<'_>) -> Result<TyList, Error> { Ok(self.tys.mk_list(&self.each(r, |r| self.get_ty(r))?)) }

    fn regions(&self, r: &mut TermReader<'_>) -> Result<RegionArgsId, Error> {
        Ok(self.tys.intern_region_args(&self.each(r, |r| self.get_region(r))?))
    }

    fn rigid(r: &mut TermReader<'_>) -> Result<IsRigid, Error> { Ok(if bool::get(r)? { IsRigid::Yes } else { IsRigid::No }) }

    fn get_ty(&self, r: &mut TermReader<'_>) -> Result<TyId, Error> {
        let kind = match r.u8()? {
            0 => return Ok(self.tys.prim(Prim::get(r)?)),
            1 => TyKind::Never,
            2 => TyKind::Tuple(self.tys(r)?),
            3 => TyKind::Array(self.get_ty(r)?, self.get_const(r)?),
            4 => TyKind::Slice(self.get_ty(r)?),
            5 => TyKind::Ref(bool::get(r)?, self.get_ty(r)?, self.get_region(r)?),
            6 => TyKind::Ptr(bool::get(r)?, self.get_ty(r)?),
            7 => TyKind::Adt(self.def(r)?, self.tys(r)?, self.regions(r)?),
            8 => TyKind::Foreign(self.def(r)?),
            9 => {
                let (params, ret) = (self.tys(r)?, self.get_ty(r)?);
                TyKind::FnPtr(params, ret, header(&String::get(r)?, bool::get(r)?, bool::get(r)?)?, u32::get(r)?)
            }
            10 => TyKind::FnDef(self.def(r)?, self.tys(r)?, self.regions(r)?),
            11 => TyKind::Param(u32::get(r)?),
            12 => {
                let (rigid, form, def) = (Self::rigid(r)?, AliasForm::get(r)?, self.def(r)?);
                TyKind::Alias(rigid, AliasTy { kind: type_alias(form, def)?, args: self.tys(r)?, regions: self.regions(r)? })
            }
            13 => {
                let (def, args) = (self.def(r)?, self.tys(r)?);
                let bindings = self.each(r, |r| Ok((self.def(r)?, self.get_ty(r)?, u32::get(r)?)))?;
                let (regions, object, bound) = (self.regions(r)?, self.get_region(r)?, u16::get(r)?);
                let autos = self.each(r, |r| self.def(r))?;
                TyKind::Dyn(def, args, self.tys.mk_list(&bindings), regions, object, bound, self.tys.mk_list(&autos))
            }
            14 => TyKind::Const(self.get_const(r)?),
            15 => TyKind::Error,
            16 => {
                let (depth, var) = (u32::get(r)?, BoundVar(u32::get(r)?));
                let kind = match r.u8()? { 0 => BoundTyKind::Anon, 1 => BoundTyKind::Param(self.def(r)?), _ => return Err(Error::Corrupt("bound type")) };
                TyKind::Bound(depth, BoundTy { var, kind })
            }
            _ => return Err(Error::Corrupt("type")),
        };
        Ok(self.tys.intern(kind))
    }

    fn get_region(&self, r: &mut TermReader<'_>) -> Result<RegionId, Error> {
        Ok(self.tys.intern_region(match r.u8()? {
            0 => RegionKind::ReErased,
            1 => RegionKind::ReStatic,
            2 => RegionKind::ReEarlyParam(u32::get(r)?),
            3 => RegionKind::ReBound(u32::get(r)?, BoundVar(u32::get(r)?)),
            4 => RegionKind::ReLateParam(RegionScope::Item(self.def(r)?), match r.u8()? {
                0 => LateParamKind::Anon(u32::get(r)?),
                1 => LateParamKind::Named(self.def(r)?),
                2 => LateParamKind::ClosureEnv,
                _ => return Err(Error::Corrupt("late region")),
            }),
            5 => RegionKind::ReError,
            _ => return Err(Error::Corrupt("region")),
        }))
    }

    fn get_const(&self, r: &mut TermReader<'_>) -> Result<Const, Error> {
        let kind = match r.u8()? {
            0 => ConstKind::Param(ParamConst { index: u32::get(r)? }),
            1 => ConstKind::Bound(u32::get(r)?, BoundConst { var: BoundVar(u32::get(r)?) }),
            2 => {
                let (rigid, form, def) = (Self::rigid(r)?, AliasForm::get(r)?, self.def(r)?);
                let args = self.each(r, |r| self.get_arg(r))?;
                ConstKind::Alias(rigid, AliasConst { kind: AliasConstKind::from_tag(const_alias(form)?, def), args: self.tys.mk_list(&args) })
            }
            3 => {
                let ty = self.get_ty(r)?;
                let valtree = match r.u8()? {
                    0 => {
                        let (size, bits) = (u8::get(r)?, u128::get(r)?);
                        if !matches!(size, 1 | 2 | 4 | 8 | 16) { return Err(Error::Corrupt("scalar size")); }
                        ValTree::from_scalar_int(self.tys, ScalarInt::try_from_uint(bits, size).ok_or(Error::Corrupt("scalar bits"))?)
                    }
                    1 => ValTree::from_branches(self.tys, &self.each(r, |r| self.get_const(r))?),
                    _ => return Err(Error::Corrupt("value tree")),
                };
                ConstKind::Value(Value { ty, valtree })
            }
            4 => ConstKind::Error,
            _ => return Err(Error::Corrupt("constant")),
        };
        Ok(self.tys.intern_const(kind))
    }

    fn get_arg(&self, r: &mut TermReader<'_>) -> Result<GenericArg, Error> {
        Ok(match r.u8()? {
            0 => GenericArg::Lifetime(self.get_region(r)?),
            1 => GenericArg::Type(self.get_ty(r)?),
            2 => GenericArg::Const(self.get_const(r)?),
            _ => return Err(Error::Corrupt("generic argument")),
        })
    }

    fn whole<T>(b: &TermBytes, f: impl FnOnce(&mut TermReader<'_>) -> Result<T, Error>) -> Result<T, Error> {
        let mut r = TermReader { code: WireReader::new(&b.code), paths: b.paths.iter() };
        let value = f(&mut r)?;
        r.code.finish()?;
        if r.paths.next().is_some() { return Err(Error::Corrupt("extra term path")); }
        Ok(value)
    }

    pub fn ty(&self, b: &TermBytes) -> Result<TyId, Error> { Self::whole(b, |r| self.get_ty(r)) }

    fn arg(&self, t: &Term) -> Result<GenericArg, Error> {
        Ok(match t {
            Term::Type { ty } => GenericArg::Type(self.ty(ty)?),
            Term::Const { value, .. } => GenericArg::Const(Self::whole(value, |r| self.get_const(r))?),
            Term::Region { binder, index } => GenericArg::Lifetime(self.tys.intern_region(RegionKind::ReBound(*binder, BoundVar(*index)))),
            Term::Lifetime { region } => GenericArg::Lifetime(Self::whole(region, |r| self.get_region(r))?),
        })
    }

    pub fn region(&self, t: &Term) -> Result<RegionId, Error> {
        match self.arg(t)? { GenericArg::Lifetime(r) => Ok(r), _ => Err(Error::Corrupt("lifetime term")) }
    }

    fn constant(&self, t: &Term) -> Result<Const, Error> {
        match self.arg(t)? { GenericArg::Const(c) => Ok(c), _ => Err(Error::Corrupt("constant term")) }
    }

    fn solver_term(&self, t: &Term) -> Result<solver::Term, Error> {
        match self.arg(t)? {
            GenericArg::Type(t) => Ok(solver::Term::Ty(t)),
            GenericArg::Const(c) => Ok(solver::Term::Const(c)),
            GenericArg::Lifetime(_) => Err(Error::Corrupt("solver term")),
        }
    }

    pub fn split_args(&self, terms: &[Term]) -> Result<(RegionArgsId, TyList), Error> {
        let (mut regions, mut types) = (Vec::new(), Vec::new());
        for t in terms {
            match self.arg(t)? {
                GenericArg::Lifetime(r) if types.is_empty() => regions.push(r),
                GenericArg::Lifetime(_) => return Err(Error::Corrupt("argument order")),
                GenericArg::Type(t) => types.push(t),
                GenericArg::Const(c) => types.push(self.tys.intern(TyKind::Const(c))),
            }
        }
        Ok((self.tys.intern_region_args(&regions), self.tys.mk_list(&types)))
    }

    fn args(&self, terms: &[Term]) -> Result<List<GenericArg>, Error> {
        Ok(self.tys.mk_list(&terms.iter().map(|t| self.arg(t)).collect::<Result<Vec<_>, _>>()?))
    }

    fn normalization(&self, n: &Normalization) -> Result<(AliasTerm, solver::Term), Error> {
        let (def_id, result) = ((self.resolve)(&n.item)?, self.solver_term(&n.result)?);
        if let Ok(kind) = type_alias(n.form.clone(), def_id) {
            let (regions, args) = self.split_args(&n.arguments)?;
            let rigid = if n.rigid { IsRigid::Yes } else { IsRigid::No };
            return Ok((AliasTerm::Ty(self.tys.intern(TyKind::Alias(rigid, AliasTy { kind, args, regions }))), result));
        }
        Ok((AliasTerm::Const { tag: const_alias(n.form.clone())?, def_id, args: self.args(&n.arguments)? }, result))
    }

    pub fn predicate(&self, p: &Predicate) -> Result<solver::Predicate, Error> {
        let bound = p.binders.iter().map(|b| Ok(PackedBoundVar::pack(match b {
            Binder::Type => BoundVariableKind::Ty,
            Binder::Const => BoundVariableKind::Const,
            Binder::Region { name: None } => BoundVariableKind::Region(BoundRegionKind::Anon),
            Binder::Region { name: Some((owner, local)) } =>
                BoundVariableKind::Region(BoundRegionKind::Named(LifetimeId { owner: (self.resolve)(owner)?, local: *local })),
        }))).collect::<Result<Vec<_>, Error>>()?;
        let kind = match &p.clause {
            Clause::Trait { bound, polarity } => PredicateKind::Clause(ClauseKind::Trait(TraitClause {
                trait_ref: solver::TraitRef { def_id: (self.resolve)(&bound.definition)?, args: self.args(&bound.arguments)? },
                polarity: self.polarity(polarity),
            })),
            Clause::Projection { equation } => {
                let (projection_term, term) = self.normalization(equation)?;
                PredicateKind::Clause(ClauseKind::Projection(ProjectionClause { projection_term, term }))
            }
            Clause::Outlives { longer, shorter } => PredicateKind::Clause(match self.outlives(longer, shorter)? {
                OutlivesPredicate::Region(a, b) => ClauseKind::RegionOutlives(a, b),
                OutlivesPredicate::Type(t, r) => ClauseKind::TypeOutlives(t, r),
            }),
            Clause::WellFormed { term } => PredicateKind::Clause(ClauseKind::WellFormed(self.solver_term(term)?)),
            Clause::ConstEvaluatable { term } => PredicateKind::Clause(ClauseKind::ConstEvaluatable(self.constant(term)?)),
            Clause::Equal { left, right } => PredicateKind::ConstEquate(self.constant(left)?, self.constant(right)?),
            Clause::ConstHasType { term, ty } => PredicateKind::Clause(ClauseKind::ConstArgHasType(self.constant(term)?, self.ty(ty)?)),
            Clause::DynCompatible { definition } => PredicateKind::DynCompatible((self.resolve)(definition)?),
            Clause::Subtype { left, right, left_expected } => PredicateKind::Subtype(SubtypePredicate {
                a_is_expected: *left_expected, a: self.ty(left)?, b: self.ty(right)? }),
            Clause::Coerce { from, to } => PredicateKind::Coerce(CoercePredicate { a: self.ty(from)?, b: self.ty(to)? }),
            Clause::Ambiguous => PredicateKind::Ambiguous,
            Clause::NormalizesTo { equation } => {
                let (alias, term) = self.normalization(equation)?;
                PredicateKind::NormalizesTo(NormalizesTo { alias, term })
            }
        };
        Ok(solver::Predicate { kind, bound_vars: self.tys.mk_list(&bound) })
    }

    pub fn polarity(&self, p: &Polarity) -> ClausePolarity {
        match p { Polarity::Positive => ClausePolarity::Positive, Polarity::Negative => ClausePolarity::Negative }
    }

    fn outlives(&self, longer: &Term, shorter: &Term) -> Result<OutlivesPredicate, Error> {
        let shorter = self.region(shorter)?;
        Ok(match self.arg(longer)? {
            GenericArg::Lifetime(r) => OutlivesPredicate::Region(r, shorter),
            GenericArg::Type(t) => OutlivesPredicate::Type(t, shorter),
            GenericArg::Const(_) => return Err(Error::Corrupt("outlives term")),
        })
    }

    fn contract(&self, c: &Contract) -> Result<RegionContract, Error> {
        let tys = |v: &[TermBytes]| v.iter().map(|t| self.ty(t)).collect::<Result<Vec<_>, _>>();
        let outlives = |v: &[(Term, Term)]| v.iter().map(|(a, b)| self.outlives(a, b)).collect::<Result<Vec<_>, _>>();
        // Only the Tcx's own image codec can make these rows from outside its crate.
        let callables = c.callables.iter().map(|s| Ok((s.parameter, ((self.resolve)(&s.trait_def)?, self.ty(&s.signature)?))))
            .collect::<Result<Vec<_>, Error>>()?;
        let mut image = Vec::new();
        crate::crate_image::Codec::put(&callables, &mut image);
        Ok(RegionContract {
            callable_signatures: crate::crate_image::Codec::get(&mut crate::crate_image::Decode::new(&image)).ok_or(Error::Corrupt("callable signature"))?,
            regions: c.regions.iter().map(|(name, r)| Ok((name.clone(), self.region(r)?))).collect::<Result<_, Error>>()?,
            predicates: outlives(&c.outlives)?, caller_predicates: outlives(&c.caller_outlives)?,
            assumed_wf: tys(&c.assumed_wf)?, type_names: c.type_names.clone(), own_types: c.own_types.clone(),
            trait_types: tys(&c.trait_types)?,
            trait_regions: c.trait_regions.iter().map(|r| self.region(r)).collect::<Result<_, _>>()?,
        })
    }

    pub fn signature(&self, s: &Signature) -> Result<FnSigT, Error> {
        let params = s.inputs.iter().map(|t| self.ty(t)).collect::<Result<Vec<_>, _>>()?;
        let cold = FnSigCold {
            region_contract: s.contract.as_ref().map(|c| self.contract(c)).transpose()?.unwrap_or_default(),
            generic_indices: generic_indices(&s.parameters),
            target_features: s.target_features.iter().map(|(name, enabled)| feature(name, *enabled)).collect::<Result<_, _>>()?,
        };
        Ok(FnSigT {
            cold: cold.boxed(), params: self.tys.mk_list(&params), ret: self.ty(&s.result)?, bound_regions: s.bound_regions,
            n_generics: s.generics, n_parent_generics: s.parent_generics,
            header: header(&s.abi, s.requires_unsafe, s.variadic)?, flags: FnSigFlags(s.flags),
        })
    }
}

fn header(abi: &str, requires_unsafe: bool, c_variadic: bool) -> Result<FnHeader, Error> {
    Ok(FnHeader { safety: if requires_unsafe { Safety::Unsafe } else { Safety::Safe },
        abi: Abi::from_name(abi).ok_or(Error::Corrupt("ABI"))?, c_variadic })
}

/// The compiler's own spelling of the feature, whose lifetime a signature needs.
fn feature(name: &str, enabled: bool) -> Result<TargetFeature, Error> {
    let known = [Arch::X86_64, Arch::AArch64].into_iter().flat_map(rust_target_features).find(|f| f.0 == name);
    Ok(TargetFeature { name: known.ok_or(Error::Corrupt("target feature"))?.0,
        kind: if enabled { TargetFeatureKind::Enabled } else { TargetFeatureKind::Implied } })
}

/// The dispatch head of an inherent impl's receiver.
pub(super) fn receiver(key: TyKey, path: &dyn Fn(DefId) -> Result<DefPath, Error>) -> Result<Receiver, Error> {
    Ok(match key {
        TyKey::Prim(prim) => Receiver::Primitive { prim }, TyKey::Adt(d) => Receiver::Adt { def: path(d)? },
        TyKey::Slice => Receiver::Slice, TyKey::Array => Receiver::Array, TyKey::Str => Receiver::Str,
        TyKey::Ref => Receiver::Reference, TyKey::Ptr => Receiver::Pointer, TyKey::Tuple => Receiver::Tuple,
        TyKey::FnPtr => Receiver::FnPtr, TyKey::Dyn(d) => Receiver::Dyn { principal: path(d)? },
        TyKey::Error => Receiver::Error, TyKey::Other => Receiver::Other,
    })
}

pub(super) fn generic_indices(parameters: &[Parameter]) -> GenericIndices {
    let mut g = GenericIndices::EMPTY;
    for (i, p) in parameters.iter().enumerate() {
        let i = i as u32;
        match p {
            Parameter::Lifetime => g.lifetimes.push(i),
            Parameter::Type => g.types_consts.push(i),
            Parameter::Const { .. } => { g.types_consts.push(i); g.consts.push(i); }
        }
    }
    g
}

/// The crate field of a definition path. Every path starts with its domain and
/// its crate, each as a tag, a length and its bytes.
pub(super) fn logical_crate(path: &DefBytes) -> Option<relax_pool_wire::Digest32> {
    let mut r = WireReader::new(&path.0);
    let mut field = |tag: u8| (r.u8().ok()? == tag).then(|| bytes(&mut r).ok()).flatten().map(<[u8]>::to_vec);
    field(0)?;
    field(1)?.try_into().ok().map(relax_pool_wire::Digest32)
}
