#![forbid(unsafe_code)]
//! DOM listeners and synchronous dispatch across the window and node path.
use crate::js_host::{accessor,arg,field,member,method,node_receiver,report_throw,host_parts, with_host,HostClass,WebHost};
use crate::fetch_js::{attach_abort_hook,parse_signal_opt,AbortHook};
use crate::tree_build::{dom_node, layout_id, Styles, PSEUDO_ID_BASE};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{PropFlags,GcTracer,JsContext,JsException,JsValue,NativeCallback,ObjId};
use makepad_web_css::{map_point, resolve_transform_matrix, Display, FastSet, Overflow, Position, PropId, TransformOp, VisualBox};
use makepad_web_dom::{composed_path_for,Dom,Event,EventDispatch,EventPathStep,EventPhase,ListenerId,ListenerOptions,Namespace,NodeHandle,NodeId};
use makepad_web_layout::{LayoutNodeId, PaintContent, PaintableTree};
use makepad_web_types::{Point, Rect, Size};
use std::collections::{HashMap, HashSet};
#[derive(Clone)]
enum Handler {
    Callback(ObjId), Attribute(String,Option<ObjId>),
    /// An attribute whose code the document's policies refused.
    Refused,
}
impl Handler {
    fn function(&self) -> Option<ObjId> {
        match self { Self::Callback(f) => Some(*f), Self::Attribute(_,f) => *f, Self::Refused => None }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum EventTargetKey {
    TopWindow,
    FrameWindow(NodeId),
    Node(NodeId),
}

#[derive(Clone)]
struct Entry {
    target: EventTargetKey,
    owner_frame: Option<NodeId>,
    kind: String,
    options: ListenerOptions,
    incumbent: Option<NodeHandle>,
    handler: Handler,
    inline: bool,
}

// Body and frameset forward the WindowEventHandlers mixin and six global handlers.
macro_rules! window_handlers {
    ($($kind:literal),+) => {
        const WINDOW_HANDLERS: &[&str] = &["load","error","resize","scroll","blur","focus",$($kind),+];

        fn install_window_handlers(vm: &mut Vm, h: &WebHost) {
            for owner in [vm.global,h.bootstrap_root_proto("HTMLBodyElement"),h.bootstrap_root_proto("HTMLFrameSetElement")] {
                event_handlers!(vm, owner; $($kind),+);
            }
        }
    };
}

fn window_handler(dom: &Dom, n: NodeId, kind: &str) -> bool {
    WINDOW_HANDLERS.contains(&kind) && dom.element_data(n).is_some_and(|e| e.is_html("body") || e.is_html("frameset"))
}

/// Install parser-created content handlers before the next author script or load.
pub(crate) fn parser_handlers(h: &mut WebHost) {
    let doc = h.page.doc;
    parser_handlers_for(h, doc);
}

pub(crate) fn parser_handlers_for(h: &mut WebHost, doc: NodeId) {
    let frame = h.frames.frame_of_doc(doc);
    let dom = &mut h.page.dom;
    let Some(html) = dom.document_element(doc) else { return };
    let Some(body) = dom.children(html).find(|&n| dom.element_data(n).is_some_and(|e| e.is_html("body") || e.is_html("frameset"))) else { return };
    for &kind in WINDOW_HANDLERS {
        if dom.has_attr(body, &format!("on{kind}")) && h.events.parsed.insert((body, kind)) {
            h.events.sync_attribute_for(dom, body, kind, true, frame);
        }
    }
}

#[derive(Default)]
pub(crate) struct EventState {
    /// Script depth before invoking a Web IDL callback, and its captured document.
    pub(crate) callback_context: Option<(usize, Option<NodeHandle>)>,
    pub(crate) click_in_progress: HashSet<NodeId>,
    pub(crate) toggling: HashSet<NodeId>,
    pub(crate) defer_dom_tasks: bool,
    parsed: HashSet<(NodeId,&'static str)>,
    /// Handlers that script set to `null`: their content attribute is not read again until it changes.
    cleared: HashSet<(NodeId,String)>,
    entries: HashMap<ListenerId,Entry>,
    functions: HashMap<(EventTargetKey,String,bool,ObjId),ListenerId>,
    idl: HashMap<(EventTargetKey,String),ListenerId>,
    window: Vec<ListenerId>,
    pub(crate) frame_windows: HashMap<NodeId, Vec<ListenerId>>,
    pub(crate) current_events: HashMap<ObjId, JsValue>,
    pub(crate) target_owner_frame: HashMap<u64, NodeId>,
    pub(crate) detached_frame_docs: HashSet<NodeId>,
    pub(crate) reporting_error: HashSet<ObjId>,
    /// Exceptions reported so far, whether or not a window `error` listener handled them.
    pub(crate) exceptions_reported: usize,
    next_id: u64,
}

impl EventState {
    pub fn trace_node(&self,dom: &Dom,n: NodeId,tr: &mut GcTracer<'_>) {
        for id in dom.iter_listener_ids(n) { self.trace(id,tr); }
    }
    pub(crate) fn trace(&self,id: ListenerId,tr: &mut GcTracer<'_>) {
        if let Some(f) = self.entries.get(&id).and_then(|e| e.handler.function()) { tr.mark_obj(f); }
    }
    pub fn trace_window(&self,tr: &mut GcTracer<'_>) {
        for &id in &self.window { self.trace(id,tr); }
        for list in self.frame_windows.values() {
            for &id in list { self.trace(id,tr); }
        }
        for (&w, &ev) in &self.current_events { tr.mark_obj(w); tr.mark_value(ev); }
        for &w in &self.reporting_error { tr.mark_obj(w); }
    }
    pub(crate) fn forget_frame(&mut self, dom: &mut Dom, iframe: NodeId) {
        if let Some(ids) = self.frame_windows.remove(&iframe) {
            for id in ids { self.remove(dom, id); }
        }
    }
    /// The elements of these frames are gone: no name leads to their windows any more, and the next
    /// frame may take the same id.
    pub(crate) fn forget_frames(&mut self, dom: &mut Dom, freed: &FastSet<NodeId>) {
        let gone: Vec<NodeId> = self.frame_windows.keys().copied().filter(|n| freed.contains(n)).collect();
        for iframe in gone { self.forget_frame(dom, iframe); }
    }
    fn window_listeners(&self, frame: Option<NodeId>) -> &[ListenerId] {
        match frame {
            None => &self.window,
            Some(f) => self.frame_windows.get(&f).map_or(&[], Vec::as_slice),
        }
    }

    pub(crate) fn window_listener_ids(&self, frame: Option<NodeId>, kind: &str) -> Vec<ListenerId> {
        let list = self.window_listeners(frame);
        [true, false].into_iter().flat_map(|capture| list.iter().copied().filter(move |id|
            self.entries.get(id).is_some_and(|l| l.kind == kind && l.options.capture == capture)
        )).collect()
    }

    /// The standard event name wins on this target even if its listeners are
    /// in a different phase. Keep the original name to restore after callbacks.
    fn phase_listeners(&self, live: &mut LiveEvent, ids: impl Iterator<Item = ListenerId> + Clone,
        capture: Option<bool>) -> (Vec<ListenerId>, Option<String>) {
        let ty = &mut live.event.event_type;
        let legacy = live.trusted.then(|| crate::events_extra::legacy_event_type(ty)).flatten()
            .filter(|_| !ids.clone().any(|id| self.entries.get(&id).is_some_and(|l| l.kind == *ty)));
        let name = legacy.unwrap_or(ty);
        let matching = ids.filter(|id| self.entries.get(id).is_some_and(|l|
            l.kind == name && capture.is_none_or(|c| l.options.capture == c))).collect::<Vec<_>>();
        let original = legacy.filter(|_| !matching.is_empty()).map(|name| std::mem::replace(ty, name.to_owned()));
        (matching, original)
    }

    pub(crate) fn remove(&mut self,dom: &mut Dom,id: ListenerId) {
        let Some(entry) = self.entries.remove(&id) else { return };
        match entry.target {
            EventTargetKey::Node(n) => { dom.remove_event_listener(n,&entry.kind,id,entry.options.capture); }
            EventTargetKey::TopWindow => { self.window.retain(|i| *i != id); }
            EventTargetKey::FrameWindow(f) => {
                if let Some(list) = self.frame_windows.get_mut(&f) { list.retain(|i| *i != id); }
            }
        }
        if entry.inline { self.idl.remove(&(entry.target,entry.kind)); }
        else if let Some(f) = entry.handler.function() { self.functions.remove(&(entry.target,entry.kind,entry.options.capture,f)); }
    }
    pub fn forget_node(&mut self,dom: &mut Dom,n: NodeId) {
        if !self.parsed.is_empty(){self.parsed.retain(|(node,_)| *node != n);}
        if !self.cleared.is_empty() { self.cleared.retain(|(node,_)| *node != n); }
        for id in dom.listener_ids(n) { self.remove(dom,id); }
    }
    /// Erases every listener and handler in the document `doc` and, when it is the one a window
    /// shows (`Some(None)` = the page's), at that window.
    pub(crate) fn erase_document(&mut self, dom: &mut Dom, doc: NodeId, window: Option<Option<NodeId>>) {
        let mut stack = vec![doc];
        while let Some(n) = stack.pop() {
            stack.extend(dom.children(n));
            stack.extend(dom.shadow_root(n));
            // Handler attributes survive document.open(). Do not let lazy
            // listener discovery reactivate them before the attribute changes.
            if let Some(el) = dom.element_data(n) {
                for kind in el.attrs.iter().filter_map(|a| a.name.strip_prefix("on")) {
                    self.cleared.insert((n, handler_kind(kind).to_owned()));
                }
            }
            for id in dom.listener_ids(n) { self.remove(dom, id); }
        }
        match window {
            Some(Some(frame)) => self.forget_frame(dom, frame),
            Some(None) => for id in std::mem::take(&mut self.window) { self.remove(dom, id); },
            None => {}
        }
    }
    fn add(&mut self,dom: &mut Dom,entry: Entry) -> ListenerId {
        self.next_id += 1;
        let id = ListenerId(self.next_id);
        match entry.target {
            EventTargetKey::Node(n) => { dom.add_event_listener(n,&entry.kind,id,entry.options); }
            EventTargetKey::TopWindow => { self.window.push(id); }
            EventTargetKey::FrameWindow(f) => { self.frame_windows.entry(f).or_default().push(id); }
        }
        if entry.inline { self.idl.insert((entry.target,entry.kind.clone()),id); }
        else if let Some(f) = entry.handler.function() { self.functions.insert((entry.target,entry.kind.clone(),entry.options.capture,f),id); }
        self.entries.insert(id,entry);
        id
    }

    pub fn sync_attribute_for(&mut self,dom: &mut Dom,n: NodeId,kind: &str,active_doc: bool,owner_frame: Option<NodeId>) {
        let kind = handler_kind(kind);
        let forwarded = window_handler(dom,n,kind);
        if forwarded {
            if !active_doc { return; }
            if let Some(&name) = WINDOW_HANDLERS.iter().find(|&&name| name == kind) { self.parsed.insert((n,name)); }
        } else {
            let name = handler_suffix(kind);
            if !global_handler(name) && !dom.element_data(n).is_some_and(|e| match name {
                "fullscreenchange" | "fullscreenerror" => true,
                "encrypted" | "waitingforkey" => e.is_html("audio") || e.is_html("video"),
                "begin" | "end" | "repeat" => e.ns == makepad_web_dom::Namespace::Svg,
                _ => false,
            }) { return; }
        }
        let target = if forwarded {
            owner_frame.map_or(EventTargetKey::TopWindow, EventTargetKey::FrameWindow)
        } else {
            EventTargetKey::Node(n)
        };
        let key = (target, kind.to_owned());
        let source = dom.get_attr(n,&handler_attr(kind)).map(str::to_owned);
        if !self.cleared.is_empty() { self.cleared.remove(&(n,kind.to_owned())); }
        if let Some(&id) = self.idl.get(&key) {
            if let Some(s) = source {
                let entry = self.entries.get_mut(&id).unwrap();
                entry.handler = Handler::Attribute(s,None);
                entry.owner_frame = owner_frame;
                entry.incumbent = None;
            } else { self.remove(dom,id); }
        } else if let Some(source) = source {
            self.add(dom,Entry { target:key.0,owner_frame,incumbent:None,kind:key.1,options:Default::default(),handler:Handler::Attribute(source,None),inline:true });
        }
    }

    fn discover(&mut self,dom: &mut Dom,n: NodeId,kind: &str,owner_frame: Option<NodeId>) {
        if handler_kind(kind) != kind { return; }
        if !window_handler(dom,n,kind) && !self.idl.contains_key(&(EventTargetKey::Node(n),kind.to_string())) && dom.has_attr(n,&handler_attr(kind))
            && !self.cleared.contains(&(n,kind.to_owned())) {
            self.sync_attribute_for(dom,n,kind,true,owner_frame);
        }
    }
    /// Check for observers before constructing a high-frequency JS event.
    pub(crate) fn has_any_listener(&self, dom: &Dom, node: NodeId, kind: &str) -> bool {
        let attr = match kind {
            "pointermove" => "onpointermove", "mousemove" => "onmousemove",
            "pointerover" => "onpointerover", "pointerout" => "onpointerout",
            "pointerenter" => "onpointerenter", "pointerleave" => "onpointerleave",
            "gotpointercapture" => "ongotpointercapture", "lostpointercapture" => "onlostpointercapture",
            "mouseover" => "onmouseover", "mouseout" => "onmouseout",
            "mouseenter" => "onmouseenter", "mouseleave" => "onmouseleave",
            "wheel" => "onwheel", "mousewheel" => "onmousewheel", "scroll" => "onscroll", "scrollend" => "onscrollend",
            "transitionrun" => "ontransitionrun", "transitionstart" => "ontransitionstart",
            "transitionend" => "ontransitionend", "transitioncancel" => "ontransitioncancel",
            "animationstart" => "onanimationstart", "animationiteration" => "onanimationiteration",
            "animationend" => "onanimationend", "animationcancel" => "onanimationcancel",
            "webkitTransitionEnd" => "onwebkittransitionend", "webkitAnimationEnd" => "onwebkitanimationend",
            "webkitAnimationStart" => "onwebkitanimationstart", "webkitAnimationIteration" => "onwebkitanimationiteration",
            _ => return true,
        };
        // Check the event path, not every listener on a large page. Include
        // assigned slots and shadow hosts even for capture-only handlers.
        let windows = self.window.iter().chain(self.frame_windows.values().flatten());
        if windows.into_iter().any(|id| self.entries.get(id).is_some_and(|e| e.kind == kind)) { return true; }
        let mut cur = Some(node);
        while let Some(n) = cur {
            if dom.has_event_listener(n, kind) || dom.has_attr(n, attr) { return true; }
            cur = dom.flat_tree_parent(n);
        }
        false
    }
    /// Whether a `kind` listener is on the path and every one is passive.
    fn only_passive(&self, dom: &Dom, path: &[EventPathStep], window: Option<Option<NodeId>>, kind: &str) -> bool {
        let of = |kind: &str| {
            let nodes = path.iter().flat_map(|s| dom.iter_listener_ids(s.node));
            let windows = window.into_iter().flat_map(|frame| self.window_listeners(frame).iter().copied());
            nodes.chain(windows).filter_map(|id| self.entries.get(&id))
                .filter(|e| e.kind == kind).map(|e| e.options.passive).reduce(|a, b| a && b)
        };
        // A path with no listener for the type is heard under its legacy name.
        of(kind).or_else(|| crate::events_extra::legacy_event_type(kind).and_then(of)).unwrap_or(false)
    }
    /// Changes whenever a listener is added or removed.
    pub(crate) fn listener_stamp(&self) -> (u64, usize) { (self.next_id, self.entries.len()) }
    pub(crate) fn observes_wheel(&self) -> bool {
        self.entries.values().any(|e| e.options.passive && matches!(e.kind.as_str(), "wheel" | "mousewheel"))
    }
    /// The listener path stays with the first hit while the page scrolls.
    pub(crate) fn can_cancel_wheel(&self, h: &WebHost, target: NodeId) -> bool {
        let frame = h.frames.frame_of_doc(h.owner_document(target));
        let dom = &h.page.dom;
        let cancels = |id| self.entries.get(&id)
            .is_some_and(|e| !e.options.passive && matches!(e.kind.as_str(), "wheel" | "mousewheel"));
        self.window_listeners(frame).iter().copied().any(cancels)
            || std::iter::successors(Some(target), |&n| dom.flat_tree_parent(n))
                .any(|n| dom.has_attr(n, "onwheel") || dom.has_attr(n, "onmousewheel") || dom.iter_listener_ids(n).any(cancels))
    }
    /// Where non-passive `wheel`/`mousewheel` listeners may cancel a wheel ([`wheel_targets`]).
    pub(crate) fn non_passive_wheel_targets(&self, h: &WebHost) -> NonPassiveWheelTargets {
        wheel_targets(h, self.entries.values()
            .filter(|e| !e.options.passive && matches!(e.kind.as_str(), "wheel" | "mousewheel")).map(|e| e.target))
    }
}
pub(crate) struct LiveEvent {
    pub(crate) event: Event,
    pub(crate) initialized: bool, pub(crate) trusted: bool, pub(crate) is_mouse: bool, pub(crate) time_stamp: f64,
    pub(crate) detail: JsValue, pub(crate) target: JsValue, pub(crate) current: JsValue, pub(crate) stop_immediate: bool, pub(crate) in_passive: bool, pub(crate) dispatching: bool,
    /// The shadow-aware path while dispatching, target to root, for `composedPath()`.
    dispatch: Option<Box<EventDispatch>>,
    pub(crate) has_window: bool,
    pub(crate) progress: Option<(bool, f64, f64)>,
    /// The attributes of a `TransitionEvent` or `AnimationEvent`.
    pub(crate) motion: Option<Box<MotionFields>>,
    /// The pseudo-element of the target a user input event is about.
    pub(crate) pseudo: Option<crate::pseudo_element_js::PseudoKind>,
    /// The attributes of a `CloseEvent`.
    pub(crate) close: Option<Box<CloseFields>>,
    /// Only a MessageEvent has these slots, regardless of its script-visible prototype.
    pub(crate) message: Option<Box<MessageFields>>,
    pub(crate) exception: Option<Box<ExceptionFields>>,
}

#[derive(Clone, Copy)]
pub(crate) enum ExceptionFields {
    Error { message: JsValue, filename: JsValue, lineno: u32, colno: u32, error: JsValue },
    Rejection { promise: JsValue, reason: JsValue },
}

pub(crate) struct MessageFields {
    pub data: JsValue,
    pub origin: JsValue,
    pub last_event_id: JsValue,
    pub source: JsValue,
    pub ports: JsValue,
    pub realm: makepad_js::RealmId,
}

impl MessageFields {
    /// Browser deliveries snapshot the transferred ports in the receiving realm.
    pub(crate) fn received(vm: &mut Vm, data: JsValue, origin: &str, source: JsValue, ports: &[JsValue]) -> Self {
        Self { data, origin: vm.new_string(origin), last_event_id: vm.new_string(""), source,
            ports: crate::messaging_js::frozen_ports(vm, ports), realm: vm.current_realm() }
    }
}

impl WebHost {
    pub(crate) fn new_message_event(&mut self, vm: &mut Vm, kind: &str, fields: MessageFields) -> (u64, JsValue) {
        let mut live = LiveEvent::new(kind, false, false, JsValue::NULL);
        live.message = Some(Box::new(fields));
        self.new_event(vm, "MessageEvent", live)
    }
}

/// What a `CloseEvent` reports.
pub(crate) struct CloseFields {
    pub was_clean: bool,
    pub code: u16,
    pub reason: String,
}
/// What a CSS transition or animation event reports.
pub(crate) struct MotionFields {
    /// `propertyName` or `animationName`.
    pub name: String,
    pub elapsed_time: f64,
    pub pseudo_element: String,
    /// The `animation` object: the one given to the constructor, or wrapped when first read.
    pub animation: JsValue,
    /// The engine animation a user-agent event is about.
    pub animation_id: Option<u64>,
}
/// The user-agent events that cross shadow boundaries.
fn composed_by_default(kind: &str) -> bool {
    matches!(kind, "click"|"mousedown"|"mouseup"|"mousemove"|"mouseover"|"mouseout"|"pointerdown"|"pointermove"|"pointerup"
        |"pointercancel"|"pointerover"|"pointerout"|"gotpointercapture"|"lostpointercapture"|"wheel"|"keydown"|"keyup"|"input"|"focus"|"blur"|"focusin"|"focusout")
}
impl LiveEvent {
    pub(crate) fn new(kind: &str,bubbles: bool,cancelable: bool,detail: JsValue) -> Self {
        let mut event = Event::new(kind,bubbles,cancelable);
        event.composed = composed_by_default(kind);
        Self { event,detail,initialized:true,trusted:true,is_mouse:false,exception:None,time_stamp:0.,target:JsValue::NULL,current:JsValue::NULL,
            stop_immediate:false,in_passive:false,dispatching:false,dispatch:None,has_window:false,progress:None,motion:None,pseudo:None,close:None,message:None }
    }
    pub(crate) fn path(&self) -> &[EventPathStep] {
        self.dispatch.as_deref().map_or(&[], EventDispatch::path)
    }
    pub(crate) fn finish_dispatch(&mut self) {
        let (canceled, composed) = (self.event.default_prevented(), self.event.composed);
        self.event = Event::new(&self.event.event_type,self.event.bubbles,self.event.cancelable);
        self.event.composed = composed;
        if canceled { self.event.prevent_default(); }
        self.current=JsValue::NULL; self.in_passive=false; self.stop_immediate=false; self.dispatching=false;
        self.dispatch = None;
        self.has_window = false;
    }
    pub fn trace(&self,_host: &WebHost,tr: &mut GcTracer<'_>) {
        for v in [self.detail,self.target,self.current] { tr.mark_value(v); }
        if let Some(motion) = &self.motion { tr.mark_value(motion.animation); }
        match self.exception.as_deref() {
            Some(ExceptionFields::Error { message, filename, error, .. }) => {
                for &v in [message, filename, error] { tr.mark_value(v); }
            }
            Some(ExceptionFields::Rejection { promise, reason }) => {
                tr.mark_value(*promise);
                tr.mark_value(*reason);
            }
            None => {}
        }
        if let Some(m) = &self.message {
            for value in [m.data, m.origin, m.last_event_id, m.source, m.ports] { tr.mark_value(value); }
        }
    }
}

fn target(vm: &mut Vm, h: &WebHost, t: JsValue, check_sop: bool) -> JsResult<EventTargetKey> {
    let recv = if t.is_nullish() { JsValue::from_obj(crate::window_attributes::realm_window(vm, h)) } else { t };
    if let Some(ctx) = crate::frame_proxy::resolve_window_ctx(vm, h, recv) {
        if check_sop {
            let caller = crate::frame_proxy::caller_context(vm, h);
            if !crate::frame_proxy::contexts_same_origin_domain(h, caller, ctx) {
                return Err(crate::frame_proxy::security_error_in_caller(
                    vm, h, "Blocked a frame from accessing a cross-origin Window.",
                ));
            }
        }
        return Ok(ctx.map_or(EventTargetKey::TopWindow, EventTargetKey::FrameWindow));
    }
    h.node(vm, recv, HostClass::Node).map(EventTargetKey::Node)
}
/// `onbeforeunload` returns a nullable string. On a `BeforeUnloadEvent` a non-null one
/// cancels and fills an empty `returnValue`; on any other event only boolean false cancels,
/// which a string never is.
fn apply_beforeunload_return(cx: &mut JsContext, event: JsValue, val: JsValue) -> JsResult<()> {
    if val.is_nullish() { return Ok(()); }
    let text = cx.to_string(val)?;
    let proto = with_host(cx, |vm, h| Ok(h.proto(vm, "BeforeUnloadEvent")))?;
    let Some(object) = event.as_obj().filter(|o| cx.vm.object_proto(*o) == Some(proto)) else { return Ok(()) };
    event_prop(cx, event, "prevent")?;
    let current = member(cx, event, "returnValue")?;
    if cx.to_string(current)?.is_empty() {
        let text = cx.vm.new_string(&text);
        crate::js_host::field(cx.vm, object, "returnValue", text);
    }
    Ok(())
}
fn flag(cx: &mut JsContext,obj: JsValue,key: &str) -> JsResult<bool> {
    let v = member(cx,obj,key)?; Ok(cx.vm.truthy(v))
}

pub(crate) fn new_event_target(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let fallback = with_host(cx,|vm,h|Ok(h.proto(vm, "EventTarget")))?;
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("EventTarget requires new")); }
    let proto = cx.prototype_for_new(cx.vm.native_new_target,fallback)?;
    let (vm, h) = host_parts(cx)?;
    let id = h.fresh_id();
    h.host_event_targets.insert(id,Vec::new());
    if let Some(doc) = crate::frames_nav::caller_doc(vm, h) { h.events.target_owner_frame.insert(id, doc); }
    Ok(h.alloc_with_proto(vm,HostClass::EventTargetObj,proto,id,vec![]))
}
pub(crate) fn construct_event(cx: &mut JsContext,a: &[JsValue],class: &str) -> JsResult<JsValue> {
    if a.is_empty() || cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("Expected new Event(type)")); }
    let ty = cx.to_string(a[0])?;
    let init = arg(a,1);
    if !init.is_nullish() && !init.is_object() { return Err(cx.vm.type_error("Expected event options")); }
    let bubbles = flag(cx,init,"bubbles")?;
    let cancelable = flag(cx,init,"cancelable")?;
    let composed = flag(cx,init,"composed")?;
    let detail = if class == "CustomEvent" {
        let raw = member(cx,init,"detail")?;
        if raw.is_undefined() { JsValue::NULL } else { raw }
    } else if crate::events_extra::is_ui_event_class(class) {
        let raw = member(cx,init,"detail")?;
        JsValue::number(if raw.is_undefined() { 0. } else { f64::from(cx.to_int32(raw)?) })
    } else {
        JsValue::UNDEFINED
    };
    cx.root(detail);
    let fallback = with_host(cx,|vm,h| Ok(h.proto(vm, class)))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target,fallback)?;
    let obj = with_host(cx,|vm,h| {
        let mut live = LiveEvent::new(&ty,bubbles,cancelable,detail);
        live.event.composed = composed;
        live.trusted = false;
        let (_, object) = h.new_event(vm,class,live);
        vm.set_object_proto(object.as_obj().unwrap(), Some(proto));
        Ok(object)
    })?;
    let mark = cx.root_mark(); cx.root(obj);
    let result = crate::events_extra::init_subclass_fields(cx, obj.as_obj().unwrap(), class, init).map(|()| obj);
    cx.root_reset(mark); result
}
/// Each attribute has its own pair of non-capturing callbacks. Interfaces
/// with receiver checks or separate listener storage supply their own handler.
macro_rules! event_handlers {
    ($vm:expr, $proto:expr; $($spec:tt)+) => {
        $crate::events_js::event_handlers!($vm, $proto, $crate::events_js::idl; $($spec)+);
    };
    ($vm:expr, $proto:expr, $handler:expr; $($kind:literal),+ $(,)?) => {
        $crate::events_js::event_handlers!($vm, $proto, $handler; $(concat!("on", $kind) => $kind),+);
    };
    ($vm:expr, $proto:expr, $handler:expr; $($name:expr => $kind:literal),+ $(,)?) => {{
        let proto = $proto;
        $(
            $crate::js_host::accessor($vm, proto, $name,
                Some(|cx, t, _| ($handler)(cx, t, $kind, None)),
                Some(|cx, t, a| ($handler)(cx, t, $kind, Some($crate::js_host::arg(a, 0)))));
        )+
    }};
}
pub(crate) use event_handlers;

