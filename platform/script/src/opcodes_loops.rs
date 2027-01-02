#![cfg_attr(relax, relax(hot))]

//! Opcode for loop helper functions
//!
//! This module contains the implementation of for loop iteration,
//! including begin_for_loop, end_for_loop, break_for_loop, and related helpers.

use crate::makepad_live_id::*;
use crate::opcode::*;
use crate::thread::*;
use crate::value::*;
use crate::vm::ScriptVm;
use crate::*;

impl<'a> ScriptVm<'a> {
    /// Reset the loop iteration scope for the next pass. Fast path: the
    /// iteration scope is the only scope above the loop base and nothing
    /// captured it (un-REFFED) — clear it in place instead of freeing and
    /// allocating a new one. Slow path matches the previous behavior.
    fn reset_iteration_scope(&mut self, bases_scope: usize) -> bool {
        if self.bx.threads.cur_ref().scopes.len() == bases_scope + 1 {
            let scope = *self.bx.threads.cur_ref().scopes.last().unwrap();
            let object = &mut self.bx.heap.objects[scope];
            if object.tag.is_alloced() && !object.tag.is_reffed() {
                object.map.clear();
                object.vec.clear();
                return true;
            }
        }
        while self.bx.threads.cur_ref().scopes.len() > bases_scope {
            if let Some(scope) = self.bx.threads.cur().scopes.pop() {
                self.bx.heap.free_object_if_unreffed(scope);
            }
        }
        let Some(&parent) = self.bx.threads.cur_ref().scopes.last() else {
            return false;
        };
        // no_vec: loop scopes are only ever read through their map
        // (scope_value / def_scope_value), the proto vec copy is dead weight
        let scope = self.bx.heap.new_loop_scope(parent);
        self.bx.heap.clear_object_deep(scope);
        self.bx.threads.cur().push_scope(scope);
        true
    }

    pub fn begin_for_loop_inner(
        &mut self,
        jump: u32,
        source: ScriptValue,
        value_id: LiveId,
        index_id: Option<LiveId>,
        key_id: Option<LiveId>,
        first_value: ScriptValue,
        first_index: f64,
        first_key: ScriptValue,
        range_cache: Option<(f64, f64)>,
    ) {
        self.bx.threads.cur().trap.goto_next();
        let bases = self.bx.threads.cur_ref().new_bases();
        let start_ip = self.bx.threads.cur_ref().trap.ip();
        self.bx.threads.cur().push_loop(LoopFrame {
            bases,
            start_ip,
            values: Some(LoopValues {
                value_id,
                key_id,
                index_id,
                source,
                index: first_index,
                pos: 0,
                range_cache,
            }),
            jump,
        });
        let Some(&scope) = self.bx.threads.cur_ref().scopes.last() else {
            self.bail("scopes empty in begin_for_loop_inner");
            return;
        };
        let new_scope = self.bx.heap.new_loop_scope(scope);
        self.bx.heap.clear_object_deep(new_scope);

        self.bx.threads.cur().push_scope(new_scope);
        self.bx
            .heap
            .set_loop_binding(new_scope, value_id.into(), first_value);
        if let Some(key_id) = key_id {
            // For arrays (first_key is NIL), assign index to key_id (FOR_2 semantics: k=index, v=value)
            if first_key.is_nil() {
                self.bx
                    .heap
                    .set_loop_binding(new_scope, key_id.into(), first_index.into());
            } else {
                self.bx
                    .heap
                    .set_loop_binding(new_scope, key_id.into(), first_key.escape_id());
            }
        }
        if let Some(index_id) = index_id {
            self.bx
                .heap
                .set_loop_binding(new_scope, index_id.into(), first_index.into());
        }
    }

    pub fn begin_loop(&mut self, jump: u32) {
        self.bx.threads.cur().trap.goto_next();
        let bases = self.bx.threads.cur_ref().new_bases();
        let start_ip = self.bx.threads.cur_ref().trap.ip.index;
        self.bx.threads.cur().push_loop(LoopFrame {
            bases,
            start_ip,
            values: None,
            jump,
        });
        let Some(&scope) = self.bx.threads.cur_ref().scopes.last() else {
            self.bail("scopes empty in begin_loop");
            return;
        };
        let new_scope = self.bx.heap.new_loop_scope(scope);
        self.bx.heap.clear_object_deep(new_scope);
        self.bx.threads.cur().push_scope(new_scope);
    }

