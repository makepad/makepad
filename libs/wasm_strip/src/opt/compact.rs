//! Index compaction: structurally equal types become one, unused types go,
//! and types, defined globals and defined functions are numbered by how often
//! they are referenced. Within each LEB width, keep related code together
//! for the compressor (see `order`).

use super::dce::canonical_types;
use super::ir::*;
use super::remap::{for_each_const_expr, visit_indices, IndexKind, Remap};

pub fn run(module: &mut Module) {
    compact_types(module);
    order_globals(module);
    order_funcs(module);
}

#[derive(Default)]
struct Counts {
    types: Vec<usize>,
    funcs: Vec<usize>,
    globals: Vec<usize>,
}

fn count(module: &mut Module) -> Counts {
    let mut counts = Counts {
        types: vec![0; module.types.len()],
        funcs: vec![0; module.func_type_indices().len()],
        globals: vec![0; module.global_types().len()],
    };
    for import in &module.imports {
        if let ImportDesc::Func(ty) = import.desc {
            counts.types[ty as usize] += 1;
        }
    }
    let tally = |instr: &Instr, counts: &mut Counts| {
        visit_indices(instr, &mut |kind, index| match kind {
            IndexKind::Type => counts.types[index as usize] += 1,
            IndexKind::Func => counts.funcs[index as usize] += 1,
            IndexKind::Global => counts.globals[index as usize] += 1,
            _ => {}
        })
    };
    for func in &module.funcs {
        counts.types[func.ty as usize] += 1;
        for instr in &func.body {
            tally(instr, &mut counts);
        }
    }
    let mut exprs: Vec<Vec<Instr>> = Vec::new();
    for_each_const_expr(module, &mut |expr| exprs.push(expr.clone()));
    for expr in &exprs {
        for instr in expr {
            tally(instr, &mut counts);
        }
    }
    for elem in &module.elems {
        if let ElemItems::Funcs(funcs) = &elem.items {
            for func in funcs {
                counts.funcs[*func as usize] += 1;
            }
        }
    }
    for export in &module.exports {
        match export.kind {
            ExternKind::Func => counts.funcs[export.index as usize] += 1,
            ExternKind::Global => counts.globals[export.index as usize] += 1,
            _ => {}
        }
    }
    if let Some(start) = module.start {
        counts.funcs[start as usize] += 1;
    }
    counts
}

/// Merges structurally equal types and drops unused ones, most used first.
pub fn compact_types(module: &mut Module) {
    let canon = canonical_types(&module.types);
    // First fold duplicates onto their canonical index.
    let identity = canon.iter().enumerate().all(|(i, c)| *c == i as u32);
    if !identity {
        let mut next = 0u32;
        let mut new_of_canon = vec![u32::MAX; canon.len()];
        let mut map = vec![0u32; canon.len()];
        for (i, c) in canon.iter().enumerate() {
            if *c == i as u32 {
                new_of_canon[i] = next;
                next += 1;
            }
            map[i] = new_of_canon[*c as usize];
        }
        Remap {
            types: Some(map),
            ..Remap::default()
        }
        .apply(module);
    }
    let counts = count(module);
    let mut order: Vec<usize> = (0..module.types.len()).filter(|t| counts.types[*t] > 0).collect();
    order.sort_by(|a, b| counts.types[*b].cmp(&counts.types[*a]).then(a.cmp(b)));
    let mut map = vec![super::remap::GONE; module.types.len()];
    for (new, old) in order.iter().enumerate() {
        map[*old] = new as u32;
    }
    Remap {
        types: Some(map),
        ..Remap::default()
    }
    .apply(module);
}

fn order_globals(module: &mut Module) {
    let counts = count(module);
    let imported = module.num_imported(ExternKind::Global) as usize;
    let mut order: Vec<usize> = (imported..counts.globals.len()).collect();
    order.sort_by(|a, b| counts.globals[*b].cmp(&counts.globals[*a]).then(a.cmp(b)));
    // A global's initializer may only name globals before it (imported ones,
    // or earlier ones on engines that allow it): keep the order then.
    let names_globals = module
        .globals
        .iter()
        .any(|global| global.init.iter().any(|instr| matches!(instr, Instr::GlobalGet(_))));
    if names_globals {
        return;
    }
    let mut map: Vec<u32> = (0..imported as u32).collect();
    map.resize(counts.globals.len(), 0);
    for (i, old) in order.iter().enumerate() {
        map[*old] = (imported + i) as u32;
    }
    Remap {
        globals: Some(map),
        ..Remap::default()
    }
    .apply(module);
}

/// Allocate short indices by frequency even when the imports alone
/// exhaust the one-byte range. Preserve order within each width.
fn order_funcs(module: &mut Module) {
    let imported = module.num_imported_funcs() as usize;
    let total = imported + module.funcs.len();
    let bands = [1 << 7, 1 << 14, 1 << 21, 1 << 28];
    if !bands.iter().any(|&end| imported < end && end < total) {
        return;
    }
    let counts = count(module);
    let mut order: Vec<_> = (imported..total).collect();
    order.sort_unstable_by_key(|&f| (std::cmp::Reverse(counts.funcs[f]), f));
    let mut start = 0;
    for end in bands.into_iter().chain([total]) {
        let stop = end.min(total).saturating_sub(imported);
        order[start..stop].sort_unstable();
        start = stop;
    }
    let mut map: Vec<_> = (0..total as u32).collect();
    for (new, old) in order.into_iter().enumerate() {
        map[old] = (new + imported) as u32;
    }
    Remap {
        funcs: Some(map),
        ..Remap::default()
    }
    .apply(module);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frequent_calls_use_two_bytes_after_many_imports() {
        let mut m = Module {
            types: vec![FuncType::default()],
            imports: (0..128).map(|i| Import {
                module: "env".into(), name: format!("fn{i}"), desc: ImportDesc::Func(0),
            }).collect(),
            funcs: vec![Func { ty: 0, locals: vec![], body: vec![Instr::End] }; 16384 - 128 + 1],
            ..Default::default()
        };
        m.funcs[0].body = vec![Instr::Call(16384), Instr::Call(0), Instr::End];
        order_funcs(&mut m);
        assert_eq!(m.funcs[0].body, [Instr::Call(16383), Instr::Call(0), Instr::End]);
        validate_module(&m).unwrap();
    }
}
