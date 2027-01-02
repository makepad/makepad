#![forbid(unsafe_code)]
//! The `StyleSheet` interface (CSSOM §6.1) that `CSSStyleSheet` extends, and `MediaList`
//! (§4.1) on style sheets and on `@media` and `@import` rules.
//!
//! The interfaces are WebIDL wrappers written in script, evaluated the first time a page
//! touches one of them, like the Typed OM ones. A rule's media list reads and writes the
//! rule's prelude; a sheet's reads its owner's `media` attribute, the one the cascade
//! matches, until script replaces it.

use super::*;
use crate::js_host::prop;
use makepad_js::{Atom, PropFlags};
use makepad_web_css::media::{Condition, MediaQueryList};
use makepad_web_css::tokenizer::{serialize, tokenize, Token};
use makepad_web_net::Url;

/// The prelude closes over the native hooks, once per document.
const PRELUDE_DONE: &str = "StyleSheetsPrelude";

/// Interface members the prelude replaces: the first use runs it, then calls or reads the
/// replacement, so the interface has its WebIDL shape before the prelude has run.
macro_rules! lazy_members {
    ($vm:expr, $obj:expr, $owner:literal, get: [$($get:literal),*], put: [$($put:literal),*], call: [$($call:literal / $len:literal),*]) => {
        $( accessor($vm, $obj, $get, Some(|cx, t, _| { run_prelude(cx)?; prop(cx, t, $get) }), None); )*
        $( accessor($vm, $obj, $put, Some(|cx, t, _| { run_prelude(cx)?; prop(cx, t, $put) }),
            Some(|cx, t, a| { run_prelude(cx)?; set_prop(cx, t, $put, arg(a, 0)) })); )*
        $( method($vm, $obj, $call, $len, |cx, t, a| {
            run_prelude(cx)?;
            let replaced = with_host(cx, |vm, h| { let owner = h.proto(vm, $owner); Ok(own(vm, owner, $call)) })?;
            cx.call(replaced, t, a)
        }); )*
    };
}

fn set_prop(cx: &mut JsContext, t: JsValue, key: &str, value: JsValue) -> JsResult<JsValue> {
    let key = cx.vm.atoms.intern(key);
    cx.set_v(t, key, value)?;
    Ok(JsValue::UNDEFINED)
}

