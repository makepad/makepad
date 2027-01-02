use super::*;
use crate::fast::FastTag;
use crate::index::sha256;
use crate::proofs::{cert_digest, cert_scopes, encode_proofs, key_of, ProofCert, ProofInputs, OWN_LOWERING};
use crate::recipe::AppKey;
use crate::{FileId16, LoweringMode, NeverCancel, TierRank};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write as _;

fn sha(bytes: &[u8]) -> Digest32 { sha256(bytes, &NeverCancel).unwrap() }
fn d(n: u8) -> Digest32 { Digest32([n; 32]) }
fn tagged(tag: &str, i: u32) -> Digest32 { sha(&[tag.as_bytes(), &i.to_le_bytes()].concat()) }

const ALIAS: u32 = 3;
const UNSELECTED: u32 = 5;
const SHARED: u32 = 6;
const INPUTS: Digest32 = Digest32([0x5e; 32]);

fn class_of(i: u32) -> SlotClass {
    match i % 7 {
        ALIAS if i >= 2 => SlotClass::Alias(i - 2),
        UNSELECTED => SlotClass::Unselected,
        SHARED => SlotClass::Shared,
        _ => SlotClass::Physical,
    }
}

fn stamp(n: u8) -> (TargetArch, BodyFeatureStamp) {
    (TargetArch::Aarch64, BodyFeatureStamp { ir_feature_mask: 1, feature_epoch: d(n), core_abi: 2 })
}

/// A canonical certificate of slot `i`: a call to the next slot, a shared inline read, and
/// (for an exact one) its own lowering behind the replay guard.
fn certificate(i: u32, sym: &Digest32, next: &Digest32) -> Vec<u8> {
    let schema: u16 = if i % 5 == 0 { 2 } else { 4 };
    let coarse = i % 13 == 0;
    let inline = key_of(b"relax-inline-ctx-v1", &[&[0]], &sha);
    let own_fact = tagged("lowering", i);
    // (kind, subject tag, subject digest, context, fact)
    let mut reads: Vec<(u8, u8, Option<Digest32>, Digest32, Option<Digest32>)> = vec![
        (7, 1, Some(*next), Digest32::ZERO, None),
        (9, 2, Some(d(0x77)), inline, Some(d(0x78))),
        (OWN_LOWERING, 4, None, if coarse { d(0x33) } else { Digest32::ZERO }, Some(own_fact)),
    ];
    let wire = |reads: &[(u8, u8, Option<Digest32>, Digest32, Option<Digest32>)], full: bool| {
        let mut out = Vec::new();
        let common = crate::proofs::common_contexts(&sha);
        for &(kind, tag, subject, ctx, fact) in reads {
            let t = if full { 0 } else { common.iter().position(|c| *c == ctx).map_or(0, |n| n as u8 + 1) };
            out.push(kind | t << 5);
            out.push(tag);
            if let Some(s) = subject { out.extend_from_slice(&s.0); }
            if t == 0 { out.extend_from_slice(&ctx.0); }
            match fact {
                Some(f) => {
                    out.push(1);
                    out.extend_from_slice(&f.0);
                }
                None => out.extend_from_slice(&[2, 1]),
            }
        }
        out
    };
    if !coarse {
        let guard = key_of(b"relax-body-inputs-v1", &[&sym.0, &INPUTS.0, &wire(&reads, true)], &sha);
        reads[2].3 = guard;
    }
    let mut out = Vec::new();
    out.put_u16(schema).unwrap();
    let (arch, s) = stamp(if i % 2 == 0 { 1 } else { 2 });
    out.put_u16(arch as u16).unwrap();
    s.encode(&mut out).unwrap();
    if coarse {
        out.put_u8(1).unwrap();
        out.put(&d(0x44).0).unwrap();
    } else {
        out.put_u8(0).unwrap();
    }
    out.put_u32(reads.len() as u32).unwrap();
    out.extend_from_slice(&wire(&reads, schema == 2));
    out
}

/// Everything a test image holds, kept so a test can change one table.
#[derive(Clone)]
struct Fixture {
    launch: LaunchHead,
    roots: Vec<u32>,
    ctors: Vec<u32>,
    callbacks: Vec<u32>,
    stamps: Vec<(TargetArch, BodyFeatureStamp)>,
    packs: Vec<PackEntry>,
    pack_heads: Vec<Digest32>,
    profile_gens: Vec<ProfileGen>,
    scopes: Vec<Digest32>,
    startup: Vec<FastStartupFn>,
    slots: Vec<Slot>,
    descriptors: Vec<(Digest32, FastTarget)>,
    data: Vec<FastDataMap>,
    ro: Vec<u8>,
    rw_init: Vec<u8>,
    relocs: Vec<FastDataReloc>,
    desc_pool: Vec<u8>,
    plan: Vec<u8>,
    dict: Vec<u8>,
    proofs: Vec<u8>,
    names: Vec<u8>,
}

fn seal() -> AppSeal {
    AppSeal { key: AppKey { app_id_digest: d(1), target_triple_digest: d(2), profile_digest: d(3) }, source_seal: d(4), std_digest: d(5),
        abi: d(6), codegen_id: d(7), host_provided_abi: d(8), feature_flags: 9, profile_flags: 10, build_env_digest: d(11) }
}

