//! Content checks for the well-known package entries, by name. `dho900-img` runs them when it
//! packs and before it installs; the desktop installer's Dry Run runs the same ones, so a
//! simulation refuses what the real run would refuse.
//!
//! What is checked offline: the JIT host is an AArch64 ELF64 (decompressed from its
//! `MKPLZ401` container, every block CRC and the payload SHA-256 verified on the way), the
//! standard library is an `MKPBDL01` bundle, the git packs have valid extent headers, the
//! recovery image starts with an Android boot header (the full loader check is
//! `dho900-img`'s `bootimg::verify`), the kernel carries the arm64 `Image` magic, and the warm
//! JIT cache is a compressed v1 table or a raw LL/SC MKPJCP02 archive, and the web clients are
//! an `MKPBDL01` bundle of whole client folders.

use crate::pkg::{names, Compression, VerifiedFile};
use crate::jit_cache::{ArchiveError, V2Kind, V2Reader, V2_MAGIC};
use makepad_os_core::{
    jit_manifest::{overlay_hasher, pool_app_digest, pool_o3_coverage, pristine_pool_source_seal, PackIdentity, SourcePacks,
        PoolApp, PoolSealInputs, PoolTarget, ReleaseQualification},
    ota::{pool, Sha256},
    pool_wire::{index::{AppEntry, FunctionEntry, Section}, recipe::AppSeal, Digest32, FileId16, NeverCancel, WireReader},
};

#[path = "../../src/sha1.rs"]
mod sha1;
use makepad_os_core::arm64::{IMAGE_MAGIC, IMAGE_MAGIC_OFFSET};
use makepad_os_core::lz4_boot;
use makepad_os_core::store::{Bundle, GitPackExtentHeader};

/// The largest JIT host the scope's loader maps (the kernel's limit).
pub const MAX_JIT_BYTES: u64 = 128 << 20;
const EM_AARCH64: u16 = 183;
const ANDROID_PAGE: usize = 2048;

/// An ELF64 little-endian AArch64 file header.
pub fn check_elf_aarch64(elf: &[u8]) -> Result<(), String> {
    if elf.len() < 64 || &elf[..4] != b"\x7fELF" {
        return Err("not an ELF file".into());
    }
    if elf[4] != 2 || elf[5] != 1 {
        return Err("not a 64-bit little-endian ELF file".into());
    }
    match u16::from_le_bytes([elf[18], elf[19]]) {
        EM_AARCH64 => Ok(()),
        machine => Err(format!("ELF machine {machine}, not AArch64 ({EM_AARCH64})")),
    }
}

/// The bytes inside an `MKPLZ401` container of at most `max` bytes, with its header, block CRCs
/// and payload SHA-256 verified.
pub fn unpack_mkplz4(container: &[u8], max: u64) -> Result<Vec<u8>, String> {
    let bad = |e| format!("invalid MKPLZ401 container: {e:?}");
    let header = lz4_boot::parse_header(container, max).map_err(bad)?;
    let len = usize::try_from(header.uncompressed_len).map_err(|_| "MKPLZ401 container too large for this computer".to_string())?;
    let mut out = vec![0; len];
    let (_, n) = lz4_boot::decompress_image(container, &mut out, max).map_err(bad)?;
    out.truncate(n);
    Ok(out)
}

/// The JIT host inside its `MKPLZ401` container (see `unpack_mkplz4`).
pub fn unpack_jit(container: &[u8]) -> Result<Vec<u8>, String> {
    unpack_mkplz4(container, MAX_JIT_BYTES)
}

/// A JIT host as `pack` takes it: an ELF file or an `MKPLZ401` container, AArch64 either way.
pub fn check_jit(bytes: &[u8]) -> Result<(), String> {
    if lz4_boot::is_mkplz4(bytes) {
        return check_elf_aarch64(&unpack_jit(bytes)?);
    }
    if bytes.len() as u64 > MAX_JIT_BYTES {
        return Err(format!("larger than the loader's {} MiB", MAX_JIT_BYTES >> 20));
    }
    check_elf_aarch64(bytes)
}

