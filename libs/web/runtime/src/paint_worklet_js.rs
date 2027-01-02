#![forbid(unsafe_code)]
//! `CSS.paintWorklet` and its global scopes (CSS Painting API 1 §2, §3, §6; HTML §8.5).
//!
//! A document's worklet has two `PaintWorkletGlobalScope`s, each a JS heap of its own with the
//! host of a blank document behind it. Every module runs in both, and a paint class counts once
//! both have registered it with the same definition (§3.2). The scopes are made for the first
//! module, so a page that adds none has none. They run on the page's thread: modules at the end
//! of their loads, painters in the frame that shows their image (`paint_worklet.rs`).
//!
//! What a scope offers is a document's realm less every global that is not exposed to it.
//! Painters draw on two canvases per scope, one of them opaque, whose context is presented as a
//! `PaintRenderingContext2D`.
use crate::js_host::{accessor, arg, field, method, own, report_throw, host_parts, with_host, HostClass, WebHost};
use crate::page::Page;
use crate::paint_worklet::{Definition, Inputs, Value};
use crate::tree_build::build_images::image_list_sources;
use crate::{PageEvent, RuntimeEvent};
use makepad_compact_str::CompactStr;
use makepad_js::error::JsResult;
use makepad_js::module::ModuleHooks;
use makepad_js::vm::Vm;
use makepad_js::{ErrorKind, JsContext, JsException, JsRuntime, JsValue, ModuleId, ObjId, PropFlags};
use makepad_web_dom::NodeId;
use makepad_web_net::Url;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

/// The roots of a document's `Worklet` object and, in a scope, of its paint function.
const WORKLET: &str = "PaintWorklet";
const PAINT: &str = "PaintWorkletPaint";

/// A bitmap's size and RGBA pixels.
pub(crate) type Bitmap = (u32, u32, Vec<u8>);

#[derive(Default)]
pub(crate) struct PaintWorklets {
    /// The scopes of each document whose worklet has a module.
    scopes: HashMap<NodeId, [Scope; 2]>,
    /// In the host of a scope: what its modules registered since this was last taken, and the
    /// loaded pictures the painter being called reads, by URL.
    registered: Vec<Definition>,
    pictures: HashMap<CompactStr, Raster>,
}

/// A loaded picture's size and shared RGBA pixels.
type Raster = (u32, u32, Arc<Vec<u8>>);

/// A failure in a scope, to be thrown in the page's realm.
type Failure = (ErrorKind, String);

struct Scope {
    js: JsRuntime,
    host: Box<WebHost>,
    paint: ObjId,
    /// Each module by the URLs that name it, with the URLs it imports.
    modules: HashMap<CompactStr, (ModuleId, Rc<[CompactStr]>)>,
}

impl Scope {
    fn new(h: &WebHost) -> Option<Scope> {
        let mut host = Box::new(WebHost::new(Page::blank(), h.viewport, h.config.clone(), h.worker.clone(),
            h.local_storage.clone(), h.session_storage.clone()));
        (host.dpi, host.timezone, host.js_abort) = (h.dpi, h.timezone.clone(), Arc::clone(&h.js_abort));
        let mut js = host.install_realm(false)?;
        js.set_typed_import_hook(None);
        js.set_module_hooks(Some(ModuleHooks {
            dynamic_import: |cx, _, _| Err(cx.vm.type_error("import() is not available in a worklet")),
            init_import_meta: |cx, id, meta| {
                let url = cx.vm.modules[id.0 as usize].url.clone();
                let url = cx.vm.new_string(&url);
                field(cx.vm, meta, "url", url);
                Ok(())
            },
        }));
        let paint = js.with_context(Some(&mut *host), install_scope).ok()?;
        Some(Scope { js, host, paint, modules: HashMap::new() })
    }

    /// Runs the jobs the last call left and reports what went wrong in them.
    fn settle(&mut self) {
        let jobs = self.host.config.max_microtasks_per_turn;
        if let Err(e) = self.js.run_microtasks_bounded(jobs, Some(&mut *self.host), report_throw) { self.report(e); }
        for (_, reason) in self.js.take_promise_rejections().0 { self.report(JsException::Thrown(reason)); }
    }

