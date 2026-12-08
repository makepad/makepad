//! Iterative structural equality. Container pairs are visited once, including
//! cyclic graphs and shared DAGs. Language opcodes supply fuel/deadline checks
//! (see `ScriptVm::handle_structural_equality`); the raw host entry point
//! `ScriptHeap::deep_eq` is iterative and cycle-safe but consumes no VM fuel.
//!
//! Every heap string is interned (`string_heap.rs` routes every store through
//! the intern table, and short strings are inline values), so two string-like
//! values are equal exactly when their bits are equal. String pairs therefore
//! cost one work unit instead of a metered byte compare.

use crate::{array::ScriptArrayStorage, heap::ScriptHeap, value::ScriptValue};
use relax_api::relax_api;
use std::collections::HashSet;

/// Independent ceiling on native comparison work and its temporary storage.
/// Every queued edge, processed pair and typed-array element costs one unit,
/// so the worklist and the visited set can never hold more entries than this.
pub const MAX_EQUALITY_WORK: usize = 65_536;

/// A number compared exactly: all 64 bits of an integer, or a float.
#[derive(Clone, Copy)]
enum Exact {
    Int(i128),
    Float(f64),
}

impl Exact {
    fn eq(self, other: Self) -> bool {
        match (self, other) {
            (Exact::Int(a), Exact::Int(b)) => a == b,
            (Exact::Float(a), Exact::Float(b)) => a == b,
            // `u64::MAX` is not 2^64: only a whole float in range equals an integer.
            (Exact::Int(i), Exact::Float(f)) | (Exact::Float(f), Exact::Int(i)) => {
                f.fract() == 0.0 && f.abs() < 1.0e38 && f as i128 == i
            }
        }
    }
}

impl ScriptHeap {
    /// `Some` when either side is an 8, 16 or 64-bit integer or a bf16
    /// scalar pod (`0xffu8`, `u64::MAX`) and the other a number or such a
    /// pod: whether they hold the same value, exactly. `None` otherwise.
    fn scalar_pod_eq(&self, a: ScriptValue, b: ScriptValue) -> Option<bool> {
        use crate::pod::ScriptPodTy;
        let exact = |v: ScriptValue| -> Option<(Exact, bool)> {
            if let Some(pod) = v.as_pod() {
                let data = self.pods.get_checked(pod)?;
                let wide = matches!(
                    self.pod_types[data.ty.index as usize].ty,
                    ScriptPodTy::I8 | ScriptPodTy::U8 | ScriptPodTy::I16 | ScriptPodTy::U16
                        | ScriptPodTy::BF16 | ScriptPodTy::I64 | ScriptPodTy::U64
                );
                if let Some(u) = self.pod_scalar_u64(v) {
                    return Some((Exact::Int(u as i128), true));
                }
                if let Some(i) = self.pod_scalar_i64(v) {
                    return Some((Exact::Int(i as i128), true));
                }
                return Some((Exact::Float(self.pod_scalar_number(v)?), wide));
            }
            if let Some(u) = v.as_u40() {
                return Some((Exact::Int(u as i128), false));
            }
            v.as_number().map(|f| (Exact::Float(f), false))
        };
        let (x, x_pod) = exact(a)?;
        let (y, y_pod) = exact(b)?;
        (x_pod || y_pod).then(|| x.eq(y))
    }
}

#[relax_api(marked, run)]
impl ScriptHeap {
    /// Trusted host comparison without VM fuel. Still iterative and cycle-safe. An op: the walk
    /// reads the heap's containers, which rustc lays out.
    #[relax_api(run)]
    pub fn deep_eq(&self, a: ScriptValue, b: ScriptValue) -> bool {
        self.deep_eq_bounded(a, b, usize::MAX, || true)
            .unwrap_or(false)
    }

