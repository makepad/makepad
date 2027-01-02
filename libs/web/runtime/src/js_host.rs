#![forbid(unsafe_code)]
//! Per-document embedder state and the edges joining the DOM and JS heaps.
use crate::events_js::{EventState, LiveEvent};
use crate::fetch_worker::{FetchPool, ResourceKind};
use crate::frames::FrameTask;
use crate::interaction::InputState;
use crate::page::{Page, TextMeasureCache};
use crate::scripts::ReadyState;
use crate::session::{Dirty, Events, FrameChange};
use crate::style_inval::{AttrInvalidator, PseudoFilters};
use crate::timers::{PageClock, TimerQueue};
use crate::tree_build::Styles;
use crate::{RuntimeConfig, RuntimeEvent};
use makepad_js::bytecode::{ExecutionState, JsMemoryUsage, VmBudget};
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassId, HostTraceHook, JsBudget, JsContext,
    JsException, JsRuntime, JsValue, NativeCallback, ObjId, PropFlags};
use makepad_web_css::StyleEngine;
use makepad_web_css::{FastMap, FastSet};
use makepad_web_dom::{Dom, Namespace, NodeData, NodeId};
use makepad_web_layout::{LayoutNodeId, PaintableTree};
use makepad_web_net::{diag, Url};
use makepad_web_paint::{build_display_list_windowed, PaintIndex, WindowedDisplayList};
use makepad_web_types::{DisplayItem, DisplayList, PageEvent, Size};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use crate::OriginStorage;
use crate::fetch_js::{AbortState, PendingFetchJob, PendingJsFetch, ResponseData};
use crate::fetch_worker::FetchId;
use crate::observers_js::Observer;
use crate::transform_stream_js::TextDecoder;
use crate::web_apis::HistorySnapshot;
use makepad_web_net::UrlSearchParams;
use makepad_web_dom::ObserverId;
use std::num::NonZeroU32;
use std::rc::Rc;
#[path = "dom_reap.rs"]
mod dom_reap;
pub(crate) use dom_reap::{arena_root, component};

/// A subsystem without an installed class cannot own any VM object.
pub(crate) const NO_CLASS: HostClassId = HostClassId(u32::MAX);

// Each registration appends one class, without calling script. Keep the named
// handles and the contiguous range used during GC in the same declaration.
macro_rules! class_group {
    // Some APIs select a wrapper by the same name they use for its prototype.
    ($vis:vis $group:ident { $($field:ident $symbol:ident: $name:literal),+ $(,)? }) => {
        $($vis const $symbol: &str = $name;)+
        $crate::js_host::class_group!($vis $group { $($field: $name),+ });

        impl $group {
            fn named(&self, name: &str) -> makepad_js::HostClassId {
                match name {
                    $($name => self.$field,)+
                    _ => unreachable!("unregistered host class {name}"),
                }
            }
        }
    };
    ($vis:vis $group:ident { $first:ident: $name:literal, $($field:ident: $class:literal),+ $(,)? }) => {
        #[derive(Clone, Copy)]
        $vis struct $group {
            $vis $first: makepad_js::HostClassId,
            $($vis $field: makepad_js::HostClassId),+
        }

        impl Default for $group {
            fn default() -> Self {
                Self { $first: $crate::js_host::NO_CLASS, $($field: $crate::js_host::NO_CLASS),+ }
            }
        }

        impl $group {
            $vis fn register(vm: &mut makepad_js::vm::Vm) -> Self {
                Self {
                    $first: vm.register_host_class($name),
                    $($field: vm.register_host_class($class)),+
                }
            }

            fn contains(&self, class: makepad_js::HostClassId) -> bool {
                const COUNT: u32 = [$name, $($class),+].len() as u32;
                self.$first != $crate::js_host::NO_CLASS && class.0.wrapping_sub(self.$first.0) < COUNT
            }
        }
    };
}
pub(crate) use class_group;

// Discriminants, registration order and bootstrap prototype names must agree.
macro_rules! host_classes {
    ($($class:ident $(=> $name:literal)?),+ $(,)?) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        #[repr(u32)]
        pub(crate) enum HostClass { $($class),+ }

        const CLASSES: &[(HostClass, &str)] = &[
            $((HostClass::$class, host_classes!(@name $class $(=> $name)?))),+
        ];
    };
    (@name $class:ident) => { stringify!($class) };
    (@name $class:ident => $name:literal) => { $name };
}

host_classes! {
    Node, CssStyleDecl => "CSSStyleDeclaration", DomTokenList => "DOMTokenList", NamedNodeMap,
    HtmlCollection => "HTMLCollection", Event, Url => "URL", UrlSearchParams => "URLSearchParams",
    Headers, Response,
    AbortController, AbortSignal, Storage, Location, History, TextEncoder, TextDecoder, MutationObserver,
    ComputedStyle => "ComputedCSSStyleDeclaration",
    CanvasContext2d => "CanvasRenderingContext2D", CanvasGradient, DomStringMap => "DOMStringMap",
    MediaQueryList, ResizeObserver, ResizeObserverEntry, ResizeObserverSize, WebSocket,
    Blob, FormData, FileReader, Request, PairIterator, EventTargetObj => "EventTarget",
    IntersectionObserver, IntersectionObserverEntry, FontFace, FontFaceSet,
    ConstructedStyleSheet => "CSSStyleSheet", CustomElementRegistry, CssStyleSheet => "CSSStyleSheet",
    CssRuleList => "CSSRuleList", CssStyleRule => "CSSStyleRule",
    Xhr => "XMLHttpRequest", IdleDeadline, DomRectList => "DOMRectList",
    DomImplementation => "DOMImplementation", Range, Traversal => "TreeWalker", StaticRange, OpaqueRange,
    ReadableStream, ReadableStreamReader => "ReadableStreamDefaultReader",
    ReadableStreamController => "ReadableStreamDefaultController", KeyframeEffect,
    WritableStream, WritableStreamWriter => "WritableStreamDefaultWriter",
    WritableStreamController => "WritableStreamDefaultController", FetchLaterResult,
    ReadableStreamBYOBRequest, TransformStream, TransformStreamDefaultController, CompressionStream,
    DecompressionStream, TextEncoderStream, TextDecoderStream,
    TimeRanges, MediaError, VideoPlaybackQuality, MediaCapabilities, StaticNodeList => "NodeList",
    TextMetrics, TextCluster, ShapedText, GlyphRun, CanvasFilter, ElementInternals, CaretPosition,
    StyleSheetList, MutationRecord, Screen, Crypto,
}
use HostClass::{Node, CssStyleDecl, DomTokenList, NamedNodeMap, HtmlCollection, Event};

/// DOMTokenList also serves uncached attributes such as `rel`. The low 32 bits
/// of the host data always identify the node.
pub(crate) const UNCACHED_TOKEN_LIST: u64 = 1 << 32;

#[derive(Clone, Copy)]
pub(crate) enum WrapperKind {
    Node, Style, ClassList, Attributes, Children, ChildNodes, CanvasContext, Dataset,
}

struct NodeWrappers {
    objects: [ObjId; 8],
    /// Only document and table collections need additional cache lookups.
    collection_slots: u16,
    /// The `getElementsByTagName` or `getElementsByClassName` collection last handed out
    /// for this node, with its id: the same query again returns the same object.
    last_query: Option<Box<(crate::collections_js::LiveCollectionKind, u64, ObjId)>>,
}

impl Default for NodeWrappers {
    fn default() -> Self {
        Self { objects: [ObjId::NONE; 8], collection_slots: 0, last_query: None }
    }
}

/// Root marking walks each table once. Tracing a detached component looks
/// up the same edges by node, without scanning unrelated entries.
#[derive(Clone, Copy)]
enum TraceNodes<'a> {
    Document(&'a Dom, NodeId),
    One(NodeId),
}

impl TraceNodes<'_> {
    fn visit<T, S: std::hash::BuildHasher>(self, table: &HashMap<NodeId, T, S>, mut mark: impl FnMut(NodeId, &T)) {
        match self {
            Self::Document(dom, doc) => {
                for (&n, row) in table {
                    if dom.is_in_document(doc, n) { mark(n, row); }
                }
            }
            Self::One(n) => if let Some(row) = table.get(&n) { mark(n, row); },
        }
    }
}

const _: () = assert!(crate::collections_js::LiveCollectionKind::CACHE_SLOTS <= u16::BITS as u8);

pub(crate) enum HostAction {
    Resource(ResourceKind, Url), RunDynamicScript(crate::scripts::ScriptOptions), JsFetch(PendingFetchJob),
    AbortFetches(Vec<FetchId>),
    ModuleFetch { url_id: u64, url: Url, credentials: makepad_web_net::CredentialsMode, blocks_load: bool, blob: Option<crate::blob_js::BlobData> },
    ModuleAdvance, ModuleDeferContinue,
    /// A frame document's module script settled or failed (the frame's document).
    ModuleFrameProgress(NodeId),
    FrameNavigate(NodeId),
    /// The initiator belongs to this request, even if another arrives in the same turn.
    FrameNavigateUrl { iframe: NodeId, source: NodeId, url: Url },
    WrittenFrameScript { doc: NodeId, serial: u64, script: crate::scripts::ScriptOptions },
    FrameDocumentClosed { doc: NodeId, serial: u64 },
    FrameReload(NodeId), FrameLoadRelease, WindowStop(Option<NodeId>),
    PushState(Url, Option<String>), ReplaceState(Url, Option<String>),
    /// The history of the page, or of a `window.open` window.
    HistoryGo(Option<NodeId>, isize),
    /// A child frame's `pushState` waits to become an entry.
    FramePushState(NodeId),
    LocationNavigate { url: Url, replace: bool, user_activated: bool }, LocationHash(Url, Url, bool), LocationReload,
}

#[derive(Clone, Copy)]
pub(crate) struct Intrinsics {
    pub exception_name: Atom, pub exception_message: Atom, pub event_trusted: ObjId,
    pub map_set: ObjId, pub set_add: ObjId,
    pub promise_then: ObjId, pub promise_all: ObjId, pub char_code_at: ObjId,
    pub promise_with_resolvers: ObjId, pub json_parse: ObjId, pub json_stringify: ObjId,
    pub queue_microtask: ObjId, pub run_microtask: ObjId, pub deliver_mutations: ObjId, pub dataset_handler: ObjId, pub style_handler: ObjId,
    pub computed_style_handler: ObjId, pub storage_handler: ObjId,
    pub tokenlist_handler: ObjId, pub namednodemap_handler: ObjId, pub collection_handler: ObjId,
    pub select_handler: ObjId,
    pub form_handler: ObjId,
    pub document_handler: ObjId,
}

impl Intrinsics {
    /// Capture the active realm's builtins before running page script. The private
    /// DOMException keys are shared across realms, the handlers belong to each realm.
    pub(crate) fn capture(vm: &mut Vm, global: ObjId, root: Option<&Self>) -> Self {
        let json = own(vm, global, "JSON").as_obj().unwrap();
        Self {
            event_trusted: vm.new_native_fn("get isTrusted", 0, crate::events_js::trusted_getter, false),
            exception_name: root.map_or_else(|| vm.atoms.new_private("DOMException name".into()), |r| r.exception_name),
            exception_message: root.map_or_else(|| vm.atoms.new_private("DOMException message".into()), |r| r.exception_message),
            map_set: own(vm, vm.realm.collection_protos[0], "set").as_obj().unwrap(),
            set_add: own(vm, vm.realm.collection_protos[1], "add").as_obj().unwrap(),
            promise_all: own(vm, vm.realm.promise_ctor, "all").as_obj().unwrap(),
            promise_then: own(vm, vm.realm.promise_proto, "then").as_obj().unwrap(),
            char_code_at: own(vm, vm.realm.string_proto, "charCodeAt").as_obj().unwrap(),
            promise_with_resolvers: own(vm, vm.realm.promise_ctor, "withResolvers").as_obj().unwrap(),
            json_parse: own(vm, json, "parse").as_obj().unwrap(),
            json_stringify: own(vm, json, "stringify").as_obj().unwrap(),
            queue_microtask: own(vm, global, "queueMicrotask").as_obj().unwrap(),
            run_microtask: vm.new_native_fn("runMicrotask", 0, |cx, callback, _| {
                crate::events_extra::call_and_report(cx, callback, JsValue::UNDEFINED, &[])?;
                Ok(JsValue::UNDEFINED)
            }, false),
            dataset_handler: crate::elem_bindings::build_dataset_handler(vm),
            style_handler: crate::dom_extra_js::build_style_handler(vm),
            computed_style_handler: crate::cssom_extra::build_computed_style_handler(vm),
            storage_handler: crate::web_apis::build_storage_handler(vm),
            tokenlist_handler: crate::html_interfaces::build_token_list_handler(vm),
            namednodemap_handler: crate::attributes::build_named_node_map_handler(vm),
            collection_handler: crate::collections_js::build_collection_handler(vm),
            select_handler: crate::html_interfaces::build_select_handler(vm),
            form_handler: crate::html_interfaces::build_form_handler(vm),
            document_handler: crate::html_interfaces::build_document_handler(vm),
            deliver_mutations: vm.new_native_fn("deliverMutations", 0, crate::observers_js::deliver, false),
        }
    }

    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        tr.mark_atom(self.exception_name);
        tr.mark_atom(self.exception_message);
        for obj in [
            self.promise_all, self.promise_then, self.char_code_at, self.event_trusted,
            self.promise_with_resolvers, self.json_parse, self.json_stringify, self.queue_microtask, self.run_microtask,
            self.deliver_mutations, self.dataset_handler, self.style_handler, self.computed_style_handler,
            self.storage_handler, self.tokenlist_handler, self.namednodemap_handler, self.collection_handler,
            self.select_handler, self.form_handler, self.document_handler, self.map_set, self.set_add,
        ] {
            tr.mark_obj(obj);
        }
    }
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

/// Read a dictionary member, returning `undefined` without an object.
pub(crate) fn member(cx: &mut JsContext, dict: JsValue, key: &str) -> JsResult<JsValue> {
    if dict.is_object() { cx.get_named(dict, key) } else { Ok(JsValue::UNDEFINED) }
}