    fn report(&mut self, e: JsException) {
        let JsException::Thrown(value) = e else {
            return self.host.console(3, "A paint worklet exceeded its execution budget".into());
        };
        let _ = self.js.with_context(Some(&mut *self.host), |cx| {
            let mark = cx.root_mark();
            cx.root(value);
            let reported = report_throw(cx, value);
            cx.root_reset(mark);
            reported
        });
    }

    fn message(&mut self, e: JsException) -> String {
        let JsException::Thrown(value) = e else { return "The worklet exceeded its execution budget".into() };
        let text = self.js.with_context(Some(&mut *self.host), |cx| {
            let mark = cx.root_mark();
            cx.root(value);
            let text = cx.get_named(value, "message").and_then(|m| Ok(cx.to_string(m)?.to_string()));
            cx.root_reset(mark);
            text
        });
        text.unwrap_or_else(|_| "The module threw an exception".into())
    }

    /// Compiles the module `requested` names, found at `url`, and returns the URLs it imports.
    fn compile(&mut self, requested: &str, url: &Url, source: &str) -> Result<Rc<[CompactStr]>, Failure> {
        if let Some((_, imports)) = self.modules.get(requested) { return Ok(Rc::clone(imports)); }
        let found = CompactStr::from(format_args!("{url}"));
        let module = match self.modules.get(&found) {
            Some((id, imports)) => (*id, Rc::clone(imports)),
            None => {
                let (id, requests) = match self.js.compile_module(source, &found) {
                    Ok(compiled) => compiled,
                    Err(e) => return Err((ErrorKind::SyntaxError, self.message(e))),
                };
                if self.js.module_request_attributes(id).iter().any(|attributes| !attributes.is_empty()) {
                    return Err((ErrorKind::TypeError, "A worklet takes no import attributes".into()));
                }
                let map = crate::import_map::ImportMap::default();
                let imports = requests.iter().map(|r| map.resolve(r, url, None).map(|u| CompactStr::from(format_args!("{u}")))).collect::<Result<_, _>>();
                (id, imports.map_err(|message| (ErrorKind::TypeError, message))?)
            }
        };
        let (id, imports) = module;
        self.modules.insert(found, (id, Rc::clone(&imports)));
        self.modules.insert(requested.into(), (id, Rc::clone(&imports)));
        Ok(imports)
    }

    /// Links and runs the module `root`, whose imports are all compiled. What it throws is only
    /// reported.
    fn evaluate(&mut self, root: &str) -> Result<(), Failure> {
        for (id, imports) in self.modules.values() {
            for (i, import) in imports.iter().enumerate() {
                if let Some((import, _)) = self.modules.get(import.as_str()) { self.js.set_module_dependency(*id, i, *import); }
            }
        }
        let Some(&(root, _)) = self.modules.get(root) else { return Ok(()) };
        if let Err(e) = self.js.link_module(root, Some(&mut *self.host)) { return Err((ErrorKind::SyntaxError, self.message(e))); }
        if let Err(e) = self.js.evaluate_module(root, Some(&mut *self.host)) { self.report(e); }
        self.settle();
        Ok(())
    }

    /// Calls the painter of `inputs` for a `bitmap` that shows `size` CSS px at `scale`.
    fn paint(&mut self, inputs: &Inputs, size: [f64; 2], bitmap: [u32; 2], scale: f64) -> Option<Bitmap> {
        let paint = self.paint;
        let node = self.js.with_context(Some(&mut *self.host), |cx| {
            let mark = cx.root_mark();
            let name = cx.vm.new_string(&inputs.name);
            let numbers = [size[0], size[1], bitmap[0].into(), bitmap[1].into(), scale, inputs.properties.len() as f64];
            let mut args = vec![cx.root(name)];
            args.extend(numbers.map(JsValue::number));
            let mut pass = |name: &str, Value { text, listing, .. }: &Value| for text in [Some(name), Some(&**text), *listing] {
                let value = text.map_or(JsValue::NULL, |text| cx.vm.new_string(text));
                args.push(cx.root(value));
            };
            for (name, value) in &inputs.properties { pass(name, value); }
            for (i, value) in inputs.arguments.iter().enumerate() { pass(&CompactStr::from(format_args!("--{i}")), value); }
            let context = cx.call(JsValue::from_obj(paint), JsValue::UNDEFINED, &args);
            cx.root_reset(mark);
            let context = context?;
            with_host(cx, |vm, h| Ok(h.try_id(vm, context, HostClass::CanvasContext2d).and_then(|id| NonZeroU32::new(id as u32)).map(NodeId)))
        });
        // The glue reports what the painter throws, so this is the engine's own failure.
        let node = node.unwrap_or_else(|e| { self.report(e); None });
        self.settle();
        let node = node?;
        let canvas = self.host.canvases.get(&node)?;
        (canvas.width > 0 && canvas.height > 0).then(|| (canvas.width, canvas.height, canvas.srgb8().into_owned()))
    }

