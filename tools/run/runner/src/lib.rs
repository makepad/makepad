//! The runner (the `makepad` binary, tools/run, is this plus its [`Host`]; the `relax` binary,
//! bin/relax.rs, is this with none; the Android host library, tools/run/android_host, is the
//! `makepad` one as a shared object): Relax (the JIT for Rust code; makepad's proc macros JIT-compiled by
//! its host, macros.rs sets the lexer's `script_mod!` extension). Same commands and flags as `makepad` (`run <package> [cargo flags]
//! [-- args]` in a workspace), plus `run <git url>[#ref] [--mount <dir>=<git url>[#ref]]...
//! [--cached] <package> ...` and `fetch <spec>` (generic git fetching, fetch.rs). Which
//! repositories to run is always given on the command line; the makepad entry scripts name the
//! runner's (tools/run/entry/).

// macros.rs names Relax's lexer by this path
// Diagnostics never panic: std's print macros panic when a write fails (ENOSPC on the session
// log in a full tmpfs /tmp aborted a fleet run inside a lazy compile, 2026-10-23), so in this
// crate every print is a write whose error is dropped. Test builds keep std's captured macros.
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! eprintln {
    () => {{ use ::std::io::Write as _; let _ = ::std::io::stderr().write_all(b"\n"); }};
    ($($t:tt)+) => {{ use ::std::io::Write as _; let _ = ::std::io::stderr().write_fmt(format_args!("{}\n", format_args!($($t)+))); }};
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! eprint {
    ($($t:tt)+) => {{ use ::std::io::Write as _; let _ = ::std::io::stderr().write_fmt(format_args!($($t)+)); }};
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! println {
    () => {{ use ::std::io::Write as _; let _ = ::std::io::stdout().write_all(b"\n"); }};
    ($($t:tt)+) => {{ use ::std::io::Write as _; let _ = ::std::io::stdout().write_fmt(format_args!("{}\n", format_args!($($t)+))); }};
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! print {
    ($($t:tt)+) => {{ use ::std::io::Write as _; let _ = ::std::io::stdout().write_fmt(format_args!($($t)+)); }};
}

use makepad_filesystem_watcher::{FileSystemEventKind, FileSystemWatcher, WatchRoot};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

mod lexer {
    pub use relax_compiler::lexer::*;
}
mod cargo;
pub mod fetch;
mod help;
pub mod launch;
mod package_flag;
mod macros;
pub mod remote;

/// What a runner binary adds to the bare runner. The `makepad` binary (tools/run) provides crates
/// built into it and hosts HAL programs on the main thread; the `relax` binary links the bare
/// host, so every crate of a program, the HAL and Splash included, is JIT-compiled from source.
pub struct Host {
    /// what the `makepad` loader was built from (tools/run/build.rs), for its `--version`; None:
    /// the bare runner, whose `--version` names its binary by the linker's id (binary_id)
    pub provenance: Option<&'static str>,
    /// once, before anything else (the compute crate's kernel store)
    pub init: fn(),
    /// registers the provided crates, including for a headless compiler session
    pub provide: fn(),
    /// the HAL's host and the main-thread run host (the window, the run's end) without the
    /// provided crates, before the program's source is had: an app's start opens its window
    /// first
    pub run_host: fn(),
    /// how much the JIT compiles ahead of the program's calls when RELAX_AHEAD does not say
    /// (jit::AheadPolicy): the entry point's default
    pub ahead: relax_compiler::options::AheadLevel,
    /// what third-party packages' compile-time code may do (sandbox::Policy): `relax` runs a
    /// registry or git package's proc macros and build scripts with the person's rights, as cargo
    /// does; `makepad` confines them (proc macros today: pmhost.rs's module doc). Run-time code is
    /// not covered: the program runs with the person's rights under either.
    pub compile_time_code: relax_compiler::sandbox::Policy,
    /// what `makepad` with no arguments runs when no launch record says (launch.rs): None prints
    /// the usage
    pub default_launch: Option<fn() -> Option<launch::Launch>>,
    /// the cargo package of this binary and its manifest: a change the running process cannot
    /// take (provided crates, std, the binary's own sources) rebuilds it with cargo and restarts
    /// into it (reload::host)
    pub package: &'static str,
    pub manifest: &'static str,
    /// the commands this binary adds to the runner's: listed in its help, run before anything of
    /// the runner's own
    pub commands: &'static [HostCommand],
    /// the native proc-macro sets this binary links (relax_native_macros::Set), registered before
    /// the compiler reads them; a macro of no set is JIT-compiled and hosted (pmhost.rs)
    pub native_sets: &'static [&'static relax_native_macros::Set],
    /// fn-like macros whose bodies are another language: the lexer keeps each body as one token
    /// (relax-lex lexer.rs register_raw_body)
    pub raw_body_macros: &'static [&'static str],
    /// the build scripts this binary answers natively (relax-front unitgraph.rs ScriptAnswer):
    /// none of them starts a process; the bare runner runs every kept script
    pub script_answers: &'static [&'static relax_compiler::unitgraph::ScriptAnswer],
    /// proc-macro crates this binary vouches for as pure token transforms (macro_reg.rs
    /// set_pure_crates): their hosted expansions are reused across edits; the bare runner
    /// vouches for none
    pub pure_macro_crates: &'static [&'static str],
    /// the program's own variables relax sets for an unseen or offline child, or drops from a
    /// detached one (relax-base progenv.rs HostEnv); the bare runner names none
    pub env: relax_compiler::progenv::HostEnv,
    /// the command this binary is run as, for titles, usage lines and the hints that say what
    /// to type next (relax-base set_tool_name)
    pub tool: &'static str,
}

/// A command a host adds to its binary: its word, its row on the main help page, its own help
/// page and its entry (the arguments after the word; the exit code).
pub struct HostCommand {
    pub name: &'static str,
    /// the main page's row: the usage and the line beside it
    pub row: (&'static str, &'static str),
    /// `help <name>`: what the page's title says the command does, then its lines
    pub title: &'static str,
    pub page: &'static [HelpLine],
    pub main: fn(&[String]) -> i32,
}

/// A line of a host command's help page, styled as the runner's own pages are.
pub enum HelpLine {
    Blank,
    Usage(&'static str),
    Text(&'static str),
    Section(&'static str),
    /// a name and its description (`\n` continues the description on the next line)
    Row(&'static str, &'static str),
}

/// The bare runner (bin `relax`): provides nothing; tests, checks and agents' boots compile only
/// what runs.
pub static BARE: Host = Host { provenance: None, init: || {}, provide: || {}, run_host: || {}, ahead: relax_compiler::options::AheadLevel::Minimal, compile_time_code: relax_compiler::sandbox::Policy::Open, default_launch: None, package: env!("CARGO_PKG_NAME"), manifest: concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"), commands: &[], native_sets: &[], raw_body_macros: &[], script_answers: &[], pure_macro_crates: &[], env: relax_compiler::progenv::HostEnv { unseen: &[], offline: &[], detached_remove: &[], recorded: &[] }, tool: "relax" };

#[doc(hidden)]
pub use relax_base as __relax_base;
#[doc(hidden)]
pub use relax_native_macros;

/// Declare the host whose facts the first reader in this binary will apply.
#[macro_export]
macro_rules! linked_host {
    ($host:path) => {
        #[cfg(not(target_arch = "wasm32"))]
        const _: () = {
            fn apply() { $crate::apply_host(&$host); }

            #[used]
            #[cfg_attr(target_vendor = "apple", link_section = "__DATA,__relax_host")]
            #[cfg_attr(all(not(target_vendor = "apple"), not(windows)), link_section = "relax_host")]
            #[cfg_attr(windows, link_section = ".relaxhost$m")]
            static ENTRY: $crate::__relax_base::host::Entry = $crate::__relax_base::host::Entry {
                name: $host.tool,
                apply: Some(apply),
            };
        };
    };
}

static HOST: std::sync::OnceLock<&'static Host> = std::sync::OnceLock::new();

fn host() -> &'static Host {
    relax_base::host::init();
    HOST.get().copied().unwrap_or(&BARE)
}

/// Register the linked host's compile-time facts on their first read.
#[doc(hidden)]
pub fn apply_host(host: &'static Host) {
    assert!(HOST.set(host).is_ok(), "the runner's host was already registered");
    for &set in host.native_sets {
        relax_native_macros::register(set);
    }
    for &a in host.script_answers {
        relax_compiler::unitgraph::register_script_answer(a);
    }
    relax_compiler::sandbox::set_policy(host.compile_time_code);
    relax_compiler::macro_reg::set_pure_crates(host.pure_macro_crates);
    relax_compiler::progenv::set_host_env(host.env);
    relax_compiler::set_tool_name(host.tool);
    relax_compiler::reload::set_loader_package(host.package, host.manifest);
    relax_compiler::reload::host::set_save_wait(wait_for_save);
}

/// Whether a source file under `roots` (`.rs` or `.toml`, the watcher's own filter; no `target` or
/// hidden folder) was modified after `since`: a save the watcher that starts now would not tell.
pub fn changed_since(roots: &[WatchRoot], since: SystemTime) -> bool {
    fn walk(dir: &Path, since: SystemTime) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else { return false };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            if kind.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name == "target" || name.starts_with('.') {
                    continue;
                }
                if walk(&path, since) {
                    return true;
                }
            } else if kind.is_file()
                && matches!(path.extension().and_then(|e| e.to_str()), Some("rs" | "toml"))
                && entry.metadata().and_then(|m| m.modified()).is_ok_and(|m| m > since)
            {
                return true;
            }
        }
        false
    }
    roots.iter().any(|root| walk(&root.path, since))
}