pub(super) fn install(vm: &mut Vm, h: &mut WebHost) {
    let media = crate::js_host::nonconstructible(vm, h, "MediaList", "");
    lazy_members!(vm, media, "MediaList", get: ["length"], put: ["mediaText"],
        call: ["item" / 1, "appendMedium" / 1, "deleteMedium" / 1, "toString" / 0]);
    vm.define_value(media, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
    // `StyleSheet` is the base of `CSSStyleSheet`.
    let base = crate::js_host::nonconstructible(vm, h, "StyleSheet", "");
    let sheet = h.bootstrap_root_proto("CSSStyleSheet");
    for key in ["ownerNode"] {
        let key = vm.atoms.intern(key);
        super::move_member(vm, sheet, base, key);
    }
    vm.set_object_proto(sheet, Some(base));
    let sheet_ctor = own(vm, sheet, "constructor").as_obj().expect("CSSStyleSheet interface object");
    let base_ctor = own(vm, base, "constructor").as_obj();
    vm.set_object_proto(sheet_ctor, base_ctor);
    lazy_members!(vm, base, "StyleSheet", get: ["type", "href", "title", "parentStyleSheet"], put: ["media"], call: []);
    lazy_members!(vm, sheet, "CSSStyleSheet", get: ["ownerRule"], put: [], call: []);
    // The very first use can be a write, before the lazy prelude has run.
    accessor(vm, base, "disabled", Some(|cx, t, _| disabled(cx, t, None)),
        Some(|cx, t, a| disabled(cx, t, Some(arg(a, 0)))));
}

/// For a `<link>` owner, its fetched sheet and cache key (`None` until it loads).
pub(super) fn link_sheet(h: &WebHost, n: NodeId) -> Option<Option<(String, &crate::page::ExternalSheet)>> {
    let e = h.page.dom.element_data(n).filter(|e| e.is_html("link"))?;
    let url = e.attr("href").and_then(|href| Url::parse_with_base(href, &h.page.base).ok());
    Some(url.and_then(|url| {
        let request = crate::fetch_worker::ResourceFetchOverride::for_link(e);
        let key = crate::page::sheet_key(&url, request.as_ref());
        h.external_sheet(Some(n), &key).map(|sheet| (key, sheet.as_ref()))
    }))
}

/// CSSOM §6.1: the rules of a cross-origin sheet fetched without CORS stay hidden.
pub(super) fn check_origin_clean(vm: &mut Vm, h: &mut WebHost, owner: SheetOwner) -> JsResult<()> {
    let SheetOwner::Element(n) = owner else { return Ok(()) };
    let Some(Some((_, sheet))) = link_sheet(h, n) else { return Ok(()) };
    let clean = sheet.base.scheme() == "data" || h.page.dom.element_data(n).is_some_and(|e| e.attr("crossorigin").is_some())
        || sheet.base.origin().same_origin(&h.page.url.origin());
    if clean { Ok(()) } else { Err(h.dom_exception(vm, "SecurityError", "The style sheet's rules are cross-origin")) }
}

impl WebHost {
    /// `doc`, or for the document of template contents the one that owns the templates.
    fn sheet_document(&self, doc: NodeId) -> NodeId {
        self.documents.template_docs.iter().find(|&(&owner, &inert)| inert == doc && owner != doc).map_or(doc, |(&owner, _)| owner)
    }

    /// Whether the document or shadow root `tree` may adopt the constructed sheet `id`.
    pub(crate) fn may_adopt_sheet(&self, tree: NodeId, id: u64) -> bool {
        let document = self.sheet_document(self.owner_document(tree));
        self.shadow.sheets.get(&id).is_some_and(|sheet| !sheet.imported && self.sheet_document(sheet.document) == document)
    }

    /// Shadow trees under `node` drop their adopted sheets when they go to another document.
    /// Costs nothing while no tree holds any.
    pub(crate) fn drop_adopted_sheets(&mut self, node: NodeId, from: NodeId, to: NodeId) {
        if self.shadow.shadow_adopted.is_empty() || self.sheet_document(from) == self.sheet_document(to) { return; }
        for n in crate::custom_elements_js::shadow_including(&self.page.dom, node) {
            self.shadow.engines_dirty |= self.shadow.shadow_adopted.remove(&n).is_some();
        }
    }
}

pub(super) struct ImportParts {
    pub url: String,
    pub supports: Option<String>,
}

/// The URL and `supports()` condition an `@import` rule names, whether or not they apply.
pub(super) fn import_rule(rule: &TopRule) -> Option<ImportParts> {
    if !matches!(rule.kind, RuleKind::Import { .. }) { return None; }
    let tokens = tokenize(&rule.text);
    let url = tokens.iter().find_map(|t| match t {
        Token::Url(url) | Token::String(url) => Some(url.to_string()),
        _ => None,
    })?;
    let supports = tokens.iter().position(|t| matches!(t, Token::Function(f) if f.eq_ignore_ascii_case("supports")))
        .map(|start| {
            let inner = &tokens[start + 1..];
            let mut depth = 0usize;
            let end = inner.iter().position(|t| match t {
                Token::Function(_) | Token::LeftParen => { depth += 1; false }
                Token::RightParen if depth == 0 => true,
                Token::RightParen => { depth -= 1; false }
                _ => false,
            }).unwrap_or(inner.len());
            serialize(&inner[..end]).trim().to_owned()
        });
    Some(ImportParts { url, supports })
}

/// `CSSImportRule.styleSheet`, one per rule: the sheet fetched for it, or `null` when its
/// `supports()` condition fails.
pub(super) fn imported_sheet(vm: &mut Vm, h: &mut WebHost, wrapper: JsValue, owner: SheetOwner, rule: &TopRule) -> JsValue {
    let cached = internal(vm, wrapper, STYLE_SLOT);
    if cached.as_obj().is_some() { return cached; }
    let Some(import) = import_rule(rule) else { return JsValue::NULL };
    if import.supports.as_deref().is_some_and(|s| !eval_supports_str(s) && !eval_supports_str(&format!("({s})"))) {
        return JsValue::NULL;
    }
    let referrer = match owner {
        SheetOwner::Element(n) => link_sheet(h, n).flatten().map(|(_, sheet)| sheet.base.clone()),
        SheetOwner::Constructed(id) => h.shadow.sheets.get(&id).and_then(|s| s.base_url.clone()),
    };
    let url = Url::parse_with_base(&import.url, referrer.as_ref().unwrap_or(&h.page.base)).ok();
    // Request modifiers extend the cache key past the URL.
    let text = url.as_ref().and_then(|url| {
        let key = url.to_string();
        h.page.sheet_cache.get(&key).or_else(|| {
            let prefix = format!("{key}\u{0}");
            h.page.sheet_cache.iter().find(|(k, _)| k.starts_with(&prefix)).map(|(_, sheet)| sheet)
        }).map(|sheet| sheet.text.clone())
    }).unwrap_or_default();
    let id = h.fresh_id();
    let parsed = crate::view_transitions_css::parse_stylesheet(&text);
    h.shadow.sheets.insert(id, crate::shadow_js::ConstructedSheet {
        disabled: false, raw_css: text, parsed, base_url: url, generation: 0, imported: true, document: h.page.doc,
    });
    let proto = h.proto(vm, "CSSStyleSheet");
    let sheet = h.alloc_with_proto(vm, HostClass::ConstructedStyleSheet, proto, id, vec![wrapper]);
    set_internal(vm, wrapper, STYLE_SLOT, sheet);
    sheet
}

/// `(sheet)`: for an imported sheet `[href, ownerRule, parentStyleSheet]`, else `null`.
fn import_info(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let t = arg(a, 0);
    let (vm, h) = host_parts(cx)?;
    let Some(id) = h.try_id(vm, t, HostClass::ConstructedStyleSheet) else { return Ok(JsValue::NULL) };
    let Some(sheet) = h.shadow.sheets.get(&id).filter(|s| s.imported) else { return Ok(JsValue::NULL) };
    let href = sheet.base_url.as_ref().map(Url::to_string);
    let rule = internal(vm, t, 0);
    // A rule deleted from its sheet no longer has a parent.
    let (_, path) = rule_location(vm, h, rule)?;
    let parent = if path.contains(&rule_index(u64::MAX)) { JsValue::NULL } else { parent_sheet(vm, h, rule) };
    let href = href.map_or(JsValue::NULL, |href| vm.new_string(&href));
    Ok(JsValue::from_obj(vm.new_array(vec![href, rule, parent])))
}

fn disabled(cx: &mut JsContext, t: JsValue, set: Option<JsValue>) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let value = set.map(|v| vm.truthy(v));
    if let Some(id) = h.try_id(vm, t, HostClass::ConstructedStyleSheet) {
        let Some(sheet) = h.shadow.sheets.get_mut(&id) else { return Err(vm.type_error("Illegal invocation")) };
        let Some(value) = value else { return Ok(JsValue::from_bool(sheet.disabled)) };
        if sheet.disabled != value {
            sheet.disabled = value;
            h.adopted_sheet_changed(id);
        }
    } else {
        let n = h.node(vm, t, HostClass::CssStyleSheet)?;
        let Some(value) = value else { return Ok(JsValue::from_bool(h.sheet_off(n))) };
        let was = h.sheet_off(n);
        if value {
            h.shadow.disabled_sheets.insert(n);
            h.shadow.enabled_sheets.remove(&n);
        } else {
            h.shadow.disabled_sheets.remove(&n);
            h.shadow.enabled_sheets.insert(n);
        }
        if h.sheet_off(n) != was {
            let root = h.page.dom.subtree_root(n);
            if root == h.page.doc {
                h.page.sheets_changed = true;
            } else if h.page.dom.shadow_host(root).is_some() {
                h.shadow.shadow_sheets_changed = true;
            } else if let Some(frame) = h.frames.frame_of_doc(root).and_then(|f| h.frames.by_iframe.get_mut(&f)) {
                frame.render.generation = None;
            }
            h.dirty.style = true;
        }
    }
    Ok(JsValue::UNDEFINED)
}

