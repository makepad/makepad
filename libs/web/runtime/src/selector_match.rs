#![forbid(unsafe_code)]
//! Matcher for DOM selector queries parsed by [`crate::selector_query`].
use crate::dom_adapter::{directionality, element_lang, is_checked, is_disabled, is_link, DomElement};
use crate::html_controls::{validity_bits, will_validate};
use crate::js_host::WebHost;
use crate::selector_query::QueryList;
use makepad_compact_str::CompactStr;
use makepad_web_css::selector::{
    attr_matches, heading_level, lang_range_matches, matches_element_state, nth_matches, AttrCase,
    ComplexSelector, Compound, NsPrefix, PseudoClass, SelectorElement, SimpleSelector, HTML_CI_ATTRS,
};
use makepad_web_dom::{Dom, ElementData, Namespace, NodeId, PseudoState as DomState};

use makepad_web_dom::HTML_NAMESPACE as HTML_NS;

struct MatchCtx<'a> {
    h: &'a WebHost,
    dom: &'a Dom,
    scope: Option<NodeId>,
    xml_doc: bool,
    doc: NodeId,
    shadow_host: Option<NodeId>,
}

impl QueryList {
    pub(crate) fn matches_node(&self, h: &WebHost, scope: Option<NodeId>, doc: NodeId, shadow_root: Option<NodeId>, el: NodeId) -> bool {
        self.matcher(h, scope, doc, shadow_root)(el)
    }

    /// Resolve scope and shadow ancestry once per query, independently of the
    /// number of candidate elements.
    pub(crate) fn matcher<'a>(
        &'a self, h: &'a WebHost, scope: Option<NodeId>, doc: NodeId, shadow_root: Option<NodeId>,
    ) -> impl Fn(NodeId) -> bool + 'a {
        let dom = &h.page.dom;
        let xml_doc = h.documents.xml.contains(&doc);
        let shadow_host = shadow_root.or_else(|| scope.map(|n| dom.subtree_root(n))).and_then(|sr| dom.shadow_host(sr));
        let ctx = MatchCtx { h, dom, scope, xml_doc, doc, shadow_host };
        move |el| !dom.tag_atom(el).is_none() && self.selectors.iter().any(|s| ctx.match_complex(s, el))
    }
}

