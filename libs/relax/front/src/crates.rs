//! Crate graph (from cargo's unit graph for now) and source file discovery by
//! following `mod` declarations from each crate root.

use crate::ast::*;
use crate::json;
use crate::lexer::T;
use crate::parser::ParsedFile;
use relax_session::sync::{Condvar, Mutex};

pub struct CrateUnit {
    pub name: String,
    pub src_path: String,
    pub edition: u16,
    pub features: Vec<String>,
    /// (unit index, extern crate name)
    pub deps: Vec<(usize, String)>,
    /// Host-side resolution when the same source also has a target-side unit.
    pub host: Option<HostUnit>,
    pub proc_macro: bool,
    /// the unit is a binary target (its `main` is checked)
    pub bin: bool,
    /// built with `--test` (GraphUnit::harness): no entry point of its own
    pub harness: bool,
    pub build_script: bool,
    /// package version from cargo's pkg_id ("1.15.1")
    pub version: String,
    /// the package comes from a registry or git source (its cargo pkg_id is not `path+`): a
    /// third-party crate, wherever its sources are stored
    pub registry: bool,
    /// the graph has this source on the host side only (a build-dependency, a proc-macro crate
    /// or one of their dependencies): the app has it only if one of its crates depends on it
    pub host_only: bool,
}

pub struct HostUnit {
    pub features: Vec<String>,
    pub deps: Vec<(usize, String)>,
    /// Build-script cfgs and environment for this host feature set, not the target's.
    pub build_outputs: Option<(Vec<String>, Vec<(String, String)>)>,
}

/// Returns the original crate name before any `__relax_v` multi-version suffix.
pub fn base_crate_name(s: &str) -> &str {
    match s.find("__relax_v") {
        Some(i) => &s[..i],
        None => s,
    }
}

/// The internal name of a package's own crate. A sysroot crate is the only crate that keeps one of
/// the sysroot's names, so that name identifies it, in crate indices and in string-keyed tables
/// alike: `tests/alloc.rs` is not `alloc`. What a program sees of the name (`crate_name`,
/// `module_path!`, `CARGO_CRATE_NAME`) goes through base_crate_name.
pub fn own_crate_name(name: String) -> String {
    if matches!(name.as_str(), "core" | "alloc" | "std" | "proc_macro" | "test") { format!("{name}__relax_vown") } else { name }
}

/// Gives multi-version library crates a canonical identifier-safe name (`<name>__relax_v<ver>`)
/// when more than one non-bin, non-build-script unit in the graph shares `name` with distinct
/// `src_path`s (leaving the highest version unsuffixed).
pub fn disambiguate_multi_version_crates(units: &mut [CrateUnit]) {
    let mut by_name: std::collections::HashMap<String, Vec<usize>> = Default::default();
    for (i, u) in units.iter().enumerate() {
        if !u.bin {
            by_name.entry(u.name.clone()).or_default().push(i);
        }
    }
    for (_, mut idxs) in by_name {
        if idxs.len() <= 1 {
            continue;
        }
        let first_src = &units[idxs[0]].src_path;
        if idxs.iter().all(|&i| &units[i].src_path == first_src) {
            continue;
        }
        idxs.sort_unstable_by(|&a, &b| {
            let key = |u: &CrateUnit| -> Vec<u64> {
                u.version.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).filter_map(|s| s.parse().ok()).collect()
            };
            key(&units[a]).cmp(&key(&units[b])).then_with(|| units[a].version.cmp(&units[b].version)).then_with(|| units[a].src_path.cmp(&units[b].src_path)).then(a.cmp(&b))
        });
        let keep = *idxs.last().unwrap();
        let mut used = std::collections::HashSet::new();
        for &i in &idxs {
            if i == keep {
                continue;
            }
            let ver_tag: String = units[i].version.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
            let mut cand = if ver_tag.is_empty() {
                format!("{}__relax_v_{}", units[i].name, i)
            } else {
                format!("{}__relax_v{}", units[i].name, ver_tag)
            };
            if !used.insert(cand.clone()) {
                cand = format!("{}_{}", cand, i);
                used.insert(cand.clone());
            }
            units[i].name = cand;
        }
    }
}

/// Crates Relax provides itself (std/substitutes.txt: `<name> <version prefix> <root> <features>`):
/// a unit of that crate at a matching version that enables none of its features but those the
/// root implements loads the provided root instead of its sources (same name and features; deps
/// become core/alloc/std only); one at another version or with another feature enabled is
/// compiled from its own source, which a --verbose load says. The rustc build keeps the real crates.
/// Also hands the graph to the proc-macro host (macro_reg::register_and_strip); `additive`: the
/// graph of a program started into a running one joins the registered graph.
pub fn apply_substitutes(sess: &std::sync::Arc<crate::Session>, units: &mut [CrateUnit], std_dir: &str, additive: bool) -> Result<(), String> {
    let table = match crate::vfs::read_to_string(format!("{}/substitutes.txt", std_dir)) {
        Ok(t) => t,
        Err(_) => {
            crate::macro_reg::register_and_strip(sess, units, std_dir, additive)?;
            return Ok(());
        }
    };
    for line in apply_substitute_table(units, std_dir, &table) {
        if sess.options.verbose {
            eprintln!("relax run: {line}");
        }
    }
    // proc-macro crates run in the JIT proc-macro host; the app graph sees them empty
    crate::macro_reg::register_and_strip(sess, units, std_dir, additive)?;
    Ok(())
}

/// The table's substitutions made in `units`; returns a line for each unit of a provided crate
/// whose own source is compiled: one at another version, or one with a feature enabled that the
/// provided root does not implement (cargo enabled it for the graph, and the root would leave out
/// what it gates: smallvec's `serde` impls).
fn apply_substitute_table(units: &mut [CrateUnit], std_dir: &str, table: &str) -> Vec<String> {
    let mut own = Vec::new();
    for line in table.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if !(3..=4).contains(&parts.len()) {
            continue;
        }
        let (name, ver, root) = (parts[0], parts[1], parts[2]);
        let implemented: Vec<&str> = parts.get(3).map_or(Vec::new(), |f| f.split(',').collect());
        for u in units.iter_mut() {
            if base_crate_name(&u.name) != name || u.proc_macro {
                continue;
            }
            let matches = u.version == ver || u.version.starts_with(&format!("{}.", ver));
            if !matches {
                own.push(format!("crate `{}` is version {}, substitutes.txt provides {}: its own source is compiled", name, u.version, ver));
                continue;
            }
            let missing: Vec<&str> = u.features.iter().map(|f| f.as_str()).filter(|f| !implemented.contains(f)).collect();
            if !missing.is_empty() {
                own.push(format!("crate `{}` {} enables feature `{}`, which the provided {} lacks: its own source is compiled", name, u.version, missing.join("`, `"), name));
                continue;
            }
            u.src_path = format!("{}/{}", std_dir, root);
            u.edition = 2021;
            u.deps.clear();
            u.host = None;
        }
    }
    own
}

