//! The crate graph of one cargo package for `makepad run`: cargo's unit graph (lib, proc-macro
//! and the package's bin), build-script results (cfgs, link libraries, OUT_DIR, rustc-env) and
//! the per-crate compile-time environment that `env!` reads (CARGO_MANIFEST_DIR,
//! CARGO_PKG_*, OUT_DIR).
//!
//! Build scripts run as Relax programs: this executable started again on the script's units (its
//! build-dependencies and the script as a bin, run_one), with cargo's environment; its `cargo:`
//! lines are read like cargo does, the output kept with cargo's rerun rules. No rustc.

use crate::crates::{CrateUnit, HostUnit};
pub use crate::resolve::{GraphUnit, Unified, Unify, Units};
use relax_session::sync::{Condvar, Mutex};
use std::sync::Arc;

#[path = "unitgraph_noop.rs"]
mod noop;

#[derive(Clone)]
pub struct BuildScript {
    /// crate index (into `Graph::crates`) of the lib the script belongs to
    pub krate: usize,
    /// the package's other crates that depend on the same run of the script (its bins): cargo runs
    /// a package's script once, every target of the package gets its output
    pub also: Vec<usize>,
    pub src_path: String,
    pub edition: u16,
    pub features: Vec<String>,
    /// build-dependencies: (raw unit index, extern crate name), compiled with the host rustc
    pub build_deps: Vec<(usize, String)>,
    /// the scripts (indices into `Graph::build_scripts`) of the package's dependencies with
    /// `links =`: cargo runs them first and gives this script their metadata as
    /// `DEP_<LINKS>_<KEY>` (the unit graph lists their runs among this run's dependencies)
    pub links_deps: Vec<usize>,
    /// its package's manifest keeps it (`[package.metadata.relax] build-script = "keep"`): it runs
    /// as a Relax program, unless a host answers it (`ScriptAnswer`)
    pub kept: bool,
    /// Its build script reads the package units of the enclosing build.
    pub wants_units: bool,
    /// what the script is told of its profile (PROFILE, OPT_LEVEL, DEBUG): a run's builds are
    /// release's, a test's its profile's (relax-compiler run.rs)
    pub profile: crate::resolve::ScriptProfile,
    /// the host side's own run of the script, for a crate the program and the macro world both
    /// use with different features: cargo lists a run per feature set, each with its OUT_DIR, and
    /// this one's output is the macro world's copy's (`HostUnit::build_outputs`), never the
    /// program's (relax issue 220)
    pub host: bool,
}

impl BuildScript {
    /// every crate the script's output goes to
    pub fn krates(&self) -> Vec<usize> { std::iter::once(self.krate).chain(self.also.iter().copied()).collect() }
}

/// A unit as cargo lists it (for compiling build-dependencies with the host rustc).
#[derive(Clone)]
pub struct RawUnit {
    pub name: String,
    pub src_path: String,
    pub edition: u16,
    pub features: Vec<String>,
    pub proc_macro: bool,
    pub deps: Vec<(usize, String)>,
    /// a `run-custom-build` unit: running its package's build script (deps[0] compiles it)
    pub run_script: bool,
    /// (manifest dir, package name, package version)
    pub pkg: (String, String, String),
    /// a path package outside the sysroot (its cargo pkg_id is `path+`): its files are its source,
    /// where a registry or git package is its id and a sysroot crate is Relax's own
    pub path_source: bool,
    /// a registry or git package (cargo's pkg_id is no `path+`; a sysroot crate's is): what a
    /// build script's unit graph says of it (`script_units`), so the script's run sees its
    /// third-party packages as this run does
    pub registry: bool,
    /// a git package (cargo's pkg_id is `git+`): its repository is its source (a confined
    /// script's read root, `script_folders`)
    pub git: bool,
    /// the checks its profile gives the unit as a host unit, which a build script's run builds it
    /// with (`makepad test`'s profile: run.rs; a build script's run: its graph's)
    pub host_checks: Option<crate::resolve::ProfileChecks>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ScriptInput {
    Path { path: String, confined: bool },
    Environment { name: String, confined: bool },
    /// An actual script that named no inputs gets Cargo's package-wide default.
    Package { path: String, confined: bool },
}

pub struct Graph {
    pub crates: Vec<CrateUnit>,
    /// the package's bin (or lib when it has none)
    pub root: usize,
    pub build_scripts: Vec<BuildScript>,
    pub build_units: Option<String>,
    /// Rerun inputs by affected target, including answers supplied by the host.
    pub script_inputs: std::collections::BTreeSet<(usize, ScriptInput)>,
    /// per crate: (manifest dir, package name, package version)
    pub pkg: Vec<(String, String, String)>,
    /// per crate: extra cfgs from its build script (`name` or `name="value"`)
    pub cfgs: Vec<Vec<String>>,
    /// per crate: compile-time environment for env!()
    pub env: Vec<Vec<(String, String)>>,
    /// libraries the build scripts link: (name, framework, named by a confined script: the run
    /// never finds it in the working folder, relax-compiler os/proc.rs `load_library_outside_cwd`)
    pub link_libs: Vec<(String, bool, bool)>,
    /// Absolute folders from build scripts' `rustc-link-search` and `-L` in `rustc-flags`, in
    /// declaration order. On Windows, os/proc.rs `load_library` searches them before LIB and the SDK, as
    /// link.exe searches its /LIBPATH folders first.
    pub link_search: Vec<String>,
    /// Units::workspace_root
    pub workspace_root: String,
    /// `--allow-c`: the shared library the native dependencies were linked into (native.rs)
    pub native: Option<crate::native::NativeLib>,
    pub raw: Vec<RawUnit>,
    /// `makepad check` of a package with several bins (and no --bin): every bin's crate (cargo
    /// check checks all targets); the root is the first. Empty otherwise.
    pub bins: Vec<usize>,
}

impl Graph {
    /// A script whose outputs follow from the graph and its declared inputs,
    /// without running arbitrary build code or a native toolchain.
    pub fn answered(&self, bs: &BuildScript) -> bool {
        noop::script(bs, &self.raw) || matches!(script_role(&self.pkg[bs.krate].1, bs),
            ScriptRole::Native(_) | ScriptRole::Answered(_) | ScriptRole::SelfStamp | ScriptRole::SolidcoreFixes)
    }

    /// The graph's crates as nodes (crates::CrateNode, the program side); `cfgs`: their effective
    /// cfg sets, one per crate (features, `test`, build-script cfgs, the profile's checks).
    pub fn crate_nodes<'a>(&'a self, cfgs: &'a [crate::cfg::CfgSet]) -> Vec<crate::crates::CrateNode<'a>> {
        self.crates.iter().zip(cfgs).zip(&self.env).map(|((c, cfg), env)| crate::crates::CrateNode::target(c, &cfg.set, env)).collect()
    }

    /// Each crate's graph node environment (crates::crate_envs), index for index with `crates`,
    /// from its environment as the build scripts left it; `config`: cargo's `[env]` for the run.
    pub fn crate_envs(&self, cfgs: &[crate::cfg::CfgSet], config: &[(String, String)]) -> Result<Vec<Arc<crate::crates::CrateEnv>>, String> {
        if cfgs.len() != self.crates.len() || self.env.len() != self.crates.len() {
            return Err(format!("{} crates, {} cfg sets and {} environments", self.crates.len(), cfgs.len(), self.env.len()));
        }
        crate::crates::crate_envs(&self.crate_nodes(cfgs), config)
    }

    /// An independent owner for script execution while the loader consumes crate outputs.
    fn script_snapshot(&self) -> Self {
        let crates = self.crates.iter().map(|c| CrateUnit { name: c.name.clone(), src_path: c.src_path.clone(),
            edition: c.edition, features: c.features.clone(), deps: c.deps.clone(), proc_macro: c.proc_macro,
            bin: c.bin, harness: c.harness, build_script: c.build_script, version: c.version.clone(),
            registry: c.registry, host_only: c.host_only, host: c.host.as_ref().map(|h| HostUnit {
                features: h.features.clone(), deps: h.deps.clone(), build_outputs: h.build_outputs.clone() }) }).collect();
        Self { crates, root: self.root, build_scripts: self.build_scripts.clone(), build_units: self.build_units.clone(), script_inputs: self.script_inputs.clone(),
            pkg: self.pkg.clone(), cfgs: self.cfgs.clone(), env: self.env.clone(), link_libs: self.link_libs.clone(),
            link_search: self.link_search.clone(), workspace_root: self.workspace_root.clone(), native: self.native.clone(),
            raw: self.raw.clone(), bins: self.bins.clone() }
    }
}

/// "path+file:///a/b/platform#makepad-platform@2.0.0" -> ("/a/b/platform", "makepad-platform", "2.0.0");
/// "path+file:///a/b/counter#1.0.0" -> name = last path component.
/// The directory holding the Cargo.toml nearest above `src` ("" if none).
pub fn manifest_dir_of(src: &str) -> String {
    let mut p = std::path::Path::new(src).parent();
    while let Some(d) = p {
        if crate::vfs::is_file(d.join("Cargo.toml")) {
            return d.display().to_string();
        }
        p = d.parent();
    }
    String::new()
}

/// The path of a file URL's path part: a Windows drive path comes as "/C:/a/b" (RFC 8089).
fn file_url_path(p: &str) -> String {
    let b = p.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        p[1..].to_string()
    } else {
        p.to_string()
    }
}

pub(crate) fn parse_pkg_id(id: &str) -> (String, String, String) {
    let (url, frag) = match id.rfind('#') {
        Some(i) => (&id[..i], &id[i + 1..]),
        None => (id, ""),
    };
    let dir = match url.find("file://") {
        Some(i) => file_url_path(&url[i + 7..]),
        None => String::new(),
    };
    let (name, ver) = match frag.rfind('@') {
        Some(j) => (frag[..j].to_string(), frag[j + 1..].to_string()),
        // cargo's package id spec leaves the name out when it is the URL's last path segment, for
        // any source: `path+file:///w/app#0.1.0`, and a git dependency's
        // `git+https://github.com/o/tree-sitter-yaml?rev=baff0b51#0.6.1`
        None => {
            let path = url.split('?').next().unwrap_or(url).trim_end_matches('/');
            let last = path.rsplit('/').next().unwrap_or(path);
            (last.to_string(), frag.to_string())
        }
    };
    (dir, name, ver)
}

/// The package's unit graph from Relax's own resolution (resolve.rs): the manifests and
/// Cargo.lock, no cargo. Live graph comparisons always resolve against the current VFS. `check`:
/// `makepad check`'s graph, whose target flags are cargo check's (resolve.rs parse_check_flags),
/// `--tests` the lib's and bins' unit tests and the integration tests, `--lib` the plain lib.
/// `unify`: the provided crates' closures as the loader's build resolved them (resolve.rs Unify),
/// whose features the graph's copies get; empty for a graph that binds none.
pub fn unit_graph(sess: &std::sync::Arc<crate::Session>, workspace: &str, package: &str, cargo_flags: &[String], check: bool, unify: &[Unify]) -> Result<Units, String> {
    crate::resolve::unit_graph_for(sess, workspace, package, cargo_flags, check, unify)
}

/// Boot may reuse a stat-validated disk graph. A running domain reads the live VFS,
/// including any files held at their pre-landing contents.
pub fn unit_graph_cached(sess: &std::sync::Arc<crate::Session>, workspace: &str, package: &str, cargo_flags: &[String], check: bool,
                         unify: &[Unify], cache: Option<crate::unit_cache::UnitGraphCache>, test_profile: Option<&str>) -> Result<Units, String> {
    match cache {
        Some(cache) => cache.unit_graph(sess, workspace, package, cargo_flags, check, unify, test_profile.unwrap_or(if check { "dev" } else { "release" })),
        None => unit_graph(sess, workspace, package, cargo_flags, check, unify),
    }
}

pub fn load(g: &Units, check_all_bins: bool, allow_c: bool) -> Result<Graph, String> {
    load_with_profile(g, check_all_bins, allow_c, test_profile())
}

/// A resident host can resolve tests and ordinary app launches concurrently. Each graph's
/// binary launchers use the same profile as the crates being loaded.
pub fn load_with_profile(g: &Units, check_all_bins: bool, allow_c: bool, test_profile: Option<&str>) -> Result<Graph, String> {
    let units = &g.units;
    let roots = &g.roots;
    let mut crates: Vec<CrateUnit> = Vec::new();
    // Host and target copies share a crate; test and build modes do not.
    let mut crate_paths: Vec<(String, bool)> = Vec::new();
    let mut pkg = Vec::new();
    let n_units = units.len();
    let mut map: Vec<usize> = vec![usize::MAX; n_units]; // unit index -> crate index or usize::MAX
    let mut root = usize::MAX;
    // (crate index, bin name, package dir) of the bins cargo would build
    let mut root_bins: Vec<(usize, String, String)> = Vec::new();
    // crates built with `--test` (cargo's unit mode "test"): cfg(test) is set for them
    let mut test_crates: Vec<usize> = Vec::new();
    // unit index of a run-custom-build unit -> its script (src_path, edition, features, build unit)
    let mut run_build: Vec<Option<(String, u16, Vec<String>, usize)>> = vec![None; n_units];
    let mut raw: Vec<RawUnit> = vec![RawUnit { name: String::new(), src_path: String::new(), edition: 2015, features: Vec::new(), proc_macro: false, deps: Vec::new(), run_script: false, pkg: Default::default(), path_source: false, registry: false, git: false, host_checks: None }; n_units];
    // a crate used on both sides (normal dependency and build-dependency / proc-macro side) is one
    // crate here: keep the target side for the app and the host side for the macro world.
    // Cargo reference features.md#feature-resolver-version-2 keeps their features separate;
    // rustc compiler/rustc_metadata/src/creader.rs::CStore::load_proc_macro loads the host artifact.
    let mut order: Vec<usize> = (0..n_units).filter(|&ui| !units[ui].host).collect();
    order.extend((0..n_units).filter(|&ui| units[ui].host));
    for &ui in &order {
        let u = &units[ui];
        // a unit without a target (cargo lists none such for builds)
        if u.kind.is_empty() && u.name.is_empty() && u.src_path.is_empty() {
            continue;
        }
        let mut lib = false;
        let mut pm = false;
        let mut bin = false;
        let mut build = false;
        for s in &u.kind {
            match s.as_str() {
                // Rust dylibs still expose a Rust crate: compile their source into the JIT
                // graph, without emitting or loading the native dylib artifact.
                "lib" | "rlib" | "dylib" => lib = true,
                "proc-macro" => pm = true,
                // an integration test target: a root like a bin (its harness runs its tests); an
                // example (`--example`) is one too
                "bin" | "test" | "example" => bin = true,
                "custom-build" => build = true,
                _ => {}
            }
        }
        let src_path = u.src_path.clone();
        let edition = u.edition.parse::<u16>().unwrap_or(2015);
        let features = u.features.clone();
        let mode = u.mode.as_str();
        let udeps = u.deps.clone();
        let tname = u.name.replace('-', "_");
        let (pkg_dir, pname, ver) = {
            let (mut d, n, v) = parse_pkg_id(&u.pkg_id);
            if d.is_empty() {
                // a registry / git package id names no path: the package is the directory of the
                // Cargo.toml above its target's source (cargo's CARGO_MANIFEST_DIR)
                d = manifest_dir_of(&src_path);
            }
            (d, n, v)
        };
        raw[ui] = RawUnit { name: tname.clone(), src_path: src_path.clone(), edition, features: features.clone(), proc_macro: pm, deps: udeps.clone(), run_script: build && mode == "run-custom-build", pkg: (pkg_dir.clone(), pname.clone(), ver.clone()),
            path_source: !u.sysroot && u.pkg_id.starts_with("path+"), registry: !u.pkg_id.starts_with("path+"), git: u.pkg_id.starts_with("git+"), host_checks: u.checks };
        // the run unit depends on the script's compile unit, whose deps are the build-dependencies
        let build_unit = udeps.first().map(|d| d.0).unwrap_or(usize::MAX);
        run_build[ui] = if build && mode == "run-custom-build" { Some((src_path.clone(), edition, features.clone(), build_unit)) } else { None };
        let is_root_bin = bin && roots.contains(&ui);
        if !(lib || pm || is_root_bin) {
            continue;
        }
        let norm = (crate::vfs::normalize_path(&src_path), mode == "test");
        if let Some(i) = crate_paths.iter().position(|p| *p == norm) {
            map[ui] = i;
            if u.host {
                crates[i].host = Some(HostUnit { features, deps: udeps, build_outputs: None });
            }
            if is_root_bin || (root == usize::MAX && roots.contains(&ui)) { root = i; }
            continue;
        }
        if is_root_bin {
            // rustc_session output.rs validate_crate_name: non-empty, alphanumeric or `_` only
            // (one error per offending character; the first fatal stops before any input is read)
            if tname.is_empty() {
                return Err("crate name must not be empty".to_string());
            }
            if let Some(c) = tname.chars().find(|c| !(c.is_alphanumeric() || *c == '_')) {
                return Err(format!("invalid character '{c}' in crate name: `{tname}`"));
            }
            root_bins.push((crates.len(), u.name.clone(), pkg_dir.clone()));
        }
        if is_root_bin || (root == usize::MAX && roots.contains(&ui)) {
            root = crates.len();
        }
        map[ui] = crates.len();
        if mode == "test" {
            test_crates.push(crates.len());
        }
        let tname = if u.sysroot { tname } else { crate::crates::own_crate_name(tname) };
        crates.push(CrateUnit { name: tname, src_path, edition, features, deps: udeps, host: None, proc_macro: pm, bin, harness: u.harness, build_script: false, version: ver.clone(), registry: !u.pkg_id.starts_with("path+"), host_only: u.host });
        crate_paths.push(norm);
        pkg.push((pkg_dir, pname, ver));
    }
    if root == usize::MAX {
        return Err("unit graph: the package has no bin or lib root".to_string());
    }
    // several bins (no --bin): the package's `default-run`, else cargo run's error
    let mut bins = Vec::new();
    if root_bins.len() > 1 {
        let manifest = crate::vfs::read_to_string(format!("{}/Cargo.toml", root_bins[0].2)).unwrap_or_default();
        let default_run = manifest.lines().find_map(|l| {
            let l = l.trim();
            let v = l.strip_prefix("default-run")?.trim_start().strip_prefix('=')?.trim();
            Some(v.trim_matches('"').to_string())
        });
        match default_run.and_then(|d| root_bins.iter().find(|b| b.1 == d)) {
            // a test graph's integration tests: every one of them is run
            _ if root_bins.iter().all(|b| test_crates.contains(&b.0)) => {
                root = root_bins[0].0;
                bins = root_bins.iter().map(|b| b.0).collect();
            }
            Some(b) => root = b.0,
            // a check runs nothing: it checks every bin, as `cargo check` does
            None if check_all_bins => {
                root = root_bins[0].0;
                bins = root_bins.iter().map(|b| b.0).collect();
            }
            None => {
                let names: Vec<&str> = root_bins.iter().map(|b| b.1.as_str()).collect();
                return Err(format!("could not determine which binary to run: use --bin (available: {}) or set `default-run` in the manifest", names.join(", ")));
            }
        }
    }
    // dependency edges: crates keep crate deps; a run-custom-build dep becomes the crate's script
    let mut build_scripts: Vec<BuildScript> = Vec::new();
    // run-custom-build unit -> its script (lib and bins of a package depend on one run)
    let mut script_of_run: std::collections::HashMap<usize, usize> = Default::default();
    // (crate, run unit) of each host side's run of its package's script
    let mut host_runs: Vec<(usize, usize)> = Vec::new();
    for (ci, c) in crates.iter_mut().enumerate() {
        let mut nd = Vec::new();
        for (i, n) in &c.deps {
            if *i < map.len() && map[*i] != usize::MAX {
                nd.push((map[*i], n.clone()));
            } else if let Some(Some((p, ed, f, bu))) = run_build.get(*i) {
                c.build_script = true;
                if let Some(&s) = script_of_run.get(i) {
                    build_scripts[s].also.push(ci);
                    continue;
                }
                let build_deps = raw.get(*bu).map(|r| r.deps.clone()).unwrap_or_default();
                script_of_run.insert(*i, build_scripts.len());
                build_scripts.push(BuildScript { krate: ci, also: Vec::new(), src_path: p.clone(), edition: *ed, features: f.clone(), build_deps, links_deps: Vec::new(), kept: kept_script(&pkg[ci].0), wants_units: wants_units(&pkg[ci].0), profile: crate::resolve::ScriptProfile::RUN, host: false });
            }
        }
        c.deps = nd;
        if let Some(h) = &mut c.host {
            host_runs.extend(h.deps.iter().filter(|(i, _)| run_build.get(*i).is_some_and(|r| r.is_some())).map(|(i, _)| (ci, *i)));
            h.deps = h.deps.iter().filter_map(|(i, n)| {
                map.get(*i).filter(|&&ci| ci != usize::MAX).map(|&ci| (ci, n.clone()))
            }).collect();
        }
    }
    // a host side's run that is not the program side's (its own feature set, its own OUT_DIR, as
    // cargo runs it): a script of its own, whose output goes to the macro world's copy; the same
    // run as the program side's (one feature set) is that script's already
    for (ci, run) in host_runs {
        if script_of_run.contains_key(&run) {
            continue;
        }
        let Some(Some((p, ed, f, bu))) = run_build.get(run) else { continue };
        let build_deps = raw.get(*bu).map(|r| r.deps.clone()).unwrap_or_default();
        script_of_run.insert(run, build_scripts.len());
        build_scripts.push(BuildScript { krate: ci, also: Vec::new(), src_path: p.clone(), edition: *ed, features: f.clone(), build_deps, links_deps: Vec::new(), kept: kept_script(&pkg[ci].0), wants_units: wants_units(&pkg[ci].0), profile: crate::resolve::ScriptProfile::RUN, host: true });
    }
    // a script run's dependencies on other runs: those of its package's dependencies with `links`
    for (&run, &s) in &script_of_run {
        build_scripts[s].links_deps = raw[run].deps.iter().filter_map(|(d, _)| script_of_run.get(d).copied()).filter(|&t| t != s).collect();
    }

    let n = crates.len();
    let mut env = Vec::new();
    for (dir, name, ver) in &pkg {
        env.push(pkg_env(dir, name, ver));
    }
    for (ci, c) in crates.iter().enumerate() {
        env[ci].push(("CARGO_CRATE_NAME".to_string(), c.name.clone()));
    }
    // cargo's integration-test environment: CARGO_TARGET_TMPDIR and CARGO_BIN_EXE_<bin>
    let integration_tests: Vec<usize> = test_crates.iter().copied().filter(|&ci| crates[ci].bin && units.iter().any(|u| crate::vfs::normalize_path(&u.src_path) == crate_paths[ci].0 && u.kind.iter().any(|k| k == "test"))).collect();
    if !integration_tests.is_empty() {
        let target_dir = crate::dirs::relax_dir();
        let tmpdir = target_dir.join("tmp");
        let _ = std::fs::create_dir_all(&tmpdir);
        let tmpdir_str = tmpdir.display().to_string();
        for &ci in &integration_tests {
            env[ci].push(("CARGO_TARGET_TMPDIR".to_string(), tmpdir_str.clone()));
        }
        if !g.bins.is_empty() {
            if let Ok(exe) = self_exe() {
                let (pkg_dir, pkg_name, _) = &pkg[integration_tests[0]];
                // absolute: the wrapper runs wherever a test starts it from (its own folder, a copy)
                let absolute = |p: &std::path::Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()).display().to_string();
                let td_str = absolute(&target_dir);
                let pkg_dir = &absolute(std::path::Path::new(pkg_dir));
                let exe_str = exe.display().to_string();
                let sh_quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
                // cargo builds a package's bins with the features its tests are built with (one
                // feature set per package): the run of the bin selects exactly those
                let features = crates[integration_tests[0]].features.join(",");
                // a file the bin's starts read, replaced whole (another run's test may be reading it)
                let put = |path: &std::path::Path, text: &str| {
                    if std::fs::read(path).ok().as_deref() == Some(text.as_bytes()) {
                        return;
                    }
                    let tmp = path.with_file_name(format!(".{}.tmp{}", path.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
                    if std::fs::write(&tmp, text).is_ok() {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
                        }
                        let _ = std::fs::rename(&tmp, path);
                    }
                };
                // a package in a mount (a git run's, devhub's overlay, a shared workspace's): its
                // run is started with the mount its --workspace-dir is in, as a build script in a
                // virtual folder is (`run_one`): the table, the edits folder over it and the share's
                // name. A test's shell in a real folder gets no mount (progenv.rs `child_env`), and
                // the binary it started could not read its own package. The wrappers of a mount are
                // in a folder of its own: two checkouts of a shared workspace share a run dir, and
                // one's test never starts the other's binary. (Windows: a .cmd sets no value of
                // several lines; its binaries start from Relax std's spawn, in the test's folder.)
                let mut mount = String::new();
                let bin_dir = if crate::vfs::is_virtual(pkg_dir) {
                    for (name, value) in [("RELAX_VFS", Some(crate::vfs::mounts_text().into())), ("RELAX_EDITS", std::env::var_os("RELAX_EDITS")), ("RELAX_SHARE", std::env::var_os("RELAX_SHARE"))] {
                        match value.filter(|v| !v.is_empty()) {
                            Some(v) => mount.push_str(&format!("{name}={}\nexport {name}\n", sh_quote(&v.to_string_lossy()))),
                            None => mount.push_str(&format!("unset {name}\n")),
                        }
                    }
                    target_dir.join("relax-bin").join(format!("m-{:016x}", fnv(mount.as_bytes(), 0xcbf29ce484222325)))
                } else {
                    target_dir.join("relax-bin")
                };
                let _ = std::fs::create_dir_all(&bin_dir);
                for bin_name in &g.bins {
                    // the bin's run: the loader's command line before the bin's own arguments. A
                    // run no one attends, as the test's own: a panic unwinds and a compile error
                    // ends it at once, as a rustc build's binary ends, however the test run is
                    // watched (a devhub-observed run parked a panic 600 s)
                    let mut words: Vec<String> = [exe_str.as_str(), "run", "--quiet", "--silent", "--no-live", "--unattended", "--run-dir", td_str.as_str(), "--workspace-dir", pkg_dir.as_str()].iter().map(|w| w.to_string()).collect();
                    // the test's profile, as cargo builds the binary with the test: its debug
                    // assertions and overflow checks (before, the binary built as a run, without
                    // them, relax issue 207)
                    if let Some(p) = test_profile {
                        words.extend(["--profile".to_string(), p.to_string()]);
                    }
                    words.extend([pkg_name.clone(), "--no-default-features".to_string()]);
                    // the test run's native permission is the binary's, as cargo builds the binary
                    // with the test: a word of its command line, so a test that clears its child's
                    // environment still starts the binary (relax issue 157)
                    if allow_c {
                        words.push("--allow-c".to_string());
                    }
                    if !features.is_empty() {
                        words.extend(["--features".to_string(), features.clone()]);
                    }
                    words.extend(["--bin".to_string(), bin_name.clone(), "--".to_string()]);
                    let wrapper = bin_dir.join(if cfg!(windows) { format!("{bin_name}.cmd") } else { bin_name.clone() });
                    if cfg!(windows) {
                        let line: Vec<String> = words.iter().map(|w| format!("\"{w}\"")).collect();
                        put(&wrapper, &format!("@echo off\r\nset RELAX_SELF_EXEC=\r\nset RELAX_SELF_EXEC_SILENT_ADDED=\r\nset \"RELAX_ARG0=%~f0\"\r\n{} %*\r\n", line.join(" ")));
                        // the words alone, for the `.exe` a test finds above its `deps/` folder,
                        // where cargo has the binary (relax-compiler selfexe.rs add_bins)
                        put(&wrapper.with_extension("words"), &words.join("\u{1f}"));
                    } else {
                        let line: Vec<String> = words.iter().map(|w| sh_quote(w)).collect();
                        put(&wrapper, &format!("#!/bin/sh\nunset RELAX_SELF_EXEC RELAX_SELF_EXEC_SILENT_ADDED\n{mount}RELAX_ARG0=$0\nexport RELAX_ARG0\nexec {} \"$@\"\n", line.join(" ")));
                    }
                    let wrapper_str = wrapper.display().to_string();
                    for &ci in &integration_tests {
                        env[ci].push((format!("CARGO_BIN_EXE_{bin_name}"), wrapper_str.clone()));
                    }
                }
            }
        }
    }
    crate::crates::disambiguate_multi_version_crates(&mut crates);
    let mut cfgs = vec![Vec::new(); n];
    for &ci in &test_crates {
        cfgs[ci].push("test".to_string());
    }
    // a build script's run: the checks its parent's profile gives these host units (script_units)
    for (ui, u) in units.iter().enumerate() {
        if let (Some(c), Some(cs)) = (u.checks, map.get(ui).and_then(|&k| cfgs.get_mut(k))) {
            for x in c.cfgs() {
                if !cs.iter().any(|y| y == x) {
                    cs.push(x.to_string());
                }
            }
        }
    }
    // a single integration test is the graph's only test root: it is listed like several
    if bins.is_empty() && test_crates.contains(&root) && crates[root].bin {
        bins.push(root);
    }
    let build_units = build_scripts.iter().any(|bs| bs.wants_units).then(|| g.to_json());
    Ok(Graph { crates, root, build_scripts, build_units, script_inputs: Default::default(), pkg, cfgs, env, link_libs: Vec::new(), link_search: Vec::new(), workspace_root: g.workspace_root.clone(), native: None, raw, bins })
}

/// cargo's per-package environment (CARGO_MANIFEST_DIR, CARGO_MANIFEST_PATH, CARGO_PKG_*): its
/// crates' at compile time, its build script's and its targets' at run time.
fn pkg_env(dir: &str, name: &str, ver: &str) -> Vec<(String, String)> {
    // CARGO: the cargo of the build by an absolute path, as cargo gives it to rustc (env!, proc
    // macros that run `$CARGO metadata`) and to the program it runs (relax-compiler run.rs
    // program_env); a build script's is the loader (run_one). None without a cargo, never a bare
    // `cargo` looked up on PATH at each spawn
    let mut e: Vec<(String, String)> = crate::dirs::cargo_exe().map(|c| ("CARGO".to_string(), c)).into_iter().collect();
    e.extend([
        ("CARGO_MANIFEST_DIR".to_string(), dir.to_string()),
        ("CARGO_MANIFEST_PATH".to_string(), crate::crates::join_path(dir, "Cargo.toml")),
        ("CARGO_PKG_NAME".to_string(), name.to_string()),
        ("CARGO_PKG_VERSION".to_string(), ver.to_string()),
    ]);
    let (core, pre) = version_parts(ver);
    let parts: Vec<&str> = core.split('.').collect();
    for (k, key) in ["CARGO_PKG_VERSION_MAJOR", "CARGO_PKG_VERSION_MINOR", "CARGO_PKG_VERSION_PATCH"].iter().enumerate() {
        e.push((key.to_string(), parts.get(k).unwrap_or(&"0").to_string()));
    }
    e.push(("CARGO_PKG_VERSION_PRE".to_string(), pre.to_string()));
    e.extend(crate::resolve::package_meta_env(dir));
    e
}

