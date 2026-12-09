#![forbid(unsafe_code)]
//! CSS Values 5 §4.5.4 request URL modifiers on the pictures and sheets a page's CSS loads.
//!
//! A layer's `BackgroundImage::Url` holds the bare URL; the modifiers live in the computed
//! `background-image` / `mask-image` text. After each restyle the page swaps a modified layer's
//! URL for a *tagged key*, `<url>\0<modifiers>` (the `\0` before any `#fragment`, so a mask or
//! filter reference keeps its id), under which its own picture entry is fetched: requests that
//! differ in credentials, referrer or integrity never share a response. `getComputedStyle`
//! keeps reading the computed text, so the tag never shows. A `filter` reference is tagged
//! only while the layout build and the picture scan read it.
//!
//! An external sheet's modified URLs are rebased against the sheet here (the parser leaves
//! them as written), and every URL an external sheet names fetches with the sheet's URL as its
//! referrer (Referrer Policy §8.3, "CSS").

use super::*;
use crate::fetch_worker::{ResourceFetchOverride, ResourceOverrideKey};
use makepad_web_css::parser::{CssRule, Declaration};
use makepad_web_css::tokenizer::block_end;
use makepad_web_css::{parse_url_modifiers, parse_url_request, tokenize, PropId, Token, UrlRequestSpec};
use std::borrow::Cow;

const TAG: char = '\0';

/// The picture key of `raw` fetched with the `mods` request modifiers. The tag escapes the
/// parentheses, quotes and `#` of the modifiers, so a reader that stops at the first `)` or
/// splits at `#` still finds the whole URL and its fragment.
pub(crate) fn tagged_key(raw: &str, mods: &str) -> String {
    let mut tag = String::with_capacity(mods.len() + 8);
    for c in mods.chars() {
        match c {
            '%' | '(' | ')' | '#' | '"' | '\'' | '\\' => tag.push_str(&format!("%{:02X}", c as u32)),
            c => tag.push(c),
        }
    }
    match raw.split_once('#') {
        Some((doc, id)) => format!("{doc}{TAG}{tag}#{id}"),
        None => format!("{raw}{TAG}{tag}"),
    }
}

/// The modifiers a [`tagged_key`] tag escaped.
fn unescape_tag(tag: &str) -> String {
    let mut out = String::with_capacity(tag.len());
    let mut rest = tag;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        match rest.get(at + 1..at + 3).and_then(|hex| u8::from_str_radix(hex, 16).ok()).filter(u8::is_ascii) {
            Some(b) => { out.push(b as char); rest = &rest[at + 3..]; }
            None => { out.push('%'); rest = &rest[at + 1..]; }
        }
    }
    out + rest
}

/// The URL a picture key names and, for a tagged key, its request modifiers.
pub(crate) fn untag(key: &str) -> (Cow<'_, str>, Option<UrlRequestSpec>) {
    let Some((doc, rest)) = key.split_once(TAG) else { return (Cow::Borrowed(key), None) };
    let (mods, id) = match rest.split_once('#') {
        Some((mods, id)) => (mods, Some(id)),
        None => (rest, None),
    };
    let url = match id {
        Some(id) => Cow::Owned(format!("{doc}#{id}")),
        None => Cow::Borrowed(doc),
    };
    (url, parse_url_modifiers(&tokenize(&unescape_tag(mods))))
}

/// True when a computed image list may name a modified URL (a cheap screen before parsing).
fn may_have_modifiers(css: &str) -> bool {
    css.contains("cross-origin(") || css.contains("integrity(") || css.contains("referrer-policy(")
}

