//! `--allow-c`: native dependencies built by real cargo.
//!
//! The flag is the person's opt-in to C tooling: without it no package's C is compiled or linked
//! (neither cargo nor the system C compiler runs, and no native library is loaded). It is no
//! sandbox: `relax run` runs the package's Rust, its build scripts and proc macros included, with
//! or without it. A package cannot grant it to itself (it is a word of the person's command line:
//! options.rs GRANTS), and a relax its program starts does not inherit it. With it, the packages
//! whose build script compiles or links native code (`links =`, a build-dependency on cc / cmake / pkg-config /
//! bindgen / vcpkg, or a script that reads `DEP_*` metadata of those) are built by cargo itself, so
//! their build scripts run verbatim: `cargo check --release -p <package> --message-format=json`
//! in the run's workspace, same Cargo.lock, same cargo flags. Cargo's `RUSTC_WRAPPER` is this
//! executable (`wrapper`): it compiles with the real rustc only what the native scripts need (the
//! scripts of the native packages and their build-dependency closure, host units only) and
//! answers every other crate with empty outputs, so cargo decides features, cfgs and env for the whole graph and
//! Relax compiles the Rust. Target scripts query Relax's compiler interface even when Cargo
//! compiles their executable; scripts feeding native host dependencies query the native rustc.
//! Cargo's `build-script-executed` messages give the cfgs, rustc-env and
//! OUT_DIR the Relax compile of those crates uses and the static archives and system libraries
//! the scripts link; the archives are linked into ONE shared library with the system linker,
//! which the run loads by path before the program starts.
//!
//! The cargo step and the link are cached under `<relax dir>/native/<key>/`: the key covers the
//! cargo flags, the resolved packages of the native closure (versions, features, sources; each
//! path package's files, a workspace build-dependency's too), the C compiler and the target --
//! not the package the run is for, so two packages whose native closure is the same share one
//! build, nor what the resolution says outside that closure. A run with an unchanged key starts
//! no cargo. The scripts' OUT_DIRs live in cargo's target for the selection
//! (`native/cargo-target/<selection>`), which builds under other keys share: the receipt notes
//! each script run cargo's `output` file stood for, and a later run of the script under another
//! key (a path package's source moved, and moved back) makes it no hit.
//!
//! Roots: each `--allow-c` build names itself in `native/roots/<slot>` before it starts, where a
//! slot is the workspace, package, cargo flags and target of a run: the slot's key directory and
//! cargo selection (both tiers' targets). The cache's prune (`prune`, cache.rs prune_root) keeps
//! what a root names and drops everything else: a slot's superseded builds, selections no root
//! uses, the roots of workspaces that are gone. No size cap: a slot's last build stays.
//!
//! A check without the flag starts no cargo either, but it reads a receipt the flag left behind:
//! the same key, so the cfgs, rustc-env and OUT_DIR of that build are what its compile uses
//! (`cached_scripts`). A tree whose C was built once type-checks whole from then on; only an
//! absent receipt (or one that does not cover every native package) leaves a check without them.
//!
//! A build script runs as a `run --units` child of its own, which resolves the native packages its
//! build-dependencies reach but not the run's key (its unit graph is a part of the run's). So the
//! run writes what the native scripts produced (cfgs, env, OUT_DIR) and the library they were
//! linked into to a script receipt, named by its content, and hands it to its script children in
//! `RELAX_NATIVE_RECEIPT` (`write_receipt` / `read_receipt`). A child matches the entries by
//! the scripts' own paths, so a build script that calls into a native crate compiles and runs
//! with that crate's outputs and library, without cargo and without the flag itself.
//!
//! Cargo brings the lock up to date as `cargo run` does, and fetches only what is missing (the
//! run's --offline / --frozen and cargo's offline settings still hold). Cargo.lock is not
//! tracked, so each tree keeps its own, and with `--locked` every native build failed on a tree
//! whose lock predated a new workspace member. What cargo updates leaves the key as it is.
//! Relax reads path packages from their manifests, and cargo keeps every locked version the
//! manifests still accept. The update adds a member or a path package's new version that the
//! lock lacks, drops what nothing uses and puts the rest in cargo's order.
//!
//! Two tiers, as for the Rust code: the first build compiles the C at opt-level 0 (a cold start
//! waits for it; Robrix's sqlite3.c alone is 28 s at -O3 with gcc and 3 s at -O0). Then cargo
//! builds it again with the release opt-level on a background thread (2 jobs, its own cargo
//! target) and the optimized archives replace the library for the starts after it. The scripts'
//! outputs (cfgs, env, OUT_DIR) stay the first build's, so the Relax compile of these crates and
//! its cache do not change with the tier; an optimized build whose scripts say anything else
//! than the first one's is not taken. `<key>/fast` marks a library of the first tier.

use crate::unitgraph::{BuildScript, Graph};
use std::process::{Command, Stdio};

/// What the run asks of cargo.
pub struct Request<'a> {
    pub workspace: &'a str,
    pub package: &'a str,
    pub cargo_flags: &'a [String],
    pub relax_dir: &'a str,
    pub triple: &'a str,
    pub resolvable: Resolvable,
    /// `--quiet` / `--silent` (a program's re-run, an integration test's CARGO_BIN_EXE child):
    /// no status line; the stderr is the program's
    pub quiet: bool,
}

/// What a caller allows the native path to do (`unitgraph::run_build_scripts`).
#[derive(Clone, Copy)]
pub enum Mode<'a> {
    /// `--allow-c`: cargo builds the native packages (or reuses the cached build), and their
    /// library is linked into the run.
    Build(&'a Request<'a>),
    /// A check without `--allow-c`: read the cfgs, env and OUT_DIR of a native build already in
    /// the cache. Nothing is built and no native code is linked, so a tree whose C was built once
    /// (with the flag) type-checks whole from then on.
    Cached(&'a Request<'a>),
}

impl<'a> Mode<'a> {
    pub fn request(&self) -> &'a Request<'a> {
        match self {
            Mode::Build(req) | Mode::Cached(req) => req,
        }
    }

    /// Whether cargo may run and the native library be linked.
    pub fn builds(&self) -> bool {
        matches!(self, Mode::Build(_))
    }
}

/// Which of the C symbols `names` the loader process binds once the libraries `dylibs` and the
/// frameworks `frameworks` are loaded: what the dynamic loader can bind a native library's
/// import to (the C runtime and system libraries; the program's code is in none of them). A
/// library is the file the link took, from the build scripts' search folders `search` first.
pub type Resolvable = fn(names: &[String], dylibs: &[String], frameworks: &[String], search: &[String]) -> Vec<bool>;

/// What cargo's build script of one native package produced.
#[derive(Clone)]
pub struct ScriptOut {
    pub krate: usize,
    /// A separate host feature set of a package also built for the target.
    pub host: bool,
    pub cfgs: Vec<String>,
    pub env: Vec<(String, String)>,
    pub out_dir: String,
    /// system libraries and frameworks the script links (name, framework)
    pub system: Vec<(String, bool)>,
}

/// The shared library the native archives were linked into.
#[derive(Clone)]
pub struct NativeLib {
    pub path: String,
    /// the names of the static libraries inside it (`#[link(name = .., kind = "static")]`)
    pub statics: Vec<String>,
    /// the native packages ("name version")
    pub crates: Vec<String>,
    /// the program links only some of `crates` (it took the library of the run that started it,
    /// linked for more packages): C of the others may call a `#[no_mangle]` fn it lacks, which
    /// stays unbound (native_stub.rs, relax issue 174)
    pub partial: bool,
}

pub struct Built {
    pub scripts: Vec<ScriptOut>,
    pub lib: Option<NativeLib>,
}

const BUILD_DEPS: [&str; 7] = ["cc", "cmake", "pkg_config", "bindgen", "vcpkg", "nasm_rs", "embed_resource"];

/// An exported accessor for a native symbol whose own visibility may be hidden.
/// Hex keeps arbitrary assembler names out of the generated C identifiers.
pub fn address_name(name: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::from("__relax_native_address_");
    for byte in name { write!(out, "{byte:02x}").unwrap(); }
    out
}

/// Packages that keep `cc` as a build-dependency but compile nothing with it under a feature:
/// (package, feature). blake3's `pure` leaves every C and assembly implementation out, so its
/// script builds nothing with `cc`; it and a build script that depends on blake3 (an app's
/// script that hashes its assets) need no `--allow-c` and run under Relax like any other.
const C_FREE_WITH_FEATURE: [(&str, &str); 1] = [("blake3", "pure")];

/// Why a package's build script is native. One script can have several reasons; the strongest
/// one is the classification: a build-dependency that compiles C (`cc`, `cmake`, ..) needs
/// `--allow-c` whether or not the package also declares `links =`, which alone only passes
/// metadata to its dependents and runs under Relax.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeReason {
    /// a build-dependency on one of [`BUILD_DEPS`] (its extern name)
    CompilesC(String),
    /// the script links a static archive it builds itself with another toolchain (a `swiftc`
    /// or `ar` it runs directly, no `cc` crate): a run cannot load an archive, so cargo builds
    /// the package like a `cc` one and the archive joins the native library
    StaticArchive,
    /// `links =` in the manifest
    Links,
    /// the script reads another package's `DEP_*` metadata
    DepMetadata,
}

impl NativeReason {
    /// The script runs a C compiler (or a native build tool): it cannot run without one, so
    /// without `--allow-c` a run refuses it and a check skips it.
    pub fn compiles_c(&self) -> bool {
        matches!(self, NativeReason::CompilesC(_) | NativeReason::StaticArchive)
    }

    /// `<package>: <reason>`, as the C gate's messages print it.
    pub fn describe(&self, pkg: &str) -> String {
        match self {
            NativeReason::CompilesC(dep) => format!("{}: build-dependency {}", pkg, dep),
            NativeReason::StaticArchive => format!("{}: links a static archive its script builds", pkg),
            NativeReason::Links => format!("{}: links =", pkg),
            NativeReason::DepMetadata => format!("{}: reads DEP_ metadata", pkg),
        }
    }
}

/// Why a package's build script is native, if it is (the strongest reason: [`NativeReason`]).
pub fn native_reason(g: &Graph, bs: &BuildScript) -> Option<NativeReason> {
    let (dir, name, _) = &g.pkg[bs.krate];
    let c_free = C_FREE_WITH_FEATURE.iter().any(|(p, f)| p == name && bs.features.iter().any(|x| x == f));
    if !c_free {
        for (_, ext) in &bs.build_deps {
            if BUILD_DEPS.contains(&ext.as_str()) {
                return Some(NativeReason::CompilesC(ext.clone()));
            }
        }
        // Build-dependency wrappers (such as `embed-resource` or `winres`) pull in `cc` or
        // similar native helpers as transitive library dependencies. Walk only non-script
        // library edges so a C-free build-dependency like `blake3` with `pure` is not flagged
        // through its own build script.
        let mut seen = vec![false; g.raw.len()];
        let mut stack: Vec<usize> = bs.build_deps.iter().map(|d| d.0).collect();
        while let Some(u) = stack.pop() {
            let Some(unit) = g.raw.get(u) else { continue; };
            if unit.run_script || seen[u] { continue; }
            seen[u] = true;
            for &(dep, ref ext) in &unit.deps {
                if g.raw.get(dep).is_some_and(|d| d.run_script) { continue; }
                if BUILD_DEPS.contains(&ext.as_str()) {
                    return Some(NativeReason::CompilesC(ext.clone()));
                }
                stack.push(dep);
            }
        }
    }
    if links_static_archive(&crate::vfs::read_to_string(&bs.src_path).unwrap_or_default()) {
        return Some(NativeReason::StaticArchive);
    }
    let manifest = crate::vfs::read_to_string(format!("{}/Cargo.toml", dir)).unwrap_or_default();
    let links = manifest.lines().any(|l| {
        let l = l.trim();
        l.strip_prefix("links").is_some_and(|r| r.trim_start().starts_with('='))
    });
    if links {
        return Some(NativeReason::Links);
    }
    if reads_dep_metadata(bs) {
        return Some(NativeReason::DepMetadata);
    }
    None
}

/// Whether a build script's source prints a plain `rustc-link-lib=static=` (or `static:+mods=`)
/// directive. A `-bundle` static link names a library the toolchain already has (a compiler
/// runtime), not one the script built.
fn links_static_archive(src: &str) -> bool {
    src.match_indices("rustc-link-lib=static").any(|(i, m)| {
        let rest = &src[i + m.len()..];
        rest.starts_with('=') || (rest.starts_with(':') && !rest[1..].starts_with("-bundle"))
    })
}

#[cfg(test)]
mod static_archive_tests {
    use super::{links_static_archive, native_reason, NativeReason};
    use crate::unitgraph::{BuildScript, Graph, RawUnit};

