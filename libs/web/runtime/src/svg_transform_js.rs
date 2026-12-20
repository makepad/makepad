#![forbid(unsafe_code)]
//! SVG 2 §8.6-8.8: `SVGTransform`, `SVGTransformList` and the factories of both.
//!
//! A list keeps the item objects it handed out in its slots, next to the attribute text they
//! stand for. Every member synchronizes them first (§4.3.4): when the attribute no longer reads
//! that text, items that still have a transform take its value and the others are detached.
//! A change through an item or the list writes all items back into the attribute.
use super::{bound, branded, constant, dom_error, fmt, number, number_prefix, read_only, text, wrapper, write_text, Bound,
    ITEMS, TEXT};
use crate::cssom_extra::geometry::call_hook;
use crate::dom_bindings::require_args;
use crate::js_host::{accessor, arg, method, own, WebHost};
use crate::messaging_js::{define_interface, illegal};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};

pub(super) const LIST: &str = "SVGTransformList";
const ITEM: &str = "SVGTransform";
/// The slots of an item: the list it is in, its type, angle, six matrix entries and rotation
/// center, and its `matrix` object once read.
const OWNER: usize = 0;
const VALUES: usize = 1;
const MATRIX: usize = 11;

/// The transform functions by `SVG_TRANSFORM_*` type.
const KINDS: [&str; 7] = ["unknown", "matrix", "translate", "scale", "rotate", "skewX", "skewY"];

type Affine = [f64; 6];

/// `m` after `n`, both as `[a, b, c, d, e, f]`.
fn mul(m: Affine, n: Affine) -> Affine {
    [m[0] * n[0] + m[2] * n[1], m[1] * n[0] + m[3] * n[1], m[0] * n[2] + m[2] * n[3], m[1] * n[2] + m[3] * n[3],
        m[0] * n[4] + m[2] * n[5] + m[4], m[1] * n[4] + m[3] * n[5] + m[5]]
}

#[derive(Clone, Copy)]
struct Transform {
    kind: usize,
    angle: f64,
    matrix: Affine,
    center: [f64; 2],
}

impl Transform {
    /// The transform function of type `kind` with `args`, `None` for a count it does not take.
    fn new(kind: usize, args: &[f64]) -> Option<Self> {
        let translate = |x, y| [1.0, 0.0, 0.0, 1.0, x, y];
        let radians = args.first()?.to_radians();
        let matrix = match (kind, args) {
            (1, &[a, b, c, d, e, f]) => [a, b, c, d, e, f],
            (2, &[x]) => translate(x, 0.0),
            (2, &[x, y]) => translate(x, y),
            (3, &[s]) => [s, 0.0, 0.0, s, 0.0, 0.0],
            (3, &[x, y]) => [x, 0.0, 0.0, y, 0.0, 0.0],
            (4, &[_] | &[_, _, _]) => {
                let (sin, cos) = radians.sin_cos();
                let turn = [cos, sin, -sin, cos, 0.0, 0.0];
                if let &[_, x, y] = args { mul(mul(translate(x, y), turn), translate(-x, -y)) } else { turn }
            }
            (5, &[_]) => [1.0, 0.0, radians.tan(), 1.0, 0.0, 0.0],
            (6, &[_]) => [1.0, radians.tan(), 0.0, 1.0, 0.0, 0.0],
            _ => return None,
        };
        let center = if let (4, &[_, x, y]) = (kind, args) { [x, y] } else { [0.0; 2] };
        Some(Self { kind, angle: if kind >= 4 { args[0] } else { 0.0 }, matrix, center })
    }

    fn of_matrix(matrix: Affine) -> Self { Self { kind: 1, angle: 0.0, matrix, center: [0.0; 2] } }

    fn text(&self) -> String {
        let [a, b, c, d, e, f] = self.matrix;
        let args = match self.kind {
            1 => vec![a, b, c, d, e, f],
            2 => vec![e, f],
            3 => vec![a, d],
            4 if self.center != [0.0; 2] => vec![self.angle, self.center[0], self.center[1]],
            _ => vec![self.angle],
        };
        format!("{}({})", KINDS[self.kind], args.into_iter().map(fmt).collect::<Vec<_>>().join(" "))
    }

    fn values(&self) -> [f64; MATRIX - VALUES] {
        let [a, b, c, d, e, f] = self.matrix;
        [self.kind as f64, self.angle, a, b, c, d, e, f, self.center[0], self.center[1]]
    }