/// Arm the recursive watcher before looking for a save made during the failed boot.
fn wait_for_save(mut dirs: Vec<PathBuf>, since: SystemTime) -> Result<(), String> {
    dirs.sort();
    let mut roots = Vec::<WatchRoot>::new();
    for dir in dirs {
        if !roots.iter().any(|r| dir.starts_with(&r.path)) {
            roots.push(WatchRoot { mount: roots.len().to_string(), path: dir });
        }
    }
    let source = |p: &Path| matches!(p.extension().and_then(|e| e.to_str()), Some("rs" | "toml"));
    // One notification suffices even if a save produces several events.
    let (saved, rx) = std::sync::mpsc::sync_channel(1);
    let watched = roots.clone();
    let _watcher = FileSystemWatcher::start(roots.clone(), move |event| {
        let changed = match event.kind {
            // lost events: re-inventory the roots, as the watcher asks (no save, no restart)
            FileSystemEventKind::RescanRequired { .. } => changed_since(&watched, since),
            FileSystemEventKind::Renamed { from } => source(&from) || source(&event.path),
            // The macOS fallback reports changes at the root, including periodic hints.
            FileSystemEventKind::Changed if watched.iter().any(|r| r.path == event.path) => changed_since(&watched, since),
            _ => source(&event.path),
        };
        if changed { let _ = saved.try_send(()); }
    })?;
    if !changed_since(&roots, since) {
        rx.recv().map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod save_tests {
    use super::{changed_since, WatchRoot};

    /// A save made after a failed build began, before the watcher that covers its folder was up,
    /// is found by one walk of the roots: a source file after `since`, in no `target` or hidden
    /// folder. A file before it, or a file that is no source, is not.
    #[test]
    fn a_save_since_the_build_began_is_found_in_the_roots() {
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("relax-changed-since-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("dep");
        for sub in ["src", "target/debug", ".git"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        // since is the file system's own clock: the marker's mtime; every file's time is set from it
        let marker = dir.join("marker");
        std::fs::write(&marker, "").unwrap();
        let since = std::fs::metadata(&marker).unwrap().modified().unwrap();
        let write = |rel: &str, after: bool| {
            let path = root.join(rel);
            std::fs::write(&path, "x").unwrap();
            let time = if after { since + Duration::from_secs(60) } else { since - Duration::from_secs(60) };
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(time).unwrap();
        };
        let roots = [WatchRoot { mount: "app-0".into(), path: root.clone() }];
        write("src/lib.rs", false);
        assert!(!changed_since(&roots, since), "a source file written before the build began is not a save");
        write("README.md", true);
        write("target/debug/build.rs", true);
        write(".git/config.toml", true);
        assert!(!changed_since(&roots, since), "a file that is no source, or lies under target or a hidden folder, is not a save");
        write("src/lib.rs", true);
        assert!(changed_since(&roots, since), "a source file written after the build began is a save");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Start the linked host once the entry point has prepared its environment.
pub fn start_host(host: &'static Host) {
    relax_base::host::init();
    let linked = HOST.get().copied().expect("no host is linked into this binary (relax_runner::linked_host!)");
    assert!(std::ptr::eq(linked, host), "this binary links host `{}`; it was started as `{}`", linked.tool, host.tool);
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        // before any run starts its endpoint
        relax_inspect::install();
        relax_compiler::reload::snapshot_loader();
        // the entry point's ahead level, unless the environment names one; RELAX_AHEAD
        // carries it to the session (options.rs) and to every process this one starts
        if std::env::var_os("RELAX_AHEAD").is_none() {
            std::env::set_var("RELAX_AHEAD", host.ahead.name());
        }
        (host.init)();
    });
}

fn provided() {
    (host().provide)()
}

/// The loader binary: current_exe is canonicalised so a macOS bundle's in-bundle symlink
/// resolves to the real loader. Everything found beside the loader (the runner's checkout,
/// std and makepad-launcher) is therefore found beside that shared binary.
pub(crate) fn loader_exe() -> Option<std::path::PathBuf> {
    static EXE: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    EXE.get_or_init(|| {
        let _kept = relax_compiler::zone_alloc::kept();
        let exe = plain(std::env::current_exe().and_then(|e| e.canonicalize()).ok()?);
        // a run's own executable (a test's run of itself, a shell's launch of it): a spawn of it
        // runs that run's program; a link its starter named after the program it runs (a launch
        // link, an app bundle's executable): nothing of the loader is beside it. This loader goes
        // by the one its starter named, else (a program that relaunched itself with a cleared
        // environment) by the one recorded beside the link; never by a run's link: every spawn of
        // "the loader" would run that program again (without end, or waiting for a build script's
        // claim its parent holds)
        let link = relax_compiler::selfexe::is_link(&exe);
        if let Some(l) = std::env::var_os("RELAX_LOADER").map(std::path::PathBuf::from).filter(|l| l.is_file() && !relax_compiler::selfexe::is_link(l)) {
            if link || same_file(&exe, &l) {
                return Some(l);
            }
        }
        if link {
            return relax_compiler::dirs::recorded_loader(&exe);
        }
        Some(exe)
    })
    .clone()
}

/// Whether `a` and `b` are one file (a hard link of it). Never on Windows.
fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return a.dev() == b.dev() && a.ino() == b.ino();
        }
    }
    let _ = (a, b);
    false
}

/// Windows: canonicalize answers a verbatim path (`\\?\C:\...`), in which `/` is no separator, so
/// everything joined to it later (`libs/relax/compiler/std`, `/core/lib.rs`) would not
/// open; a plain drive path is the same file (as the dunce crate does). Elsewhere unchanged.
fn plain(p: std::path::PathBuf) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            let b = rest.as_bytes();
            if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
                return std::path::PathBuf::from(rest.to_string());
            }
        }
    }
    p
}

/// The runner on this process's command line, with `host` added.
pub fn main(host: &'static Host) {
    raise_open_file_limit();
    // a package binary above a test's deps/ (Windows): its run, with the environment its .cmd
    // would give it, before anything reads the environment
    let bin = relax_compiler::selfexe::bin_start(&relax_compiler::os::proc::args_bytes());
    // a run's own executable launched by a shell or a C library: that run's program again, built
    // with the build environment that run handed a launch of its link (selfexe.rs)
    let relaunch = if bin.is_none() { relax_compiler::selfexe::relaunched(&relax_compiler::os::proc::args_bytes()) } else { None };
    // a self-exec child: the program values its parent passed, before anything reads the
    // environment (relax-base progenv.rs); a provided crate's read of the program's environment
    // (relax-api env) answers with them. A test's package binary that a launcher clearing the
    // environment started builds with its test's run's build environment (selfexe.rs prepared_build).
    // A run Relax std's spawn started takes its parent's by the descriptor it names (spawned_build).
    // Some child starts carry the build in the environment (including Windows); a prepared
    // package wrapper sets ARG0 even if its build descriptor did not reach the child.
    let installation_start = host.tool == "makepad" && bin.is_none() && relaunch.is_none()
        && ["RELAX_BUILD_ENV", "RELAX_BUILD_FD", "RELAX_ARG0", "RELAX_AS_RUSTC", "RELAX_RESTART_PARENT"]
            .iter().all(|key| std::env::var_os(key).is_none());
    let handed = match &relaunch {
        Some(_) => relax_compiler::selfexe::relaunch_build(),
        None if bin.is_none() => relax_compiler::selfexe::spawned_build().or_else(|| relax_compiler::selfexe::prepared_build(&relax_compiler::os::proc::args_bytes())),
        None => None,
    };
    let installation_start = installation_start && handed.is_none();
    relax_compiler::progenv::init_handed(handed);
    relax_api::env::set_program_read(relax_compiler::progenv::program_var_os);
    if let Some(args) = bin.or(relaunch) {
        relax_compiler::os::proc::set_args(args);
    }
    start_host(host);
    warn_legacy_env();
    relax_compiler::wasm_export::startup();
    run(relax_compiler::os::proc::args_bytes(), installation_start)
}

/// Warn about legacy environment names still carried in people's notes.
fn warn_legacy_env() {
    const OLD_PREFIX: &str = concat!("MAKEPAD_", "RUN_");
    if std::env::var_os("RELAX_SELF_EXEC").is_some() {
        return;
    }
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy();
        if let Some(rest) = name.strip_prefix(OLD_PREFIX) {
            eprintln!("relax: {name} is ignored; it is now RELAX_{rest}");
        }
    }
}

