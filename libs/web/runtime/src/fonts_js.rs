#![forbid(unsafe_code)]
//! Per-document downloadable fonts. Workers return validated bytes, while this realm owns
//! the wrappers, promise capabilities, stylesheet membership and renderer handles.
use crate::canvas2d::{CanvasFont, FaceMetrics, TextFaces};
use crate::events_js::LiveEvent;
use crate::fetch_js::{option, Capability};
use crate::js_host::{accessor, arg, method, own, prop, report_throw, host_parts, with_host, CachedPromise, HostAction, HostClass, WebHost};
use crate::platform_js::value_iterator;
use crate::session::{Events, PageSession};
use crate::fetch_worker::{ResourceFetchOverride, ResourceOverrideKey};
use crate::{DecodedPayload, FontHandle, ResourceKind, ResourceOp, RuntimeEvent};
use makepad_js::{
    error::JsResult, object::SlotValue, vm::Vm, Atom, GcTracer, JsContext, JsException, JsValue, ObjId, PropFlags,
};
use makepad_web_css::{self as css, FontSrc, ParsedFontFace, ViewportCtx};
use makepad_web_net::{decode_webfont, FontLimits, Url};
use makepad_web_layout::shaping::Generations;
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

pub(crate) enum FontCandidate {
    Local(String),
    Url(Url, ResourceFetchOverride),
}

pub(crate) enum FontFaceSource {
    Candidates { candidates: Vec<FontCandidate>, next_idx: usize },
    Bytes(Arc<Vec<u8>>),
}
/// The `FontFace` descriptors beyond the ones a face matches by.
#[derive(Clone)]
pub(crate) struct Extra {
    variant: String,
    features: String,
    variations: String,
    ascent: String,
    descent: String,
    line_gap: String,
    size_adjust: String,
}
impl Default for Extra {
    fn default() -> Self {
        let normal = || "normal".to_owned();
        Self { variant: normal(), features: normal(), variations: normal(), ascent: normal(), descent: normal(),
            line_gap: normal(), size_adjust: "100%".to_owned() }
    }
}
impl Extra {
    /// The descriptors of an `@font-face` rule, the last valid declaration of each winning.
    pub(crate) fn from_rule(rule: &css::FontFaceRule) -> Self {
        let mut extra = Self::default();
        for d in &rule.declarations {
            let text = css::tokenizer::serialize(&d.value);
            let slot = match d.name.as_str() {
                "font-variant" => css::validate_declaration("font-variant", &text).map(|v| (&mut extra.variant, v)),
                "font-feature-settings" => tag_settings(&text, false).map(|v| (&mut extra.features, v)),
                "font-variation-settings" => tag_settings(&text, true).map(|v| (&mut extra.variations, v)),
                "ascent-override" => percentage_descriptor(&text, true).map(|v| (&mut extra.ascent, v)),
                "descent-override" => percentage_descriptor(&text, true).map(|v| (&mut extra.descent, v)),
                "line-gap-override" => percentage_descriptor(&text, true).map(|v| (&mut extra.line_gap, v)),
                "size-adjust" => percentage_descriptor(&text, false).map(|v| (&mut extra.size_adjust, v)),
                _ => None,
            };
            if let Some((field, value)) = slot { *field = value; }
        }
        extra
    }
    /// The descriptors as one string, for telling two faces apart.
    pub(crate) fn key(&self) -> String {
        [&self.variant, &self.features, &self.variations, &self.ascent, &self.descent, &self.line_gap, &self.size_adjust]
            .map(String::as_str).join("\u{2}")
    }
}

/// `unicode-range` as `FontFace.unicodeRange` reads it: a code point alone, else `U+start-end`.
fn unicode_text(ranges: impl Iterator<Item = (u32, u32)>) -> String {
    ranges.map(|(a, b)| if a == b { format!("U+{a:X}") } else { format!("U+{a:X}-{b:X}") }).collect::<Vec<_>>().join(", ")
}

/// A metric descriptor: a non-negative percentage, or `normal` where `normal` is allowed.
fn percentage_descriptor(text: &str, normal: bool) -> Option<String> {
    let tokens = css::tokenize(text);
    let words: Vec<&css::Token> = tokens.iter().filter(|t| **t != css::Token::Whitespace).collect();
    match words.as_slice() {
        [css::Token::Ident(w)] if normal && w.eq_ignore_ascii_case("normal") => Some("normal".to_owned()),
        [token @ css::Token::Percentage(v)] if *v >= 0.0 => Some(css::tokenizer::serialize(&[(*token).clone()])),
        _ => None,
    }
}

/// `font-feature-settings` (`"tag" 0`, a value of 1 left out) or `font-variation-settings`
/// (`"tag" value`), or `normal`.
fn tag_settings(text: &str, variation: bool) -> Option<String> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("normal") { return Some("normal".to_owned()); }
    let mut items = Vec::new();
    let (mut quote, mut start) = (None, 0);
    for (i, c) in text.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, ',') => { items.push(&text[start..i]); start = i + 1; }
            _ => {}
        }
    }
    items.push(&text[start..]);
    let mut out = Vec::new();
    for item in items {
        let item = item.trim();
        let q = item.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let rest = &item[1..];
        let end = rest.find(q)?;
        let tag = &rest[..end];
        if tag.len() != 4 || !tag.bytes().all(|b| (0x20..=0x7e).contains(&b)) { return None; }
        let value = rest[end + 1..].trim();
        out.push(if variation {
            let n: f64 = value.parse().ok().filter(|n: &f64| n.is_finite())?;
            format!("\"{tag}\" {n}")
        } else {
            let n: u32 = match value {
                "" | "on" => 1,
                "off" => 0,
                digits => digits.parse().ok()?,
            };
            if n == 1 { format!("\"{tag}\"") } else { format!("\"{tag}\" {n}") }
        });
    }
    Some(out.join(", "))
}

