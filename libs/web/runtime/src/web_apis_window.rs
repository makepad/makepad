#![forbid(unsafe_code)]

use super::*;

pub(crate) struct LiveMediaQuery {
    pub media: String,
    pub list: makepad_web_css::MediaQueryList,
    pub last_matches: bool,
    pub obj: ObjId,
    pub onchange: Option<ObjId>,
    pub listeners: Vec<ObjId>,
}
impl LiveMediaQuery {
    pub fn trace(&self,tr: &mut GcTracer) {
        tr.mark_obj(self.obj);
        for &f in self.listeners.iter().chain(&self.onchange) { tr.mark_obj(f); }
    }
}

fn media_viewport(h: &WebHost) -> makepad_web_css::ViewportCtx {
    makepad_web_css::ViewportCtx { width:h.viewport.width,height:h.viewport.height,dpi:h.dpi,dark_mode:h.dark_mode }
}

pub(super) fn install_window(vm: &mut Vm,h: &WebHost) {
    let win = h.protos["Window"];
    macro_rules! metric { ($($k:literal),*) => { $(accessor(vm,win,$k,Some(|cx,t,_| window_metric(cx,t,$k)),None);)* }; }
    metric!("innerWidth","innerHeight","devicePixelRatio","scrollX","scrollY");
    method(vm,win,"scrollTo",0,|cx,t,a| window_scroll(cx,t,a,false));
    method(vm,win,"scroll",0,|cx,t,a| window_scroll(cx,t,a,false));
    method(vm,win,"scrollBy",0,|cx,t,a| window_scroll(cx,t,a,true));
    method(vm,win,"requestResize",0,|cx,t,_| with_host(cx, |vm,h| {
        let doc = crate::frames::window_receiver_frame(vm, h, t).and_then(|id| h.frames.by_iframe.get(&id)).map(|f| f.doc);
        doc.ok_or("NotAllowedError").and_then(|doc| crate::observers_js::request_resize_for_frame(h, doc))
            .map(|_| JsValue::UNDEFINED)
            .map_err(|name| h.dom_exception(vm, name, "requestResize() is not allowed on this window"))
    }));
    method(vm,win,"matchMedia",1,|cx,_,a| {
        let media = cx.to_string(arg(a,0))?.to_string();
        let list = makepad_web_css::parse_media_query_list(&makepad_web_css::tokenizer::tokenize(&media));
        with_host(cx,|vm,h| {
            let last_matches = list.matches(&media_viewport(h));
            let id = h.fresh_id();
            let value = h.alloc(vm,HostClass::MediaQueryList,id,vec![]);
            h.media_queries.insert(id,LiveMediaQuery { media,list,last_matches,obj:value.as_obj().unwrap(),
                onchange:None,listeners:vec![] });
            Ok(value)
        })
    });
    let proto = h.protos["MediaQueryList"];
    for (name,cb) in [("matches", (|cx,t,_| query_prop(cx,t,"matches",None)) as NativeCallback),
        ("media", |cx,t,_| query_prop(cx,t,"media",None))] {
        accessor(vm,proto,name,Some(cb),None);
    }
    accessor(vm,proto,"onchange",Some(|cx,t,_| query_prop(cx,t,"onchange",None)),
        Some(|cx,t,a| query_prop(cx,t,"onchange",Some(arg(a,0)))));
    method(vm,proto,"addEventListener",2,|cx,t,a| query_listener(cx,t,a,true,false));
    method(vm,proto,"removeEventListener",2,|cx,t,a| query_listener(cx,t,a,false,false));
    method(vm,proto,"addListener",1,|cx,t,a| query_listener(cx,t,a,true,true));
    method(vm,proto,"removeListener",1,|cx,t,a| query_listener(cx,t,a,false,true));
    let crypto = vm.new_object();
    method(vm,crypto,"getRandomValues",1,random_values);
    method(vm,crypto,"randomUUID",0,random_uuid);
    field(vm,vm.global,"crypto",JsValue::from_obj(crypto));
}

fn window_metric(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    use makepad_web_types::Size;
    with_host(cx, |vm,h| {
        let id = crate::frames::window_receiver_frame(vm, h, t);
        let metric = match key {
            "devicePixelRatio" => h.dpi,
            "scrollX" | "scrollY" => {
                let p = id.and_then(|id| h.frames.by_iframe.get(&id)).map_or(h.paint_tree.viewport_scroll, |f| f.render.scroll);
                if key == "scrollX" { p.x } else { p.y }
            }
            _ => {
                let size = if let Some(id) = id {
                    h.ensure_layout_for_js();
                    h.holder_tree(id).and_then(|t| t.find(crate::tree_build::layout_id(id))).map(|n| Size::new(n.content_box.width, n.content_box.height))
                        .or_else(|| h.frames.by_iframe.get(&id).map(|f| f.render.paint_tree.viewport).filter(|s| s.width > 0. && s.height > 0.))
                        .unwrap_or(Size::new(300., 150.))
                } else { h.viewport };
                if key == "innerWidth" { size.width } else { size.height }
            }
        };
        Ok(JsValue::number(f64::from(metric)))
    })
}

