//! Launch recipes own stable app-local slot ordinals and global data ordinals.
//! No physical pack coordinates or optimization decisions occur here. All streams
//! have u64 counts and u64 elements. Constructor and startup order are observable.

use crate::index::{check_cancel, require, DataKind, Edge, PinnedIndex, RecordReader, Section};
use crate::{checked_mul, to_usize, Cancel, Digest32, WireError, WireReader, WireWriter};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct AppKey {
    pub app_id_digest: Digest32,
    pub target_triple_digest: Digest32,
    pub profile_digest: Digest32,
}

impl AppKey {
    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put(&self.app_id_digest.0)?;
        w.put(&self.target_triple_digest.0)?;
        w.put(&self.profile_digest.0)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(Self { app_id_digest: Digest32(r.array()?), target_triple_digest: Digest32(r.array()?), profile_digest: Digest32(r.array()?) })
    }
}

/// [`AppKey::app_id_digest`] of an app id (`dso`, `wm`, or a desktop package): SHA-256 over the
/// domain and the id, each behind its u64 length. Every producer and receiver names apps with it.
#[cfg(any(test, feature = "alloc"))]
pub fn pool_app_digest(app: &str) -> Digest32 {
    let mut bytes = alloc::vec::Vec::new();
    for field in [&b"MKPAPP02"[..], app.as_bytes()] {
        bytes.extend_from_slice(&(field.len() as u64).to_le_bytes());
        bytes.extend_from_slice(field);
    }
    crate::index::sha256(&bytes, &crate::NeverCancel).expect("an app id has fewer than 2^61 bytes")
}

/// The source seal includes the effective tree, overlay and dependency revisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppSeal {
    pub key: AppKey,
    pub source_seal: Digest32,
    pub std_digest: Digest32,
    pub abi: Digest32,
    pub codegen_id: Digest32,
    pub host_provided_abi: Digest32,
    pub feature_flags: u64,
    pub profile_flags: u64,
    pub build_env_digest: Digest32,
}

impl AppSeal {
    pub const LEN: usize = 9 * Digest32::LEN + 16;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        self.key.encode(w)?;
        w.put(&self.source_seal.0)?;
        w.put(&self.std_digest.0)?;
        w.put(&self.abi.0)?;
        w.put(&self.codegen_id.0)?;
        w.put(&self.host_provided_abi.0)?;
        w.put_u64(self.feature_flags)?;
        w.put_u64(self.profile_flags)?;
        w.put(&self.build_env_digest.0)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(Self {
            key: AppKey::decode(r)?, source_seal: Digest32(r.array()?), std_digest: Digest32(r.array()?),
            abi: Digest32(r.array()?), codegen_id: Digest32(r.array()?), host_provided_abi: Digest32(r.array()?),
            feature_flags: r.u64()?, profile_flags: r.u64()?, build_env_digest: Digest32(r.array()?),
        })
    }
}

/// Native input for writers or a zero-copy, possibly unaligned LE stream for readers.
#[derive(Clone, Copy, Debug)]
pub struct Ordinals<'a>(Stream<'a>);

#[derive(Clone, Copy, Debug)]
enum Stream<'a> {
    Native(&'a [u64]),
    Le(&'a [u8]),
}

impl<'a> Ordinals<'a> {
    pub const fn new(values: &'a [u64]) -> Self { Self(Stream::Native(values)) }

    pub fn iter(&self) -> impl Iterator<Item = u64> + 'a {
        let (values, bytes): (&'a [u64], &'a [u8]) = match self.0 {
            Stream::Native(v) => (v, &[]),
            Stream::Le(b) => (&[], b),
        };
        values.iter().copied().chain(bytes.chunks_exact(8).map(|chunk| {
            let mut word = [0; 8];
            word.copy_from_slice(chunk);
            u64::from_le_bytes(word)
        }))
    }

    fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        match self.0 {
            Stream::Native(v) => {
                w.put_u64(v.len() as u64)?;
                for &ordinal in v { w.put_u64(ordinal)?; }
                Ok(())
            }
            Stream::Le(bytes) => {
                w.put_u64((bytes.len() / 8) as u64)?;
                w.put(bytes)
            }
        }
    }

    fn decode(r: &mut WireReader<'a>) -> Result<Self, WireError> {
        let n = checked_mul(r.u64()?, 8, "ordinal bytes")?;
        Ok(Self(Stream::Le(r.take(to_usize(n, "ordinal bytes")?)?)))
    }
}

