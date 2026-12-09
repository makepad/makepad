//! WAI-ARIA 1.2 + HTML-AAM tree builder, AccName 1.2 name/description,
//! geometry/clip/occlusion probing, Shadow DOM & same-origin iframe walk,
//! and compact text / JSON formatters.
#![forbid(unsafe_code)]

use crate::a11y::{
    detect_captcha_node, sanitize_href, sanitize_untrusted, scrub_url_str,
    stable_key, RefTarget, SnapshotRecord, MAX_URL_BYTES,
};
use crate::dom_adapter::{is_checked, is_disabled, is_link};
use crate::elem_bindings::client_bounds;
use crate::form_build::{
    collapsed, control_value, input_type, is_range, is_text_control, options, range_params,
    selected_option,
};
use crate::interaction::{is_labelable, labelled_control};
use crate::js_host::WebHost;
use crate::observers_js::mapped_rect;
use crate::session::PageSession;
use crate::tree_build::{
    base_style_engine, build_input, compute_styles, dom_node, flat_kids, layout_id, presentational_hints,
    BuildContext, Pictures, Styles,
};
use makepad_web_css::{parse_stylesheet, Display, Overflow, ViewportCtx, Visibility};
use makepad_web_dom::{Dom, ElementData, Namespace, NodeData, NodeId, PseudoState};
use makepad_web_layout::{compute_layout, LayoutNodeId, PaintableTree};
use makepad_web_net::Url;
use makepad_web_paint::{hit_test, hit_test_indexed, PaintIndex};
use makepad_web_types::{
    AiContentLimits, AiSecurityNotice, Point, Rect, Size, TextMeasurer, WebA11yFilter, WebA11yLive,
    WebA11yNode, WebA11yOptionSummary, WebA11yRange, WebA11yRef, WebA11yRole, WebA11ySnapshot,
    WebA11yStates, WebA11yToggle,
};
use std::collections::{HashMap, HashSet};

const MAX_SELECT_OPTIONS: usize = 32;
const PROBE_FRACTIONS: [(f32, f32); 5] = [(0.5, 0.5), (0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)];

pub(crate) struct FrameLayout {
    pub styles: Styles,
    pub paint_tree: PaintableTree,
    pub owners: HashMap<LayoutNodeId, NodeId>,
    pub origin: Point,
    pub clip: Rect,
}

pub(crate) fn layout_iframe_doc(
    host: &WebHost, iframe_el: NodeId, frame_doc: NodeId,
    iframe_bounds: Rect, iframe_clip: Rect, measurer: &mut dyn TextMeasurer,
) -> FrameLayout {
    let dom = &host.page.dom;
    let content_rect = host.paint_tree.index_of(layout_id(iframe_el))
        .map(|idx| mapped_rect(&host.paint_tree, idx, host.paint_tree.nodes[idx].content_box, None))
        .unwrap_or(iframe_bounds);
    let vp_size = Size::new(content_rect.width.max(1.0), content_rect.height.max(1.0));
    let mut engine = base_style_engine(&presentational_hints(dom, frame_doc));
    for n in dom.descendants(frame_doc) {
        if dom.is_element(n, Namespace::Html, "style") {
            engine.add_author_stylesheet(parse_stylesheet(&dom.text_content(n)));
        }
    }
    let vp_ctx = ViewportCtx { width: vp_size.width, height: vp_size.height, dpi: host.dpi, dark_mode: host.dark_mode };
    let styles = compute_styles(dom, frame_doc, &engine, &host.shadow, vp_ctx, &HashMap::new());
    let pics = Pictures::default();
    let built = build_input(frame_doc, BuildContext {
        dom, styles: &styles, pictures: &pics, shadow: &host.shadow,
        focus: host.input.focus, caret: host.input.caret, measurer,
    });
    let paint_tree = built.root.as_ref().map_or_else(PaintableTree::default, |r| compute_layout(r, vp_size, measurer));
    FrameLayout {
        styles, paint_tree, owners: built.owners,
        origin: Point::new(content_rect.x, content_rect.y),
        clip: rect_intersect(iframe_clip, content_rect),
    }
}

pub(crate) fn rect_intersect(a: Rect, b: Rect) -> Rect {
    let (x1, y1, x2, y2) = (a.x.max(b.x), a.y.max(b.y), a.right().min(b.right()), a.bottom().min(b.bottom()));
    if x2 > x1 && y2 > y1 { Rect::new(x1, y1, x2 - x1, y2 - y1) } else { Rect::ZERO }
}

fn translate_rect(r: Rect, origin: Point) -> Rect {
    if r == Rect::ZERO { Rect::ZERO } else { Rect::new(r.x + origin.x, r.y + origin.y, r.width, r.height) }
}

pub(crate) fn node_bounds_and_clip(
    paint_tree: &PaintableTree, dom: &Dom, node: NodeId, viewport: Size, iframe_origin: Point, iframe_clip: Option<Rect>,
) -> (Rect, Rect) {
    let bounds = translate_rect(client_bounds(paint_tree, dom, node), iframe_origin);
    if bounds.width <= 0.0 || bounds.height <= 0.0 { return (bounds, Rect::ZERO); }
    let mut clipped = bounds;
    if let Some(idx) = paint_tree.index_of(layout_id(node)) {
        let mut cur = paint_tree.nodes[idx].parent;
        while let Some(anc) = cur.filter(|&a| a != 0) {
            let an = &paint_tree.nodes[anc];
            let bs = &an.style.box_style;
            let cx = matches!(bs.overflow_x, Overflow::Hidden | Overflow::Scroll | Overflow::Auto | Overflow::Clip);
            let cy = matches!(bs.overflow_y, Overflow::Hidden | Overflow::Scroll | Overflow::Auto | Overflow::Clip);
            if cx || cy {
                let pad = translate_rect(mapped_rect(paint_tree, anc, an.padding_box, None), iframe_origin);
                let x1 = if cx { clipped.x.max(pad.x) } else { clipped.x };
                let x2 = if cx { clipped.right().min(pad.right()) } else { clipped.right() };
                let y1 = if cy { clipped.y.max(pad.y) } else { clipped.y };
                let y2 = if cy { clipped.bottom().min(pad.bottom()) } else { clipped.bottom() };
                if x2 <= x1 || y2 <= y1 { return (bounds, Rect::ZERO); }
                clipped = Rect::new(x1, y1, x2 - x1, y2 - y1);
            }
            cur = an.parent;
        }
    }
    if let Some(ic) = iframe_clip { clipped = rect_intersect(clipped, ic); }
    (bounds, rect_intersect(clipped, Rect::new(0.0, 0.0, viewport.width, viewport.height)))
}