pub const RIGOL_TARGET: PoolTarget = PoolTarget::Aarch64LinuxLlsc;

/// A checked, immutable archive. Its optional MKPREL02 records live in the
/// archive's meta entry, covered by the same signed digest as the code.
#[derive(Debug)]
pub struct PoolArchive<B = Vec<u8>> {
    bytes: B,
    seals: Vec<AppSeal>,
    receipts: u64,
    payload_blocks: u64,
}

impl<B: AsRef<[u8]>> PoolArchive<B> {
    pub fn open(bytes: B, strict: bool) -> Result<Self, String> {
        // The OTA verifier checks LL/SC, all cold references, and a strictly
        // ordered subset of unique, seal- and closure-bound observations.
        let mut buf = vec![0; 64 << 10];
        let mut seals = Vec::new();
        let mut complete = true;
        let mut rows = FunctionRows::new();
        let payload_blocks = pool::preflight_each(bytes.as_ref(), &mut buf, |index| {
            for row in index.bytes(Section::Apps).chunks_exact(AppEntry::LEN) {
                let app = AppEntry::decode(&mut WireReader::new(row))?;
                let seal = index.recipe(&app)?.seal;
                if strict {
                    complete &= seal.key.profile_digest == sealed(b"MKPPRF02", b"release")
                        && pool_o3_coverage(index, &seal, &NeverCancel)?.complete();
                }
                seals.push(seal);
            }
            for i in 0..index.count(Section::Functions) {
                add_function(&mut rows, index.function(i)?)?;
            }
            Ok(())
        }).map_err(|e| format!("MKPJCP02: {e}"))?;
        let mut reader = V2Reader::open(bytes.as_ref()).map_err(|e| e.to_string())?;
        let receipts = reader.entries().last().filter(|entry| entry.kind == V2Kind::Meta)
            .map_or(0, |entry| entry.len / ReleaseQualification::LEN as u64);
        // Given the subset check above, equality proves coverage of every app.
        if strict && receipts != seals.len() as u64 {
            return Err("strict release requires an MKPREL02 qualification for every app".into());
        }
        if !complete {
            return Err("strict release requires complete O3 coverage of the release profile".into());
        }
        // The root and pages were checked in preflight. Stream past them
        // without keeping another copy alongside the function rows.
        reader.read_with(&mut buf, |_| Ok(())).map_err(|e| e.to_string())?;
        reader.end_entry().map_err(|e| e.to_string())?;
        check_functions(&mut reader, rows).map_err(|e| format!("MKPJCP02: {e}"))?;
        if strict {
            while reader.current().is_some_and(|e| e.kind == V2Kind::Page) {
                reader.read_with(&mut buf, |_| Ok(())).map_err(|e| e.to_string())?;
                reader.end_entry().map_err(|e| e.to_string())?;
            }
            for _ in 0..receipts {
                let mut record = [0; ReleaseQualification::LEN];
                reader.read(&mut record).map_err(|e| e.to_string())?;
                let q = ReleaseQualification::decode(&record).map_err(|e| e.to_string())?;
                if q.verdict.required == 0 || q.verdict.first_present_us.is_none() {
                    return Err("strict release requires observed startup roots and first present".into());
                }
            }
        }
        Ok(Self { bytes, seals, receipts, payload_blocks })
    }

    pub fn bytes(&self) -> &[u8] { self.bytes.as_ref() }
    pub fn into_bytes(self) -> B { self.bytes }
    pub fn payload_blocks(&self) -> u64 { self.payload_blocks }
    pub fn summary(&self) -> String {
        format!("MKPJCP02 LL/SC, {} apps, {} MKPREL02 receipts, {} bytes", self.seals.len(), self.receipts, self.bytes().len())
    }

    pub fn has_app(&self, app: PoolApp) -> bool {
        self.seals.iter().any(|seal| seal.key.app_id_digest == pool_app_digest(app.id()))
    }

