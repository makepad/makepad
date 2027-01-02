//! The install uses the resident JIT's target identity and boot crate order.
//! Registering this metadata is process-wide. No target addresses are called.
use crate::{front, sources, Job};
use dho900_img::lz4_pack;
use makepad_os_core::{
    jit_cache_pack::{inspect_archive, ArchiveInfo, CodeDb, SlabsBundle, SLABS_DIR},
    jit_identity::{extract_jit_identity, ExtractedJitIdentity, ARCH_AARCH64, ARCH_X86_64},
    jit_manifest::*,
    jit_prewarm::{O3RuntimeTuning, PrewarmAppSpec},
    lz4_boot::{elf_merkle_sha256, is_mkplz4},
    ota::MAX_JIT_IMAGE_BYTES,
    pool_wire::{page::{Catalog, PageEntry, PageKind}, recipe::AppSeal, Digest32, NeverCancel, PoolLease, PoolReader},
};
use relax_compiler::{
    cache::pool_publish::{ClosureHints, Coldness, PackBudget}, cache_epoch, codedb, codegen_id, jit::{cache_target::MakepadOsTarget, pool_demand::cohort},
    provided::{self, TargetProvidedSpec}, std_source, unitgraph, vfs, Session,
};
use std::{fs, io::Write, path::{Path, PathBuf}, sync::Arc};

#[path = "../../../../platform/build_gen.rs"]
mod platform_gen;

// The pool's keys name the PAL; both crates write it down.
const _: () = assert!(cache_epoch::MAKEPADOS_PAL_VERSION == makepad_os_core::abi::KERNEL_PAL_VERSION);

pub struct Inputs<'a> {
    pub app: &'static PrewarmAppSpec,
    pub elf: &'a str,
    pub std: &'a str,
    pub strict: bool,
    /// The apps published beside the primary one in the same generation: the WM (`--app dso-wm`)
    /// and the Browser it launches (`--app dso-wm-browser`).
    pub beside: &'static [&'static str],
}

// Each resident seals every app it boots with its one host table (`AppTarget::host_c_abi_exports`).
// The Rigol's scope and WM share the WM superset (`rigol_dso()`, `rigol_wm()`): a scope-only,
// a WM-only and a `dso-wm[-browser]` generation seal the scope alike, and the WM beside the scope links
// from the scope's generation.
fn exports(target: MakepadOsTarget) -> &'static [(&'static str, &'static str)] {
    match target {
        MakepadOsTarget::Arm64Llsc => DHO900_WM_HOST_C_ABI_EXPORTS,
        MakepadOsTarget::Arm64Lse => APPLE_WM_HOST_C_ABI_EXPORTS,
        MakepadOsTarget::X86_64 => X86_WM_HOST_C_ABI_EXPORTS,
    }
}

// dho900_bridge::init registers these alongside the panel functions.
const DHO900_RUNTIME_EXPORTS: [&str; 5] = [
    "__mkp_dho900_boot_flags",
    "__mkp_dho900_recover",
    "__mkp_dho900_last_trigger_ns",
    "__mkp_dho900_set_usb_trigger",
    "__mkp_dho900_last_usb_trigger_ns",
];

// Keep the seal's ABI descriptor identical to the resident's. The set
// of names available through dlsym also includes dynamic registrations.
fn add_runtime_exports(symbols: &mut std::collections::BTreeSet<String>, abi: &HostAbiDescriptor) {
    symbols.extend(abi.host_c_abi_exports.iter().map(|(name, _)| name.to_string()));
    // os/std_shim/src/unwind.rs handles these data objects separately.
    symbols.extend(["environ".to_owned(), "__sF".to_owned()]);
    if symbols.contains("__mkp_dho900_configure") {
        symbols.extend(DHO900_RUNTIME_EXPORTS.map(str::to_owned));
    }
}

fn verify_target(id: &ExtractedJitIdentity, target: MakepadOsTarget) -> Result<&'static str, String> {
    let (arch_id, arch) = match target {
        MakepadOsTarget::Arm64Llsc | MakepadOsTarget::Arm64Lse => (ARCH_AARCH64, "aarch64"),
        MakepadOsTarget::X86_64 => (ARCH_X86_64, "x86_64"),
    };
    if arch_id != id.arch_id { return Err(format!("JIT ELF architecture does not match {}", target.tag())); }
    // Both Linux cache emitters address native TLS with a byte offset.
    if id.cfg_relax { return Err("JIT ELF requires two-load TLS instead of native Linux TLS".into()); }
    if id.std_digest != std_source::DIGEST { return Err("JIT ELF and producer use different Relax std sources".into()); }
    if id.correctness_id != cache_epoch::correctness_id_for_arch(arch)
        || id.store_format_version != cache_epoch::STORE_FORMAT_VERSION
        || id.borrowck_version != relax_compiler::cache::BORROWCK_VERSION
        || id.pal_version != makepad_os_core::abi::KERNEL_PAL_VERSION {
        return Err("incompatible compiler or PAL version in JIT ELF".into());
    }
    Ok(arch)
}