window_handlers!("afterprint","beforeprint","beforeunload","hashchange","languagechange","message","messageerror",
    "offline","online","pagehide","pagereveal","pageshow","pageswap","popstate","rejectionhandled","storage","unhandledrejection","unload");

// The legacy animation event types are case-sensitive even in an HTML document.
const PREFIXED_HANDLERS: &[(&str, &str)] = &[
    ("webkitanimationstart", "webkitAnimationStart"),
    ("webkitanimationiteration", "webkitAnimationIteration"),
    ("webkitanimationend", "webkitAnimationEnd"),
    ("webkittransitionend", "webkitTransitionEnd"),
];

fn handler_kind(name: &str) -> &str {
    PREFIXED_HANDLERS.iter().find(|p| p.0 == name).map_or(name, |p| p.1)
}

fn handler_suffix(kind: &str) -> &str {
    PREFIXED_HANDLERS.iter().find(|p| p.1 == kind).map_or(kind, |p| p.0)
}

fn handler_attr(kind: &str) -> String {
    format!("on{}", handler_suffix(kind))
}

/// The handler attribute `name` of every interface in `owners`, each with functions of its own
/// (WebIDL §3.7.6).
fn handler_attribute(vm: &mut Vm,owners: &[ObjId],name: &str,get: NativeCallback,set: NativeCallback) {
    for &owner in owners { accessor(vm,owner,name,Some(get),Some(set)); }
}
// Keep handler content attributes independent of mutations to JavaScript prototypes.
macro_rules! global_handlers {
    ($($kind:literal),+) => {
        fn global_handler(name: &str) -> bool {
            matches!(name, "mouseenter" | "mouseleave" $(| $kind)+)
        }

        fn install_global_handlers(vm: &mut Vm, h: &WebHost, elements: &[ObjId]) {
            $(
                handler_attribute(vm,elements,concat!("on",$kind),
                    |cx,t,_| element_handler(cx,t,handler_kind($kind),None),
                    |cx,t,a| element_handler(cx,t,handler_kind($kind),Some(arg(a,0))));
                if h.config.worker_scope.is_none() {
                    handler_attribute(vm,&[vm.global],concat!("on",$kind),
                        |cx,t,_| window_event_handler(cx,t,handler_kind($kind),None),
                        |cx,t,a| window_event_handler(cx,t,handler_kind($kind),Some(arg(a,0))));
                }
            )+
        }
    };
}