/// The `media` accessor of the rule interfaces, replaced by the prelude.
pub(super) fn install_rule_media(vm: &mut Vm, h: &WebHost) {
    lazy_members!(vm, h.bootstrap_root_proto("CSSMediaRule"), "CSSMediaRule", get: [], put: ["media"], call: []);
    lazy_members!(vm, h.bootstrap_root_proto("CSSImportRule"), "CSSImportRule", get: [], put: ["media"], call: []);
}

fn run_prelude(cx: &mut JsContext) -> JsResult<()> {
    let doc = with_host(cx, |vm, h| Ok(crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc)))?;
    if with_host(cx, |_, h| Ok(h.frames.frame_protos.contains_key(&(doc, PRELUDE_DONE))))? {
        return Ok(());
    }
    let vm = &mut *cx.vm;
    let hooks = vm.alloc_ordinary(None);
    let normalize = vm.new_native_fn("normalize", 1, |cx, _, a| {
        let text = cx.to_string(arg(a, 0))?.to_string();
        let items = media_queries(&text).iter().map(|q| cx.vm.new_string(q)).collect();
        Ok(JsValue::from_obj(cx.vm.new_array(items)))
    }, false);
    field(vm, hooks, "normalize", JsValue::from_obj(normalize));
    let read = vm.new_native_fn("ruleMedia", 1, rule_media, false);
    field(vm, hooks, "ruleMedia", JsValue::from_obj(read));
    let write = vm.new_native_fn("setRuleMedia", 2, set_rule_media, false);
    field(vm, hooks, "setRuleMedia", JsValue::from_obj(write));
    let imported = vm.new_native_fn("importInfo", 1, import_info, false);
    field(vm, hooks, "importInfo", JsValue::from_obj(imported));
    let hooks = cx.root(JsValue::from_obj(hooks));
    with_host(cx, |vm, h| {
        let hooks = hooks.as_obj().expect("hooks object");
        for (key, owner) in [("mediaList", "MediaList"), ("styleSheet", "StyleSheet"), ("cssStyleSheet", "CSSStyleSheet"),
            ("mediaRule", "CSSMediaRule"), ("importRule", "CSSImportRule")] {
            let proto = h.proto(vm, owner);
            field(vm, hooks, key, JsValue::from_obj(proto));
        }
        // Marked first: the prelude's own definitions must not run it again.
        let done = h.proto(vm, "StyleSheet");
        h.frames.frame_protos.insert((doc, PRELUDE_DONE), done);
        Ok(())
    })?;
    let install = crate::cache_js::compile_function(cx, PRELUDE, "style-sheets")?;
    cx.call(JsValue::from_obj(install), JsValue::UNDEFINED, &[hooks]).map(|_| ())
}

