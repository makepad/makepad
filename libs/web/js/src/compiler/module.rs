use super::*;
use crate::module::{ImportEntry, IndirectExport, ModuleId, ModuleRecord, ModuleSlotKind, ModuleStatus};
use std::collections::HashSet;

/// Slots are assigned before compiling any body so hoisted closures can capture
/// their eventual imports, including imports through a cycle.
pub(crate) fn compile_module(
    parsed: ParsedModule, id: ModuleId, url: Rc<str>, atoms: &AtomTable, heap: &mut GcHeap,
) -> CResult<ModuleRecord> {
    let ParsedModule { ast, root, requests, request_types, request_attributes, request_phases, imports, exports } = parsed;
    let node = ast.func(root);
    let (_, body, var_names) = node.parsed();
    let mut bindings = Vec::new();
    let mut slot_kinds = Vec::new();
    let mut slots = HashMap::<Atom, u16>::new();
    let error = |message| ParseError { message, line: 1 };
    let mut add = |name, binding, kind| {
        if matches!(name, Atom::ARGUMENTS | Atom::EVAL | Atom::AWAIT | Atom::YIELD)
            || matches!(&*atoms.to_rc(name), "implements" | "interface" | "package" | "private" | "protected" | "public" | "static") {
            return Err(error(format!("Invalid module binding '{}'", atoms.to_rc(name))));
        }
        if let Some(&slot) = slots.get(&name) {
            if kind == ModuleSlotKind::Var && slot_kinds[slot as usize] == kind { return Ok(slot); }
            return Err(error(format!("Identifier '{}' has already been declared", atoms.to_rc(name))));
        }
        let slot = u16::try_from(bindings.len()).map_err(|_| error("Too many module bindings".into()))?;
        slots.insert(name, slot);
        bindings.push((name, binding));
        slot_kinds.push(kind);
        Ok(slot)
    };
    let mut import_entries = Vec::new();
    for spec in imports {
        let slot = add(spec.local, BindingKind::Const, ModuleSlotKind::Import)?;
        import_entries.push(ImportEntry { module_req: spec.request, import_name: spec.name, local_name: spec.local, slot });
    }
    for &name in var_names { add(name, BindingKind::Var, ModuleSlotKind::Var)?; }
    for (name, kind) in lexical_decls(&ast, body) {
        add(name, kind, if kind == BindingKind::Function { ModuleSlotKind::HoistedFn } else { ModuleSlotKind::Lexical })?;
    }
    for &stmt in body {
        match ast.stmt(stmt) {
            Stmt::ExportDefault(_) => { add(Atom::STAR_DEFAULT, BindingKind::Const, ModuleSlotKind::Lexical)?; }
            Stmt::FuncDecl(f) if ast.func(*f).name.is_none() => {
                add(Atom::STAR_DEFAULT, BindingKind::Function, ModuleSlotKind::HoistedFn)?;
            }
            _ => {}
        }
    }
    let mut exported = HashSet::new();
    let mut local_exports = Vec::new();
    let mut indirect_exports = Vec::new();
    let mut star_exports = Vec::new();
    for export in exports {
        let name = match export {
            ExportSpec::Star(req) => { star_exports.push(req); continue; }
            ExportSpec::Local { name, local } => {
                let &slot = slots.get(&local).ok_or_else(|| error(format!("Undefined local export '{}'", atoms.to_rc(local))))?;
                if let Some(entry) = import_entries.get(slot as usize) {
                    indirect_exports.push(IndirectExport { export_name: name, module_req: entry.module_req, import_name: entry.import_name });
                } else {
                    local_exports.push((name, slot));
                }
                name
            }
            ExportSpec::Indirect { name, import, request } => {
                indirect_exports.push(IndirectExport { export_name: name, module_req: request, import_name: import });
                name
            }
        };
        if !exported.insert(name) { return Err(error(format!("Duplicate export '{}'", atoms.to_rc(name)))); }
    }
    let source_name = heap.alloc_string(url.clone());
    let (body_func, hoisted_fns) = compile_body(&ast, root, atoms, heap, source_name, CompileMode::Module(id, &bindings))?;
    Ok(ModuleRecord {
        id, url, status: ModuleStatus::Unlinked, resolved_deps: vec![None; requests.len()], requests, request_types, request_attributes, request_phases, default_value: None, module_source: None, is_synthetic: false,
        slot_kinds, import_entries, local_exports, indirect_exports, star_exports, hoisted_fns, body_func,
        has_tla: node.is_async, async_eval: false, async_eval_order: 0, upvalues: Vec::new(), namespace: None, deferred_namespace: None,
        import_meta: None, dfs_index: 0, dfs_ancestor_index: 0, cycle_root: None, pending_async_deps: 0,
        async_parents: Vec::new(), top_level_cap: None, eval_error: None,
    })
}