global_handlers!("abort","auxclick","beforeinput","beforematch","beforetoggle","blur","cancel","canplay","canplaythrough",
    "change","click","close","command","contentvisibilityautostatechange","contextlost","contextmenu","contextrestored","copy",
    "cuechange","cut","dblclick","drag","dragend","dragenter","dragleave","dragover","dragstart","drop","durationchange",
    "emptied","ended","error","focus","formdata","input","invalid","keydown","keypress","keyup","load","loadeddata",
    "loadedmetadata","loadstart","mousedown","mousemove","mouseout","mouseover","mouseup","mousewheel","paste","pause",
    "play","playing","progress","ratechange","reset","resize","scroll","scrollend","scrollsnapchange","scrollsnapchanging",
    "securitypolicyviolation","seeked","seeking","select","selectionchange","slotchange","stalled","submit","suspend",
    "timeupdate","toggle","volumechange","waiting","wheel","pointerdown","pointerup","pointermove","pointerover","pointerout",
    "pointerenter","pointerleave","pointercancel","gotpointercapture","lostpointercapture","animationstart","animationiteration",
    "animationend","animationcancel","transitionrun","transitionstart","transitionend","transitioncancel",
    "webkitanimationstart","webkitanimationiteration","webkitanimationend","webkittransitionend");

/// Content attributes of the global and window mixins, media and SVG animation elements.
pub(crate) fn handler_content_name(name: &str) -> bool {
    global_handler(name) || WINDOW_HANDLERS.contains(&name)
        || matches!(name, "fullscreenchange" | "fullscreenerror" | "encrypted" | "waitingforkey" | "begin" | "end" | "repeat")
}

pub(crate) fn install(vm: &mut Vm,h: &WebHost) {
    let et = h.bootstrap_root_proto("EventTarget");
    method(vm,et,"addEventListener",2,|cx,t,a| listener(cx,t,a,true));
    method(vm,et,"removeEventListener",2,|cx,t,a| listener(cx,t,a,false));
    method(vm,et,"dispatchEvent",1,|cx,t,a| {
        let ev = arg(a,0);
        with_host(cx,|vm,h| {
            let id = h.receiver_id(vm,ev,HostClass::Event)?;
            if !h.live_events[&id].dispatching { h.live_events.get_mut(&id).unwrap().trusted = false; }
            Ok(())
        })?;
        dispatch_inner(cx,t,ev,true).map(JsValue::from_bool)
    });
    event_handlers!(vm, h.bootstrap_root_proto("Document"); "readystatechange", "visibilitychange");
    event_handlers!(vm, h.bootstrap_root_proto("Document"), |cx: &mut JsContext, t, kind, set| {
        with_host(cx, |vm, h| h.document_receiver(vm, t))?;
        idl(cx, t, kind, set)
    }; "fullscreenchange", "fullscreenerror");
    event_handlers!(vm, h.bootstrap_root_proto("Element"), |cx: &mut JsContext, t, kind, set| {
        crate::elem_bindings::element_receiver(cx, t)?;
        idl(cx, t, kind, set)
    }; "fullscreenchange", "fullscreenerror");
    let elements = ["HTMLElement","SVGElement","MathMLElement","Document"].map(|name| h.bootstrap_root_proto(name));
    // [LegacyLenientThis] ignores an incompatible receiver on these two attributes.
    for owner in elements {
        event_handlers!(vm, owner, |cx: &mut JsContext, t, kind, set| {
            if is_node(cx, t)? { idl(cx, t, kind, set) } else { Ok(JsValue::UNDEFINED) }
        }; "mouseenter", "mouseleave");
    }
    if h.config.worker_scope.is_none() {
        install_window_handlers(vm, h);
        event_handlers!(vm, vm.global, |cx: &mut JsContext, t, kind, set| {
            if is_window(cx, t)? { idl(cx, t, kind, set) } else { Ok(JsValue::UNDEFINED) }
        }; "mouseenter", "mouseleave");
    }
    install_global_handlers(vm, h, &elements);
    let ev = h.bootstrap_root_proto("Event");
    macro_rules! getters { ($($key:literal),+) => { $(accessor(vm,ev,$key,Some(|cx,t,_| event_prop(cx,t,$key)),None);)+ }; }
    getters!("type","bubbles","cancelable","composed","target","srcElement","currentTarget","eventPhase","defaultPrevented","timeStamp");
    for p in [h.bootstrap_root_proto("CustomEvent"), h.bootstrap_root_proto("UIEvent")] {
        accessor(vm,p,"detail",Some(|cx,t,_| event_prop(cx,t,"detail")),None);
    }
    accessor(vm,ev,"returnValue",Some(|cx,t,_| event_prop(cx,t,"returnValue")),
        Some(|cx,t,a| if !cx.vm.truthy(arg(a,0)) { event_prop(cx,t,"prevent") } else { Ok(JsValue::UNDEFINED) }));
    accessor(vm,ev,"cancelBubble",Some(|cx,t,_| event_prop(cx,t,"cancelBubble")),
        Some(|cx,t,a| {
            with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::Event))?;
            if cx.vm.truthy(arg(a,0)) { event_prop(cx,t,"stop") } else { Ok(JsValue::UNDEFINED) }
        }));
    let ctor = crate::js_host::own(vm,ev,"constructor").as_obj().unwrap();
    for (name,i) in [("NONE",0),("CAPTURING_PHASE",1),("AT_TARGET",2),("BUBBLING_PHASE",3)] {
        let key = vm.atoms.intern(name);
        for o in [ctor,ev] { vm.define_value(o,key,JsValue::from_i32(i),PropFlags(PropFlags::ENUMERABLE)); }
    }
    method(vm,h.bootstrap_root_proto("Document"),"createEvent",1,|cx,t,a| crate::js_host::in_receiver_realm(cx,t,|cx| create_event(cx,t,a)));
    method(vm, ev, "initEvent", 1, |cx, t, a| {
        LegacyEventInit::parse(cx, a)?.apply(cx, t, |_, _, _| {})
    });
    method(vm, h.bootstrap_root_proto("CustomEvent"), "initCustomEvent", 1, |cx, t, a| {
        LegacyEventInit::parse(cx, a)?.apply(cx, t, |_, _, live| {
            live.detail = arg_or_null(a, 3);
        })
    });
    method(vm,ev,"composedPath",0,|cx,t,_| composed_path(cx,t));
    for (name,cb) in [
        ("preventDefault", (|cx,t,_| event_prop(cx,t,"prevent")) as NativeCallback),
        ("stopPropagation", |cx,t,_| event_prop(cx,t,"stop")),
        ("stopImmediatePropagation", |cx,t,_| event_prop(cx,t,"immediate")),
    ] { method(vm,ev,name,0,cb); }
    crate::events_extra::install_extra(vm, h);
}
fn create_event(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("Missing event interface")); }
    let interface = cx.to_string(a[0])?;
    let class = crate::events_extra::create_event_class(&interface.to_ascii_lowercase());
    let obj = with_host(cx,|vm,h| {
        let doc = h.node(vm,t,HostClass::Node)?;
        if !h.page.dom.node(doc).is_some_and(|n| n.is_document()) { return Err(vm.type_error("Expected Document")); }
        let Some(class) = class else {
            return Err(h.dom_exception(vm,"NotSupportedError","Unsupported legacy event interface"));
        };
        let detail = if crate::events_extra::is_ui_event_class(class) { JsValue::number(0.) } else { JsValue::NULL };
        let mut live = LiveEvent::new("",false,false,detail);
        live.initialized = false;
        live.trusted = false;
        Ok(h.new_event(vm,class,live).1)
    })?;
    let mark = cx.root_mark(); cx.root(obj);
    let res = crate::events_extra::init_subclass_fields(cx, obj.as_obj().unwrap(), class.unwrap(), JsValue::UNDEFINED).map(|()| obj);
    cx.root_reset(mark); res
}

