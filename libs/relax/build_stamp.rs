//! Build provenance, shared by the build scripts of the makepad loader and relax-compiler
//! (#[path]; each declares `json` and `srchash` at its root): RELAX_PROVENANCE =
//! "makepad <hash> jit <hash>", content hashes of the compiled files of the path packages the
//! binary compiles, from the package's Cargo build units (its library-dependency closure), split into
//! Relax's own (under libs/relax and tools/run) and the makepad crates it uses. Only file contents count:
//! never git state, mtimes or the checkout's location. A commit, checkout or `git add` neither
//! reruns the script nor changes the stamp. (Relax's cache keys use the codegen identity instead:
//! self_stamp.rs, relax-compiler's codegen_id.rs.)
//! Reruns: every file the hashes read (a deleted one too) and the workspace manifest (it places
//! the workspace dependencies). Nothing else of the workspace or the repository.
use crate::json;
use crate::srchash::{self, SrcPkg};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// srchash.rs reads through its parent's VFS (`super::vfs`); a build script has only the disk.
pub mod vfs {
    pub fn read(p: impl AsRef<std::path::Path>) -> std::io::Result<Vec<u8>> {
        std::fs::read(p)
    }
    pub fn is_file(p: impl AsRef<std::path::Path>) -> bool {
        p.as_ref().is_file()
    }
    pub fn read_dir(p: impl AsRef<std::path::Path>) -> std::io::Result<Vec<(String, bool)>> {
        let mut v: Vec<(String, bool)> = std::fs::read_dir(p)?
            .flatten()
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.file_type().map(|t| t.is_dir()).unwrap_or(false)))
            .collect();
        v.sort();
        Ok(v)
    }
}

/// The resolved package graph of the workspace holding the package at `dir` (its resolved
/// features and library dependencies); `root` is that package.
pub struct Graph {
    pub pkgs: Vec<SrcPkg>,
    pub root: usize,
}

/// A lib or proc-macro unit of `cargo build -p <package>`, as Cargo compiles it.
struct Unit {
    pkg_id: String,
    proc_macro: bool,
    features: Vec<String>,
    /// Library dependencies, indexed in the returned units.
    deps: Vec<usize>,
    /// Reached from a root without crossing a proc macro or build script.
    target_side: bool,
}