/// An attached buffer's own storage. For a shared buffer this holds the worker
/// clone marker, while the JavaScript-visible bytes live in the shared block.
#[cfg(feature = "audio")]
pub(crate) fn buffer_or_shared_placeholder(vm: &mut Vm, obj: ObjId) -> Option<&[u8]> {
    if vm.is_array_buffer(obj) {
        vm.array_buffer_bytes(obj)
    } else {
        vm.shared_buffer_placeholder_mut(obj).map(|bytes| bytes.as_slice())
    }
}

pub(crate) fn internal(vm: &Vm, obj: JsValue, index: usize) -> JsValue {
    vm.host_internal(obj.as_obj().expect("checked receiver")).map_or(JsValue::UNDEFINED, |slots| arg(slots, index))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnimOwner {
    Root,
    Frame(NodeId),
    /// The pseudo-elements of the view transition of a scope.
    ViewTransition(NodeId),
    Detached,
}

/// Reservations held by the page outside the VM and Wasm store. These are
/// charges of the listed owners, independent of allocator and process overhead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RuntimeMemoryUsage {
    /// Canvas backing stores and decoded image cache.
    pub native_bytes: usize,
    /// Reserved slots for frame, script, media, action and event queues,
    /// plus bytes held by asynchronous Wasm compilation.
    pub queue_bytes: usize,
    /// Blob backing storage, request bodies and Web Audio buffer reservations.
    pub buffer_bytes: usize,
}

/// One observation of the page. Wasm's exposed linear memory is already
/// charged to JS. Execution limits never contribute to a byte count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceUsage {
    pub execution: ExecutionState,
    pub js: JsMemoryUsage,
    #[cfg(feature = "wasm")]
    pub wasm: makepad_web_wasm::WasmMemoryUsage,
    pub runtime: RuntimeMemoryUsage,
}

impl crate::PageSession {
    /// Sample the current script context without entering JS or resetting its fuel.
    pub fn resource_usage(&self) -> Option<ResourceUsage> {
        Some(self.host.resource_usage(self.js.as_ref()?.vm_budget()))
    }

    /// The names of the WebIDL interfaces the page's realm installed, sorted. Each frame's realm
    /// has its own copy of every one; conformance gates count their coverage against this list.
    pub fn installed_interfaces(&self) -> Vec<&'static str> {
        let mut names: Vec<&'static str> = self.host.bootstrap_root_protos().map(|(name, _)| name).collect();
        names.sort_unstable();
        names
    }
}

/// How long the parts of making the document's realm took.
#[derive(Clone, Copy, Default)]
pub(crate) struct RealmPhases { pub vm: Duration, pub webidl: Duration, pub snapshot: Duration }

impl RealmPhases {
    pub fn total(&self) -> Duration { self.vm + self.webidl + self.snapshot }
}

pub(crate) struct WebHost {
    pub(crate) realm_phases: RealmPhases,
    pub(crate) webmcp: crate::webmcp_js::ModelContexts,
    pub js_abort: Arc<AtomicBool>,
    pub timezone: Option<String>,
    /// The private slots of the Window attributes' values.
    pub(crate) window_slots: crate::window_attributes::Slots,
    pub(crate) navigator_obj: Option<ObjId>,
    pub(crate) nav_slots: Vec<JsValue>,
    pub config: RuntimeConfig,
    pub worker: Rc<FetchPool>,
    pub page: Page,
    /// Set while a child document has the page's place in the render pipeline.
    pub(crate) frame_view: Option<crate::page::frame_view::ActiveView>,
    /// A default state that stands in for a frame's while that is moved out of the registry.
    pub(crate) spare_render: Option<Box<crate::frame_render::FrameRenderState>>,
    pub engine: StyleEngine,
    pub styles: Styles,
    pub base_styles: Styles,
    pub has_rendered_once: bool,
    pub animations: crate::anim_runtime::AnimationEngine,
    /// Monotonic nonzero tag allocated to each child frame's `AnimationEngine`.
    pub next_anim_engine_tag: u32,
    pub smooth_scrolls: crate::scroll::SmoothScrolls,
    pub owners: HashMap<LayoutNodeId, NodeId>,
    /// Each element's generated pseudo-element box ids from the last full layout.
    pub pseudo_boxes: crate::pseudo_element_js::PseudoBoxes,
    pub paint_tree: PaintableTree,
    pub paint_cache: PaintCache,
    pub viewport: Size,
    pub dpi: f32,
    /// Whether the document in view prefers a dark color scheme.
    pub dark_mode: bool,
    pub(crate) color_preference: crate::color_scheme::ColorPreference,
    pub dirty: Dirty,
    pub text_cache: TextMeasureCache,
    pub site_measurer: Option<crate::site_host::SiteMeasurer>,
    /// The faces `site_measurer` shapes with, which a turn that has it borrowed can still ask.
    pub font_catalog: Option<Arc<makepad_web_paint::ShaperCatalog>>,
    pub input: InputState,
    pub(crate) stable_refs: std::cell::RefCell<crate::a11y::StableRefs>,
    /// Whether focus moved by script shows a ring (`:focus-visible`): the last focus or key
    /// came from the keyboard or from script, not the pointer.
    pub focus_ring: bool,
    pub title: String,
    pub clock: PageClock,
    /// The VM registers the built-in host classes as one consecutive block.
    first_class: Option<u32>,
    /// `<style>` element to its live `CSSStyleSheet` wrapper.
    pub sheet_to_obj: HashMap<NodeId, ObjId>,
    pub intrinsics: Option<Intrinsics>,
    pub location: Option<ObjId>,
    /// Frame callbacks `(id, callback, the child frame whose Window asked for it)`.
    pub raf_serial: u64,
    pub raf_queue: VecDeque<(u32,ObjId,Option<NodeId>)>, pub raf_running: VecDeque<(u32,ObjId,Option<NodeId>)>,
    pub observers: BTreeMap<ObserverId,Observer>, pub mutations_queued: bool,
    pub pending_fetches: HashMap<FetchId,PendingJsFetch>, pub host_aborts: HashMap<u64,AbortState>,
    pub host_headers: HashMap<u64,crate::fetch_js::HeaderData>, pub host_responses: HashMap<u64,ResponseData>,
    pub transforms: HashMap<u64,crate::transform_stream_js::TransformState>,
    pub host_streams: HashMap<u64,crate::streams_js::StreamState>,
    pub host_stream_readers: HashMap<u64,crate::streams_js::ReaderState>, pub writable_streams: crate::writable_stream_js::WritableStreams,
    pub host_urls: HashMap<u64,Url>, pub host_params: HashMap<u64,UrlSearchParams>, pub host_decoders: HashMap<u64,TextDecoder>,
    pub local_storage: Arc<OriginStorage>, pub session_storage: Arc<OriginStorage>,
    pub opaque_storage: [BTreeMap<String,String>;2], pub history_snapshot: HistorySnapshot,
    /// Only `interface_protos` reads or changes the page realm's prototype table.
    protos: interface_protos::RootProtos,
    node_wrappers: FastMap<NodeId, NodeWrappers>,
    pub(crate) cached_collections: HashMap<(NodeId, u8), ObjId>,
    /// Each form's supported property names, at the DOM generation they were read.
    pub(crate) form_names: HashMap<NodeId, (u64, HashSet<String>)>,
    pub(crate) collections: HashMap<u64, crate::collections_js::LiveCollection>,
    pub canvases: HashMap<NodeId, crate::canvas2d::CanvasSurface>,
    pub canvas_bytes: usize,
    pub gradients: HashMap<u64, (ObjId, crate::canvas2d::Gradient)>,
    pub canvas_filters: HashMap<u64, (ObjId, Rc<[crate::canvas2d::Filter]>)>,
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
    pub value_ranges: HashMap<u64,crate::value_range::ValueRange>,
    pub text_objects: HashMap<u64,crate::text_metrics_js::TextObject>,
    pub selected_range: Option<(u64,ObjId)>,
    pub host_iters: HashMap<u64,crate::platform_js::PairIteratorState>,
    pub host_event_targets: HashMap<u64,Vec<crate::events_js::TargetListener>>,
    pub(crate) permissions: crate::permissions_js::Permissions,
    pub(crate) cookie_watch: crate::cookie_store_js::CookieWatch,
    pub(crate) deferred_fetches: crate::fetch_js::later::DeferredFetches,
    pub(crate) preloads: crate::fetch_js::preload::Preloads,
    pub intersection_observers: BTreeMap<u64,crate::observers_js::IntersectionObserverState>,
    pub intersection_pending: bool,
    /// Earliest deferred IntersectionObserver update, on the page clock.
    pub(crate) intersection_due: Option<f64>,
    /// Geometry examined at the last observation step. Registration and
    /// deferred delivery set the pending flags independently of geometry.
    pub(crate) intersection_geometry: (u64, u64, makepad_web_types::Point),
    pub(crate) resize_geometry: (u64, f32),
    pub pending_reads: Vec<(u64,u64)>,
    pub(crate) firing_aborts: Vec<ObjId>,
    pub modules: crate::modules_js::DocumentModules,
    pub fonts: crate::fonts_js::DocumentFonts,
    pub abort_timeouts: Vec<crate::fetch_js::AbortTimeout>,
    pub blob_urls: HashMap<String, crate::blob_js::BlobUrl>,
    pub resize_pending: bool,
    pub resize_observers: BTreeMap<u64, crate::observers_js::ResizeObserverState>,
    pub detached_roots: FastSet<NodeId>,
    marked_detached_roots: FastSet<NodeId>,
    /// Grows on every host object finalization (a wrapper, range, traversal or collection gone).
    pub(crate) finalized_host_seq: u64,
    /// Grows on in-place edits the reap reads that leave the DOM generation alone.
    pub(crate) reap_epoch: u64,
    /// The inputs of the last reap that freed nothing; an equal state skips the next.
    pub(crate) last_noop_reap: Option<dom_reap::ReapState>,
    /// Live nodes after the last collection that made room in the DOM, or fewer since
    /// (`dom_bindings::maybe_reap_dom`).
    pub(crate) nodes_after_reap: usize,
    /// Reaps that ran the full pin pass (a diagnostic counter).
    pub(crate) reap_full_walks: u64,
    /// Observer wrappers by observed node, rebuilt at the start of each GC mark so a
    /// marked node finds its observers in O(1) (observers change only between GCs).
    pub(crate) observer_by_target: HashMap<NodeId, Vec<ObjId>>,
    pub events: EventState,
    pub live_events: HashMap<u64, LiveEvent>,
    pub event_dispatch_depth: usize,
    pub current_script: Option<(NodeId, NodeId)>,
    pub inline_scripts: Vec<NodeId>,
    pub inline_script_count: usize,
    pub pinned_nodes: Vec<NodeId>,
    pub ready_state: ReadyState,
    pub timers: TimerQueue,
    pub(crate) console: crate::console_js::ConsoleState,
    /// The private `quota` and `requested` slots of `QuotaExceededError`.
    pub(crate) quota_slots: Option<[Atom; 2]>,
    /// The private property behind each WebIDL attribute a wrapper holds a value for.
    #[cfg(any(feature = "audio", feature = "rtc"))]
    attribute_slots: HashMap<&'static str, Atom>,
    /// The private slot linking a `FileList` to its files.
    pub(crate) file_list_slot: Option<Atom>,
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
    pub(crate) layouts: crate::layout_worklet::Worklets,
    pub(crate) sub: crate::platform_subsystems::PlatformSubsystems,
}

/// Runs `f` in the relevant realm of `receiver`: Web IDL creates the result of an operation
/// there, whichever window's function was called on it.
pub(crate) fn in_receiver_realm<'c>(
    cx: &mut JsContext<'c>, receiver: JsValue, f: impl FnOnce(&mut JsContext<'c>) -> JsResult<JsValue>,
) -> JsResult<JsValue> {
    let target = with_host(cx, |vm, h| {
        if h.frames.by_iframe.is_empty() { return Ok(None); }
        Ok(h.receiver_realm(vm, receiver).filter(|&r| r != vm.current_realm()))
    })?;
    let Some(target) = target else { return f(cx) };
    cx.in_realm(target, f)
}

/// A cached WebIDL promise keeps its identity after settlement, but no
/// longer needs to keep the resolving functions and their captures alive.
#[derive(Clone, Copy)]
pub(crate) enum CachedPromise {
    Pending(Capability),
    Settled(ObjId),
}

impl CachedPromise {
    pub(crate) fn new(cx: &mut JsContext) -> JsResult<Self> {
        Capability::new(cx).map(Self::Pending)
    }

    pub(crate) fn value(self) -> JsValue {
        match self { Self::Pending(cap) => cap.value(), Self::Settled(obj) => JsValue::from_obj(obj) }
    }

    pub(crate) fn trace(self, tr: &mut GcTracer<'_>) {
        match self { Self::Pending(cap) => cap.trace(tr), Self::Settled(obj) => tr.mark_obj(obj) }
    }

    /// The caller roots the returned capability before reentering script.
    pub(crate) fn take_resolvers(&mut self) -> Option<Capability> {
        let Self::Pending(cap) = *self else { return None };
        *self = Self::Settled(cap.promise());
        Some(cap)
    }
}

/// A host promise with its resolving functions, and the document that asked for it.
#[derive(Clone, Copy)]
pub(crate) struct Capability {
    promise: ObjId,
    resolve: ObjId,
    reject: ObjId,
    pub(crate) owner: FrameTask,
}
impl Capability {
    pub(crate) fn value(self) -> JsValue { JsValue::from_obj(self.promise) }
    pub(crate) fn promise(self) -> ObjId { self.promise }
    pub(crate) fn owner(self) -> FrameTask { self.owner }
    pub(crate) fn trace(self, tr: &mut GcTracer<'_>) {
        for obj in [self.promise, self.resolve, self.reject] { tr.mark_obj(obj); }
    }
    /// The VM roots all three objects until the current host call or root scope ends.
    pub(crate) fn new(cx: &mut JsContext) -> JsResult<Self> {
        let owner = with_host(cx, |vm, h| Ok(FrameTask::of_receiver(vm, h, JsValue::UNDEFINED)))?;
        let (promise, resolve, reject) = cx.promise_capability()?;
        Ok(Self { promise, resolve, reject, owner })
    }

