//! Host tests for the read-only NTFS driver over NTFS images synthesized in memory.
//!
//! One builder writes a 1 MiB volume (512 B sectors, 4 KiB clusters, 1 KiB MFT records with
//! USA fixups, 4 KiB `INDX` blocks): `$MFT` in two runs, `$Volume`, a root directory whose
//! `$I30` B-tree has two `$INDEX_ALLOCATION` levels, `$Bitmap`, `$UpCase` and files that cover
//! resident, fragmented, sparse, partly initialized, compressed, encrypted and
//! `$ATTRIBUTE_LIST`-split data.

use fs_common::cache::{BlockCache, MemBlockReader};
use fs_common::{FileKind, FsError, FsKind, ReadOnlyFs};
use fs_ntfs::attr::{decode_runs, scan_attrs, DataRun};
use fs_ntfs::mft::apply_fixups;
use fs_ntfs::NtfsFs;

type Fs = NtfsFs<MemBlockReader>;

const SS: usize = 512;
const CS: usize = 4096;
const RS: usize = 1024;
const CLUSTERS: usize = 256;
const TOTAL_CLUSTERS: u64 = (CLUSTERS as u64 * 8 - 1) / 8;
/// `$MFT` lives in two non-contiguous runs: records 0..32 and 32..128.
const MFT_RUNS: [(u64, u64); 2] = [(4, 8), (40, 24)];
const UNIX_2026: i64 = 1_767_225_600;
const T2026: u64 = (UNIX_2026 as u64 + 11_644_473_600) * 10_000_000;
const ROOT: u64 = 5;
const DIR_FLAG: u32 = 0x1000_0000;
const GEN_FILES: usize = 69;
const BIG_SIZE: usize = 60_000;
const INNER: &[u8] = b"inner file behind a non-resident attribute list\n";

fn w16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn w32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn w64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}
fn al8(n: usize) -> usize {
    (n + 7) & !7
}
fn units(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}
fn utf16(s: &str) -> Vec<u8> {
    units(s).iter().flat_map(|u| u.to_le_bytes()).collect()
}
fn mref(rec: u64) -> u64 {
    rec | (1 << 48)
}
/// The image's `$UpCase` rule: ASCII, Latin-1 and Cyrillic (the driver's built-in fallback
/// lacks Cyrillic, so Cyrillic case-folding proves the on-disk table is used).
fn up(u: u16) -> u16 {
    match u {
        0x61..=0x7A => u - 0x20,
        0xE0..=0xFE if u != 0xF7 => u - 0x20,
        0x430..=0x44F => u - 0x20,
        0x450..=0x45F => u - 0x50,
        _ => u,
    }
}
fn pat(seed: u32, len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i as u32).wrapping_mul(31).wrapping_add(seed * 17).wrapping_add((i >> 12) as u32)) as u8).collect()
}

// ---------------------------------------------------------------------------------------------
// Attribute and index encoders
// ---------------------------------------------------------------------------------------------

fn res(ty: u32, name: &str, flags: u16, val: &[u8]) -> Vec<u8> {
    let nm = utf16(name);
    let voff = al8(0x18 + nm.len());
    let len = al8(voff + val.len());
    let mut a = vec![0u8; len];
    w32(&mut a, 0, ty);
    w32(&mut a, 4, len as u32);
    a[9] = (nm.len() / 2) as u8;
    w16(&mut a, 0x0A, 0x18);
    w16(&mut a, 0x0C, flags);
    w32(&mut a, 0x10, val.len() as u32);
    w16(&mut a, 0x14, voff as u16);
    a[0x18..0x18 + nm.len()].copy_from_slice(&nm);
    a[voff..voff + val.len()].copy_from_slice(val);
    a
}

fn min_unsigned(v: u64) -> Vec<u8> {
    let n = (8 - v.leading_zeros() as usize / 8).max(1);
    v.to_le_bytes()[..n].to_vec()
}

fn min_signed(v: i64) -> Vec<u8> {
    let n = (1..8).find(|&n| v >= -(1i64 << (8 * n - 1)) && v < (1i64 << (8 * n - 1))).unwrap_or(8);
    v.to_le_bytes()[..n].to_vec()
}

/// Encodes mapping pairs for `(cluster_len, absolute lcn or None for sparse)` runs.
fn mapping(runs: &[(u64, Option<u64>)]) -> Vec<u8> {
    let (mut out, mut prev) = (Vec::new(), 0i64);
    for &(len, lcn) in runs {
        let lb = min_unsigned(len);
        let ob = match lcn {
            None => Vec::new(),
            Some(l) => {
                let d = min_signed(l as i64 - prev);
                prev = l as i64;
                d
            }
        };
        out.push(((ob.len() as u8) << 4) | lb.len() as u8);
        out.extend(lb);
        out.extend(ob);
    }
    out.push(0);
    out
}

#[allow(clippy::too_many_arguments)]
fn nonres(ty: u32, name: &str, flags: u16, lowest: u64, runs: &[(u64, Option<u64>)], alloc: u64, size: u64, init: u64) -> Vec<u8> {
    let mp = mapping(runs);
    let clusters: u64 = runs.iter().map(|r| r.0).sum();
    let nm = utf16(name);
    let mpoff = al8(0x40 + nm.len());
    let len = al8(mpoff + mp.len());
    let mut a = vec![0u8; len];
    w32(&mut a, 0, ty);
    w32(&mut a, 4, len as u32);
    a[8] = 1;
    a[9] = (nm.len() / 2) as u8;
    w16(&mut a, 0x0A, 0x40);
    w16(&mut a, 0x0C, flags);
    w64(&mut a, 0x10, lowest);
    w64(&mut a, 0x18, lowest + clusters - 1);
    w16(&mut a, 0x20, mpoff as u16);
    w64(&mut a, 0x28, alloc);
    w64(&mut a, 0x30, size);
    w64(&mut a, 0x38, init);
    a[0x40..0x40 + nm.len()].copy_from_slice(&nm);
    a[mpoff..mpoff + mp.len()].copy_from_slice(&mp);
    a
}