/// A version's numeric core and its pre-release part (`1.2.3-rc.1+build` -> `1.2.3`, `rc.1`; the
/// pre-release empty when none): cargo's CARGO_PKG_VERSION_{MAJOR,MINOR,PATCH,PRE} come from these.
fn version_parts(ver: &str) -> (&str, &str) {
    let core = ver.split('+').next().unwrap_or(ver);
    core.split_once('-').unwrap_or((core, ""))
}

fn fnv(data: &[u8], mut h: u64) -> u64 {
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// The triple the checked crate graph is read for (RELAX_CHECK_TARGET, else the machine).
fn target_triple(sess: &std::sync::Arc<crate::Session>) -> &'static str {
    crate::cfg::CfgSet::host(sess, &[]).triple()
}

/// The machine Relax runs on: build scripts are host artifacts (cargo's HOST) and run here.
fn host_triple(sess: &std::sync::Arc<crate::Session>) -> &'static str {
    crate::cfg::CfgSet::machine(sess, &[]).triple()
}

/// Compiles (once per source) and runs every build script; records cfgs, link libraries,
/// OUT_DIR and rustc-env per crate. Scripts run in parallel. `target_dir` is the run's relax dir,
/// `<target>/relax` (OUT_DIR = <target>/relax/build/<crate>-<hash>-<key hash>/out: as deep as cargo's
/// <target>/release/build/<crate>-<hash>/out, since scripts look 5 ancestors up for the
/// workspace root).
/// What Relax does with a package's build script. A package keeps its script by its manifest
/// (`[package.metadata.relax] build-script = "keep"`), and a host can answer a script natively
/// (`register_script_answer`). Probe scripts of third-party crates Relax answers itself. Every
/// other script is to be removed from the source; until it is, it still runs and `run` / `check`
/// list it (`to_remove`).
pub enum ScriptRole {
    /// kept: runs (as a Relax program), its output cached by the rerun rules as cargo does
    Artefact,
    /// a host's answer (`ScriptAnswer`): the script's `cargo:` lines and OUT_DIR files without
    /// running it
    Native(&'static ScriptAnswer),
    /// the script's `cargo:` lines as Relax knows them, without running it
    Answered(Vec<String>),
    /// a Relax crate's own source stamp (libs/relax/self_stamp.rs): answered by `self_stamp_env`
    SelfStamp,
    /// The compiler's source stamp, codegen parts, std digest and JIT provenance.
    RelaxCompiler,
    /// The pinned upstream Rust field-list generator.
    SolidcoreFixes,
    /// to be removed from the source
    ToRemove,
}

pub fn script_role(pkg: &str, bs: &BuildScript) -> ScriptRole {
    let has = |f: &str| bs.features.iter().any(|x| x == f);
    if let Some(a) = script_answer(pkg, bs) {
        return ScriptRole::Native(a);
    }
    match pkg {
        // Relax's crates compiled from source by a program (makepad-script-compute's non-provided
        // code reaches relax-backend): their script only writes the source stamp
        "relax-base" | "relax-lex" | "relax-session" | "relax-types" | "relax-backend" | "relax-codegen" | "relax-front" => ScriptRole::SelfStamp,
        "relax-compiler" => ScriptRole::RelaxCompiler,
        "makepad-csg-brep" | "makepad-csg-brep-kernel-core" => {
            if crate::vfs::read(&bs.src_path).is_ok_and(|bytes| is_solidcore_fixes_script(&bytes)) {
                ScriptRole::SolidcoreFixes
            } else {
                ScriptRole::ToRemove
            }
        }
        _ if bs.kept => ScriptRole::Artefact,
        // pkg-config probes: the libraries of the enabled features (none with dlopen)
        "wayland-sys" => {
            if has("dlopen") {
                return ScriptRole::Answered(Vec::new());
            }
            let libs = [("client", "wayland-client"), ("cursor", "wayland-cursor"), ("egl", "wayland-egl"), ("server", "wayland-server")];
            let mut lines: Vec<String> = libs.iter().filter(|(f, _)| has(f)).map(|(_, l)| format!("cargo:rustc-link-lib={}", l)).collect();
            // the .pc files add libm (`Libs: -lwayland-client -lm`)
            if !lines.is_empty() {
                lines.push("cargo:rustc-link-lib=m".to_string());
            }
            ScriptRole::Answered(lines)
        }
        _ => ScriptRole::ToRemove,
    }
}

/// The value of `key` in the `[package.metadata.relax]` section of the manifest of the package
/// in `dir`, as written (`"keep"`, `true`).
fn relax_meta(dir: &str, key: &str) -> Option<String> {
    if dir.is_empty() {
        return None;
    }
    let text = crate::vfs::read_to_string(std::path::Path::new(dir).join("Cargo.toml")).ok()?;
    let mut inside = false;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            inside = line == "[package.metadata.relax]";
        } else if let Some((k, v)) = line.split_once('=').filter(|_| inside) {
            if k.trim() == key {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

/// `[package.metadata.relax] build-script = "keep"` in the manifest of the package in `dir`. The
/// role says only that the script runs (it is never listed for removal); it grants no rights. A
/// registry package can declare it in its own manifest: what its script may do is the process's
/// policy for third-party compile-time code (sandbox.rs `Policy`), whatever the role says.
fn kept_script(dir: &str) -> bool {
    relax_meta(dir, "build-script").as_deref() == Some("\"keep\"")
}

fn wants_units(dir: &str) -> bool {
    relax_meta(dir, "unit-graph").as_deref() == Some("true")
}

fn set_unit_graph(cmd: &mut std::process::Command, wants_units: bool, package: &str, path: Option<&str>) -> Result<(), String> {
    if wants_units {
        cmd.env("RELAX_UNIT_GRAPH", path.ok_or_else(|| format!("{package}'s build script requested the unit graph, but none was supplied"))?);
    } else {
        cmd.env_remove("RELAX_UNIT_GRAPH");
    }
    Ok(())
}

/// `[package.metadata.relax] window-host = true`: the package hosts a program's windows (an
/// app's start opens its window early, the main thread serves it, and a run that provides the
/// crate is always hosted).
pub fn window_host(dir: &str) -> bool {
    relax_meta(dir, "window-host").as_deref() == Some("true")
}

/// `[package.metadata.relax] presents = true`: a program that links the package presents frames
/// and ends each with `relax_frame_done` (live edits wait for a present; the first frame is
/// watched).
pub fn presents(dir: &str) -> bool {
    relax_meta(dir, "presents").as_deref() == Some("true")
}

/// `[package.metadata.relax] export-opt-level = <n>`: the opt-level the package's own code ships
/// at in a web export (wasm_export.rs o3_crate: 3 takes the O3 pipeline), as rustc's web build
/// compiles that crate.
pub fn export_opt_level(dir: &str) -> Option<u8> {
    relax_meta(dir, "export-opt-level")?.parse().ok()
}

/// `[package.metadata.relax] app-scope = false`: crate is synced/library-like and excluded
/// from downstream apps' default Gandalf / `makepad check` app scope (checking the package
/// itself still checks it in full via `run.rs` own-dir inclusion).
pub fn app_scope_excluded(dir: &str) -> bool {
    relax_meta(dir, "app-scope").as_deref() == Some("false")
}

/// A host's own answer to a package's build script: what the script prints (`cargo:` lines) and
/// writes to its OUT_DIR without running it. Its cfg lines and
/// OUT_DIR files key the crate as a run script's output does (crate_image Record: cfg, files).
/// It answers only the package whose script reads as the host's: another version of the package (a
/// registry copy, an older checkout) or an edited script runs its own.
pub struct ScriptAnswer {
    pub package: &'static str,
    /// The script first, then any included files, relative to the script's folder.
    /// Match the exact text of shared code. For independently implemented
    /// answers pin each reviewed source as `sha256:<lowercase hex>` so a
    /// host rebuild alone cannot bless a changed script.
    pub sources: &'static [(&'static str, &'static str)],
    pub answer: fn(&ScriptEnv) -> Result<Vec<String>, String>,
}

/// What the script would be given: the environment a run of it would see (`answer_env`), the
/// target triple and its OUT_DIR (made, empty or as the last answer left it).
pub struct ScriptEnv<'a> {
    pub env: &'a [(String, String)],
    pub target: &'a str,
    pub out_dir: &'a std::path::Path,
    /// Checkouts mounted at one path share `out_dir`. An answer whose files follow from sources
    /// writes them in this one instead, named by the hash it gives: the script's OUT_DIR from then
    /// on (`out_dir` itself where no other checkout meets it).
    pub source_out_dir: &'a dyn Fn(u64) -> std::path::PathBuf,
}

static SCRIPT_ANSWERS: Mutex<Vec<&'static ScriptAnswer>> = Mutex::new(Vec::new());

/// A host's answer (Host.script_answers), registered before any graph is made; one per package.
pub fn register_script_answer(a: &'static ScriptAnswer) {
    let mut v = SCRIPT_ANSWERS.lock().unwrap();
    if v.iter().any(|x| std::ptr::eq(*x, a)) { return; }
    assert!(!v.iter().any(|x| x.package == a.package), "two answers to {}'s build script", a.package);
    v.push(a);
}

/// The host's answer to `pkg`'s script `bs`, when the script's files read as the answer's sources.
fn script_answer(pkg: &str, bs: &BuildScript) -> Option<&'static ScriptAnswer> {
    relax_base::host::init();
    let a = SCRIPT_ANSWERS.lock().unwrap().iter().copied().find(|a| a.package == pkg)?;
    let script = std::path::Path::new(&bs.src_path);
    let folder = script.parent()?;
    if folder.join(a.sources.first()?.0) != script { return None; }
    for (path, expected) in a.sources {
        let bytes = crate::vfs::read(folder.join(path)).ok()?;
        let matches = match expected.strip_prefix("sha256:") {
            Some(digest) => crate::sha256::sha256_hex(&bytes) == digest,
            None => bytes == expected.as_bytes(),
        };
        if !matches { return None; }
    }
    Some(a)
}

/// The environment a run of the build script of package `pname` (folder `dir`, version `ver`)
/// would see (run_one): cargo's variables for the package, its features and the target first,
/// then cargo's `[env]` configuration, then this process's environment.
fn answer_env(sess: &std::sync::Arc<crate::Session>, bs: &BuildScript, dir: &str, pname: &str, ver: &str,
    links: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut env = crate::cfg::CfgSet::host(sess, &[]).build_script_env();
    env.extend(pkg_env(dir, pname, ver));
    env.push(("TARGET".to_string(), target_triple(sess).to_string()));
    env.push(("HOST".to_string(), host_triple(sess).to_string()));
    env.push(("RELAX_BUILD_SCRIPT".into(), "1".into()));
    env.extend(bs.features.iter().map(|f| (format!("CARGO_FEATURE_{}", f.to_uppercase().replace('-', "_")), "1".to_string())));
    env.extend(links);
    let process = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
    for (k, v) in crate::crates::config_env().into_iter().chain(process) {
        // Only this graph can enable a feature or supply dependency metadata.
        if k.starts_with("CARGO_FEATURE_") || k.starts_with("DEP_") { continue; }
        if !env.iter().any(|(n, _)| *n == k) {
            env.push((k, v));
        }
    }
    env
}

/// Packages whose build script ran although it is to be removed: (package, script path).
pub static TO_REMOVE: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// `check_only` (`relax check`): a script that compiles C is not run without `--allow-c` (rustc's
/// check never links native code): its crate gets an empty answer (OUT_DIR, no cfgs), said once,
/// and so does a script that can run C (its build-dependencies reach a native package) and one
/// that reads such a script's `DEP_` metadata. Any other script that fails fails the check, as
/// under `cargo check`.
pub type ScriptsDone<'a> = dyn Fn(&Graph, &[usize], &[Vec<String>], &[Vec<(String, String)>]) -> Option<Box<dyn std::any::Any>> + Sync + 'a;

/// `scripts_done`: called once the scripts Relax runs have finished while cargo is still building
/// the native packages (a cold `--allow-c` start: the C compile takes tens of seconds), with the
/// crates' cfgs and env so far (the native packages' outputs missing). The boot starts the
/// proc-macro world from it, beside the C compile. What it returns is kept until cargo is done.
///
/// `native_receipt`: the native build of the run that started this one (`Inherit`).
///
/// `tool`: what runs a script here, apart from where that program lies: the identity of the Relax
/// that compiles and runs it (its codegen identity, which holds its answers to the script's RUSTC
/// questions) and of the std the script compiles against. A script's output is kept under it
/// (`script_env_key`), never under the program's path.
///
/// Its result: the receipt of the native build this run made, for the runs that take it: the
/// package binaries its integration tests start (CARGO_BIN_EXE_<name>, `BIN_NATIVE_RECEIPT`) and a
/// run of this program again (run.rs, `RELAX_RUN_NATIVE`).
pub fn run_build_scripts(sess: &std::sync::Arc<crate::Session>, g: &mut Graph, target_dir: &str, tool: u128, native: Option<crate::native::Mode<'_>>, check_only: bool,
    native_receipt: Option<Inherit<'_>>, scripts_done: Option<&ScriptsDone<'_>>) -> Result<Option<String>, String> {
    start_build_scripts_streaming(sess, g, target_dir, tool, native, check_only, native_receipt, scripts_done, None)
        .map(|(receipt, _)| receipt)
}

pub type MacroClosureDone = Box<dyn FnOnce(&Graph) -> Result<(), String> + Send>;

/// Runs synchronously unless the caller proved a cold boot and the cache probe
/// finds an outstanding script. The native receipt has the same meaning in both paths.
pub fn start_build_scripts_streaming(sess: &Arc<crate::Session>, g: &mut Graph, target_dir: &str, tool: u128,
    native: Option<crate::native::Mode<'_>>, check_only: bool, native_receipt: Option<Inherit<'_>>,
    scripts_done: Option<&ScriptsDone<'_>>, stream_world: Option<MacroClosureDone>) -> Result<(Option<String>, Option<ScriptStream>), String> {
    // the packages whose scripts compile or link C (native.rs): built by cargo with `--allow-c`,
    // an error naming the flag without it; Relax runs the other scripts. A check without the flag
    // reads the cfgs, env and OUT_DIR a native build already in the cache produced, so it needs
    // no cargo and no link of its own.
    let builds = native.is_some_and(|m| m.builds());
    let native_scripts: Vec<(usize, crate::native::NativeReason)> = g.build_scripts.iter().enumerate().filter_map(|(i, bs)| {
        let (_, pname, _) = &g.pkg[bs.krate];
        // A kept GPU-kernel script (`Artefact`) that links native code (makepad-ai-cuda's nvcc
        // archives, `links =`) is cargo's too with `--allow-c`: its archives join the run's
        // native library. Without the flag it runs under Relax as before.
        let kept_native = builds && matches!(script_role(pname, bs), ScriptRole::Artefact);
        // (a host side's run of a native package: cargo's build runs and reports it with the
        // program side's, `apply_native_scripts`)
        if bs.host || noop::script(bs, &g.raw) || !(kept_native || matches!(script_role(pname, bs), ScriptRole::ToRemove)) {
            return None;
        }
        crate::native::native_reason(g, bs).map(|reason| (i, reason))
    }).collect();
    let seeds: Vec<usize> = native_scripts.iter().map(|(i, _)| *i).collect();
    // the native build's outputs: cached under this run's key, or the receipt of the run that
    // started this one, matched by the scripts' paths (a build script's own child run builds
    // nothing; a binary its test started builds only what its test's build lacks). A binary takes
    // one only in a run with `--allow-c`: a receipt grants no native library (relax issue 168).
    let inherited = match native_receipt {
        Some(Inherit::Script(r)) => Some((r, false)),
        Some(Inherit::Binary(r)) if !seeds.is_empty() && builds => Some((r, true)),
        _ => None,
    }.and_then(|(r, binary)| {
        let mut taken = crate::native::read_receipt(r).and_then(|rc| Some((rc.inherited_scripts(g, &seeds, binary)?, rc.lib)));
        if binary && taken.is_none() {
            eprintln!("relax run: the native build {r} does not cover this build's native packages; this run builds its own");
        }
        // a build script's run loads its parent's library only with the parent's `--allow-c`,
        // which the parent passes it (run_one): the receipt names it and grants nothing; its
        // outputs (cfgs, OUT_DIR) still compile the script
        if let Some((_, lib)) = taken.as_mut().filter(|_| !binary && !sess.options.allow_c) {
            if lib.take().is_some() {
                eprintln!("relax run: the native library RELAX_NATIVE_RECEIPT names is not loaded: this run has no --allow-c");
            }
        }
        taken
    });
    let native = match native_receipt {
        Some(Inherit::Binary(_)) if inherited.is_some() => None,
        _ => native,
    };
    let pre = match native {
        Some(m) if !m.builds() && !seeds.is_empty() => crate::native::cached_outputs(g, &seeds, m.request()),
        Some(_) => None,
        None => inherited,
    };
    // what this run compiles the native packages with: a check's cached build links nothing and
    // loads no library; a child run calls into its parent's
    let cached = match (native, &pre) {
        (Some(m), Some((scripts, _))) if !m.builds() => Some((scripts.clone(), None)),
        (None, Some(p)) => Some(p.clone()),
        _ => None,
    };
    let mut native_seeds: Vec<usize> = Vec::new();
    // the scripts not run for want of `--allow-c`, with what their crates' dependents' scripts are
    // told (C_NOT_RUN, C_CALL_NOT_RUN)
    let mut check_skipped: Vec<(usize, &'static str)> = Vec::new();
    for (i, reason) in native_scripts {
        let bs = &g.build_scripts[i];
        let (_, pname, _) = &g.pkg[bs.krate];
        let why = reason.describe(pname);
        if builds || cached.is_some() {
            if builds && sess.runtime.profile {
                eprintln!("relax build-script: {} is native ({})", pname, why);
            }
            native_seeds.push(i);
            continue;
        }
        // a script that runs a C compiler cannot work without one; `links =` / DEP_ metadata
        // alone run under Relax as before
        if reason.compiles_c() && check_only {
            eprintln!("relax check: `{}`'s build script compiles C ({}): not run without `--allow-c` (its cfgs and OUT_DIR are missing; a `--allow-c` run fills the cache this check reads)", pname, why);
            check_skipped.push((bs.krate, C_NOT_RUN));
            continue;
        }
        if reason.compiles_c() {
            return Err(format!("`{}` compiles C ({}): it {}", pname, why, relax_session::options::C_GATE));
        }
    }
    let native_krates: Vec<usize> = native_seeds.iter().map(|&i| g.build_scripts[i].krate).collect();
    // The scripts Relax runs whose build-dependencies reach a native package: their child runs
    // compile it, so they read the native outputs from a receipt (native.rs `write_receipt`).
    // Only they wait for a cold native build and only their rerun keys hold the receipt's name.
    let mut reach: Vec<bool> = g.build_scripts.iter().map(|bs| {
        !native_krates.is_empty() && !native_krates.contains(&bs.krate) && !check_skipped.iter().any(|s| s.0 == bs.krate) && reaches_native(g, bs, &native_krates).is_some()
    }).collect();
    // Such a script can run C (call into the native library, run a program the native build made),
    // and without `--allow-c` no C runs: nothing external does unless the flag grants it. A check
    // reads the native packages' cached outputs and runs none of their code; the script is not
    // run, as a C compile is not, with a line that names the grant (11-14: its child ran without
    // the native library, and its first call into it reported a fn "not available on this host").
    if !sess.options.allow_c {
        for (i, bs) in g.build_scripts.iter().enumerate() {
            if !std::mem::take(&mut reach[i]) {
                continue;
            }
            let pname = &g.pkg[bs.krate].1;
            let via = reaches_native(g, bs, &native_krates).unwrap_or_default();
            let cmd = if check_only { "check" } else { "run" };
            eprintln!("relax {cmd}: `{pname}`'s build script can run C (it build-depends on `{via}`, whose build script compiles C): not run without `--allow-c`, the grant to run C (its OUT_DIR is missing; `makepad {cmd} --allow-c` runs it with the native build)");
            check_skipped.push((bs.krate, C_CALL_NOT_RUN));
        }
    }
    let mut receipt: Option<String> = None;
    let mut prebuilt = false;
    if reach.contains(&true) {
        let outputs = match native {
            Some(crate::native::Mode::Build(req)) => match crate::native::cached_outputs(g, &seeds, req) {
                Some(cached) => Some(cached),
                None => {
                    // a cold build: its outputs are those scripts' inputs, so it finishes first
                    let built = crate::native::build(g, &native_seeds, req)?;
                    let outputs = (built.scripts.clone(), built.lib.clone());
                    apply_built(g, &native_krates, built)?;
                    prebuilt = true;
                    Some(outputs)
                }
            },
            _ => pre,
        };
        if let Some((scripts, lib)) = outputs {
            receipt = Some(crate::native::write_receipt(g, &seeds, &scripts, lib.as_ref(), target_dir)?);
        }
    }
    // a script a host answers (`ScriptAnswer`) starts no process;
    // in no-codegen mode (the platforms that run no generated code, iOS) no other script runs: any
    // other crate with a build script is an error.
    if sess.options.no_codegen {
        for bs in &g.build_scripts {
            let (_, pname, _) = &g.pkg[bs.krate];
            if !matches!(script_role(pname, bs), ScriptRole::Native(_) | ScriptRole::SelfStamp | ScriptRole::RelaxCompiler | ScriptRole::SolidcoreFixes) && !noop::script(bs, &g.raw) {
                return Err(format!("build scripts are not supported in no-codegen mode: {} ({})", pname, bs.src_path));
            }
        }
    }
    // cargo builds the native packages (C compiles, a cold build's longest step) while Relax runs
    // the other scripts: they share nothing (each script's output is its own crate's)
    let gr: &Graph = g;
    // One file beside the native receipts, shared by all scripts that asked for it.
    let units_path = gr.build_units.as_deref().map(|json| -> Result<String, String> {
        let path = format!("{target_dir}/build-units-{}.json", crate::sha256::sha256_hex(json.as_bytes()));
        if !std::path::Path::new(&path).is_file() {
            std::fs::create_dir_all(target_dir).and_then(|_| write_atomic_text(&path, json))
                .map_err(|e| format!("{path}: {e}"))?;
        }
        Ok(path)
    }).transpose()?;
    let batch = ScriptBatch::new(gr);
    let root = BuildRoot::new(sess, gr, target_dir, check_only, tool);
    let native_job = matches!(native, Some(crate::native::Mode::Build(_))) && !native_seeds.is_empty() && !prebuilt;
    if let Some(world) = stream_world.filter(|_| !native_job && !reach.contains(&true) && !sess.options.no_codegen) {
        let had_cache = root.build.is_dir();
        let jobs = prepare_scripts(sess, gr, &root, &native_krates, &check_skipped, &batch, |_| true);
        let levels = script_levels(gr, &jobs);
        let receipts = vec![None; gr.build_scripts.len()];
        if had_cache || !check_skipped.is_empty() {
            execute_scripts(sess, gr, target_dir, &root, &receipts, units_path.as_deref(), &batch, &jobs, &levels, true, &|_, _| {});
        }
        let run_count = jobs.len();
        let missing: Vec<_> = {
            let runs = batch.runs.lock().unwrap();
            jobs.into_iter().filter(|&i| runs[i].is_none()).collect()
        };
        if sess.options.verbose {
            eprintln!("relax build scripts: {} answered or skipped, {} cache hits, {} pending",
                g.build_scripts.len() - run_count, run_count - missing.len(), missing.len());
        }
        if let Some((scripts, lib)) = cached { apply_cached(g, &native_krates, scripts, lib); }
        if missing.is_empty() {
            root.finish();
            apply_script_results(g, batch.outputs(), check_only)?;
            return Ok((None, None));
        }
        let base = g.script_snapshot();
        apply_script_results(g, batch.outputs(), check_only)?;
        let stream = ScriptStream::start(sess.clone(), base, target_dir.to_owned(), root, units_path, batch,
            missing, levels, check_only, world)?;
        return Ok((None, Some(stream)));
    }
    let units_path = units_path.as_deref();
    let native_built = std::thread::scope(|scope| {
        let native_job = match (native, native_seeds.is_empty()) {
            (Some(crate::native::Mode::Build(req)), false) if !prebuilt => Some(scope.spawn(|| {
                let _z = crate::zone_alloc::compiler_thread();
                crate::native::build(gr, &native_seeds, req)
            })),
            _ => None,
        };
        // with the hook: the scripts of the proc-macro world's crates first (the hook starts the
        // world from their outputs), the others beside the world's build
        let world: Vec<bool> = match (&native_job, scripts_done) {
            (Some(_), Some(_)) => {
                let names = crate::macro_reg::macro_closure_names();
                gr.crates.iter().map(|c| names.contains(&c.name)).collect()
            }
            _ => Vec::new(),
        };
        let receipts: Vec<Option<&str>> = reach.iter().map(|&r| if r { receipt.as_deref() } else { None }).collect();
        let run = |first: bool| {
            let jobs = prepare_scripts(sess, gr, &root, &native_krates, &check_skipped, &batch, |k| world.is_empty() || world[k] == first);
            execute_scripts(sess, gr, target_dir, &root, &receipts, units_path, &batch, &jobs, &script_levels(gr, &jobs), false, &|_, _| {});
        };
        run(true);
        let mut _kept = None;
        if let (Some(job), Some(done)) = (&native_job, scripts_done) {
            if !job.is_finished() {
                let (mut cfgs, mut env, mut libs) = (gr.cfgs.clone(), gr.env.clone(), gr.link_libs.clone());
                let mut search = gr.link_search.clone();
                let mut ok = true;
                for (krates, r, out_dir, origin, host) in &batch.outputs() {
                    // a host side's run: its output is the macro world's own (apply_host_output),
                    // which these tables do not carry; the world starts once the scripts are done
                    let (Ok(stdout), false) = (r, *host) else { ok = false; break };
                    for &k in krates {
                        if script_output_into(&mut cfgs, &mut env, &mut libs, &mut search, rustc_dir(gr, k), &gr.pkg, k, stdout, out_dir.clone(), check_only, origin.confined()).is_err() { ok = false; }
                    }
                }
                if ok { _kept = done(gr, &native_krates, &cfgs, &env); }
            }
        }
        if !world.is_empty() {
            run(false);
        }
        native_job.map(|j| j.join().unwrap_or_else(|_| Err("--allow-c: the native build panicked".to_string())))
    });
    root.finish();
    // the package's binaries its integration tests start, and a run of this program again,
    // compile and link with this build
    let named = !check_only && !native_seeds.is_empty();
    let mut for_bins = if named && prebuilt { receipt.clone() } else { None };
    if let Some(built) = native_built {
        let built = built?;
        if named {
            for_bins = Some(crate::native::write_receipt(g, &native_seeds, &built.scripts, built.lib.as_ref(), target_dir)?);
        }
        apply_built(g, &native_krates, built)?;
    } else if let Some((scripts, lib)) = cached {
        // a check's cached build (no lib), or a child run's receipt: the same outputs cargo
        // would have produced, no cargo. A receipt's library can hold packages this program does
        // not link (a build script's run takes its parent's): their C's callbacks are not its own.
        apply_cached(g, &native_krates, scripts, lib);
    }
    apply_script_results(g, batch.runs.into_inner().unwrap().into_iter().flatten().collect(), check_only)?;
    Ok((for_bins, None))
}

fn apply_cached(g: &mut Graph, native_krates: &[usize], scripts: Vec<crate::native::ScriptOut>, lib: Option<crate::native::NativeLib>) {
    let own: Vec<String> = native_krates.iter().map(|&k| format!("{} {}", g.pkg[k].1, g.pkg[k].2)).collect();
    g.native = lib.map(|mut l| {
        l.partial = l.crates.iter().any(|c| !own.contains(c));
        l
    });
    apply_native_scripts(g, scripts);
}

#[derive(Clone, Default)]
pub struct CrateScriptDelta {
    pub cfgs: Vec<String>,
    pub env: Vec<(String, String)>,
    pub link_libs: Vec<(String, bool, bool)>,
    pub link_search: Vec<String>,
}

type CrateReady = Arc<dyn Fn(usize, &CrateScriptDelta) + Send + Sync>;
type MacroReady = Box<dyn FnOnce(Result<(), String>) + Send>;
type ScriptFailed = Arc<dyn Fn(&str) + Send + Sync>;

struct StreamProgress {
    remaining: Vec<usize>,
    deltas: Vec<CrateScriptDelta>,
    applied: Vec<bool>,
    macro_done: bool,
    error: Option<String>,
    callbacks: Option<(CrateReady, ScriptFailed)>,
    on_macro: Option<MacroReady>,
}

struct StreamState {
    progress: Mutex<StreamProgress>,
    wake: Condvar,
}

impl StreamState {
    fn fail(&self, msg: &str) {
        let (callback, on_macro) = {
            let mut p = self.progress.lock().unwrap_or_else(|e| e.into_inner());
            if p.error.is_some() { return; }
            p.error = Some(msg.to_owned());
            self.wake.notify_all();
            (p.callbacks.as_ref().map(|(_, fail)| fail.clone()), p.on_macro.take())
        };
        if let Some(done) = on_macro { done(Err(msg.to_owned())); }
        if let Some(fail) = callback { fail(msg); }
    }

    fn completed(&self, g: &Graph, run: &ScriptRun, check: bool) -> Result<(), String> {
        let (krates, stdout, out, origin, host) = run;
        let stdout = stdout.as_ref().map_err(Clone::clone)?;
        for &ci in krates {
            let mut delta = CrateScriptDelta::default();
            script_output_into(std::slice::from_mut(&mut delta.cfgs), std::slice::from_mut(&mut delta.env),
                &mut delta.link_libs, &mut delta.link_search, rustc_dir(g, ci),
                std::slice::from_ref(&g.pkg[ci]), 0, stdout, out.clone(), check, origin.confined())?;
            let ready = {
                let mut p = self.progress.lock().unwrap();
                // There is one target run per crate (and optionally a separate host run).
                if !*host { p.deltas[ci] = delta; }
                p.remaining[ci] -= 1;
                self.wake.notify_all();
                (p.remaining[ci] == 0).then(|| p.callbacks.as_ref().map(|(cb, _)| (cb.clone(), p.deltas[ci].clone()))).flatten()
            };
            if let Some((cb, delta)) = ready { cb(ci, &delta); }
        }
        Ok(())
    }
}

pub struct ScriptStream {
    state: Arc<StreamState>,
    pending: Vec<bool>,
    handle: Option<std::thread::JoinHandle<Result<Graph, String>>>,
}

impl ScriptStream {
    fn start(sess: Arc<crate::Session>, mut base: Graph, target_dir: String, root: BuildRoot,
        units_path: Option<String>, batch: ScriptBatch, missing: Vec<usize>, levels: Vec<usize>,
        check: bool, world: MacroClosureDone) -> Result<Self, String> {
        let names = crate::macro_reg::macro_closure_names();
        let mut priority = vec![false; base.build_scripts.len()];
        let mut stack: Vec<_> = missing.iter().copied().filter(|&i| {
            let bs = &base.build_scripts[i];
            bs.host || bs.krates().iter().any(|&ci| names.contains(&base.crates[ci].name))
        }).collect();
        while let Some(i) = stack.pop() {
            if !std::mem::replace(&mut priority[i], true) { stack.extend(&base.build_scripts[i].links_deps); }
        }
        let n = base.crates.len();
        let mut remaining = vec![0; n];
        for &i in &missing { for ci in base.build_scripts[i].krates() { remaining[ci] += 1; } }
        let pending = remaining.iter().map(|&n| n != 0).collect();
        let state = Arc::new(StreamState { progress: Mutex::new(StreamProgress { remaining,
            deltas: vec![Default::default(); n], applied: vec![false; n], callbacks: None, on_macro: None, macro_done: false, error: None }), wake: Condvar::new() });
        let worker = state.clone();
        let source = crate::vfs::source();
        let handle = relax_base::run_threads::spawn("run-build-scripts-stream", move || {
            let _z = crate::zone_alloc::compiler_thread();
            let _source = source.map(crate::vfs::bind_source);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let (first, rest): (Vec<_>, Vec<_>) = missing.into_iter().partition(|&i| priority[i]);
                let receipts = vec![None; levels.len()];
                let execute = |graph: &Graph, jobs: &[usize]| {
                    execute_scripts(&sess, graph, &target_dir, &root, &receipts, units_path.as_deref(), &batch, jobs, &levels, false,
                        &|_, run| if let Err(e) = worker.completed(graph, run, check) { worker.fail(&e); });
                };
                execute(&base, &first);
                // The rest of the scripts receive the original Cargo environment,
                // even if this crate also has a host run in the priority group.
                // Keep only the output tables while installing the macro closure.
                let tables = (base.cfgs.clone(), base.env.clone(), base.link_libs.clone(), base.link_search.clone());
                apply_script_results(&mut base, batch.outputs(), check)?;
                world(&base)?;
                (base.cfgs, base.env, base.link_libs, base.link_search) = tables;
                let on_macro = {
                    let mut p = worker.progress.lock().unwrap();
                    p.macro_done = true;
                    worker.wake.notify_all();
                    p.on_macro.take()
                };
                if let Some(done) = on_macro { done(Ok(())); }
                execute(&base, &rest);
                apply_script_results(&mut base, batch.runs.into_inner().unwrap().into_iter().flatten().collect(), check)?;
                Ok(base)
            })).unwrap_or_else(|_| Err("build-script coordinator panicked".to_owned()));
            if let Err(e) = &result { worker.fail(e); }
            root.finish();
            result
        }).map_err(|e| format!("starting build scripts: {e}"))?;
        Ok(Self { state, pending, handle: Some(handle) })
    }

    pub fn pending_crates(&self) -> &[bool] { &self.pending }

    pub fn error(&self) -> Option<String> { self.state.progress.lock().unwrap().error.clone() }

    /// Replay completions that raced preload setup. A completion sees either
    /// the installed callbacks or the snapshot taken under this same lock.
    pub fn set_callbacks(&self, ready: CrateReady, on_macro: Option<MacroReady>, fail: ScriptFailed) {
        let (finished, error, on_macro) = {
            let mut p = self.state.progress.lock().unwrap();
            p.callbacks = Some((ready.clone(), fail.clone()));
            let finished: Vec<_> = self.pending.iter().enumerate().filter(|&(ci, pending)| *pending && p.remaining[ci] == 0)
                .map(|(ci, _)| (ci, p.deltas[ci].clone())).collect();
            let done = if p.macro_done || p.error.is_some() { on_macro } else { p.on_macro = on_macro; None };
            (finished, p.error.clone(), done)
        };
        if let Some(done) = on_macro { done(error.clone().map_or(Ok(()), Err)); }
        if let Some(error) = error { fail(&error); return; }
        for (ci, delta) in finished { ready(ci, &delta); }
    }

    pub fn wait_crate(&self, g: &mut Graph, ci: usize) -> Result<(), String> {
        let mut p = self.state.progress.lock().unwrap();
        while p.remaining[ci] != 0 && p.error.is_none() { p = self.state.wake.wait(p).unwrap(); }
        if let Some(e) = &p.error { return Err(e.clone()); }
        if !std::mem::replace(&mut p.applied[ci], true) {
            g.cfgs[ci].extend_from_slice(&p.deltas[ci].cfgs);
            g.env[ci].extend_from_slice(&p.deltas[ci].env);
        }
        Ok(())
    }

    pub fn wait_macro_closure(&self) -> Result<(), String> {
        let mut p = self.state.progress.lock().unwrap();
        while !p.macro_done && p.error.is_none() { p = self.state.wake.wait(p).unwrap(); }
        p.error.clone().map_or(Ok(()), Err)
    }

    pub fn finish(mut self, g: &mut Graph) -> Result<(), String> {
        let done = self.handle.take().unwrap().join().map_err(|_| "build-script coordinator panicked".to_owned())?;
        if let Some(e) = &self.state.progress.lock().unwrap().error { return Err(e.clone()); }
        let done = done?;
        g.script_inputs = done.script_inputs;
        g.cfgs = done.cfgs;
        g.env = done.env;
        g.link_libs = done.link_libs;
        g.link_search = done.link_search;
        for (unit, finished) in g.crates.iter_mut().zip(done.crates) { unit.host = finished.host; }
        Ok(())
    }
}