/// Words that name no family when a script gives them unquoted.
const RESERVED_FAMILIES: [&str; 20] = ["serif", "sans-serif", "monospace", "cursive", "fantasy", "system-ui", "ui-serif",
    "ui-sans-serif", "ui-monospace", "ui-rounded", "emoji", "math", "fangsong", "inherit", "initial", "unset", "revert",
    "revert-layer", "default", "none"];

/// The family a script gives `FontFace`: the name the face matches by, and the text `family`
/// reads back, which is quoted where the input is no family name or would read back changed.
fn script_family(raw: &str) -> (String, String) {
    let written_as_string = raw.trim_start().starts_with(['"', '\'']);
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let name = css::parse_font_family_name(raw)
        .filter(|n| written_as_string || (collapsed == raw && !RESERVED_FAMILIES.contains(&n.to_ascii_lowercase().as_str())));
    match name {
        Some(name) => (name.clone(), name),
        None => (raw.to_owned(), css_string(raw)),
    }
}

pub(crate) struct FontFaceRecord {
    id: u64,
    obj: Option<ObjId>,
    css_connected: bool,
    css_key: Option<(ParsedFontFace, String)>,
    in_set: bool,
    family: String,
    /// What the `family` attribute reads: the name, or its quoted form when it is no family name.
    family_text: String,
    family_lower: String,
    extra: Extra,
    /// It started loading in the set's current loading episode.
    episode: bool,
    weight_str: String,
    weight_min: u16,
    weight_max: u16,
    style_str: String,
    italic: bool,
    stretch: String,
    unicode_range_str: String,
    unicode_ranges: Vec<(u32, u32)>,
    display_str: String,
    /// First attempt to use this face for rendering, in document clock milliseconds.
    display_start: Option<f64>,
    /// A successful network load can finish after the permitted swap period.
    expired: bool,
    status: FontFaceStatus,
    source: FontFaceSource,
    handle: Option<FontHandle>,
    unit_metrics: Option<css::FaceUnitMetrics>,
    loaded: Option<CachedPromise>,
    fetch_active: bool,
    /// Its bytes come with another face's fetch of the same request (`fetch_active` is set too).
    rides: bool,
    wait_caps: Vec<Capability>,
    error: &'static str,
    /// The URL its bytes came from, kept once they replace the source list.
    loaded_url: Option<Url>,
}

impl FontFaceRecord {
    fn new(id: u64, desc: &ParsedFontFace, source: FontFaceSource) -> Self {
        let (min, max) = (desc.weight_min, desc.weight_max);
        Self {
            id,
            loaded_url: None,
            obj: None,
            css_connected: false,
            css_key: None,
            in_set: false,
            family: desc.family.clone(),
            family_text: desc.family.clone(),
            extra: Extra::default(),
            episode: false,
            family_lower: desc.family.to_ascii_lowercase(),
            weight_min: min,
            weight_max: max,
            weight_str: desc.weight_text.clone(),
            italic: desc.italic,
            style_str: desc.style_text.clone(),
            stretch: desc.width_text.clone(),
            unicode_range_str: unicode_text(desc.unicode_ranges.iter().map(|r| (r.start, r.end))),
            unicode_ranges: desc.unicode_ranges.iter().map(|r| (r.start, r.end)).collect(),
            display_start: None, expired: false,
            display_str: format!("{:?}", desc.display).to_ascii_lowercase(),
            source,
            handle: None,
            unit_metrics: None,
            status: Unloaded,
            loaded: None,
            fetch_active: false,
            rides: false,
            wait_caps: vec![],
            error: "NetworkError",
        }
    }
    fn trace(&self, tr: &mut GcTracer) {
        if let Some(cap) = self.loaded {
            cap.trace(tr);
        }
        for cap in &self.wait_caps {
            cap.trace(tr);
        }
    }
    fn covers(&self, c: char) -> bool {
        self.unicode_ranges.iter().any(|&(a, b)| (a..=b).contains(&(c as u32)))
    }
    fn candidate_request(&self) -> Option<(&Url, &ResourceFetchOverride)> {
        match &self.source {
            FontFaceSource::Candidates { candidates, next_idx } => match candidates.get(*next_idx)? {
                FontCandidate::Url(url, request) => Some((url, request)),
                FontCandidate::Local(_) => None,
            },
            _ => None,
        }
    }
}

/// An event the set fires, with the faces it reports.
pub(crate) struct Notice {
    kind: &'static str,
    faces: Vec<u64>,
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
    pub(crate) software: Option<makepad_web_paint::SoftwareFonts>,
    /// The faces canvas text draws with where layout measures none itself (no `software`):
    /// made at the first such text, so a document without any parses nothing twice.
    canvas: Option<makepad_web_paint::SoftwareFonts>,
    set_obj: Option<ObjId>,
    faces: Vec<FontFaceRecord>,
    last_font_order: Vec<FontHandle>,
    url_cache: Generations<String, Arc<Vec<u8>>>,
    /// Full/PostScript names disclosed by the embedding host to this document.
    local: HashMap<String, Arc<Vec<u8>>>,
    display_deadline: Option<f64>,
    ready: Option<CachedPromise>,
    loading: bool,
    had_error: bool,
    listeners: Vec<FontListener>,
    notices: VecDeque<Notice>,
    waits: Vec<(Capability, Vec<u64>)>,
    pending: bool,
    pub css_viewport: Option<ViewportCtx>,
}
impl DocumentFonts {
    pub(crate) fn for_document(config: &crate::RuntimeConfig) -> Self {
        Self { software: config.enable_ahem_font.then(Default::default),
            url_cache: Generations::new(config.max_font_bytes), ..Self::default() }
    }