fn si(file_attrs: u32) -> Vec<u8> {
    let mut v = vec![0u8; 0x48];
    for o in [0, 8, 0x10, 0x18] {
        w64(&mut v, o, T2026);
    }
    w32(&mut v, 0x20, file_attrs);
    res(0x10, "", 0, &v)
}

fn fname(parent: u64, name: &str, ns: u8, file_attrs: u32, size: u64) -> Vec<u8> {
    let nm = utf16(name);
    let mut v = vec![0u8; 0x42 + nm.len()];
    w64(&mut v, 0, mref(parent));
    for o in [8, 0x10, 0x18, 0x20] {
        w64(&mut v, o, T2026);
    }
    w64(&mut v, 0x28, (size + CS as u64 - 1) / CS as u64 * CS as u64);
    w64(&mut v, 0x30, size);
    w32(&mut v, 0x38, file_attrs);
    v[0x40] = (nm.len() / 2) as u8;
    v[0x41] = ns;
    v[0x42..].copy_from_slice(&nm);
    v
}

fn al_entry(ty: u32, lowest: u64, rec: u64) -> Vec<u8> {
    let mut e = vec![0u8; 32];
    w32(&mut e, 0, ty);
    w16(&mut e, 4, 32);
    e[7] = 0x1A;
    w64(&mut e, 8, lowest);
    w64(&mut e, 0x10, mref(rec));
    e
}

fn ientry(mref_v: u64, key: &[u8], child: Option<u64>) -> Vec<u8> {
    let len = al8(16 + key.len()) + if child.is_some() { 8 } else { 0 };
    let mut e = vec![0u8; len];
    w64(&mut e, 0, mref_v);
    w16(&mut e, 8, len as u16);
    w16(&mut e, 10, key.len() as u16);
    w16(&mut e, 12, u16::from(child.is_some()));
    e[16..16 + key.len()].copy_from_slice(key);
    if let Some(v) = child {
        w64(&mut e, len - 8, v);
    }
    e
}

fn iend(child: Option<u64>) -> Vec<u8> {
    let len = if child.is_some() { 24 } else { 16 };
    let mut e = vec![0u8; len];
    w16(&mut e, 8, len as u16);
    w16(&mut e, 12, 2 | u16::from(child.is_some()));
    if let Some(v) = child {
        w64(&mut e, 16, v);
    }
    e
}

fn has_child(entries: &[Vec<u8>]) -> u8 {
    u8::from(entries.iter().any(|e| e[12] & 1 != 0))
}

fn iroot(entries: &[Vec<u8>]) -> Vec<u8> {
    let sum: usize = entries.iter().map(|e| e.len()).sum();
    let mut v = vec![0u8; 32 + sum];
    w32(&mut v, 0, 0x30);
    w32(&mut v, 4, 1);
    w32(&mut v, 8, CS as u32);
    v[12] = 1;
    w32(&mut v, 16, 16);
    w32(&mut v, 20, (16 + sum) as u32);
    w32(&mut v, 24, (16 + sum) as u32);
    v[28] = has_child(entries);
    let mut p = 32;
    for e in entries {
        v[p..p + e.len()].copy_from_slice(e);
        p += e.len();
    }
    v
}

/// Writes the USN into every 512 B stride end of a record, saving the bytes in the USA.
fn protect(b: &mut [u8], usa: usize) {
    let n = b.len() / SS + 1;
    w16(b, usa, 0x0007);
    for i in 1..n {
        let t = i * SS - 2;
        let (x, y) = (b[t], b[t + 1]);
        b[usa + 2 * i] = x;
        b[usa + 2 * i + 1] = y;
        b[t] = 0x07;
        b[t + 1] = 0x00;
    }
}

// ---------------------------------------------------------------------------------------------
// Volume builder
// ---------------------------------------------------------------------------------------------

struct Ent {
    rec: u64,
    key: Vec<u8>,
    name: Vec<u16>,
}

fn ent(rec: u64, parent: u64, name: &str, ns: u8, attrs: u32, size: u64) -> Ent {
    Ent { rec, key: fname(parent, name, ns, attrs, size), name: units(name) }
}

#[derive(Clone, Copy, Default)]
struct Opts {
    /// Points every leaf's end entry back at the internal node (VCN 0): a B-tree cycle.
    cycle: bool,
    /// Overrides the record `big.bin`'s `$ATTRIBUTE_LIST` names for its second extent.
    list_target: Option<u64>,
}

struct Img {
    d: Vec<u8>,
    next: u64,
    used: Vec<bool>,
    fix: Vec<(usize, usize, usize)>,
    root_ix: (u64, u64),
}

