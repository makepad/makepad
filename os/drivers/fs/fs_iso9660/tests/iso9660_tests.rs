use fs_common::cache::{BlockCache, MemBlockReader};
use fs_common::path::resolve_path;
use fs_common::{FileKind, FsError, FsKind, ReadOnlyFs};
use fs_iso9660::Iso9660Fs;

const B: usize = 2048;
const ROOT: usize = 22;
const JROOT: usize = 25;
const CONT: usize = 35;
const UNICODE: &str = "日本語-𐐷-long name.txt";

fn both16(b: &mut [u8], at: usize, n: u16) {
    b[at..at + 2].copy_from_slice(&n.to_le_bytes());
    b[at + 2..at + 4].copy_from_slice(&n.to_be_bytes());
}
fn both32(b: &mut [u8], at: usize, n: u32) {
    b[at..at + 4].copy_from_slice(&n.to_le_bytes());
    b[at + 4..at + 8].copy_from_slice(&n.to_be_bytes());
}
fn record(id: &[u8], extent: usize, size: usize, flags: u8, system: &[u8]) -> Vec<u8> {
    let extra = 33 + id.len() + usize::from(id.len() % 2 == 0);
    let len = (extra + system.len()).next_multiple_of(2);
    let mut b = vec![0; len];
    b[0] = u8::try_from(len).unwrap();
    both32(&mut b, 2, extent as u32);
    both32(&mut b, 10, size as u32);
    b[18..25].copy_from_slice(&[126, 1, 1, 0, 0, 0, 0]);
    b[25] = flags;
    both16(&mut b, 28, 1);
    b[32] = id.len() as u8;
    b[33..33 + id.len()].copy_from_slice(id);
    b[extra..extra + system.len()].copy_from_slice(system);
    b
}

