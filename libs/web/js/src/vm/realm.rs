//! Multi-realm state, switching, GC root tracing, and cross-realm intrinsic
//! prototype translation (ECMA-262 §9.3, §7.3.24, §10.1.14).

use super::{JsContext, NativeCallback, Realm, Vm};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::fast_hash::{FastHashMap, FastHashSet};
use crate::gc::GcTracer;
use crate::object::{NativeFnId, ObjectKind};
use crate::value::{JsValue, ObjId};

/// Dense indexed global lexical environment (`let`/`const`/`class` at script top level).
/// Entries are append-only until cleared/swapped so `GlobalLex` inline caches can
/// index `entries[lex_idx]` in O(1) without hashing.
#[derive(Clone, Default)]
pub struct GlobalLexTable {
    entries: Vec<(Atom, JsValue, bool)>,
    index: FastHashMap<Atom, u32>,
}

impl GlobalLexTable {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub(crate) fn slots_ptr(&self) -> *const (Atom, JsValue, bool) {
        self.entries.as_ptr()
    }

    #[inline]
    pub fn contains_key(&self, name: &Atom) -> bool {
        !self.index.is_empty() && self.index.contains_key(name)
    }

    #[inline]
    pub fn get(&self, name: &Atom) -> Option<(JsValue, bool)> {
        if self.index.is_empty() {
            return None;
        }
        let &i = self.index.get(name)?;
        let &(_, v, is_const) = &self.entries[i as usize];
        Some((v, is_const))
    }

    #[inline]
    pub fn get_index(&self, name: Atom) -> Option<u32> {
        if self.index.is_empty() {
            return None;
        }
        self.index.get(&name).copied()
    }

    #[inline]
    pub fn get_slot(&self, idx: u32) -> (JsValue, bool) {
        let &(_, v, is_const) = &self.entries[idx as usize];
        (v, is_const)
    }

    #[inline]
    pub fn set_slot(&mut self, idx: u32, val: JsValue) {
        self.entries[idx as usize].1 = val;
    }

    #[inline]
    pub fn get_mut(&mut self, name: &Atom) -> Option<(&mut JsValue, bool)> {
        if self.index.is_empty() {
            return None;
        }
        let &i = self.index.get(name)?;
        let entry = &mut self.entries[i as usize];
        Some((&mut entry.1, entry.2))
    }

    pub fn insert(&mut self, name: Atom, val: JsValue, is_const: bool) -> u32 {
        if let Some(&i) = self.index.get(&name) {
            self.entries[i as usize] = (name, val, is_const);
            return i;
        }
        let i = self.entries.len() as u32;
        self.entries.push((name, val, is_const));
        self.index.insert(name, i);
        i
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.index.clear();
    }

    pub fn trace(&self, t: &mut GcTracer<'_>) {
        for &(atom, val, _) in &self.entries {
            t.mark_atom(atom);
            t.mark_value(val);
        }
    }
}

/// Identifies one realm inside a `Vm`. Realm `0` is the primary realm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct RealmId(pub u16);

impl RealmId {
    /// The primary realm lives as long as its VM.
    pub const ROOT_INCARNATION: u64 = 1;
}

#[derive(Default)]
pub(crate) struct RealmSlots {
    /// Indexed by RealmId. Zero marks a free slot, including between GC and reuse.
    incarnations: Vec<u64>,
    last_incarnation: u64,
    limit: Option<usize>,
    pub(crate) peak_heap_bytes: std::cell::Cell<usize>,
    pub(super) detached: FastHashSet<RealmId>,
    free: Vec<(RealmId, std::ops::Range<usize>)>,
    /// Nonempty only while installing the built-ins of a recycled slot.
    reuse_natives: std::ops::Range<usize>,
}

