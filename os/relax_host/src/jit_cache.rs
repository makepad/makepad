//! The MakepadOS JIT's launch identity: the expected boot identity (the `MKPJIT01` fields the
//! pool seal binds), the mounted source tree, and the code pool seal over `/cache/code/`.
//!
//! The pure seal and identity functions live in `makepad_os_core::jit_manifest` so they are
//! directly host-testable; this module binds them to `relax_compiler` and `makepad_os_std_shim`.

use makepad_os_std_shim as shim;
use makepad_os_core::jit_manifest::{
    boot_tree_key_with_store, overlay_hasher, packed_git_oids, pool_app_seal, pool_source_seal, pristine_pool_source_seal, receiver_seal_inputs,
    PackIdentity, PoolApp, PoolBootRefusal, PoolSealInputs, PoolTarget, SealError, SourcePacks, SourceSeal,
};
use makepad_os_core::pool_wire::recipe::AppSeal;

pub use makepad_os_core::jit_manifest::{
    compute_host_abi_sha256, hash_app_id, hash_target_tag, HostAbiDescriptor, JitBootManifest,
    JIT_CACHE_DIR, JIT_MANIFEST_MAGIC, JIT_MANIFEST_VERSION,
};

/// Builds the expected `JitBootManifest` for the currently booted `makepad-relax` binary, active
/// `MKPGIT01` tree, `/overlay` diff, and `host_abi`.
pub fn build_expected_manifest(
    app_id: &str,
    host_abi: &HostAbiDescriptor,
    codegen_opts_hash: u64,
) -> JitBootManifest {
    let target_tag = relax_compiler::codegen_id::target_tag();
    let nested = |repo| shim::set_domain_fs_cap::base_git(repo).map(|m| (m.head_commit, m.root_tree));
    let (git_head_oid, git_root_tree_oid) = packed_git_oids(
        shim::git_head_oid().unwrap_or_default(), shim::git_tree_oid().unwrap_or_default(),
        nested("commercial"), nested("apps"),
    );
    let mut m = JitBootManifest {
        magic: JIT_MANIFEST_MAGIC,
        version: JIT_MANIFEST_VERSION,
        flags: 0,
        app_id_hash: hash_app_id(app_id),
        target_tag_hash: hash_target_tag(&target_tag),
        relax_codegen_id: relax_compiler::codegen_id::id().to_le_bytes(),
        relax_front_id: relax_compiler::codegen_id::front_id().to_le_bytes(),
        git_head_oid,
        git_root_tree_oid,
        overlay_diff_sha256: shim::overlay_diff_sha256(),
        provided_host_abi_sha256: compute_host_abi_sha256(host_abi),
        codegen_opts_hash,
        startup_slot_count: 0,
        last_cold_compile_ms: 0,
        last_warm_load_ms: 0,
        crc32: 0,
    };
    m.finalize_crc();
    m
}

/// The Git index trailer can straddle two store blocks.
fn pack_identity(pal: &makepad_os_core::abi::KernelPalTable, id: u64) -> Option<PackIdentity> {
    use makepad_os_core::store::{GitPackExtentHeader, STORE_BLOCK_SIZE as BLOCK};
    let (mut lba, mut blocks, mut bytes) = (0, 0, 0);
    if (pal.store_find_extent)(id, &mut lba, &mut blocks, &mut bytes) != 0 || blocks == 0 { return None; }
    let mut buf = [0; BLOCK * 2];
    if (pal.store_read_ext)(lba, buf.as_mut_ptr(), BLOCK) != 0 { return None; }
    let head = GitPackExtentHeader::decode(&buf, bytes).ok()?;
    PackIdentity::from_header(&head, |off| {
        let start = usize::try_from(off % BLOCK as u64).ok()?;
        let size = (start + 40).div_ceil(BLOCK) * BLOCK;
        let block = off / BLOCK as u64;
        if block.checked_add((size / BLOCK) as u64)? > blocks
            || (pal.store_read_ext)(lba.checked_add(block)?, buf.as_mut_ptr(), size) != 0 { return None; }
        buf[start..start + 40].try_into().ok()
    })
}

