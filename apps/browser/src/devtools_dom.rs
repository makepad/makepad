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
    children: HashMap<u32, Vec<usize>>,
    expanded: HashSet<u32>,
    rows: Vec<usize>,
    missing: Vec<u32>,
    selected: Option<u32>,
    query: String,
    hits: Vec<DevToolsDomNode>,
    search_after: Option<u32>,
}

impl Tree {
    fn update(&mut self, snapshot: DevToolsDomSnapshot, new_doc: bool) {
        if new_doc {
            self.expanded.clear();
            self.selected = None;
        }
        let first_rows = new_doc || self.snapshot.nodes.is_empty();
        self.indices.clear();
        self.children.clear();
        self.snapshot = snapshot;
        for (i, n) in self.snapshot.nodes.iter().enumerate() {
            self.indices.insert(n.node_id, i);
            if let Some(parent) = n.parent_id {
                self.children.entry(parent).or_default().push(i);
            }
        }
        if first_rows {
            // On a fresh document the root and its immediate children are
            // present. Branches without their children start closed.
            for n in &self.snapshot.nodes {
                if n.depth == 0 || (self.children.contains_key(&n.node_id)
                    && (n.depth < 2 || !matches!(n.tag.as_str(), "head" | "script" | "style" | "svg")))
                {
                    self.expanded.insert(n.node_id);
                }
            }
        }
        self.selected = self.selected.filter(|n| self.indices.contains_key(n))
            .or_else(|| self.snapshot.nodes.first().map(|n| n.node_id));
        self.rebuild();
        self.start_search();
    }

    /// A reveal adds only the path, a branch replaces the partial sibling
    /// order with the parent's complete child list. Rows are stored once.
    fn merge(&mut self, branch: Option<u32>, snapshot: DevToolsDomSnapshot) -> bool {
        if !self.same_version(&snapshot) { return false; }
        if let Some(parent) = branch { self.children.remove(&parent); }
        for n in snapshot.nodes {
            let (id, parent) = (n.node_id, n.parent_id);
            let index = if let Some(&known) = self.indices.get(&id) {
                if branch.is_none() { continue; }
                known
            } else {
                let index = self.snapshot.nodes.len();
                self.snapshot.nodes.push(n);
                self.indices.insert(id, index);
                index
            };
            if let Some(parent) = parent {
                self.children.entry(parent).or_default().push(index);
            }
        }
        true
    }

    fn same_version(&self, snapshot: &DevToolsDomSnapshot) -> bool {
        (snapshot.doc_id, snapshot.dom_generation) == (self.snapshot.doc_id, self.snapshot.dom_generation)
    }

    fn rebuild(&mut self) {
        self.rows.clear();
        self.missing.clear();
        if self.snapshot.nodes.is_empty() { return; }
        let mut stack = vec![0];
        while let Some(i) = stack.pop() {
            self.rows.push(i);
            let n = &self.snapshot.nodes[i];
            if !self.expanded.contains(&n.node_id) { continue; }
            let children = self.children.get(&n.node_id).map_or(&[][..], Vec::as_slice);
            if children.len() < n.child_count as usize {
                self.missing.push(n.node_id);
            }
            stack.extend(children.iter().rev().copied());
        }
        if self.missing.is_empty() {
            self.expanded.retain(|id| self.indices.contains_key(id));
        }
    }

    fn toggle(&mut self, id: u32) {
        if !self.expanded.remove(&id) { self.expanded.insert(id); }
        self.rebuild();
    }

    fn select(&mut self, id: u32) -> Option<usize> {
        if !self.query.is_empty() {
            let row = self.hits.iter().position(|n| n.node_id == id)?;
            self.selected = Some(id);
            return Some(row);
        }
        let &i = self.indices.get(&id)?;
        let mut parent = self.snapshot.nodes[i].parent_id;
        while let Some(p) = parent.and_then(|p| self.indices.get(&p)) {
            let n = &self.snapshot.nodes[*p];
            self.expanded.insert(n.node_id);
            parent = n.parent_id;
        }
        self.selected = Some(id);
        self.rebuild();
        self.rows.iter().position(|&r| r == i)
    }

    fn matches(n: &DevToolsDomNode, query: &str) -> bool {
        format_dom_row(n).to_lowercase().contains(query)
            || n.attrs.iter().any(|(k, v)| format!("{k}=\"{v}\"").to_lowercase().contains(query))
    }

    fn start_search(&mut self) {
        self.hits.clear();
        self.search_after = (!self.query.is_empty()).then_some(0);
        if self.search_after.is_some() {
            self.hits.extend(self.snapshot.nodes.iter().filter(|n| Self::matches(n, &self.query)).cloned());
        }
    }

