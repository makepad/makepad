//! Per-document embedder state and the edges joining the DOM and JS heaps.
use crate::events_js::{EventState, LiveEvent};
use crate::fetch_worker::{FetchPool, ResourceKind};
use crate::interaction::InputState;
use crate::page::{Page, TextMeasureCache};
use crate::scripts::ReadyState;
use crate::session::{Dirty, Events, PageSession};
use crate::timers::{PageClock, TimerQueue};
use crate::tree_build::Styles;
use crate::{RuntimeConfig, RuntimeEvent};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassDef, HostClassId, HostTraceHook, JsBudget, JsContext,
    JsException, JsRuntime, JsValue, NativeCallback, ObjId, ObjectKind, PropFlags};
use makepad_web_css::StyleEngine;
use makepad_web_dom::{Dom, Namespace, NodeData, NodeId};
use makepad_web_layout::{LayoutNodeId, PaintableTree};
use makepad_web_net::Url;
use makepad_web_types::{PageEvent, Size};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use crate::OriginStorage;
use crate::fetch_js::{AbortState, PendingFetchJob, PendingJsFetch, ResponseData};
use crate::fetch_worker::FetchId;
use crate::observers_js::Observer;
use crate::web_apis::{Decoder, HistorySnapshot};
use makepad_web_net::UrlSearchParams;
use makepad_web_dom::ObserverId;
use std::num::NonZeroU32;
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum HostClass {
    Node, CssStyleDecl, DomTokenList, Event, Url, UrlSearchParams, Headers, Response,
    AbortController, AbortSignal, Storage, Location, History, TextEncoder, TextDecoder, MutationObserver, ComputedStyle,
    CanvasContext2d, CanvasGradient, DomStringMap, MediaQueryList, ResizeObserver, WebSocket,
    Blob, FormData, FileReader, Request, PairIterator, EventTargetObj, IntersectionObserver, FontFace, FontFaceSet,
    ConstructedStyleSheet, CustomElementRegistry, CssStyleSheet, CssRuleList, CssStyleRule,
    Xhr, IdleDeadline, DomRectList, DomImplementation, Range, Traversal, StaticRange,
}
use HostClass::{Node, CssStyleDecl, DomTokenList, Event};
const CLASSES: [(HostClass, &str); 44] = {
    use HostClass::*;
    [(Node,"Node"),(CssStyleDecl,"CSSStyleDeclaration"),(DomTokenList,"DOMTokenList"),(Event,"Event"),
     (Url,"URL"),(UrlSearchParams,"URLSearchParams"),(Headers,"Headers"),(Response,"Response"),
     (AbortController,"AbortController"),(AbortSignal,"AbortSignal"),(Storage,"Storage"),(Location,"Location"),
     (History,"History"),(TextEncoder,"TextEncoder"),(TextDecoder,"TextDecoder"),(MutationObserver,"MutationObserver"),
     (ComputedStyle,"ComputedCSSStyleDeclaration"),(CanvasContext2d,"CanvasRenderingContext2D"),
     (CanvasGradient,"CanvasGradient"),(DomStringMap,"DOMStringMap"),(MediaQueryList,"MediaQueryList"),
     (ResizeObserver,"ResizeObserver"),(WebSocket,"WebSocket"),
     (Blob,"Blob"), (FormData,"FormData"), (FileReader,"FileReader"), (Request,"Request"), (PairIterator,"PairIterator"), (EventTargetObj,"EventTarget"), (IntersectionObserver,"IntersectionObserver"), (FontFace,"FontFace"), (FontFaceSet,"FontFaceSet"),
     (ConstructedStyleSheet,"CSSStyleSheet"), (CustomElementRegistry,"CustomElementRegistry"),
     (CssStyleSheet,"CSSStyleSheet"), (CssRuleList,"CSSRuleList"), (CssStyleRule,"CSSStyleRule"), (Xhr,"XMLHttpRequest"),
     (IdleDeadline,"IdleDeadline"), (DomRectList,"DOMRectList"),(DomImplementation,"DOMImplementation"),(Range,"Range"),(Traversal,"TreeWalker"),(StaticRange,"StaticRange")]
};

pub(crate) enum HostAction {
    Resource(ResourceKind, Url), RunDynamicScript(crate::scripts::ScriptOptions), JsFetch(PendingFetchJob),
    ModuleFetch { url_id: u64, url: Url, credentials: makepad_web_net::CredentialsMode, blocks_load: bool },
    ModuleAdvance, ModuleDeferContinue,
    PushState(Url, Option<String>), ReplaceState(Url, Option<String>), HistoryGo(isize),
    LocationNavigate(Url, bool), LocationHash(Url, Url, bool), LocationReload,
}

#[derive(Clone, Copy)]
pub(crate) struct Intrinsics {
    pub exception_name: Atom, pub exception_message: Atom, pub event_trusted: ObjId,
    pub map_set: ObjId, pub set_add: ObjId,
    pub promise_with_resolvers: ObjId, pub json_parse: ObjId, pub json_stringify: ObjId,
    pub queue_microtask: ObjId, pub deliver_mutations: ObjId, pub dataset_handler: ObjId, pub style_handler: ObjId,
}

pub(crate) fn own(vm: &mut Vm, obj: ObjId, key: &str) -> JsValue {
    let key = vm.atoms.intern(key);
    match vm.get_own(obj,key) {
        Some((makepad_js::object::SlotValue::Data(v),_)) => v,
        _ => JsValue::UNDEFINED,
    }
}

pub(crate) fn prop(cx: &mut JsContext, obj: JsValue, key: &str) -> JsResult<JsValue> {
    let atom = cx.vm.atoms.intern(key);
    cx.get_v(obj,atom)
}

pub(crate) fn internal(vm: &Vm, obj: JsValue, index: usize) -> JsValue {
    match &vm.heap.obj(obj.as_obj().expect("checked receiver")).kind {
        ObjectKind::Host { internal, .. } => arg(internal,index),
        _ => JsValue::UNDEFINED,
    }
}

