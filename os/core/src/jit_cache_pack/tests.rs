use super::*;
use crate::jit_manifest::{pool_fixture::{inputs, seal}, PoolSealInputs};
use crate::pool_wire::record::ABI_A64_LSE;
use crate::pool_wire::NeverCancel;
use crate::store::workspace_len;
use alloc::collections::BTreeMap;
use core::cell::Cell;

const B: usize = STORE_BLOCK_SIZE;
const LLSC: PoolTarget = PoolTarget::Aarch64LinuxLlsc;

fn archive(revision: u8) -> Vec<u8> { fixture::archive(LLSC.arch(), &[seal(&inputs("dso", LLSC)), seal(&inputs("wm", LLSC))], revision) }

/// Every key and value of a store.
fn files<D: BlockDevice>(store: &mut Store<'_, D>) -> BTreeMap<String, Vec<u8>> {
    let mut keys = Vec::new();
    store.for_each_kv(b"/", |rec| if rec.flags & KV_FLAG_TOMBSTONE == 0 { keys.push((String::from_utf8(rec.key().to_vec()).unwrap(), rec.byte_len)); }).unwrap();
    keys.into_iter().map(|(key, len)| {
        let mut value = vec![0; len as usize];
        store.get_kv(key.as_bytes(), &mut value).unwrap();
        (key, value)
    }).collect()
}

fn add<D: BlockDevice>(store: &mut Store<'_, D>, bytes: &[u8]) -> Result<InstallOutcome, ArchiveError> {
    install(store, bytes, Install::new(LLSC), &mut [0; 2 * B], &NeverCancel)
}

fn committed(outcome: Result<InstallOutcome, ArchiveError>) -> SelectorV2 {
    let Ok(InstallOutcome::Committed { selector, .. }) = outcome else { panic!("{outcome:?}") };
    selector
}

macro_rules! store {
    ($store:ident, $blocks:expr) => {
        let mut disk = vec![0; $blocks * B];
        let mut work = vec![0; workspace_len($blocks)];
        #[allow(unused_mut)]
        let mut $store = Store::format(&mut disk[..], &mut work).unwrap();
    };
}

#[test]
fn installs_keep_the_replaced_archive_and_drop_older_ones() {
    store!(store, 256);
    store.put_kv(b"/cache/code/selector.bin", b"the device's own").unwrap();
    assert_eq!(installed(&mut store), Ok(None));
    let revisions = [archive(1), archive(2), archive(3)];
    let one = committed(add(&mut store, &revisions[0]));
    let two = committed(add(&mut store, &revisions[1]));
    let three = committed(add(&mut store, &revisions[2]));
    assert_eq!((two.previous, three.previous), (Some(one.current), Some(two.current)));
    assert_eq!(installed(&mut store), Ok(Some(three)));
    let held = files(&mut store);
    assert_eq!(held.keys().filter(|k| k.starts_with(RELEASE_DIR)).count(), 3, "two archives and the selector");
    assert!(held.keys().all(|k| is_warm_key(k)));
    assert_eq!((&held[&archive_key(&three.current)], &held[&archive_key(&two.current)]), (&revisions[2], &revisions[1]));
    assert_eq!(held["/cache/code/selector.bin"], b"the device's own");

    // The same archive again writes nothing.
    assert!(matches!(add(&mut store, &revisions[2]), Ok(InstallOutcome::AlreadySelected { selector, .. }) if selector == three));
    assert_eq!(files(&mut store), held);
    // The previous one again is a new file: the old one may be mapped.
    let back = committed(add(&mut store, &revisions[1]));
    assert_eq!((back.current.root_sha256, back.previous), (two.current.root_sha256, Some(three.current)));
    assert_ne!(archive_key(&back.current), archive_key(&two.current));
    let (info, bytes) = export_archive(&mut store, LLSC, &mut [0; B], &NeverCancel).unwrap().unwrap();
    assert_eq!((info.root(), info.apps.len(), &bytes), (back.current.root_sha256, 2, &revisions[1]));
}

