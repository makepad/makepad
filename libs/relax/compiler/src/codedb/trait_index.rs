//! Headers in eager collection order. A receiver head is for dispatch only.
//! The complete self type, arguments and predicates survive fast rejection.

use super::{DefPath, Function, TermBytes, Visibility};
use relax_front::program::Prim;
use relax_pool_wire::Digest32;

tagged! {
    Receiver {
        0 => Parameter { index: u32 }, 1 => Primitive { prim: Prim },
        2 => Adt { def: DefPath }, 3 => Slice, 4 => Array, 5 => Str,
        6 => Reference, 7 => Pointer, 8 => Tuple, 9 => FnPtr,
        10 => Dyn { principal: DefPath }, 11 => Error, 12 => Other,
    }
}

tagged! {
    #[derive(Hash)]
    Polarity { 0 => Positive, 1 => Negative }
}

tagged! {
    #[derive(Hash)]
    Parameter {
        0 => Lifetime, 1 => Type, 2 => Const { ty: TermBytes },
    }
}

tagged! {
    /// Bound terms use binder-relative indices. A settled constant carries both
    /// its type and its structural value. A generic one has no type of its own:
    /// the parameter or item it names declares that.
    #[derive(Hash)]
    Term {
        0 => Type { ty: TermBytes },
        1 => Const { ty: Option<TermBytes>, value: TermBytes },
        2 => Region { binder: u32, index: u32 },
        // Any lifetime that no enclosing binder binds.
        3 => Lifetime { region: TermBytes },
    }
}

tagged! {
    /// Which query resolves the alias. The item alone does not say.
    #[derive(Hash)]
    AliasForm {
        0 => Projection, 1 => Inherent, 2 => Opaque, 3 => Free,
        4 => ConstProjection, 5 => ConstInherentSelf, 6 => ConstInherentImpl, 7 => ConstFree, 8 => ConstAnon,
    }
}

tagged! {
    #[derive(Hash)]
    Binder { 0 => Type, 1 => Const, 2 => Region { name: Option<(DefPath, u32)> } }
}

record! {
    #[derive(Hash, Ord, PartialOrd)]
    TraitRef { definition: DefPath, arguments: Vec<Term> }
}

record! {
    #[derive(Hash, Ord, PartialOrd)]
    Normalization {
        form: AliasForm,
        rigid: bool,
        item: DefPath,
        /// A type alias lists its lifetimes first.
        arguments: Vec<Term>,
        result: Term,
    }
}

tagged! {
    #[derive(Hash)]
    Clause {
        0 => Trait { bound: TraitRef, polarity: Polarity },
        1 => Projection { equation: Normalization },
        2 => Outlives { longer: Term, shorter: Term },
        3 => WellFormed { term: Term },
        4 => ConstEvaluatable { term: Term },
        5 => Equal { left: Term, right: Term },
        6 => ConstHasType { term: Term, ty: TermBytes },
        7 => DynCompatible { definition: DefPath },
        8 => Subtype { left: TermBytes, right: TermBytes, left_expected: bool },
        9 => Coerce { from: TermBytes, to: TermBytes },
        10 => Ambiguous,
        11 => NormalizesTo { equation: Normalization },
    }
}

record! {
    #[derive(Hash)]
    Predicate { binders: Vec<Binder>, clause: Clause }
}

record! {
    #[derive(Hash)]
    Callable { parameter: u32, trait_def: DefPath, signature: TermBytes }
}

record! {
    /// The lifetime facts which selection erases and borrow checking needs.
    #[derive(Hash)]
    Contract {
        callables: Vec<Callable>,
        regions: Vec<(String, Term)>,
        outlives: Vec<(Term, Term)>,
        caller_outlives: Vec<(Term, Term)>,
        assumed_wf: Vec<TermBytes>,
        type_names: Vec<String>,
        own_types: Vec<Option<u32>>,
        trait_types: Vec<TermBytes>,
        trait_regions: Vec<Term>,
    }
}

record! {
    /// A trait's, ADT's or alias's generics. Functions and impls carry their own.
    GenericHeader { auto: bool, parameters: Vec<Parameter>, predicates: Vec<Predicate> }
}

record! {
    #[derive(Hash)]
    Signature {
        parameters: Vec<Parameter>,
        predicates: Vec<Predicate>,
        inputs: Vec<TermBytes>,
        result: TermBytes,
        abi: String,
        flags: u8,
        variadic: bool,
        requires_unsafe: bool,
        /// In declaration order. False is a feature another one implies.
        target_features: Vec<(String, bool)>,
        bound_regions: u32,
        generics: u32,
        parent_generics: u32,
        contract: Option<Contract>,
    }
}

record! {
    Coherence {
        local: bool,
        default_impl: bool,
        specialization_parent: Option<DefPath>,
        reservation: bool,
    }
}

record! {
    AssociatedItem {
        definition: DefPath,
        trait_item: Option<DefPath>,
        visibility: Visibility,
        defaulted: bool,
    }
}

record! {
    ImplHeader {
        definition: DefPath,
        /// None is an inherent impl. An unresolved trait requires recollection.
        /// The arguments omit Self and list lifetimes first, as the solver's row does.
        trait_ref: Option<TraitRef>,
        polarity: Polarity,
        receiver: Receiver,
        self_ty: TermBytes,
        parameters: Vec<Parameter>,
        predicates: Vec<Predicate>,
        items: Vec<AssociatedItem>,
        visibility: Visibility,
        coherence: Coherence,
    }
}

tagged! {
    ImplKey { 0 => Trait { definition: DefPath }, 1 => Inherent { head: Receiver } }
}

impl ImplHeader {
    pub fn key(&self) -> ImplKey {
        match &self.trait_ref {
            Some(tr) => ImplKey::Trait { definition: tr.definition.clone() },
            None => ImplKey::Inherent { head: self.receiver.clone() },
        }
    }

    pub fn is_blanket(&self) -> bool { matches!(self.receiver, Receiver::Parameter { .. }) }
}

record! {
    TargetLayout {
        target: Digest32,
        data_layout: Digest32,
        pointer_bits: u16,
        little_endian: bool,
        /// Measured type, size and alignment, including foreign ADTs.
        types: Vec<(TermBytes, (u64, u64))>,
    }
}

record! {
    /// Keyed by the canonical Function, whose pool identity already contains
    /// the complete ordered substitutions, including typed const value trees.
    GenericProvenance {
        layout: TargetLayout,
        selections: Vec<(TraitRef, DefPath)>,
        normalizations: Vec<Normalization>,
    }
}

tagged! {
    DependencyKind { 0 => Direct, 1 => Inline, 2 => Summary }
}

record! {
    /// Stored with the changed definition, including callers with no slot.
    #[derive(Ord, PartialOrd)]
    Dependent { instance: Function, via: DependencyKind }
}
