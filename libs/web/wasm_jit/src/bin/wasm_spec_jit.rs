#![forbid(unsafe_code)]
use makepad_web_wasm::wast::{run_script, run_script_with_jit, Status};
use makepad_web_wasm_jit::RelaxWasmJit;
use std::{
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

fn collect(path: &Path, paths: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            collect(&entry.path(), paths)?;
        } else if entry.path().extension().is_some_and(|ext| ext == "wast") {
            paths.push(entry.path());
        }
    }
    Ok(())
}

fn main() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let root = match args.next() {
        Some(flag) if flag == "--root" => PathBuf::from(args.next().ok_or("--root requires a directory")?),
        None => PathBuf::from("local/conformance/wasm-spec/test/core"),
        Some(_) => return Err("usage: wasm-spec-jit [--root DIRECTORY]".into()),
    };
    if args.next().is_some() {
        return Err("unexpected argument".into());
    }
    let mut paths = Vec::new();
    collect(&root, &mut paths)?;
    paths.sort();
    if paths.len() != 260 {
        return Err(format!("expected 260 .wast files, found {}", paths.len()).into());
    }
    let jit = Arc::new(RelaxWasmJit::new());
    let (mut checks, mut passes, mut diffs, mut directives) = (0, 0, 0, 0);
    let mut failures = 0;
    for path in &paths {
        let src = fs::read(path)?;
        let a = run_script(&src);
        let b = run_script_with_jit(&src, Some(jit.clone()));
        if a.fatal.is_some() || b.fatal.is_some() || a.checks.len() != b.checks.len() {
            eprintln!(
                "{}: fatal {:?} / {:?}, check counts {} / {}",
                path.display(),
                a.fatal,
                b.fatal,
                a.checks.len(),
                b.checks.len()
            );
            diffs += 1;
        }
        for (x, y) in a.checks.iter().zip(&b.checks) {
            if x.line != y.line
                || x.kind != y.kind
                || x.status != y.status
                || x.reason != y.reason
                || x.detail != y.detail
                || x.features != y.features
            {
                eprintln!("{}:{} {}: interpreter {:?}, JIT {:?}", path.display(), x.line, x.kind, x, y);
                diffs += 1;
            }
        }
        failures += a.checks.iter().filter(|c| c.status == Status::Fail).count();
        checks += a.checks.len();
        directives += a.checks.iter().filter(|c| c.kind == "directive").count();
        passes += a.checks.iter().filter(|c| c.status == Status::Pass).count();
        println!("{}  {} checks  {} differences so far", path.strip_prefix(&root)?.display(), a.checks.len(), diffs);
    }
    let s = jit.stats();
    println!("{} files, {passes}/{checks} interpreter passes, {diffs} differences", paths.len());
    println!(
        "compiled_funcs={} declined_funcs={} jit_calls={} interpreter_fallbacks={}",
        s.compiled_funcs, s.declined_funcs, s.jit_calls, s.interpreter_fallbacks
    );
    // The full corpus has 65,452 checks. Successful registrations emit no directives.
    let baseline_ok = paths.len() == 260 && passes == 65_452 && passes == checks && failures == 0 && directives == 0;
    Ok(if diffs == 0 && baseline_ok && s.compiled_funcs > 0 && s.jit_calls > 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
