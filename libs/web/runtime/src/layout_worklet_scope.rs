#![forbid(unsafe_code)]
//! Layout worklet globals and the promise checkpoint between child requests.

use super::{Definition, LayoutOptions, Scope, Worklet};
use crate::cssom_js::typed_om;
use crate::js_host::{arg, method, report_throw, with_host};
use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsRuntime, JsValue, ObjId, PropFlags};
use makepad_web_css::{ComputedStyle, StyleEngine};
use makepad_web_layout::custom_layout::{ChildResult, Constraints, Invocation, LayoutResult, LayoutWorklet};
use std::collections::HashSet;
use std::sync::OnceLock;

pub(super) struct Runner<'a> {
    pub worklet: &'a Worklet,
    pub engine: &'a StyleEngine,
}

pub(super) fn install(cx: &mut JsContext) -> JsResult<ObjId> {
    let mark = cx.root_mark();
    let typed = typed_om::hooks(cx)?;
    cx.root(typed);
    let native = cx.vm.alloc_ordinary(None);
    cx.root(JsValue::from_obj(native));
    method(cx.vm, native, "seal", 1, seal);
    method(cx.vm, native, "register", 4, register);
    method(cx.vm, native, "clone", 1, |cx, _, a| {
        let wire = crate::structured_wire::serialize_for_worker(cx, arg(a, 0), JsValue::UNDEFINED, false)?;
        Ok(crate::structured_wire::deserialize_wire(cx, wire)?.0)
    });
    let glue = crate::cache_js::compile_function(cx, SCOPE, "layout-worklet-scope")?;
    cx.root(JsValue::from_obj(glue));
    let dispatcher = cx.call(JsValue::from_obj(glue), JsValue::UNDEFINED, &[typed, JsValue::from_obj(native)])?;
    let id = dispatcher.as_obj().ok_or_else(|| cx.vm.type_error("Missing layout dispatcher"))?;
    with_host(cx, |_, h| { h.frames.frame_protos.insert((h.page.doc, "LayoutDispatch"), id); Ok(()) })?;
    cx.root_reset(mark);
    Ok(id)
}

fn seal(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    static ECMASCRIPT: OnceLock<HashSet<String>> = OnceLock::new();
    let language = ECMASCRIPT.get_or_init(|| JsRuntime::new().with_context(None, |cx| {
        let keys = cx.vm.own_keys(cx.vm.global);
        Ok(keys.into_iter().filter(|&k| !cx.vm.atoms.is_symbol(k)).map(|k| cx.vm.atoms.to_rc(k).to_string()).collect())
    }).unwrap_or_default());
    let exposed = a.iter().skip(1).map(|&v| Ok(cx.to_string(v)?.to_string())).collect::<JsResult<HashSet<_>>>()?;
    let vm = &mut *cx.vm;
    let global = vm.global;
    vm.set_object_proto(global, arg(a, 0).as_obj());
    for key in vm.own_keys(global) {
        if vm.atoms.is_symbol(key) { continue; }
        let name = vm.atoms.to_rc(key);
        if language.contains(&*name) || exposed.contains(&*name) { continue; }
        if !vm.delete_own(global, key) { vm.define_value(global, key, JsValue::UNDEFINED, PropFlags::HIDDEN); }
    }
    Ok(JsValue::UNDEFINED)
}

fn register(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let name = cx.to_string(arg(a, 0))?.to_string();
    let options = LayoutOptions { blockify: arg(a, 1).as_bool() == Some(true), manual: arg(a, 2).as_bool() == Some(true) };
    let count = arg(a, 3).as_number().unwrap_or_default() as usize;
    let mut definition = Definition { options, properties: Vec::new(), child_properties: Vec::new() };
    for (i, &v) in a.iter().skip(4).enumerate() {
        let mut key = cx.to_string(v)?.to_string();
        if key.starts_with("--") {
            if key.len() == 2 { continue; }
        } else {
            key.make_ascii_lowercase();
            if makepad_web_css::validate_declaration(&key, "inherit").is_none() { continue; }
        }
        let list = if i < count { &mut definition.properties } else { &mut definition.child_properties };
        list.push(key);
    }
    with_host(cx, |_, h| { h.layouts.registered.insert(name, definition); Ok(JsValue::UNDEFINED) })
}