impl Drop for ScriptStream {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() { let _ = handle.join(); }
    }
}

/// The native build a run takes from the run that started it, by the receipt that run wrote
/// (`native::write_receipt`), instead of a build of its own.
#[derive(Clone, Copy)]
pub enum Inherit<'a> {
    /// A build script's own child run (`NATIVE_RECEIPT`): the native packages its
    /// build-dependencies reach, compiled for its host, which is its target.
    Script(&'a str),
    /// A package binary its integration test started (`BIN_NATIVE_RECEIPT`): cargo test builds the
    /// binary in the test's build, so the test's run built its native packages. The binary needs
    /// no cargo and no C compiler where it runs, with the PATH the test gave it (relax issue 151).
    /// A binary with a native package the test's build lacks builds its own, as any run.
    Binary(&'a str),
}

/// A `--allow-c` build into the graph: every native package's script ran under cargo (cargo sets
/// OUT_DIR for each package with a build script); one cargo did not build would compile without
/// its outputs.
fn apply_built(g: &mut Graph, native_krates: &[usize], built: crate::native::Built) -> Result<(), String> {
    for &k in native_krates {
        let (_, n, v) = &g.pkg[k];
        if !built.scripts.iter().any(|o| o.krate == k || (g.pkg[o.krate].1 == *n && g.pkg[o.krate].2 == *v)) {
            return Err(format!("--allow-c: cargo did not run the build script of `{n} {v}` (no build-script-executed message): its OUT_DIR and cfgs are unknown"));
        }
    }
    g.native = built.lib;
    apply_native_scripts(g, built.scripts);
    Ok(())
}

/// The first of the native packages (`native_krates`) `bs`'s build-dependencies reach, by name:
/// its child run compiles that package (a build-dependency is the same package built for the host).
fn reaches_native<'g>(g: &'g Graph, bs: &BuildScript, native_krates: &[usize]) -> Option<&'g str> {
    let native: Vec<(&str, &str)> = native_krates.iter().map(|&k| (g.pkg[k].1.as_str(), g.pkg[k].2.as_str())).collect();
    let mut seen = vec![false; g.raw.len()];
    let mut stack: Vec<usize> = bs.build_deps.iter().map(|d| d.0).collect();
    while let Some(i) = stack.pop() {
        if i >= g.raw.len() || std::mem::replace(&mut seen[i], true) {
            continue;
        }
        let u = &g.raw[i];
        if native.contains(&(u.pkg.1.as_str(), u.pkg.2.as_str())) {
            return Some(u.pkg.1.as_str());
        }
        stack.extend(u.deps.iter().map(|d| d.0));
    }
    None
}

/// Whether the build script's own Rust code can run under Relax.
pub(crate) fn runs_script(g: &Graph, bs: &BuildScript) -> bool {
    matches!(script_role(&g.pkg[bs.krate].1, bs), ScriptRole::ToRemove | ScriptRole::Artefact | ScriptRole::SolidcoreFixes)
        && !noop::script(bs, &g.raw)
}

/// A native build's script outputs into the graph (cfgs, link libraries, env, OUT_DIR): what
/// cargo wrote for `--allow-c`, or what `cached_outputs` read back from its receipt.
fn apply_native_scripts(g: &mut Graph, scripts: Vec<crate::native::ScriptOut>) {
    for n in scripts {
        let also = g.build_scripts.iter().find(|b| b.krate == n.krate).map(|b| b.also.clone()).unwrap_or_default();
        for &k in std::iter::once(&n.krate).chain(&also) {
            if n.host {
                if g.crates[k].host.is_some() {
                    let (dir, name, ver) = &g.pkg[k];
                    let mut env = pkg_env(dir, name, ver);
                    env.push(("CARGO_CRATE_NAME".into(), g.crates[k].name.clone()));
                    env.extend(n.env.iter().cloned());
                    env.push(("OUT_DIR".into(), n.out_dir.clone()));
                    // Keep host-feature cfgs out of the application crate.
                    g.crates[k].host.as_mut().unwrap().build_outputs = Some((n.cfgs.clone(), env));
                }
                continue;
            }
            g.cfgs[k].extend(n.cfgs.iter().cloned());
            g.env[k].extend(n.env.iter().cloned());
            g.env[k].push(("OUT_DIR".to_string(), n.out_dir.clone()));
        }
        for (name, fw) in n.system {
            let l = (name, fw, false);
            if !g.link_libs.contains(&l) {
                g.link_libs.push(l);
            }
        }
    }
}

/// What each script handed on to the scripts of its dependents, by script index: the metadata
/// its output carried (`script_metadata`), or why it has none (its script was not run, or failed).
/// The metadata a check without `--allow-c` hands on for a script it did not run for its C compile
/// (C_NOT_RUN), for the C it can run (C_CALL_NOT_RUN), or for such a script's `DEP_` metadata
/// (C_DEP_NOT_RUN): a script that reads it is not run either, and is no failure of the check.
const C_NOT_RUN: &str = "its build script compiles C, which is not run without `--allow-c`";
const C_CALL_NOT_RUN: &str = "its build script can run C (a build-dependency of it compiles C), which is not run without `--allow-c`";
const C_DEP_NOT_RUN: &str = "its build script was not run, for a C build script's metadata it reads";

/// One table for all levels, including the macro world's priority scripts.
type LinksMeta = Mutex<std::collections::HashMap<usize, Result<Vec<(String, String)>, String>>>;

struct ScriptBatch {
    meta: LinksMeta,
    runs: Mutex<Vec<Option<ScriptRun>>>,
}

impl ScriptBatch {
    fn new(g: &Graph) -> Self {
        Self { meta: Default::default(), runs: Mutex::new(vec![None; g.build_scripts.len()]) }
    }

    fn record(&self, i: usize, run: ScriptRun, skipped: Option<&str>) {
        let metadata = match (&run.1, skipped) {
            (_, Some(why)) => Err(why.to_owned()),
            (Ok(stdout), _) => Ok(script_metadata(stdout)),
            (Err(_), _) => Err("its build script failed".to_owned()),
        };
        self.meta.lock().unwrap().insert(i, metadata);
        self.runs.lock().unwrap()[i] = Some(run);
    }

    fn outputs(&self) -> Vec<ScriptRun> {
        self.runs.lock().unwrap().iter().flatten().cloned().collect()
    }
}

fn unbuilt(g: &Graph, root: &BuildRoot, bs: &BuildScript) -> String {
    let build_dir = root.take(&format!("{}-unbuilt", script_name(g, bs)));
    let out_dir = format!("{}/out", build_dir);
    let _ = std::fs::create_dir_all(&out_dir);
    out_dir
}

fn native_answer(sess: &Arc<crate::Session>, g: &Graph, root: &BuildRoot, bs: &BuildScript, a: &ScriptAnswer,
    links: Vec<(String, String)>) -> (Result<String, String>, String) {
    let (dir, pname, ver) = &g.pkg[bs.krate];
    let out_dir = format!("{}/out", root.take(&format!("{}-answered", script_name(g, bs))));
    let env = answer_env(sess, bs, dir, pname, ver, links);
    let chosen = std::cell::RefCell::new(None);
    let source_out_dir = |hash: u64| {
        if !crate::vfs::in_folder(dir) { return std::path::PathBuf::from(&out_dir); }
        let keyed = format!("{}/out", root.take(&format!("{}-answered-{hash:016x}", script_name(g, bs))));
        *chosen.borrow_mut() = Some(keyed.clone());
        keyed.into()
    };
    let r = std::fs::create_dir_all(&out_dir).map_err(|e| format!("{}: {}", out_dir, e))
        .and_then(|_| (a.answer)(&ScriptEnv { env: &env, target: target_triple(sess), out_dir: std::path::Path::new(&out_dir), source_out_dir: &source_out_dir }));
    let result = r.map(|mut lines| {
        let folder = std::path::Path::new(&bs.src_path).parent().unwrap();
        for (path, _) in a.sources {
            lines.push(format!("cargo:rerun-if-changed={}", folder.join(path).display()));
        }
        lines.join("\n")
    });
    (result, chosen.into_inner().unwrap_or(out_dir))
}

