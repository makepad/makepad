//! A desktop install must serve the first run, including constructors,
//! calls reached only through data and a closure's vtable, and bodies whose
//! own locals exceed the frame caps that bound inlining.
#![cfg(all(unix, not(target_os = "android")))]

use relax_compiler::codedb::{probe::ProbeIndex, CodeDbRoot};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

fn pool_files(dir: &Path) -> HashMap<PathBuf, u64> {
    let mut files = HashMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            files.extend(pool_files(&entry.path()));
        } else {
            files.insert(entry.path(), entry.metadata().unwrap().len());
        }
    }
    files
}

fn compiler(base: &Path, workers: usize) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_relax"));
    command.current_dir(base.join("app"))
        .env("RELAX_STD", Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../libs/relax/compiler/std"))
        .env("RELAX_HOME", base.join("home")).env_remove("RELAX_LOADER")
        .env("RELAX_CACHE_DIR", base.join("run")).env("RELAX_TARGET_DIR", base.join("target"))
        .env("CARGO_NET_OFFLINE", "true").env("RELAX_JIT_OBS", "1")
        .env("MAKEPAD_CPU_CORES", workers.to_string()).env("RELAX_JOBS", workers.to_string())
        .env_remove("MAKEPAD_FORCE_PRECOMPILE").env_remove("RELAX_O3_ONLY").env_remove("RELAX_PRELINK_ALL")
        .env_remove("MAKEPAD_JIT_CACHE_DIR").env_remove("RELAX_WORKSPACE").env_remove("RELAX_REPORT_TO")
        .env_remove("RELAX_OPT").env_remove("RELAX_AOT_CLASS").env_remove("RELAX_SCRIPT_DEPTH").env_remove("RELAX_SCRIPT_CHAIN").env_remove("CARGO");
    command
}

