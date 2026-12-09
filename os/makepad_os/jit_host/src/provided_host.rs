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

mod memo {
    use makepad_os_core::{crc32::crc32_ieee, ota::Sha256};
    const MAGIC: &[u8; 8] = b"MKPPRV02";

    #[derive(Debug, Copy, Clone, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Status { Matched, Absent, Changed, Invalid, Uncovered }

    #[derive(Debug, PartialEq, Eq)]
    pub struct Entry {
        pub name: String,
        pub status: Status,
        pub detail: String,
    }

    pub fn field(hash: &mut Sha256, bytes: &[u8]) {
        hash.update(&(bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }

    pub fn key(tree: &[u8; 32], abi: &[u8; 32], sources: &[u64; 8], schema: &[u8], front: &[u8; 16],
               cfgs: &[String], target: &str, graph: &[u8; 32]) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(MAGIC);
        hash.update(tree);
        hash.update(abi);
        for source in sources { hash.update(&source.to_le_bytes()); }
        field(&mut hash, schema);
        hash.update(front);
        hash.update(&(cfgs.len() as u64).to_le_bytes());
        for cfg in cfgs { field(&mut hash, cfg.as_bytes()); }
        field(&mut hash, target.as_bytes());
        hash.update(graph);
        hash.finalize()
    }

    fn put_text(out: &mut Vec<u8>, text: &str) -> Option<()> {
        out.extend_from_slice(&u32::try_from(text.len()).ok()?.to_le_bytes());
        out.extend_from_slice(text.as_bytes());
        Some(())
    }

    pub fn encode(key: &[u8; 32], entries: &[Entry]) -> Option<Vec<u8>> {
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(key);
        out.extend_from_slice(&u32::try_from(entries.len()).ok()?.to_le_bytes());
        for entry in entries {
            put_text(&mut out, &entry.name)?;
            out.push(entry.status as u8);
            put_text(&mut out, &entry.detail)?;
        }
        let crc = crc32_ieee(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        Some(out)
    }

    fn text<'a>(input: &mut &'a [u8]) -> Option<&'a str> {
        let (size, rest) = input.split_first_chunk::<4>()?;
        let (bytes, rest) = rest.split_at_checked(u32::from_le_bytes(*size) as usize)?;
        *input = rest;
        std::str::from_utf8(bytes).ok()
    }

    pub fn decode(bytes: &[u8], key: &[u8; 32], names: &[&str]) -> Option<Vec<Entry>> {
        let (payload, crc) = bytes.split_last_chunk::<4>()?;
        if crc32_ieee(payload) != u32::from_le_bytes(*crc) { return None; }
        let (count, mut input) = payload.strip_prefix(MAGIC)?.strip_prefix(key.as_slice())?.split_first_chunk::<4>()?;
        if u32::from_le_bytes(*count) as usize != names.len() { return None; }
        let mut entries = Vec::with_capacity(names.len());
        for &expected in names {
            let name = text(&mut input)?;
            if name != expected { return None; }
            let (&code, rest) = input.split_first()?;
            input = rest;
            let status = match code {
                0 => Status::Matched, 1 => Status::Absent, 2 => Status::Changed, 3 => Status::Invalid, 4 => Status::Uncovered, _ => return None,
            };
            let detail = text(&mut input)?;
            entries.push(Entry { name: name.into(), status, detail: detail.into() });
        }
        input.is_empty().then_some(entries)
    }

    #[test]
    fn provided_memo_roundtrip() {
        let names = ["matched", "absent", "changed", "makepad_hal", "uncovered"];
        let statuses = [Status::Matched, Status::Absent, Status::Changed, Status::Invalid, Status::Uncovered];
        let entries: Vec<_> = names.iter().zip(statuses).map(|(name, status)| {
            let detail = if status == Status::Uncovered { String::new() } else { format!("{name} detail λ") };
            Entry { name: name.to_string(), status, detail }
        }).collect();
        let k = [7; 32];
        let bytes = encode(&k, &entries).unwrap();
        assert_eq!(decode(&bytes, &k, &names), Some(entries));
        for n in 0..bytes.len() { assert!(decode(&bytes[..n], &k, &names).is_none()); }
        let mut bad = bytes.clone();
        bad[44] ^= 1;
        assert!(decode(&bad, &k, &names).is_none());
        assert!(decode(&bytes, &k, &["absent", "matched", "changed", "makepad_hal", "uncovered"]).is_none());
        let status_at = 44 + 4 + names[0].len();
        let n = bad.len() - 4;
        bad[..n].copy_from_slice(&bytes[..n]);
        bad[status_at] = 5;
        let crc = crc32_ieee(&bad[..n]);
        bad[n..].copy_from_slice(&crc.to_le_bytes());
        assert!(decode(&bad, &k, &names).is_none());
    }

    #[test]
    fn provided_memo_misses_on_any_key_field() {
        let cfgs = ["ab".into(), "c".into()];
        let k = key(&[1; 32], &[2; 32], &[3; 8], b"v1", &[4; 16], &cfgs, "app", &[5; 32]);
        let bytes = encode(&k, &[]).unwrap();
        let miss = |candidate| assert!(decode(&bytes, &candidate, &[]).is_none());
        for i in 0..8 {
            let mut sources = [3; 8];
            sources[i] += 1;
            miss(key(&[1; 32], &[2; 32], &sources, b"v1", &[4; 16], &cfgs, "app", &[5; 32]));
        }
        for i in 0..7 {
            let (mut tree, mut abi, mut front, mut graph) = ([1; 32], [2; 32], [4; 16], [5; 32]);
            let (mut schema, mut target, mut cfg) = ("v1", "app", cfgs.clone());
            match i {
                0 => tree[0] += 1, 1 => abi[0] += 1, 2 => schema = "v2", 3 => front[0] += 1,
                4 => cfg = ["a".into(), "bc".into()], 5 => target = "other", _ => graph[0] += 1,
            }
            miss(key(&tree, &abi, &[3; 8], schema.as_bytes(), &front, &cfg, target, &graph));
        }
    }
}