    /// Hands what the scope wrote to the console on to `events`.
    fn take_console(&mut self, events: &mut Vec<RuntimeEvent>) {
        events.extend(self.host.events_out.drain(..).filter(|e| matches!(e, RuntimeEvent::Page(PageEvent::Console { .. }))));
    }
}

/// Whether `doc` has a paint worklet object.
pub(crate) fn has_worklet(h: &WebHost, doc: NodeId) -> bool { h.frames.frame_protos.contains_key(&(doc, WORKLET)) }

/// Makes `held` the pictures `named` and no others. The ones it has keep their keys, so a painter
/// that is called again with the same pictures allocates nothing here.
fn share_pictures<'a>(held: &mut HashMap<CompactStr, Raster>, named: impl Iterator<Item = (&'a str, &'a Raster)> + Clone) {
    held.retain(|url, _| named.clone().any(|(name, _)| name == url.as_str()));
    for (url, (w, h, rgba)) in named {
        let raster = (*w, *h, Arc::clone(rgba));
        match held.get_mut(url) {
            Some(slot) => *slot = raster,
            None => { held.insert(url.into(), raster); }
        }
    }
}

/// What the painter of `inputs` draws at `width` x `height` device pixels of `dpi` to a CSS px;
/// `None` when it throws. An image larger than a canvas may be is drawn at a lower density.
pub(crate) fn paint(h: &mut WebHost, inputs: &Inputs, [width, height]: [u32; 2], dpi: f32) -> Option<Bitmap> {
    let mut scopes = h.sub.paint.scopes.remove(&inputs.doc)?;
    let [scope, _] = &mut scopes;
    let (w, ht) = (f64::from(width), f64::from(height));
    let fit = (crate::canvas2d::MAX_CANVAS_PIXELS as f64 / (w * ht)).sqrt().min(f64::from(i16::MAX) / w.max(ht));
    let (fit, dpi) = (fit.min(1.0), f64::from(dpi));
    let bitmap = if fit < 1.0 { [w, ht].map(|side| (side * fit).floor().max(1.0) as u32) } else { [width, height] };
    let named = inputs.properties.iter().flat_map(|(_, value)| &value.pictures);
    share_pictures(&mut scope.host.sub.paint.pictures, named.filter_map(|(url, idx)| Some((url.as_str(), h.page.pictures.raster_rgba.get(idx)?))));
    scope.host.dpi = dpi as f32;
    let picture = scope.paint(inputs, [w / dpi, ht / dpi], bitmap, dpi * fit);
    scope.take_console(&mut h.events_out);
    h.sub.paint.scopes.insert(inputs.doc, scopes);
    picture
}

// ----- The page's side -----

/// `CSS.paintWorklet`, in windows whose context is secure.
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if h.config.worker_scope.is_some() || !crate::locks_js::secure_context(h) { return; }
    let global = vm.global;
    let Some(css) = own(vm, global, "CSS").as_obj() else { return };
    if h.try_bootstrap_root_proto("Worklet").is_none() { crate::messaging_js::define_interface(vm, h, "Worklet", "", crate::messaging_js::illegal); }
    accessor(vm, css, "paintWorklet", Some(paint_worklet), None);
}