fn values(cx: &mut JsContext, engine: &StyleEngine, style: &ComputedStyle, keys: &[String]) -> JsValue {
    let mut list = Vec::with_capacity(keys.len() * 3);
    for key in keys {
        let text = if key.starts_with("--") {
            style.custom_properties.get(key).map(|v| makepad_web_css::tokenizer::serialize(v).trim().to_owned()).unwrap_or_default()
        } else if key == "transform" {
            typed_om::transform_list(&style.box_style.fx.transform).unwrap_or_else(|| "none".into())
        } else {
            typed_om::computed_value(style, key).unwrap_or_else(||
                makepad_web_css::serialize_computed_property(style, None, None, Default::default(), key))
        };
        let listing = engine.registry().get(key).map(|r| typed_om::listing(&r.syntax));
        for v in [Some(key.as_str()), Some(&text), listing] {
            let item = v.map_or(JsValue::NULL, |s| cx.vm.new_string(s));
            list.push(cx.root(item));
        }
    }
    let array = cx.vm.new_array(list);
    cx.root(JsValue::from_obj(array))
}

enum Step {
    Request(usize, Option<Constraints>),
    Done(LayoutResult),
}

// Fragment measures can include a subtraction of a trailing space. Remove
// single-precision cancellation noise at CSS layout-unit boundaries before
// exposing the result as a JS double. Preserve other fractional lengths.
fn number(n: f32) -> JsValue {
    let v = f64::from(n);
    let unit = (v * 64.).round() / 64.;
    JsValue::number(if (unit - v).abs() <= v.abs() * f64::from(f32::EPSILON) { unit } else { v })
}
fn optional(n: Option<f32>) -> JsValue { n.map_or(JsValue::NULL, number) }

impl Scope {
    fn start(&mut self, call: Invocation<'_>, definition: &Definition, engine: &StyleEngine) -> JsResult<()> {
        self.js.with_context(Some(&mut *self.host), |cx| {
            let mark = cx.root_mark();
            let name = cx.vm.new_string(call.name);
            let mut args = vec![number(0.), cx.root(name), JsValue::number(call.order.into()), JsValue::from_bool(call.constraints.is_some())];
            args.extend(call.edges.map(number));
            let c = call.constraints.unwrap_or_default();
            args.extend(c.fixed.into_iter().chain(c.available).chain(c.percentage).map(optional));
            args.push(values(cx, engine, call.style, &definition.properties));
            let mut children = Vec::new();
            for (order, style) in call.children {
                children.push(JsValue::number(order.into()));
                children.push(values(cx, engine, style, &definition.child_properties));
            }
            let children = cx.vm.new_array(children);
            args.push(cx.root(JsValue::from_obj(children)));
            let result = cx.call(JsValue::from_obj(self.dispatch), JsValue::UNDEFINED, &args);
            cx.root_reset(mark);
            result.map(|_| ())
        })
    }

    fn next(&mut self, remaining: &mut usize) -> Option<Step> {
        let ran = self.js.run_microtasks_bounded(*remaining, Some(&mut *self.host), report_throw).ok()?;
        *remaining = remaining.saturating_sub(ran);
        self.js.take_promise_rejections();
        self.js.with_context(Some(&mut *self.host), |cx| {
            let mark = cx.root_mark();
            let packet = cx.call(JsValue::from_obj(self.dispatch), JsValue::UNDEFINED, &[number(1.)])?;
            cx.root(packet);
            let len = packet.as_obj().and_then(|id| cx.vm.array_len(id)).unwrap_or_default();
            let numbers = (0..len).map(|i| Ok(cx.get_index(packet, i as usize)?.as_number().map(|n| n as f32)))
                .collect::<JsResult<Vec<_>>>();
            cx.root_reset(mark);
            numbers
        }).ok().and_then(|v| match v.as_slice() {
            [Some(0.), Some(index)] => Some(Step::Request(*index as usize, None)),
            [Some(1.), Some(index), fi, fb, ai, ab, pi, pb] => Some(Step::Request(*index as usize, Some(Constraints {
                fixed: [*fi, *fb], available: [*ai, *ab], percentage: [*pi, *pb],
            }))),
            [Some(2.), Some(min), Some(max)] => Some(Step::Done(LayoutResult::Intrinsic { min: *min, max: *max })),
            [Some(3.), inline, Some(block), baseline, rest @ ..] => {
                let placements = rest.chunks_exact(3).map(|v| Some((v[0]? as usize, v[1]?, v[2]?))).collect::<Option<_>>()?;
                Some(Step::Done(LayoutResult::Fragment { inline: *inline, block: *block, baseline: *baseline, placements }))
            }
            _ => None,
        })
    }