impl RealmSlots {
    /// A realm is reached through its global, an escaped function, or an
    /// explicit realm handle. Repeat with weak maps to catch chains across
    /// realms, without turning a detached realm's own cycles into roots.
    pub(super) fn trace_detached(
        &self,
        t: &mut GcTracer<'_>,
        realms: &[Option<Realm>],
        globals: &[ObjId],
        lex: &[Option<GlobalLexTable>],
        fn_realms: &FastHashMap<ObjId, RealmId>,
        host_protos: &FastHashMap<(RealmId, ObjId), ObjId>,
    ) {
        for (&obj, &id) in fn_realms {
            if t.obj_marked(obj) { t.mark_realm(id); }
        }
        for (&(id, _), &proto) in host_protos {
            if t.obj_marked(proto) { t.mark_realm(id); }
        }
        for &id in &self.detached {
            let i = id.0 as usize;
            let Some(realm) = &realms[i] else { continue };
            if t.realm_marked(id) || t.obj_marked(globals[i]) || t.obj_marked(realm.object_proto) {
                t.mark_obj(globals[i]);
                lex[i].as_ref().unwrap().trace(t);
                mark_realm_roots(t, realm);
            }
        }
        // The embedder may have stopped tracing a detached realm's
        // interfaces even though script can still construct their objects.
        for (&(id, base), &proto) in host_protos {
            if self.detached.contains(&id) && t.obj_marked(globals[id.0 as usize]) {
                t.mark_obj(base);
                t.mark_obj(proto);
            }
        }
    }
}

impl Vm {
    /// Releases the embedder's root. The active and primary realms cannot
    /// be detached. On success discard the ID, which GC may recycle once no
    /// script, job or traced host object can enter this realm.
    pub fn drop_realm(&mut self, realm: RealmId) -> bool {
        realm.0 != 0 && self.realms.get(realm.0 as usize).is_some_and(Option::is_some)
            && self.realm_slots.detached.insert(realm)
    }

    pub(super) fn recycle_detached_realms(&mut self) {
        let slots = &mut self.realm_slots;
        let old_len = slots.free.len();
        slots.detached.retain(|&id| {
            let i = id.0 as usize;
            if id == self.current_realm || self.heap.is_live_obj(self.realm_globals[i]) {
                return true;
            }
            self.realm_globals[i] = ObjId::NONE;
            self.realm_global_lex[i] = None;
            slots.incarnations[i] = 0;
            let realm = self.realms[i].take().unwrap();
            slots.free.push((id, realm.builtin_natives));
            false
        });
        if old_len == slots.free.len() { return; }
        self.host_protos.retain(|&(id, _), proto| {
            self.realm_globals[id.0 as usize] != ObjId::NONE && self.heap.is_live_obj(*proto)
        });
        self.host_proto_bases.retain(|proto, base| self.heap.is_live_obj(*proto) && self.heap.is_live_obj(*base));
        // Primitive and JSON caches key their guards on a realm number.
        self.bump_proto_epoch();
    }

    pub(crate) fn next_native_index(&self) -> usize {
        let reuse = &self.realm_slots.reuse_natives;
        if reuse.is_empty() { self.natives.len() } else { reuse.start }
    }

    pub(crate) fn register_native(&mut self, f: NativeCallback) -> NativeFnId {
        if let Some(i) = self.realm_slots.reuse_natives.next() {
            // A callback cloned into another realm can outlive this slot.
            // Never replace an entry, even if a host changed it.
            if std::ptr::fn_addr_eq(self.natives[i], f) {
                return NativeFnId(i as u32);
            }
        }
        let id = NativeFnId(self.natives.len() as u32);
        self.natives.push(f);
        id
    }

    /// Live slots, including the primary realm and detached realms still reachable by script.
    pub fn realm_count(&self) -> usize {
        self.realms.len().max(1) - self.realm_slots.free.len()
    }

    /// Optional embedder limit on simultaneous realms, including the primary one.
    /// Lowering it affects only future reservations.
    pub fn set_realm_limit(&mut self, limit: Option<usize>) {
        self.realm_slots.limit = limit;
    }

    pub fn realm_limit(&self) -> usize {
        let slots = usize::from(u16::MAX) + 1;
        self.realm_slots.limit.unwrap_or(slots).clamp(1, slots)
    }

    fn realm_available(&self) -> bool {
        self.realm_count() < self.realm_limit() && self.realm_slots.last_incarnation < u64::MAX
    }

