//! WAI-ARIA 1.2 + HTML-AAM tree builder, AccName 1.2 name/description,
//! geometry/clip/occlusion probing, Shadow DOM & same-origin iframe walk,
//! and compact text / JSON formatters.
#![forbid(unsafe_code)]

use crate::a11y::{
    detect_captcha_node, link_target, sanitize_href, sanitize_untrusted, scrub_url_str, scrubbed_url, spoken_text,
    stable_key, RefTarget, SnapshotRecord, MAX_URL_BYTES,
};
use crate::content_visibility::{is_auto, skips_contents};
use crate::a11y_diff::format_option_json;
use crate::dom_adapter::{is_checked, is_disabled, is_link};
use crate::elem_bindings::client_bounds;
use crate::form_build::{
    collapsed, control_value, input_type_name, is_range, is_text_control, options, range_params,
    selected_option, SelectOption,
};
use crate::interaction::{is_labelable, labelled_control};
use crate::js_host::WebHost;
use crate::observers_js::mapped_rect;
use crate::session::PageSession;
use crate::tree_build::{
    base_style_engine, build_input, compute_styles, dom_node, flat_kids, layout_id, presentational_hints,
    BuildContext, ImageState, Pictures, Styles,
};
use makepad_compact_str::CompactStr;
use makepad_web_css::{parse_stylesheet, ClipPath, Display, EffectsGroup, LengthPercentage, Overflow, TransformOp, ViewportCtx, Visibility};
use makepad_web_dom::{Dom, ElementData, Namespace, NodeData, NodeId, PseudoState, MAX_TREE_DEPTH};
use makepad_web_layout::{compute_layout, LayoutNodeId, PaintableTree};
use makepad_web_net::Url;
use makepad_web_paint::{hit_test_indexed, PaintIndex};
use makepad_web_types::{
    AiContentLimits, AiLocator, AiSecurityNotice, Point, Rect, Size, TextMeasurer, WebA11yFilter, WebA11yLive,
    WebA11yNode, WebA11yOptionSummary, WebA11yRange, WebA11yRef, WebA11yRole, WebA11ySnapshot,
    WebA11yStates, WebA11yToggle, WebA11yWindow,
};
use std::collections::{HashMap, HashSet};

pub use shown::PaintWork;
use shown::Shown;

/// The most text a name gathers from its content. A longer one for assistive technology stays in
/// the text parts under the node.
const AI_NAME_TEXT: usize = 1024;
const SPOKEN_NAME_TEXT: usize = 64 * 1024;
const PROBE_FRACTIONS: [(f32, f32); 5] = [(0.5, 0.5), (0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)];