    pub(crate) fn mirror(&mut self, op: &ResourceOp) {
        let Some(fonts) = self.software.as_mut().or(self.canvas.as_mut()) else { return };
        match op {
            ResourceOp::PutFont { handle, family, weight_min, weight_max, italic, unicode_ranges, sfnt_bytes } => {
                fonts.put(handle.0, family, *weight_min, *weight_max, *italic, unicode_ranges, sfnt_bytes);
            }
            ResourceOp::RemoveFont { handle } => { fonts.remove(handle.0); }
            ResourceOp::SetFontOrder { handles } => { fonts.set_order(&handles.iter().map(|h| h.0).collect::<Vec<_>>()); }
            ResourceOp::Clear => { fonts.clear(); }
            _ => {}
        }
    }

    /// Puts the set's published faces and their order again after the renderer's
    /// `ResourceOp::Clear`, for a document restored from the back/forward cache. The document's
    /// own copy (`mirror`) was never cleared. The font files are shared, not copied.
    pub(crate) fn replay_resources(&self, out: &mut Vec<RuntimeEvent>) {
        out.extend(self.faces.iter().filter(|f| f.in_set).filter_map(|f| {
            let (Some(handle), FontFaceSource::Bytes(bytes)) = (f.handle, &f.source) else { return None };
            Some(RuntimeEvent::Resource(ResourceOp::PutFont { handle, family: f.family.clone(), weight_min: f.weight_min,
                weight_max: f.weight_max, italic: f.italic, unicode_ranges: f.unicode_ranges.clone(), sfnt_bytes: bytes.clone() }))
        }));
        if !self.last_font_order.is_empty() {
            out.push(RuntimeEvent::Resource(ResourceOp::SetFontOrder { handles: self.last_font_order.clone() }));
        }
    }

    /// The bytes of the distinct font files the published faces hold.
    pub(crate) fn retained_bytes(&self) -> usize {
        let mut counted = HashSet::new();
        self.faces.iter().filter(|f| f.handle.is_some()).filter_map(|f| match &f.source {
            FontFaceSource::Bytes(bytes) => counted.insert(Arc::as_ptr(bytes)).then(|| bytes.len()),
            FontFaceSource::Candidates { .. } => None,
        }).sum()
    }

    /// The loaded faces of the set, shared with whoever holds the snapshot.
    fn snapshot(&mut self) -> makepad_web_paint::SoftwareFonts {
        if let Some(fonts) = &self.software { return fonts.clone(); }
        let faces = &self.faces;
        self.canvas.get_or_insert_with(|| {
            let mut fonts = makepad_web_paint::SoftwareFonts::default();
            for f in faces.iter().filter(|f| f.in_set) {
                if let (Some(handle), FontFaceSource::Bytes(bytes)) = (f.handle, &f.source) {
                    fonts.put(handle.0, &f.family, f.weight_min, f.weight_max, f.italic, &f.unicode_ranges, bytes);
                }
            }
            fonts
        }).clone()
    }

    pub(crate) fn has_unit_metrics(&self) -> bool {
        self.faces.iter().any(|f| f.in_set && f.status == Loaded && f.unit_metrics.is_some())
    }

    pub(crate) fn unit_table(&self) -> css::FontUnitTable {
        let members = self.faces.iter().filter(|f| f.in_set);
        if !members.clone().any(|f| f.status == Loaded && f.unit_metrics.is_some()) { return Default::default(); }
        members.map(|f| {
            css::FaceUnitEntry { family_lower: f.family_lower.clone(), weight_min: f.weight_min,
                weight_max: f.weight_max, italic: f.italic, unicode_ranges: f.unicode_ranges.clone(), metrics: if f.status == Loaded { f.unit_metrics } else { None } }
        }).collect()
    }

    /// Distinct decoded files still owned by faces. A cached URL can serve several
    /// families or Unicode ranges, so charge a shared allocation only once.
    fn remaining_bytes(&self, config: &crate::RuntimeConfig) -> usize {
        let mut budget = config.max_font_bytes.saturating_mul(config.max_fonts_per_document).min(config.max_js_heap_bytes);
        let mut counted = HashSet::new();
        let data = self.faces.iter().filter_map(|f| match &f.source {
            FontFaceSource::Bytes(bytes) => Some(bytes),
            _ => None,
        });
        for bytes in data.chain(self.local.values()) {
            if counted.insert(Arc::as_ptr(bytes)) {
                budget = budget.saturating_sub(bytes.capacity());
            }
        }
        budget
    }

    fn index(&self, id: u64) -> Option<usize> {
        self.faces.iter().position(|f| f.id == id)
    }
    pub fn trace(&self, tr: &mut GcTracer) {
        if let Some(o) = self.set_obj {
            tr.mark_obj(o);
        }
        if let Some(c) = self.ready {
            c.trace(tr);
        }
        for l in &self.listeners {
            tr.mark_obj(l.callback);
        }
        for f in &self.faces {
            if f.in_set
                || f.fetch_active
                || !f.wait_caps.is_empty()
                || (self.pending && matches!(f.loaded, Some(CachedPromise::Pending(_))))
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
            if matches!(self.ready, Some(CachedPromise::Settled(_))) { self.ready = None; }
            self.notices.push_back(Notice { kind: "loading", faces: vec![] });
        } else {
            let settled = |status| self.faces.iter().filter(|f| f.episode && f.status == status).map(|f| f.id).collect::<Vec<_>>();
            let (loaded, failed) = (settled(Loaded), settled(Error));
            self.notices.push_back(Notice { kind: "loadingdone", faces: loaded });
            if std::mem::take(&mut self.had_error) {
                self.notices.push_back(Notice { kind: "loadingerror", faces: failed });
            }
            for f in &mut self.faces { f.episode = false; }
        }
        self.pending = true;
    }
}