    /// Identifies one allocation of a recyclable slot within this VM.
    pub fn realm_incarnation(&self, id: RealmId) -> Option<u64> {
        if id.0 == 0 { return Some(RealmId::ROOT_INCARNATION); }
        self.realm_slots.incarnations.get(usize::from(id.0)).copied().filter(|&n| n != 0)
    }

    pub fn current_realm_incarnation(&self) -> u64 {
        self.realm_incarnation(self.current_realm).expect("active realm")
    }

    /// Creates an additional realm sharing this VM's heap and atom table,
    /// populated with its own fresh standard-library intrinsics and global
    /// object (used by `$262.createRealm()`, `ShadowRealm`, and cross-origin
    /// iframes). `JsContext::reserve_realm` first makes sure there is a
    /// number for it.
    pub fn create_realm_id(&mut self) -> (RealmId, ObjId) {
        if self.realms.is_empty() {
            self.realms.push(None);
            self.realm_globals.push(self.global);
            self.realm_global_lex.push(None);
            self.realm_slots.incarnations.push(RealmId::ROOT_INCARNATION);
            self.realm_slots.last_incarnation = RealmId::ROOT_INCARNATION;
        }
        let incarnation = self.realm_slots.last_incarnation.checked_add(1).expect("reserve_realm");
        let (new_global, new_realm) = Self::alloc_realm_shell(
            &mut self.heap,
            self.realm.fn_shape,
            self.realm.ctor_shape,
            self.realm.ctor_proto_shape,
            self.realm.regexp_shape,
            self.realm.regexp_match_shape,
            self.realm.typeof_names,
        );
        let new_id = if let Some((id, range)) = self.realm_slots.free.pop() {
            let i = id.0 as usize;
            self.realms[i] = Some(new_realm);
            self.realm_globals[i] = new_global;
            self.realm_global_lex[i] = Some(GlobalLexTable::new());
            self.realm_slots.incarnations[i] = incarnation;
            self.realm_slots.reuse_natives = range;
            id
        } else {
            let id = RealmId(u16::try_from(self.realms.len()).expect("reserve_realm"));
            self.realms.push(Some(new_realm));
            self.realm_globals.push(new_global);
            self.realm_global_lex.push(Some(GlobalLexTable::new()));
            self.realm_slots.incarnations.push(incarnation);
            id
        };
        self.realm_slots.last_incarnation = incarnation;
        let saved = self.current_realm;
        self.switch_realm(new_id);
        let start = self.natives.len();
        let reused = self.realm_slots.reuse_natives.clone();
        crate::builtins::install(self);
        self.realm_slots.reuse_natives = 0..0;
        self.realm.builtin_natives = if reused.is_empty() { start..self.natives.len() } else { reused };
        self.note_call_natives();
        self.charge_atoms();
        self.switch_realm(saved);
        (new_id, new_global)
    }

    pub(crate) fn create_realm(&mut self) -> ObjId {
        self.create_realm_id().1
    }

    /// The currently active realm identifier.
    #[inline]
    pub fn current_realm(&self) -> RealmId {
        self.current_realm
    }

    /// Run a synchronous operation in `target` and restore the caller's realm
    /// on return, including when the operation returns a JavaScript exception.
    #[inline]
    pub fn in_realm<T>(&mut self, target: RealmId, f: impl FnOnce(&mut Self) -> T) -> T {
        let caller = self.current_realm();
        self.switch_realm(target);
        let result = f(self);
        self.switch_realm(caller);
        result
    }

    /// Switches the VM's active realm, global object, and global lexical
    /// environment to `target`. Zero-cost when already in `target`.
    #[inline]
    pub fn switch_realm(&mut self, target: RealmId) {
        if target == self.current_realm {
            return;
        }
        let old = self.current_realm.0 as usize;
        let new = target.0 as usize;
        self.realm_globals[old] = self.global;
        let next_realm = self.realms[new].take().expect("inactive target realm");
        self.realms[old] = Some(std::mem::replace(&mut self.realm, next_realm));
        let next_lex = self.realm_global_lex[new].take().expect("inactive target global_lex");
        self.realm_global_lex[old] = Some(std::mem::replace(&mut self.global_lex, next_lex));
        self.global = self.realm_globals[new];
        self.current_realm = target;
        self.bump_global_lex_epoch();
    }

