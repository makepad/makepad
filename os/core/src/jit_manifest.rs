#![forbid(unsafe_code)]
//! The Relax JIT's launch identity (the `MKPJIT01` fields, kept in memory) and the v2 code
//! pool's keys, seals and release qualification.
//!
//! Architecture-neutral, `no_std + alloc` core shared between the resident `makepad-jit` host
//! (`os/jit_host/src/jit_cache.rs`), the installers and host unit tests.

use alloc::string::String;
use alloc::vec::Vec;
use crate::abi::crc32_ieee;
use crate::ota::{Sha256, STORE_PUT_MAX_BYTES};
use crate::pool_wire::index::Index;
use crate::pool_wire::recipe::{AppKey, AppSeal};
use crate::pool_wire::record::{TargetArch, ABI_A64_LSE};
use crate::pool_wire::{Cancel, Digest32, FileId16, FrontStatus, GenTuple, LaunchVerdict, PoolFile, PoolFileKind, SliceWriter, WireError,
    WireReader, WireWriter};
use crate::store::GitPackExtentHeader;
use core::fmt;

mod baseline;
pub use baseline::{baseline_seed, baseline_rows, check_warm_pairing, decode_baseline_seed_bytes, pool_o3_coverage, warm_apps,
    warm_pairing_digest, O3Coverage, PoolApp, JIT_BASELINE_SEED_PATH};
mod pool_boot;
pub use pool_boot::{check_receiver_pal, check_seal_against_manifest, optional_imports, receiver_cpu_features, receiver_seal_inputs,
    select_pool_app, PoolBootRefusal, POOL_BOOT_MIN_PAL, POOL_PROFILE};

pub const JIT_MANIFEST_PATH: &str = "/cache/jit_boot_manifest.bin";
pub const JIT_CACHE_DIR: &str = "/cache/relax";
pub const JIT_CODE_SNAP_PATH: &str = "/cache/jit_code_snap.bin";
pub const JIT_MANIFEST_MAGIC: [u8; 8] = *b"MKPJIT01";
pub const JIT_MANIFEST_VERSION: u32 = 1;
pub const JIT_MANIFEST_BYTES: usize = 192;

/// A retired manifest's flag: its snapshot was replaced in the same commit. Store inspection
/// still reports it.
pub const JIT_FLAG_SNAPSHOT_RECORDED: u32 = 1 << 2;

pub const JIT_CACHE_BUDGET_MIN: u64 = 32 << 20;
pub const JIT_CACHE_BUDGET_MAX: u64 = 16 << 30;
/// Conservative fallback budget (56 MiB, matching the 160 MiB Rigol SD store cap) when the kernel
/// PAL does not yet report total store capacity.
pub const JIT_CACHE_BUDGET_DEFAULT: u64 = 56 << 20;
pub const JIT_CACHE_COW_HEADROOM: u64 = 20 << 20;
pub const JIT_CACHE_COW_HEADROOM_LARGE: u64 = 128 << 20;
pub const JIT_CACHE_LARGE_STORE_BYTES: u64 = 512 << 20;

const CRC_OFFSET: usize = 188;

/// Fixed-size 192-byte little-endian boot cache envelope persisted at `/cache/jit_boot_manifest.bin`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JitBootManifest {
    pub magic: [u8; 8],                     // [0..8]   b"MKPJIT01"
    pub version: u32,                       // [8..12]  1
    pub flags: u32,                         // [12..16] JIT_FLAG_*
    pub app_id_hash: u64,                   // [16..24] SipHash("dso" | "wm" | manifest_rel_path)
    pub target_tag_hash: u64,               // [24..32] SipHash(relax_compiler::codegen_id::target_tag())
    pub relax_codegen_id: [u8; 16],         // [32..48] relax_compiler::codegen_id::id().to_le_bytes()
    pub relax_front_id: [u8; 16],           // [48..64] relax_compiler::codegen_id::front_id().to_le_bytes()
    pub git_head_oid: [u8; 20],             // [64..84] mounted commit identity (packed_git_oids)
    pub git_root_tree_oid: [u8; 20],        // [84..104] mounted tree identity (packed_git_oids)
    pub overlay_diff_sha256: [u8; 32],      // [104..136] SHA-256 of sorted /overlay/src/* + /overlay/deleted/*
    pub provided_host_abi_sha256: [u8; 32], // [136..168] SHA-256 of provided::binding_identities + host C-ABI symbol signatures + KernelPal version/arch
    pub codegen_opts_hash: u64,             // [168..176] FNV-1a of the selected Relax tier
    pub startup_slot_count: u32,            // [176..180] number of slots captured in Relax startup image
    pub last_cold_compile_ms: u32,          // [180..184] telemetry for Galaxy progress estimation
    pub last_warm_load_ms: u32,             // [184..188] telemetry
    pub crc32: u32,                         // [188..192] IEEE CRC-32 over bytes [0..188]
}

const _: () = {
    assert!(core::mem::size_of::<JitBootManifest>() == JIT_MANIFEST_BYTES);
    assert!(core::mem::offset_of!(JitBootManifest, magic) == 0);
    assert!(core::mem::offset_of!(JitBootManifest, version) == 8);
    assert!(core::mem::offset_of!(JitBootManifest, flags) == 12);
    assert!(core::mem::offset_of!(JitBootManifest, app_id_hash) == 16);
    assert!(core::mem::offset_of!(JitBootManifest, target_tag_hash) == 24);
    assert!(core::mem::offset_of!(JitBootManifest, relax_codegen_id) == 32);
    assert!(core::mem::offset_of!(JitBootManifest, relax_front_id) == 48);
    assert!(core::mem::offset_of!(JitBootManifest, git_head_oid) == 64);
    assert!(core::mem::offset_of!(JitBootManifest, git_root_tree_oid) == 84);
    assert!(core::mem::offset_of!(JitBootManifest, overlay_diff_sha256) == 104);
    assert!(core::mem::offset_of!(JitBootManifest, provided_host_abi_sha256) == 136);
    assert!(core::mem::offset_of!(JitBootManifest, codegen_opts_hash) == 168);
    assert!(core::mem::offset_of!(JitBootManifest, startup_slot_count) == 176);
    assert!(core::mem::offset_of!(JitBootManifest, last_cold_compile_ms) == 180);
    assert!(core::mem::offset_of!(JitBootManifest, last_warm_load_ms) == 184);
    assert!(core::mem::offset_of!(JitBootManifest, crc32) == CRC_OFFSET);
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheMissReason {
    MissingManifest,
    CorruptManifestCrc,
    VersionMismatch,
    AppMismatch,
    TargetArchMismatch,
    CompilerAbiChanged,
    GitTreeChanged,
    OverlayChanged,
    HostAbiChanged,
    CodegenOptsChanged,
    StartupStoreMissing,
}

#[derive(Clone, Debug)]
pub struct HostAbiDescriptor {
    pub pal_version: u32,
    /// `(crate_name, ProvidedCrate.binding)` — sorted canonically before hashing.
    pub provided_bindings: Vec<(String, u64)>,
    /// `(symbol_name, canonical_sig_str)` — sorted canonically before hashing.
    pub host_c_abi_exports: Vec<(&'static str, &'static str)>,
}

impl JitBootManifest {
    /// A failed refresh can leave an older file with a valid source seal.
    /// Only the committed manifest knows whether that file is still current.
    pub fn has_code_snapshot(&self) -> bool {
        self.flags & JIT_FLAG_SNAPSHOT_RECORDED != 0
    }

    /// Encodes all 192 bytes in explicit little-endian order with freshly computed IEEE CRC-32
    /// over `[0..188]`.
    pub fn to_bytes(&self) -> [u8; JIT_MANIFEST_BYTES] {
        let mut out = [0u8; JIT_MANIFEST_BYTES];
        out[0..8].copy_from_slice(&self.magic);
        out[8..12].copy_from_slice(&self.version.to_le_bytes());
        out[12..16].copy_from_slice(&self.flags.to_le_bytes());
        out[16..24].copy_from_slice(&self.app_id_hash.to_le_bytes());
        out[24..32].copy_from_slice(&self.target_tag_hash.to_le_bytes());
        out[32..48].copy_from_slice(&self.relax_codegen_id);
        out[48..64].copy_from_slice(&self.relax_front_id);
        out[64..84].copy_from_slice(&self.git_head_oid);
        out[84..104].copy_from_slice(&self.git_root_tree_oid);
        out[104..136].copy_from_slice(&self.overlay_diff_sha256);
        out[136..168].copy_from_slice(&self.provided_host_abi_sha256);
        out[168..176].copy_from_slice(&self.codegen_opts_hash.to_le_bytes());
        out[176..180].copy_from_slice(&self.startup_slot_count.to_le_bytes());
        out[180..184].copy_from_slice(&self.last_cold_compile_ms.to_le_bytes());
        out[184..188].copy_from_slice(&self.last_warm_load_ms.to_le_bytes());
        let crc = crc32_ieee(&out[..CRC_OFFSET]);
        out[CRC_OFFSET..JIT_MANIFEST_BYTES].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// Recomputes and stores `self.crc32` in place, returning the finalized 192-byte encoding.
    pub fn finalize_crc(&mut self) -> [u8; JIT_MANIFEST_BYTES] {
        let bytes = self.to_bytes();
        self.crc32 = u32::from_le_bytes(bytes[CRC_OFFSET..JIT_MANIFEST_BYTES].try_into().unwrap());
        bytes
    }

    /// Decodes a 192-byte record. Validates IEEE CRC-32 over `[0..188]` FIRST (so every single
    /// bit flip across `[0..192*8)` returns `Err(CorruptManifestCrc)`), then validates magic
    /// (`MKPJIT01`) and version (`1`).
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CacheMissReason> {
        if bytes.len() != JIT_MANIFEST_BYTES {
            return Err(CacheMissReason::CorruptManifestCrc);
        }
        let stored_crc = u32::from_le_bytes(bytes[CRC_OFFSET..JIT_MANIFEST_BYTES].try_into().unwrap());
        let computed_crc = crc32_ieee(&bytes[..CRC_OFFSET]);
        if stored_crc != computed_crc {
            return Err(CacheMissReason::CorruptManifestCrc);
        }
        let magic: [u8; 8] = bytes[0..8].try_into().unwrap();
        if magic != JIT_MANIFEST_MAGIC {
            return Err(CacheMissReason::CorruptManifestCrc);
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != JIT_MANIFEST_VERSION {
            return Err(CacheMissReason::VersionMismatch);
        }
        Ok(Self {
            magic,
            version,
            flags: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
            app_id_hash: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            target_tag_hash: u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
            relax_codegen_id: bytes[32..48].try_into().unwrap(),
            relax_front_id: bytes[48..64].try_into().unwrap(),
            git_head_oid: bytes[64..84].try_into().unwrap(),
            git_root_tree_oid: bytes[84..104].try_into().unwrap(),
            overlay_diff_sha256: bytes[104..136].try_into().unwrap(),
            provided_host_abi_sha256: bytes[136..168].try_into().unwrap(),
            codegen_opts_hash: u64::from_le_bytes(bytes[168..176].try_into().unwrap()),
            startup_slot_count: u32::from_le_bytes(bytes[176..180].try_into().unwrap()),
            last_cold_compile_ms: u32::from_le_bytes(bytes[180..184].try_into().unwrap()),
            last_warm_load_ms: u32::from_le_bytes(bytes[184..188].try_into().unwrap()),
            crc32: stored_crc,
        })
    }
}

/// Pure-Rust deterministic SipHash-2-4 with fixed domain-separated keys (stable across builds and
/// architectures).
fn siphash24(domain: &[u8], data: &[u8]) -> u64 {
    const K0: u64 = 0x4d4b_504a_4954_3031; // "MKPJIT01"
    const K1: u64 = 0x5245_4c41_5843_4143; // "RELAXCAC"

    let mut v0 = 0x736f_6d65_7073_6575u64 ^ K0;
    let mut v1 = 0x646f_7261_6e64_6f6du64 ^ K1;
    let mut v2 = 0x6c79_6765_6e65_7261u64 ^ K0;
    let mut v3 = 0x7465_6462_7974_6573u64 ^ K1;

    #[inline(always)]
    fn sipround(v0: &mut u64, v1: &mut u64, v2: &mut u64, v3: &mut u64) {
        *v0 = v0.wrapping_add(*v1);
        *v1 = v1.rotate_left(13);
        *v1 ^= *v0;
        *v0 = v0.rotate_left(32);
        *v2 = v2.wrapping_add(*v3);
        *v3 = v3.rotate_left(16);
        *v3 ^= *v2;
        *v0 = v0.wrapping_add(*v3);
        *v3 = v3.rotate_left(21);
        *v3 ^= *v0;
        *v2 = v2.wrapping_add(*v1);
        *v1 = v1.rotate_left(17);
        *v1 ^= *v2;
        *v2 = v2.rotate_left(32);
    }

    let mut total_len = 0usize;
    let mut buf = [0u8; 8];
    let mut used = 0usize;
    let mut feed = |slice: &[u8]| {
        total_len = total_len.wrapping_add(slice.len());
        let mut s = slice;
        if used != 0 {
            let take = (8 - used).min(s.len());
            buf[used..used + take].copy_from_slice(&s[..take]);
            used += take;
            s = &s[take..];
            if used == 8 {
                let m = u64::from_le_bytes(buf);
                v3 ^= m;
                sipround(&mut v0, &mut v1, &mut v2, &mut v3);
                sipround(&mut v0, &mut v1, &mut v2, &mut v3);
                v0 ^= m;
                used = 0;
            }
        }
        while s.len() >= 8 {
            let m = u64::from_le_bytes(s[..8].try_into().unwrap());
            v3 ^= m;
            sipround(&mut v0, &mut v1, &mut v2, &mut v3);
            sipround(&mut v0, &mut v1, &mut v2, &mut v3);
            v0 ^= m;
            s = &s[8..];
        }
        if !s.is_empty() {
            buf[..s.len()].copy_from_slice(s);
            used = s.len();
        }
    };

    feed(&(domain.len() as u64).to_le_bytes());
    feed(domain);
    feed(&(data.len() as u64).to_le_bytes());
    feed(data);

    let mut last = ((total_len & 0xff) as u64) << 56;
    for (i, &b) in buf[..used].iter().enumerate() {
        last |= (b as u64) << (i * 8);
    }
    v3 ^= last;
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= last;

    v2 ^= 0xff;
    for _ in 0..4 {
        sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    }
    v0 ^ v1 ^ v2 ^ v3
}

pub fn hash_app_id(app_id: &str) -> u64 {
    siphash24(b"mkp-jit-app", app_id.as_bytes())
}

pub fn hash_target_tag(target_tag: &str) -> u64 {
    siphash24(b"mkp-jit-target", target_tag.as_bytes())
}

/// What code generation the cache entries were made with (the manifest's `codegen_opts_hash`).
pub fn codegen_opts_hash(o3: bool) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let tier = if o3 { b"o3".as_slice() } else { b"tier0" };
    for b in b"relax-ahead:".iter().chain(tier).copied() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn hash_field(h: &mut Sha256, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

fn hash_target(h: &mut Sha256, cfgs: &[impl AsRef<str>], target: &str) {
    h.update(&(cfgs.len() as u64).to_le_bytes());
    for cfg in cfgs { hash_field(h, cfg.as_ref().as_bytes()); }
    hash_field(h, target.as_bytes());
}

/// Finalize directly for a release with no overlays.
pub fn overlay_hasher() -> Sha256 {
    let mut h = Sha256::new();
    h.update(b"MKPOVLY2");
    h
}

const fn target_arch_str() -> &'static str {
    #[cfg(target_arch = "aarch64")]
    { "aarch64" }
    #[cfg(target_arch = "x86_64")]
    { "x86_64" }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    { "unknown" }
}

/// Computes the canonical SHA-256 of the host ABI surface (`KernelPalTable` version + target
/// architecture + sorted provided-crate bindings + sorted host C-ABI export signatures).
///
/// Intentionally excludes process-specific addresses and native function body internals so
/// fixing a bug inside `hal_mali.rs` or `dho900_bridge.rs` without changing any signature or
/// layout keeps the JIT cache 100% WARM.
pub fn compute_host_abi_sha256(desc: &HostAbiDescriptor) -> [u8; 32] {
    compute_host_abi_sha256_for_arch(desc, target_arch_str())
}

/// Use the architecture of the ELF that provides the bindings, e.g. `aarch64` or `x86_64`.
pub fn compute_host_abi_sha256_for_arch(desc: &HostAbiDescriptor, arch: &str) -> [u8; 32] {
    let mut bindings: Vec<(&str, u64)> = desc
        .provided_bindings
        .iter()
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    bindings.sort_unstable();

    let mut exports: Vec<(&str, &str)> = desc.host_c_abi_exports.clone();
    exports.sort_unstable();

    let mut h = Sha256::new();
    h.update(b"MKPHABI1");
    h.update(&desc.pal_version.to_le_bytes());
    hash_field(&mut h, arch.as_bytes());

    h.update(&(bindings.len() as u64).to_le_bytes());
    for (name, binding) in bindings {
        hash_field(&mut h, name.as_bytes());
        h.update(&binding.to_le_bytes());
    }

    h.update(&(exports.len() as u64).to_le_bytes());
    for (sym, sig) in exports {
        hash_field(&mut h, sym.as_bytes());
        hash_field(&mut h, sig.as_bytes());
    }

    h.finalize()
}

pub use makepad_os_abi::host_exports::*;

/// The store key that picks the app an ARM64 store boots: `dso` or `wm`.
pub const BOOT_APP_KEY: &str = "/boot/app";

/// The app an ARM64 (Rigol) store boots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootApp {
    /// `makepad-dso` from the commercial pack.
    Dso,
    /// `makepad-app-wm` from the base pack.
    Wm,
}

impl BootApp {
    /// What a store boots when `BOOT_APP_KEY` names nothing it holds: the oscilloscope, since on
    /// the device the WM does not start `makepad-dso` as one of its apps.
    pub const DEFAULT: BootApp = BootApp::Dso;

    /// `BOOT_APP_KEY`'s text: `dso` or `wm`, any case, surrounding whitespace ignored.
    pub fn parse(text: &str) -> Option<BootApp> {
        let name = text.trim();
        if name.eq_ignore_ascii_case("dso") {
            Some(BootApp::Dso)
        } else if name.eq_ignore_ascii_case("wm") {
            Some(BootApp::Wm)
        } else {
            None
        }
    }

    /// The app to boot: the one asked for when the store holds it, else `DEFAULT`, else the other
    /// one the store holds; `None` when it holds neither.
    pub fn choose(wanted: Option<BootApp>, has_dso: bool, has_wm: bool) -> Option<BootApp> {
        let held = |app: BootApp| match app {
            BootApp::Dso => has_dso,
            BootApp::Wm => has_wm,
        };
        let other = match BootApp::DEFAULT {
            BootApp::Dso => BootApp::Wm,
            BootApp::Wm => BootApp::Dso,
        };
        [wanted, Some(BootApp::DEFAULT), Some(other)].into_iter().flatten().find(|&app| held(app))
    }
}

/// The git identity the boot manifest records for `/src`: `base` (the `MKPGIT01` pack's oid) as
/// it is when no second pack is mounted, else the first 20 bytes of
/// SHA-256(`domain` || `base` || `commercial`), so a change to either repository's commit or tree
/// changes it. Constant time: no file is read.
pub fn combine_git_oids(base: [u8; 20], commercial: Option<[u8; 20]>, domain: &[u8]) -> [u8; 20] {
    match commercial {
        None => base,
        Some(comm) => {
            let mut h = Sha256::new();
            h.update(domain);
            h.update(&base);
            h.update(&comm);
            let digest = h.finalize();
            let mut out = [0u8; 20];
            out.copy_from_slice(&digest[..20]);
            out
        }
    }
}

/// The fast manifest probe and source seal must see the same mounts.
/// Each mount has its own domain. An absent pack preserves earlier keys.
pub fn packed_git_oids(
    head: [u8; 20], tree: [u8; 20], commercial: Option<([u8; 20], [u8; 20])>, apps: Option<([u8; 20], [u8; 20])>,
) -> ([u8; 20], [u8; 20]) {
    let head = combine_git_oids(head, commercial.map(|(h, _)| h), b"MKPGIT-HEAD2");
    let tree = combine_git_oids(tree, commercial.map(|(_, t)| t), b"MKPGIT-TREE2");
    (
        combine_git_oids(head, apps.map(|(h, _)| h), b"MKPGIT-APPS-HEAD"),
        combine_git_oids(tree, apps.map(|(_, t)| t), b"MKPGIT-APPS-TREE"),
    )
}

/// A sparse pack can expose different paths at the same commit. The index trailer names
/// the materialized pack and its index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackIdentity {
    pub head: [u8; 20],
    pub root: [u8; 20],
    pub idx_trailer: [u8; 40],
}

impl PackIdentity {
    /// Read just the index trailer after validating the extent header.
    pub fn from_header(
        header: &GitPackExtentHeader, read_trailer: impl FnOnce(u64) -> Option<[u8; 40]>,
    ) -> Option<Self> {
        let off = header.idx_offset.checked_add(header.idx_len.checked_sub(40)?)?;
        Some(Self {
            head: header.head_commit_oid,
            root: header.root_tree_oid,
            idx_trailer: read_trailer(off)?,
        })
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let header = GitPackExtentHeader::decode(bytes, bytes.len() as u64).ok()?;
        Self::from_header(&header, |off| bytes.get(usize::try_from(off).ok()?..)?.first_chunk().copied())
    }

    fn hash_into(&self, h: &mut Sha256) {
        h.update(&self.head);
        h.update(&self.root);
        h.update(&self.idx_trailer);
    }
}

/// The mounted Git sources shared by the front, boot and code caches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourcePacks {
    pub base: PackIdentity,
    pub commercial: Option<PackIdentity>,
    pub apps: Option<PackIdentity>,
}

