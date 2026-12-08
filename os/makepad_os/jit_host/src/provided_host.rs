//! The crates makepad-jit provides to JIT code natively (Relax's provided crates, provided.rs):
//! linked into this image with their `#[relax_api]` tables (the `relax_api` link section, KEPT by
//! linker/jit_*.ld), registered once before any program loads, and bound only while the device's
//! `/src` copy of each is the one this image was built from (build.rs: `RELAX_SRC_*`).
//!
//! Mirrors tools/run/src/lib.rs `provided()` for the crates a MakepadOS app reaches.

use makepad_os_core::abi::KernelPalTable;
use makepad_os_core::jit_manifest::HostAbiDescriptor;
use std::collections::{HashMap, HashSet};
use std::sync::Once;

// The provided crates: nothing here calls into most of them, but they must be in the link for
// their `#[relax_api]` entries (rustc keeps a linked crate's #[used] statics; an unnamed
// dependency is not linked at all).
extern crate makepad_cpu_budget;
extern crate makepad_hal;
extern crate makepad_live_id;
extern crate makepad_script;
extern crate makepad_script_census;
extern crate makepad_script_compute;
extern crate makepad_script_std;
extern crate makepad_shader;

/// Relax's crate names (`makepad_script`), as `provided::register` takes them.
const CRATES: [&str; 8] = [
    "makepad_live_id",
    "makepad_script",
    "makepad_script_std",
    "makepad_script_census",
    "makepad_script_compute",
    "makepad_shader",
    "makepad_cpu_budget",
    "makepad_hal",
];

/// Per-file identity data build.rs wrote for each provided crate, parsed only on a mismatch.
fn source_manifest(name: &str) -> &'static [u8] {
    match name {
        "makepad_live_id" => include_bytes!(concat!(env!("OUT_DIR"), "/makepad-live-id.src.bin")),
        "makepad_script" => include_bytes!(concat!(env!("OUT_DIR"), "/makepad-script.src.bin")),
        "makepad_script_std" => include_bytes!(concat!(env!("OUT_DIR"), "/makepad-script-std.src.bin")),
        "makepad_script_census" => include_bytes!(concat!(env!("OUT_DIR"), "/makepad-script-census.src.bin")),
        "makepad_script_compute" => include_bytes!(concat!(env!("OUT_DIR"), "/makepad-script-compute.src.bin")),
        "makepad_shader" => include_bytes!(concat!(env!("OUT_DIR"), "/makepad-shader.src.bin")),
        "makepad_cpu_budget" => include_bytes!(concat!(env!("OUT_DIR"), "/makepad-cpu-budget.src.bin")),
        "makepad_hal" => include_bytes!(concat!(env!("OUT_DIR"), "/makepad-hal.src.bin")),
        _ => panic!("unregistered provided crate {name}"),
    }
}

/// The source identity build.rs computed for a provided crate (srchash.rs).
fn src(name: &str) -> u64 {
    let v = match name {
        "makepad_live_id" => env!("RELAX_SRC_makepad_live_id"),
        "makepad_script" => env!("RELAX_SRC_makepad_script"),
        "makepad_script_std" => env!("RELAX_SRC_makepad_script_std"),
        "makepad_script_census" => env!("RELAX_SRC_makepad_script_census"),
        "makepad_script_compute" => env!("RELAX_SRC_makepad_script_compute"),
        "makepad_shader" => env!("RELAX_SRC_makepad_shader"),
        "makepad_cpu_budget" => env!("RELAX_SRC_makepad_cpu_budget"),
        "makepad_hal" => env!("RELAX_SRC_makepad_hal"),
        _ => panic!("unknown provided crate: {name}"),
    };
    u64::from_str_radix(v, 16).expect("RELAX_SRC_* is hex")
}

#[path = "../../../../platform/build_gen.rs"]
#[allow(dead_code)]
mod platform_gen;

use relax_compiler::unitgraph::{ScriptAnswer, ScriptEnv};

/// makepad-platform's build script, answered in-process from the code it shares (MakepadOS has
/// no fork/exec to run it): as tools/run/src/script_answers.rs. A package whose build.rs or
/// build_gen.rs read otherwise runs its own script.
static PLATFORM_SCRIPT_ANSWER: ScriptAnswer = ScriptAnswer {
    package: "makepad-platform",
    sources: &[
        ("build.rs", include_str!("../../../../platform/build.rs")),
        ("build_gen.rs", include_str!("../../../../platform/build_gen.rs")),
    ],
    answer: platform_script,
};

/// What makepad-platform's build.rs gives the build: its cfgs and its two OUT_DIR files
/// (app_meta_gen.rs, app_icon_gen.rs), unchanged files left as they are.
fn platform_script(e: &ScriptEnv) -> Result<Vec<String>, String> {
    let var = |name: &str| e.env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    let lines = platform_gen::cfgs(var("MAKEPAD_BUILD"), var("CARGO_CFG_TARGET_OS").unwrap_or(""), e.target)
        .into_iter()
        .map(|c| format!("cargo:rustc-cfg={c}"))
        .collect();
    for (f, text) in [("app_meta_gen.rs", platform_gen::app_meta_gen(e.out_dir)), ("app_icon_gen.rs", platform_gen::app_icon_gen(e.out_dir).source)] {
        let path = e.out_dir.join(f);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            std::fs::write(&path, text).map_err(|err| format!("{}: {err}", path.display()))?;
        }
    }
    Ok(lines)
}

static REGISTERED: Once = Once::new();