/// All init*Event methods coerce their arguments before checking the receiver
/// and dispatch flag. Only the subclass fields differ after the shared reset.
pub(crate) struct LegacyEventInit {
    kind: std::rc::Rc<str>,
    bubbles: bool,
    cancelable: bool,
}

impl LegacyEventInit {
    pub(crate) fn parse(cx: &mut JsContext, a: &[JsValue]) -> JsResult<Self> {
        if a.is_empty() { return Err(cx.vm.type_error("Missing event type")); }
        Ok(Self {
            kind: cx.to_string(a[0])?,
            bubbles: cx.vm.truthy(arg(a, 1)),
            cancelable: cx.vm.truthy(arg(a, 2)),
        })
    }

    pub(crate) fn apply(self, cx: &mut JsContext, t: JsValue, fields: impl FnOnce(&mut Vm, ObjId, &mut LiveEvent)) -> JsResult<JsValue> {
        let (vm, h) = host_parts(cx)?;
        let id = h.receiver_id(vm, t, HostClass::Event)?;
        let live = h.live_events.get_mut(&id).unwrap();
        if !live.dispatching {
            let composed = live.event.composed;
            live.event = Event::new(&self.kind, self.bubbles, self.cancelable);
            live.event.composed = composed;
            live.initialized = true;
            live.trusted = false;
            live.stop_immediate = false;
            live.target = JsValue::NULL;
            fields(vm, t.as_obj().expect("event receiver"), live);
        }
        Ok(JsValue::UNDEFINED)
    }
}

pub(crate) fn arg_or_null(a: &[JsValue], i: usize) -> JsValue {
    a.get(i).copied().filter(|v| !v.is_undefined()).unwrap_or(JsValue::NULL)
}

pub(crate) fn trusted_getter(cx: &mut JsContext,t: JsValue,_: &[JsValue]) -> JsResult<JsValue> {
    event_prop(cx,t,"isTrusted")
}

fn event_prop(cx: &mut JsContext,t: JsValue,key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm,t,HostClass::Event)?;
    let e = &mut h.live_events.get_mut(&id).unwrap();
    Ok(match key {
        "prevent" => { if !e.in_passive { e.event.prevent_default(); } JsValue::UNDEFINED }
        "stop" => { e.event.stop_propagation(); JsValue::UNDEFINED }
        "immediate" => { e.stop_immediate = true; e.event.stop_immediate_propagation(); JsValue::UNDEFINED }
        "type"=>vm.new_string(&e.event.event_type),"detail"=>e.detail,
        "target" | "srcElement" | "currentTarget" => {
            let value = if key == "currentTarget" { e.current } else { e.target };
            let Some(frame) = crate::frame_proxy::resolve_window_ctx(vm, h, value) else { return Ok(value) };
            let caller = crate::frame_proxy::caller_context(vm, h);
            crate::frame_proxy::window_ref_for(vm, h, frame, caller).map_or(value, JsValue::from_obj)
        }
        "bubbles"=>JsValue::from_bool(e.event.bubbles),"cancelable"=>JsValue::from_bool(e.event.cancelable),
        "composed"=>JsValue::from_bool(e.event.composed),
        "timeStamp"=>JsValue::number(e.time_stamp), "isTrusted"=>JsValue::from_bool(e.trusted),
        "returnValue"=>JsValue::from_bool(!e.event.default_prevented()), "cancelBubble"=>JsValue::from_bool(e.event.propagation_stopped()),
        "defaultPrevented"=>JsValue::from_bool(e.event.default_prevented()),
        _=>JsValue::from_i32(match e.event.phase { EventPhase::None=>0,EventPhase::Capturing=>1,EventPhase::AtTarget=>2,EventPhase::Bubbling=>3 }),
    })
}
/// `Event.composedPath()`: empty outside dispatch; closed shadow trees the
/// current target is not in stay hidden.
fn composed_path(cx: &mut JsContext,t: JsValue) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm,t,HostClass::Event)?;
    let e = &h.live_events[&id];
    if !e.dispatching { return Ok(JsValue::from_obj(vm.new_array(vec![]))); }
    let window = e.current.as_obj() == Some(vm.global);
    let (nodes, with_window) = if window {
        (composed_path_for(e.path(),e.path().last().map(|s| s.node).filter(|&r| r == h.page.doc)), true)
    } else if let Some(cur) = h.try_id(vm,e.current,HostClass::Node).map(crate::shadow_js::node_id) {
        let nodes = composed_path_for(e.path(), Some(cur));
        let with_window = e.has_window && nodes.last() == Some(&h.page.doc);
        (nodes, with_window)
    } else {
        let current = e.current;
        return Ok(JsValue::from_obj(vm.new_array(vec![current])));
    };
    let mark = vm.temp_roots.len();
    let mut items: Vec<JsValue> = nodes.into_iter().map(|n| { let w = h.wrap_node(vm,n); vm.temp_roots.push(w); w }).collect();
    if with_window { items.push(JsValue::from_obj(vm.global)); }
    let array = JsValue::from_obj(vm.new_array(items));
    vm.temp_roots.truncate(mark);
    Ok(array)
}
pub(crate) struct TargetListener {
    id: u64,
    kind: String,
    pub callback: ObjId,
    options: ListenerOptions,
    incumbent: Option<NodeHandle>,
    handler: bool,
}
fn target_id(vm: &Vm,h: &WebHost,t: JsValue) -> Option<u64> {
    h.try_id(vm,t,HostClass::EventTargetObj).or_else(||h.try_id(vm,t,HostClass::FileReader))
        .or_else(||h.try_id(vm,t,HostClass::Xhr)).or_else(||h.try_id(vm,t,HostClass::AbortSignal))
}
pub(crate) fn remove_target_listener(h: &mut WebHost,target_id: u64,listener_id: u64) {
    if let Some(list) = h.host_event_targets.get_mut(&target_id) { list.retain(|l| l.id != listener_id); }
}
fn element_handler(cx: &mut JsContext, t: JsValue, kind: &str, set: Option<JsValue>) -> JsResult<JsValue> {
    node_receiver(cx, t)?;
    idl(cx, t, kind, set)
}
fn window_event_handler(cx: &mut JsContext, t: JsValue, kind: &str, set: Option<JsValue>) -> JsResult<JsValue> {
    if !is_window(cx, t)? { return Err(cx.vm.type_error("Illegal invocation")); }
    idl(cx, t, kind, set)
}
fn is_window(cx: &mut JsContext,t: JsValue) -> JsResult<bool> {
    with_host(cx,|vm,h| Ok(t.is_nullish() || crate::frame_proxy::resolve_window_ctx(vm,h,t).is_some()))
}
fn is_node(cx: &mut JsContext,t: JsValue) -> JsResult<bool> {
    with_host(cx,|vm,h| Ok(h.try_id(vm,t,HostClass::Node).is_some()))
}
fn listener(cx: &mut JsContext,t: JsValue,a: &[JsValue],add: bool) -> JsResult<JsValue> {
    // WebIDL checks the implementer before converting the event type or reading options.
    enum Receiver { Object(u64), Dom(EventTargetKey) }
    let receiver = with_host(cx, |vm, h| match target_id(vm, h, t) {
        Some(id) => Ok(Receiver::Object(id)),
        None => target(vm, h, t, true).map(Receiver::Dom),
    })?;
    crate::dom_bindings::require_args(cx, a, 2)?;
    let kind = cx.to_string(a[0])?.to_string();
    let callback = arg(a,1);
    if !callback.is_nullish() && !callback.is_object() { return Err(cx.vm.type_error("Expected an EventListener")); }
    let opt = arg(a,2);
    let passive_raw = if add && opt.is_object() { member(cx, opt, "passive")? } else { JsValue::UNDEFINED };
    let passive_explicit = if passive_raw.is_undefined() { None } else { Some(cx.vm.truthy(passive_raw)) };
    let mut opts = ListenerOptions {
        capture: if opt.is_object() {flag(cx,opt,"capture")?} else {cx.vm.truthy(opt)},
        once: add && flag(cx,opt,"once")?, passive: passive_explicit.unwrap_or(false),
    };
    let signal = if add { parse_signal_opt(cx,opt)? } else { None };
    let Some(f) = callback.as_obj() else {
        return Ok(JsValue::UNDEFINED);
    };
    let (vm, h) = host_parts(cx)?;
    let incumbent = crate::frame_proxy::incumbent_document(vm, h).and_then(|doc| h.page.dom.handle(doc));
    let target = match receiver {
        Receiver::Dom(target) => target,
        Receiver::Object(target_id) => {
            let entry = h.host_event_targets.entry(target_id).or_default().iter().find(|l|
                !l.handler && l.kind == kind && l.callback == f && l.options.capture == opts.capture);
            if let Some(entry) = entry {
                let id = entry.id;
                if !add { remove_target_listener(h,target_id,id); }
            } else if add {
                let id = h.fresh_id();
                let hook = if h.try_id(vm,t,HostClass::FileReader).is_some() {
                    AbortHook::RemoveReaderListener {reader_id:target_id, listener_id:id}
                } else { AbortHook::RemoveTargetListener {target_id,listener_id:id} };
                if signal.is_none_or(|sig| attach_abort_hook(h,sig,hook)) {
                    h.host_event_targets.get_mut(&target_id).unwrap().push(TargetListener {
                        id,kind,callback:f,options:opts,incumbent,handler:false,
                    });
                }
            }
            return Ok(JsValue::UNDEFINED);
        }
    };
    let owner_frame = match target {
        EventTargetKey::TopWindow => None,
        EventTargetKey::FrameWindow(f) => Some(f),
        EventTargetKey::Node(n) => {
            let doc = h.owner_document(n);
            let frame = h.frames.frame_of_doc(doc);
            h.events.discover(&mut h.page.dom,n,&kind,frame);
            frame
        }
    };
    if add && passive_explicit.is_none() {
        let target_node = match target { EventTargetKey::Node(n) => Some(n), _ => None };
        opts.passive = crate::events_extra::is_default_passive_target(h, &kind, target_node);
    }
    if let Some(&id) = h.events.functions.get(&(target,kind.clone(),opts.capture,f)) {
        if !add { h.events.remove(&mut h.page.dom,id); }
    } else if add {
        let id = h.events.add(&mut h.page.dom,Entry {target,owner_frame,incumbent,kind,options:opts,handler:Handler::Callback(f),inline:false});
        if signal.is_some_and(|sig| !attach_abort_hook(h,sig,AbortHook::RemoveDomListener(id))) {
            h.events.remove(&mut h.page.dom,id);
        }
    }
    Ok(JsValue::UNDEFINED)
}
pub(crate) fn idl(cx: &mut JsContext,t: JsValue,kind: &str,set: Option<JsValue>) -> JsResult<JsValue> {
    if let Some(id) = with_host(cx,|vm,h|Ok(target_id(vm,h,t)))? {
        return with_host(cx,|vm,h| {
            let incumbent = crate::frame_proxy::incumbent_document(vm, h).and_then(|doc| h.page.dom.handle(doc));
            let list = h.host_event_targets.entry(id).or_default();
            let index = list.iter().position(|l| l.handler && l.kind == kind);
            if let Some(v) = set {
                if let Some(f) = v.as_obj() {
                    if let Some(i) = index { list[i].callback=f; list[i].incumbent=incumbent; }
                    else {
                        let listener_id=h.fresh_id();
                        h.host_event_targets.entry(id).or_default().push(TargetListener {id:listener_id,kind:kind.into(),
                            handler:true,incumbent,options:Default::default(),callback:f});
                    }
                } else if let Some(i)=index { list.remove(i); }
                Ok(JsValue::UNDEFINED)
            } else { Ok(index.map_or(JsValue::NULL,|i|JsValue::from_obj(list[i].callback))) }
        });
    }
    let id = with_host(cx,|vm,h| {
        let mut target = target(vm,h,t,true)?;
        let owner_frame = match target {
            EventTargetKey::TopWindow => None,
            EventTargetKey::FrameWindow(f) => Some(f),
            EventTargetKey::Node(n) => {
                let doc = h.owner_document(n);
                let frame = h.frames.frame_of_doc(doc);
                if window_handler(&h.page.dom,n,kind) {
                    if !h.is_active_doc(doc) { return Ok(None); }
                    target = frame.map_or(EventTargetKey::TopWindow, EventTargetKey::FrameWindow);
                } else {
                    h.events.discover(&mut h.page.dom,n,kind,frame);
                }
                frame
            }
        };
        let id = h.events.idl.get(&(target,kind.to_owned())).copied();
        if let Some(v) = set {
            if let Some(f) = v.as_obj() {
                let handler = Handler::Callback(f);
                let incumbent = crate::frame_proxy::incumbent_document(vm, h).and_then(|doc| h.page.dom.handle(doc));
                if let Some(id) = id {
                    let entry = h.events.entries.get_mut(&id).unwrap();
                    entry.handler = handler;
                    entry.incumbent = incumbent;
                } else { h.events.add(&mut h.page.dom,Entry {target,owner_frame,incumbent,handler,kind:kind.into(),options:Default::default(),inline:true}); }
            } else if let Some(id) = id {
                h.events.remove(&mut h.page.dom,id);
                if let EventTargetKey::Node(n) = target {
                    if h.page.dom.has_attr(n,&handler_attr(kind)) { h.events.cleared.insert((n,kind.into())); }
                }
            }
            Ok(None)
        } else { Ok(id) }
    })?;
    if let Some(id) = id { function(cx,id) } else { Ok(JsValue::NULL) }
}
fn function(cx: &mut JsContext,id: ListenerId) -> JsResult<JsValue> {
    let (vm,h) = host_parts(cx)?;
    let Some(entry) = h.events.entries.get(&id) else { return Ok(JsValue::NULL) };
    let Handler::Attribute(source, None) = &entry.handler else {
        return Ok(entry.handler.function().map_or(JsValue::NULL, JsValue::from_obj));
    };
    // A node may have been adopted since the attribute changed. Resolve its
    // document at compilation time. Already compiled functions keep their realm.
    let (doc, element) = match entry.target {
        EventTargetKey::Node(n) => (h.owner_document(n), Some(n)),
        _ => (crate::frame_proxy::context_doc(h, entry.owner_frame).unwrap_or(h.page.doc), None),
    };
    if !h.is_active_doc(doc) || !h.scripts_allowed(doc) { return Ok(JsValue::NULL); }
    let source = source.clone();
    let name = handler_attr(&entry.kind);
    let params = if element.is_none() && entry.kind == "error" {
        "event, source, lineno, colno, error"
    } else { "event" };
    if !h.csp_allows_inline(Some(vm), doc, element, crate::csp::Inline::ScriptAttribute, &source) {
        h.events.entries.get_mut(&id).unwrap().handler = Handler::Refused;
        h.console(2, format!("Content-Security-Policy refused the attribute {name}"));
        return Ok(JsValue::NULL);
    }
    let frame = h.frames.frame_of_doc(doc);
    crate::frames::with_frame(cx, Some(frame), |cx| {
        // The attribute setter has already checked the Trusted Types sink.
        let mut scopes = Vec::new();
        if let Some(el) = element {
            let (vm, h) = host_parts(cx)?;
            let dom = &h.page.dom;
            let form = dom.element_data(el).filter(|e| crate::platform_js::is_listed(e) || e.is_html("img"))
                .and_then(|_| crate::interaction::form_owner(dom, doc, el));
            for n in [Some(el), form, Some(doc)].into_iter().flatten() {
                let wrapper = h.wrap_node(vm, n);
                vm.temp_roots.push(wrapper);
                scopes.push(wrapper.as_obj().unwrap());
            }
        }
        match cx.compile_scoped_function_body(&name, params, &source, &scopes) {
            Ok(f) => {
                let (_,h) = host_parts(cx)?;
                if let Some(Entry {handler:Handler::Attribute(_,slot),owner_frame,..}) = h.events.entries.get_mut(&id) {
                    *slot = f.as_obj();
                    *owner_frame = frame;
                }
                Ok(f)
            }
            Err(JsException::Thrown(e)) => {
                let (_,h) = host_parts(cx)?;
                if let Some(entry) = h.events.entries.get_mut(&id) { entry.handler = Handler::Refused; }
                crate::events_extra::report_listener_exception(cx, None, e)?;
                Ok(JsValue::NULL)
            }
            Err(e) => Err(e),
        }
    })
}
pub(crate) fn call_listener(cx: &mut JsContext, cb: JsValue, target: JsValue, event: JsValue) -> JsResult<JsValue> {
    if cx.vm.is_callable(cb) { return cx.call(cb,target,&[event]); }
    let mark = cx.root_mark();
    cx.root(cb);
    let result = cx.get_named(cb,"handleEvent").and_then(|method| cx.call(method,cb,&[event]));
    cx.root_reset(mark);
    result
}
/// HTML's "clean up after running script": the microtasks a callback queued run before anything
/// else does, unless script called for it. Gives back what the callback returned or threw.
pub(crate) fn after_callback(cx: &mut JsContext, result: JsResult<JsValue>) -> JsResult<JsValue> {
    // A nested listener can exhaust its checkpoint while unwinding through
    // native listeners. Do not start a fresh drain with the failed turn's jobs.
    if matches!(result, Err(JsException::BudgetExceeded)) || !cx.is_script_stack_empty() { return result; }
    let mark = cx.root_mark();
    if let Ok(v) | Err(JsException::Thrown(v)) = result { cx.root(v); }
    let ran = WebHost::maybe_queue_mutations(cx).and_then(|_| {
        let max = with_host(cx, |_, h| Ok(h.config.max_microtasks_per_turn))?;
        cx.run_microtask_checkpoint(max, report_throw)
    });
    cx.root_reset(mark);
    with_host(cx, |_, h| {
        match &ran {
            Ok(Some(_)) => h.sub.idb.requests.deactivate_pending(),
            Ok(None) => {}
            Err(_) => h.sub.idb.requests.cleanup_after_turn_error(),
        }
        Ok(())
    })?;
    ran.and(result)
}