    #[test]
    fn a_script_built_archive_is_native_and_a_toolchain_runtime_is_not() {
        assert!(links_static_archive(r#"println!("cargo:rustc-link-lib=static=speech_bridge");"#));
        assert!(links_static_archive(r#"println!("cargo::rustc-link-lib=static:+whole-archive=foo");"#));
        assert!(!links_static_archive(r#"println!("cargo:rustc-link-lib=static:-bundle={rt}");"#));
        assert!(!links_static_archive(r#"println!("cargo:rustc-link-lib=framework=Speech");"#));
    }

    fn raw_unit(name: &str, run_script: bool, deps: Vec<(usize, &str)>) -> RawUnit {
        RawUnit {
            name: name.into(),
            src_path: String::new(),
            edition: 2021,
            features: vec![],
            proc_macro: false,
            deps: deps.into_iter().map(|(i, e)| (i, e.into())).collect(),
            run_script,
            pkg: (String::new(), name.into(), "0.1.0".into()),
            path_source: true,
            registry: false,
            git: false,
            host_checks: None,
        }
    }

    fn test_graph(pkg_name: &str, raw: Vec<RawUnit>) -> Graph {
        Graph {
            crates: vec![],
            root: 0,
            build_scripts: vec![],
            build_units: None,
            script_inputs: Default::default(),
            pkg: vec![(String::new(), pkg_name.into(), "0.1.0".into())],
            cfgs: vec![],
            env: vec![],
            link_libs: vec![],
            link_search: vec![],
            workspace_root: String::new(),
            native: None,
            raw,
            bins: vec![],
        }
    }

    fn test_script(features: Vec<&str>, build_deps: Vec<(usize, &str)>) -> BuildScript {
        BuildScript {
            krate: 0,
            also: vec![],
            src_path: String::new(),
            edition: 2021,
            features: features.into_iter().map(Into::into).collect(),
            build_deps: build_deps.into_iter().map(|(i, e)| (i, e.into())).collect(),
            links_deps: vec![],
            kept: false,
            wants_units: false,
            profile: crate::resolve::ScriptProfile::RUN,
            host: false,
        }
    }

    #[test]
    fn only_the_native_libraries_relax_uses_are_linked() {
        use crate::crates::CrateUnit;
        let mut g = test_graph("tool-sys", vec![
            raw_unit("tool-sys", false, vec![]),
            raw_unit("helper", false, vec![(0, "sys")]),
        ]);
        for (krate, name) in ["tool-sys", "app", "other"].into_iter().enumerate() {
            g.crates.push(CrateUnit {
                name: name.into(), src_path: String::new(), edition: 2021, features: vec![], deps: vec![],
                host: None, proc_macro: false, bin: false, harness: false, build_script: true,
                version: "0.1.0".into(), registry: true, host_only: krate == 0,
            });
            if krate != 0 { g.pkg.push((String::new(), name.into(), "0.1.0".into())); }
        }
        // Only cargo's native script uses helper -> tool-sys.
        g.build_scripts.push(test_script(vec![], vec![]));
        g.build_scripts.push(BuildScript { krate: 1, ..test_script(vec![], vec![(1, "helper")]) });
        let messages = r#"{"package_id":"tool-sys 0.1.0","linked_libs":["dylib=tool"],"linked_paths":["native=tools"],"cfgs":["tool_cfg"],"env":[["NAME","value"]],"out_dir":"generated"}
{"package_id":"app 0.1.0","linked_libs":["dylib=runtime"],"linked_paths":["native=app"]}"#;
        let outputs = |g: &Graph| super::outputs_with(&g.pkg, &super::script_table(g, &[0, 1]), messages).unwrap();
        let static_link = messages.replace("dylib=tool", "static=tool");
        let isolated = super::outputs_with(&g.pkg, &super::script_table(&g, &[0, 1]), &static_link).unwrap();
        assert!(isolated.statics.is_empty(), "no lookup of cargo's host-only static archive");
        let only_cargo = outputs(&g);
        assert_eq!(only_cargo.dylibs, ["runtime"]);
        assert_eq!(only_cargo.search, ["app"]);
        let host = &only_cargo.scripts[0];
        assert_eq!(host.cfgs, ["tool_cfg"]);
        assert_eq!(host.env, vec![("NAME".to_string(), "value".to_string())]);
        assert_eq!(host.out_dir, "generated");
        assert!(host.system.is_empty());

        // A second build script uses the same helper, this time in the JIT.
        g.build_scripts.push(BuildScript { krate: 2, ..test_script(vec![], vec![(1, "helper")]) });
        assert_eq!(outputs(&g).dylibs, ["tool", "runtime"]);
        g.pkg[2].1 = "wayland-sys".into();
        assert_eq!(outputs(&g).dylibs, ["runtime"], "a script answered by Relax does not use its build dependencies");
        g.build_scripts.truncate(2);
        g.raw[1].proc_macro = true;
        assert_eq!(outputs(&g).dylibs, ["tool", "runtime"]);
        g.raw[1].proc_macro = false;
        g.crates[0].host_only = false;
        assert_eq!(outputs(&g).dylibs, ["tool", "runtime"]);

        // A package name and version cannot pick a link role across sources.
        g.crates[0].host_only = true;
        g.pkg[2] = ("other".into(), "tool-sys".into(), "0.1.0".into());
        g.build_scripts.push(BuildScript { krate: 2, ..test_script(vec![], vec![]) });
        let table = super::script_table(&g, &[0, 1, 2]);
        assert!(super::outputs_with(&g.pkg, &table, messages).err().unwrap().contains("ambiguous"));
    }

    #[test]
    fn native_reason_detects_embed_resource_and_transitive_library_build_deps_only() {
        // Direct `embed_resource` build-dependency is flagged as native.
        let g = test_graph("app", vec![raw_unit("embed_resource", false, vec![])]);
        let bs = test_script(vec![], vec![(0, "embed_resource")]);
        assert_eq!(native_reason(&g, &bs), Some(NativeReason::CompilesC("embed_resource".into())));

        // Transitive library dependency (`wrapper -> embed_resource` or `wrapper -> cc`) is flagged.
        let g = test_graph("app", vec![
            raw_unit("wrapper", false, vec![(1, "cc")]),
            raw_unit("cc", false, vec![]),
        ]);
        let bs = test_script(vec![], vec![(0, "wrapper")]);
        assert_eq!(native_reason(&g, &bs), Some(NativeReason::CompilesC("cc".into())));

        // A C-free build-dependency whose own `run_script` edge uses `cc` (e.g. `blake3` with `pure`)
        // must not flag its dependent via `run_script` edges.
        let g = test_graph("app", vec![
            raw_unit("blake3", false, vec![(1, "build_script_build")]),
            raw_unit("blake3", true, vec![(2, "cc")]),
            raw_unit("cc", false, vec![]),
        ]);
        let bs = test_script(vec![], vec![(0, "blake3")]);
        assert_eq!(native_reason(&g, &bs), None);
    }
}

/// Whether a build script reads `DEP_*` metadata (its source names such a variable).
pub fn reads_dep_metadata(bs: &BuildScript) -> bool {
    crate::vfs::read_to_string(&bs.src_path).unwrap_or_default().contains("DEP_")
}

fn fnv(data: &[u8], mut h: u64) -> u64 {
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// A path package's files, by the package's directory as the graph names it: a shared
/// workspace's (vfs.rs SHARE) is a folder mount's virtual path, on no disk, read in its checkout.
/// Collects the deterministic directory tree first, then hashes file contents in parallel for
/// large packages so repeated warm and edit runs avoid serial single-threaded disk reads.
fn hash_package_dir(dir: &str, h: &mut u64) {
    let on_disk = crate::vfs::on_disk(dir);
    let root = std::path::Path::new(&*on_disk);
    let mut nodes: Vec<(String, Option<std::path::PathBuf>)> = Vec::new();
    collect_dir_nodes(root, &mut nodes);
    let file_indices: Vec<usize> = nodes.iter().enumerate().filter_map(|(i, (_, p))| p.as_ref().map(|_| i)).collect();
    let hash_file = |p: &std::path::Path| -> u64 {
        match std::fs::read(p) {
            Ok(d) => fnv(&d, 0xcbf29ce484222325),
            Err(_) => 0,
        }
    };
    let mut file_hashes = vec![0u64; nodes.len()];
    let workers = if file_indices.len() >= 64 {
        std::thread::available_parallelism().map_or(1, |n| n.get()).min(8)
    } else {
        1
    };
    if workers <= 1 {
        for &i in &file_indices {
            file_hashes[i] = hash_file(nodes[i].1.as_ref().unwrap());
        }
    } else {
        let per = file_indices.len().div_ceil(workers);
        let nodes_ref = &nodes;
        let parts: Vec<Vec<(usize, u64)>> = std::thread::scope(|scope| {
            let handles: Vec<_> = file_indices.chunks(per).map(|chunk| scope.spawn(move || {
                chunk.iter().map(|&i| (i, hash_file(nodes_ref[i].1.as_ref().unwrap()))).collect::<Vec<_>>()
            })).collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for part in parts {
            for (i, fh) in part {
                file_hashes[i] = fh;
            }
        }
    }
    for (i, (name, path)) in nodes.iter().enumerate() {
        *h = fnv(name.as_bytes(), *h);
        if path.is_some() {
            *h = fnv(&file_hashes[i].to_le_bytes(), *h);
        } else {
            *h = fnv(b"\xff", *h);
        }
    }
}

fn collect_dir_nodes(dir: &std::path::Path, out: &mut Vec<(String, Option<std::path::PathBuf>)>) {
    let mut entries: Vec<_> = match std::fs::read_dir(dir) {
        Ok(rd) => rd.flatten().collect(),
        Err(_) => return,
    };
    entries.sort_unstable_by_key(|e| e.file_name());
    for e in entries {
        let n = e.file_name();
        let n = n.to_string_lossy();
        if n == "target" || n == ".git" || n == "Cargo.lock" {
            continue;
        }
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => {
                out.push((n.into_owned(), None));
                collect_dir_nodes(&p, out);
            }
            Ok(_) => {
                out.push((n.into_owned(), Some(p)));
            }
            Err(_) => {}
        }
    }
}

/// The resolved package identities and feature sets, independent of lockfile formatting,
/// unused patches, and the traversal order of Cargo's units. Include build dependencies.
fn resolved_packages_key<'a>(raw: impl IntoIterator<Item = &'a crate::unitgraph::RawUnit>) -> u64 {
    let mut packages: Vec<_> = raw.into_iter().map(|unit| {
        let mut features = unit.features.clone();
        features.sort_unstable();
        features.dedup();
        ((crate::dirs::anchored(&unit.pkg.0).into_owned(), unit.pkg.1.clone(), unit.pkg.2.clone()), features)
    }).collect();
    packages.sort_unstable();
    packages.dedup();
    fnv(format!("{packages:?}").as_bytes(), 0xcbf29ce484222325)
}

/// The directories of the path packages among the units of the closure `names` (sorted, each
/// once), but `natives` (hashed with the native packages): their files are what cargo compiles.
/// Registry, git and sysroot units are left out (RawUnit::path_source).
fn closure_path_dirs(raw: &[crate::unitgraph::RawUnit], names: &[String], natives: &[&str]) -> Vec<String> {
    let mut dirs: Vec<String> = raw.iter()
        .filter(|u| u.path_source && names.binary_search(&u.pkg.1).is_ok() && !natives.contains(&u.pkg.0.as_str()))
        .map(|u| u.pkg.0.clone())
        .collect();
    dirs.sort_unstable();
    dirs.dedup();
    dirs
}

fn cc() -> String {
    std::env::var("CC").ok().filter(|c| !c.is_empty()).unwrap_or_else(|| "cc".to_string())
}

/// (name, version) of a cargo package id, either format.
fn id_name_version(id: &str) -> (String, String) {
    if id.contains('#') {
        let (_, n, v) = crate::unitgraph::parse_pkg_id(id);
        return (n, v);
    }
    let mut it = id.split_whitespace();
    (it.next().unwrap_or("").to_string(), it.next().unwrap_or("").to_string())
}

/// Where the native build of `seeds` under `req` lives, and the cargo selection it is keyed on.
struct Plan {
    scripts: Vec<NativeScript>,
    script_pkgs: Vec<String>,
    lib_pkgs: Vec<String>,
    /// cargo flags without `--release` (cargo check runs the release profile)
    flags: Vec<String>,
    /// "name version" of each native package
    names: Vec<String>,
    key: u64,
    selection: u64,
    dir: String,
    messages_path: String,
    lib_path: String,
    fast_mark: String,
}

/// The key a native build is stored under (module doc: the cargo flags, the resolved packages,
/// the C compiler and the target). `build` writes under it and `cached_scripts` reads it, so a
/// check reads exactly what a `--allow-c` run of the same inputs wrote.
fn plan(g: &Graph, seeds: &[usize], req: &Request) -> Plan {
    let pk = |bs: &BuildScript| g.pkg[bs.krate].clone();
    // packages whose script runs for real: the native ones and the build-dependency closure of
    // those; packages whose lib compiles for real (its host unit: the wrapper stubs a target one):
    // that closure
    let mut script_pkgs: Vec<String> = Vec::new();
    let mut lib_pkgs: Vec<String> = Vec::new();
    for &s in seeds {
        let bs = &g.build_scripts[s];
        let name = pk(bs).1;
        if !script_pkgs.contains(&name) {
            script_pkgs.push(name);
        }
        for n in dependency_packages(&g.raw, bs.build_deps.iter().map(|d| d.0).collect()) {
            if !lib_pkgs.contains(&n) {
                lib_pkgs.push(n.clone());
            }
            if !script_pkgs.contains(&n) {
                script_pkgs.push(n);
            }
        }
    }
    script_pkgs.sort_unstable();
    lib_pkgs.sort_unstable();
    // cargo flags without `--release` (cargo check runs the release profile below)
    let flags: Vec<String> = req.cargo_flags.iter().filter(|f| f.as_str() != "--release").cloned().collect();

    // ---- the key: what the native scripts' outputs depend on. Not the package the run is for,
    // and of the resolved graph only the native closure (the packages whose scripts or libs
    // cargo builds for real): two packages whose closure resolves alike share the build.
    let selection = selection_key(&script_pkgs, &lib_pkgs, &c_toolchain_for(req.triple));
    // v19: parallel per-file directory hashing + content-addressed native library reuse.
    let mut h = fnv(b"native-link-v19", 0xcbf29ce484222325);
    // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
    h = fnv(&crate::dirs::anchors_key().to_le_bytes(), h);
    h = fnv(req.triple.as_bytes(), h);
    h = fnv(&selection.to_le_bytes(), h);
    // Hash the selection cargo checks. A named bin also chooses the program's
    // link arguments (program_link), even beside a test selector.
    let flag_refs: Vec<_> = flags.iter().collect();
    for f in cargo_selection(&flag_refs) {
        h = fnv(f.as_bytes(), h);
        h = fnv(b"\0", h);
    }
    if let Some(name) = named_bin(&flag_refs) {
        h = fnv(b"\0bin\0", h);
        h = fnv(name.as_bytes(), h);
        h = fnv(b"\0", h);
    }
    h = fnv(&resolved_packages_key(g.raw.iter().filter(|u| script_pkgs.binary_search(&u.pkg.1).is_ok())).to_le_bytes(), h);
    // and the program's rustc flags, wherever cargo takes them from: the native library is linked
    // with the program's link arguments (`link_args`)
    // (values as the OS holds them: the environment need not be Unicode)
    let mut native_env: Vec<(String, Vec<u8>)> = std::env::vars_os().map(|(k, v)| (k.to_string_lossy().into_owned(), v.into_encoded_bytes())).filter(|(k, _)| {
        ["CC", "CXX", "AR", "CFLAGS", "CXXFLAGS", "CPPFLAGS", "LDFLAGS", "PKG_CONFIG", "RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS"]
            .iter().any(|prefix| k == prefix || k.starts_with(&format!("{prefix}_")))
            || (k.starts_with("CARGO_TARGET_") && (k.ends_with("_RUSTFLAGS") || k.ends_with("_LINKER")))
    }).collect();
    for (_, file) in crate::resolve::cargo_config_files(req.workspace) {
        // (vfs: a shared workspace's config is a folder mount's file)
        native_env.push((file.clone(), crate::vfs::read_to_string(&file).unwrap_or_default().into_bytes()));
    }
    native_env.sort_unstable();
    for (k, v) in native_env {
        h = fnv(k.as_bytes(), h);
        h = fnv(b"\0", h);
        h = fnv(&v, h);
        h = fnv(b"\0", h);
    }
    if !req.triple.ends_with("-msvc") {
        let cc_version = Command::new(cc()).arg("--version").output().map(|o| o.stdout).unwrap_or_default();
        h = fnv(cc_version.split(|&b| b == b'\n').next().unwrap_or(&[]), h);
    }
    // the program's linker (the native library links with it): its file as it is now, so an
    // update of the toolchain under the same name is another build. Its stamp, not its
    // `--version`: a check without --allow-c reads this key too (Mode::Cached), and must not run
    // a program the workspace's cargo config names
    if let Some(linker) = configured_linker(req.workspace, req.triple) {
        h = fnv(&linker_stamp(&linker), h);
    }
    let scripts = script_table(g, seeds);
    let mut native_packages: Vec<_> = scripts.iter().map(|s| {
        let mut features = s.features.clone();
        features.sort_unstable();
        features.dedup();
        (g.pkg[s.krate].clone(), features, g.crates[s.krate].registry, s.role)
    }).collect();
    native_packages.sort_unstable();
    native_packages.dedup();
    let mut names: Vec<String> = Vec::new();
    for ((dir, name, ver), features, registry, role) in native_packages {
        if role != NativeRole::Cargo { names.push(format!("{} {}", name, ver)); }
        h = fnv(format!("{} {} {:?} {}", name, ver, features, role.name()).as_bytes(), h);
        // a registry or git package's source is its id (the resolved packages above); a path
        // package's is its files
        if !registry {
            hash_package_dir(&dir, &mut h);
        }
    }
    // and the closure's other path packages, by their files: a workspace crate the native scripts
    // build-depend on is compiled into them (a registry or git package is its id, above)
    let native_dirs: Vec<&str> = scripts.iter().map(|s| g.pkg[s.krate].0.as_str()).collect();
    for dir in closure_path_dirs(&g.raw, &script_pkgs, &native_dirs) {
        hash_package_dir(&dir, &mut h);
    }
    names.sort_unstable();
    names.dedup();
    let dir = format!("{}/native/{:016x}", req.relax_dir, h);
    let messages_path = format!("{}/messages.jsonl", dir);
    let ext = if cfg!(target_os = "macos") { "dylib" } else if cfg!(windows) { "dll" } else { "so" };
    let lib_path = format!("{}/libnative.{}", dir, ext);
    let fast_mark = format!("{}/fast", dir);
    Plan { scripts, script_pkgs, lib_pkgs, flags, names, key: h, selection, dir, messages_path, lib_path, fast_mark }
}

/// Content hash of the inputs to `link_msvc_dll()` so edits that re-run a build script without
/// changing any compiled archive, toolchain, or link argument can reuse the already-linked DLL.
fn link_content_key(out: &Outputs, triple: &str) -> Option<u64> {
    let mut h = fnv(b"native-dll-v1", 0xcbf29ce484222325);
    h = fnv(triple.as_bytes(), h);
    h = fnv(&c_toolchain_for(triple), h);
    h = fnv(out.linker.as_deref().unwrap_or("").as_bytes(), h);
    for list in [&out.dylibs, &out.frameworks, &out.link_args, &out.search, &out.fw_search] {
        h = fnv(b"\xff", h);
        for item in list {
            h = fnv(item.as_bytes(), h);
            h = fnv(b"\0", h);
        }
    }
    h = fnv(b"\xfe", h);
    for archive in &out.archives {
        let bytes = std::fs::read(archive).ok()?;
        h = fnv(&(bytes.len() as u64).to_le_bytes(), h);
        h = fnv(&bytes, h);
    }
    Some(h)
}

fn link_cached(relax_dir: &str, lib_path: &str, out: &Outputs, triple: &str, resolvable: Resolvable) -> Result<bool, String> {
    let msvc_dll = cfg!(windows) && triple.ends_with("-msvc") && out.linker.is_none();
    let cached_path = msvc_dll.then(|| link_content_key(out, triple))
        .flatten()
        .map(|k| format!("{relax_dir}/native/linked/{k:016x}.dll"));
    if let Some(cached) = &cached_path {
        if std::path::Path::new(cached).is_file() {
            if let Some(d) = std::path::Path::new(lib_path).parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let tmp = format!("{lib_path}.tmp{}", std::process::id());
            let _ = std::fs::remove_file(&tmp);
            let linked = std::fs::hard_link(cached, &tmp).is_ok() || std::fs::copy(cached, &tmp).is_ok();
            if linked && std::fs::rename(&tmp, lib_path).is_ok() {
                return Ok(true);
            }
            let _ = std::fs::remove_file(&tmp);
        }
    }
    link(lib_path, out, triple, resolvable)?;
    if let Some(cached) = &cached_path {
        let dir = format!("{relax_dir}/native/linked");
        if std::fs::create_dir_all(&dir).is_ok() {
            let tmp = format!("{cached}.tmp{}", std::process::id());
            let _ = std::fs::remove_file(&tmp);
            if std::fs::hard_link(lib_path, &tmp).is_ok() || std::fs::copy(lib_path, &tmp).is_ok() {
                if std::fs::rename(&tmp, cached).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
            }
        }
    }
    Ok(false)
}

/// Builds the native packages `seeds` (indices into `g.build_scripts`) with cargo, or finds the
/// cached build, and links them. The error names what failed.
pub fn build(g: &Graph, seeds: &[usize], req: &Request) -> Result<Built, String> {
    let t0 = std::time::Instant::now();
    let exe = crate::dirs::loader_exe().map_err(|e| format!("this executable: {e}"))?;
    let plan = plan(g, seeds, req);
    let t_plan = t0.elapsed();
    // named before anything is read or built under it: a prune from now on keeps it
    write_root(req, &plan)?;
    let flags: Vec<&String> = plan.flags.iter().collect();
    let mut t_cargo = std::time::Duration::ZERO;
    let mut t_link = std::time::Duration::ZERO;
    let mut cached_link = false;
    let mut hit_messages = false;
    let out = match std::fs::read_to_string(&plan.messages_path).ok().and_then(|m| cached(&g.pkg, &plan.scripts, &m, &plan.lib_path)) {
        Some(out) => { hit_messages = true; out }
        None => {
            let tc0 = std::time::Instant::now();
            let m = run_cargo(g, req, &exe, &flags, &plan.script_pkgs, &plan.lib_pkgs, &plan.scripts, Tier::Fast)?;
            t_cargo = tc0.elapsed();
            let out = outputs_with(&g.pkg, &plan.scripts, &m)?;
            std::fs::create_dir_all(&plan.dir).map_err(|e| format!("{}: {}", plan.dir, e))?;
            // an earlier build's library and receipt under this key stay until this build's library
            // has linked (link writes it beside, then renames it over the old one): an executable
            // prepared with them still runs when this link fails, and no receipt is ever newer than
            // the library beside it (relax issue 160: the library went before a link that failed)
            let tl0 = std::time::Instant::now();
            if !(out.archives.is_empty() && out.dylibs.is_empty() && out.frameworks.is_empty()) {
                cached_link = link_cached(req.relax_dir, &plan.lib_path, &out, req.triple, req.resolvable)?;
            }
            t_link = tl0.elapsed();
            std::fs::write(&plan.fast_mark, b"").map_err(|e| format!("{}: {}", plan.fast_mark, e))?;
            write_beside(&plan.messages_path, m.as_bytes())?;
            out
        }
    };
    if crate::preload::trace() {
        eprintln!("boot-trace: native build: plan {:.1} ms, hit {}, cargo {:.1} ms, link {:.1} ms (cached_link={})",
            t_plan.as_secs_f64() * 1e3, hit_messages, t_cargo.as_secs_f64() * 1e3, t_link.as_secs_f64() * 1e3, cached_link);
    }
    if out.archives.is_empty() && out.dylibs.is_empty() && out.frameworks.is_empty() {
        return Ok(Built { scripts: out.scripts, lib: None });
    }
    if std::path::Path::new(&plan.fast_mark).is_file() {
        optimize_later(g, req, exe, &flags, plan.script_pkgs, plan.lib_pkgs, plan.scripts, &out, plan.lib_path.clone(), plan.fast_mark);
    }
    Ok(Built { scripts: out.scripts, lib: Some(NativeLib { path: plan.lib_path, statics: out.statics, crates: plan.names, partial: false }) })
}

/// The script outputs of the native build already cached under `req`'s key (no cargo, no link):
/// the cfgs, env and OUT_DIR a check compiles the native packages with. `None` when nothing is
/// cached, when the receipt does not cover every seed (a partial build is not a build), or when
/// the directories it names are gone. `cached` rejects the receipt of a build that did not link
/// or whose library the target no longer holds, so only a whole build is read back as one.
pub fn cached_scripts(g: &Graph, seeds: &[usize], req: &Request) -> Option<Vec<ScriptOut>> {
    cached_outputs(g, seeds, req).map(|(scripts, _)| scripts)
}

/// `cached_scripts` and the library the cached build linked (None when it linked nothing): what a
/// build script's own child run calls into.
pub fn cached_outputs(g: &Graph, seeds: &[usize], req: &Request) -> Option<(Vec<ScriptOut>, Option<NativeLib>)> {
    let plan = plan(g, seeds, req);
    let messages = std::fs::read_to_string(&plan.messages_path).ok()?;
    let out = cached(&g.pkg, &plan.scripts, &messages, &plan.lib_path)?;
    for &s in seeds {
        let (_, n, v) = &g.pkg[g.build_scripts[s].krate];
        if !out.scripts.iter().any(|o| g.pkg[o.krate].1 == *n && g.pkg[o.krate].2 == *v) {
            return None;
        }
    }
    let links = !(out.archives.is_empty() && out.dylibs.is_empty() && out.frameworks.is_empty());
    let lib = links.then(|| NativeLib { path: plan.lib_path.clone(), statics: out.statics.clone(), crates: plan.names.clone(), partial: false });
    Some((out.scripts, lib))
}

/// A script receipt (`write_receipt`): the native scripts' outputs by script path, and the library.
pub struct Receipt {
    pub scripts: Vec<ReceiptScript>,
    pub lib: Option<NativeLib>,
}

/// One native script's outputs in a script receipt, by the script's `src_path`: the key a build
/// script's own child run can match (its unit graph is a part of the run's, so it cannot
/// compute the run's key).
pub struct ReceiptScript {
    pub path: String,
    role: String,
    pub host: bool,
    pub out_dir: String,
    pub cfgs: Vec<String>,
    pub env: Vec<(String, String)>,
    pub system: Vec<(String, bool)>,
}

impl Receipt {
    /// A script's own child uses the host build of each dependency. A
    /// binary needs its target outputs and any distinct host feature set.
    /// The same path may have been only a build dependency of the test,
    /// with different compiler probes and no archives in the shared library.
    pub(crate) fn inherited_scripts(&self, g: &Graph, seeds: &[usize], binary: bool) -> Option<Vec<ScriptOut>> {
        let mut out = Vec::new();
        let required = binary.then(|| script_table(g, seeds));
        for (i, &s) in seeds.iter().enumerate() {
            let bs = &g.build_scripts[s];
            let of = |r: &ReceiptScript, host| ScriptOut {
                krate: bs.krate, host, cfgs: r.cfgs.clone(), env: r.env.clone(), out_dir: r.out_dir.clone(), system: r.system.clone(),
            };
            let mine = self.scripts.iter().filter(|r| r.path == bs.src_path);
            if let Some(scripts) = &required {
                let role = scripts[i].role;
                let mut compatible = mine.filter(|r| r.role == role.name() || (role == NativeRole::Target && r.role == NativeRole::Both.name()));
                out.push(of(compatible.clone().find(|r| !r.host)?, false));
                if g.build_scripts.iter().any(|b| b.krate == bs.krate && b.host) {
                    out.push(of(compatible.find(|r| r.host)?, true));
                }
            } else {
                out.push(of(mine.max_by_key(|r| r.host)?, false));
            }
        }
        Some(out)
    }
}

/// Writes the native scripts' outputs (those of `seeds`) and the library for the run's own
/// build-script children: `<dir>/native-scripts-<hash of the content>.json`, so equal outputs
/// are one file whose name says nothing about the run that wrote it (a script's rerun key holds
/// the name, and a name per run would run every script again on every run). Its path.
pub fn write_receipt(g: &Graph, seeds: &[usize], scripts: &[ScriptOut], lib: Option<&NativeLib>, dir: &str) -> Result<String, String> {
    let list = |items: &mut dyn Iterator<Item = String>| format!("[{}]", items.collect::<Vec<_>>().join(","));
    let mut entries = Vec::new();
    for (&s, script) in seeds.iter().zip(script_table(g, seeds)) {
        let bs = &g.build_scripts[s];
        for o in scripts.iter().filter(|o| g.pkg[o.krate] == g.pkg[bs.krate]) {
            entries.push(format!(
                "{{\"path\":{},\"role\":\"{}\",\"host\":{},\"out_dir\":{},\"cfgs\":{},\"env\":{},\"system\":{}}}",
                json_string(&bs.src_path),
                script.role.name(), o.host,
                json_string(&o.out_dir),
                list(&mut o.cfgs.iter().map(|c| json_string(c))),
                list(&mut o.env.iter().map(|(k, v)| format!("[{},{}]", json_string(k), json_string(v)))),
                list(&mut o.system.iter().map(|(k, framework)| format!("[{},{}]", json_string(k), framework))),
            ));
        }
    }
    let mut out = format!("{{\"scripts\":[{}]", entries.join(","));
    if let Some(lib) = lib {
        out.push_str(&format!(
            ",\"lib\":{{\"path\":{},\"statics\":{},\"crates\":{}}}",
            json_string(&lib.path),
            list(&mut lib.statics.iter().map(|n| json_string(n))),
            list(&mut lib.crates.iter().map(|n| json_string(n))),
        ));
    }
    out.push('}');
    let path = format!("{}/native-scripts-{:016x}.json", dir, fnv(out.as_bytes(), 0xcbf29ce484222325));
    if std::fs::read_to_string(&path).ok().as_deref() != Some(out.as_str()) {
        write_beside(&path, out.as_bytes())?;
    }
    Ok(path)
}

/// Writes the file `path` beside it, then renames it over `path`: a reader sees the old file
/// whole or the new one, and a write that fails leaves the old one.
fn write_beside(path: &str, data: &[u8]) -> Result<(), String> {
    let tmp = format!("{}.tmp{}", path, std::process::id());
    std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, path)).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {}", path, e)
    })
}

/// Whether `path` names a receipt as a run wrote it into the run dir `dir` (`write_receipt`): in
/// that folder, named by its content. A receipt named by the environment is taken only so (relax
/// issue 168); which native packages it covers is matched after (`inherited_scripts`).
pub fn receipt_in(path: &str, dir: &str) -> Result<(), String> {
    let p = std::path::Path::new(path);
    let (Some(Ok(at)), Ok(run_dir)) = (p.parent().map(std::path::Path::canonicalize), std::path::Path::new(dir).canonicalize()) else {
        return Err(format!("{path} is not in the run dir {dir}"));
    };
    if at != run_dir {
        return Err(format!("{path} is not in the run dir {dir}"));
    }
    let text = std::fs::read(p).map_err(|e| format!("{path}: {e}"))?;
    if p.file_name().and_then(|n| n.to_str()) != Some(format!("native-scripts-{:016x}.json", fnv(&text, 0xcbf29ce484222325)).as_str()) {
        return Err(format!("{path} is not a receipt as a run wrote it"));
    }
    Ok(())
}

/// A script receipt (`write_receipt`), or None when there is none to use: unreadable, or naming an
/// OUT_DIR or a library that is gone.
pub fn read_receipt(path: &str) -> Option<Receipt> {
    let text = std::fs::read_to_string(path).ok()?;
    let j = crate::json::parse(text.as_bytes()).ok()?;
    let strs = |v: Option<&crate::json::Json>| -> Vec<String> { v.map(|a| a.arr().iter().map(|x| x.str().to_string()).collect()).unwrap_or_default() };
    let mut scripts = Vec::new();
    for s in j.get("scripts")?.arr() {
        let out_dir = s.get("out_dir").map(|v| v.str().to_string()).unwrap_or_default();
        if !out_dir.is_empty() && !std::path::Path::new(&out_dir).is_dir() {
            return None;
        }
        let pairs = |k: &str| -> Vec<(&crate::json::Json, &crate::json::Json)> {
            s.get(k).map(|a| a.arr().iter().filter_map(|kv| match kv.arr() { [k, v] => Some((k, v)), _ => None }).collect()).unwrap_or_default()
        };
        scripts.push(ReceiptScript {
            path: s.get("path")?.str().to_string(),
            role: s.get("role").map(|v| v.str().to_string()).unwrap_or_default(),
            host: matches!(s.get("host"), Some(crate::json::Json::Bool(true))),
            out_dir,
            cfgs: strs(s.get("cfgs")),
            env: pairs("env").into_iter().map(|(k, v)| (k.str().to_string(), v.str().to_string())).collect(),
            system: pairs("system").into_iter().map(|(k, v)| (k.str().to_string(), matches!(v, crate::json::Json::Bool(true)))).collect(),
        });
    }
    let lib = match j.get("lib") {
        Some(l) => {
            let path = l.get("path")?.str().to_string();
            if !std::path::Path::new(&path).is_file() {
                return None;
            }
            Some(NativeLib { path, statics: strs(l.get("statics")), crates: strs(l.get("crates")), partial: false })
        }
        None => None,
    };
    Some(Receipt { scripts, lib })
}

/// The wrapper selects real builds by package name. Selecting one unit therefore
/// selects every version and host/target feature set of that name. Follow all of
/// those units' edges so none of their actual dependencies is replaced by a stub.
fn dependency_packages(raw: &[crate::unitgraph::RawUnit], mut stack: Vec<usize>) -> Vec<String> {
    let mut by_package = std::collections::HashMap::<&str, Vec<usize>>::new();
    for (i, unit) in raw.iter().enumerate() {
        by_package.entry(&unit.pkg.1).or_default().push(i);
    }
    let mut names = std::collections::BTreeSet::new();
    while let Some(i) = stack.pop() {
        let Some(unit) = raw.get(i) else { continue; };
        if !names.insert(unit.pkg.1.clone()) { continue; }
        for &i in &by_package[unit.pkg.1.as_str()] {
            stack.extend(raw[i].deps.iter().map(|d| d.0));
        }
    }
    names.into_iter().collect()
}

/// What cargo's messages say the native scripts produced.
struct Outputs {
    scripts: Vec<ScriptOut>,
    /// (OUT_DIR, the script run the receipt saw there: `run_stamp`) of each script
    runs: Vec<(String, String)>,
    /// each variable a script declared (`rerun-if-env-changed`) and its value when it ran (None:
    /// unset), as `declared_env` read them
    env: Vec<(String, Option<String>)>,
    statics: Vec<String>,
    archives: Vec<String>,
    search: Vec<String>,
    fw_search: Vec<String>,
    dylibs: Vec<String>,
    frameworks: Vec<String>,
    /// the program's link arguments (`-C link-arg`s of its binary's rustc command: RUSTFLAGS, the
    /// cargo config's rustflags, its build scripts' `rustc-link-arg`s), as cargo gave them
    link_args: Vec<String>,
    /// the linker of that same rustc command when it is a C compiler driver; `link_args` are
    /// written for it
    linker: Option<String>,
}

/// Host and target probes can differ even with identical features. A
/// host-only dependency of a cargo-built script is already linked into it.
/// A library used by a Relax script or proc macro must be available to the JIT.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum NativeRole { Cargo, Host, Target, Both }

impl NativeRole {
    fn name(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::Host => "host",
            Self::Target => "target",
            Self::Both => "both",
        }
    }
}

struct NativeScript {
    krate: usize,
    features: Vec<String>,
    role: NativeRole,
}

fn script_table(g: &Graph, seeds: &[usize]) -> Vec<NativeScript> {
    let mut stack = Vec::new();
    if seeds.iter().any(|&s| g.crates[g.build_scripts[s].krate].host_only) {
        let mut native = vec![false; g.crates.len()];
        for &s in seeds { native[g.build_scripts[s].krate] = true; }
        stack.extend(g.raw.iter().enumerate().filter_map(|(i, u)| u.proc_macro.then_some(i)));
        for bs in &g.build_scripts {
            if !native[bs.krate] && !bs.build_deps.is_empty() && crate::unitgraph::runs_script(g, bs) {
                stack.extend(bs.build_deps.iter().map(|d| d.0));
            }
        }
    }
    // Follow library edges only. Each script has its own choice of compiler.
    let mut seen = vec![false; g.raw.len()];
    let mut needed = std::collections::HashSet::new();
    while let Some(i) = stack.pop() {
        let Some(unit) = g.raw.get(i) else { continue };
        if unit.run_script || std::mem::replace(&mut seen[i], true) { continue; }
        needed.insert(&unit.pkg);
        stack.extend(unit.deps.iter().map(|d| d.0));
    }
    seeds.iter().map(|&s| {
        let bs = &g.build_scripts[s];
        let c = &g.crates[bs.krate];
        let role = if c.host_only {
            if needed.contains(&g.pkg[bs.krate]) { NativeRole::Host } else { NativeRole::Cargo }
        } else if c.host.is_some() {
            NativeRole::Both
        } else {
            NativeRole::Target
        };
        NativeScript { krate: bs.krate, features: bs.features.clone(), role }
    }).collect()
}

/// The cargo run cached under this key (`messages`, written once that run succeeded) while what
/// it names is still there: every script's OUT_DIR (generated sources the compile reads), as
/// that run left it, and the linked library when the scripts link anything. Cargo writes
/// `linked_libs` for every script, so a cfg/env-only script, which leaves no library, is reused
/// on its OUT_DIR alone. The OUT_DIRs are cargo's, in the selection's target that other keys'
/// builds share: a script that ran again since (under another key) left other files there.
fn cached(pkg: &[(String, String, String)], scripts_of: &[NativeScript], messages: &str, lib_path: &str) -> Option<Outputs> {
    let out = outputs_with(pkg, scripts_of, messages).ok()?;
    let links = !(out.archives.is_empty() && out.dylibs.is_empty() && out.frameworks.is_empty());
    let there = out.scripts.iter().all(|s| std::path::Path::new(&s.out_dir).is_dir()) && (!links || std::path::Path::new(lib_path).is_file());
    let same_runs = out.runs.iter().all(|(dir, seen)| !seen.is_empty() && *seen == run_stamp(dir));
    // a variable a script reads is one of its inputs, as cargo has it: another value runs it again
    // (relax review B-M5: OPENSSL_DIR pointed at another OpenSSL, and the library built against
    // the old one stayed linked)
    let same_env = out.env.iter().all(|(k, v)| std::env::var(k).ok() == *v);
    (there && same_runs && same_env).then_some(out)
}

/// cargo's record of the script run that left `out_dir`: the script's stdout, which cargo writes
/// after every run, beside OUT_DIR (`build/<pkg>-<hash>/output`) or, in cargo's newer build-dir
/// layout, in the run folder beside it (`build/<pkg>/<hash>/run/stdout`). Read only beside
/// OUT_DIR, no run matched its receipt under the newer layout, and every warm `--allow-c` run
/// built its native code again (11-14).
fn script_stdout(out_dir: &str) -> std::path::PathBuf {
    let out = std::path::Path::new(out_dir);
    let output = out.with_file_name("output");
    if output.is_file() { output } else { out.with_file_name("run").join("stdout") }
}

/// The variables the script run that left `out_dir` declared with `rerun-if-env-changed` (its
/// stdout, [`script_stdout`]), each once, with this process's value (None: unset): cargo gives the
/// script this environment.
fn declared_env(out_dir: &str) -> Vec<(String, Option<String>)> {
    let output = std::fs::read_to_string(script_stdout(out_dir)).unwrap_or_default();
    let mut names: Vec<&str> = output.lines().filter_map(|l| {
        l.strip_prefix("cargo::").or_else(|| l.strip_prefix("cargo:"))?.strip_prefix("rerun-if-env-changed=")
    }).map(str::trim_end).collect();
    names.sort_unstable();
    names.dedup();
    names.into_iter().map(|k| (k.to_string(), std::env::var(k).ok())).collect()
}

/// The script run that left `out_dir` as it is: its stdout ([`script_stdout`]), by length and
/// modification time. Empty when there is none.
fn run_stamp(out_dir: &str) -> String {
    std::fs::metadata(script_stdout(out_dir)).ok().and_then(|m| {
        let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(format!("{}.{}", m.len(), t.as_nanos()))
    }).unwrap_or_default()
}

fn outputs_with(pkg: &[(String, String, String)], scripts_of: &[NativeScript], messages: &str) -> Result<Outputs, String> {

    // ---- what cargo's scripts produced
    let mut scripts = Vec::new();
    let mut statics: Vec<String> = Vec::new();
    // each static library with the search paths of the script that named it: the copy that script
    // built (a bundled sqlite in its OUT_DIR) wins over one of the same name in a path another
    // script added (on Linux, the system's non-PIC libsqlite3.a in the path fontconfig's script
    // adds); and the script's package (its `pkg` index: the archives' order)
    let mut static_homes: Vec<(String, bool, Vec<String>, usize)> = Vec::new();
    let mut archives: Vec<String> = Vec::new();
    let mut search: Vec<String> = Vec::new();
    let mut fw_search: Vec<String> = Vec::new();
    let mut dylibs: Vec<String> = Vec::new();
    let mut frameworks: Vec<String> = Vec::new();
    let mut runs: Vec<(String, String)> = Vec::new();
    let mut env_seen: Vec<(String, Option<String>)> = Vec::new();
    let mut link_args: Vec<String> = Vec::new();
    let mut linker: Option<String> = None;
    for line in messages.lines() {
        let j = crate::json::parse(line.as_bytes()).map_err(|e| format!("cargo message: {e}"))?;
        if let Some(a) = j.get("relax_link_args") {
            link_args = a.arr().iter().map(|x| x.str().to_string()).collect();
            linker = j.get("relax_linker").map(|l| l.str()).filter(|l| !l.is_empty()).map(str::to_string);
            continue;
        }
        let (n, v) = id_name_version(j.get("package_id").map(|p| p.str()).unwrap_or(""));
        let mut matches = scripts_of.iter().filter(|s| {
            let p = &pkg[s.krate];
            p.1 == n && p.2 == v
        });
        let Some(s) = matches.next() else { continue };
        if matches.any(|other| pkg[other.krate] != pkg[s.krate] && other.role != s.role) {
            return Err(format!("native build: ambiguous host and target outputs for {n} {v} from different sources"));
        }
        let strs = |k: &str| -> Vec<String> { j.get(k).map(|a| a.arr().iter().map(|x| x.str().to_string()).collect()).unwrap_or_default() };
        let mut out = ScriptOut { krate: s.krate, host: matches!(j.get("relax_host"), Some(crate::json::Json::Bool(true))), cfgs: strs("cfgs"), env: Vec::new(), out_dir: j.get("out_dir").map(|o| o.str().to_string()).unwrap_or_default(), system: Vec::new() };
        runs.push((out.out_dir.clone(), j.get("relax_run").map(|r| r.str().to_string()).unwrap_or_default()));
        for kv in j.get("relax_env").map(|e| e.arr()).unwrap_or(&[]) {
            if let [k, v] = kv.arr() {
                env_seen.push((k.str().to_string(), matches!(v, crate::json::Json::Str(_)).then(|| v.str().to_string())));
            }
        }
        if let Some(e) = j.get("env") {
            for kv in e.arr() {
                if let [k, v] = kv.arr() {
                    out.env.push((k.str().to_string(), v.str().to_string()));
                }
            }
        }
        if out.host || s.role == NativeRole::Cargo {
            scripts.push(out);
            continue;
        }
        let mut own_search: Vec<String> = Vec::new();
        for p in strs("linked_paths") {
            match p.split_once('=') {
                Some(("framework", d)) => fw_search.push(d.to_string()),
                Some((_, d)) => {
                    search.push(d.to_string());
                    own_search.push(d.to_string());
                }
                None => {
                    search.push(p.clone());
                    own_search.push(p);
                }
            }
        }
        for l in strs("linked_libs") {
            let (raw_kind, raw_name) = match l.split_once('=') {
                Some((k, n)) => (k, n),
                None => ("", l.as_str()),
            };
            let (kind, mods) = match raw_kind.split_once(':') {
                Some((k, m)) => (k, m),
                None => (raw_kind, ""),
            };
            let verbatim = mods.split(',').any(|m| m == "+verbatim");
            let no_bundle = mods.split(',').any(|m| m == "-bundle");
            let name = raw_name.split(':').next().unwrap_or(raw_name).to_string();
            match kind {
                "static" if !no_bundle => {
                    static_homes.push((name.clone(), verbatim, own_search.clone(), s.krate));
                    statics.push(name);
                }
                "framework" => {
                    frameworks.push(name.clone());
                    out.system.push((name, true));
                }
                "raw-dylib" => {
                    out.system.push((name, false));
                }
                _ => {
                    dylibs.push(name.clone());
                    out.system.push((name, false));
                }
            }
        }
        scripts.push(ScriptOut { ..out });
    }
    // The messages come in the order cargo's scripts finished, which changes from build to build.
    // The link takes a symbol two archives define from the first of them (link: every defined
    // global is a root, and ld64 and GNU ld alike take it from the first archive that has it), so
    // the archives go in the packages' order (name, version, folder), each script's own libraries
    // in the order it named them: the same for every build.
    static_homes.sort_by(|a, b| {
        let (p, q) = (&pkg[a.3], &pkg[b.3]);
        (&p.1, &p.2, &p.0).cmp(&(&q.1, &q.2, &q.0))
    });
    // the out dirs of the scripts hold archives too (cc's output is `native=<out_dir>`)
    for (name, verbatim, own_search, _) in &static_homes {
        let candidates: Vec<String> = if *verbatim {
            vec![name.clone()]
        } else if cfg!(windows) {
            vec![format!("{name}.lib"), format!("lib{name}.a"), format!("lib{name}.lib")]
        } else {
            vec![format!("lib{name}.a")]
        };
        let found = own_search.iter().chain(search.iter()).find_map(|d| {
            candidates.iter().map(|file| format!("{d}/{file}")).find(|p| std::path::Path::new(p).is_file())
        });
        match found {
            Some(p) => {
                if !archives.contains(&p) {
                    archives.push(p);
                }
            }
            None => return Err(format!("--allow-c: a native build script links static library `{}` ({}), but it is in none of its search paths ({})", name, candidates.join(" / "), search.join(", "))),
        }
    }
    Ok(Outputs { scripts, runs, env: env_seen, statics, archives, search, fw_search, dylibs, frameworks, link_args, linker })
}

#[derive(Clone, Copy, PartialEq)]
enum Tier {
    /// opt-level 0: what a start waits for
    Fast,
    /// the release opt-level, built in the background for later starts
    Optimized,
}

static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The optimized tier of a first-tier library (module doc), on a background thread: cargo with
/// the release opt-level in its own target, then, when its scripts said what the first tier's
/// did, its archives linked over `lib_path` (the running process keeps the library it loaded).
/// Once per process; a process that ends first leaves it to the next start (cargo resumes).
#[allow(clippy::too_many_arguments)]
fn optimize_later(g: &Graph, req: &Request, exe: std::path::PathBuf, flags: &[&String], script_pkgs: Vec<String>, lib_pkgs: Vec<String>, scripts: Vec<NativeScript>, fast: &Outputs, lib_path: String, fast_mark: String) {
    if STARTED.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    // what the thread needs, owned: the graph's script and package tables and the request
    let pkg: Vec<(String, String, String)> = g.pkg.clone();
    let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
    let (workspace, package, relax_dir, triple, resolvable) = (req.workspace.to_string(), req.package.to_string(), req.relax_dir.to_string(), req.triple.to_string(), req.resolvable);
    let said = |o: &Outputs| -> Vec<(usize, bool, Vec<String>, Vec<(String, String)>)> {
        let mut v: Vec<_> = o.scripts.iter().map(|s| (s.krate, s.host, s.cfgs.clone(), s.env.clone())).collect();
        v.sort_unstable();
        v
    };
    let want = said(fast);
    let _ = relax_base::run_threads::spawn("run-native-opt", move || {
        let _z = crate::zone_alloc::compiler_thread();
        let flag_refs: Vec<&String> = flags.iter().collect();
        let m = match run_cargo_with(&pkg, &scripts, &workspace, &package, &relax_dir, &triple, &exe, &flag_refs, &script_pkgs, &lib_pkgs, Tier::Optimized) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("relax: --allow-c: the optimized native build failed (the opt-level 0 library stays): {}", e.lines().next().unwrap_or(""));
                return;
            }
        };
        let o = match outputs_with(&pkg, &scripts, &m) {
            Ok(o) => o,
            Err(e) => { eprintln!("relax: --allow-c: the optimized native build: {}", e); return; }
        };
        if said(&o) != want {
            eprintln!("relax: --allow-c: the optimized native build's scripts said other cfgs or env than the first build's: its library is not taken");
            let _ = std::fs::remove_file(&fast_mark);
            return;
        }
        let tmp = format!("{}.opt{}", lib_path, std::process::id());
        if link(&tmp, &o, &triple, resolvable).is_ok() && std::fs::rename(&tmp, &lib_path).is_ok() {
            let _ = std::fs::remove_file(&fast_mark);
            
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn run_cargo(g: &Graph, req: &Request, exe: &std::path::Path, flags: &[&String], script_pkgs: &[String], lib_pkgs: &[String], scripts: &[NativeScript], tier: Tier) -> Result<String, String> {
    if tier == Tier::Fast && !req.quiet {
        eprintln!("relax run: --allow-c: building native dependencies with cargo (opt-level 0 now, optimized in the background; cached afterwards): {}", script_pkgs.iter().take(8).cloned().collect::<Vec<_>>().join(", "));
    }
    run_cargo_with(&g.pkg, scripts, req.workspace, req.package, req.relax_dir, req.triple, exe, flags, script_pkgs, lib_pkgs, tier)
}

/// The workspace lockfiles this process's own native builds keep: cargo brings the lock up to date,
/// and makes one in a tree without it (module doc). Per lockfile, how many cargo runs of theirs are
/// on it now, and its stamp (modified time, length) as the last of them left it. That lock is the
/// run's own doing, no edit of the person's: the live watcher takes it as it is (reload.rs; a
/// fixture's first run made its lock beside the running program, and the watcher said "1
/// manifest(s) changed" in the program's output).
static OWN_LOCKS: std::sync::Mutex<Vec<OwnLock>> = std::sync::Mutex::new(Vec::new());

type Stamp = Option<(std::time::SystemTime, u64)>;

struct OwnLock {
    path: std::path::PathBuf,
    running: u32,
    left: Stamp,
}

/// What this process's own native builds did to the lockfile `path` ([`OWN_LOCKS`]).
#[derive(Debug, PartialEq)]
pub enum OwnLockState {
    /// a cargo of theirs runs on it now: what the file says may still change
    Building,
    /// the stamp it had when the last of them returned
    Left(Stamp),
}

/// [`OwnLockState`] of `path`; None when no native build of this process ran cargo on it.
pub fn own_lock(path: &str) -> Option<OwnLockState> {
    let path = std::path::Path::new(path);
    let locks = OWN_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks.iter().find(|l| l.path == path).map(|l| if l.running > 0 { OwnLockState::Building } else { OwnLockState::Left(l.left) })
}

/// One cargo run's hold on its workspace's lockfile ([`OWN_LOCKS`]): from before cargo starts to
/// the lock's stamp once cargo has returned, whichever way the build ends.
struct LockRun(std::path::PathBuf);

impl LockRun {
    fn start(workspace: &str) -> LockRun {
        let path = std::path::Path::new(workspace).join("Cargo.lock");
        let mut locks = OWN_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        match locks.iter_mut().find(|l| l.path == path) {
            Some(l) => l.running += 1,
            None => locks.push(OwnLock { path: path.clone(), running: 1, left: None }),
        }
        LockRun(path)
    }
}

impl Drop for LockRun {
    fn drop(&mut self) {
        let left = std::fs::metadata(&*crate::vfs::on_disk(&self.0.to_string_lossy())).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
        let mut locks = OWN_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        // (a run's end in place may have cleared the list while this cargo ran)
        match locks.iter_mut().find(|l| l.path == self.0) {
            Some(l) => { l.running = l.running.saturating_sub(1); l.left = left; }
            None => locks.push(OwnLock { path: self.0.clone(), running: 0, left }),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_cargo_with(pkg: &[(String, String, String)], scripts_of: &[NativeScript], workspace: &str, package: &str, relax_dir: &str, triple: &str, exe: &std::path::Path,
    flags: &[&String], script_pkgs: &[String], lib_pkgs: &[String], tier: Tier) -> Result<String, String> {
    // (cargo metadata and cargo check below may each write the lock)
    let _lock = LockRun::start(workspace);
    // Cargo does not track the wrapper's selection environment. An empty stub
    // from another selection must never count as a fresh real library.
    let selection = selection_key(script_pkgs, lib_pkgs, &c_toolchain_for(triple));
    let target = match tier { Tier::Fast => format!("{}/native/cargo-target/{selection:016x}", relax_dir), Tier::Optimized => format!("{}/native/cargo-target-opt/{selection:016x}", relax_dir) };
    let target = std::path::absolute(&target).map_err(|e| format!("native target directory: {e}"))?;
    // Cargo can put intermediate files outside target_directory when CARGO_BUILD_BUILD_DIR or
    // `[build] build-dir` is configured. Only invoke `cargo metadata` to resolve that root when
    // such configuration may be present; otherwise the build directory equals `target`.
    let may_have_build_dir = std::env::var_os("CARGO_BUILD_BUILD_DIR").is_some_and(|v| !v.is_empty())
        || crate::resolve::cargo_config_files(workspace).iter().any(|(_, file)| {
            crate::vfs::read_to_string(file).is_ok_and(|t| t.contains("build-dir") || t.contains("build_dir"))
        });
    let build = if may_have_build_dir {
        let metadata = Command::new("cargo")
            .args(["metadata", "--format-version", "1", "--no-deps"])
            .current_dir(&*crate::vfs::on_disk(workspace))
            .env("CARGO_TARGET_DIR", &target)
            .output().map_err(|e| format!("native build directory: {e}"))?;
        if !metadata.status.success() {
            return Err(format!("native build directory: {}", String::from_utf8_lossy(&metadata.stderr)));
        }
        let metadata = crate::json::parse(&metadata.stdout)?;
        metadata.get("build_directory").map(|v| std::path::PathBuf::from(v.str()))
            .filter(|p| p != &target)
            .map(|p| p.join("relax-native").join(match tier { Tier::Fast => "fast", Tier::Optimized => "optimized" }).join(format!("{selection:016x}")))
            .unwrap_or_else(|| target.clone())
    } else {
        target.clone()
    };
    // the program's link arguments: the wrapper writes them here, a file per binary or test
    // harness. A folder of its own per cargo run: the program's stubs depend on its name
    // (wrapper), so cargo runs them again, and they say the link arguments, even when nothing else
    // changed
    let run_id = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let link_dir = build.join(format!("relax-link-args.{}.{run_id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&link_dir);
    std::fs::create_dir_all(&link_dir).map_err(|e| format!("{}: {e}", link_dir.display()))?;
    let mut cmd = Command::new("cargo");
    // cargo runs in the real workspace: nothing of this run crosses
    crate::progenv::scrub_run_facts(&mut cmd);
    match tier {
        // the scripts see OPT_LEVEL=0 (cc and cmake compile the C unoptimized)
        Tier::Fast => { cmd.env("CARGO_PROFILE_RELEASE_OPT_LEVEL", "0"); }
        // beside the program: two jobs
        Tier::Optimized => { cmd.env("CARGO_BUILD_JOBS", "2"); }
    }
    cmd.args(["check", "--release", "--message-format=json", "-p", package]);
    let cargo_flags = cargo_selection(flags);
    if !cargo_flags.iter().any(|f| f == "--target" || f.starts_with("--target=")) {
        cmd.args(["--target", triple]);
    }
    // (a shared workspace's folder is a folder mount, vfs.rs: cargo builds in its checkout)
    cmd.current_dir(&*crate::vfs::on_disk(workspace))
        .args(cargo_flags)
        .env("CARGO_TARGET_DIR", &target)
        .env("CARGO_BUILD_BUILD_DIR", &build)
        .env("CARGO_INCREMENTAL", "0")
        .env("RUSTC_WRAPPER", exe)
        .env("RELAX_NATIVE_SCRIPTS", script_pkgs.join(","))
        .env("RELAX_NATIVE_LIBS", lib_pkgs.join(","))
        .env("RUSTC", exe)
        .env("RELAX_NATIVE_RUSTC", "rustc")
        .env("RELAX_NATIVE_TARGET", triple)
        .env("RELAX_NATIVE_BUILD_DIR", &build)
        .env("RELAX_NATIVE_LINK_ARGS", &link_dir)
        .env_remove("RELAX_AS_RUSTC")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = cmd.output();
    let (link_args, linker) = program_link(&link_dir, package, flags);
    let _ = std::fs::remove_dir_all(&link_dir);
    let out = out.map_err(|e| format!("--allow-c needs cargo on PATH to build the native dependencies ({}): {e}", package))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        // cargo's own messages; a native script's failure is in `compiler-message`s and stderr
        let err = String::from_utf8_lossy(&out.stderr);
        let diagnostics: Vec<String> = stdout.lines().filter_map(|line| {
            let j = crate::json::parse(line.as_bytes()).ok()?;
            if j.get("reason")?.str() != "compiler-message" { return None; }
            let message = j.get("message")?;
            if message.get("level")?.str() != "error" { return None; }
            Some(message.get("rendered").filter(|s| !s.str().is_empty())
                .or_else(|| message.get("message"))?.str().to_string())
        }).collect();
        return Err(format!("--allow-c: cargo failed building the native dependencies ({}):\n{}\n{}", script_pkgs.join(", "), diagnostics.join("\n"), err));
    }
    // the feature cross-check, and the messages worth keeping. A package can be built twice, for
    // the host (build scripts, proc macros) and for the target, with features of their own
    // (resolver 2): each of our scripts' feature sets must be one cargo built.
    // Cargo emits both host and target outputs for a shared dependency. Keep
    // their cfgs/env separate: proc macros need host-feature outputs, and the
    // application needs target-feature outputs. Link only target archives when
    // both sides built the same native package.
    let target_scripts: Vec<String> = stdout.lines().filter_map(|line| {
        let j = crate::json::parse(line.as_bytes()).ok()?;
        if j.get("reason")?.str() != "build-script-executed" { return None; }
        is_target_out_dir(j.get("out_dir")?.str(), &build, triple)
            .then(|| j.get("package_id").map(|id| id.str().to_string())).flatten()
    }).collect();
    let mut keep = String::new();
    let mut cargo_sets: Vec<(String, String, Vec<String>)> = Vec::new();
    for line in stdout.lines() {
        let Ok(j) = crate::json::parse(line.as_bytes()) else { continue };
        let reason = j.get("reason").map(|r| r.str()).unwrap_or("");
        let (n, v) = id_name_version(j.get("package_id").map(|p| p.str()).unwrap_or(""));
        let seeded = scripts_of.iter().any(|s| {
            let p = &pkg[s.krate];
            p.1 == n && p.2 == v
        });
        if !seeded {
            continue;
        }
        match reason {
            "build-script-executed" => {
                let target_output = j.get("out_dir").is_some_and(|out| is_target_out_dir(out.str(), &build, triple));
                let host_output = !target_output && j.get("package_id").is_some_and(|id| target_scripts.iter().any(|p| p == id.str()));
                let body = line.trim_start().strip_prefix('{').ok_or("cargo build-script message is not an object")?;
                keep.push_str(if host_output { "{\"relax_host\":true," } else { "{\"relax_host\":false," });
                // the script run this message reports (`cached`): its OUT_DIR is shared with
                // other keys' builds of the selection
                let stamp = j.get("out_dir").map(|out| run_stamp(out.str())).unwrap_or_default();
                keep.push_str(&format!("\"relax_run\":\"{stamp}\","));
                // and the variables it declared (`rerun-if-env-changed`) with the values it ran
                // with (`cached`)
                let declared = j.get("out_dir").map(|out| declared_env(out.str())).unwrap_or_default();
                let pairs: Vec<String> = declared.iter().map(|(k, v)| {
                    format!("[{},{}]", json_string(k), v.as_deref().map_or("null".to_string(), json_string))
                }).collect();
                keep.push_str(&format!("\"relax_env\":[{}],", pairs.join(",")));
                keep.push_str(body);
                keep.push('\n');
            }
            "compiler-artifact" => {
                let is_lib = j.get("target").and_then(|t| t.get("kind")).is_some_and(|k| k.arr().iter().any(|x| x.str() == "lib" || x.str() == "rlib"));
                if is_lib {
                    let mut cargo_feats: Vec<String> = j.get("features").map(|a| a.arr().iter().map(|x| x.str().to_string()).collect()).unwrap_or_default();
                    cargo_feats.sort_unstable();
                    cargo_sets.push((n.clone(), v.clone(), cargo_feats));
                }
            }
            _ => {}
        }
    }
    for s in scripts_of {
        let p = &pkg[s.krate];
        let built: Vec<&Vec<String>> = cargo_sets.iter().filter(|c| c.0 == p.1 && c.1 == p.2).map(|c| &c.2).collect();
        if built.is_empty() {
            continue;
        }
        let mut ours = s.features.clone();
        ours.sort_unstable();
        if !built.iter().any(|c| **c == ours) {
            return Err(format!("--allow-c: cargo and Relax resolve `{} {}` with different features (cargo {:?}, relax {:?})", p.1, p.2, built, ours));
        }
    }
    keep.push_str(&format!("{{\"relax_link_args\":[{}],\"relax_linker\":{}}}\n", link_args.iter().map(|a| json_string(a)).collect::<Vec<_>>().join(","), json_string(linker.as_deref().unwrap_or(""))));
    Ok(keep)
}

/// The link arguments and C compiler linker the wrapper saw on the rustc command of the program
/// (`wrapper`, a file per crate of the package's binaries and test harnesses): the binary `--bin`
/// names, else the crate named after the package, else what they all say alike. The first line is
/// the linker (empty for none), and the remaining non-empty lines are its arguments.
fn program_link(dir: &std::path::Path, package: &str, flags: &[&String]) -> (Vec<String>, Option<String>) {
    let units: Vec<(String, String)> = std::fs::read_dir(dir).into_iter().flatten().flatten()
        .filter_map(|e| Some((e.file_name().to_str()?.to_string(), std::fs::read_to_string(e.path()).ok()?))).collect();
    let named = named_bin(flags).unwrap_or(package).replace('-', "_");
    let alike = units.first().filter(|(_, t)| units.iter().all(|(_, u)| u == t));
    let text = units.iter().find(|(n, _)| *n == named).or(alike).map_or("", |(_, t)| t.as_str());
    let mut lines = text.lines();
    let linker = lines.next().filter(|l| !l.is_empty()).map(str::to_string);
    (lines.filter(|l| !l.is_empty()).map(str::to_string).collect(), linker)
}

fn named_bin<'a>(flags: &[&'a String]) -> Option<&'a str> {
    flags.iter().position(|f| f.as_str() == "--bin").and_then(|i| flags.get(i + 1)).map(|b| b.as_str())
        .or_else(|| flags.iter().find_map(|f| f.strip_prefix("--bin=")))
}

/// The program's linker when rustc drives it as a C compiler. The last linker and linker flavour
/// options win; an explicit flavour decides, otherwise its file stem and the target's default
/// do, as in rustc. An absent or empty linker, or a flavour without a C compiler driver, gives
/// none, so the native library keeps cc.
fn linker_of(args: &[String]) -> Option<String> {
    let mut linker = None;
    let mut flavor = None;
    let mut target = "";
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let value = if a == "--target" {
            i += 1;
            target = args.get(i).map(String::as_str).unwrap_or("");
            None
        } else if let Some(t) = a.strip_prefix("--target=") {
            target = t;
            None
        } else if a == "-C" || a == "--codegen" {
            i += 1;
            args.get(i).map(String::as_str)
        } else {
            a.strip_prefix("-C").or_else(|| a.strip_prefix("--codegen="))
        };
        if let Some(v) = value.map(str::trim_start) {
            if let Some(l) = v.strip_prefix("linker=") {
                linker = Some(l);
            } else if let Some(f) = v.strip_prefix("linker-flavor=") {
                flavor = Some(f);
            }
        }
        i += 1;
    }
    let linker = linker.filter(|l| !l.is_empty())?;
    let driver = if let Some(flavor) = flavor {
        matches!(flavor, "gcc" | "gnu-cc" | "gnu-lld-cc" | "darwin-cc" | "darwin-lld-cc" | "unix-cc")
    } else {
        let stem = std::path::Path::new(linker).file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if matches!(stem, "cc" | "c++" | "gcc" | "g++" | "clang" | "clang++")
            || ["-cc", "-gcc", "-g++", "-clang", "-clang++"].iter().any(|&s| stem.ends_with(s)) {
            true
        } else if matches!(stem, "ld" | "lld" | "rust-lld" | "wasm-ld" | "link" | "lld-link" | "emcc")
            || stem.starts_with("ld.") || stem.starts_with("ld64") || stem.ends_with("-ld") || stem.ends_with("-wasm-ld") {
            false
        } else {
            !target.ends_with("-msvc") && !target.contains("-uefi") && !target.starts_with("wasm")
        }
    };
    driver.then(|| linker.to_string())
}

/// The `-C link-arg=` / `-C link-args=` values of a rustc command line, in order.
fn link_args_of(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let value = if a == "-C" || a == "--codegen" {
            i += 1;
            args.get(i).map(String::as_str)
        } else {
            a.strip_prefix("-C").or_else(|| a.strip_prefix("--codegen="))
        };
        if let Some(v) = value {
            if let Some(x) = v.strip_prefix("link-arg=") {
                out.push(x.to_string());
            } else if let Some(x) = v.strip_prefix("link-args=") {
                out.extend(x.split_whitespace().map(str::to_string));
            }
        }
        i += 1;
    }
    out
}

/// `s` as a JSON string literal.
fn json_string(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// The cargo selection of a native build (its own cargo target): the packages whose scripts and
/// libraries cargo builds for real, and the C toolchain they are built with (`c_toolchain`).
fn selection_key(scripts: &[String], libs: &[String], toolchain: &[u8]) -> u64 {
    let mut h = fnv(b"target-compiler-probes-v6-toolchain", 0xcbf29ce484222325);
    for list in [scripts, libs] {
        h = fnv(b"\xff", h);
        for name in list { h = fnv(name.as_bytes(), h); h = fnv(b"\0", h); }
    }
    h = fnv(b"\xff", h);
    fnv(toolchain, h)
}

/// The C toolchain a native build runs, as `cc --version` names it (the compiler's version and,
/// for clang, the folder it is installed in); empty without a C compiler. Read once per run.
/// Build scripts write the toolchain's paths into what they print and leave (a link search path
/// into the compiler's runtime folder, a CMake cache naming the compiler), and cargo does not run a
/// script again when the toolchain changes: after a toolchain update those outputs named folders
/// the update had removed. Another toolchain is another selection, whose scripts run.
static C_TOOLCHAIN: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

fn c_toolchain() -> &'static [u8] {
    C_TOOLCHAIN.get_or_init(|| {
        let out = Command::new(cc()).arg("--version").stdin(Stdio::null()).stderr(Stdio::null()).output();
        crate::zone_alloc::kept_with(|| out.map(|o| o.stdout).unwrap_or_default())
    })
}

fn c_toolchain_for(triple: &str) -> Vec<u8> {
    if triple.ends_with("-msvc") {
        let (vc_dir, lib_dirs) = find_msvc_tools(triple);
        let mut stamp = Vec::new();
        if let Some(dir) = &vc_dir {
            stamp.extend_from_slice(dir.to_string_lossy().as_bytes());
            stamp.push(0);
            let arch = msvc_arch(triple);
            let cl = dir.join("bin").join(format!("Host{arch}")).join(arch).join("cl.exe");
            stamp.extend_from_slice(&linker_stamp(&cl.to_string_lossy()));
            stamp.push(0);
        }
        for dir in &lib_dirs {
            stamp.extend_from_slice(dir.to_string_lossy().as_bytes());
            stamp.push(0);
        }
        stamp
    } else {
        c_toolchain().to_vec()
    }
}

fn msvc_arch(triple: &str) -> &'static str {
    if triple.starts_with("aarch64") { "arm64" } else { "x64" }
}

fn parse_dotted_version(s: &str) -> Option<Vec<u32>> {
    let parts: Vec<u32> = s.split('.').map(str::parse::<u32>).collect::<Result<_, _>>().ok()?;
    (!parts.is_empty()).then_some(parts)
}

/// Discovers the newest installed MSVC `VC\Tools\MSVC\<ver>` directory and the system library
/// search directories (`%LIB%`, MSVC `lib\<arch>`, Windows SDK `um\<arch>` and `ucrt\<arch>`).
/// Performs only filesystem metadata lookups (no subprocesses), so it is safe in `Mode::Cached`.
fn find_msvc_tools(triple: &str) -> (Option<std::path::PathBuf>, Vec<std::path::PathBuf>) {
    let arch = msvc_arch(triple);
    let mut vc_dir: Option<std::path::PathBuf> = std::env::var_os("VCToolsInstallDir")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|p| p.join("lib").join(arch).is_dir());

    if vc_dir.is_none() {
        let mut candidates: Vec<(Vec<u32>, std::path::PathBuf)> = Vec::new();
        for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
            let Some(root) = std::env::var_os(env_key).filter(|v| !v.is_empty()) else { continue };
            let vs_root = std::path::PathBuf::from(root).join("Microsoft Visual Studio");
            for year in std::fs::read_dir(&vs_root).into_iter().flatten().flatten() {
                if !year.file_type().is_ok_and(|t| t.is_dir()) { continue; }
                for edition in std::fs::read_dir(year.path()).into_iter().flatten().flatten() {
                    if !edition.file_type().is_ok_and(|t| t.is_dir()) { continue; }
                    let msvc_root = edition.path().join("VC").join("Tools").join("MSVC");
                    for ver in std::fs::read_dir(&msvc_root).into_iter().flatten().flatten() {
                        let Some(ver_str) = ver.file_name().into_string().ok() else { continue };
                        let Some(parsed) = parse_dotted_version(&ver_str) else { continue };
                        let path = ver.path();
                        if path.join("lib").join(arch).is_dir() {
                            candidates.push((parsed, path));
                        }
                    }
                }
            }
        }
        vc_dir = candidates.into_iter().max_by(|(a, _), (b, _)| a.cmp(b)).map(|(_, p)| p);
    }

    let mut dirs = Vec::new();
    let mut push_unique = |p: std::path::PathBuf| {
        if !p.as_os_str().is_empty() && !dirs.iter().any(|d: &std::path::PathBuf| d == &p) {
            dirs.push(p);
        }
    };
    if let Some(lib) = std::env::var_os("LIB") {
        for p in std::env::split_paths(&lib) {
            push_unique(p);
        }
    }
    if let Some(vc) = &vc_dir {
        let vc_lib = vc.join("lib").join(arch);
        if vc_lib.is_dir() {
            push_unique(vc_lib);
        }
    }
    let mut sdk_added = false;
    if let (Some(sdk_dir), Some(sdk_ver)) = (
        std::env::var_os("WindowsSdkDir").filter(|v| !v.is_empty()),
        std::env::var_os("WindowsSDKVersion").filter(|v| !v.is_empty()),
    ) {
        let ver_clean = sdk_ver.to_string_lossy().trim_matches(['\\', '/']).to_string();
        let base = std::path::PathBuf::from(sdk_dir).join("Lib").join(ver_clean);
        if base.join("um").join(arch).is_dir() {
            push_unique(base.join("um").join(arch));
            if base.join("ucrt").join(arch).is_dir() {
                push_unique(base.join("ucrt").join(arch));
            }
            sdk_added = true;
        }
    }
    if !sdk_added {
        if let Some(root) = std::env::var_os("ProgramFiles(x86)").filter(|v| !v.is_empty()) {
            let kits = std::path::PathBuf::from(root).join(r"Windows Kits\10\Lib");
            let newest = std::fs::read_dir(&kits).into_iter().flatten().flatten().filter_map(|e| {
                let ver = parse_dotted_version(&e.file_name().into_string().ok()?)?;
                let path = e.path();
                path.join("um").join(arch).is_dir().then_some((ver, path))
            }).max_by(|(a, _), (b, _)| a.cmp(b));
            if let Some((_, path)) = newest {
                push_unique(path.join("um").join(arch));
                if path.join("ucrt").join(arch).is_dir() {
                    push_unique(path.join("ucrt").join(arch));
                }
            }
        }
    }
    (vc_dir, dirs)
}

/// Locates an MSVC-compatible linker (`link.exe` from Visual Studio, `lld-link.exe` on PATH, or
/// rustc's bundled `lld-link.exe` / `rust-lld.exe -flavor link`). Never falls back to a bare
/// `link` on PATH because MSYS2/Git Bash ships GNU coreutils `link.exe`.
fn find_msvc_linker(triple: &str, vc_dir: Option<&std::path::Path>) -> Option<(std::path::PathBuf, Vec<&'static str>)> {
    let arch = msvc_arch(triple);
    let host_arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
    if let Some(vc) = vc_dir {
        let link_exe = vc.join("bin").join(format!("Host{host_arch}")).join(arch).join("link.exe");
        if link_exe.is_file() {
            return Some((link_exe, Vec::new()));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("lld-link.exe");
            if candidate.is_file() {
                return Some((candidate, Vec::new()));
            }
        }
    }
    let sysroot_out = Command::new("rustc").args(["--print", "sysroot"]).output().ok()?;
    if sysroot_out.status.success() {
        let sysroot = String::from_utf8_lossy(&sysroot_out.stdout).trim().to_string();
        let bin_dir = std::path::PathBuf::from(sysroot).join("lib").join("rustlib").join(triple).join("bin");
        let lld_link = bin_dir.join("gcc-ld").join("lld-link.exe");
        if lld_link.is_file() {
            return Some((lld_link, Vec::new()));
        }
        let rust_lld = bin_dir.join("rust-lld.exe");
        if rust_lld.is_file() {
            return Some((rust_lld, vec!["-flavor", "link"]));
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CoffSymbol {
    is_tls: bool,
    is_data: bool,
}

struct CoffArchiveSummary {
    symbols: std::collections::BTreeMap<String, CoffSymbol>,
    members: Vec<crate::native_stub::ArchiveMember>,
    has_crt_defaultlib: bool,
}

fn coff_u16(bytes: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(off..off + 2)?.try_into().ok()?))
}

fn coff_u32(bytes: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(off..off + 4)?.try_into().ok()?))
}

fn coff_c_str(bytes: &[u8]) -> Option<&str> {
    let end = bytes.iter().position(|&b| b == 0)?;
    (end > 0).then(|| std::str::from_utf8(&bytes[..end]).ok()).flatten()
}

fn coff_sym_name<'a>(member: &'a [u8], entry: &'a [u8], str_off: usize) -> Option<&'a str> {
    if coff_u32(entry, 0)? == 0 {
        let off = usize::try_from(coff_u32(entry, 4)?).ok()?;
        let start = str_off.checked_add(off)?;
        coff_c_str(member.get(start..)?)
    } else {
        let raw = &entry[..8];
        let end = raw.iter().position(|&b| b == 0).unwrap_or(8);
        (end > 0).then(|| std::str::from_utf8(&raw[..end]).ok()).flatten()
    }
}

fn is_exportable_coff_symbol(name: &str) -> bool {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_graphic() && b != b'"') {
        return false;
    }
    if name.starts_with("__imp_")
        || name.starts_with("??_C@")
        || name.starts_with("__real@")
        || name.starts_with("__xmm@")
        || name.starts_with("__ymm@")
        || name.starts_with("__zmm@")
        || name.starts_with("__mask@")
        || name.starts_with("__local_stdio_")
        || name.starts_with(['$', '.', '@'])
        || matches!(name, "DllMain" | "_DllMainCRTStartup" | "__ImageBase" | "_fltused")
    {
        return false;
    }
    true
}

