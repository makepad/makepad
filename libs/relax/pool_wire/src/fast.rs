//! FAST_LINK image sections. Offsets and ordinals are little endian and relative
//! to the named table. Views borrow authenticated bytes, never native structs.

use crate::frame::Sha256;
use crate::index::require;
use crate::record::{BodyFeatureStamp, TableItem, TargetArch};
use crate::{checked_range, to_usize, Digest32, WireError, WireReader, WireWriter};
use core::marker::PhantomData;

pub const BLOCK_SIZE: usize = 64 << 10;
pub const PREFIX_COUNT: usize = 1 << 16;
const PREFIX_BYTES: usize = PREFIX_COUNT * 4;

fn count(len: usize) -> Result<u32, WireError> {
    u32::try_from(len).map_err(|_| WireError::Overflow { field: "fast table" })
}

impl TableItem for u32 {
    const LEN: usize = 4;
    fn put(&self, w: &mut impl WireWriter) -> Result<(), WireError> { w.put_u32(*self) }
    fn get(r: &mut WireReader<'_>) -> Result<Self, WireError> { r.u32() }
}

impl TableItem for u64 {
    const LEN: usize = 8;
    fn put(&self, w: &mut impl WireWriter) -> Result<(), WireError> { w.put_u64(*self) }
    fn get(r: &mut WireReader<'_>) -> Result<Self, WireError> { r.u64() }
}

/// A table with checked framing and on-demand row decoding.
#[derive(Clone, Copy, Debug)]
pub struct FastRows<'a, T> {
    bytes: &'a [u8],
    item: PhantomData<T>,
}

impl<'a, T: TableItem> FastRows<'a, T> {
    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        require(T::LEN > 0 && bytes.len() % T::LEN == 0, "fast rows")?;
        Ok(Self { bytes, item: PhantomData })
    }

    pub(crate) fn take(r: &mut WireReader<'a>, n: u32) -> Result<Self, WireError> {
        let len = (n as usize).checked_mul(T::LEN).ok_or(WireError::Overflow { field: "fast rows" })?;
        Self::decode(r.take(len)?)
    }

    pub fn len(&self) -> usize { self.bytes.len() / T::LEN }
    pub fn is_empty(&self) -> bool { self.bytes.is_empty() }

    pub fn get(&self, i: usize) -> Result<T, WireError> {
        require(i < self.len(), "fast row index")?;
        T::get(&mut WireReader::new(&self.bytes[i * T::LEN..][..T::LEN]))
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = Result<T, WireError>> + 'a {
        self.bytes.chunks_exact(T::LEN).map(|row| T::get(&mut WireReader::new(row)))
    }
}

// One field list defines each fixed-width wire layout, including its stride.
macro_rules! row {
    ($(#[$doc:meta])* $name:ident { $($field:ident: $ty:ty),+ $(,)? } pad $pad:expr) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct $name { $(pub $field: $ty),+ }

        impl $name {
            pub const LEN: usize = <Self as TableItem>::LEN;
            pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> { self.put(w) }
            pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
                require(bytes.len() == Self::LEN, "fast row width")?;
                Self::get(&mut WireReader::new(bytes))
            }
        }

        impl TableItem for $name {
            const LEN: usize = $pad $(+ <$ty as TableItem>::LEN)+;
            fn put(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
                $(self.$field.put(w)?;)+
                w.put_zeros($pad)
            }
            // The caller supplies exactly LEN bytes, so all field bounds are known.
            #[inline]
            fn get(r: &mut WireReader<'_>) -> Result<Self, WireError> {
                let row = Self { $($field: <$ty as TableItem>::get(r)?),+ };
                r.zeros($pad, "fast row padding")?;
                Ok(row)
            }
        }
    };
}
pub(crate) use row;

row! {
    /// Counts and byte lengths precede all variable-length arrays. The SHA
    /// tables can grow beyond one page without changing this header.
    FastHeader {
        root_crate: Digest32, total_syms: u32, frontier_slots: u32, startup_fns: u32,
        data_items: u32, bindings: u32, ro_len: u64, rw_len: u64, exec_len: u64,
    } pad 0
}

row! {
    FastStartupFn {
        slot_id: u32, exec_off: u64, code_len: u32, unwind_len: u32, pack_idx: u32,
        frame_id: u32, raw_off: u32, raw_len: u64, object_id: Digest32, verdict_packed: u64,
    } pad 0
}

row! {
    /// TLS offsets are logical. The process reserves actual TLS at link time.
    FastDataItem {
        ro_off: u64, rw_off: u64, tls_off: u64, flags: u32, pack_idx: u32, frame_id: u32,
        raw_off: u32, raw_len: u64, static_def_off: u64, static_def_len: u32,
    } pad 4
}

