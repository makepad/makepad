//! `Symbol` (ECMA-262 §20.4).

use super::{arg, constant, constructor, getter, methods};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, SymId};
use crate::vm::{JsContext, Vm};

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.symbol_proto;
    let ctor = constructor(vm, "Symbol", 0, symbol_ctor, proto);
    methods(vm, ctor, &[("for", 1, symbol_for), ("keyFor", 1, key_for)]);
    for (name, atom) in [
        ("match", Atom::SYM_MATCH),
        ("matchAll", Atom::SYM_MATCH_ALL),
        ("replace", Atom::SYM_REPLACE),
        ("search", Atom::SYM_SEARCH),
        ("split", Atom::SYM_SPLIT),
        ("iterator", Atom::SYM_ITERATOR),
        ("asyncIterator", Atom::SYM_ASYNC_ITERATOR),
        ("hasInstance", Atom::SYM_HAS_INSTANCE),
        ("toPrimitive", Atom::SYM_TO_PRIMITIVE),
        ("toStringTag", Atom::SYM_TO_STRING_TAG),
        ("species", Atom::SYM_SPECIES),
        ("unscopables", Atom::SYM_UNSCOPABLES),
        ("isConcatSpreadable", Atom::SYM_IS_CONCAT_SPREADABLE),
        ("dispose", Atom::SYM_DISPOSE),
        ("asyncDispose", Atom::SYM_ASYNC_DISPOSE),
    ] {
        constant(vm, ctor, name, JsValue::from_sym(SymId(atom.0)));
    }
    methods(vm, proto, &[("toString", 0, to_string), ("valueOf", 0, value_of)]);
    getter(vm, proto, Atom::DESCRIPTION, "get description", description);
    let tag = vm.new_string("Symbol");
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    let to_primitive = vm.new_native_fn("[Symbol.toPrimitive]", 1, value_of, false);
    vm.define_value(proto, Atom::SYM_TO_PRIMITIVE, JsValue::from_obj(to_primitive), PropFlags(PropFlags::CONFIGURABLE));
}

fn symbol_ctor(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if !cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("Symbol is not a constructor"));
    }
    let d = arg(args, 0);
    let description = if d.is_undefined() { None } else { Some(cx.to_string(d)?) };
    let atom = cx.vm.atoms.new_symbol(description);
    Ok(JsValue::from_sym(SymId(atom.0)))
}

fn symbol_for(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let key = cx.to_string(arg(args, 0))?;
    let atom = cx.vm.atoms.symbol_for(&key);
    Ok(JsValue::from_sym(SymId(atom.0)))
}

fn key_for(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let Some(sym) = arg(args, 0).as_sym() else {
        return Err(cx.vm.type_error("Symbol.keyFor requires a symbol"));
    };
    match cx.vm.atoms.symbol_key_for(Atom(sym.0)) {
        Some(key) => Ok(cx.vm.new_string_rc(key)),
        None => Ok(JsValue::UNDEFINED),
    }
}

/// The symbol `this` is or wraps.
fn this_symbol(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<SymId> {
    if let Some(s) = this.as_sym() {
        return Ok(s);
    }
    if let Some(o) = this.as_obj() {
        if let ObjectKind::BoxedPrimitive(p) = &cx.vm.heap.obj(o).kind {
            if let Some(s) = p.as_sym() {
                return Ok(s);
            }
        }
    }
    Err(cx.vm.type_error("Receiver is not a symbol"))
}

fn to_string(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let sym = this_symbol(cx, this)?;
    let d = cx.vm.atoms.symbol_description(Atom(sym.0));
    Ok(cx.vm.new_string(&format!("Symbol({})", d.as_deref().unwrap_or(""))))
}

fn value_of(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_sym(this_symbol(cx, this)?))
}

fn description(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let sym = this_symbol(cx, this)?;
    match cx.vm.atoms.symbol_description(Atom(sym.0)) {
        Some(d) => Ok(cx.vm.new_string_rc(d)),
        None => Ok(JsValue::UNDEFINED),
    }
}