    #[inline]
    pub fn realm_ref(&self, id: RealmId) -> &Realm {
        if id == self.current_realm {
            &self.realm
        } else {
            self.realms[id.0 as usize].as_ref().expect("stored realm")
        }
    }

    /// Whether `func` is the top-level code of a script (`eval` code is not).
    pub fn is_script_func(&self, func: crate::value::FuncId) -> bool {
        let code = self.heap.func(func);
        code.kind == crate::bytecode::FuncKind::Script && code.flags & crate::bytecode::FN_EVAL == 0
    }

    #[inline]
    pub fn fn_realm_of(&self, obj: ObjId) -> RealmId {
        self.fn_realm(obj)
    }

    #[inline]
    pub(crate) fn fn_realm(&self, obj: ObjId) -> RealmId {
        if self.fn_realms.is_empty() {
            RealmId(0)
        } else {
            self.fn_realms.get(&obj).copied().unwrap_or(RealmId(0))
        }
    }

    /// Records the owning realm of a newly allocated callable or proxy when
    /// executing inside a secondary realm. Primary-realm ones default to
    /// `RealmId(0)` without touching the side table. A proxy keeps its entry
    /// when revoked, so an embedder can still tell which realm it came from;
    /// `GetFunctionRealm` never reads it.
    #[inline]
    pub(crate) fn note_fn_realm(&mut self, obj: ObjId) {
        if self.current_realm.0 == 0 {
            return;
        }
        if matches!(
            self.heap.obj(obj).kind,
            ObjectKind::Closure { .. }
                | ObjectKind::NativeFn { .. }
                | ObjectKind::PromiseResolver { .. }
                | ObjectKind::PromiseAllElement { .. }
                | ObjectKind::PromiseFinallyThunk { .. }
                | ObjectKind::PromiseValueThunk { .. }
                | ObjectKind::AsyncResume { .. }
                | ObjectKind::ProxyRevoker(_)
                | ObjectKind::Proxy { .. }
        ) {
            self.fn_realms.insert(obj, self.current_realm);
        }
    }

    /// What `this` is in the current realm's global code and in its sloppy
    /// functions called without a receiver.
    #[inline]
    pub fn global_this(&self) -> ObjId {
        self.realm.global_this.unwrap_or(self.global)
    }

    /// Makes `value` (a `WindowProxy`, say) the current realm's global `this`
    /// and its `globalThis`, unless script or the embedder has replaced
    /// `globalThis`. Name lookup and `var` keep using the global object.
    pub fn set_global_this(&mut self, value: ObjId) {
        let key = self.atoms.intern("globalThis");
        let old = JsValue::from_obj(self.global_this());
        if let Some((crate::object::SlotValue::Data(v), flags)) = self.get_own(self.global, key) {
            if v == old {
                self.define_value(self.global, key, JsValue::from_obj(value), flags);
            }
        }
        self.realm.global_this = Some(value);
    }

    /// Records `proto` as the `target` realm's counterpart of the primary realm's interface
    /// prototype `base`, so `GetPrototypeFromConstructor` finds it (Web IDL §3.6). Both
    /// stay rooted by the embedder.
    pub fn set_realm_interface_proto(&mut self, target: RealmId, base: ObjId, proto: ObjId) {
        self.host_protos.insert((target, base), proto);
        self.host_proto_bases.insert(proto, base);
    }

    /// Makes `obj` an immutable prototype exotic object (ECMA-262 §10.4.7):
    /// `[[SetPrototypeOf]]` succeeds only with the prototype it already has.
    /// A proxy answers through its handler instead.
    pub fn set_immutable_prototype(&mut self, obj: ObjId) {
        self.immutable_protos.insert(obj);
    }