#[cfg(test)]
#[test]
fn a_provided_crate_at_another_version_compiles_its_own_source_and_says_so() {
    let unit = |version: &str| CrateUnit {
        name: "smallvec".to_string(),
        src_path: format!("/registry/smallvec-{version}/src/lib.rs"),
        edition: 2018,
        features: vec!["union".to_string()],
        deps: Vec::new(),
        host: None,
        proc_macro: false,
        bin: false,
        harness: false,
        build_script: false,
        version: version.to_string(),
        registry: true,
        host_only: false,
    };
    let mut units = vec![unit("1.13.2"), unit("0.6.14")];
    let said = apply_substitute_table(&mut units, "/std", "# comment\nsmallvec 1 smallvec/lib.rs union\n");
    assert_eq!(units[0].src_path, "/std/smallvec/lib.rs");
    assert_eq!(units[0].features, ["union"], "the provided crate keeps the features it implements");
    assert_eq!(units[1].src_path, "/registry/smallvec-0.6.14/src/lib.rs");
    assert_eq!(units[1].features, ["union"]);
    assert_eq!(said, ["crate `smallvec` is version 0.6.14, substitutes.txt provides 1: its own source is compiled"]);
    // relax issue 117: a feature the provided crate does not implement (`serde` impls) keeps the
    // crate's own source, with its features and dependencies
    let mut units = vec![unit("1.13.2")];
    units[0].features.push("serde".to_string());
    units[0].deps.push((7, "serde".to_string()));
    let said = apply_substitute_table(&mut units, "/std", "smallvec 1 smallvec/lib.rs union,write\n");
    assert_eq!((units[0].src_path.as_str(), units[0].deps.len()), ("/registry/smallvec-1.13.2/src/lib.rs", 1));
    assert_eq!(units[0].features, ["union", "serde"]);
    assert_eq!(said, ["crate `smallvec` 1.13.2 enables feature `serde`, which the provided smallvec lacks: its own source is compiled"]);
}

/// Unit indices with every crate after its dependencies.
pub fn topo_order(units: &[CrateUnit]) -> Vec<usize> {
    let mut out = Vec::with_capacity(units.len());
    let mut state = vec![0u8; units.len()]; // 0 new, 1 visiting, 2 done
    fn visit(i: usize, units: &[CrateUnit], state: &mut Vec<u8>, out: &mut Vec<usize>) {
        if state[i] != 0 {
            return;
        }
        state[i] = 1;
        for (d, _) in &units[i].deps {
            if *d < units.len() {
                visit(*d, units, state, out);
            }
        }
        state[i] = 2;
        out.push(i);
    }
    for i in 0..units.len() {
        visit(i, units, &mut state, &mut out);
    }
    out
}

pub struct SrcFile {
    pub crate_idx: u32,
    pub path: String,
    pub edition: u16,
    pub src: Vec<u8>,
    /// children resolve relative to the file's own dir (crate root, mod.rs, #[path] file)
    pub mod_rs: bool,
    /// reached through `mod` declarations whose cfg holds on x86_64 Linux
    pub active: bool,
}

/// Loads every lib/proc-macro unit of cargo's `--unit-graph` output, deduplicated by
/// source path and test mode (host and target copies still share a crate).
pub fn load_units(path: &str) -> Result<Vec<CrateUnit>, String> {
    let data = crate::vfs::read(path).map_err(|e| format!("{}: {}", path, e))?;
    let j = json::parse(&data)?;
    let units = match j.get("units") {
        Some(u) => u.arr(),
        None => return Err("no units".to_string()),
    };
    let mut out: Vec<CrateUnit> = Vec::new();
    let mut map: Vec<usize> = Vec::new(); // unit index -> out index or usize::MAX
    let mut build_pkgs: Vec<String> = Vec::new();
    for u in units {
        let t = match u.get("target") {
            Some(t) => t,
            None => continue,
        };
        let mut kind_lib = false;
        let mut kind_pm = false;
        let mut kind_build = false;
        if let Some(k) = t.get("kind") {
            for s in k.arr() {
                match s.str() {
                    "lib" | "rlib" | "dylib" => kind_lib = true,
                    "proc-macro" => kind_pm = true,
                    "custom-build" => kind_build = true,
                    _ => {}
                }
            }
        }
        if kind_build {
            if let Some(p) = u.get("pkg_id") {
                build_pkgs.push(p.str().to_string());
            }
        }
        let src_path = match t.get("src_path") {
            Some(s) => s.str().to_string(),
            None => String::new(),
        };
        if !(kind_lib || kind_pm) {
            map.push(usize::MAX);
            continue;
        }
        let harness = u.get("mode").is_some_and(|m| m.str() == "test");
        let mut found = usize::MAX;
        for i in 0..out.len() {
            if out[i].harness == harness && crate::vfs::normalize_path(&out[i].src_path) == crate::vfs::normalize_path(&src_path) {
                found = i;
                break;
            }
        }
        if found != usize::MAX {
            map.push(found);
            continue;
        }
        let edition = match t.get("edition") {
            Some(e) => e.str().parse::<u16>().unwrap_or(2015),
            None => 2015,
        };
        let mut features = Vec::new();
        if let Some(f) = u.get("features") {
            for s in f.arr() {
                features.push(s.str().to_string());
            }
        }
        let mut deps = Vec::new();
        if let Some(d) = u.get("dependencies") {
            for dep in d.arr() {
                let idx = match dep.get("index") {
                    Some(n) => n.num() as usize,
                    None => continue,
                };
                let name = match dep.get("extern_crate_name") {
                    Some(n) => n.str().to_string(),
                    None => String::new(),
                };
                deps.push((idx, name));
            }
        }
        let name = match t.get("name") {
            Some(n) => n.str().to_string(),
            None => String::new(),
        };
        let pkg = match u.get("pkg_id") {
            Some(p) => p.str().to_string(),
            None => String::new(),
        };
        let mut build_script = false;
        for b in &build_pkgs {
            if *b == pkg {
                build_script = true;
            }
        }
        // "...#smallvec@1.15.1" / "...#1.15.1"
        let version = match pkg.rfind('#') {
            Some(i) => {
                let v = &pkg[i + 1..];
                match v.rfind('@') {
                    Some(j) => v[j + 1..].to_string(),
                    None => v.to_string(),
                }
            }
            None => String::new(),
        };
        map.push(out.len());
        out.push(CrateUnit { name, src_path, edition, features, deps, host: None, proc_macro: kind_pm, bin: false, harness, build_script, version, registry: !pkg.starts_with("path+"), host_only: false });
    }
    // remap dependency indices to deduplicated crate indices; drop build-script deps
    for c in out.iter_mut() {
        let mut nd = Vec::new();
        for (i, n) in &c.deps {
            if *i < map.len() && map[*i] != usize::MAX {
                nd.push((map[*i], n.clone()));
            }
        }
        c.deps = nd;
    }
    for c in &mut out {
        c.name = own_crate_name(std::mem::take(&mut c.name));
    }
    disambiguate_multi_version_crates(&mut out);

    Ok(out)
}

