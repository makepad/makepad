#![forbid(unsafe_code)]
//! Font loading: candidate selection, CSS `@font-face` sync, publication and worker arrivals.
use super::*;

/// The URL sources of a `src` list against `base`, each with its request modifiers (CSS
/// Values 5 §4.5.4) and, when an external sheet names it, that sheet as its referrer.
pub(super) fn candidates(requests: &[css::FontSrcRequest], base: &Url, referrers: &HashMap<String, Url>) -> FontFaceSource {
    let urls = requests
        .iter()
        .filter_map(|r| {
            let FontSrc::Url { url, .. } = &r.src else { return None };
            let url = Url::parse_with_base(url, base).ok()?;
            let referrer = referrers.get(&url.to_string()).cloned();
            Some((url, ResourceFetchOverride::from_spec(r.request.as_ref(), referrer)))
        })
        .collect();
    FontFaceSource::Urls { candidates: urls, next_idx: 0 }
}

/// The `src` requests of an `@font-face` rule: its last `src` that names a source.
fn src_requests(rule: &css::FontFaceRule) -> Vec<css::FontSrcRequest> {
    rule.declarations.iter().rev().filter(|d| d.name == "src")
        .map(|d| css::parse_font_src_requests(&d.value)).find(|r| !r.is_empty()).unwrap_or_default()
}

/// The `src` requests of each `@font-face` rule [`crate::tree_build::Sheets::font_faces`]
/// lists, in the same order (that walk keeps only the parsed descriptors), with the rule's
/// cascade-layer rank: per nesting level the layer's place among its siblings in order of
/// first appearance, then `u32::MAX` for the level's own rules. Unlayered rules rank
/// `[u32::MAX]`, above every layer (Cascade 5 §6.4).
fn css_font_requests(sheets: &crate::tree_build::Sheets, vp: &ViewportCtx) -> Vec<(Vec<css::FontSrcRequest>, Vec<u32>, css::FontFaceRule)> {
    use css::parser::CssRule;
    #[derive(Default)]
    struct Walk { out: Vec<(Vec<css::FontSrcRequest>, Vec<u32>, css::FontFaceRule)>, layers: HashMap<(Vec<u32>, String), u32>, anonymous: u32 }
    impl Walk {
        /// The rank prefix of layer `name` under `parent` (whose prefix excludes its `MAX`).
        fn layer(&mut self, parent: &[u32], name: &[String]) -> Vec<u32> {
            let mut path = parent.to_vec();
            let names: Vec<String> = if name.is_empty() {
                self.anonymous += 1;
                vec![format!("\u{0}{}", self.anonymous)]
            } else { name.to_vec() };
            for segment in names {
                let siblings = self.layers.keys().filter(|(p, _)| *p == path).count() as u32;
                let index = *self.layers.entry((path.clone(), segment)).or_insert(siblings);
                path.push(index);
            }
            path
        }
        fn rules(&mut self, list: &[CssRule], vp: &ViewportCtx, layer: &[u32]) {
            for rule in list {
                match rule {
                    CssRule::Media(m) if m.query.matches(vp) => self.rules(&m.rules, vp, layer),
                    CssRule::Supports(s) if s.supported => self.rules(&s.rules, vp, layer),
                    CssRule::LayerStatement(l) => for name in &l.names { self.layer(layer, name); },
                    CssRule::LayerBlock(l) => {
                        let inner = self.layer(layer, &l.name);
                        self.rules(&l.rules, vp, &inner);
                    }
                    CssRule::FontFace(f) if css::parse_font_face_rule(f).is_some() => {
                        let rank = layer.iter().copied().chain([u32::MAX]).collect();
                        self.out.push((src_requests(f), rank, f.clone()));
                    }
                    _ => {}
                }
            }
        }
        fn visit(&mut self, sheets: &crate::tree_build::Sheets, i: usize, vp: &ViewportCtx) {
            let slot = &sheets.slots[i];
            if slot.media.as_ref().is_some_and(|q| !q.matches(vp)) { return; }
            for &child in &slot.imports { self.visit(sheets, child, vp); }
            if let Some(sheet) = &slot.sheet { self.rules(&sheet.rules, vp, &[]); }
        }
    }
    let mut walk = Walk::default();
    for &root in &sheets.roots { walk.visit(sheets, root, vp); }
    walk.out
}