    /// Makes `obj`'s `[[PreventExtensions]]` return false, as for a `Window`,
    /// its named properties object and a `Location` (Web IDL, HTML §7.2).
    pub fn set_always_extensible(&mut self, obj: ObjId) {
        self.always_extensible.insert(obj);
    }

    /// Whether `obj`'s prototype can never change: an object so marked, or
    /// any realm's `Object.prototype`.
    pub(crate) fn has_immutable_prototype(&self, obj: ObjId) -> bool {
        obj == self.realm.object_proto
            || self.immutable_protos.contains(&obj)
            || self.realms.iter().flatten().any(|r| r.object_proto == obj)
    }

    pub(crate) fn realm_of_global(&self, global: ObjId) -> Option<RealmId> {
        if global == self.global {
            return Some(self.current_realm);
        }
        if global == ObjId::NONE { return None; }
        self.realm_globals.iter().position(|&g| g == global).map(|i| RealmId(i as u16))
    }

    /// Maps an intrinsic prototype `fallback` from the active realm to the
    /// matching intrinsic prototype in `target` (ECMA-262 §10.1.14
    /// `GetPrototypeFromConstructor`).
    pub(crate) fn translate_realm_proto(&self, fallback: ObjId, target: RealmId) -> ObjId {
        if !self.host_protos.is_empty() {
            let base = self.host_proto_bases.get(&fallback).copied();
            if let Some(&proto) = self.host_protos.get(&(target, base.unwrap_or(fallback))) {
                return proto;
            }
            if let (Some(base), RealmId(0)) = (base, target) {
                return base;
            }
        }
        if target == self.current_realm {
            return fallback;
        }
        let cur = &self.realm;
        let dst = self.realm_ref(target);
        let pairs: [(ObjId, ObjId); 23] = [
            (cur.object_proto, dst.object_proto),
            (cur.function_proto, dst.function_proto),
            (cur.gen_fn_proto, dst.gen_fn_proto),
            (cur.async_fn_proto, dst.async_fn_proto),
            (cur.async_gen_fn_proto, dst.async_gen_fn_proto),
            (cur.array_proto, dst.array_proto),
            (cur.string_proto, dst.string_proto),
            (cur.number_proto, dst.number_proto),
            (cur.boolean_proto, dst.boolean_proto),
            (cur.symbol_proto, dst.symbol_proto),
            (cur.bigint_proto, dst.bigint_proto),
            (cur.date_proto, dst.date_proto),
            (cur.regexp_proto, dst.regexp_proto),
            (cur.promise_proto, dst.promise_proto),
            (cur.buffer_proto, dst.buffer_proto),
            (cur.shared_buffer_proto, dst.shared_buffer_proto),
            (cur.shadow_realm_proto, dst.shadow_realm_proto),
            (cur.abstract_module_source_proto, dst.abstract_module_source_proto),
            (cur.data_view_proto, dst.data_view_proto),
            (cur.gen_proto, dst.gen_proto),
            (cur.async_gen_proto, dst.async_gen_proto),
            (cur.iterator_proto, dst.iterator_proto),
            (cur.async_iterator_proto, dst.async_iterator_proto),
        ];
        for (a, b) in pairs {
            if fallback == a {
                return b;
            }
        }
        macro_rules! check_arr {
            ($field:ident) => {
                for (i, &p) in cur.$field.iter().enumerate() {
                    if fallback == p {
                        return dst.$field[i];
                    }
                }
            };
        }
        check_arr!(error_protos);
        check_arr!(collection_protos);
        check_arr!(collection_iter_protos);
        check_arr!(weak_protos);
        check_arr!(disposable_protos);
        check_arr!(typed_protos);
        check_arr!(iterator_intrinsics);
        check_arr!(intl_protos);
        check_arr!(temporal_protos);
        fallback
    }
}

