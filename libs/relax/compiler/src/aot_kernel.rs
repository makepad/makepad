//! Bare-metal kernel compilation. Addresses remain symbolic until the final target layout.

use crate::ast::{AsmDir, AsmOp, ExprKind, ItemKind, ASM_ATT_SYNTAX, ASM_RAW, NO_MAC_ARGS};
use crate::cfg::CfgSet;
use crate::jit::{FnKey, Unit};
use crate::program::{DefId, DefKind, Program};
use crate::syms::SymKind;
use relax_backend::{asm, rir, standalone};
use relax_base::toml::{parse_toml, Toml, TomlTable};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KernelArch { Aarch64, X86_64 }

impl KernelArch {
    fn triple(self) -> &'static str {
        match self { Self::Aarch64 => "aarch64-unknown-none", Self::X86_64 => "x86_64-unknown-none" }
    }
    fn asm(self) -> asm::TargetArch {
        match self { Self::Aarch64 => asm::TargetArch::Arm64, Self::X86_64 => asm::TargetArch::X64 }
    }
    fn emitter(self) -> standalone::AotArch {
        match self { Self::Aarch64 => standalone::AotArch::Aarch64, Self::X86_64 => standalone::AotArch::X86_64 }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KernelFormat { Elf64, Arm64LinuxImage }

#[derive(Clone, Debug)]
pub struct KernelDep {
    pub name: String,
    pub root: String,
    pub edition: u32,
    pub deps: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct KernelBuildSpec {
    pub arch: KernelArch,
    pub format: KernelFormat,
    pub link_base: u64,
    pub entry_symbol: String,
    pub root_crate_name: String,
    pub root_path: String,
    pub edition: u32,
    pub extra_cfgs: Vec<String>,
    pub deps: Vec<KernelDep>,
    pub core_root: Option<String>,
    pub alloc_root: Option<String>,
    pub linker_symbols: BTreeMap<String, u64>,
}

struct KernelPackage {
    name: String,
    edition: u32,
    lib_name: String,
    lib_path: PathBuf,
    has_lib: bool,
    bin: Option<(String, PathBuf)>,
    features: TomlTable,
    deps: BTreeMap<String, KernelEdge>,
}

struct KernelEdge {
    manifest: PathBuf,
    features: BTreeSet<String>,
    optional: bool,
    defaults: bool,
}

fn kernel_manifest_path(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize().map_err(|e| format!("{}: {e}", path.display()))
}

impl KernelPackage {
    fn read(path: &Path, arch: KernelArch, root: bool) -> Result<Self, String> {
        let dir = path.parent().ok_or("kernel manifest has no directory")?;
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let doc = parse_toml(&text).map_err(|e| e.to_string())?;
        let package = doc.get_path(&["package", "name"]).and_then(Toml::as_str).ok_or("missing package.name")?;
        let name = package.replace('-', "_");
        let ed = doc.get_path(&["package", "edition"]).map(|v| v.as_str().ok_or("invalid package.edition")).transpose()?.unwrap_or("2015");
        let ed = edition(package, ed.parse().map_err(|_| format!("invalid edition {ed}"))?)? as u32;
        let target = |table: Option<&TomlTable>, default_src: &str| {
            let field = |key| table.and_then(|t| t.get(key)).and_then(Toml::as_str);
            (field("name").unwrap_or(package).replace('-', "_"), dir.join(field("path").unwrap_or(default_src)))
        };
        let lib = doc.root.get("lib").map(|v| v.as_table().ok_or("invalid [lib]")).transpose()?;
        let (lib_name, lib_path) = target(lib, "src/lib.rs");
        let has_lib = lib.is_some() || lib_path.is_file();
        let bin = if root {
            let bins = doc.root.get("bin").map(|v| v.as_array_of_tables().ok_or("invalid [[bin]]")).transpose()?.unwrap_or(&[]);
            match bins {
                [] => Some(target(None, "src/main.rs")),
                [bin] => Some(target(Some(bin), "src/main.rs")),
                _ => return Err("ambiguous kernel binary target".into()),
            }
        } else {
            None
        };
        let mut deps = BTreeMap::new();
        let mut scan = |table: &TomlTable, active: bool| -> Result<(), String> {
            for kind in ["dependencies", "dev-dependencies", "build-dependencies"] {
                let Some(values) = table.get(kind) else { continue };
                for (key, dep) in values.as_table().ok_or_else(|| format!("invalid {kind}"))? {
                    let invalid = || format!("{key}: kernel dependency must have a local path");
                    let dep = dep.as_table().filter(|d| !d.contains_key("git")).ok_or_else(invalid)?;
                    let local = dep.get("path").and_then(Toml::as_str)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| format!("{key}: kernel dependency must have a local path"))?;
                    if active && kind == "dependencies" {
                        let requested = dep.get("features")
                            .map(|v| v.as_array().ok_or("invalid dependency features")).transpose()?.unwrap_or(&[]);
                        let features = requested.iter().map(|v| v.as_str().map(str::to_owned).ok_or("invalid feature name"))
                            .collect::<Result<Vec<_>, _>>()?;
                        let edge = deps.entry(key.clone()).or_insert_with(|| KernelEdge {
                            manifest: dir.join(local).join("Cargo.toml"), features: BTreeSet::new(),
                            optional: true, defaults: false,
                        });
                        edge.features.extend(features);
                        edge.optional &= dep.get("optional").and_then(Toml::as_bool) == Some(true);
                        edge.defaults |= dep.get("default-features").and_then(Toml::as_bool) != Some(false);
                    }
                }
            }
            Ok(())
        };
        scan(&doc.root, true)?;
        let arch_name = match arch { KernelArch::Aarch64 => "aarch64", KernelArch::X86_64 => "x86_64" };
        if let Some(targets) = doc.root.get("target") {
            for (condition, values) in targets.as_table().ok_or("invalid target table")? {
                let compact: String = condition.chars().filter(|c| !c.is_whitespace()).collect();
                let enabled = if let Some(a) = compact.strip_prefix("cfg(target_arch=\"").and_then(|s| s.strip_suffix("\")")) {
                    a == arch_name
                } else if compact == "cfg(makepad_os)" {
                    // the hosted std shim: a bare-metal kernel has no std to give it
                    false
                } else if condition.starts_with("cfg(") {
                    return Err(format!("unsupported kernel dependency condition {condition}"));
                } else {
                    condition == arch.triple()
                };
                scan(values.as_table().ok_or("invalid target dependencies")?, enabled)?;
            }
        }
        let features = doc.root.get("features").map(|v| v.as_table().ok_or("invalid [features]")).transpose()?.cloned().unwrap_or_default();
        Ok(Self { name, edition: ed, lib_name, lib_path, has_lib, bin, features, deps })
    }

    /// Expand this package's local switches and pass dependency features to their owners.
    fn resolve(&self, requested: &BTreeSet<String>) -> Result<(BTreeSet<String>, BTreeMap<PathBuf, BTreeSet<String>>), String> {
        let mut pending: Vec<_> = requested.iter().map(String::as_str).collect();
        let mut local = BTreeSet::new();
        let mut active = BTreeSet::new();
        let mut forwarded = BTreeMap::<_, BTreeSet<String>>::new();
        while let Some(feature) = pending.pop() {
            if let Some(dep) = feature.strip_prefix("dep:") {
                active.insert(dep);
            } else if let Some((dep, child)) = feature.split_once('/') {
                let name = dep.trim_end_matches('?');
                if dep == name { active.insert(name); }
                forwarded.entry(name).or_default().insert(child.to_owned());
            } else if let Some(values) = self.features.get(feature) {
                if !local.insert(feature.to_owned()) { continue; }
                for value in values.as_array().ok_or("invalid feature list")? {
                    pending.push(value.as_str().ok_or("invalid feature name")?);
                }
            } else if self.deps.get(feature).is_some_and(|edge| edge.optional) {
                active.insert(feature);
                local.insert(feature.to_owned());
            } else if feature != "default" {
                return Err(format!("{}: unknown feature {feature:?}", self.name));
            }
        }
        let mut edges = BTreeMap::<_, BTreeSet<_>>::new();
        for (name, edge) in &self.deps {
            if edge.optional && !active.contains(name.as_str()) { continue; }
            let child = edges.entry(kernel_manifest_path(&edge.manifest)?).or_default();
            child.extend(edge.features.iter().cloned());
            if edge.defaults { child.insert("default".into()); }
            child.extend(forwarded.remove(name.as_str()).unwrap_or_default());
        }
        Ok((local, edges))
    }
}

impl KernelBuildSpec {
    /// Resolve the kernel binary, its package library and its local dependencies for `arch`.
    pub fn from_cargo_manifest(
        manifest_path: &Path, arch: KernelArch, format: KernelFormat, link_base: u64,
        entry_symbol: &str, features: &[&str], std_root: &Path,
    ) -> Result<Self, String> {
        let root_path = kernel_manifest_path(manifest_path)?;
        let mut packages = BTreeMap::new();
        let mut requests = BTreeMap::<PathBuf, BTreeSet<String>>::new();
        let root_features = requests.entry(root_path.clone()).or_default();
        root_features.insert("default".into());
        root_features.extend(features.iter().map(|name| name.to_string()));
        let mut pending = vec![root_path.clone()];
        let mut resolved = BTreeMap::new();
        while let Some(path) = pending.pop() {
            if !packages.contains_key(&path) {
                let pkg = KernelPackage::read(&path, arch, path == root_path)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                packages.insert(path.clone(), pkg);
            }
            let (local, edges) = packages[&path].resolve(&requests[&path])?;
            for (child, features) in &edges {
                let new = !requests.contains_key(child);
                let requested = requests.entry(child.clone()).or_default();
                if new || !features.is_subset(requested) {
                    requested.extend(features.iter().cloned());
                    pending.push(child.clone());
                }
            }
            resolved.insert(path, (local, edges));
        }
        let root = &packages[&root_path];
        let (bin_name, bin_path) = root.bin.as_ref().ok_or("missing kernel binary")?;
        let src_path = |p: &Path| p.to_str().map(str::to_owned).ok_or_else(|| format!("non-UTF-8 kernel source path: {}", p.display()));
        let mut enabled = BTreeSet::new();
        let mut deps = Vec::new();
        for (path, pkg) in &packages {
            let (local, edges) = &resolved[path];
            enabled.extend(local.iter().map(|feature| format!("feature=\"{feature}\"")));
            let names = edges.keys().map(|child| packages[child].lib_name.clone()).collect();
            if path == &root_path && !pkg.has_lib { continue; }
            if !pkg.has_lib { return Err(format!("{}: dependency has no library", path.display())); }
            deps.push(KernelDep { name: pkg.lib_name.clone(), root: src_path(&pkg.lib_path)?, edition: pkg.edition, deps: names });
        }
        Ok(Self {
            arch, format, link_base, entry_symbol: entry_symbol.into(), root_crate_name: bin_name.clone(),
            root_path: src_path(bin_path)?, edition: root.edition, extra_cfgs: enabled.into_iter().collect(), deps,
            core_root: Some(src_path(&std_root.join("core/lib.rs"))?), alloc_root: Some(src_path(&std_root.join("alloc/lib.rs"))?),
            linker_symbols: BTreeMap::new(),
        })
    }
}

pub struct KernelArtifact {
    pub bytes: Vec<u8>,
    pub entry_va: u64,
    pub link_base: u64,
    pub image_size: u64,
    pub functions_compiled_o3: usize,
    pub asm_blocks_assembled: usize,
    pub sections: Vec<SectionSummary>,
    pub symbols: BTreeMap<String, u64>,
    pub sha256: [u8; 32],
}

/// Counts body instances only once. Parsed definitions include the dependency graph.
#[derive(Debug, Default)]
pub struct KernelAuditReport {
    pub functions_parsed: usize,
    pub functions_typechecked: usize,
    /// Analysis MIR bodies that built and validated. Native emission consumes the typed body.
    pub functions_built_mir: usize,
    pub mir_diagnostics: Vec<String>,
    pub functions_lowered: usize,
    pub functions_emitted_o3: usize,
    pub asm_blocks_assembled: usize,
    pub asm_blocks_failed: usize,
    pub gaps: Vec<String>,
}

fn kernel_cfg(session: &Arc<crate::Session>, spec: &KernelBuildSpec) -> Result<CfgSet, String> {
    let mut set: Vec<String> = ["target_os=none", "target_env=", "target_abi=", "target_vendor=unknown",
        "target_pointer_width=64", "target_endian=little", "panic=abort"].iter().map(|s| s.to_string()).collect();
    let arch = match spec.arch {
        KernelArch::Aarch64 => ["target_arch=aarch64", "target_feature=neon"],
        KernelArch::X86_64 => ["target_arch=x86_64", "target_feature=fxsr"],
    };
    set.extend(arch.map(String::from));
    for n in ["8", "16", "32", "64", "ptr", "128"] {
        if n == "128" && spec.arch == KernelArch::X86_64 { continue; }
        set.push(format!("target_has_atomic={n}"));
        set.push(format!("target_has_atomic_primitive_alignment={n}"));
    }
    for cfg in &spec.extra_cfgs {
        let cfg = match cfg.split_once('=') {
            Some((name, value)) => format!("{}={}", name.trim(), value.trim().trim_matches('"')),
            None => cfg.trim().to_owned(),
        };
        let name = cfg.split('=').next().unwrap();
        if (name.starts_with("target_") || matches!(name, "panic" | "unix" | "windows")) && !set.contains(&cfg) {
            return Err(format!("cfg {cfg:?} conflicts with {}", spec.arch.triple()));
        }
        if !cfg.is_empty() && !set.contains(&cfg) { set.push(cfg); }
    }
    Ok(CfgSet { session: session.clone(), set })
}

fn load_graph(session: &Arc<crate::Session>, spec: &KernelBuildSpec) -> Result<(Program, Option<u32>, Option<u32>, u32), String> {
    if matches!(spec.root_crate_name.as_str(), "" | "core" | "alloc") { return Err("the kernel needs a distinct root crate name".into()); }
    let cfg = kernel_cfg(session, spec)?;
    let mut prog = Program::new(session);
    let mut libraries = Vec::new();
    let mut loaded = BTreeMap::new();
    let core = spec.core_root.as_ref().map(|path| {
        prog.load_crate_deferred("core", path, 2021, cfg.clone(), Vec::new())
    }).transpose()?;
    if let Some(id) = core {
        libraries.push((prog.syms.intern("core"), id));
        loaded.insert("core", id);
    }
    let mut builtins = None;
    if let Some(core_path) = &spec.core_root {
        if !spec.deps.iter().any(|d| d.name == "compiler_builtins") {
            let candidate = std::path::Path::new(core_path)
                .parent()
                .and_then(|p| p.parent())
                .map(|p| p.join("compiler_builtins/src/lib.rs"));
            if let Some(path) = candidate.filter(|p| p.exists()) {
                let id = prog.load_crate_deferred("compiler_builtins", path.to_str().unwrap(), 2021, cfg.clone(), libraries.clone())?;
                builtins = Some(id);
            }
        }
    }
    if let Some(path) = &spec.alloc_root {
        if core.is_none() { return Err("alloc requires a core crate".into()); }
        let id = prog.load_crate_deferred("alloc", path, 2021, cfg.clone(), libraries.clone())?;
        libraries.push((prog.syms.intern("alloc"), id));
        loaded.insert("alloc", id);
    }
    let mut names = BTreeSet::from(["core", "alloc", spec.root_crate_name.as_str()]);
    for dep in &spec.deps {
        if !names.insert(&dep.name) { return Err(format!("duplicate kernel crate {}", dep.name)); }
    }
    let mut remaining: Vec<_> = spec.deps.iter().collect();
    while !remaining.is_empty() {
        let i = remaining.iter().position(|dep| dep.deps.iter().all(|n| loaded.contains_key(n.as_str())))
            .ok_or_else(|| format!("unresolved or cyclic kernel crate dependencies: {}", remaining.iter().map(|d| format!("{} -> {:?}", d.name, d.deps)).collect::<Vec<_>>().join(", ")))?;
        let dep = remaining.remove(i);
        let mut deps = libraries.clone();
        for n in &dep.deps {
            let item = (prog.syms.intern(n), loaded[n.as_str()]);
            if !deps.contains(&item) { deps.push(item); }
        }
        let ed = edition(&dep.name, dep.edition)?;
        let id = prog.load_crate_deferred(&dep.name, &dep.root, ed, cfg.clone(), deps)?;
        if dep.name == "compiler_builtins" {
            builtins = Some(id);
        }
        loaded.insert(dep.name.as_str(), id);
    }
    let deps = loaded.into_iter().map(|(n, id)| (prog.syms.intern(n), id)).collect();
    let id = prog.load_crate_deferred(&spec.root_crate_name, &spec.root_path, edition(&spec.root_crate_name, spec.edition)?, cfg, deps)?;
    prog.prelude_crate = core;
    prog.resolve_imports();
    Ok((prog, core, builtins, id))
}

fn edition(name: &str, value: u32) -> Result<u16, String> {
    match value {
        2015 | 2018 | 2021 | 2024 => Ok(value as u16),
        _ => Err(format!("{name}: invalid edition {value}")),
    }
}

/// Attributes as collected on the actual item, including Rust 2024 unsafe attributes.
fn attr(prog: &Program, d: DefId, key: &str) -> Option<String> {
    let def = prog.def(d);
    let file = &prog.files[def.file as usize];
    for a in file.ast.list(file.ast.item(def.item).attrs) {
        let mut pos = a.toks.lo;
        if file.tok_text(pos) == "unsafe" && file.tok_text(pos + 1) == "(" { pos += 2; }
        if pos >= a.toks.hi || file.tok_text(pos) != key { continue; }
        if pos + 2 < a.toks.hi && file.tok_text(pos + 1) == "=" {
            return Some(crate::lit::unescape_str(file.tok_text(pos + 2)));
        }
        return Some(String::new());
    }
    None
}

fn def_symbol(prog: &Program, d: DefId) -> String {
    attr(prog, d, "export_name").or_else(|| attr(prog, d, "no_mangle").map(|_| prog.name(d).to_owned()))
        .unwrap_or_else(|| format!(".Lrust.{}", d.0))
}

fn slot_symbol(u: &Unit, id: u32) -> String {
    match u.fns[id as usize].key() {
        FnKey::Inst(d, args) if args.is_empty() => def_symbol(&u.prog, *d),
        _ => format!(".Lrust.fn.{id}"),
    }
}

fn asm_path(prog: &Program, file: u32, module: u32, expr: crate::ast::ExprId) -> Result<DefId,String> {
    let f = &prog.files[file as usize];
    let ExprKind::Path(path) = f.ast.expr(expr).kind() else { return Err("expected an assembly symbol path".into()); };
    let segments = crate::program::path_segs(prog, file, &path);
    let (last, prefix) = segments.split_last().ok_or("empty assembly symbol path")?;
    let def = if prefix.is_empty() && !path.global() {
        prog.lookup_in_scope(module, last.1, false)
    } else {
        prog.resolve_mod_path(module, path.global(), prefix, false, false).and_then(|d| prog.lookup_in_container(d, last.1, false))
    };
    def.ok_or_else(|| format!("undefined assembly operand {}", String::from_utf8_lossy(f.bytes(f.ast.expr(expr).lo, f.ast.expr_hi(expr)))))
}

/// A linked output section, including its zero-filled memory when applicable.
#[derive(Clone, Debug)]
pub struct SectionSummary {
    pub name: String,
    pub address: u64,
    pub size: u64,
    pub alignment: u64,
}

/// Target-independent materialized constant/static bytes with symbolic relocations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaterializedData {
    pub bytes: Vec<u8>,
    pub align: u32,
    pub writable: bool,
    pub relocs: Vec<DataReloc>,
}