fn paint_worklet(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let mark = cx.root_mark();
    let (doc, made) = with_host(cx, |vm, h| {
        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        Ok((doc, h.frames.frame_protos.get(&(doc, WORKLET)).copied()))
    })?;
    if let Some(worklet) = made { return Ok(JsValue::from_obj(worklet)); }
    let (proto, worklet) = with_host(cx, |vm, h| {
        // The id may have been a former document's.
        h.sub.paint.scopes.remove(&doc);
        let proto = h.proto(vm, "Worklet");
        let worklet = vm.alloc_ordinary(Some(proto));
        h.frames.frame_protos.insert((doc, WORKLET), worklet);
        Ok((JsValue::from_obj(proto), JsValue::from_obj(worklet)))
    })?;
    let native = cx.vm.alloc_ordinary(None);
    cx.root(JsValue::from_obj(native));
    method(cx.vm, native, "resolve", 2, resolve);
    method(cx.vm, native, "compile", 5, compile);
    method(cx.vm, native, "evaluate", 2, evaluate);
    let install = crate::cache_js::compile_function(cx, PAGE, "paint-worklet")?;
    cx.root(JsValue::from_obj(install));
    cx.call(JsValue::from_obj(install), JsValue::UNDEFINED, &[JsValue::from_obj(native), worklet, proto, JsValue::number(doc.0.get().into())])?;
    cx.root_reset(mark);
    Ok(worklet)
}

/// The page's glue: `addModule()` of the one worklet `worklet`; any other keeps its own.
const PAGE: &str = r##"(function (native, worklet, proto, doc) {
"use strict";
const others = proto.addModule, fetchScript = fetch, Exception = DOMException, modules = new Map();
async function load(root, credentials) {
  const pending = [root], seen = new Set();
  while (pending.length) {
    const url = pending.pop();
    if (seen.has(url)) continue;
    seen.add(url);
    let response, source;
    try {
      response = await fetchScript(url, { credentials, mode: "cors" });
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      source = await response.text();
    } catch (error) {
      throw new Exception(`Unable to load ${url}: ${error}`, "AbortError");
    }
    pending.push(...native.compile(doc, url, response.url || url, source, response.headers.get("Content-Type")));
  }
  native.evaluate(doc, root);
}
const { addModule } = { async addModule(url, options = {}) {
  if (this !== worklet) return others.apply(this, arguments);
  if (!arguments.length) throw new TypeError("addModule requires a module URL");
  const root = native.resolve(doc, url), credentials = options?.credentials ?? "same-origin";
  if (!modules.has(root)) modules.set(root, load(root, credentials));
  await modules.get(root);
} };
Object.defineProperty(proto, "addModule", { value: addModule, writable: true, enumerable: true, configurable: true });
})"##;

/// The document a call of the glue is for, while its worklet is there.
fn document(vm: &mut Vm, h: &WebHost, a: &[JsValue]) -> JsResult<NodeId> {
    let doc = arg(a, 0).as_number().and_then(|n| NonZeroU32::new(n as u32)).map(NodeId);
    doc.filter(|&doc| has_worklet(h, doc)).ok_or_else(|| h.dom_exception(vm, "AbortError", "The document of the worklet is gone"))
}

/// `(doc, url)`: `url` against the document's base URL.
fn resolve(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let url = cx.to_string(arg(a, 1))?;
    let (vm, h) = host_parts(cx)?;
    let doc = document(vm, h, a)?;
    let resolved = Url::parse_with_base(&url, &h.document_base(doc))
        .map_err(|_| h.dom_exception(vm, "SyntaxError", &format!("Invalid module URL '{url}'")))?;
    h.check_worklet_module(vm, doc, &resolved)?;
    Ok(vm.new_string(&resolved.to_string()))
}

/// `(doc, requested, url, source, type)`: compiles a module in both scopes; the URLs it imports.
fn compile(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let mut text = |i: usize| cx.to_string(arg(a, i));
    let (requested, url, source, mime) = (text(1)?, text(2)?, text(3)?, text(4)?);
    let url = Url::parse(&url).map_err(|e| cx.vm.type_error(&e.to_string()))?;
    let imports = with_host(cx, |vm, h| {
        let doc = document(vm, h, a)?;
        // Where a redirect led.
        h.check_worklet_module(vm, doc, &url)?;
        if !crate::modules_js::is_js_mime(Some(&mime), url.scheme()) {
            return Err(h.dom_exception(vm, "AbortError", "A worklet module requires a JavaScript MIME type"));
        }
        if !h.sub.paint.scopes.contains_key(&doc) {
            let (Some(first), Some(second)) = (Scope::new(h), Scope::new(h)) else { return Err(vm.type_error("The worklet cannot run")) };
            h.sub.paint.scopes.insert(doc, [first, second]);
        }
        let [first, second] = h.sub.paint.scopes.get_mut(&doc).expect("inserted above");
        let imports = first.compile(&requested, &url, &source).and_then(|_| second.compile(&requested, &url, &source));
        let imports = imports.map_err(|(kind, message)| vm.throw_error(kind, &message))?;
        for url in imports.iter() {
            if let Ok(url) = Url::parse(url) { h.check_worklet_module(vm, doc, &url)?; }
        }
        Ok(imports)
    })?;
    let mark = cx.root_mark();
    let imports = imports.iter().map(|url| { let url = cx.vm.new_string(url); cx.root(url) }).collect();
    let imports = JsValue::from_obj(cx.vm.new_array(imports));
    cx.root_reset(mark);
    Ok(imports)
}