    /// The result is already available. Keep it alive while creating the promise.
    pub(crate) fn from_result(cx: &mut JsContext, result: JsResult<JsValue>) -> JsResult<JsValue> {
        if let Ok(v) | Err(JsException::Thrown(v)) = &result { cx.root(*v); }
        Self::new(cx)?.settle(cx, result)
    }

    /// Capture the caller's document before running an operation that can reenter script.
    pub(crate) fn run(cx: &mut JsContext, op: impl FnOnce(&mut JsContext) -> JsResult<JsValue>) -> JsResult<JsValue> {
        let cap = Self::new(cx)?;
        let result = op(cx);
        cap.settle(cx, result)
    }

    /// The operation takes responsibility for settling its promise on success.
    /// Reject it here if setup fails before the handoff.
    pub(crate) fn start(cx: &mut JsContext, op: impl FnOnce(&mut JsContext, Self) -> JsResult<()>) -> JsResult<JsValue> {
        let cap = Self::new(cx)?;
        match op(cx, cap) {
            Ok(()) => Ok(cap.value()),
            Err(e) => cap.settle(cx, Err(e)),
        }
    }

    /// WebIDL operations returning an existing promise turn a throw into a rejection.
    /// VM budget errors still propagate to the caller.
    #[cfg(any(feature = "audio", feature = "rtc"))]
    pub(crate) fn catch(cx: &mut JsContext, op: impl FnOnce(&mut JsContext) -> JsResult<JsValue>) -> JsResult<JsValue> {
        cx.with_temp_roots(|cx| match op(cx) {
            Err(e @ JsException::Thrown(_)) => Self::from_result(cx, Err(e)),
            result => result,
        })
    }

    /// Settles the promise while its document is active. The next microtask
    /// checkpoint runs in the owner frame's realm.
    pub(crate) fn settle(self, cx: &mut JsContext, result: JsResult<JsValue>) -> JsResult<JsValue> {
        self.settle_inner(cx, result, false)
    }

    /// Stream operations belong to the stream. A reader or writer retained
    /// by another realm can still observe them after its iframe is detached.
    pub(crate) fn settle_stream(self, cx: &mut JsContext, result: JsResult<JsValue>) -> JsResult<JsValue> {
        self.settle_inner(cx, result, true)
    }

    pub(crate) fn from_stream_result(cx: &mut JsContext, result: JsResult<JsValue>) -> JsResult<JsValue> {
        if let Ok(v) | Err(JsException::Thrown(v)) = &result { cx.root(*v); }
        Self::new(cx)?.settle_stream(cx, result)
    }

    fn settle_inner(self, cx: &mut JsContext, result: JsResult<JsValue>, survives_detach: bool) -> JsResult<JsValue> {
        let live = with_host(cx, |_, h| {
            let live = h.frame_task_live(self.owner);
            if live && self.owner.frame.is_some() { h.frames.checkpoint_frame = self.owner.frame; }
            Ok(live || survives_detach && self.owner.same_dom(h))
        })?;
        if !live { return Ok(self.value()); }
        let (f, v) = match result {
            Ok(v) => (self.resolve, v),
            Err(JsException::Thrown(e)) => (self.reject, e),
            Err(e) => return Err(e),
        };
        cx.call(JsValue::from_obj(f), JsValue::UNDEFINED, &[v])?;
        Ok(self.value())
    }
    /// Protect a pending capability after removing it from its owner's traced storage.
    pub(crate) fn root(self, cx: &mut JsContext) {
        for f in [self.promise, self.resolve, self.reject] {
            cx.root(JsValue::from_obj(f));
        }
    }
}

/// Borrow the VM and its document host together. Finish any script reentry
/// (for example argument coercion) before holding these two borrows.
pub(crate) fn host_parts<'a>(cx: &'a mut JsContext<'_>) -> JsResult<(&'a mut Vm, &'a mut WebHost)> {
    let host = cx.host.as_deref_mut().and_then(|h| h.as_any_mut())
        .and_then(|a| a.downcast_mut::<WebHost>()).ok_or_else(|| cx.vm.type_error("no active document host"))?;
    Ok((cx.vm, host))
}

pub(crate) fn with_host<R>(cx: &mut JsContext<'_>, f: impl FnOnce(&mut Vm, &mut WebHost) -> JsResult<R>) -> JsResult<R> {
    let (vm, host) = host_parts(cx)?;
    f(vm, host)
}

/// Resolve a Node receiver, including proxied form and select elements, while borrowing
/// the host once. Argument coercions that may call script stay outside this borrow.
pub(crate) fn node_parts<'a>(cx: &'a mut JsContext<'_>, receiver: JsValue) -> JsResult<(&'a mut Vm, &'a mut WebHost, NodeId)> {
    let (vm, h) = host_parts(cx)?;
    let node = h.node(vm, receiver, HostClass::Node)?;
    Ok((vm, h, node))
}

pub(crate) fn with_dom_node<R>(
    cx: &mut JsContext, receiver: JsValue, f: impl FnOnce(&mut Vm, &mut WebHost, NodeId) -> JsResult<R>,
) -> JsResult<R> {
    let (vm, h, node) = node_parts(cx, receiver)?;
    f(vm, h, node)
}

pub(crate) fn node_receiver(cx: &mut JsContext, receiver: JsValue) -> JsResult<NodeId> {
    let (_, _, node) = node_parts(cx, receiver)?;
    Ok(node)
}

pub(crate) fn arg(args: &[JsValue], i: usize) -> JsValue { args.get(i).copied().unwrap_or(JsValue::UNDEFINED) }

/// WebIDL restricted `float` (`single`) or `double`: NaN, an infinity, or a value beyond `f32`
/// for a `float`, is a `TypeError`.
pub(crate) fn restricted(cx: &mut JsContext, n: f64, single: bool, what: &str) -> JsResult<f64> {
    let ok = if single { (n as f32).is_finite() } else { n.is_finite() };
    if ok { Ok(n) } else { Err(cx.vm.type_error(&format!("{what} is not a finite floating-point value"))) }
}

/// `v` as a WebIDL restricted `float` (`single`) or `double`.
pub(crate) fn idl_num(cx: &mut JsContext, v: JsValue, single: bool, what: &str) -> JsResult<f64> {
    let n = cx.to_number(v)?;
    restricted(cx, n, single, what)
}

/// A WebIDL operation: writable, enumerable and configurable (§3.7.7).
pub(crate) fn method(vm: &mut Vm, proto: ObjId, name: &str, len: u16, cb: NativeCallback) {
    let function = vm.new_native_fn(name, len, cb, false);
    let key = vm.atoms.intern(name);
    vm.define_value(proto, key, JsValue::from_obj(function), PropFlags::DEFAULT);
}

/// A group of operations dispatched by their IDL names. Each callback uses
/// the same name as its property, with no lookup on the receiver.
macro_rules! named_methods {
    ($vm:expr, $proto:expr, $handler:path, $($name:literal : $len:literal),+ $(,)?) => {{
        let proto = $proto;
        $($crate::js_host::method($vm, proto, $name, $len, |cx, t, a| $handler(cx, t, a, $name));)+
    }};
}
pub(crate) use named_methods;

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

/// Stores the value of `obj`'s attribute `name`; its interface prototype's getter answers it.
#[cfg(any(feature = "audio", feature = "rtc"))]
pub(crate) fn set_slot(vm: &mut Vm, h: &mut WebHost, obj: ObjId, name: &'static str, v: JsValue) {
    let key = *h.attribute_slots.entry(name).or_insert_with(|| vm.atoms.new_private(name.into()));
    vm.define_value(obj, key, v, PropFlags::HIDDEN);
}

/// The stored attribute `name` of `this`; "Illegal invocation" for an object without one.
#[cfg(any(feature = "audio", feature = "rtc"))]
pub(crate) fn slot(vm: &mut Vm, h: &WebHost, this: JsValue, name: &str) -> JsResult<JsValue> {
    match this.as_obj().zip(h.attribute_slots.get(name)).and_then(|(o, &key)| vm.get_own(o, key)) {
        Some((SlotValue::Data(v), _)) => Ok(v),
        _ => Err(vm.type_error("Illegal invocation")),
    }
}

/// Read-only prototype accessors over [`set_slot`] values.
#[cfg(any(feature = "audio", feature = "rtc"))]
macro_rules! slot_attributes {
    ($vm:expr, $proto:expr, $($name:literal)+) => {{
        let proto = $proto;
        $(crate::js_host::accessor($vm, proto, $name, Some(|cx, t, _| {
            crate::js_host::with_host(cx, |vm, h| crate::js_host::slot(vm, h, t, $name))
        }), None);)+
    }};
}
#[cfg(any(feature = "audio", feature = "rtc"))]
pub(crate) use slot_attributes;

pub(crate) fn field(vm: &mut Vm, obj: ObjId, name: &str, value: JsValue) {
    let key = vm.atoms.intern(name);
    vm.define_value(obj, key, value, PropFlags::DEFAULT);
}
pub(crate) fn illegal(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Err(cx.vm.type_error("Illegal constructor"))
}

