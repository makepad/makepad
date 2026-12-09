#![forbid(unsafe_code)]
//! DOM listeners and synchronous dispatch across the window and node path.
use crate::js_host::{accessor,arg,field,method,report_throw,with_host,HostClass,WebHost};
use crate::fetch_js::{attach_abort_hook,parse_signal_opt,AbortHook};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{PropFlags,GcTracer,JsContext,JsException,JsValue,NativeCallback,ObjId};
use makepad_web_dom::{composed_path_for,Dom,Event,EventDispatch,EventPathStep,EventPhase,ListenerId,ListenerOptions,NodeId};
use std::collections::{HashMap, HashSet};
#[derive(Clone)]
enum Handler { Callback(ObjId), Attribute(String,Option<ObjId>) }
impl Handler {
    fn function(&self) -> Option<ObjId> {
        match self { Self::Callback(f) => Some(*f), Self::Attribute(_,f) => *f }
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
    handler: Handler,
    inline: bool,
}

const WINDOW_HANDLERS: &[&str] = &["load","error","resize","scroll","hashchange","popstate",
    "beforeunload","unload","pageshow","pagehide","storage","online","offline","message","blur","focus","afterprint","beforeprint"];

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
    parsed: HashSet<(NodeId,&'static str)>,
    entries: HashMap<ListenerId,Entry>,
    functions: HashMap<(EventTargetKey,String,bool,ObjId),ListenerId>,
    idl: HashMap<(EventTargetKey,String),ListenerId>,
    window: Vec<ListenerId>,
    frame_windows: HashMap<NodeId, Vec<ListenerId>>,
    pub(crate) current_events: HashMap<ObjId, JsValue>,
    pub(crate) target_owner_frame: HashMap<u64, NodeId>,
    pub(crate) detached_frame_docs: HashSet<NodeId>,
    pub(crate) reporting_error: HashSet<ObjId>,
    next_id: u64,
}

impl EventState {
    pub fn trace_node(&self,dom: &Dom,n: NodeId,tr: &mut GcTracer<'_>) {
        for id in dom.listener_ids(n) { self.trace(id,tr); }
    }
    fn trace(&self,id: ListenerId,tr: &mut GcTracer<'_>) {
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
    pub(crate) fn window_listener_ids(&self, frame: Option<NodeId>, kind: &str) -> Vec<ListenerId> {
        let list = match frame {
            None => self.window.as_slice(),
            Some(f) => self.frame_windows.get(&f).map_or(&[][..], Vec::as_slice),
        };
        let mut ids = Vec::new();
        for capture in [true, false] {
            for &id in list {
                if self.entries.get(&id).is_some_and(|l| l.kind == kind && l.options.capture == capture) {
                    ids.push(id);
                }
            }
        }
        ids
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
        for id in dom.listener_ids(n) { self.remove(dom,id); }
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
        let forwarded = window_handler(dom,n,kind);
        if forwarded && !active_doc { return; }
        if forwarded {
            if let Some(&name)=WINDOW_HANDLERS.iter().find(|&&name|name==kind){self.parsed.insert((n,name));}
        }
        let target = if forwarded {
            owner_frame.map_or(EventTargetKey::TopWindow, EventTargetKey::FrameWindow)
        } else {
            EventTargetKey::Node(n)
        };
        let key = (target, kind.to_owned());
        let source = dom.get_attr(n,&format!("on{kind}")).map(str::to_owned);
        if let Some(&id) = self.idl.get(&key) {
            if let Some(s) = source {
                let entry = self.entries.get_mut(&id).unwrap();
                entry.handler = Handler::Attribute(s,None);
                entry.owner_frame = owner_frame;
            } else { self.remove(dom,id); }
        } else if let Some(source) = source {
            self.add(dom,Entry { target:key.0,owner_frame,kind:key.1,options:Default::default(),handler:Handler::Attribute(source,None),inline:true });
        }
    }

    fn discover(&mut self,dom: &mut Dom,n: NodeId,kind: &str,owner_frame: Option<NodeId>) {
        if !window_handler(dom,n,kind) && !self.idl.contains_key(&(EventTargetKey::Node(n),kind.to_string())) && dom.has_attr(n,&format!("on{kind}")) {
            self.sync_attribute_for(dom,n,kind,true,owner_frame);
        }
    }
    /// Fast zero-alloc check before allocating high-frequency pointer/wheel JS events.
    pub(crate) fn has_any_listener(&self, dom: &Dom, node: NodeId, kind: &str) -> bool {
        if self.entries.values().any(|e| e.kind == kind) { return true; }
        let attr = match kind {
            "pointermove" => "onpointermove", "mousemove" => "onmousemove",
            "mouseover" => "onmouseover", "mouseout" => "onmouseout",
            "mouseenter" => "onmouseenter", "mouseleave" => "onmouseleave",
            "wheel" => "onwheel", "scroll" => "onscroll", "scrollend" => "onscrollend",
            _ => return true,
        };
        let mut cur = Some(node);
        while let Some(n) = cur {
            if dom.has_attr(n, attr) { return true; }
            cur = dom.parent(n).or_else(|| dom.shadow_host(n));
        }
        false
    }
    /// Where non-passive `wheel`/`mousewheel` listeners may cancel a wheel ([`crate::scroll_fast::wheel_targets`]).
    pub(crate) fn non_passive_wheel_targets(&self, h: &WebHost) -> crate::scroll_fast::NonPassiveWheelTargets {
        crate::scroll_fast::wheel_targets(h, self.entries.values()
            .filter(|e| !e.options.passive && matches!(e.kind.as_str(), "wheel" | "mousewheel")).map(|e| e.target))
    }
}
pub(crate) struct LiveEvent {
    pub(crate) event: Event,
    pub(crate) initialized: bool, pub(crate) trusted: bool, pub(crate) is_mouse: bool, pub(crate) time_stamp: f64,
    pub(crate) detail: JsValue, pub(crate) target: JsValue, pub(crate) current: JsValue, pub(crate) stop_immediate: bool, pub(crate) in_passive: bool, pub(crate) dispatching: bool,
    /// The shadow-aware path while dispatching, target to root, for `composedPath()`.
    pub(crate) path: Vec<EventPathStep>, pub(crate) has_window: bool,
    pub(crate) progress: Option<(bool, f64, f64)>,
}
/// The user-agent events that cross shadow boundaries.
fn composed_by_default(kind: &str) -> bool {
    matches!(kind, "click"|"mousedown"|"mouseup"|"mousemove"|"mouseover"|"mouseout"|"pointerdown"|"pointermove"|"pointerup"
        |"pointercancel"|"wheel"|"keydown"|"keyup"|"input"|"focus"|"blur"|"focusin"|"focusout")
}
impl LiveEvent {
    pub(crate) fn new(kind: &str,bubbles: bool,cancelable: bool,detail: JsValue) -> Self {
        let mut event = Event::new(kind,bubbles,cancelable);
        event.composed = composed_by_default(kind);
        Self { event,detail,initialized:true,trusted:true,is_mouse:false,time_stamp:0.,target:JsValue::NULL,current:JsValue::NULL,
            stop_immediate:false,in_passive:false,dispatching:false,path:Vec::new(),has_window:false,progress:None }
    }
    pub(crate) fn finish_dispatch(&mut self) {
        let (canceled, composed) = (self.event.default_prevented(), self.event.composed);
        self.event = Event::new(&self.event.event_type,self.event.bubbles,self.event.cancelable);
        self.event.composed = composed;
        if canceled { self.event.prevent_default(); }
        self.current=JsValue::NULL; self.in_passive=false; self.stop_immediate=false; self.dispatching=false;
        self.path.clear(); self.has_window=false;
    }
    pub fn trace(&self,_host: &WebHost,tr: &mut GcTracer<'_>) {
        for v in [self.detail,self.target,self.current] { tr.mark_value(v); }
    }
}

fn target(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<EventTargetKey> {
    let win = t.as_obj().or_else(|| t.is_nullish().then_some(vm.global));
    if win.is_none() || win == Some(h.frames.root_global_or(vm)) {
        Ok(EventTargetKey::TopWindow)
    } else if let Some(iframe) = win.and_then(|o| h.frames.by_window.get(&o).copied()) {
        Ok(EventTargetKey::FrameWindow(iframe))
    } else {
        h.node(vm, t, HostClass::Node).map(EventTargetKey::Node)
    }
}
fn read(cx: &mut JsContext,obj: JsValue,key: &str) -> JsResult<JsValue> {
    if !obj.is_object() { return Ok(JsValue::UNDEFINED); }
    let atom = cx.vm.atoms.intern(key); cx.get_v(obj,atom)
}
fn flag(cx: &mut JsContext,obj: JsValue,key: &str) -> JsResult<bool> {
    let v = read(cx,obj,key)?; Ok(cx.vm.truthy(v))
}

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    match name {
        "EventTarget" => Some(|cx,_,_| {
            let fallback = with_host(cx,|_,h|Ok(h.protos["EventTarget"]))?;
            if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("EventTarget requires new")); }
            let proto = cx.prototype_for_new(cx.vm.native_new_target,fallback)?;
            with_host(cx,|vm,h| {
                let id = h.fresh_id();
                h.host_event_targets.insert(id,Vec::new());
                if let Some(doc) = crate::frames_nav::caller_doc(vm, h) { h.events.target_owner_frame.insert(id, doc); }
                Ok(h.alloc_with_proto(vm,HostClass::EventTargetObj,proto,id,vec![]))
            })
        }),
        "Event" => Some(|cx,_,a| construct_event(cx,a,"Event")), "MouseEvent" => Some(|cx,_,a| construct_event(cx,a,"MouseEvent")),
        "PointerEvent" => Some(|cx,_,a| construct_event(cx,a,"PointerEvent")),
        "KeyboardEvent" => Some(|cx,_,a| construct_event(cx,a,"KeyboardEvent")), "InputEvent" => Some(|cx,_,a| construct_event(cx,a,"InputEvent")),
        "MessageEvent" => Some(|cx,_,a| construct_event(cx,a,"MessageEvent")), "CloseEvent" => Some(|cx,_,a| construct_event(cx,a,"CloseEvent")),
        "TransitionEvent" => Some(|cx,_,a| construct_event(cx,a,"TransitionEvent")), "AnimationEvent" => Some(|cx,_,a| construct_event(cx,a,"AnimationEvent")),
        "CustomEvent" => Some(|cx,_,a| construct_event(cx,a,"CustomEvent")),
        "ProgressEvent" => Some(|cx,_,a| construct_event(cx,a,"ProgressEvent")),
        "ErrorEvent" => Some(|cx,_,a| construct_event(cx,a,"ErrorEvent")),
        "PromiseRejectionEvent" => Some(|cx,_,a| construct_event(cx,a,"PromiseRejectionEvent")),
        _ => crate::events_extra::extra_constructor(name),
    }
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
        let raw = read(cx,init,"detail")?;
        if raw.is_undefined() { JsValue::NULL } else { raw }
    } else if crate::events_extra::is_ui_event_class(class) {
        let raw = read(cx,init,"detail")?;
        JsValue::number(if raw.is_undefined() { 0. } else { f64::from(cx.to_int32(raw)?) })
    } else {
        JsValue::UNDEFINED
    };
    cx.root(detail);
    let fallback = with_host(cx,|_,h| Ok(h.protos[class]))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target,fallback)?;
    if class == "PromiseRejectionEvent" && !read(cx,init,"promise")?.is_object() {
        return Err(cx.vm.type_error("PromiseRejectionEvent requires a promise"));
    }
    let obj = with_host(cx,|vm,h| {
        let mut live = LiveEvent::new(&ty,bubbles,cancelable,detail);
        live.event.composed = composed;
        live.trusted = false;
        let object = h.new_event(vm,class,live).1;
        vm.set_object_proto(object.as_obj().unwrap(), Some(proto));
        Ok(object)
    })?;
    let mark = cx.root_mark(); cx.root(obj);
    let result = crate::events_extra::init_subclass_fields(cx, obj.as_obj().unwrap(), class, init).map(|()| obj);
    cx.root_reset(mark); result
}
pub(crate) fn install(vm: &mut Vm,h: &WebHost) {
    let et = h.protos["EventTarget"];
    method(vm,et,"addEventListener",2,|cx,t,a| listener(cx,t,a,true));
    method(vm,et,"removeEventListener",2,|cx,t,a| listener(cx,t,a,false));
    method(vm,et,"dispatchEvent",1,|cx,t,a| {
        let ev = arg(a,0);
        with_host(cx,|vm,h| {
            let id = h.receiver_id(vm,ev,HostClass::Event)?;
            if !h.live_events[&id].dispatching { h.live_events.get_mut(&id).unwrap().trusted = false; }
            Ok(())
        })?;
        dispatch(cx,t,ev).map(JsValue::from_bool)
    });
    macro_rules! handlers { ($($kind:literal),+) => { $(accessor(vm,et,concat!("on",$kind),
        Some(|cx,t,_| idl(cx,t,$kind,None)), Some(|cx,t,a| idl(cx,t,$kind,Some(arg(a,0)))));)+ }; }
    handlers!("click","input","change","submit","keydown","keyup","mousedown","mouseup","mouseover","mouseout",
        "mouseenter","mouseleave","mousemove","focus","blur","focusin","focusout","load","error","wheel","scroll",
        "beforeunload","unload","pageshow","pagehide","storage","online","offline","message","afterprint","beforeprint",
        "popstate","hashchange","abort","pointerdown","pointermove","pointerup","pointercancel","resize",
        "animationstart","animationiteration","animationend","animationcancel",
        "transitionrun","transitionstart","transitionend","transitioncancel","unhandledrejection","rejectionhandled");
    install_handler(vm,h.protos["Document"],"readystatechange");
    let ev = h.protos["Event"];
    macro_rules! getters { ($($key:literal),+) => { $(accessor(vm,ev,$key,Some(|cx,t,_| event_prop(cx,t,$key)),None);)+ }; }
    getters!("type","bubbles","cancelable","composed","target","srcElement","currentTarget","eventPhase","defaultPrevented","timeStamp");
    for p in [h.protos["CustomEvent"], h.protos["UIEvent"]] {
        accessor(vm,p,"detail",Some(|cx,t,_| event_prop(cx,t,"detail")),None);
    }
    accessor(vm,ev,"returnValue",Some(|cx,t,_| event_prop(cx,t,"returnValue")),
        Some(|cx,t,a| if !cx.vm.truthy(arg(a,0)) { event_prop(cx,t,"prevent") } else { Ok(JsValue::UNDEFINED) }));
    accessor(vm,ev,"cancelBubble",Some(|cx,t,_| event_prop(cx,t,"cancelBubble")),
        Some(|cx,t,a| if cx.vm.truthy(arg(a,0)) { event_prop(cx,t,"stop") } else { Ok(JsValue::UNDEFINED) }));
    let ctor = crate::js_host::own(vm,ev,"constructor").as_obj().unwrap();
    for (name,i) in [("NONE",0),("CAPTURING_PHASE",1),("AT_TARGET",2),("BUBBLING_PHASE",3)] {
        let key = vm.atoms.intern(name);
        for o in [ctor,ev] { vm.define_value(o,key,JsValue::from_i32(i),PropFlags(PropFlags::ENUMERABLE)); }
    }
    method(vm,h.protos["Document"],"createEvent",1,create_event);
    method(vm,ev,"initEvent",1,|cx,t,a| init_event(cx,t,a,false));
    method(vm,h.protos["CustomEvent"],"initCustomEvent",1,|cx,t,a| init_event(cx,t,a,true));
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

fn init_event(cx: &mut JsContext, t: JsValue, a: &[JsValue], custom: bool) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("Missing event type")); }
    let ty = cx.to_string(a[0])?;
    with_host(cx, |vm,h| {
        let id = h.receiver_id(vm,t,HostClass::Event)?;
        let live = h.live_events.get_mut(&id).unwrap();
        if !live.dispatching {
            let composed = live.event.composed;
            live.event = Event::new(&ty,vm.truthy(arg(a,1)),vm.truthy(arg(a,2)));
            live.event.composed = composed;
            live.initialized = true;
            live.trusted = false;
            live.stop_immediate = false;
            live.target = JsValue::NULL;
            if custom { live.detail = a.get(3).copied().filter(|v| !v.is_undefined()).unwrap_or(JsValue::NULL); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn trusted_getter(cx: &mut JsContext,t: JsValue,_: &[JsValue]) -> JsResult<JsValue> {
    event_prop(cx,t,"isTrusted")
}

fn event_prop(cx: &mut JsContext,t: JsValue,key: &str) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let id = h.receiver_id(vm,t,HostClass::Event)?;
        let e = &mut h.live_events.get_mut(&id).unwrap();
        Ok(match key {
            "prevent" => { if !e.in_passive { e.event.prevent_default(); } JsValue::UNDEFINED }
            "stop" => { e.event.stop_propagation(); JsValue::UNDEFINED }
            "immediate" => { e.stop_immediate = true; e.event.stop_immediate_propagation(); JsValue::UNDEFINED }
            "type"=>vm.new_string(&e.event.event_type),"target"|"srcElement"=>e.target,"currentTarget"=>e.current,"detail"=>e.detail,
            "bubbles"=>JsValue::from_bool(e.event.bubbles),"cancelable"=>JsValue::from_bool(e.event.cancelable),
            "composed"=>JsValue::from_bool(e.event.composed),
            "timeStamp"=>JsValue::number(e.time_stamp), "isTrusted"=>JsValue::from_bool(e.trusted),
            "returnValue"=>JsValue::from_bool(!e.event.default_prevented()), "cancelBubble"=>JsValue::from_bool(e.event.propagation_stopped()),
            "defaultPrevented"=>JsValue::from_bool(e.event.default_prevented()),
            _=>JsValue::from_i32(match e.event.phase { EventPhase::None=>0,EventPhase::Capturing=>1,EventPhase::AtTarget=>2,EventPhase::Bubbling=>3 }),
        })
    })
}
/// `Event.composedPath()`: empty outside dispatch; closed shadow trees the
/// current target is not in stay hidden.
fn composed_path(cx: &mut JsContext,t: JsValue) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let id = h.receiver_id(vm,t,HostClass::Event)?;
        let e = &h.live_events[&id];
        if !e.dispatching { return Ok(JsValue::from_obj(vm.new_array(vec![]))); }
        let window = e.current.as_obj() == Some(vm.global);
        let (nodes, with_window) = if window {
            (composed_path_for(&e.path,e.path.last().map(|s| s.node).filter(|&r| r == h.page.doc)), true)
        } else if let Some(cur) = h.try_id(vm,e.current,HostClass::Node).map(crate::shadow_js::node_id) {
            if !e.path.iter().any(|s| s.node == cur) { return Ok(JsValue::from_obj(vm.new_array(vec![]))); }
            let nodes = composed_path_for(&e.path,Some(cur));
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
    })
}
pub(crate) struct TargetListener {
    id: u64,
    kind: String,
    pub callback: ObjId,
    options: ListenerOptions,
    handler: bool,
}
fn target_id(vm: &Vm,h: &WebHost,t: JsValue) -> Option<u64> {
    h.try_id(vm,t,HostClass::EventTargetObj).or_else(||h.try_id(vm,t,HostClass::FileReader))
        .or_else(||h.try_id(vm,t,HostClass::Xhr)).or_else(||h.try_id(vm,t,HostClass::AbortSignal))
}
pub(crate) fn remove_target_listener(h: &mut WebHost,target_id: u64,listener_id: u64) {
    if let Some(list) = h.host_event_targets.get_mut(&target_id) { list.retain(|l| l.id != listener_id); }
}
pub(crate) fn install_handler(vm: &mut Vm,proto: ObjId,name: &str) {
    macro_rules! handlers { ($($key:literal),*) => { match name {
        $($key => accessor(vm,proto,concat!("on",$key),Some(|cx,t,_|idl(cx,t,$key,None)),
            Some(|cx,t,a|idl(cx,t,$key,Some(arg(a,0)))))),*, _ => {}
    } }; }
    handlers!("loadstart","loadend","progress","load","error","abort","timeout","readystatechange");
}