fn dir_of(path: &str) -> &str {
    // std::path::is_separator: '/' (unix), '/' or '\\' (Windows)
    match path.rfind(std::path::is_separator) {
        Some(i) => &path[..i],
        None => ".",
    }
}

fn stem_of(path: &str) -> &str {
    let f = match path.rfind(std::path::is_separator) {
        Some(i) => &path[i + 1..],
        None => path,
    };
    match f.rfind('.') {
        Some(i) => &f[..i],
        None => f,
    }
}

/// Text of a string literal token without quotes (paths never use escapes).
fn str_lit(src: &[u8], lo: u32, hi: u32) -> String {
    let s = &src[lo as usize..hi as usize];
    let mut a = 0;
    let mut b = s.len();
    while a < b && s[a] != b'"' {
        a += 1;
    }
    while b > a && s[b - 1] != b'"' {
        b -= 1;
    }
    if b > a + 1 {
        String::from_utf8_lossy(&s[a + 1..b - 1]).into_owned()
    } else {
        String::new()
    }
}

/// `#[path = "x"]` and `#[cfg_attr(.., path = "x")]` values of an attribute list.
fn path_attrs(p: &ParsedFile, attrs: &[Attr], cfg: &crate::cfg::CfgSet, out: &mut Vec<String>) {
    path_attrs_cfg(p.src_view(), attrs, cfg, out)
}

/// The `#[path = ".."]` of an item after cfg_attr expansion for `cfg` (libc picks its per-arch
/// module file with `#[cfg_attr(target_arch = "..", path = "..")]`; only the active one counts).
pub fn path_attrs_cfg(p: crate::cfg::Src, attrs: &[Attr], cfg: &crate::cfg::CfgSet, out: &mut Vec<String>) {
    let expanded = crate::cfg::expand_cfg_attr_list(p, attrs, cfg);
    for a in &expanded {
        let lo = a.toks.lo as usize;
        let hi = a.toks.hi as usize;
        if hi >= lo + 3 && p.tok(lo).kind == T::Ident && crate::cfg::tok_str(p, lo) == b"path" && p.tok(lo + 1).kind == T::Eq && p.tok(lo + 2).kind == T::Str {
            let t = p.tok(lo + 2);
            out.push(str_lit(p.src, t.lo, t.hi));
        }
    }
}

/// Pending module file.
struct Job {
    crate_idx: u32,
    path: String,
    edition: u16,
    mod_rs: bool,
    active: bool,
}

/// Finds all module files of the given crates by parsing roots and following
/// `mod x;`. Returns the files (with their sources) and the paths that were
/// declared but not found.
pub fn discover(sess: &std::sync::Arc<crate::Session>, crates: &[CrateUnit], cfgs: &[crate::cfg::CfgSet], threads: usize) -> (Vec<SrcFile>, Vec<String>, Vec<String>) {
    struct Shared {
        queue: Vec<Job>,
        active: usize,
        files: Vec<SrcFile>,
        missing: Vec<String>,
        errors: Vec<String>,
        seen: Vec<(u32, String)>,
    }
    let sources = std::sync::Arc::new(crate::source::SourceRegistry::default());
    let contexts = crate::source_context::Context::for_units(crates, sources, sess);
    let state = Mutex::new(Shared {
        queue: Vec::new(),
        active: 0,
        files: Vec::new(),
        missing: Vec::new(),
        errors: Vec::new(),
        seen: Vec::new(),
    });
    let cv = Condvar::new();
    {
        let mut s = state.lock().unwrap();
        for i in 0..crates.len() {
            s.seen.push((i as u32, crates[i].src_path.clone()));
            s.queue.push(Job { crate_idx: i as u32, path: crates[i].src_path.clone(), edition: crates[i].edition, mod_rs: true, active: true });
        }
    }
    crate::pool::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| { loop {
                let job = {
                    let mut s = state.lock().unwrap();
                    loop {
                        if let Some(j) = s.queue.pop() {
                            s.active += 1;
                            break Some(j);
                        }
                        if s.active == 0 {
                            break None;
                        }
                        s = crate::pool::wait(&cv, &state, s).unwrap();
                    }
                };
                let job = match job {
                    Some(j) => j,
                    None => {
                        cv.notify_all();
                        return;
                    }
                };
                let mut found: Vec<(Vec<String>, bool, bool)> = Vec::new();
                let mut err = None;
                let src = crate::vfs::read(&job.path).unwrap_or_default();
                let cfg = &cfgs[job.crate_idx as usize];
                let context = std::rc::Rc::new(crate::builtins::FileCtx::new(&crates[job.crate_idx as usize].name, &job.path, &crates[job.crate_idx as usize].name, cfg));
                match contexts[job.crate_idx as usize].parse(src.clone(), None, job.edition, None, context, false) {
                    Ok((p, _)) => {
                        let child_dir = if job.mod_rs {
                            dir_of(&job.path).to_string()
                        } else {
                            format!("{}/{}", dir_of(&job.path), stem_of(&job.path))
                        };
                        let base_dir = dir_of(&job.path).to_string();
                        let cfg = &cfgs[job.crate_idx as usize];
                        let act = job.active && crate::cfg::active(p.src_view(), &p.ast.root_attrs, cfg);
                        collect_mods(&p, cfg, act, &p.ast.root_items, &job.path, &child_dir, &base_dir, true, &mut found);
                    }
                    Err(message) => err = Some(message),
                }
                let mut s = state.lock().unwrap();
                if let Some(e) = err {
                    s.errors.push(e);
                }
                for (cands, mod_rs, act) in found {
                    let mut ok = false;
                    for c in &cands {
                        if crate::vfs::exists(c) {
                            ok = true;
                            let mut dup = false;
                            for (krate, path) in &s.seen {
                                if *krate == job.crate_idx && path == c {
                                    dup = true;
                                    break;
                                }
                            }
                            if !dup {
                                s.seen.push((job.crate_idx, c.clone()));
                                let ismodrs = mod_rs || c.ends_with("/mod.rs");
                                s.queue.push(Job { crate_idx: job.crate_idx, path: c.clone(), edition: job.edition, mod_rs: ismodrs, active: act });
                            }
                            // #[path] alternatives (cfg_attr) may all exist: take all
                            if !mod_rs {
                                break;
                            }
                        }
                    }
                    if !ok && !cands.is_empty() {
                        s.missing.push(cands[0].clone());
                    }
                }
                s.files.push(SrcFile { crate_idx: job.crate_idx, path: job.path, edition: job.edition, src, mod_rs: job.mod_rs, active: job.active });
                s.active -= 1;
                cv.notify_all();
            } });
        }
    });
    let s = state.into_inner().unwrap();
    let mut files = s.files;
    files.sort_unstable_by(|a, b| a.path.cmp(&b.path).then(a.crate_idx.cmp(&b.crate_idx)));
    (files, s.missing, s.errors)
}