fn prepare_scripts(sess: &Arc<crate::Session>, g: &Graph, root: &BuildRoot, native_krates: &[usize],
    check_skipped: &[(usize, &'static str)], batch: &ScriptBatch, only: impl Fn(usize) -> bool) -> Vec<usize> {
    let done = |i: usize, r, out_dir| {
        let bs = &g.build_scripts[i];
        batch.record(i, (bs.krates(), r, out_dir, ScriptOrigin::Answer, bs.host), None);
    };
    let mut to_run: Vec<usize> = Vec::new();
    for (i, bs) in g.build_scripts.iter().enumerate() {
        if native_krates.contains(&bs.krate) || !only(bs.krate) {
            continue;
        }
        if let Some(&(_, why)) = check_skipped.iter().find(|s| s.0 == bs.krate) {
            batch.record(i, (bs.krates(), Ok(String::new()), unbuilt(g, root, bs), ScriptOrigin::Answer, bs.host), Some(why));
            continue;
        }
        let (dir, pname, _) = &g.pkg[bs.krate];
        let name = &script_name(g, bs);
        let role = if noop::script(bs, &g.raw) {
            if sess.runtime.profile {
                eprintln!("relax build-script: {} skipped (no effect under RELAX_BUILD_SCRIPT)", pname);
            }
            ScriptRole::Answered(Vec::new())
        } else { script_role(pname, bs) };
        match role {
            ScriptRole::Answered(_) | ScriptRole::SelfStamp => {
                let stdout = if let ScriptRole::Answered(lines) = role {
                    lines.join("\n")
                } else {
                    self_stamp_env(pname, &bs.features)
                };
                // cargo sets OUT_DIR for every package with a build script
                let out_dir = format!("{}/out", root.take(&format!("{}-answered", name)));
                let r = std::fs::create_dir_all(&out_dir).map(|_| stdout).map_err(|e| format!("{}: {}", out_dir, e));
                done(i, r, out_dir);
                continue;
            }
            ScriptRole::ToRemove => {
                let mut t = TO_REMOVE.lock().unwrap();
                if !t.iter().any(|x| x.0 == *pname) {
                    crate::zone_alloc::kept_with(|| t.push((pname.clone(), bs.src_path.clone())));
                }
            }
            ScriptRole::RelaxCompiler => {
                match relax_compiler_answer(g, bs, root) {
                    Ok((out_dir, lines)) => done(i, Ok(lines.join("\n")), out_dir),
                    Err(e) => done(i, Err(e), String::new()),
                }
                continue;
            }
            ScriptRole::SolidcoreFixes => {
                match render_solidcore_fixes(std::path::Path::new(dir)) {
                    Ok((src, lines)) => {
                        let build_dir = if crate::vfs::in_folder(dir) {
                            root.take(&format!("{name}-answered-{:016x}", crate::sip::hash_bytes(src.as_bytes()) as u64))
                        } else {
                            root.take(&format!("{name}-answered"))
                        };
                        let out_dir = format!("{build_dir}/out");
                        let r = write_solidcore_fixes_file(std::path::Path::new(&out_dir), &src)
                            .map(|()| lines.join("\n"));
                        done(i, r, out_dir);
                        continue;
                    }
                    Err(e) if sess.options.no_codegen => {
                        done(i, Err(e), String::new());
                        continue;
                    }
                    Err(_) => {} // Let the upstream script diagnose the invalid input.
                }
            }
            ScriptRole::Native(a) if bs.links_deps.is_empty() => {
                let (r, out_dir) = native_answer(sess, g, root, bs, a, Vec::new());
                done(i, r, out_dir);
                continue;
            }
            // A native answer that consumes DEP_ values waits for its
            // producers at the same script level as a regular run.
            ScriptRole::Native(_) | ScriptRole::Artefact => {}
        }
        to_run.push(i);
    }
    to_run
}

fn script_levels(g: &Graph, to_run: &[usize]) -> Vec<usize> {
    // the level of each script to run: one past the deepest `links` script of this call it takes
    // metadata from (cargo refuses a dependency cycle; the rounds end one anyway)
    let mut level = vec![0usize; g.build_scripts.len()];
    let mut in_call = vec![false; g.build_scripts.len()];
    for &i in to_run {
        in_call[i] = true;
    }
    for _ in 0..to_run.len() {
        let mut changed = false;
        for &i in to_run {
            let l = g.build_scripts[i].links_deps.iter().filter(|&&d| in_call[d]).map(|&d| level[d] + 1).max().unwrap_or(0);
            if l != level[i] {
                level[i] = l;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    level
}

/// Probe mode stops at the same cache lookup a real run uses. A dependent whose
/// metadata is still outstanding cannot be probed until its predecessor runs.
fn execute_scripts(sess: &Arc<crate::Session>, g: &Graph, target_dir: &str, root: &BuildRoot,
    receipts: &[Option<&str>], units_path: Option<&str>, batch: &ScriptBatch,
    to_run: &[usize], level: &[usize], probe: bool, on_done: &(dyn Fn(usize, &ScriptRun) + Sync)) {
    let done = |i: usize, r, out_dir, origin, skipped| {
        let bs = &g.build_scripts[i];
        let run = (bs.krates(), r, out_dir, origin, bs.host);
        on_done(i, &run);
        batch.record(i, run, skipped);
    };
    let mut ordered = to_run.to_vec();
    ordered.sort_by_key(|&i| level[i]);
    for jobs in ordered.chunk_by(|&a, &b| level[a] == level[b]) {
        // Bound the threads probing the cache too. Only a miss needs a script slot.
        let next = std::sync::atomic::AtomicUsize::new(0);
        let run = || {
            while let Some(&i) = jobs.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                let bs = &g.build_scripts[i];
                if probe && bs.links_deps.iter().any(|d| to_run.contains(d) && !batch.meta.lock().unwrap().contains_key(d)) { continue; }
                let links = match links_env(g, bs, &batch.meta) {
                    Ok(links) => links,
                    Err((e, true)) => {
                        eprintln!("relax check: {} (its crate is checked without the script's cfgs)", e.lines().next().unwrap_or(""));
                        done(i, Ok(String::new()), unbuilt(g, root, bs), ScriptOrigin::Answer, Some(C_DEP_NOT_RUN));
                        continue;
                    }
                    Err((e, false)) => {
                        done(i, Err(e), unbuilt(g, root, bs), ScriptOrigin::Answer, None);
                        continue;
                    }
                };
                if !bs.links_deps.is_empty() {
                    if let Some(a) = script_answer(&g.pkg[bs.krate].1, bs) {
                        let (r, out_dir) = native_answer(sess, g, root, bs, a, links);
                        done(i, r, out_dir, ScriptOrigin::Answer, None);
                        continue;
                    }
                }
                let mut cenv = g.env[bs.krate].clone();
                cenv.extend(links);
                let (dir, pname, ver) = g.pkg[bs.krate].clone();
                // the output applies to each of the script's crates, each compiled from its own folder
                let mut link_bases: Vec<String> = Vec::new();
                for k in bs.krates() {
                    let base = rustc_dir(g, k);
                    if !link_bases.iter().any(|b| b == base) {
                        link_bases.push(base.to_string());
                    }
                }
                let name = script_name(g, bs);
                let raw = &g.raw;
                let workspace_root = g.workspace_root.as_str();
                let receipt = receipts[i];
                if let Some((r, out, origin)) = run_one(sess, bs, raw, &cenv, &dir, &link_bases, workspace_root, &pname, &ver, &name, target_dir, root, receipt, units_path, probe) {
                    done(i, r, out, origin, None);
                }
            }
        };
        crate::pool::scope(|s| {
            for _ in 0..jobs.len().min(crate::unit_cache::frontend_workers()) {
                s.spawn(&run);
            }
        });
    }
}

/// The `DEP_<LINKS>_<KEY>` variables cargo gives a script (custom_build.rs build_work): the
/// metadata the scripts of its package's `links` dependencies printed. Err: such a script handed
/// nothing on (not run, or failed) and this script reads `DEP_` variables, so it is not run: it
/// would fail on the missing value, or answer other than under cargo; with true when it is missing
/// for a check's C skip (C_NOT_RUN, C_CALL_NOT_RUN, C_DEP_NOT_RUN). A dependency built by cargo
/// (`--allow-c`) is not in the table: a script reading its metadata is cargo's too.
fn links_env(g: &Graph, bs: &BuildScript, meta: &LinksMeta) -> Result<Vec<(String, String)>, (String, bool)> {
    let mut env = Vec::new();
    for &d in &bs.links_deps {
        let (ddir, dname, _) = &g.pkg[g.build_scripts[d].krate];
        let Some(links) = crate::resolve::package_links(ddir) else { continue };
        match meta.lock().unwrap().get(&d) {
            Some(Ok(pairs)) => {
                for (k, v) in pairs {
                    env.push((format!("DEP_{}_{}", envify(&links), envify(k)), v.clone()));
                }
            }
            Some(Err(why)) if crate::native::reads_dep_metadata(bs) => {
                return Err((format!("{}: the build script of `{}` was not run: it reads the `DEP_` metadata of `{}` (links = \"{}\"), and {}",
                    bs.src_path, g.pkg[bs.krate].1, dname, links, why), [C_NOT_RUN, C_CALL_NOT_RUN, C_DEP_NOT_RUN].contains(&why.as_str())));
            }
            _ => {}
        }
    }
    Ok(env)
}

/// cargo's `envify`: a `links` name or metadata key as part of a variable name.
fn envify(s: &str) -> String {
    s.chars().flat_map(|c| c.to_uppercase()).map(|c| if c == '-' { '_' } else { c }).collect()
}

/// The keys of the old `cargo:KEY=VALUE` syntax that are instructions to cargo; every other key
/// is metadata (cargo custom_build.rs BuildOutput::parse).
const SCRIPT_INSTRUCTIONS: [&str; 17] = ["rustc-flags", "rustc-link-lib", "rustc-link-search", "rustc-link-arg-cdylib", "rustc-cdylib-link-arg",
    "rustc-link-arg-bins", "rustc-link-arg-bin", "rustc-link-arg-tests", "rustc-link-arg-benches", "rustc-link-arg-examples", "rustc-link-arg",
    "rustc-cfg", "rustc-check-cfg", "rustc-env", "warning", "rerun-if-changed", "rerun-if-env-changed"];

/// The metadata a script's output hands to the scripts of the packages that depend on its
/// package (when that package has `links`): `cargo::metadata=KEY=VALUE`, and `cargo:KEY=VALUE`
/// with a key that is no instruction.
fn script_metadata(stdout: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let pair = match line.strip_prefix("cargo::") {
            Some(rest) => rest.strip_prefix("metadata=").and_then(|kv| kv.split_once('=')),
            None => line.strip_prefix("cargo:").and_then(|kv| kv.split_once('=')).filter(|(k, _)| !SCRIPT_INSTRUCTIONS.contains(k)),
        };
        if let Some((k, v)) = pair {
            out.push((k.to_string(), v.trim_end().to_string()));
        }
    }
    out
}

enum Rerun<'a> {
    Path(&'a str),
    Environment(&'a str),
}

/// The script cache and the graph must agree on when the package default applies.
fn rerun_directive(line: &str) -> Option<Rerun<'_>> {
    let rule = line.strip_prefix("cargo::").or_else(|| line.strip_prefix("cargo:"))?;
    rule.strip_prefix("rerun-if-changed=").map(Rerun::Path)
        .or_else(|| rule.strip_prefix("rerun-if-env-changed=").map(Rerun::Environment))
}

/// The scripts' `cargo:` lines into the graph: cfgs, link libraries, env (OUT_DIR included).
fn apply_script_results(g: &mut Graph, results: Vec<ScriptRun>, check_only: bool) -> Result<(), String> {
    for (krates, r, out_dir, origin, host) in results {
        // a script that failed fails a check too, as under `cargo check` (the scripts a check did
        // not run for C answered empty: relax_scripts)
        let stdout = r?;
        let confined = origin.confined();
        if let Some(&k) = krates.first() {
            let dir = std::path::Path::new(&g.pkg[k].0);
            let mut add = |input: ScriptInput| {
                for &owner in &krates { g.script_inputs.insert((owner, input.clone())); }
            };
            let mut rules = stdout.lines().filter_map(rerun_directive).peekable();
            if let ScriptOrigin::Run { sources, .. } = origin {
                for path in sources.iter() {
                    add(ScriptInput::Path { path: path.clone(), confined });
                }
                if rules.peek().is_none() {
                    add(ScriptInput::Package { path: g.pkg[k].0.clone(), confined });
                }
            }
            for rule in rules {
                add(match rule {
                    Rerun::Path(p) => {
                        // CodeDB must verify a directory before cancelling it
                        // with `..`. A link there changes the meaning of `..`.
                        use std::path::Component;
                        let interleaved = std::path::Path::new(p).components().skip_while(|c|
                            !matches!(c, Component::Normal(_))).any(|c| c == Component::ParentDir);
                        let joined = dir.join(p);
                        let path = if interleaved { joined.to_string_lossy().into_owned() }
                            else { crate::vfs::normalize_path(&joined.to_string_lossy()) };
                        ScriptInput::Path { path, confined }
                    }
                    Rerun::Environment(name) => ScriptInput::Environment { name: name.into(), confined },
                });
            }
        }
        for k in krates {
            if host {
                apply_host_output(g, k, &stdout, out_dir.clone(), check_only, confined)?;
            } else {
                apply_script_output(g, k, &stdout, out_dir.clone(), check_only, confined)?;
            }
        }
    }
    Ok(())
}

/// A host side's run (`BuildScript::host`): its cfgs and environment, its OUT_DIR among them, are
/// the macro world's copy of crate `k`'s (`HostUnit::build_outputs`, as `apply_native_scripts`
/// gives cargo's host runs), and the program's crate keeps its own.
fn apply_host_output(g: &mut Graph, k: usize, stdout: &str, out_dir: String, check_only: bool, confined: bool) -> Result<(), String> {
    let (dir, name, ver) = &g.pkg[k];
    let mut env = pkg_env(dir, name, ver);
    env.push(("CARGO_CRATE_NAME".to_string(), g.crates[k].name.clone()));
    let (mut cfgs, mut env) = (vec![Vec::new()], vec![env]);
    let link_base = rustc_dir(g, k).to_string();
    script_output_into(&mut cfgs, &mut env, &mut g.link_libs, &mut g.link_search, &link_base, std::slice::from_ref(&g.pkg[k]), 0, stdout, out_dir, check_only, confined)?;
    if let (Some(h), Some(cfgs), Some(env)) = (g.crates[k].host.as_mut(), cfgs.pop(), env.pop()) {
        h.build_outputs = Some((cfgs, env));
    }
    Ok(())
}

/// The name a script's build folders take: its crate's, a host side's run's with `-host` (its
/// folders never meet the program side's, whatever their keys).
fn script_name(g: &Graph, bs: &BuildScript) -> String {
    let name = &g.crates[bs.krate].name;
    if bs.host { format!("{name}-host") } else { name.clone() }
}

/// One crate's share of a script's output (`stdout`, its OUT_DIR; `confined`: the script ran
/// confined, its output checked: `confined_output_refusals`).
fn apply_script_output(g: &mut Graph, k: usize, stdout: &str, out_dir: String, check_only: bool, confined: bool) -> Result<(), String> {
    let link_base = rustc_dir(g, k).to_string();
    script_output_into(&mut g.cfgs, &mut g.env, &mut g.link_libs, &mut g.link_search, &link_base, &g.pkg, k, stdout, out_dir, check_only, confined)
}

#[derive(Clone)]
enum ScriptOrigin {
    Answer,
    /// Includes a hit in the script cache.
    Run { confined: bool, sources: Arc<[String]> },
}

impl ScriptOrigin {
    fn confined(&self) -> bool { matches!(self, Self::Run { confined: true, .. }) }
}

/// A script's share of the graph: (its crates, its stdout or why it failed, its OUT_DIR, its
/// origin, whether it is a host side's run: `BuildScript::host`).
type ScriptRun = (Vec<usize>, Result<String, String>, String, ScriptOrigin, bool);

/// Where cargo runs rustc and relative `-L` paths start (`path_args`). A path package whose
/// target source is under the workspace uses the workspace root. Other targets use the package folder.
fn rustc_dir(g: &Graph, k: usize) -> &str {
    let krate = &g.crates[k];
    rustc_dir_of(&krate.src_path, krate.registry, &g.pkg[k].0, &g.workspace_root)
}

fn rustc_dir_of<'a>(src_path: &str, registry: bool, pkg_dir: &'a str, workspace_root: &'a str) -> &'a str {
    if !registry && !workspace_root.is_empty() && std::path::Path::new(src_path).starts_with(workspace_root) {
        workspace_root
    } else {
        pkg_dir
    }
}

/// apply_script_output into these tables (the graph's, or copies of them).
#[allow(clippy::too_many_arguments)]
fn script_output_into(cfgs: &mut [Vec<String>], env: &mut [Vec<(String, String)>], link_libs: &mut Vec<(String, bool, bool)>, link_search: &mut Vec<String>,
    link_base: &str, pkg: &[(String, String, String)], k: usize, stdout: &str, out_dir: String, check_only: bool, confined: bool) -> Result<(), String> {
    env[k].push(("OUT_DIR".to_string(), out_dir));
    // Cargo passes -L through to rustc, so relative folders start in rustc's working directory.
    let mut add_search = |value: &str| {
        let path = match value.split_once('=') {
            Some(("dependency" | "crate" | "native" | "framework" | "all", path)) => path,
            _ => value,
        };
        if !path.is_empty() {
            let path = std::path::Path::new(link_base).join(path).to_string_lossy().into_owned();
            if !link_search.contains(&path) {
                link_search.push(path);
            }
        }
    };
    for line in stdout.lines() {
        let rest = match line.strip_prefix("cargo::").or_else(|| line.strip_prefix("cargo:")) {
            Some(r) => r,
            None => continue,
        };
        if let Some(c) = rest.strip_prefix("rustc-cfg=") {
            cfgs[k].push(c.to_string());
        } else if let Some(l) = rest.strip_prefix("rustc-link-lib=") {
            // [kind=]name[:rename]
            let (kind, name) = match l.find('=') {
                Some(i) => (&l[..i], &l[i + 1..]),
                None => ("", l),
            };
            let name = name.split(':').next().unwrap_or(name).to_string();
            // a static library a script built (C, assembly): only `--allow-c` links one
            // (a check links nothing: the library is not needed)
            if kind == "static" && check_only {
                continue;
            }
            if kind == "static" {
                return Err(format!("`{}`'s build script links the static library `{}` (native code): it {}", pkg[k].1, name, relax_session::options::C_GATE));
            }
            let l = (name, kind == "framework", confined);
            if !link_libs.contains(&l) {
                link_libs.push(l);
            }
        } else if let Some(path) = rest.strip_prefix("rustc-link-search=") {
            add_search(path);
        } else if let Some(flags) = rest.strip_prefix("rustc-flags=") {
            let mut words = flags.split_whitespace();
            while let Some(word) = words.next() {
                if let Some(path) = word.strip_prefix("-L") {
                    add_search(if path.is_empty() { words.next().unwrap_or("") } else { path });
                } else if word == "-l" {
                    let _ = words.next();
                }
            }
        } else if let Some(e) = rest.strip_prefix("rustc-env=") {
            if let Some(i) = e.find('=') {
                env[k].push((e[..i].to_string(), e[i + 1..].to_string()));
            }
        }
    }
    Ok(())
}

/// Whether a build script's run is confined: under Policy::Sandboxed, when the units it runs with
/// (its own and everything its build-dependencies reach, `script_units`) hold a registry or git
/// package. One function for both sides: the script's parent asks it of the units it writes, the
/// script's run of the units it read (relax-compiler run.rs), and a run where the two differ is
/// refused.
pub fn script_confined<'a>(units: impl IntoIterator<Item = &'a RawUnit>) -> bool {
    crate::compile_time::policy() == crate::compile_time::Policy::Sandboxed && units.into_iter().any(|u| u.registry)
}

struct ScriptFiles {
    folders: Option<(Vec<String>, Vec<String>)>,
    sources: Arc<[String]>,
}

impl ScriptFiles {
    fn origin(&self) -> ScriptOrigin {
        ScriptOrigin::Run { confined: self.folders.is_some(), sources: self.sources.clone() }
    }
}

/// The units a build script runs with: its build-dependencies and everything they reach (their
/// own build scripts included), plus the script itself as the bin root, in cargo's unit-graph
/// JSON (unitgraph::load reads it back in the child); and, when its run is confined
/// (`script_confined`), its folders (what it reads, what it never reaches), which the graph
/// names too (`relax_script`, `script_folders`).
fn script_units(bs: &BuildScript, raw: &[RawUnit], rewrite: Option<&noop::Rewrite>, target_dir: &str, workspace_root: &str) -> (String, u64, ScriptFiles) {
    let _why = crate::why::enabled().then(|| crate::why::enter(crate::why::Cause::new(&bs.src_path, 1, "build-script-dependency-hash", "script_units")));
    let build_deps: Vec<_> = bs.build_deps.iter().filter(|(_, name)|
        !rewrite.is_some_and(|r| r.calls.iter().any(|(dep, _)| dep == name))).cloned().collect();
    // reachable raw units, in a stable order
    // Start from retained roots: another build-dependency may still need an
    // omitted helper's crate or some of its transitive dependencies.
    let mut seen: Vec<usize> = Vec::new();
    let mut stack: Vec<usize> = build_deps.iter().map(|d| d.0).collect();
    while let Some(i) = stack.pop() {
        if i >= raw.len() || seen.contains(&i) {
            continue;
        }
        seen.push(i);
        stack.extend(raw[i].deps.iter().map(|d| d.0));
    }
    seen.sort_unstable();
    // compile units of build scripts: deps[0] of a run unit
    let compile: Vec<usize> = seen.iter().filter(|&&i| raw[i].run_script).filter_map(|&i| raw[i].deps.first().map(|d| d.0)).collect();
    let idx = |i: usize| seen.iter().position(|&x| x == i);
    let q = |s: &str| {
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
    };
    let mut h = fnv(crate::dirs::anchored(&bs.src_path).as_bytes(), 0xcbf29ce484222325);
    // a shared workspace's checkouts (vfs.rs SHARE) have one run dir and one path for the script:
    // its text names its units' folder and its output's, or a checkout with another script would
    // write its rewritten source and its output over this one's
    if crate::vfs::in_folder(&bs.src_path) {
        if let Ok(src) = crate::vfs::read(&bs.src_path) {
            h = fnv(&src, h);
        }
    }
    // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
    h = fnv(&crate::dirs::anchors_key().to_le_bytes(), h);
    let mut units: Vec<String> = Vec::new();
    // a registry or git package's unit keeps a non-path id (its folder still in it), so the
    // script's run sees it as third-party, as this run does (RawUnit::registry): its proc macros
    // run confined under Policy::Sandboxed (relax-compiler pmhost.rs)
    let source = |u: Option<&RawUnit>| match u {
        Some(u) if u.git => "git",
        Some(u) if u.registry => "registry",
        _ => "path",
    };
    let deps_json = |deps: &[(usize, String)]| -> String {
        deps.iter().filter_map(|(d, n)| idx(*d).map(|k| format!("{{\"index\":{},\"extern_crate_name\":{}}}", k, q(n)))).collect::<Vec<_>>().join(",")
    };
    for &i in &seen {
        let u = &raw[i];
        h = fnv(crate::dirs::anchored(&u.src_path).as_bytes(), h);
        // (the run of a script whose units were all written as path packages ran their macros
        // as host code: its output does not stand for one that sees them as third-party)
        if u.registry {
            h = fnv(b"registry", h);
        }
        if let Ok(src) = crate::vfs::read(&u.src_path) {
            h = fnv(&src, h);
        }
        for f in &u.features {
            h = fnv(f.as_bytes(), h);
        }
        let (kind, mode) = if u.run_script {
            ("custom-build", "run-custom-build")
        } else if compile.contains(&i) {
            ("custom-build", "build")
        } else if u.proc_macro {
            ("proc-macro", "build")
        } else {
            ("lib", "build")
        };
        let name = if kind == "custom-build" { "build-script-build".to_string() } else { u.name.clone() };
        let edition = u.edition.to_string();
        let feats: Vec<String> = u.features.iter().map(|f| q(f)).collect();
        units.push(format!(
            "{{\"pkg_id\":{},\"target\":{{\"kind\":[\"{}\"],\"name\":{},\"src_path\":{},\"edition\":\"{}\"}},\"profile\":{{\"opt_level\":\"3\"{}}},\"mode\":\"{}\",\"features\":[{}],\"dependencies\":[{}]}}",
            q(&format!("{}+file://{}#{}@{}", source(Some(u)), u.pkg.0, u.pkg.1, u.pkg.2)),
            kind,
            q(&name),
            q(&u.src_path),
            edition,
            checks_json(u.host_checks),
            mode,
            feats.join(","),
            deps_json(&u.deps)
        ));
    }
    if let Some(rewrite) = rewrite {
        h = fnv(rewrite.source.as_bytes(), h);
    } else if let Ok(src) = crate::vfs::read(&bs.src_path) {
        h = fnv(&src, h);
    }
    for f in &bs.features {
        h = fnv(f.as_bytes(), h);
    }
    // the script: a bin of its package
    let pkg_dir = manifest_dir_of(&bs.src_path);
    let sfeats: Vec<String> = bs.features.iter().map(|f| q(f)).collect();
    // the script's own checks: its compile unit's
    let script_compile = raw.iter().find(|u| u.src_path == bs.src_path && !u.run_script);
    let script_checks = checks_json(script_compile.and_then(|u| u.host_checks));
    let script_registry = script_compile.is_some_and(|u| u.registry);
    if script_registry {
        h = fnv(b"registry", h);
    }
    let script_unit = |src_path: &str| format!(
        "{{\"pkg_id\":{},\"target\":{{\"kind\":[\"bin\"],\"name\":\"build-script-build\",\"src_path\":{},\"edition\":\"{}\"}},\"profile\":{{\"opt_level\":\"3\"{}}},\"mode\":\"build\",\"features\":[{}],\"dependencies\":[{}]}}",
        q(&format!("{}+file://{}#build-script-build@0.0.0", source(script_compile), pkg_dir)),
        q(src_path),
        bs.edition,
        script_checks,
        sfeats.join(","),
        deps_json(&build_deps)
    );
    units.push(script_unit(&bs.src_path));
    let root = units.len() - 1;
    // the decision over the units written here, which are the units its run reads
    let confined = script_confined(seen.iter().map(|&i| &raw[i]).chain(script_compile));
    let folders = confined.then(|| script_folders(&pkg_dir, script_compile, target_dir));
    // Cargo rerun directives describe the script's execution inputs. Its
    // own compilation can also depend on modules and include files in any
    // build-dependency. Use the same source set for cache lookup and replay.
    // A rewritten root is self-contained by construction (no modules,
    // paths or includes). Its source above is exactly what the child sees.
    // The script's own package adds the files the script names, not its library's: an
    // edit of the library neither runs the script again nor moves its OUT_DIR, which is
    // part of the crate's identity. A script that does not name them all adds the package.
    let mut dirs = seen.iter().map(|&i| &raw[i]).filter(|u| u.path_source || u.registry)
        .map(|u| u.pkg.0.as_str()).filter(|d| !d.is_empty()).collect::<std::collections::BTreeSet<_>>();
    let own = (rewrite.is_none() && !pkg_dir.is_empty() && !dirs.contains(pkg_dir.as_str()))
        .then(|| crate::srchash::root_files(std::path::Path::new(&pkg_dir), std::path::Path::new(&bs.src_path)));
    if let Some(None) = own { dirs.insert(&pkg_dir); }
    let mut sources = Vec::new();
    for files in dirs.into_iter().map(|dir| crate::srchash::compiled_files(std::path::Path::new(dir)).into_iter().map(|(_, path)| path).collect())
        .chain(own.flatten()) {
        for path in files {
            let path = crate::vfs::normalize_path(&path.to_string_lossy());
            h = fnv(crate::dirs::anchored(&path).as_bytes(), h);
            if let Ok(bytes) = crate::vfs::read(&path) {
                h = fnv(&(bytes.len() as u64).to_le_bytes(), h);
                h = fnv(&bytes, h);
            }
            sources.push(path);
        }
    }
    let record = |excluded: &dyn Fn(&[String]) -> Vec<String>| match &folders {
        Some((read, out)) => {
            let list = |l: &[String]| l.iter().map(|p| q(p)).collect::<Vec<_>>().join(",");
            format!(",\"relax_script\":{{\"read\":[{}],\"excluded\":[{}],\"cwd\":{}}}", list(read), list(&excluded(out)), q(&pkg_dir))
        }
        None => String::new(),
    };
    // the workspace root its path units under it compile from (rustc_dir), written only when one
    // is: its path already names the root, so any other graph keeps its text and its key
    let under_root = !workspace_root.is_empty()
        && seen.iter().any(|&i| raw[i].path_source && std::path::Path::new(&raw[i].src_path).starts_with(workspace_root));
    let ws_record = if under_root { format!(",\"workspace_root\":{}", q(workspace_root)) } else { String::new() };
    let encode = |units: &[String], record: &str| format!("{{\"version\":1,\"units\":[{}],\"roots\":[{}]{}{}}}", units.join(","), root, record, ws_record);
    let raw_record = record(&<[String]>::to_vec);
    let mut json = encode(&units, &raw_record);
    // the run dir is the output's place, no input of it: the script's folders count by their anchors
    let keyed_record = record(&|out| {
        let mut out: Vec<String> = out.iter().map(|p| crate::dirs::anchored(p).into_owned()).collect();
        out.sort_unstable();
        out
    });
    // Hash the logical graph and the source the child actually compiles before
    // substituting the hash-derived path. Edges/aliases affect the rerun key too.
    h = fnv(encode(&units, &keyed_record).as_bytes(), h);
    if rewrite.is_some() {
        units[root] = script_unit(&format!("{}/build-scripts/{:016x}/build.rs", target_dir, h));
        json = encode(&units, &raw_record);
    }
    (json, h, ScriptFiles { folders, sources: sources.into() })
}

/// A confined script's folders (Q2's roots): (what it reads, what it never reaches). It reads its
/// package's source: a registry package's folder, a git package's repository (its store mount; a
/// checkout on disk: the package's folder), a path package's workspace. It never reaches the
/// run's folder (`run_dir`), the workspace's target folder, Relax's dir or the code a user's
/// checkouts share (`<relax home>/code`), however it spells them. OUT_DIR, which it writes, is its environment's (a shared workspace's moves after this).
/// A store's or a folder mount's path stays as this run names it: the script's run maps it
/// (relax-compiler sandbox/script.rs `roots_of`), so the checkouts of a shared workspace keep one
/// units file.
fn script_folders(pkg_dir: &str, script: Option<&RawUnit>, run_dir: &str) -> (Vec<String>, Vec<String>) {
    let read = match script {
        Some(u) if u.git => crate::vfs::store_root(pkg_dir).unwrap_or_else(|| pkg_dir.to_string()),
        Some(u) if u.registry => pkg_dir.to_string(),
        _ => crate::resolve::find_root(pkg_dir).unwrap_or_else(|_| pkg_dir.to_string()),
    };
    let mut excluded = vec![run_dir.to_string(), crate::dirs::relax_dir().display().to_string(), crate::gitstore::relax_home().join("code").display().to_string()];
    if let Ok(t) = crate::resolve::target_dir(pkg_dir) {
        excluded.push(t);
    }
    excluded.sort_unstable();
    excluded.dedup();
    (vec![read], excluded)
}

/// The forms of `rustc-link-arg`: a confined script passes none.
const LINK_ARGS: [&str; 8] = ["rustc-link-arg", "rustc-link-arg-bins", "rustc-link-arg-bin", "rustc-link-arg-tests", "rustc-link-arg-benches",
    "rustc-link-arg-examples", "rustc-link-arg-cdylib", "rustc-cdylib-link-arg"];

/// What a confined script's output asks of this run that reaches past the script's folders: each
/// such line once, with why. Its lines act here with the person's rights (the run loads the
/// libraries they name, sets their variables in this process, walks their paths), so each is held
/// to what the script itself reaches (`read`: its package's source, `excluded`: the folders inside
/// it never reaches, `out_dir`, which it writes):
/// - `rustc-link-search` (and `rustc-flags`' `-L`): a folder inside its folders. Relative paths
///   start in rustc's working directory (`link_base`).
/// - `rustc-link-lib` (and `-l`): a plain name of a kind the run loads (none, dylib, framework,
///   static); the run never finds it in the working folder (`Graph::link_libs`);
/// - no `rustc-link-arg`, in any of its forms;
/// - `rustc-env`: no name that steers this process or its tools (relax-base resolve.rs
///   `script_env_refused`);
/// - `rerun-if-changed`: a path inside its folders. Relative paths start in the package folder
///   (`pkg_dir`), and the rerun key's walk follows no links for them.
/// - `cargo::` lines cargo knows; the old syntax's other keys are metadata, as cargo reads them.
/// Its parent keeps none of an output that has any (run_one).
fn confined_output_refusals(stdout: &str, read: &[String], excluded: &[String], out_dir: &str, pkg_dir: &str, link_base: &str) -> Vec<String> {
    let folders = ScriptReach::new(read, excluded, out_dir);
    let mut refused: Vec<String> = Vec::new();
    for line in stdout.lines() {
        let line = line.trim_end_matches('\r');
        let (new, rest) = match line.strip_prefix("cargo::") {
            Some(r) => (true, r),
            None => match line.strip_prefix("cargo:") {
                Some(r) => (false, r),
                None => continue,
            },
        };
        let (key, value) = rest.split_once('=').unwrap_or((rest, ""));
        let why = match key {
            "rustc-link-search" => folders.link_search(value, link_base),
            "rustc-link-lib" => link_lib_refusal(value),
            "rustc-flags" => folders.rustc_flags(value, link_base),
            k if LINK_ARGS.contains(&k) => Some("a confined build script passes no link arguments".to_string()),
            "rustc-env" => match value.split_once('=') {
                Some((name, _)) if !name.is_empty() => crate::resolve::script_env_refused(name).then(|| format!("`{name}`: {}", crate::resolve::SCRIPT_ENV_PRINCIPLE)),
                _ => Some("it names no variable".to_string()),
            },
            "rerun-if-changed" => {
                let path = if std::path::Path::new(value).is_absolute() { value.to_string() } else { format!("{pkg_dir}/{value}") };
                folders.path(&path)
            }
            "rustc-cfg" | "rustc-check-cfg" | "rerun-if-env-changed" | "warning" | "error" | "metadata" => None,
            _ if new => Some("it is no instruction cargo knows".to_string()),
            _ => None,
        };
        if let Some(why) = why {
            let said = format!("`{line}`: {why}");
            if !refused.contains(&said) {
                refused.push(said);
            }
        }
    }
    refused
}

/// `rustc-link-lib=[KIND[:MODIFIERS]=]NAME[:RENAME]` of a confined script: Some(why) it is refused.
fn link_lib_refusal(value: &str) -> Option<String> {
    let (kind, name) = value.split_once('=').unwrap_or(("", value));
    let base = kind.split(':').next().unwrap_or(kind);
    if !["", "dylib", "framework", "static"].contains(&base) {
        return Some(format!("the link kind `{base}` is none a confined build script names (none, dylib, framework, static)"));
    }
    let (name, rename) = match name.split_once(':') {
        Some((n, r)) => (n, Some(r)),
        None => (name, None),
    };
    let plain = |n: &str| !n.is_empty() && !n.starts_with('.') && !n.contains("..") && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-+.".contains(&b));
    std::iter::once(name).chain(rename).find(|n| !plain(n)).map(|n| format!("`{n}` is no plain library name (letters, digits, `_ - + .`, no path)"))
}

/// A confined script's folders, each spelled every way this run may meet it (a folder mount's
/// virtual path and its disk folder), and, for a path on disk, as its links resolve
/// (`confined_output_refusals`).
struct ScriptReach {
    read: Vec<String>,
    excluded: Vec<String>,
    out_dir: Vec<String>,
}

impl ScriptReach {
    fn new(read: &[String], excluded: &[String], out_dir: &str) -> ScriptReach {
        let all = |l: &[String]| -> Vec<String> {
            let mut v: Vec<String> = Vec::new();
            for f in l {
                let disk = crate::vfs::on_disk(f).into_owned();
                let real = std::fs::canonicalize(&disk).ok().map(|c| c.to_string_lossy().into_owned());
                for s in [f.clone(), disk.clone(), crate::vfs::virtual_of(f).into_owned()].into_iter().chain(real) {
                    let s = crate::vfs::normalize_path(&s);
                    if !v.contains(&s) {
                        v.push(s);
                    }
                }
            }
            v
        };
        ScriptReach { read: all(read), excluded: all(excluded), out_dir: all(&[out_dir.to_string()]) }
    }

    /// Some(why) when the resolved `path` lies outside the script's folders, or
    /// inside one it never reaches; a path on disk is judged again as its links resolve.
    fn path(&self, path: &str) -> Option<String> {
        let p = crate::vfs::normalize_path(path);
        let mut spellings = vec![p.clone()];
        for s in [crate::vfs::on_disk(&p).into_owned(), crate::vfs::virtual_of(&p).into_owned()] {
            let s = crate::vfs::normalize_path(&s);
            if !spellings.contains(&s) {
                spellings.push(s);
            }
        }
        if let Some(why) = self.judge(&spellings) {
            return Some(why.to_string());
        }
        if crate::vfs::in_store(&p) {
            return None;
        }
        let real = std::fs::canonicalize(&*crate::vfs::on_disk(&p)).ok()?;
        self.judge(&[crate::vfs::normalize_path(&real.to_string_lossy())]).map(|why| format!("{why}, where its links lead"))
    }

    fn judge(&self, spellings: &[String]) -> Option<&'static str> {
        let within = |folders: &[String]| spellings.iter().any(|x| folders.iter().any(|f| crate::vfs::relative_path(x, f).is_some()));
        if within(&self.out_dir) {
            None
        } else if within(&self.excluded) {
            Some("it lies in a folder a confined build script never reaches (the run's, the target folder or Relax's)")
        } else if within(&self.read) {
            None
        } else {
            Some("it lies outside the script's folders (its package's source and OUT_DIR)")
        }
    }

    /// `rustc-link-search=[KIND=]PATH` (rustc's `-L`: a known kind before `=`, else the path).
    fn link_search(&self, value: &str, link_base: &str) -> Option<String> {
        let path = match value.split_once('=') {
            Some((kind, p)) if ["dependency", "crate", "native", "framework", "all"].contains(&kind) => p,
            _ => value,
        };
        self.path(&std::path::Path::new(link_base).join(path).to_string_lossy())
    }

    /// `rustc-flags`: `-l` and `-L` alone, as cargo takes them (a value joined or the next word).
    fn rustc_flags(&self, value: &str, link_base: &str) -> Option<String> {
        let mut words = value.split_whitespace();
        while let Some(w) = words.next() {
            let (flag, joined) = if w.starts_with("-l") || w.starts_with("-L") { w.split_at(2) } else { return Some(format!("`{w}`: only `-l` and `-L` are flags a build script gives")) };
            let v = if joined.is_empty() { words.next().unwrap_or("") } else { joined };
            let why = match (flag, v) {
                (_, "") => Some(format!("`{flag}` names nothing")),
                ("-l", v) => link_lib_refusal(v),
                (_, v) => self.link_search(v, link_base),
            };
            if why.is_some() {
                return why;
            }
        }
        None
    }
}

/// A unit's checks in a build script's unit graph (its `profile`), which the script's run builds
/// it with (resolve.rs GraphUnit `checks`): part of the rerun key, as the graph's text is.
fn checks_json(c: Option<crate::resolve::ProfileChecks>) -> String {
    c.map_or_else(String::new, |c| format!(",\"debug_assertions\":{},\"overflow_checks\":{}", c.debug_assertions, c.overflow_checks))
}

static SELF_EXE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// The CLI's cargo profile (`--profile <name>`, test_pkg.rs): the debug assertions and
/// overflow checks the program's crates build with, as cargo test builds them (relax issue 141),
/// and the package binaries its integration tests start (CARGO_BIN_EXE_<name>), which cargo builds
/// with the test (relax issue 207). None: a run, built as cargo's release profile leaves the code
/// (no checks).
static TEST_PROFILE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Sets [`test_profile`] (the run's `--profile <name>`), once.
pub fn set_test_profile(name: String) {
    let _ = TEST_PROFILE.set(name);
}

/// The run's cargo profile: `makepad test`'s, None for a plain run.
pub fn test_profile() -> Option<&'static str> {
    TEST_PROFILE.get().map(String::as_str)
}

/// The program a build script runs as: Relax running itself again. It is the loader
/// (dirs::loader_exe) unless the host names another one ([`set_self_exe`]): in an Android app this
/// process is `app_process64`, and Relax's own executable is the PIE the APK carries next to the
/// host library.
pub fn set_self_exe(exe: std::path::PathBuf) {
    let _ = SELF_EXE.set(crate::zone_alloc::kept_clone(&exe));
}

fn self_exe() -> std::io::Result<std::path::PathBuf> {
    match SELF_EXE.get() {
        Some(e) => Ok(e.clone()),
        None => crate::dirs::loader_exe(),
    }
}

/// (stdout of the script, OUT_DIR, script inputs and confinement). The script runs as a Relax program: this executable started
/// again on the script's units (script_units) -- no rustc, no script binary; Relax re-running
/// itself is the only process it starts. A script of a git run reads its package through the
/// VFS (RELAX_VFS / RELAX_WORKSPACE for the child), and writes only OUT_DIR (on disk).
#[allow(clippy::too_many_arguments)]
fn run_one(sess: &std::sync::Arc<crate::Session>, bs: &BuildScript, raw: &[RawUnit], cenv: &[(String, String)], dir: &str, link_bases: &[String], workspace_root: &str, pname: &str, ver: &str, name: &str, target_dir: &str, root: &BuildRoot, receipt: Option<&str>, build_units: Option<&str>, probe: bool) -> Option<(Result<String, String>, String, ScriptOrigin)> {
    if let Err(e) = crate::vfs::read(&bs.src_path) {
        return Some((Err(format!("{}: {}", bs.src_path, e)), String::new(), ScriptOrigin::Answer));
    }
    let rewrite = noop::rewrite(bs, raw);
    if sess.runtime.profile {
        if let Some(rewrite) = &rewrite {
            for (dep, function) in &rewrite.calls {
                eprintln!("relax build-script: {} runs without {}::{}() (inert)", pname, dep, function);
            }
        }
    }
    let (units, h, files) = script_units(bs, raw, rewrite.as_ref(), target_dir, workspace_root);
    let origin = files.origin();
    let folders = files.folders;
    let confined = folders.is_some();
    // a confined script's output acts here with the person's rights: held to its folders first,
    // from every folder a relative `-L` of it starts in (one per crate it configures)
    let refusals = |output: &str, out_dir: &str| match &folders {
        Some((read, excluded)) => {
            let mut refused: Vec<String> = Vec::new();
            for base in link_bases {
                for why in confined_output_refusals(output, read, excluded, out_dir, dir, base) {
                    if !refused.contains(&why) {
                        refused.push(why);
                    }
                }
            }
            refused
        }
        None => Vec::new(),
    };
    let mut fh = h;
    for f in &bs.features {
        fh = fnv(f.as_bytes(), fh);
    }
    let unit_dir = format!("{}/build-scripts/{:016x}", target_dir, h);
    let units_path = format!("{}/units.json", unit_dir);
    // a script's output is kept per key of its inputs (`script_build_dir`), and `base_dir` holds
    // the claim and what the script declared; a package of a shared workspace (vfs.rs SHARE) keys
    // its checkout's files by what they hold. Memoize content walks across the repeated `rerun_key`
    // probes in `place()` (declared vs standing output) for both shared and on-disk checkouts.
    let is_shared = crate::vfs::in_folder(dir);
    let content_memo = SharedContent::default();
    let base_dir = root.take(&format!("{}-{:016x}", name, fh));
    let mut out_dir = format!("{}/out", base_dir);
    {
        let _writing = path_lock(&units_path);
        let source_path = format!("{}/build.rs", unit_dir);
        // Publish the rewritten source before the units that point to it, using
        // the same path lock and atomic replacement as units.json.
        for (path, content) in rewrite.as_ref().map(|r| (source_path.as_str(), r.source.as_bytes()))
            .into_iter().chain(std::iter::once((units_path.as_str(), units.as_bytes()))) {
            if crate::vfs::read(path).ok().as_deref() != Some(content) {
                let _ = std::fs::create_dir_all(&unit_dir);
                let tmp = format!("{}.tmp{}-{}", path, std::process::id(), TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
                if std::fs::write(&tmp, content).and_then(|_| std::fs::rename(&tmp, path)).is_err() {
                    return Some((Err(format!("{}: cannot write", path)), out_dir, origin));
                }
            }
        }
    }
    let _ = std::fs::create_dir_all(&base_dir);
    let exe = match self_exe() {
        Ok(e) => e,
        Err(e) => return Some((Err(format!("this executable: {e}")), out_dir, origin)),
    };
    // nesting: a build-dependency's own script runs inside a script's run, and its
    // build-dependencies' scripts inside that, as deep as the graph goes (cargo refuses a cyclic
    // one). RELAX_SCRIPT_DEPTH marks a script's run; RELAX_SCRIPT_CHAIN names the
    // packages whose scripts are running, each as name@version (two versions of one package may
    // both sit in a chain). A package already in the chain is a script that runs itself again.
    let depth: u32 = std::env::var("RELAX_SCRIPT_DEPTH").ok().and_then(|d| d.parse().ok()).unwrap_or(0) + 1;
    let chain = std::env::var("RELAX_SCRIPT_CHAIN").unwrap_or_default();
    let me = format!("{pname}@{ver}");
    if chain.split('>').any(|p| p == me) {
        return Some((Err(format!("{}: the build script of `{}` runs again inside its own run (build-dependency cycle: {} -> {}); refused", bs.src_path, me, chain.replace('>', " -> "), me)), out_dir, origin));
    }
    let chain = if chain.is_empty() { me } else { format!("{chain}>{me}") };
    let mut cmd = std::process::Command::new(&exe);
    // a run of its own: nothing this run says of itself crosses; its folder's mount is set below,
    // and of this invocation's grants `--allow-c` is the script's too (the others are about this
    // run's modules)
    crate::progenv::scrub_run_facts(&mut cmd);
    cmd.arg("run");
    if sess.options.allow_c {
        cmd.arg("--allow-c");
    }
    cmd.args(["--quiet", "--silent", "--run-dir", target_dir, "--units", &units_path, "build-script-build"]);
    cmd.env("OUT_DIR", &out_dir)
        // Build scripts may test this to skip work only rustc needs.
        .env("RELAX_BUILD_SCRIPT", "1")
        .env("TARGET", target_triple(sess))
        .env("HOST", host_triple(sess))
        .envs(bs.profile.env())
        .envs(pkg_env(dir, pname, ver))
        // RUSTDOC too (the `built` crate requires it); nothing documents here
        .env("RUSTDOC", "rustdoc")
        .env("RELAX_AS_RUSTC", "build-script")
        .env("RELAX_SCRIPT_DEPTH", depth.to_string())
        .env("RELAX_SCRIPT_CHAIN", &chain)
        // the script is compiled and run for the machine (cargo: build scripts are host
        // artifacts); the target it builds for reaches it only as TARGET / CARGO_CFG_TARGET_*
        .env_remove("RELAX_CHECK_TARGET");
    for (k, v) in crate::cfg::CfgSet::host(sess, &[]).build_script_env() {
        cmd.env(k, v);
    }
    match crate::resolve::package_links(dir) {
        Some(l) => cmd.env("CARGO_MANIFEST_LINKS", l),
        None => cmd.env_remove("CARGO_MANIFEST_LINKS"),
    };
    // the native build's outputs for the native packages this script's build-dependencies reach
    // (run_build_scripts): named by its content, so the rerun key below changes exactly when they do
    match receipt {
        Some(r) => cmd.env(NATIVE_RECEIPT, r),
        None => cmd.env_remove(NATIVE_RECEIPT),
    };
    for (k, v) in cenv {
        cmd.env(k, v);
    }
    // Each concurrent script boots its own compiler, including nested build dependencies.
    // Split the parent's grant between them and key the script's visible job counts together.
    let jobs = (crate::unit_cache::worker_cores() / script_slots()).max(1);
    cmd.env("NUM_JOBS", jobs.to_string())
        .env("MAKEPAD_CPU_CORES", jobs.to_string())
        .env("RELAX_JOBS", jobs.min(sess.runtime.parse_jobs).max(1).to_string());
    // Both tools are the loader: RUSTC probes use its target model, CARGO metadata its resolver
    // and VFS (a virtual or shared workspace's manifests are not on the disk a cargo reads). Set
    // after the crate's environment, whose CARGO is the build's cargo (pkg_env). The runner
    // consumes `build-script` on entry, then marks tool calls.
    cmd.env("RUSTC", &exe).env("CARGO", &exe);
    if let Err(e) = set_unit_graph(&mut cmd, bs.wants_units, pname, build_units) {
        return Some((Err(e), out_dir, origin));
    }
    // and no compiler wrapper: a person's RUSTC_WRAPPER wraps their rustc for cargo, while a
    // script's RUSTC here is Relax, which answers its probes itself (a caching wrapper refuses
    // Relax as a compiler, and the script's probe failed through it)
    cmd.env_remove("RUSTC_WRAPPER").env_remove("RUSTC_WORKSPACE_WRAPPER");
    cmd.env("CARGO_ENCODED_RUSTFLAGS", "");
    for f in &bs.features {
        cmd.env(format!("CARGO_FEATURE_{}", f.to_uppercase().replace('-', "_")), "1");
    }
    // the package folder is the script's current folder (cargo runs scripts there); a virtual one
    // is handed over as the child's virtual workspace with the mount table
    if crate::vfs::is_virtual(dir) {
        cmd.env("RELAX_WORKSPACE", dir).env("RELAX_VFS", crate::vfs::mounts_text());
        if let Some(e) = std::env::var_os("RELAX_EDITS") {
            cmd.env("RELAX_EDITS", e);
        }
        if is_shared {
            // a shared workspace's package is a folder of the checkout too: the script's run is
            // told its mount is a checkout's, and starts in that folder, where the script's own
            // children run (they get no mount, progenv.rs; cargo runs a script in its package)
            if let Some(n) = std::env::var_os("RELAX_SHARE") {
                cmd.env("RELAX_SHARE", n);
            }
            cmd.current_dir(&*crate::vfs::on_disk(dir));
        }
    } else {
        // a package on disk (a registry crate of a store run): its folder is the current folder,
        // and no virtual workspace crosses (Relax's std resolves relative paths against
        // RELAX_WORKSPACE first: rustix's build.rs probed `src/backend/linux_raw/arch/x86_64.rs`
        // there, found nothing and chose its libc backend)
        cmd.current_dir(dir);
    }
    // cargo's `[env]` configuration, after every variable set above (cargo apply_env_config)
    for (k, v) in crate::crates::config_env() {
        if !cmd.get_envs().any(|(n, _)| n == k.as_str()) {
            cmd.env(k, v);
        }
    }
    // a confined script (`script_confined`: Policy::Sandboxed, a registry or git package among
    // its units) is given what is set above and nothing else of this environment: cargo's
    // variables for a script and cargo's `[env]`, no PATH, HOME, tokens or wrappers. Its run's
    // program reads those names and Relax's own (progenv SCRIPT_ENV); a `rerun-if-env-changed`
    // declaration grants nothing. The handed names are part of the rerun key below, so an output
    // of the script run as host code does not stand for a confined run and the other way round.
    // Its run reaches the folders its units file names and nothing else (relax-compiler
    // sandbox/script.rs).
    let given: Option<Vec<(String, String)>> = confined.then(|| {
        let set: Vec<(String, String)> = cmd.get_envs().filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned()))).collect();
        let names: crate::progenv::Own = cmd.get_envs().filter(|(_, v)| v.is_some()).map(|(k, _)| (k.as_encoded_bytes().to_vec(), None)).collect();
        cmd.env(std::str::from_utf8(crate::progenv::SCRIPT_ENV).unwrap(), unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(&crate::progenv::encode(&names)) });
        set
    });
    // cargo's rerun rules: the previous output stands while the script's units, the environment
    // it was given and its `rerun-if-changed` / `rerun-if-env-changed` inputs are unchanged (a
    // script that names none: no file of its package changed)
    let env_key = script_env_key(h, root.tool, cmd.get_envs(), &exe);
    // Ok: the output in `build_dir`, which stands; Err: why the script runs again
    let previous = |build_dir: &str| match (std::fs::read_to_string(format!("{}/output", build_dir)), std::fs::read_to_string(format!("{}/relax-rerun", build_dir))) {
        (Ok(old), Ok(key)) => {
            // (only a checked output is kept; checked again before it stands, and before the key's
            // walk takes its paths)
            if !refusals(&old, &format!("{}/out", build_dir)).is_empty() {
                return Err("its kept output reaches past its folders".to_string());
            }
            let marked = |mark: &str| std::path::Path::new(&format!("{}/{}", build_dir, mark)).is_file();
            let keyed = keyed_output(&old, marked(CHECKOUT_MARK), marked(PROGRAM_MARK), marked(RUN_DIR_MARK));
            let now = rerun_key(&keyed, dir, target_dir, &env_key, Some(&content_memo), given.as_deref()).unwrap_or_default();
            if now == key { Ok(old) } else { Err(rerun_reason(&key, &now, &std::fs::read_to_string(format!("{}/relax-rerun-env", build_dir)).unwrap_or_default(), &env_key)) }
        }
        _ => Err("no previous output".to_string()),
    };
    let declared_path = format!("{}/relax-declared", base_dir);
    // where this run's output is (its build dir, named in the pass's root before it is read), and
    // whether one stands there
    let place = || {
        let (at, standing) = script_build_dir(&base_dir, &std::fs::read_to_string(&declared_path).unwrap_or_default(),
            &|declared| rerun_key(declared, dir, target_dir, &env_key, Some(&content_memo), given.as_deref()).unwrap_or_default(), &previous);
        let at = root.take(script_dir_leaf(&at));
        // (a prune may have taken it before the root named it)
        let standing = standing.and_then(|old| if std::path::Path::new(&format!("{}/output", at)).is_file() { Ok(old) } else { Err("no previous output".to_string()) });
        (at, standing)
    };
    let (mut build_dir, mut standing) = place();
    if let Ok(old) = standing {
        if sess.runtime.profile { eprintln!("relax build-script: {} cached", pname); }
        return Some((Ok(old), format!("{}/out", build_dir), origin));
    }
    if probe { return None; }
    // One run at a time makes a reusable output. The claim covers all placements of this
    // script: a holder's new declarations may move a waiter to a different build dir.
    // The script slot (this process's) comes first: a run holding the claim and waiting for a slot
    // could wait on a slot whose script's nested run waits for this claim (a package that is
    // both a dependency here and a build-dependency of another script).
    let claim_path = format!("{}/relax-claim", base_dir);
    let acquired = acquire_claim(&claim_path, CLAIM_WAIT_BUDGET, || {
        // (a silent run's stderr is its program's: the line goes to the session log alone.) Every
        // wait is kept beside the claim (relax-claim-waits, the last 20), a check's too, which
        // keeps no session log. A wait on a sibling of the same `check -p`, whose serial run never
        // waits, is on stderr only with RELAX_PROFILE, as a script another run made is
        let line = format!("relax build-script: {} waits for its claim {}: {}", pname, claim_path, claim_holder(&claim_path));
        keep_noted(&format!("{}/relax-claim-waits", base_dir), &line);
        if !held_by_sibling(&claim_path, run_group().as_deref()) {
            crate::progress::say(&line);
        } else if sess.runtime.profile {
            eprintln!("{line}");
        } else {
            crate::progress::log(&line);
        }
    }, || {
        // A sibling can publish before our first try_lock, for example while
        // we wait for a script slot. Its declarations can change the placement.
        content_memo.borrow_mut().clear();
        (build_dir, standing) = place();
    });
    let why = match standing {
        Ok(old) => {
            if sess.runtime.profile { eprintln!("relax build-script: {} made by another run", pname); }
            return Some((Ok(old), format!("{}/out", build_dir), origin));
        }
        Err(why) => why,
    };
    let publish = matches!(acquired, ClaimAcquire::Claimed(..));
    match &acquired {
        ClaimAcquire::Claimed(_slot, claim) => {
            if let Some(f) = claim { name_claim(f); }
        }
        ClaimAcquire::Fallback(_slot, elapsed) => {
            build_dir = match own_script_dir(root, &build_dir) {
                Ok(own) => own,
                Err(e) => return Some((Err(format!("build script of {pname}: cannot reserve a private output directory: {e}")), out_dir, origin)),
            };
            let line = format!("relax build-script: {pname} claim {claim_path} still held after {elapsed:.2?} ({}); running in isolated OUT_DIR {build_dir}/out", claim_holder(&claim_path));
            keep_noted(&format!("{base_dir}/relax-claim-waits"), &line);
            if sess.runtime.profile { eprintln!("{line}"); } else { crate::progress::log(&line); }
        }
    }
    out_dir = format!("{}/out", build_dir);
    let _ = std::fs::create_dir_all(&out_dir);
    cmd.env("OUT_DIR", &out_dir);
    let output_path = format!("{}/output", build_dir);
    let key_path = format!("{}/relax-rerun", build_dir);
    let env_path = format!("{}/relax-rerun-env", build_dir);
    // an output stands with its key, written after it: a folder this run makes again holds none
    // until the run is done (a start whose inputs read the same never takes it half made)
    if publish {
        let _ = std::fs::remove_file(&key_path);
        note_rerun(&build_dir, &why);
    }
    if sess.runtime.profile { eprintln!("relax build-script: {} runs: {}", pname, why); }
    let started = std::time::Instant::now();
    let output = cmd.output();
    if sess.runtime.profile {
        eprintln!("relax build-script: {} executed {:.3} ms", pname, started.elapsed().as_secs_f64() * 1000.0);
    }
    Some(match output {
        Ok(o) if o.status.success() => {
            let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
            let refused = refusals(&stdout, &out_dir);
            if !refused.is_empty() {
                // nothing of it is kept, so it never stands
                if publish {
                    let _ = std::fs::remove_file(&key_path);
                    let _ = std::fs::remove_file(&output_path);
                }
                return Some((Err(format!("{}: the build script of `{}` ran confined and printed what a confined build script may not:\n  {}", bs.src_path, pname, refused.join("\n  "))), out_dir, origin));
            }
            let stdout = if is_shared { shared_output(&stdout) } else { stdout };
            if let Some(given) = &given {
                say_withheld(pname, &stdout, given);
            }
            if !publish {
                return Some((Ok(stdout), out_dir, origin));
            }
            // an output that names its checkout stands for that checkout alone (`names_checkout`),
            // one that names the program that ran it for that program alone (`names_program`), one
            // that names the run dir for that run dir alone (`names_run_dir`)
            let own = is_shared && names_checkout(&stdout, &out_dir);
            let program = names_program(&stdout, &out_dir, &exe);
            let run_dir = names_run_dir(&stdout, &out_dir, target_dir);
            for (named, mark, what) in [(own, CHECKOUT_MARK, crate::vfs::folder_disks().join("\n")), (program, PROGRAM_MARK, exe.to_string_lossy().into_owned()), (run_dir, RUN_DIR_MARK, target_dir.to_string())] {
                let mark = format!("{}/{}", build_dir, mark);
                if named {
                    let _ = std::fs::write(&mark, what);
                } else {
                    let _ = std::fs::remove_file(&mark);
                }
            }
            // Refresh the content memo after execution in case the script wrote into a watched path.
            content_memo.borrow_mut().clear();
            let keyed = keyed_output(&stdout, own, program, run_dir);
            if let Some(key) = rerun_key(&keyed, dir, target_dir, &env_key, Some(&content_memo), given.as_deref()) {
                let _ = std::fs::write(&output_path, &stdout);
                let _ = std::fs::write(&key_path, key);
                let _ = std::fs::write(&env_path, &env_key);
            } else {
                let _ = std::fs::remove_file(&key_path);
            }
            // what the script declared names the place of its next output (`script_build_dir`)
            let declared = declared_inputs(&keyed);
            if std::fs::read_to_string(&declared_path).ok().as_deref() != Some(declared.as_str()) {
                let _ = write_atomic_text(&declared_path, &declared);
            }
            (Ok(stdout), out_dir, origin)
        }
        Ok(o) => {
            let cause = script_error_cause(&String::from_utf8_lossy(&o.stderr));
            {
                #[cfg(unix)]
                let signal = {
                    use std::os::unix::process::ExitStatusExt;
                    o.status.signal()
                };
                #[cfg(not(unix))]
                let signal: Option<i32> = None;
                let how = match (o.status.code(), signal) {
                    (Some(c), _) => format!("exit {}", c),
                    (None, Some(sig)) => format!("killed by signal {}", sig),
                    _ => "exit -1".to_string(),
                };
                (Err(format!("{}: build script failed ({}): {}", bs.src_path, how, cause)), out_dir, origin)
            }
        }
        Err(e) => (Err(format!("{} (build script of {}): {}", exe.display(), name, e)), out_dir, origin),
    })
}