/// `(doc, root)`: runs a module in both scopes and takes the paint classes both registered.
fn evaluate(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let root = cx.to_string(arg(a, 1))?;
    let (vm, h) = host_parts(cx)?;
    let doc = document(vm, h, a)?;
    let Some(mut scopes) = h.sub.paint.scopes.remove(&doc) else { return Ok(JsValue::UNDEFINED) };
    for scope in &mut scopes { scope.host.dpi = h.dpi; }
    let [first, second] = &mut scopes;
    let results = [first.evaluate(&root), second.evaluate(&root)];
    // Both say the same.
    first.take_console(&mut h.events_out);
    second.host.events_out.clear();
    let [mut registered, others] = [first, second].map(|scope| std::mem::take(&mut scope.host.sub.paint.registered));
    registered.retain(|definition| others.contains(definition));
    h.sub.paint.scopes.insert(doc, scopes);
    crate::paint_worklet::define(h, doc, registered);
    for result in results { result.map_err(|(kind, message)| vm.throw_error(kind, &message))?; }
    Ok(JsValue::UNDEFINED)
}

// ----- The scopes' side -----

/// The globals of a `PaintWorkletGlobalScope` besides those of the language and the typed OM's.
const EXPOSED: &[&str] = &["CSS", "DOMException", "console", "DOMMatrix", "DOMMatrixReadOnly", "DOMPoint", "DOMPointReadOnly", "Path2D",
    "CanvasGradient", "CanvasPattern", "CanvasFilter", "WorkletGlobalScope", "PaintWorkletGlobalScope", "PaintRenderingContext2D", "PaintSize"];

/// Makes the realm of a blank document a scope's, and returns the function that paints.
fn install_scope(cx: &mut JsContext) -> JsResult<ObjId> {
    let mark = cx.root_mark();
    let typed = crate::cssom_js::typed_om::hooks(cx)?;
    cx.root(typed);
    let native = cx.vm.alloc_ordinary(None);
    let natives = cx.root(JsValue::from_obj(native));
    method(cx.vm, native, "property", 1, property);
    method(cx.vm, native, "syntax", 1, |cx, _, a| {
        let text = cx.to_string(arg(a, 0))?;
        Ok(JsValue::from_bool(makepad_web_css::parse_syntax(&text).is_some()))
    });
    method(cx.vm, native, "define", 3, define);
    method(cx.vm, native, "report", 1, |cx, _, a| { report_throw(cx, arg(a, 0))?; Ok(JsValue::UNDEFINED) });
    method(cx.vm, native, "picture", 1, picture);
    method(cx.vm, native, "density", 0, |cx, _, _| with_host(cx, |_, h| Ok(JsValue::number(h.dpi.into()))));
    method(cx.vm, native, "seal", 2, seal);
    let install = crate::cache_js::compile_function(cx, SCOPE, "paint-worklet-scope")?;
    cx.root(JsValue::from_obj(install));
    let paint = cx.call(JsValue::from_obj(install), JsValue::UNDEFINED, &[typed, natives])?;
    let paint = paint.as_obj().ok_or_else(|| cx.vm.type_error("The worklet scope has no painter"))?;
    with_host(cx, |_, h| { h.frames.frame_protos.insert((h.page.doc, PAINT), paint); Ok(()) })?;
    cx.root_reset(mark);
    Ok(paint)
}

/// `(name)`: `name` as computed styles key it, or `null` when no property has it.
fn property(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let name = cx.to_string(arg(a, 0))?;
    if name.starts_with("--") { return Ok(if name.len() > 2 { arg(a, 0) } else { JsValue::NULL }); }
    let name = name.to_ascii_lowercase();
    let known = makepad_web_css::validate_declaration(&name, "inherit").is_some();
    Ok(if known { cx.vm.new_string(&name) } else { JsValue::NULL })
}

