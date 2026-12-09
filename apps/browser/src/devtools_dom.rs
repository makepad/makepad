#![forbid(unsafe_code)]

use crate::{devtools_styles::StylesPane, tabs::TabId, WebView};
use makepad_web_runtime::{DevToolsDomNode, DevToolsDomSnapshot};
use makepad_widgets::*;
use std::collections::{HashMap, HashSet};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    let Row = set_type_default() do #(DomTreeRow::register_widget(vm)){
        width: Fill height: 22
        draw_text +: {text_style: theme.font_code{font_size: 9.5} color: mod.browser_theme.tab_text}
        tag_color: mod.browser_theme.dt_tag attr_color: mod.browser_theme.dt_attr
        value_color: mod.browser_theme.dt_value selected_color: mod.browser_theme.dt_row_selected
        hover_color: mod.browser_theme.dt_row_hover accent_color: mod.browser_theme.dt_accent
        punct_color: mod.browser_theme.dt_punct guide_color: mod.browser_theme.dt_indent_guide
        badge_color: mod.browser_theme.dt_badge_bg
        badge +: {
            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, self.rect_size.y * 0.25)
                return sdf.fill(self.color)
            }
        }
    }
    mod.widgets.ElementsPane = set_type_default() do #(ElementsPane::register_widget(vm)){
        width: Fill height: Fill flow: Right
        View{width: Fill height: Fill flow: Down
            DtBar{elements_find := DtField{empty_text: "Find tag, #id, .class or text"}}
            tree := PortalList{width: Fill height: Fill flow: Down Row := Row{}}
        }
        // Between the tree and the styles: vertical beside, horizontal stacked.
        pane_split := SolidView{width: 1 height: Fill draw_bg +: {color: mod.browser_theme.dt_hairline}}
        style_details := DtStyles{}
    }
}

#[derive(Clone, Debug, Default)]
enum TreeAction {
    #[default]
    None,
    Toggle(u32),
    Select(u32),
    Hover(Option<u32>),
}

#[derive(Script, ScriptHook, Widget)]
struct DomTreeRow {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[rust]
    area: Area,
    #[live]
    draw_text: DrawText,
    #[live]
    ink: DrawColor,
    #[live]
    tag_color: Vec4f,
    #[live]
    attr_color: Vec4f,
    #[live]
    value_color: Vec4f,
    #[live]
    selected_color: Vec4f,
    #[live]
    hover_color: Vec4f,
    #[live]
    accent_color: Vec4f,
    #[live]
    punct_color: Vec4f,
    #[live]
    guide_color: Vec4f,
    #[live]
    badge_color: Vec4f,
    #[live]
    badge: DrawColor,
    #[rust]
    hovered: bool,
    #[rust]
    node: Option<DevToolsDomNode>,
    #[rust]
    selected: bool,
    #[rust]
    collapsed: bool,
}

