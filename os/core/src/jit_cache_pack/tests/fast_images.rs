//! Schema-3 image pages through whole MKPJCP02 imports: streamed into the store, read back and
//! checked against the archive's packs, and refused with nothing selected changing when a table
//! disagrees with them or with the catalog.
use super::*;
use crate::jit_manifest::pool_fixture::{verdict, MemLease};
use crate::pool_wire::fast::{FastStartupFn, FastTag, FastTarget};
use crate::pool_wire::image::{encode_image, ColdDigest, ColdMeta, FastDataImage, FastDataMap, FastDataReloc, ImageHead, ImageInput,
    ImageReport, ImageSection, LaunchHead, Slot, HEAD_LEN as IMAGE_HEAD};
use crate::pool_wire::record::{BodyFeatureStamp, DiagTail, FnRecord, Table, TargetArch};
use crate::pool_wire::recipe::AppSeal;
use images::fast::ImageIngest;

const TARGET: PoolTarget = PoolTarget::Aarch64LinuxLlsc;
/// The generation of the exported catalog.
const CATALOG: u64 = 9;
/// Two FastColdMeta blocks and three FastColdDigests chunks.
const SLOTS: u32 = 1100;
const DATA: u32 = 6;
/// Room for the packs and the page, staged next to what they replace.
const IMAGE_BLOCKS: u64 = 1024;
/// `nop; ret`
const CODE: [u8; 8] = [0x1f, 0x20, 0x03, 0xd5, 0xc0, 0x03, 0x5f, 0xd6];

fn tagged(tag: u8, i: u32) -> Digest32 {
    let mut d = Digest32([tag; 32]);
    d.0[28..].copy_from_slice(&i.to_le_bytes());
    d
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Body,
    Alias(u32),
    Unselected,
}

/// Every seventh slot from the fourth forwards to the slot two before it, every seventh from the
/// sixth is compile-only, and the rest have a body in a pack.
fn kind(i: u32) -> Kind {
    match i % 7 {
        3 if i >= 2 => Kind::Alias(i - 2),
        5 => Kind::Unselected,
        _ => Kind::Body,
    }
}

fn body(i: u32) -> StampedFnRecord<'static> {
    let mut record = StampedFnRecord { body: FnRecord {
        object_id: tagged(0x61, i), fn_code_key: tagged(0x11, i), cert_digest: tagged(0x63, i), verdict: verdict(TierRank::O3Baseline),
        target_arch: TargetArch::Aarch64, abi_flags: 0, code_align: 16, frame_size: 0, entry_off: 0, text_len: CODE.len() as u64, code: &CODE,
        syms: Table::new(&[]), relocs: Table::new(&[]), unwind: &[], part: None, diag: DiagTail::EMPTY,
    }, stamp: BodyFeatureStamp { ir_feature_mask: 1, feature_epoch: tagged(0x66, 0), core_abi: 2 } };
    record.body.object_id = record.digest(&wire_sha).unwrap();
    record
}

/// Everything one test image holds, kept so a test can change one table.
#[derive(Clone)]
struct Fixture {
    packs: Vec<(FileId16, Vec<u8>)>,
    seal: AppSeal,
    launch: LaunchHead,
    roots: Vec<u32>,
    stamps: Vec<(TargetArch, BodyFeatureStamp)>,
    pack_rows: Vec<PackEntry>,
    pack_heads: Vec<Digest32>,
    startup: Vec<FastStartupFn>,
    slots: Vec<Slot>,
    data: Vec<FastDataMap>,
    relocs: Vec<FastDataReloc>,
    imports: Vec<u8>,
    proofs: Vec<u8>,
    names: Vec<u8>,
}

fn fixture() -> Fixture { fixture_with_slots(SLOTS) }