impl FastDataItem {
    pub const PRIVATE: u32 = 1;
    pub const VTABLE: u32 = 2;
    pub const BSS: u32 = 4;
    pub const STATIC: u32 = 8;
}

row! {
    /// Directly addressed by sym_idx. The stride divides both VM page sizes
    /// and the authentication block, so a row never straddles either boundary.
    FastColdRow {
        sym: Digest32, pack_idx: u32, flags: u32, frame_id: u32, raw_off: u32, raw_len: u64,
        verdict_packed: u64, object_id: Digest32, cert_digest: Digest32, dep_summary_digest: Digest32,
        alias_target: u32, vtable_first: u32, vtable_count: u32, name_off: u64, name_len: u32,
        family: Digest32, profile_gen: u64, proof_off: u64, proof_len: u32,
        code_len: u32, unwind_len: u32, code_align: u32, reloc_count: u32,
    } pad 4
}
const _: () = assert!(FastColdRow::LEN == 256);

impl FastRows<'_, FastColdRow> {
    /// The symbol of row `i`, without decoding the row.
    pub fn sym(&self, i: usize) -> Result<Digest32, WireError> {
        require(i < self.len(), "fast row index")?;
        Ok(Digest32(WireReader::new(&self.bytes[i * FastColdRow::LEN..]).array()?))
    }
}

impl FastColdRow {
    /// Preserve all tier flags, including provisional state. Profile generations
    /// take the full 64 bits and are therefore kept separately.
    pub fn set_verdict(&mut self, verdict: crate::TierVerdict) -> Result<(), WireError> {
        let mut bytes = [0; crate::TierVerdict::LEN];
        verdict.encode(&mut crate::SliceWriter::new(&mut bytes))?;
        self.verdict_packed = u64::from_le_bytes([bytes[0], bytes[1], bytes[2], 0, 0, 0, 0, 0]);
        self.profile_gen = verdict.profile_gen;
        Ok(())
    }

    pub fn verdict(&self) -> Result<crate::TierVerdict, WireError> {
        require(self.verdict_packed >> 24 == 0, "fast verdict")?;
        let mut bytes = [0; crate::TierVerdict::LEN];
        bytes[..3].copy_from_slice(&self.verdict_packed.to_le_bytes()[..3]);
        bytes[3..].copy_from_slice(&self.profile_gen.to_le_bytes());
        crate::TierVerdict::decode(&mut WireReader::new(&bytes))
    }
}

impl TableItem for (TargetArch, BodyFeatureStamp) {
    const LEN: usize = 2 + BodyFeatureStamp::LEN;
    fn put(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put_u16(self.0 as u16)?;
        self.1.encode(w)
    }
    fn get(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok((TargetArch::from_u16(r.u16()?)?, BodyFeatureStamp::decode(r)?))
    }
}

/// Root slots in entry, main, optional lang-item order. Constructor order
/// and multiplicity matter. Pack head proofs follow the raw Packs order.
#[derive(Clone, Copy, Debug, Default)]
pub struct LaunchInput<'a> {
    pub roots: &'a [u32],
    pub ctors: &'a [u32],
    pub callbacks: &'a [u32],
    pub feature_stamps: &'a [(TargetArch, BodyFeatureStamp)],
    pub pack_heads: &'a [Digest32],
}

#[derive(Clone, Copy, Debug)]
pub struct FastLaunch<'a> {
    pub header: FastHeader,
    pub roots: FastRows<'a, u32>,
    pub ctors: FastRows<'a, u32>,
    pub callbacks: FastRows<'a, u32>,
    pub feature_stamps: FastRows<'a, (TargetArch, BodyFeatureStamp)>,
    pub pack_heads: FastRows<'a, Digest32>,
    pub cold_hashes: FastRows<'a, Digest32>,
    pub name_hashes: FastRows<'a, Digest32>,
}

impl<'a> FastLaunch<'a> {
    pub fn encode(header: FastHeader, input: LaunchInput<'_>, cold: &[u8], names: &[u8], sha: &dyn Sha256,
        w: &mut impl WireWriter) -> Result<(), WireError> {
        Self::encode_prefix(header, input, cold, names, w)?;
        for bytes in [cold, names] {
            for block in bytes.chunks(BLOCK_SIZE) { w.put(&sha.sha256(block).0)?; }
        }
        Ok(())
    }

