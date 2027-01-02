#![forbid(unsafe_code)]
//! Selectors Level 4: grammar, specificity and a right-to-left matcher.

use crate::tokenizer::{block_end, serialize, tokenize, Token};
use makepad_compact_str::CompactStr;
use std::fmt;

pub use crate::nth_cache::sibling_index;
pub use crate::selector_match::{attr_matches, matches_element_state, nth_matches};

/// Dynamic element state the matcher asks the document for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PseudoState {
    pub hover: bool,
    pub active: bool,
    pub focus: bool,
    pub focus_visible: bool,
    pub checked: bool,
    pub disabled: bool,
    pub link: bool,
    pub visited: bool,
    /// A custom element not yet defined: it fails `:defined`. Every other
    /// element is defined, which the default gives.
    pub undefined: bool,
}

/// An anchor's position relative to the current link of its scroll target group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetRel { Before, Current, After }

/// The matcher's view of an element. Implemented by the document's node
/// handle; this crate never depends on the DOM.
///
/// `attr("class")` must return the element's class attribute: rule lookup
/// reads the class list from it.
pub trait SelectorElement: Copy {
    /// The element's local name (lowercase for HTML elements).
    fn local_name(&self) -> &str;
    fn id(&self) -> Option<&str>;
    fn has_class(self, class: &str) -> bool;
    fn attr(&self, name: &str) -> Option<&str>;
    fn parent_element(self) -> Option<Self>;
    /// The featureless host immediately above a shadow tree's top-level element.
    fn shadow_host_above(self) -> Option<Self> { None }
    /// The ordinary element used to match the argument of :host() on a featureless host.
    fn shadow_host_argument(self) -> Option<Self> { None }
    fn prev_element_sibling(self) -> Option<Self>;
    fn next_element_sibling(self) -> Option<Self>;
    fn first_element_child(self) -> Option<Self>;
    /// No element children and no non-empty text.
    fn is_empty(self) -> bool;
    fn is_root(self) -> bool;
    fn pseudo_state(self) -> PseudoState;
    /// Case-sensitive membership in a custom element's ElementInternals.states.
    fn has_custom_state(self, _name: &str) -> bool { false }
    /// Whether the current image resource is animated, independent of playback state.
    fn is_animated_image(self) -> bool { false }
    /// The flattened nodes assigned to this `<slot>` of a shadow tree (`:has-slotted`):
    /// `test` hears each element, or `None` for a text node, until one passes.
    fn any_slotted(self, _test: &mut dyn FnMut(Option<Self>) -> bool) -> bool {
        false
    }
    /// True for a shadow host matched in its shadow tree's context: what
    /// `:host` matches. A matcher with no shadow trees keeps the default.
    fn matches_shadow_host(&self) -> bool {
        false
    }
    /// The element's namespace URI (`None` for no namespace). Defaults to HTML.
    fn namespace_uri(&self) -> Option<&str> {
        Some("http://www.w3.org/1999/xhtml")
    }
    /// Looks up an attribute by local name in any namespace (`[*|attr]`).
    /// Defaults to `attr(name)`.
    fn attr_any_ns(&self, name: &str) -> Option<&str> {
        self.attr(name)
    }
    /// Tests values with this local name in the given namespace, or any namespace
    /// for `None`. Adapters with expanded attribute names can use them directly.
    /// For qualified XML names, resolve each prefix against its nearest binding.
    fn matches_attr_ns(&self, uri: Option<&str>, name: &str, test: impl Fn(&str) -> bool) -> bool {
        if uri.is_none() && self.attr_any_ns(name).is_some_and(&test) { return true; }
        let accepts = |ns: &str| !ns.is_empty() && uri.is_none_or(|u| u == ns);
        let mut found = false;
        let mut pending = std::collections::BTreeSet::new();
        self.each_attr_name(|qualified| {
            let Some((prefix, local)) = qualified.split_once(':') else { return };
            if found || local != name || !self.attr(qualified).is_some_and(&test) { return; }
            match prefix {
                "xml" => found = accepts("http://www.w3.org/XML/1998/namespace"),
                "xmlns" => found = accepts("http://www.w3.org/2000/xmlns/"),
                _ => { pending.insert(prefix.to_owned()); }
            }
        });
        let mut ancestor = Some(*self);
        while !found && !pending.is_empty() {
            let Some(el) = ancestor else { break };
            el.each_attr_name(|attr| {
                let Some(prefix) = attr.strip_prefix("xmlns:") else { return };
                if pending.remove(prefix) && el.attr(attr).is_some_and(accepts) { found = true; }
            });
            ancestor = el.parent_element();
        }
        found
    }
    /// Visits each attribute name present on the element and returns `true` when supported.
    /// Used by bucketed attribute-selector lookup to avoid scanning every distinct attribute rule
    /// on every element. Defaults to `false` (falls back to linear scan of attribute buckets).
    fn each_attr_name(&self, mut _f: impl FnMut(&str)) -> bool {
        false
    }
    /// Optional O(1) `:focus-within` hint maintained by the document. `None` falls back to
    /// walking element descendants for `:focus`.
    fn focus_within_hint(self) -> Option<bool> {
        None
    }
    fn scroll_target_rel(&self) -> Option<TargetRel> { None }
    /// The live value of an `<input>` or `<textarea>`; `None` reads the `value` attribute.
    fn control_value(self) -> Option<String> {
        None
    }
    /// True for a checkbox whose `indeterminate` flag is set.
    fn is_indeterminate_checkbox(self) -> bool {
        false
    }
    /// True when the element matches `:target` (the document URL fragment).
    fn is_target(&self) -> bool {
        false
    }
    /// True for a modal `<dialog>` in the top layer (`:modal`, HTML §4.16.3).
    fn is_modal(self) -> bool {
        false
    }
    /// True for a `popover` element whose popover is showing (`:popover-open`).
    fn is_popover_open(self) -> bool {
        false
    }
    /// The element's own language. Documents with namespace information
    /// override this to distinguish XML attributes from names containing a colon.
    fn lang(&self) -> Option<&str> {
        self.attr("xml:lang").or_else(|| self.attr("lang"))
    }
    /// The document's language (HTTP `Content-Language`, `<meta http-equiv>`),
    /// used when no ancestor declares one (HTML §3.2.6.2).
    fn document_language(&self) -> Option<&str> {
        None
    }
    /// True for the fullscreen element (`:fullscreen`, Fullscreen API §4.1).
    fn is_fullscreen(self) -> bool {
        false
    }
    /// The element's directionality (HTML §3.2.6.4), when the document knows
    /// it; `None` lets `:dir()` follow the `dir` attributes of the element
    /// and its ancestors, `dir=auto` resolving left to right.
    fn directionality(self) -> Option<crate::style::Direction> {
        None
    }
    /// Optional opaque `(element_key, parent_key, generation)` identity for caching sibling indices
    /// across siblings of the same parent inside [`crate::StyleScratch`].
    /// Implementations MUST ensure that, for as long as one `StyleScratch` is in use (across
    /// documents too):
    /// - `element_key` identifies this element and `parent_key` its sibling list, both globally:
    ///   no other element or list of any document, shadow tree or slot tree reports the same key;
    /// - `generation` changes whenever the DOM structure or element tag names under that parent
    ///   mutate, and only ever grows: a value is never reported again after a mutation.
    ///
    /// A scratch whose elements cannot promise this must be `StyleScratch::reset` between DOM
    /// states. Returning `None` (default) disables cross-call caching.
    fn nth_cache_keys(self) -> Option<(u64, u64, u64)> {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CssError {
    InvalidSelector(String),
}

impl fmt::Display for CssError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CssError::InvalidSelector(s) => write!(f, "invalid selector: {s}"),
        }
    }
}