fn fixture(n: u32, data_items: u32) -> Fixture {
    let syms: Vec<Digest32> = (0..n).map(|i| tagged("sym", i)).collect();
    let family = |i: u32| tagged("family", match class_of(i) { SlotClass::Alias(t) => t, _ => i });
    let mut names = String::new();
    let mut slots = Vec::new();
    let mut certs = Vec::new();
    let mut owners = Vec::new();
    let mut profile_gens = Vec::new();
    for i in 0..n {
        let name_off = names.len() as u64;
        write!(names, "crate::module::function_{i}").unwrap();
        let digest = ColdDigest { sym: syms[i as usize], family: family(i), ..Default::default() };
        let mut meta = ColdMeta { dict_ord: i, name_off, name_len: (names.len() as u64 - name_off) as u32, alias_target: ColdMeta::NO_ALIAS,
            ..Default::default() };
        let mut slot = Slot { digest, meta };
        match class_of(i) {
            class @ (SlotClass::Physical | SlotClass::Shared) => {
                let shared = class == SlotClass::Shared;
                let pgo = i % 11 == 0 && !shared;
                let verdict = TierVerdict { rank: if shared { TierRank::O3Baseline } else if pgo { TierRank::O3Pgo } else { TierRank::O1 }, mode: LoweringMode::Normal, verified: true,
                    provisional: false, counting_eligible: !pgo, capped: false, profile_present: pgo, profile_gen: if pgo { u64::from(i) + 1 } else { 0 } };
                if pgo { profile_gens.push(ProfileGen { slot_id: i, generation: u64::from(i) + 1 }); }
                meta = ColdMeta { pack_idx: i % 2, frame_id: i / 100, raw_off: (i % 100) * 64, raw_len: 64,
                    verdict: ColdMeta::pack_verdict(&verdict, 16).unwrap(), code_len: 100 + i % 50, unwind_len: 8, reloc_count: i % 9, ..meta };
                if shared { (meta.raw_len, meta.shared_len) = (0, 64); }
                let cert = certificate(i, &syms[i as usize], &syms[((i + 1) % n) as usize]);
                slot.digest.object_id = tagged("object", i);
                slot.digest.cert_digest = cert_digest(&cert, &sha);
                certs.push(cert);
                owners.push(i);
            }
            SlotClass::Alias(target) => meta.alias_target = target,
            SlotClass::Unselected => {}
        }
        slot.meta = meta;
        slots.push(slot);
    }
    let stamps = vec![stamp(1), stamp(2)];
    let slot_of = |sym: &Digest32| syms.iter().position(|s| s == sym).map(|p| p as u32);
    let input: Vec<ProofCert<'_>> = certs.iter().zip(&owners).map(|(c, &o)| ProofCert { canonical: c, owner: syms[o as usize] }).collect();
    let scopes = cert_scopes(&input).unwrap();
    let (proofs, spans) = encode_proofs(&input, &ProofInputs { stamps: &stamps, scopes: &scopes, sealed_inputs: INPUTS }, &slot_of, &sha).unwrap();
    for (&slot, (off, len)) in owners.iter().zip(spans) {
        let meta = &mut slots[slot as usize].meta;
        (meta.proof_off, meta.proof_len) = (off, len);
    }
    let desc_pool: Vec<u8> = (0..200_000u32).map(|i| if i % 4096 < 2048 { (i % 7) as u8 } else { (i.wrapping_mul(2_654_435_761) >> 11) as u8 }).collect();
    let mut plan = d(22).0.to_vec();
    plan.put_u32(4).unwrap();
    plan.put(b"host").unwrap();
    plan.extend((0..n).map(|id| if class_of(id) == SlotClass::Shared || class_of(id) == SlotClass::Physical && id % 11 == 0 { FastBootPlan::O3 } else { 0 }));
    for index in [0, 0] {
        plan.put_u32(1).unwrap();
        plan.put_u32(index).unwrap();
    }
    plan.put_u32(1).unwrap();
    plan.put_u16(FastBootPlan::DEF).unwrap();
    plan.put(&d(23).0).unwrap();
    plan.put_u32(3).unwrap();
    plan.put(b"def").unwrap();
    plan.put_u32(1).unwrap();
    plan.put(&d(24).0).unwrap();
    plan.put_u32(1).unwrap();
    plan.put(&d(25).0).unwrap();
    plan.put_u32(4).unwrap();
    plan.put(b"name").unwrap();
    plan.put_u32(1).unwrap();
    plan.put_u32(0).unwrap();
    let mut data = Vec::new();
    let mut ro = Vec::new();
    let mut rw_init = Vec::new();
    let mut rw_len = 0;
    for i in 0..data_items {
        let slab = i % 2;
        let offset = i / 2 * 128;
        data.push(FastDataMap { data_id: tagged("data", i), init_digest: tagged("init", i), size: 128, align: 8, provenance: 1, slab, offset });
        if slab == 0 { ro.extend_from_slice(&[i as u8; 128]); } else {
            rw_len += 128;
            if i < data_items / 2 { rw_init.extend_from_slice(&[i as u8; 128]); }
        }
    }
    data.sort_unstable_by_key(|r| r.data_id);
    let relocs = if data.is_empty() { vec![] } else {
        rw_init[..16].fill(0);
        [(FastDataReloc::RO, 32), (FastDataReloc::SLOT, 1), (FastDataReloc::RW, rw_init.len() as u32), (FastDataReloc::IMPORT, 0)]
            .into_iter().enumerate().map(|(i, (target_kind, target_idx))| FastDataReloc {
                dst_slab: i as u32 / 2, dst_off: 8 * (i as u32 % 2), target_kind, target_idx,
            }).collect()
    };
    let mut descriptors: Vec<(Digest32, FastTarget)> = (0..300u32).map(|i| {
        let target = match i % 3 {
            0 => FastTarget { tag: FastTag::RoData, flags: 0, aux: 0, a: 0, b: u64::from(i) * 8 },
            1 => FastTarget { tag: FastTag::Foreign, flags: 0, aux: 0, a: 12, b: u64::from(i) * 100 },
            _ => FastTarget { tag: FastTag::Slot, flags: 1, aux: 0, a: i % n, b: 0 },
        };
        (tagged("descriptor", i), target)
    }).collect();
    descriptors.sort_unstable_by_key(|r| r.0);
    let physical: Vec<u32> = (0..n).filter(|&i| class_of(i) == SlotClass::Physical).collect();
    let (mut next, mut exec) = (0u64, 0u64);
    let startup = physical.iter().take(20).map(|&i| {
        let m = slots[i as usize].meta;
        let row = FastStartupFn { slot_id: i, exec_off: next, code_len: m.code_len, unwind_len: m.unwind_len, pack_idx: m.pack_idx,
            frame_id: m.frame_id, raw_off: m.raw_off, raw_len: m.raw_len, object_id: slots[i as usize].digest.object_id,
            verdict_packed: m.verdict_packed() };
        exec = next + u64::from(m.code_len + m.unwind_len);
        next = exec.next_multiple_of(16);
        row
    }).collect();
    let packs = (1..=2u8).map(|p| PackEntry { pack_id: FileId16([p; 16]), file_len: 4096, sha256: d(0xa0 + p), pack_flags: 0 }).collect();
    Fixture {
        launch: LaunchHead { seal: seal(), sealed_inputs: INPUTS, root_crate: d(12), ro_len: ro.len() as u64, rw_len, exec_len: exec,
            mapped_o1: (physical.len() - profile_gens.len()) as u32, mapped_o3_pgo: profile_gens.len() as u32,
            mapped_o3_baseline: 0, startup_slot_count: 0 },
        roots: vec![0, 1], ctors: vec![2, 2], callbacks: vec![UNSELECTED], stamps, packs, pack_heads: vec![d(0xb1), d(0xb2)], profile_gens, scopes,
        startup, slots, descriptors, data, ro, rw_init, relocs, desc_pool, plan, dict: (0..70_000u32).map(|i| (i % 251) as u8).collect(), proofs, names: names.into_bytes(),
    }
}