    fn dispatch(&mut self, args: &[JsValue]) -> JsResult<()> {
        self.js.with_context(Some(&mut *self.host), |cx| cx.call(JsValue::from_obj(self.dispatch), JsValue::UNDEFINED, args).map(|_| ()))
    }
}

impl LayoutWorklet for Runner<'_> {
    fn options(&self, name: &str) -> Option<LayoutOptions> { self.worklet.definitions.get(name).map(|d| d.options) }

    fn invoke(&self, call: Invocation<'_>, child: &mut dyn FnMut(usize, Option<Constraints>) -> Option<ChildResult>) -> Option<LayoutResult> {
        let definition = self.worklet.definitions.get(call.name)?;
        let realm = &self.worklet.scope;
        let mut remaining = realm.borrow().host.config.max_microtasks_per_turn;
        realm.borrow_mut().start(call, definition, self.engine).ok()?;
        let result = (|| loop {
            let step = realm.borrow_mut().next(&mut remaining)?;
            match step {
                Step::Done(result) => return Some(result),
                Step::Request(index, request) => {
                    let result = child(index, request)?;
                    let [a, b] = result.sizes.map(number);
                    let handle = result.fragment.map_or(JsValue::NULL, |i| JsValue::number(i as f64));
                    realm.borrow_mut().dispatch(&[number(2.), a, b, optional(result.baseline), handle]).ok()?;
                }
            }
        })();
        realm.borrow_mut().dispatch(&[number(3.), JsValue::from_bool(result.is_some())]).ok()?;
        result
    }
}

