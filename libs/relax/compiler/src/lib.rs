//! Relax: the compiler, JIT runtime and std as a library. Source-matched linked proc macros
//! run natively; all other implementations use the JIT host (pmhost.rs). Embedders (the
//! `makepad` loader) set lexer extension points (lexer::register_raw_body) before `cli_main`.
//! `cli_main` is the command line driver (the `makepad` binary):
//!   makepad parse <units.json> [threads]   parse the crate graph, time it, write the census
//!   makepad file <path> [edition]          parse one file, report errors
//!   makepad clean [-p <package>]           remove the workspace's <target>/relax (or one app's files)
//!   makepad clean --shared-code            remove the shared code stores of builds not running
//!   makepad run [opts] <package> [cargo flags] [-- args]   boot a cargo package from source (run.rs)

// thread-locals take no pthread key each on Android (libs/thread_local)
#[macro_use(thread_local)]
extern crate makepad_thread_local;

#[macro_use]
#[path = "../../print_vfs.rs"]
mod _print;

/// First statement of a test that builds, runs or drops a JIT unit: the test runs alone in a
/// child process of this test binary, and the calling process only checks its verdict. The JIT
/// runtime's state is process-wide by design (one program per process): the unit a lazy compile
/// reaches (`jit::UNIT`), the exit latch a dropped unit sets (`preempt::stop_all`: from then on
/// no cache key is made and preemptible checks unwind), the tier and speculation workers. Tests
/// sharing a process saw each other's units: a lazily compiled slot of one test was built in
/// another's unit (the parallel suite aborted: "failed to initiate panic" / "free(): invalid
/// pointer"), and every test after the first dropped unit found the cache stopped.
///
/// The process sizes its CPU budget from MAKEPAD_CPU_CORES (a gate's share of its lease,
/// land_gate.sh step_testrun). A test whose checks need a budget of a certain shape gives its
/// own process the cores it needs with `isolated_test!(name, cores = N)`, not the share it ran in.
#[cfg(test)]
macro_rules! isolated_test {
    ($name:ident) => {
        if !$crate::test_child::run_alone(module_path!(), stringify!($name)) {
            return;
        }
    };
    ($name:ident, cores = $cores:expr) => {
        if !$crate::test_child::run_alone_with_cores(module_path!(), stringify!($name), Some($cores)) {
            return;
        }
    };
}

#[cfg(test)]
mod test_child {
    use std::process::{Command, ExitStatus, Output};
    use std::sync::{Condvar, Mutex};

    const CHILD: &str = "RELAX_TEST_CHILD";

    /// Children of this test binary at once. Under the JIT each is a whole run of the binary, its
    /// program loaded: 1.1 to 1.5 GB. The suite's threads started one each, up to 30 processes at
    /// once (38 GB summed, 11-08); a slot per child keeps them to this.
    const SLOTS: usize = 3;

    static FREE: Mutex<usize> = Mutex::new(SLOTS);
    static FREED: Condvar = Condvar::new();

    /// A slot, held while its child runs.
    pub struct Slot(());

    impl Drop for Slot {
        fn drop(&mut self) {
            *FREE.lock().unwrap() += 1;
            FREED.notify_one();
        }
    }

    /// A slot for a child of this test binary (`current_exe()`), once one is free.
    pub fn slot() -> Slot {
        let mut free = FREE.lock().unwrap();
        while *free == 0 {
            free = FREED.wait(free).unwrap();
        }
        *free -= 1;
        Slot(())
    }

    /// `command` (a child of this test binary) run to its end in a slot, its output kept.
    pub fn output(command: &mut Command) -> Output {
        let _slot = slot();
        command.output().unwrap()
    }