pub(crate) fn probe_hit_point(
    host: &WebHost, paint_index: &PaintIndex, frame_doc: NodeId,
    iframe_el: Option<NodeId>, frame_layout: Option<&FrameLayout>, node: NodeId, clipped: Rect,
) -> Result<Point, Option<String>> {
    let dom = &host.page.dom;
    let mut last_occluder: Option<String> = None;
    for (fx, fy) in PROBE_FRACTIONS {
        let pt = Point::new(clipped.x + clipped.width * fx, clipped.y + clipped.height * fy);
        if let Some(ifr) = iframe_el {
            let Some(ph) = hit_test_indexed(&host.paint_tree, paint_index, pt)
                .and_then(|h| element_from_layout_in(dom, &host.owners, h.node)) else { continue };
            if ph != ifr && !dom.is_host_including_inclusive_ancestor(ifr, ph) {
                last_occluder = dom.element_data(ph).map(|e| e.tag.clone());
                continue;
            }
            if let Some(fl) = frame_layout {
                let local = Point::new(pt.x - fl.origin.x, pt.y - fl.origin.y);
                if let Some(fh) = hit_test(&fl.paint_tree, local)
                    .and_then(|h| element_from_layout_in(dom, &fl.owners, h.node))
                {
                    if hit_matches_target(dom, frame_doc, node, fh) { return Ok(pt); }
                    last_occluder = dom.element_data(fh).map(|e| e.tag.clone());
                }
            } else { return Ok(pt); }
        } else if let Some(hit_dom) = hit_test_indexed(&host.paint_tree, paint_index, pt)
            .and_then(|h| element_from_layout_in(dom, &host.owners, h.node))
        {
            if hit_matches_target(dom, frame_doc, node, hit_dom) { return Ok(pt); }
            last_occluder = dom.element_data(hit_dom).map(|e| e.tag.clone());
        }
    }
    Err(last_occluder)
}

fn element_from_layout_in(dom: &Dom, owners: &HashMap<LayoutNodeId, NodeId>, layout: LayoutNodeId) -> Option<NodeId> {
    let mut node = dom_node(layout, owners)?;
    while dom.element_data(node).is_none() { node = dom.parent(node).or_else(|| dom.shadow_host(node))?; }
    Some(node)
}

fn hit_matches_target(dom: &Dom, doc: NodeId, target: NodeId, hit_dom: NodeId) -> bool {
    if hit_dom == target || dom.is_host_including_inclusive_ancestor(target, hit_dom) { return true; }
    let mut cur = Some(hit_dom);
    for _ in 0..16 {
        let Some(n) = cur else { break };
        if dom.element_data(n).is_some_and(|e| e.is_html("label")) && labelled_control(dom, doc, n) == Some(target) {
            return true;
        }
        cur = dom.parent(n);
    }
    false
}

pub(crate) fn is_focusable_el(dom: &Dom, node: NodeId, data: &ElementData) -> bool {
    if is_disabled(dom, node) { return false; }
    if data.attr("tabindex").is_some_and(|v| v.trim().parse::<i32>().is_ok()) || is_contenteditable(data) {
        return true;
    }
    data.ns == Namespace::Html && match data.tag.as_str() {
        "button" | "select" | "textarea" | "summary" | "iframe" => true,
        "input" => input_type(data) != "hidden",
        "a" | "area" => data.attr("href").is_some(),
        _ => false,
    }
}

pub(crate) fn is_contenteditable(data: &ElementData) -> bool {
    data.attr("contenteditable")
        .is_some_and(|v| v.is_empty() || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("plaintext-only"))
}

fn has_global_aria_prop(data: &ElementData) -> bool {
    ["aria-label", "aria-labelledby", "aria-describedby", "aria-live", "aria-roledescription", "aria-keyshortcuts"]
        .iter().any(|k| data.attr(k).is_some())
}

fn has_click_handler(dom: &Dom, node: NodeId, data: &ElementData) -> bool {
    data.attr("onclick").is_some()
        || (!(data.ns == Namespace::Html && matches!(data.tag.as_str(), "html" | "body" | "form"))
            && !dom.listener_ids(node).is_empty())
}

pub(crate) fn compute_role(host: &WebHost, _doc: NodeId, node: NodeId) -> WebA11yRole {
    let dom = &host.page.dom;
    let Some(data) = dom.element_data(node) else { return WebA11yRole::Generic };
    if let Some(raw_role) = data.attr("role") {
        for tok in raw_role.split_ascii_whitespace() {
            let lower = tok.to_ascii_lowercase();
            if matches!(lower.as_str(), "presentation" | "none") {
                if !is_focusable_el(dom, node, data) && !has_global_aria_prop(data) {
                    return WebA11yRole::Generic;
                }
                break;
            }
            if let Some(role) = WebA11yRole::from_str(&lower) {
                return if role == WebA11yRole::Button && data.attr("aria-pressed").is_some() {
                    WebA11yRole::ToggleButton
                } else { role };
            }
        }
    }
    implicit_role(dom, node, data)
}