/// What the loader sets up before it runs a package, for an embedder whose process is not the
/// loader's executable (the Android host library in an Activity's process): `exe` is Relax's own
/// executable, which build scripts and `RELAX_LOADER` programs run as.
pub fn init_embedded(exe: &std::path::Path, host: &'static Host) {
    start_host(host);
    relax_compiler::unitgraph::set_self_exe(exe.to_path_buf());
    // the program's argv[0] / current_exe: the embedder has no command line of its own
    relax_compiler::os::proc::set_args(vec![exe.as_os_str().as_encoded_bytes().to_vec()]);
    std::env::set_var("RELAX_LOADER", exe);
    macros::register(host.raw_body_macros);
}

/// The loader's command line as an embedder gives it. A host library loaded into another process
/// (the Android APK's executable dlopens it for build scripts) has no process arguments of its
/// own; this names them for everything that reads them (relax_compiler::os::proc::args_bytes).
pub fn run_with_args(args: Vec<Vec<u8>>) {
    relax_compiler::progenv::init();
    relax_api::env::set_program_read(relax_compiler::progenv::program_var_os);
    relax_compiler::os::proc::set_args(args.clone());
    run(args, false)
}

/// Settle before launch::resolve reads a Runner record. Windows shortcuts name their home
/// on the app command line; all other starts use the usual loader home.
fn settle_installation(words: &[String], exe: Option<&std::path::Path>) -> launch::RunnerStart {
    let home = match words {
        [app, flag, dir, _, ..] if app == "app" && flag == "--home" && !dir.is_empty() => PathBuf::from(dir),
        _ => fetch::home(),
    };
    let root = home.join("cache/loader");
    if words.first().is_some_and(|cmd| cmd == "recover") {
        std::process::exit(makepad_loader_switch::recover_command(&root, &words[1..]));
    }
    let start = launch::RunnerStart::for_loader(&home, exe);
    if !start.trial {
        if let Err(e) = makepad_loader_switch::settle(&root) { eprintln!("makepad: loader switch recovery: {e}"); }
    }
    start
}

fn run(raw_args: Vec<Vec<u8>>, installation_start: bool) {
    {
        let _k = relax_compiler::zone_alloc::kept();
        // A connected zero-capacity receive enters std's persistent mpmc context before
        // checking its deadline; try_recv does not. Keep that TLS Arc out of the arena.
        let (_tx, rx) = std::sync::mpsc::sync_channel::<()>(0);
        let _ = rx.recv_timeout(std::time::Duration::ZERO);
    }
    relax_compiler::clock::mark_process_start();
    // A build script's CARGO / RUSTC calls are answered before normal loader commands.
    if cargo::dispatch(&raw_args) || relax_compiler::relax_as_rustc() {
        return;
    }
    // cargo's RUSTC_WRAPPER of an --allow-c native build, or a stubbed build script of it
    if let Some(code) = relax_compiler::native::wrapper() {
        std::process::exit(code);
    }
    relax_compiler::claim_tls_key();
    // `-p <package>` in the package's place, for all that read the command line from here on
    let (raw_args, package_flag) = match package_flag::positional(raw_args) {
        Ok(words) => words,
        Err(e) => {
            let command = relax_compiler::os::proc::args_bytes().get(1).map_or_else(String::new, |c| String::from_utf8_lossy(c).into_owned());
            eprintln!("{tool} {command}: {e}; see `{tool} help {command}`", tool = help::command());
            std::process::exit(2);
        }
    };
    // a parent run's mount (relax-base progenv.rs MOUNT: its virtual workspace, mount table and
    // edits folder) serves this run only when this run's workspace lies in it; a launch record,
    // a git URL or a --workspace-dir elsewhere name their own, before a record's environment
    // applies. An export of a git URL keeps RELAX_EDITS: the edits folder its invoker gave it.
    let words: Vec<String> = raw_args.iter().skip(1).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    let start = installation_start.then(|| settle_installation(&words, relax_compiler::dirs::loader_exe().ok().as_deref()));
    for n in fetch::dropped_mount_names(&words, &std::env::var("RELAX_VFS").unwrap_or_default()) {
        std::env::remove_var(std::str::from_utf8(n).unwrap());
    }
    // `makepad app <id>` and `makepad` alone: the launch record's command line (launch.rs), with
    // its folder and environment applied before anything reads them
    let raw_args = match launch::resolve_for_start(&raw_args, host().default_launch, start) {
        None => raw_args,
        Some(Ok(words)) => {
            relax_compiler::os::proc::set_args(words.clone());
            words
        }
        Some(Err(e)) => {
            eprintln!("relax: {e}");
            std::process::exit(2);
        }
    };
    // The host keeps the invocation and session across live restarts. A checkout
    // run enters the compiler arena in cmd_run_inner only on a pool miss.
    let _phase = if raw_args.get(1).is_some_and(|word| word == b"run" || word == b"precompile") {
        relax_compiler::zone_alloc::kept()
    } else {
        relax_compiler::zone_alloc::compiler()
    };
    // a run that can restart becomes the child of this process, which waits: Windows has no exec,
    // and on macOS an exec keeps a pid the window server has marked as exiting (restart_parent.rs)
    #[cfg(any(windows, target_os = "macos"))]
    relax_compiler::restart_parent::enter(&raw_args);
    // a child started in a virtual folder of a git repository run gets the mount table
    if let Err(e) = relax_compiler::vfs::mount_from_env() {
        eprintln!("relax: RELAX_VFS: {e}");
        std::process::exit(2);
    }
    // (before any thread: it sets RELAX_STD back)
    relax_compiler::run::canonical_std_env();
    let mut raw_args = raw_args;
    let privileged = take_privileged(&mut raw_args);
    if privileged {
        PRIVILEGED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // (the process's arguments are set once: with every word in its place)
    if privileged || package_flag {
        relax_compiler::os::proc::set_args(raw_args.clone());
    }
    let args: Vec<String> = raw_args.iter().map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    if args.get(1).map(String::as_str) == Some("--version") {
        if help::bare() {
            // build: the linker's id of this binary, so two binaries never print one id;
            // compiler: the codegen identity, the key of every stored build (codegen_id.rs)
            println!("{tool} {} (experimental): runs a Rust crate from source through the Relax Compiler (build {}, compiler {:032x})", env!("CARGO_PKG_VERSION"), relax_compiler::os::proc::binary_id(), relax_compiler::codegen_id::id(), tool = relax_compiler::tool_name());
        } else {
            println!("{tool} {} (compiler: {})", host().provenance.unwrap_or(relax_compiler::os::proc::binary_id()), relax_compiler::PROVENANCE, tool = relax_compiler::tool_name());
        }
        return;
    }
    // every program this loader runs (and every program those start) finds it here: a program
    // runs under the loader with its own hard link of this file as its executable
    // (std::env::current_exe, relax-compiler selfexe.rs), and starts other apps with
    // `$RELAX_LOADER run ...` (std process_unix.rs: a spawn of the loader by this name runs as
    // written, never the program again)
    match loader_exe() {
        Some(e) => std::env::set_var("RELAX_LOADER", e),
        // a run's link with no loader beside it: a spawn of the loader is an error
        // (dirs::loader_exe), never one of the link a starter named
        None => {
            if std::env::var_os("RELAX_LOADER").is_some_and(|l| relax_compiler::selfexe::is_link(std::path::Path::new(&l))) {
                std::env::remove_var("RELAX_LOADER");
            }
        }
    }
    // the programs it runs (the runner app) keep their launch records in the same home
    std::env::set_var("RELAX_HOME", fetch::home());
    macros::register(host().raw_body_macros);
    // a command the host adds: its own, no compiler started here
    if let Some(c) = args.get(1).and_then(|w| host().commands.iter().find(|c| c.name == w)) {
        std::process::exit((c.main)(&args[2..]));
    }
    match args.get(1).map(String::as_str) {
        None => {
            help::print_main(help::Stream::Err);
            std::process::exit(2);
        }
        Some("-h") | Some("--help") => {
            help::print_main(help::Stream::Out);
            std::process::exit(0);
        }
        Some("help") => std::process::exit(help::help(&args[2..])),
        // `inspect <pid|app|all|list> <command>`: ask a running app (no compiler started here)
        Some("inspect") => std::process::exit(relax_inspect::client::main(&args[2..])),
        // the remote hub: `hub [--listen <addr>]`, `remote-relay [--dial ..]`, `remote add|pair|list`
        Some("hub") => std::process::exit(remote::hub(&args[2..])),
        Some("remote-relay") => std::process::exit(remote::relay(&args[2..])),
        Some("remote") => std::process::exit(remote::remote(&args[2..])),
        // `pack-src [--target <triple>] <out.store> <package>...`: the source archive `run --src` runs from
        Some("pack-src") => match relax_compiler::packsrc::parse_args(&args[2..]).and_then(relax_compiler::packsrc::run) {
            Ok(()) => std::process::exit(0),
            Err(e) => {
                eprintln!("relax pack-src: {e}");
                std::process::exit(1);
            }
        },
        // `run --src <store>[@<offset>+<len>] <package> ...`: from a packed source archive, no checkout
        Some("run") if args[2..].iter().any(|a| a == "--src") => relax_compiler::os::proc::exit(run_src(&args[2..])),
        // `check --src <store>[@<offset>+<len>] <package> ...`: type/borrow-check what `run --src` would
        // compile, reading only the archive (an archive that misses a file the app needs fails here,
        // not on the phone); never through the check server
        Some("check") if args[2..].iter().any(|a| a == "--src") => {
            let mut words = vec!["--check".to_string()];
            words.extend(args[2..].iter().filter(|a| !matches!(a.as_str(), "--serve" | "--no-serve")).cloned());
            relax_compiler::os::proc::exit(run_src(&words))
        }
        // `run <git url>[#ref] [--mount <dir>=<git url>[#ref]]... [--cached] <package> ...`
        Some("run") => match fetch::split_args(&args[2..]) {
            None => {}
            Some(Err(e)) => {
                eprintln!("relax: {e}");
                std::process::exit(2);
            }
            Some(Ok((opts, spec, cached, rest))) => relax_compiler::os::proc::exit(run_spec(opts, &spec, cached, rest)),
        },
        // `fetch <git url>[#ref] [--mount ..]`: the snapshot's folder on stdout
        Some("fetch") => match fetch::split_args(&args[2..]) {
            Some(Ok((_, spec, _, rest))) if rest.is_empty() => match fetch::fetch(&fetch::home(), &spec) {
                Ok(snap) => {
                    for (dir, store, commit) in &snap.parts {
                        println!("{}\t{}\t{}", if dir.is_empty() { "." } else { dir }, store.display(), relax_compiler::gitstore::hex(commit));
                    }
                    std::process::exit(0)
                }
                Err(e) => {
                    eprintln!("relax: {e}");
                    std::process::exit(1)
                }
            },
            Some(Err(e)) => {
                eprintln!("relax: {e}");
                std::process::exit(2);
            }
            _ => {
                eprintln!("usage: {tool} fetch <git url>[#ref] [--mount <dir>=<git url>[#ref]]...", tool = relax_compiler::tool_name());
                std::process::exit(2);
            }
        },
        Some("export") if args.get(2).is_some_and(|a| a == "--mounted") => {
            let [out] = &args[3..] else {
                eprintln!("usage: {tool} export --mounted <folder>", tool = relax_compiler::tool_name());
                std::process::exit(2);
            };
            let table = std::env::var("RELAX_VFS").unwrap_or_default();
            let workspace = std::env::var("RELAX_WORKSPACE").unwrap_or_default();
            export_to(fetch::mounted(&table, &workspace), out)
        }
        Some("export") => match fetch::split_args(&args[2..]) {
            Some(Ok((_, spec, cached, rest))) if rest.len() == 1 => {
                let home = fetch::home();
                export_to(if cached { fetch::cached(&home, &spec) } else { fetch::fetch(&home, &spec) }, &rest[0])
            }
            Some(Err(e)) => {
                eprintln!("relax: {e}");
                std::process::exit(2);
            }
            _ => {
                eprintln!("usage: {tool} export <git url>[#ref] [--mount <dir>=<git url>[#ref]]... [--cached] <folder>", tool = relax_compiler::tool_name());
                std::process::exit(2);
            }
        },
        Some(w) if !w.starts_with('-') && !help::COMMANDS.contains(&w) => std::process::exit(help::unknown(w)),
        _ => {}
    }
    // The provided crates register while the session is made (neither reads the other's).
    // A precompile needs the same provided ABI but must leave the HAL uninitialized.
    let loader_ms = relax_compiler::clock::ms_since_process_start();
    if args.get(1).map(String::as_str) != Some("precompile") {
        (host().run_host)();
    }
    let sess = std::thread::scope(|s| {
        let prov = s.spawn(provided);
        let sess = relax_compiler::session_from_env(&args);
        prov.join().unwrap();
        sess
    });
    let sess = match sess {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{tool}: {e}", tool = relax_compiler::tool_name());
            std::process::exit(2);
        }
    };
    // `run <package>` in a checkout: the package's run-env (the program's values; neither the
    // session nor the unit graph reads them). The boot's unit graph, resolved once the provided
    // crates are registered (feature unification reads them), names the package's folder.
    if matches!(args.get(1).map(String::as_str), Some("run" | "precompile")) {
        if let Some(index) = run_package(&args[2..]) {
            let pkg = &args[2 + index];
            let mut window_dir = None;
            if args[1] == "run" {
                // An app's run links its whole O3 cache before main (prepare_o3). The run and the
                // precompile it starts read that from the environment; its restarts and the
                // programs it starts inherit it. The run's compiles in its window (a first one with a
                // stale cache, a restart in place, a retry) ready that cache there.
                if relax_compiler::run::always_o3(&sess.options) && o3_app_run(&args[2..], index).is_some() {
                    std::env::set_var("RELAX_PRELINK_ALL", "1");
                    relax_compiler::run::set_prepare_compile(prepare_compile);
                }
                window_dir = prepare_first(&sess, &args[2..], index);
            }
            let session_ms = relax_compiler::clock::ms_since_process_start();
            let preflight = match window_dir {
                None if args[1] == "run" => relax_compiler::run::preflight_hosted(&sess, &args[2..]),
                dir => dir,
            };
            let applied = match preflight {
                Some(dir) => apply_run_env_dir(&dir, pkg),
                None => match std::env::current_dir() {
                    Ok(cwd) => apply_run_env(&cwd.display().to_string(), pkg),
                    Err(_) => Ok(()),
                },
            };
            if let Err(e) = applied {
                eprintln!("{tool}: {e}", tool = relax_compiler::tool_name());
                std::process::exit(2);
            }
            if sess.options.verbose && std::env::var_os("RELAX_JIT_OBS").is_some()
                && !args.iter().take_while(|a| a.as_str() != "--").any(|a| matches!(a.as_str(), "--silent" | "--json")) {
                eprintln!("relax pool: runner at ms loader={loader_ms:.1} session={session_ms:.1} preflight={:.1}",
                    relax_compiler::clock::ms_since_process_start());
            }
        }
    }
    relax_compiler::cli_main(&sess);
}

