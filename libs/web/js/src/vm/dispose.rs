//! The run-time half of `using` and `await using` (`compiler/using.rs`).
//!
//! A region's resources sit in an internal array in one of its frame's
//! locals: element 0 holds the `needsAwait` (1) and `hasAwaited` (2) flags of
//! `DisposeResources`, and each resource follows as a value, its dispose
//! method and a hint.

use super::*;
use crate::builtins::disposable::{dispose_method, merge};

/// The hint of a `using` resource.
const SYNC: i32 = 0;
/// An `await using` resource whose `@@asyncDispose` result is awaited.
const ASYNC: i32 = 1;
/// An `await using` resource that only has `@@dispose`: it is called, and
/// `undefined` is awaited whatever it returned.
const ASYNC_FALLBACK: i32 = 2;

const NEEDS_AWAIT: i32 = 1;
const HAS_AWAITED: i32 = 2;

impl JsContext<'_> {
    /// `Op::UsingAdd`: `AddDisposableResource` for the value on top of the
    /// stack. A value that cannot be disposed is a TypeError here, at the
    /// declaration.
    pub(super) fn using_add(&mut self, list_at: usize, is_async: bool) -> JsResult<()> {
        let value = *self.vm.stack.last().expect("resource");
        let mark = self.root_mark();
        let found = dispose_method(self, value, is_async);
        self.root_reset(mark);
        let Some((method, awaited)) = found? else { return Ok(()) };
        let hint = match (is_async, awaited) {
            (false, _) => SYNC,
            (true, true) => ASYNC,
            (true, false) => ASYNC_FALLBACK,
        };
        let list = self.vm.stack[list_at].as_obj().expect("resource list");
        let value = if value.is_nullish() { JsValue::UNDEFINED } else { value };
        // The triple goes in whole or not at all: both checks come before
        // the list changes, so no failure leaves `dispose_next` a torn one.
        let triple = [value, method, JsValue::from_i32(hint)];
        let bytes = std::mem::size_of_val(&triple);
        self.vm.check_alloc(bytes)?;
        let ObjectKind::Array { elements, len, .. } = &mut self.vm.heap.obj_mut(list).kind else { unreachable!("resource list") };
        let Some(next) = len.checked_add(triple.len() as u32) else {
            return Err(self.vm.range_error("Invalid array length"));
        };
        elements.extend(triple);
        *len = next;
        self.vm.heap.note_alloc(bytes);
        Ok(())
    }

    /// `Op::DisposeNext`: one turn of the loop of `DisposeResources`. Pushes
    /// a value and a tag: 0 when no resource is left, 1 after a disposal
    /// that needs no await, 2 when the value is to be awaited.
    pub(super) fn dispose_next(&mut self, list_at: usize) -> JsResult<()> {
        let list = self.vm.stack[list_at].as_obj().expect("resource list");
        let (value, tag) = loop {
            self.vm.tick()?;
            let ObjectKind::Array { elements, .. } = &mut self.vm.heap.obj_mut(list).kind else { unreachable!() };
            let flags = elements[0].as_int().unwrap_or(0);
            let set_flags = |elements: &mut Vec<JsValue>, flags: i32| elements[0] = JsValue::from_i32(flags);
            let pending_await = flags & NEEDS_AWAIT != 0 && flags & HAS_AWAITED == 0;
            let len = elements.len();
            if len < 4 {
                // The await a skipped `null` resource still owes.
                if pending_await {
                    set_flags(elements, flags | HAS_AWAITED);
                    break (JsValue::UNDEFINED, 2);
                }
                break (JsValue::UNDEFINED, 0);
            }
            let (value, method, hint) = (elements[len - 3], elements[len - 2], elements[len - 1].as_int().unwrap_or(SYNC));
            if hint == SYNC && pending_await {
                // It is paid before the next sync resource; that one stays.
                set_flags(elements, flags & !NEEDS_AWAIT);
                break (JsValue::UNDEFINED, 2);
            }
            elements.truncate(len - 3);
            if method.is_undefined() {
                set_flags(elements, flags | NEEDS_AWAIT);
                continue;
            }
            self.vm.sync_array_len(list);
            // The call keeps `method` and `value` on the stack, so alive.
            let result = self.call(method, value, &[]);
            if hint == SYNC {
                break (result?, 1);
            }
            let awaited = match (hint, result) {
                (ASYNC, result) => result?,
                (_, Ok(_)) => JsValue::UNDEFINED,
                // The fallback's throw is the rejection of what is awaited.
                (_, Err(e)) => crate::builtins::disposable::rejected(self, e)?,
            };
            if let ObjectKind::Array { elements, .. } = &mut self.vm.heap.obj_mut(list).kind {
                let flags = elements[0].as_int().unwrap_or(0);
                elements[0] = JsValue::from_i32(flags | HAS_AWAITED);
            }
            break (awaited, 2);
        };
        self.vm.sync_array_len(list);
        self.vm.stack.extend([value, JsValue::from_i32(tag)]);
        Ok(())
    }

    /// `Op::DisposeMerge`: a disposal threw. Over a pending throw the two
    /// become a `SuppressedError`; any other pending completion is replaced.
    pub(super) fn dispose_merge(&mut self, kind_at: usize, value_at: usize) {
        let thrown = self.vm.stack.pop().expect("thrown value");
        let pending = (self.vm.stack[kind_at].as_int() == Some(1)).then(|| self.vm.stack[value_at]);
        self.vm.stack[value_at] = merge(self.vm, pending, thrown);
        self.vm.stack[kind_at] = JsValue::from_i32(1);
    }
}
