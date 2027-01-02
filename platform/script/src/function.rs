#![cfg_attr(relax, relax(hot))]

use relax_api::relax_api;
use crate::suggest::format_value_type;
use crate::trap::*;
use crate::value::*;
use crate::*;

#[relax_api(plain, run)]
#[derive(Debug, Clone, Copy)]
pub struct NativeId {
    pub index: u32,
}

#[relax_api(plain, run)]
#[derive(Clone)]
pub struct ScriptFnRef(pub(crate) ScriptObjectRef);

impl From<ScriptFnRef> for ScriptValue {
    #[inline]
    fn from(v: ScriptFnRef) -> Self {
        ScriptValue::from_object(v.as_object())
    }
}

impl ScriptFnRef {
    #[inline]
    pub fn as_object(&self) -> ScriptObject {
        self.0.as_object()
    }

    /// See [`ScriptObjectRef::heap_key`]: identifies the heap that minted this fn ref,
    /// so callers can route the call to the VM that owns it.
    #[inline]
    pub fn heap_key(&self) -> usize {
        self.0.heap_key()
    }
}

#[relax_api(plain, run)]
#[derive(Debug, Clone, Copy)]
#[repr(C, u8)]
pub enum ScriptFnPtr {
    Script(ScriptIp),
    Native(NativeId),
}

impl ScriptFnPtr {
    pub fn script_ip(&self) -> Option<ScriptIp> {
        if let Self::Script(ip) = self { Some(*ip) } else { None }
    }
}

impl ScriptRefOptionExt for Option<ScriptFnRef> {
    #[inline]
    fn as_object(&self) -> Option<ScriptObject> {
        if let Some(x) = self {
            Some(x.as_object())
        } else {
            None
        }
    }
}

/// The `index`-th DECLARED parameter of a fn/scope object: its named vec
/// entries, in order. NIL-keyed entries are varargs (`unnamed_fn_arg`) — a
/// closure captures the scope it was minted in, so those can appear ahead of
/// real parameters and must never be mistaken for one.
#[inline]
fn declared_arg(object: &ScriptObjectData, index: usize) -> Option<&ScriptVecValue> {
    let mut left = index;
    for kv in object.vec.iter() {
        if !kv.key.is_nil() {
            if left == 0 {
                return Some(kv);
            }
            left -= 1;
        }
    }
    None
}

#[relax_api(run)]
impl ScriptHeap {
    // Functions

    #[inline]
    #[relax_api(run)]
    pub fn set_fn(&mut self, ptr: ScriptObject, fnptr: ScriptFnPtr) {
        if self.is_allocation_poison_object(ptr) { return; }
        let object = &mut self.objects[ptr];
        object.tag.set_fn(fnptr);
    }

    #[inline]
    pub fn as_fn(&self, ptr: ScriptObject) -> Option<ScriptFnPtr> {
        if self.is_fn(ptr) { Some(self.fn_ptr(ptr)) } else { None }
    }

    /// The pointer of a function object. Call `is_fn` first for arbitrary objects.
    #[inline]
    pub fn fn_ptr(&self, ptr: ScriptObject) -> ScriptFnPtr {
        self.obj_info(ptr).tag.as_fn().expect("expected a function object")
    }

    #[inline]
    pub fn fn_script_ip(&self, ptr: ScriptObject) -> Option<ScriptIp> {
        self.obj_info(ptr).tag.fn_script_ip()
    }

    #[inline]
    pub fn is_fn(&self, ptr: ScriptObject) -> bool {
        self.obj_info(ptr).tag.is_fn()
    }

    #[inline]
    pub fn set_reffed(&mut self, ptr: ScriptObject) {
        self.ref_object_chain(ptr);
    }

    #[inline]
    pub fn parent_as_fn(&self, ptr: ScriptObject) -> Option<ScriptFnPtr> {
        let object = &self.objects[ptr];
        if let Some(ptr) = object.proto.as_object() {
            let fn_object = &self.objects[ptr];
            fn_object.tag.as_fn()
        } else {
            None
        }
    }