/// Only script entered by this callback can override the captured incumbent.
/// Restore the previous context before running the microtask checkpoint.
fn run_listener<'c>(cx: &mut JsContext<'c>, frame: Option<Option<NodeId>>, incumbent: Option<NodeHandle>,
    call: impl FnOnce(&mut JsContext<'c>) -> JsResult<JsValue>) -> JsResult<JsValue> {
    crate::frames::with_frame(cx, frame, |cx| {
        let previous = with_host(cx, |vm, h| {
            Ok(h.events.callback_context.replace((vm.frames.len(), incumbent)))
        })?;
        let result = call(cx);
        with_host(cx, |_, h| { h.events.callback_context = previous; Ok(()) })?;
        after_callback(cx, result)
    })
}

pub(crate) fn invoke(cx: &mut JsContext,id: ListenerId,event: JsValue,eid: u64,current: JsValue,in_shadow: bool) -> JsResult<()> {
    let f = match function(cx,id) {
        Err(JsException::Thrown(e)) => {
            let mark = cx.root_mark();
            cx.root(e);
            let reported = report_throw(cx,e);
            cx.root_reset(mark);
            return reported;
        }
        result => result?,
    };
    if f.is_null() { return Ok(()); }
    let Some((inline, target_frame, incumbent, win_onerror, before_unload, cb_win, prev_ev)) = with_host(cx,|vm,h| {
        let Some(entry) = h.events.entries.get(&id) else { return Ok(None) };
        // LegacyTreatNonObjectAsNull keeps objects. Unlike an EventListener
        // object, a non-callable EventHandler has no operation to invoke.
        if entry.inline && !vm.is_callable(f) { return Ok(None); }
        let inactive = match entry.target {
            EventTargetKey::FrameWindow(f) => !h.frames.by_iframe.get(&f).is_some_and(|st| st.active && h.is_in_active_doc(f)),
            EventTargetKey::Node(n) => { let d = h.owner_document(n); h.events.detached_frame_docs.contains(&d) || (h.frames.by_doc.contains_key(&d) && !h.is_active_doc(d)) }
            EventTargetKey::TopWindow => false,
        };
        if inactive { return Ok(None); }
        let cb_realm = f.as_obj().and_then(|o| crate::frames_nav::listener_realm(vm, h, o));
        if cb_realm.is_some_and(|(doc, _)| !h.is_active_doc(doc)) { return Ok(None); }
        let cb_win = cb_realm.map(|(_, w)| w).unwrap_or_else(|| {
            if matches!(entry.handler, Handler::Attribute(..)) {
                entry.owner_frame.and_then(|fr| h.frames.by_iframe.get(&fr).and_then(|st| st.window()))
                    .unwrap_or_else(|| h.frames.root_global_or(vm))
            } else {
                h.frames.root_global_or(vm)
            }
        });
        let (inline,opts,is_attr,owner_frame) = (entry.inline,entry.options,matches!(entry.handler, Handler::Attribute(..)),entry.owner_frame);
        let incumbent = entry.incumbent;
        let before_unload = inline && entry.kind == "beforeunload";
        let e = h.live_events.get_mut(&eid).unwrap();
        let win_onerror = if inline && entry.kind == "error" && matches!(entry.target, EventTargetKey::TopWindow | EventTargetKey::FrameWindow(_)) {
            match e.exception.as_deref() {
                Some(&ExceptionFields::Error { message, filename, lineno, colno, error }) =>
                    Some([message, filename, JsValue::number(lineno as f64), JsValue::number(colno as f64), error]),
                _ => None,
            }
        } else { None };
        e.current=current; e.in_passive=opts.passive;
        if opts.once { h.events.remove(&mut h.page.dom,id); }
        let prev_ev = if in_shadow { h.events.current_events.remove(&cb_win) } else { h.events.current_events.insert(cb_win, event) };
        // A listener runs in its own realm; an attribute handler in its element's document's.
        let target_frame = if is_attr {
            Some(owner_frame)
        } else if let Some((_, w)) = cb_realm {
            Some(h.frames.by_window.get(&w).copied())
        } else if h.frames.active_frame.is_some() {
            Some(None)
        } else {
            None
        };
        Ok(Some((inline, target_frame, incumbent, win_onerror, before_unload, cb_win, prev_ev)))
    })? else { return Ok(()) };
    let call_it = |cx: &mut JsContext| -> JsResult<JsValue> {
        if let Some(args) = win_onerror { return cx.call(f, current, &args); }
        call_listener(cx, f, current, event)
    };
    let result = run_listener(cx, target_frame, incumbent, call_it);
    let handled = match result {
        Ok(v) if before_unload => apply_beforeunload_return(cx, event, v),
        Ok(v) if (win_onerror.is_some() && v == JsValue::TRUE) || (inline && win_onerror.is_none() && v == JsValue::FALSE) => event_prop(cx, event, "prevent").map(|_| ()),
        Err(JsException::Thrown(e)) => crate::events_extra::report_listener_exception(cx, Some(cb_win), e),
        Err(e) => Err(e),
        _ => Ok(()),
    };
    let _ = with_host(cx, |_, h| {
        if let Some(p) = prev_ev { h.events.current_events.insert(cb_win, p); }
        else { h.events.current_events.remove(&cb_win); }
        if let Some(e) = h.live_events.get_mut(&eid) { e.in_passive = false; }
        Ok(())
    });
    handled
}
fn window_phase(cx: &mut JsContext,event: JsValue,eid: u64,win_frame: Option<NodeId>,capture: bool,at_target: bool) -> JsResult<()> {
    let (ids, window_obj, original) = with_host(cx,|vm,h| {
        let e=h.live_events.get_mut(&eid).unwrap();
        e.event.phase=if at_target {EventPhase::AtTarget} else if capture {EventPhase::Capturing} else {EventPhase::Bubbling};
        let list = h.events.window_listeners(win_frame);
        let (ids, original) = h.events.phase_listeners(e, list.iter().copied(), Some(capture));
        let win = match win_frame {
            None => h.frames.root_global_or(vm),
            Some(f) => h.frames.by_iframe.get(&f).and_then(|st| st.window()).unwrap_or_else(|| h.frames.root_global_or(vm)),
        };
        Ok((ids, JsValue::from_obj(win), original))
    })?;
    invoke_phase(cx, event, eid, window_obj, false, ids, original)
}