fn matching<S: AsRef<str>>(faces: &[FontFaceRecord], families: &[S], weight: u16, italic: bool, text: &str) -> Vec<usize> {
    let mut matched = Vec::new();
    for family in families.iter().map(AsRef::as_ref) {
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

/// Unloaded face indices winning the `(family, weight, italic)` rank before unicode-range filtering.
fn matching_unloaded_candidates<S: AsRef<str>>(faces: &[FontFaceRecord], families: &[S], weight: u16, italic: bool) -> Vec<usize> {
    let mut matched = Vec::new();
    for family in families.iter().map(AsRef::as_ref) {
        let mut best = None;
        let start = matched.len();
        for (i, f) in faces.iter().enumerate().filter(|(_, f)| f.in_set && family.eq_ignore_ascii_case(&f.family_lower))
        {
            let w = weight.clamp(f.weight_min, f.weight_max);
            let priority = if w == weight {
                0
            } else if weight < 400 {
                if w < weight { 1 } else { 2 }
            } else if weight > 500 {
                if w > weight { 1 } else { 2 }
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
            if best == Some(rank) && f.status == Unloaded && !matched.contains(&i) {
                matched.push(i);
            }
        }
    }
    matched
}

impl WebHost {
    /// The faces canvas `text` in `font` draws with, and the metrics of the first; `None` when
    /// `font` names no loaded face of the document and not Ahem, which leaves the text to the
    /// built-in glyphs. Text that needs a face not yet loaded starts loading it.
    pub(crate) fn canvas_text_faces(&mut self, font: &CanvasFont, text: &str) -> Option<TextFaces> {
        self.sync_css_faces();
        let faces = &self.fonts.faces;
        // The face a space would take gives the metrics, whatever the text holds.
        let mut needed = matching(faces, &font.families[..], font.weight, font.italic, " ");
        needed.extend(matching(faces, &font.families[..], font.weight, font.italic, text));
        for &i in &needed { self.start_font(i); }
        let primary = needed.iter().find_map(|&i| match &self.fonts.faces[i] {
            FontFaceRecord { status: Loaded, source: FontFaceSource::Bytes(bytes), .. } => Some(bytes),
            _ => None,
        });
        let metrics = match primary {
            Some(bytes) => FaceMetrics::read(bytes).unwrap_or_default(),
            None if font.families.iter().any(|family| family.eq_ignore_ascii_case("ahem")) => Default::default(),
            None => return None,
        };
        Some(TextFaces { fonts: self.fonts.snapshot(), metrics })
    }
}

fn descriptor(cx: &mut JsContext, obj: JsValue, key: &str, default: &str) -> JsResult<String> {
    let v = option(cx, obj, key)?;
    if v.is_undefined() {
        Ok(default.into())
    } else {
        Ok(cx.to_string(v)?.to_string())
    }
}
pub(crate) fn construct(cx:&mut JsContext,_:JsValue,a:&[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() || a.len() < 2 { return Err(cx.vm.type_error("Expected new FontFace(family, source)")); }
    let base = with_host(cx,|vm,h| Ok(h.proto(vm, "FontFace")))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target,base)?;
    cx.root(JsValue::from_obj(proto));
    let raw_family = cx.to_string(a[0])?;
    let d = arg(a,2);
    // The dictionary's members, in the order WebIDL reads them.
    let ascent = descriptor(cx,d,"ascentOverride","normal")?;
    let descent = descriptor(cx,d,"descentOverride","normal")?;
    let display = descriptor(cx,d,"display","auto")?;
    let features = descriptor(cx,d,"featureSettings","normal")?;
    let line_gap = descriptor(cx,d,"lineGapOverride","normal")?;
    let stretch = descriptor(cx,d,"stretch","normal")?;
    let style = descriptor(cx,d,"style","normal")?;
    let ranges = descriptor(cx,d,"unicodeRange","U+0-10FFFF")?;
    let variations = descriptor(cx,d,"variationSettings","normal")?;
    let weight = descriptor(cx,d,"weight","normal")?;
    // `width` and `stretch` are one descriptor; `width` wins.
    let width = option(cx,d,"width")?;
    let stretch = if width.is_undefined() { stretch } else { cx.to_string(width)?.to_string() };
    let is_buffer = a[1].as_obj().is_some_and(|o| cx.vm.is_buffer_source(o));
    let requests = if is_buffer { vec![] } else { css::parse_font_src_requests(&css::tokenize(&cx.to_string(a[1])?)) };
    let srcs: Vec<FontSrc> = requests.iter().map(|r| r.src.clone()).collect();
    let (family, family_text) = script_family(&raw_family);
    let (vm, h) = host_parts(cx)?;
    if h.fonts.faces.iter().filter(|f| !f.css_connected).count() >= h.config.max_fonts_per_document {
        return Err(h.dom_exception(vm,"QuotaExceededError","Document font limit reached"));
    }
    let weights = css::parse_face_weight(&css::tokenize(&weight));
    let styles = css::parse_face_style(&css::tokenize(&style));
    let widths = css::parse_face_width(&css::tokenize(&stretch));
    let unicode = css::parse_unicode_range_str(&ranges);
    let mode = css::FontDisplay::parse(&display);
    let parsed = [tag_settings(&features,false), tag_settings(&variations,true),
        percentage_descriptor(&ascent,true), percentage_descriptor(&descent,true), percentage_descriptor(&line_gap,true)];
    let valid = weights.is_some() && styles.is_some() && widths.is_some() && mode.is_some() && unicode.is_some()
        && parsed.iter().all(Option::is_some);
    // An invalid descriptor reads back as it was given.
    let [features,variations,ascent,descent,line_gap] = [(parsed[0].clone(),features),(parsed[1].clone(),variations),
        (parsed[2].clone(),ascent),(parsed[3].clone(),descent),(parsed[4].clone(),line_gap)].map(|(p,raw)| p.unwrap_or(raw));
    let ((weight_min,weight_max),weight_text) = weights.unwrap_or(((400,400),weight));
    let (italic,style_text) = styles.unwrap_or((false,style));
    let width_text = widths.unwrap_or(stretch);
    let mut source = candidates(&requests,&h.page.base,&h.page.sheet_url_referrers);
    let unicode_valid = unicode.is_some();
    let desc = ParsedFontFace { family:family.clone(),srcs,weight_min,weight_max,italic,
        display:mode.unwrap_or_default(),unicode_ranges:unicode.unwrap_or_default(),weight_text,style_text,width_text };
    let status = if !valid { Error } else if is_buffer {
        let budget = h.fonts.remaining_bytes(&h.config);
        let lim = FontLimits { max_input_bytes:budget,max_output_bytes:budget,..Default::default() };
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
    f.family_text = family_text;
    f.extra = Extra { features, variations, ascent, descent, line_gap, ..Extra::default() };
    if !unicode_valid { f.unicode_range_str = ranges; }
    f.display_str = display.to_ascii_lowercase();
    h.fonts.faces.push(f);
    Ok(obj)
}
#[derive(Clone, Copy)]
enum FaceAttr {
    Family, Weight, Style, Stretch, UnicodeRange, Display, Variant, FeatureSettings, VariationSettings,
    AscentOverride, DescentOverride, LineGapOverride, SizeAdjust,
}

/// A `FontFace` descriptor setter (CSS Font Loading 3 §2.3): an invalid value throws and
/// changes nothing; a face the renderer holds is published again under its new descriptors.
fn set_descriptor(cx:&mut JsContext,t:JsValue,a:&[JsValue],attr:FaceAttr) -> JsResult<JsValue> {
    let text = cx.to_string(arg(a,0))?.to_string();
    let (vm, h) = host_parts(cx)?;
    let i = h.face_index(vm,t)?;
    let tokens = css::tokenize(&text);
    let f = &mut h.fonts.faces[i];
    let valid = match attr {
        FaceAttr::Family => css::parse_font_family_name(&text).map(|family| {
            f.family_lower = family.to_ascii_lowercase();
            f.family_text.clone_from(&family);
            f.family = family;
        }),
        FaceAttr::Weight => css::parse_face_weight(&tokens).map(|((min,max),text)| {
            (f.weight_min,f.weight_max,f.weight_str) = (min,max,text);
        }),
        FaceAttr::Style => css::parse_face_style(&tokens).map(|(italic,text)| {
            (f.italic,f.style_str) = (italic,text);
        }),
        FaceAttr::Stretch => css::parse_face_width(&tokens).map(|text| f.stretch = text),
        FaceAttr::UnicodeRange => css::parse_unicode_range_str(&text).map(|ranges| {
            f.unicode_ranges = ranges.iter().map(|r| (r.start,r.end)).collect();
            f.unicode_range_str = unicode_text(f.unicode_ranges.iter().copied());
        }),
        FaceAttr::Display => css::FontDisplay::parse(&text).map(|_| f.display_str = text.to_ascii_lowercase()),
        FaceAttr::Variant => css::validate_declaration("font-variant",&text).map(|v| f.extra.variant = v),
        FaceAttr::FeatureSettings => tag_settings(&text,false).map(|v| f.extra.features = v),
        FaceAttr::VariationSettings => tag_settings(&text,true).map(|v| f.extra.variations = v),
        FaceAttr::AscentOverride => percentage_descriptor(&text,true).map(|v| f.extra.ascent = v),
        FaceAttr::DescentOverride => percentage_descriptor(&text,true).map(|v| f.extra.descent = v),
        FaceAttr::LineGapOverride => percentage_descriptor(&text,true).map(|v| f.extra.line_gap = v),
        FaceAttr::SizeAdjust => percentage_descriptor(&text,false).map(|v| f.extra.size_adjust = v),
    };
    if valid.is_none() { return Err(h.dom_exception(vm,"SyntaxError","Invalid font descriptor")); }
    h.republish_font(i);
    Ok(JsValue::UNDEFINED)
}
fn settle_face(cx:&mut JsContext,id:u64) -> JsResult<()> {
    let job = with_host(cx,|vm,h| {
        let Some(i) = h.fonts.index(id) else { return Ok(None) };
        let f = &mut h.fonts.faces[i];
        if !matches!(f.status,Loaded|Error) { return Ok(None); }
        let Some(cap) = f.loaded.as_mut().and_then(CachedPromise::take_resolvers) else { return Ok(None) };
        let value = if f.status == Error { Err(h.dom_exception(vm,h.fonts.faces[i].error,"Font could not be loaded")) }
            else { Ok(h.face_obj(vm,i)) };
        Ok(Some((cap,value)))
    })?;
    if let Some((cap,result)) = job {
        cap.root(cx);
        // A face that failed to load is no unhandled rejection: its `status` says so.
        if result.is_err() { crate::transform_stream_js::mark_handled(cx, cap.value())?; }
        cap.settle(cx,result)?;
    }
    Ok(())
}
fn face_loaded(cx:&mut JsContext,t:JsValue,start:bool) -> JsResult<JsValue> {
    let receiver = with_host(cx,|vm,h| {
        let i = h.face_index(vm,t)?;
        if start { h.start_font(i); }
        Ok((h.fonts.faces[i].id,h.fonts.faces[i].loaded))
    });
    // A promise-returning member rejects on a receiver that is no `FontFace`.
    let (id,cap) = match receiver {
        Ok(found) => found,
        Err(error) => return Capability::from_result(cx, Err(error)),
    };
    let cap = match cap {
        Some(c) => c,
        None => {
            let c = CachedPromise::new(cx)?;
            with_host(cx,|_,h| { let i = h.fonts.index(id).unwrap(); h.fonts.faces[i].loaded = Some(c); Ok(()) })?;
            c
        }
    };
    settle_face(cx,id)?;
    Ok(cap.value())
}

fn sync_set(cx:&mut JsContext,t:JsValue) -> JsResult<()> {
    with_host(cx,|vm,h| { h.receiver_id(vm,t,HostClass::FontFaceSet)?; h.reconcile_dom(); h.sync_css_faces(); Ok(()) })
}
fn membership(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    sync_set(cx, t)?;
    let (vm, h) = host_parts(cx)?;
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
}
fn remove_member(h: &mut WebHost, i: usize) {
    let f = &mut h.fonts.faces[i];
    f.in_set = false;
    if let Some(handle) = f.handle.take() {
        h.unpublish_font(handle);
    }
    h.sync_font_order();
}
/// `check()` and `load()`; the promise-returning `load()` rejects instead of throwing.
fn query(cx:&mut JsContext,t:JsValue,a:&[JsValue],load:bool) -> JsResult<JsValue> {
    let result = query_now(cx,t,a,load);
    if !load { return result; }
    result.or_else(|error| Capability::from_result(cx, Err(error)))
}
fn query_now(cx:&mut JsContext,t:JsValue,a:&[JsValue],load:bool) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("1 argument required, but only 0 present")); }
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
        Ok(cap.value())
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
        if h.fonts.loading { return Ok(None); }
        let Some(cap) = h.fonts.ready.as_mut().and_then(CachedPromise::take_resolvers) else { return Ok(None) };
        Ok(Some((cap,h.font_set(vm))))
    })?;
    if let Some((cap,set)) = pair {
        cap.root(cx);
        cap.settle(cx, Ok(set))?;
    }
    Ok(())
}
fn ready(cx:&mut JsContext,t:JsValue,_:&[JsValue]) -> JsResult<JsValue> {
    if let Err(error) = sync_set(cx,t) { return Capability::from_result(cx, Err(error)); }
    // Style the document first: text that needs a face not yet loaded starts it loading.
    let cap = with_host(cx,|_,h| { h.update_animated_styles(); h.sync_document_fonts_if_unloaded(); Ok(h.fonts.ready) })?;
    let cap = match cap {
        Some(c) => c,
        None => {
            let c = CachedPromise::new(cx)?;
            with_host(cx,|_,h| { h.fonts.ready = Some(c); Ok(()) })?;
            c
        }
    };
    settle_ready(cx)?;
    Ok(cap.value())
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
    let mut faces = members(cx,t)?;
    let (vm, h) = host_parts(cx)?;
    if entries {
        for face in &mut faces {
            *face = JsValue::from_obj(vm.new_array(vec![*face, *face]));
            vm.temp_roots.push(*face);
        }
    }
    Ok(value_iterator(vm, h, faces))
}
fn for_each(cx:&mut JsContext,t:JsValue,a:&[JsValue]) -> JsResult<JsValue> {
    let cb = arg(a,0);
    if !cx.vm.is_callable(cb) { return Err(cx.vm.type_error("Expected a callable")); }
    for f in members(cx,t)? { cx.call(cb,arg(a,1),&[f,f,t])?; }
    Ok(JsValue::UNDEFINED)
}
fn handler(cx:&mut JsContext,t:JsValue,kind:&str,value:Option<JsValue>) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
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
    let (vm, h) = host_parts(cx)?;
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
    install_metadata(vm,h);
    // `WorkerGlobalScope.fonts`: a worker's realm has no `document` to hold the set.
    if h.config.worker_scope.is_some() {
        accessor(vm,vm.global,"fonts",Some(|cx,_,_| with_host(cx,|vm,h| Ok(h.font_set(vm)))),None);
    }
    accessor(vm,h.bootstrap_root_proto("Document"),"fonts",Some(|cx,t,_| with_host(cx,|vm,h| {
        let n = h.node(vm,t,HostClass::Node)?;
        if !h.page.dom.node(n).is_some_and(|node| node.is_document()) { return Err(vm.type_error("Incompatible DOM receiver")); }
        h.reconcile_dom(); h.sync_css_faces();
        Ok(h.font_set(vm))
    })),None);
    let face = h.bootstrap_root_proto("FontFace");
    macro_rules! descriptor {
        ($name:literal,$field:ident,$attr:ident) => {
            accessor(vm,face,$name,Some(|cx,t,_| with_host(cx,|vm,h| {
                let i = h.face_index(vm,t)?;
                Ok(vm.new_string(&h.fonts.faces[i].$field))
            })),Some(|cx,t,a| set_descriptor(cx,t,a,FaceAttr::$attr)))
        };
    }
    macro_rules! extra {
        ($name:literal,$field:ident,$attr:ident) => {
            accessor(vm,face,$name,Some(|cx,t,_| with_host(cx,|vm,h| {
                let i = h.face_index(vm,t)?;
                Ok(vm.new_string(&h.fonts.faces[i].extra.$field))
            })),Some(|cx,t,a| set_descriptor(cx,t,a,FaceAttr::$attr)))
        };
    }
    descriptor!("family",family_text,Family); descriptor!("weight",weight_str,Weight); descriptor!("style",style_str,Style);
    descriptor!("stretch",stretch,Stretch); descriptor!("width",stretch,Stretch);
    descriptor!("unicodeRange",unicode_range_str,UnicodeRange); descriptor!("display",display_str,Display);
    extra!("variant",variant,Variant); extra!("featureSettings",features,FeatureSettings);
    extra!("variationSettings",variations,VariationSettings); extra!("ascentOverride",ascent,AscentOverride);
    extra!("descentOverride",descent,DescentOverride); extra!("lineGapOverride",line_gap,LineGapOverride);
    extra!("sizeAdjust",size_adjust,SizeAdjust);
    accessor(vm,face,"features",Some(|cx,t,_| face_part(cx,t,0,"FontFaceFeatures")),None);
    accessor(vm,face,"variations",Some(|cx,t,_| face_part(cx,t,1,"FontFaceVariations")),None);
    accessor(vm,face,"palettes",Some(|cx,t,_| face_part(cx,t,2,"FontFacePalettes")),None);
    accessor(vm,face,"status",Some(|cx,t,_| with_host(cx,|vm,h| {
        let i = h.face_index(vm,t)?;
        Ok(vm.new_string(h.fonts.faces[i].status.name()))
    })),None);
    accessor(vm,face,"loaded",Some(|cx,t,_| face_loaded(cx,t,false)),None);
    method(vm,face,"load",0,|cx,t,_| face_loaded(cx,t,true));
    let set = h.bootstrap_root_proto("FontFaceSet");
    accessor(vm,set,"size",Some(|cx,t,_| {
        sync_set(cx,t)?;
        with_host(cx,|_,h| Ok(JsValue::number(h.fonts.faces.iter().filter(|f| f.in_set).count() as f64)))
    }),None);
    accessor(vm,set,"status",Some(|cx,t,_| {
        sync_set(cx,t)?;
        with_host(cx,|vm,h| Ok(vm.new_string(if h.fonts.loading {"loading"} else {"loaded"})))
    }),None);
    accessor(vm,set,"ready",Some(ready),None);
    crate::js_host::named_methods!(vm, set, membership, "add": 1, "delete": 1, "has": 1, "clear": 0);
    method(vm,set,"check",1,|cx,t,a| query(cx,t,a,false));
    method(vm,set,"load",1,|cx,t,a| query(cx,t,a,true));
    method(vm,set,"entries",0,|cx,t,_| iterator(cx,t,true));
    method(vm,set,"values",0,|cx,t,_| iterator(cx,t,false));
    let values = own(vm,set,"values");
    vm.define_value(set,Atom::SYM_ITERATOR,values,PropFlags::HIDDEN);
    method(vm,set,"keys",0,|cx,t,_| iterator(cx,t,false));
    method(vm,set,"forEach",1,for_each);
    method(vm,set,"addEventListener",2,|cx,t,a| listen(cx,t,a,true));
    method(vm,set,"removeEventListener",2,|cx,t,a| listen(cx,t,a,false));
    method(vm,set,"dispatchEvent",1,|cx,t,a| dispatch(cx,t,arg(a,0)));
    crate::events_js::event_handlers!(vm, set, handler; "loading", "loadingdone", "loadingerror");
}
/// Settles what finished loading: the faces' `loaded`, the set's `load()` and `ready`.
fn notify(cx: &mut JsContext, ids: &[u64]) -> JsResult<()> {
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
    settle_ready(cx)
}

