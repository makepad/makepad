//! Keyed collections and their live, insertion-ordered iterators.
use super::{arg, constructor, getter, iterator, methods, MethodDef};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::{IterKind, MapData, ObjectKind, PropFlags, SlotValue};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::hash::{DefaultHasher, Hash, Hasher};

const MAP: usize = 0;
const SET: usize = 1;
const WEAK_MAP: usize = 2;
const WEAK_SET: usize = 3;

pub(super) fn install(vm: &mut Vm) {
    install_one::<MAP>(vm, "Map", &[("get",1,get::<MAP>), ("set",2,insert::<MAP>),
        ("getOrInsert",2,get_or_insert::<MAP, false>), ("getOrInsertComputed",2,get_or_insert::<MAP, true>),
        ("keys",0,keys::<MAP>), ("values",0,values::<MAP>), ("entries",0,entries::<MAP>),
        ("clear",0,clear::<MAP>), ("forEach",1,for_each::<MAP>)]);
    install_one::<SET>(vm, "Set", &[("add",1,insert::<SET>), ("values",0,values::<SET>),
        ("entries",0,entries::<SET>), ("clear",0,clear::<SET>), ("forEach",1,for_each::<SET>)]);
    install_one::<WEAK_MAP>(vm, "WeakMap", &[("get",1,get::<WEAK_MAP>), ("set",2,insert::<WEAK_MAP>),
        ("getOrInsert",2,get_or_insert::<WEAK_MAP, false>), ("getOrInsertComputed",2,get_or_insert::<WEAK_MAP, true>)]);
    install_one::<WEAK_SET>(vm, "WeakSet", &[("add",1,insert::<WEAK_SET>)]);
    super::set_methods::install(vm, vm.realm.collection_protos[SET]);
}

fn install_one<const K: usize>(vm: &mut Vm, name: &str, extra: &[MethodDef]) {
    let proto = vm.realm.collection_protos[K];
    let ctor = constructor(vm, name, 0, construct::<K>, proto);
    if K <= SET { super::species(vm, ctor); }
    if K == MAP { methods(vm, ctor, &[("groupBy",2,group_by)]); }
    methods(vm, proto, &[("has",1,has::<K>), ("delete",1,delete::<K>)]);
    methods(vm, proto, extra);
    let tag = vm.new_string(name);
    let flags = PropFlags(PropFlags::CONFIGURABLE);
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, flags);
    if K <= SET {
        getter(vm, proto, Atom::SIZE, "get size", size::<K>);
        let key = vm.atoms.intern(if K == MAP { "entries" } else { "values" });
        let Some((SlotValue::Data(method), _)) = vm.get_own(proto, key) else { unreachable!() };
        vm.define_value(proto, Atom::SYM_ITERATOR, method, PropFlags::HIDDEN);
        if K == SET {
            let key = vm.atoms.intern("keys");
            vm.define_value(proto, key, method, PropFlags::HIDDEN);
        }
        let iter = vm.realm.collection_iter_protos[K];
        methods(vm, iter, &[("next",0,iter_next::<K>)]);
        let name = vm.new_string(&format!("{name} Iterator"));
        vm.define_value(iter, Atom::SYM_TO_STRING_TAG, name, flags);
    }
}

fn construct<const K: usize>(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() { return Err(cx.vm.type_error("Collection constructor requires new")); }
    let kind = match K {
        MAP => ObjectKind::Map(MapData::default()),
        SET => ObjectKind::Set(MapData::default()),
        WEAK_MAP => ObjectKind::WeakMap(Vec::new()),
        _ => ObjectKind::WeakSet(Vec::new()),
    };
    let proto = cx.prototype_for_new(nt, cx.vm.realm.collection_protos[K])?;
    let obj = JsValue::from_obj(cx.vm.alloc_object(Some(proto), kind));
    cx.root(obj);
    let source = arg(args, 0);
    if !source.is_nullish() {
        let map = K == MAP || K == WEAK_MAP;
        let adder = cx.get_named(obj, if map { "set" } else { "add" })?;
        if !cx.vm.is_callable(adder) { return Err(cx.vm.type_error("Collection adder must be callable")); }
        cx.root(adder);
        let method = cx.get_v(source, Atom::SYM_ITERATOR)?;
        iterator::consume(cx, source, method, |cx, pair, _| {
            if map {
                if !pair.is_object() { return Err(cx.vm.type_error("Iterator value must be an entry object")); }
                let key = cx.get_index(pair, 0)?;
                cx.root(key);
                let value = cx.get_index(pair, 1)?;
                cx.call(adder, obj, &[key, value])?;
            } else {
                cx.call(adder, obj, &[pair])?;
            }
            Ok(())
        })?;
    }
    Ok(obj)
}