impl Img {
    fn new() -> Self {
        let mut img = Img { d: vec![0u8; CLUSTERS * CS], next: 64, used: vec![false; CLUSTERS], fix: Vec::new(), root_ix: (0, 0) };
        img.mark(0, 1);
        img.mark(2, 1);
        for (lcn, len) in MFT_RUNS {
            img.mark(lcn, len);
        }
        let d = &mut img.d;
        d[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
        d[3..11].copy_from_slice(b"NTFS    ");
        w16(d, 0x0B, SS as u16);
        d[0x0D] = (CS / SS) as u8;
        d[0x15] = 0xF8;
        w64(d, 0x28, CLUSTERS as u64 * 8 - 1);
        w64(d, 0x30, MFT_RUNS[0].0);
        w64(d, 0x38, 2);
        d[0x40] = 0xF6; // -10: 1024 B records
        d[0x44] = 1; // 1 cluster per index block
        w64(d, 0x48, 0x1234_5678_9ABC_DEF0);
        d[510] = 0x55;
        d[511] = 0xAA;
        img
    }

    fn mark(&mut self, lcn: u64, n: u64) {
        for c in lcn..lcn + n {
            self.used[c as usize] = true;
        }
    }

    fn alloc(&mut self, n: u64) -> u64 {
        let l = self.next;
        self.next += n;
        self.mark(l, n);
        l
    }

    fn put(&mut self, lcn: u64, data: &[u8]) {
        let o = lcn as usize * CS;
        self.d[o..o + data.len()].copy_from_slice(data);
    }

    fn free(&self) -> u64 {
        TOTAL_CLUSTERS - self.used[..TOTAL_CLUSTERS as usize].iter().filter(|&&u| u).count() as u64
    }

    fn rec_off(rec: u64) -> usize {
        let b = rec as usize * RS;
        let mut vcn = (b / CS) as u64;
        for (lcn, len) in MFT_RUNS {
            if vcn < len {
                return (lcn + vcn) as usize * CS + b % CS;
            }
            vcn -= len;
        }
        panic!("record {rec} is outside the MFT");
    }

    fn record(&mut self, rec: u64, dir: bool, base: u64, attrs: &[Vec<u8>]) {
        let o = Self::rec_off(rec);
        let r = &mut self.d[o..o + RS];
        r[0..4].copy_from_slice(b"FILE");
        w16(r, 4, 0x30);
        w16(r, 6, (RS / SS + 1) as u16);
        w16(r, 0x10, 1);
        w16(r, 0x12, 1);
        w16(r, 0x14, 0x38);
        w16(r, 0x16, 1 | if dir { 2 } else { 0 });
        let mut p = 0x38;
        for a in attrs {
            r[p..p + a.len()].copy_from_slice(a);
            p += a.len();
        }
        w32(r, p, 0xFFFF_FFFF);
        p += 8;
        assert!(p <= RS, "record {rec} overflows");
        w32(r, 0x18, p as u32);
        w32(r, 0x1C, RS as u32);
        w64(r, 0x20, base);
        w32(r, 0x2C, rec as u32);
        self.fix.push((o, RS, 0x30));
    }

    fn indx(&mut self, lcn: u64, vcn: u64, entries: &[Vec<u8>]) {
        let o = lcn as usize * CS;
        let sum: usize = entries.iter().map(|e| e.len()).sum();
        assert!(0x40 + sum <= CS, "index block overflows");
        let b = &mut self.d[o..o + CS];
        b[0..4].copy_from_slice(b"INDX");
        w16(b, 4, 0x28);
        w16(b, 6, (CS / SS + 1) as u16);
        w64(b, 0x10, vcn);
        w32(b, 0x18, 0x28);
        w32(b, 0x1C, (0x28 + sum) as u32);
        w32(b, 0x20, (CS - 0x18) as u32);
        b[0x24] = has_child(entries);
        let mut p = 0x40;
        for e in entries {
            b[p..p + e.len()].copy_from_slice(e);
            p += e.len();
        }
        self.fix.push((o, CS, 0x28));
    }

    /// Small directories keep every entry in `$INDEX_ROOT`. Larger ones get a two-level
    /// `$INDEX_ALLOCATION`: root -> internal node (VCN 0) -> leaves (VCN 1..), each leaf
    /// holding `leaf_cap` entries and separated by one separator entry in the internal node.
    fn dir_attrs(&mut self, mut ents: Vec<Ent>, leaf_cap: usize, cycle: bool) -> Vec<Vec<u8>> {
        ents.sort_by(|a, b| {
            let ua: Vec<u16> = a.name.iter().map(|&u| up(u)).collect();
            let ub: Vec<u16> = b.name.iter().map(|&u| up(u)).collect();
            (ua, &a.name).cmp(&(ub, &b.name))
        });
        let e = |x: &Ent, c| ientry(mref(x.rec), &x.key, c);
        if ents.len() <= leaf_cap {
            let mut list: Vec<Vec<u8>> = ents.iter().map(|x| e(x, None)).collect();
            list.push(iend(None));
            return vec![res(0x90, "$I30", 0, &iroot(&list))];
        }
        let (mut leaves, mut seps) = (Vec::new(), Vec::new());
        let mut it = ents.iter();
        loop {
            leaves.push(it.by_ref().take(leaf_cap).collect::<Vec<&Ent>>());
            match it.next() {
                Some(s) => seps.push(s),
                None => break,
            }
        }
        let n = leaves.len() as u64 + 1;
        let lcn = self.alloc(n);
        self.root_ix = (lcn, n);
        let mut internal: Vec<Vec<u8>> = seps.iter().enumerate().map(|(i, s)| e(s, Some(i as u64 + 1))).collect();
        internal.push(iend(Some(leaves.len() as u64)));
        self.indx(lcn, 0, &internal);
        for (i, leaf) in leaves.iter().enumerate() {
            let mut list: Vec<Vec<u8>> = leaf.iter().map(|x| e(x, None)).collect();
            list.push(iend(if cycle { Some(0) } else { None }));
            self.indx(lcn + 1 + i as u64, 1 + i as u64, &list);
        }
        let bytes = n * CS as u64;
        vec![res(0x90, "$I30", 0, &iroot(&[iend(Some(0))])), nonres(0xA0, "$I30", 0, 0, &[(n, Some(lcn))], bytes, bytes, bytes)]
    }

    fn finish(mut self) -> Vec<u8> {
        for &(o, len, usa) in &self.fix {
            protect(&mut self.d[o..o + len], usa);
        }
        self.d
    }
}

fn gen_name(i: usize) -> String {
    format!("file_{i:02}_Long Name.txt")
}

fn frag_data() -> Vec<u8> {
    pat(1, 5 * CS - 123)
}
fn sparse_data() -> Vec<u8> {
    let mut v = pat(2, 4 * CS);
    v[CS..3 * CS].fill(0);
    v
}
fn tail_data() -> Vec<u8> {
    let mut v = pat(3, 8000);
    v[3000..].fill(0);
    v
}

/// Builds the full test volume (USA fixups are applied by `Img::finish`).
fn build(o: Opts) -> Img {
    let mut img = Img::new();
    let mut root: Vec<Ent> = Vec::new();
    let file = |img: &mut Img, root: &mut Vec<Ent>, rec: u64, name: &str, attrs: u32, size: u64, data: Vec<u8>| {
        img.record(rec, false, 0, &[si(attrs), res(0x30, "", 0, &fname(ROOT, name, 3, attrs, size)), data]);
        root.push(ent(rec, ROOT, name, 3, attrs, size));
    };

    // $MFT (two runs), $Volume, $UpCase.
    let mft_bytes = 32 * CS as u64;
    let mft_runs: Vec<(u64, Option<u64>)> = MFT_RUNS.iter().map(|&(l, n)| (n, Some(l))).collect();
    img.record(0, false, 0, &[si(6), res(0x30, "", 0, &fname(ROOT, "$MFT", 3, 6, mft_bytes)), nonres(0x80, "", 0, 0, &mft_runs, mft_bytes, mft_bytes, mft_bytes)]);
    img.record(3, false, 0, &[si(6), res(0x30, "", 0, &fname(ROOT, "$Volume", 3, 6, 0)), res(0x60, "", 0, &utf16("MAKEPAD_NTFS"))]);
    let upcase: Vec<u8> = (0..=u16::MAX).flat_map(|u| up(u).to_le_bytes()).collect();
    let up_lcn = img.alloc(32);
    img.put(up_lcn, &upcase);
    let ub = upcase.len() as u64;
    img.record(10, false, 0, &[si(6), res(0x30, "", 0, &fname(ROOT, "$UpCase", 3, 6, ub)), nonres(0x80, "", 0, 0, &[(32, Some(up_lcn))], ub, ub, ub)]);
    for (rec, name, attrs) in [(0, "$MFT", 6), (3, "$Volume", 6), (6, "$Bitmap", 6), (10, "$UpCase", 6), (5, ".", DIR_FLAG | 6)] {
        root.push(ent(rec, ROOT, name, 3, attrs, 0));
    }

    // Resident, fragmented (-16 then +6 cluster deltas), sparse and partly initialized files.
    file(&mut img, &mut root, 24, "small.txt", 0x20, 13, res(0x80, "", 0, b"Hello, NTFS!\n"));
    let frag = frag_data();
    for (lcn, chunk) in [30u64, 31, 14, 20, 21].into_iter().zip(frag.chunks(CS)) {
        img.mark(lcn, 1);
        img.put(lcn, chunk);
    }
    let fl = frag.len() as u64;
    file(&mut img, &mut root, 25, "frag.bin", 0x20, fl, nonres(0x80, "", 0, 0, &[(2, Some(30)), (1, Some(14)), (2, Some(20))], 5 * CS as u64, fl, fl));
    let sparse = sparse_data();
    img.mark(16, 2);
    img.put(16, &sparse[..CS]);
    img.put(17, &sparse[3 * CS..]);
    let sl = sparse.len() as u64;
    file(&mut img, &mut root, 26, "sparse.bin", 0x220, sl, nonres(0x80, "", 0x8000, 0, &[(1, Some(16)), (2, None), (1, Some(17))], sl, sl, sl));
    img.mark(18, 2);
    img.put(18, &[0xAB; 2 * CS]); // stale bytes past initialized_size must never leak
    img.put(18, &pat(3, 3000));
    file(&mut img, &mut root, 27, "tail.bin", 0x20, 8000, nonres(0x80, "", 0, 0, &[(2, Some(18))], 2 * CS as u64, 8000, 3000));

    // Compressed and encrypted streams: listed and stat-able, never opened.
    img.mark(22, 1);
    file(&mut img, &mut root, 28, "comp.bin", 0x820, 100, nonres(0x80, "", 0x0001, 0, &[(1, Some(22))], CS as u64, 100, 100));
    file(&mut img, &mut root, 29, "enc.bin", 0x4020, 32, res(0x80, "", 0x4000, &[0x5A; 32]));

    // docs/inner.txt: a non-resident $ATTRIBUTE_LIST naming extension record 33 for $DATA.
    let docs = img.dir_attrs(vec![ent(31, 30, "inner.txt", 3, 0x20, INNER.len() as u64)], 12, false);
    img.record(30, true, 0, &[vec![si(0x10), res(0x30, "", 0, &fname(ROOT, "docs", 3, DIR_FLAG, 0))], docs].concat());
    root.push(ent(30, ROOT, "docs", 3, DIR_FLAG, 0));
    let list: Vec<u8> = [al_entry(0x10, 0, 31), al_entry(0x30, 0, 31), al_entry(0x80, 0, 33)].concat();
    let al_lcn = img.alloc(1);
    img.put(al_lcn, &list);
    let ll = list.len() as u64;
    img.record(31, false, 0, &[si(0x20), res(0x30, "", 0, &fname(30, "inner.txt", 3, 0x20, INNER.len() as u64)), nonres(0x20, "", 0, 0, &[(1, Some(al_lcn))], CS as u64, ll, ll)]);
    img.record(33, false, mref(31), &[res(0x80, "", 0, INNER)]);

    file(&mut img, &mut root, 34, "привет.txt", 0x20, 7, res(0x80, "", 0, b"privet\n"));
    file(&mut img, &mut root, 35, "Ärger.txt", 0x20, 7, res(0x80, "", 0, b"aerger\n"));

    // deep: a 40-block chain of index nodes (deeper than MAX_BTREE_DEPTH).
    let chain = 40u64;
    let deep_lcn = img.alloc(chain);
    for i in 0..chain {
        img.indx(deep_lcn + i, i, &[iend(if i + 1 < chain { Some(i + 1) } else { None })]);
    }
    let cb = chain * CS as u64;
    img.record(36, true, 0, &[si(0x10), res(0x30, "", 0, &fname(ROOT, "deep", 3, DIR_FLAG, 0)), res(0x90, "$I30", 0, &iroot(&[iend(Some(0))])), nonres(0xA0, "$I30", 0, 0, &[(chain, Some(deep_lcn))], cb, cb, cb)]);
    root.push(ent(36, ROOT, "deep", 3, DIR_FLAG, 0));

    // big.bin (record 40, in the second $MFT run): $DATA split over base record 40 and
    // extension record 41 through a resident $ATTRIBUTE_LIST.
    let big = pat(4, BIG_SIZE);
    let a = img.alloc(8);
    img.alloc(1);
    let b = img.alloc(8);
    img.put(a, &big[..8 * CS]);
    img.put(b, &big[8 * CS..]);
    let list = [al_entry(0x10, 0, 40), al_entry(0x30, 0, 40), al_entry(0x80, 0, 40), al_entry(0x80, 8, o.list_target.unwrap_or(41))].concat();
    let bs = BIG_SIZE as u64;
    img.record(40, false, 0, &[si(0x20), res(0x30, "", 0, &fname(ROOT, "big.bin", 3, 0x20, bs)), res(0x20, "", 0, &list), nonres(0x80, "", 0, 0, &[(8, Some(a))], 16 * CS as u64, bs, bs)]);
    img.record(41, false, mref(40), &[nonres(0x80, "", 0, 8, &[(8, Some(b))], 0, 0, 0)]);
    root.push(ent(40, ROOT, "big.bin", 3, 0x20, bs));

    // Generated files; every even one has a Win32 name plus a separate DOS 8.3 alias.
    for i in 0..GEN_FILES {
        let rec = 42 + i as u64;
        let body = format!("gen {i}\n").into_bytes();
        let size = body.len() as u64;
        let long = gen_name(i);
        if i % 2 == 0 {
            let dos = format!("F{i:02}~1.TXT");
            img.record(rec, false, 0, &[si(0x20), res(0x30, "", 0, &fname(ROOT, &long, 1, 0x20, size)), res(0x30, "", 0, &fname(ROOT, &dos, 2, 0x20, size)), res(0x80, "", 0, &body)]);
            root.push(ent(rec, ROOT, &long, 1, 0x20, size));
            root.push(ent(rec, ROOT, &dos, 2, 0x20, size));
        } else {
            file(&mut img, &mut root, rec, &long, 0x20, size, res(0x80, "", 0, &body));
        }
    }

    let ix = img.dir_attrs(root, 12, o.cycle);
    img.record(ROOT, true, 0, &[vec![si(0x16), res(0x30, "", 0, &fname(ROOT, ".", 3, DIR_FLAG | 0x16, 0))], ix].concat());

    let mut bitmap = vec![0u8; (TOTAL_CLUSTERS as usize).div_ceil(8)];
    for c in 0..TOTAL_CLUSTERS as usize {
        if img.used[c] {
            bitmap[c / 8] |= 1 << (c % 8);
        }
    }
    img.record(6, false, 0, &[si(6), res(0x30, "", 0, &fname(ROOT, "$Bitmap", 3, 6, bitmap.len() as u64)), res(0x80, "", 0, &bitmap)]);
    img
}

fn mount(d: Vec<u8>) -> Result<Fs, FsError> {
    Fs::mount(BlockCache::with_default_size(MemBlockReader::new(d, SS as u32)?)?)
}

fn image(o: Opts) -> Vec<u8> {
    build(o).finish()
}

/// Reads a whole file in odd-sized chunks (crossing cluster and run edges).
fn read_all(fs: &mut Fs, ino: u64) -> Result<Vec<u8>, FsError> {
    let h = fs.open_file(ino)?;
    let (mut out, mut buf) = (Vec::new(), vec![0u8; 3000]);
    let r = loop {
        match fs.read_file(h, out.len() as u64, &mut buf) {
            Ok(0) => break Ok(out),
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) => break Err(e),
        }
    };
    fs.close_file(h);
    r
}