/// Fires the set's `loading`, `loadingdone` and `loadingerror` events. They come after the
/// promise reactions of the same loads, as a task queued behind them would.
fn fire_notices(cx: &mut JsContext, notices: VecDeque<Notice>) -> JsResult<()> {
    for Notice { kind, faces } in notices {
        let pair = with_host(cx,|vm,h| {
            let Some(obj) = h.fonts.set_obj else { return Ok(None) };
            if !h.fonts.listeners.iter().any(|l| l.kind == kind) { return Ok(None); }
            let objects = h.member_objects(vm,&faces);
            vm.temp_roots.extend_from_slice(&objects);
            let event = load_event(vm,h,kind,objects);
            Ok(Some((JsValue::from_obj(obj),event)))
        })?;
        if let Some((set,event)) = pair { dispatch(cx,set,event)?; }
    }
    Ok(())
}

/// A `FontFaceSetLoadEvent` of `kind` over `faces`.
fn load_event(vm: &mut Vm, h: &mut WebHost, kind: &str, faces: Vec<JsValue>) -> JsValue {
    let event = h.new_event(vm,"FontFaceSetLoadEvent",LiveEvent::new(kind,false,false,JsValue::UNDEFINED)).1;
    vm.temp_roots.push(event);
    set_fontfaces(vm,h,event,faces);
    event
}