fn read_coff_object_symbols(member: &[u8], symbols: &mut std::collections::BTreeMap<String, CoffSymbol>, has_crt_defaultlib: &mut bool) -> Option<crate::native_stub::ArchiveMember> {
    const IMAGE_FILE_MACHINE_I386: u16 = 0x014c;
    const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
    const IMAGE_FILE_MACHINE_ARM64: u16 = 0xaa64;
    const IMAGE_SYM_CLASS_EXTERNAL: u8 = 2;
    const IMAGE_SYM_CLASS_WEAK_EXTERNAL: u8 = 105;
    const IMAGE_SCN_CNT_CODE: u32 = 0x0000_0020;
    const IMAGE_SCN_LNK_INFO: u32 = 0x0000_0200;
    const IMAGE_SCN_LNK_REMOVE: u32 = 0x0000_0800;
    const IMAGE_SCN_MEM_DISCARDABLE: u32 = 0x0200_0000;
    const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
    const BIGOBJ_CLASS_ID: [u8; 16] = [0xc7, 0xa1, 0xba, 0xd1, 0xee, 0xba, 0xa9, 0x4b, 0xaf, 0x20, 0xfa, 0xf6, 0x6a, 0xa4, 0xdc, 0xb8];

    if member.len() < 20 {
        return None;
    }
    let (bigobj, machine, nsec, sym_off, nsym, sec_table_off, sym_entry_size) =
        if coff_u16(member, 0) == Some(0) && coff_u16(member, 2) == Some(0xffff) {
            // Short import member (`Version == 0`) or BigObj (`Version >= 2` + ClassID).
            if member.len() < 56 || coff_u16(member, 4)? < 2 || member.get(12..28)? != BIGOBJ_CLASS_ID {
                return None;
            }
            (
                true,
                coff_u16(member, 6)?,
                usize::try_from(coff_u32(member, 44)?).ok()?,
                usize::try_from(coff_u32(member, 48)?).ok()?,
                usize::try_from(coff_u32(member, 52)?).ok()?,
                56usize,
                20usize,
            )
        } else {
            let opt_sz = coff_u16(member, 16)? as usize;
            if opt_sz != 0 {
                return None;
            }
            (
                false,
                coff_u16(member, 0)?,
                coff_u16(member, 2)? as usize,
                usize::try_from(coff_u32(member, 8)?).ok()?,
                usize::try_from(coff_u32(member, 12)?).ok()?,
                20usize,
                18usize,
            )
        };
    if !matches!(machine, IMAGE_FILE_MACHINE_AMD64 | IMAGE_FILE_MACHINE_ARM64 | IMAGE_FILE_MACHINE_I386) {
        return None;
    }
    if sym_off == 0 || nsym == 0 {
        return Some(crate::native_stub::ArchiveMember::default());
    }
    let str_off = sym_off.checked_add(nsym.checked_mul(sym_entry_size)?)?;
    if str_off > member.len() {
        return None;
    }

    struct SectionFlags {
        skip: bool,
        is_code: bool,
        is_tls: bool,
    }
    let mut sections = Vec::with_capacity(nsec);
    for i in 0..nsec {
        let sh_off = sec_table_off.checked_add(i.checked_mul(40)?)?;
        let sh = member.get(sh_off..sh_off + 40)?;
        let raw_name = &sh[..8];
        let end = raw_name.iter().position(|&b| b == 0).unwrap_or(8);
        let inline_name = std::str::from_utf8(&raw_name[..end]).unwrap_or("");
        let sec_name = if let Some(off_str) = inline_name.strip_prefix('/') {
            off_str.parse::<usize>().ok()
                .and_then(|o| str_off.checked_add(o))
                .and_then(|s| coff_c_str(member.get(s..)?))
                .unwrap_or(inline_name)
        } else {
            inline_name
        };
        let chars = coff_u32(sh, 36)?;
        if sec_name == ".drectve" {
            if let (Some(raw_sz), Some(raw_ptr)) = (usize::try_from(coff_u32(sh, 16)?).ok(), usize::try_from(coff_u32(sh, 20)?).ok()) {
                if let Some(drectve) = member.get(raw_ptr..raw_ptr.checked_add(raw_sz)?) {
                    let upper = String::from_utf8_lossy(drectve).to_ascii_uppercase();
                    if upper.contains("DEFAULTLIB") && (upper.contains("MSVCRT") || upper.contains("LIBCMT")) {
                        *has_crt_defaultlib = true;
                    }
                }
            }
        }
        sections.push(SectionFlags {
            skip: (chars & (IMAGE_SCN_LNK_INFO | IMAGE_SCN_LNK_REMOVE | IMAGE_SCN_MEM_DISCARDABLE)) != 0,
            is_code: (chars & (IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE)) != 0,
            is_tls: sec_name == ".tls" || sec_name.starts_with(".tls$"),
        });
    }

    let mut out = crate::native_stub::ArchiveMember::default();
    let mut idx = 0usize;
    while idx < nsym {
        let entry_off = sym_off.checked_add(idx.checked_mul(sym_entry_size)?)?;
        let entry = member.get(entry_off..entry_off + sym_entry_size)?;
        let value = coff_u32(entry, 8)?;
        let (sec_num, sym_type, cls, aux) = if bigobj {
            (
                i32::from_le_bytes(entry[12..16].try_into().ok()?),
                coff_u16(entry, 16)?,
                entry[18],
                entry[19] as usize,
            )
        } else {
            (
                coff_u16(entry, 12)? as i16 as i32,
                coff_u16(entry, 14)?,
                entry[16],
                entry[17] as usize,
            )
        };
        idx = idx.checked_add(1)?.checked_add(aux)?;
        let Some(name) = coff_sym_name(member, entry, str_off) else { continue };
        match cls {
            IMAGE_SYM_CLASS_WEAK_EXTERNAL => {
                out.refs.push(name.to_string());
            }
            IMAGE_SYM_CLASS_EXTERNAL => {
                if sec_num == 0 {
                    if value == 0 {
                        out.refs.push(name.to_string());
                    } else if is_exportable_coff_symbol(name) {
                        symbols.entry(name.to_string()).or_insert(CoffSymbol { is_tls: false, is_data: true });
                        out.defs.push(name.to_string());
                    }
                } else if sec_num > 0 {
                    let Some(sec) = sections.get((sec_num - 1) as usize) else { continue };
                    if sec.skip || !is_exportable_coff_symbol(name) {
                        continue;
                    }
                    let is_fn = (sym_type >> 4) == 2 || sec.is_code;
                    symbols.entry(name.to_string()).or_insert(CoffSymbol { is_tls: sec.is_tls, is_data: !is_fn });
                    out.defs.push(name.to_string());
                }
            }
            _ => {}
        }
    }
    Some(out)
}