/// `(rule)`: the media query list text of an `@media` or `@import` rule, else `null`.
fn rule_media(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let tree = RuleTree::read(vm, h, arg(a, 0))?;
    Ok(match tree.rule().map(|r| (&r.kind, &r.prelude)) {
        Some((RuleKind::Media, prelude)) => vm.new_string(media_prelude(prelude)),
        Some((RuleKind::Import { media, .. }, _)) => vm.new_string(&media.join(", ")),
        _ => JsValue::NULL,
    })
}

/// `(rule, text)`: rewrites an `@media` rule's query list; `false` for other rules.
fn set_rule_media(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(a, 1))?;
    let result = with_host(cx, |vm, h| {
        let mut tree = RuleTree::read(vm, h, arg(a, 0))?;
        if !tree.rule().is_some_and(|r| matches!(r.kind, RuleKind::Media)) {
            return Ok(JsValue::from_bool(false));
        }
        let prelude = if text.is_empty() { "@media".to_owned() } else { format!("@media {text}") };
        tree.edit(h, |r| r.prelude = prelude);
        Ok(JsValue::from_bool(true))
    })?;
    crate::observers_js::mutated(cx, result)
}

/// The query list of an `@media` rule prelude, which keeps its at-keyword.
pub(super) fn media_prelude(prelude: &str) -> &str {
    let p = prelude.trim_start();
    p.get(..6).filter(|k| k.eq_ignore_ascii_case("@media")).map_or(p, |_| &p[6..]).trim()
}