/// Collects candidate files of `mod x;` declarations. Each entry: candidate paths, and
/// whether they came from a #[path] attribute (such files act like mod.rs).
#[allow(clippy::too_many_arguments)]
fn collect_mods(p: &ParsedFile, cfg: &crate::cfg::CfgSet, active: bool, items: &[ItemId], file: &str, child_dir: &str, base_dir: &str, top: bool, out: &mut Vec<(Vec<String>, bool, bool)>) {
    for &id in items {
        let it = p.ast.item(id);
        let act = active && crate::cfg::active(p.src_view(), p.ast.list(it.attrs), cfg);
        if let ItemKind::Mod(body) = &it.kind {
            let name = String::from_utf8_lossy(&p.src[it.name.lo as usize..it.name.hi as usize]).into_owned();
            let name = match name.strip_prefix("r#") {
                Some(n) => n.to_string(),
                None => name,
            };
            let mut paths = Vec::new();
            path_attrs(p, p.ast.list(it.attrs), cfg, &mut paths);
            match &body.get() {
                None => {
                    if !paths.is_empty() {
                        let rel = if top { base_dir } else { child_dir };
                        let mut c = Vec::new();
                        for x in &paths {
                            c.push(join_path(&rel, x));
                        }
                        out.push((c, true, act));
                    } else {
                        out.push((vec![format!("{}/{}.rs", child_dir, name), format!("{}/{}/mod.rs", child_dir, name)], false, act));
                    }
                }
                Some(inner) => {
                    let d = if !paths.is_empty() { join_path(&child_dir, &paths[0]) } else { format!("{}/{}", child_dir, name) };
                    collect_mods(p, cfg, act, p.ast.list(*inner), file, &d, &d, false, out);
                }
            }
        }
    }
}

/// `#[path = ".."]` relative to `base` with std's Path::join semantics: an absolute path replaces
/// the base (rustc resolves the attribute that way: Reference items/modules.md [items.mod.outlined.path]).
pub fn join_path(base: &str, p: &str) -> String {
    std::path::Path::new(base).join(p).to_string_lossy().into_owned()
}

/// Per crate (by name, as the parser knows it): the compile-time environment `env!`/`option_env!`
/// see (cargo's per-crate variables and build-script rustc-env). Set by `makepad run`; empty
/// otherwise. Lookups fall back to the process environment like rustc.
static CRATE_ENV: relax_session::sync::Mutex<Vec<(String, Vec<(String, String)>)>> = relax_session::sync::Mutex::new(Vec::new());

pub fn set_crate_env(name: &str, env: Vec<(String, String)>) {
    // the table lives for the run: grown in the kept phase
    let _k = crate::zone_alloc::kept();
    let env: Vec<(String, String)> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let mut t = CRATE_ENV.lock().unwrap();
    t.retain(|e| e.0 != name);
    t.push((name.to_string(), env));
}

/// cargo's `[env]` configuration as it applies to the run (resolve::cargo_env): every crate's
/// compile-time environment and every build script's take it after the variables cargo sets
/// itself (cargo apply_env_config: a crate's cargo variables and build-script rustc-env win).
/// Set by `makepad run` / `check` for its workspace; a build script's own run has it in its
/// process environment.
static CONFIG_ENV: relax_session::sync::Mutex<Vec<(String, String)>> = relax_session::sync::Mutex::new(Vec::new());

pub fn set_config_env(env: Vec<(String, String)>) {
    // the table lives for the run: filled in the kept phase
    let _k = crate::zone_alloc::kept();
    *CONFIG_ENV.lock().unwrap() = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
}

/// The `[env]` entries that apply (set_config_env).
pub fn config_env() -> Vec<(String, String)> {
    CONFIG_ENV.lock().unwrap().clone()
}