impl Fixture {
    fn input(&self) -> ImageInput<'_> {
        ImageInput { generation: 7, launch: self.launch, roots: &self.roots, ctors: &self.ctors, callbacks: &self.callbacks,
            feature_stamps: &self.stamps, packs: &self.packs, pack_heads: &self.pack_heads, profile_gens: &self.profile_gens, cert_scopes: &self.scopes,
            startup: &self.startup, slots: &self.slots, descriptors: &self.descriptors, desc_pool: &self.desc_pool,
            data: FastDataImage { ro: &self.ro, rw_init: &self.rw_init, rw_total_len: self.launch.rw_len, align: 8,
                relocs: &self.relocs, map: &self.data }, import_count: 1, plan: &self.plan, dict: &self.dict,
            proofs: &self.proofs, names: &self.names }
    }

    fn encode(&self) -> Vec<u8> { encode_image(&self.input(), &sha).unwrap() }

    fn check(&self) -> Result<ImageReport, WireError> {
        let file = self.encode();
        check_image(&file, None, &mut SliceSource(&file), &sha, &NeverCancel)
    }
}

fn entry(file: &[u8]) -> PageEntry {
    PageEntry { key: seal().key, kind: PageKind::Image, seal: crate::page::seal_digest(&seal(), &sha).unwrap(), written: 7,
        file: FileId16([9; 16]), file_len: file.len() as u64, head_sha256: sha(&file[..HEAD_LEN]), first_ref: 0, ref_count: 2 }
}

/// Rewrites the directory digests after an edit of section bytes.
fn reseal(file: &mut [u8]) {
    let head = ImageHead::parse(file, file.len() as u64).unwrap();
    let sections: Vec<Vec<u8>> = head.rows().map(|(s, _)| { let r = head.range(s); file[r.start as usize..r.end as usize].to_vec() }).collect();
    let refs: [&[u8]; IMAGE_SECTIONS] = core::array::from_fn(|i| &sections[i][..]);
    let mut out = Vec::new();
    ImageHead::layout(head.generation, refs, &sha).unwrap().encode(&mut out).unwrap();
    file[..HEAD_LEN].copy_from_slice(&out);
}

fn section_at(file: &[u8], s: ImageSection) -> Range<usize> {
    let r = ImageHead::parse(file, file.len() as u64).unwrap().range(s);
    r.start as usize..r.end as usize
}

fn refused(file: &[u8], entry: Option<&PageEntry>) -> bool {
    check_image(file, entry, &mut SliceSource(file), &sha, &NeverCancel).is_err()
}