    /// Where a loop over `range` stops, the first value past it, and whether
    /// the range is `a..=b`: it stops at the number right after `b`, so that
    /// `b` itself is still visited.
    fn range_stop(&mut self, range: ScriptObject) -> (f64, bool) {
        // Use as_number() to handle both f64 and integer types (u40, u32, i32, etc)
        let end = self
            .bx
            .heap
            .value(range, id!(end).into(), self.bx.threads.cur().trap.pass())
            .as_number()
            .unwrap_or(0.0);
        let inclusive = self.bx.heap.value(range, id!(inclusive).into(), NoTrap).as_bool() == Some(true);
        (if inclusive { end.next_up() } else { end }, inclusive)
    }

    /// Whether the `for` at the current ip takes its source straight from a
    /// range the parser marked RANGE_FOR_SOURCE (`for i in a..b`).
    fn for_source_is_range_literal(&self) -> bool {
        let ip = self.bx.threads.cur_ref().trap.ip;
        if ip.index == 0 {
            return false;
        }
        let bodies = self.bx.code.bodies.borrow();
        let Some(body) = bodies.get(ip.body as usize) else { return false };
        matches!(
            body.parser.opcodes.get(ip.index as usize - 1).and_then(|code| code.as_opcode()),
            Some((Opcode::RANGE | Opcode::RANGE_INCLUSIVE, args)) if args == OpcodeArgs::RANGE_FOR_SOURCE
        )
    }

    pub fn begin_for_loop(
        &mut self,
        jump: u32,
        source: ScriptValue,
        value_id: LiveId,
        index_id: Option<LiveId>,
        key_id: Option<LiveId>,
    ) {
        let v0 = ScriptValue::from_f64(0.0);
        if let Some(s) = source.as_number() {
            if s >= 1.0 {
                self.begin_for_loop_inner(
                    jump, source, value_id, index_id, key_id, v0, 0.0, v0, None,
                );
                return;
            }
            // A count below one is an empty loop, like an empty array.
            self.bx.threads.cur().trap.goto_rel(jump);
            return;
        } else if let Some(obj) = source.as_object() {
            let has_range_proto = self
                .bx
                .heap
                .has_proto(obj, self.bx.code.builtins.range.into());
            if has_range_proto {
                // range object
                // Use as_number() to handle both f64 and integer types (u40, u32, i32, etc)
                let start = self
                    .bx
                    .heap
                    .value(obj, id!(start).into(), self.bx.threads.cur().trap.pass())
                    .as_number()
                    .unwrap_or(0.0);
                let (end, inclusive) = self.range_stop(obj);
                // A range literal nothing else references (un-REFFED) cannot
                // be mutated mid-loop: capture end/step once.
                let literal = self.for_source_is_range_literal();
                let range_cache = if literal || !self.bx.heap.is_object_reffed(obj) {
                    let step = self
                        .bx
                        .heap
                        .value(obj, id!(step).into(), self.bx.threads.cur().trap.pass())
                        .as_number()
                        .unwrap_or(1.0);
                    Some((end, step))
                } else {
                    None
                };
                // `for i in a..b`: the loop holds the only reference to the
                // range (RANGE_FOR_SOURCE), and its bounds are cached: free it
                // now instead of leaving one dead object per loop run to GC.
                let source = if literal {
                    self.bx.heap.free_object_if_unreffed(obj);
                    NIL
                } else {
                    source
                };
                let v = start.into();
                let runs = if inclusive { start < end } else { (start - end).abs() >= 1.0 };
                if runs {
                    self.begin_for_loop_inner(
                        jump,
                        source,
                        value_id,
                        index_id,
                        key_id,
                        v,
                        start,
                        v,
                        range_cache,
                    );
                    return;
                }
            } else {
                if self.bx.heap.iter_len(obj) > 0 {
                    let threads = &self.bx.threads;
                    let Some(cursor) = self.bx.heap.objects[obj].map.open_cursor(
                        threads.current(), threads.cur_ref().loops.len(), |thread, frame, id| {
                            threads.get(thread).and_then(|t| t.loops.get(frame))
                                .and_then(|f| f.values.as_ref())
                                .is_some_and(|v| v.source.as_object() == Some(obj) && v.index == id as f64)
                        },
                    ) else {
                        let trap = self.bx.threads.cur_ref().trap.pass();
                        self.bx.heap.refuse_memory(STARTING_A_LOOP, trap);
                        return;
                    };
                    let kv = self.bx.heap.next_object_entry(obj, cursor, 0).unwrap();
                    self.begin_for_loop_inner(
                        jump, source, value_id, index_id, key_id, kv.value, 0.0, kv.key, None,
                    );
                    // For objects, index identifies this frame's cursor on the map. pos
                    // remains the script-visible iteration number, as for all other loops.
                    self.bx.threads.cur().loops.last_mut().unwrap().values.as_mut().unwrap().index = cursor as f64;
                    return;
                }
            }
        } else if let Some(arr) = source.as_array() {
            // FOR_3 (index_id + key_id) not supported for arrays
            if index_id.is_some() && key_id.is_some() {
                let err = script_err_type_mismatch!(
                    self.bx.threads.cur().trap,
                    "for i k v in array is not supported, use for i v in array instead"
                );
                self.bx.threads.cur().push_stack_unchecked(err);
                self.bx.threads.cur().trap.goto_rel(jump);
                return;
            }
            if self.bx.heap.array_len(arr) > 0 {
                let value = self
                    .bx
                    .heap
                    .array_index(arr, 0, self.bx.threads.cur().trap.pass());
                self.begin_for_loop_inner(
                    jump, source, value_id, index_id, key_id, value, 0.0, NIL, None,
                );
                return;
            }
        } else if !source.is_nil() {
            // Not a number, object, array, or nil: this can never iterate.
            // Erroring (instead of the old silent body-skip) makes a `for`
            // over a bogus source as loud as the `while` it replaces.
            let err = script_err_type_mismatch!(
                self.bx.threads.cur().trap,
                "for loop source is not iterable (expected number, range, object, array, or nil)"
            );
            self.bx.threads.cur().push_stack_unchecked(err);
        }
        self.bx.threads.cur().trap.goto_rel(jump);
    }