/// `makepad run --privileged ..`: the booted app is granted the HAL's domain control (hal_host.rs).
/// The host's own flag: taken out of the command line here, before anything else reads it.
static PRIVILEGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the run was granted `--privileged` (by the command line or the embedder).
pub fn privileged() -> bool {
    PRIVILEGED.load(std::sync::atomic::Ordering::Relaxed)
}

/// The embedder's `--privileged` (the Android host: `privileged=1` in the APK's configuration):
/// the booted app is the window manager and may start, stop and embed other apps as domains.
pub fn set_privileged() {
    PRIVILEGED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Removes `--privileged` from among the options of a `run` (before its package); whether it was there.
fn take_privileged(raw: &mut Vec<Vec<u8>>) -> bool {
    if raw.get(1).map(Vec::as_slice) != Some(b"run".as_slice()) {
        return false;
    }
    let mut i = 2;
    while i < raw.len() {
        match raw[i].as_slice() {
            b"--privileged" => {
                raw.remove(i);
                return true;
            }
            w if w.starts_with(b"--") => i += run_option_len(w),
            _ => return false,
        }
    }
    false
}

/// An app's run (`run <package>`, what a Runner app's record runs): its O3
/// precompile's options and the extent of its Cargo flags.
struct O3Run<'a> {
    args: Vec<&'a String>,
    /// the end of the package and its cargo flags (the program's arguments follow)
    end: usize,
}

/// `words` (after `run`) as an app's run. None: a run that tests, checks, profiles or
/// watches, or a domain's.
fn o3_app_run(words: &[String], index: usize) -> Option<O3Run<'_>> {
    let mut run = O3Run { args: Vec::new(), end: words.len() };
    for option in run_options(&words[..index]) {
        match option[0].as_str() {
            "--units" | "--entry" | "--exports" | "--harness" | "--plain-test" | "--check" | "--watch"
                | "--selftest" | "--profile" | "--live" | "--self-exec" | "--allow-c" => return None,
            "--quit-after-present" => continue,
            _ => {}
        }
        run.args.extend(option);
    }
    run.end = words[index..].iter().position(|a| a == "--").map_or(words.len(), |i| index + i);
    if index == run.end { return None; }
    let mut rest = words[index + 1..run.end].iter();
    while let Some(w) = rest.next() {
        match w.as_str() {
            "--domain" => return None,
            "--cfg" => { rest.next(); }
            _ => {}
        }
    }
    Some(run)
}