/// `key`'s `[env]` value (set_config_env).
pub fn config_env_value(key: &str) -> Option<String> {
    CONFIG_ENV.lock().unwrap().iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

/// The value late input `name` of crate `krate` (sip LATE_*, kind `kind`) has now: an included
/// file's contents, an `env!` value (crate_env_named), or cargo's `[env]` value a proc macro read
/// (config_env_value alone).
pub fn late_value_now(krate: &str, kind: u8, name: &str) -> Option<Vec<u8>> {
    late_value_in(None, krate, kind, name)
}

/// late_value_now in the crate's node environment when it has one (crate_env_in).
pub fn late_value_in(env: Option<&CrateEnv>, krate: &str, kind: u8, name: &str) -> Option<Vec<u8>> {
    match crate::sip::late_base(kind) {
        crate::sip::LATE_FILE => crate::vfs::read(name).ok(),
        crate::sip::LATE_CONFIG_ENV => config_env_value(name).map(String::into_bytes),
        _ => crate_env_in(env, krate, name).map(String::into_bytes),
    }
}

/// Value of `env!(key)` / `option_env!(key)` in crate `krate`. The process environment is the one
/// the run was started with: a variable the run set for its program (set_program_env) reads as it
/// was before, as rustc never sees the run-time variables of the target cargo runs.
pub fn crate_env_named(krate: &str, key: &str) -> Option<String> {
    crate_env_registered(krate, key).or_else(|| config_env_value(key)).or_else(|| process_env_before(key))
}

/// crate_env_named for a crate with a node environment: the node's value, or for a name the
/// node does not set the process environment as the run was started. No name-keyed table is read.
pub fn crate_env_in(env: Option<&CrateEnv>, krate: &str, key: &str) -> Option<String> {
    match env {
        Some(env) if env.lease.is_some() => env.get(key).map(str::to_string),
        Some(env) => env.get(key).map(str::to_string).or_else(|| process_env_before(key)),
        None => crate_env_named(krate, key),
    }
}

/// Notes a late input read in a crate (sip): under its graph node when it has a node
/// environment, else under its name alone.
pub fn note_late_input_in(env: Option<&CrateEnv>, krate: &str, kind: u8, name: &str, content: Option<&[u8]>) {
    match env {
        Some(CrateEnv { lease: Some(inputs), .. }) => inputs.note(krate, kind, name, content),
        Some(env) => crate::sip::note_node_late_input(env.node(), krate, kind, name, content),
        None => crate::sip::note_late_input(krate, kind, name, content),
    }
}

/// The late input that says a crate observed `OUT_DIR`'s value, not only the files under it: its
/// code can hold the path. No variable has this name, so the read always finds none.
pub const OUT_DIR_VALUE: &str = "OUT_DIR=";

/// Notes that code of the crate can hold the path of its `OUT_DIR` (OUT_DIR_VALUE). `flags`:
/// the read's position bits (Parser::late_flags).
pub fn note_out_dir_value(env: Option<&CrateEnv>, krate: &str, flags: u8) {
    note_late_input_in(env, krate, crate::sip::LATE_ENV | flags, OUT_DIR_VALUE, None);
}

/// The process environment before the target program's runtime overrides.
pub fn process_env_before(key: &str) -> Option<String> {
    match program_env_before(key) {
        Some(before) => before.and_then(|v| v.into_string().ok()),
        None => std::env::var(key).ok(),
    }
}

/// One crate as a node of its graph: what its identity (CrateEnv::node) is made of.
pub struct CrateNode<'a> {
    /// the name as Relax knows it and code observes it (`smallvec__relax_v0_6_14`)
    pub name: &'a str,
    /// package version ("1.15.1"; empty when unknown)
    pub version: &'a str,
    /// a registry or git package (CrateUnit::registry)
    pub registry: bool,
    /// the root source file
    pub root: &'a str,
    pub edition: u16,
    pub proc_macro: bool,
    pub bin: bool,
    pub harness: bool,
    /// the host side's copy (the macro world's), not the program's
    pub host: bool,
    pub features: &'a [String],
    /// the effective cfg set: features, `test`, build-script cfgs, the profile's checks
    pub cfg: &'a [String],
    /// the crate's compile-time environment as its graph lists it; the first entry of a name wins
    /// (crate_env_registered)
    pub env: &'a [(String, String)],
    /// (index of the dependency in the same node list, extern alias)
    pub deps: &'a [(usize, String)],
}

impl<'a> CrateNode<'a> {
    /// The program (target) side of `unit`, with its effective cfg set and environment.
    pub fn target(unit: &'a CrateUnit, cfg: &'a [String], env: &'a [(String, String)]) -> Self {
        CrateNode { name: &unit.name, version: &unit.version, registry: unit.registry, root: &unit.src_path, edition: unit.edition,
            proc_macro: unit.proc_macro, bin: unit.bin, harness: unit.harness, host: false, features: &unit.features, cfg, env, deps: &unit.deps }
    }
}

/// One private graph's launch variables and the reads that actually affect its code.
/// Never put these in the resident process ledger, even for an identical graph node.
pub struct LeaseInputs {
    vars: std::collections::BTreeMap<String, String>,
    late: Mutex<Option<std::collections::BTreeMap<(String, u8, String), u128>>>,
}

impl LeaseInputs {
    pub fn new(vars: Vec<(String, String)>) -> Self {
        Self { vars: vars.into_iter().rev().collect(), late: Mutex::new(Some(Default::default())) }
    }

    fn note(&self, krate: &str, kind: u8, name: &str, content: Option<&[u8]>) {
        use crate::sip::{LATE_ENV, LATE_CONFIG_ENV, LATE_FILE, late_base, late_hash};
        let hash = late_hash(content);
        let mut late = self.late.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rows) = late.as_mut() else { return };
        // An untracked macro call or two values during one compilation cannot certify code.
        if !matches!(late_base(kind), LATE_FILE | LATE_ENV | LATE_CONFIG_ENV)
            || rows.insert((krate.into(), kind, name.into()), hash).is_some_and(|was| was != hash) {
            *late = None;
        }
    }

    pub fn snapshot(&self) -> Option<Vec<(String, u8, String, u128)>> {
        let late = self.late.lock().unwrap_or_else(|e| e.into_inner());
        Some(late.as_ref()?.iter().map(|((k, kind, n), h)| (k.clone(), *kind, n.clone(), *h)).collect())
    }
}

/// A crate-graph node's compile-time environment, immutable: what `env!`, `option_env!` and the
/// proc macros it calls read in that crate. Its own variables (cargo's per-crate ones, build-script
/// `rustc-env`), then cargo's `[env]` for names it does not set; a name it does not set at all
/// reads the process environment (crate_env_in), as rustc's does. `node` names the node: two
/// crates of one name whose dependencies, cfgs, edition, aliases or environment differ are two nodes.
pub struct CrateEnv {
    node: u128,
    env: u128,
    name: Box<str>,
    /// sorted by name, one entry per name
    vars: Box<[(Box<str>, Box<str>)]>,
    lease: Option<std::sync::Arc<LeaseInputs>>,
}

impl CrateEnv {
    /// Restore a sealed node with its original, strictly name-ordered variables.
    pub fn from_recorded(name: &str, node: u128, env: u128, vars: &[(String, String)]) -> Self {
        let vars = vars.iter().map(|(k, v)| (k.as_str().into(), v.as_str().into())).collect();
        Self { node, env, name: name.into(), vars, lease: None }
    }

    /// Attach the private view before sharing this node with the parser.
    pub fn bind_lease(&mut self, inputs: std::sync::Arc<LeaseInputs>) { self.lease = Some(inputs); }
    pub fn lease_inputs(&self) -> Option<&std::sync::Arc<LeaseInputs>> { self.lease.as_ref() }