#[test]
fn an_install_drops_the_slabs_no_launch_can_take() {
    use crate::pool_wire::slab::SlabKind;
    store!(store, 256);
    let apps = ["dso", "wm"].map(|app| seal(&inputs(app, LLSC)));
    // As `put-cache` sends them: the slabs, their launch record, then the archive.
    let mut put = |revision: u8, app: usize, slabs: Option<[u8; 2]>| {
        let archive = fixture::archive(LLSC.arch(), &[apps[app]], revision);
        let info = inspect_archive(&archive[..], LLSC, None, &mut [0; B], &NeverCancel).unwrap();
        let made = slabs.map(|keys| [fixture::slab(SlabKind::Base, keys[0], 0), fixture::slab(SlabKind::App, keys[1], keys[0]),
            fixture::slab_launch(&info.apps[0], info.root(), keys)]);
        for (key, bytes) in made.iter().flatten() { store.put_kv(key.as_bytes(), bytes).unwrap(); }
        committed(add(&mut store, &archive));
        let held: BTreeMap<_, _> = files(&mut store).into_iter().filter(|(key, _)| key.starts_with(SLABS_DIR)).collect();
        (made.into_iter().flatten().collect::<BTreeMap<_, _>>(), held)
    };
    let (one, held) = put(1, 0, Some([1, 2]));
    assert_eq!(held, one);
    let (two, held) = put(2, 0, Some([1, 3]));
    assert_eq!(held, two, "the app's new record names another slab");
    let (three, held) = put(3, 1, Some([4, 5]));
    assert_eq!(held, two.into_iter().chain(three.clone()).collect(), "the archive kept for a rollback keeps its slabs");
    assert_eq!(put(4, 1, None).1, three);
    assert!(put(5, 1, None).1.is_empty(), "no archive has slabs");
}

#[test]
fn an_image_of_either_side_of_an_update_finds_its_own_archive() {
    store!(store, 256);
    // Each image holds another resident, and its archive the seal that resident computes.
    let seals = [1, 2, 3].map(|image| seal(&PoolSealInputs { binary: [image; 32], ..inputs("wm", LLSC) }));
    let first = committed(add(&mut store, &fixture::archive(LLSC.arch(), &seals[..1], 1)));
    let selector = committed(add(&mut store, &fixture::archive(LLSC.arch(), &seals[1..2], 2)));
    let mut launch = |seal: &AppSeal| open_installed(&selector, |tuple| {
        let info = inspect_stored(&mut store, tuple, LLSC, &mut [0; 2 * B], &NeverCancel).unwrap();
        crate::jit_manifest::check_stored_seal(info.app(&seal.key.app_id_digest).map(|app| &app.seal), seal).map(|()| tuple.generation)
    });
    assert_eq!(launch(&seals[1]), Ok((2, selector.current, None)));
    let (generation, tuple, refusal) = launch(&seals[0]).unwrap();
    assert_eq!((generation, tuple), (1, first.current), "after a rollback");
    assert!(refusal.is_some());
    let foreign = launch(&seals[2]).unwrap_err();
    assert_eq!(Some(foreign), refusal, "the current archive's refusal");
}

#[test]
fn no_altered_or_cut_archive_changes_the_store() {
    store!(store, 256);
    let (good, next) = (archive(1), archive(2));
    committed(add(&mut store, &good));
    let before = files(&mut store);
    let root = inspect_archive(&next[..], LLSC, None, &mut [0; B], &NeverCancel).unwrap().root();
    let mut bad = next.clone();
    // Every byte of the header and of the block hashes, and bytes all over the sections.
    let hashes = next.len() - next.len().div_ceil(32 << 10) * 32;
    for at in (0..HEAD_LEN).chain((HEAD_LEN..hashes).step_by(97)).chain(hashes..next.len()) {
        bad[at] ^= 1 << (at % 8);
        assert!(inspect_archive(&bad[..], LLSC, Some(root), &mut [0; B], &NeverCancel).is_err(), "byte {at}");
        if at % 5 == 0 { assert!(add(&mut store, &bad).is_err(), "byte {at}"); }
        bad[at] = next[at];
    }
    assert!(!store.in_transaction());
    for len in [0, 1, HEAD_LEN - 1, HEAD_LEN, HEAD_LEN + 1, B, next.len() / 2, hashes, next.len() - 1] {
        assert_eq!(add(&mut store, &next[..len]), Err(ArchiveError::Truncated), "{len} bytes");
    }
    assert_eq!(add(&mut store, &[&next[..], &[0]].concat()), Err(ArchiveError::Trailing));
    assert_eq!(files(&mut store), before);

    // An intact archive that is not the signed one, and the signed one.
    let signed = |bytes| Install { trusted: Some(root), len: Some(bytes), ..Install::new(LLSC) };
    assert_eq!(install(&mut store, &good[..], signed(good.len() as u64), &mut [0; B], &NeverCancel), Err(ArchiveError::Wire(WireError::CorruptBlock)));
    assert_eq!(install(&mut store, &next[..], signed(1), &mut [0; B], &NeverCancel), Err(ArchiveError::Digest("announced length")));
    assert_eq!(files(&mut store), before);
    committed(install(&mut store, &next[..], signed(next.len() as u64), &mut [0; B], &NeverCancel));
}

