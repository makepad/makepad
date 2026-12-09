#![forbid(unsafe_code)]
//! Matcher for DOM selector queries parsed by [`crate::selector_query`].
use crate::dom_adapter::{is_checked, is_disabled, is_link};
use crate::form_build::input_type;
use crate::html_controls::value_missing;
use crate::js_host::WebHost;
use crate::selector_query::{
    AttrCase, AttrOp, Comb, Complex, Compound, NsFilter, Pseudo, QueryList, Relative, Simple,
};
use makepad_web_dom::{Dom, ElementData, Namespace, NodeData, NodeId, PseudoState as DomState};

const HTML_NS: &str = "http://www.w3.org/1999/xhtml";
const HTML_CI_ATTRS: &[&str] = &[
    "type", "dir", "rel", "method", "target", "align", "shape", "scope", "valign", "clear", "charset",
    "hreflang", "http-equiv", "media", "defer", "disabled", "multiple", "readonly", "selected", "checked",
];

struct MatchCtx<'a> {
    h: &'a WebHost,
    dom: &'a Dom,
    scope: Option<NodeId>,
    xml_doc: bool,
    target_id: Option<String>,
    shadow_host: Option<NodeId>,
}

impl QueryList {
    pub(crate) fn matches_node(
        &self,
        h: &WebHost,
        scope: Option<NodeId>,
        doc: NodeId,
        shadow_root: Option<NodeId>,
        el: NodeId,
    ) -> bool {
        let dom = &h.page.dom;
        let xml_doc = h.documents.xml.contains(&doc);
        let target_id = h.document_url(doc).fragment().filter(|f| !f.is_empty()).map(str::to_owned);
        let shadow_host = shadow_root.and_then(|sr| dom.shadow_host(sr));
        let ctx = MatchCtx { h, dom, scope, xml_doc, target_id, shadow_host };
        self.selectors.iter().any(|s| !s.has_pseudo_element && ctx.match_complex(s, el))
    }
}

