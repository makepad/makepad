//! Multi-realm state, switching, GC root tracing, and cross-realm intrinsic
//! prototype translation (ECMA-262 §9.3, §7.3.24, §10.1.14).

use super::{Realm, Vm};
use crate::atom::Atom;
use crate::fast_hash::FastHashMap;
use crate::gc::GcTracer;
use crate::object::ObjectKind;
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct RealmId(pub u16);

impl Vm {
    /// Creates an additional realm sharing this VM's heap and atom table,
    /// populated with its own fresh standard-library intrinsics and global
    /// object (used by `$262.createRealm()` and `ShadowRealm`).
    pub(crate) fn create_realm_id(&mut self) -> (RealmId, ObjId) {
        if self.realms.is_empty() {
            self.realms.push(None);
            self.realm_globals.push(self.global);
            self.realm_global_lex.push(None);
        }
        let (new_global, new_realm) = Self::alloc_realm_shell(
            &mut self.heap,
            self.realm.fn_shape,
            self.realm.ctor_shape,
            self.realm.ctor_proto_shape,
            self.realm.regexp_shape,
            self.realm.regexp_match_shape,
            self.realm.typeof_names,
        );
        let new_id = RealmId(self.realms.len() as u16);
        self.realms.push(Some(new_realm));
        self.realm_globals.push(new_global);
        self.realm_global_lex.push(Some(GlobalLexTable::new()));
        let saved = self.current_realm;
        self.switch_realm(new_id);
        crate::builtins::install(self);
        self.charge_atoms();
        self.switch_realm(saved);
        (new_id, new_global)
    }

    pub(crate) fn create_realm(&mut self) -> ObjId {
        self.create_realm_id().1
    }

    /// Switches the VM's active realm, global object, and global lexical
    /// environment to `target`. Zero-cost when already in `target`.
    #[inline]
    pub(crate) fn switch_realm(&mut self, target: RealmId) {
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
    }

    #[inline]
    pub(crate) fn realm_ref(&self, id: RealmId) -> &Realm {
        if id == self.current_realm {
            &self.realm
        } else {
            self.realms[id.0 as usize].as_ref().expect("stored realm")
        }
    }

    #[inline]
    pub(crate) fn fn_realm(&self, obj: ObjId) -> RealmId {
        if self.fn_realms.is_empty() {
            RealmId(0)
        } else {
            self.fn_realms.get(&obj).copied().unwrap_or(RealmId(0))
        }
    }

    /// Records the owning realm of a newly allocated callable when executing
    /// inside a secondary realm. Primary-realm functions default to `RealmId(0)`
    /// without touching the side table.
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
        ) {
            self.fn_realms.insert(obj, self.current_realm);
        }
    }

    pub(crate) fn realm_of_global(&self, global: ObjId) -> Option<RealmId> {
        if global == self.global {
            return Some(self.current_realm);
        }
        self.realm_globals.iter().position(|&g| g == global).map(|i| RealmId(i as u16))
    }

    /// Maps an intrinsic prototype `fallback` from the active realm to the
    /// matching intrinsic prototype in `target` (ECMA-262 §10.1.14
    /// `GetPrototypeFromConstructor`).
    pub(crate) fn translate_realm_proto(&self, fallback: ObjId, target: RealmId) -> ObjId {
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
    t.mark_atom(realm.error_stack_key);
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
    for v in realm.typeof_names {
        t.mark_value(v);
    }
    t.mark_shape(realm.fn_shape);
    t.mark_shape(realm.ctor_shape);
    t.mark_shape(realm.ctor_proto_shape);
    t.mark_shape(realm.regexp_shape);
    t.mark_shape(realm.regexp_match_shape);
}

#[allow(dead_code)]
pub(crate) fn _keep_imports(_: JsValue) {}
