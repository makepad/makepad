#![forbid(unsafe_code)]
//! Pseudo-class and pseudo-element parsing (Selectors 4 §3.5-3.6, CSS
//! Pseudo-Elements 4), split from `selector.rs`.
use crate::selector::*;
use crate::tokenizer::{serialize, Token};

impl<'a> SelParser<'a> {
    pub(crate) fn parse_pseudo_element(&mut self) -> Result<PseudoElement, CssError> {
        match self.peek() {
            Some(Token::Ident(name)) => {
                self.pos += 1;
                let name = name.to_ascii_lowercase();
                if self.grammar == Grammar::Supports && KNOWN_WEBKIT.contains(&name.as_str()) {
                    return Ok(PseudoElement::Other);
                }
                pseudo_element_named(&name, self.grammar != Grammar::Supports).ok_or_else(|| self.error())
            }
            Some(Token::Function(name)) => {
                let (args, closed) = self.take_block();
                let pseudo = if name.eq_ignore_ascii_case("picker") {
                    let select = crate::values::comp_ident(crate::shorthand::trim(args))
                        .is_some_and(|n| n.eq_ignore_ascii_case("select"));
                    select.then_some(PseudoElement::PickerSelect)
                } else if !closed {
                    None
                } else if name.eq_ignore_ascii_case("scroll-button") {
                    crate::carousel_props::scroll_button_named(args)
                } else if VIEW_TRANSITION_PARTS.iter().any(|n| name.eq_ignore_ascii_case(n)) && pt_name_and_class(args) {
                    Some(PseudoElement::ViewTransitionPart)
                } else {
                    None
                };
                pseudo.ok_or_else(|| self.error())
            }
            _ => Err(self.error()),
        }
    }