    /// Encode the same launch section with caller-computed SHA-256s. Block
    /// boundaries restart at the beginning of each table.
    pub fn encode_with_hashes(header: FastHeader, input: LaunchInput<'_>, cold: &[u8], names: &[u8],
        cold_hashes: &[Digest32], name_hashes: &[Digest32], w: &mut impl WireWriter) -> Result<(), WireError> {
        require(cold_hashes.len() == cold.len().div_ceil(BLOCK_SIZE)
            && name_hashes.len() == names.len().div_ceil(BLOCK_SIZE), "fast launch hash count")?;
        Self::encode_prefix(header, input, cold, names, w)?;
        for hash in cold_hashes.iter().chain(name_hashes) { w.put(&hash.0)?; }
        Ok(())
    }

    fn encode_prefix(header: FastHeader, input: LaunchInput<'_>, cold: &[u8], names: &[u8],
        w: &mut impl WireWriter) -> Result<(), WireError> {
        require(cold.len() as u64 == u64::from(header.total_syms) * FastColdRow::LEN as u64
            && header.frontier_slots <= header.total_syms, "fast symbol count")?;
        header.encode(w)?;
        let slots = [input.roots, input.ctors, input.callbacks];
        for ids in slots { w.put_u32(count(ids.len())?)?; }
        w.put_u32(count(input.feature_stamps.len())?)?;
        w.put_u32(count(input.pack_heads.len())?)?;
        for bytes in [cold, names] { w.put_u32(count(bytes.len().div_ceil(BLOCK_SIZE))?)?; }
        for &id in slots.into_iter().flatten() {
            require(id < header.frontier_slots, "fast root slot")?;
            w.put_u32(id)?;
        }
        for (i, stamp) in input.feature_stamps.iter().enumerate() {
            require(!input.feature_stamps[..i].contains(stamp), "duplicate feature stamp")?;
            stamp.put(w)?;
        }
        for digest in input.pack_heads {
            require(!digest.is_zero(), "pack head")?;
            w.put(&digest.0)?;
        }
        Ok(())
    }

    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        let mut r = WireReader::new(bytes);
        let header = FastHeader::get(&mut r)?;
        let (roots, ctors, callbacks) = (r.u32()?, r.u32()?, r.u32()?);
        let (stamps, packs, cold, names) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
        let view = Self {
            header, roots: FastRows::take(&mut r, roots)?, ctors: FastRows::take(&mut r, ctors)?,
            callbacks: FastRows::take(&mut r, callbacks)?, feature_stamps: FastRows::take(&mut r, stamps)?,
            pack_heads: FastRows::take(&mut r, packs)?, cold_hashes: FastRows::take(&mut r, cold)?,
            name_hashes: FastRows::take(&mut r, names)?,
        };
        r.finish()?;
        require(header.frontier_slots <= header.total_syms && u64::from(cold)
            == (u64::from(header.total_syms) * FastColdRow::LEN as u64).div_ceil(BLOCK_SIZE as u64), "fast symbol count")?;
        Ok(view)
    }

    /// Check all variable launch inputs once, independently of demand lookups.
    pub fn check(&self) -> Result<(), WireError> {
        for id in self.roots.iter().chain(self.ctors.iter()).chain(self.callbacks.iter()) {
            require(id? < self.header.frontier_slots, "fast root slot")?;
        }
        for stamp in self.feature_stamps.iter() { stamp?; }
        for digest in self.pack_heads.iter() { require(!digest?.is_zero(), "pack head")?; }
        Ok(())
    }
}

/// Compare one block with its digest from the authenticated launch section.
pub fn verify_block(bytes: &[u8], expected: Digest32, sha: &dyn Sha256) -> Result<(), WireError> {
    require(!bytes.is_empty() && bytes.len() <= BLOCK_SIZE && sha.sha256(bytes) == expected, "fast block sha256")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FastTag {
    Slot = 1, RoData, RwData, StaticAddr, Tls, Made, TierRec,
    Foreign, Missing, Provided, Rt, Site, Note, StaticDef, TlsSpec, VtableMakers,
}

impl FastTag {
    #[inline]
    fn decode(tag: u8) -> Result<Self, WireError> {
        use FastTag::*;
        match tag {
            1 => Ok(Slot), 2 => Ok(RoData), 3 => Ok(RwData), 4 => Ok(StaticAddr), 5 => Ok(Tls),
            6 => Ok(Made), 7 => Ok(TierRec), 8 => Ok(Foreign), 9 => Ok(Missing), 10 => Ok(Provided),
            11 => Ok(Rt), 12 => Ok(Site), 13 => Ok(Note), 14 => Ok(StaticDef), 15 => Ok(TlsSpec),
            16 => Ok(VtableMakers),
            _ => Err(WireError::UnknownTag { field: "fast target", tag: tag.into() }),
        }
    }

    pub fn is_external(self) -> bool { self as u8 >= Self::Foreign as u8 }
}

/// Slots use a, byte offsets use b. External payloads use b as their byte
/// offset in FastExterns and a as their length. aux identifies a subfield.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FastTarget {
    pub tag: FastTag,
    pub flags: u8,
    pub aux: u16,
    pub a: u32,
    pub b: u64,
}