fn receiver<const K: usize>(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<ObjId> {
    this.as_obj().filter(|o| matches!((K, &cx.vm.heap.obj(*o).kind),
        (MAP, ObjectKind::Map(_)) | (SET, ObjectKind::Set(_)) | (WEAK_MAP, ObjectKind::WeakMap(_)) | (WEAK_SET, ObjectKind::WeakSet(_))))
        .ok_or_else(|| cx.vm.type_error("Incompatible collection receiver"))
}

/// `Map.groupBy(items, callback)`: the items of each key, in first-seen
/// order.
fn group_by(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (items, callback) = (arg(args,0), arg(args,1));
    if items.is_nullish() { return Err(cx.vm.type_error("Map.groupBy requires an iterable")); }
    if !cx.vm.is_callable(callback) { return Err(cx.vm.type_error("Callback must be a function")); }
    let map = cx.vm.alloc_object(Some(cx.vm.realm.collection_protos[MAP]), ObjectKind::Map(MapData::default()));
    cx.root(JsValue::from_obj(map));
    let method = cx.get_v(items, Atom::SYM_ITERATOR)?;
    iterator::consume(cx, items, method, |cx, item, i| {
        let key = cx.call(callback, JsValue::UNDEFINED, &[item, JsValue::number(i as f64)])?;
        let key = canonical(key);
        let group = match find(cx, map, key)? {
            Some((_, group)) => group,
            None => {
                let group = JsValue::from_obj(cx.vm.new_array(Vec::new()));
                table_insert(cx.vm, map, key, group);
                group
            }
        };
        cx.vm.push_literal_item(group.as_obj().expect("group array"), item)
    })?;
    Ok(JsValue::from_obj(map))
}

/// A new empty `Set`, kept alive for the rest of the native call.
pub(super) fn new_set(cx: &mut JsContext<'_>) -> ObjId {
    let set = cx.vm.alloc_object(Some(cx.vm.realm.collection_protos[SET]), ObjectKind::Set(MapData::default()));
    cx.root(JsValue::from_obj(set));
    set
}

/// `CanonicalizeKeyedCollectionKey`: `-0` is stored as `+0`.
pub(super) fn canonical(key: JsValue) -> JsValue {
    if key.as_number() == Some(0.0) { JsValue::from_i32(0) } else { key }
}

/// `CanBeHeldWeakly`: an object, or a symbol that `Symbol.for` did not make.
pub(super) fn can_be_held_weakly(vm: &Vm, v: JsValue) -> bool {
    v.is_object() || v.as_sym().is_some_and(|s| !vm.atoms.is_registered_symbol(Atom(s.0)))
}

pub(super) fn data(vm: &Vm, id: ObjId) -> &MapData {
    match &vm.heap.obj(id).kind { ObjectKind::Map(d) | ObjectKind::Set(d) => d, _ => unreachable!() }
}

pub(super) fn data_mut(vm: &mut Vm, id: ObjId) -> &mut MapData {
    match &mut vm.heap.obj_mut(id).kind { ObjectKind::Map(d) | ObjectKind::Set(d) => d, _ => unreachable!() }
}

fn hash(vm: &Vm, key: JsValue) -> u64 {
    let mut h = DefaultHasher::new();
    if let Some(s) = key.as_str_id() { vm.str_of(s).hash(&mut h); }
    else if let Some(n) = key.as_number() { (if n == 0.0 { 0 } else { n.to_bits() }).hash(&mut h); }
    else if let Some(b) = vm.bigint_of(key) { b.hash(&mut h); }
    else { key.bits().hash(&mut h); }
    h.finish()
}

fn position(vm: &Vm, id: ObjId, key: JsValue, hash: u64) -> Option<usize> {
    let table = data(vm, id);
    table.buckets.get(&hash)?.iter().copied().find(|&at|
        table.entries[at].is_some_and(|(k,_)| vm.same_value_zero(k, key)))
}

pub(super) fn table_has(vm: &Vm, id: ObjId, key: JsValue) -> bool {
    position(vm, id, key, hash(vm, key)).is_some()
}

/// Sets `key` (already canonical) in a Map or Set; a new key goes last.
pub(super) fn table_insert(vm: &mut Vm, id: ObjId, key: JsValue, value: JsValue) {
    let h = hash(vm,key);
    let pos = position(vm,id,key,h);
    let d = data_mut(vm,id);
    if let Some(at) = pos {
        d.entries[at] = Some((key,value));
    } else {
        let at = d.entries.len();
        let bucket = d.buckets.entry(h).or_default();
        let growth = std::mem::size_of::<Option<(JsValue,JsValue)>>() + std::mem::size_of::<usize>()
            + if bucket.is_empty() { std::mem::size_of::<(u64,Vec<usize>)>() } else { 0 };
        bucket.push(at);
        d.entries.push(Some((key,value)));
        d.size += 1;
        vm.heap.note_alloc(growth);
    }
}

/// Removes `key` from a Map or Set, leaving its slot empty.
pub(super) fn table_delete(vm: &mut Vm, id: ObjId, key: JsValue) -> bool {
    let h = hash(vm,key);
    let Some(at) = position(vm,id,key,h) else { return false };
    let d = data_mut(vm,id);
    let bucket = d.buckets.get_mut(&h).expect("live key");
    bucket.retain(|&i| i != at);
    if bucket.is_empty() { d.buckets.remove(&h); }
    d.entries[at] = None;
    d.size -= 1;
    true
}

fn find(cx: &mut JsContext<'_>, obj: ObjId, key: JsValue) -> JsResult<Option<(usize, JsValue)>> {
    match &cx.vm.heap.obj(obj).kind {
        ObjectKind::WeakMap(pairs) => {
            if !can_be_held_weakly(cx.vm, key) { return Ok(None); }
            for i in 0..pairs.len() {
                cx.vm.tick()?;
                let ObjectKind::WeakMap(pairs) = &cx.vm.heap.obj(obj).kind else { unreachable!() };
                if pairs[i].0 == key { return Ok(Some((i, pairs[i].1))); }
            }
            Ok(None)
        }
        ObjectKind::WeakSet(keys) => {
            if !can_be_held_weakly(cx.vm, key) { return Ok(None); }
            for i in 0..keys.len() {
                cx.vm.tick()?;
                let ObjectKind::WeakSet(keys) = &cx.vm.heap.obj(obj).kind else { unreachable!() };
                if keys[i] == key { return Ok(Some((i, key))); }
            }
            Ok(None)
        }
        _ => Ok(position(cx.vm, obj, key, hash(cx.vm, key))
            .and_then(|i| data(cx.vm, obj).entries[i].map(|(_,v)| (i,v)))),
    }
}

fn insert<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver::<K>(cx, this)?;
    let key = canonical(arg(args,0));
    let value = if K == SET || K == WEAK_SET { key } else { arg(args,1) };
    if K >= WEAK_MAP {
        if !can_be_held_weakly(cx.vm, key) { return Err(cx.vm.type_error("Invalid weak collection key")); }
        let pos = find(cx, id, key)?;
        match (&mut cx.vm.heap.obj_mut(id).kind, pos) {
            (ObjectKind::WeakMap(pairs), Some((at,_))) => pairs[at].1 = value,
            (ObjectKind::WeakMap(pairs), None) => { pairs.push((key,value)); cx.vm.heap.note_alloc(std::mem::size_of::<(JsValue, JsValue)>()); }
            (ObjectKind::WeakSet(keys), None) => { keys.push(key); cx.vm.heap.note_alloc(std::mem::size_of::<JsValue>()); }
            _ => {}
        }
    } else {
        table_insert(cx.vm, id, key, value);
    }
    Ok(this)
}

