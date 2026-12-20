//! Cached relocatable bodies. A shard owns its own type, helper and import
//! numbers. Only the ordered module merge assigns global numbers. Rebuild
//! placement, signature propagation, folding and final relocation on every run.
#![forbid(unsafe_code)]

use super::*;
use relax_session::sip::Sip128;
use std::fs::{self, File};
use std::hash::Hash;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

pub(super) struct Cache<'a> {
    path: &'a Path,
    seed: Sip128,
    previous: Option<Previous>,
}

impl<'a> Cache<'a> {
    pub(super) fn open(path: &'a Path, opts: &Options, tls: (u64, u64, u64)) -> Self {
        let mut seed = Sip128::new();
        ("relax-wasm-shard", crate::SRC_STAMP, relax_session::SRC_STAMP, relax_base::SRC_STAMP).hash(&mut seed);
        (opts, tls).hash(&mut seed);
        Self { path, seed, previous: Previous::open(path) }
    }

    // Hash the prepared IR (including constants already folded using the
    // read-only memory image), plus everything lower_func reads outside it.
    pub(super) fn lookup(&self, shard: &mut Shard, range: std::ops::Range<usize>, funcs: &[(u32, &Func)],
        fn_ix: &HashMap<u32, u32>, sigs: &[Sig], link: &dyn Link) -> bool {
        let mut h = self.seed.clone();
        range.hash(&mut h);
        for u in range.clone() {
            let f = funcs[u].1;
            sigs[u].hash(&mut h);
            // Hash stable link indices, not process-local interning order.
            // Symbol values and host bindings are tracked separately below.
            let mut copy = f.clone();
            // The context-byte profile bypasses this cache. Source offsets,
            // source files and compiler-only notes may all move after an edit.
            copy.file = 0;
            copy.notes.clear();
            copy.dbg.clear();
            copy.inl.clear();
            copy.inl_slots.clear();
            copy.nocapture.clear();
            for b in &mut copy.blocks {
                b.pos.clear();
                b.term_pos = 0;
                for i in &mut b.insts {
                    match i {
                        Inst::Addr(_, s) | Inst::TlsAddr(_, s) | Inst::TlsStatic(_, s)
                        | Inst::Call(Callee::Host(s) | Callee::CHost(s, _), ..) => s.id = 0,
                        _ => {}
                    }
                }
            }
            copy.hash_body_mapped(&mut h, &mut |id| fn_ix.get(&id).copied().unwrap_or(u32::MAX));
            for i in f.blocks.iter().flat_map(|b| &b.insts) {
                match i {
                    Inst::Addr(_, s) | Inst::TlsAddr(_, s) | Inst::TlsStatic(_, s) => link.sym(s.id).hash(&mut h),
                    Inst::Call(Callee::Host(s) | Callee::CHost(s, _), ..) => link.host(s.id).hash(&mut h),
                    Inst::Call(Callee::Fn(id) | Callee::CFn(id, _), ..) | Inst::FnAddr(_, id) => {
                        if let Some(&v) = fn_ix.get(id) {
                            let callee = funcs[v as usize].1;
                            (&sigs[v as usize], &callee.rets).hash(&mut h);
                            for p in &callee.params { callee.vregs[p.0 as usize].hash(&mut h); }
                        } else { return false; }
                    }
                    Inst::Coverage { .. } => return false,
                    _ => {}
                }
            }
        }
        let key = h.finish128();
        shard.key = Some(key);
        let Some(old) = &self.previous else { return false };
        let Some(bytes) = old.read(key) else { return false };
        let Some(hit) = decode(&bytes, range.len(), funcs) else { return false };
        *shard = Shard { key: Some(key), hit: true, ..hit };
        true
    }

    pub(super) fn publish(self, shards: &[Shard], fn_ix: &HashMap<u32, u32>) -> usize {
        drop(self.previous);
        let hits = shards.iter().filter(|s| s.hit).map(|s| s.results.len()).sum();
        if shards.iter().any(|s| !s.hit) {
            if let Err(e) = write_cache(self.path, shards, fn_ix) {
                eprintln!("Wasm body cache write failed: {e}");
            }
        }
        hits
    }
}