#[test]
fn precompile_installs_without_entering_main() {
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!("relax-precompile-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
    let _scratch = Scratch(base.clone());
    let app = base.join("app");
    // A program writing a file inside its source tree would correctly
    // invalidate this live launch while it is still running.
    fs::create_dir(base.join("out")).unwrap();
    fs::DirBuilder::new().mode(0o700).recursive(true).create(app.join("src")).unwrap();
    fs::write(app.join("Cargo.toml"), r#"
[package]
name = "dispatch"
version = "0.1.0"
edition = "2021"
[features]
extra = []
[workspace]
"#).unwrap();
    fs::write(app.join("src/main.rs"), r#"
#[used]
#[cfg_attr(target_vendor = "apple", link_section = "__DATA,__mod_init_func")]
#[cfg_attr(not(target_vendor = "apple"), link_section = ".init_array")]
static START: extern "C" fn() = start;
extern "C" fn start() { std::fs::write("../out/ctor", [7u8]).unwrap(); }

static CALL: fn(&dyn Fn(u8) -> u8) -> u8 = invoke;
#[inline(never)]
fn invoke(f: &dyn Fn(u8) -> u8) -> u8 { f(40) }

// Only the copied bodies name the static function pointer and first vtable.
#[inline]
fn callback_slot() -> &'static fn(&dyn Fn(u8) -> u8) -> u8 { &CALL }
#[inline]
fn call_first(call: fn(&dyn Fn(u8) -> u8) -> u8) -> u8 {
    call(&|n| { static OFFSET: u8 = 1; n + OFFSET })
}
#[inline(never)]
fn inline_constants(add: u8) -> [u8; 2] {
    let call = *std::hint::black_box(callback_slot());
    [call_first(call), call(&|n| { static OFFSET: u8 = 2; n + OFFSET + add })]
}

#[inline]
fn tiny(x: usize) -> usize { x ^ 7 }
#[inline(never)]
fn inline_accessors(slice: &[u32], ptr: core::ptr::NonNull<u32>) -> usize {
    tiny(slice.len()) ^ (ptr.as_ptr() as usize) ^ core::mem::size_of::<u32>()
}

#[inline(never)]
fn core_ops(words: &mut [u32]) {
    let len = words.len();
    assert!(len >= 2);
    let wide = core::ptr::NonNull::from_mut(words);
    let ptr = wide.cast::<u32>().as_ptr();
    assert_eq!(wide.as_ptr().len(), len);
    // SAFETY: this is the second element of the exclusive input slice.
    let old = unsafe { core::mem::replace(&mut *ptr.add(1), 8) };
    assert_eq!((old, words[1]), (3, 8));
    let gathered = words.iter().map(|n| *n + 1).collect::<Vec<u32>>();
    assert_eq!((gathered[0], gathered[1]), (4, 9));
    let measure: fn() -> usize = core::mem::size_of::<u32>;
    assert_eq!(std::hint::black_box(measure)(), 4);
}

struct Count<'a>(&'a std::cell::Cell<u32>);
impl Drop for Count<'_> { fn drop(&mut self) { self.0.set(self.0.get() + 1); } }
#[inline(never)]
fn own<T>(a: T, b: T, c: T) {
    core::mem::forget(a);
    let owned = core::mem::ManuallyDrop::new(b);
    drop(core::mem::ManuallyDrop::into_inner(owned));
    let mut v = Vec::new();
    v.push(c);
    v.reserve(32);
    assert!(v.capacity() >= 33);
    assert_eq!(v.iter().count(), 1);
    let l = std::alloc::Layout::new::<T>();
    assert_eq!(l.size(), core::mem::size_of::<T>());
    assert_eq!(l.align(), core::mem::align_of::<T>());
}

// The success path crosses two indexing wrappers. Keep the bounds panic cold.
#[inline(never)]
fn inline_index(words: &Vec<u32>, i: usize) -> u32 { words[i] }

// A range step is a composition of comparisons, arithmetic and a replace.
#[inline(never)]
fn inline_range(n: usize) -> usize {
    let mut result = 0;
    for i in 0..n { result ^= i; }
    result
}

// core::array::from_fn keeps the 320 KiB result in its own frame.
#[inline(never)]
fn rows(seed: u8) -> [[u8; 4096]; 80] { core::array::from_fn(|i| [seed.wrapping_add(i as u8); 4096]) }

// A recursive body whose own locals exceed 16 KiB at every level.
#[inline(never)]
fn deep(n: u32, seed: u8) -> u32 {
    let mut row = [seed; 24 * 1024];
    row[n as usize] = n as u8;
    let row = std::hint::black_box(row);
    if n == 0 { u32::from(row[0]) } else { deep(n - 1, seed) + u32::from(row[n as usize - 1]) }
}

fn main() {
    let words = std::hint::black_box([3u32; 5]);
    let ptr = core::ptr::NonNull::from_ref(&words[0]);
    let mut total = 0usize;
    for _ in 0..65537 {
        total ^= inline_accessors(&words, ptr);
    }
    assert_eq!(total ^ (&words[0] as *const u32 as usize), 5 ^ 7 ^ 4);
    core_ops(&mut [3, 3]);
    let drops = std::cell::Cell::new(0);
    own(Count(&drops), Count(&drops), Count(&drops));
    assert_eq!(drops.get(), 2);
    own((), (), ());
    own([1u32; 3], [2; 3], [3; 3]);
    assert_eq!(inline_index(&words.to_vec(), std::hint::black_box(2)), 3);
    assert_eq!(inline_range(std::hint::black_box(123)), 123);
    let seed = std::hint::black_box(3u8);
    let table = rows(seed);
    std::fs::write("../out/frames", format!("{} {}", table[79][4095], deep(std::hint::black_box(8), seed))).unwrap();
    let add = if cfg!(feature = "extra") { 2 } else { 1 };
    std::fs::write("../out/entered", inline_constants(add)).unwrap();
}
"#).unwrap();

    let report = base.join("progress.tsv");
    let cache = base.join("run");
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(2));
    let command = || compiler(&base, workers);
    let args = ["dispatch", "--no-default-features", "--features", "extra"];
    for words in [["--allow-c", "dispatch"], ["dispatch", "--allow-c"]] {
        let refused = command().args(["precompile", "--offline"]).args(words).output().unwrap();
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("--allow-c"), "{refused:?}");
    }
    let off = command().args(["precompile", "--offline"]).args(args).env("RELAX_CACHE", "off").output().unwrap();
    assert!(!off.status.success(), "a disabled cache cannot publish an install");
    let invoke = |action: &str| {
        let mut command = command();
        command.args([action, "--quiet", "--offline"]);
        if action == "precompile" {
            // Diagnostic output alone cannot satisfy an installation.
            command.arg("--report-to").arg(&report).env("RELAX_VERBOSE", "1")
                .env("RELAX_INLINE_TRACE", "::inline_accessors,::inline_constants,::inline_range,::inline_index")
                .env("RELAX_CACHE_FP", "features").env("RELAX_FN_COST", base.join("cost"));
        } else { command.arg("--ahead"); }
        let out = command.args(args).output().unwrap();
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{action} exited {}\n{}\n{log}", out.status, String::from_utf8_lossy(&out.stdout));
        log.into_owned()
    };

    let compile = invoke("precompile");
    let trace = compile.lines().filter(|l| l.contains("::inline_accessors:")).collect::<Vec<_>>();
    // The core accessors must disappear at lowering, before taking an
    // inline snapshot. Only the application's tiny function spends a slot.
    let taken = trace.iter().filter(|l| l.contains(": take ")).collect::<Vec<_>>();
    assert_eq!(taken.len(), 1, "{trace:?}");
    assert!(taken[0].contains("::tiny"), "{trace:?}");
    assert!(trace.iter().any(|l| l.ends_with("emitted 0 direct calls")), "{trace:?}");
    let range = compile.lines().filter(|l| l.contains("::inline_range:")).collect::<Vec<_>>();
    assert!(range.iter().any(|l| l.contains(": take ") && l.contains("Range as Iterator>::next")), "{range:?}");
    assert!(range.iter().any(|l| l.ends_with("emitted 0 direct calls")), "{range:?}");
    let index = compile.lines().filter(|l| l.contains("::inline_index:")).collect::<Vec<_>>();
    for helper in ["Vec as Index>::index", "usize as SliceIndex>::index"] {
        assert!(index.iter().any(|l| l.contains(": take ") && l.contains(helper)), "did not inline {helper}: {index:?}");
    }
    assert!(!index.iter().any(|l| l.contains(": take ") && l.contains("panic_bounds")), "{index:?}");
    let constants = compile.lines().filter(|l| l.contains("::inline_constants: take ")).collect::<Vec<_>>();
    for helper in ["::callback_slot", "::call_first"] {
        assert!(constants.iter().any(|l| l.contains(helper)), "did not inline {helper}: {constants:?}");
    }
    let waves = compile.lines().filter(|line| line.starts_with("relax precompile: streamed ")).collect::<Vec<_>>();
    assert!(!waves.is_empty() && waves.iter().all(|line| !line.contains("(0 bytes)") && line.contains(", 0 retained lowerings,")), "{compile}");
    assert!(waves.last().unwrap().ends_with(", 0 checked bodies"), "{compile}");
    assert!(!compile.contains("relax precompile: spilled "), "{compile}");
    assert!(!base.join("out/ctor").exists(), "precompile ran a constructor");
    assert!(!base.join("out/entered").exists() && !base.join("out/frames").exists(), "precompile entered the program");
    let text = fs::read_to_string(&report).unwrap();
    let mut progress = false;
    let mut publishing = false;
    let mut published = false;
    let mut built = 0;
    for row in text.lines() {
        let mut fields = row.split('\t');
        let kind = fields.next().unwrap();
        assert!(!matches!(kind, "main" | "present" | "error" | "panic"), "{text}");
        if !matches!(kind, "o3" | "o3_publish" | "o3_done") { continue; }
        let [o3, total, fallback, _, width, reused]: [u64; 6] = fields.map(|s| s.parse().unwrap()).collect::<Vec<_>>().try_into().unwrap();
        assert!(!published && reused <= o3 && o3 + fallback <= total && width == workers as u64, "{text}");
        if kind == "o3_publish" {
            assert!(progress && !publishing && o3 > 0 && o3 + fallback == total, "{text}");
            publishing = true;
            built = total;
        } else if kind == "o3_done" {
            assert!(publishing && o3 + fallback == total && total == built, "{text}");
            assert_eq!(o3, total, "{text}");
            published = true;
        } else { progress = true; }
    }
    assert!(published, "{text}");

    // The requested width is just a budget. Check the actual per-body
    // records on worker threads and the final number of captured objects.
    let mut work = take_o3_work(&base, built);
    if workers > 1 {
        work.sort_unstable();
        assert!(work.windows(2).any(|w| w[0].2 != w[1].2 && w[1].0 < w[0].1), "no overlapping O3 workers");
    }

    // A launch can reconstruct a missing probe from the root. Check both
    // before giving the launcher any opportunity to repair the install.
    let db = cache.join("cache/codedb");
    assert!(db.join("segments").is_dir());
    let mut roots = fs::read_dir(db).unwrap().map(|e| e.unwrap().path()).filter(|p| p.join("root").is_file());
    let db = roots.next().unwrap();
    assert!(roots.next().is_none());
    let root = fs::read(db.join("root")).unwrap();
    let probe = ProbeIndex::decode(&fs::read(db.join("probe")).unwrap()).unwrap();
    let (seal, recipe) = CodeDbRoot::decode_recipe(&root, 0).unwrap();
    assert_eq!((probe.seal, probe.root_root_len, probe.root_crate), (seal, root.len() as u64, recipe.root));

    let code = cache.join("cache/code");
    let before = pool_files(&code);
    let start = std::time::Instant::now();
    let skipped = invoke("precompile");
    let elapsed = start.elapsed();
    assert!(skipped.contains("up_to_date=true"), "{skipped}");
    assert!(elapsed.as_millis() < 500, "O3 verification took {elapsed:?}");
    let report_after = fs::read_to_string(&report).unwrap();
    let events: Vec<_> = report_after.strip_prefix(&text).unwrap().lines().filter(|l| l.starts_with("o3")).collect();
    assert_eq!(events.len(), 1, "{report_after}");
    assert!(events[0].starts_with(&format!("o3_done\t{built}\t{built}\t0\t")), "{report_after}");
    assert_eq!(pool_files(&code), before);
    let invalid_profile = command().args(["precompile", "--offline"]).args(args)
        .env("CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS", "bad").output().unwrap();
    assert!(!invalid_profile.status.success(), "no-edit skip bypassed the resolver");
    assert!(String::from_utf8_lossy(&invalid_profile.stderr).contains("CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS"), "{invalid_profile:?}");
    assert_eq!(pool_files(&code), before);
    // Rebuild serially. Worker arrival order must leave every immutable pack intact.
    let forced = compiler(&base, 1).args(["precompile", "--force", "--offline", "--report-to"]).arg(&report).args(args).output().unwrap();
    assert!(forced.status.success(), "{forced:?}");
    // Both complete walks should choose the same cold subset, even when
    // every newly emitted body can reuse its original pack.
    let cold_count = |log: &str| log.lines().find_map(|line| {
        let value = line.strip_prefix("relax precompile: ")?.strip_suffix(" cold functions routed to fast_emit")?;
        Some(value.parse::<u64>().unwrap())
    }).unwrap_or(0);
    let cold = cold_count(&compile);
    assert_eq!(cold_count(&String::from_utf8_lossy(&forced.stderr)), cold);
    let forced_report = fs::read_to_string(&report).unwrap();
    assert!(forced_report.strip_prefix(&report_after).unwrap().lines().any(|l| l.starts_with("o3_publish\t")), "{forced_report}");
    let size = |files: &HashMap<PathBuf, u64>| files.values().sum::<u64>();
    let after = pool_files(&code);
    let packs = |files: &HashMap<PathBuf, u64>| files.iter()
        .filter(|(p, _)| p.extension().is_some_and(|ext| ext == "pack"))
        .map(|(p, n)| (p.clone(), *n)).collect::<HashMap<_, _>>();
    assert!(!packs(&before).is_empty());
    assert_eq!(packs(&after), packs(&before));
    assert!(size(&after) < size(&before) + (1 << 20), "pool grew from {} to {} bytes", size(&before), size(&after));
    assert!(!base.join("out/ctor").exists(), "recompile ran a constructor");
    check_warm(&invoke("run"), &base, built, cold);
    for out in ["ctor", "entered", "frames"] { fs::remove_file(base.join("out").join(out)).unwrap(); }

    // Interrupt a re-warm through the actual Runner launch-record path.
    // Wait for the first completed body over a pipe, with no timing guess.
    let launch = relax_runner::launch::Launch {
        id: "dispatch".into(), title: "Dispatch".into(), cwd: Some(app.clone()), env: vec![],
        args: ["run", "--quiet", "--offline", "--ahead"].into_iter().chain(args).map(str::to_string).collect(),
    };
    let invalid = relax_runner::launch::Launch { args: vec!["check".into(), "dispatch".into()], ..launch.clone() };
    relax_runner::launch::write(&base.join("home"), &invalid).unwrap();
    let refused = command().args(["precompile", "--app", &launch.id]).output().unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("run launch record"), "{refused:?}");
    relax_runner::launch::write(&base.join("home"), &launch).unwrap();
    let mut child = command().current_dir(&base).args(["precompile", "--app", &launch.id]).env("MAKEPAD_FORCE_PRECOMPILE", "1")
        .env("RELAX_REPORT_TO", "/dev/stdout").stdout(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let started = lines.any(|line| line.unwrap().starts_with("o3\t"));
    if started { child.kill().unwrap(); }
    let status = child.wait().unwrap();
    assert!(started && !status.success(), "expected an interrupted compiler, got {status}");
    assert!(["ctor", "entered", "frames"].iter().all(|out| !base.join("out").join(out).exists()));
    check_warm(&invoke("run"), &base, built, cold);

    // An overlap outside the direct call graph still invalidates the
    // receiver. Reject it before publishing an image or a checkpoint.
    let before = pool_files(&code);
    let path = app.join("src/main.rs");
    let mut source = fs::read_to_string(&path).unwrap();
    source.push_str("\ntrait Clash {} struct Local; impl Clash for Local {} impl Clash for Local {}\n");
    fs::write(path, source).unwrap();
    let conflict = command().args(["precompile", "--offline"]).args(args).output().unwrap();
    assert!(!conflict.status.success(), "{conflict:?}");
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("E0119"), "{conflict:?}");
    assert_eq!(pool_files(&code), before);
}