    pub fn end_for_loop(&mut self) {
        let Some(lf) = self.bx.threads.cur().loops.last_mut() else {
            self.bail("loops empty in end_for_loop");
            return;
        };
        if let Some(values) = &mut lf.values {
            if let Some(end) = values.source.as_number() {
                values.index += 1.0;
                if values.index >= end {
                    self.break_for_loop();
                    return;
                }
                values.pos += 1;
                let start_ip = lf.start_ip;
                let bases = lf.bases;
                let bases_scope = bases.scope;
                let value_id = values.value_id;
                let key_id = values.key_id;
                let index_id = values.index_id;
                let index = values.index;
                self.bx.threads.cur().trap.goto(start_ip);
                // Discard iteration-local try frames, operand values and
                // call-builder state before the next iteration (matches break).
                self.bx.threads.cur().truncate_loop_iteration_bases(bases);
                if !self.reset_iteration_scope(bases_scope) {
                    self.bail("scopes empty after pop in end_for_loop/number");
                    return;
                }
                let scope = *self.bx.threads.cur_ref().scopes.last().unwrap();
                self.bx
                    .heap
                    .set_loop_binding(scope, value_id.into(), index.into());
                // Multi-var counts follow FOR_2/FOR_3 semantics (k = index):
                // the first iteration binds these in begin_for_loop_inner, and
                // dropping them here made `k` vanish from iteration two on.
                if let Some(key_id) = key_id {
                    self.bx.heap.set_loop_binding(scope, key_id.into(), index.into());
                }
                if let Some(index_id) = index_id {
                    self.bx.heap.set_loop_binding(scope, index_id.into(), index.into());
                }
                return;
            } else if values.range_cache.is_some() || values.source.as_object().is_some() {
                let cached = values.range_cache;
                let obj = values.source.as_object().unwrap_or(ScriptObject::ZERO);
                if cached.is_some()
                    || self
                        .bx
                        .heap
                        .has_proto(obj, self.bx.code.builtins.range.into())
                {
                    let (end, step) = if let Some((end, step)) = cached {
                        (end, step)
                    } else {
                        let (end, _) = self.range_stop(obj);
                        let step = self
                            .bx
                            .heap
                            .value(obj, id!(step).into(), self.bx.threads.cur().trap.pass())
                            .as_number()
                            .unwrap_or(1.0);
                        (end, step)
                    };
                    let Some(lf) = self.bx.threads.cur().loops.last_mut() else {
                        self.bail("loops empty in end_for_loop/range");
                        return;
                    };
                    let Some(values) = lf.values.as_mut() else {
                        self.bail("loop values empty in end_for_loop/range");
                        return;
                    };
                    values.index += step;
                    if values.index >= end {
                        self.break_for_loop();
                        return;
                    }
                    values.pos += 1;
                    let start_ip = lf.start_ip;
                    let bases = lf.bases;
                    let bases_scope = bases.scope;
                    let value_id = values.value_id;
                    let key_id = values.key_id;
                    let index = values.index;
                    // Discard iteration-local try frames, operand values and
                    // call-builder state before the next iteration (matches break).
                    self.bx.threads.cur().truncate_loop_iteration_bases(bases);
                    if !self.reset_iteration_scope(bases_scope) {
                        self.bail("scopes empty after pop in end_for_loop/range");
                        return;
                    }
                    let scope = *self.bx.threads.cur_ref().scopes.last().unwrap();
                    self.bx
                        .heap
                        .set_loop_binding(scope, value_id.into(), index.into());
                    // For FOR_2 on ranges, key_id gets the index (same as value for simple ranges)
                    if let Some(key_id) = key_id {
                        self.bx
                            .heap
                            .set_loop_binding(scope, key_id.into(), index.into());
                    }
                    self.bx.threads.cur().trap.goto(start_ip);
                    return;
                } else {
                    let Some(lf) = self.bx.threads.cur().loops.last_mut() else {
                        self.bail("loops empty in end_for_loop/object");
                        return;
                    };
                    let Some(values) = lf.values.as_mut() else {
                        self.bail("loop values empty in end_for_loop/object");
                        return;
                    };
                    values.pos += 1;
                    let cursor = values.index as usize;
                    let iteration = values.pos as usize;
                    let Some(obj) = values.source.as_object() else {
                        self.bail("source not object in end_for_loop/object");
                        return;
                    };
                    let Some(kv) = self.bx.heap.next_object_entry(obj, cursor, iteration) else {
                        self.break_for_loop();
                        return;
                    };

                    let Some(lf) = self.bx.threads.cur().loops.last_mut() else {
                        self.bail("loops empty in end_for_loop/object re-borrow");
                        return;
                    };
                    let Some(values) = lf.values.as_ref() else {
                        self.bail("loop values empty in end_for_loop/object re-borrow");
                        return;
                    };
                    let start_ip = lf.start_ip;
                    let bases = lf.bases;
                    let bases_scope = bases.scope;
                    let value_id = values.value_id;
                    let index_id = values.index_id;
                    let key_id = values.key_id;
                    let index = values.pos as f64;

                    // Discard iteration-local try frames, operand values and
                    // call-builder state before the next iteration (matches break).
                    self.bx.threads.cur().truncate_loop_iteration_bases(bases);
                    if !self.reset_iteration_scope(bases_scope) {
                        self.bail("scopes empty after pop in end_for_loop/object");
                        return;
                    }
                    let scope = *self.bx.threads.cur_ref().scopes.last().unwrap();
                    self.bx
                        .heap
                        .set_loop_binding(scope, value_id.into(), kv.value.into());
                    if let Some(index_id) = index_id {
                        self.bx
                            .heap
                            .set_loop_binding(scope, index_id.into(), index.into());
                    }
                    if let Some(key_id) = key_id {
                        // An id key is escaped: a plain id read back from
                        // the variable (or from an array it was pushed into)
                        // would resolve as a variable reference.
                        self.bx
                            .heap
                            .set_loop_binding(scope, key_id.into(), kv.key.escape_id());
                    }

                    self.bx.threads.cur().trap.goto(start_ip);
                    return;
                }
            } else if let Some(arr) = values.source.as_array() {
                values.index += 1.0;
                values.pos += 1;
                let index = values.index;
                if index >= self.bx.heap.array_len(arr) as f64 {
                    self.break_for_loop();
                    return;
                }
                let value = self.bx.heap.array_index(
                    arr,
                    index as usize,
                    self.bx.threads.cur().trap.pass(),
                );

                let Some(lf) = self.bx.threads.cur().loops.last_mut() else {
                    self.bail("loops empty in end_for_loop/array re-borrow");
                    return;
                };
                let Some(values) = lf.values.as_ref() else {
                    self.bail("loop values empty in end_for_loop/array re-borrow");
                    return;
                };
                let start_ip = lf.start_ip;
                let bases = lf.bases;
                let bases_scope = bases.scope;
                let value_id = values.value_id;
                let index_id = values.index_id;
                let key_id = values.key_id;
                let index = values.index;

                // Discard iteration-local try frames, operand values and
                // call-builder state before the next iteration (matches break).
                self.bx.threads.cur().truncate_loop_iteration_bases(bases);
                if !self.reset_iteration_scope(bases_scope) {
                    self.bail("scopes empty after pop in end_for_loop/array");
                    return;
                }
                let scope = *self.bx.threads.cur_ref().scopes.last().unwrap();

                self.bx
                    .heap
                    .set_loop_binding(scope, value_id.into(), value.into());
                if let Some(index_id) = index_id {
                    self.bx
                        .heap
                        .set_loop_binding(scope, index_id.into(), index.into());
                }
                // For FOR_2 on arrays, key_id gets the index (arrays don't have keys)
                if let Some(key_id) = key_id {
                    self.bx
                        .heap
                        .set_loop_binding(scope, key_id.into(), index.into());
                }

                self.bx.threads.cur().trap.goto(start_ip);
                return;
            }
        } else {
            let Some(lf) = self.bx.threads.cur_ref().loops.last() else {
                self.bail("loops empty in end_for_loop/plain");
                return;
            };
            let start_ip = lf.start_ip;
            let mut bases = lf.bases;
            // Plain `loop`/`while` keeps its iteration scope across back-edges.
            // Only nested scopes and iteration-local interpreter state (try
            // frames, operand values, call-builder state) are reset, so an
            // abandoned `try` from this iteration cannot catch a later
            // iteration's error.
            bases.scope += 1;
            self.bx.threads.cur().truncate_loop_iteration_bases(bases);
            self.bx
                .threads
                .cur()
                .free_unreffed_scopes(&bases, &mut self.bx.heap);
            self.bx.threads.cur().trap.goto(start_ip);
            return;
        }
        self.bail("unknown loop state");
    }