/// A 64-bit pointer relocation inside [`MaterializedData`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataReloc {
    pub offset: u32,
    pub addend: i64,
    pub target: DataRelocTarget,
}

/// Target of a [`DataReloc`] inside target kernel image memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataRelocTarget {
    Static(DefId),
    Fn(u32),
    Foreign(String),
    AnonRodata(u32),
}

mod linker {
    use super::{KernelArch, KernelArtifact, KernelBuildSpec, KernelFormat, SectionSummary};
    use relax_backend::{asm, rir, standalone::AotObject};
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(Default)]
    pub(super) struct Inputs {
        pub objects: Vec<asm::Output>,
        pub functions: Vec<(String, String, AotObject)>,
        pub slots: BTreeMap<u32, String>,
        pub rir_symbols: BTreeMap<u32, String>,
        pub asm_blocks: usize,
    }

    fn named_object(name: String, section: String, bytes: Vec<u8>, align: u32, exec: bool) -> asm::Output {
        let bss = section == ".bss" || section.starts_with(".bss.");
        asm::Output {
            sections: vec![asm::Section { name: section, bytes, align, exec, bss }],
            defs: vec![asm::Def { name, section: 0, offset: 0, global: true }],
            fixups: Vec::new(), seh: Vec::new(),
        }
    }

    const PAGE: u64 = 4096;
    const MAX_KERNEL_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
    const HEAD: usize = 0;
    const START: usize = 1;
    const VECTORS: usize = 2;
    const TEXT: usize = 3;
    const RODATA: usize = 4;
    const DATA: usize = 5;
    const BSS: usize = 6;
    const NAMES: [&str; 7] = [".head.text", ".text._start", ".text.vectors", ".text", ".rodata", ".data", ".bss"];

    fn group(section: &asm::Section) -> Result<usize, String> {
        let name = &section.name;
        if section.exec {
            return Ok(match name.as_str() {
                ".head.text" => HEAD,
                ".text._start" => START,
                ".text.vectors" => VECTORS,
                _ => TEXT,
            });
        }
        let family = |stem: &str| name == stem || name.strip_prefix(stem).is_some_and(|s| s.starts_with('.'));
        if section.bss || family(".bss") || family(".sbss") {
            if section.bytes.iter().any(|b| *b != 0) {
                return Err(format!("initialized bytes in zero-fill section {name}"));
            }
            return Ok(BSS);
        }
        if family(".rodata") || family(".srodata") || family(".data.rel.ro") {
            return Ok(RODATA);
        }
        if family(".data") || family(".sdata") || family(".got") {
            return Ok(DATA);
        }
        Err(format!("unknown kernel section {name}"))
    }

    fn plus(a: u64, b: u64) -> Result<u64, String> {
        a.checked_add(b).ok_or_else(|| "kernel address overflow".into())
    }

    fn align(address: u64, alignment: u64) -> Result<u64, String> {
        if !alignment.is_power_of_two() {
            return Err(format!("invalid section alignment {alignment}"));
        }
        plus(address, address.wrapping_neg() & (alignment - 1))
    }

    fn offset(address: u64, addend: i64) -> Result<u64, String> {
        address.checked_add_signed(addend).ok_or_else(|| format!("address {address:#x} plus {addend} overflows"))
    }

    // Layout by output section first, retaining an address for each original input section.
    // In particular, identically named local labels in different objects never alias.
    struct Layout {
        addresses: Vec<Vec<u64>>,
        groups: Vec<SectionSummary>,
        end: u64,
        page_size: u64,
    }

    fn layout(spec: &KernelBuildSpec, objects: &[asm::Output]) -> Result<Layout, String> {
        let mut members: [Vec<(usize, usize)>; 7] = Default::default();
        let vector_align = if spec.arch == KernelArch::Aarch64 { 2048 } else { 1 };
        // Match linker/aarch64.ld unconditionally: ARM64 segments always align to 16 KiB
        // so one image runs on both 4 KiB (Rockchip) and 16 KiB (Apple Silicon) pages.
        let page_size = if spec.arch == KernelArch::Aarch64 { 16384 } else { PAGE };
        let mut aligns = [1, 1, vector_align, 1, page_size, page_size, page_size];
        let mut addresses = Vec::new();
        for (oi, object) in objects.iter().enumerate() {
            addresses.push(vec![0; object.sections.len()]);
            for (si, section) in object.sections.iter().enumerate() {
                let g = group(section)?;
                if !section.align.is_power_of_two() {
                    return Err(format!("invalid alignment in {}", section.name));
                }
                members[g].push((oi, si));
                aligns[g] = aligns[g].max(u64::from(section.align));
            }
        }
        let mut cursor = spec.link_base;
        let mut groups = Vec::with_capacity(NAMES.len());
        for (g, list) in members.into_iter().enumerate() {
            let start = align(cursor, aligns[g])?;
            if g == HEAD && !list.is_empty() && start != spec.link_base {
                return Err("link base does not satisfy .head.text alignment".into());
            }
            let mut here = start;
            for (oi, si) in list {
                let s = &objects[oi].sections[si];
                here = align(here, s.align.into())?;
                addresses[oi][si] = here;
                here = plus(here, s.bytes.len() as u64)?;
            }
            // The ARM bootstrap clears BSS with paired 64-bit stores.
            if g == BSS && spec.arch == KernelArch::Aarch64 { here = align(here, 16)?; }
            let size = here - start;
            if size > 0 || g >= RODATA { cursor = here; }
            groups.push(SectionSummary { name: NAMES[g].into(), address: start, size, alignment: aligns[g] });
        }
        Ok(Layout { addresses, groups, end: align(cursor, page_size)?, page_size })
    }

    /// The output sections' sizes and the largest input sections: what an oversized image holds.
    fn image_breakdown(objects: &[asm::Output], layout: &Layout) -> String {
        let mut inputs: Vec<_> = objects.iter().flat_map(|o| o.sections.iter().enumerate().map(move |(si, s)| {
            let def = o.defs.iter().find(|d| d.section as usize == si && d.offset == 0);
            (s.bytes.len(), def.map_or(&s.name, |d| &d.name))
        })).collect();
        inputs.sort_by(|a, b| b.0.cmp(&a.0));
        let groups = layout.groups.iter().filter(|g| g.size > 0).map(|g| format!("{} {:#x}", g.name, g.size));
        groups.chain(inputs.iter().take(8).map(|(size, name)| format!("{name} {size:#x}"))).collect::<Vec<_>>().join(", ")
    }

    fn symbol(table: &BTreeMap<String, u64>, name: &str) -> Result<u64, String> {
        table.get(name).copied().ok_or_else(|| format!("undefined kernel symbol `{name}`"))
    }

    fn insert(table: &mut BTreeMap<String, u64>, name: &str, value: u64) -> Result<(), String> {
        if table.insert(name.to_owned(), value).is_some() {
            return Err(format!("multiple definitions of kernel symbol `{name}`"));
        }
        Ok(())
    }

    // Keep an actual immutable pointer cell for a call emitted through a slot/body
    // word. Its pool relocation must point at the cell, whereas a direct call or a
    // function pointer (Thunk) resolves straight to the function's entry.
    fn make_cells(ids: BTreeSet<u32>, slots: &BTreeMap<u32, String>) -> Result<(asm::Output, BTreeMap<u32, u32>), String> {
        let mut offsets = BTreeMap::new();
        let mut bytes = Vec::new();
        let mut fixups = Vec::new();
        for id in ids {
            let name = slots.get(&id).ok_or_else(|| format!("no kernel function for slot {id}"))?.clone();
            let at = u32::try_from(bytes.len()).map_err(|_| "function pointer table exceeds relocation range")?;
            offsets.insert(id, at);
            bytes.extend_from_slice(&0u64.to_le_bytes());
            fixups.push(asm::Fixup { section: 0, at, kind: asm::FixKind::Abs64, target: asm::Value::Sym(asm::SymRef::Name(name), 0) });
        }
        let sections = vec![asm::Section { name: ".rodata".into(), align: 8, bytes, exec: false, bss: false }];
        Ok((asm::Output { sections, fixups, defs: Vec::new(), seh: Vec::new() }, offsets))
    }

    struct Symbols<'a> {
        globals: BTreeMap<String, u64>,
        locals: Vec<BTreeMap<String, u64>>,
        slots: &'a BTreeMap<u32, String>,
        rir_symbols: &'a BTreeMap<u32, String>,
        cells: BTreeMap<u32, u64>,
    }

    impl Symbols<'_> {
        fn rir(&self, reloc: rir::Reloc) -> Result<u64, String> {
            use rir::Reloc::*;
            match reloc {
                Sym(s) => {
                    let n = self.rir_symbols.get(&s.id).ok_or_else(|| format!("no kernel symbol for RIR symbol {}", s.id))?;
                    offset(symbol(&self.globals, n)?, s.off)
                }
                Slot(id) | Body(id) => self.cells.get(&id).copied().ok_or_else(|| format!("unresolved function cell {id}")),
                Thunk(id) | Call(id) => {
                    let n = self.slots.get(&id).ok_or_else(|| format!("no kernel function for slot {id}"))?;
                    symbol(&self.globals, n)
                }
                // Bare-metal code cannot inherit a pointer, TLS model, or exception
                // trampoline from the JIT process that is building the image.
                Value(_) | TlsKey | TlsSlow | Resume => Err(format!("host runtime relocation {reloc:?} in kernel code")),
            }
        }

        fn asm(&self, target: &asm::Value, oi: usize, layout: &Layout) -> Result<u64, String> {
            match target {
                asm::Value::Const(n) if *n >= i64::MIN as i128 && *n <= u64::MAX as i128 => Ok(*n as u64),
                asm::Value::Const(n) => Err(format!("assembly constant {n} exceeds an ELF64 word")),
                asm::Value::Sym(asm::SymRef::Sym(s), k) => offset(self.rir(rir::Reloc::Sym(*s))?, *k),
                asm::Value::Sym(asm::SymRef::Name(n), k) => offset(symbol(&self.globals, n)?, *k),
                asm::Value::Label(asm::LabelId::Named(n), k) => offset(symbol(&self.locals[oi], n)?, *k),
                asm::Value::Label(asm::LabelId::At(s, o), k) => {
                    let section = layout.addresses[oi].get(*s as usize).ok_or("bad section reference")?;
                    offset(plus(*section, u64::from(*o))?, *k)
                }
                asm::Value::Label(asm::LabelId::Local(n, _), _) => Err(format!("unresolved assembler local label {n}")),
            }
        }
    }

    fn write_u16(buf: &mut [u8], at: usize, v: u16) { buf[at..at + 2].copy_from_slice(&v.to_le_bytes()); }
    fn write_u32(buf: &mut [u8], at: usize, v: u32) { buf[at..at + 4].copy_from_slice(&v.to_le_bytes()); }
    fn write_u64(buf: &mut [u8], at: usize, v: u64) { buf[at..at + 8].copy_from_slice(&v.to_le_bytes()); }

    fn zeros(len: u64) -> Result<Vec<u8>, String> {
        let len = usize::try_from(len).map_err(|_| "kernel file exceeds host address space")?;
        let mut buf = Vec::new();
        buf.try_reserve_exact(len).map_err(|e| format!("cannot allocate kernel file: {e}"))?;
        buf.resize(len, 0);
        Ok(buf)
    }

    fn copy_sections(objects: &[asm::Output], layout: &Layout, base: u64, image: &mut [u8]) -> Result<(), String> {
        for (oi, obj) in objects.iter().enumerate() {
            for (si, sec) in obj.sections.iter().enumerate() {
                if sec.bytes.is_empty() || group(sec)? == BSS { continue; }
                let at = usize::try_from(layout.addresses[oi][si] - base).map_err(|_| "section exceeds host address space")?;
                let dest = image.get_mut(at..).and_then(|b| b.get_mut(..sec.bytes.len())).ok_or("section exceeds kernel file")?;
                dest.copy_from_slice(&sec.bytes);
            }
        }
        Ok(())
    }

    fn elf(spec: &KernelBuildSpec, layout: &Layout, entry: u64, objects: &[asm::Output]) -> Result<Vec<u8>, String> {
        let s = &layout.groups;
        let mut text_end = spec.link_base;
        for sec in &s[..=TEXT] {
            if sec.size > 0 { text_end = text_end.max(plus(sec.address, sec.size)?); }
        }
        let data = s[DATA].address;
        let data_len = s[DATA].size;
        let rw_end = layout.end;
        let segments = [
            (5u32, spec.link_base, text_end - spec.link_base, text_end - spec.link_base),
            (4, s[RODATA].address, s[RODATA].size, s[RODATA].size),
            (6, data, data_len, rw_end - data),
        ];
        // Put the ELF header outside the loaded image. Keeping a single offset
        // bias makes all segment offsets congruent to their VAs modulo PAGE.
        let bias = layout.page_size + (spec.link_base & (layout.page_size - 1));
        let mut file_size = bias;
        for &(_, addr, filesz, _) in &segments {
            file_size = file_size.max(plus(plus(bias, addr - spec.link_base)?, filesz)?);
        }
        let mut out = zeros(file_size)?;
        out[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        write_u16(&mut out, 16, 2);
        write_u16(&mut out, 18, if spec.arch == KernelArch::Aarch64 { 183 } else { 62 });
        write_u32(&mut out, 20, 1);
        write_u64(&mut out, 24, entry);
        write_u64(&mut out, 32, 64);
        write_u16(&mut out, 52, 64);
        write_u16(&mut out, 54, 56);
        write_u16(&mut out, 56, segments.len() as u16);
        for (i, (flags, addr, filesz, memsz)) in segments.into_iter().enumerate() {
            let ph = 64 + i * 56;
            write_u32(&mut out, ph, 1);
            write_u32(&mut out, ph + 4, flags);
            write_u64(&mut out, ph + 8, plus(bias, addr - spec.link_base)?);
            write_u64(&mut out, ph + 16, addr);
            write_u64(&mut out, ph + 24, addr);
            write_u64(&mut out, ph + 32, filesz);
            write_u64(&mut out, ph + 40, memsz);
            write_u64(&mut out, ph + 48, layout.page_size);
        }
        if spec.arch == KernelArch::X86_64 {
            // Fill inter-function alignment padding inside the executable segment with 1-byte NOPs
            // so linear instruction decoders and objdump see clean instructions end-to-end.
            let text_len = (text_end - spec.link_base) as usize;
            let start = bias as usize;
            out[start..start + text_len].fill(0x90);
        }
        copy_sections(objects, layout, spec.link_base, &mut out[bias as usize..])?;
        Ok(out)
    }

    pub(super) fn link(spec: &KernelBuildSpec, inputs: Inputs) -> Result<KernelArtifact, String> {
        let Inputs { mut objects, functions, slots, rir_symbols, asm_blocks } = inputs;
        let count = functions.len();
        let mut emitted = Vec::with_capacity(count);
        let mut indirect = BTreeSet::new();
        for (name, section, obj) in functions {
            if obj.text_len == 0 || obj.text_len as usize > obj.code.len() {
                return Err(format!("invalid emitted text length for {name}"));
            }
            for r in &obj.relocs {
                if let rir::Reloc::Slot(id) | rir::Reloc::Body(id) = r.target {
                    if r.kind != rir::RelocKind::Note { indirect.insert(id); }
                }
            }
            emitted.push((objects.len(), obj.relocs));
            objects.push(named_object(name, section, obj.code, 16, true));
        }
        let cell_object = objects.len();
        let (table, cell_offsets) = make_cells(indirect, &slots)?;
        if !cell_offsets.is_empty() { objects.push(table); }

        let layout = layout(spec, &objects)?;
        let mut symbols = Symbols { globals: BTreeMap::new(), locals: Vec::new(), slots: &slots, rir_symbols: &rir_symbols, cells: BTreeMap::new() };
        for (id, o) in cell_offsets {
            symbols.cells.insert(id, plus(layout.addresses[cell_object][0], o.into())?);
        }
        for (oi, object) in objects.iter().enumerate() {
            let mut locals = BTreeMap::new();
            for d in &object.defs {
                let sec = object.sections.get(d.section as usize).ok_or("invalid symbol section index")?;
                if d.offset as usize > sec.bytes.len() { return Err(format!("symbol {} outside {}", d.name, sec.name)); }
                let addr = plus(layout.addresses[oi][d.section as usize], d.offset.into())?;
                insert(&mut locals, &d.name, addr)?;
                if d.global { insert(&mut symbols.globals, &d.name, addr)?; }
            }
            symbols.locals.push(locals);
        }
        let groups = &layout.groups;
        let last_instruction = groups[..=TEXT].iter().filter(|s| s.size > 0).map(|s| s.address + s.size).max().unwrap_or(spec.link_base);
        let text_end = if spec.arch == KernelArch::Aarch64 { groups[RODATA].address } else { last_instruction };
        let rodata_end = if spec.arch == KernelArch::Aarch64 { groups[DATA].address } else { groups[RODATA].address + groups[RODATA].size };
        let image_size = layout.end - spec.link_base;
        if image_size > MAX_KERNEL_IMAGE_BYTES {
            return Err(format!("kernel image size {image_size:#x} exceeds maximum {MAX_KERNEL_IMAGE_BYTES:#x} (16 MiB): {}", image_breakdown(&objects, &layout)));
        }
        for (name, val) in [
            ("__kernel_start", spec.link_base), ("__text_start", spec.link_base), ("__text_end", text_end),
            ("__rodata_start", groups[RODATA].address), ("__rodata_end", rodata_end),
            ("__data_start", groups[DATA].address), ("__data_end", groups[DATA].address + groups[DATA].size),
            ("__bss_start", groups[BSS].address), ("__bss_end", groups[BSS].address + groups[BSS].size),
            ("__kernel_end", layout.end), ("__image_size", image_size),
        ] { insert(&mut symbols.globals, name, val)?; }
        if spec.arch == KernelArch::Aarch64 && !symbols.globals.contains_key("_head") {
            symbols.globals.insert("_head".into(), spec.link_base);
        }
        symbols.globals.extend(spec.linker_symbols.clone());
        let entry_va = symbol(&symbols.globals, &spec.entry_symbol)?;
        let in_code = objects.iter().enumerate().any(|(oi, obj)| obj.sections.iter().enumerate().any(|(si, sec)| {
            let start = layout.addresses[oi][si];
            sec.exec && entry_va >= start && entry_va - start < sec.bytes.len() as u64
        }));
        if !in_code || spec.arch == KernelArch::Aarch64 && entry_va % 4 != 0 {
            return Err(format!("kernel entry {} is outside aligned executable code", spec.entry_symbol));
        }
        for (oi, object) in objects.iter_mut().enumerate() {
            for f in &object.fixups {
                let sec = object.sections.get_mut(f.section as usize).ok_or("invalid fixup section index")?;
                if group(sec)? == BSS { return Err(format!("relocation in BSS section {}", sec.name)); }
                let pc = plus(layout.addresses[oi][f.section as usize], f.at.into())?;
                let target = symbols.asm(&f.target, oi, &layout)?;
                asm::patch(&mut sec.bytes, f.at as usize, f.kind, target as i64, pc as i64)
                    .map_err(|e| format!("{}+{:#x}: {e}", sec.name, f.at))?;
            }
        }
        for (oi, relocs) in emitted {
            let code = &mut objects[oi].sections[0].bytes;
            let base = layout.addresses[oi][0];
            for r in relocs {
                if r.kind == rir::RelocKind::Note { continue; }
                let value = symbols.rir(r.target)?;
                if matches!(r.kind, rir::RelocKind::A64Branch26 | rir::RelocKind::X64Branch32) {
                    let pc = base + u64::from(r.at) + if r.kind == rir::RelocKind::X64Branch32 { 4 } else { 0 };
                    if !rir::branch_reaches(r.kind, pc, value) {
                        return Err(format!("branch relocation {:?} target {value:#x} out of range from {pc:#x}", r.target));
                    }
                }
                rir::link(code, base, std::slice::from_ref(&r), &|_| value)?;
            }
        }
        let bytes = match spec.format {
            KernelFormat::Elf64 => elf(spec, &layout, entry_va, &objects)?,
            KernelFormat::Arm64LinuxImage => {
                if spec.arch != KernelArch::Aarch64 { return Err("Linux Image requires AArch64".into()); }
                if entry_va != spec.link_base {
                    return Err(format!("ARM64 Linux Image entry {} must be at offset zero", spec.entry_symbol));
                }
                let file_end = groups[..BSS].iter().filter(|s| s.size > 0).map(|s| s.address + s.size).max().unwrap_or(spec.link_base);
                let mut bytes = zeros(file_end - spec.link_base)?;
                copy_sections(&objects, &layout, spec.link_base, &mut bytes)?;
                if groups[HEAD].size < 64 || bytes.get(56..60) != Some(b"ARM\x64") {
                    return Err("invalid ARM64 Linux Image header in .head.text".into());
                }
                let size = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
                if size != 0 && size != image_size {
                    return Err(format!("ARM64 Image header size {size} differs from linked size {image_size}"));
                }
                write_u64(&mut bytes, 16, image_size);
                bytes
            }
        };
        let sha256 = relax_base::sha256::sha256(&bytes);
        Ok(KernelArtifact { bytes, link_base: spec.link_base, entry_va, image_size,
            functions_compiled_o3: count, asm_blocks_assembled: asm_blocks, symbols: symbols.globals, sha256, sections: layout.groups })
    }
}