fn implicit_role(dom: &Dom, node: NodeId, data: &ElementData) -> WebA11yRole {
    if data.ns == Namespace::Svg {
        let named = data.tag == "svg" && (data.attr("aria-label").is_some()
            || data.attr("aria-labelledby").is_some()
            || dom.children(node).any(|c| dom.element_data(c).is_some_and(|e| e.tag == "title")));
        return if named { WebA11yRole::Img } else { WebA11yRole::Generic };
    }
    if data.ns != Namespace::Html { return WebA11yRole::Generic; }
    match data.tag.as_str() {
        "a" | "area" => if is_link(data) { WebA11yRole::Link } else { WebA11yRole::Generic },
        "button" => if data.attr("aria-pressed").is_some() { WebA11yRole::ToggleButton } else { WebA11yRole::Button },
        "summary" => WebA11yRole::DisclosureButton,
        "input" => match input_type(data).as_str() {
            "button" | "submit" | "reset" | "image" => WebA11yRole::Button,
            "checkbox" => WebA11yRole::CheckBox,
            "radio" => WebA11yRole::Radio,
            "search" => WebA11yRole::SearchBox,
            "password" => WebA11yRole::PasswordBox,
            "range" => WebA11yRole::Slider,
            "number" => WebA11yRole::SpinButton,
            "color" => WebA11yRole::ColorWell,
            "file" => WebA11yRole::FileUpload,
            _ => WebA11yRole::TextBox,
        },
        "textarea" => WebA11yRole::TextArea,
        "select" => {
            let multi = data.attr("multiple").is_some()
                || data.attr("size").and_then(|s| s.trim().parse::<u32>().ok()).is_some_and(|n| n > 1);
            if multi { WebA11yRole::ListBox } else { WebA11yRole::ComboBox }
        }
        "option" => WebA11yRole::Option,
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => WebA11yRole::Heading,
        "p" => WebA11yRole::Paragraph,
        "nav" => WebA11yRole::Navigation,
        "main" => WebA11yRole::Main,
        "header" => if has_sectioning_ancestor(dom, node) { WebA11yRole::Generic } else { WebA11yRole::Banner },
        "footer" => if has_sectioning_ancestor(dom, node) { WebA11yRole::Generic } else { WebA11yRole::ContentInfo },
        "aside" => WebA11yRole::Complementary,
        "search" => WebA11yRole::Search,
        "form" => WebA11yRole::Form,
        "section" => if data.attr("aria-label").is_some() || data.attr("aria-labelledby").is_some() || data.attr("title").is_some() {
            WebA11yRole::Region
        } else { WebA11yRole::Generic },
        "article" => WebA11yRole::Article,
        "figure" => WebA11yRole::Figure,
        "ul" | "ol" | "menu" => WebA11yRole::List,
        "li" => WebA11yRole::ListItem,
        "table" => WebA11yRole::Table,
        "tr" => WebA11yRole::Row,
        "td" => WebA11yRole::Cell,
        "th" => if data.attr("scope").is_some_and(|s| s.trim().eq_ignore_ascii_case("row")) {
            WebA11yRole::RowHeader
        } else { WebA11yRole::ColumnHeader },
        "hr" => WebA11yRole::Separator,
        "dialog" => WebA11yRole::Dialog,
        "fieldset" | "details" => WebA11yRole::Group,
        "progress" => WebA11yRole::ProgressBar,
        "meter" => WebA11yRole::Meter,
        "output" => WebA11yRole::Status,
        "img" => if data.attr("alt") == Some("") && data.attr("aria-label").is_none()
            && data.attr("aria-labelledby").is_none() && data.attr("title").is_none() {
            WebA11yRole::Generic
        } else { WebA11yRole::Img },
        "canvas" => WebA11yRole::Canvas,
        "video" => WebA11yRole::Video,
        "audio" => WebA11yRole::Audio,
        "iframe" | "frame" => WebA11yRole::Iframe,
        _ => WebA11yRole::Generic,
    }
}

fn has_sectioning_ancestor(dom: &Dom, node: NodeId) -> bool {
    dom.ancestors(node).any(|a| dom.element_data(a).is_some_and(|e| {
        e.ns == Namespace::Html && matches!(e.tag.as_str(), "article" | "aside" | "main" | "nav" | "section")
    }))
}

fn heading_level(data: &ElementData, role: WebA11yRole) -> u8 {
    if role != WebA11yRole::Heading { return 0; }
    if let Some(lv) = data.attr("aria-level").and_then(|s| s.trim().parse::<u8>().ok()) { return lv.clamp(1, 9); }
    match data.tag.as_str() { "h1" => 1, "h2" => 2, "h3" => 3, "h4" => 4, "h5" => 5, "h6" => 6, _ => 2 }
}

fn is_excluded_subtree(styles: &Styles, node: NodeId, data: &ElementData) -> bool {
    if data.ns == Namespace::Html {
        if matches!(data.tag.as_str(), "script" | "style" | "noscript" | "template" | "head" | "meta" | "link" | "title" | "base" | "param" | "source" | "track" | "wbr" | "datalist") {
            return true;
        }
        if (data.tag == "input" && input_type(data) == "hidden") || (data.tag == "dialog" && data.attr("open").is_none()) {
            return true;
        }
    }
    if data.attr("aria-hidden").is_some_and(|v| v.trim().eq_ignore_ascii_case("true")) || data.attr("inert").is_some() {
        return true;
    }
    styles.elements.get(&node).map_or_else(|| data.attr("hidden").is_some(), |st| st.box_style.display == Display::None)
}

fn is_visibility_hidden(styles: &Styles, node: NodeId) -> bool {
    styles.elements.get(&node).is_some_and(|st| matches!(st.inherited.visibility, Visibility::Hidden | Visibility::Collapse))
}

fn build_labels_by_for(dom: &Dom, root_doc: NodeId) -> HashMap<(NodeId, String), Vec<NodeId>> {
    let mut map: HashMap<(NodeId, String), Vec<NodeId>> = HashMap::new();
    let mut roots = vec![root_doc];
    while let Some(r) = roots.pop() {
        for n in dom.descendants(r) {
            let Some(e) = dom.element_data(n) else { continue };
            if let Some(sr) = e.shadow_root { roots.push(sr); }
            if e.is_html("label") {
                if let Some(id) = e.attr("for").filter(|s| !s.is_empty()) {
                    map.entry((r, id.to_string())).or_default().push(n);
                }
            }
        }
    }
    map
}

struct NameCtx<'a> {
    dom: &'a Dom,
    styles: &'a Styles,
    shadow: &'a crate::shadow_js::DocumentShadow,
    labels_by_for: &'a HashMap<(NodeId, String), Vec<NodeId>>,
}

