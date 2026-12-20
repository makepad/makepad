use makepad_msh_core::{EvalErr, MshValue};
use makepad_script::{LiveId, NoTrap, ScriptHeap, ScriptValue, ScriptVm, NIL};
use std::collections::HashSet;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

/// A script can construct a graph with cycles or exponentially many paths
/// in very few instructions. Charge the expanded shell value to the same
/// byte budget as the script, and bound recursive conversion on both sides.
pub struct Conversion<'a> {
    pub cancel: &'a AtomicBool,
    pub remaining: usize,
    pub depth: u32,
}

impl Conversion<'_> {
    fn charge(&mut self, bytes: usize) -> Result<(), EvalErr> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(EvalErr("cancelled".into()));
        }
        self.remaining = self.remaining.checked_sub(bytes)
            .ok_or_else(|| EvalErr("Splash value exceeds conversion byte budget".into()))?;
        Ok(())
    }

    fn enter(&mut self) -> Result<(), EvalErr> {
        self.depth = self.depth.checked_sub(1)
            .ok_or_else(|| EvalErr("Splash value nesting exceeds conversion stack budget".into()))?;
        self.charge(std::mem::size_of::<MshValue>())
    }

    pub fn input(&mut self, vm: &mut ScriptVm, value: &MshValue) -> Result<ScriptValue, EvalErr> {
        self.enter()?;
        let out = match value {
            MshValue::Unit | MshValue::Null => NIL,
            MshValue::Bool(b) => ScriptValue::from_bool(*b),
            MshValue::I64(n) => {
                let ty = vm.pod_builtins().pod_i64;
                vm.heap_mut().new_scalar_pod(ty, *n as u64).into()
            }
            MshValue::U64(n) => {
                let ty = vm.pod_builtins().pod_u64;
                vm.heap_mut().new_scalar_pod(ty, *n).into()
            }
            MshValue::F64(n) => ScriptValue::from_f64(*n),
            MshValue::Text(s) => {
                self.charge(s.len())?;
                vm.new_string(s)
            }
            MshValue::Path(path) => {
                // Script data cannot mint or return provider authority.
                let text = path.path.to_str().ok_or_else(|| EvalErr("path is not UTF-8".into()))?;
                self.charge(text.len())?;
                vm.new_string(text)
            }
            MshValue::Bytes(bytes) => {
                self.charge(bytes.len())?;
                vm.heap_mut().new_array_from_slice_u8(bytes).into()
            }
            MshValue::Record(fields) => {
                let object = vm.new_object();
                for (key, v) in fields.iter() {
                    self.charge(key.len())?;
                    let field = name(key)?;
                    let value = self.input(vm, v)?;
                    vm.set_value_def(object, field, value);
                }
                object.into()
            }
            MshValue::List(items) => {
                let array = vm.heap_mut().new_array();
                for item in items.iter() {
                    let child = self.input(vm, item)?;
                    vm.heap_mut().array_push(array, child, NoTrap);
                }
                array.into()
            }
            MshValue::Table(batch) => {
                let array = vm.heap_mut().new_array();
                for row in &batch.rows {
                    let child = self.input(vm, &batch.record(row))?;
                    vm.heap_mut().array_push(array, child, NoTrap);
                }
                array.into()
            }
            MshValue::Artifact(_) => return Err(EvalErr("render artifacts cannot enter Splash".into())),
        };
        if vm.heap().allocation_error_pending() {
            return Err(EvalErr("Splash input allocation failed".into()));
        }
        self.depth += 1;
        Ok(out)
    }

    fn text(&mut self, heap: &ScriptHeap, v: ScriptValue) -> Result<Arc<str>, EvalErr> {
        if let Some(id) = v.as_id() {
            return id.as_string(|s| {
                let key = s.ok_or_else(|| EvalErr("unresolved Splash identifier".into()))?;
                self.charge(key.len())?;
                Ok(Arc::from(key))
            });
        }
        heap.string_with(v, |_, text| {
            self.charge(text.len())?;
            Ok(Arc::from(text))
        }).ok_or_else(|| EvalErr("expected a text field name".into()))?
    }

    pub fn output(&mut self, heap: &ScriptHeap, value: ScriptValue) -> Result<MshValue, EvalErr> {
        self.convert(heap, value, &mut HashSet::new())
    }

    fn convert(&mut self, heap: &ScriptHeap, v: ScriptValue, active: &mut HashSet<ScriptValue>)
        -> Result<MshValue, EvalErr>
    {
        self.enter()?;
        let value = if v.is_nil() {
            MshValue::Null
        } else if let Some(b) = v.as_bool() {
            MshValue::Bool(b)
        } else if let Some(n) = heap.pod_scalar_u64(v).or_else(|| v.as_u40()) {
            MshValue::U64(n)
        } else if let Some(n) = heap.pod_scalar_i64(v) {
            MshValue::I64(n)
        } else if let Some(n) = v.as_number().or_else(|| heap.pod_scalar_number(v)) {
            MshValue::F64(n)
        } else if v.is_string_like() || v.is_id() {
            MshValue::Text(self.text(heap, v)?)
        } else if !active.insert(v) {
            return Err(EvalErr("cyclic Splash value".into()));
        } else if let Some(array) = v.as_array() {
            let result = if let Some(bytes) = heap.array_u8(array) {
                self.charge(bytes.len())?;
                MshValue::Bytes(Arc::from(bytes))
            } else {
                let mut items = Vec::new();
                for i in 0..heap.array_len(array) {
                    items.push(self.convert(heap, heap.array_index(array, i, NoTrap), active)?);
                }
                MshValue::List(items.into())
            };
            active.remove(&v);
            result
        } else if let Some(object) = v.as_object() {
            if heap.is_fn(object) || heap.vec_len(object) != 0 {
                return Err(EvalErr("expected a plain Splash record".into()));
            }
            let mut fields = Vec::new();
            for entry in heap.map_entries_ordered(object) {
                let key = self.text(heap, entry.key)?;
                fields.push((key, self.convert(heap, entry.value, active)?));
            }
            active.remove(&v);
            MshValue::Record(fields.into())
        } else {
            return Err(EvalErr("unsupported Splash result".into()));
        };
        self.depth += 1;
        Ok(value)
    }
}

pub fn name(text: &str) -> Result<LiveId, EvalErr> {
    LiveId::from_str_with_lut(text).map_err(|_| EvalErr("Splash field name collision".into()))
}