    /// `output`, the child ended once it has run `secs`: Err with what it wrote until then and
    /// its state before it was ended (`hung_state`).
    #[cfg(unix)]
    fn output_within(command: &mut Command, secs: u64) -> Result<Output, (Output, String)> {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let _slot = slot();
        let child = command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
        let pid = child.id() as i32;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(child.wait_with_output().unwrap());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(secs)) {
            Ok(out) => Ok(out),
            Err(_) => {
                let state = hung_state(pid as u32);
                unsafe { kill(pid, 9) };
                Err((rx.recv().unwrap(), state))
            }
        }
    }

    /// A child past its deadline, as it is (a hang diagnoses itself the first time it happens):
    /// its JIT's `why-hung` (the wait chain, every thread's stack with each frame's code version
    /// and tier) and `jit queue`, each given 20 s; when its JIT does not answer (its inspector
    /// waits too, as in a malloc lock), the system's view: `sample` on macOS, each thread's state
    /// and wait channel on Linux.
    #[cfg(unix)]
    fn hung_state(pid: u32) -> String {
        let mut out = String::new();
        for line in ["why-hung", "jit queue"] {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut got: Vec<String> = Vec::new();
                let r = match makepad_remote::discovery::by_pid(pid) {
                    Some(app) => crate::inspect::client::ask(&app, line, &mut |l| {
                        got.push(l.to_string());
                        true
                    })
                    .map_err(|e| e.to_string()),
                    None => Err("no inspect server (no discovery file)".to_string()),
                };
                let _ = tx.send(r.map(|_| got.join("\n")));
            });
            match rx.recv_timeout(std::time::Duration::from_secs(20)) {
                Ok(Ok(text)) => out.push_str(&format!("-- {line}\n{text}\n")),
                Ok(Err(why)) => {
                    out.push_str(&format!("-- {line}: {why}\n"));
                    break;
                }
                Err(_) => {
                    out.push_str(&format!("-- {line}: no answer in 20 s\n"));
                    break;
                }
            }
        }
        if !out.contains("-- jit queue\n") {
            out.push_str(&os_threads(pid));
        }
        out
    }

    #[cfg(target_os = "macos")]
    fn os_threads(pid: u32) -> String {
        match Command::new("/usr/bin/sample").args([&pid.to_string(), "2", "-mayDie", "-file", "/dev/stdout"]).output() {
            Ok(o) => format!("-- sample\n{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)),
            Err(e) => format!("-- sample: {e}\n"),
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn os_threads(pid: u32) -> String {
        let mut out = String::from("-- threads (tid, name, state, wait channel)\n");
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else { return out + "(no /proc)\n" };
        for t in tasks.flatten() {
            let dir = t.path();
            let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
            let stat = read("stat");
            let state = stat.rsplit_once(") ").and_then(|(_, rest)| rest.split_whitespace().next()).unwrap_or("?").to_string();
            out.push_str(&format!("  {} {} {} {}\n", t.file_name().to_string_lossy(), read("comm").trim(), state, read("wchan").trim()));
        }
        out
    }

    /// `command` (a child of this test binary) run to its end in a slot.
    pub fn status(command: &mut Command) -> ExitStatus {
        let _slot = slot();
        command.status().unwrap()
    }

    /// True in the child (run the test body); in the parent, runs the child and returns false
    /// once it passed (a failure panics with the child's output).
    pub fn run_alone(module: &str, name: &str) -> bool {
        run_alone_with_cores(module, name, None)
    }

    /// `run_alone`, with an optional CPU budget for the child instead of its parent's share.
    pub fn run_alone_with_cores(module: &str, name: &str, cores: Option<usize>) -> bool {
        run_alone_as(module, name, cores, None)
    }

    /// `run_alone` for a test whose regression is a hang: a child that has not ended `secs` after
    /// it started is ended, and the test fails saying so (Windows: run to its end, no deadline).
    #[cfg(any(target_vendor = "apple", all(any(target_os = "linux", windows), target_arch = "x86_64")))]
    pub fn run_alone_within(module: &str, name: &str, secs: u64) -> bool {
        run_alone_as(module, name, None, Some(secs))
    }

    fn run_alone_as(module: &str, name: &str, cores: Option<usize>, within: Option<u64>) -> bool {
        let module = module.split_once("::").map_or("", |(_, rest)| rest);
        let test = if module.is_empty() { name.to_string() } else { format!("{module}::{name}") };
        if std::env::var(CHILD).is_ok_and(|t| t == test) {
            return true;
        }
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", &test, "--include-ignored", "--test-threads=1", "--nocapture"])
            .env(CHILD, &test);
        if let Some(cores) = cores {
            command.env("MAKEPAD_CPU_CORES", cores.to_string());
        }
        let output = match within {
            None => output(&mut command),
            #[cfg(unix)]
            Some(secs) => output_within(&mut command, secs).unwrap_or_else(|(out, state)| {
                panic!("{test} in its own process: it had not ended {secs} s after it started (ended)\n{}\n{}\n-- its state at the deadline\n{state}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
            }),
            #[cfg(not(unix))]
            Some(_) => output(&mut command),
        };
        let all = format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        if !(output.status.success() && all.contains("test result: ok. 1 passed")) {
            panic!("{test} in its own process: {}\n{all}", child_cause(&all, &test, output.status));
        }
        false
    }

    /// A failed child's cause for the panic's first line, the line a bucket's summary shows: the
    /// message its test thread panicked with and where; else that of the first panic the JIT
    /// reported uncaught (`report: {..}`, under the JIT a panic's only line at times), else the
    /// first other thread's; or how the child ended without one.
    fn child_cause(all: &str, test: &str, status: ExitStatus) -> String {
        let lines: Vec<&str> = all.lines().collect();
        let panics = || lines.windows(2).filter_map(|w| {
            let (who, at) = w[0].strip_prefix("thread '")?.split_once(" panicked at ")?;
            Some((who.split_once('\'').map_or(who, |(name, _)| name), format!("{} (panicked at {})", w[1].trim(), at.trim_end_matches(':'))))
        });
        let reported = || lines.iter().find_map(|line| {
            let report = line.trim_start().strip_prefix("report: {\"kind\":\"panic\"")?;
            Some(format!("{} (panicked at {})", json_field(report, "message")?, json_field(report, "location")?))
        });
        match panics().find(|(who, _)| *who == test).map(|(_, cause)| cause).or_else(reported).or_else(|| panics().next().map(|(_, cause)| cause)) {
            Some(cause) => cause,
            None if status.success() => "it ran no test".to_string(),
            None => format!("it ended with {status} and no panic"),
        }
    }

    /// The first line of the string field `key` of one JSON object's text, its escapes read (a
    /// report's message).
    fn json_field(object: &str, key: &str) -> Option<String> {
        let mut chars = object.split_once(&format!("\"{key}\":\""))?.1.chars();
        let mut out = String::new();
        while let Some(c) = chars.next() {
            match c {
                '"' => return Some(out),
                '\\' => match chars.next()? {
                    'n' => return Some(out),
                    'u' => out.push(char::from_u32(u32::from_str_radix(&chars.by_ref().take(4).collect::<String>(), 16).ok()?).unwrap_or('?')),
                    e => out.push(e),
                },
                c => out.push(c),
            }
        }
        None
    }
}

pub mod front;
pub mod global_asm;
pub mod selfexe;
pub mod live;
pub mod reload;
pub mod modules;
pub mod sandbox;
pub mod tool;
pub mod stale;
pub mod invalid;
pub mod domain;
mod sections;
pub(crate) mod domain_res;
pub(crate) mod domain_threads;
pub mod jit;
pub mod program_os;
pub mod web;
pub mod web32;
pub mod coverage;
pub mod owner;
#[cfg(unix)]
pub mod forkexec;
pub mod lifeline;
pub mod postframe;
mod nounwind;
pub mod os;
pub mod lower;
pub mod simd;
pub mod cabi;
pub use relax_types::*;
/// This crate's own source stamp, shadowing the one re-exported by relax-types.
pub const SRC_STAMP: u128 = relax_session::parse_src_stamp(env!("RELAX_SRC_STAMP"));
pub mod run;
mod first_frame;
pub mod hot_failure;
pub mod restart_parent;
pub mod run_end;
mod harness;
mod test_pkg;
mod test_serve;
pub mod tui;
pub mod check;
mod check_order;
mod check_reuse;
/// Body verdicts: a body whose stored verdict stands is replayed, not checked.
mod check_bodies;
mod typeck_bg;
mod gandalf_out;
pub mod serve;
pub mod code_view;
mod serve_rpc;
/// `makepad check -p a -p b ...`: a process per package, several side by side, output in order.
mod check_packages;
#[path = "serve_query.rs"]
mod editor_query;
mod serve_query {
    pub use crate::editor_query::position;
    pub use crate::serve::schema;
}
mod serve_os;
pub mod boundary;
pub mod provided;
pub mod pmhost;
mod native_macros;
pub mod ctfe;
mod ctfe_twin;
mod valtrees;
pub mod syms;
// hardware AES-GCM a program finds by name (jit/link.rs loader_symbol)
mod host_syms;
#[cfg_attr(not(feature = "cross-backends"), path = "aot/native_only.rs")]
pub mod wasm_export;
#[cfg(feature = "cross-backends")]
#[path = "aot/code_classes.rs"]
mod code_classes;
#[cfg(feature = "cross-backends")]
pub mod aot_kernel;
#[cfg(feature = "cross-backends")]
pub mod aot_resident;
#[cfg(feature = "cross-backends")]
pub mod aot_macho;
#[cfg(feature = "cross-backends")]
pub mod aot_elf;
pub mod aot_unwind;
#[cfg(all(test, feature = "cross-backends"))]
mod aot_kernel_tests;
pub mod pack;
pub mod store;
pub mod cache_epoch;
pub mod codegen_id;
pub mod cache;
pub mod codedb;
/// the digest gate's digests and its patch count (JITPERF)
pub(crate) mod gate;
pub mod clean;
pub mod mainprof;
pub mod inspect;
pub mod memreport;
pub mod registry_net;

/// The system allocator (Relax's own malloc zone once a program swaps the default zone:
/// zone_alloc.rs), with per-subsystem accounting when RELAX_MEM_REPORT is set (memstat.rs).
#[global_allocator]
static GLOBAL_ALLOC: memstat::Counting = memstat::Counting;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

/// The command line driver: `makepad <command> ..` (also the `makepad` loader's).
/// What this compiler was built from (jit::PROVENANCE).
pub use jit::PROVENANCE;

/// The same, as a marker other binaries find in this one's bytes (provenance_of).
#[used]
static PROVENANCE_MARK: &str = concat!("<<RELAX-PROVENANCE:", env!("RELAX_PROVENANCE"), ">>");

/// The compiler stamp a binary file carries (its PROVENANCE_MARK), if any.
pub fn provenance_of(path: &std::path::Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let tag = b"<<RELAX-PROVENANCE:";
    let i = bytes.windows(tag.len()).position(|w| w == tag)? + tag.len();
    let j = bytes[i..].windows(2).position(|w| w == b">>")?;
    Some(String::from_utf8_lossy(&bytes[i..i + j]).into_owned())
}

/// The Rust release Relax's std and language follow (the toolchain the entry scripts pin). A build
/// script's RUSTC is Relax itself; asked `--version`, it answers this (relax_as_rustc).
pub const RUSTC_VERSION: &str = "1.98.0";

/// RELAX_AS_RUSTC=1: a build script's RUSTC is Relax itself, as a process (a script whose own
/// spawn of RUSTC the host answers in-process, tool.rs, never starts one). Returns whether it
/// answered (`rustc_answer`); a failed answer exits with its status.
pub fn relax_as_rustc() -> bool {
    let args: Vec<String> = os::proc::args_bytes().iter().skip(1).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    if std::env::var_os("RELAX_AS_RUSTC").is_none() && !native::is_target_rustc_probe(&args) {
        return false;
    }
    // the script's own run (and a nested script's) is a Relax command, not a RUSTC question
    if args.first().is_some_and(|a| a == "run") {
        return false;
    }
    // probes pipe a program in (cargo's target info, rustix, autocfg): read it all, as rustc
    // would, so the writer never sees a broken pipe
    let mut input = Vec::new();
    if args.iter().any(|a| a == "-") {
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut input);
    }
    let (status, out, err) = rustc_answer(&args, &input);
    {
        use std::io::Write;
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(&out);
        let _ = o.flush();
        let _ = std::io::stderr().write_all(&err);
    }
    if status != 0 {
        std::process::exit(status);
    }
    true
}

/// What Relax answers as a build script's RUSTC, asked `args` (after the program) with `input` on
/// its stdin: the exit status, stdout and stderr. `--version` / `-vV` / `-V` answer as a rustc of
/// RUSTC_VERSION would (build scripts such as libc's read the minor version); `--print` requests
/// about the target (cargo's target-info probe, which `cargo metadata --filter-platform` runs)
/// answer from Relax's own target model (print_as_rustc). Anything else asked of RUSTC (a compile
/// probe: autocfg, rustc_version's `--emit`) fails with status 1, as a missing rustc would: Relax
/// is not rustc, and the script decides.
pub fn rustc_answer(args: &[String], input: &[u8]) -> (i32, Vec<u8>, Vec<u8>) {
    // the session of this process's own options: a question's words are rustc's, never Relax's
    // (a script's `$RUSTC --allow-c` sets nothing of the run's)
    let sess = match answer_session() {
        Ok(s) => s,
        Err(e) => return (2, Vec::new(), format!("{}: {e}\n", crate::tool_name()).into_bytes()),
    };
    let out = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["--version"] | ["-V"] => format!("rustc {} (Relax {})\n", RUSTC_VERSION, PROVENANCE),
        ["-vV"] | ["--version", "--verbose"] | ["--verbose", "--version"] | ["-V", "--verbose"] | ["--verbose", "-V"] => format!(
            "rustc {v} (Relax {p})\nbinary: rustc\ncommit-hash: unknown\ncommit-date: unknown\nhost: {h}\nrelease: {v}\n",
            v = RUSTC_VERSION,
            p = PROVENANCE,
            h = crate::cfg::CfgSet::machine(sess, &[]).triple()
        ),
        _ => match print_as_rustc(sess, args, input) {
            Ok(out) => out,
            Err(e) => return (1, Vec::new(), format!("relax: not rustc: a build script asked RUSTC {:?}: {}\n", args, e).into_bytes()),
        },
    };
    (0, out.into_bytes(), Vec::new())
}

/// The `--print` requests of a rustc command line, answered for Relax's target model the way
/// rustc_driver_impl print_crate_info answers them (in command-line order, nothing compiled):
/// `cfg` (CfgSet of `--target`, else of this machine, plus `--cfg`), `file-names` and `crate-name`
/// (rustc_session output.rs filename_for_input with the target's affixes; a crate type the target
/// cannot produce is dropped with rustc's warning), `sysroot` (Relax's std sources), `split-debuginfo`
/// (the target's supported kinds), `host-tuple`. Err for anything else: any option outside those and
/// lint levels, an input whose crate attributes would matter, an unknown target.
pub fn print_as_rustc(sess: &std::sync::Arc<crate::Session>, args: &[String], input: &[u8]) -> Result<String, String> {
    let (mut prints, mut crate_types, mut cfgs) = (Vec::new(), Vec::new(), Vec::new());
    let (mut target, mut crate_name, mut inputs): (Option<String>, Option<String>, Vec<String>) = (None, None, Vec::new());
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        // `--opt=value`, `--opt value`, and `-Xvalue` / `-X value` for the one-letter lint options
        let (name, inline) = match a.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (a, None),
        };
        let value = |i: &mut usize| -> Result<String, String> {
            if let Some(v) = &inline {
                return Ok(v.clone());
            }
            *i += 1;
            args.get(*i).cloned().ok_or_else(|| format!("{name} needs a value"))
        };
        match name {
            "--print" => prints.push(value(&mut i)?),
            "--target" => target = Some(value(&mut i)?),
            "--crate-type" => crate_types.extend(value(&mut i)?.split(',').map(str::to_string)),
            "--crate-name" => crate_name = Some(value(&mut i)?),
            "--cfg" => cfgs.push(value(&mut i)?),
            // lint levels change no print
            "--cap-lints" | "--check-cfg" => {
                value(&mut i)?;
            }
            "-W" | "-A" | "-D" | "-F" => {
                i += 1;
            }
            _ if a.len() > 2 && (a.starts_with("-W") || a.starts_with("-A") || a.starts_with("-D") || a.starts_with("-F")) => {}
            "-" => inputs.push(a.to_string()),
            _ if !a.starts_with('-') => inputs.push(a.to_string()),
            _ => return Err(format!("`{a}` is not a print request")),
        }
        i += 1;
    }
    if prints.is_empty() {
        return Err("no `--print` request".to_string());
    }
    let cs = match &target {
        None => crate::cfg::CfgSet::machine(sess, &[]),
        Some(t) => {
            use crate::options::CheckTarget as C;
            crate::cfg::CfgSet::for_target(sess, C::from_triple(t).ok_or_else(|| format!("could not find specification for target \"{t}\""))?, &[])
        }
    };
    let triple = cs.triple();
    let attrs_matter = prints.iter().any(|p| p == "file-names" || p == "crate-name");
    if attrs_matter && (inputs.len() != 1 || inputs[0] != "-" || !input.iter().all(u8::is_ascii_whitespace)) {
        // rustc reads #![crate_name] / #![crate_type] of the input here
        return Err("file-names / crate-name of a source input".to_string());
    }
    let name = crate_name.unwrap_or_else(|| "rust_out".to_string());
    if crate_types.is_empty() {
        crate_types.push("bin".to_string());
    }
    // rustc_target spec: (dll prefix, dll suffix, exe suffix, staticlib prefix, staticlib suffix,
    // split-debuginfo kinds, only_cdylib)
    let (dll_pre, dll_suf, exe_suf, st_pre, st_suf, split, only_cdylib): (&str, &str, &str, &str, &str, &[&str], bool) = match triple {
        "aarch64-apple-darwin" | "aarch64-apple-ios" => ("lib", ".dylib", "", "lib", ".a", &["off", "packed", "unpacked"], false),
        "x86_64-unknown-linux-gnu" | "aarch64-linux-android" => ("lib", ".so", "", "lib", ".a", &["off", "packed", "unpacked"], false),
        "x86_64-pc-windows-gnu" => ("", ".dll", ".exe", "lib", ".a", &["off"], false),
        "x86_64-pc-windows-msvc" => ("", ".dll", ".exe", "", ".lib", &["packed"], false),
        "wasm32-unknown-unknown" | "wasm64-unknown-unknown" => ("", ".wasm", ".wasm", "lib", ".a", &["off"], true),
        t => return Err(format!("no target model for {t}")),
    };
    let mut out = String::new();
    for p in &prints {
        match p.as_str() {
            "cfg" => {
                let mut v: Vec<String> = cs.set.iter().chain(cfgs.iter()).filter(|e| !e.starts_with("feature=")).map(|e| match e.split_once('=') {
                    Some((k, val)) => format!("{k}=\"{}\"", val.trim_matches('"')),
                    None => e.clone(),
                }).collect();
                v.sort();
                v.dedup();
                for c in v {
                    out.push_str(&c);
                    out.push('\n');
                }
            }
            "file-names" => {
                for t in &crate_types {
                    let f = match t.as_str() {
                        "rlib" | "lib" => format!("lib{name}.rlib"),
                        "dylib" | "proc-macro" if only_cdylib => {
                            eprintln!("warning: dropping unsupported crate type `{t}` for target `{triple}`");
                            continue;
                        }
                        "dylib" | "cdylib" | "proc-macro" => format!("{dll_pre}{name}{dll_suf}"),
                        "staticlib" => format!("{st_pre}{name}{st_suf}"),
                        "bin" => format!("{name}{exe_suf}"),
                        other => return Err(format!("unknown crate type: `{other}`")),
                    };
                    out.push_str(&f);
                    out.push('\n');
                }
            }
            "crate-name" => {
                out.push_str(&name);
                out.push('\n');
            }
            "sysroot" => {
                out.push_str(&std_dir());
                out.push('\n');
            }
            "split-debuginfo" => {
                for k in split {
                    out.push_str(k);
                    out.push('\n');
                }
            }
            "host-tuple" => {
                out.push_str(crate::cfg::CfgSet::machine(sess, &[]).triple());
                out.push('\n');
            }
            other => return Err(format!("`--print {other}`")),
        }
    }
    Ok(out)
}

