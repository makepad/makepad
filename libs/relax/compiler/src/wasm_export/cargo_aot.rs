//! Load the Cargo graph once. Its check session already owns the target unit,
//! including the fixed wasm32 address window and the expanded proc macros.
#![forbid(unsafe_code)]

use super::static_aot::{configure, link, roots, write_output, StaticWasmOptions};
use relax_backend::wasm;
use std::path::Path;
use std::sync::Arc;

/// `args` starts with the package name, followed by Cargo feature, binary
/// and cfg options as accepted by `makepad check`. Use a fresh process for wasm32.
pub fn compile_workspace(args: &[String], opts: &StaticWasmOptions) -> Result<wasm::Output, String> {
    if args.first().is_none_or(|s| s.is_empty() || s.starts_with('-')) {
        return Err("expected a Cargo package name before the build flags".into());
    }
    let mut session = crate::session_from_env(&[])?;
    configure(Arc::get_mut(&mut session).ok_or("shared compiler session")?, opts)?;
    // A one-shot link needs neither editable source copies nor a second
    // macro expansion to prime the resident editor's reload history.
    let loaded = crate::run::load_check_session_for(&session, args, crate::run::CheckSession::Inspect)?;
    // serve::Session's Drop retires a native-sized reservation. The wasm32
    // window includes slots in that range and lives until the driver exits.
    let mut loaded = std::mem::ManuallyDrop::new(loaded);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let root = loaded.root;
        let mut errors: Vec<_> = loaded.front.values().chain(loaded.items.values()).flatten()
            .filter(|d| d.severity == crate::diag::Severity::Error)
            .map(|d| format!("{}:{}: {}", d.file, d.line, d.message)).collect();
        let unit = &mut *loaded.unit;
        // the program's `#[global_allocator]` is the one the root links (an auxiliary unit
        // finds none on its own)
        unit.aot_root_crate = Some(root);
        errors.extend(unit.prog.errors.iter().chain(&unit.tcx.errors).cloned());
        if !errors.is_empty() {
            errors.sort();
            errors.dedup();
            return Err(errors.join("\n"));
        }
        if !unit.prog.global_asms.is_empty() { return Err("global assembly has no wasm form".into()); }
        crate::owner::call(crate::owner::Class::Program, || {
            if unit.prog.crates[root as usize].cfg.holds("target_feature=simd128") {
                super::static_aot::extend_core(unit)?;
            }
            let exports = roots(&unit.prog, &unit.tcx, root, &opts.roots)?;
            link(unit, exports, opts)
        })
    }));
    if opts.memory64 { drop(std::mem::ManuallyDrop::into_inner(loaded)); }
    result.unwrap_or_else(|p| {
        let reason = p.downcast_ref::<String>().map(String::as_str)
            .or_else(|| p.downcast_ref::<&str>().copied()).unwrap_or("compiler query unwound");
        Err(format!("Wasm AOT compilation failed: {reason}"))
    })
}

pub fn compile_workspace_to_file(args: &[String], opts: &StaticWasmOptions, dest: &Path) -> Result<wasm::Stats, String> {
    write_output(compile_workspace(args, opts)?, dest)
}
