//! Byte-array link sections are package metadata, independent of the runtime call graph.
#![forbid(unsafe_code)]

use super::{Module, SymKind, Unit};
use crate::program::{DefId, DefKind};
use crate::tcx::TypingEnv;
use crate::types::TyKind;

pub(super) fn emit(u: &Unit, module: &mut Module<'_>) -> Result<(), String> {
    // Collect before evaluation, which can load more definitions. The native
    // section planner groups by object format and does not apply to Wasm.
    let mut members = Vec::new();
    for (i, def) in u.prog.defs.iter().enumerate() {
        let d = DefId(i as u32);
        if def.kind != DefKind::Static || !u.prog.is_live_def(d) || u.prog.crates[def.krate as usize].proc_macro {
            continue;
        }
        let file = &u.prog.files[def.file as usize];
        for attr in file.ast.list(file.ast.item(def.item).attrs) {
            let (mut lo, hi) = (attr.toks.lo, attr.toks.hi);
            if lo + 1 < hi && file.tok_text(lo) == "unsafe" && file.tok_text(lo + 1) == "(" { lo += 2; }
            if lo + 2 >= hi || file.tok_text(lo) != "link_section" || file.tok_text(lo + 1) != "=" { continue; }
            let name = crate::lit::unescape_str(file.tok_text(lo + 2));
            if name.starts_with("makepad.") { members.push((d, name)); }
            break;
        }
    }
    for (d, name) in members {
        let error = |why: &str| format!("{}: Wasm custom section {name:?}: {why}", u.prog.def_path(d));
        let ty = u.tcx.const_ty(&u.prog, d).ok_or_else(|| error("missing static type"))?;
        let ty = u.tcx.normalize_erasing_regions(&u.prog, TypingEnv::fully_monomorphized(&u.prog), ty);
        let tys = &u.tcx.tys;
        // A reference or slice would serialize the evaluator's address.
        let len = match tys.kind(ty) {
            TyKind::Array(elem, n) if *elem == tys.u8_ => n.try_to_target_usize(tys)
                .and_then(|len| usize::try_from(len).ok()).ok_or_else(|| error("unresolved byte count"))?,
            _ => return Err(error("expected a [u8; N] static")),
        };
        let addr = u.static_addr_shared(d);
        if addr == 0 { return Err(error("static initializer failed")); }
        let sym = u.syms.intern(SymKind::Static(d), addr);
        // Use the initializer snapshot even after a trace. Zero-sized statics
        // reserve one byte of storage but contribute none to the section.
        let images = u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = images.get(&sym.id).and_then(|b| b.get(..len)).ok_or_else(|| error("missing static initializer bytes"))?;
        module.add_custom_section(&name, bytes)?;
    }
    Ok(())
}