fn asm_path_in_ns(prog: &Program, file: u32, module: u32, path: &crate::ast::Path, ns_type: bool) -> Option<DefId> {
    let segments = crate::program::path_segs(prog, file, path);
    let (last, prefix) = segments.split_last()?;
    if prefix.is_empty() && !path.global() {
        prog.lookup_in_scope(module, last.1, ns_type)
    } else {
        prog.resolve_mod_path(module, path.global(), prefix, false, false)
            .and_then(|d| prog.lookup_in_container(d, last.1, ns_type))
    }
}

fn asm_offset_of(unit: &mut Unit, file: u32, module: u32, bl: crate::ast::BlockId) -> Result<u64, String> {
    use crate::ast::{GenericArgKind, GenericArgsKind, Stmt, Ty as AstTy, UnOp};
    let stmts = unit.prog.files[file as usize].ast.stmts(bl).to_vec();
    let [Stmt::Let(r1), _, Stmt::Let(r3), _] = stmts.as_slice() else {
        return Err("unsupported offset_of! block structure".into());
    };
    let (init1, init3) = {
        let ast = &unit.prog.files[file as usize].ast;
        (ast.row(*r1).init.get().ok_or("missing offset_of! MaybeUninit init")?,
         ast.row(*r3).init.get().ok_or("missing offset_of! field address init")?)
    };
    // Extract `T` from `MaybeUninit::<T>::uninit()`.
    let container_ty = {
        let ast = &unit.prog.files[file as usize].ast;
        let ExprKind::Call(callee, _) = ast.expr(init1).kind() else {
            return Err("expected MaybeUninit::<T>::uninit() in offset_of!".into());
        };
        let ExprKind::Path(path) = ast.expr(callee).kind() else {
            return Err("expected path in offset_of! MaybeUninit call".into());
        };
        let mut ast_ty = None;
        for &seg in ast.segs(path.segs) {
            if let Some(ga) = ast.gargs(ast.seg_args(seg)) {
                if let GenericArgsKind::Angle(list) = ga.kind() {
                    for arg in ast.list(list) {
                        if let GenericArgKind::Type(t) = arg.kind() {
                            ast_ty = Some(t);
                            break;
                        }
                    }
                }
            }
        }
        let ast_ty = ast_ty.ok_or("missing container type in offset_of!")?;
        let AstTy::Path(tpath) = *ast.ty(ast_ty) else {
            return Err("unsupported non-path type in offset_of!".into());
        };
        let def = asm_path_in_ns(&unit.prog, file, module, &tpath, true)
            .ok_or_else(|| "undefined container type in offset_of!".to_string())?;
        match unit.prog.def(def).kind {
            DefKind::Struct | DefKind::Enum | DefKind::Union => {
                let empty = unit.tcx.tys.mk_list(&[]);
                unit.tcx.tys.intern(crate::types::TyKind::Adt(def, empty, crate::types::RegionArgsId::EMPTY))
            }
            DefKind::TypeAlias => unit.tcx.type_of(&unit.prog, def).map_err(|_| "unavailable type alias in offset_of!".to_string())?,
            _ => return Err("unsupported container def in offset_of!".into()),
        }
    };
    // Collect field chain from `unsafe { &raw const (*base).a.b }`.
    let place = {
        let ast = &unit.prog.files[file as usize].ast;
        let ExprKind::Unsafe(fb) = ast.expr(init3).kind() else {
            return Err("expected unsafe block in offset_of!".into());
        };
        let [Stmt::Expr(false, addr)] = ast.stmts(fb) else {
            return Err("expected field address expression in offset_of!".into());
        };
        let ExprKind::AddrOf(true, false, place) = ast.expr(*addr).kind() else {
            return Err("expected &raw const in offset_of!".into());
        };
        place
    };
    enum Step { Named(String), Index(u32) }
    let mut steps = Vec::new();
    let mut cur = place;
    loop {
        let f = &unit.prog.files[file as usize];
        match f.ast.expr(cur).kind() {
            ExprKind::Paren(inner) => cur = inner,
            ExprKind::Unary(UnOp::Deref, _) => break,
            ExprKind::Field(base, ident) => {
                steps.push(Step::Named(f.text(ident).to_string()));
                cur = base;
            }
            ExprKind::TupleField(base, idx) => {
                steps.push(Step::Index(idx));
                cur = base;
            }
            _ => return Err("unsupported field projection in offset_of!".into()),
        }
    }
    steps.reverse();
    let mut cur_ty = container_ty;
    let mut total = 0u64;
    let tenv = crate::tcx::TypingEnv::fully_monomorphized(&unit.prog);
    for step in steps {
        let (off, next_ty) = match unit.tcx.tys.kind(cur_ty).clone() {
            crate::types::TyKind::Adt(adt_def, args, _) => {
                let adt = unit.tcx.adts.get(&adt_def).cloned().ok_or("missing ADT in offset_of!")?;
                if adt.is_enum { return Err("enum offset_of! unsupported in global_asm!".into()); }
                let fi = match step {
                    Step::Index(i) => i,
                    Step::Named(name) => {
                        let sym = unit.prog.syms.get(&name).ok_or_else(|| format!("unknown field `{name}` in offset_of!"))?;
                        adt.variants.first().and_then(|v| v.fields.iter().position(|f| f.name == sym))
                            .ok_or_else(|| format!("unknown field `{name}` in offset_of!"))? as u32
                    }
                };
                let off = if adt.is_union { 0 } else { *unit.layout_of(cur_ty).fields.get(fi as usize).ok_or("missing field layout in offset_of!")? };
                let ft = unit.tcx.field_ty(&unit.prog, tenv, adt_def, 0, fi, unit.tcx.tys.list(args));
                (off, ft)
            }
            crate::types::TyKind::Tuple(ts) => {
                let Step::Index(fi) = step else { return Err("named field on tuple in offset_of!".into()); };
                let off = *unit.layout_of(cur_ty).fields.get(fi as usize).ok_or("missing tuple field layout")?;
                let ft = *unit.tcx.tys.list(ts).get(fi as usize).ok_or("missing tuple field type")?;
                (off, ft)
            }
            _ => return Err("offset_of! base is not a struct or tuple".into()),
        };
        total = total.checked_add(u64::from(off)).ok_or("offset_of! overflow")?;
        cur_ty = next_ty;
    }
    Ok(total)
}

