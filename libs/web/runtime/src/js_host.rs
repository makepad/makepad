//! Per-document embedder state and the edges joining the DOM and JS heaps.
use crate::events_js::{EventState, LiveEvent};
use crate::fetch_worker::{FetchPool, ResourceKind};
use crate::interaction::InputState;
use crate::page::{Page, TextMeasureCache};
use crate::scripts::ReadyState;
use crate::session::{Dirty, Events};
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
use makepad_web_net::{diag, Url};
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
    Node, CssStyleDecl, DomTokenList, NamedNodeMap, HtmlCollection, Event, Url, UrlSearchParams, Headers, Response,
    AbortController, AbortSignal, Storage, Location, History, TextEncoder, TextDecoder, MutationObserver, ComputedStyle,
    CanvasContext2d, CanvasGradient, DomStringMap, MediaQueryList, ResizeObserver, WebSocket,
    Blob, FormData, FileReader, Request, PairIterator, EventTargetObj, IntersectionObserver, FontFace, FontFaceSet,
    ConstructedStyleSheet, CustomElementRegistry, CssStyleSheet, CssRuleList, CssStyleRule,
    Xhr, IdleDeadline, DomRectList, DomImplementation, Range, Traversal, StaticRange,
    ReadableStream, ReadableStreamReader, ReadableStreamController, KeyframeEffect,
    WritableStream, WritableStreamWriter, WritableStreamController, FetchLaterResult,
    ReadableStreamBYOBRequest, TransformStream, TransformStreamDefaultController, CompressionStream, DecompressionStream, TextEncoderStream, TextDecoderStream,
    TimeRanges, MediaError, VideoPlaybackQuality, MediaCapabilities,
}
use HostClass::{Node, CssStyleDecl, DomTokenList, NamedNodeMap, HtmlCollection, Event};
const CLASSES: [(HostClass, &str); 65] = {
    use HostClass::*;
    [(Node,"Node"),(CssStyleDecl,"CSSStyleDeclaration"),(DomTokenList,"DOMTokenList"),(NamedNodeMap,"NamedNodeMap"),(HtmlCollection,"HTMLCollection"),(Event,"Event"),
     (Url,"URL"),(UrlSearchParams,"URLSearchParams"),(Headers,"Headers"),(Response,"Response"),
     (AbortController,"AbortController"),(AbortSignal,"AbortSignal"),(Storage,"Storage"),(Location,"Location"),
     (History,"History"),(TextEncoder,"TextEncoder"),(TextDecoder,"TextDecoder"),(MutationObserver,"MutationObserver"),
     (ComputedStyle,"ComputedCSSStyleDeclaration"),(CanvasContext2d,"CanvasRenderingContext2D"),
     (CanvasGradient,"CanvasGradient"),(DomStringMap,"DOMStringMap"),(MediaQueryList,"MediaQueryList"),
     (ResizeObserver,"ResizeObserver"),(WebSocket,"WebSocket"),
     (Blob,"Blob"), (FormData,"FormData"), (FileReader,"FileReader"), (Request,"Request"), (PairIterator,"PairIterator"), (EventTargetObj,"EventTarget"), (IntersectionObserver,"IntersectionObserver"), (FontFace,"FontFace"), (FontFaceSet,"FontFaceSet"),
     (ConstructedStyleSheet,"CSSStyleSheet"), (CustomElementRegistry,"CustomElementRegistry"),
     (CssStyleSheet,"CSSStyleSheet"), (CssRuleList,"CSSRuleList"), (CssStyleRule,"CSSStyleRule"), (Xhr,"XMLHttpRequest"),
     (IdleDeadline,"IdleDeadline"), (DomRectList,"DOMRectList"),(DomImplementation,"DOMImplementation"),(Range,"Range"),(Traversal,"TreeWalker"),(StaticRange,"StaticRange"),
     (ReadableStream,"ReadableStream"),(ReadableStreamReader,"ReadableStreamDefaultReader"),(ReadableStreamController,"ReadableStreamDefaultController"),(KeyframeEffect,"KeyframeEffect"),
     (WritableStream,"WritableStream"),(WritableStreamWriter,"WritableStreamDefaultWriter"),(WritableStreamController,"WritableStreamDefaultController"),(FetchLaterResult,"FetchLaterResult"),
     (ReadableStreamBYOBRequest,"ReadableStreamBYOBRequest"),(TransformStream,"TransformStream"),(TransformStreamDefaultController,"TransformStreamDefaultController"),(CompressionStream,"CompressionStream"),(DecompressionStream,"DecompressionStream"),(TextEncoderStream,"TextEncoderStream"),(TextDecoderStream,"TextDecoderStream"),
     (TimeRanges,"TimeRanges"),(MediaError,"MediaError"),(VideoPlaybackQuality,"VideoPlaybackQuality"),(MediaCapabilities,"MediaCapabilities")]
};