#[test]
fn an_image_round_trips_with_unselected_slots_aliases_and_several_meta_blocks() {
    let f = fixture(2100, 600);
    let file = f.encode();
    let e = entry(&file);
    let report = check_image(&file, Some(&e), &mut SliceSource(&file), &sha, &NeverCancel).unwrap();
    let count = |c: fn(SlotClass) -> bool| (0..2100).filter(|&i| c(class_of(i))).count() as u32;
    assert_eq!((report.total_syms, report.physical, report.aliases, report.unselected),
        (2100, count(|c| c == SlotClass::Physical), count(|c| matches!(c, SlotClass::Alias(_))), count(|c| c == SlotClass::Unselected)));
    assert_eq!(report.shared, count(|c| c == SlotClass::Shared));
    assert_eq!((report.descriptors, report.data_items, report.startup_fns), (300, 600, 20));
    assert_eq!(report.launch, f.launch);
    assert!(is_image(&file) && !is_image(&[0; 16]));

    // Every table reads back as written, one block at a time.
    let head = ImageHead::open(&file, &e, &sha).unwrap();
    let at = |s: ImageSection| &file[section_at(&file, s)];
    let launch = ImageLaunch::decode(at(ImageSection::FastLaunch)).unwrap();
    assert_eq!(launch.profile_gen(0), Ok(1));
    assert_eq!(launch.profile_gen(1), Ok(0));
    let meta = crate::blocks::decode_blocks(at(ImageSection::FastColdMeta)).unwrap();
    let blocks: Vec<_> = meta.chunks(META_ROWS as usize * ColdMeta::LEN).collect();
    assert_eq!(blocks.len(), 3);
    for (b, block) in blocks.iter().enumerate() {
        let block = MetaBlock::new(block).unwrap();
        for (i, row) in block.rows().enumerate() {
            let slot = b * META_ROWS as usize + i;
            assert_eq!(row, f.slots[slot].meta, "slot {slot}");
            if i % 97 == 0 { assert_eq!(block.row(i), Ok(row)); }
        }
    }
    let digests = FastRows::<ColdDigest>::decode(at(ImageSection::FastColdDigests)).unwrap();
    assert!(digests.iter().map(Result::unwrap).eq(f.slots.iter().map(|s| s.digest)));
    let slots = SlotLookup::decode(at(ImageSection::FastSlotLookup), head.total_syms()).unwrap();
    let sym_of = |s: u32| digests.get(s as usize).map(|d| d.sym);
    for (i, s) in f.slots.iter().enumerate().step_by(13) { assert_eq!(slots.lookup(&s.digest.sym, sym_of), Ok(Some(i as u32))); }
    assert_eq!(slots.lookup(&d(0xee), sym_of), Ok(None));
    let descs = DescLookup::decode(at(ImageSection::FastDescLookup)).unwrap();
    for (sym, target) in &f.descriptors { assert_eq!(descs.lookup(sym), Ok(Some(*target))); }
    assert_eq!(descs.lookup(&f.slots[0].digest.sym), Ok(None));
    let map = FastRows::<FastDataMap>::decode(at(ImageSection::FastDataMap)).unwrap();
    assert!(map.iter().map(Result::unwrap).eq(f.data.iter().copied()));
    let data = crate::blocks::decode_blocks(at(ImageSection::FastDataImage)).unwrap();
    let header = DataHead::decode(&data[..DataHead::LEN]).unwrap();
    let start = DataHead::LEN;
    assert_eq!(&data[start..start + f.ro.len()], &f.ro);
    assert_eq!(&data[start + f.ro.len()..][..f.rw_init.len()], &f.rw_init);
    assert!(header.rw_total_len > header.rw_init_len);
    let relocs = FastRows::<FastDataReloc>::decode(&data[header.relocs_off().unwrap() as usize..]).unwrap();
    assert!(relocs.iter().map(Result::unwrap).eq(f.relocs.iter().copied()));
    let boot = crate::blocks::decode_blocks(at(ImageSection::FastBootPlan)).unwrap();
    let boot = FastBootPlan::decode(&boot, head.total_syms()).unwrap();
    assert_eq!(boot.plan, &f.plan);
    assert_eq!(boot.symbol_count, f.descriptors.len() as u32);
    assert_eq!(boot.traits[0], FastBootPlan::O3);
    assert_eq!(boot.startup.get(0), Ok(0));
    assert_eq!(boot.order.get(0), Ok(0));
    assert_eq!(boot.declarations().next().unwrap(), Ok((FastBootPlan::DEF, d(23), &b"def"[..])));
    assert_eq!(boot.statics.get(0), Ok(d(24)));
    let (key, name, makers) = boot.vtables().next().unwrap().unwrap();
    assert_eq!((key, name, makers.get(0)), (d(25), "name", Ok(0)));
    assert_eq!(boot.imports().next().unwrap(), Ok((d(22), &b"host"[..])));
    assert_eq!(boot.aliases.len(), report.aliases as usize);
    assert_eq!(boot.aliases.get(0), Ok(Alias { slot_id: 3, target: 1 }));
    assert_eq!(crate::blocks::decode_blocks(at(ImageSection::FastDescPool)).unwrap(), f.desc_pool);
    assert_eq!(crate::blocks::decode_blocks(at(ImageSection::FastNames)).unwrap(), f.names);
    assert_eq!(at(ImageSection::FastDict), &f.dict[..]);
    for gap in head.gaps() { assert!(file[gap.start as usize..gap.end as usize].iter().all(|b| *b == 0)); }
    for s in [ImageSection::FastSlotLookup, ImageSection::FastDescLookup, ImageSection::FastColdDigests, ImageSection::FastDict] {
        assert_eq!(head.row(s).offset % FAST_ALIGN, 0, "{s:?}");
    }
    // Schema-2 page readers refuse the page by its schema.
    assert_eq!(crate::page::PageTables::open(&file, &e, &sha).err(), Some(WireError::BadVersion { found: IMAGE_SCHEMA.into() }));
}

