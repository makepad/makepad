//! The computed ARIA role and accessible name of one element, as WebDriver
//! reports them: the role by WAI-ARIA 1.2 role resolution and HTML-AAM element
//! mappings, the name by the same AccName code the accessibility snapshot uses.
#![forbid(unsafe_code)]

use crate::a11y_tree::{build_labels_by_for, has_sectioning_ancestor, is_focusable_el, layout_iframe_doc, NameCtx};
use crate::dom_adapter::is_link;
use crate::form_build::input_type;
use crate::js_host::WebHost;
use crate::session::PageSession;
use makepad_web_css::Display;
use makepad_web_dom::{Dom, ElementData, Namespace, NodeId};
use makepad_web_types::{Rect, TextMeasurer, WebA11yRole};
use std::collections::HashSet;

/// One step from a node to a descendant, as the page's DOM wrappers see it.
pub const STEP_SHADOW_ROOT: i32 = -1;
pub const STEP_FRAME_DOCUMENT: i32 = -2;

const GLOBAL_ARIA: [&str; 20] = [
    "aria-atomic", "aria-busy", "aria-controls", "aria-current", "aria-describedby", "aria-description",
    "aria-details", "aria-disabled", "aria-dropeffect", "aria-errormessage", "aria-flowto", "aria-grabbed",
    "aria-haspopup", "aria-invalid", "aria-keyshortcuts", "aria-label", "aria-labelledby", "aria-live",
    "aria-owns", "aria-relevant",
];

/// The canonical computed role of a role token, `None` for unknown and abstract roles.
fn role_token(token: &str) -> Option<&'static str> {
    Some(match token {
        "alert" => "alert", "alertdialog" => "alertdialog", "application" => "application", "article" => "article",
        "banner" => "banner", "blockquote" => "blockquote", "button" => "button", "caption" => "caption",
        "cell" => "cell", "checkbox" => "checkbox", "code" => "code", "columnheader" => "columnheader",
        "combobox" => "combobox", "comment" => "comment", "complementary" => "complementary",
        "contentinfo" => "contentinfo", "definition" => "definition", "deletion" => "deletion",
        "dialog" => "dialog", "directory" | "list" => "list", "document" => "document", "emphasis" => "emphasis",
        "feed" => "feed", "figure" => "figure", "form" => "form", "generic" => "generic", "grid" => "grid",
        "gridcell" => "gridcell", "group" => "group", "heading" => "heading", "img" | "image" => "image",
        "insertion" => "insertion", "link" => "link", "listbox" => "listbox", "listitem" => "listitem",
        "log" => "log", "main" => "main", "mark" => "mark", "marquee" => "marquee", "math" => "math",
        "menu" => "menu", "menubar" => "menubar", "menuitem" => "menuitem", "menuitemcheckbox" => "menuitemcheckbox",
        "menuitemradio" => "menuitemradio", "meter" => "meter", "navigation" => "navigation", "none" | "presentation" => "none",
        "note" => "note", "option" => "option", "paragraph" => "paragraph", "progressbar" => "progressbar",
        "radio" => "radio", "radiogroup" => "radiogroup", "region" => "region", "row" => "row",
        "rowgroup" => "rowgroup", "rowheader" => "rowheader", "scrollbar" => "scrollbar", "search" => "search",
        "searchbox" => "searchbox", "separator" => "separator", "slider" => "slider", "spinbutton" => "spinbutton",
        "status" => "status", "strong" => "strong", "subscript" => "subscript", "suggestion" => "suggestion",
        "superscript" => "superscript", "switch" => "switch", "tab" => "tab", "table" => "table",
        "tablist" => "tablist", "tabpanel" => "tabpanel", "term" => "term", "textbox" => "textbox",
        "time" => "time", "timer" => "timer", "toolbar" => "toolbar", "tooltip" => "tooltip", "tree" => "tree",
        "treegrid" => "treegrid", "treeitem" => "treeitem",
        t if t.starts_with("doc-") => return dpub_role(t),
        t if t.starts_with("graphics-") => return graphics_role(t),
        _ => return None,
    })
}

fn dpub_role(token: &str) -> Option<&'static str> {
    [
        "doc-abstract", "doc-acknowledgments", "doc-afterword", "doc-appendix", "doc-backlink", "doc-biblioentry",
        "doc-bibliography", "doc-biblioref", "doc-chapter", "doc-colophon", "doc-conclusion", "doc-cover",
        "doc-credit", "doc-credits", "doc-dedication", "doc-endnote", "doc-endnotes", "doc-epigraph",
        "doc-epilogue", "doc-errata", "doc-example", "doc-footnote", "doc-foreword", "doc-glossary",
        "doc-glossref", "doc-index", "doc-introduction", "doc-noteref", "doc-notice", "doc-pagebreak",
        "doc-pagefooter", "doc-pageheader", "doc-pagelist", "doc-part", "doc-preface", "doc-prologue",
        "doc-pullquote", "doc-qna", "doc-subtitle", "doc-tip", "doc-toc",
    ].into_iter().find(|r| *r == token)
}