impl FastTarget {
    pub const LEN: usize = 16;
    pub(crate) fn put(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put_u8(self.tag as u8)?;
        w.put_u8(self.flags)?;
        w.put_u16(self.aux)?;
        w.put_u32(self.a)?;
        w.put_u64(self.b)
    }
    #[inline]
    pub(crate) fn decode(bytes: &[u8; Self::LEN]) -> Result<Self, WireError> {
        Ok(Self { tag: FastTag::decode(bytes[0])?, flags: bytes[1],
            aux: u16::from_le_bytes(bytes[2..4].try_into().unwrap()),
            a: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            b: u64::from_le_bytes(bytes[8..].try_into().unwrap()) })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FastBindingRow {
    pub sym: Digest32,
    pub target: FastTarget,
}

impl FastBindingRow {
    pub const LEN: usize = Digest32::LEN + FastTarget::LEN;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FastExterns<'a>(pub &'a [u8]);

impl<'a> FastExterns<'a> {
    pub fn bytes(self, offset: u64, len: u32) -> Result<&'a [u8], WireError> {
        let end = checked_range(offset, u64::from(len), self.0.len() as u64, "fast extern")?;
        Ok(&self.0[to_usize(offset, "fast extern")?..to_usize(end, "fast extern")?])
    }

    pub fn payload(self, target: FastTarget) -> Result<&'a [u8], WireError> {
        require(target.tag.is_external(), "external target")?;
        self.bytes(target.b, target.a)
    }
}

/// Magic at the start of the FastBindings launch plan and its hydration table.
pub const FAST_FORMAT: &[u8; 8] = b"RLXFAST5";

/// FastBindings consists of an index, a launch plan and the cold
/// certificates ([`crate::proofs::ProofColumn`]). The hydration hashes cover
/// the first two spans with independent block boundaries. Each cold row
/// authenticates its own proof.
pub struct BindingBlocks<'a> {
    pub index: &'a [u8],
    pub plan: &'a [u8],
    pub proofs: &'a [u8],
    hashes: FastRows<'a, Digest32>,
}

impl<'a> BindingBlocks<'a> {
    pub fn decode(bytes: &'a [u8], bindings: u32, hydration: &'a [u8]) -> Result<Self, WireError> {
        let mut r = WireReader::new(hydration);
        require(r.take(FAST_FORMAT.len())? == FAST_FORMAT, "fast format")?;
        let external = to_usize(r.u64()?, "binding plan")?;
        let hashes = FastRows::decode(r.take(r.remaining())?)?;
        let (index, tail) = bytes.split_at_checked(FastBindings::index_len(bindings)?)
            .ok_or(WireError::Invalid { field: "binding index" })?;
        let (plan, proofs) = tail.split_at_checked(external).ok_or(WireError::Invalid { field: "binding plan" })?;
        require(plan.starts_with(FAST_FORMAT), "fast header")?;
        require(hashes.len() == index.len().div_ceil(BLOCK_SIZE) + plan.len().div_ceil(BLOCK_SIZE), "binding blocks")?;
        Ok(Self { index, plan, proofs, hashes })
    }

    pub fn blocks(&self) -> impl Iterator<Item = (&'a [u8], Result<Digest32, WireError>)> + 'a {
        self.index.chunks(BLOCK_SIZE).chain(self.plan.chunks(BLOCK_SIZE)).zip(self.hashes.iter())
    }
}

#[derive(Clone, Copy)]
pub struct FastBindings<'a> {
    prefixes: &'a [[u8; 4]; PREFIX_COUNT],
    rows: &'a [[u8; FastBindingRow::LEN]],
    pub externs: FastExterns<'a>,
}

#[inline]
fn prefix(sym: &Digest32) -> usize { u16::from_be_bytes([sym.0[0], sym.0[1]]) as usize }

impl<'a> FastBindings<'a> {
    pub fn encode(rows: &[FastBindingRow], externs: FastExterns<'_>, w: &mut impl WireWriter) -> Result<(), WireError> {
        Self::encode_index(rows, externs, w)?;
        w.put(externs.0)
    }

    /// The fixed lookup table and its bucket offsets, excluding the external
    /// spans. A receiver may authenticate these separately from the spans.
    pub fn encode_index(rows: &[FastBindingRow], externs: FastExterns<'_>, w: &mut impl WireWriter) -> Result<(), WireError> {
        Self::encode_range(rows, 0..rows.len(), externs, w)
    }