/// Of the `@font-face` rules with equal descriptors, the one that wins the cascade: the
/// highest layer rank, then the last in order (CSS Fonts 4 §4.1 with Cascade 5 §6.4).
/// `true` marks a face another one overrides.
fn overridden_faces(faces: &[css::ParsedFontFace], ranks: &[Vec<u32>]) -> Vec<bool> {
    let same = |a: &css::ParsedFontFace, b: &css::ParsedFontFace| a.family.eq_ignore_ascii_case(&b.family)
        && (a.weight_min, a.weight_max, a.italic) == (b.weight_min, b.weight_max, b.italic) && a.unicode_ranges == b.unicode_ranges;
    (0..faces.len()).map(|i| (0..faces.len()).any(|j| j != i && same(&faces[i], &faces[j])
        && (ranks[j] > ranks[i] || (ranks[j] == ranks[i] && j > i)))).collect()
}

/// A CSS string token for `text`.
fn css_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The font cache entry of a request: a response fetched with other credentials, referrer
/// or integrity metadata never stands in for it.
pub(super) fn font_cache_key(url: &Url, request: &ResourceFetchOverride) -> String {
    format!("{url}\u{0}{}", request.cache_key())
}

impl WebHost {
    pub(crate) fn sync_font_unit_table(&mut self) -> bool {
        let table = if self.page.traits.font_units { self.fonts.unit_table() } else { Default::default() };
        let mut changed = self.engine.set_font_unit_table(table.clone());
        for engine in self.shadow.shadow_engines.values_mut() {
            changed |= engine.set_font_unit_table(table.clone());
        }
        changed
    }

    fn emit_font_op(&mut self, op: ResourceOp) {
        self.fonts.mirror(&op);
        self.events_out.push(RuntimeEvent::Resource(op));
    }

    pub(super) fn sync_font_order(&mut self) {
        let members = self.fonts.faces.iter().filter(|f| f.in_set).filter_map(|f| f.handle);
        if members.clone().eq(self.fonts.last_font_order.iter().copied()) { return; }
        let handles: Vec<_> = members.collect();
        self.fonts.last_font_order.clone_from(&handles);
        if self.sync_font_unit_table() {
            self.dirty.style |= self.page.traits.font_units;
        }
        self.emit_font_op(ResourceOp::SetFontOrder { handles });
        self.text_cache = Default::default();
        self.dirty.layout = true;
    }