fn graphics_role(token: &str) -> Option<&'static str> {
    ["graphics-document", "graphics-object", "graphics-symbol"].into_iter().find(|r| *r == token)
}

fn is_html(data: &ElementData, tag: &str) -> bool {
    data.ns == Namespace::Html && data.tag == tag
}

fn has_global_aria(data: &ElementData) -> bool {
    GLOBAL_ARIA.iter().any(|k| data.attr(k).is_some())
}

fn has_name_source(data: &ElementData) -> bool {
    ["aria-label", "aria-labelledby", "title"].iter().any(|k| data.attr(k).is_some_and(|v| !v.trim().is_empty()))
}

/// The first usable role of an explicit `role` attribute. Presentational roles
/// give way to the native role on focusable or globally annotated elements.
fn explicit_role(dom: &Dom, node: NodeId, data: &ElementData) -> Option<&'static str> {
    let raw = data.attr("role")?;
    for token in raw.split_ascii_whitespace() {
        let Some(role) = role_token(&token.to_ascii_lowercase()) else { continue };
        match role {
            "none" if is_focusable_el(dom, node, data) || has_global_aria(data) => return None,
            "region" if !has_name_source(data) => continue,
            _ => return Some(role),
        }
    }
    None
}

fn in_table_role(dom: &Dom, node: NodeId, roles: &[&str]) -> bool {
    dom.ancestors(node).find_map(|a| {
        let e = dom.element_data(a)?;
        let explicit = e.attr("role").and_then(|r| r.split_ascii_whitespace().find_map(|t| role_token(&t.to_ascii_lowercase())));
        match explicit {
            Some(r) => Some(roles.contains(&r)),
            None => is_html(e, "table").then_some(false),
        }
    }).unwrap_or(false)
}

/// True when the nearest list or table owner has been made presentational, so
/// its required children are no longer list items, rows or cells.
fn owner_is_presentational(dom: &Dom, node: NodeId, owners: &[&str]) -> bool {
    dom.ancestors(node)
        .find(|&a| dom.element_data(a).is_some_and(|e| e.ns == Namespace::Html && owners.contains(&e.tag.as_str())))
        .is_some_and(|a| {
            let e = dom.element_data(a).expect("element ancestor");
            explicit_role(dom, a, e) == Some("none")
        })
}

fn native_role(dom: &Dom, node: NodeId, data: &ElementData) -> &'static str {
    if data.ns == Namespace::Svg {
        return if data.tag == "svg" { "graphics-document" } else { "generic" };
    }
    if data.ns != Namespace::Html { return "generic"; }
    match data.tag.as_str() {
        "a" | "area" => if is_link(data) { "link" } else { "generic" },
        "address" | "details" | "fieldset" | "hgroup" | "optgroup" => "group",
        "article" => "article",
        "aside" => "complementary",
        "audio" => "audio",
        "blockquote" => "blockquote",
        "button" => "button",
        "canvas" => "canvas",
        "caption" => "caption",
        "code" => "code",
        "dd" => "definition",
        "del" | "s" | "strike" => "deletion",
        "dfn" | "dt" => "term",
        "dialog" => "dialog",
        "em" => "emphasis",
        "figure" => "figure",
        "footer" => if has_sectioning_ancestor(dom, node) { "generic" } else { "contentinfo" },
        "form" => "form",
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => "heading",
        "header" => if has_sectioning_ancestor(dom, node) { "generic" } else { "banner" },
        "hr" => "separator",
        "iframe" | "frame" => "iframe",
        "img" => {
            let unnamed = data.attr("alt") == Some("") && !has_name_source(data);
            if unnamed { "none" } else { "image" }
        }
        "input" => match input_type(data).as_str() {
            "button" | "submit" | "reset" | "image" => "button",
            "checkbox" => if data.attr("switch").is_some() { "switch" } else { "checkbox" },
            "radio" => "radio",
            "range" => "slider",
            "number" => "spinbutton",
            "search" => if data.attr("list").is_some() { "combobox" } else { "searchbox" },
            "email" | "tel" | "text" | "url" | "password" => if data.attr("list").is_some() { "combobox" } else { "textbox" },
            _ => "generic",
        },
        "ins" => "insertion",
        "li" => if owner_is_presentational(dom, node, &["ul", "ol", "menu", "dir"]) { "generic" } else { "listitem" },
        "main" => "main",
        "mark" => "mark",
        "math" => "math",
        "menu" | "ol" | "ul" | "dir" => "list",
        "meter" => "meter",
        "nav" => "navigation",
        "datalist" => "listbox",
        "option" => "option",
        "output" => "status",
        "p" => "paragraph",
        "progress" => "progressbar",
        "search" => "search",
        "section" => if has_name_source(data) { "region" } else { "generic" },
        "select" => {
            let multi = data.attr("multiple").is_some()
                || data.attr("size").and_then(|s| s.trim().parse::<u32>().ok()).is_some_and(|n| n > 1);
            if multi { "listbox" } else { "combobox" }
        }
        "strong" => "strong",
        "sub" => "subscript",
        "summary" => "button",
        "sup" => "superscript",
        "table" => "table",
        "tbody" | "thead" | "tfoot" => if owner_is_presentational(dom, node, &["table"]) { "generic" } else { "rowgroup" },
        "td" | "th" | "tr" if owner_is_presentational(dom, node, &["table"]) => "generic",
        "td" => if in_table_role(dom, node, &["grid", "treegrid"]) { "gridcell" } else { "cell" },
        "th" => if data.attr("scope").is_some_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "row" | "rowgroup")) {
            "rowheader"
        } else { "columnheader" },
        "tr" => "row",
        "textarea" => "textbox",
        "time" => "time",
        "video" => "video",
        _ => "generic",
    }
}

