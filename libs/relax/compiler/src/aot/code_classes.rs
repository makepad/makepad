//! Which bodies of a program are the same code, for the linkers that place equal ones once.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::hash::Hash;

/// The class of each body, numbered as they come. Bodies are equal if their keys are (all but
/// what they call) and their calls reach equal bodies: `callees` has, per body, each callee's
/// index, or what names one that is no body here and equals only itself. That makes recursive
/// bodies equal too, alone or in a cycle: start from bodies that differ in callees alone, and
/// split them until every class agrees on the classes it calls.
pub(crate) fn classes<K: Eq + Hash, X: Eq + Hash>(keys: impl Iterator<Item = K>, callees: &[Vec<Result<usize, X>>]) -> Vec<usize> {
    // Lookups compare whole keys, so a hash collision cannot join two bodies.
    let mut seen = HashMap::new();
    let mut class: Vec<usize> = keys.map(|key| {
        let next = seen.len();
        *seen.entry(key).or_insert(next)
    }).collect();
    let mut count = seen.len();
    loop {
        let mut split = HashMap::new();
        let next: Vec<usize> = callees.iter().zip(&class).map(|(calls, &own)| {
            let calls: Vec<_> = calls.iter().map(|c| c.as_ref().map(|&i| class[i])).collect();
            let next = split.len();
            *split.entry((own, calls)).or_insert(next)
        }).collect();
        class = next;
        // Each round only splits classes, so an equal count is the same partition.
        if split.len() == count { return class; }
        count = split.len();
    }
}