// A stack keeps parent promises and cloned data rooted while a child enters
// the same realm. The request queue and its fragment handles belong to one
// invocation. Neither a stale child nor a stale fragment can cross that boundary.
const SCOPE: &str = r#"(function(typed, native) {
"use strict";
const global = globalThis, definitions = new Map(), frames = [], slots = new WeakMap();
const last = () => frames[frames.length - 1];
function dictionary(value) {
    if (value == null) return {};
    if (typeof value !== "object" && typeof value !== "function") throw new TypeError("Expected a dictionary");
    return value;
}
function sequence(value) {
    if (value === undefined) return [];
    if (!value || typeof value !== "object" || typeof value[Symbol.iterator] !== "function") throw new TypeError("Expected a sequence");
    return Array.from(value);
}
function finite(v) {
    const n = +v;
    if (!Number.isFinite(n)) throw new TypeError("Expected a finite length");
    return n;
}
const optional = v => v === undefined ? null : finite(v);
const illegal = () => { throw new TypeError("Illegal constructor"); };
function make(cls, fields) {
    const object = Object.create(cls.prototype);
    slots.set(object, fields);
    return object;
}
function data(object) {
    const s = slots.get(object);
    if (!s) throw new TypeError("Illegal invocation");
    return s;
}
function styleMap(properties) {
    const map = new Map();
    for (let i = 0; i < properties.length; i += 3) map.set(properties[i], [properties[i+1], properties[i+2]]);
    return typed.valueMap(map);
}
class WorkletGlobalScope { constructor() { illegal(); } }
class LayoutWorkletGlobalScope extends WorkletGlobalScope {
    registerLayout(name, ctor) {
        name = String(name);
        if (!name || typeof ctor !== "function") throw new TypeError("Invalid layout registration");
        if (definitions.has(name)) throw new DOMException("Layout is already registered", "InvalidModificationError");
        Reflect.construct(Object, [], ctor);
        const properties = sequence(ctor.inputProperties).map(String);
        const childProperties = sequence(ctor.childInputProperties).map(String);
        const options = dictionary(ctor.layoutOptions);
        const display = options.childDisplay === undefined ? "block" : String(options.childDisplay);
        const sizing = options.sizing === undefined ? "block-like" : String(options.sizing);
        if (!["block","normal"].includes(display) || !["block-like","manual"].includes(sizing))
            throw new TypeError("Invalid layout options");
        const {layout, intrinsicSizes} = ctor.prototype;
        if (typeof layout !== "function" || typeof intrinsicSizes !== "function") throw new TypeError("Missing layout callbacks");
        native.register(name, display === "block", sizing === "manual", properties.length, ...properties, ...childProperties);
        definitions.set(name, {ctor, layout, intrinsicSizes, sizing});
    }
}
class LayoutEdges { constructor() { illegal(); } }
class LayoutConstraints { constructor() { illegal(); } }
class ChildBreakToken { constructor() { illegal(); } }
class BreakToken { constructor() { illegal(); } }
class IntrinsicSizes { constructor() { illegal(); } }
class LayoutFragment {
    constructor() { illegal(); }
    get inlineOffset() { return data(this).inlineOffset; }
    set inlineOffset(v) { data(this).inlineOffset = finite(v); }
    get blockOffset() { return data(this).blockOffset; }
    set blockOffset(v) { data(this).blockOffset = finite(v); }
}
class FragmentResult {
    constructor(options = {}) {
        const o = dictionary(options);
        slots.set(this, {inlineSize: finite(o.inlineSize ?? 0), blockSize: finite(o.blockSize ?? 0),
            autoBlockSize: finite(o.autoBlockSize ?? 0), childFragments: sequence(o.childFragments),
            data: o.data ?? null, baseline: optional(o.baseline), breakToken: o.breakToken});
    }
}
function enqueue(child, args, value, fragmentation) {
    const s = data(child), frame = last();
    if (!frame || frame !== s.frame || frame.done) throw new DOMException("Inactive layout child", "InvalidStateError");
    return new Promise(resolve => frame.pending.push({resolve, child, order:s.order, args, value, fragmentation}));
}
class LayoutChild {
    constructor() { illegal(); }
    async intrinsicSizes() { return enqueue(this, [0, data(this).index]); }
    async layoutNextFragment(options, token) {
        const o = dictionary(options);
        if (token != null && (!(token instanceof ChildBreakToken) || data(token).child !== this)) throw new TypeError("Invalid child break token");
        const type = o.blockFragmentationType === undefined ? "none" : String(o.blockFragmentationType);
        if (!["none","page","column","region"].includes(type)) throw new TypeError("Unknown fragmentation type");
        const args = [1, data(this).index, optional(o.fixedInlineSize), optional(o.fixedBlockSize),
            optional(o.availableInlineSize), optional(o.availableBlockSize), optional(o.percentageInlineSize), optional(o.percentageBlockSize)];
        return enqueue(this, args, native.clone(o.data), {type, offset:optional(o.blockFragmentationOffset), token});
    }
}
const classes = [
    [WorkletGlobalScope], [LayoutWorkletGlobalScope], [LayoutChild,"styleMap"],
    [LayoutEdges,"inlineStart","inlineEnd","blockStart","blockEnd","inline","block"],
    [LayoutConstraints,"fixedInlineSize","fixedBlockSize","availableInlineSize","availableBlockSize",
        "percentageInlineSize","percentageBlockSize","blockFragmentationOffset","blockFragmentationType","data"],
    [LayoutFragment,"inlineSize","blockSize","baseline","data","breakToken"], [IntrinsicSizes,"minContentSize","maxContentSize"],
    [ChildBreakToken,"breakType","child"], [BreakToken,"childBreakTokens","data"], [FragmentResult,"inlineSize","blockSize"]
];
for (const [cls, ...properties] of classes) {
    const proto = cls.prototype;
    for (const prop of properties) Object.defineProperty(proto, prop, {get() { return data(this)[prop]; }, configurable:true, enumerable:true});
    for (const prop of Object.getOwnPropertyNames(proto)) if (prop !== "constructor") Object.defineProperty(proto, prop, {enumerable:true});
    Object.defineProperty(proto, Symbol.toStringTag, {value:cls.name, configurable:true});
    Object.defineProperty(global, cls.name, {value:cls, configurable:true, writable:true});
}
styleMap(["color","red",null]).get("color");
CSSStyleValue.parse("width", "1px");
delete CSS.layoutWorklet;
delete CSS.paintWorklet;
const names = Object.getOwnPropertyNames(global).filter(k => /^CSS./.test(k) && typeof global[k] === "function"
    && (global[k] === CSSStyleValue || global[k].prototype instanceof CSSStyleValue || global[k].prototype instanceof CSSTransformComponent));