/// `(name, alpha, count, ...properties, ...arguments)`: `count` properties and the arguments'
/// syntaxes.
fn define(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let name = cx.to_string(arg(a, 0))?.to_string();
    let (alpha, count) = (arg(a, 1).as_bool() != Some(false), arg(a, 2).as_number().unwrap_or(0.0) as usize);
    let mut properties = a.iter().skip(3).map(|&text| Ok(cx.to_string(text)?.to_string())).collect::<JsResult<Vec<_>>>()?;
    let arguments = properties.split_off(count.min(properties.len()));
    with_host(cx, |_, h| { h.sub.paint.registered.push(Definition { name, properties, arguments, alpha }); Ok(JsValue::UNDEFINED) })
}

/// `(css)`: the loaded picture a `url()` names as an `ImageBitmap`, or `null`.
fn picture(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let css = cx.to_string(arg(a, 0))?;
    let (vm, h) = host_parts(cx)?;
    let source = image_list_sources(&css).into_iter().flatten().next();
    let Some((w, ht, rgba)) = source.and_then(|s| h.sub.paint.pictures.get(s.url.as_str()).cloned()) else { return Ok(JsValue::NULL) };
    let frame = crate::webcodecs_media::Frame::rgba(w as usize, ht as usize, rgba, 0.0, None);
    Ok(crate::webcodecs_js::new_bitmap(vm, h, frame, true, false))
}

/// `(proto, ...names)`: gives the global object its prototype and takes away every global that is
/// neither the language's, nor in [`EXPOSED`], nor one of `names`.
fn seal(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    static LANGUAGE: OnceLock<HashSet<String>> = OnceLock::new();
    let language = LANGUAGE.get_or_init(|| {
        let names = JsRuntime::new().with_context(None, |cx| {
            let keys = cx.vm.own_keys(cx.vm.global);
            Ok(keys.into_iter().filter(|&key| !cx.vm.atoms.is_symbol(key)).map(|key| cx.vm.atoms.to_rc(key).to_string()).collect())
        });
        names.unwrap_or_default()
    });
    let names = a.iter().skip(1).map(|&name| cx.to_string(name)).collect::<JsResult<HashSet<_>>>()?;
    let vm = &mut *cx.vm;
    let global = vm.global;
    vm.set_object_proto(global, arg(a, 0).as_obj());
    for key in vm.own_keys(global) {
        if vm.atoms.is_symbol(key) { continue; }
        let name = vm.atoms.to_rc(key);
        if language.contains(&*name) || names.contains(&*name) || EXPOSED.contains(&&*name) { continue; }
        if !vm.delete_own(global, key) { vm.define_value(global, key, JsValue::UNDEFINED, PropFlags::HIDDEN); }
    }
    Ok(JsValue::UNDEFINED)
}

/// The scope's glue: its interfaces, `registerPaint()`, and the paint callback (§6.2):
/// `(name, width, height, bitmap width, bitmap height, scale, count, ...values)`, the values being
/// a name, a computed text and a listing for each of `count` properties and then each argument.
/// It answers with the context that was drawn on, or `null`.
const SCOPE: &str = r##"(function (typed, native) {
"use strict";
const global = globalThis, canvas = CanvasRenderingContext2D.prototype, painters = new Map(), sizes = new WeakMap();
const illegal = () => { throw new TypeError("Illegal constructor"); };
class WorkletGlobalScope { constructor() { illegal(); } }
class PaintWorkletGlobalScope extends WorkletGlobalScope {
  constructor() { illegal(); }
  registerPaint(name, paintCtor) {
    if (arguments.length < 2) throw new TypeError("registerPaint requires a name and a class");
    name = `${name}`;
    if (typeof paintCtor !== "function") throw new TypeError("The paint class is not a function");
    if (name === "") throw new TypeError("The name of a paint class is empty");
    if (painters.has(name)) throw new DOMException(`A paint class named ${name} is registered already`, "InvalidModificationError");
    const properties = strings(paintCtor.inputProperties, "inputProperties").map(native.property).filter(p => p !== null);
    const syntaxes = strings(paintCtor.inputArguments, "inputArguments");
    for (const syntax of syntaxes) if (!native.syntax(syntax)) throw new TypeError(`Invalid argument syntax: ${syntax}`);
    const options = paintCtor.contextOptions;
    if (options !== null && typeof options !== "object" && typeof options !== "function" && options !== undefined)
      throw new TypeError("contextOptions is not an object");
    const alpha = options?.alpha === undefined || !!options.alpha;
    try { Reflect.construct(Object, [], paintCtor); } catch { throw new TypeError("The paint class is not a constructor"); }
    const prototype = paintCtor.prototype;
    if (prototype === null || typeof prototype !== "object" && typeof prototype !== "function")
      throw new TypeError("The prototype of the paint class is not an object");
    const paint = prototype.paint;
    if (typeof paint !== "function") throw new TypeError("The paint class has no paint function");
    painters.set(name, { paintCtor, paint, alpha, instance: undefined, broken: false });
    native.define(name, alpha, properties.length, ...properties, ...syntaxes);
  }
  get devicePixelRatio() { return native.density(); }
}
class PaintSize {
  constructor() { illegal(); }
  get width() { return sizes.get(this).width; }
  get height() { return sizes.get(this).height; }
}
class PaintRenderingContext2D { constructor() { illegal(); } }
const strings = (value, what) => {
  if (value === undefined || value === null) return [];
  if (typeof value !== "object" && typeof value !== "function" || typeof value[Symbol.iterator] !== "function")
    throw new TypeError(`${what} is not a sequence`);
  return Array.from(value, item => `${item}`);
};