#[test]
fn a_shared_slot_names_a_whole_record_of_a_final_body() {
    struct Places<'a>(SliceSource<'a>, Vec<u32>, Vec<(u32, Placement, Digest32)>);
    impl ImageSource for Places<'_> {
        type Error = WireError;
        fn read(&mut self, at: u64, out: &mut [u8]) -> Result<(), WireError> { self.0.read(at, out) }
        fn packs(&mut self, _: &[PackEntry], _: &[Digest32]) -> Result<(), WireError> { Ok(()) }
        fn function(&mut self, slot: u32, _: &Placement, _: &Digest32) -> Result<(), WireError> { self.1.push(slot); Ok(()) }
        fn shared(&mut self, slot: u32, p: &Placement, id: &Digest32) -> Result<(), WireError> { self.2.push((slot, *p, *id)); Ok(()) }
        fn data(&mut self, _: &FastDataMap) -> Result<(), WireError> { Ok(()) }
    }
    let mut f = fixture(70, 0);
    let file = f.encode();
    let mut places = Places(SliceSource(&file), vec![], vec![]);
    check_image(&file, None, &mut places, &sha, &NeverCancel).unwrap();
    assert!(places.1.iter().all(|&s| class_of(s) == SlotClass::Physical));
    assert!(places.2.iter().map(|p| p.0).eq((0..70).filter(|&s| class_of(s) == SlotClass::Shared)));
    let m = f.slots[SHARED as usize].meta;
    assert_eq!(places.2[0].1, Placement { pack_idx: m.pack_idx, frame_id: m.frame_id, raw_off: m.raw_off, raw_len: 64 });
    assert_eq!(places.2[0].2, f.slots[SHARED as usize].digest.object_id);
    assert_eq!((m.record_len(), m.resolved().raw_len, m.resolved().shared_len, m.placed()), (64, 64, 0, true));

    let at = SHARED as usize;
    let good = f.slots[at];
    let mut bad = |edit: &dyn Fn(&mut Slot)| {
        f.slots[at] = good;
        edit(&mut f.slots[at]);
        f.check().is_err()
    };
    assert!(!bad(&|_| {}));
    assert!(bad(&|s| s.meta.raw_len = 64), "a record is a slot's own or shared, never both");
    assert!(bad(&|s| s.meta.shared_len = 0), "a certificate without a record");
    assert!(bad(&|s| s.digest.object_id = Digest32::ZERO));
    assert!(bad(&|s| s.meta.alias_target = 0));
    assert!(bad(&|s| s.meta.pack_idx = 2));
    let o1 = TierVerdict { rank: TierRank::O1, mode: LoweringMode::Normal, verified: true, provisional: false, counting_eligible: true,
        capped: false, profile_present: false, profile_gen: 0 };
    assert!(bad(&|s| s.meta.verdict = ColdMeta::pack_verdict(&o1, 16).unwrap()), "only a body no promotion replaces is shared");
}

#[test]
fn an_empty_image_checks() {
    let mut f = fixture(1, 0);
    (f.roots, f.ctors, f.callbacks, f.startup, f.descriptors, f.desc_pool, f.dict) = (vec![0, 0], vec![], vec![], vec![], vec![], vec![], vec![]);
    f.launch.exec_len = 0;
    let report = f.check().unwrap();
    assert_eq!((report.total_syms, report.physical, report.data_items, report.descriptors), (1, 1, 0, 0));
}

#[test]
fn slot_lookup_confirms_fingerprint_collisions_by_the_full_symbol() {
    // Equal first eight bytes: one bucket and one fingerprint for all of them.
    let syms: Vec<Digest32> = (0..40u8).map(|i| {
        let mut s = d(0x42);
        s.0[31] = i;
        s
    }).chain((0..300u32).map(|i| tagged("other", i))).collect();
    let mut bytes = Vec::new();
    SlotLookup::encode(&syms, &mut bytes).unwrap();
    let lookup = SlotLookup::decode(&bytes, syms.len() as u32).unwrap();
    assert_eq!(lookup.bits(), prefix_bits(syms.len() as u64));
    let mut confirms = 0;
    for (i, sym) in syms.iter().enumerate() {
        let found = lookup.lookup(sym, |s| {
            confirms += 1;
            Ok(syms[s as usize])
        });
        assert_eq!(found, Ok(Some(i as u32)));
    }
    assert!(confirms > syms.len(), "colliding fingerprints were confirmed by symbol");
    let mut absent = d(0x42);
    absent.0[31] = 200;
    assert_eq!(lookup.lookup(&absent, |s| Ok(syms[s as usize])), Ok(None));
    assert!(SlotLookup::decode(&bytes, syms.len() as u32 + 1).is_err());
    assert!(SlotLookup::decode(&bytes[..bytes.len() - 1], syms.len() as u32).is_err());
    let mut wide = bytes.clone();
    wide[0] += 1;
    assert!(SlotLookup::decode(&wide, syms.len() as u32).is_err(), "a prefix width other than the canonical one");
    // A bucket start past the rows is refused when that bucket is looked up.
    let mut far = bytes.clone();
    let b = bucket_of(&syms[0], lookup.bits()) as usize;
    far[4 + 4 * b..8 + 4 * b].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(SlotLookup::decode(&far, syms.len() as u32).unwrap().lookup(&syms[0], |s| Ok(syms[s as usize])).is_err());
    // Small tables use fewer prefix bits; an empty one none.
    assert_eq!((prefix_bits(0), prefix_bits(1), prefix_bits(2), prefix_bits(1000), prefix_bits(1 << 20)), (0, 0, 1, 9, 16));
    let mut empty = Vec::new();
    DescLookup::encode(&[], &mut empty).unwrap();
    assert_eq!(empty.len(), 8);
    assert_eq!(DescLookup::decode(&empty).unwrap().lookup(&d(1)), Ok(None));
    assert!(DescLookup::encode(&[(d(2), FastTarget { tag: FastTag::RoData, flags: 0, aux: 0, a: 0, b: 0 }); 2], &mut Vec::new()).is_err());
}

