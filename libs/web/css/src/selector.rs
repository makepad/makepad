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
    /// True when the element matches `:target` (the document URL fragment).
    fn is_target(&self) -> bool {
        false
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
pub struct ComplexSelector {
    /// Compounds from the subject (rightmost) leftwards.
    pub compounds: Vec<Compound>,
    pub pseudo_element: Option<PseudoElement>,
    /// `::slotted(<compound>)`: the compound the slotted element matches,
    /// while `compounds` match its slot.
    pub slotted: Option<Compound>,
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
    /// A valid pseudo-element this engine never generates.
    Other,
}

impl PseudoElement {
    pub(crate) fn mask(self) -> u8 {
        match self {
            Self::Before => 1,
            Self::After => 1 << 1,
            Self::Marker => 1 << 2,
            Self::FirstLetter => 1 << 3,
            Self::FirstLine => 1 << 4,
            Self::Backdrop => 1 << 5,
            Self::Selection => 1 << 6,
            Self::Placeholder => 1 << 7,
            Self::Other => 0,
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
    Empty,
    /// `:host` and `:host(<compound>)`.
    Host(Option<Compound>),
    /// `:has(<relative-selector-list>)`.
    Has(Vec<RelativeSelector>),
    /// `:lang(<language-range>#)`.
    Lang(Vec<String>),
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

struct SelParser<'a> {
    t: &'a [Token],
    pos: usize,
    /// Inside `:has()`, which does not nest.
    in_has: bool,
}

impl<'a> SelParser<'a> {
    fn error(&self) -> CssError {
        CssError::InvalidSelector(serialize(self.t))
    }

    fn peek(&self) -> Option<&'a Token> {
        self.t.get(self.pos)
    }

    fn skip_ws(&mut self) -> bool {
        let start = self.pos;
        while let Some(Token::Whitespace) = self.peek() {
            self.pos += 1;
        }
        self.pos > start
    }

    /// `forgiving`: an invalid selector is dropped instead of failing the list.
    fn parse_list(&mut self, forgiving: bool) -> Result<SelectorList, CssError> {
        let mut selectors = Vec::new();
        loop {
            self.skip_ws();
            if self.peek().is_none() {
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
                Some(Token::Comma) => self.pos += 1,
                Some(_) => return Err(self.error()),
            }
        }
        Ok(SelectorList { selectors })
    }

    fn parse_complex(&mut self) -> Result<ComplexSelector, CssError> {
        let mut pseudo_element = None;
        let mut slotted = None;
        let mut parts: Vec<Compound> = Vec::new();
        let first = self.parse_compound(&mut pseudo_element, &mut slotted)?;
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
            if pseudo_element.is_some() || slotted.is_some() {
                return Err(self.error());
            }
            let simples = self.parse_compound(&mut pseudo_element, &mut slotted)?;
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
        if pseudo_element.is_some() {
            specificity.2 += 1;
        }
        if let Some(c) = &slotted {
            specificity = specificity.add(Specificity(0, 0, 1)).add(compound_specificity(c));
        }
        Ok(ComplexSelector { compounds: parts, pseudo_element, slotted, specificity })
    }

    /// A compound standing alone in `:host()` or `::slotted()`: no
    /// combinator, list or pseudo-element.
    fn parse_lone_compound(&self, args: &[Token]) -> Result<Compound, CssError> {
        let start = args.iter().position(|t| *t != Token::Whitespace).unwrap_or(args.len());
        let end = args.iter().rposition(|t| *t != Token::Whitespace).map_or(start, |i| i + 1);
        let args = &args[start..end];
        let mut p = SelParser { t: args, pos: 0, in_has: self.in_has };
        let (mut pseudo_element, mut slotted) = (None, None);
        let simples = p.parse_compound(&mut pseudo_element, &mut slotted).map_err(|_| self.error())?;
        if pseudo_element.is_some() || slotted.is_some() || p.pos != args.len() {
            return Err(self.error());
        }
        Ok(Compound { simples, combinator: Combinator::Descendant })
    }

    fn parse_compound(
        &mut self,
        pseudo_element: &mut Option<PseudoElement>,
        slotted: &mut Option<Compound>,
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
                Some(Token::Hash { value, is_id: true }) if pseudo_element.is_none() && slotted.is_none() => {
                    simples.push(SimpleSelector::Id(value.clone()));
                    self.pos += 1;
                }
                Some(Token::Delim('.')) if pseudo_element.is_none() && slotted.is_none() => {
                    match self.t.get(self.pos + 1) {
                        Some(Token::Ident(name)) => {
                            simples.push(SimpleSelector::Class(name.clone()));
                            self.pos += 2;
                        }
                        _ => return Err(self.error()),
                    }
                }
                Some(Token::LeftBracket) if pseudo_element.is_none() && slotted.is_none() => {
                    let end = block_end(self.t, self.pos);
                    let inner = &self.t[self.pos + 1..end];
                    simples.push(parse_attr(inner).ok_or_else(|| self.error())?);
                    self.pos = (end + 1).min(self.t.len());
                }
                Some(Token::Colon) if pseudo_element.is_none() => {
                    self.pos += 1;
                    if let Some(Token::Colon) = self.peek() {
                        self.pos += 1;
                        match self.peek() {
                            Some(Token::Function(name)) if name.eq_ignore_ascii_case("slotted") => {
                                if slotted.is_some() {
                                    return Err(self.error());
                                }
                                let end = block_end(self.t, self.pos);
                                *slotted = Some(self.parse_lone_compound(&self.t[self.pos + 1..end])?);
                                self.pos = (end + 1).min(self.t.len());
                            }
                            _ => *pseudo_element = Some(self.parse_pseudo_element()?),
                        }
                    } else if slotted.is_some() {
                        return Err(self.error());
                    } else {
                        self.parse_pseudo_class(&mut simples, pseudo_element)?;
                    }
                }
                _ => break,
            }
        }
        if simples.is_empty() && pseudo_element.is_none() && slotted.is_none() {
            return Err(self.error());
        }
        Ok(simples)
    }

    fn parse_pseudo_element(&mut self) -> Result<PseudoElement, CssError> {
        match self.peek() {
            Some(Token::Ident(name)) => {
                self.pos += 1;
                pseudo_element_named(&name.to_ascii_lowercase(), true).ok_or_else(|| self.error())
            }
            // Other functional pseudo-elements (`::part()`) never match here.
            Some(Token::Function(_)) => {
                self.pos = (block_end(self.t, self.pos) + 1).min(self.t.len());
                Ok(PseudoElement::Other)
            }
            _ => Err(self.error()),
        }
    }

    fn parse_pseudo_class(
        &mut self,
        simples: &mut Vec<SimpleSelector>,
        pseudo_element: &mut Option<PseudoElement>,
    ) -> Result<(), CssError> {
        use PseudoClass as P;
        match self.peek() {
            Some(Token::Ident(name)) => {
                self.pos += 1;
                let name = name.to_ascii_lowercase();
                let pc = match name.as_str() {
                    "first-child" => P::FirstChild,
                    "last-child" => P::LastChild,
                    "only-child" => P::OnlyChild,
                    "first-of-type" => P::FirstOfType,
                    "last-of-type" => P::LastOfType,
                    "only-of-type" => P::OnlyOfType,
                    "hover" => P::Hover,
                    "active" => P::Active,
                    "focus" | "focus-visible" => P::Focus,
                    "focus-within" => P::FocusWithin,
                    "checked" => P::Checked,
                    "disabled" => P::Disabled,
                    "enabled" => P::Enabled,
                    "required" => P::Required,
                    "optional" => P::Optional,
                    "read-only" => P::ReadOnly,
                    "read-write" => P::ReadWrite,
                    "link" => P::Link,
                    "visited" => P::Visited,
                    "any-link" => P::AnyLink,
                    "root" => P::Root,
                    "scope" => P::Scope,
                    "target" => P::Target,
                    "valid" => P::Valid,
                    "invalid" => P::Invalid,
                    "empty" => P::Empty,
                    "host" => P::Host(None),
                    "defined" => P::Defined,
                    "indeterminate" | "placeholder-shown" | "default"
                    | "in-range" | "out-of-range" | "fullscreen" | "modal" | "popover-open"
                    | "autofill" | "user-invalid" | "user-valid"
                    | "target-within" | "picture-in-picture" | "playing" | "paused" => P::Never,
                    // CSS 2 pseudo-elements written with one colon.
                    "before" | "after" | "first-line" | "first-letter" => {
                        *pseudo_element = pseudo_element_named(&name, false);
                        return Ok(());
                    }
                    n if n.starts_with("-webkit-") || n.starts_with("-moz-") || n.starts_with("-ms-") => {
                        P::Never
                    }
                    _ => return Err(self.error()),
                };
                simples.push(SimpleSelector::Pseudo(pc));
                Ok(())
            }
            Some(Token::Function(name)) => {
                let end = block_end(self.t, self.pos);
                let args = &self.t[self.pos + 1..end];
                self.pos = (end + 1).min(self.t.len());
                let name = name.to_ascii_lowercase();
                let in_has = self.in_has;
                // Pseudo-elements never match inside these arguments (Selectors 4 §3.6.3):
                // a forgiving list drops such a selector, an unforgiving one is invalid.
                let sub = |t: &[Token], forgiving: bool| -> Result<SelectorList, CssError> {
                    let mut list = SelParser { t, pos: 0, in_has }.parse_list(forgiving)?;
                    let n = list.selectors.len();
                    list.selectors.retain(|s| s.pseudo_element.is_none() && s.slotted.is_none());
                    if !forgiving && (list.selectors.len() != n || n == 0) {
                        return Err(CssError::InvalidSelector(serialize(t)));
                    }
                    Ok(list)
                };
                let pc = match name.as_str() {
                    "not" => P::Not(sub(args, false)?),
                    "is" | "matches" | "-webkit-any" | "-moz-any" => P::Is(sub(args, true)?),
                    "where" => P::Where(sub(args, true)?),
                    "has" if !in_has => P::Has(parse_relative_list(args).ok_or_else(|| self.error())?),
                    "nth-child" | "nth-last-child" => {
                        let of_at = args
                            .iter()
                            .position(|t| matches!(t, Token::Ident(n) if n.eq_ignore_ascii_case("of")));
                        let (anb, of) = match of_at {
                            Some(i) => (&args[..i], Some(sub(&args[i + 1..], false)?)),
                            None => (args, None),
                        };
                        let (a, b) = parse_an_plus_b(anb).ok_or_else(|| self.error())?;
                        if name == "nth-child" {
                            P::NthChild { a, b, of }
                        } else {
                            P::NthLastChild { a, b, of }
                        }
                    }
                    "nth-of-type" | "nth-last-of-type" => {
                        let (a, b) = parse_an_plus_b(args).ok_or_else(|| self.error())?;
                        if name == "nth-of-type" {
                            P::NthOfType { a, b }
                        } else {
                            P::NthLastOfType { a, b }
                        }
                    }
                    "host" => P::Host(Some(self.parse_lone_compound(args)?)),
                    "lang" => {
                        let mut langs = Vec::new();
                        for part in crate::values::split_commas(args) {
                            match crate::shorthand::trim(part) {
                                [Token::Ident(s) | Token::String(s)] if !s.is_empty() => langs.push(s.to_ascii_lowercase()),
                                _ => return Err(self.error()),
                            }
                        }
                        if langs.is_empty() {
                            return Err(self.error());
                        }
                        P::Lang(langs)
                    }
                    "dir" | "host-context" | "state" => P::Never,
                    _ => return Err(self.error()),
                };
                simples.push(SimpleSelector::Pseudo(pc));
                Ok(())
            }
            _ => Err(self.error()),
        }
    }
}