/// Registers the provided crates' `#[relax_api]` tables with Relax, makepad-platform's build
/// script answer and the compute crate's kernel store, once, before any program loads.
///
/// Panics when the image's `relax_api` table holds no more than one entry: the linker dropped it
/// (a GC regression of linker/jit_*.ld or build.rs), and every provided crate would silently
/// compile from source instead.
pub fn register_provided_host_crates() {
    REGISTERED.call_once(|| {
        let entries = relax_api::entries();
        assert!(
            entries.len() > 1,
            "makepad-jit's relax_api table holds {} entries: the linker dropped the provided crates' tables",
            entries.len()
        );
        // the registry, its keys and the lazily built `type_name` strings live for the process
        let _kept = relax_compiler::zone_alloc::kept();
        let mut options = HashMap::new();
        // per crate: shims, types, layouts, per-side and shared statics, its entries
        let mut buckets: Vec<_> = CRATES.iter().map(|_| (HashMap::new(), HashMap::new(), HashMap::new(), HashSet::new(), HashMap::new(), Vec::new())).collect();
        for e in entries {
            if e.kind == relax_api::OPTION {
                let layout: [u64; 6] = e.enum_layout.try_into().expect("an Option layout has six words");
                options.insert(relax_compiler::provided::norm((e.key)()), layout);
            }
            let Some(b) = e.module.split("::").next().and_then(|k| CRATES.iter().position(|&c| c == k)) else { continue };
            let b = &mut buckets[b];
            b.5.push(e);
            if e.kind == 0 || e.kind > relax_api::OPTION {
                continue;
            }
            match e.kind {
                relax_api::OP => {
                    if let Some(f) = e.shim {
                        b.0.insert(relax_compiler::provided::norm((e.key)()), relax_compiler::provided::Shim { sig: (e.sig)(), slots: e.slots, f });
                    }
                }
                relax_api::HANDLE => {
                    b.1.insert(relax_compiler::provided::norm((e.key)()), (e.size, e.align, e.drop, e.offsets, e.enum_layout));
                }
                relax_api::PLAIN => {
                    b.2.insert(relax_compiler::provided::norm((e.key)()), (e.size, e.align, e.offsets, e.enum_layout));
                }
                relax_api::PER_SIDE => {
                    b.3.insert(relax_compiler::provided::norm((e.key)()));
                }
                relax_api::SHARED => {
                    b.4.insert(relax_compiler::provided::norm((e.key)()), ((e.addr.expect("a shared static's address"))(), e.size, e.align));
                }
                _ => {}
            }
        }
        relax_compiler::provided::register_option_layouts(options);
        for (krate, b) in CRATES.into_iter().zip(buckets) {
            relax_compiler::provided::register(krate, b.0, b.1, b.2, b.3, b.4, relax_api::last_panic, src(krate), source_manifest(krate), b.5);
        }
        relax_api::set_app_call(relax_compiler::jit::app_call);
        relax_compiler::unitgraph::register_script_answer(&PLATFORM_SCRIPT_ANSWER);
        // the compute crate's compiled kernels go to the Relax disk store
        relax_compiler::kernel_store::set_kernel_compiler(src("makepad_script_compute"));
        makepad_script_compute::kcache::install(makepad_script_compute::kcache::Hook {
            get: relax_compiler::kernel_store::get,
            put: relax_compiler::kernel_store::put,
        });
        println!("[provided-host] {} relax_api entries, {} provided crates registered", entries.len(), CRATES.len());
    });
}

/// The host ABI the boot cache keys on: the PAL version, the provided crates' bindings (what JIT
/// code sees of them) and the host's C-ABI exports with their signatures. No addresses: a native
/// body edit keeps the cache warm.
pub fn build_host_abi_descriptor(pal: &KernelPalTable, host_c_abi_exports: &[(&'static str, &'static str)]) -> HostAbiDescriptor {
    HostAbiDescriptor {
        pal_version: pal.version,
        provided_bindings: relax_compiler::provided::binding_identities(),
        host_c_abi_exports: host_c_abi_exports.to_vec(),
    }
}

/// Checks each provided crate's `/src` copy against the one this image was built from, one crate
/// at a time (so one edited crate does not keep the others from binding). An edited crate
/// (an `/overlay/src` change) is compiled from `/src` by Relax instead of bound, with a warning;
/// except makepad_hal, which owns `Hal::global()` and must stay the image's: that is an error.
pub fn check_provided_sources_for_makepados(pkgs: &[relax_compiler::srchash::SrcPkg]) -> Result<(), String> {
    for name in CRATES {
        match relax_compiler::provided::check_sources(pkgs, Some(name)) {
            Ok(()) => {}
            Err(relax_compiler::provided::SourceCheckError::Changed(change)) if name == "makepad_hal" => {
                return Err(format!("makepad_hal in /overlay/src differs from makepad-jit; rebuild makepad-jit ({change:?})"));
            }
            Err(relax_compiler::provided::SourceCheckError::Changed(change)) => {
                println!("[provided-host] WARNING: {name} in /src differs from makepad-jit's ({change:?}); it is compiled from /src");
            }
            Err(relax_compiler::provided::SourceCheckError::Invalid(why)) if name == "makepad_hal" => {
                return Err(format!("makepad_hal source check failed: {why}"));
            }
            Err(relax_compiler::provided::SourceCheckError::Invalid(why)) => {
                println!("[provided-host] WARNING: {name} source check failed ({why}); it is compiled from /src");
            }
        }
    }
    Ok(())
}