const MEMO_PATH: &str = "/cache/jit_provided.bin";

/// Include the resolved package graph: an external Cargo config can change the selected roots,
/// features or dependencies while the mounted source tree remains the same.
fn graph_digest(pkgs: &[relax_compiler::srchash::SrcPkg]) -> [u8; 32] {
    let mut hash = makepad_os_core::ota::Sha256::new();
    for pkg in pkgs {
        for s in [&pkg.name, &pkg.version, &pkg.dir] { memo::field(&mut hash, s.as_bytes()); }
        hash.update(&[u8::from(pkg.proc_macro)]);
        hash.update(&(pkg.features.len() as u64).to_le_bytes());
        for feature in &pkg.features { memo::field(&mut hash, feature.as_bytes()); }
        hash.update(&(pkg.deps.len() as u64).to_le_bytes());
        for &dep in &pkg.deps { hash.update(&(dep as u64).to_le_bytes()); }
    }
    hash.finalize()
}

pub fn provided_memo_key(tree: [u8; 32], manifest: &makepad_os_core::jit_manifest::JitBootManifest,
                         cfgs: &[String], target: &str, pkgs: &[relax_compiler::srchash::SrcPkg]) -> [u8; 32] {
    memo::key(&tree, &manifest.provided_host_abi_sha256, &CRATES.map(src), b"relax-srchash-v1",
        &manifest.relax_front_id, cfgs, target, &graph_digest(pkgs))
}

/// Both paths use the same diagnostics and HAL ownership rule.
fn report(entries: &[memo::Entry]) -> Result<(), String> {
    use memo::Status::*;
    for memo::Entry { name, status, detail } in entries {
        match status {
            Matched | Absent | Uncovered => {}
            Changed if name == "makepad_hal" => return Err(format!("makepad_hal in /overlay/src differs from makepad-jit; rebuild makepad-jit ({detail})")),
            Invalid if name == "makepad_hal" => return Err(format!("makepad_hal source check failed: {detail}")),
            Changed => println!("[provided-host] WARNING: {name} in /src differs from makepad-jit's ({detail}); it is compiled from /src"),
            Invalid => println!("[provided-host] WARNING: {name} source check failed ({detail}); it is compiled from /src"),
        }
    }
    Ok(())
}

pub fn check_provided_sources_for_makepados(pkgs: &[relax_compiler::srchash::SrcPkg], key: Option<[u8; 32]>, warm: bool) -> Result<(), String> {
    use memo::Status::*;
    use relax_compiler::provided::{self, SourceCheckError};
    let live_entry = |name: String, verdict| {
        let (status, detail) = match verdict {
            Ok(()) if pkgs.iter().any(|p| p.name.replace('-', "_") == name) => (Matched, String::new()),
            Ok(()) => (Absent, String::new()),
            Err(SourceCheckError::Invalid(why)) => (Invalid, why),
            Err(SourceCheckError::Changed(change)) => (Changed, format!("{change:?}")),
        };
        memo::Entry { name, status, detail }
    };
    if let Some(key) = key.filter(|_| warm) {
        if let Some(mut entries) = std::fs::read(MEMO_PATH).ok().and_then(|b| memo::decode(&b, &key, &CRATES)) {
            report(&entries)?;
            let uncovered: Vec<_> = entries.iter().filter(|e| e.status == Uncovered).map(|e| e.name.as_str()).collect();
            if !uncovered.is_empty() {
                let checked = provided::check_sources_each(pkgs, &uncovered);
                for (slot, (name, verdict)) in entries.iter_mut().filter(|e| e.status == Uncovered).zip(checked) {
                    *slot = live_entry(name, verdict);
                    report(std::slice::from_ref(slot))?;
                }
            }
            let matched: Vec<_> = entries.into_iter().filter(|e| e.status == Matched).map(|e| e.name).collect();
            provided::adopt_verdicts(&matched);
            return Ok(());
        }
    }

    let verdicts = if key.is_some() {
        provided::check_sources_each_in_tree_per_crate(pkgs, &CRATES, &["/src".into(), "/std".into()])
    } else {
        provided::check_sources_each(pkgs, &CRATES).into_iter().map(|(name, verdict)| (name, verdict, false)).collect()
    };
    let (entries, covered): (Vec<_>, Vec<_>) = verdicts.into_iter()
        .map(|(name, verdict, covered)| (live_entry(name, verdict), covered)).unzip();
    let result = report(&entries);
    if let Some(k) = key.filter(|_| covered.contains(&true)) {
        let mut memo_entries = entries;
        for (entry, covered) in memo_entries.iter_mut().zip(covered) {
            if !covered {
                entry.status = Uncovered;
                entry.detail.clear();
            }
        }
        if let Some(bytes) = memo::encode(&k, &memo_entries) {
            let tmp = "/cache/jit_provided.bin.tmp";
            if let Err(e) = std::fs::create_dir_all("/cache").and_then(|()| std::fs::write(tmp, bytes)).and_then(|()| std::fs::rename(tmp, MEMO_PATH)) {
                println!("[provided-host] could not save verdicts: {e}");
            }
        }
    }
    result
}
