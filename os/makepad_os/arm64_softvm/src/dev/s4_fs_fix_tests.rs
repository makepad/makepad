//! S4 `virtio-fs` regressions: work in flight bound to its queue, resizes
//! unseen until they commit and given back whole when cancelled, the end of
//! a session (cleaned up while the device stays stopped), `READ` without a
//! handle, `ACCESS` by group, the checkpoint's checks and where it may be
//! restored, rename under allocation failure, charging a request only its
//! own work, admission before the body is copied, and directory versions.
use super::{
    cow_fs::{errno::*, BaseMetaEntry, BaseMetaTree, CowOverlayFs, FileData, InodeData, OverlayDiffEntry, OverlayLimits},
    cow_fs_base::InMemoryBaseProvider,
    cow_fs_job::FILE_CHUNK,
    cow_fs_ops::{fattr, O_EXCL},
    fuse_wire::{init_flags, op, u64_at, FS_MAX_IO},
    s4_fs_harness::*,
    s4_tests::{fuse_req, REPLY, RINGS},
    virtio_fs::{FuseServerState, OpenHandle},
    virtio_mmio::{chain_cost, reg, status, VirtioDevice},
    virtio_test_driver::bring_up,
};
use crate::SoftVmError;
use alloc::{boxed::Box, collections::BTreeMap, format, string::String, vec, vec::Vec};
use makepad_os_arm64_softvm_accel::ReadOnlyVfs;

const ID: [u8; 32] = [0x5a; 32];
/// `SETATTR`'s most: the request (40 + 88 bytes), the reply header and `fuse_attr_out`.
const SETATTR_WORST: u64 = chain_cost(40 + 88 + 16 + 104);

/// A workspace with one 150,000-byte base file, `m.bin`, and its body.
fn workspace() -> (CowOverlayFs, Vec<u8>) {
    let body: Vec<u8> = (0..150_000u32).map(|i| (i % 251) as u8).collect();
    let mut entries = BTreeMap::new();
    entries.insert(String::from("m.bin"), BaseMetaEntry::File { base_id: 0, len: 150_000, mode: 0o644, mtime_s: 0, mtime_ns: 0 });
    let provider = Box::new(InMemoryBaseProvider::with_identity(vec![body.clone()], ID));
    (CowOverlayFs::new(BaseMetaTree { entries }, provider, OverlayLimits::default()), body)
}

/// [`workspace`], mounted.
fn fixture() -> (Fuse, Vec<u8>) {
    let (fs, body) = workspace();
    let mut f = Fuse::new(fs, 0);
    f.mount();
    (f, body)
}

fn truncate(size: u64) -> Vec<u8> {
    setattr_body(fattr::SIZE, size, [(0, 0); 3], 0)
}

fn size_of(f: &mut Fuse, ino: u64) -> u64 {
    f.fs().getattr(ino).unwrap().size
}

/// Creates, fills and unlinks `n` files named `{prefix}{k}` (3 bytes each),
/// leaving the session's lookup references on them.
fn unlinked(f: &mut Fuse, prefix: &str, n: usize) {
    for k in 0..n {
        let name = format!("{prefix}{k}");
        let (_, t, tfh) = f.create(1, &name, O_EXCL);
        f.write(t, 0, b"abc");
        f.release(op::RELEASE, t, tfh);
        f.ok(op::UNLINK, 1, &cstr(&[name.as_bytes()]));
    }
}

