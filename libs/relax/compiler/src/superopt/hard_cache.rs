//! The "harder cache": verified Tier-4 code, kept outside `target/` for good.
//!
//! Two layers under one folder (`~/.makepad/relax/superopt/`, or `RELAX_SUPEROPT_DIR`), plus an
//! optional read-only team folder (`RELAX_SUPEROPT_TEAM_DIR`) looked in after it:
//!
//! - Layer 1, `v1/<key>.rso`: the canonical verified assembly source, the symbols it may name and
//!   its provenance, keyed by [`SuperoptKey`] (no compiler identity in it). A line-oriented text
//!   file ending in a SHA-256 of everything before that line; an entry whose checksum or key does
//!   not hold is refused, never linked. A Relax upgrade keeps it: it is assembled again here, in
//!   well under a millisecond, with no oracle call.
//! - Layer 2, `v1/link/<key>-<fmt>.rsl`: the assembled bytes and symbol fixups, keyed by the key
//!   and the assembler's format (`asm_format_version`: this Relax build), so a warm link skips
//!   the assembler. Missing, stale or corrupt, it is made again from layer 1.
//!
//! Every file is written whole: a temporary file, `sync_all`, then a rename over the name.
//! Nothing in `cache.rs` names these files (its prune deletes only `.rcs` stores under
//! `<root>/cache`), so pruning, `cargo clean` and `makepad clean` never reach them.

use super::key::{compute_superopt_key, FloatPolicy, StableSymRef, SuperoptKey};
use super::verify::{assemble_source, Assembled, SymFixup};
use relax_backend::asm::FixKind;
use std::path::{Path, PathBuf};

/// The layer-1 entry format.
pub const ENTRY_VERSION: u32 = 1;
const RSO_MAGIC: &str = "RSO1";
const RSL_MAGIC: &[u8; 4] = b"RSL1";

/// How far a candidate was proved against its baseline beyond the fuzzed cases.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum VerifyLevel {
    /// The fuzzed and edge cases only
    #[default]
    FuzzOnly,
    /// Equal on every input whose slice has at most `max_len` elements
    BoundedSymbolic { max_len: u16 },
    /// Equal on every input
    FullSymbolic,
}

impl VerifyLevel {
    /// As an entry's `verify_level` line: `fuzz`, `bounded:<N>` or `full`
    pub fn text(self) -> String {
        match self {
            VerifyLevel::FuzzOnly => "fuzz".to_string(),
            VerifyLevel::BoundedSymbolic { max_len } => format!("bounded:{}", max_len),
            VerifyLevel::FullSymbolic => "full".to_string(),
        }
    }

    pub fn parse(s: &str) -> Option<VerifyLevel> {
        match s {
            "fuzz" => Some(VerifyLevel::FuzzOnly),
            "full" => Some(VerifyLevel::FullSymbolic),
            _ => Some(VerifyLevel::BoundedSymbolic { max_len: s.strip_prefix("bounded:")?.parse().ok()? }),
        }
    }
}

/// Where a verified candidate came from and what it was measured at.
#[derive(Clone, PartialEq, Debug)]
pub struct SuperoptProvenance {
    pub model: String,
    pub created_unix_secs: u64,
    pub baseline_ns: f64,
    pub opt_ns: f64,
    pub speedup_x: f64,
    pub verify_cases: u32,
    pub verify_seed: u64,
    pub pgo_calls: u64,
    pub float_policy: FloatPolicy,
    /// What Gate 2.5 proved (an entry written before it had none: fuzzed only)
    pub verify_level: VerifyLevel,
}

/// One layer-1 entry.
#[derive(Clone, PartialEq, Debug)]
pub struct HardCacheEntry {
    pub version: u32,
    pub key: SuperoptKey,
    /// the fn's canonical path (part of the key)
    pub fn_name: String,
    pub orig_source_hash: u128,
    pub abi_sig_hash: u128,
    pub arch: String,
    /// the canonical CPU feature string the key was made with
    pub key_features: String,
    /// the features the code needs (the host must have all of them)
    pub required_features: Vec<String>,
    pub asm_source: String,
    pub allowed_syms: Vec<StableSymRef>,
    pub provenance: SuperoptProvenance,
}

impl HardCacheEntry {
    /// The key its own fields give (a loaded entry must be filed under it).
    pub fn recomputed_key(&self) -> SuperoptKey {
        compute_superopt_key(&self.fn_name, self.orig_source_hash, self.abi_sig_hash, &self.arch, &self.key_features, self.provenance.float_policy)
    }