impl std::error::Error for CssError {}

/// Specificity `(a, b, c)`: ids, classes/attributes/pseudo-classes, types.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Specificity(pub u32, pub u32, pub u32);

impl Specificity {
    fn add(self, o: Specificity) -> Specificity {
        Specificity(self.0 + o.0, self.1 + o.1, self.2 + o.2)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SelectorList {
    pub selectors: Vec<ComplexSelector>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PartSelector {
    pub names: Vec<CompactStr>,
    pub state: Vec<SimpleSelector>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ComplexSelector {
    /// Compounds from the subject (rightmost) leftwards.
    pub compounds: Vec<Compound>,
    pub pseudo_element: Option<PseudoElement>,
    /// `::slotted(<compound>)`: the compound the slotted element matches,
    /// while `compounds` match its slot.
    pub slotted: Option<Compound>,
    pub part: Option<Box<PartSelector>>,
    pub specificity: Specificity,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Compound {
    pub simples: Vec<SimpleSelector>,
    /// How this compound relates to the next one in `compounds` (its left
    /// neighbour in the source); unused on the last.
    pub combinator: Combinator,
}

const _: () = assert!(std::mem::size_of::<Compound>() <= 32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Combinator {
    Descendant,
    Child,
    NextSibling,
    SubsequentSibling,
}

// A bare identifier (=>) parses and serializes directly. Functional,
// chained and synthetic forms (as) only supply their serialized spelling.
macro_rules! pseudo_elements {
    ($($(#[$doc:meta])* $variant:ident $(=> $name:literal)? $(as $css:literal)?,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum PseudoElement {
            $($(#[$doc])* $variant,)*
        }

        impl PseudoElement {
            pub(crate) fn from_ident(name: &str) -> Option<Self> {
                match name {
                    $($($name => Some(Self::$variant),)?)*
                    _ => None,
                }
            }

            /// The pseudo-element as written in a selector (`::scroll-button(up)`).
            pub fn css_name(self) -> &'static str {
                match self {
                    $(Self::$variant => concat!("::", $($name)? $($css)?),)*
                }
            }
        }
    };
}

pseudo_elements! {
    Before => "before",
    After => "after",
    FirstLine => "first-line",
    FirstLetter => "first-letter",
    Placeholder => "placeholder",
    Backdrop => "backdrop",
    Selection => "selection",
    Marker => "marker",
    /// `::scroll-marker-group` (CSS Overflow 5 §3).
    ScrollMarkerGroup => "scroll-marker-group",
    /// `::scroll-marker`.
    ScrollMarker => "scroll-marker",
    /// `::scroll-button(*)`, whose rules apply to every scroll button.
    ScrollButtonAny as "scroll-button(*)",
    ScrollButtonUp as "scroll-button(up)",
    ScrollButtonDown as "scroll-button(down)",
    ScrollButtonLeft as "scroll-button(left)",
    ScrollButtonRight as "scroll-button(right)",
    ScrollButtonBlockStart as "scroll-button(block-start)",
    ScrollButtonBlockEnd as "scroll-button(block-end)",
    ScrollButtonInlineStart as "scroll-button(inline-start)",
    ScrollButtonInlineEnd as "scroll-button(inline-end)",
    /// `::column` (CSS Multicol 2).
    Column => "column",
    /// `::column::scroll-marker`: two chained pseudo-elements.
    ColumnScrollMarker as "column::scroll-marker",
    /// `::view-transition` (CSS View Transitions 1), never generated here.
    ViewTransition => "view-transition",
    /// `::view-transition-group()`, `-image-pair()`, `-old()` or `-new()`, never generated here.
    ViewTransitionPart as "-untracked",
    /// Highlight pseudo-elements cascade on request (CSS Pseudo-Elements 4 §3).
    TargetText => "target-text",
    SearchText => "search-text",
    SpellingError => "spelling-error",
    GrammarError => "grammar-error",
    /// `::file-selector-button` (CSS Pseudo-Elements 4 §5): cascades on request.
    FileSelectorButton => "file-selector-button",
    /// The element-backed `::picker(select)` accepts its own pseudo-elements.
    PickerSelect as "picker(select)",
    /// The selector carries the case-sensitive argument separately.
    Highlight as "highlight",
    Checkmark => "checkmark",
    SliderTrack => "slider-track",
    SliderFill => "slider-fill",
    /// A valid pseudo-element this engine never generates. Stays last so
    /// the mask capacity is checked for all pseudo-element discriminants.
    Other as "-untracked",
}

const _: () = assert!((PseudoElement::Other as u32) < u64::BITS);

impl PseudoElement {
    pub(crate) fn mask(self) -> u64 {
        match self {
            Self::Other | Self::ViewTransition | Self::ViewTransitionPart => 0,
            other => 1 << other as u32,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttrOp {
    Exists,
    Equals,
    Includes,
    /// Selectors 5 `.foo-*` depends on the class attribute, not one exact class.
    ClassPrefix,
    DashMatch,
    Prefix,
    Suffix,
    Substring,
}

/// An attribute selector's case flag: none (`Default`: HTML's
/// case-insensitive attributes compare ASCII case-insensitively), `i` or `s`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttrCase {
    Default,
    Insensitive,
    Sensitive,
}

/// Namespace qualification for type, universal and attribute selectors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NsPrefix {
    /// Any namespace (`*|`, or unqualified type/universal with no default `@namespace`).
    Any,
    /// No namespace (`|`, or unqualified attribute selector).
    None,
    /// A declared namespace. Different prefixes may name the same URI.
    Named(std::sync::Arc<str>),
}

/// The `@namespace` declarations of the style sheet being parsed (CSS Namespaces 3 §2);
/// none outside a sheet, so a prefix in `querySelector` stays an error.
#[derive(Default)]
pub(crate) struct Namespaces {
    prefixes: std::collections::BTreeMap<CompactStr, NsPrefix>,
    default: Option<NsPrefix>,
}

thread_local! {
    static NAMESPACES: std::cell::RefCell<Namespaces> = std::cell::RefCell::default();
}

/// Holds one sheet's namespaces while it parses.
pub(crate) struct NamespaceScope(Namespaces);

impl NamespaceScope {
    pub(crate) fn enter() -> Self {
        Self(NAMESPACES.with(|n| n.take()))
    }
}

impl Drop for NamespaceScope {
    fn drop(&mut self) {
        NAMESPACES.with(|n| *n.borrow_mut() = std::mem::take(&mut self.0));
    }
}

/// A namespace prefix, if present, and URI. The CSSOM reads these without
/// installing them as the active namespaces of a selector.
pub fn parse_namespace(prelude: &[Token]) -> Option<(Option<&str>, &str)> {
    let mut parts = prelude.iter().filter(|t| !matches!(t, Token::Whitespace));
    let (prefix, token) = match parts.next()? {
        Token::Ident(prefix) => (Some(prefix.as_str()), parts.next()?),
        first => (None, first),
    };
    let uri = match token {
        Token::Url(uri) | Token::String(uri) => uri,
        Token::Function(f) if f.eq_ignore_ascii_case("url") => {
            let Token::String(uri) = parts.next()? else { return None };
            if parts.next()? != &Token::RightParen { return None; }
            uri
        }
        _ => return None,
    };
    parts.next().is_none().then_some((prefix, uri))
}

/// Records `@namespace <prefix>? <string> | url()`; false when the prelude is not one.
pub(crate) fn declare_namespace(prelude: &[Token]) -> bool {
    let Some((prefix, url)) = parse_namespace(prelude) else { return false };
    let ns = if url.is_empty() { NsPrefix::None } else { NsPrefix::Named(url.into()) };
    NAMESPACES.with(|n| {
        let mut n = n.borrow_mut();
        match prefix {
            Some(prefix) => { n.prefixes.insert(prefix.into(), ns); }
            None => n.default = Some(ns),
        }
    });
    true
}

pub(crate) fn has_namespaces() -> bool {
    NAMESPACES.with(|n| { let n = n.borrow(); n.default.is_some() || !n.prefixes.is_empty() })
}

/// Preserve the applying selector's namespace context across deferred parsing.
pub(crate) fn namespace_preludes() -> Vec<Vec<Token>> {
    NAMESPACES.with(|n| {
        let n = n.borrow();
        let url = |ns: &NsPrefix| Token::String(match ns {
            NsPrefix::Named(uri) => uri.clone().into(),
            _ => CompactStr::new(),
        });
        n.default.iter().map(|ns| vec![url(ns)]).chain(n.prefixes.iter().map(|(prefix, ns)| {
            vec![Token::Ident(prefix.clone()), url(ns)]
        })).collect()
    })
}

pub(crate) fn declared_prefix(prefix: &str) -> Option<NsPrefix> {
    NAMESPACES.with(|n| n.borrow().prefixes.get(prefix).cloned())
}

/// The namespace of a type or universal selector written without a prefix.
pub(crate) fn default_namespace() -> NsPrefix {
    NAMESPACES.with(|n| n.borrow().default.clone().unwrap_or(NsPrefix::Any))
}

#[derive(Clone, Debug, PartialEq)]
pub enum SimpleSelector {
    Universal(NsPrefix),
    /// Type name as written. Only HTML elements allow ASCII case folding.
    Type(NsPrefix, CompactStr),
    Id(CompactStr),
    Class(CompactStr),
    /// `name` is ASCII lowercase; `authored` is the name as written when that differs.
    Attr { ns: NsPrefix, name: CompactStr, authored: Option<Box<str>>, op: AttrOp, value: CompactStr, case: AttrCase },
    Pseudo(PseudoClass),
    /// A pseudo-class written after the selector's pseudo-element
    /// (`::scroll-marker:target-current`): it tests the pseudo-element's
    /// state, never the originating element. Kept in the subject compound.
    PostPseudo(PseudoClass),
}

const _: () = assert!(std::mem::size_of::<SimpleSelector>() <= 96);

/// One argument of `:has()`: a selector anchored at the `:has()` element
/// by its leading combinator (descendant when none is written).
#[derive(Clone, Debug, PartialEq)]
pub struct RelativeSelector {
    pub leading: Combinator,
    pub selector: ComplexSelector,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PseudoClass {
    FirstChild,
    LastChild,
    OnlyChild,
    FirstOfType,
    LastOfType,
    OnlyOfType,
    NthChild { a: i32, b: i32, of: Option<SelectorList> },
    NthLastChild { a: i32, b: i32, of: Option<SelectorList> },
    NthOfType { a: i32, b: i32 },
    NthLastOfType { a: i32, b: i32 },
    Not(SelectorList),
    Is(SelectorList),
    Where(SelectorList),
    Hover,
    Active,
    Focus,
    FocusVisible,
    FocusWithin,
    Checked,
    Disabled,
    Enabled,
    Required,
    Optional,
    Valid,
    Invalid,
    ReadOnly,
    ReadWrite,
    Link,
    Visited,
    AnyLink,
    LinkTo(Box<crate::navigation::Location>),
    /// Inside `:has()`, links always appear unvisited. Keep their authored pseudo names.
    RelativeLink,
    RelativeVisited,
    Root,
    Scope,
    Target,
    /// `:modal`: a modal dialog in the top layer.
    Modal,
    /// `:popover-open`: a showing popover.
    PopoverOpen,
    /// The HTML state queried by `:open`. Style rules lower it to type and attribute selectors.
    Open,
    Empty,
    /// `:host` and `:host(<compound>)`.
    Host(Option<Compound>),
    /// `:has(<relative-selector-list>)`.
    Has(Vec<RelativeSelector>),
    /// `:lang(<language-range>#)`.
    Lang(Vec<CompactStr>),
    /// `:dir(ltr | rtl)`.
    Dir(crate::style::Direction),
    /// `:fullscreen`.
    Fullscreen,
    /// `:target-current`, `:target-before`, `:target-after` (CSS Overflow 5 §5):
    /// a scroll marker's position relative to its group's current target.
    TargetCurrent,
    TargetBefore,
    TargetAfter,
    /// Whether a search highlight is the current match (CSS Pseudo 4 §3.5).
    SearchCurrent(bool),
    /// Functional pseudo-element argument, tested with the other pseudo state.
    HighlightName(CompactStr),
    Defined,
    AnimatedImage,
    CustomState(CompactStr),
    /// `:heading` (empty levels) and `:heading(<integer>#)` (Selectors 5 §8.3): an `h1`-`h6` element.
    Heading(Vec<i32>),
    /// `:host-context(<compound>)`: a shadow host that it, or an ancestor of it, matches.
    HostContext(Compound),
    /// `:has-slotted`: a slot in a shadow tree with assigned nodes, or with an assigned
    /// element matching the argument.
    HasSlotted(Option<SelectorList>),
    /// `:placeholder-shown`: a field showing its placeholder.
    PlaceholderShown,
    Indeterminate,
    Default,
    InRange,
    OutOfRange,
    Meter(crate::ua::MeterRegion),
    /// A valid pseudo-class whose state this engine does not track.
    Never,
}

/// HTML attributes whose values select case-insensitively (HTML §4.16.2).
pub const HTML_CI_ATTRS: &[&str] = &[
    "accept", "accept-charset", "align", "alink", "axis", "bgcolor", "charset", "checked", "clear", "codetype",
    "color", "compact", "declare", "defer", "dir", "direction", "disabled", "enctype", "face", "frame", "hreflang",
    "http-equiv", "lang", "language", "link", "media", "method", "multiple", "nohref", "noresize", "noshade",
    "nowrap", "readonly", "rel", "rev", "rules", "scope", "scrolling", "selected", "shape", "target", "text",
    "type", "valign", "valuetype", "vlink",
];

/// `:lang()` matching of one language range against a language tag, both
/// ASCII-lowercased: RFC 4647 §3.3.2 extended filtering. A tag with a subtag
/// over eight characters is not well-formed and matches only itself.
pub fn lang_range_matches(range: &str, tag: &str) -> bool {
    if range == tag {
        return !tag.is_empty();
    }
    if tag.is_empty() || tag.split('-').any(|t| t.len() > 8) {
        return false;
    }
    let mut tags = tag.split('-');
    let mut wanted = range.split('-');
    let (Some(first), Some(head)) = (wanted.next(), tags.next()) else { return false };
    if first != "*" && first != head {
        return false;
    }
    wanted.filter(|w| *w != "*").all(|w| {
        for t in tags.by_ref() {
            if t == w {
                return true;
            }
            // A singleton starts an extension, which a range cannot skip into.
            if t.len() == 1 {
                return false;
            }
        }
        false
    })
}

/// The level `:heading()` tests (HTML "computed heading level"): that of an
/// `h1`-`h6` element plus the `headingoffset` of it and its ancestors, up to
/// the nearest `headingreset`, at most 9. `attr` reads an attribute of `el` or
/// of an ancestor that `parent` yields.
pub fn heading_level<T: Copy>(
    local_name: &str,
    el: T,
    attr: impl Fn(T, &str) -> Option<String>,
    parent: impl Fn(T) -> Option<T>,
) -> Option<i32> {
    let mut level = match local_name.as_bytes() {
        [b'h' | b'H', d @ b'1'..=b'6'] => i32::from(d - b'0'),
        _ => return None,
    };
    let mut cur = Some(el);
    while let Some(e) = cur {
        if let Some(offset) = attr(e, "headingoffset").and_then(|v| v.trim().parse::<u32>().ok()) {
            level = level.saturating_add(offset.min(9) as i32).min(9);
        }
        if attr(e, "headingreset").is_some() {
            break;
        }
        cur = parent(e);
    }
    Some(level)
}

/// Parses a selector list from CSS text.
pub fn parse_selector_str(selector: &str) -> Result<SelectorList, CssError> {
    parse_selector_list(&tokenize(selector))
}

/// Parses a selector list; any invalid selector fails the whole list.
pub fn parse_selector_list(tokens: &[Token]) -> Result<SelectorList, CssError> {
    if !crate::tokenizer::within_nesting_limit(tokens) { return Err(CssError::InvalidSelector(serialize(tokens))); }
    let mut p = SelParser { t: tokens, pos: 0, in_has: false, grammar: Grammar::Sheet, argument: false };
    let list = p.parse_list(false)?;
    if list.selectors.is_empty() {
        return Err(p.error());
    }
    Ok(list)
}

/// Parses a forgiving selector list (`@scope` start/end preludes): invalid
/// selectors are dropped rather than failing the whole list.
pub(crate) fn parse_selector_list_forgiving(tokens: &[Token]) -> SelectorList {
    if !crate::tokenizer::within_nesting_limit(tokens) { return SelectorList::default(); }
    let mut p = SelParser { t: tokens, pos: 0, in_has: false, grammar: Grammar::Sheet, argument: false };
    p.parse_list(true).unwrap_or_default()
}

/// The `@supports selector()` test (CSS Conditional 4 §3): one complex selector, with no
/// forgiving list dropping anything and no unknown `-webkit-` pseudo-element.
pub(crate) fn supports_selector(tokens: &[Token]) -> bool {
    if !crate::tokenizer::within_nesting_limit(tokens) { return false; }
    let t = crate::shorthand::trim(tokens);
    let mut p = SelParser { t, pos: 0, in_has: false, grammar: Grammar::Supports, argument: false };
    p.parse_complex().is_ok() && p.pos == t.len()
}

/// Parse a DOM query. Selectors targeting pseudo-elements are valid but can
/// never return a node, even in a list containing other selectors.
pub fn parse_dom_selectors(tokens: &[Token]) -> Option<SelectorList> {
    let mut p = SelParser { t: tokens, pos: 0, in_has: false, grammar: Grammar::Query, argument: false };
    let mut list = p.parse_list(false).ok()?;
    if list.selectors.is_empty() { return None; }
    list.selectors.retain(ComplexSelector::targets_element);
    Some(list)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Grammar {
    Sheet,
    Supports,
    Query,
}

pub(crate) struct SelParser<'a> {
    pub(crate) t: &'a [Token],
    pub(crate) pos: usize,
    /// Inside `:has()`, which does not nest.
    pub(crate) in_has: bool,
    pub(crate) grammar: Grammar,
    /// Parsing the list argument of `:is()`, `:where()` or `:not()`.
    pub(crate) argument: bool,
}

fn explicit_combinator(token: &Token) -> Option<Combinator> {
    match token {
        Token::Delim('>') => Some(Combinator::Child),
        Token::Delim('+') => Some(Combinator::NextSibling),
        Token::Delim('~') => Some(Combinator::SubsequentSibling),
        _ => None,
    }
}

impl<'a> SelParser<'a> {
    pub(crate) fn error(&self) -> CssError {
        // The DOM reports a SyntaxError without the serialized selector.
        CssError::InvalidSelector(if self.grammar == Grammar::Query { String::new() } else { serialize(self.t) })
    }

    pub(crate) fn peek(&self) -> Option<&'a Token> {
        self.t.get(self.pos)
    }

    /// Consume an attribute block or functional pseudo. Some grammars
    /// require the explicit closing delimiter rather than CSS EOF recovery.
    pub(crate) fn take_block(&mut self) -> (&'a [Token], bool) {
        let end = block_end(self.t, self.pos);
        let inner = &self.t[self.pos + 1..end];
        self.pos = (end + 1).min(self.t.len());
        (inner, end < self.t.len())
    }

    pub(crate) fn skip_ws(&mut self) -> bool {
        let start = self.pos;
        while let Some(Token::Whitespace) = self.peek() {
            self.pos += 1;
        }
        self.pos > start
    }

    /// `forgiving`: an invalid selector is dropped instead of failing the list.
    /// The tokens from here on, without what blocks and functions hold.
    fn top_level(&self) -> impl Iterator<Item = &'a Token> {
        let (t, mut i) = (self.t, self.pos);
        std::iter::from_fn(move || {
            let token = t.get(i)?;
            i = crate::tokenizer::component_end(t, i);
            Some(token)
        })
    }

    // Rules keep their selectors, so the lists are sized for what the tokens spell.

    fn selectors_ahead(&self) -> usize {
        let commas = self.top_level().filter(|t| **t == Token::Comma).count();
        if self.peek().is_some() { commas + 1 } else { 0 }
    }

    fn compounds_ahead(&self) -> usize {
        let (mut n, mut gap) = (0, true);
        for t in self.top_level().take_while(|t| **t != Token::Comma) {
            if *t == Token::Whitespace || explicit_combinator(t).is_some() {
                gap = true;
            } else if std::mem::take(&mut gap) {
                n += 1;
            }
        }
        n
    }

    /// `::` starts a pseudo-element, which is no simple selector.
    fn simples_ahead(&self) -> usize {
        let mut n = usize::from(matches!(self.peek(), Some(Token::Ident(_) | Token::Delim('|' | '*'))));
        let mut colons = 0;
        for t in self.top_level() {
            match t {
                Token::Comma | Token::Whitespace => break,
                t if explicit_combinator(t).is_some() => break,
                Token::Colon => {
                    colons += 1;
                    continue;
                }
                Token::Delim('.' | '&') | Token::Hash { .. } | Token::LeftBracket => n += 1,
                _ => {}
            }
            n += usize::from(std::mem::take(&mut colons) == 1);
        }
        n
    }

    pub(crate) fn parse_list(&mut self, forgiving: bool) -> Result<SelectorList, CssError> {
        let mut selectors = Vec::with_capacity(self.selectors_ahead());
        let mut after_comma = false;
        loop {
            self.skip_ws();
            if self.peek().is_none() {
                // A trailing comma leaves an empty selector, which only a forgiving list drops.
                if after_comma && !forgiving {
                    return Err(self.error());
                }
                break;
            }
            let start = self.pos;
            match self.parse_complex() {
                Ok(sel) => selectors.push(sel),
                Err(e) if !forgiving => return Err(e),
                Err(_) => {
                    // Skip to the next top-level comma.
                    self.pos = crate::tokenizer::find_top_level(self.t, start, |t| *t == Token::Comma);
                }
            }
            self.skip_ws();
            match self.peek() {
                None => break,
                Some(Token::Comma) => {
                    self.pos += 1;
                    after_comma = true;
                }
                Some(_) => return Err(self.error()),
            }
        }
        Ok(SelectorList { selectors })
    }

    /// A pseudo-element makes the entire complex selector subject to style
    /// grammar, including its legacy one-colon spellings. Skip arguments here.
    fn query_pseudo_end(&self) -> Option<usize> {
        let mut i = self.pos;
        while let Some(t) = self.t.get(i) {
            if *t == Token::Comma { break; }
            if *t == Token::Colon && match self.t.get(i + 1) {
                Some(Token::Colon) => true,
                Some(Token::Ident(n)) => ["before", "after", "first-line", "first-letter"].iter().any(|p| n.eq_ignore_ascii_case(p)),
                _ => false,
            } {
                return Some(crate::tokenizer::find_top_level(self.t, i, |t| *t == Token::Comma));
            }
            i = crate::tokenizer::component_end(self.t, i);
        }
        None
    }

    pub(crate) fn parse_complex(&mut self) -> Result<ComplexSelector, CssError> {
        if self.grammar == Grammar::Query {
            if let Some(end) = self.query_pseudo_end() {
                let mut list = parse_selector_list(&self.t[self.pos..end])?;
                self.pos = end;
                return list.selectors.pop().ok_or_else(|| self.error());
            }
        }
        let mut pseudo_element = None;
        let (mut slotted, mut part) = (None, None);
        let mut parts: Vec<Compound> = Vec::with_capacity(self.compounds_ahead());
        let first = self.parse_compound(&mut pseudo_element, &mut slotted, &mut part)?;
        parts.push(Compound { simples: first, combinator: Combinator::Descendant });
        loop {
            let had_ws = self.skip_ws();
            let combinator = match self.peek() {
                None | Some(Token::Comma) => break,
                Some(t) => explicit_combinator(t),
            };
            if combinator.is_some() {
                self.pos += 1;
                self.skip_ws();
            } else if !had_ws {
                return Err(self.error());
            }
            if pseudo_element.is_some() || slotted.is_some() || part.is_some() {
                return Err(self.error());
            }
            let simples = self.parse_compound(&mut pseudo_element, &mut slotted, &mut part)?;
            parts.push(Compound {
                simples,
                combinator: combinator.unwrap_or(Combinator::Descendant),
            });
        }
        parts.reverse();
        if self.grammar == Grammar::Query {
            return Ok(ComplexSelector { compounds: parts, pseudo_element, slotted, part, specificity: Specificity::default() });
        }
        self.restrict_to_default_namespace(&mut parts);
        let mut specificity = parts.iter().map(compound_specificity)
            .fold(Specificity::default(), Specificity::add);
        match pseudo_element {
            Some(PseudoElement::ColumnScrollMarker) => specificity.2 += 2,
            Some(_) => specificity.2 += 1,
            None => {}
        }
        if let Some(c) = &slotted {
            specificity = specificity.add(Specificity(0, 0, 1)).add(compound_specificity(c));
        }
        if let Some(part) = &part {
            specificity = part.state.iter().fold(specificity.add(Specificity(0, 0, 1)), |s, p| s.add(simple_specificity(p)));
        }
        Ok(ComplexSelector { compounds: parts, pseudo_element, slotted, part, specificity })
    }

    /// A default `@namespace` restricts a compound without a type or universal selector too
    /// (Selectors 4 §5.3), except the subject compound of an `:is()` argument (§4.2).
    fn restrict_to_default_namespace(&self, parts: &mut [Compound]) {
        let ns = default_namespace();
        if ns == NsPrefix::Any { return }
        for compound in parts.iter_mut().skip(usize::from(self.argument)) {
            let named = matches!(compound.simples.first(), Some(SimpleSelector::Type(..) | SimpleSelector::Universal(_)));
            let host = compound.simples.iter().any(|s| matches!(s,
                SimpleSelector::Pseudo(PseudoClass::Host(_) | PseudoClass::HostContext(_))));
            if !named && !host { compound.simples.insert(0, SimpleSelector::Universal(ns.clone())) }
        }
    }

    /// A compound standing alone in `:host()` or `::slotted()`: no
    /// combinator, list or pseudo-element.
    pub(crate) fn parse_lone_compound(&self, args: &[Token]) -> Result<Compound, CssError> {
        let args = crate::shorthand::trim(args);
        let mut p = SelParser { t: args, pos: 0, in_has: self.in_has, grammar: self.grammar, argument: false };
        let (mut pseudo_element, mut slotted, mut part) = (None, None, None);
        let simples = p.parse_compound(&mut pseudo_element, &mut slotted, &mut part).map_err(|_| self.error())?;
        // Inside a compound argument, `:not()` takes compound selectors only.
        let complex_not = simples.iter().any(|s| matches!(s, SimpleSelector::Pseudo(PseudoClass::Not(list))
            if list.selectors.iter().any(|s| s.compounds.len() > 1)));
        if complex_not || pseudo_element.is_some() || slotted.is_some() || part.is_some() || p.pos != args.len() {
            return Err(self.error());
        }
        let mut compound = Compound { simples, combinator: Combinator::Descendant };
        if self.grammar != Grammar::Query { p.restrict_to_default_namespace(std::slice::from_mut(&mut compound)); }
        Ok(compound)
    }

    pub(crate) fn parse_compound(
        &mut self,
        pseudo_element: &mut Option<PseudoElement>,
        slotted: &mut Option<Compound>,
        part: &mut Option<Box<PartSelector>>,
    ) -> Result<Vec<SimpleSelector>, CssError> {
        let mut simples = Vec::with_capacity(self.simples_ahead());
        if matches!(self.peek(), Some(Token::Ident(_) | Token::Delim('|' | '*'))) {
            let default = if self.grammar == Grammar::Query { || NsPrefix::Any } else { default_namespace };
            let (ns, name, rest) = qualified_name(&self.t[self.pos..], default, self.grammar)
                .ok_or_else(|| self.error())?;
            simples.push(match name {
                Token::Ident(name) => SimpleSelector::Type(ns, name.clone()),
                Token::Delim('*') => SimpleSelector::Universal(ns),
                _ => return Err(self.error()),
            });
            self.pos = self.t.len() - rest.len();
        }
        loop {
            let on_element = pseudo_element.is_none() && slotted.is_none() && part.is_none();
            match self.peek() {
                // `#123` is a hash token but no identifier, so no id selector.
                Some(Token::Hash { value, is_id: true }) if on_element => {
                    simples.push(SimpleSelector::Id(value.clone()));
                    self.pos += 1;
                }
                Some(Token::Delim('.')) if on_element => {
                    let Some(Token::Ident(name)) = self.t.get(self.pos + 1) else { return Err(self.error()) };
                    self.pos += 2;
                    if self.grammar != Grammar::Query && name.ends_with('-') && self.peek() == Some(&Token::Delim('*')) {
                        self.pos += 1;
                        simples.push(SimpleSelector::Attr {
                            ns: NsPrefix::None, name: "class".into(), authored: None,
                            op: AttrOp::ClassPrefix, value: name.clone(), case: AttrCase::Sensitive,
                        });
                    } else {
                        simples.push(SimpleSelector::Class(name.clone()));
                    }
                }
                Some(Token::LeftBracket) if on_element => {
                    let (inner, _) = self.take_block();
                    simples.push(parse_attr(inner, self.grammar).ok_or_else(|| self.error())?);
                }
                Some(Token::Colon) if pseudo_element.is_some() => self.parse_after_pseudo(&mut simples, pseudo_element)?,
                Some(Token::Colon) => {
                    self.pos += 1;
                    if let Some(Token::Colon) = self.peek() {
                        self.pos += 1;
                        match self.peek() {
                            Some(Token::Function(name)) if name.eq_ignore_ascii_case("part") => {
                                if part.is_some() || slotted.is_some() { return Err(self.error()); }
                                let (args, _) = self.take_block();
                                let mut names = Vec::new();
                                for word in args.split(|t| *t == Token::Whitespace).filter(|w| !w.is_empty()) {
                                    let [Token::Ident(name)] = word else { return Err(self.error()) };
                                    names.push(name.clone());
                                }
                                if names.is_empty() { return Err(self.error()); }
                                *part = Some(Box::new(PartSelector { names, state: Vec::new() }));
                            }
                            Some(Token::Function(name)) if name.eq_ignore_ascii_case("slotted") => {
                                if slotted.is_some() || part.is_some() {
                                    return Err(self.error());
                                }
                                let (args, _) = self.take_block();
                                *slotted = Some(self.parse_lone_compound(args)?);
                            }
                            Some(Token::Function(name)) if name.eq_ignore_ascii_case("highlight") => {
                                let (args, _) = self.take_block();
                                let arg = crate::shorthand::trim(args);
                                let name = crate::effects::custom_ident(arg, &[]).ok_or_else(|| self.error())?;
                                simples.push(SimpleSelector::PostPseudo(PseudoClass::HighlightName(name.into())));
                                *pseudo_element = Some(PseudoElement::Highlight);
                            }
                            _ => {
                                *pseudo_element = Some(self.parse_pseudo_element()?);
                            }
                        }
                    } else if slotted.is_some() {
                        return Err(self.error());
                    } else if let Some(part) = part {
                        self.parse_pseudo_class(&mut part.state, pseudo_element)?;
                        // `:is()` / `:where()` are forgiving: after `::part()` they drop arms that test
                        // the tree (`ul`, `nav ul`). A tree-structural pseudo-class still fails.
                        if let Some(SimpleSelector::Pseudo(PseudoClass::Is(list) | PseudoClass::Where(list))) = part.state.last_mut() {
                            list.selectors.retain(|s| s.compounds.len() == 1 && s.compounds[0].simples.iter().all(|x| matches!(x, SimpleSelector::Pseudo(_))));
                        }
                        if pseudo_element.is_none() && !part.state.last().is_some_and(part_state_allowed) {
                            return Err(self.error());
                        }
                    } else {
                        self.parse_pseudo_class(&mut simples, pseudo_element)?;
                    }
                }
                // A `&` no style rule desugared stands for `:where(:scope)` (CSS Nesting 1 §3).
                Some(Token::Delim('&')) if on_element => {
                    let scope = if self.grammar == Grammar::Query { PseudoClass::Scope } else { PseudoClass::Where(scope_list()) };
                    simples.push(SimpleSelector::Pseudo(scope));
                    self.pos += 1;
                }
                _ => break,
            }
        }
        if simples.is_empty() && pseudo_element.is_none() && slotted.is_none() && part.is_none() {
            return Err(self.error());
        }
        Ok(simples)
    }
}

/// `<relative-selector-list>`, unforgiving, without pseudo-elements or `:has()`.
pub(crate) fn parse_relative_list(args: &[Token], grammar: Grammar) -> Option<Vec<RelativeSelector>> {
    let mut out = Vec::new();
    for part in crate::values::comma_items(args) {
        let part = crate::shorthand::trim(part);
        let leading = explicit_combinator(part.first()?);
        let rest = crate::shorthand::trim(&part[usize::from(leading.is_some())..]);
        let mut p = SelParser { t: rest, pos: 0, in_has: true, grammar, argument: false };
        let selector = p.parse_complex().ok()?;
        if p.pos != rest.len() || !selector.targets_element() {
            return None;
        }
        out.push(RelativeSelector { leading: leading.unwrap_or(Combinator::Descendant), selector });
    }
    Some(out)
}

/// A named prefix must be declared. The default namespace applies to
/// type and universal selectors only. In `[lang|=en]`, `|=` is the operator.
fn qualified_name(t: &[Token], default: fn() -> NsPrefix, grammar: Grammar) -> Option<(NsPrefix, &Token, &[Token])> {
    let (ns, tail) = match t {
        [Token::Delim('|'), rest @ ..] => (NsPrefix::None, rest),
        [Token::Delim('*'), Token::Delim('|'), rest @ ..] => (NsPrefix::Any, rest),
        [Token::Ident(prefix), Token::Delim('|'), rest @ ..] if !matches!(rest.first(), Some(Token::Delim('='))) => {
            if grammar == Grammar::Query { return None; }
            (declared_prefix(prefix)?, rest)
        }
        _ => (default(), t),
    };
    let (name, rest) = tail.split_first()?;
    Some((ns, name, rest))
}

fn parse_attr(inner: &[Token], grammar: Grammar) -> Option<SimpleSelector> {
    let (ns, Token::Ident(name), rest) = qualified_name(crate::shorthand::trim(inner), || NsPrefix::None, grammar)? else {
        return None;
    };
    let (name, authored) = if grammar == Grammar::Query {
        (name.clone(), None)
    } else {
        let authored = name.bytes().any(|b| b.is_ascii_uppercase()).then(|| name.as_str().into());
        (crate::values::lowercase(name).into(), authored)
    };
    let rest = crate::shorthand::trim(rest);
    if rest.is_empty() {
        return Some(SimpleSelector::Attr { ns, name, authored, op: AttrOp::Exists, value: CompactStr::new(), case: AttrCase::Default });
    }
    let (op, after) = match rest {
        [Token::Delim('='), after @ ..] => (AttrOp::Equals, after),
        [Token::Delim('~'), Token::Delim('='), after @ ..] => (AttrOp::Includes, after),
        [Token::Delim('|'), Token::Delim('='), after @ ..] => (AttrOp::DashMatch, after),
        [Token::Delim('^'), Token::Delim('='), after @ ..] => (AttrOp::Prefix, after),
        [Token::Delim('$'), Token::Delim('='), after @ ..] => (AttrOp::Suffix, after),
        [Token::Delim('*'), Token::Delim('='), after @ ..] => (AttrOp::Substring, after),
        _ => return None,
    };
    let after = crate::shorthand::trim(after);
    let (val_tok, tail) = after.split_first()?;
    let value = match val_tok {
        Token::Ident(v) | Token::String(v) => v.clone(),
        other @ (Token::Number { .. } | Token::Dimension { .. }) if grammar != Grammar::Query => {
            serialize(std::slice::from_ref(other)).into()
        }
        _ => return None,
    };
    let tail = crate::shorthand::trim(tail);
    let case = match tail {
        [] => AttrCase::Default,
        [Token::Ident(flag)] => {
            if flag.eq_ignore_ascii_case("i") {
                AttrCase::Insensitive
            } else if flag.eq_ignore_ascii_case("s") {
                AttrCase::Sensitive
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(SimpleSelector::Attr { ns, name, authored, op, value, case })
}

/// Parses the `An+B` microsyntax over tokens (CSS Syntax 3 §6): `odd`,
/// `even`, `3`, `2n`, `-n+3`, `2n - 1`, `2n + 1`. Whitespace may surround the
/// sign between the parts only (`2 n`, `- n`, `2n + -1` are invalid).
pub(crate) fn parse_an_plus_b(tokens: &[Token]) -> Option<(i32, i32)> {
    let t: &[Token] = crate::shorthand::trim(tokens);
    // A float-to-int cast saturates, which is the clamping browsers apply.
    let int = |v: f32| (v.fract() == 0.0 || v.is_infinite()).then_some(v as i32);
    let digits = |d: &str| (!d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())).then(|| d.parse::<i32>().unwrap_or(i32::MAX));
    // `n` dimensions and idents: `2n`, `-n`, `n-3` (`-` ends the name), `2n-`.
    let a_of = |num: Option<f32>, unit: &str, neg: bool| -> Option<(i32, Option<i32>, bool)> {
        let a = match num { Some(v) => int(v)?, None if neg => -1, None => 1 };
        let u = crate::values::lowercase(unit);
        match &*u {
            "n" => Some((a, None, false)),
            "n-" => Some((a, None, true)),
            _ => u.strip_prefix("n-").and_then(digits).map(|b| (a, Some(-b), false)),
        }
    };
    let head = match t.first()? {
        Token::Ident(w) if w.eq_ignore_ascii_case("odd") && t.len() == 1 => return Some((2, 1)),
        Token::Ident(w) if w.eq_ignore_ascii_case("even") && t.len() == 1 => return Some((2, 0)),
        Token::Number { value, is_integer: true, .. } if t.len() == 1 => return Some((0, int(*value)?)),
        Token::Dimension { value, unit, is_integer: true, .. } => a_of(Some(*value), unit, false),
        Token::Ident(w) => match w.strip_prefix('-') {
            Some(rest) => a_of(None, rest, true),
            None => a_of(None, w, false),
        },
        Token::Delim('+') => match t.get(1)? {
            Token::Ident(w) if !w.starts_with('-') => a_of(None, w, false),
            _ => return None,
        },
        _ => return None,
    };
    let (a, b, dash) = head?;
    let skip = usize::from(matches!(t[0], Token::Delim('+'))) + 1;
    let rest: Vec<&Token> = t[skip..].iter().filter(|x| **x != Token::Whitespace).collect();
    let signless = |x: &Token| matches!(x, Token::Number { is_integer: true, has_sign: false, value } if *value >= 0.0);
    match (b, dash, rest.as_slice()) {
        (Some(b), _, []) => Some((a, b)),
        (None, false, []) => Some((a, 0)),
        (None, true, [n @ Token::Number { value, .. }]) if signless(n) => Some((a, int(*value)?.saturating_neg())),
        (None, false, [Token::Number { value, is_integer: true, has_sign: true }]) => Some((a, int(*value)?)),
        (None, false, [Token::Delim(c @ ('+' | '-')), n @ Token::Number { value, .. }]) if signless(n) => {
            Some((a, if *c == '-' { int(*value)?.saturating_neg() } else { int(*value)? }))
        }
        _ => None,
    }
}

/// The list `:scope`, which `&` wraps in `:where()`.
fn scope_list() -> SelectorList {
    SelectorList {
        selectors: vec![ComplexSelector {
            compounds: vec![Compound { simples: vec![SimpleSelector::Pseudo(PseudoClass::Scope)], combinator: Combinator::Descendant }],
            pseudo_element: None,
            slotted: None,
            part: None,
            specificity: Specificity(0, 1, 0),
        }],
    }
}

fn part_state_allowed(s: &SimpleSelector) -> bool {
    use PseudoClass as P;
    // `:open` is its attribute test.
    if matches!(s, SimpleSelector::Attr { name, .. } if name == "open") { return true; }
    let SimpleSelector::Pseudo(p) = s else { return false };
    match p {
        P::FirstChild | P::LastChild | P::OnlyChild | P::FirstOfType | P::LastOfType | P::OnlyOfType
        | P::NthChild { .. } | P::NthLastChild { .. } | P::NthOfType { .. } | P::NthLastOfType { .. }
        | P::Root | P::Empty | P::Host(_) | P::HostContext(_) | P::HasSlotted(_) | P::Scope | P::Has(_) => false,
        P::Is(list) | P::Where(list) | P::Not(list) => list.selectors.iter().all(|s| s.compounds.len() == 1
            && s.compounds[0].simples.iter().all(part_state_allowed)),
        _ => true,
    }
}

fn compound_specificity(c: &Compound) -> Specificity {
    c.simples.iter().fold(Specificity::default(), |acc, s| acc.add(simple_specificity(s)))
}

fn list_specificity(list: &SelectorList) -> Specificity {
    list.selectors.iter().map(|s| s.specificity).max().unwrap_or_default()
}

fn simple_specificity(s: &SimpleSelector) -> Specificity {
    match s {
        SimpleSelector::Universal(_) => Specificity(0, 0, 0),
        SimpleSelector::Type(_, _) => Specificity(0, 0, 1),
        SimpleSelector::Id(_) => Specificity(1, 0, 0),
        SimpleSelector::Class(_) | SimpleSelector::Attr { .. } => Specificity(0, 1, 0),
        SimpleSelector::Pseudo(p) | SimpleSelector::PostPseudo(p) => match p {
            PseudoClass::Where(_) | PseudoClass::HighlightName(_) => Specificity(0, 0, 0),
            PseudoClass::Is(list) | PseudoClass::Not(list) => list_specificity(list),
            PseudoClass::NthChild { of: Some(list), .. }
            | PseudoClass::NthLastChild { of: Some(list), .. } => {
                Specificity(0, 1, 0).add(list_specificity(list))
            }
            PseudoClass::Host(Some(c)) | PseudoClass::HostContext(c) => Specificity(0, 1, 0).add(compound_specificity(c)),
            PseudoClass::Has(rel) => rel.iter().map(|r| r.selector.specificity).max().unwrap_or_default(),
            PseudoClass::HasSlotted(Some(list)) => Specificity(0, 1, 0).add(list_specificity(list)),
            _ => Specificity(0, 1, 0),
        },
    }
}

impl SelectorList {
    /// True if any selector in this list contains `:scope`.
    pub(crate) fn has_scope(&self) -> bool {
        self.selectors.iter().any(ComplexSelector::has_scope)
    }
}

impl ComplexSelector {
    pub(crate) fn targets_element(&self) -> bool {
        self.pseudo_element.is_none() && self.slotted.is_none() && self.part.is_none()
    }

    /// True if this selector contains `:scope` anywhere (including inside `:is`/`:not`/`:has`).
    pub(crate) fn has_scope(&self) -> bool {
        self.part.as_ref().is_some_and(|p| p.state.iter().any(simple_has_scope))
            || self.compounds.iter().any(|c| c.simples.iter().any(simple_has_scope))
            || self.slotted.as_ref().is_some_and(|c| c.simples.iter().any(simple_has_scope))
    }
}

fn simple_has_scope(s: &SimpleSelector) -> bool {
    let SimpleSelector::Pseudo(p) = s else { return false };
    match p {
        PseudoClass::Scope => true,
        PseudoClass::Not(l) | PseudoClass::Is(l) | PseudoClass::Where(l) => l.has_scope(),
        PseudoClass::NthChild { of: Some(l), .. } | PseudoClass::NthLastChild { of: Some(l), .. } => l.has_scope(),
        PseudoClass::Has(rel) => rel.iter().any(|r| r.selector.has_scope()),
        PseudoClass::Host(Some(c)) | PseudoClass::HostContext(c) => c.simples.iter().any(simple_has_scope),
        _ => false,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[derive(Clone, Copy, Default)]
    pub(crate) struct TestElement(pub Option<TargetRel>);

    impl SelectorElement for TestElement {
        fn local_name(&self) -> &str { "div" }
        fn id(&self) -> Option<&str> { Some("s") }
        fn has_class(self, _: &str) -> bool { false }
        fn attr(&self, name: &str) -> Option<&str> { (name == "id").then_some("s") }
        fn parent_element(self) -> Option<Self> { None }
        fn prev_element_sibling(self) -> Option<Self> { None }
        fn next_element_sibling(self) -> Option<Self> { None }
        fn first_element_child(self) -> Option<Self> { None }
        fn is_empty(self) -> bool { true }
        fn is_root(self) -> bool { true }
        fn pseudo_state(self) -> PseudoState { PseudoState::default() }
        fn scroll_target_rel(&self) -> Option<TargetRel> { self.0 }
        fn has_custom_state(self, name: &str) -> bool { name == "Ready" }
        fn is_animated_image(self) -> bool { true }
    }

    #[test]
    fn namespace_prefixes_do_not_consume_attribute_operators() {
        let _scope = NamespaceScope::enter();
        assert_eq!(parse_namespace(&tokenize("svg URL( 'urn:svg' )")), Some((Some("svg"), "urn:svg")));
        assert_eq!(parse_namespace(&tokenize("url(urn:a)")), Some((None, "urn:a")));
        for bad in ["svg", "svg url('missing'", "url('urn:x') extra", "svg other 'urn:x'"] {
            assert_eq!(parse_namespace(&tokenize(bad)), None, "{bad}");
        }
        assert!(declare_namespace(&tokenize("svg 'urn:svg'")));
        assert!(declare_namespace(&tokenize("'urn:default'")));
        let list = parse_selector_str("svg|*[lang|=en][svg|fill][|id][*|role], *|span, |*, p").unwrap();
        let first = &list.selectors[0].compounds[0].simples;
        assert!(matches!(&first[..], [
            SimpleSelector::Universal(NsPrefix::Named(ns)),
            SimpleSelector::Attr { ns: NsPrefix::None, op: AttrOp::DashMatch, .. },
            SimpleSelector::Attr { ns: NsPrefix::Named(attr), .. },
            SimpleSelector::Attr { ns: NsPrefix::None, .. },
            SimpleSelector::Attr { ns: NsPrefix::Any, .. },
        ] if ns == attr && &**ns == "urn:svg"));
        assert!(matches!(&list.selectors[3].compounds[0].simples[0],
            SimpleSelector::Type(NsPrefix::Named(ns), _) if &**ns == "urn:default"));
        for invalid in ["bogus|p", "[bogus|lang]", "[svg|*]", "|", "svg|", "*|=x"] {
            assert!(parse_selector_str(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn animated_image_matches_the_resource_even_when_paused() {
        use crate::ua::tests::{El, read};
        let list = parse_selector_str(":ANIMATED-IMAGE").unwrap();
        assert_eq!(crate::StyleEngine::format_selector(&list.selectors[0]), ":animated-image");
        assert!(!list.matches(El("img")));
        assert!(parse_selector_str(":animated-image()").is_err());
        let mut engine = crate::StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet(":animated-image { image-animation: paused }"));
        let parent = engine.compute_style(TestElement::default(), None, &[], Default::default());
        assert_eq!(read(&parent, "image-animation"), "paused");
        let child = engine.compute_style(El("img"), Some(&parent), &[], Default::default());
        assert_eq!(read(&child, "image-animation"), "normal");
        for value in ["normal", "paused", "stopped", "running", "inherit"] {
            let decl = crate::parse_inline_style(&format!("image-animation: {value}"));
            let style = engine.compute_style(El("img"), Some(&parent), &decl, Default::default());
            assert_eq!(read(&style, "image-animation"), if value == "inherit" { "paused" } else { value });
        }
    }

    #[test]
    fn custom_state_matches_the_decoded_identifier() {
        let el = TestElement::default();
        let list = parse_selector_str(r":state( R\65 ady )").unwrap();
        assert!(list.matches(el));
        assert_eq!(crate::StyleEngine::format_selector(&list.selectors[0]), ":state(Ready)");
        assert!(!parse_selector_str(":state(ready)").unwrap().matches(el));
        assert!(parse_selector_str(":not(:state(--waiting))").unwrap().matches(el));
        for bad in [":state()", ":state('Ready')", ":state(a b)", "::after:state(Ready)"] {
            assert!(parse_selector_str(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_specificity_and_an_plus_b() {
        let spec = |s: &str| parse_selector_str(s).unwrap().selectors[0].specificity;
        assert_eq!(spec("*"), Specificity(0, 0, 0));
        assert_eq!(spec("ul li"), Specificity(0, 0, 2));
        assert_eq!(spec("a#x.y[href]:hover::before"), Specificity(1, 3, 2));
        assert_eq!(spec(":is(.a, #b) p"), Specificity(1, 0, 1));
        assert_eq!(spec(":where(.a, #b) p"), Specificity(0, 0, 1));
        assert_eq!(spec(":not(.a)"), Specificity(0, 1, 0));
        let anb = |s: &str| parse_an_plus_b(&tokenize(s));
        assert_eq!(anb("odd"), Some((2, 1)));
        assert_eq!(anb("2n + 1"), Some((2, 1)));
        assert_eq!(anb("-n+3"), Some((-1, 3)));
        assert_eq!(anb("3n-2"), Some((3, -2)));
        assert_eq!(anb("n"), Some((1, 0)));
        assert_eq!(anb("5"), Some((0, 5)));
        assert_eq!(anb("n3"), None);
        let sel = parse_selector_str("a > b + c ~ d e").unwrap();
        let combs: Vec<_> = sel.selectors[0].compounds.iter().map(|c| c.combinator).collect();
        assert_eq!(
            &combs[..4],
            [
                Combinator::Descendant,
                Combinator::SubsequentSibling,
                Combinator::NextSibling,
                Combinator::Child
            ]
        );
        for bad in ["", "a >", "> a", "a,,b", ":bogus", "a::before b", ".", "[=x]", ":not()"] {
            assert!(parse_selector_str(bad).is_err(), "{bad:?} must not parse");
        }
        // A forgiving list drops its invalid entries.
        assert!(parse_selector_str(":is(:bogus, a)").is_ok());
    }

    #[test]
    fn an_plus_b_clamps_to_the_int_range() {
        let anb = |s: &str| parse_an_plus_b(&tokenize(s));
        assert_eq!(anb("99999999999999999999"), Some((0, i32::MAX)));
        assert_eq!(anb("99999999999999999999n"), Some((i32::MAX, 0)));
        assert_eq!(anb("2n+99999999999999999999"), Some((2, i32::MAX)));
        assert!(parse_selector_str(":nth-child(n-99999999999999999999)").unwrap().matches(TestElement(None)));
    }

    #[test]
    fn nesting_selector_is_scope_with_zero_specificity() {
        let list = parse_selector_str("& .a").unwrap();
        assert_eq!(list.selectors[0].specificity, Specificity(0, 1, 0));
        // With no scope root `&` is the document root, which the test element is.
        assert!(parse_selector_str("&").unwrap().matches(TestElement(None)));
        assert!(parse_selector_str("&div").is_err());
    }

    #[test]
    fn lang_ranges_use_extended_filtering() {
        for (range, tag, expected) in [("fr", "fr-fr", true), ("fr-fr", "fr-latn-fr", true), ("fr-x-foobar", "fr-latn-fr-x-foobar", true),
            ("*-ch", "de-latn-ch", true), ("de-*-de", "de-de", true), ("fr", "fr-ninechars", false), ("cocoa-bar", "cocoa-1-bar", false),
            ("cocoa-1", "cocoa-1-bar", true), ("de-de", "de-x-de", false), ("fr", "french", false), ("*", "", false)] {
            assert_eq!(lang_range_matches(range, tag), expected, "{range} against {tag}");
        }
    }

    #[test]
    fn part_state_lists_are_forgiving() {
        assert!(parse_selector_str("::part(a):is(ul)").is_ok());
        assert!(parse_selector_str("::part(a):where(nav ul)").is_ok());
        assert!(parse_selector_str("::part(a):has(li)").is_err());
    }
}