    pub fn break_for_loop(&mut self) {
        let Some(lp) = self.bx.threads.cur().loops.pop() else {
            self.bail("loops empty in break_for_loop");
            return;
        };
        if let Some(values) = &lp.values {
            if let Some(obj) = values.source.as_object() {
                self.bx.heap.objects[obj].map.close_cursor(
                    values.index as usize, self.bx.threads.current(), self.bx.threads.cur_ref().loops.len(),
                );
            }
        }
        self.bx
            .threads
            .cur()
            .truncate_bases(lp.bases, &mut self.bx.heap);
        self.bx.threads.cur().trap.goto(lp.start_ip + lp.jump - 1);
    }

    pub fn pop_to_me(&mut self) {
        let value = self.bx.threads.cur().pop_stack_value();
        if self.bx.threads.cur_ref().call_has_me() {
            let (key, value) = if let Some(id) = value.as_id() {
                if value.is_escaped_id() {
                    (NIL, value)
                } else {
                    (value, self.bx.threads.cur().scope_value(&self.bx.heap, id))
                }
            } else {
                (NIL, value)
            };

            let Some(me) = self.bx.threads.cur_ref().mes.last() else {
                self.bail("mes empty in pop_to_me");
                return;
            };
            match me {
                ScriptMe::Call { args, .. } => {
                    let args = *args;
                    self.bx
                        .heap
                        .unnamed_fn_arg(args, value, self.bx.threads.cur().trap.pass());
                }
                ScriptMe::Object(obj) => {
                    let obj = *obj;
                    if !value.is_nil() && !value.is_err() {
                        self.bx
                            .heap
                            .vec_push(obj, key, value, self.bx.threads.cur().trap.pass());
                    }
                }
                ScriptMe::Pod { pod, offset } => {
                    let pod = *pod;
                    let mut offset_copy = *offset;
                    self.bx.heap.pod_pop_to_me(
                        pod,
                        &mut offset_copy,
                        key,
                        value,
                        &self.bx.code.builtins.pod,
                        self.bx.threads.cur().trap.pass(),
                    );
                    // Write the updated offset back
                    if let Some(ScriptMe::Pod { offset, .. }) = self.bx.threads.cur().mes.last_mut()
                    {
                        *offset = offset_copy;
                    }
                }
                ScriptMe::Array(arr) => {
                    let arr = *arr;
                    self.bx
                        .heap
                        .array_push(arr, value, self.bx.threads.cur().trap.pass())
                }
            }
        }
    }
}
