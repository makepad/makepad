#![forbid(unsafe_code)]
//! O(1) persistent Relax JIT boot cache envelope (`MKPJIT01`) and invalidation classifier.
//!
//! Architecture-neutral, `no_std + alloc` core shared between the resident `makepad-jit` host
//! (`os/makepad_os/jit_host/src/jit_cache.rs`) and host unit tests.

use alloc::string::String;
use alloc::vec::Vec;
use crate::abi::crc32_ieee;
use crate::ota::Sha256;

pub const JIT_MANIFEST_PATH: &str = "/cache/jit_boot_manifest.bin";
pub const JIT_MANIFEST_TMP_PATH: &str = "/cache/jit_boot_manifest.bin.tmp";
pub const JIT_CACHE_DIR: &str = "/cache/relax";
pub const JIT_MANIFEST_MAGIC: [u8; 8] = *b"MKPJIT01";
pub const JIT_MANIFEST_VERSION: u32 = 1;
pub const JIT_MANIFEST_BYTES: usize = 192;

pub const JIT_FLAG_HAS_STARTUP_IMAGE: u32 = 1 << 0;
pub const JIT_FLAG_HAS_O3_AHEAD: u32 = 1 << 1;

pub const JIT_CACHE_BUDGET_MIN: u64 = 32 << 20;
pub const JIT_CACHE_BUDGET_MAX: u64 = 1024 << 20;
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
    pub flags: u32,                         // [12..16] bit 0: has_startup_image, bit 1: has_o3_ahead
    pub app_id_hash: u64,                   // [16..24] SipHash("dso" | "wm" | manifest_rel_path)
    pub target_tag_hash: u64,               // [24..32] SipHash(relax_compiler::codegen_id::target_tag())
    pub relax_codegen_id: [u8; 16],         // [32..48] relax_compiler::codegen_id::id().to_le_bytes()
    pub relax_front_id: [u8; 16],           // [48..64] relax_compiler::codegen_id::front_id().to_le_bytes()
    pub git_head_oid: [u8; 20],             // [64..84] active Git HEAD commit SHA-1 (zeros if non-git)
    pub git_root_tree_oid: [u8; 20],        // [84..104] active Git root tree SHA-1 (zeros if non-git)
    pub overlay_diff_sha256: [u8; 32],      // [104..136] SHA-256 of sorted /overlay/src/* + /overlay/deleted/*
    pub provided_host_abi_sha256: [u8; 32], // [136..168] SHA-256 of provided::binding_identities + host C-ABI symbol signatures + KernelPal version/arch
    pub codegen_opts_hash: u64,             // [168..176] SipHash(opt_level, const_table, target_features, cfg_flags)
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

