//! Identical code folding for the image: functions with the same code, the same frames and equal
//! callees are placed once, before anything has an address.
#![forbid(unsafe_code)]

use super::linker;
use crate::code_classes::classes;
use relax_backend::{asm, rir};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Places equal constants once: an anonymous one (`.Ldata.*`) has no address the program may compare,
/// and goes for a static or another of its kind. Its name leads to the one that stays, so that
/// functions which differ in it alone are equal too.
fn share_constants(inputs: &mut linker::Inputs) {
    let linker::Inputs { objects, rir_symbols, .. } = inputs;
    let anonymous = |o: &asm::Output| o.defs[0].name.starts_with(".Ldata.");
    // a constant's bytes and the pointers in them
    fn constant(o: &asm::Output) -> Option<(&[u8], Vec<(u32, &str, i64)>)> {
        let ([s], [d]) = (o.sections.as_slice(), o.defs.as_slice()) else { return None };
        if !d.global || d.offset != 0 || ![".rodata", ".data.rel.ro"].contains(&s.name.as_str()) { return None; }
        let pointers = o.fixups.iter().map(|f| match &f.target {
            asm::Value::Sym(asm::SymRef::Name(name), addend) if f.kind == asm::FixKind::Abs64 => Some((f.at, name.as_str(), *addend)),
            _ => None,
        }).collect::<Option<_>>()?;
        Some((s.bytes.as_slice(), pointers))
    }
    // equal pointers make the constants that hold them equal
    loop {
        let mut first: HashMap<_, usize> = HashMap::new();
        let mut same = Vec::new();
        for unnamed in [false, true] {
            for (i, key) in objects.iter().enumerate().filter_map(|(i, o)| Some((i, constant(o)?))).filter(|&(i, _)| anonymous(&objects[i]) == unnamed) {
                let to = *first.entry(key).or_insert(i);
                if unnamed && to != i { same.push((i, to)); }
            }
        }
        if same.is_empty() { return; }
        let mut gone: HashMap<String, String> = HashMap::new();
        for &(i, to) in &same {
            let align = objects[i].sections[0].align;
            let kept = &mut objects[to].sections[0];
            kept.align = kept.align.max(align);
            gone.insert(objects[i].defs[0].name.clone(), objects[to].defs[0].name.clone());
        }
        objects.retain(|o| !o.defs.first().is_some_and(|d| gone.contains_key(&d.name)));
        let fixed = objects.iter_mut().flat_map(|o| &mut o.fixups).filter_map(|f| match &mut f.target {
            asm::Value::Sym(asm::SymRef::Name(name), _) => Some(name),
            _ => None,
        });
        for name in fixed.chain(rir_symbols.values_mut()) {
            if let Some(to) = gone.get(name.as_str()) { name.clone_from(to); }
        }
    }
}