    fn from_slots(slots: &[JsValue]) -> Self {
        let v: [f64; MATRIX - VALUES] = std::array::from_fn(|i| slots[VALUES + i].as_number().unwrap_or(0.0));
        Self { kind: v[0] as usize, angle: v[1], matrix: [v[2], v[3], v[4], v[5], v[6], v[7]], center: [v[8], v[9]] }
    }
}

/// The transforms of a `transform` attribute, `None` when it does not parse (§8.5).
fn parse(text: &str) -> Option<Vec<Transform>> {
    let space = |c: char| c.is_ascii_whitespace();
    let mut out = Vec::new();
    let mut rest = text.trim_matches(space);
    while !rest.is_empty() {
        let (name, tail) = rest.split_once('(')?;
        let (args, tail) = tail.split_once(')')?;
        let kind = KINDS.iter().skip(1).position(|&k| k == name.trim_end_matches(space))? + 1;
        out.push(Transform::new(kind, &arguments(args)?)?);
        rest = tail.trim_start_matches(|c| space(c) || c == ',');
        // A comma separates two functions.
        if rest.is_empty() && !tail.is_empty() { return None; }
    }
    Some(out)
}

fn arguments(text: &str) -> Option<Vec<f64>> {
    let space = |c: char| c.is_ascii_whitespace();
    let mut out = Vec::new();
    let mut rest = text.trim_matches(space);
    while !rest.is_empty() {
        let (value, tail) = number_prefix(rest)?;
        out.push(value);
        let tail = tail.trim_start_matches(space);
        rest = match tail.strip_prefix(',') {
            Some(next) if next.trim_start_matches(space).is_empty() => return None,
            Some(next) => next.trim_start_matches(space),
            None => tail,
        };
    }
    Some(out)
}

/// A new item holding `value`, in `owner` unless that is `undefined`.
fn new_item(cx: &mut JsContext, owner: JsValue, value: &Transform) -> JsResult<JsValue> {
    let item = wrapper(cx, ITEM, [owner, JsValue::UNDEFINED, JsValue::UNDEFINED, JsValue::UNDEFINED], [JsValue::UNDEFINED; 2])?;
    if let Some(slots) = item.as_obj().and_then(|o| cx.vm.host_internal_mut(o)) {
        slots.resize(MATRIX + 1, JsValue::UNDEFINED);
    }
    store(cx, item, value);
    Ok(item)
}

fn store(cx: &mut JsContext, item: JsValue, value: &Transform) {
    if let Some(slots) = item.as_obj().and_then(|o| cx.vm.host_internal_mut(o)) {
        slots[VALUES..MATRIX].copy_from_slice(&value.values().map(JsValue::number));
    }
}

fn set_owner(cx: &mut JsContext, item: JsValue, owner: JsValue) {
    if let Some(slots) = item.as_obj().and_then(|o| cx.vm.host_internal_mut(o)) { slots[OWNER] = owner; }
}

struct List {
    object: ObjId,
    bound: Bound,
    items: Vec<JsValue>,
}

/// The list `t` after synchronizing its items with the attribute.
fn list(cx: &mut JsContext, t: JsValue) -> JsResult<List> {
    let bound = bound(cx, t, LIST)?;
    let (object, slots) = branded(cx, t, LIST)?;
    let mut items = slots[ITEMS..].to_vec();
    let current = text(cx, bound.element, &bound.content, false)?.unwrap_or_default();
    let known = slots[TEXT];
    if known.is_undefined() || cx.to_string(known)?.to_string() != current {
        let values = parse(&current).unwrap_or_default();
        for item in items.drain(values.len().min(items.len())..) { set_owner(cx, item, JsValue::UNDEFINED); }
        for (&item, value) in items.iter().zip(&values) { store(cx, item, value); }
        for value in &values[items.len()..] { items.push(new_item(cx, JsValue::from_obj(object), value)?); }
        remember(cx, object, &current, &items);
    }
    Ok(List { object, bound, items })
}

/// Notes that `items` are what the attribute text `text` stands for.
fn remember(cx: &mut JsContext, object: ObjId, text: &str, items: &[JsValue]) {
    let text = cx.vm.new_string(text);
    if let Some(slots) = cx.vm.host_internal_mut(object) {
        slots[TEXT] = text;
        slots.truncate(ITEMS);
        slots.extend_from_slice(items);
    }
}