#[test]
fn cold_meta_columns_keep_full_width_values() {
    let rows: Vec<ColdMeta> = (0..1024u32).map(|i| ColdMeta { pack_idx: i, dict_ord: u32::MAX - i, frame_id: i * 3, raw_off: i << 20,
        raw_len: u64::from(i) << 33, verdict: i, alias_target: ColdMeta::NO_ALIAS - i, name_off: u64::MAX - u64::from(i), name_len: 70_000 + i,
        proof_off: u64::from(1024 - i) << 40, proof_len: 100_000 + i, code_len: i, unwind_len: i, reloc_count: 66_000 + i,
        shared_len: u32::MAX - i }).collect();
    let mut bytes = Vec::new();
    ColdMeta::encode_block(&rows, &mut bytes).unwrap();
    assert_eq!(bytes.len(), rows.len() * ColdMeta::LEN);
    let block = MetaBlock::new(&bytes).unwrap();
    assert!(block.rows().eq(rows.iter().copied()));
    assert_eq!(block.row(1023), Ok(rows[1023]));
    assert!(block.row(1024).is_err());
    assert!(ColdMeta::encode_block(&[], &mut Vec::new()).is_err());
    assert!(ColdMeta::encode_block(&vec![ColdMeta::default(); 1025], &mut Vec::new()).is_err());
    assert!(MetaBlock::new(&bytes[1..]).is_err());
}

#[test]
fn every_lazy_block_rejects_a_one_bit_change_on_first_touch() {
    use crate::blocks::{BlockHead, BlockTable, VerifiedBlocks};
    let mut f = fixture(2100, 800);
    let unselected = f.slots[UNSELECTED as usize];
    for i in 2100..7000 {
        let mut slot = unselected;
        slot.digest.sym = tagged("sym", i);
        slot.meta.dict_ord = i;
        f.slots.push(slot);
    }
    f.plan.splice(40 + 2100..40 + 2100, core::iter::repeat_n(0, 7000 - 2100));
    for i in 300..1500 { f.descriptors.push((tagged("descriptor", i), f.descriptors[0].1)); }
    f.descriptors.sort_unstable_by_key(|r| r.0);
    f.names.extend_from_slice(&vec![b'x'; DIGEST_CHUNK]);
    let file = f.encode();
    let head = ImageHead::parse(&file, file.len() as u64).unwrap();
    let launch = ImageLaunch::decode(&file[section_at(&file, ImageSection::FastLaunch)]).unwrap();
    verify_image(&head, &mut SliceSource(&file), &sha, &NeverCancel).unwrap();
    let mut sections = 0;
    for section in ImageSection::ORDER {
        let Some(hashes) = launch.hashes(section) else { continue };
        sections += 1;
        let bytes = &file[section_at(&file, section)];
        let raw = section.block_raw();
        let mut damaged = bytes.to_vec();
        let table = raw.map(|_| {
            let len = BlockHead::decode(bytes).unwrap().table_len().unwrap() as usize;
            let table = BlockTable::open(&bytes[..len], bytes.len() as u64).unwrap();
            damaged[len - 1] ^= 1;
            let cold = VerifiedBlocks::new(&damaged, hashes, raw).unwrap();
            assert_eq!(cold.get_block(0, &sha), Err(WireError::CorruptBlock), "{section:?} table");
            assert_eq!(cold.verified_count(), 0);
            damaged[len - 1] ^= 1;
            table
        });
        let count = hashes.len() - usize::from(table.is_some());
        assert!(count >= 2, "{section:?} needs multiple blocks");
        let good = VerifiedBlocks::new(bytes, hashes, raw).unwrap();
        assert_eq!(good.verified_count(), 0);
        for i in 0..count {
            let offset = table.map_or(i * DIGEST_CHUNK, |t| t.stored_range(i as u32).unwrap().start as usize);
            let block = good.get_block(i, &sha).unwrap();
            assert_eq!(block, &bytes[offset..offset + block.len()]);
            damaged[offset] ^= 1;
            let cold = VerifiedBlocks::new(&damaged, hashes, raw).unwrap();
            assert_eq!(cold.verified_count(), 0);
            for _ in 0..2 {
                assert_eq!(cold.get_block(i, &sha), Err(WireError::CorruptBlock), "{section:?} block {i}");
                assert_eq!(cold.verified_count(), usize::from(table.is_some()));
            }
            damaged[offset] ^= 1;
        }
        assert_eq!(good.verified_count(), hashes.len());
    }
    assert_eq!(sections, 10);
}