fn asm_const_val(
    unit: &mut Unit,
    file: u32,
    module: u32,
    expr: crate::ast::ExprId,
    expected_ty: Option<crate::types::TyId>,
) -> Result<(Vec<u8>, crate::types::TyId), String> {
    use crate::types::TyKind;
    let kind = unit.prog.files[file as usize].ast.expr(expr).kind();
    match kind {
        ExprKind::Paren(inner) => asm_const_val(unit, file, module, inner, expected_ty),
        ExprKind::Path(_) => {
            let d = asm_path(&unit.prog, file, module, expr)?;
            match unit.prog.def(d).kind {
                DefKind::Variant => {
                    let parent = unit.prog.def(d).parent;
                    let vi = unit.prog.def(d).sub;
                    let empty = unit.tcx.tys.mk_list(&[]);
                    let ty = unit.tcx.tys.intern(TyKind::Adt(parent, empty, crate::types::RegionArgsId::EMPTY));
                    let bytes = crate::ctfe::eval_unit_adt(unit, ty, vi)
                        .ok_or_else(|| format!("cannot materialize enum variant `{}`", unit.prog.def_path(d)))?;
                    Ok((bytes, ty))
                }
                DefKind::Struct => {
                    let empty = unit.tcx.tys.mk_list(&[]);
                    let ty = unit.tcx.tys.intern(TyKind::Adt(d, empty, crate::types::RegionArgsId::EMPTY));
                    let bytes = crate::ctfe::eval_unit_adt(unit, ty, 0)
                        .ok_or_else(|| format!("cannot materialize unit struct `{}`", unit.prog.def_path(d)))?;
                    Ok((bytes, ty))
                }
                DefKind::Const | DefKind::AssocConst => {
                    let ty = unit.tcx.const_ty(&unit.prog, d).ok_or("assembly constant has no inferred type")?;
                    let addr = unit.const_addr(d, Vec::new())
                        .ok_or_else(|| format!("assembly constant `{}` failed target-only CTFE", unit.prog.def_path(d)))?;
                    let sz = unit.layout_of(ty).size as usize;
                    let bytes = unsafe { std::slice::from_raw_parts(addr as *const u8, sz) }.to_vec();
                    Ok((bytes, ty))
                }
                _ => Err(format!("unsupported assembly constant path `{}`", unit.prog.def_path(d))),
            }
        }
        ExprKind::Call(callee, arg_list) => {
            let d = asm_path(&unit.prog, file, module, callee)?;
            let sig = unit.tcx.fn_sig(&unit.prog, d).ok_or("missing signature for global_asm! const fn")?.clone();
            let params = sig.params(&unit.tcx.tys).to_vec();
            let ret = sig.ret;
            let arg_exprs = unit.prog.files[file as usize].ast.list(arg_list).to_vec();
            if arg_exprs.len() != params.len() {
                return Err(format!("wrong argument count calling `{}` in global_asm!", unit.prog.def_path(d)));
            }
            let mut vals = Vec::with_capacity(arg_exprs.len());
            for (ae, pt) in arg_exprs.into_iter().zip(params) {
                let (v, _) = asm_const_val(unit, file, module, ae, Some(pt))?;
                vals.push(v);
            }
            let bytes = crate::ctfe::eval_const_fn_call(unit, d, Vec::new(), vals, ret).ok_or_else(|| {
                let why = crate::ctfe::last_failure().unwrap_or_else(|| "unsupported const fn".into());
                format!("global_asm! const fn `{}` failed ({why})", unit.prog.def_path(d))
            })?;
            Ok((bytes, ret))
        }
        ExprKind::MethodCall(recv, row) => {
            let (recv_bytes, recv_ty) = asm_const_val(unit, file, module, recv, None)?;
            let (method_name, arg_exprs) = {
                let f = &unit.prog.files[file as usize];
                let r = f.ast.row(row);
                (f.seg_text(r.seg).to_string(), f.ast.list(r.args).to_vec())
            };
            let key = crate::tcx::ty_key(&unit.tcx.tys, recv_ty);
            let method_def = unit.tcx.inherent.get(&key).and_then(|imps| {
                imps.iter().flat_map(|&imp| unit.prog.impls[unit.prog.def(imp).sub as usize].items.iter().copied())
                    .find(|&it| unit.prog.def(it).kind == DefKind::AssocFn && unit.prog.name(it) == method_name)
            }).ok_or_else(|| format!("undefined inherent const method `{method_name}` in global_asm!"))?;
            let sig = unit.tcx.fn_sig(&unit.prog, method_def).ok_or("missing method signature")?.clone();
            let params = sig.params(&unit.tcx.tys).to_vec();
            let ret = sig.ret;
            if arg_exprs.len() + 1 != params.len() {
                return Err(format!("wrong argument count calling method `{method_name}` in global_asm!"));
            }
            let self_val = match unit.tcx.tys.kind(params[0]) {
                TyKind::Ref(..) => {
                    let l = unit.layout_of(recv_ty);
                    let a = if l.size == 0 {
                        l.align.max(1) as u64
                    } else {
                        unit.data(&recv_bytes, l.align.max(8) as u64, crate::syms::DataKind::Typed(recv_ty))
                    };
                    a.to_le_bytes().to_vec()
                }
                _ => recv_bytes,
            };
            let mut vals = Vec::with_capacity(params.len());
            vals.push(self_val);
            for (ae, pt) in arg_exprs.into_iter().zip(params.into_iter().skip(1)) {
                let (v, _) = asm_const_val(unit, file, module, ae, Some(pt))?;
                vals.push(v);
            }
            let bytes = crate::ctfe::eval_const_fn_call(unit, method_def, Vec::new(), vals, ret).ok_or_else(|| {
                let why = crate::ctfe::last_failure().unwrap_or_else(|| "unsupported const method".into());
                format!("global_asm! const method `{}` failed ({why})", unit.prog.def_path(method_def))
            })?;
            Ok((bytes, ret))
        }
        _ => {
            let v = asm_integer(unit, file, module, expr)?;
            let ty = expected_ty.unwrap_or(unit.tcx.tys.u64_);
            let sz = match unit.tcx.tys.kind(ty) {
                TyKind::Int(p) => unit.tcx.tys.int_info(*p).0 as usize,
                TyKind::Bool => 1,
                TyKind::Char => 4,
                _ => return Err("non-integer expected type for global_asm! literal".into()),
            };
            Ok((v.to_le_bytes()[..sz].to_vec(), ty))
        }
    }
}

fn decode_const_int(unit: &Unit, bytes: &[u8], ty: crate::types::TyId) -> Result<i128, String> {
    let crate::types::TyKind::Int(p) = unit.tcx.tys.kind(ty) else {
        return Err("assembly constant must have an integer type".into());
    };
    let (size, signed) = unit.tcx.tys.int_info(*p);
    let mut raw = [0u8; 16];
    let n = (size as usize).min(bytes.len());
    raw[..n].copy_from_slice(&bytes[..n]);
    let bits = u128::from_le_bytes(raw) as i128;
    Ok(if signed && size < 16 { let shift = 128 - size * 8; (bits << shift) >> shift } else { bits })
}

/// A `bool` term of an assembly constant (`true`, `cfg!(..)`, their negations), as rustc
/// expands `cfg!` by the crate's cfg; None for a term of another shape.
fn asm_bool(unit: &Unit, file: u32, module: u32, expr: crate::ast::ExprId) -> Option<bool> {
    let f = &unit.prog.files[file as usize];
    match f.ast.expr(expr).kind() {
        ExprKind::Lit(crate::ast::LitKind::Bool(v)) => Some(v),
        ExprKind::Paren(inner) => asm_bool(unit, file, module, inner),
        ExprKind::Unary(crate::ast::UnOp::Not, inner) => asm_bool(unit, file, module, inner).map(|v| !v),
        ExprKind::Mac(r) => {
            let m = f.ast.row(r);
            if !f.ast.segs(m.path.segs).last().is_some_and(|s| f.seg_text(*s) == "cfg") { return None; }
            let krate = unit.prog.mods[module as usize].krate;
            Some(crate::cfg::eval_tokens(f.src_view(), m.toks.lo as usize, m.toks.hi as usize, &unit.prog.crates[krate as usize].cfg))
        }
        _ => None,
    }
}