/// Writes the items of `list` into the attribute and answers `result`.
fn commit(cx: &mut JsContext, list: &List, result: JsValue) -> JsResult<JsValue> {
    let texts: Vec<String> = list.items.iter().filter_map(|i| i.as_obj().and_then(|o| cx.vm.host_internal(o)))
        .map(|slots| Transform::from_slots(slots).text()).collect();
    let text = texts.join(" ");
    remember(cx, list.object, &text, &list.items);
    let mark = cx.root_mark();
    cx.root(result);
    let written = write_text(cx, list.bound.element, &list.bound.content, &text);
    cx.root_reset(mark);
    written.map(|()| result)
}

/// The value of the item `t`, after synchronizing the list it is in.
fn value(cx: &mut JsContext, t: JsValue) -> JsResult<Transform> {
    let (object, slots) = branded(cx, t, ITEM)?;
    if !slots[OWNER].is_object() { return Ok(Transform::from_slots(&slots)); }
    list(cx, slots[OWNER])?;
    Ok(Transform::from_slots(cx.vm.host_internal(object).unwrap_or_default()))
}

/// Gives the item `t` another value, which its list writes into the attribute.
fn change(cx: &mut JsContext, t: JsValue, value: &Transform) -> JsResult<JsValue> {
    let (object, slots) = branded(cx, t, ITEM)?;
    let owner = if slots[OWNER].is_object() { Some(list(cx, slots[OWNER])?) } else { None };
    if let Some(owner) = &owner { read_only(cx, owner.bound.a == 1)?; }
    store(cx, t, value);
    let item = JsValue::from_obj(object);
    match owner {
        Some(owner) if owner.items.contains(&item) => commit(cx, &owner, JsValue::UNDEFINED),
        _ => Ok(JsValue::UNDEFINED),
    }
}

/// The `DOMMatrix2DInit` `init` as a matrix transform.
fn of_init(cx: &mut JsContext, init: JsValue) -> JsResult<Transform> {
    let entries = call_hook(cx, "fixup2D", &[init])?;
    let mut matrix = [0.0; 6];
    for (i, slot) in matrix.iter_mut().enumerate() {
        let entry = cx.get_index(entries, i)?;
        *slot = cx.to_number(entry)?;
    }
    Ok(Transform::of_matrix(matrix))
}

/// The members of `SVGTransformList`.
pub(super) fn list_op(cx: &mut JsContext, t: JsValue, args: &[JsValue], op: &str) -> JsResult<JsValue> {
    branded(cx, t, LIST)?;
    let takes_item = matches!(op, "initialize" | "appendItem" | "insertItemBefore" | "replaceItem");
    let takes_index = matches!(op, "getItem" | "removeItem" | "insertItemBefore" | "replaceItem");
    require_args(cx, args, usize::from(takes_item) + usize::from(takes_index))?;
    let given = if takes_item { Some(value(cx, args[0])?) } else { None };
    let index = if takes_index { cx.to_uint32(args[usize::from(takes_item)])? as usize } else { 0 };
    let mut list = list(cx, t)?;
    let count = list.items.len();
    match op {
        "length" => return Ok(JsValue::number(count as f64)),
        "getItem" if index < count => return Ok(list.items[index]),
        "getItem" => {}
        _ => read_only(cx, list.bound.a == 1)?,
    }
    if matches!(op, "getItem" | "removeItem" | "replaceItem") && index >= count {
        return Err(dom_error(cx, "IndexSizeError", "The index is out of range"));
    }
    if op == "consolidate" && count == 0 { return Ok(JsValue::NULL); }
    let owner = JsValue::from_obj(list.object);
    // An item that is in a list already goes in as a copy.
    let placed = match given {
        Some(value) => {
            let (object, slots) = branded(cx, args[0], ITEM)?;
            if slots[OWNER].is_object() { new_item(cx, owner, &value)? } else { JsValue::from_obj(object) }
        }
        None if op == "consolidate" => {
            let product = list.items.iter().filter_map(|i| i.as_obj().and_then(|o| cx.vm.host_internal(o)))
                .map(|slots| Transform::from_slots(slots).matrix).reduce(mul).expect("the list has an item");
            new_item(cx, owner, &Transform::of_matrix(product))?
        }
        None => JsValue::UNDEFINED,
    };
    let removed = match op {
        "replaceItem" => list.items.splice(index..=index, [placed]).collect::<Vec<_>>(),
        "insertItemBefore" => list.items.splice(index.min(count)..index.min(count), [placed]).collect(),
        "appendItem" => list.items.splice(count.., [placed]).collect(),
        "removeItem" => vec![list.items.remove(index)],
        "clear" => std::mem::take(&mut list.items),
        _ => std::mem::replace(&mut list.items, vec![placed]),
    };
    for &item in &removed { set_owner(cx, item, JsValue::UNDEFINED); }
    set_owner(cx, placed, owner);
    commit(cx, &list, if op == "removeItem" { removed[0] } else { placed })
}