/// The variables confined scripts declared (`rerun-if-env-changed`) that this environment sets and
/// they were not given: each is said once per run.
static WITHHELD: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A confined script's output (`given`: what it was given, run_one): a variable it declares that
/// is set here and was withheld is said once, with the way to give it (cargo's `[env]`, the
/// person's own file); the script saw it unset and took its own default.
fn say_withheld(pname: &str, output: &str, given: &[(String, String)]) {
    for line in output.lines() {
        let Some(name) = line.strip_prefix("cargo::").or_else(|| line.strip_prefix("cargo:")).and_then(|r| r.strip_prefix("rerun-if-env-changed=")) else { continue };
        if given.iter().any(|(k, _)| k == name) || std::env::var_os(name).is_none() {
            continue;
        }
        let mut said = WITHHELD.lock().unwrap();
        if said.iter().any(|n| n == name) {
            continue;
        }
        said.push(name.to_string());
        drop(said);
        crate::progress::say(&format!(
            "relax build-script: {pname} reads {name}, which is set here: a confined build script is given cargo's variables and the `[env]` of .cargo/config.toml, not this environment; name {name} in `[env]` to give it"
        ));
    }
}

/// The cause a failing build script's stderr gives: the panic it printed (Relax's report lines
/// carry the message as "message"), else the first errors its compile reported, else the first
/// line that says it panicked or failed, else its last lines. A script that does not compile ends
/// with `error: could not compile ..: not started`, which names no cause: its diagnostics come
/// before it, in Relax's `path:line:col: E0308: ..` or rustc's `error[E0308]: ..` shape.
fn script_error_cause(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
    let is_error = |l: &str| match located_message(l) {
        Some(m) => !["warning", "note", "help"].iter().any(|k| m.starts_with(k)),
        None => l.starts_with("error[") || (l.starts_with("error:") && !l.starts_with("error: could not compile")),
    };
    let errors: Vec<&str> = lines.iter().copied().filter(|l| is_error(l)).take(3).collect();
    lines
        .iter()
        .find_map(|l| l.split("\"message\":\"").nth(1).and_then(|r| r.split("\",\"").next()))
        .map(|m| m.to_string())
        .or_else(|| (!errors.is_empty()).then(|| errors.join(" | ")))
        .or_else(|| lines.iter().find(|l| l.contains("panicked") || l.starts_with("error")).map(|l| l.to_string()))
        .unwrap_or_else(|| lines.iter().rev().take(3).rev().cloned().collect::<Vec<_>>().join(" | "))
}

/// The message of a `path:line:col: message` line (Relax's diagnostics), None for another line.
fn located_message(l: &str) -> Option<&str> {
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut from = 0;
    while let Some(i) = l[from..].find(": ") {
        let at = from + i;
        let mut head = l[..at].rsplitn(3, ':');
        if let (Some(col), Some(line), Some(path)) = (head.next(), head.next(), head.next()) {
            if number(col) && number(line) && !path.is_empty() {
                return Some(&l[at + 2..]);
            }
        }
        from = at + 2;
    }
    None
}

/// Why a stored rerun key no longer matches: the first differing line, and for the environment
/// line the variables that differ from the environment the script last ran with.
fn rerun_reason(stored: &str, now: &str, stored_env: &str, env_key: &str) -> String {
    let (sl, nl): (Vec<&str>, Vec<&str>) = (stored.lines().collect(), now.lines().collect());
    if sl.first() != nl.first() {
        let old: Vec<&str> = stored_env.lines().skip(1).collect();
        let new: Vec<&str> = env_key.lines().skip(1).collect();
        let mut d: Vec<String> = Vec::new();
        if stored_env.lines().next() != env_key.lines().next() {
            d.push("the script's units changed".to_string());
        }
        for l in &new {
            if !old.contains(l) { d.push(format!("+{}", l)); }
        }
        for l in &old {
            if !new.contains(l) { d.push(format!("-{}", l)); }
        }
        if stored_env.is_empty() { d.push("(no stored environment)".to_string()); }
        return format!("environment changed: {}", d.join(" "));
    }
    for (i, l) in nl.iter().enumerate() {
        if sl.get(i) != Some(l) {
            return format!("input changed: {} (was {})", l, sl.get(i).unwrap_or(&"-"));
        }
    }
    format!("input removed: {}", sl.get(nl.len()).unwrap_or(&"-"))
}

/// Appends `why` to <build dir>/relax-rerun-why, keeping the last 20 lines.
/// What a script's run is given that says how the run is shaped, not what the script reads: left
/// out of its rerun key. The mount's table and edits folder name where the sources are read, not
/// what they are; the nesting depth and chain say which script's run this one sits in, so a
/// package reached at the top and inside another script's run (a dependency here and a
/// build-dependency there) keeps one output (relax issue 69). No cargo script can read them.
/// The variable that hands a build script's child run its parent's native receipt.
pub const NATIVE_RECEIPT: &str = "RELAX_NATIVE_RECEIPT";
/// The variable that hands the package binaries an integration test starts (CARGO_BIN_EXE_<name>)
/// its run's native receipt (`Inherit::Binary`): set in the test's environment. Empty: none, the
/// binary builds its own natives. A binary whose test cleared it from its environment (or cleared
/// the whole environment) takes the receipt the test's run named beside its wrapper
/// (`bin_native`).
pub const BIN_NATIVE_RECEIPT: &str = "RELAX_BIN_NATIVE_RECEIPT";

/// Beside the CARGO_BIN_EXE_<bin> wrappers of the run dir `run_dir` (`--run-dir`): the file that
/// names the native receipt of the test run that last started `bin` (relax issue 157: a test's
/// cleared environment held none).
pub fn bin_native(run_dir: &std::path::Path, bin: &str) -> std::path::PathBuf {
    run_dir.join("relax-bin").join(format!("{bin}.native"))
}

const SCRIPT_RUN_SHAPE_VARS: [&str; 4] = ["RELAX_VFS", "RELAX_EDITS", "RELAX_SCRIPT_DEPTH", "RELAX_SCRIPT_CHAIN"];

fn note_rerun(build_dir: &str, why: &str) {
    keep_noted(&format!("{}/relax-rerun-why", build_dir), why);
}

/// `line` added to the note at `path` with its time and this run's pid, the last 20 kept.
fn keep_noted(path: &str, line: &str) {
    let mut lines: Vec<String> = std::fs::read_to_string(path).unwrap_or_default().lines().map(str::to_string).collect();
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    lines.push(format!("{} pid {} {}", t, std::process::id(), line));
    let skip = lines.len().saturating_sub(20);
    let _ = std::fs::write(path, lines[skip..].join("\n") + "\n");
}


/// The script's environment, the contents of each declared path and
/// the values of declared variables. A script naming neither depends on
/// its package. A restored mtime or a newer sibling cannot hide an edit.
/// A confined script's (`given`, run_one): a variable's value as the script was given it, unset
/// when it was not given.
/// A confined script's walks follow no links (its paths lie inside its folders,
/// `confined_output_refusals`; a link there could lead anywhere).
fn rerun_key(output: &str, pkg_dir: &str, target_dir: &str, env_key: &str, shared: Option<&SharedContent>, given: Option<&[(String, String)]>) -> Option<String> {
    let follow = given.is_none();
    let input = |path: &str, package: bool| {
        let identity = if package { crate::vfs::package_identity(path) } else { crate::vfs::identity(path) };
        if let Some(id) = identity { return id; }
        let bytes = shared_content(shared, path, package, follow).unwrap_or_else(||
            content(std::path::Path::new(&*crate::vfs::on_disk(path)), package, follow));
        format!("c{bytes:032x}")
    };
    let mut key = format!("{:016x}\n", fnv(env_key.as_bytes(), 0xcbf29ce484222325));
    let mut any = false;
    for line in output.lines() {
        if line == CHECKOUT_LINE {
            // (an output kept per checkout: this run's checkout, on disk)
            key.push_str(&format!("k {}\n", crate::vfs::folder_disks().join(" ")));
            continue;
        }
        if line == PROGRAM_LINE {
            // (an output kept per program: the path of the one that runs the script)
            key.push_str(&format!("x {}\n", self_exe().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default()));
            continue;
        }
        if line == RUN_DIR_LINE {
            // (an output kept per run dir: this run's)
            key.push_str(&format!("d {target_dir}\n"));
            continue;
        }
        let Some(rule) = rerun_directive(line) else { continue };
        any = true;
        match rule {
            Rerun::Path(p) => {
                let path = if std::path::Path::new(p).is_absolute() { p.to_string() } else { format!("{}/{}", pkg_dir, p) };
                key.push_str(&format!("f {} {}\n", input(&path, false), path));
            }
            Rerun::Environment(v) => {
                let value = match given {
                    Some(given) => given.iter().find(|(k, _)| k == v).map(|(_, x)| x.clone()),
                    None => std::env::var(v).ok(),
                };
                key.push_str(&format!("e {}={:?}\n", v, value));
            }
        }
    }
    if !any {
        // cargo: a script that names no inputs reruns when any file of its package changes
        key.push_str(&format!("p {} {}\n", input(pkg_dir, true), pkg_dir));
    }
    Some(key)
}

/// Memoized on-disk content hashes for one script probe pass, keyed by
/// `(normalized path, package folder flag, follow symlinks)`.
type SharedContent = std::cell::RefCell<std::collections::HashMap<(String, bool, bool), u128>>;

/// What a file holds, or a folder with everything below it (each entry's name and content; 0:
/// missing). `pkg`: a package's own folder, without its target directories and hidden entries
/// (`script_package_entry`). Links are followed, as cargo's walk of a rerun-if-changed folder follows
/// them; a folder that is its own ancestor (a link back up) ends there, so a loop ends. Not
/// `follow`: a link is its target's text (a confined script's, `rerun_key`).
fn content(p: &std::path::Path, pkg: bool, follow: bool) -> u128 {
    // (unix: device and inode; elsewhere the canonical path when a link/reparse point is present)
    fn identity(p: &std::path::Path, m: &std::fs::Metadata) -> (u64, u64, String) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let _ = p;
            (m.dev(), m.ino(), String::new())
        }
        #[cfg(not(unix))]
        {
            let _ = m;
            (0, 0, std::fs::canonicalize(p).map(|c| c.to_string_lossy().into_owned()).unwrap_or_default())
        }
    }
    #[cfg(windows)]
    fn is_reparse_point(p: &std::path::Path) -> bool {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        std::fs::symlink_metadata(p).is_ok_and(|sm| sm.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }
    #[cfg(not(windows))]
    fn is_reparse_point(_p: &std::path::Path) -> bool { true }

    fn walk(p: &std::path::Path, pkg: bool, follow: bool, depth: u32, ancestors: &mut Vec<(u64, u64, String)>) -> u128 {
        let Ok(m) = (if follow { std::fs::metadata(p) } else { std::fs::symlink_metadata(p) }) else { return 0 };
        let mut h = crate::sip::Sip128::new();
        if m.file_type().is_symlink() {
            h.str("link");
            h.str(&std::fs::read_link(p).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default());
            return h.finish128();
        }
        if !m.is_dir() {
            if !m.is_file() { return 0; }
            return crate::vfs::disk_file_identity(p, m.len()).unwrap_or_default();
        }
        // On Windows, a normal non-reparse child directory cannot close a symlink/junction cycle,
        // so skip the expensive `canonicalize` syscall unless this is the root or a reparse point.
        let track_ancestor = follow && (!cfg!(windows) || depth == 0 || is_reparse_point(p));
        let pushed = if track_ancestor {
            let id = identity(p, &m);
            h.str("folder");
            if ancestors.contains(&id) {
                h.str("ancestor");
                return h.finish128();
            }
            ancestors.push(id);
            true
        } else {
            h.str("folder");
            false
        };
        let mut names: Vec<std::ffi::OsString> = std::fs::read_dir(p)
            .map(|rd| rd.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        names.sort_unstable();
        if pkg {
            names.retain(|n| script_package_entry(&n.to_string_lossy()));
        }
        let workers = if depth == 0 && names.len() >= 4 { crate::unit_cache::frontend_workers().min(names.len()) } else { 1 };
        if workers > 1 {
            let next = std::sync::atomic::AtomicUsize::new(0);
            let results: Vec<std::sync::Mutex<u128>> = (0..names.len()).map(|_| std::sync::Mutex::new(0)).collect();
            let base_ancestors = ancestors.as_slice();
            std::thread::scope(|scope| {
                let (names, next, results) = (&names, &next, &results);
                for _ in 0..workers {
                    scope.spawn(move || {
                        let mut local_ancestors = base_ancestors.to_vec();
                        loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(n) = names.get(i) else { break };
                            let v = walk(&p.join(n), false, follow, depth + 1, &mut local_ancestors);
                            *results[i].lock().unwrap() = v;
                        }
                    });
                }
            });
            for (n, cell) in names.iter().zip(results) {
                h.str(&n.to_string_lossy());
                h.u128(cell.into_inner().unwrap());
            }
        } else {
            for n in names {
                h.str(&n.to_string_lossy());
                h.u128(walk(&p.join(&n), false, follow, depth + 1, ancestors));
            }
        }
        if pushed {
            ancestors.pop();
        }
        h.finish128()
    }
    walk(p, pkg, follow, 0, &mut Vec::new())
}

/// Memoized content lookup for `rerun_key`. Caches both shared-workspace paths and on-disk paths
/// across the repeated probes within one script check.
fn shared_content(shared: Option<&SharedContent>, path: &str, pkg: bool, follow: bool) -> Option<u128> {
    let shared = shared?;
    let at = (crate::vfs::normalize_path(path), pkg, follow);
    if let Some(c) = shared.borrow().get(&at) {
        return Some(*c);
    }
    let c = content(std::path::Path::new(&*crate::vfs::on_disk(&at.0)), pkg, follow);
    shared.borrow_mut().insert(at, c);
    Some(c)
}

/// The first line of a rerun key's text (and of `declared`) for a script output kept per checkout
/// (`names_checkout`): its key holds the checkout's folder on disk. `CHECKOUT_MARK`, beside such
/// an output, says so.
const CHECKOUT_LINE: &str = "relax:per-checkout";
const CHECKOUT_MARK: &str = "relax-checkout";

/// The same for an output kept per program (`names_program`): its key holds the path of the
/// program that runs the script. `PROGRAM_MARK`, beside such an output, says so.
const PROGRAM_LINE: &str = "relax:per-program";
const PROGRAM_MARK: &str = "relax-program";

/// The same for an output kept per run dir (`names_run_dir`): its key holds the run dir.
/// `RUN_DIR_MARK`, beside such an output, says so.
const RUN_DIR_LINE: &str = "relax:per-run-dir";
const RUN_DIR_MARK: &str = "relax-run-dir";

/// A script's output as its key reads it: the lines of the marks it carries first.
fn keyed_output(output: &str, per_checkout: bool, per_program: bool, per_run_dir: bool) -> String {
    let mut keyed = String::new();
    for (on, line) in [(per_checkout, CHECKOUT_LINE), (per_program, PROGRAM_LINE), (per_run_dir, RUN_DIR_LINE)] {
        if on {
            keyed.push_str(line);
            keyed.push('\n');
        }
    }
    keyed.push_str(output);
    keyed
}

/// Whether a script's output names the program that ran it (`exe`, its RUSTC and CARGO): its
/// stdout or a file it left in its OUT_DIR holds that program's path (a script that records
/// `$RUSTC`). Its key is the program's identity, not its path (`script_env_key`), so such an
/// output stands for that path alone, else another copy of the program took the first one's path.
fn names_program(stdout: &str, out_dir: &str, exe: &std::path::Path) -> bool {
    let mut paths = vec![exe.to_string_lossy().into_owned()];
    if let Ok(c) = std::fs::canonicalize(exe) {
        paths.push(c.to_string_lossy().into_owned());
    }
    paths.dedup();
    paths.iter().any(|p| stdout.contains(p.as_str())) || folder_mentions(std::path::Path::new(out_dir), &paths)
}

/// Whether a script's output names the run dir it was made in (`run_dir`, OUT_DIR's own among its
/// paths), in any spelling: links resolved, `/` for `\`, or `\` escaped in a literal. Its stdout
/// or a file in its OUT_DIR does. Its key anchors that folder (`script_units`),
/// so such an output stands there alone, else a copy of the run dir took the first one's paths.
fn names_run_dir(stdout: &str, out_dir: &str, run_dir: &str) -> bool {
    let mut paths = vec![run_dir.to_string()];
    if let Ok(c) = std::fs::canonicalize(run_dir) {
        let c = c.to_string_lossy();
        paths.extend([c.strip_prefix(r"\\?\").unwrap_or(&c).to_string(), c.to_string()]);
    }
    for p in paths.clone() {
        paths.push(crate::vfs::normalize_path(&p));
        if p.contains('\\') { paths.extend([p.replace('\\', "/"), p.replace('\\', "\\\\")]); }
    }
    paths.retain(|p| !p.is_empty());
    paths.sort_unstable();
    paths.dedup();
    paths.iter().any(|p| stdout.contains(p.as_str())) || folder_mentions(std::path::Path::new(out_dir), &paths)
}

/// A script run's environment as its rerun key holds it: the hash of its units, what runs it
/// (`tool`, run_build_scripts) and the variables it is given. Left out: the variables that only
/// shape the run (SCRIPT_RUN_SHAPE_VARS), a receipt it is not given, OUT_DIR (the key names the
/// output's folder, `script_build_dir`), and RUSTC and CARGO while they name the program that runs
/// it (`exe`): where that program lies is no input of the script, what it is (`tool`) is. Two
/// copies of one Relax find each other's outputs; a Relax that compiles the script or answers its
/// RUSTC otherwise keeps its own beside them.
fn script_env_key<'a>(h: u64, tool: u128, envs: impl Iterator<Item = (&'a std::ffi::OsStr, Option<&'a std::ffi::OsStr>)>, exe: &std::path::Path) -> String {
    let mut key = format!("{:016x}\ntool={:032x}", h, tool);
    for (k, v) in envs {
        let the_program = (k == "RUSTC" || k == "CARGO") && v == Some(exe.as_os_str());
        if SCRIPT_RUN_SHAPE_VARS.iter().any(|s| k == *s) || (k == NATIVE_RECEIPT && v.is_none()) || k == "OUT_DIR" || the_program {
            continue;
        }
        key.push_str(&format!("\n{}={}", k.to_string_lossy(), v.map(|v| v.to_string_lossy().into_owned()).unwrap_or_default()));
    }
    key
}

/// Whether a shared workspace's script output (vfs.rs SHARE) is its checkout's own: its stdout
/// (rerun-if-changed paths already the mount's) or a file it left in its OUT_DIR names the
/// checkout's folder on disk (a `rustc-env` of the source root, generated code holding its paths),
/// or it declares an input in the repository's git metadata (`rerun-if-changed=.git/HEAD`: the
/// same text in every clone, while the commit and the files are each checkout's). Cargo never
/// shares an OUT_DIR between checkouts; such an output stands for its own checkout alone, else
/// another checkout's run took the first one's paths and commit (relax review B-M8).
fn names_checkout(stdout: &str, out_dir: &str) -> bool {
    // each folder as mounted and as the script's current folder gives it (links resolved: a temp
    // folder under /var is /private/var on macOS)
    let mut disks = crate::vfs::folder_disks();
    for d in disks.clone() {
        if let Ok(c) = std::fs::canonicalize(&d) {
            disks.push(crate::vfs::normalize_path(&c.to_string_lossy()));
        }
    }
    disks.sort_unstable();
    disks.dedup();
    if disks.iter().any(|d| stdout.contains(d.as_str())) {
        return true;
    }
    let git = stdout.lines().filter_map(|l| l.strip_prefix("cargo::").or_else(|| l.strip_prefix("cargo:"))?.strip_prefix("rerun-if-changed="))
        .any(|p| p.split(['/', '\\']).any(|c| c == ".git"));
    git || (!disks.is_empty() && folder_mentions(std::path::Path::new(out_dir), &disks))
}

/// Whether a file under `dir` (links not followed) holds one of `needles`.
fn folder_mentions(dir: &std::path::Path, needles: &[String]) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return false };
    for e in entries.flatten() {
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() {
            if folder_mentions(&e.path(), needles) {
                return true;
            }
        } else if t.is_file() {
            let Ok(bytes) = std::fs::read(e.path()) else { continue };
            if needles.iter().any(|n| holds(&bytes, n.as_bytes())) {
                return true;
            }
        }
    }
    false
}