pub(crate) fn mark_realm_roots(t: &mut GcTracer<'_>, realm: &Realm) {
    if let Some(last) = &realm.regexp_last {
        t.mark_str(last.input);
        t.mark_str(last.text);
    }
    t.mark_obj(realm.error_ctor);
    t.mark_atom(realm.intl_fallback_symbol);
    for p in [
        realm.iter_result_fn,
        realm.iter_close_fn,
        realm.gen_proto,
        realm.async_gen_proto,
        realm.async_iterator_proto,
        realm.async_from_sync_proto,
        realm.regexp_proto,
        realm.regexp_iter_proto,
        realm.regexp_ctor,
        realm.regexp_exec,
        realm.promise_proto,
        realm.promise_ctor,
        realm.capability_executor,
        realm.buffer_proto,
        realm.buffer_ctor,
        realm.shared_buffer_proto,
        realm.shared_buffer_ctor,
        realm.shadow_realm_proto,
        realm.abstract_module_source_ctor,
        realm.abstract_module_source_proto,
        realm.data_view_proto,
        realm.date_proto,
        realm.iterator_proto,
        realm.array_iter_proto,
        realm.string_iter_proto,
        realm.array_values,
        realm.typed_array_ctor,
        realm.typed_species,
        realm.registry_cleanup_fn,
        realm.array_ctor,
        realm.array_species,
        realm.eval_fn,
        realm.throw_type_error,
        realm.object_ctor,
        realm.parse_int_fn,
        realm.parse_float_fn,
        realm.object_proto,
        realm.function_proto,
        realm.function_ctor,
        realm.gen_fn_proto,
        realm.async_fn_proto,
        realm.async_gen_fn_proto,
        realm.array_proto,
        realm.string_proto,
        realm.number_proto,
        realm.boolean_proto,
        realm.symbol_proto,
        realm.bigint_proto,
    ]
    .iter()
    .chain(realm.typed_protos.iter())
    .chain(&realm.typed_ctors)
    .chain(&realm.weak_protos)
    .chain(&realm.iterator_intrinsics)
    .chain(&realm.intl_protos)
    .chain(&realm.intl_ctors)
    .chain(&realm.temporal_protos)
    .chain(&realm.intl_bound)
    .chain(&realm.async_steps)
    .chain(&realm.disposable_protos)
    .chain(realm.typed_generics.iter())
    .chain(realm.error_protos.iter())
    .chain(&realm.collection_protos)
    .chain(&realm.collection_iter_protos)
    {
        t.mark_obj(*p);
    }
    if let Some(this) = realm.global_this {
        t.mark_obj(this);
    }
    for v in realm.typeof_names {
        t.mark_value(v);
    }
    t.mark_shape(realm.fn_shape);
    t.mark_shape(realm.ctor_shape);
    t.mark_shape(realm.ctor_proto_shape);
    t.mark_shape(realm.regexp_shape);
    t.mark_shape(realm.regexp_match_shape);
}