/// rustup's homes named in this process's environment, as rustup's cargo names them for the
/// programs it runs (rustup Toolchain::set_env: CARGO_HOME and RUSTUP_HOME): a program that runs a
/// child with another HOME (a test starting its CARGO_BIN_EXE_* binary in a scratch home) has that
/// child's Relax find the same toolchain and registry, as the binary cargo built needs neither
/// (relax issue 129: the child's cargo said rustup could not choose a version). Only where rustup
/// is in use (RUSTUP_HOME set, or ~/.rustup there); a variable already set keeps its folder, made
/// absolute as rustup makes it (the child may start in another folder).
fn keep_toolchain_homes() {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    let home = set(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(std::path::PathBuf::from);
    let Some(rustup) = set("RUSTUP_HOME").map(std::path::PathBuf::from).or_else(|| home.as_ref().map(|h| h.join(".rustup")).filter(|d| d.is_dir())) else {
        return;
    };
    let absolute = |p: std::path::PathBuf| std::path::absolute(&p).unwrap_or(p);
    std::env::set_var("RUSTUP_HOME", absolute(rustup));
    if let Some(cargo) = set("CARGO_HOME").map(std::path::PathBuf::from).or_else(|| home.map(|h| h.join(".cargo"))) {
        std::env::set_var("CARGO_HOME", absolute(cargo));
    }
}

/// A `makepad run` host's start (Policy::Sandboxed): the grants come from its command line alone
/// (options.rs GRANTS), so their environment names leave this process before its options are read,
/// each one that was set said in one line; its children never inherit them. Whatever set them (the
/// person's shell, a launcher, a build environment a parent handed: progenv `init_handed`, which
/// ran before) grants nothing. So does an ambient self-exec line (RELAX_SELF_EXEC, words std's
/// spawn of this program runs), which this run states again when it makes its own executable.
fn drop_ambient_grants() {
    for (word, name) in crate::options::GRANTS {
        if std::env::var_os(name).is_some() {
            std::env::remove_var(name);
            let word = if word.ends_with('=') { format!("{word}<n>") } else { word.to_string() };
            eprintln!("{}: {name} in the environment is ignored; pass {word}", crate::tool_name());
        }
    }
    std::env::remove_var("RELAX_SELF_EXEC");
}

/// The session a build script's RUSTC questions are answered with (rustc_answer): this process's
/// own options as its environment gives them, none of a command line's. Made once: at the process
/// start (session_from_env), or at the first question of a loader started as RUSTC. An answer on
/// a run thread (tool.rs, while the script's and the JIT's threads run) then reads and writes
/// nothing of the process environment; it made a whole session there, whose start sets
/// RUSTUP_HOME and CARGO_HOME (keep_toolchain_homes), a race with every thread that reads it.
fn answer_session() -> Result<&'static std::sync::Arc<crate::Session>, String> {
    static ANSWER: std::sync::OnceLock<Result<std::sync::Arc<crate::Session>, String>> = std::sync::OnceLock::new();
    ANSWER.get_or_init(|| {
        let options = crate::options::Options::try_from_env()?;
        Ok(std::sync::Arc::new(session_of(options, crate::options::RuntimeOptions::from_env())))
    }).as_ref().map_err(Clone::clone)
}

/// A session of these options: the machine's CPU, the target.
fn session_of(options: crate::options::Options, runtime: crate::options::RuntimeOptions) -> crate::Session {
    let mut session = crate::Session { options, runtime };
    #[cfg(not(target_arch = "aarch64"))]
    {
        session.options.cpu = relax_backend::x64::detect_cpu(&session.options);
    }
    session.options.target = session.options.check_target.triple().to_string();
    session
}

/// Construct the invocation inputs before parsing; CLI overrides replace environment values.
/// rustc: compiler/rustc_session/src/config.rs:2428, session.rs:90-93.
pub fn session_from_env(args: &[String]) -> Result<std::sync::Arc<crate::Session>, String> {
    crate::pool::thread_start(crate::jit::ensure_altstack);
    keep_toolchain_homes();
    crate::harness::take_test_package();
    if crate::sandbox::policy() == crate::sandbox::Policy::Sandboxed {
        drop_ambient_grants();
    }
    let mut options = crate::options::Options::try_from_env()?;
    if let Some(width) = options.check_target.web().filter(|_| !crate::web::RUNTIME) {
        let triple = crate::options::CheckTarget::web_triple(width);
        let arch = triple.split('-').next().unwrap_or(triple);
        return Err(format!("{arch} checks need the web runtime, which runs on macOS and Linux only (RELAX_CHECK_TARGET={triple})"));
    }
    let mut runtime = crate::options::RuntimeOptions::from_env();
    // `--no-asm` and the grants (`--allow-*`) anywhere before `--`, for every command (run, test,
    // check, the relax runner); cli_main drops them from the arguments. `--no-asm` reaches the
    // processes this one starts through the environment; a grant never does: a child that is this
    // run again has it on its command line, which its parent Relax writes (options.rs GRANTS)
    for a in args.iter().take_while(|a| a.as_str() != "--") {
        if a == "--no-asm" {
            options.no_asm = true;
            std::env::set_var("RELAX_NO_ASM", "1");
        } else {
            crate::options::apply_grant(a, &mut options, &mut runtime)?;
        }
    }
    // the RUSTC questions' session: the options a question read before, `--no-asm` included (it
    // reaches them through the environment; the grants never do)
    let _ = answer_session();
    options.live |= args.get(1).map(String::as_str) == Some("live");
    if args.get(1).map(String::as_str) == Some("fix") {
        options.relaxed = Some("all".to_string());
    }
    options.spec_hot = Some(options.spec_hot.unwrap_or_else(crate::jit::on_battery));
    Ok(std::sync::Arc::new(session_of(options, runtime)))
}

#[cfg(test)]
#[test]
fn session_from_env_and_rustc_answer_refuse_unknown_check_target() {
    isolated_test!(session_from_env_and_rustc_answer_refuse_unknown_check_target);
    let unknown = "aarch64-unknown-linux-musl";
    std::env::set_var("RELAX_CHECK_TARGET", unknown);
    let error = session_from_env(&["makepad".into(), "check".into(), "p".into()]).err().expect("unknown target accepted");
    assert!(error.contains(&format!("unknown RELAX_CHECK_TARGET `{unknown}`")), "{error}");
    for triple in crate::options::CheckTarget::supported_triples() {
        assert!(error.contains(triple), "missing {triple} in {error}");
    }
    let (code, out, err) = rustc_answer(&["--print".into(), "cfg".into()], &[]);
    assert_eq!(code, 2);
    assert!(out.is_empty(), "rustc printed cfg for an unknown target");
    assert_eq!(String::from_utf8(err).unwrap(), format!("{}: {error}\n", crate::tool_name()));

    std::env::set_var("RELAX_CHECK_TARGET", "wasm32-unknown-unknown");
    let error = session_from_env(&["makepad".into(), "check".into(), "p".into()]).err();
    let refusal = "wasm32 checks need the web runtime, which runs on macOS and Linux only";
    if crate::web::RUNTIME {
        if let Some(error) = error {
            assert!(!error.contains(refusal), "{error}");
            eprintln!("{error}");
        }
    } else {
        let error = error.expect("wasm32 check accepted without the web runtime");
        assert!(error.contains(refusal), "{error}");
    }
}