// One file per build. Keep only the frame offsets in memory and read at
// most one frame per worker. Hold the seek lock for I/O only.
struct Previous {
    file: Mutex<File>,
    frames: HashMap<u128, (u64, u64, u128)>,
}

fn checksum(key: u128, bytes: &[u8]) -> u128 {
    let mut h = Sip128::new();
    key.hash(&mut h);
    h.write(bytes);
    h.finish128()
}

impl Previous {
    fn open(path: &Path) -> Option<Self> {
        if !fs::symlink_metadata(path).ok()?.is_file() { return None; }
        let mut file = File::open(path).ok()?;
        let size = file.metadata().ok()?.len();
        let mut frames = HashMap::new();
        let mut pos = 0u64;
        while pos < size {
            let mut header = [0; 40];
            file.read_exact(&mut header).ok()?;
            let key = u128::from_le_bytes(header[..16].try_into().ok()?);
            let len = u64::from_le_bytes(header[16..24].try_into().ok()?);
            let sum = u128::from_le_bytes(header[24..].try_into().ok()?);
            pos = pos.checked_add(header.len() as u64)?;
            if len > size.checked_sub(pos)? { return None; }
            frames.insert(key, (pos, len, sum));
            pos += len;
            file.seek(SeekFrom::Start(pos)).ok()?;
        }
        Some(Self { file: Mutex::new(file), frames })
    }

    fn read(&self, key: u128) -> Option<Vec<u8>> {
        let &(at, len, sum) = self.frames.get(&key)?;
        let len = usize::try_from(len).ok()?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).ok()?;
        bytes.resize(len, 0);
        let mut file = self.file.lock().ok()?;
        file.seek(SeekFrom::Start(at)).ok()?;
        file.read_exact(&mut bytes).ok()?;
        drop(file);
        (checksum(key, &bytes) == sum).then_some(bytes)
    }
}