/// Whether `hay` holds `needle` (a scan for its first byte, then a compare).
fn holds(hay: &[u8], needle: &[u8]) -> bool {
    let Some((&first, _)) = needle.split_first() else { return true };
    let mut at = 0;
    while at + needle.len() <= hay.len() {
        match hay[at..hay.len() - needle.len() + 1].iter().position(|&b| b == first) {
            Some(i) => {
                if &hay[at + i..at + i + needle.len()] == needle {
                    return true;
                }
                at += i + 1;
            }
            None => return false,
        }
    }
    false
}

/// A shared workspace's script output as it is kept and keyed (vfs.rs SHARE): each
/// `rerun-if-changed` path the script gave under its checkout on disk (its current folder) as the
/// folder mount's (`vfs::virtual_of`), so the run of another checkout evaluates its own file there,
/// not the first checkout's.
fn shared_output(output: &str) -> String {
    let mut out = String::with_capacity(output.len());
    for piece in output.split_inclusive('\n') {
        let line = piece.trim_end_matches(['\n', '\r']);
        let mapped = ["cargo::", "cargo:"].iter().find_map(|prefix| {
            let p = line.strip_prefix(prefix)?.strip_prefix("rerun-if-changed=")?;
            Some(format!("{prefix}rerun-if-changed={}", crate::vfs::virtual_of(p)))
        });
        out.push_str(mapped.as_deref().unwrap_or(line));
        out.push_str(&piece[line.len()..]);
    }
    out
}

/// The inputs a script's output declares (its `rerun-if` lines, sorted, once each).
fn declared_inputs(output: &str) -> String {
    let mut lines: Vec<&str> = output.lines().filter(|l| {
        if *l == CHECKOUT_LINE || *l == PROGRAM_LINE || *l == RUN_DIR_LINE {
            return true;
        }
        let rest = l.strip_prefix("cargo::").or_else(|| l.strip_prefix("cargo:")).unwrap_or("");
        rest.starts_with("rerun-if-changed=") || rest.starts_with("rerun-if-env-changed=")
    }).collect();
    lines.sort_unstable();
    lines.dedup();
    lines.join("\n")
}

/// Where a script's output is, and whether one stands there (`previous`: the output of a build
/// dir, or why it does not stand). The runs of one run dir share its build dirs: the checkouts of
/// one repository (vfs.rs SHARE), and the Relax builds run on one project. With one output per
/// package, a run whose inputs differ (another checkout's files, another Relax: `script_env_key`)
/// ran the script into the folder another run was reading, and each made it again after the
/// other: every switch between a release and a dev build ran its scripts again. So an output is
/// kept per key of its inputs, in `<base_dir>-<hash>`: the hash of the rerun key (`key_of`) that
/// `declared`, the inputs the script's last output named, gives for this run now (none yet: the
/// package's files, cargo's rule for a script that names none).
/// An output made before its script's inputs were known, or one whose script names other inputs
/// from run to run, has another name: when the named one does not stand, any output of this
/// script that does is taken. The build prune (`prune_build`) keeps what the roots name.
/// The directory name at the end of a build-dir path, handling both Unix `/` and Windows `\` separators.
fn script_dir_leaf(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or_default()
}

fn script_build_dir(base_dir: &str, declared: &str, key_of: &dyn Fn(&str) -> String, previous: &dyn Fn(&str) -> Result<String, String>) -> (String, Result<String, String>) {
    let named = format!("{}-{:016x}", base_dir, crate::sip::hash_bytes(key_of(declared).as_bytes()) as u64);
    let why = match previous(&named) {
        Ok(old) => return (named, Ok(old)),
        Err(why) => why,
    };
    let Some(sep_at) = base_dir.rfind(['/', '\\']) else { return (named, Err(why)) };
    let (parent, sep, name) = (&base_dir[..sep_at], &base_dir[sep_at..sep_at + 1], &base_dir[sep_at + 1..]);
    let read_parent = if parent.is_empty() || parent.ends_with(':') { format!("{parent}{sep}") } else { parent.to_string() };
    let prefix = format!("{name}-");
    let mut others: Vec<String> = std::fs::read_dir(&read_parent)
        .map(|rd| rd.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.starts_with(&prefix)).collect())
        .unwrap_or_default();
    others.sort_unstable();
    for other in others {
        let at = format!("{parent}{sep}{other}");
        if at == named {
            continue;
        }
        if let Ok(old) = previous(&at) {
            return (at, Ok(old));
        }
    }
    (named, Err(why))
}

/// The build dirs one script pass uses (`<run dir>/build/<name>`): named in the pass's root,
/// `build/roots/<slot>`, before each is used, and use-locked for the life of the process. Its slot:
/// the checkout on disk, what the pass is for (the build script chain it runs in, the target, a
/// check, the root package) and what runs its scripts (`tool`), never content, so a pass of the
/// same selection replaces its root, and one of another Relax keeps the outputs of this one.
/// The root's text: the checkout's folder on disk, then the build dirs' names. `prune_build`
/// (cache.rs prune_root) removes the build dirs no root names, and a root no pass refreshed for
/// ROOT_UNUSED (a Relax no longer run here).
pub struct BuildRoot {
    build: std::path::PathBuf,
    path: std::path::PathBuf,
    head: String,
    /// (what the root file says now, the names this pass took)
    names: Mutex<(Vec<String>, Vec<String>)>,
    /// what runs this pass's scripts (run_build_scripts `tool`)
    tool: u128,
}

/// A build root no pass refreshed for this long goes (`prune_build`), and with it the outputs
/// only it named: what costs that Relax, run here again, is its scripts' runs, never a failure.
const ROOT_UNUSED: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);
/// A pass refreshes a root it leaves unchanged once it is this old (a warm pass writes nothing else).
const ROOT_REFRESH: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// The use locks this process holds (shared locks on `<build dir>/relax-use`), kept for its life.
static USE_LOCKS: Mutex<Vec<(std::path::PathBuf, std::fs::File)>> = Mutex::new(Vec::new());

/// Whether open file `f` is the file at `path` now (not one removed and replaced). Windows does
/// not remove a file another holds open, so there it always is.
fn is_file_at(f: &std::fs::File, path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        f.metadata().ok().zip(std::fs::metadata(path).ok()).is_some_and(|(a, b)| a.dev() == b.dev() && a.ino() == b.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = (f, path);
        true
    }
}

fn build_lock(build: &std::path::Path, wait: bool) -> Option<std::fs::File> {
    let f = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(build.join("lock")).ok()?;
    let locked = if wait { f.lock().is_ok() } else { f.try_lock().is_ok() };
    locked.then_some(f)
}

impl BuildRoot {
    pub fn new(sess: &std::sync::Arc<crate::Session>, g: &Graph, target_dir: &str, check_only: bool, tool: u128) -> BuildRoot {
        let checkout = crate::vfs::on_disk(&crate::dirs::workspace_dir()).into_owned();
        let chain = std::env::var("RELAX_SCRIPT_CHAIN").unwrap_or_default();
        let subject = g.pkg.get(g.root).map(|(d, n, v)| format!("{}\t{n}@{v}", crate::dirs::anchored(d))).unwrap_or_default();
        let tool_id = format!("{tool:032x}");
        let what = [chain.as_str(), target_triple(sess), if check_only { "check" } else { "run" }, subject.as_str(), tool_id.as_str()];
        BuildRoot { tool, ..BuildRoot::at(std::path::Path::new(target_dir).join("build"), checkout, &what) }
    }

    /// The root of a pass in `build` of the checkout `checkout` (on disk) for `what`.
    fn at(build: std::path::PathBuf, checkout: String, what: &[&str]) -> BuildRoot {
        let mut slot = crate::sip::Sip128::new();
        slot.str("build-root-v1");
        slot.str(&checkout);
        for part in what {
            slot.str(part);
        }
        let path = build.join("roots").join(format!("{:032x}", slot.finish128()));
        let now: Vec<String> = std::fs::read_to_string(&path).unwrap_or_default().lines().skip(1).map(str::to_string).collect();
        BuildRoot { build, path, head: checkout, names: Mutex::new((now, Vec::new())), tool: 0 }
    }

    fn text(&self, names: &[String]) -> String {
        let mut text = format!("{}\n", self.head);
        for n in names {
            text.push_str(n);
            text.push('\n');
        }
        text
    }

    fn write(&self, names: &[String]) {
        let text = self.text(names);
        if std::fs::read_to_string(&self.path).is_ok_and(|t| t == text) {
            return;
        }
        let Some(roots) = self.path.parent() else { return };
        let _ = std::fs::create_dir_all(roots);
        let Some(_lock) = build_lock(&self.build, true) else { return };
        let tmp = roots.join(format!(".{}.{}", self.path.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
        let _ = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &self.path));
    }

    /// The build dir `name` for this pass: named in the root first (written only when the root
    /// does not name it yet: a warm pass writes nothing), made, and use-locked. Its full path.
    pub fn take(&self, name: &str) -> String {
        let dir = self.build.join(name);
        {
            let mut names = self.names.lock().unwrap();
            if !names.1.iter().any(|n| n == name) {
                names.1.push(name.to_string());
            }
            if !names.0.iter().any(|n| n == name) {
                names.0.push(name.to_string());
                self.write(&names.0);
            }
        }
        let _ = std::fs::create_dir_all(&dir);
        let use_file = dir.join("relax-use");
        let mut locks = USE_LOCKS.lock().unwrap();
        // a lock on a file no longer at its path holds nothing: the dir was removed outside the
        // prune and made again (a test run again in one process, a clean), so the new file is locked
        locks.retain(|(p, f)| *p != dir || is_file_at(f, &use_file));
        if !locks.iter().any(|(p, _)| *p == dir) {
            if let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&use_file) {
                let _ = f.lock_shared();
                crate::zone_alloc::kept_with(|| locks.push((dir.clone(), f)));
            }
        }
        dir.to_string_lossy().into_owned()
    }

    /// The pass is over: its root names exactly what it took, and is fresh (`ROOT_UNUSED`).
    pub fn finish(&self) {
        let mut names = self.names.lock().unwrap();
        names.1.sort_unstable();
        names.0 = names.1.clone();
        self.write(&names.0);
        if let Ok(f) = std::fs::File::options().write(true).open(&self.path) {
            if f.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age > ROOT_REFRESH)) {
                let _ = f.set_modified(std::time::SystemTime::now());
            }
        }
    }
}

/// Keeps `build/` to what the roots name (`BuildRoot`): every other build dir goes, unless a run
/// holds its use lock or it changed since `since` (a Relax build without roots may be writing it),
/// and so does the root of a checkout that is gone, and one no pass refreshed for ROOT_UNUSED
/// (said once per prune that drops any). A base dir (`<name>-<16 hex>`, the claim and
/// what its script declared) stays while a dir of it (`<base>-<16 hex>`) does. Under the build
/// lock, taken only if free (else the next start prunes), or with `wait` once it is (a child being
/// spawned may hold it a moment after its holder let go, native.rs `prune`): what goes is moved
/// to `build/trash` there and deleted after it. Returns how many dirs went.
pub fn prune_build(build: &std::path::Path, since: std::time::SystemTime, wait: bool) -> usize {
    if !build.is_dir() {
        return 0;
    }
    let recent = |p: &std::path::Path| [p.to_path_buf(), p.join("out")].iter().any(|p| std::fs::symlink_metadata(p).and_then(|m| m.modified()).is_ok_and(|t| t >= since));
    let trash = build.join("trash");
    let mut gone = 0;
    {
        let Some(_lock) = build_lock(build, wait) else { return 0 };
        let mut named: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut dropped = 0;
        for e in std::fs::read_dir(build.join("roots")).into_iter().flatten().flatten() {
            let p = e.path();
            // (`.<slot>.<pid>`: a root being written, or what a writer that ended midway left)
            if e.file_name().to_string_lossy().starts_with('.') {
                if !recent(&p) {
                    let _ = std::fs::remove_file(&p);
                }
                continue;
            }
            let unused = std::fs::metadata(&p).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age > ROOT_UNUSED));
            if unused {
                if std::fs::remove_file(&p).is_ok() {
                    dropped += 1;
                }
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap_or_default();
            let mut lines = text.lines();
            match lines.next() {
                Some(checkout) if std::path::Path::new(checkout).is_dir() => named.extend(lines.map(str::to_string)),
                // a checkout that is gone
                _ => { let _ = std::fs::remove_file(&p); }
            }
        }
        if dropped > 0 {
            crate::progress::say(&format!("relax build: {dropped} build-script root(s) in {} no run refreshed for {} days dropped: the outputs only they named go, and a Relax that needs them again runs those scripts again",
                build.display(), ROOT_UNUSED.as_secs() / 86400));
        }
        let mut doomed: Vec<String> = Vec::new();
        let names: Vec<String> = std::fs::read_dir(build).into_iter().flatten().flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| !matches!(n.as_str(), "roots" | "trash") && !n.starts_with('.'))
            .collect();
        for name in &names {
            let p = build.join(name);
            if named.contains(name) || recent(&p) {
                continue;
            }
            // a run holds it (its use lock: shared while the run lives)
            let held = std::fs::OpenOptions::new().read(true).write(true).open(p.join("relax-use")).is_ok_and(|f| f.try_lock().is_err());
            if !held {
                doomed.push(name.clone());
            }
        }
        // a base dir stays while one of its outputs does
        let staying: Vec<&String> = names.iter().filter(|n| !doomed.contains(n)).collect();
        doomed.retain(|base| !staying.iter().any(|n| n.len() == base.len() + 17 && n.starts_with(base.as_str()) && n.as_bytes()[base.len()] == b'-'));
        if !doomed.is_empty() && std::fs::create_dir_all(&trash).is_ok() {
            for name in &doomed {
                if std::fs::rename(build.join(name), trash.join(format!("{name}.{}", std::process::id()))).is_ok() {
                    gone += 1;
                }
            }
        }
    }
    // (what a prune that ended midway left there goes too)
    if trash.is_dir() {
        let _ = std::fs::remove_dir_all(&trash);
    }
    gone
}

/// The implicit rerun rule filters direct children of the package root only.
pub fn script_package_entry(name: &str) -> bool {
    !name.starts_with("target") && !name.starts_with('.')
}

/// Each script starts a Relax process and boots std on multiple threads.
fn script_slots() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| (crate::unit_cache::worker_cores() / 2).max(1))
}

static SCRIPT_RUNNING: Mutex<usize> = Mutex::new(0);
static SCRIPT_FREE: relax_session::sync::Condvar = relax_session::sync::Condvar::new();

struct ScriptSlot;
impl Drop for ScriptSlot {
    fn drop(&mut self) {
        *SCRIPT_RUNNING.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        SCRIPT_FREE.notify_one();
    }
}

fn script_slot() -> ScriptSlot {
    // RAM affects admission, never the environment (and rerun key) a script sees.
    loop {
        let slots = script_slots().min(crate::unit_cache::check_workers());
        let mut n = SCRIPT_RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        if *n < slots {
            *n += 1;
            return ScriptSlot;
        }
        drop(crate::pool::wait(&SCRIPT_FREE, &SCRIPT_RUNNING, n).unwrap_or_else(|e| e.into_inner()));
    }
}

/// Claim-polling budget. Taking a process-local script slot can itself wait.
const CLAIM_WAIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(4);
const CLAIM_POLL_MIN: std::time::Duration = std::time::Duration::from_millis(50);
const CLAIM_POLL_MAX: std::time::Duration = std::time::Duration::from_millis(200);

enum ClaimAcquire {
    Claimed(ScriptSlot, Option<std::fs::File>),
    Fallback(ScriptSlot, std::time::Duration),
}

/// Takes a slot before trying the claim, and releases the slot between attempts.
/// Recheck the output under the claim, even on an uncontended acquisition.
fn acquire_claim(claim_path: &str, budget: std::time::Duration, on_first_wait: impl FnOnce(), recheck: impl FnOnce()) -> ClaimAcquire {
    let start = std::time::Instant::now();
    let mut delay = CLAIM_POLL_MIN;
    let mut on_first_wait = Some(on_first_wait);
    let Ok(claim) = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(claim_path) else {
        return ClaimAcquire::Claimed(script_slot(), None);
    };
    loop {
        let slot = script_slot();
        if claim.try_lock().is_ok() {
            recheck();
            return ClaimAcquire::Claimed(slot, Some(claim));
        }
        drop(slot);
        if let Some(note) = on_first_wait.take() { note(); }
        let remaining = budget.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return ClaimAcquire::Fallback(script_slot(), start.elapsed());
        }
        std::thread::sleep(delay.min(remaining));
        delay = (delay * 2).min(CLAIM_POLL_MAX);
    }
}

