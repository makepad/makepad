//! A wasm32 program owns its address window until process exit.
#![forbid(unsafe_code)]

use relax_compiler::wasm_export::static_aot::{compile_workspace_to_file, RootSpec, StaticWasmOptions};
use std::path::Path;

fn compile(output: &Path, args: &[String]) -> Result<(), String> {
    // RELAX_WEB_THREADS=0: the single-thread profile; otherwise threads (`target_feature =
    // "atomics"`) on the web runtime's imported shared memory, as rustc's threaded build
    let threads = std::env::var_os("RELAX_WEB_THREADS").is_none_or(|v| v != "0");
    std::env::set_var("RELAX_CHECK_TARGET", "wasm32-unknown-unknown");
    std::env::set_var("RELAX_WEB_THREADS", if threads { "1" } else { "0" });
    std::env::remove_var("RELAX_WASM_EXPORT");
    relax_runner::init_embedded(&std::env::current_exe().map_err(|e| e.to_string())?, &makepad_run::HOST);
    // Keep distinct entries for the two memory profiles. The package
    // selects a working set only, never the validity of a cached body.
    let cache_dir = std::env::var_os("RELAX_WASM_CACHE_DIR").map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(std::path::PathBuf::from)
            .unwrap_or_else(|| "target".into()).join("relax-wasm"));
    let cache_path = args.first().filter(|name| !cache_dir.as_os_str().is_empty()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
        .map(|name| cache_dir.join(format!("{name}-{}.bin", if threads { "shared" } else { "single" })));
    let mut opts = StaticWasmOptions {
        cache_path,
        roots: RootSpec {
            main: None, exports: false, all_crates: true, export_prefixes: vec!["wasm_".into()],
            symbols: vec!["wasm_create_app".into(), "wasm_process_msg".into()],
        },
        splash_record: std::env::var_os("RELAX_WASM_EXPORT_SPLASH").map(Into::into),
        no_location_detail: std::env::var_os("RELAX_WASM_NO_LOCATION_DETAIL").is_some(),
        ..Default::default()
    };
    opts.wasm.names = std::env::var_os("RELAX_WASM_NAMES").is_some();
    if threads {
        opts.wasm.shared_max_pages = Some(65536);
        opts.wasm.import_memory = true;
    }
    let stats = compile_workspace_to_file(args, &opts, output)?;
    if std::env::var_os("RELAX_WASM_TIMES").is_some() {
        eprintln!("wasm reused {} function bodies", stats.cached_functions);
    }
    println!("Relax Wasm: {} bytes, {} functions", stats.total, stats.fn_sizes.len());
    Ok(())
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().is_none_or(|a| a != "compile") {
        // Relax re-executes its loader for build scripts and compiler queries.
        return relax_runner::main(&makepad_run::HOST);
    }
    let [_, output, args @ ..] = args.as_slice() else {
        eprintln!("usage: relax-wasm-aot compile OUTPUT PACKAGE [cargo flags] [--cfg NAME]");
        std::process::exit(2);
    };
    if let Err(e) = compile(Path::new(output), args) {
        eprintln!("relax-wasm-aot: {e}");
        std::process::exit(1);
    }
}