#[test]
fn a_receiver_takes_only_code_it_can_run() {
    let check = |target: PoolTarget, seals: &[AppSeal]| {
        inspect_archive(&fixture::archive(target.arch(), seals, 1)[..], LLSC, None, &mut [0; B], &NeverCancel).map(|i| i.apps.len())
    };
    let wm = seal(&inputs("wm", LLSC));
    assert_eq!(check(LLSC, &[wm]), Ok(1));
    assert_eq!(check(PoolTarget::X86_64Linux, &[seal(&inputs("wm", PoolTarget::X86_64Linux))]), Err(ArchiveError::WrongTarget));
    let lse = seal(&inputs("wm", PoolTarget::Aarch64LinuxLse));
    assert_eq!(check(LLSC, &[lse]), Err(ArchiveError::AppRefused(lse.key)));
    // An LSE body under an LL/SC seal faults on an ARMv8.0 board.
    assert_eq!(check(LLSC, &[AppSeal { feature_flags: ABI_A64_LSE.into(), ..wm }]), Err(ArchiveError::WrongTarget));
    assert!(check(LLSC, &[]).is_err());
}

/// Cancels at the `left`th poll.
struct Countdown(Cell<u32>);

impl Cancel for Countdown {
    fn cancelled(&self) -> bool {
        self.0.set(self.0.get().saturating_sub(1));
        self.0.get() == 0
    }
}

#[test]
fn a_cancelled_or_oversized_install_leaves_no_trace() {
    store!(store, 64);
    committed(add(&mut store, &archive(1)));
    let (before, free) = (files(&mut store), store.free_blocks());
    let next = archive(2);
    let mut polls = 1;
    loop {
        match install(&mut store, &next[..], Install::new(LLSC), &mut [0; B], &Countdown(Cell::new(polls))) {
            Err(e) => assert_eq!(e, ArchiveError::Cancelled),
            Ok(_) => break,
        }
        assert_eq!((files(&mut store), store.free_blocks()), (before.clone(), free));
        polls += 1;
    }
    assert!(polls > 3);
    let (before, free) = (files(&mut store), store.free_blocks());
    let big = fixture::archive_with(LLSC.arch(), &[seal(&inputs("wm", LLSC))], 1, 300, true);
    assert_eq!(add(&mut store, &big), Err(ArchiveError::Store(HalError::NoSpace)));
    assert_eq!((files(&mut store), store.free_blocks()), (before, free));
}

#[test]
fn codedb_bundles_hold_whole_generations_only() {
    let (a, b) = ("ab".repeat(32), "cd".repeat(32));
    let file = |key: String| (key, b"x".to_vec());
    let (root, meta) = (format!("{CODEDB_DIR}{a}/root"), format!("{CODEDB_DIR}{a}/{b}.meta"));
    let bytes = CodeDb::encode(&[file(root.clone()), file(meta.clone())]).unwrap();
    let db = CodeDb::open(bytes.clone()).unwrap();
    assert_eq!(db.files().iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), [&meta, &root], "the root comes last");
    assert_eq!((db.len(), db.value_bytes(), db.get(&root)), (2, 2, Some(&b"x"[..])));
    for keys in [vec![meta.clone()], vec![root.clone(), format!("{CODEDB_DIR}{b}/{a}.meta")], vec![format!("{CODEDB_DIR}{a}/x")],
        vec![POOL_SELECTOR_KEY.into()], vec![]] {
        assert!(CodeDb::encode(&keys.iter().cloned().map(file).collect::<Vec<_>>()).is_err(), "{keys:?}");
    }
    assert!(CodeDb::open([&bytes[..], &[0]].concat()).is_err());
    for at in 0..bytes.len() {
        assert!(CodeDb::open(bytes[..at].to_vec()).is_err());
        let mut bad = bytes.clone();
        bad[at] ^= 0x20;
        let _ = CodeDb::open(bad).map(|db| db.files().len());
    }
}

