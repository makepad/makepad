#![cfg_attr(relax, relax(hot))]

//! Opcode variable and field operations
//!
//! This module contains handle functions for variable declarations (let, var),
//! field access, use statements, object/array construction, logging, and related operations.

use crate::makepad_error_log::*;
use crate::makepad_live_id::*;
use crate::opcode::*;
use crate::thread::*;
use crate::value::*;
use crate::vm::*;
use crate::*;

impl<'a> ScriptVm<'a> {
    // Object/Array begin handlers

    pub(crate) fn handle_begin_proto(&mut self) {
        let ip = self.bx.threads.cur_ref().trap.ip;
        let proto = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let me = self
            .bx
            .heap
            .new_with_proto_checked(proto, self.bx.threads.cur().trap.pass());
        // the construction site: cascade view / doc lookup key
        self.bx.heap.set_made_at(me, ip);
        self.bx.threads.cur().push_me(ScriptMe::Object(me));
        self.bx.threads.cur().trap.goto_next();
    }

    /// What `object.field +: {..}` builds on: the instance copy of what `field` holds (a property,
    /// or a named child), else the type default of a declared property. A name that is neither
    /// is an error naming the object's named children.
    fn slot_proto(&mut self, object: ScriptObject, field: ScriptValue) -> ScriptValue {
        let value =
            self.bx
                .heap
                .proto_field_from_value(object, field, self.bx.threads.cur().trap.pass());
        if self.bx.heap.allocation_error_pending { return NIL; }
        if value.is_nil() || value.is_err() {
            self.bx.threads.cur().trap.err_take();
            if let Some(field_id) = field.as_id() {
                self.bx.heap.proto_field_from_type_check(
                    object,
                    field_id,
                    self.bx.threads.cur().trap.pass(),
                )
            } else {
                NIL
            }
        } else {
            value
        }
    }

    /// Part 1 of proto-inherit (+:) operator.
    pub(crate) fn handle_proto_inherit_read(&mut self) {
        let field = self.bx.threads.cur().peek_stack_value();
        let Some(me) = self.bx.threads.cur_ref().mes.last() else {
            self.bail("mes empty in proto_inherit_read");
            return;
        };
        let proto = if let ScriptMe::Object(object) = me {
            let object = *object;
            self.slot_proto(object, field)
        } else {
            NIL
        };
        if self.bx.heap.allocation_error_pending { return; }
        self.bx.threads.cur().push_stack_unchecked(proto);
        self.bx.threads.cur().trap.goto_next();
    }

    /// Part 1 of `a.b.c +: {..}`: the parent is on the stack under the name.
    pub(crate) fn handle_field_slot_read(&mut self) {
        let field = self.bx.threads.cur().peek_stack_value();
        let object = self.bx.threads.cur().peek_stack_value_at(1);
        let proto = if let Some(object) = object.as_object() {
            self.slot_proto(object, field)
        } else {
            script_err_wrong_value!(
                self.bx.threads.cur_ref().trap,
                "`{:?} +: {{..}}` target is not an object (got {:?})",
                field,
                object.value_type()
            )
        };
        if self.bx.heap.allocation_error_pending { return; }
        self.bx.threads.cur().push_stack_unchecked(proto);
        self.bx.threads.cur().trap.goto_next();
    }