    /// The node's identity: its name, version, origin, root, edition, kind and side, features,
    /// cfg set, environment and its (alias, dependency node) edges, never its position in a graph.
    /// `OUT_DIR` counts by its anchored path, so two run dirs give one node: whoever keeps code
    /// across run dirs also compares the reads of its value (late inputs) or `digest`.
    pub fn node(&self) -> u128 { self.node }
    /// The crate's name as Relax knows it.
    pub fn name(&self) -> &str { &self.name }
    /// `key`'s value; None when the node does not set it (an empty value is Some("")).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars.binary_search_by(|(k, _)| (**k).cmp(key)).ok().map(|i| &*self.vars[i].1)
            .or_else(|| self.lease.as_ref()?.vars.get(key).map(String::as_str))
    }
    /// Every variable the node sets, sorted by name.
    pub fn vars(&self) -> impl Iterator<Item = (&str, &str)> {
        self.vars.iter().map(|(k, v)| (&**k, &**v))
    }
    /// The environment alone as a hash: equal for equal variables in any order of listing.
    pub fn digest(&self) -> u128 { self.env }

    /// Node `n`'s environment and identity. `deps`: its dependencies' identities, one per entry
    /// of `n.deps`; `config`: cargo's `[env]` (set_config_env's). One alias naming two crates is
    /// refused; a dependency listed twice is one edge.
    pub fn new(n: &CrateNode<'_>, deps: &[u128], config: &[(String, String)]) -> Result<CrateEnv, String> {
        if deps.len() != n.deps.len() {
            return Err(format!("crate `{}` has {} dependencies, {} identities were given", n.name, n.deps.len(), deps.len()));
        }
        let mut edges: Vec<(&str, u128)> = n.deps.iter().zip(deps).map(|((_, alias), d)| (alias.as_str(), *d)).collect();
        edges.sort_unstable();
        edges.dedup();
        if let Some(w) = edges.windows(2).find(|w| !w[0].0.is_empty() && w[0].0 == w[1].0) {
            return Err(format!("crate `{}` names two crates `{}`", n.name, w[0].0));
        }
        Ok(Self::build(n, &edges, config))
    }

    fn build(n: &CrateNode<'_>, edges: &[(&str, u128)], config: &[(String, String)]) -> CrateEnv {
        let mut seen = std::collections::HashSet::new();
        let mut vars: Vec<(Box<str>, Box<str>)> = n.env.iter().chain(config).filter(|(k, _)| seen.insert(k.as_str()))
            .map(|(k, v)| (k.as_str().into(), v.as_str().into())).collect();
        vars.sort_by(|a, b| a.0.cmp(&b.0));
        let digest = |portable: bool| {
            let mut h = crate::sip::Sip128::new();
            h.str("relax-crate-env-v1");
            h.u64(vars.len() as u64);
            for (k, v) in &vars {
                h.str(k);
                if portable && &**k == "OUT_DIR" { h.str(&crate::dirs::anchored(v)); } else { h.str(v); }
            }
            h.finish128()
        };
        let env = digest(false);
        let set = |h: &mut crate::sip::Sip128, items: &[String]| {
            let mut v: Vec<&str> = items.iter().map(String::as_str).collect();
            v.sort_unstable();
            v.dedup();
            h.u64(v.len() as u64);
            for s in v { h.str(s); }
        };
        let mut h = crate::sip::Sip128::new();
        h.str("relax-crate-node-v1");
        h.str(n.name);
        h.str(n.version);
        h.u8(n.registry as u8);
        h.str(&crate::vfs::normalize_path(n.root));
        h.u32(n.edition as u32);
        h.u8(n.proc_macro as u8 | (n.bin as u8) << 1 | (n.harness as u8) << 2 | (n.host as u8) << 3);
        set(&mut h, n.features);
        set(&mut h, n.cfg);
        h.u128(digest(true));
        h.u64(edges.len() as u64);
        for (alias, dep) in edges {
            h.str(alias);
            h.u128(*dep);
        }
        CrateEnv { node: h.finish128(), env, name: n.name.into(), vars: vars.into(), lease: None }
    }
}