/// Reserve before registering: a recycled pid can have left an output under the same name.
/// Exit releases its use lock. A later prune can reclaim an old dir once no root names it
/// and no process holds it.
fn own_script_dir(root: &BuildRoot, build_dir: &str) -> std::io::Result<String> {
    let leaf = std::path::Path::new(build_dir).file_name().and_then(|n| n.to_str()).unwrap_or("script");
    loop {
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("{leaf}-own-{}-{seq}", std::process::id());
        match std::fs::create_dir(root.build.join(&name)) {
            Ok(()) => return Ok(root.take(&name)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

fn write_atomic_text(path: impl AsRef<std::path::Path>, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let path = path.as_ref();
    loop {
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(format!(".tmp-{}-{seq}", std::process::id()));
        let mut file = match std::fs::File::create_new(&tmp) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let written = file.write_all(text.as_bytes());
        drop(file);
        let result = written.and_then(|()| std::fs::rename(&tmp, path));
        if result.is_err() { let _ = std::fs::remove_file(&tmp); }
        return result;
    }
}

/// Writes an answer's OUT_DIR file. One that already reads so keeps its stamp, which decides what
/// is parsed again.
pub fn write_answer_file(path: &std::path::Path, text: &str) -> Result<(), String> {
    if std::fs::read_to_string(path).ok().as_deref() == Some(text) { return Ok(()); }
    path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| write_atomic_text(path, text))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// A lock per output path, held while that file is written.
fn path_lock(path: &str) -> relax_session::sync::MutexGuard<'static, ()> {
    static LOCKS: Mutex<Vec<(String, &'static Mutex<()>)>> = Mutex::new(Vec::new());
    let m: &'static Mutex<()> = {
        // leaked locks and their table live for the process: the program's heap
        let _k = crate::zone_alloc::kept();
        let mut t = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        match t.iter().find(|e| e.0 == path) {
            Some(e) => e.1,
            None => {
                let m: &'static Mutex<()> = Box::leak(Box::new(Mutex::new(())));
                t.push((path.to_string(), m));
                m
            }
        }
    };
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Cargo hashes the package's files for the native codegen identity. A program compiling these
/// crates from source only needs a stamp for its package, features and tool version. Keeping
/// that value stable across body edits lets the JIT patch the running program.
fn self_stamp_env(pkg: &str, features: &[String]) -> String {
    let features = features.iter().map(|f| format!("CARGO_FEATURE_{}", f.to_uppercase().replace('-', "_"))).collect();
    format!("cargo:rustc-env=RELAX_SRC_STAMP={:032x}", self_stamp(pkg, features, &[]))
}

/// The stamp a Relax crate compiled by Relax carries. `features`: the script's `CARGO_FEATURE_*`
/// names; `extra`: the (label, bytes) of inputs outside the package that its users must tell apart
/// (a native macro set's sources: its stamp is part of the codegen identity).
pub fn self_stamp(pkg: &str, mut features: Vec<String>, extra: &[(String, Vec<u8>)]) -> u128 {
    let mut buf = Vec::new();
    let put = |b: &[u8], buf: &mut Vec<u8>| {
        buf.extend_from_slice(&(b.len() as u64).to_le_bytes());
        buf.extend_from_slice(b);
    };
    put(b"relax-src-stamp 2", &mut buf);
    put(pkg.as_bytes(), &mut buf);
    features.sort_unstable();
    for f in &features {
        put(f.as_bytes(), &mut buf);
    }
    put(b"makepad run", &mut buf);
    put(env!("CARGO_PKG_VERSION").as_bytes(), &mut buf);
    for (label, bytes) in extra {
        put(label.as_bytes(), &mut buf);
        put(bytes, &mut buf);
    }
    let d = relax_base::sha256::sha256(&buf);
    u128::from_le_bytes(d[..16].try_into().unwrap())
}

/// The shipped std's digest uses the same relative paths and bytes as the native build.
fn compiler_std_digest(dir: &str) -> Result<String, String> {
    let root = format!("{dir}/std");
    let mut files = Vec::new();
    let mut folders = vec![String::new()];
    while let Some(prefix) = folders.pop() {
        let folder = format!("{root}/{prefix}");
        for (name, is_dir) in crate::vfs::read_dir(&folder).map_err(|e| format!("{folder}: {e}"))? {
            let rel = format!("{prefix}{name}");
            if is_dir {
                folders.push(format!("{rel}/"));
            } else {
                let path = format!("{root}/{rel}");
                let bytes = crate::vfs::read(&path).map_err(|e| format!("{path}: {e}"))?;
                files.push((rel, bytes));
            }
        }
    }
    Ok(relax_base::std_digest::digest(files))
}

fn stable_pkg_stamp(name: &str, version: &str, mut features: Vec<&str>) -> u128 {
    features.sort_unstable();
    features.dedup();
    let mut bytes = Vec::from(&b"relax-jit-part"[..]);
    for part in [name, version].into_iter().chain(features) {
        bytes.extend_from_slice(&(part.len() as u64).to_le_bytes());
        bytes.extend_from_slice(part.as_bytes());
    }
    let digest = relax_base::sha256::sha256(&bytes);
    u128::from_le_bytes(digest[..16].try_into().unwrap())
}

/// The compiler's library closure, including the dependencies used on the host for macros.
fn compiler_codegen_parts(g: &Graph, ci: usize, relax_dir: &std::path::Path) -> String {
    let mut stamped = Vec::new();
    let mut packages: crate::fxhash::HashMap<(&str, &str), Vec<&str>> = Default::default();
    let mut seen = vec![false; g.crates.len()];
    let mut stack = vec![ci];
    while let Some(k) = stack.pop() {
        let unit = &g.crates[k];
        if std::mem::replace(&mut seen[k], true) || matches!(unit.name.as_str(), "core" | "alloc" | "std" | "proc_macro" | "test") {
            continue;
        }
        stack.extend(unit.deps.iter().map(|d| d.0));
        if let Some(host) = &unit.host {
            stack.extend(host.deps.iter().map(|d| d.0));
        }
        let (dir, name, version) = &g.pkg[k];
        if std::path::Path::new(&crate::vfs::canonical(dir)).starts_with(relax_dir) {
            stamped.push(name.as_str());
        } else {
            let features = packages.entry((name, version)).or_default();
            features.extend(unit.features.iter().map(String::as_str));
            if let Some(host) = &unit.host {
                features.extend(host.features.iter().map(String::as_str));
            }
        }
    }
    stamped.sort_unstable();
    stamped.dedup();
    let mut others: Vec<_> = packages.into_iter().map(|((name, version), features)| (name, stable_pkg_stamp(name, version, features))).collect();
    others.sort_unstable();
    others.dedup();
    let mut out = String::from("pub(crate) const CODEGEN_PARTS: &[(&str, u128)] = &[\n");
    for name in stamped {
        let lib = if name == "relax-compiler" { "crate".to_string() } else { name.replace('-', "_") };
        out.push_str(&format!("    ({name:?}, {lib}::SRC_STAMP),\n"));
    }
    for (name, stamp) in others {
        out.push_str(&format!("    ({name:?}, 0x{stamp:032x}),\n"));
    }
    out.push_str("];\n");
    out
}

fn relax_compiler_answer(g: &Graph, bs: &BuildScript, root: &BuildRoot) -> Result<(String, Vec<String>), String> {
    let dir = &g.pkg[bs.krate].0;
    let parent = std::path::Path::new(dir).parent().ok_or_else(|| format!("no parent for compiler directory {dir}"))?;
    let relax = crate::vfs::canonical(&parent.to_string_lossy());
    let src_stamp = self_stamp_env("relax-compiler", &bs.features);
    let parts = compiler_codegen_parts(g, bs.krate, std::path::Path::new(&relax));
    let digest = compiler_std_digest(dir)?;
    let name = script_name(g, bs);
    let build_dir = if crate::vfs::in_folder(dir) {
        let mut hash = crate::sip::Sip128::new();
        for text in [&src_stamp, &parts, &digest] {
            hash.str(text);
        }
        root.take(&format!("{name}-answered-{:016x}", hash.finish128() as u64))
    } else {
        root.take(&format!("{name}-answered"))
    };
    let out_dir = format!("{build_dir}/out");
    write_answer_file(&std::path::Path::new(&out_dir).join("codegen_parts.rs"), &parts)?;
    // (the version is of the compiler that lays the crate's types out, which is Relax)
    Ok((out_dir, vec![src_stamp, format!("cargo:rustc-env=RELAX_STD_DIGEST={digest}"), "cargo:rustc-env=RELAX_PROVENANCE=makepad jit-run jit jit-run".to_string(),
        "cargo:rustc-env=RELAX_RUSTC_VERSION=relax".to_string()]))
}

const SOLIDCORE_FIXES_BUILD_RS_SHA256: &str =
    "03d5f435fc971cd42b3917bfba3aa7df82d0249380c25eec014fca6699911949";

fn is_solidcore_fixes_script(src_bytes: &[u8]) -> bool {
    crate::sha256::sha256_hex(src_bytes) == SOLIDCORE_FIXES_BUILD_RS_SHA256
}

// Keep these file rules and the generated text in sync with the pinned script.
mod solidcore {
    use std::path::Path;

    /// Rust's strict and reserved keywords: a field may not be named after one.
    const KEYWORDS: &[&str] = &[
        "abstract", "as", "async", "await", "become", "box", "break", "const", "continue", "crate",
        "do", "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if", "impl",
        "in", "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub", "ref",
        "return", "self", "static", "struct", "super", "trait", "true", "try", "type", "typeof",
        "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
    ];

    /// Entries of the flag directory that are not flag files and are skipped: hidden files
    /// (`.DS_Store`, vim's `.<file>.swp`) and editor backups (`<file>~`, `<file>.swp`). Any other
    /// entry must be a flag file, so a mistyped name still fails the build.
    pub(super) fn is_ignored(path: &Path) -> bool {
        let hidden_or_backup = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.') || n.ends_with('~'));
        hidden_or_backup || path.extension().is_some_and(|e| e == "swp")
    }

    /// The flag `path` declares: its file name less `.md`, which must be a lower-case Rust
    /// identifier (`[a-z_][a-z0-9_]*`, not `_` and not a keyword).
    pub(super) fn flag_name(path: &Path) -> Result<&str, String> {
        let file = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("{}: not a UTF-8 file name", path.display()))?;
        let name = file.strip_suffix(".md").ok_or_else(|| {
            format!(
                "{}: every file here declares one UpstreamFixes flag and is named `<flag>.md`",
                path.display()
            )
        })?;
        let mut chars = name.chars();
        let first_ok = chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_');
        let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if !first_ok || !rest_ok || name == "_" || KEYWORDS.contains(&name) {
            return Err(format!(
                "{}: `{name}` is not a valid flag name (a lower-case Rust identifier: \
                 [a-z_][a-z0-9_]*, not `_` and not a keyword)",
                path.display()
            ));
        }
        Ok(name)
    }

    /// The doc lines of a flag file: its lines, ending in one newline. A doc is required (every
    /// public field has one). CRLF line ends (a Windows checkout without the `.gitattributes`
    /// rule, or an unpacked archive) read as LF, so the doc is the same on every checkout; a lone
    /// carriage return is refused.
    pub(super) fn doc_lines(path: &Path, text: &str) -> Result<Vec<String>, String> {
        let text = text.replace("\r\n", "\n");
        if text.contains('\r') {
            return Err(format!(
                "{}: a lone carriage return in a flag's doc",
                path.display()
            ));
        }
        let body = text
            .strip_suffix('\n')
            .ok_or_else(|| format!("{}: a flag's doc ends in one newline", path.display()))?;
        if body.trim().is_empty() {
            return Err(format!("{}: a flag needs its doc", path.display()));
        }
        Ok(body.split('\n').map(str::to_owned).collect())
    }
}

fn render_solidcore_fixes(manifest_dir: &std::path::Path) -> Result<(String, Vec<String>), String> {
    use std::fmt::Write as _;
    let dir = manifest_dir.join("src/kernel/fixes");
    let mut lines = vec!["cargo:rerun-if-changed=build.rs".into(), format!("cargo:rerun-if-changed={}", dir.display())];
    let entries = crate::vfs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut paths: Vec<_> = entries.into_iter().map(|(name, _)| dir.join(name)).collect();
    paths.sort();

    let mut fields = String::new();
    for path in &paths {
        if solidcore::is_ignored(path) {
            continue;
        }
        lines.push(format!("cargo:rerun-if-changed={}", path.display()));
        let name = solidcore::flag_name(path)?;
        let text = crate::vfs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        for line in solidcore::doc_lines(path, &text)? {
            let doc = if line.is_empty() {
                String::new()
            } else {
                format!(" {line}")
            };
            writeln!(fields, "                #[doc = {doc:?}]").map_err(|e| e.to_string())?;
        }
        writeln!(fields, "                pub {name}: bool,").map_err(|e| e.to_string())?;
    }
    if fields.is_empty() {
        return Err(format!("{}: no flag files", dir.display()));
    }

    let src = format!(
        "// @generated by solidcore's build.rs from src/kernel/fixes/ (one file per flag, sorted by name).\n\
         macro_rules! upstream_fix_fields {{\n    \
             ($($head:tt)*) => {{\n        \
                 upstream_fixes! {{\n            \
                     $($head)*\n            {{\n{fields}            }}\n        \
                 }}\n    \
             }};\n\
         }}\n"
    );
    Ok((src, lines))
}

fn write_solidcore_fixes_file(out_dir: &std::path::Path, src: &str) -> Result<(), String> {
    write_answer_file(&out_dir.join("upstream_fixes.rs"), src)
}

#[cfg(test)]
fn run_solidcore_fixes_native(manifest_dir: &std::path::Path, out_dir: &std::path::Path) -> Result<Vec<String>, String> {
    let (src, lines) = render_solidcore_fixes(manifest_dir)?;
    write_solidcore_fixes_file(out_dir, &src)?;
    Ok(lines)
}

static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Who this run works for, as whatever started it names it (`RELAX_RUN_OWNER`: a build farm's
/// job or lease), else `none`.
fn run_owner() -> String {
    std::env::var("RELAX_RUN_OWNER").ok().filter(|o| !o.is_empty() && !o.contains(char::is_whitespace)).unwrap_or_else(|| "none".to_string())
}

/// The `check -p` this run is one package's check of, side by side with the others
/// (`RELAX_CHECK_GROUP`: that command's pid, check_packages.rs), else none.
fn run_group() -> Option<String> {
    std::env::var("RELAX_CHECK_GROUP").ok().filter(|g| !g.is_empty() && !g.contains(char::is_whitespace))
}

/// A build script's run that took its `relax-claim` writes in it who holds it: `<pid> <owner>`,
/// and its `check -p` group when it has one.
fn name_claim(claim: &std::fs::File) {
    use std::io::{Seek, Write};
    let mut f = claim;
    let _ = f.set_len(0);
    let _ = f.seek(std::io::SeekFrom::Start(0));
    let _ = match run_group() {
        Some(group) => writeln!(f, "{} {} {group}", std::process::id(), run_owner()),
        None => writeln!(f, "{} {}", std::process::id(), run_owner()),
    };
}

/// Whether the claim at `path` is held by a run of `group` (the waiter's own `check -p`), as its
/// holder named it.
fn held_by_sibling(path: &str, group: Option<&str>) -> bool {
    group.is_some_and(|g| std::fs::read_to_string(path).is_ok_and(|named| named.split_whitespace().nth(2) == Some(g)))
}

/// Who holds the claim at `path`, said: "held by pid N (owner O...)", from what its holder wrote in
/// it ([`name_claim`]), and on Linux the kernel's lock table, which names a holder that wrote
/// nothing (a run of an older relax).
fn claim_holder(path: &str) -> String {
    let named = std::fs::read_to_string(path).unwrap_or_default();
    let mut words = named.split_whitespace();
    let (pid, owner) = (words.next().and_then(|p| p.parse::<u32>().ok()), words.next().map(str::to_string));
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let locked = std::fs::metadata(path).ok().and_then(|m| {
            let ino = m.ino().to_string();
            std::fs::read_to_string("/proc/locks").ok()?.lines().find_map(|line| {
                let f: Vec<&str> = line.split_whitespace().collect();
                (f.get(1) == Some(&"FLOCK") && f.get(5).and_then(|dev| dev.rsplit(':').next()) == Some(ino.as_str())).then(|| f.get(4)?.parse::<u32>().ok()).flatten()
            })
        });
        if let Some(holder) = locked.filter(|holder| Some(*holder) != pid) {
            return format!("held by pid {holder} (owner unknown: it named none)");
        }
    }
    match (pid, owner) {
        (Some(pid), Some(owner)) => format!("held by pid {pid} (owner {owner})"),
        _ => "held by a run that has not named itself (owner unknown)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{confined_output_refusals, rustc_dir_of, script_output_into};
    use std::path::Path;

    #[test]
    fn a_relative_link_search_path_starts_where_rustc_runs() {
        assert_eq!(rustc_dir_of("/w/app/src/main.rs", false, "/w/app", "/w"), "/w", "a workspace member compiles from the root");
        assert_eq!(rustc_dir_of("/w/inner/src/lib.rs", false, "/w/inner", "/w"), "/w", "a path dependency inside the workspace compiles from the root");
        assert_eq!(rustc_dir_of("/out/dep/src/lib.rs", false, "/out/dep", "/w"), "/out/dep", "an external path dependency compiles from its package");
        assert_eq!(rustc_dir_of("/reg/dep/src/lib.rs", true, "/reg/dep", "/w"), "/reg/dep", "a registry dependency compiles from its package");
        assert_eq!(rustc_dir_of("/w/inner/src/lib.rs", true, "/w/inner", "/w"), "/w/inner", "a registry source under the workspace still uses its package");
        assert_eq!(rustc_dir_of("/wx/src/lib.rs", false, "/wx", "/w"), "/wx", "workspace containment compares whole path components");
        assert_eq!(rustc_dir_of("/w/app/src/main.rs", false, "/w/app", ""), "/w/app", "an unknown workspace root falls back to the package");

        let mut link_search = Vec::new();
        let pkg = [("/w/app".to_string(), "app".to_string(), "0.1.0".to_string())];
        let output = "cargo:rustc-link-search=native=rel\ncargo::rustc-link-search=/abs\ncargo:rustc-flags=-L flagrel -l foo";
        script_output_into(&mut [Vec::new()], &mut [Vec::new()], &mut Vec::new(), &mut link_search,
            "/w", &pkg, 0, output, "/out".into(), false, false).unwrap();
        let paths: Vec<_> = link_search.iter().map(Path::new).collect();
        assert_eq!(paths, ["/w/rel", "/abs", "/w/flagrel"].map(Path::new), "both forms of -L preserve search order and resolve relative to rustc");

        let read = ["/reg/dep".to_string()];
        let refusals = |line: &str, base: &str| confined_output_refusals(line, &read, &[], "/out", "/reg/dep", base);
        let search = "cargo:rustc-link-search=native=lib";
        assert!(refusals(search, "/reg/dep").is_empty(), "the package-relative library folder is readable");
        assert_eq!(refusals(search, "/w").len(), 1, "the same library folder under the workspace is outside the script's reach");
        assert_eq!(refusals("cargo:rustc-flags=-L lib", "/w").len(), 1, "the -L flag uses the same confinement base");
        assert!(refusals("cargo:rerun-if-changed=build.rs", "/w").is_empty(), "a rerun input stays relative to the package");
    }
}

#[cfg(test)]
mod script_error_tests {
    /// The cause a failing build script names, by what its stderr holds (relax PR 59).
    #[test]
    fn a_failing_scripts_cause_is_what_it_printed_first() {
        let summary = "error: could not compile `build_script_build` due to 1 previous error: not started (`relax run` checks the app's own crates whole before they run, as cargo builds them)";
        let relax = format!("/app/build.rs:2:9: warning: unused variable: `unused` [unused_variables]\n/app/build.rs:3:21: E0308: mismatched types: expected `u8`, found `&str`\n{summary}\n");
        assert_eq!(super::script_error_cause(&relax), "/app/build.rs:3:21: E0308: mismatched types: expected `u8`, found `&str`", "a compile failure names its error, not a warning or the summary");
        let rustc = "error[E0308]: mismatched types\n --> build.rs:3:21\n  |\nerror: could not compile `app` (build script) due to 1 previous error\n";
        assert_eq!(super::script_error_cause(rustc), "error[E0308]: mismatched types", "rustc's own diagnostic shape");
        assert_eq!(super::script_error_cause(&format!("{{\"message\":\"index out of bounds\",\"type\":\"panic\"}}\n{summary}\n")), "index out of bounds", "a panic's message");
        assert_eq!(super::script_error_cause("one\ntwo\nthree\nfour\n"), "two | three | four", "else its last lines");
    }

    /// A build script's claim names its holder to whoever waits on it: the pid and the owner
    /// its holder wrote in it, the kernel's lock holder on Linux, else that it named none. A
    /// holder of the waiter's own `check -p` group is its sibling.
    #[test]
    fn a_claims_waiter_hears_who_holds_it() {
        let path = std::env::temp_dir().join(format!("relax-claim-holder-{}", std::process::id()));
        let path_s = path.to_string_lossy().to_string();
        std::fs::write(&path, "4242 L7\n").unwrap();
        assert_eq!(super::claim_holder(&path_s), "held by pid 4242 (owner L7)", "what its holder wrote");
        assert!(!super::held_by_sibling(&path_s, Some("31")), "a holder of no `check -p` group is no sibling");
        std::fs::write(&path, "4242 L7 31\n").unwrap();
        assert_eq!(super::claim_holder(&path_s), "held by pid 4242 (owner L7)", "a holder's group is not said");
        assert!(super::held_by_sibling(&path_s, Some("31")), "a holder of the waiter's group is its sibling");
        assert!(!super::held_by_sibling(&path_s, Some("32")) && !super::held_by_sibling(&path_s, None), "another group's, or a waiter of none");
        std::fs::write(&path, "").unwrap();
        assert_eq!(super::claim_holder(&path_s), "held by a run that has not named itself (owner unknown)");
        let claim = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        claim.lock().unwrap();
        super::name_claim(&claim);
        assert_eq!(super::claim_holder(&path_s), format!("held by pid {} (owner {})", std::process::id(), super::run_owner()), "the run that took it named itself");
        drop(claim);
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod package_id_tests {
    /// Cargo's package id spec names the package after `#`, or leaves the name out when it is the
    /// URL's last path segment (git dependencies: cargo's build-script messages for them matched no
    /// package, so `--allow-c` said cargo had not run their scripts; relax PR 193).
    #[test]
    fn a_package_id_names_its_package_in_either_spelling() {
        let name_version = |id: &str| { let (_, n, v) = super::parse_pkg_id(id); (n, v) };
        let pair = |n: &str, v: &str| (n.to_string(), v.to_string());
        assert_eq!(name_version("registry+https://github.com/rust-lang/crates.io-index#libc@0.2.182"), pair("libc", "0.2.182"));
        assert_eq!(name_version("git+https://github.com/o/tree-sitter-yaml?rev=baff0b51c64ef6a1fb1f8390f3ad6015b83ec13a#0.6.1"), pair("tree-sitter-yaml", "0.6.1"), "a git id without the name");
        assert_eq!(name_version("git+https://github.com/o/calloop#0.14.3"), pair("calloop", "0.14.3"), "without a query");
        assert_eq!(name_version("git+https://github.com/o/candle?branch=9.1-patched#candle-core@0.9.1"), pair("candle-core", "0.9.1"), "a git id with the name");
        let (dir, n, v) = super::parse_pkg_id("path+file:///work/app#0.1.0");
        assert_eq!((dir.as_str(), n.as_str(), v.as_str()), ("/work/app", "app", "0.1.0"), "a path id without the name");
    }
}

#[cfg(test)]
mod shared_script_tests {
    use super::*;
    use std::path::Path;

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("relax-unitgraph-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    static SLOT_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn held_claim(dir: &Path) -> (String, std::fs::File) {
        let path = dir.join("relax-claim");
        let holder = std::fs::File::create_new(&path).unwrap();
        holder.lock().unwrap();
        (path.to_str().unwrap().to_owned(), holder)
    }

    #[test]
    fn acquire_claim_sees_a_publication_before_the_first_attempt() {
        let _serial = SLOT_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let dir = scratch("claim-before-lock");
        let (path, holder) = held_claim(&dir);
        let output = dir.join("output");
        assert!(!output.is_file());
        std::fs::write(&output, "built").unwrap();
        drop(holder);
        let mut found = None;
        let acquired = acquire_claim(&path, std::time::Duration::ZERO, || panic!("claim is free"), || {
            let other = std::fs::File::options().read(true).write(true).open(&path).unwrap();
            assert!(matches!(other.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
            found = std::fs::read_to_string(&output).ok();
        });
        assert_eq!(found.as_deref(), Some("built"));
        drop(acquired);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn acquire_claim_reuses_fast_holder_and_releases_script_slot_while_waiting() {
        let _serial = SLOT_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let dir = scratch("claim-reuse");
        let (path, holder) = held_claim(&dir);
        let (entered, waiting) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            let mut calls = 0;
            let mut checked = false;
            let acquired = acquire_claim(&path, std::time::Duration::MAX, || {
                calls += 1;
                let _ = entered.send(());
                let _ = released.recv();
            }, || checked = true);
            assert!(checked);
            (acquired, calls)
        });
        let _ = waiting.recv();
        let running = *SCRIPT_RUNNING.lock().unwrap();
        drop(holder);
        drop(release);
        let (acquired, calls) = worker.join().unwrap();
        let claimed = matches!(acquired, ClaimAcquire::Claimed(_, Some(_)));
        drop(acquired);
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(running, 0, "the waiter holds no script slot while it waits");
        assert!(claimed, "the waiter acquired the released claim");
        assert_eq!(calls, 1, "the first miss was reported once");
    }

    #[test]
    fn acquire_claim_falls_back_after_budget_on_held_claim() {
        let _serial = SLOT_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let dir = scratch("claim-fallback");
        let (path, holder) = held_claim(&dir);
        let acquired = acquire_claim(&path, std::time::Duration::ZERO, move || drop(holder), || panic!("no claim"));
        let fallback = matches!(acquired, ClaimAcquire::Fallback(_, _));
        let running = *SCRIPT_RUNNING.lock().unwrap();
        drop(acquired);
        std::fs::remove_dir_all(dir).unwrap();
        assert!(fallback, "expected Fallback after the claim-polling budget, got Claimed");
        assert_eq!(running, 1, "the fallback has its script slot");
        assert_eq!(*SCRIPT_RUNNING.lock().unwrap(), 0, "dropping the fallback releases the slot");
    }

    #[test]
    fn write_atomic_text_replaces_content_without_leaving_temp_files() {
        let dir = scratch("atomic-text");
        let path = dir.join("relax-declared");
        write_atomic_text(path.to_str().unwrap(), "first declaration").unwrap();
        write_atomic_text(path.to_str().unwrap(), "second").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        assert_eq!(std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect::<Vec<_>>(), [path]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn compiler_graph(ws: &Path) -> Graph {
        let unit = |dir: &str, name: &str, deps: &[usize]| {
            let dir = crate::vfs::normalize_path(&ws.join(dir).to_string_lossy());
            GraphUnit {
                pkg_id: format!("path+file://{dir}#{name}@1.0.0"), src_path: format!("{dir}/src/lib.rs"),
                name: name.replace('-', "_"), kind: vec!["lib".into()], mode: "build".into(),
                deps: deps.iter().map(|&d| (d, String::new())).collect(), ..Default::default()
            }
        };
        let compiler = "relax/compiler";
        let script = |dir: &str, name: &str| GraphUnit {
            kind: vec!["custom-build".into()], mode: "run-custom-build".into(),
            src_path: ws.join(dir).join("build.rs").display().to_string(), ..unit(dir, name, &[])
        };
        let units = vec![
            GraphUnit { mode: "test".into(), ..unit(compiler, "relax-compiler", &[1, 2]) },
            unit(compiler, "relax-compiler", &[2, 3, 4]),
            script(compiler, "relax-compiler"),
            unit("relax/base", "relax-base", &[9]),
            unit("support", "support", &[]),
            GraphUnit { host: true, ..unit("relax/base", "relax-base", &[6, 7]) },
            unit("helper", "helper", &[]),
            GraphUnit { sysroot: true, ..unit("relax/compiler/std/proc_macro", "proc_macro", &[]) },
            unit("unused", "unused", &[]),
            script("relax/base", "relax-base"),
        ];
        load(&Units { units, roots: vec![0], ..Default::default() }, false, false).unwrap()
    }

    fn compiler_fixture(ws: &Path) -> BuildRoot {
        for dir in ["relax/compiler/src", "relax/compiler/std/core", "relax/base"] {
            std::fs::create_dir_all(ws.join(dir)).unwrap();
        }
        std::fs::write(ws.join("relax/compiler/std/core/lib.rs"), "core").unwrap();
        std::fs::write(ws.join("relax/compiler/std/table"), [0, 255]).unwrap();
        BuildRoot::at(ws.join("build"), ws.display().to_string(), &["compiler"])
    }

    #[test]
    fn declared_script_inputs_follow_each_target_of_the_run() {
        let ws = scratch("script-inputs");
        let mut g = compiler_graph(&ws);
        let source = "cargo:rerun-if-changed=table\ncargo::rerun-if-env-changed=MODE";
        let result = (vec![0, 1], Ok(source.into()), String::new(), ScriptOrigin::Run { confined: false, sources: Arc::default() }, false);
        apply_script_results(&mut g, vec![result], false).unwrap();
        let path = crate::vfs::normalize_path(&format!("{}/table", g.pkg[0].0));
        assert_eq!(g.script_inputs.len(), 4);
        for owner in [0, 1] {
            assert!(g.script_inputs.contains(&(owner, ScriptInput::Path { path: path.clone(), confined: false })));
            assert!(g.script_inputs.contains(&(owner, ScriptInput::Environment { name: "MODE".into(), confined: false })));
        }
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn ai_script_answers_follow_links_metadata_and_require_the_exact_script() {
        const BUILD: &str = r#"fn main() { if std::env::var_os("CARGO_FEATURE_CUDA").is_some() { println!("cargo:kernels=1"); } }"#;
        static PRODUCER: ScriptAnswer = ScriptAnswer {
            package: "fixture-kernels",
            sources: &[("build.rs", "sha256:f54929aeb32bffc3c72862fd9985a01fd525c1f4de7ec8a00e110ffc519b082e")],
            answer: |e| Ok(if e.env.iter().any(|(k, _)| k == "CARGO_FEATURE_CUDA") { vec!["cargo:kernels=1".into()] } else { vec![] }),
        };
        static CONSUMER: ScriptAnswer = ScriptAnswer {
            package: "fixture-model",
            sources: &[("build.rs", r#"fn main() { if std::env::var("DEP_MAKEPAD_AI_CUDA_KERNELS").as_deref() == Ok("1") { println!("cargo:rustc-cfg=enabled"); } }"#)],
            answer: |e| Ok(if e.env.iter().any(|(k, v)| k == "DEP_MAKEPAD_AI_CUDA_KERNELS" && v == "1") {
                vec!["cargo:rustc-cfg=enabled".into()]
            } else { vec![] }),
        };
        let ws = scratch("answer-metadata");
        for a in [&PRODUCER, &CONSUMER] {
            register_script_answer(a);
            let dir = ws.join(a.package);
            std::fs::create_dir_all(&dir).unwrap();
            let links = if a.package == PRODUCER.package { "links = \"makepad_ai_cuda\"" } else { "" };
            std::fs::write(dir.join("Cargo.toml"), format!("[package]\nname = \"{}\"\nversion = \"1.0.0\"\n{links}\n", a.package)).unwrap();
            std::fs::write(dir.join("build.rs"), if a.package == PRODUCER.package { BUILD } else { a.sources[0].1 }).unwrap();
        }
        let unit = |a: &ScriptAnswer, kind: &str, mode: &str, deps: &[usize]| {
            let dir = crate::vfs::normalize_path(&ws.join(a.package).to_string_lossy());
            let file = if kind == "lib" { "lib.rs" } else { "build.rs" };
            GraphUnit { pkg_id: format!("path+file://{dir}#{}@1.0.0", a.package), src_path: format!("{dir}/{file}"),
                name: a.package.replace('-', "_"), kind: vec![kind.into()], mode: mode.into(), edition: "2021".into(),
                deps: deps.iter().map(|&i| (i, String::new())).collect(), ..Default::default() }
        };
        let units = vec![
            unit(&CONSUMER, "lib", "build", &[1, 3]),
            unit(&CONSUMER, "custom-build", "run-custom-build", &[2, 4]),
            unit(&CONSUMER, "custom-build", "build", &[]),
            unit(&PRODUCER, "lib", "build", &[4]),
            unit(&PRODUCER, "custom-build", "run-custom-build", &[5]),
            unit(&PRODUCER, "custom-build", "build", &[]),
        ];
        let units = Units { units, roots: vec![0], ..Default::default() };
        let root = BuildRoot::at(ws.join("build"), ws.display().to_string(), &["metadata"]);
        let sess = Arc::<crate::Session>::default();
        for enabled in [false, true] {
            let mut g = load(&units, false, false).unwrap();
            assert_eq!(g.build_scripts[0].links_deps, [1]);
            if enabled { g.build_scripts[1].features.push("cuda".into()); }
            assert!(g.build_scripts.iter().all(|bs| g.answered(bs)));
            let batch = ScriptBatch::new(&g);
            let jobs = prepare_scripts(&sess, &g, &root, &[], &[], &batch, |_| true);
            assert_eq!(jobs, [0]);
            execute_scripts(&sess, &g, ws.to_str().unwrap(), &root, &[None, None], None, &batch,
                &jobs, &script_levels(&g, &jobs), true, &|_, _| {});
            let results = batch.outputs();
            assert_eq!(results.len(), 2);
            apply_script_results(&mut g, results, false).unwrap();
            assert_eq!(g.cfgs[0].iter().any(|c| c == "enabled"), enabled);
            for bs in &g.build_scripts {
                assert!(g.script_inputs.contains(&(bs.krate, ScriptInput::Path { path: bs.src_path.clone(), confined: false })));
            }
        }
        let g = load(&units, false, false).unwrap();
        let mut bs = g.build_scripts[0].clone();
        bs.src_path = ws.join(CONSUMER.package).join("other.rs").display().to_string();
        std::fs::write(&bs.src_path, CONSUMER.sources[0].1).unwrap();
        assert!(!g.answered(&bs));
        std::fs::write(&bs.src_path, "fn main() { println!(\"cargo:rustc-cfg=other\"); }").unwrap();
        assert!(!g.answered(&bs));
        std::fs::write(&g.build_scripts[0].src_path, "fn main() { println!(\"cargo:rustc-cfg=edited\"); }").unwrap();
        assert!(!g.answered(&g.build_scripts[0]));
        std::fs::write(&g.build_scripts[1].src_path, BUILD.replace("kernels=1", "kernels=2")).unwrap();
        assert!(!g.answered(&g.build_scripts[1]));
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn declared_script_paths_preserve_cancelled_directories() {
        let ws = scratch("script-parent");
        let mut g = compiler_graph(&ws);
        let rules = "cargo:rerun-if-changed=choice/../schema\ncargo:rerun-if-changed=../shared/file";
        let result = (vec![0], Ok(rules.into()), String::new(), ScriptOrigin::Run { confined: true, sources: Arc::default() }, false);
        apply_script_results(&mut g, vec![result], false).unwrap();
        let package = Path::new(&g.pkg[0].0);
        let raw = package.join("choice/../schema").display().to_string();
        let shared = crate::vfs::normalize_path(&package.join("../shared/file").to_string_lossy());
        assert_eq!(g.script_inputs, [raw, shared].into_iter().map(|path| (0, ScriptInput::Path { path, confined: true })).collect());
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn script_producer_module_and_declared_bytes_invalidate_independently() {
        let ws = scratch("script-module");
        let pkg = ws.join("relax/compiler");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("Cargo.toml"), "[package]").unwrap();
        std::fs::write(pkg.join("build.rs"), "mod helper; fn main() { helper::run() }").unwrap();
        let helper = pkg.join("helper.rs");
        let file = pkg.join("data");
        std::fs::write(&helper, "pub fn run() {}").unwrap();
        std::fs::write(&file, "one").unwrap();
        let mut g = compiler_graph(&ws);
        let script = || script_units(&g.build_scripts[0], &g.raw, None, "target", ws.to_str().unwrap());
        let hash = script().1;
        std::fs::write(&helper, r#"pub fn run() { println!("cargo:rustc-cfg=other") }"#).unwrap();
        let (_, new_hash, files) = script();
        assert_ne!(hash, new_hash);
        let declared = "cargo:rerun-if-changed=data";
        let elsewhere = script_units(&g.build_scripts[0], &g.raw, None, "elsewhere", ws.to_str().unwrap());
        assert_eq!(elsewhere.1, new_hash, "the run dir is no input of the script");
        let key = |out| rerun_key(out, pkg.to_str().unwrap(), "/run", "env", None, None).unwrap();
        let before = (key(declared), key(""));
        let time = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::fs::write(&file, "two").unwrap();
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(time).unwrap();
        assert_eq!(script().1, new_hash);
        assert_ne!(before.0, key(declared));
        assert_ne!(before.1, key(""));
        apply_script_results(&mut g, vec![(vec![0, 1], Ok(declared.into()), String::new(), files.origin(), false)], false).unwrap();
        for path in [file, helper] {
            let path = crate::vfs::normalize_path(&path.to_string_lossy());
            for owner in [0, 1] {
                assert!(g.script_inputs.contains(&(owner, ScriptInput::Path { path: path.clone(), confined: false })));
            }
        }
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn implicit_script_inputs_require_a_real_run_without_directives() {
        let ws = scratch("implicit-inputs");
        let mut g = compiler_graph(&ws);
        let run = ScriptOrigin::Run { confined: true, sources: Arc::default() };
        let output = |origin, text: &str| (vec![0, 1], Ok(text.to_owned()), String::new(), origin, false);
        apply_script_results(&mut g, vec![output(ScriptOrigin::Answer, "")], false).unwrap();
        assert!(g.script_inputs.is_empty());
        apply_script_results(&mut g, vec![output(run.clone(), "cargo::rerun-if-env-changed=MODE")], false).unwrap();
        let both = |input: ScriptInput| [(0, input.clone()), (1, input)].into_iter().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(g.script_inputs, both(ScriptInput::Environment { name: "MODE".into(), confined: true }));
        g.script_inputs.clear();
        apply_script_results(&mut g, vec![output(run, "cargo:rustc-cfg=generated")], false).unwrap();
        assert_eq!(g.script_inputs, both(ScriptInput::Package { path: g.pkg[0].0.clone(), confined: true }));
        std::fs::remove_dir_all(ws).unwrap();
    }

    fn solidcore_manifest() -> Option<std::path::PathBuf> {
        if let Some(path) = std::env::var_os("RELAX_SOLIDCORE_TEST_MANIFEST") { return Some(path.into()); }
        let upstream = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../apps/apps/fab/brep/upstream");
        ["kernel-core", "kernel"].into_iter().map(|name| upstream.join(name)).find(|dir| dir.join("build.rs").is_file())
    }

    #[test]
    fn chk2_solidcore_fixes_native_byte_identical() {
        let ws = scratch("solidcore");
        let fixture = ws.join("fixture");
        let flags = fixture.join("src/kernel/fixes");
        std::fs::create_dir_all(&flags).unwrap();
        std::fs::write(flags.join("z_2.md"), "Last.\n").unwrap();
        std::fs::write(flags.join("a.md"), "First \"flag\".\r\n\r\nBack\\slash.\r\n").unwrap();
        for name in [".hidden", "a.md~", "a.md.swp"] { std::fs::write(flags.join(name), "").unwrap(); }
        let out = ws.join("out");
        for manifest in std::iter::once(fixture.clone()).chain(solidcore_manifest()) {
            if manifest != fixture {
                let script = std::fs::read(manifest.join("build.rs")).unwrap();
                assert!(is_solidcore_fixes_script(&script), "upstream script changed");
            }
            let flags = manifest.join("src/kernel/fixes");
            let mut paths: Vec<_> = std::fs::read_dir(&flags).unwrap().map(|e| e.unwrap().path())
                .filter(|p| p.extension().is_some_and(|s| s == "md") && !p.file_name().unwrap().to_string_lossy().starts_with('.')).collect();
            paths.sort();
            let mut expected = vec![
                "// @generated by solidcore's build.rs from src/kernel/fixes/ (one file per flag, sorted by name).".to_owned(),
                "macro_rules! upstream_fix_fields {".into(), "    ($($head:tt)*) => {".into(),
                "        upstream_fixes! {".into(), "            $($head)*".into(), "            {".into(),
            ];
            let mut lines = vec!["cargo:rerun-if-changed=build.rs".into(), format!("cargo:rerun-if-changed={}", flags.display())];
            for path in paths {
                lines.push(format!("cargo:rerun-if-changed={}", path.display()));
                for line in std::fs::read_to_string(&path).unwrap().lines() {
                    let doc = if line.is_empty() { String::new() } else { format!(" {line}") };
                    expected.push(format!("                #[doc = {doc:?}]"));
                }
                expected.push(format!("                pub {}: bool,", path.file_stem().unwrap().to_str().unwrap()));
            }
            expected.extend(["            }", "        }", "    };", "}", ""].map(str::to_string));
            assert_eq!(run_solidcore_fixes_native(&manifest, &out).unwrap(), lines);
            if manifest == fixture {
                let mut g = compiler_graph(&ws);
                g.pkg[0].0 = manifest.display().to_string();
                let result = (vec![0], Ok(lines.join("\n")), out.display().to_string(), ScriptOrigin::Answer, false);
                apply_script_results(&mut g, vec![result], false).unwrap();
                let inputs = [manifest.join("build.rs"), flags.clone(), flags.join("a.md"), flags.join("z_2.md")];
                assert_eq!(g.script_inputs, inputs.into_iter().map(|p| (0, ScriptInput::Path {
                    path: crate::vfs::normalize_path(&p.to_string_lossy()), confined: false,
                })).collect());
            }
            let path = out.join("upstream_fixes.rs");
            assert_eq!(std::fs::read(&path).unwrap(), expected.join("\n").as_bytes());
            let stamp = std::fs::metadata(&path).unwrap().modified().unwrap();
            run_solidcore_fixes_native(&manifest, &out).unwrap();
            assert_eq!(std::fs::metadata(path).unwrap().modified().unwrap(), stamp);
        }
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn chk2_solidcore_fixes_hash_mismatch_falls_back() {
        let packages = ["makepad-csg-brep", "makepad-csg-brep-kernel-core"];
        let ws = scratch("solidcore-role");
        let mut g = compiler_graph(&ws);
        let bs = &mut g.build_scripts[0];
        let path = ws.join("build.rs");
        bs.src_path = path.to_str().unwrap().into();
        bs.kept = false;
        let mut bytes = if let Some(manifest) = solidcore_manifest() {
            let bytes = std::fs::read(manifest.join("build.rs")).unwrap();
            std::fs::write(&path, &bytes).unwrap();
            for pkg in packages {
                assert!(matches!(script_role(pkg, bs), ScriptRole::SolidcoreFixes));
            }
            assert!(matches!(script_role("other", bs), ScriptRole::ToRemove));
            bytes
        } else { b"fn main() {}".to_vec() };
        bytes[0] ^= 1;
        std::fs::write(&path, bytes).unwrap();
        for kept in [false, true] {
            bs.kept = kept;
            for pkg in packages {
                assert!(matches!(script_role(pkg, bs), ScriptRole::ToRemove));
            }
        }
        std::fs::remove_file(&path).unwrap();
        for pkg in packages {
            assert!(matches!(script_role(pkg, bs), ScriptRole::ToRemove));
        }
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn relax_compiler_script_role_is_in_process() {
        let ws = scratch("compiler-role");
        let root = compiler_fixture(&ws);
        let g = compiler_graph(&ws);
        let bs = &g.build_scripts[0];
        assert!(matches!(script_role("relax-compiler", bs), ScriptRole::RelaxCompiler));
        let (out, lines) = relax_compiler_answer(&g, bs, &root).unwrap();
        let digest = relax_base::std_digest::digest(vec![("table".into(), vec![0, 255]), ("core/lib.rs".into(), b"core".to_vec())]);
        assert_eq!(lines, [self_stamp_env("relax-compiler", &bs.features), format!("cargo:rustc-env=RELAX_STD_DIGEST={digest}"),
            "cargo:rustc-env=RELAX_PROVENANCE=makepad jit-run jit jit-run".to_string(), "cargo:rustc-env=RELAX_RUSTC_VERSION=relax".to_string()]);
        let helper = stable_pkg_stamp("helper", "1.0.0", vec![]);
        let support = stable_pkg_stamp("support", "1.0.0", vec![]);
        let batch = ScriptBatch::new(&g);
        assert!(prepare_scripts(&Default::default(), &g, &root, &[], &[], &batch, |k| g.pkg[k].1 == "relax-base").is_empty());
        let base_runs = batch.outputs();
        assert_eq!(base_runs.len(), 1);
        let base_env = base_runs[0].1.as_ref().unwrap();
        let parse_stamp = |line: &str| relax_session::parse_src_stamp(line.strip_prefix("cargo:rustc-env=RELAX_SRC_STAMP=").unwrap());
        let mut stamps = vec![parse_stamp(&lines[0]), parse_stamp(base_env), helper, support];
        stamps.sort_unstable();
        stamps.dedup();
        assert_eq!(stamps.len(), 4, "each package has its own stamp");
        let parts = std::fs::read_to_string(Path::new(&out).join("codegen_parts.rs")).unwrap();
        assert_eq!(parts, format!(concat!(
            "pub(crate) const CODEGEN_PARTS: &[(&str, u128)] = &[\n",
            "    (\"relax-base\", relax_base::SRC_STAMP),\n    (\"relax-compiler\", crate::SRC_STAMP),\n",
            "    (\"helper\", 0x{:032x}),\n    (\"support\", 0x{:032x}),\n];\n"), helper, support),
            "include the host dependency and list each package in the library closure once");
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn relax_compiler_answer_invariant_under_rs_edit() {
        let ws = scratch("compiler-edit");
        let root = compiler_fixture(&ws);
        let mount = ws.join("mounted");
        crate::vfs::mount_folder(&mount.to_string_lossy(), &ws);
        let source = ws.join("relax/compiler/src/lib.rs");
        let mut outputs = Vec::new();
        for checkout in [&ws, &mount] {
            let g = compiler_graph(checkout);
            let answer = || {
                let (out, lines) = relax_compiler_answer(&g, &g.build_scripts[0], &root).unwrap();
                let parts = std::fs::read_to_string(Path::new(&out).join("codegen_parts.rs")).unwrap();
                (out, lines, parts)
            };
            std::fs::write(&source, "fn f() {}\n").unwrap();
            let before = answer();
            std::fs::write(&source, "fn f() {} // edited\n").unwrap();
            assert_eq!(answer(), before, "a source edit under {} keeps every output", checkout.display());
            outputs.push(before.0);
        }
        assert_ne!(outputs[0], outputs[1], "the folder mount has a content-keyed output directory");
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn relax_compiler_std_edit_updates_std_digest() {
        fn copy_tree(src: &Path, dest: &Path) {
            std::fs::create_dir_all(dest).unwrap();
            for (name, is_dir) in crate::vfs::read_dir(src).unwrap() {
                if is_dir {
                    copy_tree(&src.join(&name), &dest.join(&name));
                } else {
                    std::fs::write(dest.join(&name), crate::vfs::read(src.join(&name)).unwrap()).unwrap();
                }
            }
        }
        let ws = scratch("compiler-std-edit");
        let std = ws.join("relax/compiler/std");
        let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("compiler/std");
        copy_tree(&shipped, &std);
        let root = BuildRoot::at(ws.join("build"), ws.display().to_string(), &["compiler"]);
        let mount = ws.join("mounted");
        crate::vfs::mount_folder(&mount.to_string_lossy(), &ws);
        let g = compiler_graph(&mount);
        let answer = || {
            let (out, lines) = relax_compiler_answer(&g, &g.build_scripts[0], &root).unwrap();
            (out, lines.into_iter().find(|l| l.starts_with("cargo:rustc-env=RELAX_STD_DIGEST=")).unwrap())
        };
        let before = answer();
        std::fs::write(std.join("core/lib.rs"), "// edited std\n").unwrap();
        let after = answer();
        assert_ne!(after.1, before.1, "changed std bytes change RELAX_STD_DIGEST");
        assert_ne!(after.0, before.0, "a mounted checkout retains the output of each std");
        std::fs::remove_dir_all(ws).unwrap();
    }

    /// A shared workspace's script output (vfs.rs SHARE) is keyed and named by what its inputs
    /// hold, under the mount's paths: two checkouts with the same files share it, a checkout whose
    /// file differs gets its own, also where the script declared a path under its folder on disk.
    #[test]
    fn a_shared_scripts_output_is_named_by_what_its_inputs_hold() {
        let base = scratch("shared");
        let (a, b) = (base.join("a"), base.join("b"));
        for c in [&a, &b] {
            std::fs::create_dir_all(c.join("proto/inner")).unwrap();
            std::fs::create_dir_all(c.join("target/x")).unwrap();
            std::fs::write(c.join("proto/inner/m.proto"), "message A").unwrap();
            std::fs::write(c.join("build.rs"), "fn main() {}").unwrap();
            std::fs::write(c.join("target/x/junk"), "junk").unwrap();
        }
        // content: what the files hold, wherever and whenever they were written
        assert_eq!(content(&a.join("proto"), false, true), content(&b.join("proto"), false, true), "two checkouts, one content");
        std::fs::write(b.join("target/x/junk"), "other").unwrap();
        std::fs::write(b.join(".hidden"), "h").unwrap();
        assert_eq!(content(&a, true, true), content(&b, true, true), "a package's target dirs and hidden entries are not its files");
        assert_ne!(content(&a, false, true), content(&b, false, true), "a declared folder's are");
        assert_ne!(content(&a.join("build.rs"), false, true), content(&a.join("proto/inner/m.proto"), false, true));
        assert_eq!(content(&a.join("none"), false, true), 0);
        #[cfg(unix)]
        {
            // a linked folder is walked (cargo follows links); a link back up ends there
            std::fs::create_dir_all(base.join("elsewhere")).unwrap();
            std::fs::write(base.join("elsewhere/f"), "1").unwrap();
            std::os::unix::fs::symlink(base.join("elsewhere"), base.join("linked")).unwrap();
            let before = content(&base.join("linked"), false, true);
            std::fs::write(base.join("elsewhere/f"), "2").unwrap();
            assert_ne!(before, content(&base.join("linked"), false, true), "a change behind a linked folder");
            std::os::unix::fs::symlink(base.join("elsewhere"), base.join("elsewhere/up")).unwrap();
            let looped = content(&base.join("linked"), false, true);
            assert_eq!(looped, content(&base.join("linked"), false, true), "a loop ends, the same each time");
            // a confined script's walk follows no link: what lies behind one is not its key's
            let unfollowed = content(&base.join("linked"), false, false);
            std::fs::write(base.join("elsewhere/f"), "3").unwrap();
            assert_eq!(unfollowed, content(&base.join("linked"), false, false), "a confined script's key reads a link as itself");
        }

        let root = crate::vfs::normalize_path(&base.join("vfs/share/ws").to_string_lossy());
        let disk_a = crate::vfs::normalize_path(&a.to_string_lossy());
        crate::vfs::mount_folder(&root, &a);
        let raw = format!("cargo:rerun-if-changed={disk_a}/proto\r\ncargo:rustc-cfg=x\ncargo::rerun-if-env-changed=PROTOC\ncargo:rerun-if-changed=build.rs\ncargo:rerun-if-changed=build.rs\n");
        let output = shared_output(&raw);
        assert_eq!(output, format!("cargo:rerun-if-changed={root}/proto\r\ncargo:rustc-cfg=x\ncargo::rerun-if-env-changed=PROTOC\ncargo:rerun-if-changed=build.rs\ncargo:rerun-if-changed=build.rs\n"),
            "a path under the checkout on disk is the mount's; every other byte is kept");
        assert_eq!(declared_inputs(&output), format!("cargo::rerun-if-env-changed=PROTOC\ncargo:rerun-if-changed={root}/proto\ncargo:rerun-if-changed=build.rs"), "sorted, once each");

        let key_in = |checkout: &Path| {
            crate::vfs::mount_folder(&root, checkout);
            rerun_key(&output, &root, "/run", "env", Some(&SharedContent::default()), None).unwrap()
        };
        let ka = key_in(&a);
        assert!(!ka.contains(&disk_a) && ka.contains("f c") && ka.contains(&format!(" {root}/proto\n")), "a key names the mount, never a checkout: {ka}");
        assert_eq!(ka, key_in(&b), "checkout B evaluates its own files, the same content");
        std::fs::write(b.join("proto/inner/m.proto"), "message B").unwrap();
        assert_ne!(ka, key_in(&b), "its own file differs");
        let shared = SharedContent::default();
        let none = rerun_key("cargo:rustc-cfg=x\n", &root, "/run", "env", Some(&shared), None).unwrap();
        assert!(none.contains("p c") && none.contains(&format!(" {root}\n")), "a script that names nothing: its package's files: {none}");

        // the build dir of one content of the inputs, else any of this script's that stands
        let build = base.join("build");
        std::fs::create_dir_all(&build).unwrap();
        let base_dir = format!("{}/s-0123456789abcdef", crate::vfs::normalize_path(&build.to_string_lossy()));
        let stands = |at: &str| std::fs::read_to_string(format!("{at}/output")).map_err(|_| "no previous output".to_string());
        let key_of = |declared: &str| format!("key of {declared}");
        let (named, r) = script_build_dir(&base_dir, "decl", &key_of, &stands);
        assert_eq!((r, named.len()), (Err("no previous output".to_string()), base_dir.len() + 17));
        assert!(named.starts_with(&format!("{base_dir}-")));
        assert_eq!(named, script_build_dir(&base_dir, "decl", &key_of, &stands).0, "one name per key");
        assert_ne!(named, script_build_dir(&base_dir, "other", &key_of, &stands).0);
        let older = format!("{base_dir}-00000000000000aa");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::write(format!("{older}/output"), "old").unwrap();
        assert_eq!(script_build_dir(&base_dir, "decl", &key_of, &stands), (older.clone(), Ok("old".to_string())), "an output made under another name");
        std::fs::create_dir_all(&named).unwrap();
        std::fs::write(format!("{named}/output"), "named").unwrap();
        assert_eq!(script_build_dir(&base_dir, "decl", &key_of, &stands), (named, Ok("named".to_string())), "the named one first");
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A script's output is kept per what runs it, not where that program lies: two copies of one
    /// Relax (one identity, two paths) key and name one output, and the second finds the first's;
    /// a Relax of another identity keys its own beside it, and switching back and forth leaves
    /// both standing (each ran the script once). RUSTC and CARGO are out of the key while they name
    /// the program and in it when they name another; OUT_DIR is never in it. An output that names
    /// its program's path is kept for that path alone.
    #[test]
    fn a_scripts_output_is_kept_per_what_runs_it_not_where_it_lies() {
        let base = scratch("tool");
        let pkg = base.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("build.rs"), "fn main() {}").unwrap();
        let pkg = crate::vfs::normalize_path(&pkg.to_string_lossy());
        let (a, b) = (std::path::PathBuf::from("/opt/a/makepad"), std::path::PathBuf::from("/opt/b/makepad"));
        let env_key = |tool: u128, exe: &std::path::Path, rustc: &std::path::Path| {
            let mut cmd = std::process::Command::new(exe);
            cmd.env("OUT_DIR", base.join("somewhere")).env("TARGET", "x86_64-unknown-linux-gnu").env("RUSTC", rustc).env("CARGO", exe);
            script_env_key(7, tool, cmd.get_envs(), exe)
        };
        assert_eq!(env_key(1, &a, &a), env_key(1, &b, &b), "one identity at two paths: one key");
        assert_ne!(env_key(1, &a, &a), env_key(2, &a, &a), "another identity: another key");
        let other = env_key(1, &a, std::path::Path::new("/usr/bin/rustc"));
        assert!(other.contains("\nRUSTC=/usr/bin/rustc") && !other.contains("CARGO=") && !env_key(1, &a, &a).contains("OUT_DIR"), "{other}");

        // where each identity's output is: written once by its first run, standing on every switch after
        let build = base.join("build");
        std::fs::create_dir_all(&build).unwrap();
        let base_dir = format!("{}/s-0123456789abcdef", crate::vfs::normalize_path(&build.to_string_lossy()));
        let output = "cargo:rerun-if-changed=build.rs\ncargo:rustc-cfg=x\n";
        let runs = std::cell::Cell::new(0);
        let start = |tool: u128, exe: &std::path::Path| {
            let key = env_key(tool, exe, exe);
            let stands = |at: &str| match (std::fs::read_to_string(format!("{at}/output")), std::fs::read_to_string(format!("{at}/relax-rerun"))) {
                (Ok(old), Ok(k)) if rerun_key(&old, &pkg, "/run", &key, None, None).as_deref() == Some(k.as_str()) => Ok(old),
                _ => Err("does not stand".to_string()),
            };
            let key_of = |declared: &str| rerun_key(declared, &pkg, "/run", &key, None, None).unwrap();
            let (at, standing) = script_build_dir(&base_dir, &declared_inputs(output), &key_of, &stands);
            if standing.is_err() {
                runs.set(runs.get() + 1);
                std::fs::create_dir_all(&at).unwrap();
                std::fs::write(format!("{at}/output"), output).unwrap();
                std::fs::write(format!("{at}/relax-rerun"), rerun_key(output, &pkg, "/run", &key, None, None).unwrap()).unwrap();
            }
            at
        };
        let first = start(1, &a);
        assert_eq!((start(1, &b), runs.get()), (first.clone(), 1), "the other copy finds the first one's output");
        let second = start(2, &b);
        assert_ne!(second, first);
        for _ in 0..2 {
            assert_eq!((start(1, &a), start(2, &b)), (first.clone(), second.clone()));
        }
        assert_eq!(runs.get(), 2, "each identity ran the script once, whatever the switches");

        let out = base.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let out = out.to_string_lossy().into_owned();
        assert!(!names_program(output, &out, &a));
        assert!(names_program("cargo:rustc-env=TOOL=/opt/a/makepad\n", &out, &a), "stdout naming the program");
        std::fs::write(format!("{out}/built.rs"), "pub const RUSTC: &str = \"/opt/a/makepad\";").unwrap();
        assert!(names_program(output, &out, &a) && !names_program(output, &out, &b), "a file in OUT_DIR naming it");
        let per_program = rerun_key(&keyed_output(output, false, true, false), &pkg, "/run", "env", None, None).unwrap();
        assert!(per_program.contains("\nx ") && declared_inputs(&keyed_output(output, false, true, false)).contains(PROGRAM_LINE), "its key and name hold the path: {per_program}");
        let run = base.join("run").to_string_lossy().into_owned();
        assert!(!names_run_dir(output, &out, &run) && names_run_dir(&format!("cargo:rustc-link-search={run}/build/x/out\n"), &out, &run));
        std::fs::write(format!("{out}/built.rs"), format!("pub const DATA: &str = \"{run}/build/x/out/data\";")).unwrap();
        assert!(names_run_dir(output, &out, &run), "a file in OUT_DIR naming the run dir");
        assert!(!names_run_dir(output, &out, ""), "no run dir is named by nothing");
        #[cfg(unix)]
        {
            let (real, link) = (base.join("real"), base.join("link"));
            std::fs::create_dir_all(&real).unwrap();
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let real = std::fs::canonicalize(&real).unwrap();
            assert!(names_run_dir(&format!("cargo:rustc-env=D={}/build\n", real.display()), &out, link.to_str().unwrap()), "links resolved");
        }
        let windows = r"C:\ws\run";
        for text in [r"C:\ws\run\build", "C:/ws/run/build", "c:/ws/run/build", r"C:\\ws\\run\\build"] {
            std::fs::write(format!("{out}/built.rs"), format!("pub const DATA: &str = \"{text}\";")).unwrap();
            assert!(names_run_dir(output, &out, windows), "a file naming it as {text}");
            assert!(names_run_dir(&format!("cargo:rustc-env=D={text}\n"), &out, windows) && !names_run_dir(output, &out, r"C:\other"), "{text}");
        }
        let per_run_dir = keyed_output(output, false, false, true);
        assert!(declared_inputs(&per_run_dir).contains(RUN_DIR_LINE));
        assert!(rerun_key(&per_run_dir, &pkg, &run, "env", None, None).unwrap().contains(&format!("\nd {run}\n")));
        let launch = |path| {
            let wants_units = wants_units(&pkg);
            let mut cmd = std::process::Command::new(&a);
            cmd.env("RELAX_UNIT_GRAPH", "enclosing-build");
            set_unit_graph(&mut cmd, wants_units, "pkg", Some(path)).unwrap();
            let file = cmd.get_envs().find(|(k, _)| *k == "RELAX_UNIT_GRAPH")
                .and_then(|(_, v)| v).map(|v| v.to_string_lossy().into_owned());
            (file, script_env_key(7, 1, cmd.get_envs(), &a))
        };
        // Different content-named paths when another package's features change.
        let ordinary = (launch("before.json"), launch("after.json"));
        std::fs::write(format!("{pkg}/Cargo.toml"), "[package.metadata.relax]\nunit-graph = true\n").unwrap();
        let opted_in = (launch("before.json"), launch("after.json"));
        let mut broken = Vec::new();
        if ordinary.0.0.is_some() || ordinary.1.0.is_some() { broken.push("a script without the key must see no unit graph"); }
        if ordinary.0.1 != ordinary.1.1 { broken.push("an unrelated feature change must preserve an ordinary script's rerun key"); }
        if opted_in.0.0.as_deref() != Some("before.json") || opted_in.1.0.as_deref() != Some("after.json") { broken.push("an opted-in script must receive its build's unit graph"); }
        if opted_in.0.1 == opted_in.1.1 { broken.push("a changed unit graph must change the opted-in script's rerun key"); }
        std::fs::remove_dir_all(&base).unwrap();
        assert!(broken.is_empty(), "{}", broken.join("\n"));
    }

    /// `build/` keeps what the roots name: a pass names each build dir in its root before it uses
    /// it and leaves the root naming exactly what it took (and fresh, once it is old); the prune
    /// removes what no root names and no run holds, the root of a checkout that is gone and one no
    /// pass refreshed for ROOT_UNUSED, each with what only it named, and keeps a base dir while one
    /// of its outputs stays; it does nothing while another holds the build lock. A
    /// held dir made again is locked again (the test run twice in one process failed on that).
    #[test]
    fn the_build_prune_keeps_what_the_roots_name() {
        let base = scratch("prune");
        let (build, checkout) = (base.join("build"), base.join("checkout"));
        std::fs::create_dir_all(&checkout).unwrap();
        let ck = checkout.to_string_lossy().into_owned();
        let root_text = || {
            let roots: Vec<_> = std::fs::read_dir(build.join("roots")).unwrap().flatten().map(|e| e.path()).collect();
            assert_eq!(roots.len(), 1, "{roots:?}");
            std::fs::read_to_string(&roots[0]).unwrap()
        };
        let one = BuildRoot::at(build.clone(), ck.clone(), &["run"]);
        assert_eq!(one.take("held-0123456789abcdef"), build.join("held-0123456789abcdef").to_string_lossy());
        assert_eq!(root_text(), format!("{ck}\nheld-0123456789abcdef\n"), "named before it is used");
        one.finish();
        let two = BuildRoot::at(build.clone(), ck.clone(), &["run"]);
        two.take("again-0123456789abcdef");
        two.take("again-0123456789abcdef");
        assert_eq!(root_text(), format!("{ck}\nheld-0123456789abcdef\nagain-0123456789abcdef\n"));
        two.finish();
        assert_eq!(root_text(), format!("{ck}\nagain-0123456789abcdef\n"), "the pass's root names what it took");
        // a pass that leaves its root as it was refreshes it once it is old (ROOT_REFRESH)
        let three = BuildRoot::at(build.clone(), ck.clone(), &["run"]);
        three.take("again-0123456789abcdef");
        let age = |p: &std::path::Path| std::fs::metadata(p).unwrap().modified().unwrap().elapsed().unwrap_or_default();
        let set_age = |p: &std::path::Path, days: u64| std::fs::File::options().write(true).open(p).unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(days * 24 * 3600)).unwrap();
        set_age(&three.path, 2);
        three.finish();
        assert!(age(&three.path) < std::time::Duration::from_secs(3600), "refreshed");

        for n in ["named-0123456789abcdef", "s-0123456789abcdef", "s-0123456789abcdef-00000000000000aa", "t-0123456789abcdef", "unnamed-0123456789abcdef", "gone-0123456789abcdef", "aged-0123456789abcdef"] {
            std::fs::create_dir_all(build.join(n).join("out")).unwrap();
        }
        let roots = build.join("roots");
        std::fs::write(roots.join("other"), format!("{ck}\nnamed-0123456789abcdef\ns-0123456789abcdef-00000000000000aa\n")).unwrap();
        std::fs::write(roots.join("gone"), format!("{}\ngone-0123456789abcdef\n", base.join("deleted").display())).unwrap();
        std::fs::write(roots.join(".writing.1"), "").unwrap();
        // the root of a Relax no longer run here: no pass refreshed it for ROOT_UNUSED
        std::fs::write(roots.join("aged"), format!("{ck}\naged-0123456789abcdef\n")).unwrap();
        set_age(&roots.join("aged"), 8);
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        {
            let _other = build_lock(&build, true).unwrap();
            assert_eq!(prune_build(&build, later, false), 0, "the build lock is another's");
        }
        assert_eq!(prune_build(&build, std::time::UNIX_EPOCH, true), 0, "what changed since `since` stays");
        assert_eq!(prune_build(&build, later, true), 4);
        let mut left: Vec<String> = std::fs::read_dir(&build).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["again-0123456789abcdef", "held-0123456789abcdef", "lock", "named-0123456789abcdef", "roots", "s-0123456789abcdef", "s-0123456789abcdef-00000000000000aa"],
            "named, held by this run (its use lock), and a base dir with an output; no trash");
        let mut roots_left: Vec<String> = std::fs::read_dir(&roots).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        roots_left.retain(|n| n.len() != 32);
        assert_eq!(roots_left, ["other"], "a gone checkout's root, an unused one and a stale root write go");
        // a held dir removed outside the prune and made again (this test run again in one process,
        // which makes its scratch folder anew): the next take use-locks the new one
        let held = build.join("held-0123456789abcdef");
        std::fs::remove_dir_all(&held).unwrap();
        BuildRoot::at(build.clone(), ck.clone(), &["run"]).take("held-0123456789abcdef");
        let use_file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(held.join("relax-use")).unwrap();
        assert!(use_file.try_lock().is_err(), "a build dir made again is use-locked again");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn script_build_dir_reuses_cold_output_and_records_leaf_with_native_separators() {
        let base = scratch("native-sep");
        let build = base.join("build");
        let ck = base.join("checkout");
        std::fs::create_dir_all(&build).unwrap();
        std::fs::create_dir_all(&ck).unwrap();
        let ck_str = ck.to_string_lossy().into_owned();
        let root = BuildRoot::at(build.clone(), ck_str.clone(), &["check"]);
        // BuildRoot::take returns native OS path separators (`\` on Windows).
        let base_dir = root.take("s-0123456789abcdef");
        let key_of = |declared: &str| format!("key of {declared}");
        let stands = |at: &str| std::fs::read_to_string(format!("{at}/output")).map_err(|_| "no previous output".to_string());

        // Cold run: declared inputs are empty before the first script execution.
        let (cold_at, cold_res) = script_build_dir(&base_dir, "", &key_of, &stands);
        assert!(cold_res.is_err());
        let cold_leaf = script_dir_leaf(&cold_at).to_string();
        assert!(cold_leaf.starts_with("s-0123456789abcdef-") && !cold_leaf.contains(['/', '\\']), "{cold_leaf}");
        let cold_dir = root.take(&cold_leaf);
        std::fs::write(format!("{cold_dir}/output"), "cargo:rerun-if-changed=build.rs\n").unwrap();

        // Warm run: declared inputs are now populated, hashing to a different `<base_dir>-<hash>`.
        // `script_build_dir` must still scan sibling dirs in `parent` and reuse the standing cold output.
        let (warm_at, warm_res) = script_build_dir(&base_dir, "cargo:rerun-if-changed=build.rs", &key_of, &stands);
        assert_eq!(warm_res, Ok("cargo:rerun-if-changed=build.rs\n".to_string()));
        assert_eq!(script_dir_leaf(&warm_at), cold_leaf);
        let warm_dir = root.take(script_dir_leaf(&warm_at));
        assert_eq!(warm_dir, cold_dir);
        root.finish();

        // The root file must list only bare directory leaves so `prune_build` preserves them.
        let roots: Vec<_> = std::fs::read_dir(build.join("roots")).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(roots.len(), 1);
        let text = std::fs::read_to_string(&roots[0]).unwrap();
        let leaves: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(leaves, vec!["s-0123456789abcdef", cold_leaf.as_str()]);

        // Backslash-separated paths must also parse cleanly on every platform.
        assert_eq!(script_dir_leaf(r"D:\cache\build\s-0123456789abcdef-1111222233334444"), "s-0123456789abcdef-1111222233334444");
        assert_eq!(script_dir_leaf("/tmp/cache/build/s-0123456789abcdef-1111222233334444"), "s-0123456789abcdef-1111222233334444");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn parallel_content_walk_detects_edits_and_memoizes() {
        let base = scratch("par-content");
        let crates = base.join("crates");
        for i in 0..8 {
            let d = crates.join(format!("c{i}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("lib.rs"), format!("pub fn f{i}() -> u32 {{ {i} }}\n")).unwrap();
        }
        let h1 = content(&crates, false, true);
        let h2 = content(&crates, false, true);
        assert_eq!(h1, h2, "parallel folder content hash must be deterministic");
        let memo = SharedContent::default();
        let out = "cargo:rerun-if-changed=crates\n";
        let base_str = base.to_string_lossy().into_owned();
        let k1 = rerun_key(out, &base_str, "/run", "env", Some(&memo), None).unwrap();
        assert_eq!(memo.borrow().len(), 1, "on-disk rerun_key caches content in memo");
        let k2 = rerun_key(out, &base_str, "/run", "env", Some(&memo), None).unwrap();
        assert_eq!(k1, k2);
        // Same-length byte edit must change the content hash once memo is cleared.
        std::fs::write(crates.join("c3/lib.rs"), "pub fn f3() -> u32 { 9 }\n").unwrap();
        memo.borrow_mut().clear();
        let k3 = rerun_key(out, &base_str, "/run", "env", Some(&memo), None).unwrap();
        assert_ne!(k1, k3, "same-length edit inside parallelized folder must invalidate rerun_key");
        std::fs::remove_dir_all(&base).unwrap();
    }
}

#[cfg(test)]
#[path = "../../base/tests/support/vfs_store.rs"]
mod vfs_store;

#[cfg(test)]
mod overlay_rerun_tests {
    use super::*;

    /// An overlay edit reruns a build script: one that names no input at each edit, whiteout or
    /// take-back of a file of its package (cargo's rule), one that names a file at each edit of
    /// that file. A mounted store's package folder was keyed by its commit alone, which no edit
    /// moves, so the script kept its output from before the edit; a named file's edits were keyed
    /// by a disk time the store's paths have none of, the same at every edit after the first.
    #[test]
    fn an_overlay_edit_reruns_a_build_script() {
        let fixture = super::vfs_store::Fixture::new(&[("pkg/build.rs", b"fn main() {}"), ("pkg/src/lib.rs", b"pub fn f() {}"), ("pkg/proto/a.proto", b"a")]);
        let root = "/relax-unitgraph-overlay/m";
        crate::vfs::mount(root, fixture.store.clone(), &fixture.commit).unwrap();
        let edits = std::env::temp_dir().join(format!("relax-unitgraph-overlay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&edits);
        std::fs::create_dir_all(&edits).unwrap();
        crate::vfs::set_edits(Some(edits.clone()));
        let put = |rel: &str, text: &str| {
            let p = edits.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        let pkg = format!("{root}/pkg");
        let unnamed = || rerun_key("cargo:rustc-cfg=x\n", &pkg, "/run", "env", None, None).unwrap();
        let named = || rerun_key("cargo:rerun-if-changed=proto/a.proto\ncargo:rustc-cfg=x\n", &pkg, "/run", "env", None, None).unwrap();
        let (unnamed0, named0) = (unnamed(), named());
        assert_eq!((unnamed(), named()), (unnamed0.clone(), named0.clone()), "the store's own files: one key");
        put("pkg/src/lib.rs", "pub fn f() -> u8 { 1 }");
        let unnamed1 = unnamed();
        assert_ne!(unnamed1, unnamed0, "an edit of a file of its package reruns a script that names nothing");
        assert_eq!(named(), named0, "one that names another file keeps its output");
        put("pkg/proto/a.proto", "bb");
        let named1 = named();
        assert_ne!(named1, named0, "an edit of the file it names reruns it");
        put("pkg/proto/a.proto", "ccc");
        assert_ne!(named(), named1, "and so does each edit after it");
        let unnamed2 = unnamed();
        assert_ne!(unnamed2, unnamed1, "an edit of another file of the package reruns the one that names nothing again");
        put("pkg/target/debug/out", "x");
        put("pkg/.hidden", "x");
        assert_eq!(unnamed(), unnamed2, "its target folder and hidden entries are not its files (cargo's rule)");
        std::fs::write(edits.join(".makepad-run-deleted"), "pkg/build.rs\n").unwrap();
        assert_ne!(unnamed(), unnamed2, "a file of the package taken away reruns it");
        std::fs::remove_file(edits.join(".makepad-run-deleted")).unwrap();
        std::fs::remove_dir_all(edits.join("pkg")).unwrap();
        assert_eq!((unnamed(), named()), (unnamed0, named0), "every edit taken back: the store's own files again");
        crate::vfs::set_edits(None);
        let _ = std::fs::remove_dir_all(&edits);
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&TO_REMOVE, Mutex::new(Vec::new()));
    reset(&SCRIPT_RUNNING, Mutex::new(0));
    reset(&WITHHELD, Mutex::new(Vec::new()));
}