/// Pure-Rust COFF `!<arch>\n` archive reader for Windows (both MSVC `.lib` and GNU `.a`),
/// avoiding any dependency on `nm.exe`.
fn coff_archive_symbols(archives: &[String]) -> Result<CoffArchiveSummary, String> {
    let mut symbols = std::collections::BTreeMap::new();
    let mut members = Vec::new();
    let mut has_crt_defaultlib = false;
    for archive in archives {
        let bytes = std::fs::read(archive).map_err(|e| format!("--allow-c: cannot read archive {archive}: {e}"))?;
        let mut remaining = match bytes.strip_prefix(b"!<arch>\n") {
            Some(r) => r,
            None => continue,
        };
        while !remaining.is_empty() {
            let Some((header, rest)) = remaining.split_at_checked(60) else {
                return Err(format!("--allow-c: truncated archive member header in {archive}"));
            };
            if &header[58..60] != b"`\n" {
                return Err(format!("--allow-c: invalid archive member header terminator in {archive}"));
            }
            let name = std::str::from_utf8(&header[..16]).unwrap_or("").trim_end_matches(' ');
            let size_str = std::str::from_utf8(&header[48..58]).unwrap_or("").trim();
            let size: usize = size_str.parse().map_err(|_| format!("--allow-c: invalid member size `{size_str}` in {archive}"))?;
            let Some((member, tail)) = rest.split_at_checked(size) else {
                return Err(format!("--allow-c: truncated archive member in {archive}"));
            };
            if !matches!(name, "/" | "//" | "/<ECSYMBOLS>/") {
                if let Some(parsed) = read_coff_object_symbols(member, &mut symbols, &mut has_crt_defaultlib) {
                    members.push(parsed);
                }
            }
            remaining = tail.get(member.len() % 2..).unwrap_or(&[]);
        }
    }
    Ok(CoffArchiveSummary { symbols, members, has_crt_defaultlib })
}