impl NameCtx<'_> {
    fn compute_accname(&self, node: NodeId, role: WebA11yRole, clickable: bool, in_lb: bool, visited: &mut HashSet<NodeId>, depth: usize) -> String {
        if depth > 16 { return String::new(); }
        let Some(data) = self.dom.element_data(node) else { return String::new() };
        // 1. aria-labelledby (non-transitive, cycle-safe)
        if !in_lb {
            if let Some(raw_ids) = data.attr("aria-labelledby") {
                let root = self.dom.subtree_root(node);
                let mut parts = Vec::new();
                visited.insert(node);
                for id in raw_ids.split_ascii_whitespace() {
                    if let Some(target) = self.dom.get_element_by_id(root, id) {
                        let part = if target == node {
                            self.accname_after_lb(node, data, role, clickable, true, visited, depth + 1)
                        } else if visited.insert(target) {
                            let tr = self.dom.element_data(target).map_or(WebA11yRole::Generic, |d| implicit_role(self.dom, target, d));
                            let s = self.compute_accname(target, tr, false, true, visited, depth + 1);
                            visited.remove(&target);
                            s
                        } else { String::new() };
                        if !part.is_empty() { parts.push(part); }
                    }
                }
                visited.remove(&node);
                let joined = collapsed(&parts.join(" "));
                if !joined.is_empty() { return joined; }
            }
        }
        self.accname_after_lb(node, data, role, clickable, in_lb, visited, depth)
    }

    #[allow(clippy::too_many_arguments)]
    fn accname_after_lb(&self, node: NodeId, data: &ElementData, role: WebA11yRole, clickable: bool, in_lb: bool, visited: &mut HashSet<NodeId>, depth: usize) -> String {
        // 2. aria-label
        if let Some(c) = data.attr("aria-label").map(collapsed).filter(|s| !s.is_empty()) { return c; }
        // 3. Host-language labels
        if data.ns == Namespace::Html && is_labelable(data) {
            let root = self.dom.subtree_root(node);
            let mut parts = Vec::new();
            if let Some(id) = data.id().filter(|s| !s.is_empty()) {
                if let Some(labels) = self.labels_by_for.get(&(root, id.to_string())) {
                    for &lbl in labels {
                        if visited.insert(lbl) {
                            let s = self.collect_text(lbl, Some(node), true, depth + 1);
                            visited.remove(&lbl);
                            if !s.is_empty() { parts.push(s); }
                        }
                    }
                }
            }
            if parts.is_empty() {
                if let Some(lbl) = self.dom.ancestors(node).find(|&a| {
                    self.dom.element_data(a).is_some_and(|e| e.is_html("label") && e.attr("for").is_none_or(|f| data.id() == Some(f)))
                }) {
                    if labelled_control(self.dom, root, lbl) == Some(node) && visited.insert(lbl) {
                        let s = self.collect_text(lbl, Some(node), true, depth + 1);
                        visited.remove(&lbl);
                        if !s.is_empty() { parts.push(s); }
                    }
                }
            }
            let joined = collapsed(&parts.join(" "));
            if !joined.is_empty() { return joined; }
        }
        if data.ns == Namespace::Html {
            if matches!(data.tag.as_str(), "img" | "area") || (data.tag == "input" && input_type(data) == "image") {
                if let Some(c) = data.attr("alt").map(collapsed).filter(|s| !s.is_empty()) { return c; }
            }
            for (parent_tag, child_tag) in [("fieldset", "legend"), ("table", "caption"), ("figure", "figcaption")] {
                if data.tag == parent_tag {
                    if let Some(c) = self.dom.children(node).find(|&n| self.dom.is_element(n, Namespace::Html, child_tag)) {
                        let txt = self.collect_text(c, None, in_lb, depth + 1);
                        if !txt.is_empty() { return txt; }
                    }
                }
            }
            if data.tag == "input" {
                match input_type(data).as_str() {
                    "submit" => return data.attr("value").map(collapsed).filter(|s| !s.is_empty()).unwrap_or_else(|| "Submit".into()),
                    "reset" => return data.attr("value").map(collapsed).filter(|s| !s.is_empty()).unwrap_or_else(|| "Reset".into()),
                    "button" => if let Some(v) = data.attr("value").map(collapsed).filter(|s| !s.is_empty()) { return v; },
                    _ => {}
                }
            }
        } else if data.ns == Namespace::Svg && data.tag == "svg" {
            if let Some(t) = self.dom.children(node).find(|&c| self.dom.element_data(c).is_some_and(|e| e.tag == "title")) {
                let c = collapsed(&self.dom.text_content(t));
                if !c.is_empty() { return c; }
            }
        }
        // 4. Name from content
        if in_lb || supports_name_from_content(role, clickable) {
            let txt = self.collect_text(node, None, in_lb, depth + 1);
            if !txt.is_empty() { return txt; }
        }
        // 5. placeholder (text controls)
        if role.is_text_input() {
            if let Some(c) = data.attr("placeholder").map(collapsed).filter(|s| !s.is_empty()) { return c; }
        }
        // 6. title attribute
        data.attr("title").map(collapsed).unwrap_or_default()
    }

    fn compute_accdesc(&self, node: NodeId, data: &ElementData, used_name: &str) -> String {
        if let Some(raw_ids) = data.attr("aria-describedby") {
            let root = self.dom.subtree_root(node);
            let mut visited = HashSet::from([node]);
            let mut parts = Vec::new();
            for id in raw_ids.split_ascii_whitespace() {
                if let Some(t) = self.dom.get_element_by_id(root, id) {
                    if visited.insert(t) {
                        let s = self.collect_text(t, None, true, 1);
                        visited.remove(&t);
                        if !s.is_empty() { parts.push(s); }
                    }
                }
            }
            let joined = collapsed(&parts.join(" "));
            if !joined.is_empty() { return joined; }
        }
        if let Some(c) = data.attr("aria-description").map(collapsed).filter(|s| !s.is_empty()) { return c; }
        data.attr("title").map(collapsed).filter(|c| !c.is_empty() && c != used_name).unwrap_or_default()
    }

    fn collect_text(&self, root: NodeId, skip: Option<NodeId>, allow_hidden: bool, depth: usize) -> String {
        if depth > 24 { return String::new(); }
        let mut out = String::new();
        self.walk_text(root, skip, allow_hidden, depth, &mut out);
        collapsed(&out)
    }

    fn walk_text(&self, node: NodeId, skip: Option<NodeId>, allow_hidden: bool, depth: usize, out: &mut String) {
        if depth > 24 || out.len() > 1024 { return; }
        let Some(data) = self.dom.element_data(node) else { return };
        for child in flat_kids(self.dom, node, data, self.shadow) {
            if Some(child) == skip { continue; }
            match self.dom.node(child).map(|n| &n.data) {
                Some(NodeData::Text(t)) => {
                    if !out.is_empty() && !out.ends_with(' ') && !t.starts_with(char::is_whitespace) { out.push(' '); }
                    out.push_str(t);
                }
                Some(NodeData::Element(e)) => {
                    if e.ns == Namespace::Html && matches!(e.tag.as_str(), "script" | "style" | "noscript" | "template") { continue; }
                    if !allow_hidden && (is_excluded_subtree(self.styles, child, e) || is_visibility_hidden(self.styles, child)) { continue; }
                    if e.is_html("img") {
                        if let Some(alt) = e.attr("alt").filter(|s| !s.is_empty()) {
                            if !out.is_empty() && !out.ends_with(' ') { out.push(' '); }
                            out.push_str(alt);
                        }
                        continue;
                    }
                    if e.ns == Namespace::Html && matches!(e.tag.as_str(), "select" | "textarea" | "input") { continue; }
                    self.walk_text(child, skip, allow_hidden, depth + 1, out);
                }
                _ => {}
            }
        }
    }
}

