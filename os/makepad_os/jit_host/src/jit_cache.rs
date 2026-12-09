//! Persistent Relax JIT code cache envelope (`MKPJIT01`) and CoW-safe commit orchestration over
//! MakepadOS `/cache`.
//!
//! Wire format and pure invalidation classifier live in `makepad_os_core::jit_manifest` so they
//! are directly host-testable; this module binds them to `relax_compiler` and `makepad_os_std_shim`.

use makepad_os_std_shim as shim;
use relax_compiler::jit::CodeSnapWriteOutcome;
use std::path::Path;
use std::time::Instant;

pub use makepad_os_core::jit_manifest::{
    auto_cache_budget_bytes, compute_host_abi_sha256, hash_app_id, hash_target_tag,
    probe_manifest_bytes, CacheMissReason, CacheProbeOutcome, HostAbiDescriptor, JitBootManifest,
    JIT_CACHE_BUDGET_DEFAULT, JIT_CACHE_BUDGET_MAX, JIT_CACHE_BUDGET_MIN, JIT_CACHE_COW_HEADROOM,
    JIT_CACHE_DIR, JIT_FLAG_HAS_O3_AHEAD, JIT_FLAG_HAS_STARTUP_IMAGE, JIT_MANIFEST_BYTES,
    JIT_MANIFEST_MAGIC, JIT_MANIFEST_PATH, JIT_MANIFEST_TMP_PATH, JIT_MANIFEST_VERSION,
};

pub const JIT_CODE_SNAP_PATH: &str = "/cache/jit_code_snap.bin";

#[derive(Clone, Copy, Debug)]
pub struct FlushReport {
    pub rcs_bytes_after_prune: u64,
    pub rcs_files_pruned: usize,
    pub store_keys_flushed: usize,
    pub flush_ms: u64,
}

