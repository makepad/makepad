#![forbid(unsafe_code)]
//! Produce an installer's code pool and CodeDB from trusted source packs and a
//! resident JIT image. Only host build dependencies run here. Target code stays
//! unlinked.
mod front;
mod snapshot;
mod sources;

use dho900_img::flags::Flags;
use makepad_os_core::jit_prewarm::find_prewarm_app;
use relax_compiler::jit::cache_target::MakepadOsTarget;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const USAGE: &str = "jit-prewarm --jit-elf FILE --app dso|wm|dso-wm|dso-wm-browser --target aarch64-linux-llsc|aarch64-linux-lse|x86_64-linux
  --git-pack FILE [--commercial-pack FILE] [--apps-pack FILE] --std-bundle FILE --out FILE [--out-codedb FILE]
  [--out-slabs FILE]
  [--strict] [--cache-dir DIR]
  [--startup-cohort FILE|DIR] [--export-cohort FILE|DIR]

Write the apps' code as one MKPPOOL3 archive to --out, and optionally their
CodeDBs as an MKPBDL01 bundle to --out-codedb. Host build scripts and proc
macros may run.
--out-slabs writes the archive's apps prelinked, as an MKPBDL01 bundle to install
beside it. An app that cannot be prelinked is left out, and links as it launches;
with none, no file is written.
--app dso-wm publishes the scope (the boot app) and the WM, without WM child apps,
in one generation. --app dso-wm-browser adds the Browser the WM launches.
--strict refuses any unportable slots, any app without a pool build and a startup
cohort a fifth of whose functions this build no longer has.
Use --cache-dir DIR to keep the producer cache across builds.
--startup-cohort takes a device RLXCOHO2 file or a text list in execution order,
one name or 64-digit hex digest per line. A file applies to the primary app.
A directory selects each app's <app>.order, <app>.txt or device <hash>.order.
Without it, --cache-dir DIR/<target>/startup supplies them when present
(dho900-img export-cohort fills it from a reference boot).
--export-cohort writes the published startup functions as RLXCOHO2 (hex for
.txt) for the primary app, or <app>.order per app in an existing directory.";

struct Job<'a> {
    target: MakepadOsTarget,
    app: &'a str,
    base: &'a str,
    commercial: Option<&'a str>,
    apps: Option<&'a str>,
    out: &'a Path,
    out_codedb: Option<&'a Path>,
    out_slabs: Option<&'a Path>,
    cache_dir: Option<&'a Path>,
    startup_cohort: Option<&'a Path>,
    export_cohort: Option<&'a Path>,
    inputs: snapshot::Inputs<'a>,
}

fn parse(words: &[String]) -> Result<Job<'_>, String> {
    let flags = Flags::parse(words, &[
        "--target", "--app", "--git-pack", "--commercial-pack", "--apps-pack", "--cache-dir", "--out", "--out-codedb", "--out-slabs",
        "--jit-elf", "--std-bundle", "--startup-cohort", "--export-cohort",
    ], &["--strict"])?;
    let tag = flags.require("--target")?;
    use MakepadOsTarget::*;
    let target = [Arm64Llsc, Arm64Lse, X86_64].into_iter().find(|t| t.tag() == tag)
        .ok_or_else(|| format!("unknown MakepadOS target {tag:?}"))?;
    let app = flags.require("--app")?;
    if app.trim().is_empty() { return Err("missing app id".into()); }
    let (name, beside): (_, &'static [&'static str]) = match app {
        "dso-wm" => ("dso", &["wm"]),
        "dso-wm-browser" => ("dso", &["wm", "browser"]),
        _ => (app, &[]),
    };
    let spec = find_prewarm_app(name).filter(|s| matches!(s.app_id, "makepad-wm" | "makepad-dso"))
        .ok_or("an install requires --app wm, dso, dso-wm or dso-wm-browser")?;
    let out = Path::new(flags.require("--out")?);
    let out_codedb = flags.get("--out-codedb").map(Path::new);
    if out_codedb == Some(out) { return Err("--out and --out-codedb require separate files".into()); }
    let out_slabs = flags.get("--out-slabs").map(Path::new);
    if out_slabs.is_some_and(|p| p == out || Some(p) == out_codedb) { return Err("--out-slabs requires a separate file".into()); }
    let export_cohort = flags.get("--export-cohort").map(Path::new);
    if export_cohort.is_some_and(|p| p == out || [out_codedb, out_slabs].contains(&Some(p))) {
        return Err("--export-cohort requires a separate file".into());
    }
    Ok(Job {
        target,
        app: spec.app_id,
        base: flags.require("--git-pack")?,
        commercial: flags.get("--commercial-pack"),
        apps: flags.get("--apps-pack"),
        out, out_codedb, out_slabs,
        cache_dir: flags.get("--cache-dir").map(Path::new),
        startup_cohort: flags.get("--startup-cohort").map(Path::new),
        export_cohort,
        inputs: snapshot::Inputs {
            app: spec, elf: flags.require("--jit-elf")?, std: flags.require("--std-bundle")?, strict: flags.get("--strict").is_some(), beside,
        },
    })
}