// The canvas members a paint context has (§6.1). The bitmap's density is under the transform the
// painter sees, and what a canvas measures in its own pixels is scaled by it.
let scale = 1;
const context = PaintRenderingContext2D.prototype, call = Function.prototype.call;
const inner = name => call.bind(Object.getOwnPropertyDescriptor(canvas, name).value);
for (const name of ["save", "restore", "scale", "rotate", "translate", "transform", "globalAlpha", "globalCompositeOperation",
  "imageSmoothingEnabled", "imageSmoothingQuality", "strokeStyle", "fillStyle", "createLinearGradient", "createRadialGradient",
  "createConicGradient", "shadowColor", "clearRect", "fillRect", "strokeRect", "beginPath", "fill", "stroke", "clip", "lineWidth",
  "lineCap", "lineJoin", "miterLimit", "setLineDash", "getLineDash", "lineDashOffset", "closePath", "moveTo", "lineTo",
  "quadraticCurveTo", "bezierCurveTo", "arcTo", "rect", "roundRect", "arc", "ellipse"])
  Object.defineProperty(context, name, Object.getOwnPropertyDescriptor(canvas, name));
const [setTransform, getTransform, resetTransform, reset, transform, zoom, drawImage, createPattern, inPath, inStroke] =
  ["setTransform", "getTransform", "resetTransform", "reset", "transform", "scale", "drawImage", "createPattern", "isPointInPath",
    "isPointInStroke"].map(inner);
const Matrix = DOMMatrix, finite = Number.isFinite;
const bitmap = image => image instanceof CSSImageValue ? native.picture(`${image}`) : image;
const pointed = args => {
  const x = typeof args[0] === "object" ? 1 : 0;
  if (scale !== 1 && args.length > x + 1) { args[x] *= scale; args[x + 1] *= scale; }
  return args;
};
const members = {
  setTransform(...args) {
    if (scale === 1) return setTransform(this, ...args);
    const m = args.length === 6 ? new Matrix(args.map(Number)) : Matrix.fromMatrix(args[0]), own = [m.a, m.b, m.c, m.d, m.e, m.f];
    if (!own.every(finite)) return;
    resetTransform(this);
    zoom(this, scale, scale);
    transform(this, ...own);
  },
  getTransform() {
    const m = getTransform(this);
    return scale === 1 ? m : new Matrix([1 / scale, 0, 0, 1 / scale, 0, 0]).multiply(m);
  },
  resetTransform() { resetTransform(this); if (scale !== 1) zoom(this, scale, scale); },
  reset() { reset(this); if (scale !== 1) zoom(this, scale, scale); },
  isPointInPath(...args) { return inPath(this, ...pointed(args)); },
  isPointInStroke(...args) { return inStroke(this, ...pointed(args)); },
  drawImage(image, ...args) {
    const source = bitmap(image);
    if (source !== null || image === null) drawImage(this, source, ...args);
  },
  createPattern(image, repetition) {
    const source = bitmap(image);
    return source === null && image !== null ? null : createPattern(this, source, repetition);
  },
};
for (const name of Object.keys(members)) Object.defineProperty(context, name, Object.getOwnPropertyDescriptor(members, name));
for (const name of ["shadowBlur", "shadowOffsetX", "shadowOffsetY"]) {
  const { get, set } = Object.getOwnPropertyDescriptor(canvas, name), read = call.bind(get), write = call.bind(set);
  Object.defineProperty(context, name, { get() { return read(this) / scale; }, set(v) { write(this, v * scale); }, enumerable: true, configurable: true });
}
// The font a filter measures `em` by is the initial one.
const { get: filter, set: setFilter } = Object.getOwnPropertyDescriptor(canvas, "filter"), writeFilter = call.bind(setFilter);
const setFont = call.bind(Object.getOwnPropertyDescriptor(canvas, "font").set);
Object.defineProperty(context, "filter", { get: filter, set(v) { setFont(this, "16px sans-serif"); writeFilter(this, v); }, enumerable: true, configurable: true });
const surfaces = [false, true].map(alpha => {
  const element = document.createElement("canvas");
  return { element, context: Object.setPrototypeOf(element.getContext("2d", { alpha }), context) };
});