fn write_cache(path: &Path, shards: &[Shard], fn_ix: &HashMap<u32, u32>) -> io::Result<()> {
    if let Some(dir) = path.parent() { fs::create_dir_all(dir)?; }
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let nonce = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), nonce));
    let mut opts = File::options();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = io::BufWriter::new(opts.open(&tmp)?);
    let result = (|| {
        let mut buf = Vec::new();
        for shard in shards {
            let Some(key) = shard.key else { continue };
            buf.clear();
            if encode(shard, &mut buf, fn_ix).is_none() { continue; }
            file.write_all(&key.to_le_bytes())?;
            file.write_all(&(buf.len() as u64).to_le_bytes())?;
            file.write_all(&checksum(key, &buf).to_le_bytes())?;
            file.write_all(&buf)?;
        }
        file.flush()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() { let _ = fs::remove_file(tmp); }
    result
}

const HELPERS: &[Helper] = &[
    Helper::FMinNum(false), Helper::FMinNum(true), Helper::FMaxNum(false), Helper::FMaxNum(true),
    Helper::FMinLt(false), Helper::FMinLt(true), Helper::FMaxGt(false), Helper::FMaxGt(true),
    Helper::RoundAway(false), Helper::RoundAway(true), Helper::MulHi(false), Helper::MulHi(true),
    Helper::Bswap, Helper::Rev, Helper::Fma64,
];
const BUILTINS: &[Builtin] = &[
    Builtin::MemorySize, Builtin::MemoryGrow, Builtin::AtomicWait32, Builtin::AtomicWait64,
    Builtin::AtomicNotify, Builtin::Memcpy, Builtin::Memmove, Builtin::Memset, Builtin::CatchPanic,
    Builtin::Nop, Builtin::One, Builtin::KeyCreate, Builtin::KeyGet, Builtin::KeySet,
];

fn count(buf: &mut Vec<u8>, n: usize) -> Option<()> {
    buf.extend_from_slice(&u32::try_from(n).ok()?.to_le_bytes());
    Some(())
}

fn encode(shard: &Shard, buf: &mut Vec<u8>, fn_ix: &HashMap<u32, u32>) -> Option<()> {
    if !shard.unresolved.is_empty() { return None; }
    let sh = &shard.sh;
    buf.extend_from_slice(&[sh.uses_tag as u8, sh.uses_table as u8]);
    count(buf, sh.types.len())?;
    for ty in &sh.types {
        for vals in [&ty.params, &ty.results] {
            count(buf, vals.len())?;
            buf.extend(vals.iter().map(|&v| v as u8));
        }
    }
    count(buf, sh.imports.len())?;
    for (m, f, ty) in &sh.imports {
        for s in [m, f] {
            count(buf, s.len())?;
            buf.extend_from_slice(s.as_bytes());
        }
        buf.extend_from_slice(&ty.to_le_bytes());
    }
    count(buf, sh.helpers.len())?;
    for h in &sh.helpers {
        if let Helper::Builtin(b, ty) = h {
            buf.push(0xff);
            buf.push(BUILTINS.iter().position(|v| v == b)? as u8);
            buf.extend_from_slice(&ty.to_le_bytes());
        } else {
            buf.push(HELPERS.iter().position(|v| v == h)? as u8);
        }
    }
    for body in &shard.results {
        let b = body.as_ref().ok()?;
        if !b.ctx.is_empty() { return None; }
        buf.extend_from_slice(&b.ty.to_le_bytes());
        count(buf, b.bytes.len())?;
        buf.extend_from_slice(&b.bytes);
        count(buf, b.fix.len())?;
        for &(pos, fix) in &b.fix {
            let (tag, id) = match fix {
                Fix::Func(FRef::User(i)) => (0, i),
                Fix::Func(FRef::Helper(i)) => (1, i),
                Fix::Func(FRef::Import(i)) => (2, i),
                Fix::Type(i) => (3, i),
                Fix::BlockType(i) => (4, i),
                Fix::Table32(i) => (5, *fn_ix.get(&i)?),
                Fix::Table64(i) => (6, *fn_ix.get(&i)?),
            };
            buf.extend_from_slice(&pos.to_le_bytes());
            buf.push(tag);
            buf.extend_from_slice(&id.to_le_bytes());
        }
    }
    Some(())
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn byte(&mut self) -> Option<u8> {
        let (&v, tail) = self.0.split_first()?;
        self.0 = tail;
        Some(v)
    }
    fn word(&mut self) -> Option<u32> {
        let (v, tail) = self.0.split_first_chunk()?;
        self.0 = tail;
        Some(u32::from_le_bytes(*v))
    }
    fn index(&mut self, n: usize) -> Option<u32> {
        let v = self.word()?;
        ((v as usize) < n).then_some(v)
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.word()? as usize;
        let (head, tail) = self.0.split_at_checked(n)?;
        self.0 = tail;
        Some(head)
    }
    fn vals(&mut self) -> Option<Vec<Val>> {
        self.bytes()?.iter().map(|v| match v {
            0x7f => Some(Val::I32), 0x7e => Some(Val::I64), 0x7d => Some(Val::F32),
            0x7c => Some(Val::F64), 0x7b => Some(Val::V128), _ => None,
        }).collect()
    }
}

fn decode(bytes: &[u8], n: usize, functions: &[(u32, &Func)]) -> Option<Shard> {
    let mut r = Reader(bytes);
    let mut shard = Shard::default();
    let sh = &mut shard.sh;
    sh.uses_tag = r.byte()? != 0;
    sh.uses_table = r.byte()? != 0;
    for _ in 0..r.word()? { sh.types.push(FnType { params: r.vals()?, results: r.vals()? }); }
    for _ in 0..r.word()? {
        let m = std::str::from_utf8(r.bytes()?).ok()?.to_owned();
        let f = std::str::from_utf8(r.bytes()?).ok()?.to_owned();
        sh.imports.push((m, f, r.index(sh.types.len())?));
    }
    for _ in 0..r.word()? {
        let tag = r.byte()?;
        sh.helpers.push(if tag == 0xff {
            Helper::Builtin(*BUILTINS.get(r.byte()? as usize)?, r.index(sh.types.len())?)
        } else { *HELPERS.get(tag as usize)? });
    }
    for _ in 0..n {
        let ty = r.index(sh.types.len())?;
        let bytes = r.bytes()?.to_vec();
        let mut fix = Vec::new();
        let mut prev = 0;
        for _ in 0..r.word()? {
            let pos = r.word()?;
            if pos < prev || pos as usize > bytes.len() { return None; }
            prev = pos;
            let f = match r.byte()? {
                0 => Fix::Func(FRef::User(r.index(functions.len())?)),
                1 => Fix::Func(FRef::Helper(r.index(sh.helpers.len())?)),
                2 => Fix::Func(FRef::Import(r.index(sh.imports.len())?)),
                3 => Fix::Type(r.index(sh.types.len())?),
                4 => Fix::BlockType(r.index(sh.types.len())?),
                5 => Fix::Table32(functions.get(r.word()? as usize)?.0),
                6 => Fix::Table64(functions.get(r.word()? as usize)?.0),
                _ => return None,
            };
            fix.push((pos, f));
        }
        shard.results.push(Ok(Body { bytes, fix, ty, ctx: vec![] }));
    }
    r.0.is_empty().then_some(shard)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shard_reuse_tracks_links_signatures_and_corruption() {
        struct Symbols(u64, &'static str);
        impl Link for Symbols {
            fn sym(&self, _: u32) -> u64 { self.0 }
            fn host(&self, id: u32) -> HostBind {
                if id == 0 { HostBind::Builtin(Builtin::One) }
                else { HostBind::Import("env".into(), self.1.into()) }
            }
        }
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
        }
        let dir = std::env::temp_dir().join(format!("relax-wasm-cache-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let dir = Scratch(dir);
        let path = dir.0.join("bodies");
        let build = |cache: bool, workers, addr, name, value, tls, tee, base: u32| {
            let mut m = Module::new(Options { tee, ..Default::default() });
            if cache { m.set_cache_path(&path); }
            m.set_tls_layout(0, tls, 4);
            for id in 0u32..65 {
                let mut f = Func::new(format!("f{id}"), base);
                let [a, p, r] = std::array::from_fn(|_| f.vreg(Cls::I));
                f.rets.push(Cls::I);
                f.block();
                let b = &mut f.blocks[0];
                b.insts = match id {
                    0 => vec![
                        Inst::Addr(a, Sym::new(1 + base)),
                        Inst::FnAddr(p, 1 + base),
                        Inst::Call(Callee::Host(Sym::new(1)), vec![a, p], vec![]),
                        Inst::Call(Callee::Host(Sym::new(0)), vec![], vec![r]),
                    ],
                    32 => vec![Inst::Call(Callee::Fn(64 + base), vec![], vec![r])],
                    64 => vec![Inst::Iconst(r, value)],
                    _ => vec![Inst::Iconst(r, id.into())],
                };
                b.pos = vec![u64::from(base); b.insts.len()];
                b.term = Term::Ret(vec![r]);
                m.add_owned_func(id + base, f);
            }
            m.export_func(32 + base, "root");
            let out = m.finish_jobs(&relax_session::Options::default(), &Symbols(addr, name), None, workers);
            assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
            (out.stats.cached_functions, out.bytes)
        };
        let check = |hits, addr, name, value, tls, tee| {
            let (cached, bytes) = build(true, 3, addr, name, value, tls, tee, 0);
            assert_eq!(cached, hits);
            assert_eq!(bytes, build(false, 1, addr, name, value, tls, tee, 0).1);
        };
        check(0, 50, "a", 9, 0, true);
        check(65, 50, "a", 9, 0, true);
        let (hits, rebound) = build(true, 2, 50, "a", 9, 0, true, 100);
        assert_eq!(hits, 65);
        assert_eq!(rebound, build(false, 1, 50, "a", 9, 0, true, 100).1);
        check(33, 99, "a", 9, 0, true);
        check(33, 99, "b", 9, 0, true);
        check(64, 99, "b", 10, 0, true);
        // A wide return also invalidates the unchanged caller's shard.
        check(32, 99, "b", i64::MAX, 0, true);
        check(0, 99, "b", i64::MAX, 32, true);
        check(0, 99, "b", i64::MAX, 32, false);
        let mut bytes = fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&path, &bytes).unwrap();
        check(64, 99, "b", i64::MAX, 32, false);
        fs::write(&path, &bytes[..12]).unwrap();
        check(0, 99, "b", i64::MAX, 32, false);
    }
}