fn listener(cx: &mut JsContext,t: JsValue,a: &[JsValue],add: bool) -> JsResult<JsValue> {
    let kind = cx.to_string(arg(a,0))?.to_string();
    let callback = arg(a,1);
    if a.len() < 2 { return Err(cx.vm.type_error("Missing event listener")); }
    if !callback.is_nullish() && !callback.is_object() { return Err(cx.vm.type_error("Expected an EventListener")); }
    let opt = arg(a,2);
    let passive_raw = if add && opt.is_object() { read(cx, opt, "passive")? } else { JsValue::UNDEFINED };
    let passive_explicit = if passive_raw.is_undefined() { None } else { Some(cx.vm.truthy(passive_raw)) };
    let mut opts = ListenerOptions {
        capture: if opt.is_object() {flag(cx,opt,"capture")?} else {cx.vm.truthy(opt)},
        once: add && flag(cx,opt,"once")?, passive: passive_explicit.unwrap_or(false),
    };
    let signal = if add { parse_signal_opt(cx,opt)? } else { None };
    let Some(f) = callback.as_obj() else { return Ok(JsValue::UNDEFINED); };
    with_host(cx,|vm,h| {
        if let Some(target_id) = target_id(vm,h,t) {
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
                        id,kind,callback:f,options:opts,handler:false,
                    });
                }
            }
            return Ok(JsValue::UNDEFINED);
        }
        let target = target(vm,h,t)?;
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
            let id = h.events.add(&mut h.page.dom,Entry {target,owner_frame,kind,options:opts,handler:Handler::Callback(f),inline:false});
            if signal.is_some_and(|sig| !attach_abort_hook(h,sig,AbortHook::RemoveDomListener(id))) {
                h.events.remove(&mut h.page.dom,id);
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}
pub(crate) fn idl(cx: &mut JsContext,t: JsValue,kind: &str,set: Option<JsValue>) -> JsResult<JsValue> {
    if let Some(id) = with_host(cx,|vm,h|Ok(target_id(vm,h,t)))? {
        return with_host(cx,|vm,h| {
            let list = h.host_event_targets.entry(id).or_default();
            let index = list.iter().position(|l| l.handler && l.kind == kind);
            if let Some(v) = set {
                if let Some(f) = v.as_obj().filter(|_|vm.is_callable(v)) {
                    if let Some(i) = index { list[i].callback=f; }
                    else {
                        let listener_id=h.fresh_id();
                        h.host_event_targets.entry(id).or_default().push(TargetListener {id:listener_id,kind:kind.into(),
                            handler:true,options:Default::default(),callback:f});
                    }
                } else if let Some(i)=index { list.remove(i); }
                Ok(JsValue::UNDEFINED)
            } else { Ok(index.map_or(JsValue::NULL,|i|JsValue::from_obj(list[i].callback))) }
        });
    }
    let id = with_host(cx,|vm,h| {
        let mut target = target(vm,h,t)?;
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
            if vm.is_callable(v) {
                let handler = Handler::Callback(v.as_obj().unwrap());
                if let Some(id) = id { h.events.entries.get_mut(&id).unwrap().handler = handler; }
                else { h.events.add(&mut h.page.dom,Entry {target,owner_frame,handler,kind:kind.into(),options:Default::default(),inline:true}); }
            } else if let Some(id) = id { h.events.remove(&mut h.page.dom,id); }
            Ok(None)
        } else { Ok(id) }
    })?;
    if let Some(id) = id { function(cx,id) } else { Ok(JsValue::NULL) }
}
fn function(cx: &mut JsContext,id: ListenerId) -> JsResult<JsValue> {
    let info = with_host(cx,|_,h| Ok(h.events.entries.get(&id).map(|e| (e.handler.clone(), e.owner_frame))))?;
    match info {
        Some((Handler::Attribute(source,None), owner_frame)) => {
            let prev = with_host(cx, |vm, h| Ok(crate::frames::switch_frame(vm, h, owner_frame)))?;
            // The attribute setter has already checked the Trusted Types sink.
            let compiled = cx.compile_function_body("event", &source);
            let _ = with_host(cx, |vm, h| {
                crate::frames::switch_frame(vm, h, prev);
                Ok(())
            });
            let f = compiled?;
            with_host(cx,|_,h| {
                if let Some(Entry {handler:Handler::Attribute(_,slot),..}) = h.events.entries.get_mut(&id) { *slot=f.as_obj(); }
                Ok(f)
            })
        }
        Some((h, _)) => Ok(h.function().map_or(JsValue::NULL,JsValue::from_obj)), None => Ok(JsValue::NULL),
    }
}
fn call_listener(cx: &mut JsContext, cb: JsValue, target: JsValue, event: JsValue) -> JsResult<JsValue> {
    if cx.vm.is_callable(cb) { return cx.call(cb,target,&[event]); }
    let mark = cx.root_mark();
    cx.root(cb);
    let result = cx.get_named(cb,"handleEvent").and_then(|method| cx.call(method,cb,&[event]));
    cx.root_reset(mark);
    result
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
    let Some((inline, target_frame, win_onerror, cb_win, prev_ev)) = with_host(cx,|vm,h| {
        let Some(entry) = h.events.entries.get(&id) else { return Ok(None) };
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
        let win_onerror = inline && entry.kind == "error" && matches!(entry.target, EventTargetKey::TopWindow | EventTargetKey::FrameWindow(_));
        let e = h.live_events.get_mut(&eid).unwrap();
        e.current=current; e.in_passive=opts.passive;
        if opts.once { h.events.remove(&mut h.page.dom,id); }
        let prev_ev = if in_shadow { h.events.current_events.remove(&cb_win) } else { h.events.current_events.insert(cb_win, event) };
        // A listener runs in its own realm; an attribute handler in its element's document's.
        let target_frame = cb_realm.map(|(_, w)| h.frames.by_window.get(&w).copied()).or(is_attr.then_some(owner_frame));
        Ok(Some((inline, target_frame, win_onerror, cb_win, prev_ev)))
    })? else { return Ok(()) };
    let call_it = |cx: &mut JsContext| -> JsResult<JsValue> {
        if win_onerror {
            let msg = read(cx, event, "message")?;
            if !msg.is_undefined() {
                let file = read(cx, event, "filename")?;
                let line = read(cx, event, "lineno")?;
                let col = read(cx, event, "colno")?;
                let err = read(cx, event, "error")?;
                return cx.call(f, current, &[msg, file, line, col, err]);
            }
        }
        call_listener(cx, f, current, event)
    };
    let result = crate::frames::with_frame(cx, target_frame, call_it);
    let handled = match result {
        Ok(v) if (win_onerror && v == JsValue::TRUE) || (inline && !win_onerror && v == JsValue::FALSE) => event_prop(cx, event, "prevent").map(|_| ()),
        Ok(v) if inline && !win_onerror => crate::events_extra::coerce_beforeunload(cx, v, eid),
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
    let (ids, window_obj, swap_legacy) = with_host(cx,|vm,h| {
        let e=h.live_events.get_mut(&eid).unwrap();
        e.event.phase=if at_target {EventPhase::AtTarget} else if capture {EventPhase::Capturing} else {EventPhase::Bubbling};
        let list = match win_frame {
            None => h.events.window.as_slice(),
            Some(f) => h.events.frame_windows.get(&f).map_or(&[][..], Vec::as_slice),
        };
        let ty = e.event.event_type.clone();
        let has_std = list.iter().any(|id| h.events.entries.get(id).is_some_and(|l| l.kind == ty));
        let (match_ty, swap_legacy) = if !has_std && e.trusted {
            if let Some(leg) = crate::events_extra::legacy_event_type(&ty) {
                e.event.event_type = leg.into();
                (leg.to_string(), Some(ty))
            } else { (ty, None) }
        } else { (ty, None) };
        let ids = list.iter().copied().filter(|id| h.events.entries.get(id).is_some_and(|l|
            l.kind==match_ty && l.options.capture==capture)).collect::<Vec<_>>();
        let win = match win_frame {
            None => h.frames.root_global_or(vm),
            Some(f) => h.frames.by_iframe.get(&f).and_then(|st| st.window()).unwrap_or_else(|| h.frames.root_global_or(vm)),
        };
        Ok((ids, JsValue::from_obj(win), swap_legacy))
    })?;
    let res = (|| {
        for id in ids {
            if with_host(cx,|_,h| Ok(h.live_events[&eid].stop_immediate))? {break;}
            invoke(cx,id,event,eid,window_obj,false)?;
        }
        Ok(())
    })();
    if let Some(orig) = swap_legacy {
        let _ = with_host(cx, |_, h| { h.live_events.get_mut(&eid).unwrap().event.event_type = orig; Ok(()) });
    }
    res
}

fn dispatch_legacy_node_path(cx: &mut JsContext, event: JsValue, eid: u64, std_ty: &str, leg_ty: &str) -> JsResult<()> {
    let (path, bubbles) = with_host(cx, |_, h| {
        let live = &h.live_events[&eid];
        Ok((live.path.clone(), live.event.bubbles))
    })?;
    if path.is_empty() { return Ok(()); }
    let mut stages: Vec<(EventPathStep, EventPhase, Option<bool>)> = Vec::with_capacity(path.len() * 2);
    for &step in path[1..].iter().rev() { stages.push((step, EventPhase::Capturing, Some(true))); }
    stages.push((path[0], EventPhase::AtTarget, None));
    if bubbles {
        for &step in path[1..].iter() { stages.push((step, EventPhase::Bubbling, Some(false))); }
    }
    for (step, phase, cap_filter) in stages {
        if with_host(cx, |_, h| Ok(h.live_events[&eid].event.propagation_stopped()))? { break; }
        let (ids, current, swapped, in_shadow) = with_host(cx, |vm, h| {
            let all = h.page.dom.listener_ids(step.node);
            let has_std = all.iter().any(|id| h.events.entries.get(id).is_some_and(|l| l.kind == std_ty));
            let (match_ty, swapped) = if has_std { (std_ty, false) } else { (leg_ty, true) };
            let ids: Vec<ListenerId> = all.into_iter().filter(|id| h.events.entries.get(id).is_some_and(|l|
                l.kind == match_ty && cap_filter.is_none_or(|c| l.options.capture == c))).collect();
            let in_shadow = h.page.dom.node(h.page.dom.subtree_root(step.target)).is_some_and(|r| r.is_shadow_root());
            let (cur, tgt) = (h.wrap_node(vm, step.node), h.wrap_node(vm, step.target));
            if let Some(rt) = step.related_target {
                let w = h.wrap_node(vm, rt);
                field(vm, event.as_obj().unwrap(), "relatedTarget", w);
            }
            let live = h.live_events.get_mut(&eid).unwrap();
            live.event.phase = phase;
            live.target = tgt;
            let did_swap = swapped && !ids.is_empty();
            if did_swap { live.event.event_type = leg_ty.into(); }
            Ok((ids, cur, did_swap, in_shadow))
        })?;
        let res = (|| {
            for id in ids {
                if with_host(cx, |_, h| Ok(h.live_events[&eid].stop_immediate))? { break; }
                invoke(cx, id, event, eid, current, in_shadow)?;
            }
            Ok(())
        })();
        if swapped {
            let _ = with_host(cx, |_, h| { h.live_events.get_mut(&eid).unwrap().event.event_type = std_ty.into(); Ok(()) });
        }
        res?;
    }
    Ok(())
}

pub(crate) fn dispatch(cx: &mut JsContext,t: JsValue,event: JsValue) -> JsResult<bool> {
    let mark = cx.root_mark(); cx.root(event); cx.root(t);
    let setup = with_host(cx,|vm,h| {
        let object = target_id(vm,h,t);
        let key = if object.is_some() { None } else { Some(target(vm,h,t)?) };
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
        let (steps,path) = match node_target {
            Some(n) => { let (d,p) = EventDispatch::new_composed(&h.page.dom,n,&mut ev.event); (Some(d),p) }
            None => (None,Vec::new()),
        };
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
        for step in &path {
            let frame = h.frames.frame_of_doc(h.owner_document(step.node));
            h.events.discover(&mut h.page.dom,step.node,&ty,frame);
            if let Some(leg) = legacy_ty { h.events.discover(&mut h.page.dom,step.node,leg,frame); }
            for n in [step.node,step.target] { let wrapper = h.wrap_node(vm,n); vm.temp_roots.push(wrapper); }
        }
        let outer = path.last().map(|s| h.wrap_node(vm,s.target)).unwrap_or(t);
        vm.temp_roots.push(outer);
        let shadow_steps: HashSet<NodeId> = path.iter()
            .filter(|s| h.page.dom.node(h.page.dom.subtree_root(s.target)).is_some_and(|r| r.is_shadow_root()))
            .map(|s| s.node)
            .collect();
        let ev = h.live_events.get_mut(&eid).unwrap();
        let is_click_activation = node_target.is_some() && !ev.trusted && ev.is_mouse && ty == "click";
        let click_bubbles = ev.event.bubbles;
        ev.path = path.clone(); ev.has_window = win_target.is_some();
        let activation = if is_click_activation {
            crate::events_extra::find_and_pre_activate(h, &path, click_bubbles, click_xy)
        } else { None };
        h.event_dispatch_depth += 1;
        Ok(Ok((eid,node_target,win_target,object,steps,outer,activation,shadow_steps,legacy_ty.map(|l| (ty, l)),target_in_shadow || rt_in_shadow,has_rt,final_rt)))
    });
    let (eid,node,win_target,object,steps,outer,activation,shadow_steps,legacy_pair,clear_targets,has_rt,final_rt) = match setup {
        Ok(Ok(s)) => s,
        Ok(Err(allowed)) => { cx.root_reset(mark); return Ok(allowed); }
        Err(e) => { cx.root_reset(mark); return Err(e); }
    };
    if let Some(rt) = final_rt { cx.root(rt); }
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
                        let cb_realm = crate::frames_nav::listener_realm(vm, h, cb_obj);
                        if cb_realm.is_some_and(|(doc, _)| !h.is_active_doc(doc)) { return Ok(None); }
                        let cb_win = cb_realm.map(|(_, w)| w).unwrap_or_else(|| h.frames.root_global_or(vm));
                        let result=(JsValue::from_obj(cb_obj),is_handler,cb_win,cb_realm.map(|(_, w)| h.frames.by_window.get(&w).copied()));
                        h.live_events.get_mut(&eid).unwrap().in_passive = passive;
                        if once { remove_target_listener(h,id,listener); }
                        let prev_ev = h.events.current_events.insert(cb_win, event);
                        Ok(Some((result, prev_ev)))
                    })?;
                    if let Some(((cb,handler,cb_win,cb_frame), prev_ev))=entry {
                        let res = match crate::frames::with_frame(cx, cb_frame, |cx| call_listener(cx,cb,t,event)) {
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
        if let Some((ref std_ty, leg_ty)) = legacy_pair {
            if steps.is_some() {
                dispatch_legacy_node_path(cx, event, eid, std_ty, leg_ty)?;
            }
        } else if let Some(mut steps) = steps {
            while let Some((id,current,in_shadow))=with_host(cx,|vm,h| {
                let live = h.live_events.get_mut(&eid).unwrap();
                let Some(i) = steps.next(&mut h.page.dom,&mut live.event) else { return Ok(None) };
                let step_rt = live.event.related_target;
                let in_shadow = shadow_steps.contains(&i.current_target);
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
    let result = match (result, activation) {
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
    };
    cx.root_reset(mark); result
}

pub(crate) use crate::events_extra::EventInit;