fn read_store(read: extern "C" fn(*const u8, usize, *mut u8, usize) -> i64, key: &[u8]) -> Option<Vec<u8>> {
    let fetch = |buf: &mut [u8]| read(key.as_ptr(), key.len(), buf.as_mut_ptr(), buf.len());
    let size = usize::try_from(fetch(&mut [])).ok()?;
    let mut bytes = vec![0; size];
    if size != 0 && fetch(&mut bytes) != size as i64 { return None; }
    Some(bytes)
}

/// The keys below a source prefix, as `/src` shows them now: hidden edits are not listed.
fn list_sources(pal: &makepad_os_core::abi::KernelPalTable, prefix: &[u8]) -> Option<Vec<u8>> {
    if shim::source_edits_hidden() && makepad_os_core::store::OVERLAY_SOURCE_PREFIXES.contains(&prefix) { return Some(Vec::new()); }
    read_store(pal.store_list, prefix)
}

/// The store holds someone's source edits: overlay changes or deletions under `/src`. Hidden
/// ones count as well (`shim::hide_source_edits`).
pub fn source_edited(pal: &makepad_os_core::abi::KernelPalTable) -> bool {
    makepad_os_core::store::OVERLAY_SOURCE_PREFIXES.iter()
        .any(|prefix| (pal.store_list)(prefix.as_ptr(), prefix.len(), std::ptr::NonNull::dangling().as_ptr(), 0) > 0)
}

pub fn source_versions(pal: &makepad_os_core::abi::KernelPalTable) -> Option<(u64, u64)> {
    shim::ensure_git_mount();
    (pal.version >= 14).then(|| ((pal.store_source_seq)(), shim::source_overlay_gen()))
}

/// The sources a launch seals beyond the mounted packs: delta pack manifests, loose `/src/` files
/// and overlay edits, with their first names. A pool sealed to the packs alone links only where
/// all of them are absent.
pub fn local_sources(pal: &makepad_os_core::abi::KernelPalTable) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for prefix in ["/git/packs/manifest.bin", "/src/", "/overlay/src/", "/overlay/deleted/"] {
        let Some(keys) = list_sources(pal, prefix.as_bytes()) else {
            let _ = write!(out, " {prefix} unlisted;");
            continue;
        };
        let names: Vec<_> = keys.split(|b| *b == 0).filter(|k| !k.is_empty()).map(String::from_utf8_lossy).collect();
        if names.is_empty() { continue; }
        let more = if names.len() > 3 { ", ..." } else { "" };
        let _ = write!(out, " {} under {prefix} ({}{more});", names.len(), names[..names.len().min(3)].join(", "));
    }
    if shim::overlay_diff_sha256() != overlay_hasher().finalize() { out.push_str(" a non-empty overlay digest;"); }
    if out.is_empty() { " none".into() } else { out }
}

#[derive(Clone, Copy)]
pub struct BootTree {
    pub key: [u8; 32],
    pub versions: (u64, u64),
}

/// Bind the mounted sources and check that each nested pack still matches its Store extent.
fn mounted_packs(pal: &makepad_os_core::abi::KernelPalTable) -> Option<SourcePacks> {
    use makepad_os_core::store::{STORE_EXTENT_ID_GIT_PACK, STORE_EXTENT_ID_GIT_PACK_APPS, STORE_EXTENT_ID_GIT_PACK_COMMERCIAL};
    // A delta pack may advance the mounted head and tree beyond the base extent.
    let base = PackIdentity {
        head: shim::git_head_oid()?,
        root: shim::git_tree_oid()?,
        ..pack_identity(pal, STORE_EXTENT_ID_GIT_PACK)?
    };
    let nested = |repo, id| {
        let Some(mount) = shim::set_domain_fs_cap::base_git(repo) else { return Some(None); };
        let pack = pack_identity(pal, id)?;
        (pack.head == mount.head_commit && pack.root == mount.root_tree).then_some(Some(pack))
    };
    Some(SourcePacks {
        base,
        commercial: nested("commercial", STORE_EXTENT_ID_GIT_PACK_COMMERCIAL)?,
        apps: nested("apps", STORE_EXTENT_ID_GIT_PACK_APPS)?,
    })
}

