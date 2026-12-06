//! `WeakRef` and `FinalizationRegistry` (ECMA-262 §26.1, §26.2).
//!
//! The collector clears a dead target and moves a dead cell's held value to
//! its registry's `dead` queue (`gc.rs`); the VM then queues one cleanup job
//! per registry (`Vm::collect_garbage`). Nothing here runs per allocation.

use super::collections::can_be_held_weakly;
use super::{arg, constructor, methods};
use crate::atom::Atom;
use crate::error::{JsException, JsResult};
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::collections::VecDeque;

pub struct RegistryData {
    pub cleanup: JsValue,
    pub cells: Vec<RegistryCell>,
    /// Held values of collected targets, oldest first, awaiting the callback.
    pub dead: VecDeque<JsValue>,
}

pub struct RegistryCell {
    pub target: JsValue,
    pub held: JsValue,
    /// `UNDEFINED` when the cell has no unregister token.
    pub token: JsValue,
}

impl RegistryData {
    pub(crate) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.cells.len() * CELL_BYTES + self.dead.len() * std::mem::size_of::<JsValue>()
    }
}

const CELL_BYTES: usize = std::mem::size_of::<RegistryCell>();
const WEAK_REF: usize = 0;
const REGISTRY: usize = 1;

pub(super) fn install(vm: &mut Vm) {
    let ctors: [(&str, crate::vm::NativeCallback); 2] = [("WeakRef", weak_ref), ("FinalizationRegistry", registry)];
    for (i, (name, f)) in ctors.into_iter().enumerate() {
        let proto = vm.new_object();
        vm.realm.weak_protos[i] = proto;
        constructor(vm, name, 1, f, proto);
        let tag = vm.new_string(name);
        vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    }
    methods(vm, vm.realm.weak_protos[WEAK_REF], &[("deref", 0, deref)]);
    methods(vm, vm.realm.weak_protos[REGISTRY], &[("register", 2, register), ("unregister", 1, unregister)]);
    vm.realm.registry_cleanup_fn = vm.new_native_fn("", 0, cleanup, false);
}

/// `AddToKeptObjects`: `v` stays alive until the running job ends.
fn keep(vm: &mut Vm, v: JsValue) {
    if vm.kept_alive.insert(v) {
        vm.heap.note_alloc(2 * std::mem::size_of::<JsValue>());
    }
}

fn weak_ref(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Err(cx.vm.type_error("WeakRef requires new"));
    }
    let target = arg(args, 0);
    if !can_be_held_weakly(cx.vm, target) {
        return Err(cx.vm.type_error("Invalid WeakRef target"));
    }
    let proto = cx.prototype_for_new(nt, cx.vm.realm.weak_protos[WEAK_REF])?;
    keep(cx.vm, target);
    Ok(JsValue::from_obj(cx.vm.alloc_object(Some(proto), ObjectKind::WeakRef { target })))
}

fn deref(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let target = match this.as_obj().map(|o| &cx.vm.heap.obj(o).kind) {
        Some(ObjectKind::WeakRef { target }) => *target,
        _ => return Err(cx.vm.type_error("Incompatible WeakRef receiver")),
    };
    if !target.is_undefined() {
        keep(cx.vm, target);
    }
    Ok(target)
}

fn registry(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Err(cx.vm.type_error("FinalizationRegistry requires new"));
    }
    let cleanup = arg(args, 0);
    if !cx.vm.is_callable(cleanup) {
        return Err(cx.vm.type_error("FinalizationRegistry cleanup must be a function"));
    }
    let proto = cx.prototype_for_new(nt, cx.vm.realm.weak_protos[REGISTRY])?;
    let data = Box::new(RegistryData { cleanup, cells: Vec::new(), dead: VecDeque::new() });
    cx.vm.heap.note_alloc(std::mem::size_of::<RegistryData>());
    Ok(JsValue::from_obj(cx.vm.alloc_object(Some(proto), ObjectKind::FinalizationRegistry(data))))
}

fn receiver(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<ObjId> {
    this.as_obj()
        .filter(|o| matches!(cx.vm.heap.obj(*o).kind, ObjectKind::FinalizationRegistry(_)))
        .ok_or_else(|| cx.vm.type_error("Incompatible FinalizationRegistry receiver"))
}

fn data(vm: &mut Vm, id: ObjId) -> &mut RegistryData {
    match &mut vm.heap.obj_mut(id).kind {
        ObjectKind::FinalizationRegistry(data) => data,
        _ => unreachable!(),
    }
}

fn register(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, this)?;
    let (target, held, token) = (arg(args, 0), arg(args, 1), arg(args, 2));
    if !can_be_held_weakly(cx.vm, target) {
        return Err(cx.vm.type_error("Invalid FinalizationRegistry target"));
    }
    if cx.vm.same_value(target, held) {
        return Err(cx.vm.type_error("A FinalizationRegistry target cannot be its own held value"));
    }
    if !token.is_undefined() && !can_be_held_weakly(cx.vm, token) {
        return Err(cx.vm.type_error("Invalid unregister token"));
    }
    cx.vm.check_alloc(CELL_BYTES)?;
    data(cx.vm, id).cells.push(RegistryCell { target, held, token });
    cx.vm.heap.note_alloc(CELL_BYTES);
    Ok(JsValue::UNDEFINED)
}

fn unregister(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, this)?;
    let token = arg(args, 0);
    if !can_be_held_weakly(cx.vm, token) {
        return Err(cx.vm.type_error("Invalid unregister token"));
    }
    let cells = data(cx.vm, id).cells.len();
    cx.vm.charge_fuel(cells as u64 / 16 + 1)?;
    let registry = data(cx.vm, id);
    registry.cells.retain(|cell| cell.token != token);
    Ok(JsValue::from_bool(registry.cells.len() != cells))
}

/// The cleanup job: `this` is the registry. Calls the callback once per dead
/// held value, oldest first. A throw leaves the rest to a later job.
fn cleanup(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, this)?;
    let mark = cx.root_mark();
    loop {
        // The batch leaves the registry: a collection during a callback then
        // reports only the cells that died since, in a job of their own.
        let registry = data(cx.vm, id);
        let (callback, mut batch) = (registry.cleanup, std::mem::take(&mut registry.dead));
        if batch.is_empty() {
            return Ok(JsValue::UNDEFINED);
        }
        cx.vm.temp_roots.extend(&batch);
        while let Some(held) = batch.pop_front() {
            cx.vm.tick()?;
            let Err(e) = cx.call(callback, JsValue::UNDEFINED, &[held]) else { continue };
            let registry = data(cx.vm, id);
            while let Some(rest) = batch.pop_back() {
                registry.dead.push_front(rest);
            }
            let more = !registry.dead.is_empty() && matches!(e, JsException::Thrown(_));
            let job = cx.vm.realm.registry_cleanup_fn;
            if more && !cx.vm.microtasks.iter().any(|queued| queued.receiver_of(job) == Some(this)) {
                cx.vm.enqueue_call(job, this, Vec::new());
            }
            return Err(e);
        }
        cx.root_reset(mark);
    }
}