fn take_o3_work(base: &Path, built: u64) -> Vec<(u64, u64, String)> {
    let mut work = Vec::new();
    let mut slots = HashSet::new();
    for file in fs::read_dir(base).unwrap().flatten() {
        if !file.file_name().to_string_lossy().starts_with("cost.") { continue; }
        for row in fs::read_to_string(file.path()).unwrap().lines() {
            if !row.starts_with("fn\t") { continue; }
            let mut fields = row.split('\t').skip(2);
            let slot = fields.next().unwrap().parse::<u32>().unwrap();
            if fields.nth(1) != Some("O3") { continue; }
            assert!(slots.insert(slot));
            let thread = fields.next().unwrap().to_string();
            let [start, end] = std::array::from_fn(|_| fields.next().unwrap().parse::<u64>().unwrap());
            work.push((start, end, thread));
        }
        fs::remove_file(file.path()).unwrap();
    }
    assert_eq!(slots.len() as u64, built);
    work
}

fn barrier_fields<'a>(log: &'a str, barrier: &str) -> HashMap<&'a str, &'a str> {
    let prefix = format!("[jit-obs] barrier={barrier:?} ");
    log.lines().filter(|l| l.starts_with(&prefix))
        .flat_map(str::split_ascii_whitespace).filter_map(|w| w.split_once('=')).collect()
}