    /// What may follow a pseudo-element in its compound: `::scroll-marker`
    /// after `::column`, or a pseudo-class that tests the pseudo-element's
    /// own state (kept as [`SimpleSelector::PostPseudo`]).
    pub(crate) fn parse_after_pseudo(
        &mut self,
        simples: &mut Vec<SimpleSelector>,
        pseudo_element: &mut Option<PseudoElement>,
    ) -> Result<(), CssError> {
        let Some(pe) = *pseudo_element else { return Err(self.error()) };
        // The pseudo-element just read, when it names a highlight (CSS Pseudo-Elements 4 §3),
        // which takes no user-action state.
        let highlight = self.pos.checked_sub(1).and_then(|i| match self.t.get(i) {
            Some(Token::Ident(n)) => HIGHLIGHTS.iter().find(|h| n.eq_ignore_ascii_case(h)).copied(),
            _ => None,
        });
        self.pos += 1;
        if highlight == Some("search-text") {
            // `:current` and `:not(:current)` pick between the search matches.
            let current = |t: Option<&Token>| matches!(t, Some(Token::Ident(n)) if n.eq_ignore_ascii_case("current"));
            // Nothing follows either one.
            let ended = |p: &Self| if matches!(p.peek(), Some(Token::Colon)) { Err(p.error()) } else { Ok(()) };
            if current(self.peek()) {
                simples.push(SimpleSelector::PostPseudo(PseudoClass::SearchCurrent(true)));
                self.pos += 1;
                return ended(self);
            }
            if matches!(self.peek(), Some(Token::Function(n)) if n.eq_ignore_ascii_case("not")) {
                let (args, _) = self.take_block();
                if matches!(args, [Token::Colon, t] if current(Some(t))) {
                    simples.push(SimpleSelector::PostPseudo(PseudoClass::SearchCurrent(false)));
                    return ended(self);
                }
            }
        }
        if highlight.is_some() || matches!(pe, PseudoElement::Selection | PseudoElement::Highlight) {
            return Err(self.error());
        }
        // `::details-content` is element-like (CSS Pseudo-Elements 4 §4.5): it takes its own
        // box pseudo-elements and the state pseudo-classes that do not look at the tree.
        let details_content = self.pos.checked_sub(2).and_then(|i| self.t.get(i))
            .is_some_and(|t| matches!(t, Token::Ident(n) if n.eq_ignore_ascii_case("details-content")));
        if details_content {
            let part = |t: Option<&Token>, names: &[&str]| matches!(t,
                Some(Token::Ident(n) | Token::Function(n)) if names.iter().any(|w| n.eq_ignore_ascii_case(w)));
            if matches!(self.peek(), Some(Token::Colon)) {
                self.pos += 1;
                if !part(self.peek(), &["before", "after", "first-line", "first-letter", "marker"]) {
                    return Err(self.error());
                }
                self.pos += 1;
                return Ok(());
            }
            if !part(self.peek(), &["hover", "active", "focus", "focus-visible", "focus-within", "lang", "dir"]) {
                return Err(self.error());
            }
            let mut state = Vec::new();
            return self.parse_pseudo_class(&mut state, &mut None);
        }
        if let Some(Token::Colon) = self.peek() {
            self.pos += 1;
            if pe == PseudoElement::PickerSelect {
                // Keep chained selectors distinct from pseudo-elements of the originating control.
                let nested = self.parse_pseudo_element()?;
                *pseudo_element = Some(if nested == pe { pe } else { PseudoElement::Other });
                return Ok(());
            }
            // `::before::marker` and `::after::marker`, never generated here.
            if matches!(pe, PseudoElement::Before | PseudoElement::After)
                && matches!(self.peek(), Some(Token::Ident(n)) if n.eq_ignore_ascii_case("marker"))
            {
                self.pos += 1;
                *pseudo_element = Some(PseudoElement::Other);
                return Ok(());
            }
            let chained = matches!(self.peek(), Some(Token::Ident(n)) if n.eq_ignore_ascii_case("scroll-marker"));
            let no_post = !simples.iter().any(|s| matches!(s, SimpleSelector::PostPseudo(_)));
            if pe != PseudoElement::Column || !chained || !no_post {
                return Err(self.error());
            }
            self.pos += 1;
            *pseudo_element = Some(PseudoElement::ColumnScrollMarker);
            return Ok(());
        }
        let mut one = Vec::new();
        let mut legacy = None;
        self.parse_pseudo_class(&mut one, &mut legacy)?;
        match one.pop() {
            Some(SimpleSelector::Pseudo(pc)) if legacy.is_none() && crate::carousel_props::post_pseudo_allowed(pe, &pc) => {
                simples.push(SimpleSelector::PostPseudo(pc));
                Ok(())
            }
            _ => Err(self.error()),
        }
    }