fn fixture_with_slots(total: u32) -> Fixture {
    // Two packs of functions. Data lives entirely in the page.
    const FRAME: u64 = 64 << 10;
    let mut places = vec![None; total as usize];
    let mut packs = Vec::new();
    for (p, slots) in [0..total / 2, total / 2..total].into_iter().enumerate() {
        let id = FileId16([0x71 + p as u8; 16]);
        let mut builder = crate::pool_wire::frame::PackBuilder::new(FRAME).unwrap();
        for i in slots.filter(|&i| kind(i) == Kind::Body) {
            let entry = builder.push_stamped(&body(i)).unwrap();
            places[i as usize] = Some((p as u32, entry));
        }
        packs.push((id, builder.finish(&wire_sha).unwrap()));
    }
    let pack_rows: Vec<PackEntry> = packs.iter().map(|(id, b)| PackEntry { pack_id: *id, file_len: b.len() as u64, sha256: sha(b), pack_flags: 0 }).collect();
    let pack_heads = packs.iter().map(|(_, b)| {
        let mut check = PackCheck::new(b.len() as u64).unwrap();
        check.feed(b).unwrap();
        check.finish().unwrap().head_sha
    }).collect();
    let family = |i: u32| tagged(0x11, match kind(i) { Kind::Alias(target) => target, _ => i });
    let (mut slots, mut names) = (Vec::new(), Vec::new());
    for i in 0..total {
        let name_off = names.len() as u64;
        names.extend_from_slice(format!("app::module::f{i}").as_bytes());
        let mut slot = Slot {
            digest: ColdDigest { sym: tagged(0x10, i), family: family(i), ..Default::default() },
            meta: ColdMeta { name_off, name_len: (names.len() as u64 - name_off) as u32, alias_target: ColdMeta::NO_ALIAS, ..Default::default() },
        };
        match kind(i) {
            Kind::Body => {
                let (pack_idx, loc) = places[i as usize].unwrap();
                slot.digest.object_id = loc.id;
                slot.digest.cert_digest = tagged(0x63, i);
                slot.meta = ColdMeta { pack_idx, frame_id: (loc.stream_off / FRAME) as u32, raw_off: (loc.stream_off % FRAME) as u32, raw_len: loc.len,
                    verdict: ColdMeta::pack_verdict(&verdict(TierRank::O3Baseline), 16).unwrap(), proof_off: u64::from(i) * 4, proof_len: 4,
                    code_len: CODE.len() as u32, ..slot.meta };
            }
            Kind::Alias(target) => slot.meta.alias_target = target,
            Kind::Unselected => {}
        }
        slots.push(slot);
    }
    let (mut next, mut exec_len) = (0u64, 0u64);
    let startup = [0u32, 1].map(|i| {
        let Slot { digest, meta } = slots[i as usize];
        let row = FastStartupFn { slot_id: i, exec_off: next, code_len: meta.code_len, unwind_len: meta.unwind_len, pack_idx: meta.pack_idx,
            frame_id: meta.frame_id, raw_off: meta.raw_off, raw_len: meta.raw_len, object_id: digest.object_id, verdict_packed: meta.verdict_packed() };
        exec_len = next + u64::from(meta.code_len + meta.unwind_len);
        next = exec_len.next_multiple_of(16);
        row
    }).to_vec();
    let data = (0..DATA).map(|i| FastDataMap { data_id: tagged(0x50, i), init_digest: tagged(0x51, i), slab: i / 3,
        offset: (i % 3) * 64, size: 64, align: 8, provenance: 1 }).collect();
    let relocs = [(FastDataReloc::RO, 0), (FastDataReloc::SLOT, 1), (FastDataReloc::RW, 128), (FastDataReloc::IMPORT, 0)]
        .into_iter().enumerate().map(|(i, (target_kind, target_idx))| FastDataReloc {
            dst_slab: i as u32 / 2, dst_off: 8 * (i as u32 % 2), target_kind, target_idx,
        }).collect();
    let mut imports = tagged(0x52, 0).0.to_vec();
    imports.extend_from_slice(&4u32.to_le_bytes());
    imports.extend_from_slice(b"host");
    let seal = seal(&inputs("dso", TARGET));
    Fixture {
        packs, seal,
        launch: LaunchHead { seal, sealed_inputs: tagged(0x5e, 0), root_crate: tagged(0x5f, 0), ro_len: 192, rw_len: 192, exec_len,
            mapped_o1: 0, mapped_o3_baseline: (0..total).filter(|&i| kind(i) == Kind::Body).count() as u32,
            mapped_o3_pgo: 0, startup_slot_count: 2 },
        roots: vec![0, 1],
        stamps: vec![(TargetArch::Aarch64, body(0).stamp)],
        pack_rows, pack_heads, startup, slots, data, relocs, imports,
        proofs: (0..total * 4).map(|i| (i % 251) as u8).collect(),
        names,
    }
}

impl Fixture {
    /// The page an archive carries: written at generation 1.
    fn page(&self) -> Vec<u8> {
        self.page_at(1)
    }

    fn page_at(&self, generation: u64) -> Vec<u8> {
        let mut plan = self.imports.clone();
        // All physical slots are baseline O3, all slots use normal lowering.
        plan.extend(self.slots.iter().map(|s| if s.meta.raw_len == 0 { 0 } else { 8 }));
        plan.extend([0; 5 * 4]); // no startup hints, order, declarations, root objects or vtables
        encode_image(&ImageInput {
            generation, launch: self.launch, roots: &self.roots, ctors: &[], callbacks: &[], feature_stamps: &self.stamps, packs: &self.pack_rows,
            pack_heads: &self.pack_heads, profile_gens: &[], startup: &self.startup, slots: &self.slots,
            descriptors: &[(tagged(0x53, 0), FastTarget { tag: FastTag::Note, flags: 0, aux: 0, a: 4, b: 0 })],
            data: FastDataImage { ro: &[0; 192], rw_init: &[0; 128], rw_total_len: 192, align: 8, relocs: &self.relocs, map: &self.data },
            import_count: 1, plan: &plan, desc_pool: b"note", dict: &[0x5a; 300], proofs: &self.proofs, names: &self.names,
        }, &wire_sha).unwrap()
    }