fn check_warm(log: &str, base: &Path, published: u64, cold: u64) {
    assert_eq!(fs::read(base.join("out/ctor")).unwrap(), [7]);
    assert_eq!(fs::read(base.join("out/entered")).unwrap(), [41, 44]);
    assert_eq!(fs::read_to_string(base.join("out/frames")).unwrap(), "82 24");
    for barrier in ["entry", "exit"] {
        let obs = barrier_fields(log, barrier);
        assert_eq!(obs.get("boot_path"), Some(&"pool_v2"), "{log}");
        for key in ["genuine_misses", "fns_compiled", "frontend_requests", "frontend_starts", "tier_stubs_emitted", "tier_promotions",
            "mapped_o3_pgo", "linked_o3_pgo"] {
            assert_eq!(obs.get(key), Some(&"0"), "{barrier} {key}\n{log}");
        }
        let o1 = obs["mapped_o1"].parse::<u64>().unwrap();
        let o3 = obs["mapped_o3_baseline"].parse::<u64>().unwrap();
        assert_eq!(o1, cold, "{barrier}\n{log}");
        assert_eq!(o3 + o1, published, "{barrier}\n{log}");
        assert!(obs["linked_o3_baseline"].parse::<u64>().unwrap() > 0, "{barrier}\n{log}");
    }
}