impl SourcePacks {
    pub fn oids(&self) -> ([u8; 20], [u8; 20]) {
        let pair = |p: PackIdentity| (p.head, p.root);
        packed_git_oids(self.base.head, self.base.root, self.commercial.map(pair), self.apps.map(pair))
    }

    fn hash_into(&self, h: &mut Sha256) {
        self.base.hash_into(h);
        h.update(&[u8::from(self.commercial.is_some())]);
        if let Some(c) = &self.commercial { c.hash_into(h); }
        if let Some(a) = &self.apps {
            h.update(b"MKPGIT-APPS");
            a.hash_into(h);
        }
    }

    fn measured(&self) -> bool {
        let valid = |p: PackIdentity| p.head != [0; 20] && p.root != [0; 20];
        valid(self.base) && self.commercial.is_none_or(valid) && self.apps.is_none_or(valid)
    }
}

/// Hashes every key under `prefix` with its value, in sorted order, and returns how many there
/// are. `list` returns NUL-separated names. A failed enumeration or read returns None: it
/// cannot certify an empty prefix.
fn hash_store_prefix(
    h: &mut Sha256, prefix: &[u8], list: &impl Fn(&[u8]) -> Option<Vec<u8>>, get: &impl Fn(&[u8]) -> Option<Vec<u8>>,
) -> Option<u64> {
    let keys = list(prefix)?;
    let mut names: Vec<_> = keys.split(|b| *b == 0).filter(|k| !k.is_empty()).collect();
    names.sort_unstable();
    hash_field(h, prefix);
    h.update(&(names.len() as u64).to_le_bytes());
    for name in &names {
        hash_field(h, name);
        hash_field(h, &get(name)?);
    }
    Some(names.len() as u64)
}

/// Bind the mounted packs and effective source edits to the front, provided and unit caches.
/// The store lists NUL-separated names. A failed enumeration or read cannot certify an empty prefix.
pub fn boot_tree_key_with_store(
    sources: &SourcePacks, manifest: &JitBootManifest,
    std_digest: &str, cfgs: &[impl AsRef<str>], target: &str,
    list: impl Fn(&[u8]) -> Option<Vec<u8>>, get: impl Fn(&[u8]) -> Option<Vec<u8>>,
) -> Option<[u8; 32]> {
    if !sources.measured() || sources.oids() != (manifest.git_head_oid, manifest.git_root_tree_oid) { return None; }
    let hash_prefix = |h: &mut Sha256, prefix: &[u8]| hash_store_prefix(h, prefix, &list, &get).map(|_| ());

    let mut packs = Sha256::new();
    packs.update(b"MKPPACK1");
    sources.hash_into(&mut packs);
    // Delta packs and direct source keys may expose paths absent from the mounted packs.
    hash_prefix(&mut packs, b"/git/packs/manifest.bin")?;
    hash_prefix(&mut packs, b"/src/")?;
    hash_field(&mut packs, std_digest.as_bytes());

    let mut overlay = Sha256::new();
    overlay.update(&manifest.overlay_diff_sha256);
    hash_prefix(&mut overlay, b"/overlay/src/")?;
    hash_prefix(&mut overlay, b"/overlay/deleted/")?;

    let mut tree = Sha256::new();
    tree.update(b"MKPTREE01");
    tree.update(&sources.base.head);
    tree.update(&sources.base.root);
    tree.update(&packs.finalize());
    tree.update(&overlay.finalize());
    tree.update(&manifest.relax_front_id);
    hash_target(&mut tree, cfgs, target);
    Some(tree.finalize())
}

/// Auto-sizes the `/cache/relax` byte budget from `store_free_bytes()` (`Some((free, total))`):
/// Keep half the store for other users and reserve free space for copy-on-write commits.
pub fn auto_cache_budget_bytes(store_stats: Option<(u64, u64)>) -> u64 {
    match store_stats {
        Some((free_bytes, total_bytes)) if total_bytes > 0 => {
            let headroom = if total_bytes >= JIT_CACHE_LARGE_STORE_BYTES {
                JIT_CACHE_COW_HEADROOM_LARGE
            } else {
                JIT_CACHE_COW_HEADROOM
            };
            let pct_cap = total_bytes / 2;
            let free_cap = free_bytes.saturating_sub(headroom);
            pct_cap.min(free_cap).clamp(JIT_CACHE_BUDGET_MIN, JIT_CACHE_BUDGET_MAX)
        }
        _ => JIT_CACHE_BUDGET_DEFAULT,
    }
}

// ------------------------------------------------------------ v2 code pool (`MKPJIT02`)
//
// The v2 pool (`/cache/code/`, [`crate::pool_wire`]) holds immutable packs and index roots and
// one 192-byte selector. Each app's recipe in an index root carries an [`AppSeal`]. The seal binds
// every input the `MKPJIT01` manifest and tree key above bind. Each input goes into exactly one
// seal field, so a refusal can name what changed. Nothing here reads `MKPJIT01` bytes.

/// The pool's one mutable key: the `MKPJIT02` selector. An absent key is a cold store.
pub const POOL_SELECTOR_KEY: &str = "/cache/code/selector.bin";
/// Immutable packs: the prefix, the pack id as 32 lowercase hex digits, the suffix.
pub const POOL_PACK_PREFIX: &str = "/cache/code/packs/";
pub const POOL_PACK_SUFFIX: &str = ".pack";
/// Immutable index roots, named the same way.
pub const POOL_INDEX_PREFIX: &str = "/cache/code/indices/";
pub const POOL_INDEX_SUFFIX: &str = ".idx";
const POOL_ID_HEX: usize = 2 * FileId16::LEN;
const POOL_PACK_KEY_LEN: usize = POOL_PACK_PREFIX.len() + POOL_ID_HEX + POOL_PACK_SUFFIX.len();
const POOL_INDEX_KEY_LEN: usize = POOL_INDEX_PREFIX.len() + POOL_ID_HEX + POOL_INDEX_SUFFIX.len();
/// The longest pool file key.
pub const POOL_KEY_MAX: usize = if POOL_PACK_KEY_LEN > POOL_INDEX_KEY_LEN { POOL_PACK_KEY_LEN } else { POOL_INDEX_KEY_LEN };

const fn pool_key_parts(kind: PoolFileKind) -> (&'static str, &'static str) {
    match kind {
        PoolFileKind::Pack => (POOL_PACK_PREFIX, POOL_PACK_SUFFIX),
        PoolFileKind::Index => (POOL_INDEX_PREFIX, POOL_INDEX_SUFFIX),
    }
}