    pub fn primary(&self, commercial: bool) -> Result<PoolApp, String> {
        let primary = if commercial { PoolApp::Dso } else { PoolApp::Wm };
        if !self.has_app(primary) || (!commercial && self.has_app(PoolApp::Dso)) {
            return Err(format!("pool does not match the {} boot inputs", primary.id()));
        }
        Ok(primary)
    }

    /// Check the exact inputs available to the packager. Compiler and provider
    /// fingerprints stay bound to the observed seal and are probed by the JIT.
    /// `jit` is the resident image as an ELF file or in its `MKPLZ401` container.
    pub fn check_inputs(&self, jit: &[u8], std: &[u8], base: &[u8], commercial: Option<&[u8]>) -> Result<(), String> {
        let primary = self.primary(commercial.is_some())?;
        if !makepad_os_core::jit_manifest::fits_store_put(b"/sys/makepad-jit.elf", jit.len() as u64) {
            return Err("JIT image exceeds one Store put".into());
        }
        let elf = if lz4_boot::is_mkplz4(jit) { std::borrow::Cow::Owned(unpack_jit(jit)?) } else { std::borrow::Cow::Borrowed(jit) };
        check_elf_aarch64(&elf)?;
        let binary = lz4_boot::elf_merkle_sha256(&elf);
        let bundle = Bundle::parse(std).map_err(|e| format!("std bundle: {e:?}"))?;
        // relax-std-tree-v1, streamed in the bundle's checked path order.
        let mut hash = Sha256::new();
        hash.update(b"relax-std-tree-v1\0");
        for i in 0..bundle.len() {
            for part in [bundle.path(i), bundle.data(i)] {
                hash.update(&(part.len() as u64).to_le_bytes());
                hash.update(part);
            }
        }
        let std_digest = crate::hex(&hash.finalize());
        // Only the pack identities and overlay enter pristine_pool_source_seal.
        let inputs = PoolSealInputs {
            app: primary.id(), target: RIGOL_TARGET, profile: "release", cpu_features: 0,
            packs: SourcePacks { base: pack_identity(base)?, commercial: commercial.map(pack_identity).transpose()?, apps: None },
            overlay_diff_sha256: overlay_hasher().finalize(), std_digest: &std_digest, binary,
            cfgs: &[], codegen_id: [0; 16], front_id: [0; 16], codegen_opts_hash: 0, host_abi: [0; 32],
        };
        let source = pristine_pool_source_seal(&inputs).map_err(|e| e.to_string())?;
        for seal in &self.seals {
            if seal.source_seal != source.digest || seal.build_env_digest != sealed(b"MKPBIN02", &binary)
                || seal.std_digest != sealed(b"MKPSTD02", std_digest.as_bytes()) {
                return Err("pool has different JIT, std or source packs, or local edits".into());
            }
        }
        Ok(())
    }
}

// Packs and their frames arrive in order. Shared app pages can refer to
// the same record, including one that continues across several frames.
type FunctionRows = std::collections::BTreeMap<(FileId16, u64, u64), FunctionEntry>;

fn add_function(rows: &mut FunctionRows, f: FunctionEntry) -> Result<(), ArchiveError> {
    let loc = f.locator;
    if let Some(prev) = rows.insert((loc.pack_id, loc.frame_id, loc.raw_offset), f) {
        // Detached certificates have their own checked locators. Every
        // field we compare to the physical function must agree here.
        if (prev.locator.raw_len, prev.object_id, prev.fn_code_key, prev.cert_digest, prev.verdict)
            != (loc.raw_len, f.object_id, f.fn_code_key, f.cert_digest, f.verdict) {
            return Err(ArchiveError::Conflict("LL/SC function record"));
        }
    }
    Ok(())
}

