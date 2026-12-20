//! Fold complete PIC bodies before applying any layout-dependent fixups.
#![forbid(unsafe_code)]

use super::{Fixup, Linker, Location, Target};
use std::collections::{HashMap, HashSet};

pub(super) struct Code {
    pub target: Target,
    pub bytes: Vec<u8>,
    pub fixes: Vec<Fixup>,
}

fn fold(code: &mut Vec<Code>, keep: &HashSet<u32>) {
    // Lookups use full slice equality. The first body in relocation walk
    // order wins, regardless of hash seeds or the numbering of symbols.
    loop {
        let mut groups = HashMap::new();
        let mut redirect = HashMap::new();
        for body in code.iter() {
            let Target::Function(id) = body.target else { continue };
            if keep.contains(&id) { continue; }
            let key = (body.bytes.as_slice(), body.fixes.as_slice());
            let first = *groups.entry(key).or_insert(body.target);
            if first != body.target { redirect.insert(body.target, first); }
        }
        if redirect.is_empty() { break; }
        code.retain(|body| !redirect.contains_key(&body.target));
        for fix in code.iter_mut().flat_map(|b| &mut b.fixes) {
            if let Some(&target) = redirect.get(&fix.target) { fix.target = target; }
        }
    }
}

impl Linker {
    pub(super) fn place_code(&mut self, mut code: Vec<Code>, keep: &HashSet<u32>, icf: bool, order: bool) {
        if icf { fold(&mut code, keep); }
        if order {
            // Compare arm64 instructions opcode first. Stable ties retain
            // discovery order, including for bodies with different fixups.
            code.sort_by(|a, b| {
                let words = |chunk: &[u8]| u32::from_le_bytes(chunk.try_into().unwrap());
                a.bytes.chunks_exact(4).map(words).cmp(b.bytes.chunks_exact(4).map(words))
            });
        }
        for body in code {
            let start = self.text.len().next_multiple_of(4);
            self.text.resize(start, 0);
            self.text.extend_from_slice(&body.bytes);
            self.locations.insert(body.target, Location::Text(start));
            if matches!(body.target, Target::Function(_)) { self.functions += 1; }
            for mut fix in body.fixes {
                fix.at += start;
                self.fixes.push(fix);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use relax_backend::rir::RelocKind;

    fn body(id: u32, callee: Option<u32>) -> Code {
        let fixes = callee.into_iter().map(|t| Fixup {
            at: 0, target: Target::Function(t), kind: RelocKind::A64Branch26, addend: 0,
        }).collect();
        Code { target: Target::Function(id), bytes: vec![0; 8], fixes }
    }

    #[test]
    fn folds_through_calls_only_after_their_targets_fold() {
        let mut code = vec![body(7, Some(4)), body(5, Some(3)), body(4, Some(2)), body(3, Some(1)),
            body(2, None), body(1, None), body(9, Some(5))];
        fold(&mut code, &HashSet::from([9]));
        assert_eq!(code.iter().map(|b| b.target).collect::<Vec<_>>(), [7, 4, 2, 9].map(Target::Function));
        assert_eq!(code[3].fixes[0].target, Target::Function(7));
    }

    #[test]
    fn checks_bytes_every_fixup_field_and_observable_addresses() {
        let mut code = vec![body(1, None), body(2, None)];
        code.extend((3..9).map(|id| body(id, Some(1))));
        code[3].fixes[0].target = Target::Function(2);
        code[4].fixes[0].kind = RelocKind::A64Adrp;
        code[5].fixes[0].at = 4;
        code[6].fixes[0].addend = 4;
        code[7].bytes[4] = 1;
        fold(&mut code, &HashSet::from([1, 2]));
        assert_eq!(code.len(), 8);
    }
}