fn msvc_def_contents(symbols: &std::collections::BTreeMap<String, CoffSymbol>) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for (name, info) in symbols {
        if info.is_tls {
            continue;
        }
        if out.is_empty() {
            out.push_str("EXPORTS\n");
        }
        if info.is_data {
            let _ = writeln!(out, "    {name} DATA");
        } else {
            let _ = writeln!(out, "    {name}");
        }
    }
    out
}

/// Filters program `-C link-arg` flags for an MSVC `/DLL` link, dropping executable-only flags
/// such as `/SUBSYSTEM:` or `/ENTRY:` that would reject a DLL entry point.
fn msvc_dll_link_args(args: &[String]) -> Vec<String> {
    args.iter().filter(|arg| {
        let stripped = arg.strip_prefix('/').or_else(|| arg.strip_prefix('-')).unwrap_or(arg);
        let upper = stripped.to_ascii_uppercase();
        !(upper.starts_with("SUBSYSTEM:")
            || upper.starts_with("ENTRY:")
            || upper.starts_with("OUT:")
            || upper.starts_with("IMPLIB:")
            || upper == "DLL")
    }).cloned().collect()
}

fn link_msvc_dll(lib_path: &str, tmp: &str, out: &Outputs, triple: &str) -> Result<(), String> {
    let (vc_dir, msvc_lib_dirs) = find_msvc_tools(triple);
    let (linker_exe, prefix_args) = find_msvc_linker(triple, vc_dir.as_deref()).ok_or_else(|| {
        format!("--allow-c: cannot find an MSVC linker (`link.exe` or `lld-link.exe`) for {triple}")
    })?;
    let summary = coff_archive_symbols(&out.archives)?;
    let def_contents = msvc_def_contents(&summary.symbols);
    let def_path = format!("{tmp}.def");
    let implib_path = format!("{tmp}.lib");
    let exp_path = format!("{tmp}.exp");
    let pdb_path = format!("{tmp}.pdb");
    let ilk_path = format!("{tmp}.ilk");
    if !def_contents.is_empty() {
        std::fs::write(&def_path, &def_contents).map_err(|e| format!("{def_path}: {e}"))?;
    }

    let mut cmd = Command::new(&linker_exe);
    cmd.args(prefix_args);
    cmd.arg("/NOLOGO");
    cmd.arg("/DLL");
    cmd.arg(format!("/OUT:{tmp}"));
    cmd.arg(format!("/IMPLIB:{implib_path}"));
    cmd.arg(if triple.starts_with("aarch64") { "/MACHINE:ARM64" } else { "/MACHINE:X64" });
    if !def_contents.is_empty() {
        cmd.arg(format!("/DEF:{def_path}"));
    }
    if def_contents.is_empty() || !summary.has_crt_defaultlib {
        cmd.arg("/NOENTRY");
    }
    for d in &out.search {
        cmd.arg(format!("/LIBPATH:{d}"));
    }
    for d in &msvc_lib_dirs {
        cmd.arg(format!("/LIBPATH:{}", d.display()));
    }
    for a in &out.archives {
        cmd.arg(a);
    }
    let mut linked = std::collections::HashSet::new();
    for l in &out.dylibs {
        let lower = l.to_ascii_lowercase();
        if linked.insert(lower.clone()) {
            if lower.ends_with(".lib") {
                cmd.arg(l);
            } else {
                cmd.arg(format!("{l}.lib"));
            }
        }
    }
    cmd.args(msvc_dll_link_args(&out.link_args));

    let res = cmd.output().map_err(|e| format!("--allow-c: cannot run MSVC linker `{}`: {e}", linker_exe.display()));
    let _ = std::fs::remove_file(&def_path);
    let _ = std::fs::remove_file(&implib_path);
    let _ = std::fs::remove_file(&exp_path);
    let _ = std::fs::remove_file(&pdb_path);
    let _ = std::fs::remove_file(&ilk_path);
    let output = match res {
        Ok(o) => o,
        Err(e) => {
            let _ = std::fs::remove_file(tmp);
            return Err(e);
        }
    };
    if !output.status.success() {
        let _ = std::fs::remove_file(tmp);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{stdout}{stderr}");
        let callbacks = if combined.contains("LNK2019") || combined.contains("LNK2001") || combined.contains("undefined symbol") {
            "\n(on Windows, C code that calls back into the program's Rust is not supported yet)"
        } else {
            ""
        };
        return Err(format!(
            "--allow-c: linking the native library failed ({} archive(s): {}):\n{combined}{callbacks}",
            out.archives.len(),
            out.archives.join(" ")
        ));
    }
    std::fs::rename(tmp, lib_path).map_err(|e| format!("{lib_path}: {e}"))
}

/// The configured target linker, from the environment before cargo config files. Relative paths
/// with a slash resolve against the config file's base folder; bare names stay on PATH.
fn configured_linker(workspace: &str, triple: &str) -> Option<String> {
    let key = format!("CARGO_TARGET_{}_LINKER", triple.to_uppercase().replace(['-', '.'], "_"));
    if let Some(linker) = std::env::var(key).ok().filter(|l| !l.is_empty()) {
        return Some(linker);
    }
    for (base, path) in crate::resolve::cargo_config_files(workspace) {
        let Ok(text) = crate::vfs::read_to_string(&path) else { continue };
        let Ok(config) = crate::toml::parse_toml(&text) else { continue };
        let Some(linker) = config.get_path(&["target", triple, "linker"]).and_then(|l| l.as_str()) else { continue };
        let path = std::path::Path::new(linker);
        return Some(if linker.contains('/') && path.is_relative() {
            std::path::Path::new(&base).join(path).to_string_lossy().into_owned()
        } else {
            linker.to_string()
        });
    }
    None
}

/// The file a linker name runs (a path, or the first match on PATH) as the key reads it: its
/// path, size and modification time, read without running it. Empty when no file is found.
fn linker_stamp(linker: &str) -> Vec<u8> {
    let named = std::path::Path::new(linker);
    let file = if named.components().count() > 1 {
        Some(named.to_path_buf())
    } else {
        let exe = if cfg!(windows) && named.extension().is_none() { format!("{linker}.exe") } else { linker.to_string() };
        std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(&exe)).find(|f| f.is_file()))
    };
    let Some(file) = file else { return Vec::new() };
    let Ok(meta) = std::fs::metadata(&file) else { return Vec::new() };
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
    let mut out = std::fs::canonicalize(&file).unwrap_or(file).to_string_lossy().into_owned().into_bytes();
    out.push(0);
    out.extend_from_slice(&meta.len().to_le_bytes());
    out.extend_from_slice(&mtime.to_le_bytes());
    out
}

/// `native/lock`, held exclusively: a root is written, or a prune decides what goes. None when
/// it cannot be opened or (`wait` false) another process holds it.
fn native_lock(native: &std::path::Path, wait: bool) -> Option<std::fs::File> {
    let f = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(native.join("lock")).ok()?;
    let locked = if wait { f.lock().is_ok() } else { f.try_lock().is_ok() };
    locked.then_some(f)
}

/// Names `plan`'s build as the one its slot (module doc: roots) uses now. Under the native lock:
/// a prune either saw the root or was over before it was written, and then the build makes what
/// it needs again. A shared workspace's (a folder mount, vfs.rs) is its checkout's on disk: each
/// checkout has its slot, and `prune` finds the folder.
fn write_root(req: &Request, plan: &Plan) -> Result<(), String> {
    let native = std::path::Path::new(req.relax_dir).join("native");
    let roots = native.join("roots");
    let workspace = crate::vfs::on_disk(req.workspace);
    // A folder mount and its checkout must name the same slot, even when
    // current_dir uses backslashes and an upper-case drive letter.
    let slot_root = crate::vfs::normalize_path(&workspace);
    let mut slot = fnv(b"native-root-v1", 0xcbf29ce484222325);
    for part in [slot_root.as_str(), req.package, req.triple].into_iter().chain(plan.flags.iter().map(String::as_str)) {
        slot = fnv(part.as_bytes(), slot);
        slot = fnv(b"\0", slot);
    }
    let path = roots.join(format!("{slot:016x}"));
    let text = format!("{}\n{:016x}\n{:016x}\n", workspace, plan.key, plan.selection);
    if std::fs::read_to_string(&path).is_ok_and(|t| t == text) {
        return Ok(());
    }
    std::fs::create_dir_all(&roots).map_err(|e| format!("{}: {e}", roots.display()))?;
    let _lock = native_lock(&native, true).ok_or_else(|| format!("{}: cannot lock", native.join("lock").display()))?;
    let tmp = roots.join(format!(".{slot:016x}.{}", std::process::id()));
    std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &path)).map_err(|e| format!("{}: {e}", path.display()))
}

/// Keeps `native/` to what the roots name (module doc: roots): every other key's directory and
/// cargo selection goes, unless it changed since `since` (a build of a Relax without roots may
/// be in flight there), and so does the root of a workspace that is gone. Under the native lock,
/// taken only if free (else the next start prunes), or with `wait` once it is: what goes is moved
/// to `native/trash` there and deleted after it, so a run waiting to write its root waits for
/// renames only. Names that are not a key or selection (16 hex digits) are not the cache's and
/// stay. Returns how many directories went.
/// A child being spawned holds the lock too, from its fork to its exec, when it was forked while
/// the lock was held: an flock belongs to the open file, which the child's copy of the descriptor
/// keeps. So right after its holder let go the lock can still be taken for that moment; a caller
/// that needs the prune done (a test, while other tests spawn) waits.
pub fn prune(native: &std::path::Path, since: std::time::SystemTime, wait: bool) -> usize {
    if !native.is_dir() {
        return 0;
    }
    let ours = |name: &str| name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit());
    let old = |p: &std::path::Path| std::fs::symlink_metadata(p).and_then(|m| m.modified()).is_ok_and(|t| t < since);
    let trash = native.join("trash");
    let mut gone = 0;
    if let Some(_lock) = native_lock(native, wait) {
        let mut keys = std::collections::HashSet::new();
        let mut selections = std::collections::HashSet::new();
        for e in std::fs::read_dir(native.join("roots")).into_iter().flatten().flatten() {
            let p = e.path();
            // (`.<slot>.<pid>`: a root being written, or what a writer that ended midway left)
            if e.file_name().to_string_lossy().starts_with('.') {
                if old(&p) {
                    let _ = std::fs::remove_file(&p);
                }
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap_or_default();
            match text.lines().collect::<Vec<_>>()[..] {
                [workspace, key, selection] if std::path::Path::new(workspace).is_dir() => {
                    keys.insert(key.to_string());
                    selections.insert(selection.to_string());
                }
                // a workspace that is gone
                _ => { let _ = std::fs::remove_file(&p); }
            }
        }
        let mut doomed: Vec<(std::path::PathBuf, String)> = Vec::new();
        for e in std::fs::read_dir(native).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let p = e.path();
            if name == "cargo-target" || name == "cargo-target-opt" {
                for c in std::fs::read_dir(&p).into_iter().flatten().flatten() {
                    let sel = c.file_name().to_string_lossy().into_owned();
                    if ours(&sel) && !selections.contains(&sel) && old(&c.path()) {
                        doomed.push((c.path(), format!("{name}.{sel}")));
                    }
                }
            } else if ours(&name) && !keys.contains(&name) && old(&p) {
                doomed.push((p, name));
            }
        }
        if !doomed.is_empty() && std::fs::create_dir_all(&trash).is_ok() {
            for (p, name) in doomed {
                if std::fs::rename(&p, trash.join(format!("{name}.{}", std::process::id()))).is_ok() {
                    gone += 1;
                }
            }
        }
    }
    // (also what a prune that ended midway left)
    for e in std::fs::read_dir(&trash).into_iter().flatten().flatten() {
        let _ = std::fs::remove_dir_all(e.path());
    }
    gone
}

/// The run's cargo flags as `cargo check` takes them. A test selection (`makepad test`: `--lib`,
/// `--bins`, `--tests`, `--test <name>`) resolves with the package's dev-dependencies, as `cargo
/// test` does (resolver 2 unifies their features when a target that needs them is built, cargo
/// core/resolver/features.rs `HasDevUnits`); `cargo check --lib` would not, so it becomes `cargo
/// check --tests`, which checks the test targets and resolves the same features.
fn cargo_selection(flags: &[&String]) -> Vec<String> {
    let test = flags.iter().any(|f| matches!(f.as_str(), "--lib" | "--bins" | "--tests" | "--test") || f.starts_with("--test="));
    if !test {
        return flags.iter().map(|f| f.to_string()).collect();
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--lib" | "--bins" | "--tests" => {}
            "--test" | "--bin" => i += 1,
            f if f.starts_with("--test=") || f.starts_with("--bin=") => {}
            f => out.push(f.to_string()),
        }
        i += 1;
    }
    out.push("--tests".to_string());
    out
}

/// The imports a linked native library binds by name at load time, as C names: on Mach-O the
/// ones its link found in no library (`nm -m`: "dynamically looked up"; one bound to libSystem
/// is its own), on ELF every undefined one (`nm -D`; ELF records no providing library), the
/// symbol version off.
fn library_imports(lib: &str) -> Result<Vec<String>, String> {
    // a DLL leaves no import open: its link bound each to a library or failed
    if cfg!(windows) {
        return Ok(Vec::new());
    }
    let apple = cfg!(target_vendor = "apple");
    let mut nm = Command::new("nm");
    nm.args(if apple { ["-m", "-u"] } else { ["-D", "-u"] }).arg(lib);
    let out = nm.output().map_err(|e| format!("--allow-c: cannot read the native library's imports: {e}"))?;
    if !out.status.success() {
        return Err(format!("--allow-c: nm failed for {lib}: {}", String::from_utf8_lossy(&out.stderr)));
    }
    let mut imports = std::collections::BTreeSet::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let name = if apple {
            // "(undefined) external _name (dynamically looked up)"
            let Some(rest) = line.trim().strip_suffix("(dynamically looked up)") else { continue };
            let Some(name) = rest.split_whitespace().last() else { continue };
            name.strip_prefix('_').unwrap_or(name)
        } else {
            // "                 U name@VERSION", "w name" (a weak one may stay unbound)
            let mut words = line.split_whitespace();
            let (Some("U"), Some(name)) = (words.next(), words.next()) else { continue };
            name.split('@').next().unwrap_or(name)
        };
        imports.insert(name.to_string());
    }
    Ok(imports.into_iter().collect())
}