/// Binds the effective mounted sources to this launch. On stores where /std may come from its
/// independent bundle, verify its actual contents before using the compiler's std digest. The
/// packed /std alias needs no blob reads.
pub fn boot_tree_key(pal: &makepad_os_core::abi::KernelPalTable, manifest: &JitBootManifest,
                     versions: (u64, u64), cfgs: &[String], target: &str,
                     verify_std: impl FnOnce() -> bool) -> Option<BootTree> {
    if source_versions(pal) != Some(versions) { return None; }
    let packs = mounted_packs(pal)?;
    if !shim::git_mount_has_std() && !verify_std() { return None; }
    let key = boot_tree_key_with_store(
        &packs, manifest, relax_compiler::std_source::DIGEST, cfgs, target,
        |prefix| list_sources(pal, prefix), |name| read_store(pal.store_get, name),
    )?;
    (source_versions(pal) == Some(versions)).then_some(BootTree { key, versions })
}

// ---------------------------------------------------------------------------------------------
// The code pool (`/cache/code/`). It keeps the builds of the apps that run here
// (`relax_compiler::cache::pool_runtime`).
// ---------------------------------------------------------------------------------------------

/// The pool app a boot target's manifest id names (`makepad-dso`, `makepad-wm`, `makepad-sandbox`).
pub fn pool_app(app_id: &str) -> Option<PoolApp> {
    app_id.strip_prefix("makepad-").and_then(PoolApp::parse)
}

/// The v2 seal's inputs, as the image producer computes them (`receiver_seal_inputs`), with this
/// compiler's std. `binary` is the SHA-256 of the resident image that runs the code.
pub fn pool_seal_inputs<'a>(manifest: &JitBootManifest, app: PoolApp, target: PoolTarget,
    packs: SourcePacks, cfgs: &'a [&'a str], binary: [u8; 32]) -> PoolSealInputs<'a> {
    receiver_seal_inputs(manifest, app, target, packs, cfgs, relax_compiler::std_source::DIGEST, binary)
}

/// Why a launch could not be sealed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolSealMiss {
    /// This PAL has no source generation, or the sources changed while they were hashed.
    SourceChanged,
    /// The mounted packs could not be measured.
    Packs,
    Seal(SealError),
}

impl From<PoolSealMiss> for PoolBootRefusal {
    fn from(miss: PoolSealMiss) -> Self {
        match miss {
            PoolSealMiss::SourceChanged => PoolBootRefusal::SourceUnsealed,
            PoolSealMiss::Packs => PoolBootRefusal::Seal(SealError::MissingIdentity),
            PoolSealMiss::Seal(e) => PoolBootRefusal::Seal(e),
        }
    }
}

impl std::fmt::Display for PoolSealMiss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PoolSealMiss::SourceChanged => f.write_str("no source generation, or the sources changed while they were sealed"),
            PoolSealMiss::Packs => f.write_str("the mounted source packs could not be measured"),
            PoolSealMiss::Seal(e) => write!(f, "{e}"),
        }
    }
}

/// Seals this launch. `versions` were captured before any source was read, and the seal holds
/// only while they still hold after hashing: an edit during the probe never certifies the old tree.
/// `versions` and the seal's `source_seal` are the fence every publication from this launch
/// carries (`o3_prewarm::publish_checked`). The source seal says what the tree holds beyond the
/// mounted packs.
pub fn pool_seal(pal: &makepad_os_core::abi::KernelPalTable, versions: (u64, u64), manifest: &JitBootManifest, app: PoolApp,
    target: PoolTarget, cfgs: &[&str], binary: [u8; 32]) -> Result<(AppSeal, SourceSeal), PoolSealMiss> {
    if source_versions(pal) != Some(versions) { return Err(PoolSealMiss::SourceChanged); }
    let packs = mounted_packs(pal).ok_or(PoolSealMiss::Packs)?;
    let inputs = pool_seal_inputs(manifest, app, target, packs, cfgs, binary);
    // Refuse an unmeasured or unsupported receiver before reading any source.
    pool_app_seal(&inputs, &pristine_pool_source_seal(&inputs).map_err(PoolSealMiss::Seal)?).map_err(PoolSealMiss::Seal)?;
    let source = pool_source_seal(&inputs, |prefix| list_sources(pal, prefix), |name| read_store(pal.store_get, name))
        .map_err(PoolSealMiss::Seal)?;
    let seal = pool_app_seal(&inputs, &source).map_err(PoolSealMiss::Seal)?;
    if source_versions(pal) != Some(versions) { return Err(PoolSealMiss::SourceChanged); }
    Ok((seal, source))
}