/// `<relative-selector-list>`, unforgiving, without pseudo-elements or `:has()`.
fn parse_relative_list(args: &[Token]) -> Option<Vec<RelativeSelector>> {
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
        if p.pos != rest.len() || selector.pseudo_element.is_some() || selector.slotted.is_some() {
            return None;
        }
        out.push(RelativeSelector { leading: leading.unwrap_or(Combinator::Descendant), selector });
    }
    Some(out)
}

fn pseudo_element_named(name: &str, allow_unknown_vendor: bool) -> Option<PseudoElement> {
    Some(match name {
        "before" => PseudoElement::Before,
        "after" => PseudoElement::After,
        "first-line" => PseudoElement::FirstLine,
        "first-letter" => PseudoElement::FirstLetter,
        "placeholder" => PseudoElement::Placeholder,
        "selection" => PseudoElement::Selection,
        "marker" => PseudoElement::Marker,
        "backdrop" => PseudoElement::Backdrop,
        "file-selector-button" | "cue" | "target-text" | "spelling-error"
        | "grammar-error" => PseudoElement::Other,
        n if allow_unknown_vendor && (n.starts_with("-webkit-") || n.starts_with("-moz-") || n.starts_with("-ms-")) => {
            PseudoElement::Other
        }
        _ => return None,
    })
}

fn parse_attr(inner: &[Token]) -> Option<SimpleSelector> {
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
fn parse_an_plus_b(tokens: &[Token]) -> Option<(i32, i32)> {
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
        SimpleSelector::Pseudo(p) => match p {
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
        self.compounds.iter().any(|c| c.simples.iter().any(simple_has_scope))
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
mod tests {
    use super::*;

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
