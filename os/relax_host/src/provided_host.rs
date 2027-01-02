//! The crates makepad-relax provides to JIT code natively (Relax's provided crates, provided.rs):
//! linked into this image with their `#[relax_api]` tables (the `relax_api` link section, KEPT by
//! linker/jit_*.ld), registered once before any program loads, and bound only while the device's
//! `/src` copy of each is the one this image was built from (build.rs: `RELAX_SRC_*`).
//!
//! Mirrors tools/run/src/lib.rs `provided()` for the crates a MakepadOS app reaches.

use makepad_os_core::abi::KernelPalTable;
use makepad_os_core::jit_manifest::{check_receiver_pal, HostAbiDescriptor, PoolBootRefusal, SHIM_HOST_C_ABI_EXPORTS};
use makepad_os_core::jit_identity::MkpProvidedCrateMeta;
use std::collections::HashMap;
use std::sync::Once;

// The provided crates: nothing here calls into most of them, but they must be in the link for
// their `#[relax_api]` entries (an unnamed dependency is not linked at all, and the release build
// leaves out the #[used] entries of a linked crate no live code reaches: `link_tables`).
extern crate makepad_cpu_budget;
extern crate makepad_hal;
extern crate makepad_live_id;
extern crate makepad_script;
extern crate makepad_script_census;
extern crate makepad_script_compute;
extern crate makepad_script_std;
extern crate makepad_shader;

// One ordered list for registration and the target ELF. Each crate names one of its own
// non-generic, non-inline fns: registration reaches them all, which keeps every crate's
// `#[relax_api]` entries in the image.
macro_rules! provided_crates {
    ($($name:literal => $package:literal, $anchor:path),+ $(,)?) => {
        const CRATES: [&str; 8] = [$($name),+];
        fn link_tables() {
            std::hint::black_box([$($anchor as *const ()),+]);
        }
        pub static PROVIDED: [MkpProvidedCrateMeta; CRATES.len()] = [
            $(MkpProvidedCrateMeta {
                name: $name,
                source_hash: match u64::from_str_radix(env!(concat!("RELAX_SRC_", $name)), 16) {
                    Ok(hash) => hash,
                    Err(_) => panic!("invalid provided source hash"),
                },
                manifest: include_bytes!(concat!(env!("OUT_DIR"), "/", $package, ".src.bin")),
            }),+
        ];
    };
}

provided_crates! {
    "makepad_live_id" => "makepad-live-id", makepad_live_id::LiveId::lut_name_len,
    "makepad_script" => "makepad-script", makepad_script::end_run,
    "makepad_script_std" => "makepad-script-std", makepad_script_std::pump,
    "makepad_script_census" => "makepad-script-census", makepad_script_census::end_run,
    "makepad_script_compute" => "makepad-script-compute", makepad_script_compute::end_run,
    "makepad_shader" => "makepad-shader", makepad_shader::return_facts,
    "makepad_cpu_budget" => "makepad-cpu-budget", makepad_cpu_budget::cores,
    "makepad_hal" => "makepad-hal", makepad_hal::end_run,
}

#[path = "../../../tools/run/src/script_answers.rs"]
#[allow(dead_code)]
mod script_answers;

static MACROS: Once = Once::new();

/// Registers Makepad's native proc-macro set (the script and widget derives) and the proc-macro
/// crates this image vouches for as pure token transforms, once, as tools/run/src/lib.rs `HOST`
/// does. Without the set every app that derives `Script` or `Widget` first compiles a JIT
/// proc-macro world. The set's stamp is part of the codegen identity (`JIT_IDENTITY.macro_sets`
/// in main.rs carries the same one), so this runs before the identity's first read.
pub fn register_native_macros() {
    MACROS.call_once(|| {
        let _kept = relax_compiler::zone_alloc::kept();
        relax_native_macros::register(&makepad_run_native_macros::SET);
        relax_compiler::macro_reg::set_pure_crates(&["makepad_shader_derive", "makepad_solidsync_serde", "makepad_solidsync_thiserror"]);
    });
}

static REGISTERED: Once = Once::new();

