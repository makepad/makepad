//! RegExp intrinsics and the five well-known-symbol protocols (ECMA-262 §22.2).
use super::{arg, constructor, getter, methods};
use crate::atom::Atom;
use crate::error::{ErrorKind, JsResult};
use crate::js_string::StrBuf;
use crate::object::{JsObject, ObjectKind, PropFlags};
use crate::regexp::{compile_js, exec::{exec_from, next_start, Input}, CompiledRegExp, RegExpFlags as F};
use crate::value::{JsValue, ObjId, StrId};
use crate::vm::{JsContext, NativeCallback, Vm};
use crate::wtf16::{JsStr, Utf16Builder};
use std::rc::Rc;
use super::regexp_legacy::{record, record_plain};

pub(super) enum OwnedInput { Utf8(StrBuf, bool), Utf16(Rc<[u16]>) }
impl OwnedInput {
    pub(super) fn from_str_id(vm: &Vm, id: StrId) -> Self {
        match vm.heap.ill_formed.get(&id.0) {
            Some(u) => Self::Utf16(u.clone()),
            None => {
                let is_ascii = vm.heap.str_entry(id).is_ascii();
                Self::Utf8(vm.heap.str_buf(id), is_ascii)
            }
        }
    }
    pub(super) fn as_input(&self) -> Input<'_> {
        match self {
            Self::Utf8(s, is_ascii) => Input::from_utf8_hint(s, *is_ascii),
            Self::Utf16(u) => Input::from_utf16(u),
        }
    }
}