fn asm_integer(unit: &mut Unit, file: u32, module: u32, expr: crate::ast::ExprId) -> Result<i128, String> {
    if let Some(v) = asm_bool(unit, file, module, expr) { return Ok(v.into()); }
    let (kind, lo, hi) = {
        let f = &unit.prog.files[file as usize];
        let node = f.ast.expr(expr);
        (node.kind(), node.lo, f.ast.expr_hi(expr))
    };
    let parse_lit = |unit: &Unit, id: crate::ast::ExprId| {
        let f = &unit.prog.files[file as usize];
        crate::const_fold::parse_int_lit(&String::from_utf8_lossy(f.bytes(f.ast.expr(id).lo, f.ast.expr_hi(id))))
    };
    let block_value = |unit: &mut Unit, block| {
        let stmts = unit.prog.files[file as usize].ast.stmts(block).to_vec();
        match stmts.as_slice() {
            [crate::ast::Stmt::Expr(false, tail)] => asm_integer(unit, file, module, *tail),
            _ => Err("assembly constant block requires typed constant evaluation".into()),
        }
    };
    match kind {
        ExprKind::Lit(crate::ast::LitKind::Int) => parse_lit(unit, expr).map(|v| v as i128).ok_or("invalid assembly integer".into()),
        ExprKind::Unary(crate::ast::UnOp::Neg, inner) => {
            if matches!(unit.prog.files[file as usize].ast.expr(inner).kind(), ExprKind::Lit(crate::ast::LitKind::Int)) {
                parse_lit(unit, inner).and_then(|v| i128::try_from(v).ok()).and_then(i128::checked_neg).ok_or("invalid signed assembly integer".into())
            } else {
                asm_integer(unit, file, module, inner)?.checked_neg().ok_or("signed assembly integer overflow".into())
            }
        }
        ExprKind::Unary(crate::ast::UnOp::Not, inner) => Ok(!asm_integer(unit, file, module, inner)?),
        ExprKind::Binary(op, a, b) => {
            use crate::ast::BinOp;
            let x = asm_integer(unit, file, module, a)?;
            let y = asm_integer(unit, file, module, b)?;
            match op {
                BinOp::Add => x.checked_add(y).ok_or("assembly constant add overflow".into()),
                BinOp::Sub => x.checked_sub(y).ok_or("assembly constant sub overflow".into()),
                BinOp::Mul => x.checked_mul(y).ok_or("assembly constant mul overflow".into()),
                BinOp::Div => x.checked_div(y).ok_or("assembly constant div overflow".into()),
                BinOp::Rem => x.checked_rem(y).ok_or("assembly constant rem overflow".into()),
                BinOp::BitAnd => Ok(x & y),
                BinOp::BitOr => Ok(x | y),
                BinOp::BitXor => Ok(x ^ y),
                BinOp::Shl => Ok(x.wrapping_shl(y as u32)),
                BinOp::Shr => Ok(((x as u128).wrapping_shr(y as u32)) as i128),
                _ => Err("unsupported binary op in global_asm! constant".into()),
            }
        }
        ExprKind::Cast(inner, _) => asm_integer(unit, file, module, inner),
        ExprKind::Path(_) | ExprKind::Call(..) | ExprKind::MethodCall(..) => {
            let (bytes, ty) = asm_const_val(unit, file, module, expr, None)?;
            decode_const_int(unit, &bytes, ty)
        }
        ExprKind::ConstBlock(bl) => {
            if crate::ctfe::in_offset_of(&unit.prog, file, lo) {
                return Ok(asm_offset_of(unit, file, module, bl)? as i128);
            }
            block_value(unit, bl)
        }
        ExprKind::Paren(e) => asm_integer(unit, file, module, e),
        ExprKind::Block(b, _) => block_value(unit, b),
        ExprKind::If(cond, yes, no) => {
            let yes_taken = asm_bool(unit, file, module, cond).ok_or("unsupported assembly constant condition")?;
            if yes_taken { block_value(unit, yes) } else { asm_integer(unit, file, module, no.get().ok_or("assembly constant needs an else expression")?) }
        }
        _ => {
            if let Some(d) = unit.prog.node_def_in_owner(None, file, crate::def_collector::NodeId::AnonConst(expr)) {
                let ty = unit.tcx.const_ty(&unit.prog, d).ok_or("assembly constant has no inferred type")?;
                let addr = unit.const_addr(d, Vec::new()).ok_or_else(|| format!("assembly constant `{}` failed target-only CTFE", unit.prog.def_path(d)))?;
                let sz = unit.layout_of(ty).size as usize;
                let bytes = unsafe { std::slice::from_raw_parts(addr as *const u8, sz) };
                return decode_const_int(unit, bytes, ty);
            }
            let f = &unit.prog.files[file as usize];
            Err(format!("unsupported global_asm! constant expression `{}`", String::from_utf8_lossy(f.bytes(lo, hi))))
        }
    }
}

struct AssemblyBlock {
    pieces: Vec<asm::Piece>,
    args: Vec<asm::Arg>,
    att: bool,
    location: String,
}

fn gather_block(unit: &mut Unit, file: u32, item: crate::ast::ItemId, module: u32, location: String) -> Result<AssemblyBlock, String> {
    let (strings, ops_raw, names, positional, raw_opt, att_opt) = {
        let f = &unit.prog.files[file as usize];
        let ItemKind::Mac(m) = f.ast.item(item).kind else { return Err("expected global_asm!".into()); };
        let m = f.ast.row(m);
        if m.args == NO_MAC_ARGS { return Err("unparsed global_asm! arguments".into()); }
        let mac = f.ast.mac_arg(m.args);
        let template = mac.asm.get().ok_or("expected global_asm! template")?;
        let exprs = f.ast.list(mac.exprs);
        let mut strings = Vec::new();
        for &e in &exprs[..template.templates as usize] {
            let ex = f.ast.expr(e);
            if !matches!(ex.kind(), ExprKind::Lit(_)) { return Err("unexpanded global_asm! template literal".into()); }
            strings.push(crate::lit::unescape_str(&String::from_utf8_lossy(f.bytes(ex.lo, f.ast.expr_hi(e)))));
        }
        let ops: Vec<AsmOp> = f.ast.list(template.ops).to_vec();
        let mut names = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            if let Some(name) = op.name.get() { names.push((f.text(name).to_owned(), i as u32)); }
        }
        let positional = ops.iter().take_while(|op| op.name.is_none()).count() as u32;
        (strings, ops, names, positional, template.options & ASM_RAW != 0, template.options & ASM_ATT_SYNTAX != 0)
    };
    let mut args = Vec::new();
    for op in &ops_raw {
        let x = op.input.get().ok_or("missing global_asm! operand")?;
        args.push(match op.dir {
            AsmDir::Const => asm::Arg::Const(asm_integer(unit, file, module, x)?),
            AsmDir::Sym => {
                let d = asm_path(&unit.prog, file, module, x)?;
                let symbol = match unit.prog.def(d).kind {
                    DefKind::Fn | DefKind::Static => def_symbol(&unit.prog, d),
                    DefKind::ForeignFn | DefKind::ForeignStatic => crate::global_asm::foreign_link_name(&unit.prog, d),
                    _ => return Err(format!("{} is not an assembly fn or static symbol", unit.prog.def_path(d))),
                };
                asm::Arg::Sym(asm::SymRef::Name(symbol))
            }
            _ => return Err("global_asm! requires sym or const operands".into()),
        });
    }
    let str_refs: Vec<_> = strings.iter().map(String::as_str).collect();
    let pieces = asm::parse_template(&str_refs, &names, positional, ops_raw.len() as u32, raw_opt)?;
    Ok(AssemblyBlock { pieces, args, att: att_opt, location })
}

fn assemble_crate(arch: KernelArch, blocks: &[AssemblyBlock]) -> Result<asm::Output, String> {
    let mut pieces = Vec::new();
    let mut args = Vec::new();
    let mut locations = Vec::new();
    let mut line = 1u32;
    for block in blocks {
        let header = match (arch, block.att) {
            (KernelArch::X86_64, true) => "\n.text\n.att_syntax\n",
            (KernelArch::X86_64, false) => "\n.text\n.intel_syntax noprefix\n",
            (KernelArch::Aarch64, _) => "\n.text\n",
        };
        line += header.matches('\n').count() as u32;
        locations.push((line, &block.location));
        pieces.push(asm::Piece::Text(header.into()));
        let base = args.len() as u32;
        for piece in &block.pieces {
            pieces.push(match piece {
                asm::Piece::Text(t) => { line += t.matches('\n').count() as u32; asm::Piece::Text(t.clone()) }
                asm::Piece::Op(i, m) => asm::Piece::Op(base + i, *m),
            });
        }
        args.extend_from_slice(&block.args);
    }
    asm::assemble(arch.asm(), asm::Format::Elf, asm::Kind::Object, &pieces, &args, false).map_err(|e| {
        let (first, file) = locations.iter().rev().find(|(first, _)| *first <= e.line).unwrap_or(&locations[0]);
        format!("{file}: global_asm! template line {}: {}", e.line.saturating_sub(*first) + 1, e.msg)
    })
}

fn prepare_static(unit: &mut Unit, d: DefId) -> Result<u64, String> {
    if let Some(&address) = unit.statics.get(&d) {
        return if address != 0 {
            Ok(address)
        } else {
            Err(format!("{}: static initializer failed target-only CTFE", unit.prog.def_path(d)))
        };
    }
    let address = unit.static_addr(d);
    if address == 0 {
        let why = crate::ctfe::last_failure().unwrap_or_else(|| "unsupported static initializer".into());
        return Err(format!("{}: static initializer cannot be evaluated by target-only CTFE ({why})", unit.prog.def_path(d)));
    }
    Ok(address)
}

fn symbol_name(unit: &Unit, id: u32) -> Result<String, String> {
    Ok(match unit.syms.kind(id).ok_or_else(|| format!("unknown RIR symbol {id}"))? {
        SymKind::Static(d) | SymKind::StaticAddr(d) => def_symbol(&unit.prog, d),
        SymKind::Data(_) | SymKind::Rw(_) => format!(".Ldata.{id}"),
        SymKind::Thunk(slot) => slot_symbol(unit, slot),
        SymKind::Foreign(n) => n,
        SymKind::Rt(name) if matches!(
            name,
            "memcpy" | "memset" | "memmove" | "memcmp" | "bcmp" | "strlen"
                | "__udivti3" | "__umodti3" | "__divti3" | "__modti3" | "__udivmodti4" | "__multi3"
        ) => name.into(),
        SymKind::Site(_) => return Err("kernel panic-site metadata requires a target panic runtime".into()),
        kind => return Err(format!("kernel cannot bind JIT runtime symbol {kind:?}")),
    })
}

pub(crate) fn materialize_data(unit: &Unit, id: u32, kind: &SymKind) -> Result<(MaterializedData, Option<String>, Vec<u32>), String> {
    let start = unit.syms.addr(rir::Sym::new(id));
    let (len, align, writable, section) = match *kind {
        SymKind::Static(d) | SymKind::StaticAddr(d) => {
            let ty = unit.tcx.const_ty(&unit.prog, d).ok_or("missing static type")?;
            let l = unit.layout_of(ty);
            let def = unit.prog.def(d);
            let writable = matches!(unit.prog.files[def.file as usize].ast.item(def.item).kind, ItemKind::Static(true, _, _)) ||
                !unit.tcx.is_freeze(&unit.prog, crate::tcx::TypingEnv::fully_monomorphized(&unit.prog), ty);
            (u64::from(l.size), u64::from(l.align), writable, attr(&unit.prog, d, "link_section"))
        }
        SymKind::Data(index) => {
            let (base, size, align, mutable) = unit.syms.obj_info(index).ok_or("unregistered data object")?;
            if base != start { return Err("data symbol does not name its registered start".into()); }
            (size, align, mutable, None)
        }
        SymKind::Rw(index) => {
            let (len, align) = unit.syms.rw_blocks.lock().unwrap_or_else(|e| e.into_inner()).get(index as usize).copied().ok_or("unknown mutable object")?;
            (len as u64, align as u64, true, None)
        }
        _ => return Err("expected data symbol".into()),
    };
    if start == 0 { return Err(format!("{} has no initializer image", symbol_name(unit, id)?)); }
    let mut bytes = unsafe { std::slice::from_raw_parts(start as *const u8, usize::try_from(len).map_err(|_| "data too large")?) }.to_vec();
    let mut relocs = Vec::new();
    let mut refs = Vec::new();
    let positions = crate::syms::pointer_offsets(unit, start, &bytes).ok_or_else(|| format!("unknown pointer layout in {}", symbol_name(unit, id).unwrap_or_default()))?;
    for off in positions {
        let i = off as usize;
        let word = bytes.get_mut(i..i + 8).ok_or("data relocation past end of object")?;
        let ptr = u64::from_le_bytes((&*word).try_into().unwrap());
        if ptr == 0 { continue; }
        // Only relocate addresses pointing into objects owned by this AOT compilation unit.
        // Non-unit values (NonNull::dangling() alignments, empty-slice ptrs, literal MMIO ints) stay literal.
        let dest = unit.syms.data_words(word).pop()
            .or_else(|| unit.static_sym_at(ptr))
            .or_else(|| unit.syms.rw_sym_at(ptr))
            .or_else(|| unit.thunk_slot(ptr).map(|slot| unit.syms.intern(SymKind::Thunk(slot), ptr)))
            .or_else(|| unit.aot_foreign_sym_at(ptr));
        let Some(dest) = dest else {
            if unit.is_host_unit_addr(ptr) {
                return Err(format!("unregistered constant pointer {ptr:#x} in {} at +{off}", symbol_name(unit, id).unwrap_or_default()));
            }
            continue;
        };
        let target = match unit.syms.kind(dest.id).ok_or("missing relocation target symbol")? {
            SymKind::Static(d) | SymKind::StaticAddr(d) => DataRelocTarget::Static(d),
            SymKind::Thunk(slot) => DataRelocTarget::Fn(slot),
            SymKind::Foreign(n) => DataRelocTarget::Foreign(n),
            SymKind::Data(_) | SymKind::Rw(_) => DataRelocTarget::AnonRodata(dest.id),
            SymKind::Rt(n) => DataRelocTarget::Foreign(n.into()),
            other => return Err(format!("unsupported data relocation target {other:?}")),
        };
        relocs.push(DataReloc { offset: off, addend: dest.off, target });
        refs.push(dest.id);
        word.fill(0);
    }
    let align = u32::try_from(align.max(1)).map_err(|_| "data alignment too large")?;
    Ok((MaterializedData { bytes, align, writable, relocs }, section, refs))
}

fn capture_data(unit: &Unit, id: u32, kind: &SymKind) -> Result<(asm::Output, Vec<u32>), String> {
    let (data, section, refs) = materialize_data(unit, id, kind)?;
    let mut fixups = Vec::with_capacity(data.relocs.len());
    for r in &data.relocs {
        let sym_name = match &r.target {
            DataRelocTarget::Static(d) => def_symbol(&unit.prog, *d),
            DataRelocTarget::Fn(slot) => slot_symbol(unit, *slot),
            DataRelocTarget::Foreign(n) => n.clone(),
            DataRelocTarget::AnonRodata(sym_id) => symbol_name(unit, *sym_id)?,
        };
        fixups.push(asm::Fixup {
            section: 0,
            at: r.offset,
            kind: asm::FixKind::Abs64,
            target: asm::Value::Sym(asm::SymRef::Name(sym_name), r.addend),
        });
    }
    let name = section.unwrap_or_else(|| {
        if !data.writable {
            if fixups.is_empty() { ".rodata" } else { ".data.rel.ro" }
        } else if fixups.is_empty() && data.bytes.iter().all(|&b| b == 0) {
            ".bss"
        } else {
            ".data"
        }.into()
    });
    let bss = name == ".bss" || name.starts_with(".bss.");
    if bss && (!fixups.is_empty() || data.bytes.iter().any(|&v| v != 0)) {
        return Err("nonzero initializer in BSS".into());
    }
    let addr = asm::Def { name: symbol_name(unit, id)?, section: 0, offset: 0, global: true };
    Ok((asm::Output { sections: vec![asm::Section { name, bytes: data.bytes, exec: false, bss, align: data.align }], defs: vec![addr], fixups, seh: vec![] }, refs))
}