/// The private slot of a `FontFaceSetLoadEvent` holding its frozen `fontfaces`.
fn fontfaces_slot(vm: &mut Vm, h: &WebHost) -> Option<Atom> {
    let proto = h.proto(vm,"FontFaceSetLoadEvent");
    own(vm,proto,"\0fontfaces").as_private_key()
}

fn set_fontfaces(vm: &mut Vm, h: &WebHost, event: JsValue, faces: Vec<JsValue>) {
    let (Some(slot),Some(obj)) = (fontfaces_slot(vm,h),event.as_obj()) else { return };
    let list = vm.new_array(faces);
    vm.freeze_object(list);
    vm.define_value(obj,slot,JsValue::from_obj(list),PropFlags::NONE);
}

/// `new FontFaceSetLoadEvent(type, { fontfaces })`.
pub(crate) fn construct_load_event(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let init = arg(a,1);
    let mut faces = Vec::new();
    if init.is_object() {
        let raw = cx.get_named(init,"fontfaces")?;
        if !raw.is_undefined() {
            let Some(list) = cx.iterable_to_list(raw)? else { return Err(cx.vm.type_error("fontfaces must be a sequence")) };
            for &face in &list {
                with_host(cx,|vm,h| h.face_index(vm,face).map(drop))?;
            }
            faces = list;
        }
    }
    let event = crate::events_js::construct_event(cx,a,"FontFaceSetLoadEvent")?;
    with_host(cx,|vm,h| { set_fontfaces(vm,h,event,faces); Ok(()) })?;
    Ok(event)
}