/// The graph of the build that runs this script, handed down by Relax or queried from Cargo.
fn unit_graph_json(units: Option<&Path>, cargo: &str, manifest: &Path, package: &str, target: &str,
                   features: Option<&[String]>, declared: &[String], scratch: &Path) -> Vec<u8> {
    if let Some(path) = units {
        return std::fs::read(path).unwrap_or_else(|e| panic!("reading unit graph {}: {e}", path.display()));
    }
    let enabled;
    let features = match features {
        Some(f) => f,
        None => { enabled = enabled_features(declared); &enabled }
    };
    let mut cmd = Command::new(cargo);
    cmd.env("RUSTC_BOOTSTRAP", "1")
        .args(["build", "--unit-graph", "-Z", "unstable-options", "--offline", "--manifest-path"])
        .arg(manifest)
        .args(["-p", package, "--no-default-features", "--features"])
        .arg(features.join(","));
    if !target.is_empty() {
        cmd.args(["--target", target]);
    }
    // A nested Cargo must have its own target directory while the outer build runs.
    let out = cmd.arg("--target-dir").arg(scratch).output().expect("cargo build --unit-graph");
    assert!(out.status.success(), "cargo build --unit-graph: {}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

fn build_units(bytes: &[u8]) -> Vec<Unit> {
    let graph = json::parse(bytes).expect("unit graph json");
    let raw = graph.get("units").expect("units").arr();
    let kinds = |i: usize| raw[i].get("target").expect("target").get("kind").expect("kind").arr();
    let lib_like = |i: usize| kinds(i).iter().any(|k|
        matches!(k.str(), "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro"));
    let pkg_id = |i: usize| raw[i].get("pkg_id").expect("pkg_id").str();
    let deps = |i: usize| raw[i].get("dependencies").expect("dependencies").arr().iter().map(|d| d.get("index").expect("dependency index").num() as usize);
    let roots = graph.get("roots").expect("roots").arr().iter().map(|r| r.num() as usize);
    let mut stack: Vec<usize> = roots.clone().collect();
    let mut target_side = vec![false; raw.len()];
    while let Some(i) = stack.pop() {
        if std::mem::replace(&mut target_side[i], true) { continue; }
        if !kinds(i).iter().any(|k| matches!(k.str(), "proc-macro" | "custom-build")) {
            stack.extend(deps(i));
        }
    }

    let mut kept: Vec<_> = (0..raw.len()).filter(|&i|
        raw[i].get("mode").expect("mode").str() == "build" && lib_like(i)).collect();
    let mut represented: std::collections::HashSet<_> = kept.iter().map(|&i| pkg_id(i)).collect();
    // A package without a build-mode library uses its first lib-like root, or its first root.
    for i in roots.clone().filter(|&i| lib_like(i)).chain(roots) {
        if represented.insert(pkg_id(i)) {
            kept.push(i);
        }
    }
    // Number the selected units first so an edge may point forward or back.
    let mut index = vec![None; raw.len()];
    for (n, &i) in kept.iter().enumerate() {
        index[i] = Some(n);
    }
    kept.into_iter().map(|i| Unit {
        pkg_id: pkg_id(i).to_owned(),
        proc_macro: kinds(i).iter().any(|k| k.str() == "proc-macro"),
        features: raw[i].get("features").expect("features").arr().iter().map(|f| f.str().to_owned()).collect(),
        deps: deps(i).filter_map(|d| index[d]).collect(),
        target_side: target_side[i],
    }).collect()
}

fn enabled_features(declared: &[String]) -> Vec<String> {
    declared.iter().filter(|name| {
        let key = format!("CARGO_FEATURE_{}", name.to_uppercase().replace('-', "_"));
        std::env::var_os(key).is_some()
    }).cloned().collect()
}

/// The folder a path ID names. Its fragment can be either a version or a name and version.
fn id_folder(pkg_id: &str) -> Option<PathBuf> {
    let url = pkg_id.strip_prefix("path+file://")?;
    let (path, _) = url.rsplit_once('#').expect("path package ID fragment");
    let mut decoded = Vec::with_capacity(path.len());
    let mut i = 0;
    while i < path.len() {
        let byte = path.as_bytes()[i];
        if byte == b'%' {
            if let Some(b) = path.get(i + 1..i + 3).and_then(|s| u8::from_str_radix(s, 16).ok()) {
                decoded.push(b);
                i += 3;
                continue;
            }
        }
        decoded.push(byte);
        i += 1;
    }
    let path = std::str::from_utf8(&decoded).expect("UTF-8 package directory");
    // A drive letter in a Windows file URL has a leading slash.
    if cfg!(windows) && decoded.len() >= 4 && decoded[0] == b'/' && decoded[1].is_ascii_alphabetic() && &decoded[2..4] == b":/" {
        Some(PathBuf::from(&path[1..]))
    } else {
        Some(PathBuf::from(path))
    }
}

/// The package's library graph in this Relax build or in `cargo build -p <package>`.
/// Under Cargo a script cannot see which other packages the command selects, so features
/// unified by a multi-package or workspace build can differ from the single-package stamp.
pub fn graph(dir: &Path) -> Graph {
    let target = std::env::var("TARGET").unwrap_or_default();
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let scratch = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("unit-graph");
    println!("cargo:rerun-if-env-changed=RELAX_UNIT_GRAPH");
    let units = std::env::var_os("RELAX_UNIT_GRAPH").filter(|p| !p.is_empty()).map(PathBuf::from);
    graph_with(dir, &cargo, &target, None, &scratch, units.as_deref())
}

pub(super) fn graph_with(dir: &Path, cargo: &str, target: &str, features: Option<&[String]>, scratch: &Path, units_file: Option<&Path>) -> Graph {
    let manifest = dir.join("Cargo.toml");
    let mut command = Command::new(cargo);
    command.args(["metadata", "--format-version", "1", "--offline", "--all-features"]);
    if !target.is_empty() {
        command.args(["--filter-platform", target]);
    }
    let out = command.arg("--manifest-path").arg(&manifest)
        .output()
        .expect("cargo metadata");
    assert!(out.status.success(), "cargo metadata: {}", String::from_utf8_lossy(&out.stderr));
    let m = json::parse(&out.stdout).expect("cargo metadata json");
    let packages = m.get("packages").expect("packages").arr();
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let mut by_dir = HashMap::new();
    let mut by_id = HashMap::new();
    for (i, p) in packages.iter().enumerate() {
        let path = Path::new(p.get("manifest_path").expect("manifest_path").str());
        by_dir.insert(canon(path.parent().expect("package directory")), i);
        by_id.insert(p.get("id").expect("package id").str(), i);
    }
    let &root_meta = by_dir.get(&canon(dir))
        .unwrap_or_else(|| panic!("{} is not in its cargo metadata", manifest.display()));
    let root = &packages[root_meta];
    let package = root.get("name").expect("package name").str();
    let declared = if units_file.is_none() && features.is_none() {
        let json::Json::Obj(names) = root.get("features").expect("features") else { panic!("expected a feature table") };
        names.iter().map(|(name, _)| name.clone()).collect()
    } else {
        Vec::new()
    };
    let bytes = unit_graph_json(units_file, cargo, &manifest, package, target, features, &declared, scratch);
    let units = build_units(&bytes);
    let meta: Vec<usize> = units.iter().map(|u| {
        let entry = match id_folder(&u.pkg_id) {
            Some(folder) => by_dir.get(&canon(&folder)),
            None => by_id.get(u.pkg_id.as_str()),
        };
        *entry.unwrap_or_else(|| panic!("{} is missing from cargo metadata", u.pkg_id))
    }).collect();
    let mut indices = HashMap::<usize, usize>::new();
    let mut selected = Vec::<usize>::new();
    for (ui, u) in units.iter().enumerate() {
        if let Some(&i) = indices.get(&meta[ui]) {
            if u.target_side {
                assert!(!units[selected[i]].target_side, "multiple target-side library units for {}", u.pkg_id);
                selected[i] = ui;
            }
        } else {
            indices.insert(meta[ui], selected.len());
            selected.push(ui);
        }
    }
    let pkgs = selected.into_iter().map(|ui| {
        let u = &units[ui];
        let p = &packages[meta[ui]];
        let manifest = Path::new(p.get("manifest_path").expect("manifest_path").str());
        SrcPkg {
            name: p.get("name").expect("name").str().to_owned(),
            version: p.get("version").expect("version").str().to_owned(),
            dir: manifest.parent().expect("package directory").to_string_lossy().into_owned(),
            features: u.features.clone(),
            deps: u.deps.iter().map(|&d| indices[&meta[d]]).collect(),
            proc_macro: u.proc_macro,
        }
    }).collect();
    if let Some(ws) = m.get("workspace_root") {
        println!("cargo:rerun-if-changed={}/Cargo.toml", ws.str());
    }
    let root = *indices.get(&root_meta).unwrap_or_else(|| match units_file {
        Some(path) => panic!("{package} ({}) is missing from unit graph {}", manifest.display(), path.display()),
        None => panic!("{package} ({}) is missing from cargo's unit graph", manifest.display()),
    });
    Graph { pkgs, root }
}

impl Graph {
    /// The packages `root` reaches, itself included.
    pub fn closure(&self, root: usize) -> Vec<usize> {
        let mut seen = vec![false; self.pkgs.len()];
        let mut stack = vec![root];
        let mut out = Vec::new();
        while let Some(i) = stack.pop() {
            if std::mem::replace(&mut seen[i], true) {
                continue;
            }
            out.push(i);
            stack.extend(self.pkgs[i].deps.iter().copied());
        }
        out
    }

    /// Prints RELAX_PROVENANCE for the package's closure and watches every file it hashes:
    /// each path package's Rust files, Cargo.toml and literal include targets, as
    /// srchash::compiled_files lists them. Unreferenced non-Rust files do not count.
    /// `extra` joins Relax's own part: inputs the binary depends on outside those files
    /// (the compiler's std digest).
    pub fn provenance(&self, relax_roots: &[&Path], extra: &str) -> String {
        let relax_roots: Vec<std::path::PathBuf> = relax_roots.iter().map(|r| r.canonicalize().unwrap_or_else(|_| r.to_path_buf())).collect();
        let mut relax = vec![{ let mut h = Fnv::new(); h.bytes(extra.as_bytes()); h.0 }];
        let mut host = Vec::new();
        for i in self.closure(self.root) {
            let p = &self.pkgs[i];
            if p.dir.contains("/.cargo/") {
                continue;
            }
            let files = srchash::compiled_files(Path::new(&p.dir));
            let mut h = Fnv::new();
            h.bytes(p.name.as_bytes());
            for (rel, f) in &files {
                println!("cargo:rerun-if-changed={}", f.display());
                h.bytes(rel.as_bytes());
                h.bytes(&std::fs::read(f).expect("read package file"));
            }
            let dir = Path::new(&p.dir).canonicalize().unwrap_or_else(|_| p.dir.clone().into());
            if relax_roots.iter().any(|r| dir.starts_with(r)) { relax.push(h.0) } else { host.push(h.0) }
        }
        format!("makepad {} jit {}", stamp(host), stamp(relax))
    }
}

/// FNV-1a, each piece length-prefixed.
struct Fnv(u64);

impl Fnv {
    fn new() -> Fnv {
        Fnv(0xcbf2_9ce4_8422_2325)
    }
    fn bytes(&mut self, b: &[u8]) {
        for x in (b.len() as u64).to_le_bytes().iter().chain(b) {
            self.0 ^= *x as u64;
            self.0 = self.0.wrapping_mul(0x100_0000_01b3);
        }
    }
}

fn stamp(mut parts: Vec<u64>) -> String {
    parts.sort_unstable();
    let mut h = Fnv::new();
    for x in parts {
        h.bytes(&x.to_le_bytes());
    }
    format!("{:012x}", h.0 >> 16)
}
