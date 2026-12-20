//! Structural identity is shared with the pool. Sparse numbers below are local
//! to a pinned generation and never substitute for a portable path or symbol.

use super::{codec::{bytes, put_bytes, Pack, Unpack, Wire}, Error, Signature};
use crate::cache::pool_symbols::{SymArena, SymRef};
pub use super::dictionary::PathData;
use relax_base::fxhash::{HashMap, HashSet};
use relax_front::program::{DefKind, Prim};
use relax_pool_wire::{Digest32, WireReader};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

record! {
    #[derive(Copy, Ord, PartialOrd)]
    CrateIdentity { logical: Digest32, revision: Digest32 }
}

/// All occurrences of a definition in a segment share its complete pool identity.
pub type DefPath = Arc<PathData>;

/// A term's path operands in encounter order, shared with the enclosing segment.
/// The opcode stream is independent of generation numbers and interner order.
#[derive(Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct TermData {
    pub(super) code: Vec<u8>,
    pub(super) paths: Vec<DefPath>,
}

pub type TermBytes = Arc<TermData>;

// Explicit tags keep compiler enum layout out of the format.
macro_rules! kind_tags {
    ($name:ident { $($tag:literal => $kind:ident),+ $(,)? } $(, $extra:ident)?) => {
        impl Wire for $name {
            const MIN: usize = 1;
            fn write(&self, out: &mut Vec<u8>, _: &mut Pack) -> Result<(), Error> {
                match self {
                    $(Self::$kind => out.push($tag),)+
                    $(Self::$extra(value) => { out.push(255); value.put(out)?; })?
                }
                Ok(())
            }
            fn read(r: &mut WireReader<'_>, _: &mut Unpack) -> Result<Self, Error> {
                match r.u8()? {
                    $($tag => Ok(Self::$kind),)+
                    $(255 => Ok(Self::$extra(Wire::get(r)?)),)?
                    _ => Err(Error::Corrupt(stringify!($name))),
                }
            }
        }
    };
}

kind_tags!(Prim {
    0 => Bool, 1 => Char, 2 => Str, 3 => I8, 4 => I16, 5 => I32, 6 => I64,
    7 => I128, 8 => Isize, 9 => U8, 10 => U16, 11 => U32, 12 => U64,
    13 => U128, 14 => Usize, 15 => F32, 16 => F64,
});

kind_tags!(DefKind {
    0 => Mod, 1 => Fn, 2 => Struct, 3 => Union, 4 => Enum, 5 => Variant, 6 => Const,
    7 => Static, 8 => Trait, 9 => Impl, 10 => TypeAlias, 11 => AssocFn, 12 => AssocConst,
    13 => AssocTy, 14 => ForeignFn, 15 => ForeignStatic, 16 => ForeignTy, 17 => AnonConst,
    18 => OpaqueTy, 19 => Closure, 20 => Field, 21 => MacroRules,
}, Prim);

record! {
    #[derive(Ord, PartialOrd)]
    FileInstance {
        path: String,
        source: Digest32,
        /// Same anchored path, distinct module or expansion occurrence.
        module: DefPath,
        occurrence: u32,
    }
}

record! {
    BodyPlace { skeleton: u32, ordinal: u32 }
}

tagged! {
    /// Scoped was written `pub(..)`. Restricted has no `pub` at all. Name
    /// lookup treats them alike, but only Restricted makes an item private.
    Visibility { 0 => Public, 1 => Restricted { module: DefPath }, 2 => Scoped { module: DefPath } }
}

record! {
    Definition {
        /// Full pool DefPathId, including impl disambiguators.
        path: DefPath,
        name: String,
        kind: DefKind,
        file: u32,
        scope: u32,
        sub: u32,
        visibility: Visibility,
        /// Immediate enclosing definition, including nested body owners.
        parent: Option<u32>,
        body: Option<BodyPlace>,
        ty: Option<TermBytes>,
        signature: Option<Arc<Signature>>,
    }
}

tagged! {
    Namespace { 0 => Type, 1 => Value, 2 => Macro }
}

record! {
    Binding {
        name: String,
        namespace: Namespace,
        target: DefPath,
        visibility: Visibility,
        import_flags: u8,
    }
}

record! {
    Module {
        definition: u32,
        normal: u32,
        lexical_parent: Option<u32>,
        parent_mod: Option<u32>,
        bindings: Vec<Binding>,
        globs: Vec<(DefPath, Visibility)>,
        anon_traits: Vec<(DefPath, bool)>,
    }
}

