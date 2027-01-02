//! Writing schema-4 image pages from their logical tables.

use super::*;
use crate::blocks::encode_blocks;
use alloc::vec::Vec;

/// One slot: its digests and its other cold fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Slot {
    pub digest: ColdDigest,
    pub meta: ColdMeta,
}

/// Slabs and tables supplied by the linker. The RW tail is not stored.
#[derive(Clone, Copy, Debug)]
pub struct FastDataImage<'a> {
    pub ro: &'a [u8],
    pub rw_init: &'a [u8],
    pub rw_total_len: u64,
    pub align: u32,
    pub relocs: &'a [FastDataReloc],
    pub map: &'a [FastDataMap],
}

impl Default for FastDataImage<'_> {
    fn default() -> Self {
        Self { ro: &[], rw_init: &[], rw_total_len: 0, align: 1, relocs: &[], map: &[] }
    }
}

impl FastDataImage<'_> {
    fn encode(&self) -> Result<Vec<u8>, WireError> {
        let head = DataHead { ro_len: self.ro.len() as u64, rw_init_len: self.rw_init.len() as u64, rw_total_len: self.rw_total_len,
            align: self.align, reloc_count: count32(self.relocs.len())?, data_map_count: count32(self.map.len())? };
        let mut bytes = Vec::new();
        head.encode(&mut bytes)?;
        bytes.put(self.ro)?;
        bytes.put(self.rw_init)?;
        bytes.put_zeros((head.relocs_off()? - head.init_end()?) as usize)?;
        for reloc in self.relocs { reloc.encode(&mut bytes)?; }
        Ok(bytes)
    }
}

/// Everything an image page holds. FastDict, FastProofs and FastNames are opaque byte
/// streams here (FastProofs from [`crate::proofs::encode_proofs`]).
#[derive(Clone, Copy, Debug)]
pub struct ImageInput<'a> {
    pub generation: u64,
    pub launch: LaunchHead,
    pub roots: &'a [u32],
    pub ctors: &'a [u32],
    pub callbacks: &'a [u32],
    pub feature_stamps: &'a [(TargetArch, BodyFeatureStamp)],
    pub packs: &'a [PackEntry],
    pub pack_heads: &'a [Digest32],
    pub profile_gens: &'a [ProfileGen],
    /// The scopes of `proofs` ([`crate::proofs::cert_scopes`]).
    pub cert_scopes: &'a [Digest32],
    pub startup: &'a [FastStartupFn],
    pub slots: &'a [Slot],
    /// Strictly ascending by symbol.
    pub descriptors: &'a [(Digest32, FastTarget)],
    pub desc_pool: &'a [u8],
    pub data: FastDataImage<'a>,
    pub import_count: u32,
    /// Imports in key order (digest, u32 length, descriptor) then the runtime setup payload.
    pub plan: &'a [u8],
    pub dict: &'a [u8],
    pub proofs: &'a [u8],
    pub names: &'a [u8],
}

/// The digest of a block table's head and offsets, then of each stored block.
fn block_digests(section: &[u8], blocks: &[Range<usize>], sha: &dyn Sha256) -> Vec<Digest32> {
    let table = blocks.first().map_or(section.len(), |r| r.start);
    core::iter::once(sha.sha256(&section[..table])).chain(blocks.iter().map(|r| sha.sha256(&section[r.clone()]))).collect()
}

fn rows<T>(items: &[T], mut put: impl FnMut(&T, &mut Vec<u8>) -> Result<(), WireError>) -> Result<Vec<u8>, WireError> {
    let mut out = Vec::new();
    for item in items { put(item, &mut out)?; }
    Ok(out)
}