impl Widget for DomTreeRow {
    fn semantics(&self, _: &Cx, node: &mut a11y_tree::Node) {
        if let Some(n) = &self.node {
            node.role = a11y_tree::Role::TreeItem;
            makepad_platform::a11y::set_string(&mut node.name, &format_dom_row(n));
            node.actions = a11y_tree::Actions::PRESS;
            node.states.set(a11y_tree::States::SELECTED, self.selected);
            node.states.set(a11y_tree::States::EXPANDED, n.child_count > 0 && !self.collapsed);
            node.states.set(a11y_tree::States::COLLAPSED, n.child_count > 0 && self.collapsed);
        }
    }
    fn handle_action(
        &mut self,
        cx: &mut Cx,
        action: &a11y_tree::ActionRequest,
        _: &mut Scope,
    ) -> a11y_tree::ActionResult {
        if action.action == a11y_tree::Actions::PRESS {
            if let Some(n) = &self.node {
                cx.widget_action(self.uid, TreeAction::Select(n.node_id));
                return a11y_tree::ActionResult::Handled;
            }
        }
        a11y_tree::ActionResult::Unhandled
    }
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _: &mut Scope) {
        let Some(n) = &self.node else { return };
        let (id, parent, toggle_x) = (n.node_id, n.child_count > 0, indent(n) + 18.);
        let action = match event.hits(cx, self.area) {
            Hit::FingerUp(e) if e.is_over && e.device.is_primary_hit() => {
                if parent && e.abs.x - e.rect.pos.x < toggle_x {
                    TreeAction::Toggle(id)
                } else {
                    TreeAction::Select(id)
                }
            }
            Hit::FingerHoverIn(_) => {
                self.hovered = true;
                self.redraw(cx);
                TreeAction::Hover(Some(id))
            }
            Hit::FingerHoverOut(_) => {
                self.hovered = false;
                self.redraw(cx);
                TreeAction::Hover(None)
            }
            _ => return,
        };
        cx.widget_action(self.uid, action);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _: &mut Scope, walk: Walk) -> DrawStep {
        let Some(n) = &self.node else { return DrawStep::done() };
        let r = cx.walk_turtle_with_area(&mut self.area, walk);
        // Quads first, so the text calls stay above them.
        if self.selected || self.hovered {
            self.ink.color = if self.selected { self.selected_color } else { self.hover_color };
            self.ink.draw_abs(cx, r);
        }
        self.ink.color = self.guide_color;
        for depth in 0..n.depth {
            let x = r.pos.x + 7. + f64::from(depth) * 12.;
            self.ink.draw_abs(cx, Rect { pos: dvec2(x, r.pos.y), size: dvec2(1., r.size.y) });
        }
        if self.selected {
            self.ink.color = self.accent_color;
            self.ink.draw_abs(cx, Rect { pos: r.pos, size: dvec2(2., r.size.y) });
        }
        let plain = self.draw_text.color;
        cx.begin_turtle(
            Walk::abs_rect(r),
            Layout {
                flow: Flow::right(),
                clip_x: true,
                clip_y: true,
                align: Align { x: 0., y: 0.5 },
                padding: Inset { left: indent(n), ..Default::default() },
                ..Default::default()
            },
        );
        let mut span = |color, text: &str| {
            self.draw_text.color = color;
            self.draw_text.draw_walk_with_wrap(cx, Walk::fit(), Align::default(), false, text);
        };
        span(
            self.punct_color,
            if n.child_count == 0 {
                "  "
            } else if self.collapsed {
                "▸ "
            } else {
                "▾ "
            },
        );
        span(self.punct_color, "<");
        span(self.tag_color, &n.tag);
        for (k, v) in &n.attrs {
            span(self.attr_color, &format!(" {k}"));
            span(self.punct_color, "=");
            span(self.value_color, &format!("\"{v}\""));
        }
        span(self.punct_color, ">");
        span(plain, &n.text_preview);
        if self.selected {
            span(self.punct_color, "  == ");
            // The `$0` handle as a rounded pill, drawn before its label.
            let size = self.draw_text.layout(cx, 0., 0., None, false, Align::default(), "$0").size_in_lpxs;
            let height = f64::from(size.height) + 2.;
            let rect = cx.walk_turtle(Walk::fixed(f64::from(size.width) + 10., height));
            self.badge.color = self.badge_color;
            self.badge.draw_abs(cx, rect);
            self.draw_text.color = self.attr_color;
            self.draw_text.draw_abs(cx, rect.pos + dvec2(5., 1.), "$0");
        }
        self.draw_text.color = plain;
        cx.end_turtle();
        DrawStep::done()
    }
}

fn indent(n: &DevToolsDomNode) -> f64 {
    4. + f64::from(n.depth) * 12.
}

#[derive(Default)]
struct Tree {
    snapshot: DevToolsDomSnapshot,
    indices: HashMap<u32, usize>,
    collapsed: HashSet<u32>,
    rows: Vec<usize>,
    query: String,
    selected: Option<u32>,
}

impl Tree {
    fn update(&mut self, snapshot: DevToolsDomSnapshot, new_doc: bool) {
        if new_doc {
            self.indices.clear();
            self.collapsed.clear();
            self.selected = None;
        }
        for n in &snapshot.nodes {
            if n.depth >= 2
                && matches!(n.tag.as_str(), "head" | "script" | "style" | "svg")
                && !self.indices.contains_key(&n.node_id)
            {
                self.collapsed.insert(n.node_id);
            }
        }
        self.indices = snapshot.nodes.iter().enumerate().map(|(i, n)| (n.node_id, i)).collect();
        self.collapsed.retain(|id| self.indices.contains_key(id));
        self.selected = self
            .selected
            .filter(|n| self.indices.contains_key(n))
            .or_else(|| snapshot.nodes.first().map(|n| n.node_id));
        self.snapshot = snapshot;
        self.rebuild();
    }
    fn rebuild(&mut self) {
        let mut hidden_below = None;
        self.rows.clear();
        for (i, n) in self.snapshot.nodes.iter().enumerate() {
            if !self.query.is_empty() {
                let matches = format_dom_row(n).to_lowercase().contains(&self.query)
                    || n.attrs.iter().any(|(k, v)| format!("{k}=\"{v}\"").to_lowercase().contains(&self.query));
                if matches {
                    self.rows.push(i);
                }
                continue;
            }
            if hidden_below.is_some_and(|depth| n.depth > depth) {
                continue;
            }
            self.rows.push(i);
            hidden_below = self.collapsed.contains(&n.node_id).then_some(n.depth);
        }
    }
    fn select(&mut self, id: u32) -> Option<usize> {
        let &i = self.indices.get(&id)?;
        let mut parent = self.snapshot.nodes[i].parent_id;
        while let Some(p) = parent.and_then(|p| self.indices.get(&p)) {
            let n = &self.snapshot.nodes[*p];
            self.collapsed.remove(&n.node_id);
            parent = n.parent_id;
        }
        self.selected = Some(id);
        self.rebuild();
        self.rows.iter().position(|&r| r == i)
    }
    fn find(&mut self, query: &str, advance: bool) -> Option<u32> {
        self.query = query.trim().to_lowercase();
        self.rebuild();
        let current = self.rows.iter().position(|&i| Some(self.snapshot.nodes[i].node_id) == self.selected);
        let index = if advance && !self.rows.is_empty() { current.map_or(0, |i| (i + 1) % self.rows.len()) } else { 0 };
        self.rows.get(index).map(|&i| self.snapshot.nodes[i].node_id)
    }
}