#[test]
fn slab_bundles_hold_the_slabs_of_one_archive() {
    use crate::pool_wire::slab::SlabKind;
    use super::fixture::{slab, slab_launch as launch};
    let archived = |revision| inspect_archive(&archive(revision)[..], LLSC, None, &mut [0; 2 * B], &NeverCancel).unwrap();
    let info = archived(1);
    let of = |image| [launch(&info.apps[0], image, [1, 2]), slab(SlabKind::App, 2, 1), slab(SlabKind::App, 3, 1), slab(SlabKind::Base, 1, 0), launch(&info.apps[1], image, [1, 3])];
    let all = of(info.root());
    let bytes = SlabsBundle::encode(&all).unwrap();
    let slabs = SlabsBundle::open(bytes.clone()).unwrap();
    let held: BTreeMap<_, _> = all.iter().cloned().collect();
    assert_eq!((slabs.len(), slabs.files().into_iter().map(|(k, v)| (k, v.to_vec())).collect::<BTreeMap<_, _>>()), (5, held));
    assert!(slabs.files().iter().all(|(key, _)| is_slab_file(key) && is_warm_key(key) && check_key(key).is_ok()));
    assert!(slabs.files()[..3].iter().all(|(key, _)| key.ends_with(".slab")), "the records come last");
    assert_eq!(slabs.check_archive(&info), Ok(()));
    assert!(slabs.check_archive(&archived(2)).unwrap_err().contains("another archive"));
    // Records of an archive that has the root but another build of an app.
    let other = ArchiveInfo { apps: info.apps.iter().map(|a| ArchiveApp { seal: AppSeal { codegen_id: Digest32([9; 32]), ..a.seal }, ..*a }).collect(), ..info.clone() };
    assert!(slabs.check_archive(&other).unwrap_err().contains("another build"));
    assert!(slabs.check_archive(&ArchiveInfo { apps: vec![info.apps[0]], ..info.clone() }).unwrap_err().contains("lacks"));

    // An install replaces the slabs of the store and leaves its other caches.
    const BLOCKS: usize = 256;
    let (mut disk, mut work) = (vec![0; BLOCKS * B], vec![0; workspace_len(BLOCKS as u64)]);
    let mut store = Store::format(disk.as_mut_slice(), &mut work).unwrap();
    let (old, kept) = (slab(SlabKind::App, 9, 1).0, format!("{CODEDB_DIR}{}/root", "ab".repeat(32)));
    for key in [&old, &kept] { store.put_kv(key.as_bytes(), b"x").unwrap(); }
    slabs.install(&mut store).unwrap();
    let mut value = vec![0; 1 << 16];
    for (key, bytes) in &all {
        let n = store.get_kv(key.as_bytes(), &mut value).unwrap();
        assert_eq!(&value[..n], &bytes[..], "{key}");
    }
    assert!(store.stat_kv(old.as_bytes()).unwrap().is_none() && store.stat_kv(kept.as_bytes()).unwrap().is_some());

    // Whole sets only: no slab is missing, unused, misnamed or of another image.
    for drop in 0..all.len() {
        let rest: Vec<_> = all.iter().enumerate().filter(|(i, _)| *i != drop).map(|(_, f)| f.clone()).collect();
        assert!(SlabsBundle::encode(&rest).is_err(), "without {}", all[drop].0);
    }
    let mut mixed = all.to_vec();
    mixed[0] = launch(&info.apps[0], Digest32([7; 32]), [1, 2]);
    assert!(SlabsBundle::encode(&mixed).unwrap_err().contains("another image"));
    let mut named = all.to_vec();
    named[1].0 = slab(SlabKind::App, 4, 1).0;
    assert!(SlabsBundle::encode(&named).unwrap_err().contains("another slab"));
    // The records vouch for the bytes of the slabs, wherever these are installed.
    let mut edited = all.to_vec();
    edited[1].1[16384 + 3] ^= 1;
    assert!(SlabsBundle::encode(&edited).unwrap_err().contains("another digest"));
    for key in [format!("{SLABS_DIR}app-12.slab"), format!("{SLABS_DIR}app-{}.side", "ab".repeat(32)), POOL_SELECTOR_KEY.into()] {
        assert!(!is_slab_file(&key) && SlabsBundle::encode(&[(key, vec![1])]).is_err());
    }
    // Every byte counts, whatever file it is in. (An open slab's bytes past its header are its digest's to tell.)
    assert!(SlabsBundle::open([&bytes[..], &[0]].concat()).is_err());
    for at in (0..bytes.len()).step_by(97).chain([bytes.len() - 1]) {
        assert!(SlabsBundle::open(bytes[..at].to_vec()).is_err());
        let mut bad = bytes.clone();
        bad[at] ^= 0x20;
        assert!(SlabsBundle::open(bad).is_err(), "damage at {at}");
    }
    assert!(CodeDb::open(bytes).is_err());
}