pub(crate) struct FrameLayout {
    pub styles: Styles,
    pub paint_tree: PaintableTree,
    pub paint_index: PaintIndex,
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
        .map(|idx| mapped_rect(&host.paint_tree, idx, host.paint_tree.nodes[idx].content_box))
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
        dom, styles: &styles, url: host.active_doc_url(), pictures: &pics, shadow: &host.shadow,
        selected: &host.attrs.option_selected, focus: host.input.focus, caret: host.input.caret, measurer,
    });
    let paint_tree = built.root.as_ref().map_or_else(PaintableTree::default, |r| compute_layout(r, vp_size, measurer));
    FrameLayout {
        styles, paint_index: PaintIndex::build(&paint_tree), paint_tree, owners: built.owners,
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
                let pad = translate_rect(mapped_rect(paint_tree, anc, an.padding_box), iframe_origin);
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

/// What `node` is called in full, whatever of it shows at the moment. `labels` keeps the index of
/// each document for the next name.
pub(crate) fn full_name(host: &WebHost, node: NodeId, role: WebA11yRole, labels: &mut HashMap<NodeId, LabelIndex>) -> String {
    let dom = &host.page.dom;
    let (Some(data), Some(styles)) = (dom.element_data(node), host.holder_styles(node)) else { return String::new() };
    let doc = host.owner_document(node);
    let labels = labels.entry(doc).or_insert_with(|| index_labels(dom, doc, Some(Sight { host, styles, shown: None })));
    let ctx = NameCtx { dom, styles, shadow: &host.shadow, labels_by_for: labels, custom: &host.custom_elements };
    let clickable = role.is_interactive() || is_clickable_leaf(host, node, data);
    sanitize_untrusted(&ctx.compute_accname(node, role, clickable, false, &mut HashSet::new(), 0), AiContentLimits::default().max_name_bytes)
}

/// Whether what is hit at `pt` of the page is `node` or belongs to it.
pub(crate) fn is_hit_at(host: &WebHost, paint_index: &PaintIndex, doc: NodeId, node: NodeId, pt: Point) -> bool {
    hit_test_indexed(&host.paint_tree, paint_index, pt)
        .and_then(|h| element_from_layout_in(&host.page.dom, &host.owners, h.node))
        .is_some_and(|hit| hit_matches_target(&host.page.dom, doc, node, hit))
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
                last_occluder = dom.element_data(ph).map(|e| e.tag.to_string());
                continue;
            }
            if let Some(fl) = frame_layout {
                let local = Point::new(pt.x - fl.origin.x, pt.y - fl.origin.y);
                if let Some(fh) = hit_test_indexed(&fl.paint_tree, &fl.paint_index, local)
                    .and_then(|h| element_from_layout_in(dom, &fl.owners, h.node))
                {
                    if hit_matches_target(dom, frame_doc, node, fh) { return Ok(pt); }
                    last_occluder = dom.element_data(fh).map(|e| e.tag.to_string());
                }
            } else { return Ok(pt); }
        } else if let Some(hit_dom) = hit_test_indexed(&host.paint_tree, paint_index, pt)
            .and_then(|h| element_from_layout_in(dom, &host.owners, h.node))
        {
            if hit_matches_target(dom, frame_doc, node, hit_dom) { return Ok(pt); }
            last_occluder = dom.element_data(hit_dom).map(|e| e.tag.to_string());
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
        "input" => input_type_name(data) != "hidden",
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

pub(crate) fn is_protected_field(data: &ElementData, role: WebA11yRole) -> bool {
    role == WebA11yRole::PasswordBox || (data.is_html("input") && input_type_name(data) == "password")
}

fn is_clickable_leaf(host: &WebHost, node: NodeId, data: &ElementData) -> bool {
    let dom = &host.page.dom;
    // Click listeners on containers often delegate events for the whole application.
    (data.attr("onclick").is_some_and(|s| !s.trim().is_empty()) || dom.has_event_listener(node, "click"))
        && !(data.ns == Namespace::Html && matches!(data.tag.as_str(), "html" | "body" | "form"))
        && !flat_kids(dom, node, data, &host.shadow).any(|n| dom.element_data(n).is_some())
}

pub(crate) fn compute_role(host: &WebHost, _doc: NodeId, node: NodeId) -> WebA11yRole {
    let dom = &host.page.dom;
    let Some(data) = dom.element_data(node) else { return WebA11yRole::Generic };
    let data = &*host.custom_elements.with_default_aria(node, data);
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
        "input" => match input_type_name(data) {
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

pub(crate) fn has_sectioning_ancestor(dom: &Dom, node: NodeId) -> bool {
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
        if (data.tag == "input" && input_type_name(data) == "hidden") || (data.tag == "dialog" && data.attr("open").is_none()) {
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

fn hides_subtree(fx: &EffectsGroup) -> bool {
    let offset = |v: &LengthPercentage| match v {
        LengthPercentage::Percent(p) => *p,
        LengthPercentage::Px(px) if *px >= 0. => 0.,
        _ => f32::NEG_INFINITY,
    };
    fx.opacity <= 0.
        || fx.clip.is_some_and(|[top, right, bottom, left]| {
            left.zip(right).is_some_and(|(l, r)| l >= r) || top.zip(bottom).is_some_and(|(t, b)| t >= b)
        })
        || matches!(&fx.clip_path, ClipPath::Inset { edges, .. }
            if offset(&edges.left) + offset(&edges.right) >= 100.
                || offset(&edges.top) + offset(&edges.bottom) >= 100.)
        || fx.scale.is_some_and(|[x, y, z]| x == 0. || y == 0. || z == 0.)
        || fx.transform.iter().any(|op| match op {
            TransformOp::Scale(x, y) => *x == 0. || *y == 0.,
            TransformOp::Scale3(x, y, z) => *x == 0. || *y == 0. || *z == 0.,
            TransformOp::Matrix([a, b, c, d, _, _]) => a * d == b * c,
            _ => false,
        })
}

/// What one pass over a document finds out for the names and texts in it.
#[derive(Default)]
pub(crate) struct LabelIndex {
    by_for: HashMap<(NodeId, String), Vec<NodeId>>,
    hidden_subtrees: HashSet<NodeId>,
    hidden_text: HashSet<NodeId>,
    /// Attribute text has no paint run. It is readable only on a visible owner.
    hidden_attributes: HashSet<NodeId>,
    /// Text nodes, and controls with a text of their own, of which a person sees only this much.
    cut: HashMap<NodeId, String>,
    /// Elements that have hidden text in them and nothing that shows.
    emptied: HashSet<NodeId>,
    max_text: usize,
    max_depth: usize,
}

/// What an AI's snapshot of a document leaves out because nobody can see it.
struct Sight<'a> {
    host: &'a WebHost,
    styles: &'a Styles,
    /// `None` for a document that was not painted with the page.
    shown: Option<&'a Shown>,
}

pub(crate) fn build_labels_by_for(dom: &Dom, root_doc: NodeId) -> LabelIndex {
    index_labels(dom, root_doc, None)
}

/// Whether `data` says something by itself, without text.
fn stands_alone(data: &ElementData) -> bool {
    data.ns == Namespace::Html && matches!(data.tag.as_str(), "input" | "button" | "select" | "textarea" | "img" | "canvas"
        | "video" | "audio" | "iframe" | "frame" | "object" | "embed" | "progress" | "meter" | "hr" | "summary")
}

fn index_labels(dom: &Dom, root_doc: NodeId, sight: Option<Sight<'_>>) -> LabelIndex {
    let mut index = LabelIndex { max_text: AI_NAME_TEXT, max_depth: 24, ..LabelIndex::default() };
    let shown = sight.as_ref().and_then(|s| s.shown);
    // Each node after its parent, with whether it holds something hidden and something that shows.
    let mut parents: Vec<(NodeId, Option<NodeId>)> = Vec::new();
    let (mut hides, mut shows): (HashSet<NodeId>, HashSet<NodeId>) = Default::default();
    // Subtrees that will be painted only once they scroll near, and those of hidden pictures and of
    // controls that draw their text themselves, where not all of it shows.
    let (mut later, mut dark): (HashSet<NodeId>, HashSet<NodeId>) = Default::default();
    let mut roots = vec![root_doc];
    while let Some(r) = roots.pop() {
        let host = dom.shadow_host(r);
        for n in dom.descendants(r) {
            let parent = dom.parent(n).filter(|p| *p != r).or(host);
            let Some(e) = dom.element_data(n) else {
                let (Some(shown), Some(p), Some(NodeData::Text(text))) = (shown, parent, dom.node(n).map(|n| &n.data)) else { continue };
                let drawn_whole = dom.element_data(p).is_some_and(|e| e.ns == Namespace::Svg
                    || matches!(e.tag.as_str(), "script" | "style" | "noscript" | "template" | "title" | "option" | "textarea"));
                if text.trim().is_empty() { continue; }
                let part = match shown.of(n) {
                    _ if dark.contains(&p) => Some(""),
                    Some(part) => part,
                    None if drawn_whole || later.contains(&p) => None,
                    // A button without elements in it draws its label by itself.
                    None if shown.of(p).is_some() => None,
                    None => Some(""),
                };
                if part.is_none_or(|s| !s.trim().is_empty()) { shows.insert(p); } else { hides.insert(p); }
                if let Some(part) = part { index.cut.insert(n, part.into()); }
                continue;
            };
            if let Some(sr) = e.shadow_root { roots.push(sr); }
            // Index visibility during the existing label pass. A label, description or
            // scoped snapshot can start inside a subtree the main walk would skip.
            if let Some(sight) = &sight {
                let style = sight.styles.elements.get(&n);
                if parent.is_some_and(|p| index.hidden_subtrees.contains(&p))
                    || style.is_some_and(|s| hides_subtree(&s.box_style.fx))
                    || shown.is_some() && is_excluded_subtree(sight.styles, n, e)
                {
                    index.hidden_subtrees.insert(n);
                } else if style.is_some_and(|s| s.inherited.color.a == 0 || s.inherited.font_size <= 0.) {
                    // A descendant can supply its own visible text style.
                    index.hidden_text.insert(n);
                }
                if let Some(shown) = shown {
                    let hidden_picture = shown.hidden_pictures.contains(&n);
                    let part = shown.of(n).flatten();
                    if hidden_picture || part.is_some_and(|p| p.trim().is_empty())
                        || shown.hidden_controls.contains(&n) || is_visibility_hidden(sight.styles, n)
                    {
                        index.hidden_attributes.insert(n);
                    }
                    if hidden_picture || part.is_some() || parent.is_some_and(|p| dark.contains(&p)) { dark.insert(n); }
                    if let Some(part) = part { index.cut.insert(n, part.into()); }
                    if parent.is_some_and(|p| later.contains(&p))
                        || style.is_some_and(|s| is_auto(s)) && skips_contents(sight.host, n)
                    {
                        later.insert(n);
                    }
                    parents.push((n, parent));
                    if index.hidden_attributes.contains(&n) { hides.insert(n); }
                    else if stands_alone(e) && (shown.of(n).is_some() || !dom.children(n).any(|c| dom.element_data(c).is_some())) {
                        shows.insert(n);
                    } else if e.attr("aria-label").or_else(|| e.attr("title")).or_else(|| e.attr("aria-description")).is_some()
                        && style.is_some_and(|s| !s.box_style.width.is_auto() || !s.box_style.height.is_auto())
                    {
                        // A sized, empty custom control needs painted pixels of its own.
                        // Visible text and pictures in it are propagated below.
                        if shown.visible_faces.contains(&n) { shows.insert(n); }
                        else { hides.insert(n); }
                    }
                }
            }
            if e.is_html("label") {
                if let Some(id) = e.attr("for").filter(|s| !s.is_empty()) {
                    index.by_for.entry((r, id.to_string())).or_default().push(n);
                }
            }
        }
    }
    for (n, parent) in parents.into_iter().rev() {
        let (hidden, visible) = (hides.contains(&n), shows.contains(&n));
        if let Some(p) = parent {
            if hidden { hides.insert(p); }
            if visible { shows.insert(p); }
        }
        if hidden && !visible {
            index.emptied.insert(n);
            index.hidden_attributes.insert(n);
        }
    }
    index
}

pub(crate) struct NameCtx<'a> {
    pub(crate) dom: &'a Dom,
    pub(crate) styles: &'a Styles,
    pub(crate) shadow: &'a crate::shadow_js::DocumentShadow,
    pub(crate) labels_by_for: &'a LabelIndex,
    pub(crate) custom: &'a crate::custom_elements_js::CustomElementsState,
}

impl NameCtx<'_> {
    pub(crate) fn compute_accname(&self, node: NodeId, role: WebA11yRole, clickable: bool, in_lb: bool, visited: &mut HashSet<NodeId>, depth: usize) -> String {
        if depth > 16 || self.labels_by_for.hidden_subtrees.contains(&node)
            || self.labels_by_for.hidden_text.contains(&node)
        {
            return String::new();
        }
        let Some(data) = self.dom.element_data(node) else { return String::new() };
        let data = &*self.custom.with_default_aria(node, data);
        // 1. aria-labelledby (non-transitive, cycle-safe)
        if !in_lb {
            if let Some(raw_ids) = data.attr("aria-labelledby") {
                let mut parts = Vec::new();
                visited.insert(node);
                for target in self.dom.attr_targets(node, "aria-labelledby", raw_ids, true) {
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
        let visible_attributes = !self.labels_by_for.hidden_attributes.contains(&node);
        if visible_attributes {
            if let Some(c) = data.attr("aria-label").map(collapsed).filter(|s| !s.is_empty()) { return c; }
        }
        // 3. Host-language labels
        if data.ns == Namespace::Html && is_labelable(data) {
            let root = self.dom.subtree_root(node);
            let mut parts = Vec::new();
            if let Some(id) = data.id().filter(|s| !s.is_empty()) {
                if let Some(labels) = self.labels_by_for.by_for.get(&(root, id.to_string())) {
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
        // Neither its picture nor the text it draws by itself can be read.
        let unseen = self.labels_by_for.cut.contains_key(&node) || self.labels_by_for.emptied.contains(&node);
        if data.ns == Namespace::Html {
            if !unseen && (matches!(data.tag.as_str(), "img" | "area") || (data.tag == "input" && input_type_name(data) == "image")) {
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
            if data.tag == "input" && !unseen {
                match input_type_name(data) {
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
        if role.is_text_input() && !unseen {
            if let Some(c) = data.attr("placeholder").map(collapsed).filter(|s| !s.is_empty()) { return c; }
        }
        // 6. title attribute
        if visible_attributes { data.attr("title").map(collapsed).unwrap_or_default() } else { String::new() }
    }

    fn compute_accdesc(&self, node: NodeId, data: &ElementData, used_name: &str) -> String {
        if self.labels_by_for.hidden_attributes.contains(&node) { return String::new(); }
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
        if depth > self.labels_by_for.max_depth { return String::new(); }
        let mut out = String::new();
        self.walk_text(root, skip, allow_hidden, depth, &mut out);
        collapsed(&out)
    }

    fn walk_text(&self, node: NodeId, skip: Option<NodeId>, allow_hidden: bool, depth: usize, out: &mut String) {
        let labels = self.labels_by_for;
        if depth > labels.max_depth || out.len() > labels.max_text || labels.hidden_subtrees.contains(&node) { return; }
        let Some(data) = self.dom.element_data(node) else { return };
        let hidden_text = labels.hidden_text.contains(&node);
        for child in flat_kids(self.dom, node, data, self.shadow) {
            if out.len() > labels.max_text { break; }
            if Some(child) == skip || labels.hidden_subtrees.contains(&child) { continue; }
            match self.dom.node(child).map(|n| &n.data) {
                Some(NodeData::Text(t)) if !hidden_text => {
                    let t = labels.cut.get(&child).unwrap_or(t);
                    if !out.is_empty() && !out.ends_with(' ') && !t.starts_with(char::is_whitespace) { out.push(' '); }
                    out.push_str(t);
                }
                Some(NodeData::Element(e)) => {
                    if e.ns == Namespace::Html && matches!(e.tag.as_str(), "script" | "style" | "noscript" | "template") { continue; }
                    if !allow_hidden && (is_excluded_subtree(self.styles, child, e) || is_visibility_hidden(self.styles, child)) { continue; }
                    if e.is_html("img") {
                        if let Some(alt) = e.attr("alt").filter(|s| !s.is_empty() && !labels.emptied.contains(&child)) {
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
    s.set(WebA11yStates::PROTECTED, is_protected_field(data, role));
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

/// Who a snapshot is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reader {
    /// Gets what a person can see, within its limits, and the references it acts by.
    Ai,
    /// The operating system's assistive technology gets what the page means, whole.
    Assistive,
}

struct TreeBuilder<'a> {
    reader: Reader,
    /// What the paint shows, for an AI.
    shown: Option<&'a Shown>,
    doc_id: u64,
    host: &'a WebHost,
    paint_index: &'a PaintIndex,
    stable_refs: &'a mut crate::a11y::StableRefs,
    filter: &'a WebA11yFilter,
    limits: AiContentLimits,
    nodes: Vec<WebA11yNode>,
    refs: HashMap<u32, RefTarget>,
    security_notices: Vec<AiSecurityNotice>,
    total_candidates: usize,
    omitted_nodes: usize,
    truncated_by_bytes: bool,
    approx_bytes: usize,
    /// Each option consumes a row of the AI's extraction budget.
    option_count: usize,
    option_offset: usize,
    occlusion_probes: usize,
    focused_ref: Option<WebA11yRef>,
    focused_key: Option<u64>,
    record_refs: bool,
}

impl<'a> TreeBuilder<'a> {
    fn clean(&self, text: &str, max_bytes: usize) -> CompactStr {
        match self.reader {
            Reader::Ai => sanitize_untrusted(text, max_bytes),
            Reader::Assistive => spoken_text(text),
        }.into()
    }

    fn walk_frame(
        &mut self, node: NodeId, (bounds, clipped): (Rect, Rect), root: Option<NodeId>,
        (parent_key, depth): (Option<u64>, u16), in_captcha: bool, measurer: &mut dyn TextMeasurer,
    ) {
        let Some(frame) = self.host.frames.by_iframe.get(&node) else { return };
        let same_origin = frame.url.scheme() == "about" || frame.url.origin().same_origin(&self.host.page.origin);
        if !frame.active || !same_origin || usize::from(depth) >= self.limits.max_depth { return; }
        if root.is_some_and(|n| !self.host.page.dom.is_connected(frame.doc, n)) { return; }
        let clip = if clipped.width > 0.0 && clipped.height > 0.0 { clipped } else { bounds };
        let fl = layout_iframe_doc(self.host, node, frame.doc, bounds, clip, measurer);
        self.walk_document(frame.doc, Some(node), &frame.url, Some(&fl), root, parent_key, depth, in_captcha, measurer);
    }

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
        let labels_by_for = match self.reader {
            Reader::Ai => index_labels(dom, frame_doc, Some(Sight {
                host: self.host, styles, shown: self.shown.filter(|s| iframe_el.is_none_or(|el| s.frames.contains(&el))),
            })),
            Reader::Assistive => LabelIndex { max_text: SPOKEN_NAME_TEXT, max_depth: MAX_TREE_DEPTH, ..index_labels(dom, frame_doc, None) },
        };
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
                    let clean = self.clean(&text, self.limits.max_name_bytes);
                    if clean.is_empty() { continue; }
                    let (bounds, clipped) = node_bounds_and_clip(paint_tree, dom, dom.parent(text_node).unwrap_or(text_node), self.host.viewport, iframe_origin, iframe_clip);
                    let in_vp = clipped.width >= 1.0 && clipped.height >= 1.0;
                    if self.filter.viewport_only && !in_vp { continue; }
                    let mut states = WebA11yStates::empty();
                    if in_vp { states.insert(WebA11yStates::IN_VIEWPORT); }
                    else if bounds.width > 0.0 && bounds.height > 0.0 { states.insert(WebA11yStates::OFFSCREEN); }
                    self.try_push_node(WebA11yNode {
                        stable_key: stable_key(self.doc_id, text_node), ref_id: None, parent_key, depth,
                        role: WebA11yRole::StaticText, tag: "#text".into(), input_type: Default::default(),
                        name: clean, description: CompactStr::new(), value: CompactStr::new(), placeholder: CompactStr::new(),
                        href: Default::default(), states, toggle: WebA11yToggle::None, live: WebA11yLive::Off,
                        level: 0, range: None, options: Vec::new(), bounds, clipped_bounds: clipped,
                        hit_point: None, is_captcha: in_captcha,
                    }, None);
                }
                Work::El { node, parent_key, depth, in_captcha, absorbs_text, label_ctl, vis_hidden_anc } => {
                    if usize::from(depth) > self.limits.max_depth { continue; }
                    let Some(data) = dom.element_data(node) else { continue };
                    let data = &*self.host.custom_elements.with_default_aria(node, data);
                    if labels_by_for.hidden_subtrees.contains(&node) || is_excluded_subtree(styles, node, data) { continue; }
                    let vis_hidden = labels_by_for.hidden_text.contains(&node)
                        || is_visibility_hidden(styles, node) || (vis_hidden_anc && !styles.elements.contains_key(&node));
                    let detected_captcha = if !in_captcha { detect_captcha_node(dom, node) } else { None };
                    let now_captcha = in_captcha || detected_captcha.is_some();

                    let role = compute_role(self.host, frame_doc, node);
                    let clickable = role.is_interactive() || is_clickable_leaf(self.host, node, data);
                    let focusable = is_focusable_el(dom, node, data);
                    let focused = self.host.input.focus == Some(node);
                    let live = compute_live(data, role);
                    let mut states = compute_element_states(self.host, paint_tree, node, data, role, clickable, focusable, focused);

                    let (bounds, clipped) = node_bounds_and_clip(paint_tree, dom, node, self.host.viewport, iframe_origin, iframe_clip);
                    let in_vp = clipped.width >= 1.0 && clipped.height >= 1.0;
                    if in_vp { states.insert(WebA11yStates::IN_VIEWPORT); }
                    else if bounds.width > 0.0 && bounds.height > 0.0 { states.insert(WebA11yStates::OFFSCREEN); }

                    let name_ctx = NameCtx { dom, styles, shadow: &self.host.shadow, labels_by_for: &labels_by_for, custom: &self.host.custom_elements };
                    let raw_name = if vis_hidden { String::new() } else { name_ctx.compute_accname(node, role, clickable, false, &mut HashSet::new(), 0) };
                    let name = self.clean(&raw_name, self.limits.max_name_bytes);
                    let unseen = !clickable && !focusable && !focused && !now_captcha && live == WebA11yLive::Off
                        && role != WebA11yRole::Iframe && (labels_by_for.emptied.contains(&node)
                            || role == WebA11yRole::Img && self.shown.is_some_and(|s| s.hidden_pictures.contains(&node)));

                    let scoped = start_node == Some(node) && in_vp;
                    let transparent = vis_hidden || (!scoped && role == WebA11yRole::Generic && name.is_empty()
                        && !clickable && !focusable && !focused && !states.contains(WebA11yStates::SCROLLABLE)
                        && live == WebA11yLive::Off && !now_captcha);
                    let passes = !transparent && !unseen
                        && (!self.filter.interactive_only || role.is_interactive() || clickable || focusable || focused || now_captcha || role == WebA11yRole::Iframe)
                        && (!self.filter.viewport_only || in_vp);

                    let (mut next_parent, mut next_depth, mut this_absorbs) = (parent_key, depth, absorbs_text);
                    if passes {
                        let sk = stable_key(self.doc_id, node);
                        let ref_id = if should_assign_ref(role, states, live, now_captcha) {
                            if self.record_refs && self.reader == Reader::Ai { Some(self.stable_refs.assign_ref(node)) } else { self.stable_refs.lookup_ref(node) }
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
                        let description = self.clean(&name_ctx.compute_accdesc(node, data, &raw_name), self.limits.max_desc_bytes);
                        let placeholder = self.clean(data.attr("placeholder").filter(|_| !labels_by_for.cut.contains_key(&node)).unwrap_or(""), self.limits.max_value_bytes);
                        let href = data.attr("href").filter(|_| matches!(role, WebA11yRole::Link | WebA11yRole::Option)).map_or_else(String::new, |h| match self.reader {
                            Reader::Ai => sanitize_href(h, frame_url),
                            Reader::Assistive => link_target(h, frame_url).map(|u| scrubbed_url(&u)).unwrap_or_default(),
                        });
                        if focused { (self.focused_key, self.focused_ref) = (Some(sk), ref_id); }
                        let target_meta = ref_id.map(|r| (r.0, RefTarget {
                            doc_id: self.doc_id, frame_doc, iframe_el, dom_node: node,
                            tag: data.tag.to_ascii_lowercase(), role, is_captcha: now_captcha,
                        }));
                        let mut a11y_node = WebA11yNode {
                            stable_key: sk, ref_id, parent_key, depth, role,
                            tag: data.tag.chars().map(|c| c.to_ascii_lowercase()).collect(),
                            input_type: if data.is_html("input") { input_type_name(data).into() } else { Default::default() },
                            name, description, value: CompactStr::new(), placeholder, href: href.into(), states,
                            toggle: compute_toggle(data, role), live, level: heading_level(data, role),
                            range: compute_range(data, role), options: Vec::new(),
                            bounds, clipped_bounds: clipped, hit_point, is_captcha: now_captcha,
                        };
                        self.value_and_options(&name_ctx, node, data, &mut a11y_node);
                        if self.try_push_node(a11y_node, target_meta) {
                            next_parent = Some(sk);
                            next_depth = depth.saturating_add(1);
                        }
                        // A name too long to gather whole leaves the text to the parts below.
                        this_absorbs = absorbs_text_children(role, clickable)
                            && (self.reader == Reader::Ai || raw_name.len() <= labels_by_for.max_text);
                    } else if let Some(kind) = detected_captcha {
                        self.security_notices.push(AiSecurityNotice::CaptchaDetected {
                            kind: kind.into(), container_ref: None,
                            message: format!("CAPTCHA / anti-bot challenge ({kind}) detected; human interaction required"),
                        });
                    }

                    if data.is_html("iframe") || data.is_html("frame") {
                        self.walk_frame(node, (bounds, clipped), None, (next_parent, next_depth), now_captcha, measurer);
                        continue;
                    }
                    if data.is_html("select") { continue; }

                    let is_lbl_ctl = label_ctl || (data.is_html("label") && labelled_control(dom, frame_doc, node).is_some());
                    // Coalesce adjacent text in document order, then reverse just
                    // these children for the depth-first stack.
                    let first_child = stack.len();
                    let mut pending_text: Option<(NodeId, String)> = None;
                    let flush = |pt: &mut Option<(NodeId, String)>, staged: &mut Vec<Work>| {
                        if let Some((text_node, text)) = pt.take().filter(|(_, t)| !t.trim().is_empty()) {
                            staged.push(Work::Text { text_node, text, parent_key: next_parent, depth: next_depth, in_captcha: now_captcha });
                        }
                    };
                    for child in flat_kids(dom, node, data, &self.host.shadow) {
                        match dom.node(child).map(|n| &n.data) {
                            Some(NodeData::Text(t)) if !vis_hidden && !this_absorbs && !is_lbl_ctl => {
                                let t = labels_by_for.cut.get(&child).unwrap_or(t);
                                match &mut pending_text { Some((_, acc)) => acc.push_str(t), None => pending_text = Some((child, t.clone())) }
                            }
                            Some(NodeData::Element(_)) => {
                                flush(&mut pending_text, &mut stack);
                                stack.push(Work::El { node: child, parent_key: next_parent, depth: next_depth, in_captcha: now_captcha, absorbs_text: this_absorbs, label_ctl: is_lbl_ctl, vis_hidden_anc: vis_hidden });
                            }
                            _ => {}
                        }
                    }
                    flush(&mut pending_text, &mut stack);
                    stack[first_child..].reverse();
                }
            }
        }
    }

    fn try_push_node(&mut self, node: WebA11yNode, ref_entry: Option<(u32, RefTarget)>) -> bool {
        self.total_candidates += 1;
        if self.nodes.len() + self.option_count >= self.limits.max_nodes { self.omitted_nodes += 1; return false; }
        let est = Self::estimated_bytes(&node);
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

    fn estimated_bytes(node: &WebA11yNode) -> usize {
        40 + usize::from(node.depth) * 2 + node.name.len() + node.value.len()
            + node.placeholder.len() + node.href.len() + node.description.len()
    }

    fn value_and_options(&mut self, ctx: &NameCtx<'_>, node: NodeId, data: &ElementData, out: &mut WebA11yNode) {
        let (dom, max_bytes) = (ctx.dom, self.limits.max_value_bytes);
        if out.states.contains(WebA11yStates::PROTECTED) {
            if !control_value(dom, node).is_empty() { out.value = "••••".into(); }
            return;
        }
        let labels = ctx.labels_by_for;
        let part = labels.cut.get(&node);
        if data.is_html("select") {
            if part.is_some() { return; }
            let opts = options(dom, node);
            let sel = selected_option(dom, node, &opts);
            // What shows of an option, if anything does.
            let label = |o: &SelectOption| {
                if labels.hidden_subtrees.contains(&o.node) || labels.hidden_text.contains(&o.node) { return None; }
                Some(labels.cut.get(&o.node).unwrap_or(&o.label).clone()).filter(|l| o.label.is_empty() || !l.trim().is_empty())
            };
            out.value = sel.filter(|&i| label(&opts[i]).is_some()).map(|i| self.clean(&opts[i].value, max_bytes)).unwrap_or_default();
            let base = Self::estimated_bytes(out);
            let mut encoded = String::new();
            for (i, o) in opts.iter().enumerate().skip(self.option_offset) {
                let (value, label) = label(o).map_or((CompactStr::new(), "[hidden]".into()), |l|
                    (self.clean(&o.value, max_bytes), self.clean(&l, self.limits.max_name_bytes)));
                let option = WebA11yOptionSummary { value, label, selected: sel == Some(i), disabled: is_disabled(dom, o.node) };
                if self.reader == Reader::Ai {
                    encoded.clear();
                    format_option_json(&option, &mut encoded);
                    let cost = encoded.len() + 1;
                    let over_bytes = self.approx_bytes + base + cost > self.limits.max_snapshot_bytes;
                    if over_bytes || self.nodes.len() + self.option_count + 1 >= self.limits.max_nodes {
                        self.omitted_nodes += opts.len() - i;
                        self.total_candidates += opts.len() - i;
                        self.truncated_by_bytes |= over_bytes;
                        break;
                    }
                    self.approx_bytes += cost;
                    self.option_count += 1;
                    self.total_candidates += 1;
                }
                out.options.push(option);
            }
            return;
        }
        if is_text_control(data) || is_range(data) {
            let mut value = control_value(dom, node);
            if let Some(part) = part.filter(|_| !value.is_empty()) { value = part.clone(); }
            // Assistive technology edits by position in the value, which is therefore left as it is.
            out.value = if self.reader == Reader::Ai { sanitize_untrusted(&value, max_bytes).into() } else { value.into() };
        } else if is_contenteditable(data) {
            out.value = self.clean(&ctx.collect_text(node, None, false, 0), max_bytes);
        } else if let Some(av) = data.attr("aria-valuetext").or_else(|| data.attr("aria-valuenow")) {
            out.value = self.clean(av, max_bytes);
        }
    }
}

/// The nodes of `all`, in document order, that `window` asks for, and how many it leaves out.
fn cut_to_window(all: Vec<WebA11yNode>, window: WebA11yWindow, focused: Option<u64>) -> (Vec<WebA11yNode>, usize) {
    if all.len() <= window.max_nodes { return (all, 0); }
    // The walk emits parents before their children, including across frames.
    // A root points to itself so the first already-marked row ends the climb.
    let mut path: Vec<usize> = Vec::new();
    let mut parents = Vec::with_capacity(all.len());
    let mut keep = vec![false; all.len()];
    let mut take = |mut i: usize, parents: &[usize]| {
        let mut added = 0;
        while !keep[i] {
            keep[i] = true;
            added += 1;
            i = parents[i];
        }
        added
    };
    let mut count = 0;
    let (mut around, mut first_in_view) = (None, None);
    for (i, n) in all.iter().enumerate() {
        path.truncate(usize::from(n.depth));
        debug_assert_eq!(path.last().map(|&p| all[p].stable_key), n.parent_key);
        parents.push(path.last().copied().unwrap_or(i));
        path.push(i);
        if window.around == Some(n.stable_key) { around = Some(i); }
        let visible = n.states.contains(WebA11yStates::IN_VIEWPORT);
        if visible { first_in_view.get_or_insert(i); }
        if visible || around == Some(i) || focused == Some(n.stable_key) {
            count += take(i, &parents);
        }
    }
    // What is read next matters more than what was read before: three steps down for each one up.
    let centre = around.or(first_in_view).unwrap_or(0);
    let (mut down, mut up) = (centre, centre);
    while count < window.max_nodes && (down < all.len() || up > 0) {
        for _ in 0..3 {
            if down < all.len() && count < window.max_nodes { count += take(down, &parents); down += 1; }
        }
        if up > 0 && count < window.max_nodes { up -= 1; count += take(up, &parents); }
    }
    let total = all.len();
    let mut nodes = Vec::with_capacity(count);
    nodes.extend(all.into_iter().zip(keep).filter_map(|(n, keep)| keep.then_some(n)));
    let omitted = total - nodes.len();
    (nodes, omitted)
}

impl PageSession {
    pub(crate) fn flush_layout_if_dirty(&mut self, measurer: &mut dyn TextMeasurer) {
        if self.host.dirty.style
            || self.host.dirty.layout_pending()
            || self.host.dirty.engine
            || self.host.dirty.hints
            || self.host.dirty.has_layout_approx()
            || self.host.page.generation != Some(self.host.page.dom.generation())
        {
            self.host.flush_layout(measurer);
        }
    }

    pub fn a11y_snapshot(&mut self, filter: &WebA11yFilter, measurer: &mut dyn TextMeasurer) -> WebA11ySnapshot {
        let record = self.build_snapshot_record(filter, true, measurer);
        let snap = record.snapshot.clone();
        self.a11y.push_snapshot(record);
        snap
    }

    /// The page for the operating system's assistive technology: all it means, whether it shows or
    /// not, in the part of the document `window` names. It leaves the AI's snapshots, references
    /// and diffs alone.
    pub fn a11y_os_snapshot(&mut self, window: WebA11yWindow, measurer: &mut dyn TextMeasurer) -> WebA11ySnapshot {
        self.flush_layout_if_dirty(measurer);
        let limits = AiContentLimits {
            max_nodes: usize::MAX, max_name_bytes: usize::MAX, max_value_bytes: usize::MAX, max_desc_bytes: usize::MAX,
            max_snapshot_bytes: usize::MAX, max_occlusion_probes: usize::MAX, max_depth: MAX_TREE_DEPTH,
        };
        let filter = WebA11yFilter { limits, ..Default::default() };
        let id = self.a11y.alloc_os_snapshot_id();
        let mut snapshot = self.build_record(Reader::Assistive, &filter, None, id, false, measurer).snapshot;
        (snapshot.nodes, snapshot.omitted_nodes) = cut_to_window(snapshot.nodes, window, snapshot.focused_key);
        snapshot
    }

    /// What the last AI snapshot took to tell what shows.
    pub fn a11y_paint_work(&self) -> PaintWork { self.a11y.paint_work }

    /// Locators and wait conditions query the same tree without allocating snapshot refs.
    pub(crate) fn a11y_query_nodes(&mut self, measurer: &mut dyn TextMeasurer) -> Vec<WebA11yNode> {
        let filter = WebA11yFilter {
            limits: AiContentLimits { max_nodes: 2000, max_snapshot_bytes: 64 * 1024, ..Default::default() },
            ..Default::default()
        };
        self.build_snapshot_record(&filter, false, measurer).snapshot.nodes
    }

    pub(crate) fn a11y_find_aria(
        &mut self, role: Option<WebA11yRole>, name: Option<&str>, contains: Option<&str>,
        nth: usize, measurer: &mut dyn TextMeasurer,
    ) -> Option<WebA11yNode> {
        let needle = contains.map(str::to_ascii_lowercase);
        self.a11y_query_nodes(measurer).into_iter()
            .filter(|n| role.is_none_or(|r| n.role == r))
            .filter(|n| name.is_none_or(|w| n.name.eq_ignore_ascii_case(w)))
            .filter(|n| needle.as_ref().is_none_or(|sub| n.name.to_ascii_lowercase().contains(sub)))
            .nth(nth)
    }

    fn build_snapshot_record(&mut self, filter: &WebA11yFilter, record_refs: bool, measurer: &mut dyn TextMeasurer) -> SnapshotRecord {
        self.flush_layout_if_dirty(measurer);
        let root = filter.root.as_ref().and_then(|loc| self.resolve_locator(loc, measurer).ok());
        let filter = WebA11yFilter { limits: filter.limits.clamped(), ..filter.clone() };
        let id = if record_refs { self.a11y.alloc_snapshot_id() } else { 0 };
        self.build_record(Reader::Ai, &filter, root.map(|t| (t.iframe_el, t.dom_node)), id, record_refs, measurer)
    }

    /// `root` is the node `filter` is limited to, with the frame it is in.
    fn build_record(&mut self, reader: Reader, filter: &WebA11yFilter, root: Option<(Option<NodeId>, NodeId)>, snapshot_id: u64,
        record_refs: bool, measurer: &mut dyn TextMeasurer) -> SnapshotRecord {
        let limits = filter.limits;
        let (doc_id, dom_generation) = (self.document, self.host.page.dom.generation());
        let (url, title) = match reader {
            Reader::Ai => (scrub_url_str(&self.url, MAX_URL_BYTES), sanitize_untrusted(&self.title, limits.max_name_bytes)),
            Reader::Assistive => (Url::parse(&self.url).map_or_else(|_| String::new(), |u| scrubbed_url(&u)), spoken_text(&self.title)),
        };
        let (viewport, content_size, scroll) = (self.host.viewport, self.host.paint_tree.content_size, self.host.paint_tree.viewport_scroll);
        let frame_url = self.host.page.url.clone();
        // Occlusion probes read the same geometry and stacking as pointer events.
        let paint_index = self.host.paint_cache.take_index().unwrap_or_else(|| PaintIndex::build(&self.host.paint_tree));
        let shown = (reader == Reader::Ai).then(|| {
            let pictures = &self.host.page.pictures;
            let entries: HashMap<_, _> = pictures.states.iter().enumerate().filter_map(|(i, s)| match s {
                ImageState::Raster { handle, .. } => Some((*handle, i)),
                _ => None,
            }).collect();
            shown::look(&self.host.page.dom, &self.host.paint_tree, &paint_index, &|image| {
                entries.get(&image).and_then(|i| pictures.raster_rgba.get(i)).is_some_and(|(_, _, rgba)| looks_opaque(rgba))
            })
        });
        if let Some(shown) = &shown { self.a11y.paint_work = shown.work; }

        let option_offset = match (root, filter.root.as_ref()) {
            (Some(_), Some(AiLocator::Ref { snapshot_id: Some(id), .. })) =>
                self.a11y.find_snapshot(Some(*id)).map_or(0, |record| record.next_option),
            _ => 0,
        };
        let mut stable_refs = self.host.stable_refs.borrow_mut();
        let mut builder = TreeBuilder {
            reader, shown: shown.as_ref(),
            doc_id, host: &self.host, paint_index: &paint_index, stable_refs: &mut stable_refs, filter, limits,
            nodes: Vec::new(), refs: HashMap::new(), security_notices: Vec::new(),
            total_candidates: 0, omitted_nodes: 0, truncated_by_bytes: false, approx_bytes: 256,
            option_count: 0, option_offset,
            occlusion_probes: 0, focused_ref: None, focused_key: None, record_refs,
        };
        // A missing or stale scope must never widen the read to the entire document.
        if let Some((Some(iframe), node)) = root {
            let bounds = node_bounds_and_clip(&self.host.paint_tree, &self.host.page.dom, iframe, viewport, Point::ZERO, None);
            builder.walk_frame(iframe, bounds, Some(node), (None, 0), false, measurer);
        } else if filter.root.is_none() || root.is_some() {
            builder.walk_document(self.host.page.doc, None, &frame_url, None, root.map(|(_, node)| node), None, 0, false, measurer);
        }
        let TreeBuilder {
            mut security_notices, focused_ref, focused_key, nodes, total_candidates,
            omitted_nodes, truncated_by_bytes, refs, option_count, ..
        } = builder;
        drop(stable_refs);
        self.host.paint_cache.restore_index(paint_index);
        security_notices.extend(self.a11y.permission_notices());

        let mut snapshot = WebA11ySnapshot {
            snapshot_id, doc_id, dom_generation, url, title, viewport, content_size, scroll,
            focused_ref, focused_key, nodes, total_candidates, omitted_nodes, truncated_by_bytes,
            security_notices,
        };
        if option_count > 0 { fit_options(&mut snapshot, limits.max_snapshot_bytes); }
        let next_option = match snapshot.nodes.as_slice() {
            [select] if root.is_some() && select.tag == "select" && snapshot.omitted_nodes > 0 => option_offset + select.options.len(),
            _ => 0,
        };
        SnapshotRecord { next_option, snapshot, refs }
    }
}

/// Account for the exact envelope (including notices and escaped metadata)
/// once. The AI serializes options as either JSON or shorter compact strings.
fn fit_options(snapshot: &mut WebA11ySnapshot, budget: usize) {
    let mut bytes = format_snapshot_json(snapshot).len();
    if bytes <= budget { return; }
    let mut encoded = String::new();
    snapshot.truncated_by_bytes = true;
    for node in snapshot.nodes.iter_mut().rev() {
        while let Some(option) = node.options.pop() {
            encoded.clear();
            format_option_json(&option, &mut encoded);
            bytes -= encoded.len() + if node.options.is_empty() { ",\"options\":[]".len() } else { 1 };
            snapshot.omitted_nodes += 1;
            if snapshot.omitted_nodes > 1 && snapshot.omitted_nodes.ilog10() > (snapshot.omitted_nodes - 1).ilog10() {
                bytes += 1;
            }
            if bytes <= budget { return; }
        }
    }
}

/// Whether RGBA pixels hide what is under them, by a few hundred of them spread over the picture.
fn looks_opaque(rgba: &[u8]) -> bool {
    let pixels = rgba.len() / 4;
    let step = (pixels / 256).max(1);
    pixels > 0 && (0..pixels).step_by(step).all(|i| rgba[i * 4 + 3] >= 230)
}

pub use crate::a11y_diff::{format_snapshot_compact, format_snapshot_json};

/// What of a page's text and pictures a person can see, read off the list the page is painted
/// from, so that an AI reads no more than that.
///
/// The list has every run in paint order, with its place, clips and turns. A run shows unless a
/// later opaque fill lies over it, a clip cuts it off, it is too small or faint to see, or it is
/// where no scrolling reaches. What scrolls apart is a space of its own: the viewport, the page in
/// it, and every scroll container and frame. A run off its port is tried where scrolling would
/// bring it, so that the rest of a long page counts as shown and what always stays under a fixed
/// cover does not.
///
/// What a canvas, a video's alpha, a blend or an SVG reference hides is not known here, and text is
/// taken to show under those.
///
/// The list does not say which box a run came from. That is found by the document, the place in it
/// and the text, and where several boxes agree in all of these, by the place on the page too.
/// Boxes that lie on each other even there show no more than the least visible of them.
///
/// A button without elements in it, a field and a select draw their text by themselves. That is
/// told whole or not at all, by the line of their box it is drawn in.
///
/// Cost: one walk of the list, one pass that puts the steps of 3D scenes in order, and one sweep
/// per space over a tree of its sample columns: `O((runs + fills) log² runs)`, however the boxes
/// lie over each other.
mod shown {
    use super::rect_intersect;
    use crate::a11y::is_stripped_spoof_or_control;
    use crate::text_runs::graphemes;
    use crate::tree_build::PSEUDO_ID_BASE;
    use makepad_web_css::{Direction, Overflow, Visibility, WritingMode};
    use makepad_web_dom::{Dom, NodeData, NodeId};
    use makepad_web_layout::transform_3d::{
        context_parent, forces_flat_grouping, from_affine, mul4, node_transform_4x4, perspective_matrix, perspective_origin, Mat4, IDENTITY4,
    };
    use makepad_web_layout::{LineItem, PaintContent, PaintNode, PaintableTree, TextFragment};
    use makepad_web_paint::{
        build_display_list_windowed_with_scratch, homography, root_scroll_bounds, scroll_bounds, shows_back, PaintIndex,
        WindowPaintScratch, WindowedDisplayList,
    };
    use makepad_web_types::{
        BlendMode, BorderRadii, BorderStyle, ClipShape, DisplayItem, FilterOp, FormControlKind, GradientFill, ImageHandle,
        PictureRef, Point, Rect, Size,
    };
    use std::cell::OnceCell;
    use std::collections::{BinaryHeap, HashMap, HashSet};
    use std::num::NonZeroU32;
    use std::ops::Range;

    /// A run or a picture shows when this much of it does, in pixels.
    const MIN_INK_PX: f32 = 2.0;
    /// Text fainter than this is not read, and a fill at least as strong as `COVER` hides.
    const FAINT: f32 = 0.1;
    const COVER: f32 = 0.9;
    /// The least sine of the angle between a line of text and its letters that can still be read.
    const SLANT: f32 = 0.17;
    /// Points tried along a run, each standing for an eighth of its text.
    const SAMPLES: usize = 8;
    /// Scroll containers nested deeper than this count as clips: what they show now is what shows.
    const MAX_SPACES_DEEP: usize = 16;
    /// Farther than any page reaches, for a list without viewport culling.
    const FAR: f32 = 1.0e7;

    type Map = [[f64; 3]; 3];
    const SAME: Map = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

    fn affine([a, b, c, d, x, y]: [f32; 6]) -> Map {
        [[a, c, x], [b, d, y], [0.0, 0.0, 1.0]].map(|row| row.map(f64::from))
    }

    /// `inner`, then `outer`.
    fn then(outer: &Map, inner: &Map) -> Map {
        std::array::from_fn(|r| std::array::from_fn(|c| (0..3).map(|k| outer[r][k] * inner[k][c]).sum()))
    }

    /// `None` behind the viewer.
    fn place(m: &Map, p: Point) -> Option<Point> {
        let (x, y) = (f64::from(p.x), f64::from(p.y));
        let [px, py, w] = [0, 1, 2].map(|r| m[r][0] * x + m[r][1] * y + m[r][2]);
        let at = Point::new((px / w) as f32, (py / w) as f32);
        (w > 1e-6 && at.x.is_finite() && at.y.is_finite()).then_some(at)
    }

    /// The corners of `r`, clockwise from its top left.
    fn corners(m: &Map, r: Rect) -> Option<[Point; 4]> {
        Some([
            place(m, Point::new(r.x, r.y))?, place(m, Point::new(r.right(), r.y))?,
            place(m, Point::new(r.right(), r.bottom()))?, place(m, Point::new(r.x, r.bottom()))?,
        ])
    }

    fn bounds(c: &[Point; 4]) -> Rect {
        let x = c.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), p| (lo.min(p.x), hi.max(p.x)));
        let y = c.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), p| (lo.min(p.y), hi.max(p.y)));
        Rect::new(x.0, y.0, x.1 - x.0, y.1 - y.0)
    }

    fn map_rect(m: &Map, r: Rect) -> Option<Rect> { corners(m, r).map(|c| bounds(&c)) }

    fn is_upright(c: &[Point; 4]) -> bool {
        let level = |a: Point, b: Point| (a.x - b.x).abs() < 0.5 || (a.y - b.y).abs() < 0.5;
        level(c[0], c[1]) && level(c[1], c[2])
    }

    /// Rectangles inside the convex quadrilateral `c`, covering all of it but slivers at its edges.
    fn slabs(c: &[Point; 4], mut each: impl FnMut(Rect)) {
        if is_upright(c) { return each(bounds(c)); }
        const SLABS: usize = 16;
        let b = bounds(c);
        let across = |y: f32| {
            let mut hit = (f32::INFINITY, f32::NEG_INFINITY);
            for i in 0..4 {
                let (p, q) = (c[i], c[(i + 1) % 4]);
                if (p.y <= y) != (q.y <= y) {
                    let x = p.x + (q.x - p.x) * (y - p.y) / (q.y - p.y);
                    hit = (hit.0.min(x), hit.1.max(x));
                }
            }
            hit
        };
        let step = b.height / SLABS as f32;
        for i in 0..SLABS {
            let y = b.y + step * i as f32;
            let (top, bottom) = (across(y + step * 0.01), across(y + step * 0.99));
            let (x0, x1) = (top.0.max(bottom.0), top.1.min(bottom.1));
            if x1 > x0 { each(Rect::new(x0, y, x1 - x0, step)); }
        }
    }

    struct Space {
        parent: usize,
        depth: usize,
        /// Into the parent's space, scrolled as now.
        up: Map,
        /// Where it shows, in the parent's space.
        port: Rect,
        /// What scrolling can bring there, in this space.
        reach: Rect,
        /// Into the space of the viewport, scrolled as now.
        root: Map,
    }

    /// The open scopes around a paint step.
    #[derive(Clone)]
    struct Pen {
        space: usize,
        to: Map,
        clip: Option<Rect>,
        alpha: f32,
        /// Whether a fill drawn here lands as it is.
        solid: bool,
        /// The translation of the innermost transform, which places a frame.
        origin: Point,
        /// The document painted here, by its place in `pages`.
        page: usize,
    }

    impl Pen {
        fn clip_to(&mut self, local: Rect) {
            let Some(r) = map_rect(&self.to, local) else { return self.alpha = 0.0 };
            self.clip = Some(self.clip.map_or(r, |c| rect_intersect(c, r)));
        }
    }

    /// A run of text, or a picture, whose text is empty.
    struct Ink<'l> {
        page: usize,
        keys: [Key; 2],
        /// Where its top left is on the page, scrolled as now.
        place: Option<Point>,
        text: &'l str,
        order: u32,
        space: usize,
        area: Rect,
        at: [Point; SAMPLES],
        /// The part of the run between its first and last sample.
        span: (f32, f32),
        /// The samples that show.
        mask: u8,
        /// Whether it shows without scrolling.
        now: bool,
    }

    #[derive(Clone, Copy)]
    struct Fill {
        rect: Rect,
        order: u32,
        /// The space below this one it was painted in, or this one.
        via: usize,
    }

    struct Query { at: Point, order: u32, trial: u32, bit: u8 }

    /// One space an ink is tried in, at up to three places.
    struct Trial { ink: u32, covered: [u8; 3], places: usize }

    /// A place an ink is tried at; samples outside the port are not asked about.
    #[derive(Clone, Copy)]
    struct Spot { area: Rect, at: [Option<Point>; SAMPLES] }

    /// Which fills a query is about: an ink that had to be scrolled into view no longer lies under
    /// what scrolled with it.
    const ALL: usize = 0;
    const NOT_PAGE: usize = 1;
    const OWN: usize = 2;

    /// How much the last look at a page took.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct PaintWork {
        pub inks: usize,
        pub fills: usize,
        pub queries: usize,
        /// Tree nodes the sweeps visited.
        pub steps: usize,
    }

    #[derive(Default)]
    pub(crate) struct Shown {
        /// Of each text node that was laid out, and each control that draws a text of its own, what
        /// shows when that is not all of it.
        text: HashMap<NodeId, Option<String>>,
        /// The elements whose picture is wholly hidden.
        pub hidden_pictures: HashSet<NodeId>,
        /// A control with no painted text can still carry an accessible name.
        pub hidden_controls: HashSet<NodeId>,
        /// A named CSS box can paint a background in place of text.
        pub visible_faces: HashSet<NodeId>,
        /// The frames whose documents were painted.
        pub frames: HashSet<NodeId>,
        pub work: PaintWork,
    }

    impl Shown {
        /// `None` when `node` was not painted; else what shows of it, `Some(None)` being all.
        pub fn of(&self, node: NodeId) -> Option<Option<&str>> { self.text.get(&node).map(|t| t.as_deref()) }
    }

    struct Walk<'l> {
        spaces: Vec<Space>,
        inks: Vec<Ink<'l>>,
        /// By space.
        fills: Vec<Vec<Fill>>,
        painted: usize,
        order: u32,
        /// How far the steps from one to another move when 3D scenes are put in order.
        moves: Vec<(u32, u32, i64)>,
    }

    fn radius(r: BorderRadii, rect: Rect) -> f32 {
        r.tl.max(r.tr).max(r.br).max(r.bl).min(rect.width.min(rect.height) * 0.5).max(0.0)
    }

    fn deflate(r: Rect, by: f32) -> Rect {
        let (w, h) = (r.width - 2.0 * by, r.height - 2.0 * by);
        if w > 0.0 && h > 0.0 { Rect::new(r.x + by, r.y + by, w, h) } else { Rect::ZERO }
    }

    fn fills_tile(rect: Rect, tile: Rect, pitch: Size) -> bool {
        let axis = |pitch: f32, len: f32, lo: f32, hi: f32, from: f32, to: f32| {
            if pitch > 0.0 { pitch <= len + 0.5 } else { lo <= from + 0.5 && hi >= to - 0.5 }
        };
        axis(pitch.width, tile.width, tile.x, tile.right(), rect.x, rect.right())
            && axis(pitch.height, tile.height, tile.y, tile.bottom(), rect.y, rect.bottom())
    }

    impl<'l> Walk<'l> {
        fn fill(&mut self, pen: &Pen, local: Rect, alpha: f32) {
            if !pen.solid || !(pen.alpha * alpha >= COVER) || !(local.width > 0.0 && local.height > 0.0) { return; }
            let Some(c) = corners(&pen.to, local) else { return };
            let mut parts = Vec::new();
            slabs(&c, |r| parts.push(r));
            self.painted += 1;
            for mut rect in parts {
                let mut space = pen.space;
                if let Some(clip) = pen.clip { rect = rect_intersect(rect, clip); }
                let mut via = space;
                loop {
                    rect = rect_intersect(rect, self.spaces[space].reach);
                    if !(rect.width > 0.0 && rect.height > 0.0) { break; }
                    self.fills[space].push(Fill { rect, order: self.order, via });
                    if space == 0 { break; }
                    let s = &self.spaces[space];
                    let Some(c) = corners(&s.up, rect).filter(is_upright) else { break };
                    rect = rect_intersect(bounds(&c), s.port);
                    (via, space) = (space, s.parent);
                }
            }
        }

        /// Fills `outer` but for `hole`.
        fn ring(&mut self, pen: &Pen, outer: Rect, hole: Rect, alpha: f32) {
            if !(hole.width > 0.0 && hole.height > 0.0) { return self.fill(pen, outer, alpha); }
            let [x0, x1] = [hole.x, hole.right()].map(|x| x.max(outer.x).min(outer.right()));
            let [y0, y1] = [hole.y, hole.bottom()].map(|y| y.max(outer.y).min(outer.bottom()));
            for r in [
                Rect::new(outer.x, outer.y, outer.width, y0 - outer.y), Rect::new(outer.x, y1, outer.width, outer.bottom() - y1),
                Rect::new(outer.x, y0, x0 - outer.x, y1 - y0), Rect::new(x1, y0, outer.right() - x1, y1 - y0),
            ] { self.fill(pen, r, alpha); }
        }

        fn ink(&mut self, pen: &Pen, local: Rect, text: &'l str, alpha: f32) {
            let at = Point::new(local.x, local.y);
            let keys = [at, Point::new(at.x + pen.origin.x, at.y + pen.origin.y)].map(key);
            let place = place(&then(&self.spaces[pen.space].root, &pen.to), at);
            let mut ink = Ink { page: pen.page, keys, place, text, order: self.order, space: pen.space, area: Rect::ZERO,
                at: [Point::ZERO; SAMPLES], span: (0.0, 1.0), mask: 0, now: false };
            if let Some(c) = corners(&pen.to, local).filter(|_| pen.alpha * alpha >= FAINT) {
                let full = bounds(&c);
                let mut area = rect_intersect(full, self.spaces[pen.space].reach);
                if let Some(clip) = pen.clip { area = rect_intersect(area, clip); }
                let (dx, dy) = (c[1].x - c[0].x, c[1].y - c[0].y);
                let (ex, ey) = (c[3].x - c[0].x, c[3].y - c[0].y);
                let stands = (dx * ey - dy * ex).abs() > SLANT * dx.hypot(dy) * ex.hypot(ey);
                let down = dy.abs() > dx.abs();
                let sides = |r: Rect| if down { (r.height, r.width) } else { (r.width, r.height) };
                let ((long, thick), (seen_long, seen_thick)) = (sides(full), sides(area));
                if stands && thick >= MIN_INK_PX && seen_long >= MIN_INK_PX.min(long * 0.9).max(0.5)
                    && seen_thick >= if text.is_empty() { MIN_INK_PX } else { thick / 3.0 }
                {
                    let mid = |a: Point, b: Point| Point::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
                    let (mut from, mut to) = (mid(c[0], c[3]), mid(c[1], c[2]));
                    if is_upright(&c) {
                        let part = |a: f32, b: f32, lo: f32, hi: f32| {
                            if !((b - a).abs() > 1e-6) { return (0.0, 1.0); }
                            let (p, q) = ((lo - a) / (b - a), (hi - a) / (b - a));
                            (p.min(q).clamp(0.0, 1.0), p.max(q).clamp(0.0, 1.0))
                        };
                        ink.span = if down { part(from.y, to.y, area.y, area.bottom()) } else { part(from.x, to.x, area.x, area.right()) };
                        let along = |f: f32| if down {
                            Point::new(area.x + area.width * 0.5, from.y + (to.y - from.y) * f)
                        } else {
                            Point::new(from.x + (to.x - from.x) * f, area.y + area.height * 0.5)
                        };
                        (from, to) = (along(ink.span.0), along(ink.span.1));
                    }
                    for i in 0..SAMPLES {
                        let f = (i as f32 + 0.5) / SAMPLES as f32;
                        ink.at[i] = Point::new(from.x + (to.x - from.x) * f, from.y + (to.y - from.y) * f);
                        ink.mask |= u8::from(area.contains(ink.at[i])) << i;
                    }
                    (ink.area, ink.now) = (area, true);
                }
            }
            self.inks.push(ink);
        }

        fn open_space(&mut self, pen: &Pen, offset: Point, reach: Rect) -> Pen {
            let up = then(&pen.to, &affine([1.0, 0.0, 0.0, 1.0, -offset.x, -offset.y]));
            let parent = &self.spaces[pen.space];
            let port = pen.clip.map_or(parent.reach, |c| rect_intersect(c, parent.reach));
            let root = then(&parent.root, &up);
            self.spaces.push(Space { parent: pen.space, depth: parent.depth + 1, up, port, reach, root });
            self.fills.push(Vec::new());
            Pen { space: self.spaces.len() - 1, to: SAME, clip: None, origin: Point::ZERO, ..pen.clone() }
        }

        /// Moves the steps of 3D scenes to where they come when the `steps` of the list are drawn.
        fn reorder(&mut self, steps: usize, work: &mut PaintWork) {
            if self.moves.is_empty() { return; }
            let mut by = vec![0; steps + 1];
            for &(from, to, n) in &self.moves {
                by[from as usize] += n;
                by[to as usize] -= n;
            }
            let mut sum = 0;
            for b in &mut by {
                sum += *b;
                *b = sum;
            }
            work.steps += steps + self.moves.len();
            for order in self.inks.iter_mut().map(|i| &mut i.order).chain(self.fills.iter_mut().flatten().map(|f| &mut f.order)) {
                *order = (i64::from(*order) + by[*order as usize]) as u32;
                work.steps += 1;
            }
        }

        /// Tries every ink in its own space and in each one around it.
        fn resolve(&mut self, work: &mut PaintWork) {
            let mut trials: Vec<Trial> = Vec::new();
            let mut queries: HashMap<(usize, usize), Vec<Query>> = HashMap::new();
            for (index, ink) in self.inks.iter_mut().enumerate().filter(|(_, ink)| ink.mask != 0) {
                let mut spots = vec![Spot {
                    area: ink.area, at: std::array::from_fn(|i| (ink.mask >> i & 1 == 1).then_some(ink.at[i])),
                }];
                let (mut space, mut fills) = (ink.space, ALL);
                loop {
                    let trial = trials.len() as u32;
                    trials.push(Trial { ink: index as u32, covered: [0; 3], places: spots.len() });
                    if !self.fills[space].is_empty() {
                        let asked = queries.entry((space, fills)).or_default();
                        for (k, spot) in spots.iter().enumerate() {
                            asked.extend(spot.at.iter().enumerate().filter_map(|(i, at)| {
                                at.map(|at| Query { at, order: ink.order, trial, bit: (k * SAMPLES + i) as u8 })
                            }));
                        }
                    }
                    if space == 0 { break; }
                    let s = &self.spaces[space];
                    if s.port.width < MIN_INK_PX || s.port.height < MIN_INK_PX { ink.mask = 0; break; }
                    for spot in &mut spots {
                        let Some(area) = map_rect(&s.up, spot.area) else { ink.mask = 0; break };
                        *spot = Spot { area, at: spot.at.map(|p| p.and_then(|p| place(&s.up, p))) };
                    }
                    let off = |r: Rect| {
                        let axis = |a0: f32, a1: f32, p0: f32, p1: f32| a1.min(p1) - a0.max(p0) < MIN_INK_PX.min((a1 - a0) * 0.5);
                        (axis(r.x, r.right(), s.port.x, s.port.right()), axis(r.y, r.bottom(), s.port.y, s.port.bottom()))
                    };
                    if spots.len() == 1 && off(spots[0].area) != (false, false) {
                        ink.now = false;
                        spots = vec![spots[0]; 3];
                    }
                    if !ink.now {
                        fills = if space == 1 { NOT_PAGE } else { OWN };
                        for (k, spot) in spots.iter_mut().enumerate() {
                            // At the port's start, middle and end on the axes it is off on.
                            let (x_off, y_off) = off(spot.area);
                            let to = |len: f32, p0: f32, room: f32| p0 + (room - len).max(0.0) * k as f32 * 0.5;
                            let dx = if x_off { to(spot.area.width, s.port.x, s.port.width) - spot.area.x } else { 0.0 };
                            let dy = if y_off { to(spot.area.height, s.port.y, s.port.height) - spot.area.y } else { 0.0 };
                            spot.area = Rect::new(spot.area.x + dx, spot.area.y + dy, spot.area.width, spot.area.height);
                            spot.at = spot.at.map(|p| p.map(|p| Point::new(p.x + dx, p.y + dy)));
                        }
                    }
                    for spot in &mut spots {
                        spot.area = rect_intersect(spot.area, s.port);
                        spot.at = spot.at.map(|p| p.filter(|p| s.port.contains(*p)));
                    }
                    space = s.parent;
                }
            }
            for ((space, which), mut asked) in queries {
                let first = asked.iter().map(|q| q.order).min().unwrap_or(u32::MAX);
                let mut fills: Vec<Fill> = self.fills[space].iter().copied().filter(|f| f.order > first && match which {
                    NOT_PAGE => f.via != 1,
                    OWN => f.via == space,
                    _ => true,
                }).collect();
                work.queries += asked.len();
                sweep(&mut fills, &mut asked, &mut work.steps, |q| {
                    let (place, sample) = (usize::from(q.bit) / SAMPLES, usize::from(q.bit) % SAMPLES);
                    trials[q.trial as usize].covered[place] |= 1 << sample;
                });
            }
            for t in &trials {
                let covered = t.covered[..t.places].iter().fold(0xff, |all, c| all & c);
                self.inks[t.ink as usize].mask &= !covered;
            }
            (work.inks, work.fills) = (self.inks.len(), self.painted);
        }
    }

    /// Calls `covered` for every query whose point lies under a fill painted after it. The sweep
    /// goes down the page; each fill waits, until it ends, at the few nodes of a tree over the
    /// queries' columns that make up its width.
    fn sweep(fills: &mut [Fill], queries: &mut [Query], steps: &mut usize, mut covered: impl FnMut(&Query)) {
        if fills.is_empty() { return; }
        fills.sort_unstable_by(|a, b| a.rect.y.total_cmp(&b.rect.y));
        queries.sort_unstable_by(|a, b| a.at.y.total_cmp(&b.at.y));
        let mut columns: Vec<f32> = queries.iter().map(|q| q.at.x).collect();
        columns.sort_unstable_by(f32::total_cmp);
        columns.dedup();
        let n = columns.len();
        let column = |x: f32| columns.partition_point(|&c| c < x) + n;
        let mut open: Vec<BinaryHeap<(u32, u32)>> = vec![BinaryHeap::new(); 2 * n];
        let mut next = 0;
        for q in queries {
            while let Some(f) = fills.get(next).filter(|f| f.rect.y <= q.at.y) {
                next += 1;
                if f.rect.bottom() <= q.at.y { continue; }
                let end = f.rect.bottom().to_bits();
                let (mut a, mut b) = (column(f.rect.x), column(f.rect.right()));
                while a < b {
                    *steps += 1;
                    if a & 1 == 1 { open[a].push((f.order, end)); a += 1; }
                    if b & 1 == 1 { b -= 1; open[b].push((f.order, end)); }
                    (a, b) = (a / 2, b / 2);
                }
            }
            let mut at = column(q.at.x);
            let mut top = 0;
            while at > 0 {
                *steps += 1;
                // Fills that ended above this line never count again.
                while open[at].peek().is_some_and(|&(_, end)| f32::from_bits(end) <= q.at.y) { open[at].pop(); *steps += 1; }
                top = top.max(open[at].peek().map_or(0, |&(order, _)| order));
                at /= 2;
            }
            if top > q.order { covered(q); }
        }
    }

    /// A place in a document, as the list and the layout both have it.
    type Key = (u32, u32);

    /// The two zeroes are one place.
    fn key(p: Point) -> Key { ((p.x + 0.0).to_bits(), (p.y + 0.0).to_bits()) }

    fn is_finite(r: &Rect) -> bool { [r.x, r.y, r.width, r.height].iter().all(|v| v.is_finite()) }

    fn scrolls(o: Overflow) -> bool { matches!(o, Overflow::Auto | Overflow::Scroll) }

    /// A painted document: that of the page, or of a frame in it.
    struct Page<'t> {
        frame: Option<NodeId>,
        tree: &'t PaintableTree,
        /// From its viewport to the page's, scrolled as now.
        root: Map,
        /// From each of its boxes to its viewport, once asked for.
        boxes: OnceCell<Vec<Map>>,
        /// What scrolling can bring into its viewport.
        reach: Rect,
        /// What each box a person can scroll brings into its port, by its number in the list.
        scrollers: HashMap<u32, Rect>,
        /// The pages of the frames in it, by the frame's box.
        frames: HashMap<u32, usize>,
        /// The same by where the frame's content starts, `None` for several that start there.
        placed: HashMap<Key, Option<usize>>,
    }

    impl<'t> Page<'t> {
        fn of(frame: Option<NodeId>, tree: &'t PaintableTree, root: Map) -> Self {
            let (min, max) = root_scroll_bounds(tree);
            let (now, port) = (tree.viewport_scroll, tree.viewport);
            let reach = Some(Rect::new(min.x, min.y, max.x - min.x + port.width, max.y - min.y + port.height)).filter(is_finite)
                .unwrap_or(Rect::new(now.x, now.y, port.width, port.height));
            let (mut scrollers, mut unnamed) = (HashMap::new(), HashSet::new());
            for (i, n) in tree.nodes.iter().enumerate().skip(1) {
                let Some(id) = n.id else {
                    if n.style.box_style.is_scroll_container() { unnamed.insert(i as u32); }
                    continue;
                };
                let (x, y) = (scrolls(n.style.box_style.overflow_x), scrolls(n.style.box_style.overflow_y));
                if !x && !y { continue; }
                let (min, max) = scroll_bounds(&n.style, n.max_scroll());
                let (port, at) = (n.padding_box, n.scroll_offset);
                let range = |scrolls: bool, at: f32, lo: f32, hi: f32| if scrolls { (lo, hi) } else { (at, at) };
                let ((x0, x1), (y0, y1)) = (range(x, at.x, min.x, max.x), range(y, at.y, min.y, max.y));
                let reach = Rect::new(port.x + x0, port.y + y0, port.width + x1 - x0, port.height + y1 - y0);
                if is_finite(&reach) { scrollers.insert(id.0 + 1, reach); }
            }
            // In a frame's part of the list, a box without an element has the same number as another.
            if frame.is_some() { scrollers.retain(|id, _| !unnamed.contains(id)); }
            Self { frame, tree, root, boxes: OnceCell::new(), reach, scrollers, frames: HashMap::new(), placed: HashMap::new() }
        }

        /// Where `p` of the box `i`, or of what scrolls in it, is on the page now.
        fn place(&self, i: usize, p: Point, scrolled: bool) -> Option<Point> {
            let by = if scrolled && i != 0 { self.tree.nodes[i].effective_scroll_offset() } else { Point::ZERO };
            let boxes = self.boxes.get_or_init(|| box_maps(self.tree));
            place(&self.root, place(&boxes[i], Point::new(p.x - by.x, p.y - by.y))?)
        }
    }

    /// Every painted document, the page's first.
    fn pages(root: &PaintableTree) -> Vec<Page<'_>> {
        let mut all = vec![Page::of(None, root, SAME)];
        let mut at = 0;
        while at < all.len() {
            let tree = all[at].tree;
            for (id, inner) in &tree.subframes {
                let (next, page) = (all.len(), &mut all[at]);
                let mut root = SAME;
                if let Some(i) = tree.index_of(*id) {
                    let (start, zoom) = (tree.nodes[i].content_rect(), tree.nodes[i].style.inherited.effective_zoom() as f32);
                    let boxes = page.boxes.get_or_init(|| box_maps(tree));
                    root = then(&then(&page.root, &boxes[i]), &affine([zoom, 0.0, 0.0, zoom, start.x, start.y]));
                    if start.width > 0.0 && start.height > 0.0 {
                        page.frames.insert(id.0, next);
                        page.placed.entry(key(Point::new(start.x, start.y))).and_modify(|p| *p = None).or_insert(Some(next));
                    }
                }
                all.push(Page::of(NonZeroU32::new(id.0).map(NodeId), inner, root));
            }
            at += 1;
        }
        all
    }

    /// From each box of `tree` to its viewport: the map CSSOM View gives one box, for all at once.
    fn box_maps(tree: &PaintableTree) -> Vec<Map> {
        let shift = |p: Point| from_affine([1.0, 0.0, 0.0, 1.0, p.x, p.y]);
        let back = |p: Point| shift(Point::new(-p.x, -p.y));
        // With whether the box stays where it is when the page scrolls.
        let mut maps: Vec<(Mat4, bool)> = Vec::with_capacity(tree.nodes.len());
        for (i, n) in tree.nodes.iter().enumerate() {
            let parent = n.parent.filter(|&p| p < i);
            let (mut m, mut fixed) = parent.map_or((IDENTITY4, false), |p| maps[p]);
            let scroll = parent.filter(|&p| p != 0).map_or(Point::ZERO, |p| tree.nodes[p].effective_scroll_offset());
            if scroll != Point::ZERO { m = mul4(&m, &back(scroll)); }
            let around = context_parent(tree, n).map(|p| &tree.nodes[p]).filter(|p| n.id.is_some() && p.content != PaintContent::Inline);
            let in_scene = around.is_some_and(|p| p.style.box_style.transform_style_preserve_3d() && !forces_flat_grouping(&p.style.box_style));
            if n.id.is_some() && !in_scene { m[8..12].fill(0.0); }
            if let Some((p, depth)) = around.and_then(|p| Some((p, p.style.box_style.perspective()?))) {
                m = mul4(&m, &perspective_matrix(depth, perspective_origin(p)));
            }
            let sticky = tree.sticky_offset(i);
            if sticky != Point::ZERO { m = mul4(&m, &shift(sticky)); }
            if let Some(t) = node_transform_4x4(n) { m = mul4(&m, &t); }
            fixed |= tree.is_viewport_fixed(i);
            maps.push((m, fixed));
        }
        let page = back(tree.viewport_scroll);
        maps.iter().map(|(m, fixed)| homography(&if *fixed { *m } else { mul4(&page, m) })).collect()
    }

    fn gradient_alpha(fill: &GradientFill) -> f32 {
        fill.stops.iter().map(|s| f32::from(s.color.a) / 255.0).fold(1.0, f32::min)
    }

    /// A 3D scene: the scopes around it, and the stretches of the list that paint its planes. The
    /// stretch of a plane ends where a plane in it opens, and a new one starts after that.
    struct Scene {
        pen: Pen,
        /// How near the middle of the plane is, and the steps.
        stretches: Vec<(f64, Range<u32>)>,
        /// The planes that are open, and where the stretch of the innermost starts.
        open: Vec<f64>,
        from: u32,
    }

    impl Scene {
        fn turn(&mut self, at: u32) {
            if let Some(&depth) = self.open.last().filter(|_| self.from < at) { self.stretches.push((depth, self.from..at)); }
            self.from = at;
        }

        /// Puts the stretches in the order of their depth, as they are drawn.
        fn sort(mut self, moves: &mut Vec<(u32, u32, i64)>) {
            let Some(mut at) = self.stretches.iter().map(|(_, s)| s.start).min() else { return };
            self.stretches.sort_by(|a, b| a.0.total_cmp(&b.0));
            for (_, s) in self.stretches {
                moves.push((s.start, s.end, i64::from(at) - i64::from(s.start)));
                at += s.end - s.start;
            }
        }
    }

    fn walk<'l>(painted: &'l WindowedDisplayList, pages: &[Page<'_>], faces: &HashSet<(usize, Key)>, opaque: &dyn Fn(ImageHandle) -> bool) -> Walk<'l> {
        let list = &painted.list;
        let viewport = Rect::new(0.0, 0.0, list.viewport.width, list.viewport.height);
        let mut w = Walk { spaces: vec![Space { parent: 0, depth: 0, up: SAME, port: viewport, reach: viewport, root: SAME }],
            inks: Vec::new(), fills: vec![Vec::new()], painted: 0, order: 0, moves: Vec::new() };
        let mut pen = Pen { space: 0, to: SAME, clip: None, alpha: 1.0, solid: true, origin: Point::ZERO, page: 0 };
        let (mut open, mut scenes): (Vec<Pen>, Vec<Scene>) = (Vec::new(), Vec::new());
        let mut fixed = painted.fixed_transform_indices.iter().copied().peekable();
        for (i, item) in list.items.iter().enumerate() {
            w.order = i as u32;
            let is_fixed = fixed.next_if_eq(&i).is_some();
            use DisplayItem as D;
            if matches!(item, D::PushClip { .. } | D::PushClipShape(_) | D::PushSvgClipPath(_) | D::PushFilter(_) | D::PushSvgFilter(_)
                | D::PushOpacity(_) | D::PushMask { .. } | D::PushSvgMask(_) | D::PushGroup { .. } | D::PushTransform(_)
                | D::PushTransform3D(_) | D::PushScene3D | D::BeginPlane3D(_) | D::PushScroll { .. })
            { open.push(pen.clone()); }
            match item {
                D::PushClip { rect, .. } => pen.clip_to(*rect),
                D::PushClipShape(shape) => {
                    let (r, filled) = match &**shape {
                        ClipShape::Ellipse { center, radii } => (Rect::new(center.x - radii.width, center.y - radii.height,
                            radii.width * 2.0, radii.height * 2.0), 0.785),
                        ClipShape::Polygon { points, .. } => {
                            let (mut lo, mut hi) = (Point::new(f32::INFINITY, f32::INFINITY), Point::new(f32::NEG_INFINITY, f32::NEG_INFINITY));
                            let mut twice = 0.0;
                            for (p, q) in points.iter().zip(points.iter().cycle().skip(1)) {
                                (lo, hi) = (Point::new(lo.x.min(p.x), lo.y.min(p.y)), Point::new(hi.x.max(p.x), hi.y.max(p.y)));
                                twice += p.x * q.y - q.x * p.y;
                            }
                            let r = if points.is_empty() { Rect::ZERO } else { Rect::new(lo.x, lo.y, hi.x - lo.x, hi.y - lo.y) };
                            (r, (twice * 0.5).abs() / (r.width * r.height).max(f32::MIN_POSITIVE))
                        }
                    };
                    pen.clip_to(r);
                    pen.solid &= filled >= 0.5;
                }
                D::PushFilter(f) => for op in &f.ops {
                    if let FilterOp::ColorMatrix(m) = op {
                        pen.alpha *= (m[15].max(0.0) + m[16].max(0.0) + m[17].max(0.0) + m[18] + m[19]).clamp(0.0, 1.0);
                    }
                },
                D::PushOpacity(o) => pen.alpha *= o,
                D::PushMask { bounds } => pen.clip_to(*bounds),
                D::PushSvgMask(m) => pen.clip_to(m.bounds),
                D::MaskSource { .. } => pen.solid = false,
                D::PushGroup { blend, .. } => pen.solid &= *blend == BlendMode::Normal,
                D::PushTransform(m) => {
                    if is_fixed && pen.space == 1 {
                        let up = w.spaces[1].up;
                        pen.clip = pen.clip.and_then(|c| map_rect(&up, c));
                        (pen.space, pen.to) = (0, then(&up, &pen.to));
                    }
                    pen.to = then(&pen.to, &affine(*m));
                    pen.origin = Point::new(m[4], m[5]);
                }
                D::PushTransform3D(t) => {
                    let m = t.matrix.map(f64::from);
                    if t.backface_hidden && shows_back(&m) { pen.alpha = 0.0; }
                    pen.to = then(&pen.to, &homography(&m));
                }
                D::PushScene3D => scenes.push(Scene { pen: pen.clone(), stretches: Vec::new(), open: Vec::new(), from: w.order }),
                D::BeginPlane3D(p) => {
                    let m = p.matrix.map(f64::from);
                    // Every plane is placed and shown in its scene, also one opened inside another.
                    if let Some(scene) = scenes.last() { pen = scene.pen.clone(); }
                    if p.backface_hidden && shows_back(&m) { pen.alpha = 0.0; }
                    pen.to = then(&pen.to, &homography(&m));
                    let (x, y) = (f64::from(p.bounds.x + p.bounds.width * 0.5), f64::from(p.bounds.y + p.bounds.height * 0.5));
                    let along = |r: usize| m[r] * x + m[4 + r] * y + m[12 + r];
                    if let Some(scene) = scenes.last_mut() {
                        scene.turn(w.order);
                        scene.open.push(along(2) / along(3).max(1e-6));
                    }
                }
                D::PushScroll { id, offset } => {
                    let (frame, low) = ((id.0 >> 32) as u32, id.0 as u32);
                    let reach = match pages.get(pen.page) {
                        // A box; on the page itself, one without an element has a number of its own.
                        Some(page) if low != 0 => page.scrollers.get(&low).filter(|_| pen.page != 0 || frame == 0).copied(),
                        Some(page) if frame == 0 => (pen.space == 0 && open.len() == 1).then_some(page.reach),
                        // The document of a frame. One in another frame is only known by its place.
                        page => {
                            let inner = page.and_then(|page| if pen.page == 0 { page.frames.get(&(frame - 1)).copied() }
                                else { page.placed.get(&key(pen.origin)).copied().flatten() });
                            pen.page = inner.unwrap_or(usize::MAX);
                            inner.map(|inner| pages[inner].reach)
                        }
                    };
                    match reach.filter(|_| w.spaces[pen.space].depth < MAX_SPACES_DEEP) {
                        Some(reach) => pen = w.open_space(&pen, *offset, reach),
                        // What its ports show now is all there is to see.
                        None => pen.to = then(&pen.to, &affine([1.0, 0.0, 0.0, 1.0, -offset.x, -offset.y])),
                    }
                }
                D::PopClip | D::PopFilter | D::PopOpacity | D::PopMask | D::PopGroup | D::PopTransform | D::PopTransform3D
                    | D::PopScroll => pen = open.pop().unwrap_or(pen),
                D::EndPlane3D => {
                    pen = open.pop().unwrap_or(pen);
                    if let Some(scene) = scenes.last_mut() {
                        scene.turn(w.order + 1);
                        scene.open.pop();
                    }
                }
                D::PopScene3D => {
                    pen = open.pop().unwrap_or(pen);
                    if let Some(scene) = scenes.pop() { scene.sort(&mut w.moves); }
                }
                D::FillRect { rect, color, radii } => {
                    w.fill(&pen, deflate(*rect, radius(*radii, *rect) * 0.293), f32::from(color.a) / 255.0);
                    if faces.contains(&(pen.page, key(Point::new(rect.x, rect.y)))) {
                        w.ink(&pen, *rect, "", f32::from(color.a) / 255.0);
                    }
                }
                D::FillGradient(g) if fills_tile(g.rect, g.tile, g.pitch) => {
                    w.fill(&pen, deflate(g.rect, radius(g.radii, g.rect) * 0.293), gradient_alpha(&g.fill));
                }
                D::FillImage(f) if matches!(f.picture, PictureRef::Image(h) if opaque(h)) && fills_tile(f.rect, f.tile, f.pitch) => {
                    w.fill(&pen, deflate(f.rect, radius(f.radii, f.rect) * 0.293), 1.0);
                }
                D::BoxShadow(s) if [s.spread, s.blur, s.offset.x, s.offset.y].iter().all(|v| v.is_finite()) => {
                    let moved = Rect::new(s.rect.x + s.offset.x, s.rect.y + s.offset.y, s.rect.width, s.rect.height);
                    let alpha = f32::from(s.color.a) / 255.0;
                    if s.inset { w.ring(&pen, s.rect, deflate(moved, s.spread - s.blur), alpha); }
                    else { w.ring(&pen, deflate(moved, s.blur - s.spread), s.rect, alpha); }
                }
                D::Border(b) => {
                    let (r, e) = (b.rect, b.widths);
                    for (side, strip) in [Rect::new(r.x, r.y, r.width, e.top), Rect::new(r.right() - e.right, r.y, e.right, r.height),
                        Rect::new(r.x, r.bottom() - e.bottom, r.width, e.bottom), Rect::new(r.x, r.y, e.left, r.height)].into_iter().enumerate()
                    {
                        if b.styles[side] == BorderStyle::Solid { w.fill(&pen, strip, f32::from(b.colors[side].a) / 255.0); }
                    }
                }
                // A run down the page comes in a transform that turns it; its own box is as wide as it is long.
                D::TextRun { .. } => if let Some(run) = list.text_run_of(item).filter(|r| !r.text.trim().is_empty()) {
                    let local = Rect::new(run.pos.x, run.pos.y, run.max_width, run.font.size_px * 1.15);
                    w.ink(&pen, local, run.text, f32::from(run.color.a) / 255.0);
                },
                D::DrawImage { rect, image } => {
                    w.ink(&pen, *rect, "", 1.0);
                    if opaque(*image) { w.fill(&pen, *rect, 1.0); }
                }
                D::DrawSvg { rect, .. } => w.ink(&pen, *rect, "", 1.0),
                D::DrawVideo { rect, .. } => w.fill(&pen, *rect, 1.0),
                D::FormControl(c) => {
                    if c.face && matches!(c.kind, FormControlKind::Button { .. } | FormControlKind::TextInput { .. } | FormControlKind::Select { .. }) {
                        w.fill(&pen, c.rect, 1.0);
                    }
                    if let Some(own) = OwnText::of(&c.kind) {
                        let mut inside = pen.clone();
                        inside.clip_to(c.rect);
                        w.ink(&inside, own.line(c.rect, c.font_size), own.text, if c.face { 1.0 } else { f32::from(c.ink.a) / 255.0 });
                    } else {
                        w.ink(&pen, c.rect, "", 1.0);
                    }
                }
                _ => {}
            }
        }
        w
    }

    /// What became of one run.
    #[derive(Clone, Copy)]
    struct Seen { mask: u8, span: (f32, f32), now: bool }

    impl Seen {
        fn much(self) -> f32 { self.mask.count_ones() as f32 * (self.span.1 - self.span.0) }
        fn all(self) -> bool { self.mask == 0xff && self.span.0 <= 0.02 && self.span.1 >= 0.98 }

        /// Whether it shows from its start up to `end`, a part of its length, but for a sliver at either.
        fn shows_to(self, end: f32) -> bool {
            const SLIVER: f32 = 0.06;
            let (from, to) = self.span;
            from <= SLIVER && to >= end - SLIVER
                && (0..SAMPLES).all(|i| self.mask >> i & 1 == 1 || from + (to - from) * i as f32 / SAMPLES as f32 >= end)
        }
    }

    /// The text a control draws by itself, in one line down the middle of its box.
    struct OwnText<'t> {
        text: &'t str,
        /// Whether it is centred, and so may be anywhere along the box. Else it starts where the box does.
        centred: bool,
    }

    impl<'t> OwnText<'t> {
        fn of(kind: &'t FormControlKind) -> Option<Self> {
            let (text, centred) = match kind {
                FormControlKind::Button { label, .. } => (label, true),
                FormControlKind::TextInput { value, placeholder, .. } => (if value.is_empty() { placeholder } else { value }, false),
                FormControlKind::Select { selected_label } => (selected_label, false),
                _ => return None,
            };
            (!text.trim().is_empty()).then_some(Self { text, centred })
        }

        /// Of a box that is painted.
        fn in_box(n: &'t PaintNode) -> Option<Self> {
            let PaintContent::Form(kind) = &n.content else { return None };
            Self::of(kind).filter(|_| n.style.inherited.visibility == Visibility::Visible)
        }

        /// Where it may be in `rect`. A character is seldom wider than the font is high, and mostly half that.
        fn line(&self, rect: Rect, font_size: f32) -> Rect {
            let height = font_size * 1.15;
            let width = if self.centred { rect.width } else { rect.width.min(font_size * (self.text.chars().count() + 1) as f32) };
            Rect::new(rect.x, rect.y + (rect.height - height) * 0.5, width, height)
        }

        /// The names that place may have in the list: that of the control, or of the run a bare field is.
        fn places(&self, n: &PaintNode) -> [Point; 2] {
            let (size, area) = (n.style.inherited.font_size, n.content_rect());
            let line = self.line(n.border_box, size);
            [Point::new(line.x, line.y), Point::new(area.x, area.y + (area.height - size) * 0.5)]
        }

        /// A label has to show whole. A field's line is longer than its text, which is in its first half.
        fn shows(&self, seen: Seen) -> bool { seen.shows_to(if self.centred { 1.0 } else { 0.5 }) }
    }

    /// What was painted of one text at one place on the page, for the boxes that may have put it there.
    struct Pile { inks: u32, boxes: u32, most: Seen, least: Seen }

    /// The inks of one text at one place in a document, and the boxes that have that there.
    struct Group {
        boxes: u32,
        piles: u32,
        /// The first of the piles.
        first: usize,
        /// Whether an ink is here by what its transform adds to its place.
        moved: bool,
    }

    /// Places this near to each other on the page are the same, in pixels.
    const CELL: f32 = 2.0;
    type Cell = Option<(i64, i64)>;

    fn cell(p: Point) -> (i64, i64) { ((p.x / CELL).floor() as i64, (p.y / CELL).floor() as i64) }

    /// Finds what became of the runs and pictures layout has in the inks of the list.
    #[derive(Default)]
    struct Drawn<'l> {
        by_key: HashMap<(usize, Key, &'l str), usize>,
        groups: Vec<Group>,
        by_cell: HashMap<(usize, Cell), usize>,
        piles: Vec<Pile>,
    }

    impl<'l> Drawn<'l> {
        fn of(inks: &[Ink<'l>]) -> Self {
            let mut out = Self::default();
            for ink in inks {
                let this = Seen { mask: ink.mask, span: ink.span, now: ink.now };
                let keys = if ink.keys[0] == ink.keys[1] { &ink.keys[..1] } else { &ink.keys[..] };
                for (i, &key) in keys.iter().enumerate() {
                    let group = *out.by_key.entry((ink.page, key, ink.text)).or_insert_with(|| {
                        out.groups.push(Group { boxes: 0, piles: 0, first: out.piles.len(), moved: false });
                        out.groups.len() - 1
                    });
                    out.groups[group].moved |= i == 1;
                    let pile = *out.by_cell.entry((group, ink.place.map(cell))).or_insert_with(|| {
                        out.piles.push(Pile { inks: 0, boxes: 0, most: this, least: this });
                        out.groups[group].piles += 1;
                        out.piles.len() - 1
                    });
                    let pile = &mut out.piles[pile];
                    pile.inks += 1;
                    if this.much() > pile.most.much() { pile.most = this; }
                    if this.much() < pile.least.much() { pile.least = this; }
                    // A cover and a named face can have the same origin. The
                    // cover's visible ink is no evidence for the face below it.
                    if ink.text.is_empty() { pile.most = pile.least; }
                }
            }
            out
        }

        /// The pile in `group` of a box that is at `place` on the page.
        fn near(&self, group: usize, place: Option<Point>) -> Option<usize> {
            let Some(p) = place else { return self.by_cell.get(&(group, None)).copied() };
            // Its own cell, or the next one when it lies on the edge of that.
            [(0.0, 0.0), (-0.5, -0.5), (0.5, -0.5), (-0.5, 0.5), (0.5, 0.5)].into_iter()
                .find_map(|(dx, dy)| self.by_cell.get(&(group, Some(cell(Point::new(p.x + dx, p.y + dy))))).copied())
        }

        /// What became of each picture, control's text and run of the pages, in their order.
        fn claim(&mut self, pages: &[Page<'_>], dom: &Dom) -> Vec<Option<Seen>> {
            struct Claim { run: usize, group: usize, page: usize, node: usize, at: Point, in_line: bool }
            let (mut claims, mut runs): (Vec<Claim>, usize) = (Vec::new(), 0);
            for (page, p) in pages.iter().enumerate() {
                for (node, n) in p.tree.nodes.iter().enumerate() {
                    let mut claim = |run: usize, at: Point, text: &str, in_line: bool| {
                        let Some(&group) = self.by_key.get(&(page, key(at), text)) else { return };
                        self.groups[group].boxes += 1;
                        claims.push(Claim { run, group, page, node, at, in_line });
                    };
                    if is_picture(n) {
                        let at = n.content_rect();
                        claim(runs, Point::new(at.x, at.y), "", false);
                        runs += 1;
                    }
                    if let Some(own) = OwnText::in_box(n) {
                        for at in own.places(n) { claim(runs, at, own.text, false); }
                        runs += 1;
                    } else if matches!(n.content, PaintContent::Form(_)) || named_face(dom, n) {
                        claim(runs, Point::new(n.border_box.x, n.border_box.y), "", false);
                        runs += 1;
                    }
                    for t in n.lines.iter().flat_map(|l| &l.items).filter_map(run_of) {
                        let text = t.shaping_text.as_deref().unwrap_or(&t.text);
                        if !text.is_empty() && p.tree.nodes[t.owner].style.inherited.visibility == Visibility::Visible {
                            for at in places(p.tree, t) { claim(runs, at, text, true); }
                        }
                        runs += 1;
                    }
                }
            }
            let mut piles = vec![None; runs];
            for c in claims {
                if piles[c.run].is_some() { continue; }
                let group = &self.groups[c.group];
                let pile = if group.boxes == 1 && group.piles == 1 && !group.moved { Some(group.first) }
                    else { self.near(c.group, pages[c.page].place(c.node, c.at, c.in_line)) };
                if let Some(pile) = pile { self.piles[pile].boxes += 1; }
                piles[c.run] = pile;
            }
            piles.into_iter().map(|pile| match &self.piles[pile?] {
                Pile { boxes: 1, most, .. } => Some(*most),
                Pile { boxes, inks, least, .. } => (boxes <= inks).then_some(*least),
            }).collect()
        }
    }

    fn is_picture(n: &PaintNode) -> bool { matches!(n.content, PaintContent::Image(_) | PaintContent::Svg(_)) }

    fn named_face(dom: &Dom, n: &PaintNode) -> bool {
        matches!(n.content, PaintContent::Box | PaintContent::Inline) && n.style.box_style.paint.background_color.a > 0
            && n.id.filter(|id| id.0 < PSEUDO_ID_BASE).and_then(|id| NonZeroU32::new(id.0)).map(NodeId)
                .and_then(|id| dom.element_data(id)).is_some_and(|e| e.attr("aria-label").or_else(|| e.attr("title")).is_some())
    }

    /// The run of text in `item`, unless it is blank.
    fn run_of(item: &LineItem) -> Option<&TextFragment> {
        match item {
            LineItem::Text(t) if !t.text.trim().is_empty() => Some(t),
            _ => None,
        }
    }

    /// Where the list may have put the run of `t`, as it names the place of an ink.
    fn places(tree: &PaintableTree, t: &TextFragment) -> impl Iterator<Item = Point> {
        let (r, a) = (t.rect, t.natural_horizontal_advance);
        let squeeze = if t.combined && a > 0.0 { (tree.fragment_font(t).size_px / a).min(1.0) } else { 1.0 };
        let at = match t.projected_mode {
            None | Some(WritingMode::HorizontalTb) if t.shaping_advance > 0.0 => [Some((r.x + t.shaping_offset, r.y)), None, None],
            None | Some(WritingMode::HorizontalTb) => [Some((r.x, r.y)), None, None],
            // Set upright in the cell, or turned about one of its corners.
            Some(_) => [Some((r.x + (r.width - a * squeeze) * 0.5, r.y + (r.height - r.width) * 0.5)), Some((r.x + r.width, r.y)), Some((r.x, r.y + r.height))],
        };
        at.into_iter().flatten().map(|(x, y)| Point::new(x, y))
    }

    /// How a piece of a line runs.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Way { Left, Right, Number, Neutral }

    /// Arabic digits and the signs that go with them run to the right, as all numbers do.
    fn reads_rtl(c: char) -> bool {
        matches!(c as u32, 0x590..=0x8FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFC | 0x1_0800..=0x1_0FFF | 0x1_E800..=0x1_EFFF)
            && !matches!(c as u32, 0x600..=0x605 | 0x660..=0x669 | 0x66B | 0x66C | 0x6DD | 0x6F0..=0x6F9)
    }

    fn way(text: &str) -> Way {
        if text.chars().any(reads_rtl) { Way::Left }
        else if text.chars().any(char::is_alphabetic) { Way::Right }
        else if text.chars().any(char::is_numeric) { Way::Number }
        else { Way::Neutral }
    }

    /// Characters that lines to the left show as their partner.
    const PAIRS: &str = "()[]{}<>«»‹›≤≥≪≫⟨⟩「」『』【】〈〉《》";

    /// The part of `t`'s text that `seen` shows, in reading order. Layout keeps a run in the order
    /// it is drawn in, and every run is of one direction: one to the left has its clusters reversed
    /// and its brackets turned, and numbers and Latin in such a line are runs of their own.
    fn cut(t: &TextFragment, seen: Seen) -> String {
        let chars: Vec<char> = t.text.chars().collect();
        let shows: String = if seen.all() { t.text.clone() } else {
            let at = |i: usize| {
                let f = seen.span.0 + (seen.span.1 - seen.span.0) * i as f32 / SAMPLES as f32;
                ((f * chars.len() as f32).round() as usize).min(chars.len())
            };
            (0..SAMPLES).filter(|i| seen.mask >> i & 1 == 1).flat_map(|i| &chars[at(i)..at(i + 1)]).collect()
        };
        if way(&t.text) != Way::Left { return shows; }
        let partner = |c: char| PAIRS.chars().position(|p| p == c).and_then(|i| PAIRS.chars().nth(i ^ 1)).unwrap_or(c);
        let mut clusters: Vec<Range<usize>> = Vec::new();
        for unit in graphemes(&shows) {
            let at = clusters.last().map_or(0, |c| c.end);
            match clusters.last_mut() {
                // A mark stays with its letter.
                Some(last) if unit.starts_with(TextFragment::joins_transparently) => last.end += unit.len(),
                _ => clusters.push(at..at + unit.len()),
            }
        }
        clusters.into_iter().rev().flat_map(|c| shows[c].chars()).map(partner).collect()
    }

    /// Puts the pieces of one line, which come from left to right, in the order they are read in
    /// (UAX #9 L2, from the levels their directions give them in a line that runs to the left or not).
    fn in_reading_order<T>(line: &mut [(Way, T)], to_left: bool) {
        if !to_left && line.iter().all(|(way, _)| *way != Way::Left) { return; }
        // Whether the nearest piece with a direction, on one side and then on the other, runs to the left.
        let mut beside = vec![(to_left, to_left); line.len()];
        let mut near = to_left;
        for (side, (way, _)) in beside.iter_mut().zip(line.iter()) {
            side.0 = near;
            if matches!(way, Way::Left | Way::Right) { near = *way == Way::Left; }
        }
        near = to_left;
        for (side, (way, _)) in beside.iter_mut().zip(line.iter()).rev() {
            side.1 = near;
            if matches!(way, Way::Left | Way::Right) { near = *way == Way::Left; }
        }
        let mut levels: Vec<u8> = line.iter().zip(&beside).map(|((way, _), side)| match (way, side) {
            (Way::Left, _) => 1,
            (Way::Right, _) => if to_left { 2 } else { 0 },
            (Way::Number, _) if to_left => 2,
            (Way::Number, side) => if *side == (true, true) { 2 } else { 0 },
            (Way::Neutral, (a, b)) if a == b => if *a { 1 } else if to_left { 2 } else { 0 },
            (Way::Neutral, _) => u8::from(to_left),
        }).collect();
        for level in [1, 2] {
            let mut i = 0;
            while i < line.len() {
                let end = i + levels[i..].iter().take_while(|l| **l >= level).count();
                line[i..end].reverse();
                levels[i..end].reverse();
                i = end + 1;
            }
        }
    }

    fn letters(s: &str) -> usize { s.chars().filter(|c| !c.is_whitespace() && !is_stripped_spoof_or_control(*c)).count() }

    /// Looks at the page as it is painted now. `opaque` says whether a picture hides what is under it.
    pub(crate) fn look(dom: &Dom, tree: &PaintableTree, index: &PaintIndex, opaque: &dyn Fn(ImageHandle) -> bool) -> Shown {
        let mut scratch = WindowPaintScratch::default();
        // Keeps what inner scroll containers have outside their ports in the list too.
        scratch.set_compositor_layers(true);
        let painted = build_display_list_windowed_with_scratch(tree, index, tree.viewport, Size::new(FAR, FAR), &mut scratch);
        let pages = pages(tree);
        let mut out = Shown { frames: pages.iter().filter_map(|p| p.frame).collect(), ..Shown::default() };
        let faces = pages.iter().enumerate().flat_map(|(i, p)| p.tree.nodes.iter().filter(|n| named_face(dom, n))
            .map(move |n| (i, key(Point::new(n.border_box.x, n.border_box.y))))).collect();
        let mut walked = walk(&painted, &pages, &faces, opaque);
        walked.reorder(painted.list.items.len(), &mut out.work);
        walked.resolve(&mut out.work);
        let mut drawn = Drawn::of(&walked.inks).claim(&pages, dom).into_iter();

        #[derive(Default)]
        struct Text { letters: usize, shows: String, cut: bool, line: Option<(usize, usize, usize)> }
        let mut texts: HashMap<NodeId, Text> = HashMap::new();
        let mut pieces: Vec<(Way, (NodeId, String))> = Vec::new();
        for (page_no, Page { tree, .. }) in pages.iter().enumerate() {
            let mut fixed = vec![false; tree.nodes.len()];
            for (i, n) in tree.nodes.iter().enumerate() {
                let element = n.id.filter(|id| id.0 < PSEUDO_ID_BASE).and_then(|id| NonZeroU32::new(id.0)).map(NodeId);
                let held = |p: usize| p < i && fixed[p] && !scrolls(tree.nodes[p].style.box_style.overflow_x)
                    && !scrolls(tree.nodes[p].style.box_style.overflow_y);
                fixed[i] = i != 0 && (tree.is_viewport_fixed(i) || n.parent.is_some_and(held));
                if is_picture(n) {
                    let (at, seen) = (n.content_rect(), drawn.next().flatten());
                    if at.width < 1.0 || at.height < 1.0 || seen.is_some_and(|s| s.mask == 0) { out.hidden_pictures.extend(element); }
                }
                if let Some(own) = OwnText::in_box(n) {
                    let shows = drawn.next().flatten().is_some_and(|s| (s.now || !fixed[i]) && own.shows(s));
                    if let Some(element) = element { out.text.insert(element, (!shows).then(String::new)); }
                } else if matches!(n.content, PaintContent::Form(_)) {
                    if drawn.next().flatten().is_some_and(|s| s.mask == 0 || !s.now && fixed[i]) {
                        out.hidden_controls.extend(element);
                    }
                } else if named_face(dom, n) {
                    if drawn.next().flatten().is_some_and(|s| s.mask != 0 && (s.now || !fixed[i])) {
                        out.visible_faces.extend(element);
                    }
                }
                let is_a = |tag: &str| element.and_then(|e| dom.element_data(e)).is_some_and(|e| e.is_html(tag));
                for (l, line) in n.lines.iter().enumerate() {
                    let mut last: Option<Seen> = None;
                    for item in &line.items {
                        let LineItem::Text(t) = item else { continue };
                        let node = match t.node {
                            Some(id) if id.0 < PSEUDO_ID_BASE => NonZeroU32::new(id.0).map(NodeId),
                            // The text of a control that is laid out instead of drawn by it.
                            Some(_) => element.filter(|_| is_a("textarea") || is_a("option")),
                            None => element.filter(|_| is_a("button") || is_a("select")),
                        };
                        if run_of(item).is_none() {
                            if let Some(node) = node { pieces.push((Way::Neutral, (node, " ".into()))); }
                            continue;
                        }
                        // A run that shares a neighbour's glyph, or whose place the painter moved, shows with it.
                        let this = drawn.next().flatten().or_else(|| {
                            last.filter(|_| t.trimmed || t.shaping_advance > 0.0 || t.shaping_text.as_deref() == Some(""))
                        }).filter(|s| s.now || !fixed[i]);
                        last = this;
                        let Some(node) = node else { continue };
                        let text = texts.entry(node).or_default();
                        text.letters += letters(&t.text);
                        text.cut |= !this.is_some_and(Seen::all);
                        if let Some(this) = this { pieces.push((way(&t.text), (node, cut(t, this)))); }
                    }
                    in_reading_order(&mut pieces, n.style.inherited.direction == Direction::Rtl);
                    for (_, (node, piece)) in pieces.drain(..) {
                        let text = texts.entry(node).or_default();
                        let line = text.line.replace((page_no, i, l));
                        if line.is_some() && line != text.line { text.shows.push(' '); }
                        text.shows.push_str(&piece);
                    }
                }
            }
        }
        out.text.extend(texts.into_iter().map(|(node, t)| {
            let whole = match dom.node(node).map(|n| &n.data) {
                // Layout drops what an ellipsis or a line clamp stands for.
                Some(NodeData::Text(all)) => !t.cut && t.letters + 2 >= letters(all),
                _ => !t.cut,
            };
            (node, (!whole).then_some(t.shows))
        }));
        out
    }
}