// Keep the front and code stores separate from the user's cache. The temporary
// outputs each live on their destination filesystem for atomic rename.
struct Scratch(PathBuf);

impl Scratch {
    fn new(parent: &Path) -> Result<Self, String> {
        Self::named(parent, "pool")
    }

    fn named(parent: &Path, label: &str) -> Result<Self, String> {
        let path = parent.join(format!(".jit-prewarm-{label}-{}", std::process::id()));
        let mut dir = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
        dir.create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            eprintln!("jit-prewarm could not remove {} ({e})", self.0.display());
        }
    }
}

fn output(path: &Path) -> Result<PathBuf, String> {
    let path = std::path::absolute(path).map_err(|e| e.to_string())?;
    let parent = path.parent().ok_or("missing output filename")?.canonicalize().map_err(|e| e.to_string())?;
    Ok(parent.join(path.file_name().ok_or("missing output filename")?))
}

fn run(job: Job<'_>) -> Result<(), String> {
    let out = output(job.out)?;
    let codedb = job.out_codedb.map(output).transpose()?;
    if codedb.as_ref() == Some(&out) { return Err("--out and --out-codedb require separate files".into()); }
    let slabs = job.out_slabs.map(output).transpose()?;
    if slabs.as_ref().is_some_and(|p| *p == out || Some(p) == codedb.as_ref()) { return Err("--out-slabs requires a separate file".into()); }
    let scratch = Scratch::new(out.parent().unwrap())?;
    let db_scratch = codedb.as_ref().map(|p| Scratch::named(p.parent().unwrap(), "codedb")).transpose()?;
    let slabs_scratch = slabs.as_ref().map(|p| Scratch::named(p.parent().unwrap(), "slabs")).transpose()?;
    // Keep host tool discovery for build scripts, but prevent a target
    // env! or option_env! miss from consulting the producer's CARGO.
    // This is the single-threaded installer, before Relax starts workers.
    let _ = relax_compiler::dirs::cargo_exe();
    std::env::remove_var("CARGO");
    std::env::set_var("RELAX_STD", "/std");
    std::env::set_var("RELAX_WORKSPACE", "/src");
    let cache_dir = match job.cache_dir {
        Some(dir) => std::path::absolute(dir).map_err(|e| e.to_string())?.join(job.target.tag()),
        None => scratch.0.clone(),
    };
    std::env::set_var("RELAX_CACHE_DIR", cache_dir.join("front"));
    let mut session = relax_compiler::session_from_env(&[])?;
    let settings = Arc::get_mut(&mut session).ok_or("shared Relax session before configuration")?;
    // Keep host thread and sandbox initialization, but don't inherit ambient
    // codegen overrides for a sealed boot with the resident image's settings.
    settings.options = Default::default();
    settings.options.tier1 = true;
    job.target.configure(&mut settings.options);
    settings.options.live = false;
    relax_compiler::lexer::register_raw_body(&["script_mod"]);
    relax_compiler::pmhost::install();
    let tmp = scratch.0.join("pool.v3");
    let db_tmp = db_scratch.as_ref().map(|s| s.0.join("codedb.bundle"));
    let summary = snapshot::emit(&job, &session, &cache_dir, &scratch.0, &tmp, db_tmp.as_deref(), slabs_scratch.as_ref().map(|s| s.0.as_path()))?;
    let size = fs::metadata(&tmp).map_err(|e| e.to_string())?.len();
    if let (Some(tmp), Some(dest)) = (db_tmp, codedb) {
        fs::rename(tmp, &dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        println!("MKPBDL01 CodeDB  {}", dest.display());
    }
    if let (Some(scratch), Some(dest)) = (slabs_scratch, slabs) {
        let tmp = scratch.0.join(snapshot::SLABS_BUNDLE);
        if tmp.is_file() {
            fs::rename(tmp, &dest).map_err(|e| format!("{}: {e}", dest.display()))?;
            println!("MKPBDL01 slabs  {}", dest.display());
        } else if let Err(e) = fs::remove_file(&dest) {
            // (an earlier run's are of another archive)
            if e.kind() != std::io::ErrorKind::NotFound { return Err(format!("{}: {e}", dest.display())); }
        }
    }
    fs::rename(tmp, &out).map_err(|e| format!("{}: {e}", out.display()))?;
    println!("{} {}  {summary}  {} bytes  {}", job.app, job.target.tag(), size, job.out.display());
    Ok(())
}

// Relax launches kept host build scripts through this binary, then uses it
// as their Cargo metadata and rustc probe helper. Delegate only those roles.
// The native macro set and the pure macro crates are the resident's
// (os/relax_host/src/provided_host.rs): the producer expands as the receiver does.
static SCRIPT_HOST: relax_runner::Host = relax_runner::Host {
    compile_time_code: relax_compiler::sandbox::Policy::Sandboxed,
    native_sets: &[&makepad_run_native_macros::SET],
    raw_body_macros: &["script_mod"],
    pure_macro_crates: &["makepad_shader_derive", "makepad_solidsync_serde", "makepad_solidsync_thiserror"],
    package: env!("CARGO_PKG_NAME"),
    manifest: concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
    ..relax_runner::BARE
};
relax_runner::linked_host!(SCRIPT_HOST);

fn script_child(words: &[String]) -> bool {
    if std::env::var("RELAX_BUILD_SCRIPT").as_deref() != Ok("1")
        || !std::env::var("RELAX_SCRIPT_DEPTH").is_ok_and(|s| s.parse::<u32>().is_ok_and(|n| n > 0))
    {
        return false;
    }
    match std::env::var("RELAX_AS_RUSTC").as_deref() {
        Ok("build-script") => matches!(words,
            [run, quiet, silent, dir, _, units, _, name] if run == "run" && quiet == "--quiet"
                && silent == "--silent" && dir == "--run-dir" && units == "--units" && name == "build-script-build"),
        Ok("rustc,cargo") => words.first().is_some_and(|s| s == "metadata" || s.starts_with('-')),
        _ => false,
    }
}

fn main() -> std::process::ExitCode {
    let words: Vec<String> = std::env::args().skip(1).collect();
    if script_child(&words) {
        relax_runner::main(&SCRIPT_HOST);
        return std::process::ExitCode::SUCCESS;
    }
    if words == ["--help"] {
        println!("{USAGE}");
        return std::process::ExitCode::SUCCESS;
    }
    match parse(&words).and_then(run) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("jit-prewarm: {e}\n{USAGE}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn producer_registers_resident_derives() {
        use relax_runner::relax_native_macros::{sets, BASE};
        let mut host = sets().iter().copied().filter(|s| !std::ptr::eq(*s, &BASE));
        assert!(std::ptr::eq(host.next().unwrap(), &makepad_run_native_macros::SET));
        assert!(host.next().is_none());
    }

    #[test]
    fn installer_arguments_select_the_boot_program() {
        let words = |s: &str| s.split_whitespace().map(str::to_string).collect::<Vec<_>>();
        let args = "--target x86_64-linux --app wm --strict --jit-elf elf --git-pack base --std-bundle std --out cache";
        let inputs = words(args);
        let job = parse(&inputs).unwrap();
        assert_eq!(job.target, MakepadOsTarget::X86_64);
        assert_eq!(job.app, "makepad-wm");
        assert_eq!(job.inputs.app.package_name, "makepad-app-wm");
        assert!(job.inputs.strict);
        assert!(job.inputs.beside.is_empty());
        assert!(job.out_codedb.is_none() && job.out_slabs.is_none());
        assert!(job.startup_cohort.is_none());
        assert!(job.export_cohort.is_none());
        assert!(job.apps.is_none());
        let both = words(&format!("{args} --apps-pack shell --out-codedb db --out-slabs slabs --startup-cohort observed --export-cohort selected"));
        let job = parse(&both).unwrap();
        assert_eq!(job.apps, Some("shell"));
        assert_eq!(job.out_codedb, Some(Path::new("db")));
        assert_eq!(job.out_slabs, Some(Path::new("slabs")));
        assert_eq!(job.startup_cohort, Some(Path::new("observed")));
        assert_eq!(job.export_cohort, Some(Path::new("selected")));
        let dso = words(&format!("{} --commercial-pack apps",
            args.replace("x86_64-linux", "aarch64-linux-lse").replace("wm --strict", "dso")));
        let job = parse(&dso).unwrap();
        assert_eq!(job.commercial, Some("apps"));
        assert_eq!(job.inputs.app.package_name, "makepad-dso");
        assert!(!job.inputs.strict);
        assert!(job.inputs.beside.is_empty());
        for (app, beside) in [("dso-wm", &["wm"][..]), ("dso-wm-browser", &["wm", "browser"])] {
            let several = words(&format!("{} --commercial-pack apps",
                args.replace("x86_64-linux", "aarch64-linux-llsc").replace("wm --strict", app)));
            let job = parse(&several).unwrap();
            assert_eq!(job.app, "makepad-dso");
            assert_eq!(job.inputs.app.package_name, "makepad-dso");
            assert_eq!(job.inputs.beside, beside);
        }
        for bad in [format!("{args} --out-codedb cache"), format!("{args} --out-slabs cache"), format!("{args} --out-codedb db --out-slabs db"),
            format!("{args} --out-slabs s --export-cohort s"), format!("{args} --out-archive archive"), format!("{args} --qualification receipt"), args.replace("wm", "unknown"), args.replace("wm", "wm-dso"), args.replace("--jit-elf elf", ""),
            args.replace("--std-bundle std", ""), args.replace("--out", "--out-seed"), format!("{args} --export-cohort cache"),
            format!("{args} --out-codedb db --export-cohort db"), format!("{args} --export-cohort"),
            args.replace("x86_64-linux", "x86_64"), format!("{args} -- makepad-app-wm"), format!("{args} --strict"),
            format!("{args} --max-snap-boot-mib 56"), format!("{args} --reachable"), format!("{args} --lz4")] {
            assert!(parse(&words(&bad)).is_err(), "{bad}");
        }
    }
}