    fn encode(&self) -> Vec<u8> {
        let mut s = String::new();
        s += RSO_MAGIC;
        s.push('\n');
        let mut kv = |k: &str, v: &str| {
            s += k;
            s.push('=');
            s += &escape(v);
            s.push('\n');
        };
        kv("version", &self.version.to_string());
        kv("key", &self.key.hex());
        kv("fn", &self.fn_name);
        kv("orig_source_hash", &format!("{:032x}", self.orig_source_hash));
        kv("abi_sig_hash", &format!("{:032x}", self.abi_sig_hash));
        kv("arch", &self.arch);
        kv("key_features", &self.key_features);
        kv("required_features", &self.required_features.join(","));
        for sym in &self.allowed_syms {
            kv("sym", &format!("{}\t{}\t{}", sym.placeholder, sym.symbol_name, sym.kind));
        }
        let p = &self.provenance;
        kv("model", &p.model);
        kv("created_unix_secs", &p.created_unix_secs.to_string());
        kv("baseline_ns", &p.baseline_ns.to_string());
        kv("opt_ns", &p.opt_ns.to_string());
        kv("speedup_x", &p.speedup_x.to_string());
        kv("verify_cases", &p.verify_cases.to_string());
        kv("verify_seed", &p.verify_seed.to_string());
        kv("pgo_calls", &p.pgo_calls.to_string());
        kv("float_policy", &p.float_policy.text());
        kv("verify_level", &p.verify_level.text());
        kv("asm", &self.asm_source);
        let sum = relax_base::sha256::sha256_hex(s.as_bytes());
        s += "sha256=";
        s += &sum;
        s.push('\n');
        s.into_bytes()
    }

    fn decode(bytes: &[u8]) -> Result<HardCacheEntry, String> {
        let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8".to_string())?;
        let body_end = text.rfind("sha256=").ok_or("no checksum line")?;
        let (body, tail) = text.split_at(body_end);
        let want = tail.trim_end().strip_prefix("sha256=").ok_or("no checksum line")?;
        if relax_base::sha256::sha256_hex(body.as_bytes()) != want {
            return Err("SHA-256 checksum mismatch (the entry was changed or cut short)".to_string());
        }
        let mut lines = body.lines();
        if lines.next() != Some(RSO_MAGIC) {
            return Err("not a superopt entry".to_string());
        }
        let mut f: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
        let mut syms = Vec::new();
        for l in lines {
            let (k, v) = l.split_once('=').ok_or_else(|| format!("bad line `{}`", l))?;
            let v = unescape(v)?;
            if k == "sym" {
                let parts: Vec<&str> = v.split('\t').collect();
                if parts.len() != 3 {
                    return Err("bad symbol line".to_string());
                }
                syms.push(StableSymRef { placeholder: parts[0].to_string(), symbol_name: parts[1].to_string(), kind: parts[2].parse().map_err(|_| "bad symbol kind")? });
            } else {
                f.insert(k, v);
            }
        }
        let get = |k: &str| f.get(k).cloned().ok_or_else(|| format!("missing field `{}`", k));
        let num = |k: &str| -> Result<u64, String> { get(k)?.parse().map_err(|_| format!("bad number in `{}`", k)) };
        let flt = |k: &str| -> Result<f64, String> { get(k)?.parse().map_err(|_| format!("bad number in `{}`", k)) };
        let h128 = |k: &str| -> Result<u128, String> { u128::from_str_radix(&get(k)?, 16).map_err(|_| format!("bad hash in `{}`", k)) };
        let version = num("version")? as u32;
        if version != ENTRY_VERSION {
            return Err(format!("entry version {} (this build reads {})", version, ENTRY_VERSION));
        }
        let req = get("required_features")?;
        Ok(HardCacheEntry {
            version,
            key: SuperoptKey::from_hex(&get("key")?).ok_or("bad key")?,
            fn_name: get("fn")?,
            orig_source_hash: h128("orig_source_hash")?,
            abi_sig_hash: h128("abi_sig_hash")?,
            arch: get("arch")?,
            key_features: get("key_features")?,
            required_features: if req.is_empty() { Vec::new() } else { req.split(',').map(str::to_string).collect() },
            asm_source: get("asm")?,
            allowed_syms: syms,
            provenance: SuperoptProvenance {
                model: get("model")?,
                created_unix_secs: num("created_unix_secs")?,
                baseline_ns: flt("baseline_ns")?,
                opt_ns: flt("opt_ns")?,
                speedup_x: flt("speedup_x")?,
                verify_cases: num("verify_cases")? as u32,
                verify_seed: num("verify_seed")?,
                pgo_calls: num("pgo_calls")?,
                float_policy: FloatPolicy::parse(&get("float_policy")?).ok_or("bad float policy")?,
                verify_level: match f.get("verify_level") {
                    Some(v) => VerifyLevel::parse(v).ok_or("bad verify level")?,
                    None => VerifyLevel::FuzzOnly,
                },
            },
        })
    }
}

