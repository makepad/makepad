//! The install uses the resident JIT's target identity and boot crate order.
//! Registering this metadata is process-wide. No target addresses are called.
use crate::{front, sources, Job};
use dho900_img::lz4_pack;
use makepad_os_core::{
    jit_cache_pack::{export_v2, is_warm_key, ArchiveError, ArchiveSink, JitCache, TableWriter, CODEDB_DIR, V2_DEFAULT_CHUNK},
    jit_identity::{extract_jit_identity, ExtractedJitIdentity, ARCH_AARCH64, ARCH_X86_64},
    jit_manifest::*,
    jit_prewarm::{O3RuntimeTuning, PrewarmAppSpec},
    lz4_boot::{elf_merkle_sha256, is_mkplz4},
    ota::MAX_JIT_IMAGE_BYTES,
    pool_wire::{page::{Catalog, PageEntry, PageKind}, recipe::AppSeal, Digest32, NeverCancel, PoolLease, PoolReader},
};
use relax_compiler::{
    cache_epoch, codedb, codegen_id, jit::{cache_target::MakepadOsTarget, pool_demand::cohort},
    provided::{self, TargetProvidedSpec}, std_source, unitgraph, vfs, Session,
};
use std::{fs, io::{BufWriter, Write}, path::{Path, PathBuf}, sync::Arc};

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