/// Transport admission checks seals and frame spans. Also bind every function
/// row to the actual body before signing or installing. Decode each referenced
/// frame once, including frames outside the startup set.
fn check_functions(reader: &mut V2Reader<&[u8]>, rows: FunctionRows) -> Result<(), ArchiveError> {
    use makepad_os_core::pool_wire::{frame::{PackDirectory, PackLayout}, record::RecordKind, to_usize, WireError};
    let sha = |b: &[u8]| Digest32(crate::sha256(b));
    let mut rows = rows.into_values().peekable();
    let (mut stored, mut raw, mut split) = (Vec::new(), Vec::new(), Vec::new());
    while let Some(entry) = reader.current().copied().filter(|e| e.kind == V2Kind::Pack) {
        let mut head = [0; PackLayout::HEAD_LEN];
        reader.read(&mut head)?;
        let layout = PackLayout::parse(&head, entry.len)?;
        let (start, end) = layout.tables_range();
        let mut bytes = vec![0; to_usize(end - start, "pack tables")?];
        reader.read(&mut bytes)?;
        let directory = PackDirectory::open(&layout, bytes, &sha)?;
        let tables = directory.tables();
        // The record directory tiles the stream. Only one function can
        // straddle each boundary.
        let mut pending: Option<FunctionEntry> = None;
        for frame in tables.frames() {
            stored.resize(to_usize(frame.stored_len, "stored frame")?, 0);
            reader.read(&mut stored)?;
            let in_frame = |f: &FunctionEntry| f.locator.pack_id == entry.id && f.locator.frame_id == frame.frame_id;
            if pending.is_none() && !rows.peek().is_some_and(in_frame) { continue; }
            raw.resize(to_usize(frame.raw_len, "raw frame")?, 0);
            tables.decode_frame(frame.frame_id, &stored, &sha, &mut raw)?;
            if let Some(f) = pending {
                let len = to_usize(f.locator.raw_len, "function length")?;
                split.extend_from_slice(&raw[..raw.len().min(len - split.len())]);
                if split.len() == len {
                    check_function(&f, &split)?;
                    pending = None;
                }
            }
            while let Some(f) = rows.next_if(in_frame) {
                let first = directory.record_spans(f.object_id, RecordKind::Fn, &f.locator)?
                    .next().ok_or(ArchiveError::Conflict("missing function record"))?;
                let span = &raw[first.raw_offset as usize..first.raw_end(frame.raw_len)? as usize];
                if first.raw_len == f.locator.raw_len {
                    check_function(&f, span)?;
                } else {
                    if pending.replace(f).is_some() { return Err(ArchiveError::Conflict("overlapping function records")); }
                    let len = to_usize(f.locator.raw_len, "function length")?;
                    split.clear();
                    split.try_reserve_exact(len).map_err(|_| WireError::NoRoom { at: 0, need: len })?;
                    split.extend_from_slice(span);
                }
            }
        }
        if pending.is_some() { return Err(ArchiveError::Conflict("incomplete function record")); }
        reader.end_entry()?;
    }
    if rows.next().is_some() { return Err(ArchiveError::Conflict("missing function frame")); }
    Ok(())
}

fn check_function(f: &FunctionEntry, span: &[u8]) -> Result<(), ArchiveError> {
    use makepad_os_core::pool_wire::{record::{FnRecord, StampedFnRecord}, WireError};
    let body = match StampedFnRecord::decode_verified_parts(span, f.object_id, |parts| {
        let mut hash = Sha256::new();
        for part in parts { hash.update(part); }
        Digest32(hash.finalize())
    }) {
        Ok(rec) => rec.body,
        Err(WireError::BadVersion { found: 1 }) => {
            let body = FnRecord::decode_hot(span)?;
            if body.digest(&|b: &[u8]| Digest32(crate::sha256(b)))? != f.object_id {
                return Err(ArchiveError::Conflict("LL/SC function record"));
            }
            body
        }
        Err(e) => return Err(e.into()),
    };
    if body.target_arch != RIGOL_TARGET.arch() || RIGOL_TARGET.check_cpu_features(body.abi_flags).is_err()
        || body.object_id != f.object_id || body.fn_code_key != f.fn_code_key || body.cert_digest != f.cert_digest
        || body.verdict != f.verdict {
        return Err(ArchiveError::Conflict("LL/SC function record"));
    }
    Ok(())
}

