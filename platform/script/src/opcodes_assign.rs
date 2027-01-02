#![cfg_attr(relax, relax(hot))]

//! Opcode assignment operations
//!
//! This module contains handle functions for assignment operations:
//! ASSIGN, ASSIGN_FIELD, ASSIGN_INDEX, and ASSIGN_ME variants.

use crate::opcode::*;
use crate::thread::*;
use crate::value::*;
use crate::vm::ScriptVm;
use crate::*;

impl<'a> ScriptVm<'a> {
    // ASSIGN handlers

    pub(crate) fn handle_assign(&mut self) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let id = self.bx.threads.cur().pop_stack_value();
        if let Some(id) = id.as_id() {
            let value = self
                .bx
                .threads
                .cur()
                .set_scope_value(&mut self.bx.heap, id, value);
            self.bx.threads.cur().push_stack_unchecked(value);
        } else {
            let value = script_err_immutable!(
                self.bx.threads.cur_ref().trap,
                "assign target is not an identifier, got {:?}",
                id.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_assign_add(&mut self) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let id = self.bx.threads.cur().pop_stack_value();
        if let Some(id) = id.as_id() {
            let key: ScriptValue = id.into();
            let Some(&scope) = self.bx.threads.cur_ref().scopes.last() else {
                self.bail("scopes empty in handle_assign_add");
                return;
            };
            // Single chain walk for the read+write pair; the two-walk path
            // only remains for vec2-vec hits and the not-found error.
            match self.bx.heap.scope_map_owner(scope, key) {
                Ok((owner, old_value)) => {
                    if old_value.is_err() {
                        self.bx.threads.cur().push_stack_unchecked(old_value);
                    } else if old_value.is_string_like() || value.is_string_like() {
                        let str = self.bx.heap.new_string_concat(old_value, value);
                        if self.bx.heap.allocation_error_pending { return; }
                        self.bx.heap.scope_write_in_map(
                            owner,
                            key,
                            str.into(),
                            self.bx.threads.cur().trap.pass(),
                        );
                        self.bx.threads.cur().push_stack_unchecked(NIL);
                    } else {
                        let ip = self.bx.threads.cur_ref().trap.ip;
                        let fa = self.bx.heap.cast_to_f64(old_value, ip);
                        let fb = self.bx.heap.cast_to_f64(value, ip);
                        let value = self.bx.heap.scope_write_in_map(
                            owner,
                            key,
                            ScriptValue::from_f64_traced_nan(fa + fb, ip),
                            self.bx.threads.cur().trap.pass(),
                        );
                        self.bx.threads.cur().push_stack_unchecked(value);
                    }
                }
                Err(true) => {
                    // visible only via a vec2 vec: preserve read-ok/write-error
                    let old_value = self.bx.threads.cur().scope_value(&self.bx.heap, id);
                    if old_value.is_err() {
                        self.bx.threads.cur().push_stack_unchecked(old_value);
                    } else if old_value.is_string_like() || value.is_string_like() {
                        let str = self.bx.heap.new_string_concat(old_value, value);
                        if self.bx.heap.allocation_error_pending { return; }
                        self.bx
                            .threads
                            .cur()
                            .set_scope_value(&mut self.bx.heap, id, str.into());
                        self.bx.threads.cur().push_stack_unchecked(NIL);
                    } else {
                        let ip = self.bx.threads.cur_ref().trap.ip;
                        let fa = self.bx.heap.cast_to_f64(old_value, ip);
                        let fb = self.bx.heap.cast_to_f64(value, ip);
                        let value = self.bx.threads.cur().set_scope_value(
                            &mut self.bx.heap,
                            id,
                            ScriptValue::from_f64_traced_nan(fa + fb, ip),
                        );
                        self.bx.threads.cur().push_stack_unchecked(value);
                    }
                }
                Err(false) => {
                    let value = script_err_not_found!(
                        self.bx.threads.cur_ref().trap,
                        "variable {} not found in scope{}",
                        id,
                        crate::suggest::suggest_scope_var(&self.bx.heap, scope, id)
                    );
                    self.bx.threads.cur().push_stack_unchecked(value);
                }
            }
        } else {
            let value = script_err_immutable!(
                self.bx.threads.cur_ref().trap,
                "+= target is not an identifier, got {:?}",
                id.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    /// ASSIGN_IFNIL - lazy evaluation: checks if scope var is nil
    /// Stack: [id] -> [id] (continue) or [] (jump)
    /// If scope[id] is NOT nil: pop id, push nil, jump to skip RHS
    /// If scope[id] IS nil: leave id on stack, continue to evaluate RHS then ASSIGN
    pub(crate) fn handle_assign_ifnil(&mut self, opargs: OpcodeArgs) {
        let id = self.bx.threads.cur().peek_stack_value();
        if let Some(id_val) = id.as_id() {
            let va = self.bx.threads.cur().scope_value(&self.bx.heap, id_val);
            if !va.is_err() && !va.is_nil() {
                // Value is NOT nil - skip the RHS evaluation
                // Pop the id from stack and push nil as result
                self.bx.threads.cur().pop_stack_value();
                self.bx.threads.cur().push_stack_unchecked(NIL);
                // Jump past the RHS and ASSIGN
                self.bx.threads.cur().trap.goto_rel(opargs.to_u32());
            } else {
                // Value IS nil - continue to evaluate RHS
                // Leave id on stack for ASSIGN to use later
                self.bx.threads.cur().trap.goto_next();
            }
        } else {
            // Not an identifier - error
            self.bx.threads.cur().pop_stack_value();
            let value = script_err_immutable!(
                self.bx.threads.cur_ref().trap,
                "?= target is not an identifier, got {:?}",
                id.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
            self.bx.threads.cur().trap.goto_next();
        }
    }

    // ASSIGN FIELD handlers

    pub(crate) fn handle_assign_field(&mut self) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let field = self.bx.threads.cur().pop_stack_value();
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(obj) = object.as_object() {
            let value =
                self.bx
                    .heap
                    .set_value(obj, field, value, self.bx.threads.cur().trap.pass());
            self.bx.threads.cur().push_stack_unchecked(value);
        } else {
            let value = script_err_wrong_value!(
                self.bx.threads.cur_ref().trap,
                "cannot assign field {:?} on {:?} (not an object)",
                field,
                object.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_assign_field_add(&mut self) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let field = self.bx.threads.cur().pop_stack_value();
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(obj) = object.as_object() {
            let old_value = self
                .bx
                .heap
                .value(obj, field, self.bx.threads.cur().trap.pass());
            if old_value.is_string_like() || value.is_string_like() {
                let str = self.bx.heap.new_string_concat(old_value, value);
                if self.bx.heap.allocation_error_pending { return; }
                let value = self.bx.heap.set_value(
                    obj,
                    field,
                    str.into(),
                    self.bx.threads.cur().trap.pass(),
                );
                self.bx.threads.cur().push_stack_unchecked(value);
            } else {
                let ip = self.bx.threads.cur_ref().trap.ip;
                let fa = self.bx.heap.cast_to_f64(old_value, ip);
                let fb = self.bx.heap.cast_to_f64(value, ip);
                let value = self.bx.heap.set_value(
                    obj,
                    field,
                    ScriptValue::from_f64_traced_nan(fa + fb, ip),
                    self.bx.threads.cur().trap.pass(),
                );
                self.bx.threads.cur().push_stack_unchecked(value);
            }
        } else {
            let value = script_err_immutable!(
                self.bx.threads.cur_ref().trap,
                "cannot += field {:?} on {:?} (not an object)",
                field,
                object.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_assign_field_ifnil(&mut self) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let field = self.bx.threads.cur().pop_stack_value();
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(obj) = object.as_object() {
            let old_value = self
                .bx
                .heap
                .value(obj, field, self.bx.threads.cur().trap.pass());
            if old_value.is_err() || old_value.is_nil() {
                let value =
                    self.bx
                        .heap
                        .set_value(obj, field, value, self.bx.threads.cur().trap.pass());
                self.bx.threads.cur().push_stack_unchecked(value);
            } else {
                self.bx.threads.cur().push_stack_unchecked(NIL);
            }
        } else {
            let value = script_err_wrong_value!(
                self.bx.threads.cur_ref().trap,
                "cannot ?= field {:?} on {:?} (not an object)",
                field,
                object.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    // ASSIGN INDEX handlers

    pub(crate) fn handle_assign_index(&mut self) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let index = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        // Escaped ids (@x) from variables need to be unescaped for use as property keys
        let index = if index.is_escaped_id() {
            ScriptValue::from_id(index.as_id().unwrap())
        } else {
            index
        };
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(obj) = object.as_object() {
            let value =
                self.bx
                    .heap
                    .set_value(obj, index, value, self.bx.threads.cur().trap.pass());
            self.bx.threads.cur().push_stack_unchecked(value);
        } else if let Some(arr) = object.as_array() {
            let Some(index) = self.checked_array_index(index) else {
                return;
            };
            self.bx
                .heap
                .set_array_index(arr, index, value, self.bx.threads.cur().trap.pass());
            self.bx.threads.cur().push_stack_unchecked(value);
        } else {
            let value = script_err_wrong_value!(
                self.bx.threads.cur_ref().trap,
                "cannot assign index {:?} on {:?} (not an object/array)",
                index,
                object.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_assign_index_add(&mut self) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let index = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(obj) = object.as_object() {
            let old_value = self
                .bx
                .heap
                .value(obj, index, self.bx.threads.cur().trap.pass());
            if old_value.is_string_like() || value.is_string_like() {
                let str = self.bx.heap.new_string_concat(old_value, value);
                if self.bx.heap.allocation_error_pending { return; }
                let value = self.bx.heap.set_value(
                    obj,
                    index,
                    str.into(),
                    self.bx.threads.cur().trap.pass(),
                );
                self.bx.threads.cur().push_stack_unchecked(value);
            } else {
                let ip = self.bx.threads.cur_ref().trap.ip;
                let fa = self.bx.heap.cast_to_f64(old_value, ip);
                let fb = self.bx.heap.cast_to_f64(value, ip);
                let value = self.bx.heap.set_value(
                    obj,
                    index,
                    ScriptValue::from_f64_traced_nan(fa + fb, ip),
                    self.bx.threads.cur().trap.pass(),
                );
                self.bx.threads.cur().push_stack_unchecked(value);
            }
        } else if let Some(arr) = object.as_array() {
            let Some(index) = self.checked_array_index(index) else {
                return;
            };
            let old_value = self
                .bx
                .heap
                .array_index(arr, index, self.bx.threads.cur().trap.pass());
            if old_value.is_string_like() || value.is_string_like() {
                let str = self.bx.heap.new_string_concat(old_value, value);
                if self.bx.heap.allocation_error_pending { return; }
                let value = self.bx.heap.set_array_index(
                    arr,
                    index,
                    str.into(),
                    self.bx.threads.cur().trap.pass(),
                );
                self.bx.threads.cur().push_stack_unchecked(value);
            } else {
                let ip = self.bx.threads.cur_ref().trap.ip;
                let fa = self.bx.heap.cast_to_f64(old_value, ip);
                let fb = self.bx.heap.cast_to_f64(value, ip);
                let value = self.bx.heap.set_array_index(
                    arr,
                    index,
                    ScriptValue::from_f64_traced_nan(fa + fb, ip),
                    self.bx.threads.cur().trap.pass(),
                );
                self.bx.threads.cur().push_stack_unchecked(value);
            }
        } else {
            let value = script_err_immutable!(
                self.bx.threads.cur_ref().trap,
                "cannot += index {:?} on {:?} (not an object/array)",
                index,
                object.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_assign_index_ifnil(&mut self) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let index = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(obj) = object.as_object() {
            let old_value = self
                .bx
                .heap
                .value(obj, index, self.bx.threads.cur().trap.pass());
            if old_value.is_err() || old_value.is_nil() {
                let value =
                    self.bx
                        .heap
                        .set_value(obj, index, value, self.bx.threads.cur().trap.pass());
                self.bx.threads.cur().push_stack_unchecked(value);
            } else {
                self.bx.threads.cur().push_stack_unchecked(NIL);
            }
        } else if let Some(arr) = object.as_array() {
            let Some(index) = self.checked_array_index(index) else {
                return;
            };
            let old_value = self
                .bx
                .heap
                .array_index(arr, index, self.bx.threads.cur().trap.pass());
            if old_value.is_err() || old_value.is_nil() {
                let value = self.bx.heap.set_array_index(
                    arr,
                    index,
                    value,
                    self.bx.threads.cur().trap.pass(),
                );
                self.bx.threads.cur().push_stack_unchecked(value);
            } else {
                self.bx.threads.cur().push_stack_unchecked(NIL);
            }
        } else {
            let value = script_err_wrong_value!(
                self.bx.threads.cur_ref().trap,
                "cannot ?= index {:?} on {:?} (not an object/array)",
                index,
                object.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    // ASSIGN ME handlers

    pub(crate) fn handle_assign_me(&mut self) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let field = self.bx.threads.cur().pop_stack_value();
        if self.bx.threads.cur_ref().call_has_me() {
            let Some(me) = self.bx.threads.cur_ref().mes.last() else {
                self.bail("mes empty in handle_assign_me");
                return;
            };
            match me {
                ScriptMe::Call { args, .. } => {
                    let args = *args;
                    self.bx.heap.named_fn_arg(
                        args,
                        field,
                        value,
                        self.bx.threads.cur().trap.pass(),
                    );
                }
                ScriptMe::Object(obj) => {
                    let obj = *obj;
                    if field.is_string_like() {
                        self.bx.heap.set_string_keys(obj);
                    }
                    self.bx
                        .heap
                        .set_value(obj, field, value, self.bx.threads.cur().trap.pass());
                }
                ScriptMe::Pod { pod, .. } => {
                    let pod = *pod;
                    self.bx.heap.set_pod_field(
                        pod,
                        field,
                        value,
                        self.bx.threads.cur().trap.pass(),
                    );
                }
                ScriptMe::Array(_arr) => {
                    script_err_not_allowed!(
                        self.bx.threads.cur_ref().trap,
                        "named assign {:?} not allowed in array literal context",
                        field
                    );
                }
            }
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_assign_me_vec(&mut self) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let field = self.bx.threads.cur().pop_stack_value();
        if self.bx.threads.cur_ref().call_has_me() {
            let Some(me) = self.bx.threads.cur_ref().mes.last() else {
                self.bail("mes empty in handle_assign_me_vec");
                return;
            };
            match me {
                ScriptMe::Call { args, .. } => {
                    let args = *args;
                    self.bx.heap.named_fn_arg(
                        args,
                        field,
                        value,
                        self.bx.threads.cur().trap.pass(),
                    );
                }
                ScriptMe::Object(obj) => {
                    let obj = *obj;
                    self.set_named_child(obj, field, value);
                }
                ScriptMe::Pod { pod, .. } => {
                    let pod = *pod;
                    self.bx.heap.set_pod_field(
                        pod,
                        field,
                        value,
                        self.bx.threads.cur().trap.pass(),
                    );
                }
                ScriptMe::Array(_arr) => {
                    script_err_not_allowed!(
                        self.bx.threads.cur_ref().trap,
                        "vec assign {:?} not allowed in array literal context",
                        field
                    );
                }
            }
        }
        self.bx.threads.cur().trap.goto_next();
    }

    /// `object.name := value`: replace the named child in place, else append it. An object
    /// (a widget, a template instance) under the name of a declared property of a typed object
    /// is refused instead of being appended where the type never reads it; a plain value
    /// (string, number, @id) stays a named entry beside the children, which hosts read as
    /// metadata (Stage faces: `bind := "node.port"` on a Slider that has its own `bind`).
    fn set_named_child(&mut self, obj: ScriptObject, field: ScriptValue, value: ScriptValue) {
        if let Some(id) = field.unescape_id().as_id() {
            if value.as_object().is_some() && self.bx.heap.field_type_from_type_check(obj, id).is_some() {
                let type_name = self
                    .bx
                    .heap
                    .object_type_name_in_chain(obj)
                    .and_then(|t| t.as_string(|s| s.map(|s| s.to_string())))
                    .unwrap_or_else(|| "its type".to_string());
                script_err_not_allowed!(
                    self.bx.threads.cur_ref().trap,
                    "`{}` is a property of {}, not a child: write `{}: ...` or `{} +: {{...}}`",
                    id,
                    type_name,
                    id,
                    id
                );
                return;
            }
        }
        self.bx
            .heap
            .set_value_vec(obj, field, value, self.bx.threads.cur().trap.pass());
    }

    /// `parent.name := value` through a path: the stack holds [parent, name, value].
    pub(crate) fn handle_assign_field_vec(&mut self) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let field = self.bx.threads.cur().pop_stack_value();
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(obj) = object.as_object() {
            self.set_named_child(obj, field, value);
            self.bx.threads.cur().push_stack_unchecked(NIL);
        } else {
            let value = script_err_wrong_value!(
                self.bx.threads.cur_ref().trap,
                "cannot assign child {:?} on {:?} (not an object)",
                field,
                object.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_assign_me_before_after(&mut self, opcode: Opcode) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let field = self.bx.threads.cur().pop_stack_value();
        let Some(me) = self.bx.threads.cur_ref().mes.last() else {
            self.bail("mes empty in handle_assign_me_before_after");
            return;
        };
        let value = match me {
            ScriptMe::Call { .. } | ScriptMe::Pod { .. } => {
                script_err_not_allowed!(
                    self.bx.threads.cur_ref().trap,
                    "before/after {:?} not allowed in function call arguments",
                    field
                )
            }
            ScriptMe::Object(obj) => {
                let obj = *obj;
                self.bx.heap.vec_insert_value_at(
                    obj,
                    field,
                    value,
                    opcode == Opcode::ASSIGN_ME_BEFORE,
                    self.bx.threads.cur().trap.pass(),
                )
            }
            ScriptMe::Array(_arr) => {
                script_err_not_allowed!(
                    self.bx.threads.cur_ref().trap,
                    "before/after {:?} not allowed in array literal context",
                    field
                )
            }
        };
        self.bx.threads.cur().push_stack_unchecked(value);
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_assign_me_begin(&mut self) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let field = self.bx.threads.cur().pop_stack_value();
        let Some(me) = self.bx.threads.cur_ref().mes.last() else {
            self.bail("mes empty in handle_assign_me_begin");
            return;
        };
        let value = match me {
            ScriptMe::Call { .. } | ScriptMe::Pod { .. } => {
                script_err_not_allowed!(
                    self.bx.threads.cur_ref().trap,
                    "begin {:?} not allowed in function call arguments",
                    field
                )
            }
            ScriptMe::Object(obj) => {
                let obj = *obj;
                self.bx.heap.vec_insert_value_begin(
                    obj,
                    field,
                    value,
                    self.bx.threads.cur().trap.pass(),
                )
            }
            ScriptMe::Array(_arr) => {
                script_err_not_allowed!(
                    self.bx.threads.cur_ref().trap,
                    "begin {:?} not allowed in array literal context",
                    field
                )
            }
        };
        self.bx.threads.cur().push_stack_unchecked(value);
        self.bx.threads.cur().trap.goto_next();
    }

    // Generic assignment operation handlers

    /// The value of a numeric compound assign `old op= value`: integer
    /// `/` and `%` (`int` is `Some(is_rem)`) follow the binary operators on
    /// typed integers and integer vectors; everything else is `f` on floats.
    pub(crate) fn compound_numeric<F>(&mut self, old: ScriptValue, value: ScriptValue, int: Option<bool>, f: F, ip: ScriptIp) -> ScriptValue
    where
        F: FnOnce(f64, f64) -> f64,
    {
        if let Some(rem) = int {
            if let Some(v) = self.int_div_rem(old, value, rem) {
                return v;
            }
        }
        let fa = self.bx.heap.cast_to_f64(old, ip);
        let fb = self.bx.heap.cast_to_f64(value, ip);
        ScriptValue::from_f64_traced_nan(f(fa, fb), ip)
    }

    /// Shared fused read-modify-write for numeric compound scope assigns.
    /// One chain walk locates the slot; the old two-walk path remains as
    /// fallback for vec2-vec visibility and produces identical errors.
    fn scope_rmw_numeric<F>(&mut self, value: ScriptValue, id: crate::makepad_live_id::LiveId, int: Option<bool>, f: F)
    where
        F: FnOnce(f64, f64) -> f64,
    {
        let key: ScriptValue = id.into();
        let Some(&scope) = self.bx.threads.cur_ref().scopes.last() else {
            self.bail("scopes empty in scope_rmw_numeric");
            return;
        };
        match self.bx.heap.scope_map_owner(scope, key) {
            Ok((owner, va)) => {
                if va.is_err() {
                    self.bx.threads.cur().push_stack_unchecked(va);
                } else {
                    let ip = self.bx.threads.cur_ref().trap.ip;
                    let new = self.compound_numeric(va, value, int, f, ip);
                    let value = self.bx.heap.scope_write_in_map(
                        owner,
                        key,
                        new,
                        self.bx.threads.cur().trap.pass(),
                    );
                    self.bx.threads.cur().push_stack_unchecked(value);
                }
            }
            Err(true) => {
                let va = self.bx.threads.cur().scope_value(&self.bx.heap, id);
                if va.is_err() {
                    self.bx.threads.cur().push_stack_unchecked(va);
                } else {
                    let ip = self.bx.threads.cur_ref().trap.ip;
                    let new = self.compound_numeric(va, value, int, f, ip);
                    let value = self.bx.threads.cur().set_scope_value(&mut self.bx.heap, id, new);
                    self.bx.threads.cur().push_stack_unchecked(value);
                }
            }
            Err(false) => {
                let value = script_err_not_found!(
                    self.bx.threads.cur_ref().trap,
                    "variable {} not found in scope{}",
                    id,
                    crate::suggest::suggest_scope_var(&self.bx.heap, scope, id)
                );
                self.bx.threads.cur().push_stack_unchecked(value);
            }
        }
    }

    pub fn handle_f64_scope_assign_op<F>(&mut self, f: F)
    where
        F: FnOnce(f64, f64) -> f64,
    {
        self.handle_f64_scope_assign_op_int(None, f)
    }

    /// `handle_f64_scope_assign_op` with `int = Some(is_rem)` for `/=` and `%=`.
    pub fn handle_f64_scope_assign_op_int<F>(&mut self, int: Option<bool>, f: F)
    where
        F: FnOnce(f64, f64) -> f64,
    {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let id = self.bx.threads.cur().pop_stack_value();
        if let Some(id) = id.as_id() {
            self.scope_rmw_numeric(value, id, int, f);
        } else {
            let value = script_err_immutable!(
                self.bx.threads.cur_ref().trap,
                "compound assignment target is not an identifier, got {:?}",
                id.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub fn handle_fu64_scope_assign_op<F>(&mut self, f: F)
    where
        F: FnOnce(u64, u64) -> u64,
    {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let id = self.bx.threads.cur().pop_stack_value();
        if let Some(id) = id.as_id() {
            self.scope_rmw_numeric(value, id, None, |a, b| f(a as u64, b as u64) as f64);
        } else {
            let value = script_err_immutable!(
                self.bx.threads.cur_ref().trap,
                "bitwise compound assignment target is not an identifier, got {:?}",
                id.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub fn handle_f64_field_assign_op<F>(&mut self, f: F)
    where
        F: FnOnce(f64, f64) -> f64,
    {
        self.handle_f64_field_assign_op_int(None, f)
    }

    /// `handle_f64_field_assign_op` with `int = Some(is_rem)` for `/=` and `%=`.
    pub fn handle_f64_field_assign_op_int<F>(&mut self, int: Option<bool>, f: F)
    where
        F: FnOnce(f64, f64) -> f64,
    {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let field = self.bx.threads.cur().pop_stack_value();
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(obj) = object.as_object() {
            let old_value = self
                .bx
                .heap
                .value(obj, field, self.bx.threads.cur().trap.pass());
            let ip = self.bx.threads.cur_ref().trap.ip;
            let new = self.compound_numeric(old_value, value, int, f, ip);
            let value = self.bx.heap.set_value(
                obj,
                field,
                new,
                self.bx.threads.cur().trap.pass(),
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        } else {
            let value = script_err_immutable!(
                self.bx.threads.cur_ref().trap,
                "field compound assignment on {:?} (not an object)",
                object.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub fn handle_fu64_field_assign_op<F>(&mut self, f: F)
    where
        F: FnOnce(u64, u64) -> u64,
    {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let field = self.bx.threads.cur().pop_stack_value();
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(obj) = object.as_object() {
            let old_value = self
                .bx
                .heap
                .value(obj, field, self.bx.threads.cur().trap.pass());
            let ip = self.bx.threads.cur_ref().trap.ip;
            let fa = self.bx.heap.cast_to_f64(old_value, ip) as u64;
            let fb = self.bx.heap.cast_to_f64(value, ip) as u64;
            let value = self.bx.heap.set_value(
                obj,
                field,
                ScriptValue::from_f64_traced_nan(f(fa, fb) as f64, ip),
                self.bx.threads.cur().trap.pass(),
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        } else {
            let value = script_err_immutable!(
                self.bx.threads.cur_ref().trap,
                "field bitwise compound assignment on {:?} (not an object)",
                object.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub fn handle_f64_index_assign_op<F>(&mut self, f: F)
    where
        F: FnOnce(f64, f64) -> f64,
    {
        self.handle_f64_index_assign_op_int(None, f)
    }

    /// `handle_f64_index_assign_op` with `int = Some(is_rem)` for `/=` and `%=`.
    pub fn handle_f64_index_assign_op_int<F>(&mut self, int: Option<bool>, f: F)
    where
        F: FnOnce(f64, f64) -> f64,
    {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let index = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(obj) = object.as_object() {
            let old_value = self
                .bx
                .heap
                .value(obj, index, self.bx.threads.cur().trap.pass());
            let ip = self.bx.threads.cur_ref().trap.ip;
            let new = self.compound_numeric(old_value, value, int, f, ip);
            let value = self.bx.heap.set_value(
                obj,
                index,
                new,
                self.bx.threads.cur().trap.pass(),
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        } else if let Some(arr) = object.as_array() {
            let Some(index) = self.checked_array_index(index) else {
                return;
            };
            let old_value = self
                .bx
                .heap
                .array_index(arr, index, self.bx.threads.cur().trap.pass());
            let ip = self.bx.threads.cur_ref().trap.ip;
            let new = self.compound_numeric(old_value, value, int, f, ip);
            let value = self.bx.heap.set_array_index(
                arr,
                index,
                new,
                self.bx.threads.cur().trap.pass(),
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        } else {
            let value = script_err_immutable!(
                self.bx.threads.cur_ref().trap,
                "index compound assignment on {:?} (not an object/array)",
                object.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub fn handle_fu64_index_assign_op<F>(&mut self, f: F)
    where
        F: FnOnce(u64, u64) -> u64,
    {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let index = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(obj) = object.as_object() {
            let old_value = self
                .bx
                .heap
                .value(obj, index, self.bx.threads.cur().trap.pass());
            let ip = self.bx.threads.cur_ref().trap.ip;
            let fa = self.bx.heap.cast_to_f64(old_value, ip) as u64;
            let fb = self.bx.heap.cast_to_f64(value, ip) as u64;
            let value = self.bx.heap.set_value(
                obj,
                index,
                ScriptValue::from_f64_traced_nan(f(fa, fb) as f64, ip),
                self.bx.threads.cur().trap.pass(),
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        } else if let Some(arr) = object.as_array() {
            let Some(index) = self.checked_array_index(index) else {
                return;
            };
            let old_value = self
                .bx
                .heap
                .array_index(arr, index, self.bx.threads.cur().trap.pass());
            let ip = self.bx.threads.cur_ref().trap.ip;
            let fa = self.bx.heap.cast_to_f64(old_value, ip) as u64;
            let fb = self.bx.heap.cast_to_f64(value, ip) as u64;
            let value = self.bx.heap.set_array_index(
                arr,
                index,
                ScriptValue::from_f64_traced_nan(f(fa, fb) as f64, ip),
                self.bx.threads.cur().trap.pass(),
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        } else {
            let value = script_err_immutable!(
                self.bx.threads.cur_ref().trap,
                "index bitwise compound assignment on {:?} (not an object/array)",
                object.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }
}