/// The node environments of a crate graph, index for index with `nodes`; `config`: cargo's
/// `[env]` (set_config_env's). A node's identity takes its dependencies' identities, so each is
/// worked out after its dependencies and none depends on the order of `nodes`. A dependency index
/// outside `nodes`, a cycle, or one alias naming two crates is refused.
pub fn crate_envs(nodes: &[CrateNode<'_>], config: &[(String, String)]) -> Result<Vec<std::sync::Arc<CrateEnv>>, String> {
    fn visit(i: usize, nodes: &[CrateNode<'_>], config: &[(String, String)], out: &mut [Option<std::sync::Arc<CrateEnv>>], visiting: &mut [bool]) -> Result<u128, String> {
        if let Some(env) = &out[i] { return Ok(env.node); }
        let n = &nodes[i];
        if std::mem::replace(&mut visiting[i], true) { return Err(format!("the crate graph has a cycle through `{}`", n.name)); }
        let mut deps = Vec::with_capacity(n.deps.len());
        for (d, _) in n.deps {
            if *d >= nodes.len() { return Err(format!("crate `{}` depends on crate {d}, which its graph does not have", n.name)); }
            deps.push(visit(*d, nodes, config, out, visiting)?);
        }
        let env = CrateEnv::new(n, &deps, config)?;
        visiting[i] = false;
        let node = env.node;
        out[i] = Some(std::sync::Arc::new(env));
        Ok(node)
    }
    let mut out = vec![None; nodes.len()];
    let mut visiting = vec![false; nodes.len()];
    for i in 0..nodes.len() {
        visit(i, nodes, config, &mut out, &mut visiting)?;
    }
    Ok(out.into_iter().flatten().collect())
}

/// What the run changed in its own process for its program, as it was before: each variable it set
/// (None: it was unset) and the working folder it left.
struct ProgramProcess {
    env: Vec<(String, Option<std::ffi::OsString>)>,
    dir: Option<std::path::PathBuf>,
}

static PROGRAM_PROCESS: Mutex<ProgramProcess> = Mutex::new(ProgramProcess { env: Vec::new(), dir: None });

/// Sets the variables of `env` in this process for the program the run calls next (the first
/// value of a name stands), and makes `dir` the working folder when given. Each one's previous
/// state is kept: crate_env_named reads it, and the run's end puts it back (reset_statics), so a
/// restart starts as this run did. A reserved name (`RELAX_*`, a path package's build-script
/// `rustc-env`) is the program's alone (progenv `set_program_value`): never in this process's
/// environment, which this host and a self-exec child's host read their options from. Call it
/// with no program thread running.
pub fn set_program_env(env: &[(String, String)], dir: Option<&str>) {
    // the record lives for the run: grown in the kept phase
    let _k = crate::zone_alloc::kept();
    let mut p = PROGRAM_PROCESS.lock().unwrap();
    for (i, (k, v)) in env.iter().enumerate() {
        if env[..i].iter().any(|(n, _)| n == k) { continue; }
        if crate::progenv::reserved(k.as_bytes()) {
            crate::progenv::set_program_value(k, v);
            continue;
        }
        if !p.env.iter().any(|(n, _)| n == k) { p.env.push((k.clone(), std::env::var_os(k))); }
        unsafe { std::env::set_var(k, v) };
    }
    if let Some(dir) = dir {
        if let Ok(before) = std::env::current_dir() {
            if std::env::set_current_dir(dir).is_ok() && p.dir.is_none() { p.dir = Some(before); }
        }
    }
}

/// Puts the program's environment outside the `RELAX_` namespace in this process (`start`, name and
/// value bytes as the process was started: relax-base progenv `program_start`), in place of the
/// build environment its host built with: each other such variable goes, each of `start` is set.
/// Each one's previous state is kept as set_program_env keeps it. Call it with no program thread
/// running.
pub fn set_program_start_env(start: &[(Vec<u8>, Vec<u8>)]) {
    let _k = crate::zone_alloc::kept();
    let os = |b: &[u8]| unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(b) }.to_os_string();
    let mut p = PROGRAM_PROCESS.lock().unwrap();
    let keep = |p: &mut ProgramProcess, k: &str| {
        if !p.env.iter().any(|(n, _)| n == k) { p.env.push((k.to_string(), std::env::var_os(k))); }
    };
    for (k, _) in std::env::vars_os() {
        let Some(name) = k.to_str() else { continue };
        if name.starts_with("RELAX_") || start.iter().any(|(s, _)| s.as_slice() == name.as_bytes()) { continue; }
        keep(&mut p, name);
        unsafe { std::env::remove_var(name) };
    }
    for (k, v) in start {
        let Ok(name) = std::str::from_utf8(k) else { continue };
        keep(&mut p, name);
        unsafe { std::env::set_var(name, os(v)) };
    }
}

/// Some(the value before the run set it for its program) for a variable set_program_env set.
fn program_env_before(key: &str) -> Option<Option<std::ffi::OsString>> {
    PROGRAM_PROCESS.lock().unwrap().env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

/// The process as the run was started, for a restart that starts another process from this one:
/// the variables set_program_env changed with their values before, and the folder it left.
pub fn program_process_before() -> (Vec<(String, Option<std::ffi::OsString>)>, Option<std::path::PathBuf>) {
    let p = PROGRAM_PROCESS.lock().unwrap();
    (p.env.clone(), p.dir.clone())
}

/// The value `makepad run` registered for the crate (cargo's per-crate vars, build-script
/// rustc-env), without the process-environment fallback.
pub fn crate_env_registered(krate: &str, key: &str) -> Option<String> {
    let t = CRATE_ENV.lock().unwrap();
    for (n, e) in t.iter() {
        if n == krate {
            for (k, v) in e {
                if k == key {
                    return Some(v.clone());
                }
            }
        }
    }
    None
}

#[cfg(test)]
#[test]
fn a_package_crate_never_keeps_a_sysroot_name() {
    for name in ["core", "alloc", "std", "proc_macro", "test"] {
        let own = own_crate_name(name.to_string());
        assert_ne!(own, name);
        assert_eq!(base_crate_name(&own), name);
    }
    assert_eq!(own_crate_name("alloc_menu".to_string()), "alloc_menu");
}

#[cfg(test)]
mod crate_env_tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> { v.iter().map(|x| x.to_string()).collect() }
    fn kv(v: &[(&str, &str)]) -> Vec<(String, String)> { v.iter().map(|(k, x)| (k.to_string(), x.to_string())).collect() }

    /// (name, root, edition, cfg, env, deps): the parts these tests vary.
    type Spec = (&'static str, &'static str, u16, Vec<String>, Vec<(String, String)>, Vec<(usize, String)>);

    fn envs(specs: &[Spec], config: &[(String, String)]) -> Result<Vec<std::sync::Arc<CrateEnv>>, String> {
        let nodes: Vec<CrateNode> = specs.iter().map(|(name, root, edition, cfg, env, deps)| CrateNode { name: *name, version: "1.0.0", registry: false, root: *root,
            edition: *edition, proc_macro: false, bin: false, harness: false, host: false, features: &[], cfg, env, deps }).collect();
        crate_envs(&nodes, config)
    }

    /// A graph holding `twin` (one name, one root) seven times: over another transitive dependency,
    /// cfg, edition, alias, and with a variable unset, empty or set. Each is its own node.
    fn twins() -> Vec<Spec> {
        let dep = |i: usize, alias: &str| vec![(i, alias.to_string())];
        vec![
            ("a13_leaf", "/g/leaf/lib.rs", 2021, s(&["feature=\"a\""]), kv(&[]), vec![]),
            ("a13_leaf", "/g/leaf/lib.rs", 2021, s(&["feature=\"b\""]), kv(&[]), vec![]),
            ("a13_mid", "/g/mid/lib.rs", 2021, s(&[]), kv(&[]), dep(0, "leaf")),
            ("a13_mid", "/g/mid/lib.rs", 2021, s(&[]), kv(&[]), dep(1, "leaf")),
            ("a13_twin", "/g/twin/lib.rs", 2021, s(&[]), kv(&[]), dep(2, "mid")),
            ("a13_twin", "/g/twin/lib.rs", 2021, s(&[]), kv(&[]), dep(3, "mid")),
            ("a13_twin", "/g/twin/lib.rs", 2021, s(&["test"]), kv(&[]), dep(2, "mid")),
            ("a13_twin", "/g/twin/lib.rs", 2018, s(&[]), kv(&[]), dep(2, "mid")),
            ("a13_twin", "/g/twin/lib.rs", 2021, s(&[]), kv(&[]), dep(2, "middle")),
            ("a13_twin", "/g/twin/lib.rs", 2021, s(&[]), kv(&[("TWIN_V", "")]), dep(2, "mid")),
            ("a13_twin", "/g/twin/lib.rs", 2021, s(&[]), kv(&[("TWIN_V", "x")]), dep(2, "mid")),
        ]
    }

    #[test]
    fn equal_named_crates_are_distinct_nodes_with_their_own_environment() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<CrateEnv>();
        let e = envs(&twins(), &[]).unwrap();
        let ids: Vec<u128> = e[4..].iter().map(|e| e.node()).collect();
        let mut distinct = ids.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), ids.len(), "transitive dep, cfg, edition, alias and unset/empty/set each make another node");
        assert_ne!(e[2].node(), e[3].node(), "mid over leaf[a] and mid over leaf[b]");
        assert!(e[4..].iter().all(|e| e.name() == "a13_twin"));
        assert_eq!((e[4].get("TWIN_V"), e[9].get("TWIN_V"), e[10].get("TWIN_V")), (None, Some(""), Some("x")));
        assert_ne!(e[4].digest(), e[9].digest(), "unset and empty are different environments");
        assert_eq!(e[4].digest(), e[5].digest(), "equal variables, equal digest");
        // the same node again (another graph, same content): the same identity
        assert_eq!(envs(&twins(), &[]).unwrap()[10].node(), e[10].node());
    }

    /// One script output in two run dirs is one node, and so is every dependent of it.
    #[test]
    fn a_node_counts_out_dir_by_its_place_in_the_run_dir() {
        let run = crate::dirs::relax_dir().to_string_lossy().into_owned();
        let graph = |out: &str| envs(&[("gen", "/g/gen/lib.rs", 2021, vec![], kv(&[("OUT_DIR", out)]), vec![]),
            ("app", "/g/app/lib.rs", 2021, vec![], vec![], vec![(0, "gen".into())])], &[]).unwrap();
        let here = format!("{run}/build/gen-1/out");
        let (a, there, other) = (graph(&here), graph("\0run\0build/gen-1/out"), graph(&format!("{run}/build/gen-2/out")));
        for i in 0..2 {
            assert_eq!(a[i].node(), there[i].node());
            assert_ne!(a[i].node(), other[i].node());
        }
        assert_ne!(a[0].digest(), there[0].digest(), "the digest keeps the path");
        assert_eq!(a[0].get("OUT_DIR"), Some(here.as_str()));
    }

    #[test]
    fn node_identities_and_late_provenance_ignore_insertion_order() {
        let specs = twins();
        let base = envs(&specs, &[]).unwrap();
        // reversed: every index moves, dependencies remapped
        let n = specs.len();
        let rev: Vec<Spec> = specs.iter().rev().map(|(a, b, c, d, e, deps)| (*a, *b, *c, d.clone(), e.clone(), deps.iter().map(|(i, x)| (n - 1 - i, x.clone())).collect())).collect();
        let back = envs(&rev, &[]).unwrap();
        for i in 0..n {
            assert_eq!(base[i].node(), back[n - 1 - i].node(), "node {i}");
            assert_eq!(base[i].digest(), back[n - 1 - i].digest());
        }
        // reads noted under each order land on the same node records, with the same digest
        let read = |envs: &[std::sync::Arc<CrateEnv>], order: Vec<usize>| {
            for i in order {
                let env = &*envs[i];
                note_late_input_in(Some(env), env.name(), crate::sip::LATE_ENV, "TWIN_V", env.get("TWIN_V").map(str::as_bytes));
            }
        };
        read(&base[..], (0..n).collect());
        let digests: Vec<u128> = base.iter().map(|e| crate::sip::late_digest(&crate::sip::late_inputs_of_node(e.node()))).collect();
        read(&back[..], (0..n).rev().collect());
        for i in 0..n {
            assert_eq!(crate::sip::late_digest(&crate::sip::late_inputs_of_node(back[n - 1 - i].node())), digests[i]);
        }
        assert_ne!(digests[4], digests[9], "an unset read and an empty read are different provenance");
    }

    #[test]
    fn a_graph_with_a_missing_cyclic_or_ambiguous_link_is_refused() {
        let node = |deps: Vec<(usize, String)>| -> Spec { ("c", "/g/c/lib.rs", 2021, vec![], vec![], deps) };
        let dep = |i: usize, alias: &str| (i, alias.to_string());
        assert!(envs(&[node(vec![dep(3, "x")])], &[]).err().unwrap().contains("does not have"));
        assert!(envs(&[node(vec![dep(1, "x")]), node(vec![dep(0, "y")])], &[]).err().unwrap().contains("cycle"));
        let other: Spec = ("d", "/g/d/lib.rs", 2021, vec![], vec![], vec![]);
        assert!(envs(&[node(vec![]), other, node(vec![dep(0, "x"), dep(1, "x")])], &[]).err().unwrap().contains("two crates"));
        // the same dependency listed twice is one edge
        assert_eq!(envs(&[node(vec![]), node(vec![dep(0, "x"), dep(0, "x")])], &[]).unwrap()[1].node(), envs(&[node(vec![]), node(vec![dep(0, "x")])], &[]).unwrap()[1].node());
    }

    #[test]
    fn the_crate_wins_over_cargo_config_and_its_first_entry_wins() {
        let own = kv(&[("OUT_DIR", "/out/1"), ("OUT_DIR", "/out/2"), ("SHARED", "crate")]);
        let config = kv(&[("SHARED", "config"), ("ONLY_CONFIG", ""), ("ONLY_CONFIG", "later")]);
        let e = envs(&[("c", "/g/c/lib.rs", 2021, vec![], own, vec![])], &config).unwrap().remove(0);
        assert_eq!((e.get("OUT_DIR"), e.get("SHARED"), e.get("ONLY_CONFIG"), e.get("UNSET")), (Some("/out/1"), Some("crate"), Some(""), None));
        assert_eq!(e.vars().map(|(k, _)| k).collect::<Vec<_>>(), ["ONLY_CONFIG", "OUT_DIR", "SHARED"]);
        let plain = envs(&[("c", "/g/c/lib.rs", 2021, vec![], kv(&[("OUT_DIR", "/out/1"), ("SHARED", "crate")]), vec![])], &[]).unwrap().remove(0);
        assert_ne!(plain.node(), e.node(), "cargo's [env] is part of the node");
        // a node environment answers alone: no name-keyed table, a name it does not set reads the process
        set_crate_env("crate_env_in_legacy", kv(&[("SHARED", "legacy")]));
        assert_eq!(crate_env_in(Some(&*e), "crate_env_in_legacy", "SHARED").as_deref(), Some("crate"));
        assert_eq!(crate_env_in(None, "crate_env_in_legacy", "SHARED").as_deref(), Some("legacy"));
        assert_eq!(crate_env_in(Some(&*e), "crate_env_in_legacy", "A1_3_NEVER_SET_9F2C"), None);
        assert_eq!(late_value_in(Some(&*e), "c", crate::sip::LATE_ENV, "ONLY_CONFIG"), Some(Vec::new()));
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    // the process as the run was started: its program's variables and folder go back
    let (env, dir) = program_process_before();
    for (k, before) in env {
        match before {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
    if let Some(dir) = dir { let _ = std::env::set_current_dir(dir); }
    reset(&CRATE_ENV, relax_session::sync::Mutex::new(Vec::new()));
    reset(&CONFIG_ENV, relax_session::sync::Mutex::new(Vec::new()));
    reset(&PROGRAM_PROCESS, Mutex::new(ProgramProcess { env: Vec::new(), dir: None }));
}
