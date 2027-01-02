//! Identical code folding: complete position-independent bodies, compared before any
//! layout-dependent fixup is applied.
#![forbid(unsafe_code)]

use super::{Fixup, Target};
use crate::code_classes::classes;
use relax_backend::rir::RelocKind;
use std::collections::{HashMap, HashSet};

pub(super) struct Code {
    pub target: Target,
    pub bytes: Vec<u8>,
    pub align: usize,
    pub fixes: Vec<Fixup>,
}

impl Fixup {
    /// The function this fixup calls or jumps to, without observing its address.
    pub(super) fn callee(&self) -> Option<u32> {
        match (self.target, self.kind) {
            (Target::Function(id), RelocKind::A64Branch26 | RelocKind::X64Branch32) if self.addend == 0 => Some(id),
            _ => None,
        }
    }
}

/// For each body, the body that stands for it: itself, or an equal one. Bodies are equal if their
/// bytes, alignment and fixups are, a call's target counting as equal where the two callees are.
///
/// A body in `keep` has an observable address. It keeps its own, but can stand for bodies without
/// one. The first body in relocation walk order wins, whatever the symbols are numbered.
pub(super) fn representatives(code: &[Code], keep: &HashSet<u32>) -> Vec<usize> {
    let kept = |body: &Code| !matches!(body.target, Target::Function(id) if !keep.contains(&id));
    let at: HashMap<_, _> = code.iter().enumerate().map(|(i, body)| (body.target, i)).collect();
    let keys = code.iter().map(|body| {
        let fixes: Vec<_> = body.fixes.iter().map(|f| (f.at, f.kind, f.addend, f.callee().is_none().then_some(f.target))).collect();
        (body.bytes.as_slice(), body.align, fixes)
    });
    // A callee that is not a body (an import's stub) equals only itself.
    let callees: Vec<Vec<_>> = code.iter().map(|body| body.fixes.iter().filter(|f| f.callee().is_some())
        .map(|f| at.get(&f.target).copied().ok_or(f.target)).collect()).collect();
    let class = classes(keys, &callees);
    let mut first = HashMap::new();
    for want_kept in [true, false] {
        for (i, body) in code.iter().enumerate() {
            if kept(body) == want_kept { first.entry(class[i]).or_insert(i); }
        }
    }
    code.iter().enumerate().map(|(i, body)| if kept(body) { i } else { first[&class[i]] }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(id: u32, callee: Option<u32>) -> Code {
        let fixes = callee.into_iter().map(|t| Fixup {
            at: 0, target: Target::Function(t), kind: RelocKind::A64Branch26, addend: 0,
        }).collect();
        Code { target: Target::Function(id), bytes: vec![0; 8], align: 4, fixes }
    }

    #[test]
    fn folds_callers_of_folded_bodies_and_keeps_observable_addresses() {
        let code = [body(7, Some(4)), body(5, Some(3)), body(4, Some(2)), body(3, Some(1)),
            body(2, None), body(1, None), body(9, Some(5))];
        assert_eq!(representatives(&code, &HashSet::new()), [0, 0, 2, 2, 4, 4, 6]);
        // 1 and 2 keep their addresses, and their callers fold all the same.
        assert_eq!(representatives(&code, &HashSet::from([1, 2, 9])), [0, 0, 2, 2, 4, 5, 6]);
        // A kept body stands for the others, also where it comes later.
        assert_eq!(representatives(&code, &HashSet::from([1])), [0, 0, 2, 2, 5, 5, 6]);
    }

    #[test]
    fn folds_recursion_alone_and_in_a_cycle() {
        let none = HashSet::new();
        assert_eq!(representatives(&[body(1, Some(1)), body(2, Some(2)), body(3, Some(1))], &none), [0, 0, 0]);
        // 1 -> 2 -> 1 beside 3 -> 4 -> 3, their second bodies told apart from the first by a byte.
        let cycle = |last: u8| {
            let mut code = [body(1, Some(2)), body(3, Some(4)), body(2, Some(1)), body(4, Some(3))];
            code[2].bytes[4] = 1;
            code[3].bytes[4] = last;
            representatives(&code, &none)
        };
        assert_eq!(cycle(1), [0, 0, 2, 2]);
        // One different body in a cycle keeps the whole cycle apart.
        assert_eq!(cycle(2), [0, 1, 2, 3]);
        // A leaf is not a recursive body of the same bytes.
        assert_eq!(representatives(&[body(1, Some(1)), body(2, None), body(3, Some(2))], &none), [0, 1, 2]);
    }

    #[test]
    fn checks_bytes_alignment_and_every_fixup_field() {
        let mut code: Vec<_> = (3..12).map(|id| body(id, Some(1))).collect();
        code[1].fixes[0].target = Target::Function(2); // neither 1 nor 2 is a body here
        code[2].fixes[0].kind = RelocKind::A64Adrp;
        code[3].fixes[0].at = 4;
        code[4].fixes[0].addend = 4;
        code[5].bytes[4] = 1;
        code[6].align = 16;
        code[7].fixes[0].target = Target::Data(1);
        code[8].fixes.clear();
        assert_eq!(representatives(&code, &HashSet::new()), (0..9).collect::<Vec<_>>());
    }

    #[test]
    fn an_address_taken_through_a_fixup_is_the_same_target_only() {
        let mut code = [body(1, None), body(2, None), body(3, Some(1)), body(4, Some(2)), body(5, Some(2))];
        for user in &mut code[2..] { user.fixes[0].kind = RelocKind::A64Adrp; }
        assert_eq!(representatives(&code, &HashSet::from([1, 2])), [0, 1, 2, 3, 3]);
    }
}