fn audit_mir(unit: &Unit, body: &crate::typeck::Body, instance: &FnKey) -> Result<(), String> {
    use relax_types::borrowck::body::{BodyKind, CheckedBody};
    use relax_types::mir::{build, validate};
    use crate::tcx::{EvalCx, EvalState, RecursionLimit, TypingEnv, TypingMode};
    let owner = match *instance {
        FnKey::Inst(d, _) => CheckedBody::item(&unit.prog, d).ok_or("missing MIR function owner")?,
        FnKey::Closure(_, e, _) => CheckedBody { owner: body.def, kind: BodyKind::Closure(crate::ast::ExprId(e)) },
        _ => return Err("unsupported MIR owner".into()),
    };
    let _scratch = unit.tcx.tys.enter_scratch();
    let env = TypingEnv { limit: RecursionLimit::for_item(&unit.prog, body.def),
        param_env: body.param_env.unwrap_or_default(), mode: TypingMode::borrowck(&unit.tcx, &unit.prog, body.def) };
    let state = EvalState::new();
    let eval = EvalCx::new(&unit.prog, &unit.tcx, env, &state);
    let root = build::BuildRoot::new(build::BuildCx { prog: &unit.prog, tcx: &unit.tcx, env, eval: &eval }, body)?;
    let mir = build::build_mir(&root, owner).map_err(|e| format!("{:?} at {:?}", e.reason, e.span))?;
    let errors = validate::validate(&mir, &unit.tcx);
    if errors.is_empty() { Ok(()) } else { Err(format!("{errors:?}")) }
}

fn closure_parent_body(unit: &mut Unit, parent: u32, file: u32) -> Result<Arc<crate::typeck::Body>, String> {
    if let Some(b) = unit.body_of(parent, file) {
        return Ok(b.clone());
    }
    if (parent as usize) >= unit.fns.len() {
        return Err("missing closure parent".into());
    }
    let key = unit.fns[parent as usize].key().clone();
    match key {
        FnKey::Inst(d, args) => {
            let b = crate::typeck::try_codegen_body(&unit.prog, &unit.tcx, d, &args).ok_or("cannot monomorphize closure parent")?;
            unit.put_body(parent, b.clone());
            Ok(b)
        }
        FnKey::Closure(pfile, _, gp) => closure_parent_body(unit, gp, pfile),
        FnKey::Plain(base) => closure_parent_body(unit, base, file),
        _ => Err("missing closure parent".into()),
    }
}

/// Target-safe constant-load reader for AOT bare-metal kernel optimization:
/// reads only target-endian immutable data owned by this unit and never folds in
/// non-kernel host pointers or JIT runtime symbols.
fn aot_ro_read(ctx: usize, s: rir::Sym, n: u32) -> relax_backend::passes::RoRead {
    use relax_backend::passes::RoRead;
    let r = crate::syms::ro_read(ctx, s, n);
    if let RoRead::Ptr(target) = r {
        let u = unsafe { &*(ctx as *const Unit) };
        if symbol_name(u, target.id).is_err() {
            return RoRead::No;
        }
    }
    r
}

fn aot_ro_reader(unit: &Unit) -> Option<relax_backend::passes::RoReader> {
    Some(relax_backend::passes::RoReader::new(aot_ro_read, unit as *const Unit as usize))
}

pub(crate) struct LoweredKernelFn {
    name: String,
    section: String,
    pub(crate) func: Arc<rir::Func>,
    pub(crate) inlinable: bool,
    inline_attrs: u8,
}

fn collect_rir_refs(func: &rir::Func) -> (Vec<u32>, Vec<u32>) {
    let reach = relax_backend::regalloc::reachable(func);
    let mut fns = Vec::new();
    let mut syms = Vec::new();
    for (bi, b) in func.blocks.iter().enumerate() {
        if !reach[bi] { continue; }
        for inst in &b.insts {
            match inst {
                rir::Inst::FnAddr(_, id) => fns.push(*id),
                rir::Inst::Addr(_, s) => syms.push(s.id),
                rir::Inst::Call(callee, ..) => match callee {
                    rir::Callee::Fn(id) | rir::Callee::CFn(id, _) => fns.push(*id),
                    rir::Callee::Host(s) | rir::Callee::CHost(s, _) => syms.push(s.id),
                    rir::Callee::Asm(asm) => {
                        for &(_, _, s) in &asm.fixups {
                            syms.push(s.id);
                        }
                    }
                    rir::Callee::Indirect(_) | rir::Callee::CIndirect(..) | rir::Callee::Part(_) => {}
                },
                _ => {}
            }
        }
    }
    (fns, syms)
}

fn is_exported_root_fn(unit: &Unit, id: u32, section: &str, naked: bool) -> bool {
    if naked || section != ".text" {
        return true;
    }
    let FnKey::Inst(d, args) = unit.fns[id as usize].key() else {
        return false;
    };
    if !args.is_empty() || unit.aot_builtins_crate == Some(unit.prog.def(*d).krate) {
        return false;
    }
    attr(&unit.prog, *d, "no_mangle").is_some()
        || attr(&unit.prog, *d, "export_name").is_some()
        || attr(&unit.prog, *d, "panic_handler").is_some()
        || attr(&unit.prog, *d, "alloc_error_handler").is_some()
}

pub(crate) fn lower_instance(
    unit: &mut Unit,
    target: (asm::TargetArch, asm::Format),
    id: u32,
    audit: bool,
    ro: Option<relax_backend::passes::RoReader>,
    report: &mut KernelAuditReport,
) -> Result<LoweredKernelFn, String> {
    let key = unit.fns[id as usize].key().clone();
    let plain = match key { FnKey::Plain(base) => unit.fns[base as usize].key().clone(), key => key };
    let (mut func, section) = if let FnKey::Shim(ref shim) = plain {
        let func = crate::lower::shim_func(unit, shim, id)?;
        report.functions_lowered += 1;
        (func, ".text".to_owned())
    } else if let FnKey::Glue(kind, ty) = plain {
        let func = if kind == crate::jit::GLUE_CLONE {
            let d = unit.tcx.lang_items.get(crate::lang_items::LangItem::CloneFn).ok_or("missing clone lang item")?;
            let args = vec![ty];
            let body = crate::typeck::Body::empty(d, args, unit.prog.def(d).file, unit.tcx.tys.unit);
            let mut lcx = crate::lower::Lcx::new(unit, &body, unit.fns[id as usize].name().to_string(), id);
            lcx.asm_target = Some(target);
            lcx.fold = false;
            lcx.lower_clone_shim(ty);
            lcx.finish();
            if let Some(e) = lcx.errors.first() { return Err(e.clone()); }
            lcx.f
        } else {
            crate::lower::glue_func(unit, kind, ty)
        };
        report.functions_lowered += 1;
        (func, ".text".to_owned())
    } else {
        let (body, section) = match &plain {
            FnKey::Inst(d, args) => {
                let b = crate::typeck::try_codegen_body(&unit.prog, &unit.tcx, *d, args).ok_or("cannot monomorphize function")?;
                (b, attr(&unit.prog, *d, "link_section").unwrap_or_else(|| ".text".into()))
            },
            FnKey::Closure(file, _, parent) => (closure_parent_body(unit, *parent, *file)?, ".text".into()),
            _ => return Err(format!("unsupported kernel function instance {plain:?}")),
        };
        if let Some(e) = body.errors.first() { return Err(e.clone()); }
        report.functions_typechecked += 1;
        if audit {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| audit_mir(unit, &body, &plain)));
            match result {
                Ok(Ok(())) => report.functions_built_mir += 1,
                Ok(Err(reason)) => report.mir_diagnostics.push(format!("{}: {reason}", unit.fns[id as usize].name())),
                Err(error) if crate::preempt::is_cancelled(&*error) => std::panic::resume_unwind(error),
                Err(_) => report.mir_diagnostics.push(format!("{}: analysis MIR query unwound", unit.fns[id as usize].name())),
            }
        }
        let statics: BTreeSet<_> = body.res.values().filter_map(|r| match r {
            crate::typeck::Res::Def(d) if unit.prog.def(*d).kind == DefKind::Static => Some(d.0), _ => None,
        }).collect();
        for d in statics { prepare_static(unit, DefId(d))?; }
        let mut lcx = crate::lower::Lcx::new(unit, &body, unit.fns[id as usize].name().to_string(), id);
        lcx.asm_target = Some(target);
        lcx.fold = false;
        match plain {
            FnKey::Inst(d, _) => lcx.lower_fn_body(d),
            FnKey::Closure(_, ce, _) => lcx.lower_closure_body(ce),
            _ => unreachable!(),
        }
        lcx.finish();
        if let Some(e) = lcx.errors.first() { return Err(e.clone()); }
        let closures = !lcx.new_closures.is_empty();
        let func = lcx.f;
        if closures { unit.put_body(id, body); }
        report.functions_lowered += 1;
        (func, section)
    };

    // Phase 1 pre-O3 simplification: fold dead cfg/type_id branches before discovering
    // callees so dead code is never lowered and callee sizes are clean for the O3 inliner.
    // Naked functions must stay untouched verbatim.
    if !func.naked {
        let options = unit.prog.session.options.clone();
        relax_backend::passes::simplify(&options, &mut func, ro, true, true);
        relax_backend::passes::dce(&mut func);
    }

    let (inlinable, inline_attrs) = if func.naked || section != ".text" {
        (false, 0)
    } else {
        match crate::jit::aot_kernel_callee_attrs(unit, id) {
            Ok(attrs) => (true, attrs),
            Err(_) => (false, 0),
        }
    };

    Ok(LoweredKernelFn {
        name: slot_symbol(unit, id),
        section,
        func: Arc::new(func),
        inlinable,
        inline_attrs,
    })
}

#[derive(Clone, Copy)]
enum Needed { Function(u32), Symbol(u32) }

struct LoweredKernelState {
    asm_objects: Vec<asm::Output>,
    asm_blocks: usize,
    exports: BTreeMap<String, Vec<DefId>>,
    roots: BTreeSet<u32>,
    root_symbols: BTreeSet<u32>,
    lowered: BTreeMap<u32, LoweredKernelFn>,
    rir_symbols: BTreeMap<u32, String>,
    data_objects: BTreeMap<String, (u64, asm::Output, Vec<u32>)>,
    symbol_fn_targets: BTreeMap<u32, u32>,
    symbol_static_targets: BTreeMap<u32, u32>,
    probe_sources: bool,
}

fn resolve_kernel_symbol(
    unit: &mut Unit,
    id: u32,
    exports: &BTreeMap<String, Vec<DefId>>,
    rir_symbols: &mut BTreeMap<u32, String>,
    data_objects: &mut BTreeMap<String, (u64, asm::Output, Vec<u32>)>,
    symbol_fn_targets: &mut BTreeMap<u32, u32>,
    symbol_static_targets: &mut BTreeMap<u32, u32>,
) -> Result<(Vec<u32>, Vec<u32>), String> {
    let mut new_fns = Vec::new();
    let mut new_syms = Vec::new();
    let name = symbol_name(unit, id)?;
    rir_symbols.insert(id, name.clone());
    let kind = unit.syms.kind(id).ok_or("missing symbol")?;
    match kind {
        SymKind::Static(_) | SymKind::StaticAddr(_) | SymKind::Data(_) | SymKind::Rw(_) => {
            let address = unit.syms.addr(rir::Sym::new(id));
            match data_objects.entry(name) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let (obj, refs) = capture_data(unit, id, &kind)?;
                    new_syms.extend_from_slice(&refs);
                    entry.insert((address, obj, refs));
                }
                std::collections::btree_map::Entry::Occupied(entry) if entry.get().0 != address => {
                    return Err(format!("duplicate kernel data symbol `{}`", entry.key()));
                }
                std::collections::btree_map::Entry::Occupied(entry) => {
                    new_syms.extend_from_slice(&entry.get().2);
                }
            }
        }
        SymKind::Thunk(slot) => {
            symbol_fn_targets.insert(id, slot);
            new_fns.push(slot);
        }
        SymKind::Foreign(_) | SymKind::Rt(_) => {
            if let Some(defs) = exports.get(&name) {
                // Weak fallback priority for auto-loaded compiler_builtins: prefer kernel's own export if present.
                let non_builtins: Vec<DefId> = defs.iter().copied()
                    .filter(|d| unit.aot_builtins_crate != Some(unit.prog.def(*d).krate))
                    .collect();
                let chosen = if !non_builtins.is_empty() { non_builtins.as_slice() } else { defs.as_slice() };
                let [d] = chosen else { return Err(format!("duplicate kernel export `{name}`")); };
                if unit.prog.def(*d).kind == DefKind::Static {
                    let address = prepare_static(unit, *d)?;
                    let sym_id = unit.syms.intern(SymKind::Static(*d), address).id;
                    symbol_static_targets.insert(id, sym_id);
                    new_syms.push(sym_id);
                } else {
                    let slot = unit.fn_id(FnKey::Inst(*d, vec![]));
                    symbol_fn_targets.insert(id, slot);
                    new_fns.push(slot);
                }
            }
        }
        _ => {}
    }
    Ok((new_fns, new_syms))
}