fn supports_name_from_content(role: WebA11yRole, clickable: bool) -> bool {
    clickable || matches!(
        role,
        WebA11yRole::Button | WebA11yRole::ToggleButton | WebA11yRole::DisclosureButton | WebA11yRole::Link
            | WebA11yRole::Heading | WebA11yRole::MenuItem | WebA11yRole::MenuItemCheckBox
            | WebA11yRole::MenuItemRadio | WebA11yRole::Option | WebA11yRole::Tab | WebA11yRole::TreeItem
            | WebA11yRole::Tooltip | WebA11yRole::CheckBox | WebA11yRole::Radio | WebA11yRole::Switch
            | WebA11yRole::Status | WebA11yRole::Alert | WebA11yRole::Cell | WebA11yRole::ColumnHeader | WebA11yRole::RowHeader
    )
}

fn absorbs_text_children(role: WebA11yRole, clickable: bool) -> bool {
    clickable || matches!(
        role,
        WebA11yRole::Button | WebA11yRole::ToggleButton | WebA11yRole::DisclosureButton | WebA11yRole::Link
            | WebA11yRole::Heading | WebA11yRole::MenuItem | WebA11yRole::MenuItemCheckBox
            | WebA11yRole::MenuItemRadio | WebA11yRole::Option | WebA11yRole::Tab | WebA11yRole::TreeItem
            | WebA11yRole::Tooltip | WebA11yRole::Status | WebA11yRole::Alert | WebA11yRole::CheckBox
            | WebA11yRole::Radio | WebA11yRole::Switch
    )
}

fn should_assign_ref(role: WebA11yRole, states: WebA11yStates, live: WebA11yLive, is_captcha: bool) -> bool {
    role.is_interactive()
        || matches!(
            role,
            WebA11yRole::Status | WebA11yRole::Alert | WebA11yRole::Log | WebA11yRole::Dialog
                | WebA11yRole::AlertDialog | WebA11yRole::Iframe | WebA11yRole::Canvas
                | WebA11yRole::Video | WebA11yRole::Audio
        )
        || live != WebA11yLive::Off
        || states.contains(WebA11yStates::CLICKABLE)
        || states.contains(WebA11yStates::FOCUSABLE)
        || states.contains(WebA11yStates::FOCUSED)
        || states.contains(WebA11yStates::SCROLLABLE)
        || is_captcha
}

fn compute_toggle(data: &ElementData, role: WebA11yRole) -> WebA11yToggle {
    for attr in ["aria-checked", "aria-pressed"] {
        if let Some(v) = data.attr(attr) {
            return match v.trim().to_ascii_lowercase().as_str() {
                "true" => WebA11yToggle::On, "false" => WebA11yToggle::Off, "mixed" => WebA11yToggle::Mixed, _ => WebA11yToggle::None,
            };
        }
    }
    if matches!(role, WebA11yRole::CheckBox | WebA11yRole::Radio | WebA11yRole::Switch) && data.is_html("input") {
        if data.pseudo.contains(PseudoState::INDETERMINATE) { WebA11yToggle::Mixed }
        else if is_checked(data) { WebA11yToggle::On }
        else { WebA11yToggle::Off }
    } else { WebA11yToggle::None }
}

fn compute_live(data: &ElementData, role: WebA11yRole) -> WebA11yLive {
    if let Some(al) = data.attr("aria-live") {
        return match al.trim().to_ascii_lowercase().as_str() {
            "assertive" => WebA11yLive::Assertive, "polite" => WebA11yLive::Polite, _ => WebA11yLive::Off,
        };
    }
    match role { WebA11yRole::Alert => WebA11yLive::Assertive, WebA11yRole::Status | WebA11yRole::Log => WebA11yLive::Polite, _ => WebA11yLive::Off }
}

fn compute_range(data: &ElementData, role: WebA11yRole) -> Option<WebA11yRange> {
    if is_range(data) {
        let p = range_params(data);
        return Some(WebA11yRange { min: p.min, max: p.max, now: p.value(data), step: p.step });
    }
    if matches!(role, WebA11yRole::Slider | WebA11yRole::SpinButton | WebA11yRole::ProgressBar | WebA11yRole::Meter) {
        let parse = |k: &str| data.attr(k).and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| v.is_finite());
        let min = parse("aria-valuemin").or_else(|| parse("min")).unwrap_or(0.0);
        let max = parse("aria-valuemax").or_else(|| parse("max")).unwrap_or(100.0);
        return Some(WebA11yRange { min, max, now: parse("aria-valuenow").or_else(|| parse("value")).unwrap_or(min), step: parse("step").unwrap_or(1.0) });
    }
    None
}