/// `getOrInsert(key, value)` and `getOrInsertComputed(key, f)`: `f(key)` runs
/// once, only for an absent key, and its result replaces whatever it inserted.
fn get_or_insert<const K: usize, const COMPUTED: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver::<K>(cx, this)?;
    let (key, mut value) = (canonical(arg(args,0)), arg(args,1));
    if K == WEAK_MAP && !can_be_held_weakly(cx.vm, key) { return Err(cx.vm.type_error("Invalid weak collection key")); }
    if COMPUTED && !cx.vm.is_callable(value) { return Err(cx.vm.type_error("Callback must be a function")); }
    if let Some((_, found)) = find(cx, id, key)? { return Ok(found); }
    if COMPUTED {
        value = cx.call(value, JsValue::UNDEFINED, &[key])?;
        cx.root(value);
    }
    insert::<K>(cx, this, &[key, value])?;
    Ok(value)
}

fn has<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver::<K>(cx,this)?;
    Ok(JsValue::from_bool(find(cx,id,arg(args,0))?.is_some()))
}

fn get<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver::<K>(cx,this)?;
    Ok(find(cx,id,arg(args,0))?.map_or(JsValue::UNDEFINED, |(_,v)| v))
}

fn delete<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver::<K>(cx,this)?;
    let key = arg(args,0);
    let Some((at,_)) = find(cx,id,key)? else { return Ok(JsValue::FALSE) };
    match &mut cx.vm.heap.obj_mut(id).kind {
        ObjectKind::WeakMap(pairs) => { pairs.swap_remove(at); }
        ObjectKind::WeakSet(keys) => { keys.swap_remove(at); }
        _ => { table_delete(cx.vm, id, key); }
    }
    Ok(JsValue::TRUE)
}

