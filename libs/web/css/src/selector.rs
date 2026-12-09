#![forbid(unsafe_code)]
//! Selectors Level 4: grammar, specificity and a right-to-left matcher.

use crate::tokenizer::{block_end, serialize, tokenize, Token};
use std::fmt;

/// Dynamic element state the matcher asks the document for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PseudoState {
    pub hover: bool,
    pub active: bool,
    pub focus: bool,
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
    /// Visits each attribute local name present on the element and returns `true` when supported.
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
    /// The element's own language from a source other than its `lang` /
    /// `xml:lang` attributes (`None` to read those).
    fn lang(&self) -> Option<&str> {
        None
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
    pub names: Vec<String>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Combinator {
    Descendant,
    Child,
    NextSibling,
    SubsequentSibling,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PseudoElement {
    Before,
    After,
    FirstLine,
    FirstLetter,
    Placeholder,
    Backdrop,
    Selection,
    Marker,
    /// `::scroll-marker-group` (CSS Overflow 5 §3).
    ScrollMarkerGroup,
    /// `::scroll-marker`.
    ScrollMarker,
    /// `::scroll-button(*)`, whose rules apply to every scroll button.
    ScrollButtonAny,
    ScrollButtonUp,
    ScrollButtonDown,
    ScrollButtonLeft,
    ScrollButtonRight,
    ScrollButtonBlockStart,
    ScrollButtonBlockEnd,
    ScrollButtonInlineStart,
    ScrollButtonInlineEnd,
    /// `::column` (CSS Multicol 2).
    Column,
    /// `::column::scroll-marker`: two chained pseudo-elements.
    ColumnScrollMarker,
    /// A valid pseudo-element this engine never generates. Stays last: the
    /// rule set indexes its pseudo buckets by `pseudo as usize`.
    Other,
}

impl PseudoElement {
    pub(crate) fn mask(self) -> u32 {
        match self {
            Self::Other => 0,
            other => 1 << other as u32,
        }
    }

    /// The pseudo-element as written in a selector (`::scroll-button(up)`).
    pub fn css_name(self) -> &'static str {
        match self {
            Self::Before => "::before",
            Self::After => "::after",
            Self::FirstLine => "::first-line",
            Self::FirstLetter => "::first-letter",
            Self::Placeholder => "::placeholder",
            Self::Backdrop => "::backdrop",
            Self::Selection => "::selection",
            Self::Marker => "::marker",
            Self::ScrollMarkerGroup => "::scroll-marker-group",
            Self::ScrollMarker => "::scroll-marker",
            Self::ScrollButtonAny => "::scroll-button(*)",
            Self::ScrollButtonUp => "::scroll-button(up)",
            Self::ScrollButtonDown => "::scroll-button(down)",
            Self::ScrollButtonLeft => "::scroll-button(left)",
            Self::ScrollButtonRight => "::scroll-button(right)",
            Self::ScrollButtonBlockStart => "::scroll-button(block-start)",
            Self::ScrollButtonBlockEnd => "::scroll-button(block-end)",
            Self::ScrollButtonInlineStart => "::scroll-button(inline-start)",
            Self::ScrollButtonInlineEnd => "::scroll-button(inline-end)",
            Self::Column => "::column",
            Self::ColumnScrollMarker => "::column::scroll-marker",
            Self::Other => "::-untracked",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttrOp {
    Exists,
    Equals,
    Includes,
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NsPrefix {
    /// Any namespace (`*|`, or unqualified type/universal with no default `@namespace`).
    Any,
    /// No namespace (`|`, or unqualified attribute selector).
    None,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SimpleSelector {
    Universal(NsPrefix),
    /// Lowercase type name with namespace qualification.
    Type(NsPrefix, String),
    Id(String),
    Class(String),
    Attr { ns: NsPrefix, name: String, op: AttrOp, value: String, case: AttrCase },
    Pseudo(PseudoClass),
    /// A pseudo-class written after the selector's pseudo-element
    /// (`::scroll-marker:target-current`): it tests the pseudo-element's
    /// state, never the originating element. Kept in the subject compound.
    PostPseudo(PseudoClass),
}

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
    Root,
    Scope,
    Target,
    /// `:modal`: a modal dialog in the top layer.
    Modal,
    /// `:popover-open`: a showing popover.
    PopoverOpen,
    Empty,
    /// `:host` and `:host(<compound>)`.
    Host(Option<Compound>),
    /// `:has(<relative-selector-list>)`.
    Has(Vec<RelativeSelector>),
    /// `:lang(<language-range>#)`.
    Lang(Vec<String>),
    /// `:dir(ltr | rtl)`.
    Dir(crate::style::Direction),
    /// `:fullscreen`.
    Fullscreen,
    /// `:target-current`, `:target-before`, `:target-after` (CSS Overflow 5 §5):
    /// a scroll marker's position relative to its group's current target.
    TargetCurrent,
    TargetBefore,
    TargetAfter,
    Defined,
    /// A valid pseudo-class whose state this engine does not track.
    Never,
}

/// Parses a selector list from CSS text.
pub fn parse_selector_str(selector: &str) -> Result<SelectorList, CssError> {
    parse_selector_list(&tokenize(selector))
}

/// Parses a selector list; any invalid selector fails the whole list.
pub fn parse_selector_list(tokens: &[Token]) -> Result<SelectorList, CssError> {
    let mut p = SelParser { t: tokens, pos: 0, in_has: false };
    let list = p.parse_list(false)?;
    if list.selectors.is_empty() {
        return Err(p.error());
    }
    Ok(list)
}

/// Parses a forgiving selector list (`@scope` start/end preludes): invalid
/// selectors are dropped rather than failing the whole list.
pub(crate) fn parse_selector_list_forgiving(tokens: &[Token]) -> SelectorList {
    let mut p = SelParser { t: tokens, pos: 0, in_has: false };
    p.parse_list(true).unwrap_or_default()
}

pub(crate) struct SelParser<'a> {
    pub(crate) t: &'a [Token],
    pub(crate) pos: usize,
    /// Inside `:has()`, which does not nest.
    pub(crate) in_has: bool,
}

impl<'a> SelParser<'a> {
    pub(crate) fn error(&self) -> CssError {
        CssError::InvalidSelector(serialize(self.t))
    }

    pub(crate) fn peek(&self) -> Option<&'a Token> {
        self.t.get(self.pos)
    }

    pub(crate) fn skip_ws(&mut self) -> bool {
        let start = self.pos;
        while let Some(Token::Whitespace) = self.peek() {
            self.pos += 1;
        }
        self.pos > start
    }

    /// `forgiving`: an invalid selector is dropped instead of failing the list.
    pub(crate) fn parse_list(&mut self, forgiving: bool) -> Result<SelectorList, CssError> {
        let mut selectors = Vec::new();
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
                    self.pos = start;
                    while let Some(tok) = self.peek() {
                        if *tok == Token::Comma {
                            break;
                        }
                        self.pos = if tok.is_open() {
                            (block_end(self.t, self.pos) + 1).min(self.t.len())
                        } else {
                            self.pos + 1
                        };
                    }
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

    pub(crate) fn parse_complex(&mut self) -> Result<ComplexSelector, CssError> {
        let mut pseudo_element = None;
        let (mut slotted, mut part) = (None, None);
        let mut parts: Vec<Compound> = Vec::new();
        let first = self.parse_compound(&mut pseudo_element, &mut slotted, &mut part)?;
        parts.push(Compound { simples: first, combinator: Combinator::Descendant });
        loop {
            let had_ws = self.skip_ws();
            let combinator = match self.peek() {
                None | Some(Token::Comma) => break,
                Some(Token::Delim('>')) => Some(Combinator::Child),
                Some(Token::Delim('+')) => Some(Combinator::NextSibling),
                Some(Token::Delim('~')) => Some(Combinator::SubsequentSibling),
                Some(_) if had_ws => None,
                Some(_) => return Err(self.error()),
            };
            if combinator.is_some() {
                self.pos += 1;
                self.skip_ws();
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
        let mut specificity = Specificity::default();
        for c in &parts {
            for s in &c.simples {
                specificity = specificity.add(simple_specificity(s));
            }
        }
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

    /// A compound standing alone in `:host()` or `::slotted()`: no
    /// combinator, list or pseudo-element.
    pub(crate) fn parse_lone_compound(&self, args: &[Token]) -> Result<Compound, CssError> {
        let start = args.iter().position(|t| *t != Token::Whitespace).unwrap_or(args.len());
        let end = args.iter().rposition(|t| *t != Token::Whitespace).map_or(start, |i| i + 1);
        let args = &args[start..end];
        let mut p = SelParser { t: args, pos: 0, in_has: self.in_has };
        let (mut pseudo_element, mut slotted, mut part) = (None, None, None);
        let simples = p.parse_compound(&mut pseudo_element, &mut slotted, &mut part).map_err(|_| self.error())?;
        if pseudo_element.is_some() || slotted.is_some() || part.is_some() || p.pos != args.len() {
            return Err(self.error());
        }
        Ok(Compound { simples, combinator: Combinator::Descendant })
    }

    pub(crate) fn parse_compound(
        &mut self,
        pseudo_element: &mut Option<PseudoElement>,
        slotted: &mut Option<Compound>,
        part: &mut Option<Box<PartSelector>>,
    ) -> Result<Vec<SimpleSelector>, CssError> {
        let mut simples = Vec::new();
        match self.peek() {
            Some(Token::Delim('|')) => {
                match self.t.get(self.pos + 1) {
                    Some(Token::Ident(name)) => {
                        simples.push(SimpleSelector::Type(NsPrefix::None, name.to_ascii_lowercase()));
                        self.pos += 2;
                    }
                    Some(Token::Delim('*')) => {
                        simples.push(SimpleSelector::Universal(NsPrefix::None));
                        self.pos += 2;
                    }
                    _ => return Err(self.error()),
                }
            }
            Some(Token::Delim('*')) if matches!(self.t.get(self.pos + 1), Some(Token::Delim('|'))) => {
                match self.t.get(self.pos + 2) {
                    Some(Token::Ident(name)) => {
                        simples.push(SimpleSelector::Type(NsPrefix::Any, name.to_ascii_lowercase()));
                        self.pos += 3;
                    }
                    Some(Token::Delim('*')) => {
                        simples.push(SimpleSelector::Universal(NsPrefix::Any));
                        self.pos += 3;
                    }
                    _ => return Err(self.error()),
                }
            }
            Some(Token::Ident(_)) if matches!(self.t.get(self.pos + 1), Some(Token::Delim('|'))) => {
                // Named namespace prefixes require `@namespace`; undeclared prefixes are invalid.
                return Err(self.error());
            }
            Some(Token::Ident(name)) => {
                simples.push(SimpleSelector::Type(NsPrefix::Any, name.to_ascii_lowercase()));
                self.pos += 1;
            }
            Some(Token::Delim('*')) => {
                simples.push(SimpleSelector::Universal(NsPrefix::Any));
                self.pos += 1;
            }
            _ => {}
        }
        loop {
            match self.peek() {
                // `#123` is a hash token but no identifier, so no id selector.
                Some(Token::Hash { value, is_id: true }) if pseudo_element.is_none() && slotted.is_none() && part.is_none() => {
                    simples.push(SimpleSelector::Id(value.clone()));
                    self.pos += 1;
                }
                Some(Token::Delim('.')) if pseudo_element.is_none() && slotted.is_none() && part.is_none() => {
                    match self.t.get(self.pos + 1) {
                        Some(Token::Ident(name)) => {
                            simples.push(SimpleSelector::Class(name.clone()));
                            self.pos += 2;
                        }
                        _ => return Err(self.error()),
                    }
                }
                Some(Token::LeftBracket) if pseudo_element.is_none() && slotted.is_none() && part.is_none() => {
                    let end = block_end(self.t, self.pos);
                    let inner = &self.t[self.pos + 1..end];
                    simples.push(parse_attr(inner).ok_or_else(|| self.error())?);
                    self.pos = (end + 1).min(self.t.len());
                }
                Some(Token::Colon) if pseudo_element.is_some() => self.parse_after_pseudo(&mut simples, pseudo_element)?,
                Some(Token::Colon) => {
                    self.pos += 1;
                    if let Some(Token::Colon) = self.peek() {
                        self.pos += 1;
                        match self.peek() {
                            Some(Token::Function(name)) if name.eq_ignore_ascii_case("part") => {
                                if part.is_some() || slotted.is_some() { return Err(self.error()); }
                                let end = block_end(self.t, self.pos);
                                let mut names = Vec::new();
                                for word in self.t[self.pos + 1..end].split(|t| *t == Token::Whitespace).filter(|w| !w.is_empty()) {
                                    let [Token::Ident(name)] = word else { return Err(self.error()) };
                                    names.push(name.clone());
                                }
                                if names.is_empty() { return Err(self.error()); }
                                *part = Some(Box::new(PartSelector { names, state: Vec::new() }));
                                self.pos = (end + 1).min(self.t.len());
                            }
                            Some(Token::Function(name)) if name.eq_ignore_ascii_case("slotted") => {
                                if slotted.is_some() || part.is_some() {
                                    return Err(self.error());
                                }
                                let end = block_end(self.t, self.pos);
                                *slotted = Some(self.parse_lone_compound(&self.t[self.pos + 1..end])?);
                                self.pos = (end + 1).min(self.t.len());
                            }
                            _ => {
                                let pe = self.parse_pseudo_element()?;
                                if part.is_some() && !matches!(pe, PseudoElement::Before | PseudoElement::After | PseudoElement::Marker
                                    | PseudoElement::Placeholder | PseudoElement::FirstLetter | PseudoElement::FirstLine) {
                                    return Err(self.error());
                                }
                                *pseudo_element = Some(pe);
                            }
                        }
                    } else if slotted.is_some() {
                        return Err(self.error());
                    } else if let Some(part) = part {
                        self.parse_pseudo_class(&mut part.state, pseudo_element)?;
                        if pseudo_element.is_none() && !part.state.last().is_some_and(part_state_allowed) {
                            return Err(self.error());
                        }
                    } else {
                        self.parse_pseudo_class(&mut simples, pseudo_element)?;
                    }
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
pub(crate) fn parse_relative_list(args: &[Token]) -> Option<Vec<RelativeSelector>> {
    let mut out = Vec::new();
    for part in crate::values::split_commas(args) {
        let part = crate::shorthand::trim(part);
        let leading = match part.first()? {
            Token::Delim('>') => Some(Combinator::Child),
            Token::Delim('+') => Some(Combinator::NextSibling),
            Token::Delim('~') => Some(Combinator::SubsequentSibling),
            _ => None,
        };
        let rest = crate::shorthand::trim(&part[usize::from(leading.is_some())..]);
        let mut p = SelParser { t: rest, pos: 0, in_has: true };
        let selector = p.parse_complex().ok()?;
        if p.pos != rest.len() || selector.pseudo_element.is_some() || selector.slotted.is_some() || selector.part.is_some() {
            return None;
        }
        out.push(RelativeSelector { leading: leading.unwrap_or(Combinator::Descendant), selector });
    }
    Some(out)
}


pub(crate) fn parse_attr(inner: &[Token]) -> Option<SimpleSelector> {
    let s = crate::shorthand::trim(inner);
    let (ns, name, rest) = match s {
        [Token::Delim('|'), Token::Ident(name), rest @ ..] => (NsPrefix::None, name.to_ascii_lowercase(), rest),
        [Token::Delim('*'), Token::Delim('|'), Token::Ident(name), rest @ ..] => {
            (NsPrefix::Any, name.to_ascii_lowercase(), rest)
        }
        [Token::Ident(name), rest @ ..] => {
            if matches!(rest.first(), Some(Token::Delim('|'))) && !matches!(rest.get(1), Some(Token::Delim('='))) {
                // Undeclared namespace prefix `[ns|attr]` or malformed `[ns|...]`.
                return None;
            }
            (NsPrefix::None, name.to_ascii_lowercase(), rest)
        }
        _ => return None,
    };
    let rest = crate::shorthand::trim(rest);
    if rest.is_empty() {
        return Some(SimpleSelector::Attr { ns, name, op: AttrOp::Exists, value: String::new(), case: AttrCase::Default });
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
        other @ (Token::Number { .. } | Token::Dimension { .. }) => serialize(std::slice::from_ref(other)),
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
    Some(SimpleSelector::Attr { ns, name, op, value, case })
}

/// Parses the `An+B` microsyntax over tokens (CSS Syntax 3 §6): `odd`,
/// `even`, `3`, `2n`, `-n+3`, `2n - 1`, `2n + 1`. Whitespace may surround the
/// sign between the parts only (`2 n`, `- n`, `2n + -1` are invalid).
pub(crate) fn parse_an_plus_b(tokens: &[Token]) -> Option<(i32, i32)> {
    let t: &[Token] = crate::shorthand::trim(tokens);
    let int = |v: f32| (v.fract() == 0.0 && v.abs() < 1e9).then_some(v as i32);
    // `n` dimensions and idents: `2n`, `-n`, `n-3` (`-` ends the name), `2n-`.
    let a_of = |num: Option<f32>, unit: &str, neg: bool| -> Option<(i32, Option<i32>, bool)> {
        let a = match num { Some(v) => int(v)?, None if neg => -1, None => 1 };
        let u = unit.to_ascii_lowercase();
        match u.as_str() {
            "n" => Some((a, None, false)),
            "n-" => Some((a, None, true)),
            _ => u.strip_prefix("n-").filter(|d| d.bytes().all(|b| b.is_ascii_digit())).and_then(|d| d.parse::<i32>().ok()).map(|b| (a, Some(-b), false)),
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
        (None, true, [n @ Token::Number { value, .. }]) if signless(n) => Some((a, -int(*value)?)),
        (None, false, [Token::Number { value, is_integer: true, has_sign: true }]) => Some((a, int(*value)?)),
        (None, false, [Token::Delim(c @ ('+' | '-')), n @ Token::Number { value, .. }]) if signless(n) => {
            Some((a, if *c == '-' { -int(*value)? } else { int(*value)? }))
        }
        _ => None,
    }
}

fn part_state_allowed(s: &SimpleSelector) -> bool {
    use PseudoClass as P;
    let SimpleSelector::Pseudo(p) = s else { return false };
    match p {
        P::FirstChild | P::LastChild | P::OnlyChild | P::FirstOfType | P::LastOfType | P::OnlyOfType
        | P::NthChild { .. } | P::NthLastChild { .. } | P::NthOfType { .. } | P::NthLastOfType { .. }
        | P::Root | P::Empty | P::Host(_) | P::Scope | P::Has(_) => false,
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
            PseudoClass::Where(_) => Specificity(0, 0, 0),
            PseudoClass::Is(list) | PseudoClass::Not(list) => list_specificity(list),
            PseudoClass::NthChild { of: Some(list), .. }
            | PseudoClass::NthLastChild { of: Some(list), .. } => {
                Specificity(0, 1, 0).add(list_specificity(list))
            }
            PseudoClass::Host(Some(c)) => Specificity(0, 1, 0).add(compound_specificity(c)),
            PseudoClass::Has(rel) => rel.iter().map(|r| r.selector.specificity).max().unwrap_or_default(),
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
        PseudoClass::Host(Some(c)) => c.simples.iter().any(simple_has_scope),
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
}