/// A pool file's store key, held on the stack.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PoolKey {
    bytes: [u8; POOL_KEY_MAX],
    len: usize,
}

impl PoolKey {
    pub fn of(file: PoolFile) -> PoolKey {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let (prefix, suffix) = pool_key_parts(file.kind);
        let mut key = PoolKey { bytes: [0; POOL_KEY_MAX], len: 0 };
        let mut push = |b: u8| {
            key.bytes[key.len] = b;
            key.len += 1;
        };
        prefix.bytes().for_each(&mut push);
        for b in file.id.0 {
            push(HEX[usize::from(b >> 4)]);
            push(HEX[usize::from(b & 15)]);
        }
        suffix.bytes().for_each(&mut push);
        key
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(self.as_bytes()).unwrap_or("")
    }
}

impl fmt::Debug for PoolKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for PoolKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The pool file `key` names. A valid key is a pool prefix, exactly 32 lowercase hex digits of a
/// nonzero id, and the matching suffix. Any other key names nothing: a traversal, an upper-case
/// or short id, another directory or a selector.
pub fn parse_pool_key(key: &str) -> Option<PoolFile> {
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    for kind in [PoolFileKind::Pack, PoolFileKind::Index] {
        let (prefix, suffix) = pool_key_parts(kind);
        let Some(hex) = key.strip_prefix(prefix).and_then(|rest| rest.strip_suffix(suffix)) else { continue };
        if hex.len() != POOL_ID_HEX {
            return None;
        }
        let mut id = FileId16::ZERO;
        for (out, pair) in id.0.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
            *out = nibble(pair[0])? << 4 | nibble(pair[1])?;
        }
        return (!id.is_zero()).then_some(PoolFile { kind, id });
    }
    None
}

/// Whether one Store put holds `key` and a `value_len`-byte value. The put carries a 4-byte key
/// length, the key and the value; their checked sum must stay within [`STORE_PUT_MAX_BYTES`].
pub fn fits_store_put(key: &[u8], value_len: u64) -> bool {
    4u64.checked_add(key.len() as u64).and_then(|n| n.checked_add(value_len)).is_some_and(|n| n <= STORE_PUT_MAX_BYTES as u64)
}

/// [`WireWriter`] over a growing byte vector, independent of the wire crate's `alloc` feature.
pub(crate) struct VecWriter<'a>(pub &'a mut Vec<u8>);

impl WireWriter for VecWriter<'_> {
    fn put(&mut self, bytes: &[u8]) -> Result<(), WireError> {
        self.0.try_reserve(bytes.len()).map_err(|_| WireError::NoRoom { at: self.0.len(), need: bytes.len() })?;
        self.0.extend_from_slice(bytes);
        Ok(())
    }
}

/// [`WireWriter`] that hashes what is written to it.
struct HashWriter(Sha256);

impl WireWriter for HashWriter {
    fn put(&mut self, bytes: &[u8]) -> Result<(), WireError> {
        self.0.update(bytes);
        Ok(())
    }
}

fn domain_digest(domain: &[u8], parts: &[&[u8]]) -> Digest32 {
    let mut h = Sha256::new();
    hash_field(&mut h, domain);
    for part in parts { hash_field(&mut h, part); }
    Digest32(h.finalize())
}

/// A code pool partition: the target a stored body runs on, named as `codegen_id::target_tag`
/// names it. Partitions never mix. An LSE body faults on an ARMv8.0 board. Native macOS has its
/// own calling, TLS, runtime and memory-publication contract, served by desktop emission only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PoolTarget {
    /// MakepadOS on ARMv8.0 (the Rigol): exclusive-access atomics.
    Aarch64LinuxLlsc,
    /// MakepadOS on ARMv8.1+ (Apple, arm64 VMs): LSE atomics.
    Aarch64LinuxLse,
    /// MakepadOS on x86-64 (workstations, x86-64 VMs).
    X86_64Linux,
    /// Desktop Relax on Apple silicon macOS.
    Aarch64MacosLse,
    /// Desktop Relax on Intel macOS.
    X86_64Macos,
}

impl PoolTarget {
    pub const ALL: [PoolTarget; 5] =
        [PoolTarget::Aarch64LinuxLlsc, PoolTarget::Aarch64LinuxLse, PoolTarget::X86_64Linux, PoolTarget::Aarch64MacosLse, PoolTarget::X86_64Macos];

    pub const fn tag(self) -> &'static str {
        match self {
            PoolTarget::Aarch64LinuxLlsc => "aarch64-linux-llsc",
            PoolTarget::Aarch64LinuxLse => "aarch64-linux-lse",
            PoolTarget::X86_64Linux => "x86_64-linux",
            PoolTarget::Aarch64MacosLse => "aarch64-macos-lse",
            PoolTarget::X86_64Macos => "x86_64-macos",
        }
    }

    pub fn parse(tag: &str) -> Option<PoolTarget> {
        PoolTarget::ALL.into_iter().find(|t| t.tag() == tag)
    }

    pub const fn arch(self) -> TargetArch {
        match self {
            PoolTarget::Aarch64LinuxLlsc | PoolTarget::Aarch64LinuxLse | PoolTarget::Aarch64MacosLse => TargetArch::Aarch64,
            PoolTarget::X86_64Linux | PoolTarget::X86_64Macos => TargetArch::X86_64,
        }
    }

    /// A MakepadOS (Linux-ABI) receiver, as opposed to desktop Relax.
    pub const fn makepados(self) -> bool {
        matches!(self, PoolTarget::Aarch64LinuxLlsc | PoolTarget::Aarch64LinuxLse | PoolTarget::X86_64Linux)
    }

    /// The seal's [`AppKey::target_triple_digest`].
    pub fn digest(self) -> Digest32 {
        domain_digest(b"MKPTGT02", &[self.tag().as_bytes()])
    }

    /// Checks the CPU capability bits (`pool_wire::record::ABI_*`) a body of this partition may
    /// use. Only the architecture's own bits are allowed, and the partition fixes the atomics
    /// class: LL/SC never declares LSE, and an LSE partition always does.
    pub fn check_cpu_features(self, bits: u32) -> Result<(), SealError> {
        let lse = bits & ABI_A64_LSE != 0;
        let class_ok = match self {
            PoolTarget::Aarch64LinuxLlsc => !lse,
            PoolTarget::Aarch64LinuxLse | PoolTarget::Aarch64MacosLse => lse,
            PoolTarget::X86_64Linux | PoolTarget::X86_64Macos => true,
        };
        if bits & !self.arch().abi_flags() != 0 || !class_ok {
            return Err(SealError::CpuFeatures);
        }
        Ok(())
    }
}

pub use crate::pool_wire::recipe::pool_app_digest;

/// Why an app seal could not be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SealError {
    /// The target's JIT host never boots this app warm (see [`check_warm_pairing`]).
    UnsupportedPairing,
    /// CPU capability bits outside the target's partition, e.g. an LSE body for an LL/SC board.
    CpuFeatures,
    /// No std digest: the std mount was not measured.
    MissingStd,
    /// The app is built from the commercial pack and none is mounted.
    MissingCommercial,
    /// A zero codegen, front, host ABI, binary or base pack identity: nothing was measured.
    MissingIdentity,
    /// Enumerating or reading a source prefix failed, and an empty prefix cannot be certified.
    SourceUnreadable,
}

impl fmt::Display for SealError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SealError::UnsupportedPairing => "the target's JIT host does not boot this app warm",
            SealError::CpuFeatures => "CPU feature bits outside the target partition",
            SealError::MissingStd => "no std digest",
            SealError::MissingCommercial => "the app needs the commercial pack and none is mounted",
            SealError::MissingIdentity => "a codegen, front, host ABI, binary or base pack identity is zero",
            SealError::SourceUnreadable => "a source prefix could not be enumerated or read",
        })
    }
}

/// Everything a v2 app seal binds. These are the inputs of the `MKPJIT01` manifest, the tree key
/// and the snapshot seal above, kept apart.
#[derive(Clone, Copy, Debug)]
pub struct PoolSealInputs<'a> {
    /// `dso`, `wm` or `sandbox` on MakepadOS (see [`PoolApp`]); the package name on a desktop.
    pub app: &'a str,
    pub target: PoolTarget,
    /// The launch profile (one app can be sealed for several).
    pub profile: &'a str,
    /// CPU capability bits of the receiver (`pool_wire::record::ABI_*`).
    pub cpu_features: u32,
    pub packs: SourcePacks,
    pub std_digest: &'a str,
    pub cfgs: &'a [&'a str],
    /// The resident binary that runs the code: SHA-256 of the JIT host image.
    pub binary: [u8; 32],
    pub codegen_id: [u8; 16],
    pub front_id: [u8; 16],
    /// The selected options ([`codegen_opts_hash`]).
    pub codegen_opts_hash: u64,
    /// Host and PAL ABI ([`compute_host_abi_sha256_for_arch`]).
    pub host_abi: [u8; 32],
    /// The host's overlay digest ([`overlay_hasher`] over the overlay; an empty overlay
    /// finalizes it directly).
    pub overlay_diff_sha256: [u8; 32],
}

/// The seal of the effective source tree, with what it found beyond the mounted packs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceSeal {
    pub digest: Digest32,
    /// Delta pack manifests (`/git/packs/manifest.bin`).
    pub deltas: u64,
    /// Direct source keys (`/src/`).
    pub direct: u64,
    /// Overlay changes and deletions (`/overlay/src/`, `/overlay/deleted/`).
    pub overlay: u64,
    /// The host's overlay digest is the empty overlay's.
    pub overlay_digest_clean: bool,
}

impl SourceSeal {
    /// The mounted packs alone: no delta, direct source key or overlay edit.
    pub fn pristine(&self) -> bool {
        self.deltas == 0 && self.direct == 0 && !self.edited()
    }

    /// Someone's edits are part of the tree: overlay changes or deletions, or a host overlay
    /// digest beyond the empty one. Deltas and direct sources are shipped trees, not edits.
    pub fn edited(&self) -> bool {
        self.overlay != 0 || !self.overlay_digest_clean
    }
}

/// Seals the effective source tree: base and nested pack identities, delta
/// manifests, direct source keys, the overlay digest, and overlay changes and deletions.
/// `list` returns a prefix's NUL-separated names and `get` a key's value. Each prefix is hashed
/// in full: a caller that needs a time budget reuses a seal it trusts for an unchanged source
/// generation instead.
pub fn pool_source_seal(
    inputs: &PoolSealInputs<'_>, list: impl Fn(&[u8]) -> Option<Vec<u8>>, get: impl Fn(&[u8]) -> Option<Vec<u8>>,
) -> Result<SourceSeal, SealError> {
    let mut h = Sha256::new();
    h.update(b"MKPSRC02");
    inputs.packs.hash_into(&mut h);
    let count = |h: &mut Sha256, prefix: &[u8]| hash_store_prefix(h, prefix, &list, &get).ok_or(SealError::SourceUnreadable);
    let deltas = count(&mut h, b"/git/packs/manifest.bin")?;
    let direct = count(&mut h, b"/src/")?;
    h.update(&inputs.overlay_diff_sha256);
    let overlay = count(&mut h, b"/overlay/src/")? + count(&mut h, b"/overlay/deleted/")?;
    Ok(SourceSeal {
        digest: Digest32(h.finalize()), deltas, direct, overlay,
        overlay_digest_clean: inputs.overlay_diff_sha256 == overlay_hasher().finalize(),
    })
}

/// The source seal of a fresh image: the mounted packs, with no loose sources, deltas or edits.
pub fn pristine_pool_source_seal(inputs: &PoolSealInputs<'_>) -> Result<SourceSeal, SealError> {
    pool_source_seal(inputs, |_| Some(Vec::new()), |_| None)
}

/// The app seal of `inputs` over `source`. This refuses an unsupported warm pairing, CPU bits
/// outside the partition, a missing std, a missing commercial pack and unmeasured identities.
///
/// One input per field: app, target and profile form the key; then sources, std, ABI and cfg,
/// codegen with front epoch, host and PAL ABI, CPU features, options, and the resident binary.
pub fn pool_app_seal(inputs: &PoolSealInputs<'_>, source: &SourceSeal) -> Result<AppSeal, SealError> {
    check_warm_pairing(inputs.target, inputs.app)?;
    inputs.target.check_cpu_features(inputs.cpu_features)?;
    if inputs.std_digest.is_empty() {
        return Err(SealError::MissingStd);
    }
    if PoolApp::parse(inputs.app).is_some_and(PoolApp::needs_commercial) && inputs.packs.commercial.is_none() {
        return Err(SealError::MissingCommercial);
    }
    let measured = inputs.codegen_id != [0; 16] && inputs.front_id != [0; 16] && inputs.host_abi != [0; 32] && inputs.binary != [0; 32]
        && inputs.packs.measured();
    if !measured {
        return Err(SealError::MissingIdentity);
    }
    let mut abi = Sha256::new();
    hash_field(&mut abi, b"MKPABI02");
    hash_target(&mut abi, inputs.cfgs, inputs.target.tag());
    Ok(AppSeal {
        key: AppKey {
            app_id_digest: pool_app_digest(inputs.app),
            target_triple_digest: inputs.target.digest(),
            profile_digest: domain_digest(b"MKPPRF02", &[inputs.profile.as_bytes()]),
        },
        source_seal: source.digest,
        std_digest: domain_digest(b"MKPSTD02", &[inputs.std_digest.as_bytes()]),
        abi: Digest32(abi.finalize()),
        codegen_id: domain_digest(b"MKPCGN02", &[&inputs.codegen_id, &inputs.front_id]),
        host_provided_abi: Digest32(inputs.host_abi),
        feature_flags: u64::from(inputs.cpu_features),
        profile_flags: inputs.codegen_opts_hash,
        build_env_digest: domain_digest(b"MKPBIN02", &[&inputs.binary]),
    })
}

/// The first seal field that differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SealField {
    Target,
    CpuFeatures,
    /// Target ABI and cfg set.
    Abi,
    /// Codegen or front epoch.
    Codegen,
    HostAbi,
    Options,
    Binary,
    Std,
    App,
    Profile,
    Source,
}