impl CacheMissReason {
    /// Whether unchanged crate `.rcs` stores from `/cache/relax` can be incrementally reused
    /// across this miss (true only when compiler, target arch, codegen opts, and host ABI are
    /// unchanged and only Git source or `/overlay` changed).
    pub const fn reuse_rcs_stores(self) -> bool {
        matches!(self, Self::GitTreeChanged | Self::OverlayChanged)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheProbeOutcome {
    /// Exact match on every invalidation input AND Relax startup store exists on `/cache/relax`.
    /// Boot skips Galaxy splash and enters fast prelinked W^X reload path.
    WarmHit {
        manifest: JitBootManifest,
    },
    /// Any input changed or manifest missing/corrupt.
    /// Boot starts Galaxy splash immediately; if `reuse_rcs_stores` is true (only Git/Overlay
    /// changed, same compiler/host ABI), Relax incrementally reuses unchanged crate `.rcs` files.
    ColdMiss {
        reason: CacheMissReason,
        reuse_rcs_stores: bool,
        expected: JitBootManifest,
    },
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
    let arch = target_arch_str().as_bytes();
    h.update(&(arch.len() as u64).to_le_bytes());
    h.update(arch);

    h.update(&(bindings.len() as u64).to_le_bytes());
    for (name, binding) in bindings {
        let nb = name.as_bytes();
        h.update(&(nb.len() as u64).to_le_bytes());
        h.update(nb);
        h.update(&binding.to_le_bytes());
    }

    h.update(&(exports.len() as u64).to_le_bytes());
    for (sym, sig) in exports {
        let sb = sym.as_bytes();
        let gb = sig.as_bytes();
        h.update(&(sb.len() as u64).to_le_bytes());
        h.update(sb);
        h.update(&(gb.len() as u64).to_le_bytes());
        h.update(gb);
    }

    h.finalize()
}

/// The Rigol DHO924S host's C-ABI exports JIT code links by name (`dho900_bridge`), with their
/// canonical signatures: part of the host ABI the boot cache is keyed on.
pub const DHO900_HOST_C_ABI_EXPORTS: &[(&str, &str)] = &[
    ("__mkp_dho900_capture", "extern \"C\" fn(u8, *mut u16, u32, *mut u32, *mut u8) -> i64"),
    ("__mkp_dho900_configure", "extern \"C\" fn(u8, u64, u32, f64, u8, u8, f64, u8) -> i32"),
    ("__mkp_dho900_panel_read", "extern \"C\" fn(*mut u8, usize) -> isize"),
    ("__mkp_dho900_panel_write", "extern \"C\" fn(*const u8, usize) -> isize"),
    ("__mkp_dho900_reboot_to_stock", "extern \"C\" fn(u64) -> i32"),
];

/// The x86_64 workstation host's C-ABI exports JIT code links by name (`net_bridge`), with their
/// canonical signatures.
pub const X86_WM_HOST_C_ABI_EXPORTS: &[(&str, &str)] = &[
    ("mkp_getrandom", "extern \"C\" fn(*mut u8, usize) -> usize"),
    ("mkp_monotonic_ns", "extern \"C\" fn() -> u64"),
    ("mkp_net_mac", "extern \"C\" fn(*mut u8) -> i32"),
    ("mkp_net_register_ops", "extern \"C\" fn(*const NetSocketOps) -> i32"),
    ("mkp_net_rx_frame", "extern \"C\" fn(*mut u8, usize, i64) -> i64"),
    ("mkp_net_tx_frame", "extern \"C\" fn(*const u8, usize) -> i32"),
    ("mkp_wall_clock_secs", "extern \"C\" fn() -> u64"),
];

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

/// Pure O(1) manifest classification core: validates raw manifest bytes against `expected` and
/// checks `startup_image_present` only after every envelope field matches.
///
/// Non-reusable ABI checks (`AppMismatch`, `TargetArchMismatch`, `CompilerAbiChanged`,
/// `HostAbiChanged`, `CodegenOptsChanged`) are evaluated BEFORE source-only checks
/// (`GitTreeChanged`, `OverlayChanged`) so a combined compiler + source update never incorrectly
/// reports `reuse_rcs_stores == true`.
pub fn probe_manifest_bytes(
    raw: Option<&[u8]>,
    expected: &JitBootManifest,
    startup_image_present: impl FnOnce() -> bool,
) -> CacheProbeOutcome {
    let cold = |reason: CacheMissReason| CacheProbeOutcome::ColdMiss {
        reason,
        reuse_rcs_stores: reason.reuse_rcs_stores(),
        expected: *expected,
    };

    let Some(bytes) = raw else {
        return cold(CacheMissReason::MissingManifest);
    };
    let stored = match JitBootManifest::from_bytes(bytes) {
        Ok(m) => m,
        Err(reason) => return cold(reason),
    };

    if stored.app_id_hash != expected.app_id_hash {
        return cold(CacheMissReason::AppMismatch);
    }
    if stored.target_tag_hash != expected.target_tag_hash {
        return cold(CacheMissReason::TargetArchMismatch);
    }
    if stored.relax_codegen_id != expected.relax_codegen_id
        || stored.relax_front_id != expected.relax_front_id
    {
        return cold(CacheMissReason::CompilerAbiChanged);
    }
    if stored.provided_host_abi_sha256 != expected.provided_host_abi_sha256 {
        return cold(CacheMissReason::HostAbiChanged);
    }
    if stored.codegen_opts_hash != expected.codegen_opts_hash {
        return cold(CacheMissReason::CodegenOptsChanged);
    }
    if stored.git_head_oid != expected.git_head_oid
        || stored.git_root_tree_oid != expected.git_root_tree_oid
    {
        return cold(CacheMissReason::GitTreeChanged);
    }
    if stored.overlay_diff_sha256 != expected.overlay_diff_sha256 {
        return cold(CacheMissReason::OverlayChanged);
    }
    if !startup_image_present() {
        return cold(CacheMissReason::StartupStoreMissing);
    }

    CacheProbeOutcome::WarmHit { manifest: stored }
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
    use alloc::vec;

    fn sample_host_abi() -> HostAbiDescriptor {
        HostAbiDescriptor {
            pal_version: 5,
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
            flags: JIT_FLAG_HAS_STARTUP_IMAGE | JIT_FLAG_HAS_O3_AHEAD,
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
            pal_version: 6,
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
        pal.pal_version += 1;
        assert_ne!(compute_host_abi_sha256(&pal), before, "the PAL version flips it");
        let mut wm = build(DHO900_HOST_C_ABI_EXPORTS.to_vec());
        wm.host_c_abi_exports = X86_WM_HOST_C_ABI_EXPORTS.to_vec();
        assert_ne!(compute_host_abi_sha256(&wm), before, "another host's export set differs");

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

    #[test]
    fn jit_probe_invalidation_matrix() {
        let abi = sample_host_abi();
        let expected = sample_manifest(&abi);
        let valid_bytes = expected.to_bytes();

        // 0. Exact match -> WarmHit.
        assert_eq!(
            probe_manifest_bytes(Some(&valid_bytes), &expected, || true),
            CacheProbeOutcome::WarmHit { manifest: expected },
        );

        // Native body edit (same HostAbiDescriptor signatures/bindings, even reordered) -> WarmHit!
        let reordered_abi = HostAbiDescriptor {
            pal_version: abi.pal_version,
            provided_bindings: vec![
                (String::from("makepad_script"), 0x5555_6666_7777_8888),
                (String::from("makepad_hal"), 0x1111_2222_3333_4444),
            ],
            host_c_abi_exports: vec![
                ("__mkp_dho900_configure", "extern \"C\" fn(u32, u32) -> i32"),
                ("__mkp_dho900_capture", "extern \"C\" fn(*mut u8, usize) -> i32"),
            ],
        };
        let expected_after_body_fix = sample_manifest(&reordered_abi);
        assert_eq!(expected_after_body_fix.provided_host_abi_sha256, expected.provided_host_abi_sha256);
        assert_eq!(
            probe_manifest_bytes(Some(&valid_bytes), &expected_after_body_fix, || true),
            CacheProbeOutcome::WarmHit { manifest: expected },
            "native body edit with identical HostAbiDescriptor must stay WarmHit",
        );

        let expect_cold = |raw: Option<&[u8]>, exp: &JitBootManifest, startup: bool, reason: CacheMissReason, reuse: bool| {
            let outcome = probe_manifest_bytes(raw, exp, || startup);
            match outcome {
                CacheProbeOutcome::ColdMiss { reason: got_reason, reuse_rcs_stores, expected: got_exp } => {
                    assert_eq!(got_reason, reason, "unexpected miss reason");
                    assert_eq!(reuse_rcs_stores, reuse, "unexpected reuse_rcs_stores for {reason:?}");
                    assert_eq!(got_exp, *exp);
                }
                CacheProbeOutcome::WarmHit { .. } => panic!("expected ColdMiss({reason:?}), got WarmHit"),
            }
        };

        // 1. MissingManifest
        expect_cold(None, &expected, true, CacheMissReason::MissingManifest, false);

        // 2. CorruptManifestCrc
        let mut corrupt = valid_bytes;
        corrupt[64] ^= 0x01;
        expect_cold(Some(&corrupt), &expected, true, CacheMissReason::CorruptManifestCrc, false);

        // 3. VersionMismatch (valid CRC + valid magic, bumped version)
        let mut ver_m = expected;
        ver_m.version = JIT_MANIFEST_VERSION + 1;
        let ver_bytes = ver_m.to_bytes();
        expect_cold(Some(&ver_bytes), &expected, true, CacheMissReason::VersionMismatch, false);

        // 4. AppMismatch
        let mut app_m = expected;
        app_m.app_id_hash = hash_app_id("makepad-wm");
        expect_cold(Some(&app_m.to_bytes()), &expected, true, CacheMissReason::AppMismatch, false);

        // 5. TargetArchMismatch (e.g. aarch64-linux-lse vs aarch64-linux-llsc)
        let mut arch_m = expected;
        arch_m.target_tag_hash = hash_target_tag("aarch64-linux-lse");
        expect_cold(Some(&arch_m.to_bytes()), &expected, true, CacheMissReason::TargetArchMismatch, false);

        // 6. CompilerAbiChanged (both relax_codegen_id and relax_front_id)
        let mut cg_m = expected;
        cg_m.relax_codegen_id[0] ^= 0xff;
        expect_cold(Some(&cg_m.to_bytes()), &expected, true, CacheMissReason::CompilerAbiChanged, false);
        let mut front_m = expected;
        front_m.relax_front_id[15] ^= 0xff;
        expect_cold(Some(&front_m.to_bytes()), &expected, true, CacheMissReason::CompilerAbiChanged, false);

        // 7. GitTreeChanged (both head_oid and root_tree_oid -> reuse_rcs_stores == true)
        let mut head_m = expected;
        head_m.git_head_oid[0] ^= 1;
        expect_cold(Some(&head_m.to_bytes()), &expected, true, CacheMissReason::GitTreeChanged, true);
        let mut tree_m = expected;
        tree_m.git_root_tree_oid[19] ^= 1;
        expect_cold(Some(&tree_m.to_bytes()), &expected, true, CacheMissReason::GitTreeChanged, true);

        // 8. OverlayChanged (-> reuse_rcs_stores == true)
        let mut ov_m = expected;
        ov_m.overlay_diff_sha256[7] ^= 0x80;
        expect_cold(Some(&ov_m.to_bytes()), &expected, true, CacheMissReason::OverlayChanged, true);

        // 9. HostAbiChanged (binding change, C-ABI signature change, PAL version change -> reuse == false)
        let mut abi2 = abi.clone();
        abi2.provided_bindings[0].1 ^= 1;
        let mut host_m = expected;
        host_m.provided_host_abi_sha256 = compute_host_abi_sha256(&abi2);
        expect_cold(Some(&host_m.to_bytes()), &expected, true, CacheMissReason::HostAbiChanged, false);

        let mut abi3 = abi.clone();
        abi3.host_c_abi_exports[0].1 = "extern \"C\" fn(*mut u8, usize, u32) -> i32";
        host_m.provided_host_abi_sha256 = compute_host_abi_sha256(&abi3);
        expect_cold(Some(&host_m.to_bytes()), &expected, true, CacheMissReason::HostAbiChanged, false);

        let mut abi4 = abi.clone();
        abi4.pal_version = 6;
        host_m.provided_host_abi_sha256 = compute_host_abi_sha256(&abi4);
        expect_cold(Some(&host_m.to_bytes()), &expected, true, CacheMissReason::HostAbiChanged, false);

        // 10. CodegenOptsChanged (-> reuse == false)
        let mut opts_m = expected;
        opts_m.codegen_opts_hash ^= 1;
        expect_cold(Some(&opts_m.to_bytes()), &expected, true, CacheMissReason::CodegenOptsChanged, false);

        // 11. StartupStoreMissing
        expect_cold(Some(&valid_bytes), &expected, false, CacheMissReason::StartupStoreMissing, false);

        // Combined CompilerAbiChanged + GitTreeChanged MUST classify as CompilerAbiChanged (reuse == false).
        let mut both = expected;
        both.relax_codegen_id[3] ^= 1;
        both.git_root_tree_oid[3] ^= 1;
        expect_cold(Some(&both.to_bytes()), &expected, true, CacheMissReason::CompilerAbiChanged, false);

        // Verify cache budget auto-sizing formula across Rigol SD & workstation NVMe sizes.
        assert_eq!(auto_cache_budget_bytes(Some((20 << 20, 40 << 20))), 32 << 20);
        assert_eq!(auto_cache_budget_bytes(Some((80 << 20, 160 << 20))), 60 << 20);
        assert_eq!(auto_cache_budget_bytes(Some((300 << 20, 512 << 20))), 172 << 20);
        assert_eq!(auto_cache_budget_bytes(Some((2 << 30, 4 << 30))), 1024 << 20);
        assert_eq!(auto_cache_budget_bytes(None), JIT_CACHE_BUDGET_DEFAULT);
    }
}