/// CSSOM §4.1 "parse a media query list", each query serialized (§4.2): an invalid one is
/// `not all`; blank text is the empty list.
pub(crate) fn media_queries(text: &str) -> Vec<String> {
    let tokens = tokenize(text);
    if tokens.iter().all(|t| matches!(t, Token::Whitespace)) {
        return Vec::new();
    }
    let mut queries = Vec::new();
    let (mut depth, mut start) = (0usize, 0);
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::Function(_) | Token::LeftParen | Token::LeftBracket | Token::LeftBrace => depth += 1,
            Token::RightParen | Token::RightBracket | Token::RightBrace => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                queries.push(media_query(&tokens[start..i]));
                start = i + 1;
            }
            _ => {}
        }
    }
    queries.push(media_query(&tokens[start..]));
    queries
}

/// One media query's serialization: identifiers lowercased, whitespace collapsed, none
/// inside parentheses, `name: value` features; `not all` when it does not parse.
fn media_query(tokens: &[Token]) -> String {
    let MediaQueryList { queries } = makepad_web_css::parse_media_query_list(tokens);
    if queries.len() != 1 || matches!(queries[0].condition, Some(Condition::Invalid)) {
        return "not all".into();
    }
    // CSSOM §4.2: `all and` is left out before a condition.
    let mut tokens = tokens.iter().skip_while(|t| matches!(t, Token::Whitespace)).peekable();
    let word = |t: Option<&&Token>, w: &str| matches!(t, Some(Token::Ident(s)) if s.eq_ignore_ascii_case(w));
    let mut rest = tokens.clone();
    if word(rest.next().as_ref(), "all") {
        while rest.next_if(|t| matches!(t, Token::Whitespace)).is_some() {}
        if word(rest.next().as_ref(), "and") { tokens = rest; }
    }
    let mut out = String::new();
    let mut space = false;
    let mut open = 0usize;
    while let Some(t) = tokens.next() {
        match t {
            Token::Function(_) | Token::LeftParen => open += 1,
            Token::RightParen => open = open.saturating_sub(1),
            _ => {}
        }
        let text = match t {
            Token::Whitespace => { space = true; continue; }
            // Custom property names keep their case.
            Token::Ident(s) if s.starts_with("--") => serialize(&[Token::Ident(s.clone())]),
            Token::Ident(s) => serialize(&[Token::Ident(s.to_ascii_lowercase().into())]),
            Token::Function(s) => format!("{}(", s.to_ascii_lowercase()),
            // A `<ratio>`'s slash has a space on each side.
            Token::Delim('/') if out.ends_with(|c: char| c.is_ascii_digit())
                && tokens.clone().find(|t| !matches!(t, Token::Whitespace)).is_some_and(|t| matches!(t, Token::Number { .. })) => {
                out.push_str(" /");
                space = true;
                continue;
            }
            Token::Dimension { value, unit, is_integer, has_sign } => serialize(&[Token::Dimension {
                value: *value, unit: unit.to_ascii_lowercase().into(), is_integer: *is_integer, has_sign: *has_sign,
            }]),
            Token::Colon => { out.push(':'); space = true; continue; }
            other => serialize(std::slice::from_ref(other)),
        };
        let opens = out.ends_with('(') || out.is_empty();
        if space && !opens && !matches!(t, Token::RightParen) {
            out.push(' ');
        }
        space = false;
        out.push_str(&text);
    }
    // Blocks still open at the end close there (CSS Syntax 3 §5.4).
    out.push_str(&")".repeat(open));
    out
}