/// The preparation of a run's first compile. A stale O3 cache of a program with a window is
/// readied in that window, which opens at once and shows how far the compile is
/// (`relax_compiler::run::prepare_in_window`, [`prepare_compile`]): the package's folder is
/// returned then. Any other run's is readied here, before the run.
fn prepare_first(sess: &std::sync::Arc<relax_compiler::Session>, words: &[String], index: usize) -> Option<String> {
    let set = |name: &str| std::env::var_os(name).is_some();
    let shown = shows_compile(words, index, set("MAKEPAD_HIDE_WINDOWS"), set("RELAX_BOOT_DUMP"));
    let mut stale = false;
    if shown && relax_compiler::run::always_o3(&sess.options) {
        match relax_compiler::jit::needs_o3_precompile(sess, words) {
            // a warm start looks once and goes on
            Ok(false) => return None,
            Ok(true) => {
                if let Some(dir) = relax_compiler::run::prepare_in_window(sess, words, &words[index]) { return Some(dir); }
                stale = true;
            }
            Err(e) => {
                on_demand(&e);
                return None;
            }
        }
    }
    if let Err(e) = prepare_o3(sess, words, index, false, stale) {
        on_demand(&e);
    }
    None
}

/// Whether someone watches this run's window while it compiles. A launcher that follows the run
/// (`--report-to`) shows the compile itself; a hidden window shows it to nobody, unless its frames
/// are kept (RELAX_BOOT_DUMP).
fn shows_compile(words: &[String], index: usize, hidden: bool, dumped: bool) -> bool {
    o3_app_run(words, index).is_some_and(|run| report_target(&run.args).is_none()) && (!hidden || dumped)
}

/// An app's run starts from its whole O3 cache. A cold or stale one is precompiled first, with
/// the same parallel walk, checkpointing and progress stream as an explicit precompile. A
/// separate loader owns that pass's compiler arena, signals and threads. The app starts only here.
/// `in_window`: a compile in the run's window, which shows the boot ([`prepare_compile`]): the
/// pass reports to the boot's progress, never to the launcher that followed the run's start.
/// `stale`: a look just now found the cache stale, and a second would resolve the graph again.
fn prepare_o3(sess: &std::sync::Arc<relax_compiler::Session>, words: &[String], index: usize, in_window: bool, stale: bool) -> Result<(), String> {
    if !relax_compiler::run::always_o3(&sess.options) { return Ok(()); }
    let Some(run) = o3_app_run(words, index) else { return Ok(()) };
    if !stale && !relax_compiler::jit::needs_o3_precompile(sess, words)? { return Ok(()); }
    let loader = loader_exe().ok_or("cannot locate the running loader for O3 compilation")?;
    let mut precompile = std::process::Command::new(loader);
    precompile.arg("precompile").env_remove("MAKEPAD_FORCE_PRECOMPILE").env_remove("RELAX_REPORT_TO");
    if in_window {
        let report = PrecompileReport::new().map_err(|e| format!("cannot make the O3 precompile's report: {e}"))?;
        precompile.arg("--report-to").arg(report.path()).args(without_report(&run.args)).args(&words[index..run.end]);
        return report.follow(precompile, |phase, done, total, item| relax_compiler::run_state::progress(None, phase, done, total, item),
            relax_compiler::run::compile_called_off);
    }
    if let Some(target) = report_target(&run.args) {
        let mut out = std::fs::OpenOptions::new().create(true).append(true).open(&target)
            .map_err(|e| format!("--report-to {}: {e}", target.display()))?;
        let report = PrecompileReport::new().map_err(|e| format!("cannot make the O3 precompile's report: {e}"))?;
        precompile.arg("--report-to").arg(report.path()).args(without_report(&run.args)).args(&words[index..run.end]);
        return report.follow_lines(precompile, false, |line| {
            if !is_terminal_report_line(line) {
                use std::io::Write;
                let _ = out.write_all(format!("{line}\n").as_bytes());
            }
        }, || false);
    }
    let status = precompile.args(run.args).args(&words[index..run.end])
        .status().map_err(|e| format!("cannot start O3 precompile: {e}"))?;
    if !status.success() { return Err(format!("O3 precompile failed ({status})")); }
    Ok(())
}

#[cfg(test)]
mod o3_run_tests {
    use super::{o3_app_run, run_package};

    /// `run <package>` is an app's run, with or without the words that once asked for one: its
    /// precompile takes the run's options and cargo flags, never the program's arguments. A run that tests, checks, watches, profiles or edits
    /// live is none, nor is a domain's.
    #[test]
    fn a_run_is_an_app_run_unless_it_tests_checks_or_watches() {
        let words = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let run = words("--ahead --offline --report-to r app --features x -- --no-live");
        let o3 = o3_app_run(&run, run_package(&run).unwrap()).expect("an app's run");
        assert_eq!(o3.args, ["--ahead", "--offline", "--report-to", "r"]);
        assert_eq!(run[4..o3.end], ["app", "--features", "x"]);
        assert_eq!(run[o3.end..], ["--", "--no-live"]);
        for switch in ["--no-live", "--unattended", "--silent"] {
            let run = words(&format!("{switch} --quit-after-present app"));
            let o3 = o3_app_run(&run, run_package(&run).unwrap()).unwrap();
            assert_eq!(o3.args, [switch]);
        }
        for other in ["--harness app", "--watch app", "--check app", "--profile release app", "--live app", "app --domain d",
            "--ahead --harness app"] {
            let run = words(other);
            assert!(o3_app_run(&run, run_package(&run).unwrap()).is_none(), "{other}");
        }
    }

    /// Only a run someone watches opens its window for the compile: a launcher that follows it draws
    /// its own bar, a hidden window shows nobody, and tests, checks and watches never have one.
    #[test]
    fn a_compile_is_shown_only_where_someone_watches() {
        let shown = |s: &str, hidden, dumped| {
            let words = s.split(' ').map(String::from).collect::<Vec<_>>();
            super::shows_compile(&words, run_package(&words).unwrap(), hidden, dumped)
        };
        assert!(shown("app", false, false) && shown("--ahead --offline app --features x -- --report-to r", false, false));
        assert!(!shown("--report-to r app", false, false));
        assert!(!shown("app", true, false) && shown("app", true, true));
        for other in ["--harness app", "--plain-test app", "--check app", "--watch app", "app --domain d"] {
            assert!(!shown(other, false, true), "{other}");
        }
    }

    #[test]
    fn report_target_and_terminal_line_filter_protect_fallback_runs() {
        let words = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let w = words("--offline --report-to /tmp/first --report-to /tmp/second app");
        let run = o3_app_run(&w, run_package(&w).unwrap()).unwrap();
        assert_eq!(super::report_target(&run.args), Some(std::path::PathBuf::from("/tmp/second")));
        assert_eq!(super::without_report(&run.args), ["--offline"]);
        let dangling = String::from("--report-to");
        assert_eq!(super::report_target(&[&dangling]), None);
        assert!(super::is_terminal_report_line("error\tunproved desktop inputs\t100"));
        assert!(super::is_terminal_report_line("panic\tboom\t100"));
        assert!(super::is_terminal_report_line("exit\t1\t100"));
        assert!(!super::is_terminal_report_line("phase\tCompiling O3\t100"));
        assert!(!super::is_terminal_report_line("o3\t10\t20\t0\t100\t4\t5"));
    }
}

fn run_option_len(word: &[u8]) -> usize {
    match word {
        b"--units" | b"--report-to" | b"--entry" | b"--boundary" | b"--run-dir" | b"--workspace-dir" | b"--cfg"
            | b"--known-refused" | b"--subject" | b"--profile" | b"--harness-restart" => 2,
        _ => 1,
    }
}

/// Keep each option with its value, even when that value looks like a switch.
fn run_options(mut words: &[String]) -> impl Iterator<Item = &[String]> {
    std::iter::from_fn(move || {
        let w = words.first().filter(|w| w.starts_with("--"))?;
        let (option, tail) = words.split_at(run_option_len(w.as_bytes()).min(words.len()));
        words = tail;
        Some(option)
    })
}

fn run_package(words: &[String]) -> Option<usize> {
    let index = run_options(words).map(|o| o.len()).sum::<usize>();
    (index < words.len()).then_some(index)
}

/// A run's options without its `--report-to <path>`.
fn without_report<'a>(options: &[&'a String]) -> Vec<&'a String> {
    let mut kept = Vec::new();
    let mut rest = options;
    while let Some(word) = rest.first() {
        let n = run_option_len(word.as_bytes()).min(rest.len());
        if word.as_str() != "--report-to" {
            kept.extend_from_slice(&rest[..n]);
        }
        rest = &rest[n..];
    }
    kept
}

/// The caller's explicit `--report-to <path>`, if any (`launch::apply` turns `RELAX_REPORT_TO`
/// into `--report-to` before `prepare_o3`; reading `RELAX_REPORT_TO` directly would recreate a
/// parent run's deleted `/tmp/relax-present-*` file).
fn report_target(options: &[&String]) -> Option<PathBuf> {
    let mut found = None;
    let mut rest = options;
    while let Some(word) = rest.first() {
        let n = run_option_len(word.as_bytes()).min(rest.len());
        if word.as_str() == "--report-to" && n == 2 {
            found = Some(PathBuf::from(rest[1]));
        }
        rest = &rest[n..];
    }
    found
}

/// A precompile's terminal lines (`error`, `panic`, `exit`) belong to that child process alone:
/// when `prepare_o3` falls back to compiling on demand, forwarding them would poison the app's report.
fn is_terminal_report_line(line: &str) -> bool {
    matches!(line.split('\t').next(), Some("error" | "panic" | "exit"))
}