fn escape(v: &str) -> String {
    let mut o = String::with_capacity(v.len());
    for c in v.chars() {
        match c {
            '%' => o += "%25",
            '\n' => o += "%0A",
            '\r' => o += "%0D",
            _ => o.push(c),
        }
    }
    o
}

fn unescape(v: &str) -> Result<String, String> {
    let mut o = String::with_capacity(v.len());
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c != '%' {
            o.push(c);
            continue;
        }
        let code: String = it.by_ref().take(2).collect();
        o.push(match code.as_str() {
            "25" => '%',
            "0A" => '\n',
            "0D" => '\r',
            _ => return Err("bad escape".to_string()),
        });
    }
    Ok(o)
}

/// The assembler format layer 2 is keyed by: this Relax build (its codegen identity), so an
/// upgrade assembles layer 1 again instead of trusting bytes an older assembler made.
pub fn asm_format_version() -> u32 {
    static V: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        let mut h = super::key::KeyHasher::new("relax-superopt-l2-v1");
        h.field("codegen", &crate::codegen_id::id().to_le_bytes());
        h.finish128() as u32
    })
}

/// Machine code ready to place: from layer 2, or assembled from layer 1 just now.
#[derive(Clone, Debug)]
pub struct Linked {
    pub assembled: Assembled,
    pub from_layer2: bool,
    /// wall ns the assembler took (0 for a layer-2 hit)
    pub assemble_ns: u64,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct HardCacheStats {
    pub entries: usize,
    pub team_entries: usize,
    pub linked: usize,
    pub bytes: u64,
    pub corrupt: usize,
}

/// The durable superopt store: a writable folder and an optional read-only team folder.
#[derive(Clone, Debug)]
pub struct HardCache {
    dir: PathBuf,
    team_dir: Option<PathBuf>,
}

impl HardCache {
    pub fn open(dir: impl Into<PathBuf>, team_dir: Option<PathBuf>) -> HardCache {
        HardCache { dir: dir.into(), team_dir }
    }

    /// `~/.makepad/relax/superopt` (None without a home folder).
    pub fn default_dir() -> Option<PathBuf> {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
        Some(PathBuf::from(home).join(".makepad").join("relax").join("superopt"))
    }

    /// `RELAX_SUPEROPT_DIR` (else the default folder) and `RELAX_SUPEROPT_TEAM_DIR`.
    pub fn from_env() -> Option<HardCache> {
        let dir = std::env::var_os("RELAX_SUPEROPT_DIR").filter(|d| !d.is_empty()).map(PathBuf::from).or_else(HardCache::default_dir)?;
        let team = std::env::var_os("RELAX_SUPEROPT_TEAM_DIR").filter(|d| !d.is_empty()).map(PathBuf::from);
        Some(HardCache::open(dir, team))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn team_dir(&self) -> Option<&Path> {
        self.team_dir.as_deref()
    }

    fn entry_path(dir: &Path, key: SuperoptKey) -> PathBuf {
        dir.join("v1").join(format!("{}.rso", key.hex()))
    }

    fn link_path(&self, key: SuperoptKey) -> PathBuf {
        self.dir.join("v1").join("link").join(format!("{}-{:08x}.rsl", key.hex(), asm_format_version()))
    }

    /// Writes a layer-1 entry (replacing one under its key); its stale layer 2 goes.
    pub fn put(&self, e: &HardCacheEntry) -> std::io::Result<PathBuf> {
        if e.recomputed_key() != e.key {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "entry key does not match its fields"));
        }
        let p = Self::entry_path(&self.dir, e.key);
        write_atomic(&p, &e.encode())?;
        let _ = std::fs::remove_file(self.link_path(e.key));
        Ok(p)
    }