fn prepare(session: &Arc<crate::Session>, spec: &KernelBuildSpec, audit: bool, report: &mut KernelAuditReport) -> Result<linker::Inputs, String> {
    if spec.arch == KernelArch::X86_64 && spec.format == KernelFormat::Arm64LinuxImage {
        return Err("Linux Image requires an AArch64 target".into());
    }
    if session.options.no_codegen { return Err("kernel emission disabled by no_codegen".into()); }
    let mut options = session.options.clone();
    options.check_target = crate::options::CheckTarget::Host;
    options.check_windows = false;
    options.cfgs.clear();
    options.target = spec.arch.triple().into();
    options.cpu = Default::default();
    options.live = false;
    options.unwind = false;
    options.no_vectorize = spec.arch == KernelArch::X86_64;
    options.const_fuel = false;
    options.ctfe = crate::options::Ctfe::On;
    options.tyck_ahead = false;
    // A standalone image always uses the complete optimizing pipeline.
    options.opt.clear();
    let session = Arc::new(crate::Session { options, runtime: session.runtime.clone() });
    let (mut prog, core, builtins, root) = load_graph(&session, spec)?;
    report.functions_parsed = prog.defs.iter().filter(|d| matches!(d.kind, DefKind::Fn | DefKind::AssocFn)).count();
    report.gaps.extend(prog.errors.iter().map(|e| format!("resolve: {e}")));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    report.gaps.extend(tcx.errors.iter().map(|e| format!("collect: {e}")));
    if !audit && !report.gaps.is_empty() { return Err(report.gaps.join("\n")); }
    let mut panic_handler = None;
    let mut alloc_error_handler = None;
    for di in 0..prog.defs.len() {
        let d = DefId(di as u32);
        if matches!(prog.def(d).kind, DefKind::Fn | DefKind::AssocFn) {
            if panic_handler.is_none() && attr(&prog, d, "panic_handler").is_some() {
                panic_handler = Some(d);
            }
            if alloc_error_handler.is_none() && attr(&prog, d, "alloc_error_handler").is_some() {
                alloc_error_handler = Some(d);
            }
        }
    }
    // Module assembly belongs to the target linker. The JIT unit must never
    // try to place these blocks in host executable memory during a lookup.
    let blocks = std::mem::take(&mut prog.global_asms);
    let mut unit = Unit::new(prog, tcx, core.unwrap_or(root));
    unit.aux = true;
    unit.aot_target = true;
    unit.aot_root_crate = Some(root);
    unit.aot_builtins_crate = builtins;
    unit.aot_panic_handler = panic_handler;
    unit.aot_alloc_error_handler = alloc_error_handler;
    unit.tier1 = None;
    with_aot_unit(unit, |u| compile_unit(u, &blocks, spec, audit, report))
}

pub(crate) fn with_aot_unit<T>(mut unit: Box<Unit>, compile: impl FnOnce(&mut Unit) -> Result<T, String>) -> Result<T, String> {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::owner::call(crate::owner::Class::Program, || compile(&mut unit))
    }));
    // SAFETY: This unit owns no running code. Reclaim its reservations without stopping
    // borrow checking or invalidating the host application's unit.
    unsafe { crate::jit::retire_unit(&mut *unit) };
    result.unwrap_or_else(|p| {
        let message = p.downcast_ref::<String>().map(String::as_str).or_else(|| p.downcast_ref::<&str>().copied()).unwrap_or("compiler query unwound");
        Err(format!("AOT compilation failed: {message}"))
    })
}

/// Phase 1: assemble `global_asm!`, discover all reachable functions and data symbols,
/// lower each function to RIR, and run pre-O3 simplify + DCE.
fn lower_reachable_kernel(
    unit: &mut Unit,
    blocks: &[(u32, crate::ast::ItemId, u32)],
    spec: &KernelBuildSpec,
    audit: bool,
    ro: Option<relax_backend::passes::RoReader>,
    report: &mut KernelAuditReport,
) -> LoweredKernelState {
    let mut asm_objects = Vec::new();
    let mut required = BTreeSet::from([spec.entry_symbol.clone()]);
    let mut failed_asm_crates = BTreeSet::new();
    let mut crates = BTreeMap::<u32, Vec<AssemblyBlock>>::new();
    for &(file, item, module) in blocks {
        let f = &unit.prog.files[file as usize];
        let (line, col) = f.line_col(f.ast.item(item).lo);
        let location = format!("{}:{line}:{col}", unit.prog.file_paths[file as usize]);
        let krate = unit.prog.mods[module as usize].krate;
        let block = if unit.prog.session.options.no_asm { Err("assembly disabled by session".into()) }
            else { gather_block(unit, file, item, module, location.clone()) };
        match block {
            Ok(block) => crates.entry(krate).or_default().push(block),
            Err(e) => {
                report.gaps.push(format!("{location}: global_asm!: {e}"));
                report.asm_blocks_failed += 1;
                failed_asm_crates.insert(krate);
            }
        }
    }
    let mut add_object = |object: asm::Output| {
        for fix in &object.fixups {
            if let asm::Value::Sym(asm::SymRef::Name(name), _) = &fix.target { required.insert(name.clone()); }
        }
        asm_objects.push(object);
    };
    for (krate, blocks) in crates {
        match assemble_crate(spec.arch, &blocks) {
            Ok(object) => {
                add_object(object);
                report.asm_blocks_assembled += blocks.len();
            }
            Err(e) => {
                report.gaps.push(e);
                failed_asm_crates.insert(krate);
                if audit && blocks.len() > 1 {
                    // Preserve the crate-level failure. Probe the independent blocks to
                    // find more assembler gaps and Rust roots in the same audit.
                    for block in &blocks {
                        match assemble_crate(spec.arch, std::slice::from_ref(block)) {
                            Ok(o) => { add_object(o); report.asm_blocks_assembled += 1; }
                            Err(e) => { report.gaps.push(e); report.asm_blocks_failed += 1; }
                        }
                    }
                } else { report.asm_blocks_failed += blocks.len(); }
            }
        }
    }
    let mut queue = VecDeque::new();
    let mut exports = BTreeMap::<String, Vec<DefId>>::new();
    let mut roots = BTreeSet::new();
    let mut root_symbols = BTreeSet::new();
    let probe_sources = audit && !report.gaps.is_empty();
    for di in 0..unit.prog.defs.len() {
        let d = DefId(di as u32);
        let def = unit.prog.def(d);
        let function = matches!(def.kind, DefKind::Fn | DefKind::AssocFn);
        if !function && def.kind != DefKind::Static { continue; }
        let name = def_symbol(&unit.prog, d);
        if attr(&unit.prog, d, "no_mangle").is_some() || attr(&unit.prog, d, "export_name").is_some() {
            exports.entry(name.clone()).or_default().push(d);
        }
        let kept = match def.kind {
            DefKind::Fn | DefKind::AssocFn => attr(&unit.prog, d, "panic_handler").is_some() ||
                attr(&unit.prog, d, "alloc_error_handler").is_some() ||
                (probe_sources && !matches!(unit.prog.syms.str(unit.prog.crates[def.krate as usize].name), "core" | "alloc" | "compiler_builtins")
                    && unit.tcx.fn_item_sig(&unit.prog, d).is_some_and(|s| s.n_generics == 0)
                    && unit.prog.fn_body(def.file, def.item).is_ok_and(|b| b.is_some())) ||
                (audit && failed_asm_crates.contains(&def.krate) && (attr(&unit.prog, d, "no_mangle").is_some() || attr(&unit.prog, d, "export_name").is_some())),
            _ => attr(&unit.prog, d, "global_allocator").is_some() || attr(&unit.prog, d, "used").is_some(),
        };
        if !required.contains(&name) && !kept { continue; }
        // Don't eagerly pull in compiler_builtins functions unless explicitly required by a symbol reference.
        if unit.aot_builtins_crate == Some(def.krate) && !required.contains(&name) { continue; }
        if function {
            let slot = unit.fn_id(FnKey::Inst(d, Vec::new()));
            roots.insert(slot);
            queue.push_back(Needed::Function(slot));
        } else {
            match prepare_static(unit, d) {
                Ok(address) => {
                    let sym_id = unit.syms.intern(SymKind::Static(d), address).id;
                    root_symbols.insert(sym_id);
                    queue.push_back(Needed::Symbol(sym_id));
                }
                Err(e) => report.gaps.push(e),
            }
        }
    }
    let mut lowered = BTreeMap::new();
    let mut rir_symbols = BTreeMap::new();
    let mut data_objects = BTreeMap::new();
    let mut symbol_fn_targets = BTreeMap::new();
    let mut symbol_static_targets = BTreeMap::new();
    let mut seen_fns = BTreeSet::new();
    let mut seen_syms = BTreeSet::new();
    while let Some(needed) = queue.pop_front() {
        let result = match needed {
            Needed::Function(id) => {
                if !seen_fns.insert(id) { continue; }
                lower_instance(unit, (spec.arch.asm(), asm::Format::Elf), id, audit, ro, report).map(|entry| {
                    if is_exported_root_fn(unit, id, &entry.section, entry.func.naked) {
                        roots.insert(id);
                    }
                    let (fns, syms) = collect_rir_refs(&entry.func);
                    queue.extend(fns.into_iter().map(Needed::Function));
                    queue.extend(syms.into_iter().map(Needed::Symbol));
                    lowered.insert(id, entry);
                }).map_err(|e| format!("{}: {e}", unit.fns[id as usize].name()))
            }
            Needed::Symbol(id) => {
                if !seen_syms.insert(id) { continue; }
                resolve_kernel_symbol(
                    unit,
                    id,
                    &exports,
                    &mut rir_symbols,
                    &mut data_objects,
                    &mut symbol_fn_targets,
                    &mut symbol_static_targets,
                ).map(|(new_fns, new_syms)| {
                    queue.extend(new_fns.into_iter().map(Needed::Function));
                    queue.extend(new_syms.into_iter().map(Needed::Symbol));
                })
            }
        };
        if let Err(e) = result {
            report.gaps.push(e);
            if !audit { break; }
        }
    }
    LoweredKernelState {
        asm_objects,
        asm_blocks: report.asm_blocks_assembled,
        exports,
        roots,
        root_symbols,
        lowered,
        rir_symbols,
        data_objects,
        symbol_fn_targets,
        symbol_static_targets,
        probe_sources,
    }
}

/// Phase 2: whole-kernel O3 optimization (`ip_summaries`, whole-kernel `snap`,
/// bounded single-caller LTO absorption, full `relax_codegen` O3 pipeline driven
/// demand-first from external roots in deterministic ascending `BTreeSet` order).
struct KernelO3Context {
    snap: Vec<(u32, Arc<rir::Func>, u8)>,
    snap_ix: crate::fxhash::HashMap<u32, usize>,
    small_single: BTreeSet<u32>,
    caller_count: crate::fxhash::HashMap<u32, (u32, u32)>,
    opt_cfg: relax_codegen::opt::OptCfg,
    live_fns: BTreeSet<u32>,
    live_syms: BTreeSet<u32>,
    late_fns: BTreeSet<u32>,
    late_syms: BTreeSet<u32>,
}

fn attach_direct_call_summaries(
    func: &mut rir::Func,
    ip_summaries: &crate::fxhash::HashMap<u32, rir::IpSummary>,
) {
    let mut callees = Vec::new();
    for inst in func.blocks.iter().flat_map(|b| &b.insts) {
        if let rir::Inst::Call(rir::Callee::Fn(c), ..) = inst {
            callees.push(*c);
        }
    }
    callees.sort_unstable();
    callees.dedup();
    func.call_summaries.clear();
    for c in callees {
        if let Some(&sum) = ip_summaries.get(&c) {
            func.call_summaries.push((c, sum));
        }
    }
}

fn optimize_kernel_o3(
    unit: &Unit,
    audit: bool,
    state: &mut LoweredKernelState,
    ro: Option<relax_backend::passes::RoReader>,
) -> (BTreeMap<u32, rir::Func>, KernelO3Context) {
    let options = unit.prog.session.options.clone();
    let opt_cfg = relax_codegen::opt::OptCfg::from_options(&options);

    // Compute whole-kernel interprocedural summaries once over all lowered functions.
    let ip_summaries = {
        let lowered_funcs: BTreeMap<u32, Arc<rir::Func>> = state.lowered.iter()
            .map(|(&id, e)| (id, e.func.clone()))
            .collect();
        crate::jit::aot_kernel_ip_summaries(unit, &lowered_funcs)
    };
    if !ip_summaries.is_empty() {
        for entry in state.lowered.values_mut() {
            if !entry.func.naked {
                attach_direct_call_summaries(Arc::make_mut(&mut entry.func), &ip_summaries);
            }
        }
    }

    // Build whole-kernel inline snapshot in deterministic ascending slot ID order.
    // Excludes naked fns, #[inline(never)], and special non-".text" sections.
    let mut snap = Vec::new();
    let mut snap_ix = crate::fxhash::HashMap::default();
    for (&id, entry) in &state.lowered {
        if entry.inlinable {
            snap_ix.insert(id, snap.len());
            snap.push((id, entry.func.clone(), entry.inline_attrs));
        }
    }

    // Build exact whole-kernel caller counts and address-taken / root set.
    let mut addr_taken: BTreeSet<u32> = state.roots.clone();
    for &slot in state.symbol_fn_targets.values() {
        addr_taken.insert(slot);
    }
    let mut caller_count: crate::fxhash::HashMap<u32, (u32, u32)> = Default::default();
    for (&caller_id, entry) in &state.lowered {
        let reach = relax_backend::regalloc::reachable(&entry.func);
        for (bi, b) in entry.func.blocks.iter().enumerate() {
            if !reach[bi] { continue; }
            for inst in &b.insts {
                match inst {
                    rir::Inst::FnAddr(_, c) | rir::Inst::Call(rir::Callee::CFn(c, _), ..) => {
                        addr_taken.insert(*c);
                    }
                    rir::Inst::Call(rir::Callee::Fn(c), ..) => {
                        caller_count.entry(*c)
                            .and_modify(|e| e.0 = e.0.saturating_add(1))
                            .or_insert((1, caller_id));
                    }
                    _ => {}
                }
            }
        }
    }

    // Bound direct single-caller LTO absorption to small/medium helpers without large stack
    // frames, and require `owner == root_id` so an inlined multi-caller wrapper cannot
    // duplicate a callee's single-caller subtree into every caller across the kernel.
    const SINGLE_MAX_INSTS: usize = 150;
    const SINGLE_MAX_SLOTS: usize = 16;
    const SINGLE_MAX_SLOT_BYTES: u32 = 512;
    let small_single: BTreeSet<u32> = state.lowered.iter().filter_map(|(&id, entry)| {
        if !entry.inlinable || addr_taken.contains(&id) { return None; }
        let f = &entry.func;
        let slot_bytes: u32 = f.slots.iter().map(|s| s.size).fold(0u32, u32::saturating_add);
        (f.slots.len() <= SINGLE_MAX_SLOTS
            && slot_bytes <= SINGLE_MAX_SLOT_BYTES
            && relax_codegen::opt::inst_count(f) <= SINGLE_MAX_INSTS)
            .then_some(id)
    }).collect();

    // Demand-driven O3 optimization from external roots + root statics in deterministic
    // ascending ID order: helpers 100%-inlined into their callers are never optimized standalone.
    let work_fns = std::cell::RefCell::new(if audit && state.probe_sources {
        state.lowered.keys().copied().collect::<BTreeSet<u32>>()
    } else {
        state.roots.clone()
    });
    let work_syms = std::cell::RefCell::new(state.root_symbols.clone());
    let live_fns = std::cell::RefCell::new(BTreeSet::<u32>::new());
    let live_syms = std::cell::RefCell::new(BTreeSet::<u32>::new());
    let late_fns = std::cell::RefCell::new(BTreeSet::<u32>::new());
    let late_syms = std::cell::RefCell::new(BTreeSet::<u32>::new());
    let optimized = std::cell::RefCell::new(BTreeMap::<u32, rir::Func>::new());

    let drain_syms = || {
        loop {
            let Some(sym_id) = work_syms.borrow_mut().pop_first() else { break; };
            if !live_syms.borrow_mut().insert(sym_id) { continue; }
            if !state.rir_symbols.contains_key(&sym_id) {
                late_syms.borrow_mut().insert(sym_id);
                continue;
            }
            if let Some(name) = state.rir_symbols.get(&sym_id) {
                if let Some((_, _, refs)) = state.data_objects.get(name) {
                    let mut ws = work_syms.borrow_mut();
                    let ls = live_syms.borrow();
                    for &r in refs {
                        if !ls.contains(&r) { ws.insert(r); }
                    }
                }
            }
            if let Some(&slot) = state.symbol_fn_targets.get(&sym_id) {
                if !live_fns.borrow().contains(&slot) {
                    work_fns.borrow_mut().insert(slot);
                }
            }
            if let Some(&target_sym) = state.symbol_static_targets.get(&sym_id) {
                if !live_syms.borrow().contains(&target_sym) {
                    work_syms.borrow_mut().insert(target_sym);
                }
            }
        }
    };

    let get = |c: u32| snap_ix.get(&c).map(|&i| (Arc::as_ptr(&snap[i].1), snap[i].2));
    let single = |root_id: u32, owner: u32, c: u32| {
        owner == root_id && small_single.contains(&c) && owner != c && caller_count.get(&c) == Some(&(1, owner))
    };

    crate::jit::aot_kernel_optimize_demand(
        &options,
        &snap,
        &get,
        &single,
        ro,
        &opt_cfg,
        &|_| true,
        || {
            loop {
                drain_syms();
                let Some(id) = work_fns.borrow_mut().pop_first() else {
                    return None;
                };
                if !live_fns.borrow_mut().insert(id) {
                    continue;
                }
                let Some(entry) = state.lowered.get(&id) else {
                    late_fns.borrow_mut().insert(id);
                    continue;
                };
                let func = (*entry.func).clone();
                let hot = !func.naked
                    && relax_backend::passes::FuncFeatureMask::scan(&func).has(relax_backend::passes::FuncFeatureMask::HAS_LOOP);
                return Some((id, entry.name.clone(), func, hot));
            }
        },
        |id, func| {
            let (fns, syms) = collect_rir_refs(&func);
            {
                let mut wf = work_fns.borrow_mut();
                let lf = live_fns.borrow();
                for f in fns {
                    if !lf.contains(&f) { wf.insert(f); }
                }
            }
            {
                let mut ws = work_syms.borrow_mut();
                let ls = live_syms.borrow();
                for s in syms {
                    if !ls.contains(&s) { ws.insert(s); }
                }
            }
            optimized.borrow_mut().insert(id, func);
        },
    );
    drain_syms();

    let ctx = KernelO3Context {
        snap,
        snap_ix,
        small_single,
        caller_count,
        opt_cfg,
        live_fns: live_fns.into_inner(),
        live_syms: live_syms.into_inner(),
        late_fns: late_fns.into_inner(),
        late_syms: late_syms.into_inner(),
    };
    (optimized.into_inner(), ctx)
}