/// A `makepad run` host (Sandboxed) takes the grants from its words before `--` alone: their
/// environment names, and an ambient self-exec line, leave the process before its options are
/// read. Bare relax (Open) reads the names as well.
#[cfg(test)]
#[test]
fn a_sandboxed_host_takes_its_grants_from_its_words_and_bare_relax_from_its_environment_too() {
    isolated_test!(a_sandboxed_host_takes_its_grants_from_its_words_and_bare_relax_from_its_environment_too);
    use relax_base::compile_time::{replace_policy_in_test, Policy};
    let named = [("RELAX_ALLOW_C", "1"), ("RELAX_MODULES_TRUSTED", "1"), ("RELAX_SANDBOX_NOCHECK", "1"), ("RELAX_SANDBOX_FUEL", "0"), ("RELAX_MODULE_FUEL", "7")];
    for (name, value) in named {
        std::env::set_var(name, value);
    }
    let words = |args: &[&str]| {
        let s = session_from_env(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>()).unwrap();
        crate::options::grant_words(&s.options, &s.runtime)
    };
    // (this test plays both entry points)
    unsafe { replace_policy_in_test(Policy::Open) };
    let all = ["--allow-c", "--allow-host-modules", "--allow-unchecked-modules", "--allow-unmetered-modules", "--allow-module-fuel=7"];
    assert_eq!(words(&["relax", "run"]), all, "bare relax reads the grants' names");
    std::env::set_var("RELAX_SELF_EXEC", "/forged\u{1f}run\u{1f}--allow-host-modules\u{1f}--");
    unsafe { replace_policy_in_test(Policy::Sandboxed) };
    assert_eq!(words(&["makepad", "run", "--allow-c", "--allow-module-fuel=5", "p", "--", "--allow-host-modules"]), ["--allow-c", "--allow-module-fuel=5"], "a Sandboxed host's grants are its words before `--`");
    for name in named.map(|(n, _)| n).into_iter().chain(["RELAX_SELF_EXEC"]) {
        assert_eq!(std::env::var_os(name), None, "a Sandboxed host drops {name} from its environment");
    }
}

/// Asks the OS for the program's thread-local key before a window brings frameworks that ask for
/// theirs. Where the OS numbers keys as they are made and compiled code has the number in it, a
/// precompile's slabs then fit the run that opens a window.
pub fn claim_tls_key() {
    #[cfg(target_vendor = "apple")]
    jit::tls_key();
}

pub fn cli_main(sess: &std::sync::Arc<crate::Session>) {
    registry_net::install();
    if std::env::var_os("RELAX_CODE_SIG").is_some() {
        relax_backend::regalloc::SIG_ON.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // a program's own arguments after `--` may be any bytes (`makepad run p -- $'\xff'`): Relax
    // reads its own options lossily, the program gets the bytes (run.rs)
    let mut args: Vec<String> = os::proc::args_bytes().iter().map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    // the gates were read into the session (session_from_env)
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut k = 0;
    args.retain(|a| {
        k += 1;
        !(k <= end && (a == "--no-asm" || crate::options::is_grant_word(a)))
    });
    if args.get(1).map(String::as_str) == Some("--version") {
        println!("Relax {}", PROVENANCE);
        std::process::exit(0);
    }
    if args.len() < 3 && !matches!(args.get(1).map(String::as_str), Some("serve" | "clean")) {
        eprintln!("relax: {} needs an argument; run `{tool} help {}`", args.get(1).map_or("this command", String::as_str), args.get(1).map_or("", String::as_str), tool = crate::tool_name());
        std::process::exit(2);
    }
    match args[1].as_str() {
        "parse" => {
            let threads = if args.len() > 3 { args[3].parse::<usize>().unwrap_or(16) } else { 16 };
            cmd_parse(sess, &args[2], threads);
        }
        "live" => {
            let code = live::cmd_live(sess, &args[2..]);
            os::proc::exit(code);
        }
        "resolve" => {
            cmd_resolve(sess, &args[2]);
        }
        "run" => {
            let code = run::cmd_run(sess, &args[2..]);
            os::proc::exit(code);
        }
        "precompile" => os::proc::exit(run::cmd_precompile(sess, &args[2..])),
        // `makepad check [--json] [--units u.json] <package> [target flags]`: type/borrow check and
        // compile, run nothing; the target flags are cargo check's (`--lib`, `--bins`, `--bin <name>`,
        // `--tests`, `--test <name>`: resolve.rs parse_check_flags); `--watch`: the warm session
        // (type/borrow check only unless --deep), re-checking what each edit invalidates
        "check" => {
            // rustc_interface util.rs `init_stack_size`: a batch compiler rejects a RUST_MIN_STACK that
            // is set (not blank) but no number of bytes, before it reads any input
            if let Some(v) = std::env::var_os("RUST_MIN_STACK") {
                let v = v.to_string_lossy();
                let s = v.trim();
                if !s.is_empty() && s.parse::<usize>().is_err() {
                    eprintln!("error: `RUST_MIN_STACK` should be a number of bytes, but was \"{s}\"");
                    eprintln!("  = note: you can also unset `RUST_MIN_STACK` to use the default stack size");
                    os::proc::exit(1);
                }
            }
            os::proc::exit(serve_rpc::check(sess, &args[2..]));
        }
        // `makepad selftest [--root-only] <package>`: a test of Relax itself -- every fn of the
        // package's crates through the whole pipeline to machine code, every failure listed
        // (check.rs); never through the check server
        "selftest" => {
            let mut a = vec!["--check".to_string(), "--selftest".to_string()];
            a.extend(args[2..].iter().filter(|x| !matches!(x.as_str(), "--serve" | "--no-serve")).cloned());
            os::proc::exit(run::cmd_run(sess, &a));
        }
        "serve" => os::proc::exit(serve_rpc::cmd_serve(sess, &args[2..])),
        // `makepad clean [-p <package> | --shared-code]`: remove the workspace's <target>/relax, or
        // the shared code stores (clean.rs)
        "clean" => std::process::exit(clean::cmd_clean(&args[2..])),
        "schema" | "hover" | "definition" => os::proc::exit(serve_rpc::query(sess, &args[1], &args[2..])),
        // `makepad fix --to-strict [--units u.json] <package>`: check in relaxed mode (all features
        // unless --relaxed=<list> follows) and write every accepted relaxation's rustc form back
        // into the sources (relaxed.rs)
        "fix" if args.get(2).map(String::as_str) == Some("--to-strict") => {
            relaxed::FIX.store(true, std::sync::atomic::Ordering::Relaxed);

            let mut a = vec!["--check".to_string()];
            a.extend_from_slice(&args[3..]);
            let code = run::cmd_run(sess, &a);
            os::proc::exit(code);
        }
        // `makepad test <file.rs>`: one file's tests; `makepad test <package>`: the package's
        // lib and integration tests, each a harness program (run.rs `--harness`)
        "test" if args[2..].iter().take_while(|a| a.as_str() != "--").any(|a| matches!(a.as_str(), "--live" | "--affected" | "--changed"))
            || !args[2..].iter().any(|a| a.ends_with(".rs")) => {
            let code = test_pkg::cmd_test_package_with_session(sess, &args[2..], &crate::options::grant_words(&sess.options, &sess.runtime));
            os::proc::exit(code);
        }
        "test" => {
            let code = cmd_test(sess, &args[2..]);
            os::proc::exit(code);
        }
        "std-surface" => {
            let code = surface::cmd_std_surface(sess, &args[2..]);
            std::process::exit(code);
        }
        "lex" => {
            let mut a = args[2..].to_vec();
            a[0] = workspace_file_path(&a[0]);
            let code = source_context::cmd_lex(&a);
            std::process::exit(code);
        }
        "file" => {
            let ed = if args.len() > 3 { args[3].parse::<u16>().unwrap_or(2021) } else { 2021 };
            let src = crate::vfs::read(workspace_file_path(&args[2])).expect("read");
            match parser::parse_source(sess, &src, ed) {
                Ok(p) => println!("ok: {} items, {} exprs", p.ast.items.len(), p.ast.exprs.len()),
                Err((pos, msg)) => {
                    let (l, c) = lexer::line_col(&src, pos);
                    println!("{}:{}:{}: {}", args[2], l, c, msg);
                    std::process::exit(1);
                }
            }
        }
        _ => {
            eprintln!("unknown command");
            std::process::exit(2);
        }
    }
}

fn count_lines(s: &[u8]) -> usize {
    let mut n = 0;
    for &c in s {
        if c == b'\n' {
            n += 1;
        }
    }
    n
}

/// Parses all files on `threads` threads; returns (seconds, errors).
fn parse_all(sess: &std::sync::Arc<crate::Session>, files: &[crates::SrcFile], threads: usize) -> (f64, usize) {
    parse_all_mode(sess, files, threads, false)
}

fn parse_all_mode(sess: &std::sync::Arc<crate::Session>, files: &[crates::SrcFile], threads: usize, lazy: bool) -> (f64, usize) {
    let next = AtomicUsize::new(0);
    let errors = AtomicUsize::new(0);
    let t0 = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| { let _z = crate::zone_alloc::compiler_thread(); loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= files.len() {
                    break;
                }
                let f = &files[i];
                if parser::parse_source_mode(sess, &f.src, f.edition, lazy).is_err() {
                    errors.fetch_add(1, Ordering::Relaxed);
                }
            } });
        }
    });
    (t0.elapsed().as_secs_f64(), errors.load(Ordering::Relaxed))
}

fn lex_all(files: &[crates::SrcFile]) -> (f64, usize) {
    let t0 = Instant::now();
    let mut ntok = 0;
    let mut toks = Vec::new();
    for f in files {
        toks.clear();
        let _ = lexer::lex(&f.src, f.edition, &mut toks);
        ntok += toks.len();
    }
    (t0.elapsed().as_secs_f64(), ntok)
}

