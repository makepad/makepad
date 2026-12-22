//! A fresh host process owns the wasm32 address window for one link.
#![forbid(unsafe_code)]

use relax_compiler::wasm_export::static_aot::{compile_workspace_to_file, RootSpec, StaticWasmOptions};
use relax_runner::HelpLine::{Blank, Text, Usage};
use std::path::Path;

const USAGE: &str = "makepad wasm-aot OUTPUT PACKAGE [cargo flags] [--cfg NAME]";

pub const COMMAND: relax_runner::HostCommand = relax_runner::HostCommand {
    name: "wasm-aot",
    row: ("wasm-aot <output> <package>", "Compile a web app with Relax"),
    title: "build a linked wasm32 module for the Makepad web runtime",
    page: &[
        Blank, Usage(USAGE), Blank,
        Text("RELAX_WEB_THREADS=0 selects single-threaded memory. The default imports shared memory."),
        Text("RELAX_WASM_CACHE_DIR enables incremental compilation in that directory."),
    ],
    main,
};

fn main(args: &[String]) -> i32 {
    let [output, package, ..] = args else { eprintln!("{USAGE}"); return 2 };
    let threads = std::env::var_os("RELAX_WEB_THREADS").is_none_or(|v| v != "0");
    let cache_path = std::env::var_os("RELAX_WASM_CACHE_DIR").filter(|dir| !dir.is_empty()
        && package.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
        .map(|dir| Path::new(&dir).join(format!("{package}-{}.bin", if threads { "shared" } else { "single" })));
    let mut opts = StaticWasmOptions {
        roots: RootSpec {
            main: None, exports: false, all_crates: true, export_prefixes: vec!["wasm_".into()],
            symbols: vec!["wasm_create_app".into(), "wasm_process_msg".into()],
        },
        cache_path,
        no_location_detail: std::env::var_os("RELAX_WASM_NO_LOCATION_DETAIL").is_some(),
        ..Default::default()
    };
    if threads {
        opts.wasm.shared_max_pages = Some(65536);
        opts.wasm.import_memory = true;
    }
    if std::env::var_os("RELAX_WASM_PROGRESS").is_some() {
        use relax_compiler::run_state::{self, Event, Phase};
        use std::time::{Duration, Instant};

        println!("wasm-aot workspace");
        // This command owns the process. Forward counts only, never item names or diagnostics.
        run_state::set_observer(|event| {
            let Event::Progress { domain: None, phase, done, total, .. } = event else { return };
            match (phase, done, total) {
                (Phase::Parse, Some(done), Some(total)) => {
                    thread_local! { static LAST: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) }; }
                    // At most 20 lines a second; the last crate is always said.
                    if done == total || LAST.get().is_none_or(|at| at.elapsed() >= Duration::from_millis(50)) {
                        println!("wasm-aot crates {done} {total}");
                        LAST.set(Some(Instant::now()));
                    }
                }
                (Phase::Parse, ..) => println!("wasm-aot loading"),
                (Phase::Resolve, ..) => println!("wasm-aot resolve"),
                (Phase::Typecheck, ..) => println!("wasm-aot check"),
                (Phase::Link, ..) => println!("wasm-aot exports"),
                _ => {}
            }
        });
    }
    match compile_workspace_to_file(&args[1..], &opts, Path::new(output)) {
        Ok(stats) => {
            println!("Relax Wasm: {} bytes, {} functions, {} reused", stats.total, stats.fn_sizes.len(), stats.cached_functions);
            0
        }
        Err(e) => { eprintln!("makepad wasm-aot: {e}"); 1 }
    }
}