/// What a native library's C code needs from the C runtime beyond what the C compiler links by
/// default, on `triple`: on Linux (and the other ELF systems) its math, threads and dynamic
/// loading are libraries of their own. mingw-w64's gcc links its C runtime by default and has no
/// libdl, so `-ldl` failed every Windows link (relax issue 155: "cannot find -ldl"); Apple's
/// libSystem holds them all (its link never asked).
fn c_runtime_libs(triple: &str) -> &'static [&'static str] {
    if triple.contains("-windows") || triple.contains("-apple-") {
        &[]
    } else {
        &["-lm", "-lpthread", "-ldl"]
    }
}

fn link(lib_path: &str, out: &Outputs, triple: &str, resolvable: Resolvable) -> Result<(), String> {
    let (archives, search, fw_search, dylibs, frameworks) = (&out.archives, &out.search, &out.fw_search, &out.dylibs, &out.frameworks);
    if let Some(d) = std::path::Path::new(lib_path).parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = format!("{}.tmp{}", lib_path, std::process::id());
    if cfg!(windows) && triple.ends_with("-msvc") && out.linker.is_none() {
        return link_msvc_dll(lib_path, &tmp, out, triple);
    }
    let symbols_path = format!("{}.symbols", tmp);
    // the accessors' object: the callback relink below reuses the link's arguments
    let addresses_path = format!("{}.addresses.o", tmp);
    let linker = out.linker.clone().unwrap_or_else(cc);
    let mut cmd = Command::new(&linker);
    // every member of the archives, for the loader's check of which callbacks the program needs
    // (native_stub member_table): each global symbol they define is a root, so the link takes every
    // member that defines one; the program's imports are known when it loads
    let members;
    if cfg!(target_os = "macos") {
        cmd.args(["-dynamiclib", "-o", &tmp, "-Wl,-undefined,dynamic_lookup"]);
        let symbols;
        (symbols, members) = macho_archive_symbols(archives)?;
        // Each member is taken by normal archive extraction, as on Linux: every defined global
        // symbol is a root (`-u`), and the first member in the archives' order that defines it
        // provides it. -force_load took every member, so an archive holding an object twice (a
        // merged archive) failed on duplicate definitions. The roots go to the C driver in a
        // response file (a large library defines tens of thousands); `-Xlinker` keeps a name
        // whole whatever it holds.
        let roots = symbols.keys().map(|name| {
            format!("-Xlinker -u -Xlinker \"{}\"\n", name.replace('\\', "\\\\").replace('"', "\\\""))
        }).collect::<String>();
        std::fs::write(&symbols_path, roots).map_err(|e| format!("{symbols_path}: {e}"))?;
        cmd.arg(format!("@{symbols_path}"));
        // C built with -fvisibility=hidden and assembly's `.private_extern` (ring's core) stay
        // local to the library, where dlsym cannot see them: the same address accessors as Linux
        if let Err(e) = compile_accessors(&symbols, &tmp, &addresses_path) {
            let _ = std::fs::remove_file(&symbols_path);
            return Err(e);
        }
        cmd.arg(&addresses_path);
        cmd.args(archives);
    } else {
        if cfg!(windows) {
            // a DLL (mingw-w64's gcc and ld) that exports every global symbol of what it links,
            // as an ELF library's dynamic table has them: the loader looks them up by name
            // (GetProcAddress, os::proc symbol_in)
            cmd.args(["-shared", "-o", &tmp, "-Wl,--export-all-symbols"]);
        } else {
            cmd.args(["-shared", "-fPIC", "-o", &tmp]);
        }
        if cfg!(target_os = "linux") {
            // Prebuilt assembly archives may omit .note.GNU-stack. Like rustc's
            // ELF links, keep the stack non-executable instead of inheriting an
            // executable-stack request that modern loaders reject for dlopen.
            cmd.arg("-Wl,-z,noexecstack");
            // All imports must be bound before the program starts.
            cmd.arg("-Wl,-z,now");
        }
        // Force each exported symbol through normal archive extraction. A merged
        // archive may contain the same object twice; --whole-archive would load
        // both copies and fail with duplicate definitions. Each symbol notes whether
        // it is thread-local (the address accessors below leave those out).
        let mut symbols = std::collections::BTreeMap::new();
        let mut each = Vec::new();
        if cfg!(windows) {
            let summary = coff_archive_symbols(archives)?;
            for (name, info) in summary.symbols {
                symbols.insert(name, info.is_tls);
            }
            each = summary.members;
        } else {
            for archive in archives {
                let out = Command::new("nm").args(["-g", "--format=sysv", archive])
                    .output().map_err(|e| format!("--allow-c: cannot read archive symbols: {e}"))?;
                if !out.status.success() {
                    return Err(format!("--allow-c: nm failed for {archive}: {}", String::from_utf8_lossy(&out.stderr)));
                }
                // per member "Symbols from <archive>[<member>]:", then rows name | value | class |
                // type | size | line | section (the column header has no `|`); class U, w and v are
                // references (weak ones included: a member that is taken binds them if it can)
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    if line.starts_with("Symbols from ") {
                        each.push(crate::native_stub::ArchiveMember::default());
                        continue;
                    }
                    let columns: Vec<&str> = line.split('|').map(str::trim).collect();
                    if columns.len() >= 4 && columns[2].len() == 1 && !columns[0].is_empty() {
                        let member = match each.last_mut() {
                            Some(m) => m,
                            None => { each.push(Default::default()); each.last_mut().unwrap() }
                        };
                        if matches!(columns[2], "U" | "w" | "v") {
                            member.refs.push(columns[0].to_string());
                        } else {
                            symbols.insert(columns[0].to_string(), columns[3] == "TLS");
                            member.defs.push(columns[0].to_string());
                        }
                    }
                }
            }
        }
        members = each;
        let args = symbols.keys().map(|name| {
            format!("--undefined=\"{}\"\n", name.replace('\\', "\\\\").replace('"', "\\\""))
        }).collect::<String>();
        std::fs::write(&symbols_path, args).map_err(|e| format!("{symbols_path}: {e}"))?;
        cmd.arg(format!("-Wl,@{symbols_path}"));
        if cfg!(target_os = "linux") {
            if let Err(e) = compile_accessors(&symbols, &tmp, &addresses_path) {
                let _ = std::fs::remove_file(&symbols_path);
                return Err(e);
            }
            cmd.arg(&addresses_path);
        }
        cmd.args(archives);
        cmd.args(c_runtime_libs(triple));
    }
    for d in search {
        cmd.arg(format!("-L{}", d));
    }
    for d in fw_search {
        cmd.arg(format!("-F{}", d));
    }
    // JIT callers have no undefined symbols at this link step. Retain shared
    // libraries and every member of implicit static libraries for later lookup.
    if cfg!(target_os = "linux") {
        cmd.args(["-Wl,--no-as-needed", "-Wl,--whole-archive"]);
    }
    let mut linked = std::collections::HashSet::new();
    for l in dylibs {
        if linked.insert(l) {
            cmd.arg(format!("-l{}", l));
        }
    }
    if cfg!(target_os = "linux") {
        cmd.arg("-Wl,--no-whole-archive");
    }
    for f in frameworks {
        cmd.args(["-framework", f]);
    }
    // the program's own link arguments, as rustc gives them to the linker for its binary (an rpath
    // that finds a library of the scripts' search folders at load time)
    cmd.args(&out.link_args);
    let run = |cmd: &mut Command| -> Result<(), String> {
        let out = cmd.output().map_err(|e| format!("--allow-c: cannot run the linker to link the native library: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        // a DLL's link resolves every import: C calling a fn of the program has no stub to bind
        // through here (library_imports)
        let callbacks = if cfg!(windows) && stderr.contains("undefined reference") { "\n(on Windows, C code that calls back into the program's Rust is not supported yet)" } else { "" };
        Err(format!("--allow-c: linking the native library failed ({} archive(s): {}):\n{stderr}{callbacks}", archives.len(), archives.join(" ")))
    };
    let mut linked = run(&mut cmd);
    // C code calling back into Rust (crate::native_stub): an import the link left that no library
    // the loader binds defines is the program's. Its stub links in front, and the loader points it
    // at the program's `#[no_mangle]` fn of that name, or refuses to start.
    if linked.is_ok() {
        let stubs_path = format!("{}.callbacks.o", tmp);
        linked = library_imports(&tmp).and_then(|imports| {
            let resolved = resolvable(&imports, dylibs, frameworks, search);
            let callbacks: Vec<String> = imports.into_iter().zip(resolved).filter(|(_, r)| !r).map(|(n, _)| n).collect();
            if callbacks.is_empty() {
                return Ok(());
            }
            let table = crate::native_stub::member_table(&members, &callbacks);
            std::fs::write(&stubs_path, crate::native_stub::object(triple, &callbacks, &table)?).map_err(|e| format!("{stubs_path}: {e}"))?;
            let mut with_stubs = Command::new(&linker);
            with_stubs.arg(&stubs_path).args(cmd.get_args());
            run(&mut with_stubs)
        });
        let _ = std::fs::remove_file(&stubs_path);
    }
    let _ = std::fs::remove_file(&symbols_path);
    let _ = std::fs::remove_file(&addresses_path);
    if linked.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    linked?;
    std::fs::rename(&tmp, lib_path).map_err(|e| format!("{}: {}", lib_path, e))
}

/// Rust's static link can refer to hidden archive symbols, whereas dlsym cannot. This compiles an
/// exported address accessor for each of `symbols` (crate::native::address_name, which the
/// loader's lookup tries on a miss) into `addresses_path`, without changing the symbols' own
/// visibility. `symbols`: each defined global symbol as the object files spell it (Mach-O with
/// its leading `_`), and whether it is thread-local. Thread-local symbols get none: an accessor
/// would answer the calling thread's instance, and rustc links no plain extern static to a
/// thread-local one. Names that need assembler directives (versioned ones) stay on the ordinary
/// dlsym path, and on Mach-O so does a name with no C spelling (no leading `_`).
fn compile_accessors(symbols: &std::collections::BTreeMap<String, bool>, tmp: &str, addresses_path: &str) -> Result<(), String> {
    use std::fmt::Write;
    let mut source = String::new();
    let plain = symbols.iter().filter(|(name, tls)| {
        !**tls && name.bytes().next().is_some_and(|b| b.is_ascii_alphabetic() || b"_.".contains(&b))
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.$".contains(&b))
    });
    for (i, (name, _)) in plain.enumerate() {
        // the name dlsym is asked for: Mach-O spells C names with a leading `_`
        let c_name = if cfg!(target_vendor = "apple") {
            match name.strip_prefix('_') {
                Some(n) => n,
                None => continue,
            }
        } else {
            name.as_str()
        };
        let escaped = name.bytes().map(|b| format!("\\{b:03o}")).collect::<String>();
        writeln!(source, "extern char s{i}[] __asm__(\"{escaped}\");").unwrap();
        writeln!(source, "__attribute__((visibility(\"default\"))) void *{}(void) {{ return s{i}; }}", address_name(c_name.as_bytes())).unwrap();
    }
    let source_path = format!("{tmp}.addresses.c");
    std::fs::write(&source_path, source).map_err(|e| format!("{source_path}: {e}"))?;
    let compile = Command::new(cc()).args(["-fPIC", "-c", &source_path, "-o", addresses_path]).output();
    let _ = std::fs::remove_file(&source_path);
    let failed = match compile {
        Err(e) => Some(format!("cannot compile native address accessors: {e}")),
        Ok(out) if !out.status.success() => Some(format!("compiling native address accessors failed: {}", String::from_utf8_lossy(&out.stderr))),
        Ok(_) => None,
    };
    if let Some(e) = failed {
        let _ = std::fs::remove_file(addresses_path);
        return Err(format!("--allow-c: {e}"));
    }
    Ok(())
}

/// The defined global symbols of Mach-O archives (`nm -g --defined-only -m`: one
/// `<value> (<segment>,<section>) [private ]external <name>` line each; the member headers have no
/// section), thread-local when its section is one of `__thread_vars` / `_data` / `_bss`.
fn macho_archive_symbols(archives: &[String]) -> Result<(std::collections::BTreeMap<String, bool>, Vec<crate::native_stub::ArchiveMember>), String> {
    let mut symbols = std::collections::BTreeMap::new();
    let mut members: Vec<crate::native_stub::ArchiveMember> = Vec::new();
    // the members' table spells C names: Mach-O's leading `_` off
    let c = |name: &str| name.strip_prefix('_').unwrap_or(name).to_string();
    for archive in archives {
        let out = Command::new("nm").args(["-g", "-m", archive])
            .output().map_err(|e| format!("--allow-c: cannot read archive symbols: {e}"))?;
        if !out.status.success() {
            return Err(format!("--allow-c: nm failed for {archive}: {}", String::from_utf8_lossy(&out.stderr)));
        }
        // per member a line "<member>:" (older nm: "<archive>(<member>):"), then "<address>
        // (<segment>,<section>) .. external <name>" for a definition and "(undefined) .. external
        // <name>" for a reference: a symbol's line has a ") ", a member's does not
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if line.ends_with(':') && !line.contains(") ") {
                members.push(Default::default());
                continue;
            }
            let Some(open) = line.find('(') else { continue };
            let Some(close) = line[open..].find(") ").map(|k| open + k) else { continue };
            let Some(name) = line[close + 2..].split_whitespace().last() else { continue };
            if members.is_empty() {
                members.push(Default::default());
            }
            let member = members.last_mut().unwrap();
            let section = &line[open + 1..close];
            let address = line[..open].trim();
            if section == "undefined" && address.is_empty() {
                member.refs.push(c(name));
            } else if !address.is_empty() && address.bytes().all(|b| b.is_ascii_hexdigit()) {
                symbols.insert(name.to_string(), section.contains(",__thread_"));
                member.defs.push(c(name));
            }
        }
    }
    Ok((symbols, members))
}

// ---- cargo's RUSTC_WRAPPER

fn is_target_out_dir(out_dir: &str, cargo_target: &std::path::Path, triple: &str) -> bool {
    std::path::Path::new(out_dir).strip_prefix(cargo_target).ok()
        .and_then(|p| p.components().next()).is_some_and(|c| c.as_os_str() == triple)
}

/// Native execution does not change the compiler consuming a target script's output.
/// Cargo calls `<wrapper> <RUSTC> ...`; a script calls `<RUSTC> ...` directly.
/// An explicit target keeps Cargo's host and target script directories separate,
/// including packages used on both sides with identical features.
pub fn is_target_rustc_probe(args: &[String]) -> bool {
    if std::env::var_os("RELAX_NATIVE_RUSTC").is_none() {
        return false;
    }
    let Some(first) = args.first() else { return false };
    if std::env::var("RUSTC").is_ok_and(|rustc| first == &rustc) {
        return false;
    }
    let (Ok(out), Some(target), Ok(triple)) = (std::env::var("OUT_DIR"), std::env::var_os("RELAX_NATIVE_BUILD_DIR"), std::env::var("RELAX_NATIVE_TARGET")) else { return false };
    is_target_out_dir(&out, std::path::Path::new(&target), &triple)
}

/// Cargo moves long rustc commands to an @file on Windows. Inspect its UTF-8 lines as
/// arguments, without splitting paths on spaces or expanding @ arguments nested in the file.
fn cargo_rustc_args(args: &[std::ffi::OsString]) -> Result<Vec<std::ffi::OsString>, String> {
    let mut expanded = Vec::with_capacity(args.len());
    for arg in args {
        if let Some(path) = arg.to_str().and_then(|s| s.strip_prefix('@')) {
            let file = std::fs::read_to_string(path).map_err(|e| format!("cannot read cargo rustc argument file {path}: {e}"))?;
            expanded.extend(file.lines().map(std::ffi::OsString::from));
        } else {
            expanded.push(arg.clone());
        }
    }
    Ok(expanded)
}

/// This executable as cargo's `RUSTC_WRAPPER` (`RELAX_NATIVE_SCRIPTS` set) or as a stubbed
/// build script. Returns the exit code when it acted, None when this is an ordinary start.
pub fn wrapper() -> Option<i32> {
    let scripts = std::env::var("RELAX_NATIVE_SCRIPTS").ok()?;
    // cargo's arguments carry paths, which need not be Unicode: rustc gets them as they are, and
    // a stub reads its flags from a lossy copy (its files go where the paths say, as given)
    let os_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    // a build script stub (cargo runs what the wrapper left as the script): nothing to do
    let stem = std::path::Path::new(&os_args[0]).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if std::env::var_os("OUT_DIR").is_some() && (stem.starts_with("build_script_") || stem.starts_with("build-script-")) {
        return Some(0);
    }
    // cargo runs `<wrapper> <rustc> <args>`
    if os_args.len() < 2 || std::env::var_os("RUSTC_WRAPPER").is_none() && std::env::var_os("CARGO_PKG_NAME").is_none() {
        return None;
    }
    let native_rustc = std::env::var_os("RELAX_NATIVE_RUSTC");
    let direct = native_rustc.is_some() && std::env::var_os("RUSTC").is_some_and(|rustc| os_args[1] != rustc);
    let rustc = native_rustc.unwrap_or_else(|| os_args[1].clone());
    let rustc_name = rustc.to_string_lossy().into_owned();
    let from = if direct { 1 } else { 2 };
    let original = &os_args[from..];
    if direct {
        return Some(match Command::new(&rustc).args(original).status() {
            Ok(s) => s.code().unwrap_or(1),
            Err(e) => { eprintln!("relax run: native compiler probe: {}: {}", rustc_name, e); 1 }
        });
    }
    let os_rest = match cargo_rustc_args(original) {
        Ok(args) => args,
        Err(e) => { eprintln!("relax run: native wrapper: {e}"); return Some(1); }
    };
    let args: Vec<String> = os_rest.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let rest = args.as_slice();
    let value = |flag: &str| -> Option<String> {
        let mut i = 0;
        while i < rest.len() {
            if rest[i] == flag {
                return rest.get(i + 1).cloned();
            }
            if let Some(v) = rest[i].strip_prefix(&format!("{}=", flag)) {
                return Some(v.to_string());
            }
            i += 1;
        }
        None
    };
    let is_print = rest.iter().any(|a| a == "--print" || a.starts_with("--print=") || a == "-vV" || a == "--version");
    let name = value("--crate-name");
    // a unit cargo builds for the program's target (`--target`, which run_cargo_with always
    // passes; cargo gives it no host unit): no native script runs it, so it is a stub, whatever its
    // package. A package of the scripts' build-dependency closure that the program depends on too
    // has one; built for real, it needed the target's own std, which a toolchain may not have
    // (Windows: x86_64-pc-windows-gnu's beside an msvc toolchain, E0463 at the first such crate)
    let target_unit = rest.iter().any(|a| a == "--target" || a.starts_with("--target="));
    let real = is_print || match &name {
        None => true,
        Some(n) if n == "___" => true,
        Some(n) => {
            let pkg = std::env::var("CARGO_PKG_NAME").unwrap_or_default();
            let list = |v: &str| std::env::var(v).unwrap_or_default().split(',').any(|x| x == pkg);
            if n.starts_with("build_script_") { scripts.split(',').any(|x| x == pkg) } else { !target_unit && list("RELAX_NATIVE_LIBS") }
        }
    };
    if real {
        return Some(match Command::new(&rustc).args(original).status() {
            Ok(s) => s.code().unwrap_or(1),
            Err(e) => {
                eprintln!("relax run: native wrapper: cannot run {}: {}", rustc_name, e);
                1
            }
        });
    }
    // a stub: the files cargo expects, empty
    let name = name.unwrap();
    // (cargo passes `--out-dir <path>`: that path as given)
    let out_dir = match rest.iter().position(|a| a == "--out-dir").and_then(|i| os_rest.get(i + 1)) {
        Some(dir) => std::path::PathBuf::from(dir),
        None => std::path::PathBuf::from(value("--out-dir").unwrap_or_else(|| ".".to_string())),
    };
    let mut extra = String::new();
    let mut i = 0;
    while i < rest.len() {
        if let Some(v) = rest[i].strip_prefix("-Cextra-filename=") {
            extra = v.to_string();
        } else if rest[i] == "-C" {
            if let Some(v) = rest.get(i + 1).and_then(|x| x.strip_prefix("extra-filename=")) {
                extra = v.to_string();
            }
        }
        i += 1;
    }
    let types: Vec<String> = rest.iter().enumerate().filter_map(|(i, a)| if a == "--crate-type" { rest.get(i + 1).cloned() } else { a.strip_prefix("--crate-type=").map(str::to_string) }).collect();
    // the program's binaries and test harnesses: their C compiler linker on the first line (empty
    // for none), then their link arguments, which the native library is linked with (program_link).
    // The stub's dep-info names the run's folder, so the next cargo run, with a folder of its own,
    // does not take this one as fresh.
    let capture = std::env::var("RELAX_NATIVE_LINK_ARGS").ok().filter(|_| {
        std::env::var_os("CARGO_PRIMARY_PACKAGE").is_some() && (types.iter().any(|t| t == "bin") || rest.iter().any(|a| a == "--test"))
    });
    if let Some(dir) = &capture {
        let _ = std::fs::write(std::path::Path::new(dir).join(&name), format!("{}\n{}", linker_of(rest).unwrap_or_default(), link_args_of(rest).join("\n")));
    }
    let emit = value("--emit").unwrap_or_default();
    let json = value("--json").unwrap_or_default().contains("artifacts");
    let dylib_pre = if cfg!(windows) { "" } else { "lib" };
    let dylib_ext = if cfg!(target_os = "macos") { "dylib" } else if cfg!(windows) { "dll" } else { "so" };
    let target_msvc = value("--target").is_some_and(|t| t.ends_with("-msvc"))
        || (!target_unit && cfg!(all(windows, target_env = "msvc")));
    // a binary as rustc names it, which cargo runs (a stub build script) or hard-links: `.exe` on
    // Windows. Before, the stub had no `.exe`, so cargo found no build-script-build.exe to run
    // ("never executed", os error 2) for the first stubbed script it ran (relax issue 164)
    let bin = format!("{}{}{}", name, extra, std::env::consts::EXE_SUFFIX);
    let mut made: Vec<(std::path::PathBuf, &str)> = Vec::new();
    for e in emit.split(',') {
        match e.split('=').next().unwrap_or("") {
            "dep-info" => made.push((out_dir.join(format!("{}{}.d", name, extra)), "dep-info")),
            "metadata" => made.push((out_dir.join(format!("lib{}{}.rmeta", name, extra)), "metadata")),
            "link" => {
                for t in &types {
                    let f = match t.as_str() {
                        "bin" => bin.clone(),
                        "rlib" | "lib" => format!("lib{}{}.rlib", name, extra),
                        "staticlib" => if target_msvc { format!("{}{}.lib", name, extra) } else { format!("lib{}{}.a", name, extra) },
                        _ => format!("{}{}{}.{}", dylib_pre, name, extra, dylib_ext),
                    };
                    made.push((out_dir.join(f), "link"));
                }
            }
            _ => {}
        }
    }
    let exe = std::env::current_exe().ok();
    for (path, kind) in &made {
        let _ = std::fs::create_dir_all(&out_dir);
        let is_bin = kind == &"link" && types.iter().any(|t| t == "bin") && path.file_name() == Some(std::ffi::OsStr::new(&bin));
        if is_bin {
            // the stub script is this executable (wrapper(): a build script stub exits at once)
            let _ = std::fs::remove_file(path);
            if let Some(e) = &exe {
                if std::fs::hard_link(e, path).is_err() {
                    let _ = std::fs::copy(e, path);
                }
            }
        } else if *kind == "dep-info" {
            // (the paths as given)
            let src = rest.iter().position(|a| a.ends_with(".rs")).map(|i| os_rest[i].clone()).unwrap_or_default();
            let mut d = path.as_os_str().as_encoded_bytes().to_vec();
            d.extend_from_slice(b": ");
            d.extend_from_slice(src.as_encoded_bytes());
            d.push(b'\n');
            if let Some(dir) = &capture {
                // rustc's form of an `env!` the crate read (cargo's dep-info parser unescapes it)
                d.extend_from_slice(format!("\n# env-dep:RELAX_NATIVE_LINK_ARGS={}\n", dir.replace('\\', "\\\\").replace('\n', "\\n")).as_bytes());
            }
            let _ = std::fs::write(path, d);
        } else {
            let _ = std::fs::write(path, b"");
        }
        if json {
            eprintln!("{{\"$message_type\":\"artifact\",\"artifact\":\"{}\",\"emit\":\"{}\"}}", path.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\""), kind);
        }
    }
    Some(0)
}