/// `SVGTransform.matrix`: one matrix object, which reads and writes the transform.
fn matrix(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let (object, slots) = branded(cx, t, ITEM)?;
    if slots[MATRIX].is_object() { return Ok(slots[MATRIX]); }
    let read = cx.vm.new_native_fn("", 0, |cx, t, _| {
        let entries = value(cx, t)?.matrix.map(JsValue::number);
        Ok(JsValue::from_obj(cx.vm.new_array(entries.to_vec())))
    }, false);
    let write = cx.vm.new_native_fn("", 6, |cx, t, a| {
        let mut entries = [0.0; 6];
        for (slot, &v) in entries.iter_mut().zip(a) { *slot = cx.to_number(v)?; }
        change(cx, t, &Transform::of_matrix(entries))
    }, false);
    let args = [t, JsValue::from_obj(read), JsValue::from_obj(write)];
    let mark = cx.root_mark();
    for value in args { cx.root(value); }
    let made = call_hook(cx, "boundMatrix", &args);
    cx.root_reset(mark);
    let made = made?;
    if let Some(slots) = cx.vm.host_internal_mut(object) { slots[MATRIX] = made; }
    Ok(made)
}

/// The interfaces; their wrapper classes are registered with them.
pub(super) fn install(vm: &mut Vm, h: &mut WebHost) {
    for name in [ITEM, LIST] {
        vm.register_host_class(name);
        define_interface(vm, h, name, "", illegal);
    }
    let item = h.bootstrap_root_proto(ITEM);
    let ctor = own(vm, item, "constructor").as_obj().expect("interface object");
    for (index, kind) in KINDS.into_iter().enumerate() {
        constant(vm, &[item, ctor], &format!("SVG_TRANSFORM_{}", kind.to_ascii_uppercase()), index);
    }
    accessor(vm, item, "type", Some(|cx, t, _| Ok(JsValue::number(value(cx, t)?.kind as f64))), None);
    accessor(vm, item, "matrix", Some(|cx, t, _| matrix(cx, t)), None);
    accessor(vm, item, "angle", Some(|cx, t, _| Ok(JsValue::number(f64::from(value(cx, t)?.angle as f32)))), None);
    method(vm, item, "setMatrix", 0, |cx, t, a| {
        branded(cx, t, ITEM)?;
        let value = of_init(cx, arg(a, 0))?;
        change(cx, t, &value)
    });
    macro_rules! setters {
        ($($name:literal $count:literal $kind:literal),*) => { $(
            method(vm, item, $name, $count, |cx, t, a| {
                branded(cx, t, ITEM)?;
                require_args(cx, a, $count)?;
                let mut args = [0.0; $count];
                for (slot, &v) in args.iter_mut().zip(a) { *slot = number(cx, v)?; }
                change(cx, t, &Transform::new($kind, &args).expect("the argument count of the function"))
            });
        )* };
    }
    setters!("setTranslate" 2 2, "setScale" 2 3, "setRotate" 3 4, "setSkewX" 1 5, "setSkewY" 1 6);

    let list = h.bootstrap_root_proto(LIST);
    list_members!(vm, list, list_op);
    method(vm, list, "consolidate", 0, |cx, t, a| list_op(cx, t, a, "consolidate"));
    method(vm, list, "createSVGTransformFromMatrix", 0, |cx, _, a| from_matrix(cx, a));
}

fn from_matrix(cx: &mut JsContext, a: &[JsValue]) -> JsResult<JsValue> {
    let value = of_init(cx, arg(a, 0))?;
    new_item(cx, JsValue::UNDEFINED, &value)
}

/// The factories of `SVGSVGElement`.
pub(super) fn install_factories(vm: &mut Vm, h: &WebHost) {
    let root = h.bootstrap_root_proto("SVGSVGElement");
    method(vm, root, "createSVGTransform", 0, |cx, _, _| {
        new_item(cx, JsValue::UNDEFINED, &Transform::of_matrix([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]))
    });
    method(vm, root, "createSVGTransformFromMatrix", 0, |cx, _, a| from_matrix(cx, a));
}
