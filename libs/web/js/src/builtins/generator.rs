//! Generator iterator prototypes and the async-from-sync adapter.
use super::iterator::{result, IteratorRecord};
use super::{arg, methods};
use crate::atom::Atom;
use crate::error::{JsException, JsResult};
use crate::object::{AsyncFromSyncData, ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::async_gen::GenResumeKind::{self, *};
use crate::vm::{JsContext, Vm};

pub(super) fn install(vm: &mut Vm) {
    let sync = vm.alloc_object(Some(vm.realm.iterator_proto), ObjectKind::Ordinary);
    let common = vm.new_object();
    let asynchronous = vm.alloc_object(Some(common), ObjectKind::Ordinary);
    let adapter = vm.alloc_object(Some(common), ObjectKind::Ordinary);
    vm.realm.gen_proto = sync;
    vm.realm.async_gen_proto = asynchronous;
    vm.realm.async_iterator_proto = common;
    vm.realm.async_from_sync_proto = adapter;
    install_function_kinds(vm, sync, asynchronous);
    let id = vm.new_native_fn("[Symbol.asyncIterator]", 0, |_, t, _| Ok(t), false);
    vm.define_value(common, Atom::SYM_ASYNC_ITERATOR, JsValue::from_obj(id), PropFlags::HIDDEN);
    vm.realm.iter_result_fn =
        vm.new_native_fn("", 1, |cx, t, a| Ok(result(cx.vm, arg(a, 0), t == JsValue::TRUE)), false);
    vm.realm.iter_close_fn = vm.new_native_fn(
        "",
        1,
        |cx, iterator, a| {
            super::iterator::close(cx, iterator, true)?;
            Err(JsException::Thrown(arg(a, 0)))
        },
        false,
    );
    for (p, name) in [(sync, "Generator"), (asynchronous, "AsyncGenerator"), (adapter, "Async-from-Sync Iterator")] {
        let v = vm.new_string(name);
        vm.define_value(p, Atom::SYM_TO_STRING_TAG, v, PropFlags(PropFlags::CONFIGURABLE));
    }
    methods(
        vm,
        sync,
        &[("next", 1, request::<0, false>), ("return", 1, request::<1, false>), ("throw", 1, request::<2, false>)],
    );
    methods(
        vm,
        asynchronous,
        &[("next", 1, request::<0, true>), ("return", 1, request::<1, true>), ("throw", 1, request::<2, true>)],
    );
    methods(vm, adapter, &[("next", 1, adapt::<0>), ("return", 1, adapt::<1>), ("throw", 1, adapt::<2>)]);
}
/// `%GeneratorFunction%`, `%AsyncFunction%` and `%AsyncGeneratorFunction%`
/// with their prototypes; none of them is a global.
fn install_function_kinds(vm: &mut Vm, gen_proto: ObjId, async_gen_proto: ObjId) {
    let configurable = PropFlags(PropFlags::CONFIGURABLE);
    let kinds: [(&str, crate::vm::NativeCallback, Option<ObjId>); 3] = [
        ("GeneratorFunction", |cx, _, a| dynamic(cx, a, false, true), Some(gen_proto)),
        ("AsyncFunction", |cx, _, a| dynamic(cx, a, true, false), None),
        ("AsyncGeneratorFunction", |cx, _, a| dynamic(cx, a, true, true), Some(async_gen_proto)),
    ];
    for (i, (name, f, instance_proto)) in kinds.into_iter().enumerate() {
        let fn_proto = vm.alloc_object(Some(vm.realm.function_proto), ObjectKind::Ordinary);
        match i {
            0 => vm.realm.gen_fn_proto = fn_proto,
            1 => vm.realm.async_fn_proto = fn_proto,
            _ => vm.realm.async_gen_fn_proto = fn_proto,
        }
        let ctor = vm.new_native_fn(name, 1, f, true);
        let fn_ctor = vm.realm.function_ctor;
        vm.set_object_proto(ctor, Some(fn_ctor));
        vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(fn_proto), PropFlags::NONE);
        vm.define_value(fn_proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), configurable);
        let tag = vm.new_string(name);
        vm.define_value(fn_proto, Atom::SYM_TO_STRING_TAG, tag, configurable);
        if let Some(p) = instance_proto {
            vm.define_value(fn_proto, Atom::PROTOTYPE, JsValue::from_obj(p), configurable);
            vm.define_value(p, Atom::CONSTRUCTOR, JsValue::from_obj(fn_proto), configurable);
        }
    }
}