#[test]
fn damaged_pages_are_refused() {
    let f = fixture(1100, 40);
    let file = f.encode();
    let e = entry(&file);
    assert!(!refused(&file, Some(&e)));
    // Truncation, and any damaged byte of the head or of a section.
    for cut in [0, 10, HEAD_LEN - 1, HEAD_LEN, file.len() - 1] { assert!(refused(&file[..cut], None), "cut {cut}"); }
    let mut bad = file.clone();
    for at in (0..HEAD_LEN).chain((HEAD_LEN..file.len()).step_by(997)) {
        bad[at] ^= 0x10;
        assert!(refused(&bad, Some(&e)), "byte {at}");
        bad[at] ^= 0x10;
    }
    // Unknown header flags, section flags and features.
    for (at, field) in [(12, "file flags"), (DIR_OFF as usize + 4, "section flags"), (48, "required features"), (56, "optional features")] {
        let mut bad = file.clone();
        bad[at] = if at == 56 { 2 } else { 1 };
        assert!(ImageHead::parse(&bad, bad.len() as u64).is_err(), "{field}");
    }
    // Rewriting the section digest does not bypass the block digests.
    let head = ImageHead::open(&file, &e, &sha).unwrap();
    for s in ImageSection::ORDER.into_iter().take(4) {
        let mut bad = file.clone();
        bad[section_at(&file, s).end - 1] ^= 1;
        let err = verify_image(&head, &mut SliceSource(&bad), &sha, &NeverCancel).unwrap_err();
        assert_eq!(err, WireError::Invalid { field: "section sha256" }, "{s:?} changed during read-back");
    }
    for s in ImageSection::ORDER.into_iter().skip(4) {
        let mut bad = file.clone();
        let r = section_at(&bad, s);
        bad[r.end - 3] ^= 1;
        reseal(&mut bad);
        let err = check_image(&bad, None, &mut SliceSource(&bad), &sha, &NeverCancel).unwrap_err();
        assert!(matches!(err, WireError::Invalid { field: "image block sha256" | "image chunk sha256" }), "{s:?}: {err:?}");
    }
    // Lookup rows out of order or at another key, with the digests rewritten.
    let r = section_at(&file, ImageSection::FastSlotLookup);
    let rows = r.end - 1100 * 8;
    let refuse_lookup = |bad: &mut [u8]| {
        assert!(r.len() <= DIGEST_CHUNK);
        let old = sha(&file[r.clone()]);
        let new = sha(&bad[r.clone()]);
        let launch = &mut bad[section_at(&file, ImageSection::FastLaunch)];
        let at = launch.windows(Digest32::LEN).position(|w| w == old.0).unwrap();
        launch[at..at + Digest32::LEN].copy_from_slice(&new.0);
        reseal(bad);
        let err = check_image(bad, None, &mut SliceSource(bad), &sha, &NeverCancel).unwrap_err();
        assert!(matches!(err, WireError::Invalid { field: "slot lookup keys" | "slot lookup row" }), "{err:?}");
    };
    let mut swapped = file.clone();
    let (a, b) = (rows + 8 * 10, rows + 8 * 500);
    let tmp: Vec<u8> = swapped[a..a + 8].to_vec();
    swapped.copy_within(b..b + 8, a);
    swapped[b..b + 8].copy_from_slice(&tmp);
    refuse_lookup(&mut swapped);
    let mut fingerprint = file.clone();
    fingerprint[rows + 8 * 700] ^= 1;
    refuse_lookup(&mut fingerprint);
    // Padding must be zero.
    let mut padded = file.clone();
    let gap = ImageHead::parse(&file, file.len() as u64).unwrap().gaps().next().unwrap();
    padded[gap.start as usize] = 1;
    reseal(&mut padded);
    assert!(refused(&padded, None));
}

