use super::*;
use crate::frame::PackBuilder;
use crate::image::{encode_image, ColdMeta, FastBootPlan, FastDataImage, ImageInput, LaunchHead, HEAD_LEN};
use crate::page::{encode_catalog, seal_digest};
use crate::recipe::AppSeal;
use crate::record::tests::{a64_record, d, verdict, A64_RELOCS};
use crate::record::{DiagTail, Table, TargetArch};
use crate::{TierRank, TierVerdict};
use alloc::vec;

#[test]
fn a_name_gives_its_crate_template_family_and_category() {
    let once = "core::ops::FnOnce::call_once<makepad_dso::trigger_path::<Settings>::read::{closure#0}, ()> - once shim(makepad_dso::trigger_path::::read::{closure#0}, track_caller=false)";
    let item = "core::ops::FnOnce::call_once<fn item makepad_dso::capture::::is_on_scope, (&Capture,)> - shim(fn item makepad_dso::capture::::is_on_scope)";
    let vtable = "core::ops::FnOnce::call_once<std::sync::once::<OnceLock>::initialize::{closure#0}, (&OnceState,)> - vtable shim";
    let debug = "makepad_platform::confine::<Access as ::__relax_crate_core::fmt::Debug>::fmt";
    // (name, crate, template, category)
    let cases = [
        (once, "makepad_dso", "core::ops::FnOnce::call_once - once shim", Category::Closure),
        (item, "makepad_dso", "core::ops::FnOnce::call_once - shim", Category::Closure),
        (vtable, "std", "core::ops::FnOnce::call_once - vtable shim", Category::Closure),
        ("makepad_dso::app_run::{closure#7}", "makepad_dso", "makepad_dso::app_run::{closure#7}", Category::Closure),
        ("glue0<RefMut<Cx>>", "(drop glue)", "glue0", Category::Drop),
        ("glue4<(String, String)>", "(glue)", "glue4", Category::Derive),
        // `->` inside the arguments closes nothing.
        ("glue17<fn(Control) -> TrySendError<Control>>", "(glue)", "glue17", Category::Closure),
        ("drop_plan<niche>#cd60e5765db8c369", "(drop glue)", "drop_plan", Category::Drop),
        ("core::result::unwrap_failed", "core", "core::result::unwrap_failed", Category::Panic),
        (debug, "makepad_platform", debug, Category::Fmt),
        // Rules on identifiers match whole identifiers only.
        ("makepad_dso::Rangefinder::min_db", "makepad_dso", "makepad_dso::Rangefinder::min_db", Category::App),
        ("makepad_dso::trace::<Trace>::min", "makepad_dso", "makepad_dso::trace::<Trace>::min", Category::Scalar),
        // Unwinding is an exception path in std, a word in an app.
        ("core::panicking::unwind_cleanup", "core", "core::panicking::unwind_cleanup", Category::Panic),
        ("makepad_dso::unwind_table::parse", "makepad_dso", "makepad_dso::unwind_table::parse", Category::App),
        ("core::sync::atomic::fence", "core", "core::sync::atomic::fence", Category::OtherStd),
        ("core::vec::Vec::reserve", "core", "core::vec::Vec::reserve", Category::Container),
        ("makepad_draw::text::Font::<Glyph>::new", "makepad_draw", "makepad_draw::text::Font::<Glyph>::new", Category::App),
        ("makepad_draw::text::shape<Glyph, Vec<u8>>", "makepad_draw", "makepad_draw::text::shape", Category::App),
    ];
    for (name, krate, t, c) in cases {
        assert_eq!((crate_of(name), template(name).as_str(), category(name)), (krate, t, c), "{name}");
    }
    let tagged = tags("core::result::unwrap_failed");
    assert!(has_tag(tagged, Category::Panic) && has_tag(tagged, Category::OptionResult) && !has_tag(tagged, Category::Fmt));
    assert_eq!(tags("glue0<Vec<String>>"), 1 << Category::Drop as u16, "glue is classified by its kind alone");
    assert_eq!(family("a::{closure#12}::{async#3}"), "a::{closure}::{async}");
    assert_eq!(family("a::b"), "a::b");
}