    /// Encode consecutive rows at their final offsets. The first range
    /// includes the prefix table. Every other range checks its lower
    /// boundary against the preceding row in the same complete index.
    pub fn encode_range(rows: &[FastBindingRow], range: core::ops::Range<usize>, externs: FastExterns<'_>,
        w: &mut impl WireWriter) -> Result<(), WireError> {
        count(rows.len())?;
        let part = rows.get(range.clone()).ok_or(WireError::Invalid { field: "fast binding range" })?;
        let mut last = if range.start == 0 {
            let mut at = 0;
            for bucket in 0..PREFIX_COUNT {
                w.put_u32(at as u32)?;
                while at < rows.len() && prefix(&rows[at].sym) == bucket { at += 1; }
            }
            None
        } else { Some(rows[range.start - 1].sym) };
        for row in part {
            require(last.is_none_or(|s| s < row.sym), "fast binding order")?;
            if row.target.tag.is_external() { externs.payload(row.target)?; }
            row.sym.put(w)?;
            row.target.put(w)?;
            last = Some(row.sym);
        }
        Ok(())
    }

    pub fn index_len(bindings: u32) -> Result<usize, WireError> {
        (bindings as usize).checked_mul(FastBindingRow::LEN).and_then(|n| n.checked_add(PREFIX_BYTES))
            .ok_or(WireError::Overflow { field: "fast bindings" })
    }

    /// The launch header supplies the row count. Validate only the selected
    /// bucket during lookup, so opening the view takes constant time.
    #[inline(always)]
    pub fn decode(bytes: &'a [u8], bindings: u32) -> Result<Self, WireError> {
        let (index, blob) = bytes.split_at_checked(Self::index_len(bindings)?).ok_or(WireError::Invalid { field: "fast bindings" })?;
        let (prefixes, rows) = index.split_at(PREFIX_BYTES);
        Ok(Self { prefixes: prefixes.as_chunks::<4>().0.try_into().unwrap(),
            rows: rows.as_chunks::<{ FastBindingRow::LEN }>().0, externs: FastExterns(blob) })
    }

    // Explicit thunk references can also point to a Slot. Their nonzero
    // payload offset distinguishes them from the slot's own identity.
    pub(crate) fn direct(target: FastTarget) -> Option<u32> {
        (target.tag == FastTag::Slot && target.flags == 0 && target.aux == 0 && target.b == 0).then_some(target.a)
    }

    /// Together with a successful reverse lookup for each distinct slot,
    /// this excludes extra keys that would name an existing slot.
    pub fn check_direct_count(&self, expected: u32) -> Result<(), WireError> {
        let mut count = 0usize;
        for row in self.rows {
            let target = FastTarget::decode(row[Digest32::LEN..].try_into().unwrap())?;
            if Self::direct(target).is_some() { count += 1; }
        }
        require(count == expected as usize, "direct slot count")
    }

    /// The lookup indexes each descriptor at its exact payload offset in the
    /// external plan.
    pub fn check_descriptor(&self, key: &Digest32, offset: usize) -> Result<(), WireError> {
        let target = self.lookup(key)?;
        require(target.is_some_and(|t| t.b != 0 && t.b == offset as u64), "fast descriptor key")
    }

    /// Check once after validating all distinct descriptor keys against the
    /// directory. A partial descriptor index is never a valid projection.
    pub fn check_descriptor_count(&self, slots: u32, descriptors: usize) -> Result<(), WireError> {
        require(self.rows.len().checked_sub(slots as usize) == Some(descriptors), "fast descriptor count")
    }

    #[inline]
    pub fn direct_slot(&self, sym: &Digest32) -> Result<Option<u32>, WireError> {
        Ok(self.lookup(sym)?.and_then(Self::direct))
    }