    pub(crate) fn parse_pseudo_class(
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
                    "focus" => P::Focus,
                    "focus-visible" => P::FocusVisible,
                    "focus-within" => P::FocusWithin,
                    "checked" => P::Checked,
                    "disabled" => P::Disabled,
                    "enabled" => P::Enabled,
                    "required" => P::Required,
                    "optional" => P::Optional,
                    "read-only" => P::ReadOnly,
                    "read-write" => P::ReadWrite,
                    "link" if self.in_has => P::RelativeLink,
                    "visited" if self.in_has => P::RelativeVisited,
                    "link" => P::Link,
                    "visited" => P::Visited,
                    "any-link" => P::AnyLink,
                    "root" => P::Root,
                    "scope" => P::Scope,
                    "target" => P::Target,
                    "modal" => P::Modal,
                    "popover-open" => P::PopoverOpen,
                    "valid" => P::Valid,
                    "invalid" => P::Invalid,
                    "empty" => P::Empty,
                    "host" => P::Host(None),
                    "defined" => P::Defined,
                    "animated-image" | "optimum" | "suboptimum" | "even-less-good"
                    | "future" | "past" | "xr-overlay" | "active-view-transition" if self.grammar == Grammar::Query => return Err(self.error()),
                    "animated-image" => P::AnimatedImage,
                    "optimum" => P::Meter(crate::ua::MeterRegion::Optimum),
                    "suboptimum" => P::Meter(crate::ua::MeterRegion::Suboptimum),
                    "even-less-good" => P::Meter(crate::ua::MeterRegion::EvenLessGood),
                    "heading" => P::Heading(Vec::new()),
                    "fullscreen" => P::Fullscreen,
                    "target-current" => P::TargetCurrent,
                    "target-before" => P::TargetBefore,
                    "target-after" => P::TargetAfter,
                    "placeholder-shown" => P::PlaceholderShown,
                    "indeterminate" => P::Indeterminate,
                    "default" => P::Default,
                    "in-range" => P::InRange,
                    "out-of-range" => P::OutOfRange,
                    "autofill" | "user-invalid" | "user-valid" | "future" | "past" | "xr-overlay" | "active-view-transition"
                    | "target-within" | "picture-in-picture" | "playing" | "paused" => P::Never,
                    "has-slotted" => P::HasSlotted(None),
                    // `:open` is its attribute test on the elements that have the state; the
                    // `:where()` keeps the specificity of one pseudo-class.
                    "open" if self.grammar == Grammar::Query => P::Open,
                    "open" => {
                        push_open(simples);
                        return Ok(());
                    }
                    "-webkit-autofill" => P::Never,
                    "-webkit-any-link" => P::AnyLink,
                    "-webkit-full-screen" => P::Fullscreen,
                    "-webkit-drag" => P::Never,
                    // CSS 2 pseudo-elements written with one colon.
                    "before" | "after" | "first-line" | "first-letter" => {
                        *pseudo_element = pseudo_element_named(&name, false);
                        return Ok(());
                    }
                    _ => return Err(self.error()),
                };
                simples.push(SimpleSelector::Pseudo(pc));
                Ok(())
            }
            Some(Token::Function(name)) => {
                let (args, _) = self.take_block();
                let name = name.to_ascii_lowercase();
                let in_has = self.in_has;
                // Pseudo-elements never match inside these arguments (Selectors 4 §3.6.3):
                // a forgiving list drops such a selector, an unforgiving one is invalid.
                let grammar = self.grammar;
                let parse_position = if grammar == Grammar::Query { query_an_plus_b } else { parse_an_plus_b };
                let sub = |t: &[Token], forgiving: bool| -> Result<SelectorList, CssError> {
                    let forgiving = forgiving && grammar != Grammar::Supports;
                    let mut list = SelParser { t, pos: 0, in_has, grammar, argument: true }.parse_list(forgiving)?;
                    let n = list.selectors.len();
                    list.selectors.retain(ComplexSelector::targets_element);
                    if !forgiving && (list.selectors.len() != n || n == 0) {
                        return Err(CssError::InvalidSelector(serialize(t)));
                    }
                    Ok(list)
                };
                let pc = match name.as_str() {
                    "not" => P::Not(sub(args, false)?),
                    "is" | "matches" | "-webkit-any" | "-moz-any" => P::Is(sub(args, true)?),
                    "where" => P::Where(sub(args, true)?),
                    "link-to" if grammar != Grammar::Query => P::LinkTo(Box::new(crate::navigation::Location::parse(args).ok_or_else(|| self.error())?)),
                    "has" if !in_has => P::Has(parse_relative_list(args, grammar).ok_or_else(|| self.error())?),
                    "nth-child" | "nth-last-child" => {
                        let of_at = args
                            .iter()
                            .position(|t| matches!(t, Token::Ident(n) if n.eq_ignore_ascii_case("of")));
                        let (anb, of) = match of_at {
                            Some(i) => (&args[..i], Some(sub(&args[i + 1..], false)?)),
                            None => (args, None),
                        };
                        let (a, b) = parse_position(anb).ok_or_else(|| self.error())?;
                        if name == "nth-child" {
                            P::NthChild { a, b, of }
                        } else {
                            P::NthLastChild { a, b, of }
                        }
                    }
                    "nth-of-type" | "nth-last-of-type" => {
                        let (a, b) = parse_position(args).ok_or_else(|| self.error())?;
                        if name == "nth-of-type" {
                            P::NthOfType { a, b }
                        } else {
                            P::NthLastOfType { a, b }
                        }
                    }
                    "host" => P::Host(Some(self.parse_lone_compound(args)?)),
                    "lang" => {
                        let mut langs = Vec::new();
                        for part in crate::values::comma_items(args) {
                            match crate::shorthand::trim(part) {
                                [Token::Ident(s) | Token::String(s)] if !s.is_empty() => langs.push(crate::values::lowercase(s).into()),
                                _ => return Err(self.error()),
                            }
                        }
                        if langs.is_empty() {
                            return Err(self.error());
                        }
                        P::Lang(langs)
                    }
                    // Selectors 4 §7.1: other identifiers are valid and match nothing.
                    "dir" => match crate::shorthand::trim(args) {
                        [Token::Ident(w)] if w.eq_ignore_ascii_case("ltr") => P::Dir(crate::style::Direction::Ltr),
                        [Token::Ident(w)] if w.eq_ignore_ascii_case("rtl") => P::Dir(crate::style::Direction::Rtl),
                        [Token::Ident(_)] => P::Never,
                        _ => return Err(self.error()),
                    },
                    "heading" => {
                        let mut levels = Vec::new();
                        for part in crate::values::comma_items(args) {
                            match crate::shorthand::trim(part) {
                                [Token::Number { value, is_integer: true, .. }] => levels.push(*value as i32),
                                _ => return Err(self.error()),
                            }
                        }
                        P::Heading(levels)
                    }
                    // The argument selects among the assigned elements, so only sibling
                    // combinators relate them.
                    "has-slotted" if grammar == Grammar::Query => {
                        // This argument has stylesheet syntax even inside a DOM query.
                        let text = format!(":has-slotted({})", serialize(args));
                        let mut list = parse_selector_str(&text)?;
                        let first = &mut list.selectors[0].compounds[0].simples;
                        let Some(SimpleSelector::Pseudo(pc)) = first.pop() else { return Err(self.error()) };
                        pc
                    }
                    "has-slotted" => {
                        let list = sub(args, false)?;
                        let siblings = |c: &Compound| matches!(c.combinator, Combinator::NextSibling | Combinator::SubsequentSibling);
                        // A compound's combinator joins it to the one on its left; the last has none.
                        if list.selectors.iter().any(|s| !s.compounds.iter().rev().skip(1).all(siblings)) {
                            return Err(self.error());
                        }
                        P::HasSlotted(Some(list))
                    }
                    "host-context" => P::HostContext(self.parse_lone_compound(args)?),
                    // CSS View Transitions 2: no view transition has types here.
                    "active-view-transition-type" if grammar != Grammar::Query => {
                        let ident = |p: &[Token]| matches!(crate::shorthand::trim(p), [Token::Ident(_)]);
                        if !crate::values::comma_items(args).all(|p| ident(p)) {
                            return Err(self.error());
                        }
                        P::Never
                    }
                    "state" => match crate::shorthand::trim(args) {
                        [Token::Ident(name)] => P::CustomState(name.clone()),
                        _ => return Err(self.error()),
                    },
                    _ => return Err(self.error()),
                };
                simples.push(SimpleSelector::Pseudo(pc));
                Ok(())
            }
            _ => Err(self.error()),
        }
    }
}