    fn load_from(dir: &Path, key: SuperoptKey) -> Result<Option<HardCacheEntry>, String> {
        let p = Self::entry_path(dir, key);
        let bytes = match std::fs::read(&p) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {}", p.display(), e)),
        };
        let e = HardCacheEntry::decode(&bytes).map_err(|m| format!("{}: {}", p.display(), m))?;
        if e.key != key || e.recomputed_key() != key {
            return Err(format!("{}: filed under another key than its fields give", p.display()));
        }
        Ok(Some(e))
    }

    /// The entry under `key`: the writable layer first, then the team's. Err: an entry is there
    /// but fails its checksum or key (and no other layer has a good one).
    pub fn load(&self, key: SuperoptKey) -> Result<Option<HardCacheEntry>, String> {
        let mine = Self::load_from(&self.dir, key);
        if let Ok(Some(e)) = mine {
            return Ok(Some(e));
        }
        if let Some(t) = &self.team_dir {
            if let Ok(Some(e)) = Self::load_from(t, key) {
                return Ok(Some(e));
            }
        }
        mine
    }

    /// `load`, a refused entry counting as a miss.
    pub fn get(&self, key: SuperoptKey) -> Option<HardCacheEntry> {
        match self.load(key) {
            Ok(e) => e,
            Err(m) => {
                if std::env::var_os("RELAX_SUPEROPT_TRACE").is_some() {
                    eprintln!("relax superopt: refused entry: {}", m);
                }
                None
            }
        }
    }

    /// Removes the writable layer's entry and its layer 2 (a team entry stays).
    pub fn remove(&self, key: SuperoptKey) -> std::io::Result<bool> {
        let _ = std::fs::remove_file(self.link_path(key));
        match std::fs::remove_file(Self::entry_path(&self.dir, key)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn keys_in(dir: &Path) -> Vec<(SuperoptKey, u64)> {
        let Ok(rd) = std::fs::read_dir(dir.join("v1")) else { return Vec::new() };
        rd.filter_map(|e| e.ok())
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                let k = SuperoptKey::from_hex(n.strip_suffix(".rso")?)?;
                Some((k, e.metadata().map(|m| m.len()).unwrap_or(0)))
            })
            .collect()
    }

    /// Every key with an entry: (key, from the team layer only).
    pub fn list(&self) -> Vec<(SuperoptKey, bool)> {
        let mut out: Vec<(SuperoptKey, bool)> = Self::keys_in(&self.dir).into_iter().map(|(k, _)| (k, false)).collect();
        if let Some(t) = &self.team_dir {
            for (k, _) in Self::keys_in(t) {
                if !out.iter().any(|(o, _)| *o == k) {
                    out.push((k, true));
                }
            }
        }
        out.sort();
        out
    }

    pub(super) fn has_store(&self) -> bool {
        self.dir.join("v1").is_dir() || self.team_dir.as_ref().is_some_and(|t| t.join("v1").is_dir())
    }

    /// Whether there is no entry in either layer.
    pub fn is_empty(&self) -> bool {
        Self::keys_in(&self.dir).is_empty() && self.team_dir.as_ref().is_none_or(|t| Self::keys_in(t).is_empty())
    }

    pub fn stats(&self) -> HardCacheStats {
        let mut s = HardCacheStats::default();
        for (k, len) in Self::keys_in(&self.dir) {
            s.entries += 1;
            s.bytes += len;
            if Self::load_from(&self.dir, k).is_err() {
                s.corrupt += 1;
            }
        }
        if let Some(t) = &self.team_dir {
            s.team_entries = Self::keys_in(t).len();
        }
        if let Ok(rd) = std::fs::read_dir(self.dir.join("v1").join("link")) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().ends_with(".rsl") {
                    s.linked += 1;
                    s.bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
                }
            }
        }
        s
    }

    /// The entry's machine code: layer 2 when it holds this build's assembly of this very
    /// source, else assembled from layer 1 now (and layer 2 written for the next link).
    pub fn link(&self, e: &HardCacheEntry) -> Result<Linked, String> {
        self.link_inner(e, true)
    }

    pub(super) fn link_for_jit(&self, e: &HardCacheEntry, mode: super::SuperoptMode) -> Result<Linked, String> {
        mode.admits(e)?;
        if !e.allowed_syms.is_empty() {
            return Err("an entry naming symbols is not linked into a JIT slot".to_string());
        }
        self.link_inner(e, mode != super::SuperoptMode::VerifiedLookup)
    }

    fn link_inner(&self, e: &HardCacheEntry, write_back: bool) -> Result<Linked, String> {
        let asm_sha = relax_base::sha256::sha256(e.asm_source.as_bytes());
        let lp = self.link_path(e.key);
        if let Ok(bytes) = std::fs::read(&lp) {
            if let Some(a) = decode_rsl(&bytes, e.key, &asm_sha) {
                super::decode::check(&a, &e.allowed_syms)?;
                return Ok(Linked { assembled: a, from_layer2: true, assemble_ns: 0 });
            }
        }
        let t = std::time::Instant::now();
        let a = assemble_source(&e.asm_source, &e.allowed_syms).map_err(|f| f.to_string())?;
        let assemble_ns = t.elapsed().as_nanos() as u64;
        // (a failed write of the fast-link copy is no failure of the link)
        if write_back {
            let _ = write_atomic(&lp, &encode_rsl(&a, e.key, &asm_sha));
        }
        Ok(Linked { assembled: a, from_layer2: false, assemble_ns })
    }
}