/// Canonical expanded pool identity, including ordered type and const
/// substitutions, detached owners, closure places, captures, frames and twins.
/// The complete bytes participate in equality even on a short-hash collision.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Function(Box<[u8]>);

impl Function {
    pub fn from_pool(bytes: &[u8]) -> Result<Self, Error> {
        let mut arena = SymArena::new();
        arena.intern_expanded(bytes).map_err(|_| Error::Corrupt("function identity"))?;
        Ok(Self(bytes.into()))
    }

    pub fn bind(&self, arena: &mut SymArena) -> Result<SymRef, Error> {
        arena.intern_expanded(&self.0).map_err(|_| Error::Corrupt("function binding"))
    }

    pub(super) fn logical_crate(&self) -> Result<Digest32, Error> {
        let mut arena = SymArena::new();
        let symbol = self.bind(&mut arena)?;
        Ok(arena.krate(symbol))
    }
}

impl Wire for Function {
    const MIN: usize = 8;
    fn write(&self, out: &mut Vec<u8>, _: &mut Pack) -> Result<(), Error> { put_bytes(&self.0, out) }
    fn read(r: &mut WireReader<'_>, _: &mut Unpack) -> Result<Self, Error> { Self::from_pool(bytes(r)?) }
}

record! {
    Slot { function: Function, forward: Option<u32> }
}

/// Runtime order decides which slot wins. Dictionary traversal order can be
/// different, and a closure's parent need not have a runtime slot at all.
pub fn first_slots(slots: &BTreeMap<u32, Slot>) -> Result<BTreeMap<&Function, u32>, Error> {
    let mut first = BTreeMap::new();
    for (&index, slot) in slots {
        let previous = first.get(&slot.function).copied();
        if previous != slot.forward { return Err(Error::Corrupt("slot forwarding")); }
        first.entry(&slot.function).or_insert(index);
    }
    Ok(first)
}

impl super::CrateMeta {
    pub(super) fn validate_identities(&self) -> Result<(), Error> {
        let mut files = BTreeSet::new();
        for file in self.files.values() {
            if file.path.is_empty() || file.source.is_zero() { return Err(Error::Corrupt("file revision")); }
            if !files.insert((&file.module, &file.path, file.occurrence)) { return Err(Error::DuplicateKey); }
        }
        let mut paths = HashSet::with_capacity_and_hasher(self.definitions.len(), Default::default());
        let mut places = BTreeSet::new();
        // Memoize the enclosing skeleton of each visited path. Even a very
        // deep chain uses no recursive calls and each edge is walked once.
        let mut skeletons = HashMap::<u32, Option<u32>>::with_capacity_and_hasher(self.definitions.len(), Default::default());
        let mut chain = Vec::new();
        for (&id, def) in &self.definitions {
            if !self.files.contains_key(&def.file) || !self.modules.contains_key(&def.scope) {
                return Err(Error::Corrupt("definition scope"));
            }
            if !paths.insert(&def.path) { return Err(Error::DuplicateKey); }
            if let Some(body) = &def.body {
                if !places.insert((body.skeleton, body.ordinal)) { return Err(Error::DuplicateKey); }
            }
            let mut cursor = Some(id);
            let mut enclosing = None;
            while let Some(current) = cursor {
                if let Some(done) = skeletons.get(&current) {
                    enclosing = Some((*done).ok_or(Error::Corrupt("owner cycle"))?);
                    break;
                }
                let row = if current == id { def } else {
                    self.definitions.get(&current).ok_or(Error::Corrupt("missing owner"))?
                };
                skeletons.insert(current, None);
                chain.push((current, row));
                cursor = row.parent;
            }
            while let Some((current, row)) = chain.pop() {
                if let Some(body) = &row.body {
                    if enclosing != Some(body.skeleton) { return Err(Error::Corrupt("body owner")); }
                } else {
                    enclosing = Some(current);
                }
                skeletons.insert(current, enclosing);
            }
        }
        for module in self.modules.values() {
            if !matches!(self.definitions.get(&module.definition), Some(d) if d.kind == DefKind::Mod)
                || [Some(module.normal), module.lexical_parent, module.parent_mod].into_iter()
                    .flatten().any(|id| !self.modules.contains_key(&id)) {
                return Err(Error::Corrupt("module"));
            }
        }
        first_slots(&self.slots)?;
        Ok(())
    }
}