fn invoke_phase(cx: &mut JsContext, event: JsValue, eid: u64, current: JsValue, in_shadow: bool,
    ids: Vec<ListenerId>, original: Option<String>) -> JsResult<()> {
    let result = (|| {
        for id in ids {
            if with_host(cx, |_, h| Ok(h.live_events[&eid].stop_immediate))? { break; }
            invoke(cx, id, event, eid, current, in_shadow)?;
        }
        Ok(())
    })();
    if let Some(name) = original {
        with_host(cx, |_, h| {
            h.live_events.get_mut(&eid).unwrap().event.event_type = name;
            Ok(())
        })?;
    }
    result
}

fn dispatch_legacy_node_path(cx: &mut JsContext, event: JsValue, eid: u64) -> JsResult<()> {
    let (len, bubbles) = with_host(cx, |_, h| {
        let live = &h.live_events[&eid];
        Ok((live.path().len(), live.event.bubbles))
    })?;
    if len == 0 { return Ok(()) }
    let captures = (1..len).rev().map(|i| (i, EventPhase::Capturing, Some(true)));
    let target = (0, EventPhase::AtTarget, None);
    let bubbling = (1..if bubbles { len } else { 1 }).map(|i| (i, EventPhase::Bubbling, Some(false)));
    for (index, phase, capture) in captures.chain([target]).chain(bubbling) {
        let Some((ids, current, original, in_shadow)) = with_host(cx, |vm, h| {
            let live = &h.live_events[&eid];
            if live.event.propagation_stopped() { return Ok(None); }
            let step = live.path()[index];
            let in_shadow = h.page.dom.shadow_host(h.page.dom.subtree_root(step.target)).is_some();
            let current = h.wrap_node(vm, step.node);
            let target = h.wrap_node(vm, step.target);
            if let Some(rt) = step.related_target {
                let w = h.wrap_node(vm, rt);
                field(vm, event.as_obj().unwrap(), "relatedTarget", w);
            }
            let live = h.live_events.get_mut(&eid).unwrap();
            live.event.phase = phase;
            live.target = target;
            let (ids, original) = h.events.phase_listeners(live, h.page.dom.iter_listener_ids(step.node), capture);
            Ok(Some((ids, current, original, in_shadow)))
        })? else { break };
        invoke_phase(cx, event, eid, current, in_shadow, ids, original)?;
    }
    Ok(())
}

/// Fires a plain `kind` event at `target`.
pub(crate) fn fire_simple(cx: &mut JsContext, target: ObjId, kind: &str) -> JsResult<()> {
    let ev = with_host(cx, |vm, h| Ok(h.new_event(vm, "Event", LiveEvent::new(kind, false, false, JsValue::NULL)).1))?;
    cx.root(ev);
    dispatch(cx, JsValue::from_obj(target), ev).map(|_| ())
}

/// Keeps the target and event rooted through all callbacks, including activation.
pub(crate) fn dispatch(cx: &mut JsContext,t: JsValue,event: JsValue) -> JsResult<bool> {
    dispatch_inner(cx, t, event, false)
}

fn dispatch_inner(cx: &mut JsContext,t: JsValue,event: JsValue, check_sop: bool) -> JsResult<bool> {
    cx.with_temp_roots(|cx| {
        cx.root(event);
        cx.root(t);
        dispatch_rooted(cx, t, event, check_sop)
    })
}

fn dispatch_rooted(cx: &mut JsContext, t: JsValue, event: JsValue, check_sop: bool) -> JsResult<bool> {
    let setup = with_host(cx,|vm,h| {
        let object = target_id(vm,h,t);
        let key = if object.is_some() { None } else { Some(target(vm,h,t,check_sop)?) };
        let node_target = match key { Some(EventTargetKey::Node(n)) => Some(n), _ => None };
        let eid = h.receiver_id(vm,event,HostClass::Event)?;
        let ev_obj = event.as_obj().unwrap();
        let target_in_shadow = node_target.is_some_and(|n| h.page.dom.node(h.page.dom.subtree_root(n)).is_some_and(|r| r.is_shadow_root()));
        let rt_atom = vm.atoms.intern("relatedTarget");
        let has_rt = vm.own_flags(ev_obj, rt_atom).is_some();
        let rt_node = has_rt
            .then(|| crate::js_host::own(vm, ev_obj, "relatedTarget"))
            .and_then(|v| h.try_id(vm, v, HostClass::Node))
            .map(crate::shadow_js::node_id);
        let retargeted_rt_node = rt_node.map(|rn| match node_target {
            Some(nt) => h.page.dom.retarget(rn, nt),
            None => crate::events_extra::retarget_to_light(&h.page.dom, rn),
        });
        let rt_in_shadow = retargeted_rt_node.is_some_and(|n| h.page.dom.node(h.page.dom.subtree_root(n)).is_some_and(|r| r.is_shadow_root()));
        let final_rt = retargeted_rt_node.map(|n| { let w = h.wrap_node(vm, n); vm.temp_roots.push(w); w });
        let click_xy = (
            crate::js_host::own(vm, ev_obj, "clientX").as_number().unwrap_or(0.0),
            crate::js_host::own(vm, ev_obj, "clientY").as_number().unwrap_or(0.0),
        );
        let ev = h.live_events.get_mut(&eid).unwrap();
        if ev.dispatching || !ev.initialized { return Err(h.dom_exception(vm,"InvalidStateError","Event is uninitialized or already being dispatched")); }
        if node_target.is_some() && rt_node.is_some() && rt_node != node_target && retargeted_rt_node == node_target {
            let allowed = !ev.event.default_prevented();
            ev.target = JsValue::NULL;
            if has_rt { field(vm, ev_obj, "relatedTarget", JsValue::NULL); }
            return Ok(Err(allowed));
        }
        ev.dispatching=true;
        ev.target=t;
        ev.event.related_target = rt_node;
        if let Some(rt) = final_rt { field(vm, ev_obj, "relatedTarget", rt); }
        let ty = ev.event.event_type.clone();
        // The shadow-aware path, target to root, with each step's retargeted target and relatedTarget.
        let dispatch = node_target.map(|n| Box::new(EventDispatch::composed(&h.page.dom, n, &mut ev.event)));
        let path = dispatch.as_deref().map_or(&[][..], EventDispatch::path);
        let win_target: Option<Option<NodeId>> = if object.is_some() {
            None
        } else {
            match key {
                Some(EventTargetKey::TopWindow) => Some(None),
                Some(EventTargetKey::FrameWindow(f)) => Some(Some(f)),
                Some(EventTargetKey::Node(_)) if ty != "load" => match path.last().map(|s| s.node) {
                    Some(root) if root == h.page.doc => Some(None),
                    Some(root) => h.frames.frame_of_doc(root).map(Some),
                    None => None,
                },
                _ => None,
            }
        };
        let legacy_ty = if ev.trusted { crate::events_extra::legacy_event_type(&ty) } else { None };
        let mut outer = t;
        let mut shadow_targets = HashSet::new();
        for step in path {
            let frame = h.frames.frame_of_doc(h.owner_document(step.node));
            h.events.discover(&mut h.page.dom,step.node,&ty,frame);
            if let Some(leg) = legacy_ty { h.events.discover(&mut h.page.dom,step.node,leg,frame); }
            // Each retargeted target first appears as its own path node.
            let wrapper = h.wrap_node(vm, step.node);
            vm.temp_roots.push(wrapper);
            if step.node == step.target {
                outer = wrapper;
                if h.page.dom.shadow_host(h.page.dom.subtree_root(step.node)).is_some() {
                    shadow_targets.insert(step.node);
                }
            }
        }
        let ev = h.live_events.get_mut(&eid).unwrap();
        // A user-agent scroll gesture that no listener can cancel says so.
        if ev.trusted && matches!(ty.as_str(), "wheel" | "mousewheel" | "touchstart" | "touchmove")
            && h.events.only_passive(&h.page.dom, path, win_target, &ty) {
            ev.event.cancelable = false;
        }
        let is_click_activation = node_target.is_some() && !ev.trusted && ev.is_mouse && ty == "click";
        let click_bubbles = ev.event.bubbles;
        ev.has_window = win_target.is_some();
        let activation = if is_click_activation {
            crate::events_extra::find_and_pre_activate(h, path, click_bubbles, click_xy)
        } else { None };
        // A form's `submit` and `reset` stop bubbling at an outer form, as browsers do.
        let is_form = |n: NodeId| h.page.dom.is_element(n, Namespace::Html, "form");
        let form_barrier = node_target.filter(|&n| matches!(ty.as_str(), "submit" | "reset") && is_form(n))
            .and_then(|_| path.iter().skip(1).map(|s| s.node).find(|&n| is_form(n)));
        h.live_events.get_mut(&eid).unwrap().dispatch = dispatch;
        h.event_dispatch_depth += 1;
        Ok(Ok((eid,node_target,win_target,object,outer,activation,shadow_targets,legacy_ty.is_some(),target_in_shadow || rt_in_shadow,has_rt,final_rt,form_barrier)))
    });
    let (eid,node,win_target,object,outer,activation,shadow_targets,legacy,clear_targets,has_rt,final_rt,form_barrier) = match setup? {
        Ok(s) => s,
        Err(allowed) => return Ok(allowed),
    };
    // The window sees the target retargeted to the document's tree.
    let at_window = |cx: &mut JsContext| with_host(cx,|vm,h| {
        h.live_events.get_mut(&eid).unwrap().target = outer;
        if has_rt { if let Some(rt) = final_rt { field(vm, event.as_obj().unwrap(), "relatedTarget", rt); } }
        Ok(())
    });
    let result = (|| {
        if let Some(id) = object {
            for capture in [true,false] {
                if with_host(cx,|_,h| Ok(h.live_events[&eid].event.propagation_stopped()))? { break; }
                let listeners = with_host(cx,|_,h| {
                    let e = h.live_events.get_mut(&eid).unwrap();
                    e.event.phase = EventPhase::AtTarget;
                    e.current = t;
                    Ok(h.host_event_targets.get(&id).map_or(&[][..], Vec::as_slice).iter().filter(|l|l.kind==e.event.event_type && l.options.capture==capture)
                        .map(|l|l.id).collect::<Vec<_>>())
                })?;
                for listener in listeners {
                    let entry = with_host(cx,|vm,h| {
                        if let Some(&doc) = h.events.target_owner_frame.get(&id) {
                            if !h.is_active_doc(doc) { return Ok(None); }
                        }
                        if h.live_events[&eid].stop_immediate { return Ok(None); }
                        let Some(l)=h.host_event_targets[&id].iter().find(|l|l.id==listener) else {return Ok(None)};
                        let (cb_obj, is_handler, passive, once) = (l.callback, l.handler, l.options.passive, l.options.once);
                        if is_handler && !vm.is_callable(JsValue::from_obj(cb_obj)) { return Ok(None); }
                        let cb_realm = crate::frames_nav::listener_realm(vm, h, cb_obj);
                        if cb_realm.is_some_and(|(doc, _)| !h.is_active_doc(doc)) { return Ok(None); }
                        let cb_win = cb_realm.map(|(_, w)| w).unwrap_or_else(|| h.frames.root_global_or(vm));
                        let cb_frame = if let Some((_, w)) = cb_realm {
                            Some(h.frames.by_window.get(&w).copied())
                        } else if h.frames.active_frame.is_some() {
                            Some(None)
                        } else {
                            None
                        };
                        let result=(JsValue::from_obj(cb_obj),is_handler,cb_win,cb_frame,l.incumbent);
                        h.live_events.get_mut(&eid).unwrap().in_passive = passive;
                        if once { remove_target_listener(h,id,listener); }
                        let prev_ev = h.events.current_events.insert(cb_win, event);
                        Ok(Some((result, prev_ev)))
                    })?;
                    if let Some(((cb,handler,cb_win,cb_frame,incumbent), prev_ev))=entry {
                        let res = match run_listener(cx, cb_frame, incumbent, |cx| call_listener(cx,cb,t,event)) {
                            Ok(v) if handler && v==JsValue::FALSE => event_prop(cx,event,"prevent").map(|_| ()),
                            Err(JsException::Thrown(e)) => crate::events_extra::report_listener_exception(cx, Some(cb_win), e),
                            Err(e) => Err(e), _ => Ok(()),
                        };
                        let _ = with_host(cx, |_, h| {
                            if let Some(p) = prev_ev { h.events.current_events.insert(cb_win, p); }
                            else { h.events.current_events.remove(&cb_win); }
                            Ok(())
                        });
                        res?;
                    }
                }
            }
        }
        if let Some(wf) = win_target {
            if with_host(cx,|_,h| Ok(!h.live_events[&eid].event.propagation_stopped()))? { at_window(cx)?; window_phase(cx,event,eid,wf,true,node.is_none())?; }
        }
        if legacy && node.is_some() {
            dispatch_legacy_node_path(cx, event, eid)?;
        } else if node.is_some() {
            while let Some((id,current,in_shadow))=with_host(cx,|vm,h| {
                let live = h.live_events.get_mut(&eid).unwrap();
                let dispatch = live.dispatch.as_mut().unwrap();
                let Some(i) = dispatch.next(&mut h.page.dom, &mut live.event) else { return Ok(None) };
                if live.event.phase == EventPhase::Bubbling && form_barrier.is_some_and(|form| h.page.dom.is_shadow_including_ancestor(i.current_target, form)) {
                    return Ok(None);
                }
                let step_rt = live.event.related_target;
                let in_shadow = shadow_targets.contains(&i.target);
                let (current,target) = (h.wrap_node(vm,i.current_target),h.wrap_node(vm,i.target));
                if has_rt {
                    if let Some(rt) = step_rt {
                        let w = h.wrap_node(vm, rt);
                        field(vm, event.as_obj().unwrap(), "relatedTarget", w);
                    }
                }
                h.live_events.get_mut(&eid).unwrap().target = target;
                Ok(Some((i.listener,current,in_shadow)))
            })? {
                invoke(cx,id,event,eid,current,in_shadow)?;
            }
        }
        if form_barrier.is_some() {
            with_host(cx,|_,h| { h.live_events.get_mut(&eid).unwrap().event.stop_propagation(); Ok(()) })?;
        }
        if let Some(wf) = win_target {
            if with_host(cx,|_,h| {
                let e=&h.live_events[&eid];
                Ok((node.is_none() || e.event.bubbles) && !e.event.propagation_stopped())
            })? { at_window(cx)?; window_phase(cx,event,eid,wf,false,node.is_none())?; }
        }
        with_host(cx,|_,h| Ok(!h.live_events[&eid].event.default_prevented()))
    })();
    with_host(cx,|vm,h| {
        let e=h.live_events.get_mut(&eid).unwrap();
        e.finish_dispatch();
        // A target or relatedTarget inside a shadow tree is not exposed after dispatch.
        e.target = if clear_targets { JsValue::NULL } else { t };
        if has_rt {
            if clear_targets { field(vm, event.as_obj().unwrap(), "relatedTarget", JsValue::NULL); }
            else if let Some(rt) = final_rt { field(vm, event.as_obj().unwrap(), "relatedTarget", rt); }
        }
        h.event_dispatch_depth-=1; Ok(())
    })?;
    match (result, activation) {
        (Ok(true), Some(plan)) => crate::events_extra::post_activate(cx, plan).map(|()| true),
        (Ok(false), Some(plan)) => {
            with_host(cx, |_, h| { crate::events_extra::cancel_activation(h, plan); Ok(()) })?;
            Ok(false)
        }
        (Err(e), Some(plan)) => {
            let _ = with_host(cx, |_, h| { crate::events_extra::cancel_activation(h, plan); Ok(()) });
            Err(e)
        }
        (r, None) => r,
    }
}

