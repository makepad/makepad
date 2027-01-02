// ported from N:rustc_middle/src/mir/interpret/queries.rs @8d1a764
use crate::consts::{GenericArg, ValTree};
use crate::program::{DefId, Program};
use crate::tcx::{Tcx, TypingEnv};
use crate::types::TyKind;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ConstEvalKey {
    pub typing_env: TypingEnv,
    pub def: DefId,
    pub args: Arc<[GenericArg]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorHandled { TooGeneric, Reported(ValTreeCreationError) }

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValTreeCreationError {
    NonSupportedType(crate::types::TyId), NodesOverflow, CyclicConst, ErrorHandled(&'static str),
    /// the constant's body has type errors, which are the report (rustc's AlreadyReported)
    Tainted,
}

pub type EvalToValTreeResult = Result<ValTree, ErrorHandled>;

/// queries.rs:58,90: one query identity for folding and execution:
/// (typing_env, definition, complete declaration args).
pub(crate) fn eval_to_valtree(tcx: &Tcx, prog: &Program, key: &ConstEvalKey) -> EvalToValTreeResult {
    match fold_to_valtree(tcx, prog, key, false) {
        Folded::Value(value) => value,
        // rustc_const_eval interpret/eval_context.rs load_mir: a body tainted by errors is not
        // evaluated (throw_inval!(AlreadyReported)). Whether another evaluation ran it first, and on
        // which thread its errors were emitted, then changes nothing in the output.
        Folded::Execute(key) if tainted_body(tcx, prog, key.def) => Err(ErrorHandled::Reported(ValTreeCreationError::Tainted)),
        Folded::Execute(key) => match tcx.const_eval_provider {
            Some(provider) => (provider.evaluate)(provider.context, key.typing_env, key.def, &key.args),
            None => Err(evaluation_error()),
        },
    }
}

enum Folded { Value(EvalToValTreeResult), Execute(ConstEvalKey) }

/// A body of a checked crate with type errors: the check reports them as that body owner's
/// (anonymous constants included), so no evaluation of it runs or reports. Outside the checked
/// crates a body's build is its report (`makepad run` notes the errors of the code it builds),
/// so it is evaluated as before.
pub fn tainted_body(tcx: &Tcx, prog: &Program, def: DefId) -> bool {
    tcx.validates(prog, prog.def(def).file) && !tcx.typeck(prog, def).errors.is_empty()
}

/// RELOAD' (lead design, round 33): the value of `def` by const folding alone, never by the
/// executable provider -- named constants it reads are folded the same way, not through the
/// query cache (a cached value may have come from running code). None: the value needs the
/// executable provider. A live reload compares discriminants with it without running pending
/// code; where it succeeds, eval_to_valtree folds to the same value.
/// A cycle (which the query engine would report) is not folded here.
pub fn fold_without_execution(tcx: &Tcx, prog: &Program, typing_env: TypingEnv, def: DefId) -> Option<EvalToValTreeResult> {
    let _cycle = crate::cycle::enter(crate::cycle::Kind::Fold, def.0, 0).ok()?;
    let folded = fold_to_valtree(tcx, prog, &ConstEvalKey { typing_env, def, args: Arc::from([]) }, true);
    match folded {
        Folded::Value(value) => Some(value),
        Folded::Execute(_) => None,
    }
}

fn fold_to_valtree(tcx: &Tcx, prog: &Program, key: &ConstEvalKey, fold_only: bool) -> Folded {
    use crate::consts::ScalarInt;
    let resolved;
    let key = if prog.def(key.def).kind == crate::program::DefKind::AssocConst {
        let mut compact = Vec::new();
        for arg in key.args.iter() {
            match *arg {
                GenericArg::Lifetime(_) => {},
                GenericArg::Type(t) => compact.push(t),
                GenericArg::Const(c) => compact.push(tcx.tys.intern(TyKind::Const(c))),
            }
        }
        let instance = match tcx.resolve_instance_raw(prog, key.typing_env, key.def, &compact) {
            Ok(instance) => instance,
            Err(crate::next_solver::codegen::CodegenObligationError::Ambiguity) => return Folded::Value(Err(ErrorHandled::TooGeneric)),
            Err(_) => return Folded::Value(Err(evaluation_error())),
        };
        let crate::instance::InstanceKind::Item(def) = instance.def else { return Folded::Value(Err(evaluation_error())); };
        resolved = ConstEvalKey { typing_env: key.typing_env, def, args: instance.args_slice(&tcx.tys).into() };
        &resolved
    } else { key };
    let def = prog.def(key.def);
    let Some(body) = const_body(prog, key.def) else { return Folded::Value(Err(evaluation_error())) };
    let state = crate::tcx::EvalState::new();
    state.fold_only.set(fold_only);
    let cx = crate::tcx::EvalCx::new(prog, &tcx, key.typing_env, &state);
    let env = tcx.item_env(prog, key.def);
    let mut compact = Vec::new();
    for arg in key.args.iter() {
        match *arg {
            GenericArg::Lifetime(_) => {},
            GenericArg::Type(ty) => compact.push(ty),
            GenericArg::Const(ct) => compact.push(tcx.tys.intern(TyKind::Const(ct))),
        }
    }
    state.const_generic_frame.replace(Some((key.def, env, compact)));
    let Ok(ty) = tcx.type_of(prog, key.def) else { return Folded::Value(Err(evaluation_error())) };
    let ty = tcx.instantiate_ty(prog, key.def, &key.args, ty);
    let ty = if !fold_only
        && !key.typing_env.mode.is_erased_not_coherence()
        && !key.typing_env.mode.is_coherence()
        && matches!(tcx.tys.kind(ty), TyKind::Alias(..))
    {
        match tcx.try_normalize_erasing_regions(prog, key.typing_env, ty) {
            Ok(norm) => norm,
            Err(_) => {
                if tcx.tys.flags(ty).intersects(crate::types::TypeFlags::HAS_TY_PARAM) {
                    return Folded::Value(Err(ErrorHandled::TooGeneric));
                }
                match key.typing_env.mode {
                    crate::tcx::TypingMode::PostAnalysis | crate::tcx::TypingMode::Codegen => {
                        return Folded::Value(Err(ErrorHandled::Reported(ValTreeCreationError::NonSupportedType(ty))));
                    }
                    _ => ty,
                }
            }
        }
    } else {
        ty
    };
    if !fold_only {
        if tcx.tys.flags(ty).intersects(crate::types::TypeFlags::HAS_TY_PARAM) {
            return Folded::Value(Err(ErrorHandled::TooGeneric));
        }
        if matches!(tcx.tys.kind(ty), TyKind::Alias(..)) {
            match key.typing_env.mode {
                crate::tcx::TypingMode::PostAnalysis | crate::tcx::TypingMode::Codegen => {
                    return Folded::Value(Err(ErrorHandled::Reported(ValTreeCreationError::NonSupportedType(ty))));
                }
                crate::tcx::TypingMode::Coherence => {
                    return Folded::Value(Err(ErrorHandled::TooGeneric));
                }
                _ => {}
            }
        }
    }
    let value = crate::const_fold::eval_query_expr(&cx, prog, tcx, def.file, def.scope, body, ty);
    let value = match value {
        Some(value) => value,
        None if state.const_too_generic.get() => return Folded::Value(Err(ErrorHandled::TooGeneric)),
        None => return Folded::Execute(key.clone()),
    };
    let size = match tcx.tys.kind(ty) {
        TyKind::Int(p) => tcx.tys.int_info(*p).0 as u8,
        TyKind::Bool => 1,
        TyKind::Char => 4,
        _ => return Folded::Value(Err(ErrorHandled::Reported(ValTreeCreationError::NonSupportedType(ty)))),
    };
    Folded::Value(Ok(ValTree::from_scalar_int(&tcx.tys, ScalarInt::truncate_from_uint(value as u128, size).0)))
}

/// The compiler registers the executable-body provider when the Unit is pinned.
/// The context remains valid for the lifetime of its Tcx.
#[derive(Clone, Copy)]
pub struct ConstEvalProvider {
    pub context: usize,
    pub evaluate: fn(usize, TypingEnv, DefId, &[GenericArg]) -> EvalToValTreeResult,
}

pub fn const_body(prog: &Program, def: DefId) -> Option<relax_front::ast::ExprId> {
    use crate::program::DefKind;
    use relax_front::def_collector::NodeId;
    let d = prog.def(def);
    match d.kind {
        DefKind::AnonConst => match prog.def_node(def) {
            Some((_, NodeId::AnonConst(expr) | NodeId::InlineConst(expr))) => Some(expr),
            _ => None,
        },
        DefKind::Const | DefKind::AssocConst | DefKind::Static => prog.const_body(d.file, d.item).ok().flatten(),
        _ => None,
    }
}

pub fn evaluation_error() -> ErrorHandled {
    ErrorHandled::Reported(ValTreeCreationError::ErrorHandled("constant evaluation failed"))
}

#[cfg(test)]
mod tests;
pub mod interp;
