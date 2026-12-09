#![forbid(unsafe_code)]
//! Pseudo-class and pseudo-element parsing (Selectors 4 §3.5-3.6, CSS
//! Pseudo-Elements 4), split from `selector.rs`.
use crate::selector::*;
use crate::tokenizer::{block_end, serialize, Token};

impl<'a> SelParser<'a> {
    pub(crate) fn parse_pseudo_element(&mut self) -> Result<PseudoElement, CssError> {
        match self.peek() {
            Some(Token::Ident(name)) => {
                self.pos += 1;
                pseudo_element_named(&name.to_ascii_lowercase(), true).ok_or_else(|| self.error())
            }
            Some(Token::Function(name)) if name.eq_ignore_ascii_case("scroll-button") => {
                let end = block_end(self.t, self.pos);
                if end >= self.t.len() {
                    return Err(self.error());
                }
                let pe = crate::carousel_props::scroll_button_named(&self.t[self.pos + 1..end]).ok_or_else(|| self.error())?;
                self.pos = end + 1;
                Ok(pe)
            }
            // Other functional pseudo-elements (`::part()`) never match here.
            Some(Token::Function(_)) => {
                self.pos = (block_end(self.t, self.pos) + 1).min(self.t.len());
                Ok(PseudoElement::Other)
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
        self.pos += 1;
        if let Some(Token::Colon) = self.peek() {
            self.pos += 1;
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
                    "modal" => P::Modal,
                    "popover-open" => P::PopoverOpen,
                    "valid" => P::Valid,
                    "invalid" => P::Invalid,
                    "empty" => P::Empty,
                    "host" => P::Host(None),
                    "defined" => P::Defined,
                    "fullscreen" => P::Fullscreen,
                    "target-current" => P::TargetCurrent,
                    "target-before" => P::TargetBefore,
                    "target-after" => P::TargetAfter,
                    "indeterminate" | "placeholder-shown" | "default"
                    | "in-range" | "out-of-range"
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
                    list.selectors.retain(|s| s.pseudo_element.is_none() && s.slotted.is_none() && s.part.is_none());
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
                    // Selectors 4 §7.1: other identifiers are valid and match nothing.
                    "dir" => match crate::shorthand::trim(args) {
                        [Token::Ident(w)] if w.eq_ignore_ascii_case("ltr") => P::Dir(crate::style::Direction::Ltr),
                        [Token::Ident(w)] if w.eq_ignore_ascii_case("rtl") => P::Dir(crate::style::Direction::Rtl),
                        [Token::Ident(_)] => P::Never,
                        _ => return Err(self.error()),
                    },
                    "host-context" | "state" => P::Never,
                    _ => return Err(self.error()),
                };
                simples.push(SimpleSelector::Pseudo(pc));
                Ok(())
            }
            _ => Err(self.error()),
        }
    }
}

pub(crate) fn pseudo_element_named(name: &str, allow_unknown_vendor: bool) -> Option<PseudoElement> {
    Some(match name {
        "before" => PseudoElement::Before,
        "after" => PseudoElement::After,
        "first-line" => PseudoElement::FirstLine,
        "first-letter" => PseudoElement::FirstLetter,
        "placeholder" => PseudoElement::Placeholder,
        "selection" => PseudoElement::Selection,
        "marker" => PseudoElement::Marker,
        "backdrop" => PseudoElement::Backdrop,
        "scroll-marker-group" => PseudoElement::ScrollMarkerGroup,
        "scroll-marker" => PseudoElement::ScrollMarker,
        "column" => PseudoElement::Column,
        "file-selector-button" | "cue" | "target-text" | "spelling-error"
        | "grammar-error" => PseudoElement::Other,
        n if allow_unknown_vendor && (n.starts_with("-webkit-") || n.starts_with("-moz-") || n.starts_with("-ms-")) => {
            PseudoElement::Other
        }
        _ => return None,
    })
}