/// The first field where `stored` differs from `expected`, in the v1 probe's order: what can
/// never be reused (target, ABI, compiler, host, options, binary, std) before the app and profile,
/// and those before sources.
pub fn seal_mismatch(expected: &AppSeal, stored: &AppSeal) -> Option<SealField> {
    let checks = [
        (SealField::Target, expected.key.target_triple_digest == stored.key.target_triple_digest),
        (SealField::CpuFeatures, expected.feature_flags == stored.feature_flags),
        (SealField::Abi, expected.abi == stored.abi),
        (SealField::Codegen, expected.codegen_id == stored.codegen_id),
        (SealField::HostAbi, expected.host_provided_abi == stored.host_provided_abi),
        (SealField::Options, expected.profile_flags == stored.profile_flags),
        (SealField::Binary, expected.build_env_digest == stored.build_env_digest),
        (SealField::Std, expected.std_digest == stored.std_digest),
        (SealField::App, expected.key.app_id_digest == stored.key.app_id_digest),
        (SealField::Profile, expected.key.profile_digest == stored.key.profile_digest),
        (SealField::Source, expected.source_seal == stored.source_seal),
    ];
    checks.into_iter().find(|(_, same)| !same).map(|(field, _)| field)
}

/// The startup closure and object digest of the app `seal` names in a generation. It covers the
/// seal, the recipe's slots and streams, every binding's logical selection (symbol, family,
/// mode, certificate, object, tier verdict, dependency summary) and the recipe's data objects by
/// identity. It never covers a pack, frame, offset, global data ordinal or the placement hint.
/// So a physical repack, compaction or a merge with another app keeps it, and any change of
/// selected code changes it.
pub fn release_closure_digest(index: &Index<'_>, seal: &AppSeal, cancel: &dyn Cancel) -> Result<Digest32, WireError> {
    let app = index.app(seal.key)?;
    let recipe = index.recipe(&app)?;
    if recipe.seal != *seal {
        return Err(WireError::Invalid { field: "app seal" });
    }
    let mut h = HashWriter(Sha256::new());
    h.put(b"MKPRQC02")?;
    seal.encode(&mut h)?;
    h.put_u64(recipe.entry)?;
    h.put_u64(recipe.main)?;
    match recipe.lang_item {
        None => h.put_u8(0)?,
        Some(slot) => {
            h.put_u8(1)?;
            h.put_u64(slot)?;
        }
    }
    for stream in [recipe.startup, recipe.cold, recipe.ctors] {
        h.put_u64(stream.iter().count() as u64)?;
        for slot in stream.iter() { h.put_u64(slot)?; }
    }
    h.put_u64(app.binding_count)?;
    for slot in 0..app.binding_count {
        if slot % 1024 == 0 {
            cancel.progress();
            if cancel.cancelled() { return Err(WireError::Invalid { field: "cancelled" }); }
        }
        let b = index.binding(&app, slot)?;
        h.put(&b.symbol.0)?;
        h.put(&b.fn_code_key.0)?;
        h.put_u8(b.mode as u8)?;
        match b.selected {
            None => h.put_u8(0)?,
            Some(selection) => {
                let f = index.lookup_function(b.fn_code_key, selection.cert_digest)?;
                h.put_u8(1)?;
                h.put(&f.cert_digest.0)?;
                h.put(&f.object_id.0)?;
                f.verdict.encode(&mut h)?;
                h.put(&f.dep_summary_digest.0)?;
            }
        }
    }
    for stream in [recipe.data, recipe.statics, recipe.vtables] {
        h.put_u64(stream.iter().count() as u64)?;
        for ordinal in stream.iter() {
            let d = index.data(ordinal)?;
            h.put(&d.data_id.0)?;
            h.put_u64(d.size)?;
            h.put_u64(d.align)?;
            h.put_u8(d.kind as u8)?;
        }
    }
    Ok(Digest32(h.0.finalize()))
}

/// What a release must be built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReleaseSpec<'a> {
    pub target: PoolTarget,
    pub app: &'a str,
}

/// Why a generation does not qualify for release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseRefusal {
    WrongTarget,
    WrongApp,
    Seal(SealError),
    /// Overlay edits or direct source keys change the packaged sources.
    DirtyOverlay,
    /// Delta packs change the packaged sources.
    SourceDeltas,
    /// The generation holds no binding page for the app.
    NoApp,
    /// The generation's app seal differs from the release's.
    SealMismatch(SealField),
    /// A selected body below baseline O3, or a compile-only required root.
    NotO3Complete(O3Coverage),
    /// The observed launch was not a warm hit of this generation that linked every root.
    Unwarmed,
    Compiled(u64),
    Demand(u64),
    Urgent(u64),
    /// The app's selected closure changed since it was observed.
    ClosureChanged,
    Wire(WireError),
}

impl From<WireError> for ReleaseRefusal {
    fn from(e: WireError) -> Self {
        ReleaseRefusal::Wire(e)
    }
}

impl From<SealError> for ReleaseRefusal {
    fn from(e: SealError) -> Self {
        ReleaseRefusal::Seal(e)
    }
}

impl fmt::Display for ReleaseRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReleaseRefusal::WrongTarget => write!(f, "built for another target"),
            ReleaseRefusal::WrongApp => write!(f, "built for another app"),
            ReleaseRefusal::Seal(e) => write!(f, "{e}"),
            ReleaseRefusal::DirtyOverlay => write!(f, "overlay edits or direct source keys are present"),
            ReleaseRefusal::SourceDeltas => write!(f, "delta packs change the packaged sources"),
            ReleaseRefusal::NoApp => write!(f, "the generation holds no binding page for the app"),
            ReleaseRefusal::SealMismatch(field) => write!(f, "the generation's app seal differs ({field:?})"),
            ReleaseRefusal::NotO3Complete(c) => write!(f, "not O3 complete: {} of {} selected bodies at O3, {} compile-only required roots",
                c.o3, c.selected, c.compile_only_required),
            ReleaseRefusal::Unwarmed => write!(f, "the launch was not a strict warm hit of this generation"),
            ReleaseRefusal::Compiled(n) => write!(f, "the launch compiled {n} bodies"),
            ReleaseRefusal::Demand(n) => write!(f, "the launch installed {n} bodies on demand"),
            ReleaseRefusal::Urgent(n) => write!(f, "the launch hydrated {n} bodies urgently"),
            ReleaseRefusal::ClosureChanged => write!(f, "the app's selected closure changed since it was observed"),
            ReleaseRefusal::Wire(e) => write!(f, "{e}"),
        }
    }
}

/// A release qualification: one exercised strict warm launch, bound to the app seal and to the
/// [`release_closure_digest`] it ran. This predicate is separate from ordinary boot eligibility,
/// which never requires it. It survives a physical repack and stops holding when the selected
/// code, the seal or the sources change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReleaseQualification {
    pub seal: AppSeal,
    pub closure: Digest32,
    pub verdict: LaunchVerdict,
}

/// The magic of an encoded [`ReleaseQualification`].
pub const RELEASE_QUALIFICATION_MAGIC: [u8; 8] = *b"MKPREL02";

impl ReleaseQualification {
    /// Encoded length: magic, seal, closure, verdict, then an IEEE CRC-32 of the bytes before.
    pub const LEN: usize = 8 + AppSeal::LEN + Digest32::LEN + 4 + 7 * 8 + 1 + 1 + 8 + 8 + 4;

    /// Builds the qualification of the app `spec` names in the generation `tuple` (its root
    /// decoded as `index`), observed by `verdict`. The checks run in this order: target and app,
    /// warm pairing and seal inputs, pristine sources, the generation's seal for the app,
    /// O3 completion, then a strict warm launch of exactly this generation.
    pub fn qualify(
        spec: &ReleaseSpec<'_>, inputs: &PoolSealInputs<'_>, source: &SourceSeal, index: &Index<'_>, tuple: GenTuple,
        verdict: &LaunchVerdict, cancel: &dyn Cancel,
    ) -> Result<ReleaseQualification, ReleaseRefusal> {
        let seal = release_seal(spec, inputs, source, index, cancel)?;
        if verdict.generation != tuple.generation {
            return Err(ReleaseRefusal::Unwarmed);
        }
        check_strict_warm(verdict)?;
        Ok(ReleaseQualification { seal, closure: release_closure_digest(index, &seal, cancel)?, verdict: *verdict })
    }

    /// Whether this qualification still holds for the app in a generation, e.g. one compaction
    /// rewrote: the same release inputs and seal, still O3 complete, and the same selected closure.
    pub fn holds(
        &self, spec: &ReleaseSpec<'_>, inputs: &PoolSealInputs<'_>, source: &SourceSeal, index: &Index<'_>, cancel: &dyn Cancel,
    ) -> Result<(), ReleaseRefusal> {
        let seal = release_seal(spec, inputs, source, index, cancel)?;
        if let Some(field) = seal_mismatch(&seal, &self.seal) {
            return Err(ReleaseRefusal::SealMismatch(field));
        }
        check_strict_warm(&self.verdict)?;
        if release_closure_digest(index, &seal, cancel)? != self.closure {
            return Err(ReleaseRefusal::ClosureChanged);
        }
        Ok(())
    }

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        check_strict_warm(&self.verdict).map_err(|_| WireError::Invalid { field: "release verdict" })?;
        let mut body = [0; ReleaseQualification::LEN - 4];
        let mut out = SliceWriter::new(&mut body);
        out.put(&RELEASE_QUALIFICATION_MAGIC)?;
        self.seal.encode(&mut out)?;
        out.put(&self.closure.0)?;
        let v = &self.verdict;
        out.put_u32(v.version)?;
        for n in [v.generation, v.required, v.linked, v.missing, v.compiled, v.demand, v.urgent] { out.put_u64(n)?; }
        out.put_u8(match v.front {
            FrontStatus::NotNeeded => 0,
            FrontStatus::Pending => 1,
            FrontStatus::Ready => 2,
            FrontStatus::Failed => 3,
        })?;
        out.put_u8(u8::from(v.first_present_us.is_some()))?;
        out.put_u64(v.first_present_us.unwrap_or(0))?;
        out.put_u64(v.elapsed_us)?;
        out.finish()?;
        w.put(&body)?;
        w.put_u32(crc32_ieee(&body))
    }

    /// Decodes exactly [`ReleaseQualification::LEN`] bytes. The checksum is checked first, then
    /// the magic and every field; a verdict that is not a strict warm hit is refused.
    pub fn decode(bytes: &[u8]) -> Result<ReleaseQualification, WireError> {
        if bytes.len() != ReleaseQualification::LEN {
            return Err(WireError::Invalid { field: "release qualification length" });
        }
        let (body, crc) = bytes.split_at(ReleaseQualification::LEN - 4);
        let stored = u32::from_le_bytes([crc[0], crc[1], crc[2], crc[3]]);
        let computed = crc32_ieee(body);
        if stored != computed {
            return Err(WireError::BadChecksum { stored, computed });
        }
        let mut r = WireReader::new(body);
        let magic = r.array::<8>()?;
        if magic != RELEASE_QUALIFICATION_MAGIC {
            return Err(WireError::BadMagic { found: magic });
        }
        let seal = AppSeal::decode(&mut r)?;
        let closure = Digest32(r.array()?);
        let version = r.u32()?;
        let [generation, required, linked, missing, compiled, demand, urgent] =
            [r.u64()?, r.u64()?, r.u64()?, r.u64()?, r.u64()?, r.u64()?, r.u64()?];
        let front = match r.u8()? {
            0 => FrontStatus::NotNeeded,
            1 => FrontStatus::Pending,
            2 => FrontStatus::Ready,
            tag => return Err(WireError::UnknownTag { field: "release front", tag: tag.into() }),
        };
        let first_present_us = match (r.u8()?, r.u64()?) {
            (0, 0) => None,
            (1, us) => Some(us),
            _ => return Err(WireError::Invalid { field: "release first present" }),
        };
        let elapsed_us = r.u64()?;
        r.finish()?;
        if version != LaunchVerdict::VERSION {
            return Err(WireError::BadVersion { found: version });
        }
        let verdict = LaunchVerdict {
            version, miss: None, generation, required, linked, missing, compiled, demand, urgent, front, first_present_us, elapsed_us,
        };
        check_strict_warm(&verdict).map_err(|_| WireError::Invalid { field: "release verdict" })?;
        Ok(ReleaseQualification { seal, closure, verdict })
    }
}

/// The checks both building and rechecking a qualification share. It returns the release's seal.
fn release_seal(
    spec: &ReleaseSpec<'_>, inputs: &PoolSealInputs<'_>, source: &SourceSeal, index: &Index<'_>, cancel: &dyn Cancel,
) -> Result<AppSeal, ReleaseRefusal> {
    if inputs.target != spec.target {
        return Err(ReleaseRefusal::WrongTarget);
    }
    if inputs.app != spec.app {
        return Err(ReleaseRefusal::WrongApp);
    }
    let seal = pool_app_seal(inputs, source)?;
    if source.overlay != 0 || source.direct != 0 || !source.overlay_digest_clean {
        return Err(ReleaseRefusal::DirtyOverlay);
    }
    if source.deltas != 0 {
        return Err(ReleaseRefusal::SourceDeltas);
    }
    let app = index.app(seal.key).map_err(|_| ReleaseRefusal::NoApp)?;
    if let Some(field) = seal_mismatch(&seal, &index.recipe(&app)?.seal) {
        return Err(ReleaseRefusal::SealMismatch(field));
    }
    let coverage = pool_o3_coverage(index, &seal, cancel)?;
    if !coverage.complete() {
        return Err(ReleaseRefusal::NotO3Complete(coverage));
    }
    Ok(seal)
}

fn check_strict_warm(v: &LaunchVerdict) -> Result<(), ReleaseRefusal> {
    if v.compiled != 0 {
        return Err(ReleaseRefusal::Compiled(v.compiled));
    }
    if v.demand != 0 {
        return Err(ReleaseRefusal::Demand(v.demand));
    }
    if v.urgent != 0 {
        return Err(ReleaseRefusal::Urgent(v.urgent));
    }
    if v.version != LaunchVerdict::VERSION || !v.strict_warm() {
        return Err(ReleaseRefusal::Unwarmed);
    }
    Ok(())
}