for (const C of [WorkletGlobalScope, PaintWorkletGlobalScope, PaintSize, PaintRenderingContext2D]) {
  for (const key of Object.getOwnPropertyNames(C.prototype)) if (key !== "constructor") Object.defineProperty(C.prototype, key, { enumerable: true });
  Object.defineProperty(C.prototype, Symbol.toStringTag, { value: C.name, configurable: true });
  Object.defineProperty(global, C.name, { value: C, writable: true, enumerable: false, configurable: true });
}
const values = list => {
  const entries = new Map();
  for (let i = 0; i < list.length; i += 3) entries.set(list[i], [list[i + 1], list[i + 2]]);
  return typed.valueMap(entries);
};
// The typed OM makes what it needs of a document while there is one.
values(["color", "red", null]).get("color");
CSSStyleValue.parse("width", "1px");
const names = Object.getOwnPropertyNames(global).filter(name => /^CSS./.test(name) && typeof global[name] === "function"
  && (global[name] === CSSStyleValue || global[name].prototype instanceof CSSStyleValue || global[name].prototype instanceof CSSTransformComponent))
  .concat("CSSTransformComponent", "CSSNumericArray", "CSSVariableReferenceValue", "StylePropertyMapReadOnly");
delete CSS.paintWorklet;
native.seal(PaintWorkletGlobalScope.prototype, ...names);

return (name, width, height, bitmapWidth, bitmapHeight, ratio, count, ...list) => {
  const painter = painters.get(name), { element, context } = surfaces[painter.alpha ? 1 : 0];
  if (painter.broken) return null;
  element.width = bitmapWidth;
  element.height = bitmapHeight;
  scale = ratio;
  if (scale !== 1) zoom(context, scale, scale);
  if (painter.instance === undefined) {
    try { painter.instance = new painter.paintCtor(); } catch (error) { painter.broken = true; native.report(error); return null; }
  }
  const size = Object.create(PaintSize.prototype), given = values(list.slice(3 * count));
  sizes.set(size, { width, height });
  try {
    painter.paint.call(painter.instance, context, size, values(list.slice(0, 3 * count)), Array.from(given.keys(), key => given.get(key)));
  } catch (error) { native.report(error); return null; }
  return context;
};
})"##;

#[test]
fn painting_again_keeps_the_names_of_its_pictures() {
    let raster = |side: u32| -> Raster { (side, side, Arc::new(vec![0; 4])) };
    let long = "https://t.test/a/picture/with/a/rather/long/address.png";
    let (a, b, c) = (raster(1), raster(2), raster(3));
    let mut held = HashMap::new();
    share_pictures(&mut held, [(long, &a), ("b.png", &b)].into_iter());
    let name = held.get_key_value(long).unwrap().0.as_str().as_ptr();
    share_pictures(&mut held, [(long, &c)].into_iter());
    let (key, (side, _, pixels)) = held.get_key_value(long).unwrap();
    assert_eq!((held.len(), *side), (1, 3), "only the pictures of this paint are held");
    assert_eq!(key.as_str().as_ptr(), name, "the name is not copied again");
    assert!(Arc::ptr_eq(pixels, &c.2));
}