/// Optional loader notification, like relax_frame_done. It is looked up
/// dynamically and adds no required import to a sealed program.
#[cfg(not(test))]
pub fn register_early_prelink(ready: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::{Arc, OnceLock, atomic::{AtomicBool, Ordering}};
    static READY: OnceLock<Arc<AtomicBool>> = OnceLock::new();
    extern "C" fn ready_now() -> u32 {
        u32::from(READY.get().is_none_or(|flag| flag.load(Ordering::Acquire)))
    }
    if READY.set(ready).is_err()
        || !makepad_os_std_shim::register_host_symbol("relax_early_prelink_ready", ready_now as *const () as usize) {
        println!("[jit-boot] early prelink notification unavailable");
    }
}

/// Registers the answers to Makepad's own build scripts, once. A build of this image from source
/// needs these alone.
pub fn register_script_answers() {
    static ANSWERS: Once = Once::new();
    ANSWERS.call_once(|| {
        let _kept = relax_compiler::zone_alloc::kept();
        for &a in script_answers::ALL {
            relax_compiler::unitgraph::register_script_answer(a);
        }
    });
}

/// Registers the provided crates' `#[relax_api]` tables with Relax and the build script answers,
/// once, before any program loads.
///
/// Panics when the image's `relax_api` table holds no entry of a provided crate: the build dropped
/// that crate's table (a GC regression of linker/jit_*.ld or build.rs, or a crate `link_tables`
/// no longer reaches), and the crate would silently compile from source instead.
pub fn register_provided_host_crates() {
    register_native_macros();
    register_script_answers();
    REGISTERED.call_once(|| {
        link_tables();
        let entries = relax_api::entries();
        let _kept = relax_compiler::zone_alloc::kept();
        let mut options = HashMap::new();
        let mut buckets = CRATES.map(|_| Vec::new());
        for e in entries {
            if e.kind == relax_api::OPTION {
                let layout: [u64; 6] = e.enum_layout.try_into().expect("an Option layout has six words");
                options.insert(relax_compiler::provided::norm(&e.format_key()), layout);
            }
            if let Some(i) = e.module.split("::").next().and_then(|k| CRATES.iter().position(|&c| c == k)) {
                buckets[i].push(e);
            }
        }
        for (name, rows) in CRATES.iter().zip(&buckets) {
            assert!(!rows.is_empty(), "makepad-jit's relax_api table holds no entry of {name}: the build dropped its table");
        }
        relax_compiler::provided::register_option_layouts(options);
        for (meta, entries) in PROVIDED.iter().zip(buckets) {
            relax_compiler::provided::register_entries(meta.name, meta.source_hash, meta.manifest, entries, relax_api::last_panic);
        }
        relax_api::set_app_call(relax_compiler::jit::app_call);
        println!("[provided-host] {} relax_api entries, {} provided crates registered", entries.len(), CRATES.len());
    });
}

/// The host ABI the boot cache keys on: the PAL version, the provided crates' bindings (what JIT
/// code sees of them) and the host's C-ABI exports with their signatures. No addresses: a native
/// body edit keeps the cache warm. Its digest is the v1 manifest's `provided_host_abi_sha256` and,
/// through that manifest, the v2 seal's `host_provided_abi` (`jit_cache::pool_seal_inputs`).
pub fn build_host_abi_descriptor(pal: &KernelPalTable, host_c_abi_exports: &[(&'static str, &'static str)]) -> HostAbiDescriptor {
    HostAbiDescriptor {
        pal_version: pal.version,
        provided_bindings: relax_compiler::provided::binding_identities(),
        host_c_abi_exports: [SHIM_HOST_C_ABI_EXPORTS, host_c_abi_exports].concat(),
    }
}