fn register(id: &mut ExtractedJitIdentity) -> Vec<TargetProvidedSpec> {
    let mut specs: Vec<_> = id.crates.drain(..).map(|c| TargetProvidedSpec {
        name: c.name, source: c.source, manifest: c.manifest, ..Default::default()
    }).collect();
    for e in id.entries.drain(..) {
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
    let options = id.option_layouts.drain(..).map(|(key, value)| (provided::norm(&key), value)).collect();
    provided::register_target_metadata(&specs, options);
    specs
}

fn manifest(id: &ExtractedJitIdentity, arch: &str, abi: &HostAbiDescriptor,
    target: MakepadOsTarget, app: &PrewarmAppSpec, packs: SourcePacks) -> JitBootManifest {
    let (git_head_oid, git_root_tree_oid) = packs.oids();
    let sets: Vec<_> = id.macro_sets.iter().map(|(name, stamp)| (name.as_str(), *stamp)).collect();
    let codegen = codegen_id::id_for_target(id.correctness_id, id.cfg_relax, target.tag(), &id.std_digest, &sets);
    JitBootManifest {
        magic: JIT_MANIFEST_MAGIC, version: JIT_MANIFEST_VERSION, flags: 0,
        app_id_hash: hash_app_id(app.app_id), target_tag_hash: hash_target_tag(target.tag()),
        relax_codegen_id: codegen.to_le_bytes(), relax_front_id: id.relax_front_id,
        git_head_oid, git_root_tree_oid, overlay_diff_sha256: overlay_hasher().finalize(),
        provided_host_abi_sha256: compute_host_abi_sha256_for_arch(abi, arch),
        codegen_opts_hash: codegen_opts_hash(false), startup_slot_count: 0,
        last_cold_compile_ms: 0, last_warm_load_ms: 0, crc32: 0,
    }
}

// The resident build runs with RELAX_CACHE_DIR="/tmp/relax" and has no bundle directory
// above it. Never derive the app name or icons from a producer's temporary output directory.
static PLATFORM: unitgraph::ScriptAnswer = unitgraph::ScriptAnswer {
    package: "makepad-platform",
    sources: &[
        ("build.rs", include_str!("../../../../platform/build.rs")),
        ("build_gen.rs", include_str!("../../../../platform/build_gen.rs")),
    ],
    answer: |e| {
        let root = Path::new("/");
        for (name, data) in [("app_meta_gen.rs", platform_gen::app_meta_gen(root)),
            ("app_icon_gen.rs", platform_gen::app_icon_gen(root).source)] {
            let path = e.out_dir.join(name);
            fs::write(&path, data).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        Ok(platform_gen::cfgs(None, "linux", e.target).into_iter().map(|s| format!("cargo:rustc-cfg={s}")).collect())
    },
};

// pkg_env prepends the producer's executable before a package's inputs.
// Later entries (including explicit rustc-env settings) belong to the target.
fn target_env(envs: &mut [Vec<(String, String)>], host_cargo: Option<&str>) {
    for vars in envs {
        if vars.first().is_some_and(|(k, v)| k == "CARGO" && Some(v.as_str()) == host_cargo) {
            vars.remove(0);
        }
        for (name, value) in vars {
            if name == "OUT_DIR" { *value = vfs::virtual_of(value).into_owned(); }
        }
    }
}

// A check-only resolve would omit the native provider's feature unification
// and reorder crates for editing. Match app_boot's release graph and preload.
fn load(session: &Arc<Session>, target: MakepadOsTarget, package: &str, providers: &[TargetProvidedSpec], scratch: &Path)
    -> Result<(relax_compiler::serve::Session, codedb::GraphFacts, Vec<(String, u32)>), String> {
    use relax_compiler::{cache, cfg::CfgSet, crates, macro_reg, srchash::SrcPkg, tcx::Tcx};
    let unify = provided::unify_groups(None);
    let mut graph = if let Some(child) = PoolApp::child(package).and_then(PoolApp::child_spec) {
        // Match the domain host's standalone feature selection.
        let mut flags = child.cargo_flags();
        flags.extend(["--bin".into(), package.to_string(), "--offline".into()]);
        let units = unitgraph::unit_graph(session, "/src", package, &flags, false, &unify)?;
        if let Some((u, feature, why)) = provided::non_additive_unified(&units.unified) {
            return Err(format!("{}: host feature {feature} changes the child build ({why})", u.name));
        }
        unitgraph::load(&units, false, false)?
    } else {
        let flags = ["--bin".into(), package.to_string(), "--offline".into()];
        unitgraph::load(&unitgraph::unit_graph(session, "/src", package, &flags, false, &unify)?, false, false)?
    };
    // A checked front must retain user type annotations and mutable place
    // adjustments from the very first query, including in macro expansions.
    let app_dir = &graph.pkg[graph.root].0;
    relax_compiler::borrowck::event::set_app_scope(graph.crates.iter().zip(&graph.pkg)
        .filter(|(_, (dir, _, _))| dir == app_dir).map(|(c, _)| c.src_path.clone()).collect());
    relax_compiler::borrowck::event::set_check_scope();
    let pkgs: Vec<_> = graph.crates.iter().zip(&graph.pkg).map(|(c, (dir, name, version))| SrcPkg {
        name: name.clone(), version: version.clone(), dir: dir.clone(), features: c.features.clone(),
        deps: c.deps.iter().map(|d| d.0).collect(), proc_macro: c.proc_macro,
    }).collect();
    front::check_providers(providers, &pkgs)?;
    let dir = scratch.join("relax-target");
    let tool = if graph.build_scripts.is_empty() { 0 } else { std_source::script_tool() };
    unitgraph::run_build_scripts(session, &mut graph, &dir.to_string_lossy(), tool, None, false, None, None)?;
    // Generated modules participate in file identities, PC maps and file!().
    // Expose the guest spelling (matching app_boot's RELAX_CACHE_DIR="/tmp/relax")
    // after the host scripts have finished writing.
    vfs::mount_folder("/tmp/relax", &dir);
    target_env(&mut graph.env, relax_compiler::dirs::cargo_exe().as_deref());
    macro_reg::set_build_outputs(session, &graph.crates, &graph.cfgs, &graph.env, &vec![Vec::new(); graph.crates.len()]);
    crates::apply_substitutes(session, &mut graph.crates, "/std", false)?;
    let order = crates::topo_order(&graph.crates);
    let cfgs: Vec<_> = graph.crates.iter().enumerate().map(|(i, c)| {
        crates::set_crate_env(&c.name, graph.env[i].clone());
        let mut cfg = CfgSet::host(session, &c.features);
        if !cfg.set.iter().any(|s| s == "relax") { cfg.set.push("relax".into()); }
        cfg.set.extend(graph.cfgs[i].iter().map(|s| s.replace('"', "")));
        cfg
    }).collect();
    let std = relax_compiler::std_pre_crates(session, false, false);
    let std_count = std.len();
    let (pre, index) = relax_compiler::run::boot_crate_recipe(std, &graph.crates, &cfgs, &order);
    let root = index.get(graph.root).copied().filter(|&k| k < pre.len()).ok_or("no root application crate")?;
    let envs = graph.crate_envs(&cfgs, &crates::config_env())?;
    let envs: Vec<_> = order.iter().map(|&ci| (index[ci], envs[ci].clone())).collect();
    let mut prog = cache::parse_boot_front(session, &pre, &envs, std_count, None, false, |_, _| {})
        .map_err(|why| format!("{package} does not load:\n{why}"))?;
    let core = prog.prelude_crate.ok_or("missing core crate")?;
    prog.own_crates = prog.crates.iter().enumerate().map(|(k, _)|
        k == root || relax_compiler::borrowck::event::app_crate(&prog, k as u32)).collect();
    for (c, &own) in prog.crates.iter_mut().zip(&prog.own_crates) { c.validate = own; }
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let crate_of: Vec<_> = index.iter().map(|&k| if k < pre.len() { k as u32 } else { u32::MAX }).collect();
    let facts = codedb::GraphFacts::of_graph(session, &graph, &crate_of, root as u32, std::iter::empty());
    let libraries = own_libraries(&graph.crates, graph.root);
    Ok((target.snapshot_session(prog, tcx, core, root as u32)?, facts, libraries))
}

/// The workspace libraries the app at `root` is built on, by name, each with its distance from the
/// app: 1 for those it names itself, where a thin shell keeps its views and its engine.
fn own_libraries(crates: &[relax_compiler::crates::CrateUnit], root: usize) -> Vec<(String, u32)> {
    let mut seen = vec![false; crates.len()];
    seen[root] = true;
    let mut names = std::collections::BTreeMap::new();
    let (mut level, mut distance) = (vec![root], 0);
    while !level.is_empty() {
        distance += 1;
        let mut next = Vec::new();
        for &(i, _) in level.iter().flat_map(|&at| &crates[at].deps) {
            if crates[i].registry || crates[i].proc_macro || std::mem::replace(&mut seen[i], true) { continue; }
            names.entry(crates[i].name.replace('-', "_")).or_insert(distance);
            next.push(i);
        }
        level = next;
    }
    names.into_iter().collect()
}

/// Publish every app before pinning the generation for export.
pub fn emit(job: &Job<'_>, session: &Arc<Session>, cache_dir: &Path, scratch: &Path, out: &Path, out_codedb: Option<&Path>, slabs: Option<&Path>)
    -> Result<String, String> {
    let inputs = &job.inputs;
    let elf = inputs.elf;
    let mut bytes = fs::read(elf).map_err(|e| format!("{elf}: {e}"))?;
    // Both metadata and the seal describe the exact ELF the kernel maps.
    if is_mkplz4(&bytes) {
        bytes = lz4_pack::unpack_mkplz4(&bytes, MAX_JIT_IMAGE_BYTES)?;
        if is_mkplz4(&bytes) { return Err("nested MKPLZ401 JIT image".into()); }
    }
    let mut id = extract_jit_identity(&bytes)?;
    let binary = elf_merkle_sha256(&bytes);
    drop(bytes);
    let arch = verify_target(&id, job.target)?;
    let packs = sources::mount(scratch, job.base, job.commercial, job.apps, inputs.std, &id.std_digest)?;
    if !vfs::is_file(inputs.app.manifest_path) {
        return Err(format!("packed sources lack {}", inputs.app.manifest_path));
    }
    println!("MKPJID01 {arch}: {} bindings, {} crates, {} symbols", id.entries.len(), id.crates.len(), id.defined_global_symbols.len());
    let providers = register(&mut id);
    let abi = HostAbiDescriptor {
        pal_version: id.pal_version,
        provided_bindings: provided::binding_identities(),
        host_c_abi_exports: [SHIM_HOST_C_ABI_EXPORTS, exports(job.target)].concat(),
    };
    let manifest = manifest(&id, arch, &abi, job.target, inputs.app, packs);
    let mut symbols = id.defined_global_symbols;
    add_runtime_exports(&mut symbols, &abi);
    let apps = canonical_apps(inputs.app, inputs.beside, |path| vfs::is_file(path))?;
    let pool = scratch.join("code");
    // A producer cache keeps device cohorts beside it (dho900-img export-cohort).
    let kept = cache_dir.join("startup");
    let startup = job.startup_cohort.or_else(|| (job.cache_dir.is_some() && kept.is_dir()).then_some(kept.as_path()));
    if let Some(path) = startup { println!("jit-prewarm: startup cohort {}", path.display()); }
    let mut databases = Vec::new();
    let mut published = Vec::new();
    let mut sealed = Vec::new();
    let mut exports = Vec::new();
    unitgraph::register_script_answer(&PLATFORM);
    let scope = front::TargetScope::enter(session, job.target, &manifest)?;
    relax_compiler::diag::enable();
    // Publish each checked app into the same pool before packing its selector.
    for (app, spec) in apps {
        let canonical = receiver_app_seal(&manifest, app, job.target, packs, &session.options.cfgs, &id.std_digest, binary).and_then(|seal| {
            let dir = scratch.join(app.id());
            relax_compiler::pack::ensure_private_dir(&dir)?;
            let (mut fresh, facts, libraries) = load(session, job.target, spec.package_name, &providers, &dir)?;
            let cohort = cohort_input(startup, app, &seal, spec == inputs.app);
            let (generation, files) = publish_app(job.target, (&mut fresh, &facts), cache_dir.join("pool-rows"), &pool, seal, &symbols, (app, spec.package_name, &libraries), cohort.as_deref(), inputs.strict)?;
            Ok((generation, files, seal))
        });
        // Macro producer indices belong to one Cargo unit graph. Retire
        // its JIT host before the next app replaces the registration.
        relax_compiler::pmhost::free_world();
        if relax_compiler::pmhost::world_alive() { return Err("proc macro host still in use after prewarm".into()); }
        match canonical {
            Ok((generation, files, seal)) => {
                if let Some(path) = job.export_cohort.filter(|p| spec == inputs.app || p.is_dir()) {
                    exports.push((seal, cohort_output(path, app, [Some(job.out), job.out_codedb, job.out_slabs])?));
                }
                sealed.push((app, seal, files[0].clone()));
                databases.extend(files);
                published.push(app.id());
                println!("MKPPOOL3 {} {}: canonical app in generation {generation}", job.target.tag(), app.id());
            }
            Err(why) if inputs.strict || spec == inputs.app => return Err(format!("canonical PoolV2 app {}: {why}", app.id())),
            Err(why) => eprintln!("jit-prewarm: warning: {} boots cold ({why})", app.id()),
        }
    }
    write_release(&scope, job.target, &pool, out, &exports, &sealed, slabs)?;
    drop(scope);
    if let Some(path) = out_codedb {
        fs::write(path, pack_codedb(scratch, &databases)?).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(format!("MKPPOOL3 archive of {}", published.join(", ")))
}

/// Where `app`'s startup order goes for `--export-cohort`: none of the other `outputs`.
fn cohort_output(path: &Path, app: PoolApp, outputs: [Option<&Path>; 3]) -> Result<PathBuf, String> {
    let dest = if path.is_dir() { path.join(format!("{}.order", app.id())) } else { path.to_owned() };
    let dest = crate::output(&dest)?;
    for other in outputs.into_iter().flatten() {
        if crate::output(other)? == dest { return Err("--export-cohort requires a separate file".into()); }
    }
    Ok(dest)
}

/// Writes the archive of what was published, and the slabs made from it. Both read the pool and build
/// code by the target's keys: `_scope` is the one its apps were published in.
fn write_release(_scope: &front::TargetScope, target: MakepadOsTarget, pool: &Path, out: &Path, exports: &[(AppSeal, PathBuf)],
    apps: &[(PoolApp, AppSeal, PathBuf)], slabs: Option<&Path>) -> Result<ArchiveInfo, String> {
    let info = write_archive(pool, target, out, exports)?;
    if let Some(dir) = slabs { write_slabs(target, pool, out, &info, apps, dir)?; }
    Ok(info)
}

/// A WM image builds every shipped child app whose sources it packs, so each one launches warm.
/// A sparse WM pack can omit child sources entirely. A scope image carries exactly the apps asked
/// for `beside` it, which its sources must hold: the scope's board has no flash for the rest.
fn canonical_apps(primary: &'static PrewarmAppSpec, beside: &[&str], present: impl Fn(&str) -> bool) -> Result<Vec<(PoolApp, &'static PrewarmAppSpec)>, String> {
    let app = primary.app_id.strip_prefix("makepad-").and_then(PoolApp::parse).ok_or_else(|| format!("{} has no pool app", primary.app_id))?;
    let mut apps = vec![(app, primary)];
    for &name in beside {
        let spec = makepad_os_core::jit_prewarm::find_prewarm_app(name).ok_or_else(|| format!("no {name} prewarm spec"))?;
        if !present(spec.manifest_path) { return Err(format!("packed sources lack {}", spec.manifest_path)); }
        apps.push((PoolApp::parse(name).ok_or_else(|| format!("{name} has no pool app"))?, spec));
    }
    if app == PoolApp::Wm {
        // These four first, then the rest of the catalog in its order.
        let first = ["browser", "settings", "codedb", "aichat"].into_iter()
            .map(|name| PoolApp::child(name).ok_or_else(|| format!("missing child {name}")))
            .collect::<Result<Vec<_>, _>>()?;
        let rest = PoolApp::ALL.into_iter().filter(|a| matches!(a, PoolApp::Child(_)) && !first.contains(a));
        for child in first.iter().copied().chain(rest) {
            let spec = child.child_spec().ok_or_else(|| format!("missing catalog entry for {}", child.id()))?;
            if present(spec.manifest_path) { apps.push((child, spec)); }
        }
    }
    Ok(apps)
}

/// The seal the resident computes for a pristine install, checked against the boot manifest the image carries.
fn receiver_app_seal(manifest: &JitBootManifest, app: PoolApp, target: MakepadOsTarget, packs: SourcePacks,
    cfgs: &[String], std_digest: &str, binary: [u8; 32]) -> Result<AppSeal, String> {
    let partition = PoolTarget::parse(target.tag()).ok_or("no pool partition for the target")?;
    let cfgs: Vec<&str> = cfgs.iter().map(String::as_str).collect();
    let inputs = receiver_seal_inputs(manifest, app, partition, packs, &cfgs, std_digest, binary);
    let seal = pool_app_seal(&inputs, &pristine_pool_source_seal(&inputs).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    check_seal_against_manifest(&seal, manifest, app.id(), partition).map_err(|e| e.to_string())?;
    Ok(seal)
}

/// How far from app crate `krate` the crate of a function is: 0 for the app's own functions and
/// trait impls on its types, else its library's distance in `libraries`, which are sorted.
fn crate_distance<'a>(krate: &'a str, libraries: &'a [(String, u32)]) -> impl Fn(&str) -> Option<u32> + 'a {
    move |name| {
        let path = name.trim_start_matches(['<', '&']).trim_start_matches("mut ");
        let (owner, _) = path.split_once("::")?;
        if owner == krate { return Some(0); }
        libraries.binary_search_by(|(name, _)| name.as_str().cmp(owner)).ok().map(|i| libraries[i].1)
    }
}

/// Panic and test machinery links on demand even where app code calls it, and formatting unless
/// the pack has room left.
fn coldness(name: &str) -> Coldness {
    let has = |parts: &[&str]| parts.iter().any(|p| name.contains(p));
    if has(&["panicking", "backtrace", "::tests::", "::test::"]) { Coldness::Hard }
    else if has(&["core::fmt", "alloc::fmt", "std::fmt"]) { Coldness::Soft }
    else { Coldness::No }
}

/// What Pack 0 may hold on the smallest board of each partition: the RK3399 scope (4 GiB, flash
/// storage) for LL/SC, else 8 GiB. The bytes are a share of its code budget: every app that runs
/// holds a pack. The functions bound the wait before the first frame, in which all of them link:
/// the scope links about ten thousand in a second. `recorded`: the functions of the app's startup
/// cohort, which go in whole, with room for some of what they call: a guess past those only delays
/// the first frame. Without a cohort the scope's pack is filled with what startup may reach.
fn pack0_budget(target: MakepadOsTarget, recorded: usize) -> PackBudget {
    const SCOPE_SLOTS: usize = 10 << 10;
    match target {
        MakepadOsTarget::Arm64Llsc => PackBudget { bytes: O3RuntimeTuning::for_machine(6, 4 << 30, true).max_code_bytes / 8 * 3,
            slots: if recorded == 0 { SCOPE_SLOTS } else { (recorded + 512).min(16 << 10) } },
        MakepadOsTarget::Arm64Lse | MakepadOsTarget::X86_64 =>
            PackBudget { bytes: O3RuntimeTuning::for_machine(4, 8 << 30, false).max_code_bytes / 4 * 3, slots: 32 << 10 },
    }
}

/// What a Makepad app's startup runs that no call leads to (the script VM and the widget tree reach
/// it through tables), and the modules an app links but does not open with.
const COLD_BOOT: ClosureHints<'static> = ClosureHints {
    extra_root_substrings: &["::script_mod", "::script_from_value", "::script_apply", "::handle_startup", "::handle_event"],
    soft_cold_substrings: &["::print::", "::devtools::", "::cef::", "::xr::", "::midi::", "::camera::"],
};

fn cohort_input(input: Option<&Path>, app: PoolApp, seal: &AppSeal, primary: bool) -> Option<PathBuf> {
    let path = input?;
    if !path.is_dir() { return primary.then(|| path.to_owned()); }
    let device = cohort::path(path, &seal.key);
    [path.join(format!("{}.order", app.id())), path.join(format!("{}.txt", app.id())),
        path.join(device.file_name()?), device].into_iter().find(|p| p.is_file())
}

fn startup_symbols<'a>(bytes: &[u8], names: impl FnOnce() -> Result<Vec<(&'a str, Digest32)>, String>) -> Result<Vec<Digest32>, String> {
    if bytes.starts_with(b"RLXCOHO") {
        return cohort::decode_symbols(bytes).ok_or_else(|| "expected a valid RLXCOHO2 cohort with structural symbols".into());
    }
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    let mut by_name = std::collections::HashMap::new();
    for (name, digest) in names()? {
        if name.is_empty() { continue; }
        by_name.entry(name).and_modify(|prior| {
            if *prior != Some(digest) { *prior = None; }
        }).or_insert(Some(digest));
    }
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() { continue; }
        if line.len() == 64 && line.bytes().all(|c| c.is_ascii_hexdigit()) {
            let mut id = [0; 32];
            for (b, pair) in id.iter_mut().zip(line.as_bytes().chunks_exact(2)) {
                let digit = |n: u8| (n as char).to_digit(16).unwrap() as u8;
                *b = (digit(pair[0]) << 4) | digit(pair[1]);
            }
            out.push(Digest32(id));
        } else {
            match by_name.get(line) {
                Some(Some(id)) => out.push(*id),
                Some(None) => return Err(format!("line {}: ambiguous startup symbol {line:?}, use its digest", i + 1)),
                None => {} // A device may have observed a previous release.
            }
        }
    }
    Ok(out)
}

/// Whether so much of a recorded cohort is gone from the build that it no longer covers the app's
/// startup: more than a fifth. Each release changes some of its functions.
fn cohort_is_stale(matched: usize, total: usize) -> bool { matched * 5 < total * 4 }

/// Publishes the closed app of `loaded` into the pool at `root` as one canonical PoolV2 record. The
/// desktop publisher's fence is its own source clock: the resident fences with the device's.
fn publish_app(target: MakepadOsTarget, (loaded, facts): (&mut relax_compiler::serve::Session, &codedb::GraphFacts), scratch: PathBuf, root: &Path, seal: AppSeal,
    symbols: &std::collections::BTreeSet<String>, (app, package, libraries): (PoolApp, &str, &[(String, u32)]), cohort: Option<&Path>, strict: bool) -> Result<(u64, Vec<PathBuf>), String> {
    use makepad_os_core::pool_wire::SourceFence;
    use relax_compiler::cache::pool_publish::{PublishRequest, Publication};
    let mut pool = target.prepare_target_pool(loaded, facts, scratch, seal, symbols, optional_imports(app))?;
    pool.mark_prewarmed();
    if let Some(path) = cohort {
        let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let ids = startup_symbols(&bytes, || pool.startup_names()).map_err(|e| format!("{}: {e}", path.display()))?;
        pool.set_startup_cohort(&ids)?;
        // Another build's cohort names functions this one compiles differently or lacks.
        let total = ids.iter().collect::<std::collections::HashSet<_>>().len();
        let matched = pool.startup_cohort_len();
        println!("jit-prewarm: {} startup cohort: {matched}/{total} functions matched", app.id());
        if cohort_is_stale(matched, total) {
            let why = format!("{} startup cohort: {} of {total} functions are not in this build, and the app links their successors one by one as it runs: record the cohort again ({})",
                app.id(), total.saturating_sub(matched), path.display());
            if strict { return Err(why); }
            eprintln!("jit-prewarm: warning: {why}");
        }
    }
    // A fresh flash links what the app's startup reaches before its first frame, a boot app's and
    // each child's alike: what is left links on demand and in the background tail.
    let krate = package.replace('-', "_");
    let recorded = pool.startup_cohort_len();
    let budget = pack0_budget(target, recorded);
    let hints = if recorded == 0 { COLD_BOOT } else { ClosureHints::default() };
    let c = pool.promote_app_closure(crate_distance(&krate, libraries), coldness, budget, hints)?;
    println!("MKPPACK0 {} {}: {} startup slots of {}, {} code bytes of {} ({} recorded, +{} callees, +{} reached, +{} soft-cold, {} over budget)",
        target.tag(), app.id(), c.slots, budget.slots, c.bytes, budget.bytes, recorded, c.callees, c.reached, c.soft, c.over_budget);
    let publisher = relax_compiler::store::desktop_pool(root)?;
    let source = SourceFence { sequence: publisher.source_sequence(), seal: seal.source_seal };
    let cache = root.parent().ok_or("missing cache root")?;
    let commit = codedb::write_embedded(cache, seal, source, &loaded.unit, loaded.root)
        .map_err(|e| format!("CodeDB for {}: {e:?}", app.id()))?;
    let dir = codedb::DirectoryStore::partition(cache, &seal).map_err(|e| format!("{e:?}"))?;
    let store = codedb::DirectoryStore::new(&dir, Arc::new(std::sync::RwLock::new(source)));
    let mut files = vec![dir.join("root")];
    files.extend(commit.segments.into_iter().map(|s| store.segment_path(s)));
    let done: Publication = pool.publish(&publisher, PublishRequest { source, overlay_gen: 0, attempts: 4, cancel: &NeverCancel })?;
    Ok((done.selector.current.generation, files))
}

// Export the actual physical winners, including any alias resolution and child prelink.
// Only an explicit export reads these sections back from the pinned generation.
fn export_cohort<R: PoolReader>(reader: &R, lease: &R::Lease, page: &PageEntry, seal: &AppSeal, text: bool)
    -> Result<Vec<u8>, relax_compiler::cache::pool_pack::PoolOpError> {
    use makepad_os_core::pool_wire::{blocks::VerifiedBlocks, fast::{FastRows, FastStartupFn},
        image::{ColdDigest, ImageHead, ImageSection::*}, PoolError, PoolFile, PoolFileKind, WireError};
    use relax_compiler::cache::{pool_index::checked_launch, pool_pack::{digest, WireSha}};
    let file = PoolFile { kind: PoolFileKind::Index, id: page.file };
    let map = reader.map_file(lease, file)?.ok_or(PoolError::NotFound)?;
    let bytes = map.as_ref().as_ref();
    if bytes.len() as u64 != page.file_len { return Err(WireError::CorruptBlock.into()); }
    let head = ImageHead::open(bytes, page, &WireSha)?;
    let section = |s| {
        let r = head.range(s);
        bytes.get(r.start as usize..r.end as usize).ok_or(WireError::CorruptBlock)
    };
    let launch = checked_launch(&head, page, section(FastLaunch)?)?;
    if launch.head.seal != *seal { return Err(WireError::Invalid { field: "export seal" }.into()); }
    let startup = section(FastStartupFns)?;
    if digest(startup) != head.row(FastStartupFns).sha256 { return Err(WireError::CorruptBlock.into()); }
    let digests = VerifiedBlocks::new(section(FastColdDigests)?, launch.digest_hashes, None)?;
    let mut order = Vec::with_capacity(head.startup_count() as usize);
    for row in FastRows::<FastStartupFn>::decode(startup)?.iter() {
        let row = row?;
        if row.slot_id >= head.total_syms() { return Err(WireError::CorruptBlock.into()); }
        let at = row.slot_id as usize * ColdDigest::LEN;
        let d = ColdDigest::decode(digests.range(at..at + ColdDigest::LEN, &WireSha)?)?;
        if d.object_id != row.object_id { return Err(WireError::CorruptBlock.into()); }
        order.push((row.slot_id, d.sym));
    }
    if !text { return Ok(cohort::encode(&cohort::identity(page), head.total_syms(), &order)); }
    let mut out = Vec::new();
    for (_, id) in order {
        for b in id.0 { write!(out, "{b:02x}").unwrap(); }
        out.push(b'\n');
    }
    Ok(out)
}

/// Writes the generation's apps as one `MKPPOOL3` archive, and each app of `exports`' startup order.
fn write_archive(root: &Path, target: MakepadOsTarget, out: &Path, exports: &[(AppSeal, PathBuf)]) -> Result<ArchiveInfo, String> {
    use relax_compiler::cache::pool_pack::{read_root, WireSha};
    let pool = relax_compiler::store::desktop_pool(root)?;
    let bytes = relax_compiler::cache::pool_archive::release_archive(&*pool, &NeverCancel).map_err(|e| format!("write MKPPOOL3: {e}"))?;
    // What the installers and the receiver check before they take it.
    let partition = PoolTarget::parse(target.tag()).ok_or("no pool partition for the target")?;
    let info = inspect_archive(&bytes[..], partition, None, &mut vec![0; 1 << 16], &NeverCancel).map_err(|e| format!("check MKPPOOL3: {e}"))?;
    fs::write(out, &bytes).map_err(|e| format!("{}: {e}", out.display()))?;
    let hex: String = info.root().0.iter().map(|b| format!("{b:02x}")).collect();
    println!("MKPPOOL3 {} apps, {} complete at O3, root {hex}", info.apps.len(), info.apps.iter().filter(|a| a.complete_o3).count());
    if exports.is_empty() { return Ok(info); }
    let lease = pool.pin_generation().map_err(|e| e.to_string())?.ok_or("no selected generation")?;
    let tuple = lease.selector().current;
    let pinned = read_root(&*pool, &lease, tuple, &NeverCancel).map_err(|e| e.to_string())?;
    let catalog = Catalog::decode(&pinned, tuple, &WireSha).map_err(|e| e.to_string())?;
    for (seal, path) in exports {
        let page = catalog.pages_of(seal.key, PageKind::Image)
            .and_then(|mut pages| pages.next().transpose()).map_err(|e| e.to_string())?.ok_or("missing cohort page")?;
        let data = export_cohort(&*pool, &lease, &page, seal, path.extension().is_some_and(|ext| ext == "txt"))
            .map_err(|e| format!("export cohort {}: {e}", path.display()))?;
        let name = path.file_name().and_then(|n| n.to_str()).ok_or("invalid cohort filename")?;
        relax_compiler::pack::write_atomic(path.parent().unwrap(), name, &data).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(info)
}

/// The file [`write_slabs`] leaves in its folder.
pub const SLABS_BUNDLE: &str = "slabs.bundle";

/// Prelinks the apps of the archive at `archive`, written from the pool at `pool` and each named with its seal and the root of its
/// CodeDB, and bundles their slabs in `dir`. An app that has none links as it launches.
fn write_slabs(target: MakepadOsTarget, pool: &Path, archive: &Path, info: &ArchiveInfo, apps: &[(PoolApp, AppSeal, PathBuf)], dir: &Path) -> Result<(), String> {
    use relax_compiler::{cache::{pool_app::ReleaseArchive, pool_publish::slab_build}, jit::cache_target::TargetFacts};
    let bytes = fs::read(archive).map_err(|e| format!("{}: {e}", archive.display()))?;
    let opened = ReleaseArchive::open(Arc::new(Stored(bytes)), Some(&info.root())).map_err(|e| e.to_string())?;
    let sequence = relax_compiler::store::desktop_pool(pool)?.source_sequence();
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut files = std::collections::BTreeMap::new();
    for (app, seal, root) in apps {
        // A folder for each app, whose Base slabs a later app could otherwise clean away.
        let dir = dir.join(app.id());
        let built = fs::read(root).map_err(|e| format!("{}: {e}", root.display())).and_then(|root| {
            let immutable = slab_build::immutable_crates(&root, sequence, "/std").ok_or("its crates are unknown")?;
            let facts = TargetFacts::new(seal, codegen_id::pool_abi().0)?;
            slab_build::materialize_from_archive(&opened, seal, &facts, &immutable, target, &dir, workers, &NeverCancel)?.ok_or_else(|| "the archive lacks it".into())
        }).and_then(|report| Ok((report, slab_files(&dir, &files)?)));
        let report = match built {
            Ok((report, own)) => {
                files.extend(own);
                report
            }
            Err(why) => {
                eprintln!("jit-prewarm: warning: {} has no slabs and links as it launches ({why})", app.id());
                continue;
            }
        };
        println!("MKPSLB01 {} {}: {}", target.tag(), app.id(), report.slabs.iter().map(|s| format!("{} functions in {} bytes", s.functions, s.bytes)).collect::<Vec<_>>().join(", "));
    }
    if files.is_empty() { return Ok(()); }
    let files: Vec<_> = files.into_iter().collect();
    let bundle = SlabsBundle::open(SlabsBundle::encode(&files)?)?;
    bundle.check_archive(info)?;
    let path = dir.join(SLABS_BUNDLE);
    fs::write(&path, bundle.bytes()).map_err(|e| format!("{}: {e}", path.display()))
}

/// The files of one app's slabs in `dir` that are not in `held`, by store key: all, or an error if the
/// store cannot take one of them.
fn slab_files(dir: &Path, held: &std::collections::BTreeMap<String, Vec<u8>>) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        let key = format!("{SLABS_DIR}{}", path.file_name().and_then(|n| n.to_str()).ok_or("invalid slab filename")?);
        // The side files serve a builder's own reuse. Apps can share a Base slab.
        if !makepad_os_core::jit_cache_pack::is_slab_file(&key) || held.contains_key(&key) { continue; }
        let len = fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?.len();
        if !fits_store_put(key.as_bytes(), len) { return Err(format!("{key}: {len} bytes do not fit one store put")); }
        files.push((key, fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?));
    }
    Ok(files)
}