/// Takes the functions out of `inputs` that another one stands for, with their frames, and leads
/// their slots to it. Returns the name that stands for each one taken out.
///
/// A function whose address the image holds keeps its own, as pointers to it can be compared. It
/// may stand for others. `Inputs::drop_glue` has addresses nothing compares.
pub(crate) fn fold(inputs: &mut linker::Inputs, entry: &str) -> BTreeMap<String, String> {
    share_constants(inputs);
    let linker::Inputs { objects, functions, slots, rir_symbols, unwind, drop_glue, .. } = inputs;
    let at: HashMap<&str, usize> = functions.iter().enumerate().map(|(i, f)| (f.0.as_str(), i)).collect();
    if at.len() != functions.len() { return BTreeMap::new(); } // (the link names the symbol defined twice)
    let name_of = |target: rir::Reloc| match target {
        rir::Reloc::Sym(s) => rir_symbols.get(&s.id),
        rir::Reloc::Slot(id) | rir::Reloc::Thunk(id) | rir::Reloc::Call(id) | rir::Reloc::Body(id) => slots.get(&id),
        _ => None,
    };
    // what a branch reaches, without observing its address
    let callee = |r: &rir::RelocAt| match (r.kind, r.target) {
        (rir::RelocKind::A64Branch26 | rir::RelocKind::X64Branch32, t @ (rir::Reloc::Thunk(_) | rir::Reloc::Call(_))) => name_of(t),
        (rir::RelocKind::A64Branch26 | rir::RelocKind::X64Branch32, t @ rir::Reloc::Sym(s)) if s.off == 0 => name_of(t),
        _ => None,
    };
    let mut observed: HashSet<&str> = objects.iter().flat_map(|o| &o.fixups).filter_map(|f| match &f.target {
        asm::Value::Sym(asm::SymRef::Name(name), _) => Some(name.as_str()),
        _ => None,
    }).collect();
    observed.insert(entry);
    for r in functions.iter().flat_map(|f| &f.2.relocs).filter(|r| callee(r).is_none()) {
        observed.extend(name_of(r.target).map(String::as_str));
    }
    let mut frames: Vec<Vec<_>> = vec![Vec::new(); functions.len()];
    for (name, frame) in unwind.iter() {
        if let Some(&i) = at.get(name.as_str()) { frames[i].push(frame); }
    }
    let keys = functions.iter().zip(&frames).map(|((_, section, o), frames)| {
        // (a shared constant has several symbols and one name)
        let target = |r: &rir::RelocAt| match r.target {
            rir::Reloc::Sym(s) => (name_of(r.target).map(String::as_str), Some(rir::Reloc::Sym(rir::Sym { id: 0, ..s }))),
            t => (None, Some(t)),
        };
        let relocs: Vec<_> = o.relocs.iter().map(|r| (r.at, r.kind, callee(r).is_none().then(|| target(r)))).collect();
        (section.as_str(), o.code.as_slice(), o.text_len, relocs, frames)
    });
    let callees: Vec<Vec<_>> = functions.iter().map(|f| f.2.relocs.iter().filter_map(callee)
        .map(|name| at.get(name.as_str()).copied().ok_or(name.as_str())).collect()).collect();
    let class = classes(keys, &callees);
    let kept: Vec<bool> = functions.iter().map(|(name, section, _)| section != ".text" || observed.contains(name.as_str()) && !drop_glue.contains(name)).collect();
    // the first of a class stands for it, in the image's order, but one that stays anyway before that
    let mut first = HashMap::new();
    for want_kept in [true, false] {
        for (i, c) in class.iter().enumerate().filter(|&(i, _)| kept[i] == want_kept) { first.entry(*c).or_insert(i); }
    }
    let folded: BTreeMap<String, String> = class.iter().enumerate().map(|(i, c)| (i, first[c])).filter(|&(i, to)| !kept[i] && i != to)
        .map(|(i, to)| (functions[i].0.clone(), functions[to].0.clone())).collect();
    drop(frames);
    functions.retain(|f| !folded.contains_key(&f.0));
    unwind.retain(|(name, _)| !folded.contains_key(name));
    for name in slots.values_mut() {
        if let Some(to) = folded.get(name) { name.clone_from(to); }
    }
    folded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aot_unwind::{Action, CallSite, FrameKind, Function};
    use relax_backend::standalone::AotObject;

    fn folded(drop_glue: &[&str]) -> (Vec<(String, String)>, linker::Inputs) {
        let branch = |id| rir::RelocAt { at: 1, kind: rir::RelocKind::X64Branch32, target: rir::Reloc::Call(id) };
        let names = ["leaf_a", "leaf_b", "calls_a", "calls_b", "taken_a", "taken_b", "glue_a", "glue_b", "catches"];
        let functions = names.iter().enumerate().map(|(i, name)| {
            let (byte, relocs) = match i {
                0 | 1 => (0xc3, vec![]),
                2 | 3 | 8 => (0xe8, vec![branch(i as u32 % 2)]),
                4 | 5 => (0x90, vec![]),
                _ => (0xcc, vec![]),
            };
            (name.to_string(), ".text".to_string(), AotObject { code: vec![byte; 8], text_len: 8, frame_size: 0, relocs })
        }).collect();
        let frame = |i: usize| Function {
            fn_start_off: 0, fn_len: 8, fp_offset: 0, kind: FrameKind::StandardFp, saved: vec![], staged: vec![],
            sites: if i == 8 { vec![CallSite { call_off: 0, call_len: 5, action: Action::Catch(5) }] } else { vec![] },
        };
        let table = asm::Output {
            sections: vec![asm::Section { name: ".data.rel.ro".into(), bytes: vec![0; 32], align: 8, exec: false, bss: false }],
            defs: vec![], seh: vec![],
            fixups: names[4..8].iter().enumerate().map(|(i, n)| asm::Fixup {
                section: 0, at: i as u32 * 8, kind: asm::FixKind::Abs64, target: asm::Value::Sym(asm::SymRef::Name(n.to_string()), 0),
            }).collect(),
        };
        let mut inputs = linker::Inputs {
            objects: vec![table], functions, slots: names.iter().enumerate().map(|(i, n)| (i as u32, n.to_string())).collect(),
            unwind: names.iter().enumerate().map(|(i, n)| (n.to_string(), frame(i))).collect(),
            drop_glue: drop_glue.iter().map(|n| n.to_string()).collect(), ..Default::default()
        };
        let out = fold(&mut inputs, "entry").into_iter().collect();
        (out, inputs)
    }

    #[test]
    fn folds_equal_code_and_frames_but_no_compared_address() {
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        let (out, inputs) = folded(&[]);
        assert_eq!(out, [pair("calls_b", "calls_a"), pair("leaf_b", "leaf_a")]);
        assert_eq!((inputs.functions.len(), inputs.unwind.len()), (7, 7));
        assert!(inputs.unwind.iter().all(|(name, _)| inputs.functions.iter().any(|f| f.0 == *name)));
        assert_eq!((inputs.slots[&1].as_str(), inputs.slots[&3].as_str(), inputs.slots[&5].as_str()), ("leaf_a", "calls_a", "taken_b"));
        assert_eq!(folded(&["glue_a", "glue_b"]).0, [pair("calls_b", "calls_a"), pair("glue_b", "glue_a"), pair("leaf_b", "leaf_a")]);
    }

    #[test]
    fn equal_anonymous_constants_are_placed_once() {
        let object = |name: &str, section: &str, to: Option<&str>| asm::Output {
            sections: vec![asm::Section { name: section.into(), bytes: vec![u8::from(to.is_none()); 8], align: 8, exec: false, bss: false }],
            defs: vec![asm::Def { name: name.into(), section: 0, offset: 0, global: true }], seh: vec![],
            fixups: to.iter().map(|to| asm::Fixup { section: 0, at: 0, kind: asm::FixKind::Abs64, target: asm::Value::Sym(asm::SymRef::Name(to.to_string()), 0) }).collect(),
        };
        let load = |id| rir::RelocAt { at: 0, kind: rir::RelocKind::Pool64, target: rir::Reloc::Sym(rir::Sym { id, off: 0 }) };
        let function = |name: &str, id| (name.to_string(), ".text".to_string(), AotObject { code: vec![0; 8], text_len: 8, frame_size: 0, relocs: vec![load(id)] });
        let mut inputs = linker::Inputs {
            objects: vec![object(".Ldata.0", ".rodata", None), object(".Ldata.1", ".rodata", None), object("ONE", ".rodata", None), object("TWO", ".rodata", None), object(".Ldata.2", ".data", None),
                object(".Ldata.3", ".data.rel.ro", Some(".Ldata.0")), object(".Ldata.4", ".data.rel.ro", Some(".Ldata.1"))],
            functions: vec![function("a", 3), function("b", 4)],
            rir_symbols: [(3, ".Ldata.3".to_string()), (4, ".Ldata.4".to_string())].into(), ..Default::default()
        };
        let folded: Vec<_> = fold(&mut inputs, "entry").into_iter().collect();
        assert_eq!(folded, [("b".to_string(), "a".to_string())], "they differ in the constant's name alone");
        let left: Vec<_> = inputs.objects.iter().map(|o| o.defs[0].name.as_str()).collect();
        assert_eq!(left, ["ONE", "TWO", ".Ldata.2", ".Ldata.3"], "no name of the program's, and nothing written to");
        assert!(matches!(&inputs.objects[3].fixups[0].target, asm::Value::Sym(asm::SymRef::Name(n), 0) if n == "ONE"));
        assert_eq!(inputs.rir_symbols[&4], ".Ldata.3");
    }
}