/// Test generations for the v2 seal and transport tests: real packs of data records, their
/// index roots, seal inputs and an in-memory pinned reader. A function's locator names a data
/// record: these tests check spans, frames and digests, never record roles.
#[cfg(test)]
pub(crate) mod pool_fixture {
    use super::*;
    use crate::pool_wire::frame::{lz4_encode, FrameDirEntry, PackLayout, PackSection, RecordEntry};
    use crate::pool_wire::index::{encode_index, AppEntry, Binding, DataEntry, DataKind, FunctionEntry, Identity, PackEntry, Page, Section};
    use crate::pool_wire::recipe::{AppRecipe, Ordinals};
    use crate::pool_wire::record::{self, DataRecord, DiagTail, Record, Table};
    use crate::pool_wire::{FileHeader, FrameLocator, LoweringMode, NeverCancel, PoolError, PoolFeatureFlags, PoolLease, PoolReader, SectionDirRow,
        SectionEncoding, SelectorV2, TierRank, TierVerdict, MAGIC_PACK};

    pub(crate) fn digest(tag: u8, n: u8) -> Digest32 {
        let mut d = Digest32([tag; 32]);
        d.0[31] = n;
        d
    }

    pub(crate) fn sha(bytes: &[u8]) -> Digest32 {
        Digest32(Sha256::digest(bytes))
    }

    pub(crate) fn verdict(rank: TierRank) -> TierVerdict {
        let pgo = rank == TierRank::O3Pgo;
        TierVerdict { rank, mode: LoweringMode::Normal, verified: true, provisional: false, counting_eligible: !pgo, capped: false,
            profile_present: pgo, profile_gen: u64::from(pgo) }
    }

    pub(crate) const CFGS: &[&str] = &["unix", "target_os=\"linux\""];

