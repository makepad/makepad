//! S4 tests: the `virtio-fs` FUSE 7.31 server (slot 1) over the lazy
//! copy-on-write workspace. The driver side is in `s4_fs_harness`.
use super::{
    cow_fs::{errno::*, S_IFLNK, S_IFREG},
    cow_fs_diff::MAX_DIFF_PATH_BYTES,
    cow_fs_ops::{fattr, O_EXCL, O_TRUNC, RENAME_EXCHANGE, RENAME_NOREPLACE},
    fuse_wire::{init_flags, op, u32_at, u64_at, FS_MAX_IO, SUPPORTED_INIT_FLAGS},
    s4_fs_harness::*,
    s4_tests::{fuse_req, REPLY},
    *,
};
use crate::{
    audit::{quota, AuditEvent},
    SoftVmError,
};
use alloc::{boxed::Box, collections::BTreeMap, string::String, vec, vec::Vec};
use makepad_os_arm64_softvm_accel::{ReadOnlyVfs, VfsKind};


#[test]
fn virtio_fs_git_fuse731_lazy_base_forget_oexcl_rename_ns_and_readdirplus() {
    let mut files: Vec<Vec<u8>> = vec![
        b"# readme\n".to_vec(),
        b"pub fn lib() {}\n".to_vec(),
        b"fn main() {}\n".to_vec(),
        vec![0x5a; 300 * 1024],
        b"guide\n".to_vec(),
        b"victim\n".to_vec(),
        b"#!/bin/sh\n".to_vec(),
        b"sibling\n".to_vec(),
    ];
    let file = |id: u32, len: usize, mode: u32| BaseMetaEntry::File { base_id: id, len: len as u64, mode, mtime_s: 1_600_000_000, mtime_ns: 5 };
    let mut entries = BTreeMap::new();
    for (path, id) in [("README.md", 0), ("src/lib.rs", 1), ("src/main.rs", 2), ("big.bin", 3), ("docs/guide.md", 4), ("victim.txt", 5), ("mode.sh", 6), ("sib.txt", 7)] {
        entries.insert(String::from(path), file(id, files[id as usize].len(), 0o644));
    }
    entries.insert("src".into(), BaseMetaEntry::Dir { mode: 0o755, mtime_s: 1, mtime_ns: 2 });
    entries.insert("tools/a/b/c".into(), BaseMetaEntry::Dir { mode: 0o755, mtime_s: 1, mtime_ns: 2 });
    entries.insert("link".into(), BaseMetaEntry::Symlink { target: "src/lib.rs".into(), mtime_s: 1, mtime_ns: 0 });
    entries.insert("old_link".into(), BaseMetaEntry::Symlink { target: "gone".into(), mtime_s: 1, mtime_ns: 0 });
    entries.insert("bad/../path".into(), BaseMetaEntry::Dir { mode: 0o755, mtime_s: 0, mtime_ns: 0 });
    const GEN: u32 = 64;
    for i in 0..GEN {
        entries.insert(alloc::format!("gen/f{i:02}"), file(8 + i, 1, 0o644));
        files.push(b"g".to_vec());
    }
    // A file under a directory nobody changes, and one whose provider ends at 10 of 100 bytes.
    let (dirty_id, short_id) = (8 + GEN, 9 + GEN);
    files.push(b"dirty base\n".to_vec());
    files.push(vec![7; 10]);
    entries.insert("deep/dirty.txt".into(), file(dirty_id, 11, 0o644));
    entries.insert("short.bin".into(), file(short_id, 100, 0o644));
    let tree = BaseMetaTree { entries };
    const ID: [u8; 32] = [0x42; 32];
    let provider = InMemoryBaseProvider::with_identity(files.clone(), ID).with_max_chunk(7);
    let stats = provider.stats();
    let limits = OverlayLimits { max_overlay_bytes: 64 * 1024, max_overlay_inodes: 48 };
    let mut f = Fuse::new(CowOverlayFs::new(tree.clone(), Box::new(provider), limits), 1_700_000_000_123_456_789);
    assert_eq!(stats.total_reads() + stats.total_hashes(), 0, "building the workspace touches no file");
    assert_eq!(f.fs().base_inode_count(), 1 + 10 + 8 + 2 + GEN as usize, "root, files, 2 + 6 synthesized dirs, links, gen/; bad path left out");
    let untouched = |stats: &BaseProviderStats, when: &str| {
        for id in [2, 3, 7].into_iter().chain(8..8 + GEN) {
            assert_eq!((stats.read_count(id), stats.hash_count(id)), (0, 0), "untouched base file {id} {when}");
        }
    };

    // INIT: a newer major gets 7.31 back and no session (just major and minor
    // in an 8-byte buffer, EIO in less); older than 7.31, or a 7.31 body
    // without flags, is refused; 7.31 mounts only with room for fuse_init_out.
    assert_eq!(f.err(op::GETATTR, 1, &[0; 16]), EIO, "nothing before INIT");
    let newer = f.ok(op::INIT, 0, &[8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!((u32_at(&newer, 0), u32_at(&newer, 4), u32_at(&newer, 12), f.dev.device().is_mounted()), (7, 31, 0, false));
    assert_eq!(f.sized(&fuse_req(op::INIT, 800, 0, &[8, 0, 0, 0, 0, 0, 0, 0]), 16 + 8), (24, 0), "major 8, 8-byte body, 8-byte payload");
    let mut version = [0u8; 8];
    f.ram.read_bytes(REPLY + 16, &mut version).unwrap();
    assert_eq!((u32_at(&version, 0), u32_at(&version, 4), f.dev.device().is_mounted()), (7, 31, false));
    let init_frames = [
        (f.sized(&fuse_req(op::INIT, 801, 0, &[8, 0, 0, 0, 0, 0, 0, 0]), 16 + 4), (16, EIO), "major 8 in 4 bytes"),
        (f.sized(&fuse_req(op::INIT, 802, 0, &[8, 0, 0, 0]), 4096), (16, EINVAL), "a 4-byte INIT body"),
        (f.sized(&fuse_req(op::INIT, 803, 0, &[7, 0, 0, 0, 31, 0, 0, 0]), 4096), (16, EINVAL), "7.31 without flags"),
        (f.sized(&fuse_req(op::INIT, 804, 0, &[7, 0, 0, 0, 31, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]), 16 + 63), (16, EIO), "7.31 in 63 bytes"),
    ];
    for (got, want, what) in init_frames {
        assert_eq!((got, f.dev.device().is_mounted()), (want, false), "{what}");
    }
    assert_eq!(f.err(op::INIT, 0, &[7, 0, 0, 0, 30, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]), EINVAL, "7.30 is refused");
    // INIT 7.31: the four flags, writeback cache off.
    let mut init = vec![7, 0, 0, 0, 31, 0, 0, 0];
    init.extend_from_slice(&(1u32 << 20).to_le_bytes());
    init.extend_from_slice(&u32::MAX.to_le_bytes());
    let out = f.ok(op::INIT, 0, &init);
    assert_eq!([u32_at(&out, 0), u32_at(&out, 4), u32_at(&out, 8), u32_at(&out, 20), u32_at(&out, 24)], [7, 31, FS_MAX_IO, FS_MAX_IO, 1]);
    let flags = u32_at(&out, 12);
    let want = init_flags::DO_READDIRPLUS | init_flags::NO_OPEN_SUPPORT | init_flags::ATOMIC_O_TRUNC | init_flags::MAX_PAGES;
    assert_eq!((flags, SUPPORTED_INIT_FLAGS, flags & init_flags::WRITEBACK_CACHE), (want, want, 0), "WRITEBACK_CACHE stays off");
    assert_eq!((u32_at(&out, 28) & 0xffff, out.len()), (32, 64), "max_pages, fuse_init_out size");
    assert!(f.dev.device().is_mounted());
    let pinned = [f.dev.set_fs(CowOverlayFs::empty()).is_err(), f.dev.rollback_workspace().is_err(), f.dev.fs_mut_unmounted().is_err()];
    assert_eq!(pinned, [true; 3], "the workspace is pinned while mounted");

    // LOOKUP: 60 s validity and a reference; negative entries; bad parents.
    let readme = f.lookup(1, "README.md");
    let entry = f.ok(op::LOOKUP, 1, &cstr(&[b"README.md"]));
    assert_eq!((u64_at(&entry, 0), u64_at(&entry, 16), u64_at(&entry, 24), u64_at(&entry, 48)), (readme, 60, 60, 9));
    assert_eq!(f.fs().lookup_count(readme), 2, "each LOOKUP takes a reference");
    let neg = f.ok(op::LOOKUP, 1, &cstr(&[b"nope"]));
    assert_eq!((u64_at(&neg, 0), u64_at(&neg, 16), neg.len()), (0, 60, 128), "negative entry: node 0, cached 60 s");
    let src = f.lookup(1, "src");
    let lib = f.lookup(src, "lib.rs");
    assert_eq!((f.err(op::LOOKUP, readme, &cstr(&[b"x"])), f.err(op::LOOKUP, 999_999, &cstr(&[b"x"]))), (ENOTDIR, ENOENT));
    // Names: control bytes, non-UTF-8, '/', '.', '..', empty, too long, unterminated.
    for bad in [&b"\x01"[..], b"a\x1fb", b"a\x7f", b"\xff", b"a/b", b".", b"..", b""] {
        assert_eq!(f.err(op::LOOKUP, 1, &cstr(&[bad])), EINVAL, "name {bad:?}");
        assert_eq!(f.err(op::MKDIR, 1, &with(&[0; 8], &[bad])), EINVAL, "MKDIR {bad:?}");
    }
    assert_eq!(f.err(op::LOOKUP, src, &cstr(&[b".."])), EINVAL, "FUSE never resolves '..'");
    assert_eq!(f.err(op::LOOKUP, 1, &cstr(&[&[b'x'; 256]])), ENAMETOOLONG);
    assert_eq!(f.err(op::LOOKUP, 1, b"unterminated"), EINVAL);
    // The mutation API checks names itself too (on an unmounted twin).
    let count0 = f.fs().overlay_inode_count();
    let fs = &mut CowOverlayFs::new(tree.clone(), Box::new(InMemoryBaseProvider::with_identity(files.clone(), ID)), limits);
    let made = [fs.create(1, "a/b", 0o644, 0, 0, 0).err(), fs.mkdir(1, "..", 0o755, 0, 0).err(), fs.symlink(1, "", "t", 0).err()];
    let changed = [fs.unlink(1, ".", 0), fs.rmdir(1, "a\nb", 0), fs.rename(1, "README.md", 1, "x/y", 0, 0), fs.rename(1, "", 1, "x", 0, 0)];
    assert_eq!((made, changed, fs.overlay_inode_count()), ([Some(EINVAL); 3], [Err(EINVAL); 4], count0));
    assert_eq!(fs.create(1, &"n".repeat(256), 0o644, 0, 0, 0).err(), Some(ENAMETOOLONG));

    // Whole requests only: a length that does not fit the chain, a short
    // fixed part, bytes after a name, or a reply buffer too small for the
    // fixed reply is an error with no side effect; no room for a header, no reply.
    let errors = f.dev.device().errors;
    let lookup = |unique, name: &[u8]| fuse_req(op::LOOKUP, unique, 1, name);
    let (mut long, mut short) = (lookup(900, b"README.md\0"), lookup(901, b"README.md\0"));
    let past = long.len() as u32 + 100;
    long[0..4].copy_from_slice(&past.to_le_bytes());
    short[0..4].copy_from_slice(&20u32.to_le_bytes());
    let frames = [
        (f.sized(&long, 4096), (16, EINVAL), "length past the chain"),
        (f.sized(&short, 4096), (16, EINVAL), "length under the header"),
        (f.sized(&lookup(902, b"README.md\0")[..30], 4096), (0, 0), "header cut short: no reply"),
        (f.sized(&lookup(903, b"README.md\0tail"), 4096), (16, EINVAL), "bytes after the name"),
        (f.sized(&fuse_req(op::OPEN, 904, readme, &[0; 4]), 4096), (16, EINVAL), "short fuse_open_in"),
        (f.sized(&lookup(905, b"README.md\0"), 100), (16, EIO), "no room for fuse_entry_out"),
        (f.sized(&lookup(906, b"README.md\0"), 8), (0, 0), "no room for a header: dropped"),
        (f.sized(&fuse_req(op::CREATE, 907, 1, &create_body(O_EXCL, "ghost")), 16), (16, EIO), "CREATE with 16 bytes"),
        (f.sized(&fuse_req(op::CREATE, 908, 1, &create_body(O_EXCL, "ghost")), 8), (0, 0), "CREATE with 8 bytes"),
        (f.sized(&fuse_req(op::READ, 909, lib, &rw_body(0, 4096)), 24), (16, EIO), "READ longer than the buffer"),
    ];
    for (got, want, what) in frames {
        assert_eq!(got, want, "{what}");
    }
    assert_eq!(f.dev.device().errors, errors + 10, "each one counted");
    assert_eq!(f.fs().lookup_count(readme), 2, "no reference taken");
    let ghost = f.ok(op::LOOKUP, 1, &cstr(&[b"ghost"]));
    assert_eq!((u64_at(&ghost, 0), f.dev.device().open_handles(), f.fs().overlay_inode_count()), (0, 0, count0), "no file, no handle");

    // A clean directory is evicted under its dirty child and rebuilt with the same inode.
    let deep = f.lookup(1, "deep");
    let dirty = f.lookup(deep, "dirty.txt");
    let dirty_fh = f.open(dirty, O_RDWR);
    assert_eq!(f.write(dirty, 0, b"DIRTY"), 0);
    f.release(op::RELEASE, dirty, dirty_fh);
    let slots = f.fs().live_slots();
    f.forget(op::FORGET, deep, &1u64.to_le_bytes());
    assert_eq!((f.fs().live_slots(), f.fs().lookup_count(deep)), (slots - 1, 0), "the clean parent went");
    assert_eq!((f.lookup(1, "deep"), f.lookup(deep, "dirty.txt")), (deep, dirty), "same inodes again");
    assert_eq!(f.read(dirty, 0, 64), b"DIRTY base\n");
    // A provider that ends before the metadata length is EIO, never short data.
    let short_bin = f.lookup(1, "short.bin");
    assert_eq!((u64_at(&f.attr(short_bin), 8), f.err(op::READ, short_bin, &rw_body(0, 4096))), (100, EIO));
    assert_eq!(f.read(short_bin, 0, 7), [7; 7], "what the provider has reads fine");

    // CREATE: O_EXCL refuses an existing name; O_TRUNC truncates it without reading the base.
    assert_eq!(f.create(1, "README.md", O_EXCL).0, EEXIST);
    let (err, again, rfh) = f.create(1, "README.md", O_TRUNC);
    assert_eq!((err, again, u64_at(&f.attr(readme), 8)), (0, readme, 0));
    assert_eq!(f.write(readme, 0, b"# new readme\n"), 0);
    assert_eq!(f.read(readme, 0, 100), b"# new readme\n");
    assert_eq!(stats.read_count(0), 0, "O_TRUNC never read the old body");
    f.release(op::RELEASE, readme, rfh);
    let (err, newtxt, nfh) = f.create(1, "new.txt", O_EXCL);
    assert_eq!(err, 0);
    assert_eq!(f.write(newtxt, 0, b"hello world"), 0);
    assert_eq!(f.read(newtxt, 6, 100), b"world");
    assert_eq!(f.read(lib, 0, 4096), files[1], "READ with no OPEN, across provider chunks");
    assert_eq!(f.cost, chain_cost(80 + 32 + 16), "the request, the reply, and 16 bytes from the provider");

    // Charges: a chain costs what it moved plus the host's copies; a file is charged its capacity.
    let (used0, count0) = (f.fs().used_overlay_bytes(), f.fs().overlay_inode_count());
    let (_, w, wfh) = f.create(1, "w", O_EXCL);
    let moved = 40 + 40 + 8192 + 16 + 8;
    // Growth zeroes just the new 4 KiB chunks, as a charged step; the write then copies in place.
    f.write(w, 0, &[1; 8192]);
    assert_eq!(f.cost, chain_cost(moved + 8192) + 8192 / 64, "the new chunks zeroed, then the write's copy");
    f.write(w, 8192, &[2; 8192]);
    assert_eq!(f.cost, chain_cost(moved + 8192) + 8192 / 64, "the bytes already there are never copied again");
    assert_eq!(f.fs().used_overlay_bytes(), used0 + 16384);
    f.ok(op::SETATTR, w, &setattr_body(fattr::SIZE, 100, [(0, 0); 3], 0));
    assert_eq!(f.fs().used_overlay_bytes(), used0 + 100, "a shrink gives the capacity back");
    f.ok(op::SETATTR, w, &setattr_body(fattr::SIZE, 0, [(0, 0); 3], 0));
    assert_eq!(f.fs().used_overlay_bytes(), used0);
    f.release(op::RELEASE, w, wfh);
    f.ok(op::UNLINK, 1, &cstr(&[b"w"]));
    f.forget(op::FORGET, w, &1u64.to_le_bytes());
    assert_eq!((f.fs().used_overlay_bytes(), f.fs().overlay_inode_count()), (used0, count0));
    // Diff paths stop at MAX_DIFF_PATH_BYTES: 17 levels of 255-byte names.
    let level = [b'n'; 255];
    let mut nest = vec![1u64];
    for _ in 0..17 {
        let parent = *nest.last().unwrap();
        nest.push(u64_at(&f.ok(op::MKDIR, parent, &with(&MKDIR_0755, &[&level])), 0));
    }
    assert!(17 * 256 - 1 > MAX_DIFF_PATH_BYTES && 16 * 256 - 1 <= MAX_DIFF_PATH_BYTES);
    assert_eq!(f.fs().diff(), Err(ENAMETOOLONG));
    for k in (1..nest.len()).rev() {
        f.ok(op::RMDIR, nest[k - 1], &cstr(&[&level]));
        f.forget(op::FORGET, nest[k], &1u64.to_le_bytes());
    }
    assert_eq!((f.fs().used_overlay_bytes(), f.fs().overlay_inode_count()), (used0, count0), "all of it reclaimed");

    // SETATTR: *_NOW from the virtual wall clock, explicit times, mode keeps S_IFREG, size both ways.
    let t = |a: &[u8], at: usize| (u64_at(a, at), u32_at(a, 48 + (at - 24) / 2));
    let now = (1_700_000_000, 123_456_789);
    let a = f.ok(op::SETATTR, newtxt, &setattr_body(fattr::ATIME_NOW | fattr::MTIME_NOW, 0, [(0, 0); 3], 0))[16..].to_vec();
    assert_eq!([t(&a, 24), t(&a, 32), t(&a, 40)], [now, now, now], "atime, mtime, ctime in ns");
    let explicit = fattr::ATIME | fattr::MTIME | fattr::CTIME;
    f.ok(op::SETATTR, newtxt, &setattr_body(explicit, 0, [(100, 5), (200, 6), (300, 7)], 0));
    let a = f.attr(newtxt);
    assert_eq!([t(&a, 24), t(&a, 32), t(&a, 40)], [(100, 5), (200, 6), (300, 7)]);
    f.ok(op::SETATTR, newtxt, &setattr_body(fattr::MODE, 0, [(0, 0); 3], 0o040600));
    assert_eq!(u32_at(&f.attr(newtxt), 60), S_IFREG | 0o600, "FATTR_MODE keeps the file type");
    f.ok(op::SETATTR, newtxt, &setattr_body(fattr::SIZE, 100, [(0, 0); 3], 0));
    assert_eq!(f.read(newtxt, 0, 200), [&b"hello world"[..], &[0; 89]].concat(), "grown with zeros");
    f.ok(op::SETATTR, newtxt, &setattr_body(fattr::SIZE, 5, [(0, 0); 3], 0));
    assert_eq!((f.read(newtxt, 0, 200), t(&f.attr(newtxt), 32)), (b"hello".to_vec(), now), "shrunk; mtime stamped");
    assert_eq!(f.err(op::SETATTR, newtxt, &[0; 40]), EINVAL, "short fuse_setattr_in");
    f.release(op::RELEASE, newtxt, nfh);

    // SYMLINK / READLINK: opaque, never resolved.
    let ln = u64_at(&f.ok(op::SYMLINK, 1, &cstr(&[b"ln", b"../../etc/passwd"])), 0);
    assert_eq!((f.ok(op::READLINK, ln, &[]), u32_at(&f.attr(ln), 60)), (b"../../etc/passwd".to_vec(), S_IFLNK | 0o777));
    assert_eq!(f.err(op::SYMLINK, 1, &[cstr(&[b"ln2", b"t"]), b"x".to_vec()].concat()), EINVAL, "bytes after the target");
    // A base symlink, touched, unlinked and forgotten, held no charge and gives none back.
    let (used0, count0) = (f.fs().used_overlay_bytes(), f.fs().overlay_inode_count());
    let old = f.lookup(1, "old_link");
    f.ok(op::SETATTR, old, &setattr_body(fattr::MTIME, 0, [(0, 0), (5, 0), (0, 0)], 0));
    assert_eq!(f.fs().overlay_inode_count(), count0 + 1);
    f.ok(op::UNLINK, 1, &cstr(&[b"old_link"]));
    f.forget(op::FORGET, old, &1u64.to_le_bytes());
    let after = (f.fs().used_overlay_bytes(), f.fs().overlay_inode_count(), f.err(op::GETATTR, old, &[0; 16]));
    assert_eq!(after, (used0, count0, ENOENT));

    // RENAME / RENAME2.
    let (_, a_txt, afh) = f.create(1, "a.txt", O_EXCL);
    let (_, b_txt, bfh) = f.create(1, "b.txt", O_EXCL);
    f.write(a_txt, 0, b"AAA");
    f.write(b_txt, 0, b"BBB");
    let rename2 = |dir: u64, old: &[u8], new: &[u8], flags: u32| {
        let mut head = vec![0u8; 16];
        head[0..8].copy_from_slice(&dir.to_le_bytes());
        head[8..12].copy_from_slice(&flags.to_le_bytes());
        with(&head, &[old, new])
    };
    f.ok(op::RENAME, 1, &with(&1u64.to_le_bytes(), &[b"a.txt", b"b.txt"]));
    assert_eq!((u64_at(&f.ok(op::LOOKUP, 1, &cstr(&[b"a.txt"])), 0), f.lookup(1, "b.txt")), (0, a_txt), "atomic overwrite");
    assert_eq!((f.read(a_txt, 0, 9), f.read(b_txt, 0, 9)), (b"AAA".to_vec(), b"BBB".to_vec()), "the replaced file lives while open");
    assert_eq!(f.err(op::RENAME2, 1, &rename2(1, b"new.txt", b"b.txt", RENAME_NOREPLACE)), EEXIST);
    assert_eq!(f.err(op::RENAME2, 1, &rename2(1, b"b.txt", b"b.txt", RENAME_NOREPLACE)), EEXIST, "NOREPLACE onto itself");
    f.ok(op::RENAME2, 1, &rename2(1, b"b.txt", b"b.txt", 0));
    assert_eq!(f.err(op::RENAME2, 1, &rename2(1, b"new.txt", b"b.txt", RENAME_EXCHANGE)), EINVAL);
    assert_eq!(f.err(op::RENAME2, 1, &rename2(1, b"new.txt", b"zz", 4)), EINVAL, "unknown flag");
    assert_eq!(f.err(op::RENAME2, 1, &rename2(1, b"b.txt", b"src", 0)), EISDIR, "file over dir");
    assert_eq!(f.err(op::RENAME2, 1, &rename2(1, b"docs", b"README.md", 0)), ENOTDIR, "dir over file");
    f.ok(op::MKDIR, 1, &with(&MKDIR_0755, &[b"empty"]));
    assert_eq!(f.err(op::RENAME2, 1, &rename2(1, b"docs", b"src", 0)), ENOTEMPTY);
    f.ok(op::RENAME2, 1, &rename2(1, b"docs", b"empty", 0));
    let tools = f.lookup(1, "tools");
    let ta = f.lookup(tools, "a");
    let tb = f.lookup(ta, "b");
    let tc = f.lookup(tb, "c");
    assert_eq!(f.err(op::RENAME2, 1, &rename2(tc, b"tools", b"tools", 0)), EINVAL, "into its own deep descendant");
    assert_eq!(f.err(op::RENAME2, tools, &rename2(ta, b"a", b"self", 0)), EINVAL, "into itself");
    f.ok(op::RENAME2, tools, &rename2(src, b"a", b"moved_a", 0));

    // Handles: each request names a live handle of its kind on its own node (0: none), or EBADF.
    let dfh = f.opendir(1);
    let wrong = [
        f.err(op::RELEASE, a_txt, &fh_body(0)),
        f.err(op::RELEASE, a_txt, &fh_body(999_999)),
        f.err(op::RELEASE, a_txt, &fh_body(bfh)),
        f.err(op::RELEASEDIR, a_txt, &fh_body(afh)),
        f.err(op::RELEASE, 1, &fh_body(dfh)),
        f.err(op::RELEASEDIR, 1, &fh_body(0)),
        f.err(op::READ, a_txt, &io_body(bfh, 0, 9)),
        f.err(op::WRITE, b_txt, &[io_body(afh, 0, 3), b"xyz".to_vec()].concat()),
        f.err(op::FSYNC, a_txt, &fh_body(dfh)),
        f.err(op::FSYNCDIR, 1, &fh_body(afh)),
        f.err(op::READDIR, 1, &io_body(0, 0, 4096)),
        f.err(op::READDIRPLUS, 1, &io_body(afh, 0, 4096)),
    ];
    assert_eq!(wrong, [EBADF; 12]);
    assert_eq!((f.err(op::READ, a_txt, &io_body(afh, 0, 9)), f.err(op::FLUSH, a_txt, &fh_body(afh))), (0, 0));
    // The access mode: WRITE needs a handle opened for writing, READ one not write-only.
    let (ro, wo) = (f.open(lib, 0), f.open(lib, O_WRONLY));
    let one = |fh: u64| [io_body(fh, 0, 1), b"x".to_vec()].concat();
    let modes = [f.err(op::WRITE, lib, &one(0)), f.err(op::WRITE, lib, &one(ro)), f.err(op::READ, lib, &io_body(wo, 0, 9))];
    assert_eq!((modes, f.err(op::READ, lib, &io_body(ro, 0, 9))), ([EBADF; 3], 0), "fh 0 or O_RDONLY cannot write; O_WRONLY cannot read");
    assert_eq!(f.err(op::OPEN, lib, &[3, 0, 0, 0, 0, 0, 0, 0]), EINVAL, "access mode 3");
    f.release(op::RELEASE, lib, ro);
    f.release(op::RELEASE, lib, wo);

    // Directory cookies stay valid for the handle's life: the latest reply's,
    // a checkpoint's, or stepped to from the checkpoint below; one never issued is EINVAL.
    let expect: Vec<String> = f.fs().readdir_after(1, None, 1000).unwrap().into_iter().map(|e| e.name).collect();
    assert!(expect.windows(2).all(|w| w[0].as_bytes() < w[1].as_bytes()) && expect.len() > 10);
    let page = |f: &mut Fuse, fh: u64, cookie: u64| dirents(&f.ok(op::READDIR, 1, &io_body(fh, cookie, 100)), false);
    let dots = page(&mut f, dfh, 0);
    assert_eq!(dots, [(1, 1, ".".into()), (1, 2, "..".into())], "'.' and '..' at cookies 1 and 2");
    let first = page(&mut f, dfh, 2);
    let second = page(&mut f, dfh, first.last().unwrap().1);
    assert_eq!([names_of(&first), names_of(&second)].concat(), expect[..first.len() + second.len()]);
    let older = page(&mut f, dfh, first[0].1);
    assert_eq!(names_of(&older), expect[1..1 + older.len()], "an older cookie resumes after its own entry");
    // Checkpoints so far: 3 (the first run) and the older reply's first cookie.
    for cookie in [first.last().unwrap().1, second[1].1] {
        assert!(cookie > 3 && cookie < older[0].1);
        let (seek, k) = (page(&mut f, dfh, cookie), (cookie - 3 + 1) as usize);
        assert_eq!(names_of(&seek), expect[k..k + seek.len()], "cookie {cookie}: stepped on from the checkpoint at 3");
    }
    assert_eq!(f.err(op::READDIR, 1, &io_body(dfh, 999_999, 100)), EINVAL, "a cookie never issued");
    let other = f.opendir(1);
    assert_eq!(f.err(op::READDIR, 1, &io_body(other, first[1].1, 100)), EINVAL, "another handle's cookie");
    f.release(op::RELEASEDIR, 1, other);
    // No room for the next entry is an error, never an empty end of directory.
    assert_eq!(f.err(op::READDIR, 1, &io_body(dfh, first[0].1, 8)), EINVAL, "8 bytes asked");
    assert_eq!(f.sized(&fuse_req(op::READDIR, 949, 1, &io_body(dfh, first[0].1, 4096)), 16 + 8), (16, EIO), "an 8-byte buffer");
    let (written, err) = f.sized(&fuse_req(op::READDIRPLUS, 950, 1, &io_body(dfh, 0, 4096)), 16 + 200);
    assert_eq!((written, err), (16 + 160, 0), "a 200-byte buffer holds '.' alone");
    // The checkpoint round-trips into a fresh device bound to the workspace;
    // one that does not match the workspace is refused whole.
    let state = f.dev.device().snapshot_state().unwrap();
    assert!(state.open_files.len() == 3 && state.open_files.iter().any(|(_, h)| h.dir && h.marks.len() == 4 && h.batch.len() == 3));
    assert_eq!(f.dev.device().dir_cursor_count(), state.open_files.iter().map(|(_, h)| h.marks.len() + h.batch.len()).sum());
    let transport = f.dev.snapshot_transport().unwrap();
    let mut dst = f.fresh_device();
    let blank = (dst.snapshot_transport().unwrap(), dst.snapshot_state().unwrap());
    let file_at = state.open_files.iter().position(|(_, h)| !h.dir).unwrap();
    fn dir(s: &mut FuseServerState) -> &mut OpenHandle {
        s.open_files.iter_mut().find(|(_, h)| h.dir).map(|(_, h)| h).unwrap()
    }
    type Edit = fn(&mut FuseServerState, usize);
    let edits: [(&str, Edit); 13] = [
        ("a duplicate handle", |s, i| s.open_files.push(s.open_files[i].clone())),
        ("a file handle marked as a directory", |s, i| s.open_files[i].1.dir = true),
        ("an open the workspace does not have", |s, i| drop(s.open_files.remove(i))),
        ("handles while unmounted", |s, _| s.mounted = false),
        ("a handle at next_fh", |s, i| s.open_files[i].0 = s.next_fh),
        ("next_fh 0", |s, _| s.next_fh = 0),
        ("next_fh u64::MAX", |s, _| s.next_fh = u64::MAX),
        ("next_cookie u64::MAX", |s, i| s.open_files[i].1.next_cookie = u64::MAX),
        ("access mode 3", |s, i| s.open_files[i].1.access_mode = 3),
        ("a cursor on a cookie never issued", |s, _| dir(s).marks.push((999, 0, "x".into()))),
        ("cursors out of order", |s, _| dir(s).batch.push((3, "x".into()))),
        ("a cursor on a file handle", |s, i| s.open_files[i].1.batch.push((3, "x".into()))),
        ("an older protocol", |s, _| s.proto_minor = 30),
    ];
    for (what, edit) in edits {
        let mut bad = state.clone();
        edit(&mut bad, file_at);
        assert!(dst.restore_checkpoint(&transport, &bad, &f.ram).is_err(), "{what}");
        assert_eq!((dst.snapshot_transport().unwrap(), dst.snapshot_state().unwrap()), blank, "{what}: nothing installed");
    }
    dst.restore_checkpoint(&transport, &state, &f.ram).unwrap();
    f.dev = dst;
    assert_eq!(f.dev.device().snapshot_state().unwrap(), state, "round trip");
    f.release(op::RELEASEDIR, 1, dfh);
    assert_eq!((f.dev.device().dir_cursor_count(), f.err(op::READDIR, 1, &io_body(dfh, 0, 100))), (0, EBADF), "its cursors went with it");

    // READDIR / READDIRPLUS over small buffers: sorted, complete, references only for emitted entries.
    let handles = f.dev.device().open_handles();
    let (names, calls, up) = f.list(1, false, 100);
    assert_eq!((names.iter().map(|(_, n)| n.clone()).collect::<Vec<_>>(), up), (expect, 1), "the root's '..' is the root");
    assert!(calls > 5, "resumed across {calls} small replies");
    let before: Vec<u64> = names.iter().map(|(ino, _)| f.fs().lookup_count(*ino)).collect();
    let root_refs = f.fs().lookup_count(1);
    let fh = f.opendir(1);
    let first = dirents(&f.ok(op::READDIRPLUS, 1, &io_body(fh, 0, 720)), true);
    assert_eq!(first.len(), 4, "'.', '..' and two direntplus fit in 720 bytes");
    for (i, (ino, _)) in names.iter().enumerate().take(3) {
        assert_eq!(f.fs().lookup_count(*ino), before[i] + u64::from(i < 2), "entry {i}: a reference only when emitted");
    }
    f.release(op::RELEASEDIR, 1, fh);
    let (plus_names, _, _) = f.list(1, true, 400);
    assert_eq!(plus_names, names);
    for (i, (ino, _)) in names.iter().enumerate() {
        assert_eq!(f.fs().lookup_count(*ino), before[i] + 1 + u64::from(i < 2));
    }
    let (src_refs, ta_refs) = (f.fs().lookup_count(src), f.fs().lookup_count(ta));
    let (moved, _, up) = f.list(ta, true, 4096);
    let refs = (f.fs().lookup_count(1), f.fs().lookup_count(src), f.fs().lookup_count(ta));
    assert_eq!((moved.len(), up, refs), (1, src, (root_refs, src_refs, ta_refs)), "a moved dir's '..'; no reference for '.' or '..'");
    assert_eq!(f.dev.device().open_handles(), handles, "RELEASEDIR closed every directory handle");

    // FORGET reclaims an unlinked inode with its bytes and inode quota.
    let (bytes0, inodes0) = (f.fs().used_overlay_bytes(), f.fs().overlay_inode_count());
    let (_, t1, f1) = f.create(1, "tmp1", O_EXCL);
    f.write(t1, 0, &[1; 1000]);
    f.release(op::RELEASE, t1, f1);
    f.ok(op::UNLINK, 1, &cstr(&[b"tmp1"]));
    assert_eq!((u32_at(&f.attr(t1), 64), f.fs().used_overlay_bytes()), (0, bytes0 + 1000), "unlinked, still referenced");
    f.forget(op::FORGET, t1, &[1, 0, 0, 0]);
    assert_eq!(f.fs().lookup_count(t1), 1, "a 4-byte FORGET body is ignored");
    f.forget(op::FORGET, t1, &1u64.to_le_bytes());
    assert_eq!((f.fs().used_overlay_bytes(), f.fs().overlay_inode_count()), (bytes0, inodes0));
    assert_eq!(f.err(op::GETATTR, t1, &[0; 16]), ENOENT);
    // BATCH_FORGET, all or nothing: a count the body does not match forgets nothing.
    let mut batch = Vec::new();
    for name in ["tmp2", "tmp3"] {
        let (_, ino, fh) = f.create(1, name, O_EXCL);
        f.write(ino, 0, b"0123456789");
        f.release(op::RELEASE, ino, fh);
        f.ok(op::UNLINK, 1, &cstr(&[name.as_bytes()]));
        batch.extend_from_slice(&[ino.to_le_bytes(), 1u64.to_le_bytes()].concat());
    }
    let inos = [u64_at(&batch, 0), u64_at(&batch, 16)];
    let head = |count: u32| [count.to_le_bytes(), [0; 4]].concat();
    f.forget(op::BATCH_FORGET, 0, &[head(3), batch.clone()].concat());
    f.forget(op::BATCH_FORGET, 0, &[head(2), batch[..24].to_vec()].concat());
    assert_eq!((f.fs().lookup_count(inos[0]), f.fs().lookup_count(inos[1])), (1, 1), "nothing forgotten");
    f.forget(op::BATCH_FORGET, 0, &[head(2), batch].concat());
    assert_eq!((f.err(op::GETATTR, inos[0], &[0; 16]), f.err(op::GETATTR, inos[1], &[0; 16])), (ENOENT, ENOENT));
    assert_eq!((f.fs().used_overlay_bytes(), f.fs().overlay_inode_count()), (bytes0, inodes0));
    let readme_refs = f.fs().lookup_count(readme);
    f.forget(op::BATCH_FORGET, 0, &[head(1_000_000), readme.to_le_bytes().to_vec()].concat());
    f.forget(op::BATCH_FORGET, 0, &head(u32::MAX));
    f.forget(op::BATCH_FORGET, 0, &[0; 4]);
    assert_eq!(f.fs().lookup_count(readme), readme_refs, "a truncated forget is ignored");
    // One entry: the header, the count and the entry, 64 bytes, cost exactly chain_cost(64).
    f.lookup(1, "README.md");
    f.forget(op::BATCH_FORGET, 0, &[head(1), [readme.to_le_bytes(), 1u64.to_le_bytes()].concat()].concat());
    assert_eq!((f.cost, f.fs().lookup_count(readme)), (129, readme_refs), "a one-entry batch");
    // 5,001 real decrements over three unlinked files, interleaved: each step
    // forgets what the budget left over the completion pays for, charging
    // every whole 64 bytes as it goes, the chain in flight across polls; the
    // files are reclaimed only by the last entries, and no poll overspends.
    let mut doomed = [0u64; 3];
    for (k, ino) in doomed.iter_mut().enumerate() {
        let name = alloc::format!("doomed{k}");
        let (_, created, fh) = f.create(1, &name, O_EXCL);
        f.write(created, 0, b"bytes");
        f.release(op::RELEASE, created, fh);
        f.ok(op::UNLINK, 1, &cstr(&[name.as_bytes()]));
        for _ in 0..1666 {
            f.dev.device_mut().fs.add_lookup(created).unwrap();
        }
        *ino = created;
    }
    assert!(doomed.iter().all(|&d| f.fs().lookup_count(d) == 1667));
    let entries: Vec<u8> = (0..5001).flat_map(|i| [doomed[i % 3].to_le_bytes(), 1u64.to_le_bytes()].concat()).collect();
    f.post(0, &fuse_req(op::BATCH_FORGET, 990, 0, &[head(5001), entries].concat()), 0);
    let (mut polls, mut spent) = (0, 0);
    loop {
        let cost = f.poll(chain_cost(0) + 400);
        (polls, spent) = (polls + 1, spent + cost);
        if f.qs[0].pop_used(&f.ram).is_some() {
            break;
        }
        let left = f.fs().lookup_count(doomed[2]);
        assert!(f.dev.device().has_request_in_flight() && left > 0 && left < 1667, "poll {polls}: forgotten in part");
    }
    assert_eq!((polls, spent, f.dev.device().has_request_in_flight()), (4, chain_cost(48 + 5001 * 16), false));
    for d in doomed {
        assert_eq!(f.err(op::GETATTR, d, &[0; 16]), ENOENT, "reclaimed by its last decrement");
    }
    assert_eq!((f.fs().used_overlay_bytes(), f.fs().overlay_inode_count()), (bytes0, inodes0));
    // Open and unlinked: the data survives UNLINK and FORGET until RELEASE.
    let (_, keep, kfh) = f.create(1, "keep", O_EXCL);
    f.write(keep, 0, b"survive");
    f.ok(op::UNLINK, 1, &cstr(&[b"keep"]));
    f.forget(op::FORGET, keep, &1u64.to_le_bytes());
    assert_eq!((f.read(keep, 0, 64), u32_at(&f.attr(keep), 64)), (b"survive".to_vec(), 0));
    f.release(op::RELEASE, keep, kfh);
    assert_eq!(f.err(op::GETATTR, keep, &[0; 16]), ENOENT);
    // The file RENAME replaced goes the same way.
    f.release(op::RELEASE, b_txt, bfh);
    f.forget(op::FORGET, b_txt, &1u64.to_le_bytes());
    assert_eq!(f.err(op::GETATTR, b_txt, &[0; 16]), ENOENT);
    f.release(op::RELEASE, a_txt, afh);
    assert_eq!((f.fs().used_overlay_bytes(), f.fs().overlay_inode_count()), (bytes0 - 3, inodes0 - 1), "its 3 bytes and inode freed");

    // LINK / MKNOD are EPERM; LSEEK, xattrs, FALLOCATE and unknown opcodes ENOSYS.
    assert_eq!(f.err(op::LINK, 1, &with(&lib.to_le_bytes(), &[b"hard"])), EPERM);
    assert_eq!(f.err(op::MKNOD, 1, &with(&[0; 16], &[b"fifo"])), EPERM);
    for opcode in [op::LSEEK, op::GETXATTR, op::FALLOCATE, op::COPY_FILE_RANGE, op::STATX, 4242] {
        assert_eq!(f.err(opcode, lib, &[0; 64]), ENOSYS, "opcode {opcode}");
    }

    // The ReadOnlyVfs contract on the same overlay, with no FUSE references taken.
    let lib_refs = f.fs().lookup_count(lib);
    let mut fs = f.fs();
    let root = fs.getattr(1).unwrap();
    assert_eq!((root.kind, fs.lookup(src, "lib.rs").map(|m| (m.ino, m.size))), (VfsKind::Dir, Ok((lib, 16))));
    assert_eq!(fs.lookup(src, "..").unwrap(), root, "'..' of a subdirectory is its parent");
    assert_eq!(fs.lookup(1, "..").unwrap(), root, "the root's '..' is the root");
    assert_eq!(fs.lookup(ta, "..").unwrap(), fs.getattr(src).unwrap(), "a moved directory's '..' is its new parent");
    assert_eq!((fs.lookup(lib, ".."), fs.lookup(999_999, "..")), (Err(ENOTDIR), Err(ENOENT)));
    assert_eq!((fs.lookup(1, "victim.txt").map(|m| m.mtime_ns), fs.lookup(1, "nope")), (Ok(1_600_000_000_000_000_005), Err(ENOENT)));
    let names: Vec<String> = fs.readdir_after(src, Some("lib.rs"), 10).unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(names, ["main.rs", "moved_a"]);
    let mut buf = [0u8; 64];
    assert_eq!(fs.read_at(lib, 0, &mut buf), Ok(16));
    assert_eq!(&buf[..16], &files[1][..], "read_at loops across provider chunks");
    assert_eq!((fs.readlink(ln), fs.readlink(lib), fs.readlink(999_999)), (Ok("../../etc/passwd".into()), Err(EINVAL), Err(ENOENT)));
    assert_eq!(fs.lookup_count(lib), lib_refs, "ReadOnlyVfs lookups take no FUSE reference");

    // Changes for diff(): a replaced base symlink, a deleted file, a file and a directory chmod, a new dir.
    f.ok(op::UNLINK, 1, &cstr(&[b"link"]));
    f.ok(op::SYMLINK, 1, &cstr(&[b"link", b"src/main.rs"]));
    f.ok(op::UNLINK, 1, &cstr(&[b"victim.txt"]));
    let mode_sh = f.lookup(1, "mode.sh");
    f.ok(op::SETATTR, mode_sh, &setattr_body(fattr::MODE, 0, [(0, 0); 3], 0o755));
    f.ok(op::SETATTR, tools, &setattr_body(fattr::MODE, 0, [(0, 0); 3], 0o700));
    f.ok(op::MKDIR, 1, &with(&MKDIR_0755, &[b"newdir"]));
    assert_eq!(f.err(op::RMDIR, 1, &cstr(&[b"src"])), ENOTEMPTY);
    assert_eq!((f.err(op::RMDIR, 1, &cstr(&[b"README.md"])), f.err(op::UNLINK, 1, &cstr(&[b"src"]))), (ENOTDIR, EISDIR));
    // ACCESS for root: F/R/W always, X only with an execute bit on a file, other mask bits EINVAL.
    let acc = |mask: u32| [mask.to_le_bytes(), [0; 4]].concat();
    let access = [(readme, 0), (readme, 6), (readme, 1), (mode_sh, 1), (src, 1), (readme, 8)].map(|(ino, mask)| f.err(op::ACCESS, ino, &acc(mask)));
    assert_eq!(access, [0, 0, EACCES, 0, 0, EINVAL]);
    // Anyone else: the group bits for gid 0, else the other bits (every inode is root's).
    let mut as_user = |ino: u64, mask: u32, uid: u32, gid: u32| {
        let mut req = fuse_req(op::ACCESS, 960, ino, &acc(mask));
        req[24..32].copy_from_slice(&[uid.to_le_bytes(), gid.to_le_bytes()].concat());
        f.sized(&req, 4096).1
    };
    let users = [as_user(newtxt, 4, 1000, 1000), as_user(newtxt, 6, 0, 0), as_user(mode_sh, 5, 1000, 1000), as_user(mode_sh, 2, 1000, 0)];
    assert_eq!(users, [EACCES, 0, 0, EACCES], "0o600 to uid 1000, and to root; 0o755 r-x to others, no group write");
    f.ok(op::SETATTR, 1, &setattr_body(fattr::MODE, 0, [(0, 0); 3], 0o750));
    use OverlayDiffEntry::*;
    let s = String::from;
    let want = vec![
        DeletedFile { path: s("victim.txt"), base_sha256: sha(&files[5]) },
        DeletedDir { path: s("tools/a/b/c") },
        DeletedDir { path: s("tools/a/b") },
        DeletedDir { path: s("tools/a") },
        DeletedSymlink { path: s("old_link"), base_target: s("gone") },
        DeletedFile { path: s("docs/guide.md"), base_sha256: sha(&files[4]) },
        DeletedDir { path: s("docs") },
        ModeChanged { path: s(""), base_mode: 0o755, mode: 0o750, sha256: [0; 32] },
        ModifiedFile { path: s("README.md"), mode: 0o644, base_mode: 0o644, size: 13, base_sha256: sha(&files[0]), sha256: sha(b"# new readme\n") },
        AddedFile { path: s("b.txt"), mode: 0o644, size: 3, sha256: sha(b"AAA") },
        ModifiedFile { path: s("deep/dirty.txt"), mode: 0o644, base_mode: 0o644, size: 11, base_sha256: sha(b"dirty base\n"), sha256: sha(b"DIRTY base\n") },
        AddedDir { path: s("empty"), mode: 0o755 },
        AddedFile { path: s("empty/guide.md"), mode: 0o644, size: 6, sha256: sha(&files[4]) },
        ModifiedSymlink { path: s("link"), base_target: s("src/lib.rs"), target: s("src/main.rs") },
        AddedSymlink { path: s("ln"), target: s("../../etc/passwd") },
        ModeChanged { path: s("mode.sh"), base_mode: 0o644, mode: 0o755, sha256: sha(&files[6]) },
        AddedFile { path: s("new.txt"), mode: 0o600, size: 5, sha256: sha(b"hello") },
        AddedDir { path: s("newdir"), mode: 0o755 },
        AddedDir { path: s("src/moved_a"), mode: 0o755 },
        AddedDir { path: s("src/moved_a/b"), mode: 0o755 },
        AddedDir { path: s("src/moved_a/b/c"), mode: 0o755 },
        ModeChanged { path: s("tools"), base_mode: 0o755, mode: 0o700, sha256: [0; 32] },
    ];
    assert_eq!(f.fs().diff().unwrap(), want);
    untouched(&stats, "after diff()");
    assert_eq!((stats.hash_count(1), stats.read_count(0)), (0, 0), "read-only lib.rs never hashed, truncated README never read");

    // STATFS reports the real overlay budget; the byte and inode caps answer ENOSPC and audit.
    let st = f.ok(op::STATFS, 1, &[]);
    let (used, count) = (f.fs().used_overlay_bytes(), f.fs().overlay_inode_count());
    let free = ((64 * 1024 - used) / 4096) as u64;
    assert_eq!([u64_at(&st, 0), u64_at(&st, 8), u64_at(&st, 16), u64_at(&st, 24), u64_at(&st, 32)], [16, free, free, 48, 48 - count as u64]);
    assert_eq!((u32_at(&st, 40), u32_at(&st, 44)), (4096, 255));
    let (_, huge, hfh) = f.create(1, "huge", O_EXCL);
    assert_eq!(f.write(huge, 0, &vec![9; 70 * 1024]), ENOSPC);
    let quota_hit = |kind| Some(AuditEvent::FsQuotaHit { kind });
    assert_eq!(f.audit.pop(), quota_hit(quota::OVERLAY_BYTES));
    f.release(op::RELEASE, huge, hfh);
    let (mut made, mut q0) = (0, 0);
    loop {
        let (err, ino, fh) = f.create(1, &alloc::format!("q{made}"), O_EXCL);
        if err != 0 {
            assert_eq!(err, ENOSPC);
            break;
        }
        assert!(made < 48, "the inode cap holds");
        f.release(op::RELEASE, ino, fh);
        q0 = if made == 0 { ino } else { q0 };
        made += 1;
    }
    assert_eq!((f.fs().overlay_inode_count(), f.audit.pop()), (48, quota_hit(quota::OVERLAY_INODES)));
    assert!(made > 10, "{made} files fit");
    // At the cap, nothing may make one more inode persistent: no base entry
    // removed from an untouched directory, no base node renamed or chmodded.
    let gen = f.lookup(1, "gen");
    let sib = f.lookup(1, "sib.txt");
    let refused = [
        f.err(op::UNLINK, gen, &cstr(&[b"f00"])),
        f.err(op::RENAME, 1, &with(&1u64.to_le_bytes(), &[b"sib.txt", b"sib2.txt"])),
        f.err(op::SETATTR, sib, &setattr_body(fattr::MODE, 0, [(0, 0); 3], 0o600)),
        f.err(op::MKDIR, 1, &with(&MKDIR_0755, &[b"more"])),
    ];
    assert_eq!(refused, [ENOSPC; 4]);
    for _ in 0..4 {
        assert_eq!(f.audit.pop(), quota_hit(quota::OVERLAY_INODES));
    }
    // Removing an overlay file still works at the cap (the root never counts) and frees its inode.
    f.ok(op::UNLINK, 1, &cstr(&[b"q0"]));
    f.forget(op::FORGET, q0, &1u64.to_le_bytes());
    assert_eq!(f.fs().overlay_inode_count(), 47);
    let (err, last, lfh) = f.create(1, "q_last", O_EXCL);
    f.release(op::RELEASE, last, lfh);
    assert_eq!((err, f.fs().overlay_inode_count(), f.audit.pop()), (0, 48, None));
    // At the inode cap, every untouched base file still resolves: only overlay inodes count.
    for i in 0..GEN {
        let ino = f.lookup(gen, &alloc::format!("f{i:02}"));
        assert_eq!(u64_at(&f.attr(ino), 8), 1);
    }
    assert_eq!(f.fs().overlay_inode_count(), 48);
    let st = f.ok(op::STATFS, 1, &[]);
    assert_eq!(u64_at(&st, 32), 0, "no free overlay inodes");
    untouched(&stats, "after lookups at the inode cap");

    // DESTROY ends the session; rollback restores the clean base.
    f.ok(op::DESTROY, 1, &[]);
    assert!(!f.dev.device().is_mounted());
    assert_eq!(f.err(op::GETATTR, 1, &[0; 16]), EIO);
    let dirty = f.fs().snapshot_digest().unwrap();
    f.dev.rollback_workspace().unwrap();
    let in_memory = |files: &Vec<Vec<u8>>, id| Box::new(InMemoryBaseProvider::with_identity(files.clone(), id));
    let fresh = || CowOverlayFs::new(tree.clone(), in_memory(&files, ID), limits);
    let clean = fresh().snapshot_digest().unwrap();
    let fs = f.dev.fs_mut_unmounted().unwrap();
    assert_ne!(dirty, fs.snapshot_digest().unwrap());
    assert_eq!(fs.snapshot_digest().unwrap(), clean, "rolled back to the base, deterministically");
    assert_eq!((fs.used_overlay_bytes(), fs.overlay_inode_count(), fs.diff().unwrap()), (0, 0, vec![]));
    assert!(fs.lookup(1, "victim.txt").is_ok() && fs.lookup(1, "new.txt") == Err(ENOENT));
    let mut buf = [0u8; 16];
    assert_eq!(fs.read_at(readme, 0, &mut buf), Ok(9));
    assert_eq!(&buf[..9], &files[0][..]);
    fs.write(readme, 0, b"x", 0).unwrap();
    assert_ne!(fs.snapshot_digest().unwrap(), clean);
    untouched(&stats, "after rollback");
    // The digest binds the base metadata, the provider's identity (never a
    // hash of the bodies: `new` hashes nothing) and the limits.
    let mut other_tree = tree.clone();
    other_tree.entries.insert("extra".into(), BaseMetaEntry::Dir { mode: 0o755, mtime_s: 0, mtime_ns: 0 });
    let (lazy, lazy2) = (InMemoryBaseProvider::new(files.clone()), InMemoryBaseProvider::new(files.clone()));
    let lazy_stats = lazy.stats();
    let mut others = [
        CowOverlayFs::new(other_tree, in_memory(&files, ID), limits),
        CowOverlayFs::new(tree.clone(), in_memory(&files, [0x43; 32]), limits),
        CowOverlayFs::new(tree.clone(), Box::new(EmptyBaseProvider), limits),
        CowOverlayFs::new(tree.clone(), in_memory(&files, ID), OverlayLimits { max_overlay_inodes: 49, ..limits }),
        CowOverlayFs::new(tree.clone(), Box::new(Fixed([1; 32])), limits),
        CowOverlayFs::new(tree.clone(), Box::new(Fixed([2; 32])), limits),
        CowOverlayFs::new(tree.clone(), Box::new(lazy), limits),
        CowOverlayFs::new(tree.clone(), Box::new(lazy2), limits),
    ];
    let digests: Vec<[u8; 32]> = others.iter_mut().map(|o| o.process_local_digest()).collect();
    for (i, d) in digests.iter().enumerate() {
        assert_ne!(*d, clean, "variant {i}");
        assert!(digests[..i].iter().all(|o| o != d), "variant {i} is unique");
    }
    // Only a durable identity gets a snapshot digest: `InMemoryBaseProvider::new`
    // is refused, `with_identity` and a provider of its own are not.
    let durable: Vec<bool> = others.iter_mut().map(|o| o.snapshot_digest().is_ok()).collect();
    assert_eq!(durable, [true, true, true, true, true, true, false, false]);
    assert_eq!(others[6].snapshot_digest(), Err(SoftVmError::InvalidSnapshot("base provider lacks durable identity")));
    assert_eq!(others[4].snapshot_digest(), Ok(digests[4]), "the same digest where the identity is durable");
    assert_eq!(lazy_stats.total_reads() + lazy_stats.total_hashes(), 0, "InMemoryBaseProvider::new hashes nothing");
    assert!(others[0].base_digest() != fresh().base_digest() && others[1].base_digest() == fresh().base_digest());
    f.post(1, &fuse_req(op::GETATTR, 980, 1, &[0; 16]), 4096);
    assert!(f.dev.set_fs(fresh()).is_err() && f.dev.fs_mut_unmounted().is_err(), "refused while a notify waits");
    f.poll(u64::MAX);
    assert_eq!(f.qs[1].pop_used(&f.ram).map(|(_, len)| len), Some(16), "GETATTR without a session: EIO");
    f.dev.set_fs(fresh()).unwrap();
    assert_eq!(f.fs().snapshot_digest(), Ok(clean), "a new workspace once unmounted");

    // A service with less than one chain's cost pops, probes and charges
    // nothing and keeps the notify; an exact budget is spent to the unit.
    let body: Vec<u8> = (0..150_000u32).map(|i| (i % 251) as u8).collect();
    let mut one = BTreeMap::new();
    one.insert(String::from("m.bin"), BaseMetaEntry::File { base_id: 0, len: 150_000, mode: 0o644, mtime_s: 0, mtime_ns: 0 });
    let provider = Box::new(InMemoryBaseProvider::with_identity(vec![body.clone()], ID));
    let mut g = Fuse::new(CowOverlayFs::new(BaseMetaTree { entries: one }, provider, OverlayLimits::default()), 0);
    g.mount();
    g.post(1, &fuse_req(op::GETATTR, 970, 1, &[0; 16]), 4096);
    for budget in [1, chain_cost(0) - 1] {
        assert_eq!((g.poll(budget), g.dev.has_pending_notify(), g.qs[1].pop_used(&g.ram)), (0, true, None), "budget {budget}");
    }
    let exact = chain_cost(56 + 16 + 104);
    assert_eq!((g.poll(exact), g.qs[1].pop_used(&g.ram).is_some(), g.dev.has_pending_notify()), (exact, true, true), "nothing left to probe with");
    assert_eq!((g.poll(chain_cost(0)), g.dev.has_pending_notify()), (0, false), "a probe finds the queues empty");
    // A resize runs in steps across polls, each charged as it runs and none
    // past the budget, its chain in flight meanwhile: moving a 150,000-byte
    // base body into the overlay, and zeroing 100,000 bytes before a WRITE past EOF.
    let m = g.lookup(1, "m.bin");
    g.open(m, O_RDWR);
    let (_, z, _) = g.create(1, "z", O_EXCL);
    for (ino, offset, units) in [(m, 100, 150_000u64.div_ceil(64)), (z, 100_000, 100_000u64.div_ceil(64))] {
        g.unique += 1;
        let req = fuse_req(op::WRITE, g.unique, ino, &[io_body(g.fhs[&ino], offset, 10), b"0123456789".to_vec()].concat());
        g.post(1, &req, 4096);
        let (mut polls, mut spent) = (0, 0);
        loop {
            let cost = g.poll(chain_cost(0) + 300);
            assert!(cost <= chain_cost(0) + 300, "inode {ino}, poll {polls}: spent {cost}");
            (polls, spent) = (polls + 1, spent + cost);
            if g.qs[1].pop_used(&g.ram).is_some() {
                break;
            }
            assert!(g.dev.device().has_request_in_flight() && g.dev.has_pending_notify(), "inode {ino}, poll {polls}: in flight");
        }
        // The steps, then the chain: the request (80 + 10), the reply (16 + 8) and the 10-byte copy.
        assert_eq!((spent, polls as u64), (units + chain_cost(90 + 24 + 10), units.div_ceil(300)), "inode {ino}");
        assert!(!g.dev.device().has_request_in_flight());
    }
    let mut want = body;
    want[100..110].copy_from_slice(b"0123456789");
    assert_eq!([g.read(m, 0, FS_MAX_IO), g.read(m, u64::from(FS_MAX_IO), FS_MAX_IO)].concat(), want, "materialized and written");
    assert_eq!(g.read(z, 99_990, 100), [&[0; 10][..], b"0123456789"].concat(), "zero-filled up to the write");
}

/// A provider that only names its content version.
struct Fixed([u8; 32]);

impl BaseContentProvider for Fixed {
    fn read_range(&mut self, _: u32, _: u64, _: &mut [u8]) -> Result<usize, i32> {
        Err(EIO)
    }
    fn sha256(&mut self, _: u32) -> Result<[u8; 32], i32> {
        Err(EIO)
    }
    fn identity_hash(&self) -> [u8; 32] {
        self.0
    }
}