#[test]
fn match_prefix_miss_costs_one_tick_and_requires_a_live_protocol() {
    let mut rt = crate::JsRuntime::new();
    rt.eval(r#"
        var m = String.prototype.match, r = /^foo/i, g = /^foo/g, y = /^foo/y;
        var miss = "bar", hit = "FOO";
        miss.match(r);
    "#, "prefix.js").unwrap();
    let [m, r, g, y, miss, hit] = ["m", "r", "g", "y", "miss", "hit"].map(|k| rt.get_global(k));
    let vm = &mut rt.vm;
    vm.charge_atoms();
    assert_eq!(vm.jit_builtin_call(m, miss, &[r], 1), Some((JsValue::NULL, 1)));
    assert_eq!(vm.jit_builtin_call(m, miss, &[r], 0), None);
    assert_eq!(vm.jit_builtin_call(m, hit, &[r], 1), None);
    assert_eq!(vm.jit_builtin_call(m, miss, &[g], 1), None);
    assert_eq!(vm.jit_builtin_call(m, miss, &[y], 1), None);
    rt.eval("RegExp.prototype.exec = function(){ throw 7; }", "override.js").unwrap();
    rt.vm.charge_atoms();
    assert_eq!(rt.vm.jit_builtin_call(m, miss, &[r], 1), None);
}

#[test]
fn regexp_inline_string_zero_rc_alloc() {
    let mut rt = crate::JsRuntime::new();
    let id = rt.vm.new_string("short_ascii").as_str_id().unwrap();
    assert!(matches!(OwnedInput::from_str_id(&rt.vm, id), OwnedInput::Utf8(StrBuf::Inline(..), true)));
    let id = rt.vm.new_string_utf16(&[0xd800]).as_str_id().unwrap();
    assert!(matches!(OwnedInput::from_str_id(&rt.vm, id), OwnedInput::Utf16(_)));
    let result = rt.eval(r#"
        const re = /^short_ascii$/;
        let matches = 0;
        for (let i = 0; i < 10000; i++) if (re.test("short_ascii")) matches++;
        matches === 10000 && /^.$/u.test("😀") && !/^.$/.test("😀")
            && /^\uD800$/.test("\uD800") && !/^\uFFFD$/.test("\uD800")
    "#, "inline.js").unwrap();
    assert_eq!(result, JsValue::TRUE);
}

const FLAG_GETTERS: &[(Atom,&str,NativeCallback)] = &[
    (Atom::HAS_INDICES,"get hasIndices",flag::<{F::HAS_INDICES}>),
    (Atom::GLOBAL,"get global",flag::<{F::GLOBAL}>),
    (Atom::IGNORE_CASE,"get ignoreCase",flag::<{F::IGNORE_CASE}>),
    (Atom::MULTILINE,"get multiline",flag::<{F::MULTILINE}>),
    (Atom::DOT_ALL,"get dotAll",flag::<{F::DOT_ALL}>),
    (Atom::UNICODE,"get unicode",flag::<{F::UNICODE}>),
    (Atom::STICKY,"get sticky",flag::<{F::STICKY}>),
];

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.regexp_proto;
    let ctor = constructor(vm,"RegExp",2,regexp_ctor,proto);
    vm.realm.regexp_ctor = ctor;
    getter(vm,ctor,Atom::SYM_SPECIES,"get [Symbol.species]",species_getter);
    methods(vm,proto,&[("test",1,test),("toString",0,to_string)]);
    let intrinsic = exec as NativeCallback;
    vm.realm.regexp_exec_callback = Some(intrinsic);
    let exec = vm.new_native_fn("exec",1,intrinsic,false);
    vm.realm.regexp_exec = exec;
    vm.define_value(proto,Atom::EXEC,JsValue::from_obj(exec),PropFlags::HIDDEN);
    getter(vm,proto,Atom::SOURCE,"get source",source);
    getter(vm,proto,Atom::FLAGS,"get flags",flags);
    for &(key,name,cb) in FLAG_GETTERS { getter(vm,proto,key,name,cb); }
    let key = vm.atoms.intern("unicodeSets");
    getter(vm,proto,key,"get unicodeSets",flag::<{F::UNICODE_SETS}>);
    let symbols: &[(Atom,&str,u16,NativeCallback)] = &[
        (Atom::SYM_MATCH,"[Symbol.match]",1,symbol_match),
        (Atom::SYM_MATCH_ALL,"[Symbol.matchAll]",1,match_all),
        (Atom::SYM_REPLACE,"[Symbol.replace]",2,replace),
        (Atom::SYM_SEARCH,"[Symbol.search]",1,search),
        (Atom::SYM_SPLIT,"[Symbol.split]",2,split),
    ];
    for &(key,name,len,cb) in symbols {
        let f = vm.new_native_fn(name,len,cb,false);
        vm.define_value(proto,key,JsValue::from_obj(f),PropFlags::HIDDEN);
    }
    let iter = vm.realm.regexp_iter_proto;
    methods(vm,iter,&[("next",0,iter_next)]);
    vm.define_tag(iter, "RegExp String Iterator");
}
pub(super) fn compiled(vm: &Vm, v: JsValue) -> Option<Rc<CompiledRegExp>> {
    vm.regexp_compiled(v.as_obj()?).cloned()
}
pub(crate) fn instance(vm: &mut Vm, proto: ObjId, re: Rc<CompiledRegExp>) -> JsValue {
    let obj = vm.alloc_object(Some(proto),ObjectKind::RegExp(re));
    let shape = vm.realm.regexp_shape;
    let o = vm.heap.obj_mut(obj);
    o.set_shape(shape);
    o.set_slot_raw(0, JsValue::from_i32(0));
    JsValue::from_obj(obj)
}
fn get_rx_prop(cx: &mut JsContext, v: JsValue, key: Atom) -> JsResult<JsValue> {
    match v.as_obj().and_then(|id| plain_method(cx.vm,id,key)) {
        Some(f) => Ok(f),
        None => cx.get_v(v,key),
    }
}
pub(super) fn get_method(cx: &mut JsContext, v: JsValue, key: Atom) -> JsResult<Option<JsValue>> {
    let f = get_rx_prop(cx,v,key)?;
    if f.is_nullish() { Ok(None) } else if cx.vm.is_callable(f) { Ok(Some(f)) }
    else { Err(cx.vm.type_error("Symbol method must be callable")) }
}
pub(super) fn is_regexp(cx: &mut JsContext, v: JsValue) -> JsResult<bool> {
    if !v.is_object() { return Ok(false); }
    let matcher = get_rx_prop(cx,v,Atom::SYM_MATCH)?;
    if matcher.is_undefined() { Ok(compiled(cx.vm,v).is_some()) } else { Ok(cx.vm.truthy(matcher)) }
}
pub(super) fn require_global(cx: &mut JsContext, v: JsValue) -> JsResult<()> {
    if is_regexp(cx,v)? {
        if let Some(re) = intrinsic_flags(cx.vm, v, true) {
            if re.flags.has(F::GLOBAL) { return Ok(()); }
            return Err(cx.vm.type_error("A global regular expression is required"));
        }
        let flags = cx.get_v(v,Atom::FLAGS)?;
        if flags.is_nullish() || !cx.to_string(flags)?.contains('g') {
            return Err(cx.vm.type_error("A global regular expression is required"));
        }
    }
    Ok(())
}
pub(super) fn pattern_string(cx: &mut JsContext, val: JsValue) -> JsResult<Rc<str>> {
    if val.is_undefined() { Ok("".into()) } else { cx.to_string(val) }
}
fn initialize(cx: &mut JsContext, proto: ObjId, p: JsValue, f: JsValue) -> JsResult<JsValue> {
    cx.root(JsValue::from_obj(proto));
    let p_id = if p.is_undefined() { None } else {
        let id = cx.to_str_id(p)?;
        cx.root(JsValue::from_str_id(id));
        Some(id)
    };
    let f = pattern_string(cx,f)?;
    let pat = match p_id {
        Some(id) => cx.vm.js_str(id),
        None => JsStr::Utf8(""),
    };
    let re = compile_js(pat,&f).map_err(|e| cx.vm.throw_error(ErrorKind::SyntaxError,&e.message))?;
    cx.vm.check_alloc(re.approx_bytes())?;
    cx.vm.heap.note_alloc(re.approx_bytes());
    Ok(instance(cx.vm,proto,re))
}
pub(super) fn regexp_create(cx: &mut JsContext, p: JsValue, f: JsValue) -> JsResult<JsValue> {
    initialize(cx,cx.vm.realm.regexp_proto,p,f)
}
fn regexp_ctor(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (mut p,mut f) = (arg(args,0),arg(args,1));
    let yes = is_regexp(cx,p)?;
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() && yes && f.is_undefined()
        && cx.get_v(p,Atom::CONSTRUCTOR)?.as_obj()==Some(cx.vm.realm.regexp_ctor) { return Ok(p); }
    if let Some(re) = compiled(cx.vm,p) {
        p = match &re.pattern_utf16 {
            Some(u) => cx.vm.new_string_utf16(u),
            None => cx.vm.new_string_rc(re.pattern.clone()),
        };
        cx.root(p);
        if f.is_undefined() { f = cx.vm.new_string_rc(re.flags_str.clone()); cx.root(f); }
    } else if yes {
        let original = p;
        p = cx.get_v(original,Atom::SOURCE)?;
        cx.root(p);
        if f.is_undefined() { f = cx.get_v(original,Atom::FLAGS)?; cx.root(f); }
    }
    let proto = cx.prototype_for_new(nt,cx.vm.realm.regexp_proto)?;
    initialize(cx,proto,p,f)
}
fn species_getter(_: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> { Ok(t) }
fn flag<const BIT:u8>(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    if let Some(re) = compiled(cx.vm,t) { Ok(JsValue::from_bool(re.flags.has(BIT))) }
    else if t.as_obj()==Some(cx.vm.realm.regexp_proto) { Ok(JsValue::UNDEFINED) }
    else { Err(cx.vm.type_error("Incompatible RegExp receiver")) }
}
fn source(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    if let Some(re) = compiled(cx.vm,t) {
        Ok(match &re.escaped_source_utf16 {
            Some(u) => cx.vm.new_string_utf16(u),
            None => cx.vm.new_string_rc(re.escaped_source.clone()),
        })
    }
    else if t.as_obj()==Some(cx.vm.realm.regexp_proto) { Ok(cx.vm.new_string("(?:)")) }
    else { Err(cx.vm.type_error("Incompatible RegExp receiver")) }
}
fn object(cx: &mut JsContext, v: JsValue) -> JsResult<ObjId> {
    v.as_obj().ok_or_else(|| cx.vm.type_error("RegExp method requires an object"))
}
fn boolean(cx: &mut JsContext, t: JsValue, key: Atom) -> JsResult<bool> {
    let val = cx.get_v(t,key)?;
    Ok(cx.vm.truthy(val))
}
// Accessor changes bump proto_epoch. Writable data properties may change in
// place, so cache the slot and compare its live value on every dispatch.
#[derive(Clone, Copy)]
struct IntrinsicSlot {
    index: u32,
    expected: ObjId,
}
impl IntrinsicSlot {
    fn matches(self, proto: &JsObject) -> bool {
        self.expected != ObjId::NONE && proto.get_slot_raw(self.index as usize) == JsValue::from_obj(self.expected)
    }
}
pub(crate) struct RegExpProtoCache {
    key: (ObjId, ObjId, u64, u64),
    flag_getters: bool,
    flags: bool,
    species: bool,
    exec: IntrinsicSlot,
    constructor: IntrinsicSlot,
    sym_match: IntrinsicSlot,
    sym_match_all: IntrinsicSlot,
    sym_replace: IntrinsicSlot,
    sym_search: IntrinsicSlot,
    sym_split: IntrinsicSlot,
}
impl RegExpProtoCache {
    fn key(vm: &Vm) -> (ObjId, ObjId, u64, u64) {
        (vm.realm.regexp_proto, vm.realm.regexp_ctor, vm.proto_epoch, vm.heap.gc_runs)
    }

    fn can_dispatch(&self, proto: &JsObject, key: Atom, require_global: bool) -> bool {
        self.method(key).is_some_and(|slot| slot.matches(proto)) && self.exec.matches(proto)
            && (key == Atom::SYM_SEARCH || self.flags)
            && (!require_global || self.sym_match.matches(proto))
            && (!matches!(key,Atom::SYM_SPLIT|Atom::SYM_MATCH_ALL) || self.intrinsic_species(proto))
    }

    fn method(&self, key: Atom) -> Option<IntrinsicSlot> {
        match key {
            Atom::EXEC => Some(self.exec),
            Atom::SYM_MATCH => Some(self.sym_match),
            Atom::SYM_MATCH_ALL => Some(self.sym_match_all),
            Atom::SYM_REPLACE => Some(self.sym_replace),
            Atom::SYM_SEARCH => Some(self.sym_search),
            Atom::SYM_SPLIT => Some(self.sym_split),
            _ => None,
        }
    }
    fn intrinsic_species(&self, proto: &JsObject) -> bool {
        self.species && self.constructor.matches(proto) && self.sym_match.matches(proto)
    }
}

fn intrinsic_fn(vm: &Vm, id: ObjId, cb: NativeCallback) -> bool {
    let ObjectKind::NativeFn { func, .. } = vm.heap.obj(id).kind else { return false };
    vm.fn_realm(id) == vm.current_realm && std::ptr::fn_addr_eq(vm.natives[func.0 as usize],cb)
}
fn intrinsic_getter(vm: &mut Vm, holder: ObjId, key: Atom, cb: NativeCallback) -> bool {
    let Some((crate::object::SlotValue::Accessor { get: Some(get), .. }, _)) =
        vm.get_own(holder,key) else { return false };
    intrinsic_fn(vm,get,cb)
}
#[cold]
fn refresh_proto_cache(vm: &mut Vm) {
    let (proto, ctor) = (vm.realm.regexp_proto, vm.realm.regexp_ctor);
    vm.mark_proto(proto);
    vm.mark_proto(ctor);
    let sets = vm.atoms.intern("unicodeSets");
    let flag_getters = FLAG_GETTERS.iter().all(|&(key,_,cb)| intrinsic_getter(vm,proto,key,cb))
        && intrinsic_getter(vm,proto,sets,flag::<{F::UNICODE_SETS}>);
    let flags = flag_getters && intrinsic_getter(vm,proto,Atom::FLAGS,flags);
    let species = intrinsic_getter(vm,ctor,Atom::SYM_SPECIES,species_getter);
    let obj = vm.heap.obj(proto);
    let shape = vm.heap.shapes.get(obj.shape());
    let slot = |key, expected: ObjId, cb: Option<NativeCallback>| {
        let missing = IntrinsicSlot { index: 0, expected: ObjId::NONE };
        let Some(i) = shape.find(key).filter(|&i| !shape.props[i].flags.accessor()) else { return missing };
        let expected = if let Some(cb) = cb {
            let Some(id) = obj.get_slot_raw(i).as_obj().filter(|&id| intrinsic_fn(vm,id,cb)) else { return missing };
            id
        } else { expected };
        IntrinsicSlot { index: i as u32, expected }
    };
    vm.regexp_scratch.proto_cache = Some(RegExpProtoCache {
        key: RegExpProtoCache::key(vm),
        flag_getters, flags, species,
        exec: slot(Atom::EXEC,vm.realm.regexp_exec,None),
        constructor: slot(Atom::CONSTRUCTOR,ctor,None),
        sym_match: slot(Atom::SYM_MATCH,ObjId::NONE,Some(symbol_match)),
        sym_match_all: slot(Atom::SYM_MATCH_ALL,ObjId::NONE,Some(match_all)),
        sym_replace: slot(Atom::SYM_REPLACE,ObjId::NONE,Some(replace)),
        sym_search: slot(Atom::SYM_SEARCH,ObjId::NONE,Some(search)),
        sym_split: slot(Atom::SYM_SPLIT,ObjId::NONE,Some(split)),
    });
}
#[inline]
fn proto_cache(vm: &mut Vm) -> (&RegExpProtoCache, &JsObject) {
    // Neither the realm nor the native functions are rooted by this cache.
    // A collection can reuse their ids.
    let key = RegExpProtoCache::key(vm);
    if vm.regexp_scratch.proto_cache.as_ref().is_none_or(|c| c.key != key) {
        refresh_proto_cache(vm);
    }
    (vm.regexp_scratch.proto_cache.as_ref().unwrap(), vm.heap.obj(vm.realm.regexp_proto))
}
#[inline]
fn is_plain_regexp(vm: &Vm, id: ObjId) -> bool {
    let o = vm.heap.obj(id);
    o.shape() == vm.realm.regexp_shape && o.proto() == Some(vm.realm.regexp_proto)
        && matches!(o.kind, ObjectKind::RegExp(_))
}
/// Inside the flags getter itself, only the individual accessors matter.
fn intrinsic_flags(vm: &mut Vm, t: JsValue, with_flags: bool) -> Option<Rc<CompiledRegExp>> {
    if !is_plain_regexp(vm,t.as_obj()?) || vm.native_depth + usize::from(with_flags) >= crate::vm::MAX_NATIVE_DEPTH
        || vm.native_stack_remaining() == 0 { return None; }
    let (c,_) = proto_cache(vm);
    if !c.flag_getters || (with_flags && !c.flags) { return None; }
    compiled(vm,t)
}
/// `ToString(Get(t, "flags"))`.
fn get_flags(cx: &mut JsContext, t: JsValue) -> JsResult<Rc<str>> {
    if let Some(re) = intrinsic_flags(cx.vm, t, true) { return Ok(re.flags_str.clone()); }
    let raw = cx.get_v(t,Atom::FLAGS)?;
    cx.to_string(raw)
}
fn match_mode(cx: &mut JsContext, t: JsValue) -> JsResult<(bool,bool)> {
    if let Some(re) = intrinsic_flags(cx.vm,t,true) {
        return Ok((re.flags.has(F::GLOBAL),re.flags.unicode_mode()));
    }
    let raw = cx.get_v(t,Atom::FLAGS)?;
    let flags = cx.to_string(raw)?;
    Ok((flags.contains('g'),flags.contains(['u','v'])))
}
fn flags(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    object(cx,t)?;
    if let Some(re) = intrinsic_flags(cx.vm, t, false) { return Ok(cx.vm.new_string_rc(re.flags_str.clone())); }
    let sets = cx.vm.atoms.intern("unicodeSets");
    let mut result = String::new();
    for (key,ch) in [Atom::HAS_INDICES,Atom::GLOBAL,Atom::IGNORE_CASE,Atom::MULTILINE,Atom::DOT_ALL,Atom::UNICODE,sets,Atom::STICKY]
        .into_iter().zip("dgimsuvy".chars()) {
        if boolean(cx,t,key)? { result.push(ch); }
    }
    Ok(cx.vm.new_string(&result))
}
fn to_string(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    object(cx,t)?;
    let p = cx.get_v(t,Atom::SOURCE)?;
    let p_id = cx.to_str_id(p)?;
    cx.root(JsValue::from_str_id(p_id));
    let f = cx.get_v(t,Atom::FLAGS)?;
    let f_id = cx.to_str_id(f)?;
    let mut out = Utf16Builder::new();
    out.push_char('/');
    out.push_js_str(cx.vm.js_str(p_id));
    out.push_char('/');
    out.push_js_str(cx.vm.js_str(f_id));
    Ok(out.finish_value(cx.vm))
}
fn to_length(cx: &mut JsContext, v: JsValue) -> JsResult<usize> {
    Ok(cx.to_integer(v)?.clamp(0.0,9007199254740991.0) as usize)
}
fn last(cx: &mut JsContext, t: JsValue) -> JsResult<usize> {
    let v = cx.get_v(t,Atom::LAST_INDEX)?;
    to_length(cx,v)
}
pub(super) fn set_last(cx: &mut JsContext, t: JsValue, v: JsValue) -> JsResult<()> {
    // An ordinary RegExp holds `lastIndex` writable in its first slot.
    if let Some(id) = t.as_obj().filter(|&id| v.is_number() && cx.vm.heap.obj(id).shape() == cx.vm.realm.regexp_shape
        && matches!(cx.vm.heap.obj(id).kind, ObjectKind::RegExp(_))) {
        cx.vm.heap.obj_mut(id).set_slot_raw(0, v);
        return Ok(());
    }
    if cx.set_v(t,Atom::LAST_INDEX,v)? { Ok(()) } else { Err(cx.vm.type_error("Cannot set lastIndex")) }
}
pub(super) fn num(n: usize) -> JsValue { JsValue::number(n as f64) }
fn array(vm: &mut Vm, values: Vec<JsValue>) -> JsValue { JsValue::from_obj(vm.new_array(values)) }
fn groups(vm: &mut Vm, id: ObjId, captures: &[JsValue]) -> JsValue {
    let re = vm.regexp_compiled(id).unwrap();
    if re.named_groups.is_empty() { return JsValue::UNDEFINED; }
    let re = re.clone();
    let obj = vm.alloc_object(None,ObjectKind::Ordinary);
    for (name,ids) in &re.named_groups {
        let key = vm.atoms.intern_rc(name);
        let value = ids.iter().map(|&i| captures[i as usize]).find(|v| !v.is_undefined()).unwrap_or(JsValue::UNDEFINED);
        vm.define_value(obj,key,value,PropFlags::DEFAULT);
    }
    JsValue::from_obj(obj)
}
/// One match of `re` from `start` (only at it when `sticky`), with a fresh
/// budget of RegExp steps.
fn attempt(vm: &mut Vm, re: &CompiledRegExp, input: &Input, start: usize, sticky: bool) -> JsResult<Option<(usize,usize)>> {
    let mut fuel = vm.budget.max_regex_steps;
    exec_from(re,input,start,sticky,&mut fuel,&mut vm.regexp_scratch)
        .map_err(|_| vm.budget_exceeded(crate::error::BudgetLimit::RegExpSteps))
}
fn builtin_exec_core(cx: &mut JsContext, t: JsValue, string: JsValue, input: &Input) -> JsResult<bool> {
    let Some(t_id) = t.as_obj() else { return Err(cx.vm.type_error("Incompatible RegExp exec receiver")); };
    if !matches!(cx.vm.heap.obj(t_id).kind, ObjectKind::RegExp(_)) {
        return Err(cx.vm.type_error("Incompatible RegExp exec receiver"));
    }
    let fast_shape = cx.vm.heap.obj(t_id).shape() == cx.vm.realm.regexp_shape;
    let last = if fast_shape {
        let v = cx.vm.heap.obj(t_id).get_slot_raw(0);
        if let Some(i) = v.as_int().filter(|&i| i >= 0) { i as usize } else { to_length(cx, v)? }
    } else {
        last(cx, t)?
    };
    // Re-read after `ToLength(lastIndex)`: `valueOf` may call `RegExp.prototype.compile`.
    let vm = &mut *cx.vm;
    let ObjectKind::RegExp(re) = &vm.heap.obj(t_id).kind else {
        return Err(vm.type_error("Incompatible RegExp exec receiver"));
    };
    let stateful = re.flags.has(F::GLOBAL|F::STICKY);
    let mut fuel = vm.budget.max_regex_steps;
    let hit = exec_from(re,input,if stateful { last } else { 0 },re.flags.has(F::STICKY),&mut fuel,&mut vm.regexp_scratch)
        .map_err(|_| vm.budget_exceeded(crate::error::BudgetLimit::RegExpSteps))?;
    if stateful { set_last(cx,t,num(hit.map_or(0,|(_,end)| end)))?; }
    if hit.is_some() { record(cx.vm,t,string); }
    Ok(hit.is_some())
}
fn builtin_exec(cx: &mut JsContext, t: JsValue, string: JsValue, input: &Input) -> JsResult<JsValue> {
    if !builtin_exec_core(cx,t,string,input)? { return Ok(JsValue::NULL); }
    let id = t.as_obj().unwrap();
    let (start, _) = cx.vm.regexp_scratch.captures.get(0).unwrap();
    let count = cx.vm.regexp_scratch.captures.len();
    let mut values = Vec::with_capacity(count);
    let full_len = input.len();
    // Each ASCII capture costs at most one copy of the input and a string
    // slot. Near either limit keep the precise per-slice checks.
    let ascii = if let Input::Ascii(s) = input {
        let vm = &mut *cx.vm;
        vm.charge_atoms();
        let bound = full_len.saturating_add(crate::gc::STRING_BYTES).saturating_mul(count);
        (full_len <= crate::error::MAX_STRING_BYTES &&
            vm.heap.total_allocated_bytes().saturating_add(bound) <= vm.budget.max_heap_bytes).then_some(*s)
    } else { None };
    for i in 0..count {
        values.push(match cx.vm.regexp_scratch.captures.get(i) {
            Some((0,hi)) if hi == full_len => string,
            Some((lo,hi)) => match ascii {
                Some(s) => Input::ascii_value(cx.vm,&s[lo..hi]),
                None => input.slice_value(cx.vm,lo,hi)?,
            },
            None => JsValue::UNDEFINED,
        });
    }
    let named = groups(cx.vm,id,&values);
    let result = cx.vm.new_array(values);
    let ms = cx.vm.realm.regexp_match_shape;
    cx.vm.heap.obj_mut(result).init_inline_3(ms, num(start), string, named);
    if cx.vm.regexp_compiled(id).unwrap().flags.has(F::HAS_INDICES) {
        let mut spans = Vec::with_capacity(count);
        for i in 0..count {
            spans.push(match cx.vm.regexp_scratch.captures.get(i) {
                Some((lo,hi)) => array(cx.vm,vec![num(lo),num(hi)]),
                None => JsValue::UNDEFINED,
            });
        }
        let named = groups(cx.vm,id,&spans);
        let indices = cx.vm.new_array(spans);
        cx.vm.define_value(indices,Atom::GROUPS,named,PropFlags::DEFAULT);
        cx.vm.define_value(result,Atom::INDICES,JsValue::from_obj(indices),PropFlags::DEFAULT);
    }
    Ok(JsValue::from_obj(result))
}
fn string_arg(cx: &mut JsContext, v: JsValue) -> JsResult<(JsValue,OwnedInput)> {
    // Native arguments already live on the VM stack. Only a conversion
    // creates a new string needing a root across subsequent script calls.
    if let Some(id) = v.as_str_id() { return Ok((v,OwnedInput::from_str_id(cx.vm,id))); }
    let s = cx.to_string_value(v)?;
    cx.root(s);
    Ok((s,OwnedInput::from_str_id(cx.vm,s.as_str_id().unwrap())))
}
#[inline]
fn rejects_prefix(vm: &Vm, o: &JsObject, re: &CompiledRegExp, input: JsValue) -> bool {
    // A non-stateful absolute prefix can reject a borrowed string before
    // acquiring an owned input. ToLength must be free of side effects.
    if re.anchored_start && !re.flags.has(F::GLOBAL|F::STICKY) && o.shape() == vm.realm.regexp_shape
        && o.proto() == Some(vm.realm.regexp_proto) && o.get_slot_raw(0).as_int().is_some_and(|i| i >= 0) {
        if let (Some(lit),Some(id)) = (&re.literal,input.as_str_id()) {
            let Some(entry) = vm.heap.strings.get(id.0) else { return false };
            if entry.is_ascii() {
                let bytes = match entry {
                    crate::js_string::JsString::Inline { byte_len,bytes,.. } => &bytes[..*byte_len as usize],
                    _ => vm.heap.str(id).as_bytes(),
                };
                return !lit.matches_prefix(bytes);
            }
        }
    }
    false
}
pub(super) fn is_string_match(vm: &Vm, callee: JsValue) -> bool {
    callee.as_obj().is_some_and(|id| intrinsic_fn(vm, id, super::string::match_string))
}

/// The ordinary match protocol pays one VM tick before exec. A failed
/// absolute prefix consumes no RegExp steps and leaves the captures intact.
pub(super) fn reject_string_match(vm: &Vm, input: JsValue, pattern: JsValue) -> bool {
    let (Some(text), Some(id)) = (input.as_str_id(), pattern.as_obj()) else { return false };
    let o = vm.heap.obj(id);
    let ObjectKind::RegExp(re) = &o.kind else { return false };
    // Let ordinary dispatch refresh the cache and handle stack or heap limits.
    let Some(cache) = &vm.regexp_scratch.proto_cache else { return false };
    vm.native_depth + 3 < crate::vm::MAX_NATIVE_DEPTH && vm.native_stack_remaining() != 0
        && vm.atoms.unbilled_bytes == 0 && !vm.tick_heap_exceeded()
        && cache.key == RegExpProtoCache::key(vm)
        && cache.can_dispatch(vm.heap.obj(vm.realm.regexp_proto), Atom::SYM_MATCH, false)
        && vm.heap.str_entry(text).unflattened_rope(&vm.heap.ropes, true).is_none()
        && rejects_prefix(vm, o, re, input)
}

impl Vm {
    /// A plain intrinsic call can leave its result unmaterialized. The
    /// compiler marked a dropped temporary, never a local or a parameter.
    pub(crate) fn discarded_exec(&mut self, slot: usize, pc: u32, callback: NativeCallback) -> Option<JsResult<JsValue>> {
        let frame = self.frames.last()?;
        let offset = slot.checked_sub(frame.base as usize)?;
        if frame.args_start == u32::MAX && offset < frame.args_len as usize
            || !self.heap.func(frame.func).drops_result(pc as usize, offset) {
            return None;
        }
        let result = self.match_discarded(slot, callback, self.stack[slot + 1], self.stack[slot + 2])?;
        Some(result.map_err(|()| self.budget_exceeded(crate::error::BudgetLimit::RegExpSteps)))
    }

    /// Native code has checked result liveness and the caller's argument
    /// window. On exhaustion, replay in the published frame to report it.
    #[inline]
    pub fn jit_discarded_regexp(&mut self, callee: JsValue, this: JsValue, input: JsValue, slot: u32) -> Option<JsValue> {
        if callee.as_obj() != Some(self.realm.regexp_exec) || self.native_depth >= crate::vm::MAX_NATIVE_DEPTH {
            return None;
        }
        let ObjectKind::NativeFn { func, .. } = self.heap.obj(self.realm.regexp_exec).kind else { return None };
        self.match_discarded(slot as usize, self.natives[func.0 as usize], this, input)?.ok()
    }

    fn match_discarded(&mut self, slot: usize, callback: NativeCallback, this: JsValue, input: JsValue)
        -> Option<Result<JsValue, ()>>
    {
        use crate::error::MAX_STRING_BYTES;
        use crate::gc::{OBJECT_BYTES, STRING_BYTES};

        if self.open_upvalues.last().is_some_and(|&(at, _)| at >= slot)
            || self.native_stack_remaining() == 0
            || !self.realms.is_empty() && self.fn_realm(self.realm.regexp_exec) != self.current_realm
            || !std::ptr::fn_addr_eq(callback, self.realm.regexp_exec_callback?)
        {
            return None;
        }
        let id = this.as_obj()?;
        let obj = self.heap.obj(id);
        let ObjectKind::RegExp(re) = &obj.kind else { return None };
        if obj.shape() != self.realm.regexp_shape || obj.proto() != Some(self.realm.regexp_proto)
            || re.flags.has(F::HAS_INDICES) || !re.named_groups.is_empty() { return None; }
        let last = obj.get_slot_raw(0).as_int()?;
        if last < 0 { return None; }
        let string = input.as_str_id()?;
        let text = self.heap.str_entry(string);
        if !text.is_ascii() || text.unflattened_rope(&self.heap.ropes, true).is_some() { return None; }

        // Even materializing every capture at full length and the match
        // array must fit. Near a limit retain the ordinary precise checks.
        let n = text.byte_len();
        let entry = n.checked_add(STRING_BYTES + std::mem::size_of::<JsValue>())?;
        let bound = entry.checked_mul(usize::from(re.capture_count) + 1)?
            .checked_add(OBJECT_BYTES + crate::object_data::ARRAY_DATA_BYTES)?;
        if n > MAX_STRING_BYTES || self.stress_gc || self.heap.gc_needed || self.atoms.unbilled_bytes != 0
            || !self.heap.obj(self.realm.array_proto).is_proto()
            || self.heap.total_allocated_bytes().checked_add(bound)? > self.budget.max_heap_bytes
            || self.heap.allocated_bytes.checked_add(bound)? >= self.heap.next_gc_threshold { return None; }
        let input = Input::Ascii(text.as_str(&self.heap));
        let stateful = re.flags.has(F::GLOBAL | F::STICKY);
        let start = if stateful { last as usize } else { 0 };
        let mut fuel = self.budget.max_regex_steps;
        let hit = match exec_from(re,&input,start,re.flags.has(F::STICKY),&mut fuel,&mut self.regexp_scratch) {
            Ok(hit) => hit,
            Err(_) => return Some(Err(())),
        };
        if stateful { self.heap.obj_mut(id).set_slot_raw(0, num(hit.map_or(0, |(_, end)| end))); }
        if hit.is_some() { record_plain(self, string); }
        Some(Ok(JsValue::UNDEFINED))
    }

    /// A known miss of the current realm's intrinsic has no side effects.
    pub fn jit_regexp_reject(&self, callee: JsValue, this: JsValue, input: JsValue) -> bool {
        if callee.as_obj() != Some(self.realm.regexp_exec) || self.native_depth >= crate::vm::MAX_NATIVE_DEPTH {
            return false;
        }
        let ObjectKind::NativeFn { func, .. } = self.heap.obj(self.realm.regexp_exec).kind else { return false };
        if !self.realm.regexp_exec_callback.is_some_and(|exec| std::ptr::fn_addr_eq(self.natives[func.0 as usize], exec)) {
            return false;
        }
        let Some(o) = this.as_obj().and_then(|id| self.heap.objects.get(id.0)) else { return false };
        let ObjectKind::RegExp(re) = &o.kind else { return false };
        rejects_prefix(self, o, re, input)
    }
}
fn exec(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let Some(o) = t.as_obj().map(|id| cx.vm.heap.obj(id)) else {
        return Err(cx.vm.type_error("Incompatible RegExp exec receiver"));
    };
    let ObjectKind::RegExp(re) = &o.kind else {
        return Err(cx.vm.type_error("Incompatible RegExp exec receiver"));
    };
    if rejects_prefix(cx.vm, o, re, arg(a,0)) { return Ok(JsValue::NULL); }
    let (s,text) = string_arg(cx,arg(a,0))?;
    builtin_exec(cx,t,s,&text.as_input())
}
// Ordinary Get(exec) is observable even when the intrinsic fast path can reuse the decoded input.
fn custom_exec(cx: &mut JsContext, t: JsValue, s: JsValue) -> JsResult<Option<JsValue>> {
    cx.vm.tick()?;
    let f = get_rx_prop(cx,t,Atom::EXEC)?;
    if f.as_obj()==Some(cx.vm.realm.regexp_exec) || !cx.vm.is_callable(f) { return Ok(None); }
    let r = cx.call(f,t,&[s])?;
    if r.is_null() || r.is_object() { Ok(Some(r)) } else { Err(cx.vm.type_error("RegExp exec must return an object or null")) }
}
fn regexp_exec(cx: &mut JsContext, t: JsValue, s: JsValue, input: &Input) -> JsResult<JsValue> {
    if let Some(r) = custom_exec(cx,t,s)? { return Ok(r); }
    builtin_exec(cx,t,s,input)
}
fn test(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    object(cx,t)?;
    let (s,text) = string_arg(cx,arg(a,0))?;
    if let Some(r) = custom_exec(cx,t,s)? { return Ok(JsValue::from_bool(!r.is_null())); }
    Ok(JsValue::from_bool(builtin_exec_core(cx,t,s,&text.as_input())?))
}
fn advance(cx: &mut JsContext, t: JsValue, input: &Input, unicode: bool) -> JsResult<()> {
    let i = last(cx,t)?;
    set_last(cx,t,num(input.advance(i,unicode)))
}
fn match_string(cx: &mut JsContext, r: JsValue) -> JsResult<JsValue> {
    let matched = cx.get_index(r,0)?;
    cx.to_string_value(matched)
}
fn match_global(cx: &mut JsContext, s: JsValue, input: &Input, re: &CompiledRegExp) -> JsResult<JsValue> {
    let mut values = Vec::new();
    let mut last = 0;
    loop {
        cx.vm.tick()?;
        let Some((lo,hi)) = attempt(cx.vm,re,input,last,re.flags.has(F::STICKY))? else { break };
        let matched = if lo == 0 && hi == input.len() { s } else { input.slice_value(cx.vm,lo,hi)? };
        values.push(matched);
        last = if lo == hi { input.advance(hi,re.flags.unicode_mode()) } else { hi };
        cx.vm.check_alloc(values.len()*8)?;
    }
    // No script runs between matches. A miss preserves the last successful
    // captures and the caller already set lastIndex to its final value, zero.
    if values.is_empty() { return Ok(JsValue::NULL); }
    record_plain(cx.vm,s.as_str_id().unwrap());
    Ok(array(cx.vm,values))
}
fn symbol_match(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    object(cx,t)?;
    let (s,text) = string_arg(cx,arg(a,0))?;
    let input = text.as_input();
    let (global,unicode) = match_mode(cx,t)?;
    if !global { return regexp_exec(cx,t,s,&input); }
    set_last(cx,t,num(0))?;
    if let Some(re) = compiled(cx.vm,t).filter(|re| re.flags.has(F::GLOBAL) && re.flags.unicode_mode() == unicode && plain_exec(cx.vm,t.as_obj().unwrap())) {
        return match_global(cx,s,&input,&re);
    }
    let mut values = Vec::new();
    loop {
        let mark = cx.root_mark();
        let r = regexp_exec(cx,t,s,&input)?;
        if r.is_null() { break; }
        cx.root(r);
        let matched = match_string(cx,r)?;
        cx.root_reset(mark);
        values.push(cx.root(matched));
        if cx.vm.str_of(matched.as_str_id().unwrap()).is_empty() { advance(cx,t,&input,unicode)?; }
        cx.vm.check_alloc(values.len()*8)?;
    }
    Ok(if values.is_empty() { JsValue::NULL } else { array(cx.vm,values) })
}
fn clone_matcher(cx: &mut JsContext, t: JsValue, sticky: bool) -> JsResult<(JsValue,bool,bool)> {
    let default = JsValue::from_obj(cx.vm.realm.regexp_ctor);
    let ctor = cx.get_v(t, Atom::CONSTRUCTOR)?;
    let species = super::species_override(cx, ctor, "RegExp method requires an object", "Invalid RegExp species")?;
    let ctor = species.map_or(default, |s| cx.root(s));
    let flags = get_flags(cx,t)?;
    let value = if sticky && !flags.contains('y') { cx.vm.new_string(&format!("{flags}y")) } else { cx.vm.new_string_rc(flags.clone()) };
    let rx = cx.construct(ctor,&[t,value],ctor)?;
    Ok((cx.root(rx),flags.contains('g'),flags.contains(['u','v'])))
}
fn match_all(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    object(cx,t)?;
    let (s,_) = string_arg(cx,arg(a,0))?;
    let (rx,global,full_unicode) = clone_matcher(cx,t,false)?;
    let i = last(cx,t)?;
    set_last(cx,rx,num(i))?;
    let id = object(cx,rx)?;
    Ok(match_iterator(cx.vm,id,s.as_str_id().unwrap(),global,full_unicode))
}
fn match_iterator(vm: &mut Vm, regexp: ObjId, string: StrId, global: bool, full_unicode: bool) -> JsValue {
    let kind = ObjectKind::RegExpStringIterator(Box::new(crate::object::RegExpIterData {
        regexp, string, global, full_unicode, done: false,
    }));
    JsValue::from_obj(vm.alloc_object(Some(vm.realm.regexp_iter_proto), kind))
}
fn iter_next(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = object(cx, t)?;
    let ObjectKind::RegExpStringIterator(it) = &cx.vm.heap.obj(id).kind else {
        return Err(cx.vm.type_error("Incompatible RegExp iterator"));
    };
    let (regexp, string, global, full_unicode, done) = (it.regexp, it.string, it.global, it.full_unicode, it.done);
    if done { return Ok(super::iterator::result(cx.vm, JsValue::UNDEFINED, true)); }
    let text = OwnedInput::from_str_id(cx.vm, string);
    let input = text.as_input();
    let rx = JsValue::from_obj(regexp);
    let r = regexp_exec(cx, rx, JsValue::from_str_id(string), &input)?;
    cx.root(r);
    let end = r.is_null();
    if end || !global {
        let ObjectKind::RegExpStringIterator(it) = &mut cx.vm.heap.obj_mut(id).kind else { unreachable!() };
        it.done = true;
    } else {
        let m = match_string(cx,r)?;
        if cx.vm.js_str(m.as_str_id().unwrap()).is_empty() { advance(cx,rx,&input,full_unicode)?; }
    }
    Ok(super::iterator::result(cx.vm,if end { JsValue::UNDEFINED } else { r },end))
}
fn search_plain(vm: &mut Vm, s: JsValue, input: &Input, re: &CompiledRegExp) -> JsResult<JsValue> {
    // With no observable exec we can leave lastIndex untouched, even for
    // an object or negative zero.
    vm.tick()?;
    let Some((start,_)) = attempt(vm,re,input,0,re.flags.has(F::STICKY))? else {
        return Ok(JsValue::from_i32(-1));
    };
    record_plain(vm,s.as_str_id().unwrap());
    Ok(num(start))
}
fn search(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = object(cx,t)?;
    let (s,text) = string_arg(cx,arg(a,0))?;
    if plain_exec(cx.vm,id) {
        let re = compiled(cx.vm,t).unwrap();
        return search_plain(cx.vm,s,&text.as_input(),&re);
    }
    let old = cx.get_v(t,Atom::LAST_INDEX)?;
    cx.root(old);
    if !cx.vm.same_value(old,num(0)) { set_last(cx,t,num(0))?; }
    let r = regexp_exec(cx,t,s,&text.as_input())?;
    cx.root(r);
    let current = cx.get_v(t,Atom::LAST_INDEX)?;
    if !cx.vm.same_value(current,old) { set_last(cx,t,old)?; }
    if r.is_null() { Ok(JsValue::from_i32(-1)) } else { cx.get_v(r,Atom::INDEX) }
}
fn plain_method(vm: &mut Vm, id: ObjId, key: Atom) -> Option<JsValue> {
    if !is_plain_regexp(vm,id) { return None; }
    let (cache,proto) = proto_cache(vm);
    let slot = cache.method(key)?;
    if slot.expected == ObjId::NONE { return None; }
    Some(proto.get_slot_raw(slot.index as usize))
}
fn plain_exec(vm: &mut Vm, id: ObjId) -> bool {
    if !is_plain_regexp(vm,id) { return false; }
    let (cache,proto) = proto_cache(vm);
    cache.exec.matches(proto)
}

/// String's symbol protocols can stay in their caller's frame only if no
/// conversion, method lookup or species construction can execute script.
/// On a miss nothing observable has happened, including for the IsRegExp
/// and global-flag checks that precede replaceAll and matchAll.
pub(super) fn try_dispatch(cx: &mut JsContext, s: JsValue, t: JsValue, extra: JsValue,
                          key: Atom, require_global: bool) -> JsResult<Option<JsValue>> {
    let (Some(string), Some(id)) = (s.as_str_id(),t.as_obj()) else { return Ok(None) };
    if !is_plain_regexp(cx.vm,id) || cx.vm.native_depth + 2 >= crate::vm::MAX_NATIVE_DEPTH
        || cx.vm.native_stack_remaining() == 0 { return Ok(None); }
    if key == Atom::SYM_REPLACE && !extra.is_string() { return Ok(None); }
    if key == Atom::SYM_SPLIT && !extra.is_undefined() && !extra.is_number() { return Ok(None); }
    let (cache,proto) = proto_cache(cx.vm);
    if !cache.can_dispatch(proto, key, require_global) { return Ok(None); }
    let re = cx.vm.regexp_compiled(id).unwrap().clone();
    let global = re.flags.has(F::GLOBAL);
    if require_global && !global { return Err(cx.vm.type_error("A global regular expression is required")); }
    let last = cx.vm.heap.obj(id).get_slot_raw(0);
    // ToLength can replace the program even for non-stateful regexps.
    if (key == Atom::SYM_MATCH_ALL || (!global && matches!(key,Atom::SYM_REPLACE|Atom::SYM_MATCH)))
        && !last.as_int().is_some_and(|i| i >= 0) { return Ok(None); }
    if key == Atom::SYM_MATCH_ALL {
        let unicode = re.flags.unicode_mode();
        let copy = cx.vm.alloc_regexp(re);
        cx.vm.heap.obj_mut(copy).set_slot_raw(0,last);
        return Ok(Some(match_iterator(cx.vm,copy,string,global,unicode)));
    }
    let text = OwnedInput::from_str_id(cx.vm,string);
    let result = match key {
        Atom::SYM_REPLACE => {
            let repl = extra.as_str_id().unwrap();
            let buf;
            let tpl = if repl == cx.vm.empty_str { "" } else {
                if cx.vm.heap.is_ill_formed(repl) { return Ok(None); }
                buf = cx.vm.heap.str_buf(repl);
                &*buf
            };
            let Some(dollar) = plain_template(tpl) else { return Ok(None) };
            if global { cx.vm.heap.obj_mut(id).set_slot_raw(0,JsValue::from_i32(0)); }
            replace_plain(cx,t,s,&text,tpl,dollar,global,&re)?
        }
        Atom::SYM_SPLIT => split_plain(cx,&re,s,&text.as_input(),extra)?,
        Atom::SYM_SEARCH => search_plain(cx.vm,s,&text.as_input(),&re)?,
        Atom::SYM_MATCH if global => {
            cx.vm.heap.obj_mut(id).set_slot_raw(0,JsValue::from_i32(0));
            match_global(cx,s,&text.as_input(),&re)?
        }
        Atom::SYM_MATCH => {
            cx.vm.tick()?;
            builtin_exec(cx,t,s,&text.as_input())?
        }
        _ => return Ok(None),
    };
    Ok(Some(result))
}

/// `split` when its splitter, the `y` copy of `t` the species constructs,
/// can only be seen through the intrinsic `exec`: each sticky attempt then
/// runs on `t`'s own program, with the same operation and RegExp step
/// charges, legacy match record and pieces.
fn split_plain(cx: &mut JsContext, re: &CompiledRegExp, s: JsValue, input: &Input, limit: JsValue) -> JsResult<JsValue> {
    let limit = if limit.is_undefined() { u32::MAX } else { cx.to_uint32(limit)? } as usize;
    let unicode = re.flags.unicode_mode();
    let size = input.len();
    let mut values = Vec::new();
    if limit == 0 { return Ok(array(cx.vm,values)); }
    if size == 0 {
        cx.vm.tick()?;
        match attempt(cx.vm,re,input,0,true)? {
            Some(_) => record_plain(cx.vm,s.as_str_id().unwrap()),
            None => values.push(s),
        }
        return Ok(array(cx.vm,values));
    }
    let piece = |cx: &mut JsContext, lo: usize, hi: usize| -> JsResult<JsValue> {
        let v = if lo == 0 && hi == size { s } else { input.slice_value(cx.vm,lo,hi)? };
        Ok(v)
    };
    // Skipped starts are charged one operation each, as their attempts
    // would be: exactly so while every unit is a start.
    let skips = !unicode || matches!(input, Input::Ascii(_));
    let (mut p, mut q, mut found) = (0, 0, None);
    let mut matched = false;
    'pieces: while q < size {
        if skips {
            // Near the operation limit keep the exact failing attempt.
            if (size - q) as u64 <= cx.vm.fuel {
                let next = next_start(re,input,q,&mut found).unwrap_or(size);
                if next > q {
                    cx.vm.tick()?;
                    cx.vm.charge_fuel((next - q - 1) as u64)?;
                    q = next;
                    if q == size { break; }
                }
            }
        }
        cx.vm.tick()?;
        let Some((_,e)) = attempt(cx.vm,re,input,q,true)? else { q = input.advance(q,unicode); continue };
        matched = true;
        if e == p { q = input.advance(q,unicode); continue; }
        let v = piece(cx,p,q)?;
        values.push(v);
        if values.len() == limit { break 'pieces; }
        for i in 1..cx.vm.regexp_scratch.captures.len() {
            cx.vm.tick()?;
            cx.vm.check_alloc(values.len().saturating_add(1).saturating_mul(16))?;
            let v = match cx.vm.regexp_scratch.captures.get(i) { Some((lo,hi)) => piece(cx,lo,hi)?, None => JsValue::UNDEFINED };
            values.push(v);
            if values.len() == limit { break 'pieces; }
        }
        p = e;
        q = e;
    }
    if matched { record_plain(cx.vm,s.as_str_id().unwrap()); }
    if values.len() < limit { values.push(piece(cx,p,size)?); }
    Ok(array(cx.vm,values))
}

fn split(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    object(cx,t)?;
    let (s,text) = string_arg(cx,arg(a,0))?;
    let input = text.as_input();
    let limit = arg(a,1);
    if limit.is_undefined() || limit.is_number() {
        if let Some(re) = intrinsic_flags(cx.vm,t,true) {
            let (cache,proto) = proto_cache(cx.vm);
            if cache.exec.matches(proto) && cache.intrinsic_species(proto) {
                return split_plain(cx,&re,s,&input,limit);
            }
        }
    }
    let (rx,_,unicode) = clone_matcher(cx,t,true)?;
    let limit = if limit.is_undefined() { u32::MAX } else { cx.to_uint32(limit)? } as usize;
    let mut values = Vec::new();
    if limit==0 { return Ok(array(cx.vm,values)); }
    if input.len()==0 {
        if regexp_exec(cx,rx,s,&input)?.is_null() { values.push(s); }
        return Ok(array(cx.vm,values));
    }
    // Species construction and limit coercion can both change the matcher.
    // Only skip sticky misses after those hooks, on an ordinary ASCII scan.
    let scan = match &input {
        Input::Ascii(text) => compiled(cx.vm, rx).filter(|re| {
            re.flags.has(F::STICKY) && !matches!(re.start_hint, crate::regexp::StartHint::None)
                && plain_exec(cx.vm, rx.as_obj().unwrap())
        }).map(|re| (text.as_bytes(), re)),
        _ => None,
    };
    let (mut p,mut q) = (0,0);
    while q<input.len() {
        if let Some((bytes, re)) = &scan {
            // Near the operation limit keep the exact failing lastIndex.
            if (bytes.len() - q) as u64 <= cx.vm.fuel {
                let next = crate::regexp::scan::find_candidate(&re.start_hint, bytes, q).unwrap_or(bytes.len());
                if next > q {
                    set_last(cx,rx,num(q))?;
                    cx.vm.tick()?;
                    cx.vm.charge_fuel((next - q - 1) as u64)?;
                    q = next;
                    if q == bytes.len() {
                        // A custom species can retain the ordinary clone.
                        set_last(cx,rx,num(0))?;
                        break;
                    }
                }
            }
        }
        let mark = cx.root_mark();
        set_last(cx,rx,num(q))?;
        let r = regexp_exec(cx,rx,s,&input)?;
        if !r.is_null() {
            cx.root(r);
            let e = last(cx,rx)?.min(input.len());
            if e != p && q>=p {
                let first_new = values.len();
                let piece = input.slice_value(cx.vm,p,q)?;
                values.push(cx.root(piece));
                if values.len()==limit { break; }
                let len = cx.length_of(r)?;
                for i in 1..len {
                    cx.vm.tick()?;
                    cx.vm.check_alloc(values.len().saturating_add(1).saturating_mul(16))?;
                    let v = cx.get_index(r,i)?;
                    values.push(cx.root(v));
                    if values.len()==limit { break; }
                }
                if values.len()==limit { break; }
                cx.root_reset(mark);
                cx.vm.temp_roots.extend_from_slice(&values[first_new..]);
                p=e; q=e; continue;
            }
        }
        cx.root_reset(mark);
        q=input.advance(q,unicode);
    }
    if values.len()<limit { values.push(input.slice_value(cx.vm,p,input.len())?); }
    Ok(array(cx.vm,values))
}
fn append_str(vm: &mut Vm, out: &mut Utf16Builder, text: &str) -> JsResult<()> {
    vm.check_string_len(out.approx_bytes().saturating_add(text.len()))?;
    out.push_str(text);
    Ok(())
}
fn append_id(vm: &mut Vm, out: &mut Utf16Builder, id: StrId) -> JsResult<()> {
    let extra = vm.js_str(id).utf16_len().saturating_mul(2);
    vm.check_string_len(out.approx_bytes().saturating_add(extra))?;
    out.push_js_str(vm.js_str(id));
    Ok(())
}
fn substitute(cx: &mut JsContext, mut template: &str, input: &Input, pos: usize, end: usize,
              captures: Option<&[JsValue]>, groups: JsValue, out: &mut Utf16Builder) -> JsResult<()> {
    // Pre-check static output size so huge expansions (e.g. `($1).repeat(65536)`)
    // throw a catchable RangeError immediately instead of exhausting heap budget.
    if let Some(captures) = captures.filter(|_| template.len() >= 1024 && template.contains('$')) {
        let mut est = out.approx_bytes();
        let mut scan = template;
        while let Some(at) = scan.find('$') {
            est = est.saturating_add(at);
            scan = &scan[at + 1..];
            let mut consumed = 1;
            match scan.as_bytes().first().copied() {
                Some(b'$') => est = est.saturating_add(1),
                Some(b'&') => if let Some(id) = captures[0].as_str_id() { est = est.saturating_add(cx.vm.js_str(id).utf16_len()); }
                Some(b'`') => est = est.saturating_add(pos),
                Some(b'\'') => est = est.saturating_add(input.len().saturating_sub(end)),
                Some(b'<') if !groups.is_undefined() && scan.contains('>') => { consumed = scan.find('>').unwrap() + 1; }
                Some(d @ b'0'..=b'9') => {
                    let mut n = (d - b'0') as usize;
                    if let Some(&next @ b'0'..=b'9') = scan.as_bytes().get(1) {
                        let two = n * 10 + (next - b'0') as usize;
                        if two > 0 && two < captures.len() { n = two; consumed = 2; }
                    }
                    if n == 0 || n >= captures.len() { consumed = 0; est = est.saturating_add(1); }
                    else if let Some(id) = captures[n].as_str_id() { est = est.saturating_add(cx.vm.js_str(id).utf16_len()); }
                }
                _ => { consumed = 0; est = est.saturating_add(1); }
            }
            if est > crate::error::MAX_STRING_BYTES {
                return Err(cx.vm.range_error("Invalid string length"));
            }
            scan = &scan[consumed..];
        }
    }
    // Built-in, callback-free replacements can copy spans directly.
    let count = captures.map_or(cx.vm.regexp_scratch.captures.len(), <[JsValue]>::len);
    let append_capture = |cx: &mut JsContext, i: usize, out: &mut Utf16Builder| -> JsResult<()> {
        if let Some(values) = captures {
            if !values[i].is_undefined() {
                let id = cx.to_str_id(values[i])?;
                append_id(cx.vm,out,id)?;
            }
        } else if let Some((lo,hi)) = cx.vm.regexp_scratch.captures.get(i) {
            input.push_slice(cx.vm,lo,hi,out)?;
        }
        Ok(())
    };
    while let Some(at) = template.find('$') {
        cx.vm.tick()?;
        append_str(cx.vm,out,&template[..at])?;
        template = &template[at+1..];
        let first = template.as_bytes().first().copied();
        let mut consumed = 1;
        match first {
            Some(b'$') => append_str(cx.vm,out,"$")?,
            Some(b'&') => append_capture(cx,0,out)?,
            Some(b'`') => input.push_slice(cx.vm,0,pos,out)?,
            Some(b'\'') => input.push_slice(cx.vm,end,input.len(),out)?,
            Some(b'<') if !groups.is_undefined() && template.contains('>') => {
                let close = template.find('>').unwrap();
                consumed = close+1;
                let key = cx.vm.atoms.intern(&template[1..close]);
                let v = cx.get_v(groups,key)?;
                if !v.is_undefined() { let id = cx.to_str_id(v)?; append_id(cx.vm,out,id)?; }
            }
            Some(d @ b'0'..=b'9') => {
                let mut n = (d-b'0') as usize;
                if let Some(&next @ b'0'..=b'9') = template.as_bytes().get(1) {
                    let two = n*10+(next-b'0') as usize;
                    if two>0 && two<count { n=two; consumed=2; }
                }
                if n==0 || n>=count { consumed=0; append_str(cx.vm,out,"$")?; }
                else { append_capture(cx,n,out)?; }
            }
            _ => { consumed=0; append_str(cx.vm,out,"$")?; }
        };
        template = &template[consumed..];
    }
    append_str(cx.vm,out,template)
}
fn plain_template(tpl: &str) -> Option<bool> {
    let dollar = tpl.contains('$');
    // Keep named lookups and large expansions on the materialized path.
    if dollar && (tpl.len() >= 1024 || tpl.contains("$<") || tpl.contains("$'") || tpl.contains("$`")) { return None; }
    Some(dollar)
}
fn replace_plain(cx: &mut JsContext, t: JsValue, s: JsValue, text: &OwnedInput, tpl: &str,
                 dollar: bool, global: bool, re: &CompiledRegExp) -> JsResult<JsValue> {
    let unicode = re.flags.unicode_mode();
    if let (true, OwnedInput::Utf8(buf,false), Some(lit)) = (global,text,&re.literal) {
        if lit.absent_from_utf8(buf,unicode) { cx.vm.tick()?; return Ok(s); }
    }
    let input = text.as_input();
    let mut out = Utf16Builder::new();
    let mut prefix = None;
    let mut next = 0;
    let mut pos = 0;
    let mut matched = false;
    let ascii = matches!(input,Input::Ascii(_)) && tpl.is_ascii();
    loop {
        cx.vm.tick()?;
        let (lo,hi) = if global {
            let Some(span) = attempt(cx.vm,re,&input,pos,re.flags.has(F::STICKY))? else { break };
            span
        } else {
            if !builtin_exec_core(cx,t,s,&input)? { return Ok(s); }
            cx.vm.regexp_scratch.captures.get(0).unwrap()
        };
        if !matched && ascii {
            out = Utf16Builder::Utf8(std::mem::take(&mut cx.vm.regexp_scratch.out_ascii));
        }
        matched = true;
        cx.vm.charge_fuel((cx.vm.regexp_scratch.captures.len()-1) as u64)?;
        // A deletion at either edge can return a single slice. Defer
        // copying the first retained range until there is another one.
        if !tpl.is_empty() || hi != lo {
            if next != lo {
                if tpl.is_empty() && prefix.is_none() && out.approx_bytes() == 0 {
                    prefix = Some((next,lo));
                } else {
                    if let Some((a,b)) = prefix.take() { input.push_slice(cx.vm,a,b,&mut out)?; }
                    input.push_slice(cx.vm,next,lo,&mut out)?;
                }
            }
            if dollar { substitute(cx,tpl,&input,lo,hi,None,JsValue::UNDEFINED,&mut out)?; }
            else if !tpl.is_empty() { append_str(cx.vm,&mut out,tpl)?; }
            next = hi;
        }
        if !global { break; }
        pos = if lo == hi { input.advance(hi,unicode) } else { hi };
    }
    if !matched { return Ok(s); }
    if global { record_plain(cx.vm,s.as_str_id().unwrap()); }
    let result = if let Some((a,b)) = prefix.filter(|_| next == input.len()) {
        input.slice_value(cx.vm,a,b)?
    } else if tpl.is_empty() && prefix.is_none() && out.approx_bytes() == 0 {
        if next == 0 { s } else { input.slice_value(cx.vm,next,input.len())? }
    } else {
        if let Some((a,b)) = prefix { input.push_slice(cx.vm,a,b,&mut out)?; }
        input.push_slice(cx.vm,next,input.len(),&mut out)?;
        if let Utf16Builder::Utf8(buf) = &out {
            if ascii && buf.len() > 1 { JsValue::from_str_id(cx.vm.heap.alloc_str_meta(buf,buf.len() as u32,true)) }
            else { cx.vm.new_string(buf) }
        } else { return Ok(out.finish_value(cx.vm)); }
    };
    if let Utf16Builder::Utf8(mut buf) = out {
        if ascii {
            buf.clear();
            cx.vm.regexp_scratch.out_ascii = buf;
        }
    }
    Ok(result)
}
fn replace(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    object(cx,t)?;
    let (s,text) = string_arg(cx,arg(a,0))?;
    let repl = arg(a,1);
    let template = if cx.vm.is_callable(repl) { None } else {
        let id = cx.to_str_id(repl)?;
        Some(cx.vm.heap.str_buf(id))
    };
    let (global,unicode) = match_mode(cx,t)?;
    if global { set_last(cx,t,num(0))?; }
    if let Some(tpl) = &template {
        if let Some(dollar) = plain_template(tpl) {
            if plain_exec(cx.vm,t.as_obj().unwrap()) {
                let re = compiled(cx.vm,t).unwrap();
                if !global || (re.flags.has(F::GLOBAL) && re.flags.unicode_mode() == unicode) {
                    return replace_plain(cx,t,s,&text,tpl,dollar,global,&re);
                }
            }
        }
    }
    let input = text.as_input();
    let mut matches = Vec::new();
    loop {
        let r = regexp_exec(cx,t,s,&input)?;
        if r.is_null() { break; }
        matches.push(cx.root(r));
        cx.vm.check_alloc(matches.len()*8)?;
        if !global { break; }
        let m = match_string(cx,r)?;
        if cx.vm.js_str(m.as_str_id().unwrap()).is_empty() { advance(cx,t,&input,unicode)?; }
    }
    if matches.is_empty() { return Ok(s); }
    let mut out = Utf16Builder::new();
    let mut next = 0;
    for r in matches {
        let mark = cx.root_mark();
        let len = cx.length_of(r)?;
        let matched = match_string(cx,r)?;
        cx.root(matched);
        let index = cx.get_v(r,Atom::INDEX)?;
        let pos = to_length(cx,index)?.min(input.len());
        let end = pos.saturating_add(cx.vm.js_str(matched.as_str_id().unwrap()).utf16_len()).min(input.len());
        let mut captures = vec![matched];
        for i in 1..len {
            cx.vm.tick()?;
            let v = cx.get_index(r,i)?;
            let v = if v.is_undefined() { v } else { cx.to_string_value(v)? };
            captures.push(cx.root(v));
            cx.vm.check_alloc(captures.len()*8)?;
        }
        let named = cx.get_v(r,Atom::GROUPS)?;
        cx.root(named);
        let mut sub_out = Utf16Builder::new();
        if let Some(template) = &template {
            let named = if named.is_undefined() { named } else { JsValue::from_obj(cx.to_object(named)?) };
            cx.root(named);
            substitute(cx,template,&input,pos,end,Some(&captures),named,&mut sub_out)?;
        } else {
            captures.extend_from_slice(&[num(pos),s]);
            if !named.is_undefined() { captures.push(named); }
            let v = cx.call(repl,JsValue::UNDEFINED,&captures)?;
            let id = cx.to_str_id(v)?;
            append_id(cx.vm,&mut sub_out,id)?;
        }
        if pos>=next {
            input.push_slice(cx.vm,next,pos,&mut out)?;
            match sub_out {
                Utf16Builder::Utf8(ref piece) => append_str(cx.vm,&mut out,piece)?,
                Utf16Builder::Utf16(ref u) => {
                    cx.vm.check_string_len(out.approx_bytes().saturating_add(u.len().saturating_mul(2)))?;
                    out.push_js_str(JsStr::Utf16(u));
                }
            }
            next=end;
        }
        cx.root_reset(mark);
    }
    input.push_slice(cx.vm,next,input.len(),&mut out)?;
    Ok(out.finish_value(cx.vm))
}