native.seal(LayoutWorkletGlobalScope.prototype, "CSS", "DOMException", "console", "WebAssembly", "StylePropertyMapReadOnly",
    "CSSTransformComponent","CSSNumericArray","CSSVariableReferenceValue", ...names, ...classes.map(([cls]) => cls.name));

function result(frame, layout, value, manual) {
    if (value == null) throw new TypeError("Expected a layout result");
    const o = value instanceof FragmentResult ? data(value) : dictionary(value);
    if (!layout) return [2, finite(o.minContentSize), finite(o.maxContentSize)];
    const block = manual ? o.blockSize : o.autoBlockSize;
    const packet = [3, manual ? finite(o.inlineSize ?? 0) : null, finite(block ?? 0), o.baseline == null ? null : finite(o.baseline)];
    for (const frag of sequence(o.childFragments)) {
        const s = data(frag);
        if (s.frame !== frame || s.handle == null) throw new TypeError("Invalid fragment");
        packet.push(s.handle, s.inlineOffset, s.blockOffset);
    }
    frame.data = native.clone(o.data ?? null);
    if (o.breakToken != null) {
        const opt = dictionary(o.breakToken), children = sequence(opt.childBreakTokens);
        for (const token of children) if (data(token).frame !== frame) throw new TypeError("Invalid child break token");
        frame.breakToken = make(BreakToken, {childBreakTokens:Object.freeze(children), data:native.clone(opt.data ?? null)});
    }
    return packet;
}
function start(name, order, layout, is, ie, bs, be, fi, fb, ai, ab, pi, pb, props, kids) {
    const parent = last()?.current;
    const request = parent?.order === order && layout ? parent : null;
    const frame = {pending:[], cursor:0, request};
    frames.push(frame);
    try {
        const def = definitions.get(name);
        if (!def.instance) {
            if (def.invalid) throw new TypeError("Invalid layout class");
            def.invalid = true;
            def.instance = new def.ctor();
            def.invalid = false;
        }
        const edges = make(LayoutEdges, {inlineStart:is, inlineEnd:ie, blockStart:bs, blockEnd:be, inline:is+ie, block:bs+be});
        const children = [];
        for (let i = 0; i < kids.length; i += 2)
            children.push(make(LayoutChild, {frame, order:kids[i], index:i/2, styleMap:styleMap(kids[i+1])}));
        const map = styleMap(props);
        const constraints = make(LayoutConstraints, {fixedInlineSize:fi, fixedBlockSize:fb, availableInlineSize:ai, availableBlockSize:ab,
            percentageInlineSize:pi, percentageBlockSize:pb, data:request?.value,
            blockFragmentationType:request?.fragmentation.type ?? "none", blockFragmentationOffset:request?.fragmentation.offset ?? null});
        const p = layout ? def.layout.call(def.instance, children, edges, constraints, map, request?.fragmentation.token ? data(request.fragmentation.token).continuation : null)
            : def.intrinsicSizes.call(def.instance, children, edges, map);
        if (!(p instanceof Promise)) throw new TypeError("Layout callbacks must return a promise");
        p.then(v => {
            try { frame.answer = result(frame, layout, v, def.sizing === "manual"); }
            catch { frame.answer = null; }
            frame.done = true;
        }, () => { frame.done = true; });
    } catch { frame.done = true; }
}
return (op, ...args) => {
    if (op === 0) return start(...args);
    const frame = last();
    if (op === 1) {
        if (frame.done) return frame.answer;
        frame.current = frame.pending[frame.cursor++];
        return frame.current?.args;
    }
    if (op === 2) {
        const [a,b,baseline,handle] = args;
        const request = frame.current;
        const breakToken = request.breakToken ? make(ChildBreakToken, {frame, child:request.child,
            breakType:request.fragmentation.type, continuation:request.breakToken}) : null;
        request.resolve(handle === null ? make(IntrinsicSizes, {minContentSize:a, maxContentSize:b}) :
            make(LayoutFragment, {frame, handle, inlineSize:a, blockSize:b, inlineOffset:0, blockOffset:0,
                data:request.output, baseline, breakToken}));
        frame.current = null;
    } else {
        frames.pop();
        frame.done = true;
        if (args[0] && frame.request) {
            frame.request.output = frame.data;
            frame.request.breakToken = frame.breakToken;
        }
        frame.pending.length = 0;
        frame.request = frame.current = null;
    }
};
})"#;
