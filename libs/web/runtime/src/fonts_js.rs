//! Per-document downloadable fonts. Workers return validated bytes, while this realm owns
//! the wrappers, promise capabilities, stylesheet membership and renderer handles.
use crate::events_js::LiveEvent;
use crate::fetch_js::{option, Capability};
use crate::js_host::{accessor, arg, method, own, prop, report_throw, with_host, HostAction, HostClass, WebHost};
use crate::platform_js::{new_pair_iterator, PairKind};
use crate::session::{Events, PageSession};
use crate::{DecodedPayload, FontHandle, ResourceKind, ResourceOp, RuntimeEvent};
use makepad_js::{
    error::JsResult, vm::Vm, Atom, GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId, ObjectKind,
    PropFlags,
};
use makepad_web_css::{self as css, FontSrc, ParsedFontFace, ViewportCtx};
use makepad_web_net::{decode_webfont, FontLimits, Url};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FontFaceStatus {
    Unloaded,
    Loading,
    Loaded,
    Error,
}
use FontFaceStatus::*;
impl FontFaceStatus {
    fn name(self) -> &'static str {
        match self {
            Unloaded => "unloaded",
            Loading => "loading",
            Loaded => "loaded",
            Error => "error",
        }
    }
}

pub(crate) enum FontFaceSource {
    Urls { candidates: Vec<Url>, next_idx: usize },
    Bytes(Arc<Vec<u8>>),
}
pub(crate) struct FontFaceRecord {
    id: u64,
    obj: Option<ObjId>,
    css_connected: bool,
    css_key: Option<(ParsedFontFace, String)>,
    in_set: bool,
    family: String,
    family_lower: String,
    weight_str: String,
    weight_min: u16,
    weight_max: u16,
    style_str: String,
    italic: bool,
    stretch: String,
    unicode_range_str: String,
    unicode_ranges: Vec<(u32, u32)>,
    display_str: String,
    status: FontFaceStatus,
    source: FontFaceSource,
    handle: Option<FontHandle>,
    loaded_cap: Option<Capability>,
    loaded_settled: bool,
    fetch_active: bool,
    wait_caps: Vec<Capability>,
    error: &'static str,
}

impl FontFaceRecord {
    fn new(id: u64, desc: &ParsedFontFace, source: FontFaceSource) -> Self {
        let (min, max) = (desc.weight_min, desc.weight_max);
        Self {
            id,
            obj: None,
            css_connected: false,
            css_key: None,
            in_set: false,
            family: desc.family.clone(),
            family_lower: desc.family.to_ascii_lowercase(),
            weight_min: min,
            weight_max: max,
            weight_str: if min != max {
                format!("{min} {max}")
            } else if min == 400 {
                "normal".into()
            } else {
                min.to_string()
            },
            italic: desc.italic,
            style_str: if desc.italic { "italic" } else { "normal" }.into(),
            stretch: "normal".into(),
            unicode_range_str: desc
                .unicode_ranges
                .iter()
                .map(|r| format!("U+{:X}-{:X}", r.start, r.end))
                .collect::<Vec<_>>()
                .join(", "),
            unicode_ranges: desc.unicode_ranges.iter().map(|r| (r.start, r.end)).collect(),
            display_str: format!("{:?}", desc.display).to_ascii_lowercase(),
            source,
            handle: None,
            status: Unloaded,
            loaded_cap: None,
            loaded_settled: false,
            fetch_active: false,
            wait_caps: vec![],
            error: "NetworkError",
        }
    }
    fn trace(&self, tr: &mut GcTracer) {
        if let Some(cap) = self.loaded_cap {
            cap.trace(tr);
        }
        for cap in &self.wait_caps {
            cap.trace(tr);
        }
    }
    fn covers(&self, c: char) -> bool {
        self.unicode_ranges.iter().any(|&(a, b)| (a..=b).contains(&(c as u32)))
    }
    fn candidate(&self) -> Option<&Url> {
        match &self.source {
            FontFaceSource::Urls { candidates, next_idx } => candidates.get(*next_idx),
            _ => None,
        }
    }
}

pub(crate) struct FontListener {
    id: u64,
    kind: String,
    callback: ObjId,
    capture: bool,
    once: bool,
    passive: bool,
    handler: bool,
}