    /// The catalog row of `page` under this fixture's seal.
    fn row(&self, page: &[u8]) -> PageEntry {
        PageEntry { key: self.seal.key, kind: PageKind::Image, seal: seal_digest(&self.seal, &wire_sha).unwrap(), written: 1,
            file: index_tuple(page, 1, &NeverCancel).unwrap().index_id, file_len: page.len() as u64,
            head_sha256: wire_sha(&page[..IMAGE_HEAD.min(page.len())]), first_ref: 0, ref_count: self.packs.len() as u64 }
    }

    /// An archive of a catalog naming `page`, the packs, then the page.
    fn archive(&self, page: &[u8]) -> Vec<u8> {
        self.archive_pages(vec![(self.row(page), page)])
    }

    fn archive_pages(&self, mut pages: Vec<(PageEntry, &[u8])>) -> Vec<u8> {
        pages.sort_by_key(|(row, _)| row.key);
        let root = catalog_root(CATALOG, pages.iter().map(|(row, _)| (*row, self.pack_rows.clone())).collect()).unwrap();
        let tuple = index_tuple(&root, CATALOG, &NeverCancel).unwrap();
        let mut table = vec![(V2Entry { kind: V2Kind::Index, id: tuple.index_id, len: root.len() as u64, sha256: tuple.root_sha256 }, root)];
        for (id, bytes) in &self.packs {
            table.push((V2Entry { kind: V2Kind::Pack, id: *id, len: bytes.len() as u64, sha256: sha(bytes) }, bytes.clone()));
        }
        for (row, page) in pages {
            table.push((V2Entry { kind: V2Kind::Page, id: row.file, len: row.file_len, sha256: sha(page) }, page.to_vec()));
        }
        raw_archive(tuple, &table)
    }
}

/// One genuine transfer, then refusals at the section, record and policy
/// checks. Every outer archive checksum and upload MAC is valid.
pub(crate) fn ota_archives() -> (Vec<u8>, Vec<(Vec<u8>, ArchiveError)>) {
    let f = fixture_with_slots(24);
    let mut page = f.page();
    let valid = f.archive(&page);
    let mut bad = Vec::new();
    let head = ImageHead::parse(&page, page.len() as u64).unwrap();
    page[head.row(ImageSection::FastProofs).offset as usize] ^= 1;
    bad.push((f.archive(&page), invalid("section sha256")));
    let mut g = f.clone();
    g.slots[4].digest.object_id = tagged(0x99, 4);
    bad.push((g.archive(&g.page()), invalid("record identity")));
    let mut g = f.clone();
    g.seal.feature_flags |= u64::from(crate::pool_wire::record::ABI_A64_LSE);
    g.launch.seal = g.seal;
    bad.push((g.archive(&g.page()), ArchiveError::AppRefused(g.seal.key)));
    let mut g = f.clone();
    g.stamps[0].0 = TargetArch::X86_64;
    bad.push((g.archive(&g.page()), ArchiveError::AppRefused(g.seal.key)));
    // Replace a body and recompute every containing digest. An incompatible
    // ISA cannot hide behind an LL/SC launch, even with a valid object id.
    for resign in [false, true] {
        let mut g = f.clone();
        let mut builder = crate::pool_wire::frame::PackBuilder::new(64 << 10).unwrap();
        for i in (0..12).filter(|&i| kind(i) == Kind::Body) {
            let mut r = body(i);
            if i == 4 {
                r.body.abi_flags = crate::pool_wire::record::ABI_A64_LSE;
                if resign { r.body.object_id = r.digest(&wire_sha).unwrap(); }
                g.slots[i as usize].digest.object_id = r.body.object_id;
            }
            builder.push_stamped(&r).unwrap();
        }
        let pack = builder.finish(&wire_sha).unwrap();
        g.pack_rows[0].file_len = pack.len() as u64;
        g.pack_rows[0].sha256 = wire_sha(&pack);
        g.pack_heads[0] = wire_sha(&pack[..PackLayout::HEAD_LEN]);
        g.packs[0].1 = pack;
        let error = if resign { ArchiveError::AppRefused(g.seal.key) } else { invalid("stamped object digest") };
        bad.push((g.archive(&g.page()), error));
    }
    let mut g = f;
    g.seal.key.app_id_digest = tagged(0xd0, 0);
    g.launch.seal = g.seal;
    bad.push((g.archive(&g.page()), ArchiveError::AppRefused(g.seal.key)));
    (valid, bad)
}