/// Install a Web IDL interface object and its prototype in the root realm.
/// Callers exposing additional globals to frames also record the returned key.
pub(crate) fn install_interface(
    vm: &mut Vm, h: &mut WebHost, name: &'static str, parent: &str, length: u16, callback: NativeCallback,
) -> (ObjId, Atom) {
    let parent_proto = h.try_bootstrap_root_proto(parent);
    let base = if name == "DOMException" { vm.realm.error_protos[0] } else { parent_proto.unwrap_or(vm.realm.object_proto) };
    let proto = vm.alloc_ordinary(Some(base));
    h.install_proto(name, proto);
    let ctor = vm.new_native_fn(name, length, callback, true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    if let Some(parent_proto) = parent_proto {
        let parent_ctor = own(vm, parent_proto, "constructor").as_obj();
        vm.set_object_proto(ctor, parent_ctor);
    }
    vm.define_tag(proto, name);
    vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    let key = vm.atoms.intern(name);
    vm.define_value(vm.global, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    (proto, key)
}

/// A standard interface whose constructor always throws.
pub(crate) fn nonconstructible(vm: &mut Vm, h: &mut WebHost, name: &'static str, parent: &str) -> ObjId {
    install_interface(vm, h, name, parent, 0, illegal).0
}

/// The global's own keys follow installation order, with each parent before its
/// children. The length is the shortest constructor's required argument count
/// (`[[HardenedLength]]`, Web IDL §3.7.1), zero for interfaces without one.
fn install_interfaces(vm: &mut Vm, host: &mut WebHost, safari: bool) {
    type Interface = (&'static str, &'static str, u16, NativeCallback);
    macro_rules! event {
        ($name:literal, $parent:literal, $length:literal) => {
            ($name, $parent, $length, |cx, _, a| crate::events_js::construct_event(cx, a, $name))
        };
    }
    const CORE: &[Interface] = &[
        ("EventTarget", "", 0, crate::events_js::new_event_target),
        ("Window", "EventTarget", 0, illegal),
        ("Node", "EventTarget", 0, illegal),
        ("Document", "Node", 0, |cx, _, a| crate::dom_bindings::construct_node(cx, a, "Document")),
        ("Element", "Node", 0, illegal),
        ("HTMLElement", "Element", 0, crate::custom_elements_js::html_element),
        ("CharacterData", "Node", 0, illegal),
        ("Text", "CharacterData", 0, |cx, _, a| crate::dom_bindings::construct_node(cx, a, "Text")),
        ("Comment", "CharacterData", 0, |cx, _, a| crate::dom_bindings::construct_node(cx, a, "Comment")),
        ("DocumentFragment", "Node", 0, |cx, _, a| crate::dom_bindings::construct_node(cx, a, "DocumentFragment")),
        ("ProcessingInstruction", "CharacterData", 1, crate::documents::new_instruction),
        ("CDATASection", "Text", 0, illegal),
        ("DocumentType", "Node", 0, illegal),
        ("XMLDocument", "Document", 0, illegal),
        ("HTMLDocument", "Document", 0, illegal),
        ("Attr", "Node", 0, illegal),
        ("DOMImplementation", "", 0, illegal),
        ("AbstractRange", "", 0, illegal),
        ("Range", "AbstractRange", 0, crate::ranges::new_range),
        ("StaticRange", "AbstractRange", 1, crate::ranges::static_range),
        ("OpaqueRange", "AbstractRange", 0, illegal),
        ("Selection", "", 0, illegal),
        ("TreeWalker", "", 0, illegal),
        ("NodeIterator", "", 0, illegal),
        ("CSSStyleDeclaration", "", 0, illegal),
        ("DOMTokenList", "", 0, illegal),
        event!("Event", "", 1),
        event!("CustomEvent", "Event", 1),
        event!("UIEvent", "Event", 1),
        event!("MouseEvent", "UIEvent", 1),
        event!("KeyboardEvent", "UIEvent", 1),
        event!("InputEvent", "UIEvent", 1),
        ("URL", "", 1, crate::web_apis::new_url),
        ("URLSearchParams", "", 0, crate::web_apis::new_params),
        ("Storage", "", 0, illegal),
        ("Location", "", 0, illegal),
        ("History", "", 0, illegal),
        ("TextEncoder", "", 0, crate::web_apis::new_encoder),
        ("TextDecoder", "", 0, crate::web_apis::new_decoder),
        ("Headers", "", 0, crate::fetch_js::new_headers),
        ("Response", "", 0, crate::fetch_js::new_response),
        ("AbortController", "", 0, crate::fetch_js::construct_abort_controller),
        ("AbortSignal", "EventTarget", 0, illegal),
        ("DOMException", "", 0, crate::web_apis::new_dom_exception),
        ("QuotaExceededError", "DOMException", 0, crate::dom_exception::new_quota_exceeded),
        ("MutationObserver", "", 1, crate::observers_js::new_observer),
        ("MutationRecord", "", 0, illegal),
        ("ComputedCSSStyleDeclaration", "CSSStyleDeclaration", 0, illegal),
        ("HTMLScriptElement", "HTMLElement", 0, illegal),
        ("HTMLCanvasElement", "HTMLElement", 0, illegal),
        ("HTMLIFrameElement", "HTMLElement", 0, illegal),
        ("CanvasRenderingContext2D", "", 0, illegal),
        ("CanvasGradient", "", 0, illegal),
        ("TextMetrics", "", 0, illegal),
        ("TextCluster", "", 0, illegal),
        ("ShapedText", "", 0, illegal),
        ("GlyphRun", "", 0, illegal),
        ("CanvasFilter", "", 1, crate::canvas_filter_js::construct),
        ("DOMStringMap", "", 0, illegal),
        ("DOMRectList", "", 0, illegal),
        ("IdleDeadline", "", 0, illegal),
        ("MediaQueryList", "EventTarget", 0, illegal),
        ("ResizeObserver", "", 1, crate::observers_js::new_resize_observer),
        ("ResizeObserverEntry", "", 0, illegal),
        ("ResizeObserverSize", "", 0, illegal),
        event!("PointerEvent", "MouseEvent", 1),
        ("WebSocket", "EventTarget", 1, crate::ws_js::construct),
        event!("MessageEvent", "Event", 1),
        event!("CloseEvent", "Event", 1),
        event!("TransitionEvent", "Event", 1),
        event!("AnimationEvent", "Event", 1),
        ("Blob", "", 0, |cx, _, a| crate::blob_js::construct_blob(cx, a, false)),
        ("File", "Blob", 2, |cx, _, a| crate::blob_js::construct_blob(cx, a, true)),
        ("FileList", "", 0, illegal),
        ("FormData", "", 0, crate::blob_js::construct_form_data),
        event!("ProgressEvent", "Event", 1),
        ("XMLHttpRequestEventTarget", "EventTarget", 0, illegal),
        ("XMLHttpRequest", "XMLHttpRequestEventTarget", 0, crate::xhr_js::construct),
        ("XMLHttpRequestUpload", "XMLHttpRequestEventTarget", 0, illegal),
        ("Request", "", 1, crate::fetch_js::new_request),
        ("FileReader", "EventTarget", 0, crate::blob_js::construct_reader),
        ("IntersectionObserver", "", 1, crate::observers_js::new_intersection),
        ("IntersectionObserverEntry", "", 1, crate::observers_js::new_intersection_entry),
        ("FontFace", "", 2, crate::fonts_js::construct),
        ("FontFaceSet", "EventTarget", 0, illegal),
        ("ShadowRoot", "DocumentFragment", 0, illegal),
        ("HTMLSlotElement", "HTMLElement", 0, illegal),
        ("DOMParser", "", 0, |cx, _, _| crate::dom_extra_js::new_plain(cx, "DOMParser")),
        ("XMLSerializer", "", 0, |cx, _, _| crate::dom_extra_js::new_plain(cx, "XMLSerializer")),
        ("CSSStyleSheet", "", 0, crate::shadow_js::new_style_sheet),
        ("StyleSheetList", "", 0, illegal),
        ("CSSRuleList", "", 0, illegal),
        ("CSSStyleRule", "", 0, illegal),
        ("HTMLStyleElement", "HTMLElement", 0, illegal),
        ("CustomElementRegistry", "", 0, illegal),
        ("ElementInternals", "", 0, illegal),
        ("CustomStateSet", "", 0, illegal),
        event!("PromiseRejectionEvent", "Event", 2),
        event!("ErrorEvent", "Event", 1),
        ("ReadableStream", "", 0, crate::streams_js::new_stream),
        ("ReadableStreamDefaultReader", "", 1, crate::streams_js::new_default_reader),
        ("ReadableStreamBYOBReader", "", 1, crate::streams_js::new_byob_reader),
        ("ReadableStreamDefaultController", "", 0, illegal),
        ("WritableStream", "", 0, crate::writable_stream_js::new_writable_stream),
        ("WritableStreamDefaultWriter", "", 1, crate::writable_stream_js::new_writer),
        ("WritableStreamDefaultController", "", 0, illegal),
        ("FetchLaterResult", "", 0, illegal),
        ("ReadableByteStreamController", "", 0, illegal),
        ("ReadableStreamBYOBRequest", "", 0, illegal),
        ("TransformStream", "", 0, crate::transform_stream_js::new_transform),
        ("TransformStreamDefaultController", "", 0, illegal),
        ("CompressionStream", "", 1, |cx, _, a| crate::compression_stream_js::new_codec(cx, a, false)),
        ("DecompressionStream", "", 1, |cx, _, a| crate::compression_stream_js::new_codec(cx, a, true)),
        ("TextEncoderStream", "", 0, crate::transform_stream_js::new_encoder),
        ("TextDecoderStream", "", 0, crate::transform_stream_js::new_decoder),
        ("Animation", "EventTarget", 0, crate::web_anim_js::new_animation),
        ("CSSAnimation", "Animation", 0, illegal),
        ("CSSTransition", "Animation", 0, illegal),
        ("KeyframeEffect", "", 1, crate::web_anim_js::new_keyframe_effect),
        ("DocumentTimeline", "", 0, crate::web_anim_js::new_document_timeline),
        ("AnimationPlaybackEvent", "Event", 1, crate::web_anim_js::new_playback_event),
        ("Performance", "EventTarget", 0, illegal),
        ("MediaSource", "EventTarget", 0, crate::mse_js::media_source_ctor),
        ("SourceBuffer", "EventTarget", 0, illegal),
        ("SourceBufferList", "EventTarget", 0, illegal),
        ("TimeRanges", "", 0, illegal),
        ("MediaError", "", 0, illegal),
        ("VideoPlaybackQuality", "", 0, illegal),
        ("MediaCapabilities", "", 0, illegal),
        event!("FocusEvent", "UIEvent", 1),
        event!("WheelEvent", "MouseEvent", 1),
        event!("DragEvent", "MouseEvent", 1),
        event!("CompositionEvent", "UIEvent", 1),
        event!("TextEvent", "UIEvent", 1),
        event!("BeforeUnloadEvent", "Event", 1),
        event!("HashChangeEvent", "Event", 1),
        event!("StorageEvent", "Event", 1),
        event!("DeviceMotionEvent", "Event", 1),
        event!("DeviceOrientationEvent", "Event", 1),
        event!("PopStateEvent", "Event", 1),
        event!("PageTransitionEvent", "Event", 1),
        event!("SubmitEvent", "Event", 1),
        event!("FormDataEvent", "Event", 2),
        event!("ToggleEvent", "Event", 1),
        event!("SnapEvent", "Event", 1),
        event!("ContentVisibilityAutoStateChangeEvent", "Event", 1),
        event!("TouchEvent", "UIEvent", 1),
        event!("GamepadEvent", "Event", 1),
        event!("SecurityPolicyViolationEvent", "Event", 1),
    ];
    const ADDITIONAL: &[Interface] = &[
        ("FontFaceSetLoadEvent", "Event", 1, crate::fonts_js::construct_load_event),
        ("FontFaceFeatures", "", 0, illegal),
        ("FontFaceVariationAxis", "", 0, illegal),
        ("FontFaceVariations", "", 0, illegal),
        ("FontFacePalette", "", 0, illegal),
        ("FontFacePalettes", "", 0, illegal),
        ("MathMLElement", "Element", 0, illegal),
        ("NamedNodeMap", "", 0, illegal),
        ("HTMLCollection", "", 0, illegal),
        ("HTMLAllCollection", "", 0, illegal),
        ("NodeList", "", 0, illegal),
        ("RadioNodeList", "NodeList", 0, illegal),
    ];
    let elements = crate::html_interfaces::ELEMENT_INTERFACES.iter().map(|&(name, parent)| {
        (name, parent, 0, illegal as NativeCallback)
    });
    for (name, parent, length, callback) in CORE.iter().copied().chain(elements).chain(ADDITIONAL.iter().copied()) {
        if safari && name == "IdleDeadline" { continue; }
        install_interface(vm, host, name, parent, length, callback);
    }
}

/// Makes the existing property `name` of a Window `[LegacyUnforgeable]` (HTML §7.4):
/// enumerable, not configurable, and not writable.
pub(crate) fn unforgeable(vm: &mut Vm, window: ObjId, name: &str) {
    let key = vm.atoms.intern(name);
    let Some((slot, _)) = vm.get_own(window, key) else { return };
    vm.delete_own(window, key);
    let flags = PropFlags(PropFlags::ENUMERABLE);
    match slot {
        SlotValue::Data(v) => vm.define_value(window, key, v, flags),
        SlotValue::Accessor { get, set } => {
            for (f, getter) in [(get, true), (set, false)] {
                if let Some(f) = f { vm.define_accessor(window, key, f, getter, flags); }
            }
        }
    }
}

impl WebHost {
    /// Sample on demand. Only the backing store owners and Wasm slots are
    /// visited, independent of the number of bytes or callbacks they hold.
    pub(crate) fn resource_usage<'a>(&self, vm: impl Into<VmBudget<'a>>) -> ResourceUsage {
        fn queue<T>(q: &VecDeque<T>) -> usize { q.capacity() * std::mem::size_of::<T>() }
        let vm = vm.into();
        let queue_bytes = queue(&self.raf_queue) + queue(&self.raf_running)
            + queue(&self.page.defer_queue) + queue(&self.page.ordered_scripts)
            + queue(&self.page.written_scripts) + queue(&self.page.dom_tasks)
            + queue(&self.media.pending_events)
            + self.actions.capacity() * std::mem::size_of::<HostAction>()
            + self.events_out.capacity() * std::mem::size_of::<RuntimeEvent>();
        #[cfg(feature = "wasm")]
        let queue_bytes = queue_bytes.saturating_add(self.sub.wasm.compiler.as_ref().map_or(0, |c| c.bytes));

        // Slices, object URLs and FormData files may all retain the same allocation.
        let files = self.host_form_data.values().flat_map(|form| &form.entries).filter_map(|(_, entry)| {
            if let crate::blob_js::FormDataEntry::File { data, .. } = entry { Some(data) } else { None }
        });
        let mut seen = HashSet::new();
        let mut buffer_bytes = 0usize;
        // A paged blob's bytes stay in its file until a read asks for them.
        for bytes in self.host_blobs.values().chain(self.blob_urls.values().map(|u| &u.blob)).chain(files).filter_map(|b| b.memory()) {
            if seen.insert(Arc::as_ptr(bytes)) {
                buffer_bytes = buffer_bytes.saturating_add(bytes.capacity());
            }
        }
        for body in self.host_requests.values().filter_map(|r| r.body.as_ref()) {
            buffer_bytes = buffer_bytes.saturating_add(body.capacity());
        }
        #[cfg(feature = "audio")]
        let buffer_bytes = buffer_bytes.saturating_add(self.sub.audio.buffer_bytes);
        ResourceUsage {
            execution: vm.execution_state(),
            js: vm.memory_usage(),
            #[cfg(feature = "wasm")]
            wasm: self.sub.wasm.store.memory_usage(),
            runtime: RuntimeMemoryUsage {
                native_bytes: self.canvas_bytes.saturating_add(self.media.cached_rgba_bytes),
                queue_bytes, buffer_bytes,
            },
        }
    }

    pub fn new(page: Page, viewport: Size, config: RuntimeConfig, worker: Rc<FetchPool>, local_storage: Arc<OriginStorage>, session_storage: Arc<OriginStorage>) -> Self {
        Self::with_engine(page, viewport, config, worker, local_storage, session_storage, StyleEngine::new())
    }

    pub(crate) fn with_engine(page: Page, viewport: Size, config: RuntimeConfig, worker: Rc<FetchPool>, local_storage: Arc<OriginStorage>, session_storage: Arc<OriginStorage>, engine: StyleEngine) -> Self {
        let media_playback = crate::html_media::MediaPlaybackHost::new(&config);
        let clock = PageClock::new(config.deterministic_clock && config.worker_scope.is_none());
        Self { realm_phases: RealmPhases::default(), timezone: None, window_slots: Default::default(), navigator_obj: None, nav_slots: Vec::new(),
            webmcp: Default::default(),
            js_abort: Arc::new(AtomicBool::new(false)),
            page, config, worker, viewport, dpi: 1.0, dark_mode: false, color_preference: Default::default(), frame_view: None, spare_render: None, engine,
            base_styles: Default::default(), has_rendered_once: false, animations: Default::default(), next_anim_engine_tag: 0,
            smooth_scrolls: Default::default(),
            styles: Styles::default(), owners: HashMap::new(), pseudo_boxes: HashMap::new(), paint_tree: PaintableTree::default(), paint_cache: Default::default(),
            dirty: Dirty { hints: true, ..Default::default() }, text_cache: Default::default(), site_measurer: None, font_catalog: None, input: Default::default(), focus_ring: true,
            stable_refs: Default::default(),
            title: String::new(), clock, first_class: None, sheet_to_obj: HashMap::new(), intrinsics: None, location: None,
            raf_serial: 0, raf_queue: Default::default(), raf_running: Default::default(), observers: Default::default(), mutations_queued: false,
            pending_fetches: Default::default(), host_aborts: Default::default(), host_responses: Default::default(),
            transforms: Default::default(), host_streams: Default::default(), host_stream_readers: Default::default(), writable_streams: Default::default(),
            host_headers: Default::default(), host_urls: Default::default(), host_params: Default::default(), host_decoders: Default::default(),
            local_storage, session_storage, opaque_storage: Default::default(), history_snapshot: Default::default(), protos: Default::default(),
            host_blobs: Default::default(), host_form_data: Default::default(), host_readers: Default::default(),
            xhrs: Default::default(), host_requests: Default::default(),
            attrs:Default::default(), documents: Default::default(), traversals: Default::default(), ranges: Default::default(), value_ranges: Default::default(), text_objects: Default::default(), selected_range: None,
            host_iters: Default::default(),
            host_event_targets: Default::default(), permissions: Default::default(), cookie_watch: Default::default(), deferred_fetches: Default::default(), preloads: Default::default(),
            intersection_observers: Default::default(),
            blob_urls: Default::default(),
            firing_aborts: Vec::new(),
            modules: Default::default(), fonts: Default::default(),
            abort_timeouts: Default::default(),
            pending_reads: Default::default(),
            intersection_pending: false,
            intersection_due: None,
            intersection_geometry: Default::default(), resize_geometry: Default::default(),
            node_wrappers: FastMap::default(), cached_collections: HashMap::new(), form_names: HashMap::new(), collections: HashMap::new(),
            canvases: Default::default(), canvas_bytes: 0, gradients: Default::default(), canvas_filters: Default::default(),
            media_queries: Default::default(), resize_observers: Default::default(), websockets: Default::default(), resize_pending: false,
            detached_roots: FastSet::default(), marked_detached_roots: FastSet::default(), finalized_host_seq: 0, reap_epoch: 0, last_noop_reap: None, nodes_after_reap: 0, reap_full_walks: 0, observer_by_target: HashMap::new(), events: Default::default(),
            live_events: HashMap::new(), event_dispatch_depth: 0, current_script: None, inline_scripts: Vec::new(), inline_script_count: 0, pinned_nodes: vec![], ready_state: ReadyState::Loading,
            timers: Default::default(), console: Default::default(), quota_slots: None, file_list_slot: None,
            #[cfg(any(feature = "audio", feature = "rtc"))]
            attribute_slots: Default::default(),
            actions: vec![], events_out: vec![], js_errors: 0, next_id: 0,
            shadow: Default::default(), custom_elements: Default::default(), frames: Default::default(), media: Default::default(), web_anim: Default::default(), media_playback, gpu3d: Default::default(), layouts: Default::default(), sub: Default::default() }
    }

    pub fn install_realm(&mut self, stress: bool) -> Option<JsRuntime> {
        if !self.config.enable_js { return None; }
        // The engine's own work: none of it counts as the page not answering.
        crate::site_host::off_the_turn_clock(|| self.build_realm(stress))
    }

    fn build_realm(&mut self, stress: bool) -> Option<JsRuntime> {
        let cross_origin_isolated = self.config.worker_scope.as_ref()
            .map_or_else(|| self.page.cross_origin_isolated(), |s| s.cross_origin_isolated);
        let budget = JsBudget {
            ops_remaining: self.config.script_ops_budget,
            max_run_time: self.config.turn_time_budget,
            max_heap_bytes: self.config.max_js_heap_bytes,
            max_call_depth: self.config.max_call_depth,
            max_native_stack_bytes: self.config.max_native_stack_bytes,
            enable_shared_array_buffer: cross_origin_isolated,
            ..Default::default()
        };
        let started = Instant::now();
        // Setting the realm up runs scripts of the engine's own. The page's limits, and a request to
        // stop its script, apply from then on: a realm is whole whatever they are.
        let mut js = JsRuntime::with_budget(JsBudget { ops_remaining: 1 << 40, max_run_time: None,
            max_heap_bytes: budget.max_heap_bytes.max(JsBudget::default().max_heap_bytes), ..budget });
        self.realm_phases.vm = started.elapsed();
        let started = Instant::now();
        if let Some(cache) = &self.config.script_cache {
            js.set_code_cache(makepad_js::CodeCacheChoice::Custom(cache.code.clone()));
        }
        let clock = self.clock.clone();
        js.set_module_hooks(Some(crate::modules_js::module_hooks()));
        js.set_typed_import_hook(Some(crate::modules_js::typed_dynamic_import));
        js.set_clock_hook(Some(Box::new(move || clock.date_now())));
        let safari = self.config.wire_profile == crate::WireProfile::SafariMacOs;
        js.set_safari_compat(safari);
        if let Some(tz) = &self.timezone { js.set_timezone_iana(tz); }
        // `Intl` defaults to the first of the user's languages it has data for: where it can, the
        // language `navigator.language` and `Accept-Language` lead with.
        for tag in crate::navigator_js::languages(&self.config.accept_language) {
            if js.set_default_locale(tag) { break; }
        }
        self.first_class = None;
        for &(class, name) in CLASSES {
            let id = js.register_host_class(name.into());
            let first = *self.first_class.get_or_insert(id.0);
            assert_eq!(id.0, first + class as u32, "non-contiguous built-in classes");
        }
        js.with_context(Some(self), |cx| with_host(cx, |vm, host| {
            let global = vm.global;
            if safari {
                if let Some(error) = own(vm, global, "Error").as_obj() {
                    let key = vm.atoms.intern("captureStackTrace");
                    vm.delete_own(error, key);
                }
            }
            install_interfaces(vm, host, safari);
            host.install_proto("PairIterator",vm.alloc_ordinary(Some(vm.realm.iterator_proto)));
            vm.set_object_proto(global, Some(host.bootstrap_root_proto("Window")));
            for obj in [global, host.bootstrap_root_proto("Window"), host.bootstrap_root_proto("EventTarget")] {
                vm.set_immutable_prototype(obj);
            }
            host.window_slots = crate::window_attributes::Slots::new(vm);
            for key in ["window","self"] { field(vm, global, key, JsValue::from_obj(global)); }
            host.intrinsics = Some(Intrinsics::capture(vm, global, None));
            let doc = host.wrap_node(vm, host.page.doc);
            field(vm, global, "document", doc);
            crate::dom_bindings::install(vm, host);
            crate::documents::install(vm,host);
            crate::attributes::install(vm,host);
            crate::ranges::install(vm,host);
            crate::value_range::install(vm,host);
            crate::traversal::install(vm,host);
            crate::elem_bindings::install(vm, host);
            crate::elem_bindings::install_canvas(vm, host);
            crate::events_js::install(vm, host);
            crate::ws_js::install(vm, host);
            crate::timers::install(vm, host);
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
            crate::element_internals_js::install(vm,host);
            crate::mse_js::install(vm, host); crate::html_media::install(vm, host); crate::media_youtube_apis::install(vm, host);
            // Only a document shown in a window can go fullscreen. `[LegacyLenientSetter]`:
            // assigning checks the receiver and does nothing else.
            for name in ["fullscreenEnabled", "webkitFullscreenEnabled"] {
                accessor(vm, host.bootstrap_root_proto("Document"), name, Some(|cx, t, _| with_host(cx, |vm, h| {
                    let doc = h.document_receiver(vm, t)?;
                    Ok(JsValue::from_bool(h.feature_allowed(doc, "fullscreen", false)))
                })), Some(|cx, t, _| with_host(cx, |vm, h| h.document_receiver(vm, t).map(|_| JsValue::UNDEFINED))));
            }
            crate::console_js::install(vm);
            Ok(())
        })).expect("install document realm");
        js.with_context(Some(self), crate::frames::install).expect("install frames");
        js.with_context(Some(self), crate::platform_subsystems::PlatformSubsystems::install).expect("install platform subsystems");
        self.realm_phases.webidl = started.elapsed();
        let started = Instant::now();
        js.with_context(Some(self), crate::frames::snapshot_intrinsics).expect("snapshot frame intrinsics");
        self.realm_phases.snapshot = started.elapsed();
        // Off (the default), no JIT backend is made for the document.
        if self.config.effective_jit_enabled() { self.sub.set_jit(true, &mut js); }
        js.set_budget(budget);
        js.set_abort_flag(Some(Arc::clone(&self.js_abort)));
        js.set_stress_gc(stress);
        Some(js)
    }

}

/// The WebIDL interface prototypes of the page's realm. The table is private to this module:
/// bootstrap installs and reads it through the `bootstrap_*` and `install_proto` accessors, and
/// running script gets the prototypes of the realm it runs in, never silently the page's.
mod interface_protos {
    use super::WebHost;
    use makepad_js::vm::Vm;
    use makepad_js::{GcTracer, ObjId, RealmId};
    use std::collections::HashMap;

    #[derive(Default)]
    pub(super) struct RootProtos(HashMap<&'static str, ObjId>);

    impl WebHost {
        pub(super) fn trace_root_protos(&self, tr: &mut GcTracer<'_>) {
            for &proto in self.protos.0.values() { tr.mark_obj(proto); }
        }

        /// Registers an interface prototype while the page's realm is built. Each frame's realm
        /// copies the whole table when it is made.
        pub(crate) fn install_proto(&mut self, name: &'static str, proto: ObjId) {
            self.protos.0.insert(name, proto);
        }

        /// Only for installing the root interfaces or cloning their pristine definitions.
        pub(crate) fn bootstrap_root_proto(&self, name: &str) -> ObjId {
            self.try_bootstrap_root_proto(name).unwrap_or_else(|| panic!("Missing required {name} prototype in the page's realm"))
        }

        /// A root interface bootstrap may not have installed: a parent, or one the configuration leaves out.
        pub(crate) fn try_bootstrap_root_proto(&self, name: &str) -> Option<ObjId> {
            self.protos.0.get(name).copied()
        }

        /// Every root interface, for copying the table into a new realm or snapshotting its definitions.
        pub(crate) fn bootstrap_root_protos(&self) -> impl Iterator<Item = (&'static str, ObjId)> + '_ {
            self.protos.0.iter().map(|(&name, &proto)| (name, proto))
        }

        /// A required interface of the running realm.
        #[inline]
        pub(crate) fn proto(&self, vm: &Vm, name: &str) -> ObjId {
            self.proto_for_realm(vm.current_realm(), name)
        }

        /// An optional interface of the running realm.
        #[inline]
        pub(crate) fn try_proto(&self, vm: &Vm, name: &str) -> Option<ObjId> {
            self.try_proto_for_realm(vm.current_realm(), name)
        }

        /// Optional interfaces and queries about realms that may have been retired.
        #[inline]
        pub(crate) fn try_proto_for_realm(&self, rid: RealmId, name: &str) -> Option<ObjId> {
            if rid.0 == 0 { self.protos.0.get(name).copied() } else { self.frames.isolated_realms.get(&rid)?.proto(name) }
        }

        /// Required WebIDL bindings are installed before any script can run in a Window.
        #[inline]
        pub(crate) fn proto_for_realm(&self, rid: RealmId, name: &str) -> ObjId {
            self.try_proto_for_realm(rid, name)
                .unwrap_or_else(|| panic!("Missing required {name} prototype in {rid:?}"))
        }

        #[inline]
        pub(crate) fn is_proto_any_realm(&self, name: &str, obj: ObjId) -> bool {
            self.protos.0.get(name) == Some(&obj)
                || self.frames.isolated_realms.values().any(|ir| ir.proto(name) == Some(obj))
        }

        /// Whether `obj` is the prototype of `DOMException` or of an interface derived from it.
        #[inline]
        pub(crate) fn is_dom_exception_proto(&self, obj: ObjId) -> bool {
            self.is_proto_any_realm("DOMException", obj) || self.is_proto_any_realm("QuotaExceededError", obj)
        }
    }
}

impl WebHost {
    #[inline]
    pub(crate) fn doc_realm_id(&self, doc: NodeId) -> makepad_js::RealmId {
        if doc == self.page.doc {
            return makepad_js::RealmId(0);
        }
        if let Some(&rid) = self.documents.realms.get(&doc) {
            return rid;
        }
        self.frames
            .by_doc
            .get(&doc)
            .and_then(|iframe| self.frames.by_iframe.get(iframe))
            .and_then(|f| f.js)
            .map_or(makepad_js::RealmId(0), |r| r.realm_id)
    }

    /// The relevant realm of `receiver`'s document, for the node, range and 2d context
    /// receivers whose operations create objects.
    fn receiver_realm(&self, vm: &Vm, receiver: JsValue) -> Option<makepad_js::RealmId> {
        let node = self.try_id(vm, receiver, Node).or_else(|| self.try_id(vm, receiver, HostClass::CanvasContext2d))
            .map(crate::shadow_js::node_id)
            .or_else(|| self.try_id(vm, receiver, HostClass::Range).and_then(|id| self.ranges.get(&id)).map(|r| r.start.node))?;
        Some(self.doc_realm_id(self.owner_document(node)))
    }

    #[inline]
    pub(crate) fn realm_intrinsics(&self, vm: &Vm) -> Intrinsics {
        let rid = vm.current_realm();
        if rid.0 != 0 {
            if let Some(ir) = self.frames.isolated_realms.get(&rid) {
                return ir.intrinsics;
            }
        }
        self.intrinsics.unwrap()
    }

    /// A document keeps the realm it is first wrapped in: the one of the constructor
    /// or method that made it. A frame's document takes its window's realm, once
    /// that window exists, and keeps it after the frame has moved on.
    fn bind_document_realm(&mut self, vm: &Vm, doc: NodeId) {
        if doc == self.page.doc || self.documents.realms.contains_key(&doc) { return; }
        let rid = match self.frames.by_doc.get(&doc).and_then(|iframe| self.frames.by_iframe.get(iframe)) {
            Some(frame) => frame.js.map(|js| js.realm_id),
            None => Some(vm.current_realm()),
        };
        if let Some(rid) = rid { self.documents.realms.insert(doc, rid); }
    }

    pub fn wrap_node(&mut self, vm: &mut Vm, n: NodeId) -> JsValue {
        if self.page.dom.node(n).is_some_and(|node| node.is_document()) { self.bind_document_realm(vm, n); }
        // A live wrapper keeps its identity and prototype across moves and adoption.
        // Only a new wrapper needs the owner document and interface lookup.
        if let Some(obj) = self.wrapper(n, WrapperKind::Node) { return JsValue::from_obj(obj); }
        let proto = match &self.page.dom.node(n).expect("live DOM node").data {
            NodeData::Document {..} if self.documents.xml_documents.contains(&n) => "XMLDocument",
            // `new Document()` and XML parses stay plain `Document`s.
            NodeData::Document {..} if self.documents.xml.contains(&n) => "Document",
            NodeData::Document {..} => "HTMLDocument", NodeData::Doctype(_) => "DocumentType",
            NodeData::Text(_) if self.documents.cdata.contains(&n) => "CDATASection",
            NodeData::Comment(_) if self.documents.instructions.contains_key(&n) => "ProcessingInstruction",
            NodeData::Fragment {..} if self.attrs.nodes.contains_key(&n) => "Attr",
            NodeData::Fragment {..} => "DocumentFragment", NodeData::ShadowRoot {..} => "ShadowRoot", NodeData::Text(_) => "Text",
            NodeData::Comment(_) => "Comment",
            // An upgraded custom element's wrapper keeps its class's prototype.
            NodeData::Element(e) if e.ns == Namespace::Html && e.custom_defined => {
                let rid = self.doc_realm_id(self.owner_document(n));
                let fallback = self.proto_for_realm(rid, "HTMLElement");
                let proto = self.element_definition(n).map_or(fallback, |d| d.proto);
                return self.alloc_wrapper(vm, n, Node, WrapperKind::Node, proto);
            }
            NodeData::Element(e) => crate::html_interfaces::element_proto_name(self, n, e),
        };
        let rid = self.documents.node_realms.get(&n).copied().unwrap_or_else(|| self.doc_realm_id(self.owner_document(n)));
        let proto_obj = self.proto_for_realm(rid, proto);
        self.alloc_wrapper(vm, n, Node, WrapperKind::Node, proto_obj)
    }

    /// `el.style`: one Proxy per element over a `CSSStyleDeclaration`, so
    /// every supported property reads and writes the `style` attribute.
    pub fn wrap_style(&mut self, vm: &mut Vm, n: NodeId) -> JsValue {
        if let Some(obj) = self.wrapper(n, WrapperKind::Style) { return JsValue::from_obj(obj); }
        let target = self.alloc(vm, CssStyleDecl, u64::from(n.0.get()), vec![]);
        vm.temp_roots.push(target);
        let handler = self.realm_intrinsics(vm).style_handler;
        let proxy = vm.alloc_proxy(target.as_obj(), Some(handler), false, false);
        vm.temp_roots.pop();
        self.cache_wrapper(n, WrapperKind::Style, proxy);
        JsValue::from_obj(proxy)
    }

    pub fn wrap_owner(&mut self, vm: &mut Vm, n: NodeId, class: HostClass, proto: &str) -> JsValue {
        let kind = match class {
            HostClass::CanvasContext2d => WrapperKind::CanvasContext,
            // A document or shadow root has no `style` of its own.
            HostClass::StyleSheetList => WrapperKind::Style,
            _ => unreachable!(),
        };
        if let Some(obj) = self.wrapper(n, kind) { return JsValue::from_obj(obj); }
        let proto = self.proto(vm, proto);
        self.alloc_wrapper(vm, n, class, kind, proto)
    }

    fn alloc_wrapper(&mut self, vm: &mut Vm, n: NodeId, class: HostClass, kind: WrapperKind, proto: ObjId) -> JsValue {
        let mut obj = vm.alloc_host_object(Some(proto), self.class_id(class), u64::from(n.0.get()), vec![]);
        let document = class == Node && self.page.dom.node(n).is_some_and(|node| node.is_document());
        let exotic = if document {
            let realm = self.doc_realm_id(n);
            crate::frame_proxy::install_document_location(vm, self, obj, realm);
            (!self.documents.xml.contains(&n)).then(|| self.realm_intrinsics(vm).document_handler)
        } else {
            self.page.dom.element_data(n).filter(|_| class == Node).and_then(|e| {
                if e.is_html("select") { Some(self.realm_intrinsics(vm).select_handler) }
                else { e.is_html("form").then(|| self.realm_intrinsics(vm).form_handler) }
            })
        };
        if let Some(handler) = exotic {
            vm.temp_roots.push(JsValue::from_obj(obj));
            let proxy = vm.alloc_platform_proxy(obj, handler);
            vm.temp_roots.pop();
            obj = proxy;
        }
        self.cache_wrapper(n, kind, obj);
        JsValue::from_obj(obj)
    }

    pub(crate) fn wrapper(&self, n: NodeId, kind: WrapperKind) -> Option<ObjId> {
        let obj = self.node_wrappers.get(&n)?.objects[kind as usize];
        (obj != ObjId::NONE).then_some(obj)
    }

    pub(crate) fn cache_wrapper(&mut self, n: NodeId, kind: WrapperKind, obj: ObjId) {
        let slot = &mut self.node_wrappers.entry(n).or_default().objects[kind as usize];
        debug_assert_eq!(*slot, ObjId::NONE);
        // Adding a pin cannot make a previous no-op reap productive.
        // Finalization advances finalized_host_seq before removing the pin.
        *slot = obj;
    }

    pub(crate) fn last_query(&self, root: NodeId, kind: &crate::collections_js::LiveCollectionKind) -> Option<ObjId> {
        let last = self.node_wrappers.get(&root)?.last_query.as_ref()?;
        (last.0 == *kind).then_some(last.2)
    }

    pub(crate) fn set_last_query(&mut self, root: NodeId, kind: crate::collections_js::LiveCollectionKind, id: u64, obj: ObjId) {
        self.node_wrappers.entry(root).or_default().last_query = Some(Box::new((kind, id, obj)));
        self.bump_reap_epoch();
    }

    pub(crate) fn note_collection_slot(&mut self, root: NodeId, slot: u8) {
        self.node_wrappers.entry(root).or_default().collection_slots |= 1 << slot;
    }

    fn remove_wrapper(&mut self, node: NodeId, kind: WrapperKind) {
        self.clear_wrapper(node, |row| row.objects[kind as usize] = ObjId::NONE);
    }

    fn clear_wrapper(&mut self, node: NodeId, clear: impl FnOnce(&mut NodeWrappers)) {
        if let std::collections::hash_map::Entry::Occupied(mut entry) = self.node_wrappers.entry(node) {
            let row = entry.get_mut();
            clear(row);
            if row.collection_slots == 0 && row.objects == [ObjId::NONE; 8] && row.last_query.is_none() {
                entry.remove();
            }
        }
    }

    fn class_id(&self, class: HostClass) -> HostClassId {
        HostClassId(self.first_class.expect("host classes installed") + class as u32)
    }

    pub fn host_class(&self, id: HostClassId) -> Option<HostClass> {
        let index = id.0.checked_sub(self.first_class?)?;
        CLASSES.get(index as usize).map(|&(class, _)| class)
    }
    pub fn alloc(&self, vm: &mut Vm, class: HostClass, id: u64, internal: Vec<JsValue>) -> JsValue {
        self.alloc_with_proto(vm,class,self.proto(vm, CLASSES[class as usize].1),id,internal)
    }
    pub fn alloc_with_proto(&self, vm: &mut Vm, class: HostClass, proto: ObjId, id: u64, internal: Vec<JsValue>) -> JsValue {
        JsValue::from_obj(vm.alloc_host_object(Some(proto), self.class_id(class), id, internal))
    }
    pub fn fresh_id(&mut self) -> u64 { self.next_id += 1; self.next_id }

    /// Allocates a unique nonzero animation engine tag for a child frame document.
    pub(crate) fn alloc_anim_engine_tag(&mut self) -> u32 {
        self.next_anim_engine_tag = self.next_anim_engine_tag.wrapping_add(1);
        if self.next_anim_engine_tag == 0 {
            self.next_anim_engine_tag = 1;
        }
        self.next_anim_engine_tag
    }

    pub(crate) fn anim_owner(&self, anim_id: u64) -> AnimOwner {
        let tag = (anim_id >> 32) as u32;
        if tag == 0 {
            return AnimOwner::Root;
        }
        if let Some(scope) = self.vt_anim_scope(tag) { return AnimOwner::ViewTransition(scope); }
        self.frames.by_iframe.iter()
            .find(|(_, f)| f.render.animations.id_tag() == tag)
            .map_or(AnimOwner::Detached, |(&iframe, _)| AnimOwner::Frame(iframe))
    }

    pub(crate) fn anim_owner_of_doc(&self, doc: NodeId) -> AnimOwner {
        if doc == self.page.doc {
            return AnimOwner::Root;
        }
        self.frames.frame_of_doc(doc).map_or(AnimOwner::Detached, AnimOwner::Frame)
    }

    pub(crate) fn anim_owner_of_node(&self, node: NodeId) -> AnimOwner {
        self.anim_owner_of_doc(self.owner_document(node))
    }

    pub(crate) fn anim_engine(&self, owner: AnimOwner) -> Option<&crate::anim_runtime::AnimationEngine> {
        match owner {
            AnimOwner::Root => Some(&self.animations),
            AnimOwner::Frame(iframe) => self.frames.by_iframe.get(&iframe).map(|f| &f.render.animations),
            AnimOwner::ViewTransition(scope) => self.vt_engine(scope),
            AnimOwner::Detached => None,
        }
    }

    pub(crate) fn anim_engine_mut(&mut self, owner: AnimOwner) -> Option<&mut crate::anim_runtime::AnimationEngine> {
        match owner {
            AnimOwner::Root => Some(&mut self.animations),
            AnimOwner::Frame(iframe) => self.frames.by_iframe.get_mut(&iframe).map(|f| &mut f.render.animations),
            AnimOwner::ViewTransition(scope) => self.vt_engine_mut(scope),
            AnimOwner::Detached => None,
        }
    }

    fn child_animations(&self) -> impl Iterator<Item = &crate::anim_runtime::AnimationEngine> {
        self.frames.by_iframe.iter().filter_map(|(&iframe, f)| {
            (f.active && f.remote.is_none() && self.is_in_active_doc(iframe)).then_some(&f.render.animations)
        })
    }

    pub(crate) fn has_active_animations(&self) -> bool {
        self.animations.has_active() || self.child_animations().any(|a| a.has_active())
    }

    pub(crate) fn animation_demand(&self, frame: Option<u64>) -> crate::anim_runtime::FrameDemand {
        use crate::anim_runtime::FrameDemand;
        if self.animations.has_events() || self.animations.has_pending_tasks()
            || self.child_animations().any(|a| a.has_active() || a.has_events()) { return FrameDemand::Frame; }
        if !self.animations.has_active() { return FrameDemand::Idle; }
        crate::anim_patch::compositor_demand(self, frame)
    }

    pub fn unwrap_proxy_target(&self, vm: &Vm, value: JsValue, class: HostClass) -> JsValue {
        if let Some(obj) = value.as_obj() {
            if let Some(makepad_js::ProxyInfo { target: Some(t), handler: Some(h), .. }) = vm.proxy_info(obj) {
                let handler_matches = |i: Intrinsics| {
                    ((class == CssStyleDecl || class == HostClass::CssStyleRule) && i.style_handler == h)
                        || (class == HostClass::ComputedStyle && i.computed_style_handler == h)
                        || (class == DomTokenList && i.tokenlist_handler == h)
                        || (class == NamedNodeMap && i.namednodemap_handler == h)
                        || (class == HtmlCollection && i.collection_handler == h)
                        || (class == HostClass::Storage && i.storage_handler == h)
                        || (class == Node && (i.select_handler == h || i.form_handler == h || i.document_handler == h))
                };
                let matches = self.intrinsics.is_some_and(handler_matches)
                    || self.frames.isolated_realms.values().any(|ir| handler_matches(ir.intrinsics))
                    || (class == HostClass::EventTargetObj && self.media_playback.is_sblist_handler(h));
                if matches { return JsValue::from_obj(t); }
            }
        }
        value
    }
    pub fn try_id(&self, vm: &Vm, value: JsValue, class: HostClass) -> Option<u64> {
        let obj = value.as_obj()?;
        let (class_id, data_id) = vm.host_data(obj).or_else(|| {
            let target = self.unwrap_proxy_target(vm, value, class).as_obj()?;
            if target == obj { return None; }
            vm.host_data(target)
        })?;
        (class_id == self.class_id(class)).then_some(data_id)
    }

    pub fn receiver_id(&self,vm: &mut Vm,value: JsValue,class: HostClass) -> JsResult<u64> {
        self.try_id(vm,value,class).ok_or_else(||vm.type_error("Illegal invocation"))
    }

    pub fn node(&self, vm: &mut Vm, v: JsValue, class: HostClass) -> JsResult<NodeId> {
        let id = self.receiver_id(vm,v,class)?;
        Ok(NodeId(NonZeroU32::new(id as u32).expect("DOM node id")))
    }

    pub fn new_event(&mut self, vm: &mut Vm, kind: &str, mut event: LiveEvent) -> (u64, JsValue) {
        self.next_id += 1;
        let id = self.next_id;
        // Relative to the time origin of the window the event is made in, as that window's
        // `performance.now()` is.
        event.time_stamp = self.clock.coarsened_now() - self.sub.wiz.perf.origin_offset(vm.current_realm());
        event.is_mouse = crate::events_extra::is_mouse_event_class(kind);
        self.live_events.insert(id, event);
        let obj = vm.alloc_host_object(Some(self.proto(vm, kind)), self.class_id(Event), id, vec![]);
        let key = vm.atoms.intern("isTrusted");
        let trusted = self.realm_intrinsics(vm).event_trusted;
        vm.define_accessor(obj,key,trusted,true,PropFlags(PropFlags::ENUMERABLE));
        (id, JsValue::from_obj(obj))
    }

    /// The document of the window whose script runs.
    pub(crate) fn script_doc(&self) -> NodeId {
        self.frames.active_frame.and_then(|f| self.frames.by_iframe.get(&f)).map_or(self.page.doc, |f| f.doc)
    }
    pub(crate) fn active_doc_url(&self) -> &Url {
        self.frames.active_frame.and_then(|f| self.frames.by_iframe.get(&f).map(|s| &s.url)).unwrap_or(&self.page.url)
    }
    pub fn console(&mut self, level: u8, message: String) {
        if self.webmcp.redact_console() { return self.console_event(level, "[redacted]".into()); }
        if level >= 2 && diag::diag_enabled() {
            diag::emit(format_args!("js-console kind=runtime level={level} doc={} msg={}", diag::sanitize_url(self.active_doc_url()), diag::sanitize_diag_text(&message, 180)));
        }
        self.console_event(level, message);
    }
    pub(crate) fn console_from_js(&mut self, level: u8, args: usize, message: String) {
        if self.webmcp.redact_console() { return self.console_event(level, "[redacted]".into()); }
        if level >= 2 && diag::diag_enabled() {
            let kind = if level == 2 { "console.warn" } else { "console.error" };
            diag::emit(format_args!("js-console kind={kind} level={level} doc={} args={args} len={}", diag::sanitize_url(self.active_doc_url()), message.len()));
        }
        self.console_event(level, message);
    }
    fn console_exception(&mut self, message: String, diagnostic: Option<String>) {
        if self.webmcp.redact_console() { return self.console_event(3, "[redacted]".into()); }
        if let Some(err) = diagnostic {
            diag::emit(format_args!("js-console kind=uncaught-exception level=3 doc={} err={err}", diag::sanitize_url(self.active_doc_url())));
        }
        self.console_event(3, message);
    }
    fn console_event(&mut self, level: u8, message: String) {
        self.events_out.push(RuntimeEvent::Page(PageEvent::Console { level, message }));
    }

    fn trace_component(&mut self,tr:&mut GcTracer<'_>,n:NodeId){
        // The root pass covers every connected edge. Template contents,
        // attributes and foreign documents still need their owner.
        if self.page.dom.is_connected(self.page.doc, n) { return; }
        if let Some(el)=self.attrs.nodes.get(&n).and_then(|a|a.element){ self.mark_node(tr,el); }
        let owner=self.owner_document(n);
        if owner!=self.page.doc{self.mark_node(tr,owner);}
        let root=arena_root(&self.page.dom,n);
        if root!=self.page.doc && self.marked_detached_roots.insert(root){
            for n in component(&self.page.dom,root){self.mark_node(tr,n);}
        }
    }

    fn mark_node(&self, tracer: &mut GcTracer<'_>, node: NodeId) {
        self.mark_dom_edges(tracer, TraceNodes::One(node));
    }

    fn mark_dom_edges(&self, tracer: &mut GcTracer<'_>, nodes: TraceNodes<'_>) {
        nodes.visit(&self.node_wrappers, |node, row| {
            for &obj in &row.objects {
                if obj != ObjId::NONE { tracer.mark_obj(obj); }
            }
            if let Some(last) = &row.last_query { tracer.mark_obj(last.2); }
            let mut slots = row.collection_slots;
            while slots != 0 {
                let slot = slots.trailing_zeros() as u8;
                slots &= slots - 1;
                if let Some(&obj) = self.cached_collections.get(&(node, slot)) { tracer.mark_obj(obj); }
            }
        });
        nodes.visit(&self.canvases, |_, surface| {
            for id in surface.gradient_ids() {
                if let Some((obj, _)) = self.gradients.get(&id) { tracer.mark_obj(*obj); }
            }
            for id in surface.filter_ids() {
                if let Some((obj, _)) = self.canvas_filters.get(&id) { tracer.mark_obj(*obj); }
            }
        });
        nodes.visit(&self.documents.template_docs, |_, &doc| {
            if let Some(obj) = self.wrapper(doc, WrapperKind::Node) { tracer.mark_obj(obj); }
        });
        nodes.visit(&self.documents.ready_promises, |_, row| {
            for promise in row.iter().flatten() { promise.trace(tracer); }
        });
        nodes.visit(&self.attrs.chosen_files, |_, chosen| chosen.trace(tracer));
        match nodes {
            TraceNodes::One(n) => self.events.trace_node(&self.page.dom, n, tracer),
            TraceNodes::Document(dom, doc) => {
                for id in dom.listeners_in_document(doc) { self.events.trace(id, tracer); }
            }
        }
        nodes.visit(&self.observer_by_target, |_, objects| {
            for &obj in objects { tracer.mark_obj(obj); }
        });
        // A shadow root's adopted sheets live as long as the root does, so a
        // detached root that only its sheets reference is collected.
        nodes.visit(&self.shadow.shadow_adopted, |_, sheets| {
            for &(obj, _) in sheets { tracer.mark_obj(obj); }
        });
    }
}

impl Drop for WebHost {
    fn drop(&mut self) {
        self.abort_websockets();
        self.send_deferred_fetches(true);
        self.revoke_document_blobs();
        self.media_playback.close_all(&mut self.events_out, &mut self.page.pictures.videos);
        self.sub.shutdown();
    }
}

/// The typical ancestor-walk length that sizes the GC's choice between a document
/// DFS and per-node walks.
const ANCESTOR_WALK_DEPTH: usize = 16;

impl HostTraceHook for WebHost {
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> { Some(self) }
    fn host_extension_mut(&mut self, t: std::any::TypeId) -> Option<&mut dyn std::any::Any> { self.gpu3d.extension(t) }
    fn mark_host_roots(&mut self, tr: &mut GcTracer<'_>) {
        self.marked_detached_roots.clear();
        // One DFS when the tree changed since the last GC, then O(1) per node below; with
        // few wrapped nodes in a big tree their ancestor walks (the fallback) cost less.
        let doc = self.page.doc;
        let wrapped = self.node_wrappers.len() + self.shadow.shadow_adopted.len();
        if wrapped.saturating_mul(ANCESTOR_WALK_DEPTH) >= self.page.dom.node_count() {
            self.page.dom.refresh_in_document_cache(doc);
        }
        self.observer_by_target.clear();
        for (id, obs) in &self.observers {
            if self.page.dom.observer_pending(*id) || !obs.extra_records.is_empty()
                || obs.configs.keys().any(|&n| self.page.dom.is_in_document(doc, n))
            {
                obs.trace(tr);
            } else {
                // Only an unrooted observer needs to be reached through its targets.
                for &n in obs.configs.keys() { self.observer_by_target.entry(n).or_default().push(obs.obj); }
            }
        }
        for obs in self.resize_observers.values() {
            for &n in &obs.targets {
                if obs.awaits_zero(n) || self.is_in_active_doc(n) {
                    obs.trace(tr);
                    self.mark_node(tr, n);
                } else {
                    // A detached node held by script can be reattached and observed again.
                    self.observer_by_target.entry(n).or_default().push(obs.obj);
                }
            }
        }
        self.webmcp.trace(tr);
        self.trace_root_protos(tr);
        if let Some(obj) = self.navigator_obj { tr.mark_obj(obj); }
        for &v in &self.nav_slots { tr.mark_value(v); }
        self.timers.trace(tr);
        if let Some(location) = self.location { tr.mark_obj(location); }
        for &atom in self.window_slots.atoms() { tr.mark_atom(atom); }
        if let Some(i) = &self.intrinsics { i.trace(tr); }
        for &(_,f,_) in self.raf_queue.iter().chain(&self.raf_running) { tr.mark_obj(f); }
        for f in self.pending_fetches.values() { f.trace(tr); }
        for query in self.media_queries.values().filter(|q| q.onchange.is_some() || !q.listeners.is_empty()) {
            query.trace(tr);
        }
        for socket in self.websockets.values().filter(|s| s.keep_alive()) { tr.mark_obj(socket.obj); }
        for reader in self.host_readers.values().filter(|r| r.keep_alive()) { tr.mark_obj(reader.obj); }
        self.xhrs.trace_active(tr);
        self.modules.trace(tr);
        for (_, cap) in &self.documents.firing_content_loaded {
            if let Some(cap) = cap { cap.trace(tr); }
        }
        self.fonts.trace(tr);
        self.shadow.trace(tr);
        self.custom_elements.trace(tr);
        self.frames.trace(tr);
        self.media.trace(tr); self.media_playback.trace(tr);
        self.web_anim.trace(tr); self.writable_streams.trace_all_pipes(tr); self.gpu3d.mark_roots(tr); self.sub.mark_roots(tr);
        self.smooth_scrolls.trace(tr);
        for &obj in &self.firing_aborts { tr.mark_obj(obj); }
        for timer in &self.abort_timeouts { tr.mark_obj(timer.signal_obj); }
        for obs in self.intersection_observers.values() {
            if !obs.pending_entries.is_empty() || obs.targets.iter().any(|t| self.is_in_active_doc(t.node)) { obs.trace(tr); }
        }
        for status in self.permissions.awaited(self) { tr.mark_obj(status); }
        for check in self.cookie_watch.active_checks(self) { tr.mark_obj(check); }
        if let Some((_,obj)) = self.selected_range { tr.mark_obj(obj); }
        self.events.trace_window(tr);
        for task in &self.page.dom_tasks {
            if let crate::events_extra::DomTask::Rejection { promise, reason, .. } = task {
                tr.mark_obj(*promise);
                tr.mark_value(*reason);
            }
        }
        for &node in &self.events.toggling { self.events.trace_node(&self.page.dom, node, tr); }
        let pins = self.pinned_roots();
        self.mark_dom_edges(tr, TraceNodes::Document(&self.page.dom, doc));
        for root in pins {
            if root != self.page.doc && self.marked_detached_roots.insert(root) {
                for n in component(&self.page.dom,root) { self.mark_node(tr,n); }
            }
        }
    }

    fn trace_host_object(&mut self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        use HostClass::*;
        if self.frames.retired.is_anchor(class) { return self.trace_anchor(id, tr); }
        let host_class = self.host_class(class);
        match host_class {
            None => if !self.sub.trace_object(class, id, tr) {
                self.gpu3d.trace_object(class, id, tr);
            },
            Some(DomImplementation | StaticRange | StaticNodeList | TextMetrics | TextCluster | ShapedText | GlyphRun | CaretPosition | MutationRecord | Screen | Crypto) => {},
            Some(Traversal) => if let Some(w) = self.traversals.get(&id) {
                for n in w.nodes() { self.trace_component(tr, n); }
            },
            Some(Range) => if let Some(range) = self.ranges.get(&id) {
                for p in [range.start,range.end] { self.trace_component(tr,p.node); }
            },
            Some(ElementInternals) => if let Some(i) = self.custom_elements.internals.get(&crate::shadow_js::node_id(id)) { i.trace(tr); },
            Some(OpaqueRange) => if let Some(n) = self.value_ranges.get(&id).and_then(|r| r.node) { self.trace_component(tr,n); },
            Some(Event) => if let Some(event) = self.live_events.get(&id) { event.trace(self,tr); },
            Some(AbortSignal) => {
                if let Some(s) = self.host_aborts.get(&id) { s.trace(tr); }
                if let Some(list) = self.host_event_targets.get(&id) { for entry in list { tr.mark_obj(entry.callback); } }
            }
            Some(MediaQueryList) => if let Some(q) = self.media_queries.get(&id) { q.trace(tr); },
            Some(ResizeObserver | ResizeObserverEntry | ResizeObserverSize) => {},
            Some(WebSocket) => if let Some(s) = self.websockets.get(&id) { s.trace(tr); },
            Some(FileReader | EventTargetObj | Xhr) => {
                if host_class == Some(Xhr) { self.xhrs.trace(id,tr); }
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
                for n in o.root.iter().copied().chain(o.targets.iter().map(|t| t.node)).chain(o.pending_entries.iter().map(|r|r.target)) { self.mark_node(tr,n); }
            },
            Some(FormData) => if let Some(fd) = self.host_form_data.get(&id) { fd.trace(tr); },
            Some(KeyframeEffect) => if let Some(n) = self.web_anim.effect_target(id) { self.trace_component(tr, n); },
            Some(Blob | CanvasGradient | CanvasFilter | ConstructedStyleSheet | CustomElementRegistry | CssStyleSheet | CssRuleList | CssStyleRule | IdleDeadline | DomRectList | IntersectionObserverEntry | TimeRanges | MediaError | VideoPlaybackQuality | MediaCapabilities) => {},
            Some(Node | CssStyleDecl | StyleSheetList | DomTokenList | NamedNodeMap | DomStringMap | CanvasContext2d) => {
                let n = NodeId(NonZeroU32::new(id as u32).expect("node wrapper"));
                self.trace_component(tr,n);
            }
            Some(HtmlCollection) => if let Some(col) = self.collections.get(&id) {
                self.trace_component(tr, col.root);
            },
            Some(Url | UrlSearchParams | Headers | AbortController | Storage | Location | History |
                TextEncoder | TextDecoder | MutationObserver | ComputedStyle) => {}
        }
    }

    fn finalize_host_object(&mut self, class: HostClassId, id: u64) {
        if self.frames.retired.is_anchor(class) { return; }
        self.finalized_host_seq = self.finalized_host_seq.wrapping_add(1);
        use HostClass::*;
        let node = || NodeId(NonZeroU32::new(id as u32).expect("node wrapper"));
        match self.host_class(class) {
            None => if !self.sub.finalize_object(class, id) {
                self.gpu3d.finalize_object(class, id);
            },
            Some(Node) => { self.remove_wrapper(node(), WrapperKind::Node); self.events.forget_node(&mut self.page.dom,node()); }
            Some(CssStyleDecl | StyleSheetList) => self.remove_wrapper(node(), WrapperKind::Style),
            Some(DomStringMap) => self.remove_wrapper(node(), WrapperKind::Dataset),
            Some(CanvasContext2d) => self.remove_wrapper(node(), WrapperKind::CanvasContext),
            Some(WebSocket) => { self.websockets.remove(&id); }
            Some(CanvasGradient) => { self.gradients.remove(&id); }
            Some(CanvasFilter) => { self.canvas_filters.remove(&id); }
            Some(MediaQueryList) => { self.media_queries.remove(&id); }
            Some(ResizeObserver) => { self.resize_observers.remove(&id); }
            Some(ResizeObserverEntry | ResizeObserverSize) => {},
            Some(DomTokenList) => if id & UNCACHED_TOKEN_LIST == 0 { self.remove_wrapper(node(), WrapperKind::ClassList); },
            Some(NamedNodeMap) => self.remove_wrapper(node(), WrapperKind::Attributes),
            Some(HtmlCollection) => {
                if let Some(col) = self.collections.remove(&id) {
                    match col.kind {
                        crate::collections_js::LiveCollectionKind::Children => self.remove_wrapper(col.root, WrapperKind::Children),
                        crate::collections_js::LiveCollectionKind::ChildNodes => self.remove_wrapper(col.root, WrapperKind::ChildNodes),
                        other => if let Some(slot) = other.cache_slot() {
                            self.cached_collections.remove(&(col.root, slot));
                            self.clear_wrapper(col.root, |row| row.collection_slots &= !(1 << slot));
                        } else {
                            self.clear_wrapper(col.root, |row| { row.last_query.take_if(|last| last.1 == id); });
                        }
                    }
                }
            }
            Some(DomImplementation | StaticRange | StaticNodeList | ElementInternals | CaretPosition | MutationRecord | Screen | Crypto) => {},
            Some(Traversal) => {self.traversals.remove(&id);}
            Some(Range) => {self.ranges.remove(&id);}
            Some(OpaqueRange) => {self.value_ranges.remove(&id);}
            Some(TextMetrics | TextCluster | ShapedText | GlyphRun) => {self.text_objects.remove(&id);}
            Some(Event) => { self.live_events.remove(&id); }
            Some(AbortSignal) => { self.host_aborts.remove(&id); self.host_event_targets.remove(&id); self.events.target_owner_frame.remove(&id); }
            Some(Response) => { self.host_responses.remove(&id); }
            Some(TransformStreamDefaultController) => { self.transforms.remove(&id); }
            Some(ReadableStreamBYOBRequest | TransformStream | CompressionStream | DecompressionStream | TextEncoderStream | TextDecoderStream) => {},
            Some(ReadableStream) => {
                if let Some(mut stream) = self.host_streams.remove(&id) { stream.take_bytes(id, &mut self.host_aborts); }
            }
            Some(ReadableStreamReader) => { self.host_stream_readers.remove(&id); }
            Some(WritableStream) => { self.writable_streams.remove_stream(id); }
            Some(WritableStreamWriter) => { self.writable_streams.remove_writer(id); }
            Some(ReadableStreamController | WritableStreamController) => {}
            Some(FetchLaterResult) => self.deferred_fetches.finalize(id),
            Some(Headers) => { self.host_headers.remove(&id); }
            Some(Url) => { self.host_urls.remove(&id); }
            Some(UrlSearchParams) => { self.host_params.remove(&id); }
            Some(Blob) => { self.host_blobs.remove(&id); }
            Some(FormData) => { self.host_form_data.remove(&id); }
            Some(FileReader) => { self.host_readers.remove(&id); self.host_event_targets.remove(&id); self.events.target_owner_frame.remove(&id); }
            Some(Xhr) => { self.xhrs.forget(id); self.host_event_targets.remove(&id); self.events.target_owner_frame.remove(&id); }
            Some(FontFace) => self.fonts.finalize(id),
            Some(FontFaceSet | CustomElementRegistry | CssRuleList | CssStyleRule | IdleDeadline | DomRectList | IntersectionObserverEntry) => {},
            Some(ConstructedStyleSheet) => { self.shadow.sheets.remove(&id); }
            Some(CssStyleSheet) => { self.sheet_to_obj.remove(&node()); }
            Some(Request) => { self.host_requests.remove(&id); }
            Some(PairIterator) => { self.host_iters.remove(&id); }
            Some(EventTargetObj) => { self.host_event_targets.remove(&id); self.permissions.finalize(id); self.events.target_owner_frame.remove(&id); self.web_anim.finalize_target(id); self.media_playback.finalize_target(id); }
            Some(TimeRanges) => { self.media_playback.time_ranges.remove(&id); } Some(MediaError) => { self.media_playback.media_errors.remove(&id); } Some(VideoPlaybackQuality) => { self.media_playback.playback_qualities.remove(&id); } Some(MediaCapabilities) => {}
            Some(KeyframeEffect) => { self.web_anim.finalize_effect(id); }
            Some(IntersectionObserver) => { self.intersection_observers.remove(&id); }
            Some(TextDecoder) => { self.host_decoders.remove(&id); }
            Some(MutationObserver) => {
                self.page.dom.disconnect_observer(ObserverId(id)); self.observers.remove(&ObserverId(id));
            }
            Some(AbortController | Storage | Location | History | TextEncoder | ComputedStyle) => {}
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

pub(crate) fn report_throw(cx: &mut JsContext, value: JsValue) -> JsResult<()> {
    let diagnostic = if diag::diag_enabled() { Some(with_host(cx, |vm, h| Ok(crate::session_ext::format_diag_exception(vm, h, value)))?) } else { None };
    let message = match format_value(cx,value) {
        Ok(s) => s, Err(JsException::Thrown(_)) => "uncaught exception".into(), Err(e) => return Err(e),
    };
    with_host(cx, |_,host| { host.js_errors += 1; host.console_exception(message, diagnostic); Ok(()) })
}

/// The next frame structure generation; process-wide so no two lists share one.
static NEXT_STRUCTURE_GEN: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_structure_gen() -> u64 {
    NEXT_STRUCTURE_GEN.fetch_add(1, Ordering::Relaxed)
}

/// Per-document spatial & windowed-paint cache stored on `WebHost`.
pub(crate) struct PaintCache {
    index: Option<PaintIndex>,
    pub(crate) windowed: Option<WindowedDisplayList>,
    /// What has changed since the site emitted its scene. Absent without an
    /// incremental base, including in standalone sessions.
    pub(crate) scene: Option<Box<crate::site_host::ScenePaint>>,
    /// Last opacity requested for each retained item before the next frame.
    pub(crate) pending_opacity: HashMap<usize, f32>,
    /// The list last built, kept (moved, never cloned) when `windowed` is dropped, so the
    /// session can show it until the next build and compare a rebuild against it.
    previous: Option<DisplayList>,
    pub(crate) layout_gen: u64,
    /// Bumped whenever a box, its transform, a scroll extent or an inner scroll may have moved:
    /// what wheel regions, nested scrollers and intersection observers derive from.
    pub(crate) geometry_gen: u64,
    pub(crate) inner_scroll_dirty: bool,
    /// During animation sampling only, the generation already presented by a site host.
    pub(crate) sampling_frame: Option<u64>,
    pub(crate) pseudo_filters: Option<PseudoFilters>,
    pub(crate) attr_invalidator: Option<AttrInvalidator>,
    /// The rule indices and source fingerprints the inline `<svg>`s are synced with.
    pub(crate) svg: crate::svg_embed::SvgRenderCache,
    /// Ordered list of inline `<svg>` nodes that currently contribute referable `<defs>` to `DOC_DEFS`.
    pub(crate) doc_defs_order: Vec<NodeId>,
    /// The shapes of the inline `<svg>` a hit test or a rectangle was last asked of.
    pub(crate) svg_outlines: crate::svg_geometry::Outlines,
    /// Bumped each time a list changes beyond its scroll offsets.
    pub(crate) structure_gen: u64,
}

impl Default for PaintCache {
    fn default() -> Self {
        Self {
            index: None, windowed: None, scene: None, pending_opacity: HashMap::new(), previous: None, layout_gen: 0, geometry_gen: 0, inner_scroll_dirty: false, sampling_frame: None,
            pseudo_filters: None, attr_invalidator: None, svg: Default::default(),
            doc_defs_order: Vec::new(), svg_outlines: Default::default(), structure_gen: next_structure_gen(),
        }
    }
}

impl PaintCache {
    /// Temporarily moves out the cached `PaintIndex` so callers can borrow the rest of `WebHost`
    /// without cloning the spatial index; restore via [`Self::restore_index`].
    pub(crate) fn take_index(&mut self) -> Option<PaintIndex> {
        self.index.take()
    }

    pub(crate) fn restore_index(&mut self, index: PaintIndex) {
        self.index = Some(index);
    }

    pub(crate) fn restack_opacity(&mut self, tree: &PaintableTree, changed: &[usize]) {
        if changed.is_empty() { return; }
        let index = self.take_index();
        self.invalidate_layout();
        if let Some(mut index) = index {
            if index.restack_opacity(tree, changed) { self.restore_index(index); }
        }
    }

    /// Call after `paint_tree` is rebuilt by layout.
    pub(crate) fn invalidate_layout(&mut self) {
        self.index = None;
        self.scene = None;
        self.drop_window();
        self.inner_scroll_dirty = false;
        self.layout_gen = self.layout_gen.wrapping_add(1);
        self.geometry_gen = self.geometry_gen.wrapping_add(1);
    }

    /// Incrementally refreshes `PaintIndex` for locally relaid-out subtrees (`O(|subtree| + depth)`),
    /// dropping only the cached windowed display list without rebuilding the whole spatial index.
    pub(crate) fn refresh_index_subtrees(&mut self, tree: &PaintableTree, roots: &[usize]) {
        self.refresh_index(tree, roots);
        if let Some(scene) = self.scene.as_mut() {
            for &root in roots { scene.subtree(tree, root); }
        }
        self.drop_window();
        self.inner_scroll_dirty = false;
        self.geometry_gen = self.geometry_gen.wrapping_add(1);
    }

    /// The empty absolute leaf moved, with its old and new projected
    /// bounds both inside the same containing block.
    pub(crate) fn refresh_index_position(&mut self, tree: &PaintableTree, root: usize) {
        self.refresh_index(tree, &[root]);
        if let Some(scene) = self.scene.as_mut() { scene.positioned(tree, root); }
        self.drop_window();
        self.moved_geometry();
    }

    /// Refreshes the `PaintIndex` bounds of the subtrees at `roots` and their ancestors in place.
    pub(crate) fn refresh_index(&mut self, tree: &PaintableTree, roots: &[usize]) {
        if let Some(index) = self.index.as_mut() {
            for &root in roots {
                index.refresh_subtree(tree, root);
            }
        }
    }

    /// Call when paint-only fields (form controls, paint-only `:hover`) mutate `paint_tree`
    /// without changing layout geometry or stacking structure. Skip it when no box the change
    /// touched paints inside the frame's window, before or after: the list stays, so a frame in
    /// the window shows it unchanged and one leaving the window builds anew.
    pub(crate) fn invalidate_paint(&mut self) {
        self.scene = None;
        self.drop_window();
    }

    /// Call when a change in place moved a box (its transform), a scroll extent or a frame's
    /// tree, besides [`Self::invalidate_paint`] when it shows.
    pub(crate) fn moved_geometry(&mut self) {
        self.geometry_gen = self.geometry_gen.wrapping_add(1);
    }

    /// Whether paint box `i` and all it paints leave the frame window's pixels as they are
    /// (see [`PaintIndex::paints_nothing_in`]); `false` without a window or a current index.
    pub(crate) fn paints_nothing_in_window(&self, tree: &PaintableTree, i: usize) -> bool {
        match (&self.index, &self.windowed) {
            (Some(index), Some(win)) => index.paints_nothing_in(tree, i, win.window_rect),
            _ => false,
        }
    }

    /// Call when an inner scroll container's `scroll_offset` changes (keeps `PaintIndex`!).
    pub(crate) fn invalidate_inner_scroll(&mut self) {
        self.drop_window();
        self.inner_scroll_dirty = true;
        self.geometry_gen = self.geometry_gen.wrapping_add(1);
    }

    /// Drops the window, keeping its list as the one shown until the next build.
    pub(crate) fn drop_window(&mut self) {
        self.pending_opacity.clear();
        if let Some(win) = self.windowed.take() {
            self.previous = Some(win.list);
        }
    }

    /// Shows `list` instead of the list of `tree`, until the next [`Self::invalidate_paint`]. The
    /// window stays that of the tree, for what reads where the page is.
    pub(crate) fn show_in_place(&mut self, tree: &PaintableTree, list: DisplayList) -> FrameChange {
        let mut win = match self.windowed.take() {
            Some(win) => win,
            None => build_display_list_windowed(tree, self.ensure_index(tree), list.viewport, overscan_for(list.viewport)),
        };
        let shown = std::mem::replace(&mut win.list, list);
        self.previous.get_or_insert(shown);
        // It is never shifted: every frame comes with its own.
        win.has_fixed_bg_in_window = true;
        self.windowed = Some(win);
        self.pending_opacity.clear();
        self.structure_gen = next_structure_gen();
        FrameChange::Rebuilt
    }

    /// Keep the last published frame intact until the frame is built. A subsequent
    /// invalidation must still compare the rebuilt list with what was actually shown.
    pub(crate) fn queue_opacity(&mut self, node: usize, opacity: f32) -> bool {
        let Some(slot) = self.windowed.as_ref().and_then(|win| win.opacity_slot(node)) else { return false };
        self.pending_opacity.insert(slot, opacity);
        true
    }

    /// The windowed list of the last frame built, with its window and shift metadata.
    pub(crate) fn windowed(&self) -> Option<&WindowedDisplayList> {
        self.windowed.as_ref()
    }

    /// The list of the last frame built (or carried over from the previous document).
    pub(crate) fn frame_list(&self) -> Option<&DisplayList> {
        self.windowed.as_ref().map(|w| &w.list).or(self.previous.as_ref())
    }

    /// The items of the frame just built, for pictures made after them.
    pub(crate) fn frame_items_mut(&mut self) -> Option<&mut Vec<DisplayItem>> { self.windowed.as_mut().map(|w| &mut w.list.items) }

    /// Moves the last frame's list out, for the next document's cache to carry.
    pub(crate) fn take_frame_list(&mut self) -> Option<DisplayList> {
        self.pending_opacity.clear();
        self.windowed.take().map(|w| w.list).or_else(|| self.previous.take())
    }

    /// Starts a new document's cache with the list the previous document showed.
    pub(crate) fn carry_frame_list(&mut self, list: Option<DisplayList>) {
        if self.windowed.is_none() {
            self.previous = list;
        }
    }

    /// After a [`FrameChange::Rebuilt`]: whether the new list equals the one before it
    /// (a full comparison, paid only on rebuilds).
    pub(crate) fn rebuilt_matches_previous(&self) -> bool {
        self.previous.is_some() && self.previous.as_ref() == self.windowed.as_ref().map(|w| &w.list)
    }

    /// Drops the previous list once a current one is built.
    pub(crate) fn release_previous(&mut self) {
        if self.windowed.is_some() {
            self.previous = None;
        }
    }

    /// Returns the cached `PaintIndex`, building it lazily on first access after layout.
    pub(crate) fn index_for(&mut self, tree: &makepad_web_layout::PaintableTree) -> &PaintIndex {
        self.index.get_or_insert_with(|| PaintIndex::build(tree))
    }

    /// Call when stylesheets or shadow style engines change.
    pub(crate) fn invalidate_hover_filter(&mut self) {
        self.pseudo_filters = None;
        self.attr_invalidator = None;
        self.svg.invalidate_rules();
    }

    pub(crate) fn ensure_index<'a>(&'a mut self, tree: &makepad_web_layout::PaintableTree) -> &'a PaintIndex {
        if self.index.is_none() {
            self.index = Some(PaintIndex::build(tree));
        }
        self.index.as_ref().expect("index initialized")
    }
}

/// Overscan margin around the visible viewport: three quarters of a viewport vertically
/// (384..640 px), so the browser's compositor can scroll a whole flick ahead of a busy page
/// without showing anything the list does not cover, and typical scroll ticks stay inside
/// the cached window for O(1) `shift_scroll`.
pub(crate) fn overscan_for(viewport: Size) -> Size {
    let ox = (viewport.width * 0.25).clamp(128.0, 384.0);
    let oy = (viewport.height * 0.75).clamp(384.0, 640.0);
    Size::new(ox, oy)
}