fn dynamic(cx: &mut JsContext<'_>, args: &[JsValue], is_async: bool, is_generator: bool) -> JsResult<JsValue> {
    let proto = match (is_async, is_generator) {
        (true, true) => cx.vm.realm.async_gen_fn_proto,
        (true, false) => cx.vm.realm.async_fn_proto,
        _ => cx.vm.realm.gen_fn_proto,
    };
    super::function::create_dynamic_function(cx, args, is_async, is_generator, proto)
}

const KINDS: [GenResumeKind; 3] = [Next, Return, Throw];
fn request<const K: usize, const ASYNC: bool>(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    cx.generator_request(t, KINDS[K], arg(a, 0), ASYNC)
}
fn adapt<const K: usize>(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let run = (|| {
        let Some(ObjectKind::AsyncFromSync(adapter)) = t.as_obj().map(|o| &cx.vm.heap.obj(o).kind) else {
            return Err(cx.vm.type_error("Incompatible async iterator"));
        };
        let (iterator, next) = (adapter.iterator, adapter.next);
        let method = match K {
            0 => next,
            1 => cx.get_v(iterator, Atom::RETURN)?,
            _ => cx.get_v(iterator, Atom::THROW)?,
        };
        if K != 0 && method.is_nullish() {
            if K == 2 {
                // A sync iterator without `throw` breaks the protocol: it is
                // closed, then the request rejects with a TypeError.
                super::iterator::close(cx, iterator, false)?;
                return Err(cx.vm.type_error("The iterator does not provide a 'throw' method"));
            }
            let item = result(cx.vm, arg(a, 0), true);
            let p = cx.vm.pending_promise(cx.vm.realm.promise_proto);
            cx.root(JsValue::from_obj(p));
            cx.root(item);
            cx.resolve_promise(p, item)?;
            return Ok(JsValue::from_obj(p));
        }
        let item = cx.call(method, iterator, &a[..a.len().min(1)])?;
        if !item.is_object() {
            return Err(cx.vm.type_error("Iterator result must be an object"));
        }
        cx.root(item);
        let done = cx.get_v(item, Atom::DONE)?;
        let done = cx.vm.truthy(done);
        let value = cx.get_v(item, Atom::VALUE)?;
        cx.root(value);
        // `next` and `throw` close the sync iterator when the value of a
        // result that is not the last cannot be awaited, or rejects.
        let closing = K != 1 && !done;
        let p = match cx.promise_for_await(value) {
            Err(JsException::Thrown(e)) if closing => {
                cx.root(e);
                super::iterator::close(cx, iterator, true)?;
                return Err(JsException::Thrown(e));
            }
            p => p?,
        };
        cx.root(JsValue::from_obj(p));
        let bound = |vm: &mut Vm, target, bound_this| {
            vm.alloc_object(Some(vm.realm.function_proto), ObjectKind::new_bound_fn(target, bound_this, vec![]))
        };
        let handler = bound(cx.vm, cx.vm.realm.iter_result_fn, JsValue::from_bool(done));
        cx.root(JsValue::from_obj(handler));
        let close = closing.then(|| bound(cx.vm, cx.vm.realm.iter_close_fn, iterator));
        Ok(cx.await_handlers(p, handler, close))
    })();
    match run {
        Err(JsException::Thrown(e)) => {
            let p = cx.vm.pending_promise(cx.vm.realm.promise_proto);
            cx.vm.settle(p, Err(e));
            Ok(JsValue::from_obj(p))
        }
        r => r,
    }
}
impl JsContext<'_> {
    pub(crate) fn get_async_iterator(&mut self) -> JsResult<()> {
        let source = *self.vm.stack.last().unwrap();
        let m = self.get_v(source, Atom::SYM_ASYNC_ITERATOR)?;
        let mark = self.root_mark();
        let record = (|| {
            if !m.is_nullish() {
                return IteratorRecord::from_method(self, source, m);
            }
            let sync = self.get_v(source, Atom::SYM_ITERATOR)?;
            let record = IteratorRecord::from_method(self, source, sync)?;
            let id = self.vm.alloc_object(
                Some(self.vm.realm.async_from_sync_proto),
                ObjectKind::AsyncFromSync(Box::new(AsyncFromSyncData { iterator: record.object, next: record.next })),
            );
            let object = self.root(JsValue::from_obj(id));
            let next = self.get_v(object, Atom::NEXT)?;
            Ok(IteratorRecord { object, next })
        })();
        self.root_reset(mark);
        let r = record?;
        self.vm.stack.pop();
        self.vm.stack.extend([r.object, r.next]);
        Ok(())
    }
}