/// The archive's bytes.
struct Stored(Vec<u8>);
impl AsRef<[u8]> for Stored { fn as_ref(&self) -> &[u8] { &self.0 } }
impl makepad_os_core::pool_wire::MappedBytes for Stored {}

/// A failed child publication may have staged a complete CodeDB. Carry only files
/// of committed apps.
fn pack_codedb(cache: &Path, databases: &[PathBuf]) -> Result<Vec<u8>, String> {
    let mut files = Vec::new();
    for path in databases {
        let rel = path.strip_prefix(cache).map_err(|e| e.to_string())?.to_str().ok_or("invalid CodeDB path")?;
        let key = format!("/cache/{}", rel.replace('\\', "/"));
        let bytes = fs::read(path).map_err(|e| format!("{key}: {e}"))?;
        if !fits_store_put(key.as_bytes(), bytes.len() as u64) { return Err(format!("{key}: {} bytes do not fit one store put", bytes.len())); }
        files.push((key, bytes));
    }
    CodeDb::encode(&files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::{jit_prewarm::find_prewarm_app, pool_wire::recipe::AppKey};

    #[test]
    fn target_graph_excludes_the_producer_cargo_and_keeps_explicit_inputs() {
        let host = ("CARGO".to_string(), "tools/host/cargo".to_string());
        let explicit = ("CARGO".to_string(), "tools/target/cargo".to_string());
        let pkg = ("CARGO_PKG_NAME".to_string(), "app".to_string());
        let mut envs = vec![vec![host.clone(), pkg.clone()], vec![host.clone(), pkg.clone(), explicit.clone()], vec![explicit.clone()]];
        target_env(&mut envs, Some(&host.1));
        assert_eq!(envs, [vec![pkg.clone()], vec![pkg, explicit.clone()], vec![explicit]]);
        assert!(envs.iter().flatten().all(|v| v != &host));
    }

    #[test]
    fn pack_zero_takes_app_paths_within_the_board_budget() {
        let libraries = [("makepad_dso_view".to_string(), 1), ("makepad_widgets".into(), 2)];
        let distance = crate_distance("makepad_dso", &libraries);
        for (name, at) in [("makepad_dso::panels::Panels::draw", Some(0)), ("<makepad_dso::App as makepad_widgets::AppMain>::handle_event", Some(0)),
            ("<&mut makepad_dso_view::Page as core::ops::Drop>::drop", Some(1)), ("makepad_widgets::View::draw", Some(2)),
            ("makepad_dso_fpga::read", None), ("makepad_widgets_tweaker::draw", None), ("makepad_widgets", None),
            ("alloc::vec::Vec<makepad_dso::Trace>::push", None)] {
            assert_eq!(distance(name), at, "{name}");
        }
        assert_eq!(coldness("<makepad_dso::Trace as core::fmt::Debug>::fmt"), Coldness::Soft);
        assert_eq!(coldness("std::panicking::begin_panic"), Coldness::Hard);
        assert_eq!(coldness("core::fmt::tests::pads"), Coldness::Hard);
        assert_eq!(coldness("makepad_dso::fpga::arm_trigger"), Coldness::No);
        let (scope, desktop) = (pack0_budget(MakepadOsTarget::Arm64Llsc, 0), pack0_budget(MakepadOsTarget::Arm64Lse, 0));
        assert_eq!(scope, PackBudget { bytes: 24 << 20, slots: 10_240 });
        // A recorded cohort bounds the pack: whole (the walk never drops it), with some room for callees.
        for (recorded, slots) in [(1, 513), (4_000, 4_512), (10_240, 10_752), (15_000, 15_512), (15_872, 16_384), (16_000, 16_384), (20_000, 16_384)] {
            assert_eq!(pack0_budget(MakepadOsTarget::Arm64Llsc, recorded), PackBudget { slots, ..scope });
        }
        assert_eq!(pack0_budget(MakepadOsTarget::Arm64Lse, 4_000), desktop);
        assert_eq!(desktop.slots, 32_768);
        assert!(desktop.bytes > scope.bytes);
    }

    #[test]
    fn an_apps_own_libraries_are_the_workspace_crates_it_is_built_on() {
        let unit = |name: &str, deps: &[usize], registry, proc_macro| relax_compiler::crates::CrateUnit {
            name: name.into(), src_path: String::new(), edition: 2021, features: Vec::new(),
            deps: deps.iter().map(|&i| (i, String::new())).collect(), host: None, proc_macro, bin: false, harness: false,
            build_script: false, version: String::new(), registry, host_only: false,
        };
        let crates = [unit("deep", &[], false, false), unit("widgets", &[0], false, false), unit("web-view", &[0], false, false),
            unit("registry", &[], true, false), unit("macros", &[], false, true), unit("app", &[1, 2, 3, 4, 1], false, false)];
        assert_eq!(own_libraries(&crates, 5), [("deep".to_string(), 2), ("web_view".into(), 1), ("widgets".into(), 1)]);
    }

    #[test]
    fn an_app_with_a_slab_too_large_for_the_store_leaves_the_others_theirs() {
        let scratch = crate::Scratch(std::env::temp_dir().join(format!("jit-prewarm-slab-files-{}", std::process::id())));
        let key = |name: &str, n: u8| format!("{name}-{}", format!("{n:02x}").repeat(32));
        let app = |n: u8, len: u64| {
            let dir = scratch.0.join(n.to_string());
            fs::create_dir_all(&dir).unwrap();
            for name in [key("base", 0) + ".slab", key("launch", n), "notes".into()] { fs::write(dir.join(name), [n]).unwrap(); }
            // (a hole: no byte of it is read or stored)
            fs::File::create(dir.join(key("app", n) + ".slab")).unwrap().set_len(len).unwrap();
            dir
        };
        let mut files = std::collections::BTreeMap::new();
        for (n, len, own) in [(1, 128 << 20, None), (2, 3, Some(3)), (3, 3, Some(2))] {
            let got = slab_files(&app(n, len), &files);
            assert_eq!(got.as_ref().ok().map(Vec::len), own, "app {n}");
            files.extend(got.into_iter().flatten());
        }
        assert_eq!(files[&format!("{SLABS_DIR}{}.slab", key("base", 0))], [2], "the refused app's files are not among them");
        assert!(!files.keys().any(|k| k.contains(&key("launch", 1))));
    }

    #[test]
    fn a_cohort_export_never_replaces_another_output() {
        let scratch = crate::Scratch(std::env::temp_dir().join(format!("jit-prewarm-cohort-out-{}", std::process::id())));
        fs::create_dir(&scratch.0).unwrap();
        let out = |name: &str| scratch.0.join(name);
        let order = format!("{}.order", PoolApp::Wm.id());
        let to = |taken: &str| cohort_output(&scratch.0, PoolApp::Wm, [Some(&out("pool.v3")), None, Some(&out(taken))]);
        assert_eq!(to("slabs.bundle").unwrap().file_name().unwrap(), &order[..]);
        assert!(to(&order).is_err(), "the slabs go there");
    }

    #[test]
    fn a_cohort_most_of_a_build_has_moved_past_is_stale() {
        assert!(!cohort_is_stale(22_744, 22_757) && !cohort_is_stale(80, 100) && !cohort_is_stale(0, 0));
        assert!(cohort_is_stale(16_816, 22_757) && cohort_is_stale(0, 1));
    }

    #[test]
    fn startup_cohort_mixes_exact_names_and_full_device_digests() {
        let a = Digest32([0xab; 32]);
        let b = Digest32([0xcd; 32]);
        let names = || Ok(vec![("app::main", b), ("app::draw", a), ("app::draw", b)]);
        let list = format!("\n{}\r\n app::main \nremoved\n{}\n", "aB".repeat(32), "cd".repeat(32));
        assert_eq!(startup_symbols(list.as_bytes(), names).unwrap(), [a, b, b]);
        assert!(startup_symbols(b"app::draw", names).is_err());
        let mut order = cohort::encode(&Digest32([7; 32]), 5, &[(4, b), (1, a)]);
        assert_eq!(startup_symbols(&order, || panic!("binary cohort read the name table")).unwrap(), [b, a]);
        order.pop();
        assert!(startup_symbols(&order, names).is_err());
        assert!(startup_symbols(b"RLXCOHO1", names).is_err());
    }

    /// `dho900-img export-cohort` names each file as the device does. Every app finds its own there.
    #[test]
    fn each_app_takes_its_own_cohort_of_an_exported_folder() {
        let dir = std::env::temp_dir().join(format!("jit-prewarm-cohorts-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let id = |n: u8| Digest32([n; 32]);
        let seal = |n| AppSeal { key: AppKey { app_id_digest: id(n), target_triple_digest: id(9), profile_digest: id(8) }, source_seal: id(1), std_digest: id(2), abi: id(3),
            codegen_id: id(4), host_provided_abi: id(5), build_env_digest: id(6), feature_flags: 0, profile_flags: 0 };
        let apps = [(PoolApp::Dso, seal(20)), (PoolApp::Wm, seal(21)), (PoolApp::Child("browser"), seal(22))];
        for (i, (_, seal)) in apps.iter().enumerate() {
            let exported = dir.join(cohort::path(Path::new(""), &seal.key).file_name().unwrap());
            fs::write(exported, cohort::encode(&id(7), 5, &[(i as u32, id(30 + i as u8))])).unwrap();
        }
        for (i, (app, seal)) in apps.iter().enumerate() {
            let bytes = fs::read(cohort_input(Some(&dir), *app, seal, i == 0).unwrap()).unwrap();
            assert_eq!(startup_symbols(&bytes, || panic!("binary cohort read the name table")).unwrap(), [id(30 + i as u8)]);
        }
        assert_eq!(cohort_input(Some(&dir), PoolApp::Child("settings"), &seal(23), false), None);
        // One file is the primary app's.
        let one = dir.join("dso.order");
        fs::write(&one, b"").unwrap();
        assert_eq!(cohort_input(Some(&one), PoolApp::Dso, &seal(20), true), Some(one.clone()));
        assert_eq!(cohort_input(Some(&one), PoolApp::Wm, &seal(21), false), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_a_wm_image_with_mounted_children_builds_their_domains() {
        let wm = find_prewarm_app("wm").unwrap();
        let dso = find_prewarm_app("dso").unwrap();
        assert_eq!(canonical_apps(dso, &[], |_| panic!()).unwrap(), [(PoolApp::Dso, dso)]);
        assert_eq!(canonical_apps(dso, &["wm"], |_| true).unwrap(), [(PoolApp::Dso, dso), (PoolApp::Wm, wm)]);
        // The Rigol package: the Browser and no other child of the WM, or a refusal.
        let browser = find_prewarm_app("browser").unwrap();
        let unified = ["wm", "browser"];
        assert_eq!(canonical_apps(dso, &unified, |_| true).unwrap(),
            [(PoolApp::Dso, dso), (PoolApp::Wm, wm), (PoolApp::Child("browser"), browser)]);
        assert!(canonical_apps(dso, &unified, |path| path != browser.manifest_path).unwrap_err().contains("apps/browser"));
        assert_eq!(canonical_apps(wm, &[], |_| false).unwrap(), [(PoolApp::Wm, wm)]);
        let apps = canonical_apps(wm, &[], |_| true).unwrap();
        let ids: Vec<_> = apps.iter().map(|(app, _)| app.id()).collect();
        assert_eq!(ids[..5], ["wm", "browser", "settings", "codedb", "aichat"]);
        // every shipped child exactly once, the WM's own children among them
        let children: Vec<_> = PoolApp::ALL.into_iter().filter(|a| matches!(a, PoolApp::Child(_))).collect();
        assert_eq!(apps.len(), 1 + children.len());
        for child in &children { assert_eq!(apps.iter().filter(|(app, _)| app == child).count(), 1, "{}", child.id()); }
        for id in ["terminal", "msh", "mail", "calculator", "code", "files", "notes", "write", "splash", "counter"] {
            assert!(ids.contains(&id), "{id}");
        }
        for (app, spec) in &apps[1..] {
            assert_eq!(PoolApp::child(spec.package_name), Some(*app));
            assert_eq!(app.child_spec(), Some(*spec));
            assert_eq!(spec.cargo_flags().is_empty(), spec.cargo_features.is_empty(), "{}", app.id());
        }
        // a sparse WM pack without the browser's sources leaves it out
        let apps = canonical_apps(wm, &[], |path| path != "/src/apps/browser/Cargo.toml").unwrap();
        assert!(apps.iter().all(|(app, _)| app.id() != "browser"));
    }

    #[test]
    fn the_scope_and_the_wm_beside_it_seal_with_one_rigol_table() {
        use MakepadOsTarget::*;
        // The scope's own bridge and the WM's network, codec, input and prewarm seams.
        let rigol = exports(Arm64Llsc);
        assert_eq!(rigol, DHO900_WM_HOST_C_ABI_EXPORTS);
        for export in DHO900_HOST_C_ABI_EXPORTS.iter().chain(X86_WM_HOST_C_ABI_EXPORTS) {
            assert!(rigol.contains(export), "{export:?}");
        }
        assert_eq!(exports(Arm64Lse), APPLE_WM_HOST_C_ABI_EXPORTS);
        assert_eq!(exports(X86_64), X86_WM_HOST_C_ABI_EXPORTS);
    }

    #[test]
    fn target_seal_and_installer_table_bind_guest_inputs() {
        use MakepadOsTarget::*;
        let base = PackIdentity { head: [1; 20], root: [2; 20], idx_trailer: [3; 40] };
        let extra = PackIdentity { head: [4; 20], root: [5; 20], idx_trailer: [6; 40] };
        let mut seals = std::collections::BTreeSet::new();
        for (target, name, table) in [
            (Arm64Llsc, "dso", DHO900_WM_HOST_C_ABI_EXPORTS), (Arm64Lse, "dso", APPLE_WM_HOST_C_ABI_EXPORTS),
            (Arm64Llsc, "wm", DHO900_WM_HOST_C_ABI_EXPORTS), (Arm64Lse, "wm", APPLE_WM_HOST_C_ABI_EXPORTS),
            (X86_64, "wm", X86_WM_HOST_C_ABI_EXPORTS),
        ] {
            let app = find_prewarm_app(name).unwrap();
            assert_eq!(exports(target), table);
            let (arch_id, arch) = if target == X86_64 { (ARCH_X86_64, "x86_64") } else { (ARCH_AARCH64, "aarch64") };
            let mut id = ExtractedJitIdentity {
                pal_version: makepad_os_core::abi::KERNEL_PAL_VERSION, arch_id,
                store_format_version: cache_epoch::STORE_FORMAT_VERSION,
                borrowck_version: relax_compiler::cache::BORROWCK_VERSION,
                front_layout_epoch: cache_epoch::FRONT_LAYOUT_EPOCH,
                cfg_relax: false, vec_words: [1, 0, 2], vec_none_word: 1 << 63,
                relax_front_id: [7; 16], correctness_id: cache_epoch::correctness_id_for_arch(arch),
                pod_layout_hash: [8; 16], std_digest: std_source::DIGEST.into(), rustc_version: String::new(),
                crates: vec![], macro_sets: vec![("extra".into(), 9)], entries: vec![], option_layouts: vec![],
                defined_global_symbols: Default::default(),
            };
            assert!(extract_jit_identity(b"invalid image").is_err());
            assert_eq!(verify_target(&id, target).unwrap(), arch);
            id.std_digest.push('x');
            assert!(verify_target(&id, target).is_err());
            id.std_digest.pop();
            id.pal_version ^= 1;
            assert!(verify_target(&id, target).is_err());
            id.pal_version ^= 1;
            id.store_format_version -= 1;
            assert!(verify_target(&id, target).is_err());
            id.store_format_version = cache_epoch::STORE_FORMAT_VERSION;
            assert!(verify_target(&id, if target == X86_64 { Arm64Lse } else { X86_64 }).is_err());
            id.cfg_relax = true;
            assert!(verify_target(&id, target).is_err());
            id.cfg_relax = false;
            let abi = HostAbiDescriptor {
                pal_version: id.pal_version, provided_bindings: vec![("provider".into(), 11)],
                host_c_abi_exports: [SHIM_HOST_C_ABI_EXPORTS, table].concat(),
            };
            let mut symbols = std::collections::BTreeSet::new();
            add_runtime_exports(&mut symbols, &abi);
            for entry in ["environ", "__sF", "mkp_hwenc_caps", "mkp_hwenc_surface_size", "mkp_input_inject",
                "mkp_hwenc_submit_surface_at_rate", "mkp_hwenc_finish_surface", "mkp_hwenc_surface_idle"] {
                assert!(symbols.contains(entry), "{name} lacks {entry}");
            }
            for entry in DHO900_RUNTIME_EXPORTS {
                assert_eq!(symbols.contains(entry), target == Arm64Llsc);
            }
            assert!(!symbols.contains("snd_mixer_open"));
            let commercial = (name == "dso").then_some(extra);
            let m = manifest(&id, arch, &abi, target, app, SourcePacks { base, commercial, apps: None });
            assert!(seals.insert(m.to_bytes()));
            assert_eq!(m.flags, 0);
            assert_eq!(m.app_id_hash, hash_app_id(&format!("makepad-{name}")));
            assert_eq!(m.relax_front_id, id.relax_front_id);
            assert_eq!(m.relax_codegen_id, codegen_id::id_for_target(id.correctness_id, false, target.tag(),
                std_source::DIGEST, &[("extra", 9)]).to_le_bytes());
            let dir = std::env::temp_dir().join(format!("jit-prewarm-table-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            let scratch = crate::Scratch(dir);
            let seal = "ab".repeat(32);
            let root = scratch.0.join("codedb").join(&seal).join("root");
            fs::create_dir_all(root.parent().unwrap()).unwrap();
            fs::write(&root, b"root").unwrap();
            let bytes = pack_codedb(&scratch.0, &[root]).unwrap();
            let db = CodeDb::open(bytes).unwrap();
            assert_eq!(db.len(), 1);
            assert_eq!(db.get(&format!("/cache/codedb/{seal}/root")), Some(b"root".as_slice()));
            assert!(pack_codedb(&scratch.0, &[scratch.0.join("code/selector.bin")]).is_err());
        }
    }

    /// The app's code as the installer writes it is a whole pool to a reader that shares no code
    /// with its writer: the installers' and the loader's.
    #[test]
    fn the_code_pool_of_an_install_checks_out_in_its_store() {
        use makepad_os_core::{jit_cache_pack::{export_archive, install, Install, InstallOutcome, ARCHIVE_MAGIC},
            mkpos_img::{inspect_pool_store, seed_codedb_store, PoolState}, store::{workspace_len, Store, STORE_BLOCK_SIZE}};
        use relax_compiler::cache::pool_app::ReleaseArchive;
        use relax_compiler::{cfg::CfgSet, codegen_id::TargetKeyOverride, program::Program, tcx::Tcx};
        let dir = std::env::temp_dir().join(format!("jit-prewarm-pool-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let scratch = crate::Scratch(dir);
        let (source, pool) = (scratch.0.join("app.rs"), scratch.0.join("code"));
        let out = scratch.0.join("out");
        fs::create_dir(&out).unwrap();
        let generated = out.join("generated.txt");
        fs::write(&generated, b"recorded input").unwrap();
        let body = r#"#![no_std] pub struct Token;
            pub const INPUT: &str = include_str!(concat!(env!("OUT_DIR"), "/generated.txt"));
            #[inline(never)] fn leaf(x: u64) -> (u64, &'static [u8; 8]) { (x^7, b"constant") }
            pub fn main(){let _x=leaf(9);}"#;
        fs::write(&source, body).unwrap();
        let terminal = scratch.0.join("terminal.rs");
        fs::write(&terminal, r#"#![no_std]
            #[inline(never)] fn mask(x: u64) -> (u64, &'static [u8; 8]) { (x&1, b"constant") }
            pub fn main(){let _x=mask(9);}"#).unwrap();
        // This host's architecture, so that the archive also links here.
        let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Lse };
        let mut session = Session::default();
        target.configure(&mut session.options);
        let session = Arc::new(session);
        let keys = TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let load_app = |name, path: &Path| {
            use relax_compiler::crates::{CrateEnv, CrateNode};
            let mut prog = Program::new(&session);
            let cfg = CfgSet::host(&session, &[]);
            let root = path.to_str().unwrap();
            let env = CrateEnv::new(&CrateNode {
                name, root, edition: 2021, version: "1", registry: false, host: false, proc_macro: false,
                bin: true, harness: false, features: &[], cfg: &cfg.set, deps: &[],
                env: &[("MODE".into(), "embedded".into()), ("EMPTY".into(), String::new()),
                    ("OUT_DIR".into(), out.to_str().unwrap().into())],
            }, &[], &[]).unwrap();
            prog.set_crate_env(relax_compiler::preload::crate_key(name, root, &cfg), Arc::new(env));
            prog.load_crate(name, root, 2021, cfg, vec![]).unwrap();
            let mut tcx = Tcx::new();
            tcx.collect(&prog);
            let mut loaded = target.snapshot_session(prog, tcx, 0, 0).unwrap();
            loaded.unit.retired = true;
            loaded
        };
        let manifest = JitBootManifest {
            magic: JIT_MANIFEST_MAGIC, version: JIT_MANIFEST_VERSION, flags: 0, app_id_hash: 0, target_tag_hash: 0,
            relax_codegen_id: 11u128.to_le_bytes(), relax_front_id: 12u128.to_le_bytes(), git_head_oid: [1; 20], git_root_tree_oid: [2; 20],
            overlay_diff_sha256: [3; 32], provided_host_abi_sha256: [4; 32], codegen_opts_hash: codegen_opts_hash(false),
            startup_slot_count: 0, last_cold_compile_ms: 0, last_warm_load_ms: 0, crc32: 0,
        };
        let packs = SourcePacks { base: PackIdentity { head: [1; 20], root: [2; 20], idx_trailer: [3; 40] }, commercial: None, apps: None };
        let seal = receiver_app_seal(&manifest, PoolApp::Wm, target, packs, &[], std_source::DIGEST, [5; 32]).unwrap();
        assert!(receiver_app_seal(&manifest, PoolApp::Dso, target, packs, &[], std_source::DIGEST, [5; 32]).is_err(), "no commercial pack for the scope");
        let child = PoolApp::child("makepad-app-terminal").unwrap();
        let partition = PoolTarget::parse(target.tag()).unwrap();
        let child_seal = receiver_app_seal(&manifest, child, target, packs, &[], std_source::DIGEST, [5; 32]).unwrap();
        assert_eq!(child_seal, child.child_seal(partition, &seal).unwrap());
        // The shipping profile uses Schema 3. Prove the installer emits an
        // ordered startup prefix and imports it into a fresh store on boot 1.
        let check_release_archive = {
            use makepad_os_core::{
                jit_cache_pack::wire_sha,
                pool_wire::{blocks::decode_blocks, fast::{FastRows, FastStartupFn},
                    image::{ColdDigest, ImageHead, ImageLaunch, ImageSection, MetaBlock, OPT_BASELINE_O3_COMPLETE},
                    page::Catalog, frame::{PackLayout, PackTables}, index::PackEntry, record::startup::Body, v3},
            };
            use relax_compiler::cache::pool_pack::WireSha;
            let release = scratch.0.join("release");
            fs::create_dir(&release).unwrap();
            let path = release.join("wm.txt");
            let source = release.join("app.rs");
            fs::write(&source, r#"#![no_std]
                #[inline(never)] fn first(x: u64) -> u64 { x^9 }
                #[cold] #[inline(never)] fn second(x: u64) -> u64 { x&3 }
                #[inline(never)] fn leaf(x: u64) -> (u64, &'static [u8; 8]) { (x^7, b"constant") }
                pub fn main(){let _x=leaf(first(second(9)));}"#).unwrap();
            let mut observed = load_app("app", &source);
            let probe = target.prepare_target_pool(&mut observed, &Default::default(), release.join("probe"), seal, &Default::default(), &[]).unwrap();
            let names = probe.startup_names().unwrap();
            let symbol = |suffix: &str| *names.iter().find(|(s, _)| s.rsplit("::").next() == Some(suffix)).unwrap();
            let (_, leaf) = symbol("leaf");
            let (main_name, main) = symbol("main");
            let hex = leaf.0.iter().map(|b| format!("{b:02x}")).collect::<String>();
            fs::write(&path, format!("{hex}\n{main_name}\nremoved\n{hex}\n")).unwrap();
            assert_eq!(startup_symbols(&fs::read(&path).unwrap(), || probe.startup_names()).unwrap(), [leaf, main, leaf]);
            let (_, first) = symbol("first");
            // Pack 0 places compulsory launch roots before the observed cohort, and what those
            // call after it. The export names the resulting physical winners, once each.
            let physical = [main, leaf, first];
            assert_eq!(cohort_input(Some(&release), PoolApp::Wm, &seal, true).as_ref(), Some(&path));
            assert!(cohort_input(Some(&path), child, &child_seal, false).is_none());
            assert!(cohort_input(Some(&release), child, &child_seal, false).is_none());
            let device = cohort::path(&release, &child_seal.key);
            fs::create_dir(device.parent().unwrap()).unwrap();
            fs::write(&device, cohort::encode(&Digest32([8; 32]), 3, &[(2, leaf)])).unwrap();
            assert_eq!(cohort_input(device.parent(), child, &child_seal, false).as_ref(), Some(&device));
            // An export names the startup set even without a recorded prefix.
            let plain = release.join("plain");
            fs::create_dir(&plain).unwrap();
            let mut initial = load_app("app", &source);
            let fresh = plain.join("code");
            publish_app(target, (&mut initial, &Default::default()), plain.join("rows"), &fresh, seal, &Default::default(), (PoolApp::Wm, "makepad-app-wm", &[]), None, true).unwrap();
            let initial_order = plain.join("wm.order");
            write_archive(&fresh, target, &plain.join("pool.v3"), &[(seal, initial_order.clone())]).unwrap();
            let sealed = cohort::decode_symbols(&fs::read(initial_order).unwrap()).unwrap();
            assert!(sealed[0] == main && sealed.len() == 3 && sealed.contains(&leaf) && sealed.contains(&first), "main and what it calls, not the cold body");
            let code = release.join("code");
            let mut app = load_app("app", &source);
            publish_app(target, (&mut app, &Default::default()), release.join("rows"), &code, seal, &Default::default(), (PoolApp::Wm, "makepad-app-wm", &[]), Some(&path), true).unwrap();
            let verify_sealed = move |page: &PageEntry, bytes: &[u8], pack: &[u8], binary: &[u8]| {
                let head = ImageHead::open(bytes, page, &WireSha).unwrap();
                assert_ne!(head.optional & OPT_BASELINE_O3_COMPLETE, 0);
                assert_eq!(binary, cohort::encode(&cohort::identity(page), head.total_syms(), &[(0, main), (1, leaf), (2, first)]));
                let section = |s| {
                    let r = head.range(s);
                    &bytes[r.start as usize..r.end as usize]
                };
                let launch = ImageLaunch::decode(section(ImageSection::FastLaunch)).unwrap();
                assert_eq!(launch.head.seal, seal);
                assert_eq!(launch.head.mapped_o1, 1, "the intentional cold exclusion stays at O1");
                assert_eq!(launch.head.startup_slot_count, 3);
                let digests = FastRows::<ColdDigest>::decode(section(ImageSection::FastColdDigests)).unwrap();
                assert_eq!([0, 1, 2].map(|i| digests.get(i).unwrap().sym), physical);
                assert!((4..digests.len()).all(|i| digests.get(i - 1).unwrap().sym < digests.get(i).unwrap().sym));
                let meta = decode_blocks(section(ImageSection::FastColdMeta)).unwrap();
                let meta = MetaBlock::new(&meta).unwrap();
                let end = meta.rows().take(3).map(|m| m.proof_off + u64::from(m.proof_len)).max().unwrap();
                assert!(meta.rows().skip(3).all(|m| m.pack_idx == 1 && m.proof_off >= end));
                let startup = FastRows::<FastStartupFn>::decode(section(ImageSection::FastStartupFns)).unwrap();
                assert_eq!(launch.pack_heads.get(0).unwrap(), relax_compiler::cache::pool_pack::digest(&pack[..PackLayout::HEAD_LEN]));
                let layout = PackLayout::parse(&pack[..PackLayout::HEAD_LEN], pack.len() as u64).unwrap();
                let (a, b) = layout.tables_range();
                let tables = PackTables::parse(&layout, &pack[a as usize..b as usize], &WireSha).unwrap();
                assert_eq!(tables.record_count(), 3);
                let mut raw = Vec::new();
                for frame in tables.frames() {
                    let at = raw.len();
                    raw.resize(at + frame.raw_len as usize, 0);
                    let stored = &pack[frame.stored_off as usize..(frame.stored_off + frame.stored_len) as usize];
                    tables.decode_frame(frame.frame_id, stored, &WireSha, &mut raw[at..]).unwrap();
                }
                for i in 0..3 {
                    let row = startup.get(i).unwrap();
                    assert_eq!((row.slot_id, row.pack_idx), (i as u32, 0));
                    let record = tables.record(i as u64).unwrap();
                    assert_eq!(record.id, row.object_id);
                    let bytes = &raw[record.stream_off as usize..(record.stream_off + record.len) as usize];
                    let body = Body::decode(bytes, row.slot_id, row.object_id, launch.head.sealed_inputs, partition.arch(), head.total_syms()).unwrap();
                    assert_eq!(body.row.sym, digests.get(i).unwrap().sym);
                    assert_eq!(body.row.pack_idx, 1);
                }
            };
            {
                use makepad_os_core::pool_wire::{PoolFile, PoolFileKind};
                let reader = relax_compiler::store::desktop_pool(&code).unwrap();
                let lease = reader.pin_generation().unwrap().unwrap();
                let tuple = lease.selector().current;
                let root = relax_compiler::cache::pool_pack::read_root(&*reader, &lease, tuple, &NeverCancel).unwrap();
                let catalog = Catalog::decode(&root, tuple, &WireSha).unwrap();
                let page = catalog.pages().next().unwrap().unwrap();
                let first = catalog.page_packs(&page).next().unwrap().unwrap();
                assert_eq!(first.pack_flags, PackEntry::STARTUP);
                let map = |kind, id| reader.map_file(&lease, PoolFile { kind, id }).unwrap().unwrap();
                let bytes = map(PoolFileKind::Index, page.file);
                let pack = map(PoolFileKind::Pack, first.pack_id);
                let extract = |text| export_cohort(&*reader, &lease, &page, &seal, text).unwrap();
                verify_sealed(&page, bytes.as_ref().as_ref(), pack.as_ref().as_ref(), &extract(false));
                assert_eq!(startup_symbols(&extract(true), || Ok(Vec::new())).unwrap(), physical);
            }
            move || {
                let archive = release.join("pool.v3");
                let order = release.join("wm.order");
                let text = release.join("export.txt");
                write_archive(&code, target, &archive, &[(seal, order.clone()), (seal, text.clone())]).unwrap();
                assert_eq!(cohort_input(Some(&release), PoolApp::Wm, &seal, true).as_ref(), Some(&order));
                assert_eq!(startup_symbols(&fs::read(&text).unwrap(), || Ok(Vec::new())).unwrap(), physical);
                assert_eq!(cohort::load_symbols(&order), physical);
                let data = fs::read(&archive).unwrap();
                let model = v3::Archive::open(&data[..], None, wire_sha).unwrap().check().unwrap();
                let [app] = &model.apps[..] else { panic!() };
                let startup: Vec<_> = app.startup.iter().map(|&f| {
                    model.strings[model.functions[f as usize].name as usize].rsplit("::").next().unwrap()
                }).collect();
                assert_eq!(startup, ["main", "leaf", "first"], "the recorded startup set comes first, in its order");
                let mut disk = vec![0; BLOCKS * STORE_BLOCK_SIZE];
                let mut work = vec![0; workspace_len(BLOCKS as u64)];
                let mut store = Store::format(disk.as_mut_slice(), &mut work).unwrap();
                let mut bounce = vec![0; STORE_BLOCK_SIZE];
                let outcome = install(&mut store, &data[..], Install::new(partition), &mut bounce, &NeverCancel).unwrap();
                assert!(matches!(outcome, InstallOutcome::Committed { .. }));
            }
        };
        let mut fresh = load_app("app", &source);
        let (generation, mut files) = publish_app(target, (&mut fresh, &Default::default()), scratch.0.join("pool-rows"), &pool, seal, &Default::default(), (PoolApp::Wm, "makepad-app-wm", &[]), None, true).unwrap();
        let archive = scratch.0.join("pool.v3");
        write_archive(&pool, target, &archive, &[]).unwrap();
        let wm_archive = fs::read(&archive).unwrap();
        assert!(wm_archive.starts_with(&ARCHIVE_MAGIC));
        const BLOCKS: usize = 1024;
        let (mut disk, mut work) = (vec![0; BLOCKS * STORE_BLOCK_SIZE], vec![0; workspace_len(BLOCKS as u64)]);
        seed_codedb_store(&mut disk, &CodeDb::open(pack_codedb(&scratch.0, &files).unwrap()).unwrap()).unwrap();
        let mut store = Store::mount(disk.as_mut_slice(), &mut work).unwrap();
        let mut bounce = vec![0; STORE_BLOCK_SIZE];
        let how = Install::new(partition);
        let InstallOutcome::Committed { selector: first, .. } = install(&mut store, &wm_archive[..], how, &mut bounce, &NeverCancel).unwrap() else { panic!() };
        let PoolState::Warm { current, previous } = inspect_pool_store(&mut store, target.tag(), "wm").unwrap() else { panic!("no archive") };
        assert!(previous.is_none(), "the install is the store's first archive");
        assert_eq!(current.app.map(|app| app.seal), Some(seal), "the install carries the canonical app");
        assert_eq!((current.tuple, current.apps), (first.current, 1));
        assert!(inspect_pool_store(&mut store, target.tag(), child.id()).is_err(), "no app to boot in it");
        // The child's own function enters the startup closure through
        // its main. The synthetic WM dependency stays cold.
        let mut domain = load_app("makepad_app_terminal", &terminal);
        let (next, child_files) = publish_app(target, (&mut domain, &Default::default()), scratch.0.join("pool-rows"), &pool, child_seal, &Default::default(), (child, "makepad-app-terminal", &[]), None, true).unwrap();
        files.extend(child_files);
        assert!(next > generation);
        let reader = relax_compiler::store::desktop_pool(&pool).unwrap();
        write_archive(&pool, target, &archive, &[]).unwrap();
        let data = fs::read(&archive).unwrap();
        let info = inspect_archive(&data[..], partition, None, &mut bounce, &NeverCancel).unwrap();
        assert!(install(&mut store, &data[..data.len() - 1], how, &mut bounce, &NeverCancel).is_err(), "a cut archive");
        for at in (0..data.len()).step_by(data.len() / 97) {
            let mut altered = data.clone();
            altered[at] ^= 1;
            assert!(install(&mut store, &altered[..], how, &mut bounce, &NeverCancel).is_err(), "byte {at}");
        }
        let signed = Install { trusted: Some(info.root()), ..how };
        assert!(install(&mut store, &wm_archive[..], signed, &mut bounce, &NeverCancel).is_err(), "a whole archive other than the signed one");
        let PoolState::Warm { current, .. } = inspect_pool_store(&mut store, target.tag(), "wm").unwrap() else { panic!() };
        assert_eq!((current.apps, current.tuple), (1, first.current), "a refused archive cannot advance the selector");
        let InstallOutcome::Committed { selector, .. } = install(&mut store, &data[..], signed, &mut bounce, &NeverCancel).unwrap() else { panic!() };
        assert_eq!(selector.previous, Some(first.current));
        for (app, expected) in [(PoolApp::Wm, seal), (child, child_seal)] {
            let PoolState::Warm { current, .. } = inspect_pool_store(&mut store, target.tag(), app.id()).unwrap() else { panic!() };
            assert_eq!(current.apps, 2);
            assert_eq!(current.app.unwrap().seal, expected);
        }
        assert!(matches!(install(&mut store, &data[..], how, &mut bounce, &NeverCancel).unwrap(), InstallOutcome::AlreadySelected { .. }));
        let (_, stored) = export_archive(&mut store, partition, &mut bounce, &NeverCancel).unwrap().unwrap();
        assert!(stored == data, "the store holds the archive as it was written");
        // The loader reads the installed bytes under the signed root, and links both apps from them.
        assert!(ReleaseArchive::open(Arc::new(Stored(stored.clone())), Some(&Digest32([1; 32]))).is_err());
        let opened = ReleaseArchive::open(Arc::new(Stored(stored)), Some(&info.root())).unwrap();
        for expected in [seal, child_seal] {
            use relax_compiler::{cache::pool_runtime::AppFactEnv, jit::{pool_link::{launch_archive, PoolHost, PoolLinkRequest}, PoolDemandRequest}};
            assert_eq!(opened.app_state(&expected.key.app_id_digest).unwrap().unwrap().0, Some(expected));
            let abi = codegen_id::pool_abi().0;
            let host = PoolHost::for_receiver(&expected, abi, target.pool_features(), &[]).unwrap();
            let facts = Arc::new(AppFactEnv::new(&expected, abi).unwrap());
            let source = makepad_os_core::pool_wire::SourceFence { sequence: 1, seal: expected.source_seal };
            let request = PoolLinkRequest { session: &session, seal: expected, source, current: Arc::new(std::sync::RwLock::new(source)),
                dispatch_abi: abi, routes_allocator: false, host: &host, facts: &*facts, callbacks: &[], workers: 1, cancel: &NeverCancel, slabs: None };
            let demand = || PoolDemandRequest { facts: facts.clone(), abi_flags: target.pool_features(), reach: Default::default(), cancel: Arc::default() };
            let (mut linked, ()) = launch_archive(&opened, &request, demand(), || Ok(()), || true).unwrap();
            linked.unit.retired = true;
            let foreign = PoolLinkRequest { seal: AppSeal { codegen_id: Digest32([0xee; 32]), ..expected }, current: request.current.clone(), ..request };
            assert!(launch_archive(&opened, &foreign, demand(), || Ok(()), || true).is_err(), "another resident's archive");
        }
        // Both apps prelinked, as `--out-slabs` bundles them, for this archive alone.
        let dir = scratch.0.join("slabs");
        fs::create_dir(&dir).unwrap();
        let apps: Vec<_> = [(PoolApp::Wm, seal), (child, child_seal)].into_iter().map(|(app, seal)| {
            let root = files.iter().find(|f| f.ends_with("root") && f.starts_with(codedb::DirectoryStore::partition(&scratch.0, &seal).unwrap()));
            (app, seal, root.unwrap().clone())
        }).collect();
        // As `emit` does: the target's keys end with its scope, and nothing else sets them.
        codegen_id::set_target_key_override(old);
        {
            let scope = front::TargetScope::enter(&session, target, &manifest).unwrap();
            assert_eq!(write_release(&scope, target, &pool, &archive, &[], &apps, Some(&dir)).unwrap().root(), info.root());
        }
        assert!(fs::read(&archive).unwrap() == data, "the same pool gives the same archive");
        let slabs = SlabsBundle::open(fs::read(dir.join(SLABS_BUNDLE)).unwrap()).unwrap();
        assert_eq!(slabs.files().iter().filter(|(key, _)| key.contains("/launch-")).count(), 2);
        slabs.check_archive(&info).unwrap();
        slabs.install(&mut store).unwrap();
        let both = CodeDb::open(pack_codedb(&scratch.0, &files).unwrap()).unwrap();
        let installed = scratch.0.join("installed");
        fs::remove_file(&generated).unwrap();
        for (key, bytes) in both.files() {
            assert!(key.ends_with("/root") || key.ends_with(".meta"));
            let path = installed.join(key.strip_prefix("/cache/").unwrap());
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        for (expected, name) in [(seal, "app"), (child_seal, "makepad_app_terminal")] {
            let source = makepad_os_core::pool_wire::SourceFence { sequence: reader.source_sequence() + 1, seal: expected.source_seal };
            let dir = codedb::DirectoryStore::partition(&installed, &expected).unwrap();
            let store = || codedb::DirectoryStore::new(&dir, Arc::new(std::sync::RwLock::new(source)));
            let open = |sealed| codedb::DemandFront::open(sealed, &session, Arc::default());
            assert!(open(Arc::new(codedb::SealedStore::new(store(), expected, source))).is_err(), "strict generation fence");
            let sealed = Arc::new(codedb::SealedStore::receiver(store(), expected, source));
            let front = open(sealed.clone()).unwrap();
            assert_eq!(front.reader().root().source_sequence, source.sequence);
            assert!(vfs::read(&generated).is_err());
            let build_root = scratch.0.to_str().unwrap();
            let mut damaged = front.reader().root().clone();
            damaged.environments[0].as_mut().unwrap().generated.values_mut().next().unwrap().clear();
            assert_eq!(sealed.hold_embedded_outputs(&damaged, build_root), Err(codedb::Error::BadChecksum));
            assert!(sealed.hold_embedded_outputs(front.reader().root(), installed.to_str().unwrap()).is_err());
            sealed.hold_embedded_outputs(front.reader().root(), build_root).unwrap();
            assert_eq!(vfs::read(&generated).unwrap(), b"recorded input");
            let meta = front.reader().crate_meta(0).unwrap();
            assert_eq!(meta.crate_name, name);
            if expected == seal {
                use relax_compiler::{program::{DefId, DefKind}, types::{RegionArgsId, TyKind}};
                let token = |p: &Program, t: &Tcx| {
                    let id = p.defs.iter().position(|d| d.kind == DefKind::Struct).unwrap();
                    let ty = t.tys.intern(TyKind::Adt(DefId(id as u32), t.tys.mk_list(&[]), RegionArgsId::EMPTY));
                    relax_compiler::stable::type_hash(p, t, ty)
                };
                let hash = token(&fresh.unit.prog, &fresh.unit.tcx);
                let node = fresh.unit.prog.crates[0].node().unwrap();
                assert_ne!(node, 0);
                let leaf = DefId(*meta.definitions.iter().find(|(_, d)| d.name == "leaf").unwrap().0);
                let base = front.program.definition(leaf).unwrap().unwrap().file;
                let edit = codedb::SourceEdit { base, bytes: Arc::from(body.replace("x^7", "x^9").as_bytes()) };
                for update in [None, Some(&edit)] {
                    let prepared = front.prepare(leaf, update, &std::sync::atomic::AtomicBool::new(false)).unwrap();
                    let env = prepared.program().crates[0].env().unwrap();
                    assert_eq!(env.node(), node);
                    assert_eq!(env.get("EMPTY"), Some(""));
                    assert_eq!(env.get("MODE"), Some("embedded"));
                    assert_eq!(token(prepared.program(), prepared.types()), hash);
                }
                eprintln!("CodeDB installed, demanded and edited Token TypeId={hash:032x}");
                // A valid frame checksum cannot substitute for a matching
                // measured variable or the original graph identity.
                for change_node in [false, true] {
                    let mut changed = front.reader().root().clone();
                    let saved = changed.environments[0].as_mut().unwrap();
                    if change_node { saved.node ^= 1; } else { saved.env_vars[0].1.push('!'); }
                    fs::write(dir.join("root"), changed.encode().unwrap()).unwrap();
                    assert!(open(Arc::new(codedb::SealedStore::receiver(store(), expected, source))).is_err());
                }
            }
        }
        assert!(vfs::read(&generated).is_err(), "generation released its temporary inputs");
        let key = makepad_os_core::jit_cache_pack::archive_key(&selector.current);
        store.put_kv(key.as_bytes(), &data[..data.len() - 1]).unwrap();
        assert!(inspect_pool_store(&mut store, target.tag(), "wm").is_err(), "a cut file");
        check_release_archive();
    }
}