pub(crate) use crate::events_extra::EventInit;

/// Where a non-passive `wheel` listener (or an `onwheel` attribute) may cancel a wheel, so the
/// compositor leaves the wheel to the page there: nowhere (the usual case), anywhere, or over
/// these elements' boxes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NonPassiveWheelTargets {
    None,
    FullViewport,
    Elements(Vec<NodeId>),
}

impl NonPassiveWheelTargets {
    /// Sorted, so the rects of the same targets come out in the same order every frame.
    fn of(mut nodes: Vec<NodeId>) -> Self {
        if nodes.is_empty() { return Self::None; }
        nodes.sort_unstable();
        nodes.dedup();
        Self::Elements(nodes)
    }

    /// Both sets of targets: the whole viewport when either covers it.
    pub(crate) fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::FullViewport, _) | (_, Self::FullViewport) => Self::FullViewport,
            (Self::None, o) | (o, Self::None) => o,
            (Self::Elements(mut a), Self::Elements(b)) => { a.extend(b); Self::of(a) }
        }
    }
}

/// Sorts the targets of non-passive wheel listeners (an `onwheel` attribute counts as one on
/// its node): the page's window, document, root and body cover the whole viewport; a frame's
/// window, document, root and body cover its `<iframe>`; any other element its own boxes.
/// Targets in no shown document hear no wheel and are left out. O(targets × tree depth).
pub(crate) fn wheel_targets(h: &WebHost, targets: impl IntoIterator<Item = EventTargetKey>) -> NonPassiveWheelTargets {
    let mut nodes = Vec::new();
    for target in targets {
        let reach = match target {
            EventTargetKey::TopWindow => return NonPassiveWheelTargets::FullViewport,
            EventTargetKey::FrameWindow(iframe) => h.frames.by_iframe.get(&iframe)
                .is_some_and(|f| f.active && h.is_in_active_doc(iframe)).then_some(Some(iframe)),
            EventTargetKey::Node(n) => node_reach(h, n),
        };
        match reach {
            Some(None) => return NonPassiveWheelTargets::FullViewport,
            Some(Some(n)) => nodes.push(n),
            None => {}
        }
    }
    NonPassiveWheelTargets::of(nodes)
}

/// What a wheel listener on `n` covers: the whole viewport (`Some(None)`), an element's boxes,
/// or nothing (`None`) when `n` is in no shown document.
fn node_reach(h: &WebHost, n: NodeId) -> Option<Option<NodeId>> {
    let doc = h.owner_document(n);
    if !h.is_in_active_doc(n) || h.events.detached_frame_docs.contains(&doc) { return None; }
    // The document, its root and its body: the targets whose wheel listeners default to passive.
    let root = crate::events_extra::is_default_passive_target(h, "wheel", Some(n));
    if doc == h.page.doc { return Some((!root).then_some(n)); }
    h.frames.frame_of_doc(doc).map(|iframe| Some(if root { iframe } else { n }))
}

/// How deep `display: contents` elements nested in each other are followed; deeper, the
/// whole viewport is left to the page.
const MAX_CONTENTS_DEPTH: usize = 64;

/// The rects relative to the page's viewport (CSS px) where the compositor leaves a wheel to the
/// page for `targets`: the elements' boxes with their visible overflow where the frame sees them
/// (through scrolls, sticky offsets, 2D transforms, overflow clips and frames), clipped to the
/// frame's overscan window (so listeners scrolled into view between site commits stay covered;
/// falls back to the viewport when no window is cached yet). Where a box cannot be told (layout
/// pending, a 3D transform), the whole viewport. O(elements × tree depth), per frame the site
/// publishes.
pub(crate) fn non_passive_wheel_rects(h: &WebHost, targets: &NonPassiveWheelTargets, viewport: Size) -> Vec<Rect> {
    let screen = Rect::new(0.0, 0.0, viewport.width, viewport.height);
    let nodes = match targets {
        NonPassiveWheelTargets::None => return Vec::new(),
        NonPassiveWheelTargets::FullViewport => return vec![screen],
        NonPassiveWheelTargets::Elements(nodes) => nodes,
    };
    let mut boxes = Vec::new();
    if !nodes.iter().all(|&n| element_rects(h, n, 0, &mut boxes))
        || !collect_extra_boxes(h, nodes, &mut boxes)
    {
        return vec![screen];
    }
    let clip_bounds = match h.paint_cache.windowed() {
        Some(win) => {
            let s = h.paint_tree.viewport_scroll;
            Rect::new(win.window_rect.x - s.x, win.window_rect.y - s.y, win.window_rect.width, win.window_rect.height)
        }
        None => screen,
    };
    let mut rects = Vec::with_capacity(boxes.len());
    for r in boxes {
        if ![r.x, r.y, r.width, r.height].iter().all(|v| v.is_finite()) { return vec![screen]; }
        let r = clip(r, clip_bounds, true, true);
        if r.width > 0.0 && r.height > 0.0 { rects.push(r); }
    }
    rects
}

/// Pushes the page-viewport rects of the boxes a wheel over which reaches `n` (an element or a
/// shadow root); false when they cannot be told.
fn element_rects(h: &WebHost, n: NodeId, depth: usize, out: &mut Vec<Rect>) -> bool {
    let dom = &h.page.dom;
    let doc = h.owner_document(n);
    if frame_unrendered(h, doc) { return true; }
    let Some((tree, styles, owners)) = doc_render(h, doc) else { return false };
    let shadow = dom.node(n).is_some_and(|x| x.is_shadow_root());
    // No wheel lands on a text or comment node.
    if !shadow && dom.element_data(n).is_none() { return true; }
    let display = styles.elements.get(&n).map(|s| s.box_style.display);
    if display == Some(Display::None) { return true; }
    if (styles.before.contains_key(&n) || styles.after.contains_key(&n)) && !push_pseudo_boxes(h, doc, tree, owners, n, out) {
        return false;
    }
    if let Some(index) = tree.index_of(layout_id(n)) {
        return page_rect(h, doc, tree, index).map(|r| out.push(r)).is_some();
    }
    let slot = dom.element_data(n).is_some_and(|e| e.is_html("slot"));
    if !shadow && !slot && display != Some(Display::Contents) {
        // No box: nothing renders it (so no wheel reaches it), or layout has not caught up.
        return !layout_pending(h, doc) && unrendered(dom, styles, n);
    }
    if depth > MAX_CONTENTS_DEPTH { return false; }
    // No box of its own: its rendered children's, and the box holding its own text.
    let kids: Vec<NodeId> = match dom.shadow_root(n).filter(|_| !shadow) {
        Some(root) => dom.children(root).collect(),
        None if slot => Some(dom.assigned_nodes(n, true)).filter(|a| !a.is_empty()).unwrap_or_else(|| dom.children(n).collect()),
        None => dom.children(n).collect(),
    };
    kids.into_iter().all(|c| if dom.element_data(c).is_some() {
        element_rects(h, c, depth + 1, out)
    } else if dom.node(c).is_some_and(|x| x.is_text()) && dom.character_data(c).is_some_and(|t| !t.trim().is_empty()) {
        holder_rect(h, n, out)
    } else {
        true
    })
}

/// Pushes any `::before`/`::after` boxes owned by `n`.
fn push_pseudo_boxes(
    h: &WebHost,
    doc: NodeId,
    tree: &PaintableTree,
    owners: &HashMap<LayoutNodeId, NodeId>,
    n: NodeId,
    out: &mut Vec<Rect>,
) -> bool {
    for (i, pn) in tree.nodes.iter().enumerate() {
        if let Some(id) = pn.id.filter(|id| id.0 >= PSEUDO_ID_BASE && dom_node(*id, owners) == Some(n)) {
            let _ = id;
            let Some(r) = page_rect(h, doc, tree, i) else { return false };
            out.push(r);
        }
    }
    true
}

