//! Effect checks share the type checker's definitions. Only the small, relocatable
//! summary survives the owner scope. The solver never needs a type interner index.
pub use relax_front::effects::*;

mod bounded_loop;
mod demand;
mod lock_rank;
mod summary;
mod solve;
mod codec;

pub(crate) use bounded_loop::{stable_iterators, stepped_iterator};
pub use summary::{summarize, summarize_with_contracts};
pub use demand::Demand;
pub use solve::{verify, verify_structured, verify_with, verify_fn, audit, audit_diagnostics, EffectHop, EffectViolation, ViolationKind};

use crate::program::{DefId, Program};

/// Index zero holds the item. Closure indices are local to this owner, so moving
/// another item in the file cannot invalidate a cached closure edge. No node at all: a body
/// no directive asks about (demand.rs).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BodyEffectSummary(Vec<Node>);

impl BodyEffectSummary {
    /// Translate the summary between live byte positions and stored token coordinates.
    pub(crate) fn map_positions(&mut self, map: impl Fn(u32) -> Option<u32>) -> Option<()> {
        for node in &mut self.0 {
            for (_, rel) in &mut node.drop_params { *rel = map(*rel)?; }
            for site in &mut node.sites { site.rel = map(site.rel)?; }
            for call in &mut node.calls { call.rel = map(call.rel)?; }
        }
        Some(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Node {
    /// A synthetic node contains the drop glue of a concrete type argument.
    drop_glue: bool,
    drop_params: Vec<(u32, u32)>,
    sites: Vec<Site>,
    calls: Vec<Call>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Site {
    bits: EffectBits,
    /// Effects for which an indirect call has no guarantee.
    open: EffectBits,
    rel: u32,
    name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Target {
    Item(DefId),
    Closure(u32),
    Param(u32),
    /// A homogeneous comparison on this type parameter.
    Compare(u32),
    /// In substitutions only. No user-defined comparison or destructor.
    Scalar,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Call {
    target: Target,
    rel: u32,
    held: Option<LockRank>,
    /// Substitutions of callable and comparable type parameters at this call site.
    args: Vec<(u32, Target)>,
    /// (parameter slot, owner-local node). Only activated if the callee drops that slot.
    drop_args: Vec<(u32, u32)>,
}

pub fn contract(prog: &Program, d: DefId) -> EffectContract {
    let mut c = crate::item_hints::effect_contract(prog, d);
    if let Some(&trait_item) = prog.trait_item_def_id.get(&d) {
        c.inherit(&crate::item_hints::effect_contract(prog, trait_item));
    }
    c
}

fn start(prog: &Program, d: DefId) -> u32 {
    let def = prog.def(d);
    prog.files[def.file as usize].ast.item(def.item).lo
}