#[derive(Script, ScriptHook, Widget)]
pub struct ElementsPane {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,
    #[rust]
    tree: Tree,
    #[rust]
    tab: Option<TabId>,
    #[rust]
    loading: bool,
    #[rust]
    detail_revision: Option<(u32, u64)>,
}

impl ElementsPane {
    #[cfg(test)]
    pub(crate) fn selected_node(&self) -> Option<u32> {
        self.tree.selected
    }
    pub fn refresh(&mut self, cx: &mut Cx, id: TabId, page: &mut WebView, frame: u64) -> Option<usize> {
        let version = page.devtools_dom_snapshot(0)?;
        let loading = page.tabs.active()?.loading;
        let new_doc = self.tab != Some(id) || version.doc_id != self.tree.snapshot.doc_id;
        if new_doc || self.loading != loading || version.dom_generation != self.tree.snapshot.dom_generation {
            self.tab = Some(id);
            self.loading = loading;
            let limit = if new_doc { 2000 } else { 2000.max(self.tree.snapshot.nodes.len()) };
            self.tree.update(page.devtools_dom_snapshot(limit)?, new_doc);
            if new_doc {
                page.highlight(cx, None);
                self.view.portal_list(cx, ids!(tree)).set_first_id_and_scroll(0, 0.);
            }
            self.detail_revision = None;
            self.redraw(cx);
        }
        let revision = self.tree.selected.map(|n| (n, frame));
        if self.detail_revision != revision || new_doc {
            self.detail_revision = revision;
            page.devtools_set_inspected_node(self.tree.selected);
            if let Some(mut style) = self.view.widget(cx, ids!(style_details)).borrow_mut::<StylesPane>() {
                style.refresh(cx, page, self.tree.selected.map(|n| (id, version.doc_id, n)));
            }
        }
        Some(self.tree.snapshot.nodes.len())
    }
    fn reveal(&mut self, cx: &mut Cx, id: u32) {
        if let Some(i) = self.tree.select(id) {
            self.view.portal_list(cx, ids!(tree)).set_first_id_and_scroll(i.saturating_sub(4), 0.);
            self.redraw(cx);
        }
    }
    pub fn select_node(&mut self, cx: &mut Cx, page: &WebView, id: u32) {
        if !self.tree.indices.contains_key(&id) && self.tree.snapshot.nodes.len() >= 2000 {
            if let Some(snapshot) = page.devtools_dom_snapshot(usize::MAX) {
                self.tree.update(snapshot, false);
            }
        }
        self.tree.query.clear();
        self.view.text_input(cx, ids!(elements_find)).set_text(cx, "");
        self.reveal(cx, id);
    }
    pub fn actions(&mut self, cx: &mut Cx, actions: &Actions, page: &mut WebView) {
        let search = self.view.text_input(cx, ids!(elements_find));
        let next = search.returned(actions).is_some();
        if next || search.changed(actions).is_some() {
            if let Some(id) = self.tree.find(&search.text(), next) {
                self.reveal(cx, id);
            }
            self.redraw(cx);
        }
        for action in actions.iter().filter_map(|a| a.as_widget_action()) {
            match action.cast::<TreeAction>() {
                TreeAction::Toggle(id) => {
                    if !self.tree.collapsed.remove(&id) {
                        self.tree.collapsed.insert(id);
                    }
                    self.tree.rebuild();
                    self.redraw(cx);
                }
                TreeAction::Select(id) => self.reveal(cx, id),
                TreeAction::Hover(node) => page.highlight(cx, node),
                TreeAction::None => {}
            }
        }
        if let Some(mut style) = self.view.widget(cx, ids!(style_details)).borrow_mut::<StylesPane>() {
            if style.actions(cx, actions, page) {
                self.detail_revision = None;
            }
        }
    }
}