    /// An explicit find also scans unopened branches one page at a time,
    /// retaining only matching rows. It never expands the tree.
    fn search_page(&mut self, page: DevToolsDomSnapshot) {
        if !self.same_version(&page) { return; }
        self.search_after = page.nodes.last().map(|n| n.node_id).filter(|&id| Some(id) != self.search_after);
        self.hits.extend(page.nodes.into_iter().filter(|n| {
            !self.indices.contains_key(&n.node_id) && Self::matches(n, &self.query)
        }));
    }

    fn row_count(&self) -> usize {
        if self.query.is_empty() { self.rows.len() } else { self.hits.len() }
    }

    fn row(&self, index: usize) -> Option<&DevToolsDomNode> {
        if self.query.is_empty() {
            self.rows.get(index).map(|&i| &self.snapshot.nodes[i])
        } else {
            self.hits.get(index)
        }
    }

    fn find(&mut self, query: &str, advance: bool) -> Option<u32> {
        let query = query.trim().to_lowercase();
        if self.query != query {
            self.query = query;
            self.start_search();
        }
        let count = self.row_count();
        let current = (0..count).position(|i| self.row(i).map(|n| n.node_id) == self.selected);
        let index = if advance && count > 0 { current.map_or(0, |i| (i + 1) % count) } else { 0 };
        self.row(index).map(|n| n.node_id)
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
    /// The page the tree is of: its tab, placement and document.
    #[rust]
    page: Option<(TabId, u64, u64)>,
    #[rust]
    loading: bool,
    /// A node to select once the tree has it.
    #[rust]
    wanted: Option<u32>,
    /// What the page's console was told `$0` is.
    #[rust]
    inspected: Option<((TabId, u64, u64), Option<u32>)>,
}

impl ElementsPane {
    #[cfg(test)]
    pub(crate) fn selected_node(&self) -> Option<u32> {
        self.tree.selected
    }
    pub fn refresh(&mut self, cx: &mut Cx, page: &mut WebView) -> Option<usize> {
        let version = page.devtools_dom_snapshot(cx, 0)?;
        let loading = page.tabs.active()?.loading;
        let shown = (page.active_id()?, page.active_placement_id()?, version.doc_id);
        let new_doc = self.page != Some(shown);
        if new_doc || self.loading != loading || version.dom_generation > self.tree.snapshot.dom_generation {
            let snapshot = page.take_dom_branch(cx, DevToolsDomSnapshot::children_of(0))
                .filter(|s| s.doc_id == version.doc_id && s.dom_generation >= version.dom_generation)?;
            (self.page, self.loading) = (Some(shown), loading);
            let previous = self.tree.selected;
            self.tree.update(snapshot, new_doc);
            if new_doc {
                page.highlight(cx, None);
                self.view.portal_list(cx, ids!(tree)).set_first_id_and_scroll(0, 0.);
            } else if previous != self.tree.selected && self.wanted.is_none() && self.tree.query.is_empty() {
                self.wanted = previous;
            }
            self.redraw(cx);
        }
        if let Some(node) = self.wanted {
            if !self.tree.indices.contains_key(&node) {
                let path = page.take_dom_branch(cx, DevToolsDomSnapshot::path_to(node))?;
                if !self.tree.merge(None, path) { return None; }
            }
            self.wanted = None;
            self.reveal(cx, node);
        }
        if let Some(after) = self.tree.search_after {
            if let Some(batch) = page.take_dom_branch(cx, DevToolsDomSnapshot::page_after(after)) {
                let was_empty = self.tree.hits.is_empty();
                self.tree.search_page(batch);
                if let Some(next) = self.tree.search_after {
                    page.request_dom_branch(cx, DevToolsDomSnapshot::page_after(next));
                }
                if let Some(first) = self.tree.hits.first().filter(|_| was_empty) {
                    self.reveal(cx, first.node_id);
                }
                self.redraw(cx);
            }
        } else if self.tree.query.is_empty() && !self.tree.missing.is_empty() {
            let mut changed = false;
            for i in 0..self.tree.missing.len() {
                let parent = self.tree.missing[i];
                if let Some(branch) = page.take_dom_branch(cx, DevToolsDomSnapshot::children_of(parent)) {
                    changed |= self.tree.merge(Some(parent), branch);
                }
            }
            if changed {
                self.tree.rebuild();
                for &parent in &self.tree.missing {
                    page.request_dom_branch(cx, DevToolsDomSnapshot::children_of(parent));
                }
                self.redraw(cx);
            }
        }
        let inspected = Some((shown, self.tree.selected));
        if self.inspected != inspected {
            self.inspected = inspected;
            page.devtools_set_inspected_node(cx, self.tree.selected);
        }
        if let Some(mut style) = self.view.widget(cx, ids!(style_details)).borrow_mut::<StylesPane>() {
            style.refresh(cx, page, self.tree.selected.map(|n| (shown.0, shown.2, n)));
        }
        Some(self.tree.row_count())
    }
    fn reveal(&mut self, cx: &mut Cx, id: u32) {
        if let Some(i) = self.tree.select(id) {
            self.view.portal_list(cx, ids!(tree)).set_first_id_and_scroll(i.saturating_sub(4), 0.);
            self.redraw(cx);
        }
    }
    /// Selects the node on the next refresh, or the one that finds it.
    pub fn select_node(&mut self, cx: &mut Cx, id: u32) {
        self.tree.find("", false);
        self.view.text_input(cx, ids!(elements_find)).set_text(cx, "");
        self.wanted = Some(id);
    }
    pub fn actions(&mut self, cx: &mut Cx, actions: &Actions, page: &mut WebView) {
        let search = self.view.text_input(cx, ids!(elements_find));
        let next = search.returned(actions).is_some();
        if next || search.changed(actions).is_some() {
            let text = search.text();
            if text.trim().is_empty() {
                self.tree.find("", false);
                self.wanted = self.tree.selected;
            } else if let Some(id) = self.tree.find(&text, next) {
                self.reveal(cx, id);
            }
            self.redraw(cx);
        }
        for action in actions.iter().filter_map(|a| a.as_widget_action()) {
            match action.cast::<TreeAction>() {
                TreeAction::Toggle(id) => {
                    if self.tree.query.is_empty() {
                        self.tree.toggle(id);
                    } else {
                        self.select_node(cx, id);
                        self.tree.expanded.insert(id);
                    }
                    self.redraw(cx);
                }
                TreeAction::Select(id) => self.reveal(cx, id),
                TreeAction::Hover(node) => page.highlight(cx, node),
                TreeAction::None => {}
            }
        }
        if let Some(mut style) = self.view.widget(cx, ids!(style_details)).borrow_mut::<StylesPane>() {
            style.actions(cx, actions, page);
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
                list.set_item_range(cx, 0, self.tree.row_count());
                while let Some(i) = list.next_visible_item(cx) {
                    let Some(n) = self.tree.row(i) else { continue };
                    let item = list.item(cx, i, id!(Row));
                    if let Some(mut row) = item.borrow_mut::<DomTreeRow>() {
                        if row.node.as_ref() != Some(n) {
                            row.node = Some(n.clone());
                            row.hovered = false;
                        }
                        row.selected = self.tree.selected == Some(n.node_id);
                        row.collapsed = !self.tree.expanded.contains(&n.node_id);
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
        t.toggle(2);
        assert_eq!(t.rows, vec![0, 1]);
        assert_eq!(t.select(4), Some(3));
        assert_eq!(t.expanded, HashSet::from([1, 2, 3]));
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
    fn elements_fetches_only_expanded_children_and_discards_stale_answers() {
        let node = |id, parent, depth, count| DevToolsDomNode {
            node_id: id, parent_id: parent, depth, tag: "div".into(), id_attr: format!("n{id}"),
            classes: String::new(), attrs: Vec::new(), text_preview: String::new(),
            child_count: count, is_iframe: false, has_shadow_root: false,
        };
        let snapshot = |nodes| DevToolsDomSnapshot { doc_id: 1, dom_generation: 20, nodes };
        let mut tree = Tree::default();
        let root = node(1, None, 0, 1);
        let body = node(2, Some(1), 1, 2);
        let a = node(3, Some(2), 2, 1);
        let b = node(4, Some(2), 2, 0);
        let inner = node(5, Some(3), 3, 0);
        tree.update(snapshot(vec![root.clone(), body.clone()]), true);
        assert!(tree.missing.is_empty());
        assert_eq!(tree.row_count(), 2);
        tree.toggle(2);
        assert_eq!(tree.missing, [2]);
        let mut stale = snapshot(vec![a.clone(), b.clone()]);
        stale.dom_generation -= 1;
        assert!(!tree.merge(Some(2), stale));
        assert_eq!(tree.snapshot.nodes.len(), 2);
        assert!(tree.merge(None, snapshot(vec![root, body, b.clone()])));
        assert_eq!(tree.select(4), Some(2));
        assert_eq!(tree.missing, [2]);
        assert!(tree.merge(Some(2), snapshot(vec![a, b])));
        tree.rebuild();
        assert_eq!(tree.row_count(), 4);
        assert_eq!(tree.row(2).unwrap().node_id, 3);
        assert_eq!(tree.row(3).unwrap().node_id, 4);
        assert!(tree.missing.is_empty());
        assert_eq!(tree.find("#n5", false), None);
        tree.search_page(snapshot(vec![inner]));
        assert_eq!(tree.find("#n5", false), Some(5));
        assert_eq!(tree.snapshot.nodes.len(), 4);
        assert!(!tree.expanded.contains(&3));
        tree.find("", false);
        tree.toggle(2);
        tree.toggle(2);
        assert!(tree.missing.is_empty());
        assert_eq!(tree.row_count(), 4);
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
