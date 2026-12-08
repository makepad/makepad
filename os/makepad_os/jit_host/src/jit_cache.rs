//! Persistent Relax JIT code cache envelope (`MKPJIT01`) and CoW-safe commit orchestration over
//! MakepadOS `/cache`.
//!
//! Wire format and pure invalidation classifier live in `makepad_os_core::jit_manifest` so they
//! are directly host-testable; this module binds them to `relax_compiler` and `makepad_os_std_shim`.

use makepad_os_std_shim as shim;
use std::path::Path;
use std::time::Instant;

pub use makepad_os_core::jit_manifest::{
    auto_cache_budget_bytes, compute_host_abi_sha256, hash_app_id, hash_target_tag,
    probe_manifest_bytes, CacheMissReason, CacheProbeOutcome, HostAbiDescriptor, JitBootManifest,
    JIT_CACHE_BUDGET_DEFAULT, JIT_CACHE_BUDGET_MAX, JIT_CACHE_BUDGET_MIN, JIT_CACHE_COW_HEADROOM,
    JIT_CACHE_DIR, JIT_FLAG_HAS_O3_AHEAD, JIT_FLAG_HAS_STARTUP_IMAGE, JIT_MANIFEST_BYTES,
    JIT_MANIFEST_MAGIC, JIT_MANIFEST_PATH, JIT_MANIFEST_TMP_PATH, JIT_MANIFEST_VERSION,
};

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

/// O(1) boot-time probe (`< 2 ms`). Reads `/cache/jit_boot_manifest.bin`, validates magic/version/CRC,
/// compares every field, and checks `relax_compiler::cache::startup_image_present`.
pub fn probe_boot_cache(
    app_id: &str,
    manifest_root: &Path,
    host_abi: &HostAbiDescriptor,
    codegen_opts_hash: u64,
) -> CacheProbeOutcome {
    let expected = build_expected_manifest(app_id, host_abi, codegen_opts_hash);
    let raw = std::fs::read(JIT_MANIFEST_PATH).ok();
    let cache_root = Path::new(JIT_CACHE_DIR);
    probe_manifest_bytes(raw.as_deref(), &expected, || {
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

/// Atomic write via `/cache/jit_boot_manifest.bin.tmp` -> `fs::rename` -> `flush_persistent_cache()`.
///
/// Strictly enforces the 5-step crash-safe commit ordering:
/// 1. `jit::record_startup_and_flush(up, root_crate)`
/// 2. `store::prune_to_budget(JIT_CACHE_DIR, budget_bytes)`
/// 3. `shim::flush_persistent_cache()` (persists all `.rcs` stores first)
/// 4. Write `/cache/jit_boot_manifest.bin.tmp` + `fs::rename` to `/cache/jit_boot_manifest.bin`
/// 5. `shim::flush_persistent_cache()`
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
    if up.is_null() {
        return Err(String::from("commit_boot_cache called with null Unit pointer"));
    }
    let t0 = Instant::now();

    // Step 1: record startup image & flush pending Relax store entries into `/cache/relax`.
    let root_crate = unsafe { resolve_manifest_root_crate(up, manifest_root) };
    let flush_stats = unsafe { relax_compiler::jit::record_startup_and_flush(up, root_crate) }
        .map_err(|e| format!("record_startup_and_flush failed: {e}"))?;
    manifest.startup_slot_count = flush_stats.manifest_slots as u32;
    if flush_stats.manifest_slots > 0 {
        manifest.flags |= JIT_FLAG_HAS_STARTUP_IMAGE;
    }

    // Step 2: CoW-safe budget pruning before committing `.rcs` keys to `makepad-store`.
    let prune = relax_compiler::store::prune_to_budget(Path::new(JIT_CACHE_DIR), budget_bytes);

    if prune.bytes_after > budget_bytes {
        println!("[jit-boot] cache footprint ({} MiB) exceeds budget ({} MiB); keeping live boot set",
            prune.bytes_after >> 20, budget_bytes >> 20);
    }
    let flush_error = |stage, errno| {
        let space = shim::store_free_bytes().map_or_else(|| "store space unavailable".into(),
            |(free, total)| format!("{} MiB free of {} MiB", free >> 20, total >> 20));
        format!("flush_persistent_cache ({stage}) failed with errno {errno}: {space}, cache footprint {} MiB", prune.bytes_after >> 20)
    };

    // Step 3: flush all dirty `.rcs` store files to `makepad-store` BEFORE committing the manifest.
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
