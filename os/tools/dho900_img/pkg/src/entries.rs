//! Content checks for the well-known package entries, by name. `dho900-img` runs them when it
//! packs and before it installs; the desktop installer's Dry Run runs the same ones, so a
//! simulation refuses what the real run would refuse.
//!
//! What is checked offline: the JIT host is an AArch64 ELF64 (decompressed from its
//! `MKPLZ401` container, every block CRC and the payload SHA-256 verified on the way), the
//! standard library is an `MKPBDL01` bundle, the git packs have valid extent headers, the
//! recovery image starts with an Android boot header (the full loader check is
//! `dho900-img`'s `bootimg::verify`), the kernel carries the arm64 `Image` magic, and the warm
//! JIT cache is an LL/SC `MKPPOOL3` archive or a CodeDB bundle, and the web clients are an
//! `MKPBDL01` bundle of whole client folders.

use crate::pkg::{names, VerifiedFile};
use crate::jit_cache::{inspect_archive, ArchiveInfo, CodeDb, ARCHIVE_MAGIC};
use makepad_os_core::{
    jit_manifest::{overlay_hasher, pool_app_digest, PackIdentity, SourcePacks, PoolApp, PoolSealInputs, PoolTarget,
        ReleaseQualification, POOL_PROFILE},
    ota::Sha256,
    pool_wire::{Digest32, NeverCancel},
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

/// A checked, immutable `MKPPOOL3` archive for the scope, with the launches observed of it.
#[derive(Debug)]
pub struct PoolArchive<B = Vec<u8>> {
    bytes: B,
    info: ArchiveInfo,
    receipts: usize,
}

/// Whole `MKPREL03` records, one after the other.
pub fn qualifications(bytes: &[u8]) -> Result<Vec<ReleaseQualification>, String> {
    let (records, rest) = bytes.as_chunks::<{ ReleaseQualification::LEN }>();
    if records.is_empty() || !rest.is_empty() { return Err("expected whole MKPREL03 records".into()); }
    records.iter().map(|r| ReleaseQualification::decode(r).map_err(|e| e.to_string())).collect()
}

impl<B: AsRef<[u8]>> PoolArchive<B> {
    /// Checks every block of the archive, its apps' seals and CPU partition, and that each receipt
    /// observed this archive. A `strict` release is O3 throughout and has a receipt for every app.
    pub fn open(bytes: B, receipts: &[ReleaseQualification], strict: bool) -> Result<Self, String> {
        let info = inspect_archive(bytes.as_ref(), RIGOL_TARGET, None, &mut vec![0; 64 << 10], &NeverCancel)
            .map_err(|e| format!("MKPPOOL3: {e}"))?;
        for (i, q) in receipts.iter().enumerate() {
            q.covers(&info).map_err(|e| format!("MKPREL03: {e}"))?;
            if receipts[..i].iter().any(|p| p.seal.key == q.seal.key) { return Err("MKPREL03: two receipts for one app".into()); }
        }
        if strict {
            let release = sealed(b"MKPPRF02", POOL_PROFILE.as_bytes());
            if info.apps.iter().any(|app| !app.complete_o3 || app.seal.key.profile_digest != release) {
                return Err("strict release requires complete O3 coverage of the release profile".into());
            }
            // Distinct receipts of this archive's apps: equality covers every app.
            if receipts.len() != info.apps.len() {
                return Err("strict release requires an MKPREL03 qualification for every app".into());
            }
            if receipts.iter().any(|q| q.verdict.required == 0 || q.verdict.first_present_us.is_none()) {
                return Err("strict release requires observed startup roots and first present".into());
            }
        }
        Ok(Self { bytes, info, receipts: receipts.len() })
    }

    pub fn bytes(&self) -> &[u8] { self.bytes.as_ref() }
    pub fn into_bytes(self) -> B { self.bytes }
    /// What the receiver must find: the archive's root covers every byte of it.
    pub fn root(&self) -> Digest32 { self.info.root() }
    pub fn info(&self) -> &ArchiveInfo { &self.info }
    /// The blocks its file takes in a store.
    pub fn payload_blocks(&self) -> u64 { self.info.store_blocks().unwrap_or(u64::MAX) }
    pub fn summary(&self) -> String {
        format!("MKPPOOL3 LL/SC, {} apps, {} MKPREL03 receipts, {} bytes, root {}", self.info.apps.len(), self.receipts,
            self.bytes().len(), crate::hex(&self.root().0))
    }

    pub fn has_app(&self, app: PoolApp) -> bool {
        self.info.app(&pool_app_digest(app.id())).is_some()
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
        if !makepad_os_core::jit_manifest::fits_store_put(makepad_os_core::self_update::RESIDENT_KEY, jit.len() as u64) {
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
            app: primary.id(), target: RIGOL_TARGET, profile: POOL_PROFILE, cpu_features: 0,
            packs: SourcePacks { base: pack_identity(base)?, commercial: commercial.map(pack_identity).transpose()?, apps: None },
            overlay_diff_sha256: overlay_hasher().finalize(), std_digest: &std_digest, binary,
            cfgs: &[], codegen_id: [0; 16], front_id: [0; 16], codegen_opts_hash: 0, host_abi: [0; 32],
        };
        self.info.apps.iter().try_for_each(|app| inputs.check_pristine_seal(&app.seal)).map_err(|e| e.to_string())
    }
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

/// The archive a package carries, once its signature and entry hashes were verified: None for one
/// without a cache or with a CodeDB bundle, which is checked at install time.
pub fn verified_pool(v: &VerifiedFile, strict: bool) -> Result<Option<PoolArchive>, String> {
    let Some(cache) = v.read_entry(names::JIT_CACHE)?.filter(|bytes| bytes.starts_with(&ARCHIVE_MAGIC)) else {
        return if strict { Err("strict release requires an MKPPOOL3 archive".into()) } else { Ok(None) };
    };
    let read = |name| v.read_entry(name)?.ok_or_else(|| format!("package has no {name}"));
    let pool = PoolArchive::open(cache, &verified_receipts(v)?, strict)?;
    pool.check_inputs(&read(names::JIT_ELF)?, &read(names::STD_BUNDLE)?, &read(names::GIT_PACK)?,
        v.read_entry(names::COMMERCIAL_PACK)?.as_deref())?;
    Ok(Some(pool))
}

/// The observed launches a package carries.
pub fn verified_receipts(v: &VerifiedFile) -> Result<Vec<ReleaseQualification>, String> {
    v.read_entry(names::QUALIFICATION)?.map_or(Ok(Vec::new()), |bytes| qualifications(&bytes))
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
        names::JIT_CACHE if bytes.starts_with(&ARCHIVE_MAGIC) => PoolArchive::open(bytes, &[], false).map(drop),
        names::JIT_CACHE => CodeDb::open(bytes.to_vec()).map(drop),
        names::QUALIFICATION => qualifications(bytes).map(drop),
        names::JIT_ELF if !lz4_boot::is_mkplz4(bytes) => Err("not an MKPLZ401 container".into()),
        names::JIT_ELF => check_jit(bytes),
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
        let seal = "ab".repeat(32);
        let bundle = |files: &[(&str, &[u8])]| {
            let files: Vec<_> = files.iter().map(|&(path, data)| (path.as_bytes(), data)).collect();
            let mut out = vec![0; makepad_os_core::store::bundle_len(files.iter().map(|(p, d)| (p.len(), d.len())))];
            makepad_os_core::store::bundle_encode(&files, &mut out).unwrap();
            out
        };
        let (meta, root) = (format!("{seal}/{seal}.meta"), format!("{seal}/root"));
        check_entry(names::JIT_CACHE, &bundle(&[(&meta, &[3; 100]), (&root, &[4; 20])])).unwrap();
        assert!(check_entry(names::JIT_CACHE, &bundle(&[(&meta, &[3; 100])])).unwrap_err().contains("has no root"));
        assert!(check_entry(names::JIT_CACHE, &bundle(&[("jit_code_snap.bin", &[3; 100])])).unwrap_err().contains("not a CodeDB file"));
        for retired in [&b"MKPJCP01"[..], b"MKPJCP02", b"not a cache"] {
            assert!(check_entry(names::JIT_CACHE, &[retired, &[0; 400]].concat()).unwrap_err().contains("jit-cache.pack: not a CodeDB bundle"));
        }
        assert!(check_entry(names::QUALIFICATION, b"MKPREL02").unwrap_err().contains("whole MKPREL03 records"));
    }
}