    /// Measured inputs of `app` on `target`, with the empty overlay.
    pub(crate) fn inputs(app: &'static str, target: PoolTarget) -> PoolSealInputs<'static> {
        let lse = matches!(target, PoolTarget::Aarch64LinuxLse | PoolTarget::Aarch64MacosLse);
        PoolSealInputs {
            app, target, profile: "release", cpu_features: if lse { ABI_A64_LSE } else { 0 },
            packs: SourcePacks {
                base: PackIdentity { head: [1; 20], root: [2; 20], idx_trailer: [3; 40] },
                commercial: (app == "dso").then_some(PackIdentity { head: [4; 20], root: [5; 20], idx_trailer: [6; 40] }),
                apps: None,
            },
            std_digest: "std-1", cfgs: CFGS, binary: [7; 32], codegen_id: [8; 16], front_id: [9; 16], codegen_opts_hash: 0x0102,
            host_abi: [10; 32], overlay_diff_sha256: overlay_hasher().finalize(),
        }
    }

    pub(crate) fn seal(inputs: &PoolSealInputs<'_>) -> AppSeal {
        pool_app_seal(inputs, &pristine_pool_source_seal(inputs).unwrap()).unwrap()
    }

    /// A strict warm launch of `generation` that linked all three test roots.
    pub(crate) fn hit(generation: u64) -> LaunchVerdict {
        LaunchVerdict { version: LaunchVerdict::VERSION, miss: None, generation, required: 3, linked: 3, missing: 0, compiled: 0, demand: 0,
            urgent: 0, front: FrontStatus::NotNeeded, first_present_us: Some(1_000), elapsed_us: 20_000 }
    }

    /// One app of a test generation. Each slot is a function family (by id byte, unique in the
    /// app) selected at a rank, or compile-only (None). Slots 0 and 1 are the startup roots and
    /// the rest are cold. `data` names the recipe's data objects by id byte. The families in
    /// `provisional` select a provisional body.
    #[derive(Clone, Debug)]
    pub(crate) struct AppSpec {
        pub seal: AppSeal,
        pub slots: Vec<(u8, Option<TierRank>)>,
        pub data: Vec<u8>,
        pub provisional: Vec<u8>,
    }

    impl AppSpec {
        pub fn new(seal: AppSeal, families: &[u8], data: &[u8]) -> AppSpec {
            AppSpec { seal, slots: families.iter().map(|&k| (k, Some(TierRank::O3Baseline))).collect(), data: data.to_vec(), provisional: Vec::new() }
        }
    }

    fn object_id(family: u8, rank: TierRank) -> Digest32 {
        digest(0x30 + rank as u8, family)
    }

    fn data_id(n: u8) -> Digest32 {
        digest(0x50, n)
    }

    /// A 64-byte read-only data record.
    pub(crate) fn data_record(id: Digest32) -> Vec<u8> {
        let init = [id.0[0] ^ id.0[31]; 64];
        let mut out = Vec::new();
        Record::Data(DataRecord { data_id: id, kind: record::DataKind::Rodata, align: 8, size: 64, init: &init, syms: Table::new(&[]),
            relocs: Table::new(&[]), diag: DiagTail::EMPTY }).encode(&mut VecWriter(&mut out)).unwrap();
        out
    }

    /// A pack's bytes from its frames (encoding, stored bytes, decoded length) and records, with
    /// every digest computed. No dictionary.
    pub(crate) fn assemble_pack(frames: &[(SectionEncoding, Vec<u8>, u64)], records: &[RecordEntry]) -> Vec<u8> {
        let data_off = PackLayout::HEAD_LEN + frames.len() * FrameDirEntry::LEN + records.len() * (RecordEntry::LEN + 4);
        let (mut frame_table, mut data) = (Vec::new(), Vec::new());
        for (i, (encoding, stored, raw_len)) in frames.iter().enumerate() {
            FrameDirEntry {
                frame_id: i as u64, encoding: *encoding, stored_off: (data_off + data.len()) as u64, stored_len: stored.len() as u64,
                raw_len: *raw_len, sha256: sha(stored), dict_id: None,
            }.encode(&mut VecWriter(&mut frame_table)).unwrap();
            data.extend_from_slice(stored);
        }
        let mut record_table = Vec::new();
        for r in records { r.encode(&mut VecWriter(&mut record_table)).unwrap(); }
        let mut order: Vec<u32> = (0..records.len() as u32).collect();
        order.sort_by_key(|&i| records[i as usize].id);
        let mut ids = Vec::new();
        for i in order { VecWriter(&mut ids).put_u32(i).unwrap(); }
        let mut out = Vec::new();
        FileHeader { magic: MAGIC_PACK, schema: 1, kind: 1, flags: 0, file_len: (data_off + data.len()) as u64, dir_off: FileHeader::LEN as u64, dir_count: 5 }
            .encode(&mut VecWriter(&mut out)).unwrap();
        let sections = [
            (PackSection::FrameTable, &frame_table[..], frames.len()), (PackSection::DictPool, &[][..], 0),
            (PackSection::Records, &record_table[..], records.len()), (PackSection::RecordIds, &ids[..], records.len()),
            (PackSection::FrameData, &data[..], frames.len()),
        ];
        let mut at = PackLayout::HEAD_LEN as u64;
        for (section, bytes, count) in sections {
            SectionDirRow { section: section as u16, encoding: SectionEncoding::Raw as u16, flags: 0, offset: at, stored_len: bytes.len() as u64,
                raw_len: bytes.len() as u64, count: count as u64, sha256: sha(bytes) }.encode(&mut VecWriter(&mut out)).unwrap();
            at += bytes.len() as u64;
        }
        for (_, bytes, _) in sections { out.extend_from_slice(bytes); }
        out
    }

    /// A pack of encoded `records` in this order, `per_frame` to a frame. Each frame is an LZ4
    /// block when that is shorter, else raw. Returns the bytes and each record's locator.
    pub(crate) fn pack(id: FileId16, records: &[Vec<u8>], per_frame: usize) -> (Vec<u8>, Vec<FrameLocator>) {
        let (mut frames, mut entries, mut locators) = (Vec::new(), Vec::new(), Vec::new());
        let mut stream_off = 0;
        for (frame_id, run) in records.chunks(per_frame).enumerate() {
            let mut raw = Vec::new();
            for bytes in run {
                let r = Record::decode(bytes).unwrap();
                locators.push(FrameLocator { pack_id: id, frame_id: frame_id as u64, raw_offset: raw.len() as u64, raw_len: bytes.len() as u64 });
                entries.push(RecordEntry { id: r.id(), kind: r.kind(), stream_off, len: bytes.len() as u64 });
                stream_off += bytes.len() as u64;
                raw.extend_from_slice(bytes);
            }
            let mut block = Vec::new();
            lz4_encode(&raw, &[], &mut VecWriter(&mut block)).unwrap();
            let raw_len = raw.len() as u64;
            frames.push(if block.len() < raw.len() { (SectionEncoding::Lz4Block, block, raw_len) } else { (SectionEncoding::Raw, raw, raw_len) });
        }
        (assemble_pack(&frames, &entries), locators)
    }

    pub(crate) fn tuple_of(generation: u64, root: &[u8]) -> GenTuple {
        let root_sha256 = sha(root);
        let mut index_id = FileId16::ZERO;
        index_id.0.copy_from_slice(&root_sha256.0[..FileId16::LEN]);
        GenTuple { generation, index_id, root_len: root.len() as u64, root_sha256 }
    }

    /// A generation: its root and packs, sorted by id.
    #[derive(Clone, Debug)]
    pub(crate) struct TestPool {
        pub root: Vec<u8>,
        pub tuple: GenTuple,
        pub packs: Vec<(FileId16, Vec<u8>)>,
    }

    /// The generation holding `apps`. Their objects are spread over the packs `pack_ids` (in
    /// object id order, a contiguous run each), `per_frame` to a frame, so the same apps can be
    /// laid out in other packs and frames.
    pub(crate) fn pool(generation: u64, apps: &[AppSpec], pack_ids: &[u8], per_frame: usize) -> TestPool {
        pool_with(generation, apps, pack_ids, per_frame, |_, bytes| bytes)
    }

    /// [`pool`], with each pack's bytes passed through `edit` before the root names them.
    pub(crate) fn pool_with(
        generation: u64, apps: &[AppSpec], pack_ids: &[u8], per_frame: usize, edit: impl Fn(FileId16, Vec<u8>) -> Vec<u8>,
    ) -> TestPool {
        let mut objects: Vec<Digest32> = Vec::new();
        for app in apps {
            objects.extend(app.slots.iter().filter_map(|&(k, rank)| Some(object_id(k, rank?))));
            objects.extend(app.data.iter().map(|&d| data_id(d)));
        }
        objects.sort_unstable();
        objects.dedup();
        let (mut locators, mut packs) = (Vec::new(), Vec::new());
        for (run, &p) in objects.chunks(objects.len().div_ceil(pack_ids.len())).zip(pack_ids) {
            let id = FileId16([p; 16]);
            let records: Vec<Vec<u8>> = run.iter().map(|&o| data_record(o)).collect();
            let (bytes, locs) = pack(id, &records, per_frame);
            locators.extend(run.iter().copied().zip(locs));
            packs.push((id, edit(id, bytes)));
        }
        packs.sort_by_key(|(id, _)| *id);
        let locate = |o: Digest32| locators.iter().find(|(id, _)| *id == o).unwrap().1;
        let mut functions: Vec<FunctionEntry> = Vec::new();
        for app in apps {
            for &(k, rank) in &app.slots {
                let Some(rank) = rank else { continue };
                functions.push(FunctionEntry {
                    fn_code_key: digest(0x10, k), cert_digest: digest(0x20 + rank as u8, k), object_id: object_id(k, rank),
                    verdict: TierVerdict { provisional: app.provisional.contains(&k), ..verdict(rank) },
                    locator: locate(object_id(k, rank)), cert_locator: None, dep_summary_digest: digest(0x40, k),
                });
            }
        }
        functions.sort_by_key(|f| (f.fn_code_key, f.cert_digest));
        functions.dedup_by_key(|f| (f.fn_code_key, f.cert_digest));
        let mut data: Vec<DataEntry> = apps.iter().flat_map(|a| a.data.iter())
            .map(|&d| DataEntry { data_id: data_id(d), locator: locate(data_id(d)), size: 64, align: 8, kind: DataKind::Immutable }).collect();
        data.sort_by_key(|d| d.data_id);
        data.dedup_by_key(|d| d.data_id);
        let mut sorted: Vec<&AppSpec> = apps.iter().collect();
        sorted.sort_by_key(|a| a.seal.key);
        let (mut bindings, mut symbols, mut identities, mut recipes, mut table) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for app in sorted {
            let first_binding = (bindings.len() / Binding::LEN) as u64;
            let mut rows = Vec::new();
            for &(k, rank) in &app.slots {
                let start = identities.len();
                Identity { namespace: digest(0x60, k), tag: 1, payload: &[k] }.encode(&mut VecWriter(&mut identities)).unwrap();
                let selected = rank.map(|rank| functions.iter().find(|f| f.object_id == object_id(k, rank)).unwrap().selection());
                let b = Binding {
                    symbol: sha(&identities[start..]), identity_off: start as u64, identity_len: (identities.len() - start) as u64,
                    fn_code_key: digest(0x10, k), mode: LoweringMode::Normal, selected,
                };
                b.encode(&mut VecWriter(&mut bindings)).unwrap();
                rows.push(b);
            }
            let mut order: Vec<usize> = (0..rows.len()).collect();
            order.sort_by_key(|&i| rows[i].symbol);
            for i in order { VecWriter(&mut symbols).put_u64(i as u64).unwrap(); }
            let ordinals: Vec<u64> = app.data.iter().map(|&d| data.binary_search_by_key(&data_id(d), |e| e.data_id).unwrap() as u64).collect();
            let startup: Vec<u64> = (0..rows.len().min(2) as u64).collect();
            let cold: Vec<u64> = (2..rows.len() as u64).collect();
            let recipe = AppRecipe {
                seal: app.seal, entry: 0, main: 0, lang_item: None, startup: Ordinals::new(&startup), cold: Ordinals::new(&cold),
                data: Ordinals::new(&ordinals), statics: Ordinals::new(&[]), vtables: Ordinals::new(&[]), ctors: Ordinals::new(&[]),
                order: Ordinals::new(&[]),
            };
            let recipe_off = recipes.len() as u64;
            recipe.encode(&mut VecWriter(&mut recipes)).unwrap();
            AppEntry { key: app.seal.key, first_binding, binding_count: rows.len() as u64, recipe_off, recipe_len: recipes.len() as u64 - recipe_off }
                .encode(&mut VecWriter(&mut table)).unwrap();
        }
        let mut pack_rows = Vec::new();
        for (id, bytes) in &packs {
            PackEntry { pack_id: *id, file_len: bytes.len() as u64, sha256: sha(bytes), pack_flags: 0 }.encode(&mut VecWriter(&mut pack_rows)).unwrap();
        }
        let mut function_rows = Vec::new();
        for f in &functions { f.encode(&mut VecWriter(&mut function_rows)).unwrap(); }
        let mut data_rows = Vec::new();
        for d in &data { d.encode(&mut VecWriter(&mut data_rows)).unwrap(); }
        let sections = [
            (Section::Packs, &pack_rows[..]), (Section::Functions, &function_rows[..]), (Section::Data, &data_rows[..]),
            (Section::Bindings, &bindings[..]), (Section::Symbols, &symbols[..]), (Section::Identities, &identities[..]),
            (Section::Apps, &table[..]), (Section::Recipes, &recipes[..]), (Section::Diagnostics, &b"cold diagnostic"[..]),
        ];
        let pages: Vec<Page<'_>> = sections.iter().filter(|(_, bytes)| !bytes.is_empty()).map(|&(section, bytes)| Page { section, bytes }).collect();
        let mut root = Vec::new();
        encode_index(generation, PoolFeatureFlags::NONE, PoolFeatureFlags::NONE, &pages, &mut VecWriter(&mut root), &NeverCancel).unwrap();
        TestPool { tuple: tuple_of(generation, &root), root, packs }
    }

    /// One pinned in-memory generation.
    pub(crate) struct MemPool {
        pub selector: SelectorV2,
        pub root: Vec<u8>,
        pub packs: Vec<(FileId16, Vec<u8>)>,
    }

    pub(crate) struct MemLease(pub SelectorV2);

    impl PoolLease for MemLease {
        fn selector(&self) -> &SelectorV2 {
            &self.0
        }
    }

    impl MemPool {
        pub fn new(pool: &TestPool) -> MemPool {
            MemPool { selector: SelectorV2::new(pool.tuple, None).unwrap(), root: pool.root.clone(), packs: pool.packs.clone() }
        }

        fn file(&self, lease: &MemLease, file: PoolFile) -> Result<&[u8], PoolError> {
            match file.kind {
                PoolFileKind::Index if file.id == lease.0.current.index_id => Ok(&self.root),
                PoolFileKind::Pack => self.packs.iter().find(|(id, _)| *id == file.id).map(|(_, b)| b.as_slice()).ok_or(PoolError::NotFound),
                _ => Err(PoolError::NotFound),
            }
        }
    }

    impl PoolReader for MemPool {
        type Lease = MemLease;

        fn pin_generation(&self) -> Result<Option<MemLease>, PoolError> {
            Ok(Some(MemLease(self.selector)))
        }

        fn file_len(&self, lease: &MemLease, file: PoolFile) -> Result<u64, PoolError> {
            Ok(self.file(lease, file)?.len() as u64)
        }

        fn read_at(&self, lease: &MemLease, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
            let bytes = self.file(lease, file)?;
            let at = usize::try_from(offset).map_err(|_| PoolError::Io)?;
            out.copy_from_slice(bytes.get(at..).and_then(|b| b.get(..out.len())).ok_or(PoolError::Io)?);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn auto_cache_budget_sizes_1gib_and_2gib_stores() {
        assert_eq!(auto_cache_budget_bytes(Some((650 << 20, 1024 << 20))), 512 << 20);
        assert_eq!(auto_cache_budget_bytes(Some((1650 << 20, 2048 << 20))), 1024 << 20);
        assert_eq!(auto_cache_budget_bytes(None), 56 << 20);
    }

    use super::*;
    use crate::abi::KERNEL_PAL_VERSION;
    use alloc::vec;

    fn sample_host_abi() -> HostAbiDescriptor {
        HostAbiDescriptor {
            pal_version: KERNEL_PAL_VERSION,
            provided_bindings: vec![
                (String::from("makepad_hal"), 0x1111_2222_3333_4444),
                (String::from("makepad_script"), 0x5555_6666_7777_8888),
            ],
            host_c_abi_exports: vec![
                ("__mkp_dho900_capture", "extern \"C\" fn(*mut u8, usize) -> i32"),
                ("__mkp_dho900_configure", "extern \"C\" fn(u32, u32) -> i32"),
            ],
        }
    }

    fn sample_manifest(host_abi: &HostAbiDescriptor) -> JitBootManifest {
        let mut m = JitBootManifest {
            magic: JIT_MANIFEST_MAGIC,
            version: JIT_MANIFEST_VERSION,
            flags: JIT_FLAG_SNAPSHOT_RECORDED,
            app_id_hash: hash_app_id("makepad-dso"),
            target_tag_hash: hash_target_tag("aarch64-linux-llsc"),
            relax_codegen_id: [0x12; 16],
            relax_front_id: [0x34; 16],
            git_head_oid: [0x56; 20],
            git_root_tree_oid: [0x78; 20],
            overlay_diff_sha256: [0x9A; 32],
            provided_host_abi_sha256: compute_host_abi_sha256(host_abi),
            codegen_opts_hash: 0xDEAD_BEEF_CAFE_BABE,
            startup_slot_count: 14_231,
            last_cold_compile_ms: 28_400,
            last_warm_load_ms: 820,
            crc32: 0,
        };
        m.finalize_crc();
        m
    }

    #[test]
    fn pack_identity_reads_the_index_trailer_inside_the_extent() {
        use crate::store::{GIT_IDX_MIN_LEN, GIT_PACK_MIN_LEN};
        let header = GitPackExtentHeader::new([1; 20], [2; 20], 0, GIT_PACK_MIN_LEN, GIT_IDX_MIN_LEN, "main").unwrap();
        let end = header.total_len().unwrap() as usize;
        let mut bytes = vec![0; end + 64];
        header.encode(&mut bytes).unwrap();
        bytes[end - 40..end].fill(3);
        let pack = PackIdentity { head: [1; 20], root: [2; 20], idx_trailer: [3; 40] };
        assert_eq!(PackIdentity::from_bytes(&bytes), Some(pack));
        assert_eq!(PackIdentity::from_bytes(&bytes[..end - 1]), None);
        bytes[16] ^= 1;
        assert_eq!(PackIdentity::from_bytes(&bytes), None);
    }

    #[test]
    fn boot_tree_matches_mounted_packs_and_rejects_stale_sources() {
        let mut m = sample_manifest(&sample_host_abi());
        m.overlay_diff_sha256 = overlay_hasher().finalize();
        let base = PackIdentity { head: m.git_head_oid, root: m.git_root_tree_oid, idx_trailer: [1; 40] };
        let extra = PackIdentity { head: [2; 20], root: [3; 20], idx_trailer: [4; 40] };
        let cfgs = ["makepad_os"];
        let key = |packs: SourcePacks, m: &JitBootManifest|
            boot_tree_key_with_store(&packs, m, "std", &cfgs, "app", |_| Some(Vec::new()), |_| None);
        let clean_key = |commercial: Option<&PackIdentity>, m: &JitBootManifest|
            key(SourcePacks { base, commercial: commercial.copied(), apps: None }, m);
        let single = clean_key(None, &m).unwrap();
        let packs = SourcePacks { base, commercial: Some(extra), apps: None };
        (m.git_head_oid, m.git_root_tree_oid) = packs.oids();
        assert!(clean_key(None, &m).is_none());
        let clean = clean_key(Some(&extra), &m).unwrap();
        assert_ne!(single, clean);
        let sparse = PackIdentity { idx_trailer: [5; 40], ..extra };
        assert_ne!(clean_key(Some(&sparse), &m).unwrap(), clean);
        let apps_only = SourcePacks { base, commercial: None, apps: Some(extra) };
        let both = SourcePacks { apps: Some(extra), ..packs };
        for set in [apps_only, both] {
            assert_ne!(set.oids(), packs.oids());
            assert!(key(set, &m).is_none());
            let mut matching = m.clone();
            (matching.git_head_oid, matching.git_root_tree_oid) = set.oids();
            let held = key(set, &matching).unwrap();
            assert_ne!(held, clean);
            assert_ne!(held, key(SourcePacks { apps: Some(sparse), ..set }, &matching).unwrap());
            assert!(key(packs, &matching).is_none());
        }
        let mounted = |keys: Option<&[u8]>, value: Option<&[u8]>| {
            boot_tree_key_with_store(&packs, &m, "std", &cfgs, "app",
                |prefix| if prefix == b"/src/" { keys.map(|s| s.to_vec()) } else { Some(Vec::new()) },
                |_| value.map(|s| s.to_vec()))
        };
        assert_eq!(mounted(Some(b""), None), Some(clean));
        assert_eq!(mounted(None, None), None);
        assert_eq!(mounted(Some(b"/src/a\0"), None), None);
        let edited = mounted(Some(b"/src/a\0/src/b\0"), Some(b"edit")).unwrap();
        assert_ne!(edited, clean);
        assert_eq!(mounted(Some(b"/src/b\0/src/a\0"), Some(b"edit")), Some(edited));
    }

    #[test]
    fn host_abi_digest_binds_the_target_arch() {
        let abi = sample_host_abi();
        assert_eq!(compute_host_abi_sha256(&abi), compute_host_abi_sha256_for_arch(&abi, target_arch_str()));
        assert_ne!(compute_host_abi_sha256_for_arch(&abi, "aarch64"), compute_host_abi_sha256_for_arch(&abi, "x86_64"));
    }

    #[test]
    fn installer_baselines_require_clean_matching_inputs_and_an_intact_table() {
        let mut m = sample_manifest(&sample_host_abi());
        m.overlay_diff_sha256 = overlay_hasher().finalize();
        let pair = (m.git_head_oid, m.git_root_tree_oid);
        let rows = [vec![1, 2, 3], vec![4, 5]];
        let seed = baseline_seed("makepad-dso", "aarch64-linux-llsc", pair, "compiler", &rows).unwrap();
        assert_eq!(baseline_rows(&seed, &m, "compiler").unwrap().collect::<Vec<_>>(), rows);
        for i in 0..seed.len() {
            assert!(baseline_rows(&seed[..i], &m, "compiler").is_err());
            let mut corrupted = seed.clone();
            corrupted[i] ^= 1;
            assert!(baseline_rows(&corrupted, &m, "compiler").is_err());
        }
        assert!(baseline_rows(&seed, &m, "other compiler").is_err());
        for changed in [
            JitBootManifest { target_tag_hash: hash_target_tag("aarch64-linux-lse"), ..m },
            JitBootManifest { app_id_hash: hash_app_id("wm"), ..m },
            JitBootManifest { git_head_oid: [1; 20], ..m },
            JitBootManifest { git_root_tree_oid: [2; 20], ..m },
            JitBootManifest { overlay_diff_sha256: [3; 32], ..m },
        ] {
            assert!(baseline_rows(&seed, &changed, "compiler").is_err());
        }
        assert!(baseline_seed("app", "x86_64-linux", pair, "compiler", &[]).is_err());
        assert!(baseline_seed("app", "x86_64-linux", pair, "compiler", &[vec![]]).is_err());
    }

    #[test]
    fn raw_and_compressed_installer_seeds_yield_the_same_rows() {
        use crate::lz4_boot::{self, tests::test_encode_container, MKPLZ4_DEFAULT_BLOCK_SIZE, MKPLZ4_HEADER_LEN};
        let mut m = sample_manifest(&sample_host_abi());
        m.overlay_diff_sha256 = overlay_hasher().finalize();
        let pair = (m.git_head_oid, m.git_root_tree_oid);
        let rows = [vec![7; 1024], vec![1, 2, 3]];
        let seed = baseline_seed("makepad-dso", "aarch64-linux-llsc", pair, "compiler", &rows).unwrap();
        let mut packed = test_encode_container(&seed, MKPLZ4_DEFAULT_BLOCK_SIZE);
        assert!(packed.len() < seed.len());
        let raw = decode_baseline_seed_bytes(&seed).unwrap();
        assert_eq!(raw.as_ptr(), seed.as_ptr());
        for bytes in [raw, decode_baseline_seed_bytes(&packed).unwrap()] {
            assert_eq!(baseline_rows(&bytes, &m, "compiler").unwrap().collect::<Vec<_>>(), rows);
        }
        let mut header = lz4_boot::parse_header(&packed, u64::MAX).unwrap();
        *packed.last_mut().unwrap() ^= 1;
        assert!(decode_baseline_seed_bytes(&packed).is_err());
        *packed.last_mut().unwrap() ^= 1;
        header.payload_sha256[0] ^= 1;
        header.write_to(packed.first_chunk_mut().unwrap());
        assert!(decode_baseline_seed_bytes(&packed).is_err());
        assert!(decode_baseline_seed_bytes(&packed[..MKPLZ4_HEADER_LEN]).is_err());
        header.uncompressed_len = (512 << 20) + 1;
        header.write_to(packed.first_chunk_mut().unwrap());
        assert_eq!(decode_baseline_seed_bytes(&packed), Err("oversized baseline seed"));
    }

    #[test]
    fn jit_manifest_roundtrip_and_crc_rejects_every_bit_flip() {
        let abi = sample_host_abi();
        let manifest = sample_manifest(&abi);
        let bytes = manifest.to_bytes();
        assert_eq!(bytes.len(), JIT_MANIFEST_BYTES);
        assert_eq!(bytes.len(), 192);

        let decoded = JitBootManifest::from_bytes(&bytes).expect("valid manifest must decode");
        assert_eq!(decoded, manifest);

        // Flip every single bit in [0..192*8) and verify CRC-32 catches 100% of them.
        for bit in 0..(JIT_MANIFEST_BYTES * 8) {
            let mut corrupted = bytes;
            corrupted[bit / 8] ^= 1u8 << (bit % 8);
            assert_eq!(
                JitBootManifest::from_bytes(&corrupted),
                Err(CacheMissReason::CorruptManifestCrc),
                "bit flip at bit {bit} (byte {}, mask {:#04x}) must be rejected as CorruptManifestCrc",
                bit / 8,
                1u8 << (bit % 8),
            );
        }

        // Truncated and oversized buffers are also rejected.
        assert_eq!(JitBootManifest::from_bytes(&bytes[..191]), Err(CacheMissReason::CorruptManifestCrc));
        let mut oversized = bytes.to_vec();
        oversized.push(0);
        assert_eq!(JitBootManifest::from_bytes(&oversized), Err(CacheMissReason::CorruptManifestCrc));
    }

    /// §4.6 test #2: the host ABI digest keys on bindings, signatures and the PAL version only,
    /// never on where the native code sits; and the dual-pack git identity.
    #[test]
    fn provided_host_abi_hash_stable_across_native_body_edit() {
        // The descriptor holds no addresses: a host rebuilt after a native body edit registers
        // the same exports (maybe in another order) and must give the same digest.
        let build = |exports: Vec<(&'static str, &'static str)>| HostAbiDescriptor {
            pal_version: KERNEL_PAL_VERSION,
            provided_bindings: vec![
                (String::from("makepad_hal"), 0x1111_2222_3333_4444),
                (String::from("makepad_script"), 0x5555_6666_7777_8888),
            ],
            host_c_abi_exports: exports,
        };
        let before = compute_host_abi_sha256(&build(DHO900_HOST_C_ABI_EXPORTS.to_vec()));
        let after = compute_host_abi_sha256(&build(DHO900_HOST_C_ABI_EXPORTS.iter().rev().copied().collect()));
        assert_eq!(before, after, "a native body edit (same exports, any order) keeps the digest");

        let mut binding = build(DHO900_HOST_C_ABI_EXPORTS.to_vec());
        binding.provided_bindings[1].1 ^= 1;
        assert_ne!(compute_host_abi_sha256(&binding), before, "a provided crate's binding flips it");
        let mut sig = build(DHO900_HOST_C_ABI_EXPORTS.to_vec());
        sig.host_c_abi_exports[0].1 = "extern \"C\" fn(u8, *mut u16, u32, *mut u32) -> i64";
        assert_ne!(compute_host_abi_sha256(&sig), before, "an export's signature flips it");
        let mut pal = build(DHO900_HOST_C_ABI_EXPORTS.to_vec());
        pal.pal_version -= 1;
        assert_ne!(compute_host_abi_sha256(&pal), before, "the PAL version flips it");
        let mut wm = build(DHO900_HOST_C_ABI_EXPORTS.to_vec());
        wm.host_c_abi_exports = X86_WM_HOST_C_ABI_EXPORTS.to_vec();
        assert_ne!(compute_host_abi_sha256(&wm), before, "another host's export set differs");
        let rigol_wm = compute_host_abi_sha256(&build(DHO900_WM_HOST_C_ABI_EXPORTS.to_vec()));
        assert_ne!(rigol_wm, before, "the Rigol WM's exports differ from the DSO's");
        assert_ne!(rigol_wm, compute_host_abi_sha256(&wm), "and from the workstation WM's");
        let reordered = build(DHO900_WM_HOST_C_ABI_EXPORTS.iter().rev().copied().collect());
        assert_eq!(compute_host_abi_sha256(&reordered), rigol_wm, "the Rigol WM's digest ignores order");

        // combine_git_oids: one pack keeps its raw oid; two packs depend on both.
        let (base, comm) = ([0x11u8; 20], [0x22u8; 20]);
        assert_eq!(combine_git_oids(base, None, b"MKPGIT-HEAD2"), base, "single-repo passthrough");
        let both = combine_git_oids(base, Some(comm), b"MKPGIT-HEAD2");
        assert_ne!(both, base);
        let mut base2 = base;
        base2[19] ^= 1;
        assert_ne!(combine_git_oids(base2, Some(comm), b"MKPGIT-HEAD2"), both, "the base oid counts");
        let mut comm2 = comm;
        comm2[0] ^= 1;
        assert_ne!(combine_git_oids(base, Some(comm2), b"MKPGIT-HEAD2"), both, "the commercial oid counts");
        assert_ne!(combine_git_oids(base, Some(comm), b"MKPGIT-TREE2"), both, "head and tree domains differ");
        assert_eq!(combine_git_oids(base, Some(comm), b"MKPGIT-HEAD2"), both, "deterministic");
    }

    /// The Rigol WM's exports are the DSO host's and the network seam's, each once.
    #[test]
    fn rigol_wm_exports_cover_the_dso_and_network_hosts() {
        assert_eq!(DHO900_WM_HOST_C_ABI_EXPORTS.len(), DHO900_HOST_C_ABI_EXPORTS.len() + X86_WM_HOST_C_ABI_EXPORTS.len());
        for export in DHO900_HOST_C_ABI_EXPORTS.iter().chain(X86_WM_HOST_C_ABI_EXPORTS) {
            assert!(DHO900_WM_HOST_C_ABI_EXPORTS.contains(export), "{export:?}");
        }
        let mut names: Vec<&str> = DHO900_WM_HOST_C_ABI_EXPORTS.iter().map(|(name, _)| *name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), DHO900_WM_HOST_C_ABI_EXPORTS.len(), "no symbol is exported twice");
        for name in ["__mkp_dho900_capture", "__mkp_dho900_panel_read", "mkp_net_register_ops", "mkp_net_rx_frame", "mkp_wall_clock_ns"] {
            assert!(names.contains(&name), "{name}");
        }
    }

    #[test]
    fn boot_app_follows_the_store_key_then_what_the_store_holds() {
        assert_eq!(BootApp::parse("wm\n"), Some(BootApp::Wm));
        assert_eq!(BootApp::parse(" DSO "), Some(BootApp::Dso));
        assert_eq!(BootApp::parse(""), None);
        assert_eq!(BootApp::parse("makepad-wm"), None);
        // the key wins when the store holds what it names
        assert_eq!(BootApp::choose(Some(BootApp::Wm), true, true), Some(BootApp::Wm));
        assert_eq!(BootApp::choose(Some(BootApp::Dso), true, true), Some(BootApp::Dso));
        // no key, or a key naming an app the store lacks: the default, else the other
        assert_eq!(BootApp::choose(None, true, true), Some(BootApp::DEFAULT));
        assert_eq!(BootApp::choose(Some(BootApp::Wm), true, false), Some(BootApp::Dso));
        assert_eq!(BootApp::choose(Some(BootApp::Dso), false, true), Some(BootApp::Wm));
        assert_eq!(BootApp::choose(None, false, true), Some(BootApp::Wm));
        assert_eq!(BootApp::choose(None, true, false), Some(BootApp::Dso));
        assert_eq!(BootApp::choose(Some(BootApp::Wm), false, false), None);
    }

    #[test]
    fn host_abi_digest_is_canonical_and_binds_every_input() {
        let abi = sample_host_abi();
        let digest = compute_host_abi_sha256(&abi);
        // A native body edit keeps the same bindings and signatures, in any order.
        let reordered = HostAbiDescriptor {
            pal_version: abi.pal_version,
            provided_bindings: abi.provided_bindings.iter().rev().cloned().collect(),
            host_c_abi_exports: abi.host_c_abi_exports.iter().rev().copied().collect(),
        };
        assert_eq!(compute_host_abi_sha256(&reordered), digest);
        let mut binding = abi.clone();
        binding.provided_bindings[0].1 ^= 1;
        let mut signature = abi.clone();
        signature.host_c_abi_exports[0].1 = "extern \"C\" fn(*mut u8, usize, u32) -> i32";
        let mut pal = abi.clone();
        pal.pal_version -= 1;
        for changed in [binding, signature, pal] {
            assert_ne!(compute_host_abi_sha256(&changed), digest);
        }

        // Cache budget auto-sizing across Rigol SD and workstation NVMe sizes.
        assert_eq!(auto_cache_budget_bytes(Some((20 << 20, 40 << 20))), 32 << 20);
        assert_eq!(auto_cache_budget_bytes(Some((80 << 20, 160 << 20))), 60 << 20);
        assert_eq!(auto_cache_budget_bytes(Some((300 << 20, 512 << 20))), 172 << 20);
        assert_eq!(auto_cache_budget_bytes(Some((2 << 30, 4 << 30))), (2 << 30) - JIT_CACHE_COW_HEADROOM_LARGE);
        assert_eq!(auto_cache_budget_bytes(Some((40 << 30, 64 << 30))), JIT_CACHE_BUDGET_MAX);
        assert_eq!(auto_cache_budget_bytes(None), JIT_CACHE_BUDGET_DEFAULT);
    }

    // ------------------------------------------------------------ v2 pool keys, seals and releases

    use super::pool_fixture::*;
    use crate::pool_wire::{MissReason, NeverCancel, TierRank};

    #[test]
    fn pool_keys_are_strict_and_fit_one_store_put() {
        let pack = PoolFile { kind: PoolFileKind::Pack, id: FileId16([0xab; 16]) };
        let key = PoolKey::of(pack);
        assert_eq!(key.as_str(), "/cache/code/packs/abababababababababababababababab.pack");
        assert_eq!(parse_pool_key(key.as_str()), Some(pack));
        let index = PoolFile { kind: PoolFileKind::Index, id: FileId16([1; 16]) };
        assert_eq!(PoolKey::of(index).as_str(), "/cache/code/indices/01010101010101010101010101010101.idx");
        assert_eq!(parse_pool_key(PoolKey::of(index).as_str()), Some(index));
        for bad in [
            "/cache/code/packs/../../etc/passwd.pack", "/cache/code/packs/../../../../../../../../../../ab.pack",
            "/cache/code/packs/ABABABABABABABABABABABABABABABAB.pack", "/cache/code/packs/abab.pack",
            "/cache/code/packs/00000000000000000000000000000000.pack", "/cache/code/indices/abababababababababababababababab.pack",
            "/cache/code/packs/abababababababababababababababab.pack/x", POOL_SELECTOR_KEY, "",
        ] {
            assert_eq!(parse_pool_key(bad), None, "{bad}");
        }
        let max = (STORE_PUT_MAX_BYTES - 4 - key.as_bytes().len()) as u64;
        assert!(fits_store_put(key.as_bytes(), max));
        assert!(!fits_store_put(key.as_bytes(), max + 1));
        assert!(!fits_store_put(key.as_bytes(), u64::MAX), "the sum is checked, never wrapped");
    }

    #[test]
    fn llsc_lse_and_x64_are_separate_partitions() {
        let [llsc, lse, x64] = [PoolTarget::Aarch64LinuxLlsc, PoolTarget::Aarch64LinuxLse, PoolTarget::X86_64Linux].map(|t| seal(&inputs("wm", t)));
        for (a, b) in [(&llsc, &lse), (&lse, &x64), (&llsc, &x64)] {
            assert_eq!(seal_mismatch(a, b), Some(SealField::Target));
            assert_ne!(a.key, b.key);
        }
        assert_eq!(seal_mismatch(&llsc, &seal(&inputs("wm", PoolTarget::Aarch64LinuxLlsc))), None, "sealing is deterministic");
        for t in PoolTarget::ALL {
            assert_eq!(PoolTarget::parse(t.tag()), Some(t));
        }
        assert_eq!(PoolTarget::Aarch64LinuxLlsc.check_cpu_features(ABI_A64_LSE), Err(SealError::CpuFeatures));
        assert_eq!(PoolTarget::Aarch64LinuxLse.check_cpu_features(0), Err(SealError::CpuFeatures));
        assert_eq!(PoolTarget::Aarch64LinuxLse.check_cpu_features(ABI_A64_LSE), Ok(()));
        assert_eq!(PoolTarget::X86_64Linux.check_cpu_features(ABI_A64_LSE), Err(SealError::CpuFeatures));
        assert_eq!(PoolTarget::Aarch64LinuxLlsc.check_cpu_features(crate::pool_wire::record::ABI_X64_AVX2), Err(SealError::CpuFeatures));
        let lse_on_llsc = PoolSealInputs { cpu_features: ABI_A64_LSE, ..inputs("wm", PoolTarget::Aarch64LinuxLlsc) };
        assert_eq!(pool_app_seal(&lse_on_llsc, &pristine_pool_source_seal(&lse_on_llsc).unwrap()), Err(SealError::CpuFeatures));
    }

    #[test]
    fn warm_pairings_follow_the_board_matrix() {
        use PoolTarget::*;
        for (target, app) in [(Aarch64LinuxLlsc, "dso"), (Aarch64LinuxLlsc, "wm"), (Aarch64LinuxLse, "wm"), (X86_64Linux, "wm"), (Aarch64MacosLse, "makepad-example")] {
            assert_eq!(check_warm_pairing(target, app), Ok(()), "{target:?} {app}");
        }
        for (target, app) in [(Aarch64LinuxLse, "dso"), (X86_64Linux, "dso"), (X86_64Linux, "sandbox"), (Aarch64LinuxLlsc, "makepad-example"),
            (Aarch64MacosLse, "wm"), (X86_64Macos, "")] {
            assert_eq!(check_warm_pairing(target, app), Err(SealError::UnsupportedPairing), "{target:?} {app}");
        }
        let dso = seal(&inputs("dso", Aarch64LinuxLlsc)).key;
        assert!(warm_pairing_digest(Aarch64LinuxLlsc, &dso));
        assert!(!warm_pairing_digest(Aarch64LinuxLse, &dso), "an LL/SC seal never pairs with an LSE receiver");
        let wm = seal(&inputs("wm", Aarch64LinuxLse)).key;
        assert!(warm_pairing_digest(Aarch64LinuxLse, &wm));
        assert!(!warm_pairing_digest(Aarch64LinuxLlsc, &wm) && !warm_pairing_digest(X86_64Linux, &wm));
    }

    #[test]
    fn app_seal_binds_every_input_and_refuses_unmeasured_ones() {
        let ok = inputs("dso", PoolTarget::Aarch64LinuxLlsc);
        let refuse = |i: PoolSealInputs<'_>| pool_app_seal(&i, &pristine_pool_source_seal(&i).unwrap()).unwrap_err();
        assert_eq!(refuse(PoolSealInputs { std_digest: "", ..ok }), SealError::MissingStd);
        assert_eq!(refuse(PoolSealInputs { packs: SourcePacks { commercial: None, ..ok.packs }, ..ok }), SealError::MissingCommercial);
        assert_eq!(refuse(PoolSealInputs { target: PoolTarget::Aarch64LinuxLse, cpu_features: ABI_A64_LSE, ..ok }), SealError::UnsupportedPairing);
        for unmeasured in [
            PoolSealInputs { codegen_id: [0; 16], ..ok }, PoolSealInputs { front_id: [0; 16], ..ok }, PoolSealInputs { binary: [0; 32], ..ok },
            PoolSealInputs { host_abi: [0; 32], ..ok }, PoolSealInputs { packs: SourcePacks { base: PackIdentity { root: [0; 20], ..ok.packs.base }, ..ok.packs }, ..ok },
        ] {
            assert_eq!(refuse(unmeasured), SealError::MissingIdentity);
        }
        let base = seal(&ok);
        let moved = |i: PoolSealInputs<'_>| seal_mismatch(&base, &seal(&i));
        assert_eq!(moved(PoolSealInputs { cfgs: &["unix"], ..ok }), Some(SealField::Abi));
        assert_eq!(moved(PoolSealInputs { front_id: [1; 16], ..ok }), Some(SealField::Codegen));
        assert_eq!(moved(PoolSealInputs { host_abi: [1; 32], ..ok }), Some(SealField::HostAbi));
        assert_eq!(moved(PoolSealInputs { codegen_opts_hash: 1, ..ok }), Some(SealField::Options));
        assert_eq!(moved(PoolSealInputs { binary: [1; 32], ..ok }), Some(SealField::Binary));
        assert_eq!(moved(PoolSealInputs { std_digest: "std-2", ..ok }), Some(SealField::Std));
        assert_eq!(moved(PoolSealInputs { app: "wm", packs: SourcePacks { commercial: None, ..ok.packs }, ..ok }), Some(SealField::App));
        assert_eq!(moved(PoolSealInputs { profile: "debug", ..ok }), Some(SealField::Profile));
        assert_eq!(moved(PoolSealInputs { packs: SourcePacks { base: PackIdentity { head: [9; 20], ..ok.packs.base }, ..ok.packs }, ..ok }), Some(SealField::Source));
        let commercial = PackIdentity { root: [9; 20], ..ok.packs.commercial.unwrap() };
        assert_eq!(moved(PoolSealInputs { packs: SourcePacks { commercial: Some(commercial), ..ok.packs }, ..ok }), Some(SealField::Source));
        let with_apps = PoolSealInputs { packs: SourcePacks { apps: Some(commercial), ..ok.packs }, ..ok };
        assert_eq!(moved(with_apps), Some(SealField::Source));
        let changed = PoolSealInputs { packs: SourcePacks { apps: Some(PackIdentity { idx_trailer: [8; 40], ..commercial }), ..ok.packs }, ..ok };
        assert_ne!(pristine_pool_source_seal(&with_apps), pristine_pool_source_seal(&changed));
    }

    fn source_with(i: &PoolSealInputs<'_>, entries: &[(&str, &[u8])]) -> SourceSeal {
        pool_source_seal(i,
            |prefix| Some(entries.iter().filter(|(k, _)| k.as_bytes().starts_with(prefix)).flat_map(|(k, _)| k.bytes().chain([0])).collect()),
            |key| entries.iter().find(|(k, _)| k.as_bytes() == key).map(|(_, v)| v.to_vec())).unwrap()
    }

    #[test]
    fn source_seal_counts_deltas_direct_sources_and_overlay_edits() {
        let i = inputs("wm", PoolTarget::X86_64Linux);
        let pristine = pristine_pool_source_seal(&i).unwrap();
        assert!(pristine.pristine());
        assert_eq!(source_with(&i, &[]), pristine);
        let delta = source_with(&i, &[("/git/packs/manifest.bin", &b"delta"[..])]);
        let direct = source_with(&i, &[("/src/main.rs", &b"fn main() {}"[..])]);
        let edits = source_with(&i, &[("/overlay/src/a.rs", &b"a"[..]), ("/overlay/deleted/b.rs", &b""[..])]);
        assert_eq!([delta, direct, edits].map(|s| (s.deltas, s.direct, s.overlay)), [(1, 0, 0), (0, 1, 0), (0, 0, 2)]);
        for s in [delta, direct, edits] {
            assert!(!s.pristine());
            assert_ne!(s.digest, pristine.digest);
        }
        assert_eq!([pristine, delta, direct, edits].map(|s| s.edited()), [false, false, false, true]);
        let dirty = pristine_pool_source_seal(&PoolSealInputs { overlay_diff_sha256: [1; 32], ..i }).unwrap();
        assert!(!dirty.overlay_digest_clean && !dirty.pristine() && dirty.edited());
        assert_ne!(dirty.digest, pristine.digest);
        assert_eq!(pool_source_seal(&i, |_| None, |_| None), Err(SealError::SourceUnreadable));
    }

    /// A one-app generation 7 for `app` on `target`: three O3 slots and two data objects.
    fn release_pool(app: &'static str, target: PoolTarget) -> (PoolSealInputs<'static>, TestPool) {
        let i = inputs(app, target);
        (i, pool(7, &[AppSpec::new(seal(&i), &[1, 2, 3], &[1, 2])], &[1], 2))
    }

    #[test]
    fn release_qualification_needs_exact_inputs_o3_and_a_strict_warm_launch() {
        use ReleaseRefusal::*;
        let spec = ReleaseSpec { target: PoolTarget::Aarch64LinuxLlsc, app: "dso" };
        let (i, p) = release_pool("dso", spec.target);
        let index = Index::decode(&p.root, p.tuple, &NeverCancel).unwrap();
        let source = pristine_pool_source_seal(&i).unwrap();
        let qualify = |spec: &ReleaseSpec<'_>, i: &PoolSealInputs<'_>, source: &SourceSeal, v: &LaunchVerdict| {
            ReleaseQualification::qualify(spec, i, source, &index, p.tuple, v, &NeverCancel).map(|_| ())
        };
        assert_eq!(qualify(&spec, &i, &source, &hit(7)), Ok(()));
        assert_eq!(qualify(&ReleaseSpec { target: PoolTarget::Aarch64LinuxLse, ..spec }, &i, &source, &hit(7)), Err(WrongTarget));
        assert_eq!(qualify(&ReleaseSpec { app: "wm", ..spec }, &i, &source, &hit(7)), Err(WrongApp));
        assert_eq!(qualify(&spec, &PoolSealInputs { std_digest: "", ..i }, &source, &hit(7)), Err(Seal(SealError::MissingStd)));
        assert_eq!(qualify(&spec, &PoolSealInputs { packs: SourcePacks { commercial: None, ..i.packs }, ..i }, &source, &hit(7)), Err(Seal(SealError::MissingCommercial)));
        for dirty in [SourceSeal { overlay: 1, ..source }, SourceSeal { direct: 1, ..source }, SourceSeal { overlay_digest_clean: false, ..source }] {
            assert_eq!(qualify(&spec, &i, &dirty, &hit(7)), Err(DirtyOverlay));
        }
        assert_eq!(qualify(&spec, &i, &SourceSeal { deltas: 1, ..source }, &hit(7)), Err(SourceDeltas));
        assert_eq!(qualify(&spec, &PoolSealInputs { std_digest: "std-2", ..i }, &source, &hit(7)), Err(SealMismatch(SealField::Std)));
        assert_eq!(qualify(&spec, &i, &SourceSeal { digest: Digest32([1; 32]), ..source }, &hit(7)), Err(SealMismatch(SealField::Source)));
        assert_eq!(qualify(&spec, &PoolSealInputs { profile: "debug", ..i }, &source, &hit(7)), Err(NoApp));
        for (v, want) in [
            (LaunchVerdict { compiled: 1, ..hit(7) }, Compiled(1)),
            (LaunchVerdict { demand: 2, ..hit(7) }, Demand(2)),
            (LaunchVerdict { urgent: 3, ..hit(7) }, Urgent(3)),
            (LaunchVerdict { miss: Some(MissReason::ColdStore), ..hit(7) }, Unwarmed),
            (LaunchVerdict { linked: 2, missing: 1, ..hit(7) }, Unwarmed),
            (LaunchVerdict { front: FrontStatus::Failed, ..hit(7) }, Unwarmed),
            (LaunchVerdict { version: LaunchVerdict::VERSION + 1, ..hit(7) }, Unwarmed),
            (hit(6), Unwarmed),
        ] {
            assert_eq!(qualify(&spec, &i, &source, &v), Err(want), "{v:?}");
        }
        let mixed = |slots: Vec<(u8, Option<TierRank>)>| {
            let p = pool(7, &[AppSpec { slots, ..AppSpec::new(seal(&i), &[], &[1]) }], &[1], 2);
            let index = Index::decode(&p.root, p.tuple, &NeverCancel).unwrap();
            ReleaseQualification::qualify(&spec, &i, &source, &index, p.tuple, &hit(7), &NeverCancel).map(|_| ())
        };
        let o1 = mixed(vec![(1, Some(TierRank::O3Baseline)), (2, Some(TierRank::O1)), (3, Some(TierRank::O3Pgo))]);
        assert!(matches!(o1, Err(NotO3Complete(c)) if (c.slots, c.selected, c.o3) == (3, 3, 2)), "{o1:?}");
        let compile_only_root = mixed(vec![(1, Some(TierRank::O3Baseline)), (2, None), (3, Some(TierRank::O3Baseline))]);
        assert!(matches!(compile_only_root, Err(NotO3Complete(c)) if c.compile_only_required == 1), "{compile_only_root:?}");
        assert_eq!(mixed(vec![(1, Some(TierRank::O3Baseline)), (2, Some(TierRank::O3Pgo)), (3, None)]), Ok(()), "a cold compile-only slot is a soft miss");
        let provisional = AppSpec { provisional: vec![2], ..AppSpec::new(seal(&i), &[1, 2, 3], &[1]) };
        let p = pool(7, &[provisional], &[1], 2);
        assert!(Index::decode(&p.root, p.tuple, &NeverCancel).is_err(), "a provisional winner never decodes, so it never qualifies");
    }

    #[test]
    fn release_qualification_survives_a_repack_and_follows_the_closure() {
        use ReleaseRefusal::*;
        for (app, target) in [("dso", PoolTarget::Aarch64LinuxLlsc), ("wm", PoolTarget::Aarch64LinuxLse), ("wm", PoolTarget::X86_64Linux)] {
            let spec = ReleaseSpec { target, app };
            let (i, p) = release_pool(app, target);
            let source = pristine_pool_source_seal(&i).unwrap();
            let index = Index::decode(&p.root, p.tuple, &NeverCancel).unwrap();
            let q = ReleaseQualification::qualify(&spec, &i, &source, &index, p.tuple, &hit(7), &NeverCancel).unwrap();
            assert_eq!(q.holds(&spec, &i, &source, &index, &NeverCancel), Ok(()));
            // Other packs and frames, other global data ordinals and another app in the root.
            let other = AppSpec::new(seal(&inputs("other-app", PoolTarget::Aarch64MacosLse)), &[4, 5], &[0]);
            let repacked = pool(9, &[AppSpec::new(seal(&i), &[1, 2, 3], &[1, 2]), other], &[5, 6, 7], 1);
            assert_ne!(repacked.packs, p.packs);
            let ri = Index::decode(&repacked.root, repacked.tuple, &NeverCancel).unwrap();
            assert_eq!(q.holds(&spec, &i, &source, &ri, &NeverCancel), Ok(()), "{app} on {target:?}");
            for changed in [
                AppSpec { slots: vec![(1, Some(TierRank::O3Baseline)), (2, Some(TierRank::O3Pgo)), (3, Some(TierRank::O3Baseline))], ..AppSpec::new(seal(&i), &[], &[1, 2]) },
                AppSpec::new(seal(&i), &[1, 2, 3, 4], &[1, 2]),
                AppSpec::new(seal(&i), &[1, 2, 3], &[1]),
            ] {
                let c = pool(9, &[changed], &[1], 2);
                let ci = Index::decode(&c.root, c.tuple, &NeverCancel).unwrap();
                assert_eq!(q.holds(&spec, &i, &source, &ci, &NeverCancel), Err(ClosureChanged));
            }
            // The partitions never share a qualification.
            for t in [PoolTarget::Aarch64LinuxLlsc, PoolTarget::Aarch64LinuxLse, PoolTarget::X86_64Linux].into_iter().filter(|&t| t != target) {
                let other = inputs("wm", t);
                let held = q.holds(&ReleaseSpec { target: t, app: "wm" }, &other, &pristine_pool_source_seal(&other).unwrap(), &index, &NeverCancel);
                assert_eq!(held, Err(NoApp), "{target:?} qualification on {t:?}");
            }
            let rebuilt = PoolSealInputs { binary: [1; 32], ..i };
            assert_eq!(q.holds(&spec, &rebuilt, &source, &index, &NeverCancel), Err(SealMismatch(SealField::Binary)));
        }
    }

    #[test]
    fn release_qualification_round_trips_and_refuses_damage() {
        let spec = ReleaseSpec { target: PoolTarget::Aarch64LinuxLlsc, app: "wm" };
        let (i, p) = release_pool("wm", spec.target);
        let index = Index::decode(&p.root, p.tuple, &NeverCancel).unwrap();
        let q = ReleaseQualification::qualify(&spec, &i, &pristine_pool_source_seal(&i).unwrap(), &index, p.tuple, &hit(7), &NeverCancel).unwrap();
        let mut bytes = Vec::new();
        q.encode(&mut VecWriter(&mut bytes)).unwrap();
        assert_eq!(bytes.len(), ReleaseQualification::LEN);
        assert_eq!(ReleaseQualification::decode(&bytes), Ok(q));
        for at in (0..bytes.len()).step_by(7).chain([bytes.len() - 1]) {
            let mut bad = bytes.clone();
            bad[at] ^= 0x40;
            assert!(ReleaseQualification::decode(&bad).is_err(), "flip at {at}");
        }
        assert!(ReleaseQualification::decode(&bytes[1..]).is_err());
        let lazy = ReleaseQualification { verdict: LaunchVerdict { demand: 1, ..q.verdict }, ..q };
        assert!(lazy.encode(&mut VecWriter(&mut Vec::new())).is_err(), "only strict warm launches encode");
        // A demand count behind a valid checksum is refused as well.
        let demand = 8 + AppSeal::LEN + Digest32::LEN + 4 + 5 * 8;
        bytes[demand] = 1;
        let body = ReleaseQualification::LEN - 4;
        let crc = crc32_ieee(&bytes[..body]);
        bytes[body..].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(ReleaseQualification::decode(&bytes), Err(WireError::Invalid { field: "release verdict" }));
    }
}