fn compute_element_states(host: &WebHost, paint_tree: &PaintableTree, node: NodeId, data: &ElementData, role: WebA11yRole, clickable: bool, focusable: bool, focused: bool) -> WebA11yStates {
    let dom = &host.page.dom;
    let is_true = |k: &str| data.attr(k).is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
    let is_set = |k: &str| data.attr(k).is_some_and(|v| !v.trim().is_empty() && !v.trim().eq_ignore_ascii_case("false"));
    let mut s = WebA11yStates::empty();
    s.set(WebA11yStates::FOCUSABLE, focusable);
    s.set(WebA11yStates::FOCUSED, focused);
    s.set(WebA11yStates::DISABLED, is_disabled(dom, node) || is_true("aria-disabled"));
    s.set(WebA11yStates::SELECTED, is_true("aria-selected"));
    if let Some(ae) = data.attr("aria-expanded") {
        s.set(WebA11yStates::EXPANDED, ae.trim().eq_ignore_ascii_case("true"));
        s.set(WebA11yStates::COLLAPSED, ae.trim().eq_ignore_ascii_case("false"));
    } else if data.is_html("details") {
        s.set(WebA11yStates::EXPANDED, data.attr("open").is_some());
        s.set(WebA11yStates::COLLAPSED, data.attr("open").is_none());
    }
    s.set(WebA11yStates::PRESSED, is_true("aria-pressed"));
    s.set(WebA11yStates::READ_ONLY, data.attr("readonly").is_some() || is_true("aria-readonly"));
    s.set(WebA11yStates::REQUIRED, data.attr("required").is_some() || is_true("aria-required"));
    s.set(WebA11yStates::INVALID, is_set("aria-invalid"));
    s.set(WebA11yStates::BUSY, is_true("aria-busy"));
    s.set(WebA11yStates::MODAL, host.media.modal_dialogs.contains(&node) || is_true("aria-modal"));
    s.set(WebA11yStates::EDITABLE, is_text_control(data) || is_contenteditable(data));
    s.set(WebA11yStates::MULTILINE, role == WebA11yRole::TextArea || is_true("aria-multiline"));
    s.set(WebA11yStates::PROTECTED, role == WebA11yRole::PasswordBox);
    s.set(WebA11yStates::VISITED, data.pseudo.contains(PseudoState::VISITED));
    s.set(WebA11yStates::CLICKABLE, clickable);
    s.set(WebA11yStates::MULTISELECT, data.attr("multiple").is_some() || is_true("aria-multiselectable"));
    s.set(WebA11yStates::HAS_POPUP, is_set("aria-haspopup"));
    s.set(WebA11yStates::CURRENT, is_set("aria-current"));
    if let Some(pnode) = paint_tree.find(layout_id(node)) {
        let bs = &pnode.style.box_style;
        let max = pnode.max_scroll();
        let scrolls = (matches!(bs.overflow_x, Overflow::Auto | Overflow::Scroll) && max.x > 0.5)
            || (matches!(bs.overflow_y, Overflow::Auto | Overflow::Scroll) && max.y > 0.5);
        s.set(WebA11yStates::SCROLLABLE, scrolls);
    }
    s
}

struct TreeBuilder<'a> {
    doc_id: u64,
    host: &'a WebHost,
    paint_index: &'a PaintIndex,
    a11y: &'a mut crate::a11y::A11yState,
    filter: &'a WebA11yFilter,
    limits: AiContentLimits,
    nodes: Vec<WebA11yNode>,
    refs: HashMap<u32, RefTarget>,
    security_notices: Vec<AiSecurityNotice>,
    total_candidates: usize,
    omitted_nodes: usize,
    truncated_by_bytes: bool,
    approx_bytes: usize,
    occlusion_probes: usize,
    focused_ref: Option<WebA11yRef>,
    focused_key: Option<u64>,
    record_refs: bool,
}