pub(crate) enum HostAction {
    Resource(ResourceKind, Url), RunDynamicScript(crate::scripts::ScriptOptions), JsFetch(PendingFetchJob),
    ModuleFetch { url_id: u64, url: Url, credentials: makepad_web_net::CredentialsMode, blocks_load: bool, blob: Option<crate::blob_js::BlobData> },
    ModuleAdvance, ModuleDeferContinue,
    FrameNavigate(NodeId), FrameNavigateUrl(NodeId, Url), FrameLoadRelease, WindowStop,
    PushState(Url, Option<String>), ReplaceState(Url, Option<String>), HistoryGo(isize),
    LocationNavigate { url: Url, replace: bool, user_activated: bool }, LocationHash(Url, Url, bool), LocationReload,
}

#[derive(Clone, Copy)]
pub(crate) struct Intrinsics {
    pub exception_name: Atom, pub exception_message: Atom, pub event_trusted: ObjId,
    pub map_set: ObjId, pub set_add: ObjId,
    pub promise_then: ObjId, pub promise_all: ObjId, pub char_code_at: ObjId,
    pub promise_with_resolvers: ObjId, pub json_parse: ObjId, pub json_stringify: ObjId,
    pub queue_microtask: ObjId, pub deliver_mutations: ObjId, pub dataset_handler: ObjId, pub style_handler: ObjId,
    pub computed_style_handler: ObjId,
    pub tokenlist_handler: ObjId, pub namednodemap_handler: ObjId, pub collection_handler: ObjId,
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
    pub timezone: Option<String>,
    pub(crate) navigator_obj: Option<ObjId>,
    pub(crate) nav_slots: Vec<JsValue>,
    pub(crate) screen_orientation: Option<ObjId>,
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
    pub paint_cache: crate::scroll_fast::PaintCache,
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
    pub observers: BTreeMap<ObserverId,Observer>, pub mutations_queued: bool, pub transient_mutations_pending: bool, pub transient_nodes: HashSet<NodeId>,
    pub pending_fetches: HashMap<FetchId,PendingJsFetch>, pub host_aborts: HashMap<u64,AbortState>,
    pub host_headers: HashMap<u64,crate::fetch_js::HeaderData>, pub host_responses: HashMap<u64,ResponseData>,
    pub transforms: HashMap<u64,crate::transform_stream_js::TransformState>,
    pub host_streams: HashMap<u64,crate::streams_js::StreamState>,
    pub host_stream_readers: HashMap<u64,crate::streams_js::ReaderState>, pub writable_streams: crate::writable_stream_js::WritableStreams,
    pub host_urls: HashMap<u64,Url>, pub host_params: HashMap<u64,UrlSearchParams>, pub host_decoders: HashMap<u64,Decoder>,
    pub local_storage: Arc<OriginStorage>, pub session_storage: Arc<OriginStorage>,
    pub opaque_storage: [BTreeMap<String,String>;2], pub history_snapshot: HistorySnapshot,
    pub protos: HashMap<&'static str, ObjId>,
    pub node_to_obj: HashMap<NodeId, ObjId>,
    style_to_obj: HashMap<NodeId, ObjId>,
    pub(crate) classlist_to_obj: HashMap<NodeId, ObjId>,
    pub(crate) namednodemap_to_obj: HashMap<NodeId, ObjId>,
    pub(crate) children_to_obj: HashMap<NodeId, ObjId>,
    pub(crate) child_nodes_to_obj: HashMap<NodeId, ObjId>,
    pub(crate) cached_collections: HashMap<(NodeId, u8), ObjId>,
    pub(crate) collections: HashMap<u64, crate::collections_js::LiveCollection>,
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
    pub blob_urls: HashMap<String, crate::blob_js::BlobData>,
    pub resize_pending: bool,
    pub resize_observers: BTreeMap<u64, crate::observers_js::ResizeObserverState>,
    pub detached_roots: HashSet<NodeId>,
    marked_detached_roots: HashSet<NodeId>,
    /// Mutation observers by observed node, rebuilt at the start of each GC mark so a
    /// marked node finds its observers in O(1) (observers change only between GCs).
    pub(crate) observer_by_target: HashMap<NodeId, Vec<ObserverId>>,
    pub events: EventState,
    pub live_events: HashMap<u64, LiveEvent>,
    pub event_dispatch_depth: usize,
    pub current_script: Option<(NodeId, NodeId)>,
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
    pub frames: crate::frames::FrameRegistry,
    pub media: crate::media_js::MediaState,
    pub web_anim: crate::web_anim_js::WebAnimState, pub media_playback: crate::html_media::MediaPlaybackHost,
    pub gpu3d: crate::gpu_bridge::Gpu3d,
    pub(crate) sub: crate::platform_subsystems::PlatformSubsystems,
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
            let f = vm.new_native_fn(&format!("{} {name}", if getter { "get" } else { "set" }), if getter { 0 } else { 1 }, cb, false);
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
        let media_playback = crate::html_media::MediaPlaybackHost::new(&config);
        Self { timezone: None, navigator_obj: None, nav_slots: Vec::new(), screen_orientation: None,
            page, config, worker, viewport, dpi: 1.0, dark_mode: false, engine: StyleEngine::new(),
            base_styles: Default::default(), has_rendered_once: false, animations: Default::default(),
            smooth_scrolls: Default::default(),
            styles: Styles::default(), owners: HashMap::new(), paint_tree: PaintableTree::default(), paint_cache: Default::default(),
            dirty: Dirty { hints: true, ..Default::default() }, text_cache: Default::default(), input: Default::default(),
            title: String::new(), clock: PageClock::new(), classes: [HostClassId(0);CLASSES.len()], sheet_to_obj: HashMap::new(), intrinsics: None, location: None,
            raf_queue: Default::default(), raf_running: Default::default(), observers: Default::default(), mutations_queued: false, transient_mutations_pending: false, transient_nodes: HashSet::new(),
            pending_fetches: Default::default(), host_aborts: Default::default(), host_responses: Default::default(),
            transforms: Default::default(), host_streams: Default::default(), host_stream_readers: Default::default(), writable_streams: Default::default(),
            host_headers: Default::default(), host_urls: Default::default(), host_params: Default::default(), host_decoders: Default::default(),
            local_storage, session_storage, opaque_storage: Default::default(), history_snapshot: Default::default(), protos: HashMap::new(),
            host_blobs: Default::default(), host_form_data: Default::default(), host_readers: Default::default(),
            xhrs: Default::default(), host_requests: Default::default(),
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
            media_queries: Default::default(), resize_observers: Default::default(), websockets: Default::default(), resize_pending: false, node_to_obj: HashMap::new(), style_to_obj: HashMap::new(), classlist_to_obj: HashMap::new(), namednodemap_to_obj: HashMap::new(), children_to_obj: HashMap::new(), child_nodes_to_obj: HashMap::new(), cached_collections: HashMap::new(), collections: HashMap::new(),
            detached_roots: HashSet::new(), marked_detached_roots: HashSet::new(), observer_by_target: HashMap::new(), events: Default::default(),
            live_events: HashMap::new(), event_dispatch_depth: 0, current_script: None, inline_scripts: Vec::new(), inline_script_count: 0, pinned_nodes: vec![], ready_state: ReadyState::Loading,
            timers: Default::default(), actions: vec![], events_out: vec![], js_errors: 0, next_id: 0,
            shadow: Default::default(), custom_elements: Default::default(), frames: Default::default(), media: Default::default(), web_anim: Default::default(), media_playback, gpu3d: Default::default(), sub: Default::default() }
    }

    /// A host class registered at realm setup outside `CLASSES`, for `platform_subsystems.rs`.
    pub(crate) fn register_dynamic_class(vm: &mut Vm, name: &'static str) -> HostClassId {
        vm.host_classes.push(HostClassDef { name: name.into() }); HostClassId(vm.host_classes.len() as u32 - 1)
    }

    pub fn install_realm(&mut self, stress: bool) -> Option<JsRuntime> {
        if !self.config.enable_js { return None; }
        let mut js = JsRuntime::with_budget(JsBudget { ops_remaining: self.config.script_ops_budget,
            max_heap_bytes: self.config.max_js_heap_bytes, max_call_depth: self.config.max_call_depth, ..Default::default() });
        let clock = self.clock.clone();
        js.set_module_hooks(Some(crate::modules_js::module_hooks()));
        js.set_typed_import_hook(Some(crate::modules_js::typed_dynamic_import));
        js.set_clock_hook(Some(Box::new(move || clock.date_now())));
        let safari = self.config.wire_profile == crate::WireProfile::SafariMacOs;
        js.set_safari_compat(safari);
        if let Some(tz) = &self.timezone { js.set_timezone_iana(tz); }
        for (class,name) in CLASSES {
            self.classes[class as usize] = js.register_host_class(HostClassDef { name: name.into() });
        }
        js.with_context(Some(self), |cx| with_host(cx, |vm, host| {
            let global = vm.global;
            if safari {
                if let Some(error) = own(vm, global, "Error").as_obj() {
                    let key = vm.atoms.intern("captureStackTrace");
                    vm.delete_own(error, key);
                }
            }
            for (name, parent) in [("EventTarget",""), ("Window","EventTarget"), ("Node","EventTarget"), ("Document","Node"),
                ("Element","Node"), ("HTMLElement","Element"), ("CharacterData","Node"), ("Text","CharacterData"), ("Comment","CharacterData"), ("DocumentFragment","Node"),
                ("ProcessingInstruction","CharacterData"),("CDATASection","Text"),("DocumentType","Node"),("XMLDocument","Document"),
                ("Attr","Node"),("DOMImplementation",""),("AbstractRange",""),("Range","AbstractRange"),("StaticRange","AbstractRange"),("Selection",""),("TreeWalker",""),("NodeIterator",""),
                ("CSSStyleDeclaration",""), ("DOMTokenList",""), ("Event",""), ("CustomEvent","Event"), ("UIEvent","Event"), ("MouseEvent","UIEvent"),
                ("KeyboardEvent","UIEvent"), ("InputEvent","UIEvent"),("URL",""),("URLSearchParams",""),("Storage",""),("Location",""),("History",""),
                ("TextEncoder",""),("TextDecoder",""),("Headers",""),("Response",""),("AbortController",""),("AbortSignal","EventTarget"),
                ("DOMException",""),("MutationObserver",""),("MutationRecord",""),("ComputedCSSStyleDeclaration","CSSStyleDeclaration"),
                ("HTMLScriptElement","HTMLElement"),("HTMLCanvasElement","HTMLElement"),("HTMLIFrameElement","HTMLElement"),("CanvasRenderingContext2D",""),("CanvasGradient",""),("ImageData",""),
                ("DOMStringMap",""),("DOMRectList",""),("IdleDeadline",""),("MediaQueryList","EventTarget"),("ResizeObserver",""),("PointerEvent","MouseEvent"),
                ("WebSocket","EventTarget"),("MessageEvent","Event"),("CloseEvent","Event"),
                ("TransitionEvent","Event"),("AnimationEvent","Event"), ("Blob",""), ("File","Blob"), ("FormData",""),
                ("ProgressEvent","Event"), ("XMLHttpRequestEventTarget","EventTarget"),
                ("XMLHttpRequest","XMLHttpRequestEventTarget"), ("XMLHttpRequestUpload","XMLHttpRequestEventTarget"),
                ("Request",""), ("FileReader","EventTarget"), ("IntersectionObserver",""), ("FontFace",""), ("FontFaceSet","EventTarget"),
                ("ShadowRoot","DocumentFragment"), ("HTMLSlotElement","HTMLElement"), ("DOMParser",""), ("XMLSerializer",""),
                ("CSSStyleSheet",""), ("CSSRuleList",""), ("CSSStyleRule",""), ("HTMLStyleElement","HTMLElement"),
                ("CustomElementRegistry",""), ("PromiseRejectionEvent","Event"), ("ErrorEvent","Event"),
                ("ReadableStream",""), ("ReadableStreamDefaultReader",""), ("ReadableStreamBYOBReader",""), ("ReadableStreamDefaultController",""), ("WritableStream",""), ("WritableStreamDefaultWriter",""), ("WritableStreamDefaultController",""), ("FetchLaterResult",""),
                ("ReadableByteStreamController",""), ("ReadableStreamBYOBRequest",""), ("TransformStream",""), ("TransformStreamDefaultController",""), ("CompressionStream",""), ("DecompressionStream",""), ("TextEncoderStream",""), ("TextDecoderStream",""),
                ("Animation","EventTarget"), ("CSSAnimation","Animation"), ("CSSTransition","Animation"), ("KeyframeEffect",""), ("DocumentTimeline",""), ("AnimationPlaybackEvent","Event"), ("Performance","EventTarget"), ("MediaSource","EventTarget"), ("SourceBuffer","EventTarget"), ("SourceBufferList","EventTarget"), ("TimeRanges",""), ("MediaError",""), ("VideoPlaybackQuality",""), ("MediaCapabilities","")].into_iter()
                .chain(crate::events_extra::EXTRA_EVENT_INTERFACES.iter().copied())
                .chain(crate::html_interfaces::ELEMENT_INTERFACES.iter().copied()) {
                if safari && name == "IdleDeadline" { continue; }
                let base = host.protos.get(parent).copied().unwrap_or(vm.realm.object_proto);
                let base = if name == "DOMException" { vm.realm.error_protos[0] } else { base };
                let proto = vm.alloc_object(Some(base), ObjectKind::Ordinary);
                host.protos.insert(name, proto);
                let cb = crate::dom_bindings::constructor(name).or_else(||crate::ranges::constructor(name)).or_else(|| crate::events_js::constructor(name)).or_else(|| crate::web_apis::constructor(name))
                    .or_else(|| crate::dom_extra_js::constructor(name)).or_else(|| crate::shadow_js::constructor(name))
                    .or_else(|| crate::custom_elements_js::constructor(name))
                    .or_else(|| crate::fetch_js::constructor(name)).or_else(|| crate::streams_js::constructor(name)).or_else(|| crate::writable_stream_js::constructor(name)).or_else(|| crate::observers_js::constructor(name))
                    .or_else(|| crate::transform_stream_js::constructor(name)).or_else(|| crate::compression_stream_js::constructor(name))
                    .or_else(|| crate::fonts_js::constructor(name))
                    .or_else(|| crate::web_anim_js::constructor(name))
                    .or_else(|| crate::xhr_js::constructor(name))
                    .or_else(|| crate::blob_js::constructor(name)).or_else(|| crate::ws_js::constructor(name)).or_else(|| crate::mse_js::constructor(name)).unwrap_or(illegal);
                let ctor = vm.new_native_fn(name, 1, cb, true);
                vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
                if let Some(&parent_proto) = host.protos.get(parent) {
                    let parent_ctor = own(vm, parent_proto, "constructor").as_obj();
                    vm.set_object_proto(ctor, parent_ctor);
                }
                let tag = vm.new_string(name);
                vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
                vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
                let key = vm.atoms.intern(name);
                vm.define_value(global, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
            }
            host.protos.insert("PairIterator",vm.alloc_object(Some(vm.realm.iterator_proto),ObjectKind::Ordinary));
            let tag = vm.new_string("DOMStringMap");
            vm.define_value(host.protos["DOMStringMap"],Atom::SYM_TO_STRING_TAG,tag,PropFlags(PropFlags::CONFIGURABLE));
            vm.set_object_proto(global, Some(host.protos["Window"]));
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
                promise_all: own(vm,vm.realm.promise_ctor,"all").as_obj().unwrap(),
                promise_then: own(vm,vm.realm.promise_proto,"then").as_obj().unwrap(),
                char_code_at: own(vm,vm.realm.string_proto,"charCodeAt").as_obj().unwrap(),
                promise_with_resolvers: own(vm,vm.realm.promise_ctor,"withResolvers").as_obj().unwrap(),
                json_parse: own(vm,json,"parse").as_obj().unwrap(), json_stringify: own(vm,json,"stringify").as_obj().unwrap(),
                queue_microtask: own(vm,global,"queueMicrotask").as_obj().unwrap(),
                dataset_handler: crate::elem_bindings::build_dataset_handler(vm),
                style_handler: crate::dom_extra_js::build_style_handler(vm),
                computed_style_handler: crate::cssom_extra::build_computed_style_handler(vm),
                tokenlist_handler: crate::html_interfaces::build_token_list_handler(vm),
                namednodemap_handler: crate::attributes::build_named_node_map_handler(vm),
                collection_handler: crate::collections_js::build_collection_handler(vm),
                deliver_mutations: vm.new_native_fn("deliverMutations",0,crate::observers_js::deliver,false),
            });
            crate::html_interfaces::install(vm, host);
            crate::attributes::install_named_node_map(vm, host);
            crate::dom_exception::install(vm,host);
            crate::web_apis::install(vm,host);
            crate::fetch_js::install(vm,host);
            crate::streams_js::install(vm,host); crate::writable_stream_js::install(vm,host);
            crate::transform_stream_js::install(vm,host);
            crate::blob_js::install(vm,host);
            crate::xhr_js::install(vm,host);
            crate::fonts_js::install(vm,host);
            crate::platform_js::install(vm,host);
            crate::observers_js::install(vm,host);
            crate::cssom_js::install(vm,host);
            crate::cssom_extra::install(vm,host);
            crate::cssom_view_js::install(vm,host);
            crate::media_js::install(vm,host);
            crate::web_anim_js::install(vm,host);
            crate::dom_extra_js::install(vm,host);
            crate::shadow_js::install(vm,host);
            crate::custom_elements_js::install(vm,host);
            crate::mse_js::install(vm, host); crate::html_media::install(vm, host); crate::media_youtube_apis::install(vm, host);
            let console = vm.new_object();
            let tag = vm.new_string("console");
            vm.define_value(console, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
            method(vm,console,"log",0,console_line::<1>);
            method(vm,console,"info",0,console_line::<1>);
            method(vm,console,"debug",0,console_line::<0>);
            method(vm,console,"warn",0,console_line::<2>);
            method(vm,console,"error",0,console_line::<3>);
            field(vm, global, "console", JsValue::from_obj(console));
            Ok(())
        })).expect("install document realm");
        js.with_context(Some(self), crate::frames::install).expect("install frames");
        js.with_context(Some(self), crate::gpu_bridge::install).expect("install 3D graphics");
        js.with_context(Some(self), |cx| with_host(cx, |vm, h| { crate::platform_subsystems::PlatformSubsystems::install(vm, h); Ok(()) }))
            .expect("install platform subsystems");
        js.with_context(Some(self), crate::webcodecs_js::install).expect("install WebCodecs");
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
            NodeData::Comment(_) => "Comment",
            // An upgraded custom element's wrapper keeps its class's prototype.
            NodeData::Element(e) if e.ns == Namespace::Html && e.custom_defined => {
                let proto = self.custom_elements.by_name.get(&e.tag).map_or(self.protos["HTMLElement"], |d| d.proto);
                return self.wrap_with(vm, n, Node, proto);
            }
            NodeData::Element(e) => crate::html_interfaces::element_proto_name(self, n, e),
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
    pub fn unwrap_proxy_target(&self, vm: &Vm, value: JsValue, class: HostClass) -> JsValue {
        if let Some(obj) = value.as_obj() {
            if let ObjectKind::Proxy { target: Some(t), handler: Some(h), .. } = vm.heap.obj(obj).kind {
                let matches = self.intrinsics.is_some_and(|i| {
                    ((class == CssStyleDecl || class == HostClass::CssStyleRule) && i.style_handler == h)
                        || (class == HostClass::ComputedStyle && i.computed_style_handler == h)
                        || (class == DomTokenList && i.tokenlist_handler == h)
                        || (class == NamedNodeMap && i.namednodemap_handler == h)
                        || (class == HtmlCollection && i.collection_handler == h)
                }) || (class == HostClass::EventTargetObj && self.media_playback.is_sblist_handler(h));
                if matches { return JsValue::from_obj(t); }
            }
        }
        value
    }
    pub fn try_id(&self, vm: &Vm, value: JsValue, class: HostClass) -> Option<u64> {
        let value = self.unwrap_proxy_target(vm, value, class);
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
        event.time_stamp = self.clock.coarsened_now();
        event.is_mouse = crate::events_extra::is_mouse_event_class(kind);
        self.live_events.insert(id, event);
        let obj = vm.alloc_object(Some(self.protos[kind]), ObjectKind::Host {
            class_id: self.classes[Event as usize], data_id: id, internal: vec![],
        });
        let key = vm.atoms.intern("isTrusted");
        vm.define_accessor(obj,key,self.intrinsics.unwrap().event_trusted,true,PropFlags(PropFlags::ENUMERABLE));
        (id, JsValue::from_obj(obj))
    }

    pub(crate) fn active_doc_url(&self) -> &Url {
        self.frames.active_frame.and_then(|f| self.frames.by_iframe.get(&f).map(|s| &s.url)).unwrap_or(&self.page.url)
    }
    pub fn console(&mut self, level: u8, message: String) {
        if level >= 2 && diag::diag_enabled() {
            diag::emit(format_args!("js-console kind=runtime level={level} doc={} msg={}", diag::sanitize_url(self.active_doc_url()), diag::sanitize_diag_text(&message, 180)));
        }
        self.console_event(level, message);
    }
    fn console_from_js(&mut self, level: u8, args: usize, message: String) {
        if level >= 2 && diag::diag_enabled() {
            let kind = if level == 2 { "console.warn" } else { "console.error" };
            diag::emit(format_args!("js-console kind={kind} level={level} doc={} args={args} len={}", diag::sanitize_url(self.active_doc_url()), message.len()));
        }
        self.console_event(level, message);
    }
    fn console_exception(&mut self, message: String, diagnostic: Option<String>) {
        if let Some(err) = diagnostic {
            diag::emit(format_args!("js-console kind=uncaught-exception level=3 doc={} err={err}", diag::sanitize_url(self.active_doc_url())));
        }
        self.console_event(3, message);
    }
    fn console_event(&mut self, level: u8, message: String) {
        self.events_out.push(RuntimeEvent::Page(PageEvent::Console { level, message }));
    }

    fn pinned_roots(&self) -> HashSet<NodeId> {
        let mut roots = HashSet::new();
        let mut pin = |n| { roots.insert(arena_root(&self.page.dom,n)); };
        if let Some(parser) = &self.page.parser { parser.visit_retained_nodes(&mut pin); }
        for n in self.current_script.iter().map(|&(_, s)| s).chain(self.inline_scripts.iter().copied()).chain(self.pinned_nodes.iter().copied()).chain(self.page.blocking_script.iter().copied())
            .chain(self.page.written_scripts.iter().map(|script| script.node))
            .chain(self.page.pending_script_errors.iter().copied()).chain(self.page.async_scripts.values().copied())
            .chain(self.page.defer_queue.iter().chain(&self.page.ordered_scripts).map(|item| *item.node())) { pin(n); }
        self.modules.pin_nodes(&mut pin);
        self.shadow.pin_nodes(&mut pin);
        self.custom_elements.pin_nodes(&mut pin);
        self.frames.pin_roots(&mut pin);
        self.media.pin_nodes(&mut pin); self.media_playback.pin_nodes(&mut pin);
        for ev in self.live_events.values() {
            for step in &ev.path { pin(step.node); pin(step.target); }
        }
        for action in &self.actions {
            match action {
                HostAction::RunDynamicScript(script) => pin(script.node),
                HostAction::FrameNavigate(iframe) => pin(*iframe),
                _ => {}
            }
        }
        roots
    }

    pub fn reap_detached_dom(&mut self) {
        if self.event_dispatch_depth != 0 { return; }
        self.reap_detached_dom_force();
    }

    pub fn reap_detached_dom_force(&mut self) {
        if self.detached_roots.is_empty() || !self.page.dom.observers_with_records().is_empty() || self.transient_mutations_pending { return; }
        let mut pins = self.pinned_roots();
        for n in self.ranges.values().flat_map(|r|[r.start.node,r.end.node])
            .chain(self.traversals.values().flat_map(|w|w.nodes()))
            .chain(self.collections.values().map(|c| c.root)){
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
                || self.classlist_to_obj.contains_key(n) || self.namednodemap_to_obj.contains_key(n)
                || self.children_to_obj.contains_key(n) || self.child_nodes_to_obj.contains_key(n) || self.dataset_to_obj.contains_key(n)
                || self.canvas_ctx_to_obj.contains_key(n)) { self.detached_roots.insert(n); continue; }
            freed.extend(nodes);
            dom.free_subtree(n);
        }
        if freed.is_empty() { return; }
        self.documents.prune(&freed);
        self.frames.prune(&freed);
        self.media.prune(&freed); self.media_playback.prune(&freed, &mut self.events_out, &mut self.page.pictures.videos);
        self.events.detached_frame_docs.retain(|n| !freed.contains(n));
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
        self.web_anim.prune_nodes(&freed);
        self.page.non_force_async.retain(|n| !freed.contains(n));
        self.input.forget(&freed);
        self.transient_nodes.retain(|n| !freed.contains(n));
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
        for table in [&self.node_to_obj, &self.style_to_obj, &self.classlist_to_obj, &self.namednodemap_to_obj, &self.children_to_obj, &self.child_nodes_to_obj, &self.canvas_ctx_to_obj, &self.dataset_to_obj] {
            if let Some(&obj) = table.get(&node) { tracer.mark_obj(obj); }
        }
        for slot in 0..4u8 {
            if let Some(&obj) = self.cached_collections.get(&(node, slot)) { tracer.mark_obj(obj); }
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
        for obs in self.observer_by_target.get(&node).into_iter().flatten().filter_map(|id| self.observers.get(id)) {
            obs.trace(tracer);
        }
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
        self.media_playback.close_all(&mut self.events_out, &mut self.page.pictures.videos);
        self.sub.shutdown();
    }
}