/// Pushes viewport-fixed descendants (excluded from `overflow_rect`) and secondary split boxes
/// owned by any target element in `nodes`.
fn collect_extra_boxes(h: &WebHost, nodes: &[NodeId], out: &mut Vec<Rect>) -> bool {
    let mut by_doc: HashMap<NodeId, HashSet<NodeId>> = HashMap::new();
    for &n in nodes {
        by_doc.entry(h.owner_document(n)).or_default().insert(n);
    }
    for (doc, targets) in by_doc {
        if frame_unrendered(h, doc) { continue; }
        let Some((tree, styles, owners)) = doc_render(h, doc) else { return false };
        for (i, pn) in tree.nodes.iter().enumerate() {
            let Some(id) = pn.id else { continue };
            let fixed = is_paint_viewport_fixed(tree, i);
            let extra_split = id.0 < PSEUDO_ID_BASE && tree.index_of(id) != Some(i);
            if !fixed && !extra_split { continue; }
            let Some(owner) = dom_node(id, owners) else { continue };
            if targets.iter().all(|&t| styles.elements.get(&t).is_some_and(|s| s.box_style.display == Display::None)) {
                continue;
            }
            let hit = if extra_split {
                targets.contains(&owner)
            } else {
                has_ancestor_in(&h.page.dom, owner, &targets)
            };
            if hit {
                let Some(r) = page_rect(h, doc, tree, i) else { return false };
                out.push(r);
            }
        }
    }
    true
}

fn has_ancestor_in(dom: &Dom, mut cur: NodeId, targets: &HashSet<NodeId>) -> bool {
    loop {
        if targets.contains(&cur) { return true; }
        let Some(up) = dom.parent(cur).or_else(|| dom.shadow_host(cur)) else { return false };
        cur = up;
    }
}

/// Pushes the rect of the nearest box above the boxless `n`, the one that lays out its text.
fn holder_rect(h: &WebHost, n: NodeId, out: &mut Vec<Rect>) -> bool {
    let dom = &h.page.dom;
    let doc = h.owner_document(n);
    let Some((tree, _, _)) = doc_render(h, doc) else { return false };
    let mut cur = dom.parent(n).or_else(|| dom.shadow_host(n));
    while let Some(a) = cur {
        if let Some(index) = tree.index_of(layout_id(a)) {
            return page_rect(h, doc, tree, index).map(|r| out.push(r)).is_some();
        }
        cur = dom.parent(a).or_else(|| dom.shadow_host(a));
    }
    false
}

/// The laid-out tree, styles and owners of `doc`: the page's, or a shown frame's.
fn doc_render(h: &WebHost, doc: NodeId) -> Option<(&PaintableTree, &Styles, &HashMap<LayoutNodeId, NodeId>)> {
    if doc == h.page.doc { return Some((&h.paint_tree, &h.styles, &h.owners)); }
    let frame = h.frames.by_iframe.get(&h.frames.frame_of_doc(doc)?)?;
    Some((&frame.render.paint_tree, &frame.render.styles, &frame.render.owners))
}

/// Whether `doc` is inside an unrendered (`display: none`, unslotted, closed `<details>`) `<iframe>`.
fn frame_unrendered(h: &WebHost, mut doc: NodeId) -> bool {
    for _ in 0..=crate::frames::MAX_IFRAME_DEPTH {
        if doc == h.page.doc { return false; }
        let Some(iframe) = h.frames.frame_of_doc(doc) else { return true };
        let parent = h.owner_document(iframe);
        let Some((_, styles, _)) = doc_render(h, parent) else { return false };
        if !layout_pending(h, parent) && unrendered(&h.page.dom, styles, iframe) { return true; }
        doc = parent;
    }
    false
}

/// Whether `doc`'s laid-out tree lags its DOM or styles.
fn layout_pending(h: &WebHost, doc: NodeId) -> bool {
    h.dirty.layout_pending() || h.dirty.style
        || h.frames.frame_of_doc(doc).and_then(|f| h.frames.by_iframe.get(&f)).is_some_and(|f| f.render.dirty_layout)
}

/// Whether `n` lies where nothing renders: under `display: none`, in a shadow host's child no
/// slot takes, or in a closed `<details>` past its summary.
fn unrendered(dom: &Dom, styles: &Styles, n: NodeId) -> bool {
    let mut cur = Some(n);
    while let Some(x) = cur {
        if styles.elements.get(&x).is_some_and(|s| s.box_style.display == Display::None) { return true; }
        let parent = dom.parent(x);
        if let Some(p) = parent.filter(|_| dom.element_data(x).is_some()) {
            if dom.shadow_root(p).is_some() && dom.assigned_slot(x).is_none() { return true; }
            let closed = dom.element_data(p).is_some_and(|e| e.is_html("details") && e.attr("open").is_none());
            if closed && dom.children(p).find(|&c| dom.element_data(c).is_some_and(|e| e.is_html("summary"))) != Some(x) {
                return true;
            }
        }
        cur = parent.or_else(|| dom.shadow_host(x));
    }
    false
}

/// Box `index` of `doc`'s tree, with its visible overflow, in the page's viewport: up through
/// the box's ancestors and every frame it is in, each frame clipped to its `<iframe>`'s content
/// box. `None` under a 3D transform or perspective, which this does not map.
fn page_rect(h: &WebHost, mut doc: NodeId, tree: &PaintableTree, mut index: usize) -> Option<Rect> {
    // A box broken over lines or columns: the box holding it covers every fragment.
    while tree.nodes[index].fragment_count > 1 { index = tree.nodes[index].parent?; }
    let n = &tree.nodes[index];
    let (bs, o) = (&n.style.box_style, n.overflow_rect);
    let mut rect = n.border_box;
    let (visual, clip_margin) = bs.overflow_clip_margin();
    let clip_edge = match visual {
        VisualBox::BorderBox => n.border_box,
        VisualBox::PaddingBox => n.padding_box,
        VisualBox::ContentBox => n.content_box,
    };
    // What overflows a box that does not clip it (or fits its clip-margin) is the box's too.
    if bs.overflow_x == Overflow::Visible {
        let (l, r) = (rect.x.min(o.x), rect.right().max(o.right()));
        (rect.x, rect.width) = (l, r - l);
    } else if bs.overflow_x == Overflow::Clip && clip_margin > 0.0 {
        let (l, r) = (rect.x.min(o.x.max(clip_edge.x - clip_margin)), rect.right().max(o.right().min(clip_edge.right() + clip_margin)));
        (rect.x, rect.width) = (l, r - l);
    }
    if bs.overflow_y == Overflow::Visible {
        let (t, b) = (rect.y.min(o.y), rect.bottom().max(o.bottom()));
        (rect.y, rect.height) = (t, b - t);
    } else if bs.overflow_y == Overflow::Clip && clip_margin > 0.0 {
        let (t, b) = (rect.y.min(o.y.max(clip_edge.y - clip_margin)), rect.bottom().max(o.bottom().min(clip_edge.bottom() + clip_margin)));
        (rect.y, rect.height) = (t, b - t);
    }
    let mut rect = in_viewport(tree, index, rect)?;
    for _ in 0..=crate::frames::MAX_IFRAME_DEPTH {
        if doc == h.page.doc { return Some(rect); }
        let iframe = h.frames.frame_of_doc(doc)?;
        doc = h.owner_document(iframe);
        let (outer, outer_styles, _) = doc_render(h, doc)?;
        let Some(at) = outer.index_of(layout_id(iframe)) else {
            return (!layout_pending(h, doc) && unrendered(&h.page.dom, outer_styles, iframe)).then_some(Rect::ZERO);
        };
        let cb = outer.nodes[at].content_box;
        let shown = clip(rect, Rect::new(0.0, 0.0, cb.width, cb.height), true, true);
        rect = in_viewport(outer, at, Rect::new(cb.x + shown.x, cb.y + shown.y, shown.width, shown.height))?;
    }
    None
}

/// Filter Effects 1 §2: `filter` on the document root does not form a fixed containing block.
fn is_paint_viewport_fixed(tree: &PaintableTree, i: usize) -> bool {
    let n = &tree.nodes[i];
    if n.style.box_style.position != Position::Fixed { return false; }
    let parent_cb = n.parent.is_some_and(|p| tree.nodes[p].style.box_style.establishes_abs_cb());
    if !parent_cb && !tree.is_viewport_fixed(i) { return false; }
    match n.parent {
        None => true,
        Some(0) => {
            let root = &tree.nodes[0].style.box_style;
            !(root.has_transform() || !root.fx.backdrop_filter.is_empty() || root.will_change(true))
        }
        Some(p) => !tree.nodes[p].style.box_style.establishes_abs_cb(),
    }
}

/// `rect`, in box `index`'s layout space, where its document's viewport shows it, matching the
/// painter's transforms, effective scrolls, overflow clips, sticky offsets and fixed blocks.
fn in_viewport(tree: &PaintableTree, index: usize, mut rect: Rect) -> Option<Rect> {
    if rect.width <= 0.0 || rect.height <= 0.0 { return Some(Rect::ZERO); }
    let clips = |o: Overflow| matches!(o, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
    let (mut cur, mut fixed) = (Some(index), false);
    while let Some(i) = cur {
        let n = &tree.nodes[i];
        let bs = &n.style.box_style;
        // The root's scroll and overflow are the viewport's.
        if i != index && i != 0 {
            if clips(bs.overflow_x) { rect.x -= n.scroll_offset.x; }
            if clips(bs.overflow_y) { rect.y -= n.scroll_offset.y; }
            rect = clip(rect, n.padding_box, clips(bs.overflow_x), clips(bs.overflow_y));
            if rect.width <= 0.0 || rect.height <= 0.0 { return Some(Rect::ZERO); }
        }
        if bs.has_perspective() || bs.transform_style_preserve_3d() { return None; }
        if bs.has_transform() && n.content != PaintContent::Inline {
            if bs.transform_list().iter().any(is_3d) { return None; }
            let ref_box = match bs.ext.as_deref().and_then(|e| e.extra(PropId::TransformBox)) {
                Some("content-box" | "fill-box") => n.content_box,
                _ => n.border_box,
            };
            let oz = bs.ext.as_deref().map_or(0.0, |e| e.transform_origin_z);
            let m = if oz == 0.0 {
                bs.transform_matrix(ref_box)?
            } else {
                let list = bs.transform_list();
                let mut ops = Vec::with_capacity(list.len() + 2);
                ops.push(TransformOp::TranslateZ(oz));
                ops.extend_from_slice(&list);
                ops.push(TransformOp::TranslateZ(-oz));
                resolve_transform_matrix(&ops, &bs.fx.transform_origin, ref_box)?
            };
            rect = map_rect(m, rect);
        }
        if bs.position == Position::Sticky && n.parent.is_some_and(|p| tree.nodes[p].id.is_none()) {
            return None;
        }
        let sticky = tree.sticky_offset(i);
        rect.x += sticky.x;
        rect.y += sticky.y;
        fixed |= is_paint_viewport_fixed(tree, i);
        cur = n.parent;
    }
    if !fixed {
        rect.x -= tree.viewport_scroll.x;
        rect.y -= tree.viewport_scroll.y;
    }
    Some(rect)
}

fn is_3d(op: &TransformOp) -> bool {
    matches!(op, TransformOp::RotateAxis { .. } | TransformOp::Scale3(..) | TransformOp::TranslateZ(_) | TransformOp::Matrix3d(_))
}

/// The bounds of `r` mapped by the affine `m`; a translation keeps the size exact.
fn map_rect(m: [f32; 6], r: Rect) -> Rect {
    if m[..4] == [1.0, 0.0, 0.0, 1.0] { return Rect::new(r.x + m[4], r.y + m[5], r.width, r.height); }
    let corners = [Point::new(r.x, r.y), Point::new(r.right(), r.y), Point::new(r.x, r.bottom()), Point::new(r.right(), r.bottom())]
        .map(|p| map_point(m, p));
    let (mut lo, mut hi) = (corners[0], corners[0]);
    for p in &corners[1..] {
        (lo.x, lo.y, hi.x, hi.y) = (lo.x.min(p.x), lo.y.min(p.y), hi.x.max(p.x), hi.y.max(p.y));
    }
    Rect::new(lo.x, lo.y, hi.x - lo.x, hi.y - lo.y)
}

/// `r` clipped to `c` on the axes asked for; an emptied axis keeps zero size.
fn clip(r: Rect, c: Rect, x: bool, y: bool) -> Rect {
    let mut out = r;
    if x {
        out.x = r.x.max(c.x);
        out.width = (r.right().min(c.right()) - out.x).max(0.0);
    }
    if y {
        out.y = r.y.max(c.y);
        out.height = (r.bottom().min(c.bottom()) - out.y).max(0.0);
    }
    out
}