#[derive(Default)]
pub(crate) struct DocumentFonts {
    set_obj: Option<ObjId>,
    faces: Vec<FontFaceRecord>,
    last_font_order: Vec<FontHandle>,
    url_cache: HashMap<String, Arc<Vec<u8>>>,
    cached_urls: VecDeque<String>,
    ready_cap: Option<Capability>,
    ready_settled: bool,
    loading: bool,
    had_error: bool,
    listeners: Vec<FontListener>,
    notices: VecDeque<&'static str>,
    waits: Vec<(Capability, Vec<u64>)>,
    pending: bool,
    pub css_viewport: Option<ViewportCtx>,
}
impl DocumentFonts {
    fn cache(&mut self, key: String, data: Arc<Vec<u8>>, capacity: usize) {
        if capacity == 0 { return; }
        if !self.url_cache.contains_key(&key) {
            if self.cached_urls.len() == capacity {
                if let Some(oldest) = self.cached_urls.pop_front() {
                    self.url_cache.remove(&oldest);
                }
            }
            self.cached_urls.push_back(key.clone());
        }
        self.url_cache.insert(key, data);
    }
    fn index(&self, id: u64) -> Option<usize> {
        self.faces.iter().position(|f| f.id == id)
    }
    pub fn trace(&self, tr: &mut GcTracer) {
        if let Some(o) = self.set_obj {
            tr.mark_obj(o);
        }
        if let Some(c) = self.ready_cap {
            c.trace(tr);
        }
        for l in &self.listeners {
            tr.mark_obj(l.callback);
        }
        for f in &self.faces {
            if f.in_set
                || f.fetch_active
                || !f.wait_caps.is_empty()
                || (f.loaded_cap.is_some() && self.pending && !f.loaded_settled)
            {
                if let Some(obj) = f.obj {
                    tr.mark_obj(obj);
                }
                f.trace(tr);
            }
        }
        for (c, _) in &self.waits {
            c.trace(tr);
        }
    }
    pub fn trace_face(&self, id: u64, tr: &mut GcTracer) {
        if let Some(i) = self.index(id) {
            self.faces[i].trace(tr);
        }
    }
    pub fn finalize(&mut self, id: u64) {
        self.faces.retain(|f| f.id != id || f.in_set || f.fetch_active || !f.wait_caps.is_empty());
    }
    fn update_loading(&mut self) {
        let active = self.faces.iter().any(|f| f.in_set && f.status == Loading);
        if active == self.loading { return; }
        self.loading = active;
        if active {
            if self.ready_settled {
                self.ready_cap = None;
                self.ready_settled = false;
            }
            self.notices.push_back("loading");
        } else {
            self.notices.push_back("loadingdone");
            if std::mem::take(&mut self.had_error) {
                self.notices.push_back("loadingerror");
            }
        }
        self.pending = true;
    }
}

fn candidates(srcs: &[FontSrc], base: &Url) -> FontFaceSource {
    let urls = srcs
        .iter()
        .filter_map(|src| match src {
            FontSrc::Url { url, .. } => Url::parse_with_base(url, base).ok(),
            FontSrc::Local(_) => None,
        })
        .collect();
    FontFaceSource::Urls { candidates: urls, next_idx: 0 }
}
impl WebHost {
    fn sync_font_order(&mut self) {
        let members = self.fonts.faces.iter().filter(|f| f.in_set).filter_map(|f| f.handle);
        if members.clone().eq(self.fonts.last_font_order.iter().copied()) { return; }
        let handles: Vec<_> = members.collect();
        self.fonts.last_font_order.clone_from(&handles);
        self.events_out.push(RuntimeEvent::Resource(ResourceOp::SetFontOrder { handles }));
        self.text_cache = Default::default();
        self.dirty.layout = true;
    }