fn cmd_parse(sess: &std::sync::Arc<crate::Session>, units_path: &str, threads: usize) {
    let crates = match crates::load_units(units_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}", e);
            std::process::exit(1);
        }
    };
    let t0 = Instant::now();
    let mut cfgs = Vec::new();
    for c in &crates {
        let mut cs = cfg::CfgSet::host(sess, &c.features);
        if c.harness { cs.set.push("test".into()); }
        cfgs.push(cs);
    }
    let (files, missing, errors) = crates::discover(sess, &crates, &cfgs, threads);
    let discover_s = t0.elapsed().as_secs_f64();
    let mut lines = 0usize;
    let mut bytes = 0usize;
    let mut act_files = 0usize;
    let mut act_lines = 0usize;
    for f in &files {
        let n = count_lines(&f.src);
        lines += n;
        bytes += f.src.len();
        if f.active {
            act_files += 1;
            act_lines += n;
        }
    }
    println!("crates: {}  files: {}  lines: {}  bytes: {}", crates.len(), files.len(), lines, bytes);
    println!("active on x86_64 linux (cfg): files: {}  lines: {}", act_files, act_lines);
    println!("discover (read + parse + follow mods, {} threads): {:.3} s", threads, discover_s);
    println!("parse errors: {}", errors.len());
    for e in &errors {
        println!("  ERROR {}", e);
    }
    println!("declared mod files not found: {}", missing.len());
    for m in &missing {
        println!("  missing {}", m);
    }

    // timings (sources in memory)
    let mut best_lex = f64::MAX;
    let mut ntok = 0;
    for _ in 0..3 {
        let (t, n) = lex_all(&files);
        if t < best_lex {
            best_lex = t;
        }
        ntok = n;
    }
    let mut best1 = f64::MAX;
    for _ in 0..3 {
        let (t, _) = parse_all(sess, &files, 1);
        if t < best1 {
            best1 = t;
        }
    }
    let mut bestn = f64::MAX;
    for _ in 0..5 {
        let (t, _) = parse_all(sess, &files, threads);
        if t < bestn {
            bestn = t;
        }
    }
    let mut best1l = f64::MAX;
    for _ in 0..3 {
        let (t, _) = parse_all_mode(sess, &files, 1, true);
        if t < best1l {
            best1l = t;
        }
    }
    let mut bestnl = f64::MAX;
    for _ in 0..5 {
        let (t, _) = parse_all_mode(sess, &files, threads, true);
        if t < bestnl {
            bestnl = t;
        }
    }
    // raw macro bodies (registered raw-body macros, never tokenised as Rust)
    let mut raw_bytes = 0usize;
    let mut raw_blocks = 0usize;
    let mut toks = Vec::new();
    for f in &files {
        toks.clear();
        let _ = lexer::lex(&f.src, f.edition, &mut toks);
        for t in &toks {
            if t.kind == lexer::T::RawBody {
                raw_bytes += (t.hi - t.lo) as usize;
                raw_blocks += 1;
            }
        }
    }
    let l = lines as f64;
    let mb = bytes as f64 / 1e6;
    println!("raw macro bodies: {}, {} bytes ({:.1}% of source)", raw_blocks, raw_bytes, raw_bytes as f64 * 100.0 / bytes as f64);
    println!("lazy bodies, 1 thread:   {:.3} s  {:.2} M lines/s  {:.0} MB/s", best1l, l / best1l / 1e6, mb / best1l);
    println!("lazy bodies, {} threads: {:.3} s  {:.2} M lines/s  {:.0} MB/s", threads, bestnl, l / bestnl / 1e6, mb / bestnl);
    println!("tokens: {}", ntok);
    println!("lex only, 1 thread:    {:.3} s  {:.2} M lines/s  {:.0} MB/s", best_lex, l / best_lex / 1e6, bytes as f64 / best_lex / 1e6);
    println!("full parse, 1 thread:    {:.3} s  {:.2} M lines/s  {:.0} MB/s", best1, l / best1 / 1e6, mb / best1);
    println!("full parse, {} threads:  {:.3} s  {:.2} M lines/s  {:.0} MB/s", threads, bestn, l / bestn / 1e6, mb / bestn);

    // census per crate
    let mut per: Vec<census::Census> = Vec::new();
    for _ in 0..crates.len() {
        per.push(census::Census::new());
    }
    for f in &files {
        if !f.active {
            continue;
        }
        if let Ok(p) = parser::parse_source(sess, &f.src, f.edition) {
            let mut w = census::Walker::new(&p, &cfgs[f.crate_idx as usize]);
            w.file();
            per[f.crate_idx as usize].merge(&w.cen);
        }
    }
    let mut total = census::Census::new();
    for c in &per {
        total.merge(c);
    }
    let out = census_report(&crates, &per, &total);
    let path = "census.md";
    std::fs::write(path, out).expect("write census");
    println!("census written to {}", path);
}

fn census_report(crates: &[crates::CrateUnit], per: &[census::Census], total: &census::Census) -> String {
    let mut s = String::new();
    s.push_str("# Relax subset census (base stack)\n\n");
    s.push_str("| crate | ");
    for n in census::NAMES {
        s.push_str(n);
        s.push_str(" | ");
    }
    s.push_str("build.rs |\n|---|");
    for _ in 0..census::N + 1 {
        s.push_str("---|");
    }
    s.push('\n');
    let mut order: Vec<usize> = Vec::new();
    for i in 0..crates.len() {
        order.push(i);
    }
    order.sort_by(|a, b| per[*b].c[census::C_LINES].cmp(&per[*a].c[census::C_LINES]));
    for &i in &order {
        s.push_str(&format!("| {} | ", crates[i].name));
        for k in 0..census::N {
            s.push_str(&format!("{} | ", per[i].c[k]));
        }
        s.push_str(if crates[i].build_script { "yes |\n" } else { "|\n" });
    }
    s.push_str("| **total** | ");
    for k in 0..census::N {
        s.push_str(&format!("{} | ", total.c[k]));
    }
    s.push_str("|\n\n");
    let kinds: [(u8, &str); 5] = [
        (b'm', "user macro calls (R1/R2)"),
        (b'd', "third-party derives (R3)"),
        (b'o', "our derives"),
        (b'a', "unknown item attributes (attribute macros or derive helpers)"),
        (b'p', "iterator adapters (R5)"),
    ];
    for (k, title) in kinds {
        let mut v: Vec<(String, u64)> = Vec::new();
        for e in &total.names {
            if e.0 == k {
                v.push((e.1.clone(), e.2));
            }
        }
        v.sort_by(|a, b| b.1.cmp(&a.1));
        s.push_str(&format!("## {}\n\n", title));
        let mut n = 0;
        for (name, c) in &v {
            s.push_str(&format!("{} {}, ", name, c));
            n += 1;
            if n >= 80 {
                break;
            }
        }
        s.push_str("\n\n");
    }
    s
}

pub mod std_source;

/// std sources: $RELAX_STD, else <repo>/libs/relax/compiler/std next to the binary's
/// target dir (<worktree>/<target>/release/makepad; a pool node's layout keeps the sources under
/// <dir>/src), else the source tree this binary was built from (a CARGO_TARGET_DIR outside the
/// checkout). None found: the build tree's path, and a hint to set RELAX_STD, said once.
pub fn std_dir() -> String {
    if let Ok(d) = std::env::var("RELAX_STD") {
        return d;
    }
    let candidates = std_candidates(None);
    if let Some(c) = candidates.iter().find(|c| std::path::Path::new(c).join("core/lib.rs").exists()) {
        return c.clone();
    }
    static HINT: std::sync::Once = std::sync::Once::new();
    HINT.call_once(|| eprintln!("relax: no std sources found (looked in {}): set RELAX_STD=<checkout>/libs/relax/compiler/std", candidates.join(", ")));
    concat!(env!("CARGO_MANIFEST_DIR"), "/std").to_string()
}

/// Where std's sources may be, in order: the workspace's own or that of the makepad checkout it
/// lies in (apps/commercial builds against the tree around it), the source tree named by the
/// target dir, beside that dir, under <dir>/src, and the tree the binary was built from. The
/// workspace's tree comes first: a lease's binary matches the lease's tree, and the tree beside
/// it may have moved on since.
pub fn std_candidates(workspace: Option<&str>) -> Vec<String> {
    // the loader's own path, not a run's link of it (selfexe.rs)
    std_candidates_for_exe(workspace, &crate::dirs::loader_exe().unwrap_or_default())
}

fn std_candidates_for_exe(workspace: Option<&str>, exe: &std::path::Path) -> Vec<String> {
    use std::path::{Component, Path};
    let mut v: Vec<String> = Vec::new();
    if let Some(w) = workspace {
        for dir in Path::new(w).ancestors() {
            v.push(format!("{}/libs/relax/compiler/std", dir.display()));
        }
    }
    // A target dir may name its source tree with a relative path on one line.
    if let Some(target) = exe.parent().and_then(Path::parent) {
        let source = std::fs::read_to_string(target.join("source")).unwrap_or_default();
        let mut lines = source.lines();
        let path = Path::new(lines.next().unwrap_or_default());
        let relative = matches!(path.components().next(), Some(Component::Normal(_) | Component::CurDir | Component::ParentDir));
        if relative && lines.next().is_none() {
            v.push(target.join(path).join("libs/relax/compiler/std").display().to_string());
        }
    }
    let mut d = exe.to_path_buf();
    for _ in 0..3 {
        d.pop();
    }
    v.push(format!("{}/libs/relax/compiler/std", d.display()));
    v.push(format!("{}/src/libs/relax/compiler/std", d.display()));
    v.push(concat!(env!("CARGO_MANIFEST_DIR"), "/std").to_string());
    v
}