    pub fn unnamed_fn_arg(
        &mut self,
        top_ptr: ScriptObject,
        value: ScriptValue,
        trap: ScriptTrap,
    ) -> ScriptValue {
        // Escape barrier at bind time: a closure created inside the call
        // captures the scope via its proto chain, which retains bound arg
        // values past the call — eager-freeing them must be a no-op then.
        self.escape_value(value);
        let object = &self.objects[top_ptr];

        // which arg number?
        let index = object.map_len();

        if let Some(ptr) = object.proto.as_object() {
            let proto_object = &self.objects[ptr];
            // Declared parameters only, same reason as `push_all_fn_args`.
            if let Some(kv) = declared_arg(proto_object, index) {
                let key = kv.key;
                if let Some(def) = declared_arg(&self.objects[top_ptr], index) {
                    if !def.value.is_nil()
                        && def.value.value_type().to_redux() != value.value_type().to_redux()
                    {
                        return script_err_type_mismatch!(
                            trap,
                            "arg {} type mismatch: expected {}, got {}",
                            index,
                            format_value_type(self, def.value),
                            format_value_type(self, value)
                        );
                    }
                }
                self.bind_map_entry(top_ptr, key, value, "binding a function argument");
                return NIL;
            }
        }
        // only allow if we are varargs
        if !self.charge_object_vec_entries(top_ptr, 1, "binding a variadic function argument") {
            return NIL;
        }
        self.objects[top_ptr]
            .vec
            .push(ScriptVecValue { key: NIL, value });
        return NIL;
    }

    pub fn named_fn_arg(
        &mut self,
        top_ptr: ScriptObject,
        key: ScriptValue,
        value: ScriptValue,
        trap: ScriptTrap,
    ) -> ScriptValue {
        // see unnamed_fn_arg: closure capture retains bound args
        self.escape_value(value);
        let object = &self.objects[top_ptr];

        if object.proto.is_reported_err() {
            return object.proto;
        }
        if let Some(ptr) = object.proto.as_object() {
            let object = &self.objects[ptr];
            for kv in object.vec.iter() {
                if kv.key == key {
                    if !kv.value.is_nil()
                        && kv.value.value_type().to_redux() != value.value_type().to_redux()
                    {
                        return script_err_type_mismatch!(
                            trap,
                            "named arg {:?} type mismatch: expected {}, got {}",
                            key,
                            format_value_type(self, kv.value),
                            format_value_type(self, value)
                        );
                    }
                    if !self.charge_object_map_entry(
                        top_ptr,
                        key,
                        "binding a named function argument",
                    ) {
                        return NIL;
                    }
                    self.objects[top_ptr].map_insert(key, value);
                    return NIL;
                }
            }
            return script_err_not_found!(trap, "unknown named arg {:?}", key);
        }
        script_err_unexpected!(trap, "named_fn_arg called without prototype object")
    }

    pub fn push_all_fn_args(
        &mut self,
        top_ptr: ScriptObject,
        args: &[ScriptValue],
        trap: ScriptTrap,
    ) -> ScriptValue {
        if self.is_allocation_poison_object(top_ptr) { return NIL; }
        // see unnamed_fn_arg: closure capture retains bound args
        for value in args {
            self.escape_value(*value);
        }
        let object = &self.objects[top_ptr];
        if let Some(ptr) = object.proto.as_object() {
            for (index, value) in args.iter().enumerate() {
                let object = &self.objects[ptr];
                // Positional args bind to the DECLARED parameters in order.
                // Skip NIL-keyed entries: those are varargs (see
                // `unnamed_fn_arg`), and a closure minted inside a call
                // captures its scope — including any varargs that call
                // received. Indexing the raw vec let such a leftover shadow
                // the closure's own first parameter, so a timer handing a
                // time to a `||` closure broke every callback created in it
                // (typecheck against the leftover, then a bind under its NIL
                // key that left the real parameter unset).
                if let Some(v1) = declared_arg(object, index) {
                    let key = v1.key;
                    if !v1.value.is_nil()
                        && v1.value.value_type().to_redux() != value.value_type().to_redux()
                    {
                        return script_err_type_mismatch!(
                            trap,
                            "arg {} ({:?}) type mismatch: expected {}, got {}",
                            index,
                            key,
                            format_value_type(self, v1.value),
                            format_value_type(self, *value)
                        );
                    }
                    if !self.charge_object_map_entry(
                        top_ptr,
                        key,
                        "binding function arguments",
                    ) {
                        return NIL;
                    }
                    self.objects[top_ptr].map_insert(key, *value);
                } else {
                    if !self.charge_object_vec_entries(top_ptr, 1, "binding variadic function arguments") {
                        return NIL;
                    }
                    self.objects[top_ptr].vec.push(ScriptVecValue {
                        key: NIL,
                        value: *value,
                    });
                }
            }
            return NIL;
        }
        script_err_unexpected!(trap, "push_all_fn_args called without prototype object")
    }
}