/// An app run's compile in its window: a first one with a stale O3 cache (`prepare_first`), a
/// restart in place (the ring's Update ready) or a retry of a build that failed. It starts from its
/// whole O3 cache, precompiled first (`prepare_o3`).
fn prepare_compile(sess: &std::sync::Arc<relax_compiler::Session>, stale: bool) {
    // the run's command line as its start read it: what that start precompiled
    let started: Vec<String> = relax_compiler::os::proc::args_bytes().iter().map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    let Some((words, index)) = started.get(2..).and_then(|w| Some((w, run_package(w)?))) else { return };
    if let Err(e) = prepare_o3(sess, words, index, true, stale) {
        if !relax_compiler::run::compile_called_off() { on_demand(&e); }
    }
}

/// An O3 cache that could not be readied changes no tier: the run stays O3-only. Its own compile
/// shows an edit's errors, or builds what a refused cache cannot hold, and the next compile readies
/// the cache again.
fn on_demand(error: &str) {
    eprintln!("relax: {error}; compiling on demand, at O3 only");
}

/// How often a followed precompile's report is read: it writes its progress at most every 100 ms.
const REPORT_LOOK: std::time::Duration = std::time::Duration::from_millis(100);

/// The report of an O3 precompile its run's window follows (`prepare_o3`): a file of its own, which
/// the precompile appends its lines to (run.rs `--report-to`), removed with this.
pub struct PrecompileReport {
    path: PathBuf,
    file: std::fs::File,
    /// a line read only in part
    pending: Vec<u8>,
}

impl PrecompileReport {
    pub fn new() -> std::io::Result<Self> {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!("relax-o3-report-{}-{nanos}", std::process::id()));
        let file = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&path)?;
        Ok(Self { path, file, pending: Vec::new() })
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Runs `precompile` (its words name this report's path) to its end, in a process group of its
    /// own and with no launcher's report in its environment: each line of the report goes to
    /// `progress` as the boot's progress (o3_step). Once `called_off`, the precompile ends (its
    /// group: it stops at its next checkpoint) and is waited for. The report goes with it.
    pub fn follow(self, precompile: std::process::Command,
        mut progress: impl FnMut(relax_compiler::run_state::Phase, Option<u64>, Option<u64>, &str), called_off: impl Fn() -> bool) -> Result<(), String> {
        self.follow_lines(precompile, true, |line| {
            if let Some(step) = o3_step(line) { progress(step.phase, step.done, step.total, &step.item) }
        }, called_off)
    }

    fn follow_lines(mut self, mut precompile: std::process::Command, own_group: bool,
        mut on_line: impl FnMut(&str), called_off: impl Fn() -> bool) -> Result<(), String> {
        precompile.env_remove("RELAX_REPORT_TO").stdin(std::process::Stdio::null());
        #[cfg(unix)]
        if own_group {
            std::os::unix::process::CommandExt::process_group(&mut precompile, 0);
        }
        let mut child = Precompile(precompile.spawn().map_err(|e| format!("cannot start O3 precompile: {e}"))?, own_group);
        loop {
            // (the status first: every line written before the end is read below)
            let status = child.0.try_wait().map_err(|e| format!("O3 precompile: {e}"))?;
            self.lines(&mut on_line);
            if let Some(status) = status {
                return if status.success() { Ok(()) } else { Err(format!("O3 precompile failed ({status})")) };
            }
            if called_off() {
                return Err("the O3 precompile was called off".into());
            }
            std::thread::sleep(REPORT_LOOK);
        }
    }

    /// The whole lines written since the last read.
    fn lines(&mut self, mut each: impl FnMut(&str)) {
        use std::io::Read;
        let _ = self.file.read_to_end(&mut self.pending);
        while let Some(end) = self.pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            each(&String::from_utf8_lossy(&line[..end]));
        }
    }
}

impl Drop for PrecompileReport {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A followed precompile (`PrecompileReport::follow`): however the follow ends, one still running
/// ends with it (its group when `own_group` is set) and is waited for, so none outlives its run.
struct Precompile(std::process::Child, bool);

impl Drop for Precompile {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            #[cfg(unix)]
            if self.1 {
                relax_compiler::reload::host::end_group(self.0.id());
            } else {
                let _ = self.0.kill();
            }
            #[cfg(not(unix))]
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

/// A precompile's report line as the boot's progress ([`o3_step`]).
#[derive(Debug, PartialEq)]
struct O3Step {
    phase: relax_compiler::run_state::Phase,
    done: Option<u64>,
    total: Option<u64>,
    item: String,
}

/// What a precompile's report line (run.rs `--report-to`) says as the boot's progress. Its boot
/// phases go as a run's own do (`boot_phase_after`); its O3 walk is the codegen, counted in O3 and
/// fallback bodies of those reached, and its publication the link. The report never takes a count
/// back (run.rs O3Lines), so neither does the progress. None: the line moves nothing.
fn o3_step(line: &str) -> Option<O3Step> {
    use relax_compiler::run_state::Phase;
    let fields: Vec<&str> = line.split('\t').collect();
    let count = |i: usize| fields.get(i).and_then(|f| f.parse::<u64>().ok());
    let step = |phase, done, total, item: &str| Some(O3Step { phase, done, total, item: item.to_string() });
    match fields[0] {
        "phase" => match *fields.get(1)? {
            "Compiling O3" => step(Phase::Codegen, None, None, ""),
            "Publishing FastPage" => step(Phase::Link, None, None, "Publishing FastPage"),
            // a pass the sources moved under: the next one starts over
            name if name.starts_with("Sources updated") => step(Phase::Resolve, None, None, ""),
            name => step(relax_compiler::run::boot_phase_after(name)?, None, None, ""),
        },
        "prep" if fields.get(1) == Some(&"load") => step(Phase::Parse, count(2), count(3), ""),
        // built, reached, lower (fallback), ms, workers, reused
        kind @ ("o3" | "o3_publish" | "o3_done") => {
            let (built, reached, lower, reused) = (count(1)?, count(2)?, count(3)?, count(6)?);
            let (phase, item) = match kind {
                "o3" => (Phase::Codegen, format!("O3 cache ({reused} reused)")),
                "o3_publish" => (Phase::Link, "Publishing FastPage".to_string()),
                _ => (Phase::Link, "FastPage".to_string()),
            };
            step(phase, Some(built + lower), Some(reached), &item)
        }
        _ => None,
    }
}

#[cfg(test)]
mod relaunch_tests {
    use super::*;
    use relax_compiler::run_state::Phase;