#[test]
fn virtio_fs_parked_work_follows_its_queue_and_resizes_stay_unseen() {
    let (mut f, body) = fixture();
    let m = f.lookup(1, "m.bin");
    let budget = SETATTR_WORST + 100;

    // A base body moving into the overlay. Each poll spends all but the
    // 129-unit completion reserve: the first pays the 128 bytes it reads of
    // the request (2 units) as it reads them and moves 6,400 bytes, each one
    // after moves 6,528. Between polls the workspace shows the base file as
    // it was, and each staged 4 KiB chunk is charged from when it is started.
    let used0 = f.fs().used_overlay_bytes();
    f.post(1, &fuse_req(op::SETATTR, 900, m, &truncate(200_000)), 4096);
    for poll in 0..3 {
        assert_eq!(f.poll(budget), 102, "poll {poll}");
        assert!(f.dev.device().has_request_in_flight(), "poll {poll}");
        let mut ws = f.fs();
        let mut tail = [0u8; 16];
        assert_eq!((ws.getattr(m).map(|a| a.size), ws.read_at(m, 149_990, &mut tail)), (Ok(150_000), Ok(10)), "poll {poll}");
        assert_eq!(&tail[..10], &body[149_990..]);
        let started = (6400usize + 6528 * poll).div_ceil(FILE_CHUNK) * FILE_CHUNK;
        assert_eq!(ws.used_overlay_bytes(), used0 + started, "poll {poll}: the chunks started so far");
    }
    // The driver stops Q1: the request goes, its staged chunks freed, and
    // nothing reaches the guest.
    f.stop_queue(1);
    assert!(!f.dev.device().has_request_in_flight());
    assert_eq!((f.fs().used_overlay_bytes(), size_of(&mut f, m), f.qs[1].pop_used(&f.ram)), (used0, 150_000, None));
    f.restart_queue(1);
    assert_eq!(f.read(m, 149_990, 64), &body[149_990..]);

    // Growing an owned file stages new chunks (a 1,000-byte tail chunk is
    // rebuilt first) and builds the bigger chunk table on the job: size,
    // reads, diff and the live table stay as they were until the commit, and
    // stopping the queue gives back exactly the charge and frees the new
    // table, for a non-empty and an empty file alike.
    let (_, o, ofh) = f.create(1, "o", O_EXCL);
    f.write(o, 0, &[7; 1000]);
    let (_, e, efh) = f.create(1, "e", O_EXCL);
    let grow = |f: &mut Fuse, ino: u64, size: u64| f.post(1, &fuse_req(op::SETATTR, 901, ino, &truncate(size)), 4096);
    let table = |f: &Fuse, ino: u64| f.dev.device().fs().chunk_table_capacity(ino);
    let added = |path: &str, data: &[u8]| OverlayDiffEntry::AddedFile { path: path.into(), mode: 0o644, size: data.len() as u64, sha256: sha(data) };
    let seen = vec![added("e", &[]), added("o", &[7; 1000])];
    assert_eq!((table(&f, o), table(&f, e)), (1, 0));
    for (ino, len) in [(o, 1000), (e, 0)] {
        let (before, cap) = (f.fs().used_overlay_bytes(), table(&f, ino));
        grow(&mut f, ino, 300_000);
        f.poll(budget);
        assert!(f.dev.device().has_request_in_flight() && table(&f, ino) == cap, "the live table untouched while parked");
        let mut ws = f.fs();
        let mut buf = [0u8; 2048];
        assert_eq!((ws.getattr(ino).map(|a| a.size), ws.read_at(ino, 0, &mut buf)), (Ok(len), Ok(len as usize)));
        assert_eq!((ws.diff(), ws.used_overlay_bytes()), (Ok(seen.clone()), before + 2 * FILE_CHUNK), "two chunks started");
        f.stop_queue(1);
        let after = (size_of(&mut f, ino), f.fs().used_overlay_bytes(), table(&f, ino));
        assert_eq!(after, (len, before, cap), "the charge given back whole, the job's table freed");
        f.restart_queue(1);
    }
    assert_eq!(f.read(o, 0, 2000), vec![7; 1000]);
    // Again, with the budget for all of it: committed, charged its exact
    // size, its table holding the 74 chunks. Appending a chunk to the full
    // table doubles it (each chunk moves to a new table O(1) times).
    let before = f.fs().used_overlay_bytes();
    grow(&mut f, o, 300_000);
    f.poll(u64::MAX);
    assert_eq!(f.qs[1].pop_used(&f.ram).map(|(_, len)| len), Some(16 + 104));
    assert_eq!((size_of(&mut f, o), f.read(o, 999, 2), f.fs().used_overlay_bytes()), (300_000, vec![7, 0], before - 1000 + 300_000));
    assert_eq!(table(&f, o), 300_000usize.div_ceil(FILE_CHUNK));
    f.ok(op::SETATTR, o, &truncate(74 * 4096 + 1));
    assert_eq!(table(&f, o), 2 * 74);
    // A shrink to 100 bytes builds the table at its size first: out of
    // memory for it, the shrink fails having changed nothing (length, bytes,
    // charge and table). Once memory is back it frees the chunks past the
    // end and swaps the table in; the tail becomes an exact copy.
    let fail_tables = |f: &mut Fuse, on: bool| {
        let fs = &mut f.dev.device_mut().fs;
        let i = *fs.ino_to_slot.get(&o).unwrap();
        let Some(Some(slot)) = fs.inodes.get_mut(i) else { panic!("the slot of o") };
        let InodeData::File(FileData::Owned(body)) = &mut slot.data else { panic!("o is in the overlay") };
        body.fail_alloc = on;
    };
    let (used, digest) = (f.fs().used_overlay_bytes(), f.fs().snapshot_digest().unwrap());
    fail_tables(&mut f, true);
    assert_eq!(f.err(op::SETATTR, o, &truncate(100)), ENOMEM);
    let kept = (size_of(&mut f, o), table(&f, o), f.fs().used_overlay_bytes(), f.fs().snapshot_digest().unwrap());
    assert_eq!(kept, (74 * 4096 + 1, 2 * 74, used, digest), "the shrink changed nothing");
    fail_tables(&mut f, false);
    f.ok(op::SETATTR, o, &truncate(100));
    assert_eq!((table(&f, o), f.read(o, 0, 200), f.fs().used_overlay_bytes()), (1, vec![7; 100], before - 1000 + 100));
    // A cut to zero copies nothing: it completes with exactly its own cost.
    f.post(1, &fuse_req(op::SETATTR, 902, o, &truncate(0)), 4096);
    assert_eq!(f.poll(SETATTR_WORST), SETATTR_WORST);
    assert_eq!(f.qs[1].pop_used(&f.ram).map(|(_, len)| len), Some(16 + 104));
    assert_eq!((size_of(&mut f, o), f.fs().used_overlay_bytes()), (0, before - 1000));
    f.release(op::RELEASE, o, ofh);
    f.release(op::RELEASE, e, efh);

    // A BATCH_FORGET parked part way: stopping Q0 drops the rest; what it
    // already forgot stays forgotten.
    f.lookup(1, "m.bin");
    f.lookup(1, "m.bin");
    assert_eq!(f.fs().lookup_count(m), 3);
    let entries: Vec<u8> = (0..20u64).flat_map(|i| [m.to_le_bytes(), u64::from(i < 2).to_le_bytes()].concat()).collect();
    let head = [20u32.to_le_bytes(), [0; 4]].concat();
    f.post(0, &fuse_req(op::BATCH_FORGET, 903, 0, &[head, entries].concat()), 0);
    assert_eq!(f.poll(chain_cost(0) + 1), 1, "four entries, then the completion would not fit");
    assert!(f.dev.device().has_request_in_flight());
    assert_eq!(f.fs().lookup_count(m), 1);
    f.stop_queue(0);
    assert!(!f.dev.device().has_request_in_flight() && f.qs[0].pop_used(&f.ram).is_none());
    f.restart_queue(0);
    f.forget(op::FORGET, m, &1u64.to_le_bytes());
    assert_eq!(f.fs().lookup_count(m), 0);

    // A reset ends the session in O(1): handles and cursors are set aside
    // whole, references go by generation. The cleanup then runs in budgeted
    // services while the device stays stopped: the 300 unlinked files are
    // reclaimed with no driver back.
    unlinked(&mut f, "t", 300);
    let dfh = f.opendir(1);
    assert!(dirents(&f.ok(op::READDIR, 1, &io_body(dfh, 0, 4096)), false).len() > 2);
    let (live, used, inodes) = (f.fs().live_slots(), f.fs().used_overlay_bytes(), f.fs().overlay_inode_count());
    f.dev.mmio_write(reg::STATUS, 4, 0);
    let d = f.dev.device();
    assert_eq!((d.open_handles(), d.dir_cursor_count(), d.has_maintenance()), (0, 0, true));
    assert!(f.fs().live_slots() == live && f.dev.has_pending_notify(), "the reset frees nothing itself");
    let small = chain_cost(0) + 100;
    let mut polls = 0;
    while f.dev.has_pending_notify() {
        assert_eq!(f.dev.status(), 0, "the driver stays away");
        f.poll(small);
        polls += 1;
    }
    assert!(polls >= 2 && !f.dev.device().has_maintenance() && !f.fs().refs_sweep_pending(), "{polls} services");
    assert_eq!((f.fs().used_overlay_bytes(), f.fs().overlay_inode_count()), (used - 300 * 3, inodes - 300));
    assert!(f.fs().live_slots() <= live - 300);

    // Cleanup left when the driver comes back goes before its first request.
    f.ram.zero_range(RINGS, 0x8000).unwrap();
    f.qs = bring_up(&mut f.dev, 2, RINGS, 16);
    f.mount();
    unlinked(&mut f, "u", 300);
    let used = f.fs().used_overlay_bytes();
    f.dev.mmio_write(reg::STATUS, 4, 0);
    f.ram.zero_range(RINGS, 0x8000).unwrap();
    f.qs = bring_up(&mut f.dev, 2, RINGS, 16);
    f.post(1, &fuse_req(op::INIT, 904, 0, &init_body(u32::MAX)), 4096);
    assert_eq!(f.poll(small), small, "slots swept within the budget");
    assert!(f.fs().refs_sweep_pending() && f.qs[1].pop_used(&f.ram).is_none(), "INIT waits for the sweep");
    f.poll(u64::MAX);
    assert!(!f.fs().refs_sweep_pending() && f.dev.device().is_mounted());
    assert_eq!((f.qs[1].pop_used(&f.ram).map(|(_, len)| len), f.fs().used_overlay_bytes()), (Some(16 + 64), used - 300 * 3));
}