fn pread(fs: &mut Fs, ino: u64, off: u64, len: usize) -> Vec<u8> {
    let h = fs.open_file(ino).unwrap();
    let mut buf = vec![0u8; len];
    let n = fs.read_file(h, off, &mut buf).unwrap();
    fs.close_file(h);
    buf.truncate(n);
    buf
}

fn list(fs: &mut Fs, dir: u64, page: usize) -> Result<Vec<(String, u64, FileKind)>, FsError> {
    let (mut out, mut cur) = (Vec::new(), 0u64);
    while cur != u64::MAX {
        let mut v = Vec::new();
        cur = fs.read_dir(dir, cur, page, &mut v)?;
        out.extend(v.into_iter().map(|e| (e.name, e.ino, e.kind)));
    }
    Ok(out)
}

#[test]
fn ntfs_resident_nonresident_sparse_and_initialized_size_ok() {
    let img = build(Opts::default());
    let free = img.free();
    let mut fs = mount(img.finish()).unwrap();
    assert_eq!(fs.kind(), FsKind::Ntfs);
    let root = fs.stat(ROOT).unwrap();
    assert_eq!((root.kind, root.mode & 0o170_000), (FileKind::Dir, 0o040_000), "root is a directory");

    let small = fs.lookup(ROOT, "small.txt").unwrap();
    assert_eq!((small.ino, small.size, small.kind), (24, 13, FileKind::Regular), "resident file stat");
    assert_eq!((small.mtime_sec, small.atime_sec, small.ctime_sec), (UNIX_2026, UNIX_2026, UNIX_2026), "timestamps");
    assert_eq!(read_all(&mut fs, 24).unwrap(), b"Hello, NTFS!\n", "resident data");
    assert!(pread(&mut fs, 24, 13, 8).is_empty(), "read at EOF returns 0");

    let frag = fs.lookup(ROOT, "frag.bin").unwrap();
    assert_eq!(frag.size, frag_data().len() as u64);
    assert_eq!(frag.blocks_512, 5 * CS as u64 / 512, "blocks from allocated_size");
    assert_eq!(read_all(&mut fs, 25).unwrap(), frag_data(), "fragmented runs with negative and positive deltas");
    let whole = pread(&mut fs, 25, 0, 64 * 1024);
    assert_eq!(whole, frag_data(), "single large read streams past the cache");
    assert_eq!(pread(&mut fs, 25, 2 * CS as u64 - 10, 4200), frag_data()[2 * CS - 10..2 * CS + 4190], "pread across runs");

    assert_eq!(read_all(&mut fs, 26).unwrap(), sparse_data(), "sparse run reads as zeros");
    assert_eq!(pread(&mut fs, 26, CS as u64 - 4, 8), sparse_data()[CS - 4..CS + 4], "pread into a hole");
    assert_eq!(read_all(&mut fs, 27).unwrap(), tail_data(), "initialized_size tail zero-filled");
    assert_eq!(pread(&mut fs, 27, 2990, 20), tail_data()[2990..3010], "pread across initialized_size");

    let vfs = fs.statfs().unwrap();
    assert_eq!(vfs.label, "MAKEPAD_NTFS", "volume label");
    assert_eq!((vfs.block_size, vfs.total_blocks, vfs.free_blocks), (CS as u64, TOTAL_CLUSTERS, free), "geometry and $Bitmap free count");
    assert_eq!((vfs.kind, vfs.read_only, vfs.total_inodes), (FsKind::Ntfs, true, 128));
}