/// A run whose O3 cache could not be readied compiles on demand and never changes tiers.
fn check_on_demand(log: &str) {
    assert!(log.contains("compiling on demand, at O3 only") && !log.contains("tiered"), "{log}");
}

fn crate_hits(log: &str, name: &str) -> u64 {
    let prefix = format!("pool crate {name} logical=");
    let id = log.lines().find_map(|l| l.strip_prefix(&prefix)).unwrap_or_else(|| panic!("{log}"))
        .split_once(" revision=").unwrap().0;
    let prefix = format!("pool reuse crate={id} hits=");
    log.lines().find_map(|l| l.strip_prefix(&prefix)).unwrap_or_else(|| panic!("{log}"))
        .split_ascii_whitespace().next().unwrap().parse().unwrap()
}

#[test]
fn o3_ahead_publishes_before_main_only_on_a_miss() {
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!("relax-auto-o3-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
    let _scratch = Scratch(base.clone());
    let app = base.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(app.join("Cargo.toml"), r#"
[package]
name = "auto-o3"
version = "0.1.0"
edition = "2021"
[workspace]
"#).unwrap();
    let report = base.join("progress");
    // An app's run starts from its whole O3 cache, linked before main. The words
    // and variables that once chose that, or its tiers, change nothing.
    let mut source = 0;
    for (value, words, o3_only) in [(7, &[][..], None), (7, &["--ahead", "--o3-only"], Some("1")), (9, &["--ahead=minimal"], None), (11, &[], Some("0"))] {
        let miss = value != source;
        if miss {
            source = value;
            fs::write(app.join("src/main.rs"), format!(r#"
                fn main() {{ std::fs::write("../result", [{value}u8]).unwrap(); }}
            "#)).unwrap();
        }
        let mut command = compiler(&base, 2);
        if let Some(o3_only) = o3_only { command.env("RELAX_O3_ONLY", o3_only); }
        let out = command.arg("run").args(words).args(["--offline", "--report-to"]).arg(&report)
            .args(["auto-o3", "--", "--no-live"]).output().unwrap();
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{log}");
        let events = fs::read_to_string(&report).unwrap();
        let done = events.lines().find(|line| line.starts_with("o3_done\t"));
        assert_eq!(done.is_some(), miss, "{events}\n{log}");
        if let Some(line) = done {
            assert_eq!(line.split('\t').nth(5), Some("2"), "{events}");
            assert!(events.find(line).unwrap() < events.find("main\t").unwrap(), "{events}");
        }
        assert!(log.contains("relax pool: prelink=all installed "), "{log}");
        let obs = barrier_fields(&log, "exit");
        assert_eq!(obs.get("boot_path"), Some(&"pool_v2"), "{log}");
        assert_eq!(obs.get("fns_compiled"), Some(&"0"), "{log}");
        assert_eq!(fs::read(base.join("result")).unwrap(), [value]);
        fs::remove_file(base.join("result")).unwrap();
        fs::remove_file(&report).unwrap();
    }
    // Desktop pool storage refuses symlink roots. Do not send a live
    // launcher a failed precompile and an exit for a runnable app.
    let alias = base.join("alias");
    std::os::unix::fs::symlink(&base, &alias).unwrap();
    let out = compiler(&base, 2).env("MAKEPAD_JIT_CACHE_DIR", alias.join("isolated"))
        .args(["run", "--offline", "--report-to"]).arg(&report)
        .arg("auto-o3").output().unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{log}");
    check_on_demand(&log);
    assert!(!log.contains("prelink=all"), "{log}");
    assert!(!fs::read_to_string(&report).unwrap().contains("error\t"));
    assert_eq!(fs::read(base.join("result")).unwrap(), [11]);
}

/// A function's class is its own: a mark adds one build in full to the store every app shares, and
/// each app's other functions stay as they were. Only the A/B override has a cache of its own.
#[test]
fn a_hot_mark_rebuilds_its_function_alone_for_every_app() {
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!("relax-hot-mark-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
    let _scratch = Scratch(base.clone());
    let app = base.join("app");
    for (name, dep, src) in [("shared", "", ""), ("one", "shared = { path = \"../shared\" }", "one"), ("two", "shared = { path = \"../shared\" }", "two"), ("three", "shared = { path = \"../shared\" }", "three")] {
        fs::create_dir_all(app.join(name).join("src")).unwrap();
        fs::write(app.join(name).join("Cargo.toml"), format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\n{dep}\n")).unwrap();
        if !src.is_empty() {
            fs::write(app.join(name).join("src/main.rs"), format!(
                "fn main() {{ std::fs::write(\"../{src}\", shared::sum(std::hint::black_box(100)).to_string()).unwrap(); }}")).unwrap();
        }
    }
    fs::write(app.join("Cargo.toml"), "[workspace]\nresolver = \"2\"\nmembers = [\"one\", \"two\", \"three\", \"shared\"]\n").unwrap();
    let shared = |mark: &str| fs::write(app.join("shared/src/lib.rs"), format!(r#"
        fn step(x: u32) -> u32 {{ x.rotate_left(5) ^ 0x9e37 }}
        #[inline(never)] fn other(n: u32) -> u32 {{ (0..n).fold(7, |a, i| step(a) ^ i) }}
        pub fn sum(n: u32) -> u32 {{ mix(n) ^ other(n) }}
        {mark} #[inline(never)] fn mix(n: u32) -> u32 {{ let mut a = 1; for i in 0..n {{ a = step(a).wrapping_add(i); }} a }}
    "#)).unwrap();
    let report = base.join("progress");
    // The functions built, not taken from the store.
    let precompile = |package: &str, class: Option<&str>| {
        let mut command = compiler(&base, 2);
        if let Some(class) = class { command.env("RELAX_AOT_CLASS", class); }
        let out = command.args(["precompile", "--offline", "--report-to"]).arg(&report).arg(package).output().unwrap();
        let log = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success() && !log.contains("warning"), "{log}");
        let events = fs::read_to_string(&report).unwrap();
        fs::remove_file(&report).unwrap();
        events.lines().find(|l| l.starts_with("o3_done\t")).map_or(0, |l| {
            let field = |n: usize| l.split('\t').nth(n).unwrap().parse::<usize>().unwrap();
            field(1) - field(6)
        })
    };
    shared("");
    let all = precompile("one", None);
    assert!(all > 100, "{all}");
    let second = precompile("two", None);
    assert!(second < 10, "the second app builds its own code alone: {second} of {all}");
    shared("#[relax(hot)]");
    // An attribute belongs to its crate's interface: mix, other and the main that holds sum.
    for app in ["one", "two"] {
        let built = precompile(app, None);
        assert!((1..=3).contains(&built), "{app}: the mark builds its own crate's functions alone: {built}");
    }
    let third = precompile("three", None);
    assert!(third < 10, "a new app takes the build in full and the bounded ones: {third} of {all}");
    let full = precompile("one", Some("full"));
    assert!((100..all).contains(&full), "the override has its own cache, and copies away more functions: {full} of {all}");
    assert_eq!(precompile("one", None), 0, "and leaves the default's alone");

    let out = compiler(&base, 2).env("RELAX_AOT_CLASS", "most").args(["precompile", "--offline", "one"]).output().unwrap();
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("RELAX_AOT_CLASS"));
}

#[test]
fn unanchored_path_dependency_still_runs_with_ahead() {
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!("relax-outside-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
    let _scratch = Scratch(base.clone());
    for (name, manifest, file, source) in [
        ("dep", "", "lib", "pub fn value() -> u8 { 17 }"),
        ("app", "[workspace]\n[dependencies]\ndep = { path = \"../dep\" }", "main",
            r#"fn main() {
                let prelink = std::env::var("RELAX_PRELINK_ALL").is_ok_and(|v| v == "1") as u8;
                std::fs::write("../result", [dep::value(), prelink]).unwrap();
            }"#),
    ] {
        let dir = base.join(name);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("Cargo.toml"), format!("[package]\nname=\"{name}\"\nversion=\"0.1.0\"\nedition=\"2021\"\n{manifest}\n")).unwrap();
        fs::write(dir.join(format!("src/{file}.rs")), source).unwrap();
    }
    let report = base.join("progress");
    let out = compiler(&base, 2)
        .args(["run", "--ahead", "--o3-only", "--offline", "--report-to"]).arg(&report)
        .args(["app", "--", "--o3-only"]).output().unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{log}");
    check_on_demand(&log);
    let events = fs::read_to_string(&report).unwrap();
    assert!(!events.contains("o3_done\t") && !events.contains("error\t"), "{events}");
    assert_eq!(fs::read(base.join("result")).unwrap(), [17, 1]);
}

#[test]
fn feature_and_inline_changes_recertify_shared_bodies_before_launch() {
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!("relax-features-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
    let _scratch = Scratch(base.clone());
    let app = base.join("app");
    for dir in ["src", "widgets/src", "leaf/src"] { fs::create_dir_all(app.join(dir)).unwrap(); }
    let package = |name| format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    fs::write(app.join("Cargo.toml"), package("paint") + r#"
[workspace]
[dependencies]
widgets = { path = "widgets" }
leaf = { path = "leaf" }
[features]
extra = ["leaf/extra"]
"#).unwrap();
    fs::write(app.join("widgets/Cargo.toml"), package("widgets") + "[dependencies]\nleaf = { path = \"../leaf\" }\n").unwrap();
    fs::write(app.join("leaf/Cargo.toml"), package("leaf") + "[features]\nextra = []\n").unwrap();
    fs::write(app.join("widgets/src/lib.rs"), "#[inline(never)] pub fn paint_pixel(x: u8) -> u8 { leaf::colour(x) }").unwrap();
    let main = r#"fn main() {
        std::fs::write("../result", [widgets::paint_pixel(std::hint::black_box(1))]).unwrap();
    }"#;
    fs::write(app.join("src/main.rs"), main).unwrap();
    let leaf = |colour: u8| fs::write(app.join("leaf/src/lib.rs"), format!(r#"
        #[inline] pub fn colour(x: u8) -> u8 {{ x ^ if cfg!(feature = "extra") {{ {colour} }} else {{ 2 }} }}
    "#)).unwrap();
    enum Reuse { None, Core, Widgets }
    let check = |extra: bool, inline: bool, expect: u8, reuse: Reuse| {
        let run = |action| {
            let mut cmd = compiler(&base, 2);
            cmd.args([action, "--offline"]).env("RELAX_VERBOSE", "1").env("RELAX_INLINE_TRACE", "::paint_pixel");
            if action == "run" { cmd.arg("--ahead"); }
            else { cmd.env("RELAX_FN_COST", base.join("cost")); }
            cmd.arg("paint");
            if extra { cmd.args(["--features", "extra"]); }
            if inline { cmd.env_remove("RELAX_OPT"); } else { cmd.env("RELAX_OPT", "-inline"); }
            let out = cmd.output().unwrap();
            let log = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{action} {}\n{log}", out.status);
            log.into_owned()
        };
        let log = run("precompile");
        let summary = log.lines().find(|l| l.starts_with("makepad precompile:") && l.contains(" reused,")).unwrap_or_else(|| panic!("{log}"));
        assert_eq!(summary.contains(", 0 reused,"), matches!(reuse, Reuse::None), "{summary}");
        // Count actual O3 worker records independently of the adoption
        // counter. Every hit must skip its out-of-line compilation.
        let o3 = summary.strip_prefix("makepad precompile: ").unwrap().split_once('/').unwrap().0.parse::<u64>().unwrap();
        let hits = summary.split_once(" reused,").unwrap().0.split_ascii_whitespace().next_back().unwrap().parse::<u64>().unwrap();
        assert!(summary.contains(", 0 fallback,"), "{summary}");
        assert!(o3 > hits);
        take_o3_work(&base, o3 - hits);
        let reused = matches!(reuse, Reuse::Widgets);
        assert_eq!(crate_hits(&log, "widgets"), u64::from(reused), "{log}");
        assert_eq!(log.lines().any(|l| l.contains("::paint_pixel: take ") && l.contains("::colour")), inline && !reused, "{log}");
        assert!(!base.join("result").exists());
        let log = run("run");
        assert_eq!(fs::read(base.join("result")).unwrap(), [expect]);
        fs::remove_file(base.join("result")).unwrap();
        for name in ["entry", "exit"] {
            let obs = barrier_fields(&log, name);
            assert_eq!(obs.get("boot_path"), Some(&"pool_v2"), "{log}");
            assert_eq!(obs.get("genuine_misses"), Some(&"0"), "{log}");
            assert_eq!(obs.get("fns_compiled"), Some(&"0"), "{log}");
        }
    };
    leaf(4);
    check(false, true, 3, Reuse::None);
    check(true, true, 5, Reuse::Core);
    leaf(8);
    check(true, true, 9, Reuse::Core);
    check(true, false, 9, Reuse::None);

    // The allocator static changes, even when its type stays the same.
    // Neither change may evict the unrelated shared function.
    for provider in ["FIRST", "SECOND"] {
        fs::write(app.join("src/main.rs"), format!("{main}\n#[global_allocator] static {provider}: std::alloc::System = std::alloc::System;")).unwrap();
        check(true, true, 9, Reuse::Widgets);
    }
}

#[test]
fn precompile_reuses_allocating_code_and_binds_each_apps_global_allocator() {
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!("relax-allocator-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
    let _scratch = Scratch(base.clone());
    let app = base.join("app");
    for name in ["shared", "plain", "other", "counting"] {
        fs::create_dir_all(app.join(name).join("src")).unwrap();
        let mut package = format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
        if name != "shared" { package.push_str("[dependencies]\nshared = { path = \"../shared\" }\n"); }
        fs::write(app.join(name).join("Cargo.toml"), package).unwrap();
    }
    fs::write(app.join("Cargo.toml"), r#"[workspace]
members = ["shared", "plain", "other", "counting"]
resolver = "2"
"#).unwrap();
    fs::write(app.join("shared/src/lib.rs"), r#"
        use std::alloc::{alloc, alloc_zeroed, dealloc, realloc, Layout};
        #[inline(never)]
        pub fn exercise() {
            let layout = Layout::new::<u64>();
            let larger = Layout::new::<[u64; 2]>();
            unsafe {
                let p = alloc(layout);
                assert!(!p.is_null());
                *p = 42;
                let p = realloc(p, layout, larger.size());
                assert!(!p.is_null() && *p == 42);
                dealloc(p, larger);
                let p = alloc_zeroed(layout);
                assert!(!p.is_null() && *p == 0);
                dealloc(p, layout);
            }
        }
    "#).unwrap();
    for name in ["plain", "other"] {
        fs::write(app.join(name).join("src/main.rs"), "fn main() { shared::exercise(); }").unwrap();
    }
    fs::write(app.join("counting/src/main.rs"), r#"
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        struct Counting;
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        #[global_allocator] static HEAP: Counting = Counting;
        unsafe impl GlobalAlloc for Counting {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                CALLS.fetch_add(1, Relaxed);
                System.alloc(layout)
            }
            unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
                CALLS.fetch_add(1, Relaxed);
                System.alloc_zeroed(layout)
            }
            unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
                CALLS.fetch_add(1, Relaxed);
                System.realloc(p, layout, size)
            }
            unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
                CALLS.fetch_add(1, Relaxed);
                System.dealloc(p, layout)
            }
        }
        fn main() {
            let before = CALLS.load(Relaxed);
            shared::exercise();
            assert_eq!(CALLS.load(Relaxed) - before, 5);
        }
    "#).unwrap();
    // Code that calls the default allocator directly serves only the apps that use it.
    for (name, hits) in [("plain", 0), ("other", 1), ("counting", 0)] {
        let out = compiler(&base, 2).args(["precompile", "--offline", name]).env("RELAX_VERBOSE", "1").output().unwrap();
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{log}");
        assert_eq!(crate_hits(&log, "shared"), hits, "{log}");
        let out = compiler(&base, 2).args(["run", "--ahead", "--offline", name]).output().unwrap();
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{log}");
        for barrier in ["entry", "exit"] {
            let obs = barrier_fields(&log, barrier);
            assert_eq!(obs.get("boot_path"), Some(&"pool_v2"), "{log}");
            for key in ["fns_compiled", "genuine_misses", "frontend_requests"] {
                assert_eq!(obs.get(key), Some(&"0"), "{barrier} {key}\n{log}");
            }
        }
    }
}

/// A restart in place of an app's run (Reload JIT, the ring's Update ready) precompiles the edit
/// as the run's start did, in the run's window: the pass reports to a file of its own (never the
/// launcher's), as the boot's progress, and the run then starts warm from the fresh O3 cache. An
/// edit that does not compile fails the pass, and the fix's pass makes the cache warm again. A
/// pass called off (another relaunch, the window closed) ends unpublished and is waited for.
#[test]
fn a_relaunch_precompiles_its_edit_in_its_window_and_starts_warm() {
    use relax_compiler::run_state::Phase;
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!("relax-relaunch-o3-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
    let _scratch = Scratch(base.clone());
    let app = base.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(app.join("Cargo.toml"), "[package]\nname = \"relaunch-o3\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n").unwrap();
    let edit = |value: &str| fs::write(app.join("src/main.rs"), format!(r#"
        fn main() {{ let value: u8 = {value}; std::fs::write("../result", [value]).unwrap(); }}
    "#)).unwrap();
    // the launcher's report of the run's start, which no relaunch writes to
    let launch = base.join("launch");
    let run = |value: u8, precompiled: bool| {
        let out = compiler(&base, 2).args(["run", "--offline", "--report-to"]).arg(&launch)
            .arg("relaunch-o3").output().unwrap();
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{log}");
        let events = fs::read_to_string(&launch).unwrap();
        assert_eq!(events.lines().any(|line| line.starts_with("o3_done\t")), precompiled, "{events}\n{log}");
        assert!(log.contains("relax pool: prelink=all installed "), "{log}");
        let obs = barrier_fields(&log, "exit");
        assert_eq!((obs.get("boot_path"), obs.get("fns_compiled")), (Some(&"pool_v2"), Some(&"0")), "{log}");
        assert_eq!(fs::read(base.join("result")).unwrap(), [value]);
        fs::remove_file(&launch).unwrap();
    };
    // the relaunch's pass: the start's options and package, the report its own
    let relaunch = |called_off: bool| {
        let report = relax_runner::PrecompileReport::new().unwrap();
        let path = report.path().to_path_buf();
        let mut precompile = compiler(&base, 2);
        precompile.env("RELAX_PRELINK_ALL", "1").env("RELAX_REPORT_TO", &launch)
            .args(["precompile", "--report-to"]).arg(&path).args(["--ahead", "--offline", "relaunch-o3"]);
        let mut steps = Vec::new();
        let done = report.follow(precompile, |phase, done, total, item| steps.push((phase, done, total, item.to_string())), || called_off);
        assert!(!path.exists() && !launch.exists(), "the pass's report goes with it, the launcher's is never written");
        (done, steps)
    };
    edit("7");
    run(7, true);

    edit("9");
    let (done, steps) = relaunch(false);
    assert_eq!(done, Ok(()), "{steps:?}");
    assert!(steps.iter().any(|(phase, ..)| *phase == Phase::Codegen), "{steps:?}");
    // the bodies of the O3 walk and its publication (the crates of the load are counted apart)
    let counted: Vec<(Phase, u64, u64)> = steps.iter().filter(|(phase, ..)| *phase != Phase::Parse)
        .filter_map(|(phase, done, total, _)| Some((*phase, (*done)?, (*total)?))).collect();
    assert!(counted.windows(2).all(|w| w[0].1 <= w[1].1 && w[0].2 <= w[1].2), "{steps:?}");
    let (phase, built, reached) = *counted.last().unwrap();
    assert!(phase == Phase::Link && built == reached && built > 0, "{steps:?}");
    run(9, false);

    edit("\"nine\"");
    let (failed, _) = relaunch(false);
    assert!(failed.unwrap_err().starts_with("O3 precompile failed"));
    // a start on the same edit shows its error, runs nothing and stays O3-only
    fs::remove_file(base.join("result")).unwrap();
    let out = compiler(&base, 2).args(["run", "--ahead", "--offline", "relaunch-o3"]).output().unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && log.contains("mismatched types"), "{log}");
    check_on_demand(&log);
    assert!(!base.join("result").exists());

    edit("11");
    assert_eq!(relaunch(false).0, Ok(()));
    run(11, false);

    // called off as it starts: it ends unpublished, and the next start precompiles the edit
    edit("13");
    assert_eq!(relaunch(true).0, Err("the O3 precompile was called off".into()));
    run(13, true);
}