    fn sync_css_faces(&mut self) {
        let vp = self.media_ctx();
        if self.fonts.css_viewport == Some(vp) { return; }
        self.fonts.css_viewport = Some(vp);
        let mut existing = std::mem::take(&mut self.fonts.faces);
        let js_members = existing.iter().filter(|f| !f.css_connected && f.in_set).count();
        let limit = self.config.max_fonts_per_document.saturating_sub(js_members);
        for key in self.page.sheets.font_faces(&vp).into_iter().take(limit) {
            let base_key = key.1.to_string();
            let face = if let Some(pos) = existing
                .iter()
                .position(|f| f.css_key.as_ref().is_some_and(|(desc, base)| *desc == key.0 && *base == base_key))
            {
                existing.remove(pos)
            } else {
                let mut f = FontFaceRecord::new(self.fresh_id(), &key.0, candidates(&key.0.srcs, &key.1));
                f.css_connected = true;
                f.in_set = true;
                f.css_key = Some((key.0, base_key));
                f
            };
            self.fonts.faces.push(face);
        }
        let mut removed = Vec::new();
        for mut f in existing {
            if f.css_connected {
                removed.extend(f.handle.take());
                f.css_connected = false;
                f.css_key = None;
                f.in_set = false;
                if f.obj.is_none() && !f.fetch_active && f.wait_caps.is_empty() {
                    continue;
                }
            }
            self.fonts.faces.push(f);
        }
        for handle in removed { self.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveFont { handle })); }
        self.fonts.update_loading();
        self.sync_font_order();
    }
    fn unpublish_font(&mut self, handle: FontHandle) {
        self.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveFont { handle }));
        self.sync_font_order();
    }
    fn publish_font(&mut self, i: usize, handle: Option<FontHandle>) {
        let f = &mut self.fonts.faces[i];
        if !f.in_set || f.handle.is_some() || f.status != Loaded { return; }
        let FontFaceSource::Bytes(bytes) = &f.source else { return };
        let handle = handle.unwrap_or(FontHandle((1u64 << 63) | f.id));
        f.handle = Some(handle);
        self.events_out.push(RuntimeEvent::Resource(ResourceOp::PutFont {
            handle,
            family: f.family.clone(),
            weight_min: f.weight_min,
            weight_max: f.weight_max,
            italic: f.italic,
            unicode_ranges: f.unicode_ranges.clone(),
            sfnt_bytes: bytes.clone(),
        }));
        self.sync_font_order();
    }
    fn start_font(&mut self, i: usize) {
        let f = &mut self.fonts.faces[i];
        if f.status != Unloaded { return; }
        f.status = Loading;
        self.fonts.update_loading();
        self.try_candidate(i);
    }
    fn try_candidate(&mut self, i: usize) {
        let f = &mut self.fonts.faces[i];
        if let Some(url) = f.candidate().cloned() {
            let Some(bytes) = self.fonts.url_cache.get(&url.to_string()) else {
                f.fetch_active = true;
                self.actions.push(HostAction::Resource(ResourceKind::Font { face_id: f.id }, url));
                return;
            };
            f.source = FontFaceSource::Bytes(bytes.clone());
            f.status = Loaded;
            self.publish_font(i, None);
        } else {
            f.status = Error;
            self.fonts.had_error |= f.in_set;
        }
        self.fonts.pending = true;
        self.fonts.update_loading();
    }
    pub(crate) fn sync_document_fonts(&mut self) {
        self.sync_css_faces();
        if !self.fonts.faces.iter().any(|f| f.in_set && f.status == Unloaded) { return; }
        let mut needed = HashSet::new();
        let mut note = |s: &css::ComputedStyle, text: &str| {
            if text.is_empty() { return; }
            for i in matching(
                &self.fonts.faces,
                &s.inherited.font_family,
                s.inherited.font_weight,
                s.inherited.font_italic,
                text,
            ) {
                if self.fonts.faces[i].status == Unloaded {
                    needed.insert(i);
                }
            }
        };
        for (&node, s) in &self.styles.elements {
            if s.box_style.display == css::Display::None || s.inherited.visibility != css::Visibility::Visible {
                continue;
            }
            for child in self.page.dom.children(node) {
                if let Some(makepad_web_dom::NodeData::Text(t)) = self.page.dom.node(child).map(|n| &n.data) {
                    note(s, t);
                }
            }
        }
        for s in self.styles.before.values().chain(self.styles.after.values()) {
            if let css::Content::Text(t) = &s.box_style.content {
                note(s, t);
            }
        }
        for i in 0..self.fonts.faces.len() {
            if needed.contains(&i) {
                self.start_font(i);
            }
        }
    }
    fn font_set(&mut self, vm: &mut Vm) -> JsValue {
        if let Some(o) = self.fonts.set_obj { return JsValue::from_obj(o); }
        let set = self.alloc(vm, HostClass::FontFaceSet, 0, vec![]);
        self.fonts.set_obj = set.as_obj();
        set
    }
    fn face_obj(&mut self, vm: &mut Vm, i: usize) -> JsValue {
        if let Some(o) = self.fonts.faces[i].obj { return JsValue::from_obj(o); }
        let obj = self.alloc(vm, HostClass::FontFace, self.fonts.faces[i].id, vec![]);
        self.fonts.faces[i].obj = obj.as_obj();
        obj
    }
    fn member_objects(&mut self, vm: &mut Vm, ids: &[u64]) -> Vec<JsValue> {
        ids.iter().filter_map(|&id| self.fonts.index(id).map(|i| self.face_obj(vm, i))).collect()
    }
    fn face_index(&self, vm: &mut Vm, t: JsValue) -> JsResult<usize> {
        let id = self.receiver_id(vm, t, HostClass::FontFace)?;
        self.fonts.index(id).ok_or_else(|| vm.type_error("Unknown FontFace"))
    }
}
fn matching(faces: &[FontFaceRecord], families: &[String], weight: u16, italic: bool, text: &str) -> Vec<usize> {
    let mut matched = Vec::new();
    for family in families {
        let mut best = None;
        let start = matched.len();
        for (i, f) in faces.iter().enumerate().filter(|(_, f)| f.in_set && family.eq_ignore_ascii_case(&f.family_lower))
        {
            let w = weight.clamp(f.weight_min, f.weight_max);
            let priority = if w == weight {
                0
            } else if weight < 400 {
                if w < weight {
                    1
                } else {
                    2
                }
            } else if weight > 500 {
                if w > weight {
                    1
                } else {
                    2
                }
            } else if (weight..=500).contains(&w) {
                1
            } else if w < weight {
                2
            } else {
                3
            };
            let rank = (f.italic != italic, priority, w.abs_diff(weight));
            if best.is_none_or(|b| rank < b) {
                matched.truncate(start);
                best = Some(rank);
            }
            if best == Some(rank) && text.chars().any(|c| f.covers(c)) && !matched.contains(&i) {
                matched.push(i);
            }
        }
    }
    matched
}

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    (name == "FontFace").then_some(construct as NativeCallback)
}
fn descriptor(cx: &mut JsContext, obj: JsValue, key: &str, default: &str) -> JsResult<String> {
    let v = option(cx, obj, key)?;
    if v.is_undefined() {
        Ok(default.into())
    } else {
        Ok(cx.to_string(v)?.to_string())
    }
}
fn construct(cx:&mut JsContext,_:JsValue,a:&[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() || a.len() < 2 { return Err(cx.vm.type_error("Expected new FontFace(family, source)")); }
    let base = with_host(cx,|_,h| Ok(h.protos["FontFace"]))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target,base)?;
    cx.root(JsValue::from_obj(proto));
    let raw_family = cx.to_string(a[0])?;
    let family = css::parse_font_family_name(&raw_family);
    let d = arg(a,2);
    let weight = descriptor(cx,d,"weight","normal")?;
    let style = descriptor(cx,d,"style","normal")?;
    let ranges = descriptor(cx,d,"unicodeRange","U+0-10FFFF")?;
    let display = descriptor(cx,d,"display","auto")?;
    let stretch = descriptor(cx,d,"stretch","normal")?;
    let is_buffer = a[1].as_obj().is_some_and(|o| matches!(cx.vm.heap.obj(o).kind,
        ObjectKind::ArrayBuffer {..} | ObjectKind::TypedArray {..} | ObjectKind::DataView {..}));
    let srcs = if is_buffer { vec![] } else { css::parse_font_src_list(&css::tokenize(&cx.to_string(a[1])?)) };
    with_host(cx,|vm,h| {
        if h.fonts.faces.len() >= h.config.max_fonts_per_document {
            return Err(h.dom_exception(vm,"QuotaExceededError","Document font limit reached"));
        }
        let weight_range = css::parse_font_weight_range(&css::tokenize(&weight));
        let italics = css::parse_font_style_italic(&css::tokenize(&style));
        let unicode = css::parse_unicode_range_str(&ranges);
        let mode = css::FontDisplay::parse(&display);
        let valid = family.is_some() && weight_range.is_some() && italics.is_some() && mode.is_some() && unicode.is_some();
        let (weight_min,weight_max) = weight_range.unwrap_or((400,400));
        let mut source = candidates(&srcs,&h.page.base);
        let desc = ParsedFontFace { family:family.unwrap_or_default(),srcs,weight_min,weight_max, italic:italics.unwrap_or(false),
            display:mode.unwrap_or_default(),unicode_ranges:unicode.unwrap_or_default() };
        let status = if !valid { Error } else if is_buffer {
            let lim = FontLimits { max_input_bytes:h.config.max_font_bytes,max_output_bytes:h.config.max_font_bytes,..Default::default() };
            match vm.as_bytes_view(a[1]).and_then(|b| decode_webfont(b,&lim).ok()) {
                Some(bytes) => { source = FontFaceSource::Bytes(Arc::new(bytes)); Loaded }
                None => Error,
            }
        } else if desc.srcs.is_empty() { Error } else { Unloaded };
        let id = h.fresh_id();
        let obj = h.alloc_with_proto(vm,HostClass::FontFace,proto,id,vec![]);
        let mut f = FontFaceRecord::new(id,&desc,source);
        f.obj = obj.as_obj(); f.status = status;
        if status == Error { f.error = "SyntaxError"; }
        f.weight_str = weight; f.style_str = style; f.unicode_range_str = ranges; f.display_str = display; f.stretch = stretch;
        h.fonts.faces.push(f);
        Ok(obj)
    })
}
fn settle_face(cx:&mut JsContext,id:u64) -> JsResult<()> {
    let job = with_host(cx,|vm,h| {
        let Some(i) = h.fonts.index(id) else { return Ok(None) };
        let f = &mut h.fonts.faces[i];
        let Some(cap) = f.loaded_cap else { return Ok(None) };
        if f.loaded_settled || !matches!(f.status,Loaded|Error) { return Ok(None); }
        f.loaded_settled = true;
        let value = if f.status == Error { Err(h.dom_exception(vm,h.fonts.faces[i].error,"Font could not be loaded")) }
            else { Ok(h.face_obj(vm,i)) };
        Ok(Some((cap,value)))
    })?;
    if let Some((cap,result)) = job { cap.settle(cx,result)?; }
    Ok(())
}
fn face_loaded(cx:&mut JsContext,t:JsValue,start:bool) -> JsResult<JsValue> {
    let (id,cap) = with_host(cx,|vm,h| {
        let i = h.face_index(vm,t)?;
        if start { h.start_font(i); }
        Ok((h.fonts.faces[i].id,h.fonts.faces[i].loaded_cap))
    })?;
    let cap = match cap {
        Some(c) => c,
        None => {
            let c = Capability::new(cx)?;
            with_host(cx,|_,h| { let i = h.fonts.index(id).unwrap(); h.fonts.faces[i].loaded_cap = Some(c); Ok(()) })?;
            c
        }
    };
    settle_face(cx,id)?;
    Ok(JsValue::from_obj(cap.promise()))
}