/// The computed role of an element.
pub(crate) fn computed_role(host: &WebHost, node: NodeId) -> &'static str {
    let dom = &host.page.dom;
    let Some(data) = dom.element_data(node) else { return "generic" };
    let data = &*host.custom_elements.with_default_aria(node, data);
    explicit_role(dom, node, data).unwrap_or_else(|| native_role(dom, node, data))
}

/// Roles whose name comes from their content (ARIA 1.2, name from: contents).
fn name_from_content(role: &str) -> bool {
    matches!(
        role,
        "button" | "cell" | "checkbox" | "columnheader" | "gridcell" | "heading" | "link" | "menuitem"
            | "menuitemcheckbox" | "menuitemradio" | "option" | "radio" | "row" | "rowheader" | "switch"
            | "tab" | "tooltip" | "treeitem"
    )
}

impl PageSession {
    /// The element at `path` from the page's document, with the document it
    /// lives in and the frame element that document belongs to.
    fn element_at_path(&self, path: &[i32]) -> Option<(NodeId, NodeId, Option<NodeId>)> {
        let dom = &self.host.page.dom;
        let mut cur = self.host.page.doc;
        let (mut frame_doc, mut frame_el) = (cur, None);
        for &step in path {
            cur = match step {
                STEP_SHADOW_ROOT => dom.element_data(cur)?.shadow_root?,
                STEP_FRAME_DOCUMENT => {
                    let doc = self.host.frames.by_iframe.get(&cur)?.doc;
                    (frame_doc, frame_el) = (doc, Some(cur));
                    doc
                }
                n => dom.children(cur).nth(usize::try_from(n).ok()?)?,
            };
        }
        dom.element_data(cur).map(|_| (cur, frame_doc, frame_el))
    }

    /// The computed ARIA role and accessible name of the element at `path`.
    pub fn a11y_computed(&mut self, path: &[i32], measurer: &mut dyn TextMeasurer) -> Result<(String, String), &'static str> {
        self.flush_layout_if_dirty(measurer);
        let (node, frame_doc, frame_el) = self.element_at_path(path).ok_or("no such element")?;
        let host = &self.host;
        let dom = &host.page.dom;
        let role = computed_role(host, node);
        let layout = frame_el.map(|el| layout_iframe_doc(host, el, frame_doc, Rect::ZERO, Rect::ZERO, measurer));
        let styles = layout.as_ref().map_or(&host.styles, |l| &l.styles);
        let hidden = styles.elements.get(&node).is_some_and(|s| s.box_style.display == Display::None);
        let name = if hidden { String::new() } else {
            let labels = build_labels_by_for(dom, frame_doc);
            let ctx = NameCtx { dom, styles, shadow: &host.shadow, labels_by_for: &labels, custom: &host.custom_elements };
            let name_role = WebA11yRole::from_str(role).unwrap_or(WebA11yRole::Generic);
            ctx.compute_accname(node, name_role, name_from_content(role), false, &mut HashSet::new(), 0)
        };
        Ok((role.into(), name))
    }
}