impl MatchCtx<'_> {
    fn match_complex(&self, sel: &ComplexSelector, el: NodeId) -> bool {
        let subject = if self.shadow_host.is_some() { DomElement::scoped(self.dom, el) } else { DomElement::new(self.dom, el) };
        sel.matches_with(subject, |c, e| {
            let as_host = e.matches_shadow_host();
            (!as_host || self.shadow_host == Some(e.node)) && self.match_compound(c, e.node, as_host)
        })
    }

    fn match_compound(&self, c: &Compound, el: NodeId, as_host: bool) -> bool {
        if as_host && !c.simples.iter().any(|s| matches!(s, SimpleSelector::Pseudo(PseudoClass::Host(_)))) {
            return false;
        }
        c.simples.iter().all(|s| self.match_simple(s, el, as_host))
    }

    fn el_ns<'a>(&'a self, n: NodeId, data: &ElementData) -> &'a str {
        self.h.element_namespace(n, data.ns).0
    }

    fn match_simple(&self, s: &SimpleSelector, el: NodeId, as_host: bool) -> bool {
        let Some(data) = self.dom.element_data(el) else { return false };
        match s {
            SimpleSelector::Universal(ns) => match ns {
                NsPrefix::Any => true,
                NsPrefix::None => self.el_ns(el, data).is_empty(),
                NsPrefix::Named(uri) => self.el_ns(el, data) == uri.as_ref(),
            },
            SimpleSelector::Type(ns, name) => {
                if !data.tag.eq_ignore_ascii_case(name) { return false; }
                let el_ns = self.el_ns(el, data);
                if *ns == NsPrefix::None && !el_ns.is_empty() { return false; }
                if matches!(ns, NsPrefix::Named(uri) if el_ns != uri.as_ref()) { return false; }
                (!self.xml_doc && el_ns == HTML_NS) || data.tag == *name
            }
            SimpleSelector::Id(id) => data.id() == Some(id.as_str()),
            SimpleSelector::Class(cls) => data.has_class(cls),
            SimpleSelector::Attr { ns, name, op, value, case, .. } => {
                // Most attributes fail on their name: the element's namespace and HTML's list of
                // attributes compared without case are read only past that.
                let matches = |namespaced: bool, local: &str, val: &str| {
                    if (*ns == NsPrefix::None && namespaced) || !local.eq_ignore_ascii_case(name) { return false; }
                    let html = !self.xml_doc && self.el_ns(el, data) == HTML_NS;
                    // On an HTML element the selector's name is lowercased, not the attribute's.
                    if html && local.bytes().any(|b| b.is_ascii_uppercase()) || !html && *name != local { return false; }
                    let fold = match case {
                        AttrCase::Insensitive => true,
                        AttrCase::Sensitive => false,
                        // HTML compares some no-namespace attributes' values without case.
                        AttrCase::Default => html && !namespaced && HTML_CI_ATTRS.iter().any(|a| a.eq_ignore_ascii_case(local)),
                    };
                    attr_matches(val, *op, value, fold)
                };
                if let Some(attrs) = self.h.attrs.ns_attrs.get(&el) {
                    attrs.iter().any(|a| matches(a.ns.is_some(), &a.local_name, &a.value))
                } else {
                    let ends_alike = |a: &str| a.len() >= name.len() && a.as_bytes()[a.len() - name.len()..].eq_ignore_ascii_case(name.as_bytes());
                    data.attrs.iter().filter(|a| ends_alike(&a.name)).any(|a| {
                        let (ns, _, local) = crate::attributes::dom_attr_parts(a);
                        matches(ns.is_some(), local, &a.value)
                    })
                }
            }
            SimpleSelector::Pseudo(p) => self.match_pseudo(p, el, data, as_host),
            SimpleSelector::PostPseudo(_) => false,
        }
    }

    fn match_pseudo(&self, p: &PseudoClass, el: NodeId, data: &ElementData, as_host: bool) -> bool {
        use PseudoClass as P;
        match p {
            P::FirstOfType => self.sibling_index(el, true, |s| self.same_type(s, el)) == 1,
            P::LastOfType => self.sibling_index(el, false, |s| self.same_type(s, el)) == 1,
            P::OnlyOfType => self.sibling_index(el, true, |s| self.same_type(s, el)) == 1
                && self.sibling_index(el, false, |s| self.same_type(s, el)) == 1,
            P::NthChild { a, b, of } | P::NthLastChild { a, b, of } => {
                let fwd = matches!(p, P::NthChild { .. });
                match of {
                    None => nth_matches(*a, *b, self.sibling_index(el, fwd, |_| true)),
                    Some(list) => list.selectors.iter().any(|s| self.match_complex(s, el))
                        && nth_matches(*a, *b, self.sibling_index(el, fwd, |s| list.selectors.iter().any(|c| self.match_complex(c, s)))),
                }
            }
            P::NthOfType { a, b } => nth_matches(*a, *b, self.sibling_index(el, true, |s| self.same_type(s, el))),
            P::NthLastOfType { a, b } => nth_matches(*a, *b, self.sibling_index(el, false, |s| self.same_type(s, el))),
            P::Not(list) => !list.selectors.iter().any(|s| self.match_complex(s, el)),
            P::Is(list) | P::Where(list) => list.selectors.iter().any(|s| self.match_complex(s, el)),
            P::Has(rels) => rels.iter().any(|r| r.matches_with(DomElement::new(self.dom, el), |c, e| {
                self.match_compound(c, e.node, false)
            })),
            P::TargetCurrent => data.pseudo.contains(DomState::TARGET_CURRENT),
            P::TargetBefore => data.pseudo.contains(DomState::TARGET_BEFORE),
            P::TargetAfter => data.pseudo.contains(DomState::TARGET_AFTER),
            P::Hover => data.pseudo.contains(DomState::HOVER),
            P::Active => data.pseudo.contains(DomState::ACTIVE),
            P::Focus => data.pseudo.contains(DomState::FOCUS),
            P::FocusVisible => crate::dom_adapter::is_focus_visible(data),
            P::FocusWithin => self.is_focus_within(el),
            P::Checked => is_checked(data),
            P::Disabled => is_disabled(self.dom, el),
            P::Enabled => !is_disabled(self.dom, el)
                && data.ns == Namespace::Html
                && (data.form_associated || matches!(data.tag.as_str(), "button" | "input" | "select" | "textarea" | "option" | "optgroup" | "fieldset")),
            P::Link | P::RelativeLink => is_link(data) && !data.pseudo.contains(DomState::VISITED),
            P::Visited | P::RelativeVisited => is_link(data) && data.pseudo.contains(DomState::VISITED),
            P::AnyLink => is_link(data),
            P::Scope => self.scope.map_or_else(|| DomElement::new(self.dom, el).is_root(), |s| el == s),
            P::Defined => !(data.ns == Namespace::Html
                && !data.custom_defined
                && crate::custom_elements_js::is_valid_custom_element_name(&data.tag)),
            P::Target => {
                let Some(frag) = self.h.document_url_ref(self.doc).and_then(|u| u.fragment()).filter(|f| !f.is_empty()) else { return false };
                let doc = self.h.owner_document(el);
                self.dom.is_connected(doc, el)
                    && data.id().is_some_and(|id| id == frag || crate::events_extra::percent_decode(frag) == id)
            }
            P::Modal => (self.h.media.modal_dialogs.contains(&el) || self.h.media.fullscreen_element == Some(el))
                && self.dom.is_connected(self.h.owner_document(el), el),
            P::Fullscreen => self.h.media.fullscreen_element == Some(el),
            P::Open => data.ns == Namespace::Html && matches!(data.tag.as_str(), "details" | "dialog") && data.attr("open").is_some(),
            P::Heading(levels) => data.ns == Namespace::Html
                && heading_level(&data.tag, el, |n, name| self.dom.get_attr(n, name).map(str::to_string), |n| self.flat_parent(n))
                    .is_some_and(|level| levels.is_empty() || levels.contains(&level)),
            P::PopoverOpen => self.h.media.open_popovers.contains(&el),
            P::Valid | P::Invalid => {
                self.constraint_validity(el).is_some_and(|valid| valid == matches!(p, P::Valid))
            }
            P::Dir(wanted) => directionality(self.dom, el) == *wanted,
            P::Host(sub) => as_host && sub.as_ref().is_none_or(|c| self.match_compound(c, el, false)),
            P::Lang(ranges) => self.matches_lang(el, ranges),
            P::HostContext(_) | P::Never => false,
            // Structural and form states that have the same meaning in style and query matching.
            _ => matches_element_state(p, DomElement::new(self.dom, el)),
        }
    }

    /// Flat-tree `:focus-within`: walks UP from the focused element through
    /// assigned slots and shadow hosts, stopping if an element is unslotted
    /// under a shadow host.
    fn is_focus_within(&self, el: NodeId) -> bool {
        let Some(mut cur) = self.h.input.focus else { return false };
        loop {
            if cur == el { return true; }
            // A modal dialog or open popover ends the walk: its ancestors are outside the top layer.
            if self.h.media.modal_dialogs.contains(&cur) || self.h.media.open_popovers.contains(&cur) { return false; }
            if let Some(slot) = self.dom.assigned_slot(cur) {
                cur = slot;
                continue;
            }
            if let Some(parent) = self.dom.parent(cur) {
                if self.dom.shadow_root(parent).is_some() {
                    return false;
                }
                if let Some(host) = self.dom.shadow_host(parent) {
                    cur = host;
                    continue;
                }
                cur = parent;
                continue;
            }
            if let Some(host) = self.dom.shadow_host(cur) {
                cur = host;
                continue;
            }
            return false;
        }
    }

    fn constraint_validity(&self, el: NodeId) -> Option<bool> {
        let valid = |n| will_validate(self.dom, n).then(|| validity_bits(self.h, n) == 0);
        let data = self.dom.element_data(el)?;
        if data.is_html("form") || data.is_html("fieldset") {
            return Some(!self.dom.descendants(el).any(|n| valid(n) == Some(false)));
        }
        valid(el)
    }

    /// The assigned slot, parent element or shadow host above `n`.
    fn flat_parent(&self, n: NodeId) -> Option<NodeId> {
        if let Some(slot) = self.dom.assigned_slot(n) {
            return Some(slot);
        }
        let parent = self.dom.parent(n)?;
        if self.dom.element_data(parent).is_some() {
            Some(parent)
        } else {
            self.dom.shadow_host(parent)
        }
    }

    fn same_type(&self, a: NodeId, b: NodeId) -> bool {
        let (Some(ea), Some(eb)) = (self.dom.element_data(a), self.dom.element_data(b)) else { return false };
        let (na, nb) = (self.el_ns(a, ea), self.el_ns(b, eb));
        if na != nb { return false; }
        if !self.xml_doc && na == HTML_NS { ea.tag.eq_ignore_ascii_case(&eb.tag) } else { ea.tag == eb.tag }
    }

    fn sibling_index(&self, el: NodeId, forward: bool, keep: impl Fn(NodeId) -> bool) -> i32 {
        makepad_web_css::selector::sibling_index(DomElement::new(self.dom, el), forward, |e| keep(e.node))
    }

    fn matches_lang(&self, el: NodeId, ranges: &[CompactStr]) -> bool {
        let mut cur = Some(el);
        let mut found = None;
        while let Some(n) = cur {
            if let Some(data) = self.dom.element_data(n) {
                let html = self.el_ns(n, data) == HTML_NS;
                let lang = if self.h.attrs.ns_attrs.contains_key(&n) {
                    self.h.get_attr_ns(n, Some(makepad_web_dom::XML_NAMESPACE), "lang")
                        .or_else(|| if html { self.h.get_attr_ns(n, None, "lang") } else { None })
                } else {
                    element_lang(data, html)
                };
                if let Some(v) = lang {
                    found = Some(v.to_ascii_lowercase());
                    break;
                }
            }
            cur = self.dom.parent(n).or_else(|| self.dom.shadow_host(n));
        }
        let found = found.or_else(|| self.dom.document_language_of_node(el).map(str::to_ascii_lowercase));
        let Some(doc_lower) = found.filter(|s| !s.is_empty()) else { return false };
        ranges.iter().any(|r| lang_range_matches(r, &doc_lower))
    }
}