pub(crate) struct WebHost {
    pub config: RuntimeConfig,
    pub worker: Rc<FetchPool>,
    pub page: Page,
    pub engine: StyleEngine,
    pub styles: Styles,
    pub base_styles: Styles,
    pub has_rendered_once: bool,
    pub animations: crate::anim_runtime::AnimationEngine,
    pub smooth_scrolls: crate::scroll::SmoothScrolls,
    pub owners: HashMap<LayoutNodeId, NodeId>,
    pub paint_tree: PaintableTree,
    pub viewport: Size,
    pub dpi: f32,
    pub dark_mode: bool,
    pub dirty: Dirty,
    pub text_cache: TextMeasureCache,
    pub input: InputState,
    pub title: String,
    pub clock: PageClock,
    classes: [HostClassId; CLASSES.len()],
    /// `<style>` element to its live `CSSStyleSheet` wrapper.
    pub sheet_to_obj: HashMap<NodeId, ObjId>,
    pub intrinsics: Option<Intrinsics>,
    pub location: Option<ObjId>,
    pub raf_queue: VecDeque<(u32,ObjId)>, pub raf_running: VecDeque<(u32,ObjId)>,
    pub observers: BTreeMap<ObserverId,Observer>, pub mutations_queued: bool,
    pub pending_fetches: HashMap<FetchId,PendingJsFetch>, pub host_aborts: HashMap<u64,AbortState>,
    pub host_headers: HashMap<u64,crate::fetch_js::HeaderData>, pub host_responses: HashMap<u64,ResponseData>,
    pub host_urls: HashMap<u64,Url>, pub host_params: HashMap<u64,UrlSearchParams>, pub host_decoders: HashMap<u64,Decoder>,
    pub local_storage: Arc<OriginStorage>, pub session_storage: Arc<OriginStorage>,
    pub opaque_storage: [BTreeMap<String,String>;2], pub history_snapshot: HistorySnapshot,
    pub protos: HashMap<&'static str, ObjId>,
    pub node_to_obj: HashMap<NodeId, ObjId>,
    style_to_obj: HashMap<NodeId, ObjId>,
    classlist_to_obj: HashMap<NodeId, ObjId>,
    pub dataset_to_obj: HashMap<NodeId, ObjId>,
    pub canvas_ctx_to_obj: HashMap<NodeId, ObjId>,
    pub canvases: HashMap<NodeId, crate::canvas2d::CanvasSurface>,
    pub gradients: HashMap<u64, (ObjId, crate::canvas2d::Gradient)>,
    pub media_queries: BTreeMap<u64, crate::web_apis::LiveMediaQuery>,
    pub websockets: BTreeMap<u64,crate::ws_js::JsWebSocket>,
    pub host_blobs: HashMap<u64,crate::blob_js::BlobData>,
    pub host_form_data: HashMap<u64,crate::blob_js::FormDataState>,
    pub host_readers: HashMap<u64,crate::blob_js::FileReaderState>,
    pub xhrs: crate::xhr_js::Requests,
    pub host_requests: HashMap<u64,crate::fetch_js::RequestData>,
    pub attrs: crate::attributes::Attributes,
    pub documents: crate::documents::Documents,
    pub traversals: HashMap<u64,crate::traversal::Traversal>,
    pub ranges: HashMap<u64,crate::ranges::LiveRange>,
    pub selection: Option<ObjId>,
    pub selected_range: Option<(u64,ObjId)>,
    pub host_iters: HashMap<u64,crate::platform_js::PairIteratorState>,
    pub host_event_targets: HashMap<u64,Vec<crate::events_js::TargetListener>>,
    pub intersection_observers: BTreeMap<u64,crate::observers_js::IntersectionObserverState>,
    pub intersection_pending: bool,
    pub pending_reads: Vec<(u64,u64)>,
    pub(crate) firing_aborts: Vec<ObjId>,
    pub modules: crate::modules_js::DocumentModules,
    pub fonts: crate::fonts_js::DocumentFonts,
    pub abort_timeouts: Vec<crate::fetch_js::AbortTimeout>,
    pub blob_urls: HashSet<String>,
    pub resize_pending: bool,
    pub resize_observers: BTreeMap<u64, crate::observers_js::ResizeObserverState>,
    pub detached_roots: HashSet<NodeId>,
    marked_detached_roots: HashSet<NodeId>,
    pub events: EventState,
    pub live_events: HashMap<u64, LiveEvent>,
    pub event_dispatch_depth: usize,
    pub current_script: Option<NodeId>,
    pub inline_scripts: Vec<NodeId>,
    pub inline_script_count: usize,
    pub pinned_nodes: Vec<NodeId>,
    pub ready_state: ReadyState,
    pub timers: TimerQueue,
    pub actions: Vec<HostAction>,
    pub events_out: Events,
    pub js_errors: usize,
    pub next_id: u64,
    pub shadow: crate::shadow_js::DocumentShadow,
    pub custom_elements: crate::custom_elements_js::CustomElementsState,
}

pub(crate) fn with_host<R>(cx: &mut JsContext<'_>, f: impl FnOnce(&mut Vm, &mut WebHost) -> JsResult<R>) -> JsResult<R> {
    let host = cx.host.as_deref_mut().and_then(|h| h.as_any_mut())
        .and_then(|a| a.downcast_mut::<WebHost>()).ok_or_else(|| cx.vm.type_error("no active document host"))?;
    f(cx.vm, host)
}

pub(crate) fn arg(args: &[JsValue], i: usize) -> JsValue { args.get(i).copied().unwrap_or(JsValue::UNDEFINED) }

pub(crate) fn method(vm: &mut Vm, proto: ObjId, name: &str, len: u16, cb: NativeCallback) {
    let function = vm.new_native_fn(name, len, cb, false);
    let key = vm.atoms.intern(name);
    vm.define_value(proto, key, JsValue::from_obj(function), PropFlags::HIDDEN);
}

pub(crate) fn accessor(vm: &mut Vm, proto: ObjId, name: &str, get: Option<NativeCallback>, set: Option<NativeCallback>) {
    let key = vm.atoms.intern(name);
    let flags = PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE);
    for (cb, getter) in [(get,true), (set,false)] {
        if let Some(cb) = cb {
            let f = vm.new_native_fn(name, if getter { 0 } else { 1 }, cb, false);
            vm.define_accessor(proto, key, f, getter, flags);
        }
    }
}