#[test]
fn ntfs_btree_index_allocation_and_dos_dedup_ok() {
    let mut fs = mount(image(Opts::default())).unwrap();
    let names = list(&mut fs, ROOT, 7).unwrap();
    let mut expected: Vec<String> = ["small.txt", "frag.bin", "sparse.bin", "tail.bin", "comp.bin", "enc.bin", "docs", "привет.txt", "Ärger.txt", "deep", "big.bin"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    expected.extend((0..GEN_FILES).map(gen_name));
    let mut got: Vec<String> = names.iter().map(|n| n.0.clone()).collect();
    assert_eq!(got.len(), 80, "exactly 80 entries: no DOS duplicates, no system files");
    got.sort();
    expected.sort();
    assert_eq!(got, expected, "entry names");
    for (name, ino, kind) in &names {
        let want = if name == "docs" || name == "deep" { FileKind::Dir } else { FileKind::Regular };
        assert_eq!(*kind, want, "kind of {name}");
        assert_eq!(fs.lookup(ROOT, name).unwrap().ino, *ino, "B-tree lookup of {name}");
    }

    // A cursor stays valid after another directory was read in between.
    let mut first = Vec::new();
    let cursor = fs.read_dir(ROOT, 0, 7, &mut first).unwrap();
    assert_eq!(list(&mut fs, 30, 4).unwrap().iter().map(|e| e.0.as_str()).collect::<Vec<_>>(), ["inner.txt"]);
    let mut second = Vec::new();
    fs.read_dir(ROOT, cursor, 7, &mut second).unwrap();
    let page2: Vec<&str> = second.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(page2, names[7..14].iter().map(|e| e.0.as_str()).collect::<Vec<_>>(), "resumed cursor");

    let ino7 = fs.lookup(ROOT, "file_07_Long Name.txt").unwrap().ino;
    assert_eq!(fs.lookup(ROOT, "FILE_07_LONG NAME.TXT").unwrap().ino, ino7, "case-insensitive lookup");
    let ino8 = fs.lookup(ROOT, &gen_name(8)).unwrap().ino;
    assert_eq!(fs.lookup(ROOT, "f08~1.txt").unwrap().ino, ino8, "DOS alias resolves to the same record");
    assert_eq!(fs.lookup(ROOT, "ПРИВЕТ.TXT").unwrap().ino, 34, "Cyrillic folding through $UpCase");
    assert_eq!(fs.lookup(ROOT, "äRGER.TXT").unwrap().ino, 35, "Latin-1 folding");
    assert_eq!(fs.lookup(ROOT, "nope.txt").err(), Some(FsError::NotFound));
    assert_eq!(fs.lookup(24, "x").err(), Some(FsError::NotADir));
    assert_eq!(read_all(&mut fs, ino7).unwrap(), b"gen 7\n");
}

#[test]
fn ntfs_attribute_list_and_fragmented_mft_ok() {
    assert!(Img::rec_off(40) >= MFT_RUNS[1].0 as usize * CS, "record 40 lives in the second $MFT run");
    let mut fs = mount(image(Opts::default())).unwrap();
    let big = fs.lookup(ROOT, "big.bin").unwrap();
    assert_eq!((big.ino, big.size), (40, BIG_SIZE as u64));
    let data = read_all(&mut fs, 40).unwrap();
    assert!(data == pat(4, BIG_SIZE), "both $DATA extents read in order");
    assert_eq!(pread(&mut fs, 40, 8 * CS as u64 - 10, 20), pat(4, BIG_SIZE)[8 * CS - 10..8 * CS + 10], "read across the extents");
    let inner = fs.lookup(30, "inner.txt").unwrap();
    assert_eq!(inner.size, INNER.len() as u64);
    assert_eq!(read_all(&mut fs, inner.ino).unwrap(), INNER, "non-resident $ATTRIBUTE_LIST");
    let last = fs.lookup(ROOT, &gen_name(GEN_FILES - 1)).unwrap();
    assert_eq!(last.ino, 42 + GEN_FILES as u64 - 1);
    assert_eq!(read_all(&mut fs, last.ino).unwrap(), format!("gen {}\n", GEN_FILES - 1).as_bytes());
    assert_eq!(fs.stat(41).err(), Some(FsError::NotFound), "extension records are not files");
}

#[test]
fn ntfs_compressed_encrypted_bitlocker_graceful_unsupported() {
    let mut d = image(Opts::default());
    d[3..11].copy_from_slice(b"-FVE-FS-");
    assert_eq!(mount(d).err(), Some(FsError::Unsupported), "BitLocker volume");

    let mut fs = mount(image(Opts::default())).unwrap();
    let names: Vec<String> = list(&mut fs, ROOT, 16).unwrap().into_iter().map(|e| e.0).collect();
    for (name, ino, size) in [("comp.bin", 28, 100), ("enc.bin", 29, 32)] {
        assert!(names.iter().any(|n| n == name), "{name} is listed");
        let st = fs.lookup(ROOT, name).unwrap();
        assert_eq!((st.ino, st.size), (ino, size), "{name} stat");
        assert_eq!(fs.open_file(ino).err(), Some(FsError::Unsupported), "{name} open");
    }
    assert_eq!(fs.open_file(ROOT).err(), Some(FsError::IsADir));
    assert_eq!(fs.read_link(24, &mut Vec::new()).err(), Some(FsError::InvalidArg));
    assert_eq!(fs.read_file(999, 0, &mut [0u8; 4]).err(), Some(FsError::InvalidArg));
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

/// Walks a (possibly corrupt) volume within a fixed budget; any panic fails the test.
fn walk(fs: &mut Fs, ino: u64, depth: u32, budget: &mut u32) {
    let mut cur = 0u64;
    while *budget > 0 {
        *budget -= 1;
        let mut out = Vec::new();
        let next = match fs.read_dir(ino, cur, 8, &mut out) {
            Ok(n) => n,
            Err(_) => return,
        };
        for e in out {
            let _ = fs.stat(e.ino);
            let _ = fs.lookup(ino, &e.name);
            if e.kind == FileKind::Dir {
                if depth < 3 {
                    walk(fs, e.ino, depth + 1, budget);
                }
            } else if let Ok(h) = fs.open_file(e.ino) {
                let (mut buf, mut off) = (vec![0u8; 8192], 0u64);
                while off < 32 * 1024 {
                    match fs.read_file(h, off, &mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => off += n as u64,
                    }
                }
                fs.close_file(h);
            }
        }
        if next == u64::MAX || next == cur {
            return;
        }
        cur = next;
    }
}

#[test]
fn ntfs_hostile_corrupt_fuzz_regressions() {
    // (a) USN mismatch in a FILE record and in an INDX block.
    let img = build(Opts::default());
    let (ix_lcn, ix_n) = img.root_ix;
    let mut d = img.finish();
    d[Img::rec_off(24) + 510] ^= 0xFF;
    d[ix_lcn as usize * CS + 1022] ^= 0x55;
    let mut fs = mount(d).unwrap();
    assert_eq!(fs.stat(24).err(), Some(FsError::Corrupt), "FILE USN mismatch");
    assert_eq!(list(&mut fs, ROOT, 16).err(), Some(FsError::Corrupt), "INDX USN mismatch");
    let mut rec = vec![0u8; RS];
    rec[0..4].copy_from_slice(b"FILE");
    w16(&mut rec, 4, 0x30);
    w16(&mut rec, 6, 3);
    protect(&mut rec, 0x30);
    assert_eq!(apply_fixups(&mut rec.clone(), b"FILE", 42), Ok(()));
    assert_eq!(apply_fixups(&mut rec.clone(), b"INDX", 40), Err(FsError::Corrupt), "magic");
    w16(&mut rec, 6, 4);
    assert_eq!(apply_fixups(&mut rec.clone(), b"FILE", 42), Err(FsError::Corrupt), "usa_count");

    // (b) $ATTRIBUTE_LIST naming the base itself, or a record whose base is another file.
    let mut fs = mount(image(Opts { list_target: Some(40), ..Opts::default() })).unwrap();
    assert_eq!(fs.stat(40).unwrap().size, BIG_SIZE as u64, "self-reference is skipped");
    assert_eq!(read_all(&mut fs, 40).err(), Some(FsError::Corrupt), "missing extent is not invented");
    let mut fs = mount(image(Opts { list_target: Some(24), ..Opts::default() })).unwrap();
    assert_eq!(fs.stat(40).err(), Some(FsError::Corrupt), "foreign extension record");

    // (c) B-tree cycle (leaf -> VCN 0) and a chain deeper than 32 levels.
    let mut fs = mount(image(Opts { cycle: true, ..Opts::default() })).unwrap();
    assert_eq!(list(&mut fs, ROOT, 16).err(), Some(FsError::Corrupt), "read_dir cycle");
    assert_eq!(fs.lookup(ROOT, "\u{FFEE}").err(), Some(FsError::Corrupt), "lookup cycle");
    let mut fs = mount(image(Opts::default())).unwrap();
    assert_eq!(fs.lookup(36, "x").err(), Some(FsError::Corrupt), "lookup depth cap");
    assert_eq!(list(&mut fs, 36, 16).err(), Some(FsError::Corrupt), "read_dir depth cap");

    // (d) Mapping pairs: underflow, oversized fields, zero length, past the volume.
    let mut runs: Vec<DataRun> = Vec::new();
    for bad in [&[0x11u8, 0x01, 0x80, 0][..], &[0x0F, 0], &[0xF1, 0x01, 0], &[0x11, 0x00, 0x05, 0], &[0x11, 0x10, 0xF8, 0], &[0x21, 0x02, 0xFF, 0x00, 0]] {
        runs.clear();
        assert_eq!(decode_runs(bad, 0, 256, &mut runs), Err(FsError::Corrupt), "runs {bad:02x?}");
    }
    runs.clear();
    assert_eq!(decode_runs(&[0x11, 0x02, 0x20, 0x01, 0x03, 0x11, 0x01, 0xF0, 0], 0, 256, &mut runs), Ok(6));
    let want = [DataRun { vcn: 0, len: 2, lcn: Some(0x20) }, DataRun { vcn: 2, len: 3, lcn: None }, DataRun { vcn: 5, len: 1, lcn: Some(0x10) }];
    assert_eq!(runs, want, "positive, sparse and negative runs");

    // (e) Attribute length 0 or unaligned.
    for len in [0u32, 0x1C] {
        let mut r = vec![0u8; RS];
        w32(&mut r, 0x38, 0x80);
        w32(&mut r, 0x3C, len);
        assert_eq!(scan_attrs(&r, 0x38, RS, &mut Vec::new()), Err(FsError::Corrupt), "attr length {len:#x}");
    }
    let mut img = build(Opts::default());
    w32(&mut img.d, Img::rec_off(24) + 0x38 + 4, 0);
    let mut fs = mount(img.finish()).unwrap();
    assert_eq!(fs.stat(24).err(), Some(FsError::Corrupt), "zero-length attribute in an image");

    // (f) 256 deterministic mutated images: never a panic or a hang.
    let base = build(Opts::default());
    let base_fix = base.fix.clone();
    let base_raw = base.d.clone();
    let finished = base.finish();
    let recs: Vec<u64> = [0, 3, 5, 6, 10, 24, 25, 26, 27, 28, 29, 30, 31, 33, 36, 40, 41, 42, 77].into();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..256 {
        let pre = rng.next() % 4 != 0;
        let mut d = if pre { base_raw.clone() } else { finished.clone() };
        for _ in 0..1 + rng.next() % 8 {
            let r = rng.next();
            let off = match r % 8 {
                0 => (rng.next() % 512) as usize,
                1..=5 => Img::rec_off(recs[(rng.next() % recs.len() as u64) as usize]) + (rng.next() % 0x180) as usize,
                _ => (ix_lcn + rng.next() % ix_n) as usize * CS + (rng.next() % 0x400) as usize,
            };
            d[off] = match rng.next() % 4 {
                0 => 0,
                1 => 0xFF,
                2 => d[off] ^ (1 << (rng.next() % 8)),
                _ => rng.next() as u8,
            };
        }
        if pre {
            for &(o, len, usa) in &base_fix {
                protect(&mut d[o..o + len], usa);
            }
        }
        if let Ok(mut fs) = mount(d) {
            let mut budget = 64;
            walk(&mut fs, ROOT, 0, &mut budget);
            let _ = fs.statfs();
            for ino in [0, 3, 24, 25, 26, 27, 40, 41, 127, 128, 1 << 50] {
                let _ = fs.stat(ino);
                if let Ok(h) = fs.open_file(ino) {
                    let _ = fs.read_file(h, u64::MAX - 4, &mut [0u8; 16]);
                    fs.close_file(h);
                }
            }
        }
    }
}

#[test]
fn sandbox_source_scan_clean() {
    use makepad_os_core::driver::{parse_driver_manifest, verify_driver_safety, DriverExecutionMode, HardwareMatch, SandboxPolicy};
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = parse_driver_manifest(&std::fs::read_to_string(dir.join("driver.toml")).unwrap(), "/drivers/fs_ntfs").unwrap();
    assert_eq!(manifest.name, "fs_ntfs");
    assert!(manifest.is_fs_driver() && !manifest.allow_unsafe);
    assert!(manifest.matches_device(&HardwareMatch::FsKind("ntfs".into())));
    assert!(!manifest.matches_device(&HardwareMatch::FsKind("fat32".into())));
    let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir.join("src"))
        .unwrap()
        .map(|e| {
            let p = e.unwrap().path();
            (format!("src/{}", p.file_name().unwrap().to_string_lossy()), std::fs::read(&p).unwrap())
        })
        .collect();
    files.sort();
    let names: Vec<&str> = files.iter().map(|f| f.0.as_str()).collect();
    assert_eq!(names, ["src/attr.rs", "src/boot.rs", "src/driver_entry.rs", "src/fs.rs", "src/index.rs", "src/lib.rs", "src/mft.rs"]);
    for (name, text) in &files {
        assert!(String::from_utf8_lossy(text).contains("#![forbid(unsafe_code)]"), "{name} forbids unsafe code");
    }
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect();
    assert_eq!(verify_driver_safety(SandboxPolicy::EnforceSafe, &manifest, &refs), Ok(DriverExecutionMode::SandboxedSafe));
}