fn sealed(domain: &[u8], value: &[u8]) -> Digest32 {
    let mut hash = Sha256::new();
    for part in [domain, value] {
        hash.update(&(part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    Digest32(hash.finalize())
}

fn pack_identity(bytes: &[u8]) -> Result<PackIdentity, String> {
    let h = GitPackExtentHeader::decode(bytes, bytes.len() as u64).map_err(|e| format!("git pack: {e:?}"))?;
    if h.flags & makepad_os_core::store::GIT_EXTENT_FLAG_THIN_OVERLAY != 0 {
        return Err("pool requires a clean base pack".into());
    }
    let id = PackIdentity::from_bytes(bytes).ok_or("missing git index trailer")?;
    let pack = &bytes[h.pack_offset as usize..][..h.pack_len as usize];
    let idx = &bytes[h.idx_offset as usize..][..h.idx_len as usize];
    let (body, trailer) = pack.split_last_chunk::<20>().ok_or("missing git pack trailer")?;
    if trailer[..] != id.idx_trailer[..20] || &sha1::sha1(body) != trailer
        || sha1::sha1(&idx[..idx.len() - 20]) != id.idx_trailer[20..] {
        return Err(format!("git pack or index checksum mismatch for {}", sha1::hex(&id.head)));
    }
    Ok(id)
}

/// Validate a raw pool only after signature and entry hashes were verified.
/// Compressed legacy entries retain their own content check at install time.
pub fn verified_pool(v: &VerifiedFile, strict: bool) -> Result<Option<PoolArchive>, String> {
    if !v.manifest().entry(names::JIT_CACHE).is_some_and(|e| e.compression == Compression::None) {
        return if strict { Err("strict release requires MKPJCP02".into()) } else { Ok(None) };
    }
    let read = |name| v.read_entry(name)?.ok_or_else(|| format!("package has no {name}"));
    let pool = PoolArchive::open(read(names::JIT_CACHE)?, strict)?;
    pool.check_inputs(&read(names::JIT_ELF)?, &read(names::STD_BUNDLE)?, &read(names::GIT_PACK)?,
        v.read_entry(names::COMMERCIAL_PACK)?.as_deref())?;
    Ok(Some(pool))
}

/// The store keys of a web client bundle and their values: `<app>/<file>` in it is
/// `/cache/wasm/<app>/<file>`, where the app looks for its client. Every app has the
/// `.meta.json` that makes its folder a client, and it comes after the files it names.
pub fn web_client_files(bytes: &[u8]) -> Result<Vec<(String, &[u8])>, String> {
    let bundle = Bundle::parse(bytes).map_err(|e| format!("not an MKPBDL01 bundle ({e:?})"))?;
    let plain = |s: &str| !s.is_empty() && !s.starts_with('.') && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    let mut files = Vec::with_capacity(bundle.len());
    for i in 0..bundle.len() {
        let path = String::from_utf8_lossy(bundle.path(i));
        match path.split_once('/') {
            Some((app, file)) if plain(app) && plain(file) => files.push((format!("/cache/wasm/{path}"), bundle.data(i))),
            _ => return Err(format!("{path:?} is not <app>/<file>")),
        }
    }
    let is_meta = |key: &str| key.ends_with(".meta.json");
    let app = |key: &str| key.rsplit_once('/').map(|(dir, _)| dir.to_owned());
    if let Some((key, _)) = files.iter().find(|(key, _)| !files.iter().any(|(meta, _)| is_meta(meta) && app(meta) == app(key))) {
        return Err(format!("{key} has no .meta.json beside it"));
    }
    if files.is_empty() { return Err("it holds no web client".into()); }
    files.sort_by_key(|(key, _)| is_meta(key));
    Ok(files)
}

/// What can be checked offline about one entry's content. Unknown names pass.
pub fn check_entry(name: &str, bytes: &[u8]) -> Result<(), String> {
    let result = match name {
        names::JIT_CACHE if bytes.starts_with(&V2_MAGIC) => PoolArchive::open(bytes, false).map(drop),
        names::JIT_ELF | names::JIT_CACHE if !lz4_boot::is_mkplz4(bytes) => Err("not an MKPLZ401 container".into()),
        names::JIT_ELF => check_jit(bytes),
        names::JIT_CACHE => crate::jit_cache::JitCache::unpack(bytes).and_then(|cache| {
            match cache.iter().find(|(key, _)| !crate::jit_cache::is_warm_key(key)) {
                Some((key, _)) => Err(format!("{key} is not a JIT cache key")),
                None => Ok(()),
            }
        }),
        names::STD_BUNDLE => Bundle::parse(bytes).map(|_| ()).map_err(|e| format!("not an MKPBDL01 bundle ({e:?})")),
        names::WEB_CLIENTS => web_client_files(bytes).map(drop),
        names::GIT_PACK | names::COMMERCIAL_PACK => GitPackExtentHeader::decode(bytes, bytes.len() as u64)
            .map(|_| ())
            .map_err(|e| format!("not a MakepadOS git pack ({e:?})")),
        names::RECOVERY if bytes.len() < ANDROID_PAGE || !bytes.starts_with(b"ANDROID!") => {
            Err("not an Android boot image".into())
        }
        names::KERNEL if bytes.get(IMAGE_MAGIC_OFFSET..IMAGE_MAGIC_OFFSET + 4) != Some(&IMAGE_MAGIC.to_le_bytes()[..]) => {
            Err("not an arm64 Image".into())
        }
        _ => Ok(()),
    };
    result.map_err(|e| format!("{name}: {e}"))
}

/// A minimal ELF64 AArch64 header followed by `body`, for tests on both sides.
#[doc(hidden)]
pub fn test_elf(body: &[u8]) -> Vec<u8> {
    let mut elf = vec![0u8; 64];
    elf[..4].copy_from_slice(b"\x7fELF");
    elf[4] = 2;
    elf[5] = 1;
    elf[6] = 1;
    elf[18..20].copy_from_slice(&EM_AARCH64.to_le_bytes());
    elf.extend_from_slice(body);
    elf
}

/// An `MKPLZ401` container that stores `raw` in uncompressed blocks, for tests on both sides.
#[doc(hidden)]
pub fn test_mkplz4(raw: &[u8]) -> Vec<u8> {
    use lz4_boot::{Lz4BootHeader, MKPLZ4_FLAG_BLOCK_CRC, MKPLZ4_FLAG_SHA256, MKPLZ4_HEADER_LEN, MKPLZ4_MIN_BLOCK_SIZE};
    let block = MKPLZ4_MIN_BLOCK_SIZE as usize;
    let chunks: Vec<&[u8]> = raw.chunks(block).collect();
    let header = Lz4BootHeader {
        version: lz4_boot::MKPLZ4_VERSION,
        flags: MKPLZ4_FLAG_SHA256 | MKPLZ4_FLAG_BLOCK_CRC,
        uncompressed_len: raw.len() as u64,
        block_size: block as u32,
        block_count: chunks.len() as u32,
        payload_sha256: crate::sha256(raw),
    };
    let mut head = [0u8; MKPLZ4_HEADER_LEN];
    header.write_to(&mut head);
    let mut out = head.to_vec();
    for c in &chunks {
        let len = c.len() as u32;
        out.extend(lz4_boot::encode_block_entry(len | lz4_boot::MKPLZ4_COMP_RAW_BIT, len, lz4_boot::crc32_ieee(c)));
    }
    for c in &chunks {
        out.extend_from_slice(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_page_functions_require_one_body_per_location() {
        use makepad_os_core::pool_wire::{FrameLocator, LoweringMode, TierRank, TierVerdict};
        let d = Digest32([2; 32]);
        let verdict = TierVerdict { rank: TierRank::O3Baseline, mode: LoweringMode::Normal, verified: true,
            provisional: false, counting_eligible: true, capped: false, profile_present: false, profile_gen: 0 };
        let locator = FrameLocator { pack_id: FileId16([3; 16]), frame_id: 7, raw_offset: 0, raw_len: 320 };
        let f = FunctionEntry { fn_code_key: d, cert_digest: d, object_id: d, verdict, locator,
            cert_locator: None, dep_summary_digest: d };
        let next = FunctionEntry { locator: FrameLocator { raw_offset: locator.raw_len, ..locator },
            object_id: Digest32([4; 32]), ..f };
        let mut rows = FunctionRows::new();
        for row in [next, f, f, next] { add_function(&mut rows, row).unwrap(); }
        assert_eq!(rows.values().copied().collect::<Vec<_>>(), [f, next]);
        let conflict = FunctionEntry { cert_digest: Digest32([5; 32]), ..f };
        assert!(matches!(add_function(&mut rows, conflict), Err(ArchiveError::Conflict("LL/SC function record"))));
    }

    #[test]
    fn entries_are_checked_by_content() {
        let elf = test_elf(&[7; 40_000]);
        check_jit(&elf).unwrap();
        let packed = test_mkplz4(&elf);
        assert_eq!(unpack_jit(&packed).unwrap(), elf, "raw blocks round-trip");
        check_entry(names::JIT_ELF, &packed).unwrap();
        assert!(check_entry(names::JIT_ELF, &elf).unwrap_err().contains("MKPLZ401"), "stored JIT is compressed");
        let mut x86 = elf.clone();
        x86[18..20].copy_from_slice(&62u16.to_le_bytes());
        assert!(check_jit(&x86).unwrap_err().contains("not AArch64"));
        assert!(check_jit(&test_mkplz4(&x86)).unwrap_err().contains("not AArch64"), "the ELF inside is checked");
        let mut elf32 = elf.clone();
        elf32[4] = 1;
        assert!(check_jit(&elf32).unwrap_err().contains("64-bit"));
        assert!(check_jit(&packed[..packed.len() - 1]).unwrap_err().contains("MKPLZ401"), "truncated container");
        let mut corrupt = packed.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(check_jit(&corrupt).is_err(), "a flipped payload byte fails the block CRC");
        assert!(check_entry(names::STD_BUNDLE, b"bundle").unwrap_err().contains("std-bundle"));
        assert!(check_entry(names::GIT_PACK, &[3; 300]).unwrap_err().contains("git pack"));
        assert!(check_entry(names::RECOVERY, &[0; 4096]).unwrap_err().contains("Android"));
        assert!(check_entry(names::KERNEL, &[0; 4096]).unwrap_err().contains("arm64"));
        check_entry(names::HOTLOAD_DOC, b"# any text").unwrap();
        let mut cache = crate::jit_cache::TableWriter::default();
        cache.push(&format!("/cache/codedb/{0}/{0}.meta", "ab".repeat(32)), &[3; 100]).unwrap();
        let cache = cache.finish().unwrap();
        check_entry(names::JIT_CACHE, &test_mkplz4(&cache)).unwrap();
        for retired in ["/cache/jit_code_snap.bin", "/cache/jit_boot_manifest.bin", "/cache/jit_baseline.seed", "/cache/relax/app.rcs"] {
            let mut table = crate::jit_cache::TableWriter::default();
            table.push(retired, &[3; 100]).unwrap();
            let err = check_entry(names::JIT_CACHE, &test_mkplz4(&table.finish().unwrap())).unwrap_err();
            assert!(err.contains(retired) && err.contains("not a JIT cache key"), "{err}");
        }
        assert!(check_entry(names::JIT_CACHE, &cache).unwrap_err().contains("MKPLZ401"), "stored compressed");
        assert!(check_entry(names::JIT_CACHE, &test_mkplz4(b"not a table")).unwrap_err().contains("jit-cache.pack: not a JIT cache table"));
    }
}