// Keep the seal's ABI descriptor identical to the resident's. The set
// of names available through dlsym also includes dynamic registrations.
fn add_runtime_exports(symbols: &mut std::collections::BTreeSet<String>, abi: &HostAbiDescriptor) {
    symbols.extend(abi.host_c_abi_exports.iter().map(|(name, _)| name.to_string()));
    // os/std_shim/src/unwind.rs handles these data objects separately.
    symbols.extend(["environ".to_owned(), "__sF".to_owned()]);
    // dho900_bridge::init registers these alongside the panel functions.
    if symbols.contains("__mkp_dho900_configure") {
        symbols.extend(["__mkp_dho900_boot_flags".to_owned(), "__mkp_dho900_recover".to_owned()]);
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
    -> Result<relax_compiler::serve::Session, String> {
    use relax_compiler::{cache, cfg::CfgSet, crates, macro_reg, srchash::SrcPkg, tcx::Tcx};
    let unify = provided::unify_groups(None);
    let mut graph = if let Some(child) = PoolApp::child(package).and_then(PoolApp::child_spec) {
        // Match the domain host's standalone feature selection.
        let mut flags = child.cargo_flags();
        flags.extend(["--bin".into(), package.to_string(), "--offline".into()]);
        let units = unitgraph::unit_graph(session, "/src", package, &flags, false, &unify)?;
        for u in &units.unified {
            for feature in &u.features {
                if let Some(why) = provided::non_additive_use(&u.dir, feature) {
                    return Err(format!("{}: host feature {feature} changes the child build ({why})", u.name));
                }
            }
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
    target.snapshot_session(prog, tcx, core, root as u32)
}

/// Publish every app before pinning the generation for export.
pub fn emit(job: &Job<'_>, session: &Arc<Session>, cache_dir: &Path, scratch: &Path, out: &Path, out_codedb: Option<&Path>)
    -> Result<String, String> {
    let inputs = &job.inputs;
    let receipt = job.qualification.map(|path| {
        let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        ReleaseQualification::decode(&bytes).map_err(|e| format!("--qualification: {e}"))
    }).transpose()?;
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
    let mut exports = Vec::new();
    unitgraph::register_script_answer(&PLATFORM);
    {
        let _scope = front::TargetScope::enter(session, job.target, &manifest)?;
        relax_compiler::diag::enable();
        // Publish each checked app into the same pool before packing its selector.
        for (app, spec) in apps {
            let canonical = receiver_app_seal(&manifest, app, job.target, packs, &session.options.cfgs, &id.std_digest, binary).and_then(|seal| {
                let dir = scratch.join(app.id());
                relax_compiler::pack::ensure_private_dir(&dir)?;
                let mut fresh = load(session, job.target, spec.package_name, &providers, &dir)?;
                let cohort = cohort_input(startup, app, &seal, spec == inputs.app);
                let (generation, files) = publish_app(job.target, &mut fresh, cache_dir.join("pool-rows"), &pool, seal, &symbols, (app, spec.package_name), cohort.as_deref())?;
                Ok((generation, files, seal))
            });
            // Macro producer indices belong to one Cargo unit graph. Retire
            // its JIT host before the next app replaces the registration.
            relax_compiler::pmhost::free_world();
            if relax_compiler::pmhost::world_alive() { return Err("proc macro host still in use after prewarm".into()); }
            match canonical {
                Ok((generation, files, seal)) => {
                    if let Some(path) = job.export_cohort.filter(|p| spec == inputs.app || p.is_dir()) {
                        let dest = if path.is_dir() { path.join(format!("{}.order", app.id())) } else { path.to_owned() };
                        let dest = crate::output(&dest)?;
                        if dest == crate::output(job.out)? || Some(&dest) == job.out_codedb.map(crate::output).transpose()?.as_ref() {
                            return Err("--export-cohort requires a separate file".into());
                        }
                        exports.push((seal, dest));
                    }
                    databases.extend(files);
                    published.push(app.id());
                    println!("MKPPOOL02 {} {}: canonical app in generation {generation}", job.target.tag(), app.id());
                }
                Err(why) if inputs.strict || spec == inputs.app => return Err(format!("canonical PoolV2 app {}: {why}", app.id())),
                Err(why) => eprintln!("jit-prewarm: warning: {} boots cold ({why})", app.id()),
            }
        }
    }
    write_pool(&pool, receipt.as_slice(), out, &exports)?;
    if let Some(path) = out_codedb {
        fs::write(path, pack_codedb(scratch, &databases)?).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(format!("MKPJCP02 code pool for {}", published.join(", ")))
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

/// An app's own paths: its crate's functions and trait impls on its types.
fn app_owned(krate: &str) -> impl Fn(&str) -> bool + '_ {
    move |name| {
        let path = name.trim_start_matches(['<', '&']).trim_start_matches("mut ");
        path.strip_prefix(krate).is_some_and(|rest| rest.starts_with("::"))
    }
}

/// Formatting, panic and test machinery links on demand even where app code calls it.
fn cold_path(name: &str) -> bool {
    ["core::fmt", "alloc::fmt", "std::fmt", "panicking", "backtrace", "::tests::", "::test::"].iter().any(|p| name.contains(p))
}

/// Three quarters of the code budget of the smallest board each partition
/// ships to: the RK3399 scope (4 GiB, flash storage) for LL/SC, else 8 GiB.
fn pack0_budget(target: MakepadOsTarget) -> u64 {
    let board = match target {
        MakepadOsTarget::Arm64Llsc => O3RuntimeTuning::for_machine(6, 4 << 30, true),
        MakepadOsTarget::Arm64Lse | MakepadOsTarget::X86_64 => O3RuntimeTuning::for_machine(4, 8 << 30, false),
    };
    board.max_code_bytes / 4 * 3
}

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

/// Publishes the closed app of `loaded` into the pool at `root` as one canonical PoolV2 record. The
/// desktop publisher's fence is its own source clock: the resident fences with the device's.
fn publish_app(target: MakepadOsTarget, loaded: &mut relax_compiler::serve::Session, scratch: PathBuf, root: &Path, seal: AppSeal,
    symbols: &std::collections::BTreeSet<String>, (app, package): (PoolApp, &str), cohort: Option<&Path>) -> Result<(u64, Vec<PathBuf>), String> {
    use makepad_os_core::pool_wire::SourceFence;
    use relax_compiler::cache::pool_publish::{PublishRequest, Publication};
    let mut pool = target.prepare_target_pool(loaded, scratch, seal, symbols, optional_imports(app))?;
    pool.mark_prewarmed();
    if let Some(path) = cohort {
        let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let ids = startup_symbols(&bytes, || pool.startup_names()).map_err(|e| format!("{}: {e}", path.display()))?;
        pool.set_startup_cohort(&ids)?;
    }
    // A fresh flash links the app's interactive closure before its first frame, the WM's and
    // each child's alike: a child links the rest on its demand and in its background tail.
    let krate = package.replace('-', "_");
    let budget = pack0_budget(target);
    let c = pool.promote_app_closure(app_owned(&krate), cold_path, budget)?;
    println!("MKPPACK0 {} {}: {} startup slots, {} code bytes of {budget} (+{} {krate} functions, +{} callees, {} over budget)",
        target.tag(), app.id(), c.slots, c.bytes, c.roots, c.callees, c.over_budget);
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

struct PoolFile(BufWriter<fs::File>);

impl ArchiveSink for PoolFile {
    fn write(&mut self, bytes: &[u8]) -> Result<(), ArchiveError> {
        self.0.write_all(bytes).map_err(|_| ArchiveError::Io)
    }
}

// Export the actual physical winners, including any alias resolution and child prelink.
// Only an explicit export reads these sections back from the pinned generation.
fn export_cohort<R: PoolReader>(reader: &R, lease: &R::Lease, page: &PageEntry, seal: &AppSeal, exported: &PageEntry, text: bool)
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
    if launch.head.seal != *seal || page.seal != exported.seal { return Err(WireError::Invalid { field: "export seal" }.into()); }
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
    if !text { return Ok(cohort::encode(&cohort::identity(exported), head.total_syms(), &order)); }
    let mut out = Vec::new();
    for (_, id) in order {
        for b in id.0 { write!(out, "{b:02x}").unwrap(); }
        out.push(b'\n');
    }
    Ok(out)
}

fn write_pool(root: &Path, receipts: &[ReleaseQualification], out: &Path, exports: &[(AppSeal, PathBuf)]) -> Result<(), String> {
    use makepad_os_core::jit_cache_pack::{ArchiveSource, V2Reader};
    use relax_compiler::cache::pool_pack::{read_root, WireSha};
    let reader = relax_compiler::store::desktop_pool(root)?;
    let lease = reader.pin_generation().map_err(|e| e.to_string())?.ok_or("no selected PoolV2 generation")?;
    let sink = PoolFile(BufWriter::new(fs::File::create(out).map_err(|e| format!("{}: {e}", out.display()))?));
    let mut sink = export_v2(&*reader, &lease, lease.selector().current, receipts, V2_DEFAULT_CHUNK, sink, &NeverCancel)
        .map_err(|e| format!("export MKPJCP02: {e}"))?;
    sink.0.flush().map_err(|e| format!("{}: {e}", out.display()))?;
    if exports.is_empty() { return Ok(()); }
    // Export normalizes page generations and file ids. Use the archive's
    // catalog for the ordinal key and the pinned source for structural ids.
    struct Archive(std::io::BufReader<fs::File>);
    impl ArchiveSource for Archive {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, ArchiveError> {
            std::io::Read::read(&mut self.0, buf).map_err(|_| ArchiveError::Io)
        }
    }
    let archive = fs::File::open(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let mut wire = V2Reader::open(Archive(std::io::BufReader::new(archive))).map_err(|e| e.to_string())?;
    let root = wire.read_vec().map_err(|e| e.to_string())?;
    let dest = Catalog::decode(&root, wire.head().root, &WireSha).map_err(|e| e.to_string())?;
    let tuple = lease.selector().current;
    let pinned = read_root(&*reader, &lease, tuple, &NeverCancel).map_err(|e| e.to_string())?;
    let source = Catalog::decode(&pinned, tuple, &WireSha).map_err(|e| e.to_string())?;
    for (seal, path) in exports {
        let page = |catalog: &Catalog<'_>| catalog.pages_of(seal.key, PageKind::Image)
            .and_then(|mut pages| pages.next().transpose()).map_err(|e| e.to_string())?.ok_or("missing cohort page".to_string());
        let data = export_cohort(&*reader, &lease, &page(&source)?, seal, &page(&dest)?, path.extension().is_some_and(|ext| ext == "txt"))
            .map_err(|e| format!("export cohort {}: {e}", path.display()))?;
        let name = path.file_name().and_then(|n| n.to_str()).ok_or("invalid cohort filename")?;
        relax_compiler::pack::write_atomic(path.parent().unwrap(), name, &data).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

/// A failed child publication may have staged a complete CodeDB. Carry only files
/// of committed apps, in table order, with each root after all its segments.
fn pack_codedb(cache: &Path, databases: &[PathBuf]) -> Result<Vec<u8>, String> {
    let mut files = Vec::new();
    for path in databases {
        let rel = path.strip_prefix(cache).map_err(|e| e.to_string())?.to_str().ok_or("invalid CodeDB path")?;
        let key = format!("/cache/{}", rel.replace('\\', "/"));
        if !key.starts_with(CODEDB_DIR) || !is_warm_key(&key) { return Err(format!("invalid CodeDB key {key}")); }
        files.push((key, path));
    }
    files.sort_unstable();
    let mut table = TableWriter::default();
    for (key, path) in files {
        let bytes = fs::read(path).map_err(|e| format!("{key}: {e}"))?;
        if !fits_store_put(key.as_bytes(), bytes.len() as u64) { return Err(format!("{key}: {} bytes do not fit one store put", bytes.len())); }
        table.push(&key, &bytes)?;
    }
    let cache = JitCache::decode(table.finish()?)?;
    lz4_pack::compress_mkplz4_verified(cache.table())
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::jit_prewarm::find_prewarm_app;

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
        let owned = app_owned("makepad_dso");
        assert!(owned("makepad_dso::panels::Panels::draw") && owned("<makepad_dso::App as makepad_widgets::AppMain>::handle_event"));
        assert!(!owned("makepad_dso_fpga::read") && !owned("makepad_widgets::View::draw") && !owned("alloc::vec::Vec<makepad_dso::Trace>::push"));
        assert!(cold_path("<makepad_dso::Trace as core::fmt::Debug>::fmt") && cold_path("std::panicking::begin_panic"));
        assert!(!cold_path("makepad_dso::fpga::arm_trigger"));
        assert_eq!(pack0_budget(MakepadOsTarget::Arm64Llsc), 24 << 20);
        assert!(pack0_budget(MakepadOsTarget::Arm64Lse) > pack0_budget(MakepadOsTarget::Arm64Llsc));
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
            for entry in ["__mkp_dho900_boot_flags", "__mkp_dho900_recover"] {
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
            let db = JitCache::unpack_codedb(&bytes).unwrap();
            assert_eq!(db.len(), 1);
            assert_eq!(db.get(&format!("{CODEDB_DIR}{seal}/root")), Some(b"root".as_slice()));
            assert!(pack_codedb(&scratch.0, &[scratch.0.join("code/selector.bin")]).is_err());
        }
    }

    // Republish all outer checksums after changing an authenticated fast
    // table. The installer must still reject the claim against its source.
    fn stale_image(data: &[u8], part: makepad_os_core::pool_wire::index::Section, edit: fn(&mut [u8])) -> Vec<u8> {
        use makepad_os_core::{
            jit_cache_pack::{V2Kind, V2Reader, V2Writer},
            pool_wire::{index::sha256, page::{Catalog, PageTables, page_head_len}, FileId16},
        };
        let sha = |b: &[u8]| sha256(b, &NeverCancel).unwrap();
        let change = |file: &mut [u8], prior: &[u8], after: &[u8]| {
            let at = file.windows(prior.len()).position(|v| v == prior).unwrap();
            file[at..at + prior.len()].copy_from_slice(after);
        };
        let mut reader = V2Reader::open(data).unwrap();
        let mut tuple = reader.head().root;
        let mut entries = reader.entries().to_vec();
        let root = reader.read_vec().unwrap();
        let catalog = Catalog::decode(&root, tuple, &sha).unwrap();
        let mut replacement = root.clone();
        let mut files = Vec::new();
        let mut pages = catalog.pages();
        for entry in &mut entries[1..] {
            let mut file = reader.read_vec().unwrap();
            if entry.kind == V2Kind::Page {
                let mut page = pages.next().unwrap().unwrap();
                let mut prior = Vec::new();
                page.encode(&mut prior).unwrap();
                let tables = PageTables::open(&file, &page, &sha).unwrap();
                let row = tables.row(part).unwrap();
                let section = &mut file[row.offset as usize..row.stored_end().unwrap() as usize];
                edit(section);
                let digest = sha(section);
                let len = page_head_len(&file).unwrap();
                change(&mut file[..len], &row.sha256.0, &digest.0);
                page.head_sha256 = sha(&file[..len]);
                entry.sha256 = sha(&file);
                let mut domain = b"MKPIDXID".to_vec();
                domain.extend_from_slice(&entry.sha256.0);
                entry.id = FileId16(*sha(&domain).0.first_chunk().unwrap());
                page.file = entry.id;
                let mut after = Vec::new();
                page.encode(&mut after).unwrap();
                change(&mut replacement, &prior, &after);
            }
            files.push(file);
        }
        reader.finish().unwrap();
        assert!(pages.next().is_none());
        tuple.root_sha256 = sha(&replacement);
        entries[0].sha256 = tuple.root_sha256;
        let mut writer = V2Writer::new(Vec::new(), V2_DEFAULT_CHUNK, tuple, entries).unwrap();
        for bytes in std::iter::once(replacement).chain(files) {
            writer.write(&bytes).unwrap();
            writer.end_entry().unwrap();
        }
        writer.finish().unwrap()
    }

    /// The app's code as the installer writes it is a whole pool to a reader that shares no code
    /// with its writer: the installers' and the loader's.
    #[test]
    fn the_code_pool_of_an_install_checks_out_in_its_store() {
        use makepad_os_core::{jit_cache_pack::{import_v2, ImportMode, ImportOutcome, V2_MAGIC},
            mkpos_img::{inspect_pool_store, seed_cache_store, PoolState}, store::{workspace_len, Store, STORE_BLOCK_SIZE}};
        use relax_compiler::cache::pool_index::{open_app, IndexBytes};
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
        let target = MakepadOsTarget::Arm64Lse;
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
        let partition = PoolTarget::Aarch64LinuxLse;
        let child_seal = receiver_app_seal(&manifest, child, target, packs, &[], std_source::DIGEST, [5; 32]).unwrap();
        assert_eq!(child_seal, child.child_seal(partition, &seal).unwrap());
        // The shipping profile uses Schema 3. Prove the installer emits an
        // ordered startup prefix and imports it into a fresh store on boot 1.
        let check_release_archive = {
            use makepad_os_core::{
                jit_cache_pack::V2Reader,
                pool_wire::{blocks::decode_blocks, fast::{FastRows, FastStartupFn},
                    image::{ColdDigest, ImageHead, ImageLaunch, ImageSection, MetaBlock, OPT_BASELINE_O3_COMPLETE},
                    page::Catalog, frame::{PackLayout, PackTables}, index::PackEntry, record::{startup::Body, TargetArch}},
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
            let probe = target.prepare_target_pool(&mut observed, release.join("probe"), seal, &Default::default(), &[]).unwrap();
            let names = probe.startup_names().unwrap();
            let symbol = |suffix: &str| *names.iter().find(|(s, _)| s.rsplit("::").next() == Some(suffix)).unwrap();
            let (_, leaf) = symbol("leaf");
            let (main_name, main) = symbol("main");
            let hex = leaf.0.iter().map(|b| format!("{b:02x}")).collect::<String>();
            fs::write(&path, format!("{hex}\n{main_name}\nremoved\n{hex}\n")).unwrap();
            assert_eq!(startup_symbols(&fs::read(&path).unwrap(), || probe.startup_names()).unwrap(), [leaf, main, leaf]);
            // Pack 0 places compulsory launch roots before the observed cohort.
            // The export names the resulting physical winners, once each.
            let physical = [main, leaf];
            assert_eq!(cohort_input(Some(&release), PoolApp::Wm, &seal, true).as_ref(), Some(&path));
            assert!(cohort_input(Some(&path), child, &child_seal, false).is_none());
            assert!(cohort_input(Some(&release), child, &child_seal, false).is_none());
            let device = cohort::path(&release, &child_seal.key);
            fs::create_dir(device.parent().unwrap()).unwrap();
            fs::write(&device, cohort::encode(&Digest32([8; 32]), 3, &[(2, leaf)])).unwrap();
            assert_eq!(cohort_input(device.parent(), child, &child_seal, false).as_ref(), Some(&device));
            // The archive assigns its own page identity even without a recorded prefix.
            let plain = release.join("plain");
            fs::create_dir(&plain).unwrap();
            let mut initial = load_app("app", &source);
            let fresh = plain.join("code");
            publish_app(target, &mut initial, plain.join("rows"), &fresh, seal, &Default::default(), (PoolApp::Wm, "makepad-app-wm"), None).unwrap();
            let initial_order = plain.join("wm.order");
            write_pool(&fresh, &[], &plain.join("pool.pack"), &[(seal, initial_order.clone())]).unwrap();
            assert_eq!(cohort::decode_symbols(&fs::read(initial_order).unwrap()).unwrap(), [main]);
            let code = release.join("code");
            let mut app = load_app("app", &source);
            publish_app(target, &mut app, release.join("rows"), &code, seal, &Default::default(), (PoolApp::Wm, "makepad-app-wm"), Some(&path)).unwrap();
            let verify_sealed = move |page: &PageEntry, bytes: &[u8], pack: &[u8], binary: &[u8]| {
                let head = ImageHead::open(bytes, page, &WireSha).unwrap();
                assert_ne!(head.optional & OPT_BASELINE_O3_COMPLETE, 0);
                assert_eq!(binary, cohort::encode(&cohort::identity(page), head.total_syms(), &[(0, main), (1, leaf)]));
                let section = |s| {
                    let r = head.range(s);
                    &bytes[r.start as usize..r.end as usize]
                };
                let launch = ImageLaunch::decode(section(ImageSection::FastLaunch)).unwrap();
                assert_eq!(launch.head.seal, seal);
                assert_eq!(launch.head.mapped_o1, 1, "the intentional cold exclusion stays at O1");
                assert_eq!(launch.head.startup_slot_count, 2);
                let digests = FastRows::<ColdDigest>::decode(section(ImageSection::FastColdDigests)).unwrap();
                assert_eq!([digests.get(0).unwrap().sym, digests.get(1).unwrap().sym], physical);
                assert!(digests.get(2).unwrap().sym < digests.get(3).unwrap().sym);
                let meta = decode_blocks(section(ImageSection::FastColdMeta)).unwrap();
                let meta = MetaBlock::new(&meta).unwrap();
                let end = meta.rows().take(2).map(|m| m.proof_off + u64::from(m.proof_len)).max().unwrap();
                assert!(meta.rows().skip(2).all(|m| m.pack_idx == 1 && m.proof_off >= end));
                let startup = FastRows::<FastStartupFn>::decode(section(ImageSection::FastStartupFns)).unwrap();
                assert_eq!(launch.pack_heads.get(0).unwrap(), relax_compiler::cache::pool_pack::digest(&pack[..PackLayout::HEAD_LEN]));
                let layout = PackLayout::parse(&pack[..PackLayout::HEAD_LEN], pack.len() as u64).unwrap();
                let (a, b) = layout.tables_range();
                let tables = PackTables::parse(&layout, &pack[a as usize..b as usize], &WireSha).unwrap();
                assert_eq!(tables.record_count(), 2);
                let mut raw = Vec::new();
                for frame in tables.frames() {
                    let at = raw.len();
                    raw.resize(at + frame.raw_len as usize, 0);
                    let stored = &pack[frame.stored_off as usize..(frame.stored_off + frame.stored_len) as usize];
                    tables.decode_frame(frame.frame_id, stored, &WireSha, &mut raw[at..]).unwrap();
                }
                for i in 0..2 {
                    let row = startup.get(i).unwrap();
                    assert_eq!((row.slot_id, row.pack_idx), (i as u32, 0));
                    let record = tables.record(i as u64).unwrap();
                    assert_eq!(record.id, row.object_id);
                    let bytes = &raw[record.stream_off as usize..(record.stream_off + record.len) as usize];
                    let body = Body::decode(bytes, row.slot_id, row.object_id, launch.head.sealed_inputs, TargetArch::Aarch64, head.total_syms()).unwrap();
                    assert_eq!(body.row.sym, digests.get(i).unwrap().sym);
                    assert_eq!(body.row.pack_idx, 1);
                }
            };
            // Check both the producer's pinned page and the normalized archive.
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
                let extract = |text| export_cohort(&*reader, &lease, &page, &seal, &page, text).unwrap();
                verify_sealed(&page, bytes.as_ref().as_ref(), pack.as_ref().as_ref(), &extract(false));
                assert_eq!(startup_symbols(&extract(true), || Ok(Vec::new())).unwrap(), physical);
            }
            move || {
                let archive = release.join("pool.pack");
                let order = release.join("wm.order");
                let text = release.join("export.txt");
                write_pool(&code, &[], &archive, &[(seal, order.clone()), (seal, text.clone())]).unwrap();
                assert_eq!(cohort_input(Some(&release), PoolApp::Wm, &seal, true).as_ref(), Some(&order));
                assert_eq!(startup_symbols(&fs::read(&text).unwrap(), || Ok(Vec::new())).unwrap(), physical);
                assert_eq!(cohort::load_symbols(&order), physical);
                let data = fs::read(&archive).unwrap();
                let mut wire = V2Reader::open(&data[..]).unwrap();
                let root = wire.read_vec().unwrap();
                let catalog = Catalog::decode(&root, wire.head().root, &WireSha).unwrap();
                let page = catalog.pages().next().unwrap().unwrap();
                assert_eq!(page.ref_count, 2);
                let mut packs = catalog.page_packs(&page);
                let first = packs.next().unwrap().unwrap();
                assert_eq!(first.pack_flags, PackEntry::STARTUP);
                assert_eq!(packs.next().unwrap().unwrap().pack_flags, 0);
                let hot = first.pack_id;
                let mut pack = None;
                for _ in 0..page.ref_count {
                    let id = wire.current().unwrap().id;
                    let bytes = wire.read_vec().unwrap();
                    if id == hot { pack = Some(bytes); }
                }
                let pack = pack.unwrap();
                let bytes = wire.read_vec().unwrap();
                wire.finish().unwrap();
                verify_sealed(&page, &bytes, &pack, &fs::read(&order).unwrap());
                let mut disk = vec![0; BLOCKS * STORE_BLOCK_SIZE];
                let mut work = vec![0; workspace_len(BLOCKS as u64)];
                let mut store = Store::format(disk.as_mut_slice(), &mut work).unwrap();
                let mut bounce = vec![0; STORE_BLOCK_SIZE];
                let outcome = import_v2(&mut store, &data[..], partition, ImportMode::Merge, &mut bounce, &NeverCancel).unwrap();
                assert!(matches!(outcome, ImportOutcome::Committed { .. }));
            }
        };
        // Keep exercising the legacy Index, FastBindings, initializer and
        // mixed-app re-export paths using an editable Schema 2 profile.
        let (mut seal, mut child_seal) = (seal, child_seal);
        seal.key.profile_digest = Digest32([9; 32]);
        child_seal.key.profile_digest = seal.key.profile_digest;
        let mut fresh = load_app("app", &source);
        let (generation, mut files) = publish_app(target, &mut fresh, scratch.0.join("pool-rows"), &pool, seal, &Default::default(), (PoolApp::Wm, "makepad-app-wm"), None).unwrap();
        let archive = scratch.0.join("pool.pack");
        write_pool(&pool, &[], &archive, &[]).unwrap();
        let wm_archive = fs::read(&archive).unwrap();
        assert!(wm_archive.starts_with(&V2_MAGIC));
        let cache = JitCache::unpack_codedb(&pack_codedb(&scratch.0, &files).unwrap()).unwrap();
        // Each mapped binding table includes the 16-bit bucket directory.
        const BLOCKS: usize = 1024;
        let (mut disk, mut work) = (vec![0; BLOCKS * STORE_BLOCK_SIZE], vec![0; workspace_len(BLOCKS as u64)]);
        seed_cache_store(&mut disk, &cache).unwrap();
        let mut store = Store::mount(disk.as_mut_slice(), &mut work).unwrap();
        let mut bounce = vec![0; STORE_BLOCK_SIZE];
        let installed = import_v2(&mut store, &wm_archive[..], partition, ImportMode::Merge, &mut bounce, &NeverCancel).unwrap();
        assert!(matches!(installed, ImportOutcome::Committed { .. }));
        let PoolState::Warm { current, previous } = inspect_pool_store(&mut store, target.tag(), "wm").unwrap() else { panic!("no generation") };
        assert!(previous.is_none(), "the install is the pool's first generation");
        assert_eq!(current.app.map(|app| app.seal), Some(seal), "the install carries the canonical app");
        assert_eq!(current.tuple.generation, generation);
        assert_eq!(current.apps, 1);
        assert!(cache.iter().all(|(key, _)| is_warm_key(key) && key.starts_with(CODEDB_DIR)));
        let PoolState::Warm { current, .. } = inspect_pool_store(&mut store, target.tag(), child.id()).unwrap() else { panic!() };
        assert_eq!(current.app, None);
        // The child's own function enters the startup closure by crate
        // name. The synthetic WM dependency stays cold.
        let mut domain = load_app("makepad_app_terminal", &terminal);
        let (next, child_files) = publish_app(target, &mut domain, scratch.0.join("pool-rows"), &pool, child_seal, &Default::default(), (child, "makepad-app-terminal"), None).unwrap();
        files.extend(child_files);
        codegen_id::set_target_key_override(old);
        assert!(next > generation);
        let reader = relax_compiler::store::desktop_pool(&pool).unwrap();
        let lease = reader.pin_generation().unwrap().unwrap();
        assert_eq!(lease.selector().current.generation, next);
        for expected in [seal, child_seal] {
            let mut bytes = IndexBytes::default();
            let index = open_app(&*reader, &lease, lease.selector().current, &expected, &mut bytes, &NeverCancel).unwrap().unwrap();
            let recipe = select_pool_app(&index, &expected).unwrap();
            assert_eq!(recipe.startup.iter().count(), usize::from(expected == child_seal));
            assert_eq!(recipe.cold.iter().count(), usize::from(expected == seal));
        }
        write_pool(&pool, &[], &archive, &[]).unwrap();
        let data = fs::read(&archive).unwrap();
        assert!(import_v2(&mut store, &data[..data.len() - 1], partition, ImportMode::Merge, &mut bounce, &NeverCancel).is_err());
        use makepad_os_core::pool_wire::{fast::FastLaunch, index::Section, WireError};
        fn first(section: &mut [u8]) { section[0] ^= 1; }
        // An LZ4 block ends in literals, so this keeps its framing.
        fn last(section: &mut [u8]) { *section.last_mut().unwrap() ^= 1; }
        fn pack_head(section: &mut [u8]) {
            let head = FastLaunch::decode(section).unwrap().pack_heads.get(0).unwrap();
            let at = section.windows(head.0.len()).position(|v| v == head.0).unwrap();
            section[at] ^= 1;
        }
        let edits: [(Section, fn(&mut [u8]), ArchiveError); 4] = [
            (Section::Identities, last, ArchiveError::Wire(WireError::Invalid { field: "symbol identity" })),
            (Section::FastBindings, first, ArchiveError::Wire(WireError::Invalid { field: "fast block sha256" })),
            // The certificate tail follows the hashed lookup and plan.
            (Section::FastBindings, last, ArchiveError::Digest("fast certificate")),
            (Section::FastLaunch, pack_head, ArchiveError::Digest("fast pack header")),
        ];
        for (part, edit, reason) in edits {
            let stale = stale_image(&data, part, edit);
            let res = import_v2(&mut store, stale.as_slice(), partition, ImportMode::Merge, &mut bounce, &NeverCancel);
            assert_eq!(res, Err(reason));
        }
        let PoolState::Warm { current, .. } = inspect_pool_store(&mut store, target.tag(), "wm").unwrap() else { panic!() };
        assert_eq!((current.apps, current.tuple.generation), (1, generation), "a cut archive cannot advance the selector");
        let outcome = import_v2(&mut store, &data[..], partition, ImportMode::Merge, &mut bounce, &NeverCancel).unwrap();
        let ImportOutcome::Committed { selector, .. } = outcome else { panic!("{outcome:?}") };
        for (app, expected) in [(PoolApp::Wm, seal), (child, child_seal)] {
            let PoolState::Warm { current, .. } = inspect_pool_store(&mut store, target.tag(), app.id()).unwrap() else { panic!() };
            assert_eq!(current.apps, 2);
            assert_eq!(current.app.unwrap().seal, expected);
        }
        for (archive, mode) in [(&data, ImportMode::Merge), (&data, ImportMode::Replace { expected: Some(selector) }),
            (&wm_archive, ImportMode::Merge)] {
            let retry = import_v2(&mut store, &archive[..], partition, mode, &mut bounce, &NeverCancel).unwrap();
            assert_eq!(retry, ImportOutcome::AlreadySelected { selector }, "merging the same WM retains its child");
        }
        let both = JitCache::unpack_codedb(&pack_codedb(&scratch.0, &files).unwrap()).unwrap();
        let installed = scratch.0.join("installed");
        // Reopen only the receiver's keys. Both application dictionaries must
        // remain independently addressable to the next tier publication.
        let code = installed.join("code");
        let receiver = relax_compiler::store::desktop_pool(&code).unwrap();
        let mut keys = Vec::new();
        store.for_each_kv(b"/cache/code/", |rec| {
            if rec.flags & makepad_os_core::store::KV_FLAG_TOMBSTONE == 0 {
                keys.push((String::from_utf8(rec.key().to_vec()).unwrap(), rec.byte_len as usize));
            }
        }).unwrap();
        for (key, len) in keys {
            let mut value = vec![0; len];
            assert_eq!(store.get_kv(key.as_bytes(), &mut value).unwrap(), len);
            fs::write(installed.join(key.strip_prefix("/cache/").unwrap()), value).unwrap();
        }
        let held = receiver.pin_generation().unwrap().unwrap();
        assert_eq!(*held.selector(), selector);
        let installed_pool = relax_compiler::cache::pool_desktop::DesktopPool::open(&code, relax_compiler::cache::Mode::Verify).unwrap();
        let lease_copy = installed_pool.pin_generation().unwrap().unwrap();
        let mut common = None;
        for expected in [seal, child_seal] {
            let mut a = IndexBytes::default();
            let mut b = IndexBytes::default();
            let source = open_app(&*reader, &lease, lease.selector().current, &expected, &mut a, &NeverCancel).unwrap().unwrap();
            let copy = open_app(&*receiver, &held, selector.current, &expected, &mut b, &NeverCancel).unwrap().unwrap();
            assert_eq!(copy.count(Section::Apps), 1);
            // Transfer preserves the physical page, including every proof
            // and external offset.
            assert!(!source.bytes(Section::FastBindings).is_empty());
            for part in [Section::FastLaunch, Section::FastStartupFns, Section::FastDataPlan, Section::FastBindings,
                Section::FastColdIndex, Section::FastNames, Section::ColdHydration, Section::Packs, Section::Data] {
                assert!(copy.bytes(part) == source.bytes(part), "changed image section {part:?}");
            }
            let page = relax_compiler::cache::pool_index::MappedAppPage::open_desktop(
                &installed_pool, &lease_copy, selector.current, &expected, true, &NeverCancel).unwrap().unwrap();
            assert!(page.fast_link());
            let h = page.fast_launch().unwrap().header;
            assert!(h.total_syms > 0);
            let plan = page.fast_data_plan().unwrap();
            assert!(!plan.is_empty());
            let mut shared = false;
            for item in plan.iter() {
                let item = item.unwrap();
                let bindings = page.fast_bindings().unwrap();
                let payload = bindings.externs.bytes(item.static_def_off, item.static_def_len).unwrap();
                let id = makepad_os_core::pool_wire::Digest32(*payload.first_chunk().unwrap());
                let d = copy.data(copy.data_number(id).unwrap()).unwrap();
                let pack = page.fast_pack(item.pack_idx).unwrap().entry;
                assert_eq!(pack.pack_id, d.locator.pack_id);
                assert_eq!(source.data(source.data_number(id).unwrap()).unwrap(), d, "image must retain its exact source locator");
                if d.size == 8 {
                    use makepad_os_core::pool_wire::{PoolFile, PoolFileKind};
                    use relax_compiler::cache::pool_pack::PackStream;
                    shared = true;
                    let mut bytes = vec![0; pack.file_len as usize];
                    receiver.read_at(&held, PoolFile { kind: PoolFileKind::Pack, id: pack.pack_id }, 0, &mut bytes).unwrap();
                    let stream = PackStream::open(&bytes, &pack).unwrap();
                    let record = stream.record(&d.locator, id).unwrap();
                    assert_eq!(common.get_or_insert_with(|| record.to_vec()).as_slice(), record, "shared initializer changed");
                }
            }
            assert!(shared, "each app has the shared eight-byte constant");
            assert!(!page.cold_hydration().unwrap().is_empty());
            for id in 0..h.total_syms {
                page.fast_cold_row(id).unwrap();
                page.fast_name(id).unwrap();
            }
            let app = copy.app(expected.key).unwrap();
            assert!((0..app.binding_count).any(|i| copy.binding(&app, i).unwrap().fn_code_key.is_zero()));
            assert_eq!(release_closure_digest(&copy, &expected, &NeverCancel).unwrap(),
                release_closure_digest(&source, &expected, &NeverCancel).unwrap());
        }
        let reexport = export_v2(&*receiver, &held, selector.current, &[], V2_DEFAULT_CHUNK, Vec::new(), &NeverCancel).unwrap();
        assert!(reexport == data, "re-export should preserve the original archive");
        fs::remove_file(&generated).unwrap();
        for (key, bytes) in both.iter() {
            assert!(key.starts_with(CODEDB_DIR));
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
        let wire = makepad_os_core::jit_cache_pack::V2Reader::open(&data[..]).unwrap();
        let pack = wire.entries()[1];
        store.put_kv(pack.key().unwrap().as_bytes(), &vec![0; pack.len as usize - 1]).unwrap();
        assert!(inspect_pool_store(&mut store, target.tag(), "wm").is_err(), "a cut pack");
        check_release_archive();
    }
}