    fn words(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    /// A precompile's report reads as a boot: its phases as a run's, its O3 walk as codegen with
    /// counts that only grow, its publication as the link, with done reaching total at the end.
    #[test]
    fn a_precompile_report_reads_as_the_boots_progress() {
        let report = [
            "phase\tunit graph\t12", "prep\tload\t3\t40\t80", "phase\tbuild scripts\t90", "phase\tload+parse\t400",
            "phase\tresolve\t600", "phase\tsignatures\t700", "phase\timage\t900", "phase\tapp check\t1500",
            "phase\tdesktop CodeDB inputs\t1600", "phase\tCompiling O3\t1600",
            "o3\t500\t900\t10\t1700\t8\t480", "o3\t700\t950\t20\t1800\t8\t480", "o3_publish\t930\t950\t20\t1900\t8\t480",
            "phase\tO3 bodies\t1900", "phase\tPublishing FastPage\t1900", "phase\tFastPage\t2100",
            "o3_done\t930\t950\t20\t2100\t8\t480", "exit\t0\t2100", "error\tE0308 mismatched types\t2100",
        ];
        let steps: Vec<O3Step> = report.iter().filter_map(|l| o3_step(l)).collect();
        let phases: Vec<Phase> = steps.iter().map(|s| s.phase).collect();
        assert_eq!(phases, [Phase::Parse, Phase::Parse, Phase::Resolve, Phase::Typecheck, Phase::Link, Phase::Codegen,
            Phase::Codegen, Phase::Codegen, Phase::Codegen, Phase::Link, Phase::Link, Phase::Link]);
        assert_eq!((steps[0].done, steps[0].total), (Some(3), Some(40)));
        let counted: Vec<(u64, u64)> = steps.iter().skip(1).filter_map(|s| Some((s.done?, s.total?))).collect();
        assert_eq!(counted, [(510, 900), (720, 950), (950, 950), (950, 950)]);
        assert!(counted.windows(2).all(|w| w[0].0 <= w[1].0 && w[0].1 <= w[1].1), "{counted:?}");
        assert_eq!(steps[7].item, "O3 cache (480 reused)");
        assert_eq!(o3_step("phase\tSources updated — incrementally recompiling changed crates...\t2000").unwrap().phase, Phase::Resolve);
        assert_eq!(o3_step("o3\t1\t2"), None);
    }

    /// The relaunch's pass reports to its window alone: the start's own report is not passed on.
    #[test]
    fn a_relaunch_leaves_the_starts_report_alone() {
        let run = words("--ahead --report-to --o3-only --o3-only app --features x -- --o3-only");
        let options: Vec<&String> = run[..run_package(&run).unwrap()].iter().collect();
        assert_eq!(without_report(&options), ["--ahead", "--o3-only"]);
    }

    /// The followed precompile's report is its own and goes with it: a precompile that cannot start
    /// leaves no file behind.
    #[test]
    fn a_precompiles_report_goes_with_it() {
        let report = PrecompileReport::new().unwrap();
        let path = report.path().to_path_buf();
        assert!(path.is_file());
        let missing = std::process::Command::new(path.with_extension("missing-loader"));
        assert!(report.follow(missing, |_, _, _, _| {}, || false).unwrap_err().starts_with("cannot start O3 precompile"));
        assert!(!path.exists());
    }
}

/// The package's `[package.metadata.relax.run-env]` (resolve::run_env), for every way it is run
/// (a checkout, the stores, the runner's tiles): values of the program's alone (progenv
/// set_run_env), never of this process, so neither the session's options nor the tools the run
/// starts read them; a variable the environment already sets wins. A name a package may not set
/// (resolve::run_env_refused: RELAX_ALLOW_C, LD_PRELOAD, ..) is an error naming it and the
/// manifest. The run says what it gave when its session starts (progenv run_env_note).
fn apply_run_env(workspace: &str, package: &str) -> Result<(), String> {
    // (manifest discovery does not evaluate target predicates)
    let discovery = std::sync::Arc::new(relax_compiler::Session::default());
    let Ok(dir) = relax_compiler::resolve::package_dir(&discovery, workspace, package) else { return Ok(()) };
    apply_run_env_dir(&dir, package)
}

/// `apply_run_env` for the package whose manifest is in `dir`.
fn apply_run_env_dir(dir: &str, package: &str) -> Result<(), String> {
    let manifest = format!("{dir}/Cargo.toml");
    let Ok(text) = relax_compiler::vfs::read_to_string(&manifest) else { return Ok(()) };
    let values = relax_compiler::resolve::run_env(&text).map_err(|e| format!("{manifest}: {e}"))?;
    let applied = relax_compiler::progenv::set_run_env(&values);
    if !applied.is_empty() {
        let list: Vec<String> = applied.iter().map(|(k, v)| format!("{k}={v}")).collect();
        relax_compiler::progenv::set_run_env_note(format!("{tool} run: {package}'s run-env ({manifest}) gives the program {list}", tool = relax_compiler::tool_name(), list = list.join(" ")));
    }
    Ok(())
}

/// Runs `spec`'s package from its repositories' stores (fetched, or the cached commits): mounted
/// on Relax's VFS as a virtual workspace, then the normal run.
fn run_spec(opts: Vec<String>, spec: &fetch::Spec, cached: bool, rest: Vec<String>) -> i32 {
    if rest.first().map_or(true, |p| p.starts_with('-')) {
        eprintln!("{tool} run <git url> needs a package after the URL", tool = relax_compiler::tool_name());
        return 2;
    }
    let home = fetch::home();
    // the launcher's report from the start: what the fetch has to say (a remote it could not
    // reach, the stored commit it runs instead) reaches the runner's tile
    if let Some(i) = opts.iter().position(|o| o == "--report-to") {
        if let Some(p) = opts.get(i + 1) {
            let _ = relax_compiler::run::report_open(p);
        }
    }
    // an app's start from its launch record (`launch::resolve` named the app): its window opens
    // first and shows the source being had, or why it could not be
    if std::env::var_os("MAKEPAD_APP_ID").is_some() {
        // its window keeps its geometry in the run dir, which the mount would otherwise decide
        let workspace = fetch::workspace(&home, spec);
        relax_compiler::dirs::preset_virtual_workspace(&workspace);
        // what the run says of itself is set before its window's threads run (the environment is
        // the process's: a write while another thread reads it is a race); what only its source
        // says follows the mount (`mount_vars`)
        std::env::set_var("RELAX_SPEC", spec.args().join("\u{1f}"));
        relax_compiler::progenv::set_run_fact("RELAX_WORKSPACE", &workspace);
        let words: Vec<String> = opts.iter().chain(&rest).cloned().collect();
        let package = rest[0].clone();
        let (home, spec, opts, rest) = (home.clone(), spec.clone(), opts.clone(), rest.clone());
        let prepare = move || -> Result<std::sync::Arc<relax_compiler::Session>, String> {
            // the stores, their mounts and the run's environment live for the process, as the
            // main thread makes them for any other run: the program's heap, not the compile
            // thread's compiler arena (the settle swap destroys it)
            let workspace = relax_compiler::zone_alloc::kept_with(|| -> Result<String, String> {
                relax_compiler::options::CheckTarget::from_env_value(std::env::var_os("RELAX_CHECK_TARGET").as_deref())?;
                let snap = if cached { fetch::cached(&home, &spec) } else { fetch::fetch(&home, &spec) }?;
                let workspace = fetch::mount(&home, &snap)?;
                mount_vars(&workspace, &rest[0])?;
                std::mem::forget(snap);
                Ok(workspace)
            })?;
            let (sess, words, invocation) = session(opts.clone(), rest.clone())?;
            // compiler-arena blocks (the compile thread's allocations go there): see boot_package
            std::mem::forget((workspace, words, invocation));
            Ok(sess)
        };
        (host().run_host)();
        if let Some(code) = relax_compiler::run::cmd_run_app(&package, words, Box::new(prepare)) {
            return code;
        }
    }
    if let Err(e) = relax_compiler::options::CheckTarget::from_env_value(std::env::var_os("RELAX_CHECK_TARGET").as_deref()) {
        eprintln!("{tool}: {e}", tool = relax_compiler::tool_name());
        relax_compiler::run::report_failed(&e, 2);
        return 2;
    }
    let snap = match if cached { fetch::cached(&home, spec) } else { fetch::fetch(&home, spec) } {
        Ok(s) => s,
        Err(e) => {
            eprintln!("relax: {e}");
            relax_compiler::run::report_failed(&e, 1);
            return 1;
        }
    };
    let workspace = match fetch::mount(&home, &snap) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("relax: {e}");
            relax_compiler::run::report_failed(&e, 1);
            return 1;
        }
    };
    // and the spec itself (the runner names its own repositories for apps that share them)
    std::env::set_var("RELAX_SPEC", spec.args().join("\u{1f}"));
    let code = run_mounted(&workspace, opts, rest);
    // compiler-arena blocks (the boot thread compiles): see boot_package
    std::mem::forget((home, snap, workspace));
    code
}

/// `run [options] [--root <folder>] --src <store>[@<offset>+<len>] <package> ...`: the app from a packed source
/// archive (packsrc.rs): the store, or the range of a bigger file it sits in (an APK asset), is the
/// whole workspace; nothing is read from a checkout.
fn run_src(words: &[String]) -> i32 {
    let mut opts = Vec::new();
    let mut src = None;
    let mut root = None;
    let mut i = 0;
    while i < words.len() && words[i].starts_with("--") {
        let n = match words[i].as_str() {
            "--src" => {
                let Some(s) = words.get(i + 1) else {
                    eprintln!("relax: --src wants <store>[@<offset>+<len>]");
                    return 2;
                };
                src = Some(s.clone());
                i += 2;
                continue;
            }
            "--root" => {
                let Some(r) = words.get(i + 1) else {
                    eprintln!("relax: --root wants a folder");
                    return 2;
                };
                root = Some(r.clone());
                i += 2;
                continue;
            }
            w => run_option_len(w.as_bytes()),
        };
        opts.extend(words[i..(i + n).min(words.len())].iter().cloned());
        i += n;
    }
    let rest = words[i..].to_vec();
    let Some(src) = src else {
        eprintln!("relax: --src goes before the package");
        return 2;
    };
    if rest.first().map_or(true, |p| p.starts_with('-')) {
        eprintln!("{tool} run --src <store> needs a package after the store", tool = relax_compiler::tool_name());
        return 2;
    }
    if let Err(e) = relax_compiler::options::CheckTarget::from_env_value(std::env::var_os("RELAX_CHECK_TARGET").as_deref()) {
        eprintln!("{tool}: {e}", tool = relax_compiler::tool_name());
        return 2;
    }
    let (path, range) = match src.rsplit_once('@').and_then(|(p, r)| relax_compiler::vfs::parse_range(r).map(|r| (p, Some(r)))) {
        Some((p, r)) => (p.to_string(), r),
        None => (src.clone(), None),
    };
    let (path, range) = (std::path::Path::new(&path), range);
    let mounted = match range {
        Some((offset, len)) => mount_archive(path, offset, len, root.as_deref()),
        None => std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display())).and_then(|m| mount_archive(path, 0, m.len(), root.as_deref())),
    };
    match mounted {
        Ok(workspace) => run_mounted(&workspace, opts, rest),
        Err(e) => {
            eprintln!("relax: {e}");
            1
        }
    }
}