/// Whether this resident may run sealed PoolV2 code on the running kernel: the kernel's PAL, the
/// PAL this host was built for and the compiler's sealed PAL agree, at v22 or later. A seal binds
/// the PAL only through `host_provided_abi` (above), so this refuses before any seal is built.
pub fn check_pool_receiver(pal: &KernelPalTable) -> Result<(), PoolBootRefusal> {
    check_receiver_pal(pal.version, makepad_os_core::abi::KERNEL_PAL_VERSION, relax_compiler::cache_epoch::MAKEPADOS_PAL_VERSION)
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Status { Matched, Absent, Changed, Invalid }

struct Entry {
    name: String,
    status: Status,
    detail: String,
}

/// The source check's diagnostics and HAL ownership rule.
fn report(entries: &[Entry]) -> Result<(), String> {
    use Status::*;
    for Entry { name, status, detail } in entries {
        match status {
            Matched | Absent => {}
            Changed if name == "makepad_hal" => return Err(format!("makepad_hal in /overlay/src differs from makepad-jit; rebuild makepad-jit ({detail})")),
            Invalid if name == "makepad_hal" => return Err(format!("makepad_hal source check failed: {detail}")),
            Changed => println!("[provided-host] WARNING: {name} in /src differs from makepad-jit's ({detail}); it is compiled from /src"),
            Invalid => println!("[provided-host] WARNING: {name} source check failed ({detail}); it is compiled from /src"),
        }
    }
    Ok(())
}

/// Checks the provided crates' sources against this binary's. `in_tree` checks each crate
/// through the mounted `/src` and `/std` trees.
pub fn check_provided_sources_for_makepados(pkgs: &[relax_compiler::srchash::SrcPkg], in_tree: bool) -> Result<(), String> {
    use Status::*;
    use relax_compiler::provided::{self, SourceCheckError};
    let verdicts = if in_tree {
        provided::check_sources_each_in_tree_per_crate(pkgs, &CRATES, &["/src".into(), "/std".into()])
    } else {
        provided::check_sources_each(pkgs, &CRATES).into_iter().map(|(name, verdict)| (name, verdict, false)).collect()
    };
    let entries: Vec<_> = verdicts.into_iter().map(|(name, verdict, _)| {
        let (status, detail) = match verdict {
            Ok(()) if pkgs.iter().any(|p| p.name.replace('-', "_") == name) => (Matched, String::new()),
            Ok(()) => (Absent, String::new()),
            Err(SourceCheckError::Invalid(why)) => (Invalid, why),
            Err(SourceCheckError::Changed(change)) => (Changed, format!("{change:?}")),
        };
        Entry { name, status, detail }
    }).collect();
    report(&entries)
}

/// Run as a Linux test harness linked with the resident image's provided rlibs. The target
/// image itself is freestanding, so only its ELF bytes enter this process.
#[cfg(test)]
#[test]
fn target_elf_bindings() {
    use makepad_os_core::jit_identity::extract_jit_identity;
    use relax_compiler::{codegen_id, provided::{self, TargetProvidedSpec}};

    // Each registry is process-wide. The child installs the runtime table, the parent
    // installs the ELF table. Compare every binding and allocator choice in sorted order.
    fn report() -> String {
        let bindings = provided::binding_identities();
        assert_eq!(bindings.len(), CRATES.len());
        let routes = CRATES.map(|name| provided::crates_run_in_program(&[name]).unwrap());
        format!("bindings={bindings:?} run={routes:?}")
    }

    if std::env::var_os("MKP_COMPARE_RUNTIME").is_some() {
        register_provided_host_crates();
        println!("{}", report());
        return;
    }
    let file = std::env::var_os("MKP_JIT_ELF").or_else(|| option_env!("CARGO_BIN_EXE_makepad-relax").map(Into::into))
        .expect("path to the target makepad-relax");
    // The ELF's macro sets are the ones the resident registers before its identity is read.
    register_native_macros();
    let id = extract_jit_identity(&std::fs::read(file).unwrap()).unwrap();
    assert_eq!(id.crates.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), CRATES);
    assert!(!id.entries.is_empty());
    assert!(!id.option_layouts.is_empty());
    // Binding hashes use normalized keys. Check the original spelling too, including
    // duplicate Option rows, without relying on either linker's section order.
    let mut native: Vec<_> = relax_api::entries().iter().filter(|e| e.kind != 0)
        .map(|e| (e.module, e.kind, e.run, e.format_key(), e.signature())).collect();
    let mut extracted: Vec<_> = id.entries.iter()
        .map(|e| (e.module.as_str(), e.kind, e.run, std::borrow::Cow::Borrowed(e.key.as_str()), e.sig.as_str())).collect();
    native.sort_unstable();
    extracted.sort_unstable();
    assert_eq!(native.len(), extracted.len());
    for (a, b) in native.into_iter().zip(extracted) { assert_eq!(a, b); }
    assert!(id.defined_global_symbols.contains("memcpy"));
    assert_eq!(id.pal_version, makepad_os_core::abi::KERNEL_PAL_VERSION);
    assert_eq!(id.relax_front_id, codegen_id::front_id().to_le_bytes());
    assert_eq!(id.pod_layout_hash, codegen_id::POD_LAYOUT_HASH_FULL.to_le_bytes());
    assert_eq!(id.std_digest, relax_compiler::std_source::DIGEST);
    let arch = if id.arch_id == makepad_os_core::jit_identity::ARCH_AARCH64 { "aarch64" } else { "x86_64" };
    assert_eq!(id.correctness_id, relax_compiler::cache_epoch::correctness_id_for_arch(arch));
    // The table names the host sets the resident registers. A set's stamp is its own build's
    // (target and flags), so only this harness's own target can compare the key below.
    let registered: Vec<_> = relax_native_macros::sets().iter()
        .filter(|s| !std::ptr::eq(**s, &relax_native_macros::BASE)).map(|s| s.name).collect();
    assert_eq!(id.macro_sets.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), registered);
    if arch == std::env::consts::ARCH {
        let sets: Vec<_> = id.macro_sets.iter().map(|(name, stamp)| (name.as_str(), *stamp)).collect();
        assert_eq!(codegen_id::id_for_target(id.correctness_id, id.cfg_relax, &codegen_id::target_tag(), &id.std_digest, &sets), codegen_id::id());
    }
    println!("{arch}: {} entries, {} crates, {} Options, {} symbols, macros {:?}", id.entries.len(), id.crates.len(),
        id.option_layouts.len(), id.defined_global_symbols.len(), id.macro_sets);

    let mut specs: Vec<_> = id.crates.into_iter().map(|c| TargetProvidedSpec {
        name: c.name, source: c.source, manifest: c.manifest, ..Default::default()
    }).collect();
    for e in id.entries {
        let Some(c) = specs.iter_mut().find(|c| e.module.split("::").next() == Some(&c.name)) else { continue };
        match e.kind {
            relax_api::OP if e.has_shim => c.shims.push((e.key, e.sig, e.slots, e.run)),
            relax_api::HANDLE => c.handles.push((e.key, e.size, e.align, e.has_drop, e.offsets, e.enum_layout)),
            relax_api::PLAIN => c.plains.push((e.key, e.size, e.align, e.offsets, e.enum_layout)),
            relax_api::PER_SIDE => c.per_side.push(e.key),
            relax_api::SHARED => c.shared.push((e.key, e.size, e.align)),
            relax_api::LOADER => c.loader.push((e.key, e.sig)),
            _ => {}
        }
    }
    provided::set_target_vec_layout(id.vec_words, id.vec_none_word);
    provided::register_target_metadata(&specs, id.option_layouts.into_iter().map(|(k, v)| (provided::norm(&k), v)).collect());
    let runtime = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["target_elf_bindings", "--nocapture"]).env("MKP_COMPARE_RUNTIME", "1").output().unwrap();
    assert!(runtime.status.success(), "{}", String::from_utf8_lossy(&runtime.stderr));
    let out = String::from_utf8(runtime.stdout).unwrap();
    let expected = out.lines().find(|s| s.starts_with("bindings=")).expect("registered host bindings");
    assert_eq!(report(), expected);
    println!("{expected}");
}