impl<'a> TreeBuilder<'a> {
    #[allow(clippy::too_many_arguments)]
    fn walk_document(
        &mut self, frame_doc: NodeId, iframe_el: Option<NodeId>, frame_url: &Url,
        frame_layout: Option<&FrameLayout>, start_node: Option<NodeId>,
        parent_key: Option<u64>, base_depth: u16, in_captcha: bool, measurer: &mut dyn TextMeasurer,
    ) {
        let dom = &self.host.page.dom;
        let styles = frame_layout.map_or(&self.host.styles, |f| &f.styles);
        let paint_tree = frame_layout.map_or(&self.host.paint_tree, |f| &f.paint_tree);
        let iframe_origin = frame_layout.map_or(Point::ZERO, |f| f.origin);
        let iframe_clip = frame_layout.map(|f| f.clip);
        let labels_by_for = build_labels_by_for(dom, frame_doc);
        let Some(root_el) = start_node.or_else(|| dom.document_element(frame_doc)) else { return };

        enum Work {
            El { node: NodeId, parent_key: Option<u64>, depth: u16, in_captcha: bool, absorbs_text: bool, label_ctl: bool, vis_hidden_anc: bool },
            Text { text_node: NodeId, text: String, parent_key: Option<u64>, depth: u16, in_captcha: bool },
        }
        let mut stack = vec![Work::El { node: root_el, parent_key, depth: base_depth, in_captcha, absorbs_text: false, label_ctl: false, vis_hidden_anc: false }];

        while let Some(item) = stack.pop() {
            match item {
                Work::Text { text_node, text, parent_key, depth, in_captcha } => {
                    if self.filter.interactive_only { continue; }
                    let clean = sanitize_untrusted(&text, self.limits.max_name_bytes);
                    if clean.is_empty() { continue; }
                    let (bounds, clipped) = node_bounds_and_clip(paint_tree, dom, dom.parent(text_node).unwrap_or(text_node), self.host.viewport, iframe_origin, iframe_clip);
                    let in_vp = clipped.width >= 1.0 && clipped.height >= 1.0;
                    if self.filter.viewport_only && !in_vp { continue; }
                    let mut states = WebA11yStates::empty();
                    if in_vp { states.insert(WebA11yStates::IN_VIEWPORT); }
                    else if bounds.width > 0.0 && bounds.height > 0.0 { states.insert(WebA11yStates::OFFSCREEN); }
                    self.try_push_node(WebA11yNode {
                        stable_key: stable_key(self.doc_id, text_node), ref_id: None, parent_key, depth,
                        role: WebA11yRole::StaticText, tag: "#text".into(), input_type: String::new(),
                        name: clean, description: String::new(), value: String::new(), placeholder: String::new(),
                        href: String::new(), states, toggle: WebA11yToggle::None, live: WebA11yLive::Off,
                        level: 0, range: None, options: Vec::new(), bounds, clipped_bounds: clipped,
                        hit_point: None, is_captcha: in_captcha,
                    }, None);
                }
                Work::El { node, parent_key, depth, in_captcha, absorbs_text, label_ctl, vis_hidden_anc } => {
                    if usize::from(depth) > self.limits.max_depth { continue; }
                    let Some(data) = dom.element_data(node) else { continue };
                    if is_excluded_subtree(styles, node, data) { continue; }
                    let vis_hidden = is_visibility_hidden(styles, node) || (vis_hidden_anc && !styles.elements.contains_key(&node));
                    let detected_captcha = if !in_captcha { detect_captcha_node(dom, node) } else { None };
                    let now_captcha = in_captcha || detected_captcha.is_some();

                    let role = compute_role(self.host, frame_doc, node);
                    let clickable = role.is_interactive() || has_click_handler(dom, node, data);
                    let focusable = is_focusable_el(dom, node, data);
                    let focused = self.host.input.focus == Some(node);
                    let live = compute_live(data, role);
                    let mut states = compute_element_states(self.host, paint_tree, node, data, role, clickable, focusable, focused);

                    let (bounds, clipped) = node_bounds_and_clip(paint_tree, dom, node, self.host.viewport, iframe_origin, iframe_clip);
                    let in_vp = clipped.width >= 1.0 && clipped.height >= 1.0;
                    if in_vp { states.insert(WebA11yStates::IN_VIEWPORT); }
                    else if bounds.width > 0.0 && bounds.height > 0.0 { states.insert(WebA11yStates::OFFSCREEN); }

                    let name_ctx = NameCtx { dom, styles, shadow: &self.host.shadow, labels_by_for: &labels_by_for };
                    let raw_name = if vis_hidden { String::new() } else { name_ctx.compute_accname(node, role, clickable, false, &mut HashSet::new(), 0) };
                    let name = sanitize_untrusted(&raw_name, self.limits.max_name_bytes);

                    let transparent = vis_hidden || (role == WebA11yRole::Generic && name.is_empty()
                        && !clickable && !focusable && !focused && !states.contains(WebA11yStates::SCROLLABLE)
                        && live == WebA11yLive::Off && !now_captcha);
                    let passes = !transparent
                        && (!self.filter.interactive_only || role.is_interactive() || clickable || focusable || focused || now_captcha || role == WebA11yRole::Iframe)
                        && (!self.filter.viewport_only || in_vp);

                    let (mut next_parent, mut next_depth, mut this_absorbs) = (parent_key, depth, absorbs_text);
                    if passes {
                        let sk = stable_key(self.doc_id, node);
                        let ref_id = if should_assign_ref(role, states, live, now_captcha) {
                            if self.record_refs { Some(self.a11y.assign_ref(sk)) } else { self.a11y.lookup_ref(sk) }
                        } else { None };
                        if let Some(kind) = detected_captcha {
                            self.security_notices.push(AiSecurityNotice::CaptchaDetected {
                                kind: kind.into(), container_ref: ref_id,
                                message: format!("CAPTCHA / anti-bot challenge ({kind}) detected; human interaction required"),
                            });
                        }
                        let mut hit_point = None;
                        if in_vp && (role.is_interactive() || clickable || focusable) && self.occlusion_probes < self.limits.max_occlusion_probes {
                            self.occlusion_probes += 1;
                            match probe_hit_point(self.host, self.paint_index, frame_doc, iframe_el, frame_layout, node, clipped) {
                                Ok(pt) => hit_point = Some(pt),
                                Err(_) => states.insert(WebA11yStates::OCCLUDED),
                            }
                        }
                        let description = sanitize_untrusted(&name_ctx.compute_accdesc(node, data, &raw_name), self.limits.max_desc_bytes);
                        let placeholder = sanitize_untrusted(data.attr("placeholder").unwrap_or(""), self.limits.max_value_bytes);
                        let href = if role == WebA11yRole::Link { data.attr("href").map_or_else(String::new, |h| sanitize_href(h, frame_url)) } else { String::new() };
                        let (value, opt_summaries) = extract_value_and_options(dom, node, data, role, self.limits.max_value_bytes);
                        if focused { (self.focused_key, self.focused_ref) = (Some(sk), ref_id); }
                        let target_meta = ref_id.map(|r| (r.0, RefTarget {
                            doc_id: self.doc_id, frame_doc, iframe_el, dom_node: node,
                            tag: data.tag.to_ascii_lowercase(), role, is_captcha: now_captcha,
                        }));
                        let a11y_node = WebA11yNode {
                            stable_key: sk, ref_id, parent_key, depth, role, tag: data.tag.to_ascii_lowercase(),
                            input_type: if data.is_html("input") { input_type(data) } else { String::new() },
                            name, description, value, placeholder, href, states,
                            toggle: compute_toggle(data, role), live, level: heading_level(data, role),
                            range: compute_range(data, role), options: opt_summaries,
                            bounds, clipped_bounds: clipped, hit_point, is_captcha: now_captcha,
                        };
                        if self.try_push_node(a11y_node, target_meta) {
                            next_parent = Some(sk);
                            next_depth = depth.saturating_add(1);
                        }
                        this_absorbs = absorbs_text_children(role, clickable);
                    } else if let Some(kind) = detected_captcha {
                        self.security_notices.push(AiSecurityNotice::CaptchaDetected {
                            kind: kind.into(), container_ref: None,
                            message: format!("CAPTCHA / anti-bot challenge ({kind}) detected; human interaction required"),
                        });
                    }

                    if data.is_html("iframe") || data.is_html("frame") {
                        if let Some(frame) = self.host.frames.by_iframe.get(&node) {
                            let same_origin = frame.url.scheme() == "about" || frame.url.origin().same_origin(&self.host.page.origin);
                            if frame.active && same_origin && usize::from(next_depth) < self.limits.max_depth {
                                let fl = layout_iframe_doc(self.host, node, frame.doc, bounds, if clipped.width > 0.0 && clipped.height > 0.0 { clipped } else { bounds }, measurer);
                                self.walk_document(frame.doc, Some(node), &frame.url, Some(&fl), None, next_parent, next_depth, now_captcha, measurer);
                            }
                        }
                        continue;
                    }
                    if data.is_html("select") { continue; }

                    let is_lbl_ctl = label_ctl || (data.is_html("label") && labelled_control(dom, frame_doc, node).is_some());
                    let kids: Vec<NodeId> = flat_kids(dom, node, data, &self.host.shadow).collect();
                    let mut staged = Vec::with_capacity(kids.len());
                    let mut pending_text: Option<(NodeId, String)> = None;
                    let flush = |pt: &mut Option<(NodeId, String)>, staged: &mut Vec<Work>| {
                        if let Some((text_node, text)) = pt.take().filter(|(_, t)| !t.trim().is_empty()) {
                            staged.push(Work::Text { text_node, text, parent_key: next_parent, depth: next_depth, in_captcha: now_captcha });
                        }
                    };
                    for child in kids {
                        match dom.node(child).map(|n| &n.data) {
                            Some(NodeData::Text(t)) if !vis_hidden && !this_absorbs && !is_lbl_ctl => {
                                match &mut pending_text { Some((_, acc)) => acc.push_str(t), None => pending_text = Some((child, t.clone())) }
                            }
                            Some(NodeData::Element(_)) => {
                                flush(&mut pending_text, &mut staged);
                                staged.push(Work::El { node: child, parent_key: next_parent, depth: next_depth, in_captcha: now_captcha, absorbs_text: this_absorbs, label_ctl: is_lbl_ctl, vis_hidden_anc: vis_hidden });
                            }
                            _ => {}
                        }
                    }
                    flush(&mut pending_text, &mut staged);
                    for w in staged.into_iter().rev() { stack.push(w); }
                }
            }
        }
    }