/// Mounts the packed source archive (`pack-src`) that sits at `offset`+`len` of `file` (a whole
/// store file, or an APK asset) as the whole workspace and returns the workspace's root: `root`, or
/// one fixed root per home (the compile cache keys a crate by its root path, so a run is warm
/// against the previous one; `--root` puts it where a checkout of the same sources sits).
pub fn mount_archive(file: &std::path::Path, offset: u64, len: u64, root: Option<&str>) -> Result<String, String> {
    // the mounted store (index, file tables) is process state: kept heap, never the compiler zone
    let _k = relax_compiler::zone_alloc::kept();
    let store = relax_compiler::gitstore::Store::open_range(file, offset, len)
        .map_err(|e| format!("{}: {e}", file.display()))?
        .ok_or_else(|| format!("{}: not a Relax git store", file.display()))?;
    let [(commit, _)] = store.index.tables.as_slice() else {
        return Err(format!("{}: a source archive holds exactly one commit", file.display()));
    };
    let commit = *commit;
    let workspace = match root {
        Some(r) => r.trim_end_matches('/').to_string(),
        None => fetch::home().join("vfs").join("src").display().to_string(),
    };
    relax_compiler::vfs::mount(&workspace, std::sync::Arc::new(store), &commit)?;
    Ok(workspace)
}

/// `makepad export`: writes a snapshot out with `$RELAX_EDITS` over it, and ends the process.
fn export_to(snap: Result<fetch::Snapshot, String>, out: &str) -> ! {
    let edits = std::env::var_os("RELAX_EDITS").filter(|d| !d.is_empty()).map(std::path::PathBuf::from);
    match snap.and_then(|snap| fetch::export(&snap, edits.as_deref(), std::path::Path::new(out))) {
        Ok((files, wrote)) => {
            println!("{files} files, {wrote} written");
            std::process::exit(0)
        }
        Err(e) => {
            eprintln!("relax: {e}");
            std::process::exit(1)
        }
    }
}

/// Runs `rest` (the package and its flags) with `opts` (`cmd_run`'s options before the package)
/// in `workspace`, a virtual workspace whose stores are mounted on Relax's VFS. Also the
/// embedder's entry (the Android host mounts the APK's source store, then runs `--exports`).
pub fn run_mounted(workspace: &str, opts: Vec<String>, rest: Vec<String>) -> i32 {
    if let Err(e) = mount_env(workspace, &rest[0]) {
        eprintln!("{tool}: {e}", tool = relax_compiler::tool_name());
        return 2;
    }
    boot_package(opts, rest)
}

/// What a run of the mounted workspace and the programs it starts see: the workspace and its
/// mounts, its std, the package's run-env.
fn mount_env(workspace: &str, package: &str) -> Result<(), String> {
    relax_compiler::progenv::set_run_fact("RELAX_WORKSPACE", workspace);
    mount_vars(workspace, package)
}

/// What only the mounted source says: its mounts, its std, the package's run-env (Err: a name
/// it may not set).
fn mount_vars(workspace: &str, package: &str) -> Result<(), String> {
    // programs it starts that run on Relax (the runner's apps) mount the same repositories
    relax_compiler::progenv::set_run_fact("RELAX_VFS", relax_compiler::vfs::mounts_text());
    // Verify the mounted std against the compiler build before any std disk probes.
    let own = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../libs/relax/compiler/std");
    relax_compiler::std_source::select(workspace, &own);
    // the run's own files (unit graph, build script outputs, code cache): no workspace on disk,
    // so its relax dir is $RELAX_HOME/target/<hash of the virtual workspace> (relax dirs.rs), one
    // per spec shape (the same across updates)
    let applied = apply_run_env(workspace, package);
    // compiler-arena blocks (the boot thread compiles): see boot_package
    std::mem::forget(own);
    applied
}

/// Runs `rest` (the package and its flags) with `opts` in the current directory, a checkout:
/// the way `makepad run <package>` does, returning instead of exiting (an embedder's call).
pub fn run_checkout(opts: Vec<String>, rest: Vec<String>) -> i32 {
    if let Ok(cwd) = std::env::current_dir() {
        if let Err(e) = apply_run_env(&cwd.display().to_string(), &rest[0]) {
            eprintln!("{tool}: {e}", tool = relax_compiler::tool_name());
            return 2;
        }
    }
    boot_package(opts, rest)
}

fn boot_package(opts: Vec<String>, rest: Vec<String>) -> i32 {
    relax_compiler::claim_tls_key();
    let _phase = relax_compiler::zone_alloc::compiler();
    let (sess, a, invocation) = match session(opts, rest) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{tool}: {e}", tool = relax_compiler::tool_name());
            return 2;
        }
    };
    let code = relax_compiler::run::cmd_run(&sess, &a);
    // made in the compiler arena (the boot thread's allocations go there), which the zone swap
    // after the first present destroyed: freeing them on the way out wrote into unmapped chunks
    // (SIGSEGV at every exit of `makepad` started without arguments, `makepad app <id>` or
    // `makepad run <git url>`). The callers on this path forget theirs the same way.
    std::mem::forget((sess, a, invocation));
    code
}

/// The run's session, its words and its invocation, made on the thread that compiles (an
/// embedder's boot thread, as the Android host's, compiles like the loader's main thread): its
/// allocations go to the compiler arena, std's mpmc context is entered in the kept heap first.
fn session(opts: Vec<String>, rest: Vec<String>) -> Result<(std::sync::Arc<relax_compiler::Session>, Vec<String>, Vec<String>), String> {
    {
        let _k = relax_compiler::zone_alloc::kept();
        let (_tx, rx) = std::sync::mpsc::sync_channel::<()>(0);
        let _ = rx.recv_timeout(std::time::Duration::ZERO);
    }
    (host().run_host)();
    provided();
    let mut a = opts;
    a.extend(rest);
    let mut invocation = vec!["loader".to_string(), "run".to_string()];
    invocation.extend_from_slice(&a);
    let sess = relax_compiler::session_from_env(&invocation)?;
    Ok((sess, a, invocation))
}

/// Lifts this process's soft open-file limit before Relax opens cache pack/index files.
/// On macOS, LaunchServices starts GUI app bundles (such as Makepad.app Runner and the apps it
/// spawns) with a soft limit of 256 while `rlim_max` is `RLIM_INFINITY`, so apps that hold
/// PoolV2 packs, Metal caches, fonts and sockets hit `EMFILE` immediately unless raised.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
fn raise_open_file_limit() {
    #[cfg(target_os = "macos")]
    type Rlim = u64;
    #[cfg(not(target_os = "macos"))]
    type Rlim = std::ffi::c_ulong;
    #[repr(C)]
    struct Rlimit { current: Rlim, max: Rlim }
    extern "C" {
        fn getrlimit(resource: std::ffi::c_int, limit: *mut Rlimit) -> std::ffi::c_int;
        fn setrlimit(resource: std::ffi::c_int, limit: *const Rlimit) -> std::ffi::c_int;
    }
    #[cfg(target_os = "macos")]
    const RLIMIT_NOFILE: std::ffi::c_int = 8;
    #[cfg(not(target_os = "macos"))]
    const RLIMIT_NOFILE: std::ffi::c_int = 7;

    let mut limit = Rlimit { current: 0, max: 0 };
    // SAFETY: `limit` is a valid writable `rlimit` struct for `getrlimit(RLIMIT_NOFILE, ...)`.
    if unsafe { getrlimit(RLIMIT_NOFILE, &mut limit) } != 0 { return; }

    #[cfg(target_os = "macos")]
    let target = {
        extern "C" {
            fn sysctlbyname(
                name: *const std::ffi::c_char,
                oldp: *mut std::ffi::c_void,
                oldlenp: *mut usize,
                newp: *mut std::ffi::c_void,
                newlen: usize,
            ) -> std::ffi::c_int;
        }
        let mut max_per_proc: std::ffi::c_int = 0;
        let mut len = std::mem::size_of::<std::ffi::c_int>();
        // SAFETY: `kern.maxfilesperproc` is NUL-terminated and `max_per_proc` matches `len`.
        let cap = if unsafe {
            sysctlbyname(
                c"kern.maxfilesperproc".as_ptr(),
                (&mut max_per_proc as *mut std::ffi::c_int).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } == 0 && max_per_proc > 0 {
            max_per_proc as Rlim
        } else {
            10240
        };
        limit.max.min(cap)
    };
    #[cfg(not(target_os = "macos"))]
    let target = limit.max;

    if limit.current >= target { return; }
    let raised = Rlimit { current: target, max: limit.max };
    // SAFETY: `raised` is a valid `rlimit` struct with `current <= max`.
    if unsafe { setrlimit(RLIMIT_NOFILE, &raised) } != 0 {
        #[cfg(target_os = "macos")]
        {
            let fallback = limit.max.min(10240);
            if fallback > limit.current && fallback < target {
                let low = Rlimit { current: fallback, max: limit.max };
                // SAFETY: `low` is a valid `rlimit` struct with `current <= max`.
                let _ = unsafe { setrlimit(RLIMIT_NOFILE, &low) };
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn raise_open_file_limit() {}