fn size<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver::<K>(cx,this)?;
    Ok(JsValue::number(data(cx.vm,id).size as f64))
}

fn clear<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver::<K>(cx,this)?;
    let size = data(cx.vm,id).size;
    for _ in 0..size { cx.vm.tick()?; }
    let d = data_mut(cx.vm,id);
    for (_, indices) in d.buckets.drain() {
        for i in indices { d.entries[i] = None; }
    }
    d.size = 0;
    Ok(JsValue::UNDEFINED)
}

fn for_each<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver::<K>(cx, this)?;
    let callback = arg(args,0);
    if !cx.vm.is_callable(callback) { return Err(cx.vm.type_error("Callback must be a function")); }
    data_mut(cx.vm, id).active_for_each += 1;
    let result = (|| {
        let mut index = 0;
        while let Some(&entry) = data(cx.vm,id).entries.get(index) {
            cx.vm.tick()?;
            index += 1;
            if let Some((k,v)) = entry { cx.call(callback, arg(args,1), &[v,k,this])?; }
        }
        Ok(JsValue::UNDEFINED)
    })();
    data_mut(cx.vm, id).active_for_each -= 1;
    result
}

fn iter<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, kind: IterKind) -> JsResult<JsValue> {
    let target = Some(receiver::<K>(cx,this)?);
    let proto = cx.vm.realm.collection_iter_protos[K];
    let obj = if K == MAP { ObjectKind::MapIterator { target, index:0, kind } } else { ObjectKind::SetIterator { target, index:0, kind } };
    Ok(JsValue::from_obj(cx.vm.alloc_object(Some(proto),obj)))
}

fn keys<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> { iter::<K>(cx,this,IterKind::Keys) }
fn values<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> { iter::<K>(cx,this,IterKind::Values) }
fn entries<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> { iter::<K>(cx,this,IterKind::Entries) }

fn iter_next<const K: usize>(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let pair = this.as_obj().and_then(|o| match (K, &cx.vm.heap.obj(o).kind) {
        (MAP,ObjectKind::MapIterator {target,index,kind}) | (SET,ObjectKind::SetIterator {target,index,kind}) =>
            Some((o,*target,*index,*kind)), _ => None,
    });
    let (obj,target,mut index,kind) = pair.ok_or_else(|| cx.vm.type_error("Incompatible collection iterator receiver"))?;
    let Some(target) = target else { return Ok(iterator::result(cx.vm,JsValue::UNDEFINED,true)) };
    let mut pair = None;
    while let Some(&entry) = data(cx.vm,target).entries.get(index) {
        cx.vm.tick()?;
        index += 1;
        if entry.is_some() { pair = entry; break; }
    }
    if let ObjectKind::MapIterator {target: t, index: i,..} | ObjectKind::SetIterator {target: t, index: i,..} = &mut cx.vm.heap.obj_mut(obj).kind {
        *i=index;
        if pair.is_none() { *t=None; }
    }
    let value = pair.map_or(JsValue::UNDEFINED, |(k,v)| match kind {
        IterKind::Keys => k, IterKind::Values => v, IterKind::Entries => JsValue::from_obj(cx.vm.new_array(vec![k,v])),
    });
    Ok(iterator::result(cx.vm,value,pair.is_none()))
}