impl Widget for ElementsPane {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.view.handle_event(cx, event, scope);
    }
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let stacked = cx.peek_walk_turtle(walk).size.x < 680.;
        self.view.layout.flow = if stacked { Flow::Down } else { Flow::right() };
        if let Some(mut split) = self.view.view(cx, ids!(pane_split)).borrow_mut() {
            (split.walk.width, split.walk.height) =
                if stacked { (Size::fill(), Size::Fixed(1.)) } else { (Size::Fixed(1.), Size::fill()) };
        }
        while let Some(step) = self.view.draw_walk(cx, scope, walk).step() {
            if let Some(mut list) = step.as_portal_list().borrow_mut() {
                list.set_item_range(cx, 0, self.tree.rows.len());
                while let Some(i) = list.next_visible_item(cx) {
                    let Some(n) = self.tree.rows.get(i).map(|&i| &self.tree.snapshot.nodes[i]) else { continue };
                    let item = list.item(cx, i, id!(Row));
                    if let Some(mut row) = item.borrow_mut::<DomTreeRow>() {
                        if row.node.as_ref() != Some(n) {
                            row.node = Some(n.clone());
                            row.hovered = false;
                        }
                        row.selected = self.tree.selected == Some(n.node_id);
                        row.collapsed = self.tree.collapsed.contains(&n.node_id);
                    }
                    item.draw_all(cx, scope);
                }
            }
        }
        DrawStep::done()
    }
}

fn format_dom_row(node: &DevToolsDomNode) -> String {
    let mut row = "  ".repeat(usize::from(node.depth));
    row.push('<');
    row.push_str(&node.tag);
    if !node.id_attr.is_empty() {
        row.push('#');
        row.push_str(&node.id_attr);
    }
    for class in node.classes.split_whitespace() {
        row.push('.');
        row.push_str(class);
    }
    row.push('>');
    if !node.text_preview.is_empty() {
        row.push(' ');
        row.push_str(&node.text_preview);
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devtools_styles::box_model_summary;
    use makepad_web_renderer::wt::EdgeSizes;
    use makepad_web_runtime::DevToolsBoxModel;
    #[test]
    fn elements_tree_collapse_expand_and_ancestor_reveal() {
        let node = |i, p, depth, tag: &str| DevToolsDomNode {
            node_id: i,
            parent_id: p,
            depth,
            tag: tag.into(),
            id_attr: format!("n{i}"),
            classes: "sample".into(),
            attrs: vec![("title".into(), "Example".into())],
            text_preview: format!("text{i}"),
            child_count: 1,
            is_iframe: false,
            has_shadow_root: false,
        };
        let mut t = Tree::default();
        t.update(
            DevToolsDomSnapshot {
                nodes: vec![
                    node(1, None, 0, "html"),
                    node(2, Some(1), 1, "body"),
                    node(3, Some(2), 2, "svg"),
                    node(4, Some(3), 3, "path"),
                ],
                ..Default::default()
            },
            true,
        );
        assert_eq!(t.rows, vec![0, 1, 2]);
        t.collapsed.insert(2);
        t.rebuild();
        assert_eq!(t.rows, vec![0, 1]);
        assert_eq!(t.select(4), Some(3));
        assert!(t.collapsed.is_empty());
        for q in ["#n4", "path", "text4"] {
            assert_eq!(t.find(q, false), Some(4));
        }
        for q in [".sample", "TITLE", "example"] {
            assert_eq!(t.find(q, false), Some(1));
        }
        t.select(4);
        assert_eq!(t.find(".sample", true), Some(1));
    }

    #[test]
    fn devtools_format_dom_row_and_box_model_summary() {
        let node = DevToolsDomNode {
            node_id: 7,
            parent_id: Some(5),
            attrs: Vec::new(),
            has_shadow_root: false,
            depth: 2,
            tag: "div".into(),
            id_attr: "main".into(),
            classes: "hero wide".into(),
            text_preview: "Hello".into(),
            child_count: 0,
            is_iframe: false,
        };
        assert_eq!(format_dom_row(&node), "    <div#main.hero.wide> Hello");
        let model = DevToolsBoxModel {
            content_box: makepad_web_renderer::wt::Rect::new(4., 6., 80., 25.5),
            margin: EdgeSizes { top: 1., right: 2., bottom: 3., left: 4. },
            border: EdgeSizes::all(1.),
            padding: EdgeSizes::all(8.),
            ..Default::default()
        };
        let summary = box_model_summary(&model);
        for text in ["Margin   1  2  3  4", "Border   1  1  1  1", "Padding  8  8  8  8", "Content  80 × 25.5 px"] {
            assert!(summary.contains(text), "{text}");
        }
    }
}