#[cfg(test)]
#[test]
fn a_workspace_inside_a_checkout_takes_that_checkouts_std_before_the_one_beside_the_binary() {
    let beside = std::env::temp_dir().join(format!("relax-std-candidates-{}", std::process::id()));
    let target = beside.join("build");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("source"), "../checkout\r\n").unwrap();
    let v = std_candidates_for_exe(Some("/t/lane/apps/commercial"), &target.join("host/makepad"));
    std::fs::remove_dir_all(&beside).unwrap();
    let at = |c: &str| v.iter().position(|x| x == c);
    let named = target.join("../checkout").join("libs/relax/compiler/std");
    let named_at = at(&named.display().to_string()).unwrap();
    assert_eq!(at("/t/lane/apps/commercial/libs/relax/compiler/std"), Some(0));
    assert!(at("/t/lane/libs/relax/compiler/std").unwrap() < named_at, "{v:?}");
    assert_eq!(at(&format!("{}/libs/relax/compiler/std", beside.display())), Some(named_at + 1));
}

/// Loads core, alloc (when present) and std; returns core and the dependency list user crates
/// get ([core, alloc, std]).
/// core, alloc (when the std has it) and std, as load_std_crates loads them (for a preload).
/// `simd`: with core::simd / std::simd (see `std_simd_wanted`); `overflow_checks`: the program's
/// profile has overflow checks (`std_cfg`).
pub fn std_pre_crates(sess: &std::sync::Arc<crate::Session>, simd: bool, overflow_checks: bool) -> Vec<preload::PreCrate> {
    let dir = std_dir();
    let mut v = vec![preload::PreCrate {
        is_bin: false, harness: false,
        
        name: "core".to_string(),
        root: format!("{}/core/lib.rs", dir),
        edition: 2021,
        cfg: std_cfg(sess, simd, overflow_checks),
        deps: Vec::new(),
        proc_macro: false,
        image_deps: Vec::new(),
        image_dep_names: Vec::new(),
    }];
    let alloc_root = format!("{}/alloc/lib.rs", dir);
    if crate::vfs::exists(&alloc_root) {
        v.push(preload::PreCrate {
            is_bin: false, harness: false,
            
            name: "alloc".to_string(),
            root: alloc_root,
            edition: 2021,
            cfg: std_cfg(sess, simd, overflow_checks),
            deps: Vec::new(),
            proc_macro: false,
            image_deps: Vec::new(),
            image_dep_names: Vec::new(),
        });
    }
    v.push(preload::PreCrate {
        is_bin: false, harness: false,
        
        name: "std".to_string(),
        root: format!("{}/std/lib.rs", dir),
        edition: 2021,
        cfg: std_cfg(sess, simd, overflow_checks),
        deps: Vec::new(),
        proc_macro: false,
        image_deps: Vec::new(),
        image_dep_names: Vec::new(),
    });
    for i in 0..v.len() {
        v[i].image_dep_names = (0..i).map(|d| (v[d].name.clone(), v[d].name.clone())).collect();
        v[i].image_deps = (0..i).collect();
    }
    v
}

/// Program crates use the target's cfgs. `relax` says a Relax runtime runs the program: a
/// browser has none, nor does a standalone image (`relax_standalone`), which takes the paths
/// of an ordinary build.
pub(crate) fn program_cfg(sess: &std::sync::Arc<crate::Session>, features: &[String]) -> cfg::CfgSet {
    let mut cfg = cfg::CfgSet::host(sess, features);
    if sess.options.check_target.web().is_none() && !cfg.holds("relax_standalone") {
        cfg.set.push("relax".to_string());
    }
    cfg
}

/// The cfg set of the std crates: the host's, plus relax_portable_simd when the program uses
/// core::simd, and relax_overflow_checks when the program's profile has overflow checks: std's
/// code that inherits them (`#[rustc_inherit_overflow_checks]`, `intrinsics::overflow_checks`)
/// is compiled for the program's setting, and the cfg keeps the two compilations apart in every
/// cache, side by side.
pub fn std_cfg(sess: &std::sync::Arc<crate::Session>, simd: bool, overflow_checks: bool) -> cfg::CfgSet {
    // a web target's std is read as rustc's std for the triple (cfg.rs `web`), with Relax std's
    // web layer (`relax_web`: core::arch::wasm32, std/sys/web.rs)
    let mut c = match sess.options.check_target {
        crate::options::CheckTarget::Web(w) => {
            let mut c = cfg::CfgSet::web(sess, w, &[]);
            c.set.push("relax_web".to_string());
            c
        }
        _ => cfg::CfgSet::host(sess, &[]),
    };
    if simd {
        c.set.push("relax_portable_simd".to_string());
    }
    if overflow_checks {
        c.set.push("relax_overflow_checks".to_string());
    }
    c
}

/// Whether a program with these crate roots can use core::simd / std::simd: only a crate whose
/// root enables `#![feature(portable_simd)]` can name them (rustc: E0658 otherwise), so std
/// leaves portable-simd out of every other program. A root that cannot be read counts as
/// wanting it.
pub fn std_simd_wanted<'a>(roots: impl IntoIterator<Item = &'a str>) -> bool {
    roots.into_iter().any(|r| match crate::vfs::read_shared(r) {
        Ok(src) => src.windows(13).any(|w| w == b"portable_simd"),
        Err(_) => true,
    })
}

pub fn load_std_crates(sess: &std::sync::Arc<crate::Session>, prog: &mut program::Program) -> Result<(u32, Vec<(program::Sym, u32)>), String> {
    load_std_crates_with(sess, prog, |_, _| {})
}

/// The boot driver can retire each std crate before loading the next one.
pub(crate) fn load_std_crates_with(sess: &std::sync::Arc<crate::Session>, prog: &mut program::Program, loaded: impl FnMut(&mut program::Program, u32)) -> Result<(u32, Vec<(program::Sym, u32)>), String> {
    let pre = std_pre_crates(sess, prog.std_simd, prog.std_overflow_checks);
    load_std_crates_inner(prog, pre, loaded)
}

fn load_std_crates_inner(prog: &mut program::Program, pre: Vec<preload::PreCrate>, mut loaded: impl FnMut(&mut program::Program, u32)) -> Result<(u32, Vec<(program::Sym, u32)>), String> {
    // The recipe starts with core. Each subsequent crate sees exactly the preceding ones.
    let mut deps = Vec::with_capacity(pre.len());
    let r = pre.into_iter().try_for_each(|c| {
        let id = prog.load_crate_deferred(&c.name, &c.root, c.edition, c.cfg, deps.clone())?;
        loaded(prog, id);
        deps.push((prog.syms.intern(&c.name), id));
        Ok(())
    });
    // a proc-macro world waiting for a std file this load did not make parses it itself
    if !prog.std_from_shared {
        program::share_std_end();
    }
    r.map(|()| (deps[0].1, deps))
}

/// One file's crate with Relax's std; `test`: built `--test`. Its cfg is a release build's, as
/// `makepad test <file.rs>` builds it (`rustc -O --test`).
pub fn load_with_std(sess: &std::sync::Arc<crate::Session>, root: &str, name: &str, test: bool) -> Result<(program::Program, u32, u32), Vec<String>> {
    load_with_std_checks(sess, root, name, test, crate::resolve::ProfileChecks { debug_assertions: false, overflow_checks: false })
}

/// `load_with_std` with the file's crate under a cargo profile's checks: its cfg has them, as
/// run.rs gives a test's crates the profile's (`makepad test <package>`); Relax's std keeps its own.
pub fn load_with_std_checks(sess: &std::sync::Arc<crate::Session>, root: &str, name: &str, test: bool, checks: crate::resolve::ProfileChecks) -> Result<(program::Program, u32, u32), Vec<String>> {
    let loaded = load_resolved(sess, root, name, test, checks)?;
    if !loaded.0.errors.is_empty() {
        return Err(loaded.0.errors.clone());
    }
    Ok(loaded)
}

/// `load_with_std_checks` that keeps a program whose names did not all resolve: its resolution errors
/// stay in `prog.errors` (the file form of `makepad test` reports them with the item checks after
/// them, as rustc carries on from resolution to the analysis). Err: the file or std did not load.
fn load_resolved(sess: &std::sync::Arc<crate::Session>, root: &str, name: &str, test: bool, checks: crate::resolve::ProfileChecks) -> Result<(program::Program, u32, u32), Vec<String>> {
    let start = Instant::now();
    pmhost::install();
    let mut prog = program::Program::new(sess);
    prog.std_simd = std_simd_wanted([root]);
    prog.std_overflow_checks = checks.overflow_checks;
    let mut cfgset = program_cfg(sess, &[]);
    if test {
        cfgset.set.push("test".to_string());
    }
    cfgset.set.extend(checks.cfgs().map(str::to_string));
    // a single file is edition 2021 unless its header says otherwise (`//@ edition: 2024`,
    // the compiletest directive; rustc takes it as --edition)
    let edition = crate::vfs::read_to_string(root).ok().and_then(|src| {
        src.lines().take_while(|l| l.starts_with("//")).find_map(|l| l.strip_prefix("//@ edition:").and_then(|e| e.trim().parse::<u16>().ok()))
    }).unwrap_or(2021);
    let pre = std_pre_crates(sess, prog.std_simd, prog.std_overflow_checks);
    if !relax_backend::stats::opt_off(&sess.options, "-frontpreload") {
        // Scan the whole graph together. The dependency indices keep macro publication
        // in load order, and eager mode retains every possible single-file entry point.
        let file = preload::PreCrate {
            name: name.to_string(), root: root.to_string(), edition, cfg: cfgset.clone(),
            is_bin: false, harness: false, proc_macro: false, deps: Vec::new(),
            image_deps: (0..pre.len()).collect(),
            image_dep_names: pre.iter().map(|c| (c.name.clone(), c.name.clone())).collect(),
        };
        // A caller loading a std source as itself needs two separate preload slots.
        let key = file.key();
        if !pre.iter().any(|c| c.key() == key) {
            let mut graph = pre.clone();
            graph.push(file);
            prog.preload_images_eager(graph, None);
        }
    }
    let (core, deps) = load_std_crates_inner(&mut prog, pre, |_, _| {}).map_err(|e| vec![e])?;
    let krate = match prog.load_crate_deferred(name, root, edition, cfgset, deps) {
        Ok(c) => c,
        Err(e) => return Err(vec![e]),
    };
    prog.prelude_crate = Some(core);
    let resolve = Instant::now();
    prog.resolve_imports();
    if std::env::var("BASELINE_FRONT_TRACE").as_deref() == Ok("1") {
        eprintln!("baseline front preload={:?} resolve={:?}", resolve - start, resolve.elapsed());
    }
    Ok((prog, core, krate))
}