// A host test links the resident compiler without the kernel PAL. Fail immediately
// if inspecting metadata or registering native bindings ever uses a PAL service.
#[cfg(test)]
mod no_pal {
    #[no_mangle]
    extern "C" fn __mkp_store_release(_: u64) -> i32 { std::process::abort() }
    #[no_mangle]
    extern "C" fn __mkp_wx_reserve_unit(_: u64, _: usize, _: usize) -> u64 { std::process::abort() }
    #[no_mangle]
    extern "C" fn __mkp_wx_retire_unit(_: u64, _: usize, _: usize) { std::process::abort() }
    #[no_mangle]
    extern "C" fn __mkp_wx_protect_rx(_: u64, _: usize, _: u8) -> i32 { std::process::abort() }
    #[no_mangle]
    extern "C" fn __mkp_code_alias(_: u64) -> u64 { std::process::abort() }
    #[no_mangle]
    extern "C" fn __mkp_code_publish_sync(_: u64, _: usize) -> i32 { std::process::abort() }
    #[no_mangle]
    extern "C" fn __mkp_code_publish_caps() -> u32 { std::process::abort() }
    #[cfg(target_arch = "aarch64")]
    #[no_mangle]
    extern "C" fn __mkp_icache_sync(_: u64, _: usize) { std::process::abort() }
}