fn fix_tag(k: FixKind) -> (u8, u8) {
    match k {
        FixKind::X64Rel32 { tail } => (0, tail),
        FixKind::X64Branch32 => (1, 0),
        FixKind::X64Rel8 => (2, 0),
        FixKind::Abs64 => (3, 0),
        FixKind::Abs32 => (4, 0),
        FixKind::A64Branch26 => (5, 0),
        FixKind::A64Branch19 => (6, 0),
        FixKind::A64Branch14 => (7, 0),
        FixKind::A64Adr21 => (8, 0),
        FixKind::A64Page21 => (9, 0),
        FixKind::A64Lo12 { scale } => (10, scale),
    }
}

fn fix_kind(tag: u8, p: u8) -> Option<FixKind> {
    Some(match tag {
        0 => FixKind::X64Rel32 { tail: p },
        1 => FixKind::X64Branch32,
        2 => FixKind::X64Rel8,
        3 => FixKind::Abs64,
        4 => FixKind::Abs32,
        5 => FixKind::A64Branch26,
        6 => FixKind::A64Branch19,
        7 => FixKind::A64Branch14,
        8 => FixKind::A64Adr21,
        9 => FixKind::A64Page21,
        10 => FixKind::A64Lo12 { scale: p },
        _ => return None,
    })
}

fn encode_rsl(a: &Assembled, key: SuperoptKey, asm_sha: &[u8; 32]) -> Vec<u8> {
    let mut b = Vec::with_capacity(a.code.len() + 128);
    b.extend_from_slice(RSL_MAGIC);
    b.extend_from_slice(&asm_format_version().to_le_bytes());
    b.extend_from_slice(&key.0.to_le_bytes());
    b.extend_from_slice(asm_sha);
    b.extend_from_slice(&(a.code.len() as u32).to_le_bytes());
    b.extend_from_slice(&a.code);
    b.extend_from_slice(&(a.fixups.len() as u32).to_le_bytes());
    for f in &a.fixups {
        let (t, p) = fix_tag(f.kind);
        b.extend_from_slice(&f.at.to_le_bytes());
        b.push(t);
        b.push(p);
        b.extend_from_slice(&f.sym.to_le_bytes());
        b.extend_from_slice(&f.addend.to_le_bytes());
    }
    let sum = relax_base::sha256::sha256(&b);
    b.extend_from_slice(&sum);
    b
}

fn decode_rsl(b: &[u8], key: SuperoptKey, asm_sha: &[u8; 32]) -> Option<Assembled> {
    if b.len() < 32 + 4 + 4 + 16 + 32 + 8 {
        return None;
    }
    let (body, sum) = b.split_at(b.len() - 32);
    if relax_base::sha256::sha256(body) != sum {
        return None;
    }
    let mut p = body;
    let mut take = |n: usize| -> Option<&[u8]> {
        if p.len() < n {
            return None;
        }
        let (h, t) = p.split_at(n);
        p = t;
        Some(h)
    };
    if take(4)? != RSL_MAGIC || u32::from_le_bytes(take(4)?.try_into().ok()?) != asm_format_version() {
        return None;
    }
    if u128::from_le_bytes(take(16)?.try_into().ok()?) != key.0 || take(32)? != asm_sha {
        return None;
    }
    let n = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
    let code = take(n)?.to_vec();
    let nf = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
    let mut fixups = Vec::with_capacity(nf.min(1024));
    for _ in 0..nf {
        let at = u32::from_le_bytes(take(4)?.try_into().ok()?);
        let tp = take(2)?;
        let kind = fix_kind(tp[0], tp[1])?;
        let sym = u32::from_le_bytes(take(4)?.try_into().ok()?);
        let addend = i64::from_le_bytes(take(8)?.try_into().ok()?);
        fixups.push(SymFixup { at, kind, sym, addend });
    }
    p.is_empty().then_some(Assembled { code, fixups })
}

/// Writes `bytes` to `path` whole or not at all: a temporary file beside it, synced, renamed over it.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no parent folder"))?;
    std::fs::create_dir_all(dir)?;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = dir.join(format!(
        ".{}.tmp.{}.{}",
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let r = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r?;
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}
