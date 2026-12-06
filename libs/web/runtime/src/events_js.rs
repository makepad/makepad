//! DOM listeners and synchronous dispatch across the window and node path.
use crate::js_host::{accessor,arg,field,method,report_throw,with_host,HostClass,WebHost};
use crate::fetch_js::{attach_abort_hook,parse_signal_opt,AbortHook};
use crate::session::{Events,PageSession};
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

#[derive(Clone)]
struct Entry {
    target: Option<NodeId>, kind: String, options: ListenerOptions, handler: Handler, inline: bool,
}

const WINDOW_HANDLERS: &[&str] = &["load","error","resize","scroll","hashchange","popstate",
    "beforeunload","unload","pageshow","pagehide","storage","online","offline","message"];

fn window_handler(dom: &Dom, n: NodeId, kind: &str) -> bool {
    WINDOW_HANDLERS.contains(&kind) && dom.element_data(n).is_some_and(|e| e.is_html("body") || e.is_html("frameset"))
}

/// Install parser-created content handlers before the next author script or load.
pub(crate) fn parser_handlers(h: &mut WebHost) {
    let dom = &mut h.page.dom;
    let Some(html) = dom.document_element(h.page.doc) else { return };
    let Some(body) = dom.children(html).find(|&n| dom.element_data(n).is_some_and(|e| e.is_html("body") || e.is_html("frameset"))) else {return};
    for &kind in WINDOW_HANDLERS {
        if dom.has_attr(body,&format!("on{kind}")) && h.events.parsed.insert((body,kind)) {
            h.events.sync_attribute(dom,body,kind,true);
        }
    }
}