const PRELUDE: &str = r##"((hooks) => {
'use strict';
const named = (kind, name, f) => Object.defineProperty(f, 'name', { value: `${kind} ${name}`, configurable: true });
const accessor = (o, name, get, set) => Object.defineProperty(o, name, {
  get: named('get', name, get), set: set && named('set', name, set), enumerable: true, configurable: true });
const methods = (o, m) => {
  for (const k of Object.keys(m)) Object.defineProperty(o, k, { value: m[k], writable: true, enumerable: true, configurable: true });
};

// MediaList (CSSOM §4.1). Each list reads its queries from a source: an @media rule's
// prelude, or an owner's media attribute until script writes the list.
const SOURCES = new WeakMap();
const source = o => {
  const s = SOURCES.get(o);
  if (!s) throw new TypeError('Illegal invocation');
  return s;
};
const isIndex = k => typeof k === 'string' && k !== '' && String(k >>> 0) === k && k !== '4294967295';
const MediaListPrototype = hooks.mediaList;
function mediaList(src) {
  const list = new Proxy(Object.create(MediaListPrototype), {
    get: (t, k, r) => isIndex(k) ? src.read()[+k] : Reflect.get(t, k, r),
    has: (t, k) => isIndex(k) ? +k < src.read().length : Reflect.has(t, k),
    ownKeys: t => src.read().map((_, i) => String(i)).concat(Reflect.ownKeys(t)),
    getOwnPropertyDescriptor(t, k) {
      if (!isIndex(k)) return Reflect.getOwnPropertyDescriptor(t, k);
      const q = src.read();
      return +k < q.length ? { value: q[+k], writable: false, enumerable: true, configurable: true } : undefined;
    },
    set: (t, k, v, r) => !isIndex(k) && Reflect.set(t, k, v, r),
    defineProperty: (t, k, d) => !isIndex(k) && Reflect.defineProperty(t, k, d),
  });
  SOURCES.set(list, src);
  return list;
}
// A source over `read()`, the list text, and `write(text)`, false when the text cannot
// be written back; the list then keeps the queries itself.
const backed = (read, write) => {
  let own = null;
  return {
    read: () => own ? own.slice() : hooks.normalize(read() ?? ''),
    write: q => { own = write(q.join(', ')) ? null : q; },
  };
};
const required = (args, name) => {
  if (!args.length) throw new TypeError(`MediaList.${name} requires 1 argument`);
};
const one = medium => {
  const q = hooks.normalize(String(medium));
  return q.length === 1 ? q[0] : null;
};
accessor(MediaListPrototype, 'mediaText', function () { return source(this).read().join(', '); },
  function (v) { source(this).write(v === null ? [] : hooks.normalize(String(v))); });