#[test]
fn body_sizes_fall_in_inclusive_buckets() {
    assert_eq!([0, 16, 17, 32, 33, 64, 65, 2048, 2049, u32::MAX].map(bucket), [0, 0, 1, 1, 2, 2, 3, 6, 7, 7]);
    assert_eq!(BUCKETS.len(), 8);
}

#[test]
fn shape_fingerprints_ignore_callees_but_keep_self_references_apart() {
    let mut w = Vec::new();
    let mut prints = |r: &FnRecord<'_>| payload_fingerprints(r, &mut w).unwrap();
    let (exact, shape) = prints(&a64_record());
    assert_eq!(prints(&a64_record()), (exact, shape));
    // Another callee: another exact body of the same shape.
    let other = [SELF_SYM, d(0x11), d(0x33)];
    let (e, s) = prints(&FnRecord { syms: Table::new(&other), ..a64_record() });
    assert!(e != exact && s == shape);
    // The same callees under swapped locals: renumbered by first use, so the same shape.
    let swapped_syms = [SELF_SYM, d(0x22), d(0x11)];
    let mut swapped = A64_RELOCS;
    for r in &mut swapped {
        r.local = match r.local { 1 => 2, 2 => 1, l => l };
    }
    assert_eq!(prints(&FnRecord { syms: Table::new(&swapped_syms), relocs: Table::new(&swapped), ..a64_record() }).1, shape);
    // Calling itself is not calling another function.
    let mut recursive = A64_RELOCS;
    recursive[3].local = 0;
    assert_ne!(prints(&FnRecord { relocs: Table::new(&recursive), ..a64_record() }).1, shape);
    // Other code, other frame: other bodies.
    assert_ne!(prints(&FnRecord { frame_size: 64, ..a64_record() }).1, shape);
    let mut code = crate::record::tests::A64_CODE;
    code[20] ^= 1;
    let (e, s) = prints(&FnRecord { code: &code, ..a64_record() });
    assert!(e != exact && s != shape);
}

#[test]
fn stored_bytes_are_prorated_over_the_frames_a_record_spans() {
    // (stream offset, decoded bytes, stored bytes)
    let spans = [(0, 100, 50), (100, 100, 10), (200, 50, 50)];
    assert_eq!(stored_share(&spans, 0, 100), 50);
    assert_eq!(stored_share(&spans, 50, 100), 25 + 5);
    assert_eq!(stored_share(&spans, 150, 75), 5 + 25);
    assert_eq!(stored_share(&spans, 0, 250), 110);
    assert_eq!(stored_share(&spans, 250, 0), 0);
}

fn seal() -> AppSeal {
    AppSeal { key: AppKey { app_id_digest: d(1), target_triple_digest: d(2), profile_digest: d(3) }, source_seal: d(4), std_digest: d(5),
        abi: d(6), codegen_id: d(7), host_provided_abi: d(8), feature_flags: 9, profile_flags: 10, build_env_digest: d(11) }
}