impl MatchCtx<'_> {
    fn match_complex(&self, sel: &Complex, el: NodeId) -> bool {
        self.match_from(sel, 0, el, false)
    }

    fn match_from(&self, sel: &Complex, i: usize, el: NodeId, as_host: bool) -> bool {
        let compound = &sel.compounds[i];
        if !self.match_compound(compound, el, as_host) {
            return false;
        }
        if i + 1 == sel.compounds.len() {
            return true;
        }
        if as_host {
            return false;
        }
        match compound.comb {
            Comb::Child => {
                if let Some(p) = self.parent_el(el) {
                    self.match_from(sel, i + 1, p, false)
                } else if let Some(host) = self.shadow_host.filter(|&host| self.dom.parent(el) == self.dom.shadow_root(host)) {
                    self.match_from(sel, i + 1, host, true)
                } else {
                    false
                }
            }
            Comb::Descendant => {
                let mut cur = self.parent_el(el);
                while let Some(p) = cur {
                    if self.match_from(sel, i + 1, p, false) { return true; }
                    cur = self.parent_el(p);
                }
                if let Some(host) = self.shadow_host {
                    let sr = self.dom.shadow_root(host);
                    if sr.is_some() && self.dom.subtree_root(el) == sr.unwrap() {
                        return self.match_from(sel, i + 1, host, true);
                    }
                }
                false
            }
            Comb::NextSibling => self.prev_el(el).is_some_and(|s| self.match_from(sel, i + 1, s, false)),
            Comb::SubsequentSibling => {
                let mut cur = self.prev_el(el);
                while let Some(s) = cur {
                    if self.match_from(sel, i + 1, s, false) { return true; }
                    cur = self.prev_el(s);
                }
                false
            }
        }
    }

    fn match_compound(&self, c: &Compound, el: NodeId, as_host: bool) -> bool {
        if as_host && !c.simples.iter().any(|s| matches!(s, Simple::Pseudo(Pseudo::Host(_)))) {
            return false;
        }
        c.simples.iter().all(|s| self.match_simple(s, el, as_host))
    }

    fn parent_el(&self, n: NodeId) -> Option<NodeId> {
        let p = self.dom.parent(n)?;
        self.dom.element_data(p).map(|_| p)
    }
    fn prev_el(&self, mut n: NodeId) -> Option<NodeId> {
        while let Some(p) = self.dom.prev_sibling(n) {
            if self.dom.element_data(p).is_some() { return Some(p); }
            n = p;
        }
        None
    }
    fn next_el(&self, mut n: NodeId) -> Option<NodeId> {
        while let Some(p) = self.dom.next_sibling(n) {
            if self.dom.element_data(p).is_some() { return Some(p); }
            n = p;
        }
        None
    }
    fn first_child_el(&self, n: NodeId) -> Option<NodeId> {
        self.dom.children(n).find(|&c| self.dom.element_data(c).is_some())
    }

    fn el_ns<'a>(&'a self, n: NodeId, data: &ElementData) -> &'a str {
        self.h.element_namespace(n, data.ns).0
    }

    fn match_simple(&self, s: &Simple, el: NodeId, as_host: bool) -> bool {
        let Some(data) = self.dom.element_data(el) else { return false };
        match s {
            Simple::Universal(ns) => match ns {
                NsFilter::Any => true,
                NsFilter::None => self.el_ns(el, data).is_empty(),
            },
            Simple::Type(ns, name) => {
                let el_ns = self.el_ns(el, data);
                if *ns == NsFilter::None && !el_ns.is_empty() { return false; }
                if !self.xml_doc && el_ns == HTML_NS {
                    data.tag.eq_ignore_ascii_case(name)
                } else {
                    data.tag == *name
                }
            }
            Simple::Id(id) => data.id() == Some(id.as_str()),
            Simple::Class(cls) => data.has_class(cls),
            Simple::Attr { ns, name, op, value, case } => {
                let html_ci_name = !self.xml_doc && self.el_ns(el, data) == HTML_NS;
                let ci_val = match case {
                    AttrCase::Default => html_ci_name && HTML_CI_ATTRS.contains(&name.to_ascii_lowercase().as_str()),
                    AttrCase::Insensitive => true,
                    AttrCase::Sensitive => false,
                };
                let snap = self.h.attrs.snapshot(self.dom, el);
                snap.iter().any(|(a_ns, _, local, _, val)| {
                    if *ns == NsFilter::None && a_ns.is_some() { return false; }
                    let name_ok = if html_ci_name { local.eq_ignore_ascii_case(name) } else { local == name };
                    name_ok && attr_matches(val, *op, value, ci_val)
                })
            }
            Simple::Pseudo(p) => self.match_pseudo(p, el, data, as_host),
        }
    }

    fn match_pseudo(&self, p: &Pseudo, el: NodeId, data: &ElementData, as_host: bool) -> bool {
        use Pseudo as P;
        match p {
            P::FirstChild => self.prev_el(el).is_none(),
            P::LastChild => self.next_el(el).is_none(),
            P::OnlyChild => self.prev_el(el).is_none() && self.next_el(el).is_none(),
            P::FirstOfType => self.sibling_index(el, true, |s| self.same_type(s, el)) == 1,
            P::LastOfType => self.sibling_index(el, false, |s| self.same_type(s, el)) == 1,
            P::OnlyOfType => self.sibling_index(el, true, |s| self.same_type(s, el)) == 1
                && self.sibling_index(el, false, |s| self.same_type(s, el)) == 1,
            P::NthChild { a, b, of } | P::NthLastChild { a, b, of } => {
                let fwd = matches!(p, P::NthChild { .. });
                match of {
                    None => nth_matches(*a, *b, self.sibling_index(el, fwd, |_| true)),
                    Some(list) => list.iter().any(|s| self.match_complex(s, el))
                        && nth_matches(*a, *b, self.sibling_index(el, fwd, |s| list.iter().any(|c| self.match_complex(c, s)))),
                }
            }
            P::NthOfType { a, b } => nth_matches(*a, *b, self.sibling_index(el, true, |s| self.same_type(s, el))),
            P::NthLastOfType { a, b } => nth_matches(*a, *b, self.sibling_index(el, false, |s| self.same_type(s, el))),
            P::Not(list) => !list.iter().any(|s| self.match_complex(s, el)),
            P::Is(list) | P::Where(list) => list.iter().any(|s| self.match_complex(s, el)),
            P::Has(rels) => rels.iter().any(|r| self.match_has(r, el)),
            P::TargetCurrent => data.pseudo.contains(DomState::TARGET_CURRENT),
            P::TargetBefore => data.pseudo.contains(DomState::TARGET_BEFORE),
            P::TargetAfter => data.pseudo.contains(DomState::TARGET_AFTER),
            P::Hover => data.pseudo.contains(DomState::HOVER),
            P::Active => data.pseudo.contains(DomState::ACTIVE),
            P::Focus => data.pseudo.contains(DomState::FOCUS),
            P::FocusWithin => self.is_focus_within(el),
            P::Checked => is_checked(data),
            P::Disabled => is_disabled(self.dom, el),
            P::Enabled => !is_disabled(self.dom, el)
                && data.ns == Namespace::Html
                && matches!(data.tag.as_str(), "button" | "input" | "select" | "textarea" | "option" | "optgroup" | "fieldset"),
            P::Required | P::Optional => {
                data.ns == Namespace::Html
                    && matches!(data.tag.as_str(), "input" | "select" | "textarea")
                    && (data.attr("required").is_some() == matches!(p, P::Required))
            }
            P::ReadOnly | P::ReadWrite => {
                let ed = data.attr("contenteditable").is_some()
                    || (data.ns == Namespace::Html
                        && matches!(data.tag.as_str(), "input" | "textarea")
                        && data.attr("readonly").is_none()
                        && data.attr("disabled").is_none());
                ed == matches!(p, P::ReadWrite)
            }
            P::Link => is_link(data) && !data.pseudo.contains(DomState::VISITED),
            P::Visited => is_link(data) && data.pseudo.contains(DomState::VISITED),
            P::AnyLink => is_link(data),
            P::Root => self.dom.parent(el).and_then(|p| self.dom.node(p)).is_some_and(|n| n.is_document()),
            P::Scope => match self.scope {
                Some(s) => el == s,
                None => self.dom.parent(el).and_then(|p| self.dom.node(p)).is_some_and(|n| n.is_document()),
            },
            P::Empty => self.dom.children(el).all(|c| match self.dom.node(c).map(|n| &n.data) {
                Some(NodeData::Element(_)) => false,
                Some(NodeData::Text(t)) => t.is_empty(),
                _ => true,
            }),
            P::Defined => !(data.ns == Namespace::Html
                && !data.custom_defined
                && crate::custom_elements_js::is_valid_custom_element_name(&data.tag)),
            P::Target => {
                let Some(frag) = self.target_id.as_deref() else { return false };
                let doc = self.h.owner_document(el);
                self.dom.is_connected(doc, el)
                    && data.id().is_some_and(|id| id == frag || crate::events_extra::percent_decode(frag) == id)
            }
            P::Modal => self.h.media.modal_dialogs.contains(&el),
            P::PopoverOpen => self.h.media.open_popovers.contains(&el),
            P::Valid | P::Invalid => {
                self.constraint_validity(el).is_some_and(|valid| valid == matches!(p, P::Valid))
            }
            P::Dir(wanted) => (wanted == "ltr" || wanted == "rtl") && self.resolved_dir(el) == wanted,
            P::Host(sub) => as_host && sub.as_ref().is_none_or(|c| self.match_compound(c, el, false)),
            P::Lang(ranges) => self.matches_lang(el, ranges),
            P::Never => false,
        }
    }

    /// Flat-tree `:focus-within`: walks UP from the focused element through
    /// assigned slots and shadow hosts, stopping if an element is unslotted
    /// under a shadow host.
    fn is_focus_within(&self, el: NodeId) -> bool {
        let Some(mut cur) = self.h.input.focus else { return false };
        loop {
            if cur == el { return true; }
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
        let data = self.dom.element_data(el)?;
        if data.ns != Namespace::Html { return None; }
        match data.tag.as_str() {
            "input" => {
                let kind = input_type(data);
                if matches!(kind.as_str(), "hidden" | "button" | "reset") || is_disabled(self.dom, el) {
                    return None;
                }
                Some(!value_missing(self.dom, self.h, el))
            }
            "select" | "textarea" => {
                if is_disabled(self.dom, el) { return None; }
                Some(!value_missing(self.dom, self.h, el))
            }
            "button" => {
                let kind = data.attr("type").map(|t| t.trim().to_ascii_lowercase());
                if matches!(kind.as_deref(), Some("button" | "reset")) || is_disabled(self.dom, el) {
                    return None;
                }
                Some(true)
            }
            "fieldset" | "form" => {
                let invalid = self.dom.descendants(el).any(|c| {
                    c != el && self.dom.element_data(c).is_some_and(|e| {
                        e.ns == Namespace::Html && matches!(e.tag.as_str(), "input" | "select" | "textarea")
                    }) && value_missing(self.dom, self.h, c)
                });
                Some(!invalid)
            }
            _ => None,
        }
    }

    fn resolved_dir(&self, el: NodeId) -> &'static str {
        let mut cur = Some(el);
        while let Some(n) = cur {
            if let Some(raw) = self.dom.get_attr(n, "dir") {
                if raw.eq_ignore_ascii_case("ltr") { return "ltr"; }
                if raw.eq_ignore_ascii_case("rtl") { return "rtl"; }
                if raw.eq_ignore_ascii_case("auto") {
                    for ch in self.dom.text_content(n).chars() {
                        if matches!(ch as u32, 0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF) {
                            return "rtl";
                        }
                        if ch.is_alphabetic() {
                            return "ltr";
                        }
                    }
                    return "ltr";
                }
            }
            cur = self.dom.parent(n).or_else(|| self.dom.shadow_host(n));
        }
        "ltr"
    }

    fn same_type(&self, a: NodeId, b: NodeId) -> bool {
        let (Some(ea), Some(eb)) = (self.dom.element_data(a), self.dom.element_data(b)) else { return false };
        let (na, nb) = (self.el_ns(a, ea), self.el_ns(b, eb));
        if na != nb { return false; }
        if !self.xml_doc && na == HTML_NS { ea.tag.eq_ignore_ascii_case(&eb.tag) } else { ea.tag == eb.tag }
    }

    fn sibling_index(&self, el: NodeId, forward: bool, keep: impl Fn(NodeId) -> bool) -> i32 {
        let mut idx = 1;
        let mut cur = if forward { self.prev_el(el) } else { self.next_el(el) };
        while let Some(s) = cur {
            if keep(s) { idx += 1; }
            cur = if forward { self.prev_el(s) } else { self.next_el(s) };
        }
        idx
    }

    fn matches_lang(&self, el: NodeId, ranges: &[String]) -> bool {
        let mut cur = Some(el);
        let mut found = None;
        while let Some(n) = cur {
            if let Some(v) = self.dom.get_attr(n, "xml:lang").or_else(|| self.dom.get_attr(n, "lang")) {
                found = Some(v.to_ascii_lowercase());
                break;
            }
            cur = self.parent_el(n);
        }
        let Some(doc_lower) = found.filter(|s| !s.is_empty()) else { return false };
        let tags: Vec<&str> = doc_lower.split('-').collect();
        ranges.iter().any(|r| {
            r == "*"
                || r.strip_prefix("*-").is_some_and(|sub| tags.contains(&sub))
                || doc_lower == *r
                || (doc_lower.starts_with(r.as_str()) && doc_lower.as_bytes().get(r.len()) == Some(&b'-'))
        })
    }

    fn match_has(&self, rel: &Relative, base: NodeId) -> bool {
        let first = match rel.leading {
            Comb::Child | Comb::Descendant => self.first_child_el(base),
            Comb::NextSibling | Comb::SubsequentSibling => self.next_el(base),
        };
        let Some(first) = first else { return false };
        let sel = &rel.selector;
        let len = sel.compounds.len();
        let mut initial = vec![false; len];
        initial[len - 1] = true;
        let mut stack = vec![(first, initial)];
        let mut children = vec![false; len];
        while let Some((e, mut siblings)) = stack.pop() {
            let mut visit_children = false;
            for idx in 0..len {
                if !siblings[idx] { continue; }
                let compound = &sel.compounds[idx];
                let comb = if idx + 1 == len { rel.leading } else { compound.comb };
                siblings[idx] = comb != Comb::NextSibling;
                if comb == Comb::Descendant {
                    children[idx] = true;
                    visit_children = true;
                }
                if self.match_compound(compound, e, false) {
                    if idx == 0 { return true; }
                    match sel.compounds[idx - 1].comb {
                        Comb::NextSibling | Comb::SubsequentSibling => siblings[idx - 1] = true,
                        Comb::Child | Comb::Descendant => {
                            children[idx - 1] = true;
                            visit_children = true;
                        }
                    }
                }
            }
            if siblings.iter().any(|a| *a) {
                if let Some(next) = self.next_el(e) { stack.push((next, siblings)); }
            }
            if visit_children {
                if let Some(child) = self.first_child_el(e) { stack.push((child, children.clone())); }
                children.fill(false);
            }
        }
        false
    }
}

fn nth_matches(a: i32, b: i32, index: i32) -> bool {
    if a == 0 { index == b } else { let diff = index - b; diff % a == 0 && diff / a >= 0 }
}

fn attr_matches(actual: &str, op: AttrOp, wanted: &str, ci: bool) -> bool {
    let eq = |a: &str, b: &str| if ci { a.eq_ignore_ascii_case(b) } else { a == b };
    let (la, lw);
    let (a, w) = if ci {
        la = actual.to_ascii_lowercase();
        lw = wanted.to_ascii_lowercase();
        (la.as_str(), lw.as_str())
    } else {
        (actual, wanted)
    };
    match op {
        AttrOp::Exists => true,
        AttrOp::Equals => eq(actual, wanted),
        AttrOp::Includes => !wanted.is_empty() && actual.split_ascii_whitespace().any(|p| eq(p, wanted)),
        AttrOp::DashMatch => a == w || (a.starts_with(w) && a[w.len()..].starts_with('-')),
        AttrOp::Prefix => !w.is_empty() && a.starts_with(w),
        AttrOp::Suffix => !w.is_empty() && a.ends_with(w),
        AttrOp::Substring => !w.is_empty() && a.contains(w),
    }
}
