#![forbid(unsafe_code)]
//! Font loading: candidate selection, CSS `@font-face` sync, publication and worker arrivals.
use super::*;
use makepad_web_dom::NodeId;

enum FontScope<'a> {
    Document,
    Restyled(&'a [NodeId]),
    TextUnder(&'a [NodeId]),
}

/// A `src` list in authored order. Each URL resolves against `base` with its request modifiers (CSS
/// Values 5 §4.5.4) and, when an external sheet names it, that sheet as its referrer.
pub(super) fn candidates(requests: &[css::FontSrcRequest], base: &Url, referrers: &crate::page::UrlReferrers) -> FontFaceSource {
    let candidates = requests
        .iter()
        .filter_map(|r| {
            let url = match &r.src {
                FontSrc::Local(local) => return Some(FontCandidate::Local(local.to_lowercase())),
                FontSrc::Url { url, .. } => url,
            };
            let url = Url::parse_with_base(url, base).ok()?;
            let referrer = referrers.get(&url.to_string()).cloned();
            Some(FontCandidate::Url(url, ResourceFetchOverride::from_spec(r.request.as_ref(), referrer)))
        })
        .collect();
    FontFaceSource::Candidates { candidates, next_idx: 0 }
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
                    CssRule::Container(c) => self.rules(&c.rules, vp, layer),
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
    let mut winners = HashMap::new();
    let mut overridden = vec![false; faces.len()];
    for (i, face) in faces.iter().enumerate() {
        let key = (face.family.to_ascii_lowercase(), face.weight_min, face.weight_max, face.italic, &face.unicode_ranges);
        winners.entry(key).and_modify(|winner: &mut usize| {
            let loser = if ranks[i] >= ranks[*winner] { std::mem::replace(winner, i) } else { i };
            overridden[loser] = true;
        }).or_insert(i);
    }
    overridden
}

/// A CSS string token for `text`.
pub(super) fn css_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The font cache entry of a request: a response fetched with other credentials, referrer
/// or integrity metadata never stands in for it.
pub(super) fn font_cache_key(url: &Url, request: &ResourceFetchOverride) -> String {
    format!("{url}\u{0}{}", request.cache_key())
}

#[derive(Debug, PartialEq)]
enum DisplayPeriod {
    BlockUntil(f64),
    Swap,
    Failed,
}

impl FontFaceRecord {
    /// Whether its own fetch of the request `key` is in flight.
    fn fetches(&self, key: &str) -> bool {
        self.fetch_active && !self.rides && self.candidate_request().is_some_and(|(url, request)| font_cache_key(url, request) == key)
    }

    fn loaded(&mut self, now: f64) {
        self.status = Loaded;
        self.expired = self.display_period(now) == DisplayPeriod::Failed;
    }

    /// CSS Fonts 4 §3.2. Prefer immediate fallback for the UA-defined auto policy.
    fn display_period(&self, now: f64) -> DisplayPeriod {
        let Some(start) = self.display_start else { return DisplayPeriod::Swap };
        let (block, swap) = match css::FontDisplay::parse(&self.display_str).unwrap_or_default() {
            css::FontDisplay::Block => (3000.0, f64::INFINITY),
            css::FontDisplay::Fallback => (100.0, 3000.0),
            css::FontDisplay::Optional => (100.0, 0.0),
            css::FontDisplay::Auto | css::FontDisplay::Swap => (0.0, f64::INFINITY),
        };
        let deadline = start + block;
        if now < deadline { DisplayPeriod::BlockUntil(deadline) }
        else if now < deadline + swap { DisplayPeriod::Swap }
        else { DisplayPeriod::Failed }
    }
}

impl WebHost {
    fn sync_font_blocks(&mut self, now: f64) {
        let mut blocked = HashSet::new();
        let mut deadline = None::<f64>;
        for f in self.fonts.faces.iter().filter(|f| f.in_set && f.status == Loading) {
            if let DisplayPeriod::BlockUntil(until) = f.display_period(now) {
                deadline = Some(deadline.map_or(until, |d| d.min(until)));
                blocked.insert(f.family_lower.clone());
            }
        }
        self.fonts.display_deadline = deadline;
        if self.page.pictures.font_blocks != blocked {
            self.page.pictures.font_blocks = blocked;
            self.dirty.layout = true;
        }
    }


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
        // A shadow tree's faces are in its engine: build those first, leaving the engines marked
        // for the style update that applies them.
        if self.shadow.engines_dirty {
            self.rebuild_shadow_engines();
            self.shadow.engines_dirty = true;
        }
        let vp = self.media_ctx();
        if self.fonts.css_viewport == Some(vp) { return; }
        self.fonts.css_viewport = Some(vp);
        // Keep script-created faces in document order and reuse duplicate CSS
        // faces in source order without repeatedly removing from a long vector.
        let mut by_key = HashMap::new();
        let mut existing: Vec<_> = self.fonts.faces.drain(..).enumerate().map(|(i, mut f)| {
            if let Some(key) = f.css_key.take() {
                by_key.entry(key).or_insert_with(VecDeque::new).push_back(i);
            }
            Some(f)
        }).collect();
        let walked = css_font_requests(&self.page.sheets, &vp);
        let ranks: Vec<_> = walked.iter().map(|(_, rank, _)| rank.clone()).collect();
        let faces = self.page.sheets.font_faces(&vp);
        let parsed: Vec<_> = faces.iter().map(|(f, _)| f.clone()).collect();
        let overridden = if ranks.len() == faces.len() { overridden_faces(&parsed, &ranks) } else { vec![false; faces.len()] };
        let winners = faces.into_iter().zip(walked).zip(overridden).filter(|(_, lost)| !lost)
            .map(|((key, (requests, _, rule)), _)| (key, requests, rule));
        let mut roots: Vec<_> = self.shadow.shadow_engines.iter().filter(|(_, e)| !e.font_faces().is_empty()).collect();
        roots.sort_unstable_by_key(|&(root, _)| root.0.get());
        let base = &self.page.base;
        let scoped: Vec<_> = roots.iter().flat_map(|(_, e)| e.font_faces())
            .filter_map(|rule| Some(((css::parse_font_face_rule(rule)?, base.clone()), src_requests(rule), rule.clone())))
            .collect();
        for (key, requests, rule) in winners.chain(scoped) {
            let extra = Extra::from_rule(&rule);
            // A face is the same face only with the same request modifiers on its candidates:
            // another `integrity()` or credentials mode never keeps the bytes loaded before.
            let mods: Vec<String> = requests.iter()
                .map(|r| ResourceFetchOverride::from_spec(r.request.as_ref(), None).cache_key()).collect();
            let base_key = format!("{}\u{0}{}\u{0}{}", key.1, mods.join("\u{1}"), extra.key());
            let css_key = (key.0, base_key);
            let mut face = if let Some(pos) = by_key.get_mut(&css_key).and_then(VecDeque::pop_front) {
                let mut f = existing[pos].take().unwrap();
                // The sheet that names it now is the referrer of a load still to come.
                if f.status == Unloaded && !f.fetch_active { f.source = candidates(&requests, &key.1, &self.page.sheet_url_referrers); }
                f
            } else {
                let source = candidates(&requests, &key.1, &self.page.sheet_url_referrers);
                let mut f = FontFaceRecord::new(self.fresh_id(), &css_key.0, source);
                f.css_connected = true;
                f.extra = extra;
                f.in_set = true;
                f
            };
            face.css_key = Some(css_key);
            self.fonts.faces.push(face);
        }
        let mut removed = Vec::new();
        for mut f in existing.into_iter().flatten() {
            if f.css_connected {
                removed.extend(f.handle.take());
                f.css_connected = false;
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
        self.sync_font_blocks(self.clock.now());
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
            let mut family_counts = HashMap::new();
            for face in &parsed { *family_counts.entry(face.family.to_ascii_lowercase()).or_insert(0usize) += 1; }
            for (i, (_, _, rule)) in walked.iter().enumerate() {
                if !overridden[i] && family_counts[&parsed[i].family.to_ascii_lowercase()] > 1 {
                    rules.push(css::parser::CssRule::FontFace(rule.clone()));
                }
            }
        }
        let mut css_text = String::new();
        for f in self.fonts.faces.iter().filter(|f| !f.css_connected && f.in_set && f.status == Loaded && !f.expired) {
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
    /// Publishes a face again after its descriptors changed.
    pub(super) fn republish_font(&mut self, i: usize) {
        if let Some(handle) = self.fonts.faces[i].handle.take() {
            self.unpublish_font(handle);
            self.publish_font(i, Some(handle));
        }
    }
    pub(super) fn publish_font(&mut self, i: usize, handle: Option<FontHandle>) {
        let f = &mut self.fonts.faces[i];
        if !f.in_set || f.handle.is_some() || f.status != Loaded || f.expired { return; }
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
        f.episode |= f.in_set;
        self.fonts.update_loading();
        self.try_candidate(i);
    }
    pub(super) fn try_candidate(&mut self, i: usize) {
        let f = &mut self.fonts.faces[i];
        if let FontFaceSource::Candidates { candidates, next_idx } = &mut f.source {
            while let Some(FontCandidate::Local(name)) = candidates.get(*next_idx) {
                if let Some(data) = self.fonts.local.get(name) {
                    f.source = FontFaceSource::Bytes(data.clone());
                    f.loaded(self.clock.now());
                    self.publish_font(i, None);
                    self.fonts.pending = true;
                    self.fonts.update_loading();
                    return;
                }
                *next_idx += 1;
            }
        }
        if let Some((url, request)) = f.candidate_request().map(|(u, r)| (u.clone(), r.clone())) {
            let key = font_cache_key(&url, &request);
            let Some(bytes) = self.fonts.url_cache.get(&key) else {
                // Faces that share a file (the weights of one variable font) share its fetch.
                let rides = self.fonts.faces.iter().any(|other| other.fetches(&key));
                let f = &mut self.fonts.faces[i];
                (f.fetch_active, f.rides) = (true, rides);
                if !rides {
                    self.worker.set_override(ResourceOverrideKey::Font(f.id), request);
                    self.actions.push(HostAction::Resource(ResourceKind::Font { face_id: f.id }, url));
                }
                return;
            };
            let f = &mut self.fonts.faces[i];
            f.source = FontFaceSource::Bytes(bytes.clone());
            f.loaded_url = Some(url);
            f.loaded(self.clock.now());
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

    /// The faces are the page's: a frame's restyle neither replaces nor starts any.
    pub(crate) fn sync_document_fonts(&mut self) {
        if self.frame_view.is_some() { return; }
        self.sync_css_faces();
        self.start_needed_fonts(FontScope::Document);
    }

    /// The restyle lists every changed element, including the owners of changed
    /// generated content. Only a new face set can also match unchanged text.
    pub(crate) fn sync_fonts_of_styles(&mut self, nodes: &[NodeId]) {
        if self.frame_view.is_some() || !self.fonts.faces.iter().any(|f| f.in_set && f.status == Unloaded) {
            return;
        }
        if self.shadow.engines_dirty || self.fonts.css_viewport != Some(self.media_ctx()) {
            self.sync_document_fonts();
        } else {
            self.start_needed_fonts(FontScope::Restyled(nodes));
        }
    }

    /// Structural edits can insert whole subtrees, while replacements of
    /// nonempty text queue only their direct parent for line layout.
    pub(crate) fn sync_fonts_of_text(&mut self, roots: &[NodeId]) {
        if self.frame_view.is_none() && self.fonts.faces.iter().any(|f| f.in_set && f.status == Unloaded) {
            self.start_needed_fonts(FontScope::TextUnder(roots));
        }
    }

    /// Starts the unloaded faces that the affected text needs.
    fn start_needed_fonts(&mut self, scope: FontScope<'_>) {
        let unloaded_families: HashSet<&str> = self.fonts.faces.iter()
            .filter(|f| f.in_set && f.status == Unloaded)
            .map(|f| f.family_lower.as_str())
            .collect();
        if unloaded_families.is_empty() { return; }
        let covers_ascii: Vec<bool> = self.fonts.faces.iter()
            .map(|f| f.status == Unloaded && f.unicode_ranges.iter().any(|&(a, _)| a < 128))
            .collect();
        let faces = &self.fonts.faces;
        let font_units = self.page.traits.font_units;
        let mut needed = HashSet::new();
        // Per unique `InheritedStyle` pointer: the unloaded face indices that win the
        // weight/italic rank for each requested family (checked once per shared Arc).
        let mut style_candidates: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut note_text = |s: &css::ComputedStyle, text: &str, check_units: bool| {
            let key = Arc::as_ptr(&s.inherited) as usize;
            let first_time = !style_candidates.contains_key(&key);
            let cands = style_candidates.entry(key).or_insert_with(|| {
                let has_unloaded_family = s.inherited.font_family.iter()
                    .any(|fam| unloaded_families.iter().any(|u| fam.eq_ignore_ascii_case(u)));
                if !has_unloaded_family {
                    return Vec::new();
                }
                matching_unloaded_candidates(
                    faces,
                    &s.inherited.font_family[..],
                    s.inherited.font_weight,
                    s.inherited.font_italic,
                )
            });
            if cands.is_empty() { return; }
            if first_time && check_units {
                for &i in cands.iter() {
                    if !needed.contains(&i) && "0水x".chars().any(|c| faces[i].covers(c)) {
                        needed.insert(i);
                    }
                }
            }
            if text.is_empty() { return; }
            let ascii = text.is_ascii();
            for &i in cands.iter() {
                if needed.contains(&i) || (ascii && !covers_ascii[i]) { continue; }
                if text.chars().any(|c| faces[i].covers(c)) {
                    needed.insert(i);
                }
            }
        };
        let dom = &self.page.dom;
        let mut element = |node: NodeId, s: &css::ComputedStyle, mut stack: Option<&mut Vec<NodeId>>| {
            // Hidden text is still laid out, so it needs its faces as much as visible text.
            if s.box_style.display == css::Display::None || crate::tree_build::skips_children(s) {
                return;
            }
            if font_units { note_text(s, "", true); }
            let Some(data) = dom.element_data(node) else { return };
            for child in crate::tree_build::flat_kids(dom, node, data, &self.shadow) {
                match dom.node(child).map(|n| &n.data) {
                    Some(makepad_web_dom::NodeData::Text(t)) => note_text(s, t, false),
                    Some(makepad_web_dom::NodeData::Element(_)) => {
                        if let Some(path) = &mut stack { path.push(child); }
                    }
                    _ => {}
                }
            }
        };
        let styles = &self.styles;
        let owners = match scope {
            FontScope::Document => {
                for (n, s) in styles.elements.iter() { element(n, s, None); }
                None
            }
            FontScope::Restyled(nodes) => {
                for &n in nodes {
                    if let Some(s) = styles.elements.get(&n) { element(n, s, None); }
                }
                Some(nodes)
            }
            FontScope::TextUnder(roots) => {
                for n in &self.dirty.local_layout_roots {
                    if let Some(s) = styles.elements.get(n) { element(*n, s, None); }
                }
                let mut stack = roots.to_vec();
                while let Some(n) = stack.pop() {
                    if let Some(s) = styles.elements.get(&n) {
                        element(n, s, Some(&mut stack));
                    } else if dom.shadow_host(n).is_some() || n == self.page.doc {
                        stack.extend(dom.children(n));
                    }
                }
                Some(&[][..])
            }
        };
        for map in [&styles.before, &styles.after, &styles.marker] {
            let mut pseudo = |s: &css::ComputedStyle| {
                if font_units && s.box_style.display != css::Display::None && s.inherited.visibility == css::Visibility::Visible {
                    note_text(s, "", true);
                }
                match &s.box_style.misc.content {
                    css::Content::Text(t) => note_text(s, t, false),
                    css::Content::Items(items) => for item in items.iter() {
                        if let css::ContentItem::Text(t) = item { note_text(s, t, false); }
                    },
                    _ => {}
                }
            };
            if let Some(nodes) = owners {
                for n in nodes {
                    if let Some(s) = map.get(n) { pseudo(s); }
                }
            } else {
                for s in map.values() { pseudo(s); }
            }
        }
        let now = self.clock.now();
        for i in 0..self.fonts.faces.len() {
            if needed.contains(&i) {
                self.fonts.faces[i].display_start.get_or_insert(now);
                self.start_font(i);
            }
        }
        self.sync_font_blocks(now);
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
    /// Authorize a font for `local()` under its full or PostScript name(s) in
    /// this document only. Unregistered names fall through to the next source.
    pub fn register_local_font(&mut self, names: &[&str], data: &[u8]) -> Result<(), String> {
        let budget = self.host.fonts.remaining_bytes(&self.config);
        let limits = FontLimits { max_input_bytes: budget, max_output_bytes: budget, ..Default::default() };
        let bytes = Arc::new(decode_webfont(data, &limits).map_err(|e| e.to_string())?);
        for name in names.iter().map(|name| name.trim()).filter(|name| !name.is_empty()) {
            self.host.fonts.local.insert(name.to_lowercase(), bytes.clone());
        }
        Ok(())
    }

    pub(crate) fn font_arrived(&mut self,face_id:u64,result:Result<DecodedPayload,String>,events:&mut Events) {
        let Some(i) = self.host.fonts.index(face_id) else { return };
        let budget = self.host.fonts.remaining_bytes(&self.config);
        let f = &mut self.host.fonts.faces[i];
        if !std::mem::take(&mut f.fetch_active) { return; }
        let key = f.candidate_request().map(|(url, request)| font_cache_key(url, request));
        let mut brought = None;
        match result {
            Ok(DecodedPayload::Font {sfnt_bytes}) if sfnt_bytes.capacity() <= budget => {
                f.loaded_url = f.candidate_request().map(|(url, _)| url.clone());
                let bytes = Arc::new(sfnt_bytes);
                f.source = FontFaceSource::Bytes(bytes.clone());
                f.loaded(self.host.clock.now());
                if let Some(key) = &key {
                    let cost = key.len() + bytes.capacity();
                    self.host.fonts.url_cache.insert(key.clone(), bytes.clone(), cost);
                }
                let handle = FontHandle(self.handle());
                self.host.publish_font(i,Some(handle));
                self.stats.fonts_loaded += 1;
                brought = Some(bytes);
            }
            _ => {
                if let FontFaceSource::Candidates { next_idx,.. } = &mut f.source { *next_idx += 1; }
                self.host.try_candidate(i);
            }
        }
        if let Some(key) = key { self.settle_riders(&key, brought.as_ref()); }
        if brought.is_some() { self.invalidate_fonts(); }
        self.host.fonts.pending = true;
        self.host.fonts.update_loading();
        self.deliver_font_updates(events);
        self.host.fonts.faces.retain(|f| f.in_set || f.fetch_active || f.obj.is_some() || !f.wait_caps.is_empty());
    }
    /// The faces that rode on the fetch of `key` take what it brought: its bytes, or after a
    /// failure their own next candidate.
    fn settle_riders(&mut self, key: &str, bytes: Option<&Arc<Vec<u8>>>) {
        let riders: Vec<usize> = self.host.fonts.faces.iter().enumerate()
            .filter(|(_, f)| f.rides && f.candidate_request().is_some_and(|(url, request)| font_cache_key(url, request) == key))
            .map(|(i, _)| i).collect();
        for i in riders {
            let f = &mut self.host.fonts.faces[i];
            (f.fetch_active, f.rides) = (false, false);
            let Some(bytes) = bytes else {
                if let FontFaceSource::Candidates { next_idx, .. } = &mut f.source { *next_idx += 1; }
                self.host.try_candidate(i);
                continue;
            };
            f.loaded_url = f.candidate_request().map(|(url, _)| url.clone());
            f.source = FontFaceSource::Bytes(bytes.clone());
            f.loaded(self.host.clock.now());
            let handle = FontHandle(self.handle());
            self.host.publish_font(i, Some(handle));
            self.stats.fonts_loaded += 1;
        }
    }
    pub(crate) fn deliver_font_updates(&mut self,events:&mut Events) {
        if self.host.fonts.display_deadline.is_some_and(|until| self.host.fonts.pending || self.host.clock.now() >= until) {
            self.host.sync_font_blocks(self.host.clock.now());
        }
        if !std::mem::take(&mut self.host.fonts.pending) { return; }
        if self.js.is_none() { self.host.fonts.notices.clear(); return; }
        let ids:Vec<_> = self.host.fonts.faces.iter().filter(|f| matches!(f.loaded, Some(CachedPromise::Pending(_))) &&
            matches!(f.status,Loaded|Error)).map(|f| f.id).collect();
        let mut notices = std::mem::take(&mut self.host.fonts.notices);
        // Loading began before any of this settled. The events of what ended follow its promise
        // reactions, as tasks queued after them.
        if notices.front().is_some_and(|n| n.kind == "loading") {
            let began = notices.pop_front().into_iter().collect();
            self.run_js_task(events, |cx| fire_notices(cx, began));
        }
        self.run_js_task(events, |cx| notify(cx, &ids));
        if !notices.is_empty() { self.run_js_task(events, |cx| fire_notices(cx, notices)); }
    }

    pub(crate) fn cancel_font_loads(&mut self,events:&mut Events) {
        for f in &mut self.host.fonts.faces {
            if f.fetch_active { (f.fetch_active, f.rides) = (false, false); f.status = Error; f.error = "AbortError"; self.host.fonts.pending = true; }
        }
        self.host.fonts.update_loading();
        self.deliver_font_updates(events);
    }
}

#[test]
fn incremental_font_selection_checks_changed_styles_generated_content_and_text() {
    use crate::hover_fast::tests::{by_id, page};
    use makepad_web_types::FixedTextMeasurer;

    let mut p = page("<!doctype html><style>
        @font-face { font-family: Patch; src: local(MissingA); unicode-range: U+0041 }
        @font-face { font-family: Patch; src: local(MissingB); unicode-range: U+0042 }
        @font-face { font-family: Patch; src: local(MissingC); unicode-range: U+0043 }
        .label { font-family: Patch }
        [badge]::before { content: 'B'; font-family: Patch }
        </style><div id=label><span id=text>A</span></div><div id=badge></div>");
    let [label, text, badge] = ["label", "text", "badge"].map(|s| by_id(&p, s));
    let before = p.host.page.full_restyles;
    let check = |p: &PageSession, expected: &[char]| {
        assert_eq!(p.host.page.full_restyles, before);
        for c in ['A', 'B', 'C'] {
            let face = p.host.fonts.faces.iter().find(|f| f.covers(c)).unwrap();
            assert!(face.status == if expected.contains(&c) { Error } else { Unloaded }, "wrong face for {c}");
        }
    };
    check(&p, &[]);
    p.host.page.dom.set_attr(label, "class", "label");
    p.host.flush_layout(&mut FixedTextMeasurer);
    check(&p, &['A']);
    p.host.page.dom.set_attr(badge, "badge", "");
    p.host.flush_layout(&mut FixedTextMeasurer);
    check(&p, &['A', 'B']);
    p.host.page.dom.set_text_content(text, "C");
    p.host.flush_layout(&mut FixedTextMeasurer);
    check(&p, &['A', 'B', 'C']);
}


#[test]
fn incremental_font_selection_includes_literal_parts_of_generated_text() {
    use crate::hover_fast::tests::{by_id, page};
    use makepad_web_types::FixedTextMeasurer;

    let mut p = page("<!doctype html><style>
        @font-face { font-family: Patch; src: local(MissingB); unicode-range: U+0042 }
        @font-face { font-family: Patch; src: local(MissingC); unicode-range: U+0043 }
        li::before { content: 'label ' attr(data-label); font-family: Patch }
        .marked::marker { content: 'C'; font-family: Patch }
        </style><ul><li id=entry>item</li></ul>");
    let entry = by_id(&p, "entry");
    let before = p.host.page.full_restyles;
    let loaded = |p: &PageSession, c| p.host.fonts.faces.iter().find(|f| f.covers(c)).unwrap().status == Error;
    assert!(!loaded(&p, 'B') && !loaded(&p, 'C'));
    p.host.page.dom.set_attr(entry, "data-label", "B");
    p.host.flush_layout(&mut FixedTextMeasurer);
    assert!(loaded(&p, 'B') && !loaded(&p, 'C'));
    p.host.page.dom.set_attr(entry, "class", "marked");
    p.host.flush_layout(&mut FixedTextMeasurer);
    assert!(loaded(&p, 'C'));
    assert_eq!(p.host.page.full_restyles, before);
}

#[test]
fn incremental_font_selection_uses_the_slot_for_assigned_text() {
    use crate::page::frame_view::tests::{load, run};
    let mut p = load("<!doctype html><style>
        @font-face { font-family: Outer; src: local(MissingOuter); unicode-range: U+0041 }
        @font-face { font-family: Inner; src: local(MissingInner); unicode-range: U+0041 }
        #host { font-family: Outer }
        </style><div id=host>B</div><script>
        document.getElementById('host').attachShadow({mode:'open'}).innerHTML =
            '<slot style=\"display:block;font-family:Inner\"></slot>';
        </script>");
    let started = |p: &PageSession, name: &str| p.host.fonts.faces.iter()
        .find(|f| f.family_lower == name).unwrap().status != Unloaded;
    assert!(!started(&p, "outer") && !started(&p, "inner"));
    run(&mut p, "document.getElementById('host').firstChild.data='A'; document.body.offsetHeight");
    assert!(started(&p, "inner"));
    assert!(!started(&p, "outer"));
}

/// A face that has not loaded asks with the sheet that names it now as its referrer.
#[test]
fn an_unloaded_face_follows_the_shadow_sheet_that_names_it() {
    use crate::{PageSession, RuntimeConfig};
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};
    let mut transport = makepad_web_net::MockTransport::default();
    for name in ["a", "b"] {
        let mut response = makepad_web_net::RawHttpResponse::new(200, b"@font-face{font-family:g;src:url(/g.woff)}".to_vec());
        response.headers.push(("Content-Type".into(), "text/css".into()));
        transport.insert("GET", &Url::parse(&format!("https://example.test/{name}.css")).unwrap(), response);
    }
    let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), transport);
    page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: "<!doctype html><div id=host></div>".into() }, &mut FixedTextMeasurer);
    let mut ids = Vec::new();
    for (name, script) in [("a", "host.attachShadow({mode:'open'}).innerHTML = '<link rel=stylesheet href=/a.css>'"),
        ("b", "host.shadowRoot.innerHTML = '<link rel=stylesheet href=/b.css>'")] {
        page.handle_command(PageCommand::EvalJs { id: 1, source: script.into() }, &mut FixedTextMeasurer);
        page.poll_until_idle(&mut FixedTextMeasurer, std::time::Duration::from_secs(2));
        page.host.sync_css_faces();
        let face = page.host.fonts.faces.iter().find(|f| f.css_connected).unwrap();
        let (_, request) = face.candidate_request().unwrap();
        assert!(face.status == Unloaded);
        assert_eq!(request.referrer_url.as_ref().map(ToString::to_string), Some(format!("https://example.test/{name}.css")));
        ids.push(face.id);
    }
    // Swapped within one turn, with both sheets there, the face is the same one.
    page.host.page.sheet_url_referrers = Default::default();
    page.host.page.sheet_url_referrers.document.insert("https://example.test/g.woff".into(), Url::parse("https://example.test/c.css").unwrap());
    page.host.fonts.css_viewport = None;
    page.host.sync_css_faces();
    let face = page.host.fonts.faces.iter().find(|f| f.css_connected).unwrap();
    assert_eq!(face.id, ids[1]);
    assert_eq!(face.candidate_request().unwrap().1.referrer_url.as_ref().unwrap().to_string(), "https://example.test/c.css");
}