#[cfg(test)]
fn linked_script(krate: usize) -> NativeScript {
    NativeScript { krate, features: Vec::new(), role: NativeRole::Target }
}

#[cfg(test)]
#[test]
fn a_static_library_comes_from_the_script_that_built_it() {
    // two scripts: the first only adds a search path that happens to hold a library of the
    // second's name (a system dev package); the second builds its own copy into its OUT_DIR
    let root = std::env::temp_dir().join(format!("relax-native-static-home-{}", std::process::id()));
    let (system, bundled) = (root.join("system"), root.join("bundled"));
    for d in [&system, &bundled] {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("libsqlite3.a"), b"!<arch>\n").unwrap();
    }
    let pkg = vec![
        (String::new(), "fontish-sys".to_string(), "1.0.0".to_string()),
        (String::new(), "sqlite-sys".to_string(), "1.0.0".to_string()),
    ];
    let scripts = [linked_script(0), linked_script(1)];
    let line = |name: &str, paths: &str, libs: &str| format!(
        r#"{{"reason":"build-script-executed","package_id":"registry+https://github.com/rust-lang/crates.io-index#{name}@1.0.0","linked_libs":[{libs}],"linked_paths":[{paths}],"cfgs":[],"env":[],"out_dir":""}}"#);
    let messages = format!("{}\n{}\n",
        line("fontish-sys", &json_string(&format!("native={}", system.display())), r#""fontish""#),
        line("sqlite-sys", &json_string(&format!("native={}", bundled.display())), r#""static=sqlite3""#));
    let out = outputs_with(&pkg, &scripts, &messages).unwrap_or_else(|e| panic!("{e}"));
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(out.archives, vec![format!("{}/libsqlite3.a", bundled.display())]);
}

#[cfg(test)]
#[test]
fn same_named_archives_stay_their_scripts_own_and_keep_one_order() {
    // two grammar packages whose scripts each build a `parser` into their own OUT_DIR (the first a
    // `scanner` too), their messages in either order: cargo prints them as the scripts finish
    let root = std::env::temp_dir().join(format!("relax-native-archive-order-{}", std::process::id()));
    let (a, b) = (root.join("a-out"), root.join("b-out"));
    for (d, libs) in [(&a, &["parser", "scanner"][..]), (&b, &["parser"][..])] {
        std::fs::create_dir_all(d).unwrap();
        for l in libs {
            std::fs::write(d.join(format!("lib{l}.a")), b"!<arch>\n").unwrap();
        }
    }
    let pkg = vec![
        (String::new(), "grammar-b-sys".to_string(), "1.0.0".to_string()),
        (String::new(), "grammar-a-sys".to_string(), "1.0.0".to_string()),
    ];
    let scripts = [linked_script(0), linked_script(1)];
    let line = |name: &str, dir: &std::path::Path, libs: &str| format!(
        r#"{{"reason":"build-script-executed","package_id":"registry+https://github.com/rust-lang/crates.io-index#{name}@1.0.0","linked_libs":[{libs}],"linked_paths":[{}],"cfgs":[],"env":[],"out_dir":""}}"#, json_string(&format!("native={}", dir.display())));
    let (la, lb) = (line("grammar-a-sys", &a, r#""static=parser","static=scanner""#), line("grammar-b-sys", &b, r#""static=parser""#));
    let a_first = outputs_with(&pkg, &scripts, &format!("{la}\n{lb}\n")).unwrap_or_else(|e| panic!("{e}"));
    let b_first = outputs_with(&pkg, &scripts, &format!("{lb}\n{la}\n")).unwrap_or_else(|e| panic!("{e}"));
    let _ = std::fs::remove_dir_all(&root);
    let want = vec![format!("{}/libparser.a", a.display()), format!("{}/libscanner.a", a.display()), format!("{}/libparser.a", b.display())];
    let sorted = |v: &[String]| { let mut v = v.to_vec(); v.sort(); v };
    assert_eq!(sorted(&a_first.archives), sorted(&want), "each script's `parser` is the one in its own folder, both linked");
    assert_eq!(sorted(&b_first.archives), sorted(&want), "each script's `parser` is the one in its own folder, both linked");
    assert_eq!((a_first.archives, b_first.archives), (want.clone(), want), "the packages' order, whichever script finished first");
}

#[cfg(test)]
#[test]
fn the_c_runtime_libraries_are_the_targets_own() {
    for triple in ["x86_64-pc-windows-gnu", "x86_64-pc-windows-msvc", "aarch64-pc-windows-gnullvm"] {
        assert!(c_runtime_libs(triple).is_empty(), "{triple}: Windows' C runtime has no libdl, and links its math and threads by default");
    }
    for triple in ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "x86_64-unknown-linux-musl"] {
        assert_eq!(c_runtime_libs(triple), ["-lm", "-lpthread", "-ldl"], "{triple}: libm, libpthread and libdl are libraries of their own");
    }
    assert!(c_runtime_libs("aarch64-apple-darwin").is_empty(), "macOS: libSystem holds them");
}

#[cfg(test)]
#[test]
fn test_selections_check_with_dev_dependencies() {
    let s = |v: &[&str]| -> Vec<String> {
        let owned: Vec<String> = v.iter().map(|x| x.to_string()).collect();
        cargo_selection(&owned.iter().collect::<Vec<_>>())
    };
    assert_eq!(s(&["--features", "a"]), ["--features", "a"]);
    assert_eq!(s(&["--bin", "x"]), ["--bin", "x"]);
    assert_eq!(s(&["--lib", "--features", "a"]), ["--features", "a", "--tests"]);
    assert_eq!(s(&["--bins", "--bin", "x"]), ["--tests"]);
    assert_eq!(s(&["--test", "it", "--test=two", "--no-default-features"]), ["--no-default-features", "--tests"]);
}

#[cfg(test)]
#[test]
fn script_selection_follows_every_unit_of_a_package() {
    // two units of `a` (host and target feature sets): the second one's dependency is a real build too
    let unit = |name: &str, deps: &[usize]| crate::unitgraph::RawUnit {
        name: name.to_string(), src_path: String::new(), edition: 2021, features: Vec::new(), proc_macro: false,
        deps: deps.iter().map(|&d| (d, String::new())).collect(), run_script: false,
        pkg: (String::new(), name.to_string(), "1.0.0".to_string()), path_source: false, registry: true, git: false, host_checks: None,
    };
    let raw = [unit("a", &[1]), unit("b", &[]), unit("a", &[3]), unit("c", &[]), unit("d", &[])];
    assert_eq!(dependency_packages(&raw, vec![0]), ["a", "b", "c"]);
    let build = std::path::Path::new("/w/build");
    assert!(is_target_out_dir("/w/build/x86_64-unknown-linux-gnu/release/build/a-1/out", build, "x86_64-unknown-linux-gnu"));
    assert!(!is_target_out_dir("/w/build/release/build/a-1/out", build, "x86_64-unknown-linux-gnu"));
    assert!(!is_target_out_dir("/elsewhere/x86_64-unknown-linux-gnu/out", build, "x86_64-unknown-linux-gnu"));
    let (scripts, libs): (Vec<String>, Vec<String>) = (vec!["a".into()], vec!["b".into()]);
    assert_ne!(selection_key(&scripts, &libs, b""), selection_key(&["a".into(), "b".into()], &[], b""), "a script package is not a library package");
    // a toolchain update: the scripts' outputs name the old toolchain's folders, and cargo would not
    // run them again in the same selection
    let clang = |v: &str| format!("Apple clang version {v}\nInstalledDir: /Library/Developer/CommandLineTools/usr/bin\n");
    assert_ne!(selection_key(&scripts, &libs, clang("17.0.0").as_bytes()), selection_key(&scripts, &libs, clang("17.0.1").as_bytes()), "another C toolchain is another cargo selection");
    assert_eq!(selection_key(&scripts, &libs, clang("17.0.0").as_bytes()), selection_key(&scripts, &libs, clang("17.0.0").as_bytes()));
}

#[cfg(test)]
#[test]
fn native_key_uses_sorted_resolved_packages() {
    let unit = |name: &str, version: &str, features: &[&str]| crate::unitgraph::RawUnit {
        name: name.into(), src_path: String::new(), edition: 2021,
        features: features.iter().map(|f| f.to_string()).collect(), proc_macro: false,
        deps: Vec::new(), run_script: false,
        pkg: (format!("packages/{name}"), name.into(), version.into()), path_source: false, registry: true, git: false, host_checks: None,
    };
    let a = unit("a", "1.0.0", &["fast", "std"]);
    let b = unit("b", "2.0.0", &[]);
    let key = resolved_packages_key(&[a.clone(), b.clone()]);
    assert_eq!(key, resolved_packages_key(&[b.clone(), unit("a", "1.0.0", &["std", "fast"]), a.clone()]),
        "unit order, duplicate targets and feature order must not change the key");
    assert_ne!(key, resolved_packages_key(&[a.clone(), unit("b", "2.0.1", &[])]),
        "a resolved version change must invalidate native artifacts");
    assert_ne!(key, resolved_packages_key(&[unit("a", "1.0.0", &["std"]), b.clone()]),
        "a resolved feature change must invalidate native artifacts");
    let mut other_source = a;
    other_source.pkg.0 = "other/a".into();
    assert_ne!(key, resolved_packages_key(&[other_source, b]),
        "a resolved source change must invalidate native artifacts");
}

/// The native key follows Relax's resolution of the native closure, features included, and the
/// files of its path packages: never the package a run is for, nor what lies outside the closure
/// (relax PR 115: a runner update whose resolver moves, but not the closure, keeps the build).
#[cfg(test)]
#[test]
fn native_key_follows_the_resolved_closure_and_its_path_sources() {
    let dir = std::env::temp_dir().join(format!("relax-native-key-{}", std::process::id()));
    let ws = dir.join("ws");
    for (rel, text) in [("n/build.rs", "fn main() {}\n"), ("h/src/lib.rs", "pub const LEVEL: u8 = 1;\n")] {
        let p = ws.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    let at = |rel: &str| ws.join(rel).display().to_string();
    let unit = |name: &str, dir: String, features: &[&str], deps: &[usize], path_source: bool| crate::unitgraph::RawUnit {
        name: name.into(), src_path: String::new(), edition: 2021, features: features.iter().map(|f| f.to_string()).collect(),
        proc_macro: false, deps: deps.iter().map(|&d| (d, String::new())).collect(), run_script: false,
        pkg: (dir, name.into(), "1.0.0".into()), path_source, registry: !path_source, git: false, host_checks: None,
    };
    // the package a run is for (`root`), the native package n (its lib, and its script, which
    // build-depends on the workspace crate h and the registry crate cc), and x outside the closure
    let graph = |root: &str, n_features: &[&str], x_features: &[&str]| Graph {
        crates: vec![crate::crates::CrateUnit { name: "n".into(), src_path: at("n/src/lib.rs"), edition: 2021, features: Vec::new(), deps: Vec::new(),
            host: None, proc_macro: false, bin: false, harness: false, build_script: false, version: "1.0.0".into(), registry: false, host_only: false }],
        root: 0,
        build_scripts: vec![BuildScript { krate: 0, also: Vec::new(), src_path: at("n/build.rs"), edition: 2021,
            features: n_features.iter().map(|f| f.to_string()).collect(), build_deps: vec![(3, "h".into()), (4, "cc".into())], links_deps: Vec::new(), kept: false, wants_units: false, profile: crate::resolve::ScriptProfile::RUN, host: false }],
        build_units: None, script_inputs: Default::default(),
        pkg: vec![(at("n"), "n".into(), "1.0.0".into())],
        cfgs: vec![Vec::new()],
        env: vec![Vec::new()],
        link_libs: Vec::new(),
        link_search: Vec::new(),
        workspace_root: String::new(),
        native: None,
        raw: vec![
            unit(root, at(root), &[], &[1, 5], true),
            unit("n", at("n"), n_features, &[], true),
            unit("n", at("n"), n_features, &[3, 4], true),
            unit("h", at("h"), &[], &[], true),
            unit("cc", "registry/cc-1.0.0".into(), &["parallel"], &[], false),
            unit("x", "registry/x-1.0.0".into(), x_features, &[], false),
        ],
        bins: Vec::new(),
    };
    let flags: Vec<String> = Vec::new();
    let relax_dir = dir.join("relax");
    let req = Request { workspace: ws.to_str().unwrap(), package: "app", cargo_flags: &flags, relax_dir: relax_dir.to_str().unwrap(), triple: "x86_64-unknown-linux-gnu", resolvable: |names, _, _, _| vec![false; names.len()], quiet: false };
    let g = graph("app", &["std"], &[]);
    let selected = |args: &[&str]| {
        let flags: Vec<_> = args.iter().map(|s| s.to_string()).collect();
        plan(&g, &[0], &Request { cargo_flags: &flags, ..req }).key
    };
    let tests = selected(&["--test", "a", "--test", "b"]);
    for args in [&["--lib"][..], &["--tests"], &["--test", "b"], &["--test=a"]] {
        assert_eq!(tests, selected(args), "the same native cargo check --tests: {args:?}");
    }
    assert_ne!(tests, selected(&[]), "a run need not build dev-dependencies");
    assert_ne!(tests, selected(&["--test", "a", "--features", "extra"]));
    assert_ne!(tests, selected(&["--tests", "--bin", "other"]));
    assert_ne!(selected(&["--tests", "--bin=a"]), selected(&["--tests", "--bin=b"]));
    assert_eq!(selected(&["--bin", "tool", "--test", "a"]), selected(&["--bin=tool", "--test", "b"]));

    let key = |g: &Graph| plan(g, &[0], &req).key;
    let k = key(&graph("app", &["std"], &["a"]));
    assert_eq!(k, key(&graph("second", &["std"], &["a"])), "another package with the same native closure must share the build");
    let mut host_only = graph("app", &["std"], &["a"]);
    host_only.crates[0].host_only = true;
    assert_ne!(k, key(&host_only), "a library used only by cargo has no target link inputs");
    assert!(plan(&host_only, &[0], &req).names.is_empty(), "an unlinked package has no native callbacks");
    let scripts = [ScriptOut { krate: 0, host: false, cfgs: Vec::new(), env: Vec::new(), out_dir: String::new(), system: Vec::new() }];
    let receipt = read_receipt(&write_receipt(&host_only, &[0], &scripts, None, dir.to_str().unwrap()).unwrap()).unwrap();
    assert!(receipt.inherited_scripts(&host_only, &[0], true).is_some());
    assert!(receipt.inherited_scripts(&g, &[0], true).is_none(), "the same script as a target dependency needs a new link");
    host_only.raw[0].proc_macro = true;
    assert_ne!(k, key(&host_only), "a host library used by the JIT still has the host's script probes");
    assert!(receipt.inherited_scripts(&host_only, &[0], true).is_none(), "the JIT needs the dependency's library too");
    let mut both = graph("app", &["std"], &[]);
    both.crates[0].host = Some(crate::crates::HostUnit { features: vec![], deps: vec![], build_outputs: None });
    let mut host = both.build_scripts[0].clone();
    host.host = true;
    both.build_scripts.push(host);
    let read = |scripts: &[ScriptOut]| read_receipt(&write_receipt(&both, &[0], scripts, None, dir.to_str().unwrap()).unwrap()).unwrap();
    assert!(read(&scripts).inherited_scripts(&both, &[0], true).is_none(), "the host script's outputs are missing");
    let complete = read(&[scripts[0].clone(), ScriptOut { host: true, cfgs: vec!["host".into()], ..scripts[0].clone() }]);
    assert_eq!(complete.inherited_scripts(&g, &[0], true).unwrap().len(), 1);
    assert_eq!(complete.inherited_scripts(&both, &[0], true).unwrap()[1].cfgs, ["host"]);
    assert_eq!(complete.inherited_scripts(&g, &[0], false).unwrap()[0].cfgs, ["host"]);
    assert_eq!(k, key(&graph("app", &["std"], &["a", "b"])), "a resolution that moves outside the native closure (a runner update's resolver) must keep the build");
    assert_ne!(k, key(&graph("app", &["std", "static"], &["a"])), "the closure's resolved features must be in the key");
    std::fs::write(ws.join("h/src/lib.rs"), "pub const LEVEL: u8 = 2;\n").unwrap();
    assert_ne!(k, key(&graph("app", &["std"], &["a"])), "a path build-dependency's source must be in the key");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(test)]
#[test]
fn a_cached_cargo_run_stands_while_what_it_names_is_there() {
    let dir = std::env::temp_dir().join(format!("relax-native-cached-{}", std::process::id()));
    let pkg = [(String::new(), "cfg_only".to_string(), "1.0.0".to_string())];
    let scripts = [linked_script(0)];
    // cargo's record of the script's run (its stdout) beside its OUT_DIR, and in the run folder of
    // cargo's newer build-dir layout: read only beside it, no warm run matched (11-14)
    for (layout, home, stdout) in [("beside", "cfg_only-0123", "output"), ("run folder", "cfg_only/0123", "run/stdout")] {
        let home = dir.join(home);
        let out_dir = home.join("out");
        let stdout = home.join(stdout);
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::create_dir_all(stdout.parent().unwrap()).unwrap();
        let lib = home.join("libnative.so");
        let lib = lib.to_str().unwrap();
        let quoted = out_dir.to_str().unwrap().replace('\\', "\\\\").replace('"', "\\\"");
        std::fs::write(&stdout, b"cargo:rustc-cfg=has_feature\ncargo:rerun-if-env-changed=RELAX_CACHED_RUN_UNSET\n").unwrap();
        let run = run_stamp(out_dir.to_str().unwrap());
        assert!(!run.is_empty(), "{layout}: the script's run is found");
        assert_eq!(declared_env(out_dir.to_str().unwrap()), vec![("RELAX_CACHED_RUN_UNSET".to_string(), None)], "{layout}: the variables it declared");
        let msg_run = |libs: &str, run: &str| format!(r#"{{"relax_host":false,"relax_run":"{run}","reason":"build-script-executed","package_id":"registry+https://example.test/index#cfg_only@1.0.0","linked_libs":{libs},"linked_paths":["native={quoted}"],"cfgs":["has_feature"],"env":[["GENERATED","yes"]],"out_dir":"{quoted}"}}"#);
        let msg = |libs: &str| msg_run(libs, &run);
        let hit = |m: &str| cached(&pkg, &scripts, m, lib).is_some();
        // a script that links nothing leaves no library to find: cargo is not run again
        assert!(hit(&msg("[]")), "{layout}: a cfg/env-only script's run is reused without a library");
        // one that links something needs the linked library
        assert!(!hit(&msg(r#"["dylib=m"]"#)), "{layout}: a system library to link, no library yet");
        assert!(!hit(&msg(r#"["static=gen"]"#)), "{layout}: an archive missing from its search path");
        std::fs::write(out_dir.join("libgen.a"), b"!<arch>\n").unwrap();
        assert!(!hit(&msg(r#"["static=gen"]"#)), "{layout}: an archive to link, no library yet");
        std::fs::write(lib, b"").unwrap();
        assert!(hit(&msg(r#"["static=gen"]"#)) && hit(&msg(r#"["dylib=m"]"#)), "{layout}: the linked library is there");
        let m = msg("[]");
        assert!(!hit(&m[..m.len() - 1]), "{layout}: a cut-off message file is no hit");
        // the OUT_DIR is shared with other keys' builds of the selection: a later run of the
        // script (under another key) left it as that run wrote it, so the receipt is no hit
        assert!(!hit(&msg_run("[]", "")), "{layout}: a receipt that saw no run of the script");
        std::fs::write(&stdout, b"cargo:rustc-cfg=other_feature\n").unwrap();
        assert!(!hit(&msg("[]")), "{layout}: the script ran again since the receipt");
        assert!(hit(&msg_run("[]", &run_stamp(out_dir.to_str().unwrap()))), "{layout}: the receipt of that later run");
        // generated sources live in OUT_DIR: a run whose OUT_DIR is gone is no hit, library or not
        std::fs::remove_dir_all(&out_dir).unwrap();
        assert!(!hit(&msg("[]")) && !hit(&msg(r#"["dylib=m"]"#)), "{layout}: a removed OUT_DIR");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// relax issue 46 (the prune's units, after makepad/relax#47): key directories and both tiers'
/// cargo selections, kept by what the roots name, not by size.
#[cfg(test)]
#[test]
fn the_native_prune_keeps_what_the_roots_name() {
    let dir = std::env::temp_dir().join(format!("relax-native-prune-{}", std::process::id()));
    let native = dir.join("native");
    let unit = |rel: &str| -> std::path::PathBuf {
        let p = native.join(rel);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("blob"), b"built").unwrap();
        p
    };
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(native.join("roots")).unwrap();
    let root = |name: &str, workspace: &std::path::Path, key: &str, selection: &str| {
        std::fs::write(native.join("roots").join(name), format!("{}\n{key}\n{selection}\n", workspace.display())).unwrap();
    };
    // two slots of a workspace (a run and a test of it: the second as a build writes it), and a
    // slot of a workspace that is gone
    root("00000000000000a1", &workspace, "aaaaaaaaaaaaaaaa", "1111111111111111");
    let relax_dir = dir.to_str().unwrap();
    let flags = vec!["--tests".to_string()];
    let req = Request { workspace: workspace.to_str().unwrap(), package: "app", cargo_flags: &flags, relax_dir, triple: "x86_64-unknown-linux-gnu", resolvable: |names, _, _, _| vec![false; names.len()], quiet: false };
    let plan = Plan { scripts: Vec::new(), script_pkgs: Vec::new(), lib_pkgs: Vec::new(), flags: flags.clone(), names: Vec::new(), key: 0xabababababababab, selection: 0x1111111111111111,
        dir: String::new(), messages_path: String::new(), lib_path: String::new(), fast_mark: String::new() };
    write_root(&req, &plan).unwrap();
    assert_eq!(std::fs::read_dir(native.join("roots")).unwrap().count(), 2, "one root file per slot, no temporary left");
    root("00000000000000b1", &dir.join("removed"), "bbbbbbbbbbbbbbbb", "2222222222222222");
    let named = [unit("aaaaaaaaaaaaaaaa"), unit("abababababababab"), unit("cargo-target/1111111111111111"), unit("cargo-target-opt/1111111111111111")];
    // a slot's superseded build, the gone workspace's build, a selection no root uses
    let unnamed = [unit("cccccccccccccccc"), unit("bbbbbbbbbbbbbbbb"), unit("cargo-target/2222222222222222"), unit("cargo-target-opt/3333333333333333")];
    // not the cache's: stays whatever its age
    let foreign = unit("not-a-key");
    // everything changed before `since`: what no root names goes
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
    assert_eq!(prune(&native, later, true), unnamed.len());
    for p in &named { assert!(p.join("blob").is_file(), "a root names {}", p.display()); }
    for p in &unnamed { assert!(!p.exists(), "no root names {}", p.display()); }
    assert!(foreign.is_dir(), "a directory that is not a key or a selection");
    assert!(!native.join("roots/00000000000000b1").exists(), "the root of a workspace that is gone");
    assert_eq!(std::fs::read_dir(native.join("roots")).unwrap().count(), 2, "the workspace's two roots stay");
    assert_eq!(std::fs::read_dir(native.join("trash")).map_or(0, |d| d.count()), 0, "the trash is emptied");
    // a directory no root names yet, changed after `since` (a build of a Relax without roots in
    // flight): stays
    let fresh = unit("cargo-target/4444444444444444");
    let since = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
    assert_eq!(prune(&native, since, true), 0);
    assert!(fresh.join("blob").is_file(), "a fresh selection");
    // the lock held (a root being written): the prune leaves everything for the next start. (A
    // child another test spawns may hold it for a moment after it was let go, `prune`: so this
    // test waits for it, and the prunes that must run wait.)
    let held = native_lock(&native, true).unwrap();
    assert_eq!(prune(&native, later, false), 0);
    assert!(fresh.is_dir());
    drop(held);
    assert_eq!(prune(&native, later, true), 1);
    // a shared workspace's run (RELAX_SHARE: its workspace is a folder mount's virtual path, on no
    // disk) names the checkout on disk: the slot of a run in the checkout itself, which the prune
    // finds and keeps with its build
    let shared = format!("{}/vfs/share/native-prune", dir.display());
    crate::vfs::mount_folder(&shared, &workspace);
    let req = Request { workspace: &shared, ..req };
    let plan = Plan { key: 0xdddddddddddddddd, selection: 0x5555555555555555, ..plan };
    write_root(&req, &plan).unwrap();
    let texts: Vec<String> = std::fs::read_dir(native.join("roots")).unwrap().flatten().map(|e| std::fs::read_to_string(e.path()).unwrap()).collect();
    assert_eq!(texts.len(), 2, "the checkout's slot, replaced: {texts:?}");
    let disk = crate::vfs::normalize_path(workspace.to_str().unwrap());
    assert!(texts.contains(&format!("{disk}\ndddddddddddddddd\n5555555555555555\n")), "{texts:?}");
    let built = [unit("dddddddddddddddd"), unit("cargo-target/5555555555555555")];
    assert_eq!(prune(&native, later, true), 1, "the build the replaced root named");
    for p in &built { assert!(p.join("blob").is_file(), "the shared run's root names {}", p.display()); }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A path package of a shared workspace (RELAX_SHARE) is a folder mount's virtual path, on no
/// disk: the native key hashes its files in the checkout, so an edit in it builds again (read as
/// a disk path, it hashed nothing).
#[cfg(test)]
#[test]
fn a_shared_path_packages_files_are_hashed_in_its_checkout() {
    let dir = std::env::temp_dir().join(format!("relax-native-shared-hash-{}", std::process::id()));
    let pkg = dir.join("checkout/h");
    std::fs::create_dir_all(pkg.join("src")).unwrap();
    std::fs::write(pkg.join("src/lib.rs"), "pub const LEVEL: u8 = 1;\n").unwrap();
    let shared = format!("{}/vfs/share/native-hash", dir.display());
    crate::vfs::mount_folder(&shared, &dir.join("checkout"));
    let hash = |p: &str| {
        let mut h = 0xcbf29ce484222325;
        hash_package_dir(p, &mut h);
        h
    };
    let virtual_dir = format!("{shared}/h");
    let one = hash(&virtual_dir);
    assert_eq!(one, hash(pkg.to_str().unwrap()), "the virtual path hashes the checkout's files");
    std::fs::write(pkg.join("src/lib.rs"), "pub const LEVEL: u8 = 2;\n").unwrap();
    assert_ne!(one, hash(&virtual_dir), "an edit in the shared package changes its hash");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(test)]
#[test]
fn cargo_argfile_preserves_stub_selection_and_output_arguments() {
    use std::ffi::OsString;
    let file = std::env::temp_dir().join(format!("relax-native-args-{}.txt", std::process::id()));
    std::fs::write(&file, "--crate-name\r\napplication\r\n--out-dir\r\na path with spaces\r\n@inside\r\n").unwrap();
    let args = [OsString::from("--test"), format!("@{}", file.display()).into()];
    let parsed = cargo_rustc_args(&args).unwrap();
    std::fs::remove_file(file).unwrap();
    assert_eq!(parsed, ["--test", "--crate-name", "application", "--out-dir", "a path with spaces", "@inside"]);
}

#[cfg(test)]
#[test]
fn the_native_library_links_with_the_programs_c_compiler_linker() {
    let linker = |args: &[&str]| linker_of(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
    assert_eq!(linker(&["--target", "x86_64-unknown-linux-gnu", "--crate-type", "bin", "-C", "linker=/opt/x/bin/clang", "-C", "link-arg=-fuse-ld=/opt/m/bin/mold"]).as_deref(),
        Some("/opt/x/bin/clang"), "clang is the driver for the program's mold argument");
    assert_eq!(linker(&["-Clinker=gcc", "-C", "linker=clang"]).as_deref(), Some("clang"), "the last linker wins");
    assert_eq!(linker(&["--codegen=linker=x86_64-linux-gnu-gcc"]).as_deref(), Some("x86_64-linux-gnu-gcc"), "the long codegen option keeps the target's gcc driver");
    assert_eq!(linker(&["--codegen", "linker=clang"]).as_deref(), Some("clang"), "the separate long codegen option keeps the driver");
    assert_eq!(linker(&["-C linker=clang"]).as_deref(), Some("clang"), "the spaced codegen option keeps the driver");
    assert_eq!(linker(&["--target", "x86_64-unknown-linux-gnu"]), None, "no linker keeps the native library's cc");
    assert_eq!(linker(&["-Clinker=clang", "-C", "linker="]), None, "an empty last linker keeps the native library's cc");
    for name in ["ld", "ld.lld", "/usr/bin/ld.gold", "x86_64-linux-gnu-ld", "ld64", "ld64.lld", "lld", "rust-lld", "wasm-ld", "wasm32-wasm-ld", "link", "lld-link", "emcc"] {
        assert_eq!(linker(&["--target", "x86_64-unknown-linux-gnu", "-C", &format!("linker={name}")]), None, "{name} is not a C compiler driver");
    }
    for name in ["cc", "c++", "gcc", "g++", "clang", "clang++", "target-cc", "target-gcc", "target-g++", "target-clang", "target-clang++", "/bin/clang.exe"] {
        assert_eq!(linker(&["--target=x86_64-pc-windows-msvc", "-C", &format!("linker={name}")]).as_deref(), Some(name), "{name} is a C compiler driver even for an msvc target");
    }
    assert_eq!(linker(&["-C", "linker=clang", "-C", "linker-flavor=ld.lld"]), None, "an explicit bare linker flavour overrides the clang name");
    for flavor in ["gcc", "gnu-cc", "gnu-lld-cc", "darwin-cc", "darwin-lld-cc", "unix-cc"] {
        assert_eq!(linker(&["-C", "linker=clang", "-C", &format!("linker-flavor={flavor}")]).as_deref(), Some("clang"), "{flavor} drives the linker as a C compiler");
    }
    assert_eq!(linker(&["-Clinker=clang", "-Clinker-flavor=gcc", "--codegen=linker-flavor=ld.lld"]), None, "the last long linker flavour overrides the attached flavour");
    assert_eq!(linker(&["-Clinker=clang", "-C linker-flavor=ld.lld", "--codegen", "linker-flavor=gcc"]).as_deref(), Some("clang"), "the last separate flavour overrides the spaced flavour");
    assert_eq!(linker(&["-Clinker=mylinker"]).as_deref(), Some("mylinker"), "an unknown linker and unknown target default to a C compiler driver");
    for (target, want) in [("x86_64-unknown-linux-gnu", Some("mylinker")), ("x86_64-pc-windows-msvc", None), ("x86_64-unknown-uefi", None), ("wasm32-unknown-unknown", None)] {
        assert_eq!(linker(&["--target", target, "-C", "linker=mylinker"]).as_deref(), want, "an unknown linker follows the default flavour of {target}");
    }

    let dir = std::env::temp_dir().join(format!("relax-native-linker-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("app"), "/bin/clang\n-fuse-ld=/m/bin/mold\n-Wl,-rpath,/x").unwrap();
    std::fs::write(dir.join("other"), "\n-Wl,-rpath,/y").unwrap();
    assert_eq!(program_link(&dir, "app", &[]), (vec!["-fuse-ld=/m/bin/mold".to_string(), "-Wl,-rpath,/x".to_string()], Some("/bin/clang".to_string())),
        "the selected program keeps its linker and both arguments");
    assert_eq!(program_link(&dir, "other", &[]), (vec!["-Wl,-rpath,/y".to_string()], None),
        "an empty first line keeps cc and the following argument");

    let out = outputs_with(&[], &[], "{\"relax_link_args\":[\"-fuse-ld=/m/bin/mold\"],\"relax_linker\":\"/bin/clang\"}\n").expect("the kept linker and its arguments must parse");
    assert_eq!(out.link_args, ["-fuse-ld=/m/bin/mold"], "the kept run keeps the program's link argument");
    assert_eq!(out.linker.as_deref(), Some("/bin/clang"), "the kept run keeps the program's linker");
    let old = outputs_with(&[], &[], "{\"relax_link_args\":[\"-Wl,-rpath,/x\"]}\n").expect("an older kept run must parse");
    assert_eq!(old.link_args, ["-Wl,-rpath,/x"], "an older kept run keeps its link arguments");
    assert_eq!(old.linker, None, "an older kept run keeps cc when no linker was recorded");
    let empty = outputs_with(&[], &[], "{\"relax_link_args\":[],\"relax_linker\":\"\"}\n").expect("an empty kept linker must parse");
    assert_eq!(empty.linker, None, "an empty kept linker keeps cc");

    let workspace = dir.join("workspace");
    std::fs::create_dir_all(workspace.join(".cargo")).unwrap();
    let config = workspace.join(".cargo/config.toml");
    std::fs::write(&config, "[target.x86_64-unknown-linux-gnu]\nlinker = \"tools/cc-wrap\"\n").unwrap();
    let configured = configured_linker(workspace.to_str().unwrap(), "x86_64-unknown-linux-gnu").unwrap();
    assert_eq!(crate::vfs::normalize_path(&configured), crate::vfs::normalize_path(workspace.join("tools/cc-wrap").to_str().unwrap()),
        "a relative linker path resolves against the folder holding the cargo config folder");
    std::fs::write(&config, "[target.x86_64-unknown-linux-gnu]\nlinker = \"clang\"\n").unwrap();
    assert_eq!(configured_linker(workspace.to_str().unwrap(), "x86_64-unknown-linux-gnu").as_deref(), Some("clang"),
        "a bare configured linker stays a PATH lookup");
    // the key reads the linker's file without running it: another file under the name is another key
    let tool = dir.join("tool");
    std::fs::write(&tool, "a").unwrap();
    let before = linker_stamp(tool.to_str().unwrap());
    std::fs::write(&tool, "abc").unwrap();
    assert!(!before.is_empty() && linker_stamp(tool.to_str().unwrap()) != before, "a changed linker file changes its stamp");
    assert!(linker_stamp(dir.join("missing").to_str().unwrap()).is_empty(), "a linker with no file has an empty stamp");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(test)]
#[test]
fn msvc_archive_lookup_modifiers_and_coff_symbol_export_table() {
    let dir = std::env::temp_dir().join(format!("relax-native-msvc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Build a minimal COFF AMD64 object with:
    // - .text (code) defining `mi_malloc` (fn) and `DllMain` (filtered)
    // - .data (data) defining `my_global_table` (long name in string table) and `??_C@03ABC@` (filtered)
    // - .tls$ (TLS) defining `my_tls_slot` (marked TLS, omitted from .def)
    // - .drectve (LNK_INFO) with `/DEFAULTLIB:MSVCRT` (marks has_crt_defaultlib, filtered)
    // - undefined ref `GetCurrentProcessId` and COMMON tentative data `common_buf`
    let mut obj = Vec::new();
    let drectve_data = b" /DEFAULTLIB:MSVCRT ";
    let nsec: u16 = 4;
    let sec_table_end = 20 + (nsec as usize) * 40;
    let drectve_off = sec_table_end;
    let sym_off = drectve_off + drectve_data.len();

    let mut strtab = Vec::new();
    strtab.extend_from_slice(&0u32.to_le_bytes()); // patched after pushing strings
    let mut add_str = |s: &str| -> u32 {
        let off = strtab.len() as u32;
        strtab.extend_from_slice(s.as_bytes());
        strtab.push(0);
        off
    };
    let mut sym_entries: Vec<[u8; 18]> = Vec::new();
    let mut add_sym = |name: &str, value: u32, sec: i16, ty: u16, cls: u8| {
        let mut e = [0u8; 18];
        if name.len() <= 8 {
            e[..name.len()].copy_from_slice(name.as_bytes());
        } else {
            let off = add_str(name);
            e[4..8].copy_from_slice(&off.to_le_bytes());
        }
        e[8..12].copy_from_slice(&value.to_le_bytes());
        e[12..14].copy_from_slice(&sec.to_le_bytes());
        e[14..16].copy_from_slice(&ty.to_le_bytes());
        e[16] = cls;
        sym_entries.push(e);
    };
    add_sym("mi_malloc", 0, 1, 0x20, 2);
    add_sym("DllMain", 16, 1, 0x20, 2);
    add_sym("my_global_table", 0, 2, 0, 2);
    add_sym("??_C@03ABC@", 8, 2, 0, 2);
    add_sym("my_tls_slot", 0, 3, 0, 2);
    add_sym("GetCurrentProcessId", 0, 0, 0, 2);
    add_sym("common_buf", 64, 0, 0, 2);
    let strtab_len = strtab.len() as u32;
    strtab[0..4].copy_from_slice(&strtab_len.to_le_bytes());

    // COFF header (20 bytes)
    obj.extend_from_slice(&0x8664u16.to_le_bytes());
    obj.extend_from_slice(&nsec.to_le_bytes());
    obj.extend_from_slice(&0u32.to_le_bytes());
    obj.extend_from_slice(&(sym_off as u32).to_le_bytes());
    obj.extend_from_slice(&(sym_entries.len() as u32).to_le_bytes());
    obj.extend_from_slice(&0u16.to_le_bytes());
    obj.extend_from_slice(&0u16.to_le_bytes());

    let mut add_sec = |name: &[u8; 8], raw_sz: u32, raw_ptr: u32, chars: u32| {
        let mut sh = [0u8; 40];
        sh[..8].copy_from_slice(name);
        sh[16..20].copy_from_slice(&raw_sz.to_le_bytes());
        sh[20..24].copy_from_slice(&raw_ptr.to_le_bytes());
        sh[36..40].copy_from_slice(&chars.to_le_bytes());
        obj.extend_from_slice(&sh);
    };
    add_sec(b".text\0\0\0", 0, 0, 0x6000_0020);
    add_sec(b".data\0\0\0", 0, 0, 0xC000_0040);
    add_sec(b".tls$\0\0\0", 0, 0, 0xC000_0040);
    add_sec(b".drectve", drectve_data.len() as u32, drectve_off as u32, 0x0010_0A00);
    obj.extend_from_slice(drectve_data);
    for e in &sym_entries {
        obj.extend_from_slice(e);
    }
    obj.extend_from_slice(&strtab);

    // Wrap into an ar archive alongside a `/` linker member and a short import member.
    let mut ar = b"!<arch>\n".to_vec();
    let mut push_member = |name: &str, data: &[u8]| {
        let mut hdr = [b' '; 60];
        hdr[..name.len()].copy_from_slice(name.as_bytes());
        let sz = data.len().to_string();
        hdr[48..48 + sz.len()].copy_from_slice(sz.as_bytes());
        hdr[58] = b'`';
        hdr[59] = b'\n';
        ar.extend_from_slice(&hdr);
        ar.extend_from_slice(data);
        if data.len() % 2 == 1 {
            ar.push(b'\n');
        }
    };
    push_member("/", &[0, 0, 0, 0]);
    push_member("imp.dll", b"\0\0\xff\xff\0\0\x64\x86\0\0\0\0\0\0\0\0\0\0\0\0");
    push_member("mimalloc.obj", &obj);

    let archive = dir.join("mimalloc.lib");
    std::fs::write(&archive, &ar).unwrap();
    let summary = coff_archive_symbols(&[archive.to_string_lossy().into_owned()]).unwrap();
    assert!(summary.has_crt_defaultlib);
    assert_eq!(summary.symbols.get("mi_malloc"), Some(&CoffSymbol { is_tls: false, is_data: false }));
    assert_eq!(summary.symbols.get("my_global_table"), Some(&CoffSymbol { is_tls: false, is_data: true }));
    assert_eq!(summary.symbols.get("common_buf"), Some(&CoffSymbol { is_tls: false, is_data: true }));
    assert_eq!(summary.symbols.get("my_tls_slot"), Some(&CoffSymbol { is_tls: true, is_data: true }));
    assert!(!summary.symbols.contains_key("DllMain"));
    assert!(!summary.symbols.contains_key("??_C@03ABC@"));
    assert_eq!(summary.members.len(), 1);
    assert_eq!(summary.members[0].refs, vec!["GetCurrentProcessId"]);
    assert_eq!(
        msvc_def_contents(&summary.symbols),
        "EXPORTS\n    common_buf DATA\n    mi_malloc\n    my_global_table DATA\n"
    );

    // Check linked_libs modifiers (`static:+whole-archive,+verbatim=app.lib`, `raw-dylib=...`).
    let res_lib = dir.join("app.lib");
    std::fs::write(&res_lib, b"!<arch>\n").unwrap();
    let pkg = vec![(String::new(), "demo-sys".to_string(), "1.0.0".to_string())];
    let scripts = [linked_script(0)];
    let msg = format!(
        r#"{{"reason":"build-script-executed","package_id":"registry+https://github.com/rust-lang/crates.io-index#demo-sys@1.0.0","linked_libs":["static:+whole-archive,+verbatim=app.lib","raw-dylib=kernel32","dylib=advapi32"],"linked_paths":["native={}"],"cfgs":[],"env":[],"out_dir":""}}"#,
        dir.display().to_string().replace('\\', "\\\\")
    );
    let out = outputs_with(&pkg, &scripts, &msg).unwrap();
    assert_eq!(out.archives, vec![format!("{}/app.lib", dir.display())]);
    assert_eq!(out.dylibs, vec!["advapi32"]);

    // Executable-only MSVC link args are dropped for `/DLL` while `/DEBUG:NONE` is kept.
    let kept = msvc_dll_link_args(&[
        "/DEBUG:NONE".into(),
        "/SUBSYSTEM:WINDOWS".into(),
        "-entry:mainCRTStartup".into(),
        "extra.res".into(),
    ]);
    assert_eq!(kept, vec!["/DEBUG:NONE", "extra.res"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&STARTED, std::sync::atomic::AtomicBool::new(false));
    // the next run snapshots its inputs anew (a cargo still running adds its lock back as it ends)
    OWN_LOCKS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    // read again by the next run: the toolchain may have been updated in between
    reset(&C_TOOLCHAIN, std::sync::OnceLock::new());
}