fn sync_set(cx:&mut JsContext,t:JsValue) -> JsResult<()> {
    with_host(cx,|vm,h| { h.receiver_id(vm,t,HostClass::FontFaceSet)?; h.reconcile_dom(); h.sync_css_faces(); Ok(()) })
}
fn membership(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    sync_set(cx, t)?;
    with_host(cx, |vm, h| {
        if op == "clear" {
            for i in (0..h.fonts.faces.len()).rev() {
                if !h.fonts.faces[i].css_connected {
                    remove_member(h, i);
                }
            }
            h.fonts.update_loading();
            return Ok(JsValue::UNDEFINED);
        }
        let i = h.face_index(vm, arg(a, 0))?;
        let f = &h.fonts.faces[i];
        match op {
            "has" => Ok(JsValue::from_bool(f.in_set)),
            "delete" => {
                let remove = f.in_set && !f.css_connected;
                if remove {
                    remove_member(h, i);
                    h.fonts.update_loading();
                }
                Ok(JsValue::from_bool(remove))
            }
            _ => {
                if !f.in_set {
                    // New members go at the end of the set's iteration order.
                    let mut f = h.fonts.faces.remove(i);
                    f.in_set = true;
                    h.fonts.faces.push(f);
                    let i = h.fonts.faces.len() - 1;
                    h.publish_font(i, None);
                    h.dirty.style = true;
                    h.fonts.update_loading();
                }
                h.sync_font_order();
                Ok(t)
            }
        }
    })
}
fn remove_member(h: &mut WebHost, i: usize) {
    let f = &mut h.fonts.faces[i];
    f.in_set = false;
    if let Some(handle) = f.handle.take() {
        h.unpublish_font(handle);
    }
    h.sync_font_order();
}
fn query(cx:&mut JsContext,t:JsValue,a:&[JsValue],load:bool) -> JsResult<JsValue> {
    sync_set(cx,t)?;
    let cap = if load { Some(Capability::new(cx)?) } else { None };
    let input = cx.to_string(arg(a,0))?;
    let Some(font) = css::parse_css_font_shorthand(&input) else {
        let error = with_host(cx,|vm,h| Ok(h.dom_exception(vm,"SyntaxError","Invalid font shorthand")))?;
        return match cap { Some(c) => c.settle(cx,Err(error)), None => Err(error) };
    };
    let text = if arg(a,1).is_undefined() { " ".into() } else { cx.to_string(a[1])?.to_string() };
    let checked = with_host(cx,|_,h| {
        let matched = matching(&h.fonts.faces,&font.families,font.weight,font.italic,&text);
        if let Some(cap) = cap {
            let ids = matched.iter().map(|&i| h.fonts.faces[i].id).collect();
            for i in matched {
                h.fonts.faces[i].wait_caps.push(cap);
                h.start_font(i);
            }
            h.fonts.waits.push((cap,ids));
            h.fonts.pending = true;
            Ok(false)
        } else { Ok(matched.iter().all(|&i| h.fonts.faces[i].status == Loaded)) }
    })?;
    if let Some(cap) = cap {
        settle_waits(cx)?;
        Ok(JsValue::from_obj(cap.promise()))
    } else { Ok(JsValue::from_bool(checked)) }
}
fn settle_waits(cx:&mut JsContext) -> JsResult<()> {
    loop {
        let mark = cx.root_mark();
        let job = with_host(cx,|vm,h| {
            let fonts = &h.fonts;
            let position = fonts.waits.iter().position(|(_,ids)| {
                let mut pending = false;
                for id in ids {
                    let Some(i) = fonts.index(*id) else { return true };
                    match fonts.faces[i].status { Error => return true, Loaded => {}, _ => pending = true }
                }
                !pending
            });
            let Some(pos) = position else { return Ok(None) };
            let ids = &h.fonts.waits[pos].1;
            let errored = ids.iter().any(|id| h.fonts.index(*id).is_none_or(|i| h.fonts.faces[i].status == Error));
            let value = if errored { Err(h.dom_exception(vm,"NetworkError","Matching font failed")) } else {
                let ids = ids.clone();
                let objects = h.member_objects(vm,&ids);
                vm.temp_roots.extend_from_slice(&objects);
                Ok(JsValue::from_obj(vm.new_array(objects)))
            };
            if let Ok(v) | Err(JsException::Thrown(v)) = &value { vm.temp_roots.push(*v); }
            let (cap, _) = h.fonts.waits.remove(pos);
            for f in &mut h.fonts.faces { f.wait_caps.retain(|c| c.promise() != cap.promise()); }
            Ok(Some((cap,value)))
        })?;
        let Some((cap,result)) = job else { return Ok(()) };
        cap.root(cx);
        let settled = cap.settle(cx,result);
        cx.root_reset(mark);
        settled?;
    }
}
fn settle_ready(cx:&mut JsContext) -> JsResult<()> {
    let pair = with_host(cx,|vm,h| {
        if h.fonts.loading || h.fonts.ready_settled { return Ok(None); }
        let Some(cap) = h.fonts.ready_cap else { return Ok(None) };
        h.fonts.ready_settled = true;
        Ok(Some((cap,h.font_set(vm))))
    })?;
    if let Some((cap,set)) = pair { cap.settle(cx,Ok(set))?; }
    Ok(())
}
fn ready(cx:&mut JsContext,t:JsValue,_:&[JsValue]) -> JsResult<JsValue> {
    sync_set(cx,t)?;
    let cap = with_host(cx,|_,h| { h.update_animated_styles(); Ok(h.fonts.ready_cap) })?;
    let cap = match cap {
        Some(c) => c,
        None => {
            let c = Capability::new(cx)?;
            with_host(cx,|_,h| { h.fonts.ready_cap = Some(c); Ok(()) })?;
            c
        }
    };
    settle_ready(cx)?;
    Ok(JsValue::from_obj(cap.promise()))
}
fn members(cx:&mut JsContext,t:JsValue) -> JsResult<Vec<JsValue>> {
    sync_set(cx,t)?;
    let faces = with_host(cx,|vm,h| {
        let ids = h.fonts.faces.iter().filter(|f| f.in_set).map(|f| f.id).collect::<Vec<_>>();
        Ok(h.member_objects(vm,&ids))
    })?;
    for &f in &faces { cx.root(f); }
    Ok(faces)
}
fn iterator(cx:&mut JsContext,t:JsValue,entries:bool) -> JsResult<JsValue> {
    let faces = members(cx,t)?;
    with_host(cx,|vm,h| {
        let pairs = faces.into_iter().map(|f| {
            let v = if entries {
                let pair = JsValue::from_obj(vm.new_array(vec![f,f]));
                vm.temp_roots.push(pair);
                pair
            } else { f };
            (String::new(),v)
        }).collect();
        Ok(new_pair_iterator(vm,h,pairs,PairKind::Values))
    })
}
fn for_each(cx:&mut JsContext,t:JsValue,a:&[JsValue]) -> JsResult<JsValue> {
    let cb = arg(a,0);
    if !cx.vm.is_callable(cb) { return Err(cx.vm.type_error("Expected a callable")); }
    for f in members(cx,t)? { cx.call(cb,arg(a,1),&[f,f,t])?; }
    Ok(JsValue::UNDEFINED)
}
fn handler(cx:&mut JsContext,t:JsValue,kind:&str,value:Option<JsValue>) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        h.receiver_id(vm,t,HostClass::FontFaceSet)?;
        let serial = h.fresh_id();
        let ls = &mut h.fonts.listeners;
        let old = ls.iter().position(|l| l.handler && l.kind == kind);
        if let Some(v) = value {
            if let Some(callback) = v.as_obj().filter(|_| vm.is_callable(v)) {
                if let Some(i) = old { ls[i].callback = callback; }
                else { ls.push(FontListener { id:serial,kind:kind.into(),callback,capture:false,once:false,passive:false,handler:true }); }
            } else if let Some(i) = old { ls.remove(i); }
            Ok(JsValue::UNDEFINED)
        } else { Ok(old.map_or(JsValue::NULL,|i| JsValue::from_obj(ls[i].callback))) }
    })
}
fn listen(cx:&mut JsContext,t:JsValue,a:&[JsValue],add:bool) -> JsResult<JsValue> {
    let kind = cx.to_string(arg(a,0))?.to_string();
    let cb = arg(a,1);
    let opt = arg(a,2);
    let mut flag = |name| -> JsResult<bool> {
        if !opt.is_object() { return Ok(name == "capture" && cx.vm.truthy(opt)); }
        let v = prop(cx,opt,name)?;
        Ok(cx.vm.truthy(v))
    };
    let (capture,once,passive) = (flag("capture")?,add && flag("once")?,add && flag("passive")?);
    let signal = if add { crate::fetch_js::parse_signal_opt(cx,opt)? } else { None };
    with_host(cx,|vm,h| {
        h.receiver_id(vm,t,HostClass::FontFaceSet)?;
        let Some(callback) = cb.as_obj().filter(|_| vm.is_callable(cb)) else { return Ok(JsValue::UNDEFINED) };
        let old = h.fonts.listeners.iter().position(|l| !l.handler && l.kind == kind && l.capture == capture && l.callback == callback);
        if let Some(i) = old {
            if !add { h.fonts.listeners.remove(i); }
        } else if add {
            let id = h.fresh_id();
            if signal.is_none_or(|s| crate::fetch_js::attach_abort_hook(h,s,crate::fetch_js::AbortHook::RemoveFontListener(id))) {
                h.fonts.listeners.push(FontListener { id,kind,callback,capture,once,passive,handler:false });
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}
pub fn remove_listener(h:&mut WebHost,id:u64) { h.fonts.listeners.retain(|l| l.id != id); }

fn dispatch(cx:&mut JsContext,t:JsValue,event:JsValue) -> JsResult<JsValue> {
    cx.root(t); cx.root(event);
    let (eid,ids) = with_host(cx,|vm,h| {
        h.receiver_id(vm,t,HostClass::FontFaceSet)?;
        let eid = h.receiver_id(vm,event,HostClass::Event)?;
        let e = h.live_events.get_mut(&eid).unwrap();
        if e.dispatching { return Err(h.dom_exception(vm,"InvalidStateError","Event already dispatched")); }
        e.dispatching = true; e.target = t; e.current = t; e.event.phase = makepad_web_dom::EventPhase::AtTarget;
        h.event_dispatch_depth += 1;
        let ids = [true,false].into_iter().flat_map(|capture| h.fonts.listeners.iter().filter(move |l| l.capture == capture))
            .filter(|l| l.kind == e.event.event_type).map(|l| l.id).collect::<Vec<_>>();
        Ok((eid,ids))
    })?;
    let result = (|| {
        for id in ids {
            let cb = with_host(cx,|_,h| {
                let e = h.live_events.get_mut(&eid).unwrap();
                if e.stop_immediate { return Ok(None); }
                let ls = &mut h.fonts.listeners;
                let Some(i) = ls.iter().position(|l| l.id == id) else { return Ok(None) };
                let cb = ls[i].callback;
                e.in_passive = ls[i].passive;
                if ls[i].once { ls.remove(i); }
                Ok(Some(cb))
            })?;
            if let Some(cb) = cb {
                match cx.call(JsValue::from_obj(cb),t,&[event]) {
                    Err(JsException::Thrown(v)) => { cx.root(v); report_throw(cx,v)?; }
                    other => { other?; }
                }
            }
        }
        Ok(())
    })();
    let allowed = with_host(cx,|_,h| {
        h.event_dispatch_depth -= 1;
        let e = h.live_events.get_mut(&eid).unwrap();
        e.finish_dispatch();
        Ok(JsValue::from_bool(!e.event.default_prevented()))
    })?;
    result.map(|()| allowed)
}
pub(crate) fn install(vm:&mut Vm,h:&mut WebHost) {
    accessor(vm,h.protos["Document"],"fonts",Some(|cx,t,_| with_host(cx,|vm,h| {
        let n = h.node(vm,t,HostClass::Node)?;
        if !h.page.dom.node(n).is_some_and(|node| node.is_document()) { return Err(vm.type_error("Incompatible DOM receiver")); }
        h.reconcile_dom(); h.sync_css_faces();
        Ok(h.font_set(vm))
    })),None);
    let face = h.protos["FontFace"];
    macro_rules! descriptor {
        ($name:literal,$field:ident) => {
            accessor(vm,face,$name,Some(|cx,t,_| with_host(cx,|vm,h| {
                let i = h.face_index(vm,t)?;
                Ok(vm.new_string(&h.fonts.faces[i].$field))
            })),None)
        };
    }
    descriptor!("family",family); descriptor!("weight",weight_str); descriptor!("style",style_str);
    descriptor!("stretch",stretch); descriptor!("unicodeRange",unicode_range_str); descriptor!("display",display_str);
    accessor(vm,face,"status",Some(|cx,t,_| with_host(cx,|vm,h| {
        let i = h.face_index(vm,t)?;
        Ok(vm.new_string(h.fonts.faces[i].status.name()))
    })),None);
    accessor(vm,face,"loaded",Some(|cx,t,_| face_loaded(cx,t,false)),None);
    method(vm,face,"load",0,|cx,t,_| face_loaded(cx,t,true));
    let set = h.protos["FontFaceSet"];
    accessor(vm,set,"size",Some(|cx,t,_| {
        sync_set(cx,t)?;
        with_host(cx,|_,h| Ok(JsValue::number(h.fonts.faces.iter().filter(|f| f.in_set).count() as f64)))
    }),None);
    accessor(vm,set,"status",Some(|cx,t,_| {
        sync_set(cx,t)?;
        with_host(cx,|vm,h| Ok(vm.new_string(if h.fonts.loading {"loading"} else {"loaded"})))
    }),None);
    accessor(vm,set,"ready",Some(ready),None);
    method(vm,set,"add",1,|cx,t,a| membership(cx,t,a,"add"));
    method(vm,set,"delete",1,|cx,t,a| membership(cx,t,a,"delete"));
    method(vm,set,"has",1,|cx,t,a| membership(cx,t,a,"has"));
    method(vm,set,"clear",0,|cx,t,a| membership(cx,t,a,"clear"));
    method(vm,set,"check",1,|cx,t,a| query(cx,t,a,false));
    method(vm,set,"load",1,|cx,t,a| query(cx,t,a,true));
    method(vm,set,"entries",0,|cx,t,_| iterator(cx,t,true));
    method(vm,set,"values",0,|cx,t,_| iterator(cx,t,false));
    let values = own(vm,set,"values");
    vm.define_value(set,Atom::SYM_ITERATOR,values,PropFlags::HIDDEN);
    let keys = vm.atoms.intern("keys");
    vm.define_value(set,keys,values,PropFlags::HIDDEN);
    method(vm,set,"forEach",1,for_each);
    method(vm,set,"addEventListener",2,|cx,t,a| listen(cx,t,a,true));
    method(vm,set,"removeEventListener",2,|cx,t,a| listen(cx,t,a,false));
    method(vm,set,"dispatchEvent",1,|cx,t,a| dispatch(cx,t,arg(a,0)));
    macro_rules! on {
        ($kind:literal) => { accessor(vm,set,concat!("on",$kind),
            Some(|cx,t,_| handler(cx,t,$kind,None)),Some(|cx,t,a| handler(cx,t,$kind,Some(arg(a,0))))) };
    }
    on!("loading"); on!("loadingdone"); on!("loadingerror");
}
fn notify(cx: &mut JsContext, ids: &[u64], notices: VecDeque<&'static str>) -> JsResult<()> {
    with_host(cx,|vm,h| {
        for &id in ids {
            if let Some(i) = h.fonts.index(id) {
                if let Some(obj) = h.fonts.faces[i].obj { vm.temp_roots.push(JsValue::from_obj(obj)); }
            }
        }
        Ok(())
    })?;
    for &id in ids { settle_face(cx,id)?; }
    settle_waits(cx)?;
    settle_ready(cx)?;
    for kind in notices {
        let pair = with_host(cx,|vm,h| {
            let Some(obj) = h.fonts.set_obj else { return Ok(None) };
            if !h.fonts.listeners.iter().any(|l| l.kind == kind) { return Ok(None); }
            Ok(Some((JsValue::from_obj(obj), h.new_event(vm,"Event",LiveEvent::new(kind,false,false,JsValue::UNDEFINED)).1)))
        })?;
        if let Some((set,event)) = pair { dispatch(cx,set,event)?; }
    }
    Ok(())
}

impl PageSession {
    pub(crate) fn font_arrived(&mut self,face_id:u64,result:Result<DecodedPayload,String>,events:&mut Events) {
        let Some(i) = self.host.fonts.index(face_id) else { return };
        let f = &mut self.host.fonts.faces[i];
        if !std::mem::take(&mut f.fetch_active) { return; }
        match result {
            Ok(DecodedPayload::Font {sfnt_bytes}) => {
                let key = f.candidate().map(Url::to_string);
                let bytes = Arc::new(sfnt_bytes);
                f.source = FontFaceSource::Bytes(bytes.clone());
                f.status = Loaded;
                if let Some(key) = key { self.host.fonts.cache(key,bytes,self.config.max_fonts_per_document); }
                let handle = FontHandle(self.handle());
                self.host.publish_font(i,Some(handle));
                self.stats.fonts_loaded += 1;
                self.invalidate_fonts();
            }
            _ => {
                if let FontFaceSource::Urls { next_idx,.. } = &mut f.source { *next_idx += 1; }
                self.host.try_candidate(i);
            }
        }
        self.host.fonts.pending = true;
        self.host.fonts.update_loading();
        self.deliver_font_updates(events);
        self.host.fonts.faces.retain(|f| f.in_set || f.fetch_active || f.obj.is_some() || !f.wait_caps.is_empty());
    }
    pub(crate) fn deliver_font_updates(&mut self,events:&mut Events) {
        if !std::mem::take(&mut self.host.fonts.pending) { return; }
        if self.js.is_none() { self.host.fonts.notices.clear(); return; }
        let ids:Vec<_> = self.host.fonts.faces.iter().filter(|f| f.loaded_cap.is_some() && !f.loaded_settled &&
            matches!(f.status,Loaded|Error)).map(|f| f.id).collect();
        let notices = std::mem::take(&mut self.host.fonts.notices);
        self.set_fuel(self.config.turn_ops_budget);
        let result = self.js.as_mut().unwrap().with_context(Some(&mut self.host),|cx| {
            let mark = cx.root_mark();
            let result = notify(cx, &ids, notices);
            cx.root_reset(mark);
            result
        });
        self.record_ops();
        if let Err(e) = result { self.report_error(e); }
        self.microtasks(events);
    }
    pub(crate) fn cancel_font_loads(&mut self,events:&mut Events) {
        for f in &mut self.host.fonts.faces {
            if f.fetch_active { f.fetch_active = false; f.status = Error; f.error = "AbortError"; self.host.fonts.pending = true; }
        }
        self.host.fonts.update_loading();
        self.deliver_font_updates(events);
    }
}