    fn try_push_node(&mut self, node: WebA11yNode, ref_entry: Option<(u32, RefTarget)>) -> bool {
        self.total_candidates += 1;
        if self.nodes.len() >= self.limits.max_nodes { self.omitted_nodes += 1; return false; }
        let est = 40 + usize::from(node.depth) * 2 + node.name.len() + node.value.len()
            + node.placeholder.len() + node.href.len() + node.description.len() + node.options.len() * 20;
        if self.approx_bytes + est > self.limits.max_snapshot_bytes && !self.nodes.is_empty() {
            self.omitted_nodes += 1;
            self.truncated_by_bytes = true;
            return false;
        }
        self.approx_bytes += est;
        if let Some((num, target)) = ref_entry { self.refs.insert(num, target); }
        self.nodes.push(node);
        true
    }
}

fn extract_value_and_options(dom: &Dom, node: NodeId, data: &ElementData, role: WebA11yRole, max_bytes: usize) -> (String, Vec<WebA11yOptionSummary>) {
    if role == WebA11yRole::PasswordBox {
        return (if control_value(dom, node).is_empty() { String::new() } else { "••••".into() }, Vec::new());
    }
    if data.is_html("select") {
        let opts = options(dom, node);
        let sel = selected_option(dom, node, &opts);
        let val = sel.map(|i| sanitize_untrusted(&opts[i].value, max_bytes)).unwrap_or_default();
        let summaries = opts.iter().enumerate().take(MAX_SELECT_OPTIONS).map(|(i, o)| WebA11yOptionSummary {
            value: sanitize_untrusted(&o.value, 64), label: sanitize_untrusted(&o.label, 96),
            selected: sel == Some(i), disabled: is_disabled(dom, o.node),
        }).collect();
        return (val, summaries);
    }
    if is_text_control(data) || is_range(data) {
        return (sanitize_untrusted(&control_value(dom, node), max_bytes), Vec::new());
    }
    if is_contenteditable(data) {
        return (sanitize_untrusted(&dom.text_content(node), max_bytes), Vec::new());
    }
    if let Some(av) = data.attr("aria-valuetext").or_else(|| data.attr("aria-valuenow")) {
        return (sanitize_untrusted(av, max_bytes), Vec::new());
    }
    (String::new(), Vec::new())
}

impl PageSession {
    pub fn a11y_snapshot(&mut self, filter: &WebA11yFilter, measurer: &mut dyn TextMeasurer) -> WebA11ySnapshot {
        let record = self.build_snapshot_record(filter, true, measurer);
        let snap = record.snapshot.clone();
        self.a11y.push_snapshot(record);
        snap
    }

    pub(crate) fn build_snapshot_record(&mut self, filter: &WebA11yFilter, record_refs: bool, measurer: &mut dyn TextMeasurer) -> SnapshotRecord {
        if self.host.dirty.style
            || self.host.dirty.layout_pending()
            || self.host.dirty.engine
            || self.host.dirty.hints
            || self.host.dirty.has_layout_approx()
            || self.host.page.generation != Some(self.host.page.dom.generation())
        {
            self.host.flush_layout(measurer);
        }
        let start_node = filter.root.as_ref().and_then(|loc| self.resolve_locator_target(loc, true, measurer).ok().map(|t| t.dom_node));
        let limits = filter.limits.clamped();
        let snapshot_id = if record_refs { self.a11y.alloc_snapshot_id() } else { 0 };
        let (doc_id, dom_generation) = (self.document, self.host.page.dom.generation());
        let (url, title) = (scrub_url_str(&self.url, MAX_URL_BYTES), sanitize_untrusted(&self.title, limits.max_name_bytes));
        let (viewport, content_size, scroll) = (self.host.viewport, self.host.paint_tree.content_size, self.host.paint_tree.viewport_scroll);
        let frame_url = self.host.page.url.clone();
        let paint_index = PaintIndex::build(&self.host.paint_tree);

        let mut builder = TreeBuilder {
            doc_id, host: &self.host, paint_index: &paint_index, a11y: &mut self.a11y, filter, limits,
            nodes: Vec::new(), refs: HashMap::new(), security_notices: Vec::new(),
            total_candidates: 0, omitted_nodes: 0, truncated_by_bytes: false, approx_bytes: 256,
            occlusion_probes: 0, focused_ref: None, focused_key: None, record_refs,
        };
        builder.walk_document(self.host.page.doc, None, &frame_url, None, start_node, None, 0, false, measurer);
        let TreeBuilder {
            mut security_notices, focused_ref, focused_key, nodes, total_candidates,
            omitted_nodes, truncated_by_bytes, refs, ..
        } = builder;
        security_notices.extend(self.a11y.permission_notices());

        SnapshotRecord {
            snapshot: WebA11ySnapshot {
                snapshot_id, doc_id, dom_generation, url, title, viewport, content_size, scroll,
                focused_ref, focused_key, nodes, total_candidates, omitted_nodes, truncated_by_bytes,
                security_notices,
            },
            refs,
        }
    }
}

pub use crate::a11y_diff::{format_snapshot_compact, format_snapshot_json};