#[test]
fn schema3_preflight_visits_the_seal_and_every_physical_function_and_propagates_refusals() {
    use crate::ota::pool::{preflight, preflight_each};
    let f = fixture();
    let mut g = f.clone();
    let mut second = inputs("dso", TARGET);
    second.profile = "debug";
    g.seal = seal(&second);
    g.launch.seal = g.seal;
    let (a, b) = (f.page(), g.page());
    let archive = f.archive_pages(vec![(f.row(&a), &a), (g.row(&b), &b)]);
    let mut buf = [0; 3011];
    let mut seals = Vec::new();
    let mut functions = Vec::new();
    let blocks = preflight_each(&archive[..], &mut buf, |index| {
        for app in app_rows(index) { seals.push(index.recipe(&app?)?.seal); }
        for i in 0..index.count(Section::Functions) {
            let body = index.function(i)?;
            let id = u32::from_le_bytes(body.fn_code_key.0[28..].try_into().unwrap());
            let Slot { digest, meta } = f.slots[id as usize];
            assert_eq!((body.fn_code_key, body.cert_digest, body.object_id), (digest.family, digest.cert_digest, digest.object_id));
            assert_eq!(body.locator, FrameLocator { pack_id: f.pack_rows[meta.pack_idx as usize].pack_id,
                frame_id: meta.frame_id.into(), raw_offset: meta.raw_off.into(), raw_len: meta.raw_len });
            assert_eq!(body.verdict, meta.tier(0).unwrap());
            functions.push(id);
        }
        Ok(())
    }).unwrap();
    assert_eq!(blocks, preflight(&archive[..], &mut buf).unwrap());
    assert_eq!(seals.len(), 2);
    assert!(seals.contains(&f.seal) && seals.contains(&g.seal));
    functions.sort_unstable();
    assert_eq!(functions, (0..SLOTS).filter(|&i| kind(i) == Kind::Body).flat_map(|i| [i, i]).collect::<Vec<_>>());
    for section in [Section::Apps, Section::Functions] {
        let err = ArchiveError::Conflict("package policy");
        assert_eq!(preflight_each(&archive[..], &mut buf, |index| {
            if index.count(section) != 0 { Err(err) } else { Ok(()) }
        }), Err(err));
    }
}

#[test]
fn schema3_pages_must_agree_on_shared_initializers() {
    let f = fixture();
    let mut g = f.clone();
    let mut other = inputs("dso", TARGET);
    other.profile = "debug";
    g.seal = seal(&other);
    g.launch.seal = g.seal;
    g.data[1].init_digest = tagged(0x98, 1);
    let (a, b) = (f.page(), g.page());
    let archive = f.archive_pages(vec![(f.row(&a), &a), (g.row(&b), &b)]);
    let (mut disk, mut ws) = (Vec::new(), Vec::new());
    let mut store = image_store(&mut disk, &mut ws);
    let before = read_receiver(&mut store).unwrap();
    assert_eq!(import_image(&mut store, &archive, &NeverCancel), Err(ArchiveError::Conflict("data initializer")));
    assert_untouched(&mut store, "data initializer", &before, &f, &a);
    assert_untouched(&mut store, "data initializer", &before, &g, &b);
}

/// A sender's pinned paged generation: its catalog of `f`'s app and packs, and `page`.
struct Sender {
    selector: SelectorV2,
    files: Vec<(PoolFile, Vec<u8>)>,
}

impl Sender {
    fn new(f: &Fixture, page: Vec<u8>) -> Self {
        let row = PageEntry { written: ImageHead::parse(&page, page.len() as u64).unwrap().generation, ..f.row(&page) };
        let root = catalog_root(CATALOG, vec![(row, f.pack_rows.clone())]).unwrap();
        let tuple = index_tuple(&root, CATALOG, &NeverCancel).unwrap();
        let index = |id| PoolFile { kind: PoolFileKind::Index, id };
        let mut files = vec![(index(tuple.index_id), root), (index(row.file), page)];
        files.extend(f.packs.iter().map(|(id, bytes)| (pack_file(*id), bytes.clone())));
        Self { selector: SelectorV2::new(tuple, None).unwrap(), files }
    }

    fn export(&self) -> Result<Vec<u8>, ArchiveError> {
        let lease = self.pin_generation().unwrap().unwrap();
        export_v2(self, &lease, self.selector.current, &[], V2_MIN_CHUNK, Vec::new(), &NeverCancel)
    }

    fn file(&self, file: PoolFile) -> Result<&[u8], PoolError> {
        self.files.iter().find(|(f, _)| *f == file).map(|(_, bytes)| bytes.as_slice()).ok_or(PoolError::NotFound)
    }
}

impl PoolReader for Sender {
    type Lease = MemLease;

    fn pin_generation(&self) -> Result<Option<MemLease>, PoolError> {
        Ok(Some(MemLease(self.selector)))
    }