#[derive(Default)]
pub(crate) struct EventState {
    parsed: HashSet<(NodeId,&'static str)>,
    entries: HashMap<ListenerId,Entry>,
    functions: HashMap<(Option<NodeId>,String,bool,ObjId),ListenerId>,
    idl: HashMap<(Option<NodeId>,String),ListenerId>,
    window: Vec<ListenerId>,
    next_id: u64,
}

impl EventState {
    pub fn trace_node(&self,dom: &Dom,n: NodeId,tr: &mut GcTracer<'_>) {
        for id in dom.listener_ids(n) { self.trace(id,tr); }
    }
    fn trace(&self,id: ListenerId,tr: &mut GcTracer<'_>) {
        if let Some(f) = self.entries.get(&id).and_then(|e| e.handler.function()) { tr.mark_obj(f); }
    }
    pub fn trace_window(&self,tr: &mut GcTracer<'_>) { for &id in &self.window { self.trace(id,tr); } }
    pub(crate) fn remove(&mut self,dom: &mut Dom,id: ListenerId) {
        let Some(entry) = self.entries.remove(&id) else { return };
        if let Some(n) = entry.target { dom.remove_event_listener(n,&entry.kind,id,entry.options.capture); }
        else { self.window.retain(|i| *i != id); }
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
        if let Some(n) = entry.target { dom.add_event_listener(n,&entry.kind,id,entry.options); }
        else { self.window.push(id); }
        if entry.inline { self.idl.insert((entry.target,entry.kind.clone()),id); }
        else if let Some(f) = entry.handler.function() { self.functions.insert((entry.target,entry.kind.clone(),entry.options.capture,f),id); }
        self.entries.insert(id,entry);
        id
    }

    pub fn sync_attribute(&mut self,dom: &mut Dom,n: NodeId,kind: &str,active_doc: bool) {
        let forwarded = window_handler(dom,n,kind);
        if forwarded && !active_doc { return; }
        if forwarded {
            if let Some(&name)=WINDOW_HANDLERS.iter().find(|&&name|name==kind){self.parsed.insert((n,name));}
        }
        let key = ((!forwarded).then_some(n),kind.to_owned());
        let source = dom.get_attr(n,&format!("on{kind}")).map(str::to_owned);
        if let Some(&id) = self.idl.get(&key) {
            if let Some(s) = source { self.entries.get_mut(&id).unwrap().handler = Handler::Attribute(s,None); }
            else { self.remove(dom,id); }
        } else if let Some(source) = source {
            self.add(dom,Entry { target:key.0,kind:key.1,options:Default::default(),handler:Handler::Attribute(source,None),inline:true });
        }
    }

    fn discover(&mut self,dom: &mut Dom,n: NodeId,kind: &str) {
        if !window_handler(dom,n,kind) && !self.idl.contains_key(&(Some(n),kind.to_string())) && dom.has_attr(n,&format!("on{kind}")) {
            self.sync_attribute(dom,n,kind,true);
        }
    }
}
pub(crate) struct LiveEvent {
    pub(crate) event: Event,
    pub(crate) initialized: bool, pub(crate) trusted: bool, pub(crate) time_stamp: f64,
    detail: JsValue, pub(crate) target: JsValue, pub(crate) current: JsValue, pub(crate) stop_immediate: bool, pub(crate) in_passive: bool, pub(crate) dispatching: bool,
    /// The shadow-aware path while dispatching, target to root, for `composedPath()`.
    path: Vec<EventPathStep>, has_window: bool,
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
        Self { event,detail,initialized:true,trusted:true,time_stamp:0.,target:JsValue::NULL,current:JsValue::NULL,
            stop_immediate:false,in_passive:false,dispatching:false,path:Vec::new(),has_window:false }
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

fn target(vm: &mut Vm,h: &WebHost,t: JsValue) -> JsResult<Option<NodeId>> {
    if t.as_obj()==Some(vm.global) || t.is_undefined() { Ok(None) } else { h.node(vm,t,HostClass::Node).map(Some) }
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
                Ok(h.alloc_with_proto(vm,HostClass::EventTargetObj,proto,id,vec![]))
            })
        }),
        "Event" => Some(|cx,_,a| construct(cx,a,"Event")), "MouseEvent" => Some(|cx,_,a| construct(cx,a,"MouseEvent")),
        "PointerEvent" => Some(|cx,_,a| construct(cx,a,"PointerEvent")),
        "KeyboardEvent" => Some(|cx,_,a| construct(cx,a,"KeyboardEvent")), "InputEvent" => Some(|cx,_,a| construct(cx,a,"InputEvent")),
        "MessageEvent" => Some(|cx,_,a| construct(cx,a,"MessageEvent")), "CloseEvent" => Some(|cx,_,a| construct(cx,a,"CloseEvent")),
        "TransitionEvent" => Some(|cx,_,a| construct(cx,a,"TransitionEvent")), "AnimationEvent" => Some(|cx,_,a| construct(cx,a,"AnimationEvent")),
        "CustomEvent" => Some(|cx,_,a| construct(cx,a,"CustomEvent")),
        "ProgressEvent" => Some(|cx,_,a| construct(cx,a,"ProgressEvent")),
        "ErrorEvent" => Some(|cx,_,a| construct(cx,a,"ErrorEvent")),
        "PromiseRejectionEvent" => Some(|cx,_,a| construct(cx,a,"PromiseRejectionEvent")), _ => None,
    }
}
fn construct(cx: &mut JsContext,a: &[JsValue],class: &str) -> JsResult<JsValue> {
    if a.is_empty() || cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("Expected new Event(type)")); }
    let ty = cx.to_string(a[0])?;
    let init = arg(a,1);
    if !init.is_nullish() && !init.is_object() { return Err(cx.vm.type_error("Expected event options")); }
    let bubbles = flag(cx,init,"bubbles")?;
    let cancelable = flag(cx,init,"cancelable")?;
    let composed = flag(cx,init,"composed")?;
    let detail = if matches!(class,"CustomEvent"|"MouseEvent"|"PointerEvent") { read(cx,init,"detail")? } else { JsValue::UNDEFINED };
    let detail = if class == "CustomEvent" && detail.is_undefined() { JsValue::NULL } else { detail };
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
        vm.heap.obj_mut(object.as_obj().unwrap()).proto = Some(proto);
        Ok(object)
    })?;
    let mark = cx.root_mark(); cx.root(obj);
    let result = (|| {
        for &key in match class {
            "PointerEvent"=> &["clientX","clientY","pageX","pageY","offsetX","offsetY","movementX","movementY",
                "button","buttons","relatedTarget","pointerId","pointerType","isPrimary","width","height","pressure"][..],
            "MouseEvent"=> &["clientX","clientY","button","buttons","relatedTarget","pageX","pageY","offsetX","offsetY","movementX","movementY"][..],
            "KeyboardEvent"=> &["key","code","shiftKey","ctrlKey","altKey","metaKey"][..],
            "TransitionEvent"=> &["propertyName","elapsedTime","pseudoElement"][..],
            "AnimationEvent"=> &["animationName","elapsedTime","pseudoElement"][..],
            "CloseEvent"=> &["code","reason","wasClean"][..],
            "MessageEvent"=> &["data","origin","lastEventId","source","ports"][..],
            "InputEvent"=> &["data","inputType"][..],
            "ProgressEvent"=> &["lengthComputable","loaded","total"][..],
            "PromiseRejectionEvent"=> &["promise","reason"][..],
            "ErrorEvent"=> &["message","filename","lineno","colno","error"][..], _=> &[][..],
        } {
            let raw = read(cx,init,key)?;
            let v = match key {
                "data" if class=="MessageEvent" && raw.is_undefined() => JsValue::NULL,
                "source" if raw.is_undefined() => JsValue::NULL,
                "ports" if raw.is_undefined() => JsValue::from_obj(cx.vm.new_array(vec![])),
                "reason" if class=="PromiseRejectionEvent" => raw,
                "lineno"|"colno" => JsValue::number(if raw.is_undefined() {0.} else {cx.to_number(raw)?}),
                "reason"|"origin"|"lastEventId"|"propertyName"|"animationName"|"pseudoElement"|"message"|"filename" => {
                    let s = if raw.is_undefined() { "".into() } else { cx.to_string(raw)? }; cx.vm.new_string(&s)
                }
                "elapsedTime"|"code" => JsValue::number(if raw.is_undefined() {0.} else {cx.to_number(raw)?}),
                "wasClean" | "lengthComputable" => JsValue::from_bool(cx.vm.truthy(raw)),
                "loaded" | "total" => JsValue::number(if raw.is_undefined() {0.} else {cx.to_number(raw)?}),
                _ => raw,
            };
            field(cx.vm,obj.as_obj().unwrap(),key,v);
        }
        Ok(obj)
    })();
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
        "beforeunload","unload","pageshow","pagehide","storage","online","offline","message",
        "popstate","hashchange","abort","pointerdown","pointermove","pointerup","pointercancel","resize",
        "animationstart","animationiteration","animationend","animationcancel",
        "transitionrun","transitionstart","transitionend","transitioncancel","unhandledrejection","rejectionhandled");
    install_handler(vm,h.protos["Document"],"readystatechange");
    let ev = h.protos["Event"];
    macro_rules! getters { ($($key:literal),+) => { $(accessor(vm,ev,$key,Some(|cx,t,_| event_prop(cx,t,$key)),None);)+ }; }
    getters!("type","bubbles","cancelable","composed","target","srcElement","currentTarget","eventPhase","defaultPrevented","timeStamp");
    for p in [h.protos["CustomEvent"], h.protos["MouseEvent"]] {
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
}
fn create_event(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("Missing event interface")); }
    let interface = cx.to_string(a[0])?;
    with_host(cx,|vm,h| {
        let doc = h.node(vm,t,HostClass::Node)?;
        if !h.page.dom.node(doc).is_some_and(|n| n.is_document()) { return Err(vm.type_error("Expected Document")); }
        let class = match interface.to_ascii_lowercase().as_str() {
            "event" | "events" | "htmlevents" | "svgevents" => "Event",
            "customevent" => "CustomEvent", "mouseevent" | "mouseevents" => "MouseEvent",
            "keyboardevent" => "KeyboardEvent", "messageevent" => "MessageEvent",
            _ => return Err(h.dom_exception(vm,"NotSupportedError","Unsupported legacy event interface")),
        };
        let mut live = LiveEvent::new("",false,false,JsValue::NULL);
        live.initialized = false;
        live.trusted = false;
        Ok(h.new_event(vm,class,live).1)
    })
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
        .or_else(||h.try_id(vm,t,HostClass::Xhr))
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
    let opts = ListenerOptions {
        capture: if opt.is_object() {flag(cx,opt,"capture")?} else {cx.vm.truthy(opt)},
        once: add && flag(cx,opt,"once")?, passive:add && flag(cx,opt,"passive")?,
    };
    let signal = if add { parse_signal_opt(cx,opt)? } else { None };
    let Some(f) = callback.as_obj() else { return Ok(JsValue::UNDEFINED); };
    with_host(cx,|vm,h| {
        if let Some(target_id) = target_id(vm,h,t) {
            let entry = h.host_event_targets[&target_id].iter().find(|l|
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
        if let Some(n) = target { h.events.discover(&mut h.page.dom,n,&kind); }
        if let Some(&id) = h.events.functions.get(&(target,kind.clone(),opts.capture,f)) {
            if !add { h.events.remove(&mut h.page.dom,id); }
        } else if add {
            let id = h.events.add(&mut h.page.dom,Entry {target,kind,options:opts,handler:Handler::Callback(f),inline:false});
            if signal.is_some_and(|sig| !attach_abort_hook(h,sig,AbortHook::RemoveDomListener(id))) {
                h.events.remove(&mut h.page.dom,id);
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}
fn idl(cx: &mut JsContext,t: JsValue,kind: &str,set: Option<JsValue>) -> JsResult<JsValue> {
    if let Some(id) = with_host(cx,|vm,h|Ok(target_id(vm,h,t)))? {
        return with_host(cx,|vm,h| {
            let index = h.host_event_targets[&id].iter().position(|l| l.handler && l.kind == kind);
            if let Some(v) = set {
                if let Some(f) = v.as_obj().filter(|_|vm.is_callable(v)) {
                    if let Some(i) = index { h.host_event_targets.get_mut(&id).unwrap()[i].callback=f; }
                    else {
                        let listener_id=h.fresh_id();
                        h.host_event_targets.get_mut(&id).unwrap().push(TargetListener {id:listener_id,kind:kind.into(),
                            handler:true,options:Default::default(),callback:f});
                    }
                } else if let Some(i)=index { h.host_event_targets.get_mut(&id).unwrap().remove(i); }
                Ok(JsValue::UNDEFINED)
            } else { Ok(index.map_or(JsValue::NULL,|i|JsValue::from_obj(h.host_event_targets[&id][i].callback))) }
        });
    }
    let id = with_host(cx,|vm,h| {
        let mut target = target(vm,h,t)?;
        if let Some(n) = target {
            if window_handler(&h.page.dom,n,kind) {
                if h.owner_document(n) != h.page.doc { return Ok(None); }
                target = None;
            } else { h.events.discover(&mut h.page.dom,n,kind); }
        }
        let id = h.events.idl.get(&(target,kind.to_owned())).copied();
        if let Some(v) = set {
            if vm.is_callable(v) {
                let handler = Handler::Callback(v.as_obj().unwrap());
                if let Some(id) = id { h.events.entries.get_mut(&id).unwrap().handler = handler; }
                else { h.events.add(&mut h.page.dom,Entry {target,handler,kind:kind.into(),options:Default::default(),inline:true}); }
            } else if let Some(id) = id { h.events.remove(&mut h.page.dom,id); }
            Ok(None)
        } else { Ok(id) }
    })?;
    if let Some(id) = id { function(cx,id) } else { Ok(JsValue::NULL) }
}
fn function(cx: &mut JsContext,id: ListenerId) -> JsResult<JsValue> {
    let handler = with_host(cx,|_,h| Ok(h.events.entries.get(&id).map(|e| e.handler.clone())))?;
    match handler {
        Some(Handler::Attribute(source,None)) => {
            let source = cx.vm.new_string(&format!("(function(event){{\n{source}\n}})"));
            let eval = JsValue::from_obj(cx.vm.realm.eval_fn);
            let f = cx.call(eval,JsValue::UNDEFINED,&[source])?;
            with_host(cx,|_,h| {
                if let Some(Entry {handler:Handler::Attribute(_,slot),..}) = h.events.entries.get_mut(&id) { *slot=f.as_obj(); }
                Ok(f)
            })
        }
        Some(h) => Ok(h.function().map_or(JsValue::NULL,JsValue::from_obj)), None => Ok(JsValue::NULL),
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

fn invoke(cx: &mut JsContext,id: ListenerId,event: JsValue,eid: u64,current: JsValue) -> JsResult<()> {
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
    let Some(inline) = with_host(cx,|_,h| {
        let Some(entry) = h.events.entries.get(&id) else { return Ok(None) };
        let (inline,opts) = (entry.inline,entry.options);
        let e = h.live_events.get_mut(&eid).unwrap();
        e.current=current; e.in_passive=opts.passive;
        if opts.once { h.events.remove(&mut h.page.dom,id); }
        Ok(Some(inline))
    })? else { return Ok(()) };
    let result = call_listener(cx,f,current,event);
    match result {
        Ok(v) if inline && v==JsValue::FALSE => { event_prop(cx,event,"prevent")?; }
        Err(JsException::Thrown(e)) => {
            let mark = cx.root_mark(); cx.root(e);
            let reported=report_throw(cx,e); cx.root_reset(mark); reported?;
        }
        Err(e)=>return Err(e), _=>{}
    }
    Ok(())
}
fn window_phase(cx: &mut JsContext,event: JsValue,eid: u64,capture: bool,at_target: bool) -> JsResult<()> {
    let ids = with_host(cx,|_,h| {
        let e=h.live_events.get_mut(&eid).unwrap();
        e.event.phase=if at_target {EventPhase::AtTarget} else if capture {EventPhase::Capturing} else {EventPhase::Bubbling};
        Ok(h.events.window.iter().copied().filter(|id| h.events.entries.get(id).is_some_and(|l|
            l.kind==e.event.event_type && l.options.capture==capture)).collect::<Vec<_>>())
    })?;
    let window=JsValue::from_obj(cx.vm.global);
    for id in ids {
        if with_host(cx,|_,h| Ok(h.live_events[&eid].stop_immediate))? {break;}
        invoke(cx,id,event,eid,window)?;
    }
    Ok(())
}

pub(crate) fn dispatch(cx: &mut JsContext,t: JsValue,event: JsValue) -> JsResult<bool> {
    let mark = cx.root_mark(); cx.root(event); cx.root(t);
    let setup = with_host(cx,|vm,h| {
        let object = target_id(vm,h,t);
        let target = if object.is_some() { None } else { target(vm,h,t)? };
        let eid = h.receiver_id(vm,event,HostClass::Event)?;
        let ev = h.live_events.get_mut(&eid).unwrap();
        if ev.dispatching || !ev.initialized { return Err(h.dom_exception(vm,"InvalidStateError","Event is uninitialized or already being dispatched")); }
        ev.dispatching=true;
        ev.target=t;
        let ty = ev.event.event_type.clone();
        // The shadow-aware path, target to root, with each step's retargeted target.
        let (steps,path) = match target {
            Some(n) => { let (d,p) = EventDispatch::new_composed(&h.page.dom,n,&mut ev.event); (Some(d),p) }
            None => (None,Vec::new()),
        };
        let has_window = object.is_none() && (target.is_none()
            || (ty != "load" && path.last().map(|s| s.node) == Some(h.page.doc)));
        for step in &path {
            h.events.discover(&mut h.page.dom,step.node,&ty);
            for n in [step.node,step.target] { let wrapper = h.wrap_node(vm,n); vm.temp_roots.push(wrapper); }
        }
        let outer = path.last().map(|s| h.wrap_node(vm,s.target)).unwrap_or(t);
        vm.temp_roots.push(outer);
        let ev = h.live_events.get_mut(&eid).unwrap();
        ev.path = path; ev.has_window = has_window;
        h.event_dispatch_depth += 1;
        Ok((eid,target,has_window,object,steps,outer))
    });
    let (eid,node,window,object,steps,outer) = match setup { Ok(s)=>s,Err(e)=>{cx.root_reset(mark);return Err(e)} };
    // The window sees the target retargeted to the document's tree.
    let at_window = |cx: &mut JsContext| with_host(cx,|_,h| { h.live_events.get_mut(&eid).unwrap().target = outer; Ok(()) });
    let result = (|| {
        if let Some(id) = object {
            for capture in [true,false] {
                if with_host(cx,|_,h| Ok(h.live_events[&eid].event.propagation_stopped()))? { break; }
                let listeners = with_host(cx,|_,h| {
                    let e = h.live_events.get_mut(&eid).unwrap();
                    e.event.phase = EventPhase::AtTarget;
                    e.current = t;
                    Ok(h.host_event_targets[&id].iter().filter(|l|l.kind==e.event.event_type && l.options.capture==capture)
                        .map(|l|l.id).collect::<Vec<_>>())
                })?;
                for listener in listeners {
                    let entry = with_host(cx,|_,h| {
                        let e=h.live_events.get_mut(&eid).unwrap();
                        if e.stop_immediate { return Ok(None); }
                        let Some(l)=h.host_event_targets[&id].iter().find(|l|l.id==listener) else {return Ok(None)};
                        let result=(JsValue::from_obj(l.callback),l.handler);
                        e.in_passive=l.options.passive;
                        if l.options.once { remove_target_listener(h,id,listener); }
                        Ok(Some(result))
                    })?;
                    if let Some((cb,handler))=entry {
                        match call_listener(cx,cb,t,event) {
                            Ok(v) if handler && v==JsValue::FALSE => {event_prop(cx,event,"prevent")?;}
                            Err(JsException::Thrown(e)) => {cx.root(e); report_throw(cx,e)?;}
                            Err(e) => return Err(e), _=>{}
                        }
                    }
                }
            }
        }
        if window && with_host(cx,|_,h| Ok(!h.live_events[&eid].event.propagation_stopped()))? { at_window(cx)?; window_phase(cx,event,eid,true,node.is_none())?; }
        if let Some(mut steps) = steps {
            while let Some((id,current))=with_host(cx,|vm,h| {
                let live = h.live_events.get_mut(&eid).unwrap();
                let Some(i) = steps.next(&mut h.page.dom,&mut live.event) else { return Ok(None) };
                let (current,target) = (h.wrap_node(vm,i.current_target),h.wrap_node(vm,i.target));
                h.live_events.get_mut(&eid).unwrap().target = target;
                Ok(Some((i.listener,current)))
            })? {
                invoke(cx,id,event,eid,current)?;
            }
        }
        if window && with_host(cx,|_,h| {
            let e=&h.live_events[&eid];
            Ok((node.is_none() || e.event.bubbles) && !e.event.propagation_stopped())
        })? { at_window(cx)?; window_phase(cx,event,eid,false,node.is_none())?; }
        with_host(cx,|_,h| Ok(!h.live_events[&eid].event.default_prevented()))
    })();
    with_host(cx,|_,h| {
        let e=h.live_events.get_mut(&eid).unwrap();
        e.finish_dispatch();
        // A target inside a shadow tree is not exposed after dispatch.
        let dom = &h.page.dom;
        e.target = if node.is_some_and(|n| dom.node(dom.subtree_root(n)).is_some_and(|r| r.is_shadow_root())) { JsValue::NULL } else { t };
        h.event_dispatch_depth-=1; Ok(())
    })?;
    cx.root_reset(mark); result
}

#[derive(Default)]
pub(crate) struct EventInit<'a> {
    pub state: Option<Option<&'a str>>,
    pub strings: &'a [(&'a str,&'a str)],
    pub numbers: &'a [(&'a str,f64)],
    pub flags: &'a [(&'a str,bool)],
}

impl PageSession {
    /// HTML's "notify about rejected promises": `unhandledrejection` (an
    /// uncanceled one is reported as an error) and `rejectionhandled`, on
    /// the window. The taken promises are rooted before anything allocates.
    pub(crate) fn report_promise_rejections(&mut self,events: &mut Events) {
        let Some(js)=&mut self.js else {return};
        let (unhandled,handled) = js.take_promise_rejections();
        if unhandled.is_empty() && handled.is_empty() { return; }
        self.set_fuel(self.config.turn_ops_budget);
        let result = self.js.as_mut().unwrap().with_context(Some(&mut self.host),|cx| {
            let mark = cx.root_mark();
            for &(p,r) in unhandled.iter().chain(&handled) { cx.root(JsValue::from_obj(p)); cx.root(r); }
            let lists = [("unhandledrejection",unhandled),("rejectionhandled",handled)];
            let result = lists.into_iter().try_for_each(|(kind,list)| list.into_iter().try_for_each(|(p,r)| {
                let ev = with_host(cx,|vm,h| {
                    let (_,ev) = h.new_event(vm,"PromiseRejectionEvent",LiveEvent::new(kind,false,kind=="unhandledrejection",JsValue::NULL));
                    vm.temp_roots.push(ev);
                    let obj = ev.as_obj().unwrap();
                    field(vm,obj,"promise",JsValue::from_obj(p));
                    field(vm,obj,"reason",r);
                    Ok(ev)
                })?;
                let window = JsValue::from_obj(cx.vm.global);
                if dispatch(cx,window,ev)? && kind == "unhandledrejection" { report_throw(cx,r)?; }
                Ok(())
            }));
            cx.root_reset(mark);
            result
        });
        self.record_ops();
        if let Err(e) = result { self.report_error(e); }
        events.append(&mut self.host.events_out);
    }

    pub(crate) fn fire(&mut self,node: Option<NodeId>,kind: &str,class: &str,bubbles: bool,cancelable: bool,
        init: EventInit<'_>,events: &mut Events) -> bool {
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js)=&mut self.js else {return true};
        let result=js.with_context(Some(&mut self.host),|cx| {
            let state = init.state.map(|s| crate::web_apis::parse_state(cx,s)).transpose()?;
            let (target,event)=with_host(cx,|vm,h| {
                let target=match node {Some(n)=>h.wrap_node(vm,n),None=>JsValue::from_obj(vm.global)};
                let (_,ev)=h.new_event(vm,class,LiveEvent::new(kind,bubbles,cancelable,JsValue::NULL));
                let obj=ev.as_obj().unwrap();
                if let Some(state) = state { field(vm,obj,"state",state); }
                for &(key,s) in init.strings {let v=vm.new_string(s);field(vm,obj,key,v);}
                for &(key,n) in init.numbers {field(vm,obj,key,JsValue::number(n));}
                for &(key,b) in init.flags {field(vm,obj,key,JsValue::from_bool(b));}
                Ok((target,ev))
            })?;
            dispatch(cx,target,event)
        });
        self.record_ops();
        let allowed = match result {Ok(v)=>v,Err(e)=>{self.report_error(e);false}};
        self.microtasks(events);
        self.after_turn(events);
        allowed
    }
}