    #[inline(always)]
    pub fn lookup(&self, sym: &Digest32) -> Result<Option<FastTarget>, WireError> {
        let bucket = prefix(sym);
        let lo = u32::from_le_bytes(self.prefixes[bucket]) as usize;
        let hi = if bucket + 1 == PREFIX_COUNT { self.rows.len() } else { u32::from_le_bytes(self.prefixes[bucket + 1]) as usize };
        let mut rows = self.rows.get(lo..hi).ok_or(WireError::Invalid { field: "fast bucket" })?;
        while !rows.is_empty() {
            let mid = rows.len() / 2;
            let row = &rows[mid];
            let key = &row[..Digest32::LEN];
            // Equality alone covers the common singleton bucket and compiles
            // to a fixed-size comparison. Only collisions need ordering.
            if key == sym.0 {
                let target = FastTarget::decode(row[Digest32::LEN..].try_into().unwrap())?;
                if target.tag.is_external() { self.externs.payload(target)?; }
                return Ok(Some(target));
            }
            if rows.len() == 1 { break; }
            rows = if key < &sym.0[..] { &rows[mid + 1..] } else { &rows[..mid] };
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{index::{sha256, Section}, page::PageTables, NeverCancel, SectionDirRow};
    use alloc::{vec, vec::Vec};

    fn sha(bytes: &[u8]) -> Digest32 { sha256(bytes, &NeverCancel).unwrap() }

    fn directory(section: Section, bytes: &[u8]) -> SectionDirRow {
        SectionDirRow { section: section as u16, encoding: 0, flags: 0, offset: 0, stored_len: bytes.len() as u64,
            raw_len: bytes.len() as u64, count: bytes.len() as u64, sha256: sha(bytes) }
    }

    #[test]
    fn fast_winners_preserve_the_full_measured_generation() {
        use crate::{LoweringMode, TierRank, TierVerdict};
        let mut row = FastColdRow::default();
        for rank in [TierRank::O1, TierRank::O3Baseline, TierRank::O3Pgo] {
            let profile_present = rank == TierRank::O3Pgo;
            let verdict = TierVerdict { rank, mode: LoweringMode::Plain, verified: true,
                provisional: false, counting_eligible: true, capped: false, profile_present,
                profile_gen: if profile_present { u64::MAX } else { 0 } };
            row.set_verdict(verdict).unwrap();
            let mut bytes = Vec::new();
            row.encode(&mut bytes).unwrap();
            assert_eq!(FastColdRow::decode(&bytes).unwrap().verdict(), Ok(verdict));
        }
        row.verdict_packed |= 1 << 24;
        assert!(row.verdict().is_err());
        row.verdict_packed &= !(1 << 24);
        row.profile_gen = 0;
        assert!(row.verdict().is_err());
    }

    #[test]
    fn fast_rows_and_launch_authenticate_each_block() {
        let d = |n| Digest32([n; 32]);
        let startup = FastStartupFn { slot_id: 1, exec_off: 64, code_len: 7, unwind_len: 9, pack_idx: 0, frame_id: 2,
            raw_off: 4, raw_len: 64, object_id: d(1), verdict_packed: 7 };
        let data = FastDataItem { ro_off: 32, rw_off: 24, tls_off: 4, flags: FastDataItem::PRIVATE | FastDataItem::STATIC,
            pack_idx: 0, frame_id: 3, raw_off: 6, raw_len: 512, static_def_off: 8, static_def_len: 12 };
        let mut bytes = Vec::new();
        startup.encode(&mut bytes).unwrap();
        assert_eq!(FastStartupFn::decode(&bytes), Ok(startup));
        bytes.clear();
        data.encode(&mut bytes).unwrap();
        assert_eq!(FastDataItem::decode(&bytes), Ok(data));
        let row = FastColdRow { sym: d(2), pack_idx: 0, flags: 3, frame_id: 4, raw_off: 5, raw_len: 500, verdict_packed: 7,
            object_id: d(8), cert_digest: d(9), dep_summary_digest: d(10), alias_target: 11,
            vtable_first: 12, vtable_count: 13, name_off: BLOCK_SIZE as u64, name_len: 2,
            family: d(14), profile_gen: 15, proof_off: 16, proof_len: 17, code_len: 18, unwind_len: 19, code_align: 16, reloc_count: 21 };
        let mut cold = Vec::new();
        for _ in 0..257 { row.encode(&mut cold).unwrap(); }
        let rows = FastRows::decode(&cold).unwrap();
        assert_eq!(rows.get(256), Ok(row));
        assert!(rows.get(257).is_err());
        let names = vec![b'a'; BLOCK_SIZE + 2];
        let stamp = (TargetArch::Aarch64, BodyFeatureStamp { ir_feature_mask: 1, core_abi: 7, feature_epoch: d(3) });
        let input = LaunchInput { roots: &[0, 1], ctors: &[2, 2], callbacks: &[3], feature_stamps: &[stamp], pack_heads: &[d(4)] };
        let header = FastHeader { root_crate: d(5), total_syms: 257, frontier_slots: 4, startup_fns: 1,
            data_items: 1, bindings: 2, ro_len: 80, rw_len: 96, exec_len: 128 };
        let mut launch = Vec::new();
        FastLaunch::encode(header, input, &cold, &names, &sha, &mut launch).unwrap();
        let cold_hashes: Vec<_> = cold.chunks(BLOCK_SIZE).map(sha).collect();
        let name_hashes: Vec<_> = names.chunks(BLOCK_SIZE).map(sha).collect();
        let encode = |rows: &[Digest32], labels: &[Digest32]| {
            let mut out = Vec::new();
            FastLaunch::encode_with_hashes(header, input, &cold, &names, rows, labels, &mut out)?;
            Ok::<_, WireError>(out)
        };
        assert_eq!(encode(&cold_hashes, &name_hashes).unwrap(), launch);
        assert!(encode(&cold_hashes[..1], &name_hashes).is_err());
        assert!(encode(&cold_hashes, &name_hashes[..1]).is_err());
        let decoded = FastLaunch::decode(&launch).unwrap();
        decoded.check().unwrap();
        assert_eq!(decoded.header, header);
        assert!(decoded.roots.iter().eq([Ok(0), Ok(1)]));
        assert!(decoded.ctors.iter().eq([Ok(2), Ok(2)]));
        assert_eq!(decoded.callbacks.get(0), Ok(3));
        assert_eq!(decoded.feature_stamps.get(0), Ok(stamp));
        assert_eq!(decoded.pack_heads.get(0), Ok(d(4)));
        for (bytes, hashes) in [(&cold, decoded.cold_hashes), (&names, decoded.name_hashes)] {
            assert_eq!(hashes.len(), 2);
            for (i, block) in bytes.chunks(BLOCK_SIZE).enumerate() {
                let mut expected = hashes.get(i).unwrap();
                verify_block(block, expected, &sha).unwrap();
                for b in 0..Digest32::LEN {
                    expected.0[b] ^= 1;
                    assert!(verify_block(block, expected, &sha).is_err());
                    expected.0[b] ^= 1;
                }
                let mut damaged = block.to_vec();
                for at in [0, block.len() - 1] {
                    damaged[at] ^= 1;
                    assert!(verify_block(&damaged, expected, &sha).is_err());
                    damaged[at] ^= 1;
                }
            }
        }
        let dir = directory(Section::FastLaunch, &launch);
        for at in 0..launch.len() {
            launch[at] ^= 1;
            assert!(PageTables::verify_section(&dir, &launch, &sha).is_err(), "launch byte {at}");
            launch[at] ^= 1;
            assert!(FastLaunch::decode(&launch[..at]).is_err());
        }
        let duplicate = LaunchInput { feature_stamps: &[stamp, stamp], ..input };
        assert!(FastLaunch::encode(header, duplicate, &cold, &names, &sha, &mut Vec::new()).is_err());
    }

    #[test]
    fn direct_slot_count_excludes_thunk_keys_and_detects_extra_keys() {
        let target = FastTarget { tag: FastTag::Slot, flags: 0, aux: 0, a: 0, b: 0 };
        let own = FastBindingRow { sym: Digest32([1; 32]), target };
        let other = FastBindingRow { sym: Digest32([2; 32]), target: FastTarget { b: 9, ..target } };
        let mut bytes = Vec::new();
        FastBindings::encode(&[own], FastExterns::default(), &mut bytes).unwrap();
        let slots_only = FastBindings::decode(&bytes, 1).unwrap();
        slots_only.check_descriptor_count(1, 0).unwrap();
        assert!(slots_only.check_descriptor(&other.sym, 9).is_err());
        assert!(slots_only.check_descriptor_count(1, 1).is_err());
        assert!(slots_only.check_descriptor_count(2, 0).is_err());
        for extra in [other.target, FastTarget { flags: 1, ..target }, FastTarget { aux: 1, ..target }, target] {
            bytes.clear();
            FastBindings::encode(&[own, FastBindingRow { target: extra, ..other }], FastExterns::default(), &mut bytes).unwrap();
            let table = FastBindings::decode(&bytes, 2).unwrap();
            assert_eq!(table.direct_slot(&own.sym), Ok(Some(0)));
            assert_eq!(table.lookup(&other.sym), Ok(Some(extra)));
            assert_eq!(table.check_direct_count(1).is_ok(), extra != target);
            assert_eq!(table.check_descriptor(&other.sym, 9).is_ok(), extra == other.target);
            assert!(table.check_descriptor(&other.sym, 8).is_err());
            assert!(table.check_descriptor(&own.sym, 9).is_err());
            table.check_descriptor_count(1, 1).unwrap();
            assert!(table.check_descriptor_count(1, 2).is_err());
            assert!(table.check_descriptor_count(1, 0).is_err());
            assert_eq!(table.direct_slot(&other.sym), Ok((extra == target).then_some(0)));
        }
        bytes[PREFIX_BYTES + FastBindingRow::LEN + Digest32::LEN] = 255;
        assert!(FastBindings::decode(&bytes, 2).unwrap().check_direct_count(1).is_err());
    }

    #[test]
    fn binding_hashes_end_before_the_cold_proofs() {
        let mut bytes = vec![0; FastBindings::index_len(1).unwrap()];
        let at = bytes.len();
        bytes.extend_from_slice(FAST_FORMAT);
        let mut hydration = FAST_FORMAT.to_vec();
        hydration.put_u64(FAST_FORMAT.len() as u64).unwrap();
        for block in bytes[..at].chunks(BLOCK_SIZE).chain(bytes[at..].chunks(BLOCK_SIZE)) {
            hydration.extend_from_slice(&sha(block).0);
        }
        bytes.extend_from_slice(b"proof");
        let valid = |b: &[u8], h: &[u8]| BindingBlocks::decode(b, 1, h)
            .is_ok_and(|v| v.blocks().all(|(block, digest)| verify_block(block, digest.unwrap(), &sha).is_ok()));
        assert!(valid(&bytes, &hydration));
        assert_eq!(BindingBlocks::decode(&bytes, 1, &hydration).unwrap().proofs, b"proof");
        assert!(!valid(&bytes, &hydration[..hydration.len() - Digest32::LEN]));
        bytes[at - 1] ^= 1;
        assert!(!valid(&bytes, &hydration));
        bytes[at - 1] ^= 1;
        hydration[FAST_FORMAT.len()] += 1;
        assert!(!valid(&bytes, &hydration));
    }

    #[test]
    fn fast_bindings_reject_damage_at_every_byte() {
        let target = FastTarget { tag: FastTag::Slot, flags: 2, aux: 3, a: 4, b: 0 };
        let first = FastBindingRow { sym: Digest32::ZERO, target };
        let mut second = first;
        second.sym.0[31] = 1;
        let last = FastBindingRow { sym: Digest32([255; 32]), target: FastTarget { tag: FastTag::Foreign, b: 1, ..target } };
        let blob = FastExterns(b"_name");
        let mut bytes = Vec::new();
        FastBindings::encode(&[first, second, last], blob, &mut bytes).unwrap();
        let mut index = Vec::new();
        FastBindings::encode_index(&[first, second, last], blob, &mut index).unwrap();
        let mut split = Vec::new();
        for i in 0..3 {
            FastBindings::encode_range(&[first, second, last], i..i + 1, blob, &mut split).unwrap();
        }
        assert_eq!(split, index);
        assert!(FastBindings::encode_range(&[second, first], 1..2, blob, &mut Vec::new()).is_err());
        assert!(FastBindings::encode_range(&[first, first], 1..2, blob, &mut Vec::new()).is_err());
        assert!(FastBindings::encode_range(&[first, last], 1..2, FastExterns(&[]), &mut Vec::new()).is_err());
        assert_eq!(index.len(), FastBindings::index_len(3).unwrap());
        assert_eq!(index, bytes[..index.len()]);
        assert!(FastBindings::decode(&bytes[..index.len() - 1], 3).is_err());
        let table = FastBindings::decode(&bytes, 3).unwrap();
        for row in [first, second, last] { assert_eq!(table.lookup(&row.sym), Ok(Some(row.target))); }
        assert_eq!(table.externs.payload(last.target), Ok(&b"name"[..]));
        assert_eq!(table.lookup(&Digest32([4; 32])), Ok(None));
        assert!(FastBindings::encode(&[second, first], blob, &mut Vec::new()).is_err());
        assert!(FastBindings::encode(&[first, first], blob, &mut Vec::new()).is_err());
        assert!(FastBindings::encode(&[last], FastExterns(&[]), &mut Vec::new()).is_err());
        let dir = directory(Section::FastBindings, &bytes);
        PageTables::verify_section(&dir, &bytes, &sha).unwrap();
        // Exercise every prefix byte through its actual bucket. Rehashing the
        // entire 256 KiB for every single bucket mutation would be quadratic.
        for at in 0..PREFIX_BYTES {
            let mut sym = Digest32::ZERO;
            sym.0[..2].copy_from_slice(&((at / 4) as u16).to_be_bytes());
            bytes[at] ^= 0x80;
            assert!(FastBindings::decode(&bytes, 3).unwrap().lookup(&sym).is_err(), "prefix byte {at}");
            bytes[at] ^= 0x80;
        }
        for at in [0, PREFIX_BYTES / 2, PREFIX_BYTES - 1].into_iter().chain(PREFIX_BYTES..bytes.len()) {
            bytes[at] ^= 1;
            assert!(PageTables::verify_section(&dir, &bytes, &sha).is_err(), "binding byte {at}");
            bytes[at] ^= 1;
        }
    }
}