/// `FontFace.features`, `variations` and `palettes`: made on first read, then the same object.
/// The face's font file is not read for them, so the variation axes and palettes are empty.
fn face_part(cx: &mut JsContext, t: JsValue, slot: usize, class: &str) -> JsResult<JsValue> {
    with_host(cx,|vm,h| h.face_index(vm,t).map(drop))?;
    let cached = t.as_obj().and_then(|o| cx.vm.host_internal(o)).and_then(|s| s.get(slot).copied());
    if let Some(part) = cached.filter(|v| v.is_object()) { return Ok(part); }
    let part = with_host(cx,|vm,h| {
        let proto = h.proto(vm,class);
        Ok(JsValue::from_obj(match class {
            "FontFaceVariations" => vm.alloc_set(Some(proto)),
            "FontFacePalettes" => {
                let list = vm.new_array(vec![]);
                vm.set_object_proto(list,Some(proto));
                list
            }
            _ => vm.alloc_ordinary(Some(proto)),
        }))
    })?;
    if let Some(slots) = t.as_obj().and_then(|o| cx.vm.host_internal_mut(o)) {
        if slots.len() <= slot { slots.resize(slot + 1,JsValue::UNDEFINED); }
        slots[slot] = part;
    }
    Ok(part)
}

/// The members of the interfaces `FontFace` reaches its font's metadata by.
fn install_metadata(vm: &mut Vm, h: &WebHost) {
    let event = h.bootstrap_root_proto("FontFaceSetLoadEvent");
    let slot = vm.atoms.new_private("FontFaceSetLoadEvent fontfaces".into());
    let key = vm.atoms.intern("\0fontfaces");
    vm.define_value(event,key,JsValue::private_key(slot),PropFlags::HIDDEN);
    accessor(vm,event,"fontfaces",Some(|cx,t,_| with_host(cx,|vm,h| {
        let found = fontfaces_slot(vm,h).zip(t.as_obj()).and_then(|(slot,o)| vm.get_own(o,slot));
        match found {
            Some((SlotValue::Data(list),_)) => Ok(list),
            _ => Err(vm.type_error("Illegal invocation")),
        }
    })),None);

    // `FontFaceVariations` is a read-only setlike over the realm's own `Set` operations.
    let variations = h.bootstrap_root_proto("FontFaceVariations");
    // The set is always empty, so the iterating operations share one empty iterator.
    for name in ["keys","values","entries"] {
        method(vm,variations,name,0,|cx,_,_| with_host(cx,|vm,h| Ok(value_iterator(vm, h, Vec::new()))));
    }
    // Its members are its own functions (WebIDL), which call through to the realm's `Set` ones.
    method(vm,variations,"has",1,|cx,t,a| { let has = own(cx.vm,cx.vm.realm.collection_protos[1],"has"); cx.call(has,t,a) });
    method(vm,variations,"forEach",1,|cx,t,a| { let each = own(cx.vm,cx.vm.realm.collection_protos[1],"forEach"); cx.call(each,t,a) });
    accessor(vm,variations,"size",Some(|cx,t,_| {
        let size = cx.vm.atoms.intern("size");
        match cx.vm.get_own(cx.vm.realm.collection_protos[1],size) {
            Some((SlotValue::Accessor { get: Some(get), .. },_)) => cx.call(JsValue::from_obj(get),t,&[]),
            _ => Ok(JsValue::UNDEFINED),
        }
    }),None);
    let values = own(vm,variations,"values");
    vm.define_value(variations,Atom::SYM_ITERATOR,values,PropFlags::HIDDEN);

    for name in ["name","axisTag","minimumValue","maximumValue","defaultValue"] {
        accessor(vm,h.bootstrap_root_proto("FontFaceVariationAxis"),name,Some(|cx,_,_| Err(cx.vm.type_error("Illegal invocation"))),None);
    }
    for name in ["length","usableWithLightBackground","usableWithDarkBackground"] {
        accessor(vm,h.bootstrap_root_proto("FontFacePalette"),name,Some(|cx,_,_| Err(cx.vm.type_error("Illegal invocation"))),None);
    }
    accessor(vm,h.bootstrap_root_proto("FontFacePalettes"),"length",Some(|cx,t,_| {
        if !cx.vm.is_array(t) { return Err(cx.vm.type_error("Illegal invocation")); }
        cx.get_named(t,"length")
    }),None);
    // `iterable<...>` members are the array iteration ones, enumerable.
    let array = vm.realm.array_proto;
    for interface in ["FontFacePalette","FontFacePalettes"] {
        let proto = h.bootstrap_root_proto(interface);
        for name in ["keys","values","entries","forEach"] {
            let function = own(vm,array,name);
            let key = vm.atoms.intern(name);
            vm.define_value(proto,key,function,PropFlags::DEFAULT);
        }
        vm.define_value(proto,Atom::SYM_ITERATOR,JsValue::from_obj(vm.realm.array_values),PropFlags::HIDDEN);
    }
}

#[path = "fonts_load.rs"] mod fonts_load;
use fonts_load::{candidates, css_string};