impl PartialEq for Ordinals<'_> {
    fn eq(&self, other: &Self) -> bool { self.iter().eq(other.iter()) }
}

impl Eq for Ordinals<'_> {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppRecipe<'a> {
    pub seal: AppSeal,
    pub entry: u64,
    pub main: u64,
    pub lang_item: Option<u64>,
    pub startup: Ordinals<'a>,
    pub cold: Ordinals<'a>,
    pub data: Ordinals<'a>,
    pub statics: Ordinals<'a>,
    pub vtables: Ordinals<'a>,
    pub ctors: Ordinals<'a>,
    pub order: Ordinals<'a>,
}

impl<'a> AppRecipe<'a> {
    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        self.seal.encode(w)?;
        w.put_u64(self.entry)?;
        w.put_u64(self.main)?;
        w.put_u8(self.lang_item.is_some() as u8)?;
        if let Some(slot) = self.lang_item { w.put_u64(slot)?; }
        for stream in [self.startup, self.cold, self.data, self.statics, self.vtables, self.ctors, self.order] {
            stream.encode(w)?;
        }
        Ok(())
    }

    /// Check exact framing here. Range, role and duplicate checks use the app
    /// directory and caller-provided scratch in validate_app_closure.
    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        let mut r = WireReader::new(bytes);
        let seal = AppSeal::decode(&mut r)?;
        let entry = r.u64()?;
        let main = r.u64()?;
        let lang_item = match r.u8()? {
            0 => None,
            1 => Some(r.u64()?),
            tag => return Err(WireError::UnknownTag { field: "lang item", tag: tag.into() }),
        };
        let recipe = Self {
            seal, entry, main, lang_item, startup: Ordinals::decode(&mut r)?, cold: Ordinals::decode(&mut r)?,
            data: Ordinals::decode(&mut r)?, statics: Ordinals::decode(&mut r)?, vtables: Ordinals::decode(&mut r)?,
            ctors: Ordinals::decode(&mut r)?, order: Ordinals::decode(&mut r)?,
        };
        r.finish()?;
        Ok(recipe)
    }
}

/// One scratch entry per local slot plus one per global data ordinal. The worklist
/// links live here too, so no recursion or allocation depends on graph depth.
#[derive(Clone, Copy, Debug, Default)]
pub struct Visit {
    flags: u8,
    next: usize,
}

const SEEN: u8 = 1;
const ROOT: u8 = 2;
const STARTUP: u8 = 4;
const COLD: u8 = 8;
const ORDER: u8 = 16;

struct Walk<'a> {
    visits: &'a mut [Visit],
    slots: usize,
    head: usize,
}