/// The page file of `input`. The catalog row's `head_sha256` is the digest of its first
/// [`HEAD_LEN`] bytes.
pub fn encode_image(input: &ImageInput<'_>, sha: &dyn Sha256) -> Result<Vec<u8>, WireError> {
    require(u32::try_from(input.slots.len()).is_ok(), "symbol count")?;
    let packs = rows(input.packs, |p, w| p.encode(w))?;
    let startup = rows(input.startup, |r, w| r.encode(w))?;
    let syms: Vec<Digest32> = input.slots.iter().map(|s| s.digest.sym).collect();
    let mut slot_lookup = Vec::new();
    SlotLookup::encode(&syms, &mut slot_lookup)?;
    let mut desc_lookup = Vec::new();
    DescLookup::encode(input.descriptors, &mut desc_lookup)?;
    let block = |s: ImageSection| s.block_raw().ok_or(WireError::Invalid { field: "block section" });
    let mut boot = Vec::new();
    let aliases = input.slots.iter().enumerate().filter(|(_, s)| s.meta.alias_target != ColdMeta::NO_ALIAS);
    boot.put_u32(count32(aliases.clone().count())?)?;
    boot.put_u32(input.import_count)?;
    boot.put_u32(count32(input.descriptors.iter().filter(|(_, t)| is_symbol(t)).count())?)?;
    for (i, slot) in aliases {
        Alias { slot_id: i as u32, target: slot.meta.alias_target }.encode(&mut boot)?;
    }
    boot.put(input.plan)?;
    let (plan, _) = encode_blocks(&boot, block(ImageSection::FastBootPlan)?)?;
    let (data_image, data_blocks) = encode_blocks(&input.data.encode()?, block(ImageSection::FastDataImage)?)?;
    let data_map = rows(input.data.map, |r, w| r.encode(w))?;
    let (desc_pool, desc_blocks) = encode_blocks(input.desc_pool, block(ImageSection::FastDescPool)?)?;
    let digests = rows(input.slots, |s, w| s.digest.encode(w))?;
    let mut meta_raw = Vec::new();
    for chunk in input.slots.chunks(META_ROWS as usize) {
        let block: Vec<ColdMeta> = chunk.iter().map(|s| s.meta).collect();
        ColdMeta::encode_block(&block, &mut meta_raw)?;
    }
    let (meta, meta_blocks) = encode_blocks(&meta_raw, block(ImageSection::FastColdMeta)?)?;
    let (proofs, proof_blocks) = encode_blocks(input.proofs, block(ImageSection::FastProofs)?)?;
    let (names, name_blocks) = encode_blocks(input.names, block(ImageSection::FastNames)?)?;
    let digest_hashes: Vec<Digest32> = chunk_digests(&digests, sha).collect();
    let dict_hashes: Vec<Digest32> = chunk_digests(input.dict, sha).collect();
    let meta_hashes = block_digests(&meta, &meta_blocks, sha);
    let slot_lookup_hashes: Vec<_> = chunk_digests(&slot_lookup, sha).collect();
    let desc_lookup_hashes: Vec<_> = chunk_digests(&desc_lookup, sha).collect();
    let desc_pool_hashes = block_digests(&desc_pool, &desc_blocks, sha);
    let data_image_hashes = block_digests(&data_image, &data_blocks, sha);
    let data_map_hashes: Vec<_> = chunk_digests(&data_map, sha).collect();
    let proof_hashes = block_digests(&proofs, &proof_blocks, sha);
    let name_hashes = block_digests(&names, &name_blocks, sha);
    let tables = LaunchTables { roots: input.roots, ctors: input.ctors, callbacks: input.callbacks, feature_stamps: input.feature_stamps,
        pack_heads: input.pack_heads, profile_gens: input.profile_gens, cert_scopes: input.cert_scopes, digest_hashes: &digest_hashes, dict_hashes: &dict_hashes,
        proof_hashes: &proof_hashes, name_hashes: &name_hashes, meta_hashes: &meta_hashes, slot_lookup_hashes: &slot_lookup_hashes,
        desc_lookup_hashes: &desc_lookup_hashes, desc_pool_hashes: &desc_pool_hashes, data_image_hashes: &data_image_hashes,
        data_map_hashes: &data_map_hashes };
    let mut launch = Vec::new();
    ImageLaunch::encode(&input.launch, &tables, &mut launch)?;
    let sections: [&[u8]; IMAGE_SECTIONS] = [&launch, &packs, &startup, &plan, &data_image, &data_map,
        &slot_lookup, &desc_lookup, &desc_pool, &digests, &meta, input.dict, &proofs, &names];
    let head = ImageHead::layout(input.generation, sections, sha)?;
    let len = crate::to_usize(head.file_len, "image size")?;
    let mut out = Vec::new();
    out.try_reserve_exact(len).map_err(|_| WireError::NoRoom { at: 0, need: len })?;
    head.encode(&mut out)?;
    for ((_, row), bytes) in head.rows().zip(sections) {
        out.put_zeros(crate::to_usize(row.offset - out.len() as u64, "image padding")?)?;
        out.put(bytes)?;
    }
    Ok(out)
}