    fn file_len(&self, _: &MemLease, file: PoolFile) -> Result<u64, PoolError> {
        Ok(self.file(file)?.len() as u64)
    }

    fn read_at(&self, _: &MemLease, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
        let at = usize::try_from(offset).map_err(|_| PoolError::Io)?;
        out.copy_from_slice(self.file(file)?.get(at..).and_then(|b| b.get(..out.len())).ok_or(PoolError::Io)?);
        Ok(())
    }
}

fn image_store<'a>(disk: &'a mut Vec<u8>, ws: &'a mut Vec<u8>) -> Store<'a, &'a mut [u8]> {
    disk.resize(IMAGE_BLOCKS as usize * STORE_BLOCK_SIZE, 0);
    ws.resize(workspace_len(IMAGE_BLOCKS), 0);
    Store::format(disk.as_mut_slice(), ws.as_mut_slice()).unwrap()
}

/// Imports `archive`, returning what it did and the report of each schema-3 page.
fn import_image<D: BlockDevice>(store: &mut Store<'_, D>, archive: &[u8], cancel: &dyn Cancel)
    -> Result<(ImportOutcome, Vec<ImageReport>), ArchiveError> {
    let mut reports = Vec::new();
    let out = import_with(store, V2Reader::open(archive)?, TARGET, ImportMode::Merge, &mut [0; 2 * STORE_BLOCK_SIZE], cancel, |imported| {
        if let Imported::Image(report, _) = imported { reports.push(*report); }
        Ok(())
    })?;
    Ok((out, reports))
}

/// A refused import: no open transaction, the same receiver, and no pack or page staged.
fn assert_untouched<D: BlockDevice>(store: &mut Store<'_, D>, what: &str, before: &Receiver, f: &Fixture, page: &[u8]) {
    assert!(!store.in_transaction(), "{what}");
    assert_eq!(&read_receiver(store).unwrap(), before, "{what}: the selected generation never changes");
    for (id, _) in &f.packs { assert_eq!(stored(store, pack_file(*id)), None, "{what}: no pack staged"); }
    assert_eq!(stored(store, PoolFile { kind: PoolFileKind::Index, id: f.row(page).file }), None, "{what}: no page staged");
}

/// Counts polls and progress reports, and cancels at poll `stop`.
struct Ticks {
    polls: core::cell::Cell<usize>,
    progress: core::cell::Cell<usize>,
    stop: usize,
}

impl Ticks {
    fn new(stop: usize) -> Self {
        Self { polls: core::cell::Cell::new(0), progress: core::cell::Cell::new(0), stop }
    }
}

impl Cancel for Ticks {
    fn cancelled(&self) -> bool {
        self.polls.set(self.polls.get() + 1);
        self.polls.get() >= self.stop
    }

    fn progress(&self) {
        self.progress.set(self.progress.get() + 1);
    }
}

#[test]
fn schema3_pages_stream_into_the_store_and_check_against_their_packs() {
    let f = fixture();
    let page = f.page();
    let archive = f.archive(&page);
    let (mut disk, mut ws) = (Vec::new(), Vec::new());
    let mut store = image_store(&mut disk, &mut ws);
    let ticks = Ticks::new(usize::MAX);
    let (out, reports) = import_image(&mut store, &archive, &ticks).unwrap();
    let ImportOutcome::Committed { selector, qualifications } = out else { panic!("{out:?}") };
    assert!(qualifications.is_empty());
    let [report] = reports[..] else { panic!("{reports:?}") };
    let aliases = (0..SLOTS).filter(|&i| matches!(kind(i), Kind::Alias(_))).count() as u32;
    let unselected = (0..SLOTS).filter(|&i| kind(i) == Kind::Unselected).count() as u32;
    assert_eq!((report.total_syms, report.physical, report.aliases, report.unselected), (SLOTS, SLOTS - aliases - unselected, aliases, unselected));
    assert_eq!((report.data_items, report.startup_fns, report.launch), (u64::from(DATA), 2, f.launch));
    // Pass 2 holds a meta block and a digest chunk at a time, not the page.
    assert!(report.peak_scratch < 1 << 20, "{} bytes for a {}-byte page", report.peak_scratch, page.len());
    // The watchdog hears of every bounce of every entry, and of every block read back.
    let bounces: usize = f.packs.iter().map(|(_, b)| b.len()).chain([page.len()]).map(|n| n.div_ceil(2 * STORE_BLOCK_SIZE)).sum();
    assert!(ticks.progress.get() > bounces + SLOTS.div_ceil(1024) as usize, "{} progress reports", ticks.progress.get());

    let row = f.row(&page);
    assert_eq!(stored(&mut store, PoolFile { kind: PoolFileKind::Index, id: row.file }), Some(page.clone()));
    for (id, bytes) in &f.packs { assert_eq!(stored(&mut store, pack_file(*id)).as_ref(), Some(bytes)); }
    let receiver = read_receiver(&mut store).unwrap();
    assert_eq!(receiver.selector, Some(selector));
    let catalog = Catalog::decode(&receiver.root, selector.current, &wire_sha).unwrap();
    let held = catalog.pages_of(f.seal.key, PageKind::Image).unwrap().next().unwrap().unwrap();
    assert_eq!((held.file, held.file_len, held.head_sha256, held.seal), (row.file, row.file_len, row.head_sha256, row.seal));

    // A retry reads every page past and checks the held copy again.
    let (out, reports) = import_image(&mut store, &archive, &NeverCancel).unwrap();
    assert_eq!((out, reports), (ImportOutcome::AlreadySelected { selector }, vec![report]));
    assert_eq!(read_receiver(&mut store).unwrap(), receiver, "a retry writes nothing");

    // The open-reader entry point must run the caller's policy for an image too.
    let (mut disk, mut ws) = (Vec::new(), Vec::new());
    let mut store = image_store(&mut disk, &mut ws);
    let before = read_receiver(&mut store).unwrap();
    let out = import_open(&mut store, V2Reader::open(&archive[..]).unwrap(), TARGET, ImportMode::Merge, &mut [0; STORE_BLOCK_SIZE], &NeverCancel,
        |image| match image {
            Imported::Image(report, _) => {
                assert_eq!(report.launch, f.launch);
                Err(invalid("schema-3 image page"))
            }
            Imported::Tables(_) => Ok(()),
        });
    assert_eq!(out, Err(invalid("schema-3 image page")));
    assert_untouched(&mut store, "tables-only policy", &before, &f, &page);

    // Cancelling at any poll refuses the import with nothing staged.
    let polls = ticks.polls.get();
    for stop in [1, polls / 4, polls / 2, polls * 3 / 4, polls] {
        let cancel = Ticks::new(stop);
        assert_eq!(import_image(&mut store, &archive, &cancel).unwrap_err(), ArchiveError::Cancelled, "cancelled at poll {stop} of {polls}");
        assert_untouched(&mut store, "cancelled", &before, &f, &page);
    }
}

#[test]
fn schema3_admission_checks_target_before_calling_policy_or_committing() {
    use crate::pool_wire::record::ABI_A64_LSE;
    let f = fixture();
    let (mut disk, mut ws) = (Vec::new(), Vec::new());
    let mut store = image_store(&mut disk, &mut ws);
    let before = read_receiver(&mut store).unwrap();
    let mut buf = [0; STORE_BLOCK_SIZE];
    for (flags, arch) in [(u64::from(ABI_A64_LSE), TargetArch::Aarch64), (1u64 << 32, TargetArch::Aarch64),
        (u64::from(crate::pool_wire::record::ABI_A64_DOTPROD), TargetArch::Aarch64), (0, TargetArch::X86_64)] {
        let mut g = f.clone();
        g.seal.feature_flags = flags;
        g.launch.seal = g.seal;
        g.stamps[0].0 = arch;
        let page = g.page();
        let archive = g.archive(&page);
        let result = import_with(&mut store, V2Reader::open(&archive[..]).unwrap(), TARGET, ImportMode::Merge, &mut buf,
            &NeverCancel, |_| panic!("policy saw an incompatible image"));
        assert_eq!(result, Err(ArchiveError::AppRefused(g.seal.key)));
        assert_untouched(&mut store, "incompatible image", &before, &g, &page);
    }

    // Admission also runs on retries, even when the exact image is already held.
    let page = f.page();
    let archive = f.archive(&page);
    let (out, _) = import_image(&mut store, &archive, &NeverCancel).unwrap();
    assert!(matches!(out, ImportOutcome::Committed { .. }));
    let selected = read_receiver(&mut store).unwrap();
    let result = import_with(&mut store, V2Reader::open(&archive[..]).unwrap(), TARGET, ImportMode::Merge, &mut buf,
        &NeverCancel, |image| {
            let Imported::Image(report, _) = image else { panic!("expected a verified image") };
            assert_eq!(report.launch, f.launch);
            Err(ArchiveError::AppRefused(report.launch.seal.key))
        });
    assert_eq!(result, Err(ArchiveError::AppRefused(f.seal.key)));
    assert_eq!(read_receiver(&mut store).unwrap(), selected);
}

#[test]
fn schema3_verifier_keeps_scratch_below_16_mib_for_176k_slots() {
    use crate::pool_wire::image::{verify_image, SliceSource};
    const TOTAL: u32 = 176_528;
    const STARTUP: u32 = 16_672;
    let mut f = fixture();
    // Reuse a physical record to scale the slot tables independently of the archive's packs.
    let first = f.slots[0];
    f.slots = (0..TOTAL).map(|id| {
        let mut slot = first;
        slot.digest.sym = tagged(0x10, id);
        slot.meta.dict_ord = id;
        slot
    }).collect();
    f.startup = (0..STARTUP).map(|id| FastStartupFn { slot_id: id, exec_off: u64::from(id) * 16, ..f.startup[0] }).collect();
    f.launch.mapped_o3_baseline = TOTAL;
    f.launch.startup_slot_count = STARTUP;
    f.launch.exec_len = u64::from(STARTUP) * 16;
    let page = f.page();
    let row = f.row(&page);
    drop(f);
    let mut ingest = ImageIngest::new(&row);
    for chunk in page.chunks(64 << 10) { ingest.feed(chunk).unwrap(); }
    let head = ingest.finish().unwrap();
    let report = verify_image(&head, &mut SliceSource(&page), &wire_sha, &NeverCancel).unwrap();
    assert_eq!((report.physical, report.startup_fns), (TOTAL, u64::from(STARTUP)));
    assert!(page.len() > 16 << 20 && report.peak_scratch < 16 << 20, "{} scratch for {} bytes", report.peak_scratch, page.len());
}

#[test]
fn schema3_ingest_checks_each_section_and_the_padding_as_they_stream_past() {
    assert!(core::mem::size_of::<ImageIngest<'_>>() <= STORE_BLOCK_SIZE, "the first pass holds the head and one digest");
    let f = fixture();
    let page = f.page();
    let row = f.row(&page);
    let ingest = |file: &[u8], chunk: usize| -> Result<ImageHead, ArchiveError> {
        let mut ingest = ImageIngest::new(&row);
        for part in file.chunks(chunk) { ingest.feed(part)?; }
        ingest.finish()
    };
    let head = ImageHead::parse(&page, page.len() as u64).unwrap();
    for chunk in [1, 7, IMAGE_HEAD + 1, STORE_BLOCK_SIZE + 3, page.len()] {
        assert_eq!(ingest(&page, chunk), Ok(head), "chunks of {chunk}");
    }
    assert_eq!(ingest(&page[..page.len() - 1], 4096), Err(invalid("page length")));
    // A changed byte fails its section's digest, however it arrives.
    for (section, r) in head.rows() {
        if r.stored_len == 0 { continue; }
        let mut bad = page.clone();
        bad[(r.offset + r.stored_len / 2) as usize] ^= 1;
        for chunk in [5, page.len()] {
            assert_eq!(ingest(&bad, chunk), Err(invalid("section sha256")), "{section:?}");
        }
    }
    let gap = head.gaps().next().expect("aligned sections leave padding");
    let mut bad = page.clone();
    bad[(gap.start + gap.end) as usize / 2] = 1;
    assert_eq!(ingest(&bad, 4096), Err(invalid("image padding")));
    let mut bad = page.clone();
    bad[FileHeader::LEN + 1] ^= 1;
    assert!(ingest(&bad, 64).is_err(), "the head is checked against the catalog row");
    assert!(ImageIngest::new(&row).finish().is_err());
}

#[test]
fn schema3_second_pass_rejects_resealed_block_digest_changes() {
    use crate::pool_wire::image::{verify_image, ImageLaunch, SliceSource};
    let f = fixture();
    let page = f.page();
    let head = ImageHead::parse(&page, page.len() as u64).unwrap();
    let span = |s| {
        let r = head.range(s);
        r.start as usize..r.end as usize
    };
    let bytes = &page[span(ImageSection::FastLaunch)];
    let launch = ImageLaunch::decode(bytes).unwrap();
    let mut checked = 0;
    for section in ImageSection::ORDER {
        let Some(hashes) = launch.hashes(section) else { continue };
        let last = hashes.get(hashes.len() - 1).unwrap();
        let mut positions = bytes.windows(Digest32::LEN).enumerate().filter(|(_, digest)| *digest == last.0);
        let pos = positions.next().unwrap().0;
        assert!(positions.next().is_none(), "{section:?}");
        let mut bad = page.clone();
        bad[span(ImageSection::FastLaunch)][pos] ^= 1;
        let sections = ImageSection::ORDER.map(|s| &bad[span(s)]);
        let mut new_head = Vec::new();
        ImageHead::layout(1, sections, &wire_sha).unwrap().encode(&mut VecWriter(&mut new_head)).unwrap();
        bad[..IMAGE_HEAD].copy_from_slice(&new_head);
        let row = f.row(&bad);
        let mut ingest = ImageIngest::new(&row);
        ingest.feed(&bad).unwrap();
        let head = ingest.finish().unwrap();
        assert!(verify_image(&head, &mut SliceSource(&bad), &wire_sha, &NeverCancel).is_err(), "{section:?}");
        checked += 1;
    }
    assert_eq!(checked, 10);
}

#[test]
fn schema3_imports_refuse_pages_their_packs_or_catalog_disagree_with() {
    let f = fixture();
    let (mut disk, mut ws) = (Vec::new(), Vec::new());
    let mut store = image_store(&mut disk, &mut ws);
    let before = read_receiver(&mut store).unwrap();
    let mut refuse = |what: &str, f: &Fixture, page: &[u8]| -> ArchiveError {
        let err = import_image(&mut store, &f.archive(page), &NeverCancel).unwrap_err();
        assert_untouched(&mut store, what, &before, f, page);
        err
    };
    let edit = |change: &dyn Fn(&mut Fixture)| {
        let mut g = f.clone();
        change(&mut g);
        g
    };
    let record = |field| ArchiveError::Wire(WireError::Invalid { field });

    // The first pass: a section that is not what its head row says.
    let mut page = f.page();
    let head = ImageHead::parse(&page, page.len() as u64).unwrap();
    let meta = head.row(ImageSection::FastColdMeta);
    page[(meta.offset + 20) as usize] ^= 1;
    assert_eq!(refuse("section digest", &f, &page), invalid("section sha256"), "section digest");

    // The second pass: slots the packs disagree with.
    let g = edit(&|g| g.slots[4].digest.object_id = tagged(0x99, 4));
    assert_eq!(refuse("object id", &g, &g.page()), record("record identity"), "object id");
    let g = edit(&|g| g.slots[4].meta.raw_off += 1);
    assert_eq!(refuse("pack locator", &g, &g.page()), record("record locator"), "pack locator");
    let g = edit(&|g| g.pack_heads[1] = tagged(0x97, 1));
    assert_eq!(refuse("fast pack header", &g, &g.page()), ArchiveError::Digest("fast pack header"), "fast pack header");
    // The catalog names the real packs, the image another digest for the first.
    let g = edit(&|g| g.pack_rows[0].sha256 = tagged(0x96, 0));
    assert_eq!(refuse("catalog pack", &f, &g.page()), invalid("catalog pack"), "catalog pack");

    // Tables out of their own range.
    let g = edit(&|g| g.slots[3].meta.alias_target = SLOTS);
    assert_eq!(refuse("alias target", &g, &g.page()), record("boot alias"), "alias target");
    let g = edit(&|g| g.roots = vec![0, SLOTS]);
    let err = refuse("root", &g, &g.page());
    assert!(matches!(err, ArchiveError::Wire(_)), "root out of range: {err:?}");
    // Rebuild all hashes, including the archive and catalog. Only a semantic check can reject these.
    for (what, change) in [
        ("destination", (|g: &mut Fixture| g.relocs[1].dst_off = 192) as fn(&mut Fixture)),
        ("RO target", |g| g.relocs[0].target_idx = 192),
        ("slot target", |g| g.relocs[1].target_idx = SLOTS),
        ("RW target", |g| g.relocs[2].target_idx = 192),
        ("import target", |g| g.relocs[3].target_idx = 1),
        ("map order", |g| g.data.swap(1, 2)),
        ("map extent", |g| g.data[2].size += 1),
        ("boot import", |g| g.imports[32..36].fill(0xff)),
        ("tier summary", |g| g.launch.mapped_o3_baseline -= 1),
    ] {
        let g = edit(&change);
        assert!(matches!(refuse(what, &g, &g.page()), ArchiveError::Wire(_)), "{what}");
    }

    // A seal other than the one the catalog row names.
    let mut g = f.clone();
    g.launch.seal.feature_flags ^= 1;
    let page = g.page();
    assert_eq!(refuse("app seal", &f, &page), invalid("catalog image"), "app seal");
}

#[test]
fn schema3_pages_export_as_they_import() {
    let f = fixture();
    let archive = Sender::new(&f, f.page_at(5)).export().unwrap();
    assert_eq!(archive, f.archive(&f.page()), "the page travels written at generation 1, every other byte as it was");
    let (mut disk, mut ws) = (Vec::new(), Vec::new());
    let mut store = image_store(&mut disk, &mut ws);
    let (out, reports) = import_image(&mut store, &archive, &NeverCancel).unwrap();
    assert!(matches!(out, ImportOutcome::Committed { .. }) && reports.len() == 1, "{out:?}");

    // A sender page whose tables its packs or catalog disagree with stays home.
    let mut g = f.clone();
    g.slots[4].digest.object_id = tagged(0x99, 4);
    assert_eq!(Sender::new(&g, g.page_at(5)).export(), Err(ArchiveError::Wire(WireError::Invalid { field: "record identity" })));
    let mut g = f.clone();
    g.pack_heads[0] = tagged(0x97, 0);
    assert_eq!(Sender::new(&g, g.page_at(5)).export(), Err(ArchiveError::Digest("fast pack header")));
    let mut g = f.clone();
    g.launch.seal.feature_flags ^= 1;
    assert_eq!(Sender::new(&f, g.page_at(5)).export(), Err(invalid("catalog image")), "a seal the catalog row does not name");
}