fn descriptor(img: &mut [u8], index: usize, ty: u8, root: usize, root_len: usize) {
    let blocks = (img.len() / B) as u32;
    let d = &mut img[index * B..(index + 1) * B];
    d[0] = ty;
    d[1..6].copy_from_slice(b"CD001");
    d[6] = 1;
    if ty != 1 && ty != 2 {
        return;
    }
    d[40..72].fill(b' ');
    d[40..44].copy_from_slice(b"DISC");
    if ty == 2 {
        d[88..91].copy_from_slice(b"%/E");
        d[40..72].fill(0);
        let label = wide("日本");
        d[40..40 + label.len()].copy_from_slice(&label);
    }
    both32(d, 80, blocks);
    both16(d, 120, 1);
    both16(d, 124, 1);
    both16(d, 128, B as u16);
    d[156..190].copy_from_slice(&record(&[0], root, root_len, 2, &[]));
    d[881] = 1;
}
fn put(img: &mut [u8], pos: &mut usize, bytes: &[u8]) {
    img[*pos..*pos + bytes.len()].copy_from_slice(bytes);
    *pos += bytes.len();
}
fn wide(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

fn field(tag: &[u8; 2], payload: &[u8]) -> Vec<u8> {
    let mut b = vec![tag[0], tag[1], (4 + payload.len()) as u8, 1];
    b.extend_from_slice(payload);
    b
}
fn px(mode: u32) -> Vec<u8> {
    let mut p = [0; 40];
    for (i, n) in [mode, 2, 1200, 1300, 9].into_iter().enumerate() {
        both32(&mut p, i * 8, n);
    }
    field(b"PX", &p)
}
fn ce(block: usize, off: usize, len: usize) -> Vec<u8> {
    let mut p = [0; 24];
    both32(&mut p, 0, block as u32);
    both32(&mut p, 8, off as u32);
    both32(&mut p, 16, len as u32);
    field(b"CE", &p)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tree {
    Plain,
    Joliet,
    Ridge,
}

struct Fixture {
    img: Vec<u8>,
    link: usize,
    file: usize,
}

fn image(tree: Tree) -> Fixture {
    let mut img = vec![0; 40 * B];
    let mut link = 0;
    let root_len = if tree == Tree::Ridge { 2 * B } else { B };
    descriptor(&mut img, 16, 1, ROOT, root_len);
    let mut pos = ROOT * B;
    let sp = if tree == Tree::Ridge { field(b"SP", &[0xbe, 0xef, 2]) } else { Vec::new() };
    put(&mut img, &mut pos, &record(&[0], ROOT, root_len, 2, &sp));
    put(&mut img, &mut pos, &record(&[1], ROOT, root_len, 2, &[]));
    let mut file = pos;
    if tree == Tree::Ridge {
        // Prefix covered by SP's skip count in every non-root system use area.
        let mut sys = vec![0, 0];
        sys.extend(px(0o120777));
        sys.extend(field(b"NM", b"\x00link"));
        sys.extend(field(b"SL", b"\x01\x08\x00\x02\x00\x04\x00\x01\x03mul"));
        sys.extend(field(b"SL", b"\x00\x00\x06tifile"));
        link = pos;
        put(&mut img, &mut pos, &record(b"LINK.;1", 0, 0, 0, &sys));
        file = pos;
        let mut sys = vec![0, 0];
        sys.extend(px(0o100640));
        sys.extend(field(b"TF", &[2, 126, 1, 2, 0, 0, 0, 4]));
        sys.extend(field(b"NM", b"\x01multi"));
        let rest = field(b"NM", b"\x00file");
        sys.extend(ce(CONT, 12, rest.len()));
        put(&mut img, &mut pos, &record(b"DATA.;1", 31, B, 0x80, &sys));
        pos = (ROOT + 1) * B;
        put(&mut img, &mut pos, &record(b"DATA.;1", 33, 4, 0, &[]));
        put(&mut img, &mut (CONT * B + 12), &rest);
        img[31 * B..32 * B].fill(0x55);
        img[33 * B..33 * B + 4].copy_from_slice(b"tail");
    } else {
        put(&mut img, &mut pos, &record(b"FILE.TXT;1", 30, 5, 0, &[]));
        img[30 * B..30 * B + 5].copy_from_slice(b"plain");
    }
    if tree != Tree::Plain {
        descriptor(&mut img, 17, 2, JROOT, B);
        descriptor(&mut img, 18, 255, 0, 0);
        let mut jp = JROOT * B;
        put(&mut img, &mut jp, &record(&[0], JROOT, B, 2, &[]));
        put(&mut img, &mut jp, &record(&[1], JROOT, B, 2, &[]));
        put(&mut img, &mut jp, &record(&wide("資料"), JROOT + 1, B, 2, &[]));
        let mut sub = (JROOT + 1) * B;
        put(&mut img, &mut sub, &record(&[0], JROOT + 1, B, 2, &[]));
        put(&mut img, &mut sub, &record(&[1], JROOT, B, 2, &[]));
        put(&mut img, &mut sub, &record(&wide(&(UNICODE.to_owned() + ";1")), 34, 5, 0, &[]));
        img[34 * B..34 * B + 5].copy_from_slice(b"hello");
    } else {
        descriptor(&mut img, 17, 255, 0, 0);
    }
    Fixture { img, link, file }
}

fn mount(img: Vec<u8>) -> Result<Iso9660Fs<MemBlockReader>, FsError> {
    Iso9660Fs::mount(BlockCache::new(MemBlockReader::new(img, 512)?, 65536)?)
}

#[test]
fn iso9660_pvd_joliet_utf16be_and_rock_ridge_ok() {
    for tree in [Tree::Plain, Tree::Joliet, Tree::Ridge] {
        let mut fs = mount(image(tree).img).unwrap();
        let root = fs.root_ino();
        let stat = fs.statfs().unwrap();
        assert_eq!(stat.kind, FsKind::Iso9660);
        assert!(stat.read_only);
        assert_eq!((stat.block_size, stat.total_blocks), (2048, 40));
        let mut entries = Vec::new();
        let mut cursor = 0;
        while cursor != u64::MAX {
            cursor = fs.read_dir(root, cursor, 1, &mut entries).unwrap();
        }
        let names = entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>();
        let (file, data) = match tree {
            Tree::Plain => {
                assert_eq!(names, ["FILE.TXT"]);
                assert_eq!(stat.label, "DISC");
                (fs.lookup(root, "FILE.TXT").unwrap(), b"plain".to_vec())
            }
            Tree::Joliet => {
                assert_eq!(names, ["資料"]);
                assert_eq!(stat.label, "日本");
                let dir = fs.lookup(root, "資料").unwrap();
                assert_eq!(dir.kind, FileKind::Dir);
                let mut nested = Vec::new();
                fs.read_dir(dir.ino, 0, 8, &mut nested).unwrap();
                assert_eq!(nested.len(), 1);
                assert_eq!(nested[0].name, UNICODE);
                (resolve_path(&mut fs, &format!("/資料/{UNICODE}"), true).unwrap(), b"hello".to_vec())
            }
            Tree::Ridge => {
                assert_eq!(names, ["link", "multifile"]);
                assert_eq!(stat.label, "DISC");
                let sl = fs.lookup(root, "link").unwrap();
                assert_eq!(sl.kind, FileKind::Symlink);
                let mut target = Vec::new();
                fs.read_link(sl.ino, &mut target).unwrap();
                assert_eq!(target, b"/./../multifile");
                assert_eq!(sl.size, target.len() as u64);
                let f = fs.lookup(root, "multifile").unwrap();
                assert_eq!(resolve_path(&mut fs, "link", true).unwrap(), f);
                assert_eq!((f.mode, f.nlink, f.uid, f.gid), (0o100640, 2, 1200, 1300));
                assert_eq!(f.mtime_sec, 1767308400);
                let mut data = vec![0x55; B];
                data.extend_from_slice(b"tail");
                (f, data)
            }
        };
        assert_eq!(fs.stat(file.ino).unwrap(), file);
        let h = fs.open_file(file.ino).unwrap();
        let mut got = vec![0xee; data.len() + 1];
        assert_eq!(fs.read_file(h, 0, &mut got), Ok(data.len()));
        assert_eq!(&got[..data.len()], data);
        assert_eq!(got[data.len()], 0xee);
        if tree == Tree::Ridge {
            let mut seam = [0; 5];
            assert_eq!(fs.read_file(h, (B - 2) as u64, &mut seam), Ok(5));
            assert_eq!(seam, [0x55, 0x55, b't', b'a', b'i']);
        }
        assert_eq!(fs.read_file(h, u64::MAX, &mut got), Ok(0));
        fs.close_file(h);
        assert_eq!(fs.read_file(h, 0, &mut got), Err(FsError::InvalidArg));
    }
}

#[test]
fn iso9660_hostile_corrupt_fuzz_regressions() {
    let Fixture { mut img, file, .. } = image(Tree::Ridge);
    let pos =
        img[file..file + img[file] as usize].windows(4).position(|w| w == b"CE\x1c\x01").unwrap() + file;
    let cycle = ce(CONT, 12, 28);
    img[pos..pos + 28].copy_from_slice(&cycle);
    img[CONT * B + 12..CONT * B + 40].copy_from_slice(&cycle);
    let mut fs = mount(img).unwrap();
    assert_eq!(fs.lookup(fs.root_ino(), "multifile"), Err(FsError::Corrupt));
    for case in 0..3 {
        let Fixture { mut img, file, .. } = image(Tree::Plain);
        match case {
            0 => img[file] = 1,
            1 => img[file] = 32,
            _ => img[file + 32] = 255,
        }
        let mut fs = mount(img).unwrap();
        assert_eq!(fs.read_dir(fs.root_ino(), 0, 8, &mut Vec::new()), Err(FsError::Corrupt));
    }
    let mut img = image(Tree::Plain).img;
    img.resize(82 * B, 0);
    for sector in 17..82 {
        descriptor(&mut img, sector, 0, 0, 0);
    }
    descriptor(&mut img, 81, 255, 0, 0);
    assert!(matches!(mount(img), Err(FsError::Corrupt)));
    for (tag, len) in [(b"SL", 6), (b"NM", 4)] {
        let Fixture { mut img, link, .. } = image(Tree::Ridge);
        let pos = link + img[link..link + img[link] as usize].windows(2).position(|w| w == tag).unwrap();
        img[pos + 2] = len;
        let mut fs = mount(img).unwrap();
        assert_eq!(fs.lookup(fs.root_ino(), "link"), Err(FsError::Corrupt));
    }

    let seed = image(Tree::Ridge);
    let mut state = 0x9efd910au32;
    for i in 0..256 {
        let mut img = seed.img.clone();
        let (start, len) = [
            (16 * B, 191),
            (ROOT * B, 50),
            (seed.file, usize::from(img[seed.file])),
            (seed.link, usize::from(img[seed.link])),
            (CONT * B + 12, 16),
            ((ROOT + 1) * B, 44),
            (17 * B, 191),
            (18 * B, 8),
        ][i % 8];
        for _ in 0..6 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            img[start + (state as usize >> 8) % len] ^= (state >> 24) as u8 | 1;
        }
        if let Ok(mut fs) = mount(img) {
            let mut entries = Vec::new();
            let _ = fs.read_dir(fs.root_ino(), 0, 16, &mut entries);
            let _ = resolve_path(&mut fs, "link", true);
            for e in entries {
                let _ = fs.stat(e.ino);
                let _ = fs.read_link(e.ino, &mut Vec::new());
                if let Ok(h) = fs.open_file(e.ino) {
                    let _ = fs.read_file(h, 0, &mut [0; 16]);
                    fs.close_file(h);
                }
            }
        }
    }
}

#[test]
fn sandbox_source_scan_clean() {
    use makepad_os_core::driver::{
        parse_driver_manifest, verify_driver_safety, DriverExecutionMode, HardwareMatch, SandboxPolicy,
    };
    let manifest = parse_driver_manifest(include_str!("../driver.toml"), "/drivers/fs_iso9660").unwrap();
    assert_eq!(manifest.name, "fs_iso9660");
    assert!(!manifest.allow_unsafe);
    assert!(manifest.load_stage.on_hotplug());
    for kind in ["iso9660"] {
        assert!(manifest.matches_device(&HardwareMatch::FsKind(kind.into())));
    }
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|item| {
            let path = item.unwrap().path();
            (path.file_name().unwrap().to_str().unwrap().to_owned(), std::fs::read(path).unwrap())
        })
        .collect();
    let sources: Vec<_> = files.iter().map(|(name, bytes)| (name.as_str(), bytes.as_slice())).collect();
    assert_eq!(
        verify_driver_safety(SandboxPolicy::EnforceSafe, &manifest, &sources),
        Ok(DriverExecutionMode::SandboxedSafe)
    );
}