/// DOM queries also accept separated coefficients such as `2 n + 1`.
/// Keep their token normalization independent of stylesheet An+B parsing.
fn query_an_plus_b(tokens: &[Token]) -> Option<(i32, i32)> {
    let mut s = String::new();
    for t in crate::shorthand::trim(tokens) {
        match t {
            Token::Whitespace => s.push(' '),
            Token::Ident(v) => s.push_str(&v.to_ascii_lowercase()),
            Token::Number { value, is_integer: true, has_sign } => {
                if *has_sign && *value >= 0.0 { s.push('+'); }
                s.push_str(&(*value as i32).to_string());
            }
            Token::Dimension { value, unit, is_integer: true, has_sign } => {
                if *has_sign && *value >= 0.0 { s.push('+'); }
                s.push_str(&(*value as i32).to_string());
                s.push_str(&unit.to_ascii_lowercase());
            }
            Token::Delim(c @ ('+' | '-')) => s.push(*c),
            _ => return None,
        }
    }
    let s = s.trim();
    if s == "odd" { return Some((2, 1)); }
    if s == "even" { return Some((2, 0)); }
    if let Ok(b) = s.parse::<i32>() { return Some((0, b)); }
    let (a_part, b_part) = s.split_once('n')?;
    let a = match a_part.trim() {
        "" | "+" => 1,
        "-" => -1,
        v if !v.contains(' ') => v.parse::<i32>().ok()?,
        _ => return None,
    };
    let b_trim = b_part.trim();
    let b = if b_trim.is_empty() {
        0
    } else {
        let compact: String = b_trim.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        if !compact.starts_with(['+', '-']) { return None; }
        compact.parse::<i32>().ok()?
    };
    Some((a, b))
}