/// The typical ancestor-walk length that sizes the GC's choice between a document
/// DFS and per-node walks.
const ANCESTOR_WALK_DEPTH: usize = 16;

/// The root reached through parents, shadow hosts and template hosts.
pub(crate) fn arena_root(dom: &Dom, n: NodeId) -> NodeId {
    dom.host_including_root(n)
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
    fn host_extension_mut(&mut self, t: std::any::TypeId) -> Option<&mut dyn std::any::Any> { self.gpu3d.extension(t) }
    fn mark_host_roots(&mut self, tr: &mut GcTracer<'_>) {
        self.marked_detached_roots.clear();
        // One DFS when the tree changed since the last GC, then O(1) per node below; with
        // few wrapped nodes in a big tree their ancestor walks (the fallback) cost less.
        let doc = self.page.doc;
        let wrapped = self.node_to_obj.len() + self.shadow.shadow_adopted.len();
        if wrapped.saturating_mul(ANCESTOR_WALK_DEPTH) >= self.page.dom.node_count() {
            self.page.dom.refresh_in_document_cache(doc);
        }
        self.observer_by_target.clear();
        for (&id, obs) in &self.observers {
            for &n in &obs.targets { self.observer_by_target.entry(n).or_default().push(id); }
        }
        for &proto in self.protos.values() { tr.mark_obj(proto); }
        for obj in [self.navigator_obj, self.screen_orientation].into_iter().flatten() { tr.mark_obj(obj); }
        for &v in &self.nav_slots { tr.mark_value(v); }
        self.timers.trace(tr);
        if let Some(location) = self.location { tr.mark_obj(location); }
        if let Some(i) = self.intrinsics {
            tr.mark_atom(i.exception_name); tr.mark_atom(i.exception_message);
            for f in [i.promise_all,i.promise_then,i.char_code_at,i.event_trusted,i.promise_with_resolvers,i.json_parse,i.json_stringify,i.queue_microtask,i.deliver_mutations,i.dataset_handler,
                i.style_handler,i.computed_style_handler,i.tokenlist_handler,i.namednodemap_handler,i.collection_handler,i.map_set,i.set_add] { tr.mark_obj(f); }
        }
        for &(_,f) in self.raf_queue.iter().chain(&self.raf_running) { tr.mark_obj(f); }
        for f in self.pending_fetches.values() { f.trace(tr); }
        let pending = self.page.dom.observers_with_records();
        for (id,obs) in &self.observers {
            if self.transient_mutations_pending || pending.contains(id) || !obs.extra_records.is_empty() || obs.targets.iter().any(|&n| self.page.dom.is_in_document(doc,n)) { obs.trace(tr); }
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
        self.frames.trace(tr);
        self.media.trace(tr); self.media_playback.trace(tr);
        self.web_anim.trace(tr); self.writable_streams.trace_all_pipes(tr); self.gpu3d.mark_roots(tr); self.sub.mark_roots(tr);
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
            if self.page.dom.is_in_document(doc,n) { self.mark_node(tr,n); }
        }
        for n in self.page.dom.nodes_with_listeners() {
            if self.page.dom.is_in_document(doc,n) { self.mark_node(tr,n); }
        }
        for &n in self.shadow.shadow_adopted.keys() {
            if self.page.dom.is_in_document(doc,n) { self.mark_node(tr,n); }
        }
        for root in pins {
            if root != self.page.doc && self.marked_detached_roots.insert(root) {
                for n in component(&self.page.dom,root) { self.mark_node(tr,n); }
            }
        }
    }

    fn trace_host_object(&mut self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        use HostClass::*;
        if self.sub.owns_class(class) { return self.sub.trace_object(class, id, tr); }
        if self.host_class(class).is_none() { return self.gpu3d.trace_object(class, id, tr); }
        match self.host_class(class) {
            Some(DomImplementation | StaticRange) => {},
            Some(Traversal) => if let Some(w)=self.traversals.get(&id){for n in w.nodes().collect::<Vec<_>>(){self.trace_component(tr,n);}},
            Some(Range) => if let Some(range) = self.ranges.get(&id) {
                for p in [range.start,range.end] { self.trace_component(tr,p.node); }
            },
            Some(Event) => if let Some(event) = self.live_events.get(&id) { event.trace(self,tr); },
            Some(AbortSignal) => {
                if let Some(s) = self.host_aborts.get(&id) { s.trace(tr); }
                if let Some(list) = self.host_event_targets.get(&id) { for entry in list { tr.mark_obj(entry.callback); } }
            }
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
            Some(Response) => if let Some(r) = self.host_responses.get(&id) { r.trace(tr); },
            Some(TransformStreamDefaultController) => if let Some(s) = self.transforms.get(&id) { s.trace(tr); },
            Some(ReadableStreamBYOBRequest | TransformStream | CompressionStream | DecompressionStream | TextEncoderStream | TextDecoderStream) => {},
            Some(ReadableStream | ReadableStreamController) => if let Some(s) = self.host_streams.get(&id) { s.trace(tr); },
            Some(ReadableStreamReader) => if let Some(r) = self.host_stream_readers.get(&id) { r.trace(tr); },
            Some(WritableStream | WritableStreamController) => self.writable_streams.trace_stream(id, tr),
            Some(WritableStreamWriter) => self.writable_streams.trace_writer(id, tr),
            Some(FetchLaterResult) => {},
            Some(PairIterator) => if let Some(i) = self.host_iters.get(&id) { i.trace(tr); },
            Some(IntersectionObserver) => if let Some(o) = self.intersection_observers.get(&id) {
                o.trace(tr);
                for n in o.root.iter().chain(&o.targets).copied().chain(o.pending_entries.iter().map(|r|r.target)) { self.mark_node(tr,n); }
            },
            Some(FormData) => if let Some(fd) = self.host_form_data.get(&id) { fd.trace(tr); },
            Some(KeyframeEffect) => if let Some(n) = self.web_anim.effect_target(id) { self.trace_component(tr, n); },
            Some(Blob | CanvasGradient | ConstructedStyleSheet | CustomElementRegistry | CssStyleSheet | CssRuleList | CssStyleRule | IdleDeadline | DomRectList | TimeRanges | MediaError | VideoPlaybackQuality | MediaCapabilities) => {},
            Some(Node | CssStyleDecl | DomTokenList | NamedNodeMap | DomStringMap | CanvasContext2d) => {
                let n = NodeId(NonZeroU32::new(id as u32).expect("node wrapper"));
                self.trace_component(tr,n);
            }
            Some(HtmlCollection) => if let Some(col) = self.collections.get(&id).cloned() {
                self.trace_component(tr, col.root);
            },
            Some(Url | UrlSearchParams | Headers | AbortController | Storage | Location | History |
                TextEncoder | TextDecoder | MutationObserver | ComputedStyle) | None => {}
        }
    }

    fn finalize_host_object(&mut self, class: HostClassId, id: u64) {
        use HostClass::*;
        let node = || NodeId(NonZeroU32::new(id as u32).expect("node wrapper"));
        if self.sub.owns_class(class) { return self.sub.finalize_object(class, id); }
        if self.host_class(class).is_none() { return self.gpu3d.finalize_object(class, id); }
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
            Some(NamedNodeMap) => { self.namednodemap_to_obj.remove(&node()); }
            Some(HtmlCollection) => {
                if let Some(col) = self.collections.remove(&id) {
                    match col.kind {
                        crate::collections_js::LiveCollectionKind::Children => { self.children_to_obj.remove(&col.root); }
                        crate::collections_js::LiveCollectionKind::ChildNodes => { self.child_nodes_to_obj.remove(&col.root); }
                        other => if let Some(slot) = other.cache_slot() { self.cached_collections.remove(&(col.root, slot)); }
                    }
                }
            }
            Some(DomImplementation | StaticRange) => {},
            Some(Traversal) => {self.traversals.remove(&id);}
            Some(Range) => {self.ranges.remove(&id);}
            Some(Event) => { self.live_events.remove(&id); }
            Some(AbortSignal) => { self.host_aborts.remove(&id); self.host_event_targets.remove(&id); }
            Some(Response) => { self.host_responses.remove(&id); }
            Some(TransformStreamDefaultController) => { self.transforms.remove(&id); }
            Some(ReadableStreamBYOBRequest | TransformStream | CompressionStream | DecompressionStream | TextEncoderStream | TextDecoderStream) => {},
            Some(ReadableStream) => { self.host_streams.remove(&id); }
            Some(ReadableStreamReader) => { self.host_stream_readers.remove(&id); }
            Some(WritableStream) => { self.writable_streams.remove_stream(id); }
            Some(WritableStreamWriter) => { self.writable_streams.remove_writer(id); }
            Some(ReadableStreamController | WritableStreamController | FetchLaterResult) => {}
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
            Some(EventTargetObj) => { self.host_event_targets.remove(&id); self.events.target_owner_frame.remove(&id); self.web_anim.finalize_target(id); self.media_playback.finalize_target(id); }
            Some(TimeRanges) => { self.media_playback.time_ranges.remove(&id); } Some(MediaError) => { self.media_playback.media_errors.remove(&id); } Some(VideoPlaybackQuality) => { self.media_playback.playback_qualities.remove(&id); } Some(MediaCapabilities) => {}
            Some(KeyframeEffect) => { self.web_anim.finalize_effect(id); }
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
    with_host(cx, |_,host| { host.console_from_js(LEVEL,args.len(),line); Ok(JsValue::UNDEFINED) })
}

pub(crate) fn report_throw(cx: &mut JsContext, value: JsValue) -> JsResult<()> {
    let diagnostic = if diag::diag_enabled() { Some(with_host(cx, |vm, h| Ok(crate::session_ext::format_diag_exception(vm, h, value)))?) } else { None };
    let message = match format_value(cx,value) {
        Ok(s) => s, Err(JsException::Thrown(_)) => "uncaught exception".into(), Err(e) => return Err(e),
    };
    with_host(cx, |_,host| { host.js_errors += 1; host.console_exception(message, diagnostic); Ok(()) })
}