    /// Part 2 of proto-inherit (+:) operator.
    pub(crate) fn handle_proto_inherit_write(&mut self) {
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let field = self.bx.threads.cur().pop_stack_value();
        if let Some(me) = self.bx.threads.cur_ref().mes.last() {
            if let ScriptMe::Object(me_obj) = me {
                let me_obj = *me_obj;
                self.bx
                    .heap
                    .set_inherit_slot(me_obj, field, object, self.bx.threads.cur().trap.pass());
            }
        }
        self.bx.threads.cur().push_stack_unchecked(NIL);
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_scope_inherit_read(&mut self) {
        let id = self.bx.threads.cur().peek_stack_value();
        let proto = if let Some(id) = id.as_id() {
            let value = self.bx.threads.cur().scope_value(&self.bx.heap, id);
            if value.is_nil() || value.is_err() {
                self.bx.threads.cur().trap.err_take();
                NIL
            } else {
                value
            }
        } else {
            NIL
        };
        self.bx.threads.cur().push_stack_unchecked(proto);
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_scope_inherit_write(&mut self) {
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let id = self.bx.threads.cur().pop_stack_value();
        if let Some(id) = id.as_id() {
            self.bx
                .threads
                .cur()
                .set_scope_value(&mut self.bx.heap, id, object);
        }
        self.bx.threads.cur().push_stack_unchecked(NIL);
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_field_inherit_read(&mut self) {
        let field = self.bx.threads.cur().peek_stack_value();
        let object = self.bx.threads.cur().peek_stack_value_at(1);
        let object = if let Some(id) = object.as_id() {
            if !object.is_escaped_id() {
                self.bx.threads.cur().scope_value(&self.bx.heap, id)
            } else {
                object
            }
        } else {
            object
        };
        let proto = if let Some(obj) = object.as_object() {
            let value = self.bx.heap.value(obj, field, NoTrap);
            if value.is_nil() || value.is_err() {
                self.bx.threads.cur().trap.err_take();
                NIL
            } else {
                value
            }
        } else {
            NIL
        };
        self.bx.threads.cur().push_stack_unchecked(proto);
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_field_inherit_write(&mut self) {
        let built_object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let field = self.bx.threads.cur().pop_stack_value();
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(obj) = object.as_object() {
            self.bx
                .heap
                .set_inherit_slot(obj, field, built_object, self.bx.threads.cur().trap.pass());
        }
        self.bx.threads.cur().push_stack_unchecked(NIL);
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_index_inherit_read(&mut self) {
        let index = self.bx.threads.cur().peek_stack_value();
        let object = self.bx.threads.cur().peek_stack_value_at(1);
        let object = if let Some(id) = object.as_id() {
            if !object.is_escaped_id() {
                self.bx.threads.cur().scope_value(&self.bx.heap, id)
            } else {
                object
            }
        } else {
            object
        };
        let proto = if let Some(obj) = object.as_object() {
            let value = self.bx.heap.value(obj, index, NoTrap);
            if value.is_nil() || value.is_err() {
                self.bx.threads.cur().trap.err_take();
                NIL
            } else {
                value
            }
        } else if let Some(arr) = object.as_array() {
            let Some(idx) = self.checked_array_index(index) else {
                return;
            };
            let value = self
                .bx
                .heap
                .array_index(arr, idx, self.bx.threads.cur().trap.pass());
            if value.is_nil() || value.is_err() {
                self.bx.threads.cur().trap.err_take();
                NIL
            } else {
                value
            }
        } else {
            NIL
        };
        self.bx.threads.cur().push_stack_unchecked(proto);
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_index_inherit_write(&mut self) {
        let built_object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let index = self.bx.threads.cur().pop_stack_value();
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(obj) = object.as_object() {
            self.bx
                .heap
                .set_value(obj, index, built_object, self.bx.threads.cur().trap.pass());
        } else if let Some(arr) = object.as_array() {
            let Some(idx) = self.checked_array_index(index) else {
                return;
            };
            self.bx
                .heap
                .set_array_index(arr, idx, built_object, self.bx.threads.cur().trap.pass());
        }
        self.bx.threads.cur().push_stack_unchecked(NIL);
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_end_proto(&mut self) {
        let Some(me) = self.bx.threads.cur().mes.pop() else {
            self.bail("mes empty in end_proto");
            return;
        };
        if let ScriptMe::Object(me) = me {
            self.bx.heap.finalize_maybe_pod_type(
                me,
                &self.bx.code.builtins.pod,
                self.bx.threads.cur().trap.pass(),
            );
        }
        self.bx.threads.cur().push_stack_unchecked(me.into());
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_begin_bare(&mut self) {
        let ip = self.bx.threads.cur_ref().trap.ip;
        let me = self.bx.heap.new_object();
        self.bx.heap.set_made_at(me, ip);
        self.bx.threads.cur().push_me(ScriptMe::Object(me));
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_end_bare(&mut self) {
        let Some(me) = self.bx.threads.cur().mes.pop() else {
            self.bail("mes empty in end_bare");
            return;
        };
        self.bx.threads.cur().push_stack_unchecked(me.into());
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_begin_array(&mut self) {
        let me = self.bx.heap.new_array();
        self.bx.threads.cur().push_me(ScriptMe::Array(me));
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_end_array(&mut self) {
        let Some(me) = self.bx.threads.cur().mes.pop() else {
            self.bail("mes empty in end_array");
            return;
        };
        self.bx.threads.cur().push_stack_unchecked(me.into());
        self.bx.threads.cur().trap.goto_next();
    }

    // Use handler

    pub(crate) fn handle_use(&mut self) {
        let field = self.bx.threads.cur().pop_stack_value();
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(obj) = object.as_object() {
            if field.as_id() == Some(id!(*)) {
                // `use mod.*` takes every system module: the lazy ones are made first
                if obj == self.bx.heap.modules {
                    self.expand_all_lazy();
                }
                let obj_data = &self.bx.heap.objects[obj];
                let mut items: Vec<(LiveId, ScriptValue)> = Vec::with_capacity(obj_data.map.len() + obj_data.vec.len());
                let named = obj_data.map.iter().map(|(k, v)| (*k, *v)).chain(obj_data.vec.iter().map(|item| (item.key, item.value)));
                items.extend(named.filter_map(|(k, v)| Some((k.as_id()?, v))));
                // A module's private keys (`__forms`, `__tag`) are its own: a glob never brings
                // them into a file's scope.
                items.retain(|(id, _)| !self.bx.heap.is_private_name(*id));
                self.bx.threads.cur().def_scope_values(&mut self.bx.heap, &items);
                if obj != self.bx.heap.modules && !self.bx.heap.allocation_error_pending {
                    let scope = *self.bx.threads.cur().scopes.last().unwrap();
                    self.bx.heap.objects[scope].tag.set_globs();
                    let sources = self.bx.heap.glob_sources.entry(scope).or_default();
                    if !sources.contains(&obj) {
                        sources.push(obj);
                    }
                }
            } else {
                let mut value = self
                    .bx
                    .heap
                    .value(obj, field, self.bx.threads.cur().trap.pass());
                if value == NIL && self.expand_lazy_pending() {
                    value = self.bx.heap.value(obj, field, self.bx.threads.cur().trap.pass());
                }
                if !value.is_nil() {
                    if let Some(field) = field.as_id() {
                        self.bx
                            .threads
                            .cur()
                            .def_scope_value(&mut self.bx.heap, field, value);
                    }
                }
            }
        }
        self.bx.threads.cur().trap.goto_next();
    }

    // Field handlers

    pub(crate) fn handle_field(&mut self, opargs: OpcodeArgs) {
        let field = self.bx.threads.cur().pop_stack_value();
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if object.is_reported_err() {
            self.bx.threads.cur().push_stack_unchecked(object);
            self.bx.threads.cur().trap.goto_next();
            return;
        }
        if opargs.without_flags() == OpcodeArgs::OPTIONAL_FIELD {
            // `a.b ?? d`: absent reads as nil, quietly.
            let value = if let Some(obj) = object.as_object() {
                let value = self.bx.heap.value(obj, field, NoTrap);
                if value == NIL && self.expand_lazy_pending() {
                    self.bx.heap.value(obj, field, NoTrap)
                } else {
                    value
                }
            } else if let Some(pod) = object.as_pod() {
                self.bx.heap.pod_read_field(pod, field, &self.bx.code.builtins.pod, NoTrap)
            } else if object.is_nil() || object.is_err() {
                NIL
            } else {
                let field = field.as_id().unwrap_or(id!());
                let type_index = object.value_type().to_redux();
                let getter = self.bx.code.native.borrow().getters[type_index.to_index()].view();
                // SAFETY: as in the plain read below
                let value = self.drive_native(object, move |vm| unsafe { getter.call(vm, object, field) });
                self.sample_budget_now();
                value
            };
            let value = if value.is_err() { NIL } else { value };
            self.bx.threads.cur().push_stack_unchecked(value);
            self.bx.threads.cur().trap.goto_next();
            return;
        }
        if let Some(obj) = object.as_object() {
            if self.bx.literal_trace.is_some() {
                if let Some(key) = field.as_id() {
                    let ip = self.bx.threads.cur_ref().trap.ip;
                    let made = self.bx.heap.made_at(obj);
                    if let Some(trace) = &mut self.bx.literal_trace {
                        trace.field_reads.insert((made, key, ip.body, ip.index));
                    }
                }
            }
            let mut value = self
                .bx
                .heap
                .value(obj, field, self.bx.threads.cur().trap.pass());
            if value == NIL && self.expand_lazy_pending() {
                value = self.bx.heap.value(obj, field, self.bx.threads.cur().trap.pass());
            }
            self.bx.threads.cur().push_stack_unchecked(value);
        } else if let Some(pod) = object.as_pod() {
            let value = self.bx.heap.pod_read_field(
                pod,
                field,
                &self.bx.code.builtins.pod,
                self.bx.threads.cur().trap.pass(),
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        } else {
            let field = field.as_id().unwrap_or(id!());
            let type_index = object.value_type().to_redux();
            // Get the getter pointer and drop the borrow before calling
            let getter = self.bx.code.native.borrow().getters[type_index.to_index()].view();
            // SAFETY: The getter pointer is valid as long as native getters aren't removed during execution
            let ret = self.drive_native(object, move |vm| unsafe { getter.call(vm, object, field) });
            self.sample_budget_now();
            self.bx.threads.cur().push_stack_unchecked(ret);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_field_nil(&mut self) {
        let field = self.bx.threads.cur().pop_stack_value();
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if object.is_reported_err() {
            self.bx.threads.cur().push_stack_unchecked(object);
        } else if let Some(obj) = object.as_object() {
            let mut value = self
                .bx
                .heap
                .value(obj, field, self.bx.threads.cur().trap.pass());
            if value == NIL && self.expand_lazy_pending() {
                value = self.bx.heap.value(obj, field, self.bx.threads.cur().trap.pass());
            }
            self.bx.threads.cur().push_stack_unchecked(value);
        } else {
            self.bx.threads.cur().push_stack_unchecked(NIL);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_me_field(&mut self) {
        let field = self.bx.threads.cur().pop_stack_value();
        let Some(me) = self.bx.threads.cur_ref().mes.last() else {
            self.bail("mes empty in me_field");
            return;
        };
        let value = match me {
            ScriptMe::Array(_) => {
                script_err_not_allowed!(
                    self.bx.threads.cur_ref().trap,
                    "field access {:?} not allowed in array literal context",
                    field
                )
            }
            ScriptMe::Call { args, .. } => {
                let args = *args;
                self.bx
                    .heap
                    .value(args, field, self.bx.threads.cur().trap.pass())
            }
            ScriptMe::Pod { pod, .. } => {
                let pod = *pod;
                self.bx.heap.pod_read_field(
                    pod,
                    field,
                    &self.bx.code.builtins.pod,
                    self.bx.threads.cur().trap.pass(),
                )
            }
            ScriptMe::Object(obj) => {
                let obj = *obj;
                self.bx
                    .heap
                    .value(obj, field, self.bx.threads.cur().trap.pass())
            }
        };
        self.bx.threads.cur().push_stack_value(value);
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_proto_field(&mut self) {
        let field = self.bx.threads.cur().pop_stack_value();
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if object.is_reported_err() {
            self.bx.threads.cur().push_stack_unchecked(object);
        } else if let Some(obj) = object.as_object() {
            let value =
                self.bx
                    .heap
                    .proto_field_from_value(obj, field, self.bx.threads.cur().trap.pass());
            if self.bx.heap.allocation_error_pending { return; }
            if value.is_nil() || value.is_err() {
                self.bx.threads.cur().trap.err_take();
                if let Some(field_id) = field.as_id() {
                    let value = self.bx.heap.proto_field_from_type_check(
                        obj,
                        field_id,
                        self.bx.threads.cur().trap.pass(),
                    );
                    if self.bx.heap.allocation_error_pending { return; }
                    self.bx.threads.cur().push_stack_unchecked(value);
                } else {
                    let value = script_err_not_found!(
                        self.bx.threads.cur_ref().trap,
                        "proto field lookup requires identifier, got {:?}",
                        field.value_type()
                    );
                    self.bx.threads.cur().push_stack_unchecked(value);
                }
            } else {
                self.bx.threads.cur().push_stack_unchecked(value)
            }
        } else {
            let value = script_err_wrong_value!(
                self.bx.threads.cur_ref().trap,
                "proto_field {:?} target is not an object (got {:?})",
                field,
                object.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_pop_to_me(&mut self) {
        self.pop_to_me();
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_me_splat(&mut self) {
        let source = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if !self.bx.threads.cur_ref().call_has_me() {
            self.bx.threads.cur().trap.goto_next();
            return;
        }

        let Some(me) = self.bx.threads.cur_ref().mes.last() else {
            self.bail("mes empty in me_splat");
            return;
        };
        match me {
            ScriptMe::Object(obj) => {
                let obj = *obj;
                if let Some(source_obj) = source.as_object() {
                    self.bx
                        .heap
                        .merge_object(obj, source_obj, self.bx.threads.cur().trap.pass());
                } else if let Some(source_arr) = source.as_array() {
                    let len = self.bx.heap.array_len(source_arr);
                    for i in 0..len {
                        let v = self.bx.heap.array_index(
                            source_arr,
                            i,
                            self.bx.threads.cur().trap.pass(),
                        );
                        self.bx
                            .heap
                            .vec_push(obj, NIL, v, self.bx.threads.cur().trap.pass());
                        if self.bx.heap.allocation_error_pending { return; }
                    }
                }
            }
            ScriptMe::Array(arr) => {
                let arr = *arr;
                if let Some(source_arr) = source.as_array() {
                    self.bx
                        .heap
                        .merge_array(arr, source_arr, self.bx.threads.cur().trap.pass());
                } else if let Some(source_obj) = source.as_object() {
                    self.bx
                        .heap
                        .array_push_vec(arr, source_obj, self.bx.threads.cur().trap.pass());
                }
            }
            ScriptMe::Call { args, .. } => {
                let args = *args;
                if let Some(source_obj) = source.as_object() {
                    let len = self.bx.heap.vec_len(source_obj);
                    for i in 0..len {
                        let kv = self.bx.heap.vec_key_value(
                            source_obj,
                            i,
                            self.bx.threads.cur().trap.pass(),
                        );
                        self.bx.heap.unnamed_fn_arg(
                            args,
                            kv.value,
                            self.bx.threads.cur().trap.pass(),
                        );
                        if self.bx.heap.allocation_error_pending { return; }
                    }
                } else if let Some(source_arr) = source.as_array() {
                    let len = self.bx.heap.array_len(source_arr);
                    for i in 0..len {
                        let v = self.bx.heap.array_index(
                            source_arr,
                            i,
                            self.bx.threads.cur().trap.pass(),
                        );
                        self.bx
                            .heap
                            .unnamed_fn_arg(args, v, self.bx.threads.cur().trap.pass());
                        if self.bx.heap.allocation_error_pending { return; }
                    }
                }
            }
            ScriptMe::Pod { .. } => {
                script_err_not_impl!(
                    self.bx.threads.cur_ref().trap,
                    "splat operator (..) not supported for pod types"
                );
            }
        }
        if !self.bx.heap.allocation_error_pending { self.bx.threads.cur().trap.goto_next(); }
    }

    /// Validate an array/pod index before touching storage, so rejected reads
    /// and writes are atomic: only finite, non-negative, integral numbers in
    /// the representable range are accepted (`as_index` would truncate,
    /// saturate, or turn a non-number into item zero).
    pub(crate) fn checked_array_index(&mut self, index: ScriptValue) -> Option<usize> {
        if let Some(index) = index.checked_index() {
            return Some(index);
        }
        // `int(x)` and the other scalar pod constructors index like the
        // number they hold.
        if let Some(index) = self
            .bx
            .heap
            .pod_scalar_number(index)
            .and_then(|n| ScriptValue::from_f64(n).checked_index())
        {
            return Some(index);
        }
        let error = script_err_invalid_args!(
            self.bx.threads.cur_ref().trap,
            "array index must be a finite nonnegative integer"
        );
        self.bx.threads.cur().push_stack_unchecked(error);
        self.bx.threads.cur().trap.goto_next();
        None
    }

    // Array index handler

    pub(crate) fn handle_array_index(&mut self, opargs: OpcodeArgs) {
        let index = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let object = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if object.is_reported_err() {
            self.bx.threads.cur().push_stack_unchecked(object);
            self.bx.threads.cur().trap.goto_next();
            return;
        }
        if opargs.without_flags() == OpcodeArgs::OPTIONAL_FIELD {
            // `a[i] ?? d`: out of range, not an index, or nothing to index
            // reads as nil, quietly.
            let at = index.checked_index().or_else(|| {
                self.bx.heap.pod_scalar_number(index).and_then(|n| ScriptValue::from_f64(n).checked_index())
            });
            let value = if let Some(obj) = object.as_object() {
                self.bx.heap.value(obj, index, NoTrap)
            } else if let (Some(arr), Some(at)) = (object.as_array(), at) {
                self.bx.heap.array_index(arr, at, NoTrap)
            } else if let (Some(pod), Some(at)) = (object.as_pod(), at) {
                self.bx.heap.pod_array_index(pod, at, &self.bx.code.builtins.pod, NoTrap)
            } else {
                NIL
            };
            let value = if value.is_err() { NIL } else { value };
            self.bx.threads.cur().push_stack_unchecked(value);
            self.bx.threads.cur().trap.goto_next();
            return;
        }

        if let Some(obj) = object.as_object() {
            let nil_on_miss = index.is_string_like() || index.is_object() || index.is_color();
            let value = if nil_on_miss {
                self.bx.heap.value(obj, index, NoTrap)
            } else {
                self.bx
                    .heap
                    .value(obj, index, self.bx.threads.cur().trap.pass())
            };
            // A map lookup with a missing string/object key yields nil (not an error),
            // matching dynamic-map semantics (e.g. `map[key] != nil` membership checks).
            // Integer indexing keeps erroring so index-based iteration still terminates.
            let value = if value.is_err() && nil_on_miss {
                self.bx.threads.cur().trap.err_take();
                NIL
            } else {
                value
            };
            self.bx.threads.cur().push_stack_unchecked(value)
        } else if let Some(arr) = object.as_array() {
            let Some(index) = self.checked_array_index(index) else {
                return;
            };
            let value = self
                .bx
                .heap
                .array_index(arr, index, self.bx.threads.cur().trap.pass());
            self.bx.threads.cur().push_stack_unchecked(value)
        } else if let Some(pod) = object.as_pod() {
            let Some(index) = self.checked_array_index(index) else {
                return;
            };
            let value = self.bx.heap.pod_array_index(
                pod,
                index,
                &self.bx.code.builtins.pod,
                self.bx.threads.cur().trap.pass(),
            );
            self.bx.threads.cur().push_stack_unchecked(value)
        } else {
            let value = script_err_wrong_value!(
                self.bx.threads.cur_ref().trap,
                "cannot index {:?} on {:?} (not an object/array/pod)",
                index,
                object.value_type()
            );
            self.bx.threads.cur().push_stack_unchecked(value);
        }
        self.bx.threads.cur().trap.goto_next();
    }

    // Let handlers

    pub(crate) fn handle_let_dyn(&mut self, opargs: OpcodeArgs) {
        let value = if opargs.is_nil() {
            NIL
        } else {
            self.bx.threads.cur().pop_stack_resolved(&self.bx.heap)
        };
        let id = self.bx.threads.cur().pop_stack_value();
        let id = id.as_id().unwrap_or(id!());
        self.bx.notify_let_hook(id, value);
        self.bx
            .threads
            .cur()
            .def_scope_value(&mut self.bx.heap, id, value);
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_let_typed(&mut self, opargs: OpcodeArgs) {
        let value = if opargs.is_nil() {
            NIL
        } else {
            self.bx.threads.cur().pop_stack_resolved(&self.bx.heap)
        };
        let _ty = self.bx.threads.cur().pop_stack_value();
        let id = self
            .bx
            .threads
            .cur()
            .pop_stack_value()
            .as_id()
            .unwrap_or(id!());
        self.bx.notify_let_hook(id, value);
        self.bx
            .threads
            .cur()
            .def_scope_value(&mut self.bx.heap, id, value);
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_var_dyn(&mut self, opargs: OpcodeArgs) {
        let value = if opargs.is_nil() {
            NIL
        } else {
            self.bx.threads.cur().pop_stack_resolved(&self.bx.heap)
        };
        let id = self.bx.threads.cur().pop_stack_value();
        let id = id.as_id().unwrap_or(id!());
        self.bx.notify_let_hook(id, value);
        self.bx
            .threads
            .cur()
            .def_scope_value(&mut self.bx.heap, id, value);
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_var_typed(&mut self, opargs: OpcodeArgs) {
        let value = if opargs.is_nil() {
            NIL
        } else {
            self.bx.threads.cur().pop_stack_resolved(&self.bx.heap)
        };
        let _ty = self.bx.threads.cur().pop_stack_value();
        let id = self
            .bx
            .threads
            .cur()
            .pop_stack_value()
            .as_id()
            .unwrap_or(id!());
        self.bx.notify_let_hook(id, value);
        self.bx
            .threads
            .cur()
            .def_scope_value(&mut self.bx.heap, id, value);
        self.bx.threads.cur().trap.goto_next();
    }

    // Tree search handler

    pub(crate) fn handle_search_tree(&mut self) {
        self.bx.threads.cur().trap.goto_next();
    }

    // Log handler

    pub(crate) fn handle_log(&mut self) {
        if !self.bx.allow_debug_output {
            let error = script_err_not_allowed!(
                self.bx.threads.cur_ref().trap,
                "direct script logging is disabled by this host"
            );
            self.bx.threads.cur().push_stack_unchecked(error);
            self.bx.threads.cur().trap.goto_next();
            return;
        }
        let value = self.bx.threads.cur().peek_stack_resolved(&self.bx.heap);
        self.log(value);
        self.bx.threads.cur().trap.goto_next();
    }

    // Me/Scope handlers

    pub(crate) fn handle_me(&mut self) {
        let value = if self.bx.threads.cur_ref().call_has_me() {
            match self.bx.threads.cur_ref().mes.last() {
                Some(ScriptMe::Array(arr)) => (*arr).into(),
                Some(ScriptMe::Call { args, .. }) => (*args).into(),
                Some(ScriptMe::Pod { pod, .. }) => (*pod).into(),
                Some(ScriptMe::Object(obj)) => (*obj).into(),
                None => {
                    self.bail("mes empty in me");
                    return;
                }
            }
        } else {
            NIL
        };
        self.bx.threads.cur().push_stack_value(value);
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_scope(&mut self) {
        let Some(&scope) = self.bx.threads.cur().scopes.last() else {
            self.bail("scopes empty in scope");
            return;
        };
        // The scope is now a script value: it escapes, with the scopes it reads through, so no
        // eager free at loop or call exit takes it while the value lives.
        self.bx.heap.ref_object_chain(scope);
        self.bx.threads.cur().push_stack_value(scope.into());
        self.bx.threads.cur().trap.goto_next();
    }

    // Log implementation

    pub fn log(&self, value: ScriptValue) {
        if !self.bx.allow_debug_output {
            return;
        }
        if let Some(loc) = self.bx.code.ip_to_loc(self.bx.threads.cur_ref().trap.ip) {
            if value != NIL {
                if let Some(err_ptr) = value.as_err() {
                    if let Some(loc2) = self.bx.code.ip_to_loc(err_ptr.ip) {
                        let err_queue = self.bx.threads.cur_ref().trap.err_borrow();
                        if let Some(err) = err_queue.iter().find(|e| e.value == value) {
                            log_with_level(
                                &loc.file,
                                loc.line,
                                loc.col,
                                loc.line,
                                loc.col,
                                format!(
                                    "{} ({}:{}) {}",
                                    err.message, err.origin_file, err.origin_line, loc2
                                ),
                                LogLevel::Log,
                            );
                        } else {
                            log_with_level(
                                &loc.file,
                                loc.line,
                                loc.col,
                                loc.line,
                                loc.col,
                                format!("{} {}", value, loc2),
                                LogLevel::Log,
                            );
                        }
                    }
                } else if let Some(nanip) = value.as_f64_traced_nan() {
                    if let Some(loc2) = self.bx.code.ip_to_loc(nanip) {
                        log_with_level(
                            &loc.file,
                            loc.line,
                            loc.col,
                            loc.line,
                            loc.col,
                            format!("{} NaN Traced to {}", value, loc2),
                            LogLevel::Log,
                        );
                    }
                } else {
                    let mut out = String::new();
                    let mut recur = Vec::new();
                    self.bx
                        .heap
                        .to_debug_string(value, &mut recur, &mut out, true, 0);
                    log_with_level(
                        &loc.file,
                        loc.line,
                        loc.col,
                        loc.line,
                        loc.col,
                        format!("{:?}:{out}", value.value_type()),
                        LogLevel::Log,
                    );
                }
            } else {
                log_with_level(
                    &loc.file,
                    loc.line,
                    loc.col,
                    loc.line,
                    loc.col,
                    format!("nil"),
                    LogLevel::Log,
                );
            }
        }
    }

    // Destructuring handlers

    /// DUP - duplicate top of stack
    pub(crate) fn handle_dup(&mut self) {
        let value = self.bx.threads.cur().peek_stack_resolved(&self.bx.heap);
        self.bx.threads.cur().push_stack_unchecked(value);
        self.bx.threads.cur().trap.goto_next();
    }

    /// DROP - discard top of stack
    pub(crate) fn handle_drop(&mut self) {
        self.bx.threads.cur().pop_stack_value();
        self.bx.threads.cur().trap.goto_next();
    }

    /// ARRAY_INDEX_NIL - like ARRAY_INDEX but returns nil instead of error
    /// Stack: [source, index] -> [value_or_nil]
    pub(crate) fn handle_array_index_nil(&mut self) {
        let index = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let source = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);

        let value = if source.is_reported_err() {
            source
        } else if let Some(arr) = source.as_array() {
            let Some(idx) = self.checked_array_index(index) else {
                return;
            };
            // Try to get, return NIL if out of bounds or error
            let result = self
                .bx
                .heap
                .array_index(arr, idx, self.bx.threads.cur().trap.pass());
            if result.is_err() {
                self.bx.threads.cur().trap.err_take(); // Clear the error
                NIL
            } else {
                result
            }
        } else if let Some(obj) = source.as_object() {
            let result = self
                .bx
                .heap
                .value(obj, index, self.bx.threads.cur().trap.pass());
            if result.is_err() {
                self.bx.threads.cur().trap.err_take();
                NIL
            } else {
                result
            }
        } else {
            NIL
        };

        self.bx.threads.cur().push_stack_unchecked(value);
        self.bx.threads.cur().trap.goto_next();
    }

    /// LET_DESTRUCT_ARRAY_EL(index) - destructure array element
    /// Stack: [source, id] -> [source]
    /// Binds: id = source[index] (nil-safe extraction)
    pub(crate) fn handle_let_destruct_array_el(&mut self, opargs: OpcodeArgs) {
        let index = opargs.to_u32() as usize;
        let id = self.bx.threads.cur().pop_stack_value();
        let source = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);

        // Extract value from source array at index (nil-safe)
        let value = if source.is_reported_err() {
            source
        } else if let Some(arr) = source.as_array() {
            let result = self
                .bx
                .heap
                .array_index(arr, index, self.bx.threads.cur().trap.pass());
            if result.is_err() {
                self.bx.threads.cur().trap.err_take();
                NIL
            } else {
                result
            }
        } else if let Some(obj) = source.as_object() {
            let result = self.bx.heap.value(
                obj,
                ScriptValue::from_u32(index as u32),
                self.bx.threads.cur().trap.pass(),
            );
            if result.is_err() {
                self.bx.threads.cur().trap.err_take();
                NIL
            } else {
                result
            }
        } else {
            NIL
        };

        // Bind the value to the identifier
        if let Some(id) = id.as_id() {
            self.bx
                .threads
                .cur()
                .def_scope_value(&mut self.bx.heap, id, value);
        }

        // Push source back on stack for next element
        self.bx.threads.cur().push_stack_unchecked(source);
        self.bx.threads.cur().trap.goto_next();
    }

    /// LET_DESTRUCT_OBJECT_EL - destructure object element
    /// Stack: [source, id] -> [source]
    /// Binds: id = source[id] (nil-safe extraction)
    pub(crate) fn handle_let_destruct_object_el(&mut self) {
        let id = self.bx.threads.cur().pop_stack_value();
        let source = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);

        // Extract value from source object using id as key (nil-safe)
        let value = if source.is_reported_err() {
            source
        } else if let Some(obj) = source.as_object() {
            let result = self.bx.heap.value(obj, id, NoTrap);
            if result.is_err() {
                self.bx.threads.cur().trap.err_take();
                NIL
            } else {
                result
            }
        } else {
            NIL
        };

        // Bind the value to the identifier
        if let Some(id) = id.as_id() {
            self.bx
                .threads
                .cur()
                .def_scope_value(&mut self.bx.heap, id, value);
        }

        // Push source back on stack for next element
        self.bx.threads.cur().push_stack_unchecked(source);
        self.bx.threads.cur().trap.goto_next();
    }
}