fn aot_worker_count() -> usize {
    std::env::var("RELAX_AOT_THREADS").ok().and_then(|s| s.parse::<i64>().ok())
        .map_or_else(crate::unit_cache::frontend_workers,
            |n| n.clamp(1, 16) as usize)
}

/// Phase 3: resolve any late symbols/functions newly introduced by O3 passes (e.g., `memset`
/// from `zero_fill_loops` or promoted constants from `ro_read`), emit live data objects, and
/// emit all surviving live functions in deterministic ascending ID order with `near = true`.
fn emit_kernel_o3(
    unit: &mut Unit,
    spec: &KernelBuildSpec,
    audit: bool,
    ro: Option<relax_backend::passes::RoReader>,
    mut state: LoweredKernelState,
    mut optimized: BTreeMap<u32, rir::Func>,
    mut ctx: KernelO3Context,
    report: &mut KernelAuditReport,
) -> linker::Inputs {
    let options = unit.prog.session.options.clone();
    let mut input = linker::Inputs {
        objects: std::mem::take(&mut state.asm_objects),
        functions: Vec::new(),
        slots: BTreeMap::new(),
        rir_symbols: BTreeMap::new(),
        asm_blocks: state.asm_blocks,
    };

    // Resolve any symbols or functions newly synthesized during Phase 2.
    let mut fn_queue: VecDeque<u32> = ctx.late_fns.iter().copied().collect();
    let mut sym_queue: VecDeque<u32> = ctx.late_syms.iter().copied().collect();
    let get = |c: u32| ctx.snap_ix.get(&c).map(|&i| (Arc::as_ptr(&ctx.snap[i].1), ctx.snap[i].2));

    while !fn_queue.is_empty() || !sym_queue.is_empty() {
        while let Some(sym_id) = sym_queue.pop_front() {
            ctx.live_syms.insert(sym_id);
            if !state.rir_symbols.contains_key(&sym_id) {
                match resolve_kernel_symbol(
                    unit,
                    sym_id,
                    &state.exports,
                    &mut state.rir_symbols,
                    &mut state.data_objects,
                    &mut state.symbol_fn_targets,
                    &mut state.symbol_static_targets,
                ) {
                    Ok((new_fns, new_syms)) => {
                        for f in new_fns {
                            if ctx.live_fns.insert(f) || !optimized.contains_key(&f) {
                                fn_queue.push_back(f);
                            }
                        }
                        for s in new_syms {
                            if ctx.live_syms.insert(s) {
                                sym_queue.push_back(s);
                            }
                        }
                    }
                    Err(e) => {
                        report.gaps.push(e);
                        if !audit { break; }
                    }
                }
            } else {
                if let Some(name) = state.rir_symbols.get(&sym_id) {
                    if let Some((_, _, refs)) = state.data_objects.get(name) {
                        for &r in refs {
                            if ctx.live_syms.insert(r) {
                                sym_queue.push_back(r);
                            }
                        }
                    }
                }
                if let Some(&slot) = state.symbol_fn_targets.get(&sym_id) {
                    if ctx.live_fns.insert(slot) || !optimized.contains_key(&slot) {
                        fn_queue.push_back(slot);
                    }
                }
                if let Some(&target_sym) = state.symbol_static_targets.get(&sym_id) {
                    if ctx.live_syms.insert(target_sym) {
                        sym_queue.push_back(target_sym);
                    }
                }
            }
        }
        while let Some(id) = fn_queue.pop_front() {
            ctx.live_fns.insert(id);
            if optimized.contains_key(&id) { continue; }
            let entry = if let Some(e) = state.lowered.get(&id) {
                e
            } else {
                match lower_instance(unit, (spec.arch.asm(), asm::Format::Elf), id, audit, ro, report) {
                    Ok(e) => {
                        state.lowered.insert(id, e);
                        &state.lowered[&id]
                    }
                    Err(e) => {
                        report.gaps.push(format!("{}: {e}", unit.fns[id as usize].name()));
                        if !audit { break; }
                        continue;
                    }
                }
            };
            let mut func = (*entry.func).clone();
            if !func.naked {
                let hot = relax_backend::passes::FuncFeatureMask::scan(&func)
                    .has(relax_backend::passes::FuncFeatureMask::HAS_LOOP);
                let caller_single = |owner: u32, c: u32| {
                    owner == id && ctx.small_single.contains(&c) && owner != c && ctx.caller_count.get(&c) == Some(&(1, owner))
                };
                crate::jit::aot_kernel_optimize_body(
                    &options,
                    &mut func,
                    id,
                    &entry.name,
                    &ctx.snap,
                    &get,
                    &caller_single,
                    ro,
                    &ctx.opt_cfg,
                    &|_| true,
                    hot,
                );
            }
            let (fns, syms) = collect_rir_refs(&func);
            for f in fns {
                if ctx.live_fns.insert(f) || !optimized.contains_key(&f) {
                    fn_queue.push_back(f);
                }
            }
            for s in syms {
                if ctx.live_syms.insert(s) {
                    sym_queue.push_back(s);
                }
            }
            optimized.insert(id, func);
        }
        if !audit && !report.gaps.is_empty() {
            break;
        }
    }

    // Emit live data objects and register live RIR symbols in deterministic ascending symbol ID order.
    let mut emitted_data_names = BTreeSet::new();
    for &sym_id in &ctx.live_syms {
        if let Some(name) = state.rir_symbols.get(&sym_id) {
            input.rir_symbols.insert(sym_id, name.clone());
            if emitted_data_names.insert(name.clone()) {
                if let Some((_, obj, _)) = state.data_objects.remove(name) {
                    input.objects.push(obj);
                }
            }
        }
    }

    // Emit live functions in deterministic ascending slot ID order with `near = true` direct calls.
    struct Emission {
        id: u32,
        name: String,
        section: String,
        body: Option<rir::Func>,
        result: Option<Result<standalone::AotObject, String>>,
    }
    let mut items: Vec<_> = ctx.live_fns.iter().filter_map(|&id| {
        let entry = state.lowered.get(&id)?;
        Some(Emission { id, name: entry.name.clone(), section: entry.section.clone(), body: Some(optimized.remove(&id)?), result: None })
    }).collect();
    let burst_arena = unit.prog.session.runtime.burst_arena;
    let arch = spec.arch.emitter();
    let emit = |chunk: &mut [Emission]| {
        for item in chunk {
            let _job = crate::zone_alloc::job("aot-emit", burst_arena);
            let mut func = item.body.take().expect("each kernel function is emitted once");
            let freqs = (!options.no_block_freq).then(|| crate::jit::aot_kernel_structural_freqs(&func));
            let result = standalone::emit_optimized_kernel_for(&options, &mut func, arch, freqs.as_deref(), true);
            item.result = Some(if burst_arena {
                crate::zone_alloc::copy_out(|| match &result {
                    Ok(o) => Ok(standalone::AotObject { code: o.code.clone(), text_len: o.text_len, relocs: o.relocs.clone() }),
                    Err(e) => Err(e.clone()),
                })
            } else {
                result
            });
        }
    };
    let workers = aot_worker_count();
    if workers <= 1 || items.len() < 8 {
        emit(&mut items);
    } else {
        let chunk_size = items.len().div_ceil(workers);
        std::thread::scope(|scope| {
            for chunk in items.chunks_mut(chunk_size) {
                let emit = &emit;
                scope.spawn(move || {
                    let _t = crate::zone_alloc::compiler_thread();
                    emit(chunk);
                });
            }
        });
    }
    for Emission { id, name, section, result, .. } in items {
        match result.expect("kernel emission completed before linking") {
            Ok(object) => {
                // Verify every emitted relocation target is registered in the linked symbol tables.
                let mut missing_reloc = None;
                for r in &object.relocs {
                    if r.kind == rir::RelocKind::Note { continue; }
                    match r.target {
                        rir::Reloc::Sym(s) if !input.rir_symbols.contains_key(&s.id) => {
                            missing_reloc = Some(format!("unregistered kernel relocation symbol {}", s.id));
                            break;
                        }
                        rir::Reloc::Call(c) | rir::Reloc::Thunk(c) | rir::Reloc::Slot(c) | rir::Reloc::Body(c)
                            if !ctx.live_fns.contains(&c) =>
                        {
                            missing_reloc = Some(format!("unregistered kernel relocation function slot {c}"));
                            break;
                        }
                        _ => {}
                    }
                }
                if let Some(why) = missing_reloc {
                    report.gaps.push(format!("{}: {why}", unit.fns[id as usize].name()));
                    if !audit { break; }
                    continue;
                }
                input.slots.insert(id, name.clone());
                input.functions.push((name, section, object));
                report.functions_emitted_o3 += 1;
            }
            Err(e) => {
                report.gaps.push(format!("{}: {e}", unit.fns[id as usize].name()));
                if !audit { break; }
            }
        }
    }

    input
}

fn compile_unit(unit: &mut Unit, blocks: &[(u32, crate::ast::ItemId, u32)], spec: &KernelBuildSpec, audit: bool, report: &mut KernelAuditReport) -> Result<linker::Inputs, String> {
    let ro = aot_ro_reader(unit);
    let mut state = lower_reachable_kernel(unit, blocks, spec, audit, ro, report);
    if !audit && !report.gaps.is_empty() {
        unit.flush_query_errors(true);
        report.gaps.extend(unit.errors.iter().cloned());
        return Ok(linker::Inputs::default());
    }
    let (optimized, ctx) = optimize_kernel_o3(unit, audit, &mut state, ro);
    let input = emit_kernel_o3(unit, spec, audit, ro, state, optimized, ctx, report);
    unit.flush_query_errors(true);
    report.gaps.extend(unit.errors.iter().cloned());
    Ok(input)
}

pub fn compile_kernel_o3(session: &Arc<crate::Session>, spec: &KernelBuildSpec) -> Result<KernelArtifact, String> {
    let mut report = KernelAuditReport::default();
    let input = prepare(session, spec, false, &mut report)?;
    if !report.gaps.is_empty() { return Err(report.gaps.join("\n")); }
    linker::link(spec, input)
}

/// Walk the same target graph as the build and keep independent diagnostics.
/// An unassembled entry can obscure the entire call graph. In that case also
/// probe concrete function definitions in the application and its explicit dependencies.
pub fn audit_kernel_crate(session: &Arc<crate::Session>, spec: &KernelBuildSpec) -> KernelAuditReport {
    let mut report = KernelAuditReport::default();
    let outcome = prepare(session, spec, true, &mut report).and_then(|input| linker::link(spec, input).map(|_| ()));
    if let Err(err) = outcome { report.gaps.push(err); }
    report.mir_diagnostics.sort();
    report.mir_diagnostics.dedup();
    report.gaps.sort();
    report.gaps.dedup();
    report
}