/// Builds the expected `JitBootManifest` for the currently booted `makepad-jit` binary, active
/// `MKPGIT01` tree, `/overlay` diff, and `host_abi`.
pub fn build_expected_manifest(
    app_id: &str,
    host_abi: &HostAbiDescriptor,
    codegen_opts_hash: u64,
) -> JitBootManifest {
    let target_tag = relax_compiler::codegen_id::target_tag();
    let mut m = JitBootManifest {
        magic: JIT_MANIFEST_MAGIC,
        version: JIT_MANIFEST_VERSION,
        flags: 0,
        app_id_hash: hash_app_id(app_id),
        target_tag_hash: hash_target_tag(&target_tag),
        relax_codegen_id: relax_compiler::codegen_id::id().to_le_bytes(),
        relax_front_id: relax_compiler::codegen_id::front_id().to_le_bytes(),
        git_head_oid: shim::git_head_oid().unwrap_or([0u8; 20]),
        git_root_tree_oid: shim::git_tree_oid().unwrap_or([0u8; 20]),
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

/// A sparse pack can expose different paths at the same commit. The index trailer names
/// the materialized pack and its index. Reading it takes at most two store blocks.
fn pack_identity(pal: &makepad_os_core::abi::KernelPalTable, id: u64) -> Option<(makepad_os_core::store::GitPackExtentHeader, [u8; 40])> {
    use makepad_os_core::store::{GitPackExtentHeader, STORE_BLOCK_SIZE as BLOCK};
    let (mut lba, mut blocks, mut bytes) = (0, 0, 0);
    if (pal.store_find_extent)(id, &mut lba, &mut blocks, &mut bytes) != 0 { return None; }
    let mut buf = [0; BLOCK * 2];
    if (pal.store_read_ext)(lba, buf.as_mut_ptr(), BLOCK) != 0 { return None; }
    let head = GitPackExtentHeader::decode(&buf, bytes).ok()?;
    let off = head.idx_offset.checked_add(head.idx_len.checked_sub(40)?)?;
    let start = usize::try_from(off % BLOCK as u64).ok()?;
    let size = (start + 40).div_ceil(BLOCK) * BLOCK;
    let block = off / BLOCK as u64;
    if block.checked_add((size / BLOCK) as u64)? > blocks
        || (pal.store_read_ext)(lba.checked_add(block)?, buf.as_mut_ptr(), size) != 0 { return None; }
    Some((head, buf[start..start + 40].try_into().ok()?))
}

fn hash_field(h: &mut makepad_os_core::ota::Sha256, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

pub fn code_snap_seal_hash(tree_key: &[u8; 32], manifest: &JitBootManifest, target_tag: &str) -> [u8; 32] {
    let mut hash = makepad_os_core::ota::Sha256::new();
    hash.update(b"MKPCOD01");
    hash.update(tree_key);
    hash.update(&manifest.relax_codegen_id);
    hash.update(&manifest.relax_front_id);
    hash.update(&manifest.provided_host_abi_sha256);
    hash.update(&manifest.codegen_opts_hash.to_le_bytes());
    hash.update(&manifest.app_id_hash.to_le_bytes());
    hash_field(&mut hash, target_tag.as_bytes());
    hash.finalize()
}

// Bind direct legacy /src keys too: lookup can find a file here that neither pack holds.
// A failed enumeration/read cannot certify an empty prefix. store_seq fences the snapshot.
fn hash_store_prefix(pal: &makepad_os_core::abi::KernelPalTable, prefix: &[u8], hash: &mut makepad_os_core::ota::Sha256) -> Option<()> {
    let list = |buf: &mut [u8]| (pal.store_list)(prefix.as_ptr(), prefix.len(), buf.as_mut_ptr(), buf.len());
    let size = usize::try_from(list(&mut [])).ok()?;
    hash_field(hash, prefix);
    let mut keys = vec![0; size];
    if size != 0 && list(&mut keys) != size as i64 { return None; }
    let mut names: Vec<_> = keys.split(|b| *b == 0).filter(|k| !k.is_empty()).collect();
    names.sort_unstable();
    hash.update(&(names.len() as u64).to_le_bytes());
    for name in names {
        let get = |buf: &mut [u8]| (pal.store_get)(name.as_ptr(), name.len(), buf.as_mut_ptr(), buf.len());
        let mut bytes = vec![0; usize::try_from(get(&mut [])).ok()?];
        if get(&mut bytes) != bytes.len() as i64 { return None; }
        hash_field(hash, name);
        hash_field(hash, &bytes);
    }
    Some(())
}

pub fn source_versions(pal: &makepad_os_core::abi::KernelPalTable) -> Option<(u64, u64)> {
    shim::ensure_git_mount();
    (pal.version >= 14).then(|| ((pal.store_source_seq)(), shim::source_overlay_gen()))
}

#[derive(Clone, Copy)]
pub struct BootTree {
    pub key: [u8; 32],
    pub versions: (u64, u64),
}

/// Bind the effective mounted sources to the unit, provided and front cache records.
/// On legacy stores where /std may come from its independent bundle, verify its actual
/// contents before using the compiler's std digest. The packed /std alias needs no blob reads.
pub fn boot_tree_key(pal: &makepad_os_core::abi::KernelPalTable, manifest: &JitBootManifest,
                     versions: (u64, u64), cfgs: &[String], target: &str,
                     verify_std: impl FnOnce() -> bool) -> Option<BootTree> {
    use makepad_os_core::ota::Sha256;
    use makepad_os_core::store::{STORE_EXTENT_ID_GIT_PACK, STORE_EXTENT_ID_GIT_PACK_COMMERCIAL};
    if source_versions(pal) != Some(versions) { return None; }
    let head = shim::git_head_oid()?;
    let root = shim::git_tree_oid()?;
    if head != manifest.git_head_oid || root != manifest.git_root_tree_oid { return None; }
    let (_, index) = pack_identity(pal, STORE_EXTENT_ID_GIT_PACK)?;
    let mut packs = Sha256::new();
    packs.update(b"MKPPACK1");
    packs.update(&head);
    packs.update(&root);
    packs.update(&index);
    match (shim::git_commercial_head_oid(), shim::git_commercial_tree_oid()) {
        (Some(head), Some(root)) => {
            let (commercial, index) = pack_identity(pal, STORE_EXTENT_ID_GIT_PACK_COMMERCIAL)?;
            if commercial.head_commit_oid != head || commercial.root_tree_oid != root { return None; }
            packs.update(&[1]);
            packs.update(&head);
            packs.update(&root);
            packs.update(&index);
        }
        (None, None) => packs.update(&[0]),
        _ => return None,
    }
    // Overlay packs in the Git manifest can change the materialized sparse tree as well.
    hash_store_prefix(pal, b"/git/packs/manifest.bin", &mut packs)?;
    hash_store_prefix(pal, b"/src/", &mut packs)?;
    if !shim::git_mount_has_std() && !verify_std() { return None; }
    hash_field(&mut packs, relax_compiler::std_source::DIGEST.as_bytes());
    let pack_key = packs.finalize();
    let mut overlay = Sha256::new();
    overlay.update(&manifest.overlay_diff_sha256); // includes live RAM edits and tombstones
    hash_store_prefix(pal, b"/overlay/src/", &mut overlay)?;
    hash_store_prefix(pal, b"/overlay/deleted/", &mut overlay)?;
    let overlay = overlay.finalize();
    let mut tree = Sha256::new();
    tree.update(b"MKPTREE01");
    tree.update(&head);
    tree.update(&root);
    tree.update(&pack_key);
    tree.update(&overlay);
    tree.update(&manifest.relax_front_id);
    tree.update(&(cfgs.len() as u64).to_le_bytes());
    for cfg in cfgs { hash_field(&mut tree, cfg.as_bytes()); }
    hash_field(&mut tree, target.as_bytes());
    (source_versions(pal) == Some(versions)).then(|| BootTree { key: tree.finalize(), versions })
}

/// O(1) boot-time probe (`< 2 ms`). Reads `/cache/jit_boot_manifest.bin`, validates magic/version/CRC,
/// compares every field, and checks `relax_compiler::cache::startup_image_present`.
pub fn probe_boot_cache(
    app_id: &str,
    manifest_root: &Path,
    host_abi: &HostAbiDescriptor,
    codegen_opts_hash: u64,
) -> CacheProbeOutcome {
    let expected = build_expected_manifest(app_id, host_abi, codegen_opts_hash);
    probe_expected_manifest(manifest_root, &expected)
}

pub fn probe_expected_manifest(manifest_root: &Path, expected: &JitBootManifest) -> CacheProbeOutcome {
    let raw = std::fs::read(JIT_MANIFEST_PATH).ok();
    let cache_root = Path::new(JIT_CACHE_DIR);
    probe_manifest_bytes(raw.as_deref(), expected, || {
        relax_compiler::cache::startup_image_present(cache_root, manifest_root)
    })
}

/// Resolves the root crate index in `up.prog.crates` corresponding to `manifest_root`.
unsafe fn resolve_manifest_root_crate(
    up: *mut relax_compiler::jit::Unit,
    manifest_root: &Path,
) -> u32 {
    let manifest_dir = if manifest_root.file_name().and_then(|n| n.to_str()) == Some("Cargo.toml") {
        manifest_root.parent().unwrap_or(manifest_root)
    } else {
        manifest_root
    };
    let dir_str = manifest_dir.to_string_lossy();
    let dir_trimmed = dir_str.trim_end_matches('/');
    let raw_str = manifest_root.to_string_lossy();

    relax_compiler::owner::call(relax_compiler::owner::Class::Program, || {
        let crates = &(&*up).prog.crates;
        let matches_dir = |rp: &str| {
            rp == raw_str.as_ref()
                || (!dir_trimmed.is_empty()
                    && rp.starts_with(dir_trimmed)
                    && matches!(rp.as_bytes().get(dir_trimmed.len()), None | Some(b'/')))
        };
        if let Some((idx, _)) = crates
            .iter()
            .enumerate()
            .rev()
            .find(|(_, c)| c.is_bin && matches_dir(c.root_path()))
        {
            return idx as u32;
        }
        if let Some((idx, _)) = crates
            .iter()
            .enumerate()
            .rev()
            .find(|(_, c)| matches_dir(c.root_path()))
        {
            return idx as u32;
        }
        if let Some((idx, _)) = crates.iter().enumerate().rev().find(|(_, c)| c.is_bin) {
            return idx as u32;
        }
        crates.len().saturating_sub(1) as u32
    })
}

/// Commits the observed startup image and boot manifest.
///
/// # Safety
/// `up` must be a valid, live `relax_compiler::jit::Unit` pointer with a disk cache attached,
/// called off the Relax owner thread.
pub fn commit_boot_cache(
    up: *mut relax_compiler::jit::Unit,
    manifest_root: &Path,
    manifest: &mut JitBootManifest,
    budget_bytes: u64,
) -> Result<FlushReport, String> {
    commit_boot_cache_forced(up, manifest_root, manifest, budget_bytes, false)
}

pub fn commit_boot_cache_forced(
    up: *mut relax_compiler::jit::Unit,
    manifest_root: &Path,
    manifest: &mut JitBootManifest,
    budget_bytes: u64,
    force_image: bool,
) -> Result<FlushReport, String> {
    commit_boot_cache_with_snap(up, manifest_root, manifest, budget_bytes, force_image, None)
}

/// Records the startup stores and optional sealed snapshot, prunes within their combined
/// budget, and persists both before replacing and persisting the boot manifest.
/// The caller keeps the unit live and calls from outside the Relax owner thread.
pub fn commit_boot_cache_with_snap(
    up: *mut relax_compiler::jit::Unit,
    manifest_root: &Path,
    manifest: &mut JitBootManifest,
    budget_bytes: u64,
    force_image: bool,
    seal_hash: Option<&[u8; 32]>,
) -> Result<FlushReport, String> {
    if up.is_null() {
        return Err(String::from("commit_boot_cache called with null Unit pointer"));
    }
    let t0 = Instant::now();

    // Step 1: record startup image & flush pending Relax store entries into `/cache/relax`.
    // When updating a sealed code-only snapshot, even 1 missed startup function triggers full
    // background hydration on the next boot, so always force an image rewrite when healing.
    let root_crate = unsafe { resolve_manifest_root_crate(up, manifest_root) };
    let force_rewrite = force_image || seal_hash.is_some();
    let flush_stats = unsafe { relax_compiler::jit::record_startup_and_flush_with_mode(up, root_crate, force_image, force_rewrite) }
        .map_err(|e| format!("record_startup_and_flush failed: {e}"))?;
    manifest.startup_slot_count = flush_stats.manifest_slots as u32;
    if flush_stats.manifest_slots > 0 {
        manifest.flags |= JIT_FLAG_HAS_STARTUP_IMAGE;
        if let Some(seal) = seal_hash {
            match write_code_snapshot(up, root_crate, seal) {
                Ok(CodeSnapWriteOutcome::Recorded) => println!("[jit-boot] recorded code snapshot {JIT_CODE_SNAP_PATH} ({} KiB)",
                    std::fs::metadata(JIT_CODE_SNAP_PATH).map_or(0, |m| m.len()) >> 10),
                Ok(CodeSnapWriteOutcome::Skipped(why)) => println!("[jit-boot] code snapshot skipped: {why}"),
                Err(e) => println!("[jit-boot] code snapshot record failed: {e}"),
            }
        }
    }

    // Step 2: CoW-safe budget pruning before committing `.rcs` keys to `makepad-store`.
    let snap_bytes = std::fs::metadata(JIT_CODE_SNAP_PATH).map_or(0, |m| m.len());
    let rcs_budget = budget_bytes.saturating_sub(snap_bytes);
    let prune = relax_compiler::store::prune_to_budget(Path::new(JIT_CACHE_DIR), rcs_budget);
    let footprint = prune.bytes_after.saturating_add(snap_bytes);

    if footprint > budget_bytes {
        println!("[jit-boot] cache footprint ({} MiB) exceeds budget ({} MiB); keeping live boot set",
            footprint >> 20, budget_bytes >> 20);
    }
    let flush_error = |stage, errno| {
        let space = shim::store_free_bytes().map_or_else(|| "store space unavailable".into(),
            |(free, total)| format!("{} MiB free of {} MiB", free >> 20, total >> 20));
        format!("flush_persistent_cache ({stage}) failed with errno {errno}: {space}, cache footprint {} MiB", footprint >> 20)
    };

    // Step 3: persist the stores and the atomically replaced snapshot before the manifest.
    let flushed_rcs = shim::flush_persistent_cache()
        .map_err(|e| flush_error(".rcs", e))?;

    // Step 4: finalize CRC-32 and atomically write `.tmp` + rename to `JIT_MANIFEST_PATH`.
    let encoded = manifest.finalize_crc();
    if let Some(parent) = Path::new(JIT_MANIFEST_PATH).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(JIT_MANIFEST_TMP_PATH, encoded)
        .map_err(|e| format!("write {JIT_MANIFEST_TMP_PATH} failed: {e}"))?;
    std::fs::rename(JIT_MANIFEST_TMP_PATH, JIT_MANIFEST_PATH)
        .map_err(|e| format!("rename {JIT_MANIFEST_TMP_PATH} -> {JIT_MANIFEST_PATH} failed: {e}"))?;

    // Step 5: final flush ensuring the manifest key is durably persisted.
    let flushed_manifest = shim::flush_persistent_cache()
        .map_err(|e| flush_error("manifest", e))?;

    Ok(FlushReport {
        rcs_bytes_after_prune: prune.bytes_after,
        rcs_files_pruned: prune.files_removed,
        store_keys_flushed: flushed_rcs + flushed_manifest,
        flush_ms: t0.elapsed().as_millis() as u64,
    })
}

fn prune_code_snap_temps() {
    let path = Path::new(JIT_CODE_SNAP_PATH);
    let Some(dir) = path.parent() else { return };
    let Ok(files) = std::fs::read_dir(dir) else { return };
    for file in files.flatten() {
        let name = file.file_name();
        let stale = name.to_str().and_then(|n| n.strip_prefix(".tmp-"))
            .and_then(|n| n.split_once("-jit_code_snap.bin"))
            .is_some_and(|(pid, suffix)| pid.parse::<u32>().is_ok()
                && (suffix.is_empty() || suffix.strip_prefix('-').is_some_and(|v| v.parse::<u64>().is_ok())));
        if stale { let _ = std::fs::remove_file(file.path()); }
    }
}

fn write_code_snapshot(up: *mut relax_compiler::jit::Unit, root: u32, seal: &[u8; 32]) -> Result<CodeSnapWriteOutcome, String> {
    // Serialize the two background writers that share this path, including
    // pruning, so a writer can never unlink the other's in-flight rename.
    static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _writer = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    prune_code_snap_temps();
    unsafe { relax_compiler::jit::record_code_snapshot(up, root, seal, Path::new(JIT_CODE_SNAP_PATH)) }
}

/// Replaces a missing or damaged snapshot of an already committed warm startup image.
pub fn record_code_snapshot_only(
    up: *mut relax_compiler::jit::Unit, manifest_root: &Path, seal: &[u8; 32],
) -> Result<CodeSnapWriteOutcome, String> {
    if up.is_null() { return Err("record_code_snapshot_only called with null Unit pointer".into()); }
    let root_crate = unsafe { resolve_manifest_root_crate(up, manifest_root) };
    let written = write_code_snapshot(up, root_crate, seal)?;
    if written == CodeSnapWriteOutcome::Recorded {
        shim::flush_persistent_cache().map_err(|e| format!("flush_persistent_cache (code snapshot) failed with errno {e}"))?;
    }
    Ok(written)
}

/// Convenience wrapper that auto-sizes `budget_bytes` from `shim::store_free_bytes()` and calls
/// [`commit_boot_cache`].
pub fn flush_and_prune_jit_cache(
    up: *mut relax_compiler::jit::Unit,
    manifest_root: &Path,
    manifest: &mut JitBootManifest,
) -> Result<FlushReport, String> {
    let budget_bytes = auto_cache_budget_bytes(shim::store_free_bytes());
    commit_boot_cache(up, manifest_root, manifest, budget_bytes)
}
