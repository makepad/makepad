//! RegExp intrinsics and the five well-known-symbol protocols (ECMA-262 §22.2).
use super::{arg, constructor, getter, methods};
use crate::atom::Atom;
use crate::error::{ErrorKind, JsException, JsResult};
use crate::object::{ObjectKind, PropFlags};
use crate::regexp::{compile_js, exec::{exec_input, Input}, CompiledRegExp, RegExpFlags as F};
use crate::value::{JsValue, ObjId, StrId};
use crate::vm::{JsContext, NativeCallback, Vm};
use crate::wtf16::{JsStr, Utf16Builder};
use std::rc::Rc;

pub(super) enum OwnedInput { Utf8(Rc<str>, bool), Utf16(Rc<[u16]>) }
impl OwnedInput {
    pub(super) fn from_str_id(vm: &Vm, id: StrId) -> Self {
        match vm.heap.ill_formed.get(&id.0) {
            Some(u) => Self::Utf16(u.clone()),
            None => {
                let is_ascii = vm.heap.str_entry(id).is_ascii();
                Self::Utf8(vm.str_of(id).clone(), is_ascii)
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

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.regexp_proto;
    let ctor = constructor(vm,"RegExp",2,regexp_ctor,proto);
    vm.realm.regexp_ctor = ctor;
    getter(vm,ctor,Atom::SYM_SPECIES,"get [Symbol.species]",|_,t,_| Ok(t));
    methods(vm,proto,&[("test",1,test),("toString",0,to_string)]);
    let exec = vm.new_native_fn("exec",1,exec,false);
    vm.realm.regexp_exec = exec;
    vm.define_value(proto,Atom::EXEC,JsValue::from_obj(exec),PropFlags::HIDDEN);
    getter(vm,proto,Atom::SOURCE,"get source",source);
    getter(vm,proto,Atom::FLAGS,"get flags",flags);
    let accessors: &[(Atom,&str,NativeCallback)] = &[
        (Atom::HAS_INDICES,"get hasIndices",flag::<{F::HAS_INDICES}>),
        (Atom::GLOBAL,"get global",flag::<{F::GLOBAL}>),
        (Atom::IGNORE_CASE,"get ignoreCase",flag::<{F::IGNORE_CASE}>),
        (Atom::MULTILINE,"get multiline",flag::<{F::MULTILINE}>),
        (Atom::DOT_ALL,"get dotAll",flag::<{F::DOT_ALL}>),
        (Atom::UNICODE,"get unicode",flag::<{F::UNICODE}>),
        (Atom::STICKY,"get sticky",flag::<{F::STICKY}>),
    ];
    for &(key,name,cb) in accessors { getter(vm,proto,key,name,cb); }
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
    let tag = vm.new_string("RegExp String Iterator");
    vm.define_value(iter,Atom::SYM_TO_STRING_TAG,tag,PropFlags(PropFlags::CONFIGURABLE));
}
pub(super) fn compiled(vm: &Vm, v: JsValue) -> Option<Rc<CompiledRegExp>> {
    match &vm.heap.obj(v.as_obj()?).kind { ObjectKind::RegExp(re) => Some(re.clone()), _ => None }
}
pub(crate) fn instance(vm: &mut Vm, proto: ObjId, re: Rc<CompiledRegExp>) -> JsValue {
    let obj = vm.alloc_object(Some(proto),ObjectKind::RegExp(re));
    let shape = vm.realm.regexp_shape;
    let o = vm.heap.obj_mut(obj);
    o.set_shape(shape);
    o.set_slot_raw(0, JsValue::from_i32(0));
    JsValue::from_obj(obj)
}
pub(super) fn get_method(cx: &mut JsContext, v: JsValue, key: Atom) -> JsResult<Option<JsValue>> {
    let f = cx.get_v(v,key)?;
    if f.is_nullish() { Ok(None) } else if cx.vm.is_callable(f) { Ok(Some(f)) }
    else { Err(cx.vm.type_error("Symbol method must be callable")) }
}
pub(super) fn is_regexp(cx: &mut JsContext, v: JsValue) -> JsResult<bool> {
    if !v.is_object() { return Ok(false); }
    let matcher = cx.get_v(v,Atom::SYM_MATCH)?;
    if matcher.is_undefined() { Ok(compiled(cx.vm,v).is_some()) } else { Ok(cx.vm.truthy(matcher)) }
}
pub(super) fn require_global(cx: &mut JsContext, v: JsValue) -> JsResult<()> {
    if is_regexp(cx,v)? {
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
fn flags(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    object(cx,t)?;
    let mut result = String::new();
    let sets = cx.vm.atoms.intern("unicodeSets");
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
    if cx.set_v(t,Atom::LAST_INDEX,v)? { Ok(()) } else { Err(cx.vm.type_error("Cannot set lastIndex")) }
}
pub(super) fn num(n: usize) -> JsValue { JsValue::number(n as f64) }
fn array(vm: &mut Vm, values: Vec<JsValue>) -> JsValue { JsValue::from_obj(vm.new_array(values)) }
fn groups(vm: &mut Vm, re: &CompiledRegExp, captures: &[JsValue]) -> JsValue {
    if re.named_groups.is_empty() { return JsValue::UNDEFINED; }
    let obj = vm.alloc_object(None,ObjectKind::Ordinary);
    for (name,ids) in &re.named_groups {
        let key = vm.atoms.intern_rc(name);
        let value = ids.iter().map(|&i| captures[i as usize]).find(|v| !v.is_undefined()).unwrap_or(JsValue::UNDEFINED);
        vm.define_value(obj,key,value,PropFlags::DEFAULT);
    }
    JsValue::from_obj(obj)
}
fn builtin_exec_core(cx: &mut JsContext, t: JsValue, string: JsValue, input: &Input) -> JsResult<Option<(Rc<CompiledRegExp>, crate::regexp::exec::MatchResult)>> {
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
    let re = compiled(cx.vm, t).ok_or_else(|| cx.vm.type_error("Incompatible RegExp exec receiver"))?;
    let stateful = re.flags.has(F::GLOBAL|F::STICKY);
    let mut fuel = cx.vm.budget.max_regex_steps;
    let mut scratch = std::mem::take(&mut cx.vm.regexp_scratch);
    let matched = exec_input(&re,input,if stateful { last } else { 0 },&mut fuel,&mut scratch);
    cx.vm.regexp_scratch = scratch;
    let matched = matched.map_err(|_| JsException::BudgetExceeded)?;
    let Some(m) = matched else {
        if stateful {
            if cx.vm.heap.obj(t_id).shape() == cx.vm.realm.regexp_shape {
                cx.vm.heap.obj_mut(t_id).set_slot_raw(0, JsValue::from_i32(0));
            } else { set_last(cx,t,num(0))?; }
        }
        return Ok(None);
    };
    let (_,end) = m.captures[0].unwrap();
    if stateful {
        if cx.vm.heap.obj(t_id).shape() == cx.vm.realm.regexp_shape {
            cx.vm.heap.obj_mut(t_id).set_slot_raw(0, num(end));
        } else { set_last(cx,t,num(end))?; }
    }
    super::regexp_legacy::record(cx.vm,t,string,&m.captures);
    Ok(Some((re, m)))
}
fn builtin_exec(cx: &mut JsContext, t: JsValue, string: JsValue, input: &Input) -> JsResult<JsValue> {
    let Some((re, m)) = builtin_exec_core(cx, t, string, input)? else { return Ok(JsValue::NULL); };
    let (start, _) = m.captures[0].unwrap();
    let mut values = Vec::with_capacity(m.captures.len());
    let mut spans = Vec::new();
    let has_indices = re.flags.has(F::HAS_INDICES);
    let full_len = input.len();
    for span in m.captures {
        let mut value = JsValue::UNDEFINED;
        let mut indices = JsValue::UNDEFINED;
        if let Some((lo,hi)) = span {
            value = if lo == 0 && hi == full_len { string } else { input.slice_value(cx.vm,lo,hi)? };
            if has_indices { indices = array(cx.vm,vec![num(lo),num(hi)]); }
        }
        values.push(value);
        if has_indices { spans.push(indices); }
    }
    let named = groups(cx.vm,&re,&values);
    let result = cx.vm.new_array(values);
    let ms = cx.vm.realm.regexp_match_shape;
    cx.vm.heap.obj_mut(result).init_inline_3(ms, num(start), string, named);
    if has_indices {
        let named = groups(cx.vm,&re,&spans);
        let indices = cx.vm.new_array(spans);
        cx.vm.define_value(indices,Atom::GROUPS,named,PropFlags::DEFAULT);
        cx.vm.define_value(result,Atom::INDICES,JsValue::from_obj(indices),PropFlags::DEFAULT);
    }
    Ok(JsValue::from_obj(result))
}
fn string_arg(cx: &mut JsContext, v: JsValue) -> JsResult<(JsValue,OwnedInput)> {
    let s = cx.to_string_value(v)?;
    cx.root(s);
    Ok((s,OwnedInput::from_str_id(cx.vm,s.as_str_id().unwrap())))
}
fn exec(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if compiled(cx.vm,t).is_none() { return Err(cx.vm.type_error("Incompatible RegExp exec receiver")); }
    let (s,text) = string_arg(cx,arg(a,0))?;
    builtin_exec(cx,t,s,&text.as_input())
}
// Ordinary Get(exec) is observable even when the intrinsic fast path can reuse the decoded input.
fn regexp_exec(cx: &mut JsContext, t: JsValue, s: JsValue, input: &Input) -> JsResult<JsValue> {
    cx.vm.tick()?;
    let f = cx.get_v(t,Atom::EXEC)?;
    if f.as_obj()==Some(cx.vm.realm.regexp_exec) || !cx.vm.is_callable(f) { return builtin_exec(cx,t,s,input); }
    let r = cx.call(f,t,&[s])?;
    if r.is_null() || r.is_object() { Ok(r) } else { Err(cx.vm.type_error("RegExp exec must return an object or null")) }
}
fn test(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    object(cx,t)?;
    let (s,text) = string_arg(cx,arg(a,0))?;
    let input = text.as_input();
    cx.vm.tick()?;
    let f = cx.get_v(t,Atom::EXEC)?;
    if f.as_obj()==Some(cx.vm.realm.regexp_exec) || !cx.vm.is_callable(f) {
        return Ok(JsValue::from_bool(builtin_exec_core(cx,t,s,&input)?.is_some()));
    }
    let r = cx.call(f,t,&[s])?;
    if r.is_null() || r.is_object() { Ok(JsValue::from_bool(!r.is_null())) }
    else { Err(cx.vm.type_error("RegExp exec must return an object or null")) }
}
fn advance(cx: &mut JsContext, t: JsValue, input: &Input, unicode: bool) -> JsResult<()> {
    let i = last(cx,t)?;
    set_last(cx,t,num(input.advance(i,unicode)))
}
fn match_string(cx: &mut JsContext, r: JsValue) -> JsResult<JsValue> {
    let matched = cx.get_index(r,0)?;
    cx.to_string_value(matched)
}
fn symbol_match(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    object(cx,t)?;
    let (s,text) = string_arg(cx,arg(a,0))?;
    let input = text.as_input();
    let raw_flags = cx.get_v(t,Atom::FLAGS)?;
    let flags = cx.to_string(raw_flags)?;
    if !flags.contains('g') { return regexp_exec(cx,t,s,&input); }
    let unicode = flags.contains(['u','v']);
    set_last(cx,t,num(0))?;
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
fn species(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let default = JsValue::from_obj(cx.vm.realm.regexp_ctor);
    let c = cx.get_v(t,Atom::CONSTRUCTOR)?;
    if c.is_undefined() { return Ok(default); }
    object(cx,c)?;
    let s = cx.get_v(c,Atom::SYM_SPECIES)?;
    if s.is_nullish() { Ok(default) } else if cx.is_constructor(s) { Ok(cx.root(s)) }
    else { Err(cx.vm.type_error("Invalid RegExp species")) }
}
fn clone_matcher(cx: &mut JsContext, t: JsValue, sticky: bool) -> JsResult<(JsValue,bool,bool)> {
    let ctor = species(cx,t)?;
    let f = cx.get_v(t,Atom::FLAGS)?;
    let flags = cx.to_string(f)?;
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
    let kind = ObjectKind::RegExpStringIterator(Box::new(crate::object::RegExpIterData {
        regexp: object(cx, rx)?,
        string: s.as_str_id().unwrap(),
        global,
        full_unicode,
        done: false,
    }));
    Ok(JsValue::from_obj(cx.vm.alloc_object(Some(cx.vm.realm.regexp_iter_proto), kind)))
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
fn search(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    object(cx,t)?;
    let (s,text) = string_arg(cx,arg(a,0))?;
    let old = cx.get_v(t,Atom::LAST_INDEX)?;
    cx.root(old);
    if !cx.vm.same_value(old,num(0)) { set_last(cx,t,num(0))?; }
    let r = regexp_exec(cx,t,s,&text.as_input())?;
    cx.root(r);
    let current = cx.get_v(t,Atom::LAST_INDEX)?;
    if !cx.vm.same_value(current,old) { set_last(cx,t,old)?; }
    if r.is_null() { Ok(JsValue::from_i32(-1)) } else { cx.get_v(r,Atom::INDEX) }
}
fn split(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    object(cx,t)?;
    let (s,text) = string_arg(cx,arg(a,0))?;
    let (rx,_,unicode) = clone_matcher(cx,t,true)?;
    let limit = arg(a,1);
    let limit = if limit.is_undefined() { u32::MAX } else { cx.to_uint32(limit)? } as usize;
    let input = text.as_input();
    let mut values = Vec::new();
    if limit==0 { return Ok(array(cx.vm,values)); }
    if input.len()==0 {
        if regexp_exec(cx,rx,s,&input)?.is_null() { values.push(s); }
        return Ok(array(cx.vm,values));
    }
    let (mut p,mut q) = (0,0);
    while q<input.len() {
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
              captures: &[JsValue], groups: JsValue, out: &mut Utf16Builder) -> JsResult<()> {
    // Pre-check static output size so huge expansions (e.g. `($1).repeat(65536)`)
    // throw a catchable RangeError immediately instead of exhausting heap budget.
    if template.len() >= 1024 && template.contains('$') {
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
    while let Some(at) = template.find('$') {
        cx.vm.tick()?;
        append_str(cx.vm,out,&template[..at])?;
        template = &template[at+1..];
        let first = template.as_bytes().first().copied();
        let mut consumed = 1;
        match first {
            Some(b'$') => append_str(cx.vm,out,"$")?,
            Some(b'&') => { let id = cx.to_str_id(captures[0])?; append_id(cx.vm,out,id)?; }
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
                    if two>0 && two<captures.len() { n=two; consumed=2; }
                }
                if n==0 || n>=captures.len() { consumed=0; append_str(cx.vm,out,"$")?; }
                else if !captures[n].is_undefined() { let id = cx.to_str_id(captures[n])?; append_id(cx.vm,out,id)?; }
            }
            _ => { consumed=0; append_str(cx.vm,out,"$")?; }
        };
        template = &template[consumed..];
    }
    append_str(cx.vm,out,template)
}
fn replace(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    object(cx,t)?;
    let (s,text) = string_arg(cx,arg(a,0))?;
    let input = text.as_input();
    let repl = arg(a,1);
    let template = if cx.vm.is_callable(repl) { None } else { Some(cx.to_string(repl)?) };
    let raw_flags = cx.get_v(t,Atom::FLAGS)?;
    let flags = cx.to_string(raw_flags)?;
    let global = flags.contains('g');
    let unicode = flags.contains(['u','v']);
    if global { set_last(cx,t,num(0))?; }
    if let (Some(tpl), true) = (&template, global && !cx.vm.has_proxies) {
        if !tpl.contains('$') {
            if let Some(re) = compiled(cx.vm, t) {
                let t_id = t.as_obj().unwrap();
                let is_plain = re.flags.has(F::GLOBAL)
                    && !re.flags.has(F::STICKY)
                    && re.flags.unicode_mode() == unicode
                    && cx.vm.heap.obj(t_id).shape() == cx.vm.realm.regexp_shape
                    && cx.vm.heap.obj(t_id).proto() == Some(cx.vm.realm.regexp_proto)
                    && cx.vm.get_own(cx.vm.realm.regexp_proto, Atom::EXEC)
                        .is_some_and(|(s, _)| matches!(s, crate::object::SlotValue::Data(v) if v.as_obj() == Some(cx.vm.realm.regexp_exec)));
                if is_plain {
                    let mut pos = 0usize;
                    let mut next = 0usize;
                    let mut last_caps: Option<Vec<Option<(usize, usize)>>> = None;
                    let mut out = Utf16Builder::new();
                    let mut scratch = std::mem::take(&mut cx.vm.regexp_scratch);
                    let run_res: JsResult<()> = (|| {
                        loop {
                            cx.vm.tick()?;
                            let mut fuel = cx.vm.budget.max_regex_steps;
                            let Some(m) = exec_input(&re, &input, pos, &mut fuel, &mut scratch)
                                .map_err(|_| JsException::BudgetExceeded)? else { break };
                            let (lo, hi) = m.captures[0].unwrap();
                            input.push_slice(cx.vm, next, lo, &mut out)?;
                            append_str(cx.vm, &mut out, tpl)?;
                            next = hi;
                            pos = if lo == hi { input.advance(hi, unicode) } else { hi };
                            last_caps = Some(m.captures);
                        }
                        Ok(())
                    })();
                    cx.vm.regexp_scratch = scratch;
                    run_res?;
                    cx.vm.heap.obj_mut(t_id).set_slot_raw(0, JsValue::from_i32(0));
                    if let Some(caps) = last_caps {
                        super::regexp_legacy::record(cx.vm, t, s, &caps);
                        input.push_slice(cx.vm, next, input.len(), &mut out)?;
                        return Ok(out.finish_value(cx.vm));
                    }
                    return Ok(s);
                }
            }
        }
    }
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
            substitute(cx,template,&input,pos,end,&captures,named,&mut sub_out)?;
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