#[test]
fn virtio_fs_read_without_handle_access_by_group_checkpoint_checks_and_rename_atomicity() {
    let (mut f, body) = fixture();
    let m = f.lookup(1, "m.bin");
    // READ with fh 0 only when the session negotiated FUSE_NO_OPEN_SUPPORT.
    assert_eq!(f.read(m, 0, 16), &body[..16], "negotiated: no OPEN needed");
    f.mount_with(u32::MAX & !init_flags::NO_OPEN_SUPPORT);
    let m = f.lookup(1, "m.bin");
    assert_eq!(f.err(op::READ, m, &rw_body(0, 16)), EBADF, "not negotiated: a handle is needed");
    let fh = f.open(m, 0);
    assert_eq!(f.ok(op::READ, m, &io_body(fh, 0, 16)), &body[..16]);
    f.release(op::RELEASE, m, fh);

    // ACCESS on mode 0640 (owner root, group 0): group 0 reads, nobody else
    // but root writes, others get nothing.
    f.ok(op::SETATTR, m, &setattr_body(fattr::MODE, 0, [(0, 0); 3], 0o640));
    let access = |f: &mut Fuse, uid: u32, gid: u32, mask: u32| {
        let mut req = fuse_req(op::ACCESS, 950, m, &[mask.to_le_bytes(), [0; 4]].concat());
        req[24..28].copy_from_slice(&uid.to_le_bytes());
        req[28..32].copy_from_slice(&gid.to_le_bytes());
        f.sized(&req, 4096).1
    };
    let (r_ok, w_ok) = (4, 2);
    let answers = [access(&mut f, 1000, 0, r_ok), access(&mut f, 1000, 1000, r_ok), access(&mut f, 1000, 0, w_ok), access(&mut f, 0, 0, r_ok | w_ok)];
    assert_eq!(answers, [0, EACCES, EACCES, 0]);

    // A directory read in two replies: checkpoints at cookies 3, 35 and 67,
    // the latest reply 41..=72.
    let big = u64_at(&f.ok(op::MKDIR, 1, &with(&MKDIR_0755, &[b"big"])), 0);
    for k in 0..70 {
        let (_, ino, efh) = f.create(big, &format!("e{k:02}"), O_EXCL);
        f.release(op::RELEASE, ino, efh);
    }
    let dfh = f.opendir(big);
    let first = dirents(&f.ok(op::READDIR, big, &io_body(dfh, 0, 1300)), false);
    let second = dirents(&f.ok(op::READDIR, big, &io_body(dfh, first.last().unwrap().1, 4096)), false);
    assert_eq!((first.len() - 2 + second.len(), second.last().unwrap().1), (70, 72));
    let (transport, state) = f.dev.snapshot_checkpoint().unwrap();
    let handle = |s: &FuseServerState| s.open_files.iter().find(|(_, h)| h.dir).unwrap().1.clone();
    assert_eq!(handle(&state).marks.iter().map(|m| m.0).collect::<Vec<_>>(), [3, 35, 67]);
    // Into a fresh device bound to the workspace, as a new VM restores it;
    // a bad checkpoint installs nothing there.
    let mut dst = f.fresh_device();
    let blank = (dst.snapshot_transport().unwrap(), dst.snapshot_state().unwrap());
    let edits: [(&str, fn(&mut OpenHandle)); 9] = [
        ("a checkpoint gap past 32", |h| drop(h.marks.remove(1))),
        ("the last checkpoint more than 32 back", |h| drop(h.marks.pop())),
        ("no checkpoint at cookie 3", |h| drop(h.marks.remove(0))),
        ("a checkpoint newer than its directory", |h| h.marks[1].1 += 1),
        ("a latest reply not ending at the next cookie", |h| drop(h.batch.pop())),
        ("one cookie, two names", |h| h.batch[26].1 = "e99".into()),
        ("a latest reply newer than its directory", |h| h.last_version += 1),
        // The latest reply at the directory's version, a checkpoint it counts on from older.
        ("the checkpoint covering the latest reply older than it", |h| h.marks[1].1 -= 1),
        ("a checkpoint inside the latest reply older than it", |h| h.marks[2].1 -= 1),
    ];
    for (what, edit) in edits {
        let mut bad = state.clone();
        edit(&mut bad.open_files.iter_mut().find(|(_, h)| h.dir).unwrap().1);
        assert_eq!(dst.restore_checkpoint(&transport, &bad, &f.ram), Err(SoftVmError::InvalidSnapshot("virtio-fs session")), "{what}");
        assert_eq!((dst.snapshot_transport().unwrap(), dst.snapshot_state().unwrap()), blank, "{what}: nothing installed");
    }
    // A mounted session only on a transport with its driver up: a reset
    // always ends the session.
    for bits in [0, status::DRIVER_OK, status::LIVE | status::FAILED, status::LIVE | status::NEEDS_RESET] {
        let mut stopped = transport.clone();
        stopped.status = bits;
        let refused = Err(SoftVmError::InvalidSnapshot("mounted fuse session on stopped transport"));
        assert_eq!(dst.restore_checkpoint(&stopped, &state, &f.ram), refused, "status {bits}");
        assert_eq!((dst.snapshot_transport().unwrap(), dst.snapshot_state().unwrap()), blank, "status {bits}: nothing installed");
    }
    dst.restore_checkpoint(&transport, &state, &f.ram).unwrap();
    f.dev = dst;
    assert_eq!(f.dev.snapshot_state().unwrap(), state, "restored whole");
    // A cookie between checkpoints resumes by counting on from the one
    // below it, only while the directory is unchanged since; a checkpoint
    // itself resumes by name.
    let page = |f: &mut Fuse, cookie: u64| {
        let (err, out) = f.call(op::READDIR, big, &io_body(dfh, cookie, 64));
        (err, dirents(&out, false).first().map(|e| e.2.clone()))
    };
    assert_eq!(page(&mut f, 10), (0, Some(String::from("e08"))));
    let (_, extra, xfh) = f.create(big, "e70", O_EXCL);
    f.release(op::RELEASE, extra, xfh);
    assert_eq!((page(&mut f, 12), page(&mut f, 35)), ((EINVAL, None), (0, Some(String::from("e33")))));

    // A transport with a chain popped but not returned is refused.
    f.post(1, &fuse_req(op::GETATTR, 970, 1, &[0; 16]), 4096);
    let transport = f.dev.snapshot_transport().unwrap();
    let mut popped = transport.clone();
    popped.queues[1].next_avail = popped.queues[1].next_avail.wrapping_add(1);
    assert_eq!(f.dev.restore_transport(&popped, &f.ram), Err(SoftVmError::InvalidSnapshot("virtio chain in flight")));
    // A stopped queue starts again from index 0: progress on one is refused.
    for (avail, used) in [(1, 0), (0, 1)] {
        let mut stopped = transport.clone();
        let q = &mut stopped.queues[0];
        (q.ready, q.next_avail, q.next_used) = (false, avail, used);
        assert_eq!(f.dev.restore_transport(&stopped, &f.ram), Err(SoftVmError::InvalidSnapshot("virtio stopped queue progress")));
    }
    f.dev.restore_transport(&transport, &f.ram).unwrap();
    f.poll(u64::MAX);
    assert_eq!(f.qs[1].pop_used(&f.ram).map(|(_, len)| len), Some(16 + 104));
    // While a request is in flight the session checkpoint is refused both ways.
    let state = f.dev.snapshot_state().unwrap();
    f.post(1, &fuse_req(op::SETATTR, 971, m, &truncate(200_000)), 4096);
    f.poll(SETATTR_WORST + 100);
    assert!(f.dev.snapshot_state().is_err() && f.dev.restore_state(&state).is_err(), "a notify waits");
    let in_flight = Err(SoftVmError::NotQuiescent("request in flight"));
    assert_eq!((f.dev.device().snapshot_state(), f.dev.device_mut().restore_state(&state)), (in_flight.clone(), in_flight.map(|_: FuseServerState| ())));
    f.poll(u64::MAX);
    assert_eq!(f.qs[1].pop_used(&f.ram).map(|(_, len)| len), Some(16 + 104));
    // Nor over a live mount, even one with no handle open: the guest still
    // holds its inode numbers.
    f.release(op::RELEASEDIR, big, dfh);
    assert_eq!(f.dev.device().open_handles(), 0);
    let (quiet, transport) = (f.dev.snapshot_state().unwrap(), f.dev.snapshot_transport().unwrap());
    let unmounted = FuseServerState { mounted: false, open_files: vec![], ..state };
    let busy = Err(SoftVmError::NotQuiescent("virtio-fs is mounted"));
    for s in [&quiet, &unmounted] {
        assert_eq!((f.dev.restore_state(s), f.dev.restore_checkpoint(&transport, s, &f.ram)), (busy.clone(), busy.clone()));
    }
    assert!(f.dev.device().is_mounted() && f.dev.snapshot_state().unwrap() == quiet);
    // A driver failing while mounted (FAILED drops DRIVER_OK) leaves a pair
    // no restore accepts: no checkpoint is taken until the reset.
    f.opendir(big);
    f.dev.mmio_write(reg::STATUS, 4, u64::from(f.dev.status() | status::FAILED));
    assert!(f.dev.device().is_mounted() && f.dev.status() & status::DRIVER_OK == 0 && f.dev.snapshot_transport().is_ok());
    let refused = SoftVmError::NotQuiescent("mounted fuse session on non-live transport");
    assert_eq!((f.dev.snapshot_state().err(), f.dev.snapshot_checkpoint().err()), (Some(refused.clone()), Some(refused)));
    // The restored session reserved the room its handles go to when it ends
    // (`end_session` asserts it): the reset sets them aside, allocating
    // nothing. The pair taken then restores.
    f.dev.mmio_write(reg::STATUS, 4, 0);
    assert!(f.dev.device().open_handles() == 0 && f.dev.device().has_maintenance());
    let (transport, state) = f.dev.snapshot_checkpoint().unwrap();
    f.fresh_device().restore_checkpoint(&transport, &state, &f.ram).unwrap();

    // Rename under allocation failure. Within a directory the room reserved
    // for the new name is all it needs, also when the old name is alone in
    // its 256-entry chunk and the chunk before is full (removing the old
    // name first would drop that chunk and its room); into a directory with
    // no room to give, ENOMEM and the source keeps its name.
    let mut fs = CowOverlayFs::empty();
    let dir = |fs: &mut CowOverlayFs, name: &str| fs.mkdir(1, name, 0o755, 0, 0).unwrap().ino;
    let (d, e, w) = (dir(&mut fs, "d"), dir(&mut fs, "e"), dir(&mut fs, "w"));
    let a = fs.create(d, "a", 0o644, 0, O_EXCL, 0).unwrap().ino;
    fn names(prefix: &str, range: core::ops::Range<u32>) -> impl Iterator<Item = String> + '_ {
        range.map(move |k| format!("{prefix}{k:03}"))
    }
    for name in names("m", 0..256).chain(["z".into()]).chain(names("a", 0..128)) {
        fs.create(w, &name, 0o644, 0, O_EXCL, 0).unwrap();
    }
    for name in names("m", 128..256) {
        fs.unlink(w, &name, 0).unwrap();
    }
    let z = fs.child_of(w, "z").unwrap().unwrap();
    for dir in [d, e, w] {
        let i = *fs.ino_to_slot.get(&dir).unwrap();
        let Some(Some(slot)) = fs.inodes.get_mut(i) else { panic!("slot of {dir}") };
        let InodeData::Dir(state) = &mut slot.data else { panic!("{dir} is a directory") };
        state.overlay.fail_alloc = true;
    }
    assert_eq!(fs.rename(d, "a", d, "b", 0, 0), Ok(()), "the only entry of the only chunk");
    assert_eq!((fs.child_of(d, "a"), fs.child_of(d, "b")), (Ok(None), Ok(Some(a))));
    assert_eq!(fs.rename(w, "z", w, "n", 0, 0), Ok(()), "alone in its chunk, the chunk before full");
    assert_eq!((fs.child_of(w, "z"), fs.child_of(w, "n")), (Ok(None), Ok(Some(z))));
    assert_eq!(fs.rename(d, "b", e, "c", 0, 0), Err(ENOMEM));
    assert_eq!((fs.child_of(d, "b"), fs.child_of(e, "c")), (Ok(Some(a)), Ok(None)));
}