    pub(crate) fn sync_css_faces(&mut self) {
        let vp = self.media_ctx();
        if self.fonts.css_viewport == Some(vp) { return; }
        self.fonts.css_viewport = Some(vp);
        let mut existing = std::mem::take(&mut self.fonts.faces);
        let js_members = existing.iter().filter(|f| !f.css_connected && f.in_set).count();
        let limit = self.config.max_fonts_per_document.saturating_sub(js_members);
        let (requests, ranks): (Vec<_>, Vec<_>) = css_font_requests(&self.page.sheets, &vp).into_iter().map(|(r, k, _)| (r, k)).unzip();
        let faces = self.page.sheets.font_faces(&vp);
        let parsed: Vec<_> = faces.iter().map(|(f, _)| f.clone()).collect();
        let overridden = if ranks.len() == faces.len() { overridden_faces(&parsed, &ranks) } else { vec![false; faces.len()] };
        let winners = faces.into_iter().zip(requests).zip(overridden).filter(|(_, lost)| !lost).map(|(pair, _)| pair);
        for (key, requests) in winners.take(limit) {
            // A face is the same face only with the same request modifiers on its candidates:
            // another `integrity()` or credentials mode never keeps the bytes loaded before.
            let mods: Vec<String> = requests.iter()
                .map(|r| ResourceFetchOverride::from_spec(r.request.as_ref(), None).cache_key()).collect();
            let base_key = format!("{}\u{0}{}", key.1, mods.join("\u{1}"));
            let face = if let Some(pos) = existing
                .iter()
                .position(|f| f.css_key.as_ref().is_some_and(|(desc, base)| *desc == key.0 && *base == base_key))
            {
                existing.remove(pos)
            } else {
                let source = candidates(&requests, &key.1, &self.page.sheet_url_referrers);
                let mut f = FontFaceRecord::new(self.fresh_id(), &key.0, source);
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
        for handle in removed { self.emit_font_op(ResourceOp::RemoveFont { handle }); }
        self.fonts.update_loading();
        self.sync_font_order();
    }
    /// `@font-face` rules the style engine takes after the sheets' own, as its font matching
    /// reads only rules and keeps the last of equal faces: the winner of each group of equal
    /// faces (layers may rank an earlier one higher), and each loaded script-made `FontFace`
    /// in the document's set (CSS Font Loading 3 §2.4: it matches like an `@font-face` rule).
    pub(crate) fn font_face_sheet(&self) -> Option<css::Stylesheet> {
        let walked = css_font_requests(&self.page.sheets, &self.media_ctx());
        let parsed: Vec<_> = walked.iter().map(|(_, _, rule)| css::parse_font_face_rule(rule)).collect();
        let mut rules = Vec::new();
        if parsed.iter().all(Option::is_some) {
            let parsed: Vec<_> = parsed.into_iter().flatten().collect();
            let ranks: Vec<_> = walked.iter().map(|(_, rank, _)| rank.clone()).collect();
            let overridden = overridden_faces(&parsed, &ranks);
            let grouped = |i: usize| (0..parsed.len()).any(|j| j != i && parsed[j].family.eq_ignore_ascii_case(&parsed[i].family));
            for (i, (_, _, rule)) in walked.iter().enumerate() {
                if !overridden[i] && grouped(i) {
                    rules.push(css::parser::CssRule::FontFace(rule.clone()));
                }
            }
        }
        let mut css_text = String::new();
        for f in self.fonts.faces.iter().filter(|f| !f.css_connected && f.in_set && f.status == Loaded) {
            let Some(url) = &f.loaded_url else { continue };
            css_text.push_str(&format!("@font-face{{font-family:{};src:url({});font-weight:{};font-style:{}}}",
                css_string(&f.family), css_string(&url.to_string()), f.weight_str, f.style_str));
        }
        rules.extend(css::parse_stylesheet(&css_text).rules);
        (!rules.is_empty()).then(|| css::Stylesheet { rules, ..Default::default() })
    }
    pub(super) fn unpublish_font(&mut self, handle: FontHandle) {
        self.dirty.engine = true;
        self.emit_font_op(ResourceOp::RemoveFont { handle });
        self.sync_font_order();
    }
    pub(super) fn publish_font(&mut self, i: usize, handle: Option<FontHandle>) {
        let f = &mut self.fonts.faces[i];
        if !f.in_set || f.handle.is_some() || f.status != Loaded { return; }
        let FontFaceSource::Bytes(bytes) = &f.source else { return };
        // Network, URL-cache and script-supplied bytes all enter the document set here.
        f.unit_metrics = crate::font_unit_metrics::face_unit_metrics(bytes);
        let handle = handle.unwrap_or(FontHandle((1u64 << 63) | f.id));
        f.handle = Some(handle);
        self.dirty.engine |= !f.css_connected;
        let op = ResourceOp::PutFont {
            handle,
            family: f.family.clone(),
            weight_min: f.weight_min,
            weight_max: f.weight_max,
            italic: f.italic,
            unicode_ranges: f.unicode_ranges.clone(),
            sfnt_bytes: bytes.clone(),
        };
        self.emit_font_op(op);
        self.sync_font_order();
    }
    pub(super) fn start_font(&mut self, i: usize) {
        let f = &mut self.fonts.faces[i];
        if f.status != Unloaded { return; }
        f.status = Loading;
        self.fonts.update_loading();
        self.try_candidate(i);
    }
    pub(super) fn try_candidate(&mut self, i: usize) {
        let f = &mut self.fonts.faces[i];
        if let Some((url, request)) = f.candidate_request().map(|(u, r)| (u.clone(), r.clone())) {
            let Some(bytes) = self.fonts.url_cache.get(&font_cache_key(&url, &request)) else {
                f.fetch_active = true;
                self.worker.set_override(ResourceOverrideKey::Font(f.id), request);
                self.actions.push(HostAction::Resource(ResourceKind::Font { face_id: f.id }, url));
                return;
            };
            f.source = FontFaceSource::Bytes(bytes.clone());
            f.loaded_url = Some(url);
            f.status = Loaded;
            self.publish_font(i, None);
        } else {
            f.status = Error;
            self.fonts.had_error |= f.in_set;
        }
        self.fonts.pending = true;
        self.fonts.update_loading();
    }
    pub(crate) fn sync_document_fonts_if_unloaded(&mut self) {
        if self.fonts.faces.iter().any(|f| f.in_set && f.status == Unloaded) {
            self.sync_document_fonts();
        }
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
            if self.page.traits.font_units { note(s, "0水x"); }
            for child in self.page.dom.children(node) {
                if let Some(makepad_web_dom::NodeData::Text(t)) = self.page.dom.node(child).map(|n| &n.data) {
                    note(s, t);
                }
            }
        }
        for s in self.styles.before.values().chain(self.styles.after.values()) {
            if let css::Content::Text(t) = &s.box_style.content { note(s, t); }
        }
        if self.page.traits.font_units {
            for s in self.styles.before.values().chain(self.styles.after.values()).chain(self.styles.marker.values()) {
                if s.box_style.display != css::Display::None && s.inherited.visibility == css::Visibility::Visible {
                    note(s, "0水x");
                }
            }
        }
        for i in 0..self.fonts.faces.len() {
            if needed.contains(&i) {
                self.start_font(i);
            }
        }
    }
    pub(super) fn font_set(&mut self, vm: &mut Vm) -> JsValue {
        if let Some(o) = self.fonts.set_obj { return JsValue::from_obj(o); }
        let set = self.alloc(vm, HostClass::FontFaceSet, 0, vec![]);
        self.fonts.set_obj = set.as_obj();
        set
    }
    pub(super) fn face_obj(&mut self, vm: &mut Vm, i: usize) -> JsValue {
        if let Some(o) = self.fonts.faces[i].obj { return JsValue::from_obj(o); }
        let obj = self.alloc(vm, HostClass::FontFace, self.fonts.faces[i].id, vec![]);
        self.fonts.faces[i].obj = obj.as_obj();
        obj
    }
    pub(super) fn member_objects(&mut self, vm: &mut Vm, ids: &[u64]) -> Vec<JsValue> {
        ids.iter().filter_map(|&id| self.fonts.index(id).map(|i| self.face_obj(vm, i))).collect()
    }
    pub(super) fn face_index(&self, vm: &mut Vm, t: JsValue) -> JsResult<usize> {
        let id = self.receiver_id(vm, t, HostClass::FontFace)?;
        self.fonts.index(id).ok_or_else(|| vm.type_error("Unknown FontFace"))
    }
}

impl PageSession {
    pub(crate) fn font_arrived(&mut self,face_id:u64,result:Result<DecodedPayload,String>,events:&mut Events) {
        let Some(i) = self.host.fonts.index(face_id) else { return };
        let f = &mut self.host.fonts.faces[i];
        if !std::mem::take(&mut f.fetch_active) { return; }
        match result {
            Ok(DecodedPayload::Font {sfnt_bytes}) => {
                let key = f.candidate_request().map(|(url, request)| font_cache_key(url, request));
                f.loaded_url = f.candidate_request().map(|(url, _)| url.clone());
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