#[cfg(test)]
#[test]
fn single_file_preload_keeps_edition_checks_and_std_dependencies() {
    isolated_test!(single_file_preload_keeps_edition_checks_and_std_dependencies);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/let_chain_drops.rs");
    let checks = crate::resolve::ProfileChecks { debug_assertions: true, overflow_checks: true };
    let (prog, core, krate) = load_with_std_checks(&std::sync::Arc::new(Session::default()), path, "test_crate", true, checks).unwrap();
    let file = &prog.load_recipe[krate as usize];
    assert_eq!(file.edition, 2024);
    assert!(file.cfg.holds("test") && checks.cfgs().all(|c| file.cfg.holds(c)));
    assert!(prog.load_recipe[core as usize].cfg.holds("relax_overflow_checks"));
    let deps: Vec<_> = prog.crates[krate as usize].deps.iter().map(|&(_, id)| id as usize).collect();
    assert_eq!(file.image_deps, deps);
    for (i, c) in prog.crates.iter().enumerate() {
        let recipe = &prog.load_recipe[i];
        assert_eq!(recipe.root, c.root_path());
        assert_eq!(recipe.cfg.set, c.cfg.set);
        assert_eq!(recipe.image_deps, (0..i).collect::<Vec<_>>());
    }

    let mut serial = Session::default();
    serial.options.opt.push("-frontpreload".to_string());
    let (other, other_core, other_krate) = load_with_std_checks(&std::sync::Arc::new(serial), path, "test_crate", true, checks).unwrap();
    assert_eq!((core, krate, prog.defs.len()), (other_core, other_krate, other.defs.len()));
    for i in 0..prog.defs.len() as u32 {
        let d = program::DefId(i);
        assert_eq!(prog.def_path(d), other.def_path(d), "definition {i}");
    }
}

#[cfg(test)]
#[test]
fn single_file_preload_preserves_resolution_errors_without_alloc() {
    isolated_test!(single_file_preload_preserves_resolution_errors_without_alloc);
    std::env::set_var("RELAX_STD", "preload");
    let path = "preload/root.rs";
    crate::vfs::hold_read("preload/core/lib.rs", Some(b"".as_slice().into()));
    crate::vfs::hold_read("preload/std/lib.rs", Some(b"".as_slice().into()));
    crate::vfs::hold_read(path, Some(b"use std::missing;".as_slice().into()));
    let errors = |sess| load_with_std(&std::sync::Arc::new(sess), path, "root", false).err().unwrap();
    let eager = errors(Session::default());
    let mut serial = Session::default();
    serial.options.opt.push("-frontpreload".to_string());
    assert_eq!(eager, errors(serial));
    assert!(eager.iter().any(|e| e.contains("unresolved import") && e.contains("missing")), "{eager:?}");
}

/// Resolve file arguments against the program's workspace, including virtual workspaces.
fn workspace_file_path(path: &str) -> String {
    if std::path::Path::new(path).is_absolute() {
        path.to_string()
    } else {
        std::path::Path::new(&crate::run::workspace_dir()).join(path).to_string_lossy().into_owned()
    }
}

fn cmd_test(sess: &std::sync::Arc<crate::Session>, args: &[String]) -> i32 {
    let runtime = &sess.runtime;
    let options = &sess.options;
    let root = &args[0];
    // libtest's argv after the file: `--` and flags (`--nocapture`, `--test-threads N`, `--exact`)
    // are not filters; the first other word is (libtest's `cargo test -- --nocapture` shape)
    let mut filter = String::new();
    let mut exact = false;
    let mut rest = args[1..].iter();
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--" => {}
            "--exact" => exact = true,
            "--test-threads" | "--skip" | "--format" | "--color" | "-Z" | "--logfile" => { rest.next(); }
            f if f.starts_with('-') => {}
            f if filter.is_empty() => filter = f.to_string(),
            _ => {}
        }
    }
    // the test program's argv is its own (the harness binary and its arguments), not Relax's
    let mut pa = vec![root.clone().into_bytes()];
    pa.extend(args[1..].iter().filter(|a| a.as_str() != "--").map(|a| a.clone().into_bytes()));
    jit::set_program_args(pa);
    let t0 = Instant::now();
    let path = workspace_file_path(root);
    // the `unused_imports` / `unused_macros` lints of the check below need the load's import and
    // macro uses, as the package form records them (run.rs test_lints): without them every
    // import of the file was reported unused
    relax_types::macros::uses::record(true);
    relax_front::program::set_record_import_uses(true);
    // (a resolution error does not end it here: the up-front check below reports it with the item
    // checks rustc runs after resolution, E0046 for an impl item of the wrong kind)
    let (mut prog, core, krate) = match load_resolved(sess, &path, "test_crate", true, crate::resolve::ProfileChecks { debug_assertions: false, overflow_checks: false }) {
        Ok(x) => x,
        Err(e) => {
            for m in e {
                eprintln!("error: {}", m);
            }
            return 1;
        }
    };
    // the crate under test is the program's own crate (run.rs): its #![recursion_limit] and
    // #![type_length_limit] govern monomorphization (TypingEnv::fully_monomorphized)
    crate::layout::set_root_crate(krate);
    // the file is checked whole before any test runs, as `rustc --test` compiles it first (the
    // package form's up-front check, run.rs test_subjects); marked before collection
    crate::borrowck::event::set_check_scope();
    let mut own = vec![false; prog.crates.len()];
    own[krate as usize] = true;
    prog.crates[krate as usize].validate = true;
    prog.own_crates = own.clone();
    relax_types::lint::enable();
    prog.run_import_sim(&own);
    let t1 = Instant::now();
    let mut tcx = tcx::Tcx::new();
    // (coherence evaluates the constants of impl headers, which needs the unit's evaluator: it runs
    // in the up-front check below, as in the package form)
    tcx.collect_declarations(&prog);
    if !tcx.errors.is_empty() {
        for m in prog.errors.iter().chain(&tcx.errors) {
            eprintln!("error: {}", m);
        }
        return 1;
    }
    let t2 = Instant::now();
    let tests = jit::find_tests(&prog, krate);
    let mut u = jit::Unit::new(prog, tcx, core);
    // (a failed enum discriminant does not end it before the check: the check's item checks report
    // it beside the rest, as rustc's analysis carries on past it, tcx.rs check_def_signature)
    let check_errors = run::check_test_subjects(&mut u, krate, &[krate], true, false).len();
    // (what the tests' own code resolves and expands from now on is no lint's input)
    relax_types::macros::uses::record(false);
    relax_front::program::set_record_import_uses(false);
    if check_errors > 0 {
        eprintln!("error: could not compile `{root}` (test) due to {check_errors} previous error{}: no test ran", if check_errors == 1 { "" } else { "s" });
        return 101;
    }
    // (the check reported a failed discriminant with its item checks; a check it replayed from a stored
    // clean verdict had none, and the tests need the values: a failure here still stops them)
    let enum_errors = u.tcx.check_enum_discriminants(&u.prog, krate);
    if !enum_errors.is_empty() {
        for error in enum_errors { eprintln!("error: {}", error); }
        return 1;
    }
    jit::enable_pipelining(options);
    println!(
        "boot: load+parse+resolve {:.2} ms, signatures/layouts {:.2} ms; {} tests",
        (t1 - t0).as_secs_f64() * 1e3,
        (t2 - t1).as_secs_f64() * 1e3,
        tests.len()
    );
    let repeat: usize = runtime.repeat;
    let mut passed = 0;
    let mut failed = 0;
    let mut runs = Vec::new();
    for _ in 0..repeat {
        for d in &tests {
            runs.push(*d);
        }
    }
    let total_runs = runs.len();
    // the platform's start code runs the program's constructors before the harness (sections.rs)
    if let Err(e) = unsafe { crate::sections::run_constructors(&mut *u, krate, None) } {
        eprintln!("error: {e}");
        return 101;
    }
    for (ri, d) in runs.into_iter().enumerate() {
        let last_round = ri + tests.len() >= total_runs;
        let name = u.prog.def_path(d);
        if !filter.is_empty() && !(if exact { name == filter || name.strip_prefix("test_crate::") == Some(filter.as_str()) } else { name.contains(&filter) }) {
            continue;
        }
        // speculative workers compile concurrently: unit access under the lock
        let entry = crate::owner::call(crate::owner::Class::Program, || {
            let id = u.fn_id(jit::FnKey::Inst(d, Vec::new()));
            crate::wasm_export::root(id, &name);
            u.entry(id)
        });
        let ts = Instant::now();
        // the test runs as long as it makes progress (jit.rs Stall), never against a wall clock
        jit::watchdog_stall(runtime.watchdog_ms);
        let up: *mut jit::Unit = &mut *u;
        let r = if runtime.test_domains <= 1 {
            // the program's main on a program stack (large, lazily committed, guarded)
            let mut r = None;
            crate::stack::on_program_stack(jit::program_stack_changed, || {
                let _program = crate::os::program_thread();
                r = Some(unsafe { jit::call_jit(up, entry, 0) })
            });
            r.expect("program main returned")
        } else {
            // the same test at the same time in N domains of this unit (domain 0 + N-1 new
            // blocks), each on its own thread: a static shared between them fails its asserts
            let bases: Vec<u64> = std::iter::once(u.syms.dom0()).chain((1..runtime.test_domains).map(|_| crate::owner::call(crate::owner::Class::Program, || crate::domain::create(&u)))).collect();
            // a new domain's statics are their initial images: its constructors run in it too
            for &b in &bases[1..] {
                if let Err(e) = unsafe { crate::sections::run_constructors(up, krate, Some(b)) } {
                    eprintln!("error: {e}");
                    return 101;
                }
            }
            let upa = up as usize;
            let rs: Vec<_> = std::thread::scope(|sc| {
                let hs: Vec<_> = bases.iter().map(|&b| sc.spawn(move || {
                    let _program = crate::os::program_thread();
                    unsafe { jit::call_jit_in(upa as *mut jit::Unit, b, entry, 0) }
                })).collect();
                hs.into_iter().map(|h| h.join().expect("domain test thread")).collect()
            });
            for &b in &bases[1..] {
                crate::domain::destroy(b);
            }
            rs.into_iter().find(|r| r.is_err()).unwrap_or(Ok(0))
        };
        jit::watchdog_done();
        let dt = ts.elapsed().as_secs_f64() * 1e3;
        if !last_round {
            continue;
        }
        crate::owner::call(crate::owner::Class::Program, || {
            // libtest calc_result: a `#[should_panic]` test passes by panicking (a program panic,
            // with the expected text when it names one); a fault or hang fails it
            let (should_panic, expected) = crate::harness::should_panic_of(&u.prog, d);
            let failure = match (&r, should_panic) {
                (Ok(_), 0) => None,
                (Ok(_), _) => Some("test did not panic as expected".to_string()),
                (Err(p), 1 | 2) if p.kind == "panic" && (should_panic == 1 || p.message.contains(expected.as_str())) => None,
                (Err(p), 2) if p.kind == "panic" => Some(format!(
                    "panic did not contain expected string\n      panic message: {:?}\n expected substring: {:?}",
                    p.message, expected
                )),
                (Err(p), _) => Some(format!("report: {}", u.report(p))),
            };
            match failure {
                None => {
                    println!("test {} ... ok ({:.2} ms)", name, dt);
                    passed += 1;
                }
                Some(why) => {
                    println!("test {} ... FAILED ({:.2} ms)", name, dt);
                    println!("  {}", why);
                    failed += 1;
                }
            }
            for e in std::mem::take(&mut u.errors) {
                println!("  {}", e);
            }
        });
    }
    let code = crate::owner::call(crate::owner::Class::Program, || {
        println!(
            "test result: {} passed; {} failed. compiled {} fns ({} bytes, {} RIR insts): typeck {:.2} ms, lower {:.2} ms, opt {:.2} ms, codegen {:.2} ms",
            passed,
            failed,
            u.stats.compiled,
            u.stats.code_bytes,
            u.stats.rir_insts,
            u.stats.typeck_ns as f64 / 1e6,
            u.stats.lower_ns as f64 / 1e6,
            u.stats.opt_ns as f64 / 1e6,
            u.stats.codegen_ns as f64 / 1e6
        );
        let mut rules = String::new();
        for (i, n) in relax_codegen::opt::RULE_NAMES.iter().enumerate() {
            rules.push_str(&format!("{} {}  ", n, u.stats.inline_rules[i]));
        }
        println!("inlined call sites by rule: {}", rules);
        if std::env::var("RELAX_PASS_TIMES").is_ok() {
            let mut passes = String::new();
            for i in 0..relax_backend::stats::PASS_NAMES.len() {
                passes.push_str(&format!("{} {:.2}  ", relax_backend::stats::PASS_NAMES[i], relax_backend::stats::PASS_NS[i].load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e6));
            }
            println!("opt passes (ms): {}", passes);
        }
        u.flush_query_errors(true);
        if !u.errors.is_empty() {
            for error in &u.errors { eprintln!("error: {error}"); }
            return 1;
        }
        if failed > 0 {
            1
        } else {
            0
        }
    });
    // the caller ends the process: tearing the unit down would wait on state a contained fault
    // (a stack overflow in the compiler) left locked
    std::mem::forget(u);
    code
}