/// One cold pack's file and where its records went.
fn pack(records: &[StampedFnRecord<'_>], frame: u64) -> (Vec<u8>, Vec<RecordEntry>) {
    let mut b = PackBuilder::new(frame).unwrap();
    let entries = records.iter().map(|r| b.push_stamped(r).unwrap()).collect();
    (b.finish(&SoftSha).unwrap(), entries)
}

/// An `MKPJCP02` archive of `files` (kind, id, bytes) in 4 KiB chunks.
fn archive(tuple: &GenTuple, files: &[(u16, FileId16, &[u8])]) -> Vec<u8> {
    let chunk = 4096;
    let mut out = Vec::new();
    out.put(&ARCHIVE_MAGIC).unwrap();
    out.put_u32(ARCHIVE_VERSION).unwrap();
    out.put_u32(0).unwrap();
    out.put_u64(files.len() as u64).unwrap();
    out.put_u64(files.iter().map(|f| f.2.len() as u64).sum()).unwrap();
    out.put_u64(chunk as u64).unwrap();
    out.put_u64(tuple.generation).unwrap();
    out.put(&tuple.index_id.0).unwrap();
    out.put_u64(tuple.root_len).unwrap();
    out.put(&tuple.root_sha256.0).unwrap();
    out.put_u32(0).unwrap();
    out.put_u32(crc32_ieee(&out)).unwrap();
    let table = out.len();
    for &(kind, id, bytes) in files {
        out.put_u16(kind).unwrap();
        out.put_u16(0).unwrap();
        out.put_u32(0).unwrap();
        out.put(&id.0).unwrap();
        out.put_u64(bytes.len() as u64).unwrap();
        out.put(&SoftSha.sha256(bytes).0).unwrap();
    }
    out.put_u32(crc32_ieee(&out[table..])).unwrap();
    for (_, _, bytes) in files {
        for c in bytes.chunks(chunk) {
            out.put_u32(c.len() as u32).unwrap();
            out.put_u32(crc32_ieee(c)).unwrap();
            out.put(c).unwrap();
        }
    }
    out.put(&ARCHIVE_END).unwrap();
    let sum = SoftSha.sha256(&out);
    out.put(&sum.0).unwrap();
    out
}

/// A pool of one app: two cold packs and an image page of six slots (an O1 body, the app's
/// `main` at O3, a startup winner calling another callee, an unselected slot, an alias and a
/// function sharing the record of `main`),
/// with its root, in an archive with a release qualification.
struct Fixture {
    tuple: GenTuple,
    root: Vec<u8>,
    packs: [(FileId16, Vec<u8>); 2],
    page: (FileId16, Vec<u8>),
    ids: [Digest32; 3],
    lens: [u64; 3],
}

const MAIN: &str = "app_crate::main";

impl Fixture {
    fn new() -> Self {
        let stamp = BodyFeatureStamp { ir_feature_mask: 1, feature_epoch: d(5), core_abi: 7 };
        let deps = [0u8; 4];
        let main_diag = [DiagEntry { kind: DiagKind::FnName, bytes: MAIN.as_bytes() }, DiagEntry { kind: DiagKind::ReloadDeps, bytes: &deps }];
        let panic_diag = [DiagEntry { kind: DiagKind::Name, bytes: b"core::result::unwrap_failed" }];
        let helper_diag = [DiagEntry { kind: DiagKind::FnName, bytes: b"app_crate::helper" }];
        let other = [SELF_SYM, d(0x11), d(0x33)];
        let o1 = TierVerdict { rank: TierRank::O1, ..verdict() };
        let mut records = [
            StampedFnRecord { body: FnRecord { diag: DiagTail::new(&main_diag), ..a64_record() }, stamp },
            StampedFnRecord { body: FnRecord { syms: Table::new(&other), diag: DiagTail::new(&panic_diag), ..a64_record() }, stamp },
            // `main`'s payload under another name and tier.
            StampedFnRecord { body: FnRecord { verdict: o1, fn_code_key: d(0xf3), diag: DiagTail::new(&helper_diag), ..a64_record() }, stamp },
        ];
        for r in &mut records {
            r.body.object_id = r.digest(&SoftSha).unwrap();
        }
        // Small frames, so records span several; the second pack holds another copy of `main`.
        let (a, placed) = pack(&records, 64);
        let (b, _) = pack(&records[..1], 4096);
        let pack_ids = [FileId16([0xa1; 16]), FileId16([0xa2; 16])];
        let rows: Vec<PackEntry> = [&a, &b].iter().zip(pack_ids)
            .map(|(f, pack_id)| PackEntry { pack_id, file_len: f.len() as u64, sha256: SoftSha.sha256(f), pack_flags: 0 }).collect();

        // Slots 0..3 place records 2, 0, 1; slot 3 is unselected, slot 4 an alias of
        // slot 1 and slot 5 shares record 0.
        let mut slots = Vec::new();
        for (i, record) in [Some(2), Some(0), Some(1), None, None, Some(0)].into_iter().enumerate() {
            let mut digest = ColdDigest { sym: d(0x60 + i as u8), family: d(0x70 + i as u8), ..ColdDigest::default() };
            let mut meta = ColdMeta { alias_target: ColdMeta::NO_ALIAS, dict_ord: i as u32, ..ColdMeta::default() };
            if let Some(r) = record {
                let (rec, at) = (&records[r].body, placed[r]);
                digest.object_id = rec.object_id;
                digest.cert_digest = d(0xc0);
                meta = ColdMeta { raw_off: at.stream_off as u32, raw_len: at.len, verdict: ColdMeta::pack_verdict(&rec.verdict, 16).unwrap(),
                    code_len: rec.code.len() as u32, unwind_len: rec.unwind.len() as u32, reloc_count: rec.relocs.len() as u32, proof_len: 8,
                    name_len: 1, ..meta };
            }
            if i == 5 {
                digest.object_id = d(0x99);
                (meta.shared_len, meta.raw_len) = (meta.raw_len as u32, 0);
            }
            if i == 4 {
                meta.alias_target = 1;
                digest.family = d(0x71);
            }
            slots.push(crate::image::Slot { digest, meta });
        }
        let m = slots[2].meta;
        let startup = [FastStartupFn { slot_id: 2, exec_off: 0, code_len: m.code_len, unwind_len: m.unwind_len, pack_idx: 0, frame_id: m.frame_id,
            raw_off: m.raw_off, raw_len: m.raw_len, object_id: slots[2].digest.object_id, verdict_packed: m.verdict_packed() }];
        // Imports (none), slot traits, then empty startup, order, declaration, static and vtable lists.
        let mut plan = vec![0, FastBootPlan::O3, FastBootPlan::O3, 0, 0, FastBootPlan::O3];
        for _ in 0..5 {
            plan.put_u32(0).unwrap();
        }
        let launch = LaunchHead { seal: seal(), sealed_inputs: d(0x5e), root_crate: d(12), ro_len: 0, rw_len: 0,
            exec_len: u64::from(m.code_len + m.unwind_len), mapped_o1: 1, mapped_o3_baseline: 2, mapped_o3_pgo: 0, startup_slot_count: 0 };
        let input = ImageInput { generation: 7, launch, roots: &[0, 1], ctors: &[], callbacks: &[], feature_stamps: &[(TargetArch::Aarch64, stamp)],
            packs: &rows, pack_heads: &[d(0xb1), d(0xb2)], profile_gens: &[], cert_scopes: &[], startup: &startup, slots: &slots, descriptors: &[], desc_pool: &[],
            data: FastDataImage { align: 8, ..FastDataImage::default() }, import_count: 0, plan: &plan, dict: &[], proofs: &[7; 64], names: b"names" };
        let page = encode_image(&input, &SoftSha).unwrap();

        let page_id = FileId16([9; 16]);
        let entry = PageEntry { key: seal().key, kind: PageKind::Image, seal: seal_digest(&seal(), &SoftSha).unwrap(), written: 7, file: page_id,
            file_len: page.len() as u64, head_sha256: SoftSha.sha256(&page[..HEAD_LEN]), first_ref: 0, ref_count: 2 };
        let mut pack_rows = Vec::new();
        for r in &rows {
            r.encode(&mut pack_rows).unwrap();
        }
        let mut page_rows = Vec::new();
        entry.encode(&mut page_rows).unwrap();
        let mut root = Vec::new();
        encode_catalog(7, &pack_rows, &page_rows, &[0, 0, 0, 0, 1, 0, 0, 0], &mut root).unwrap();
        let tuple = GenTuple { generation: 7, index_id: FileId16([3; 16]), root_len: root.len() as u64, root_sha256: SoftSha.sha256(&root) };
        let ids = [0, 1, 2].map(|r| records[r].body.object_id);
        let lens = [0, 1, 2].map(|r| placed[r].len);
        Fixture { tuple, root, packs: [(pack_ids[0], a), (pack_ids[1], b)], page: (page_id, page), ids, lens }
    }

    /// The archive in the order a writer stores it, or as `order` picks its files.
    fn archive(&self, order: &[usize]) -> Vec<u8> {
        let files: [(u16, FileId16, &[u8]); 5] = [(1, self.tuple.index_id, &self.root), (2, self.packs[0].0, &self.packs[0].1),
            (2, self.packs[1].0, &self.packs[1].1), (3, FileId16([4; 16]), b"qualified"), (4, self.page.0, &self.page.1)];
        let picked: Vec<_> = order.iter().map(|&i| files[i]).collect();
        archive(&self.tuple, &picked)
    }
}

fn census(bytes: &[u8]) -> Result<Pool, WireError> {
    let mut census = Census::new();
    read_archive(&mut &bytes[..], &mut census)?;
    census.finish()
}

#[test]
fn an_archive_census_counts_every_body_once_and_joins_it_to_its_slots() {
    let f = Fixture::new();
    let bytes = f.archive(&[0, 1, 2, 3, 4]);
    let mut c = Census::new();
    let entries = read_archive(&mut &bytes[..], &mut c).unwrap();
    assert_eq!(entries.iter().map(|e| (e.kind, e.id)).collect::<Vec<_>>(), [(EntryKind::Root, f.tuple.index_id), (EntryKind::Pack, f.packs[0].0),
        (EntryKind::Pack, f.packs[1].0), (EntryKind::Meta, FileId16([4; 16])), (EntryKind::Page, f.page.0)]);
    let pool = c.finish().unwrap();
    assert_eq!((pool.root_len, pool.meta, pool.packs.len(), pool.fns.len(), pool.apps.len()), (f.root.len() as u64, 9, 2, 3, 1));

    // Bodies by record id (the pool's order): sizes, names, copies and tiers.
    let mut by_id: Vec<(Digest32, usize)> = f.ids.iter().copied().zip(0..).collect();
    by_id.sort();
    let fns: Vec<&FnSum> = (0..3).map(|r| &pool.fns[by_id.iter().position(|&(_, i)| i == r).unwrap()]).collect();
    assert_eq!(fns.iter().map(|f| pool.name(f)).collect::<Vec<_>>(), [MAIN, "core::result::unwrap_failed", "app_crate::helper"]);
    assert_eq!(fns.iter().map(|f| (f.rank, f.copies)).collect::<Vec<_>>(), [(3, 2), (3, 1), (1, 1)]);
    for (r, sum) in fns.iter().enumerate() {
        assert_eq!((sum.code, sum.unwind, sum.syms, sum.relocs, u64::from(sum.record)), (32, 12, 3, 5, f.lens[r]));
        assert_eq!(sum.fixed(), FnSum::FIXED, "record {r}: every byte but the fixed part is accounted for");
    }
    let head = DiagEntry::HEAD_LEN as u32;
    assert_eq!((fns[0].diag[DiagKind::FnName as usize - 1], fns[0].diag[DiagKind::ReloadDeps as usize - 1]), (head + MAIN.len() as u32, head + 4));
    assert_eq!(fns[1].diag[DiagKind::Name as usize - 1], head + 27);
    // One payload under two names; another callee keeps the shape.
    assert!(fns[0].exact == fns[2].exact && fns[0].exact != fns[1].exact);
    assert!(fns[0].shape == fns[1].shape && fns[1].shape == fns[2].shape);

    // Each record's frames are shared out among the records in them.
    let a = pool.packs[&f.packs[0].0];
    let b = pool.packs[&f.packs[1].0];
    assert_eq!((a.records, a.fn_bytes, a.startup, b.records), (3, f.lens.iter().sum::<u64>(), false, 1));
    let stored: u64 = pool.fns.iter().map(|f| f.stored).sum();
    // Rounding loses under a byte where a record meets a frame.
    assert!(stored <= a.stored + b.stored && stored + a.raw / 64 + 6 >= a.stored + b.stored, "{stored} of {}", a.stored + b.stored);

    // The app: labelled by its `main`'s crate, its physical slots in order.
    let app = &pool.apps[0];
    assert_eq!(app.app.label, "app_crate");
    assert_eq!((app.app.total_syms, app.app.aliases, app.app.shared, app.app.unselected, app.app.sealed), (6, 1, 1, 1, false));
    assert_eq!(app.app.packs, [f.packs[0].0, f.packs[1].0]);
    let picked: Vec<(&str, bool, u128)> = app.selected.iter().map(|s| (pool.name(&pool.fns[s.fn_index as usize]), s.startup, s.sym)).collect();
    assert_eq!(picked, [("app_crate::helper", false, short(&d(0x60))), (MAIN, false, short(&d(0x61))),
        ("core::result::unwrap_failed", true, short(&d(0x62))), (MAIN, false, short(&d(0x65)))]);
    assert_eq!((app.app.startup_code, app.app.startup_unwind, app.app.startup_raw), (32, 8, f.lens[1]));
    assert!(app.app.sections.iter().any(|&(s, n)| s == ImageSection::FastColdDigests && n == 6 * ColdDigest::LEN as u64));

    let md = render(&pool, &Detail::default());
    for part in ["## Apps", "## Rust idioms and exception paths", "## Templates: `app_crate`", "| 1 | `app_crate::main` | 2 | 1 | 0.0 | 100.0% | 1 | 0.0 |",
        "## Identical bodies (ICF ceiling)",
        "## What a cold function record holds", "## Pack and page bytes", "`app_crate::main`", "`core::result::unwrap_failed`"] {
        assert!(md.contains(part), "{part}");
    }
    assert!(!render(&pool, &Detail { apps: vec!["other".into()], top: 5 }).contains("## Templates"));
}

#[test]
fn an_archive_census_refuses_damage_and_missing_files() {
    let f = Fixture::new();
    let bytes = f.archive(&[0, 1, 2, 3, 4]);
    let mut flipped = bytes.clone();
    let at = flipped.len() - 100;
    flipped[at] ^= 1;
    assert!(matches!(census(&flipped), Err(WireError::BadChecksum { .. })));
    assert!(matches!(census(&bytes[..bytes.len() - 1]), Err(WireError::Truncated { .. })));
    let mut magic = bytes.clone();
    magic[0] = b'X';
    assert!(matches!(census(&magic), Err(WireError::BadMagic { .. })));
    // A page needs its packs read first; a census needs every file its root names.
    assert!(census(&f.archive(&[0, 4, 1, 2])).is_err());
    assert!(census(&f.archive(&[0, 1, 2])).is_err());
    assert!(census(&f.archive(&[1, 0, 2, 4])).is_err());
    assert!(census(&f.archive(&[0, 1, 2, 4])).is_ok());
}

#[test]
fn twins_across_apps_name_what_keeps_their_records_apart() {
    let body = |cert, diag| FnSum { code: 8, record: 300, stored: 100, copies: 1, exact: 7, shape: 7,
        keys: RecordKeys { code_key: 1, cert, tier: 2, diag }, ..FnSum::default() };
    // `f`'s payload in both apps under another certificate and tail; `g` one record both select.
    let fns = vec![body(1, 1), body(2, 2), FnSum { exact: 9, shape: 9, ..body(3, 3) }];
    let app = |label: &str, picks: [(u32, u128); 2]| AppPool { app: App { label: label.into(), ..App::default() },
        selected: picks.iter().map(|&(fn_index, sym)| Selected { fn_index, sym, family: sym, cert: sym, startup: false }).collect() };
    let pool = Pool { root_len: 0, meta: 0, packs: BTreeMap::new(), names: vec!["a::f".into()], fns,
        apps: vec![app("a", [(0, 10), (2, 11)]), app("b", [(1, 10), (2, 11)])] };
    let md = render(&pool, &Detail::default());
    for row in ["| one shared record | 1 | 50.0% | 0.00 |", "| certificate + diagnostics | 1 | 50.0% | 0.00 |"] {
        assert!(md.contains(row), "{row}");
    }
}