    /// `None` is resource exhaustion, never a comparison result. Every queued
    /// edge and processed pair consumes work before allocation or traversal;
    /// `charge_host` runs once per unit and returns `false` to abort.
    pub fn deep_eq_bounded(
        &self,
        a: ScriptValue,
        b: ScriptValue,
        maximum_work: usize,
        mut charge_host: impl FnMut() -> bool,
    ) -> Option<bool> {
        let mut remaining = maximum_work;
        let mut charge = || {
            remaining = remaining.checked_sub(1)?;
            charge_host().then_some(())
        };
        // The root pair is held outside the worklist and the visited set is
        // made on first use, so a scalar comparison allocates nothing: `==` on
        // numbers and strings is hot (string-tag dispatch, `a.kind == "..."`)
        // and only a container pair needs either structure.
        let mut root = Some((a, b));
        let mut pending: Vec<(ScriptValue, ScriptValue)> = Vec::new();
        let mut visited: Option<HashSet<(ScriptValue, ScriptValue)>> = None;
        while let Some((a, b)) = root.take().or_else(|| pending.pop()) {
            charge()?;
            if a.is_nan() || b.is_nan() {
                return Some(false);
            }
            if a == b {
                continue;
            }
            // Interned strings: bit-inequality is content inequality.
            if a.is_string_like() || b.is_string_like() {
                return Some(false);
            }
            if let Some(equal) = self.scalar_pod_eq(a, b) {
                if !equal {
                    return Some(false);
                }
                continue;
            }
            if let Some(a) = a.as_number() {
                if b.as_number() != Some(a) {
                    return Some(false);
                }
                continue;
            }
            if let (Some(pa), Some(pb)) = (a.as_object(), b.as_object()) {
                if !visited.get_or_insert_with(HashSet::new).insert((a, b)) {
                    continue;
                }
                let oa = &self.objects[pa];
                let ob = &self.objects[pb];
                if oa.vec.len() != ob.vec.len() || oa.map_len() != ob.map_len() {
                    return Some(false);
                }
                charge()?;
                pending.push((oa.proto, ob.proto));
                for (a, b) in oa.vec.iter().zip(&ob.vec) {
                    charge()?;
                    pending.push((a.key, b.key));
                    charge()?;
                    pending.push((a.value, b.value));
                }
                if let Some(result) = oa.map_iter_ret(|key, value| {
                    if charge().is_none() {
                        return Some(None);
                    }
                    let other = ob.map_get(&key).or_else(|| {
                        // JSON string keys and source identifier keys name the
                        // same fields without changing either object.
                        if let Some(id) = key.as_id().filter(|_| ob.tag.is_string_keys()) {
                            id.as_string(|s| {
                                s.and_then(|s| self.check_intern_string(s))
                                    .and_then(|key| ob.map_get(&key))
                            })
                        } else if !ob.tag.is_string_keys() {
                            self.string_key_id(key, false).and_then(|id| ob.map_get(&id))
                        } else {
                            None
                        }
                    });
                    let Some(other) = other else {
                        return Some(Some(false));
                    };
                    pending.push((value, other));
                    None
                }) {
                    return result;
                }
                continue;
            }
            if let (Some(pa), Some(pb)) = (a.as_array(), b.as_array()) {
                if !visited.get_or_insert_with(HashSet::new).insert((a, b)) {
                    continue;
                }
                let a = &self.arrays[pa].storage;
                let b = &self.arrays[pb].storage;
                macro_rules! scalar_array {
                    ($a:expr, $b:expr) => {{
                        if $a.len() != $b.len() {
                            return Some(false);
                        }
                        for (a, b) in $a.iter().zip($b) {
                            charge()?;
                            if a != b {
                                return Some(false);
                            }
                        }
                    }};
                }
                match (a, b) {
                    (ScriptArrayStorage::ScriptValue(a), ScriptArrayStorage::ScriptValue(b)) => {
                        if a.len() != b.len() {
                            return Some(false);
                        }
                        for (&a, &b) in a.iter().zip(b) {
                            charge()?;
                            pending.push((a, b));
                        }
                    }
                    (ScriptArrayStorage::F32(a), ScriptArrayStorage::F32(b)) => scalar_array!(a, b),
                    (ScriptArrayStorage::U32(a), ScriptArrayStorage::U32(b)) => scalar_array!(a, b),
                    (ScriptArrayStorage::U16(a), ScriptArrayStorage::U16(b)) => scalar_array!(a, b),
                    (ScriptArrayStorage::U8(a), ScriptArrayStorage::U8(b)) => scalar_array!(a, b),
                    _ => return Some(false),
                }
                continue;
            }
            return Some(false);
        }
        Some(true)
    }
}