pub(crate) fn field(vm: &mut Vm, obj: ObjId, name: &str, value: JsValue) {
    let key = vm.atoms.intern(name);
    vm.define_value(obj, key, value, PropFlags::DEFAULT);
}
fn illegal(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> { Err(cx.vm.type_error("Illegal constructor")) }

impl WebHost {
    pub fn new(page: Page, viewport: Size, config: RuntimeConfig, worker: Rc<FetchPool>, local_storage: Arc<OriginStorage>, session_storage: Arc<OriginStorage>) -> Self {
        Self { page, config, worker, viewport, dpi: 1.0, dark_mode: false, engine: StyleEngine::new(),
            base_styles: Default::default(), has_rendered_once: false, animations: Default::default(),
            smooth_scrolls: Default::default(),
            styles: Styles::default(), owners: HashMap::new(), paint_tree: PaintableTree::default(),
            dirty: Dirty { hints: true, ..Default::default() }, text_cache: Default::default(), input: Default::default(),
            title: String::new(), clock: PageClock::new(), classes: [HostClassId(0);CLASSES.len()], sheet_to_obj: HashMap::new(), intrinsics: None, location: None,
            raf_queue: Default::default(), raf_running: Default::default(), observers: Default::default(), mutations_queued: false,
            pending_fetches: Default::default(), host_aborts: Default::default(), host_responses: Default::default(),
            host_headers: Default::default(), host_urls: Default::default(), host_params: Default::default(), host_decoders: Default::default(),
            local_storage, session_storage, opaque_storage: Default::default(), history_snapshot: Default::default(), protos: HashMap::new(),
            host_blobs: Default::default(),
            host_form_data: Default::default(),
            host_readers: Default::default(),
            xhrs: Default::default(),
            host_requests: Default::default(),
            attrs:Default::default(), documents: Default::default(), traversals: Default::default(), ranges: Default::default(), selection: None, selected_range: None,
            host_iters: Default::default(),
            host_event_targets: Default::default(),
            intersection_observers: Default::default(),
            blob_urls: Default::default(),
            firing_aborts: Vec::new(),
            modules: Default::default(), fonts: Default::default(),
            abort_timeouts: Default::default(),
            pending_reads: Default::default(),
            intersection_pending: false,
            dataset_to_obj: Default::default(),
            canvas_ctx_to_obj: Default::default(), canvases: Default::default(), gradients: Default::default(),
            media_queries: Default::default(), resize_observers: Default::default(), websockets: Default::default(), resize_pending: false, node_to_obj: HashMap::new(), style_to_obj: HashMap::new(), classlist_to_obj: HashMap::new(),
            detached_roots: HashSet::new(), marked_detached_roots: HashSet::new(), events: Default::default(),
            live_events: HashMap::new(), event_dispatch_depth: 0, current_script: None, inline_scripts: Vec::new(), inline_script_count: 0, pinned_nodes: vec![], ready_state: ReadyState::Loading,
            timers: Default::default(), actions: vec![], events_out: vec![], js_errors: 0, next_id: 0,
            shadow: Default::default(), custom_elements: Default::default() }
    }

    pub fn install_realm(&mut self, stress: bool) -> Option<JsRuntime> {
        if !self.config.enable_js { return None; }
        let mut js = JsRuntime::with_budget(JsBudget { ops_remaining: self.config.script_ops_budget,
            max_heap_bytes: self.config.max_js_heap_bytes, max_call_depth: self.config.max_call_depth, ..Default::default() });
        let clock = self.clock.clone();
        js.set_module_hooks(Some(crate::modules_js::module_hooks()));
        js.set_clock_hook(Some(Box::new(move || clock.date_now())));
        for (class,name) in CLASSES {
            self.classes[class as usize] = js.register_host_class(HostClassDef { name: name.into() });
        }
        js.with_context(Some(self), |cx| with_host(cx, |vm, host| {
            let global = vm.global;
            for (name, parent) in [("EventTarget",""), ("Window","EventTarget"), ("Node","EventTarget"), ("Document","Node"),
                ("Element","Node"), ("HTMLElement","Element"), ("CharacterData","Node"), ("Text","CharacterData"), ("Comment","CharacterData"), ("DocumentFragment","Node"),
                ("ProcessingInstruction","CharacterData"),("CDATASection","Text"),("DocumentType","Node"),("XMLDocument","Document"),
                ("Attr","Node"),("DOMImplementation",""),("AbstractRange",""),("Range","AbstractRange"),("StaticRange","AbstractRange"),("Selection",""),("TreeWalker",""),("NodeIterator",""),
                ("CSSStyleDeclaration",""), ("DOMTokenList",""), ("Event",""), ("CustomEvent","Event"), ("MouseEvent","Event"),
                ("KeyboardEvent","Event"), ("InputEvent","Event"),("URL",""),("URLSearchParams",""),("Storage",""),("Location",""),("History",""),
                ("TextEncoder",""),("TextDecoder",""),("Headers",""),("Response",""),("AbortController",""),("AbortSignal","EventTarget"),
                ("DOMException",""),("MutationObserver",""),("ComputedCSSStyleDeclaration","CSSStyleDeclaration"),
                ("HTMLScriptElement","HTMLElement"),("HTMLCanvasElement","HTMLElement"),("CanvasRenderingContext2D",""),("CanvasGradient",""),("ImageData",""),
                ("DOMStringMap",""),("DOMRectList",""),("IdleDeadline",""),("MediaQueryList","EventTarget"),("ResizeObserver",""),("PointerEvent","MouseEvent"),
                ("WebSocket","EventTarget"),("MessageEvent","Event"),("CloseEvent","Event"),
                ("TransitionEvent","Event"),("AnimationEvent","Event"), ("Blob",""), ("File","Blob"), ("FormData",""),
                ("ProgressEvent","Event"), ("XMLHttpRequestEventTarget","EventTarget"),
                ("XMLHttpRequest","XMLHttpRequestEventTarget"), ("XMLHttpRequestUpload","XMLHttpRequestEventTarget"),
                ("Request",""), ("FileReader","EventTarget"), ("IntersectionObserver",""), ("FontFace",""), ("FontFaceSet","EventTarget"),
                ("ShadowRoot","DocumentFragment"), ("HTMLSlotElement","HTMLElement"), ("DOMParser",""), ("XMLSerializer",""),
                ("CSSStyleSheet",""), ("CSSRuleList",""), ("CSSStyleRule",""), ("HTMLStyleElement","HTMLElement"),
                ("CustomElementRegistry",""), ("PromiseRejectionEvent","Event"), ("ErrorEvent","Event")] {
                let base = host.protos.get(parent).copied().unwrap_or(vm.realm.object_proto);
                let base = if name == "DOMException" { vm.realm.error_protos[0] } else { base };
                let proto = vm.alloc_object(Some(base), ObjectKind::Ordinary);
                host.protos.insert(name, proto);
                let cb = crate::dom_bindings::constructor(name).or_else(||crate::ranges::constructor(name)).or_else(|| crate::events_js::constructor(name)).or_else(|| crate::web_apis::constructor(name))
                    .or_else(|| crate::dom_extra_js::constructor(name)).or_else(|| crate::shadow_js::constructor(name))
                    .or_else(|| crate::custom_elements_js::constructor(name))
                    .or_else(|| crate::fetch_js::constructor(name)).or_else(|| crate::observers_js::constructor(name))
                    .or_else(|| crate::fonts_js::constructor(name))
                    .or_else(|| crate::xhr_js::constructor(name))
                    .or_else(|| crate::blob_js::constructor(name)).or_else(|| crate::ws_js::constructor(name)).unwrap_or(illegal);
                let ctor = vm.new_native_fn(name, 1, cb, true);
                vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
                if let Some(&parent_proto) = host.protos.get(parent) {
                    let parent_ctor = own(vm, parent_proto, "constructor").as_obj();
                    vm.heap.obj_mut(ctor).proto = parent_ctor;
                }
                let tag = vm.new_string(name);
                vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
                vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
                field(vm, global, name, JsValue::from_obj(ctor));
            }
            host.protos.insert("PairIterator",vm.alloc_object(Some(vm.realm.iterator_proto),ObjectKind::Ordinary));
            let tag = vm.new_string("DOMStringMap");
            vm.define_value(host.protos["DOMStringMap"],Atom::SYM_TO_STRING_TAG,tag,PropFlags(PropFlags::CONFIGURABLE));
            vm.heap.obj_mut(global).proto = Some(host.protos["Window"]);
            for key in ["window","self"] { field(vm, global, key, JsValue::from_obj(global)); }
            let doc = host.wrap_node(vm, host.page.doc);
            field(vm, global, "document", doc);
            crate::dom_bindings::install(vm, host);
            crate::documents::install(vm,host);
            crate::attributes::install(vm,host);
            crate::ranges::install(vm,host);
            crate::traversal::install(vm,host);
            crate::elem_bindings::install(vm, host);
            crate::elem_bindings::install_canvas(vm, host);
            crate::events_js::install(vm, host);
            crate::ws_js::install(vm, host);
            crate::timers::install(vm, host);
            let json = own(vm,global,"JSON").as_obj().unwrap();
            host.intrinsics = Some(Intrinsics {
                event_trusted: vm.new_native_fn("get isTrusted",0,crate::events_js::trusted_getter,false),
                exception_name: vm.atoms.new_private("DOMException name".into()),
                exception_message: vm.atoms.new_private("DOMException message".into()),
                map_set: own(vm,vm.realm.collection_protos[0],"set").as_obj().unwrap(),
                set_add: own(vm,vm.realm.collection_protos[1],"add").as_obj().unwrap(),
                promise_with_resolvers: own(vm,vm.realm.promise_ctor,"withResolvers").as_obj().unwrap(),
                json_parse: own(vm,json,"parse").as_obj().unwrap(), json_stringify: own(vm,json,"stringify").as_obj().unwrap(),
                queue_microtask: own(vm,global,"queueMicrotask").as_obj().unwrap(),
                dataset_handler: crate::elem_bindings::build_dataset_handler(vm),
                style_handler: crate::dom_extra_js::build_style_handler(vm),
                deliver_mutations: vm.new_native_fn("deliverMutations",0,crate::observers_js::deliver,false),
            });
            crate::dom_exception::install(vm,host);
            crate::web_apis::install(vm,host);
            crate::fetch_js::install(vm,host);
            crate::blob_js::install(vm,host);
            crate::xhr_js::install(vm,host);
            crate::fonts_js::install(vm,host);
            crate::platform_js::install(vm,host);
            crate::observers_js::install(vm,host);
            crate::cssom_js::install(vm,host);
            crate::dom_extra_js::install(vm,host);
            crate::shadow_js::install(vm,host);
            crate::custom_elements_js::install(vm,host);
            let perf = vm.new_object();
            method(vm, perf, "now", 0, |cx,_,_| with_host(cx, |_,h| Ok(JsValue::number(h.clock.now()))));
            field(vm, global, "performance", JsValue::from_obj(perf));
            let console = vm.new_object();
            method(vm,console,"log",0,console_line::<1>);
            method(vm,console,"info",0,console_line::<1>);
            method(vm,console,"debug",0,console_line::<0>);
            method(vm,console,"warn",0,console_line::<2>);
            method(vm,console,"error",0,console_line::<3>);
            field(vm, global, "console", JsValue::from_obj(console));
            Ok(())
        })).expect("install document realm");
        js.set_stress_gc(stress);
        Some(js)
    }

    pub fn wrap_node(&mut self, vm: &mut Vm, n: NodeId) -> JsValue {
        let proto = match &self.page.dom.node(n).expect("live DOM node").data {
            NodeData::Document {..} if self.documents.xml_documents.contains(&n) => "XMLDocument",
            NodeData::Document {..} => "Document", NodeData::Doctype(_) => "DocumentType",
            NodeData::Text(_) if self.documents.cdata.contains(&n) => "CDATASection",
            NodeData::Comment(_) if self.documents.instructions.contains_key(&n) => "ProcessingInstruction",
            NodeData::Fragment {..} if self.attrs.nodes.contains_key(&n) => "Attr",
            NodeData::Fragment {..} => "DocumentFragment", NodeData::ShadowRoot {..} => "ShadowRoot", NodeData::Text(_) => "Text",
            NodeData::Comment(_) => "Comment", NodeData::Element(e) if e.is_html("canvas") => "HTMLCanvasElement",
            NodeData::Element(e) if e.is_html("script") => "HTMLScriptElement",
            NodeData::Element(e) if e.is_html("slot") => "HTMLSlotElement",
            NodeData::Element(e) if e.is_html("style") => "HTMLStyleElement",
            // An upgraded custom element's wrapper keeps its class's prototype.
            NodeData::Element(e) if e.ns == Namespace::Html && e.custom_defined => {
                let proto = self.custom_elements.by_name.get(&e.tag).map_or(self.protos["HTMLElement"], |d| d.proto);
                return self.wrap_with(vm, n, Node, proto);
            }
            NodeData::Element(e) if e.ns == Namespace::Html => "HTMLElement",
            NodeData::Element(_) => "Element",
        };
        self.wrap_owner(vm, n, Node, proto)
    }

    /// `el.style`: one Proxy per element over a `CSSStyleDeclaration`, so
    /// every supported property reads and writes the `style` attribute.
    pub fn wrap_style(&mut self, vm: &mut Vm, n: NodeId) -> JsValue {
        if let Some(&obj) = self.style_to_obj.get(&n) { return JsValue::from_obj(obj); }
        let target = self.alloc(vm, CssStyleDecl, u64::from(n.0.get()), vec![]);
        vm.temp_roots.push(target);
        vm.has_proxies = true;
        let proxy = vm.alloc_object(None, ObjectKind::Proxy { target: target.as_obj(),
            handler: Some(self.intrinsics.unwrap().style_handler), callable: false, constructable: false });
        vm.temp_roots.pop();
        self.style_to_obj.insert(n, proxy);
        JsValue::from_obj(proxy)
    }

    pub fn wrap_owner(&mut self, vm: &mut Vm, n: NodeId, class: HostClass, proto: &str) -> JsValue {
        let proto = self.protos[proto];
        self.wrap_with(vm, n, class, proto)
    }

    fn wrap_with(&mut self, vm: &mut Vm, n: NodeId, class: HostClass, proto: ObjId) -> JsValue {
        let table = match class {
            Node => &mut self.node_to_obj, CssStyleDecl => &mut self.style_to_obj, DomTokenList => &mut self.classlist_to_obj,
            HostClass::CanvasContext2d => &mut self.canvas_ctx_to_obj,
            _ => unreachable!(),
        };
        JsValue::from_obj(*table.entry(n).or_insert_with(|| vm.alloc_object(Some(proto), ObjectKind::Host {
            class_id: self.classes[class as usize], data_id: u64::from(n.0.get()), internal: vec![],
        })))
    }

    pub fn host_class(&self, id: HostClassId) -> Option<HostClass> {
        CLASSES.iter().find(|(class,_)| self.classes[*class as usize] == id).map(|p| p.0)
    }
    pub fn alloc(&self, vm: &mut Vm, class: HostClass, id: u64, internal: Vec<JsValue>) -> JsValue {
        self.alloc_with_proto(vm,class,self.protos[CLASSES[class as usize].1],id,internal)
    }
    pub fn alloc_with_proto(&self, vm: &mut Vm, class: HostClass, proto: ObjId, id: u64, internal: Vec<JsValue>) -> JsValue {
        JsValue::from_obj(vm.alloc_object(Some(proto), ObjectKind::Host {
            class_id: self.classes[class as usize], data_id: id, internal,
        }))
    }
    pub fn fresh_id(&mut self) -> u64 { self.next_id += 1; self.next_id }
    pub fn try_id(&self, vm: &Vm, value: JsValue, class: HostClass) -> Option<u64> {
        let mut value = value;
        if let (CssStyleDecl, Some(obj)) = (class, value.as_obj()) {
            // `el.style` is our Proxy; its target is the declaration.
            if let ObjectKind::Proxy { target: Some(t), handler: Some(h), .. } = vm.heap.obj(obj).kind {
                if self.intrinsics.is_some_and(|i| i.style_handler == h) { value = JsValue::from_obj(t); }
            }
        }
        if let Some(obj) = value.as_obj() {
            if let ObjectKind::Host { class_id, data_id, .. } = vm.heap.obj(obj).kind {
                if class_id == self.classes[class as usize] { return Some(data_id); }
            }
        }
        None
    }

    pub fn receiver_id(&self,vm: &mut Vm,value: JsValue,class: HostClass) -> JsResult<u64> {
        self.try_id(vm,value,class).ok_or_else(||vm.type_error("Incompatible DOM receiver"))
    }

    pub fn node(&self, vm: &mut Vm, v: JsValue, class: HostClass) -> JsResult<NodeId> {
        let id = self.receiver_id(vm,v,class)?;
        Ok(NodeId(NonZeroU32::new(id as u32).expect("DOM node id")))
    }

    pub fn new_event(&mut self, vm: &mut Vm, kind: &str, mut event: LiveEvent) -> (u64, JsValue) {
        self.next_id += 1;
        let id = self.next_id;
        event.time_stamp = self.clock.now();
        self.live_events.insert(id, event);
        let obj = vm.alloc_object(Some(self.protos[kind]), ObjectKind::Host {
            class_id: self.classes[Event as usize], data_id: id, internal: vec![],
        });
        let key = vm.atoms.intern("isTrusted");
        vm.define_accessor(obj,key,self.intrinsics.unwrap().event_trusted,true,PropFlags(PropFlags::ENUMERABLE));
        (id, JsValue::from_obj(obj))
    }

    pub fn console(&mut self, level: u8, message: String) {
        self.events_out.push(RuntimeEvent::Page(PageEvent::Console { level, message }));
    }

    fn pinned_roots(&self) -> HashSet<NodeId> {
        let mut roots = HashSet::new();
        let mut pin = |n| { roots.insert(arena_root(&self.page.dom,n)); };
        if let Some(parser) = &self.page.parser { parser.visit_retained_nodes(&mut pin); }
        for n in self.current_script.iter().chain(self.inline_scripts.iter()).chain(self.pinned_nodes.iter()).chain(self.page.blocking_script.iter())
            .chain(self.page.written_scripts.iter().map(|script| &script.node))
            .chain(self.page.pending_script_errors.iter()).chain(self.page.async_scripts.values())
            .chain(self.page.defer_queue.iter().chain(&self.page.ordered_scripts).map(|item| item.node())) { pin(*n); }
        self.modules.pin_nodes(&mut pin);
        self.shadow.pin_nodes(&mut pin);
        self.custom_elements.pin_nodes(&mut pin);
        for action in &self.actions { if let HostAction::RunDynamicScript(script) = action { pin(script.node); } }
        roots
    }

    pub fn reap_detached_dom(&mut self) {
        if self.event_dispatch_depth != 0 || self.detached_roots.is_empty() || !self.page.dom.observers_with_records().is_empty() { return; }
        let mut pins = self.pinned_roots();
        for n in self.ranges.values().flat_map(|r|[r.start.node,r.end.node]).chain(self.traversals.values().flat_map(|w|w.nodes())){
            pins.insert(arena_root(&self.page.dom,n));
            pins.insert(self.owner_document(n));
        }
        // A detached node can keep a foreign document alive before JS has
        // ever requested its ownerDocument wrapper.
        for &root in &self.detached_roots {
            if self.page.dom.node(root).is_some() && self.page.dom.parent(root).is_none() {
                let owner = self.owner_document(root);
                if owner != root { pins.insert(owner); }
            }
        }
        // Preserve the lazily allocated document while its owner is alive.
        for (&owner,&doc) in &self.documents.template_docs {
            if owner!=doc && (owner==self.page.doc || self.node_to_obj.contains_key(&owner) || pins.contains(&owner)){pins.insert(doc);}
        }
        for (&n,attr) in &self.attrs.nodes {
            if self.node_to_obj.contains_key(&n) || pins.contains(&n) {
                if let Some(el)=attr.element { pins.insert(arena_root(&self.page.dom,el)); }
            }
        }
        let dom = &mut self.page.dom;
        let mut freed = HashSet::new();
        for n in std::mem::take(&mut self.detached_roots) {
            if dom.node(n).is_none() || arena_root(dom,n) != n { continue; }
            if pins.contains(&n) { self.detached_roots.insert(n); continue; }
            let nodes = component(dom,n);
            if nodes.iter().any(|n| self.node_to_obj.contains_key(n) || self.style_to_obj.contains_key(n)
                || self.classlist_to_obj.contains_key(n) || self.dataset_to_obj.contains_key(n)
                || self.canvas_ctx_to_obj.contains_key(n)) { self.detached_roots.insert(n); continue; }
            freed.extend(nodes);
            dom.free_subtree(n);
        }
        if freed.is_empty() { return; }
        self.documents.prune(&freed);
        self.attrs.prune(&freed);
        for node in &freed {
            if let Some(surface) = self.canvases.remove(node) {
                self.page.pictures.canvases.remove(node);
                self.events_out.push(RuntimeEvent::Resource(crate::ResourceOp::RemoveCanvas { handle: surface.handle }));
            }
        }
        for obs in self.intersection_observers.values_mut() { obs.prune(&freed); }
        self.shadow.prune_nodes(&freed);
        self.custom_elements.prune_nodes(&freed);
        self.animations.prune_nodes(&freed);
        self.page.non_force_async.retain(|n| !freed.contains(n));
        self.input.forget(&freed);
        for obs in self.observers.values_mut() { obs.targets.retain(|n| !freed.contains(n)); }
        self.owners.retain(|_,n| !freed.contains(n));
        let controls: Vec<_> = dom.descendants(self.page.doc).filter(|n| dom.element_data(*n).and_then(|e| e.form.as_ref())
            .and_then(|f| f.owner).is_some_and(|owner| freed.contains(&owner))).collect();
        for n in controls { dom.form_state_mut(n).unwrap().owner = None; }
    }

    fn trace_component(&mut self,tr:&mut GcTracer<'_>,n:NodeId){
        self.mark_node(tr,n);
        if let Some(el)=self.attrs.nodes.get(&n).and_then(|a|a.element){ self.mark_node(tr,el); }
        let owner=self.owner_document(n);
        if owner!=self.page.doc{self.mark_node(tr,owner);}
        let root=arena_root(&self.page.dom,n);
        if root!=self.page.doc && self.marked_detached_roots.insert(root){
            for n in component(&self.page.dom,root){self.mark_node(tr,n);}
        }
    }

    fn mark_node(&self, tracer: &mut GcTracer<'_>, node: NodeId) {
        for table in [&self.node_to_obj, &self.style_to_obj, &self.classlist_to_obj, &self.canvas_ctx_to_obj, &self.dataset_to_obj] {
            if let Some(&obj) = table.get(&node) { tracer.mark_obj(obj); }
        }
        if let Some(surface) = self.canvases.get(&node) {
            for id in surface.gradient_ids() {
                if let Some((obj, _)) = self.gradients.get(&id) { tracer.mark_obj(*obj); }
            }
        }
        if let Some(&doc)=self.documents.template_docs.get(&node) {
            if let Some(&obj)=self.node_to_obj.get(&doc) {tracer.mark_obj(obj);}
        }
        self.events.trace_node(&self.page.dom, node, tracer);
        for obs in self.observers.values().filter(|o| o.targets.contains(&node)) { obs.trace(tracer); }
        // A shadow root's adopted sheets live as long as the root does, so a
        // detached root that only its sheets reference is collected.
        if let Some(sheets) = self.shadow.shadow_adopted.get(&node) {
            for &(obj, _) in sheets { tracer.mark_obj(obj); }
        }
    }
}

impl Drop for WebHost {
    fn drop(&mut self) {
        self.abort_websockets();
        self.revoke_document_blobs();
    }
}

pub(crate) fn arena_root(dom: &Dom, mut n: NodeId) -> NodeId {
    loop {
        if let Some(parent) = dom.parent(n) { n = parent; continue; }
        match dom.node(n).map(|n| &n.data) {
            Some(NodeData::Fragment { host: Some(el) } | NodeData::ShadowRoot { host: el, .. }) => { n = *el; continue; }
            _ => {}
        }
        return n;
    }
}

fn component(dom: &Dom, root: NodeId) -> Vec<NodeId> {
    let mut nodes = vec![root];
    let mut i = 0;
    while i < nodes.len() {
        let n = nodes[i];
        nodes.extend(dom.children(n));
        nodes.extend(dom.template_content(n));
        nodes.extend(dom.shadow_root(n));
        i += 1;
    }
    nodes
}

impl HostTraceHook for WebHost {
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> { Some(self) }
    fn mark_host_roots(&mut self, tr: &mut GcTracer<'_>) {
        self.marked_detached_roots.clear();
        for &proto in self.protos.values() { tr.mark_obj(proto); }
        self.timers.trace(tr);
        if let Some(location) = self.location { tr.mark_obj(location); }
        if let Some(i) = self.intrinsics {
            tr.mark_atom(i.exception_name); tr.mark_atom(i.exception_message);
            for f in [i.event_trusted,i.promise_with_resolvers,i.json_parse,i.json_stringify,i.queue_microtask,i.deliver_mutations,i.dataset_handler,
                i.style_handler,i.map_set,i.set_add] { tr.mark_obj(f); }
        }
        for &(_,f) in self.raf_queue.iter().chain(&self.raf_running) { tr.mark_obj(f); }
        for f in self.pending_fetches.values() { f.trace(tr); }
        let pending = self.page.dom.observers_with_records();
        for (id,obs) in &self.observers {
            if pending.contains(id) || obs.targets.iter().any(|&n| arena_root(&self.page.dom,n)==self.page.doc) { obs.trace(tr); }
        }
        for query in self.media_queries.values().filter(|q| q.onchange.is_some() || !q.listeners.is_empty()) {
            query.trace(tr);
        }
        for observer in self.resize_observers.values() {
            if observer.targets.iter().any(|&n| self.page.dom.is_connected(self.page.doc,n)) { observer.trace(tr); }
        }
        for socket in self.websockets.values().filter(|s| s.keep_alive()) { tr.mark_obj(socket.obj); }
        for reader in self.host_readers.values().filter(|r| r.keep_alive()) { tr.mark_obj(reader.obj); }
        self.xhrs.trace_active(tr);
        self.modules.trace(tr);
        self.fonts.trace(tr);
        self.shadow.trace(tr);
        self.custom_elements.trace(tr);
        for &obj in &self.firing_aborts { tr.mark_obj(obj); }
        for timer in &self.abort_timeouts { tr.mark_obj(timer.signal_obj); }
        for obs in self.intersection_observers.values() {
            if !obs.pending_entries.is_empty() || obs.targets.iter().any(|&n| self.page.dom.is_connected(self.page.doc,n)) { obs.trace(tr); }
        }
        if let Some(obj) = self.selection { tr.mark_obj(obj); }
        if let Some((_,obj)) = self.selected_range { tr.mark_obj(obj); }
        self.events.trace_window(tr);
        let pins = self.pinned_roots();
        for &n in self.node_to_obj.keys() {
            if arena_root(&self.page.dom,n) == self.page.doc { self.mark_node(tr,n); }
        }
        for n in self.page.dom.nodes_with_listeners() {
            if arena_root(&self.page.dom,n) == self.page.doc { self.mark_node(tr,n); }
        }
        for &n in self.shadow.shadow_adopted.keys() {
            if arena_root(&self.page.dom,n) == self.page.doc { self.mark_node(tr,n); }
        }
        for root in pins {
            if root != self.page.doc && self.marked_detached_roots.insert(root) {
                for n in component(&self.page.dom,root) { self.mark_node(tr,n); }
            }
        }
    }

    fn trace_host_object(&mut self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        use HostClass::*;
        match self.host_class(class) {
            Some(DomImplementation | StaticRange) => {},
            Some(Traversal) => if let Some(w)=self.traversals.get(&id){for n in w.nodes().collect::<Vec<_>>(){self.trace_component(tr,n);}},
            Some(Range) => if let Some(range) = self.ranges.get(&id) {
                for p in [range.start,range.end] { self.trace_component(tr,p.node); }
            },
            Some(Event) => if let Some(event) = self.live_events.get(&id) { event.trace(self,tr); },
            Some(AbortSignal) => if let Some(s) = self.host_aborts.get(&id) { s.trace(tr); },
            Some(MediaQueryList) => if let Some(q) = self.media_queries.get(&id) { q.trace(tr); },
            Some(ResizeObserver) => if let Some(o) = self.resize_observers.get(&id) {
                o.trace(tr);
                for &n in &o.targets { self.mark_node(tr,n); }
            },
            Some(WebSocket) => if let Some(s) = self.websockets.get(&id) { s.trace(tr); },
            Some(FileReader | EventTargetObj | Xhr) => {
                if matches!(self.host_class(class),Some(Xhr)) { self.xhrs.trace(id,tr); }
                if let Some(reader) = self.host_readers.get(&id) { reader.trace(tr); }
                if let Some(list) = self.host_event_targets.get(&id) { for entry in list { tr.mark_obj(entry.callback); } }
            }
            Some(FontFace) => self.fonts.trace_face(id,tr),
            Some(FontFaceSet) => self.fonts.trace(tr),
            Some(Request) => if let Some(r) = self.host_requests.get(&id) { r.trace(tr); },
            Some(PairIterator) => if let Some(i) = self.host_iters.get(&id) { i.trace(tr); },
            Some(IntersectionObserver) => if let Some(o) = self.intersection_observers.get(&id) {
                o.trace(tr);
                for n in o.root.iter().chain(&o.targets).copied().chain(o.pending_entries.iter().map(|r|r.target)) { self.mark_node(tr,n); }
            },
            Some(Blob | FormData | CanvasGradient | ConstructedStyleSheet | CustomElementRegistry | CssStyleSheet | CssRuleList | CssStyleRule | IdleDeadline | DomRectList) => {},
            Some(Node | CssStyleDecl | DomTokenList | DomStringMap | CanvasContext2d) => {
                let n = NodeId(NonZeroU32::new(id as u32).expect("node wrapper"));
                self.trace_component(tr,n);
            }
            Some(Url | UrlSearchParams | Headers | Response | AbortController | Storage | Location | History |
                TextEncoder | TextDecoder | MutationObserver | ComputedStyle) | None => {}
        }
    }

    fn finalize_host_object(&mut self, class: HostClassId, id: u64) {
        use HostClass::*;
        let node = || NodeId(NonZeroU32::new(id as u32).expect("node wrapper"));
        match self.host_class(class) {
            Some(Node) => { self.node_to_obj.remove(&node()); self.events.forget_node(&mut self.page.dom,node()); }
            Some(CssStyleDecl) => { self.style_to_obj.remove(&node()); }
            Some(DomStringMap) => { self.dataset_to_obj.remove(&node()); }
            Some(CanvasContext2d) => { self.canvas_ctx_to_obj.remove(&node()); }
            Some(WebSocket) => { self.websockets.remove(&id); }
            Some(CanvasGradient) => { self.gradients.remove(&id); }
            Some(MediaQueryList) => { self.media_queries.remove(&id); }
            Some(ResizeObserver) => { self.resize_observers.remove(&id); }
            Some(DomTokenList) => { self.classlist_to_obj.remove(&node()); }
            Some(DomImplementation | StaticRange) => {},
            Some(Traversal) => {self.traversals.remove(&id);}
            Some(Range) => {self.ranges.remove(&id);}
            Some(Event) => { self.live_events.remove(&id); }
            Some(AbortSignal) => { self.host_aborts.remove(&id); }
            Some(Response) => { self.host_responses.remove(&id); }
            Some(Headers) => { self.host_headers.remove(&id); }
            Some(Url) => { self.host_urls.remove(&id); }
            Some(UrlSearchParams) => { self.host_params.remove(&id); }
            Some(Blob) => { self.host_blobs.remove(&id); }
            Some(FormData) => { self.host_form_data.remove(&id); }
            Some(FileReader) => { self.host_readers.remove(&id); self.host_event_targets.remove(&id); }
            Some(Xhr) => { self.xhrs.forget(id); self.host_event_targets.remove(&id); }
            Some(FontFace) => self.fonts.finalize(id),
            Some(FontFaceSet | CustomElementRegistry | CssRuleList | CssStyleRule | IdleDeadline | DomRectList) => {},
            Some(ConstructedStyleSheet) => { self.shadow.sheets.remove(&id); }
            Some(CssStyleSheet) => { self.sheet_to_obj.remove(&node()); }
            Some(Request) => { self.host_requests.remove(&id); }
            Some(PairIterator) => { self.host_iters.remove(&id); }
            Some(EventTargetObj) => { self.host_event_targets.remove(&id); }
            Some(IntersectionObserver) => { self.intersection_observers.remove(&id); }
            Some(TextDecoder) => { self.host_decoders.remove(&id); }
            Some(MutationObserver) => {
                self.page.dom.disconnect_observer(ObserverId(id)); self.observers.remove(&ObserverId(id));
            }
            Some(AbortController | Storage | Location | History | TextEncoder | ComputedStyle) | None => {}
        }
    }
}

pub(crate) fn format_value(cx: &mut JsContext<'_>, value: JsValue) -> JsResult<String> {
    if let Some(symbol) = value.as_sym() {
        let d = cx.vm.atoms.symbol_description(Atom(symbol.0));
        return Ok(format!("Symbol({})",d.as_deref().unwrap_or("")));
    }
    Ok(cx.to_string(value)?.to_string())
}

fn console_line<const LEVEL: u8>(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let line = args.iter().map(|&v| format_value(cx,v)).collect::<JsResult<Vec<_>>>()?.join(" ");
    with_host(cx, |_,host| { host.console(LEVEL,line); Ok(JsValue::UNDEFINED) })
}

pub(crate) fn report_throw(cx: &mut JsContext, value: JsValue) -> JsResult<()> {
    let message = match format_value(cx,value) {
        Ok(s) => s, Err(JsException::Thrown(_)) => "uncaught exception".into(), Err(e) => return Err(e),
    };
    with_host(cx, |_,host| { host.js_errors += 1; host.console(3,message); Ok(()) })
}

impl PageSession {
    pub(crate) fn set_fuel(&mut self, ops: u64) {
        self.host.inline_script_count = 0;
        if let Some(js) = &mut self.js {
            let mut budget = js.budget(); budget.ops_remaining = ops; js.set_budget(budget);
        }
    }
    pub(crate) fn record_ops(&mut self) {
        if let Some(js) = &self.js { self.stats.js_ops = self.stats.js_ops.saturating_add(js.last_ops_used()); }
    }
    pub(crate) fn report_error(&mut self, error: JsException) {
        let Some(js) = &mut self.js else { return };
        if let JsException::Thrown(e) = error {
            let formatted = js.with_context(Some(&mut self.host), |cx| {
                let mark = cx.root_mark(); cx.root(e);
                let result = report_throw(cx,e);
                cx.root_reset(mark); result
            });
            self.record_ops();
            if formatted.is_ok() { return; }
        }
        self.host.discard_mutations();
        self.js.as_mut().unwrap().clear_microtasks();
        self.host.js_errors += 1;
        self.host.console(3, "Script aborted: execution budget exceeded".into());
    }

    /// A microtask checkpoint, then rejection reports; rejection listeners
    /// may queue more microtasks, so it repeats a bounded number of times.
    pub(crate) fn microtasks(&mut self, events: &mut Events) {
        let mut ran = false;
        for _ in 0..8 {
            self.queue_pending_mutations();
            let Some(js) = self.js.as_ref() else { return };
            let (jobs, rejections) = (js.has_pending_microtasks(), js.has_pending_rejections());
            if !jobs && !rejections { break; }
            ran = true;
            if jobs {
                self.set_fuel(self.config.turn_ops_budget);
                let result = self.js.as_mut().unwrap().run_microtasks_bounded(self.config.max_microtasks_per_turn,
                    Some(&mut self.host), report_throw);
                self.record_ops();
                if let Err(e) = result { self.report_error(e); }
            }
            if self.js.as_ref().is_some_and(|js| js.has_pending_rejections()) { self.report_promise_rejections(events); }
        }
        if ran { events.append(&mut self.host.events_out); }
    }
    pub(crate) fn eval_command(&mut self, id: u64, source: &str, events: &mut Events) {
        self.set_fuel(self.config.script_ops_budget);
        let result = if let Some(js) = &mut self.js {
            let result = js.eval_with_host(source,"<console>",&mut self.host);
            self.record_ops();
            result.and_then(|v| {
                let result = self.js.as_mut().unwrap().with_context(Some(&mut self.host), |cx| {
                    let mark = cx.root_mark(); cx.root(v);
                    let result = format_value(cx,v); cx.root_reset(mark); result
                });
                self.record_ops(); result
            })
        } else {
            events.push(RuntimeEvent::Page(PageEvent::EvalResult { id, ok: false, value: "JavaScript disabled".into() }));
            return;
        };
        let (ok,value) = match result {
            Ok(v) => (true,v),
            Err(e) => {
                self.report_error(e);
                let message = self.host.events_out.last().and_then(|e| match e {
                    RuntimeEvent::Page(PageEvent::Console {message,..}) => Some(message.clone()), _ => None,
                }).unwrap_or_else(|| "uncaught exception".into());
                (false,message)
            }
        };
        self.microtasks(events);
        self.after_turn(events);
        events.push(RuntimeEvent::Page(PageEvent::EvalResult {id,ok,value}));
    }
}