pub(crate) fn smooth_scroll_requested(cx: &mut JsContext, options: JsValue) -> JsResult<bool> {
    let behavior = prop(cx, options, "behavior")?;
    if behavior.is_undefined() { return Ok(false); }
    match &*cx.to_string(behavior)? {
        "auto"|"instant" => Ok(false), "smooth" => Ok(true),
        _ => Err(cx.vm.type_error("Unknown scroll behavior")),
    }
}

fn scroll_coordinate(cx: &mut JsContext, value: JsValue) -> JsResult<f32> {
    let n = cx.to_number(value)?;
    Ok(if n.is_finite() { n.clamp(f32::MIN.into(), f32::MAX.into()) as f32 } else { 0. })
}

fn window_scroll(cx: &mut JsContext,t: JsValue,a: &[JsValue],relative: bool) -> JsResult<JsValue> {
    let (x,y,smooth) = if a.len() >= 2 {
        (Some(scroll_coordinate(cx, a[0])?), Some(scroll_coordinate(cx, a[1])?), false)
    } else if arg(a, 0).is_nullish() {
        (None, None, false)
    } else {
        let options = arg(a, 0);
        if !options.is_object() { return Err(cx.vm.type_error("Expected ScrollToOptions or two coordinates")); }
        let smooth = smooth_scroll_requested(cx, options)?;
        let mut coord = |key| -> JsResult<Option<f32>> {
            let v = prop(cx, options, key)?;
            if v.is_undefined() { Ok(None) } else { scroll_coordinate(cx, v).map(Some) }
        };
        (coord("left")?, coord("top")?, smooth)
    };
    with_host(cx,|vm,h| {
        h.ensure_layout_for_js();
        let frame = crate::frames::window_receiver_frame(vm, h, t);
        let old = frame.and_then(|id| h.frames.by_iframe.get(&id)).map_or(h.paint_tree.viewport_scroll, |f| f.render.scroll);
        let axis = |p,v:Option<f32>| if relative {p+v.unwrap_or(0.)} else {v.unwrap_or(p)};
        let next = makepad_web_types::Point::new(axis(old.x,x),axis(old.y,y));
        if let Some(id) = frame {
            h.with_frame_tree_mut(id, |tree| tree.set_viewport_scroll(next));
        } else {
            h.scroll_to(None, next, smooth);
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn query_prop(cx: &mut JsContext,t: JsValue,key: &str,set: Option<JsValue>) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let id = h.receiver_id(vm,t,HostClass::MediaQueryList)?;
        let vp = media_viewport(h);
        let q = h.media_queries.get_mut(&id).unwrap();
        if let Some(v) = set { q.onchange = v.as_obj().filter(|_| vm.is_callable(v)); return Ok(JsValue::UNDEFINED); }
        Ok(match key { "matches" => JsValue::from_bool(q.list.matches(&vp)), "media" => vm.new_string(&q.media),
            _ => q.onchange.map_or(JsValue::NULL,JsValue::from_obj) })
    })
}

fn query_listener(cx: &mut JsContext,t: JsValue,a: &[JsValue],add: bool,legacy: bool) -> JsResult<JsValue> {
    if !legacy && cx.to_string(arg(a,0))?.as_ref() != "change" { return Ok(JsValue::UNDEFINED); }
    let cb = arg(a,usize::from(!legacy));
    with_host(cx,|vm,h| {
        let id = h.receiver_id(vm,t,HostClass::MediaQueryList)?;
        let list = &mut h.media_queries.get_mut(&id).unwrap().listeners;
        if let Some(f) = cb.as_obj().filter(|_| vm.is_callable(cb)) {
            if add && !list.contains(&f) { list.push(f); }
            if !add { list.retain(|&other| other != f); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

impl PageSession {
    pub(crate) fn notify_media(&mut self,events: &mut Events) {
        let vp = media_viewport(&self.host);
        let changed: Vec<_> = self.host.media_queries.iter_mut().filter_map(|(&id,q)| {
            let matches = q.list.matches(&vp);
            (std::mem::replace(&mut q.last_matches,matches) != matches).then_some(id)
        }).collect();
        let doc = self.document;
        for id in changed {
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else { break };
            let result = js.with_context(Some(&mut self.host),|cx| {
                let Some((target,event,callbacks)) = with_host(cx,|vm,h| {
                    let Some(q) = h.media_queries.get(&id) else { return Ok(None) };
                    let target = JsValue::from_obj(q.obj);
                    let media = vm.new_string(&q.media);
                    let matches = q.last_matches;
                    let callbacks = q.listeners.iter().chain(&q.onchange).copied().collect::<Vec<_>>();
                    let mut e = crate::events_js::LiveEvent::new("change",false,false,JsValue::NULL);
                    e.target = target; e.current = target;
                    let (_,event) = h.new_event(vm,"Event",e);
                    field(vm,event.as_obj().unwrap(),"matches",JsValue::from_bool(matches));
                    field(vm,event.as_obj().unwrap(),"media",media);
                    Ok(Some((target,event,callbacks)))
                })? else { return Ok(()) };
                let mark = cx.root_mark();
                cx.root(event); cx.root(target);
                for f in &callbacks { cx.root(JsValue::from_obj(*f)); }
                let result = (|| {
                    for f in callbacks {
                        if with_host(cx,|_,h| Ok(h.media_queries.get(&id).is_some_and(|q|
                            q.listeners.contains(&f) || q.onchange == Some(f))))? {
                            match cx.call(JsValue::from_obj(f),target,&[event]) {
                                Err(JsException::Thrown(e)) => { cx.root(e); crate::js_host::report_throw(cx,e)?; }
                                r => { r?; }
                            }
                        }
                    }
                    Ok(())
                })();
                with_host(cx,|vm,h| {
                    let eid = h.receiver_id(vm,event,HostClass::Event)?;
                    h.live_events.get_mut(&eid).unwrap().current = JsValue::NULL;
                    Ok(())
                })?;
                cx.root_reset(mark);
                result
            });
            self.record_ops();
            if let Err(e) = result { self.report_error(e); }
            self.microtasks(events); self.after_turn(events);
            if self.document != doc { break; }
        }
    }
}

#[cfg(unix)]
pub(crate) fn system_random(buf: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(buf)
}

// Native hosts supply the platform's bulk OS RNG. Standalone runtimes on other
// targets can still use web-net's OS-generated blob UUIDs. Skip both bytes
// containing fixed version/variant bits when extracting entropy.
#[cfg(not(unix))]
pub(crate) fn system_random(buf: &mut [u8]) -> std::io::Result<()> {
    use makepad_web_net::BlobRegistry;
    let origin = Origin::Opaque(0);
    for chunk in buf.chunks_mut(14) {
        let url = BlobRegistry::default().register(&origin,"",vec![]).map_err(std::io::Error::other)?;
        let id = url.path().rsplit('/').next().unwrap_or("").replace('-', "");
        let bytes = u128::from_str_radix(&id,16).map_err(std::io::Error::other)?.to_be_bytes();
        for (out,byte) in chunk.iter_mut().zip(bytes[..6].iter().chain(&bytes[7..8]).chain(&bytes[9..])) {
            *out = *byte;
        }
    }
    Ok(())
}

fn random_values(cx: &mut JsContext,_: JsValue,a: &[JsValue]) -> JsResult<JsValue> {
    use makepad_js::object::TypedArrayKind::{BigInt64,BigUint64,Int16,Int32,Int8,Uint16,Uint32,Uint8,Uint8Clamped};
    let value = arg(a,0);
    with_host(cx,|vm,h| {
        // The integer kinds are named, so a float view of any width is refused (Web Crypto §10.1.1).
        let obj = value.as_obj();
        let (buffer, start, len) = match obj.and_then(|o| vm.typed_array_info(o)) {
            Some(view) if matches!(view.kind, Int8|Uint8|Uint8Clamped|Int16|Uint16|Int32|Uint32|BigInt64|BigUint64) =>
                (view.buffer, view.byte_offset, view.len.saturating_mul(view.kind.elem_size())),
            Some(_) => return Err(h.dom_exception(vm,"TypeMismatchError","Expected an integer TypedArray")),
            None if obj.is_some_and(|o| vm.data_view_info(o).is_some()) =>
                return Err(h.dom_exception(vm,"TypeMismatchError","Expected an integer TypedArray")),
            _ => return Err(vm.type_error("Expected an integer TypedArray")),
        };
        if len > 65_536 { return Err(h.dom_exception(vm,"QuotaExceededError","Random byte quota exceeded")); }
        let Some(data) = vm.array_buffer_bytes_mut(buffer) else {
            return Err(vm.type_error("Detached, immutable or shared buffer"));
        };
        let bytes = data.get_mut(start..start.saturating_add(len)).ok_or_else(|| std::io::Error::other("Invalid view"));
        if bytes.and_then(h.config.random_bytes).is_err() { return Err(h.dom_exception(vm,"OperationError","OS randomness unavailable")); }
        Ok(value)
    })
}
fn random_uuid(cx: &mut JsContext,_: JsValue,_: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let mut bytes = [0;16];
        (h.config.random_bytes)(&mut bytes).map_err(|_| h.dom_exception(vm,"OperationError","OS randomness unavailable"))?;
        bytes[6] = 0x40 | (bytes[6] & 15); bytes[8] = 0x80 | (bytes[8] & 63);
        let digits = format!("{:032x}",u128::from_be_bytes(bytes));
        Ok(vm.new_string(&format!("{}-{}-{}-{}-{}",&digits[..8],&digits[8..12],&digits[12..16],&digits[16..20],&digits[20..])))
    })
}