/// M2: loads every crate of the unit graph with Relax's core/std and resolves all imports.
fn cmd_resolve(sess: &std::sync::Arc<crate::Session>, units_path: &str) {
    let crates = match crates::load_units(units_path).and_then(|mut c| {
        crates::apply_substitutes(sess, &mut c, &std_dir(), false)?;
        Ok(c)
    }) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}", e);
            return;
        }
    };
    let t0 = Instant::now();
    let mut prog = program::Program::new(sess);
    prog.std_simd = std_simd_wanted(crates.iter().map(|c| c.src_path.as_str()));
    let (core, std_deps) = load_std_crates(sess, &mut prog).unwrap();
    let mut load_errors = 0;
    // dependencies first: a crate's `macro_rules!` must be known when its users parse
    let order = crates::topo_order(&crates);
    let mut crate_of = vec![u32::MAX; crates.len()];
    for &ci in &order {
        let c = &crates[ci];
        let mut deps = std_deps.clone();
        for (i, n) in &c.deps {
            let s = prog.syms.intern(n);
            deps.push((s, crate_of[*i]));
        }
        let mut cs = program_cfg(sess, &c.features);
        if c.harness { cs.set.push("test".into()); }
        match prog.load_crate_deferred(&c.name, &c.src_path, c.edition, cs, deps) {
            Ok(k) => {
                prog.crates[k as usize].proc_macro = c.proc_macro;
                prog.crates[k as usize].is_bin = c.bin;
                prog.crates[k as usize].harness = c.harness;
                crate_of[ci] = k;
            }
            Err(e) => {
                println!("load error {}: {}", c.name, e);
                load_errors += 1;
            }
        }
    }
    prog.prelude_crate = Some(core);
    let t1 = Instant::now();
    prog.resolve_imports();
    let t2 = Instant::now();
    let mut lines = 0;
    for f in &prog.files {
        lines += count_lines(&f.src);
    }
    let mut std_rooted = 0;
    let mut other = 0;
    let mut std_paths: Vec<(String, u32)> = Vec::new();
    let mut other_samples = Vec::new();
    for e in &prog.errors {
        let path = match e.find('`') {
            Some(a) => {
                let rest = &e[a + 1..];
                match rest.find('`') {
                    Some(b) => rest[..b].to_string(),
                    None => rest.to_string(),
                }
            }
            None => e.clone(),
        };
        if path.starts_with("std::") || path.starts_with("core::") || path.starts_with("alloc::") {
            std_rooted += 1;
            let mut found = false;
            for x in std_paths.iter_mut() {
                if x.0 == path {
                    x.1 += 1;
                    found = true;
                }
            }
            if !found {
                std_paths.push((path, 1));
            }
        } else {
            other += 1;
            if other_samples.len() < 60 {
                other_samples.push(e.clone());
            }
        }
    }
    let mut n_imports = 0;
    for _ in &prog.imports {
        n_imports += 1;
    }
    println!("crates loaded: {} ({} load errors), files {}, lines {}, defs {}, modules {}", crates.len(), load_errors, prog.files.len(), lines, prog.defs.len(), prog.mods.len());
    println!("load (read+parse+collect, 1 thread) {:.1} ms, import resolution {:.1} ms", (t1 - t0).as_secs_f64() * 1e3, (t2 - t1).as_secs_f64() * 1e3);
    let hs = macro_reg::stats();
    println!("derive sites expanded ahead in parallel {} (wall {:.1} ms), on the spot {}; parse of the expansions {:.1} ms",
        hs.pre_hits, hs.pre_wall_ns as f64 / 1e6, hs.pre_misses, hs.parse_ns as f64 / 1e6);
    println!("proc-macro host (in load): macro world {:.1} ms, {} expansions {:.1} ms (JIT compile {} fns {:.1} ms CPU, encode {:.1} ms, decode {:.1} ms, {} output bytes), failed {}; render {:.1} ms, parse {:.1} ms of {} bytes of expanded text",
        hs.world_ns as f64 / 1e6, hs.calls, hs.call_ns as f64 / 1e6, hs.compiled, hs.compile_ns as f64 / 1e6, hs.encode_ns as f64 / 1e6, hs.decode_ns as f64 / 1e6, hs.out_bytes, hs.failed, hs.render_ns as f64 / 1e6, hs.parse_ns as f64 / 1e6, hs.text_bytes);
    println!("imports: {} total, unresolved {} (std/core/alloc-rooted {}, other {})", n_imports, prog.errors.len(), std_rooted, other);
    std_paths.sort_by(|a, b| b.1.cmp(&a.1));
    println!("distinct std paths needed: {}", std_paths.len());
    let mut out = String::new();
    for (p, n) in &std_paths {
        out.push_str(&format!("{} {}\n", n, p));
    }
    let _ = std::fs::write("std_surface.txt", out);
    println!("(std surface written to std_surface.txt)");
    for e in other_samples {
        println!("  {}", e);
    }
}

#[cfg(test)]
mod lazy_reload_tests;

#[cfg(test)]
mod calls_tests;

#[cfg(test)]
mod reload_async_tests;
#[cfg(test)]
mod reload_items_tests;

#[cfg(test)]
mod value_tests;

#[cfg(all(test, any(target_os = "linux", target_vendor = "apple")))]
mod progsig_tests;
#[cfg(all(test, windows))]
mod progexc_tests;

#[cfg(test)]
mod check_lint_tests;

#[cfg(test)]
mod check_reuse_tests;

#[cfg(test)]
#[test]
fn round18_rpit_diagnostic() {
    // `makepad test` is process-global (it installs the runtime and exits): run it in a child of
    // this test binary, as lazy_reload_tests does, instead of naming a built makepad binary.
    const CHILD: &str = "RELAX_ROUND18_RPIT_CHILD";
    let dir = env!("CARGO_MANIFEST_DIR");
    if std::env::var_os(CHILD).is_some() {
        let sess = session_from_env(&[]).unwrap();
        os::proc::exit(cmd_test(&sess, &[format!("{dir}/tests/rpit.rs")]));
    }
    let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "round18_rpit_diagnostic", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1").env("RELAX_STD", format!("{dir}/std")).env("RELAX_CACHE", "off")
        .env("MAKEPAD_HIDE_WINDOWS", "1").env("MAKEPAD_MUTE", "1"));
    let all = format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    eprintln!("{all}");
    assert!(output.status.success());
    assert!(all.contains("test result: 10 passed; 0 failed"), "{all}");
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub unsafe fn reset_statics() {
    cache::reset_statics();
    check::reset_statics();
    coverage::reset_statics();
    ctfe_twin::reset_statics();
    domain::reset_statics();
    domain_res::reset_statics();
    first_frame::reset_statics();
    front::reset_statics();
    harness::reset_statics();
    hot_failure::reset_statics();
    inspect::reset_statics();
    invalid::reset_statics();
    jit::reset_statics();
    mainprof::reset_statics();
    modules::reset_statics();
    native_macros::reset_statics();
    os::reset_statics();
    owner::reset_statics();
    pmhost::reset_statics();
    postframe::reset_statics();
    provided::reset_statics();
    reload::reset_statics();
    run::reset_statics();
    sandbox::reset_statics();
    selfexe::reset_statics();
    stale::reset_statics();
    store::reset_statics();
    syms::reset_statics();
    test_serve::reset_statics();
    tui::reset_statics();
    typeck_bg::reset_statics();
    wasm_export::reset_statics();
    web::reset_statics();
    web32::reset_statics();
}