accessor(MediaListPrototype, 'length', function () { return source(this).read().length; });
methods(MediaListPrototype, {
  item(index) {
    const s = source(this);
    required(arguments, 'item');
    return s.read()[Number(index) >>> 0] ?? null;
  },
  appendMedium(medium) {
    const s = source(this);
    required(arguments, 'appendMedium');
    const m = one(medium);
    const q = s.read();
    if (m !== null && !q.includes(m)) s.write([...q, m]);
  },
  deleteMedium(medium) {
    const s = source(this);
    required(arguments, 'deleteMedium');
    const m = one(medium);
    if (m === null) return;
    const q = s.read();
    const kept = q.filter(x => x !== m);
    if (kept.length === q.length) throw new DOMException('The medium is not in the list', 'NotFoundError');
    s.write(kept);
  },
  toString() { return source(this).read().join(', '); },
});

// StyleSheet (CSSOM §6.1), the base of CSSStyleSheet.
const P = hooks.styleSheet;
const ownerNode = Object.getOwnPropertyDescriptor(P, 'ownerNode').get;
const SHEET_MEDIA = new WeakMap();
accessor(P, 'type', function () { ownerNode.call(this); return 'text/css'; });
accessor(P, 'href', function () {
  const o = ownerNode.call(this);
  const imported = hooks.importInfo(this);
  if (imported) return imported[0];
  return o && o.localName === 'link' && o.namespaceURI === 'http://www.w3.org/1999/xhtml' ? o.href : null;
});
accessor(P, 'parentStyleSheet', function () { ownerNode.call(this); return hooks.importInfo(this)?.[2] ?? null; });
accessor(P, 'title', function () {
  const o = ownerNode.call(this);
  // A sheet outside the document tree has no title (CSSOM §6.1.1).
  return (o && o.getRootNode() === o.ownerDocument && o.getAttribute('title')) || null;
});
accessor(P, 'media', function () {
  ownerNode.call(this);
  const imported = hooks.importInfo(this);
  if (imported) return imported[1].media;
  let list = SHEET_MEDIA.get(this);
  if (!list) {
    const sheet = this;
    list = mediaList(backed(() => { const o = ownerNode.call(sheet); return o && o.getAttribute('media'); }, () => false));
    SHEET_MEDIA.set(this, list);
  }
  return list;
}, function (v) { this.media.mediaText = v; });
accessor(hooks.cssStyleSheet, 'ownerRule', function () { ownerNode.call(this); return hooks.importInfo(this)?.[1] ?? null; });

// The `media` of @media and @import rules ([SameObject], [PutForwards=mediaText]).
const RULE_MEDIA = new WeakMap();
for (const proto of [hooks.mediaRule, hooks.importRule]) {
  accessor(proto, 'media', function () {
    hooks.ruleMedia(this);
    let list = RULE_MEDIA.get(this);
    if (!list) {
      const r = this;
      list = mediaList(backed(() => hooks.ruleMedia(r), text => hooks.setRuleMedia(r, text)));
      RULE_MEDIA.set(this, list);
    }
    return list;
  }, function (v) { this.media.mediaText = v; });
}
});
"##;

#[cfg(test)]
mod tests {
    use super::media_queries;

    #[test]
    fn media_queries_normalize_and_mark_invalid() {
        assert_eq!(media_queries("  SCREEN  ,  print "), ["screen", "print"]);
        assert_eq!(media_queries("NOT  PRINT"), ["not print"]);
        assert_eq!(media_queries("screen, bad$, print"), ["screen", "not all", "print"]);
        assert_eq!(media_queries("screen and (MIN-WIDTH : 100PX)"), ["screen and (min-width: 100px)"]);
        assert_eq!(media_queries(" ( color   "), ["(color)"]);
        assert_eq!(media_queries("(aspect-ratio:1/3) and (--FOO: bar)"), ["(aspect-ratio: 1 / 3) and (--FOO: bar)"]);
        assert_eq!(media_queries("(prefers-color-scheme: light/dark)"), ["(prefers-color-scheme: light/dark)"]);
        assert!(media_queries("  ").is_empty());
    }
}