impl Walk<'_> {
    fn slot(&self, slot: u64) -> Result<usize, WireError> {
        let i = to_usize(slot, "slot ordinal")?;
        require(i < self.slots, "slot ordinal")?;
        Ok(i)
    }

    fn data(&self, ordinal: u64) -> Result<usize, WireError> {
        let i = to_usize(ordinal, "data ordinal")?;
        require(i < self.visits.len() - self.slots, "data ordinal")?;
        Ok(i + self.slots)
    }

    fn mark(&mut self, i: usize, flag: u8) -> Result<(), WireError> {
        let visit = &mut self.visits[i];
        require(visit.flags & flag == 0, "duplicate ordinal")?;
        visit.flags |= flag;
        Ok(())
    }

    fn push(&mut self, i: usize) {
        let visit = &mut self.visits[i];
        if visit.flags & SEEN == 0 {
            visit.flags |= SEEN;
            visit.next = self.head;
            self.head = i;
        }
    }

    fn pop(&mut self) -> Option<usize> {
        let i = self.head;
        self.head = self.visits.get(i)?.next;
        Some(i)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ValidatedClosure {
    pub required_slots: u64,
    pub cold_slots: u64,
    pub missing_cold: u64,
    pub data_objects: u64,
}

/// Validate required roots first. A compile-only cold slot is an explicit soft
/// miss only if no required edge reaches it. Every edge of a selected record must
/// resolve, even in a cycle. Recursive calls and pointer cycles are legal.
pub fn validate_app_closure<R: RecordReader>(
    pinned: &mut PinnedIndex<'_, R>, seal: &AppSeal, scratch: &mut [Visit], cancel: &dyn Cancel,
) -> Result<ValidatedClosure, WireError> {
    let app = pinned.checked_app(seal, cancel)?;
    let index = *pinned.index();
    let recipe = index.recipe(&app)?;
    let slots = to_usize(app.binding_count, "app slots")?;
    let data = to_usize(index.count(Section::Data), "data count")?;
    let need = slots.checked_add(data).ok_or(WireError::Overflow { field: "graph size" })?;
    let visits = scratch.get_mut(..need).ok_or(WireError::NoRoom { at: 0, need })?;
    for chunk in visits.chunks_mut(1024) {
        check_cancel(cancel)?;
        chunk.fill(Visit::default());
    }
    let mut walk = Walk { visits, slots, head: usize::MAX };
    // Constructors are ordered invocations. Repeated calls share a required body.
    for slot in [Some(recipe.entry), Some(recipe.main), recipe.lang_item].into_iter().flatten().chain(recipe.ctors.iter()) {
        check_cancel(cancel)?;
        let i = walk.slot(slot)?;
        walk.visits[i].flags |= ROOT;
        walk.push(i);
    }
    for (stream, flag) in [(recipe.startup, STARTUP), (recipe.order, ORDER), (recipe.cold, COLD)] {
        for slot in stream.iter() {
            check_cancel(cancel)?;
            let i = walk.slot(slot)?;
            walk.mark(i, flag)?;
            if flag == COLD {
                require(walk.visits[i].flags & (ROOT | STARTUP) == 0, "cold required root")?;
            } else if flag != ORDER {
                walk.push(i);
            }
        }
    }
    for (stream, kind) in [(recipe.data, None), (recipe.statics, Some(DataKind::Static)), (recipe.vtables, Some(DataKind::Vtable))] {
        for ordinal in stream.iter() {
            check_cancel(cancel)?;
            let i = walk.data(ordinal)?;
            walk.mark(i, ROOT)?;
            if let Some(expected) = kind {
                require(index.data(ordinal)?.kind == expected, "data role")?;
            }
            walk.push(i);
        }
    }
    let mut result = ValidatedClosure::default();
    for cold in [false, true] {
        if cold {
            for slot in recipe.cold.iter() {
                check_cancel(cancel)?;
                if index.binding(&app, slot)?.selected.is_none() {
                    result.missing_cold += 1;
                } else {
                    walk.push(walk.slot(slot)?);
                }
            }
        }
        while let Some(i) = walk.pop() {
            check_cancel(cancel)?;
            let mut visit = |edge| {
                check_cancel(cancel)?;
                let target = match edge {
                    Edge::Call(symbol) => walk.slot(index.lookup_slot(&app, symbol)?)?,
                    Edge::Data(id) => walk.data(index.data_number(id)?)?,
                };
                walk.push(target);
                Ok(())
            };
            if i < slots {
                pinned.visit_binding(&app, seal, i as u64, &mut visit, cancel)?;
                if cold { result.cold_slots += 1; } else { result.required_slots += 1; }
            } else {
                pinned.visit_data((i - slots) as u64, &mut visit, cancel)?;
                result.data_objects += 1;
            }
        }
    }
    check_cancel(cancel)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::tests::{id, recipe, Fixture, Memory};
    use crate::{NeverCancel, SliceWriter};
    use alloc::{vec, vec::Vec};

    fn validate(m: &Memory, cancel: &dyn Cancel) -> Result<ValidatedClosure, WireError> {
        let mut root = vec![0; m.root.len()];
        let mut packs = [false];
        let mut pin = m.open(&mut root, &mut packs)?;
        validate_app_closure(&mut pin, &recipe().seal, &mut [Visit::default(); 6], cancel)
    }

    #[test]
    fn seal_and_ordinal_streams_are_exact_le() {
        let mut r = recipe();
        r.order = Ordinals::new(&[65536, 0x0102_0304_0506_0708]);
        let mut bytes = Vec::new();
        r.encode(&mut bytes).unwrap();
        assert_eq!(&bytes[256..264], &0x0102u64.to_le_bytes());
        assert_eq!(&bytes[bytes.len() - 8..], &[8, 7, 6, 5, 4, 3, 2, 1]);
        let restored = AppRecipe::decode(&bytes).unwrap();
        assert_eq!(restored, r);
        let mut copy = vec![0; bytes.len()];
        let mut writer = SliceWriter::new(&mut copy);
        restored.encode(&mut writer).unwrap();
        writer.finish().unwrap();
        assert_eq!(copy, bytes);
        for n in 0..bytes.len() { assert!(AppRecipe::decode(&bytes[..n]).is_err()); }
        bytes.push(0);
        assert!(matches!(AppRecipe::decode(&bytes), Err(WireError::Trailing { .. })));
        bytes.pop();
        bytes[AppSeal::LEN + 16] = 2;
        assert!(matches!(AppRecipe::decode(&bytes), Err(WireError::UnknownTag { .. })));
        bytes[AppSeal::LEN + 16] = 1;
        bytes[AppSeal::LEN + 25..AppSeal::LEN + 33].fill(255);
        assert!(matches!(AppRecipe::decode(&bytes), Err(WireError::Overflow { .. })));
        r.lang_item = None;
        bytes.clear();
        r.encode(&mut bytes).unwrap();
        assert_eq!(AppRecipe::decode(&bytes), Ok(r));
    }

    #[test]
    fn closure_walks_callees_and_data_once_even_in_cycles() {
        let mut f = Fixture::new();
        let entry = Edge::Call(f.bindings[0].symbol);
        let helper = Edge::Call(f.bindings[2].symbol);
        f.records[0].1 = vec![helper, helper, entry];
        f.records[2].1 = vec![Edge::Data(id(32))];
        f.records[5].1 = vec![entry, Edge::Data(id(30))];
        f.records[3].1 = vec![Edge::Data(id(32))];
        let m = f.pool(recipe());
        assert_eq!(validate(&m, &NeverCancel), Ok(ValidatedClosure {
            required_slots: 2, cold_slots: 1, missing_cold: 0, data_objects: 3,
        }));
        assert_eq!(m.reads.get(), 6);
        f.records[5].1.push(Edge::Call(id(77)));
        assert_eq!(validate(&f.pool(recipe()), &NeverCancel), Err(WireError::Invalid { field: "missing index key" }));
        f.records[5].1 = vec![Edge::Data(id(33))];
        assert_eq!(validate(&f.pool(recipe()), &NeverCancel), Err(WireError::Invalid { field: "missing index key" }));
    }

    #[test]
    fn cold_miss_is_optional_only_until_reached() {
        let mut f = Fixture::new();
        f.bindings[1].selected = None;
        assert_eq!(validate(&f.pool(recipe()), &NeverCancel), Ok(ValidatedClosure {
            required_slots: 1, cold_slots: 0, missing_cold: 1, data_objects: 2,
        }));
        f.records[4].1.push(Edge::Call(f.bindings[1].symbol));
        assert_eq!(validate(&f.pool(recipe()), &NeverCancel), Err(WireError::Invalid { field: "missing required slot" }));
        f.bindings[0].selected = None;
        f.records[4].1.clear();
        assert_eq!(validate(&f.pool(recipe()), &NeverCancel), Err(WireError::Invalid { field: "missing required slot" }));
    }

    #[test]
    fn rejects_bad_pairings_in_required_and_cold_records() {
        let mut f = Fixture::new();
        f.functions[1].locator = f.functions[2].locator;
        assert_eq!(validate(&f.pool(recipe()), &NeverCancel), Err(WireError::Invalid { field: "function pairing" }));
        let mut f = Fixture::new();
        f.data[1].locator = f.data[2].locator;
        assert_eq!(validate(&f.pool(recipe()), &NeverCancel), Err(WireError::Invalid { field: "data pairing" }));
        let mut f = Fixture::new();
        f.functions[0].verdict.provisional = true;
        assert_eq!(validate(&f.pool(recipe()), &NeverCancel), Err(WireError::Invalid { field: "binding winner" }));
    }

    #[test]
    fn app_digest_is_the_framed_sha256_of_the_app_id() {
        let hex = |d: Digest32| d.0.iter().map(|b| std::format!("{b:02x}")).collect::<std::string::String>();
        assert_eq!(hex(pool_app_digest("wm")), "9d76296fa5f176d112ac9a2caad49f1fe1c1c479353add1d71cf5f690111644b");
        assert_ne!(pool_app_digest("dso"), pool_app_digest("wm"));
    }

    #[test]
    fn repeated_constructors_require_one_body_and_preserve_invocation_order() {
        let mut f = Fixture::new();
        let r = AppRecipe { ctors: Ordinals::new(&[2, 0, 2]), ..recipe() };
        let m = f.pool(r);
        assert_eq!(validate(&m, &NeverCancel).unwrap().required_slots, 2);
        let mut bytes = Vec::new();
        r.encode(&mut bytes).unwrap();
        assert_eq!(AppRecipe::decode(&bytes).unwrap().ctors, r.ctors);
        let cold = AppRecipe { cold: Ordinals::new(&[2]), ..r };
        assert_eq!(validate(&f.pool(cold), &NeverCancel), Err(WireError::Invalid { field: "cold required root" }));
        f.bindings[2].selected = None;
        assert_eq!(validate(&f.pool(r), &NeverCancel), Err(WireError::Invalid { field: "missing required slot" }));
    }

    #[test]
    fn duplicate_roles_dangling_ordinals_and_seal_mismatch() {
        let f = Fixture::new();
        let r = recipe();
        let dup = Ordinals::new(&[0, 0]);
        for bad in [
            AppRecipe { startup: dup, ..r }, AppRecipe { cold: Ordinals::new(&[1, 1]), ..r },
            AppRecipe { order: dup, ..r }, AppRecipe { statics: dup, ..r },
            AppRecipe { data: Ordinals::new(&[0]), ..r },
        ] {
            assert_eq!(validate(&f.pool(bad), &NeverCancel), Err(WireError::Invalid { field: "duplicate ordinal" }));
        }
        for bad in [
            AppRecipe { entry: 3, ..r }, AppRecipe { main: u64::MAX, ..r }, AppRecipe { lang_item: Some(3), ..r },
            AppRecipe { ctors: Ordinals::new(&[0, 3]), ..r },
            AppRecipe { cold: Ordinals::new(&[0]), ..r }, AppRecipe { order: Ordinals::new(&[4]), ..r },
            AppRecipe { vtables: Ordinals::new(&[2]), ..r }, AppRecipe { data: Ordinals::new(&[3]), ..r },
        ] {
            assert!(validate(&f.pool(bad), &NeverCancel).is_err());
        }
        let mut changed = r;
        changed.seal.host_provided_abi = id(90);
        let m = f.pool(changed);
        assert_eq!(validate(&m, &NeverCancel), Err(WireError::Invalid { field: "app seal" }));
        assert_eq!(m.reads.get(), 0);
    }

    #[test]
    fn cancellation_mid_walk_and_short_scratch() {
        struct Stop<'a>(&'a Memory);
        impl Cancel for Stop<'_> {
            fn cancelled(&self) -> bool { self.0.reads.get() >= 2 }
        }
        let m = Fixture::new().pool(recipe());
        assert_eq!(validate(&m, &Stop(&m)), Err(WireError::Invalid { field: "cancelled" }));
        assert_eq!(m.reads.get(), 2);
        let mut root = vec![0; m.root.len()];
        let mut packs = [false];
        let mut pin = m.open(&mut root, &mut packs).unwrap();
        assert_eq!(validate_app_closure(&mut pin, &recipe().seal, &mut [Visit::default(); 5], &NeverCancel),
            Err(WireError::NoRoom { at: 0, need: 6 }));
        assert_eq!(m.reads.get(), 2);
    }
}