#[test]
fn inconsistent_tables_are_refused() {
    let base = fixture(1100, 40);
    let refuse = |edit: &dyn Fn(&mut Fixture), why: &str| {
        let mut f = base.clone();
        edit(&mut f);
        assert!(f.check().is_err(), "{why}");
    };
    let physical = 1u32;
    let alias = 3usize;
    assert_eq!(class_of(alias as u32), SlotClass::Alias(1));
    refuse(&|f| f.slots[alias].meta.alias_target = 1100, "alias target out of range");
    refuse(&|f| f.slots[alias].meta.alias_target = alias as u32, "alias of itself");
    refuse(&|f| f.slots[alias].meta.alias_target = 5, "alias of an unselected slot");
    refuse(&|f| f.slots[alias].meta.alias_target = 4, "alias of another family");
    refuse(&|f| f.slots[alias].meta.code_len = 1, "alias with code");
    refuse(&|f| f.slots[5].meta.raw_off = 1, "unselected slot with a place");
    refuse(&|f| f.slots[5].digest.object_id = d(1), "unselected slot with an object");
    refuse(&|f| f.slots[physical as usize].meta.pack_idx = 2, "pack index out of range");
    refuse(&|f| f.slots[physical as usize].meta.proof_off = f.proofs.len() as u64, "proof out of range");
    refuse(&|f| f.slots[physical as usize].meta.name_len += f.names.len() as u32, "name out of range");
    refuse(&|f| f.slots[physical as usize].meta.verdict |= 40 << 24, "code alignment");
    refuse(&|f| f.slots[physical as usize].meta.verdict &= !(1 << 16), "unverified winner");
    refuse(&|f| f.slots[physical as usize].digest.cert_digest = d(9), "certificate digest");
    refuse(&|f| f.slots[physical as usize].digest.sym = Digest32::ZERO, "zero symbol");
    refuse(&|f| f.profile_gens.insert(1, ProfileGen { slot_id: 5, generation: 1 }), "profile of an unselected slot");
    refuse(&|f| { f.profile_gens.remove(1); }, "PGO winner without its generation");
    refuse(&|f| f.roots[1] = 1100, "root out of range");
    refuse(&|f| f.roots[1] = 5, "unselected root");
    refuse(&|f| f.ctors.push(1100), "constructor out of range");
    refuse(&|f| f.stamps.push(f.stamps[0]), "duplicate stamps");
    refuse(&|f| f.stamps.truncate(1), "stamp index out of range");
    refuse(&|f| { f.pack_heads.pop(); }, "one pack head per pack");
    refuse(&|f| f.pack_heads[0] = Digest32::ZERO, "zero pack head");
    refuse(&|f| f.startup[0].code_len += 1, "startup row other than its slot");
    refuse(&|f| f.startup[1].exec_off += 1, "misaligned startup code");
    refuse(&|f| f.startup[2].slot_id = 5, "startup row of an unselected slot");
    refuse(&|f| f.startup.push(f.startup[0]), "duplicate startup row");
    refuse(&|f| f.launch.exec_len -= 1, "startup code past the executable extent");
    refuse(&|f| f.launch.mapped_o1 -= 1, "wrong tier summary");
    refuse(&|f| f.launch.startup_slot_count = f.startup.len() as u32, "scattered startup slots");
    refuse(&|f| f.stamps[1].0 = TargetArch::X86_64, "mixed architecture");
    refuse(&|f| f.plan.truncate(39), "truncated boot import");
    refuse(&|f| f.plan[..32].fill(0), "zero import key");
    refuse(&|f| f.plan[40] = 0, "wrong O3 flag");
    refuse(&|f| f.plan[40 + 1] = LoweringMode::Plain as u8, "wrong mode");
    refuse(&|f| f.plan[40 + 3] = 0x80, "invalid boot flag");
    refuse(&|f| f.plan[40 + 1100 + 4..40 + 1100 + 8].fill(0xff), "bad startup hint");
    refuse(&|f| *f.plan.last_mut().unwrap() = 0xff, "bad vtable maker");
    refuse(&|f| f.data[3].slab = 2, "unknown data slab");
    refuse(&|f| f.data[6].offset += 1, "misaligned data offset");
    refuse(&|f| f.data[4].size = u64::MAX, "data out of range");
    refuse(&|f| f.data[5].align = 0, "data alignment");
    refuse(&|f| f.data[1].data_id = f.data[0].data_id, "duplicate data key");
    refuse(&|f| f.data.swap(0, 1), "data map order");
    refuse(&|f| f.data[0].init_digest = Digest32::ZERO, "initializer identity");
    refuse(&|f| f.data[0].provenance = 5, "invalid provenance");
    refuse(&|f| f.ro[0] = 1, "nonzero RO relocation placeholder");
    refuse(&|f| f.rw_init[15] = 1, "nonzero RW relocation placeholder");
    refuse(&|f| f.relocs[1].dst_off = 7, "overlapping relocations");
    refuse(&|f| f.relocs[1].dst_off = f.launch.ro_len as u32 - 7, "relocation past RO");
    refuse(&|f| f.relocs[2].dst_off = f.rw_init.len() as u32, "relocation in BSS");
    refuse(&|f| f.relocs[3].dst_slab = 2, "bad relocation slab");
    refuse(&|f| f.relocs[0].target_idx = f.launch.ro_len as u32, "RO out of range");
    refuse(&|f| f.relocs[0].target_kind = FastDataReloc::RW, "private data in shared slab");
    refuse(&|f| f.relocs[2].target_idx = f.launch.rw_len as u32, "RW out of range");
    refuse(&|f| f.relocs[1].target_idx = f.slots.len() as u32, "slot out of range");
    refuse(&|f| f.relocs[3].target_idx = 1, "import out of range");
    refuse(&|f| f.relocs[3].target_kind = 4, "unknown relocation kind");
    refuse(&|f| f.launch.ro_len += 1, "read-only extent");
    refuse(&|f| f.descriptors[0].1 = FastTarget { tag: FastTag::Slot, flags: 0, aux: 0, a: 1, b: 0 }, "a direct slot descriptor");
    refuse(&|f| { let i = f.descriptors.iter().position(|r| r.1.tag == FastTag::Slot).unwrap(); f.descriptors[i].1.a = 1100; },
        "descriptor slot out of range");
    refuse(&|f| { let i = f.descriptors.iter().position(|r| r.1.tag.is_external()).unwrap(); f.descriptors[i].1.b = f.desc_pool.len() as u64; },
        "descriptor payload out of range");
    refuse(&|f| { let sym = f.slots[7].digest.sym; f.descriptors.push((sym, f.descriptors[0].1)); f.descriptors.sort_unstable_by_key(|r| r.0); },
        "a descriptor of a slot's symbol");
}

#[test]
fn scratch_grows_with_slots_by_bits_not_by_page_bytes() {
    let small = fixture(1100, 40);
    let large = fixture(3100, 40);
    let (a, b) = (small.check().unwrap(), large.check().unwrap());
    let page = large.encode().len();
    assert!(b.peak_scratch < page / 2, "{} of a {page}-byte page", b.peak_scratch);
    // The extra slots cost a trait byte, bit sets, sparse alias and profile rows, and block hashes.
    let extra = 2000;
    assert!(b.peak_scratch - a.peak_scratch < extra / 4 + extra / 7 * 40 + 4096, "{} -> {}", a.peak_scratch, b.peak_scratch);
}

#[test]
fn verification_reports_progress_and_stops_when_cancelled() {
    use core::cell::Cell;
    struct Count<'a>(&'a Cell<u32>, u32);
    impl crate::Cancel for Count<'_> {
        fn cancelled(&self) -> bool { self.0.get() >= self.1 }
        fn progress(&self) { self.0.set(self.0.get() + 1); }
    }
    let f = fixture(2100, 600);
    let file = f.encode();
    let ticks = Cell::new(0);
    check_image(&file, None, &mut SliceSource(&file), &sha, &Count(&ticks, u32::MAX)).unwrap();
    let all = ticks.get();
    // a tick per meta and data block, per digest-checked block and lookup piece at least
    assert!(all > 3 + 2 + 3, "{all}");
    let ticks = Cell::new(0);
    assert!(check_image(&file, None, &mut SliceSource(&file), &sha, &Count(&ticks, all / 2)).is_err());
    assert_eq!(ticks.get(), all / 2);
}