impl JsContext<'_> {
    /// Run a synchronous operation in `target` and restore the caller's realm
    /// on return, including when the operation returns a JavaScript exception.
    #[inline]
    pub fn in_realm<T>(&mut self, target: RealmId, f: impl FnOnce(&mut Self) -> T) -> T {
        let caller = self.vm.current_realm();
        self.vm.switch_realm(target);
        let result = f(self);
        self.vm.switch_realm(caller);
        result
    }

    /// Check both the slot budget and the non-repeating allocation identity.
    /// Request a full collection on failure so dead detached slots can be reclaimed.
    pub fn reserve_realm(&mut self) -> JsResult<()> {
        if self.vm.realm_available() {
            return Ok(());
        }
        self.vm.heap.request_full_gc();
        Err(self.vm.range_error("Too many realms"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JsRuntime;

    #[test]
    fn nested_realm_calls_restore_globals_on_error() {
        let mut rt = JsRuntime::new();
        let root = rt.vm.global;
        let (outer, global) = rt.vm.create_realm_id();
        rt.with_context(None, |cx| {
            let result: JsResult<()> = cx.in_realm(outer, |cx| {
                assert_eq!(cx.vm.global, global);
                let error = cx.vm.in_realm(RealmId(0), |vm| {
                    assert_eq!(vm.global, root);
                    vm.type_error("inner")
                });
                assert_eq!(cx.vm.global, global);
                Err(error)
            });
            assert!(result.is_err());
            assert_eq!(cx.vm.global, root);
            assert_eq!(cx.vm.current_realm(), RealmId(0));
            Ok(())
        }).unwrap();
    }

    #[test]
    fn recycle_a_thousand_detached_realms() {
        let mut rt = JsRuntime::new();
        let mut last = rt.vm.current_realm_incarnation();
        assert_eq!(last, 1);
        assert_eq!(rt.vm.realm_count(), 1);
        assert_eq!(rt.vm.realm_incarnation(RealmId(1)), None);
        rt.collect_garbage(None);
        let objects = rt.heap_stats().objects;
        let mut native_count = None;
        assert!(!rt.drop_realm(RealmId(0)));
        assert!(!rt.drop_realm(RealmId(1)));
        for _ in 0..1_000 {
            let (id, global) = rt.vm.create_realm_id();
            assert_eq!(id, RealmId(1));
            let incarnation = rt.vm.realm_incarnation(id).unwrap();
            assert!(incarnation > last);
            last = incarnation;
            assert_eq!(rt.vm.realm_count(), 2);
            assert_eq!(rt.vm.realms.len(), 2);
            assert_eq!(rt.vm.natives.len(), *native_count.get_or_insert(rt.vm.natives.len()));
            assert!(rt.drop_realm(id));
            assert_eq!(rt.vm.realm_incarnation(id), Some(incarnation));
            assert!(!rt.drop_realm(id));
            rt.collect_garbage(None);
            assert_eq!(rt.vm.realm_incarnation(id), None);
            assert_eq!(rt.vm.realm_count(), 1);
            assert!(!rt.vm.heap.is_live_obj(global));
            assert_eq!(rt.heap_stats().objects, objects);
            assert!(rt.vm.realms[1].is_none());
            assert_eq!(rt.vm.realm_globals[1], ObjId::NONE);
            assert!(rt.vm.realm_global_lex[1].is_none());
            assert!(rt.vm.fn_realms.is_empty());
        }
    }

    #[test]
    fn exhausted_incarnations_never_wrap_even_with_a_free_slot() {
        let mut rt = JsRuntime::new();
        let (id, _) = rt.vm.create_realm_id();
        rt.vm.realm_slots.last_incarnation = u64::MAX - 1;
        let (last, _) = rt.vm.create_realm_id();
        assert_eq!(rt.vm.realm_incarnation(last), Some(u64::MAX));
        assert!(rt.drop_realm(id));
        rt.collect_garbage(None);
        let v = rt.eval("try { new ShadowRealm(); false } catch (e) { e instanceof RangeError }", "limit.js").unwrap();
        assert_eq!(v, JsValue::TRUE);
        assert_eq!(rt.vm.realm_incarnation(id), None);
        assert_eq!(rt.vm.current_realm_incarnation(), RealmId::ROOT_INCARNATION);
    }

    #[test]
    fn escaped_function_keeps_detached_lexical_environment_until_last_reference() {
        let mut rt = JsRuntime::new();
        let base = rt.vm.realm.object_proto;
        let (id, global) = rt.vm.create_realm_id();
        rt.vm.switch_realm(id);
        assert!(!rt.vm.drop_realm(id));
        let f = rt.eval("let state = { n: 41 }; () => ++state.n", "frame.js").unwrap();
        rt.vm.set_object_proto(f.as_obj().unwrap(), None);
        let interface = rt.vm.alloc_object(None, ObjectKind::Ordinary);
        rt.vm.set_realm_interface_proto(id, base, interface);
        rt.vm.switch_realm(RealmId(0));
        rt.set_global("escaped", f);
        assert!(rt.vm.drop_realm(id));
        rt.collect_garbage(None);
        assert!(rt.vm.heap.is_live_obj(global));
        assert!(rt.vm.heap.is_live_obj(interface));
        assert_eq!(rt.vm.translate_realm_proto(base, id), interface);
        let (other, _) = rt.vm.create_realm_id();
        assert_ne!(other, id);
        assert_eq!(rt.eval("escaped()", "caller.js").unwrap().as_number(), Some(42.0));
        rt.set_global("escaped", JsValue::UNDEFINED);
        rt.collect_garbage(None);
        assert!(!rt.vm.heap.is_live_obj(global));
        assert!(!rt.vm.heap.is_live_obj(interface));
        assert!(rt.vm.host_protos.is_empty());
        assert!(rt.vm.host_proto_bases.is_empty());
        let (next, _) = rt.vm.create_realm_id();
        assert_eq!(next, id);
        rt.vm.switch_realm(next);
        assert!(rt.get_global("state").is_undefined());
    }

    #[test]
    fn exhausted_realm_numbers_are_a_range_error() {
        let mut rt = JsRuntime::new();
        rt.set_global("held", JsValue::UNDEFINED);
        let (id, _) = rt.vm.create_realm_id();
        rt.vm.switch_realm(id);
        let f = rt.eval("let n = 41; () => ++n", "frame.js").unwrap();
        rt.vm.switch_realm(RealmId(0));
        rt.set_global("held", f);
        // Stand-ins for live realms: each takes a number and nothing else.
        let count = u16::MAX as usize + 1;
        rt.vm.realms.resize_with(count, || None);
        rt.vm.realm_globals.resize(count, ObjId::NONE);
        rt.vm.realm_global_lex.resize_with(count, || None);
        let create = "try { new ShadowRealm(); 'made' } catch (e) { e.name + ': ' + e.message }";
        let shown = |rt: &mut JsRuntime| {
            let v = rt.eval(create, "create.js").unwrap();
            rt.to_rust_string(v).unwrap()
        };
        assert_eq!(shown(&mut rt), "RangeError: Too many realms");
        // A detached realm keeps its number while script can reach it.
        assert!(rt.drop_realm(id));
        rt.collect_garbage(None);
        assert_eq!(shown(&mut rt), "RangeError: Too many realms");
        assert_eq!(rt.eval("held()", "held.js").unwrap().as_number(), Some(42.0));
        rt.set_global("held", JsValue::UNDEFINED);
        rt.collect_garbage(None);
        assert_eq!(shown(&mut rt), "made");
        assert_eq!(rt.vm.realms.len(), count);
    }

    #[test]
    fn shadow_realms_free_their_numbers() {
        let mut rt = JsRuntime::new();
        let v = rt.eval("
            globalThis.keep = new ShadowRealm().evaluate('let n = 1; () => ++n');
            let sum = 0;
            for (let i = 0; i < 4; i++) sum += new ShadowRealm().evaluate('40 + 2');
            sum", "shadow.js").unwrap();
        assert_eq!(v.as_number(), Some(168.0));
        rt.collect_garbage(None);
        assert_eq!(rt.vm.realms.iter().flatten().count(), 1, "only the realm of `keep` is left");
        assert_eq!(rt.eval("new ShadowRealm().evaluate('7'); keep() + keep()", "shadow.js").unwrap().as_number(), Some(5.0));
    }

    #[test]
    fn recycling_preserves_host_registrations_and_cloned_natives() {
        let mut rt = JsRuntime::new();
        let (id, _) = rt.vm.create_realm_id();
        let src = rt.vm.realm_ref(id).parse_int_fn;
        let clone = rt.vm.clone_native_fn_in_current_realm(src).unwrap();
        let ObjectKind::NativeFn { func, .. } = rt.vm.heap.obj(src).kind else { unreachable!() };
        rt.vm.natives[func.0 as usize] = |_, _, _| Ok(JsValue::from_i32(23));
        let custom = rt.register_native_fn("host", 0, |_, _, _| Ok(JsValue::from_i32(77)));
        rt.set_global("read", JsValue::from_obj(clone));
        rt.set_global("host", JsValue::from_obj(custom));
        assert!(rt.drop_realm(id));
        rt.collect_garbage(None);
        assert_eq!(rt.vm.create_realm_id().0, id);
        assert_eq!(rt.eval("host() + read('5')", "caller.js").unwrap().as_number(), Some(100.0));
        rt.vm.switch_realm(id);
        assert_eq!(rt.eval("parseInt('5')", "fresh.js").unwrap().as_number(), Some(5.0));
    }
}