#[test]
fn virtio_fs_charges_its_own_work_admits_by_header_and_versions_continuations() {
    // Host reads before the session are no guest request's work: a host
    // read through `ReadOnlyVfs` counts nothing, and what the overlay's own
    // API counted is not charged to the next request. INIT 7.31 then fits
    // exactly its own 130 units (56 bytes read, 80 written).
    let (mut fs, body) = workspace();
    let m = ReadOnlyVfs::lookup(&mut fs, 1, "m.bin").unwrap().ino;
    let mut buf = [0u8; 1024];
    assert_eq!(ReadOnlyVfs::read_at(&mut fs, m, 0, &mut buf), Ok(1024));
    assert_eq!(fs.take_work_bytes(), 0, "a host read is not work");
    assert_eq!(fs.read_into(m, 1024, &mut buf), Ok(1024));
    let mut f = Fuse::new(fs, 0);
    let init = chain_cost(56 + 16 + 64);
    assert_eq!(init, 130);
    f.post(1, &fuse_req(op::INIT, 1, 0, &init_body(u32::MAX)), 4096);
    assert_eq!(f.poll(init), init);
    assert_eq!(f.qs[1].pop_used(&f.ram).map(|(_, len)| len), Some(16 + 64));
    assert_eq!(f.read(m, 1024, 16), &body[1024..1040]);

    // A 128 KiB WRITE that the service cannot afford waits in its queue
    // with nothing of its body copied, then runs once the budget covers it.
    let (_, w, wfh) = f.create(1, "w", O_EXCL);
    let data: Vec<u8> = (0..FS_MAX_IO).map(|i| (i % 253) as u8).collect();
    let cap = f.dev.device().body.capacity();
    f.post(1, &fuse_req(op::WRITE, 2, w, &[io_body(wfh, 0, FS_MAX_IO), data.clone()].concat()), 4096);
    assert_eq!(f.poll(200), 0);
    assert!(f.dev.has_pending_notify() && f.qs[1].pop_used(&f.ram).is_none() && !f.dev.device().has_request_in_flight());
    assert_eq!(f.dev.device().body.capacity(), cap, "nothing of the body copied");
    f.poll(u64::MAX);
    assert_eq!(f.qs[1].pop_used(&f.ram).map(|(_, len)| len), Some(16 + 8));
    assert_eq!(f.read(w, 0, FS_MAX_IO), data);
    f.release(op::RELEASE, w, wfh);

    // A growing 8 KiB WRITE admitted at exactly its most (385 units) pays
    // for the 8,272 bytes it reads (129 units) as it reads them, then parks
    // with nothing over its completion reserve: stopping the queue drops it,
    // its input copy billed to the poll that made it. Run again, it resumes
    // billed only for the rest: in all what one service of it costs.
    let (_, g, gfh) = f.create(1, "g", O_EXCL);
    let used = f.fs().used_overlay_bytes();
    let write = |at: u64| fuse_req(op::WRITE, 3, g, &[io_body(gfh, at, 8192), vec![9; 8192]].concat());
    let most = chain_cost(40 + 40 + 8192 + 16 + 8 + 8192);
    f.post(1, &write(0), 4096);
    assert_eq!((most, f.poll(most)), (385, 129));
    assert!(f.dev.device().has_request_in_flight());
    f.stop_queue(1);
    assert!(!f.dev.device().has_request_in_flight() && f.qs[1].pop_used(&f.ram).is_none());
    assert_eq!((size_of(&mut f, g), f.fs().used_overlay_bytes()), (0, used));
    f.restart_queue(1);
    f.post(1, &write(0), 4096);
    let parked = f.poll(most);
    // Zeroing 8 KiB (128 units), then the 16 bytes read and not yet billed,
    // the 24-byte reply and the 8 KiB copied: chain_cost(8232) = 256.
    let resumed = f.poll(u64::MAX);
    assert_eq!((parked, resumed, f.qs[1].pop_used(&f.ram).map(|(_, len)| len)), (129, 128 + 256, Some(16 + 8)));
    f.post(1, &write(8192), 4096);
    assert_eq!(f.poll(u64::MAX), parked + resumed, "the same growth in one service");
    assert_eq!(f.qs[1].pop_used(&f.ram).map(|(_, len)| len), Some(16 + 8));
    assert_eq!(f.read(g, 8190, 4), vec![9; 4]);
    f.release(op::RELEASE, g, gfh);

    // A READ's 40 fixed bytes are read once, before admission, and kept as
    // the start of its body: 16 bytes at 1024 cost exactly the 80 bytes
    // read, the 32-byte reply and the 16 copied; one unit less, it waits.
    let cost = chain_cost(80 + 32 + 16);
    f.post(1, &fuse_req(op::READ, 4, m, &rw_body(1024, 16)), 4096);
    assert_eq!((cost, f.poll(cost - 1)), (130, 0));
    assert_eq!(f.poll(cost), cost);
    assert_eq!(f.qs[1].pop_used(&f.ram).map(|(_, len)| len), Some(32));
    let mut reply = [0u8; 32];
    f.ram.read_bytes(REPLY, &mut reply).unwrap();
    assert_eq!(&reply[16..], &body[1024..1040]);

    // A reply that continues the latest one after the directory changed
    // starts with a checkpoint at the new version, so its cookies still
    // resume once a later reply displaced it.
    let big = u64_at(&f.ok(op::MKDIR, 1, &with(&MKDIR_0755, &[b"big"])), 0);
    for k in 0..70 {
        let (_, ino, efh) = f.create(big, &format!("e{k:02}"), O_EXCL);
        f.release(op::RELEASE, ino, efh);
    }
    let dfh = f.opendir(big);
    let read = |f: &mut Fuse, cookie: u64, size: u32| dirents(&f.ok(op::READDIR, big, &io_body(dfh, cookie, size)), false);
    assert_eq!(read(&mut f, 0, 64 + 10 * 32).last().map(|e| e.1), Some(12), "'.', '..' and e00..e09");
    let before = f.fs().dir_version(big);
    let (_, x, xfh) = f.create(big, "a", O_EXCL);
    f.release(op::RELEASE, x, xfh);
    let after = f.fs().dir_version(big);
    assert_eq!(read(&mut f, 12, 10 * 32).first().map(|e| (e.1, e.2.clone())), Some((13, String::from("e10"))));
    assert_eq!(read(&mut f, 22, 10 * 32).first().map(|e| e.1), Some(23), "a later reply, the version unchanged");
    let h = f.dev.snapshot_state().unwrap().open_files.into_iter().find(|(_, h)| h.dir).unwrap().1;
    let marks: Vec<(u64, u64)> = h.marks.iter().map(|m| (m.0, m.1)).collect();
    assert_eq!((marks, h.last_version), (vec![(3, before), (13, after)], after));
    let (err, out) = f.call(op::READDIR, big, &io_body(dfh, 17, 64));
    assert_eq!((err, dirents(&out, false).first().map(|e| e.2.clone())), (0, Some(String::from("e15"))), "counted on from cookie 13");
    f.release(op::RELEASEDIR, big, dfh);

    // The workspace digest binds directory versions.
    let bump = |f: &mut Fuse, up: bool| {
        let fs = &mut f.dev.device_mut().fs;
        let i = *fs.ino_to_slot.get(&big).unwrap();
        let Some(Some(slot)) = fs.inodes.get_mut(i) else { panic!("the slot of big") };
        let InodeData::Dir(d) = &mut slot.data else { panic!("big is a directory") };
        d.version = if up { d.version + 1 } else { d.version - 1 };
    };
    let digest = f.fs().snapshot_digest().unwrap();
    bump(&mut f, true);
    assert_ne!(f.fs().snapshot_digest().unwrap(), digest);
    bump(&mut f, false);
    assert_eq!(f.fs().snapshot_digest().unwrap(), digest);

    // DESTROY with no handle open costs exactly 128 units (40 bytes read, 16
    // written). At exactly that budget the reply goes out and the sweep the
    // session's end left visits nothing until the next service.
    assert_eq!(f.dev.device().open_handles(), 0);
    f.post(1, &fuse_req(op::DESTROY, 5, 0, &[]), 4096);
    assert_eq!(f.poll(chain_cost(40 + 16)), 128);
    assert_eq!(f.qs[1].pop_used(&f.ram).map(|(_, len)| len), Some(16));
    assert!(!f.dev.device().is_mounted() && f.fs().refs_sweep_pending() && f.dev.has_pending_notify());
    assert!(f.poll(chain_cost(0)) > 0, "the next service sweeps, a unit a slot");
    while f.dev.has_pending_notify() {
        f.poll(u64::MAX);
    }
    assert!(!f.fs().refs_sweep_pending() && !f.dev.device().has_maintenance());
}