/// The modifiers `layer` (one computed image layer, `image-set()` and `image()` included)
/// gives the URL `raw`, in canonical order.
fn layer_modifiers(layer: &[Token], raw: &str) -> Option<String> {
    let mut i = 0;
    while i < layer.len() {
        if let Token::Function(name) = &layer[i] {
            if name.eq_ignore_ascii_case("url") || name.eq_ignore_ascii_case("src") {
                let end = block_end(layer, i).min(layer.len() - 1);
                if let Some(spec) = parse_url_request(&layer[i..=end]).filter(|s| s.has_modifiers() && s.url == raw) {
                    return Some(spec.modifiers_css());
                }
                i = end;
            }
        }
        i += 1;
    }
    None
}

/// The top-level comma-separated layers of a computed image list.
fn layers(tokens: &[Token]) -> Vec<&[Token]> {
    let (mut out, mut depth, mut start) = (Vec::new(), 0usize, 0);
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::Function(_) | Token::LeftParen | Token::LeftBracket | Token::LeftBrace => depth += 1,
            Token::RightParen | Token::RightBracket | Token::RightBrace => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                out.push(&tokens[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&tokens[start..]);
    out
}

/// Swaps each modified URL layer of `images` for its tagged key; `css` is the list's computed text.
fn tag_layers(images: &mut [BackgroundImage], css: &str) {
    let tokens = tokenize(css);
    for (image, layer) in images.iter_mut().zip(layers(&tokens)) {
        let BackgroundImage::Url(raw) = image else { continue };
        if raw.contains(TAG) {
            continue;
        }
        if let Some(mods) = layer_modifiers(layer, raw) {
            *raw = tagged_key(raw, &mods);
        }
    }
}

/// Tags the modified `background-image` and `mask-image` layers of one style. Cost: one
/// substring screen per style with extended properties; a tokenize only for a modified list.
pub(crate) fn tag_style(style: &mut makepad_web_css::ComputedStyle) {
    let bs = &mut style.box_style;
    let Some(ext) = bs.ext.as_deref() else { return };
    let bg = ext.extra(PropId::BackgroundImage).filter(|c| may_have_modifiers(c)).map(str::to_owned);
    let mask = ext.extra(PropId::MaskImage).filter(|c| may_have_modifiers(c)).map(str::to_owned);
    if let Some(css) = bg {
        tag_layers(&mut bs.background_images, &css);
    }
    if let (Some(css), Some(m)) = (mask, bs.mask.as_mut()) {
        tag_layers(&mut std::sync::Arc::make_mut(m).images, &css);
    }
}

/// Use document-absolute picture keys so two frames can resolve a relative URL independently.
pub(crate) fn tag_style_absolute(style: &mut makepad_web_css::ComputedStyle, base: &Url) {
    tag_style(style);
    let bs = &mut style.box_style;
    for image in bs.background_images.iter_mut().chain(bs.mask.iter_mut().flat_map(|m| &mut std::sync::Arc::make_mut(m).images)) {
        let BackgroundImage::Url(key) = image else { continue };
        let (raw, spec) = untag(key);
        if raw.is_empty() || raw.starts_with('#') { continue; }
        if let Ok(url) = Url::parse_with_base(&raw, base) {
            *key = match spec {
                Some(spec) => tagged_key(&url.to_string(), &spec.modifiers_css()),
                None => url.to_string(),
            };
        }
    }
}

/// A `filter` list with each modified reference written as its tagged key, `url("doc.svg#f"
/// <modifiers>)` as `url("doc.svg\0<modifiers>#f")`: the form the remote-document filter bridge
/// fetches and resolves. `None` when no reference has modifiers.
pub(crate) fn tag_filter(css: &str) -> Option<String> {
    if !may_have_modifiers(css) {
        return None;
    }
    let lower = css.to_ascii_lowercase();
    let (mut out, mut last, mut at) = (String::with_capacity(css.len()), 0, 0);
    while let Some(open) = lower[at..].find("url(").map(|i| i + at) {
        let Some(end) = call_end(css, open + 4) else { break };
        at = end;
        let Some(spec) = parse_url_request(&tokenize(&css[open..end])).filter(UrlRequestSpec::has_modifiers) else { continue };
        out.push_str(&css[last..open]);
        if spec.url.is_empty() || spec.url.starts_with('#') {
            out.push_str(&UrlRequestSpec { url: spec.url, ..Default::default() }.css());
        } else {
            out.push_str(&format!("url(\"{}\")", tagged_key(&spec.url, &spec.modifiers_css())));
        }
        last = end;
    }
    (last > 0).then(|| out + &css[last..])
}

/// The byte index after the `)` that closes a function whose arguments start at `from`,
/// past quoted strings and nested parentheses.
pub(crate) fn call_end(css: &str, from: usize) -> Option<usize> {
    let (mut depth, mut quote) = (1u32, None);
    let mut chars = css[from..].char_indices();
    while let Some((i, c)) = chars.next() {
        match (quote, c) {
            (Some(_), '\\') => { chars.next(); }
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(from + i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Rebases the modified `url("…" <modifiers>)` and `src("…")` URLs of an external sheet
/// against `base` (CSS Values 4 §4.5: empty and fragment-only URLs stay as written) and
/// records `base` as the referrer of every URL the sheet names. Custom properties keep their
/// URLs as written, as the parser's rebase does.
pub(crate) fn rebase_sheet_urls(rules: &mut [CssRule], base: &Url, referrers: &mut HashMap<String, Url>) {
    for rule in rules {
        match rule {
            CssRule::Style(r) => declarations(&mut r.declarations, base, referrers),
            CssRule::FontFace(r) => declarations(&mut r.declarations, base, referrers),
            CssRule::Media(r) => rebase_sheet_urls(&mut r.rules, base, referrers),
            CssRule::Supports(r) => rebase_sheet_urls(&mut r.rules, base, referrers),
            CssRule::Container(r) => rebase_sheet_urls(&mut r.rules, base, referrers),
            CssRule::LayerBlock(r) => rebase_sheet_urls(&mut r.rules, base, referrers),
            CssRule::Scope(r) => rebase_sheet_urls(&mut r.rules, base, referrers),
            CssRule::Keyframes(r) => {
                for frame in &mut r.keyframes {
                    declarations(&mut frame.declarations, base, referrers);
                }
            }
            CssRule::Import(_) | CssRule::LayerStatement(_) | CssRule::Property(_) => {}
        }
    }
}

fn declarations(list: &mut [Declaration], base: &Url, referrers: &mut HashMap<String, Url>) {
    for decl in list.iter_mut().filter(|d| !d.name.starts_with("--")) {
        let value = &mut decl.value;
        let mut i = 0;
        while i < value.len() {
            let at = match &value[i] {
                Token::Url(_) => Some(i),
                Token::Function(name) if name.eq_ignore_ascii_case("url") || name.eq_ignore_ascii_case("src") => {
                    let first = i + 1 + value[i + 1..].iter().take_while(|t| **t == Token::Whitespace).count();
                    matches!(value.get(first), Some(Token::String(_))).then_some(first)
                }
                _ => None,
            };
            if let Some(Token::Url(url) | Token::String(url)) = at.map(|at| &mut value[at]) {
                if !url.is_empty() && !url.starts_with('#') {
                    if let Ok(absolute) = Url::parse_with_base(url, base) {
                        *url = absolute.to_string();
                        referrers.entry(url.clone()).or_insert_with(|| base.clone());
                    }
                }
            }
            i += 1;
        }
    }
}

impl WebHost {
    /// Tags the modified image layers of every style of the last restyle.
    pub(super) fn tag_modified_images(&mut self) {
        let s = &mut self.styles;
        for style in s.elements.values_mut().chain(s.before.values_mut()).chain(s.after.values_mut()).chain(s.marker.values_mut()) {
            tag_style(style);
        }
    }

    /// Runs `f` with each style's modified `filter` references written as tagged keys
    /// ([`tag_filter`]), for the layout build and the picture scan; `getComputedStyle` and
    /// animations read the text as computed, so it is put back after. Cost: one field check per
    /// style, a scan only of a filter list that names a modifier.
    pub(super) fn with_tagged_filters<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        /// Puts the computed filter text back when `f` returns and when it unwinds.
        struct Restore<'a> { host: &'a mut WebHost, saved: Vec<(usize, NodeId, String)> }
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                let s = &mut self.host.styles;
                for (kind, node, css) in std::mem::take(&mut self.saved) {
                    let map = [&mut s.elements, &mut s.before, &mut s.after, &mut s.marker].into_iter().nth(kind);
                    if let Some(ext) = map.and_then(|m| m.get_mut(&node)).and_then(|st| st.box_style.ext.as_deref_mut()) {
                        ext.filter_css = Some(css);
                    }
                }
            }
        }
        let mut saved = Vec::new();
        let s = &mut self.styles;
        for (kind, map) in [&mut s.elements, &mut s.before, &mut s.after, &mut s.marker].into_iter().enumerate() {
            for (&node, style) in map.iter_mut() {
                let Some(ext) = style.box_style.ext.as_deref_mut() else { continue };
                let Some(tagged) = ext.filter_css.as_deref().and_then(tag_filter) else { continue };
                saved.extend(ext.filter_css.replace(tagged).map(|css| (kind, node, css)));
            }
        }
        let guard = Restore { host: self, saved };
        f(&mut *guard.host)
    }

    /// The picture entry of a CSS image at `url`, fetched with the request modifiers of
    /// `spec` and, for a URL an external sheet names, that sheet as its referrer.
    pub(crate) fn request_css_image(&mut self, url: Url, spec: Option<&UrlRequestSpec>) -> usize {
        self.request_css_image_in(self.page.doc, url, spec)
    }

    pub(crate) fn request_css_image_in(&mut self, doc: NodeId, url: Url, spec: Option<&UrlRequestSpec>) -> usize {
        let referrer = self.page.sheet_url_referrers.get(&url.to_string()).cloned();
        let fetch = ResourceFetchOverride::from_spec(spec, referrer);
        let cors = fetch.cors.unwrap_or(CorsSetting::NoCors);
        self.request_image_with(doc, url, cors, fetch)
    }

    /// [`Self::request_image_for`] with what CSS request modifiers change about the fetch: an
    /// entry is shared only by requests that agree on them too. A `data:` URL with integrity
    /// metadata goes through the worker, which checks its bytes before decoding them.
    pub(crate) fn request_image_with(&mut self, doc: NodeId, url: Url, cors: CorsSetting, fetch: ResourceFetchOverride) -> usize {
        let url_key = url.to_string();
        let key = (self.document_origin(doc).to_string(), url_key.clone(), super::cors_key(cors), fetch.cache_key());
        if let Some(&idx) = self.page.image_keys.get(&key) {
            return idx;
        }
        let idx = self.page.pictures.states.len();
        self.page.pictures.states.push(ImageState::Pending);
        self.page.image_keys.insert(key, idx);
        self.page.image_urls.entry(url_key).or_insert(idx);
        self.page.image_meta.insert(idx, (doc, cors));
        let checked = fetch.integrity.is_some();
        let inline = if checked { None } else { crate::fetch_worker::decode_data_picture(&url) };
        let Some(result) = inline else {
            if !fetch.is_empty() {
                self.worker.set_override(ResourceOverrideKey::Image(idx as u64), fetch);
            }
            self.actions.push(HostAction::Resource(ResourceKind::Image { key: idx as u64 }, url));
            return idx;
        };
        let state = match result {
            Ok(payload) => {
                let (state, op) = crate::media_js::decoded_picture_state(self, idx, payload);
                self.events_out.extend(op.map(crate::RuntimeEvent::Resource));
                state
            }
            Err(_) => ImageState::Failed,
        };
        self.page.pictures.states[idx] = state;
        idx
    }
}