/// `:where(details, dialog)[open]`.
fn push_open(simples: &mut Vec<SimpleSelector>) {
    let element = |name: &str| ComplexSelector {
        compounds: vec![Compound {
            simples: vec![SimpleSelector::Type(NsPrefix::Any, name.into())],
            combinator: Combinator::Descendant,
        }],
        pseudo_element: None,
        slotted: None,
        part: None,
        specificity: Specificity(0, 0, 1),
    };
    simples.push(SimpleSelector::Pseudo(PseudoClass::Where(SelectorList {
        selectors: vec![element("details"), element("dialog")],
    })));
    simples.push(SimpleSelector::Attr {
        ns: NsPrefix::None,
        name: "open".into(),
        authored: None,
        op: AttrOp::Exists,
        value: Default::default(),
        case: AttrCase::Default,
    });
}

const VIEW_TRANSITION_PARTS: [&str; 4] = ["view-transition-group", "view-transition-image-pair", "view-transition-old", "view-transition-new"];

/// `<pt-name-selector> <pt-class-selector>? | <pt-class-selector>`: `*` or a name, then
/// `.class` parts with no space between (CSS View Transitions 2 §3).
fn pt_name_and_class(args: &[Token]) -> bool {
    let t = crate::shorthand::trim(args);
    let classes = match t {
        [Token::Delim('*'), rest @ ..] => rest,
        [one @ Token::Ident(_), rest @ ..] if crate::effects::custom_ident(std::slice::from_ref(one), &[]).is_some() => rest,
        [Token::Ident(_), ..] | [] => return false,
        all => all,
    };
    classes.len() % 2 == 0
        && classes.chunks(2).all(|c| matches!(c, [Token::Delim('.'), one @ Token::Ident(_)] if crate::effects::custom_ident(std::slice::from_ref(one), &[]).is_some()))
}

/// The `-webkit-` pseudo-elements `@supports selector()` accepts; any other `-webkit-` name
/// parses in a style sheet but is not supported.
const KNOWN_WEBKIT: [&str; 12] = ["-webkit-slider-thumb", "-webkit-slider-runnable-track", "-webkit-progress-bar",
    "-webkit-progress-value", "-webkit-meter-bar", "-webkit-scrollbar", "-webkit-scrollbar-thumb",
    "-webkit-scrollbar-track", "-webkit-inner-spin-button", "-webkit-outer-spin-button",
    "-webkit-search-cancel-button", "-webkit-input-placeholder"];

/// The highlight pseudo-elements that are never generated here.
pub(crate) const HIGHLIGHTS: [&str; 4] = ["target-text", "search-text", "spelling-error", "grammar-error"];

fn pseudo_element_named(name: &str, allow_unknown_vendor: bool) -> Option<PseudoElement> {
    match name {
        "cue" | "details-content" | "picker-icon" => Some(PseudoElement::Other),
        n if allow_unknown_vendor && (n.starts_with("-webkit-") || n.starts_with("-moz-") || n.starts_with("-ms-")) => {
            Some(PseudoElement::Other)
        }
        _ => PseudoElement::from_ident(name),
    }
}
